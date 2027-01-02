//! 安全门禁中间件、口令校验、三语解析、Agent 署名与统一 JSON 响应构造。

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use axum::body::{to_bytes, Body};
use axum::extract::{Request, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE, HOST, ORIGIN};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use core_i18n::{bad_json, t, tf, Lang, Msg};
use percent_encoding::percent_decode_str;
use regex::Regex;
use serde_json::{json, Value};

use crate::state::AppState;

pub const X_AMN_TOKEN: &str = "x-amn-token";
pub const X_AMN_LANG: &str = "x-amn-lang";
pub const X_AMN_AGENT: &str = "x-amn-agent";

pub const CAP_DEFAULT: usize = 1_000_000;
pub const CAP_PROFILE: usize = 2_000_000;
pub const CAP_SAVE: usize = 9_000_000;

pub const NAME_MAX: usize = 40;

const HEADER_NOSNIFF: HeaderName = HeaderName::from_static("x-content-type-options");
const HEADER_CSP: HeaderName = HeaderName::from_static("content-security-policy");

fn ctrl_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[\x00-\x1f\x7f]").unwrap())
}

/// 清洗用户昵称或 Agent 署名：剥除控制字符、去首尾空白并截断至 `limit` 个 Unicode 字符。
pub fn clean_name(raw: &str, limit: usize) -> String {
    let stripped = ctrl_re().replace_all(raw, "");
    let trimmed = stripped.trim();
    let truncated: String = trimmed.chars().take(limit).collect();
    truncated.trim().to_string()
}

/// 从请求头读取 `X-AMN-Agent` 署名：优先按 UTF-8 解码原始头字节（兼容客户端直塞 UTF-8），
/// 失败时退回 Latin-1 映射，再执行控制字符清洗与长度截断。
pub fn extract_agent_header(headers: &HeaderMap) -> String {
    let Some(val) = headers.get(X_AMN_AGENT) else {
        return String::new();
    };
    let bytes = val.as_bytes();
    let decoded = match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(_) => bytes.iter().map(|&b| b as char).collect(),
    };
    clean_name(&decoded, NAME_MAX)
}

/// 常时字节比对（防止口令按字节计时侧信道）。
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// 校验请求头中的 `X-AMN-Token`。
pub fn verify_token(headers: &HeaderMap, expected: &str) -> bool {
    let Some(val) = headers.get(X_AMN_TOKEN) else {
        return false;
    };
    constant_time_eq(val.as_bytes(), expected.as_bytes())
}

/// 按 `urllib.parse.parse_qs` 口径解析查询串（支持 `+` 转空格与 `%XX` 解码，保留首个值）。
#[derive(Debug, Clone, Default)]
pub struct QueryParams {
    map: HashMap<String, String>,
}

impl QueryParams {
    pub fn parse(raw_query: Option<&str>) -> Self {
        let mut map = HashMap::new();
        let Some(q) = raw_query else {
            return Self { map };
        };
        for pair in q.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (k_raw, v_raw) = match pair.split_once('=') {
                Some((k, v)) => (k, v),
                None => (pair, ""),
            };
            let k = decode_query_component(k_raw);
            let v = decode_query_component(v_raw);
            map.entry(k).or_insert(v);
        }
        Self { map }
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.map.get(key).map(String::as_str)
    }

    pub fn get_or_empty(&self, key: &str) -> &str {
        self.get(key).unwrap_or("")
    }

    pub fn get_any(&self, keys: &[&str]) -> Option<&str> {
        for &k in keys {
            if let Some(v) = self.get(k) {
                return Some(v);
            }
        }
        None
    }

    pub fn get_usize(&self, keys: &[&str], default: usize, lo: usize, hi: usize) -> usize {
        for &k in keys {
            if let Some(raw) = self.get(k) {
                if let Ok(v) = raw.trim().parse::<isize>() {
                    if v < lo as isize {
                        return lo;
                    }
                    if v > hi as isize {
                        return hi;
                    }
                    return v as usize;
                }
                return default;
            }
        }
        default
    }

    pub fn get_u64(&self, keys: &[&str], default: u64) -> u64 {
        for &k in keys {
            if let Some(raw) = self.get(k) {
                if let Ok(v) = raw.trim().parse::<i64>() {
                    return v.max(0) as u64;
                }
                return default;
            }
        }
        default
    }
}

fn decode_query_component(raw: &str) -> String {
    let plus_fixed = raw.replace('+', " ");
    percent_decode_str(&plus_fixed)
        .decode_utf8_lossy()
        .into_owned()
}

/// 解析本趟请求的语言：优先 `X-AMN-Lang` 头，回落 `?lang=` 参数，默认 `zh-Hans`。
pub fn resolve_lang(headers: &HeaderMap, query: &QueryParams) -> Lang {
    if let Some(hdr) = headers.get(X_AMN_LANG).and_then(|v| v.to_str().ok()) {
        let code = hdr.trim();
        if matches!(code, "zh-Hans" | "zh-HK" | "en") {
            return Lang::parse(Some(code));
        }
    }
    Lang::parse(query.get("lang").map(str::trim))
}

/// 仿 Python 布尔真值判断，兼容前端/CLI 传入各类 JSON 值。
pub fn json_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|x| x != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

/// 构造 HTTP 200 JSON 响应（带 `Cache-Control: no-store` 与 `X-Content-Type-Options: nosniff`）。
pub fn json_ok(val: &Value) -> Response {
    let body = serde_json::to_vec(val).unwrap_or_else(|_| b"{}".to_vec());
    bytes_response(StatusCode::OK, "application/json; charset=utf-8", body)
}

/// 直接发送已序列化好的 JSON 字符串（供 `/__tree` 缓存零重序列化直出）。
pub fn json_raw_str(raw: String) -> Response {
    bytes_response(
        StatusCode::OK,
        "application/json; charset=utf-8",
        raw.into_bytes(),
    )
}

/// 构造业务失败（HTTP 200，`{"ok": false, "错误": ..., "代码": ...}`）响应。
pub fn json_bad(msg: &Msg) -> Response {
    json_ok(&bad_json(msg))
}

/// 构造未捕获错误（HTTP 200，`{"ok": false, "错误": ...}`）响应。
pub fn json_err_str(err: impl Into<String>) -> Response {
    json_ok(&json!({ "ok": false, "错误": err.into() }))
}

/// 构造拒绝响应（HTTP 403 / 404 / 405 JSON，`no-store` + `nosniff`）。
pub fn deny_json(status: StatusCode, msg: &Msg) -> Response {
    let body = serde_json::to_vec(&bad_json(msg)).unwrap_or_else(|_| b"{}".to_vec());
    bytes_response(status, "application/json; charset=utf-8", body)
}

/// 构造二进制响应（默认 `Cache-Control: no-store` 与 `X-Content-Type-Options: nosniff`）。
pub fn bytes_response(status: StatusCode, ctype: &str, body: Vec<u8>) -> Response {
    let len = body.len();
    let mut resp = Response::new(Body::from(body));
    *resp.status_mut() = status;
    let headers = resp.headers_mut();
    if let Ok(v) = HeaderValue::from_str(ctype) {
        headers.insert(CONTENT_TYPE, v);
    }
    headers.insert(
        CONTENT_LENGTH,
        HeaderValue::from_str(&len.to_string()).unwrap(),
    );
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(HEADER_NOSNIFF, HeaderValue::from_static("nosniff"));
    resp
}

/// 构造 404 文本响应（用于静态文件与模板缺失）。
pub fn not_found_response() -> Response {
    let mut resp = Response::new(Body::from("not found"));
    *resp.status_mut() = StatusCode::NOT_FOUND;
    resp.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    resp.headers_mut()
        .insert(HEADER_NOSNIFF, HeaderValue::from_static("nosniff"));
    resp
}

/// 校验 `X-AMN-Token`，失败直接返回 403 JSON 响应。
pub fn require_token(state: &AppState, headers: &HeaderMap, lang: Lang) -> Result<(), Response> {
    if verify_token(headers, &state.token) {
        Ok(())
    } else {
        Err(deny_json(
            StatusCode::FORBIDDEN,
            &t(lang, "口令不对。退出 AM·Note 再打开一次。"),
        ))
    }
}

/// 按路由上限读取并解析 POST JSON 请求体，同时兼容 `?nb=` 查询参数补位。
pub async fn read_post_json(
    headers: &HeaderMap,
    query: &QueryParams,
    body: Body,
    cap: usize,
    lang: Lang,
) -> Result<Value, Response> {
    if let Some(cl_hdr) = headers.get(CONTENT_LENGTH) {
        if let Ok(s) = cl_hdr.to_str() {
            if let Ok(n) = s.trim().parse::<usize>() {
                if n == 0 || n > cap {
                    return Err(json_bad(&t(lang, "请求体为空或过大")));
                }
            }
        }
    }

    let raw = match to_bytes(body, cap).await {
        Ok(b) => b,
        Err(_) => return Err(json_bad(&t(lang, "请求体为空或过大"))),
    };
    if raw.is_empty() {
        return Err(json_bad(&t(lang, "请求体为空或过大")));
    }

    let text = match std::str::from_utf8(&raw) {
        Ok(s) => s,
        Err(e) => {
            let es = e.to_string();
            return Err(json_bad(&tf(
                lang,
                "请求不是合法 JSON：{e}",
                &[("e", &es)],
            )));
        }
    };

    let mut val: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => {
            let es = e.to_string();
            return Err(json_bad(&tf(
                lang,
                "请求不是合法 JSON：{e}",
                &[("e", &es)],
            )));
        }
    };

    if let Some(obj) = val.as_object_mut() {
        let has_nb = obj.get("nb").is_some_and(|v| json_truthy(Some(v)));
        if !has_nb {
            let nbq = query.get_or_empty("nb").trim();
            if !nbq.is_empty() {
                obj.insert("nb".to_string(), Value::String(nbq.to_string()));
            }
        }
    }

    Ok(val)
}

/// 判定是否为需要注入 `Content-Security-Policy: sandbox allow-scripts` 的文档类型。
fn is_sandbox_ctype(ctype: &str) -> bool {
    let low = ctype.to_ascii_lowercase();
    low.starts_with("text/html")
        || low.starts_with("image/svg+xml")
        || low.starts_with("application/xhtml+xml")
}

/// 全局安全中间件：
/// 1. 强制校验 `Host`（仅放行 `127.0.0.1:<port>` 与 `localhost:<port>`）与 `Origin`（若带则必须同源，含 `Origin: null` 一律 403）；
/// 2. 永不输出任何 CORS 头；
/// 3. 对 `/__*` 响应补齐 `Cache-Control: no-store`（除非路由已显式声明如字体缓存）与 `X-Content-Type-Options: nosniff`；
/// 4. 对非 `/portal` 的 `text/html`、`image/svg+xml`、`application/xhtml+xml` 响应强制加
///    `Content-Security-Policy: sandbox allow-scripts` 与 `X-Content-Type-Options: nosniff`。
pub async fn gate_middleware(
    State(state): State<Arc<AppState>>,
    req: Request,
    next: Next,
) -> Response {
    let path = req.uri().path().to_string();
    let query = QueryParams::parse(req.uri().query());
    let lang = resolve_lang(req.headers(), &query);

    let port = state.port();
    let host_ip = format!("127.0.0.1:{port}");
    let host_local = format!("localhost:{port}");

    // 校验 Host（有且仅有一个，且匹配环回地址与当前端口）
    let mut host_vals = req.headers().get_all(HOST).iter();
    let host_ok = match (host_vals.next(), host_vals.next()) {
        (Some(first), None) => first
            .to_str()
            .ok()
            .map(str::trim)
            .is_some_and(|h| h == host_ip || h == host_local),
        _ => false,
    };
    if !host_ok {
        return deny_json(StatusCode::FORBIDDEN, &t(lang, "Host 不对"));
    }

    // 校验 Origin（带了就必须是 http://127.0.0.1:<port> 或 http://localhost:<port>，含 Origin: null 一律 403）
    let origin_ip = format!("http://{host_ip}");
    let origin_local = format!("http://{host_local}");
    for orig_val in req.headers().get_all(ORIGIN) {
        let Ok(orig_str) = orig_val.to_str() else {
            return deny_json(StatusCode::FORBIDDEN, &t(lang, "跨站请求不收"));
        };
        let trimmed = orig_str.trim();
        if !trimmed.is_empty() && trimmed != origin_ip && trimmed != origin_local {
            return deny_json(StatusCode::FORBIDDEN, &t(lang, "跨站请求不收"));
        }
    }

    let mut resp = next.run(req).await;

    // 永不输出任何 CORS 响应头
    let cors_keys: Vec<HeaderName> = resp
        .headers()
        .keys()
        .filter(|k| k.as_str().to_ascii_lowercase().starts_with("access-control-"))
        .cloned()
        .collect();
    for k in cors_keys {
        resp.headers_mut().remove(&k);
    }

    // 所有 `/__*` 响应确保带 `Cache-Control`（默认 no-store）与 `X-Content-Type-Options: nosniff`
    if path.starts_with("/__") {
        if !resp.headers().contains_key(CACHE_CONTROL) {
            resp.headers_mut()
                .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
        }
        if !resp.headers().contains_key(&HEADER_NOSNIFF) {
            resp.headers_mut()
                .insert(HEADER_NOSNIFF, HeaderValue::from_static("nosniff"));
        }
    }

    // 非 `/portal` 的 HTML / SVG / XHTML 响应强制注入沙箱 CSP 与 nosniff
    let is_portal = path == "/portal" || path == "/portal/";
    if !is_portal {
        let ctype = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if is_sandbox_ctype(ctype) {
            resp.headers_mut().insert(
                HEADER_CSP,
                HeaderValue::from_static("sandbox allow-scripts"),
            );
            resp.headers_mut()
                .insert(HEADER_NOSNIFF, HeaderValue::from_static("nosniff"));
        }
    }

    resp
}
