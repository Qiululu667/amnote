//! 全部 27 条 GET / HEAD 路由实现（含 `/portal`、静态别名、`/__pulse`、`/__status`、
//! `/__tree`、`/__search`、`/__raw`、`/__outline`、`/__map`、`/__links`、`/__recent`、
//! `/__meta`、`/__changes`、`/__archives`、`/__archive`、`/__locate`、`/__current`、
//! `/__config`、`/__profile`、`/__avatar`、`/__agent_setup`、`/__fonts`、`/__font/pmingliu`、
//! `/__extdoc`、`/__extasset` 以及库内静态文件安全回落）。

use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::body::{Body, Bytes};
use axum::extract::{OriginalUri, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::response::Response;
use http_body::{Body as HttpBody, Frame, SizeHint};
use core_extract::html::extract_html_file;
use core_extract::markdown::{lines_of, md_headings, text_slice, MD_MAX_BYTES};
use core_extract::pmingliu::{fonts_view, pmingliu_ttf_path};
use core_fs::{
    archive_read, format_local_time, is_strictly_within, journal_read_values, list_archives,
    open_regular_read, read_regular_bytes, read_regular_to_string, realpath_lex, seg_blocked,
};
use core_i18n::{t, tf, Lang, Msg};
use core_index::{
    classify_attachment_ext, load_config, recent_docs_all, search_all, title_of, vault_fingerprint,
    Config, Fingerprint, IndexError, SearchAllOptions, Vault, ATT_EXT, EDITABLE, MAP_BUDGET,
    MAP_BUDGET_CAP, MAP_DEPTH_CAP, MAP_MAX, MAP_MAX_CAP, SEARCH_FETCH_MAX,
};
use percent_encoding::percent_decode_str;
use serde_json::{json, Map, Value};

use crate::security::{
    bytes_response, deny_json, json_bad, json_ok, json_raw_str, not_found_response, require_token,
    resolve_lang, QueryParams,
};
use crate::state::{now_unix_secs, AppState, EXT_ASSET_MAX, EXT_MAX};

const TOKEN_PLACEHOLDER: &str = "__AMN_TOKEN__";
const HEADER_NOSNIFF: HeaderName = HeaderName::from_static("x-content-type-options");
const STREAM_CHUNK_BYTES: usize = 64 * 1024;
const STREAM_CHANNEL_CAP: usize = 4;

/// 基于有界通道与 `spawn_blocking` 的真正流式文件响应体：
/// 单次最多仅在内存驻留约 `(STREAM_CHANNEL_CAP + 1) * 64 KiB`（~320 KiB），
/// 客户端读慢时天然背压，客户端提前断开时后台读盘线程立刻退出并关闭句柄。
struct FileStreamBody {
    rx: tokio::sync::mpsc::Receiver<io::Result<Bytes>>,
    remaining: u64,
    done: bool,
}

impl HttpBody for FileStreamBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        if self.done {
            return Poll::Ready(None);
        }
        match self.rx.poll_recv(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(None) => {
                self.remaining = 0;
                self.done = true;
                Poll::Ready(None)
            }
            Poll::Ready(Some(Ok(chunk))) => {
                self.remaining = self.remaining.saturating_sub(chunk.len() as u64);
                Poll::Ready(Some(Ok(Frame::data(chunk))))
            }
            Poll::Ready(Some(Err(e))) => {
                self.remaining = 0;
                self.done = true;
                Poll::Ready(Some(Err(e)))
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.done
    }

    fn size_hint(&self) -> SizeHint {
        let mut hint = SizeHint::new();
        hint.set_upper(self.remaining);
        hint
    }
}

pub(crate) fn stream_file_body(file: fs::File, size: u64) -> Body {
    if size == 0 {
        return Body::empty();
    }
    let (tx, rx) = tokio::sync::mpsc::channel::<io::Result<Bytes>>(STREAM_CHANNEL_CAP);
    tokio::task::spawn_blocking(move || {
        let mut limited = file.take(size);
        let mut left = size;
        while left > 0 {
            let cap = left.min(STREAM_CHUNK_BYTES as u64) as usize;
            let mut buf = vec![0u8; cap];
            match limited.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    buf.truncate(n);
                    left = left.saturating_sub(n as u64);
                    if tx.blocking_send(Ok(Bytes::from(buf))).is_err() {
                        break;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    let _ = tx.blocking_send(Err(e));
                    break;
                }
            }
        }
    });
    Body::new(FileStreamBody {
        rx,
        remaining: size,
        done: false,
    })
}

/// 静态资源别名表（对应 `portal_server.ALIAS`）。
pub const STATIC_ALIASES: &[(&str, &str, &str)] = &[
    ("/icon-192.png", "icon-192.png", "image/png"),
    ("/icon-512.png", "icon-512.png", "image/png"),
    ("/file-md.png", "file-md.png", "image/png"),
    ("/file-html.png", "file-html.png", "image/png"),
    ("/file-md-green.png", "file-md-green.png", "image/png"),
    ("/file-html-green.png", "file-html-green.png", "image/png"),
    ("/file-md-blue.png", "file-md-blue.png", "image/png"),
    ("/file-html-blue.png", "file-html-blue.png", "image/png"),
    (
        "/__i18n/en.js",
        "locales/en.js",
        "application/javascript; charset=utf-8",
    ),
    (
        "/__i18n/zh-HK.js",
        "locales/zh-HK.js",
        "application/javascript; charset=utf-8",
    ),
];

/// 只读路径校验（对应 `portal_server._view_full`）：
/// 允许 `.md` / `.html` / `.htm` 以及 `ATT_EXT` 全部附件后缀，严禁越出库根、隐藏目录与工具保留目录。
pub fn view_full(v: &Vault, rel: &str, lang: Lang) -> Result<PathBuf, Msg> {
    if rel.is_empty() || rel.starts_with('/') || rel.contains('\0') || rel.contains('\\') {
        return Err(t(lang, "路径不合法"));
    }
    for seg in rel.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." || seg_blocked(seg) {
            return Err(t(lang, "路径不合法"));
        }
    }
    let joined = v.root().join(rel);
    let full = realpath_lex(&joined).map_err(|_| t(lang, "路径不合法"))?;
    let real_root = v.real_root();
    if !is_strictly_within(&full, &real_root) {
        return Err(t(lang, "路径越出库根"));
    }
    let rel_real = full
        .strip_prefix(&real_root)
        .map_err(|_| t(lang, "路径越出库根"))?;
    for comp in rel_real.components() {
        match comp {
            Component::Normal(s) => {
                if seg_blocked(&s.to_string_lossy()) {
                    return Err(t(lang, "路径不合法"));
                }
            }
            _ => return Err(t(lang, "路径不合法")),
        }
    }
    let is_file = fs::metadata(&full).map(|m| m.is_file()).unwrap_or(false);
    if !is_file {
        return Err(t(lang, "文件不在了"));
    }
    let low = full.to_string_lossy().to_ascii_lowercase();
    let ext_ok = low.ends_with(".md")
        || low.ends_with(".html")
        || low.ends_with(".htm")
        || ATT_EXT.iter().any(|(ext, _)| low.ends_with(ext));
    if !ext_ok {
        return Err(t(lang, "这个格式门户不认"));
    }
    Ok(full)
}

pub fn format_file_mtime(path: &Path) -> String {
    fs::metadata(path)
        .map(|m| format_local_time(m.mtime()))
        .unwrap_or_default()
}

fn ext_img_ctype(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "bmp" => Some("image/bmp"),
        "svg" => Some("image/svg+xml"),
        "avif" => Some("image/avif"),
        "heic" => Some("image/heic"),
        "tif" | "tiff" => Some("image/tiff"),
        _ => None,
    }
}

fn static_content_type(path: &Path) -> String {
    if let Some(ext) = path.extension().and_then(|s| s.to_str()) {
        match ext.to_ascii_lowercase().as_str() {
            "html" | "htm" => return "text/html; charset=utf-8".to_string(),
            "xhtml" => return "application/xhtml+xml".to_string(),
            "svg" => return "image/svg+xml".to_string(),
            "md" => return "text/markdown; charset=utf-8".to_string(),
            "json" => return "application/json; charset=utf-8".to_string(),
            "js" | "mjs" => return "application/javascript; charset=utf-8".to_string(),
            "css" => return "text/css; charset=utf-8".to_string(),
            "txt" => return "text/plain; charset=utf-8".to_string(),
            "png" => return "image/png".to_string(),
            "jpg" | "jpeg" => return "image/jpeg".to_string(),
            "gif" => return "image/gif".to_string(),
            "webp" => return "image/webp".to_string(),
            "pdf" => return "application/pdf".to_string(),
            _ => {}
        }
    }
    let guessed = mime_guess::from_path(path).first_or_octet_stream();
    if guessed.type_() == "text" {
        format!("{}; charset=utf-8", guessed.essence_str())
    } else {
        guessed.essence_str().to_string()
    }
}

fn is_mutable_static_ext(path: &Path) -> bool {
    let low = path.to_string_lossy().to_ascii_lowercase();
    low.ends_with(".md")
        || low.ends_with(".html")
        || low.ends_with(".htm")
        || low.ends_with(".json")
        || low.ends_with(".svg")
        || low.ends_with(".xhtml")
}

// ── 1. /portal 与 /portal/ ───────────────────────────────────────────

pub async fn get_portal(State(state): State<Arc<AppState>>) -> Response {
    let tpl_path = state.resources_dir.join("template.html");
    let token = state.token.clone();
    let res = tokio::task::spawn_blocking(move || fs::read_to_string(&tpl_path)).await;
    match res {
        Ok(Ok(html)) => {
            let rendered = html.replace(TOKEN_PLACEHOLDER, &token);
            bytes_response(
                StatusCode::OK,
                "text/html; charset=utf-8",
                rendered.into_bytes(),
            )
        }
        _ => not_found_response(),
    }
}

// ── 2. 静态别名（ALIAS） ─────────────────────────────────────────────

pub async fn get_alias(State(state): State<Arc<AppState>>, uri: OriginalUri) -> Response {
    let route = uri.path();
    let Some(&(_, rel_file, ctype)) = STATIC_ALIASES.iter().find(|&&(r, _, _)| r == route) else {
        return not_found_response();
    };
    let full = state.resources_dir.join(rel_file);
    let res = tokio::task::spawn_blocking(move || fs::read(&full)).await;
    match res {
        Ok(Ok(bytes)) => bytes_response(StatusCode::OK, ctype, bytes),
        _ => not_found_response(),
    }
}

// ── 3. /__pulse（严格仅 2 键：文件数、最新改动） ────────────────────

pub async fn get_pulse(State(state): State<Arc<AppState>>) -> Response {
    let st = Arc::clone(&state);
    let val = tokio::task::spawn_blocking(move || {
        let online_before = st.registry.online().len();
        let recovered = st.registry.recheck_offline();
        let online_after = st.registry.online().len();
        if !recovered.is_empty() || online_before != online_after {
            st.sync_watcher();
        }
        for v in recovered {
            st.kick_sync(Some(v));
        }

        let mut total_count = 0usize;
        let mut max_latest = 0.0f64;
        let mut total_acc = 0u64;
        for v in st.registry.online() {
            let fp = vault_fingerprint(&v, false);
            total_count += fp.count;
            if fp.latest_mtime > max_latest {
                max_latest = fp.latest_mtime;
            }
            total_acc = total_acc.wrapping_add(fp.hash_acc);
        }
        Fingerprint::from_parts(total_count, max_latest, total_acc).to_pulse_json()
    })
    .await
    .unwrap_or_else(|_| json!({"文件数": 0, "最新改动": 0.0}));
    json_ok(&val)
}

// ── 4. GET /__rescan → 固定 HTTP 405 JSON ────────────────────────────

pub async fn get_rescan_405(headers: HeaderMap, uri: OriginalUri) -> Response {
    let query = QueryParams::parse(uri.query());
    let lang = resolve_lang(&headers, &query);
    deny_json(StatusCode::METHOD_NOT_ALLOWED, &t(lang, "重扫要用 POST"))
}

// ── 5. /__status ─────────────────────────────────────────────────────

pub async fn get_status(State(state): State<Arc<AppState>>) -> Response {
    let val = tokio::task::spawn_blocking(move || state.status_json())
        .await
        .unwrap_or_else(|_| json!({"ok": false, "错误": "status failed"}));
    json_ok(&val)
}

// ── 6. /__notebooks ──────────────────────────────────────────────────

pub async fn get_notebooks(State(state): State<Arc<AppState>>) -> Response {
    let val = tokio::task::spawn_blocking(move || state.notebooks_view_json())
        .await
        .unwrap_or_else(|_| json!({"ok": false, "错误": "notebooks failed"}));
    json_ok(&val)
}

// ── 7. /__tree（带版本缓存） ─────────────────────────────────────────

pub async fn get_tree(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: OriginalUri,
) -> Response {
    let query = QueryParams::parse(uri.query());
    let lang = resolve_lang(&headers, &query);
    let raw = tokio::task::spawn_blocking(move || state.tree_view_json(lang))
        .await
        .unwrap_or_else(|_| r#"{"ok":false,"错误":"tree failed"}"#.to_string());
    json_raw_str(raw)
}

// ── 8. /__search ─────────────────────────────────────────────────────

pub async fn get_search(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: OriginalUri,
) -> Response {
    let query = QueryParams::parse(uri.query());
    let lang = resolve_lang(&headers, &query);

    let q_str = query.get_or_empty("q").to_string();
    let limit = query.get_usize(&["n", "limit"], 200, 1, 500);
    let offset = query.get_usize(&["offset"], 0, 0, SEARCH_FETCH_MAX);
    let subdir = query.get_any(&["dir", "subdir"]).unwrap_or("").to_string();
    let raw_types = query
        .get_any(&["type", "types"])
        .unwrap_or("")
        .replace('，', ",");
    let types: Vec<String> = raw_types
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    let since_raw = query.get_or_empty("since").trim().to_string();
    let since = if since_raw.is_empty() {
        None
    } else {
        Some(since_raw)
    };
    let sort = query.get_or_empty("sort").trim().to_string();
    let nb = query.get_or_empty("nb").to_string();

    let opts = SearchAllOptions {
        query: q_str,
        limit,
        offset,
        subdir,
        nb,
        types,
        since,
        sort: if sort.is_empty() {
            "score".to_string()
        } else {
            sort
        },
    };

    let res = tokio::task::spawn_blocking(move || search_all(&state.registry, &opts, lang)).await;
    match res {
        Ok(Ok(sr)) => match serde_json::to_value(&sr) {
            Ok(v) => json_ok(&v),
            Err(e) => json_ok(&json!({"ok": false, "错误": e.to_string()})),
        },
        Ok(Err(IndexError::InvalidSince(_))) => {
            json_bad(&t(lang, "since 要写成天数（7）或日期（2026-09-01）"))
        }
        Ok(Err(IndexError::Msg(m))) => json_bad(&m),
        Ok(Err(e)) => json_ok(&json!({"ok": false, "错误": e.to_string()})),
        Err(e) => json_ok(&json!({"ok": false, "错误": e.to_string()})),
    }
}

// ── 9. /__raw ────────────────────────────────────────────────────────

pub async fn get_raw(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: OriginalUri,
) -> Response {
    let query = QueryParams::parse(uri.query());
    let lang = resolve_lang(&headers, &query);
    let path_arg = query.get_or_empty("path").to_string();
    let section = query.get_or_empty("section").to_string();
    let lines = query.get_or_empty("lines").to_string();

    let out = tokio::task::spawn_blocking(move || -> Result<Value, Msg> {
        let (v, rel) = state.registry.resolve_path(&path_arg, lang)?;
        let full = view_full(&v, &rel, lang)?;
        if !full.to_string_lossy().to_ascii_lowercase().ends_with(".md") {
            return Err(t(lang, "只有 md 能在门户里读源码"));
        }
        let text = read_regular_to_string(&full).map_err(|e| {
            let es = e.to_string();
            tf(lang, "读不了：{e}", &[("e", &es)])
        })?;
        let cut = text_slice(&text, &section, &lines).map_err(|code| match code {
            "bad_lines" => t(lang, "行号要写成 A-B，都从 1 数起"),
            "out_of_range" => t(lang, "行号超出这份的范围"),
            "no_section" => t(lang, "找不到这个小节"),
            _ => t(lang, "行号要写成 A-B，都从 1 数起"),
        })?;
        let meta = fs::metadata(&full).map_err(|e| {
            let es = e.to_string();
            tf(lang, "读不了：{e}", &[("e", &es)])
        })?;
        Ok(json!({
            "ok": true,
            "路径": state.registry.out_path(&v, &rel),
            "正文": cut.body,
            "字节": meta.len(),
            "行起": cut.line_start,
            "行止": cut.line_end,
            "行数": cut.total_lines,
            "改于": format_local_time(meta.mtime()),
        }))
    })
    .await;

    match out {
        Ok(Ok(v)) => json_ok(&v),
        Ok(Err(m)) => json_bad(&m),
        Err(e) => json_ok(&json!({"ok": false, "错误": e.to_string()})),
    }
}

// ── 10. /__outline ───────────────────────────────────────────────────

pub async fn get_outline(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: OriginalUri,
) -> Response {
    let query = QueryParams::parse(uri.query());
    let lang = resolve_lang(&headers, &query);
    let path_arg = query.get_or_empty("path").to_string();

    let out = tokio::task::spawn_blocking(move || -> Result<Value, Msg> {
        let (v, rel) = state.registry.resolve_path(&path_arg, lang)?;
        let full = view_full(&v, &rel, lang)?;
        let low = full.to_string_lossy().to_ascii_lowercase();
        let kind = if low.ends_with(".md") {
            "md"
        } else if low.ends_with(".html") || low.ends_with(".htm") {
            "html"
        } else {
            return Err(t(lang, "这个格式门户不认"));
        };
        let mut f = open_regular_read(&full).map_err(|e| {
            let es = e.to_string();
            tf(lang, "读不了：{e}", &[("e", &es)])
        })?;
        let mut raw_bytes = Vec::new();
        (&mut f)
            .take(MD_MAX_BYTES as u64)
            .read_to_end(&mut raw_bytes)
            .map_err(|e| {
                let es = e.to_string();
                tf(lang, "读不了：{e}", &[("e", &es)])
            })?;
        let text = String::from_utf8_lossy(&raw_bytes).into_owned();
        let (heads, head_for_title): (Vec<Value>, String) = if kind == "md" {
            let hs = md_headings(&text)
                .into_iter()
                .map(|h| json!({"级": h.level, "文本": h.text, "行": h.line}))
                .collect();
            (hs, text.clone())
        } else {
            (Vec::new(), extract_html_file(&full).body)
        };
        let generic = v.config().generic_titles;
        let title = title_of(&rel, &head_for_title, kind, &generic);
        let line_count = lines_of(&text).len();
        let char_count = text.chars().count();
        Ok(json!({
            "ok": true,
            "路径": state.registry.out_path(&v, &rel),
            "标题": title,
            "大纲": heads,
            "行数": line_count,
            "字数": char_count,
            "改于": format_file_mtime(&full),
        }))
    })
    .await;

    match out {
        Ok(Ok(v)) => json_ok(&v),
        Ok(Err(m)) => json_bad(&m),
        Err(e) => json_ok(&json!({"ok": false, "错误": e.to_string()})),
    }
}

// ── 11. /__map ───────────────────────────────────────────────────────

pub async fn get_map(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: OriginalUri,
) -> Response {
    let query = QueryParams::parse(uri.query());
    let lang = resolve_lang(&headers, &query);
    let per = query.get_usize(&["max", "per"], MAP_MAX, 1, MAP_MAX_CAP);
    let depth = query.get_usize(&["depth"], 0, 0, MAP_DEPTH_CAP);
    let budget = query.get_usize(&["budget"], MAP_BUDGET, 1000, MAP_BUDGET_CAP);
    let raw_dir = query.get_or_empty("dir").to_string();
    let raw_nb = query.get_or_empty("nb").to_string();

    let val = tokio::task::spawn_blocking(move || -> Value {
        let (mut only, sub) = state.registry.resolve_dir(&raw_dir);
        if only.is_none() {
            let picked = state.registry.pick_notebooks(&raw_nb);
            let raw_nb_trim = raw_nb.trim();
            if !raw_nb_trim.is_empty() && picked.is_empty() {
                return core_i18n::bad_json(&tf(
                    lang,
                    "没有叫「{n}」这个名字的笔记本",
                    &[("n", raw_nb_trim)],
                ));
            }
            if picked.len() == 1 {
                only = Some(picked[0].clone());
            } else if picked.len() < state.registry.online().len() {
                return map_join(&state, &picked, &sub, per, depth, budget, lang);
            }
        }
        if let Some(v) = only {
            return match state.map_payload(&v, &sub, per, depth, budget, lang) {
                Ok(res) => serde_json::to_value(&res).unwrap_or_else(|_| json!({"ok": true})),
                Err(err_val) => err_val,
            };
        }
        if !state.registry.is_multi() {
            let Some(main) = state.registry.main_vault() else {
                return core_i18n::bad_json(&t(lang, "还没有添加任何笔记本"));
            };
            return match state.map_payload(&main, &sub, per, depth, budget, lang) {
                Ok(res) => serde_json::to_value(&res).unwrap_or_else(|_| json!({"ok": true})),
                Err(err_val) => err_val,
            };
        }
        let all_online = state.registry.online();
        map_join(&state, &all_online, &sub, per, depth, budget, lang)
    })
    .await
    .unwrap_or_else(|e| json!({"ok": false, "错误": e.to_string()}));

    json_ok(&val)
}

fn map_join(
    state: &AppState,
    which: &[Arc<Vault>],
    sub: &str,
    per: usize,
    depth: usize,
    budget: usize,
    lang: Lang,
) -> Value {
    if which.is_empty() {
        return core_i18n::bad_json(&t(lang, "还没有添加任何笔记本"));
    }
    let share = (budget / which.len().max(1)).max(1000);
    let mut parts = Vec::new();
    let mut n_docs = 0usize;
    let mut n_dirs = 0usize;
    let mut cut = false;
    for v in which {
        if let Ok(d) = state.map_payload(v, sub, per, depth, share, lang) {
            parts.push(d.map);
            n_docs += d.doc_count;
            n_dirs += d.dir_count;
            cut = cut || d.truncated;
        }
    }
    json!({
        "ok": true,
        "地图": parts.join("\n"),
        "篇数": n_docs,
        "目录数": n_dirs,
        "截断": cut,
        "生成时间": chrono::Local::now().format("%Y-%m-%d %H:%M").to_string(),
    })
}

// ── 12. /__links ─────────────────────────────────────────────────────

pub async fn get_links(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: OriginalUri,
) -> Response {
    let query = QueryParams::parse(uri.query());
    let lang = resolve_lang(&headers, &query);
    let path_arg = query.get_or_empty("path").to_string();

    let out = tokio::task::spawn_blocking(move || -> Result<Value, Msg> {
        let (v, rel) = state.registry.resolve_path(&path_arg, lang)?;
        let _full = view_full(&v, &rel, lang)?;
        let (mut outs, mut backs) = core_index::links_for_doc(&v, &rel).map_err(|e| {
            let es = e.to_string();
            tf(lang, "fulltext.db 读不了：{e}（跑一次重扫）", &[("e", &es)])
        })?;
        for o in &mut outs {
            if o.kind == "路径" {
                o.target = state.registry.out_path(&v, &o.target);
            }
        }
        for b in &mut backs {
            b.source = state.registry.out_path(&v, &b.source);
        }
        Ok(json!({
            "ok": true,
            "路径": state.registry.out_path(&v, &rel),
            "出链": outs,
            "反链": backs,
        }))
    })
    .await;

    match out {
        Ok(Ok(v)) => json_ok(&v),
        Ok(Err(m)) => json_bad(&m),
        Err(e) => json_ok(&json!({"ok": false, "错误": e.to_string()})),
    }
}

// ── 13. /__recent ────────────────────────────────────────────────────

pub async fn get_recent(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: OriginalUri,
) -> Response {
    let query = QueryParams::parse(uri.query());
    let lang = resolve_lang(&headers, &query);
    let days = query.get_usize(&["days"], 7, 1, 365) as u32;
    let limit = query.get_usize(&["n", "limit"], 50, 1, 500);
    let raw_types = query
        .get_any(&["type", "types"])
        .unwrap_or("")
        .replace('，', ",");
    let types: Vec<String> = raw_types
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    let nb = query.get_or_empty("nb").to_string();

    let out = tokio::task::spawn_blocking(move || {
        recent_docs_all(&state.registry, days, limit, &types, &nb)
    })
    .await;

    match out {
        Ok(Ok(docs)) => json_ok(&json!({"ok": true, "文档": docs})),
        Ok(Err(e)) => {
            let es = e.to_string();
            json_bad(&tf(
                lang,
                "fulltext.db 读不了：{e}（跑一次重扫）",
                &[("e", &es)],
            ))
        }
        Err(e) => json_ok(&json!({"ok": false, "错误": e.to_string()})),
    }
}

// ── 14. /__meta ──────────────────────────────────────────────────────

pub async fn get_meta(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: OriginalUri,
) -> Response {
    let query = QueryParams::parse(uri.query());
    let lang = resolve_lang(&headers, &query);
    let path_arg = query.get_or_empty("path").to_string();

    let out = tokio::task::spawn_blocking(move || -> Result<Value, Msg> {
        let (v, rel) = state.registry.resolve_path(&path_arg, lang)?;
        let full = view_full(&v, &rel, lang)?;
        let low = full.to_string_lossy().to_ascii_lowercase();
        let kind = if low.ends_with(".md") {
            "md"
        } else if low.ends_with(".html") || low.ends_with(".htm") {
            "html"
        } else {
            classify_attachment_ext(&low).unwrap_or("")
        };
        let mut head = String::new();
        if kind == "md" {
            if let Ok(mut f) = open_regular_read(&full) {
                let mut buf = Vec::new();
                if (&mut f).take(20_000).read_to_end(&mut buf).is_ok() {
                    head = String::from_utf8_lossy(&buf).into_owned();
                }
            }
        }
        let generic = v.config().generic_titles;
        let title = title_of(&rel, &head, kind, &generic);
        let (mtime, size) = match fs::metadata(&full) {
            Ok(st) => (format_local_time(st.mtime()), st.len()),
            Err(_) => (String::new(), 0u64),
        };
        Ok(json!({
            "ok": true,
            "路径": state.registry.out_path(&v, &rel),
            "类型": kind,
            "标题": title,
            "改于": mtime,
            "大小": size,
        }))
    })
    .await;

    match out {
        Ok(Ok(v)) => json_ok(&v),
        Ok(Err(m)) => json_bad(&m),
        Err(e) => json_ok(&json!({"ok": false, "错误": e.to_string()})),
    }
}

// ── 15. /__changes ───────────────────────────────────────────────────

pub async fn get_changes(State(state): State<Arc<AppState>>, uri: OriginalUri) -> Response {
    let query = QueryParams::parse(uri.query());
    let since = query.get_u64(&["since", "after"], 0);
    let n = query.get_usize(&["n", "limit"], 200, 1, 1000);
    let nb = query.get_or_empty("nb").to_string();

    let val = tokio::task::spawn_blocking(move || {
        let which = state.registry.pick_notebooks(&nb);
        let multi = state.registry.is_multi();

        let enrich = |v: &Vault, mut entry: Value| -> Value {
            if let Some(obj) = entry.as_object_mut() {
                if let Some(p) = obj.get("路径").and_then(Value::as_str).map(str::to_string) {
                    obj.insert(
                        "路径".to_string(),
                        Value::String(state.registry.out_path(v, &p)),
                    );
                }
                if multi {
                    obj.insert("本".to_string(), Value::String(v.name()));
                }
            }
            entry
        };

        if which.len() == 1 {
            let v = &which[0];
            let rows: Vec<Value> = journal_read_values(&v.journal_path(), since, n)
                .unwrap_or_default()
                .into_iter()
                .map(|e| enrich(v, e))
                .collect();
            return json!({"ok": true, "流水": rows});
        }

        let mut rows: Vec<Value> = Vec::new();
        for v in &which {
            if let Ok(list) = journal_read_values(&v.journal_path(), since, n) {
                for e in list {
                    rows.push(enrich(v, e));
                }
            }
        }
        rows.sort_by(|a, b| {
            let ta = a.get("时间").and_then(Value::as_str).unwrap_or("");
            let tb = b.get("时间").and_then(Value::as_str).unwrap_or("");
            match (ta.is_empty(), tb.is_empty()) {
                (true, true) => std::cmp::Ordering::Equal,
                (true, false) => std::cmp::Ordering::Greater,
                (false, true) => std::cmp::Ordering::Less,
                (false, false) => tb.cmp(ta),
            }
        });
        rows.truncate(n);
        json!({"ok": true, "流水": rows})
    })
    .await
    .unwrap_or_else(|e| json!({"ok": false, "错误": e.to_string()}));

    json_ok(&val)
}

// ── 16. /__archives ──────────────────────────────────────────────────

pub async fn get_archives(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: OriginalUri,
) -> Response {
    let query = QueryParams::parse(uri.query());
    let lang = resolve_lang(&headers, &query);
    let raw = query.get_or_empty("path").trim().to_string();

    let out = tokio::task::spawn_blocking(move || -> Result<Value, Msg> {
        let (v, rel) = state.registry.resolve_path(&raw, lang)?;
        if rel.is_empty()
            || rel.starts_with('/')
            || rel.contains('\0')
            || rel.contains('\\')
            || rel.split('/').any(|s| s == "..")
        {
            return Err(t(lang, "路径不合法"));
        }
        for seg in rel.split('/') {
            if seg.is_empty() || seg == "." || seg_blocked(seg) {
                return Err(t(lang, "路径不合法"));
            }
        }
        if !rel.to_ascii_lowercase().ends_with(".md") {
            return Err(t(lang, "只有 md 能在门户里读源码"));
        }
        let full = realpath_lex(&v.root().join(&rel)).map_err(|_| t(lang, "路径不合法"))?;
        let real_root = v.real_root();
        if !is_strictly_within(&full, &real_root) {
            return Err(t(lang, "路径越出库根"));
        }
        let rel_real = full
            .strip_prefix(&real_root)
            .map_err(|_| t(lang, "路径越出库根"))?;
        for comp in rel_real.components() {
            match comp {
                Component::Normal(s) => {
                    if seg_blocked(&s.to_string_lossy()) {
                        return Err(t(lang, "路径不合法"));
                    }
                }
                _ => return Err(t(lang, "路径不合法")),
            }
        }
        let entries = list_archives(&real_root, &rel, &v.name());
        Ok(json!({"ok": true, "留档": entries}))
    })
    .await;

    match out {
        Ok(Ok(v)) => json_ok(&v),
        Ok(Err(m)) => json_bad(&m),
        Err(e) => json_ok(&json!({"ok": false, "错误": e.to_string()})),
    }
}

// ── 17. /__archive ───────────────────────────────────────────────────

pub async fn get_archive(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: OriginalUri,
) -> Response {
    let query = QueryParams::parse(uri.query());
    let lang = resolve_lang(&headers, &query);
    let name = query.get_or_empty("name").to_string();
    let nb = query.get("nb").map(str::to_string);

    let out = tokio::task::spawn_blocking(move || -> Result<Value, Msg> {
        let v = state.registry.resolve_nb_arg(nb.as_deref(), lang)?;
        let text = archive_read(&v.real_root(), &name).ok_or_else(|| t(lang, "没有这份留档"))?;
        Ok(json!({"ok": true, "名称": name, "正文": text}))
    })
    .await;

    match out {
        Ok(Ok(v)) => json_ok(&v),
        Ok(Err(m)) => json_bad(&m),
        Err(e) => json_ok(&json!({"ok": false, "错误": e.to_string()})),
    }
}

// ── 18. /__locate ────────────────────────────────────────────────────

pub async fn get_locate(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: OriginalUri,
) -> Response {
    let query = QueryParams::parse(uri.query());
    let lang = resolve_lang(&headers, &query);
    let raw = query.get_any(&["abs", "path"]).unwrap_or("").to_string();

    let out = tokio::task::spawn_blocking(move || -> Result<Value, Msg> {
        if raw.is_empty() || raw.contains('\0') {
            return Err(t(lang, "要一个绝对路径"));
        }
        let expanded = expand_tilde(&raw);
        if !expanded.is_absolute() {
            return Err(t(lang, "要一个绝对路径"));
        }
        let real = realpath_lex(&expanded).unwrap_or(expanded);

        let mut hit: Option<(Arc<Vault>, PathBuf, usize)> = None;
        for v in state.registry.all() {
            let root = v.real_root();
            let cand = if real == root {
                PathBuf::new()
            } else if is_strictly_within(&real, &root) {
                real.strip_prefix(&root).unwrap().to_path_buf()
            } else {
                continue;
            };
            let rlen = root.as_os_str().len();
            if hit.as_ref().is_none_or(|h| rlen > h.2) {
                hit = Some((v, cand, rlen));
            }
        }

        let Some((v, rel_pb, _)) = hit else {
            return Err(t(lang, "这份不在任何一个笔记本里"));
        };
        if !v.is_online() {
            let n = v.name();
            return Err(tf(
                lang,
                "笔记本「{n}」现在找不到，它的文件夹可能被挪走了",
                &[("n", &n)],
            ));
        }

        let mut segs = Vec::new();
        for comp in rel_pb.components() {
            match comp {
                Component::Normal(s) => {
                    let seg = s.to_string_lossy();
                    if seg_blocked(&seg) {
                        return Err(t(lang, "路径不合法"));
                    }
                    segs.push(seg.into_owned());
                }
                _ => return Err(t(lang, "路径不合法")),
            }
        }
        let rel = segs.join("/");
        let external = state.registry.out_path(&v, &rel);
        let final_path = if !external.is_empty() {
            external
        } else if state.registry.is_multi() {
            v.name()
        } else {
            String::new()
        };
        Ok(json!({
            "ok": true,
            "本": v.name(),
            "路径": final_path,
        }))
    })
    .await;

    match out {
        Ok(Ok(v)) => json_ok(&v),
        Ok(Err(m)) => json_bad(&m),
        Err(e) => json_ok(&json!({"ok": false, "错误": e.to_string()})),
    }
}

fn expand_tilde(p: &str) -> PathBuf {
    if p == "~" {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(p))
    } else if let Some(rest) = p.strip_prefix("~/") {
        std::env::var_os("HOME")
            .map(|h| PathBuf::from(h).join(rest))
            .unwrap_or_else(|| PathBuf::from(p))
    } else {
        PathBuf::from(p)
    }
}

// ── 19. /__current ───────────────────────────────────────────────────

pub async fn get_current(State(state): State<Arc<AppState>>) -> Response {
    let guard = state
        .portal_state
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let age = if guard.updated_at > 0.0 {
        Some(now_unix_secs() - guard.updated_at)
    } else {
        None
    };
    let open = !guard.state.is_empty() && age.is_some_and(|a| a < 30.0);
    let secs_ago = age.map(|a| (a * 10.0).round() / 10.0);
    json_ok(&json!({
        "ok": true,
        "门户开着": open,
        "状态": guard.state,
        "秒前": secs_ago,
    }))
}

// ── 20. /__config ────────────────────────────────────────────────────

pub async fn get_config(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: OriginalUri,
) -> Response {
    let query = QueryParams::parse(uri.query());
    let lang = resolve_lang(&headers, &query);
    let nb = query.get("nb").map(str::to_string);

    let out = tokio::task::spawn_blocking(move || -> Result<Value, Msg> {
        let v = state.registry.resolve_nb_arg(nb.as_deref(), lang)?;
        let path = v.config_path();
        let (cfg_val, problems) = load_config(&path, lang);
        let exists = path.exists();
        let mut notes = Map::new();
        if exists {
            if let Ok(raw_str) = read_regular_to_string(&path) {
                if let Ok(Value::Object(raw_obj)) = serde_json::from_str::<Value>(&raw_str) {
                    for (k, val) in raw_obj {
                        if k.starts_with('_') {
                            notes.insert(k, val);
                        }
                    }
                }
            }
        }
        Ok(json!({
            "配置": cfg_val,
            "默认值": Config::default_json(),
            "可编辑": EDITABLE,
            "问题": problems,
            "文件存在": exists,
            "状态": state.status_json(),
            "笔记本": v.name(),
            "说明": Value::Object(notes),
        }))
    })
    .await;

    match out {
        Ok(Ok(v)) => json_ok(&v),
        Ok(Err(m)) => json_bad(&m),
        Err(e) => json_ok(&json!({"ok": false, "错误": e.to_string()})),
    }
}

// ── 21. /__profile ───────────────────────────────────────────────────

pub async fn get_profile(State(state): State<Arc<AppState>>) -> Response {
    let val = tokio::task::spawn_blocking(move || state.profile_view_json())
        .await
        .unwrap_or_else(|e| json!({"ok": false, "错误": e.to_string()}));
    json_ok(&val)
}

// ── 22. /__avatar ────────────────────────────────────────────────────

pub async fn get_avatar(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: OriginalUri,
) -> Response {
    let query = QueryParams::parse(uri.query());
    let lang = resolve_lang(&headers, &query);
    let res = tokio::task::spawn_blocking(move || state.avatar_bytes()).await;
    match res {
        Ok(Some((bytes, ctype))) => bytes_response(StatusCode::OK, ctype, bytes),
        _ => deny_json(StatusCode::NOT_FOUND, &t(lang, "还没设过头像")),
    }
}

// ── 23. /__agent_setup ───────────────────────────────────────────────

pub async fn get_agent_setup(State(state): State<Arc<AppState>>) -> Response {
    let val = tokio::task::spawn_blocking(move || state.agent_setup_view_json(None))
        .await
        .unwrap_or_else(|e| json!({"ok": false, "错误": e.to_string()}));
    json_ok(&val)
}

// ── 24. /__fonts ─────────────────────────────────────────────────────

pub async fn get_fonts(State(state): State<Arc<AppState>>) -> Response {
    let support = state.support_dir.clone();
    let val = tokio::task::spawn_blocking(move || fonts_view(&support))
        .await
        .unwrap_or_else(|_| json!({"pmingliu": {"available": false, "source": null}}));
    json_ok(&val)
}

// ── 25. /__font/pmingliu（流式分块传输，HEAD 免读，带 86400s 私有缓存） ──

pub async fn get_font_pmingliu(
    State(state): State<Arc<AppState>>,
    method: Method,
    headers: HeaderMap,
    uri: OriginalUri,
) -> Response {
    let query = QueryParams::parse(uri.query());
    let lang = resolve_lang(&headers, &query);
    let head_only = method == Method::HEAD;
    let support = state.support_dir.clone();

    let res = tokio::task::spawn_blocking(move || -> Option<(u64, Option<fs::File>)> {
        let path = pmingliu_ttf_path(&support)?;
        let f = open_regular_read(&path).ok()?;
        let size = f.metadata().ok()?.len();
        if head_only {
            return Some((size, None));
        }
        Some((size, Some(f)))
    })
    .await;

    match res {
        Ok(Some((size, file_opt))) => {
            let body = match file_opt {
                Some(file) => stream_file_body(file, size),
                None => Body::empty(),
            };
            let mut resp = Response::new(body);
            *resp.status_mut() = StatusCode::OK;
            let h = resp.headers_mut();
            h.insert(CONTENT_TYPE, HeaderValue::from_static("font/ttf"));
            h.insert(
                CONTENT_LENGTH,
                HeaderValue::from_str(&size.to_string()).unwrap(),
            );
            h.insert(
                CACHE_CONTROL,
                HeaderValue::from_static("private, max-age=86400"),
            );
            h.insert(HEADER_NOSNIFF, HeaderValue::from_static("nosniff"));
            resp
        }
        _ => deny_json(StatusCode::NOT_FOUND, &t(lang, "本机没有新细明体")),
    }
}

// ── 26a. /__extdoc（需 token!） ──────────────────────────────────────

pub async fn get_extdoc(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: OriginalUri,
) -> Response {
    let query = QueryParams::parse(uri.query());
    let lang = resolve_lang(&headers, &query);
    if let Err(resp) = require_token(&state, &headers, lang) {
        return resp;
    }
    let eid = query.get_or_empty("id").to_string();

    let out = tokio::task::spawn_blocking(move || -> Result<Value, Msg> {
        let ent = state
            .ext_docs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&eid)
            .ok_or_else(|| t(lang, "这份没登记过，重新拖一次"))?;
        let mut f = open_regular_read(&ent.path).map_err(|e| {
            let es = e.to_string();
            tf(lang, "读不了：{e}", &[("e", &es)])
        })?;
        let meta = f.metadata().map_err(|e| {
            let es = e.to_string();
            tf(lang, "读不了：{e}", &[("e", &es)])
        })?;
        let mut raw = Vec::new();
        (&mut f)
            .take(EXT_MAX as u64)
            .read_to_end(&mut raw)
            .map_err(|e| {
                let es = e.to_string();
                tf(lang, "读不了：{e}", &[("e", &es)])
            })?;
        let text = String::from_utf8_lossy(&raw).into_owned();
        Ok(json!({
            "ok": true,
            "id": eid,
            "名称": ent.name,
            "路径": ent.path.to_string_lossy(),
            "正文": text,
            "字节": meta.len(),
            "改于": format_local_time(meta.mtime()),
        }))
    })
    .await;

    match out {
        Ok(Ok(v)) => json_ok(&v),
        Ok(Err(m)) => json_bad(&m),
        Err(e) => json_ok(&json!({"ok": false, "错误": e.to_string()})),
    }
}

// ── 26b. /__extasset（需 token!） ────────────────────────────────────

pub async fn get_extasset(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: OriginalUri,
) -> Response {
    let query = QueryParams::parse(uri.query());
    let lang = resolve_lang(&headers, &query);
    if let Err(resp) = require_token(&state, &headers, lang) {
        return resp;
    }
    let eid = query.get_or_empty("id").to_string();
    let rel = query.get_or_empty("rel").to_string();

    let out = tokio::task::spawn_blocking(move || -> Result<(Vec<u8>, &'static str), Msg> {
        let ent = state
            .ext_docs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&eid)
            .ok_or_else(|| t(lang, "这份没登记过，重新拖一次"))?;
        if rel.is_empty() || rel.contains('\0') || Path::new(&rel).is_absolute() {
            return Err(t(lang, "路径不合法"));
        }
        let parent = ent.path.parent().ok_or_else(|| t(lang, "路径不合法"))?;
        let base = realpath_lex(parent).map_err(|_| t(lang, "路径不合法"))?;
        let full = realpath_lex(&base.join(&rel)).map_err(|_| t(lang, "路径不合法"))?;
        if !is_strictly_within(&full, &base) {
            return Err(t(lang, "这张图不在文档旁边"));
        }
        let ctype = ext_img_ctype(&full).ok_or_else(|| t(lang, "只认图片"))?;
        let meta = fs::metadata(&full).map_err(|_| t(lang, "这张图不在了"))?;
        if !meta.is_file() {
            return Err(t(lang, "这张图不在了"));
        }
        if meta.len() > EXT_ASSET_MAX as u64 {
            return Err(t(lang, "这张图太大了"));
        }
        let bytes = read_regular_bytes(&full).map_err(|e| {
            let es = e.to_string();
            tf(lang, "读不了：{e}", &[("e", &es)])
        })?;
        Ok((bytes, ctype))
    })
    .await;

    match out {
        Ok(Ok((bytes, ctype))) => bytes_response(StatusCode::OK, ctype, bytes),
        Ok(Err(m)) => deny_json(StatusCode::NOT_FOUND, &m),
        Err(e) => json_ok(&json!({"ok": false, "错误": e.to_string()})),
    }
}

// ── 27. 库内静态文件回落（GET / HEAD） ───────────────────────────────

fn resolve_static_target(state: &AppState, raw_url_path: &str) -> Option<PathBuf> {
    let decoded = percent_decode_str(raw_url_path).decode_utf8().ok()?;
    let mut segs: Vec<&str> = Vec::new();
    for seg in decoded.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." || seg.contains('\0') || seg.contains('\\') || seg_blocked(seg) {
            return None;
        }
        segs.push(seg);
    }

    let vault = if state.registry.is_multi() {
        if segs.is_empty() {
            return None;
        }
        let nb_seg = segs.remove(0);
        let v = state.registry.get_by_name(nb_seg)?;
        if !v.is_online() {
            return None;
        }
        v
    } else {
        let v = state.registry.main_vault()?;
        if !v.is_online() {
            return None;
        }
        v
    };

    let real_root = vault.real_root();
    if segs.is_empty() {
        return Some(real_root);
    }
    let mut joined = vault.root();
    for seg in &segs {
        joined.push(seg);
    }
    let full = realpath_lex(&joined).ok()?;
    if !(full == real_root || is_strictly_within(&full, &real_root)) {
        return None;
    }
    if full != real_root {
        let rel_real = full.strip_prefix(&real_root).ok()?;
        for comp in rel_real.components() {
            match comp {
                Component::Normal(s) => {
                    if seg_blocked(&s.to_string_lossy()) {
                        return None;
                    }
                }
                _ => return None,
            }
        }
    }
    Some(full)
}

pub async fn fallback_handler(
    State(state): State<Arc<AppState>>,
    method: Method,
    uri: OriginalUri,
) -> Response {
    if method != Method::GET && method != Method::HEAD {
        return not_found_response();
    }
    let head_only = method == Method::HEAD;
    let url_path = uri.path().to_string();

    let res = tokio::task::spawn_blocking(move || -> Option<(PathBuf, u64, Option<fs::File>)> {
        let mut target = resolve_static_target(&state, &url_path)?;
        if target.is_dir() {
            if !url_path.ends_with('/') {
                return None;
            }
            let mut found = None;
            for idx_name in ["index.html", "index.htm"] {
                let cand = target.join(idx_name);
                if fs::metadata(&cand).is_err() {
                    continue;
                }
                let cand_url = format!("{url_path}{idx_name}");
                let checked = resolve_static_target(&state, &cand_url)?;
                if fs::metadata(&checked).map(|m| m.is_file()).unwrap_or(false) {
                    found = Some(checked);
                    break;
                }
            }
            target = found?;
        }

        // 只开普通文件：遇到 FIFO / socket / 设备 / 目录立即失败不阻塞
        let f = open_regular_read(&target).ok()?;
        let size = f.metadata().ok()?.len();
        if head_only {
            return Some((target, size, None));
        }
        Some((target, size, Some(f)))
    })
    .await;

    match res {
        Ok(Some((target, size, file_opt))) => {
            let ctype = static_content_type(&target);
            let body = match file_opt {
                Some(file) => stream_file_body(file, size),
                None => Body::empty(),
            };
            let mut resp = Response::new(body);
            *resp.status_mut() = StatusCode::OK;
            let h = resp.headers_mut();
            if let Ok(v) = HeaderValue::from_str(&ctype) {
                h.insert(CONTENT_TYPE, v);
            }
            h.insert(
                CONTENT_LENGTH,
                HeaderValue::from_str(&size.to_string()).unwrap(),
            );
            if is_mutable_static_ext(&target) {
                h.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
            }
            h.insert(HEADER_NOSNIFF, HeaderValue::from_static("nosniff"));
            resp
        }
        _ => not_found_response(),
    }
}

/// 当请求命中仅支持其他 HTTP 方法的路由（如 `POST /__pulse`）时，保持与 `portal_server.py` 一致的 404 响应。
pub async fn method_not_allowed_handler(method: Method) -> Response {
    if method == Method::POST {
        return not_found_response();
    }
    let mut resp = Response::new(Body::from("method not allowed"));
    *resp.status_mut() = StatusCode::METHOD_NOT_ALLOWED;
    resp.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    resp.headers_mut()
        .insert(HEADER_NOSNIFF, HeaderValue::from_static("nosniff"));
    resp
}
