//! 按规范路径字典序获取互斥锁（等价 `portal_server._md_lock`），彻底杜绝多文件改名/移动死锁。

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};

use crate::safe_io::fold;

struct PathMutex {
    locked: Mutex<bool>,
    cvar: Condvar,
}

impl PathMutex {
    fn new() -> Self {
        Self {
            locked: Mutex::new(false),
            cvar: Condvar::new(),
        }
    }

    fn lock(&self) {
        let mut g = self.locked.lock().unwrap_or_else(|e| e.into_inner());
        while *g {
            g = self.cvar.wait(g).unwrap_or_else(|e| e.into_inner());
        }
        *g = true;
    }

    fn unlock(&self) {
        let mut g = self.locked.lock().unwrap_or_else(|e| e.into_inner());
        *g = false;
        self.cvar.notify_one();
    }
}

struct LockEntry {
    mutex: Arc<PathMutex>,
    refs: usize,
}

/// 按文件路径分锁的锁池。
///
/// - 键统一做 NFC + casefold 规范化，兼容 macOS 大小写不敏感盘与 NFD/NFC 差异；
/// - 一次传入多个路径时先去重再按字典序加锁，消除 A/B 反向加锁死锁；
/// - 无人持有时自动回收表项，避免长运行进程内存增长。
#[derive(Default)]
pub struct PathLockPool {
    table: Mutex<HashMap<String, LockEntry>>,
}

/// 持有零个或多个路径锁的 RAII 守卫，Drop 时按加锁逆序释放并回收引用计数。
pub struct PathLockGuard<'a> {
    pool: &'a PathLockPool,
    held: Vec<(String, Arc<PathMutex>)>,
}

impl Drop for PathLockGuard<'_> {
    fn drop(&mut self) {
        for (_, m) in self.held.iter().rev() {
            m.unlock();
        }
        let mut table = self.pool.table.lock().unwrap_or_else(|e| e.into_inner());
        for (key, _) in &self.held {
            if let Some(ent) = table.get_mut(key) {
                ent.refs = ent.refs.saturating_sub(1);
                if ent.refs == 0 {
                    table.remove(key);
                }
            }
        }
    }
}

impl PathLockPool {
    pub fn new() -> Self {
        Self::default()
    }

    /// 锁定单个路径。空路径不加锁。
    pub fn lock_one<'a>(&'a self, path: impl AsRef<Path>) -> PathLockGuard<'a> {
        self.lock_paths([path])
    }

    /// 按规范化后的字典序锁定多个路径（自动跳过空路径与重复项）。
    ///
    /// 注意：锁不可重入，已在同一线程持有某路径锁时不可再次请求同一路径。
    pub fn lock_paths<'a, I, P>(&'a self, paths: I) -> PathLockGuard<'a>
    where
        I: IntoIterator<Item = P>,
        P: AsRef<Path>,
    {
        let mut keys = BTreeSet::new();
        for p in paths {
            let s = p.as_ref().to_string_lossy();
            if !s.is_empty() {
                keys.insert(fold(&s));
            }
        }
        self.acquire_keys(keys)
    }

    /// 在持有给定路径锁的情况下执行闭包。
    pub fn with_locks<I, P, R, F>(&self, paths: I, f: F) -> R
    where
        I: IntoIterator<Item = P>,
        P: AsRef<Path>,
        F: FnOnce() -> R,
    {
        let _guard = self.lock_paths(paths);
        f()
    }

    /// 当前锁池中活跃键数（用于监控与单测验证释放回收）。
    pub fn active_count(&self) -> usize {
        self.table.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    fn acquire_keys<'a>(&'a self, keys: BTreeSet<String>) -> PathLockGuard<'a> {
        if keys.is_empty() {
            return PathLockGuard {
                pool: self,
                held: Vec::new(),
            };
        }

        let entries: Vec<(String, Arc<PathMutex>)> = {
            let mut table = self.table.lock().unwrap_or_else(|e| e.into_inner());
            let mut list = Vec::with_capacity(keys.len());
            for k in keys {
                let ent = table.entry(k.clone()).or_insert_with(|| LockEntry {
                    mutex: Arc::new(PathMutex::new()),
                    refs: 0,
                });
                ent.refs += 1;
                list.push((k, Arc::clone(&ent.mutex)));
            }
            list
        };

        for (_, m) in &entries {
            m.lock();
        }

        PathLockGuard {
            pool: self,
            held: entries,
        }
    }
}
