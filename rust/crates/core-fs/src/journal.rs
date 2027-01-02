//! `.amnote/changes.jsonl` 变更流水：兼容既有 JSONL 字段、8 MB 安全滚动归档、
//! 门户 10 分钟连续保存尾 64 KB 就地合并、以及逆向分块增量读取。

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};

use chrono::NaiveDateTime;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::safe_io::{
    fstat_fd, is_reg, lstat_path, open_regular_fd, open_regular_read, os_to_cstring,
};

/// 门户连续保存合并窗口（10 分钟）。
pub const JOURNAL_MERGE_GAP: i64 = 600;

/// 热流水超过 8 MB 时自动滚动归档旧记录。
pub const JOURNAL_ROTATE_BYTES: u64 = 8 * 1024 * 1024;

/// 滚动归档后热文件保留最近行数。
pub const JOURNAL_KEEP_LINES: usize = 2000;

/// 门户连续修改合并时逆向读取的最大尾部字节数（64 KB）。
pub const JOURNAL_TAIL_MERGE_BYTES: u64 = 64 * 1024;

/// 小于 2 MB 时走原子临时文件替换；大于 2 MB 时安全就地覆写尾部 64 KB。
pub const JOURNAL_REWRITE_MAX_BYTES: u64 = 2 * 1024 * 1024;

/// 逆向分块读取的块大小（64 KB）。
pub const JOURNAL_READ_CHUNK: usize = 64 * 1024;

/// 历史归档文件名。
pub const JOURNAL_ARCHIVE_NAME: &str = "changes.archive.jsonl";

pub const SRC_PORTAL: &str = "门户";
pub const SRC_AGENT: &str = "Agent";
pub const SRC_EXTERNAL: &str = "外部";

pub const EVENT_ADD: &str = "新增";
pub const EVENT_MODIFY: &str = "修改";
pub const EVENT_DELETE: &str = "删除";

/// 流水读写与滚动参数配置（便于生产默认与单测自定义小阈值）。
#[derive(Debug, Clone, Copy)]
pub struct JournalConfig {
    pub merge_gap_secs: i64,
    pub rotate_bytes: u64,
    pub keep_lines: usize,
    pub tail_merge_bytes: u64,
    pub rewrite_max_bytes: u64,
}

impl Default for JournalConfig {
    fn default() -> Self {
        Self {
            merge_gap_secs: JOURNAL_MERGE_GAP,
            rotate_bytes: JOURNAL_ROTATE_BYTES,
            keep_lines: JOURNAL_KEEP_LINES,
            tail_merge_bytes: JOURNAL_TAIL_MERGE_BYTES,
            rewrite_max_bytes: JOURNAL_REWRITE_MAX_BYTES,
        }
    }
}

/// 变更流水单条记录（100% 兼容 `fulltext.py` JSONL 字段名）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JournalEntry {
    #[serde(rename = "序号", default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    #[serde(rename = "时间", default)]
    pub time: String,
    #[serde(rename = "事件", default)]
    pub event: String,
    #[serde(rename = "路径", default)]
    pub path: String,
    #[serde(rename = "类型", default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(rename = "来源", default)]
    pub source: String,
    #[serde(rename = "大小KB", default, skip_serializing_if = "Option::is_none")]
    pub size_kb: Option<f64>,
    #[serde(rename = "留档", default, skip_serializing_if = "Option::is_none")]
    pub archive: Option<String>,
    #[serde(rename = "代理", default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl JournalEntry {
    /// 快速构造一条常用变更流水记录（不含序号，写入时分配）。
    pub fn new(
        time: impl Into<String>,
        event: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
    ) -> Self {
        Self {
            seq: None,
            time: time.into(),
            event: event.into(),
            path: path.into(),
            kind: None,
            source: source.into(),
            size_kb: None,
            archive: None,
            agent: None,
            extra: Map::new(),
        }
    }

    fn to_ordered_map(&self, seq: u64) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("序号".to_string(), Value::from(seq));
        m.insert("时间".to_string(), Value::String(self.time.clone()));
        m.insert("事件".to_string(), Value::String(self.event.clone()));
        m.insert("路径".to_string(), Value::String(self.path.clone()));
        if let Some(ref kind) = self.kind {
            m.insert("类型".to_string(), Value::String(kind.clone()));
        }
        m.insert("来源".to_string(), Value::String(self.source.clone()));
        if let Some(kb) = self.size_kb {
            if let Some(num) = serde_json::Number::from_f64(kb) {
                m.insert("大小KB".to_string(), Value::Number(num));
            }
        }
        if let Some(ref bak) = self.archive {
            m.insert("留档".to_string(), Value::String(bak.clone()));
        }
        if let Some(ref ag) = self.agent {
            if !ag.is_empty() {
                m.insert("代理".to_string(), Value::String(ag.clone()));
            }
        }
        for (k, v) in &self.extra {
            if !m.contains_key(k) {
                m.insert(k.clone(), v.clone());
            }
        }
        m
    }
}

/// 字节数按 Python `round(bytes / 1024, 1)` 口径换算为 KB。
pub fn size_to_kb(bytes: u64) -> f64 {
    ((bytes as f64 / 1024.0) * 10.0).round() / 10.0
}

/// 返回热流水对应的归档文件路径（同目录 `changes.archive.jsonl`）。
pub fn journal_archive_path(journal_path: &Path) -> PathBuf {
    journal_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(JOURNAL_ARCHIVE_NAME)
}

fn within_gap(a: &str, b: &str, gap_secs: i64) -> bool {
    let Ok(ta) = NaiveDateTime::parse_from_str(a, "%Y-%m-%d %H:%M:%S") else {
        return false;
    };
    let Ok(tb) = NaiveDateTime::parse_from_str(b, "%Y-%m-%d %H:%M:%S") else {
        return false;
    };
    (tb - ta).num_seconds().abs() < gap_secs
}

fn can_merge_entry(e: &JournalEntry) -> bool {
    e.event == EVENT_MODIFY && e.source == SRC_PORTAL
}

fn find_tail_offset(
    f: &mut File,
    size: u64,
    keep_lines: usize,
    max_tail_bytes: u64,
    max_bytes: u64,
) -> io::Result<u64> {
    if size == 0 || keep_lines == 0 {
        return Ok(size);
    }

    let mut last_byte = [0u8; 1];
    f.seek(SeekFrom::Start(size - 1))?;
    f.read_exact(&mut last_byte)?;
    let end_nl = last_byte[0] == b'\n';
    let need_nl = keep_lines + usize::from(end_nl);

    let mut pos = size;
    let mut seen = 0usize;
    let mut offsets: Vec<u64> = Vec::new();
    let mut buf = Vec::new();

    while pos > 0 {
        let step = pos.min(JOURNAL_READ_CHUNK as u64) as usize;
        pos -= step as u64;
        f.seek(SeekFrom::Start(pos))?;
        buf.resize(step, 0);
        f.read_exact(&mut buf)?;

        let mut idx = step;
        while idx > 0 {
            let Some(nl) = buf[..idx].iter().rposition(|&b| b == b'\n') else {
                break;
            };
            seen += 1;
            let line_start = pos + (nl as u64) + 1;
            if line_start < size {
                offsets.push(line_start);
                if offsets.len() >= keep_lines {
                    break;
                }
            }
            idx = nl;
        }
        if offsets.len() >= keep_lines || seen >= need_nl {
            break;
        }
    }

    let split_pos = if offsets.len() >= keep_lines {
        offsets[keep_lines - 1]
    } else {
        0
    };

    if max_tail_bytes > 0 && (size - split_pos) > max_tail_bytes {
        let mut best = None;
        for &off in &offsets {
            if size - off <= max_tail_bytes {
                best = Some(off);
            } else {
                break;
            }
        }
        if let Some(b) = best {
            return Ok(b);
        }
        let last_start = offsets.first().copied().unwrap_or(0);
        if max_bytes > 0 && (size - last_start) > max_bytes {
            return Ok(size);
        }
        return Ok(last_start);
    }
    Ok(split_pos)
}

fn pread_last_byte(fd: i32, size: i64) -> io::Result<u8> {
    let mut b = [0u8; 1];
    let n = unsafe {
        libc::pread(
            fd,
            b.as_mut_ptr() as *mut libc::c_void,
            1,
            (size - 1) as libc::off_t,
        )
    };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    if n == 0 {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "empty pread"));
    }
    Ok(b[0])
}

fn tmp_path_for(journal_path: &Path) -> PathBuf {
    let mut os = journal_path.as_os_str().to_os_string();
    os.push(".tmp");
    PathBuf::from(os)
}

fn create_tmp_excl_nofollow(tmp: &Path) -> io::Result<OwnedFd> {
    let c_tmp = os_to_cstring(tmp.as_os_str())?;
    let urc = unsafe { libc::unlink(c_tmp.as_ptr()) };
    if urc < 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::ENOENT) {
            return Err(err);
        }
    }
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let fd = unsafe { libc::open(c_tmp.as_ptr(), flags, 0o666 as libc::c_uint) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn journal_atomic_write(
    journal_path: &Path,
    prefix_copy_end: u64,
    tail_bytes: &[u8],
) -> io::Result<()> {
    let tmp = tmp_path_for(journal_path);
    let tfd = create_tmp_excl_nofollow(&tmp)?;
    let mut replaced = false;

    let res: io::Result<()> = (|| {
        let mut out_f = File::from(tfd);
        if prefix_copy_end > 0 {
            let sfd = open_regular_fd(
                None,
                journal_path,
                libc::O_RDONLY | libc::O_NOFOLLOW,
                0,
                false,
            )?;
            let mut src_f = File::from(sfd);
            let mut rem = prefix_copy_end;
            let mut buf = vec![0u8; 256 * 1024];
            while rem > 0 {
                let want = rem.min(buf.len() as u64) as usize;
                let n = src_f.read(&mut buf[..want])?;
                if n == 0 {
                    break;
                }
                out_f.write_all(&buf[..n])?;
                rem -= n as u64;
            }
        }
        if !tail_bytes.is_empty() {
            out_f.write_all(tail_bytes)?;
        }
        out_f.flush()?;
        let _ = out_f.sync_all();
        drop(out_f);

        std::fs::rename(&tmp, journal_path)?;
        replaced = true;
        Ok(())
    })();

    if !replaced {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// 当热流水超过默认 8 MB 阈值时，安全滚动归档至 `changes.archive.jsonl`。
/// 返回 `Ok(true)` 表示执行了归档，`Ok(false)` 表示未达阈值或无需归档。
pub fn journal_rotate(journal_path: &Path) -> io::Result<bool> {
    journal_rotate_with_config(journal_path, &JournalConfig::default())
}

/// 带自定义阈值的安全滚动归档。
pub fn journal_rotate_with_config(
    journal_path: &Path,
    cfg: &JournalConfig,
) -> io::Result<bool> {
    let st = match lstat_path(journal_path) {
        Ok(s) => s,
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => return Ok(false),
        Err(e) => return Err(e),
    };
    if !is_reg(st.st_mode) {
        return Ok(false);
    }
    let size = st.st_size.max(0) as u64;
    if size <= cfg.rotate_bytes {
        return Ok(false);
    }

    let jfd = open_regular_fd(
        None,
        journal_path,
        libc::O_RDONLY | libc::O_NOFOLLOW,
        0,
        false,
    )?;
    let mut f = File::from(jfd);

    let split_pos = find_tail_offset(
        &mut f,
        size,
        cfg.keep_lines,
        cfg.rotate_bytes / 2,
        cfg.rotate_bytes,
    )?;
    if split_pos == 0 || split_pos > size {
        return Ok(false);
    }

    let tmp = tmp_path_for(journal_path);
    let mut made = false;

    let res: io::Result<bool> = (|| {
        // 1) 先把保留尾部落盘到 .tmp 并 fsync：失败时归档文件分毫未动，绝不重复归档
        let mut tail_bytes = Vec::new();
        if split_pos < size {
            f.seek(SeekFrom::Start(split_pos))?;
            tail_bytes.resize((size - split_pos) as usize, 0);
            f.read_exact(&mut tail_bytes)?;
        }
        let tfd = create_tmp_excl_nofollow(&tmp)?;
        made = true;
        {
            let mut tf = File::from(tfd);
            if !tail_bytes.is_empty() {
                tf.write_all(&tail_bytes)?;
            }
            tf.flush()?;
            let _ = tf.sync_all();
        }

        // 2) 再流式追加 [0, split_pos) 到 changes.archive.jsonl（O_NOFOLLOW + 缺尾换行补 \n）
        let arch = journal_archive_path(journal_path);
        let afd = open_regular_fd(
            None,
            &arch,
            libc::O_RDWR | libc::O_CREAT | libc::O_APPEND | libc::O_NOFOLLOW,
            0o666,
            false,
        )?;
        {
            let mut af = File::from(afd);
            let ast = fstat_fd(af.as_raw_fd())?;
            if ast.st_size > 0 && pread_last_byte(af.as_raw_fd(), ast.st_size as i64)? != b'\n' {
                af.write_all(b"\n")?;
            }
            f.seek(SeekFrom::Start(0))?;
            let mut rem = split_pos;
            let mut buf = vec![0u8; 256 * 1024];
            while rem > 0 {
                let want = rem.min(buf.len() as u64) as usize;
                let n = f.read(&mut buf[..want])?;
                if n == 0 {
                    break;
                }
                af.write_all(&buf[..n])?;
                rem -= n as u64;
            }
            af.flush()?;
            let _ = af.sync_all();
        }

        // 3) 最后原子替换热文件
        drop(f);
        std::fs::rename(&tmp, journal_path)?;
        made = false;
        Ok(true)
    })();

    if made {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

fn append_maps(journal_path: &Path, items: &[Map<String, Value>]) -> io::Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    let mut payload = Vec::new();
    for obj in items {
        serde_json::to_writer(&mut payload, obj)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        payload.push(b'\n');
    }
    let fd = open_regular_fd(
        None,
        journal_path,
        libc::O_RDWR | libc::O_CREAT | libc::O_APPEND | libc::O_NOFOLLOW,
        0o666,
        false,
    )?;
    let mut f = File::from(fd);
    let st = fstat_fd(f.as_raw_fd())?;
    if st.st_size > 0 && pread_last_byte(f.as_raw_fd(), st.st_size as i64)? != b'\n' {
        f.write_all(b"\n")?;
    }
    f.write_all(&payload)?;
    f.flush()?;
    Ok(())
}

enum TailRec {
    Obj(Map<String, Value>),
    Raw(String),
}

/// 写入单条流水记录，返回 `(新最大序号, 新增行数)`。
pub fn journal_add_one(
    journal_path: &Path,
    entry: &JournalEntry,
    seq: u64,
) -> io::Result<(u64, usize)> {
    journal_add(journal_path, std::slice::from_ref(entry), seq)
}

/// 批量写入变更流水（默认配置），返回 `(新最大序号, 新增行数)`。
pub fn journal_add(
    journal_path: &Path,
    entries: &[JournalEntry],
    seq: u64,
) -> io::Result<(u64, usize)> {
    journal_add_with_config(journal_path, entries, seq, &JournalConfig::default())
}

/// 带自定义配置批量写入变更流水：
/// - 写入前/后超阈值自动归档到 `changes.archive.jsonl`；
/// - 门户 10 分钟内同一文件的连续「修改」只读写末尾 64 KB 就地合并（序号不变，仅更新 `时间`/`大小KB`/`留档`）；
/// - 外部改动与 Agent 改动绝不合并。
pub fn journal_add_with_config(
    journal_path: &Path,
    entries: &[JournalEntry],
    mut seq: u64,
    cfg: &JournalConfig,
) -> io::Result<(u64, usize)> {
    if entries.is_empty() {
        return Ok((seq, 0));
    }

    let _ = journal_rotate_with_config(journal_path, cfg);

    if !entries.iter().any(can_merge_entry) {
        let mut out = Vec::with_capacity(entries.len());
        for e in entries {
            seq += 1;
            out.push(e.to_ordered_map(seq));
        }
        append_maps(journal_path, &out)?;
        let _ = journal_rotate_with_config(journal_path, cfg);
        return Ok((seq, out.len()));
    }

    let mut recs: Vec<TailRec> = Vec::new();
    let mut size: u64 = 0;
    let mut chunk_start: u64 = 0;

    match open_regular_fd(
        None,
        journal_path,
        libc::O_RDONLY | libc::O_NOFOLLOW,
        0,
        false,
    ) {
        Ok(jfd) => {
            let mut f = File::from(jfd);
            size = f.seek(SeekFrom::End(0))?;
            if size > 0 {
                let back = size.min(cfg.tail_merge_bytes);
                let raw_start = size - back;
                f.seek(SeekFrom::Start(raw_start))?;
                let mut blob = vec![0u8; back as usize];
                f.read_exact(&mut blob)?;
                let slice: &[u8] = if raw_start > 0 {
                    if let Some(nl) = blob.iter().position(|&b| b == b'\n') {
                        chunk_start = raw_start + (nl as u64) + 1;
                        &blob[nl + 1..]
                    } else {
                        // 末尾单行超 64 KB：不切半行，直接退回追加
                        chunk_start = size;
                        &[]
                    }
                } else {
                    chunk_start = 0;
                    &blob[..]
                };
                for raw_line in slice.split(|&b| b == b'\n') {
                    if raw_line.is_empty() {
                        continue;
                    }
                    let line = String::from_utf8_lossy(raw_line).into_owned();
                    match serde_json::from_str::<Value>(&line) {
                        Ok(Value::Object(m)) => recs.push(TailRec::Obj(m)),
                        _ => recs.push(TailRec::Raw(line)),
                    }
                }
            }
        }
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => {}
        Err(e) => return Err(e),
    }

    let mut add: Vec<Map<String, Value>> = Vec::new();
    let mut dirty = false;

    for e in entries {
        let matched_idx = if can_merge_entry(e) {
            recs.iter().rposition(|rec| match rec {
                TailRec::Obj(m) => m.get("路径").and_then(Value::as_str) == Some(e.path.as_str()),
                TailRec::Raw(_) => false,
            })
        } else {
            None
        };

        let merged = if let Some(idx) = matched_idx {
            if let TailRec::Obj(ref mut prev) = recs[idx] {
                let is_portal_mod = prev.get("来源").and_then(Value::as_str) == Some(SRC_PORTAL)
                    && prev.get("事件").and_then(Value::as_str) == Some(EVENT_MODIFY);
                let prev_time = prev.get("时间").and_then(Value::as_str).unwrap_or("");
                if is_portal_mod && within_gap(prev_time, &e.time, cfg.merge_gap_secs) {
                    prev.insert("时间".to_string(), Value::String(e.time.clone()));
                    if let Some(kb) = e.size_kb {
                        if let Some(num) = serde_json::Number::from_f64(kb) {
                            prev.insert("大小KB".to_string(), Value::Number(num));
                        }
                    }
                    if let Some(ref bak) = e.archive {
                        if !bak.is_empty() {
                            prev.insert("留档".to_string(), Value::String(bak.clone()));
                        }
                    }
                    dirty = true;
                    true
                } else {
                    false
                }
            } else {
                false
            }
        } else {
            false
        };

        if !merged {
            seq += 1;
            add.push(e.to_ordered_map(seq));
        }
    }

    if !dirty {
        append_maps(journal_path, &add)?;
        let _ = journal_rotate_with_config(journal_path, cfg);
        return Ok((seq, add.len()));
    }

    let mut tail_bytes = Vec::new();
    for r in &recs {
        match r {
            TailRec::Obj(m) => {
                serde_json::to_writer(&mut tail_bytes, m)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                tail_bytes.push(b'\n');
            }
            TailRec::Raw(line) => {
                tail_bytes.extend_from_slice(line.as_bytes());
                tail_bytes.push(b'\n');
            }
        }
    }
    for m in &add {
        serde_json::to_writer(&mut tail_bytes, m)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        tail_bytes.push(b'\n');
    }

    let mut ok = false;
    if size > cfg.rewrite_max_bytes && chunk_start > 0 {
        if let Ok(fd) = open_regular_fd(
            None,
            journal_path,
            libc::O_RDWR | libc::O_NOFOLLOW,
            0,
            false,
        ) {
            let mut wf = File::from(fd);
            let write_res = wf
                .seek(SeekFrom::Start(chunk_start))
                .and_then(|_| wf.write_all(&tail_bytes))
                .and_then(|_| wf.set_len(chunk_start + tail_bytes.len() as u64))
                .and_then(|_| wf.flush());
            if write_res.is_ok() {
                ok = true;
            }
        }
    }
    if !ok {
        ok = journal_atomic_write(journal_path, chunk_start, &tail_bytes).is_ok();
    }
    if !ok {
        append_maps(journal_path, &add)?;
    }

    let _ = journal_rotate_with_config(journal_path, cfg);
    Ok((seq, add.len()))
}

fn extract_seq(obj: &Map<String, Value>) -> Option<f64> {
    match obj.get("序号") {
        None => Some(0.0),
        Some(Value::Number(n)) => n.as_f64(),
        Some(_) => None,
    }
}

/// 逆向分块读取变更流水（原始 JSON 对象），只返回 `序号 > after_seq` 且最多 `limit` 条，
/// 结果按旧到新排列。文件不存在时返回空列表；遇到 FIFO / 设备时拒绝并返回错误。
pub fn journal_read_values(
    journal_path: &Path,
    after_seq: u64,
    limit: usize,
) -> io::Result<Vec<Value>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let mut f = match open_regular_read(journal_path) {
        Ok(file) => file,
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };

    let mut pos = f.seek(SeekFrom::End(0))?;
    let mut carry: Vec<u8> = Vec::new();
    let mut found: Vec<Value> = Vec::new();
    let mut stop = false;
    let after_f = after_seq as f64;

    while pos > 0 && !stop {
        let step = pos.min(JOURNAL_READ_CHUNK as u64) as usize;
        pos -= step as u64;
        f.seek(SeekFrom::Start(pos))?;
        let mut buf = vec![0u8; step];
        f.read_exact(&mut buf)?;
        if !carry.is_empty() {
            buf.extend_from_slice(&carry);
        }

        let chunk: &[u8] = if pos > 0 {
            match buf.iter().position(|&b| b == b'\n') {
                None => {
                    carry = buf;
                    continue;
                }
                Some(nl) => {
                    carry = buf[..nl].to_vec();
                    &buf[nl + 1..]
                }
            }
        } else {
            carry.clear();
            &buf[..]
        };

        for raw_line in chunk.split(|&b| b == b'\n').rev() {
            if raw_line.is_empty() {
                continue;
            }
            let text = String::from_utf8_lossy(raw_line);
            let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            let Some(seq_val) = extract_seq(&obj) else {
                continue;
            };
            if seq_val > after_f {
                found.push(Value::Object(obj));
                if found.len() >= limit {
                    stop = true;
                    break;
                }
            } else if after_seq > 0 && obj.contains_key("序号") {
                stop = true;
                break;
            }
        }
    }

    found.reverse();
    Ok(found)
}

/// 逆向分块读取变更流水（强类型 `JournalEntry`），按旧到新返回。
pub fn journal_read(
    journal_path: &Path,
    after_seq: u64,
    limit: usize,
) -> io::Result<Vec<JournalEntry>> {
    let values = journal_read_values(journal_path, after_seq, limit)?;
    let mut out = Vec::with_capacity(values.len());
    for v in values {
        if let Ok(entry) = serde_json::from_value::<JournalEntry>(v) {
            out.push(entry);
        }
    }
    Ok(out)
}
