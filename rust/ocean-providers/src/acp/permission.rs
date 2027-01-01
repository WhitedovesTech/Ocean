//! What an approval card says, as `parsePermissionRequest` of provider-acp's
//! runtime model.

use serde_json::Value;

use super::subagents::search_label;

const PATH_KEYS: [&str; 8] = [
    "path",
    "filePath",
    "file_path",
    "relativePath",
    "filename",
    "fileName",
    "newPath",
    "oldPath",
];

/// The request kind clients know the call by.
pub fn request_kind(tool_kind: Option<&str>) -> &'static str {
    match tool_kind {
        Some("read" | "search" | "fetch") => "file-read",
        Some("edit" | "delete" | "move") => "file-change",
        _ => "command",
    }
}

fn named(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| !text.trim().is_empty())
}

/// The first of the input's fields that says something.
pub fn first_named<'a>(input: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|key| named(&input[*key]))
}

/// Every path the request's tool call names.
pub fn file_paths(call: &Value) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let mut add = |value: &Value| {
        if let Some(path) = named(value) {
            let key = path.strip_prefix("file://").unwrap_or(path);
            if !seen.iter().any(|known| known == key) {
                seen.push(key.into());
                found.push(path.into());
            }
        }
    };
    let input = &call["rawInput"];
    if call["kind"] == "move" {
        add(&input["oldPath"]);
        add(&input["newPath"]);
    }
    for location in call["locations"].as_array().into_iter().flatten() {
        add(&location["path"]);
    }
    for entry in call["content"].as_array().into_iter().flatten() {
        if entry["type"] != "diff" {
            continue;
        }
        match entry["changes"].as_array() {
            Some(changes) => {
                for change in changes {
                    if change["operation"] == "move" {
                        add(&change["oldPath"]);
                    }
                    add(&change["path"]);
                }
            }
            None => add(&entry["path"]),
        }
    }
    for key in PATH_KEYS {
        add(&input[key]);
    }
    found
}

/// Whether the title already names the path, as a word of its own.
fn title_names(title: &str, path: &str) -> bool {
    let generic = matches!(
        title.trim().to_lowercase().as_str(),
        "read file" | "read files"
    );
    let key = path.strip_prefix("file://").unwrap_or(path);
    if generic || key.is_empty() || key != key.trim() {
        return false;
    }
    title.match_indices(key).any(|(at, _)| {
        let before = title[..at].chars().next_back();
        let mut after = title[at + key.len()..].chars();
        let next = after.next();
        let starts = before.is_none_or(|c| c.is_whitespace() || "\"'`([".contains(c));
        let ends = match next {
            None => true,
            Some('.') => after
                .next()
                .is_none_or(|c| c.is_whitespace() || "\"'`)]".contains(c)),
            Some(c) => c.is_whitespace() || "\"'`)]:,;?!".contains(c),
        };
        starts && ends
    })
}

/// What the person is asked to approve: the command, the paths, or the title.
pub fn detail(params: &Value) -> Option<String> {
    if params["subject"]["type"] == "command"
        && let Some(command) = named(&params["subject"]["command"])
    {
        return Some(command.into());
    }
    let call = &params["toolCall"];
    let kind = call["kind"].as_str();
    let input = &call["rawInput"];
    if let Some(command) = first_named(input, &["command", "cmd", "CommandLine", "command_line"]) {
        return Some(command.into());
    }
    let title = named(&call["title"]).or_else(|| named(&params["title"]));
    let paths = match kind {
        Some("edit" | "delete" | "move" | "read") => file_paths(call),
        _ => Vec::new(),
    };
    if !paths.is_empty() {
        if kind != Some("read") {
            return Some(paths.join("\n"));
        }
        return match (paths.as_slice(), title) {
            ([only], Some(title)) if title_names(title, only) => Some(title.into()),
            _ => Some(
                paths
                    .iter()
                    .map(|path| format!("Read {path}"))
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
        };
    }
    // A search or fetch is titled by what it looks for.
    if matches!(kind, Some("search" | "fetch"))
        && let Some(label) = search_label(input, None)
    {
        return Some(label);
    }
    title.map(String::from).or_else(|| {
        params["sessionId"]
            .as_str()
            .map(|session| format!("Session {session}"))
    })
}
