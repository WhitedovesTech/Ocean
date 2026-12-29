use serde::{Deserialize, Serialize};

pub const DEFAULT_TERMINAL_ID: &str = "term-1";
pub const DEFAULT_MAX_TERMINAL_BUFFER_BYTES: usize = 512 * 1024;
pub const DEFAULT_HISTORY_LINE_LIMIT: usize = 5_000;
pub const DEFAULT_HISTORY_BYTE_LIMIT: usize = 8 * 1024 * 1024;
pub const DEFAULT_OPEN_COLS: u16 = 120;
pub const DEFAULT_OPEN_ROWS: u16 = 30;
pub const MAX_TERMINAL_LABEL_LENGTH: usize = 128;

pub const MAX_PENDING_CHUNKS: usize = 8;
pub const MAX_PENDING_BYTES: usize = 64 * 1024;
pub const MAX_WINDOW_CHUNKS: usize = 64;
pub const MAX_WINDOW_BYTES: usize = 1024 * 1024;
pub const MAX_LINK_QUEUE_MS: f64 = 60.0;
pub const EVENT_OVERHEAD: usize = 128;
pub const MAX_QUEUED_OUTPUT: usize = 8 * 1024 * 1024;
pub const OUTPUT_WINDOW_NANOS: u64 = 10_000_000;

pub const TERMINAL_SEQUENCE_GROUND: u32 = 0;
const SEQUENCE_ESCAPE: u32 = 1;
const SEQUENCE_ESCAPE_INTERMEDIATE: u32 = 2;
const SEQUENCE_CSI: u32 = 3;
const SEQUENCE_DCS: u32 = 4;
const SEQUENCE_SOS_PM_APC: u32 = 5;
const SEQUENCE_OSC: u32 = 6;

const MAX_PENDING_STARTUP_SEQUENCE: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TerminalSessionStatus {
    Starting,
    Running,
    Exited,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalSessionSnapshot {
    pub thread_id: String,
    pub terminal_id: String,
    pub cwd: String,
    pub worktree_path: Option<String>,
    pub status: TerminalSessionStatus,
    pub pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_conditional_writes: Option<bool>,
    pub history: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history_sequence_state: Option<u32>,
    pub exit_code: Option<i32>,
    pub exit_signal: Option<i32>,
    pub label: String,
    pub updated_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sequence: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_generation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub incremental: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cols: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rows: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalSummary {
    pub thread_id: String,
    pub terminal_id: String,
    pub cwd: String,
    pub worktree_path: Option<String>,
    pub status: TerminalSessionStatus,
    pub pid: Option<u32>,
    pub exit_code: Option<i32>,
    pub exit_signal: Option<i32>,
    pub has_running_subprocess: bool,
    pub label: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum TerminalAttachStreamEvent {
    Snapshot {
        snapshot: TerminalSessionSnapshot,
    },
    #[serde(rename_all = "camelCase")]
    Output {
        thread_id: String,
        terminal_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        sequence: Option<u64>,
        data: String,
    },
    #[serde(rename_all = "camelCase")]
    Exited {
        thread_id: String,
        terminal_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        sequence: Option<u64>,
        exit_code: Option<i32>,
        exit_signal: Option<i32>,
    },
    #[serde(rename_all = "camelCase")]
    Closed {
        thread_id: String,
        terminal_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        sequence: Option<u64>,
    },
    #[serde(rename_all = "camelCase")]
    Error {
        thread_id: String,
        terminal_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        sequence: Option<u64>,
        message: String,
    },
    #[serde(rename_all = "camelCase")]
    Cleared {
        thread_id: String,
        terminal_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        sequence: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pending_control_sequence: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    Restarted {
        thread_id: String,
        terminal_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        sequence: Option<u64>,
        snapshot: TerminalSessionSnapshot,
    },
    #[serde(rename_all = "camelCase")]
    Activity {
        thread_id: String,
        terminal_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        sequence: Option<u64>,
        has_running_subprocess: bool,
        label: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        cols: Option<u16>,
        #[serde(skip_serializing_if = "Option::is_none")]
        rows: Option<u16>,
    },
}

impl TerminalAttachStreamEvent {
    pub fn is_output(&self) -> bool {
        matches!(self, Self::Output { .. })
    }

    /// Charges every variable-size field matching `OutputProtocol.ts:queuedSize`.
    pub fn queued_size(&self) -> usize {
        let base = EVENT_OVERHEAD;
        match self {
            Self::Output {
                thread_id,
                terminal_id,
                data,
                ..
            } => base + thread_id.len() + terminal_id.len() + data.len(),
            Self::Error {
                thread_id,
                terminal_id,
                message,
                ..
            } => base + thread_id.len() + terminal_id.len() + message.len(),
            Self::Activity {
                thread_id,
                terminal_id,
                label,
                ..
            } => base + thread_id.len() + terminal_id.len() + label.len(),
            Self::Cleared {
                thread_id,
                terminal_id,
                pending_control_sequence,
                ..
            } => {
                base + thread_id.len()
                    + terminal_id.len()
                    + pending_control_sequence.as_deref().map_or(0, str::len)
            }
            Self::Snapshot { snapshot } => base + snapshot_size(snapshot),
            Self::Restarted {
                thread_id,
                terminal_id,
                snapshot,
                ..
            } => base + thread_id.len() + terminal_id.len() + snapshot_size(snapshot),
            Self::Exited {
                thread_id,
                terminal_id,
                ..
            }
            | Self::Closed {
                thread_id,
                terminal_id,
                ..
            } => base + thread_id.len() + terminal_id.len(),
        }
    }
}

fn snapshot_size(s: &TerminalSessionSnapshot) -> usize {
    s.thread_id.len()
        + s.terminal_id.len()
        + s.history.len()
        + s.cwd.len()
        + s.worktree_path.as_deref().map_or(0, str::len)
        + s.label.len()
        + s.session_generation.as_deref().map_or(0, str::len)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum TerminalMetadataStreamEvent {
    #[serde(rename_all = "camelCase")]
    Snapshot {
        terminals: Vec<TerminalSummary>,
        #[serde(skip_serializing_if = "Option::is_none")]
        manager_id: Option<String>,
    },
    Upsert {
        terminal: TerminalSummary,
    },
    #[serde(rename_all = "camelCase")]
    Remove {
        thread_id: String,
        terminal_id: String,
    },
}

/// Coalesces adjacent `Output` events for the same `(thread_id, terminal_id)`,
/// matching `OutputProtocol.ts:coalesceBatch`.
pub fn coalesce_batch(batch: Vec<TerminalAttachStreamEvent>) -> Vec<TerminalAttachStreamEvent> {
    if batch.len() <= 1 {
        return batch;
    }
    let mut out = Vec::with_capacity(batch.len());
    for event in batch {
        match (out.last_mut(), event) {
            (
                Some(TerminalAttachStreamEvent::Output {
                    thread_id: prev_th,
                    terminal_id: prev_id,
                    sequence: prev_seq,
                    data: prev_data,
                }),
                TerminalAttachStreamEvent::Output {
                    thread_id,
                    terminal_id,
                    sequence,
                    data,
                },
            ) if *prev_th == thread_id && *prev_id == terminal_id => {
                prev_data.push_str(&data);
                if sequence.is_some() {
                    *prev_seq = sequence;
                }
            }
            (_, next) => out.push(next),
        }
    }
    out
}

#[derive(Debug, Clone)]
struct SentChunk {
    size: usize,
    at_ms: f64,
    in_flight: usize,
}

#[derive(Debug, Clone)]
pub struct OutputWindow {
    bytes: bool,
    sent: Vec<SentChunk>,
    in_flight: usize,
    limit: usize,
    round_trip_ms: f64,
    acked_at_ms: f64,
}

impl OutputWindow {
    pub fn new(bytes: bool) -> Self {
        Self {
            bytes,
            sent: Vec::new(),
            in_flight: 0,
            limit: MAX_PENDING_BYTES,
            round_trip_ms: f64::INFINITY,
            acked_at_ms: 0.0,
        }
    }

    pub fn is_full(&self) -> bool {
        if self.bytes {
            self.sent.len() >= MAX_WINDOW_CHUNKS || self.in_flight >= self.limit
        } else {
            self.sent.len() >= MAX_PENDING_CHUNKS
        }
    }

    pub fn limit(&self) -> usize {
        self.limit
    }

    pub fn in_flight(&self) -> usize {
        self.in_flight
    }

    pub fn record_send(&mut self, size: usize, now_ms: f64) {
        if self.sent.is_empty() && now_ms - self.acked_at_ms > MAX_LINK_QUEUE_MS {
            self.limit = MAX_PENDING_BYTES;
            self.round_trip_ms = f64::INFINITY;
        }
        self.in_flight = self.in_flight.saturating_add(size);
        self.sent.push(SentChunk {
            size,
            at_ms: now_ms,
            in_flight: self.in_flight,
        });
    }

    pub fn record_ack(&mut self, now_ms: f64, count_ack_window: usize) {
        if self.bytes {
            if self.sent.is_empty() {
                return;
            }
            let chunk = self.sent.remove(0);
            self.in_flight = self.in_flight.saturating_sub(chunk.size);
            self.acked_at_ms = now_ms;
            let elapsed = (now_ms - chunk.at_ms).max(f64::EPSILON);
            self.round_trip_ms = self.round_trip_ms.min(elapsed);
            let queue = self.round_trip_ms.min(MAX_LINK_QUEUE_MS);
            let carried = (chunk.in_flight as f64 / elapsed) * (self.round_trip_ms + queue);
            let next_limit = if carried > chunk.in_flight as f64 {
                (self.limit as f64).max(carried)
            } else {
                (self.limit as f64).min(carried)
            };
            self.limit =
                next_limit.clamp(MAX_PENDING_BYTES as f64, MAX_WINDOW_BYTES as f64) as usize;
        } else {
            let drain = count_ack_window.min(self.sent.len());
            self.sent.drain(0..drain);
        }
    }
}

fn next_terminal_sequence_state(
    state: u32,
    unit: u16,
    mut on_c1_return_to_ground: Option<&mut dyn FnMut(u8, usize)>,
) -> u32 {
    if unit == 0x1b {
        return SEQUENCE_ESCAPE;
    }
    if state == TERMINAL_SEQUENCE_GROUND || unit == 0x18 || unit == 0x1a {
        return TERMINAL_SEQUENCE_GROUND;
    }
    let mut mode = state & 7;
    if unit < 0x80 {
        return match mode {
            SEQUENCE_ESCAPE => {
                if unit < 0x20 || unit == 0x7f {
                    mode
                } else if unit < 0x30 {
                    SEQUENCE_ESCAPE_INTERMEDIATE
                } else if unit == 0x5b {
                    SEQUENCE_CSI
                } else if unit == 0x5d {
                    SEQUENCE_OSC
                } else if unit == 0x50 {
                    SEQUENCE_DCS
                } else if unit == 0x58 || unit == 0x5e || unit == 0x5f {
                    SEQUENCE_SOS_PM_APC
                } else {
                    TERMINAL_SEQUENCE_GROUND
                }
            }
            SEQUENCE_ESCAPE_INTERMEDIATE => {
                if unit >= 0x30 && unit != 0x7f {
                    TERMINAL_SEQUENCE_GROUND
                } else {
                    mode
                }
            }
            SEQUENCE_CSI => {
                if unit >= 0x40 && unit != 0x7f {
                    TERMINAL_SEQUENCE_GROUND
                } else {
                    mode
                }
            }
            SEQUENCE_OSC => {
                if unit == 0x07 {
                    TERMINAL_SEQUENCE_GROUND
                } else {
                    mode
                }
            }
            _ => mode,
        };
    }
    if mode == SEQUENCE_OSC {
        return mode;
    }
    if (0xd800..=0xdbff).contains(&unit) {
        return mode | (u32::from(unit) << 3);
    }
    let code_point = if (0xdc00..=0xdfff).contains(&unit) {
        if state < 8 {
            return mode;
        }
        0x10000 + (((state >> 3) - 0xd800) << 10) + (u32::from(unit) - 0xdc00)
    } else {
        u32::from(unit)
    };
    let mut shift: i32 = if code_point > 0xffff {
        12
    } else if code_point > 0x7ff {
        6
    } else {
        0
    };
    while shift >= 0 {
        let byte = 0x80u8 | ((code_point >> shift) as u8 & 0x3f);
        if byte >= 0xa0 {
            shift -= 6;
            continue;
        }
        if byte == 0x9d {
            return SEQUENCE_OSC;
        }
        if byte == 0x90 {
            mode = SEQUENCE_DCS;
        } else if byte == 0x9b {
            mode = SEQUENCE_CSI;
        } else if byte == 0x98 || byte >= 0x9e {
            mode = SEQUENCE_SOS_PM_APC;
        } else {
            if let Some(cb) = on_c1_return_to_ground.as_mut() {
                cb(byte, (shift / 6) as usize);
            }
            return TERMINAL_SEQUENCE_GROUND;
        }
        shift -= 6;
    }
    mode
}

pub fn terminal_sequence_state_after(mut state: u32, text: &str) -> u32 {
    if text.is_empty() {
        return state;
    }
    let slice = if let Some(idx) = text.rfind('\x1b') {
        state = SEQUENCE_ESCAPE;
        &text[idx + 1..]
    } else {
        text
    };
    for unit in slice.encode_utf16() {
        if state == TERMINAL_SEQUENCE_GROUND {
            break;
        }
        state = next_terminal_sequence_state(state, unit, None);
    }
    state
}

pub fn terminal_sequence_end(mut state: u32, text: &str) -> usize {
    let units: Vec<u16> = text.encode_utf16().collect();
    let mut idx = 0;
    while state != TERMINAL_SEQUENCE_GROUND && idx < units.len() {
        state = next_terminal_sequence_state(state, units[idx], None);
        idx += 1;
    }
    idx
}

struct ContinuationScan {
    state: u32,
    end_byte: usize,
    control: String,
    replacement_count: usize,
}

fn scan_snapshot_continuation(mut state: u32, data: &str, limit_bytes: usize) -> ContinuationScan {
    let mut control = String::new();
    let mut replacement_count = 0usize;
    let mut executed = String::new();
    let mut end_byte = 0usize;
    for ch in data[..limit_bytes].chars() {
        if state == TERMINAL_SEQUENCE_GROUND {
            break;
        }
        let mut buf = [0u16; 2];
        let units = ch.encode_utf16(&mut buf);
        for &unit in units.iter() {
            if (state & 7) == SEQUENCE_CSI
                && unit < 0x10
                && let Some(c) = char::from_u32(u32::from(unit))
            {
                executed.push(c);
            }
            let mut replay = |byte: u8, remaining: usize| {
                if matches!(byte, 0x84 | 0x85 | 0x88 | 0x8d) {
                    control.clear();
                    control.push('\x1b');
                    control.push((byte - 0x40) as char);
                }
                replacement_count = remaining;
            };
            state = next_terminal_sequence_state(state, unit, Some(&mut replay));
        }
        end_byte += ch.len_utf8();
    }
    executed.push_str(&control);
    ContinuationScan {
        state,
        end_byte,
        control: executed,
        replacement_count,
    }
}

pub fn skip_terminal_snapshot_continuation(state: u32, data: &str) -> (u32, String) {
    if data.is_empty() {
        return (state, String::new());
    }
    if state == SEQUENCE_ESCAPE {
        if let Some(rest) = data.strip_prefix('\\') {
            return (TERMINAL_SEQUENCE_GROUND, rest.to_string());
        }
        return (TERMINAL_SEQUENCE_GROUND, format!("\x1b{data}"));
    }
    let esc_pos = data.find('\x1b');
    let limit = esc_pos.unwrap_or(data.len());
    let scan = scan_snapshot_continuation(state, data, limit);
    if scan.state == TERMINAL_SEQUENCE_GROUND || scan.end_byte == data.len() {
        let mut out = scan.control;
        for _ in 0..scan.replacement_count {
            out.push('\u{fffd}');
        }
        out.push_str(&data[scan.end_byte..]);
        return (scan.state, out);
    }
    if scan.end_byte + 1 == data.len() {
        return (SEQUENCE_ESCAPE, scan.control);
    }
    let skip_to = if data.as_bytes().get(scan.end_byte + 1) == Some(&b'\\') {
        scan.end_byte + 2
    } else {
        scan.end_byte
    };
    let mut out = scan.control;
    out.push_str(&data[skip_to..]);
    (TERMINAL_SEQUENCE_GROUND, out)
}

pub fn retained_terminal_history(history: &str, max_bytes: usize) -> String {
    if max_bytes == 0 || history.is_empty() {
        return String::new();
    }
    if history.len() <= max_bytes {
        return history.to_string();
    }
    let bytes = history.as_bytes();
    let mut start = bytes.len() - max_bytes;
    while start < bytes.len() && (bytes[start] & 0b1100_0000) == 0b1000_0000 {
        start += 1;
    }
    let retained = &history[start..];
    let state = terminal_sequence_state_after(TERMINAL_SEQUENCE_GROUND, &history[..start]);
    if state == TERMINAL_SEQUENCE_GROUND {
        return retained.to_string();
    }
    let limit = retained.find('\x1b').unwrap_or(retained.len());
    let scan = scan_snapshot_continuation(state, retained, limit);
    let tail_start = if scan.state != TERMINAL_SEQUENCE_GROUND
        && retained.as_bytes().get(scan.end_byte + 1) == Some(&b'\\')
    {
        scan.end_byte + 2
    } else {
        scan.end_byte
    };
    let tail = &retained[tail_start..];
    if scan.replacement_count == 0 {
        let mut out = scan.control;
        out.push_str(tail);
        return out;
    }
    let available = max_bytes
        .saturating_sub(tail.len())
        .saturating_sub(scan.control.len());
    let repls = scan.replacement_count.min(available / 3);
    let mut out = scan.control;
    for _ in 0..repls {
        out.push('\u{fffd}');
    }
    out.push_str(tail);
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetainedSnapshotHistory {
    pub history: String,
    pub history_sequence_state: Option<u32>,
}

pub fn retain_terminal_snapshot_history(
    history: &str,
    max_bytes: usize,
) -> RetainedSnapshotHistory {
    let retained = retained_terminal_history(history, max_bytes);
    let Some(start) = history.rfind('\x1b') else {
        return RetainedSnapshotHistory {
            history: retained,
            history_sequence_state: None,
        };
    };
    if retained.contains('\x1b') {
        return RetainedSnapshotHistory {
            history: retained,
            history_sequence_state: None,
        };
    }
    let state = terminal_sequence_state_after(TERMINAL_SEQUENCE_GROUND, &history[start..]);
    if state == TERMINAL_SEQUENCE_GROUND {
        return RetainedSnapshotHistory {
            history: retained,
            history_sequence_state: None,
        };
    }
    RetainedSnapshotHistory {
        history: retained,
        history_sequence_state: Some(state),
    }
}

/// Rewrites ConPTY's initial `CSI 2 J` viewport erase to `CSI 22 J` so
/// restored scrollback is preserved, matching `NodePtyAdapter.ts`.
pub struct WindowsInitialClearRewriter {
    done: bool,
    pending: String,
}

impl Default for WindowsInitialClearRewriter {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowsInitialClearRewriter {
    pub fn new() -> Self {
        Self {
            done: false,
            pending: String::new(),
        }
    }

    pub fn push(&mut self, chunk: &str) -> String {
        if self.done {
            return chunk.to_string();
        }
        let input = if self.pending.is_empty() {
            chunk.to_string()
        } else {
            let mut combined = std::mem::take(&mut self.pending);
            combined.push_str(chunk);
            combined
        };
        let bytes = input.as_bytes();
        let mut index = 0usize;
        while index < bytes.len() {
            let rest = &bytes[index..];
            if let Some(len) = leading_startup_sequence_len(rest) {
                let seq = &input[index..index + len];
                if seq == "\x1b[2J" {
                    self.done = true;
                    return format!("{}\x1b[22J{}", &input[..index], &input[index + len..]);
                }
                if is_alternate_screen_enter(seq) {
                    self.done = true;
                    return input;
                }
                index += len;
                continue;
            }
            if rest.len() <= MAX_PENDING_STARTUP_SEQUENCE && is_incomplete_startup_sequence(rest) {
                self.pending = input[index..].to_string();
                return input[..index].to_string();
            }
            self.done = true;
            return input;
        }
        input
    }

    pub fn flush(&mut self) -> String {
        self.done = true;
        std::mem::take(&mut self.pending)
    }
}

fn leading_startup_sequence_len(bytes: &[u8]) -> Option<usize> {
    if bytes.len() < 2 || bytes[0] != 0x1b {
        return None;
    }
    match bytes[1] {
        b'[' => {
            let mut i = 2;
            while i < bytes.len() && (0x20..=0x3f).contains(&bytes[i]) {
                i += 1;
            }
            if i < bytes.len() && (0x40..=0x7e).contains(&bytes[i]) {
                Some(i + 1)
            } else {
                None
            }
        }
        b']' => {
            let mut i = 2;
            while i < bytes.len() {
                if bytes[i] == 0x07 {
                    return Some(i + 1);
                }
                if bytes[i] == 0x1b {
                    return if bytes.get(i + 1) == Some(&b'\\') {
                        Some(i + 2)
                    } else {
                        None
                    };
                }
                i += 1;
            }
            None
        }
        _ => None,
    }
}

fn is_incomplete_startup_sequence(bytes: &[u8]) -> bool {
    if bytes.is_empty() || bytes[0] != 0x1b {
        return false;
    }
    if bytes.len() == 1 {
        return true;
    }
    match bytes[1] {
        b'[' => bytes[2..].iter().all(|&b| (0x20..=0x3f).contains(&b)),
        b']' => {
            let mut i = 2;
            while i < bytes.len() {
                if bytes[i] == 0x07 {
                    return false;
                }
                if bytes[i] == 0x1b {
                    return i + 1 == bytes.len();
                }
                i += 1;
            }
            true
        }
        _ => false,
    }
}

fn is_alternate_screen_enter(seq: &str) -> bool {
    let Some(rest) = seq.strip_prefix("\x1b[?") else {
        return false;
    };
    let Some(params) = rest.strip_suffix('h') else {
        return false;
    };
    params
        .split(';')
        .any(|p| matches!(p.parse::<u32>().ok(), Some(47 | 1047 | 1049)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_initial_conpty_clear_and_preserves_alt_screen() {
        let mut r = WindowsInitialClearRewriter::new();
        assert_eq!(r.push("\x1b[?25l\x1b["), "\x1b[?25l");
        assert_eq!(r.push("2Jhello"), "\x1b[22Jhello");
        assert_eq!(r.push("\x1b[2J"), "\x1b[2J");

        let mut alt = WindowsInitialClearRewriter::new();
        assert_eq!(alt.push("\x1b[?1049h\x1b[2J"), "\x1b[?1049h\x1b[2J");
    }

    #[test]
    fn retains_utf8_history_outside_partial_ansi_sequence() {
        let text = "abc\x1b[31mhello🌍\x1b[0m";
        let kept = retained_terminal_history(text, 13);
        assert_eq!(kept, "hello🌍\x1b[0m");

        let cut = "abc\x1b]0;very-long-title";
        let snap = retain_terminal_snapshot_history(cut, 5);
        assert_eq!(snap.history, "");
        assert_eq!(snap.history_sequence_state, Some(SEQUENCE_OSC));
    }

    #[test]
    fn coalesces_adjacent_output_for_same_terminal() {
        let out = coalesce_batch(vec![
            TerminalAttachStreamEvent::Output {
                thread_id: "t1".into(),
                terminal_id: "term-1".into(),
                sequence: Some(1),
                data: "he".into(),
            },
            TerminalAttachStreamEvent::Output {
                thread_id: "t1".into(),
                terminal_id: "term-1".into(),
                sequence: Some(2),
                data: "llo".into(),
            },
            TerminalAttachStreamEvent::Exited {
                thread_id: "t1".into(),
                terminal_id: "term-1".into(),
                sequence: Some(3),
                exit_code: Some(0),
                exit_signal: None,
            },
        ]);
        assert_eq!(out.len(), 2);
        assert_eq!(
            out[0],
            TerminalAttachStreamEvent::Output {
                thread_id: "t1".into(),
                terminal_id: "term-1".into(),
                sequence: Some(2),
                data: "hello".into(),
            }
        );
    }

    #[test]
    fn output_window_grows_and_resets_after_idle() {
        let mut w = OutputWindow::new(true);
        assert!(!w.is_full());
        w.record_send(MAX_PENDING_BYTES, 100.0);
        assert!(w.is_full());
        w.record_ack(105.0, 1);
        assert!(w.limit() > MAX_PENDING_BYTES);
        w.record_send(128, 500.0);
        assert_eq!(w.limit(), MAX_PENDING_BYTES);
    }
}
