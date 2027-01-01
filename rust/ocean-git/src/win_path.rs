//! The `node:path` win32 behavior status and review paths rely on.

use std::{env, fs, path::Path};

fn is_sep(c: char) -> bool {
    c == '/' || c == '\\'
}

fn is_drive_letter(c: char) -> bool {
    c.is_ascii_alphabetic()
}

fn normalize_string(path: &str, allow_above_root: bool) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for segment in path.split(is_sep) {
        match segment {
            "" | "." => {}
            ".." => {
                let popped = match parts.last() {
                    Some(last) if *last != ".." => {
                        parts.pop();
                        true
                    }
                    _ => false,
                };
                if !popped && allow_above_root {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    parts.join("\\")
}

/// `path.win32.normalize`.
pub(crate) fn normalize(path: &str) -> String {
    let chars: Vec<char> = path.chars().collect();
    let len = chars.len();
    if len == 0 {
        return ".".to_string();
    }
    if len == 1 {
        return if is_sep(chars[0]) {
            "\\".to_string()
        } else {
            path.to_string()
        };
    }

    let mut root_end = 0usize;
    let mut device: Option<String> = None;
    let mut is_absolute = false;

    if is_sep(chars[0]) {
        is_absolute = true;
        if is_sep(chars[1]) {
            let mut j = 2usize;
            let mut last = j;
            while j < len && !is_sep(chars[j]) {
                j += 1;
            }
            if j < len && j != last {
                let first_part: String = chars[last..j].iter().collect();
                last = j;
                while j < len && is_sep(chars[j]) {
                    j += 1;
                }
                if j < len && j != last {
                    last = j;
                    while j < len && !is_sep(chars[j]) {
                        j += 1;
                    }
                    if j == len || j != last {
                        if first_part == "." || first_part == "?" {
                            device = Some(format!("\\\\{first_part}"));
                            root_end = 4.min(len);
                        } else if j == len {
                            let share: String = chars[last..j].iter().collect();
                            return format!("\\\\{first_part}\\{share}\\");
                        } else {
                            let share: String = chars[last..j].iter().collect();
                            device = Some(format!("\\\\{first_part}\\{share}"));
                            root_end = j;
                        }
                    }
                }
            }
        } else {
            root_end = 1;
        }
    } else if is_drive_letter(chars[0]) && chars[1] == ':' {
        device = Some(chars[0..2].iter().collect());
        root_end = 2;
        if len > 2 && is_sep(chars[2]) {
            is_absolute = true;
            root_end = 3;
        }
    }

    let tail_start = path
        .char_indices()
        .nth(root_end)
        .map_or(path.len(), |(index, _)| index);
    let mut tail = if root_end < len {
        normalize_string(&path[tail_start..], !is_absolute)
    } else {
        String::new()
    };
    if tail.is_empty() && !is_absolute {
        tail.push('.');
    }
    if !tail.is_empty() && is_sep(chars[len - 1]) {
        tail.push('\\');
    }
    match device {
        None => {
            if is_absolute {
                format!("\\{tail}")
            } else {
                tail
            }
        }
        Some(device) => {
            if is_absolute {
                format!("{device}\\{tail}")
            } else {
                format!("{device}{tail}")
            }
        }
    }
}

/// `path.win32.isAbsolute`.
pub(crate) fn is_absolute(path: &str) -> bool {
    let chars: Vec<char> = path.chars().collect();
    let len = chars.len();
    if len == 0 {
        return false;
    }
    if is_sep(chars[0]) {
        return true;
    }
    len > 2 && is_drive_letter(chars[0]) && chars[1] == ':' && is_sep(chars[2])
}

struct ResolvedRoot {
    device: String,
    root_end: usize,
    is_absolute: bool,
}

/// The root parsing `path.win32.resolve` performs.
fn resolve_root(path: &str) -> ResolvedRoot {
    let chars: Vec<char> = path.chars().collect();
    let len = chars.len();
    let mut root_end = 0usize;
    let mut device = String::new();
    let mut is_absolute = false;
    if len == 1 {
        if is_sep(chars[0]) {
            root_end = 1;
            is_absolute = true;
        }
    } else if is_sep(chars[0]) {
        is_absolute = true;
        if is_sep(chars[1]) {
            let mut j = 2usize;
            let mut last = j;
            while j < len && !is_sep(chars[j]) {
                j += 1;
            }
            if j < len && j != last {
                let first_part: String = chars[last..j].iter().collect();
                last = j;
                while j < len && is_sep(chars[j]) {
                    j += 1;
                }
                if j < len && j != last {
                    last = j;
                    while j < len && !is_sep(chars[j]) {
                        j += 1;
                    }
                    if j == len || j != last {
                        if first_part != "." && first_part != "?" {
                            let share: String = chars[last..j].iter().collect();
                            device = format!("\\\\{first_part}\\{share}");
                            root_end = j;
                        } else {
                            device = format!("\\\\{first_part}");
                            root_end = 4.min(len);
                        }
                    }
                }
            }
        } else {
            root_end = 1;
        }
    } else if len > 1 && is_drive_letter(chars[0]) && chars[1] == ':' {
        device = chars[0..2].iter().collect();
        root_end = 2;
        if len > 2 && is_sep(chars[2]) {
            is_absolute = true;
            root_end = 3;
        }
    }
    let root_end = root_end.min(len);
    ResolvedRoot {
        device,
        root_end,
        is_absolute,
    }
}

fn slice_from_chars(path: &str, start: usize) -> String {
    path.char_indices()
        .nth(start)
        .map_or(String::new(), |(index, _)| path[index..].to_string())
}

/// `path.win32.resolve` with the process cwd as the last fallback.
pub(crate) fn resolve(base: &str, value: &str) -> String {
    resolve_all(&[base, value])
}

fn resolve_all(paths: &[&str]) -> String {
    let process_cwd = env::current_dir()
        .ok()
        .map(|cwd| cwd.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut resolved_device = String::new();
    let mut resolved_tail = String::new();
    let mut resolved_absolute = false;
    let mut i = paths.len() as isize - 1;
    while i >= -1 {
        let owned: String;
        let path: &str = if i >= 0 {
            let args_index = usize::try_from(i).unwrap_or(0);
            let candidate = paths.get(args_index).copied().unwrap_or("");
            if candidate.is_empty() {
                i -= 1;
                continue;
            }
            candidate
        } else if resolved_device.is_empty() {
            process_cwd.as_str()
        } else {
            let drive_cwd = env::var(format!("={resolved_device}")).ok();
            let candidate = match drive_cwd {
                Some(value) if !value.is_empty() => value,
                _ => process_cwd.clone(),
            };
            let head_matches = candidate
                .get(..2)
                .is_some_and(|head| head.eq_ignore_ascii_case(&resolved_device));
            let third = candidate.chars().nth(2);
            if candidate.is_empty() || (!head_matches && third == Some('\\')) {
                owned = format!("{resolved_device}\\");
            } else {
                owned = candidate;
            }
            owned.as_str()
        };
        let root = resolve_root(path);
        if !root.device.is_empty() {
            if !resolved_device.is_empty() {
                if !root.device.eq_ignore_ascii_case(&resolved_device) {
                    i -= 1;
                    continue;
                }
            } else {
                resolved_device = root.device.clone();
            }
        }
        if resolved_absolute {
            if !resolved_device.is_empty() {
                break;
            }
        } else {
            let tail = slice_from_chars(path, root.root_end);
            resolved_tail = format!("{tail}\\{resolved_tail}");
            resolved_absolute = root.is_absolute;
            if resolved_absolute && !resolved_device.is_empty() {
                break;
            }
        }
        i -= 1;
    }
    let normalized_tail = normalize_string(&resolved_tail, !resolved_absolute);
    let joined = if resolved_absolute {
        format!("{resolved_device}\\{normalized_tail}")
    } else {
        format!("{resolved_device}{normalized_tail}")
    };
    if joined.is_empty() {
        ".".to_string()
    } else {
        joined
    }
}

/// `fs.realpath` without the Windows verbatim prefix Node strips.
pub(crate) fn real_path(path: &str) -> Option<String> {
    let canonical = fs::canonicalize(Path::new(path)).ok()?;
    let text = canonical.to_string_lossy().into_owned();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return Some(format!(r"\\{rest}"));
    }
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        return Some(rest.to_string());
    }
    Some(text)
}

/// `path.win32.basename`.
pub(crate) fn basename(path: &str) -> String {
    let trimmed = path.trim_end_matches(is_sep);
    if trimmed.is_empty() {
        return String::new();
    }
    if let Some((_, name)) = trimmed.rsplit_once(is_sep) {
        return name.to_string();
    }
    trimmed.to_string()
}

/// `path.win32.dirname`.
pub(crate) fn dirname(path: &str) -> String {
    let trimmed = path.trim_end_matches(is_sep);
    if trimmed.is_empty() {
        return String::new();
    }
    match trimmed.rfind(is_sep) {
        None => {
            if trimmed.chars().count() <= 2 && trimmed.chars().nth(1) == Some(':') {
                trimmed.to_string()
            } else {
                ".".to_string()
            }
        }
        Some(index) => {
            let prefix = &trimmed[..index];
            let without = prefix.trim_end_matches(is_sep);
            if without.is_empty() {
                // Root path: keep separator or drive root.
                if prefix.chars().count() > 0 && is_sep(prefix.chars().next().unwrap_or('\0')) {
                    "\\".to_string()
                } else {
                    prefix.to_string()
                }
            } else if without.chars().count() == 2 && without.chars().nth(1) == Some(':') {
                format!("{without}\\")
            } else {
                without.to_string()
            }
        }
    }
}

/// Node's `String.prototype.trim` whitespace set.
fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\u{0009}'..='\u{000D}'
            | '\u{0020}'
            | '\u{00A0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200A}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202F}'
            | '\u{205F}'
            | '\u{3000}'
            | '\u{FEFF}'
    )
}

pub(crate) fn js_trim(value: &str) -> &str {
    value.trim_matches(is_js_whitespace)
}

pub(crate) fn trim_ascii(value: &str) -> &str {
    value.trim_matches(|c: char| c == ' ' || ('\u{0009}'..='\u{000D}').contains(&c))
}
