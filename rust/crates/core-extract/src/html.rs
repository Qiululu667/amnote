use std::io::Read;
use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::{open_regular_read, take_chars};

pub const HTML_READ_BYTES: usize = 8_000_000;
pub const HTML_TEXT_CHARS: usize = 300_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HtmlExtract {
    pub body: String,
    pub title: Option<String>,
    pub note: Option<String>,
}

fn b64_run_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[A-Za-z0-9+/=_-]{2048,}").unwrap())
}

fn title_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?is)<title[^>]*>(.*?)</title>").unwrap())
}

fn tag_strip_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"<[^>]+>").unwrap())
}

fn h_space_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[ \t\u{3000}]+").unwrap())
}

fn ws_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s+").unwrap())
}

fn is_skip_tag(tag: &str) -> bool {
    matches!(tag, "script" | "style" | "noscript" | "template")
}

fn decode_html_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            if let Some(rel_semi) = s[i + 1..].find(';') {
                if rel_semi > 0 && rel_semi <= 16 {
                    let ent = &s[i + 1..i + 1 + rel_semi];
                    if let Some(decoded) = decode_one_entity(ent) {
                        out.push_str(&decoded);
                        i += rel_semi + 2;
                        continue;
                    }
                }
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn decode_one_entity(ent: &str) -> Option<String> {
    if let Some(rest) = ent.strip_prefix('#') {
        let code = if let Some(hex) = rest.strip_prefix('x').or_else(|| rest.strip_prefix('X')) {
            u32::from_str_radix(hex, 16).ok()?
        } else {
            rest.parse::<u32>().ok()?
        };
        let ch = char::from_u32(code)?;
        return Some(ch.to_string());
    }
    let mapped = match ent {
        "lt" => "<",
        "gt" => ">",
        "amp" => "&",
        "quot" => "\"",
        "apos" => "'",
        "nbsp" => "\u{00a0}",
        "copy" => "©",
        "reg" => "®",
        "trade" => "™",
        "mdash" => "—",
        "ndash" => "–",
        "hellip" => "…",
        "middot" => "·",
        "bull" => "•",
        "laquo" => "«",
        "raquo" => "»",
        "lsquo" => "‘",
        "rsquo" => "’",
        "ldquo" => "“",
        "rdquo" => "”",
        "times" => "×",
        "divide" => "÷",
        "plusmn" => "±",
        "deg" => "°",
        _ => return None,
    };
    Some(mapped.to_string())
}

/// Finds the end of a raw-text element (`<script>` or `<style>`) case-insensitively.
fn find_raw_end_tag(raw: &str, from: usize, tag: &str) -> Option<usize> {
    let bytes = raw.as_bytes();
    let tag_bytes = tag.as_bytes();
    let mut i = from;
    while i + 2 + tag_bytes.len() < bytes.len() {
        if bytes[i] == b'<' && bytes[i + 1] == b'/' {
            let candidate = &bytes[i + 2..i + 2 + tag_bytes.len()];
            if candidate.eq_ignore_ascii_case(tag_bytes) {
                let after = i + 2 + tag_bytes.len();
                if after < bytes.len()
                    && matches!(bytes[after], b'>' | b' ' | b'\t' | b'\r' | b'\n' | b'/')
                {
                    if let Some(gt) = raw[after..].find('>') {
                        return Some(after + gt + 1);
                    }
                    return Some(bytes.len());
                }
            }
        }
        i += 1;
    }
    None
}

/// Advances past an HTML tag starting at `<` (respecting quoted attribute values).
/// Returns `(end_index_exclusive, is_self_closing)`.
fn scan_tag_end(raw: &str, start: usize) -> (usize, bool) {
    let bytes = raw.as_bytes();
    let mut i = start + 1;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == b'>' {
            let mut prev = i;
            while prev > start + 1 && bytes[prev - 1].is_ascii_whitespace() {
                prev -= 1;
            }
            let self_closing = prev > start + 1 && bytes[prev - 1] == b'/';
            return (i + 1, self_closing);
        }
        i += 1;
    }
    (bytes.len(), false)
}

fn parse_html_text_chunks(raw: &str) -> Vec<String> {
    let mut buf = Vec::new();
    let mut skip_depth: usize = 0;
    let bytes = raw.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'<' {
            // Comment <!-- ... -->
            if raw[i..].starts_with("<!--") {
                if let Some(rel) = raw[i + 4..].find("-->") {
                    i = i + 4 + rel + 3;
                } else {
                    break;
                }
                continue;
            }
            // CDATA <![CDATA[ ... ]]>
            if raw[i..].starts_with("<![CDATA[") {
                if let Some(rel) = raw[i + 9..].find("]]>") {
                    if skip_depth == 0 {
                        let data = &raw[i + 9..i + 9 + rel];
                        if !data.trim().is_empty() {
                            buf.push(data.to_string());
                        }
                    }
                    i = i + 9 + rel + 3;
                } else {
                    break;
                }
                continue;
            }
            // Declaration <!...> or processing instruction <?...>
            if i + 1 < bytes.len() && (bytes[i + 1] == b'!' || bytes[i + 1] == b'?') {
                let (end, _) = scan_tag_end(raw, i);
                i = end;
                continue;
            }
            // End tag </name...>
            if i + 2 < bytes.len() && bytes[i + 1] == b'/' && bytes[i + 2].is_ascii_alphabetic() {
                let name_start = i + 2;
                let mut name_end = name_start;
                while name_end < bytes.len()
                    && (bytes[name_end].is_ascii_alphanumeric()
                        || bytes[name_end] == b'-'
                        || bytes[name_end] == b':')
                {
                    name_end += 1;
                }
                let tag = raw[name_start..name_end].to_ascii_lowercase();
                if is_skip_tag(&tag) && skip_depth > 0 {
                    skip_depth -= 1;
                }
                let (end, _) = scan_tag_end(raw, i);
                i = end;
                continue;
            }
            // Start tag <name ...>
            if i + 1 < bytes.len() && bytes[i + 1].is_ascii_alphabetic() {
                let name_start = i + 1;
                let mut name_end = name_start;
                while name_end < bytes.len()
                    && (bytes[name_end].is_ascii_alphanumeric()
                        || bytes[name_end] == b'-'
                        || bytes[name_end] == b':')
                {
                    name_end += 1;
                }
                let tag = raw[name_start..name_end].to_ascii_lowercase();
                let (end, self_closing) = scan_tag_end(raw, i);
                if !self_closing {
                    if tag == "script" || tag == "style" {
                        if let Some(after_close) = find_raw_end_tag(raw, end, &tag) {
                            i = after_close;
                            continue;
                        } else {
                            break;
                        }
                    } else if is_skip_tag(&tag) {
                        skip_depth += 1;
                    }
                }
                i = end;
                continue;
            }
            // Standalone `<` not forming a tag -> treat as literal text.
            if skip_depth == 0 {
                buf.push("<".to_string());
            }
            i += 1;
            continue;
        }

        let text_start = i;
        while i < bytes.len() && bytes[i] != b'<' {
            i += 1;
        }
        if skip_depth == 0 {
            let chunk = decode_html_entities(&raw[text_start..i]);
            if !chunk.trim().is_empty() {
                buf.push(chunk);
            }
        }
    }

    buf
}

fn extract_html_inner(raw: &str, file_size: Option<usize>) -> HtmlExtract {
    let buf = parse_html_text_chunks(raw);
    let joined = buf.join("\n");
    let no_b64 = b64_run_re().replace_all(&joined, " ");
    let text = h_space_re().replace_all(&no_b64, " ");

    let truncated = file_size.map(|sz| sz > HTML_READ_BYTES).unwrap_or(false)
        || text.chars().count() > HTML_TEXT_CHARS;
    let note = if truncated {
        Some("超长截断".to_string())
    } else {
        None
    };

    let mut body = take_chars(&text, HTML_TEXT_CHARS);

    let title_str = title_re()
        .captures(raw)
        .map(|cap| {
            let stripped = tag_strip_re().replace_all(&cap[1], " ");
            let decoded = decode_html_entities(&stripped);
            ws_re().replace_all(&decoded, " ").trim().to_string()
        })
        .unwrap_or_default();

    if !title_str.is_empty() && !body.starts_with(&title_str) {
        body = take_chars(&format!("{}\n{}", title_str, body), HTML_TEXT_CHARS);
    }

    let title = if title_str.is_empty() {
        None
    } else {
        Some(title_str)
    };

    HtmlExtract { body, title, note }
}

/// Extracts searchable plain text and `<title>` from raw HTML,
/// skipping `<script>`, `<style>`, `<template>`, `<noscript>`, and long base64 runs.
pub fn extract_html(raw: &str) -> (String, Option<String>) {
    let res = extract_html_inner(raw, None);
    (res.body, res.title)
}

/// Extracts searchable plain text, title, and truncation note from an HTML file on disk.
pub fn extract_html_file(path: &Path) -> HtmlExtract {
    let mut file = match open_regular_read(path) {
        Ok(f) => f,
        Err(e) => {
            return HtmlExtract {
                body: String::new(),
                title: None,
                note: Some(format!("读不了：{}", e)),
            };
        }
    };
    let size = file.metadata().map(|m| m.len() as usize).unwrap_or(0);
    let mut raw_bytes = Vec::with_capacity(size.min(HTML_READ_BYTES));
    if let Err(e) = (&mut file)
        .take(HTML_READ_BYTES as u64)
        .read_to_end(&mut raw_bytes)
    {
        return HtmlExtract {
            body: String::new(),
            title: None,
            note: Some(format!("读不了：{}", e)),
        };
    }
    let raw = String::from_utf8_lossy(&raw_bytes);
    extract_html_inner(&raw, Some(size))
}

/// Extracts the display title from the first line of extracted HTML text (ignored if > 80 chars).
pub fn html_title(head: &str) -> String {
    if head.is_empty() {
        return String::new();
    }
    let line = head.split('\n').next().unwrap_or("").trim();
    if line.is_empty() || line.chars().count() > 80 {
        return String::new();
    }
    line.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_html_keeps_title_and_drops_template_script_style_b64() {
        let long_b64 = "A".repeat(3000);
        let html = format!(
            r#"<!doctype html>
<html>
<head>
  <title>  产品分析  <span>看板</span>  </title>
  <style>.hidden {{ color: red; }}</style>
  <script>
    const x = "<template>fake</template>";
    if (a < b && c > d) {{ console.log("secret_script"); }}
  </script>
</head>
<body>
  <template>
    <div>模板壳里不该被搜到的词</div>
    <template><p>嵌套模板也要跳过</p></template>
  </template>
  <noscript>需要开启脚本</noscript>
  <main>
    <h1>核心结论 &amp; 建议</h1>
    <p>内嵌数据 data:image/png;base64,{long_b64} 后续正文内容</p>
  </main>
</body>
</html>"#
        );

        let (body, title) = extract_html(&html);
        assert_eq!(title.as_deref(), Some("产品分析 看板"));
        assert!(body.starts_with("产品分析 看板"));
        assert!(body.contains("核心结论 & 建议"));
        assert!(body.contains("后续正文内容"));
        assert!(!body.contains("secret_script"));
        assert!(!body.contains("color: red"));
        assert!(!body.contains("模板壳里不该被搜到的词"));
        assert!(!body.contains("嵌套模板也要跳过"));
        assert!(!body.contains("需要开启脚本"));
        assert!(!body.contains(&"A".repeat(2048)));
    }

    #[test]
    fn test_extract_html_template_only_keeps_title() {
        let html = "<html><head><title>纯模板页</title></head><body><template><p>隐藏内容</p></template></body></html>";
        let (body, title) = extract_html(html);
        assert_eq!(title.as_deref(), Some("纯模板页"));
        assert!(body.starts_with("纯模板页"));
        assert!(!body.contains("隐藏内容"));
    }

    #[test]
    fn test_html_title() {
        assert_eq!(html_title("仪表盘\n正文"), "仪表盘");
        assert_eq!(html_title(""), "");
        assert_eq!(html_title(&"长".repeat(81)), "");
        assert_eq!(html_title(&"长".repeat(80)), "长".repeat(80));
    }
}
