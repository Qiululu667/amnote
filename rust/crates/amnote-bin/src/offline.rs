//! 离线纯只读通道：直接以 `SQLITE_OPEN_READ_ONLY` 读取 `<库根>/.amnote/fulltext.db`。
//!
//! 严格红线：
//! - 绝不往库目录写入任何字节（不建 `.amnote/`、不建空库、不生成 `-wal`/`-shm`）；
//! - 缺库时立刻提示打开 AM·Note 并返回退出码 2；
//! - 索引表批量预览读取严格遵循 `substr(正文, 1, 4000)` 轻量截断口径；
//! - 写操作一律拒绝（退出码 2）。

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use core_extract::html::html_title;
use core_extract::markdown::{
    clean_title, extract_links, first_heading, lines_of, list_preview, md_headings, text_slice,
};
use core_fs::{is_strictly_within, open_regular_read, realpath_lex, seg_blocked};
use core_index::{
    backlinks, connect_ro, format_mtime_text, index_status, map_rows, map_text, search,
    IndexError, SearchOptions, Vault, MAP_BUDGET, MAP_BUDGET_CAP, MAP_DEPTH_CAP, MAP_MAX,
    MAP_MAX_CAP,
};
use rusqlite::types::Value as SqlValue;
use serde_json::{json, Value};

use crate::common::{err_json, CliError, EXIT_UNAVAILABLE};

/// 离线纯只读数据源（对应 `amnote_cli.py` 的 `Offline`）。
#[derive(Debug)]
pub struct OfflineClient {
    pub root: String,
    pub last_raw: String,
    pub st: Value,
    vault: Vault,
}

impl OfflineClient {
    pub fn new(vault_root: &str) -> Result<Self, CliError> {
        let root_path = PathBuf::from(vault_root);
        let amdir = root_path.join(".amnote");
        let db_path = amdir.join("fulltext.db");
        if !db_path.is_file() {
            return Err(CliError::fail(
                format!(
                    "AM·Note 没在运行，{} 里也没有上次的索引。打开 AM·Note 再试。",
                    amdir.display()
                ),
                EXIT_UNAVAILABLE,
            ));
        }

        let name = root_name_of(&root_path, vault_root);
        let vault = Vault::new("", &root_path, &name, "", "", true, Some(true));
        // 先验证一次纯只读打开是否可行（绝不建空库或写磁盘）
        connect_ro(&vault).map_err(|_| {
            CliError::fail(
                format!(
                    "AM·Note 没在运行，{} 里的索引打不开。打开 AM·Note 再试。",
                    amdir.display()
                ),
                EXIT_UNAVAILABLE,
            )
        })?;

        let book = Self::make_book(vault_root, 0);
        let st = json!({
            "模式": "单",
            "笔记本": [book],
        });
        Ok(Self {
            root: vault_root.to_string(),
            last_raw: String::new(),
            st,
            vault,
        })
    }

    fn make_book(root: &str, count: usize) -> Value {
        let name = root_name_of(Path::new(root), root);
        json!({
            "id": "",
            "名字": name,
            "路径": root,
            "颜色": "",
            "状态": "本地索引",
            "收录": count,
            "随手记目录": "随手记",
            "默认": true,
        })
    }

    /// 离线标题口径：md 取首个 `# `，html 取抽取首行，都没有则退回文件名主干。
    fn title_of(rel: &str, kind: &str, body: &str) -> String {
        let t = match kind {
            "md" => first_heading(body),
            "html" => html_title(body),
            _ => String::new(),
        };
        if t.is_empty() {
            let fname = rel.rsplit('/').next().unwrap_or(rel);
            clean_title(fname)
        } else {
            t
        }
    }

    /// 校验库内相对路径词法合法性：拒绝空段、`.`、`..`、反斜杠、空字节及受限段（`.amnote`、隐藏目录等）。
    fn rel_lex_ok(rel: &str) -> bool {
        if rel.is_empty() || rel.starts_with('/') || rel.contains('\0') || rel.contains('\\') {
            return false;
        }
        for seg in rel.split('/') {
            if seg.is_empty() || seg == "." || seg == ".." || seg_blocked(seg) {
                return false;
            }
        }
        true
    }

    /// 将相对路径解析为库内安全路径，阻止路径穿越、隐藏/内部目录与库外软链读取。
    fn safe_full(&self, rel: &str) -> Option<PathBuf> {
        if !Self::rel_lex_ok(rel) {
            return None;
        }
        let mut p = PathBuf::from(&self.root);
        for seg in rel.split('/') {
            p.push(seg);
        }
        let real_root = realpath_lex(Path::new(&self.root)).ok()?;
        let real_target = realpath_lex(&p).ok()?;
        if !is_strictly_within(&real_target, &real_root) {
            return None;
        }
        let rel_real = real_target.strip_prefix(&real_root).ok()?;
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
        if fs::metadata(&real_target).is_err() {
            return None;
        }
        Some(real_target)
    }

    /// 从磁盘以非阻塞普通文件方式现读全文及元信息（正文、字节数、mtime）。
    fn disk_read(&self, rel: &str) -> Option<(String, u64, f64)> {
        let full = self.safe_full(rel)?;
        let mut f = open_regular_read(&full).ok()?;
        let meta = f.metadata().ok()?;
        let mut bytes = Vec::new();
        f.read_to_end(&mut bytes).ok()?;
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let mtime = (meta.mtime() as f64) + (meta.mtime_nsec() as f64) / 1e9;
        Some((text, meta.len(), mtime))
    }

    /// 批量查一批路径的类型与前 4000 字预览正文（每批 400 条）。
    fn fetch_preview_bodies(&self, rels: &[String]) -> HashMap<String, (String, String)> {
        let mut uniq = Vec::new();
        let mut seen = HashSet::new();
        for r in rels {
            if !r.is_empty() && seen.insert(r.clone()) {
                uniq.push(r.clone());
            }
        }
        if uniq.is_empty() {
            return HashMap::new();
        }
        let Ok(con) = connect_ro(&self.vault) else {
            return HashMap::new();
        };
        let mut out = HashMap::new();
        for chunk in uniq.chunks(400) {
            let ph = vec!["?"; chunk.len()].join(",");
            let sql = format!(
                "SELECT 路径, 类型, substr(正文, 1, 4000) FROM 文档 WHERE 路径 IN ({ph})"
            );
            let Ok(mut stmt) = con.prepare(&sql) else {
                continue;
            };
            let Ok(rows) = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                ))
            }) else {
                continue;
            };
            for (rel, kind, body) in rows.flatten() {
                out.insert(rel, (kind, body));
            }
        }
        out
    }

    /// 按路径查询单条索引记录（仅在离线 links / outline 需要时使用）。
    fn fetch_one_row(&self, rel: &str, preview_only: bool) -> Option<(String, String, f64, u64, String)> {
        let con = connect_ro(&self.vault).ok()?;
        let body_col = if preview_only {
            "substr(正文, 1, 4000)"
        } else {
            "正文"
        };
        let sql = format!("SELECT 路径, 类型, mtime, 大小, {body_col} FROM 文档 WHERE 路径=?1");
        con.query_row(&sql, [rel], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                r.get::<_, Option<f64>>(2)?.unwrap_or(0.0),
                r.get::<_, Option<i64>>(3)?.unwrap_or(0).max(0) as u64,
                r.get::<_, Option<String>>(4)?.unwrap_or_default(),
            ))
        })
        .ok()
    }

    /// 全表轻量扫描（仅取前 4000 字预览正文）。
    fn fetch_preview_rows(&self) -> Result<Vec<(String, String, f64, u64, String)>, CliError> {
        let con = connect_ro(&self.vault)
            .map_err(|e| CliError::fail(format!("离线索引读不了：{e}"), EXIT_UNAVAILABLE))?;
        let mut stmt = con
            .prepare("SELECT 路径, 类型, mtime, 大小, substr(正文, 1, 4000) FROM 文档")
            .map_err(|e| CliError::fail(format!("离线索引读不了：{e}"), EXIT_UNAVAILABLE))?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    r.get::<_, Option<f64>>(2)?.unwrap_or(0.0),
                    r.get::<_, Option<i64>>(3)?.unwrap_or(0).max(0) as u64,
                    r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                ))
            })
            .map_err(|e| CliError::fail(format!("离线索引读不了：{e}"), EXIT_UNAVAILABLE))?;
        Ok(rows.flatten().collect())
    }

    fn fetch_all_paths(&self) -> HashSet<String> {
        let Ok(con) = connect_ro(&self.vault) else {
            return HashSet::new();
        };
        let Ok(mut stmt) = con.prepare("SELECT 路径 FROM 文档") else {
            return HashSet::new();
        };
        let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) else {
            return HashSet::new();
        };
        rows.flatten().collect()
    }

    // ── 9 条只读路由的离线实现 ──────────────────────────────────────

    pub fn status(&self) -> Result<Value, CliError> {
        let st = index_status(&self.vault, true);
        Ok(json!({
            "ok": true,
            "状态": "离线",
            "端口": 0,
            "库根": self.root,
            "上次扫描": st.last_sync,
            "索引": {
                "收录": st.count,
                "状态": st.status,
            },
            "门禁": true,
            "随手记目录": "随手记",
            "离线": true,
        }))
    }

    pub fn notebooks(&self) -> Result<Value, CliError> {
        let count = index_status(&self.vault, true).count;
        Ok(json!({
            "ok": true,
            "笔记本": [Self::make_book(&self.root, count)],
            "模式": "单",
            "默认": "",
            "持久": false,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn search(
        &self,
        q: &str,
        n: Option<usize>,
        offset: Option<usize>,
        dir: Option<&str>,
        doc_type: Option<&str>,
        since: Option<&str>,
        sort: Option<&str>,
    ) -> Result<Value, CliError> {
        let limit = n.unwrap_or(200).clamp(1, 500);
        let off = offset.unwrap_or(0);
        let types: Vec<String> = doc_type
            .unwrap_or("")
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        let opts = SearchOptions {
            query: q.to_string(),
            limit,
            offset: off,
            subdir: dir.unwrap_or("").trim().trim_matches('/').to_string(),
            types,
            since: since.map(str::to_string),
            sort: sort.unwrap_or("score").to_string(),
        };

        let mut res = match search(&self.vault, &opts) {
            Ok(r) => r,
            Err(IndexError::InvalidSince(_)) => {
                return Ok(err_json(
                    "since 要写成天数（7）或日期（2026-09-01）",
                    "bad_type",
                ));
            }
            Err(e) => {
                return Err(CliError::fail(
                    format!("离线搜索失败：{e}"),
                    EXIT_UNAVAILABLE,
                ));
            }
        };

        let rels: Vec<String> = res.results.iter().map(|h| h.path.clone()).collect();
        let bodies = self.fetch_preview_bodies(&rels);
        for hit in &mut res.results {
            let (kind, body) = bodies
                .get(&hit.path)
                .map(|(k, b)| (k.as_str(), b.as_str()))
                .unwrap_or((hit.kind.as_str(), ""));
            let k = if kind.is_empty() {
                hit.kind.as_str()
            } else {
                kind
            };
            hit.title = Some(Self::title_of(&hit.path, k, body));
        }

        serde_json::to_value(res)
            .map_err(|e| CliError::fail(format!("序列化搜索结果失败：{e}"), EXIT_UNAVAILABLE))
    }

    pub fn map(
        &self,
        dir: Option<&str>,
        max: Option<usize>,
        depth: Option<usize>,
        budget: Option<usize>,
    ) -> Result<Value, CliError> {
        let per = max.unwrap_or(MAP_MAX).clamp(1, MAP_MAX_CAP);
        let deep = depth.unwrap_or(0).clamp(0, MAP_DEPTH_CAP);
        let room = budget.unwrap_or(MAP_BUDGET).clamp(1000, MAP_BUDGET_CAP);
        let sub = dir.unwrap_or("");
        let con = connect_ro(&self.vault)
            .map_err(|e| CliError::fail(format!("离线索引读不了：{e}"), EXIT_UNAVAILABLE))?;
        let rows = map_rows(&con, sub)
            .map_err(|e| CliError::fail(format!("读取库地图失败：{e}"), EXIT_UNAVAILABLE))?;
        drop(con);

        let name = root_name_of(Path::new(&self.root), &self.root);
        let res = map_text(&rows, &name, sub, per, deep, room);
        serde_json::to_value(res)
            .map_err(|e| CliError::fail(format!("序列化库地图失败：{e}"), EXIT_UNAVAILABLE))
    }

    pub fn read(
        &self,
        path: &str,
        section: Option<&str>,
        lines: Option<&str>,
    ) -> Result<Value, CliError> {
        if !path.ends_with(".md") {
            return Ok(err_json("只有 md 能读源码", "bad_type"));
        }
        let Some((text, size, mtime)) = self.disk_read(path) else {
            return Ok(err_json(&format!("找不到这份：{path}"), "gone"));
        };
        let sec = section.unwrap_or("");
        let lns = lines.unwrap_or("");
        let cut = match text_slice(&text, sec, lns) {
            Ok(c) => c,
            Err("bad_lines") => return Ok(err_json("lines 要写成 A-B", "bad_type")),
            Err("out_of_range") => return Ok(err_json("行号超出这份的范围", "gone")),
            Err(_) => {
                return Ok(err_json(&format!("这份里没有这一节：{sec}"), "gone"));
            }
        };
        Ok(json!({
            "ok": true,
            "路径": path,
            "正文": cut.body,
            "字节": size,
            "改于": format_mtime_text(mtime),
            "行起": cut.line_start,
            "行止": cut.line_end,
            "行数": cut.total_lines,
        }))
    }

    pub fn outline(&self, path: &str) -> Result<Value, CliError> {
        let low = path.to_lowercase();
        if !(low.ends_with(".md") || low.ends_with(".html") || low.ends_with(".htm")) {
            return Ok(err_json("只有 md 和 html 有大纲", "bad_type"));
        }
        let Some((text, _size, mtime)) = self.disk_read(path) else {
            return Ok(err_json(&format!("找不到这份：{path}"), "gone"));
        };
        let kind = if low.ends_with(".md") { "md" } else { "html" };
        let heads: Vec<Value> = if kind == "md" {
            md_headings(&text)
                .into_iter()
                .map(|h| json!({"级": h.level, "文本": h.text, "行": h.line}))
                .collect()
        } else {
            Vec::new()
        };
        let head_body = if kind == "md" {
            text.clone()
        } else {
            self.fetch_one_row(path, true)
                .map(|r| r.4)
                .unwrap_or_default()
        };
        let line_count = lines_of(&text).len();
        let char_count = text.chars().count();
        Ok(json!({
            "ok": true,
            "路径": path,
            "标题": Self::title_of(path, kind, &head_body),
            "大纲": heads,
            "行数": line_count,
            "字数": char_count,
            "改于": format_mtime_text(mtime),
        }))
    }

    pub fn tree(&self) -> Result<Value, CliError> {
        let rows = self.fetch_preview_rows()?;
        let mut docs: Vec<(f64, String, Value)> = Vec::new();
        for (rel, kind, mt, _size, body) in rows {
            if kind != "md" && kind != "html" {
                continue;
            }
            let mt_round = (mt * 10.0).round() / 10.0;
            let title = Self::title_of(&rel, &kind, &body);
            let preview = list_preview(&body, &kind);
            docs.push((
                mt_round,
                rel.clone(),
                json!({
                    "路径": rel,
                    "标题": title,
                    "类型": kind,
                    "改于": mt_round,
                    "预览": preview,
                }),
            ));
        }
        docs.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

        let mut dir_set = BTreeSet::new();
        let mut root_docs = 0usize;
        for (_, rel, _) in &docs {
            if let Some((top, _)) = rel.split_once('/') {
                dir_set.insert(top.to_string());
            } else {
                root_docs += 1;
            }
        }
        let dirs: Vec<Value> = dir_set
            .into_iter()
            .map(|d| json!({"名称": d, "显示名": d, "份数": 0, "子目录": []}))
            .collect();
        let total = docs.len();
        let doc_vals: Vec<Value> = docs.into_iter().map(|(_, _, v)| v).collect();

        Ok(json!({
            "ok": true,
            "目录": dirs,
            "文档": doc_vals,
            "附件": [],
            "随手记": [],
            "根文档": root_docs,
            "总数": total,
            "生成时间": "",
        }))
    }

    pub fn recent(
        &self,
        days: Option<u32>,
        n: Option<usize>,
        doc_type: Option<&str>,
    ) -> Result<Value, CliError> {
        let days = days.unwrap_or(7).clamp(1, 365);
        let limit = n.unwrap_or(50).clamp(1, 500);
        let mut kinds: Vec<String> = doc_type
            .unwrap_or("")
            .split(',')
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        kinds.sort();
        kinds.dedup();

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        let cut = now - (days as f64) * 86400.0;

        let con = connect_ro(&self.vault)
            .map_err(|e| CliError::fail(format!("离线索引读不了：{e}"), EXIT_UNAVAILABLE))?;

        let mut sql = String::from(
            "SELECT 路径, 类型, mtime, 大小, substr(正文, 1, 4000) FROM 文档 WHERE mtime >= ?",
        );
        let mut args: Vec<SqlValue> = vec![SqlValue::Real(cut)];
        if !kinds.is_empty() {
            let ph = vec!["?"; kinds.len()].join(",");
            sql.push_str(&format!(" AND lower(类型) IN ({ph})"));
            for k in &kinds {
                args.push(SqlValue::Text(k.clone()));
            }
        }
        sql.push_str(" ORDER BY mtime DESC LIMIT ?");
        args.push(SqlValue::Integer(limit as i64));

        let mut stmt = con
            .prepare(&sql)
            .map_err(|e| CliError::fail(format!("离线查询最近改动失败：{e}"), EXIT_UNAVAILABLE))?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(args), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    r.get::<_, Option<f64>>(2)?.unwrap_or(0.0),
                    r.get::<_, Option<i64>>(3)?.unwrap_or(0).max(0) as u64,
                    r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                ))
            })
            .map_err(|e| CliError::fail(format!("离线查询最近改动失败：{e}"), EXIT_UNAVAILABLE))?;

        let mut out = Vec::new();
        for (rel, kind, mt, size, body) in rows.flatten() {
            out.push(json!({
                "路径": rel,
                "标题": Self::title_of(&rel, &kind, &body),
                "类型": kind,
                "改于": format_mtime_text(mt),
                "大小": size,
            }));
        }
        Ok(json!({"ok": true, "文档": out}))
    }

    pub fn links(&self, path: &str) -> Result<Value, CliError> {
        if !Self::rel_lex_ok(path) {
            return Ok(err_json(&format!("找不到这份：{path}"), "gone"));
        }
        let row = self.fetch_one_row(path, false);
        let disk = self.disk_read(path).map(|(t, _, _)| t);
        if row.is_none() && disk.is_none() {
            return Ok(err_json(&format!("找不到这份：{path}"), "gone"));
        }
        let text = disk.unwrap_or_else(|| row.as_ref().map(|r| r.4.clone()).unwrap_or_default());

        let mut names = HashSet::new();
        let mut stems = HashSet::new();
        for (rel2, kind2, _mt, _sz, body2) in self.fetch_preview_rows()? {
            let fname = rel2.rsplit('/').next().unwrap_or(&rel2);
            let stem = fname
                .rsplit_once('.')
                .map(|(a, _)| a)
                .unwrap_or(fname)
                .to_lowercase();
            if !stem.is_empty() {
                stems.insert(stem);
            }
            let t = Self::title_of(&rel2, &kind2, &body2).trim().to_lowercase();
            if !t.is_empty() {
                names.insert(t);
            }
        }
        let have = self.fetch_all_paths();

        let mut out_links = Vec::new();
        for link in extract_links(path, &text) {
            let live = if link.kind == "路径" {
                have.contains(&link.target)
                    || self
                        .safe_full(&link.target)
                        .map(|p| p.is_file())
                        .unwrap_or(false)
            } else {
                let n = link.target.trim().to_lowercase();
                !n.is_empty() && (stems.contains(&n) || names.contains(&n))
            };
            out_links.push(json!({
                "目标": link.target,
                "文本": link.text,
                "存在": live,
                "类型": link.kind,
            }));
        }

        let kind0 = row.as_ref().map(|r| r.1.as_str()).unwrap_or("md");
        let title = Self::title_of(path, kind0, &text);
        let fname = path.rsplit('/').next().unwrap_or(path);
        let stem = fname.rsplit_once('.').map(|(a, _)| a).unwrap_or(fname);
        let back: Vec<Value> = backlinks(&self.vault, path, &title, stem)
            .into_iter()
            .map(|s| json!({"源": s, "文本": ""}))
            .collect();

        Ok(json!({
            "ok": true,
            "路径": path,
            "出链": out_links,
            "反链": back,
        }))
    }

    // ── 写操作：离线一律拒绝 ────────────────────────────────────────

    pub fn refuse_write(&self) -> Result<Value, CliError> {
        Err(CliError::fail(
            "AM·Note 没在运行，写笔记要先打开它。",
            EXIT_UNAVAILABLE,
        ))
    }
}

fn root_name_of(path: &Path, fallback: &str) -> String {
    path.file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| fallback.to_string())
}
