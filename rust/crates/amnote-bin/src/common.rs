//! 公共基础工具：退出码、错误类型、路径与笔记本名归一化、读表缓存（reads.json）、终端表格对齐。

use std::collections::HashSet;
use std::env;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use chrono::{Local, TimeZone};
use serde::de::{MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{json, Value};
use unicode_normalization::UnicodeNormalization;

/// 工具版本号，与工作区包版本及 Python 版保持一致。
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// 自动端口扫描区间（对齐 config.json 默认「端口范围」）。
pub const SCAN_FROM: u16 = 8870;
pub const SCAN_TO: u16 = 8900;

/// 严格退出码约定：0 成功 · 1 用法错 · 2 服务不可用 · 3 冲突 · 4 服务端拒绝。
pub const EXIT_OK: i32 = 0;
pub const EXIT_USAGE: i32 = 1;
pub const EXIT_UNAVAILABLE: i32 = 2;
pub const EXIT_CONFLICT: i32 = 3;
pub const EXIT_REJECTED: i32 = 4;

/// 读表文件名与最大保留条数。
pub const STAMP_FILE: &str = "reads.json";
pub const STAMP_KEEP: usize = 500;

/// 离线通道支持的只读子命令集合。
pub const READ_CMDS: &[&str] = &[
    "status",
    "notebooks",
    "search",
    "map",
    "read",
    "outline",
    "tree",
    "recent",
    "links",
];

/// 需要门户服务的写子命令集合。
pub const WRITE_CMDS: &[&str] = &["new", "save", "trash"];

/// 统一 CLI 错误类型。
#[derive(Debug)]
pub enum CliError {
    /// 带明确退出码和中文提示的失败。
    Fail { msg: String, code: i32 },
    /// 连不上本机门户服务（调用方决定是否回退离线或报错）。
    Unreachable(String),
    /// 标准输出管道已关闭（如 `| head`），按退出码 0 静默结束。
    BrokenPipe,
}

impl CliError {
    pub fn fail(msg: impl Into<String>, code: i32) -> Self {
        Self::Fail {
            msg: msg.into(),
            code,
        }
    }

    pub fn unreachable(url: impl Into<String>) -> Self {
        Self::Unreachable(url.into())
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CliError::Fail { msg, .. } => write!(f, "{msg}"),
            CliError::Unreachable(url) => write!(f, "连不上 AM·Note 的门户服务（{url}）。"),
            CliError::BrokenPipe => write!(f, "broken pipe"),
        }
    }
}

impl std::error::Error for CliError {}

impl From<std::io::Error> for CliError {
    fn from(e: std::io::Error) -> Self {
        if e.kind() == std::io::ErrorKind::BrokenPipe {
            CliError::BrokenPipe
        } else {
            CliError::fail(e.to_string(), EXIT_USAGE)
        }
    }
}

/// 去掉控制字符（`[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]`）、首尾空白，并按字符数可选截断。
pub fn clean(s: &str, limit: usize) -> String {
    let filtered: String = s
        .chars()
        .filter(|&c| {
            let u = c as u32;
            !((u <= 0x08) || u == 0x0b || u == 0x0c || (0x0e..=0x1f).contains(&u) || u == 0x7f)
        })
        .collect();
    let trimmed = filtered.trim();
    if limit > 0 {
        take_chars(trimmed, limit)
    } else {
        trimmed.to_string()
    }
}

/// 按 Unicode 字符数截断字符串。
pub fn take_chars(s: &str, limit: usize) -> String {
    match s.char_indices().nth(limit) {
        Some((idx, _)) => s[..idx].to_string(),
        None => s.to_string(),
    }
}

/// 把 JSON 里的「改于」格式化为 `YYYY-MM-DD HH:MM`。
/// 同时兼容 epoch 浮点/整数（`/__tree`）与 `%Y-%m-%d %H:%M:%S` 字符串（`/__meta` / `/__search` / `/__recent`）。
pub fn when_fmt(v: &Value) -> String {
    match v {
        Value::Number(num) => {
            let ts = num.as_f64().unwrap_or(0.0);
            if !ts.is_finite() || ts == 0.0 {
                return String::new();
            }
            let secs = ts.floor() as i64;
            Local
                .timestamp_opt(secs, 0)
                .single()
                .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
                .unwrap_or_default()
        }
        Value::String(s) => take_chars(s, 16),
        _ => String::new(),
    }
}

/// 构造统一错误 JSON 对象（与服务端 `_bad` 同形状）。
pub fn err_json(msg: &str, code: &str) -> Value {
    if code.is_empty() {
        json!({"ok": false, "错误": msg})
    } else {
        json!({"ok": false, "错误": msg, "代码": code})
    }
}

/// 展开 `~` 与 `~/...` 路径前缀。
pub fn expand_tilde(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~" {
        if let Ok(home) = env::var("HOME") {
            if !home.is_empty() {
                return PathBuf::from(home);
            }
        }
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        if let Ok(home) = env::var("HOME") {
            if !home.is_empty() {
                return PathBuf::from(home).join(rest);
            }
        }
    }
    PathBuf::from(trimmed)
}

/// 词法级规范化绝对路径（解析相对路径、去除 `.` 与 `..`，不要求路径存在）。
pub fn abs_path(p: &Path) -> PathBuf {
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(p)
    };
    let mut out = PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::Prefix(pre) => out.push(pre.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(seg) => out.push(seg),
        }
    }
    out
}

/// 展开 `~` 并转为绝对路径字符串。
pub fn abs_expand_str(raw: &str) -> String {
    abs_path(&expand_tilde(raw)).to_string_lossy().into_owned()
}

/// 支撑目录：`AMNOTE_SUPPORT_DIR` 或 `~/Library/Application Support/AMNote`。
pub fn support_dir() -> PathBuf {
    let raw = env::var("AMNOTE_SUPPORT_DIR").unwrap_or_default();
    if !raw.trim().is_empty() {
        expand_tilde(&raw)
    } else {
        expand_tilde("~/Library/Application Support/AMNote")
    }
}

/// 缓存目录（存放读表 `reads.json`）：`AMNOTE_CACHE_DIR` 或 `~/Library/Caches/amnote`。
pub fn cache_dir() -> PathBuf {
    let raw = env::var("AMNOTE_CACHE_DIR").unwrap_or_default();
    if !raw.trim().is_empty() {
        expand_tilde(&raw)
    } else {
        expand_tilde("~/Library/Caches/amnote")
    }
}

/// 端口文件路径：`AMNOTE_PORT_FILE` 或 `<support_dir>/portal.port`。
pub fn port_file_path() -> PathBuf {
    let raw = env::var("AMNOTE_PORT_FILE").unwrap_or_default();
    if !raw.trim().is_empty() {
        expand_tilde(&raw)
    } else {
        support_dir().join("portal.port")
    }
}

/// 口令文件路径：`AMN_TOKEN_FILE` 或 `<support_dir>/portal.token`。
pub fn token_file_path() -> PathBuf {
    let raw = env::var("AMN_TOKEN_FILE").unwrap_or_default();
    if !raw.trim().is_empty() {
        expand_tilde(&raw)
    } else {
        support_dir().join("portal.token")
    }
}

/// 读取口令文件内容；不存在或读不了返回空串。
pub fn read_token() -> String {
    fs::read_to_string(token_file_path())
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// 从 macOS `defaults read app.amnote AMNVaultPath` 读取默认库根。
pub fn defaults_vault() -> String {
    #[cfg(target_os = "macos")]
    {
        let out = Command::new("defaults")
            .args(["read", "app.amnote", "AMNVaultPath"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output();
        match out {
            Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_string(),
            _ => String::new(),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        String::new()
    }
}

/// 判断 `--vault` 传入的是文件夹路径还是笔记本名字。
pub fn is_path_arg(raw: &str) -> bool {
    raw.contains('/') || raw.starts_with('~') || expand_tilde(raw).is_dir()
}

/// 从当前工作目录向上查找包含 `.amnote/fulltext.db` 的祖先目录。
pub fn cwd_vault() -> String {
    let Ok(mut cur) = env::current_dir() else {
        return String::new();
    };
    loop {
        if cur.join(".amnote").join("fulltext.db").is_file() {
            return cur.to_string_lossy().into_owned();
        }
        match cur.parent() {
            Some(up) if up != cur => cur = up.to_path_buf(),
            _ => return String::new(),
        }
    }
}

/// 目标库解析顺序：`--vault` → `AMNOTE_VAULT` → `defaults read app.amnote AMNVaultPath` → 向上找 `.amnote/fulltext.db`。
pub fn resolve_vault(arg: Option<&str>) -> String {
    if let Some(raw) = arg.map(str::trim).filter(|s| !s.is_empty()) {
        return if is_path_arg(raw) {
            abs_expand_str(raw)
        } else {
            raw.to_string()
        };
    }
    if let Ok(env_v) = env::var("AMNOTE_VAULT") {
        let raw = env_v.trim();
        if !raw.is_empty() {
            return if is_path_arg(raw) {
                abs_expand_str(raw)
            } else {
                raw.to_string()
            };
        }
    }
    let def_v = defaults_vault();
    if !def_v.is_empty() {
        return if is_path_arg(&def_v) {
            abs_expand_str(&def_v)
        } else {
            def_v
        };
    }
    cwd_vault()
}

/// 判断两条路径是否指向同一个文件夹（兼容 `/tmp` 与 `/private/tmp`）。
pub fn same_dir(a: &str, b: &str) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    let a2 = abs_path(&expand_tilde(a));
    let b2 = abs_path(&expand_tilde(b));
    if a2 == b2 {
        return true;
    }
    match (fs::canonicalize(&a2), fs::canonicalize(&b2)) {
        (Ok(ra), Ok(rb)) => ra == rb,
        _ => false,
    }
}

/// 笔记本名归一化比较键：Unicode NFC + 大小写无关（与服务端 `_fold` 一致）。
pub fn nb_key(x: &str) -> String {
    x.nfc().collect::<String>().to_lowercase()
}

/// 两个笔记本名是否指代同一本（空名一律返回 false）。
pub fn nb_same(a: &str, b: &str) -> bool {
    let ka = nb_key(a);
    let ka = ka.trim();
    if ka.is_empty() {
        return false;
    }
    let kb = nb_key(b);
    ka == kb.trim()
}

/// 判断 `/__status` 返回的服务是否匹配目标库（支持库根、任一笔记本路径、任一笔记本名）。
pub fn vault_hit(st: &Value, vault: &str) -> bool {
    if vault.is_empty() {
        return true;
    }
    if let Some(root) = st.get("库根").and_then(Value::as_str) {
        if same_dir(root, vault) {
            return true;
        }
    }
    if let Some(rows) = st.get("笔记本").and_then(Value::as_array) {
        for e in rows {
            if let Some(p) = e.get("路径").and_then(Value::as_str) {
                if same_dir(p, vault) {
                    return true;
                }
            }
            if let Some(name) = e.get("名字").and_then(Value::as_str) {
                if nb_same(name, vault) {
                    return true;
                }
            }
        }
    }
    false
}

/// 汇总当前已有的笔记本名列表，供找不到指定笔记本时给出明确提示。
pub fn nb_have(rows: &[Value]) -> String {
    let names: Vec<&str> = rows
        .iter()
        .filter_map(|e| e.get("名字").and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .collect();
    if names.is_empty() {
        "现在一个都没有。".to_string()
    } else {
        format!("现在有：{}", names.join("、"))
    }
}

/// 解析写请求的 Agent 署名：`--agent` → `AMNOTE_AGENT` → 检测到 `CLAUDECODE`/`CLAUDE_CODE` 为 `"Claude Code"` → `"CLI"`。
pub fn agent_name(arg: Option<&str>) -> String {
    if let Some(raw) = arg {
        let c = clean(raw, 40);
        if !c.is_empty() {
            return c;
        }
    }
    if let Ok(raw) = env::var("AMNOTE_AGENT") {
        let c = clean(&raw, 40);
        if !c.is_empty() {
            return c;
        }
    }
    let is_claude = env::var("CLAUDECODE")
        .map(|v| !v.is_empty())
        .unwrap_or(false)
        || env::var("CLAUDE_CODE")
            .map(|v| !v.is_empty())
            .unwrap_or(false);
    if is_claude {
        "Claude Code".to_string()
    } else {
        "CLI".to_string()
    }
}

// ── 等宽终端对齐表格（`status` 与 `notebooks` 共用） ────────────────

/// 粗略而精准的东亚等宽字符显示宽度判定（CJK / 全角字符占 2 格，其余占 1 格）。
pub fn char_display_width(ch: char) -> usize {
    let u = ch as u32;
    let wide = matches!(
        u,
        0x1100..=0x115F
            | 0x2329..=0x232A
            | 0x2E80..=0x303E
            | 0x3040..=0x33FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0xA4CF
            | 0xA960..=0xA97F
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF01..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1F64F
            | 0x1F900..=0x1F9FF
            | 0x20000..=0x3FFFD
    );
    if wide {
        2
    } else {
        1
    }
}

pub fn display_width(s: &str) -> usize {
    s.chars().map(char_display_width).sum()
}

fn pad_cell(s: &str, w: usize, right: bool) -> String {
    let pad_len = w.saturating_sub(display_width(s));
    let pad = " ".repeat(pad_len);
    if right {
        format!("{pad}{s}")
    } else {
        format!("{s}{pad}")
    }
}

/// 将笔记本 JSON 条目列表排版为多行对齐文本。
pub fn nb_table(rows: &[Value]) -> Vec<String> {
    let heads = ["名字", "颜色", "状态", "收录", "默认", "路径"];
    let right = [false, false, false, true, false, false];
    let mut body: Vec<[String; 6]> = Vec::with_capacity(rows.len());
    for e in rows {
        let name = e
            .get("名字")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let color = e
            .get("颜色")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let status = e
            .get("状态")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let count = e.get("收录").and_then(Value::as_u64).unwrap_or(0).to_string();
        let is_default = if e.get("默认").and_then(Value::as_bool).unwrap_or(false) {
            "✓".to_string()
        } else {
            String::new()
        };
        let path = e
            .get("路径")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        body.push([name, color, status, count, is_default, path]);
    }

    let mut widths = [0usize; 6];
    for (i, h) in heads.iter().enumerate() {
        widths[i] = display_width(h);
        for row in &body {
            widths[i] = widths[i].max(display_width(&row[i]));
        }
    }

    let mut out = Vec::with_capacity(body.len() + 1);
    let head_line: Vec<String> = heads
        .iter()
        .enumerate()
        .map(|(i, h)| pad_cell(h, widths[i], right[i]))
        .collect();
    out.push(head_line.join("  ").trim_end().to_string());

    for row in &body {
        let cells: Vec<String> = row
            .iter()
            .enumerate()
            .map(|(i, c)| pad_cell(c, widths[i], right[i]))
            .collect();
        out.push(cells.join("  ").trim_end().to_string());
    }
    out
}

// ── 读表（reads.json）：保留插入顺序的轻量 JSON 映射 ─────────────────

#[derive(Debug, Default)]
struct OrderedStamps(Vec<(String, String)>);

impl Serialize for OrderedStamps {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (k, v) in &self.0 {
            map.serialize_entry(k, v)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for OrderedStamps {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct StampVisitor;
        impl<'de> Visitor<'de> for StampVisitor {
            type Value = OrderedStamps;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object mapping stamp keys to timestamp strings")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Self::Value, A::Error> {
                let mut items = Vec::new();
                let mut seen = HashSet::new();
                while let Some((k, v)) = access.next_entry::<String, Value>()? {
                    if let Value::String(s) = v {
                        if seen.contains(&k) {
                            items.retain(|(ek, _)| ek != &k);
                        } else {
                            seen.insert(k.clone());
                        }
                        items.push((k, s));
                    }
                }
                Ok(OrderedStamps(items))
            }
        }
        deserializer.deserialize_map(StampVisitor)
    }
}

fn stamp_file_path() -> PathBuf {
    cache_dir().join(STAMP_FILE)
}

pub fn stamp_key(vault: &str, rel: &str) -> String {
    let trimmed = vault.trim();
    let v = if trimmed.is_empty() {
        String::new()
    } else {
        let abs = abs_path(&expand_tilde(trimmed));
        fs::canonicalize(&abs)
            .unwrap_or(abs)
            .to_string_lossy()
            .into_owned()
    };
    format!("{v}\t{rel}")
}

fn load_stamps() -> OrderedStamps {
    let Ok(raw) = fs::read_to_string(stamp_file_path()) else {
        return OrderedStamps::default();
    };
    serde_json::from_str::<OrderedStamps>(&raw).unwrap_or_default()
}

/// 读取缓存中记录的「我上次读到的是哪一版」。
pub fn stamp_get(vault: &str, rel: &str) -> String {
    let key = stamp_key(vault, rel);
    let stamps = load_stamps();
    stamps
        .0
        .into_iter()
        .rev()
        .find(|(k, _)| k == &key)
        .map(|(_, v)| v)
        .unwrap_or_default()
}

/// 记下「这一份我看到的是这个时间」。全程容错，写失败静默忽略。
pub fn stamp_put(vault: &str, rel: &str, when: &str) {
    let when = when.trim();
    if when.is_empty() || rel.is_empty() {
        return;
    }
    let mut stamps = load_stamps();
    let key = stamp_key(vault, rel);
    stamps.0.retain(|(k, _)| k != &key);
    stamps.0.push((key, when.to_string()));
    if stamps.0.len() > STAMP_KEEP {
        let drop_n = stamps.0.len() - STAMP_KEEP;
        stamps.0.drain(0..drop_n);
    }

    let path = stamp_file_path();
    let Some(parent) = path.parent() else {
        return;
    };
    if fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)
        .is_err()
    {
        return;
    }

    let tmp = parent.join(format!("{STAMP_FILE}.{}.tmp", std::process::id()));
    let Ok(blob) = serde_json::to_string(&stamps) else {
        return;
    };
    let write_res = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut f| f.write_all(blob.as_bytes()));
    if write_res.is_ok() {
        if fs::rename(&tmp, &path).is_err() {
            let _ = fs::remove_file(&tmp);
        }
    } else {
        let _ = fs::remove_file(&tmp);
    }
}
