//! 毫秒级中文 2-gram 加速精准检索 + 两档打分排序 + 多本聚合搜索。
//!
//! 当查询中存在长度 >= 2 字符的词且 `文档_bi` 就绪时，先通过 `文档_bi` 交集（合并溢出哨兵）
//! 圈定候选文档，再在内存中逐词精确子串校验（0 假阳性、0 漏检，与传统 `LIKE` 结果 100% 一致）；
//! 单字查询或老库缺少 `文档_bi` 时优雅回落 SQLite `LIKE`。

use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::Arc;

use core_extract::markdown::{clean_title, md_headings, snippets, Snippet};
use rusqlite::{types::Value as SqlValue, Connection};
use serde::{Deserialize, Serialize};

use crate::db::{connect_ro, is_bigram_index_ready, DbError};
use crate::map::{
    format_mtime_text, index_status, index_status_with_con, like_esc, since_ts, title_of,
    IndexStatus,
};
use crate::vault::{now_unix_secs, Vault, VaultRegistry};
use crate::IndexError;

/// 多本聚合搜索单本最大捞取条数（与 `portal_server.SEARCH_FETCH_MAX` 一致）。
pub const SEARCH_FETCH_MAX: usize = 2000;

/// 单次 2-gram 交集最多使用的不同 2-gram 数（保证超长查询也能在毫秒内收敛，最终由精确校验兜底）。
const MAX_QUERY_BIGRAMS: usize = 16;

/// 单本搜索选项。
#[derive(Debug, Clone)]
pub struct SearchOptions {
    pub query: String,
    pub limit: usize,
    pub offset: usize,
    pub subdir: String,
    pub types: Vec<String>,
    pub since: Option<String>,
    pub sort: String,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            query: String::new(),
            limit: 60,
            offset: 0,
            subdir: String::new(),
            types: Vec::new(),
            since: None,
            sort: "score".to_string(),
        }
    }
}

/// 跨多本聚合搜索选项。
#[derive(Debug, Clone)]
pub struct SearchAllOptions {
    pub query: String,
    pub limit: usize,
    pub offset: usize,
    pub subdir: String,
    pub nb: String,
    pub types: Vec<String>,
    pub since: Option<String>,
    pub sort: String,
}

impl Default for SearchAllOptions {
    fn default() -> Self {
        Self {
            query: String::new(),
            limit: 200,
            offset: 0,
            subdir: String::new(),
            nb: String::new(),
            types: Vec::new(),
            since: None,
            sort: "score".to_string(),
        }
    }
}

/// 单条搜索命中记录（字段名与 `fulltext.py` / `portal_server.py` 100% 对齐）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchHit {
    #[serde(rename = "路径")]
    pub path: String,
    #[serde(rename = "类型")]
    pub kind: String,
    #[serde(rename = "命中数")]
    pub hits: usize,
    #[serde(rename = "备注")]
    pub note: String,
    #[serde(rename = "片段")]
    pub snippets: Vec<Snippet>,
    #[serde(rename = "档")]
    pub tier: u8,
    #[serde(rename = "改于")]
    pub modified_at: String,
    #[serde(rename = "分数")]
    pub score: f64,
    #[serde(rename = "大小")]
    pub size: u64,
    #[serde(rename = "标题", skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(rename = "本", skip_serializing_if = "Option::is_none")]
    pub notebook: Option<String>,
}

/// 搜索响应对象（字段名与 `fulltext.py` / `portal_server.py` 100% 对齐）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResult {
    pub ok: bool,
    #[serde(rename = "状态")]
    pub status: IndexStatus,
    #[serde(rename = "结果")]
    pub results: Vec<SearchHit>,
    #[serde(rename = "总命中")]
    pub total: usize,
    #[serde(rename = "偏移")]
    pub offset: usize,
}

#[derive(Debug, Clone)]
struct CandidateRow {
    rel: String,
    kind: String,
    body: String,
    note: String,
    mtime: f64,
    size: u64,
}

struct ScoredRow {
    rel: String,
    kind: String,
    hits: usize,
    note: String,
    tier: u8,
    score: f64,
    size: u64,
    rank: f64,
    mtime: f64,
    body: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TermCaseMode {
    /// 查询词全为大小写无关字符（CJK 汉字/标点、ASCII 数字/符号等），零 lowercase 拷贝。
    CaseInvariant,
    /// 查询词含 ASCII 字母但不含非 ASCII 大小写字母，最多一次字节级 `to_ascii_lowercase()`。
    AsciiOnly,
    /// 查询词含非 ASCII 大小写字母（如 `CAFÉ`），走完整 Unicode 规整。
    FullUnicode,
}

#[inline]
fn is_case_invariant_char(c: char) -> bool {
    (c.is_ascii() && !c.is_ascii_alphabetic())
        || matches!(
            c,
            '\u{3000}'..='\u{303F}'
                | '\u{3400}'..='\u{4DBF}'
                | '\u{4E00}'..='\u{9FFF}'
                | '\u{F900}'..='\u{FAFF}'
        )
}

#[inline]
fn is_sqlite_like_safe_term(term: &str) -> bool {
    term.chars()
        .all(|c| is_case_invariant_char(c) || c.is_ascii_alphabetic())
}

fn classify_terms(terms: &[&str]) -> TermCaseMode {
    let mut has_ascii_alpha = false;
    for &t in terms {
        for c in t.chars() {
            if is_case_invariant_char(c) {
                continue;
            }
            if c.is_ascii_alphabetic() {
                has_ascii_alpha = true;
            } else {
                return TermCaseMode::FullUnicode;
            }
        }
    }
    if has_ascii_alpha {
        TermCaseMode::AsciiOnly
    } else {
        TermCaseMode::CaseInvariant
    }
}

#[inline]
fn cow_ascii_lower(s: &str) -> Cow<'_, str> {
    if s.bytes().any(|b| b.is_ascii_uppercase()) {
        Cow::Owned(s.to_ascii_lowercase())
    } else {
        Cow::Borrowed(s)
    }
}

#[inline]
fn slice_first_chars(s: &str, max_chars: usize) -> &str {
    if s.len() <= max_chars {
        return s;
    }
    match s.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => &s[..byte_idx],
        None => s,
    }
}

/// 单本全文搜索（优先走 2-gram 倒排加速 + 精确内存校验，必要时自动回落 `LIKE`）。
pub fn search(vault: &Vault, opts: &SearchOptions) -> Result<SearchResult, IndexError> {
    search_inner(vault, opts, false, false)
}

/// 强制走传统 SQLite `LIKE` 的单本搜索（用于单测验证 2-gram 加速结果与 `LIKE` 100% 逐条一致）。
pub fn search_like_only(vault: &Vault, opts: &SearchOptions) -> Result<SearchResult, IndexError> {
    search_inner(vault, opts, true, false)
}

fn search_inner(
    vault: &Vault,
    opts: &SearchOptions,
    force_like: bool,
    with_title: bool,
) -> Result<SearchResult, IndexError> {
    let terms: Vec<&str> = opts.query.split_whitespace().collect();
    let off = opts.offset;
    let limit = opts.limit;
    let sub = opts.subdir.trim().trim_matches('/');
    let mut kinds: Vec<String> = opts
        .types
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    kinds.sort();
    kinds.dedup();

    // `since` 校验排在空词返回之前，与 `fulltext.py` 保持一致
    let floor = since_ts(opts.since.as_deref()).map_err(IndexError::InvalidSince)?;

    if terms.is_empty() {
        return Ok(SearchResult {
            ok: true,
            status: index_status(vault, false),
            results: Vec::new(),
            total: 0,
            offset: off,
        });
    }

    let con = match connect_ro(vault) {
        Ok(c) => c,
        Err(DbError::NotFound(_)) => {
            return Ok(SearchResult {
                ok: true,
                status: index_status(vault, false),
                results: Vec::new(),
                total: 0,
                offset: off,
            });
        }
        Err(e) => return Err(IndexError::from(e)),
    };

    let st = index_status_with_con(vault, &con, false);

    let case_mode = classify_terms(&terms);
    let query_bigrams = if force_like || case_mode == TermCaseMode::FullUnicode {
        Vec::new()
    } else {
        collect_query_bigrams(&terms)
    };

    let used_bigrams = !query_bigrams.is_empty() && is_bigram_index_ready(&con);
    let raw_rows = if used_bigrams {
        fetch_candidates_via_bigrams(&con, &query_bigrams, floor, &kinds, sub)?
    } else {
        fetch_candidates_via_like(&con, &terms, floor, &kinds, sub)?
    };
    drop(con);

    let terms_ci: Vec<String> = match case_mode {
        TermCaseMode::AsciiOnly => terms.iter().map(|t| t.to_ascii_lowercase()).collect(),
        TermCaseMode::CaseInvariant | TermCaseMode::FullUnicode => Vec::new(),
    };
    let terms_uni: Vec<String> = match case_mode {
        TermCaseMode::FullUnicode => terms.iter().map(|t| t.to_lowercase()).collect(),
        _ => Vec::new(),
    };
    let now = now_unix_secs();

    let mut scored: Vec<ScoredRow> = Vec::with_capacity(raw_rows.len());
    for row in raw_rows {
        let (n_body, n_name, any_in_folder, all_in_name) = match case_mode {
            TermCaseMode::CaseInvariant => {
                let Some(stats) =
                    filter_and_count_single_pass(&row.body, &row.rel, &terms, used_bigrams)
                else {
                    continue;
                };
                stats
            }
            TermCaseMode::AsciiOnly => {
                let body_low = cow_ascii_lower(&row.body);
                let rel_low = cow_ascii_lower(&row.rel);
                let Some(stats) = filter_and_count_single_pass_owned(
                    body_low.as_ref(),
                    rel_low.as_ref(),
                    &terms_ci,
                    used_bigrams,
                ) else {
                    continue;
                };
                stats
            }
            TermCaseMode::FullUnicode => {
                let body_low = row.body.to_lowercase();
                let rel_low = row.rel.to_lowercase();
                let Some(stats) = filter_and_count_single_pass_owned(
                    &body_low,
                    &rel_low,
                    &terms_uni,
                    true,
                ) else {
                    continue;
                };
                stats
            }
        };

        let fresh = 1.0 / (1.0 + (now - row.mtime).max(0.0) / (30.0 * 86400.0));
        let mut score = (n_body as f64).ln_1p()
            + if n_name > 0 { 2.0 } else { 0.0 }
            + if any_in_folder { 0.6 } else { 0.0 }
            + 1.2 * fresh;

        let (tier, rank) = if all_in_name {
            score += 10.0;
            (1u8, row.mtime)
        } else {
            (2u8, score)
        };

        scored.push(ScoredRow {
            rel: row.rel,
            kind: row.kind,
            hits: n_body + n_name,
            note: row.note,
            tier,
            score: (score * 100.0).round() / 100.0,
            size: row.size,
            rank,
            mtime: row.mtime,
            body: row.body,
        });
    }

    if opts.sort.eq_ignore_ascii_case("mtime") {
        scored.sort_by(|a, b| b.mtime.total_cmp(&a.mtime).then_with(|| a.rel.cmp(&b.rel)));
    } else {
        scored.sort_by(|a, b| {
            a.tier
                .cmp(&b.tier)
                .then_with(|| b.rank.total_cmp(&a.rank))
                .then_with(|| a.rel.cmp(&b.rel))
        });
    }

    let total = scored.len();
    let end = off.saturating_add(limit).min(total);
    let page = if off < end {
        scored.drain(off..end).collect::<Vec<_>>()
    } else {
        Vec::new()
    };

    let generic_titles = if with_title && !page.is_empty() {
        Some(vault.config().generic_titles)
    } else {
        None
    };

    let mut results = Vec::with_capacity(page.len());
    for item in page {
        let frags = match case_mode {
            TermCaseMode::CaseInvariant => {
                extract_snippets_fast(&item.body, &terms, item.kind == "md", false)
            }
            TermCaseMode::AsciiOnly => {
                let needles: Vec<&str> = terms_ci.iter().map(String::as_str).collect();
                extract_snippets_fast(&item.body, &needles, item.kind == "md", true)
            }
            TermCaseMode::FullUnicode => {
                if item.kind == "md" {
                    let heads = md_headings(&item.body);
                    snippets(&item.body, &terms, 2, 42, Some(&heads))
                } else {
                    snippets(&item.body, &terms, 2, 42, None)
                }
            }
        };
        let title = if let Some(ref generic) = generic_titles {
            if matches!(item.kind.as_str(), "md" | "html") {
                let head = slice_first_chars(&item.body, 4000);
                Some(title_of(&item.rel, head, &item.kind, generic))
            } else {
                let fname = item.rel.rsplit('/').next().unwrap_or(&item.rel);
                Some(clean_title(fname))
            }
        } else {
            None
        };
        results.push(SearchHit {
            path: item.rel,
            kind: item.kind,
            hits: item.hits,
            note: item.note,
            snippets: frags,
            tier: item.tier,
            modified_at: format_mtime_text(item.mtime),
            score: item.score,
            size: item.size,
            title,
            notebook: None,
        });
    }

    Ok(SearchResult {
        ok: true,
        status: st,
        results,
        total,
        offset: off,
    })
}

/// 单趟合并精确子串校验与词频/文件名/目录命中统计（零多余扫描与堆分配）。
#[inline]
fn filter_and_count_single_pass(
    body: &str,
    rel: &str,
    terms: &[&str],
    need_filter: bool,
) -> Option<(usize, usize, bool, bool)> {
    let (folder, name) = match rel.rfind('/') {
        Some(idx) => (&rel[..idx], &rel[idx + 1..]),
        None => ("", rel),
    };
    let mut n_body = 0usize;
    let mut n_name = 0usize;
    let mut any_in_folder = false;
    let mut all_in_name = true;

    for &t in terms {
        let c_body = body.matches(t).count();
        let c_name = name.matches(t).count();
        let in_folder = !folder.is_empty() && folder.contains(t);
        if need_filter && c_body == 0 && c_name == 0 && !in_folder && !rel.contains(t) {
            return None;
        }
        n_body += c_body;
        n_name += c_name;
        if c_name == 0 {
            all_in_name = false;
        }
        if in_folder {
            any_in_folder = true;
        }
    }
    Some((n_body, n_name, any_in_folder, all_in_name))
}

#[inline]
fn filter_and_count_single_pass_owned(
    body: &str,
    rel: &str,
    terms: &[String],
    need_filter: bool,
) -> Option<(usize, usize, bool, bool)> {
    let (folder, name) = match rel.rfind('/') {
        Some(idx) => (&rel[..idx], &rel[idx + 1..]),
        None => ("", rel),
    };
    let mut n_body = 0usize;
    let mut n_name = 0usize;
    let mut any_in_folder = false;
    let mut all_in_name = true;

    for t in terms {
        let ts = t.as_str();
        let c_body = body.matches(ts).count();
        let c_name = name.matches(ts).count();
        let in_folder = !folder.is_empty() && folder.contains(ts);
        if need_filter && c_body == 0 && c_name == 0 && !in_folder && !rel.contains(ts) {
            return None;
        }
        n_body += c_body;
        n_name += c_name;
        if c_name == 0 {
            all_in_name = false;
        }
        if in_folder {
            any_in_folder = true;
        }
    }
    Some((n_body, n_name, any_in_folder, all_in_name))
}

/// 零多余表分配的上下文片段提取（`CaseInvariant` / `AsciiOnly` 快速路径，
/// 输出与 `core_extract::markdown::snippets(..., 2, 42, ...)` 逐字一致）。
pub(crate) fn extract_snippets_fast(
    body: &str,
    needles: &[&str],
    is_md: bool,
    ascii_ci: bool,
) -> Vec<Snippet> {
    const PER_TERM: usize = 2;
    const RADIUS: usize = 42;
    const MAX_SNIPPETS: usize = 4;

    if body.is_empty() || needles.is_empty() {
        return Vec::new();
    }

    let haystack: Cow<'_, str> = if ascii_ci {
        cow_ascii_lower(body)
    } else {
        Cow::Borrowed(body)
    };
    let hay = haystack.as_ref();

    let mut raw_hits: Vec<(usize, Snippet)> = Vec::with_capacity(MAX_SNIPPETS);
    let mut taken: Vec<usize> = Vec::with_capacity(MAX_SNIPPETS);

    for &tl in needles {
        if raw_hits.len() >= MAX_SNIPPETS {
            break;
        }
        if tl.is_empty() {
            continue;
        }
        let mut search_byte = 0usize;
        let mut n = 0usize;

        while n < PER_TERM && raw_hits.len() < MAX_SNIPPETS && search_byte <= hay.len() {
            let Some(rel_b) = hay[search_byte..].find(tl) else {
                break;
            };
            let match_start = search_byte + rel_b;
            let match_end = match_start + tl.len();
            let src_start = count_utf8_chars(&body[..match_start]);

            if taken.iter().any(|&a| src_start.abs_diff(a) < RADIUS) {
                search_byte = match_end;
                continue;
            }
            taken.push(src_start);

            let (a_byte, has_prefix) = step_back_chars(&body[..match_start], RADIUS);
            let (b_byte, has_suffix) = step_fwd_chars(body, match_end, RADIUS);

            let before_slice = &body[a_byte..match_start];
            let matched_slice = &body[match_start..match_end];
            let after_slice = &body[match_end..b_byte];

            let mut before = String::with_capacity(before_slice.len() + if has_prefix { 3 } else { 0 });
            if has_prefix {
                before.push('…');
            }
            push_newlines_as_spaces(&mut before, before_slice);

            let mut after = String::with_capacity(after_slice.len() + if has_suffix { 3 } else { 0 });
            push_newlines_as_spaces(&mut after, after_slice);
            if has_suffix {
                after.push('…');
            }

            let line = body[..match_start]
                .bytes()
                .filter(|&byte| byte == b'\n')
                .count()
                + 1;

            raw_hits.push((
                match_start,
                Snippet {
                    before,
                    matched: matched_slice.to_string(),
                    after,
                    line,
                    section: None,
                },
            ));

            search_byte = match_end;
            n += 1;
        }
    }

    if is_md && !raw_hits.is_empty() {
        let max_byte = raw_hits.iter().map(|(b, _)| *b).max().unwrap_or(0);
        let heads = md_headings_up_to_byte(body, max_byte);
        if !heads.is_empty() {
            for (match_byte, snip) in &mut raw_hits {
                let mut found: Option<&str> = None;
                for (h_byte, h_text) in &heads {
                    if *h_byte <= *match_byte {
                        found = Some(h_text.as_str());
                    } else {
                        break;
                    }
                }
                snip.section = found.filter(|s| !s.is_empty()).map(str::to_string);
            }
        }
    }

    raw_hits.into_iter().map(|(_, s)| s).collect()
}

#[inline]
fn count_utf8_chars(s: &str) -> usize {
    s.bytes().filter(|&b| (b & 0xC0) != 0x80).count()
}

#[inline]
fn step_back_chars(prefix: &str, radius: usize) -> (usize, bool) {
    if radius == 0 {
        return (prefix.len(), !prefix.is_empty());
    }
    let mut it = prefix.char_indices().rev();
    let mut start_b = 0usize;
    for step in 0..radius {
        match it.next() {
            Some((bi, _)) => {
                start_b = bi;
                if step + 1 == radius {
                    return (start_b, it.next().is_some());
                }
            }
            None => return (0, false),
        }
    }
    (start_b, false)
}

#[inline]
fn step_fwd_chars(body: &str, from_byte: usize, radius: usize) -> (usize, bool) {
    let suffix = &body[from_byte..];
    match suffix.char_indices().nth(radius) {
        Some((bi, _)) => (from_byte + bi, true),
        None => (body.len(), false),
    }
}

#[inline]
fn push_newlines_as_spaces(out: &mut String, s: &str) {
    if !s.as_bytes().contains(&b'\n') {
        out.push_str(s);
        return;
    }
    for (i, part) in s.split('\n').enumerate() {
        if i > 0 {
            out.push(' ');
        }
        out.push_str(part);
    }
}

/// 仅扫描到 `max_byte` 为止的无正则 Markdown ATX 标题抽取（与 `core_extract::markdown::md_headings` 严格等价）。
fn md_headings_up_to_byte(text: &str, max_byte: usize) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    if text.is_empty() {
        return out;
    }

    let mut start_line = 0usize;
    let mut lines_iter = text.split('\n');
    if let Some(first_ln) = lines_iter.next() {
        let first_trim = first_ln.trim();
        if first_trim == "---" || first_trim == "+++" {
            let mark = first_trim;
            for (idx_minus_1, ln) in lines_iter.take(199).enumerate() {
                if ln.trim() == mark {
                    start_line = idx_minus_1 + 2;
                    break;
                }
            }
        }
    }

    let mut fence: Option<(u8, usize)> = None;
    let mut byte_off = 0usize;

    for (i, ln) in text.split('\n').enumerate() {
        if byte_off > max_byte {
            break;
        }
        if i >= start_line {
            let trimmed = ln.trim_start();
            if let Some((fc, flen)) = parse_fence_prefix(trimmed) {
                match fence {
                    None => fence = Some((fc, flen)),
                    Some((cur_c, cur_len)) if fc == cur_c && flen >= cur_len => {
                        fence = None;
                    }
                    _ => {}
                }
            } else if fence.is_none() {
                if let Some(title) = parse_atx_heading_line(ln) {
                    out.push((byte_off, title));
                }
            }
        }
        byte_off = byte_off.saturating_add(ln.len() + 1);
    }
    out
}

#[inline]
fn parse_fence_prefix(s: &str) -> Option<(u8, usize)> {
    let bytes = s.as_bytes();
    let &first = bytes.first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let len = bytes.iter().take_while(|&&b| b == first).count();
    if len >= 3 {
        Some((first, len))
    } else {
        None
    }
}

#[inline]
fn parse_atx_heading_line(ln: &str) -> Option<String> {
    let bytes = ln.as_bytes();
    let hashes = bytes.iter().take_while(|&&b| b == b'#').count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    let rest = &bytes[hashes..];
    let ws = rest.iter().take_while(|&&b| b == b' ' || b == b'\t').count();
    if ws == 0 {
        return None;
    }
    let t = ln[hashes + ws..].trim();
    let no_hash = t.trim_end_matches('#');
    if no_hash.len() < t.len() {
        let no_ws = no_hash.trim_end();
        if no_ws.len() < no_hash.len() {
            return Some(no_ws.to_string());
        }
    }
    Some(t.to_string())
}

/// 跨多本聚合搜索（与 `portal_server.search_view` 口径一致，自动加前缀、补 `本` 与 `标题`）。
pub fn search_all(
    registry: &VaultRegistry,
    opts: &SearchAllOptions,
    lang: core_i18n::Lang,
) -> Result<SearchResult, IndexError> {
    let limit = opts.limit.clamp(1, 500);
    let off = opts.offset.min(SEARCH_FETCH_MAX);
    let per_vault_limit = off.saturating_add(limit).min(SEARCH_FETCH_MAX);

    let (only, sub) = registry.resolve_dir(&opts.subdir);
    let which: Vec<Arc<Vault>> = if let Some(v) = only {
        if !v.is_online() {
            let n = v.name();
            return Err(IndexError::Msg(core_i18n::tf(
                lang,
                "笔记本「{n}」现在找不到，它的文件夹可能被挪走了",
                &[("n", &n)],
            )));
        }
        vec![v]
    } else {
        registry.pick_notebooks(&opts.nb)
    };

    let is_multi = registry.is_multi();

    // 单本快速路径：直接下推 offset/limit，在内存中一次性生成标题，彻底省去二次查库与多余切片
    if which.len() == 1 {
        let v = &which[0];
        let per_opts = SearchOptions {
            query: opts.query.clone(),
            limit,
            offset: off,
            subdir: sub,
            types: opts.types.clone(),
            since: opts.since.clone(),
            sort: opts.sort.clone(),
        };
        let mut res = match search_inner(v, &per_opts, false, true) {
            Ok(r) => r,
            Err(IndexError::InvalidSince(s)) => return Err(IndexError::InvalidSince(s)),
            Err(_) => SearchResult {
                ok: true,
                status: index_status(v, false),
                results: Vec::new(),
                total: 0,
                offset: off,
            },
        };
        if is_multi {
            let vname = v.name();
            for hit in &mut res.results {
                hit.path = registry.out_path(v, &hit.path);
                hit.notebook = Some(vname.clone());
            }
        }
        return Ok(res);
    }

    let per_opts = SearchOptions {
        query: opts.query.clone(),
        limit: per_vault_limit,
        offset: 0,
        subdir: sub,
        types: opts.types.clone(),
        since: opts.since.clone(),
        sort: opts.sort.clone(),
    };

    let mut items: Vec<SearchHit> = Vec::new();
    let mut total = 0usize;
    let mut first_status: Option<IndexStatus> = None;

    for v in &which {
        let res = match search_inner(v, &per_opts, false, true) {
            Ok(r) => r,
            Err(IndexError::InvalidSince(s)) => return Err(IndexError::InvalidSince(s)),
            Err(_) => SearchResult {
                ok: true,
                status: index_status(v, false),
                results: Vec::new(),
                total: 0,
                offset: 0,
            },
        };
        total += res.total;
        if first_status.is_none() {
            first_status = Some(res.status);
        }
        let vname = if is_multi { Some(v.name()) } else { None };
        for mut hit in res.results {
            hit.path = registry.out_path(v, &hit.path);
            if let Some(ref nb_name) = vname {
                hit.notebook = Some(nb_name.clone());
            }
            items.push(hit);
        }
    }

    if which.len() > 1 {
        if opts.sort.eq_ignore_ascii_case("mtime") {
            items.sort_by(|a, b| {
                cmp_mtime_desc(&a.modified_at, &b.modified_at).then_with(|| a.path.cmp(&b.path))
            });
        } else {
            items.sort_by(|a, b| {
                a.tier
                    .cmp(&b.tier)
                    .then_with(|| b.score.total_cmp(&a.score))
                    .then_with(|| cmp_mtime_desc(&a.modified_at, &b.modified_at))
                    .then_with(|| a.path.cmp(&b.path))
            });
        }
    }

    let end = off.saturating_add(limit).min(items.len());
    let hits = if off < end {
        items.drain(off..end).collect::<Vec<_>>()
    } else {
        Vec::new()
    };

    Ok(SearchResult {
        ok: true,
        status: first_status.unwrap_or_else(IndexStatus::unbuilt),
        results: hits,
        total,
        offset: off,
    })
}

/// 从多词查询中轮流抽取去重的 2-gram（ASCII 小写归一化）。
fn collect_query_bigrams(terms: &[&str]) -> Vec<String> {
    let mut per_term: Vec<Vec<String>> = Vec::new();
    for &term in terms {
        let chars: Vec<char> = term.chars().map(|c| c.to_ascii_lowercase()).collect();
        if chars.len() < 2 {
            continue;
        }
        let mut bgs = Vec::with_capacity(chars.len() - 1);
        for w in chars.windows(2) {
            let mut s = String::with_capacity(8);
            s.push(w[0]);
            s.push(w[1]);
            bgs.push(s);
        }
        per_term.push(bgs);
    }

    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<String> = Vec::new();
    let mut round = 0usize;
    while out.len() < MAX_QUERY_BIGRAMS {
        let mut progressed = false;
        for bgs in &per_term {
            if let Some(bg) = bgs.get(round) {
                progressed = true;
                if seen.insert(bg.clone()) {
                    out.push(bg.clone());
                    if out.len() >= MAX_QUERY_BIGRAMS {
                        break;
                    }
                }
            }
        }
        if !progressed {
            break;
        }
        round += 1;
    }
    out
}

/// 利用 `文档_bi`（`PRIMARY KEY(词, id) WITHOUT ROWID`）毫秒级求交集并拉取候选文档。
fn fetch_candidates_via_bigrams(
    con: &Connection,
    bigrams: &[String],
    floor: Option<f64>,
    kinds: &[String],
    sub: &str,
) -> rusqlite::Result<Vec<CandidateRow>> {
    // 1. 2-gram 交集（SQLite 在 WITHOUT ROWID 有序主键上做归并求交）
    let mut ids: Vec<i64> = if bigrams.len() == 1 {
        let mut stmt = con.prepare("SELECT id FROM 文档_bi WHERE 词 = ?1")?;
        let out = stmt
            .query_map([bigrams[0].as_str()], |r| r.get::<_, i64>(0))?
            .filter_map(Result::ok)
            .collect();
        out
    } else {
        let sql = vec!["SELECT id FROM 文档_bi WHERE 词 = ?"; bigrams.len()]
            .join(" INTERSECT ");
        let mut stmt = con.prepare(&sql)?;
        let out = stmt
            .query_map(rusqlite::params_from_iter(bigrams.iter()), |r| {
                r.get::<_, i64>(0)
            })?
            .filter_map(Result::ok)
            .collect();
        out
    };

    // 2. 并入超长文档溢出哨兵（常规库为空，PK 点查 < 0.01ms，彻底杜绝漏检）
    let mut over_stmt = con.prepare("SELECT id FROM 文档_bi WHERE 词 = ''")?;
    let over_ids: Vec<i64> = over_stmt
        .query_map([], |r| r.get::<_, i64>(0))?
        .filter_map(Result::ok)
        .collect();
    if !over_ids.is_empty() {
        ids.extend(over_ids);
        ids.sort_unstable();
        ids.dedup();
    }

    if ids.is_empty() {
        return Ok(Vec::new());
    }

    // 3. 分批按 id 回表拉取文档（同时把 mtime / 类型 / 目录过滤下沉到 SQL）
    let mut out = Vec::new();
    for chunk in ids.chunks(400) {
        let placeholders = vec!["?"; chunk.len()].join(",");
        let mut clauses = vec![format!("i.id IN ({placeholders})")];
        let mut bind_vals: Vec<SqlValue> = chunk.iter().map(|&id| SqlValue::Integer(id)).collect();
        append_common_filters("d.", &mut clauses, &mut bind_vals, floor, kinds, sub);
        let sql = format!(
            "SELECT d.路径, d.类型, d.正文, d.备注, d.mtime, d.大小 \
             FROM 文档_id i JOIN 文档 d ON d.路径 = i.路径 \
             WHERE {}",
            clauses.join(" AND ")
        );
        let mut stmt = con.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(bind_vals), map_candidate_row)?;
        for row in rows.flatten() {
            out.push(row);
        }
    }
    Ok(out)
}

/// 传统 SQLite `LIKE` 查询路径（供单字查询、含非 ASCII 大小写字母的 FullUnicode 查询、无 `文档_bi` 老库以及对照测试使用）。
///
/// 注意 SQLite 内置 `LIKE` 仅对 ASCII 大小写不敏感；对含非 ASCII 大小写字母的查询词不施加 SQL `LIKE` 裁剪，
/// 交由内存 `to_lowercase()` 精确匹配，杜绝 `café` 漏检 `CAFÉ`。
fn fetch_candidates_via_like(
    con: &Connection,
    terms: &[&str],
    floor: Option<f64>,
    kinds: &[String],
    sub: &str,
) -> rusqlite::Result<Vec<CandidateRow>> {
    let mut clauses: Vec<String> = Vec::new();
    let mut bind_vals: Vec<SqlValue> = Vec::new();

    for &t in terms {
        if !is_sqlite_like_safe_term(t) {
            continue;
        }
        clauses.push("(正文 LIKE ? ESCAPE '\\' OR 路径 LIKE ? ESCAPE '\\')".to_string());
        let pat = format!("%{}%", like_esc(t));
        bind_vals.push(SqlValue::Text(pat.clone()));
        bind_vals.push(SqlValue::Text(pat));
    }

    append_common_filters("", &mut clauses, &mut bind_vals, floor, kinds, sub);

    let sql = if clauses.is_empty() {
        "SELECT 路径, 类型, 正文, 备注, mtime, 大小 FROM 文档".to_string()
    } else {
        format!(
            "SELECT 路径, 类型, 正文, 备注, mtime, 大小 FROM 文档 WHERE {}",
            clauses.join(" AND ")
        )
    };
    let mut stmt = con.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(bind_vals), map_candidate_row)?;
    Ok(rows.flatten().collect())
}

fn append_common_filters(
    prefix: &str,
    clauses: &mut Vec<String>,
    bind_vals: &mut Vec<SqlValue>,
    floor: Option<f64>,
    kinds: &[String],
    sub: &str,
) {
    if let Some(f) = floor {
        clauses.push(format!("{prefix}mtime >= ?"));
        bind_vals.push(SqlValue::Real(f));
    }
    if !kinds.is_empty() {
        let ph = vec!["?"; kinds.len()].join(",");
        clauses.push(format!("lower({prefix}类型) IN ({ph})"));
        for k in kinds {
            bind_vals.push(SqlValue::Text(k.clone()));
        }
    }
    if !sub.is_empty() {
        // SQLite 的 substr 按 Unicode 字符数计数，必须使用 `chars().count()` 而非字节长度！
        let char_len = (sub.chars().count() + 1) as i64;
        clauses.push(format!("({prefix}路径 = ? OR substr({prefix}路径, 1, ?) = ?)"));
        bind_vals.push(SqlValue::Text(sub.to_string()));
        bind_vals.push(SqlValue::Integer(char_len));
        bind_vals.push(SqlValue::Text(format!("{sub}/")));
    }
}

fn map_candidate_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<CandidateRow> {
    Ok(CandidateRow {
        rel: r.get::<_, String>(0)?,
        kind: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
        body: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
        note: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
        mtime: r.get::<_, Option<f64>>(4)?.unwrap_or(0.0),
        size: r.get::<_, Option<i64>>(5)?.unwrap_or(0).max(0) as u64,
    })
}

fn cmp_mtime_desc(a: &str, b: &str) -> std::cmp::Ordering {
    match (a.is_empty(), b.is_empty()) {
        (true, true) => std::cmp::Ordering::Equal,
        (true, false) => std::cmp::Ordering::Greater,
        (false, true) => std::cmp::Ordering::Less,
        (false, false) => b.cmp(a),
    }
}
