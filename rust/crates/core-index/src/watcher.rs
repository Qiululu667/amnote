//! macOS 原生 `FSEvents` 实时文件监听（基于 `notify::RecommendedWatcher`）。
//!
//! 特性：
//! - 为每个在线 `Vault` 挂载独立递归监听器，平时空闲 0 扫盘、0 CPU 轮询；
//! - 严格忽略 `.amnote/` 目录内的自身写库/写流水/写留档事件，绝不触发自激死循环；
//! - 约 250ms 尾沿防抖合并突发写盘，自动失效指纹缓存并触发增量 `sync_vault`；
//! - 支持动态增删/重定位笔记本时安全热挂载与热卸载；Drop 时干净退出工作线程。

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};

use crate::sync::{sync_vault, SyncReport};
use crate::vault::{Vault, VaultRegistry};
use crate::IndexError;

/// 默认防抖窗口（250 ms）。
pub const DEFAULT_DEBOUNCE: Duration = Duration::from_millis(250);

/// 同步完成回调签名（供上层服务递增 `同步轮次` 或失效树缓存）。
pub type SyncCallback = Arc<dyn Fn(&Arc<Vault>, &Result<SyncReport, IndexError>) + Send + Sync>;

/// 监听器配置项。
#[derive(Clone)]
pub struct WatcherConfig {
    pub debounce: Duration,
    pub auto_sync: bool,
    pub on_sync: Option<SyncCallback>,
}

impl Default for WatcherConfig {
    fn default() -> Self {
        Self {
            debounce: DEFAULT_DEBOUNCE,
            auto_sync: true,
            on_sync: None,
        }
    }
}

enum WatchSignal {
    Dirty(String),
    Stop,
}

struct WatchedEntry {
    vault: Arc<Vault>,
    watched_root: PathBuf,
    _watcher: RecommendedWatcher,
}

/// 多笔记本实时文件监听管理器。
pub struct VaultWatcher {
    entries: Arc<Mutex<HashMap<String, WatchedEntry>>>,
    tx: Sender<WatchSignal>,
    worker: Option<JoinHandle<()>>,
    #[cfg(test)]
    fail_vid: Mutex<Option<String>>,
}

impl VaultWatcher {
    /// 启动一个实时监听管理器（带默认 250ms 防抖与自动增量同步）。
    pub fn new() -> Self {
        Self::with_config(WatcherConfig::default())
    }

    /// 按自定义配置启动实时监听管理器。
    pub fn with_config(cfg: WatcherConfig) -> Self {
        let entries: Arc<Mutex<HashMap<String, WatchedEntry>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let (tx, rx) = mpsc::channel::<WatchSignal>();

        let worker_entries = Arc::clone(&entries);
        let debounce = cfg.debounce;
        let auto_sync = cfg.auto_sync;
        let on_sync = cfg.on_sync;

        let worker = thread::Builder::new()
            .name("amnote-fsevents-debounce".to_string())
            .spawn(move || {
                debounce_loop(rx, worker_entries, debounce, auto_sync, on_sync);
            })
            .expect("spawn watcher debounce thread");

        Self {
            entries,
            tx,
            worker: Some(worker),
            #[cfg(test)]
            fail_vid: Mutex::new(None),
        }
    }

    #[cfg(test)]
    pub(crate) fn set_fail_vid_for_test(&self, vid: Option<String>) {
        *self.fail_vid.lock().unwrap() = vid;
    }

    /// 为指定在线笔记本挂载原生 `FSEvents` 监听；若该 `vid` 已挂载则先卸载旧流再重挂。
    pub fn watch_vault(&self, vault: Arc<Vault>) -> notify::Result<()> {
        self.unwatch_vault(&vault.vid);
        vault.set_watcher_active(false);
        if !vault.is_online() || vault.readonly {
            return Ok(());
        }
        let paths = vault.paths();
        #[cfg(test)]
        if self.fail_vid.lock().unwrap().as_deref() == Some(vault.vid.as_str()) {
            return Err(notify::Error::generic("injected watch failure for test"));
        }
        let watch_root = if paths.real_root.is_dir() {
            paths.real_root.clone()
        } else if paths.root.is_dir() {
            paths.root.clone()
        } else {
            return Ok(());
        };

        let vid = vault.vid.clone();
        let tx = self.tx.clone();
        let root_for_cb = paths.root.clone();
        let real_root_for_cb = paths.real_root.clone();
        let vault_for_cb = Arc::clone(&vault);

        let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
            let Ok(event) = res else {
                return;
            };
            if should_trigger_sync(&event, &real_root_for_cb, &root_for_cb) {
                vault_for_cb.invalidate_fp_cache();
                let _ = tx.send(WatchSignal::Dirty(vid.clone()));
            }
        })?;

        watcher.watch(&watch_root, RecursiveMode::Recursive)?;
        vault.set_watcher_active(true);

        self.entries.lock().unwrap().insert(
            vault.vid.clone(),
            WatchedEntry {
                vault,
                watched_root: watch_root,
                _watcher: watcher,
            },
        );
        Ok(())
    }

    /// 卸载指定 `vid` 的监听器（笔记本移除、离线或关闭时调用）。
    pub fn unwatch_vault(&self, vid: &str) -> bool {
        if let Some(entry) = self.entries.lock().unwrap().remove(vid) {
            entry.vault.set_watcher_active(false);
            true
        } else {
            false
        }
    }

    /// 返回当前正在监听的笔记本数量。
    pub fn watched_count(&self) -> usize {
        self.entries.lock().unwrap().len()
    }

    /// 返回某笔记本当前是否正在监听。
    pub fn is_watching(&self, vid: &str) -> bool {
        self.entries.lock().unwrap().contains_key(vid)
    }

    /// 将监听器集合与 `VaultRegistry` 同步：新增/重定位/恢复在线的自动挂载，移除/离线的自动卸载。
    pub fn sync_with_registry(&self, registry: &VaultRegistry) -> notify::Result<()> {
        let desired: HashMap<String, Arc<Vault>> = registry
            .online()
            .into_iter()
            .filter(|v| !v.readonly)
            .map(|v| (v.vid.clone(), v))
            .collect();

        // 卸载已移除、离线、或已重新定位目录的旧 watcher
        let to_remove: Vec<String> = {
            let guard = self.entries.lock().unwrap();
            guard
                .iter()
                .filter_map(|(vid, entry)| match desired.get(vid) {
                    None => Some(vid.clone()),
                    Some(v) => {
                        let cur_real = v.real_root();
                        if cur_real != entry.watched_root {
                            Some(vid.clone())
                        } else {
                            None
                        }
                    }
                })
                .collect()
        };
        for vid in to_remove {
            self.unwatch_vault(&vid);
        }

        // 逐本挂载尚未监听的在线笔记本；单本挂载失败仅记日志并置该本 watcher_active=false，绝不中断其余本
        for (vid, vault) in desired {
            if !self.is_watching(&vid) {
                if let Err(err) = self.watch_vault(Arc::clone(&vault)) {
                    vault.set_watcher_active(false);
                    eprintln!(
                        "[amnote-watcher] watch vault '{}' ({}) failed: {err}",
                        vault.name(),
                        vault.root().display()
                    );
                }
            }
        }
        Ok(())
    }
}

impl Default for VaultWatcher {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for VaultWatcher {
    fn drop(&mut self) {
        // 先卸载所有 FSEvents 流并复位各本 watcher_active，再通知防抖线程干净退出
        let drained: Vec<WatchedEntry> = {
            let mut guard = self.entries.lock().unwrap();
            guard.drain().map(|(_, e)| e).collect()
        };
        for entry in &drained {
            entry.vault.set_watcher_active(false);
        }
        drop(drained);
        let _ = self.tx.send(WatchSignal::Stop);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

/// 判断一次文件系统事件是否需要触发增量同步：
/// - 忽略纯访问事件（`Access`）；
/// - 若事件路径全部位于 `.amnote/` 目录内，忽略（杜绝索引自身写库/流水/留档造成死循环）；
/// - 事件路径为空（如 FSEvents 批量重扫标志）或含任一 `.amnote/` 之外路径 → 返回 `true`。
pub(crate) fn should_trigger_sync(event: &Event, real_root: &Path, root: &Path) -> bool {
    if matches!(event.kind, EventKind::Access(_)) {
        return false;
    }
    if event.paths.is_empty() {
        return true;
    }
    event
        .paths
        .iter()
        .any(|p| !is_inside_amnote(p, real_root, root))
}

fn is_inside_amnote(path: &Path, real_root: &Path, root: &Path) -> bool {
    let rel = path
        .strip_prefix(real_root)
        .or_else(|_| path.strip_prefix(root));
    match rel {
        Ok(r) => r
            .components()
            .next()
            .is_some_and(|c| matches!(c, Component::Normal(s) if s == ".amnote")),
        Err(_) => path
            .components()
            .any(|c| matches!(c, Component::Normal(s) if s == ".amnote")),
    }
}

fn debounce_loop(
    rx: mpsc::Receiver<WatchSignal>,
    entries: Arc<Mutex<HashMap<String, WatchedEntry>>>,
    debounce: Duration,
    auto_sync: bool,
    on_sync: Option<SyncCallback>,
) {
    let mut pending: HashMap<String, Instant> = HashMap::new();

    loop {
        if pending.is_empty() {
            // 空闲时彻底阻塞等待信号：0 扫盘、0 轮询
            match rx.recv() {
                Ok(WatchSignal::Dirty(vid)) => {
                    invalidate_vault_fp(&entries, &vid);
                    pending.insert(vid, Instant::now() + debounce);
                }
                Ok(WatchSignal::Stop) | Err(_) => break,
            }
            continue;
        }

        let now = Instant::now();
        let next_deadline = pending.values().copied().min().unwrap_or(now);
        let wait = next_deadline.saturating_duration_since(now);

        match rx.recv_timeout(wait) {
            Ok(WatchSignal::Dirty(vid)) => {
                invalidate_vault_fp(&entries, &vid);
                pending.insert(vid, Instant::now() + debounce);
            }
            Ok(WatchSignal::Stop) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {}
        }

        let now = Instant::now();
        let ready_vids: Vec<String> = pending
            .iter()
            .filter_map(|(vid, &dl)| if dl <= now { Some(vid.clone()) } else { None })
            .collect();

        for vid in ready_vids {
            pending.remove(&vid);
            let vault = {
                entries
                    .lock()
                    .unwrap()
                    .get(&vid)
                    .map(|e| Arc::clone(&e.vault))
            };
            let Some(vault) = vault else {
                continue;
            };
            if !vault.is_online() || vault.readonly {
                continue;
            }
            vault.invalidate_fp_cache();
            if auto_sync {
                let res = sync_vault(&vault);
                if let Some(ref cb) = on_sync {
                    cb(&vault, &res);
                }
            }
        }
    }
}

fn invalidate_vault_fp(entries: &Arc<Mutex<HashMap<String, WatchedEntry>>>, vid: &str) {
    if let Some(entry) = entries.lock().unwrap().get(vid) {
        entry.vault.invalidate_fp_cache();
    }
}
