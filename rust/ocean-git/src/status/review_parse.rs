//! The text Git writes for a review, read as `GitVcsDriverCore.ts` reads it.

use std::collections::{HashMap, HashSet};

use serde::Serialize;
use unicode_segmentation::UnicodeSegmentation;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FileStat {
    pub path: String,
    pub previous_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change_type: Option<&'static str>,
    pub additions: u64,
    pub deletions: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
}

#[derive(Debug, Clone)]
pub(super) struct RawMeta {
    pub old_mode: String,
    pub new_mode: String,
    pub old_oid: String,
    pub new_oid: String,
    pub status: String,
}

#[derive(Debug, Clone, Default)]
pub(super) struct Numstat {
    pub files: Vec<FileStat>,
    pub raw: HashMap<String, RawMeta>,
    /// Paths numstat counts as binary.
    pub binary: HashSet<String>,
}

fn change_type(status: &str) -> &'static str {
    match status.chars().next() {
        Some('A') => "new",
        Some('D') => "deleted",
        Some('R' | 'C') if &status[1..] == "100" => "rename-pure",
        Some('R' | 'C') => "rename-changed",
        _ => "change",
    }
}

/// `--numstat -z`, optionally after the `--raw` records.
pub(super) fn numstat(stdout: &str) -> Numstat {
    let fields: Vec<&str> = stdout.split('\0').collect();
    let mut parsed = Numstat::default();
    let mut kinds: HashMap<String, &'static str> = HashMap::new();
    let mut index = 0;
    let at = |index: usize| fields.get(index).copied().unwrap_or_default();
    while index < fields.len() {
        let field = fields[index];
        index += 1;
        if let Some(raw) = field.strip_prefix(':') {
            let parts: Vec<&str> = raw.split(' ').collect();
            let status = parts.last().copied().unwrap_or_default();
            if status.starts_with(['R', 'C']) {
                index += 1;
            }
            let path = at(index).to_string();
            index += 1;
            kinds.insert(path.clone(), change_type(status));
            if parts.len() >= 5 {
                parsed.raw.insert(
                    path,
                    RawMeta {
                        old_mode: parts[0].into(),
                        new_mode: parts[1].into(),
                        old_oid: parts[2].into(),
                        new_oid: parts[3].into(),
                        status: status.into(),
                    },
                );
            }
            continue;
        }
        let mut columns = field.splitn(3, '\t');
        let (Some(added), Some(deleted), Some(name)) =
            (columns.next(), columns.next(), columns.next())
        else {
            continue;
        };
        let count = |value: &str| {
            value == "-" || (!value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()))
        };
        if !count(added) || !count(deleted) {
            continue;
        }
        let (previous, path) = if name.is_empty() {
            let previous = at(index).to_string();
            let path = at(index + 1).to_string();
            index += 2;
            (Some(previous), path)
        } else {
            (None, name.to_string())
        };
        // Links and gitlinks hold paths and commit ids whatever their name says.
        let links_only = parsed.raw.get(&path).is_some_and(|meta| {
            [&meta.old_mode, &meta.new_mode]
                .iter()
                .all(|mode| matches!(mode.as_str(), "120000" | "160000" | "000000"))
        });
        let binary = added == "-" || (!links_only && is_binary_format(&path));
        if binary {
            parsed.binary.insert(path.clone());
        }
        parsed.files.push(FileStat {
            change_type: kinds.get(&path).copied(),
            path,
            previous_path: previous,
            additions: if binary {
                0
            } else {
                added.parse().unwrap_or(0)
            },
            deletions: if binary {
                0
            } else {
                deleted.parse().unwrap_or(0)
            },
            fingerprint: None,
        });
    }
    parsed
}

/// Formats whose text-looking header would get them a line count.
pub fn is_binary_format(path: &str) -> bool {
    const EXTENSIONS: &[&str] = &[
        "pdf", "apng", "avif", "bmp", "heic", "heif", "gif", "ico", "jfif", "jpeg", "jpg", "png",
        "tif", "tiff", "webp", "avi", "m2t", "m2ts", "m4v", "mkv", "mov", "mp4", "ogv", "webm",
        "mp3", "wav", "ogg", "oga", "flac", "aac", "m4a", "opus", "aiff", "weba", "ttf", "otf",
        "woff", "woff2", "zip", "jar", "tar", "gz", "tgz", "dmg", "sqlite", "sqlite3", "docx",
        "xlsx", "pptx", "odt", "ods", "odp", "epub",
    ];
    path.rsplit_once('.').is_some_and(|(_, extension)| {
        EXTENSIONS
            .iter()
            .any(|known| known.eq_ignore_ascii_case(extension))
    })
}

fn path_token(line: &str) -> &str {
    line.strip_suffix('\t').unwrap_or(line)
}

/// A binary format's text hunks become the line Git prints for a binary file.
pub fn collapse_binary_patches(patch: &str) -> String {
    const MARKER: &str = "\n\n[truncated]";
    let (body, truncated) = match patch.strip_suffix(MARKER) {
        Some(body) => (body, true),
        None => (patch, false),
    };
    let lines: Vec<&str> = body.split('\n').collect();
    let mut kept: Option<Vec<String>> = None;
    let mut in_header = false;
    let mut skipping = false;
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        let special_mode = |line: &str| {
            (line.starts_with("index ")
                || line.starts_with("new file mode ")
                || line.starts_with("deleted file mode "))
                && (line.ends_with(" 120000") || line.ends_with(" 160000"))
        };
        if line.starts_with("diff --git ") {
            in_header = true;
            skipping = false;
        } else if skipping {
            index += 1;
            continue;
        } else if in_header && special_mode(line) || line.starts_with("@@") {
            // A link's target or a gitlink's commit is text whatever the name.
            in_header = false;
        } else if in_header
            && line.starts_with("--- ")
            && let Some(next) = lines.get(index + 1).filter(|next| next.starts_with("+++ "))
        {
            let old = path_token(&line[4..]);
            let new = path_token(&next[4..]);
            let path = if new == "/dev/null" { old } else { new };
            if is_binary_format(path.trim_matches('"')) {
                let kept = kept.get_or_insert_with(|| {
                    lines[..index]
                        .iter()
                        .map(|line| (*line).to_string())
                        .collect()
                });
                kept.push(format!("Binary files {old} and {new} differ"));
                skipping = true;
                in_header = false;
                index += 2;
                continue;
            }
            in_header = false;
        }
        if let Some(kept) = kept.as_mut() {
            kept.push(line.to_string());
        }
        index += 1;
    }
    let Some(kept) = kept else {
        return patch.to_string();
    };
    let mut joined = kept.join("\n");
    // The last file's skipped hunk took the patch's final newline with it.
    if skipping && body.ends_with('\n') && !joined.ends_with('\n') {
        joined.push('\n');
    }
    if truncated {
        joined.push_str(MARKER);
    }
    joined
}

/// The patch of each file. Git prints a type change as two parts under one
/// header line.
pub(super) fn split_patch(patch: &str) -> Vec<String> {
    let mut sections: Vec<String> = Vec::new();
    let mut previous: Option<&str> = None;
    let mut start = 0;
    while start < patch.len() {
        let end = patch[start..]
            .find("\ndiff --git ")
            .map_or(patch.len(), |found| start + found + 1);
        let section = &patch[start..end];
        // With its newline, so a header cut by the output limit equals none.
        let header = &section[..section.find('\n').map_or(0, |at| at + 1)];
        match sections.last_mut() {
            Some(last) if previous == Some(header) => last.push_str(section),
            _ => sections.push(section.to_string()),
        }
        previous = Some(header);
        start = end;
    }
    sections
}

/// Git's C-style quoting of a path, read back.
fn unquote(token: &str) -> String {
    let body = token
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .unwrap_or(token);
    if !body.contains('\\') {
        return body.to_string();
    }
    let input = body.as_bytes();
    let mut bytes = Vec::with_capacity(input.len());
    let mut at = 0;
    while at < input.len() {
        if input[at] != b'\\' {
            bytes.push(input[at]);
            at += 1;
            continue;
        }
        let Some(&next) = input.get(at + 1) else {
            bytes.push(b'\\');
            break;
        };
        let named = match next {
            b'"' => Some(b'"'),
            b'\\' => Some(b'\\'),
            b'a' => Some(7),
            b'b' => Some(8),
            b'f' => Some(12),
            b'n' => Some(b'\n'),
            b'r' => Some(b'\r'),
            b't' => Some(b'\t'),
            b'v' => Some(11),
            _ => None,
        };
        if let Some(byte) = named {
            bytes.push(byte);
            at += 2;
            continue;
        }
        let octal = input
            .get(at + 1..at + 4)
            .filter(|digits| digits.iter().all(|digit| (b'0'..=b'7').contains(digit)));
        if let Some(digits) = octal {
            let value = digits
                .iter()
                .fold(0u32, |value, digit| value * 8 + u32::from(digit - b'0'));
            bytes.push(value as u8);
            at += 4;
            continue;
        }
        at += 1;
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn rename_of(section: &str) -> Option<(&str, &str)> {
    let mut lines = section.split('\n');
    lines.next()?;
    let mut line = lines.next()?;
    while line.starts_with("old mode ") || line.starts_with("new mode ") {
        line = lines.next()?;
    }
    if !(line.starts_with("similarity index ") && line.ends_with('%')) {
        return None;
    }
    let from = lines.next()?.strip_prefix("rename from ")?;
    let to = lines.next()?.strip_prefix("rename to ")?;
    lines.next()?;
    Some((from, to))
}

/// Whether a patch section's header names exactly this file.
pub(super) fn section_names(section: &str, file: &FileStat) -> bool {
    let rename = rename_of(section);
    if rename.is_some() || file.previous_path.is_some() {
        return rename.is_some_and(|(from, to)| {
            Some(unquote(from)) == file.previous_path && unquote(to) == file.path
        });
    }
    let first = &section[..section.find('\n').unwrap_or(section.len())];
    let Some(header) = first.strip_prefix("diff --git ") else {
        return false;
    };
    // Without a rename both tokens are the same length.
    let middle = header.len() / 2;
    header.as_bytes().get(middle) == Some(&b' ')
        && header.is_char_boundary(middle)
        && unquote(&header[..middle]) == format!("a/{}", file.path)
        && unquote(&header[middle + 1..]) == format!("b/{}", file.path)
}

/// The files the complete read adds to what the tracked read listed, or nothing
/// when it did more than add.
pub(super) fn appended(tracked: &[FileStat], complete: &[FileStat]) -> Option<Vec<FileStat>> {
    if tracked.iter().any(|file| !complete.contains(file)) {
        return None;
    }
    let added: Vec<FileStat> = complete
        .iter()
        .filter(|file| !tracked.contains(file))
        .cloned()
        .collect();
    (added.len() + tracked.len() == complete.len()).then_some(added)
}

/// At most `limit` UTF-16 units, without splitting a grapheme.
pub(super) fn grapheme_prefix(text: &str, limit: usize) -> &str {
    if text.encode_utf16().count() <= limit {
        return text;
    }
    let (mut units, mut end) = (0, 0);
    for (start, grapheme) in text.grapheme_indices(true) {
        units += grapheme.encode_utf16().count();
        if units > limit {
            break;
        }
        end = start + grapheme.len();
    }
    if end > 0 {
        return &text[..end];
    }
    // One cluster longer than the limit is cut between code points.
    let mut units = 0;
    let cut = text
        .char_indices()
        .find(|(_, c)| {
            units += c.len_utf16();
            units > limit
        })
        .map_or(text.len(), |(at, _)| at);
    &text[..cut]
}
