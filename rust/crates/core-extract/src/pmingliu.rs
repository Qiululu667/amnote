use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const PMING_PS_NAME: &str = "PMingLiU";
pub const FONT_PROBE_TTL: u64 = 60;

const FONT_NAMES: [&str; 2] = ["pmingliu.ttf", "mingliu.ttc"];
const OFFICE_APPS: [&str; 5] = ["Word", "Excel", "PowerPoint", "Outlook", "OneNote"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FontProbe {
    pub available: bool,
    pub source: Option<String>,
    pub path: Option<PathBuf>,
    pub face_index: Option<i32>,
}

impl FontProbe {
    fn unavailable() -> Self {
        Self {
            available: false,
            source: None,
            path: None,
            face_index: None,
        }
    }
}

static PROBE_CACHE: OnceLock<Mutex<Option<(Instant, FontProbe)>>> = OnceLock::new();
static EXTRACT_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn probe_cache() -> &'static Mutex<Option<(Instant, FontProbe)>> {
    PROBE_CACHE.get_or_init(|| Mutex::new(None))
}

fn extract_lock() -> &'static Mutex<()> {
    EXTRACT_LOCK.get_or_init(|| Mutex::new(()))
}

fn font_cache_dir(support_dir: &Path) -> PathBuf {
    support_dir.join("fonts")
}

fn cached_ttf_path(support_dir: &Path) -> PathBuf {
    font_cache_dir(support_dir).join("PMingLiU.ttf")
}

fn cached_json_path(support_dir: &Path) -> PathBuf {
    font_cache_dir(support_dir).join("PMingLiU.json")
}

fn decode_mac_roman(bytes: &[u8]) -> String {
    const HIGH: [char; 128] = [
        'Ä', 'Å', 'Ç', 'É', 'Ñ', 'Ö', 'Ü', 'á', 'à', 'â', 'ä', 'ã', 'å', 'ç', 'é', 'è',
        'ê', 'ë', 'í', 'ì', 'î', 'ï', 'ñ', 'ó', 'ò', 'ô', 'ö', 'õ', 'ú', 'ù', 'û', 'ü',
        '†', '°', '¢', '£', '§', '•', '¶', 'ß', '®', '©', '™', '´', '¨', '≠', 'Æ', 'Ø',
        '∞', '±', '≤', '≥', '¥', 'µ', '∂', '∑', '∏', 'π', '∫', 'ª', 'º', 'Ω', 'æ', 'ø',
        '¿', '¡', '¬', '√', 'ƒ', '≈', '∆', '«', '»', '…', '\u{00a0}', 'À', 'Ã', 'Õ', 'Œ', 'œ',
        '–', '—', '“', '”', '‘', '’', '÷', '◊', 'ÿ', 'Ÿ', '⁄', '€', '‹', '›', 'ﬁ', 'ﬂ',
        '‡', '·', '‚', '„', '‰', 'Â', 'Ê', 'Á', 'Ë', 'È', 'Í', 'Î', 'Ï', 'Ì', 'Ó', 'Ô',
        '\u{f8ff}', 'Ò', 'Ú', 'Û', 'Ù', 'ı', 'ˆ', '˜', '¯', '˘', '˙', '˚', '¸', '˝', '˛', 'ˇ',
    ];
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        if b < 0x80 {
            out.push(b as char);
        } else {
            out.push(HIGH[(b - 0x80) as usize]);
        }
    }
    out
}

fn sfnt_dir<R: Read + Seek>(f: &mut R, off: u64) -> Result<(u32, Vec<([u8; 4], u32, u32)>), String> {
    f.seek(SeekFrom::Start(off)).map_err(|e| e.to_string())?;
    let mut head = [0u8; 12];
    f.read_exact(&mut head)
        .map_err(|_| "sfnt 头读不全".to_string())?;
    let sv = u32::from_be_bytes([head[0], head[1], head[2], head[3]]);
    let n = u16::from_be_bytes([head[4], head[5]]) as usize;
    if !(1..=512).contains(&n) {
        return Err(format!("表数目不像话：{}", n));
    }
    let mut raw = vec![0u8; 16 * n];
    f.read_exact(&mut raw)
        .map_err(|_| "表目录读不全".to_string())?;
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let base = 16 * i;
        let tag = [raw[base], raw[base + 1], raw[base + 2], raw[base + 3]];
        let o = u32::from_be_bytes([raw[base + 8], raw[base + 9], raw[base + 10], raw[base + 11]]);
        let l = u32::from_be_bytes([
            raw[base + 12],
            raw[base + 13],
            raw[base + 14],
            raw[base + 15],
        ]);
        out.push((tag, o, l));
    }
    Ok((sv, out))
}

fn name_table<R: Read + Seek>(f: &mut R, off: u64, length: u32) -> HashMap<u16, String> {
    let mut out = HashMap::new();
    if f.seek(SeekFrom::Start(off)).is_err() {
        return out;
    }
    let cap = (length as usize).min(1 << 20);
    let mut raw = Vec::with_capacity(cap);
    if f.take(cap as u64).read_to_end(&mut raw).is_err() || raw.len() < 6 {
        return out;
    }
    let cnt = u16::from_be_bytes([raw[2], raw[3]]) as usize;
    let str_off = u16::from_be_bytes([raw[4], raw[5]]) as usize;

    for i in 0..cnt {
        let p = 6 + 12 * i;
        if p + 12 > raw.len() {
            break;
        }
        let pid = u16::from_be_bytes([raw[p], raw[p + 1]]);
        let lid = u16::from_be_bytes([raw[p + 4], raw[p + 5]]);
        let nid = u16::from_be_bytes([raw[p + 6], raw[p + 7]]);
        let ln = u16::from_be_bytes([raw[p + 8], raw[p + 9]]) as usize;
        let o = u16::from_be_bytes([raw[p + 10], raw[p + 11]]) as usize;

        let Some(start) = str_off.checked_add(o) else {
            continue;
        };
        let Some(end) = start.checked_add(ln) else {
            continue;
        };
        if end > raw.len() {
            continue;
        }
        let slice = &raw[start..end];
        let txt = if pid == 0 || pid == 3 {
            if slice.len() % 2 != 0 {
                continue;
            }
            let units: Vec<u16> = slice
                .chunks_exact(2)
                .map(|c| u16::from_be_bytes([c[0], c[1]]))
                .collect();
            match String::from_utf16(&units) {
                Ok(s) => s,
                Err(_) => continue,
            }
        } else {
            decode_mac_roman(slice)
        };
        if !out.contains_key(&nid) || lid == 0 || lid == 1033 {
            out.insert(nid, txt);
        }
    }
    out
}

fn face_names<R: Read + Seek>(f: &mut R, off: u64) -> Result<HashMap<u16, String>, String> {
    let (_sv, tabs) = sfnt_dir(f, off)?;
    for (tag, o, l) in tabs {
        if &tag == b"name" {
            return Ok(name_table(f, o as u64, l));
        }
    }
    Ok(HashMap::new())
}

fn is_pmingliu(names: &HashMap<u16, String>) -> bool {
    names.get(&6).map(|s| s.trim()) == Some(PMING_PS_NAME)
        || names.get(&1).map(|s| s.trim()) == Some(PMING_PS_NAME)
}

fn pming_face(path: &Path) -> Result<Option<i32>, String> {
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    let mut magic = [0u8; 4];
    f.read_exact(&mut magic).map_err(|e| e.to_string())?;
    if &magic == b"ttcf" {
        f.seek(SeekFrom::Start(8)).map_err(|e| e.to_string())?;
        let mut n_buf = [0u8; 4];
        f.read_exact(&mut n_buf).map_err(|e| e.to_string())?;
        let n = u32::from_be_bytes(n_buf) as usize;
        if !(1..=64).contains(&n) {
            return Ok(None);
        }
        let mut off_buf = vec![0u8; 4 * n];
        f.read_exact(&mut off_buf).map_err(|e| e.to_string())?;
        for i in 0..n {
            let off = u32::from_be_bytes([
                off_buf[4 * i],
                off_buf[4 * i + 1],
                off_buf[4 * i + 2],
                off_buf[4 * i + 3],
            ]);
            if let Ok(names) = face_names(&mut f, off as u64) {
                if is_pmingliu(&names) {
                    return Ok(Some(i as i32));
                }
            }
        }
        return Ok(None);
    }
    let names = face_names(&mut f, 0)?;
    Ok(if is_pmingliu(&names) { Some(-1) } else { None })
}

fn font_dirs() -> Vec<(&'static str, PathBuf)> {
    let mut dirs = Vec::new();
    if let Some(home) = std::env::var_os("HOME") {
        dirs.push(("user", PathBuf::from(home).join("Library/Fonts")));
    }
    dirs.push(("system", PathBuf::from("/Library/Fonts")));
    dirs.push(("system", PathBuf::from("/System/Library/Fonts")));
    dirs.push((
        "system",
        PathBuf::from("/System/Library/Fonts/Supplemental"),
    ));
    dirs
}

fn find_pmingliu() -> FontProbe {
    for (where_src, dir) in font_dirs() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut have: HashMap<String, PathBuf> = HashMap::new();
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_dir() {
                continue;
            }
            let name_low = entry.file_name().to_string_lossy().to_ascii_lowercase();
            have.insert(name_low, entry.path());
        }
        for want in FONT_NAMES {
            let Some(p) = have.get(want) else {
                continue;
            };
            if let Ok(Some(idx)) = pming_face(p) {
                return FontProbe {
                    available: true,
                    source: Some(where_src.to_string()),
                    path: Some(p.clone()),
                    face_index: Some(idx),
                };
            }
        }
    }

    for app in OFFICE_APPS {
        let p = PathBuf::from(format!(
            "/Applications/Microsoft {}.app/Contents/Resources/DFonts/mingliu.ttc",
            app
        ));
        if !p.is_file() {
            continue;
        }
        if let Ok(Some(idx)) = pming_face(&p) {
            return FontProbe {
                available: true,
                source: Some("office".to_string()),
                path: Some(p),
                face_index: Some(idx),
            };
        }
    }

    FontProbe::unavailable()
}

/// Probes local user/system/Office font directories for PMingLiU (cached for 60s).
pub fn probe_pmingliu(_support_dir: &Path) -> FontProbe {
    let ttl = Duration::from_secs(FONT_PROBE_TTL);
    if let Ok(guard) = probe_cache().lock() {
        if let Some((at, ref probe)) = *guard {
            if at.elapsed() < ttl {
                return probe.clone();
            }
        }
    }
    let hit = find_pmingliu();
    if let Ok(mut guard) = probe_cache().lock() {
        *guard = Some((Instant::now(), hit.clone()));
    }
    hit
}

/// Returns the JSON payload for `/__fonts`.
pub fn fonts_view(support_dir: &Path) -> Value {
    let probe = probe_pmingliu(support_dir);
    json!({
        "pmingliu": {
            "available": probe.available,
            "source": probe.source,
        }
    })
}

/// Computes the SFNT big-endian uint32 table/file checksum (zero-padded to 4-byte boundary).
pub fn sum32(b: &[u8]) -> u32 {
    let mut acc: u32 = 0;
    let mut chunks = b.chunks_exact(4);
    for chunk in &mut chunks {
        let w = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        acc = acc.wrapping_add(w);
    }
    let rem = chunks.remainder();
    if !rem.is_empty() {
        let mut pad = [0u8; 4];
        pad[..rem.len()].copy_from_slice(rem);
        acc = acc.wrapping_add(u32::from_be_bytes(pad));
    }
    acc
}

/// Builds a standalone SFNT (`.ttf`) binary from a TTC font face's tables,
/// sorting table records by tag, 4-byte aligning tables, and recomputing checksums & `head.checkSumAdjustment`.
pub fn build_sfnt(
    data: &[u8],
    sv: u32,
    tabs: &[([u8; 4], u32, u32)],
) -> Result<Vec<u8>, String> {
    if tabs.is_empty() || tabs.len() > u16::MAX as usize {
        return Err("表数目不合法".to_string());
    }
    let mut sorted = tabs.to_vec();
    sorted.sort_by_key(|t| t.0);

    let n = sorted.len() as u16;
    let es = (15 - n.leading_zeros()) as u16;
    let sr = 16u16.wrapping_mul(1u16 << es);
    let rs = 16u16.wrapping_mul(n).wrapping_sub(sr);

    let mut out = Vec::new();
    out.extend_from_slice(&sv.to_be_bytes());
    out.extend_from_slice(&n.to_be_bytes());
    out.extend_from_slice(&sr.to_be_bytes());
    out.extend_from_slice(&es.to_be_bytes());
    out.extend_from_slice(&rs.to_be_bytes());

    let dir_at = out.len();
    out.resize(dir_at + 16 * (n as usize), 0u8);

    let mut recs: Vec<([u8; 4], u32, u32, u32)> = Vec::with_capacity(n as usize);
    let mut head_at: Option<usize> = None;

    for (tag, off, ln) in sorted {
        let start = off as usize;
        let len = ln as usize;
        let end = start
            .checked_add(len)
            .ok_or_else(|| "表偏移溢出".to_string())?;
        if end > data.len() {
            return Err(format!(
                "表 {} 读不全",
                String::from_utf8_lossy(&tag)
            ));
        }
        let mut blob = data[start..end].to_vec();
        if &tag == b"head" {
            if len < 54 {
                return Err("head 表太短".to_string());
            }
            blob[8..12].copy_from_slice(&[0, 0, 0, 0]);
            head_at = Some(out.len());
        }
        let cs = sum32(&blob);
        let at = out.len() as u32;
        recs.push((tag, cs, at, ln));
        out.extend_from_slice(&blob);
        let pad = (4 - (len % 4)) % 4;
        for _ in 0..pad {
            out.push(0);
        }
    }

    let head_at = head_at.ok_or_else(|| "没有 head 表".to_string())?;
    for (i, (tag, cs, at, ln)) in recs.into_iter().enumerate() {
        let p = dir_at + 16 * i;
        out[p..p + 4].copy_from_slice(&tag);
        out[p + 4..p + 8].copy_from_slice(&cs.to_be_bytes());
        out[p + 8..p + 12].copy_from_slice(&at.to_be_bytes());
        out[p + 12..p + 16].copy_from_slice(&ln.to_be_bytes());
    }

    let adj = 0xB1B0_AFBAu32.wrapping_sub(sum32(&out));
    out[head_at + 8..head_at + 12].copy_from_slice(&adj.to_be_bytes());
    Ok(out)
}

/// Extracts face `idx` from an in-memory `.ttc` buffer into a standalone `.ttf`.
pub fn extract_pmingliu_from_bytes(data: &[u8], idx: usize) -> Result<Vec<u8>, String> {
    if data.len() < 12 || &data[0..4] != b"ttcf" {
        return Err("不是 ttc".to_string());
    }
    let n = u32::from_be_bytes([data[8], data[9], data[10], data[11]]) as usize;
    if idx >= n {
        return Err(format!("没有第 {} 面", idx));
    }
    let off_pos = 12 + 4 * idx;
    if off_pos + 4 > data.len() {
        return Err("ttc 头读不全".to_string());
    }
    let off = u32::from_be_bytes([
        data[off_pos],
        data[off_pos + 1],
        data[off_pos + 2],
        data[off_pos + 3],
    ]) as usize;
    if off + 12 > data.len() {
        return Err("sfnt 头读不全".to_string());
    }
    let sv = u32::from_be_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]]);
    let cnt = u16::from_be_bytes([data[off + 4], data[off + 5]]) as usize;
    if off + 12 + 16 * cnt > data.len() {
        return Err("表目录读不全".to_string());
    }
    let mut tabs = Vec::with_capacity(cnt);
    for i in 0..cnt {
        let p = off + 12 + 16 * i;
        let tag = [data[p], data[p + 1], data[p + 2], data[p + 3]];
        let o = u32::from_be_bytes([data[p + 8], data[p + 9], data[p + 10], data[p + 11]]);
        let l = u32::from_be_bytes([data[p + 12], data[p + 13], data[p + 14], data[p + 15]]);
        tabs.push((tag, o, l));
    }
    build_sfnt(data, sv, &tabs)
}

fn mtime_round3(meta: &fs::Metadata) -> Option<f64> {
    let dur = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    let secs = dur.as_secs_f64();
    Some((secs * 1000.0).round() / 1000.0)
}

fn cache_ok(src_path: &Path, ttf_path: &Path, json_path: &Path) -> bool {
    let Ok(raw) = fs::read_to_string(json_path) else {
        return false;
    };
    let Ok(side): Result<Value, _> = serde_json::from_str(&raw) else {
        return false;
    };
    let Ok(st) = fs::metadata(src_path) else {
        return false;
    };
    let Ok(out) = fs::metadata(ttf_path) else {
        return false;
    };
    let Some(mt) = mtime_round3(&st) else {
        return false;
    };
    side.get("来源").and_then(Value::as_str) == Some(src_path.to_string_lossy().as_ref())
        && side.get("大小").and_then(Value::as_u64) == Some(st.len())
        && side.get("改于").and_then(Value::as_f64) == Some(mt)
        && side.get("字节").and_then(Value::as_u64) == Some(out.len())
}

/// Returns a path to a standalone `PMingLiU.ttf`, extracting and caching from `.ttc` into
/// `support_dir/fonts/` on first request if needed.
pub fn pmingliu_ttf_path(support_dir: &Path) -> Option<PathBuf> {
    let probe = probe_pmingliu(support_dir);
    if !probe.available {
        return None;
    }
    let src_path = probe.path?;
    let idx = probe.face_index?;
    if idx == -1 {
        return Some(src_path);
    }

    let _guard = extract_lock().lock().ok()?;
    let cache_dir = font_cache_dir(support_dir);
    let ttf_path = cached_ttf_path(support_dir);
    let json_path = cached_json_path(support_dir);

    if cache_ok(&src_path, &ttf_path, &json_path) {
        return Some(ttf_path);
    }

    let tmp_path = cache_dir.join("PMingLiU.ttf.tmp");
    let extract_res = (|| -> Result<PathBuf, String> {
        let data = fs::read(&src_path).map_err(|e| e.to_string())?;
        let blob = extract_pmingliu_from_bytes(&data, idx as usize)?;
        let st = fs::metadata(&src_path).map_err(|e| e.to_string())?;
        let mt = mtime_round3(&st).unwrap_or(0.0);

        fs::create_dir_all(&cache_dir).map_err(|e| e.to_string())?;
        {
            let mut f = File::create(&tmp_path).map_err(|e| e.to_string())?;
            f.write_all(&blob).map_err(|e| e.to_string())?;
        }
        fs::rename(&tmp_path, &ttf_path).map_err(|e| e.to_string())?;

        let side = json!({
            "来源": src_path.to_string_lossy(),
            "大小": st.len(),
            "改于": mt,
            "字节": blob.len(),
            "面": idx,
        });
        let side_str = serde_json::to_string_pretty(&side).map_err(|e| e.to_string())?;
        fs::write(&json_path, side_str).map_err(|e| e.to_string())?;
        Ok(ttf_path)
    })();

    match extract_res {
        Ok(p) => Some(p),
        Err(e) => {
            eprintln!("抽新细明体失败（{}）：{}", src_path.display(), e);
            let _ = fs::remove_file(&tmp_path);
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn build_name_table_bytes(ps_name: &str) -> Vec<u8> {
        let utf16: Vec<u8> = ps_name
            .encode_utf16()
            .flat_map(|u| u.to_be_bytes())
            .collect();
        let mut t = Vec::new();
        // format=0, count=1, stringOffset=18
        t.extend_from_slice(&0u16.to_be_bytes());
        t.extend_from_slice(&1u16.to_be_bytes());
        t.extend_from_slice(&18u16.to_be_bytes());
        // NameRecord: pid=3 (Windows), eid=1, lid=1033 (en-US), nid=6 (PostScript), len, offset=0
        t.extend_from_slice(&3u16.to_be_bytes());
        t.extend_from_slice(&1u16.to_be_bytes());
        t.extend_from_slice(&1033u16.to_be_bytes());
        t.extend_from_slice(&6u16.to_be_bytes());
        t.extend_from_slice(&(utf16.len() as u16).to_be_bytes());
        t.extend_from_slice(&0u16.to_be_bytes());
        t.extend_from_slice(&utf16);
        t
    }

    #[test]
    fn test_sum32_and_build_sfnt_checksum_adjustment() {
        assert_eq!(sum32(&[0x00, 0x00, 0x00, 0x01]), 1);
        assert_eq!(sum32(&[0x01]), 0x0100_0000);
        assert_eq!(
            sum32(&[0xFF, 0xFF, 0xFF, 0xFF, 0x00, 0x00, 0x00, 0x02]),
            1
        );

        // Synthetic TTC containing two faces: MingLiU (face 0) and PMingLiU (face 1).
        let head_blob = {
            let mut h = vec![0u8; 54];
            h[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
            h[8..12].copy_from_slice(&0xDEAD_BEEFu32.to_be_bytes()); // stale adjustment
            h
        };
        let name0 = build_name_table_bytes("MingLiU");
        let name1 = build_name_table_bytes("PMingLiU");

        // Build TTC buffer:
        // header (12 bytes) + 2 offsets (8 bytes) = 20 bytes
        // face0 sfnt dir at 20 (12 + 2*16 = 44 bytes) -> ends at 64
        // face1 sfnt dir at 64 (12 + 2*16 = 44 bytes) -> ends at 108
        let mut ttc = Vec::new();
        ttc.extend_from_slice(b"ttcf");
        ttc.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        ttc.extend_from_slice(&2u32.to_be_bytes());
        ttc.extend_from_slice(&20u32.to_be_bytes());
        ttc.extend_from_slice(&64u32.to_be_bytes());

        let head_off = 108u32;
        let name0_off = head_off + 56;
        let name1_off = name0_off + ((name0.len() as u32 + 3) & !3);

        for name_off_and_len in [(name0_off, name0.len() as u32), (name1_off, name1.len() as u32)] {
            // Unsorted order on purpose (`name` before `head`) to verify build_sfnt sorts tags.
            ttc.extend_from_slice(&0x0001_0000u32.to_be_bytes());
            ttc.extend_from_slice(&2u16.to_be_bytes());
            ttc.extend_from_slice(&32u16.to_be_bytes());
            ttc.extend_from_slice(&1u16.to_be_bytes());
            ttc.extend_from_slice(&0u16.to_be_bytes());
            // name record
            ttc.extend_from_slice(b"name");
            ttc.extend_from_slice(&0u32.to_be_bytes());
            ttc.extend_from_slice(&name_off_and_len.0.to_be_bytes());
            ttc.extend_from_slice(&name_off_and_len.1.to_be_bytes());
            // head record
            ttc.extend_from_slice(b"head");
            ttc.extend_from_slice(&0u32.to_be_bytes());
            ttc.extend_from_slice(&head_off.to_be_bytes());
            ttc.extend_from_slice(&(head_blob.len() as u32).to_be_bytes());
        }
        assert_eq!(ttc.len(), head_off as usize);
        ttc.extend_from_slice(&head_blob);
        ttc.resize(name0_off as usize, 0);
        ttc.extend_from_slice(&name0);
        ttc.resize(name1_off as usize, 0);
        ttc.extend_from_slice(&name1);

        let extracted = extract_pmingliu_from_bytes(&ttc, 1).unwrap();
        // SFNT whole-file checksum invariant: sum32(sfnt) == 0xB1B0AFBA.
        assert_eq!(sum32(&extracted), 0xB1B0_AFBA);

        // Table directory must be sorted: `head` before `name`.
        assert_eq!(&extracted[12..16], b"head");
        assert_eq!(&extracted[28..32], b"name");

        // Re-reading extracted TTF confirms PostScript name is PMingLiU.
        let mut cursor = Cursor::new(&extracted);
        let names = face_names(&mut cursor, 0).unwrap();
        assert!(is_pmingliu(&names));

        // Verify disk-based pming_face recognizes both TTC (face 1) and standalone TTF (-1).
        let pid = std::process::id();
        let ttc_path = std::env::temp_dir().join(format!("amnote_test_font_{}.ttc", pid));
        let ttf_path = std::env::temp_dir().join(format!("amnote_test_font_{}.ttf", pid));
        fs::write(&ttc_path, &ttc).unwrap();
        fs::write(&ttf_path, &extracted).unwrap();
        let ttc_idx = pming_face(&ttc_path).unwrap();
        let ttf_idx = pming_face(&ttf_path).unwrap();
        let _ = fs::remove_file(&ttc_path);
        let _ = fs::remove_file(&ttf_path);
        assert_eq!(ttc_idx, Some(1));
        assert_eq!(ttf_idx, Some(-1));
    }

    #[test]
    fn test_probe_pmingliu_and_fonts_view_do_not_panic() {
        let tmp_support = std::env::temp_dir().join(format!(
            "amnote_test_pmingliu_support_{}",
            std::process::id()
        ));
        let probe = probe_pmingliu(&tmp_support);
        let view = fonts_view(&tmp_support);
        assert_eq!(view["pmingliu"]["available"], json!(probe.available));
        if probe.available {
            assert!(view["pmingliu"]["source"].is_string());
        } else {
            assert!(view["pmingliu"]["source"].is_null());
        }
        let _ = fs::remove_dir_all(&tmp_support);
    }
}
