//! A native subagent's own thread, built from the transcript the agent keeps
//! of it, as `drainSubagentTranscript` of provider-acp's adapter does.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use serde_json::{Value, json};

use crate::ids;

/// What a tool call that launches subagents says about them.
#[derive(Debug, Clone)]
pub struct SubagentReport {
    pub task_id: String,
    pub prompt: String,
    pub title: String,
    pub model: Option<String>,
    /// `pending`, `running` or `failed`: the call does not say when they end.
    pub status: &'static str,
    pub child_session_id: Option<String>,
    pub result: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Sibling {
    pub task_id: String,
    pub title: String,
    pub prompt: String,
}

#[derive(Debug, Clone)]
pub struct TranscriptRequest {
    pub root_session_id: String,
    pub task_id: String,
    pub child_session_id: Option<String>,
    pub title: String,
    pub prompt: String,
    /// The thread's other subagents, whose records must not be taken for this one.
    pub siblings: Vec<Sibling>,
    /// No more will be written, so what is still open was cut off.
    pub finalize: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Transcript {
    pub entries: Vec<TranscriptEntry>,
    pub model: Option<String>,
}

#[derive(Debug, Clone)]
pub struct TranscriptEntry {
    pub item_id: String,
    pub child_key: String,
    pub created_at: Option<String>,
    pub kind: EntryKind,
}

#[derive(Debug, Clone, PartialEq)]
pub enum EntryKind {
    Reasoning {
        title: String,
        text: String,
        running: bool,
    },
    Assistant {
        text: String,
    },
    User {
        text: String,
    },
    Error {
        message: String,
    },
    Tool(Box<ChildTool>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChildTool {
    /// `read`, `edit`, `execute`, `search`, `fetch` or `other`.
    pub kind: &'static str,
    /// `running`, `completed`, `failed` or `interrupted`.
    pub status: &'static str,
    pub title: Option<String>,
    /// The title the tool's own data carries, which marks a web search.
    pub data_title: Option<String>,
    pub command: Option<String>,
    pub input: Value,
    pub output: Option<String>,
    /// The first of the call's locations.
    pub location: Option<String>,
    /// `(path, old text, new text)` of an edit.
    pub diff: Option<(String, Option<String>, String)>,
}

pub type TranscriptReader = Arc<dyn Fn(&TranscriptRequest) -> Transcript + Send + Sync>;

/// Which of a session's launching calls still have a subagent at work.
pub type ChildrenAtWork = Arc<dyn Fn(&str, &[String]) -> Vec<String> + Send + Sync>;

/// Where a child's rows go.
#[derive(Debug)]
pub struct ChildView {
    pub driver: String,
    pub instance_id: String,
    pub thread_id: String,
    pub root_node_id: String,
    pub parent_thread_id: String,
    pub root_session_id: String,
    pub task_id: String,
    fingerprints: HashMap<String, String>,
    started_at: HashMap<String, String>,
    ordinals: HashMap<String, u64>,
    open: Vec<TranscriptEntry>,
    last_kinds: HashMap<String, bool>,
    shown: HashSet<String>,
    /// The last reply the child wrote.
    pub assistant_text: String,
    /// Set once the run is over, so a late read writes nothing.
    pub closed: bool,
}

impl ChildView {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        driver: &str,
        instance_id: &str,
        thread_id: String,
        root_node_id: String,
        parent_thread_id: String,
        root_session_id: String,
        task_id: String,
    ) -> Self {
        Self {
            driver: driver.into(),
            instance_id: instance_id.into(),
            thread_id,
            root_node_id,
            parent_thread_id,
            root_session_id,
            task_id,
            fingerprints: HashMap::new(),
            started_at: HashMap::new(),
            ordinals: HashMap::new(),
            open: Vec::new(),
            last_kinds: HashMap::new(),
            shown: HashSet::new(),
            assistant_text: String::new(),
            closed: false,
        }
    }

    /// Every child's transcript ends in a reply, so none is still to come.
    pub fn replies_settled(&self) -> bool {
        !self.last_kinds.is_empty() && self.last_kinds.values().all(|reply| *reply)
    }

    /// The events for what the transcript says that was not said yet.
    pub fn project(
        &mut self,
        entries: &[TranscriptEntry],
        finalize: bool,
        now: &str,
    ) -> Vec<Value> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for entry in entries {
            seen.insert(entry.item_id.clone());
            if self.project_entry(entry, now, &mut out) {
                self.shown.insert(entry.item_id.clone());
            }
            if self.shown.contains(&entry.item_id) {
                self.last_kinds.insert(
                    entry.child_key.clone(),
                    matches!(entry.kind, EntryKind::Assistant { .. }),
                );
            }
        }
        if finalize {
            // Open entries that left the transcript's tail are settled here.
            let gone: Vec<TranscriptEntry> = std::mem::take(&mut self.open)
                .into_iter()
                .filter(|entry| !seen.contains(&entry.item_id))
                .collect();
            for mut entry in gone {
                match &mut entry.kind {
                    EntryKind::Reasoning { running, .. } => *running = false,
                    EntryKind::Tool(tool) => tool.status = "interrupted",
                    _ => {}
                }
                self.project_entry(&entry, now, &mut out);
            }
            self.open.clear();
        }
        out
    }

    fn keep_open(&mut self, entry: &TranscriptEntry, open: bool) {
        self.open.retain(|known| known.item_id != entry.item_id);
        if open {
            self.open.push(entry.clone());
        }
    }

    fn project_entry(&mut self, entry: &TranscriptEntry, now: &str, out: &mut Vec<Value>) -> bool {
        let fingerprint = format!("{:?}", entry.kind);
        if self.fingerprints.get(&entry.item_id) == Some(&fingerprint) {
            return false;
        }
        self.fingerprints.insert(entry.item_id.clone(), fingerprint);
        let driver = self.driver.clone();
        let native_id = format!(
            "{}:{}:transcript:{}",
            self.root_session_id, self.task_id, entry.item_id
        );
        let started = self
            .started_at
            .entry(entry.item_id.clone())
            .or_insert_with(|| entry.created_at.clone().unwrap_or_else(|| now.into()))
            .clone();
        let next = 101 + self.ordinals.len() as u64;
        let ordinal = *self.ordinals.entry(native_id.clone()).or_insert(next);
        let scoped = format!(
            "provider-instance:{}:{native_id}",
            ids::encode(&self.instance_id)
        );
        let item_id = ids::turn_item_from_item(&driver, &scoped);
        let native_ref = |strength: &str| json!({ "driver": driver, "nativeId": native_id, "strength": strength });
        let mut item = json!({
            "id": item_id,
            "threadId": self.thread_id,
            "runId": Value::Null,
            "nodeId": self.root_node_id,
            "providerThreadId": Value::Null,
            "providerTurnId": Value::Null,
            "nativeItemRef": native_ref("strong"),
            "parentItemId": Value::Null,
            "ordinal": ordinal,
            "status": "completed",
            "title": Value::Null,
            "startedAt": started,
            "completedAt": now,
            "updatedAt": now,
        });
        match &entry.kind {
            EntryKind::Reasoning {
                title,
                text,
                running,
            } => {
                self.keep_open(entry, *running);
                if *running {
                    item["status"] = json!("running");
                    item["completedAt"] = Value::Null;
                }
                item["title"] = json!(title);
                item["type"] = json!("reasoning");
                item["text"] = json!(text);
                item["streaming"] = json!(running);
            }
            EntryKind::Assistant { text } | EntryKind::User { text } => {
                let user = matches!(entry.kind, EntryKind::User { .. });
                let at = entry.created_at.as_deref().unwrap_or(now);
                let message_id = ids::message_from_item(&driver, &scoped);
                let mut message = json!({
                    "createdBy": "agent",
                    "creationSource": "provider",
                    "id": message_id,
                    "threadId": self.thread_id,
                    "runId": Value::Null,
                    "nodeId": self.root_node_id,
                    "role": if user { "user" } else { "assistant" },
                    "text": text,
                    "attachments": [],
                    "streaming": false,
                    "createdAt": at,
                    "updatedAt": at,
                });
                item["nativeItemRef"] = native_ref("weak");
                item["startedAt"] = json!(at);
                item["completedAt"] = json!(at);
                item["updatedAt"] = json!(at);
                item["messageId"] = json!(message_id);
                item["text"] = json!(text);
                if user {
                    message["senderThreadId"] = json!(self.parent_thread_id);
                    item["createdBy"] = json!("agent");
                    item["creationSource"] = json!("provider");
                    item["type"] = json!("user_message");
                    item["senderThreadId"] = json!(self.parent_thread_id);
                    item["inputIntent"] = json!("turn_start");
                    item["attachments"] = json!([]);
                } else {
                    self.assistant_text.clone_from(text);
                    item["type"] = json!("assistant_message");
                    item["streaming"] = json!(false);
                }
                out.push(
                    json!({ "type": "message.updated", "driver": driver, "message": message }),
                );
            }
            EntryKind::Error { message } => {
                item["status"] = json!("failed");
                item["type"] = json!("error");
                item["failure"] = json!({
                    "class": "provider_error",
                    "message": message,
                    "code": Value::Null,
                    "retryable": Value::Null,
                });
            }
            EntryKind::Tool(tool) => {
                let running = tool.status == "running";
                self.keep_open(entry, running);
                item["status"] = json!(tool.status);
                if running {
                    item["completedAt"] = Value::Null;
                }
                item["title"] = json!(tool.title);
                describe_tool(&mut item, tool);
            }
        }
        out.push(json!({ "type": "turn_item.updated", "driver": driver, "turnItem": item }));
        true
    }
}

const IMAGE_EXTENSIONS: [&str; 15] = [
    ".apng", ".avif", ".bmp", ".gif", ".ico", ".heic", ".heif", ".jfif", ".jpeg", ".jpg", ".png",
    ".svg", ".tif", ".tiff", ".webp",
];

fn text<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .filter_map(|key| value[*key].as_str().map(str::trim))
        .find(|found| !found.is_empty())
}

/// The fields `buildAcpStandardToolTurnItem` gives a tool call of this kind.
fn describe_tool(item: &mut Value, tool: &ChildTool) {
    let output = tool.output.as_deref().filter(|output| !output.is_empty());
    let from_location = tool
        .location
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty());
    let from_input = text(&tool.input, &["path", "filePath", "file_path", "url"]);
    let from_query = text(&tool.input, &["query", "pattern"]);
    let path = from_location.or(from_input).or(from_query);
    let input = if tool.input.is_null() {
        json!({})
    } else {
        tool.input.clone()
    };
    match tool.kind {
        "read" => {
            if let Some(path) = path {
                item["title"] = json!(format!("Read {path}"));
                let lower = path.to_lowercase();
                if IMAGE_EXTENSIONS.iter().any(|end| lower.ends_with(end)) && !path.contains("://")
                {
                    item["viewedImagePath"] = json!(path);
                }
            } else if item["title"].is_null() {
                item["title"] = json!("Read file");
            }
            let mut shown = input;
            if let Some(resolved) = from_location.or(from_input)
                && !["path", "filePath", "file_path"]
                    .iter()
                    .any(|key| shown[*key] == resolved)
                && shown.is_object()
            {
                shown["path"] = json!(resolved);
            }
            item["type"] = json!("dynamic_tool");
            item["toolName"] = json!("Read");
            item["input"] = shown;
            if let Some(output) = &tool.output {
                item["output"] = json!(output);
            }
        }
        "edit" => {
            let diff_path = tool.diff.as_ref().map(|diff| diff.0.as_str());
            let name = path
                .or(diff_path)
                .map(str::to_string)
                .or_else(|| tool.title.clone())
                .unwrap_or_else(|| "File change".into());
            item["type"] = json!("file_change");
            item["fileName"] = json!(name);
            let patch = tool
                .diff
                .as_ref()
                .and_then(|(path, old, new)| file_patch(path, old.as_deref(), new));
            if let Some(patch) = patch.or_else(|| tool.output.clone()) {
                item["diffStr"] = json!(patch);
            }
        }
        "execute" => {
            item["type"] = json!("command_execution");
            item["input"] = json!(
                tool.command
                    .as_deref()
                    .or_else(|| text(&tool.input, &["command"]))
                    .unwrap_or_default()
            );
            if let Some(description) = text(&tool.input, &["description"]) {
                item["description"] = json!(description);
            }
            if let Some(output) = output {
                item["output"] = json!(output);
            }
        }
        "search" => search_item(item, tool, path, from_location.or(from_input).is_none()),
        "fetch" => {
            item["type"] = json!("web_search");
            item["title"] = json!(tool.data_title);
            if let Some(path) = path {
                item["patterns"] = json!([path]);
                let mut result = json!({ "url": path });
                if let Some(output) = &tool.output {
                    result["snippet"] = json!(output);
                }
                item["results"] = json!([result]);
            }
        }
        _ => {
            item["type"] = json!("dynamic_tool");
            item["toolName"] = json!(tool.title.as_deref().unwrap_or("other"));
            item["input"] = input;
            if let Some(output) = &tool.output {
                item["output"] = json!(output);
            }
        }
    }
}

fn search_item(item: &mut Value, tool: &ChildTool, path: Option<&str>, path_is_query: bool) {
    let title = tool.data_title.as_deref().or(tool.title.as_deref());
    if let Some(label) = title.and_then(web_search_label) {
        let query = text(&tool.input, &["query", "search_query", "q"]);
        item["type"] = json!("web_search");
        item["title"] = match query {
            Some(query) => json!(format!("{label}: {query}")),
            None => json!(label),
        };
        if let Some(query) = query {
            item["patterns"] = json!([query]);
        }
        let results: Vec<Value> = tool
            .output
            .as_deref()
            .map(urls)
            .unwrap_or_default()
            .into_iter()
            .map(|url| json!({ "url": url }))
            .collect();
        if !results.is_empty() {
            item["results"] = json!(results);
        }
        return;
    }
    let query = text(&tool.input, &SEARCH_QUERY_KEYS);
    let label = search_label(&tool.input, path);
    item["type"] = json!("file_search");
    if let Some(label) = label {
        item["title"] = json!(label);
    }
    if let Some(pattern) = query.or(path) {
        item["pattern"] = json!(pattern);
    }
    if let Some(path) = path
        && !(path_is_query && tool.output.is_none())
    {
        let mut result = json!({ "fileName": path });
        if let Some(output) = &tool.output {
            result["preview"] = json!(output);
        }
        item["results"] = json!([result]);
    }
}

const SEARCH_QUERY_KEYS: [&str; 6] = ["pattern", "query", "searchTerm", "regex", "grep", "needle"];

/// What a search looks for and where, from its input, or from the path when it
/// has none, as `formatSearchToolLabel`.
pub fn search_label(input: &Value, path: Option<&str>) -> Option<String> {
    let named = input.as_object().is_some_and(|input| !input.is_empty());
    let fallback = json!({ "pattern": path });
    let data = if named { input } else { &fallback };
    let query = text(data, &SEARCH_QUERY_KEYS);
    let glob = text(
        data,
        &[
            "glob",
            "globPattern",
            "glob_pattern",
            "include",
            "filePattern",
            "file_pattern",
        ],
    );
    let target = text(
        data,
        &[
            "path",
            "target_directory",
            "targetDirectory",
            "directory",
            "cwd",
            "root",
        ],
    )
    .and_then(|target| {
        target
            .split(['/', '\\'])
            .rfind(|part| !part.is_empty() && *part != ".")
    });
    match (query, target.or(glob), glob, target) {
        (Some(query), Some(scope), ..) => Some(format!("Searched {query} in {scope}")),
        (_, _, Some(glob), Some(target)) => Some(format!("Searched files {glob} in {target}")),
        (_, _, Some(glob), _) => Some(format!("Searched files {glob}")),
        (Some(query), ..) => Some(format!("Searched {query}")),
        (_, _, _, Some(target)) => Some(format!("Searched in {target}")),
        _ => None,
    }
}

/// The label of a web search, or none for a file search.
fn web_search_label(title: &str) -> Option<String> {
    let lower = title.trim().to_lowercase();
    let tool = lower
        .strip_prefix("running ")
        .or_else(|| lower.strip_prefix("run "))
        .unwrap_or(&lower)
        .trim();
    let native = matches!(tool, "web_search" | "search_web");
    let named = lower.starts_with("web search") || lower.starts_with("search the web");
    if !native && !named {
        return None;
    }
    Some(if native {
        "Web search".into()
    } else {
        title
            .trim_end()
            .strip_suffix(':')
            .unwrap_or(title)
            .to_string()
    })
}

/// The links a search's text cites, without the punctuation around them.
fn urls(output: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut rest = output;
    while let Some(at) = rest.find("http") {
        rest = &rest[at..];
        let end = rest
            .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"'))
            .unwrap_or(rest.len());
        let raw = &rest[..end];
        rest = &rest[end.max(4).min(rest.len())..];
        if !raw.starts_with("http://") && !raw.starts_with("https://") {
            continue;
        }
        let mut url = raw;
        loop {
            let trimmed = url.trim_end_matches(['.', ',', ';', ':']);
            let unpaired = match trimmed.chars().last() {
                Some(')') => trimmed.matches('(').count() < trimmed.matches(')').count(),
                Some(']') => trimmed.matches('[').count() < trimmed.matches(']').count(),
                _ => false,
            };
            if unpaired {
                url = &trimmed[..trimmed.len() - 1];
            } else if trimmed == url {
                break;
            } else {
                url = trimmed;
            }
        }
        if !found.iter().any(|known| known == url) {
            found.push(url.to_string());
        }
    }
    found
}

/// The patch of one edit, as `acpToolCallDiffPatch` writes it: three lines of
/// context, and Git's mode line for a new file. Both sides are bounded tool
/// text, so a plain longest-common-subsequence table is enough.
pub fn file_patch(path: &str, old: Option<&str>, new: &str) -> Option<String> {
    let before: Vec<&str> = old.unwrap_or_default().split_inclusive('\n').collect();
    let after: Vec<&str> = new.split_inclusive('\n').collect();
    let (rows, columns) = (before.len(), after.len());
    if rows.saturating_mul(columns) > 4_000_000 {
        return None;
    }
    let mut common = vec![0u32; (rows + 1) * (columns + 1)];
    let at = |row: usize, column: usize| row * (columns + 1) + column;
    for row in (0..rows).rev() {
        for column in (0..columns).rev() {
            common[at(row, column)] = if before[row] == after[column] {
                common[at(row + 1, column + 1)] + 1
            } else {
                common[at(row + 1, column)].max(common[at(row, column + 1)])
            };
        }
    }
    // ' ' kept, '-' removed, '+' added; removals of a change come first.
    let mut lines: Vec<(char, &str)> = Vec::new();
    let mut added: Vec<(char, &str)> = Vec::new();
    let (mut row, mut column) = (0, 0);
    while row < rows || column < columns {
        if row < rows && column < columns && before[row] == after[column] {
            lines.append(&mut added);
            lines.push((' ', before[row]));
            row += 1;
            column += 1;
        } else if row < rows
            && (column == columns || common[at(row + 1, column)] >= common[at(row, column + 1)])
        {
            lines.push(('-', before[row]));
            row += 1;
        } else {
            added.push(('+', after[column]));
            column += 1;
        }
    }
    lines.append(&mut added);

    let changed: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line.0 != ' ')
        .map(|(index, _)| index)
        .collect();
    let old_name = if old.is_none() { "/dev/null" } else { path };
    let mut patch = format!("--- {old_name}\n+++ {path}\n");
    let mut next = 0;
    while next < changed.len() {
        let start = changed[next].saturating_sub(3);
        let mut end = changed[next] + 1;
        // Changes closer than two contexts share a hunk.
        while next + 1 < changed.len() && changed[next + 1] - end <= 6 {
            next += 1;
            end = changed[next] + 1;
        }
        next += 1;
        let end = (end + 3).min(lines.len());
        let count =
            |skip: char, range: &[(char, &str)]| range.iter().filter(|line| line.0 != skip).count();
        let old_count = count('+', &lines[start..end]);
        let new_count = count('-', &lines[start..end]);
        let old_start = count('+', &lines[..start]) + usize::from(old_count > 0);
        let new_start = count('-', &lines[..start]) + usize::from(new_count > 0);
        patch.push_str(&format!(
            "@@ -{old_start},{old_count} +{new_start},{new_count} @@\n"
        ));
        for (mark, line) in &lines[start..end] {
            patch.push(*mark);
            patch.push_str(line);
            if !line.ends_with('\n') {
                patch.push_str("\n\\ No newline at end of file\n");
            }
        }
    }
    if changed.is_empty() {
        return None;
    }
    Some(if old.is_none() {
        let quoted = |side: &str| json!(format!("{side}/{path}")).to_string();
        format!(
            "diff --git {} {}\nnew file mode 100644\n{patch}",
            quoted("a"),
            quoted("b")
        )
    } else {
        patch
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_the_patch_of_a_snippet_and_of_a_new_file() {
        assert_eq!(
            file_patch("a.txt", Some("one\ntwo\nthree\n"), "one\n2\nthree\n").as_deref(),
            Some("--- a.txt\n+++ a.txt\n@@ -1,3 +1,3 @@\n one\n-two\n+2\n three\n")
        );
        assert_eq!(
            file_patch("b.txt", None, "new").as_deref(),
            Some(
                "diff --git \"a/b.txt\" \"b/b.txt\"\nnew file mode 100644\n--- /dev/null\n+++ b.txt\n@@ -0,0 +1,1 @@\n+new\n\\ No newline at end of file\n"
            )
        );
    }
}
