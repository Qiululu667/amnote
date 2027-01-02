//! SQLite 100% 兼容数据层 + 增量 2-gram 中文倒排加速表。
//!
//! 严格守住原有 3 张表（`文档` / `链接` / `元`）及 5 条索引不变，并附加只由可写连接维护的
//! `文档_id` + `文档_bi`（`WITHOUT ROWID`）2-gram 加速表。只读连接严格遵守不写一字节、
//! 库不存在立即报 `NotFound`、老库缺少 2-gram 表时无缝回落 `LIKE`。

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use core_extract::markdown::{skeleton_of, SK_SCAN};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, Transaction};

use crate::vault::{DbFileId, Vault};

/// 读写连接温和 mmap（64 MB）。
pub const DB_MMAP_RW: i64 = 67_108_864;

/// 读写连接页缓存大小（-2048 = 2 MB：按主键序顺序写入 `文档_bi` 仅活跃少量 B-Tree 叶子页，
/// 2 MB 即可满速落盘且避免 macOS malloc 小页缓存常驻拉高 RSS）。
pub const DB_CACHE_SIZE_RW_KIB: i64 = -2_048;

/// 只读连接温和 mmap（32 MB）。
pub const DB_MMAP_RO: i64 = 33_554_432;

/// SQLite 忙等超时（毫秒）。
pub const DB_BUSY_TIMEOUT_MS: u64 = 5_000;

/// WAL 初始化锁重试预算（秒）。
pub const WAL_RETRY_BUDGET_SECS: f64 = 30.0;

/// 单份文档进入 `文档_bi` 的去重 2-gram 上限；超过上限时写入 `""` 溢出哨兵确保 2 字以上绝不漏检。
pub const MAX_BIGRAMS_PER_DOC: usize = 50_000;

/// 2-gram 索引结构版本号（存入 `元['bi_version']`）。
pub const BI_SCHEMA_VERSION: &str = "1";

/// 原始 3 张表 + 5 条索引（与 `fulltext.py` 逐字一致）。
pub const CORE_SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS 文档(
  路径 TEXT PRIMARY KEY, 类型 TEXT, mtime REAL, 大小 INTEGER,
  正文 TEXT DEFAULT '', 原文 TEXT, 备注 TEXT DEFAULT '',
  骨架 TEXT DEFAULT '');
CREATE TABLE IF NOT EXISTS 链接(
  源 TEXT, 类型 TEXT, 目标 TEXT, 文本 TEXT);
CREATE INDEX IF NOT EXISTS 链接_目标 ON 链接(目标);
CREATE INDEX IF NOT EXISTS 链接_源 ON 链接(源);
CREATE INDEX IF NOT EXISTS 文档_类型_mtime ON 文档(类型, mtime DESC);
CREATE INDEX IF NOT EXISTS 文档_mtime ON 文档(mtime DESC);
CREATE INDEX IF NOT EXISTS 文档_备注 ON 文档(备注) WHERE 备注 != '';
CREATE TABLE IF NOT EXISTS 元(键 TEXT PRIMARY KEY, 值 TEXT);
";

/// 2-gram 中文倒排加速表（仅可写连接创建）。
pub const BIGRAM_SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS 文档_id(
  id INTEGER PRIMARY KEY,
  路径 TEXT UNIQUE NOT NULL
);
CREATE TABLE IF NOT EXISTS 文档_bi(
  词 TEXT NOT NULL,
  id INTEGER NOT NULL,
  PRIMARY KEY(词, id)
) WITHOUT ROWID;
";

/// 索引数据库错误类型。
#[derive(Debug)]
pub enum DbError {
    /// 只读模式下数据库文件不存在（绝不私自建 0 篇空库）。
    NotFound(PathBuf),
    /// 只读笔记本尝试以可写方式打开。
    ReadOnly,
    /// SQLite 错误（含 `-journal` 守卫拦截）。
    Sqlite(rusqlite::Error),
    /// I/O 错误。
    Io(std::io::Error),
}

impl fmt::Display for DbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DbError::NotFound(p) => write!(f, "fulltext.db not found: {}", p.display()),
            DbError::ReadOnly => write!(f, "vault is configured read-only"),
            DbError::Sqlite(e) => write!(f, "{e}"),
            DbError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for DbError {}

impl From<rusqlite::Error> for DbError {
    fn from(e: rusqlite::Error) -> Self {
        DbError::Sqlite(e)
    }
}

impl From<std::io::Error> for DbError {
    fn from(e: std::io::Error) -> Self {
        DbError::Io(e)
    }
}

/// 获取数据库物理文件标识 `(db_path, st_dev, st_ino)`；不存在或非普通文件时返回 `None`。
pub fn db_file_id(db_path: &Path) -> Option<DbFileId> {
    let meta = fs::symlink_metadata(db_path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    Some(DbFileId {
        path: db_path.to_path_buf(),
        dev: meta.dev(),
        ino: meta.ino(),
    })
}

fn cantopen_err(msg: &str) -> DbError {
    DbError::Sqlite(rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CANTOPEN),
        Some(msg.to_string()),
    ))
}

/// 开库前统一检查 `db_path` 本身及伴随文件（`-journal` / `-wal` / `-shm`）：
/// - `db_path` 本身若存在且非普通文件（FIFO / 符号链接 / 目录 / 套接字 / 设备），
///   无论读写一律立即返回 `SQLITE_CANTOPEN`，绝不传给 SQLite；
/// - 伴随文件 `-journal` / `-wal` / `-shm` 若存在且非普通文件：
///   只读模式不删任何文件直接返回 `SQLITE_CANTOPEN`；
///   可写模式对非目录残余项安全移除后放行（目录或移除失败则直接拒绝）。
pub fn guard_db_journal(db_path: &Path, writable: bool) -> Result<(), DbError> {
    match fs::symlink_metadata(db_path) {
        Ok(meta) => {
            if !meta.file_type().is_file() {
                return Err(cantopen_err(
                    "unable to open database file: not a regular file",
                ));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(DbError::Io(e)),
    }

    for suffix in ["-journal", "-wal", "-shm"] {
        let mut side_os = db_path.as_os_str().to_os_string();
        side_os.push(suffix);
        let side = PathBuf::from(side_os);
        let meta = match fs::symlink_metadata(&side) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(DbError::Io(e)),
        };
        if meta.file_type().is_file() {
            continue;
        }
        if writable && !meta.file_type().is_dir() {
            match fs::remove_file(&side) {
                Ok(()) => continue,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => {
                    return Err(cantopen_err(
                        "unable to open database file: invalid sidecar",
                    ));
                }
            }
        } else {
            return Err(cantopen_err("unable to open database file"));
        }
    }
    Ok(())
}

fn percent_encode_uri_path(path: &Path) -> String {
    let mut out = String::new();
    for &b in path.as_os_str().as_bytes() {
        let keep = b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~');
        if keep {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// 纯只读打开索引库（`SQLITE_OPEN_READ_ONLY` + `PRAGMA query_only=1`）。
///
/// - 若 `fulltext.db` 不存在，立即返回 `Err(DbError::NotFound)`，绝不建空库；
/// - 若 WAL 干净退出缺少 `-shm` 导致 `mode=ro` 首句报错，自动回退 `immutable=1`；
/// - 绝不往库目录写入任何字节。
pub fn connect_ro(vault: &Vault) -> Result<Connection, DbError> {
    let db_path = vault.db_path();
    connect_ro_path(&db_path)
}

/// 直接按路径纯只读打开 SQLite 库（方便离线查询与测试）。
pub fn connect_ro_path(db_path: &Path) -> Result<Connection, DbError> {
    match fs::symlink_metadata(db_path) {
        Ok(meta) => {
            if !meta.file_type().is_file() {
                return Err(cantopen_err(
                    "unable to open database file: not a regular file",
                ));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(DbError::NotFound(db_path.to_path_buf()));
        }
        Err(e) => return Err(DbError::Io(e)),
    }
    guard_db_journal(db_path, false)?;

    let ro_flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let first_attempt = Connection::open_with_flags(db_path, ro_flags).and_then(|con| {
        con.busy_timeout(Duration::from_millis(DB_BUSY_TIMEOUT_MS))?;
        con.execute_batch("PRAGMA query_only=1;")?;
        con.query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get::<_, i64>(0))?;
        let _ = con.execute_batch(&format!("PRAGMA mmap_size={DB_MMAP_RO};"));
        Ok(con)
    });

    match first_attempt {
        Ok(con) => Ok(con),
        Err(_) => {
            let uri = format!(
                "file:{}?mode=ro&immutable=1",
                percent_encode_uri_path(db_path)
            );
            let uri_flags = OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_NO_MUTEX;
            let con = Connection::open_with_flags(&uri, uri_flags)?;
            con.busy_timeout(Duration::from_millis(DB_BUSY_TIMEOUT_MS))?;
            con.execute_batch("PRAGMA query_only=1;")?;
            con.query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get::<_, i64>(0))?;
            let _ = con.execute_batch(&format!("PRAGMA mmap_size={DB_MMAP_RO};"));
            Ok(con)
        }
    }
}

/// 可写打开索引库：防非普通 `-journal`、新库设 `auto_vacuum=INCREMENTAL`、开启 WAL（含锁重试）、
/// `busy_timeout=5000`、初始化核心 3 表 + 5 索引 + `文档_id`/`文档_bi`、并自动迁移老库 `骨架` 列。
pub fn connect_rw(vault: &Vault) -> Result<Connection, DbError> {
    if vault.readonly {
        return Err(DbError::ReadOnly);
    }
    vault.ensure_dirs()?;
    let db_path = vault.db_path();
    guard_db_journal(&db_path, true)?;

    // 快速路径：本进程已完成 DDL 且文件 inode 未变
    if let Some(fid) = db_file_id(&db_path) {
        let ready = vault.schema_ready.lock().unwrap().as_ref() == Some(&fid);
        if ready {
            guard_db_journal(&db_path, true)?;
            return open_rw_fast(&db_path);
        }
    }

    let _schema_guard = vault.schema_lock.lock().unwrap();
    if let Some(fid) = db_file_id(&db_path) {
        let ready = vault.schema_ready.lock().unwrap().as_ref() == Some(&fid);
        if ready {
            guard_db_journal(&db_path, true)?;
            return open_rw_fast(&db_path);
        }
    }

    guard_db_journal(&db_path, true)?;
    let is_new = db_file_id(&db_path).is_none();

    let rw_flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_CREATE
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let con = Connection::open_with_flags(&db_path, rw_flags)?;
    con.busy_timeout(Duration::from_millis(DB_BUSY_TIMEOUT_MS))?;

    if is_new {
        con.execute_batch("PRAGMA auto_vacuum = INCREMENTAL;")?;
    }
    wal_on(&con, Duration::from_secs_f64(WAL_RETRY_BUDGET_SECS))?;
    con.execute_batch("PRAGMA synchronous = NORMAL;")?;
    let _ = con.execute_batch(&format!(
        "PRAGMA cache_size = {DB_CACHE_SIZE_RW_KIB}; PRAGMA temp_store = MEMORY;"
    ));
    con.execute_batch(CORE_SCHEMA_SQL)?;
    con.execute_batch(BIGRAM_SCHEMA_SQL)?;
    add_skeleton_col(&con)?;
    let _ = con.execute_batch(&format!("PRAGMA mmap_size = {DB_MMAP_RW};"));

    *vault.schema_ready.lock().unwrap() = db_file_id(&db_path);
    Ok(con)
}

fn open_rw_fast(db_path: &Path) -> Result<Connection, DbError> {
    let rw_flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_CREATE
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let con = Connection::open_with_flags(db_path, rw_flags)?;
    con.busy_timeout(Duration::from_millis(DB_BUSY_TIMEOUT_MS))?;
    con.execute_batch("PRAGMA synchronous = NORMAL;")?;
    let _ = con.execute_batch(&format!(
        "PRAGMA cache_size = {DB_CACHE_SIZE_RW_KIB}; PRAGMA temp_store = MEMORY; PRAGMA mmap_size = {DB_MMAP_RW};"
    ));
    Ok(con)
}

/// `PRAGMA journal_mode=WAL` 带指数退避重试（新库首次切 WAL 撞锁不走 `busy_timeout`）。
fn wal_on(con: &Connection, budget: Duration) -> rusqlite::Result<()> {
    let deadline = Instant::now() + budget;
    let mut pause = Duration::from_millis(5);
    loop {
        match con.query_row("PRAGMA journal_mode=WAL", [], |r| r.get::<_, String>(0)) {
            Ok(_) => return Ok(()),
            Err(e) => {
                let msg = e.to_string().to_ascii_lowercase();
                if !msg.contains("locked") || Instant::now() + pause > deadline {
                    return Err(e);
                }
                thread::sleep(pause);
                pause = (pause * 2).min(Duration::from_millis(200));
            }
        }
    }
}

/// 老库补 `骨架` 列并分批回填（仅可写连接调用，不动 `mtime`/`大小`）。
fn add_skeleton_col(con: &Connection) -> rusqlite::Result<()> {
    let cols = doc_table_columns(con)?;
    if cols.is_empty() || cols.contains("骨架") {
        return Ok(());
    }
    if let Err(e) = con.execute("ALTER TABLE 文档 ADD COLUMN 骨架 TEXT DEFAULT ''", []) {
        if e.to_string().to_ascii_lowercase().contains("duplicate column") {
            return Ok(());
        }
        return Err(e);
    }

    let mut stmt = con.prepare("SELECT 路径 FROM 文档 WHERE 类型='md'")?;
    let rels: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .filter_map(Result::ok)
        .collect();
    drop(stmt);

    for chunk in rels.chunks(200) {
        let placeholders = vec!["?"; chunk.len()].join(",");
        let sql = format!(
            "SELECT 路径, substr(正文, 1, {SK_SCAN}) FROM 文档 WHERE 路径 IN ({placeholders})"
        );
        let mut q = con.prepare(&sql)?;
        let rows: Vec<(String, String)> = q
            .query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                ))
            })?
            .filter_map(Result::ok)
            .collect();
        drop(q);

        let tx = con.unchecked_transaction()?;
        {
            let mut upd = tx.prepare_cached("UPDATE 文档 SET 骨架=?1 WHERE 路径=?2")?;
            for (rel, head) in rows {
                let sk = skeleton_of(&head);
                upd.execute(params![sk, rel])?;
            }
        }
        tx.commit()?;
    }
    Ok(())
}

/// 读取 `文档` 表的全部列名。
pub fn doc_table_columns(con: &Connection) -> rusqlite::Result<HashSet<String>> {
    let mut stmt = con.prepare("PRAGMA table_info(文档)")?;
    let cols = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .filter_map(Result::ok)
        .collect();
    Ok(cols)
}

/// 读 `元` 表键值，不存在返回 `default`。
pub fn meta_get(con: &Connection, key: &str, default: &str) -> String {
    con.query_row("SELECT 值 FROM 元 WHERE 键=?1", [key], |r| {
        r.get::<_, Option<String>>(0)
    })
    .optional()
    .ok()
    .flatten()
    .flatten()
    .unwrap_or_else(|| default.to_string())
}

/// 写 `元` 表键值。
pub fn meta_set(con: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    con.execute(
        "INSERT OR REPLACE INTO 元(键, 值) VALUES(?1, ?2)",
        params![key, value],
    )?;
    Ok(())
}

// ── 2-gram 中文倒排索引维护与查询支撑 ─────────────────────────────

/// 确定性提取一份文档（`path` + `body`）的去重 Unicode 2-gram 集合（ASCII 小写归一化，跳过空白）。
///
/// 返回 `(bigrams, overflowed)`：
/// - 始终先扫描 `path` 再扫描 `body`，保证文件名 2-gram 永不丢失；
/// - 若去重数量超过 `MAX_BIGRAMS_PER_DOC`，停止继续收集并置 `overflowed = true`，
///   写入 `""` 溢出哨兵，从而在查询时 100% 杜绝漏检。
pub fn extract_bigrams(path: &str, body: &str) -> (HashSet<(char, char)>, bool) {
    let mut set: HashSet<(char, char)> = HashSet::new();
    let mut overflowed = false;

    for text in [path, body] {
        let mut prev: Option<char> = None;
        for raw_ch in text.chars() {
            if raw_ch.is_whitespace() {
                prev = None;
                continue;
            }
            let ch = raw_ch.to_ascii_lowercase();
            if let Some(p) = prev {
                let pair = (p, ch);
                if !set.contains(&pair) {
                    if set.len() >= MAX_BIGRAMS_PER_DOC {
                        overflowed = true;
                        return (set, overflowed);
                    }
                    set.insert(pair);
                }
            }
            prev = Some(ch);
        }
    }
    (set, overflowed)
}

/// 2-gram 批量条目：`None` 代表溢出哨兵 `""`，`Some((c1, c2))` 代表 ASCII 小写规整后的 2-gram。
///
/// 因 UTF-8 保序且无前缀歧义，`Option<(char, char)>` 的字典序与 SQLite `TEXT`（`BINARY`）
/// 字节序严格一致；使用 `u32` 文档序号使单条目紧凑到 12 字节且零堆分配（超大 id 自动走兜底路径）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct BiEntry {
    pub(crate) key: Option<(char, char)>,
    pub(crate) doc_id: u32,
}

/// 多值 `INSERT OR IGNORE INTO 文档_bi(词, id) VALUES ...` 每句行数（64 行 = 128 参数）。
const BI_MULTI_INSERT_ROWS: usize = 64;

/// 全量重建 `文档_bi` 每批文档数（流式抽取，避免同时常驻大正文）。
const BI_REBUILD_BATCH_DOCS: usize = 200;

/// 首次建库 / 全量重建累计 2-gram 达到此阈值即按 B-Tree 键序一次性落库并释放缓冲（~7.2 MB）。
pub(crate) const BI_FLUSH_THRESHOLD: usize = 600_000;

/// 在大批量建库 / 同步释放临时连接与大缓冲后，提示 macOS `libmalloc` 立即归还已释放空闲页给操作系统，
/// 避免瞬时建库峰值残留在进程常驻 RSS 中。
#[cfg(target_os = "macos")]
pub(crate) fn release_freed_heap_to_os() {
    extern "C" {
        fn malloc_zone_pressure_relief(zone: *mut libc::c_void, goal: libc::size_t) -> libc::size_t;
    }
    unsafe {
        let _ = malloc_zone_pressure_relief(std::ptr::null_mut(), 0);
    }
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn release_freed_heap_to_os() {}

#[inline]
fn encode_bi_key(key: Option<(char, char)>, buf: &mut [u8; 8]) -> &str {
    match key {
        None => "",
        Some((c1, c2)) => {
            let n1 = c1.encode_utf8(&mut buf[..4]).len();
            let n2 = c2.encode_utf8(&mut buf[n1..n1 + 4]).len();
            std::str::from_utf8(&buf[..n1 + n2]).unwrap_or("")
        }
    }
}

fn multi_insert_bi_sql(rows: usize) -> String {
    let mut sql =
        String::with_capacity("INSERT OR IGNORE INTO 文档_bi(词, id) VALUES ".len() + rows * 6);
    sql.push_str("INSERT OR IGNORE INTO 文档_bi(词, id) VALUES ");
    for i in 0..rows {
        if i > 0 {
            sql.push(',');
        }
        sql.push_str("(?,?)");
    }
    sql
}

/// 收集单篇文档的去重 2-gram 到 `out`（与 `extract_bigrams` 100% 同集合、同溢出哨兵）。
pub(crate) fn collect_doc_bigrams_into(
    path: &str,
    body: &str,
    doc_id: u32,
    scratch: &mut Vec<(char, char)>,
    out: &mut Vec<BiEntry>,
) {
    // 总字节数不超过上限时，去重 2-gram 数绝不会溢出；复用 L1 局部 Vec 排序去重，避免 HashSet 分配与哈希开销
    if path.len().saturating_add(body.len()) <= MAX_BIGRAMS_PER_DOC {
        scratch.clear();
        for text in [path, body] {
            let mut prev: Option<char> = None;
            for raw_ch in text.chars() {
                if raw_ch.is_whitespace() {
                    prev = None;
                    continue;
                }
                let ch = raw_ch.to_ascii_lowercase();
                if let Some(p) = prev {
                    scratch.push((p, ch));
                }
                prev = Some(ch);
            }
        }
        scratch.sort_unstable();
        scratch.dedup();
        out.reserve(scratch.len());
        for &pair in scratch.iter() {
            out.push(BiEntry {
                key: Some(pair),
                doc_id,
            });
        }
    } else {
        let (set, overflowed) = extract_bigrams(path, body);
        out.reserve(set.len() + usize::from(overflowed));
        for pair in set {
            out.push(BiEntry {
                key: Some(pair),
                doc_id,
            });
        }
        if overflowed {
            out.push(BiEntry { key: None, doc_id });
        }
    }
}

/// 按 `(词, id)` B-Tree 主键升序去重后顺序批量写入 `文档_bi`。
pub(crate) fn flush_sorted_bi_inserts(
    tx: &Transaction<'_>,
    entries: &mut Vec<BiEntry>,
) -> rusqlite::Result<()> {
    if entries.is_empty() {
        return Ok(());
    }
    entries.sort_unstable();
    entries.dedup();

    let batch_sql = multi_insert_bi_sql(BI_MULTI_INSERT_ROWS);
    let mut batch_stmt = tx.prepare_cached(&batch_sql)?;
    let mut chunks = entries.chunks_exact(BI_MULTI_INSERT_ROWS);
    let mut bufs = [[0u8; 8]; BI_MULTI_INSERT_ROWS];

    for chunk in chunks.by_ref() {
        for (i, entry) in chunk.iter().enumerate() {
            let s = encode_bi_key(entry.key, &mut bufs[i]);
            batch_stmt.raw_bind_parameter(i * 2 + 1, s)?;
            batch_stmt.raw_bind_parameter(i * 2 + 2, entry.doc_id as i64)?;
        }
        batch_stmt.raw_execute()?;
    }

    let rem = chunks.remainder();
    if !rem.is_empty() {
        let mut single_stmt =
            tx.prepare_cached("INSERT OR IGNORE INTO 文档_bi(词, id) VALUES(?1, ?2)")?;
        let mut buf = [0u8; 8];
        for entry in rem {
            let s = encode_bi_key(entry.key, &mut buf);
            single_stmt.raw_bind_parameter(1, s)?;
            single_stmt.raw_bind_parameter(2, entry.doc_id as i64)?;
            single_stmt.raw_execute()?;
        }
    }
    Ok(())
}

/// 按 `(词, id)` B-Tree 主键升序去重后顺序批量删除 `文档_bi` 条目。
fn flush_sorted_bi_deletes(
    tx: &Transaction<'_>,
    entries: &mut Vec<BiEntry>,
) -> rusqlite::Result<()> {
    if entries.is_empty() {
        return Ok(());
    }
    entries.sort_unstable();
    entries.dedup();

    let mut del_stmt = tx.prepare_cached("DELETE FROM 文档_bi WHERE 词=?1 AND id=?2")?;
    let mut buf = [0u8; 8];
    for entry in entries.iter() {
        let s = encode_bi_key(entry.key, &mut buf);
        del_stmt.raw_bind_parameter(1, s)?;
        del_stmt.raw_bind_parameter(2, entry.doc_id as i64)?;
        del_stmt.raw_execute()?;
    }
    Ok(())
}

/// 检查当前只读/可写连接上的 `文档_id` 与 `文档_bi` 是否存在且与 `文档` 表同步。
pub fn is_bigram_index_ready(con: &Connection) -> bool {
    let has_tables: i64 = con
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN ('文档_id', '文档_bi')",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if has_tables < 2 {
        return false;
    }

    let mut bi_ready = String::new();
    let mut bi_version = String::new();
    let mut last_sync = String::new();
    let mut bi_sync_ts = String::new();
    if let Ok(mut stmt) = con.prepare(
        "SELECT 键, 值 FROM 元 WHERE 键 IN ('bi_ready', 'bi_version', '上次同步', 'bi_sync_ts')",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
            ))
        }) {
            for (k, v) in rows.flatten() {
                match k.as_str() {
                    "bi_ready" => bi_ready = v,
                    "bi_version" => bi_version = v,
                    "上次同步" => last_sync = v,
                    "bi_sync_ts" => bi_sync_ts = v,
                    _ => {}
                }
            }
        }
    }

    if bi_ready != "1" || bi_version != BI_SCHEMA_VERSION || bi_sync_ts != last_sync {
        return false;
    }
    let n_docs: i64 = con
        .query_row("SELECT COUNT(*) FROM 文档", [], |r| r.get(0))
        .unwrap_or(-1);
    let n_ids: i64 = con
        .query_row("SELECT COUNT(*) FROM 文档_id", [], |r| r.get(0))
        .unwrap_or(-2);
    n_docs >= 0 && n_docs == n_ids
}

/// 对超出 `u32::MAX` 的极端手动构造 `doc_id` 走单篇直写兜底，保证绝不静默截断。
pub(crate) fn fallback_insert_doc_bigrams_i64(
    tx: &Transaction<'_>,
    rel: &str,
    body: &str,
    doc_id: i64,
) -> rusqlite::Result<()> {
    let (set, over) = extract_bigrams(rel, body);
    let mut keys: Vec<Option<(char, char)>> = Vec::with_capacity(set.len() + usize::from(over));
    for pair in set {
        keys.push(Some(pair));
    }
    if over {
        keys.push(None);
    }
    keys.sort_unstable();
    let mut stmt = tx.prepare_cached("INSERT OR IGNORE INTO 文档_bi(词, id) VALUES(?1, ?2)")?;
    let mut buf = [0u8; 8];
    for key in keys {
        let s = encode_bi_key(key, &mut buf);
        stmt.raw_bind_parameter(1, s)?;
        stmt.raw_bind_parameter(2, doc_id)?;
        stmt.raw_execute()?;
    }
    Ok(())
}

fn fallback_delete_doc_bigrams_i64(
    tx: &Transaction<'_>,
    rel: &str,
    old_body: &str,
    doc_id: i64,
) -> rusqlite::Result<()> {
    let (set, over) = extract_bigrams(rel, old_body);
    let mut stmt = tx.prepare_cached("DELETE FROM 文档_bi WHERE 词=?1 AND id=?2")?;
    let mut buf = [0u8; 8];
    for pair in set {
        let s = encode_bi_key(Some(pair), &mut buf);
        stmt.raw_bind_parameter(1, s)?;
        stmt.raw_bind_parameter(2, doc_id)?;
        stmt.raw_execute()?;
    }
    if over {
        stmt.raw_bind_parameter(1, "")?;
        stmt.raw_bind_parameter(2, doc_id)?;
        stmt.raw_execute()?;
    }
    Ok(())
}

/// 在事务中批量增量更新多篇文档的 `文档_id` / `文档_bi`：
/// 将整批待删与待插 `(词, id)` 统一按 B-Tree 主键顺序预排序去重后再顺序落库，消除随机页分裂。
pub fn batch_upsert_doc_bigrams(
    tx: &Transaction<'_>,
    items: &[(&str, Option<&str>, &str)],
) -> rusqlite::Result<()> {
    if items.is_empty() {
        return Ok(());
    }

    let mut sel_id = tx.prepare_cached("SELECT id FROM 文档_id WHERE 路径=?1")?;
    let mut ins_id = tx.prepare_cached("INSERT INTO 文档_id(路径) VALUES(?1)")?;

    let mut to_delete: Vec<BiEntry> = Vec::new();
    let mut to_insert: Vec<BiEntry> = Vec::new();
    let mut scratch: Vec<(char, char)> = Vec::new();
    let mut wide_id_items: Vec<(&str, Option<&str>, &str, i64, bool)> = Vec::new();

    for &(rel, old_body, new_body) in items {
        let existing_id: Option<i64> = sel_id.query_row([rel], |r| r.get(0)).optional()?;
        let (doc_id, is_existing) = match existing_id {
            Some(id) => (id, true),
            None => {
                ins_id.execute([rel])?;
                (tx.last_insert_rowid(), false)
            }
        };

        let Ok(doc_id32) = u32::try_from(doc_id) else {
            wide_id_items.push((rel, old_body, new_body, doc_id, is_existing));
            continue;
        };
        if !is_existing {
            collect_doc_bigrams_into(rel, new_body, doc_id32, &mut scratch, &mut to_insert);
        } else {
            let (new_set, new_over) = extract_bigrams(rel, new_body);
            let (old_set, old_over) = match old_body {
                Some(ob) => extract_bigrams(rel, ob),
                None => (HashSet::new(), false),
            };
            for &pair in old_set.difference(&new_set) {
                to_delete.push(BiEntry {
                    key: Some(pair),
                    doc_id: doc_id32,
                });
            }
            if old_over && !new_over {
                to_delete.push(BiEntry {
                    key: None,
                    doc_id: doc_id32,
                });
            }
            for &pair in new_set.difference(&old_set) {
                to_insert.push(BiEntry {
                    key: Some(pair),
                    doc_id: doc_id32,
                });
            }
            if new_over && !old_over {
                to_insert.push(BiEntry {
                    key: None,
                    doc_id: doc_id32,
                });
            }
        }
    }

    drop(sel_id);
    drop(ins_id);

    flush_sorted_bi_deletes(tx, &mut to_delete)?;
    flush_sorted_bi_inserts(tx, &mut to_insert)?;

    for (rel, old_body, new_body, doc_id, is_existing) in wide_id_items {
        if is_existing {
            fallback_delete_doc_bigrams_i64(tx, rel, old_body.unwrap_or(""), doc_id)?;
        }
        fallback_insert_doc_bigrams_i64(tx, rel, new_body, doc_id)?;
    }
    Ok(())
}

/// 在事务中增量更新一份文档的 `文档_id` / `文档_bi`（仅 diff 增删变化的 2-gram）。
pub fn upsert_doc_bigrams(
    tx: &Transaction<'_>,
    rel: &str,
    old_body: Option<&str>,
    new_body: &str,
) -> rusqlite::Result<()> {
    batch_upsert_doc_bigrams(tx, &[(rel, old_body, new_body)])
}

/// 在事务中批量删除多篇文档在 `文档_bi` 与 `文档_id` 中的全部条目（按 B-Tree 键序顺序删除）。
pub fn batch_delete_doc_bigrams(
    tx: &Transaction<'_>,
    items: &[(&str, &str)],
) -> rusqlite::Result<()> {
    if items.is_empty() {
        return Ok(());
    }

    let mut sel_id = tx.prepare_cached("SELECT id FROM 文档_id WHERE 路径=?1")?;
    let mut to_delete: Vec<BiEntry> = Vec::new();
    let mut doc_ids: Vec<i64> = Vec::with_capacity(items.len());
    let mut scratch: Vec<(char, char)> = Vec::new();
    let mut wide_id_items: Vec<(&str, &str, i64)> = Vec::new();

    for &(rel, old_body) in items {
        let Some(doc_id) = sel_id
            .query_row([rel], |r| r.get::<_, i64>(0))
            .optional()?
        else {
            continue;
        };
        doc_ids.push(doc_id);
        match u32::try_from(doc_id) {
            Ok(doc_id32) => {
                collect_doc_bigrams_into(rel, old_body, doc_id32, &mut scratch, &mut to_delete);
            }
            Err(_) => {
                wide_id_items.push((rel, old_body, doc_id));
            }
        }
    }
    drop(sel_id);

    flush_sorted_bi_deletes(tx, &mut to_delete)?;
    for (rel, old_body, doc_id) in wide_id_items {
        fallback_delete_doc_bigrams_i64(tx, rel, old_body, doc_id)?;
    }

    let mut del_id = tx.prepare_cached("DELETE FROM 文档_id WHERE id=?1")?;
    for doc_id in doc_ids {
        del_id.execute([doc_id])?;
    }
    Ok(())
}

/// 在事务中删除一份文档在 `文档_bi` 与 `文档_id` 中的全部条目。
pub fn delete_doc_bigrams(
    tx: &Transaction<'_>,
    rel: &str,
    old_body: &str,
) -> rusqlite::Result<()> {
    batch_delete_doc_bigrams(tx, &[(rel, old_body)])
}

/// 全量重建 `文档_id` 与 `文档_bi`（用于老库首次可写同步自动填充，分批按 B-Tree 键序提交）。
pub fn rebuild_all_bigrams(con: &mut Connection) -> rusqlite::Result<usize> {
    {
        let tx = con.transaction()?;
        tx.execute("DELETE FROM 文档_bi", [])?;
        tx.execute("DELETE FROM 文档_id", [])?;
        tx.execute(
            "INSERT OR REPLACE INTO 元(键, 值) VALUES('bi_ready', '0')",
            [],
        )?;
        tx.commit()?;
    }

    let rels: Vec<String> = {
        let mut stmt = con.prepare("SELECT 路径 FROM 文档 ORDER BY rowid")?;
        let out = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .filter_map(Result::ok)
            .collect();
        out
    };

    let total = rels.len();
    let mut pending: Vec<BiEntry> = Vec::new();
    let mut scratch: Vec<(char, char)> = Vec::new();

    for chunk in rels.chunks(BI_REBUILD_BATCH_DOCS) {
        let placeholders = vec!["?"; chunk.len()].join(",");
        let sql = format!("SELECT 路径, 正文 FROM 文档 WHERE 路径 IN ({placeholders})");
        let rows: Vec<(String, String)> = {
            let mut q = con.prepare(&sql)?;
            let out = q
                .query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    ))
                })?
                .filter_map(Result::ok)
                .collect();
            out
        };

        let tx = con.transaction()?;
        {
            let mut ins_id = tx.prepare_cached("INSERT INTO 文档_id(路径) VALUES(?1)")?;
            for (rel, body) in &rows {
                ins_id.execute([rel.as_str()])?;
                let raw_id = tx.last_insert_rowid();
                match u32::try_from(raw_id) {
                    Ok(doc_id) => {
                        collect_doc_bigrams_into(rel, body, doc_id, &mut scratch, &mut pending);
                    }
                    Err(_) => {
                        fallback_insert_doc_bigrams_i64(&tx, rel, body, raw_id)?;
                    }
                }
            }
        }
        tx.commit()?;
        drop(rows);

        if pending.len() >= BI_FLUSH_THRESHOLD {
            let tx = con.transaction()?;
            flush_sorted_bi_inserts(&tx, &mut pending)?;
            tx.commit()?;
            pending.clear();
        }
    }

    if !pending.is_empty() {
        let tx = con.transaction()?;
        flush_sorted_bi_inserts(&tx, &mut pending)?;
        tx.commit()?;
    }

    Ok(total)
}

/// 批量读取指定路径列表当前在 `文档` 表中的 `正文`（供增量更新 2-gram 时计算 diff）。
pub fn fetch_existing_bodies(
    tx: &Transaction<'_>,
    rels: &[&str],
) -> rusqlite::Result<HashMap<String, String>> {
    let mut out = HashMap::with_capacity(rels.len());
    for chunk in rels.chunks(200) {
        if chunk.is_empty() {
            continue;
        }
        let placeholders = vec!["?"; chunk.len()].join(",");
        let sql = format!("SELECT 路径, 正文 FROM 文档 WHERE 路径 IN ({placeholders})");
        let mut stmt = tx.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
            ))
        })?;
        for row in rows.flatten() {
            out.insert(row.0, row.1);
        }
    }
    Ok(out)
}
