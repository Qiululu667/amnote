//! 目录地图（`map_rows` / `map_text`）、目录树（`tree_rows`）、反链、死链、最近改动、
//! 时间筛选解析（`since_ts`）与索引状态（`index_status`）。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::sync::OnceLock;

use chrono::{Local, NaiveDate, NaiveDateTime, TimeZone};
use core_extract::html::html_title;
use core_extract::markdown::{clean_title, first_heading, list_preview};
use core_fs::{open_regular_read, SRC_AGENT};
use regex::Regex;
use rusqlite::{params, types::Value as SqlValue, Connection};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::db::{connect_ro, doc_table_columns, meta_get, DbError};
use crate::vault::{now_unix_secs, Vault, VaultRegistry};
use crate::IndexError;

/// 地图默认跳过的元文件（与 `fulltext.MAP_SKIP` 一致）。
pub const MAP_SKIP: &[&str] = &["库地图.md", "AGENTS.md"];
pub const MAP_MAX: usize = 20;
pub const MAP_MAX_CAP: usize = 200;
pub const MAP_STEPS: &[usize] = &[20, 10, 5, 3, 2];
pub const MAP_DEPTH_CAP: usize = 12;
pub const MAP_BUDGET: usize = 40_000;
pub const MAP_BUDGET_CAP: usize = 200_000;
pub const MAP_RECENT: usize = 10;
pub const MAP_ONE: usize = 80;
pub const MAP_GIST_MIN: usize = 24;
pub const MAP_FILE: &str = "库地图.md";
pub const MAP_NOTE: &str = "<!-- 由 AM·Note 生成，可随时重新导出覆盖 -->";

const JOURNAL_TAIL_LINES: usize = 2000;
const JOURNAL_TAIL_BYTES: u64 = 512 * 1024;
const AGENT_MARK_TTL_SECS: f64 = 7.0 * 86400.0;

// ── 正则缓存 ────────────────────────────────────────────────────────

fn tag_head_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)^\s*---.*?\n---\s*").unwrap())
}

fn md_img_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"!\[[^\]]*\]\([^)]*\)").unwrap())
}

fn md_link_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\[([^\]]*)\]\([^)]*\)").unwrap())
}

fn md_wiki_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\[\[([^\[\]|\n]+)\]\]").unwrap())
}

fn md_list_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*(?:[-+*]|\d+[.)])\s+").unwrap())
}

fn demark_lead_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*(?:[>\-+*]\s+|\d+[.)]\s+)+").unwrap())
}

fn demark_emph_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[*`~]+").unwrap())
}

fn ws_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s+").unwrap())
}

fn num_prefix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\d+[、_.-]\s*").unwrap())
}

fn ctrl_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[\x00-\x1f\x7f]").unwrap())
}

// ── 通用工具（SQL LIKE 转义、时间格式化、since_ts、标题消歧） ────────

/// SQLite `LIKE ... ESCAPE '\'` 字符转义。
pub fn like_esc(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// 时间戳 → `"%Y-%m-%d %H:%M:%S"`（本地时区）。
pub fn format_mtime_text(mt: f64) -> String {
    format_stamp(mt, "%Y-%m-%d %H:%M:%S")
}

/// 时间戳按指定格式串转本地时间；非法时间戳返回空串。
pub fn format_stamp(ts: f64, fmt: &str) -> String {
    if !ts.is_finite() || ts < 0.0 {
        return String::new();
    }
    let secs = ts.floor() as i64;
    let Some(dt) = Local.timestamp_opt(secs, 0).single() else {
        return String::new();
    };
    dt.format(fmt).to_string()
}

/// 解析 `since` 参数为 Unix 时间戳下限（与 `fulltext.since_ts` 逐字对齐）。
///
/// - 空串 / `None` → `Ok(None)`
/// - <= 4 位纯数字（如 `"7"`）→ 最近 N 天（`now - N * 86400`）
/// - `YYYY-MM-DD` 或 `YYYYMMDD` → 当天本地 00:00:00 时间戳
/// - 其余格式 → `Err("since: ...")`
pub fn since_ts(since: Option<&str>) -> Result<Option<f64>, String> {
    let s = since.unwrap_or("").trim();
    if s.is_empty() {
        return Ok(None);
    }
    if s.len() <= 4 && s.bytes().all(|b| b.is_ascii_digit()) {
        if let Ok(days) = s.parse::<u64>() {
            return Ok(Some(now_unix_secs() - (days as f64) * 86400.0));
        }
    }
    for fmt in ["%Y-%m-%d", "%Y%m%d"] {
        if let Ok(date) = NaiveDate::parse_from_str(s, fmt) {
            if let Some(ndt) = date.and_hms_opt(0, 0, 0) {
                let ts = Local
                    .from_local_datetime(&ndt)
                    .earliest()
                    .or_else(|| Local.from_local_datetime(&ndt).latest())
                    .map(|dt| dt.timestamp() as f64)
                    .unwrap_or_else(|| ndt.and_utc().timestamp() as f64);
                return Ok(Some(ts));
            }
        }
    }
    let preview: String = s.chars().take(40).collect();
    Err(format!("since: {preview}"))
}

/// 通用标题消歧（`README` / `索引` 等补所在父目录名，与 `portal_server.disambiguate` 一致）。
pub fn disambiguate(title: &str, rel: &str, generic: &[String]) -> String {
    let trimmed = title.trim();
    if !generic.iter().any(|g| g == trimmed) {
        return title.to_string();
    }
    let norm = rel.replace('\\', "/");
    let parts: Vec<&str> = norm.split('/').collect();
    if parts.len() <= 1 {
        return title.to_string();
    }
    for &seg in parts[..parts.len() - 1].iter().rev() {
        let cleaned = num_prefix_re().replace(seg, "").trim().to_string();
        if cleaned.chars().count() >= 2 {
            return format!("{cleaned} · {trimmed}");
        }
    }
    title.to_string()
}

/// 推导一篇文档的显示标题（`md` 取首个 `# `、`html` 取 `<title>` 首行、其余退回文件名主干 + 消歧）。
pub fn title_of(rel: &str, head: &str, kind: &str, generic: &[String]) -> String {
    let raw = match kind {
        "md" => first_heading(head),
        "html" => html_title(head),
        _ => String::new(),
    };
    let chosen = if raw.is_empty() {
        let fname = rel.rsplit('/').next().unwrap_or(rel);
        clean_title(fname)
    } else {
        raw
    };
    disambiguate(&chosen, rel, generic)
}

/// 随手记的一行纯文本预览（与 `portal_server.preview` 一致）。
pub fn quick_note_preview(raw: &str, max_chars: usize) -> String {
    let stripped = tag_head_re().replace(raw, "");
    let mut out = Vec::new();
    for ln in stripped.lines() {
        let s = ln.trim();
        if s.is_empty() || s.chars().all(|c| matches!(c, '|' | '-' | ':' | ' ')) {
            continue;
        }
        out.push(s.trim_start_matches('#').trim());
    }
    let joined = out.join(" ");
    let no_img = md_img_re().replace_all(&joined, " ");
    let collapsed = ws_re().replace_all(&no_img, " ");
    collapsed.trim().chars().take(max_chars).collect()
}

/// 从 `changes.jsonl` 尾部读取 7 天内由 Agent 最近修改过的文档署名映射 `{路径: Agent 名字}`。
pub fn agent_marks(vault: &Vault) -> HashMap<String, String> {
    let jp = vault.journal_path();
    let Ok(mut f) = open_regular_read(&jp) else {
        return HashMap::new();
    };
    let Ok(size) = f.seek(SeekFrom::End(0)) else {
        return HashMap::new();
    };
    if size == 0 {
        return HashMap::new();
    }
    let back = size.min(JOURNAL_TAIL_BYTES);
    if f.seek(SeekFrom::Start(size - back)).is_err() {
        return HashMap::new();
    }
    let mut blob = vec![0u8; back as usize];
    if f.read_exact(&mut blob).is_err() {
        return HashMap::new();
    }
    let slice: &[u8] = if back < size {
        match blob.iter().position(|&b| b == b'\n') {
            Some(pos) => &blob[pos + 1..],
            None => &[],
        }
    } else {
        &blob[..]
    };

    let text = String::from_utf8_lossy(slice);
    let mut lines: Vec<&str> = text.split('\n').filter(|l| !l.is_empty()).collect();
    if lines.len() > JOURNAL_TAIL_LINES {
        lines = lines.split_off(lines.len() - JOURNAL_TAIL_LINES);
    }

    let mut last: HashMap<String, Value> = HashMap::new();
    for line in lines {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if let Some(p) = v.get("路径").and_then(Value::as_str) {
            if !p.is_empty() {
                last.insert(p.to_string(), v);
            }
        }
    }

    let now = now_unix_secs();
    let mut out = HashMap::new();
    for (p, e) in last {
        if e.get("来源").and_then(Value::as_str) != Some(SRC_AGENT) {
            continue;
        }
        let raw_who = e.get("代理").and_then(Value::as_str).unwrap_or("");
        let who: String = ctrl_re()
            .replace_all(raw_who, "")
            .trim()
            .chars()
            .take(40)
            .collect::<String>()
            .trim()
            .to_string();
        if who.is_empty() {
            continue;
        }
        let ts_str = e.get("时间").and_then(Value::as_str).unwrap_or("");
        let Ok(ndt) = NaiveDateTime::parse_from_str(ts_str, "%Y-%m-%d %H:%M:%S") else {
            continue;
        };
        let at = Local
            .from_local_datetime(&ndt)
            .earliest()
            .or_else(|| Local.from_local_datetime(&ndt).latest())
            .map(|dt| dt.timestamp() as f64)
            .unwrap_or(0.0);
        let age = now - at;
        if (0.0..=AGENT_MARK_TTL_SECS).contains(&age) {
            out.insert(p, who);
        }
    }
    out
}

// ── 索引状态 ────────────────────────────────────────────────────────

/// 索引状态对象（字段名与 `fulltext.index_status` 100% 对齐）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexStatus {
    #[serde(rename = "状态")]
    pub status: String,
    #[serde(rename = "收录")]
    pub count: usize,
    #[serde(rename = "上次同步")]
    pub last_sync: String,
    #[serde(rename = "流水号", skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    #[serde(rename = "无文本层", skip_serializing_if = "Option::is_none")]
    pub no_text_layer: Option<usize>,
    #[serde(rename = "树版本", skip_serializing_if = "Option::is_none")]
    pub tree_version: Option<String>,
    #[serde(rename = "错误", skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl IndexStatus {
    pub fn unbuilt() -> Self {
        Self {
            status: "未建库".to_string(),
            count: 0,
            last_sync: String::new(),
            seq: None,
            no_text_layer: None,
            tree_version: None,
            error: None,
        }
    }
}

/// 查询笔记本索引状态。
///
/// - 库不存在直接返回 `未建库`，绝不建空库；
/// - `fast = true` 跳过 `无文本层` 筛选计数，附带 `树版本`。
pub fn index_status(vault: &Vault, fast: bool) -> IndexStatus {
    if !vault.db_path().exists() {
        return IndexStatus::unbuilt();
    }
    match connect_ro(vault) {
        Ok(con) => index_status_with_con(vault, &con, fast),
        Err(DbError::NotFound(_)) => IndexStatus::unbuilt(),
        Err(e) => IndexStatus {
            status: "异常".to_string(),
            count: 0,
            last_sync: String::new(),
            seq: None,
            no_text_layer: None,
            tree_version: None,
            error: Some(e.to_string()),
        },
    }
}

/// 复用已有 SQLite 连接查询索引状态。
pub fn index_status_with_con(vault: &Vault, con: &Connection, fast: bool) -> IndexStatus {
    let last_sync = meta_get(con, "上次同步", "");
    let seq: u64 = meta_get(con, "流水号", "0").parse().unwrap_or(0);
    let tree_ver = meta_get(con, "树版本", "");

    let vstate = vault.sync_state();
    let status_word = if vstate.running {
        "同步中"
    } else if !vstate.last_error.is_empty() {
        "异常"
    } else {
        "就绪"
    };

    let count = con
        .query_row("SELECT COUNT(*) FROM 文档", [], |r| r.get::<_, i64>(0))
        .unwrap_or(0)
        .max(0) as usize;

    let (no_text_layer, tree_version) = if fast {
        (None, Some(tree_ver))
    } else {
        let n_empty_pdf = con
            .query_row(
                "SELECT COUNT(*) FROM 文档 WHERE 备注 != '' AND 备注 = '无文本层'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0)
            .max(0) as usize;
        (Some(n_empty_pdf), None)
    };

    IndexStatus {
        status: status_word.to_string(),
        count,
        last_sync,
        seq: Some(seq),
        no_text_layer,
        tree_version,
        error: if status_word == "异常" {
            Some(vstate.last_error)
        } else {
            None
        },
    }
}

// ── 目录树（tree_rows） ──────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TreeSubDir {
    #[serde(rename = "名称")]
    pub name: String,
    #[serde(rename = "份数")]
    pub count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TreeDir {
    #[serde(rename = "名称")]
    pub name: String,
    #[serde(rename = "显示名")]
    pub display_name: String,
    #[serde(rename = "份数")]
    pub count: usize,
    #[serde(rename = "子目录")]
    pub subdirs: Vec<TreeSubDir>,
    #[serde(rename = "本", skip_serializing_if = "Option::is_none")]
    pub notebook: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TreeDoc {
    #[serde(rename = "路径")]
    pub path: String,
    #[serde(rename = "标题")]
    pub title: String,
    #[serde(rename = "类型")]
    pub kind: String,
    #[serde(rename = "改于")]
    pub modified_ts: f64,
    #[serde(rename = "预览")]
    pub preview: String,
    #[serde(rename = "骨架")]
    pub skeleton: String,
    #[serde(rename = "代理", skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(rename = "本", skip_serializing_if = "Option::is_none")]
    pub notebook: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TreeQuickNote {
    #[serde(rename = "路径")]
    pub path: String,
    #[serde(rename = "标题")]
    pub title: String,
    #[serde(rename = "改于")]
    pub modified_ts: f64,
    #[serde(rename = "预览")]
    pub preview: String,
    #[serde(rename = "代理", skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(rename = "本", skip_serializing_if = "Option::is_none")]
    pub notebook: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TreeData {
    pub ok: bool,
    #[serde(rename = "目录")]
    pub dirs: Vec<TreeDir>,
    #[serde(rename = "文档")]
    pub docs: Vec<TreeDoc>,
    #[serde(rename = "附件")]
    pub attachments: Vec<Value>,
    #[serde(rename = "随手记")]
    pub quick_notes: Vec<TreeQuickNote>,
    #[serde(rename = "根文档")]
    pub root_docs: usize,
    #[serde(rename = "总数")]
    pub total: usize,
    #[serde(rename = "生成时间")]
    pub generated_at: String,
}

/// 读取单本的完整目录树数据（兼容 `portal_server.tree_one` 的全部字段与老库无 `骨架` 列容错）。
pub fn tree_rows(vault: &Vault) -> Result<TreeData, IndexError> {
    let con = connect_ro(vault)?;
    let cols = doc_table_columns(&con)?;
    let sk_col = if cols.contains("骨架") { "骨架" } else { "''" };
    let sql = format!(
        "SELECT 路径, 类型, mtime, substr(正文, 1, 4000), {sk_col} \
         FROM 文档 WHERE +类型 IN ('md', 'html') ORDER BY rowid"
    );
    let rows: Vec<(String, String, f64, String, String)> = {
        let mut stmt = con.prepare(&sql)?;
        let out = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    r.get::<_, Option<f64>>(2)?.unwrap_or(0.0),
                    r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                    r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                ))
            })?
            .filter_map(Result::ok)
            .collect();
        out
    };
    let synced = meta_get(&con, "上次同步", "");
    drop(con);

    let cfg = vault.config();
    let generic = &cfg.generic_titles;
    let section_names = &cfg.section_names;
    let nd_rel = cfg.effective_quick_notes_dir().to_string();
    let marks = agent_marks(vault);

    let mut docs: Vec<TreeDoc> = Vec::with_capacity(rows.len());
    for (rel, kind, mt, head, sk) in rows {
        let t_str = title_of(&rel, &head, &kind, generic);
        let modified_ts = (mt * 10.0).round() / 10.0;
        docs.push(TreeDoc {
            agent: marks.get(&rel).cloned(),
            path: rel,
            title: t_str,
            preview: list_preview(&head, &kind),
            kind,
            modified_ts,
            skeleton: sk,
            notebook: None,
        });
    }
    docs.sort_by(|a, b| {
        b.modified_ts
            .total_cmp(&a.modified_ts)
            .then_with(|| a.path.cmp(&b.path))
    });

    // 各层目录累计篇数
    let mut n_dir: BTreeMap<String, usize> = BTreeMap::new();
    for d in &docs {
        let segs: Vec<&str> = d.path.split('/').collect();
        if segs.len() <= 1 {
            continue;
        }
        for i in 0..(segs.len() - 1) {
            let key = segs[..=i].join("/");
            *n_dir.entry(key).or_insert(0) += 1;
        }
    }

    let mut top: BTreeMap<String, Vec<TreeSubDir>> = BTreeMap::new();
    for k in n_dir.keys() {
        if !k.contains('/') {
            top.entry(k.clone()).or_default();
        }
    }
    for (k, &cnt) in &n_dir {
        if k.matches('/').count() == 1 {
            if let Some((parent, child)) = k.split_once('/') {
                top.entry(parent.to_string()).or_default().push(TreeSubDir {
                    name: child.to_string(),
                    count: cnt,
                });
            }
        }
    }

    let dirs: Vec<TreeDir> = top
        .into_iter()
        .map(|(name, subdirs)| {
            let key_head = name.split('、').next().unwrap_or(&name);
            let display_name = section_names
                .get(key_head)
                .cloned()
                .unwrap_or_else(|| name.clone());
            let count = n_dir.get(&name).copied().unwrap_or(0);
            TreeDir {
                name,
                display_name,
                count,
                subdirs,
                notebook: None,
            }
        })
        .collect();

    // 随手记（实时读盘）
    let mut quick_notes: Vec<TreeQuickNote> = Vec::new();
    let nd_full = vault.full_path(&nd_rel);
    if let Ok(entries) = std::fs::read_dir(&nd_full) {
        let mut names: Vec<String> = entries
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|fn_| {
                fn_.ends_with(".md") && !fn_.starts_with('.') && !fn_.starts_with('_')
            })
            .collect();
        names.sort();
        for fn_ in names {
            let full = nd_full.join(&fn_);
            let Ok(mut f) = open_regular_read(&full) else {
                continue;
            };
            let Ok(meta) = f.metadata() else {
                continue;
            };
            let mut raw_bytes = Vec::new();
            if (&mut f).take(20_000).read_to_end(&mut raw_bytes).is_err() {
                continue;
            }
            let raw = String::from_utf8_lossy(&raw_bytes);
            let mt_secs = {
                use std::os::unix::fs::MetadataExt;
                (meta.mtime() as f64) + (meta.mtime_nsec() as f64) / 1e9
            };
            let rel = format!("{nd_rel}/{fn_}");
            let heading = first_heading(&raw);
            let title = if heading.is_empty() {
                clean_title(&fn_)
            } else {
                heading
            };
            quick_notes.push(TreeQuickNote {
                agent: marks.get(&rel).cloned(),
                path: rel,
                title,
                modified_ts: (mt_secs * 10.0).round() / 10.0,
                preview: quick_note_preview(&raw, 200),
                notebook: None,
            });
        }
    }
    quick_notes.sort_by(|a, b| {
        b.modified_ts
            .total_cmp(&a.modified_ts)
            .then_with(|| a.path.cmp(&b.path))
    });

    let root_docs = docs.iter().filter(|d| !d.path.contains('/')).count();
    let total = docs.len();
    let generated_at: String = synced.chars().take(16).collect();

    Ok(TreeData {
        ok: true,
        dirs,
        docs,
        attachments: Vec::new(),
        quick_notes,
        root_docs,
        total,
        generated_at,
    })
}

// ── 库地图（map_rows / map_text） ───────────────────────────────────

/// 地图单行原始记录（对应 `fulltext.map_rows` 五列）。
#[derive(Debug, Clone)]
pub struct MapRow {
    pub path: String,
    pub kind: String,
    pub mtime: f64,
    pub size: u64,
    pub head: String,
}

/// 地图生成结果（字段名与 `fulltext.map_text` 100% 一致）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MapResult {
    pub ok: bool,
    #[serde(rename = "地图")]
    pub map: String,
    #[serde(rename = "篇数")]
    pub doc_count: usize,
    #[serde(rename = "目录数")]
    pub dir_count: usize,
    #[serde(rename = "截断")]
    pub truncated: bool,
    #[serde(rename = "生成时间")]
    pub generated_at: String,
}

/// 从数据库读取地图所需的 5 列（带目录前缀下沉过滤，同 mtime 按路径升序稳定排列）。
pub fn map_rows(con: &Connection, sub: &str) -> rusqlite::Result<Vec<MapRow>> {
    let sub = sub.trim().trim_matches('/');
    if sub.is_empty() {
        let mut stmt = con.prepare(
            "SELECT 路径, 类型, mtime, 大小, substr(正文, 1, 4000) FROM 文档 \
             ORDER BY mtime DESC, 路径 ASC",
        )?;
        let rows = stmt.query_map([], map_row_from_sql)?;
        Ok(rows.flatten().collect())
    } else {
        let pat = format!("{}/%", like_esc(sub));
        let lo = format!("{sub}/");
        let hi = format!("{sub}0"); // ASCII '/' (47) 的下一个字符是 '0' (48)
        let mut stmt = con.prepare(
            "SELECT 路径, 类型, mtime, 大小, substr(正文, 1, 4000) FROM 文档 \
             WHERE 路径 = ?1 OR (路径 LIKE ?2 ESCAPE '\\' AND 路径 >= ?3 AND 路径 < ?4) \
             ORDER BY mtime DESC, 路径 ASC",
        )?;
        let rows = stmt.query_map(params![sub, pat, lo, hi], map_row_from_sql)?;
        Ok(rows.flatten().collect())
    }
}

fn map_row_from_sql(r: &rusqlite::Row<'_>) -> rusqlite::Result<MapRow> {
    Ok(MapRow {
        path: r.get::<_, String>(0)?,
        kind: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
        mtime: r.get::<_, Option<f64>>(2)?.unwrap_or(0.0),
        size: r.get::<_, Option<i64>>(3)?.unwrap_or(0).max(0) as u64,
        head: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
    })
}

struct MapDoc {
    path: String,
    kind: String,
    mtime: f64,
    size: u64,
    title: String,
    gist: String,
}

fn is_cjk_char(ch: char) -> bool {
    matches!(ch, '\u{3000}'..='\u{303F}' | '\u{3400}'..='\u{9FFF}' | '\u{FF00}'..='\u{FFEF}')
}

fn demark(s: &str) -> String {
    let s1 = md_img_re().replace_all(s, " ");
    let s2 = md_link_re().replace_all(&s1, "$1");
    let s3 = md_wiki_re().replace_all(&s2, "$1");
    let s4 = demark_lead_re().replace(&s3, "");
    let s5 = demark_emph_re().replace_all(&s4, "");
    ws_re().replace_all(&s5, " ").trim().to_string()
}

fn size_text(n: u64) -> String {
    if n >= 1_048_576 {
        format!("{:.1}MB", n as f64 / 1_048_576.0)
    } else {
        format!("{:.1}KB", n as f64 / 1024.0)
    }
}

fn join_gist(a: &str, b: &str, listy: bool) -> String {
    if a.is_empty() {
        return b.to_string();
    }
    if listy {
        return format!("{a}、{b}");
    }
    let a_cjk = a.chars().last().is_some_and(is_cjk_char);
    let b_cjk = b.chars().next().is_some_and(is_cjk_char);
    if a_cjk || b_cjk {
        format!("{a}{b}")
    } else {
        format!("{a} {b}")
    }
}

fn map_gist(head: &str, kind: &str, title: &str) -> String {
    if !matches!(kind, "md" | "html") {
        return String::new();
    }
    let stripped;
    let src: &str = if kind == "md" {
        stripped = tag_head_re().replace(head, "");
        stripped.as_ref()
    } else {
        head
    };

    let mut fence = false;
    let mut got = String::new();
    let title_trimmed = title.trim();

    for ln in src.lines() {
        let t = ln.trim();
        if t.starts_with("```") || t.starts_with("~~~") {
            fence = !fence;
            continue;
        }
        if t.is_empty() {
            if got.chars().count() >= MAP_GIST_MIN {
                break;
            }
            continue;
        }
        if fence {
            continue;
        }
        if kind == "md" && t.starts_with('#') {
            if got.chars().count() >= MAP_GIST_MIN {
                break;
            }
            continue;
        }
        if t.chars().all(|c| matches!(c, '|' | '-' | ':' | '=' | ' ')) {
            continue;
        }
        let listy = md_list_re().is_match(t);
        let clean = demark(t);
        if clean.is_empty() || clean == title_trimmed {
            continue;
        }
        got = join_gist(&got, &clean, listy);
        if got.chars().count() >= MAP_ONE {
            break;
        }
    }

    if got.chars().count() > MAP_ONE {
        let truncated: String = got.chars().take(MAP_ONE).collect();
        format!("{truncated}…")
    } else {
        got
    }
}

fn map_line(d: &MapDoc, key: &str) -> String {
    let prefix = if key.is_empty() {
        String::new()
    } else {
        format!("{key}/")
    };
    let name = if !key.is_empty() && d.path.starts_with(&prefix) {
        &d.path[prefix.len()..]
    } else {
        &d.path
    };

    let mut bits: Vec<String> = vec![name.to_string()];
    if matches!(d.kind.as_str(), "md" | "html") {
        if !d.title.is_empty() {
            bits.push(d.title.clone());
        }
        if !d.gist.is_empty() {
            bits.push(d.gist.clone());
        }
    } else {
        let label = if d.kind.is_empty() { "附件" } else { &d.kind };
        bits.push(format!("[{label}]"));
    }
    bits.push(format_stamp(d.mtime, "%Y-%m-%d"));
    bits.push(size_text(d.size));
    bits.join(" · ")
}

fn map_render(docs: &[MapDoc], root_name: &str, per: usize, depth: usize) -> (String, usize) {
    let n_md = docs.iter().filter(|d| d.kind == "md").count();
    let n_html = docs.iter().filter(|d| d.kind == "html").count();
    let n_other = docs.len().saturating_sub(n_md + n_html);
    let newest = docs.iter().map(|d| d.mtime).fold(0.0f64, f64::max);
    let newest_str = if newest > 0.0 {
        let s = format_stamp(newest, "%Y-%m-%d %H:%M");
        if s.is_empty() { "—".to_string() } else { s }
    } else {
        "—".to_string()
    };

    let now_hm = Local::now().format("%Y-%m-%d %H:%M").to_string();
    let mut out = vec![
        format!("# 笔记库地图 · {root_name}"),
        format!(
            "生成于 {now_hm} · 共 {} 篇（md {n_md} · html {n_html} · 其他 {n_other}）· 最近改动 {newest_str}",
            docs.len()
        ),
        "用法：amnote search \"关键词\"；amnote read <路径> --section \"<标题>\"；amnote map --dir <目录> 展开某个目录。".to_string(),
    ];

    let mut recent: Vec<&MapDoc> = docs.iter().collect();
    recent.sort_by(|a, b| {
        b.mtime
            .total_cmp(&a.mtime)
            .then_with(|| a.path.cmp(&b.path))
    });
    recent.truncate(MAP_RECENT);
    if !recent.is_empty() {
        out.push(String::new());
        out.push("## 最近改动".to_string());
        for d in recent {
            let fname = d.path.rsplit('/').next().unwrap_or(&d.path);
            let fallback = clean_title(fname);
            let label = if d.title.is_empty() {
                fallback.as_str()
            } else {
                d.title.as_str()
            };
            out.push(format!(
                "- {} · {} · {}",
                format_stamp(d.mtime, "%Y-%m-%d %H:%M"),
                d.path,
                label
            ));
        }
    }

    let mut groups: BTreeMap<String, Vec<&MapDoc>> = BTreeMap::new();
    for d in docs {
        let parts: Vec<&str> = d.path.split('/').collect();
        let parent_segs: Vec<&str> = parts[..parts.len().saturating_sub(1)]
            .iter()
            .copied()
            .filter(|s| !s.is_empty())
            .collect();
        let key = if depth > 0 && parent_segs.len() > depth {
            parent_segs[..depth].join("/")
        } else {
            parent_segs.join("/")
        };
        groups.entry(key).or_default().push(d);
    }

    out.push(String::new());
    out.push("## 目录".to_string());

    if let Some(mut roots) = groups.remove("") {
        roots.sort_by(|a, b| {
            b.mtime
                .total_cmp(&a.mtime)
                .then_with(|| a.path.cmp(&b.path))
        });
        for d in roots.iter().take(per) {
            out.push(format!("- {}", map_line(d, "")));
        }
        if roots.len() > per {
            out.push(format!(
                "- …及另外 {} 篇（amnote map --max {MAP_MAX_CAP}）",
                roots.len() - per
            ));
        }
    }

    let mut n_dirs = 0usize;
    for (key, mut items) in groups {
        items.sort_by(|a, b| {
            b.mtime
                .total_cmp(&a.mtime)
                .then_with(|| a.path.cmp(&b.path))
        });
        n_dirs += 1;
        out.push(format!("- {key}/（{} 篇）", items.len()));
        for d in items.iter().take(per) {
            out.push(format!("  - {}", map_line(d, &key)));
        }
        if items.len() > per {
            out.push(format!(
                "  - …及另外 {} 篇（amnote map --dir {key}）",
                items.len() - per
            ));
        }
    }

    (format!("{}\n", out.join("\n")), n_dirs)
}

fn in_dir(rel: &str, sub: &str) -> bool {
    rel == sub || rel.starts_with(&format!("{sub}/"))
}

/// 生成与 `fulltext.map_text` 逐字一致的 Markdown 笔记库地图。
pub fn map_text(
    rows: &[MapRow],
    root_name: &str,
    sub: &str,
    per: usize,
    depth: usize,
    budget: usize,
) -> MapResult {
    let sub = sub.trim().trim_matches('/');
    let mut docs = Vec::with_capacity(rows.len());
    for r in rows {
        let fname = r.path.rsplit('/').next().unwrap_or(&r.path);
        if MAP_SKIP.contains(&fname) {
            continue;
        }
        if !sub.is_empty() && !in_dir(&r.path, sub) {
            continue;
        }
        let title = match r.kind.as_str() {
            "md" => first_heading(&r.head),
            "html" => html_title(&r.head),
            _ => String::new(),
        };
        let gist = map_gist(&r.head, &r.kind, &title);
        docs.push(MapDoc {
            path: r.path.clone(),
            kind: r.kind.clone(),
            mtime: r.mtime,
            size: r.size,
            title,
            gist,
        });
    }

    let (mut text, mut n_dirs) = map_render(&docs, root_name, per, depth);
    if text.chars().count() > budget {
        for &step in MAP_STEPS {
            if step >= per {
                continue;
            }
            let (t, nd) = map_render(&docs, root_name, step, depth);
            text = t;
            n_dirs = nd;
            if text.chars().count() <= budget {
                break;
            }
        }
    }

    let cut = text.chars().count() > budget;
    if cut {
        let clipped: String = text.chars().take(budget).collect();
        let before_nl = clipped.rsplit_once('\n').map(|(a, _)| a).unwrap_or(&clipped);
        text = format!(
            "{before_nl}\n…（超出预算，地图截断了。用 --dir 一个目录一个目录地看）\n"
        );
    }

    MapResult {
        ok: true,
        map: text,
        doc_count: docs.len(),
        dir_count: n_dirs,
        truncated: cut,
        generated_at: Local::now().format("%Y-%m-%d %H:%M").to_string(),
    }
}

/// 读取单本索引并直接生成地图（支持单库/多本前缀）。
pub fn vault_map(
    vault: &Vault,
    multi_prefix: bool,
    sub: &str,
    per: usize,
    depth: usize,
    budget: usize,
) -> Result<MapResult, IndexError> {
    let sub_norm = sub.trim().trim_matches('/');
    let con = connect_ro(vault)?;
    let mut rows = map_rows(&con, sub_norm)?;
    drop(con);

    let (root_name, sub_for_text) = if multi_prefix {
        let vname = vault.name();
        for r in &mut rows {
            r.path = format!("{vname}/{}", r.path);
        }
        let s = if sub_norm.is_empty() {
            String::new()
        } else {
            format!("{vname}/{sub_norm}")
        };
        (vname, s)
    } else {
        let rr = vault.real_root();
        let rname = rr
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| rr.to_string_lossy().into_owned());
        (rname, sub_norm.to_string())
    };

    Ok(map_text(&rows, &root_name, &sub_for_text, per, depth, budget))
}

// ── 反链与死链 ──────────────────────────────────────────────────────

/// 单条出链记录（与 `portal_server.links_view` 对齐）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutLink {
    #[serde(rename = "目标")]
    pub target: String,
    #[serde(rename = "文本")]
    pub text: String,
    #[serde(rename = "存在")]
    pub exists: bool,
    #[serde(rename = "类型")]
    pub kind: String,
}

/// 单条反链记录（与 `portal_server.links_view` 对齐）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackLink {
    #[serde(rename = "源")]
    pub source: String,
    #[serde(rename = "文本")]
    pub text: String,
}

/// 死链记录（与 `fulltext.deadlinks` 对齐）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeadLink {
    #[serde(rename = "源")]
    pub source: String,
    #[serde(rename = "目标")]
    pub target: String,
    #[serde(rename = "文本")]
    pub text: String,
}

/// 谁引用了这份文档：路径直指 + `[[题名]]` 按标题或文件名主干匹配，去重排序并排除自链。
pub fn backlinks(vault: &Vault, rel: &str, title: &str, stem: &str) -> Vec<String> {
    let Ok(con) = connect_ro(vault) else {
        return Vec::new();
    };
    let mut rows: HashSet<String> = HashSet::new();
    if let Ok(mut stmt) = con.prepare("SELECT DISTINCT 源 FROM 链接 WHERE 类型='路径' AND 目标=?1") {
        if let Ok(iter) = stmt.query_map([rel], |r| r.get::<_, String>(0)) {
            for src in iter.flatten() {
                rows.insert(src);
            }
        }
    }

    let mut names: HashSet<String> = HashSet::new();
    for cand in [title, stem] {
        let low = cand.trim().to_lowercase();
        if !low.is_empty() {
            names.insert(low);
        }
    }
    if !names.is_empty() {
        if let Ok(mut stmt) = con.prepare("SELECT 源, 目标 FROM 链接 WHERE 类型='题名'") {
            if let Ok(iter) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                ))
            }) {
                for (src, tgt) in iter.flatten() {
                    if names.contains(&tgt.trim().to_lowercase()) {
                        rows.insert(src);
                    }
                }
            }
        }
    }

    rows.remove(rel);
    let mut out: Vec<String> = rows.into_iter().collect();
    out.sort();
    out
}

/// 查出库内所有指到不存在文件的路径链接（`[[题名]]` 不算死链）。
pub fn deadlinks(vault: &Vault) -> Vec<DeadLink> {
    let Ok(con) = connect_ro(vault) else {
        return Vec::new();
    };
    let have: HashSet<String> = con
        .prepare("SELECT 路径 FROM 文档")
        .ok()
        .and_then(|mut s| {
            s.query_map([], |r| r.get::<_, String>(0))
                .ok()
                .map(|it| it.flatten().collect())
        })
        .unwrap_or_default();

    let mut out = Vec::new();
    if let Ok(mut stmt) = con.prepare("SELECT 源, 目标, 文本 FROM 链接 WHERE 类型='路径' ORDER BY 源")
    {
        if let Ok(iter) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                r.get::<_, Option<String>>(2)?.unwrap_or_default(),
            ))
        }) {
            for (src, tgt, txt) in iter.flatten() {
                if !have.contains(&tgt) && !vault.full_path(&tgt).is_file() {
                    out.push(DeadLink {
                        source: src,
                        target: tgt,
                        text: txt,
                    });
                }
            }
        }
    }
    out
}

/// 单篇文档的出链与反链视图（与 `portal_server.links_view` 同口径）。
pub fn links_for_doc(
    vault: &Vault,
    rel: &str,
) -> Result<(Vec<OutLink>, Vec<BackLink>), IndexError> {
    let tree = tree_rows(vault)?;
    let mut titles = HashSet::new();
    let mut stems = HashSet::new();
    let mut my_title = String::new();
    for d in &tree.docs {
        let t_low = d.title.trim().to_lowercase();
        if !t_low.is_empty() {
            titles.insert(t_low.clone());
        }
        let fname = d.path.rsplit('/').next().unwrap_or(&d.path);
        let stem = fname
            .rsplit_once('.')
            .map(|(a, _)| a)
            .unwrap_or(fname)
            .to_lowercase();
        if !stem.is_empty() {
            stems.insert(stem);
        }
        if d.path == rel {
            my_title = t_low;
        }
    }

    let mut mine = HashSet::new();
    let my_fname = rel.rsplit('/').next().unwrap_or(rel);
    let my_stem = my_fname
        .rsplit_once('.')
        .map(|(a, _)| a)
        .unwrap_or(my_fname)
        .trim()
        .to_lowercase();
    if !my_stem.is_empty() {
        mine.insert(my_stem);
    }
    if !my_title.is_empty() {
        mine.insert(my_title);
    }

    let con = connect_ro(vault)?;
    let mut outs = Vec::new();
    {
        let mut stmt = con.prepare("SELECT 类型, 目标, 文本 FROM 链接 WHERE 源=?1")?;
        let rows = stmt.query_map([rel], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                r.get::<_, Option<String>>(2)?.unwrap_or_default(),
            ))
        })?;
        for (kind, tgt, txt) in rows.flatten() {
            let live = if kind == "路径" {
                vault.full_path(&tgt).is_file()
            } else {
                let n = tgt.trim().to_lowercase();
                !n.is_empty() && (stems.contains(&n) || titles.contains(&n))
            };
            outs.push(OutLink {
                target: tgt,
                text: txt,
                exists: live,
                kind,
            });
        }
    }

    let mut backs = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    {
        let mut stmt = con.prepare(
            "SELECT 源, 类型, 目标, 文本 FROM 链接 WHERE 类型='路径' AND 目标=?1 \
             UNION ALL \
             SELECT 源, 类型, 目标, 文本 FROM 链接 WHERE 类型='题名' \
             ORDER BY 源",
        )?;
        let rows = stmt.query_map([rel], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                r.get::<_, Option<String>>(3)?.unwrap_or_default(),
            ))
        })?;
        for (src, kind, tgt, txt) in rows.flatten() {
            if src == rel {
                continue;
            }
            let hit = if kind == "路径" {
                true
            } else {
                mine.contains(&tgt.trim().to_lowercase())
            };
            if hit && seen.insert((src.clone(), txt.clone())) {
                backs.push(BackLink {
                    source: src,
                    text: txt,
                });
            }
        }
    }

    Ok((outs, backs))
}

// ── 最近改动（recent_docs） ─────────────────────────────────────────

/// 最近改动单条记录（字段名与 `portal_server.recent_view` 100% 一致）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentDoc {
    #[serde(rename = "路径")]
    pub path: String,
    #[serde(rename = "标题")]
    pub title: String,
    #[serde(rename = "类型")]
    pub kind: String,
    #[serde(rename = "改于")]
    pub modified_at: String,
    #[serde(rename = "大小")]
    pub size: u64,
    #[serde(rename = "代理", skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(rename = "本", skip_serializing_if = "Option::is_none")]
    pub notebook: Option<String>,
}

/// 查询单本最近 `days` 天内改动的文档（SQL 下沉 `mtime`、`类型` 与 `LIMIT`）。
pub fn recent_docs(
    vault: &Vault,
    days: u32,
    limit: usize,
    types: &[String],
) -> Result<Vec<RecentDoc>, IndexError> {
    let days = days.clamp(1, 365);
    let limit = limit.clamp(1, 500);
    let floor = now_unix_secs() - (days as f64) * 86400.0;

    let mut kinds: Vec<String> = types
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    kinds.sort();
    kinds.dedup();

    let con = match connect_ro(vault) {
        Ok(c) => c,
        Err(DbError::NotFound(_)) => return Ok(Vec::new()),
        Err(e) => return Err(IndexError::from(e)),
    };

    let mut sql = String::from(
        "SELECT 路径, 类型, mtime, 大小, substr(正文, 1, 4000) FROM 文档 WHERE mtime >= ?",
    );
    let mut bind_vals: Vec<SqlValue> = vec![SqlValue::Real(floor)];
    if !kinds.is_empty() {
        let ph = vec!["?"; kinds.len()].join(",");
        sql.push_str(&format!(" AND lower(类型) IN ({ph})"));
        for k in &kinds {
            bind_vals.push(SqlValue::Text(k.clone()));
        }
    }
    sql.push_str(" ORDER BY mtime DESC, 路径 ASC LIMIT ?");
    bind_vals.push(SqlValue::Integer(limit as i64));

    let rows: Vec<(String, String, f64, u64, String)> = {
        let mut stmt = con.prepare(&sql)?;
        let out = stmt
            .query_map(rusqlite::params_from_iter(bind_vals), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    r.get::<_, Option<f64>>(2)?.unwrap_or(0.0),
                    r.get::<_, Option<i64>>(3)?.unwrap_or(0).max(0) as u64,
                    r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                ))
            })?
            .filter_map(Result::ok)
            .collect();
        out
    };
    drop(con);

    let generic = vault.config().generic_titles;
    let marks = agent_marks(vault);

    let mut out = Vec::with_capacity(rows.len());
    for (rel, kind, mt, size, head) in rows {
        out.push(RecentDoc {
            title: title_of(&rel, &head, &kind, &generic),
            agent: marks.get(&rel).cloned(),
            path: rel,
            kind,
            modified_at: format_mtime_text(mt),
            size,
            notebook: None,
        });
    }
    Ok(out)
}

/// 跨多本聚合最近改动文档（自动补前缀与 `本` 字段并按时间倒序归并）。
pub fn recent_docs_all(
    registry: &VaultRegistry,
    days: u32,
    limit: usize,
    types: &[String],
    nb_filter: &str,
) -> Result<Vec<RecentDoc>, IndexError> {
    let limit = limit.clamp(1, 500);
    let which = registry.pick_notebooks(nb_filter);
    let is_multi = registry.is_multi();
    let mut rows = Vec::new();
    for v in which {
        let mut one = recent_docs(&v, days, limit, types)?;
        for d in &mut one {
            d.path = registry.out_path(&v, &d.path);
            if is_multi {
                d.notebook = Some(v.name());
            }
        }
        rows.extend(one);
    }
    rows.sort_by(|a, b| {
        let ord = match (a.modified_at.is_empty(), b.modified_at.is_empty()) {
            (true, true) => std::cmp::Ordering::Equal,
            (true, false) => std::cmp::Ordering::Greater,
            (false, true) => std::cmp::Ordering::Less,
            (false, false) => b.modified_at.cmp(&a.modified_at),
        };
        ord.then_with(|| a.path.cmp(&b.path))
    });
    rows.truncate(limit);
    Ok(rows)
}
