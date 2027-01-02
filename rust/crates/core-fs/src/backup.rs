//! `.amnote/backups/` 留档存储：目录 fd 防符号链接逃逸、扁平命名、600s 节流、10 版/500 MB 上限清理与历史列举。

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::Local;
use serde::{Deserialize, Serialize};

use crate::safe_io::{
    format_stat_mtime, is_reg, is_strictly_within, listdir_fd, lstat_at, nfc, open_regular_fd,
    os_to_cstring, realpath_lex, stat_mtime_ns, stat_mtime_secs,
};

/// 每份文件默认保留最近版本数。
pub const BACKUP_KEEP: usize = 10;

/// 留档目录总大小默认上限（MB）。
pub const BACKUP_TOTAL_MB: u64 = 500;

/// 门户编辑留档同一文件的节流间隔（秒）。
pub const BACKUP_MIN_GAP_SECS: u64 = 600;

/// 列出单文件历史留档时最多返回条数。
pub const ARCHIVES_LIST_MAX: usize = 30;

/// 单条历史留档元数据（与 `/__archives` 响应字段对齐）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveEntry {
    #[serde(rename = "名称")]
    pub name: String,
    #[serde(rename = "时间")]
    pub time: String,
    #[serde(rename = "字节")]
    pub bytes: u64,
    #[serde(rename = "本")]
    pub notebook: String,
}

/// 路径压平命名规则，与 Python `fulltext._flat(rel)` 逐字一致：
/// `re.sub(r"[^\w.-]+", "_", rel).strip("_")[:120]`。
pub fn flat_name(rel: &str) -> String {
    let mut collapsed = String::with_capacity(rel.len());
    let mut in_sep = false;
    for c in rel.chars() {
        let keep = c.is_alphanumeric() || c == '_' || c == '.' || c == '-';
        if keep {
            collapsed.push(c);
            in_sep = false;
        } else if !in_sep {
            collapsed.push('_');
            in_sep = true;
        }
    }
    collapsed
        .trim_matches('_')
        .chars()
        .take(120)
        .collect()
}

/// 校验留档名尾部是否精确匹配 `^\d{8}-\d{6}(?:-\d{3})?\.bak$`。
pub(crate) fn is_valid_bak_tail(tail: &str) -> bool {
    let Some(stem) = tail.strip_suffix(".bak") else {
        return false;
    };
    let b = stem.as_bytes();
    let is_digits = |slice: &[u8]| slice.iter().all(|c| c.is_ascii_digit());
    match b.len() {
        15 => is_digits(&b[0..8]) && b[8] == b'-' && is_digits(&b[9..15]),
        19 => {
            is_digits(&b[0..8])
                && b[8] == b'-'
                && is_digits(&b[9..15])
                && b[15] == b'-'
                && is_digits(&b[16..19])
        }
        _ => false,
    }
}

/// 从 `real_root` 逐段 `O_DIRECTORY | O_NOFOLLOW` 打开 `.amnote/backups`。
/// `create=true` 时缺段自动创建；`create=false` 时严格只读，绝不私自建目录。
/// 任一层解析到库外或为符号链接即返回 `None`。
pub fn open_bak_dir_fd(real_root: &Path, create: bool) -> Option<OwnedFd> {
    let bak_path = real_root.join(".amnote").join("backups");
    let resolved = realpath_lex(&bak_path).ok()?;
    if !is_strictly_within(&resolved, real_root) {
        return None;
    }

    let c_root = os_to_cstring(real_root.as_os_str()).ok()?;
    let root_fd = unsafe {
        libc::open(
            c_root.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if root_fd < 0 {
        return None;
    }
    let mut cur = unsafe { OwnedFd::from_raw_fd(root_fd) };
    let dir_flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;

    for seg in [".amnote", "backups"] {
        let c_seg = os_to_cstring(OsStr::new(seg)).ok()?;
        let nfd = unsafe { libc::openat(cur.as_raw_fd(), c_seg.as_ptr(), dir_flags) };
        if nfd >= 0 {
            cur = unsafe { OwnedFd::from_raw_fd(nfd) };
            continue;
        }
        let err = std::io::Error::last_os_error();
        if create && err.raw_os_error() == Some(libc::ENOENT) {
            let mk = unsafe { libc::mkdirat(cur.as_raw_fd(), c_seg.as_ptr(), 0o777) };
            if mk < 0 {
                let mk_err = std::io::Error::last_os_error();
                if mk_err.raw_os_error() != Some(libc::EEXIST) {
                    return None;
                }
            }
            let retry = unsafe { libc::openat(cur.as_raw_fd(), c_seg.as_ptr(), dir_flags) };
            if retry < 0 {
                return None;
            }
            cur = unsafe { OwnedFd::from_raw_fd(retry) };
        } else {
            return None;
        }
    }
    Some(cur)
}

fn current_stamp() -> String {
    let now = Local::now();
    let ms = now.timestamp_subsec_millis() % 1000;
    format!("{}-{:03}", now.format("%Y%m%d-%H%M%S"), ms)
}

fn now_unix_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn trim_single_file_fd(dfd: RawFd, flat: &str, keep: usize) {
    let Ok(names) = listdir_fd(dfd) else {
        return;
    };
    let prefix = format!("{flat}__");
    let mut olds: Vec<String> = names
        .into_iter()
        .filter(|fn_| fn_.starts_with(&prefix) && fn_.ends_with(".bak"))
        .collect();
    if olds.len() <= keep {
        return;
    }
    olds.sort();
    for fn_ in &olds[..olds.len() - keep] {
        if let Ok(cname) = os_to_cstring(OsStr::new(fn_)) {
            let _ = unsafe { libc::unlinkat(dfd, cname.as_ptr(), 0) };
        }
    }
}

/// 在目录 fd 上执行留档清理：按需先将每份文件裁至 `keep_per_file` 版，
/// 再若总字节数超出 `max_total_bytes` 则按 mtime 从最旧开始删除。
pub fn prune_backups_fd(
    dfd: RawFd,
    trim_per_file: bool,
    keep_per_file: usize,
    max_total_bytes: u64,
) {
    let Ok(mut names) = listdir_fd(dfd) else {
        return;
    };
    names.retain(|fn_| fn_.ends_with(".bak"));

    if trim_per_file {
        let mut groups: HashMap<String, Vec<String>> = HashMap::new();
        for fn_ in names {
            let key = fn_.split("__").next().unwrap_or("").to_string();
            groups.entry(key).or_default().push(fn_);
        }
        let mut kept = Vec::new();
        for mut grp in groups.into_values() {
            if grp.len() > keep_per_file {
                grp.sort();
                let cut = grp.len() - keep_per_file;
                for old_fn in &grp[..cut] {
                    if let Ok(cname) = os_to_cstring(OsStr::new(old_fn)) {
                        let _ = unsafe { libc::unlinkat(dfd, cname.as_ptr(), 0) };
                    }
                }
                kept.extend(grp.into_iter().skip(cut));
            } else {
                kept.extend(grp);
            }
        }
        names = kept;
    }

    let mut items: Vec<(String, i64, u64)> = Vec::with_capacity(names.len());
    let mut total: u64 = 0;
    for fn_ in names {
        if let Ok(st) = lstat_at(dfd, OsStr::new(&fn_)) {
            let size = st.st_size.max(0) as u64;
            total = total.saturating_add(size);
            items.push((fn_, stat_mtime_ns(&st), size));
        }
    }
    if total <= max_total_bytes {
        return;
    }

    items.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    for (fn_, _, size) in items {
        if let Ok(cname) = os_to_cstring(OsStr::new(&fn_)) {
            if unsafe { libc::unlinkat(dfd, cname.as_ptr(), 0) } == 0 {
                total = total.saturating_sub(size);
            }
        }
        if total <= max_total_bytes {
            break;
        }
    }
}

/// 清理指定库根下的 `.amnote/backups/`。
pub fn prune_backups(real_root: &Path, trim_per_file: bool) {
    prune_backups_with_limits(
        real_root,
        trim_per_file,
        BACKUP_KEEP,
        BACKUP_TOTAL_MB * 1024 * 1024,
    );
}

/// 带自定义份数/总容量上限的留档清理（便于测试）。
pub fn prune_backups_with_limits(
    real_root: &Path,
    trim_per_file: bool,
    keep_per_file: usize,
    max_total_bytes: u64,
) {
    let Some(dfd) = open_bak_dir_fd(real_root, false) else {
        return;
    };
    prune_backups_fd(dfd.as_raw_fd(), trim_per_file, keep_per_file, max_total_bytes);
}

/// 外部覆写/删除留档（对应 `fulltext.archive_text`）。
/// `old_text` 为空或留档目录不可写/为软链时返回空串，不拦主流程。
pub fn archive_text(real_root: &Path, rel: &str, old_text: &str, prune: bool) -> String {
    archive_text_with_limits(
        real_root,
        rel,
        old_text,
        prune,
        BACKUP_KEEP,
        BACKUP_TOTAL_MB * 1024 * 1024,
    )
}

/// 带自定义份数/总容量上限的留档写入。
pub fn archive_text_with_limits(
    real_root: &Path,
    rel: &str,
    old_text: &str,
    prune: bool,
    keep_per_file: usize,
    max_total_bytes: u64,
) -> String {
    if old_text.is_empty() {
        return String::new();
    }
    let Some(dfd) = open_bak_dir_fd(real_root, true) else {
        return String::new();
    };
    let flat = flat_name(rel);
    let stamp = current_stamp();
    let name = format!("{flat}__{stamp}.bak");
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC | libc::O_NOFOLLOW;
    let Ok(owned) = open_regular_fd(Some(dfd.as_raw_fd()), Path::new(&name), flags, 0o666, false)
    else {
        return String::new();
    };
    let mut f = File::from(owned);
    if f.write_all(old_text.as_bytes()).is_err() {
        return String::new();
    }
    drop(f);

    if prune {
        trim_single_file_fd(dfd.as_raw_fd(), &flat, keep_per_file);
        prune_backups_fd(dfd.as_raw_fd(), false, keep_per_file, max_total_bytes);
    }
    name
}

/// 查询某份文件最近一次留档的 `(文件名, mtime 秒)`。只读不建目录。
pub fn last_backup(real_root: &Path, flat: &str) -> Option<(String, f64)> {
    let dfd = open_bak_dir_fd(real_root, false)?;
    let names = listdir_fd(dfd.as_raw_fd()).ok()?;
    let prefix = format!("{flat}__");
    let mut olds: Vec<String> = names
        .into_iter()
        .filter(|fn_| fn_.starts_with(&prefix) && fn_.ends_with(".bak"))
        .collect();
    if olds.is_empty() {
        return None;
    }
    olds.sort();
    let latest = olds.pop()?;
    let mtime = lstat_at(dfd.as_raw_fd(), OsStr::new(&latest))
        .map(|st| stat_mtime_secs(&st))
        .unwrap_or(0.0);
    Some((latest, mtime))
}

/// 门户编辑写前留档（对应 `portal_server._backup`）：
/// 600 秒内非强存跳过；首次留档或 `force=true` 必留；保留每份 10 版与总 500 MB 上限。
pub fn portal_backup(real_root: &Path, rel: &str, old_text: &str, force: bool) -> String {
    portal_backup_with_options(
        real_root,
        rel,
        old_text,
        force,
        BACKUP_MIN_GAP_SECS as f64,
        BACKUP_KEEP,
        BACKUP_TOTAL_MB * 1024 * 1024,
    )
}

/// 带自定义节流窗口与上限的门户留档（便于单测）。
pub fn portal_backup_with_options(
    real_root: &Path,
    rel: &str,
    old_text: &str,
    force: bool,
    min_gap_secs: f64,
    keep_per_file: usize,
    max_total_bytes: u64,
) -> String {
    let flat = flat_name(rel);
    if !force {
        if let Some((_, last_at)) = last_backup(real_root, &flat) {
            if now_unix_secs() - last_at < min_gap_secs {
                return String::new();
            }
        }
    }
    let Some(dfd) = open_bak_dir_fd(real_root, true) else {
        return String::new();
    };
    let stamp = current_stamp();
    let name = format!("{flat}__{stamp}.bak");
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC | libc::O_NOFOLLOW;
    let Ok(owned) = open_regular_fd(Some(dfd.as_raw_fd()), Path::new(&name), flags, 0o666, false)
    else {
        return String::new();
    };
    let mut f = File::from(owned);
    if f.write_all(old_text.as_bytes()).is_err() {
        return String::new();
    }
    drop(f);

    trim_single_file_fd(dfd.as_raw_fd(), &flat, keep_per_file);
    prune_backups_fd(dfd.as_raw_fd(), false, keep_per_file, max_total_bytes);
    name
}

/// 按文件名读取 `.amnote/backups/` 内的一份留档（只认普通 `.bak` 文件，逐段 `O_NOFOLLOW` 防软链与 FIFO）。
pub fn archive_read(real_root: &Path, name: &str) -> Option<String> {
    if name.is_empty()
        || name.contains('/')
        || name.contains(std::path::MAIN_SEPARATOR)
        || name.contains("..")
        || !name.ends_with(".bak")
    {
        return None;
    }
    let dfd = open_bak_dir_fd(real_root, false)?;
    let owned = open_regular_fd(
        Some(dfd.as_raw_fd()),
        Path::new(name),
        libc::O_RDONLY | libc::O_NOFOLLOW,
        0,
        false,
    )
    .ok()?;
    let mut f = File::from(owned);
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

/// 列出指定文件在 `.amnote/backups/` 中的所有历史留档（只读，绝不新建目录）。
/// 按 `(mtime_ns, name)` 降序返回，最多 `ARCHIVES_LIST_MAX`（30）条。
pub fn list_archives(real_root: &Path, rel: &str, notebook: &str) -> Vec<ArchiveEntry> {
    let Some(dfd) = open_bak_dir_fd(real_root, false) else {
        return Vec::new();
    };
    let Ok(names) = listdir_fd(dfd.as_raw_fd()) else {
        return Vec::new();
    };
    let prefix = nfc(&format!("{}__", flat_name(rel)));
    let mut rows: Vec<(i64, String, String, u64)> = Vec::new();
    for fn_ in names {
        if fn_.contains('/')
            || fn_.contains(std::path::MAIN_SEPARATOR)
            || fn_.contains("..")
        {
            continue;
        }
        let norm_fn = nfc(&fn_);
        let Some(tail) = norm_fn.strip_prefix(&prefix) else {
            continue;
        };
        if !is_valid_bak_tail(tail) {
            continue;
        }
        let Ok(st) = lstat_at(dfd.as_raw_fd(), OsStr::new(&fn_)) else {
            continue;
        };
        if !is_reg(st.st_mode) {
            continue;
        }
        rows.push((
            stat_mtime_ns(&st),
            fn_,
            format_stat_mtime(&st),
            st.st_size.max(0) as u64,
        ));
    }

    rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    rows.into_iter()
        .take(ARCHIVES_LIST_MAX)
        .map(|(_, name, time, bytes)| ArchiveEntry {
            name,
            time,
            bytes,
            notebook: notebook.to_string(),
        })
        .collect()
}
