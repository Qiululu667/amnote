//! 磁盘扫盘指纹、增量全文同步与索引瘦身（与 `fulltext.py` 100% 口径对齐）。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use chrono::Local;
use core_extract::html::extract_html_file;
use core_extract::markdown::{extract_links, extract_md, skeleton_of, DocLink};
use core_extract::pdf::{pdf_texts, PDF_BATCH, PDF_TIMEOUT};
use core_extract::sheet::extract_sheet;
use core_fs::{
    archive_text, journal_add, prune_backups, size_to_kb, JournalEntry, EVENT_ADD, EVENT_DELETE,
    EVENT_MODIFY, SRC_EXTERNAL,
};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};

use crate::config::classify_ext;
use crate::db::{
    batch_delete_doc_bigrams, batch_upsert_doc_bigrams, collect_doc_bigrams_into, connect_rw,
    fallback_insert_doc_bigrams_i64, fetch_existing_bodies, flush_sorted_bi_inserts,
    is_bigram_index_ready, meta_get, meta_set, rebuild_all_bigrams, BiEntry, BI_FLUSH_THRESHOLD,
    BI_SCHEMA_VERSION,
};
use crate::vault::{now_unix_secs, CachedFingerprint, Fingerprint, Vault};
use crate::IndexError;

/// 每批在写事务外抽取的文件数量（与 `fulltext.SYNC_BATCH_SIZE` 一致）。
pub const SYNC_BATCH_SIZE: usize = 50;

/// 首次冷启动每批抽取写入 `文档`/`链接`/`文档_id` 的文档数（控制常驻小块堆内存峰值）。
const FIRST_RUN_EXTRACT_BATCH: usize = 50;

/// 未挂载 FSEvents 监听时的指纹缓存最小 TTL（秒）。
pub const FP_CACHE_MIN_TTL_SECS: f64 = 2.0;

/// 已挂载 FSEvents 监听时的指纹缓存最小 TTL（秒）：
/// 避免前端每 3 秒 `/__pulse` 触发中小库重复扫盘，同时保留 15 秒兜底应对外置盘掉线。
pub const FP_CACHE_WATCHED_MIN_TTL_SECS: f64 = 15.0;

/// 「读不了」自动重试退避起点与上限（秒）。
pub const UNREAD_FIRST_SECS: f64 = 15.0;
pub const UNREAD_MAX_SECS: f64 = 3600.0;

const UNREAD_NOTES: &[&str] = &["读不了", "打不开这份 xlsx"];

/// 单份扫描到的磁盘文件元信息。
#[derive(Debug, Clone, PartialEq)]
pub struct ScannedFile {
    pub mtime: f64,
    pub size: u64,
    pub kind: &'static str,
}

/// 同步结果报告（JSON 字段与 `fulltext.sync` 100% 一致）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncReport {
    pub ok: bool,
    #[serde(rename = "说明", skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(rename = "收录")]
    pub indexed: usize,
    #[serde(rename = "新增")]
    pub added: usize,
    #[serde(rename = "修改")]
    pub changed: usize,
    #[serde(rename = "删除")]
    pub removed: usize,
    #[serde(rename = "流水")]
    pub journal_written: usize,
    #[serde(rename = "耗时秒")]
    pub elapsed_secs: f64,
    #[serde(rename = "首次建库")]
    pub first_run: bool,
}

impl SyncReport {
    fn skipped(msg: impl Into<String>) -> Self {
        Self {
            ok: false,
            message: Some(msg.into()),
            indexed: 0,
            added: 0,
            changed: 0,
            removed: 0,
            journal_written: 0,
            elapsed_secs: 0.0,
            first_run: false,
        }
    }
}

/// 索引瘦身前后体积（MB）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompactDbMb {
    #[serde(rename = "前")]
    pub before: f64,
    #[serde(rename = "后")]
    pub after: f64,
}

/// 索引瘦身结果报告（JSON 字段与 `fulltext.compact` 100% 一致）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompactReport {
    pub ok: bool,
    #[serde(rename = "重抽")]
    pub reextracted: usize,
    #[serde(rename = "有正文")]
    pub with_body: usize,
    #[serde(rename = "空的")]
    pub empty: usize,
    #[serde(rename = "去重复副本")]
    pub deduped_raw: usize,
    #[serde(rename = "库MB")]
    pub db_mb: CompactDbMb,
    #[serde(rename = "耗时秒")]
    pub elapsed_secs: f64,
}

/// 一次迭代扫描库内所有收录文件，同时算出精确 `Fingerprint`（与 `fulltext.scan_files_and_fp` 同口径）。
///
/// 严格只收普通文件（`symlink_metadata` 判 `is_file()`），跳过符号链接、FIFO、套接字、设备、
/// `.amnote`、跳过目录、噪声目录、噪声文件以及以 `.` / `_` / `~$` 开头的文件。
pub fn scan_files_and_fp(
    vault: &Vault,
    collect: bool,
) -> (Option<HashMap<String, ScannedFile>>, Fingerprint) {
    let rules = vault.rules();
    let root = vault.root();
    let mut out = if collect {
        Some(HashMap::new())
    } else {
        None
    };

    let mut count: usize = 0;
    let mut newest: f64 = 0.0;
    let mut acc: u64 = 0;

    let mut stack: Vec<(PathBuf, String)> = vec![(root, String::new())];
    while let Some((cur_dir, prefix)) = stack.pop() {
        let Ok(read_dir) = fs::read_dir(&cur_dir) else {
            continue;
        };
        let mut subdirs = Vec::new();
        for entry in read_dir.flatten() {
            let fname_os = entry.file_name();
            let Some(name) = fname_os.to_str() else {
                continue;
            };
            let full = entry.path();
            // 使用 lstat（symlink_metadata），绝不跟随符号链接，也绝不阻塞于 FIFO
            let Ok(meta) = fs::symlink_metadata(&full) else {
                continue;
            };
            let ft = meta.file_type();
            if ft.is_dir() {
                if rules.should_skip_dir_name(name) {
                    continue;
                }
                let rel_d = if prefix.is_empty() {
                    name.to_string()
                } else {
                    format!("{prefix}/{name}")
                };
                subdirs.push((full, rel_d));
                continue;
            }
            if !ft.is_file() {
                continue;
            }
            if name.starts_with('.')
                || name.starts_with('_')
                || name.starts_with("~$")
                || rules.noise_files.contains(name)
            {
                continue;
            }
            let Some(kind) = classify_ext(name) else {
                continue;
            };

            let mtime_sec = meta.mtime();
            let mtime_nsec = meta.mtime_nsec();
            let mtime_ns: i128 =
                (mtime_sec as i128) * 1_000_000_000 + (mtime_nsec as i128);
            let mt = (mtime_sec as f64) + (mtime_nsec as f64) / 1_000_000_000.0;
            let size = meta.size();

            count += 1;
            if mt > newest {
                newest = mt;
            }

            let mut path_hasher = crc32fast::Hasher::new();
            path_hasher.update(full.as_os_str().as_bytes());
            let path_crc = path_hasher.finalize();

            let mut entry_hasher = crc32fast::Hasher::new_with_initial(path_crc);
            let tag = format!("{mtime_ns}:{size}");
            entry_hasher.update(tag.as_bytes());
            acc = acc.wrapping_add(entry_hasher.finalize() as u64);

            if let Some(ref mut map) = out {
                let rel_u = if prefix.is_empty() {
                    name.to_string()
                } else {
                    format!("{prefix}/{name}")
                };
                map.insert(
                    rel_u,
                    ScannedFile {
                        mtime: round2(mt),
                        size,
                        kind,
                    },
                );
            }
        }
        if !subdirs.is_empty() {
            stack.extend(subdirs);
        }
    }

    (out, Fingerprint::from_parts(count, newest, acc))
}

/// 自适应缓存 + per-vault Single-Flight 锁指纹计算（与 `portal_server.vault_fingerprint` 一致）。
pub fn vault_fingerprint(vault: &Vault, force: bool) -> Fingerprint {
    if !force {
        if let Some(fp) = try_cached_fp(vault) {
            return fp;
        }
    }
    let _fp_guard = vault.fp_lock.lock().unwrap();
    if !force {
        if let Some(fp) = try_cached_fp(vault) {
            return fp;
        }
    }
    let t0 = Instant::now();
    let (_, fp) = scan_files_and_fp(vault, false);
    let dt = t0.elapsed().as_secs_f64();
    *vault.fp_cache.lock().unwrap() = Some(CachedFingerprint {
        fp,
        cached_at: Instant::now(),
        duration_secs: dt,
    });
    fp
}

fn try_cached_fp(vault: &Vault) -> Option<Fingerprint> {
    let guard = vault.fp_cache.lock().unwrap();
    let cached = guard.as_ref()?;
    let min_ttl = if vault.is_watcher_active() {
        FP_CACHE_WATCHED_MIN_TTL_SECS
    } else {
        FP_CACHE_MIN_TTL_SECS
    };
    let ttl = (8.0 * cached.duration_secs).max(min_ttl);
    if cached.cached_at.elapsed().as_secs_f64() <= ttl {
        Some(cached.fp)
    } else {
        None
    }
}

/// 计算多本注册表的聚合指纹（供 `/__pulse` 使用，离线本不参与统计）。
pub fn combined_fingerprint(
    registry: &crate::vault::VaultRegistry,
    force: bool,
) -> Fingerprint {
    let _ = registry.recheck_offline();
    let mut total_count = 0usize;
    let mut max_latest = 0.0f64;
    let mut total_acc = 0u64;
    for v in registry.online() {
        let fp = vault_fingerprint(&v, force);
        total_count += fp.count;
        if fp.latest_mtime > max_latest {
            max_latest = fp.latest_mtime;
        }
        total_acc = total_acc.wrapping_add(fp.hash_acc);
    }
    Fingerprint::from_parts(total_count, max_latest, total_acc)
}

/// 对单个笔记本执行一次（含并发防重入与自动补跑的）增量全文同步。
pub fn sync_vault(vault: &Vault) -> Result<SyncReport, IndexError> {
    sync_vault_with_log(vault, &mut |_| {})
}

/// 带日志回调的增量全文同步。
pub fn sync_vault_with_log(
    vault: &Vault,
    log: &mut dyn FnMut(&str),
) -> Result<SyncReport, IndexError> {
    {
        let mut st = vault.state_lock.lock().unwrap();
        if st.sync_active {
            st.rerun_pending = true;
            return Ok(SyncReport::skipped("已有一趟在跑，跑完会自动补一轮"));
        }
        st.sync_active = true;
        st.running = true;
        st.rerun_pending = false;
    }

    // RAII 守卫确保无论正常返回、错误还是 panic，都不会把运行中状态永久卡死
    struct SyncGuard<'a> {
        vault: &'a Vault,
        finished_cleanly: bool,
    }
    impl Drop for SyncGuard<'_> {
        fn drop(&mut self) {
            if !self.finished_cleanly {
                let mut st = self.vault.state_lock.lock().unwrap();
                st.sync_active = false;
                st.running = false;
                st.rerun_pending = false;
            }
        }
    }

    let mut guard = SyncGuard {
        vault,
        finished_cleanly: false,
    };
    let _sync_mutex = vault.sync_lock.lock().unwrap();

    loop {
        match sync_once(vault, log) {
            Ok(report) => {
                let mut st = vault.state_lock.lock().unwrap();
                st.last_error.clear();
                if !st.rerun_pending {
                    st.sync_active = false;
                    st.running = false;
                    guard.finished_cleanly = true;
                    return Ok(report);
                }
                st.rerun_pending = false;
            }
            Err(e) => {
                {
                    let mut st = vault.state_lock.lock().unwrap();
                    st.last_error = e.to_string();
                    st.sync_active = false;
                    st.running = false;
                    st.rerun_pending = false;
                }
                *vault.unread.lock().unwrap() = None;
                guard.finished_cleanly = true;
                return Err(e);
            }
        }
    }
}

fn load_unread_book(vault: &Vault, con: &Connection) -> HashMap<String, (u32, f64)> {
    let mut guard = vault.unread.lock().unwrap();
    if let Some(ref map) = *guard {
        return map.clone();
    }
    let mut book = HashMap::new();
    if let Ok(mut stmt) = con.prepare(
        "SELECT 路径 FROM 文档 WHERE 备注 != '' AND 类型 != 'pdf' AND \
         (备注 LIKE '读不了%' OR 备注 LIKE '打不开这份 xlsx%')",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
            for rel in rows.flatten() {
                book.insert(rel, (0u32, 0.0f64));
            }
        }
    }
    *guard = Some(book.clone());
    book
}

fn unread_mark(
    book: &mut HashMap<String, (u32, f64)>,
    rel: &str,
    note: &str,
    now: f64,
    gave_up: bool,
) {
    let is_unread = !note.is_empty() && UNREAD_NOTES.iter().any(|p| note.starts_with(p));
    if !is_unread {
        book.remove(rel);
        return;
    }
    let prev_n = book.get(rel).map(|x| x.0).unwrap_or(0);
    let n = prev_n.saturating_add(1);
    let at = if gave_up {
        f64::INFINITY
    } else if n <= 1 {
        0.0
    } else {
        let shift = (n - 2).min(20);
        now + (UNREAD_FIRST_SECS * (1u64 << shift) as f64).min(UNREAD_MAX_SECS)
    };
    book.insert(rel.to_string(), (n, at));
}

struct ExtractedDoc {
    rel: String,
    kind: &'static str,
    mtime: f64,
    size: u64,
    body: String,
    note: String,
    skeleton: String,
    links: Option<Vec<DocLink>>,
}

fn sync_once(vault: &Vault, log: &mut dyn FnMut(&str)) -> Result<SyncReport, IndexError> {
    let paths = vault.paths();
    if !paths.root.is_dir() {
        let msg = format!("库根现在不在，这一趟跳过：{}", paths.root.display());
        log(&msg);
        return Ok(SyncReport::skipped("库根现在不在，这一趟跳过"));
    }

    let t0 = Instant::now();
    let (cur_opt, sync_fp) = scan_files_and_fp(vault, true);
    let cur = cur_opt.unwrap_or_default();

    let mut con = connect_rw(vault)?;
    let old: HashMap<String, (f64, u64, String)> = {
        let mut stmt = con.prepare("SELECT 路径, mtime, 大小, 类型 FROM 文档")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                (
                    r.get::<_, Option<f64>>(1)?.unwrap_or(0.0),
                    r.get::<_, Option<i64>>(2)?.unwrap_or(0).max(0) as u64,
                    r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                ),
            ))
        })?;
        let mut m = HashMap::new();
        for row in rows.flatten() {
            m.insert(row.0, row.1);
        }
        m
    };

    let first_run = old.is_empty();
    let mut seq: u64 = meta_get(&con, "流水号", "0").parse().unwrap_or(0);
    let now_iso = Local::now().format("%Y-%m-%d %H:%M:%S").to_string();

    let mut added: Vec<String> = Vec::new();
    let mut changed: Vec<String> = Vec::new();
    for (r, cf) in &cur {
        match old.get(r) {
            None => added.push(r.clone()),
            Some((old_mt, old_size, _)) => {
                if (cf.mtime - *old_mt).abs() > 0.005 || cf.size != *old_size {
                    changed.push(r.clone());
                }
            }
        }
    }
    let mut removed: Vec<String> = old
        .keys()
        .filter(|r| !cur.contains_key(*r))
        .cloned()
        .collect();
    added.sort();
    changed.sort();
    removed.sort();

    // 重试上次「读不了」的文件
    let mut book = load_unread_book(vault, &con);
    for r in &removed {
        book.remove(r);
    }
    let t_now = now_unix_secs();
    let moved_set: HashSet<&str> = added
        .iter()
        .chain(changed.iter())
        .map(String::as_str)
        .collect();
    let mut retry: Vec<String> = book
        .iter()
        .filter(|(r, (_, at))| {
            *at <= t_now
                && cur.contains_key(r.as_str())
                && old.contains_key(r.as_str())
                && !moved_set.contains(r.as_str())
        })
        .map(|(r, _)| r.clone())
        .collect();
    retry.sort();

    // 门户 / Agent / 外部 来源判定（每份只认领消费一次）
    let mut src_map: HashMap<String, (&'static str, String)> = HashMap::new();
    for r in added.iter().chain(changed.iter()) {
        let mtime = cur[r].mtime;
        let w = vault.take_portal_write(r, mtime);
        let m = vault.take_portal_move(r);
        let claim = if w.0 { w } else { m };
        src_map.insert(r.clone(), Vault::classify_claim(claim));
    }
    for r in &removed {
        let m = vault.take_portal_move(r);
        src_map.insert(r.clone(), Vault::classify_claim(m));
    }

    let src_of = |rel: &str| -> &'static str {
        src_map
            .get(rel)
            .map(|x| x.0)
            .unwrap_or(SRC_EXTERNAL)
    };
    let agent_of = |rel: &str| -> String {
        src_map
            .get(rel)
            .map(|x| x.1.clone())
            .unwrap_or_default()
    };

    // 外部覆写或删除 md 前，把库内旧原文留档进 `.amnote/backups/`，本趟最多清理一次
    let mut baks: HashMap<String, String> = HashMap::new();
    let mut did_archive = false;
    for r in &changed {
        if cur[r].kind != "md" || src_of(r) != SRC_EXTERNAL {
            continue;
        }
        if let Some(old_text) = query_old_text(&con, r) {
            let bak = archive_text(&paths.real_root, r, &old_text, false);
            if !bak.is_empty() {
                baks.insert(r.clone(), bak);
                did_archive = true;
            }
        }
    }
    for r in &removed {
        if old[r].2 != "md" {
            continue;
        }
        if let Some(old_text) = query_old_text(&con, r) {
            let bak = archive_text(&paths.real_root, r, &old_text, false);
            if !bak.is_empty() {
                baks.insert(r.clone(), bak);
                did_archive = true;
            }
        }
    }
    if did_archive {
        prune_backups(&paths.real_root, true);
    }

    // 判定 2-gram 索引是否需要全量回填（例如老 Python 库首次切换 Rust 同步）
    let bi_needs_rebuild = !first_run && !is_bigram_index_ready(&con);
    let bi_incremental = !bi_needs_rebuild;

    if !retry.is_empty() {
        log(&format!("再抽 {} 份上次读不了的", retry.len()));
    }

    let todo: Vec<String> = added
        .iter()
        .chain(changed.iter())
        .chain(retry.iter())
        .cloned()
        .collect();
    let non_pdf_todo: Vec<String> = todo
        .iter()
        .filter(|r| cur[r.as_str()].kind != "pdf")
        .cloned()
        .collect();
    let pdf_todo: Vec<String> = todo
        .iter()
        .filter(|r| cur[r.as_str()].kind == "pdf")
        .cloned()
        .collect();

    let added_set: HashSet<&str> = added.iter().map(String::as_str).collect();
    let changed_set: HashSet<&str> = changed.iter().map(String::as_str).collect();
    let retry_set: HashSet<&str> = retry.iter().map(String::as_str).collect();

    let mut committed_added: Vec<String> = Vec::new();
    let mut committed_changed: Vec<String> = Vec::new();
    let mut committed_removed: Vec<String> = Vec::new();
    let mut committed_retry: Vec<String> = Vec::new();

    // 1. 非 PDF 文档：在写事务外分批抽取，再开事务按 B-Tree 键序批量提交
    //    首次建库时分小批写入 文档/链接/文档_id 并立即释放正文，同时将 (词, id) 汇总到单一连续大缓冲，
    //    凑齐整批（或结束）后统一排序一次性顺序追加到空 文档_bi B-Tree（零页分裂 + 低 RSS 峰值）。
    let batch_doc_cap = if first_run {
        FIRST_RUN_EXTRACT_BATCH
    } else {
        SYNC_BATCH_SIZE
    };
    let mut first_run_bi: Vec<BiEntry> = if first_run && bi_incremental && !non_pdf_todo.is_empty() {
        let est = non_pdf_todo.len().saturating_mul(550).min(BI_FLUSH_THRESHOLD);
        Vec::with_capacity(est)
    } else {
        Vec::new()
    };
    let mut first_run_scratch: Vec<(char, char)> = Vec::new();

    for batch in non_pdf_todo.chunks(batch_doc_cap) {
        let mut extracted = Vec::with_capacity(batch.len());
        for r in batch {
            let cf = &cur[r];
            let full = vault.full_path(r);
            let (body, note, skeleton, links) = match cf.kind {
                "md" => {
                    let res = extract_md(&full);
                    let sk = skeleton_of(&res.body);
                    let lks = extract_links(r, &res.body);
                    (res.body, res.note.unwrap_or_default(), sk, Some(lks))
                }
                "html" => {
                    let res = extract_html_file(&full);
                    (
                        res.body,
                        res.note.unwrap_or_default(),
                        String::new(),
                        None,
                    )
                }
                "xlsx" | "csv" => {
                    let res = extract_sheet(&full, cf.kind);
                    (
                        res.body,
                        res.note.unwrap_or_default(),
                        String::new(),
                        None,
                    )
                }
                _ => (
                    String::new(),
                    "没有抽取器".to_string(),
                    String::new(),
                    None,
                ),
            };
            extracted.push(ExtractedDoc {
                rel: r.clone(),
                kind: cf.kind,
                mtime: cf.mtime,
                size: cf.size,
                body,
                note,
                skeleton,
                links,
            });
        }

        let commit_res: rusqlite::Result<()> = (|| {
            let tx = con.transaction()?;
            let existing_bodies = if bi_incremental && !first_run {
                let rel_refs: Vec<&str> = extracted
                    .iter()
                    .filter(|d| !added_set.contains(d.rel.as_str()))
                    .map(|d| d.rel.as_str())
                    .collect();
                fetch_existing_bodies(&tx, &rel_refs)?
            } else {
                HashMap::new()
            };

            {
                let mut ins = tx.prepare_cached(
                    "INSERT OR REPLACE INTO 文档(路径,类型,mtime,大小,正文,原文,备注,骨架) \
                     VALUES(?1,?2,?3,?4,?5,NULL,?6,?7)",
                )?;
                let mut del_links = tx.prepare_cached("DELETE FROM 链接 WHERE 源=?1")?;
                let mut ins_link = tx.prepare_cached(
                    "INSERT INTO 链接(源,类型,目标,文本) VALUES(?1,?2,?3,?4)",
                )?;
                let mut ins_id = tx.prepare_cached("INSERT INTO 文档_id(路径) VALUES(?1)")?;

                for doc in &extracted {
                    ins.execute(params![
                        doc.rel,
                        doc.kind,
                        doc.mtime,
                        doc.size as i64,
                        doc.body,
                        doc.note,
                        doc.skeleton,
                    ])?;
                    if let Some(ref lks) = doc.links {
                        if !first_run {
                            del_links.execute([doc.rel.as_str()])?;
                        }
                        for lk in lks {
                            ins_link.execute(params![
                                doc.rel,
                                lk.kind,
                                lk.target,
                                lk.text,
                            ])?;
                        }
                    }
                    if first_run && bi_incremental {
                        ins_id.execute([doc.rel.as_str()])?;
                        let raw_id = tx.last_insert_rowid();
                        match u32::try_from(raw_id) {
                            Ok(doc_id) => {
                                collect_doc_bigrams_into(
                                    &doc.rel,
                                    &doc.body,
                                    doc_id,
                                    &mut first_run_scratch,
                                    &mut first_run_bi,
                                );
                            }
                            Err(_) => {
                                fallback_insert_doc_bigrams_i64(&tx, &doc.rel, &doc.body, raw_id)?;
                            }
                        }
                    }
                }
            }
            if !first_run && bi_incremental {
                let bi_items: Vec<(&str, Option<&str>, &str)> = extracted
                    .iter()
                    .map(|doc| {
                        let old_b = existing_bodies.get(&doc.rel).map(String::as_str);
                        (doc.rel.as_str(), old_b, doc.body.as_str())
                    })
                    .collect();
                batch_upsert_doc_bigrams(&tx, &bi_items)?;
            }
            tx.commit()?;
            Ok(())
        })();

        if let Err(e) = commit_res {
            flush_partial_on_error(
                vault,
                &mut con,
                first_run,
                &mut seq,
                &now_iso,
                &cur,
                &old,
                &baks,
                &src_of,
                &agent_of,
                &committed_added,
                &committed_changed,
                &committed_removed,
                &committed_retry,
            );
            return Err(IndexError::from(e));
        }

        for doc in &extracted {
            unread_mark(&mut book, &doc.rel, &doc.note, t_now, false);
            if added_set.contains(doc.rel.as_str()) {
                committed_added.push(doc.rel.clone());
            } else if changed_set.contains(doc.rel.as_str()) {
                committed_changed.push(doc.rel.clone());
            } else if retry_set.contains(doc.rel.as_str()) {
                committed_retry.push(doc.rel.clone());
            }
        }
        drop(extracted);

        // 达到阈值则立即按主键序落盘并清空缓冲，限制大库峰值内存
        if first_run && bi_incremental && first_run_bi.len() >= BI_FLUSH_THRESHOLD {
            let flush_res: rusqlite::Result<()> = (|| {
                let tx = con.transaction()?;
                flush_sorted_bi_inserts(&tx, &mut first_run_bi)?;
                tx.commit()?;
                Ok(())
            })();
            if let Err(e) = flush_res {
                return Err(IndexError::from(e));
            }
            first_run_bi.clear();
        }
    }

    if first_run && bi_incremental && !first_run_bi.is_empty() {
        let tx = con.transaction()?;
        flush_sorted_bi_inserts(&tx, &mut first_run_bi)?;
        tx.commit()?;
    }
    drop(first_run_bi);
    drop(first_run_scratch);

    // 2. 删除已消失的文档（每批 200 份短事务）
    for rbatch in removed.chunks(200) {
        let commit_res: rusqlite::Result<()> = (|| {
            let tx = con.transaction()?;
            let existing_bodies = if bi_incremental {
                let rel_refs: Vec<&str> = rbatch.iter().map(String::as_str).collect();
                fetch_existing_bodies(&tx, &rel_refs)?
            } else {
                HashMap::new()
            };
            if bi_incremental {
                let del_items: Vec<(&str, &str)> = rbatch
                    .iter()
                    .map(|r| {
                        let old_b = existing_bodies.get(r).map(String::as_str).unwrap_or("");
                        (r.as_str(), old_b)
                    })
                    .collect();
                batch_delete_doc_bigrams(&tx, &del_items)?;
            }
            {
                let mut del_doc = tx.prepare_cached("DELETE FROM 文档 WHERE 路径=?1")?;
                let mut del_lnk = tx.prepare_cached("DELETE FROM 链接 WHERE 源=?1")?;
                for r in rbatch {
                    del_doc.execute([r.as_str()])?;
                    del_lnk.execute([r.as_str()])?;
                }
            }
            tx.commit()?;
            Ok(())
        })();

        if let Err(e) = commit_res {
            flush_partial_on_error(
                vault,
                &mut con,
                first_run,
                &mut seq,
                &now_iso,
                &cur,
                &old,
                &baks,
                &src_of,
                &agent_of,
                &committed_added,
                &committed_changed,
                &committed_removed,
                &committed_retry,
            );
            return Err(IndexError::from(e));
        }
        committed_removed.extend(rbatch.iter().cloned());
    }

    // 3. PDF 文档：按 PDF_BATCH 分批调用 macOS PDFKit 抽取文本层
    if !pdf_todo.is_empty() {
        log(&format!("抽 {} 份 pdf 的文本层", pdf_todo.len()));
        for pbatch in pdf_todo.chunks(PDF_BATCH) {
            let full_paths: Vec<PathBuf> = pbatch.iter().map(|r| vault.full_path(r)).collect();
            let (got, slow) = pdf_texts(&full_paths, PDF_BATCH, PDF_TIMEOUT);

            let mut pdf_rows: Vec<(String, f64, u64, String, String, bool)> =
                Vec::with_capacity(pbatch.len());
            for (r, full) in pbatch.iter().zip(full_paths.iter()) {
                let cf = &cur[r];
                let text_opt = got.get(full).and_then(|o| o.as_ref());
                let (body, note) = match text_opt {
                    None => (String::new(), "读不了".to_string()),
                    Some(t) if t.trim().is_empty() => (t.clone(), "无文本层".to_string()),
                    Some(t) => (t.clone(), String::new()),
                };
                pdf_rows.push((
                    r.clone(),
                    cf.mtime,
                    cf.size,
                    body,
                    note,
                    slow.contains(full),
                ));
            }

            let commit_res: rusqlite::Result<()> = (|| {
                let tx = con.transaction()?;
                let existing_bodies = if bi_incremental {
                    let rel_refs: Vec<&str> = pdf_rows
                        .iter()
                        .filter(|d| !added_set.contains(d.0.as_str()))
                        .map(|d| d.0.as_str())
                        .collect();
                    fetch_existing_bodies(&tx, &rel_refs)?
                } else {
                    HashMap::new()
                };
                {
                    let mut ins = tx.prepare_cached(
                        "INSERT OR REPLACE INTO 文档(路径,类型,mtime,大小,正文,原文,备注,骨架) \
                         VALUES(?1,'pdf',?2,?3,?4,NULL,?5,'')",
                    )?;
                    for (r, mt, size, body, note, _) in &pdf_rows {
                        ins.execute(params![r, mt, *size as i64, body, note])?;
                    }
                }
                if bi_incremental {
                    let bi_items: Vec<(&str, Option<&str>, &str)> = pdf_rows
                        .iter()
                        .map(|(r, _, _, body, _, _)| {
                            let old_b = existing_bodies.get(r).map(String::as_str);
                            (r.as_str(), old_b, body.as_str())
                        })
                        .collect();
                    batch_upsert_doc_bigrams(&tx, &bi_items)?;
                }
                tx.commit()?;
                Ok(())
            })();

            if let Err(e) = commit_res {
                flush_partial_on_error(
                    vault,
                    &mut con,
                    first_run,
                    &mut seq,
                    &now_iso,
                    &cur,
                    &old,
                    &baks,
                    &src_of,
                    &agent_of,
                    &committed_added,
                    &committed_changed,
                    &committed_removed,
                    &committed_retry,
                );
                return Err(IndexError::from(e));
            }

            for (r, _, _, _, note, gave_up) in &pdf_rows {
                unread_mark(&mut book, r, note, t_now, *gave_up);
                if added_set.contains(r.as_str()) {
                    committed_added.push(r.clone());
                } else if changed_set.contains(r.as_str()) {
                    committed_changed.push(r.clone());
                }
            }
        }
    }

    // 写回内存中的 unread 重试账
    *vault.unread.lock().unwrap() = Some(book);

    // 4. 老库首次写同步：全量回填 2-gram 倒排表
    if bi_needs_rebuild {
        rebuild_all_bigrams(&mut con)?;
    }

    // 5. 更新元数据（树版本、基线时间、上次同步、2-gram 就绪戳）
    let tree_dirty = first_run
        || added.iter().any(|r| is_tree_kind(cur[r].kind))
        || changed.iter().any(|r| is_tree_kind(cur[r].kind))
        || removed.iter().any(|r| is_tree_kind(old[r].2.as_str()))
        || retry.iter().any(|r| is_tree_kind(cur[r].kind));

    {
        let tx = con.transaction()?;
        let cur_tv_str = meta_get(&tx, "树版本", "");
        let mut tv: u64 = cur_tv_str.parse().unwrap_or(0);
        if tree_dirty || cur_tv_str.is_empty() {
            tv = tv.saturating_add(1);
            meta_set(&tx, "树版本", &tv.to_string())?;
        }
        vault.set_tree_version(tv);
        if first_run {
            meta_set(&tx, "基线时间", &now_iso)?;
            meta_set(&tx, "流水号", &seq.to_string())?;
        }
        meta_set(&tx, "上次同步", &now_iso)?;
        meta_set(&tx, "bi_ready", "1")?;
        meta_set(&tx, "bi_version", BI_SCHEMA_VERSION)?;
        meta_set(&tx, "bi_sync_ts", &now_iso)?;
        tx.commit()?;
    }

    vault.bump_sync_gen();

    // 6. DB 提交成功后再写 changes.jsonl，消除 DB 回滚而流水已写的撕裂
    let n_rows = flush_journal_events(
        vault,
        &con,
        first_run,
        &mut seq,
        &now_iso,
        &cur,
        &old,
        &baks,
        &src_of,
        &agent_of,
        &committed_added,
        &committed_changed,
        &committed_removed,
    );

    // 7. 轻量增量回收与被动 WAL checkpoint
    if removed.len() >= 50 {
        let _ = con.execute_batch("PRAGMA incremental_vacuum(200);");
    }
    if first_run || (added.len() + changed.len() + removed.len() + retry.len()) >= 20 {
        let _ = con.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
    }
    let n_docs: usize = con
        .query_row("SELECT COUNT(*) FROM 文档", [], |r| r.get::<_, i64>(0))
        .unwrap_or(0)
        .max(0) as usize;
    let _ = con.execute_batch("PRAGMA shrink_memory;");
    drop(con);

    if first_run || (added.len() + changed.len() + removed.len()) >= 50 {
        crate::db::release_freed_heap_to_os();
    }

    vault.set_last_synced_fp(Some(sync_fp));
    vault.invalidate_fp_cache();

    let report = SyncReport {
        ok: true,
        message: None,
        indexed: n_docs,
        added: added.len(),
        changed: changed.len(),
        removed: removed.len(),
        journal_written: n_rows,
        elapsed_secs: round2(t0.elapsed().as_secs_f64()),
        first_run,
    };
    log(&format!("全文同步：{report:?}"));
    Ok(report)
}

#[allow(clippy::too_many_arguments)]
fn flush_partial_on_error(
    vault: &Vault,
    con: &mut Connection,
    first_run: bool,
    seq: &mut u64,
    now_iso: &str,
    cur: &HashMap<String, ScannedFile>,
    old: &HashMap<String, (f64, u64, String)>,
    baks: &HashMap<String, String>,
    src_of: &dyn Fn(&str) -> &'static str,
    agent_of: &dyn Fn(&str) -> String,
    committed_added: &[String],
    committed_changed: &[String],
    committed_removed: &[String],
    committed_retry: &[String],
) {
    let partial_tree_dirty = committed_added.iter().any(|r| is_tree_kind(cur[r].kind))
        || committed_changed.iter().any(|r| is_tree_kind(cur[r].kind))
        || committed_removed
            .iter()
            .any(|r| is_tree_kind(old[r].2.as_str()))
        || committed_retry.iter().any(|r| is_tree_kind(cur[r].kind));
    if partial_tree_dirty {
        let cur_tv: u64 = meta_get(con, "树版本", "").parse().unwrap_or(0);
        let next_tv = cur_tv.saturating_add(1);
        let _ = meta_set(con, "树版本", &next_tv.to_string());
        vault.set_tree_version(next_tv);
    }
    if !committed_added.is_empty()
        || !committed_changed.is_empty()
        || !committed_removed.is_empty()
        || !committed_retry.is_empty()
    {
        vault.bump_sync_gen();
    }
    let _ = flush_journal_events(
        vault,
        con,
        first_run,
        seq,
        now_iso,
        cur,
        old,
        baks,
        src_of,
        agent_of,
        committed_added,
        committed_changed,
        committed_removed,
    );
}

#[allow(clippy::too_many_arguments)]
fn flush_journal_events(
    vault: &Vault,
    con: &Connection,
    first_run: bool,
    seq: &mut u64,
    now_iso: &str,
    cur: &HashMap<String, ScannedFile>,
    old: &HashMap<String, (f64, u64, String)>,
    baks: &HashMap<String, String>,
    src_of: &dyn Fn(&str) -> &'static str,
    agent_of: &dyn Fn(&str) -> String,
    committed_added: &[String],
    committed_changed: &[String],
    committed_removed: &[String],
) -> usize {
    if first_run {
        return 0;
    }
    let mut evs: Vec<JournalEntry> = Vec::new();

    let mut sa: Vec<&String> = committed_added.iter().collect();
    sa.sort();
    for r in sa {
        let mut e = JournalEntry::new(now_iso, EVENT_ADD, r.as_str(), src_of(r));
        e.kind = Some(cur[r].kind.to_string());
        e.size_kb = Some(size_to_kb(cur[r].size));
        let ag = agent_of(r);
        if !ag.is_empty() {
            e.agent = Some(ag);
        }
        evs.push(e);
    }

    let mut sc: Vec<&String> = committed_changed.iter().collect();
    sc.sort();
    for r in sc {
        let mut e = JournalEntry::new(now_iso, EVENT_MODIFY, r.as_str(), src_of(r));
        e.kind = Some(cur[r].kind.to_string());
        e.size_kb = Some(size_to_kb(cur[r].size));
        e.archive = Some(baks.get(r).cloned().unwrap_or_default());
        let ag = agent_of(r);
        if !ag.is_empty() {
            e.agent = Some(ag);
        }
        evs.push(e);
    }

    let mut sr: Vec<&String> = committed_removed.iter().collect();
    sr.sort();
    for r in sr {
        let mut e = JournalEntry::new(now_iso, EVENT_DELETE, r.as_str(), src_of(r));
        e.kind = Some(old[r].2.clone());
        e.archive = Some(baks.get(r).cloned().unwrap_or_default());
        let ag = agent_of(r);
        if !ag.is_empty() {
            e.agent = Some(ag);
        }
        evs.push(e);
    }

    if evs.is_empty() {
        return 0;
    }
    match journal_add(&vault.journal_path(), &evs, *seq) {
        Ok((new_seq, n_written)) => {
            *seq = new_seq;
            let _ = meta_set(con, "流水号", &new_seq.to_string());
            n_written
        }
        Err(_) => 0,
    }
}

/// 索引瘦身：按当前截断口径重抽表格正文、清理重复 `原文` 副本、执行 `VACUUM` 回收磁盘空间。
/// 不改动 `mtime` / `大小`，绝不污染 `changes.jsonl`。
pub fn compact_vault(vault: &Vault) -> Result<CompactReport, IndexError> {
    compact_vault_with_log(vault, &mut |_| {})
}

pub fn compact_vault_with_log(
    vault: &Vault,
    log: &mut dyn FnMut(&str),
) -> Result<CompactReport, IndexError> {
    let _sync_guard = vault.sync_lock.lock().unwrap();
    let t0 = Instant::now();
    let mut con = connect_rw(vault)?;
    let bi_ready = is_bigram_index_ready(&con);

    let rows: Vec<(String, String, String)> = {
        let mut stmt = con.prepare(
            "SELECT 路径, 类型, 正文 FROM 文档 WHERE 类型 IN ('xlsx','csv','xls')",
        )?;
        let out = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                ))
            })?
            .filter_map(Result::ok)
            .collect();
        out
    };

    let total_rows = rows.len();
    let mut n_ok = 0usize;
    let mut n_bad = 0usize;

    for (batch_idx, chunk) in rows.chunks(200).enumerate() {
        let mut updates: Vec<(String, String, String, String)> = Vec::new();
        for (rel, kind, old_body) in chunk {
            let full = vault.full_path(rel);
            if !full.is_file() {
                continue;
            }
            let (body, note) = if kind == "xls" {
                (String::new(), "没有抽取器".to_string())
            } else {
                let res = extract_sheet(&full, kind);
                (res.body, res.note.unwrap_or_default())
            };
            if body.is_empty() {
                n_bad += 1;
            } else {
                n_ok += 1;
            }
            updates.push((rel.clone(), old_body.clone(), body, note));
        }

        let tx = con.transaction()?;
        {
            let mut upd = tx.prepare_cached("UPDATE 文档 SET 正文=?1, 备注=?2 WHERE 路径=?3")?;
            for (rel, _, body, note) in &updates {
                upd.execute(params![body, note, rel])?;
            }
        }
        if bi_ready {
            let bi_items: Vec<(&str, Option<&str>, &str)> = updates
                .iter()
                .map(|(rel, old_body, body, _)| {
                    (rel.as_str(), Some(old_body.as_str()), body.as_str())
                })
                .collect();
            batch_upsert_doc_bigrams(&tx, &bi_items)?;
        }
        tx.commit()?;

        let done = ((batch_idx + 1) * 200).min(total_rows);
        if done < total_rows {
            log(&format!("  重抽 {done}/{total_rows}"));
        }
    }

    let dup = con.execute(
        "UPDATE 文档 SET 原文 = NULL WHERE 原文 IS NOT NULL AND 原文 = 正文",
        [],
    )?;

    let db_path = vault.db_path();
    let before = fs::metadata(&db_path).map(|m| m.len()).unwrap_or(0);
    con.execute_batch("VACUUM;")?;
    let after = fs::metadata(&db_path).map(|m| m.len()).unwrap_or(0);

    let report = CompactReport {
        ok: true,
        reextracted: total_rows,
        with_body: n_ok,
        empty: n_bad,
        deduped_raw: dup,
        db_mb: CompactDbMb {
            before: round1(before as f64 / 1_048_576.0),
            after: round1(after as f64 / 1_048_576.0),
        },
        elapsed_secs: round1(t0.elapsed().as_secs_f64()),
    };
    log(&format!("索引瘦身：{report:?}"));
    Ok(report)
}

fn query_old_text(con: &Connection, rel: &str) -> Option<String> {
    con.query_row(
        "SELECT coalesce(原文, 正文) FROM 文档 WHERE 路径=?1",
        [rel],
        |r| r.get::<_, Option<String>>(0),
    )
    .ok()
    .flatten()
    .filter(|s| !s.is_empty())
}

fn is_tree_kind(kind: &str) -> bool {
    matches!(kind, "md" | "html")
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

/// 便捷工具：测试或调用方判断某路径是否需要重扫（与 `portal_server.rescan` 判定一致）。
pub fn vault_needs_rescan(vault: &Vault) -> bool {
    let cur_fp = vault_fingerprint(vault, true);
    let last_fp = vault.last_synced_fp();
    let now = now_unix_secs();
    let has_retry = vault
        .unread
        .lock()
        .unwrap()
        .as_ref()
        .is_some_and(|m| m.values().any(|(_, at)| *at <= now));
    let db_fid = crate::db::db_file_id(&vault.db_path());
    let has_err = !vault.sync_state().last_error.is_empty();
    let schema_ok = db_fid.is_some() && *vault.schema_ready.lock().unwrap() == db_fid;
    last_fp.map_or(true, |l| !l.same_as(&cur_fp))
        || has_retry
        || db_fid.is_none()
        || has_err
        || !schema_ok
}

/// 供 `sync_vault` 失败后重试使用的退避间隔表（秒）。
pub const SYNC_RETRY_WAITS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(3),
    Duration::from_secs(10),
];
