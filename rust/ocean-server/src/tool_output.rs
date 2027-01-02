//! What a tool row in a list keeps of its output: Node's
//! `compactDynamicToolOutput`, `summarizeDynamicValue` and
//! `commandIndicatesFailure`. The whole row is fetched when it is opened.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};
use unicode_segmentation::UnicodeSegmentation;

const MAX_PARSED_BYTES: usize = 16_384;
/// Thread-read pages can exceed the generic budget before JSON escaping.
const MAX_THREAD_READ_BYTES: usize = 128 * 1024;
const MAX_METADATA_BYTES: usize = 8_192;
const MAX_DYNAMIC_VALUE_BYTES: usize = 16_384;
const MAX_ID_LENGTH: usize = 256;
const MAX_LINK_LENGTH: usize = 2048;
const MAX_ENTRIES: usize = 100;
const MAX_CONTENT_BLOCKS: usize = 32;
const MAX_ENVELOPE_DEPTH: usize = 4;
const MAX_ENVELOPE_NODES: usize = 128;
const SEND_TO_USER_MAX_LENGTH: usize = 4_000;
/// Antigravity's terminal tool prefixes an `acp-mcp-call` result's stdout with
/// timestamps and exit status.
const TERMINAL_OUTPUT_MARKER: &str = "\nCommand output:\n";

fn utf16(text: &str) -> usize {
    text.encode_utf16().count()
}

fn pattern(source: &str) -> Regex {
    Regex::new(source).unwrap_or_else(|error| unreachable!("{error}"))
}

/// The Ocean tools whose output keeps more than the others'.
const THREAD_READ: &str = "ocean_thread_read";
const THREAD_ACTIONS: [&str; 4] = [
    "ocean_thread_send",
    "ocean_thread_send_attachments",
    "ocean_thread_launch",
    "ocean_thread_interrupt",
];

/// Which of those tools a provider's tool name means; providers prefix and
/// suffix the name in different ways.
fn ocean_thread_tool(name: Option<&str>) -> Option<&'static str> {
    static SUFFIX: LazyLock<Regex> =
        LazyLock::new(|| pattern(r"(?i)\s+(?:complete|completed)\s*$"));
    static MCP: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)^mcp__(.+?)__(.+)$"));
    static NAMESPACE: LazyLock<Regex> =
        LazyLock::new(|| pattern(r"(?i)^(?:ocean[-_]direct|ocean)(?:[.:/]|\s*·\s*)(.+)$"));
    static PREFIXED: LazyLock<Regex> =
        LazyLock::new(|| pattern(r"(?i)^(?:mcp[-_]{1,2})?ocean(?:__|[-_.:/ ])(.+)$"));
    let label = SUFFIX.replace(name?, "");
    let label = label.trim();
    let known = |tool: &str| {
        std::iter::once(THREAD_READ)
            .chain(THREAD_ACTIONS)
            .find(|known| *known == tool)
    };
    if let Some(found) = MCP.captures(label) {
        let server = found[1].to_ascii_lowercase();
        return ["ocean", "ocean-direct", "ocean_direct"]
            .contains(&server.as_str())
            .then(|| known(&found[2]))
            .flatten();
    }
    if let Some(found) = NAMESPACE.captures(label) {
        return known(&found[1]);
    }
    if let Some(tool) = known(label) {
        return Some(tool);
    }
    if let Some(tool) = PREFIXED.captures(label).and_then(|found| known(&found[1])) {
        return Some(tool);
    }
    // OpenCode 2 thread prefixes can hold underscores.
    if !label.to_ascii_lowercase().starts_with("ocean-") {
        return None;
    }
    std::iter::once(THREAD_READ)
        .chain(THREAD_ACTIONS)
        .filter(|tool| label.ends_with(&format!("_{tool}")))
        .max_by_key(|tool| tool.len())
}

struct Budget {
    bytes: usize,
    nodes: usize,
    exceeded: bool,
}

#[derive(Default)]
struct Envelope {
    data: Option<Map<String, Value>>,
    failed: bool,
}

/// A result, read through the envelopes providers wrap it in.
fn read_result(value: &Value, budget: &mut Budget, depth: usize) -> Envelope {
    if depth > MAX_ENVELOPE_DEPTH || budget.nodes == 0 {
        budget.exceeded = true;
        return Envelope::default();
    }
    budget.nodes -= 1;
    match value {
        Value::String(text) => {
            if text.len() > budget.bytes {
                budget.exceeded = true;
                return Envelope::default();
            }
            budget.bytes -= text.len();
            let opens = text
                .trim_start_matches(['\t', '\n', '\r', ' '])
                .starts_with(['{', '[', '"']);
            if !opens {
                return Envelope::default();
            }
            serde_json::from_str::<Value>(text).map_or_else(
                |_| Envelope::default(),
                |parsed| read_result(&parsed, budget, depth + 1),
            )
        }
        Value::Array(blocks) => {
            if blocks.len() > MAX_CONTENT_BLOCKS {
                budget.exceeded = true;
                return Envelope::default();
            }
            let mut found = Envelope::default();
            for block in blocks {
                let text = &block["text"];
                let text = if text.is_object() {
                    text.get("text")
                        .filter(|inner| !inner.is_null())
                        .unwrap_or(text)
                } else {
                    text
                };
                let result = read_result(text, budget, depth + 1);
                if found.data.is_none() {
                    found.data = result.data;
                }
                found.failed |= result.failed;
                if budget.exceeded {
                    break;
                }
            }
            found
        }
        Value::Object(record) => {
            let failed = record.get("isError") == Some(&Value::Bool(true))
                || record.get("is_error") == Some(&Value::Bool(true))
                || record.get("_tag") == Some(&json!("OrchestratorMcpFailure"))
                || record.get("error").is_some_and(|error| !error.is_null());
            let present = |key: &str| record.get(key).filter(|value| !value.is_null());
            let content = present("structuredContent")
                .or_else(|| present("content"))
                .cloned()
                .or_else(|| {
                    let terminal = record.get("output")?.as_str()?;
                    let at = terminal.find(TERMINAL_OUTPUT_MARKER)?;
                    Some(json!(terminal[at + TERMINAL_OUTPUT_MARKER.len()..]))
                });
            match content {
                Some(content) => {
                    let nested = read_result(&content, budget, depth + 1);
                    Envelope {
                        failed: failed || nested.failed,
                        ..nested
                    }
                }
                None => Envelope {
                    data: Some(record.clone()),
                    failed,
                },
            }
        }
        _ => Envelope::default(),
    }
}

fn bounded_id(value: Option<&Value>) -> Option<&str> {
    value?
        .as_str()
        .filter(|id| utf16(id) <= MAX_ID_LENGTH && !id.trim().is_empty())
}

fn short_link(value: Option<&Value>) -> Option<&str> {
    value?
        .as_str()
        .filter(|link| utf16(link) <= MAX_LINK_LENGTH)
}

/// Every entry, or none: a partial list would report wrong counts.
fn entries(
    value: Option<&Value>,
    read: impl Fn(&Map<String, Value>) -> Option<Value>,
) -> Option<Value> {
    let list = value?.as_array().filter(|list| list.len() <= MAX_ENTRIES)?;
    list.iter()
        .map(|entry| entry.as_object().and_then(&read))
        .collect::<Option<Vec<_>>>()
        .map(Value::Array)
}

fn html_render(value: Option<&Value>) -> Option<Value> {
    let value = value?;
    let attachment = value["attachmentId"]
        .as_str()
        .filter(|id| !id.is_empty() && utf16(id) <= MAX_ID_LENGTH)?;
    let title = value["title"].as_str()?.trim();
    let height = value["height"].as_f64()?;
    let clamp = |height: f64| (height + 0.5).floor().clamp(80.0, 2000.0) as i64;
    let mut cut = String::new();
    for c in title.chars() {
        if utf16(&cut) + c.len_utf16() > 200 {
            break;
        }
        cut.push(c);
    }
    let mut render = json!({
        "attachmentId": attachment,
        "title": if cut.is_empty() { "HTML" } else { &cut },
        "height": clamp(height),
    });
    if let Some(list) = value["heights"]
        .as_array()
        .filter(|list| !list.is_empty() && list.len() <= 24)
    {
        let measured: Option<Vec<(i64, i64)>> = list
            .iter()
            .map(|entry| {
                let pair = entry.as_array().filter(|pair| pair.len() == 2)?;
                let width = pair[0].as_f64().filter(|width| width.fract() == 0.0)?;
                (1.0..=10_000.0)
                    .contains(&width)
                    .then_some((width as i64, clamp(pair[1].as_f64()?)))
            })
            .collect();
        if let Some(mut measured) = measured {
            measured.sort_by_key(|(width, _)| *width);
            render["heights"] = json!(measured);
        }
    }
    Some(render)
}

fn mcp_app(value: Option<&Value>) -> Option<Value> {
    let value = value?;
    let name = |key: &str| {
        value[key]
            .as_str()
            .map(str::trim)
            .filter(|name| !name.is_empty() && utf16(name) <= MAX_ID_LENGTH)
    };
    let uri = value["resourceUri"]
        .as_str()
        .filter(|uri| utf16(uri) <= 4096 && uri.starts_with("ui://"))?;
    let mut app = json!({
        "attachmentId": name("attachmentId")?,
        "server": name("server")?,
        "tool": name("tool")?,
        "resourceUri": uri,
    });
    if let Some(csp) = crate::mcp_apps::read_csp(&value["csp"]) {
        app["csp"] = csp;
    }
    if let Some(permissions) = crate::mcp_apps::read_permissions(&value["permissions"]) {
        app["permissions"] = permissions;
    }
    if let Some(border) = value["prefersBorder"].as_bool() {
        app["prefersBorder"] = json!(border);
    }
    Some(app)
}

/// The fields clients, summaries and attachment retention read of a tool's
/// output; `None` when it holds none.
pub(crate) fn compact(value: &Value, tool_name: Option<&str>) -> Option<Value> {
    let tool = ocean_thread_tool(tool_name);
    let reads_thread = tool == Some(THREAD_READ);
    let mut budget = Budget {
        bytes: if reads_thread {
            MAX_THREAD_READ_BYTES
        } else {
            MAX_PARSED_BYTES
        },
        nodes: MAX_ENVELOPE_NODES,
        exceeded: false,
    };
    let result = read_result(value, &mut budget, 0);
    let mut output = Map::new();
    if result.failed {
        output.insert("isError".into(), json!(true));
    }
    if let Some(data) = result.data.filter(|_| !budget.exceeded) {
        for key in ["threadId", "messageId", "taskId", "scheduledTaskId"] {
            if let Some(id) = bounded_id(data.get(key)) {
                output.insert(key.into(), json!(id));
            }
        }
        if tool.is_some_and(|tool| THREAD_ACTIONS.contains(&tool))
            && let Some(link) = short_link(data.get("link"))
        {
            output.insert("link".into(), json!(link));
        }
        if data.get("status") == Some(&json!("rolled_back")) {
            output.insert("status".into(), json!("rolled_back"));
        }
        for key in ["linkedCount", "unlinkedCount"] {
            let safe = data.get(key).filter(|count| {
                count.as_f64().is_some_and(|count| {
                    count.fract() == 0.0 && count.abs() <= 9_007_199_254_740_991.0
                })
            });
            if let Some(count) = safe {
                output.insert(key.into(), count.clone());
            }
        }
        if let Some(created @ Value::Bool(_)) = data.get("created") {
            output.insert("created".into(), created.clone());
        }
        if let Some(state @ ("open" | "closed" | "merged")) =
            data.get("state").and_then(Value::as_str)
        {
            output.insert("state".into(), json!(state));
        }
        let guides = entries(data.get("guides"), |entry| {
            let outcome = entry.get("outcome")?.as_str()?;
            ["started", "running", "failed"]
                .contains(&outcome)
                .then(|| json!({ "outcome": outcome }))
        });
        if let Some(guides) = guides {
            output.insert("guides".into(), guides);
        }
        let checks = entries(data.get("checks"), |entry| {
            let rerun = entry.get("rerun")?.as_bool()?;
            Some(json!({ "rerun": rerun }))
        });
        if let Some(checks) = checks {
            output.insert("checks".into(), checks);
        }
        if let Some(sent) = data.get("sentMessage").and_then(Value::as_str)
            && !sent.trim().is_empty()
            && utf16(sent) <= SEND_TO_USER_MAX_LENGTH
        {
            output.insert("sentMessage".into(), json!(sent));
        }
        if let Some(render) = html_render(data.get("htmlRender")) {
            output.insert("htmlRender".into(), render);
        }
        if let Some(app) = mcp_app(data.get("oceanMcpApp")) {
            output.insert("oceanMcpApp".into(), app);
        }
        let thread = data.get("thread").filter(|thread| thread.is_object());
        if let Some(id) = bounded_id(thread.and_then(|thread| thread.get("threadId"))) {
            let mut shown = json!({ "threadId": id });
            if let Some(thread) = thread.filter(|_| reads_thread && !result.failed) {
                if let Some(title) = thread["title"].as_str().map(str::trim)
                    && !title.is_empty()
                    && utf16(title) <= 1024
                {
                    shown["title"] = json!(title);
                }
                if let Some(link) = short_link(thread.get("link")) {
                    shown["link"] = json!(link);
                }
            }
            output.insert("thread".into(), shown);
        }
        if let Some(Value::Array(threads)) = data.get("threads") {
            let listed: Option<Vec<Value>> = threads
                .iter()
                .take(MAX_ENTRIES + 1)
                .map(|entry| {
                    let entry = entry.as_object()?;
                    let id = bounded_id(entry.get("threadId"));
                    let rolled_back = entry.get("status") == Some(&json!("rolled_back"));
                    if id.is_none() && !rolled_back {
                        return None;
                    }
                    let mut shown = Map::new();
                    if let Some(id) = id {
                        shown.insert("threadId".into(), json!(id));
                    }
                    if rolled_back {
                        shown.insert("status".into(), json!("rolled_back"));
                    }
                    Some(Value::Object(shown))
                })
                .collect();
            match listed.filter(|_| threads.len() <= MAX_ENTRIES) {
                Some(listed) => {
                    output.insert("threads".into(), Value::Array(listed));
                }
                // A partial batch would report a false count of new threads.
                None => {
                    output.remove("threadId");
                    output.remove("status");
                }
            }
        }
    }
    shrink(&mut output, reads_thread);
    (!output.is_empty()).then_some(Value::Object(output))
}

/// Drops what can be fetched with the row when the metadata is too large.
fn shrink(output: &mut Map<String, Value>, reads_thread: bool) {
    let oversized = |output: &Map<String, Value>| {
        serde_json::to_string(output).is_ok_and(|text| text.len() > MAX_METADATA_BYTES)
    };
    if !oversized(output) {
        return;
    }
    for key in ["threads", "threadId", "link", "status", "guides", "checks"] {
        output.shift_remove(key);
    }
    if oversized(output)
        && let Some(app) = output.get_mut("oceanMcpApp").and_then(Value::as_object_mut)
    {
        app.shift_remove("csp");
    }
    if oversized(output) {
        output.shift_remove("oceanMcpApp");
    }
    if reads_thread
        && oversized(output)
        && let Some(thread) = output.get_mut("thread")
    {
        *thread = json!({ "threadId": thread["threadId"] });
    }
}

/// Whether a list row without this value has something left to fetch.
pub(crate) fn has_value(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::String(text) => !text.trim().is_empty(),
        Value::Array(list) => !list.is_empty(),
        Value::Object(record) => !record.is_empty(),
        _ => true,
    }
}

/// A large input as its first line.
pub(crate) fn summarize(value: &Value) -> Option<Value> {
    let serialized = match value {
        Value::String(text) if utf16(text) > MAX_DYNAMIC_VALUE_BYTES => text.clone(),
        _ => {
            let json = serde_json::to_string(value).ok()?;
            if json.len() <= MAX_DYNAMIC_VALUE_BYTES {
                return None;
            }
            value.as_str().map_or(json, str::to_string)
        }
    };
    let start = serialized.find(|c: char| !c.is_whitespace());
    let mut first = if start.is_none() {
        "Large tool output".to_string()
    } else {
        String::new()
    };
    let mut length = utf16(&first);
    let mut space = false;
    for c in serialized[start.unwrap_or(serialized.len())..].chars() {
        if c == '\n' {
            break;
        }
        if c.is_whitespace() {
            space = true;
            continue;
        }
        if space {
            first.push(' ');
            length += 1;
        }
        first.push(c);
        length += c.len_utf16();
        space = false;
        if length > 160 {
            break;
        }
    }
    if length > 160 {
        let mut cut = String::new();
        let mut kept = 0;
        for grapheme in first.graphemes(true) {
            kept += utf16(grapheme);
            if kept > 159 {
                break;
            }
            cut.push_str(grapheme);
        }
        first = format!("{}…", cut.trim_end());
    }
    Some(json!({ "summary": first, "truncated": true }))
}

/// Providers can report a command completed whose output says it failed.
fn output_indicates_failure(text: &str) -> bool {
    static HINT: LazyLock<Regex> = LazyLock::new(|| {
        pattern(
            r"(?i)enoent|no such|no files found|not found|commandnotfound|not recognized|cannot (?:find path|be found)|exit",
        )
    });
    static SIGNS: LazyLock<Regex> = LazyLock::new(|| {
        pattern(
            r"(?i)file not found|no files found|enoent|no such file|commandnotfoundexception|command not found|is not recognized as the name of a cmdlet|a parameter cannot be found that matches parameter name|exit(?:ed)? with exit code\s+[1-9]\d*|exit code\s*[:\s]\s*[1-9]\d*\b",
        )
    });
    static EXITED: LazyLock<Regex> = LazyLock::new(|| {
        pattern(
            r"(?im)^[ \t]*(?:(?:command|process)[ \t]+)?exit(?:ed)? with code[ \t]+[1-9]\d*\.?[ \t]*\r?$",
        )
    });
    if !HINT.is_match(text) {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    SIGNS.is_match(text)
        || EXITED.is_match(text)
        || (lower.contains("cannot find path") && lower.contains("because it does not exist"))
        || (lower.contains("is not recognized") && lower.contains("the term '"))
}

/// A reported exit code outranks text in the output.
pub(crate) fn command_failed(item: &Value) -> bool {
    if let Some(code) = item["exitCode"].as_f64() {
        return code != 0.0;
    }
    if item["outputIndicatesFailure"] == true {
        return true;
    }
    let output = item["output"].as_str().unwrap_or_default();
    // Exit markers print last, so the tail is read as well as the head.
    let mut head = output.len().min(32_768);
    while !output.is_char_boundary(head) {
        head -= 1;
    }
    let mut tail = output.len().saturating_sub(32_768);
    while !output.is_char_boundary(tail) {
        tail += 1;
    }
    output_indicates_failure(&output[..head])
        || (output.len() > 32_768 && output_indicates_failure(&output[tail..]))
}
