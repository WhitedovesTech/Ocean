//! Patches made from GitHub's file list, and cut apart again
//! (`gitHubPullRequestJson.ts` `toFilesPatch`, `diffFileRevisions.ts`,
//! `gitPatchPath.ts`, `diffCutLines.ts`).

use serde_json::{Value, json};

const ENTRY: &str = "diff --git ";

/// Git's quoting of a path in a patch header.
fn quote(path: &str) -> String {
    if !path
        .chars()
        .any(|c| c == '"' || c == '\\' || c < ' ' || c == '\u{7f}')
    {
        return path.to_string();
    }
    let mut body = String::from("\"");
    for character in path.chars() {
        match character {
            '"' => body.push_str("\\\""),
            '\\' => body.push_str("\\\\"),
            '\u{7}' => body.push_str("\\a"),
            '\u{8}' => body.push_str("\\b"),
            '\t' => body.push_str("\\t"),
            '\n' => body.push_str("\\n"),
            '\u{b}' => body.push_str("\\v"),
            '\u{c}' => body.push_str("\\f"),
            '\r' => body.push_str("\\r"),
            c if c < ' ' || c == '\u{7f}' => body.push_str(&format!("\\{:03o}", u32::from(c))),
            c => body.push(c),
        }
    }
    body.push('"');
    body
}

pub(crate) fn unquote(token: &str) -> String {
    let body = token
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .unwrap_or(token);
    if !body.contains('\\') {
        return body.to_string();
    }
    // Octal escapes are bytes, so the whole path is rebuilt as bytes.
    let source = body.as_bytes();
    let mut bytes = Vec::new();
    let mut at = 0;
    while at < source.len() {
        if source[at] != b'\\' {
            bytes.push(source[at]);
            at += 1;
            continue;
        }
        let Some(&escaped) = source.get(at + 1) else {
            bytes.push(b'\\');
            break;
        };
        let named = match escaped {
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
        let octal = source
            .get(at + 1..at + 4)
            .filter(|digits| digits.iter().all(|d| (b'0'..=b'7').contains(d)));
        match octal {
            Some(digits) => {
                let value = digits
                    .iter()
                    .fold(0u32, |sum, d| sum * 8 + u32::from(d - b'0'));
                bytes.push(value as u8);
                at += 4;
            }
            // An unknown escape keeps its character.
            None => at += 1,
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// A patch of one page of GitHub's changed files.
pub(crate) struct FilesPatch {
    pub patch: String,
    pub truncated: bool,
    pub raw_count: usize,
    pub omitted: Vec<Value>,
}

pub(crate) fn files_patch(entries: &[Value]) -> FilesPatch {
    let mut patch = String::new();
    let mut omitted = Vec::new();
    for file in entries {
        let Some(filename) = file["filename"].as_str() else {
            continue;
        };
        let hunks = file["patch"].as_str().unwrap_or_default();
        let status = file["status"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_lowercase();
        let additions = file["additions"].as_i64().unwrap_or(0);
        let deletions = file["deletions"].as_i64().unwrap_or(0);
        if hunks.is_empty() && (additions + deletions > 0 || status == "modified") {
            omitted.push(json!({"path": filename, "additions": additions, "deletions": deletions}));
        }
        let old = match file["previous_filename"].as_str() {
            Some(previous) if status == "renamed" && !previous.is_empty() => previous,
            _ => filename,
        };
        let a = quote(&format!("a/{old}"));
        let b = quote(&format!("b/{filename}"));
        let mut header = vec![format!("diff --git {a} {b}")];
        match status.as_str() {
            "added" => header.push("new file mode 100644".into()),
            "removed" => header.push("deleted file mode 100644".into()),
            "renamed" => {
                let changed = !hunks.is_empty() || additions + deletions > 0;
                header.push(format!(
                    "similarity index {}%",
                    if changed { 0 } else { 100 }
                ));
                header.push(format!("rename from {}", quote(old)));
                header.push(format!("rename to {}", quote(filename)));
            }
            _ => {}
        }
        header.push(format!(
            "--- {}",
            if status == "added" { "/dev/null" } else { &a }
        ));
        header.push(format!(
            "+++ {}",
            if status == "removed" { "/dev/null" } else { &b }
        ));
        patch.push_str(&header.join("\n"));
        patch.push('\n');
        if !hunks.is_empty() {
            patch.push_str(hunks);
            if !hunks.ends_with('\n') {
                patch.push('\n');
            }
        }
    }
    FilesPatch {
        truncated: !omitted.is_empty(),
        patch,
        raw_count: entries.len(),
        omitted,
    }
}

fn side_path(rest: &str, prefix: &str) -> Option<String> {
    let token = rest.split('\t').next().unwrap_or_default();
    if token == "/dev/null" {
        return None;
    }
    let path = unquote(token);
    Some(
        path.strip_prefix(prefix)
            .map(str::to_string)
            .unwrap_or(path),
    )
}

fn header_side(token: &str, prefix: &str) -> Option<String> {
    unquote(token).strip_prefix(prefix).map(str::to_string)
}

fn header_paths(rest: &str) -> (Option<String>, Option<String>) {
    let none = (None, None);
    if rest.starts_with('"') {
        // The first unescaped quote after the opening one closes the old path.
        let mut at = 1;
        let bytes = rest.as_bytes();
        while at < bytes.len() && bytes[at] != b'"' {
            at += if bytes[at] == b'\\' { 2 } else { 1 };
        }
        if bytes.get(at) != Some(&b'"') || bytes.get(at + 1) != Some(&b' ') {
            return none;
        }
        return (
            header_side(&rest[..=at], "a/"),
            header_side(&rest[at + 2..], "b/"),
        );
    }
    if rest.ends_with('"') {
        return match rest.find('"') {
            Some(opens) if opens >= 1 && rest.as_bytes()[opens - 1] == b' ' => (
                header_side(&rest[..opens - 1], "a/"),
                header_side(&rest[opens..], "b/"),
            ),
            _ => none,
        };
    }
    if !rest.starts_with("a/") {
        return none;
    }
    let splits: Vec<usize> = rest.match_indices(" b/").map(|(at, _)| at).collect();
    let chosen = splits
        .iter()
        .copied()
        .find(|&at| rest.get(2..at) == Some(&rest[at + 3..]))
        .or_else(|| (splits.len() == 1).then(|| splits[0]));
    match chosen {
        Some(at) if at >= 2 => (
            Some(rest[2..at].to_string()),
            Some(rest[at + 3..].to_string()),
        ),
        _ => none,
    }
}

/// The old and new path of every file a patch changes.
pub(crate) fn file_paths(patch: &str) -> Vec<(String, String)> {
    let mut entries: Vec<(Option<String>, Option<String>)> = Vec::new();
    let mut in_body = false;
    for line in patch.split('\n') {
        if let Some(rest) = line.strip_prefix(ENTRY) {
            entries.push(header_paths(rest));
            in_body = false;
            continue;
        }
        let Some(entry) = entries.last_mut() else {
            continue;
        };
        if in_body {
            continue;
        }
        if line.starts_with("@@") {
            in_body = true;
        } else if let Some(rest) = line
            .strip_prefix("copy from ")
            .or_else(|| line.strip_prefix("rename from "))
        {
            entry.0 = Some(unquote(rest));
        } else if let Some(rest) = line
            .strip_prefix("copy to ")
            .or_else(|| line.strip_prefix("rename to "))
        {
            entry.1 = Some(unquote(rest));
        } else if let Some(rest) = line.strip_prefix("--- ") {
            entry.0 = side_path(rest, "a/");
        } else if let Some(rest) = line.strip_prefix("+++ ") {
            entry.1 = side_path(rest, "b/");
        }
    }
    entries
        .into_iter()
        .filter_map(|(old, new)| {
            let either = old.clone().or_else(|| new.clone())?;
            Some((old.unwrap_or_else(|| either.clone()), new.unwrap_or(either)))
        })
        .collect()
}

/// The part of a patch about `path`.
pub(crate) fn section<'a>(patch: &'a str, path: &str) -> Option<&'a str> {
    let next = |from: usize| {
        patch[from..]
            .find(&format!("\n{ENTRY}"))
            .map(|at| from + at + 1)
    };
    let mut start = if patch.starts_with(ENTRY) {
        Some(0)
    } else {
        next(0)
    };
    while let Some(at) = start {
        let end = next(at);
        let found = &patch[at..end.unwrap_or(patch.len())];
        // Only the header names the file; hunks can be megabytes.
        let header = found.find("\n@@").map_or(found, |hunk| &found[..hunk]);
        if file_paths(header)
            .first()
            .is_some_and(|(_, new)| new == path)
        {
            return Some(found);
        }
        start = end;
    }
    None
}

fn grouped(count: usize) -> String {
    let digits = count.to_string();
    let mut grouped = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

/// Cuts hunk lines past `max` characters and says how much was cut. Lengths are
/// in UTF-16 units, as the client counts them.
pub(crate) fn truncate_long_lines(patch: &str, max: usize) -> String {
    let mut in_body = false;
    let cut: Vec<String> = patch
        .split('\n')
        .map(|line| {
            if line.starts_with(ENTRY) {
                in_body = false;
            } else if line.starts_with("@@") {
                in_body = true;
            }
            let content = line.strip_suffix('\r').unwrap_or(line);
            let length = content.encode_utf16().count();
            if !in_body || length <= max + 1 {
                return line.to_string();
            }
            let mut units = 0;
            let mut end = 0;
            for (at, character) in content.char_indices() {
                if units + character.len_utf16() > max + 1 {
                    break;
                }
                units += character.len_utf16();
                end = at + character.len_utf8();
            }
            format!(
                "{} \u{2026}[{} more characters]{}",
                &content[..end],
                grouped(length - units),
                &line[content.len()..]
            )
        })
        .collect();
    cut.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_patch_names_its_files_and_gives_one_back() {
        let files = files_patch(&[
            json!({"filename": "a \"b\".txt", "status": "added", "patch": "@@ -0,0 +1 @@\n+x"}),
            json!({"filename": "new.rs", "previous_filename": "old.rs", "status": "renamed"}),
        ]);
        assert_eq!(
            file_paths(&files.patch),
            [
                ("a \"b\".txt".into(), "a \"b\".txt".into()),
                ("old.rs".into(), "new.rs".into())
            ]
        );
        assert!(section(&files.patch, "new.rs").is_some_and(|s| s.contains("rename to new.rs")));
    }

    #[test]
    fn a_long_line_says_how_much_was_cut() {
        let patch = format!("@@ -1 +1 @@\n+{}", "x".repeat(2_000));
        assert!(truncate_long_lines(&patch, 1_000).ends_with("x \u{2026}[1,000 more characters]"));
    }
}
