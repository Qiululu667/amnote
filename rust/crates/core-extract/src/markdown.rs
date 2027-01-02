use std::collections::HashSet;
use std::io::Read;
use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::{open_regular_read, take_chars};

pub const MD_MAX_BYTES: usize = 4_000_000;
pub const PV_MIN: usize = 8;
pub const PV_CAP: usize = 240;
pub const SK_MAX: usize = 14;
pub const SK_SCAN: usize = 8_000;
pub const TASK_TEXT_MAX: usize = 300;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MdExtract {
    pub body: String,
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Heading {
    pub level: usize,
    pub text: String,
    pub line: usize,
    pub offset: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocLink {
    pub kind: String,
    pub target: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snippet {
    #[serde(rename = "前")]
    pub before: String,
    #[serde(rename = "中")]
    pub matched: String,
    #[serde(rename = "后")]
    pub after: String,
    #[serde(rename = "行")]
    pub line: usize,
    #[serde(rename = "小节", skip_serializing_if = "Option::is_none")]
    pub section: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextSlice {
    #[serde(rename = "正文")]
    pub body: String,
    #[serde(rename = "行起")]
    pub line_start: usize,
    #[serde(rename = "行止")]
    pub line_end: usize,
    #[serde(rename = "行数")]
    pub total_lines: usize,
}

fn atx_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(#{1,6})[ \t]+(.*)$").unwrap())
}

fn atx_tail_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s+#+\s*$").unwrap())
}

fn fence_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(`{3,}|~{3,})").unwrap())
}

fn tag_head_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)^\s*---.*?\n---\s*").unwrap())
}

fn ver_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)_v[\d.]+").unwrap())
}

fn date8_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"_?20\d{6}").unwrap())
}

fn pv_table_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^ {0,3}\|").unwrap())
}

fn pv_link_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^ {0,3}(?:[-*+]\s+)?(?:\[[^\]]*\]\([^)]*\)|<?https?://\S+>?)[ \t]*$").unwrap()
    })
}

fn pv_date_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^ {0,3}(?:\d{4}\s*[-/.年]\s*)?\d{1,2}\s*[-/.月]\s*\d{1,2}\s*日?(?:[\s,，]*\d{1,2}:\d{2}(?::\d{2})?)?[ \t.。、·\-–—]*$",
        )
        .unwrap()
    })
}

fn pv_item_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[ \t]*(?:[-*+]|\d+[.)])[ \t]+(.*)$").unwrap())
}

fn pv_task_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\[[ xX]\][ \t]*").unwrap())
}

fn pv_fence_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^ {0,3}(`{3,}|~{3,})").unwrap())
}

fn pv_head_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^ {0,3}#{1,6}(?:[ \t]|$)").unwrap())
}

fn pv_quote_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^ {0,3}>").unwrap())
}

fn md_img_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"!\[[^\]]*\]\([^)]*\)").unwrap())
}

fn ws_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s+").unwrap())
}

fn sk_fm_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\u{feff}?\s*---[ \t]*\n[\s\S]*?\n---[ \t]*(?:\n|$)").unwrap())
}

fn sk_h_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^ {0,3}(#{1,6})[ \t]+\S").unwrap())
}

fn sk_img_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^ {0,3}!\[[^\]]*\]\([^)]*\)[ \t]*$").unwrap())
}

fn sk_list_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[ \t]*(?:[-*+]|\d+[.)])[ \t]+").unwrap())
}

fn sk_cont_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[ \t]+\S").unwrap())
}

fn sk_close_tick_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^ {0,3}`{3,}").unwrap())
}

fn sk_close_tilde_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^ {0,3}~{3,}").unwrap())
}

fn link_raw_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\[([^\]]*)\]\(([^)\s]+)[^)]*\)").unwrap())
}

fn wiki_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\[\[([^\[\]|\n]{1,80})\]\]").unwrap())
}

fn code_fence_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?sm)^\s*```.*?^\s*```\s*?$").unwrap())
}

fn inline_code_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"`[^`\n]*`").unwrap())
}

fn scheme_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^[a-z][a-z0-9+.\-]*:").unwrap())
}

fn task_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        const LEAD: &str =
            r"\t\x0b\x0c\r \u{00a0}\u{1680}\u{2000}-\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}\u{feff}";
        const GAP: &str = r" \t\u{00a0}\u{3000}";
        let pat = format!(r"^[{LEAD}]*(?:[-*+]|\d+[.)])[{LEAD}]+\[([ xX])\][{GAP}]");
        Regex::new(&pat).unwrap()
    })
}

fn lines_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*(\d+)\s*-\s*(\d+)\s*$").unwrap())
}

/// Reads UTF-8 (lossy) from a reader, converting only `\r\n` to `\n` (preserving standalone `\r`),
/// and stops at `limit` Unicode scalar values.
fn read_lf_reader<R: Read>(mut reader: R, limit: usize) -> std::io::Result<String> {
    let mut out = String::new();
    let mut char_count = 0usize;
    let mut carry_bytes = Vec::<u8>::new();
    let mut pending_cr = false;
    let mut buf = [0u8; 64 * 1024];

    let push_text = |s: &str, out: &mut String, count: &mut usize, pending_cr: &mut bool| {
        for ch in s.chars() {
            if *count >= limit {
                return;
            }
            if *pending_cr {
                if ch == '\n' {
                    out.push('\n');
                    *count += 1;
                    *pending_cr = false;
                    continue;
                } else {
                    out.push('\r');
                    *count += 1;
                    *pending_cr = false;
                    if *count >= limit {
                        return;
                    }
                }
            }
            if ch == '\r' {
                *pending_cr = true;
            } else {
                out.push(ch);
                *count += 1;
            }
        }
    };

    while char_count < limit {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        carry_bytes.extend_from_slice(&buf[..n]);
        let mut cursor = 0usize;
        while cursor < carry_bytes.len() && char_count < limit {
            match std::str::from_utf8(&carry_bytes[cursor..]) {
                Ok(valid) => {
                    push_text(valid, &mut out, &mut char_count, &mut pending_cr);
                    cursor = carry_bytes.len();
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    if valid_up_to > 0 {
                        let valid =
                            std::str::from_utf8(&carry_bytes[cursor..cursor + valid_up_to])
                                .unwrap();
                        push_text(valid, &mut out, &mut char_count, &mut pending_cr);
                        cursor += valid_up_to;
                    }
                    if let Some(err_len) = err.error_len() {
                        push_text("\u{FFFD}", &mut out, &mut char_count, &mut pending_cr);
                        cursor += err_len;
                    } else {
                        // Incomplete multi-byte UTF-8 sequence at end of chunk.
                        break;
                    }
                }
            }
        }
        if cursor > 0 {
            carry_bytes.drain(..cursor);
        }
    }

    if !carry_bytes.is_empty() && char_count < limit {
        let tail = String::from_utf8_lossy(&carry_bytes);
        push_text(&tail, &mut out, &mut char_count, &mut pending_cr);
    }
    if pending_cr && char_count < limit {
        out.push('\r');
    }
    Ok(out)
}

/// Extracts Markdown from a file on disk, normalizing only `\r\n` to `\n` and capping at `MD_MAX_BYTES`.
pub fn extract_md(path: &Path) -> MdExtract {
    let file = match open_regular_read(path) {
        Ok(f) => f,
        Err(e) => {
            return MdExtract {
                body: String::new(),
                note: Some(format!("读不了：{}", e)),
            };
        }
    };
    let size = file.metadata().map(|m| m.len() as usize).unwrap_or(0);
    match read_lf_reader(file, MD_MAX_BYTES) {
        Ok(raw) => MdExtract {
            body: raw,
            note: if size > MD_MAX_BYTES {
                Some("超长截断".to_string())
            } else {
                None
            },
        },
        Err(e) => MdExtract {
            body: String::new(),
            note: Some(format!("读不了：{}", e)),
        },
    }
}

/// Extracts Markdown from in-memory bytes, matching `extract_md` semantics.
pub fn extract_md_bytes(bytes: &[u8]) -> MdExtract {
    let body = read_lf_reader(bytes, MD_MAX_BYTES).unwrap_or_default();
    let note = if bytes.len() > MD_MAX_BYTES {
        Some("超长截断".to_string())
    } else {
        None
    };
    MdExtract { body, note }
}

/// Extracts Markdown from an in-memory string, normalizing only `\r\n` -> `\n`.
pub fn extract_md_str(raw: &str) -> MdExtract {
    extract_md_bytes(raw.as_bytes())
}

fn atx_text(s: &str) -> String {
    atx_tail_re()
        .replace(s.trim(), "")
        .trim()
        .to_string()
}

/// Extracts ATX headings from Markdown, skipping frontmatter and CommonMark fenced code blocks.
pub fn md_headings(text: &str) -> Vec<Heading> {
    let mut out = Vec::new();
    if text.is_empty() {
        return out;
    }
    let lines: Vec<&str> = text.split('\n').collect();
    let mut start = 0usize;
    let first_trim = lines[0].trim();
    if first_trim == "---" || first_trim == "+++" {
        let mark = first_trim;
        let limit = lines.len().min(200);
        for (j, ln) in lines.iter().enumerate().take(limit).skip(1) {
            if ln.trim() == mark {
                start = j + 1;
                break;
            }
        }
    }

    let mut fence = String::new();
    let mut off = 0usize;
    let f_re = fence_re();
    let a_re = atx_re();

    for (i, &ln) in lines.iter().enumerate() {
        if i >= start {
            let s = ln.trim_start();
            if let Some(cap) = f_re.captures(s) {
                let tok = &cap[1];
                if fence.is_empty() {
                    fence.push_str(tok);
                } else if tok.as_bytes()[0] == fence.as_bytes()[0] && tok.len() >= fence.len() {
                    fence.clear();
                }
            } else if fence.is_empty() {
                if let Some(cap) = a_re.captures(ln) {
                    out.push(Heading {
                        level: cap[1].len(),
                        text: atx_text(&cap[2]),
                        line: i + 1,
                        offset: off,
                    });
                }
            }
        }
        off += ln.chars().count() + 1;
    }
    out
}

fn head_at(heads: &[Heading], pos: usize) -> Option<&Heading> {
    let mut hit: Option<&Heading> = None;
    for h in heads {
        if h.offset <= pos {
            hit = Some(h);
        } else {
            break;
        }
    }
    hit
}

/// Returns up to 4 contextual match snippets for `terms`, with 1-based line numbers and optional section heading.
pub fn snippets<S: AsRef<str>>(
    body: &str,
    terms: &[S],
    per_term: usize,
    radius: usize,
    heads: Option<&[Heading]>,
) -> Vec<Snippet> {
    if body.is_empty() || terms.is_empty() || per_term == 0 {
        return Vec::new();
    }

    // Build character-to-byte index mapping for safe Unicode slicing.
    let mut char_bytes: Vec<usize> = body.char_indices().map(|(b, _)| b).collect();
    let body_char_len = char_bytes.len();
    char_bytes.push(body.len());

    // Build lowercased search string while tracking each lowercased char's source char index.
    let mut low = String::with_capacity(body.len());
    let mut low_char_bytes = Vec::<usize>::with_capacity(body_char_len + 1);
    let mut low_to_src_char = Vec::<usize>::with_capacity(body_char_len);
    for (ci, ch) in body.chars().enumerate() {
        for lc in ch.to_lowercase() {
            low_char_bytes.push(low.len());
            low_to_src_char.push(ci);
            low.push(lc);
        }
    }
    low_char_bytes.push(low.len());

    let mut out = Vec::new();
    let mut taken: Vec<usize> = Vec::new();

    for t in terms {
        let tl = t.as_ref().to_lowercase();
        if tl.is_empty() {
            continue;
        }
        let tl_chars = tl.chars().count();
        let mut search_byte = 0usize;
        let mut n = 0usize;

        while n < per_term && search_byte <= low.len() {
            let Some(rel_b) = low[search_byte..].find(&tl) else {
                break;
            };
            let match_low_byte = search_byte + rel_b;
            let lc_idx = match low_char_bytes.binary_search(&match_low_byte) {
                Ok(idx) => idx,
                Err(_) => break,
            };
            let src_start = low_to_src_char[lc_idx];
            let next_lc = lc_idx + tl_chars;
            let src_end = if next_lc < low_to_src_char.len() {
                low_to_src_char[next_lc].max(src_start + 1)
            } else {
                body_char_len
            };

            if taken.iter().any(|&a| src_start.abs_diff(a) < radius) {
                search_byte = match_low_byte + tl.len();
                continue;
            }
            taken.push(src_start);

            let a = src_start.saturating_sub(radius);
            let b = (src_end + radius).min(body_char_len);

            let before_slice = &body[char_bytes[a]..char_bytes[src_start]];
            let matched_slice = &body[char_bytes[src_start]..char_bytes[src_end]];
            let after_slice = &body[char_bytes[src_end]..char_bytes[b]];

            let mut before = String::new();
            if a > 0 {
                before.push('…');
            }
            before.push_str(&before_slice.replace('\n', " "));

            let mut after = after_slice.replace('\n', " ");
            if b < body_char_len {
                after.push('…');
            }

            let line = body[..char_bytes[src_start]]
                .bytes()
                .filter(|&byte| byte == b'\n')
                .count()
                + 1;

            let section = heads
                .and_then(|hs| head_at(hs, src_start))
                .filter(|h| !h.text.is_empty())
                .map(|h| h.text.clone());

            out.push(Snippet {
                before,
                matched: matched_slice.to_string(),
                after,
                line,
                section,
            });

            search_byte = match_low_byte + tl.len();
            n += 1;
        }
    }

    out.truncate(4);
    out
}

/// Returns the first level-1 `# ` heading within the first 400 lines after frontmatter, ignoring fenced code.
pub fn first_heading(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let stripped = tag_head_re().replacen(text, 1, "");
    let mut fence = false;
    for ln in stripped.split('\n').take(400) {
        let s = ln.trim();
        if s.starts_with("```") || s.starts_with("~~~") {
            fence = !fence;
            continue;
        }
        if fence || !s.starts_with("# ") {
            continue;
        }
        return atx_text(&s[2..]);
    }
    String::new()
}

fn splitext_stem(name: &str) -> &str {
    let sep_pos = name.rfind('/');
    let base_start = sep_pos.map(|i| i + 1).unwrap_or(0);
    let base = &name[base_start..];
    if let Some(dot) = base.rfind('.') {
        // Match Python os.path.splitext: leading dots alone are not extensions.
        if base[..dot].bytes().any(|b| b != b'.') {
            return &name[..base_start + dot];
        }
    }
    name
}

/// Replaces matches of `re` in a single left-to-right pass only when followed by `_` or end of string.
fn strip_before_underscore_or_end(s: &str, re: &Regex) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last_copied = 0usize;
    let mut search_pos = 0usize;

    while search_pos <= s.len() {
        let Some(m) = re.find_at(s, search_pos) else {
            break;
        };
        let end = m.end();
        if end == s.len() || s.as_bytes()[end] == b'_' {
            out.push_str(&s[last_copied..m.start()]);
            last_copied = end;
            search_pos = end;
        } else {
            let next_step = s[m.start()..]
                .chars()
                .next()
                .map(|c| c.len_utf8())
                .unwrap_or(1);
            search_pos = m.start() + next_step;
        }
    }
    out.push_str(&s[last_copied..]);
    out
}

/// Cleans a filename into a display title: strips extension, `_vN`, 8-digit `20YYYYMM` dates, underscores -> spaces.
pub fn clean_title(filename: &str) -> String {
    let stem = splitext_stem(filename);
    let t = strip_before_underscore_or_end(stem, ver_re());
    let t = strip_before_underscore_or_end(&t, date8_re());
    let cleaned = t
        .replace('_', " ")
        .trim_matches(&[' ', '·', '-', '—'][..])
        .to_string();
    if cleaned.is_empty() {
        stem.to_string()
    } else {
        cleaned
    }
}

fn pv_body(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut fence: Option<u8> = None;
    let f_re = pv_fence_re();
    let h_re = pv_head_re();
    let q_re = pv_quote_re();

    for line in text.split('\n') {
        let m = f_re.captures(line);
        if let Some(fc) = fence {
            if let Some(cap) = m {
                if cap[1].as_bytes()[0] == fc {
                    fence = None;
                }
            }
            continue;
        }
        if let Some(cap) = m {
            fence = Some(cap[1].as_bytes()[0]);
            continue;
        }
        if h_re.is_match(line) || q_re.is_match(line) {
            continue;
        }
        out.push(line);
    }
    out
}

fn pv_items(text: &str) -> String {
    let mut out = Vec::new();
    let i_re = pv_item_re();
    let t_re = pv_task_re();
    for line in text.split('\n') {
        let Some(cap) = i_re.captures(line.trim()) else {
            continue;
        };
        let t = t_re.replacen(cap[1].trim(), 1, "");
        let t = t.trim();
        if !t.is_empty() {
            out.push(t.to_string());
        }
    }
    out.join("、")
}

fn pv_keep(line: &str) -> bool {
    let s = line.trim();
    if s.chars().count() < PV_MIN {
        return false;
    }
    if pv_table_re().is_match(s)
        || pv_link_re().is_match(s)
        || pv_date_re().is_match(s)
        || pv_item_re().is_match(s)
    {
        return false;
    }
    s.chars().filter(|c| !c.is_whitespace()).count() >= PV_MIN
}

/// Produces the short prose preview (up to `PV_CAP` chars), falling back to joined list items.
pub fn list_preview(head: &str, kind: &str) -> String {
    let owned: String;
    let s: &str = if kind == "md" {
        let s1 = tag_head_re().replacen(head, 1, "");
        let s2 = pv_body(&s1).join("\n");
        owned = md_img_re().replace_all(&s2, " ").into_owned();
        &owned
    } else {
        head
    };

    let mut parts = Vec::new();
    let mut got = 0usize;
    let w_re = ws_re();

    for ln in s.split('\n') {
        if !pv_keep(ln) {
            continue;
        }
        let t = w_re.replace_all(ln, " ").trim().to_string();
        got += t.chars().count() + 1;
        parts.push(t);
        if got > PV_CAP {
            break;
        }
    }

    if !parts.is_empty() {
        return take_chars(&parts.join(" "), PV_CAP);
    }

    let items = pv_items(s);
    let collapsed = w_re.replace_all(&items, " ");
    take_chars(collapsed.trim(), PV_CAP)
}

fn is_sk_hr(line: &str) -> bool {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() && i < 3 && bytes[i] == b' ' {
        i += 1;
    }
    if i >= bytes.len() {
        return false;
    }
    let ch = bytes[i];
    if ch != b'-' && ch != b'*' && ch != b'_' {
        return false;
    }
    let mut count = 0usize;
    for &b in &bytes[i..] {
        if b == ch {
            count += 1;
        } else if b != b' ' && b != b'\t' {
            return false;
        }
    }
    count >= 3
}

/// Computes the deterministic Markdown block skeleton string (`h`/`p`/`l`/`t`/`c`/`i`/`q`, max 14).
pub fn skeleton_of(text: &str) -> String {
    let head = take_chars(text, SK_SCAN);
    let mut norm = String::with_capacity(head.len());
    let mut chars = head.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            norm.push('\n');
        } else {
            norm.push(ch);
        }
    }
    let s = sk_fm_re().replacen(&norm, 1, "");
    let lines: Vec<&str> = s.split('\n').collect();
    let n = lines.len();
    let mut out = String::with_capacity(SK_MAX);
    let mut i = 0usize;
    let mut h1done = false;

    let f_re = pv_fence_re();
    let h_re = sk_h_re();
    let img_re = sk_img_re();
    let q_re = pv_quote_re();
    let t_re = pv_table_re();
    let l_re = sk_list_re();
    let c_re = sk_cont_re();

    while i < n && out.len() < SK_MAX {
        let ln = lines[i];
        if ln.trim().is_empty() {
            i += 1;
            continue;
        }
        if let Some(cap) = f_re.captures(ln) {
            let close = if cap[1].as_bytes()[0] == b'`' {
                sk_close_tick_re()
            } else {
                sk_close_tilde_re()
            };
            i += 1;
            while i < n && !close.is_match(lines[i]) {
                i += 1;
            }
            i += 1;
            out.push('c');
            continue;
        }
        if is_sk_hr(ln) {
            i += 1;
            continue;
        }
        if let Some(cap) = h_re.captures(ln) {
            i += 1;
            if cap[1].len() == 1 && !h1done {
                h1done = true;
                continue;
            }
            out.push('h');
            continue;
        }
        if img_re.is_match(ln) {
            i += 1;
            out.push('i');
            continue;
        }
        if q_re.is_match(ln) {
            while i < n && q_re.is_match(lines[i]) {
                i += 1;
            }
            out.push('q');
            continue;
        }
        if t_re.is_match(ln) {
            while i < n && t_re.is_match(lines[i]) {
                i += 1;
            }
            out.push('t');
            continue;
        }
        if l_re.is_match(ln) {
            while i < n && (l_re.is_match(lines[i]) || c_re.is_match(lines[i])) {
                i += 1;
            }
            out.push('l');
            continue;
        }
        while i < n {
            let x = lines[i];
            if x.trim().is_empty() {
                break;
            }
            if f_re.is_match(x)
                || is_sk_hr(x)
                || h_re.is_match(x)
                || q_re.is_match(x)
                || t_re.is_match(x)
                || l_re.is_match(x)
                || img_re.is_match(x)
            {
                break;
            }
            i += 1;
        }
        out.push('p');
    }
    out
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_lossy(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn norm_target(src_rel: &str, raw_u: &str) -> Option<String> {
    let u = raw_u.trim();
    if u.is_empty()
        || scheme_re().is_match(u)
        || u.starts_with('#')
        || u.starts_with("//")
    {
        return None;
    }
    let u = u.split('#').next().unwrap_or("");
    let u = u.split('?').next().unwrap_or("");
    let low = u.to_lowercase();
    if !(low.ends_with(".md") || low.ends_with(".html") || low.ends_with(".htm")) {
        return None;
    }
    let decoded = percent_decode_lossy(u);
    let base = if decoded.starts_with('/') {
        ""
    } else {
        match src_rel.rfind('/') {
            Some(idx) => &src_rel[..idx],
            None => "",
        }
    };
    let combined = format!("{}/{}", base, decoded.trim_start_matches('/'));
    let mut parts: Vec<&str> = Vec::new();
    for seg in combined.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            if parts.is_empty() {
                return None;
            }
            parts.pop();
            continue;
        }
        parts.push(seg);
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

/// Extracts vault-internal Markdown links (`[text](target)`) and wiki links (`[[name]]`),
/// skipping fenced code blocks and inline code.
pub fn extract_links(rel: &str, body: &str) -> Vec<DocLink> {
    let stripped = code_fence_re().replace_all(body, "");
    let stripped = inline_code_re().replace_all(&stripped, "");
    let mut out = Vec::new();
    let mut seen: HashSet<(&'static str, String)> = HashSet::new();

    for cap in link_raw_re().captures_iter(&stripped) {
        let full = cap.get(0).unwrap();
        if full.start() > 0 && stripped.as_bytes()[full.start() - 1] == b'!' {
            continue;
        }
        let text = cap.get(1).map(|m| m.as_str()).unwrap_or("");
        let target_raw = cap.get(2).map(|m| m.as_str()).unwrap_or("");
        if let Some(tgt) = norm_target(rel, target_raw) {
            if tgt != rel && seen.insert(("路径", tgt.clone())) {
                out.push(DocLink {
                    kind: "路径".to_string(),
                    target: tgt,
                    text: take_chars(text, 80),
                });
            }
        }
    }

    for cap in wiki_re().captures_iter(&stripped) {
        let name = cap[1].trim();
        if !name.is_empty() && seen.insert(("题名", name.to_string())) {
            out.push(DocLink {
                kind: "题名".to_string(),
                target: name.to_string(),
                text: name.to_string(),
            });
        }
    }

    out
}

/// Returns true if `line` matches the task checkbox syntax.
pub fn task_is_line(line: &str) -> bool {
    task_re().is_match(line)
}

/// Returns `(byte_index, checkbox_char)` for the character inside `[ ]`/`[x]`/`[X]`.
pub fn task_match(line: &str) -> Option<(usize, char)> {
    let cap = task_re().captures(line)?;
    let g = cap.get(1)?;
    let ch = g.as_str().chars().next()?;
    Some((g.start(), ch))
}

/// Toggles the single checkbox byte in `line` to `x` (when `checked=true`) or ` ` (when `checked=false`),
/// only if `line` is a task line and currently in the opposite state.
pub fn task_toggle_char(line: &str, checked: bool) -> Option<String> {
    let (idx, cur) = task_match(line)?;
    if (cur == ' ') != checked {
        return None;
    }
    let ch = if checked { "x" } else { " " };
    let mut out = String::with_capacity(line.len());
    out.push_str(&line[..idx]);
    out.push_str(ch);
    out.push_str(&line[idx + 1..]);
    Some(out)
}

/// Extracts the full task text after `[ ] ` (strips trailing `\r` and outer whitespace).
pub fn task_body_of(line: &str) -> Option<String> {
    let m = task_re().find(line)?;
    let mut s = &line[m.end()..];
    if let Some(stripped) = s.strip_suffix('\r') {
        s = stripped;
    }
    Some(s.trim().to_string())
}

/// Extracts the task text capped at `TASK_TEXT_MAX` (300) Unicode chars.
pub fn task_text_of(line: &str) -> Option<String> {
    task_body_of(line).map(|s| take_chars(&s, TASK_TEXT_MAX))
}

/// Splits `text` on `\n`, dropping a single trailing empty element (matching Python `lines_of`).
pub fn lines_of(text: &str) -> Vec<&str> {
    let mut ls: Vec<&str> = text.split('\n').collect();
    if ls.last() == Some(&"") {
        ls.pop();
    }
    ls
}

/// Finds the 1-based inclusive `(start_line, end_line)` range for a Markdown section heading.
pub fn md_section(text: &str, want: &str) -> Option<(usize, usize)> {
    let want = want.trim();
    if want.is_empty() {
        return None;
    }
    let heads = md_headings(text);
    let mut hit: Option<&Heading> = heads.iter().find(|h| h.text == want);
    if hit.is_none() {
        let low = want.to_lowercase();
        hit = heads
            .iter()
            .find(|h| h.text.to_lowercase().starts_with(&low));
    }
    let hit = hit?;
    let mut end = lines_of(text).len();
    for h in &heads {
        if h.line > hit.line && h.level <= hit.level {
            end = h.line - 1;
            break;
        }
    }
    Some((hit.line, end.max(hit.line)))
}

/// Slices `text` by `lines="A-B"` (takes priority) or `section="<heading>"`.
pub fn text_slice(text: &str, section: &str, lines: &str) -> Result<TextSlice, &'static str> {
    let ls = lines_of(text);
    let total = ls.len();
    let mut a = if total > 0 { 1 } else { 0 };
    let mut b = total;
    let mut body = text.to_string();
    let spec = lines.trim();

    if !spec.is_empty() {
        let cap = lines_re().captures(spec).ok_or("bad_lines")?;
        let mut sa: usize = cap[1].parse().map_err(|_| "bad_lines")?;
        let mut sb: usize = cap[2].parse().map_err(|_| "bad_lines")?;
        if sa > sb {
            std::mem::swap(&mut sa, &mut sb);
        }
        sa = sa.max(1);
        if sa > total {
            return Err("out_of_range");
        }
        sb = sb.min(total);
        a = sa;
        b = sb;
        body = ls[a - 1..b].join("\n");
    } else if !section.trim().is_empty() {
        let (sa, sb) = md_section(text, section).ok_or("no_section")?;
        a = sa;
        b = sb.min(total);
        body = if a >= 1 && a <= b {
            ls[a - 1..b].join("\n")
        } else {
            String::new()
        };
    }

    Ok(TextSlice {
        body,
        line_start: a,
        line_end: b,
        total_lines: total,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_md_preserves_lone_cr() {
        let input = b"line1\r\nline2\rstill2\nline3\r\n";
        let res = extract_md_bytes(input);
        assert_eq!(res.body, "line1\nline2\rstill2\nline3\n");
        assert_eq!(res.note, None);
    }

    #[test]
    fn test_md_headings_frontmatter_and_nested_fences() {
        let doc = "\
---
title: Frontmatter
# not a heading
---
# 主标题
正文
````markdown
```bash
# 代码里的注释不是标题
```
## 还是在四反引号代码块里
````
## 打包 ##
### C#
### 目标 #1
~~~
# 波浪号代码块里的注释
~~~
## 尾声
";
        let heads = md_headings(doc);
        let simple: Vec<(usize, &str, usize)> = heads
            .iter()
            .map(|h| (h.level, h.text.as_str(), h.line))
            .collect();
        assert_eq!(
            simple,
            vec![
                (1, "主标题", 5),
                (2, "打包", 13),
                (3, "C#", 14),
                (3, "目标 #1", 15),
                (2, "尾声", 19),
            ]
        );
        // Verify char offset points exactly to the heading line start.
        for h in &heads {
            let sliced: String = doc.chars().skip(h.offset).take(1).collect();
            assert_eq!(sliced, "#");
        }
    }

    #[test]
    fn test_md_headings_unclosed_frontmatter() {
        let doc = "---\n# 正文一级标题\n";
        let heads = md_headings(doc);
        assert_eq!(heads.len(), 1);
        assert_eq!(heads[0].text, "正文一级标题");
        assert_eq!(heads[0].line, 2);
    }

    #[test]
    fn test_first_heading_and_clean_title() {
        let md = "---\nk: v\n---\n```bash\n# comment\n```\n# 真正的标题 ##\n";
        assert_eq!(first_heading(md), "真正的标题");

        assert_eq!(clean_title("周报_v2_20260825.md"), "周报");
        assert_eq!(clean_title("设计稿_v1.2_v3_20260101.md"), "设计稿");
        assert_eq!(clean_title("20260825_项目规划.md"), "项目规划");
        assert_eq!(clean_title("20260825.md"), "20260825");
        assert_eq!(clean_title(".hidden"), ".hidden");
    }

    #[test]
    fn test_md_section_and_text_slice() {
        let md = "# 文档\n简介\n## 打包\n行1\n### 细节\n行2\n## 发布\n行3\n";
        assert_eq!(md_section(md, "打包"), Some((3, 6)));
        assert_eq!(md_section(md, "发"), Some((7, 8)));
        assert_eq!(md_section(md, "不存在"), None);

        let s = text_slice(md, "打包", "").unwrap();
        assert_eq!(s.line_start, 3);
        assert_eq!(s.line_end, 6);
        assert_eq!(s.total_lines, 8);
        assert_eq!(s.body, "## 打包\n行1\n### 细节\n行2");

        // Swapped lines 5-2 -> 2-5, and lines takes priority over section.
        let s2 = text_slice(md, "不存在", "5-2").unwrap();
        assert_eq!(s2.line_start, 2);
        assert_eq!(s2.line_end, 5);
        assert_eq!(s2.body, "简介\n## 打包\n行1\n### 细节");

        assert_eq!(text_slice(md, "", "abc"), Err("bad_lines"));
        assert_eq!(text_slice(md, "", "99-100"), Err("out_of_range"));
        assert_eq!(text_slice(md, "无此节", ""), Err("no_section"));
    }

    #[test]
    fn test_extract_links_skips_code_and_images() {
        let md = "\
参考 [文档A](./sub/a.md#sec?x=1) 和 [文档B](../root.html)
图片不算 ![图](./img.png) 也不算 ![图md](./pic.md)
外链不算 [官网](https://example.com/a.md) 和 [锚点](#top)
越界不算 [越界](../../escape.md)
自链不算 [自己](./cur.md)
双链 [[会议纪要]] 和 [[会议纪要]]
行内代码 `[假链](./fake1.md) [[假双链]]`
```markdown
[假链2](./fake2.md)
[[假双链2]]
```
编码路径 [带空格](sub/hello%20world.md)
";
        let links = extract_links("dir/cur.md", md);
        assert_eq!(
            links,
            vec![
                DocLink {
                    kind: "路径".to_string(),
                    target: "dir/sub/a.md".to_string(),
                    text: "文档A".to_string(),
                },
                DocLink {
                    kind: "路径".to_string(),
                    target: "root.html".to_string(),
                    text: "文档B".to_string(),
                },
                DocLink {
                    kind: "路径".to_string(),
                    target: "dir/sub/hello world.md".to_string(),
                    text: "带空格".to_string(),
                },
                DocLink {
                    kind: "题名".to_string(),
                    target: "会议纪要".to_string(),
                    text: "会议纪要".to_string(),
                },
            ]
        );
    }

    #[test]
    fn test_task_helpers() {
        assert!(task_is_line("- [ ] 买牛奶"));
        assert!(task_is_line("  1. [X]\u{3000}全角空格待办\r"));
        assert!(!task_is_line("- [ ]")); // missing gap whitespace after ]
        assert!(!task_is_line("- [y] 不是待办"));

        assert_eq!(
            task_text_of("  1. [X]\u{3000}全角空格待办\r"),
            Some("全角空格待办".to_string())
        );

        let toggled = task_toggle_char("- [ ] 买牛奶\r", true).unwrap();
        assert_eq!(toggled, "- [x] 买牛奶\r");
        // Cannot check an already checked item.
        assert_eq!(task_toggle_char("- [x] 买牛奶", true), None);
        // Unchecking [X] turns it into space.
        assert_eq!(
            task_toggle_char("  * [X] 完成任务", false),
            Some("  * [ ] 完成任务".to_string())
        );

        // Long task body capped at 300 chars.
        let long_line = format!("- [ ] {}", "字".repeat(350));
        assert_eq!(task_body_of(&long_line).unwrap().chars().count(), 350);
        assert_eq!(task_text_of(&long_line).unwrap().chars().count(), 300);
    }

    #[test]
    fn test_list_preview() {
        let md = "\
---
tag: test
---
# 标题行跳过
> 引用行跳过
```
docker compose up -d
```
| 列1 | 列2 |
| --- | --- |
2026-08-31
https://example.com
短行
这是一段足够长的正文散文内容，用于作为首页卡片副行展示。
";
        assert_eq!(
            list_preview(md, "md"),
            "这是一段足够长的正文散文内容，用于作为首页卡片副行展示。"
        );

        // Fallback to list items when no prose exists.
        let checklist = "# 清单\n- [ ] 牛奶\n- [x] 面包\n1. 苹果\n";
        assert_eq!(list_preview(checklist, "md"), "牛奶、面包、苹果");
    }

    #[test]
    fn test_skeleton_of() {
        let md = "\
---
title: Demo
---
# 文档主标题（吞掉）

---

第一段正文。

## 小节一
![图](a.png)
> 引用一
> 引用二

| a | b |
| - | - |

- 列表1
  续行
- 列表2

```rust
fn main() {}
```
";
        assert_eq!(skeleton_of(md), "phiqtlc");
    }

    #[test]
    fn test_snippets_with_section_and_line() {
        let md = "# 总览\n开头文字\n## 排查步骤\n第一处关键字 Rust 出现于此。\n中间隔了很多很多很多很多很多很多很多很多很多很多很多很多很多很多很多很多很多很多文字。\n第二处关键字 rust 也在这里。\n";
        let heads = md_headings(md);
        let snips = snippets(md, &["rust"], 2, 12, Some(&heads));
        assert_eq!(snips.len(), 2);
        assert_eq!(snips[0].matched, "Rust");
        assert_eq!(snips[0].line, 4);
        assert_eq!(snips[0].section.as_deref(), Some("排查步骤"));
        assert_eq!(snips[1].matched, "rust");
        assert_eq!(snips[1].line, 6);
        assert_eq!(snips[1].section.as_deref(), Some("排查步骤"));

        // Verify JSON schema matches Python keys, and `小节` is omitted when None.
        let v = serde_json::to_value(&snips[0]).unwrap();
        assert_eq!(v["中"], "Rust");
        assert_eq!(v["行"], 4);
        assert_eq!(v["小节"], "排查步骤");

        let no_head_snips = snippets("纯文本里的 Rust 示例", &["rust"], 2, 12, None);
        assert_eq!(no_head_snips.len(), 1);
        let v2 = serde_json::to_value(&no_head_snips[0]).unwrap();
        assert!(v2.get("小节").is_none());
    }

    #[test]
    fn test_extract_md_from_disk_file() {
        let p = std::env::temp_dir().join(format!(
            "amnote_test_md_{}.md",
            std::process::id()
        ));
        std::fs::write(&p, b"# \xE6\xA0\x87\xE9\xA2\x98\r\nfoo\rbar\r\n").unwrap();
        let res = extract_md(&p);
        let _ = std::fs::remove_file(&p);
        assert_eq!(res.body, "# 标题\nfoo\rbar\n");
        assert_eq!(res.note, None);
    }
}
