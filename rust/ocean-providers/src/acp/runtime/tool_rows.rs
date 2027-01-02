//! The chat rows of an agent's read, search and fetch calls: those cases of
//! Node's `buildAcpStandardToolTurnItem`.

use regex_lite::Regex;
use serde_json::{Map, Value, json};

use super::text_from_unknown;

/// What of a tool call a row shows.
pub(super) struct Call<'a> {
    pub kind: &'a str,
    pub title: Option<&'a str>,
    pub raw_input: &'a Value,
    /// The raw output, or the content when there is none.
    pub raw_output: Option<&'a Value>,
    pub locations: Option<&'a Value>,
    /// The search's path names one file.
    pub searched_file: bool,
}

/// The path a call is about, and whether it is only its query.
pub(super) fn path_of<'a>(
    locations: Option<&'a Value>,
    raw_input: &'a Value,
) -> Option<(&'a str, bool)> {
    let named = |value: &'a Value| value.as_str().filter(|text| !text.trim().is_empty());
    let located = locations
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find_map(|location| named(&location["path"]));
    if let Some(path) = located {
        return Some((path, false));
    }
    for (keys, from_query) in [
        (&["path", "filePath", "file_path", "url"][..], false),
        (&["query", "pattern"][..], true),
    ] {
        if let Some(found) = keys.iter().find_map(|key| named(&raw_input[*key])) {
            let found = if from_query { found.trim() } else { found };
            return Some((found, from_query));
        }
    }
    None
}

/// The row's title and its type's own fields; `None` for another kind.
pub(super) fn row(call: &Call<'_>) -> Option<Map<String, Value>> {
    let resolved = path_of(call.locations, call.raw_input);
    let path = resolved.map(|(path, _)| path.trim());
    let fields = match call.kind {
        "read" => read(call, resolved.map(|(path, _)| path), path),
        "search" => web_search(call).unwrap_or_else(|| file_search(call, path, resolved)),
        "fetch" => fetch(call, path),
        _ => return None,
    };
    match fields {
        Value::Object(fields) => Some(fields),
        _ => None,
    }
}

fn read(call: &Call<'_>, read_path: Option<&str>, path: Option<&str>) -> Value {
    let title = match path {
        Some(path) => format!("Read {path}"),
        None => call.title.unwrap_or("Read file").to_string(),
    };
    let sent = call.raw_input.as_object();
    let input = match read_path {
        Some(read_path)
            if !["path", "filePath", "file_path"]
                .iter()
                .any(|key| call.raw_input[*key] == read_path) =>
        {
            let mut input = sent.cloned().unwrap_or_default();
            input.insert("path".into(), json!(read_path));
            Value::Object(input)
        }
        _ => sent.map_or_else(|| json!({}), |sent| Value::Object(sent.clone())),
    };
    let mut row = json!({
        "title": title, "type": "dynamic_tool", "toolName": "Read", "input": input,
    });
    if let Some(image) = path.and_then(viewed_image) {
        row["viewedImagePath"] = json!(image);
    }
    if let Some(output) = call.raw_output {
        row["output"] = output.clone();
    }
    row
}

/// The path of an image clients can preview.
fn viewed_image(path: &str) -> Option<&str> {
    const EXTENSIONS: [&str; 8] = [
        ".avif", ".gif", ".ico", ".jpeg", ".jpg", ".png", ".svg", ".webp",
    ];
    let lower = path.to_lowercase();
    // A link other than `file:` is not a file on disk.
    let scheme = lower.split_once("://").is_some_and(|(scheme, _)| {
        scheme != "file"
            && scheme.len() >= 2
            && scheme.starts_with(|c: char| c.is_ascii_lowercase())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c))
    });
    (path.encode_utf16().count() <= 4096
        && !path.contains(['\r', '\n'])
        && !scheme
        && EXTENSIONS
            .iter()
            .any(|extension| lower.ends_with(extension)))
    .then_some(path)
}

/// A search the agent ran on the web.
fn web_search(call: &Call<'_>) -> Option<Value> {
    let input = call.raw_input;
    let output = call.raw_output.unwrap_or(&Value::Null);
    let variant = input["variant"].as_str().unwrap_or_default().to_lowercase();
    let action = &output["action"];
    let named = |title: &str| {
        let title = title.trim().to_ascii_lowercase();
        let tool = title
            .strip_prefix("running ")
            .or_else(|| title.strip_prefix("run "))
            .map_or(title.as_str(), str::trim_start);
        matches!(tool, "web_search" | "search_web")
    };
    let titled = call.title.is_some_and(|title| {
        let lower = title.trim_start().to_ascii_lowercase();
        lower.starts_with("web search") || lower.starts_with("search the web") || named(title)
    });
    let known = [
        "xsearch",
        "websearch",
        "web_search",
        "search_web",
        "web-search",
    ]
    .contains(&variant.as_str());
    if !known && action["type"] != "search" && !titled {
        return None;
    }
    let sent: Map<String, Value> = output["input"]
        .as_str()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    let listed = sent
        .iter()
        .filter_map(|(key, value)| match value {
            Value::String(text) => Some(format!("{key}: {text}")),
            Value::Number(number) => Some(format!("{key}: {number}")),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join(", ");
    let query = [
        &action["query"],
        sent.get("query").unwrap_or(&Value::Null),
        &input["query"],
        &input["search_query"],
        &input["q"],
    ]
    .into_iter()
    .filter_map(Value::as_str)
    .chain([listed.as_str()])
    .find(|value| !value.trim().is_empty())
    .map(|value| value.trim().to_string());
    let mut urls: Vec<String> = Vec::new();
    for source in action["sources"].as_array().into_iter().flatten() {
        if let Some(url) = source["url"].as_str().map(str::trim)
            && !url.is_empty()
            && !urls.iter().any(|known| known == url)
        {
            urls.push(url.to_string());
        }
    }
    if urls.is_empty()
        && let Some(text) = text_from_unknown(output)
        && let Ok(link) = Regex::new(r#"https?://[^\s<>"]+"#)
    {
        for found in link.find_iter(&text) {
            let url = cited(found.as_str());
            if !urls.iter().any(|known| known == url) {
                urls.push(url.to_string());
            }
        }
    }
    let label = call.title.unwrap_or("Web search").trim();
    let label = if label.is_empty() {
        "Web search"
    } else {
        label
    };
    let label = label.strip_suffix(':').unwrap_or(label).trim_end();
    // Antigravity titles the call "Running search_web".
    let label = if named(label) { "Web search" } else { label };
    let title = match &query {
        Some(query) => format!("{label}: {query}"),
        None => label.to_string(),
    };
    let mut row = json!({ "title": title, "type": "web_search" });
    if let Some(query) = query {
        row["patterns"] = json!([query]);
    }
    if !urls.is_empty() {
        row["results"] = urls.iter().map(|url| json!({ "url": url })).collect();
    }
    Some(row)
}

/// A cited URL without the punctuation and unpaired bracket prose put after it.
fn cited(raw: &str) -> &str {
    let mut url = raw;
    loop {
        let trimmed = url.trim_end_matches(['.', ',', ';', ':']);
        let open = match trimmed.chars().last() {
            Some(')') => Some(('(', ')')),
            Some(']') => Some(('[', ']')),
            _ => None,
        };
        if let Some((open, close)) = open
            && trimmed.matches(open).count() < trimmed.matches(close).count()
        {
            url = &trimmed[..trimmed.len() - 1];
        } else if trimmed == url {
            return url;
        } else {
            url = trimmed;
        }
    }
}

fn first<'a>(record: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|key| {
        record
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
    })
}

const QUERY_KEYS: [&str; 6] = ["pattern", "query", "searchTerm", "regex", "grep", "needle"];

fn search_label(input: &Map<String, Value>) -> Option<String> {
    let query = first(input, &QUERY_KEYS);
    let glob = first(
        input,
        &[
            "glob",
            "globPattern",
            "glob_pattern",
            "include",
            "filePattern",
            "file_pattern",
        ],
    );
    let target = first(
        input,
        &[
            "path",
            "target_directory",
            "targetDirectory",
            "directory",
            "cwd",
            "root",
        ],
    )
    .and_then(|value| {
        value
            .split(['\\', '/'])
            .rfind(|part| !part.is_empty() && *part != ".")
    });
    Some(match (query, target.or(glob), glob, target) {
        (Some(query), Some(scope), ..) => format!("Searched {query} in {scope}"),
        (_, _, Some(glob), Some(target)) => format!("Searched files {glob} in {target}"),
        (_, _, Some(glob), None) => format!("Searched files {glob}"),
        (Some(query), ..) => format!("Searched {query}"),
        (_, _, _, Some(target)) => format!("Searched in {target}"),
        _ => return None,
    })
}

fn file_search(call: &Call<'_>, path: Option<&str>, resolved: Option<(&str, bool)>) -> Value {
    let sent = call.raw_input.as_object().filter(|input| !input.is_empty());
    // Without arguments the label reads the path as the pattern.
    let stand_in: Map<String, Value> = path
        .map(|path| ("pattern".to_string(), json!(path)))
        .into_iter()
        .collect();
    let title = search_label(sent.unwrap_or(&stand_in))
        .map(Value::String)
        .unwrap_or_else(|| call.title.map_or(Value::Null, |title| json!(title)));
    let output = call.raw_output.and_then(text_from_unknown);
    let pattern = sent.and_then(|input| first(input, &QUERY_KEYS)).or(path);
    let mut row = json!({ "title": title, "type": "file_search" });
    if let Some(pattern) = pattern {
        row["pattern"] = json!(pattern);
    }
    let from_query = resolved.is_some_and(|(_, from_query)| from_query);
    if let Some(path) = path
        && !(from_query && output.is_none())
    {
        let found = output
            .as_deref()
            .and_then(|output| grep_results(output, path, call.searched_file));
        row["results"] = match found {
            Some(results) => Value::Array(results),
            None => {
                let mut result = json!({ "fileName": path });
                if let Some(output) = &output {
                    result["preview"] = json!(output);
                }
                json!([result])
            }
        };
    }
    row
}

fn fetch(call: &Call<'_>, path: Option<&str>) -> Value {
    // Some raw output is unreadable; the content blocks then duplicate it.
    let snippet = call.raw_output.and_then(text_from_unknown);
    let mut row = json!({
        "title": call.title.map_or(Value::Null, |title| json!(title)),
        "type": "web_search",
    });
    if let Some(path) = path {
        row["patterns"] = json!([path]);
        let mut result = json!({ "url": path });
        if let Some(snippet) = snippet {
            result["snippet"] = json!(snippet);
        }
        row["results"] = json!([result]);
    }
    row
}

// Search results ride the timeline wire, so matched text shares one budget;
// later matches keep their file and line without the text.
const PREVIEW_BUDGET: usize = 8_000;
const NOTE_MAX: usize = 500;

struct Match {
    file: String,
    line: u64,
    text: String,
}

/// `path:line:text`, as ripgrep prints a match.
fn path_line_text(line: &str, positive: bool) -> Option<(&str, &str, &str)> {
    if !line.starts_with(|c: char| !c.is_whitespace()) {
        return None;
    }
    let mut from = 1;
    while let Some(at) = line.get(from..)?.find(':').map(|at| from + at) {
        let rest = &line[at + 1..];
        let digits = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        if digits > 0
            && rest[digits..].starts_with(':')
            && !(positive && rest[..digits].trim_start_matches('0').is_empty())
        {
            return Some((&line[..at], &rest[..digits], &rest[digits + 1..]));
        }
        from = at + 1;
    }
    None
}

/// `Found 3 matches` and `No files found`, not a file named like them.
fn is_summary(line: &str) -> bool {
    Regex::new(r"(?i)^(?:Found \d+ (?:match(?:es)?|files?)|No (?:files|matches) found)")
        .ok()
        .and_then(|summary| summary.find(line))
        .is_some_and(|found| {
            let rest = &line[found.end()..];
            rest.is_empty()
                || rest.starts_with(|c: char| c.is_whitespace() || c == ':' || c == '(')
                || rest.chars().all(|c| c == '.' || c == '!')
        })
}

/// Grep output as one result per matched line, or `None` unless every line
/// fits, so listings, errors and prose stay as the agent wrote them. Node's
/// `parseGrepOutput`.
fn grep_results(output: &str, root: &str, searched_file: bool) -> Option<Vec<Value>> {
    let numbered_line = Regex::new(r"^\s*(?:(?:Line |L)(\d+): ?|(\d+):)(.*)$").ok()?;
    let context_line = Regex::new(r"^\s*\d+-").ok()?;
    let listed_line = Regex::new(r"^\s+Line \d+:").ok()?;
    let rg_line = Regex::new(r"^\d+:").ok()?;
    let lines: Vec<&str> = output
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect();
    let under_root = format!("{root}:");
    let mut file: Option<&str> = None;
    // `Some(true)` for ripgrep's `--heading` form, `Some(false)` for inline.
    let mut heading_form: Option<bool> = None;
    // One searched file prints no name, and leading context must not become a
    // heading.
    if searched_file
        && lines.iter().all(|line| {
            line.trim().is_empty()
                || ((rg_line.is_match(line) || context_line.is_match(line) || *line == "--")
                    && *line != root
                    && !line.starts_with(&under_root))
        })
    {
        file = Some(root);
    }
    let mut matches: Vec<Match> = Vec::new();
    let mut notes: Vec<&str> = Vec::new();
    for (index, &line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if heading_form == Some(true) {
                file = None;
            }
            continue;
        }
        if trimmed == "--" || trimmed == "---" || is_summary(trimmed) {
            continue;
        }
        let named = trimmed
            .strip_prefix("File: ")
            .filter(|name| !name.is_empty());
        let names_searched = searched_file
            && (line == root
                || line
                    .strip_prefix(&under_root)
                    .is_some_and(|rest| rg_line.is_match(rest)));
        if let Some(named) = named
            && !names_searched
        {
            file = Some(named);
            heading_form = None;
            continue;
        }
        let next = lines.get(index + 1).copied().unwrap_or_default();
        // `-H` repeats the searched file's name, which may itself hold `:N:`.
        let repeated = searched_file
            .then(|| line.strip_prefix(&under_root))
            .flatten()
            .and_then(|rest| {
                let (number, text) = rest.split_once(':')?;
                let number = number.parse::<u64>().ok()?;
                Some((root, number, text))
            });
        let inline = repeated.or_else(|| {
            let mut found = path_line_text(line, false)?;
            if found.1.trim_start_matches('0').is_empty() {
                found = path_line_text(line, true).unwrap_or(found);
            }
            Some((found.0, found.1.parse().ok()?, found.2))
        });
        // Check for `path-N-text` context before a numeric file name can read
        // as a line number.
        if let Some((name, number, _)) = inline {
            let before = number > 1
                && index > 0
                && lines[index - 1].starts_with(&format!("{name}-{}-", number - 1));
            if before || next.starts_with(&format!("{name}-{}-", number + 1)) {
                return None;
            }
        }
        if let Some(file) = file {
            if let Some(found) = numbered_line.captures(line) {
                let number = found.get(1).or_else(|| found.get(2))?.as_str();
                matches.push(Match {
                    file: file.to_string(),
                    line: number.parse().ok()?,
                    text: found.get(3).map_or("", |text| text.as_str()).to_string(),
                });
                continue;
            }
            // Context lines cannot be told from a file named like one.
            if context_line.is_match(line) {
                return None;
            }
        }
        // `dir/a:12:b.txt:` is both an inline match and a heading; the line
        // after decides.
        let colon_heading = line
            .trim_end()
            .strip_suffix(':')
            .filter(|head| head.starts_with(|c: char| !c.is_whitespace()));
        if heading_form != Some(false) && rg_line.is_match(next) {
            // Two inline rows can also look like a heading and its match.
            if heading_form.is_none()
                && (!searched_file || line != root)
                && path_line_text(next, false).is_some()
                && path_line_text(trimmed, false).is_some()
            {
                return None;
            }
            file = Some(line);
            heading_form = Some(true);
            continue;
        }
        if let Some((name, number, text)) = inline
            && !(colon_heading.is_some() && listed_line.is_match(next))
        {
            heading_form = Some(false);
            matches.push(Match {
                file: name.to_string(),
                line: number,
                text: text.to_string(),
            });
            continue;
        }
        if let Some(head) = colon_heading {
            file = Some(head);
            heading_form = None;
            continue;
        }
        if trimmed.starts_with('(') && trimmed.ends_with(')') {
            notes.push(trimmed);
            continue;
        }
        // With no numbered match after it, only a bare path is a heading.
        if !line.trim_end().contains(char::is_whitespace) {
            file = Some(line);
            heading_form = None;
            continue;
        }
        return None;
    }
    if matches.is_empty()
        || matches
            .iter()
            .any(|found| found.line < 1 || found.file.trim().is_empty())
    {
        return None;
    }
    // Lengths count as Node's do, in UTF-16 units.
    let mut note = String::new();
    let mut noted = 0;
    for c in notes.join("\n").chars() {
        if noted + c.len_utf16() > NOTE_MAX {
            break;
        }
        noted += c.len_utf16();
        note.push(c);
    }
    let mut budget = PREVIEW_BUDGET - noted;
    let mut results: Vec<Value> = matches
        .into_iter()
        .map(|found| {
            let size = found.text.encode_utf16().count();
            let mut result = json!({ "fileName": found.file, "line": found.line });
            if size <= budget {
                budget -= size;
                result["preview"] = json!(found.text);
            }
            result
        })
        .collect();
    if !note.is_empty() {
        results.push(json!({ "fileName": root, "preview": note }));
    }
    Some(results)
}
