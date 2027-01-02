//! 统一数据源（在线 HTTP 优先 + 离线纯只读回退）及多笔记本、读表辅助。

use std::path::Path;

use serde_json::{json, Value};

use crate::client::{discover, OnlineClient};
use crate::common::{
    clean, nb_have, nb_same, stamp_get, stamp_put, CliError, EXIT_REJECTED, EXIT_UNAVAILABLE,
    EXIT_USAGE, READ_CMDS, WRITE_CMDS,
};
use crate::offline::OfflineClient;

/// 统一数据源：在线门户服务或离线只读索引。
#[derive(Debug)]
pub enum DataSource {
    Online(OnlineClient),
    Offline(OfflineClient),
}

impl DataSource {
    pub fn is_online(&self) -> bool {
        matches!(self, DataSource::Online(_))
    }

    pub fn is_offline(&self) -> bool {
        matches!(self, DataSource::Offline(_))
    }

    pub fn root(&self) -> &str {
        match self {
            DataSource::Online(c) => &c.root,
            DataSource::Offline(c) => &c.root,
        }
    }

    pub fn st(&self) -> &Value {
        match self {
            DataSource::Online(c) => &c.st,
            DataSource::Offline(c) => &c.st,
        }
    }

    pub fn set_st(&mut self, st: Value) {
        match self {
            DataSource::Online(c) => c.st = st,
            DataSource::Offline(c) => c.st = st,
        }
    }

    pub fn last_raw(&self) -> &str {
        match self {
            DataSource::Online(c) => &c.last_raw,
            DataSource::Offline(c) => &c.last_raw,
        }
    }

    pub fn clear_last_raw(&mut self) {
        match self {
            DataSource::Online(c) => c.last_raw.clear(),
            DataSource::Offline(c) => c.last_raw.clear(),
        }
    }

    pub fn status(&mut self) -> Result<Value, CliError> {
        match self {
            DataSource::Online(c) => c.status(),
            DataSource::Offline(c) => c.status(),
        }
    }

    pub fn notebooks(&mut self) -> Result<Value, CliError> {
        match self {
            DataSource::Online(c) => c.notebooks(),
            DataSource::Offline(c) => c.notebooks(),
        }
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
        match self {
            DataSource::Online(c) => c.search(q, n, offset, dir, doc_type, since, sort, nb),
            DataSource::Offline(c) => c.search(q, n, offset, dir, doc_type, since, sort),
        }
    }

    pub fn map(
        &mut self,
        dir: Option<&str>,
        max: Option<usize>,
        depth: Option<usize>,
        budget: Option<usize>,
        nb: Option<&str>,
    ) -> Result<Value, CliError> {
        match self {
            DataSource::Online(c) => c.map(dir, max, depth, budget, nb),
            DataSource::Offline(c) => c.map(dir, max, depth, budget),
        }
    }

    pub fn read(
        &mut self,
        path: &str,
        section: Option<&str>,
        lines: Option<&str>,
    ) -> Result<Value, CliError> {
        match self {
            DataSource::Online(c) => c.read(path, section, lines),
            DataSource::Offline(c) => c.read(path, section, lines),
        }
    }

    pub fn outline(&mut self, path: &str) -> Result<Value, CliError> {
        match self {
            DataSource::Online(c) => c.outline(path),
            DataSource::Offline(c) => c.outline(path),
        }
    }

    pub fn tree(&mut self) -> Result<Value, CliError> {
        match self {
            DataSource::Online(c) => c.tree(),
            DataSource::Offline(c) => c.tree(),
        }
    }

    pub fn recent(
        &mut self,
        days: Option<u32>,
        n: Option<usize>,
        doc_type: Option<&str>,
        nb: Option<&str>,
    ) -> Result<Value, CliError> {
        match self {
            DataSource::Online(c) => c.recent(days, n, doc_type, nb),
            DataSource::Offline(c) => c.recent(days, n, doc_type),
        }
    }

    pub fn links(&mut self, path: &str) -> Result<Value, CliError> {
        match self {
            DataSource::Online(c) => c.links(path),
            DataSource::Offline(c) => c.links(path),
        }
    }

    pub fn save(&mut self, payload: &Value) -> Result<Value, CliError> {
        match self {
            DataSource::Online(c) => c.save(payload),
            DataSource::Offline(c) => c.refuse_write(),
        }
    }

    pub fn trash(&mut self, path: &str) -> Result<Value, CliError> {
        match self {
            DataSource::Online(c) => c.trash(path),
            DataSource::Offline(c) => c.refuse_write(),
        }
    }

    pub fn agent_setup(
        &mut self,
        action: Option<&str>,
        nb: Option<&str>,
    ) -> Result<Value, CliError> {
        match self {
            DataSource::Online(c) => c.agent_setup(action, nb),
            DataSource::Offline(c) => c.refuse_write(),
        }
    }
}

/// 校验服务端返回 `ok == true`，否则返回退出码 4。
pub fn need_ok(d: &Value) -> Result<(), CliError> {
    if !d.is_object() {
        return Err(CliError::fail("服务返回的形状不对", EXIT_REJECTED));
    }
    if d.get("ok").and_then(Value::as_bool).unwrap_or(false) {
        return Ok(());
    }
    let msg = d
        .get("错误")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("服务端拒绝了这次请求");
    Err(CliError::fail(msg, EXIT_REJECTED))
}

/// 判断响应是否为写冲突（`代码 == "conflict"` 或 `需确认 == true`）。
pub fn is_clash(d: &Value) -> bool {
    d.get("代码").and_then(Value::as_str) == Some("conflict")
        || d.get("需确认").and_then(Value::as_bool).unwrap_or(false)
}

// ── 多笔记本辅助 ────────────────────────────────────────────────────

/// 返回 `(是否多本, 笔记本条目表)`；问不出来就当单本。
pub fn nb_state(src: &DataSource) -> (bool, Vec<Value>) {
    let st = src.st();
    let multi = st.get("模式").and_then(Value::as_str) == Some("多");
    let rows = st
        .get("笔记本")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    (multi, rows)
}

/// 按 NFC + 大小写无关查找指定笔记本。
pub fn nb_find<'a>(rows: &'a [Value], name: &str) -> Option<&'a Value> {
    if name.trim().is_empty() {
        return None;
    }
    rows.iter()
        .find(|e| e.get("名字").and_then(Value::as_str).is_some_and(|n| nb_same(n, name)))
}

/// 默认笔记本：标了「默认」的那本，否则第一本。
pub fn nb_default<'a>(rows: &'a [Value]) -> Option<&'a Value> {
    rows.iter()
        .find(|e| e.get("默认").and_then(Value::as_bool).unwrap_or(false))
        .or_else(|| rows.first())
}

/// 仅在名字对不上时向在线服务刷新一次 `/__status`，供 MCP 长期存活场景识别新加的本。
pub fn nb_reload(src: &mut DataSource) -> Vec<Value> {
    let old = nb_state(src).1;
    if !src.is_online() {
        return old;
    }
    if let Ok(fresh) = src.status() {
        if fresh.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            let rows = fresh
                .get("笔记本")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            src.set_st(fresh);
            return rows;
        }
    }
    old
}

/// 校验 `-n/--notebook` 指向的笔记本记录；不存在时退出码 2。
pub fn nb_need(src: &mut DataSource, name: &str) -> Result<Value, CliError> {
    let (_, mut rows) = nb_state(src);
    if let Some(found) = nb_find(&rows, name) {
        return Ok(found.clone());
    }
    rows = nb_reload(src);
    if let Some(found) = nb_find(&rows, name) {
        return Ok(found.clone());
    }
    Err(CliError::fail(
        format!("找不到叫「{name}」的笔记本。{}", nb_have(&rows)),
        EXIT_UNAVAILABLE,
    ))
}

/// `search` / `recent` / `map` 的 `--notebook` 参数解析为查询串 `nb=`。
pub fn nb_query(src: &mut DataSource, name: Option<&str>) -> Result<Option<String>, CliError> {
    let Some(n) = name.filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let rec = nb_need(src, n)?;
    let canon = rec
        .get("名字")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(n);
    Ok(Some(canon.to_string()))
}

/// 吃路径的命令上补齐 `-n/--notebook` 对应的笔记本前缀（单本时原样不动）。
pub fn nb_path(src: &mut DataSource, path: &str, name: Option<&str>) -> Result<String, CliError> {
    let Some(n) = name.filter(|s| !s.is_empty()) else {
        return Ok(path.to_string());
    };
    let rec = nb_need(src, n)?;
    let (multi, _) = nb_state(src);
    if !multi {
        return Ok(path.to_string());
    }
    let who = rec
        .get("名字")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(n);
    let head = path.split('/').next().unwrap_or("");
    if nb_same(head, who) {
        return Ok(path.to_string());
    }
    Ok(format!("{who}/{}", path.trim_start_matches('/')))
}

// ── 读表按本拆分（保证单本/多本读表键一致） ────────────────────────

pub fn stamp_split(src: &DataSource, path: &str) -> (String, String) {
    let (multi, rows) = nb_state(src);
    let root = src.root().to_string();
    if multi && !path.is_empty() {
        let mut parts = path.splitn(2, '/');
        let first = parts.next().unwrap_or("");
        let rest = parts.next().unwrap_or("");
        if let Some(rec) = nb_find(&rows, first) {
            let nb_root = rec
                .get("路径")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&root);
            return (nb_root.to_string(), rest.to_string());
        }
    }
    (root, path.to_string())
}

pub fn stamp_seen(src: &DataSource, path: &str, when: Option<&str>) {
    if let Some(w) = when {
        let (v, rel) = stamp_split(src, path);
        stamp_put(&v, &rel, w);
    }
}

pub fn stamp_of(src: &DataSource, path: &str) -> String {
    let (v, rel) = stamp_split(src, path);
    stamp_get(&v, &rel)
}

/// 推算新建笔记的目标相对路径（与 `amnote_cli.py::_new_path` 口径一致）。
pub fn new_path(
    src: &mut DataSource,
    title: &str,
    dir_arg: Option<&str>,
    nb: Option<&str>,
) -> Result<String, CliError> {
    let mut title = clean(title, 120);
    if title.is_empty() {
        return Err(CliError::fail("标题不能是空的", EXIT_USAGE));
    }
    if title.contains('/') {
        return Err(CliError::fail(
            "标题里不能有斜杠（要放进某个目录用 --dir）",
            EXIT_USAGE,
        ));
    }
    if !title.ends_with(".md") {
        title.push_str(".md");
    }

    let mut book = match nb.filter(|s| !s.is_empty()) {
        Some(n) => Some(nb_need(src, n)?),
        None => None,
    };
    let (multi, rows) = nb_state(src);
    if multi && book.is_none() {
        book = nb_default(&rows).cloned();
        if book.is_none() {
            return Err(CliError::fail("还没有添加任何笔记本。", EXIT_UNAVAILABLE));
        }
    }

    let dir_str = match dir_arg {
        None => {
            if multi {
                let b = book.as_ref().unwrap();
                let bname = b.get("名字").and_then(Value::as_str).unwrap_or("");
                let qdir = b
                    .get("随手记目录")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("随手记")
                    .trim_matches('/');
                format!("{bname}/{qdir}")
            } else {
                let st = src.status()?;
                need_ok(&st)?;
                st.get("随手记目录")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("随手记")
                    .trim_matches('/')
                    .to_string()
            }
        }
        Some(raw_dir) => {
            let mut d = raw_dir.trim().trim_matches('/').to_string();
            let head = d.split('/').next().unwrap_or("");
            if multi {
                let b = book.as_ref().unwrap();
                let who = b.get("名字").and_then(Value::as_str).unwrap_or("");
                let has_nb = nb.is_some_and(|s| !s.is_empty());
                let done = if has_nb {
                    nb_same(head, who)
                } else {
                    nb_find(&rows, head).is_some()
                };
                if !done {
                    d = if d.is_empty() {
                        who.to_string()
                    } else {
                        format!("{who}/{d}")
                    };
                }
            }
            d
        }
    };

    if !dir_str.is_empty() && dir_str != "." {
        Ok(format!("{dir_str}/{title}"))
    } else {
        Ok(title)
    }
}

/// 在多本模式下本地筛选 `/__tree` 结果（与 `amnote_cli.py::_tree_one` 一致）。
/// 返回 `(是否真的筛选过, 结果 JSON)`。
pub fn tree_filter_notebook(
    src: &mut DataSource,
    d: Value,
    name: &str,
) -> Result<(bool, Value), CliError> {
    let rec = nb_need(src, name)?;
    let who = rec
        .get("名字")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(name);
    let (multi, _) = nb_state(src);
    if !multi || !d.get("ok").and_then(Value::as_bool).unwrap_or(false) {
        return Ok((false, d));
    }

    let keep = |arr: Option<&Vec<Value>>| -> Vec<Value> {
        arr.map(|rows| {
            rows.iter()
                .filter(|r| r.get("本").and_then(Value::as_str).unwrap_or("") == who)
                .cloned()
                .collect()
        })
        .unwrap_or_default()
    };

    let docs = keep(d.get("文档").and_then(Value::as_array));
    let dirs = keep(d.get("目录").and_then(Value::as_array));
    let quick = keep(d.get("随手记").and_then(Value::as_array));
    let atts = keep(d.get("附件").and_then(Value::as_array));
    let nbs: Vec<Value> = d
        .get("笔记本")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter(|x| x.get("名字").and_then(Value::as_str).unwrap_or("") == who)
                .cloned()
                .collect()
        })
        .unwrap_or_default();

    let total = docs.len();
    let root_docs = docs
        .iter()
        .filter(|r| {
            r.get("路径")
                .and_then(Value::as_str)
                .unwrap_or("")
                .matches('/')
                .count()
                <= 1
        })
        .count();

    let mut out = d;
    if let Some(obj) = out.as_object_mut() {
        obj.insert("文档".to_string(), json!(docs));
        obj.insert("目录".to_string(), json!(dirs));
        obj.insert("随手记".to_string(), json!(quick));
        obj.insert("附件".to_string(), json!(atts));
        obj.insert("笔记本".to_string(), json!(nbs));
        obj.insert("总数".to_string(), json!(total));
        obj.insert("根文档".to_string(), json!(root_docs));
    }
    Ok((true, out))
}

/// 建立数据源：优先在线探测；门户没开时按命令类型回退离线只读通道，否则按退出码 2 干净退出。
pub fn make_source(
    vault: &str,
    agent: &str,
    cmd: &str,
    quiet: bool,
) -> Result<DataSource, CliError> {
    if let Some(online) = discover(vault, agent)? {
        return Ok(DataSource::Online(online));
    }

    let is_read = READ_CMDS.contains(&cmd);
    let is_write = WRITE_CMDS.contains(&cmd);
    if is_read && !vault.is_empty() {
        let db = Path::new(vault).join(".amnote").join("fulltext.db");
        if db.is_file() {
            if !quiet {
                eprintln!("AM·Note 没在运行，用的是上次的索引。");
            }
            return Ok(DataSource::Offline(OfflineClient::new(vault)?));
        }
    }

    if vault.is_empty() {
        return Err(CliError::fail(
            "不知道要用哪个笔记库。加 --vault <文件夹>，或者设 AMNOTE_VAULT。",
            EXIT_UNAVAILABLE,
        ));
    }
    if !Path::new(vault).is_dir() {
        return Err(CliError::fail(
            format!(
                "AM·Note 没在运行，「{vault}」这个名字要它开着才认得出来。打开 AM·Note，或者用 --vault <文件夹>。"
            ),
            EXIT_UNAVAILABLE,
        ));
    }
    if is_read {
        let amdir = Path::new(vault).join(".amnote");
        return Err(CliError::fail(
            format!(
                "AM·Note 没在运行，{} 里也没有上次的索引。打开 AM·Note 再试。",
                amdir.display()
            ),
            EXIT_UNAVAILABLE,
        ));
    }
    if is_write {
        return Err(CliError::fail(
            "AM·Note 没在运行。写笔记要先打开它。",
            EXIT_UNAVAILABLE,
        ));
    }
    Err(CliError::fail(
        "AM·Note 没在运行。打开它再试。",
        EXIT_UNAVAILABLE,
    ))
}
