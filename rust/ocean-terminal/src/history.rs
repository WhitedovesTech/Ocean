use std::collections::VecDeque;

use crate::protocol::{
    DEFAULT_HISTORY_BYTE_LIMIT, DEFAULT_HISTORY_LINE_LIMIT, DEFAULT_MAX_TERMINAL_BUFFER_BYTES,
    TERMINAL_SEQUENCE_GROUND, retain_terminal_snapshot_history, terminal_sequence_state_after,
};

const MAX_HISTORY_CHUNK_LENGTH: usize = 16 * 1024;
const MAX_OUTPUT_DELTA_ENTRIES: usize = 4_096;

#[derive(Debug, Clone)]
struct HistoryChunk {
    data: String,
    byte_length: usize,
    line_breaks: usize,
}

/// Bounded UTF-8 scrollback matching `BoundedTerminalHistory` in Node's `terminal/Manager.ts`.
/// Trims whole prefix chunks or line prefixes while keeping UTF-8 code point boundaries intact
/// and tracking the ANSI parser state at the first retained byte.
#[derive(Debug, Clone)]
pub struct BoundedTerminalHistory {
    max_lines: usize,
    max_bytes: usize,
    chunks: VecDeque<HistoryChunk>,
    byte_length: usize,
    line_breaks: usize,
    sequence_state: u32,
}

impl Default for BoundedTerminalHistory {
    fn default() -> Self {
        Self::new(DEFAULT_HISTORY_LINE_LIMIT, DEFAULT_HISTORY_BYTE_LIMIT)
    }
}

impl BoundedTerminalHistory {
    pub fn new(max_lines: usize, max_bytes: usize) -> Self {
        Self {
            max_lines,
            max_bytes,
            chunks: VecDeque::new(),
            byte_length: 0,
            line_breaks: 0,
            sequence_state: TERMINAL_SEQUENCE_GROUND,
        }
    }

    pub fn clear(&mut self) {
        self.chunks.clear();
        self.byte_length = 0;
        self.line_breaks = 0;
        self.sequence_state = TERMINAL_SEQUENCE_GROUND;
    }

    pub fn byte_length(&self) -> usize {
        self.byte_length
    }

    pub fn sequence_state(&self) -> u32 {
        self.sequence_state
    }

    pub fn append(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if self.max_bytes == 0 || self.max_lines == 0 {
            self.clear();
            if self.max_bytes > 0 && text.ends_with('\n') {
                self.push_chunk("\n");
            }
            return;
        }
        let mut offset = 0usize;
        while offset < text.len() {
            let mut end = (offset + MAX_HISTORY_CHUNK_LENGTH).min(text.len());
            while end > offset && !text.is_char_boundary(end) {
                end -= 1;
            }
            if end == offset {
                end = text[offset..]
                    .chars()
                    .next()
                    .map_or(text.len(), |c| offset + c.len_utf8());
            }
            self.push_chunk(&text[offset..end]);
            self.trim();
            offset = end;
        }
    }

    fn push_chunk(&mut self, data: &str) {
        let added_bytes = data.len();
        let added_lines = count_line_breaks(data);
        if let Some(prev) = self.chunks.back_mut()
            && prev.data.len() + added_bytes <= MAX_HISTORY_CHUNK_LENGTH
        {
            prev.data.push_str(data);
            prev.byte_length += added_bytes;
            prev.line_breaks += added_lines;
        } else {
            self.chunks.push_back(HistoryChunk {
                data: data.to_string(),
                byte_length: added_bytes,
                line_breaks: added_lines,
            });
        }
        self.byte_length += added_bytes;
        self.line_breaks += added_lines;
    }

    fn discard_front(&mut self) {
        if let Some(front) = self.chunks.pop_front() {
            self.sequence_state = terminal_sequence_state_after(self.sequence_state, &front.data);
            self.byte_length = self.byte_length.saturating_sub(front.byte_length);
            self.line_breaks = self.line_breaks.saturating_sub(front.line_breaks);
        }
    }

    fn trim_front(&mut self, cut_byte: usize) {
        let Some(front) = self.chunks.front_mut() else {
            return;
        };
        if cut_byte >= front.data.len() {
            self.discard_front();
            return;
        }
        let dropped = &front.data[..cut_byte];
        let dropped_lines = count_line_breaks(dropped);
        self.sequence_state = terminal_sequence_state_after(self.sequence_state, dropped);
        let remaining = front.data[cut_byte..].to_string();
        let remaining_bytes = remaining.len();
        front.data = remaining;
        front.byte_length = remaining_bytes;
        front.line_breaks = front.line_breaks.saturating_sub(dropped_lines);
        self.byte_length = self.byte_length.saturating_sub(cut_byte);
        self.line_breaks = self.line_breaks.saturating_sub(dropped_lines);
    }

    fn trim(&mut self) {
        while self.byte_length > self.max_bytes && !self.chunks.is_empty() {
            let excess = self.byte_length - self.max_bytes;
            let Some(front) = self.chunks.front() else {
                break;
            };
            if front.byte_length <= excess {
                self.discard_front();
                continue;
            }
            let mut cut = excess;
            while cut < front.data.len() && !front.data.is_char_boundary(cut) {
                cut += 1;
            }
            self.trim_front(cut);
        }
        while self.line_breaks > self.max_lines && !self.chunks.is_empty() {
            let Some(front) = self.chunks.front() else {
                break;
            };
            let excess_lines = self.line_breaks - self.max_lines;
            if front.line_breaks <= excess_lines {
                self.discard_front();
                continue;
            }
            let mut seen = 0usize;
            let mut cut = 0usize;
            for (idx, b) in front.data.bytes().enumerate() {
                if b == b'\n' {
                    seen += 1;
                    if seen >= excess_lines {
                        cut = idx + 1;
                        break;
                    }
                }
            }
            if cut == 0 {
                break;
            }
            self.trim_front(cut);
        }
    }

    pub fn text(&self) -> String {
        let mut out = String::with_capacity(self.byte_length);
        for chunk in &self.chunks {
            out.push_str(&chunk.data);
        }
        out
    }

    pub fn snapshot_history(
        &self,
        max_bytes: Option<usize>,
        supports_sequence_state: bool,
    ) -> (String, Option<u32>) {
        let full = self.text();
        let cap = max_bytes.unwrap_or(self.max_bytes).min(self.max_bytes);
        let retained = retain_terminal_snapshot_history(&full, cap);
        let state = if supports_sequence_state {
            retained.history_sequence_state.or_else(|| {
                if self.sequence_state != TERMINAL_SEQUENCE_GROUND
                    && !retained.history.contains('\x1b')
                {
                    Some(self.sequence_state)
                } else {
                    None
                }
            })
        } else {
            None
        };
        (retained.history, state)
    }
}

#[derive(Debug, Clone)]
pub struct OutputDeltaEntry {
    pub sequence: u64,
    pub data: String,
    pub byte_length: usize,
    pub pending_after: u32,
}

/// Bounded ring of recent output chunks for incremental reconnect replay via `afterSequence`.
#[derive(Debug, Clone)]
pub struct OutputDeltaBuffer {
    max_bytes: usize,
    entries: VecDeque<OutputDeltaEntry>,
    byte_length: usize,
    base_sequence: u64,
    evicted_through_sequence: u64,
    base_state: u32,
}

impl Default for OutputDeltaBuffer {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_TERMINAL_BUFFER_BYTES)
    }
}

impl OutputDeltaBuffer {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            entries: VecDeque::new(),
            byte_length: 0,
            base_sequence: 0,
            evicted_through_sequence: 0,
            base_state: TERMINAL_SEQUENCE_GROUND,
        }
    }

    pub fn reset(&mut self, current_sequence: u64) {
        self.entries.clear();
        self.byte_length = 0;
        self.base_sequence = current_sequence;
        self.evicted_through_sequence = current_sequence;
        self.base_state = TERMINAL_SEQUENCE_GROUND;
    }

    pub fn push(&mut self, sequence: u64, data: &str) {
        if data.is_empty() {
            return;
        }
        let prev_state = self
            .entries
            .back()
            .map_or(self.base_state, |e| e.pending_after);
        let pending_after = terminal_sequence_state_after(prev_state, data);
        let byte_length = data.len();
        self.entries.push_back(OutputDeltaEntry {
            sequence,
            data: data.to_string(),
            byte_length,
            pending_after,
        });
        self.byte_length += byte_length;
        while self.entries.len() > MAX_OUTPUT_DELTA_ENTRIES
            || (self.byte_length > self.max_bytes && !self.entries.is_empty())
        {
            if let Some(dropped) = self.entries.pop_front() {
                self.byte_length = self.byte_length.saturating_sub(dropped.byte_length);
                self.evicted_through_sequence = dropped.sequence;
                self.base_state = dropped.pending_after;
            }
        }
    }

    /// Returns `(delta_text, sequence_state_before)` if `after_sequence` can be replayed
    /// incrementally without gaps, or `None` if the caller needs a full snapshot.
    pub fn replay_after(
        &self,
        after_sequence: u64,
        current_sequence: u64,
    ) -> Option<(String, u32)> {
        if after_sequence > current_sequence {
            return None;
        }
        if after_sequence < self.base_sequence || after_sequence < self.evicted_through_sequence {
            return None;
        }
        let mut out = String::new();
        let mut start_state = self.base_state;
        let mut found_state =
            after_sequence == self.evicted_through_sequence || after_sequence == self.base_sequence;
        for entry in &self.entries {
            if entry.sequence <= after_sequence {
                start_state = entry.pending_after;
                found_state = true;
            } else {
                out.push_str(&entry.data);
            }
        }
        if !found_state && !out.is_empty() {
            return None;
        }
        Some((out, start_state))
    }
}

fn count_line_breaks(text: &str) -> usize {
    text.bytes().filter(|&b| b == b'\n').count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trims_by_bytes_and_lines_preserving_utf8_boundaries() {
        let mut h = BoundedTerminalHistory::new(3, 100);
        h.append("l1\nl2\nl3\nl4\n");
        assert_eq!(h.text(), "l2\nl3\nl4\n");

        let mut b = BoundedTerminalHistory::new(100, 10);
        b.append("ab🌍cd🎉");
        let text = b.text();
        assert!(text.len() <= 10);
        assert!(text.ends_with("🎉"));
    }

    #[test]
    fn delta_buffer_replays_after_sequence_and_signals_eviction() {
        let mut d = OutputDeltaBuffer::new(10);
        d.push(1, "hello");
        d.push(2, " world");
        assert_eq!(d.replay_after(0, 2), None);
        assert_eq!(
            d.replay_after(1, 2),
            Some((" world".into(), TERMINAL_SEQUENCE_GROUND))
        );
        assert_eq!(
            d.replay_after(2, 2),
            Some((String::new(), TERMINAL_SEQUENCE_GROUND))
        );

        let mut d2 = OutputDeltaBuffer::new(100);
        d2.push(1, "aaa");
        d2.push(2, "bbb");
        d2.push(3, "ccc");
        assert_eq!(
            d2.replay_after(1, 3),
            Some(("bbbccc".into(), TERMINAL_SEQUENCE_GROUND))
        );
        assert_eq!(d2.replay_after(9, 3), None);
    }
}
