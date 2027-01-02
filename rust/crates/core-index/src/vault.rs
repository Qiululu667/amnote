//! 多笔记本 `Vault` 与 `VaultRegistry`（`notebooks.json` 持久化、离线探活、路径解析、门户写入/搬动活表）。

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::FromRawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::Local;
use core_fs::{fold, nfc, realpath_lex, SRC_AGENT, SRC_EXTERNAL, SRC_PORTAL};
use core_i18n::{t, tf, Lang, Msg};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::{Config, ConfigCache, Rules};

/// 八色盘键名（与 `portal_server.NB_COLORS` 顺序一致）。
pub const NB_COLORS: [&str; 8] = [
    "blue", "teal", "green", "gold", "orange", "rose", "plum", "slate",
];

/// 笔记本名字硬上限（按字符数）。
pub const NB_NAME_MAX: usize = 40;

/// `notebooks.json` 格式版本。
pub const NB_VERSION: u32 = 1;

/// 指纹 crc32 汇总掩码（48 位，与 `fulltext.FP_MASK` / `portal_server.FP_MASK` 一致）。
pub const FP_MASK: u64 = (1u64 << 48) - 1;

/// 指纹尾巴档数（折进 `fp_mtime` 微秒位，与 `portal_server.FP_TAIL` 一致）。
pub const FP_TAIL: u64 = 9973;

/// 门户写入活表窗口（秒）。
pub const PW_WINDOW_SECS: f64 = 120.0;

/// 门户写入活表最大跟踪文件数。
pub const PW_FILES_MAX: usize = 500;

/// 门户搬动活表窗口（秒）。
pub const PM_WINDOW_SECS: f64 = 300.0;

static TOKEN_COUNTER: AtomicU64 = AtomicU64::new(1);

/// 磁盘扫描指纹（兼容 `fulltext.scan_files_and_fp` 与 `portal_server.cached_fingerprint` 口径）。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Fingerprint {
    /// 收录范围内的普通文件总数。
    #[serde(rename = "文件数")]
    pub count: usize,
    /// 原始最新文件 mtime（精确到 0.1 秒）。
    #[serde(rename = "原始最新改动", skip_serializing)]
    pub latest_mtime: f64,
    /// 折入 `FP_MASK` / `FP_TAIL` 微秒尾巴后的对外指纹 mtime（`/__pulse` 的 `最新改动`）。
    #[serde(rename = "最新改动")]
    pub fp_mtime: f64,
    /// 各文件 `(full_path, mtime_ns, size)` crc32 累加值按 `FP_MASK` 截断。
    #[serde(rename = "汇总", skip_serializing)]
    pub hash_acc: u64,
}

impl Fingerprint {
    pub fn empty() -> Self {
        Self {
            count: 0,
            latest_mtime: 0.0,
            fp_mtime: 0.0,
            hash_acc: 0,
        }
    }

    pub fn from_parts(count: usize, newest_mtime: f64, raw_acc: u64) -> Self {
        let latest_mtime = (newest_mtime * 10.0).round() / 10.0;
        let hash_acc = raw_acc & FP_MASK;
        let fp_mtime = latest_mtime + ((hash_acc % FP_TAIL) as f64) / 1_000_000.0;
        Self {
            count,
            latest_mtime,
            fp_mtime,
            hash_acc,
        }
    }

    /// 供 `/__pulse` 直接序列化的精简 JSON（严格仅含 `文件数` 与 `最新改动` 两键）。
    pub fn to_pulse_json(&self) -> Value {
        serde_json::json!({
            "文件数": self.count,
            "最新改动": self.fp_mtime,
        })
    }

    /// 精确比对两份指纹是否一致（文件数、最新 mtime 位、以及 crc32 汇总均相等）。
    pub fn same_as(&self, other: &Self) -> bool {
        self.count == other.count
            && self.latest_mtime.to_bits() == other.latest_mtime.to_bits()
            && self.hash_acc == other.hash_acc
    }
}

/// 标识一份物理 SQLite 数据库文件（`(db_path, st_dev, st_ino)`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbFileId {
    pub path: PathBuf,
    pub dev: u64,
    pub ino: u64,
}

/// 单本同步运行状态。
#[derive(Debug, Clone, Default)]
pub struct VaultSyncState {
    /// 是否对外呈现「同步中 / 扫描中」（包括添加后即将启动的瞬间）。
    pub running: bool,
    /// 当前是否真有 `sync_vault` 正在持锁执行。
    pub sync_active: bool,
    /// 执行期间收到新的同步请求，本趟结束后需自动补跑一轮。
    pub rerun_pending: bool,
    /// 上一趟同步失败时的错误说明（空串表示正常）。
    pub last_error: String,
}

/// 单本自适应指纹缓存项。
#[derive(Debug, Clone)]
pub struct CachedFingerprint {
    pub fp: Fingerprint,
    pub cached_at: Instant,
    pub duration_secs: f64,
}

/// 笔记本可变元信息与衍生路径快照。
#[derive(Debug, Clone)]
pub struct VaultPaths {
    pub name: String,
    pub root: PathBuf,
    pub real_root: PathBuf,
    pub color: String,
    pub config_path: PathBuf,
    pub db_path: PathBuf,
    pub journal_path: PathBuf,
    pub backup_dir: PathBuf,
}

/// 单个笔记本上下文（线程安全，以 `Arc<Vault>` 在同步、查询与 FSEvents 监听之间共享）。
pub struct Vault {
    pub vid: String,
    pub added: String,
    pub readonly: bool,
    info: RwLock<VaultPaths>,
    online: AtomicBool,
    watcher_active: AtomicBool,
    sync_gen: AtomicU64,
    tree_version: AtomicU64,
    pub(crate) sync_lock: Mutex<()>,
    pub(crate) state_lock: Mutex<VaultSyncState>,
    pub(crate) fp_lock: Mutex<()>,
    pub(crate) fp_cache: Mutex<Option<CachedFingerprint>>,
    pub(crate) last_synced_fp: Mutex<Option<Fingerprint>>,
    pub(crate) schema_lock: Mutex<()>,
    pub(crate) schema_ready: Mutex<Option<DbFileId>>,
    pub(crate) rules_cache: Mutex<ConfigCache>,
    pub(crate) unread: Mutex<Option<HashMap<String, (u32, f64)>>>,
    portal_writes: Mutex<HashMap<String, Vec<(f64, String)>>>,
    portal_moves: Mutex<HashMap<String, (f64, String)>>,
}

impl std::fmt::Debug for Vault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let p = self.paths();
        f.debug_struct("Vault")
            .field("vid", &self.vid)
            .field("name", &p.name)
            .field("root", &p.root)
            .field("color", &p.color)
            .field("readonly", &self.readonly)
            .field("online", &self.is_online())
            .field("watcher_active", &self.is_watcher_active())
            .finish()
    }
}

impl Vault {
    /// 创建一个新的 `Vault` 实例。
    pub fn new(
        vid: impl Into<String>,
        root: impl AsRef<Path>,
        name: impl Into<String>,
        color: impl Into<String>,
        added: impl Into<String>,
        readonly: bool,
        online: Option<bool>,
    ) -> Self {
        let vid_s = vid.into();
        let vid = if vid_s.is_empty() {
            secrets_token()
        } else {
            vid_s
        };
        let added_s = added.into();
        let added = if added_s.is_empty() {
            now_iso_str()
        } else {
            added_s
        };
        let abs_root = normalize_abs_path(root.as_ref());
        let is_online = online.unwrap_or_else(|| abs_root.is_dir());
        let paths = build_vault_paths(&abs_root, &name.into(), &color.into());
        Self {
            vid,
            added,
            readonly,
            info: RwLock::new(paths),
            online: AtomicBool::new(is_online),
            watcher_active: AtomicBool::new(false),
            sync_gen: AtomicU64::new(0),
            tree_version: AtomicU64::new(0),
            sync_lock: Mutex::new(()),
            state_lock: Mutex::new(VaultSyncState::default()),
            fp_lock: Mutex::new(()),
            fp_cache: Mutex::new(None),
            last_synced_fp: Mutex::new(None),
            schema_lock: Mutex::new(()),
            schema_ready: Mutex::new(None),
            rules_cache: Mutex::new(ConfigCache::new()),
            unread: Mutex::new(None),
            portal_writes: Mutex::new(HashMap::new()),
            portal_moves: Mutex::new(HashMap::new()),
        }
    }

    /// 取出路径与元信息快照。
    pub fn paths(&self) -> VaultPaths {
        self.info.read().unwrap().clone()
    }

    pub fn name(&self) -> String {
        self.info.read().unwrap().name.clone()
    }

    pub fn root(&self) -> PathBuf {
        self.info.read().unwrap().root.clone()
    }

    pub fn real_root(&self) -> PathBuf {
        self.info.read().unwrap().real_root.clone()
    }

    pub fn color(&self) -> String {
        self.info.read().unwrap().color.clone()
    }

    pub fn config_path(&self) -> PathBuf {
        self.info.read().unwrap().config_path.clone()
    }

    pub fn db_path(&self) -> PathBuf {
        self.info.read().unwrap().db_path.clone()
    }

    pub fn journal_path(&self) -> PathBuf {
        self.info.read().unwrap().journal_path.clone()
    }

    pub fn backup_dir(&self) -> PathBuf {
        self.info.read().unwrap().backup_dir.clone()
    }

    pub fn is_online(&self) -> bool {
        self.online.load(Ordering::Acquire)
    }

    pub fn set_online(&self, val: bool) {
        self.online.store(val, Ordering::Release);
    }

    /// 当前笔记本是否已成功挂载实时文件监听（FSEvents）。
    pub fn is_watcher_active(&self) -> bool {
        self.watcher_active.load(Ordering::Acquire)
    }

    /// 更新当前笔记本实时监听挂载状态。
    pub fn set_watcher_active(&self, active: bool) {
        self.watcher_active.store(active, Ordering::Release);
    }

    pub fn set_name(&self, new_name: impl Into<String>) {
        self.info.write().unwrap().name = new_name.into();
    }

    pub fn set_color(&self, new_color: impl Into<String>) {
        self.info.write().unwrap().color = new_color.into();
    }

    pub fn sync_gen(&self) -> u64 {
        self.sync_gen.load(Ordering::Acquire)
    }

    pub fn bump_sync_gen(&self) -> u64 {
        self.sync_gen.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub fn tree_version(&self) -> u64 {
        self.tree_version.load(Ordering::Acquire)
    }

    pub fn set_tree_version(&self, v: u64) {
        self.tree_version.store(v, Ordering::Release);
    }

    pub fn sync_state(&self) -> VaultSyncState {
        self.state_lock.lock().unwrap().clone()
    }

    pub fn mark_running(&self, running: bool) {
        self.state_lock.lock().unwrap().running = running;
    }

    pub fn last_synced_fp(&self) -> Option<Fingerprint> {
        *self.last_synced_fp.lock().unwrap()
    }

    pub fn set_last_synced_fp(&self, fp: Option<Fingerprint>) {
        *self.last_synced_fp.lock().unwrap() = fp;
    }

    /// 使指纹缓存失效（FSEvents 感知改动、写入或重定位后调用）。
    pub fn invalidate_fp_cache(&self) {
        *self.fp_cache.lock().unwrap() = None;
    }

    /// 使规则缓存失效（改写 `config.json` 后调用）。
    pub fn invalidate_rules_cache(&self) {
        self.rules_cache.lock().unwrap().invalidate();
    }

    /// 读取缓存的配置。
    pub fn config(&self) -> Config {
        let cfg_path = self.config_path();
        self.rules_cache.lock().unwrap().get_config(&cfg_path)
    }

    /// 读取缓存的跳过/噪声规则。
    pub fn rules(&self) -> Rules {
        let cfg_path = self.config_path();
        self.rules_cache.lock().unwrap().get_rules(&cfg_path)
    }

    /// 库内相对路径拼成磁盘绝对路径。
    pub fn full_path(&self, rel: &str) -> PathBuf {
        let mut p = self.root();
        for seg in rel.split('/') {
            if !seg.is_empty() {
                p.push(seg);
            }
        }
        p
    }

    /// 创建 `.amnote/` 与 `.amnote/backups/`；只读本绝不创建任何目录。
    pub fn ensure_dirs(&self) -> io::Result<()> {
        if self.readonly {
            return Ok(());
        }
        let paths = self.paths();
        if let Some(amdir) = paths.config_path.parent() {
            fs::create_dir_all(amdir)?;
        }
        fs::create_dir_all(&paths.backup_dir)?;
        Ok(())
    }

    /// 重新指向新的库根（与正在进行的同步互斥，最多等待 `wait`）。
    pub fn point_at(&self, new_root: impl AsRef<Path>, new_name: &str, wait: Duration) {
        let deadline = Instant::now() + wait;
        let _guard = loop {
            match self.sync_lock.try_lock() {
                Ok(g) => break Some(g),
                Err(_) if Instant::now() >= deadline => break None,
                Err(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        };

        let abs_root = normalize_abs_path(new_root.as_ref());
        let old_color = self.color();
        let effective_name = if new_name.is_empty() {
            self.name()
        } else {
            new_name.to_string()
        };
        let next_paths = build_vault_paths(&abs_root, &effective_name, &old_color);
        *self.info.write().unwrap() = next_paths;
        self.rules_cache.lock().unwrap().invalidate();
        *self.schema_ready.lock().unwrap() = None;
        *self.last_synced_fp.lock().unwrap() = None;
        *self.fp_cache.lock().unwrap() = None;
        *self.unread.lock().unwrap() = None;
        self.set_watcher_active(false);
        self.bump_sync_gen();
    }

    // ── 门户写入活表（区分门户 / Agent / 外部） ────────────────────

    /// 记录一笔门户写入（落盘前调用）。
    pub fn note_portal_write(&self, rel: &str, agent: Option<&str>) {
        if rel.is_empty() {
            return;
        }
        let now = now_unix_secs();
        let who = agent.unwrap_or("").trim().to_string();
        let mut map = self.portal_writes.lock().unwrap();
        map.entry(rel.to_string()).or_default().push((now, who));
        prune_portal_writes(&mut map, now);
        if map.len() > PW_FILES_MAX {
            let excess = map.len() - PW_FILES_MAX;
            let mut by_oldest: Vec<(String, f64)> = map
                .iter()
                .map(|(k, v)| (k.clone(), v.iter().map(|x| x.0).fold(f64::INFINITY, f64::min)))
                .collect();
            by_oldest.sort_by(|a, b| a.1.total_cmp(&b.1));
            for (k, _) in by_oldest.into_iter().take(excess) {
                map.remove(&k);
            }
        }
    }

    /// 认领并消费一笔门户写入（按离 `mtime` 最近匹配）。
    /// 返回 `(认领到没有, 代理署名)`。
    pub fn take_portal_write(&self, rel: &str, mtime: f64) -> (bool, String) {
        self.take_portal_write_with_window(rel, mtime, PW_WINDOW_SECS)
    }

    pub fn take_portal_write_with_window(
        &self,
        rel: &str,
        mtime: f64,
        window: f64,
    ) -> (bool, String) {
        let now = now_unix_secs();
        let mut map = self.portal_writes.lock().unwrap();
        prune_portal_writes(&mut map, now);
        let Some(lst) = map.get_mut(rel) else {
            return (false, String::new());
        };
        if lst.is_empty() {
            map.remove(rel);
            return (false, String::new());
        }
        let mut best_idx = 0usize;
        let mut best_diff = (mtime - lst[0].0).abs();
        for (i, item) in lst.iter().enumerate().skip(1) {
            let diff = (mtime - item.0).abs();
            if diff < best_diff {
                best_diff = diff;
                best_idx = i;
            }
        }
        if best_diff >= window {
            return (false, String::new());
        }
        let who = lst.remove(best_idx).1;
        if lst.is_empty() {
            map.remove(rel);
        }
        (true, who)
    }

    // ── 门户搬动活表（/__trash 与 /__untrash） ──────────────────────

    /// 记录一笔门户搬动（不比 mtime，只看窗口内记过没有）。
    pub fn note_portal_move(&self, rel: &str, agent: Option<&str>) {
        if rel.is_empty() {
            return;
        }
        let now = now_unix_secs();
        let who = agent.unwrap_or("").trim().to_string();
        let mut map = self.portal_moves.lock().unwrap();
        map.insert(rel.to_string(), (now, who));
        map.retain(|_, (ts, _)| now - *ts < PM_WINDOW_SECS);
    }

    /// 认领并消费一笔门户搬动。返回 `(认领到没有, 代理署名)`。
    pub fn take_portal_move(&self, rel: &str) -> (bool, String) {
        self.take_portal_move_with_window(rel, PM_WINDOW_SECS)
    }

    pub fn take_portal_move_with_window(&self, rel: &str, window: f64) -> (bool, String) {
        let now = now_unix_secs();
        let mut map = self.portal_moves.lock().unwrap();
        map.retain(|_, (ts, _)| now - *ts < PM_WINDOW_SECS);
        let Some((ts, who)) = map.remove(rel) else {
            return (false, String::new());
        };
        if now - ts < window {
            (true, who)
        } else {
            (false, String::new())
        }
    }

    /// 将 `(认领到没有, 代理署名)` 转为 `(来源, 代理署名)`。
    pub fn classify_claim(claim: (bool, String)) -> (&'static str, String) {
        let (got, agent) = claim;
        if !got {
            (SRC_EXTERNAL, String::new())
        } else if agent.is_empty() {
            (SRC_PORTAL, String::new())
        } else {
            (SRC_AGENT, agent)
        }
    }
}

/// 函数式门户写入登记（等价于 `vault.note_portal_write`）。
pub fn note_portal_write(vault: &Vault, rel: &str, agent: Option<&str>) {
    vault.note_portal_write(rel, agent);
}

/// 函数式门户写入认领（等价于 `vault.take_portal_write`）。
pub fn take_portal_write(vault: &Vault, rel: &str, mtime: f64) -> (bool, String) {
    vault.take_portal_write(rel, mtime)
}

/// 函数式门户搬动登记（等价于 `vault.note_portal_move`）。
pub fn note_portal_move(vault: &Vault, rel: &str, agent: Option<&str>) {
    vault.note_portal_move(rel, agent);
}

/// 函数式门户搬动认领（等价于 `vault.take_portal_move`）。
pub fn take_portal_move(vault: &Vault, rel: &str) -> (bool, String) {
    vault.take_portal_move(rel)
}

fn prune_portal_writes(map: &mut HashMap<String, Vec<(f64, String)>>, now: f64) {
    map.retain(|_, lst| {
        lst.retain(|(ts, _)| now - *ts < PW_WINDOW_SECS);
        !lst.is_empty()
    });
}

fn build_vault_paths(abs_root: &Path, name: &str, color: &str) -> VaultPaths {
    let real_root = realpath_lex(abs_root).unwrap_or_else(|_| abs_root.to_path_buf());
    let amdir = abs_root.join(".amnote");
    let display_name = if !name.is_empty() {
        name.to_string()
    } else {
        abs_root
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .map(nfc)
            .unwrap_or_else(|| abs_root.to_string_lossy().into_owned())
    };
    VaultPaths {
        name: display_name,
        root: abs_root.to_path_buf(),
        real_root,
        color: color.to_string(),
        config_path: amdir.join("config.json"),
        db_path: amdir.join("fulltext.db"),
        journal_path: amdir.join("changes.jsonl"),
        backup_dir: amdir.join("backups"),
    }
}

/// 生成 8 位十六进制随机内部 id（与 Python `secrets.token_hex(4)` 一致）。
pub fn secrets_token() -> String {
    let mut bytes = [0u8; 4];
    if let Ok(mut f) = File::open("/dev/urandom") {
        if f.read_exact(&mut bytes).is_ok() {
            return format!(
                "{:02x}{:02x}{:02x}{:02x}",
                bytes[0], bytes[1], bytes[2], bytes[3]
            );
        }
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let seq = TOKEN_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mixed = (nanos ^ (seq.wrapping_mul(0x9e37_79b9_7f4a_7c15))) as u32;
    format!("{mixed:08x}")
}

pub(crate) fn now_unix_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub(crate) fn now_iso_str() -> String {
    Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

/// 展开 `~` 并规范化为绝对路径（保留词法路径，不解末尾符号链接）。
pub fn normalize_abs_path(raw: &Path) -> PathBuf {
    let s = raw.to_string_lossy();
    let expanded = if s == "~" {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("~"))
    } else if let Some(rest) = s.strip_prefix("~/") {
        std::env::var_os("HOME")
            .map(|h| PathBuf::from(h).join(rest))
            .unwrap_or_else(|| raw.to_path_buf())
    } else {
        raw.to_path_buf()
    };

    let joined = if expanded.is_absolute() {
        expanded
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(expanded)
    };

    let mut out = PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(seg) => out.push(seg),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from("/")
    } else {
        out
    }
}

// ── notebooks.json 持久化结构与多本注册表 ────────────────────────

/// `notebooks.json` 单条笔记本记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotebookRecord {
    pub id: String,
    #[serde(rename = "名字")]
    pub name: String,
    #[serde(rename = "路径")]
    pub path: String,
    #[serde(rename = "颜色")]
    pub color: String,
    #[serde(rename = "加入", default)]
    pub added: String,
}

/// `notebooks.json` 整体结构。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotebooksFile {
    #[serde(rename = "版本")]
    pub version: u32,
    #[serde(rename = "笔记本")]
    pub notebooks: Vec<NotebookRecord>,
    #[serde(rename = "默认", default)]
    pub default_id: String,
}

#[derive(Debug)]
struct RegistryInner {
    vaults: Vec<Arc<Vault>>,
    default_vid: String,
    notebooks_file: Option<PathBuf>,
    support_dir: Option<PathBuf>,
}

/// 多笔记本注册表（同时支撑单库零前缀与多本 `本名/路径` 路由）。
pub struct VaultRegistry {
    inner: RwLock<RegistryInner>,
}

impl VaultRegistry {
    /// 创建空注册表（`notebooks_file = None` 时仅在内存中生效，不落盘）。
    pub fn new(support_dir: Option<PathBuf>, notebooks_file: Option<PathBuf>) -> Self {
        Self {
            inner: RwLock::new(RegistryInner {
                vaults: Vec::new(),
                default_vid: String::new(),
                notebooks_file,
                support_dir: support_dir.map(|p| normalize_abs_path(&p)),
            }),
        }
    }

    /// 快捷创建单库注册表（单库模式，零前缀）。
    pub fn single(root: impl AsRef<Path>, readonly: bool, lang: Lang) -> Result<Self, Msg> {
        let abs = normalize_abs_path(root.as_ref());
        if !abs.is_dir() {
            let p = abs.to_string_lossy().into_owned();
            return Err(tf(lang, "找不到这个文件夹：{p}", &[("p", &p)]));
        }
        let reg = Self::new(None, None);
        let v = Arc::new(Vault::new(
            secrets_token(),
            &abs,
            "",
            NB_COLORS[0],
            now_iso_str(),
            readonly,
            Some(true),
        ));
        if !readonly {
            let _ = v.ensure_dirs();
        }
        reg.inner.write().unwrap().vaults.push(v);
        Ok(reg)
    }

    /// 按启动参数加载 `notebooks.json` 并与 `--root` 列表取并集（对应 `portal_server.boot_vaults`）。
    pub fn boot(
        roots: &[PathBuf],
        support_dir: Option<PathBuf>,
        notebooks_file: Option<PathBuf>,
        readonly: bool,
        lang: Lang,
    ) -> Result<Self, Msg> {
        let reg = Self::new(support_dir, notebooks_file.clone());
        let (entries, dflt) = match &notebooks_file {
            Some(p) => Self::load_notebooks_file(p),
            None => (Vec::new(), String::new()),
        };

        {
            let mut inner = reg.inner.write().unwrap();

            for e in entries {
                let p = normalize_abs_path(Path::new(nfc(&e.path).trim()));
                let real = realpath_lex(&p).unwrap_or_else(|_| p.clone());
                if check_conflict_locked(&inner, &real, None, lang).is_err() {
                    continue;
                }
                let color = if NB_COLORS.contains(&e.color.as_str()) {
                    e.color.clone()
                } else {
                    pick_color_locked(&inner).to_string()
                };
                let online = p.is_dir();
                let v = Arc::new(Vault::new(
                    e.id,
                    &p,
                    "",
                    color,
                    e.added,
                    readonly,
                    Some(online),
                ));
                let name = match check_name_locked(&inner, &e.name, None, lang) {
                    Ok(n) => n,
                    Err(_) => free_name_locked(&inner, &p),
                };
                v.set_name(name);
                if online && !readonly {
                    let _ = v.ensure_dirs();
                }
                inner.vaults.push(v);
            }

            let placeholder_real = inner
                .support_dir
                .as_ref()
                .map(|s| {
                    let w = s.join("Welcome");
                    realpath_lex(&w).unwrap_or(w)
                });

            for r in roots {
                let p = normalize_abs_path(Path::new(nfc(&r.to_string_lossy()).trim()));
                if !p.is_dir() && inner.notebooks_file.is_none() {
                    let ps = p.to_string_lossy().into_owned();
                    return Err(tf(lang, "找不到这个文件夹：{p}", &[("p", &ps)]));
                }
                let real = realpath_lex(&p).unwrap_or_else(|_| p.clone());
                if inner.vaults.iter().any(|v| v.real_root() == real) {
                    continue;
                }
                let conflict = check_conflict_locked(&inner, &real, None, lang);
                let allow_placeholder = inner.notebooks_file.is_none()
                    && placeholder_real.as_deref() == Some(real.as_path());
                if conflict.is_err() && !allow_placeholder {
                    continue;
                }
                let name = free_name_locked(&inner, &p);
                let color = pick_color_locked(&inner).to_string();
                let online = p.is_dir();
                let v = Arc::new(Vault::new(
                    secrets_token(),
                    &p,
                    name,
                    color,
                    now_iso_str(),
                    readonly,
                    Some(online),
                ));
                if online && !readonly {
                    let _ = v.ensure_dirs();
                }
                inner.vaults.push(v);
            }

            if inner.vaults.is_empty() {
                return Err(t(lang, "还没有添加任何笔记本"));
            }
            if inner.vaults.iter().any(|v| v.vid == dflt) {
                inner.default_vid = dflt;
            }
        }

        let _ = reg.save_notebooks_file();
        Ok(reg)
    }

    /// 读取 `notebooks.json`。不存在返回空；损坏则改名成 `.bad-<时间戳>` 留证再返回空。
    pub fn load_notebooks_file(path: &Path) -> (Vec<NotebookRecord>, String) {
        let content = match fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return (Vec::new(), String::new()),
            Err(_) => {
                backup_bad_notebooks_file(path);
                return (Vec::new(), String::new());
            }
        };
        let raw: Value = match serde_json::from_str::<Value>(&content) {
            Ok(v) if v.is_object() => v,
            _ => {
                backup_bad_notebooks_file(path);
                return (Vec::new(), String::new());
            }
        };
        let mut rows = Vec::new();
        if let Some(arr) = raw.get("笔记本").and_then(Value::as_array) {
            for item in arr {
                let Some(obj) = item.as_object() else {
                    continue;
                };
                let p = obj
                    .get("路径")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if p.is_empty() {
                    continue;
                }
                rows.push(NotebookRecord {
                    id: obj
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    name: obj
                        .get("名字")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    path: p.to_string(),
                    color: obj
                        .get("颜色")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    added: obj
                        .get("加入")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                });
            }
        }
        let default_id = raw
            .get("默认")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        (rows, default_id)
    }

    /// 原子保存 `notebooks.json`（`O_CREAT|O_EXCL|O_NOFOLLOW` + `0600` + `rename`）。
    /// 未配置 `notebooks_file` 时返回 `Ok(false)`。
    pub fn save_notebooks_file(&self) -> io::Result<bool> {
        let (path, payload) = {
            let inner = self.inner.read().unwrap();
            let Some(ref path) = inner.notebooks_file else {
                return Ok(false);
            };
            let dflt_id = inner
                .vaults
                .iter()
                .find(|v| v.vid == inner.default_vid)
                .or_else(|| inner.vaults.first())
                .map(|v| v.vid.clone())
                .unwrap_or_default();
            let file_obj = NotebooksFile {
                version: NB_VERSION,
                notebooks: inner
                    .vaults
                    .iter()
                    .map(|v| {
                        let p = v.paths();
                        NotebookRecord {
                            id: v.vid.clone(),
                            name: p.name,
                            path: p.root.to_string_lossy().into_owned(),
                            color: p.color,
                            added: v.added.clone(),
                        }
                    })
                    .collect(),
                default_id: dflt_id,
            };
            let blob = serde_json::to_vec_pretty(&file_obj)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            (path.clone(), blob)
        };

        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        atomic_write_0600(&path, &payload)?;
        Ok(true)
    }

    /// 是否多笔记本模式（>= 2 本）。
    pub fn is_multi(&self) -> bool {
        self.inner.read().unwrap().vaults.len() >= 2
    }

    /// 模式标识（`"单"` / `"多"`）。
    pub fn mode_str(&self) -> &'static str {
        if self.is_multi() { "多" } else { "单" }
    }

    pub fn is_persistent(&self) -> bool {
        self.inner.read().unwrap().notebooks_file.is_some()
    }

    pub fn len(&self) -> usize {
        self.inner.read().unwrap().vaults.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 返回按加入顺序排列的全部笔记本快照。
    pub fn all(&self) -> Vec<Arc<Vault>> {
        self.inner.read().unwrap().vaults.clone()
    }

    /// 返回当前全部在线笔记本。
    pub fn online(&self) -> Vec<Arc<Vault>> {
        self.inner
            .read()
            .unwrap()
            .vaults
            .iter()
            .filter(|v| v.is_online())
            .cloned()
            .collect()
    }

    /// 主笔记本（列表第一本）。
    pub fn main_vault(&self) -> Option<Arc<Vault>> {
        self.inner.read().unwrap().vaults.first().cloned()
    }

    /// 默认新建落点笔记本（未设或失效时回落主笔记本）。
    pub fn default_vault(&self) -> Option<Arc<Vault>> {
        let inner = self.inner.read().unwrap();
        inner
            .vaults
            .iter()
            .find(|v| v.vid == inner.default_vid)
            .or_else(|| inner.vaults.first())
            .cloned()
    }

    pub fn get_by_id(&self, vid: &str) -> Option<Arc<Vault>> {
        self.inner
            .read()
            .unwrap()
            .vaults
            .iter()
            .find(|v| v.vid == vid)
            .cloned()
    }

    /// 按名字查笔记本（NFC + 大小写不敏感）。
    pub fn get_by_name(&self, name: &str) -> Option<Arc<Vault>> {
        let key = fold(name);
        if key.is_empty() {
            return None;
        }
        self.inner
            .read()
            .unwrap()
            .vaults
            .iter()
            .find(|v| fold(&v.name()) == key)
            .cloned()
    }

    /// 新增一本笔记本（校验目录存在、无嵌套/重名冲突、分配空闲名与颜色、写回 `notebooks.json`）。
    pub fn add(
        &self,
        raw_path: &Path,
        custom_name: Option<&str>,
        lang: Lang,
    ) -> Result<Arc<Vault>, Msg> {
        let v = {
            let mut inner = self.inner.write().unwrap();
            let full = check_root_locked(&inner, raw_path, None, lang)?;
            let name = match custom_name {
                Some(n) if !n.trim().is_empty() => check_name_locked(&inner, n, None, lang)?,
                _ => free_name_locked(&inner, &full),
            };
            let color = pick_color_locked(&inner).to_string();
            let v = Arc::new(Vault::new(
                secrets_token(),
                &full,
                name,
                color,
                now_iso_str(),
                false,
                Some(true),
            ));
            let _ = v.ensure_dirs();
            inner.vaults.push(Arc::clone(&v));
            v
        };
        let _ = self.save_notebooks_file();
        Ok(v)
    }

    /// 改名，返回 `(旧名, 新名)`。
    pub fn rename(
        &self,
        vid: &str,
        new_name: &str,
        lang: Lang,
    ) -> Result<(String, String), Msg> {
        let res = {
            let inner = self.inner.write().unwrap();
            let Some(v) = inner.vaults.iter().find(|v| v.vid == vid) else {
                return Err(t(lang, "没有这个笔记本"));
            };
            let clean = check_name_locked(&inner, new_name, Some(vid), lang)?;
            let old = v.name();
            v.set_name(clean.clone());
            (old, clean)
        };
        let _ = self.save_notebooks_file();
        Ok(res)
    }

    /// 更换颜色（必须属于 `NB_COLORS`）。
    pub fn set_color(&self, vid: &str, color: &str, lang: Lang) -> Result<(), Msg> {
        let c = nfc(color).trim().to_string();
        if !NB_COLORS.contains(&c.as_str()) {
            return Err(t(lang, "不认识这个颜色"));
        }
        {
            let inner = self.inner.write().unwrap();
            let Some(v) = inner.vaults.iter().find(|v| v.vid == vid) else {
                return Err(t(lang, "没有这个笔记本"));
            };
            v.set_color(c);
        }
        let _ = self.save_notebooks_file();
        Ok(())
    }

    /// 设为默认新建落点。
    pub fn set_default(&self, vid: &str, lang: Lang) -> Result<(), Msg> {
        {
            let mut inner = self.inner.write().unwrap();
            if !inner.vaults.iter().any(|v| v.vid == vid) {
                return Err(t(lang, "没有这个笔记本"));
            }
            inner.default_vid = vid.to_string();
        }
        let _ = self.save_notebooks_file();
        Ok(())
    }

    /// 移除一本（至少留一本；不删除磁盘上的任何文件）。
    pub fn remove(&self, vid: &str, lang: Lang) -> Result<Arc<Vault>, Msg> {
        let removed = {
            let mut inner = self.inner.write().unwrap();
            if inner.vaults.len() <= 1 {
                return Err(t(lang, "至少要留一个笔记本"));
            }
            let Some(pos) = inner.vaults.iter().position(|v| v.vid == vid) else {
                return Err(t(lang, "没有这个笔记本"));
            };
            let v = inner.vaults.remove(pos);
            if inner.default_vid == vid {
                inner.default_vid.clear();
            }
            v
        };
        let _ = self.save_notebooks_file();
        Ok(removed)
    }

    /// 重新定位一本笔记本到新的文件夹位置。
    pub fn relocate(
        &self,
        vid: &str,
        new_root: &Path,
        lang: Lang,
    ) -> Result<Arc<Vault>, Msg> {
        let (v, full) = {
            let inner = self.inner.read().unwrap();
            let Some(v) = inner.vaults.iter().find(|v| v.vid == vid).cloned() else {
                return Err(t(lang, "没有这个笔记本"));
            };
            let full = check_root_locked(&inner, new_root, Some(vid), lang)?;
            (v, full)
        };
        v.point_at(&full, "", Duration::from_secs(10));
        v.set_online(true);
        let _ = v.ensure_dirs();
        let _ = self.save_notebooks_file();
        Ok(v)
    }

    /// 探活所有笔记本：离线→在线时重建 `.amnote/` 并返回新恢复的笔记本列表，在线→离线时标为离线。
    pub fn recheck_offline(&self) -> Vec<Arc<Vault>> {
        let vaults = self.all();
        let mut recovered = Vec::new();
        for v in vaults {
            let alive = v.root().is_dir();
            let was_online = v.is_online();
            if was_online != alive {
                v.set_online(alive);
                if alive {
                    let _ = v.ensure_dirs();
                    recovered.push(v);
                } else {
                    v.set_watcher_active(false);
                }
            }
        }
        recovered
    }

    /// 对外路径拼接：单库模式零前缀，多本模式 `本名/相对路径`。
    pub fn out_path(&self, vault: &Vault, rel: &str) -> String {
        if rel.is_empty() || !self.is_multi() {
            return rel.to_string();
        }
        format!("{}/{}", vault.name(), rel)
    }

    /// 对外路径解析 → `(Vault, 库内相对路径)`。多本模式绝不回落默认本。
    pub fn resolve_path(&self, external_path: &str, lang: Lang) -> Result<(Arc<Vault>, String), Msg> {
        if !self.is_multi() {
            let Some(v) = self.main_vault() else {
                return Err(t(lang, "还没有添加任何笔记本"));
            };
            if !v.is_online() {
                let n = v.name();
                return Err(tf(
                    lang,
                    "笔记本「{n}」现在找不到，它的文件夹可能被挪走了",
                    &[("n", &n)],
                ));
            }
            return Ok((v, external_path.to_string()));
        }

        let (seg, rest) = match external_path.split_once('/') {
            Some((a, b)) => (a, b),
            None => (external_path, ""),
        };
        let Some(v) = self.get_by_name(seg) else {
            let main_name = self.main_vault().map(|m| m.name()).unwrap_or_default();
            return Err(tf(
                lang,
                "路径要从笔记本的名字开始，比如「{n}/…」",
                &[("n", &main_name)],
            ));
        };
        if !v.is_online() {
            let n = v.name();
            return Err(tf(
                lang,
                "笔记本「{n}」现在找不到，它的文件夹可能被挪走了",
                &[("n", &n)],
            ));
        }
        Ok((v, rest.to_string()))
    }

    /// `dir=` 参数解析：多本时第一段命中笔记本名则限定到该本并返回剩余目录。
    pub fn resolve_dir(&self, sub: &str) -> (Option<Arc<Vault>>, String) {
        let trimmed = sub.trim().trim_matches('/');
        if trimmed.is_empty() || !self.is_multi() {
            return (None, trimmed.to_string());
        }
        let (seg, rest) = match trimmed.split_once('/') {
            Some((a, b)) => (a, b),
            None => (trimmed, ""),
        };
        match self.get_by_name(seg) {
            Some(v) => (Some(v), rest.trim_matches('/').to_string()),
            None => (None, trimmed.to_string()),
        }
    }

    /// 带外 `nb=名字` 参数解析（空值回落主本，显式名字写错绝不回落）。
    pub fn resolve_nb_arg(&self, name: Option<&str>, lang: Lang) -> Result<Arc<Vault>, Msg> {
        let raw = nfc(name.unwrap_or("")).trim().to_string();
        if raw.is_empty() {
            return self
                .main_vault()
                .ok_or_else(|| t(lang, "还没有添加任何笔记本"));
        }
        self.get_by_name(&raw)
            .ok_or_else(|| tf(lang, "没有叫「{n}」这个名字的笔记本", &[("n", &raw)]))
    }

    /// `nb=本1,本2` 筛选在线笔记本（空值返回全部在线本）。
    pub fn pick_notebooks(&self, raw_nb: &str) -> Vec<Arc<Vault>> {
        let replaced = raw_nb.replace('，', ",");
        let want: Vec<&str> = replaced
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if want.is_empty() {
            return self.online();
        }
        let mut out = Vec::new();
        for name in want {
            if let Some(v) = self.get_by_name(name) {
                if v.is_online() && !out.iter().any(|x: &Arc<Vault>| x.vid == v.vid) {
                    out.push(v);
                }
            }
        }
        out
    }

    /// 判断磁盘绝对路径落在哪一本笔记本内，返回 `(Vault, 库内相对路径)`。
    pub fn find_vault_for_abs_path(&self, abs_path: &Path) -> Option<(Arc<Vault>, String)> {
        let real = realpath_lex(abs_path).unwrap_or_else(|_| normalize_abs_path(abs_path));
        for v in self.all() {
            let rr = v.real_root();
            if let Ok(rel) = real.strip_prefix(&rr) {
                let rel_u = rel
                    .components()
                    .filter_map(|c| match c {
                        Component::Normal(s) => s.to_str(),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("/");
                return Some((v, rel_u));
            }
        }
        None
    }
}

fn backup_bad_notebooks_file(path: &Path) {
    let stamp = Local::now().format("%Y%m%d-%H%M%S");
    let mut os = path.as_os_str().to_os_string();
    os.push(format!(".bad-{stamp}"));
    let _ = fs::rename(path, PathBuf::from(os));
}

fn atomic_write_0600(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut tmp_os = path.as_os_str().to_os_string();
    tmp_os.push(".tmp");
    let tmp = PathBuf::from(tmp_os);

    let c_tmp = std::ffi::CString::new(tmp.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))?;
    let c_dst = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))?;

    unsafe {
        let urc = libc::unlink(c_tmp.as_ptr());
        if urc < 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() != Some(libc::ENOENT) {
                return Err(e);
            }
        }
    }

    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let fd = unsafe { libc::open(c_tmp.as_ptr(), flags, 0o600 as libc::c_uint) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let _ = unsafe { libc::fchmod(fd, 0o600) };
    let mut f = unsafe { File::from_raw_fd(fd) };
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
        let e = io::Error::last_os_error();
        unsafe {
            libc::unlink(c_tmp.as_ptr());
        }
        return Err(e);
    }
    Ok(())
}

fn check_name_locked(
    inner: &RegistryInner,
    name: &str,
    exclude_vid: Option<&str>,
    lang: Lang,
) -> Result<String, Msg> {
    let n = nfc(name).trim().to_string();
    if n.is_empty() {
        return Err(t(lang, "笔记本得有个名字"));
    }
    if n.contains('/') || n.contains('\\') || n.contains('\0') {
        return Err(t(lang, "名字里不能有斜杠"));
    }
    if n.starts_with('.') || n.starts_with('_') {
        return Err(t(lang, "名字不能用「.」或「_」开头"));
    }
    if n.chars().count() > NB_NAME_MAX {
        let max_s = NB_NAME_MAX.to_string();
        return Err(tf(lang, "名字最多 {n} 个字", &[("n", &max_s)]));
    }
    let key = fold(&n);
    if let Some(hit) = inner
        .vaults
        .iter()
        .find(|v| Some(v.vid.as_str()) != exclude_vid && fold(&v.name()) == key)
    {
        let hit_name = hit.name();
        return Err(tf(lang, "已经有一个笔记本叫「{n}」了", &[("n", &hit_name)]));
    }
    Ok(n)
}

fn clean_nb_segment(raw: &str) -> String {
    let s = nfc(raw)
        .trim()
        .replace(['/', '\\'], " ")
        .trim_start_matches(['.', '_'])
        .trim()
        .to_string();
    s.chars().take(NB_NAME_MAX).collect()
}

fn name_exists_locked(inner: &RegistryInner, name: &str) -> bool {
    let key = fold(name);
    inner.vaults.iter().any(|v| fold(&v.name()) == key)
}

fn free_name_locked(inner: &RegistryInner, root: &Path) -> String {
    let base_raw = root
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let mut base = clean_nb_segment(base_raw);
    if base.is_empty() {
        base = clean_nb_segment(&root.to_string_lossy());
    }
    if base.is_empty() {
        base = "笔记本".to_string();
    }
    if !name_exists_locked(inner, &base) {
        return base.chars().take(NB_NAME_MAX).collect();
    }
    if let Some(parent_raw) = root.parent().and_then(|p| p.file_name()).and_then(|s| s.to_str()) {
        let parent = clean_nb_segment(parent_raw);
        if !parent.is_empty() {
            let two: String = format!("{parent} {base}").chars().take(NB_NAME_MAX).collect();
            if !name_exists_locked(inner, &two) {
                return two;
            }
        }
    }
    for i in 2..100 {
        let cand: String = format!("{base} ({i})").chars().take(NB_NAME_MAX).collect();
        if !name_exists_locked(inner, &cand) {
            return cand;
        }
    }
    let prefix: String = base.chars().take(NB_NAME_MAX.saturating_sub(8)).collect();
    format!("{prefix} {}", &secrets_token()[..4])
}

fn pick_color_locked(inner: &RegistryInner) -> &'static str {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for v in &inner.vaults {
        let c = v.color();
        if let Some(&known) = NB_COLORS.iter().find(|&&x| x == c.as_str()) {
            *counts.entry(known).or_insert(0) += 1;
        }
    }
    NB_COLORS
        .iter()
        .copied()
        .enumerate()
        .min_by_key(|&(idx, c)| (counts.get(c).copied().unwrap_or(0), idx))
        .map(|(_, c)| c)
        .unwrap_or(NB_COLORS[0])
}

fn path_is_same_or_inside(child: &Path, parent: &Path) -> bool {
    child == parent || child.starts_with(parent)
}

fn check_conflict_locked(
    inner: &RegistryInner,
    real: &Path,
    exclude_vid: Option<&str>,
    lang: Lang,
) -> Result<(), Msg> {
    if let Some(ref sup) = inner.support_dir {
        let sup_real = realpath_lex(sup).unwrap_or_else(|_| sup.clone());
        if path_is_same_or_inside(real, &sup_real) {
            return Err(t(lang, "这是 AM·Note 自己的文件夹，不能当笔记本"));
        }
    }
    for v in &inner.vaults {
        if Some(v.vid.as_str()) == exclude_vid {
            continue;
        }
        let other = v.real_root();
        let vn = v.name();
        if real == other {
            return Err(tf(lang, "这个文件夹已经是笔记本「{n}」了", &[("n", &vn)]));
        }
        if real.starts_with(&other) {
            return Err(tf(lang, "这个文件夹已经在「{n}」里面了", &[("n", &vn)]));
        }
        if other.starts_with(real) {
            return Err(tf(lang, "「{n}」就在这个文件夹里面", &[("n", &vn)]));
        }
    }
    Ok(())
}

fn check_root_locked(
    inner: &RegistryInner,
    raw_path: &Path,
    exclude_vid: Option<&str>,
    lang: Lang,
) -> Result<PathBuf, Msg> {
    let raw = nfc(&raw_path.to_string_lossy()).trim().to_string();
    if raw.is_empty() {
        return Err(t(lang, "要一个文件夹的路径"));
    }
    let full = normalize_abs_path(Path::new(&raw));
    if !full.is_dir() {
        let p = full.to_string_lossy().into_owned();
        return Err(tf(lang, "找不到这个文件夹：{p}", &[("p", &p)]));
    }
    let real = realpath_lex(&full).unwrap_or_else(|_| full.clone());
    check_conflict_locked(inner, &real, exclude_vid, lang)?;
    if let Err(e) = fs::read_dir(&full) {
        let es = e.to_string();
        return Err(tf(lang, "读不了：{e}", &[("e", &es)]));
    }
    Ok(full)
}
