//! MCP stdio JSON-RPC 2.0 服务（逐行读取 stdin，支持单对象与数组批量请求，通知不回包）。

use std::io::{self, BufRead, Write};

use serde_json::{json, Value};

use crate::cli_cmds::{
    render_links, render_notebooks, render_outline, render_recent, render_search, NO_STAMP_MCP,
};
use crate::common::{clean, CliError, VERSION};
use crate::source::{
    make_source, nb_query, need_ok, new_path, stamp_of, stamp_seen, DataSource,
};

pub const MCP_PROTOCOLS: &[&str] = &["2024-11-05", "2025-03-26", "2025-06-18"];
pub const MCP_LATEST: &str = "2025-06-18";

const NB_PATH_TIP: &str = "多笔记本时路径以笔记本名开头（工作/会议/周会.md），先用 list_notebooks 看有哪些本；只有一本时不带前缀。";
const NB_ARG_TIP: &str = "只看这一个笔记本（名字，见 list_notebooks）；不给就是全部。";

/// 返回全部 9 个 MCP 工具定义（与 `src/amnote_cli.py` 的 `TOOLS` 逐条对齐）。
pub fn mcp_tools() -> Value {
    json!([
        {
            "name": "list_notebooks",
            "description": "有哪些笔记本（名字、颜色、状态、收录多少篇、哪本是默认、文件夹在哪）。多于一本时，别的工具里的路径都以笔记本名开头，先看这个。",
            "inputSchema": {"type": "object", "properties": {}, "required": []}
        },
        {
            "name": "search_notes",
            "description": "在笔记库里全文搜索，返回命中的路径、标题和带行号的片段。几个笔记本时默认全搜，结果路径带笔记本名。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "关键词，空格分开就是 AND。"},
                    "limit": {"type": "integer", "default": 10, "description": "最多返回几条，默认 10。"},
                    "notebook": {"type": "string", "description": NB_ARG_TIP},
                    "dir": {"type": "string", "description": "只搜这个库相对目录。"},
                    "type": {"type": "string", "description": "只搜这些类型，逗号分开：md,html,pdf,xlsx,csv。"},
                    "since": {"type": "string", "description": "最近 N 天（写数字）或某天起（2026-09-01）。"}
                },
                "required": ["query"]
            }
        },
        {
            "name": "note_map",
            "description": "笔记库地图：目录结构 ＋ 每篇的标题和一句话。先看它再搜。几个笔记本时一本一节。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "dir": {"type": "string", "description": "只画这个目录。"},
                    "max_per_folder": {"type": "integer", "default": 20, "description": "每个目录最多列几篇，默认 20。"},
                    "notebook": {"type": "string", "description": NB_ARG_TIP}
                },
                "required": []
            }
        },
        {
            "name": "read_note",
            "description": format!("读一份笔记的源码。可以只读某一节或某几行。{NB_PATH_TIP}"),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": format!("库相对路径，如 笔记/周末计划.md。{NB_PATH_TIP}")},
                    "section": {"type": "string", "description": "只读这个标题下的一节。"},
                    "lines": {"type": "string", "description": "只读这几行，写成 A-B。"}
                },
                "required": ["path"]
            }
        },
        {
            "name": "note_outline",
            "description": format!("一份笔记的标题大纲（级别、文本、行号）和字数。{NB_PATH_TIP}"),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": format!("库相对路径。{NB_PATH_TIP}")}
                },
                "required": ["path"]
            }
        },
        {
            "name": "recent_notes",
            "description": "最近改动过的笔记，按时间倒序。几个笔记本时几本合起来排。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "days": {"type": "integer", "default": 7, "description": "往回看几天，默认 7。"},
                    "limit": {"type": "integer", "default": 30, "description": "最多返回几条，默认 30。"},
                    "notebook": {"type": "string", "description": NB_ARG_TIP}
                },
                "required": []
            }
        },
        {
            "name": "note_links",
            "description": format!("一份笔记的出链和反链（谁引用了它）。{NB_PATH_TIP}"),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": format!("库相对路径。{NB_PATH_TIP}")}
                },
                "required": ["path"]
            }
        },
        {
            "name": "create_note",
            "description": "新建一份笔记。不覆盖已有的文件。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "title": {"type": "string", "description": "标题，会当成文件名。"},
                    "body": {"type": "string", "description": "Markdown 正文。"},
                    "dir": {"type": "string", "description": "放进哪个目录，不给就放随手记目录。"},
                    "notebook": {"type": "string", "description": "落到哪个笔记本（名字，见 list_notebooks）；不给就是默认那本。"}
                },
                "required": ["title", "body"]
            }
        },
        {
            "name": "save_note",
            "description": format!("整篇覆写一份已有的笔记。**先 read_note 拿到全文**，改完整篇写回；没读过就写会被拒。别人在这期间改过也会拒绝，除非 force。{NB_PATH_TIP}"),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": format!("库相对路径。{NB_PATH_TIP}")},
                    "body": {"type": "string", "description": "新的整篇正文。"},
                    "based": {"type": "string", "description": "你读到的那一版的「改于」；不给就用上次 read_note 记下的那个。"},
                    "force": {"type": "boolean", "default": false, "description": "冲突时也照写，默认 false。"}
                },
                "required": ["path", "body"]
            }
        }
    ])
}

/// 数据源提供者抽象：线上走在线探测+离线回退，测试可直接注入离线/内存数据源。
pub trait SourceProvider {
    fn get_source(&mut self) -> Result<&mut DataSource, CliError>;
    fn invalidate(&mut self);
}

/// 默认懒加载数据源：当前处于离线或未连接时，每次调用都会重试发现门户服务。
pub struct LazySourceProvider {
    vault: String,
    agent: String,
    cached: Option<DataSource>,
}

impl LazySourceProvider {
    pub fn new(vault: String, agent: String) -> Self {
        Self {
            vault,
            agent,
            cached: None,
        }
    }
}

impl SourceProvider for LazySourceProvider {
    fn get_source(&mut self) -> Result<&mut DataSource, CliError> {
        let need_refresh = match &self.cached {
            None => true,
            Some(src) => src.is_offline(),
        };
        if need_refresh {
            match make_source(&self.vault, &self.agent, "search", true) {
                Ok(src) => self.cached = Some(src),
                Err(e) => {
                    self.cached = None;
                    return Err(e);
                }
            }
        }
        Ok(self.cached.as_mut().unwrap())
    }

    fn invalidate(&mut self) {
        self.cached = None;
    }
}

fn mcp_text(text: impl Into<String>, is_error: bool) -> Value {
    let t = text.into();
    if is_error {
        json!({"content": [{"type": "text", "text": t}], "isError": true})
    } else {
        json!({"content": [{"type": "text", "text": t}]})
    }
}

fn opt_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn opt_usize(args: &Value, key: &str) -> Option<usize> {
    match args.get(key) {
        Some(Value::Number(n)) => n.as_u64().map(|v| v as usize),
        Some(Value::String(s)) => s.trim().parse::<usize>().ok(),
        _ => None,
    }
}

fn opt_u32(args: &Value, key: &str) -> Option<u32> {
    match args.get(key) {
        Some(Value::Number(n)) => n.as_u64().map(|v| v.min(u32::MAX as u64) as u32),
        Some(Value::String(s)) => s.trim().parse::<u32>().ok(),
        _ => None,
    }
}

/// 执行单次 `tools/call`。不认识的工具名返回 `None`（外层回 JSON-RPC `-32602`）。
pub fn mcp_call<P: SourceProvider>(
    provider: &mut P,
    name: &str,
    raw_args: Option<&Value>,
) -> Option<Value> {
    let empty = json!({});
    let args = raw_args.filter(|v| v.is_object()).unwrap_or(&empty);

    // 先检查工具名是否存在（未知工具名不触发数据源连接，立刻报 -32602）
    let known = matches!(
        name,
        "list_notebooks"
            | "search_notes"
            | "note_map"
            | "read_note"
            | "note_outline"
            | "recent_notes"
            | "note_links"
            | "create_note"
            | "save_note"
    );
    if !known {
        return None;
    }

    let result = (|| -> Result<Value, CliError> {
        let src = provider.get_source()?;
        match name {
            "list_notebooks" => {
                let d = src.notebooks()?;
                need_ok(&d)?;
                Ok(mcp_text(render_notebooks(&d), false))
            }
            "search_notes" => {
                let q = args.get("query").and_then(Value::as_str).unwrap_or("");
                let limit = opt_usize(args, "limit").filter(|&v| v > 0).unwrap_or(10);
                let nb = nb_query(src, opt_str(args, "notebook"))?;
                let d = src.search(
                    q,
                    Some(limit),
                    None,
                    opt_str(args, "dir"),
                    opt_str(args, "type"),
                    opt_str(args, "since"),
                    None,
                    nb.as_deref(),
                )?;
                need_ok(&d)?;
                Ok(mcp_text(render_search(&d), false))
            }
            "note_map" => {
                let nb = nb_query(src, opt_str(args, "notebook"))?;
                let d = src.map(
                    opt_str(args, "dir"),
                    opt_usize(args, "max_per_folder"),
                    None,
                    None,
                    nb.as_deref(),
                )?;
                need_ok(&d)?;
                let text = d.get("地图").and_then(Value::as_str).unwrap_or("");
                Ok(mcp_text(text, false))
            }
            "read_note" => {
                let path = args.get("path").and_then(Value::as_str).unwrap_or("");
                let d = src.read(path, opt_str(args, "section"), opt_str(args, "lines"))?;
                need_ok(&d)?;
                let actual = d
                    .get("路径")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(path);
                stamp_seen(src, actual, d.get("改于").and_then(Value::as_str));
                let body = d.get("正文").and_then(Value::as_str).unwrap_or("");
                Ok(mcp_text(body, false))
            }
            "note_outline" => {
                let path = args.get("path").and_then(Value::as_str).unwrap_or("");
                let d = src.outline(path)?;
                need_ok(&d)?;
                Ok(mcp_text(render_outline(&d), false))
            }
            "recent_notes" => {
                let days = opt_u32(args, "days").filter(|&v| v > 0).unwrap_or(7);
                let limit = opt_usize(args, "limit").filter(|&v| v > 0).unwrap_or(30);
                let nb = nb_query(src, opt_str(args, "notebook"))?;
                let d = src.recent(Some(days), Some(limit), None, nb.as_deref())?;
                need_ok(&d)?;
                Ok(mcp_text(render_recent(&d), false))
            }
            "note_links" => {
                let path = args.get("path").and_then(Value::as_str).unwrap_or("");
                let d = src.links(path)?;
                need_ok(&d)?;
                Ok(mcp_text(render_links(&d), false))
            }
            "create_note" => {
                let title = args.get("title").and_then(Value::as_str).unwrap_or("");
                let rel = new_path(src, title, opt_str(args, "dir"), opt_str(args, "notebook"))?;
                let Some(body) = args.get("body").and_then(Value::as_str) else {
                    return Ok(mcp_text("正文不能是空的", true));
                };
                if body.trim().is_empty() {
                    return Ok(mcp_text("正文不能是空的", true));
                }
                let d = src.save(&json!({"新建": true, "路径": rel, "正文": body}))?;
                need_ok(&d)?;
                let actual = d
                    .get("路径")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&rel);
                stamp_seen(src, actual, d.get("改于").and_then(Value::as_str));
                Ok(mcp_text(format!("已新建：{actual}"), false))
            }
            "save_note" => {
                let path = args.get("path").and_then(Value::as_str).unwrap_or("");
                let Some(body) = args.get("body").and_then(Value::as_str) else {
                    return Ok(mcp_text("body 得是文本", true));
                };
                let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
                let mut payload = json!({"路径": path, "正文": body});
                if force {
                    payload["强制"] = json!(true);
                } else {
                    let from_arg = args
                        .get("based")
                        .and_then(Value::as_str)
                        .map(|s| clean(s, 0))
                        .unwrap_or_default();
                    let based = if !from_arg.is_empty() {
                        from_arg
                    } else {
                        stamp_of(src, path)
                    };
                    if based.is_empty() {
                        return Ok(mcp_text(NO_STAMP_MCP, true));
                    }
                    payload["基于"] = json!(based);
                }
                let d = src.save(&payload)?;
                if !d.get("ok").and_then(Value::as_bool).unwrap_or(false) {
                    let msg = d
                        .get("错误")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("保存被拒绝");
                    return Ok(mcp_text(msg, true));
                }
                let actual = d
                    .get("路径")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(path);
                stamp_seen(src, actual, d.get("改于").and_then(Value::as_str));
                Ok(mcp_text(format!("已保存：{actual}"), false))
            }
            _ => unreachable!(),
        }
    })();

    match result {
        Ok(val) => Some(val),
        Err(CliError::Fail { msg, .. }) => Some(mcp_text(msg, true)),
        Err(CliError::Unreachable(_)) => {
            provider.invalidate();
            Some(mcp_text("跟 AM·Note 的连接断了。它还开着吗？", true))
        }
        Err(CliError::BrokenPipe) => Some(mcp_text("输出管道已断开", true)),
    }
}

/// 处理单条 JSON-RPC 2.0 请求对象；通知（无 id 或 `notifications/*`）返回 `None`。
pub fn handle_one_request<P: SourceProvider>(provider: &mut P, req: &Value) -> Option<Value> {
    if !req.is_object() {
        return Some(json!({
            "jsonrpc": "2.0",
            "id": Value::Null,
            "error": {"code": -32600, "message": "Invalid Request"}
        }));
    }

    let rid = req.get("id").filter(|v| !v.is_null()).cloned();
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    let empty_params = json!({});
    let params = req
        .get("params")
        .filter(|v| v.is_object())
        .unwrap_or(&empty_params);

    let ok = |result: Value| -> Option<Value> {
        rid.as_ref().map(|id| {
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": result
            })
        })
    };

    let bad = |code: i64, message: String| -> Option<Value> {
        rid.as_ref().map(|id| {
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": code, "message": message}
            })
        })
    };

    match method {
        "initialize" => {
            let want = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or("");
            let chosen = if MCP_PROTOCOLS.contains(&want) {
                want
            } else {
                MCP_LATEST
            };
            ok(json!({
                "protocolVersion": chosen,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "amnote", "version": VERSION}
            }))
        }
        "ping" => ok(json!({})),
        "tools/list" => ok(json!({"tools": mcp_tools()})),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            match mcp_call(provider, name, params.get("arguments")) {
                Some(res) => ok(res),
                None => bad(-32602, format!("没有这个工具：{name}")),
            }
        }
        m if m.starts_with("notifications/") => None,
        m => bad(-32601, format!("Method not found: {m}")),
    }
}

/// 处理一行原始 JSON（单对象或 JSON-RPC 2.0 批量数组）；无回包时返回 `None`。
pub fn handle_line<P: SourceProvider>(provider: &mut P, line: &str) -> Option<Value> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let req: Value = match serde_json::from_str(trimmed) {
        Ok(v) => v,
        Err(_) => {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": {"code": -32700, "message": "Parse error"}
            }));
        }
    };

    if let Value::Array(arr) = req {
        if arr.is_empty() {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": {"code": -32600, "message": "Invalid Request"}
            }));
        }
        let batch: Vec<Value> = arr
            .iter()
            .filter_map(|one| handle_one_request(provider, one))
            .collect();
        if batch.is_empty() {
            None
        } else {
            Some(Value::Array(batch))
        }
    } else {
        handle_one_request(provider, &req)
    }
}

/// 泛型 stdio 事件循环（方便单元测试注入内存流）。
pub fn run_mcp_io<R: BufRead, W: Write, E: Write, P: SourceProvider>(
    mut reader: R,
    mut writer: W,
    mut err_writer: E,
    provider: &mut P,
) {
    let _ = writeln!(err_writer, "amnote mcp {VERSION}：等 stdin 上的 JSON-RPC。");
    let _ = err_writer.flush();

    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break, // EOF
            Ok(_) => {
                if let Some(resp) = handle_line(provider, &line) {
                    if let Ok(encoded) = serde_json::to_string(&resp) {
                        if writeln!(writer, "{encoded}").is_err() || writer.flush().is_err() {
                            break;
                        }
                    }
                }
            }
            Err(_) => break,
        }
    }
}

/// 在真实 stdin / stdout / stderr 上运行 MCP 服务。
pub fn run_mcp_stdio(vault: String, agent: String) {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let stderr = io::stderr();
    let mut provider = LazySourceProvider::new(vault, agent);
    run_mcp_io(stdin.lock(), stdout.lock(), stderr.lock(), &mut provider);
}
