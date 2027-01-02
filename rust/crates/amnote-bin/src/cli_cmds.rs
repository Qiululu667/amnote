//! 15 条 CLI 子命令 + `mcp` 参数定义、人话排版渲染与执行入口。
//!
//! 严格退出码：
//! - 0：成功
//! - 1：用法/参数错误（显式覆写 clap 默认的退出码 2）
//! - 2：AM·Note 服务不可用且离线通道无法完成
//! - 3：写冲突（`代码 == "conflict"` 或 `需确认 == true`）
//! - 4：服务端拒绝（`ok == false`）

use std::ffi::OsString;
use std::fs;
use std::io::{self, Read, Write};

use clap::{CommandFactory, Parser, Subcommand};
use serde_json::{json, Value};

use crate::common::{
    agent_name, clean, err_json, nb_table, resolve_vault, when_fmt, CliError, EXIT_CONFLICT,
    EXIT_OK, EXIT_REJECTED, EXIT_UNAVAILABLE, EXIT_USAGE, VERSION,
};
use crate::mcp;
use crate::source::{
    is_clash, make_source, nb_need, nb_path, nb_query, need_ok, new_path, stamp_of, stamp_seen,
    tree_filter_notebook, DataSource,
};

pub const NO_STAMP: &str =
    "这份还没读过，「基于」就没有可填的。先 amnote read 这份，或加 --based/--force。";
pub const NO_STAMP_MCP: &str =
    "这份还没读过，「基于」就没有可填的。先用 read_note 读一遍，或者给 based / force。";

/// AM·Note 命令行根参数。
#[derive(Debug, Parser)]
#[command(
    name = "amnote",
    about = "AM·Note 命令行：搜库、读笔记、写笔记，也能当 MCP 服务跑。",
    after_help = "退出码：0 成功 · 1 用法错 · 2 服务不可用 · 3 冲突 · 4 服务端拒绝。\nAM·Note 没开着时，只读的那几条会用上一次的索引。",
    disable_version_flag = true
)]
pub struct Cli {
    /// 显示版本号（输出 `amnote 6.0.0`）
    #[arg(long = "version")]
    pub version: bool,

    /// 笔记库文件夹，或者某个笔记本的名字。不给就用 AMNOTE_VAULT，再不给就问 AM·Note 自己记的那个
    #[arg(long = "vault", value_name = "路径", global = true)]
    pub vault: Option<String>,

    /// 写笔记时的署名，会记进变更流水
    #[arg(long = "agent", value_name = "名字", global = true)]
    pub agent: Option<String>,

    /// 原样输出服务端的 JSON
    #[arg(long = "json", global = true)]
    pub json: bool,

    #[command(subcommand)]
    pub command: Option<Commands>,
}

/// 全部 15 条 CLI 子命令 + `mcp` 服务子命令。
#[derive(Debug, Subcommand)]
pub enum Commands {
    /// 服务和索引的状态
    Status,

    /// 有哪些笔记本
    Notebooks,

    /// 全文搜索
    Search {
        /// 关键词，空格分开就是 AND
        #[arg(required = true, num_args = 1..)]
        query: Vec<String>,

        /// 只这一个笔记本（名字见 amnote notebooks）；这条命令的 -n 是「几条」
        #[arg(long = "notebook", value_name = "名字")]
        notebook: Option<String>,

        /// 最多几条（默认 20）
        #[arg(short = 'n', long = "limit", default_value_t = 20, value_name = "N")]
        limit: usize,

        /// 从第几条起
        #[arg(long = "offset", default_value_t = 0)]
        offset: usize,

        /// 只搜这个目录
        #[arg(long = "dir")]
        dir: Option<String>,

        /// 只搜这些类型：md,html,pdf,xlsx,csv
        #[arg(long = "type")]
        doc_type: Option<String>,

        /// 最近 N 天（7）或某天起（2026-09-01）
        #[arg(long = "since")]
        since: Option<String>,

        /// 排序方式：score 或 mtime
        #[arg(long = "sort", value_parser = ["score", "mtime"])]
        sort: Option<String>,
    },

    /// 打印库地图
    Map {
        /// 只这一个笔记本（名字见 amnote notebooks）
        #[arg(short = 'n', long = "notebook", value_name = "名字")]
        notebook: Option<String>,

        /// 只画这个目录
        #[arg(long = "dir")]
        dir: Option<String>,

        /// 每个目录最多列几篇（默认 20）
        #[arg(long = "max", visible_alias = "per", value_name = "N")]
        max: Option<usize>,

        /// 目录深度
        #[arg(long = "depth")]
        depth: Option<usize>,

        /// 地图输出字符预算（默认 40000）
        #[arg(long = "budget")]
        budget: Option<usize>,
    },

    /// 读一份笔记的源码
    Read {
        /// 库相对路径（多笔记本时以笔记本名开头）
        path: String,

        /// 只这一个笔记本（名字见 amnote notebooks）
        #[arg(short = 'n', long = "notebook", value_name = "名字")]
        notebook: Option<String>,

        /// 只读这个标题下的一节
        #[arg(long = "section")]
        section: Option<String>,

        /// 只读这几行，写成 A-B
        #[arg(long = "lines")]
        lines: Option<String>,
    },

    /// 标题大纲
    Outline {
        /// 库相对路径
        path: String,

        /// 只这一个笔记本（名字见 amnote notebooks）
        #[arg(short = 'n', long = "notebook", value_name = "名字")]
        notebook: Option<String>,
    },

    /// 最近改动过的笔记
    Recent {
        /// 只这一个笔记本（名字见 amnote notebooks）；这条命令的 -n 是「几条」
        #[arg(long = "notebook", value_name = "名字")]
        notebook: Option<String>,

        /// 往回看几天（默认 7）
        #[arg(long = "days", default_value_t = 7)]
        days: u32,

        /// 最多几条（默认 50）
        #[arg(short = 'n', long = "limit", default_value_t = 50, value_name = "N")]
        limit: usize,

        /// 只看这些类型
        #[arg(long = "type")]
        doc_type: Option<String>,
    },

    /// 出链和反链
    Links {
        /// 库相对路径
        path: String,

        /// 只这一个笔记本（名字见 amnote notebooks）
        #[arg(short = 'n', long = "notebook", value_name = "名字")]
        notebook: Option<String>,
    },

    /// 库里所有 md / html
    #[command(visible_alias = "ls")]
    Tree {
        /// 只这一个笔记本（本地筛，--json 出筛完这份）
        #[arg(short = 'n', long = "notebook", value_name = "名字")]
        notebook: Option<String>,
    },

    /// 新建一份笔记
    New {
        /// 标题或库相对路径（如 `标题` 或 `目录/标题.md`）
        target: Option<String>,

        /// 显式指定标题（可与位置目录或 `--dir` 配合）
        #[arg(long = "title", value_name = "标题")]
        title: Option<String>,

        /// 放进哪个目录（默认随手记目录）
        #[arg(long = "dir")]
        dir: Option<String>,

        /// 直接传入 Markdown 正文
        #[arg(long = "body", value_name = "正文")]
        body: Option<String>,

        /// 正文文件（`-` 表示读 stdin；不给且无 `--body` 就读 stdin）
        #[arg(long = "body-file", visible_alias = "file", value_name = "文件")]
        body_file: Option<String>,

        /// 只这一个笔记本（名字见 amnote notebooks）
        #[arg(short = 'n', long = "notebook", value_name = "名字")]
        notebook: Option<String>,
    },

    /// 整篇覆写一份笔记
    Save {
        /// 库相对路径
        path: String,

        /// 直接传入新的整篇正文
        #[arg(long = "body", value_name = "正文")]
        body: Option<String>,

        /// 正文文件（`-` 表示读 stdin；不给且无 `--body` 就读 stdin）
        #[arg(long = "body-file", visible_alias = "file", value_name = "文件")]
        body_file: Option<String>,

        /// 你读到的那一版的「改于」；不给就用上次 read 记下的那个
        #[arg(long = "based", value_name = "改于")]
        based: Option<String>,

        /// 冲突时也照写
        #[arg(long = "force")]
        force: bool,

        /// 同时改名（新文件名或完整库相对路径）
        #[arg(long = "rename", value_name = "新名")]
        rename: Option<String>,

        /// 只这一个笔记本（名字见 amnote notebooks）
        #[arg(short = 'n', long = "notebook", value_name = "名字")]
        notebook: Option<String>,
    },

    /// 把一份挪进废纸篓
    Trash {
        /// 库相对路径
        path: String,

        /// 只这一个笔记本（名字见 amnote notebooks）
        #[arg(short = 'n', long = "notebook", value_name = "名字")]
        notebook: Option<String>,
    },

    /// 以 MCP 服务的身份跑（stdio）
    Mcp,

    /// 把 Claude Code 的 amnote skill 装到家目录
    #[command(name = "install-skill")]
    InstallSkill,

    /// 库根的 AGENTS.md
    #[command(name = "agents-md")]
    AgentsMd {
        /// 只这一个笔记本（名字见 amnote notebooks）
        #[arg(short = 'n', long = "notebook", value_name = "名字")]
        notebook: Option<String>,

        /// 真的写出来
        #[arg(long = "write")]
        write: bool,
    },

    /// 打印接入用的 MCP 配置
    #[command(name = "mcp-config")]
    McpConfig {
        /// 给谁看（默认 claude）
        #[arg(default_value = "claude", value_parser = ["claude", "codex"])]
        client: String,
    },
}

impl Commands {
    pub fn name(&self) -> &'static str {
        match self {
            Commands::Status => "status",
            Commands::Notebooks => "notebooks",
            Commands::Search { .. } => "search",
            Commands::Map { .. } => "map",
            Commands::Read { .. } => "read",
            Commands::Outline { .. } => "outline",
            Commands::Recent { .. } => "recent",
            Commands::Links { .. } => "links",
            Commands::Tree { .. } => "tree",
            Commands::New { .. } => "new",
            Commands::Save { .. } => "save",
            Commands::Trash { .. } => "trash",
            Commands::Mcp => "mcp",
            Commands::InstallSkill => "install-skill",
            Commands::AgentsMd { .. } => "agents-md",
            Commands::McpConfig { .. } => "mcp-config",
        }
    }
}

// ── 人话排版渲染（CLI 与 MCP 共用，返回字符串，不耦合 stdout） ───────

pub fn render_status(d: &Value) -> String {
    let mut lines = Vec::new();
    let st = d.get("状态").and_then(Value::as_str).unwrap_or("?");
    lines.push(format!("状态：{st}"));
    if let Some(name) = d.get("名字").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        lines.push(format!("名字：{name}"));
    }
    let root = d.get("库根").and_then(Value::as_str).unwrap_or("");
    lines.push(format!("库根：{root}"));
    if let Some(port) = d.get("端口").and_then(Value::as_u64).filter(|&p| p > 0) {
        lines.push(format!("端口：{port}"));
    }
    let idx = d.get("索引");
    let count = idx
        .and_then(|i| i.get("收录"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let idx_st = idx
        .and_then(|i| i.get("状态"))
        .and_then(Value::as_str)
        .unwrap_or("");
    lines.push(format!("索引：收录 {count} 份（{idx_st}）"));
    if let Some(last) = d
        .get("上次扫描")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        lines.push(format!("上次扫描：{last}"));
    }
    if let Some(qd) = d
        .get("随手记目录")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        lines.push(format!("随手记目录：{qd}"));
    }
    if d.get("模式").and_then(Value::as_str) == Some("多") {
        let rows = d
            .get("笔记本")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        lines.push(format!("模式：多（{} 个笔记本）", rows.len()));
        for row_line in nb_table(rows) {
            lines.push(format!("  {row_line}"));
        }
    }
    join_lines(&lines)
}

pub fn render_notebooks(d: &Value) -> String {
    let rows = d
        .get("笔记本")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if rows.is_empty() {
        return "还没有添加任何笔记本。\n".to_string();
    }
    let mut lines = nb_table(rows);
    if d.get("模式").and_then(Value::as_str) == Some("多") {
        lines.push(String::new());
        lines.push(
            "多笔记本：路径以笔记本名开头（工作/会议/周会.md）；多数命令加 -n 名字 只看一本。"
                .to_string(),
        );
    }
    join_lines(&lines)
}

fn render_snippet(f: &Value) -> String {
    let mut bits = Vec::new();
    if let Some(line) = f.get("行") {
        match line {
            Value::Number(n) if n.as_u64().unwrap_or(0) > 0 => bits.push(format!("L{n}")),
            Value::String(s) if !s.is_empty() => bits.push(format!("L{s}")),
            _ => {}
        }
    }
    if let Some(sec) = f.get("小节").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        bits.push(format!("[{sec}]"));
    }
    let head = if bits.is_empty() {
        String::new()
    } else {
        format!("{} ", bits.join(" "))
    };
    let before = f.get("前").and_then(Value::as_str).unwrap_or("");
    let matched = f.get("中").and_then(Value::as_str).unwrap_or("");
    let after = f.get("后").and_then(Value::as_str).unwrap_or("");
    format!("    {head}{before}【{matched}】{after}")
}

pub fn render_search(d: &Value) -> String {
    let hits = d
        .get("结果")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if hits.is_empty() {
        return "没有命中。\n".to_string();
    }
    let total = d
        .get("总命中")
        .and_then(Value::as_u64)
        .unwrap_or(hits.len() as u64);
    let off = d.get("偏移").and_then(Value::as_u64).unwrap_or(0);
    let mut lines = vec![format!(
        "命中 {total} 份，这里列第 {}–{} 条。",
        off + 1,
        off + hits.len() as u64
    )];
    for h in hits {
        let mut parts = Vec::new();
        if let Some(p) = h.get("路径").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            parts.push(p.to_string());
        }
        if let Some(t) = h.get("标题").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            parts.push(t.to_string());
        }
        let w = h.get("改于").map(when_fmt).unwrap_or_default();
        if !w.is_empty() {
            parts.push(w);
        }
        lines.push(String::new());
        lines.push(parts.join(" · "));
        if let Some(frags) = h.get("片段").and_then(Value::as_array) {
            for f in frags {
                lines.push(render_snippet(f));
            }
        }
    }
    join_lines(&lines)
}

pub fn render_outline(d: &Value) -> String {
    let path = d.get("路径").and_then(Value::as_str).unwrap_or("");
    let title = d.get("标题").and_then(Value::as_str).unwrap_or("");
    let line_cnt = d.get("行数").and_then(Value::as_u64).unwrap_or(0);
    let char_cnt = d.get("字数").and_then(Value::as_u64).unwrap_or(0);
    let modified = d.get("改于").map(when_fmt).unwrap_or_default();
    let mut lines = vec![
        format!("{path} · {title}"),
        format!("{line_cnt} 行 · {char_cnt} 字 · 改于 {modified}"),
    ];
    let heads = d
        .get("大纲")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if heads.is_empty() {
        lines.push("（没有标题）".to_string());
    } else {
        for h in heads {
            let level = h.get("级").and_then(Value::as_u64).unwrap_or(1).max(1) as usize;
            let text = h.get("文本").and_then(Value::as_str).unwrap_or("");
            let ln = h
                .get("行")
                .map(|v| match v {
                    Value::Number(n) => n.to_string(),
                    Value::String(s) => s.clone(),
                    _ => String::new(),
                })
                .unwrap_or_default();
            lines.push(format!("{}{}  (L{})", "  ".repeat(level - 1), text, ln));
        }
    }
    join_lines(&lines)
}

pub fn render_tree(d: &Value) -> String {
    let docs = d
        .get("文档")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let dirs = d
        .get("目录")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let total = d
        .get("总数")
        .and_then(Value::as_u64)
        .unwrap_or(docs.len() as u64);
    let root_docs = d.get("根文档").and_then(Value::as_u64).unwrap_or(0);

    let mut lines = vec![format!(
        "共 {total} 篇（根目录 {root_docs} 篇，{} 个目录）",
        dirs.len()
    )];
    for r in docs {
        let path = r.get("路径").and_then(Value::as_str).unwrap_or("");
        let title = r.get("标题").and_then(Value::as_str).unwrap_or("");
        let tag = r
            .get("代理")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|a| format!("✦ {a} · "))
            .unwrap_or_default();
        let when = r.get("改于").map(when_fmt).unwrap_or_default();
        lines.push(format!("{path} · {title} · {tag}{when}"));
    }
    join_lines(&lines)
}

pub fn render_recent(d: &Value) -> String {
    let docs = d
        .get("文档")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if docs.is_empty() {
        return "这段时间没有改动。\n".to_string();
    }
    let mut lines = Vec::with_capacity(docs.len());
    for r in docs {
        let when = r.get("改于").map(when_fmt).unwrap_or_default();
        let path = r.get("路径").and_then(Value::as_str).unwrap_or("");
        let tag = r
            .get("代理")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|a| format!("✦ {a} · "))
            .unwrap_or_default();
        let title = r.get("标题").and_then(Value::as_str).unwrap_or("");
        lines.push(format!("{when} · {path} · {tag}{title}"));
    }
    join_lines(&lines)
}

pub fn render_links(d: &Value) -> String {
    let out_l = d
        .get("出链")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let back = d
        .get("反链")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut lines = vec![format!("出链 {} 条", out_l.len())];
    for l in out_l {
        let target = l.get("目标").and_then(Value::as_str).unwrap_or("");
        let exists = l.get("存在").and_then(Value::as_bool).unwrap_or(false);
        let mark = if exists { "" } else { "（不存在）" };
        lines.push(format!("  → {target}{mark}"));
    }
    lines.push(format!("反链 {} 条", back.len()));
    for l in back {
        let src = l.get("源").and_then(Value::as_str).unwrap_or("");
        lines.push(format!("  ← {src}"));
    }
    join_lines(&lines)
}

fn join_lines(lines: &[String]) -> String {
    let mut s = lines.join("\n");
    s.push('\n');
    s
}

// ── 输出与输入辅助 ──────────────────────────────────────────────────

fn write_stdout(s: &str) -> Result<(), CliError> {
    let mut out = io::stdout().lock();
    out.write_all(s.as_bytes())?;
    out.flush()?;
    Ok(())
}

fn dump_json(src: &DataSource, d: &Value) -> Result<(), CliError> {
    let raw = src.last_raw();
    if !raw.is_empty() {
        if raw.ends_with('\n') {
            write_stdout(raw)
        } else {
            write_stdout(&format!("{raw}\n"))
        }
    } else {
        let text = serde_json::to_string(d)
            .map_err(|e| CliError::fail(format!("序列化 JSON 失败：{e}"), EXIT_REJECTED))?;
        write_stdout(&format!("{text}\n"))
    }
}

fn emit_json(src: &DataSource, d: &Value, conflict: bool) -> Result<(), CliError> {
    dump_json(src, d)?;
    if d.get("ok").and_then(Value::as_bool).unwrap_or(false) {
        return Ok(());
    }
    let code = if conflict && is_clash(d) {
        EXIT_CONFLICT
    } else {
        EXIT_REJECTED
    };
    let msg = d
        .get("错误")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("服务端拒绝了这次请求");
    Err(CliError::fail(msg, code))
}

fn read_body_input(body: Option<&str>, body_file: Option<&str>) -> Result<String, CliError> {
    if let Some(b) = body {
        return Ok(b.to_string());
    }
    if let Some(file_path) = body_file.filter(|s| !s.is_empty() && *s != "-") {
        return fs::read_to_string(file_path)
            .map_err(|e| CliError::fail(format!("读不了 {file_path}：{e}"), EXIT_USAGE));
    }
    let is_tty = unsafe { libc::isatty(libc::STDIN_FILENO) != 0 };
    if is_tty {
        eprintln!("从标准输入读正文，输完按 Ctrl-D。");
    }
    let mut buf = String::new();
    io::stdin()
        .read_to_string(&mut buf)
        .map_err(|e| CliError::fail(format!("读取标准输入失败：{e}"), EXIT_USAGE))?;
    Ok(buf)
}

fn resolve_new_target(
    target: Option<&str>,
    title: Option<&str>,
    dir: Option<&str>,
) -> Result<(String, Option<String>), CliError> {
    if let Some(t) = title {
        let dir_out = dir.map(str::to_string).or_else(|| target.map(str::to_string));
        return Ok((t.to_string(), dir_out));
    }
    let Some(raw) = target else {
        return Err(CliError::fail(
            "请提供笔记标题或路径，例如 `amnote new 标题`。",
            EXIT_USAGE,
        ));
    };
    if dir.is_none() && raw.contains('/') {
        let trimmed = raw.trim().trim_start_matches('/');
        if let Some((parent, leaf)) = trimmed.rsplit_once('/') {
            let d = if parent.is_empty() { "." } else { parent };
            return Ok((leaf.to_string(), Some(d.to_string())));
        }
    }
    Ok((raw.to_string(), dir.map(str::to_string)))
}

fn save_based(
    src: &DataSource,
    path: &str,
    based_arg: Option<&str>,
    force: bool,
) -> Result<String, CliError> {
    if force {
        return Ok(String::new());
    }
    if let Some(raw) = based_arg {
        let got = clean(raw, 0);
        if !got.is_empty() {
            return Ok(got);
        }
    }
    let got = stamp_of(src, path);
    if !got.is_empty() {
        return Ok(got);
    }
    Err(CliError::fail(NO_STAMP, EXIT_USAGE))
}

fn resolve_rename_path(
    src: &mut DataSource,
    orig_path: &str,
    rename_arg: &str,
    nb: Option<&str>,
) -> Result<String, CliError> {
    let trimmed = rename_arg.trim();
    if trimmed.is_empty() {
        return Err(CliError::fail("新文件名不能是空的", EXIT_USAGE));
    }
    if trimmed.contains('/') {
        nb_path(src, trimmed, nb)
    } else if let Some((parent, _)) = orig_path.rsplit_once('/') {
        Ok(format!("{parent}/{trimmed}"))
    } else {
        Ok(trimmed.to_string())
    }
}

// ── 子命令执行分发 ──────────────────────────────────────────────────

pub fn dispatch_command(
    src: &mut DataSource,
    cmd: Commands,
    json_mode: bool,
) -> Result<(), CliError> {
    match cmd {
        Commands::Status => {
            let d = src.status()?;
            if json_mode {
                return emit_json(src, &d, false);
            }
            need_ok(&d)?;
            write_stdout(&render_status(&d))
        }
        Commands::Notebooks => {
            let d = src.notebooks()?;
            if json_mode {
                return emit_json(src, &d, false);
            }
            need_ok(&d)?;
            write_stdout(&render_notebooks(&d))
        }
        Commands::Search {
            query,
            notebook,
            limit,
            offset,
            dir,
            doc_type,
            since,
            sort,
        } => {
            let q = query.join(" ");
            let nb = nb_query(src, notebook.as_deref())?;
            let d = src.search(
                &q,
                Some(limit),
                Some(offset),
                dir.as_deref(),
                doc_type.as_deref(),
                since.as_deref(),
                sort.as_deref(),
                nb.as_deref(),
            )?;
            if json_mode {
                return emit_json(src, &d, false);
            }
            need_ok(&d)?;
            write_stdout(&render_search(&d))
        }
        Commands::Map {
            notebook,
            dir,
            max,
            depth,
            budget,
        } => {
            let nb = nb_query(src, notebook.as_deref())?;
            let d = src.map(dir.as_deref(), max, depth, budget, nb.as_deref())?;
            if json_mode {
                return emit_json(src, &d, false);
            }
            need_ok(&d)?;
            let text = d.get("地图").and_then(Value::as_str).unwrap_or("");
            write_stdout(text)?;
            if d.get("截断").and_then(Value::as_bool).unwrap_or(false) {
                eprintln!("地图超出预算，已截断。用 --dir 展开某个目录。");
            }
            Ok(())
        }
        Commands::Read {
            path,
            notebook,
            section,
            lines,
        } => {
            if section.is_some() && lines.is_some() {
                eprintln!("同时给了 --section 和 --lines，按 --lines 来。");
            }
            let full_path = nb_path(src, &path, notebook.as_deref())?;
            let eff_section = if lines.is_some() {
                None
            } else {
                section.as_deref()
            };
            let d = src.read(&full_path, eff_section, lines.as_deref())?;
            if d.get("ok").and_then(Value::as_bool).unwrap_or(false) {
                let actual_path = d
                    .get("路径")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&full_path);
                let modified = d.get("改于").and_then(Value::as_str);
                stamp_seen(src, actual_path, modified);
            }
            if json_mode {
                return emit_json(src, &d, false);
            }
            need_ok(&d)?;
            let body = d.get("正文").and_then(Value::as_str).unwrap_or("");
            if body.ends_with('\n') {
                write_stdout(body)
            } else {
                write_stdout(&format!("{body}\n"))
            }
        }
        Commands::Outline { path, notebook } => {
            let full_path = nb_path(src, &path, notebook.as_deref())?;
            let d = src.outline(&full_path)?;
            if json_mode {
                return emit_json(src, &d, false);
            }
            need_ok(&d)?;
            write_stdout(&render_outline(&d))
        }
        Commands::Tree { notebook } => {
            let mut d = src.tree()?;
            if let Some(nb) = notebook.as_deref() {
                let (filtered, next) = tree_filter_notebook(src, d, nb)?;
                d = next;
                if filtered {
                    src.clear_last_raw();
                }
            }
            if json_mode {
                return emit_json(src, &d, false);
            }
            need_ok(&d)?;
            write_stdout(&render_tree(&d))
        }
        Commands::Recent {
            notebook,
            days,
            limit,
            doc_type,
        } => {
            let nb = nb_query(src, notebook.as_deref())?;
            let d = src.recent(Some(days), Some(limit), doc_type.as_deref(), nb.as_deref())?;
            if json_mode {
                return emit_json(src, &d, false);
            }
            need_ok(&d)?;
            write_stdout(&render_recent(&d))
        }
        Commands::Links { path, notebook } => {
            let full_path = nb_path(src, &path, notebook.as_deref())?;
            let d = src.links(&full_path)?;
            if json_mode {
                return emit_json(src, &d, false);
            }
            need_ok(&d)?;
            write_stdout(&render_links(&d))
        }
        Commands::New {
            target,
            title,
            dir,
            body,
            body_file,
            notebook,
        } => {
            let (resolved_title, resolved_dir) =
                resolve_new_target(target.as_deref(), title.as_deref(), dir.as_deref())?;
            let body_text = read_body_input(body.as_deref(), body_file.as_deref())?;
            if body_text.trim().is_empty() {
                return Err(CliError::fail("正文不能是空的", EXIT_USAGE));
            }
            let rel = new_path(
                src,
                &resolved_title,
                resolved_dir.as_deref(),
                notebook.as_deref(),
            )?;
            let d = src.save(&json!({"新建": true, "路径": rel, "正文": body_text}))?;
            if d.get("ok").and_then(Value::as_bool).unwrap_or(false) {
                let actual = d
                    .get("路径")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&rel);
                stamp_seen(src, actual, d.get("改于").and_then(Value::as_str));
            }
            if json_mode {
                return emit_json(src, &d, false);
            }
            need_ok(&d)?;
            let out_path = d
                .get("路径")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&rel);
            write_stdout(&format!("{out_path}\n"))
        }
        Commands::Save {
            path,
            body,
            body_file,
            based,
            force,
            rename,
            notebook,
        } => {
            let body_text = read_body_input(body.as_deref(), body_file.as_deref())?;
            let full_path = nb_path(src, &path, notebook.as_deref())?;
            let based_val = match save_based(src, &full_path, based.as_deref(), force) {
                Ok(v) => v,
                Err(e) => {
                    if json_mode {
                        if let CliError::Fail { ref msg, .. } = e {
                            let line = serde_json::to_string(&err_json(msg, "bad_type"))
                                .unwrap_or_default();
                            let _ = write_stdout(&format!("{line}\n"));
                        }
                    }
                    return Err(e);
                }
            };

            let mut payload = json!({"路径": full_path, "正文": body_text});
            if !based_val.is_empty() {
                payload["基于"] = json!(based_val);
            }
            if force {
                payload["强制"] = json!(true);
            }
            if let Some(rn) = rename.as_deref() {
                let new_rel = resolve_rename_path(src, &full_path, rn, notebook.as_deref())?;
                payload["新路径"] = json!(new_rel);
            }

            let d = src.save(&payload)?;
            if d.get("ok").and_then(Value::as_bool).unwrap_or(false) {
                let actual = d
                    .get("路径")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&full_path);
                stamp_seen(src, actual, d.get("改于").and_then(Value::as_str));
            }
            if json_mode {
                return emit_json(src, &d, true);
            }
            if !d.get("ok").and_then(Value::as_bool).unwrap_or(false) && is_clash(&d) {
                let err_msg = d
                    .get("错误")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("这份在别处被改过了。");
                eprintln!("{err_msg}");
                return Err(CliError::fail("要盖掉那次改动就加 --force。", EXIT_CONFLICT));
            }
            need_ok(&d)?;
            let out_path = d
                .get("路径")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&full_path);
            let result = d
                .get("结果")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("已保存");
            write_stdout(&format!("{out_path}：{result}\n"))
        }
        Commands::Trash { path, notebook } => {
            let full_path = nb_path(src, &path, notebook.as_deref())?;
            let d = src.trash(&full_path)?;
            if json_mode {
                return emit_json(src, &d, false);
            }
            need_ok(&d)?;
            let out_path = d
                .get("路径")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&full_path);
            write_stdout(&format!("已挪进废纸篓：{out_path}\n"))
        }
        Commands::InstallSkill => {
            let d = src.agent_setup(Some("skill"), None)?;
            if json_mode {
                return emit_json(src, &d, false);
            }
            need_ok(&d)?;
            let res = d
                .get("结果")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("已安装");
            let skill_path = d
                .get("skill")
                .and_then(|s| s.get("路径"))
                .and_then(Value::as_str)
                .unwrap_or("");
            write_stdout(&format!("{res}\n{skill_path}\n"))
        }
        Commands::AgentsMd { notebook, write } => {
            let nb = match notebook.as_deref().filter(|s| !s.is_empty()) {
                Some(n) => {
                    let rec = nb_need(src, n)?;
                    let canon = rec
                        .get("名字")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(n);
                    Some(canon.to_string())
                }
                None => None,
            };
            let action = if write { Some("agents_md") } else { None };
            let d = src.agent_setup(action, nb.as_deref())?;
            if json_mode {
                return emit_json(src, &d, false);
            }
            need_ok(&d)?;
            let mut lines = Vec::new();
            if write {
                let res = d
                    .get("结果")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("已写入");
                lines.push(res.to_string());
            }
            let info = d.get("agents_md");
            let is_list = info.and_then(Value::as_array).is_some();
            let items: Vec<&Value> = match info {
                Some(Value::Array(arr)) => arr.iter().collect(),
                Some(obj) if obj.is_object() => vec![obj],
                _ => Vec::new(),
            };
            for one in items {
                let nb_prefix = one
                    .get("本")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(|b| format!("{b} · "))
                    .unwrap_or_default();
                let p = one.get("路径").and_then(Value::as_str).unwrap_or("");
                let tag = if one.get("已存在").and_then(Value::as_bool).unwrap_or(false) {
                    "（已存在）"
                } else {
                    "（还没有）"
                };
                lines.push(format!("{nb_prefix}{p}{tag}"));
            }
            if !write {
                if is_list {
                    lines.push(
                        "加 --write 在库根生成它（-n 名字 选哪一本，不给就是第一本）。".to_string(),
                    );
                } else {
                    lines.push("加 --write 在库根生成它。".to_string());
                }
            }
            write_stdout(&join_lines(&lines))
        }
        Commands::McpConfig { client } => {
            let d = src.agent_setup(None, None)?;
            if json_mode {
                return emit_json(src, &d, false);
            }
            need_ok(&d)?;
            if client == "codex" {
                let cfg = d.get("codex配置").and_then(Value::as_str).unwrap_or("");
                write_stdout(cfg)
            } else {
                let cmd_line = d.get("mcp命令").and_then(Value::as_str).unwrap_or("");
                write_stdout(&format!("{cmd_line}\n"))
            }
        }
        Commands::Mcp => unreachable!("mcp 由顶层入口单独接管"),
    }
}

/// CLI 总入口：解析参数并严格按照 0/1/2/3/4 退出码执行。
pub fn run_cli(args: Vec<OsString>) -> i32 {
    let parsed = match Cli::try_parse_from(args) {
        Ok(c) => c,
        Err(e) => {
            let code = match e.kind() {
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion => {
                    let _ = e.print();
                    EXIT_OK
                }
                _ => {
                    let _ = e.print();
                    // 严格覆写 clap 默认退出码 2，避免与「服务不可用」混淆
                    EXIT_USAGE
                }
            };
            return code;
        }
    };

    if parsed.version {
        let _ = write_stdout(&format!("amnote {VERSION}\n"));
        return EXIT_OK;
    }

    let Some(cmd) = parsed.command else {
        let mut c = Cli::command();
        let _ = c.print_help();
        let _ = write_stdout("\n");
        return EXIT_USAGE;
    };

    let vault = resolve_vault(parsed.vault.as_deref());
    let agent = agent_name(parsed.agent.as_deref());

    if matches!(cmd, Commands::Mcp) {
        mcp::run_mcp_stdio(vault, agent);
        return EXIT_OK;
    }

    let cmd_name = cmd.name();
    let mut src = match make_source(&vault, &agent, cmd_name, false) {
        Ok(s) => s,
        Err(CliError::Fail { msg, code }) => {
            eprintln!("{msg}");
            return code;
        }
        Err(CliError::Unreachable(_)) => {
            eprintln!("连不上 AM·Note 的门户服务。");
            return EXIT_UNAVAILABLE;
        }
        Err(CliError::BrokenPipe) => return EXIT_OK,
    };

    match dispatch_command(&mut src, cmd, parsed.json) {
        Ok(()) => EXIT_OK,
        Err(CliError::BrokenPipe) => EXIT_OK,
        Err(CliError::Unreachable(_)) => {
            eprintln!("跟 AM·Note 的连接断了。它还开着吗？");
            EXIT_UNAVAILABLE
        }
        Err(CliError::Fail { msg, code }) => {
            eprintln!("{msg}");
            code
        }
    }
}
