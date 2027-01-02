//! 在线 HTTP 客户端与本机门户服务自动发现（`AMNOTE_PORT` → `portal.port` → 扫 `8870..=8900`）。

use std::env;
use std::fs;
use std::io::Read;
use std::time::Duration;

use reqwest::blocking::Client;
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, CONTENT_TYPE};
use serde_json::{json, Value};

use crate::common::{
    clean, nb_have, port_file_path, read_token, take_chars, token_file_path, vault_hit, CliError,
    EXIT_REJECTED, EXIT_UNAVAILABLE, EXIT_USAGE, SCAN_FROM, SCAN_TO,
};

const PROBE_BODY_LIMIT: u64 = 200_000;

/// 一个正在运行的本机 AM·Note 门户服务客户端。
#[derive(Debug)]
pub struct OnlineClient {
    #[allow(dead_code)]
    pub port: u16,
    pub root: String,
    pub agent: String,
    pub base: String,
    pub last_raw: String,
    pub st: Value,
    http: Client,
}

fn build_http_client(timeout: Duration) -> Result<Client, CliError> {
    Client::builder()
        .no_proxy()
        .timeout(timeout)
        .connect_timeout(timeout.min(Duration::from_secs(3)))
        .build()
        .map_err(|e| CliError::fail(format!("初始化 HTTP 客户端失败：{e}"), EXIT_UNAVAILABLE))
}

impl OnlineClient {
    pub fn new(port: u16, root: String, agent: String, st: Value) -> Result<Self, CliError> {
        let http = build_http_client(Duration::from_secs(30))?;
        Ok(Self {
            port,
            root,
            agent,
            base: format!("http://127.0.0.1:{port}"),
            last_raw: String::new(),
            st: if st.is_object() { st } else { json!({}) },
            http,
        })
    }

    fn call(
        &mut self,
        route: &str,
        params: &[(&str, Option<&str>)],
        payload: Option<&Value>,
    ) -> Result<Value, CliError> {
        let url = format!("{}{}", self.base, route);
        let query_pairs: Vec<(&str, &str)> = params
            .iter()
            .filter_map(|(k, v)| v.filter(|s| !s.is_empty()).map(|s| (*k, s)))
            .collect();

        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT, HeaderValue::from_static("application/json"));

        let req = if let Some(body) = payload {
            let tok = read_token();
            if tok.is_empty() {
                return Err(CliError::fail(
                    format!(
                        "找不到口令文件（{}）。AM·Note 正开着吗？",
                        token_file_path().display()
                    ),
                    EXIT_UNAVAILABLE,
                ));
            }
            headers.insert(
                CONTENT_TYPE,
                HeaderValue::from_static("application/json; charset=utf-8"),
            );
            let tok_val = HeaderValue::from_str(&tok).map_err(|_| {
                CliError::fail("口令文件包含非法 HTTP 头字符。", EXIT_UNAVAILABLE)
            })?;
            headers.insert("X-AMN-Token", tok_val);

            let who = clean(&self.agent, 40);
            if let Ok(agent_val) = HeaderValue::from_bytes(who.as_bytes()) {
                headers.insert("X-AMN-Agent", agent_val);
            }

            let encoded = serde_json::to_vec(body)
                .map_err(|e| CliError::fail(format!("序列化请求失败：{e}"), EXIT_USAGE))?;
            self.http
                .post(&url)
                .query(&query_pairs)
                .headers(headers)
                .body(encoded)
        } else {
            self.http.get(&url).query(&query_pairs).headers(headers)
        };

        let resp = req.send().map_err(|_| CliError::unreachable(&url))?;
        let text = resp.text().map_err(|_| CliError::unreachable(&url))?;
        self.last_raw = text.clone();

        serde_json::from_str::<Value>(&text).map_err(|_| {
            CliError::fail(
                format!("服务返回的不是 JSON：{}", take_chars(&text, 200)),
                EXIT_REJECTED,
            )
        })
    }

    pub fn get(&mut self, route: &str, params: &[(&str, Option<&str>)]) -> Result<Value, CliError> {
        self.call(route, params, None)
    }

    pub fn post(&mut self, route: &str, payload: &Value) -> Result<Value, CliError> {
        self.call(route, &[], Some(payload))
    }

    // ── 全部 HTTP 路由 ──────────────────────────────────────────────

    pub fn status(&mut self) -> Result<Value, CliError> {
        self.get("/__status", &[])
    }

    pub fn notebooks(&mut self) -> Result<Value, CliError> {
        self.get("/__notebooks", &[])
    }

    #[allow(clippy::too_many_arguments)]
    pub fn search(
        &mut self,
        q: &str,
        n: Option<usize>,
        offset: Option<usize>,
        dir: Option<&str>,
        doc_type: Option<&str>,
        since: Option<&str>,
        sort: Option<&str>,
        nb: Option<&str>,
    ) -> Result<Value, CliError> {
        let n_s = n.map(|v| v.to_string());
        let off_s = offset.map(|v| v.to_string());
        self.get(
            "/__search",
            &[
                ("q", Some(q)),
                ("n", n_s.as_deref()),
                ("offset", off_s.as_deref()),
                ("dir", dir),
                ("type", doc_type),
                ("since", since),
                ("sort", sort),
                ("nb", nb),
            ],
        )
    }

    pub fn map(
        &mut self,
        dir: Option<&str>,
        max: Option<usize>,
        depth: Option<usize>,
        budget: Option<usize>,
        nb: Option<&str>,
    ) -> Result<Value, CliError> {
        let max_s = max.map(|v| v.to_string());
        let depth_s = depth.map(|v| v.to_string());
        let budget_s = budget.map(|v| v.to_string());
        self.get(
            "/__map",
            &[
                ("dir", dir),
                ("max", max_s.as_deref()),
                ("depth", depth_s.as_deref()),
                ("budget", budget_s.as_deref()),
                ("nb", nb),
            ],
        )
    }

    pub fn read(
        &mut self,
        path: &str,
        section: Option<&str>,
        lines: Option<&str>,
    ) -> Result<Value, CliError> {
        self.get(
            "/__raw",
            &[("path", Some(path)), ("section", section), ("lines", lines)],
        )
    }

    pub fn outline(&mut self, path: &str) -> Result<Value, CliError> {
        self.get("/__outline", &[("path", Some(path))])
    }

    pub fn tree(&mut self) -> Result<Value, CliError> {
        self.get("/__tree", &[])
    }

    pub fn recent(
        &mut self,
        days: Option<u32>,
        n: Option<usize>,
        doc_type: Option<&str>,
        nb: Option<&str>,
    ) -> Result<Value, CliError> {
        let days_s = days.map(|v| v.to_string());
        let n_s = n.map(|v| v.to_string());
        self.get(
            "/__recent",
            &[
                ("days", days_s.as_deref()),
                ("n", n_s.as_deref()),
                ("type", doc_type),
                ("nb", nb),
            ],
        )
    }

    pub fn links(&mut self, path: &str) -> Result<Value, CliError> {
        self.get("/__links", &[("path", Some(path))])
    }

    pub fn save(&mut self, payload: &Value) -> Result<Value, CliError> {
        self.post("/__save", payload)
    }

    pub fn trash(&mut self, path: &str) -> Result<Value, CliError> {
        self.post("/__trash", &json!({"路径": path}))
    }

    pub fn agent_setup(
        &mut self,
        action: Option<&str>,
        nb: Option<&str>,
    ) -> Result<Value, CliError> {
        if let Some(act) = action {
            let mut req = json!({"动作": act});
            if let Some(n) = nb.filter(|s| !s.is_empty()) {
                req["nb"] = json!(n);
            }
            self.post("/__agent_setup", &req)
        } else {
            self.get("/__agent_setup", &[])
        }
    }
}

/// 探测某个端口上是否跑着 AM·Note 门户服务；是则返回它的 `/__status` JSON。
pub fn probe_port(port: u16, timeout: Duration) -> Option<Value> {
    let client = Client::builder()
        .no_proxy()
        .timeout(timeout)
        .connect_timeout(timeout)
        .build()
        .ok()?;
    let url = format!("http://127.0.0.1:{port}/__status");
    let resp = client
        .get(&url)
        .header(ACCEPT, "application/json")
        .send()
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let mut bytes = Vec::new();
    resp.take(PROBE_BODY_LIMIT).read_to_end(&mut bytes).ok()?;
    let val: Value = serde_json::from_slice(&bytes).ok()?;
    let has_root = val
        .get("库根")
        .and_then(Value::as_str)
        .map(|s| !s.is_empty())
        .unwrap_or(false);
    if val.is_object() && has_root {
        Some(val)
    } else {
        None
    }
}

/// 自动发现服务着目标库的本机门户。
///
/// 严格顺序：`AMNOTE_PORT`（探不到或库不对立即报错，绝不回退）→ `portal.port` → 扫 `8870..=8900`（仅当目标库已知）。
pub fn discover(vault: &str, agent: &str) -> Result<Option<OnlineClient>, CliError> {
    let env_port = env::var("AMNOTE_PORT").unwrap_or_default();
    let env_port = env_port.trim();
    if !env_port.is_empty() {
        let port: u16 = env_port
            .parse::<u16>()
            .ok()
            .filter(|&p| p > 0)
            .ok_or_else(|| CliError::fail(format!("AMNOTE_PORT 不是数字：{env_port}"), EXIT_USAGE))?;
        let Some(st) = probe_port(port, Duration::from_secs(3)) else {
            return Err(CliError::fail(
                format!("AMNOTE_PORT={env_port} 上没有 AM·Note 服务"),
                EXIT_UNAVAILABLE,
            ));
        };
        if !vault_hit(&st, vault) {
            let root = st.get("库根").and_then(Value::as_str).unwrap_or("?");
            let rows = st
                .get("笔记本")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            return Err(CliError::fail(
                format!(
                    "AMNOTE_PORT={env_port} 上那个服务开的是别的库（{root}）。{}",
                    nb_have(rows)
                ),
                EXIT_UNAVAILABLE,
            ));
        }
        let root = st
            .get("库根")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(vault)
            .to_string();
        return Ok(Some(OnlineClient::new(port, root, agent.to_string(), st)?));
    }

    let file_port: u16 = fs::read_to_string(port_file_path())
        .ok()
        .and_then(|s| s.trim().parse::<u16>().ok())
        .unwrap_or(0);
    if file_port > 0 {
        if let Some(st) = probe_port(file_port, Duration::from_secs(3)) {
            if vault_hit(&st, vault) {
                let root = st
                    .get("库根")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(vault)
                    .to_string();
                return Ok(Some(OnlineClient::new(
                    file_port,
                    root,
                    agent.to_string(),
                    st,
                )?));
            }
        }
    }

    if !vault.is_empty() {
        for p in SCAN_FROM..=SCAN_TO {
            if p == file_port {
                continue;
            }
            if let Some(st) = probe_port(p, Duration::from_millis(800)) {
                if vault_hit(&st, vault) {
                    let root = st
                        .get("库根")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(vault)
                        .to_string();
                    return Ok(Some(OnlineClient::new(p, root, agent.to_string(), st)?));
                }
            }
        }
    }

    Ok(None)
}
