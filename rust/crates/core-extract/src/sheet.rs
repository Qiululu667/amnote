use std::collections::{HashMap, HashSet};
use std::io::{Cursor, Read, Seek, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use quick_xml::events::Event;
use quick_xml::Reader;
use regex::Regex;
use serde::{Deserialize, Serialize};
use zip::ZipArchive;

use crate::{open_regular_read, take_chars};

pub const SHEET_MAX_SHEETS: usize = 5;
pub const TBL_MAX_ROWS: usize = 200;
pub const TBL_MAX_COLS: usize = 40;
pub const TBL_MAX_CHARS: usize = 200;
pub const SHEET_TEXT_CHARS: usize = 8_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SheetExtract {
    pub body: String,
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableData {
    pub ok: bool,
    pub error: Option<String>,
    pub sheet_names: Vec<String>,
    pub current_sheet: usize,
    pub rows: Vec<Vec<String>>,
    pub truncated: bool,
    pub pics: usize,
}

impl TableData {
    fn err(msg: impl Into<String>) -> Self {
        Self {
            ok: false,
            error: Some(msg.into()),
            sheet_names: Vec::new(),
            current_sheet: 0,
            rows: Vec::new(),
            truncated: false,
            pics: 0,
        }
    }
}

fn quoted_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#""[^"]*"|\[[^\]]*\]|\\."#).unwrap())
}

fn date_char_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)[ymdhs]").unwrap())
}

fn sheet_path_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^xl/worksheets/sheet\d+\.xml$").unwrap())
}

fn tail_digits_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(\d+)$").unwrap())
}

fn is_builtin_date_fmt(fid: u32) -> bool {
    matches!(fid, 14..=22 | 27..=36 | 45..=47 | 50..=58)
}

fn is_date_fmt(code: &str) -> bool {
    if code.is_empty() {
        return false;
    }
    let cleaned = quoted_re().replace_all(code, "");
    date_char_re().is_match(&cleaned)
}

fn col_index(cell_ref: &str) -> Option<usize> {
    let mut n: usize = 0;
    for b in cell_ref.bytes() {
        match b {
            b'A'..=b'Z' => n = n * 26 + (b - b'A' + 1) as usize,
            b'a'..=b'z' => n = n * 26 + (b - b'a' + 1) as usize,
            _ => break,
        }
    }
    if n == 0 {
        None
    } else {
        Some(n - 1)
    }
}

fn format_num(text: &str) -> String {
    let Ok(f) = text.trim().parse::<f64>() else {
        return text.to_string();
    };
    if !f.is_finite() {
        return text.to_string();
    }
    if f.fract() == 0.0 && f.abs() < 1e15 {
        return format!("{}", f as i64);
    }
    if f.abs() >= 1e15 {
        return f.to_string();
    }
    let s = format!("{:.10}", f);
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s == "-0" || s.is_empty() {
        "0".to_string()
    } else {
        s.to_string()
    }
}

/// Converts days since 1970-01-01 to proleptic Gregorian `(year, month, day)`.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

fn serial_to_date(text: &str, base1904: bool) -> String {
    let Ok(v) = text.trim().parse::<f64>() else {
        return text.to_string();
    };
    if !v.is_finite() || v < -700_000.0 || v > 3_000_000.0 {
        return format_num(text);
    }
    // 1904-01-01 = -24107 days since 1970-01-01; 1899-12-30 = -25569 days since 1970-01-01.
    let epoch_days: i64 = if base1904 { -24_107 } else { -25_569 };
    let total_us = (v * 86_400_000_000.0).round() as i128;
    let total_secs = total_us.div_euclid(1_000_000);
    let day_off = total_secs.div_euclid(86_400) as i64;
    let sec_of_day = total_secs.rem_euclid(86_400) as u32;
    let hh = sec_of_day / 3600;
    let mm = (sec_of_day % 3600) / 60;
    let ss = sec_of_day % 60;

    if v < 1.0 {
        return format!("{:02}:{:02}:{:02}", hh, mm, ss);
    }
    let (year, month, day) = civil_from_days(epoch_days + day_off);
    if !(1..=9999).contains(&year) {
        return format_num(text);
    }
    if (v - v.trunc()).abs() < 1e-9 {
        format!("{:04}-{:02}-{:02}", year, month, day)
    } else {
        format!("{:04}-{:02}-{:02} {:02}:{:02}", year, month, day, hh, mm)
    }
}

fn local_name_bytes(name: &[u8]) -> &[u8] {
    match name.iter().rposition(|&b| b == b':') {
        Some(idx) => &name[idx + 1..],
        None => name,
    }
}

fn read_zip_string<R: Read + Seek>(z: &mut ZipArchive<R>, name: &str) -> Option<String> {
    let mut f = z.by_name(name).ok()?;
    let mut s = String::new();
    f.read_to_string(&mut s).ok()?;
    Some(s)
}

fn sheet_list<R: Read + Seek>(z: &mut ZipArchive<R>, all_names: &HashSet<String>) -> Vec<(String, String)> {
    let mut rels: HashMap<String, String> = HashMap::new();
    if let Some(rel_xml) = read_zip_string(z, "xl/_rels/workbook.xml.rels") {
        let mut reader = Reader::from_str(&rel_xml);
        let mut buf = Vec::new();
        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                    if local_name_bytes(e.name().as_ref()) == b"Relationship" {
                        let mut id = String::new();
                        let mut target = String::new();
                        for a in e.attributes().flatten() {
                            match local_name_bytes(a.key.as_ref()) {
                                b"Id" => {
                                    id = a.unescape_value().unwrap_or_default().into_owned();
                                }
                                b"Target" => {
                                    target = a.unescape_value().unwrap_or_default().into_owned();
                                }
                                _ => {}
                            }
                        }
                        if !id.is_empty() {
                            rels.insert(id, target);
                        }
                    }
                }
                Ok(Event::Eof) | Err(_) => break,
                _ => {}
            }
            buf.clear();
        }
    }

    let mut out = Vec::new();
    if let Some(wb_xml) = read_zip_string(z, "xl/workbook.xml") {
        let mut reader = Reader::from_str(&wb_xml);
        let mut buf = Vec::new();
        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                    if local_name_bytes(e.name().as_ref()) == b"sheet" {
                        let mut sname = String::new();
                        let mut rid = String::new();
                        for a in e.attributes().flatten() {
                            match local_name_bytes(a.key.as_ref()) {
                                b"name" => {
                                    sname = a.unescape_value().unwrap_or_default().into_owned();
                                }
                                b"id" => {
                                    rid = a.unescape_value().unwrap_or_default().into_owned();
                                }
                                _ => {}
                            }
                        }
                        let tgt = rels
                            .get(&rid)
                            .map(|s| s.trim_start_matches('/'))
                            .unwrap_or("");
                        let path = if tgt.starts_with("xl/") {
                            tgt.to_string()
                        } else if !tgt.is_empty() {
                            format!("xl/{}", tgt)
                        } else {
                            String::new()
                        };
                        if all_names.contains(&path) {
                            let label = if sname.is_empty() {
                                format!("表{}", out.len() + 1)
                            } else {
                                sname
                            };
                            out.push((label, path));
                        }
                    }
                }
                Ok(Event::Eof) | Err(_) => break,
                _ => {}
            }
            buf.clear();
        }
    }

    if out.is_empty() {
        let mut fallback: Vec<String> = all_names
            .iter()
            .filter(|n| sheet_path_re().is_match(n))
            .cloned()
            .collect();
        fallback.sort();
        for p in fallback {
            let label = format!("表{}", out.len() + 1);
            out.push((label, p));
        }
    }
    out
}

fn date1904<R: Read + Seek>(z: &mut ZipArchive<R>) -> bool {
    let Some(wb_xml) = read_zip_string(z, "xl/workbook.xml") else {
        return false;
    };
    let mut reader = Reader::from_str(&wb_xml);
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                if local_name_bytes(e.name().as_ref()) == b"workbookPr" {
                    for a in e.attributes().flatten() {
                        if local_name_bytes(a.key.as_ref()) == b"date1904" {
                            let v = a.unescape_value().unwrap_or_default();
                            return v == "1" || v == "true";
                        }
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    false
}

fn date_styles<R: Read + Seek>(z: &mut ZipArchive<R>) -> Vec<bool> {
    let Some(st_xml) = read_zip_string(z, "xl/styles.xml") else {
        return Vec::new();
    };
    let mut custom: HashMap<u32, String> = HashMap::new();
    let mut xf_fids: Vec<u32> = Vec::new();
    let mut in_cell_xfs = false;

    let mut reader = Reader::from_str(&st_xml);
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match local_name_bytes(e.name().as_ref()) {
                b"numFmt" => parse_num_fmt(&e, &mut custom),
                b"cellXfs" => in_cell_xfs = true,
                b"xf" if in_cell_xfs => xf_fids.push(parse_xf_fid(&e)),
                _ => {}
            },
            Ok(Event::Empty(e)) => match local_name_bytes(e.name().as_ref()) {
                b"numFmt" => parse_num_fmt(&e, &mut custom),
                b"xf" if in_cell_xfs => xf_fids.push(parse_xf_fid(&e)),
                _ => {}
            },
            Ok(Event::End(e)) => {
                if local_name_bytes(e.name().as_ref()) == b"cellXfs" {
                    in_cell_xfs = false;
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }

    xf_fids
        .into_iter()
        .map(|fid| {
            is_builtin_date_fmt(fid)
                || custom.get(&fid).map(|c| is_date_fmt(c)).unwrap_or(false)
        })
        .collect()
}

fn parse_num_fmt(e: &quick_xml::events::BytesStart<'_>, custom: &mut HashMap<u32, String>) {
    let mut fid: Option<u32> = None;
    let mut code = String::new();
    for a in e.attributes().flatten() {
        match local_name_bytes(a.key.as_ref()) {
            b"numFmtId" => {
                fid = a.unescape_value().ok().and_then(|v| v.parse::<u32>().ok());
            }
            b"formatCode" => {
                code = a.unescape_value().unwrap_or_default().into_owned();
            }
            _ => {}
        }
    }
    if let Some(id) = fid {
        custom.insert(id, code);
    }
}

fn parse_xf_fid(e: &quick_xml::events::BytesStart<'_>) -> u32 {
    for a in e.attributes().flatten() {
        if local_name_bytes(a.key.as_ref()) == b"numFmtId" {
            return a
                .unescape_value()
                .ok()
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(0);
        }
    }
    0
}

fn shared_strings<R: Read + Seek>(
    z: &mut ZipArchive<R>,
    need: &HashSet<usize>,
) -> HashMap<usize, String> {
    let mut out = HashMap::new();
    if need.is_empty() {
        return out;
    }
    let Ok(entry) = z.by_name("xl/sharedStrings.xml") else {
        return out;
    };
    let mut reader = Reader::from_reader(std::io::BufReader::new(entry));
    let mut buf = Vec::new();
    let mut si_idx = 0usize;
    let mut in_si = false;
    let mut want_cur = false;
    let mut in_t = false;
    let mut cur_text = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match local_name_bytes(e.name().as_ref()) {
                b"si" => {
                    in_si = true;
                    want_cur = need.contains(&si_idx);
                    cur_text.clear();
                }
                b"t" if in_si && want_cur => {
                    in_t = true;
                }
                _ => {}
            },
            Ok(Event::Empty(e)) => {
                if local_name_bytes(e.name().as_ref()) == b"si" {
                    if need.contains(&si_idx) {
                        out.insert(si_idx, String::new());
                    }
                    si_idx += 1;
                    if out.len() >= need.len() {
                        break;
                    }
                }
            }
            Ok(Event::Text(e)) if in_si && want_cur && in_t => {
                if let Ok(t) = e.unescape() {
                    cur_text.push_str(&t);
                }
            }
            Ok(Event::CData(e)) if in_si && want_cur && in_t => {
                cur_text.push_str(&String::from_utf8_lossy(e.as_ref()));
            }
            Ok(Event::End(e)) => match local_name_bytes(e.name().as_ref()) {
                b"t" => in_t = false,
                b"si" => {
                    if want_cur {
                        out.insert(si_idx, std::mem::take(&mut cur_text));
                    }
                    si_idx += 1;
                    in_si = false;
                    want_cur = false;
                    in_t = false;
                    if out.len() >= need.len() {
                        break;
                    }
                }
                _ => {}
            },
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    out
}

enum RawCell {
    Shared(usize),
    Val(String),
}

fn read_xlsx_archive<R: Read + Seek>(
    z: &mut ZipArchive<R>,
    sheet: usize,
    max_rows: usize,
    max_cols: usize,
) -> TableData {
    let all_names: HashSet<String> = (0..z.len())
        .filter_map(|i| z.name_for_index(i).map(|s| s.to_string()))
        .collect();

    let sheets = sheet_list(z, &all_names);
    if sheets.is_empty() {
        return TableData::err("这份文件里没有工作表");
    }
    let sheet_idx = sheet.min(sheets.len() - 1);
    let sheet_path = sheets[sheet_idx].1.clone();
    let styles = date_styles(z);
    let b1904 = date1904(z);

    let mut total_rows: usize = 0;
    let mut rows: Vec<Vec<(usize, RawCell)>> = Vec::new();
    let mut need: HashSet<usize> = HashSet::new();

    {
        let entry = match z.by_name(&sheet_path) {
            Ok(e) => e,
            Err(e) => return TableData::err(format!("这份 xlsx 解析不了：{}", e)),
        };
        let mut reader = Reader::from_reader(std::io::BufReader::new(entry));
        let mut buf = Vec::new();

        let mut in_row = false;
        let mut cur_cells: Vec<(usize, RawCell)> = Vec::new();
        let mut cur_ci: Option<usize> = None;
        let mut cur_t = String::new();
        let mut cur_s: usize = 0;
        let mut in_is = false;
        let mut in_is_t = false;
        let mut is_buf = String::new();
        let mut in_v = false;
        let mut has_v = false;
        let mut v_buf = String::new();

        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Start(e)) => match local_name_bytes(e.name().as_ref()) {
                    b"dimension" => {
                        for a in e.attributes().flatten() {
                            if local_name_bytes(a.key.as_ref()) == b"ref" {
                                let r = a.unescape_value().unwrap_or_default();
                                if let Some(cap) = tail_digits_re().captures(&r) {
                                    total_rows = cap[1].parse().unwrap_or(0);
                                }
                            }
                        }
                    }
                    b"row" => {
                        in_row = true;
                        cur_cells.clear();
                    }
                    b"c" if in_row => {
                        cur_ci = None;
                        cur_t.clear();
                        cur_s = 0;
                        in_is = false;
                        in_is_t = false;
                        is_buf.clear();
                        in_v = false;
                        has_v = false;
                        v_buf.clear();
                        for a in e.attributes().flatten() {
                            match local_name_bytes(a.key.as_ref()) {
                                b"r" => {
                                    let r = a.unescape_value().unwrap_or_default();
                                    cur_ci = col_index(&r).filter(|&ci| ci < max_cols);
                                }
                                b"t" => {
                                    cur_t = a.unescape_value().unwrap_or_default().into_owned();
                                }
                                b"s" => {
                                    cur_s = a
                                        .unescape_value()
                                        .ok()
                                        .and_then(|v| v.parse::<usize>().ok())
                                        .unwrap_or(0);
                                }
                                _ => {}
                            }
                        }
                    }
                    b"is" if cur_ci.is_some() => in_is = true,
                    b"t" if in_is => in_is_t = true,
                    b"v" if cur_ci.is_some() => {
                        in_v = true;
                        has_v = true;
                        v_buf.clear();
                    }
                    _ => {}
                },
                Ok(Event::Empty(e)) => {
                    if local_name_bytes(e.name().as_ref()) == b"dimension" {
                        for a in e.attributes().flatten() {
                            if local_name_bytes(a.key.as_ref()) == b"ref" {
                                let r = a.unescape_value().unwrap_or_default();
                                if let Some(cap) = tail_digits_re().captures(&r) {
                                    total_rows = cap[1].parse().unwrap_or(0);
                                }
                            }
                        }
                    } else if local_name_bytes(e.name().as_ref()) == b"row" {
                        rows.push(Vec::new());
                        if rows.len() > max_rows {
                            break;
                        }
                    }
                }
                Ok(Event::Text(e)) => {
                    if in_is && in_is_t {
                        if let Ok(t) = e.unescape() {
                            is_buf.push_str(&t);
                        }
                    } else if in_v {
                        if let Ok(t) = e.unescape() {
                            v_buf.push_str(&t);
                        }
                    }
                }
                Ok(Event::CData(e)) => {
                    if in_is && in_is_t {
                        is_buf.push_str(&String::from_utf8_lossy(e.as_ref()));
                    } else if in_v {
                        v_buf.push_str(&String::from_utf8_lossy(e.as_ref()));
                    }
                }
                Ok(Event::End(e)) => match local_name_bytes(e.name().as_ref()) {
                    b"t" => in_is_t = false,
                    b"is" => in_is = false,
                    b"v" => in_v = false,
                    b"c" => {
                        if let Some(ci) = cur_ci.take() {
                            if cur_t == "inlineStr" {
                                cur_cells.push((ci, RawCell::Val(std::mem::take(&mut is_buf))));
                            } else if has_v && !v_buf.is_empty() {
                                match cur_t.as_str() {
                                    "s" => {
                                        if let Ok(k) = v_buf.trim().parse::<usize>() {
                                            need.insert(k);
                                            cur_cells.push((ci, RawCell::Shared(k)));
                                        }
                                    }
                                    "str" | "e" => {
                                        cur_cells
                                            .push((ci, RawCell::Val(std::mem::take(&mut v_buf))));
                                    }
                                    "b" => {
                                        let bstr = if v_buf == "1" { "TRUE" } else { "FALSE" };
                                        cur_cells.push((ci, RawCell::Val(bstr.to_string())));
                                    }
                                    _ => {
                                        let is_dt = styles.get(cur_s).copied().unwrap_or(false);
                                        let formatted = if is_dt {
                                            serial_to_date(&v_buf, b1904)
                                        } else {
                                            format_num(&v_buf)
                                        };
                                        cur_cells.push((ci, RawCell::Val(formatted)));
                                    }
                                }
                            }
                        }
                    }
                    b"row" => {
                        in_row = false;
                        rows.push(std::mem::take(&mut cur_cells));
                        if rows.len() > max_rows {
                            break;
                        }
                    }
                    _ => {}
                },
                Ok(Event::Eof) => break,
                Err(e) => return TableData::err(format!("这份 xlsx 解析不了：{}", e)),
                _ => {}
            }
            buf.clear();
        }
    }

    let more = rows.len() > max_rows;
    rows.truncate(max_rows);
    let sst = shared_strings(z, &need);

    let media_and_charts = all_names
        .iter()
        .filter(|n| n.starts_with("xl/media/") || n.starts_with("xl/charts/chart"))
        .count();
    let pics = if media_and_charts > 0 {
        media_and_charts
    } else {
        all_names
            .iter()
            .filter(|n| n.starts_with("xl/drawings/") && n.ends_with(".xml"))
            .count()
    };

    let max_ci = rows
        .iter()
        .flat_map(|cells| cells.iter().map(|(ci, _)| *ci))
        .max();
    let width = max_ci.map(|m| (m + 1).min(max_cols)).unwrap_or(0);

    let mut table = Vec::with_capacity(rows.len());
    for cells in rows {
        let mut line = vec![String::new(); width];
        for (ci, val) in cells {
            if ci < width {
                let text = match val {
                    RawCell::Shared(k) => sst.get(&k).cloned().unwrap_or_default(),
                    RawCell::Val(s) => s,
                };
                line[ci] = clip_cell(text);
            }
        }
        table.push(line);
    }

    let truncated = more || total_rows > table.len();
    TableData {
        ok: true,
        error: None,
        sheet_names: sheets.into_iter().map(|(name, _)| name).collect(),
        current_sheet: sheet_idx,
        rows: table,
        truncated,
        pics,
    }
}

fn clip_cell(c: String) -> String {
    if c.chars().count() > TBL_MAX_CHARS {
        let mut s = take_chars(&c, TBL_MAX_CHARS);
        s.push('…');
        s
    } else {
        c
    }
}

/// Reads a specific worksheet from in-memory XLSX bytes.
pub fn read_xlsx_bytes(bytes: &[u8], sheet: usize, max_rows: usize, max_cols: usize) -> TableData {
    let cursor = Cursor::new(bytes);
    let mut z = match ZipArchive::new(cursor) {
        Ok(z) => z,
        Err(e) => return TableData::err(format!("打不开这份 xlsx：{}", e)),
    };
    read_xlsx_archive(&mut z, sheet, max_rows, max_cols)
}

fn extract_xlsx_with_archive<R: Read + Seek>(mut z: ZipArchive<R>) -> SheetExtract {
    let mut first = read_xlsx_archive(&mut z, 0, TBL_MAX_ROWS, TBL_MAX_COLS);
    if !first.ok {
        return SheetExtract {
            body: String::new(),
            note: Some(first.error.unwrap_or_else(|| "解析不了".to_string())),
        };
    }

    // If first sheet is empty, advance to the first non-empty sheet.
    if first.rows.is_empty() && first.sheet_names.len() > 1 {
        for i in 1..first.sheet_names.len() {
            let nxt = read_xlsx_archive(&mut z, i, TBL_MAX_ROWS, TBL_MAX_COLS);
            if nxt.ok && !nxt.rows.is_empty() {
                first = nxt;
                break;
            }
        }
    }

    let tabs_len = first.sheet_names.len();
    let first_idx = first.current_sheet;
    let first_trunc = first.truncated;
    let first_pics = first.pics;

    let mut outs = vec![first];
    if tabs_len > 1 {
        for i in 1..tabs_len.min(SHEET_MAX_SHEETS) {
            if i == first_idx {
                continue;
            }
            let nxt = read_xlsx_archive(&mut z, i, TBL_MAX_ROWS, TBL_MAX_COLS);
            if nxt.ok {
                outs.push(nxt);
            }
        }
    }

    assemble_sheet_extract(&outs, first_trunc, first_pics)
}

fn assemble_sheet_extract(outs: &[TableData], first_trunc: bool, first_pics: usize) -> SheetExtract {
    let mut texts = Vec::new();
    let mut note = String::new();
    let mut n = 0usize;

    for o in outs {
        for row in &o.rows {
            let line = row
                .iter()
                .filter(|c| !c.is_empty())
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            if !line.is_empty() {
                n += line.chars().count();
                texts.push(line);
            }
        }
        if n > SHEET_TEXT_CHARS {
            note = "超长截断".to_string();
            break;
        }
    }

    if first_trunc && note.is_empty() {
        note = format!("只索引了表头和前 {} 行", TBL_MAX_ROWS);
    }

    let body = take_chars(&texts.join("\n"), SHEET_TEXT_CHARS);
    if first_pics > 0 && body.chars().count() < 400 {
        note = format!("表体多半是图（{} 张），文字抽不出来", first_pics);
    }

    SheetExtract {
        body,
        note: if note.is_empty() { None } else { Some(note) },
    }
}

/// Extracts text cells (up to 200 rows/sheet, 5 sheets, 8000 chars) and image notes from an `.xlsx`/`.xlsm` file.
pub fn extract_xlsx(path: &Path) -> SheetExtract {
    let file = match open_regular_read(path) {
        Ok(f) => f,
        Err(e) => {
            return SheetExtract {
                body: String::new(),
                note: Some(format!("打不开这份 xlsx：{}", e)),
            };
        }
    };
    let z = match ZipArchive::new(file) {
        Ok(z) => z,
        Err(e) => {
            return SheetExtract {
                body: String::new(),
                note: Some(format!("打不开这份 xlsx：{}", e)),
            };
        }
    };
    extract_xlsx_with_archive(z)
}

/// Extracts text cells and image notes from in-memory XLSX bytes.
pub fn extract_xlsx_bytes(bytes: &[u8]) -> SheetExtract {
    let z = match ZipArchive::new(Cursor::new(bytes)) {
        Ok(z) => z,
        Err(e) => {
            return SheetExtract {
                body: String::new(),
                note: Some(format!("打不开这份 xlsx：{}", e)),
            };
        }
    };
    extract_xlsx_with_archive(z)
}

fn is_valid_utf8_prefix(head: &[u8]) -> bool {
    match std::str::from_utf8(head) {
        Ok(_) => true,
        Err(err) => err.error_len().is_none(),
    }
}

fn decode_gbk_via_iconv(bytes: &[u8]) -> Option<String> {
    let mut child = Command::new("/usr/bin/iconv")
        .args(["-f", "GBK", "-t", "UTF-8//IGNORE"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(bytes);
    }
    let out = child.wait_with_output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn decode_csv_bytes(bytes: &[u8]) -> String {
    let stripped = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    let head = &stripped[..stripped.len().min(64 * 1024)];
    if is_valid_utf8_prefix(head) {
        return String::from_utf8_lossy(stripped).into_owned();
    }
    if let Some(decoded) = decode_gbk_via_iconv(stripped) {
        return decoded;
    }
    String::from_utf8_lossy(stripped).into_owned()
}

fn sniff_delimiter(sample: &str, default_delim: u8) -> u8 {
    let sample = take_chars(sample, 4096);
    let lines: Vec<&str> = sample
        .lines()
        .filter(|l| !l.trim().is_empty())
        .take(20)
        .collect();
    if lines.is_empty() {
        return default_delim;
    }

    let candidates = [b',', b'\t', b';', b'|'];
    let mut best_delim = default_delim;
    let mut best_score: i64 = 0;

    for &delim in &candidates {
        let mut counts = Vec::with_capacity(lines.len());
        for &ln in &lines {
            let mut in_quotes = false;
            let mut c = 0usize;
            for b in ln.bytes() {
                if b == b'"' {
                    in_quotes = !in_quotes;
                } else if b == delim && !in_quotes {
                    c += 1;
                }
            }
            counts.push(c);
        }
        let non_zero = counts.iter().filter(|&&c| c > 0).count();
        if non_zero == 0 {
            continue;
        }
        let first = counts[0];
        let consistent = counts.iter().filter(|&&c| c == first && c > 0).count();
        let total: usize = counts.iter().sum();
        let score = (consistent as i64) * 1000 + (non_zero as i64) * 100 + total as i64;
        if score > best_score {
            best_score = score;
            best_delim = delim;
        }
    }

    best_delim
}

/// Reads CSV/TSV bytes into `TableData`.
pub fn read_csv_bytes(
    bytes: &[u8],
    default_delim: u8,
    max_rows: usize,
    max_cols: usize,
) -> TableData {
    let text = decode_csv_bytes(bytes);
    let delim = sniff_delimiter(&text, default_delim);
    let mut rdr = csv::ReaderBuilder::new()
        .has_headers(false)
        .delimiter(delim)
        .flexible(true)
        .from_reader(text.as_bytes());

    let mut rows = Vec::new();
    let mut more = false;
    let mut iter = rdr.records();
    for rec in iter.by_ref() {
        match rec {
            Ok(r) => {
                if rows.len() >= max_rows {
                    more = true;
                    break;
                }
                let row: Vec<String> = r
                    .iter()
                    .take(max_cols)
                    .map(|c| clip_cell(c.to_string()))
                    .collect();
                rows.push(row);
            }
            Err(e) => return TableData::err(format!("这份 csv 解析不了：{}", e)),
        }
    }

    TableData {
        ok: true,
        error: None,
        sheet_names: Vec::new(),
        current_sheet: 0,
        rows,
        truncated: more,
        pics: 0,
    }
}

/// Extracts text from CSV bytes (UTF-8 / BOM / GBK, delimiter sniffed, 200 rows / 8000 chars cap).
pub fn extract_csv(bytes: &[u8]) -> SheetExtract {
    let first = read_csv_bytes(bytes, b',', TBL_MAX_ROWS, TBL_MAX_COLS);
    if !first.ok {
        return SheetExtract {
            body: String::new(),
            note: Some(first.error.unwrap_or_else(|| "解析不了".to_string())),
        };
    }
    let trunc = first.truncated;
    assemble_sheet_extract(&[first], trunc, 0)
}

/// Extracts text from a `.csv` or `.tsv` file on disk.
pub fn extract_csv_file(path: &Path) -> SheetExtract {
    let mut file = match open_regular_read(path) {
        Ok(f) => f,
        Err(e) => {
            return SheetExtract {
                body: String::new(),
                note: Some(format!("读不了：{}", e)),
            };
        }
    };
    let mut bytes = Vec::new();
    if let Err(e) = file.read_to_end(&mut bytes) {
        return SheetExtract {
            body: String::new(),
            note: Some(format!("读不了：{}", e)),
        };
    }
    let is_tsv = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.eq_ignore_ascii_case("tsv"))
        .unwrap_or(false);
    let default_delim = if is_tsv { b'\t' } else { b',' };
    let first = read_csv_bytes(&bytes, default_delim, TBL_MAX_ROWS, TBL_MAX_COLS);
    if !first.ok {
        return SheetExtract {
            body: String::new(),
            note: Some(first.error.unwrap_or_else(|| "解析不了".to_string())),
        };
    }
    let trunc = first.truncated;
    assemble_sheet_extract(&[first], trunc, 0)
}

/// Dispatches sheet extraction by kind (`"xlsx"`, `"csv"`, `"xls"`).
pub fn extract_sheet(path: &Path, kind: &str) -> SheetExtract {
    match kind {
        "xlsx" => extract_xlsx(path),
        "csv" => extract_csv_file(path),
        "xls" => SheetExtract {
            body: String::new(),
            note: Some("老式 .xls 不是 zip 包，标准库读不了".to_string()),
        },
        _ => SheetExtract {
            body: String::new(),
            note: Some("这个格式没有表格解析器".to_string()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zip::write::SimpleFileOptions;
    use zip::ZipWriter;

    fn build_test_xlsx(
        shared: &[&str],
        sheet_xml: &str,
        extra_files: &[(&str, &[u8])],
    ) -> Vec<u8> {
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut zw = ZipWriter::new(&mut cursor);
            let opts = SimpleFileOptions::default();

            zw.start_file("xl/workbook.xml", opts).unwrap();
            zw.write_all(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"
          xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets><sheet name="明细表" sheetId="1" r:id="rId1"/></sheets>
</workbook>"#
                    .as_bytes(),
            )
            .unwrap();

            zw.start_file("xl/_rels/workbook.xml.rels", opts).unwrap();
            zw.write_all(
                br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Target="worksheets/sheet1.xml"/>
</Relationships>"#,
            )
            .unwrap();

            zw.start_file("xl/styles.xml", opts).unwrap();
            zw.write_all(
                br#"<?xml version="1.0" encoding="UTF-8"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <cellXfs count="2">
    <xf numFmtId="0"/>
    <xf numFmtId="14"/>
  </cellXfs>
</styleSheet>"#,
            )
            .unwrap();

            zw.start_file("xl/sharedStrings.xml", opts).unwrap();
            let mut sst = String::from(
                r#"<?xml version="1.0" encoding="UTF-8"?><sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">"#,
            );
            for s in shared {
                sst.push_str("<si><t>");
                sst.push_str(s);
                sst.push_str("</t></si>");
            }
            sst.push_str("</sst>");
            zw.write_all(sst.as_bytes()).unwrap();

            zw.start_file("xl/worksheets/sheet1.xml", opts).unwrap();
            zw.write_all(sheet_xml.as_bytes()).unwrap();

            for (name, data) in extra_files {
                zw.start_file(*name, opts).unwrap();
                zw.write_all(data).unwrap();
            }
            zw.finish().unwrap();
        }
        cursor.into_inner()
    }

    #[test]
    fn test_serial_to_date_and_num() {
        assert_eq!(serial_to_date("46254", false), "2026-08-20");
        assert_eq!(serial_to_date("46254.625", false), "2026-08-20 15:00");
        assert_eq!(serial_to_date("0.5", false), "12:00:00");
        assert_eq!(serial_to_date("1", true), "1904-01-02");
        assert_eq!(format_num("3.0"), "3");
        assert_eq!(format_num("0.30000000000000004"), "0.3");
    }

    #[test]
    fn test_extract_csv_truncation_and_bom() {
        let mut csv_text = String::from("\u{FEFF}姓名,数值,备注\n");
        for i in 1..=250 {
            csv_text.push_str(&format!("用户{}, {}, 测试行\n", i, i * 10));
        }
        let res = extract_csv(csv_text.as_bytes());
        assert!(res.body.starts_with("姓名 数值 备注"));
        assert!(res.body.contains("用户199"));
        assert!(!res.body.contains("用户201"));
        assert_eq!(
            res.note.as_deref(),
            Some("只索引了表头和前 200 行")
        );
    }

    #[test]
    fn test_extract_csv_char_limit() {
        let mut csv_text = String::from("标题,长文本\n");
        let chunk = "数".repeat(150);
        for i in 0..80 {
            csv_text.push_str(&format!("第{}行,{}\n", i, chunk));
        }
        let res = extract_csv(csv_text.as_bytes());
        assert_eq!(res.body.chars().count(), SHEET_TEXT_CHARS);
        assert_eq!(res.note.as_deref(), Some("超长截断"));
    }

    #[test]
    fn test_extract_xlsx_shared_inline_date_and_images() {
        let sheet_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <dimension ref="A1:D2"/>
  <sheetData>
    <row r="1">
      <c r="A1" t="s"><v>0</v></c>
      <c r="B1" t="inlineStr"><is><t>订单&amp;日期</t></is></c>
      <c r="C1" t="s"><v>1</v></c>
    </row>
    <row r="2">
      <c r="A2" t="s"><v>2</v></c>
      <c r="B2" s="1"><v>46254</v></c>
      <c r="C2"><v>99.0</v></c>
    </row>
  </sheetData>
</worksheet>"#;

        let xlsx = build_test_xlsx(
            &["商品&amp;分类", "金额", "演示款"],
            sheet_xml,
            &[],
        );
        let res = extract_xlsx_bytes(&xlsx);
        assert_eq!(res.body, "商品&分类 订单&日期 金额\n演示款 2026-08-20 99");
        assert_eq!(res.note, None);

        // With embedded media images and <400 chars text -> image note triggered.
        let xlsx_img = build_test_xlsx(
            &["商品&amp;分类", "金额", "演示款"],
            sheet_xml,
            &[
                ("xl/media/image1.png", b"fake"),
                ("xl/media/image2.png", b"fake"),
                ("xl/drawings/drawing1.xml", b"<wsDr/>"),
            ],
        );
        let res_img = extract_xlsx_bytes(&xlsx_img);
        assert_eq!(
            res_img.note.as_deref(),
            Some("表体多半是图（2 张），文字抽不出来")
        );

        // Drawing-only sheet (no xl/media/) also reports image note.
        let xlsx_draw = build_test_xlsx(
            &["商品", "金额", "演示款"],
            sheet_xml,
            &[("xl/drawings/drawing1.xml", b"<wsDr/>")],
        );
        let res_draw = extract_xlsx_bytes(&xlsx_draw);
        assert_eq!(
            res_draw.note.as_deref(),
            Some("表体多半是图（1 张），文字抽不出来")
        );
    }

    #[test]
    fn test_extract_xlsx_row_truncation() {
        let mut rows_xml = String::new();
        for r in 1..=220 {
            rows_xml.push_str(&format!(
                r#"<row r="{r}"><c r="A{r}" t="inlineStr"><is><t>行{r}</t></is></c></row>"#
            ));
        }
        let sheet_xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <dimension ref="A1:A220"/>
  <sheetData>{rows_xml}</sheetData>
</worksheet>"#
        );
        let xlsx = build_test_xlsx(&[], &sheet_xml, &[]);
        let res = extract_xlsx_bytes(&xlsx);
        assert!(res.body.contains("行200"));
        assert!(!res.body.contains("行201"));
        assert_eq!(res.note.as_deref(), Some("只索引了表头和前 200 行"));

        // Also test disk-based extract_xlsx(path).
        let p = std::env::temp_dir().join(format!(
            "amnote_test_sheet_{}.xlsx",
            std::process::id()
        ));
        std::fs::write(&p, &xlsx).unwrap();
        let disk_res = extract_xlsx(&p);
        let _ = std::fs::remove_file(&p);
        assert_eq!(disk_res, res);
    }

    #[test]
    fn test_custom_date_format_and_gbk_csv() {
        assert!(!is_date_fmt(r#"[$-804]#,##0.00"#));
        assert!(!is_date_fmt(r#""day" 0.00"#));
        assert!(is_date_fmt(r#"[$-804]yyyy"年"m"月"d"日""#));

        // GBK bytes for: "姓名,备注\n张三,测试\n"
        let gbk_bytes: &[u8] = &[
            0xd0, 0xd5, 0xc3, 0xfb, b',', 0xb1, 0xb8, 0xd7, 0xa2, b'\n',
            0xd5, 0xc5, 0xc8, 0xfd, b',', 0xb2, 0xe2, 0xca, 0xd4, b'\n',
        ];
        let res = extract_csv(gbk_bytes);
        assert_eq!(res.body, "姓名 备注\n张三 测试");
        assert_eq!(res.note, None);
    }
}
