//! Node's `searchContents`: the query is rewritten for `fff`'s grep so case,
//! regex and whole-word behave as Node's, and every hit is checked again.

use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{Read, Seek, SeekFrom},
    sync::LazyLock,
    time::{Duration, Instant},
};

use fff_search::{GrepMode, GrepSearchOptions};
use regex::Regex;
use serde_json::{Value, json};

use crate::search::{Failed, Index, is_ignored};

const TIME_BUDGET_MS: u64 = 250;
const MAX_PER_FILE: usize = 100;
/// `fff` cuts a line at this many bytes and reports no ranges past it.
const LINE_PREVIEW: usize = 512;
const WARMUP_TIMEOUT: Duration = Duration::from_secs(15);

fn regex(pattern: &str) -> Option<Regex> {
    Regex::new(pattern).ok()
}

macro_rules! fixed {
    ($name:ident, $pattern:expr) => {
        static $name: LazyLock<Option<Regex>> = LazyLock::new(|| regex($pattern));
    };
}

fixed!(WORD_CHARACTER, r"^[\p{Letter}\p{Mark}\p{Number}_]");
fixed!(BARE_WORD, r"^[\p{Letter}\p{Mark}\p{Number}_]+$");
fixed!(ASSERTIONS_ONLY, r"^(?:[$^]|\\[AbBz])*$");
fixed!(WORD_BRANCH, r"^(?:[\p{Letter}\p{Mark}\p{Number}_]\+?)+$");
fixed!(LETTER_OR_NUMBER, r"[\p{L}\p{N}]");
fixed!(SIGNIFICANT_SPACE, r"^ | $|  |\t");
fixed!(EXTENDED_OR_BRACED, r"\(\?[A-Za-z]*x|\\[ \t]|\{[^{}]*[ \t]");
fixed!(FILTER_ESCAPE, r"^\\[*!/]");

fn matches(pattern: &LazyLock<Option<Regex>>, text: &str) -> bool {
    pattern
        .as_ref()
        .is_some_and(|pattern| pattern.is_match(text))
}

fn is_word(c: Option<char>) -> bool {
    c.is_some_and(|c| matches(&WORD_CHARACTER, c.encode_utf8(&mut [0; 4])))
}

/// The `{...}` of a word, as `/\{(.*)\}/` captures it.
fn braces(word: &str) -> &str {
    word.find('{')
        .zip(word.rfind('}'))
        .filter(|(open, close)| close > open)
        .map_or("", |(open, close)| &word[open + 1..close])
}

/// A glob needs a wildcard plus a `/` or a lettered `{a,b}`.
fn grep_glob(word: &str) -> bool {
    let braces = braces(word);
    word.contains(['*', '?', '[', '{'])
        && (word.contains('/')
            || (braces.contains(',') && braces.chars().any(|c| c.is_ascii_alphabetic())))
}

fn filter_word(word: &str) -> bool {
    if word.starts_with('\\') {
        return false;
    }
    if word.starts_with('*') {
        return word
            .strip_prefix("*.")
            .is_some_and(|rest| !rest.is_empty() && !rest.contains(['*', '?', '[', '{']))
            || grep_glob(word);
    }
    if let Some(inner) = word.strip_prefix('!') {
        return filter_word(inner) || (inner.len() >= 3 && matches(&LETTER_OR_NUMBER, inner));
    }
    if word.starts_with('/') {
        return word.chars().any(|c| c != '/');
    }
    word.ends_with('/') || word.starts_with("type:") || grep_glob(word)
}

/// `fff` greps a lone `src/` or `/src` word as text.
fn lone_path_word(word: &str, words: usize) -> bool {
    words == 1
        && ((word.starts_with('/') && word.chars().skip(1).any(|c| c != '/'))
            || (word.ends_with('/') && !word.starts_with(['*', '!'])))
}

fn plain_filter_word(word: &str, words: usize) -> bool {
    if lone_path_word(word, words) || !filter_word(word) {
        return false;
    }
    !grep_glob(word) || word.contains('/') || word.starts_with('!') || word.starts_with("*.")
}

/// The words of a query with their byte offsets.
fn words(query: &str) -> Vec<(usize, &str)> {
    let mut out = Vec::new();
    let mut start = None;
    for (at, c) in query.char_indices() {
        match (c.is_whitespace(), start) {
            (false, None) => start = Some(at),
            (true, Some(from)) => {
                out.push((from, &query[from..at]));
                start = None;
            }
            _ => {}
        }
    }
    if let Some(from) = start {
        out.push((from, &query[from..]));
    }
    out
}

fn insert_flags(query: &str, flags: &str) -> String {
    let all = words(query);
    let found = all
        .iter()
        .find(|(_, word)| lone_path_word(word, all.len()) || !filter_word(word));
    let Some((at, word)) = found else {
        return query.to_string();
    };
    let flag = if filter_word(&format!("{flags}{word}")) {
        format!(r"\x00{{0}}{flags}")
    } else {
        flags.to_string()
    };
    format!("{}{flag}{}", &query[..*at], &query[*at..])
}

fn char_start_before(text: &str, at: usize) -> usize {
    text[..at].char_indices().next_back().map_or(0, |(i, _)| i)
}

/// `fff` joins search words with one space before compiling; significant spaces
/// and tabs are spelled out.
fn preserve_whitespace(query: &str) -> String {
    if !matches(&SIGNIFICANT_SPACE, query)
        || query.trim().is_empty()
        || matches(&EXTENDED_OR_BRACED, query)
    {
        return query.to_string();
    }
    rewrite_runs(
        query,
        filter_word,
        |raw, escaped| {
            if escaped || !matches(&SIGNIFICANT_SPACE, raw) {
                return raw.to_string();
            }
            let encoded = raw.replace(' ', r"\x20").replace('\t', r"\x09");
            if filter_word(&encoded) {
                raw.to_string()
            } else {
                encoded
            }
        },
        str::to_string,
    )
}

/// Splits a query into runs of search words and the filter words between them.
fn rewrite_runs(
    query: &str,
    is_filter: impl Fn(&str) -> bool,
    run: impl Fn(&str, bool) -> String,
    kept: impl Fn(&str) -> String,
) -> String {
    let mut result = String::new();
    let mut index = 0;
    let mut run_start: Option<usize> = None;
    let mut escaped = false;
    for (start, word) in words(query) {
        let end = start + word.len();
        if is_filter(word) {
            if let Some(from) = run_start.take() {
                // One whitespace character next to a filter separates the words.
                let separator = char_start_before(query, start);
                result.push_str(&run(&query[from..separator], std::mem::take(&mut escaped)));
                result.push_str(&kept(&query[separator..end]));
            } else {
                result.push_str(&kept(&query[index..end]));
            }
            index = end;
            continue;
        }
        if run_start.is_none() {
            let separator = match index {
                0 => 0,
                _ => index + query[index..].chars().next().map_or(0, char::len_utf8),
            };
            result.push_str(&query[index..separator]);
            run_start = Some(separator);
        }
        escaped |= matches(&FILTER_ESCAPE, word);
        index = end;
    }
    match run_start {
        Some(from) => result.push_str(&run(&query[from..], escaped)),
        None => result.push_str(&query[index..]),
    }
    result
}

fn case_forms(letter: char) -> Vec<String> {
    let lower: String = letter.to_lowercase().collect();
    let upper: String = letter.to_uppercase().collect();
    if upper == "Σ" {
        return vec!["Σ".into(), "σ".into(), "ς".into()];
    }
    if lower == "ß" {
        return vec!["ß".into(), "ẞ".into()];
    }
    let mut forms = vec![letter.to_string()];
    if lower != letter.to_string() {
        forms.push(lower.clone());
    }
    if upper != letter.to_string() && upper != lower && upper.to_lowercase() == lower {
        forms.push(upper);
    }
    forms
}

fn escape(input: &str) -> String {
    let mut out = String::new();
    for c in input.chars() {
        if "\\^$.*+?()[]{}|/".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn fold_case(query: &str) -> String {
    query
        .chars()
        .map(|letter| {
            if letter.is_ascii_alphabetic() {
                return format!(
                    "[{}{}]",
                    letter.to_ascii_lowercase(),
                    letter.to_ascii_uppercase()
                );
            }
            let forms = case_forms(letter);
            if forms.len() == 1 {
                escape(&letter.to_string())
            } else {
                format!(
                    "(?:{})",
                    forms
                        .iter()
                        .map(|form| escape(form))
                        .collect::<Vec<_>>()
                        .join("|")
                )
            }
        })
        .collect()
}

fn fold_literal_query(query: &str) -> String {
    let count = words(query).len();
    rewrite_runs(
        query,
        |word| plain_filter_word(word, count),
        |raw, _| {
            let folded: String = fold_case(raw)
                .chars()
                .map(|c| match c {
                    c if c.is_whitespace() && u32::from(c) <= 0x7f => {
                        format!("\\x{:02x}", u32::from(c))
                    }
                    c if c.is_whitespace() => format!("\\u{{{:x}}}", u32::from(c)),
                    c => c.to_string(),
                })
                .collect();
            if filter_word(&folded)
                || matches(&FILTER_ESCAPE, &folded)
                || folded.starts_with(['!', '*'])
            {
                format!(r"\x00{{0}}{folded}")
            } else {
                folded
            }
        },
        str::to_lowercase,
    )
}

fn folds_case(query: &str) -> bool {
    let all = words(query);
    all.iter()
        .filter(|(_, word)| !plain_filter_word(word, all.len()))
        .any(|(_, word)| {
            word.chars()
                .any(|letter| !letter.is_ascii() && case_forms(letter).len() > 1)
        })
}

/// The query for `fff` and whether it is a regex.
fn content_query(query: &str, case_sensitive: bool, use_regex: bool) -> (String, bool) {
    if use_regex {
        let spaced = preserve_whitespace(query);
        let flags = if case_sensitive { "(?R)" } else { "(?Ri)" };
        return (insert_flags(&spaced, flags), true);
    }
    if case_sensitive {
        return (query.to_string(), false);
    }
    if folds_case(query) {
        (fold_literal_query(query), true)
    } else {
        (query.to_lowercase(), false)
    }
}

fn simplify_whole_word(query: &str) -> Option<String> {
    let mut branches: Vec<&str> = query
        .split('|')
        .filter(|branch| !matches(&ASSERTIONS_ONLY, branch))
        .collect();
    if branches.len() > 1 && branches.iter().all(|branch| matches(&BARE_WORD, branch)) {
        // The first alternative wins before the whole-word check rejects a prefix.
        branches.sort_by_key(|branch| std::cmp::Reverse(branch.encode_utf16().count()));
        return Some(branches.join("|"));
    }
    branches
        .iter()
        .all(|branch| matches(&WORD_BRANCH, branch))
        .then(|| branches.join("|"))
}

const CONTINUATION: &str = r"[\x80-\xBF]";
const NON_WORD: &str = r"(?u:[^\p{L}\p{M}\p{N}_\x0a])";
const BAD_SECOND_OF_3: &str = r"(?:\xE0[\x80-\x9F]|\xED[\xA0-\xBF])";
const BAD_SECOND_OF_4: &str = r"(?:\xF0[\x80-\x8F]|\xF4[\x90-\xBF])";

/// The line's edge, a character that is not a word character, or bytes that are
/// not UTF-8, on the start side.
fn word_start() -> String {
    let ill = [
        r"[\xC0-\xFF]".to_string(),
        format!(r"(?:^|[^\x80-\xBF\xC2-\xF4\x0a]){CONTINUATION}{{1,3}}"),
        format!(r"[\xC2-\xDF]{CONTINUATION}{{2,3}}"),
        format!(r"[\xE0-\xEF](?:{CONTINUATION}|{CONTINUATION}{{3}})"),
        format!(r"[\xF0-\xF4]{CONTINUATION}{{1,2}}"),
        format!(r"{CONTINUATION}{{4}}"),
        format!(r"{BAD_SECOND_OF_3}{CONTINUATION}"),
        format!(r"{BAD_SECOND_OF_4}{CONTINUATION}{{2}}"),
    ]
    .join("|");
    format!("(?:^|{NON_WORD}|{ill})")
}

fn word_end() -> String {
    let none = r"(?:$|[^\x80-\xBF\x0a])";
    let ill = [
        r"[\x80-\xC1\xF5-\xFF]".to_string(),
        format!(r"[\xC2-\xF4]{none}"),
        format!(r"[\xE0-\xF4]{CONTINUATION}{none}"),
        format!(r"[\xF0-\xF4]{CONTINUATION}{{2}}{none}"),
        BAD_SECOND_OF_3.to_string(),
        BAD_SECOND_OF_4.to_string(),
    ]
    .join("|");
    format!("(?:$|{NON_WORD}|{ill})")
}

struct Prefilter {
    pattern: String,
    word: Option<Regex>,
    exact: String,
}

fn can_prefilter(query: &str, whole_word: bool, use_regex: bool) -> bool {
    whole_word
        && !use_regex
        && query.chars().next().is_some_and(|c| is_word(Some(c)))
        && is_word(query.chars().next_back())
        && !query
            .chars()
            .any(|c| c.is_whitespace() || c == '\u{85}' || c == '\\')
        && !filter_word(query)
}

fn prefilter(query: &str, case_sensitive: bool) -> Prefilter {
    if query.is_ascii() {
        let escaped = escape(query);
        let flags = if case_sensitive { "-u" } else { "i-u" };
        return Prefilter {
            pattern: format!(r"(?{flags})\b{escaped}\b"),
            // Without `u`, `i` folds ASCII only.
            word: regex(&if case_sensitive {
                escaped.clone()
            } else {
                format!("(?i-u){escaped}")
            }),
            exact: format!("{}(?{flags}:{escaped}){}", word_start(), word_end()),
        };
    }
    let (search, is_regex) = content_query(query, case_sensitive, false);
    let literal = if is_regex {
        search.clone()
    } else {
        escape(&search)
    };
    let word = if case_sensitive || is_regex || search.chars().any(char::is_uppercase) {
        literal
    } else {
        literal
            .chars()
            .map(|c| match c {
                'a'..='z' => format!("[{c}{}]", c.to_ascii_uppercase()),
                other => other.to_string(),
            })
            .collect()
    };
    let pattern = format!("{}{word}{}", word_start(), word_end());
    Prefilter {
        pattern: pattern.clone(),
        word: regex(&word),
        exact: pattern,
    }
}

fn whole_word_regex(search: &str, word_only: bool) -> String {
    if word_only {
        format!("{}(?:{search}){}", word_start(), word_end())
    } else {
        format!(
            r"(?:(?u:\b)|{})(?:{search})(?:(?u:\b)|{})",
            word_start(),
            word_end()
        )
    }
}

/// Edges for the search itself, so hits inside longer words do not use up a
/// file's matches.
fn regex_prefilter(search: &str) -> Option<String> {
    if search.contains(['\u{85}', '\u{feff}']) || matches(&EXTENDED_OR_BRACED_X, search) {
        return None;
    }
    let all: Vec<&str> = search.split_whitespace().collect();
    let is_filter = |word: &str| {
        let braces = braces(word);
        word.starts_with(['*', '!'])
            || word.contains('/')
            || word.starts_with("type:")
            || (braces.contains(',') && braces.chars().any(|c| c.is_ascii_alphabetic()))
    };
    let (first, last) = (all.first()?, all.last()?);
    if is_filter(first) || is_filter(last) {
        return None;
    }
    if all.len() > 1
        && last
            .find('{')
            .is_some_and(|open| last[open..].contains(','))
    {
        return None;
    }
    Some(format!(
        r"\x00{{0}}(?-u:\b{{start-half}}|\b)(?:{})(?-u:\b{{end-half}}|\b)",
        all.join(" ")
    ))
}

fixed!(EXTENDED_OR_BRACED_X, r"\(\?[A-Za-z-]*x");

fn whole_word_range(line: &str, start: usize, end: usize) -> bool {
    if end <= start {
        return false;
    }
    let before = |at: usize| line[..at].chars().next_back();
    let at = |at: usize| line[at..].chars().next();
    let left = start == 0 || !is_word(before(start)) || !is_word(at(start));
    let right = end >= line.len() || !is_word(at(end)) || !is_word(before(end));
    left && right
}

/// Byte ranges of the word in a line; a rejected hit is retried one character on.
fn word_ranges(line: &str, word: Option<&Regex>) -> Vec<(usize, usize)> {
    let Some(word) = word else {
        return Vec::new();
    };
    let mut ranges = Vec::new();
    let mut from = 0;
    while let Some(found) = word.find_at(line, from) {
        if whole_word_range(line, found.start(), found.end()) {
            ranges.push((found.start(), found.end()));
            from = found.end().max(found.start() + 1);
        } else {
            from = found.start()
                + line[found.start()..]
                    .chars()
                    .next()
                    .map_or(1, char::len_utf8);
        }
        if from > line.len() || !line.is_char_boundary(from) {
            break;
        }
    }
    ranges
}

fn utf16(text: &str) -> usize {
    text.encode_utf16().count()
}

/// Byte offsets in the raw line as JavaScript string indexes.
fn string_ranges(line: &str, raw: Option<&[u8]>, ranges: &[(u32, u32)]) -> Vec<(usize, usize)> {
    let bytes = raw.unwrap_or(line.as_bytes());
    let length = utf16(line);
    let index = |offset: u32| {
        let offset = (offset as usize).min(bytes.len());
        utf16(&String::from_utf8_lossy(&bytes[..offset])).min(length)
    };
    ranges
        .iter()
        .map(|(start, end)| (index(*start), index(*end)))
        .collect()
}

/// The bytes of a line at its offset, when they are still the line `fff` saw.
fn raw_line(index: &Index, path: &str, offset: u64, shown: &str, limit: usize) -> Option<Vec<u8>> {
    let mut file = File::open(index.cwd().join(path)).ok()?;
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut bytes = Vec::new();
    file.take(limit as u64).read_to_end(&mut bytes).ok()?;
    let newline = bytes.iter().position(|byte| *byte == b'\n');
    let ended = newline.is_some() || bytes.len() < limit;
    bytes.truncate(newline.unwrap_or(bytes.len()));
    while ended && bytes.last() == Some(&b'\r') {
        bytes.pop();
    }
    let decoded = String::from_utf8_lossy(&bytes);
    let cut = !ended || limit > LINE_PREVIEW;
    let same = if cut {
        decoded.starts_with(shown)
    } else {
        decoded == shown
    };
    same.then_some(bytes)
}

struct Hit {
    path: String,
    line: u64,
    offset: u64,
    content: String,
    ranges: Vec<(u32, u32)>,
}

struct Page {
    hits: Vec<Hit>,
    next: usize,
    fallback: Option<String>,
}

// One argument for each option of the engine's search that varies.
#[allow(clippy::too_many_arguments)]
fn grep(
    index: &Index,
    query: &str,
    is_regex: bool,
    smart_case: bool,
    per_file: usize,
    page: usize,
    offset: usize,
    budget_ms: u64,
) -> Result<Page, Failed> {
    let guard = index.picker().read().map_err(|error| Failed {
        failure: "search_index_search_failed",
        detail: Some(error.to_string()),
        timeout: false,
    })?;
    let picker = guard.as_ref().ok_or(Failed {
        failure: "search_index_search_failed",
        detail: Some("File picker not initialized.".to_string()),
        timeout: false,
    })?;
    let parsed = fff_search::grep::parse_grep_query(query);
    let result = picker.grep(
        &parsed,
        &GrepSearchOptions {
            max_file_size: 10 * 1024 * 1024,
            max_matches_per_file: per_file,
            smart_case,
            casing: None,
            file_offset: offset,
            page_limit: page,
            mode: if is_regex {
                GrepMode::Regex
            } else {
                GrepMode::PlainText
            },
            time_budget_ms: budget_ms,
            enforce_time_budget: false,
            before_context: 0,
            after_context: 0,
            classify_definitions: false,
            trim_whitespace: false,
            abort_signal: None,
        },
    );
    let hits = result
        .matches
        .iter()
        .filter_map(|found| {
            let file = result.files.get(found.file_index)?;
            Some(Hit {
                path: file.relative_path(picker),
                line: found.line_number,
                offset: found.byte_offset,
                content: found
                    .line_content
                    .split('\0')
                    .next()
                    .unwrap_or("")
                    .to_string(),
                ranges: found.match_byte_offsets.iter().copied().collect(),
            })
        })
        .collect();
    Ok(Page {
        hits,
        next: result.next_file_offset,
        fallback: result.regex_fallback_error,
    })
}

/// The content index is warmed before it answers.
fn wait_warm(index: &Index) {
    let deadline = Instant::now() + WARMUP_TIMEOUT;
    loop {
        let ready = index.picker().read().is_ok_and(|guard| {
            guard.as_ref().is_some_and(|picker| {
                let progress = picker.get_scan_progress();
                !progress.is_scanning && progress.is_warmup_complete
            })
        });
        if ready || Instant::now() >= deadline {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// `fff`'s errors without the flags this module added.
fn strip_flags(error: &str) -> String {
    error.replace("(?Ri)", "(?i)").replace("(?R)", "")
}

pub(crate) struct Query<'a> {
    pub query: &'a str,
    pub limit: usize,
    pub case_sensitive: bool,
    pub whole_word: bool,
    pub use_regex: bool,
}

pub(crate) fn search(index: &Index, input: &Query<'_>) -> Result<Value, Failed> {
    let word_regex = (input.whole_word && input.use_regex)
        .then(|| simplify_whole_word(input.query))
        .flatten();
    if word_regex.as_deref() == Some("") {
        return Ok(json!({"matches": [], "truncated": false}));
    }
    let query = word_regex.as_deref().unwrap_or(input.query);
    wait_warm(index);
    let ignored = index.ignored_paths();
    let whole = can_prefilter(input.query, input.whole_word, input.use_regex)
        .then(|| prefilter(input.query, input.case_sensitive));
    let (mut search, mut is_regex) = match &whole {
        Some(whole) => (whole.pattern.clone(), true),
        None => content_query(query, input.case_sensitive, input.use_regex),
    };
    let deadline = Instant::now() + Duration::from_millis(TIME_BUDGET_MS);
    // Wrapping makes some invalid regexes valid, so the typed one compiles first.
    let mut wrapped = (is_regex && input.whole_word && whole.is_none())
        .then(|| regex_prefilter(&search))
        .flatten();
    if wrapped.is_some() {
        let typed = grep(index, &search, true, false, 1, 1, 0, TIME_BUDGET_MS)?;
        if typed.fallback.is_some() {
            wrapped = None;
        } else if typed.hits.is_empty() && typed.next == 0 {
            return Ok(json!({"matches": [], "truncated": false}));
        }
    }
    let raw_page = if input.whole_word {
        input.limit.max(MAX_PER_FILE)
    } else {
        input.limit
    };
    let per_file = MAX_PER_FILE.min(raw_page) + 1;
    let mut matches_out: Vec<Value> = Vec::new();
    let mut counts: HashMap<String, usize> = HashMap::new();
    let mut capped = false;
    let mut next = 0;
    let mut fallback_error: Option<String> = None;
    loop {
        let remaining = deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            .max(1) as u64;
        let offset = next;
        let result = grep(
            index,
            wrapped.as_deref().unwrap_or(&search),
            is_regex,
            !input.case_sensitive && !is_regex,
            per_file,
            raw_page,
            offset,
            remaining,
        )?;
        // `fff` searches an invalid pattern as text, which would keep the flags.
        if is_regex
            && (!input.case_sensitive || search != query)
            && let Some(error) = &result.fallback
        {
            fallback_error = Some(strip_flags(error));
            (search, is_regex) = content_query(input.query, input.case_sensitive, false);
            continue;
        }
        let visible: Vec<&Hit> = result
            .hits
            .iter()
            .filter(|hit| !is_ignored(&ignored, &hit.path))
            .collect();
        let mut ranges: Vec<Vec<(usize, usize)>> = visible
            .iter()
            .map(|hit| match &whole {
                Some(whole) => word_ranges(&hit.content, whole.word.as_ref())
                    .into_iter()
                    .map(|(start, end)| (utf16(&hit.content[..start]), utf16(&hit.content[..end])))
                    .collect(),
                None => {
                    let raw = (hit.content.contains('\u{fffd}') && !hit.ranges.is_empty())
                        .then(|| raw_line(index, &hit.path, hit.offset, &hit.content, LINE_PREVIEW))
                        .flatten();
                    let found = string_ranges(&hit.content, raw.as_deref(), &hit.ranges);
                    if input.whole_word {
                        found
                            .into_iter()
                            .filter(|(start, end)| {
                                let byte = |units: usize| byte_of(&hit.content, units);
                                whole_word_range(&hit.content, byte(*start), byte(*end))
                            })
                            .collect()
                    } else {
                        found
                    }
                }
            })
            .collect();
        let long = |hit: &Hit| hit.content.len() > LINE_PREVIEW - 4;
        if input.whole_word {
            for (hit, ranges) in visible.iter().zip(&mut ranges) {
                let length = utf16(&hit.content);
                if long(hit) && ranges.iter().any(|(_, end)| *end == length) {
                    // A character can straddle the cut, so more bytes are read.
                    let line =
                        raw_line(index, &hit.path, hit.offset, &hit.content, LINE_PREVIEW + 4)
                            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
                    ranges.retain(|(start, end)| {
                        *end < length
                            || line.as_deref().is_some_and(|line| {
                                whole_word_range(line, byte_of(line, *start), byte_of(line, *end))
                            })
                    });
                }
            }
        }
        // ASCII edges admit other neighbours; if they filled a file's cap, use
        // the exact edges before moving past the file.
        if let Some(whole) = &whole
            && search != whole.exact
            && visible.len() > MAX_PER_FILE
        {
            let mut by_file: HashMap<&str, (usize, bool)> = HashMap::new();
            for (hit, ranges) in visible.iter().zip(&ranges) {
                let found = by_file.entry(&hit.path).or_default();
                found.0 += 1;
                found.1 |= ranges.is_empty();
            }
            if by_file
                .values()
                .any(|(lines, rejected)| *lines > MAX_PER_FILE && *rejected)
            {
                search = whole.exact.clone();
                continue;
            }
        }
        // A hit past the preview has no range, so `fff` checks the whole line.
        let mut confirmed: HashSet<(String, u64)> = HashSet::new();
        if input.whole_word
            && result.fallback.is_none()
            && visible
                .iter()
                .zip(&ranges)
                .any(|(hit, ranges)| ranges.is_empty() && long(hit))
        {
            let confirm = whole.as_ref().map_or_else(
                || {
                    let typed = if is_regex {
                        search.clone()
                    } else {
                        let flag = if input.case_sensitive { "" } else { "i" };
                        format!("(?{flag}:{})", escape(input.query))
                    };
                    whole_word_regex(&typed, word_regex.is_some())
                },
                |whole| whole.exact.clone(),
            );
            let budget = deadline
                .saturating_duration_since(Instant::now())
                .as_millis()
                .max(1) as u64;
            let again = grep(
                index, &confirm, true, false, per_file, raw_page, offset, budget,
            )?;
            if again.fallback.is_none() {
                confirmed.extend(again.hits.into_iter().map(|hit| (hit.path, hit.line)));
            }
        }
        for (hit, ranges) in visible.iter().zip(ranges) {
            if input.whole_word
                && ranges.is_empty()
                && (!confirmed.contains(&(hit.path.clone(), hit.line))
                    || (word_regex.is_none() && !long(hit)))
            {
                continue;
            }
            let path = hit.path.replace('\\', "/");
            let count = counts.entry(path.clone()).or_default();
            if *count >= MAX_PER_FILE {
                capped = true;
                continue;
            }
            *count += 1;
            matches_out.push(json!({
                "path": path,
                "lineNumber": hit.line,
                "lineContent": hit.content,
                "matchRanges": ranges
                    .iter()
                    .map(|(start, end)| json!({"start": start, "end": end}))
                    .collect::<Vec<_>>(),
            }));
        }
        next = result.next;
        if let Some(error) = &result.fallback {
            fallback_error.get_or_insert_with(|| strip_flags(error));
        }
        if !(matches_out.len() < input.limit && next != 0 && Instant::now() < deadline) {
            break;
        }
    }
    let truncated = matches_out.len() > input.limit || capped || next != 0;
    matches_out.truncate(input.limit);
    let mut result = json!({"matches": matches_out, "truncated": truncated});
    if let Some(error) = fallback_error {
        result["regexFallbackError"] = error.into();
    }
    Ok(result)
}

/// The byte offset of a JavaScript string index.
fn byte_of(line: &str, units: usize) -> usize {
    let mut seen = 0;
    for (at, c) in line.char_indices() {
        if seen >= units {
            return at;
        }
        seen += c.len_utf16();
    }
    line.len()
}
