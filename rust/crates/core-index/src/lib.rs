//! AM·Note 核心索引、多笔记本管理、毫秒级 2-gram 中文搜索与 macOS FSEvents 实时监听引擎。

pub mod config;
pub mod db;
pub mod map;
pub mod search;
pub mod sync;
pub mod vault;
pub mod watcher;

use std::fmt;

use core_i18n::Msg;

pub use config::{
    classify_attachment_ext, classify_ext, default_config, load_config, validate_config,
    write_config_patch, Config, ConfigCache, Rules, ALL_EXT, ATT_EXT, DEFAULT_GENERIC_TITLES,
    DEFAULT_NOISE_DIRS, DEFAULT_NOISE_FILES, DEFAULT_PORT_RANGE, DEFAULT_QUICK_NOTES_DIR,
    DEFAULT_SKIP_DIR_KEYWORDS, EDITABLE,
};
pub use db::{
    connect_ro, connect_ro_path, connect_rw, db_file_id, extract_bigrams, guard_db_journal,
    is_bigram_index_ready, meta_get, meta_set, rebuild_all_bigrams, DbError, BIGRAM_SCHEMA_SQL,
    BI_SCHEMA_VERSION, CORE_SCHEMA_SQL, DB_BUSY_TIMEOUT_MS, DB_MMAP_RO, DB_MMAP_RW,
    MAX_BIGRAMS_PER_DOC,
};
pub use map::{
    agent_marks, backlinks, deadlinks, disambiguate, format_mtime_text, index_status,
    index_status_with_con, like_esc, links_for_doc, map_rows, map_text, quick_note_preview,
    recent_docs, recent_docs_all, since_ts, title_of, tree_rows, vault_map, BackLink, DeadLink,
    IndexStatus, MapResult, MapRow, OutLink, RecentDoc, TreeData, TreeDir, TreeDoc, TreeQuickNote,
    TreeSubDir, MAP_BUDGET, MAP_BUDGET_CAP, MAP_DEPTH_CAP, MAP_FILE, MAP_GIST_MIN, MAP_MAX,
    MAP_MAX_CAP, MAP_NOTE, MAP_ONE, MAP_RECENT, MAP_SKIP, MAP_STEPS,
};
pub use search::{
    search, search_all, search_like_only, SearchAllOptions, SearchHit, SearchOptions, SearchResult,
    SEARCH_FETCH_MAX,
};
pub use sync::{
    combined_fingerprint, compact_vault, compact_vault_with_log, scan_files_and_fp, sync_vault,
    sync_vault_with_log, vault_fingerprint, vault_needs_rescan, CompactDbMb, CompactReport,
    ScannedFile, SyncReport, FP_CACHE_MIN_TTL_SECS, FP_CACHE_WATCHED_MIN_TTL_SECS,
    SYNC_BATCH_SIZE, SYNC_RETRY_WAITS, UNREAD_FIRST_SECS, UNREAD_MAX_SECS,
};
pub use vault::{
    note_portal_move, note_portal_write, secrets_token, take_portal_move, take_portal_write,
    CachedFingerprint, DbFileId, Fingerprint, NotebookRecord, NotebooksFile, Vault, VaultPaths,
    VaultRegistry, VaultSyncState, FP_MASK, FP_TAIL, NB_COLORS, NB_NAME_MAX, NB_VERSION,
    PM_WINDOW_SECS, PW_FILES_MAX, PW_WINDOW_SECS,
};
pub use watcher::{SyncCallback, VaultWatcher, WatcherConfig, DEFAULT_DEBOUNCE};

pub fn ready() -> bool {
    true
}

/// `core-index` 统一错误类型。
#[derive(Debug)]
pub enum IndexError {
    Db(DbError),
    Io(std::io::Error),
    InvalidSince(String),
    Msg(Msg),
    Other(String),
}

impl fmt::Display for IndexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            IndexError::Db(e) => write!(f, "{e}"),
            IndexError::Io(e) => write!(f, "{e}"),
            IndexError::InvalidSince(s) => write!(f, "{s}"),
            IndexError::Msg(m) => write!(f, "{}", m.text),
            IndexError::Other(s) => write!(f, "{s}"),
        }
    }
}

impl std::error::Error for IndexError {}

impl From<DbError> for IndexError {
    fn from(e: DbError) -> Self {
        IndexError::Db(e)
    }
}

impl From<rusqlite::Error> for IndexError {
    fn from(e: rusqlite::Error) -> Self {
        IndexError::Db(DbError::Sqlite(e))
    }
}

impl From<std::io::Error> for IndexError {
    fn from(e: std::io::Error) -> Self {
        IndexError::Io(e)
    }
}

impl From<Msg> for IndexError {
    fn from(m: Msg) -> Self {
        IndexError::Msg(m)
    }
}

#[cfg(test)]
mod tests;
