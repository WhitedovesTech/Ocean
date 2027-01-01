//! Live command output buffering and terminal-escape folding
//! (`CommandOutputHub.ts` + `terminalOutput.ts` + `commandOutput.ts`).
//!
//! Streaming output bypasses persisted orchestration events: expanded rows
//! receive bounded `replace` / `append` frames folded identically to the web
//! client's `@ocean/shared/terminalOutput`, ending with the settled row.

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use jiff::Timestamp;
use serde_json::{Value, json};
use tokio::sync::Notify;

pub const TERMINAL_OUTPUT_TAIL_CHARS: usize = 64 * 1024;
pub const COMMAND_OUTPUT_FRAME_INTERVAL: Duration = Duration::from_millis(100);
pub const COMMAND_OUTPUT_REPLACE_INTERVAL: Duration = Duration::from_millis(500);
pub const COMMAND_OUTPUT_MAX_APPEND_CHARS: usize = 16 * 1024;

const LIVE_LINES: usize = 64;
const MAX_PENDING_ESCAPE: usize = 64;
const MAX_COLUMN: usize = 2 * TERMINAL_OUTPUT_TAIL_CHARS;
const MAX_LINE_RUNS: usize = 2_048;
const TAB_WIDTH: usize = 8;
const MAX_LIVE_COMMANDS: usize = 64;
const MAX_FINISHED_COMMANDS: usize = 16;
const MAX_FINAL_SOURCE_CHARS: usize = TERMINAL_OUTPUT_TAIL_CHARS * 4;
const ESC: char = '\u{001b}';
const CLAUDE_RAW_BASH_RESULT_CUTOFF: &str = "2026-10-08T00:00:00Z";

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// Byte offset inside `text` at which at most `tail_units` UTF-16 code units
/// remain at the end.
fn byte_offset_for_tail_utf16(text: &str, tail_units: usize) -> usize {
    let mut units = 0usize;
    for (idx, ch) in text.char_indices().rev() {
        let next = units + ch.len_utf16();
        if next > tail_units {
            return idx + ch.len_utf8();
        }
        units = next;
    }
    0
}

fn sgr(pen: &str) -> String {
    if pen.is_empty() {
        format!("{ESC}[0m")
    } else {
        format!("{ESC}[0;{pen}m")
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Attributes {
    bold: bool,
    dim: bool,
    italic: bool,
    underline: bool,
    strike: bool,
    inverse: bool,
    fg: String,
    bg: String,
}

impl Attributes {
    fn parse(pen: &str) -> Self {
        let mut attrs = Self::default();
        if !pen.is_empty() {
            let params: Vec<i64> = pen
                .split(';')
                .map(|part| part.parse::<i64>().unwrap_or(0))
                .collect();
            attrs.apply(&params);
        }
        attrs
    }

    fn apply(&mut self, params: &[i64]) {
        let fallback = [0i64];
        let params = if params.is_empty() {
            &fallback[..]
        } else {
            params
        };
        let mut i = 0;
        while i < params.len() {
            let code = params[i];
            match code {
                0 => *self = Self::default(),
                1 => self.bold = true,
                2 => self.dim = true,
                3 => self.italic = true,
                4 => self.underline = true,
                7 => self.inverse = true,
                9 => self.strike = true,
                22 => {
                    self.bold = false;
                    self.dim = false;
                }
                23 => self.italic = false,
                24 => self.underline = false,
                27 => self.inverse = false,
                29 => self.strike = false,
                30..=37 | 90..=97 => self.fg = code.to_string(),
                40..=47 | 100..=107 => self.bg = code.to_string(),
                39 => self.fg.clear(),
                49 => self.bg.clear(),
                38 | 48 | 58 => {
                    let mode = params.get(i + 1).copied();
                    let (color, next) = match mode {
                        Some(5) => {
                            let val = params.get(i + 2).copied();
                            let c = val
                                .filter(|v| (0..=255).contains(v))
                                .map(|v| format!("{code};5;{v}"));
                            (c, i + 3)
                        }
                        Some(2) => {
                            let r = params.get(i + 2).copied();
                            let g = params.get(i + 3).copied();
                            let b = params.get(i + 4).copied();
                            let c = match (r, g, b) {
                                (Some(r), Some(g), Some(b)) => {
                                    Some(format!("{code};2;{};{};{}", r & 255, g & 255, b & 255))
                                }
                                _ => None,
                            };
                            (c, i + 5)
                        }
                        _ => (None, i + 2),
                    };
                    if let Some(color) = color {
                        if code == 38 {
                            self.fg = color;
                        } else if code == 48 {
                            self.bg = color;
                        }
                    }
                    i = next;
                    continue;
                }
                _ => {}
            }
            i += 1;
        }
    }

    fn format(&self) -> String {
        let mut parts: Vec<&str> = Vec::new();
        if self.bold {
            parts.push("1");
        }
        if self.dim {
            parts.push("2");
        }
        if self.italic {
            parts.push("3");
        }
        if self.underline {
            parts.push("4");
        }
        if self.inverse {
            parts.push("7");
        }
        if self.strike {
            parts.push("9");
        }
        if !self.fg.is_empty() {
            parts.push(&self.fg);
        }
        if !self.bg.is_empty() {
            parts.push(&self.bg);
        }
        parts.join(";")
    }
}

fn csi_params(params: &str) -> Vec<i64> {
    enum Pending {
        Code,
        Mode,
        Values(usize),
    }
    let mut numbers = Vec::new();
    let mut pending = Pending::Code;
    for part in params.split(';') {
        let mut sub: Vec<i64> = part
            .split(':')
            .map(|s| {
                if s.is_empty() {
                    0
                } else {
                    s.parse::<i64>().unwrap_or(0)
                }
            })
            .collect();
        let head = sub.first().copied().unwrap_or(0);
        match pending {
            Pending::Values(left) => {
                numbers.push(head);
                pending = if left > 1 {
                    Pending::Values(left - 1)
                } else {
                    Pending::Code
                };
            }
            Pending::Mode => {
                pending = Pending::Code;
                if sub.len() == 1 {
                    numbers.push(head);
                    if head == 5 || head == 2 {
                        pending = Pending::Values(if head == 5 { 1 } else { 3 });
                    }
                } else {
                    if head == 2 && sub.len() >= 5 {
                        sub.remove(1);
                    }
                    let take = if head == 5 {
                        2
                    } else if head == 2 {
                        4
                    } else {
                        1
                    };
                    numbers.extend(sub.into_iter().take(take));
                }
            }
            Pending::Code => {
                if sub.len() == 1 {
                    numbers.push(head);
                    if matches!(head, 38 | 48 | 58) {
                        pending = Pending::Mode;
                    }
                } else if !matches!(head, 38 | 48 | 58) {
                    let second = sub.get(1).copied().unwrap_or(-1);
                    numbers.push(if head == 4 && second == 0 { 24 } else { head });
                } else {
                    let mode = sub.get(1).copied().unwrap_or(-1);
                    if mode == 2 && sub.len() >= 6 {
                        sub.remove(2);
                    }
                    let take = if mode == 5 {
                        3
                    } else if mode == 2 {
                        5
                    } else {
                        2
                    };
                    numbers.extend(sub.into_iter().take(take));
                }
            }
        }
    }
    numbers
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Run {
    pen: String,
    text: String,
}

type Line = Vec<Run>;

fn line_utf16_len(line: &[Run]) -> usize {
    line.iter().map(|r| utf16_len(&r.text)).sum()
}

fn line_col_len(line: &[Run]) -> usize {
    line.iter().map(|r| r.text.chars().count()).sum()
}

fn push_run(line: &mut Line, pen: &str, text: &str) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = line.last_mut()
        && last.pen == pen
    {
        last.text.push_str(text);
    } else {
        line.push(Run {
            pen: pen.to_string(),
            text: text.to_string(),
        });
    }
}

fn slice_line(line: &[Run], start: usize, end: usize) -> Line {
    if start >= end {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut col = 0usize;
    for run in line {
        if col >= end {
            break;
        }
        let mut buf = String::new();
        for ch in run.text.chars() {
            if col >= end {
                break;
            }
            if col >= start {
                buf.push(ch);
            }
            col += 1;
        }
        push_run(&mut out, &run.pen, &buf);
    }
    out
}

fn trim_line_start(line: &mut Line, remove_utf16: usize) -> usize {
    let mut remaining = remove_utf16;
    let mut removed_cols = 0usize;
    let mut dropped = 0usize;
    while dropped < line.len() && remaining > 0 {
        let run = &mut line[dropped];
        let mut cut_bytes = 0usize;
        let mut cut_utf16 = 0usize;
        let mut cut_cols = 0usize;
        for (idx, ch) in run.text.char_indices() {
            if cut_utf16 >= remaining {
                break;
            }
            cut_bytes = idx + ch.len_utf8();
            cut_utf16 += ch.len_utf16();
            cut_cols += 1;
        }
        removed_cols += cut_cols;
        remaining = remaining.saturating_sub(cut_utf16);
        if cut_bytes < run.text.len() {
            run.text.drain(..cut_bytes);
            break;
        }
        dropped += 1;
    }
    if dropped > 0 {
        line.drain(..dropped);
    }
    removed_cols
}

fn write_line(line: &[Run], col: usize, text: &str, pen: &str, insert: bool) -> Line {
    let width = line_col_len(line);
    let write_width = text.chars().count();
    if col >= width {
        let mut out = line.to_vec();
        if col > width {
            push_run(&mut out, "", &" ".repeat(col - width));
        }
        push_run(&mut out, pen, text);
        return out;
    }
    let mut out = slice_line(line, 0, col);
    push_run(&mut out, pen, text);
    let rest_start = if insert { col } else { col + write_width };
    for run in slice_line(line, rest_start, width) {
        push_run(&mut out, &run.pen, &run.text);
    }
    out
}

fn erase_line(line: &[Run], col: usize, mode: i64) -> Line {
    let width = line_col_len(line);
    match mode {
        0 => slice_line(line, 0, col),
        1 => {
            let mut out = Vec::new();
            push_run(&mut out, "", &" ".repeat((col + 1).min(width)));
            for run in slice_line(line, col + 1, width) {
                push_run(&mut out, &run.pen, &run.text);
            }
            out
        }
        2 => Vec::new(),
        _ => line.to_vec(),
    }
}

fn serialize_line(line: &[Run]) -> String {
    let mut out = String::new();
    let mut current = "";
    for run in line {
        if run.pen != current {
            out.push_str(&sgr(&run.pen));
            current = &run.pen;
        }
        out.push_str(&run.text);
    }
    if !current.is_empty() {
        out.push_str(&sgr(""));
    }
    out
}

fn is_string_introducer(ch: char) -> bool {
    matches!(ch, ']' | 'P' | 'X' | '_' | '^')
}

fn is_c1_introducer(ch: char) -> Option<char> {
    match ch as u32 {
        0x90 => Some('P'),
        0x98 => Some('X'),
        0x9b => Some('['),
        0x9d => Some(']'),
        0x9e => Some('^'),
        0x9f => Some('_'),
        _ => None,
    }
}

/// Byte length of the escape sequence starting at byte offset `index` (where
/// `input[index..]` begins with ESC), or `None` if unfinished.
fn escape_byte_len(input: &str, index: usize, c1_next: Option<char>) -> Option<usize> {
    let bytes = input.as_bytes();
    let next = match c1_next {
        Some(ch) => ch,
        None => input[index + 1..].chars().next()?,
    };
    if next == ESC && c1_next.is_none() {
        return Some(1);
    }
    let body_start = if c1_next.is_some() {
        index + input[index..].chars().next().map_or(1, char::len_utf8)
    } else {
        index + 1 + next.len_utf8()
    };
    if next == '[' {
        let mut cursor = body_start;
        while cursor < bytes.len() {
            let b = bytes[cursor];
            if b == 0x1b {
                return Some(cursor - index);
            }
            if b == 0x18 || b == 0x1a || (0x40..=0x7e).contains(&b) {
                return Some(cursor - index + 1);
            }
            if b >= 0x80 {
                let ch_len = input[cursor..].chars().next().map_or(1, char::len_utf8);
                return Some(cursor - index + ch_len);
            }
            cursor += 1;
        }
        return None;
    }
    if is_string_introducer(next) {
        let mut cursor = body_start;
        while cursor < input.len() {
            let ch = input[cursor..].chars().next()?;
            let ch_len = ch.len_utf8();
            if (next == ']' && ch == '\u{0007}')
                || matches!(ch, '\u{0018}' | '\u{001a}' | '\u{009c}')
            {
                return Some(cursor - index + ch_len);
            }
            if ch == '\n' {
                return Some(cursor - index);
            }
            if ch == ESC {
                let after = input[cursor + ch_len..].chars().next()?;
                return Some(if after == '\\' {
                    cursor - index + ch_len + after.len_utf8()
                } else {
                    cursor - index
                });
            }
            cursor += ch_len;
        }
        return None;
    }
    let mut cursor = index
        + if c1_next.is_some() {
            input[index..].chars().next().map_or(1, char::len_utf8)
        } else {
            1
        };
    while cursor < bytes.len() {
        let b = bytes[cursor];
        if b != 0x00 && !(0x20..=0x2f).contains(&b) {
            break;
        }
        cursor += 1;
    }
    if cursor >= bytes.len() {
        return None;
    }
    let final_b = bytes[cursor];
    if cursor > index + 1 && !(0x30..=0x7e).contains(&final_b) {
        return Some(cursor - index);
    }
    let ch_len = input[cursor..].chars().next().map_or(1, char::len_utf8);
    Some(cursor - index + ch_len)
}

fn style_at(text: &str, byte_index: usize) -> (usize, String) {
    let line_start = text[..byte_index].rfind('\n').map_or(0, |i| i + 1);
    let mut prefix = String::new();
    let mut cursor = line_start;
    let esc_csi = format!("{ESC}[");
    while cursor < byte_index {
        let Some(rel) = text[cursor..].find(&esc_csi) else {
            break;
        };
        let found = cursor + rel;
        if found >= byte_index {
            break;
        }
        let Some(end_rel) = text[found..].find('m') else {
            break;
        };
        let end = found + end_rel;
        if end >= byte_index {
            return (end + 1, text[found..=end].to_string());
        }
        prefix = text[found..=end].to_string();
        cursor = end + 1;
    }
    if prefix == sgr("") {
        prefix.clear();
    }
    (byte_index, prefix)
}

/// Keeps the last `max_chars` UTF-16 code units, preferring to start on a
/// fresh line and preserving active SGR styles on mid-line cuts.
fn tail_cut(text: &str, max_chars: usize) -> (String, bool) {
    if utf16_len(text) <= max_chars {
        return (text.to_string(), false);
    }
    let start = byte_offset_for_tail_utf16(text, max_chars);
    if start > 0 && text.as_bytes()[start - 1] == b'\n' {
        return (text[start..].to_string(), true);
    }
    if let Some(rel) = text[start..].find('\n')
        && utf16_len(&text[start..start + rel]) < max_chars / 4
    {
        return (text[start + rel + 1..].to_string(), true);
    }
    let (mut cut, mut prefix) = style_at(text, start);
    let esc_csi = format!("{ESC}[");
    let reset = sgr("");
    while cut < text.len() && text[cut..].starts_with(&esc_csi) {
        let Some(end_rel) = text[cut + 2..].find('m') else {
            break;
        };
        let end = cut + 2 + end_rel;
        let seq = &text[cut..=end];
        prefix = if seq == reset {
            String::new()
        } else {
            seq.to_string()
        };
        cut = end + 1;
    }
    let out = if cut < text.len() {
        format!("{prefix}{}", &text[cut..])
    } else {
        String::new()
    };
    (out, true)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Saved {
    row: usize,
    col: usize,
    pen: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Screen {
    settled: String,
    lines: Vec<Line>,
    row: usize,
    col: usize,
    pen: String,
    saved: Option<Saved>,
    pending: String,
    pub truncated: bool,
}

impl Default for Screen {
    fn default() -> Self {
        Self::new()
    }
}

impl Screen {
    pub fn new() -> Self {
        Self {
            settled: String::new(),
            lines: vec![Vec::new()],
            row: 0,
            col: 0,
            pen: String::new(),
            saved: None,
            pending: String::new(),
            truncated: false,
        }
    }

    pub fn append(&mut self, chunk: &str, max_chars: usize) {
        if self.pending.is_empty() && chunk.is_empty() {
            return;
        }
        let mut input = std::mem::take(&mut self.pending);
        input.push_str(chunk);
        self.pending = self.feed(&input, max_chars);

        let mut window_chars: usize = self.lines.iter().map(|line| line_utf16_len(line)).sum();
        while window_chars > max_chars && self.row > 0 {
            window_chars = window_chars.saturating_sub(self.scroll_out(max_chars));
        }
        if window_chars > max_chars {
            let mut budget = max_chars;
            for line in self.lines.iter().take(self.row + 1) {
                budget = budget.saturating_sub(line_utf16_len(line));
            }
            for r in (self.row + 1)..self.lines.len() {
                let len = line_utf16_len(&self.lines[r]);
                let keep = len.min(budget);
                if keep < len {
                    self.truncated = true;
                    let removed = trim_line_start(&mut self.lines[r], len - keep);
                    if let Some(saved) = &mut self.saved
                        && saved.row == r
                    {
                        saved.col = saved.col.saturating_sub(removed);
                    }
                }
                budget = budget.saturating_sub(line_utf16_len(&self.lines[r]));
            }
        }
        let (settled, cut) = tail_cut(&self.settled, max_chars);
        if cut {
            self.settled = settled;
            self.truncated = true;
        }
        if !self.truncated {
            let mut total = utf16_len(&self.settled);
            if self.lines.len() > 1 {
                total += self.lines.len() - 1;
            }
            for line in &self.lines {
                total += utf16_len(&serialize_line(line));
                if total > max_chars {
                    self.truncated = true;
                    break;
                }
            }
        }
    }

    pub fn format(&self, max_chars: usize) -> (String, bool) {
        let mut combined = self.settled.clone();
        for (idx, line) in self.lines.iter().enumerate() {
            if idx > 0 {
                combined.push('\n');
            }
            combined.push_str(&serialize_line(line));
        }
        let (text, cut) = tail_cut(&combined, max_chars);
        (text, self.truncated || cut)
    }

    pub fn resume_text(&self) -> String {
        let last_row = self.lines.len() - 1;
        let mut replay = self.settled.clone();
        if !replay.is_empty() && last_row < LIVE_LINES - 1 {
            replay.push_str(&"\n".repeat(LIVE_LINES - 1));
            replay.push_str(&format!("{ESC}[2J"));
        }
        for (idx, line) in self.lines.iter().enumerate() {
            if idx > 0 {
                replay.push('\n');
            }
            replay.push_str(&serialize_line(line));
        }
        let up = |row: usize| last_row - row;
        let go_to = |row: usize, col: usize| {
            let mut s = String::new();
            if up(row) > 0 {
                s.push_str(&format!("{ESC}[{}A", up(row)));
            }
            s.push_str(&format!("{ESC}[{}G", col + 1));
            s
        };
        let mut suffix = String::new();
        let mut pen = "";
        if let Some(saved) = &self.saved {
            let save = if saved.pen.is_none() {
                format!("{ESC}[s")
            } else {
                format!("{ESC}7")
            };
            if let Some(saved_pen) = saved.pen.as_deref()
                && !saved_pen.is_empty()
            {
                suffix.push_str(&sgr(saved_pen));
                pen = saved_pen;
            }
            if saved.row > last_row {
                let extra = saved.row - last_row;
                suffix.push_str(&"\n".repeat(extra));
                suffix.push_str(&format!("{ESC}[{}G{save}", saved.col + 1));
                suffix.push_str(&format!(
                    "{ESC}[{extra}A{ESC}[{}G{ESC}[J",
                    line_col_len(&self.lines[last_row]) + 2
                ));
            } else {
                suffix.push_str(&go_to(saved.row, saved.col));
                suffix.push_str(&save);
                if up(saved.row) > 0 {
                    suffix.push_str(&format!("{ESC}[{}B", up(saved.row)));
                }
            }
        }
        if self.saved.is_some()
            || self.row < last_row
            || self.col != line_col_len(&self.lines[self.row])
        {
            suffix.push_str(&go_to(self.row, self.col));
        }
        if self.pen != pen {
            suffix.push_str(&sgr(&self.pen));
        }
        replay.push_str(&suffix);
        replay.push_str(&self.pending);
        replay
    }

    fn write(&mut self, text: &str, insert: bool, max_chars: usize) {
        if !insert && text.len() > max_chars && utf16_len(text) > max_chars {
            let offset = byte_offset_for_tail_utf16(text, max_chars);
            let tail = &text[offset..];
            let removed = self.col + text[..offset].chars().count();
            self.truncated = true;
            if let Some(saved) = &mut self.saved
                && saved.row == self.row
            {
                saved.col = saved.col.saturating_sub(removed);
            }
            self.col = text.chars().count();
            self.lines[self.row] = if tail.is_empty() {
                Vec::new()
            } else {
                vec![Run {
                    pen: self.pen.clone(),
                    text: tail.to_string(),
                }]
            };
            return;
        }
        let mut line = write_line(&self.lines[self.row], self.col, text, &self.pen, insert);
        if line.len() > MAX_LINE_RUNS {
            let keep = line.len() - MAX_LINE_RUNS / 8;
            let plain: String = line[..keep].iter().map(|r| r.text.as_str()).collect();
            let mut next = Vec::with_capacity(1 + line.len() - keep);
            next.push(Run {
                pen: String::new(),
                text: plain,
            });
            next.extend(line.drain(keep..));
            line = next;
        }
        let current = line_utf16_len(&line);
        if current > max_chars {
            let removed = trim_line_start(&mut line, current - max_chars);
            self.truncated = true;
            self.col = self.col.saturating_sub(removed);
            if let Some(saved) = &mut self.saved
                && saved.row == self.row
            {
                saved.col = saved.col.saturating_sub(removed);
            }
        }
        if !insert {
            self.col += text.chars().count();
        }
        self.lines[self.row] = line;
    }

    fn newline(&mut self, max_chars: usize) {
        self.row += 1;
        self.col = 0;
        if self.row == self.lines.len() {
            self.lines.push(Vec::new());
        }
        while self.lines.len() > LIVE_LINES {
            self.scroll_out(max_chars);
        }
    }

    fn scroll_out(&mut self, max_chars: usize) -> usize {
        let line = self.lines.remove(0);
        let len = line_utf16_len(&line);
        self.settled.push_str(&serialize_line(&line));
        self.settled.push('\n');
        if utf16_len(&self.settled) > 2 * max_chars {
            let (cut, _) = tail_cut(&self.settled, max_chars);
            self.settled = cut;
            self.truncated = true;
        }
        self.row = self.row.saturating_sub(1);
        if let Some(saved) = &mut self.saved {
            saved.row = saved.row.saturating_sub(1);
        }
        len
    }

    fn move_to(&mut self, row: isize, col: isize) {
        self.row = row.clamp(0, (LIVE_LINES - 1) as isize) as usize;
        while self.lines.len() <= self.row {
            self.lines.push(Vec::new());
        }
        self.col = col.clamp(0, MAX_COLUMN as isize) as usize;
    }

    fn control(&mut self, ch: char, max_chars: usize) -> bool {
        match ch {
            '\n' | '\u{000b}' | '\u{000c}' => self.newline(max_chars),
            '\r' => self.col = 0,
            '\u{0008}' => self.col = self.col.saturating_sub(1),
            '\t' => {
                let target = (self.col / TAB_WIDTH + 1) * TAB_WIDTH;
                self.move_to(self.row as isize, target as isize);
            }
            '\u{0007}' | '\0' => {}
            _ => return false,
        }
        true
    }

    fn csi(&mut self, params: &str, final_ch: char, max_chars: usize) {
        if !params
            .bytes()
            .all(|b| b.is_ascii_digit() || b == b';' || b == b':')
            || (final_ch != 'm' && params.contains(':'))
        {
            return;
        }
        if final_ch == 'm' {
            let mut attrs = Attributes::parse(&self.pen);
            let parsed = if params.is_empty() {
                Vec::new()
            } else {
                csi_params(params)
            };
            attrs.apply(&parsed);
            self.pen = attrs.format();
            return;
        }
        let numbers = if params.is_empty() {
            Vec::new()
        } else {
            csi_params(params)
        };
        let count = numbers.first().copied().unwrap_or(1).max(1) as isize;
        let second = numbers.get(1).copied().unwrap_or(1).max(1) as isize;
        match final_ch {
            'C' | 'a' => self.move_to(self.row as isize, self.col as isize + count),
            'D' => self.move_to(self.row as isize, self.col as isize - count),
            'G' | '`' => self.move_to(self.row as isize, count - 1),
            'H' | 'f' => self.move_to(count - 1, second - 1),
            'I' => self.move_to(
                self.row as isize,
                ((self.col / TAB_WIDTH) as isize + count) * TAB_WIDTH as isize,
            ),
            'Z' => self.move_to(
                self.row as isize,
                (((self.col.div_ceil(TAB_WIDTH)) as isize) - count).max(0) * TAB_WIDTH as isize,
            ),
            '@' => {
                if self.col < line_col_len(&self.lines[self.row]) {
                    let spaces = " ".repeat((count as usize).min(max_chars));
                    self.write(&spaces, true, max_chars);
                }
            }
            'A' => self.move_to(self.row as isize - count, self.col as isize),
            'B' | 'e' => self.move_to(self.row as isize + count, self.col as isize),
            'E' => self.move_to(self.row as isize + count, 0),
            'F' => self.move_to(self.row as isize - count, 0),
            'd' => self.move_to(count - 1, self.col as isize),
            'b' => {
                let text = slice_line(&self.lines[self.row], self.col.saturating_sub(1), self.col);
                let ch: String = text.iter().map(|r| r.text.as_str()).collect();
                if !ch.is_empty() {
                    let unit_len = utf16_len(&ch).max(1);
                    let copies = (count as usize).min(max_chars.div_ceil(unit_len));
                    self.write(&ch.repeat(copies), false, max_chars);
                }
            }
            'X' => {
                let width = line_col_len(&self.lines[self.row]);
                let erase = (count as usize).min(width.saturating_sub(self.col));
                if erase > 0 {
                    let next = write_line(
                        &self.lines[self.row],
                        self.col,
                        &" ".repeat(erase),
                        "",
                        false,
                    );
                    self.lines[self.row] = next;
                }
            }
            'K' => {
                let mode = numbers.first().copied().unwrap_or(0);
                self.lines[self.row] = erase_line(&self.lines[self.row], self.col, mode);
            }
            'M' => {
                let end = (self.row + count as usize).min(self.lines.len());
                let deleted = self.lines.drain(self.row..end).count();
                self.lines.extend((0..deleted).map(|_| Vec::new()));
                self.col = 0;
            }
            'J' => match numbers.first().copied().unwrap_or(0) {
                0 => {
                    self.lines[self.row] = erase_line(&self.lines[self.row], self.col, 0);
                    self.lines.truncate(self.row + 1);
                }
                1 => {
                    for row in 0..self.row {
                        self.lines[row].clear();
                    }
                    self.lines[self.row] = erase_line(&self.lines[self.row], self.col, 1);
                }
                3 => {
                    if !self.settled.is_empty() {
                        self.truncated = true;
                    }
                    self.settled.clear();
                }
                2 => {
                    self.lines = vec![Vec::new()];
                    self.row = 0;
                    self.col = 0;
                }
                _ => {}
            },
            'S' | 'T' if numbers.len() <= 1 => {
                let rows = (count as usize).min(LIVE_LINES);
                if final_ch == 'S' {
                    let drop = rows.min(self.lines.len());
                    self.lines.drain(..drop);
                } else {
                    for _ in 0..rows {
                        self.lines.insert(0, Vec::new());
                    }
                    self.lines.truncate(LIVE_LINES);
                }
                while self.lines.len() > self.row + 1
                    && self.lines.last().is_some_and(Vec::is_empty)
                {
                    self.lines.pop();
                }
                self.move_to(self.row as isize, self.col as isize);
            }
            'L' => {
                let rows = (count as usize).min(LIVE_LINES);
                for _ in 0..rows {
                    self.lines.insert(self.row, Vec::new());
                }
                self.lines.truncate(LIVE_LINES);
                self.col = 0;
            }
            's' => {
                self.saved = Some(Saved {
                    row: self.row,
                    col: self.col,
                    pen: None,
                });
            }
            'u' => {
                if let Some(saved) = self.saved.clone() {
                    self.move_to(saved.row as isize, saved.col as isize);
                }
            }
            _ => {}
        }
    }

    fn escape(&mut self, seq: &str, max_chars: usize) {
        if seq.starts_with(&format!("{ESC}[")) {
            let body = &seq[2..];
            if let Some(final_ch) = body.chars().last() {
                let params = &body[..body.len() - final_ch.len_utf8()];
                self.csi(params, final_ch, max_chars);
            }
        } else if seq == format!("{ESC}c") {
            self.csi("3", 'J', max_chars);
            self.csi("2", 'J', max_chars);
            self.pen.clear();
            self.saved = None;
        } else if seq == format!("{ESC}7") {
            self.saved = Some(Saved {
                row: self.row,
                col: self.col,
                pen: Some(self.pen.clone()),
            });
        } else if seq == format!("{ESC}8") {
            if let Some(saved) = self.saved.clone() {
                self.move_to(saved.row as isize, saved.col as isize);
                if let Some(pen) = saved.pen {
                    self.pen = pen;
                }
            }
        } else if seq == format!("{ESC}M") {
            if self.row > 0 {
                self.move_to(self.row as isize - 1, self.col as isize);
            } else {
                self.lines.insert(0, Vec::new());
                if self.lines.len() > LIVE_LINES || self.lines.last().is_some_and(Vec::is_empty) {
                    self.lines.pop();
                }
            }
        } else if seq == format!("{ESC}E") {
            self.newline(max_chars);
        } else if seq == format!("{ESC}D") {
            let col = self.col;
            self.newline(max_chars);
            self.col = col;
        }
    }

    fn feed(&mut self, input: &str, max_chars: usize) -> String {
        let mut printable = 0usize;
        let mut index = 0usize;
        while index < input.len() {
            let Some(ch) = input[index..].chars().next() else {
                break;
            };
            let code = ch as u32;
            if ch == '\t' || (code >= 0x20 && code != 0x7f && !(0x80..=0x9f).contains(&code)) {
                index += ch.len_utf8();
                continue;
            }
            if index > printable {
                self.write(&input[printable..index], false, max_chars);
            }
            let c1 = is_c1_introducer(ch);
            if ch == ESC || c1.is_some() {
                let mut start = index;
                if c1.is_none() {
                    start += 1;
                    while start < input.len() {
                        let Some(ctrl) = input[start..].chars().next() else {
                            break;
                        };
                        if self.control(ctrl, max_chars) {
                            start += ctrl.len_utf8();
                        } else {
                            break;
                        }
                    }
                    start = start.saturating_sub(1);
                }
                let len = escape_byte_len(input, start, c1);
                let end = len.map(|l| start + l);
                let rest_start = if c1.is_some() {
                    start + ch.len_utf8()
                } else {
                    start + 1
                };
                let rest = match end {
                    Some(e) => &input[rest_start..e],
                    None => &input[rest_start..],
                };
                let mut sequence = String::new();
                sequence.push(ESC);
                if let Some(intro) = c1 {
                    sequence.push(intro);
                }
                sequence.push_str(rest);
                if sequence.starts_with(&format!("{ESC}[")) {
                    let mut cleaned = String::with_capacity(sequence.len());
                    for s_ch in sequence.chars() {
                        if matches!(
                            s_ch,
                            '\0' | '\u{0007}'
                                | '\u{0008}'
                                | '\t'
                                | '\n'
                                | '\u{000b}'
                                | '\u{000c}'
                                | '\r'
                        ) {
                            self.control(s_ch, max_chars);
                        } else {
                            cleaned.push(s_ch);
                        }
                    }
                    sequence = cleaned;
                } else if !sequence.chars().nth(1).is_some_and(is_string_introducer) {
                    sequence.retain(|c| c != '\0');
                }
                if end.is_none() {
                    if utf16_len(&sequence) <= MAX_PENDING_ESCAPE {
                        return sequence;
                    }
                    if let Some(intro) = sequence.chars().nth(1)
                        && is_string_introducer(intro)
                    {
                        let mut kept = format!("{ESC}{intro}");
                        if sequence.ends_with(ESC) {
                            kept.push(ESC);
                        }
                        return kept;
                    }
                    return String::new();
                }
                let end = end.unwrap_or(input.len());
                if sequence.ends_with('P') && sequence.starts_with(&format!("{ESC}[")) {
                    let body = &sequence[2..sequence.len() - 1];
                    if body.bytes().all(|b| b.is_ascii_digit() || b == b';') {
                        let count = body
                            .split(';')
                            .next()
                            .and_then(|s| s.parse::<usize>().ok())
                            .filter(|c| *c > 0)
                            .unwrap_or(1);
                        let width = line_col_len(&self.lines[self.row]);
                        if self.col < width {
                            let mut kept = slice_line(&self.lines[self.row], 0, self.col);
                            for run in slice_line(&self.lines[self.row], self.col + count, width) {
                                push_run(&mut kept, &run.pen, &run.text);
                            }
                            self.lines[self.row] = kept;
                        }
                    }
                } else {
                    self.escape(&sequence, max_chars);
                }
                index = end;
                printable = end;
                continue;
            }
            match ch {
                '\u{0085}' => self.newline(max_chars),
                '\u{0084}' => self.escape(&format!("{ESC}D"), max_chars),
                '\u{008d}' => self.escape(&format!("{ESC}M"), max_chars),
                _ => {
                    self.control(ch, max_chars);
                }
            }
            index += ch.len_utf8();
            printable = index;
        }
        if index > printable {
            self.write(&input[printable..index], false, max_chars);
        }
        String::new()
    }
}

pub fn normalize_output(text: &str, max_chars: usize) -> (String, bool) {
    let mut screen = Screen::new();
    screen.append(text, max_chars);
    screen.format(max_chars)
}

pub fn persisted_command_output(output: Option<&str>) -> (String, bool) {
    let Some(output) = output else {
        return (String::new(), false);
    };
    let total = utf16_len(output);
    let mut source = output;
    if total > MAX_FINAL_SOURCE_CHARS {
        let start = byte_offset_for_tail_utf16(output, MAX_FINAL_SOURCE_CHARS);
        source = &output[start..];
        if let Some(newline) = source.find('\n') {
            let after = &source[newline + 1..];
            if utf16_len(after) >= TERMINAL_OUTPUT_TAIL_CHARS {
                source = after;
            }
        }
    }
    let (text, truncated) = normalize_output(source, TERMINAL_OUTPUT_TAIL_CHARS);
    (text, truncated || source.len() != output.len())
}

/// Extracts displayed command output, unwrapping legacy pre-2026-10-08 Claude
/// Bash JSON envelopes (`commandItemOutput`).
pub fn command_item_output(item: &Value) -> Option<String> {
    let output = item["output"].as_str()?;
    let is_legacy_claude = item["nativeItemRef"]["driver"].as_str() == Some("claudeAgent")
        && item["startedAt"]
            .as_str()
            .or_else(|| item["updatedAt"].as_str())
            .and_then(|s| s.parse::<Timestamp>().ok())
            .zip(CLAUDE_RAW_BASH_RESULT_CUTOFF.parse::<Timestamp>().ok())
            .is_some_and(|(at, cutoff)| at < cutoff);
    if !is_legacy_claude || !output.trim_start().starts_with('{') || !output.contains("\"stdout\"")
    {
        return Some(output.to_string());
    }
    let Ok(parsed) = serde_json::from_str::<Value>(output) else {
        return Some(output.to_string());
    };
    let (Some(stdout), Some(stderr), Some(_)) = (
        parsed["stdout"].as_str(),
        parsed["stderr"].as_str(),
        parsed["interrupted"].as_bool(),
    ) else {
        return Some(output.to_string());
    };
    let out = if stdout.trim().is_empty() { "" } else { stdout };
    let err = if stderr.trim().is_empty() { "" } else { stderr };
    if !out.is_empty() && !err.is_empty() && !out.ends_with('\n') {
        Some(format!("{out}\n{err}"))
    } else {
        Some(format!("{out}{err}"))
    }
}

pub fn is_active_status(status: Option<&str>) -> bool {
    matches!(status, Some("pending" | "running" | "waiting"))
}

fn command_key(thread_id: &str, item_id: &str) -> String {
    format!("{thread_id}\0{item_id}")
}

#[derive(Default)]
struct SubscriberState {
    pending_append: String,
    needs_replace: bool,
    overflowed: bool,
}

pub struct Subscriber {
    state: Arc<Mutex<SubscriberState>>,
    pub wake: Arc<Notify>,
}

#[derive(Default)]
struct Inner {
    tails: VecDeque<(String, Screen)>,
    finished: VecDeque<(String, Screen)>,
    subscribers: HashMap<String, Vec<Arc<Subscriber>>>,
}

/// Process-local hub storing live command output tails and notifying expanded
/// row subscribers (`CommandOutputHub.ts`).
#[derive(Clone, Default)]
pub struct CommandOutputHub {
    inner: Arc<Mutex<Inner>>,
}

pub struct Subscription {
    hub: CommandOutputHub,
    key: String,
    subscriber: Arc<Subscriber>,
}

impl Subscription {
    pub fn wake(&self) -> Arc<Notify> {
        Arc::clone(&self.subscriber.wake)
    }

    pub fn mark_needs_replace(&self) {
        lock(&self.subscriber.state).needs_replace = true;
        self.subscriber.wake.notify_one();
    }

    /// Computes the next output frame for this subscriber. Returns `None` when
    /// an append frame would be empty.
    pub fn next_frame(
        &self,
        settled: Option<&Value>,
        snapshot_output: Option<&str>,
    ) -> (Option<Value>, Duration) {
        let inner = lock(&self.hub.inner);
        let tail = inner
            .tails
            .iter()
            .rev()
            .find(|(k, _)| k == &self.key)
            .or_else(|| inner.finished.iter().rev().find(|(k, _)| k == &self.key))
            .map(|(_, screen)| screen);
        if let Some(settled) = settled {
            let (text, truncated) = if settled["output"].is_null()
                && let Some(tail) = tail
            {
                tail.format(TERMINAL_OUTPUT_TAIL_CHARS)
            } else {
                persisted_command_output(command_item_output(settled).as_deref())
            };
            return (
                Some(json!({
                    "kind": "replace",
                    "text": text,
                    "truncated": truncated,
                    "running": false,
                })),
                COMMAND_OUTPUT_FRAME_INTERVAL,
            );
        }
        let mut sub = lock(&self.subscriber.state);
        if sub.needs_replace || tail.is_none() {
            let next_throttle = if sub.overflowed {
                COMMAND_OUTPUT_REPLACE_INTERVAL
            } else {
                COMMAND_OUTPUT_FRAME_INTERVAL
            };
            sub.needs_replace = false;
            sub.overflowed = false;
            sub.pending_append.clear();
            let (text, truncated) = match tail {
                Some(tail) => (tail.resume_text(), tail.truncated),
                None => persisted_command_output(snapshot_output),
            };
            return (
                Some(json!({
                    "kind": "replace",
                    "text": text,
                    "truncated": truncated,
                    "running": true,
                })),
                next_throttle,
            );
        }
        let text = std::mem::take(&mut sub.pending_append);
        let truncated = tail.is_some_and(|t| t.truncated);
        if text.is_empty() {
            return (None, COMMAND_OUTPUT_FRAME_INTERVAL);
        }
        (
            Some(json!({
                "kind": "append",
                "text": text,
                "truncated": truncated,
                "running": true,
            })),
            COMMAND_OUTPUT_FRAME_INTERVAL,
        )
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        let mut inner = lock(&self.hub.inner);
        let remove_key = if let Some(subs) = inner.subscribers.get_mut(&self.key) {
            subs.retain(|sub| !Arc::ptr_eq(sub, &self.subscriber));
            subs.is_empty()
        } else {
            false
        };
        if remove_key {
            inner.subscribers.remove(&self.key);
        }
    }
}

impl CommandOutputHub {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn append(&self, thread_id: &str, item_id: &str, chunk: &str, replace: bool) {
        if chunk.is_empty() {
            return;
        }
        let key = command_key(thread_id, item_id);
        let mut inner = lock(&self.inner);
        let mut screen = if replace {
            if let Some(pos) = inner.tails.iter().position(|(k, _)| k == &key) {
                inner.tails.remove(pos);
            }
            Screen::new()
        } else if let Some(pos) = inner.tails.iter().position(|(k, _)| k == &key) {
            inner.tails.remove(pos).map_or_else(Screen::new, |(_, s)| s)
        } else {
            Screen::new()
        };
        screen.append(chunk, TERMINAL_OUTPUT_TAIL_CHARS);
        inner.tails.push_back((key.clone(), screen));
        while inner.tails.len() > MAX_LIVE_COMMANDS {
            if let Some((oldest, _)) = inner.tails.pop_front()
                && let Some(subs) = inner.subscribers.get(&oldest)
            {
                for sub in subs {
                    let mut st = lock(&sub.state);
                    st.needs_replace = true;
                    st.pending_append.clear();
                }
            }
        }
        if let Some(subs) = inner.subscribers.get(&key) {
            for sub in subs {
                let mut st = lock(&sub.state);
                if replace {
                    st.needs_replace = true;
                    st.overflowed = false;
                    st.pending_append.clear();
                } else if !st.needs_replace {
                    let max_bytes = COMMAND_OUTPUT_MAX_APPEND_CHARS * 3;
                    let overflows = st.pending_append.len().saturating_add(chunk.len()) > max_bytes
                        || utf16_len(&st.pending_append).saturating_add(utf16_len(chunk))
                            > COMMAND_OUTPUT_MAX_APPEND_CHARS;
                    if overflows {
                        st.needs_replace = true;
                        st.overflowed = true;
                        st.pending_append.clear();
                    } else {
                        st.pending_append.push_str(chunk);
                    }
                }
                sub.wake.notify_one();
            }
        }
    }

    pub fn finish(&self, thread_id: &str, item_id: &str) {
        let key = command_key(thread_id, item_id);
        let mut inner = lock(&self.inner);
        let Some(pos) = inner.tails.iter().position(|(k, _)| k == &key) else {
            return;
        };
        let Some((_, screen)) = inner.tails.remove(pos) else {
            return;
        };
        if let Some(old) = inner.finished.iter().position(|(k, _)| k == &key) {
            inner.finished.remove(old);
        }
        inner.finished.push_back((key, screen));
        while inner.finished.len() > MAX_FINISHED_COMMANDS {
            inner.finished.pop_front();
        }
    }

    pub fn subscribe(&self, thread_id: &str, item_id: &str) -> Subscription {
        let key = command_key(thread_id, item_id);
        let subscriber = Arc::new(Subscriber {
            state: Arc::new(Mutex::new(SubscriberState {
                pending_append: String::new(),
                needs_replace: true,
                overflowed: false,
            })),
            wake: Arc::new(Notify::new()),
        });
        lock(&self.inner)
            .subscribers
            .entry(key.clone())
            .or_default()
            .push(Arc::clone(&subscriber));
        Subscription {
            hub: self.clone(),
            key,
            subscriber,
        }
    }

    pub fn with_live_output(&self, mut item: Value) -> Value {
        if item["type"].as_str() != Some("command_execution")
            || !is_active_status(item["status"].as_str())
        {
            return item;
        }
        let (Some(thread_id), Some(item_id)) = (item["threadId"].as_str(), item["id"].as_str())
        else {
            return item;
        };
        let key = command_key(thread_id, item_id);
        let inner = lock(&self.inner);
        let tail = inner
            .tails
            .iter()
            .rev()
            .find(|(k, _)| k == &key)
            .or_else(|| inner.finished.iter().rev().find(|(k, _)| k == &key))
            .map(|(_, s)| s);
        if let Some(tail) = tail
            && let Some(obj) = item.as_object_mut()
        {
            let (text, _) = tail.format(TERMINAL_OUTPUT_TAIL_CHARS);
            obj.insert("output".into(), json!(text));
        }
        item
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn screen_handles_cr_overwrite_and_split_escape() {
        let mut screen = Screen::new();
        screen.append(
            "\u{001b}[32mbuilding\u{001b}[0m\n10%",
            TERMINAL_OUTPUT_TAIL_CHARS,
        );
        screen.append("\r55%\u{001b}[3", TERMINAL_OUTPUT_TAIL_CHARS);
        assert_eq!(
            screen.format(TERMINAL_OUTPUT_TAIL_CHARS),
            ("\u{001b}[0;32mbuilding\u{001b}[0m\n55%".into(), false)
        );
        let resume = screen.resume_text();
        let mut client = Screen::new();
        client.append(&resume, TERMINAL_OUTPUT_TAIL_CHARS);
        client.append("1m", TERMINAL_OUTPUT_TAIL_CHARS);
        client.append("\r100%\u{001b}[0m\ndone\n", TERMINAL_OUTPUT_TAIL_CHARS);
        let mut expected = Screen::new();
        expected.append(
            "\u{001b}[32mbuilding\u{001b}[0m\n10%\r55%\u{001b}[31m\r100%\u{001b}[0m\ndone\n",
            TERMINAL_OUTPUT_TAIL_CHARS,
        );
        assert_eq!(
            client.format(TERMINAL_OUTPUT_TAIL_CHARS),
            expected.format(TERMINAL_OUTPUT_TAIL_CHARS)
        );
    }

    #[test]
    fn persisted_output_bounds_huge_text_at_tail() {
        let huge = (0..12_000)
            .map(|i| format!("final-{i:05} {}", "y".repeat(20)))
            .collect::<Vec<_>>()
            .join("\n");
        let (text, truncated) = persisted_command_output(Some(&huge));
        assert!(truncated);
        assert!(utf16_len(&text) <= TERMINAL_OUTPUT_TAIL_CHARS);
        assert!(text.ends_with(&format!("final-11999 {}", "y".repeat(20))));
    }

    #[test]
    fn command_item_output_unwraps_reordered_legacy_claude_json() {
        let item = json!({
            "nativeItemRef": { "driver": "claudeAgent" },
            "startedAt": "2026-01-01T00:00:00Z",
            "output": r#"{"stderr":"err\n","interrupted":false,"stdout":"out\n"}"#,
        });
        assert_eq!(command_item_output(&item).as_deref(), Some("out\nerr\n"));
    }

    #[test]
    fn pending_append_drops_oversized_chunk_without_allocating_it() {
        let hub = CommandOutputHub::new();
        let sub = hub.subscribe("t", "i");
        lock(&sub.subscriber.state).needs_replace = false;
        let oversized = "x".repeat(COMMAND_OUTPUT_MAX_APPEND_CHARS * 4 + 1024);
        hub.append("t", "i", &oversized, false);
        let st = lock(&sub.subscriber.state);
        assert!(st.needs_replace);
        assert!(st.overflowed);
        assert!(st.pending_append.is_empty());
        assert!(
            st.pending_append.capacity() < oversized.len(),
            "oversized chunk must not be copied into pending_append (capacity={})",
            st.pending_append.capacity()
        );
    }

    #[test]
    fn screen_write_truncates_oversized_non_insert_chunk_directly() {
        let mut screen = Screen::new();
        screen.write("prefix", false, 8);
        let huge = format!("{}😀tail", "a".repeat(20));
        screen.write(&huge, false, 8);
        assert!(screen.truncated);
        let line: String = screen.lines[0].iter().map(|r| r.text.as_str()).collect();
        assert_eq!(line, "aa😀tail");
        assert_eq!(utf16_len(&line), 8);
    }
}
