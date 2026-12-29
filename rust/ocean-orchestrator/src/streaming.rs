//! `assistantStreaming.ts` and `turnUsageCheckpoints.ts`: which snapshots of a
//! streaming turn are stored now, and which wait.

use serde_json::{Value, json};

use crate::rules::*;

/// Long enough to ride out normal gaps between chunks.
const IDLE_FLUSH_MS: i64 = 800;
const PARAGRAPH_INTERVAL_MS: i64 = 400;
const USAGE_CHECKPOINT_MS: i64 = 10_000;

/// Where a fenced code block opened and what would close it.
#[derive(Debug, Clone)]
struct Fence {
    marker: u8,
    length: usize,
    indent: usize,
    /// A fence opened on a list item line ends with the item.
    min_indent: usize,
}

#[derive(Debug, Clone, Default)]
struct Scan {
    text: String,
    /// Start of the partial line; every line before it has been scanned.
    line_start: usize,
    fence: Option<Fence>,
    boundary: Option<usize>,
    title_awaiting_content: bool,
}

fn is_space(byte: u8) -> bool {
    byte == b' ' || byte == b'\t'
}

/// The column after the spaces and tabs from `i`, with 4-column tab stops.
fn skip_indent(line: &[u8], mut i: usize, mut column: usize) -> (usize, usize) {
    while let Some(&byte) = line.get(i) {
        match byte {
            b' ' => column += 1,
            b'\t' => column += 4 - (column % 4),
            _ => break,
        }
        i += 1;
    }
    (i, column)
}

fn leading_indent(line: &[u8]) -> usize {
    skip_indent(line, 0, 0).1
}

/// The length of a list marker (`-`, `*`, `+`, `12.`) at `i`.
fn list_marker(line: &[u8], i: usize) -> Option<usize> {
    let rest = line.get(i..)?;
    if rest
        .first()
        .is_some_and(|b| matches!(b, b'-' | b'*' | b'+'))
    {
        return Some(1);
    }
    let digits = rest
        .iter()
        .take(10)
        .take_while(|b| b.is_ascii_digit())
        .count();
    ((1..=9).contains(&digits) && rest.get(digits).is_some_and(|b| matches!(b, b'.' | b')')))
        .then_some(digits + 1)
}

/// An opening or closing fence: indent, then three or more backticks or tildes.
/// A backtick fence's info string cannot hold a backtick.
fn fence(line: &[u8]) -> Option<(usize, u8, usize)> {
    let prefix = line.iter().take_while(|b| is_space(**b)).count();
    let marker = *line.get(prefix)?;
    if marker != b'`' && marker != b'~' {
        return None;
    }
    let length = line[prefix..].iter().take_while(|b| **b == marker).count();
    if length < 3 {
        return None;
    }
    if marker == b'`' {
        // The longest run that leaves no backtick behind it.
        let rest = &line[prefix + length..];
        let info = rest.iter().take_while(|b| !matches!(b, b'\r' | b'\n'));
        if info.copied().any(|b| b == b'`') {
            return None;
        }
    }
    Some((prefix, marker, length))
}

/// A fence opened after list markers, with the column its content starts at.
fn list_item_fence(line: &[u8]) -> Option<(u8, usize, usize)> {
    let (mut i, mut column) = skip_indent(line, 0, 0);
    let mut matched = false;
    while let Some(marker) = list_marker(line, i) {
        let after = column + marker;
        (i, column) = skip_indent(line, i + marker, after);
        if column == after || column - after > 4 {
            return None;
        }
        matched = true;
    }
    if !matched {
        return None;
    }
    let (_, marker, length) = fence(&line[i..])?;
    Some((marker, length, column))
}

fn list_item_start(line: &[u8]) -> bool {
    let start = line.iter().take_while(|b| is_space(**b)).count();
    list_marker(line, start)
        .is_some_and(|marker| line.get(start + marker).is_some_and(|b| is_space(*b)))
}

fn heading_at(line: &[u8]) -> bool {
    let hashes = line.iter().take_while(|b| **b == b'#').count();
    (1..=6).contains(&hashes) && line.get(hashes).is_none_or(|b| is_space(*b))
}

/// A heading or a bold line, which introduces what follows.
fn section_title(line: &[u8]) -> bool {
    let spaces = line.iter().take_while(|b| **b == b' ').count();
    if spaces > 3 {
        return false;
    }
    let rest = &line[spaces..];
    if heading_at(rest) {
        return true;
    }
    let body = rest.strip_suffix(b":").unwrap_or(rest);
    let Some(inner) = body
        .strip_prefix(b"**")
        .and_then(|body| body.strip_suffix(b"**"))
    else {
        return false;
    };
    // At least one character, and no `**` inside.
    !inner.is_empty() && !inner.windows(2).any(|pair| pair == b"**") && !inner.ends_with(b"*")
}

fn trim_line_end(line: &str) -> &str {
    line.trim_end_matches([' ', '\t', '\r'])
}

/// Scans the terminated lines of `text`, resuming after `previous` when `text`
/// extends it.
fn advance(previous: &Scan, text: &str) -> Scan {
    if text == previous.text {
        return previous.clone();
    }
    let resumed = text.starts_with(&previous.text);
    let mut scan = if resumed {
        previous.clone()
    } else {
        Scan::default()
    };
    let bytes = text.as_bytes();
    let mut search = if resumed { previous.text.len() } else { 0 };
    if resumed
        && search > 0
        && bytes.get(search - 1) == Some(&b'\r')
        && bytes.get(search) == Some(&b'\n')
    {
        if scan.boundary == Some(scan.line_start) {
            scan.boundary = scan.boundary.map(|boundary| boundary + 1);
        }
        search += 1;
        scan.line_start = search;
    }
    while let Some(found) = bytes
        .get(search..)
        .and_then(|rest| rest.iter().position(|b| matches!(b, b'\n' | b'\r')))
    {
        let mut newline = search + found;
        let line_start = scan.line_start;
        let line = trim_line_end(&text[line_start..newline]).as_bytes();
        if bytes[newline] == b'\r' && bytes.get(newline + 1) == Some(&b'\n') {
            newline += 1;
        }
        if scan.fence.as_ref().is_some_and(|open| {
            open.min_indent > 0 && !line.is_empty() && leading_indent(line) < open.min_indent
        }) {
            scan.fence = None;
        }
        if scan.fence.is_none()
            && line_start > 0
            && !scan.title_awaiting_content
            && list_item_start(line)
        {
            scan.boundary = Some(line_start);
        }
        let found_fence = fence(line);
        let found_list_fence = if scan.fence.is_none() && found_fence.is_none() {
            list_item_fence(line)
        } else {
            None
        };
        if let Some((prefix, marker, length)) = found_fence {
            let indent = leading_indent(&line[..prefix]);
            match &scan.fence {
                None => {
                    scan.fence = Some(Fence {
                        marker,
                        length,
                        indent,
                        min_indent: 0,
                    });
                    scan.title_awaiting_content = false;
                }
                // A closing fence carries no info string.
                Some(open)
                    if marker == open.marker
                        && length >= open.length
                        && indent <= open.indent + 3
                        && line.len() == prefix + length =>
                {
                    scan.fence = None;
                    scan.boundary = Some(newline + 1);
                }
                Some(_) => {}
            }
        } else if let Some((marker, length, indent)) = found_list_fence {
            scan.fence = Some(Fence {
                marker,
                length,
                indent,
                min_indent: indent,
            });
            scan.title_awaiting_content = false;
        } else if scan.fence.is_none() && line.iter().all(|b| is_space(*b)) && line_start > 0 {
            if !scan.title_awaiting_content {
                scan.boundary = Some(newline + 1);
            }
        } else if scan.fence.is_none() {
            if line_start > 0 && !scan.title_awaiting_content && heading_at(line) {
                scan.boundary = Some(line_start);
            }
            scan.title_awaiting_content = section_title(line);
        }
        scan.line_start = newline + 1;
        search = scan.line_start;
    }
    scan.text = text.to_string();
    scan
}

/// The end of what may be shown. The partial line may still change, so its list
/// item start is checked here rather than kept in the scan.
fn ready_boundary(scan: &Scan) -> Option<usize> {
    if scan.fence.is_none() && scan.line_start > 0 && !scan.title_awaiting_content {
        let line = scan
            .text
            .as_bytes()
            .get(scan.line_start..)
            .unwrap_or_default();
        let start = line.iter().take_while(|b| is_space(**b)).count();
        if let Some(marker) = list_marker(line, start) {
            let after = start + marker;
            let body = line.get(after + 1..).unwrap_or_default();
            if line.get(after).is_some_and(|b| is_space(*b))
                && body
                    .iter()
                    .find(|b| !matches!(b, b' ' | b'\t' | b'\r'))
                    .is_some()
            {
                return Some(scan.line_start);
            }
        }
    }
    scan.boundary
}

fn streamed_message(event: &Value) -> Option<&Value> {
    match text(event, "type") {
        "message.updated" if text(&event["message"], "role") == "assistant" => {
            Some(&event["message"])
        }
        "turn_item.updated"
            if matches!(
                text(&event["turnItem"], "type"),
                "assistant_message" | "reasoning"
            ) =>
        {
            Some(&event["turnItem"])
        }
        _ => None,
    }
}

/// The thread a streamed snapshot belongs to.
pub(crate) fn streamed_thread(event: &Value) -> Option<&str> {
    match text(event, "type") {
        "message.updated" => opt_text(&event["message"], "threadId"),
        "turn_item.updated" => opt_text(&event["turnItem"], "threadId"),
        _ => None,
    }
}

fn with_text(event: &Value, body: &str) -> Value {
    let mut event = event.clone();
    for key in ["message", "turnItem"] {
        if let Some(object) = event.get_mut(key).and_then(Value::as_object_mut) {
            object.insert("text".to_string(), json!(body));
        }
    }
    event
}

#[derive(Debug, Clone)]
struct Track {
    text: String,
    /// When text of this message was last delivered.
    at: Option<i64>,
    /// The latest snapshot whose text has not all been delivered.
    held: Option<Value>,
    due_at: i64,
    scan: Scan,
}

/// What the filter does with one event.
struct Planned {
    delivered: Option<Value>,
    /// The message, and its new track; `None` forgets it.
    track: Option<(String, Option<Track>)>,
}

impl Planned {
    fn pass(event: &Value) -> Self {
        Self {
            delivered: Some(event.clone()),
            track: None,
        }
    }

    fn drop() -> Self {
        Self {
            delivered: None,
            track: None,
        }
    }
}

/// Paragraph mode delivers streamed text at Markdown boundaries, at most every
/// 400ms. A held snapshot is delivered whole once its message has been idle.
#[derive(Debug, Clone)]
pub struct StreamingFilter {
    mode: String,
    /// In the order the messages were first held.
    tracks: Vec<(String, Track)>,
    next_due: Option<i64>,
}

impl StreamingFilter {
    /// `mode` is the `responseStreamingMode` setting.
    pub fn new(mode: &str) -> Self {
        Self {
            mode: mode.to_string(),
            tracks: Vec::new(),
            next_due: None,
        }
    }

    fn plan(&self, event: &Value, now: i64) -> Planned {
        if text(event, "type") == "node.updated"
            && text(&event["node"], "kind") == "assistant_message"
            && text(&event["node"], "status") == "running"
        {
            return Planned::drop();
        }
        let Some(message) = streamed_message(event) else {
            return Planned::pass(event);
        };
        let key = format!("{}:{}", text(event, "type"), text(message, "id"));
        if !flag(message, "streaming") {
            return Planned {
                delivered: Some(event.clone()),
                track: Some((key, None)),
            };
        }
        if self.mode == "turn" {
            return Planned::drop();
        }
        let previous = self
            .tracks
            .iter()
            .find(|(id, _)| *id == key)
            .map(|(_, track)| track);
        let delivered = previous.map_or("", |track| track.text.as_str());
        let body = text(message, "text");
        let reasoning = text(event, "type") == "turn_item.updated"
            && text(&event["turnItem"], "type") == "reasoning";
        let hold = |scan: Scan| Track {
            text: delivered.to_string(),
            at: previous.and_then(|track| track.at),
            held: (body != delivered).then(|| event.clone()),
            // Continuous reasoning may never pause, so it keeps its first
            // deadline while the snapshot it will deliver is replaced.
            due_at: match previous {
                Some(track) if reasoning && track.held.is_some() => track.due_at,
                _ => now + IDLE_FLUSH_MS,
            },
            scan,
        };
        let held = |scan: Scan| Planned {
            delivered: None,
            track: Some((key.clone(), Some(hold(scan)))),
        };
        if let Some(track) = previous
            && track.at.is_some_and(|at| now - at < PARAGRAPH_INTERVAL_MS)
        {
            return held(track.scan.clone());
        }
        let scan = advance(&previous.map(|t| t.scan.clone()).unwrap_or_default(), body);
        let ready = ready_boundary(&scan)
            .and_then(|boundary| body.get(..boundary))
            .unwrap_or("");
        // An idle delivery may already show more than the next boundary.
        if delivered.starts_with(ready) {
            return held(scan);
        }
        Planned {
            delivered: Some(with_text(event, ready)),
            track: Some((
                key,
                Some(Track {
                    text: ready.to_string(),
                    at: Some(now),
                    held: (ready != body).then(|| event.clone()),
                    due_at: now + IDLE_FLUSH_MS,
                    scan,
                }),
            )),
        }
    }

    /// The event to store now, if any.
    pub fn filter(&mut self, event: &Value, now: i64) -> Option<Value> {
        let planned = self.plan(event, now);
        match planned.track {
            Some((key, None)) => self.tracks.retain(|(id, _)| *id != key),
            Some((key, Some(track))) => {
                if track.held.is_some() && self.next_due.is_none_or(|due| track.due_at < due) {
                    self.next_due = Some(track.due_at);
                }
                match self.tracks.iter_mut().find(|(id, _)| *id == key) {
                    Some((_, current)) => *current = track,
                    None => self.tracks.push((key, track)),
                }
            }
            None => {}
        }
        planned.delivered
    }

    /// The earliest deadline of a held snapshot, or earlier.
    pub fn next_due(&self) -> Option<i64> {
        self.next_due
    }

    /// The held snapshots due by `now`, counted as delivered.
    pub fn take_due(&mut self, now: i64) -> Vec<Value> {
        let mut due = Vec::new();
        self.next_due = None;
        for (_, track) in &mut self.tracks {
            let Some(event) = &track.held else { continue };
            if track.due_at > now {
                if self.next_due.is_none_or(|next| track.due_at < next) {
                    self.next_due = Some(track.due_at);
                }
                continue;
            }
            let event = event.clone();
            if let Some(message) = streamed_message(&event) {
                track.text = text(message, "text").to_string();
            }
            track.at = Some(now);
            track.held = None;
            track.due_at = now;
            due.push(event);
        }
        due
    }
}

/// The running root turn's usage counters are stored at most every ten
/// seconds; its other changes at once.
#[derive(Debug, Clone, Default)]
pub struct UsageCheckpoints {
    previous: Option<Value>,
    pending: Option<Value>,
    deadline: i64,
}

impl UsageCheckpoints {
    pub fn due_at(&self) -> Option<i64> {
        self.pending.as_ref().map(|_| self.deadline)
    }

    pub fn take_due(&mut self, now: i64) -> Option<Value> {
        if self.pending.is_none() || now < self.deadline {
            return None;
        }
        self.deadline = now + USAGE_CHECKPOINT_MS;
        self.pending.take()
    }

    pub fn finish(&mut self) -> Option<Value> {
        self.previous = None;
        self.pending.take()
    }

    /// Takes a `provider_turn.updated`: the held one to store first, and
    /// whether this one is held.
    pub fn offer(&mut self, event: &Value, now: i64, immediate: bool) -> (Option<Value>, bool) {
        let turn = &event["providerTurn"];
        let usage = turn.get("tokenUsage").filter(|usage| !usage.is_null());
        let only_usage_changed = self.previous.as_ref().is_some_and(|previous| {
            previous.get("tokenUsage").is_some_and(|before| {
                let mut same = turn.clone();
                same["tokenUsage"] = before.clone();
                same == *previous
            })
        });
        if !immediate
            && text(turn, "status") == "running"
            && usage.is_some()
            && now < self.deadline
            && only_usage_changed
        {
            self.pending = Some(event.clone());
            return (None, true);
        }
        // A newer full snapshot supersedes the held counters; an ending turn
        // without counters inherits them from what is stored.
        let superseded = self
            .pending
            .take()
            .filter(|pending| turn["id"] != pending["providerTurn"]["id"] || usage.is_none());
        self.previous = Some(turn.clone());
        self.deadline = now + USAGE_CHECKPOINT_MS;
        (superseded, false)
    }
}
