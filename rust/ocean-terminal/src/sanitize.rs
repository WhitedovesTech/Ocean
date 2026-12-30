//! What terminal history keeps, matching `sanitizeTerminalHistoryChunk` and its
//! helpers in `apps/server/src/terminal/Manager.ts`. Queries are left out so
//! that replaying history never makes a client's emulator answer them again.

use crate::protocol::{TERMINAL_SEQUENCE_GROUND, terminal_sequence_state_after};

const ESC: char = '\u{1b}';
const MAX_HELD_SEQUENCE_LENGTH: usize = 512 * 1024;
const MAX_HELD_ESCAPE_LENGTH: usize = 5;
/// Leads the held text of a string or CSI that outgrew its limit.
const OVERSIZED_SEQUENCE: char = '\u{18}';
const STRING_TERMINATOR: &str = "\u{1b}\\";
const MAX_SNAPSHOT_SEQUENCE_LENGTH: usize = 4_096;
const INHERITED_INPUT_RESET: &str = "\u{1b}[?1049h\u{1b}[<100u\u{1b}[=0;1u\u{1b}[?1049l\u{1b}[?1;9;66;67;1000;1002;1003;1004;1005;1006;1015;2004l\u{1b}[?25;1035;1036h\u{1b}[<100u\u{1b}[=0;1u\u{1b}[>4m";

pub struct Sanitized {
    pub visible: String,
    /// The unfinished sequence to hold for the next chunk.
    pub pending: String,
}

fn is_csi_final(value: char) -> bool {
    ('\u{40}'..='\u{7e}').contains(&value)
}

fn is_cancel(value: char) -> bool {
    value == '\u{18}' || value == '\u{1a}'
}

fn is_strippable_final(value: char) -> bool {
    matches!(value, 'n' | 'R' | 'c' | 'p' | 'y' | 'q' | 'u')
}

fn should_strip_csi(body: &str, final_byte: char) -> bool {
    let only = |value: &str, allowed: &str| value.chars().all(|c| allowed.contains(c));
    match final_byte {
        'n' => true,
        'R' => only(body, "0123456789;?"),
        'c' => only(body, ">=0123456789;?"),
        // DECRQM and DECRPM; the `$` keeps the setters.
        'p' | 'y' => body
            .strip_suffix('$')
            .is_some_and(|rest| only(rest, "0123456789;?")),
        // XTVERSION; DECSCUSR has a space and stays.
        'q' => body
            .strip_prefix('>')
            .is_some_and(|rest| only(rest, "0123456789;")),
        // Kitty keyboard query; a bare `u` restores the cursor and stays.
        'u' => body.starts_with('?'),
        _ => false,
    }
}

fn should_strip_dcs(content: &str) -> bool {
    let rest = content.strip_prefix(['0', '1']).unwrap_or(content);
    ["$q", "$r", "+q", "+r"]
        .iter()
        .any(|prefix| rest.starts_with(prefix))
}

/// `\d+;rgb:` with one to four digits a channel, unless all have four.
fn is_lone_short_rgb_setter(content: &str) -> bool {
    let Some((number, color)) = content.split_once(';') else {
        return false;
    };
    let Some(channels) = color.get(..4).filter(|p| p.eq_ignore_ascii_case("rgb:")) else {
        return false;
    };
    let values: Vec<&str> = color[channels.len()..].split('/').collect();
    !number.is_empty()
        && number.chars().all(|c| c.is_ascii_digit())
        && values.len() == 3
        && values.iter().all(|value| {
            (1..=4).contains(&value.len()) && value.chars().all(|c| c.is_ascii_hexdigit())
        })
        && !values.iter().all(|value| value.len() == 4)
}

fn should_strip_osc(content: &str) -> bool {
    ["10;", "11;", "12;"].iter().any(|code| {
        content
            .strip_prefix(code)
            .is_some_and(|rest| rest.starts_with('?') || rest.starts_with("rgb:"))
    }) && !is_lone_short_rgb_setter(content)
}

/// An OSC 4 whose every colour is `?` reads palette entries and sets none.
fn is_palette_query(content: &str) -> bool {
    if !content
        .trim_start_matches(|c| c <= '\u{1f}')
        .starts_with('4')
        || !content.contains('?')
    {
        return false;
    }
    let cleaned: String = content.chars().filter(|c| *c > '\u{1f}').collect();
    let fields: Vec<&str> = cleaned.split(';').filter(|f| !f.is_empty()).collect();
    let Some((code, pairs)) = fields.split_first() else {
        return false;
    };
    *code == "4"
        && pairs.len() > 1
        && pairs.len() % 2 == 0
        && pairs.iter().skip(1).step_by(2).all(|field| *field == "?")
}

fn strip_string_terminator(value: &str) -> &str {
    value
        .strip_suffix(STRING_TERMINATOR)
        .or_else(|| value.strip_suffix(['\u{7}', '\u{9c}']))
        .unwrap_or(value)
}

struct C1Effect {
    /// ESC form of the sequence the code point starts, or empty for ground.
    next: String,
    query: bool,
    /// What replays its visible effect from ground.
    safe: String,
}

/// Outside ground and OSC the parser reads a code point's UTF-8 bytes one at a
/// time, and 0x80-0x9F act as C1 controls.
fn c1_effect(value: char) -> Option<C1Effect> {
    let code = u32::from(value);
    let mut next: Option<String> = None;
    let mut query = false;
    let mut safe = String::new();
    let mut shift: i32 = if code > 0xffff {
        12
    } else if code > 0x7ff {
        6
    } else {
        0
    };
    while shift >= 0 {
        let byte = 0x80 | ((code >> shift) & 0x3f);
        shift -= 6;
        match next.as_mut() {
            Some(found) if found.is_empty() => safe.push('\u{fffd}'),
            Some(found) if found.starts_with("\u{1b}]") => found.push('\u{fffd}'),
            _ => match byte {
                0x9b => next = Some("\u{1b}[".into()),
                0x9d => next = Some("\u{1b}]".into()),
                0x90 => next = Some("\u{1b}P".into()),
                0x98 | 0x9e | 0x9f => next = Some("\u{1b}_".into()),
                byte if byte < 0xa0 => {
                    next = Some(String::new());
                    query = byte == 0x9a;
                    safe = match char::from_u32(byte - 0x40) {
                        Some(plain) if !query && byte != 0x9c => format!("{ESC}{plain}"),
                        _ => String::new(),
                    };
                }
                _ => {}
            },
        }
    }
    next.map(|next| C1Effect { next, query, safe })
}

struct StringEnd {
    end: usize,
    c1: Option<(C1Effect, usize)>,
}

fn find_string_end(input: &[char], start: usize, is_osc: bool) -> Option<StringEnd> {
    for (index, value) in input.iter().copied().enumerate().skip(start) {
        if (is_osc && value == '\u{7}') || is_cancel(value) {
            return Some(StringEnd {
                end: index + 1,
                c1: None,
            });
        }
        // An ESC that does not start ST ends the string and begins the next.
        if value == ESC {
            let next = *input.get(index + 1)?;
            return Some(StringEnd {
                end: if next == '\\' { index + 2 } else { index },
                c1: None,
            });
        }
        if value >= '\u{80}'
            && !is_osc
            && let Some(effect) = c1_effect(value)
        {
            return Some(StringEnd {
                end: index + 1,
                c1: Some((effect, index)),
            });
        }
    }
    None
}

fn find_escape_end(input: &[char], start: usize) -> Option<usize> {
    let mut cursor = start;
    while input
        .get(cursor)
        .is_some_and(|c| ('\u{20}'..='\u{2f}').contains(c))
    {
        cursor += 1;
    }
    let value = *input.get(cursor)?;
    // A second ESC restarts the sequence, so it is left for the next pass.
    if value == ESC {
        return Some(cursor);
    }
    Some(if ('\u{30}'..='\u{7e}').contains(&value) {
        cursor + 1
    } else {
        start + 1
    })
}

/// Whether every ESC in `data` starts a whole CSI that history keeps.
fn keeps_every_sequence(data: &str) -> bool {
    data.split(ESC).skip(1).all(|after| {
        let Some(body) = after.strip_prefix('[') else {
            return false;
        };
        body.chars()
            .find(|c| !('\u{20}'..='\u{3f}').contains(c))
            .is_some_and(|c| is_csi_final(c) && !is_strippable_final(c))
    })
}

struct Scan<'a> {
    input: &'a [char],
    visible: String,
    kept_start: usize,
}

impl Scan<'_> {
    fn text(&self, start: usize, end: usize) -> String {
        let end = end.min(self.input.len());
        self.input[start.min(end)..end].iter().collect()
    }

    fn flush(&mut self, end: usize) {
        if end > self.kept_start {
            let kept = self.text(self.kept_start, end);
            self.visible.push_str(&kept);
        }
    }

    fn replace(&mut self, start: usize, next: usize, value: &str) {
        self.flush(start);
        self.visible.push_str(value);
        self.kept_start = next;
    }

    /// Controls the terminal executed inside a CSI, which survive a strip.
    fn executed_controls(&self, start: usize, end: usize) -> String {
        self.text(start, end)
            .chars()
            .filter(|c| *c <= '\u{f}')
            .collect()
    }

    fn done(self, pending: String) -> Sanitized {
        Sanitized {
            visible: self.visible,
            pending,
        }
    }
}

fn ends_with_terminator(value: &str) -> bool {
    value.ends_with(['\u{7}', '\u{18}', '\u{1a}']) || value.ends_with(STRING_TERMINATOR)
}

/// Sanitizes one chunk. `omitted` collects the whole control sequences history
/// leaves out, such as queries.
pub fn sanitize_chunk(
    pending: &str,
    data: &str,
    mut omitted: Option<&mut Vec<String>>,
) -> Sanitized {
    if pending.is_empty() && keeps_every_sequence(data) {
        return Sanitized {
            visible: data.to_string(),
            pending: String::new(),
        };
    }
    let resumes_oversized = pending.starts_with(OVERSIZED_SEQUENCE);
    let held = pending.strip_prefix(OVERSIZED_SEQUENCE).unwrap_or(pending);
    let input: Vec<char> = held.chars().chain(data.chars()).collect();
    // Only the held text's last character can begin an end split across chunks.
    let pending_scan_start = held.chars().count().saturating_sub(1);
    let length = input.len();
    let mut scan = Scan {
        input: &input,
        visible: String::new(),
        kept_start: 0,
    };
    let mut index = 0;
    // Set when a C1 code point began the sequence at `index`.
    let mut c1_introducer = String::new();

    while index < length {
        if c1_introducer.is_empty() && input[index] != ESC {
            index = input[index + 1..]
                .iter()
                .position(|c| *c == ESC)
                .map_or(length, |found| index + 1 + found);
            continue;
        }
        let prefix = std::mem::take(&mut c1_introducer);
        let oversized = resumes_oversized && index == 0;
        let content_start = if prefix.is_empty() { index + 2 } else { index };
        let next = if prefix.is_empty() {
            input.get(index + 1).copied()
        } else {
            prefix.chars().nth(1)
        };
        let Some(next) = next else {
            scan.flush(index);
            let rest = scan.text(index, length);
            return scan.done(rest);
        };

        if next == '[' {
            let mut cursor = if index == 0 {
                content_start.max(pending_scan_start)
            } else {
                content_start
            };
            let mut ended = false;
            while cursor < length {
                let value = input[cursor];
                let cancelled = is_cancel(value);
                if cancelled || is_csi_final(value) {
                    let strip = oversized
                        || (!cancelled && is_strippable_final(value) && {
                            let body: String = scan
                                .text(content_start, cursor)
                                .chars()
                                .filter(|c| ('\u{20}'..='\u{7e}').contains(c))
                                .collect();
                            should_strip_csi(&body, value)
                        });
                    let end = cursor + 1;
                    if !strip {
                        if !prefix.is_empty() {
                            let whole = format!("{prefix}{}", scan.text(index, end));
                            scan.replace(index, end, &whole);
                        }
                    } else {
                        if !oversized && let Some(omitted) = omitted.as_deref_mut() {
                            // History keeps the executed controls, so the
                            // replayed query must not run them again.
                            let query: String = scan
                                .text(index, end)
                                .chars()
                                .filter(|c| *c > '\u{f}')
                                .collect();
                            omitted.push(format!("{prefix}{query}"));
                        }
                        let controls = scan.executed_controls(content_start, cursor);
                        scan.replace(index, end, &controls);
                    }
                    index = end;
                    ended = true;
                    break;
                }
                if value >= '\u{80}' {
                    let end = cursor + 1;
                    if let Some(c1) = c1_effect(value) {
                        // The CSI ends here undispatched.
                        if !oversized && c1.next.is_empty() && !c1.query {
                            if !prefix.is_empty() {
                                let whole = format!("{prefix}{}", scan.text(index, end));
                                scan.replace(index, end, &whole);
                            }
                        } else {
                            let replacement = format!(
                                "{}{}",
                                scan.executed_controls(content_start, cursor),
                                c1.safe
                            );
                            scan.replace(index, end, &replacement);
                        }
                        c1_introducer = c1.next;
                        index = end;
                        ended = true;
                        break;
                    }
                    cursor = end;
                    continue;
                }
                // An ESC abandons the CSI and starts the next sequence.
                if value == ESC {
                    let controls = scan.executed_controls(content_start, cursor);
                    scan.replace(index, cursor, &controls);
                    index = cursor;
                    ended = true;
                    break;
                }
                cursor += 1;
            }
            if !ended {
                let unfinished = format!("{prefix}{}", scan.text(index, length));
                if oversized || unfinished.chars().count() > MAX_HELD_SEQUENCE_LENGTH {
                    // The terminal has run these controls already.
                    let replacement = format!(
                        "{}{}",
                        if oversized { "" } else { STRING_TERMINATOR },
                        scan.executed_controls(content_start, cursor)
                    );
                    scan.replace(index, length, &replacement);
                    return scan.done(format!("{OVERSIZED_SEQUENCE}{ESC}["));
                }
                scan.flush(index);
                return scan.done(unfinished);
            }
            continue;
        }

        if matches!(next, ']' | 'P' | '^' | '_') {
            let found = find_string_end(&input, content_start.max(pending_scan_start), next == ']');
            let Some(StringEnd { end, c1 }) = found else {
                let unfinished = format!("{prefix}{}", scan.text(index, length));
                if oversized || unfinished.chars().count() > MAX_HELD_SEQUENCE_LENGTH {
                    scan.replace(
                        index,
                        length,
                        if oversized { "" } else { STRING_TERMINATOR },
                    );
                    let introducer: String = unfinished.chars().take(2).collect();
                    let tail = if unfinished.ends_with(ESC) {
                        "\u{1b}"
                    } else {
                        ""
                    };
                    return scan.done(format!("{OVERSIZED_SEQUENCE}{introducer}{tail}"));
                }
                scan.flush(index);
                return scan.done(unfinished);
            };
            let content_end = c1.as_ref().map_or(end, |(_, at)| *at);
            let raw = format!(
                "{}{}",
                prefix.chars().skip(2).collect::<String>(),
                scan.text(content_start, content_end)
            );
            let content = strip_string_terminator(&raw);
            let whole = scan.text(index, end);
            // ST ends what the query's ESC cut short, as the query's own
            // terminator does.
            if !oversized
                && next == ']'
                && is_palette_query(content)
                && ends_with_terminator(&whole)
            {
                if let Some(omitted) = omitted.as_deref_mut() {
                    omitted.push(format!("{prefix}{whole}"));
                }
                scan.replace(index, end, STRING_TERMINATOR);
                index = end;
                continue;
            }
            let strip = oversized
                || (next == ']' && should_strip_osc(content))
                || (next == 'P' && should_strip_dcs(content));
            match c1 {
                Some((effect, at)) if strip || !effect.next.is_empty() || effect.query => {
                    // ST stands in for a code point that cannot be replayed.
                    let closed = if strip {
                        String::new()
                    } else {
                        format!("{prefix}{}\u{9c}", scan.text(index, at))
                    };
                    scan.replace(index, end, &format!("{closed}{}", effect.safe));
                    c1_introducer = effect.next;
                }
                _ => {
                    if !strip {
                        if !prefix.is_empty() {
                            scan.replace(index, end, &format!("{prefix}{whole}"));
                        }
                    } else {
                        // Only dispatched queries: a setter would repaint the
                        // viewer, and a cut string would hold its parser.
                        if !oversized
                            && (next == 'P' || content.contains('?'))
                            && ends_with_terminator(&whole)
                            && let Some(omitted) = omitted.as_deref_mut()
                        {
                            omitted.push(format!("{prefix}{whole}"));
                        }
                        scan.replace(index, end, "");
                    }
                }
            }
            index = end;
            continue;
        }

        let Some(end) = find_escape_end(&input, index + 1) else {
            scan.flush(index);
            let held = scan.text(index, index + MAX_HELD_ESCAPE_LENGTH);
            return scan.done(held);
        };
        // ESC Z (DECID) asks for device attributes.
        if next == 'Z' {
            if let Some(omitted) = omitted.as_deref_mut() {
                omitted.push(scan.text(index, end));
            }
            scan.replace(index, end, "");
        }
        index = end;
    }
    scan.flush(length);
    scan.done(c1_introducer)
}

/// The held sequence as a client that starts from a snapshot needs it.
pub fn unfinished_sequence_replay(held: &str) -> String {
    if let Some(rest) = held.strip_prefix(OVERSIZED_SEQUENCE) {
        return rest.to_string();
    }
    let chars: Vec<char> = held.chars().collect();
    if chars.len() <= MAX_SNAPSHOT_SEQUENCE_LENGTH {
        return held.to_string();
    }
    let introducer: String = chars[..2].iter().collect();
    let tail = if held.ends_with(ESC) { "\u{1b}" } else { "" };
    if introducer != "\u{1b}[" {
        return format!("{introducer}{tail}");
    }
    // The bytes that end a CSI are already handled; only parameters,
    // intermediates and executed controls affect its replay.
    let mut body = String::new();
    for value in &chars[2..chars.len() - tail.len()] {
        let kept = ('\u{1}'..='\u{f}').contains(value) || ('\u{20}'..='\u{3f}').contains(value);
        if kept && !(*value == '\r' && body.ends_with('\r')) {
            body.push(*value);
        }
    }
    let budget = MAX_SNAPSHOT_SEQUENCE_LENGTH - introducer.len() - tail.len();
    if body.chars().count() <= budget {
        return format!("{introducer}{body}{tail}");
    }
    let parameters: String = body
        .chars()
        .filter(|c| ('\u{20}'..='\u{3f}').contains(c))
        .collect();
    let parameters = if parameters.len() <= budget {
        parameters
    } else {
        String::new()
    };
    let controls: Vec<char> = body
        .chars()
        .filter(|c| ('\u{1}'..='\u{f}').contains(c))
        .collect();
    let skip = controls.len().saturating_sub(budget - parameters.len());
    let controls: String = controls.iter().skip(skip).collect();
    format!("{introducer}{parameters}{controls}{tail}")
}

/// History and parser state for a snapshot, with the unfinished sequence that
/// history itself leaves out.
pub fn snapshot_history_with_pending(
    history: String,
    held: &str,
    supports_sequence_state: bool,
) -> (String, Option<u32>) {
    let oversized = held.starts_with(OVERSIZED_SEQUENCE);
    if !supports_sequence_state
        || (!oversized
            && (held.chars().count() <= MAX_SNAPSHOT_SEQUENCE_LENGTH
                || held.starts_with("\u{1b}[")))
    {
        return (history + &unfinished_sequence_replay(held), None);
    }
    let state = terminal_sequence_state_after(
        TERMINAL_SEQUENCE_GROUND,
        held.strip_prefix(OVERSIZED_SEQUENCE).unwrap_or(held),
    );
    // The omitted prefix's ESC may also have ended a string left open in history.
    let closed = if terminal_sequence_state_after(TERMINAL_SEQUENCE_GROUND, &history)
        == TERMINAL_SEQUENCE_GROUND
    {
        history
    } else {
        history + STRING_TERMINATOR
    };
    (closed, (state != TERMINAL_SEQUENCE_GROUND).then_some(state))
}

/// The last mode `CSI ? ... h/l` or `ESC c` left the alternate screen in.
fn inherited_alternate_screen(history: &str) -> Option<u32> {
    let mut alternate = None;
    for after in history.split(ESC).skip(1) {
        if after.starts_with('c') {
            alternate = None;
            continue;
        }
        let Some(body) = after.strip_prefix("[?") else {
            continue;
        };
        let end = body
            .find(|c: char| !c.is_ascii_digit() && c != ';')
            .unwrap_or(body.len());
        let Some(set) = body[end..]
            .chars()
            .next()
            .filter(|c| matches!(c, 'h' | 'l'))
        else {
            continue;
        };
        for mode in body[..end].split(';').filter_map(|p| p.parse::<u32>().ok()) {
            if matches!(mode, 47 | 1047 | 1049) {
                alternate = if set == 'h' {
                    alternate.or(Some(mode))
                } else {
                    None
                };
            }
        }
    }
    alternate
}

/// History read back from disk, with input modes the old process set turned off.
/// `trim` keeps the last `max_lines` and `max_bytes` of a text.
pub fn neutralize_inherited_history(
    history: &str,
    max_lines: usize,
    max_bytes: usize,
    trim: impl Fn(&str, usize, usize) -> String,
) -> String {
    let reset_bytes = if history.contains(ESC) {
        INHERITED_INPUT_RESET.len() + "\u{1b}7\u{1b}[?1049l".len()
    } else {
        0
    };
    let lines = if reset_bytes > 0 && history.ends_with('\n') {
        max_lines.saturating_sub(1)
    } else {
        max_lines
    };
    let history = trim(history, lines, max_bytes.saturating_sub(reset_bytes));
    if !history.contains(ESC) {
        return history;
    }
    // The exit must match how the inherited screen saved the cursor.
    let leave = inherited_alternate_screen(&history)
        .map_or_else(String::new, |mode| format!("{ESC}7{ESC}[?{mode}l"));
    format!("{history}{leave}{INHERITED_INPUT_RESET}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queries_are_left_out_of_history_and_collected() {
        let mut omitted = Vec::new();
        let result = sanitize_chunk(
            "",
            "a\u{1b}[6n\u{1b}[31mb\u{1b}]10;?\u{7}c",
            Some(&mut omitted),
        );
        assert_eq!(result.visible, "a\u{1b}[31mbc");
        assert_eq!(result.pending, "");
        assert_eq!(omitted, ["\u{1b}[6n", "\u{1b}]10;?\u{7}"]);
    }

    #[test]
    fn a_query_split_across_chunks_is_still_left_out() {
        let first = sanitize_chunk("", "a\u{1b}[", None);
        assert_eq!(
            (first.visible.as_str(), first.pending.as_str()),
            ("a", "\u{1b}[")
        );
        let second = sanitize_chunk(&first.pending, "6nb", None);
        assert_eq!(
            (second.visible.as_str(), second.pending.as_str()),
            ("b", "")
        );
    }
}
