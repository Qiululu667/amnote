//! POSIX 级安全文件读写、父目录 fd 逐段防逃逸（`Place`）、mtime 桶推进与路径规范校验。

use std::collections::VecDeque;
use std::ffi::{CString, OsStr, OsString};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::thread;
use std::time::Duration;

use chrono::{Local, TimeZone};
use unicode_normalization::UnicodeNormalization;

/// 遇到 EAGAIN（如 macOS 文件共享租约）时的重试间隔（毫秒），合计约 0.77s。
pub const LEASE_RETRY_MS: &[u64] = &[20, 50, 100, 200, 400];

/// 同步判据一格的宽度：10 ms（对应 `round(mtime, 2)`）。
pub const MT_STEP_NS: i64 = 10_000_000;

/// 秒级精度卷上追赶未来 mtime 的最大提前秒数（避免超过活表认领窗口）。
pub const COARSE_AHEAD_MAX_SECS: f64 = 100.0;

/// 原子写临时文件固定后缀。
pub const TMP_SUFFIX: &str = ".amnote-tmp";

/// 路径段中禁止写入/删除的工具保留关键词（包含即挡）。
pub const BLOCK_SEG: &[&str] = &["_编辑备份", "__pycache__", ".amnote"];

/// 废纸篓允许挪动的后缀（小写比对）。
pub const TRASH_EXT: &[&str] = &[".md", ".html", ".htm"];

/// 非普通文件（FIFO / socket / 设备）拒开时返回的 errno。
#[cfg(any(
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
pub const EFTYPE_ERRNO: libc::c_int = libc::EFTYPE;

#[cfg(not(any(
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
)))]
pub const EFTYPE_ERRNO: libc::c_int = libc::EINVAL;

/// Unicode NFC 规范化（macOS 文件系统常返回 NFD，比较与展示统一按 NFC）。
pub fn nfc(s: &str) -> String {
    s.nfc().collect()
}

/// NFC + casefold（用于大小写不敏感路径与锁键比对）。
pub fn fold(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.nfc() {
        if c == 'ß' || c == 'ẞ' {
            out.push_str("ss");
        } else {
            for lc in c.to_lowercase() {
                out.push(lc);
            }
        }
    }
    out
}

/// 单段路径是否命中受限规则（隐藏段或包含保留目录关键词）。
pub fn seg_blocked(seg: &str) -> bool {
    seg.starts_with('.') || BLOCK_SEG.iter().any(|t| seg.contains(t))
}

/// 校验相对路径是否允许编辑（对应 `portal_server._edit_ok` 前半段词法判据）。
pub fn check_edit_rel(rel: &str, require_md: bool) -> Result<(), &'static str> {
    if rel.is_empty()
        || rel.starts_with('/')
        || rel.contains('\0')
        || rel.split('/').any(|seg| seg == "..")
    {
        return Err("路径不合法");
    }
    if require_md && !rel.ends_with(".md") {
        return Err("只有 md 能在门户里改");
    }
    for seg in rel.split('/') {
        if seg.is_empty() || seg_blocked(seg) {
            return Err("这个位置不给写");
        }
    }
    Ok(())
}

/// 完整校验编辑目标路径：相对路径词法判据 + realpath 落点位于库根内且每段不受限。
pub fn resolve_edit_path(
    vault_root: &Path,
    real_root: &Path,
    rel: &str,
    require_md: bool,
) -> Result<PathBuf, &'static str> {
    check_edit_rel(rel, require_md)?;
    let joined = vault_root.join(rel);
    let full = realpath_lex(&joined).map_err(|_| "路径不合法")?;
    if !is_strictly_within(&full, real_root) {
        return Err("路径越出库根");
    }
    let rel_real = full.strip_prefix(real_root).map_err(|_| "路径越出库根")?;
    for comp in rel_real.components() {
        match comp {
            Component::Normal(s) => {
                let seg = s.to_string_lossy();
                if seg_blocked(&seg) {
                    return Err("这个位置不给写");
                }
            }
            _ => return Err("路径不合法"),
        }
    }
    Ok(full)
}

/// 判断 `path` 是否严格位于 `real_root` 之下（不含 `real_root` 自身）。
pub fn is_strictly_within(path: &Path, real_root: &Path) -> bool {
    path != real_root && path.starts_with(real_root)
}

/// 类似 Python `os.path.realpath` 的路径解析：逐段跟随已存在前缀中的符号链接，
/// 对尚未创建的尾部段原样保留（`std::fs::canonicalize` 在目标不存在时会报 ENOENT）。
pub fn realpath_lex(path: &Path) -> io::Result<PathBuf> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };

    let mut queue: VecDeque<OsString> = VecDeque::new();
    for c in abs.components() {
        match c {
            Component::RootDir => {}
            Component::CurDir => queue.push_back(OsString::from(".")),
            Component::ParentDir => queue.push_back(OsString::from("..")),
            Component::Normal(s) => queue.push_back(s.to_os_string()),
            Component::Prefix(_) => {}
        }
    }

    let mut resolved = PathBuf::from("/");
    let mut symlinks_seen: usize = 0;

    while let Some(seg) = queue.pop_front() {
        if seg == "." {
            continue;
        }
        if seg == ".." {
            resolved.pop();
            continue;
        }
        let cand = resolved.join(&seg);
        match std::fs::symlink_metadata(&cand) {
            Ok(meta) if meta.file_type().is_symlink() => {
                symlinks_seen += 1;
                if symlinks_seen > 40 {
                    return Err(io::Error::from_raw_os_error(libc::ELOOP));
                }
                let target = std::fs::read_link(&cand)?;
                let mut front: Vec<OsString> = Vec::new();
                if target.is_absolute() {
                    resolved = PathBuf::from("/");
                }
                for tc in target.components() {
                    match tc {
                        Component::RootDir => {}
                        Component::CurDir => front.push(OsString::from(".")),
                        Component::ParentDir => front.push(OsString::from("..")),
                        Component::Normal(s) => front.push(s.to_os_string()),
                        Component::Prefix(_) => {}
                    }
                }
                for item in front.into_iter().rev() {
                    queue.push_front(item);
                }
            }
            Ok(_) => {
                resolved = cand;
            }
            Err(e)
                if matches!(
                    e.raw_os_error(),
                    Some(libc::ENOENT) | Some(libc::ENOTDIR)
                ) =>
            {
                resolved = cand;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(resolved)
}

pub(crate) fn os_to_cstring(s: &OsStr) -> io::Result<CString> {
    CString::new(s.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL byte"))
}

pub(crate) fn is_reg(mode: libc::mode_t) -> bool {
    (mode & libc::S_IFMT) == libc::S_IFREG
}

pub(crate) fn is_dir(mode: libc::mode_t) -> bool {
    (mode & libc::S_IFMT) == libc::S_IFDIR
}

pub(crate) fn is_lnk(mode: libc::mode_t) -> bool {
    (mode & libc::S_IFMT) == libc::S_IFLNK
}

pub(crate) fn fstat_fd(fd: RawFd) -> io::Result<libc::stat> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::fstat(fd, &mut st) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(st)
}

pub(crate) fn lstat_at(dfd: RawFd, name: &OsStr) -> io::Result<libc::stat> {
    let cname = os_to_cstring(name)?;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::fstatat(dfd, cname.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(st)
}

pub(crate) fn lstat_path(path: &Path) -> io::Result<libc::stat> {
    let cpath = os_to_cstring(path.as_os_str())?;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::lstat(cpath.as_ptr(), &mut st) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(st)
}

pub(crate) fn stat_at(dfd: Option<RawFd>, name: &OsStr, follow_symlinks: bool) -> io::Result<libc::stat> {
    let cname = os_to_cstring(name)?;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = match dfd {
        Some(dir_fd) => {
            let at_flags = if follow_symlinks {
                0
            } else {
                libc::AT_SYMLINK_NOFOLLOW
            };
            unsafe { libc::fstatat(dir_fd, cname.as_ptr(), &mut st, at_flags) }
        }
        None => {
            if follow_symlinks {
                unsafe { libc::stat(cname.as_ptr(), &mut st) }
            } else {
                unsafe { libc::lstat(cname.as_ptr(), &mut st) }
            }
        }
    };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(st)
}

/// 底层 `open_regular`：带 `O_NONBLOCK | O_CLOEXEC` 打开，遇 `EAGAIN` 按 `LEASE_RETRY_MS` 短重试，
/// 打开后 `fstat` 核验仅普通文件（`allow_dir=true` 时允许目录），非普通文件立刻关 fd 返回 `EFTYPE`。
pub fn open_regular_fd(
    dir_fd: Option<RawFd>,
    path: &Path,
    flags: libc::c_int,
    mode: libc::mode_t,
    allow_dir: bool,
) -> io::Result<OwnedFd> {
    let cname = os_to_cstring(path.as_os_str())?;
    let open_flags = flags | libc::O_NONBLOCK | libc::O_CLOEXEC;
    let follow = (flags & libc::O_NOFOLLOW) == 0;

    let mut retry_idx = 0usize;
    let raw_fd = loop {
        let fd = match dir_fd {
            Some(dfd) => unsafe {
                libc::openat(dfd, cname.as_ptr(), open_flags, mode as libc::c_uint)
            },
            None => unsafe { libc::open(cname.as_ptr(), open_flags, mode as libc::c_uint) },
        };
        if fd >= 0 {
            break fd;
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(code) if code == libc::EAGAIN || code == libc::EWOULDBLOCK => {
                if retry_idx >= LEASE_RETRY_MS.len() {
                    return Err(err);
                }
                // 租约只落在普通文件上；非普通文件（如 pty）回 EAGAIN 时立刻失败不白等
                if let Ok(pre) = stat_at(dir_fd, path.as_os_str(), follow) {
                    if !is_reg(pre.st_mode) {
                        return Err(err);
                    }
                }
                thread::sleep(Duration::from_millis(LEASE_RETRY_MS[retry_idx]));
                retry_idx += 1;
            }
            _ => return Err(err),
        }
    };

    // 立刻交给 OwnedFd 托管，后续任何错误都会自动 close，绝不泄漏句柄
    let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    let st = fstat_fd(owned.as_raw_fd())?;
    if is_reg(st.st_mode) {
        // 普通文件放行
    } else if is_dir(st.st_mode) {
        if !allow_dir {
            return Err(io::Error::from_raw_os_error(libc::EISDIR));
        }
    } else {
        return Err(io::Error::from_raw_os_error(EFTYPE_ERRNO));
    }

    if (flags & libc::O_NONBLOCK) == 0 {
        let cur = unsafe { libc::fcntl(owned.as_raw_fd(), libc::F_GETFL) };
        if cur < 0 {
            return Err(io::Error::last_os_error());
        }
        if unsafe { libc::fcntl(owned.as_raw_fd(), libc::F_SETFL, cur & !libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(owned)
}

/// 只读安全打开普通文件（防 FIFO / socket / 设备阻塞，拒绝目录）。
pub fn open_regular_read(path: &Path) -> io::Result<File> {
    let owned = open_regular_fd(None, path, libc::O_RDONLY, 0, false)?;
    Ok(File::from(owned))
}

/// 安全读取普通文件全部字节。
pub fn read_regular_bytes(path: &Path) -> io::Result<Vec<u8>> {
    let mut f = open_regular_read(path)?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf)?;
    Ok(buf)
}

/// 安全读取普通文件为 UTF-8 字符串。
pub fn read_regular_to_string(path: &Path) -> io::Result<String> {
    let mut f = open_regular_read(path)?;
    let mut s = String::new();
    f.read_to_string(&mut s)?;
    Ok(s)
}

/// 从 `libc::stat` 取出纳秒级 mtime。
pub fn stat_mtime_ns(st: &libc::stat) -> i64 {
    (st.st_mtime as i64)
        .saturating_mul(1_000_000_000)
        .saturating_add(st.st_mtime_nsec as i64)
}

/// 从 `libc::stat` 取出纳秒级 atime。
pub fn stat_atime_ns(st: &libc::stat) -> i64 {
    (st.st_atime as i64)
        .saturating_mul(1_000_000_000)
        .saturating_add(st.st_atime_nsec as i64)
}

/// 从 `libc::stat` 取出浮点秒级 mtime。
pub fn stat_mtime_secs(st: &libc::stat) -> f64 {
    (st.st_mtime as f64) + (st.st_mtime_nsec as f64) / 1_000_000_000.0
}

/// 对应 Python `round(st.st_mtime, 2)` 乘 100 后的 10ms 整数桶号（采用银行家舍入对齐）。
pub fn mtime_bucket_10ms(st: &libc::stat) -> i64 {
    let ns = stat_mtime_ns(st);
    let q = ns.div_euclid(MT_STEP_NS);
    let r = ns.rem_euclid(MT_STEP_NS);
    let half = MT_STEP_NS / 2;
    if r > half || (r == half && (q & 1) != 0) {
        q + 1
    } else {
        q
    }
}

/// 把 Unix 秒格式化为本地时间 `YYYY-MM-DD HH:MM:SS`。
pub fn format_local_time(secs: i64) -> String {
    match Local.timestamp_opt(secs, 0).single() {
        Some(dt) => dt.format("%Y-%m-%d %H:%M:%S").to_string(),
        None => String::new(),
    }
}

/// 把 `libc::stat` 的 mtime 格式化为本地时间 `YYYY-MM-DD HH:MM:SS`。
pub fn format_stat_mtime(st: &libc::stat) -> String {
    format_local_time(st.st_mtime as i64)
}

pub(crate) fn ns_to_timespec(ns: i64) -> libc::timespec {
    let sec = ns.div_euclid(1_000_000_000);
    let nsec = ns.rem_euclid(1_000_000_000);
    libc::timespec {
        tv_sec: sec as libc::time_t,
        tv_nsec: nsec as libc::c_long,
    }
}

pub(crate) fn utime_at(dfd: RawFd, name: &OsStr, atime_ns: i64, mtime_ns: i64) -> io::Result<()> {
    let cname = os_to_cstring(name)?;
    let times = [ns_to_timespec(atime_ns), ns_to_timespec(mtime_ns)];
    let rc = unsafe {
        libc::utimensat(
            dfd,
            cname.as_ptr(),
            times.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// 保证新写出的临时文件 `tmp_name` 在 `dfd` 下的 mtime 严格落在 `old` 之后的 10ms 桶里。
/// 任何错误吞掉，不因此拦住正常保存。
pub fn next_bucket(dfd: RawFd, tmp_name: &OsStr, old: &libc::stat) {
    let Ok(st) = lstat_at(dfd, tmp_name) else {
        return;
    };
    let last = mtime_bucket_10ms(old);
    if mtime_bucket_10ms(&st) > last || (stat_mtime_secs(old) - stat_mtime_secs(&st)) >= 1.0 {
        return;
    }
    let atime_ns = stat_atime_ns(&st);
    let mut ns = stat_mtime_ns(&st).max(stat_mtime_ns(old));
    for _ in 0..3 {
        ns = ns.saturating_add(MT_STEP_NS);
        if utime_at(dfd, tmp_name, atime_ns, ns).is_err() {
            return;
        }
        if let Ok(after) = lstat_at(dfd, tmp_name) {
            if mtime_bucket_10ms(&after) > last {
                return;
            }
        } else {
            return;
        }
    }
}

/// `renameat` 之后核验落盘文件：若是秒级粗精度卷（mtime 无纳秒零头）且未严格靠后，
/// 按整秒稳态推进（+1s / +2s 兼容 FAT32 两秒粒度）。任何错误吞掉。
pub fn settle_bucket(dfd: RawFd, name: &OsStr, old: &libc::stat) {
    let Ok(st) = lstat_at(dfd, name) else {
        return;
    };
    if st.st_mtime_nsec != 0 {
        return;
    }
    let last = mtime_bucket_10ms(old);
    if mtime_bucket_10ms(&st) > last
        || (stat_mtime_secs(old) - stat_mtime_secs(&st)) >= COARSE_AHEAD_MAX_SECS
    {
        return;
    }
    let atime_ns = stat_atime_ns(&st);
    let sec = stat_mtime_ns(&st).max(stat_mtime_ns(old)).div_euclid(1_000_000_000);
    for k in [1i64, 2i64] {
        let target_ns = (sec + k).saturating_mul(1_000_000_000);
        if utime_at(dfd, name, atime_ns, target_ns).is_err() {
            return;
        }
        if let Ok(after) = lstat_at(dfd, name) {
            if mtime_bucket_10ms(&after) > last {
                return;
            }
        } else {
            return;
        }
    }
}

/// 纯 Rust RFC 3174 SHA-1 前 16 位十六进制，与 Python `hashlib.sha1(...).hexdigest()[:16]` 逐字节一致。
pub(crate) fn sha1_hex16(data: &[u8]) -> String {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity(data.len() + 72);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 80];
    for chunk in msg.chunks_exact(64) {
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[4 * i],
                chunk[4 * i + 1],
                chunk[4 * i + 2],
                chunk[4 * i + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    format!("{h0:08x}{h1:08x}")
}

fn tmp_candidates(name: &OsStr, suffix: &str) -> [OsString; 2] {
    let mut primary = name.to_os_string();
    primary.push(suffix);
    let short = OsString::from(format!(".{}{}", sha1_hex16(name.as_bytes()), suffix));
    [primary, short]
}

/// 写盘安全锚点：父目录 fd + 末段文件名。Drop 时自动关闭目录 fd。
pub struct Place {
    dfd: RawFd,
    name: OsString,
    full: PathBuf,
}

impl Drop for Place {
    fn drop(&mut self) {
        if self.dfd >= 0 {
            unsafe {
                libc::close(self.dfd);
            }
            self.dfd = -1;
        }
    }
}

impl Place {
    /// 从 `real_root` 逐段 `openat(dfd, seg, O_RDONLY | O_DIRECTORY | O_NOFOLLOW)` 走至 `full` 的父目录；
    /// `make=true` 时缺段逐段 `mkdirat` 后重开。中途任何符号链接立即拒开，绝不逃逸出库根。
    pub fn open(real_root: &Path, full: &Path, make: bool) -> io::Result<Place> {
        let rel = full
            .strip_prefix(real_root)
            .map_err(|_| io::Error::from_raw_os_error(libc::EXDEV))?;

        let mut segs: Vec<&OsStr> = Vec::new();
        for comp in rel.components() {
            match comp {
                Component::Normal(s) => segs.push(s),
                _ => return Err(io::Error::from_raw_os_error(libc::EXDEV)),
            }
        }
        if segs.is_empty() {
            return Err(io::Error::from_raw_os_error(libc::EXDEV));
        }

        let (dirs, name) = (&segs[..segs.len() - 1], segs[segs.len() - 1]);
        let c_root = os_to_cstring(real_root.as_os_str())?;
        let root_fd = unsafe {
            libc::open(
                c_root.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if root_fd < 0 {
            return Err(io::Error::last_os_error());
        }

        let mut cur = unsafe { OwnedFd::from_raw_fd(root_fd) };
        let dir_flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;

        for (i, seg) in dirs.iter().enumerate() {
            let c_seg = os_to_cstring(seg)?;
            let next_fd = unsafe { libc::openat(cur.as_raw_fd(), c_seg.as_ptr(), dir_flags) };
            if next_fd >= 0 {
                cur = unsafe { OwnedFd::from_raw_fd(next_fd) };
                continue;
            }
            let err = io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::ENOENT) if make => {
                    let mk = unsafe { libc::mkdirat(cur.as_raw_fd(), c_seg.as_ptr(), 0o777) };
                    if mk < 0 {
                        let mk_err = io::Error::last_os_error();
                        if mk_err.raw_os_error() != Some(libc::EEXIST) {
                            return Err(mk_err);
                        }
                    }
                    let retry = unsafe { libc::openat(cur.as_raw_fd(), c_seg.as_ptr(), dir_flags) };
                    if retry < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    cur = unsafe { OwnedFd::from_raw_fd(retry) };
                }
                Some(libc::ENOTDIR) if make => {
                    if let Ok(st) = lstat_at(cur.as_raw_fd(), seg) {
                        if !is_lnk(st.st_mode) {
                            if i + 1 == dirs.len() {
                                return Err(io::Error::from_raw_os_error(libc::EEXIST));
                            }
                            return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
                        }
                    }
                    return Err(err);
                }
                _ => return Err(err),
            }
        }

        Ok(Place {
            dfd: cur.into_raw_fd(),
            name: name.to_os_string(),
            full: full.to_path_buf(),
        })
    }

    /// 父目录文件描述符（仅借用，所有权仍归 `Place`）。
    pub fn dir_fd(&self) -> RawFd {
        self.dfd
    }

    /// 末段文件名。
    pub fn name(&self) -> &OsStr {
        &self.name
    }

    /// 对应绝对路径（用于报错信息与锁键）。
    pub fn full_path(&self) -> &Path {
        &self.full
    }

    /// 只读打开末段普通文件（`O_NOFOLLOW` + `O_NONBLOCK` 防符号链接与 FIFO 阻塞）。
    pub fn open_read(&self) -> io::Result<File> {
        let owned = open_regular_fd(
            Some(self.dfd),
            Path::new(&self.name),
            libc::O_RDONLY | libc::O_NOFOLLOW,
            0,
            false,
        )?;
        Ok(File::from(owned))
    }

    /// 读取末段普通文件全部字节。
    pub fn read_bytes(&self) -> io::Result<Vec<u8>> {
        let mut f = self.open_read()?;
        let mut buf = Vec::new();
        f.read_to_end(&mut buf)?;
        Ok(buf)
    }

    /// 读取末段普通文件为 UTF-8 字符串。
    pub fn read_to_string(&self) -> io::Result<String> {
        let mut f = self.open_read()?;
        let mut s = String::new();
        f.read_to_string(&mut s)?;
        Ok(s)
    }

    /// 相对父目录 fd 对末段执行 `lstat`（不跟符号链接）。
    pub fn lstat(&self) -> io::Result<libc::stat> {
        lstat_at(self.dfd, &self.name)
    }

    /// 获取末段文件的纳秒级 mtime。
    pub fn mtime_ns(&self) -> io::Result<i64> {
        Ok(stat_mtime_ns(&self.lstat()?))
    }

    /// 获取末段文件的本地时间字符串 `YYYY-MM-DD HH:MM:SS`。
    pub fn mtime_str(&self) -> io::Result<String> {
        Ok(format_stat_mtime(&self.lstat()?))
    }

    /// 独占新建文件（`O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW`），目标已存在则报 `EEXIST`。
    pub fn create_excl(&self, data: &[u8]) -> io::Result<()> {
        let cname = os_to_cstring(&self.name)?;
        let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        let raw_fd = unsafe {
            libc::openat(self.dfd, cname.as_ptr(), flags, 0o666 as libc::c_uint)
        };
        if raw_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let mut f = File::from(owned);
        if let Err(e) = f.write_all(data).and_then(|_| f.flush()) {
            drop(f);
            let _ = unsafe { libc::unlinkat(self.dfd, cname.as_ptr(), 0) };
            return Err(e);
        }
        let _ = f.sync_all();
        Ok(())
    }

    /// 在 `self.dfd` 内执行安全原子替换：
    /// 1. 清理残余 `<name>.amnote-tmp`（长名超限时退回 `.<sha1_16>.amnote-tmp`）；
    /// 2. `O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW` 独占创建临时文件；
    /// 3. 写入并 `fsync`，若目标已存在则校验普通文件并继承权限；
    /// 4. 调用 `next_bucket` 防止落入与上一版相同的 10ms 桶，并执行 `before` 回调；
    /// 5. 复核临时文件仍为普通文件后 `renameat` 原子替换；
    /// 6. 若 `after_settle=true` 且目标原有旧版，调用 `settle_bucket` 适配秒级粗精度文件系统。
    pub fn swap_in(
        &self,
        data: &[u8],
        before: Option<&dyn Fn(&str, &libc::stat)>,
        after_settle: bool,
    ) -> io::Result<()> {
        self.swap_in_with_mode(data, 0o600, Some(0o644), true, before, after_settle)
    }

    /// 带自定义权限/同步选项的原子替换。
    pub fn swap_in_with_mode(
        &self,
        data: &[u8],
        create_mode: libc::mode_t,
        new_file_perm: Option<libc::mode_t>,
        sync: bool,
        before: Option<&dyn Fn(&str, &libc::stat)>,
        after_settle: bool,
    ) -> io::Result<()> {
        let (tname, tfd) = self.open_tmp(create_mode, TMP_SUFFIX)?;
        let c_tname = os_to_cstring(&tname)?;
        let c_name = os_to_cstring(&self.name)?;
        let mut placed = false;

        let res: io::Result<Option<libc::stat>> = (|| {
            let mut old_st: Option<libc::stat> = None;
            {
                let mut f = File::from(tfd);
                f.write_all(data)?;
                f.flush()?;
                if sync {
                    f.sync_all()?;
                }
                match lstat_at(self.dfd, &self.name) {
                    Ok(st) => {
                        if !is_reg(st.st_mode) {
                            return Err(io::Error::from_raw_os_error(libc::ELOOP));
                        }
                        if unsafe { libc::fchmod(f.as_raw_fd(), st.st_mode & 0o7777) } < 0 {
                            return Err(io::Error::last_os_error());
                        }
                        old_st = Some(st);
                    }
                    Err(e) if e.raw_os_error() == Some(libc::ENOENT) => {
                        if let Some(perm) = new_file_perm {
                            if unsafe { libc::fchmod(f.as_raw_fd(), perm & 0o7777) } < 0 {
                                return Err(io::Error::last_os_error());
                            }
                        }
                    }
                    Err(e) => return Err(e),
                }
            }

            if let Some(ref st) = old_st {
                next_bucket(self.dfd, &tname, st);
                if let Some(cb) = before {
                    let tname_str = tname.to_string_lossy();
                    cb(&tname_str, st);
                }
            }

            // 关上临时文件之后再核一眼仍为普通文件（防中途换成符号链接）
            let tmp_st = lstat_at(self.dfd, &tname)?;
            if !is_reg(tmp_st.st_mode) {
                return Err(io::Error::from_raw_os_error(libc::ELOOP));
            }

            let rc = unsafe { libc::renameat(self.dfd, c_tname.as_ptr(), self.dfd, c_name.as_ptr()) };
            if rc < 0 {
                return Err(io::Error::last_os_error());
            }
            placed = true;
            Ok(old_st)
        })();

        if !placed {
            let _ = unsafe { libc::unlinkat(self.dfd, c_tname.as_ptr(), 0) };
        }

        let old_st = res?;
        if after_settle {
            if let Some(ref st) = old_st {
                settle_bucket(self.dfd, &self.name, st);
            }
        }
        Ok(())
    }

    /// 相对各自的父目录 fd 把 `self` 改名到 `dst`。
    pub fn rename_to(&self, dst: &Place) -> io::Result<()> {
        let c_src = os_to_cstring(&self.name)?;
        let c_dst = os_to_cstring(&dst.name)?;
        let rc = unsafe { libc::renameat(self.dfd, c_src.as_ptr(), dst.dfd, c_dst.as_ptr()) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// 相对父目录 fd 删除末段目录项（不跟符号链接）。
    pub fn unlink(&self) -> io::Result<()> {
        let c_name = os_to_cstring(&self.name)?;
        let rc = unsafe { libc::unlinkat(self.dfd, c_name.as_ptr(), 0) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn open_tmp(&self, mode: libc::mode_t, suffix: &str) -> io::Result<(OsString, OwnedFd)> {
        let cands = tmp_candidates(&self.name, suffix);
        let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        for (i, tname) in cands.iter().enumerate() {
            let c_tname = os_to_cstring(tname)?;
            let urc = unsafe { libc::unlinkat(self.dfd, c_tname.as_ptr(), 0) };
            if urc < 0 {
                let uerr = io::Error::last_os_error();
                if uerr.raw_os_error() == Some(libc::ENAMETOOLONG) && i + 1 < cands.len() {
                    continue;
                }
                if uerr.raw_os_error() != Some(libc::ENOENT) {
                    return Err(uerr);
                }
            }
            let fd = unsafe {
                libc::openat(self.dfd, c_tname.as_ptr(), flags, mode as libc::c_uint)
            };
            if fd >= 0 {
                return Ok((tname.clone(), unsafe { OwnedFd::from_raw_fd(fd) }));
            }
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ENAMETOOLONG) && i + 1 < cands.len() {
                continue;
            }
            return Err(err);
        }
        Err(io::Error::from_raw_os_error(libc::ENAMETOOLONG))
    }
}

/// 列出目录 fd 中的所有条目名（不含 `.` 与 `..`），不影响原 `dfd` 偏移与生命周期。
pub(crate) fn listdir_fd(dfd: RawFd) -> io::Result<Vec<String>> {
    let dot = CString::new(".").unwrap();
    let copy_fd = unsafe {
        libc::openat(
            dfd,
            dot.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if copy_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let dirp = unsafe { libc::fdopendir(copy_fd) };
    if dirp.is_null() {
        let err = io::Error::last_os_error();
        unsafe { libc::close(copy_fd) };
        return Err(err);
    }

    let mut names = Vec::new();
    loop {
        let ent = unsafe { libc::readdir(dirp) };
        if ent.is_null() {
            break;
        }
        let cname = unsafe { std::ffi::CStr::from_ptr((*ent).d_name.as_ptr()) };
        let bytes = cname.to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        names.push(String::from_utf8_lossy(bytes).into_owned());
    }
    unsafe { libc::closedir(dirp) };
    Ok(names)
}
