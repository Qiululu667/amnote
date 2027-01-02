//! 收录配置、规则缓存与跳过/噪声判定（与 `fulltext.py` v5.22.0 100% 对齐）。

use std::collections::{BTreeMap, HashSet};
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use core_fs::open_regular_read;
use core_i18n::{t, tf, Lang, Msg};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

/// 默认跳过目录关键词（子串匹配）。
pub const DEFAULT_SKIP_DIR_KEYWORDS: &[&str] = &[
    ".git",
    "node_modules",
    "dist",
    "__pycache__",
    ".amnote",
    ".obsidian",
    "归档",
    "历史版本",
    "备份",
    ".claude",
    ".codex",
];

/// 默认噪声目录（整段同名匹配，含 v5.21/v5.22 新增的 10 条默认噪声目录）。
pub const DEFAULT_NOISE_DIRS: &[&str] = &[
    "node_modules",
    "dist",
    "output",
    "outputs",
    "__pycache__",
    ".venv",
    "venv",
    "build",
    "target",
    ".next",
    ".cache",
    ".agents",
    ".playwright-mcp",
    ".playwright-cli",
    ".Trash",
];

/// 默认噪声文件（整文件名匹配）。
pub const DEFAULT_NOISE_FILES: &[&str] = &[".DS_Store", "template.html"];

/// 默认通用标题（列表中需补目录前缀消歧）。
pub const DEFAULT_GENERIC_TITLES: &[&str] = &["README", "index", "先读我", "索引"];

/// 默认端口范围。
pub const DEFAULT_PORT_RANGE: [u16; 2] = [8870, 8900];

/// 默认随手记目录。
pub const DEFAULT_QUICK_NOTES_DIR: &str = "随手记";

/// 设置面板允许编辑的配置键清单（与 `portal_server.EDITABLE` 一致）。
pub const EDITABLE: &[&str] = &[
    "跳过目录关键词",
    "噪声目录",
    "噪声文件",
    "通用标题",
    "端口范围",
    "随手记目录",
];

/// 附件后缀与类型名映射（不含 md / html）。
pub const ATT_EXT: &[(&str, &str)] = &[
    (".pdf", "pdf"),
    (".xlsx", "xlsx"),
    (".xlsm", "xlsx"),
    (".xls", "xls"),
    (".csv", "csv"),
    (".tsv", "csv"),
    (".docx", "docx"),
    (".pptx", "pptx"),
];

/// 全部可收录文件后缀与类型名映射（md / html + 附件）。
pub const ALL_EXT: &[(&str, &str)] = &[
    (".md", "md"),
    (".html", "html"),
    (".htm", "html"),
    (".pdf", "pdf"),
    (".xlsx", "xlsx"),
    (".xlsm", "xlsx"),
    (".xls", "xls"),
    (".csv", "csv"),
    (".tsv", "csv"),
    (".docx", "docx"),
    (".pptx", "pptx"),
];

/// 笔记本 `config.json` 的强类型配置结构（JSON 字段名与 Python 版逐字一致）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    #[serde(rename = "跳过目录关键词")]
    pub skip_dir_keywords: Vec<String>,
    #[serde(rename = "噪声目录")]
    pub noise_dirs: Vec<String>,
    #[serde(rename = "噪声文件")]
    pub noise_files: Vec<String>,
    #[serde(rename = "通用标题")]
    pub generic_titles: Vec<String>,
    #[serde(rename = "板块名")]
    pub section_names: BTreeMap<String, String>,
    #[serde(rename = "端口范围")]
    pub port_range: [u16; 2],
    #[serde(rename = "随手记目录")]
    pub quick_notes_dir: String,
}

impl Default for Config {
    fn default() -> Self {
        default_config()
    }
}

impl Config {
    /// 返回与 `fulltext.DEFAULTS` 形状完全一致的默认 JSON 对象。
    pub fn default_json() -> Value {
        json!({
            "跳过目录关键词": DEFAULT_SKIP_DIR_KEYWORDS,
            "噪声目录": DEFAULT_NOISE_DIRS,
            "噪声文件": DEFAULT_NOISE_FILES,
            "通用标题": DEFAULT_GENERIC_TITLES,
            "板块名": {},
            "端口范围": DEFAULT_PORT_RANGE,
            "随手记目录": DEFAULT_QUICK_NOTES_DIR,
        })
    }

    /// 返回规范化后的随手记目录名（为空时回退 `"随手记"`）。
    pub fn effective_quick_notes_dir(&self) -> &str {
        let trimmed = self.quick_notes_dir.trim();
        if trimmed.is_empty() {
            DEFAULT_QUICK_NOTES_DIR
        } else {
            trimmed
        }
    }

    /// 构造对应的 `Rules` 判定器。
    pub fn to_rules(&self) -> Rules {
        Rules::from_config(self)
    }
}

/// 构造默认配置对象（与 `fulltext.DEFAULTS` 逐项一致）。
pub fn default_config() -> Config {
    Config {
        skip_dir_keywords: DEFAULT_SKIP_DIR_KEYWORDS
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
        noise_dirs: DEFAULT_NOISE_DIRS.iter().map(|s| (*s).to_string()).collect(),
        noise_files: DEFAULT_NOISE_FILES
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
        generic_titles: DEFAULT_GENERIC_TITLES
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
        section_names: BTreeMap::new(),
        port_range: DEFAULT_PORT_RANGE,
        quick_notes_dir: DEFAULT_QUICK_NOTES_DIR.to_string(),
    }
}

/// 根据文件名或路径后缀判定文件类型（`md` / `html` / 附件类型）。
/// 要求 `.` 不在文件名首字节（排除 `.md` 这类隐藏点文件）。
pub fn classify_ext(name_or_rel: &str) -> Option<&'static str> {
    let fname = name_or_rel.rsplit('/').next().unwrap_or(name_or_rel);
    let dot = fname.rfind('.')?;
    if dot == 0 {
        return None;
    }
    let ext = fname[dot..].to_ascii_lowercase();
    ALL_EXT
        .iter()
        .find_map(|&(k, v)| if k == ext { Some(v) } else { None })
}

/// 仅判定是否为附件后缀（不含 `md` / `html`）。
pub fn classify_attachment_ext(name_or_rel: &str) -> Option<&'static str> {
    let fname = name_or_rel.rsplit('/').next().unwrap_or(name_or_rel);
    let dot = fname.rfind('.')?;
    if dot == 0 {
        return None;
    }
    let ext = fname[dot..].to_ascii_lowercase();
    ATT_EXT
        .iter()
        .find_map(|&(k, v)| if k == ext { Some(v) } else { None })
}

/// 校验已解析的 `config.json` 值，逐项回落默认值并输出三语 `问题` 列表。
pub fn validate_config(raw: &Value, lang: Lang) -> (Config, Vec<String>) {
    let mut cfg = default_config();
    let mut problems = Vec::new();

    let Some(obj) = raw.as_object() else {
        problems.push(t(lang, "config.json 不是一个对象，整份用默认值").text);
        return (cfg, problems);
    };

    // 字符串列表类键
    validate_str_list(
        obj,
        "跳过目录关键词",
        lang,
        &mut cfg.skip_dir_keywords,
        &mut problems,
    );
    validate_str_list(obj, "噪声目录", lang, &mut cfg.noise_dirs, &mut problems);
    validate_str_list(obj, "噪声文件", lang, &mut cfg.noise_files, &mut problems);
    validate_str_list(
        obj,
        "通用标题",
        lang,
        &mut cfg.generic_titles,
        &mut problems,
    );

    // 板块名（对象）
    if let Some(val) = obj.get("板块名") {
        match val.as_object() {
            Some(map) => {
                let mut parsed = BTreeMap::new();
                for (k, v) in map {
                    if let Some(s) = v.as_str() {
                        parsed.insert(k.clone(), s.to_string());
                    } else {
                        parsed.insert(k.clone(), v.to_string());
                    }
                }
                cfg.section_names = parsed;
            }
            None => {
                problems.push(
                    tf(
                        lang,
                        "config.json 的「{k}」类型不对，这一项用默认值",
                        &[("k", "板块名")],
                    )
                    .text,
                );
            }
        }
    }

    // 随手记目录（字符串，允许清空）
    if let Some(val) = obj.get("随手记目录") {
        match val.as_str() {
            Some(s) => cfg.quick_notes_dir = s.to_string(),
            None => {
                problems.push(
                    tf(
                        lang,
                        "config.json 的「{k}」类型不对，这一项用默认值",
                        &[("k", "随手记目录")],
                    )
                    .text,
                );
            }
        }
    }

    // 端口范围（数组，必填且需为 [lo, hi]，1 <= lo <= hi <= 65535）
    if let Some(val) = obj.get("端口范围") {
        match val.as_array() {
            None => {
                problems.push(
                    tf(
                        lang,
                        "config.json 的「{k}」类型不对，这一项用默认值",
                        &[("k", "端口范围")],
                    )
                    .text,
                );
            }
            Some(arr) if arr.is_empty() => {
                problems.push(
                    tf(
                        lang,
                        "config.json 的「{k}」是空的，这一项用默认值",
                        &[("k", "端口范围")],
                    )
                    .text,
                );
            }
            Some(arr) => {
                if let Some([lo, hi]) = parse_port_range(arr) {
                    cfg.port_range = [lo, hi];
                } else {
                    let pr = serde_json::to_string(val).unwrap_or_else(|_| "[]".to_string());
                    problems.push(
                        tf(
                            lang,
                            "config.json 的「端口范围」不合法（{pr}），用默认值",
                            &[("pr", &pr)],
                        )
                        .text,
                    );
                }
            }
        }
    }

    (cfg, problems)
}

fn validate_str_list(
    obj: &Map<String, Value>,
    key: &str,
    lang: Lang,
    target: &mut Vec<String>,
    problems: &mut Vec<String>,
) {
    let Some(val) = obj.get(key) else {
        return;
    };
    let Some(arr) = val.as_array() else {
        problems.push(
            tf(
                lang,
                "config.json 的「{k}」类型不对，这一项用默认值",
                &[("k", key)],
            )
            .text,
        );
        return;
    };
    if arr.iter().all(Value::is_string) {
        *target = arr
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect();
    } else {
        problems.push(
            tf(
                lang,
                "config.json 的「{k}」类型不对，这一项用默认值",
                &[("k", key)],
            )
            .text,
        );
    }
}

fn parse_port_range(arr: &[Value]) -> Option<[u16; 2]> {
    if arr.len() != 2 {
        return None;
    }
    let a = arr[0].as_i64()?;
    let b = arr[1].as_i64()?;
    if (1..=65535).contains(&a) && (1..=65535).contains(&b) && a <= b {
        Some([a as u16, b as u16])
    } else {
        None
    }
}

/// 从磁盘安全读取 `config.json` 并校验（使用 `open_regular_read` 防止 FIFO 阻塞）。
///
/// 文件不存在时安静返回默认配置与空问题列表；损坏或读失败时返回默认配置与三语问题提示。
pub fn load_config(path: &Path, lang: Lang) -> (Config, Vec<String>) {
    if path.as_os_str().is_empty() {
        return (default_config(), Vec::new());
    }
    let mut file = match open_regular_read(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return (default_config(), Vec::new());
        }
        Err(e) => {
            let err_s = e.to_string();
            return (
                default_config(),
                vec![tf(lang, "config.json 读不了，整份用默认值：{e}", &[("e", &err_s)]).text],
            );
        }
    };
    let mut text = String::new();
    if let Err(e) = file.read_to_string(&mut text) {
        let err_s = e.to_string();
        return (
            default_config(),
            vec![tf(lang, "config.json 读不了，整份用默认值：{e}", &[("e", &err_s)]).text],
        );
    }
    let raw: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => {
            let err_s = e.to_string();
            return (
                default_config(),
                vec![tf(lang, "config.json 读不了，整份用默认值：{e}", &[("e", &err_s)]).text],
            );
        }
    };
    validate_config(&raw, lang)
}

/// 校验并更新 `config.json`（只修改 `EDITABLE` 键，保留原有未知键及 `_` 注释键）。
pub fn write_config_patch(
    config_path: &Path,
    patch: &Value,
    lang: Lang,
) -> Result<Vec<String>, Msg> {
    let Some(req) = patch.as_object() else {
        return Err(t(lang, "配置得是一个对象"));
    };

    if let Err(e) = ensure_regular_config_target(config_path) {
        let es = e.to_string();
        return Err(tf(lang, "写失败：{e}", &[("e", &es)]));
    }

    let mut out = Map::new();
    if let Ok(mut f) = open_regular_read(config_path) {
        let mut s = String::new();
        if f.read_to_string(&mut s).is_ok() {
            if let Ok(Value::Object(existing)) = serde_json::from_str::<Value>(&s) {
                out = existing;
            }
        }
    }

    for &k in EDITABLE {
        let Some(val) = req.get(k) else {
            continue;
        };
        let type_ok = match k {
            "跳过目录关键词" | "噪声目录" | "噪声文件" | "通用标题" => {
                val.as_array().is_some_and(|a| a.iter().all(Value::is_string))
            }
            "端口范围" => val.is_array(),
            "随手记目录" => val.is_string(),
            _ => false,
        };
        if !type_ok {
            return Err(tf(lang, "「{k}」类型不对", &[("k", k)]));
        }
        out.insert(k.to_string(), val.clone());
    }

    if let Some(pr_val) = out.get("端口范围") {
        let ok = pr_val
            .as_array()
            .and_then(|arr| parse_port_range(arr))
            .is_some();
        if !ok {
            return Err(t(lang, "端口范围要填两个 1-65535 的整数，前小后大"));
        }
    }

    if let Some(parent) = config_path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            let es = e.to_string();
            return Err(tf(lang, "写失败：{e}", &[("e", &es)]));
        }
    }

    let serialized = serde_json::to_string_pretty(&Value::Object(out)).unwrap_or_default();
    if let Err(e) = write_regular_config(config_path, serialized.as_bytes()) {
        let es = e.to_string();
        return Err(tf(lang, "写失败：{e}", &[("e", &es)]));
    }

    let (_, problems) = load_config(config_path, lang);
    Ok(problems)
}

static CONFIG_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn ensure_regular_config_target(path: &Path) -> std::io::Result<Option<std::fs::Metadata>> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            let ft = meta.file_type();
            if ft.is_file() {
                Ok(Some(meta))
            } else if ft.is_symlink() {
                Err(std::io::Error::from_raw_os_error(libc::ELOOP))
            } else if ft.is_dir() {
                Err(std::io::Error::from_raw_os_error(libc::EISDIR))
            } else {
                Err(std::io::Error::from_raw_os_error(core_fs::EFTYPE_ERRNO))
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn write_regular_config(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;

    let existing_meta = ensure_regular_config_target(path)?;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let fname = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config.json".to_string());
    let pid = std::process::id();

    let (tmp_path, fd) = {
        let mut created = None;
        let mut last_err = None;
        for _ in 0..8 {
            let seq = CONFIG_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let cand = parent.join(format!(".{fname}.{pid}.{seq}.amnote-tmp"));
            match core_fs::open_regular_fd(
                None,
                &cand,
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW,
                0o666,
                false,
            ) {
                Ok(fd) => {
                    created = Some((cand, fd));
                    break;
                }
                Err(e) if e.raw_os_error() == Some(libc::EEXIST) => {
                    last_err = Some(e);
                    continue;
                }
                Err(e) => return Err(e),
            }
        }
        match created {
            Some(pair) => pair,
            None => {
                return Err(last_err
                    .unwrap_or_else(|| std::io::Error::from_raw_os_error(libc::EEXIST)));
            }
        }
    };

    let write_res: std::io::Result<()> = (|| {
        let mut f = std::fs::File::from(fd);
        f.write_all(bytes)?;
        f.flush()?;
        if let Some(ref meta) = existing_meta {
            let mode = (meta.mode() as libc::mode_t) & 0o7777;
            let _ = unsafe { libc::fchmod(f.as_raw_fd(), mode) };
        }
        f.sync_all()?;
        Ok(())
    })();

    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }

    if let Err(e) = ensure_regular_config_target(path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }

    if let Err(e) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }
    Ok(())
}

/// 跳过规则与噪声规则判定器（与 `fulltext.py` 的 `should_skip` / `is_noise` / `iter_vault_files` 一致）。
#[derive(Debug, Clone)]
pub struct Rules {
    pub skip_dir_keywords: Vec<String>,
    pub noise_dirs: HashSet<String>,
    pub noise_files: HashSet<String>,
}

impl Default for Rules {
    fn default() -> Self {
        Self::from_config(&default_config())
    }
}

impl Rules {
    pub fn from_config(cfg: &Config) -> Self {
        Self {
            skip_dir_keywords: cfg.skip_dir_keywords.clone(),
            noise_dirs: cfg.noise_dirs.iter().cloned().collect(),
            noise_files: cfg.noise_files.iter().cloned().collect(),
        }
    }

    /// 单个目录名在遍历时是否应剪枝（`.amnote` 硬跳过、`noise_dirs` 整段同名、`skip_dir_keywords` 子串匹配）。
    pub fn should_skip_dir_name(&self, name: &str) -> bool {
        if name == ".amnote" || self.noise_dirs.contains(name) {
            return true;
        }
        self.skip_dir_keywords
            .iter()
            .any(|tok| name.contains(tok.as_str()))
    }

    /// 相对路径是否命中跳过规则：
    /// 任一段等于 `.amnote`、父目录任一段包含 `跳过目录关键词`、或文件名以 `_` / `.` 开头。
    pub fn should_skip(&self, rel: &str) -> bool {
        let norm = rel.replace('\\', "/");
        let parts: Vec<&str> = norm.split('/').collect();
        if parts.is_empty() {
            return true;
        }
        if parts.contains(&".amnote") {
            return true;
        }
        for &p in &parts[..parts.len() - 1] {
            for tok in &self.skip_dir_keywords {
                if p.contains(tok.as_str()) {
                    return true;
                }
            }
        }
        let fname = parts[parts.len() - 1];
        fname.starts_with('_') || fname.starts_with('.')
    }

    /// 相对路径是否命中噪声规则：
    /// 噪声文件需整个文件名同名，噪声目录需父目录整段同名。
    pub fn is_noise(&self, rel: &str) -> bool {
        let norm = rel.replace('\\', "/");
        let parts: Vec<&str> = norm.split('/').collect();
        if parts.is_empty() {
            return false;
        }
        let fname = parts[parts.len() - 1];
        if self.noise_files.contains(fname) {
            return true;
        }
        parts[..parts.len() - 1]
            .iter()
            .any(|&seg| self.noise_dirs.contains(seg))
    }

    /// 相对路径是否属于索引收录范围：
    /// 不跳过、非噪声、文件名不以 `~$` 开头、且后缀属于 `md / html / 附件`。
    pub fn is_indexable(&self, rel: &str) -> bool {
        if rel.is_empty() {
            return false;
        }
        let norm = rel.replace('\\', "/");
        let fname = norm.rsplit('/').next().unwrap_or("");
        if fname.is_empty()
            || fname.starts_with('.')
            || fname.starts_with('_')
            || fname.starts_with("~$")
        {
            return false;
        }
        if classify_ext(fname).is_none() {
            return false;
        }
        !self.should_skip(&norm) && !self.is_noise(&norm)
    }
}

/// 按 `(mtime_ns, size)` 缓存 `config.json` 与 `Rules`，文件改动立刻失效。
#[derive(Debug, Clone, Default)]
pub struct ConfigCache {
    stat_key: Option<Option<(i64, u64)>>,
    config: Option<Config>,
    rules: Option<Rules>,
}

impl ConfigCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// 使缓存立刻失效（写配置或重新定位后调用）。
    pub fn invalidate(&mut self) {
        self.stat_key = None;
        self.config = None;
        self.rules = None;
    }

    fn stat_file(path: &Path) -> Option<(i64, u64)> {
        let meta = std::fs::metadata(path).ok()?;
        let mtime_ns = meta
            .mtime()
            .saturating_mul(1_000_000_000)
            .saturating_add(meta.mtime_nsec());
        Some((mtime_ns, meta.size()))
    }

    fn ensure_loaded(&mut self, path: &Path) {
        let cur_key = Self::stat_file(path);
        if self.stat_key == Some(cur_key) && self.config.is_some() && self.rules.is_some() {
            return;
        }
        let (cfg, _) = load_config(path, Lang::ZhHans);
        let rules = cfg.to_rules();
        self.stat_key = Some(cur_key);
        self.config = Some(cfg);
        self.rules = Some(rules);
    }

    /// 获取缓存的 `Config`（文件 `(mtime_ns, size)` 变化时自动重读）。
    pub fn get_config(&mut self, path: &Path) -> Config {
        self.ensure_loaded(path);
        self.config.clone().unwrap_or_default()
    }

    /// 获取缓存的 `Rules`（文件 `(mtime_ns, size)` 变化时自动重读）。
    pub fn get_rules(&mut self, path: &Path) -> Rules {
        self.ensure_loaded(path);
        self.rules.clone().unwrap_or_default()
    }
}
