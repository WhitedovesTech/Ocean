//! Message and older-settled thread search matching Node's `ThreadSearch.ts`.

use std::collections::{HashMap, HashSet};

use rusqlite::{Connection, params_from_iter, types::Value as SqlValue};
use serde_json::{Value, json};
use unicode_normalization::UnicodeNormalization;
use unicode_segmentation::UnicodeSegmentation;

use crate::{mcp::tools::timeline::without_webhook_token, message_search};

pub const MESSAGE_SCAN_LIMIT: usize = 20_000;
pub const MESSAGE_HIT_LIMIT: usize = 2_000;
pub const MESSAGE_CANDIDATE_LIMIT: usize = 10_000;
pub const OLDER_SETTLED_TITLE_ROWS: usize = 15;
pub const MAX_QUERY_CHARS: usize = 1_000;

const SNIPPET_LENGTH: usize = 240;
const SNIPPET_LEAD: usize = 24;
const MESSAGE_TOKEN_MIN_LENGTH: usize = 3;
const MESSAGE_WORD_START_LENGTH: usize = 4;
const MESSAGE_PHRASE_BONUS: f64 = 0.25;
const MESSAGE_NEAR_BONUS: f64 = 0.1;
const MESSAGE_NEAR_SPAN: usize = 60;
const MESSAGE_PREFIX: f64 = 0.8;
const MID_WORD: f64 = 0.5;
const USER_MESSAGE_SOURCE_BOOST: f64 = 1.2;
const EXACT_PHRASE_GAP: usize = 16;
const ATTACHMENT_ONLY_BOOTSTRAP_PROMPT: &str =
    "Please inspect the attached files and respond based on what you see.";

const BOOTSTRAP_PREFIX_WHITESPACE: &str = "\t\n\x0b\x0c\r \u{00a0}\u{1680}\u{2000}\u{2001}\u{2002}\u{2003}\u{2004}\u{2005}\u{2006}\u{2007}\u{2008}\u{2009}\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}\u{feff}";

const SEARCHABLE_THREAD_SQL: &str = "(
    t.deleted_at IS NULL
    AND t.archived_at IS NULL
    AND (CASE WHEN json_valid(t.payload_json) THEN json_extract(t.payload_json, '$.lineage.relationshipToParent') END) IS NOT 'subagent'
    AND (CASE WHEN json_valid(t.payload_json) THEN json_extract(t.payload_json, '$.lineage.sideChat') END) IS NOT 1
    AND NOT (
        json_valid(t.payload_json) IS 1
        AND (
            json_extract(t.payload_json, '$.lineage.workflowStep') IS 1
            OR json_type(t.payload_json, '$.delegatedFrom') IS 'object'
            OR json_extract(t.payload_json, '$.handoff.state') IS 'departed'
        )
    )
)";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchTokens {
    pub long: Vec<String>,
    pub short: Vec<String>,
    pub words: Vec<String>,
    pub exact: bool,
}

fn fold_apostrophes(text: &str) -> String {
    text.replace(['\u{2019}', '\u{2018}'], "'")
}

fn is_combining_mark(ch: char) -> bool {
    let u = u32::from(ch);
    matches!(
        u,
        0x0300..=0x036f | 0x1ab0..=0x1aff | 0x1dc0..=0x1dff | 0x20d0..=0x20ff | 0xfe20..=0xfe2f
    )
}

fn is_cjk_letter(ch: char) -> bool {
    let u = u32::from(ch);
    matches!(
        u,
        0x3041..=0x3096
            | 0x309d..=0x309f
            | 0x30a1..=0x30fa
            | 0x30fc..=0x30ff
            | 0x3400..=0x4dbf
            | 0x4e00..=0x9fff
            | 0xac00..=0xd7af
            | 0xf900..=0xfaff
    )
}

fn is_cjk_word(token: &str) -> bool {
    let mut count = 0usize;
    for ch in token.chars() {
        if !is_cjk_letter(ch) {
            return false;
        }
        count += 1;
    }
    count >= 2
}

fn is_exact_query(query: &str) -> bool {
    let trimmed = query.trim();
    trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"')
}

fn unwrap_query(query: &str) -> &str {
    let trimmed = query.trim();
    if is_exact_query(trimmed) {
        trimmed[1..trimmed.len() - 1].trim()
    } else {
        trimmed
    }
}

fn bounded_query(query: &str) -> String {
    let trimmed = query.trim();
    if trimmed.chars().count() <= MAX_QUERY_CHARS {
        trimmed.to_string()
    } else {
        trimmed.chars().take(MAX_QUERY_CHARS).collect()
    }
}

fn fold_char(ch: char) -> String {
    let folded: String = ch.nfd().filter(|c| !is_combining_mark(*c)).collect();
    folded
        .to_lowercase()
        .chars()
        .map(|c| if c == '\u{03c2}' { '\u{03c3}' } else { c })
        .collect()
}

/// Folds `text` for case- and Latin-accent-insensitive search, recording the
/// byte offset in `text` where each folded character begins.
fn fold_with_offsets(text: &str) -> (String, Vec<usize>) {
    let mut folded = String::with_capacity(text.len());
    let mut offsets = Vec::with_capacity(text.len() + 1);
    for (byte_idx, ch) in text.char_indices() {
        let ch = if ch == '\u{2019}' || ch == '\u{2018}' {
            '\''
        } else {
            ch
        };
        for out_ch in fold_char(ch).chars() {
            offsets.push(byte_idx);
            folded.push(out_ch);
        }
    }
    offsets.push(text.len());
    (folded, offsets)
}

fn fold_token(token: &str) -> String {
    let (folded, _) = fold_with_offsets(token);
    folded
}

pub fn tokenize(query: &str) -> SearchTokens {
    let bounded = bounded_query(query);
    let exact = is_exact_query(&bounded);
    let inner = unwrap_query(&bounded);
    let normalized: String = fold_apostrophes(inner)
        .nfc()
        .collect::<String>()
        .to_lowercase();
    let words: Vec<String> = normalized
        .split_whitespace()
        .filter(|tok| !tok.is_empty())
        .map(|tok| {
            tok.chars()
                .map(|c| if c == '\u{03c2}' { '\u{03c3}' } else { c })
                .collect()
        })
        .collect();
    let is_long = |token: &str| {
        let len = token.chars().count();
        len >= MESSAGE_TOKEN_MIN_LENGTH || (len == 2 && is_cjk_word(token))
    };
    let long = words.iter().filter(|t| is_long(t)).cloned().collect();
    let short = words.iter().filter(|t| !is_long(t)).cloned().collect();
    SearchTokens {
        long,
        short,
        words,
        exact,
    }
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn starts_word_at(text: &str, byte_idx: usize) -> bool {
    let Some(curr) = text[byte_idx..].chars().next() else {
        return false;
    };
    if !curr.is_alphanumeric() {
        return true;
    }
    let Some(prev) = text[..byte_idx].chars().next_back() else {
        return true;
    };
    !is_word_char(prev)
}

fn ends_word_at(text: &str, end_byte: usize) -> bool {
    let Some(next) = text[end_byte..].chars().next() else {
        return true;
    };
    !is_word_char(next)
}

struct MatchInfo {
    quality: f64,
    byte_offset: usize,
}

fn find_token_occurrences(hay: &str, token: &str) -> Vec<(usize, f64)> {
    if token.is_empty() {
        return Vec::new();
    }
    let mut hits = Vec::new();
    let mut from = 0usize;
    while let Some(rel) = hay[from..].find(token) {
        let start = from + rel;
        let end = start + token.len();
        let word_start = starts_word_at(hay, start);
        let word_end = ends_word_at(hay, end);
        let quality = if word_start && word_end {
            1.0
        } else if word_start {
            MESSAGE_PREFIX
        } else {
            MID_WORD
        };
        hits.push((start, quality));
        // Advance by one char so overlapping occurrences can still find a word-start match.
        let step = hay[start..].chars().next().map_or(1, char::len_utf8);
        from = start + step;
    }
    hits
}

fn find_exact_phrase(folded: &str, words: &[String]) -> Option<usize> {
    let first = words.first()?;
    if words.len() == 1 {
        return find_token_occurrences(folded, first)
            .into_iter()
            .find(|(_, q)| *q == 1.0)
            .map(|(at, _)| at);
    }
    let mut from = 0usize;
    while let Some(rel) = folded[from..].find(first.as_str()) {
        let start = from + rel;
        let mut cursor = start + first.len();
        let mut ok = starts_word_at(folded, start);
        if ok {
            for word in &words[1..] {
                let mut gap = 0usize;
                while let Some(ch) = folded[cursor..].chars().next() {
                    if !ch.is_whitespace() {
                        break;
                    }
                    gap += 1;
                    cursor += ch.len_utf8();
                }
                if gap == 0
                    || gap > EXACT_PHRASE_GAP
                    || !folded[cursor..].starts_with(word.as_str())
                {
                    ok = false;
                    break;
                }
                cursor += word.len();
            }
            if ok && ends_word_at(folded, cursor) {
                return Some(start);
            }
        }
        let step = folded[start..].chars().next().map_or(1, char::len_utf8);
        from = start + step;
    }
    None
}

fn byte_to_char_pos(offsets: &[usize], folded: &str, folded_byte: usize) -> usize {
    let char_idx = folded[..folded_byte.min(folded.len())].chars().count();
    offsets.get(char_idx).copied().unwrap_or(0)
}

fn match_message(text: &str, tokens: &SearchTokens, folded_words: &[String]) -> Option<MatchInfo> {
    if tokens.long.is_empty() {
        return None;
    }
    let (folded, offsets) = fold_with_offsets(text);
    let mut quality = 1.0_f64;
    let mut first_offsets = Vec::with_capacity(tokens.long.len() + tokens.short.len());
    for token in tokens.long.iter().chain(tokens.short.iter()) {
        let folded_tok = fold_token(token);
        let hits = find_token_occurrences(&folded, &folded_tok);
        let must_start = token.chars().count() < MESSAGE_WORD_START_LENGTH;
        let best = hits
            .into_iter()
            .filter(|(_, q)| !must_start || *q > MID_WORD)
            .max_by(|a, b| a.1.total_cmp(&b.1).then_with(|| b.0.cmp(&a.0)))?;
        if tokens.long.contains(token) {
            quality = quality.min(best.1);
        }
        first_offsets.push(best.0);
    }
    if let Some(phrase_at) = find_exact_phrase(&folded, folded_words) {
        if tokens.words.len() > 1 {
            return Some(MatchInfo {
                quality: quality + MESSAGE_PHRASE_BONUS,
                byte_offset: byte_to_char_pos(&offsets, &folded, phrase_at),
            });
        }
        if tokens.exact {
            return Some(MatchInfo {
                quality,
                byte_offset: byte_to_char_pos(&offsets, &folded, phrase_at),
            });
        }
    } else if tokens.exact {
        return None;
    }
    let start_folded = first_offsets.iter().copied().min().unwrap_or(0);
    let end_folded = first_offsets.iter().copied().max().unwrap_or(0);
    if tokens.long.len() > 1
        && folded[start_folded..end_folded.min(folded.len())]
            .chars()
            .count()
            <= MESSAGE_NEAR_SPAN
    {
        quality += MESSAGE_NEAR_BONUS;
    }
    Some(MatchInfo {
        quality,
        byte_offset: byte_to_char_pos(&offsets, &folded, start_folded),
    })
}

/// Strips balanced `**` and `` ` `` markdown marks from an excerpt, keeping literal unpaired marks.
fn strip_marks(excerpt: &str) -> String {
    if !excerpt.contains(['*', '`']) {
        return excerpt.to_string();
    }
    let mut out = String::with_capacity(excerpt.len());
    let chars: Vec<char> = excerpt.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '`' {
            let mut ticks = 0;
            while i + ticks < chars.len() && chars[i + ticks] == '`' {
                ticks += 1;
            }
            let mut j = i + ticks;
            let mut closed = None;
            while j < chars.len() {
                if chars[j] == '`' {
                    let mut close_ticks = 0;
                    while j + close_ticks < chars.len() && chars[j + close_ticks] == '`' {
                        close_ticks += 1;
                    }
                    if close_ticks == ticks {
                        closed = Some(j);
                        break;
                    }
                    j += close_ticks;
                } else {
                    j += 1;
                }
            }
            if let Some(close) = closed {
                for &c in &chars[i + ticks..close] {
                    out.push(c);
                }
                i = close + ticks;
                continue;
            }
            for &c in &chars[i..i + ticks] {
                out.push(c);
            }
            i += ticks;
            continue;
        }
        if chars[i] == '*' && chars.get(i + 1) == Some(&'*') {
            if chars.get(i + 2).is_some_and(|c| !c.is_whitespace()) {
                let mut j = i + 2;
                let mut closed = None;
                while j + 1 < chars.len() {
                    if chars[j] == '*'
                        && chars[j + 1] == '*'
                        && j > i + 2
                        && !chars[j - 1].is_whitespace()
                    {
                        closed = Some(j);
                        break;
                    }
                    j += 1;
                }
                if let Some(close) = closed {
                    for &c in &chars[i + 2..close] {
                        out.push(c);
                    }
                    i = close + 2;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// Builds a grapheme-safe single-line snippet up to 240 characters centered near `match_byte`.
pub fn build_search_snippet(text: &str, match_byte: usize) -> String {
    let mut safe_match = match_byte.min(text.len());
    while !text.is_char_boundary(safe_match) {
        safe_match = safe_match.saturating_sub(1);
    }
    let lead_target = text[..safe_match]
        .char_indices()
        .rev()
        .nth(SNIPPET_LEAD.saturating_sub(1))
        .map_or(0, |(idx, _)| idx);
    let mut start = lead_target;
    if start > 0 {
        if let Some(ws_rel) = text[start..safe_match].find(char::is_whitespace) {
            let after_ws = start + ws_rel;
            start = text[after_ws..]
                .char_indices()
                .next()
                .map_or(after_ws, |(offset, ch)| after_ws + offset + ch.len_utf8());
        }
        while start < safe_match && !text.is_char_boundary(start) {
            start += 1;
        }
    }
    // Snap to a grapheme boundary.
    if start > 0 && !text.grapheme_indices(true).any(|(i, _)| i == start) {
        let next = text
            .grapheme_indices(true)
            .find(|(i, _)| *i > start)
            .map_or(safe_match, |(i, _)| i);
        start = next.min(safe_match);
    }
    let raw_end = text[start..]
        .char_indices()
        .nth(SNIPPET_LENGTH * 2)
        .map_or(text.len(), |(offset, _)| start + offset);
    let cleaned = strip_marks(&text[start..raw_end]);
    let collapsed: String = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut end_byte = collapsed.len();
    let mut count = 0usize;
    let max_graphemes = SNIPPET_LENGTH - 2;
    let mut cut_end = raw_end < text.len();
    for (idx, _) in collapsed.grapheme_indices(true) {
        if count == max_graphemes {
            end_byte = idx;
            cut_end = true;
            break;
        }
        count += 1;
    }
    let prefix = if start > 0 { "\u{2026}" } else { "" };
    let suffix = if cut_end { "\u{2026}" } else { "" };
    format!("{prefix}{}{suffix}", &collapsed[..end_byte])
}

fn has_table(conn: &Connection, name: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [name],
        |_| Ok(()),
    )
    .is_ok()
}

fn has_column(conn: &Connection, table: &str, column: &str) -> bool {
    let sql = format!("PRAGMA table_info({table})");
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return false;
    };
    let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(1)) else {
        return false;
    };
    rows.flatten().any(|name| name == column)
}

fn fts_phrase(tokens: &[String]) -> String {
    tokens
        .iter()
        .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" ")
}

fn non_placeholder_sql() -> String {
    let escaped_prompt = ATTACHMENT_ONLY_BOOTSTRAP_PROMPT.replace('\'', "''");
    format!(
        "CASE
            WHEN NOT json_valid(m.payload_json) THEN NULL
            WHEN substr(json_extract(m.payload_json, '$.text'), 1, 11) = 'Ultrathink:' COLLATE NOCASE
                THEN ltrim(substr(json_extract(m.payload_json, '$.text'), 12), '{BOOTSTRAP_PREFIX_WHITESPACE}')
            ELSE json_extract(m.payload_json, '$.text')
         END COLLATE BINARY <> '{escaped_prompt}'"
    )
}

fn visible_run_sql(has_runs: bool, has_turn_items: bool) -> &'static str {
    if !has_runs {
        return "1 = 1";
    }
    if !has_turn_items {
        return "NOT EXISTS (
            SELECT 1 FROM orchestration_v2_projection_runs runs
            WHERE runs.run_id = m.run_id AND runs.status = 'rolled_back'
        )";
    }
    "NOT EXISTS (
        SELECT 1 FROM orchestration_v2_projection_runs runs
        WHERE runs.run_id = m.run_id
          AND (
            runs.status = 'rolled_back'
            OR (
              runs.status = 'cancelled'
              AND NOT EXISTS (
                SELECT 1 FROM orchestration_v2_projection_turn_items items
                WHERE items.thread_id = m.thread_id
                  AND items.type IN ('user_message', 'assistant_message')
                  AND json_valid(items.payload_json)
                  AND json_extract(items.payload_json, '$.messageId') = +m.message_id
                  AND items.run_id = runs.run_id
                  AND (
                    json_extract(items.payload_json, '$.inputIntent') IS NOT 'queued_turn'
                    OR json_extract(runs.payload_json, '$.startedAt') IS NOT NULL
                  )
              )
            )
          )
    )"
}

struct CandidateRow {
    message_id: String,
    thread_id: String,
    project_id: String,
    source: String,
    text: String,
    has_search_text: bool,
    created_at: Option<String>,
    pinned: bool,
    settled: bool,
}

pub struct SearchParams<'a> {
    pub query: &'a str,
    pub limit: u32,
    pub project_ids: Option<&'a [String]>,
    pub titles_only: bool,
    pub older_settled_before: Option<&'a str>,
}

struct ThreadBest {
    message_id: String,
    thread_id: String,
    project_id: String,
    source: String,
    snippet: String,
    message_created_at: Option<String>,
    quality: f64,
    hits: i64,
}

fn match_tier(quality: f64) -> u8 {
    if quality >= 1.0 + MESSAGE_PHRASE_BONUS {
        2
    } else if quality >= MESSAGE_PREFIX {
        1
    } else {
        0
    }
}

fn message_weight(hits: i64) -> f64 {
    1.0 + (hits.max(1) as f64).ln()
}

fn query_older_settled_titles(
    conn: &Connection,
    tokens: &SearchTokens,
    folded_words: &[String],
    before: &str,
    project_ids: Option<&[String]>,
    has_projects: bool,
) -> rusqlite::Result<Vec<String>> {
    if tokens.words.is_empty() {
        return Ok(Vec::new());
    }
    let mut sql = format!(
        "SELECT t.thread_id, COALESCE(json_extract(t.payload_json, '$.title'), ''),
                COALESCE(json_extract(t.payload_json, '$.branch'), ''),
                {}
         FROM orchestration_v2_projection_threads t
         {}
         WHERE (CASE WHEN json_valid(t.payload_json) THEN json_extract(t.payload_json, '$.settledOverride') END) = 'settled'
           AND (CASE WHEN json_valid(t.payload_json) THEN json_extract(t.payload_json, '$.settledAt') END) < ?1
           AND {SEARCHABLE_THREAD_SQL}
           {}",
        if has_projects { "COALESCE(p.title, '')" } else { "''" },
        if has_projects {
            "INNER JOIN projection_projects p ON p.project_id = t.project_id"
        } else {
            ""
        },
        if has_projects {
            "AND p.deleted_at IS NULL"
        } else {
            ""
        },
    );
    let mut params: Vec<SqlValue> = vec![SqlValue::Text(before.to_string())];
    if let Some(ids) = project_ids {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = (0..ids.len())
            .map(|i| format!("?{}", i + 2))
            .collect::<Vec<_>>()
            .join(", ");
        sql.push_str(&format!(" AND t.project_id IN ({placeholders})"));
        for id in ids {
            params.push(SqlValue::Text(id.clone()));
        }
    }
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(params_from_iter(params), |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut scored: Vec<(f64, String)> = Vec::new();
    for (tid, title, branch, project_title) in rows {
        let combined = format!("{title} {branch} {project_title}");
        let (folded, _) = fold_with_offsets(&combined);
        let all_match = folded_words.iter().all(|w| folded.contains(w.as_str()));
        if all_match {
            let (title_folded, _) = fold_with_offsets(&title);
            let title_score = folded_words
                .iter()
                .filter(|w| title_folded.contains(w.as_str()))
                .count() as f64;
            scored.push((title_score, tid));
        }
    }
    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    Ok(scored
        .into_iter()
        .take(OLDER_SETTLED_TITLE_ROWS)
        .map(|(_, id)| id)
        .collect())
}

fn filter_older_settled(
    conn: &Connection,
    before: &str,
    ids: &[String],
    project_ids: Option<&[String]>,
) -> rusqlite::Result<HashSet<String>> {
    if ids.is_empty() {
        return Ok(HashSet::new());
    }
    let mut params: Vec<SqlValue> = vec![SqlValue::Text(before.to_string())];
    let id_ph = ids
        .iter()
        .enumerate()
        .map(|(i, _)| format!("?{}", i + 2))
        .collect::<Vec<_>>()
        .join(", ");
    for id in ids {
        params.push(SqlValue::Text(id.clone()));
    }
    let mut sql = format!(
        "SELECT t.thread_id
         FROM orchestration_v2_projection_threads t
         WHERE t.thread_id IN ({id_ph})
           AND (CASE WHEN json_valid(t.payload_json) THEN json_extract(t.payload_json, '$.settledOverride') END) = 'settled'
           AND (CASE WHEN json_valid(t.payload_json) THEN json_extract(t.payload_json, '$.settledAt') END) < ?1
           AND {SEARCHABLE_THREAD_SQL}"
    );
    if let Some(pids) = project_ids {
        if pids.is_empty() {
            return Ok(HashSet::new());
        }
        let base = params.len() + 1;
        let p_ph = (0..pids.len())
            .map(|i| format!("?{}", base + i))
            .collect::<Vec<_>>()
            .join(", ");
        sql.push_str(&format!(" AND t.project_id IN ({p_ph})"));
        for pid in pids {
            params.push(SqlValue::Text(pid.clone()));
        }
    }
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(params_from_iter(params), |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<HashSet<_>>>()?;
    Ok(rows)
}

pub fn search_messages(
    conn: &Connection,
    params: &SearchParams<'_>,
) -> rusqlite::Result<(Vec<Value>, Vec<String>)> {
    let tokens = tokenize(params.query);
    let folded_words: Vec<String> = tokens.words.iter().map(|w| fold_token(w)).collect();
    if params.titles_only || tokens.long.is_empty() {
        let older_ids = match params.older_settled_before {
            Some(before) => query_older_settled_titles(
                conn,
                &tokens,
                &folded_words,
                before,
                params.project_ids,
                has_table(conn, "projection_projects"),
            )?,
            None => Vec::new(),
        };
        return Ok((Vec::new(), older_ids));
    }
    if params.project_ids.is_some_and(|ids| ids.is_empty()) {
        return Ok((Vec::new(), Vec::new()));
    }
    let has_search_col = has_column(conn, "orchestration_v2_projection_messages", "search_text");
    let has_streaming_col = has_column(conn, "orchestration_v2_projection_messages", "streaming");
    let has_projects = has_table(conn, "projection_projects");
    let has_runs = has_table(conn, "orchestration_v2_projection_runs");
    let has_turn_items = has_table(conn, "orchestration_v2_projection_turn_items");
    let has_fts = has_table(conn, "orchestration_v2_message_search");
    let has_cjk_fts = has_table(conn, "orchestration_v2_message_cjk_search");

    // Use FTS5 only when every long token is ASCII or >=3 chars and has no punctuation issues;
    // otherwise scan the newest MESSAGE_SCAN_LIMIT eligible rows so non-ASCII case folding and
    // literal `%` / `_` / `\` always match accurately.
    let use_fts = has_fts
        && tokens
            .long
            .iter()
            .all(|t| t.is_ascii() && t.len() >= 3 && t.bytes().all(|b| b >= 0x20));
    let cjk_pairs: Vec<String> = if !use_fts && has_cjk_fts {
        tokens
            .long
            .iter()
            .filter(|t| is_cjk_word(t))
            .flat_map(|w| {
                let chars: Vec<char> = w.chars().collect();
                (0..chars.len().saturating_sub(1))
                    .map(move |i| chars[i..i + 2].iter().collect::<String>())
            })
            .collect()
    } else {
        Vec::new()
    };

    let text_expr = if has_search_col {
        "COALESCE(m.search_text, json_extract(m.payload_json, '$.text'), '')"
    } else {
        "COALESCE(json_extract(m.payload_json, '$.text'), '')"
    };
    let has_search_expr = if has_search_col {
        "m.search_text IS NOT NULL"
    } else {
        "0"
    };
    let streaming_cond = if has_streaming_col {
        "m.streaming = 0 AND "
    } else {
        ""
    };
    let project_join = if has_projects {
        "INNER JOIN projection_projects p ON p.project_id = t.project_id"
    } else {
        ""
    };
    let project_alive = if has_projects {
        "AND p.deleted_at IS NULL"
    } else {
        ""
    };
    let non_placeholder = non_placeholder_sql();
    let run_cond = visible_run_sql(has_runs, has_turn_items);

    let mut sql_params: Vec<SqlValue> = Vec::new();
    let project_filter = if let Some(ids) = params.project_ids {
        let ph = (0..ids.len())
            .map(|i| {
                sql_params.push(SqlValue::Text(ids[i].clone()));
                format!("?{}", sql_params.len())
            })
            .collect::<Vec<_>>()
            .join(", ");
        format!("AND t.project_id IN ({ph})")
    } else {
        String::new()
    };

    let sql = if use_fts {
        let fts_q = fts_phrase(&tokens.long);
        sql_params.push(SqlValue::Text(fts_q));
        let q_idx = sql_params.len();
        format!(
            "WITH fts_hits AS (
                SELECT rowid FROM orchestration_v2_message_search
                WHERE orchestration_v2_message_search MATCH ?{q_idx}
                ORDER BY rowid DESC
                LIMIT {MESSAGE_CANDIDATE_LIMIT}
             )
             SELECT m.message_id, m.thread_id, t.project_id, m.role, {text_expr}, {has_search_expr},
                    m.created_at,
                    CASE WHEN json_valid(t.payload_json) THEN json_extract(t.payload_json, '$.pinnedAt') IS NOT NULL ELSE 0 END,
                    CASE WHEN json_valid(t.payload_json) THEN COALESCE(json_extract(t.payload_json, '$.settledOverride') = 'settled', 0) ELSE 0 END
             FROM fts_hits
             CROSS JOIN orchestration_v2_projection_messages m ON m.rowid = fts_hits.rowid
             INNER JOIN orchestration_v2_projection_threads t ON t.thread_id = m.thread_id
             {project_join}
             WHERE {SEARCHABLE_THREAD_SQL}
               {project_alive}
               {project_filter}
               AND {streaming_cond} json_valid(m.payload_json)
               AND (m.role = 'assistant' OR (m.role = 'user' AND COALESCE(json_extract(m.payload_json, '$.createdBy'), 'user') = 'user'))
               AND m.message_id NOT LIKE 'async-answer:%'
               AND {non_placeholder}
               AND {run_cond}
             ORDER BY fts_hits.rowid DESC
             LIMIT {MESSAGE_HIT_LIMIT}"
        )
    } else if !cjk_pairs.is_empty() {
        let fts_q = fts_phrase(&cjk_pairs);
        sql_params.push(SqlValue::Text(fts_q));
        let q_idx = sql_params.len();
        format!(
            "WITH fts_hits AS (
                SELECT rowid FROM orchestration_v2_message_cjk_search
                WHERE orchestration_v2_message_cjk_search MATCH ?{q_idx}
                ORDER BY rowid DESC
             )
             SELECT m.message_id, m.thread_id, t.project_id, m.role, {text_expr}, {has_search_expr},
                    m.created_at,
                    CASE WHEN json_valid(t.payload_json) THEN json_extract(t.payload_json, '$.pinnedAt') IS NOT NULL ELSE 0 END,
                    CASE WHEN json_valid(t.payload_json) THEN COALESCE(json_extract(t.payload_json, '$.settledOverride') = 'settled', 0) ELSE 0 END
             FROM fts_hits
             CROSS JOIN orchestration_v2_projection_messages m ON m.rowid = fts_hits.rowid
             INNER JOIN orchestration_v2_projection_threads t ON t.thread_id = m.thread_id
             {project_join}
             WHERE {SEARCHABLE_THREAD_SQL}
               {project_alive}
               {project_filter}
               AND {streaming_cond} json_valid(m.payload_json)
               AND (m.role = 'assistant' OR (m.role = 'user' AND COALESCE(json_extract(m.payload_json, '$.createdBy'), 'user') = 'user'))
               AND m.message_id NOT LIKE 'async-answer:%'
               AND {non_placeholder}
               AND {run_cond}
             ORDER BY fts_hits.rowid DESC
             LIMIT {MESSAGE_SCAN_LIMIT}"
        )
    } else {
        format!(
            "SELECT m.message_id, m.thread_id, t.project_id, m.role, {text_expr}, {has_search_expr},
                    m.created_at,
                    CASE WHEN json_valid(t.payload_json) THEN json_extract(t.payload_json, '$.pinnedAt') IS NOT NULL ELSE 0 END,
                    CASE WHEN json_valid(t.payload_json) THEN COALESCE(json_extract(t.payload_json, '$.settledOverride') = 'settled', 0) ELSE 0 END
             FROM orchestration_v2_projection_messages m
             INNER JOIN orchestration_v2_projection_threads t ON t.thread_id = m.thread_id
             {project_join}
             WHERE {SEARCHABLE_THREAD_SQL}
               {project_alive}
               {project_filter}
               AND {streaming_cond} json_valid(m.payload_json)
               AND (m.role = 'assistant' OR (m.role = 'user' AND COALESCE(json_extract(m.payload_json, '$.createdBy'), 'user') = 'user'))
               AND m.message_id NOT LIKE 'async-answer:%'
               AND {non_placeholder}
               AND {run_cond}
               AND m.rowid > (SELECT COALESCE(MAX(rowid), 0) FROM orchestration_v2_projection_messages) - {MESSAGE_SCAN_LIMIT}
             ORDER BY m.rowid DESC"
        )
    };

    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(params_from_iter(sql_params), |r| {
            Ok(CandidateRow {
                message_id: r.get(0)?,
                thread_id: r.get(1)?,
                project_id: r.get(2)?,
                source: r.get(3)?,
                text: r.get(4)?,
                has_search_text: r.get::<_, i64>(5)? == 1,
                created_at: r.get(6)?,
                pinned: r.get::<_, i64>(7)? == 1,
                settled: r.get::<_, i64>(8)? == 1,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);

    let mut best: HashMap<String, (ThreadBest, bool, bool)> = HashMap::new();
    for row in rows {
        let readable = if row.has_search_text {
            row.text
        } else {
            message_search::plain_search_text(&row.text)
        };
        let text = if readable.contains("/hooks/") {
            without_webhook_token(&readable)
        } else {
            readable
        };
        let Some(found) = match_message(&text, &tokens, &folded_words) else {
            continue;
        };
        let source = if row.source == "user" {
            "user".to_string()
        } else {
            "assistant".to_string()
        };
        let hit_is_user = source == "user";
        match best.get_mut(&row.thread_id) {
            None => {
                best.insert(
                    row.thread_id.clone(),
                    (
                        ThreadBest {
                            message_id: row.message_id,
                            thread_id: row.thread_id,
                            project_id: row.project_id,
                            source,
                            snippet: build_search_snippet(&text, found.byte_offset),
                            message_created_at: row.created_at,
                            quality: found.quality,
                            hits: 1,
                        },
                        row.pinned,
                        row.settled,
                    ),
                );
            }
            Some((current, _, _)) if found.quality > current.quality => {
                current.message_id = row.message_id;
                current.source = source;
                current.snippet = build_search_snippet(&text, found.byte_offset);
                current.message_created_at = row.created_at;
                current.quality = found.quality;
                current.hits = 1;
            }
            Some((current, _, _)) if (found.quality - current.quality).abs() < f64::EPSILON => {
                current.hits += 1;
                let current_is_user = current.source == "user";
                if (hit_is_user && !current_is_user)
                    || (hit_is_user == current_is_user
                        && current.message_created_at.as_deref().unwrap_or("")
                            < row.created_at.as_deref().unwrap_or(""))
                {
                    current.message_id = row.message_id;
                    current.source = source;
                    current.snippet = build_search_snippet(&text, found.byte_offset);
                    current.message_created_at = row.created_at;
                }
            }
            Some(_) => {}
        }
    }

    let mut ranked: Vec<(ThreadBest, bool, bool)> = best.into_values().collect();
    ranked.sort_by(|(a, a_pin, a_set), (b, b_pin, b_set)| {
        let a_tier = match_tier(a.quality);
        let b_tier = match_tier(b.quality);
        let a_boost = if a.source == "user" {
            USER_MESSAGE_SOURCE_BOOST
        } else {
            1.0
        };
        let b_boost = if b.source == "user" {
            USER_MESSAGE_SOURCE_BOOST
        } else {
            1.0
        };
        let a_pin_boost = if *a_pin { 1.05 } else { 1.0 };
        let b_pin_boost = if *b_pin { 1.05 } else { 1.0 };
        let a_set_pen = if *a_set { 0.9 } else { 1.0 };
        let b_set_pen = if *b_set { 0.9 } else { 1.0 };
        let a_score = message_weight(a.hits) * a_boost * a_pin_boost * a_set_pen;
        let b_score = message_weight(b.hits) * b_boost * b_pin_boost * b_set_pen;
        b_tier
            .cmp(&a_tier)
            .then_with(|| b.quality.total_cmp(&a.quality))
            .then_with(|| b_score.total_cmp(&a_score))
            .then_with(|| {
                b.message_created_at
                    .as_deref()
                    .unwrap_or("")
                    .cmp(a.message_created_at.as_deref().unwrap_or(""))
            })
    });

    let cap = params.limit.clamp(1, 50) as usize;
    ranked.truncate(cap);
    let matches: Vec<Value> = ranked
        .iter()
        .map(|(m, _, _)| {
            json!({
                "threadId": m.thread_id,
                "projectId": m.project_id,
                "source": m.source,
                "snippet": m.snippet,
                "messageCreatedAt": m.message_created_at,
                "quality": m.quality,
                "messageId": m.message_id,
                "hits": m.hits,
            })
        })
        .collect();

    let older_ids = match params.older_settled_before {
        Some(before) => {
            let title_ids = query_older_settled_titles(
                conn,
                &tokens,
                &folded_words,
                before,
                params.project_ids,
                has_projects,
            )?;
            let shown: HashSet<String> = title_ids.iter().cloned().collect();
            let msg_candidates: Vec<String> = ranked
                .iter()
                .map(|(m, _, _)| m.thread_id.clone())
                .filter(|id| !shown.contains(id))
                .collect();
            let older_msgs =
                filter_older_settled(conn, before, &msg_candidates, params.project_ids)?;
            let mut out = title_ids;
            for id in msg_candidates {
                if older_msgs.contains(&id) {
                    out.push(id);
                }
            }
            out
        }
        None => Vec::new(),
    };

    Ok((matches, older_ids))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    fn test_conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE projection_projects (project_id TEXT PRIMARY KEY, deleted_at TEXT, title TEXT);
             CREATE TABLE orchestration_v2_projection_threads (
                thread_id TEXT PRIMARY KEY,
                project_id TEXT NOT NULL,
                deleted_at TEXT,
                archived_at TEXT,
                payload_json TEXT NOT NULL
             );
             CREATE TABLE orchestration_v2_projection_messages (
                message_id TEXT PRIMARY KEY,
                thread_id TEXT NOT NULL,
                run_id TEXT,
                role TEXT NOT NULL,
                streaming INTEGER NOT NULL DEFAULT 0,
                payload_json TEXT NOT NULL,
                search_text TEXT,
                created_at TEXT,
                updated_at TEXT
             );
             CREATE TABLE orchestration_v2_projection_runs (
                run_id TEXT PRIMARY KEY,
                status TEXT,
                payload_json TEXT NOT NULL
             );
             CREATE TABLE orchestration_v2_projection_turn_items (
                turn_item_id TEXT PRIMARY KEY,
                thread_id TEXT NOT NULL,
                run_id TEXT,
                type TEXT,
                payload_json TEXT NOT NULL
             );
             INSERT INTO projection_projects VALUES ('p1', NULL, 'Ocean');",
        )
        .unwrap();
        conn
    }

    fn add_thread(conn: &Connection, id: &str, title: &str, settled_at: Option<&str>) {
        let payload = match settled_at {
            Some(ts) => {
                json!({ "id": id, "title": title, "settledOverride": "settled", "settledAt": ts })
            }
            None => json!({ "id": id, "title": title }),
        };
        conn.execute(
            "INSERT INTO orchestration_v2_projection_threads VALUES (?1, 'p1', NULL, NULL, ?2)",
            rusqlite::params![id, payload.to_string()],
        )
        .unwrap();
    }

    fn add_msg(conn: &Connection, mid: &str, tid: &str, role: &str, text: &str, at: &str) {
        let payload = json!({ "id": mid, "text": text, "createdBy": if role == "user" { "user" } else { "agent" } });
        conn.execute(
            "INSERT INTO orchestration_v2_projection_messages VALUES (?1, ?2, NULL, ?3, 0, ?4, NULL, ?5, ?5)",
            rusqlite::params![mid, tid, role, payload.to_string(), at],
        )
        .unwrap();
    }

    fn run_ids(conn: &Connection, query: &str) -> Vec<String> {
        let (matches, _) = search_messages(
            conn,
            &SearchParams {
                query,
                limit: 50,
                project_ids: None,
                titles_only: false,
                older_settled_before: None,
            },
        )
        .unwrap();
        matches
            .into_iter()
            .filter_map(|m| m["threadId"].as_str().map(String::from))
            .collect()
    }

    #[test]
    fn wildcards_match_literally_not_as_like_patterns() {
        let conn = test_conn();
        add_thread(&conn, "t1", "Alpha", None);
        add_thread(&conn, "t2", "Beta", None);
        add_msg(
            &conn,
            "m1",
            "t1",
            "user",
            "plain text message",
            "2026-06-01T10:00:00Z",
        );
        add_msg(
            &conn,
            "m2",
            "t2",
            "user",
            "rate is 100%_done",
            "2026-06-01T10:00:01Z",
        );

        assert!(run_ids(&conn, "%%%").is_empty());
        assert!(run_ids(&conn, "___").is_empty());
        assert_eq!(run_ids(&conn, "100%_done"), vec!["t2"]);
    }

    #[test]
    fn multi_word_exact_and_non_ascii_folding() {
        let conn = test_conn();
        add_thread(&conn, "t-apart", "Apart", None);
        add_thread(&conn, "t-phrase", "Phrase", None);
        add_thread(&conn, "t-cyr", "Cyrillic", None);
        add_thread(&conn, "t-acc", "Accents", None);
        add_thread(&conn, "t-cjk", "CJK", None);
        add_thread(&conn, "t-hook", "Hook", None);
        add_msg(
            &conn,
            "m1",
            "t-apart",
            "assistant",
            "beta appears before alpha here",
            "2026-06-01T10:00:00Z",
        );
        add_msg(
            &conn,
            "m2",
            "t-phrase",
            "assistant",
            "exact alpha beta order",
            "2026-06-01T10:00:01Z",
        );
        add_msg(
            &conn,
            "m3",
            "t-cyr",
            "user",
            "критическая ошибка запуска",
            "2026-06-01T10:00:02Z",
        );
        add_msg(
            &conn,
            "m4",
            "t-acc",
            "user",
            "fermée café Ocean’s guide",
            "2026-06-01T10:00:03Z",
        );
        add_msg(
            &conn,
            "m5",
            "t-cjk",
            "assistant",
            "한국어 검색 테스트",
            "2026-06-01T10:00:04Z",
        );
        add_msg(
            &conn,
            "m6",
            "t-hook",
            "assistant",
            "url https://example.test/api/hooks/task1/secretTok123",
            "2026-06-01T10:00:05Z",
        );

        assert_eq!(run_ids(&conn, "alpha beta"), vec!["t-phrase", "t-apart"]);
        assert_eq!(run_ids(&conn, "\"alpha beta\""), vec!["t-phrase"]);
        assert_eq!(run_ids(&conn, "ОШИБКА"), vec!["t-cyr"]);
        assert_eq!(run_ids(&conn, "fermee cafe ocean's"), vec!["t-acc"]);
        assert_eq!(run_ids(&conn, "검색"), vec!["t-cjk"]);
        assert!(run_ids(&conn, "secretTok123").is_empty());
    }

    #[test]
    fn snippet_handles_expanding_lowercase_and_markdown() {
        let text = format!(
            "{} **İstanbul**   marker   {}",
            "word ".repeat(30),
            "tail ".repeat(60)
        );
        let snippet = build_search_snippet(&text, text.find("marker").unwrap());
        assert!(snippet.starts_with('\u{2026}'));
        assert!(snippet.ends_with('\u{2026}'));
        assert!(!snippet.contains("**"));
        assert!(!snippet.contains("  "));
        assert!(snippet.chars().count() <= SNIPPET_LENGTH);
    }

    #[test]
    fn short_token_requires_word_start_and_excludes_hidden_threads() {
        let conn = test_conn();
        add_thread(&conn, "t-draft", "Draft", None);
        add_thread(&conn, "t-fts", "FTS", None);
        conn.execute(
            "INSERT INTO orchestration_v2_projection_threads VALUES ('t-sub', 'p1', NULL, NULL, ?1)",
            [json!({ "id": "t-sub", "title": "Sub", "lineage": { "relationshipToParent": "subagent" } }).to_string()],
        )
        .unwrap();
        add_msg(
            &conn,
            "m1",
            "t-draft",
            "user",
            "review drafts please",
            "2026-06-01T10:00:00Z",
        );
        add_msg(
            &conn,
            "m2",
            "t-fts",
            "user",
            "index fts query",
            "2026-06-01T10:00:01Z",
        );
        add_msg(
            &conn,
            "m3",
            "t-sub",
            "user",
            "index fts secret subagent",
            "2026-06-01T10:00:02Z",
        );

        assert_eq!(run_ids(&conn, "fts"), vec!["t-fts"]);
    }

    #[test]
    fn older_settled_returns_titles_and_matching_messages() {
        let conn = test_conn();
        add_thread(
            &conn,
            "t-old-title",
            "Needle title",
            Some("2026-01-01T00:00:00Z"),
        );
        add_thread(&conn, "t-old-msg", "Other", Some("2026-01-02T00:00:00Z"));
        add_thread(&conn, "t-new-msg", "Newer", Some("2026-09-01T00:00:00Z"));
        add_msg(
            &conn,
            "m1",
            "t-old-msg",
            "user",
            "found needle here",
            "2026-01-02T00:00:00Z",
        );
        add_msg(
            &conn,
            "m2",
            "t-new-msg",
            "user",
            "found needle newer",
            "2026-09-01T00:00:00Z",
        );

        let (matches, older) = search_messages(
            &conn,
            &SearchParams {
                query: "needle",
                limit: 50,
                project_ids: None,
                titles_only: false,
                older_settled_before: Some("2026-06-01T00:00:00Z"),
            },
        )
        .unwrap();
        assert_eq!(matches.len(), 2);
        assert_eq!(older, vec!["t-old-title", "t-old-msg"]);
    }
}
