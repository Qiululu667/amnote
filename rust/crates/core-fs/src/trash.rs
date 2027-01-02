//! 废纸篓安全移入与撤销还原：
//! - 库内一端一律通过 `Place`（父目录 fd + `O_NOFOLLOW`），彻底防父目录 TOCTOU 与符号链接逃逸；
//! - `~/.Trash/` 一端严格按路径操作，绝不对 `~/.Trash` 开 `dir_fd` 以规避 macOS TCC 权限拦截；
//! - 同卷原子 `renameat`，跨卷（`EXDEV`）流式拷贝并保真权限/时间戳/`chflags` 后删源；
//! - `TrashTable` 维护 24 小时 / 50 条内存撤销记录。

use std::collections::VecDeque;
use std::fmt;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::Local;

use crate::locks::PathLockPool;
use crate::safe_io::{
    fold, fstat_fd, is_reg, is_strictly_within, lstat_path, nfc, ns_to_timespec, open_regular_fd,
    os_to_cstring, realpath_lex, seg_blocked, stat_atime_ns, stat_mtime_ns, Place, TRASH_EXT,
};

/// 撤销表默认最多保留条数。
pub const TRASH_KEEP: usize = 50;

/// 撤销表记录默认有效时长（24 小时）。
pub const TRASH_TTL_SECS: f64 = 24.0 * 3600.0;

/// 废纸篓操作错误（包含与门户对齐的中文提示及底层 I/O 错误）。
#[derive(Debug)]
pub struct TrashError {
    pub message: String,
    pub source: Option<io::Error>,
}

impl TrashError {
    pub fn msg(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            source: None,
        }
    }

    pub fn with_io(message: impl Into<String>, source: io::Error) -> Self {
        Self {
            message: message.into(),
            source: Some(source),
        }
    }
}

impl fmt::Display for TrashError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for TrashError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source.as_ref().map(|e| e as &(dyn std::error::Error + 'static))
    }
}

/// 移入废纸篓成功回执。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashResult {
    pub rel: String,
    pub trash_path: PathBuf,
}

/// 撤销还原成功回执。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UntrashResult {
    pub rel: String,
    pub restored_path: PathBuf,
}

/// 单条内存撤销记录。
#[derive(Debug, Clone)]
pub struct TrashRecord {
    pub trash_path: PathBuf,
    pub orig_full: PathBuf,
    pub rel: String,
    pub trashed_at: f64,
}

/// 获取当前用户默认的 `~/.Trash` 路径（不开 dir_fd）。
pub fn default_trash_dir() -> io::Result<PathBuf> {
    let home = std::env::var_os("HOME").ok_or_else(|| {
        io::Error::new(io::ErrorKind::NotFound, "HOME environment variable is not set")
    })?;
    Ok(PathBuf::from(home).join(".Trash"))
}

fn lexists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

fn splitext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(dot) if dot > 0 => (&name[..dot], &name[dot..]),
        _ => (name, ""),
    }
}

/// 为废纸篓生成不撞名的目标路径：重名时缀 ` (HH-MM-SS)`，同秒再撞名递增 ` (HH-MM-SS-2)`。
/// 仅使用 `lstat` (`lexists`)，绝不对 `trash_dir` 开 `dir_fd` 或枚举目录。
pub fn trash_dest(trash_dir: &Path, name: &str) -> PathBuf {
    let first = trash_dir.join(name);
    if !lexists(&first) {
        return first;
    }
    let (stem, ext) = splitext(name);
    let stamp = Local::now().format("%H-%M-%S").to_string();
    let second = trash_dir.join(format!("{stem} ({stamp}){ext}"));
    if !lexists(&second) {
        return second;
    }
    let mut n = 2usize;
    loop {
        let cand = trash_dir.join(format!("{stem} ({stamp}-{n}){ext}"));
        if !lexists(&cand) {
            return cand;
        }
        n += 1;
    }
}

/// 扫描父目录找到盘上逐字匹配的文件名（解决大小写不敏感与 macOS NFD/NFC 差异问题）。
pub fn disk_name(full: &Path) -> Option<String> {
    let parent = full.parent()?;
    let target = full.file_name()?.to_string_lossy();
    let target_nfc = nfc(&target);
    let target_fold = fold(&target);
    let mut nfc_hit = None;
    let mut fold_hit = None;
    let rd = std::fs::read_dir(parent).ok()?;
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == target {
            return Some(name);
        }
        if nfc_hit.is_none() && nfc(&name) == target_nfc {
            nfc_hit = Some(name);
        } else if fold_hit.is_none() && fold(&name) == target_fold {
            fold_hit = Some(name);
        }
    }
    nfc_hit.or(fold_hit)
}

/// 把相对路径的末段替换成盘上逐字文件名。
pub fn fix_rel(rel: &str, disk_filename: &str) -> String {
    match rel.rsplit_once('/') {
        Some((head, _)) => format!("{head}/{disk_filename}"),
        None => disk_filename.to_string(),
    }
}

/// 校验文件是否允许挪进/撤出废纸篓（对应 `portal_server._trash_ok`）。
pub fn check_trash_path(
    vault_root: &Path,
    real_root: &Path,
    rel: &str,
    on_disk: bool,
) -> Result<PathBuf, &'static str> {
    if rel.is_empty()
        || rel.starts_with('/')
        || rel.contains('\0')
        || rel.split('/').any(|seg| seg == "..")
    {
        return Err("路径不合法");
    }
    let low = rel.to_lowercase();
    if !TRASH_EXT.iter().any(|ext| low.ends_with(ext)) {
        return Err("只有笔记和网页能删");
    }
    for seg in rel.split('/') {
        if seg.is_empty() || seg_blocked(seg) {
            return Err("这个位置不给删");
        }
    }
    let mut full = realpath_lex(&vault_root.join(rel)).map_err(|_| "路径不合法")?;
    if !is_strictly_within(&full, real_root) {
        return Err("路径越出库根");
    }
    let rel_real = full.strip_prefix(real_root).map_err(|_| "路径越出库根")?;
    for comp in rel_real.components() {
        match comp {
            Component::Normal(s) => {
                if seg_blocked(&s.to_string_lossy()) {
                    return Err("这个位置不给删");
                }
            }
            _ => return Err("路径不合法"),
        }
    }
    if on_disk {
        let exact = disk_name(&full).ok_or("文件不在了")?;
        if let Some(parent) = full.parent() {
            full = parent.join(exact);
        }
    }
    Ok(full)
}

/// 撤销还原时重新解析目标父目录并复核仍在库根内且无受限段（对应 `_untrash_target`）。
pub fn untrash_target(real_root: &Path, orig_full: &Path) -> Result<PathBuf, &'static str> {
    let parent = orig_full.parent().ok_or("路径越出库根")?;
    let fname = orig_full.file_name().ok_or("路径不合法")?;
    let d = realpath_lex(parent).map_err(|_| "路径越出库根")?;
    let tgt = d.join(fname);
    if !is_strictly_within(&tgt, real_root) {
        return Err("路径越出库根");
    }
    let rel_real = tgt.strip_prefix(real_root).map_err(|_| "路径越出库根")?;
    for comp in rel_real.components() {
        match comp {
            Component::Normal(s) => {
                if seg_blocked(&s.to_string_lossy()) {
                    return Err("这个位置不给删");
                }
            }
            _ => return Err("路径不合法"),
        }
    }
    Ok(tgt)
}

fn copy_file_data(src: &mut File, dst: &mut File) -> io::Result<()> {
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = src.read(&mut buf)?;
        if n == 0 {
            break;
        }
        dst.write_all(&buf[..n])?;
    }
    dst.flush()?;
    Ok(())
}

fn is_notsup(err: &io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(libc::EOPNOTSUPP) | Some(libc::ENOTSUP)
    )
}

#[cfg(any(
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
fn apply_fchflags_fd(fd: i32, src_st: &libc::stat) -> io::Result<()> {
    let rc = unsafe { libc::fchflags(fd, src_st.st_flags) };
    if rc < 0 {
        let err = io::Error::last_os_error();
        if !is_notsup(&err) {
            return Err(err);
        }
    }
    Ok(())
}

#[cfg(not(any(
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
)))]
fn apply_fchflags_fd(_fd: i32, _src_st: &libc::stat) -> io::Result<()> {
    Ok(())
}

fn copystat_lib(pl: &Place, src_st: &libc::stat, made: &libc::stat) -> io::Result<()> {
    let cfd = open_regular_fd(
        Some(pl.dir_fd()),
        Path::new(pl.name()),
        libc::O_RDONLY | libc::O_NOFOLLOW,
        0,
        false,
    )?;
    let got = fstat_fd(cfd.as_raw_fd())?;
    if got.st_dev != made.st_dev || got.st_ino != made.st_ino {
        return Err(io::Error::from_raw_os_error(libc::EEXIST));
    }
    let times = [
        ns_to_timespec(stat_atime_ns(src_st)),
        ns_to_timespec(stat_mtime_ns(src_st)),
    ];
    if unsafe { libc::futimens(cfd.as_raw_fd(), times.as_ptr()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fchmod(cfd.as_raw_fd(), src_st.st_mode & 0o7777) } < 0 {
        return Err(io::Error::last_os_error());
    }
    apply_fchflags_fd(cfd.as_raw_fd(), src_st)?;
    Ok(())
}

fn unlink_if_ours(pl: &Place, made: &libc::stat) {
    if let Ok(st) = pl.lstat() {
        if st.st_dev == made.st_dev && st.st_ino == made.st_ino {
            let _ = pl.unlink();
        }
    }
}

/// EXDEV 跨卷拷贝：从库内 `pl` 拷至废纸篓绝对路径 `dest`（保真时间戳/权限/chflags），再删源。
pub(crate) fn move_out_exdev(pl: &Place, dest: &Path) -> io::Result<()> {
    let rfd = open_regular_fd(
        Some(pl.dir_fd()),
        Path::new(pl.name()),
        libc::O_RDONLY | libc::O_NOFOLLOW,
        0,
        false,
    )?;
    let src_st = fstat_fd(rfd.as_raw_fd())?;
    if !is_reg(src_st.st_mode) {
        return Err(io::Error::from_raw_os_error(libc::ELOOP));
    }
    let mut rfile = File::from(rfd);
    let mut made = false;

    let copy_res: io::Result<()> = (|| {
        let wfd = open_regular_fd(
            None,
            dest,
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW,
            0o666,
            false,
        )?;
        made = true;
        let mut wfile = File::from(wfd);
        copy_file_data(&mut rfile, &mut wfile)?;
        let times = [
            ns_to_timespec(stat_atime_ns(&src_st)),
            ns_to_timespec(stat_mtime_ns(&src_st)),
        ];
        if unsafe { libc::futimens(wfile.as_raw_fd(), times.as_ptr()) } < 0 {
            return Err(io::Error::last_os_error());
        }
        if unsafe { libc::fchmod(wfile.as_raw_fd(), src_st.st_mode & 0o7777) } < 0 {
            return Err(io::Error::last_os_error());
        }
        apply_fchflags_fd(wfile.as_raw_fd(), &src_st)?;
        Ok(())
    })();

    if let Err(e) = copy_res {
        if made {
            let _ = std::fs::remove_file(dest);
        }
        return Err(e);
    }

    pl.unlink()
}

/// EXDEV 跨卷拷贝：从废纸篓路径 `src` 拷回库内 `pl`（核 inode 后落元数据），再删废纸篓源。
pub(crate) fn move_in_exdev(src: &Path, pl: &Place) -> io::Result<()> {
    let st = lstat_path(src)?;
    if !is_reg(st.st_mode) {
        return Err(io::Error::from_raw_os_error(libc::ELOOP));
    }
    let rfd = open_regular_fd(None, src, libc::O_RDONLY | libc::O_NOFOLLOW, 0, false)?;
    let src_st = fstat_fd(rfd.as_raw_fd())?;
    let mut rfile = File::from(rfd);

    let c_name = os_to_cstring(pl.name())?;
    let wflags =
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let raw_wfd = unsafe { libc::openat(pl.dir_fd(), c_name.as_ptr(), wflags, 0o666 as libc::c_uint) };
    if raw_wfd < 0 {
        return Err(io::Error::last_os_error());
    }
    let wfd = unsafe { OwnedFd::from_raw_fd(raw_wfd) };
    let made = fstat_fd(wfd.as_raw_fd())?;
    let mut placed = false;

    let copy_res: io::Result<()> = (|| {
        {
            let mut wfile = File::from(wfd);
            copy_file_data(&mut rfile, &mut wfile)?;
        }
        copystat_lib(pl, &src_st, &made)?;
        placed = true;
        Ok(())
    })();

    if !placed {
        unlink_if_ours(pl, &made);
    }
    copy_res?;
    std::fs::remove_file(src)
}

/// 将库内 `pl` 安全移至废纸篓绝对路径 `dest`（同卷 `renameat`，跨卷退回安全流式拷贝）。
pub fn move_out(pl: &Place, dest: &Path) -> io::Result<()> {
    let c_src = os_to_cstring(pl.name())?;
    let c_dst = os_to_cstring(dest.as_os_str())?;
    let rc = unsafe { libc::renameat(pl.dir_fd(), c_src.as_ptr(), libc::AT_FDCWD, c_dst.as_ptr()) };
    if rc == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() != Some(libc::EXDEV) {
        return Err(err);
    }
    move_out_exdev(pl, dest)
}

/// 将废纸篓绝对路径 `src` 安全移回库内 `pl`（同卷 `renameat`，跨卷退回安全流式拷贝）。
pub fn move_in(src: &Path, pl: &Place) -> io::Result<()> {
    let st = lstat_path(src)?;
    if !is_reg(st.st_mode) {
        return Err(io::Error::from_raw_os_error(libc::ELOOP));
    }
    let c_src = os_to_cstring(src.as_os_str())?;
    let c_dst = os_to_cstring(pl.name())?;
    let rc = unsafe { libc::renameat(libc::AT_FDCWD, c_src.as_ptr(), pl.dir_fd(), c_dst.as_ptr()) };
    if rc == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() != Some(libc::EXDEV) {
        return Err(err);
    }
    move_in_exdev(src, pl)
}

struct TrashTableInner {
    entries: VecDeque<((String, String), TrashRecord)>,
    keep: usize,
    ttl_secs: f64,
}

impl TrashTableInner {
    fn prune(&mut self, now: f64) {
        while self.entries.len() > self.keep {
            self.entries.pop_front();
        }
        let ttl = self.ttl_secs;
        self.entries
            .retain(|(_, rec)| (now - rec.trashed_at) < ttl);
    }

    fn insert(&mut self, key: (String, String), rec: TrashRecord, now: f64) {
        let key_nfc = nfc(&key.1);
        if let Some(pos) = self
            .entries
            .iter()
            .position(|(k, _)| k.0 == key.0 && (k.1 == key.1 || nfc(&k.1) == key_nfc))
        {
            self.entries.remove(pos);
        }
        self.entries.push_back((key, rec));
        self.prune(now);
    }

    fn find(&self, vid: &str, rel: &str) -> Option<((String, String), TrashRecord)> {
        if let Some((k, r)) = self
            .entries
            .iter()
            .find(|(k, _)| k.0 == vid && k.1 == rel)
        {
            return Some((k.clone(), r.clone()));
        }
        let rel_nfc = nfc(rel);
        if let Some((k, r)) = self
            .entries
            .iter()
            .find(|(k, _)| k.0 == vid && nfc(&k.1) == rel_nfc)
        {
            return Some((k.clone(), r.clone()));
        }
        let rel_fold = fold(rel);
        self.entries
            .iter()
            .find(|(k, _)| k.0 == vid && fold(&k.1) == rel_fold)
            .map(|(k, r)| (k.clone(), r.clone()))
    }

    fn remove(&mut self, key: &(String, String)) {
        if let Some(pos) = self.entries.iter().position(|(k, _)| k == key) {
            self.entries.remove(pos);
        }
    }
}

/// 内存撤销表（默认保留最近 50 条、有效期 24 小时），支持多笔记本隔离与安全 `trash` / `untrash`。
pub struct TrashTable {
    inner: Mutex<TrashTableInner>,
}

impl Default for TrashTable {
    fn default() -> Self {
        Self::with_limits(TRASH_KEEP, TRASH_TTL_SECS)
    }
}

impl TrashTable {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_limits(keep: usize, ttl_secs: f64) -> Self {
        Self {
            inner: Mutex::new(TrashTableInner {
                entries: VecDeque::new(),
                keep,
                ttl_secs,
            }),
        }
    }

    fn now_secs() -> f64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0)
    }

    /// 清理超过条数或过期的撤销记录。
    pub fn prune_at(&self, now_secs: f64) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.prune(now_secs);
    }

    /// 清理某个笔记本下的所有撤销记录（重新定位/移除笔记本时调用）。
    pub fn forget_vault(&self, vid: &str) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.entries.retain(|((v, _), _)| v != vid);
    }

    /// 当前撤销表内记录条数。
    pub fn len(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 手动插入一条记录（便于高级集成或测试 TTL / 上限）。
    pub fn record_at(&self, vid: &str, rec: TrashRecord, now_secs: f64) {
        let key = (vid.to_string(), rec.rel.clone());
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.insert(key, rec, now_secs);
    }

    /// 安全移入废纸篓并登记撤销记录。
    #[allow(clippy::too_many_arguments)]
    pub fn trash(
        &self,
        locks: &PathLockPool,
        vid: &str,
        vault_root: &Path,
        real_root: &Path,
        rel: &str,
        trash_dir: &Path,
        on_before_move: Option<&dyn Fn(&str)>,
        on_move_failed: Option<&dyn Fn(&str)>,
    ) -> Result<TrashResult, TrashError> {
        let full = check_trash_path(vault_root, real_root, rel, true).map_err(TrashError::msg)?;
        let _guard = locks.lock_one(&full);

        let pl = Place::open(real_root, &full, false).map_err(|_| TrashError::msg("文件不在了"))?;
        let st = pl.lstat().map_err(|_| TrashError::msg("文件不在了"))?;
        if !is_reg(st.st_mode) {
            return Err(TrashError::msg("文件不在了"));
        }

        if let Err(e) = std::fs::create_dir_all(trash_dir) {
            return Err(TrashError::with_io(format!("打不开废纸篓：{e}"), e));
        }

        let disk_fname = full
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .ok_or_else(|| TrashError::msg("路径不合法"))?;
        let real_rel = fix_rel(rel, &disk_fname);
        let dest = trash_dest(trash_dir, &disk_fname);

        if let Some(cb) = on_before_move {
            cb(&real_rel);
        }
        if let Err(e) = move_out(&pl, &dest) {
            if let Some(cb) = on_move_failed {
                cb(&real_rel);
            }
            return Err(TrashError::with_io(format!("挪不进废纸篓：{e}"), e));
        }

        let now = Self::now_secs();
        let rec = TrashRecord {
            trash_path: dest.clone(),
            orig_full: full,
            rel: real_rel.clone(),
            trashed_at: now,
        };
        {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.insert((vid.to_string(), real_rel.clone()), rec, now);
        }

        Ok(TrashResult {
            rel: real_rel,
            trash_path: dest,
        })
    }

    /// 将刚才移入废纸篓的文件安全还原回原位。
    #[allow(clippy::too_many_arguments)]
    pub fn untrash(
        &self,
        locks: &PathLockPool,
        vid: &str,
        vault_root: &Path,
        real_root: &Path,
        rel: &str,
        on_before_move: Option<&dyn Fn(&str)>,
        on_move_failed: Option<&dyn Fn(&str)>,
    ) -> Result<UntrashResult, TrashError> {
        let _ = check_trash_path(vault_root, real_root, rel, false).map_err(TrashError::msg)?;
        let now = Self::now_secs();

        let (key, rec) = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.prune(now);
            match g.find(vid, rel) {
                Some(pair) => pair,
                None => return Err(TrashError::msg("这份撤不回来了，去废纸篓里找")),
            }
        };

        let src_is_file = std::fs::symlink_metadata(&rec.trash_path)
            .map(|m| m.file_type().is_file())
            .unwrap_or(false);
        if !src_is_file {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.remove(&key);
            return Err(TrashError::msg("废纸篓里已经没有这份了"));
        }

        let _guard = locks.lock_one(&rec.orig_full);
        let tgt = untrash_target(real_root, &rec.orig_full).map_err(TrashError::msg)?;
        let pl =
            Place::open(real_root, &tgt, false).map_err(|_| TrashError::msg("原来那个目录不在了"))?;
        if pl.lstat().is_ok() {
            return Err(TrashError::msg("原来那个位置又有文件了，先挪开"));
        }

        if let Some(cb) = on_before_move {
            cb(&rec.rel);
        }
        if let Err(e) = move_in(&rec.trash_path, &pl) {
            if let Some(cb) = on_move_failed {
                cb(&rec.rel);
            }
            return Err(TrashError::with_io(format!("挪不回去：{e}"), e));
        }

        {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.remove(&key);
        }

        Ok(UntrashResult {
            rel: rec.rel,
            restored_path: tgt,
        })
    }
}
