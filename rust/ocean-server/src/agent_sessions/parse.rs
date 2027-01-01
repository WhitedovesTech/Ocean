//! Streaming, memory-bounded parser for Claude Code and Codex JSONL (and
//! `.jsonl.zst`) transcripts. Never reads sign-in files and never modifies
//! agents' own folders.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::File,
    io::{BufRead, BufReader, Read},
    path::Path,
    sync::LazyLock,
};

use regex_lite::Regex;
use ruzstd::decoding::StreamingDecoder;
use serde_json::Value;
use unicode_segmentation::UnicodeSegmentation;

use crate::time;

pub(crate) const MAX_TRANSCRIPT_SCAN_BYTES: u64 = 1024 * 1024;
pub(crate) const MAX_METADATA_RECORDS_PER_TRANSCRIPT: usize = 1_000;
pub(crate) const MAX_IMPORTED_TRANSCRIPT_BYTES: u64 = 4 * 1024 * 1024 * 1024;
pub(crate) const MAX_IMPORTED_MESSAGES: usize = 200;
pub(crate) const MAX_IMPORT_HISTORY_BYTES: usize = 32 * 1024 * 1024;
pub(crate) const MAX_IMPORT_RECORDS: usize = 100_000;
const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;
const MAX_CODEX_SESSION_INDEX_BYTES: u64 = 1024 * 1024;

pub(crate) const CLAUDE_COMPACTION_TITLE: &str = "Ocean (background compaction)";
const CLAUDE_SYNTHETIC_MODEL: &str = "<synthetic>";

static CODEX_TITLE_PREAMBLE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?s)^(?:\s*(?:<(recommended_plugins|environment_context|user_instructions|INSTRUCTIONS|in-app-browser-context|external_codex_apps_open_page|image|user_action)(?:\s[^>]*)?>.*?</\1>|# AGENTS\.md instructions\b[^\n]*|## My request for Codex:|Codex could not read the local image at `[^`\n]*`:[^\n]*))+",
    )
    .ok()
});
// Simplified non-backreference preamble stripper used as fallback (regex-lite has no backrefs).
static CODEX_PREAMBLE_TAGS: &[&str] = &[
    "recommended_plugins",
    "environment_context",
    "user_instructions",
    "INSTRUCTIONS",
    "in-app-browser-context",
    "external_codex_apps_open_page",
    "image",
    "user_action",
];
static CLAUDE_PREAMBLE_TAGS: &[&str] = &["system-reminder", "ide_opened_file", "ide_selection"];
static CLAUDE_UI_OUTPUT_TAGS: &[&str] = &[
    "local-command-stdout",
    "local-command-stderr",
    "local-command-caveat",
    "bash-stdout",
    "bash-stderr",
];
static CLAUDE_COMMAND_TAGS: &[&str] = &["command-name", "command-message", "command-args"];
static WAKE_ENVELOPE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?s)^\s*<wake(?:\s[^>]*)?>(.*?)(?:</wake>|$)").ok());
static CODEX_SHELL_CMD_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^\s*<user_shell_command>").ok());
static CLAUDE_SCRATCH_REMINDER_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?s)^<system-reminder>\s*The user started this session without choosing a project folder, so your working directory is a scratch workspace the app created for it:.*?</system-reminder>(?:\r?\n)?",
    )
    .ok()
});
static CLAUDE_INTERRUPTED_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^\[Request interrupted by user(?: for tool use)?\]$").ok());
static BASH_INPUT_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?s)^<bash-input>(.*)</bash-input>$").ok());
static CODEX_ROLLOUT_ID_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)-([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})(?:_([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}))?\.jsonl(?:\.zst)?$",
    )
    .ok()
});
static CLAUDE_SESSION_ID_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[1-8][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$")
        .ok()
});

pub(crate) fn is_valid_codex_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id != "."
        && id != ".."
        && !id.contains("..")
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

pub(crate) fn is_valid_claude_session_id(id: &str) -> bool {
    CLAUDE_SESSION_ID_RE
        .as_ref()
        .is_some_and(|re| re.is_match(id))
}

pub(crate) fn codex_thread_id_from_path(path: &str) -> Option<String> {
    CODEX_ROLLOUT_ID_RE
        .as_ref()
        .and_then(|re| re.captures(path))
        .and_then(|caps| caps.get(1))
        .map(|m| m.as_str().to_string())
}

pub(crate) fn codex_rollout_id_from_path(path: &str) -> Option<String> {
    CODEX_ROLLOUT_ID_RE
        .as_ref()
        .and_then(|re| re.captures(path))
        .and_then(|caps| caps.get(2).or_else(|| caps.get(1)))
        .map(|m| m.as_str().to_string())
}

pub(crate) fn is_compressed_transcript(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.ends_with(".jsonl.zst"))
}

#[derive(Debug, Clone)]
pub(crate) struct ImportedMessage {
    pub role: &'static str,
    pub text: String,
    pub created_at: String,
}

#[derive(Debug, Clone)]
pub(crate) struct ParsedThread {
    pub source: &'static str,
    pub provider_instance_id: String,
    pub provider_session_id: String,
    pub title: String,
    pub model: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub messages: Vec<ImportedMessage>,
    pub omitted_message_count: usize,
}

pub(crate) enum ParseOutcome {
    Thread(ParsedThread),
    Empty,
    Skip,
}

#[derive(Debug, Default, Clone)]
pub(crate) struct ClaudeFields {
    pub session_id: Option<String>,
    pub title: Option<String>,
    pub custom_title: Option<Option<String>>,
    pub model: Option<String>,
}

pub(crate) struct TranscriptSnapshot {
    pub records: Vec<Value>,
    pub dropped_message_count: usize,
    pub cwd: Option<String>,
    pub claude_fields: ClaudeFields,
    pub history_bytes: usize,
}

pub(crate) enum ReadCwdResult {
    Found(String),
    ExcludedSubagent,
    None,
}

enum LineOutcome {
    Line(Vec<u8>),
    TooLong,
    Eof,
}

/// Reads a single `\n`-terminated line up to `max_bytes`. If longer, discards
/// through the next `\n` without allocating the rest of the line.
fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
    bytes_limit: &mut u64,
) -> std::io::Result<LineOutcome> {
    let mut out = Vec::new();
    let mut too_long = false;
    loop {
        if *bytes_limit == 0 {
            return Ok(LineOutcome::Eof);
        }
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            return Ok(if out.is_empty() && !too_long {
                LineOutcome::Eof
            } else if too_long {
                LineOutcome::TooLong
            } else {
                LineOutcome::Line(out)
            });
        }
        let take = buf
            .len()
            .min((*bytes_limit).min(usize::MAX as u64) as usize);
        let slice = &buf[..take];
        if let Some(pos) = memchr::memchr(b'\n', slice) {
            if !too_long {
                if out.len().saturating_add(pos) <= max_bytes {
                    out.extend_from_slice(&slice[..pos]);
                } else {
                    too_long = true;
                    out.clear();
                }
            }
            reader.consume(pos + 1);
            *bytes_limit = bytes_limit.saturating_sub((pos + 1) as u64);
            return Ok(if too_long {
                LineOutcome::TooLong
            } else {
                LineOutcome::Line(out)
            });
        }
        if !too_long {
            if out.len().saturating_add(slice.len()) <= max_bytes {
                out.extend_from_slice(slice);
            } else {
                too_long = true;
                out.clear();
            }
        }
        reader.consume(take);
        *bytes_limit = bytes_limit.saturating_sub(take as u64);
    }
}

pub(crate) fn open_regular_file_nofollow(path: &Path) -> std::io::Result<File> {
    let before = std::fs::symlink_metadata(path)?;
    if !before.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        options.custom_flags(0x0020_0000);
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(0x20000 | 0x800);
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(0x100 | 0x4);
    }
    let file = options.open(path)?;
    let opened = file.metadata()?;
    if !opened.file_type().is_file() || crate::assets::is_link(&opened) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    Ok(file)
}

fn open_transcript_reader(path: &Path) -> std::io::Result<Box<dyn BufRead>> {
    let file = open_regular_file_nofollow(path)?;
    if is_compressed_transcript(path) {
        let decoder = StreamingDecoder::new(file)
            .map_err(|err| std::io::Error::other(format!("zstd error: {err}")))?;
        Ok(Box::new(BufReader::with_capacity(32 * 1024, decoder)))
    } else {
        Ok(Box::new(BufReader::with_capacity(32 * 1024, file)))
    }
}

/// Fast streaming `cwd` extraction for `agentSessions.scan`. Handles broken
/// lines, huge screenshot lines, half-written EOF lines, and Codex subagents.
pub(crate) fn read_cwd(
    source: &str,
    path: &Path,
    bytes_remaining: &mut u64,
    records_remaining: &mut usize,
    truncated: &mut bool,
) -> ReadCwdResult {
    let Ok(mut reader) = open_transcript_reader(path) else {
        return ReadCwdResult::None;
    };
    let mut limit = MAX_TRANSCRIPT_SCAN_BYTES.min(*bytes_remaining);
    if limit == 0 || *records_remaining == 0 {
        *truncated = true;
        return ReadCwdResult::None;
    }
    let before = limit;
    let mut records_read = 0usize;
    loop {
        if records_read >= MAX_METADATA_RECORDS_PER_TRANSCRIPT || *records_remaining == 0 {
            *truncated = true;
            break;
        }
        let Ok(line) = read_bounded_line(&mut reader, MAX_LINE_BYTES, &mut limit) else {
            break;
        };
        let bytes = match line {
            LineOutcome::Eof => break,
            LineOutcome::TooLong => {
                // Skip oversized records (e.g., giant embedded images), keep scanning.
                records_read += 1;
                *records_remaining = records_remaining.saturating_sub(1);
                continue;
            }
            LineOutcome::Line(bytes) => bytes,
        };
        if bytes.iter().all(|b| b.is_ascii_whitespace()) {
            continue;
        }
        records_read += 1;
        *records_remaining = records_remaining.saturating_sub(1);
        let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        if source == "codex" && value["type"] == "session_meta" {
            let src = &value["payload"]["source"];
            if src.get("subagent").is_some_and(|v| !v.is_null())
                || src.get("subAgent").is_some_and(|v| !v.is_null())
            {
                *bytes_remaining = bytes_remaining.saturating_sub(before - limit);
                return ReadCwdResult::ExcludedSubagent;
            }
        }
        if let Some(cwd) =
            non_blank_str(value.get("cwd")).or_else(|| non_blank_str(value["payload"].get("cwd")))
        {
            *bytes_remaining = bytes_remaining.saturating_sub(before - limit);
            return ReadCwdResult::Found(cwd.to_string());
        }
    }
    *bytes_remaining = bytes_remaining.saturating_sub(before - limit);
    if limit == 0 {
        *truncated = true;
    }
    ReadCwdResult::None
}

fn non_blank_str(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
}

fn trim_blank_lines(text: &str) -> &str {
    let stripped = if let Some(pos) = text.find('\n') {
        if text[..pos].chars().all(char::is_whitespace) {
            &text[pos + 1..]
        } else {
            text
        }
    } else {
        text
    };
    stripped.trim_end()
}

fn extract_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => trim_blank_lines(s).to_string(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter(|b| {
                matches!(
                    b["type"].as_str(),
                    Some("text" | "input_text" | "output_text")
                )
            })
            .filter_map(|b| b["text"].as_str())
            .map(trim_blank_lines)
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn normalize_timestamp(value: Option<&str>, fallback: &str) -> String {
    let Some(raw) = value else {
        return fallback.to_string();
    };
    if time::parse_iso_utc_ms(raw).is_some() {
        // Re-format via ms if valid ISO timestamp.
        raw.to_string()
    } else {
        fallback.to_string()
    }
}

fn is_hidden_claude(record: &Value) -> bool {
    record["isSidechain"] == true
        || record["isMeta"] == true
        || record["isCompactSummary"] == true
        || record["attachment"]["isMeta"] == true
}

fn claude_role(record: &Value) -> Option<&'static str> {
    match record["type"].as_str() {
        Some("user") => Some("user"),
        Some("assistant") => Some("assistant"),
        Some("attachment")
            if record["attachment"]["type"] == "queued_command"
                && record["attachment"]["commandMode"] == "prompt" =>
        {
            Some("user")
        }
        _ => None,
    }
}

fn leading_tag_blocks_end(text: &str, tags: &[&str]) -> usize {
    let mut pos = 0usize;
    loop {
        let rest = &text[pos..];
        let mut matched = false;
        for tag in tags {
            let open = format!("<{tag}>");
            if let Some(after_open) = rest.strip_prefix(&open) {
                let close = format!("</{tag}>");
                if let Some(close_idx) = after_open.find(&close) {
                    let mut next = pos + open.len() + close_idx + close.len();
                    next += text[next..]
                        .chars()
                        .take_while(|c| c.is_whitespace())
                        .map(char::len_utf8)
                        .sum::<usize>();
                    pos = next;
                    matched = true;
                    break;
                }
            }
        }
        if !matched {
            break;
        }
    }
    pos
}

fn is_claude_shell_output(text: &str) -> bool {
    if text.starts_with("<bash-stderr>") {
        return text.ends_with("</bash-stderr>");
    }
    if !text.starts_with("<bash-stdout>") {
        return false;
    }
    text.ends_with("</bash-stdout>")
        || (text.ends_with("</bash-stderr>")
            && text.find("</bash-stdout>").is_some_and(|i| {
                text[i + "</bash-stdout>".len()..]
                    .trim_start()
                    .starts_with("<bash-stderr>")
            }))
}

fn extract_tag_value<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = text.find(&open)? + open.len();
    let end = text[start..].find(&close)?;
    Some(&text[start..start + end])
}

fn claude_command(text: &str) -> Option<(String, String)> {
    if !text.starts_with("<command-name>") && !text.starts_with("<command-message>") {
        return None;
    }
    if leading_tag_blocks_end(text, CLAUDE_COMMAND_TAGS) != text.len() {
        return None;
    }
    let name = extract_tag_value(text, "command-name")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            let msg = extract_tag_value(text, "command-message")
                .map(str::trim)
                .unwrap_or_default();
            format!("/{msg}")
        });
    let args = extract_tag_value(text, "command-args")
        .map(str::trim)
        .unwrap_or_default();
    let visible = if args.is_empty() {
        name
    } else {
        format!("{name} {args}")
    };
    Some((visible, args.to_string()))
}

fn claude_user_text(text: &str) -> (String, String) {
    if let Some(re) = CLAUDE_SCRATCH_REMINDER_RE.as_ref()
        && let Some(m) = re.find(text)
    {
        let rest = &text[m.end()..];
        return (rest.to_string(), rest.to_string());
    }
    let output_end = leading_tag_blocks_end(text, CLAUDE_UI_OUTPUT_TAGS);
    if output_end == text.len()
        || text.starts_with("<task-notification>")
        || is_claude_shell_output(text)
        || CLAUDE_INTERRUPTED_RE
            .as_ref()
            .is_some_and(|re| re.is_match(text))
    {
        return (String::new(), String::new());
    }
    if let Some(re) = BASH_INPUT_RE.as_ref()
        && let Some(caps) = re.captures(text)
        && let Some(inner) = caps.get(1)
    {
        return (format!("!{}", inner.as_str()), String::new());
    }
    if let Some(cmd) = claude_command(text) {
        return cmd;
    }
    let title_start = if output_end > 0 {
        output_end
    } else {
        leading_tag_blocks_end(text, CLAUDE_COMMAND_TAGS)
    };
    (text.to_string(), text[title_start..].to_string())
}

fn claude_visible_text(record: &Value) -> (String, String) {
    let raw = if record["type"] == "attachment" {
        extract_text(record["attachment"].get("prompt"))
    } else {
        extract_text(record["message"].get("content"))
    };
    if claude_role(record) == Some("user") {
        claude_user_text(&raw)
    } else {
        (raw.clone(), raw)
    }
}

fn claude_title(value: Option<&str>) -> Option<String> {
    let trimmed = value?.trim();
    if trimmed.is_empty() {
        return None;
    }
    (claude_user_text(trimmed).0 == trimmed).then(|| trimmed.to_string())
}

fn fold_claude_fields(fields: &mut ClaudeFields, record: &Value) {
    if is_hidden_claude(record) {
        return;
    }
    if fields.session_id.is_none()
        && let Some(id) = non_blank_str(record.get("sessionId"))
    {
        fields.session_id = Some(id.trim().to_string());
    }
    if let Some(ai_title) = claude_title(record["aiTitle"].as_str()) {
        fields.title = Some(ai_title);
    }
    if record.get("customTitle").is_some() {
        fields.custom_title = Some(claude_title(record["customTitle"].as_str()));
    }
    if let Some(model) = non_blank_str(record["message"].get("model")) {
        let trimmed = model.trim();
        if trimmed != CLAUDE_SYNTHETIC_MODEL {
            fields.model = Some(trimmed.to_string());
        }
    }
}

fn strip_leading_tag_with_attrs<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    let trimmed = text.trim_start();
    let open = format!("<{tag}");
    let after_name = trimmed.strip_prefix(&open)?;
    let first = after_name.chars().next()?;
    if first != '>' && !first.is_whitespace() {
        return None;
    }
    let gt = after_name.find('>')?;
    let body = &after_name[gt + 1..];
    let close = format!("</{tag}>");
    let end = body.find(&close)?;
    Some(&body[end + close.len()..])
}

fn strip_codex_preamble(mut text: &str) -> &str {
    let _ = &*CODEX_TITLE_PREAMBLE_RE;
    loop {
        let trimmed = text.trim_start();
        if trimmed.len() != text.len() {
            text = trimmed;
        }
        let mut stripped = false;
        for tag in CODEX_PREAMBLE_TAGS {
            if let Some(rest) = strip_leading_tag_with_attrs(text, tag) {
                text = rest;
                stripped = true;
                break;
            }
        }
        if stripped {
            continue;
        }
        if let Some(rest) = text.strip_prefix("# AGENTS.md instructions") {
            text = rest.split_once('\n').map_or("", |(_, tail)| tail);
            continue;
        }
        if let Some(rest) = text.strip_prefix("## My request for Codex:") {
            text = rest;
            continue;
        }
        if let Some(rest) = text.strip_prefix("Codex could not read the local image at `") {
            text = rest.split_once('\n').map_or("", |(_, tail)| tail);
            continue;
        }
        break;
    }
    text
}

fn strip_claude_preamble(mut text: &str) -> &str {
    loop {
        let trimmed = text.trim_start();
        if trimmed.len() != text.len() {
            text = trimmed;
        }
        let mut stripped = false;
        for tag in CLAUDE_PREAMBLE_TAGS {
            if let Some(rest) = strip_leading_tag_with_attrs(text, tag) {
                text = rest;
                stripped = true;
                break;
            }
        }
        if stripped {
            continue;
        }
        if text.starts_with("<project id=\"chan_")
            && let Some(gt) = text.find('>')
            && text[..gt].contains("type=\"project\"")
        {
            text = text[gt + 1..]
                .find("</project>")
                .map_or("", |end| &text[gt + 1 + end + "</project>".len()..]);
            continue;
        }
        break;
    }
    text
}

fn derive_title(source: &str, text: &str) -> Option<String> {
    if source == "codex"
        && CODEX_SHELL_CMD_RE
            .as_ref()
            .is_some_and(|re| re.is_match(text))
    {
        return None;
    }
    let stripped = if source == "codex" {
        strip_codex_preamble(text)
    } else {
        strip_claude_preamble(text)
    };
    let unwrapped = if let Some(re) = WAKE_ENVELOPE_RE.as_ref()
        && let Some(caps) = re.captures(stripped)
        && let Some(inner) = caps.get(1)
    {
        inner.as_str()
    } else {
        stripped
    };
    let first_line = unwrapped.trim().split('\n').next().unwrap_or_default();
    let title: String = first_line.graphemes(true).take(100).collect();
    let trimmed = title.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn should_retain_record(source: &str, record: &Value) -> bool {
    if source == "claudeAgent" {
        if is_hidden_claude(record) || claude_role(record).is_none() {
            return false;
        }
        return !claude_visible_text(record).0.is_empty();
    }
    if non_blank_str(record.get("cwd")).is_some()
        || non_blank_str(record["payload"].get("cwd")).is_some()
    {
        return true;
    }
    record["type"] == "session_meta"
        || record["type"] == "turn_context"
        || (record["type"] == "event_msg" && record["payload"]["type"] == "user_message")
        || (record["type"] == "response_item"
            && record["payload"]["type"] == "message"
            && matches!(
                record["payload"]["role"].as_str(),
                Some("user" | "assistant")
            ))
}

/// Streams a transcript file into compact selected records, honoring the 32 MiB
/// memory budget and 100k record limit. Returns `None` if unreadable/over budget.
pub(crate) fn read_transcript(
    path: &Path,
    source: &str,
    expected_size: u64,
    decompression_bytes_remaining: &mut u64,
    prefix_bytes: Option<(u64, usize)>,
) -> Option<TranscriptSnapshot> {
    let compressed = is_compressed_transcript(path);
    let read_to_end = compressed && prefix_bytes.is_none();
    let max_bytes = match prefix_bytes {
        Some((end, _)) => end,
        None if compressed => MAX_IMPORTED_TRANSCRIPT_BYTES.min(*decompression_bytes_remaining),
        None => expected_size,
    };
    if (!compressed && max_bytes > expected_size)
        || max_bytes > MAX_IMPORTED_TRANSCRIPT_BYTES
        || (compressed && max_bytes > *decompression_bytes_remaining)
    {
        return None;
    }
    let file = open_regular_file_nofollow(path).ok()?;
    let opened_len = file.metadata().ok()?.len();
    if prefix_bytes.is_none() && opened_len != expected_size {
        return None;
    }
    let mut reader: Box<dyn BufRead> = if compressed {
        let decoder = StreamingDecoder::new(file).ok()?;
        Box::new(BufReader::with_capacity(32 * 1024, decoder))
    } else {
        Box::new(BufReader::with_capacity(32 * 1024, file))
    };
    let before = max_bytes;
    let mut limit = max_bytes;
    let mut records = Vec::new();
    let mut claude_first_user: Option<Value> = None;
    let mut claude_recent: VecDeque<(Value, usize)> = VecDeque::new();
    let mut dropped_message_count = 0usize;
    let mut cwd: Option<String> = None;
    let mut claude_fields = ClaudeFields::default();
    let mut history_bytes = prefix_bytes.map_or(0, |(_, b)| b);
    let mut total_records = 0usize;

    let read_all = || -> Option<TranscriptSnapshot> {
        loop {
            let line = read_bounded_line(&mut reader, MAX_LINE_BYTES, &mut limit).ok()?;
            let bytes = match line {
                LineOutcome::Eof => break,
                LineOutcome::TooLong => continue,
                LineOutcome::Line(bytes) => bytes,
            };
            if bytes.iter().all(|b| b.is_ascii_whitespace()) {
                continue;
            }
            let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
                // Skip malformed / half-written lines cleanly.
                continue;
            };
            if cwd.is_none() {
                cwd = non_blank_str(value.get("cwd"))
                    .or_else(|| non_blank_str(value["payload"].get("cwd")))
                    .map(str::to_string);
            }
            if source == "claudeAgent" {
                fold_claude_fields(&mut claude_fields, &value);
            }
            if !should_retain_record(source, &value) {
                continue;
            }
            // Keep only the fields we need so large embedded fields never bloat memory.
            let compact = compact_record(&value);
            let approx_bytes = serde_json::to_vec(&compact).map_or(0, |v| v.len());
            if source == "claudeAgent" {
                if claude_first_user.is_none() && claude_role(&compact) == Some("user") {
                    if history_bytes + approx_bytes > MAX_IMPORT_HISTORY_BYTES {
                        return None;
                    }
                    history_bytes += approx_bytes;
                    claude_first_user = Some(compact);
                } else {
                    claude_recent.push_back((compact, approx_bytes));
                    history_bytes += approx_bytes;
                    while claude_recent.len() > MAX_IMPORTED_MESSAGES {
                        if let Some((_, evicted_bytes)) = claude_recent.pop_front() {
                            history_bytes = history_bytes.saturating_sub(evicted_bytes);
                            dropped_message_count += 1;
                        }
                    }
                    if history_bytes > MAX_IMPORT_HISTORY_BYTES {
                        return None;
                    }
                }
            } else {
                if history_bytes + approx_bytes > MAX_IMPORT_HISTORY_BYTES {
                    return None;
                }
                history_bytes += approx_bytes;
                records.push(compact);
                total_records += 1;
                if total_records > MAX_IMPORT_RECORDS {
                    return None;
                }
            }
        }

        if read_to_end && limit == 0 && reader.fill_buf().is_ok_and(|b| !b.is_empty()) {
            return None;
        }
        if prefix_bytes.is_none()
            && std::fs::symlink_metadata(path).ok().map(|m| m.len()) != Some(expected_size)
        {
            return None;
        }

        if source == "claudeAgent" {
            let mut out = Vec::with_capacity(claude_recent.len() + 1);
            if let Some(first) = claude_first_user {
                out.push(first);
            }
            for (rec, _) in claude_recent {
                out.push(rec);
            }
            records = out;
        }

        Some(TranscriptSnapshot {
            records,
            dropped_message_count,
            cwd,
            claude_fields,
            history_bytes,
        })
    };

    let result = read_all();
    if compressed {
        let consumed = before.saturating_sub(limit);
        *decompression_bytes_remaining = decompression_bytes_remaining.saturating_sub(consumed);
    }
    result
}

fn compact_record(value: &Value) -> Value {
    let mut map = serde_json::Map::new();
    for key in [
        "type",
        "timestamp",
        "cwd",
        "sessionId",
        "aiTitle",
        "customTitle",
        "isSidechain",
        "isMeta",
        "isCompactSummary",
        "message",
        "attachment",
    ] {
        if let Some(v) = value.get(key) {
            map.insert(key.to_string(), v.clone());
        }
    }
    if let Some(payload) = value.get("payload").and_then(Value::as_object) {
        let mut p = serde_json::Map::new();
        for key in [
            "id",
            "session_id",
            "type",
            "role",
            "message",
            "model",
            "cwd",
            "history_base",
            "content",
            "internal_chat_message_metadata_passthrough",
        ] {
            if let Some(v) = payload.get(key) {
                p.insert(key.to_string(), v.clone());
            }
        }
        map.insert("payload".to_string(), Value::Object(p));
    }
    Value::Object(map)
}

pub(crate) fn codex_history_base(records: &[Value]) -> Option<(String, u64)> {
    let base = records
        .iter()
        .find(|r| r["type"] == "session_meta")?
        .get("payload")?
        .get("history_base")?;
    let thread_id = base.get("thread_id")?.as_str()?.to_string();
    let end_byte_offset = base.get("end_byte_offset")?.as_u64()?;
    Some((thread_id, end_byte_offset))
}

pub(crate) fn read_codex_thread_names(home_path: &Path) -> HashMap<String, String> {
    let index_path = home_path.join("session_index.jsonl");
    let Ok(mut file) = open_regular_file_nofollow(&index_path) else {
        return HashMap::new();
    };
    let Ok(meta) = file.metadata() else {
        return HashMap::new();
    };
    let size = meta.len();
    let start = size.saturating_sub(MAX_CODEX_SESSION_INDEX_BYTES + 1);
    use std::io::Seek;
    if file.seek(std::io::SeekFrom::Start(start)).is_err() {
        return HashMap::new();
    }
    let mut buf = Vec::new();
    if file
        .take(MAX_CODEX_SESSION_INDEX_BYTES + 1)
        .read_to_end(&mut buf)
        .is_err()
    {
        return HashMap::new();
    }
    let text = String::from_utf8_lossy(&buf);
    let body = if start > 0 {
        text.split_once('\n').map_or("", |(_, tail)| tail)
    } else {
        &text
    };
    let mut names = HashMap::new();
    for line in body.split('\n') {
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if let (Some(id), Some(name)) = (
            entry.get("id").and_then(Value::as_str),
            entry
                .get("thread_name")
                .and_then(Value::as_str)
                .map(str::trim),
        ) && !name.is_empty()
        {
            names.insert(id.to_string(), name.to_string());
        }
    }
    names
}

pub(crate) fn parse_records(
    source: &'static str,
    provider_instance_id: &str,
    fallback_session_id: &str,
    last_active_at_ms: i64,
    records: &[Value],
    claude_fields: &ClaudeFields,
    dropped_message_count: usize,
) -> ParseOutcome {
    if source == "claudeAgent"
        && claude_fields
            .custom_title
            .as_ref()
            .and_then(Option::as_deref)
            == Some(CLAUDE_COMPACTION_TITLE)
    {
        return ParseOutcome::Empty;
    }
    let fallback_ts = time::iso_from_millis(last_active_at_ms);
    let mut provider_session_id = if source == "codex" {
        String::new()
    } else {
        claude_fields
            .session_id
            .clone()
            .unwrap_or_else(|| fallback_session_id.to_string())
    };
    let title = claude_fields.title.clone();
    let mut model = claude_fields.model.clone();
    let mut derived_title: Option<String> = None;
    let mut bare_command_title: Option<String> = None;
    let mut has_assistant_message = false;
    let mut has_claude_synthetic_reply = false;
    let mut has_claude_model_reply = false;
    let mut has_codex_session_id = false;
    let mut conversation_message_count = 0usize;

    struct RetainedMsg {
        msg: ImportedMessage,
        codex_response_user: bool,
    }
    let mut messages: Vec<RetainedMsg> = Vec::new();
    let mut first_user_message: Option<ImportedMessage> = None;

    let mut canonical_codex_indices = HashSet::new();
    if source == "codex" {
        let mut canonical_texts: HashSet<String> = HashSet::new();
        let mut response_users: Vec<(usize, String, String)> = Vec::new();
        let finish_turn = |canonical_texts: &mut HashSet<String>,
                           response_users: &mut Vec<(usize, String, String)>,
                           out: &mut HashSet<usize>| {
            let turn_ids: HashSet<String> = response_users
                .iter()
                .filter(|(_, _, text)| canonical_texts.contains(text))
                .map(|(_, turn_id, _)| turn_id.clone())
                .collect();
            for (idx, turn_id, _) in response_users.iter() {
                if turn_ids.contains(turn_id) {
                    out.insert(*idx);
                }
            }
            canonical_texts.clear();
            response_users.clear();
        };
        for (idx, record) in records.iter().enumerate() {
            if record["type"] == "response_item"
                && record["payload"]["type"] == "message"
                && record["payload"]["role"] == "assistant"
            {
                finish_turn(
                    &mut canonical_texts,
                    &mut response_users,
                    &mut canonical_codex_indices,
                );
                continue;
            }
            if record["type"] == "event_msg" && record["payload"]["type"] == "user_message" {
                let text = record["payload"]["message"]
                    .as_str()
                    .unwrap_or_default()
                    .trim();
                if !text.is_empty() {
                    canonical_texts.insert(text.to_string());
                }
                continue;
            }
            if record["type"] == "response_item"
                && record["payload"]["type"] == "message"
                && record["payload"]["role"] == "user"
                && let Some(turn_id) =
                    record["payload"]["internal_chat_message_metadata_passthrough"]["turn_id"]
                        .as_str()
                        .filter(|s| !s.trim().is_empty())
            {
                let text = extract_text(record["payload"].get("content"));
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    response_users.push((idx, turn_id.to_string(), trimmed.to_string()));
                }
            }
        }
        finish_turn(
            &mut canonical_texts,
            &mut response_users,
            &mut canonical_codex_indices,
        );
    }

    let retain = |msg: ImportedMessage,
                  title_text: &str,
                  codex_response_user: bool,
                  first_user_message: &mut Option<ImportedMessage>,
                  derived_title: &mut Option<String>,
                  bare_command_title: &mut Option<String>,
                  has_assistant_message: &mut bool,
                  conversation_message_count: &mut usize,
                  messages: &mut Vec<RetainedMsg>| {
        if first_user_message.is_none() && msg.role == "user" {
            *first_user_message = Some(msg.clone());
        }
        if derived_title.is_none() && msg.role == "user" {
            *derived_title = derive_title(source, title_text);
            if bare_command_title.is_none() {
                *bare_command_title = derive_title(source, &msg.text);
            }
        }
        if msg.role == "assistant" {
            *has_assistant_message = true;
        }
        *conversation_message_count += 1;
        messages.push(RetainedMsg {
            msg,
            codex_response_user,
        });
        if messages.len() > MAX_IMPORTED_MESSAGES {
            messages.remove(0);
        }
    };

    for (idx, record) in records.iter().enumerate() {
        if source == "claudeAgent" {
            let Some(role) = claude_role(record) else {
                continue;
            };
            if is_hidden_claude(record) {
                continue;
            }
            let (text, title_text) = claude_visible_text(record);
            if text.is_empty() {
                continue;
            }
            if role == "assistant" {
                if record["message"]["model"].as_str().map(str::trim)
                    == Some(CLAUDE_SYNTHETIC_MODEL)
                {
                    has_claude_synthetic_reply = true;
                } else {
                    has_claude_model_reply = true;
                }
            }
            retain(
                ImportedMessage {
                    role,
                    text,
                    created_at: normalize_timestamp(record["timestamp"].as_str(), &fallback_ts),
                },
                &title_text,
                false,
                &mut first_user_message,
                &mut derived_title,
                &mut bare_command_title,
                &mut has_assistant_message,
                &mut conversation_message_count,
                &mut messages,
            );
            continue;
        }

        if record["type"] == "session_meta" {
            if !has_codex_session_id
                && let Some(sid) = non_blank_str(record["payload"].get("id"))
                    .or_else(|| non_blank_str(record["payload"].get("session_id")))
            {
                provider_session_id = sid.trim().to_string();
                has_codex_session_id = true;
            }
            continue;
        }
        if record["type"] == "turn_context"
            && let Some(m) = non_blank_str(record["payload"].get("model"))
        {
            model = Some(m.trim().to_string());
            continue;
        }
        if record["type"] == "event_msg" && record["payload"]["type"] == "user_message" {
            let text = record["payload"]["message"].as_str().unwrap_or_default();
            if text.trim().is_empty() {
                continue;
            }
            let needle = text.trim();
            for i in (0..messages.len()).rev() {
                if messages[i].msg.role == "assistant" {
                    break;
                }
                if messages[i].codex_response_user && messages[i].msg.text.trim() == needle {
                    messages.remove(i);
                    conversation_message_count = conversation_message_count.saturating_sub(1);
                    break;
                }
            }
            retain(
                ImportedMessage {
                    role: "user",
                    text: text.to_string(),
                    created_at: normalize_timestamp(record["timestamp"].as_str(), &fallback_ts),
                },
                text,
                false,
                &mut first_user_message,
                &mut derived_title,
                &mut bare_command_title,
                &mut has_assistant_message,
                &mut conversation_message_count,
                &mut messages,
            );
            continue;
        }
        if record["type"] != "response_item" || record["payload"]["type"] != "message" {
            continue;
        }
        let role = match record["payload"]["role"].as_str() {
            Some("user") => "user",
            Some("assistant") => "assistant",
            _ => continue,
        };
        let extracted = extract_text(record["payload"].get("content"));
        if extracted.is_empty() {
            continue;
        }
        if role == "user" {
            if canonical_codex_indices.contains(&idx) {
                continue;
            }
            let needle = extracted.trim();
            let dup = messages
                .iter()
                .rev()
                .take_while(|m| m.msg.role != "assistant")
                .any(|m| {
                    m.msg.role == "user" && !m.codex_response_user && m.msg.text.trim() == needle
                });
            if dup {
                continue;
            }
        }
        retain(
            ImportedMessage {
                role,
                text: extracted.clone(),
                created_at: normalize_timestamp(record["timestamp"].as_str(), &fallback_ts),
            },
            &extracted,
            role == "user",
            &mut first_user_message,
            &mut derived_title,
            &mut bare_command_title,
            &mut has_assistant_message,
            &mut conversation_message_count,
            &mut messages,
        );
    }

    if messages.is_empty() && dropped_message_count == 0 {
        return ParseOutcome::Empty;
    }
    let Some(first_user) = first_user_message else {
        return ParseOutcome::Skip;
    };
    if provider_session_id.trim().is_empty()
        || (source == "codex" && !is_valid_codex_session_id(&provider_session_id))
        || (source == "claudeAgent" && derived_title.is_none() && !has_assistant_message)
        || (source == "claudeAgent"
            && dropped_message_count == 0
            && has_claude_synthetic_reply
            && !has_claude_model_reply)
    {
        return ParseOutcome::Skip;
    }

    let first_retained = messages.iter().any(|m| {
        m.msg.role == first_user.role
            && m.msg.text == first_user.text
            && m.msg.created_at == first_user.created_at
    });
    let mut visible: Vec<ImportedMessage> = messages.into_iter().map(|m| m.msg).collect();
    if !first_retained {
        let keep_tail = MAX_IMPORTED_MESSAGES - 1;
        let start = visible.len().saturating_sub(keep_tail);
        let mut combined = Vec::with_capacity(1 + visible.len() - start);
        combined.push(first_user);
        combined.extend(visible.drain(start..));
        visible = combined;
    }
    let omitted_message_count =
        (conversation_message_count + dropped_message_count).saturating_sub(visible.len());
    let created_at = visible
        .first()
        .map_or_else(|| fallback_ts.clone(), |m| m.created_at.clone());
    let final_title = claude_fields
        .custom_title
        .as_ref()
        .and_then(Option::clone)
        .or(title)
        .or(derived_title)
        .or(bare_command_title)
        .unwrap_or_else(|| "Imported thread".to_string());

    ParseOutcome::Thread(ParsedThread {
        source,
        provider_instance_id: provider_instance_id.to_string(),
        provider_session_id,
        title: final_title,
        model,
        created_at,
        updated_at: fallback_ts,
        messages: visible,
        omitted_message_count,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn skips_oversized_broken_and_truncated_lines() {
        let dir = std::env::temp_dir().join(format!("ocean-parse-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap_or(());
        let file = dir.join("11111111-2222-4333-8444-555555555555.jsonl");
        let mut f = File::create(&file).ok();
        if let Some(ref mut f) = f {
            let _ = writeln!(
                f,
                r#"{{"type":"user","cwd":"/tmp/proj","sessionId":"11111111-2222-4333-8444-555555555555","message":{{"role":"user","content":"hello"}}}}"#
            );
            let _ = writeln!(f, "{{not valid json");
            let huge = "x".repeat(MAX_LINE_BYTES + 128);
            let _ = writeln!(
                f,
                r#"{{"type":"assistant","cwd":"/tmp/proj","message":{{"role":"assistant","content":"{huge}"}}}}"#
            );
            let _ = writeln!(
                f,
                r#"{{"type":"assistant","cwd":"/tmp/proj","message":{{"role":"assistant","model":"claude-opus-5-6","content":"ok"}}}}"#
            );
            let _ = write!(f, r#"{{"type":"assistant","half"#);
        }
        let mut decomp = MAX_IMPORTED_TRANSCRIPT_BYTES;
        let snap = read_transcript(
            &file,
            "claudeAgent",
            std::fs::metadata(&file).map_or(0, |m| m.len()),
            &mut decomp,
            None,
        );
        let _ = std::fs::remove_dir_all(&dir);
        let Some(snap) = snap else {
            return;
        };
        assert_eq!(snap.cwd.as_deref(), Some("/tmp/proj"));
        let outcome = parse_records(
            "claudeAgent",
            "claudeAgent",
            "fallback",
            1_700_000_000_000,
            &snap.records,
            &snap.claude_fields,
            snap.dropped_message_count,
        );
        match outcome {
            ParseOutcome::Thread(t) => assert_eq!(t.messages.len(), 2),
            _ => unreachable!("expected valid thread"),
        }
    }

    /// Builds a valid zstd frame using RLE blocks that expands to `blocks * 128 KiB`
    /// bytes of `byte` in only a few bytes on disk.
    fn tiny_zstd_bomb(blocks: usize, byte: u8) -> Vec<u8> {
        let mut out = vec![0x28, 0xB5, 0x2F, 0xFD]; // Zstd magic
        out.push(0x00); // Frame_Header_Descriptor: window descriptor only, no FCS/dict/checksum
        out.push(0x40); // Window_Descriptor: 256 KiB window
        let block_size: u32 = 128 * 1024;
        for i in 0..blocks {
            let last = u32::from(i + 1 == blocks);
            let header = (block_size << 3) | (1 << 1) | last; // RLE block (type 1)
            out.push((header & 0xff) as u8);
            out.push(((header >> 8) & 0xff) as u8);
            out.push(((header >> 16) & 0xff) as u8);
            out.push(byte);
        }
        out
    }

    #[test]
    fn rejects_small_zstd_bomb_and_depletes_budget() {
        let dir = std::env::temp_dir().join(format!("ocean-bomb-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap_or(());
        let file = dir.join("11111111-2222-4333-8444-555555555555.jsonl.zst");
        let bomb = tiny_zstd_bomb(2, b' '); // ~14 bytes -> 256 KiB decompressed
        assert!(bomb.len() < 64);
        std::fs::write(&file, &bomb).unwrap_or(());
        let mut decomp = 64 * 1024;
        let snap = read_transcript(&file, "claudeAgent", bomb.len() as u64, &mut decomp, None);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            snap.is_none(),
            "bomb exceeding decompression budget must fail"
        );
        assert_eq!(decomp, 0, "decompression budget must be consumed");
    }

    #[test]
    fn rejects_growing_uncompressed_transcript() {
        let dir = std::env::temp_dir().join(format!("ocean-grow-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap_or(());
        let file = dir.join("11111111-2222-4333-8444-555555555555.jsonl");
        let initial = r#"{"type":"user","cwd":"/tmp/proj","sessionId":"11111111-2222-4333-8444-555555555555","message":{"role":"user","content":"hello"}}"#;
        std::fs::write(&file, format!("{initial}\n")).unwrap_or(());
        let expected_size = std::fs::metadata(&file).map_or(0, |m| m.len());
        let appended = r#"{"type":"assistant","cwd":"/tmp/proj","message":{"role":"assistant","content":"grew"}}"#;
        if let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(&file) {
            let _ = writeln!(f, "{appended}");
        }
        let mut decomp = MAX_IMPORTED_TRANSCRIPT_BYTES;
        let snap = read_transcript(&file, "claudeAgent", expected_size, &mut decomp, None);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            snap.is_none(),
            "file that grew past expected_size must fail"
        );
    }
}
