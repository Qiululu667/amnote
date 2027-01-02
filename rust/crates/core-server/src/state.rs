//! 服务全局共享状态、缓存（状态/目录树/地图/Agent 署名）、后台同步、FSEvents 热更新、
//! 个人资料、库外文档表与接入向导状态查询。

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::FromRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{Local, NaiveDateTime, TimeZone};
use core_fs::{
    open_regular_read, realpath_lex, PathLockPool, TrashTable, SRC_AGENT,
};
use core_i18n::{bad_json, tf, Lang};
use core_index::{
    index_status, map_rows, map_text, sync_vault, tree_rows, IndexError, MapResult, TreeData,
    Vault, VaultRegistry, VaultWatcher, WatcherConfig, DEFAULT_DEBOUNCE, MAP_FILE,
    SYNC_RETRY_WAITS,
};
use rand::rngs::OsRng;
use rand::RngCore;
use regex::Regex;
use serde_json::{json, Map, Value};
use unicode_normalization::UnicodeNormalization;

use crate::security::{clean_name, NAME_MAX};

pub const PROFILE_JSON: &str = "profile.json";
pub const AVATAR_FILE: &str = "avatar.img";
pub const AVATAR_MAX: usize = 1_000_000;

pub const EXT_MAX: usize = 20_000_000;
pub const EXT_KEEP: usize = 50;
pub const EXT_ASSET_MAX: usize = 32_000_000;

pub const MAP_CACHE_MAX: usize = 32;

const JOURNAL_TAIL_LINES: usize = 2000;
const JOURNAL_TAIL_BYTES: u64 = 512 * 1024;
const AGENT_MARK_TTL_SECS: f64 = 7.0 * 86400.0;

pub const AGENTS_FILE: &str = "AGENTS.md";
pub const SKILL_MARK: &str = "amnote-skill";
pub const SKILL_MARK_LINES: usize = 8;

fn skill_ver_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"amnote-skill\s+v(\d+)").unwrap())
}

pub fn now_unix_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn now_iso_str() -> String {
    Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

pub fn gen_hex_token(n_bytes: usize) -> String {
    let mut buf = vec![0u8; n_bytes];
    OsRng.fill_bytes(&mut buf);
    let mut out = String::with_capacity(n_bytes * 2);
    for b in buf {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

pub fn nfc_str(s: &str) -> String {
    s.nfc().collect()
}

/// 生成 shell 安全引用串，与 Python `shlex.quote` 逐字对齐。
pub fn shell_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".to_string();
    }
    let safe = s.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'_' | b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'-'
            )
    });
    if safe {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\"'\"'"))
    }
}

/// `fulltext.db` 与 `-wal` 的双文件指纹 `(st_ino, st_mtime_ns, st_size)`。
pub type DbKey = [Option<(u64, i64, u64)>; 2];

pub fn db_key_of(db_path: &Path) -> DbKey {
    let mut wal_os = db_path.as_os_str().to_os_string();
    wal_os.push("-wal");
    let wal_path = PathBuf::from(wal_os);
    [stat_triplet(db_path), stat_triplet(&wal_path)]
}

fn stat_triplet(p: &Path) -> Option<(u64, i64, u64)> {
    let meta = fs::metadata(p).ok()?;
    let mtime_ns = meta
        .mtime()
        .saturating_mul(1_000_000_000)
        .saturating_add(meta.mtime_nsec());
    Some((meta.ino(), mtime_ns, meta.size()))
}

fn db_inode_of(db_path: &Path) -> Option<(u64, u64)> {
    let meta = fs::metadata(db_path).ok()?;
    Some((meta.dev(), meta.ino()))
}

/// 单本轻量索引摘要缓存。
#[derive(Debug, Clone)]
pub struct CachedIndexSummary {
    pub built: bool,
    pub count: usize,
    pub last_sync: String,
    pub tree_version: String,
    pub db_ino: Option<(u64, u64)>,
}

#[derive(Debug, Clone)]
struct StatusCacheEntry {
    key: (DbKey, u64),
    val: CachedIndexSummary,
}

#[derive(Debug, Clone)]
pub struct LiveIndexInfo {
    pub count: usize,
    pub status: &'static str,
    pub last_sync: String,
    pub tree_version: String,
    pub db_ino: Option<(u64, u64)>,
}

/// 单本 7 天 Agent 署名缓存。
#[derive(Debug, Clone)]
struct MarksCacheEntry {
    journal_key: Option<(i64, u64)>,
    data: HashMap<String, String>,
    sig: Vec<(String, String)>,
    expire_at: f64,
}

/// 单本目录树缓存键。
#[derive(Debug, Clone, PartialEq, Eq)]
enum TreeDbKey {
    Tv((u64, u64), String),
    Db(DbKey),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TreeOneKey {
    tree_db_key: TreeDbKey,
    marks_sig: Vec<(String, String)>,
    generic_titles: Vec<String>,
    section_names: BTreeMap<String, String>,
    quick_notes_dir: String,
}

#[derive(Debug, Clone)]
struct TreeOneEntry {
    key: TreeOneKey,
    data: TreeData,
    rev: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TreeViewCacheKey {
    Single(String, u64),
    Multi(Vec<(String, String, u64)>, String),
}

#[derive(Default)]
struct TreeCacheStore {
    rev_seq: u64,
    per_vault: HashMap<String, TreeOneEntry>,
    merged_key: Option<TreeViewCacheKey>,
    merged_json: Option<String>,
}

/// 32 槽 LRU 地图缓存。
#[derive(Debug, Clone, PartialEq, Eq)]
struct MapCacheKey {
    vid: String,
    sub_norm: String,
    per: usize,
    depth: usize,
    budget: usize,
    multi: bool,
}

#[derive(Debug, Clone)]
struct MapCacheEntry {
    key: MapCacheKey,
    db_key: DbKey,
    result: MapResult,
}

#[derive(Default)]
struct MapLruCache {
    entries: VecDeque<MapCacheEntry>,
}

impl MapLruCache {
    fn get(&mut self, key: &MapCacheKey, db_key: &DbKey) -> Option<MapResult> {
        let pos = self.entries.iter().position(|e| &e.key == key)?;
        if &self.entries[pos].db_key == db_key {
            let item = self.entries.remove(pos).unwrap();
            let res = item.result.clone();
            self.entries.push_back(item);
            Some(res)
        } else {
            self.entries.remove(pos);
            None
        }
    }

    fn insert(&mut self, key: MapCacheKey, db_key: DbKey, result: MapResult) {
        if let Some(pos) = self.entries.iter().position(|e| e.key == key) {
            self.entries.remove(pos);
        }
        self.entries.push_back(MapCacheEntry {
            key,
            db_key,
            result,
        });
        while self.entries.len() > MAP_CACHE_MAX {
            self.entries.pop_front();
        }
    }

    fn forget_vault(&mut self, vid: &str) {
        self.entries.retain(|e| e.key.vid != vid);
    }
}

/// `/__state` 与 `/__current` 内存态。
#[derive(Debug, Clone, Default)]
pub struct PortalRuntimeState {
    pub state: Map<String, Value>,
    pub updated_at: f64,
}

/// 库外文档登记项（`/__extopen` / `/__extdoc` / `/__extasset`）。
#[derive(Debug, Clone)]
pub struct ExtDocEntry {
    pub id: String,
    pub path: PathBuf,
    pub name: String,
    pub registered_at: f64,
}

#[derive(Default)]
pub struct ExtDocsTable {
    entries: VecDeque<ExtDocEntry>,
}

impl ExtDocsTable {
    pub fn register(&mut self, full: PathBuf, name: String) -> ExtDocEntry {
        if let Some(pos) = self.entries.iter().position(|e| e.path == full) {
            let mut ent = self.entries.remove(pos).unwrap();
            ent.registered_at = now_unix_secs();
            let out = ent.clone();
            self.entries.push_back(ent);
            return out;
        }
        let ent = ExtDocEntry {
            id: gen_hex_token(8),
            path: full,
            name,
            registered_at: now_unix_secs(),
        };
        let out = ent.clone();
        self.entries.push_back(ent);
        while self.entries.len() > EXT_KEEP {
            self.entries.pop_front();
        }
        out
    }

    pub fn get(&self, id: &str) -> Option<ExtDocEntry> {
        self.entries.iter().find(|e| e.id == id).cloned()
    }
}

/// 服务端共享状态。
pub struct AppState {
    pub registry: Arc<VaultRegistry>,
    pub locks: PathLockPool,
    pub trash: TrashTable,
    pub token: String,
    port: AtomicU16,
    sync_rounds: AtomicU64,
    pub support_dir: PathBuf,
    pub resources_dir: PathBuf,
    pub home_dir: PathBuf,
    pub trash_dir_override: Option<PathBuf>,
    watcher: Mutex<Option<VaultWatcher>>,
    status_cache: Mutex<HashMap<String, StatusCacheEntry>>,
    marks_cache: Mutex<HashMap<String, MarksCacheEntry>>,
    tree_cache: Mutex<TreeCacheStore>,
    map_cache: Mutex<MapLruCache>,
    pub portal_state: Mutex<PortalRuntimeState>,
    pub ext_docs: Mutex<ExtDocsTable>,
    pub profile_lock: Mutex<()>,
    pub nb_lock: Mutex<()>,
}

impl AppState {
    pub fn new(
        registry: Arc<VaultRegistry>,
        support_dir: PathBuf,
        resources_dir: PathBuf,
        home_dir: PathBuf,
        trash_dir_override: Option<PathBuf>,
    ) -> Self {
        Self {
            registry,
            locks: PathLockPool::new(),
            trash: TrashTable::new(),
            token: gen_hex_token(32),
            port: AtomicU16::new(0),
            sync_rounds: AtomicU64::new(0),
            support_dir,
            resources_dir,
            home_dir,
            trash_dir_override,
            watcher: Mutex::new(None),
            status_cache: Mutex::new(HashMap::new()),
            marks_cache: Mutex::new(HashMap::new()),
            tree_cache: Mutex::new(TreeCacheStore::default()),
            map_cache: Mutex::new(MapLruCache::default()),
            portal_state: Mutex::new(PortalRuntimeState::default()),
            ext_docs: Mutex::new(ExtDocsTable::default()),
            profile_lock: Mutex::new(()),
            nb_lock: Mutex::new(()),
        }
    }

    pub fn port(&self) -> u16 {
        self.port.load(Ordering::Acquire)
    }

    pub fn set_port(&self, p: u16) {
        self.port.store(p, Ordering::Release);
    }

    pub fn sync_rounds(&self) -> u64 {
        self.sync_rounds.load(Ordering::Acquire)
    }

    pub fn bump_sync_rounds(&self) -> u64 {
        self.sync_rounds.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// 挂载并启动 macOS FSEvents 实时监听；当监听触发增量同步完成时自动递增 `同步轮次` 并刷新缓存。
    pub fn start_watcher(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        let on_sync = Arc::new(
            move |vault: &Arc<Vault>, _res: &Result<core_index::SyncReport, IndexError>| {
                if let Some(st) = weak.upgrade() {
                    st.bump_sync_rounds();
                    st.invalidate_vault_caches(&vault.vid);
                }
            },
        );
        let watcher = VaultWatcher::with_config(WatcherConfig {
            debounce: DEFAULT_DEBOUNCE,
            auto_sync: true,
            on_sync: Some(on_sync),
        });
        let _ = watcher.sync_with_registry(&self.registry);
        *self.watcher.lock().unwrap_or_else(|e| e.into_inner()) = Some(watcher);
    }

    /// 在笔记本新增、移除、重定位或离线恢复后热同步 `VaultWatcher`。
    pub fn sync_watcher(&self) {
        let guard = self.watcher.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref w) = *guard {
            let _ = w.sync_with_registry(&self.registry);
        }
    }

    /// 优雅停止并释放 `VaultWatcher`。
    pub fn stop_watcher(&self) {
        let old = self.watcher.lock().unwrap_or_else(|e| e.into_inner()).take();
        drop(old);
    }

    /// 清除单本状态/树缓存并失效合并树缓存。
    pub fn invalidate_vault_caches(&self, vid: &str) {
        self.status_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(vid);
        let mut tc = self.tree_cache.lock().unwrap_or_else(|e| e.into_inner());
        tc.per_vault.remove(vid);
        tc.merged_key = None;
        tc.merged_json = None;
    }

    pub fn invalidate_merged_tree(&self) {
        let mut tc = self.tree_cache.lock().unwrap_or_else(|e| e.into_inner());
        tc.merged_key = None;
        tc.merged_json = None;
    }

    pub fn forget_map_cache(&self, vid: &str) {
        self.map_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .forget_vault(vid);
    }

    /// 笔记本移除或重定位时彻底清理所有按 `vid` 挂靠的缓存与撤销记录。
    pub fn forget_vault(&self, vid: &str) {
        self.status_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(vid);
        self.marks_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(vid);
        {
            let mut tc = self.tree_cache.lock().unwrap_or_else(|e| e.into_inner());
            tc.per_vault.remove(vid);
            tc.merged_key = None;
            tc.merged_json = None;
        }
        self.forget_map_cache(vid);
        self.trash.forget_vault(vid);
    }

    /// 后台触发一轮增量全文同步（带失败重试 1s / 3s / 10s，与 `portal_server.kick_sync` 对齐）。
    pub fn kick_sync(self: &Arc<Self>, single: Option<Arc<Vault>>) {
        let targets = match single {
            Some(v) => vec![v],
            None => self.registry.online(),
        };
        for vault in targets {
            let state = Arc::clone(self);
            tokio::task::spawn_blocking(move || {
                run_sync_with_retries(&state, &vault);
            });
        }
    }

    /// 读取（或从缓存命中）单本轻量索引摘要，同时叠加实时内存运行态。
    pub fn nb_index_info(&self, v: &Vault) -> LiveIndexInfo {
        let db_path = v.db_path();
        let dkey = db_key_of(&db_path);
        let ckey = (dkey, v.sync_gen());

        let cached_opt = {
            let guard = self.status_cache.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .get(&v.vid)
                .filter(|e| e.key == ckey)
                .map(|e| e.val.clone())
        };

        let cached = match cached_opt {
            Some(c) => c,
            None => {
                let fresh = if dkey == [None, None] {
                    CachedIndexSummary {
                        built: false,
                        count: 0,
                        last_sync: String::new(),
                        tree_version: String::new(),
                        db_ino: None,
                    }
                } else {
                    let s = index_status(v, true);
                    if s.status == "异常" && s.error.is_some() {
                        return LiveIndexInfo {
                            count: 0,
                            status: "异常",
                            last_sync: String::new(),
                            tree_version: String::new(),
                            db_ino: None,
                        };
                    }
                    CachedIndexSummary {
                        built: s.status != "未建库",
                        count: s.count,
                        last_sync: s.last_sync,
                        tree_version: s.tree_version.unwrap_or_default(),
                        db_ino: db_inode_of(&db_path),
                    }
                };
                self.status_cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(
                        v.vid.clone(),
                        StatusCacheEntry {
                            key: ckey,
                            val: fresh.clone(),
                        },
                    );
                fresh
            }
        };

        let vs = v.sync_state();
        let status_word = if vs.running {
            "同步中"
        } else if !vs.last_error.is_empty() {
            "异常"
        } else if !cached.built {
            "未建库"
        } else {
            "就绪"
        };

        LiveIndexInfo {
            count: cached.count,
            status: status_word,
            last_sync: cached.last_sync,
            tree_version: cached.tree_version,
            db_ino: cached.db_ino,
        }
    }

    /// 构造 `笔记本[]` 列表（`/__status` 与 `/__notebooks` 共用）。
    pub fn nb_entries(&self) -> Vec<Value> {
        let dflt_vid = self
            .registry
            .default_vault()
            .map(|v| v.vid.clone())
            .unwrap_or_default();
        let mut rows = Vec::new();
        for v in self.registry.all() {
            let online = v.is_online();
            let (count, nd) = if online {
                let n = self.nb_index_info(&v).count;
                let dir = v.config().effective_quick_notes_dir().to_string();
                (n, dir)
            } else {
                (0, "随手记".to_string())
            };
            let vs = v.sync_state();
            let st_word = if !online {
                "离线"
            } else if vs.running {
                "扫描中"
            } else if !vs.last_error.is_empty() {
                "异常"
            } else {
                "就绪"
            };
            let p = v.paths();
            rows.push(json!({
                "id": v.vid,
                "名字": p.name,
                "路径": p.root.to_string_lossy(),
                "颜色": p.color,
                "状态": st_word,
                "收录": count,
                "随手记目录": nd,
                "默认": v.vid == dflt_vid,
            }));
        }
        rows
    }

    /// 构造 `/__status` JSON 对象（与 `portal_server.status()` 字段 100% 一致）。
    pub fn status_json(&self) -> Value {
        let Some(main) = self.registry.main_vault() else {
            return json!({
                "ok": true,
                "状态": "就绪",
                "端口": self.port(),
                "库根": "",
                "上次扫描": "",
                "索引": {"收录": 0, "状态": "未建库"},
                "门禁": true,
                "随手记目录": "随手记",
                "名字": self.display_name(),
                "接口版本": 3,
                "模式": self.registry.mode_str(),
                "笔记本": [],
                "同步轮次": self.sync_rounds(),
            });
        };
        let s = self.nb_index_info(&main);
        let nd = main.config().effective_quick_notes_dir().to_string();
        let busy = self.registry.all().iter().any(|v| v.sync_state().running);
        let top_status = if busy || s.status == "同步中" {
            "扫描中"
        } else {
            "就绪"
        };
        json!({
            "ok": true,
            "状态": top_status,
            "端口": self.port(),
            "库根": main.root().to_string_lossy(),
            "上次扫描": s.last_sync,
            "索引": {
                "收录": s.count,
                "状态": s.status,
            },
            "门禁": true,
            "随手记目录": nd,
            "名字": self.display_name(),
            "接口版本": 3,
            "模式": self.registry.mode_str(),
            "笔记本": self.nb_entries(),
            "同步轮次": self.sync_rounds(),
        })
    }

    /// 构造 `/__notebooks` JSON 对象。
    pub fn notebooks_view_json(&self) -> Value {
        let dflt_vid = self
            .registry
            .default_vault()
            .map(|v| v.vid.clone())
            .unwrap_or_default();
        json!({
            "ok": true,
            "笔记本": self.nb_entries(),
            "模式": self.registry.mode_str(),
            "默认": dflt_vid,
            "持久": self.registry.is_persistent(),
        })
    }

    /// 带缓存的 7 天 Agent 署名映射与签名。
    fn agent_marks_with_sig(&self, v: &Vault) -> (HashMap<String, String>, Vec<(String, String)>) {
        let jp = v.journal_path();
        let jkey = fs::metadata(&jp).ok().map(|m| {
            let mt_round2 = (m.mtime() * 100) + (m.mtime_nsec() / 10_000_000);
            (mt_round2, m.size())
        });
        let now = now_unix_secs();

        {
            let guard = self.marks_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(c) = guard.get(&v.vid) {
                if c.journal_key == jkey && now < c.expire_at {
                    return (c.data.clone(), c.sig.clone());
                }
            }
        }

        let (data, earliest_expire) = read_agent_marks_from_journal(&jp, now);
        let mut sig: Vec<(String, String)> = data
            .iter()
            .map(|(k, val)| (k.clone(), val.clone()))
            .collect();
        sig.sort();

        self.marks_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                v.vid.clone(),
                MarksCacheEntry {
                    journal_key: jkey,
                    data: data.clone(),
                    sig: sig.clone(),
                    expire_at: earliest_expire,
                },
            );
        (data, sig)
    }

    /// 读取（带 `树版本` 缓存的）单本目录树，返回 `(TreeData, rev)`。
    pub fn tree_one(&self, v: &Vault, lang: Lang) -> Result<(TreeData, u64), Value> {
        if !v.is_online() {
            let n = v.name();
            return Err(bad_json(&tf(
                lang,
                "笔记本「{n}」现在找不到，它的文件夹可能被挪走了",
                &[("n", &n)],
            )));
        }

        let info = self.nb_index_info(v);
        let tree_db_key = match (info.db_ino, info.tree_version.is_empty()) {
            (Some(ino), false) => TreeDbKey::Tv(ino, info.tree_version),
            _ => TreeDbKey::Db(db_key_of(&v.db_path())),
        };
        let (_marks, marks_sig) = self.agent_marks_with_sig(v);
        let c_cfg = v.config();
        let key = TreeOneKey {
            tree_db_key,
            marks_sig,
            generic_titles: c_cfg.generic_titles.clone(),
            section_names: c_cfg.section_names.clone(),
            quick_notes_dir: c_cfg.effective_quick_notes_dir().to_string(),
        };

        {
            let tc = self.tree_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ent) = tc.per_vault.get(&v.vid) {
                if ent.key == key {
                    return Ok((ent.data.clone(), ent.rev));
                }
            }
        }

        let data = match tree_rows(v) {
            Ok(d) => d,
            Err(e) => {
                let es = e.to_string();
                return Err(bad_json(&tf(
                    lang,
                    "fulltext.db 读不了：{e}（跑一次重扫）",
                    &[("e", &es)],
                )));
            }
        };

        let mut tc = self.tree_cache.lock().unwrap_or_else(|e| e.into_inner());
        tc.rev_seq += 1;
        let rev = tc.rev_seq;
        tc.per_vault.insert(
            v.vid.clone(),
            TreeOneEntry {
                key,
                data: data.clone(),
                rev,
            },
        );
        Ok((data, rev))
    }

    /// 供 `/__tree` 与 `POST /__rescan` 使用的带缓存合并 JSON 串。
    pub fn tree_view_json(&self, lang: Lang) -> String {
        if !self.registry.is_multi() {
            let Some(main) = self.registry.main_vault() else {
                return serde_json::to_string(&bad_json(&core_i18n::t(
                    lang,
                    "还没有添加任何笔记本",
                )))
                .unwrap_or_else(|_| "{}".to_string());
            };
            let (one, rev) = match self.tree_one(&main, lang) {
                Ok(pair) => pair,
                Err(err_val) => {
                    return serde_json::to_string(&err_val).unwrap_or_else(|_| "{}".to_string());
                }
            };
            let tv_key = TreeViewCacheKey::Single(main.vid.clone(), rev);
            {
                let tc = self.tree_cache.lock().unwrap_or_else(|e| e.into_inner());
                if tc.merged_key.as_ref() == Some(&tv_key) {
                    if let Some(ref cached_json) = tc.merged_json {
                        return cached_json.clone();
                    }
                }
            }
            let serialized = serde_json::to_string(&one).unwrap_or_else(|_| "{}".to_string());
            let mut tc = self.tree_cache.lock().unwrap_or_else(|e| e.into_inner());
            tc.merged_key = Some(tv_key);
            tc.merged_json = Some(serialized.clone());
            return serialized;
        }

        let mut parts: Vec<(Arc<Vault>, TreeData)> = Vec::new();
        let mut revs: Vec<(String, String, u64)> = Vec::new();
        for v in self.registry.online() {
            match self.tree_one(&v, lang) {
                Ok((one, rev)) => {
                    revs.push((v.vid.clone(), v.name(), rev));
                    parts.push((v, one));
                }
                Err(_) => continue,
            }
        }
        let entries = self.nb_entries();
        let entries_sig = serde_json::to_string(&entries).unwrap_or_default();
        let tv_key = TreeViewCacheKey::Multi(revs, entries_sig);
        {
            let tc = self.tree_cache.lock().unwrap_or_else(|e| e.into_inner());
            if tc.merged_key.as_ref() == Some(&tv_key) {
                if let Some(ref cached_json) = tc.merged_json {
                    return cached_json.clone();
                }
            }
        }

        let mut docs = Vec::new();
        let mut dirs = Vec::new();
        let mut notes = Vec::new();
        let mut n_root = 0usize;
        let mut synced = String::new();

        for (v, one) in parts {
            let vname = v.name();
            for mut d in one.docs {
                d.path = self.registry.out_path(&v, &d.path);
                d.notebook = Some(vname.clone());
                docs.push(d);
            }
            for mut dir in one.dirs {
                dir.notebook = Some(vname.clone());
                dirs.push(dir);
            }
            for mut n in one.quick_notes {
                n.path = self.registry.out_path(&v, &n.path);
                n.notebook = Some(vname.clone());
                notes.push(n);
            }
            n_root += one.root_docs;
            if one.generated_at > synced {
                synced = one.generated_at;
            }
        }

        docs.sort_by(|a, b| b.modified_ts.total_cmp(&a.modified_ts));
        notes.sort_by(|a, b| b.modified_ts.total_cmp(&a.modified_ts));

        let payload = json!({
            "ok": true,
            "目录": dirs,
            "文档": docs,
            "附件": [],
            "随手记": notes,
            "根文档": n_root,
            "总数": docs.len(),
            "生成时间": synced,
            "笔记本": entries,
        });
        let serialized = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string());
        let mut tc = self.tree_cache.lock().unwrap_or_else(|e| e.into_inner());
        tc.merged_key = Some(tv_key);
        tc.merged_json = Some(serialized.clone());
        serialized
    }

    /// 生成单本地图（32 槽 LRU 缓存，按 `db_key` 校验失效）。
    pub fn map_payload(
        &self,
        v: &Vault,
        sub: &str,
        per: usize,
        depth: usize,
        budget: usize,
        lang: Lang,
    ) -> Result<MapResult, Value> {
        let sub_norm = sub.trim().trim_matches('/').to_string();
        let multi = self.registry.is_multi();
        let dkey = db_key_of(&v.db_path());
        let ck = MapCacheKey {
            vid: v.vid.clone(),
            sub_norm: sub_norm.clone(),
            per,
            depth,
            budget,
            multi,
        };

        {
            let mut cache = self.map_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(hit) = cache.get(&ck, &dkey) {
                return Ok(hit);
            }
        }

        let con = match core_index::connect_ro(v) {
            Ok(c) => c,
            Err(e) => {
                let es = e.to_string();
                return Err(bad_json(&tf(
                    lang,
                    "fulltext.db 读不了：{e}（跑一次重扫）",
                    &[("e", &es)],
                )));
            }
        };
        let mut rows = match map_rows(&con, &sub_norm) {
            Ok(r) => r,
            Err(e) => {
                let es = e.to_string();
                return Err(bad_json(&tf(
                    lang,
                    "fulltext.db 读不了：{e}（跑一次重扫）",
                    &[("e", &es)],
                )));
            }
        };
        drop(con);

        let (root_name, sub_for_text) = if multi {
            let vname = v.name();
            for r in &mut rows {
                r.path = self.registry.out_path(v, &r.path);
            }
            let s = if sub_norm.is_empty() {
                String::new()
            } else {
                self.registry.out_path(v, &sub_norm)
            };
            (vname, s)
        } else {
            let rr = v.real_root();
            let rname = rr
                .file_name()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| rr.to_string_lossy().into_owned());
            (rname, sub_norm)
        };

        let result = map_text(&rows, &root_name, &sub_for_text, per, depth, budget);
        self.map_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(ck, dkey, result.clone());
        Ok(result)
    }

    // ── 个人资料（support_dir/profile.json & avatar.img） ─────────────

    pub fn profile_path(&self) -> PathBuf {
        self.support_dir.join(PROFILE_JSON)
    }

    pub fn avatar_path(&self) -> PathBuf {
        self.support_dir.join(AVATAR_FILE)
    }

    pub fn profile_read(&self) -> Map<String, Value> {
        let Ok(raw) = fs::read_to_string(self.profile_path()) else {
            return Map::new();
        };
        match serde_json::from_str::<Value>(&raw) {
            Ok(Value::Object(m)) => m,
            _ => Map::new(),
        }
    }

    pub fn profile_view_json(&self) -> Value {
        let p = self.profile_read();
        let mut kind = p
            .get("头像类型")
            .and_then(Value::as_str)
            .filter(|k| avatar_ctype(k).is_some())
            .unwrap_or("")
            .to_string();
        let mut ver = 0i64;
        if !kind.is_empty() {
            match fs::metadata(self.avatar_path()) {
                Ok(m) => {
                    ver = m.mtime();
                }
                Err(_) => {
                    kind.clear();
                }
            }
        }
        let name = p
            .get("名字")
            .and_then(Value::as_str)
            .map(|s| clean_name(s, NAME_MAX))
            .unwrap_or_default();
        let greet = p.get("问候").map_or(true, |v| crate::security::json_truthy(Some(v)));
        let updated = p
            .get("更新于")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        json!({
            "ok": true,
            "名字": name,
            "默认名字": default_account_name(),
            "头像": !kind.is_empty(),
            "头像版本": ver,
            "问候": greet,
            "更新于": updated,
        })
    }

    pub fn display_name(&self) -> String {
        let p = self.profile_view_json();
        let name = p.get("名字").and_then(Value::as_str).unwrap_or("");
        if !name.is_empty() {
            name.to_string()
        } else {
            p.get("默认名字")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        }
    }

    pub fn avatar_bytes(&self) -> Option<(Vec<u8>, &'static str)> {
        let p = self.profile_read();
        let kind = p.get("头像类型").and_then(Value::as_str)?;
        let ctype = avatar_ctype(kind)?;
        let bytes = core_fs::read_regular_bytes(&self.avatar_path()).ok()?;
        Some((bytes, ctype))
    }

    // ── 接入向导（/__agent_setup） ───────────────────────────────────

    pub fn agent_dir(&self) -> PathBuf {
        self.resources_dir.join("agent")
    }

    pub fn amnote_bin_path(&self) -> PathBuf {
        self.resources_dir.join("amnote")
    }

    pub fn cli_link_path(&self) -> PathBuf {
        self.home_dir.join(".local").join("bin").join("amnote")
    }

    pub fn skill_file_path(&self) -> PathBuf {
        self.home_dir
            .join(".claude")
            .join("skills")
            .join("amnote")
            .join("SKILL.md")
    }

    pub fn agent_setup_view_json(&self, v: Option<&Vault>) -> Value {
        let main_opt = self.registry.main_vault();
        let target_v = v.or(main_opt.as_deref());
        let bin = self.amnote_bin_path();
        let bin_str = bin.to_string_lossy().into_owned();
        let link = self.cli_link_path();
        let link_str = link.to_string_lossy().into_owned();

        let linked = fs::symlink_metadata(&link)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
            && match (realpath_lex(&link), realpath_lex(&bin)) {
                (Ok(a), Ok(b)) => a == b,
                _ => false,
            };

        let multi = self.registry.is_multi();
        let make_row = |fname: &str, vault: &Vault| -> Value {
            let p = vault.root().join(fname);
            let exists = fs::symlink_metadata(&p).is_ok();
            let mut m = Map::new();
            m.insert("路径".to_string(), Value::String(p.to_string_lossy().into_owned()));
            m.insert("已存在".to_string(), Value::Bool(exists));
            if multi {
                m.insert("本".to_string(), Value::String(vault.name()));
            }
            Value::Object(m)
        };

        let (agents, maps) = if multi {
            let all = self.registry.all();
            (
                Value::Array(all.iter().map(|one| make_row(AGENTS_FILE, one)).collect()),
                Value::Array(all.iter().map(|one| make_row(MAP_FILE, one)).collect()),
            )
        } else if let Some(one) = target_v {
            (make_row(AGENTS_FILE, one), make_row(MAP_FILE, one))
        } else {
            (
                json!({"路径": "", "已存在": false}),
                json!({"路径": "", "已存在": false}),
            )
        };

        let skill_dest = self.skill_file_path();
        let skill_tpl = self.agent_dir().join("SKILL.md");
        let bin_json = serde_json::to_string(&bin_str).unwrap_or_else(|_| "\"\"".to_string());

        json!({
            "ok": true,
            "命令行": {
                "路径": bin_str,
                "链接路径": link_str,
                "已链接": linked,
            },
            "skill": {
                "路径": skill_dest.to_string_lossy(),
                "已安装": skill_dest.is_file(),
                "版本": skill_version(&skill_dest),
                "最新": skill_version(&skill_tpl),
            },
            "agents_md": agents,
            "地图文件": maps,
            "mcp命令": format!("claude mcp add amnote -- {} mcp", shell_quote(&bin_str)),
            "codex配置": format!("[mcp_servers.amnote]\ncommand = {bin_json}\nargs = [\"mcp\"]\n"),
        })
    }
}

pub fn avatar_ctype(kind: &str) -> Option<&'static str> {
    match kind {
        "png" => Some("image/png"),
        "jpg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

pub fn skill_version(path: &Path) -> u32 {
    let Ok(raw) = fs::read_to_string(path) else {
        return 0;
    };
    let head: String = raw
        .lines()
        .take(SKILL_MARK_LINES)
        .collect::<Vec<_>>()
        .join("\n");
    skill_ver_re()
        .captures(&head)
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse::<u32>().ok())
        .unwrap_or(0)
}

/// 通过线程安全的 `libc::getpwuid_r` 查询当前 UID 账户名（遇 `ERANGE` 自动扩容重试），
/// 优先取 `pw_gecos` 逗号前一段，回退 `pw_name` 或环境变量 `USER`。
fn resolve_default_account_name() -> String {
    const MIN_BUF: usize = 1024;
    const MAX_BUF: usize = 1024 * 1024;
    const MAX_EINTR: usize = 8;

    let uid = unsafe { libc::getuid() };
    let sys_hint = unsafe { libc::sysconf(libc::_SC_GETPW_R_SIZE_MAX) };
    let mut buf_len = if sys_hint > 0 {
        (sys_hint as usize).clamp(MIN_BUF, MAX_BUF)
    } else {
        MIN_BUF
    };

    let mut eintr_count = 0usize;
    loop {
        let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let mut buf = vec![0u8; buf_len];

        let rc = unsafe {
            libc::getpwuid_r(
                uid,
                &mut pwd,
                buf.as_mut_ptr().cast::<libc::c_char>(),
                buf.len(),
                &mut result,
            )
        };

        if rc == libc::ERANGE {
            if buf_len >= MAX_BUF {
                break;
            }
            buf_len = (buf_len.saturating_mul(2)).min(MAX_BUF);
            continue;
        }
        if rc == libc::EINTR {
            eintr_count += 1;
            if eintr_count >= MAX_EINTR {
                break;
            }
            continue;
        }
        if rc == 0 && !result.is_null() {
            if !pwd.pw_gecos.is_null() {
                let gecos = unsafe { std::ffi::CStr::from_ptr(pwd.pw_gecos) }
                    .to_string_lossy()
                    .into_owned();
                let first = gecos.split(',').next().unwrap_or("").trim().to_string();
                if !first.is_empty() {
                    return first;
                }
            }
            if !pwd.pw_name.is_null() {
                let uname = unsafe { std::ffi::CStr::from_ptr(pwd.pw_name) }
                    .to_string_lossy()
                    .trim()
                    .to_string();
                if !uname.is_empty() {
                    return uname;
                }
            }
        }
        break;
    }

    std::env::var("USER").unwrap_or_default()
}

/// 获取本机账户全名（优先 `pw_gecos` 逗号前一段，回退短用户名或 `USER`；进程内 `OnceLock` 缓存，线程安全）。
pub fn default_account_name() -> String {
    static ACCOUNT_NAME: OnceLock<String> = OnceLock::new();
    ACCOUNT_NAME.get_or_init(resolve_default_account_name).clone()
}

/// 原子写普通文件（线程/调用唯一临时名 + `O_CREAT|O_EXCL|O_NOFOLLOW` + `rename`）。
pub fn atomic_write_file(path: &Path, data: &[u8], mode: libc::mode_t) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let suffix = format!(".{}.{}.tmp", std::process::id(), gen_hex_token(4));
    let mut tmp_os = path.as_os_str().to_os_string();
    tmp_os.push(suffix);
    let tmp = PathBuf::from(tmp_os);

    let c_tmp = std::ffi::CString::new(tmp.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL in path"))?;
    let c_dst = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL in path"))?;

    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let fd = unsafe { libc::open(c_tmp.as_ptr(), flags, mode as libc::c_uint) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if mode == 0o600 {
        let _ = unsafe { libc::fchmod(fd, 0o600) };
    }
    let mut f = unsafe { fs::File::from_raw_fd(fd) };
    let write_res = f.write_all(data).and_then(|_| f.flush());
    drop(f);

    if let Err(e) = write_res {
        unsafe {
            libc::unlink(c_tmp.as_ptr());
        }
        return Err(e);
    }

    let rrc = unsafe { libc::rename(c_tmp.as_ptr(), c_dst.as_ptr()) };
    if rrc < 0 {
        let e = std::io::Error::last_os_error();
        unsafe {
            libc::unlink(c_tmp.as_ptr());
        }
        return Err(e);
    }
    Ok(())
}

fn run_sync_with_retries(state: &Arc<AppState>, vault: &Arc<Vault>) {
    let waits: [Option<std::time::Duration>; 4] = [
        Some(SYNC_RETRY_WAITS[0]),
        Some(SYNC_RETRY_WAITS[1]),
        Some(SYNC_RETRY_WAITS[2]),
        None,
    ];
    for wait in waits {
        match sync_vault(vault) {
            Ok(_) => break,
            Err(_) => {
                if wait.is_none() || !vault.is_online() {
                    break;
                }
                vault.mark_running(true);
                if let Some(d) = wait {
                    std::thread::sleep(d);
                }
            }
        }
    }
    state.bump_sync_rounds();
    state.invalidate_vault_caches(&vault.vid);
    if !vault.sync_state().sync_active {
        vault.mark_running(false);
    }
}

fn read_agent_marks_from_journal(jp: &Path, now: f64) -> (HashMap<String, String>, f64) {
    let Ok(mut f) = open_regular_read(jp) else {
        return (HashMap::new(), f64::INFINITY);
    };
    let Ok(size) = f.seek(SeekFrom::End(0)) else {
        return (HashMap::new(), f64::INFINITY);
    };
    if size == 0 {
        return (HashMap::new(), f64::INFINITY);
    }
    let back = size.min(JOURNAL_TAIL_BYTES);
    if f.seek(SeekFrom::Start(size - back)).is_err() {
        return (HashMap::new(), f64::INFINITY);
    }
    let mut blob = vec![0u8; back as usize];
    if f.read_exact(&mut blob).is_err() {
        return (HashMap::new(), f64::INFINITY);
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

    let mut out = HashMap::new();
    let mut earliest_expire = f64::INFINITY;
    for (p, e) in last {
        if e.get("来源").and_then(Value::as_str) != Some(SRC_AGENT) {
            continue;
        }
        let who = clean_name(e.get("代理").and_then(Value::as_str).unwrap_or(""), NAME_MAX);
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
            let exp = at + AGENT_MARK_TTL_SECS;
            if exp < earliest_expire {
                earliest_expire = exp;
            }
        }
    }
    (out, earliest_expire)
}
