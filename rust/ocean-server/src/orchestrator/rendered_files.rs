//! The files tools stored for a thread, named inside their results:
//! `threadHtmlRenderAttachmentIds` and `toolOutput.ts`.

use serde_json::Value;

use crate::{attachment_writes::thread_segment, attachments::file_extension};

const MAX_PARSED_BYTES: usize = 16_384;
const MAX_BLOCKS: usize = 32;
const MAX_DEPTH: usize = 4;
const MAX_NODES: usize = 128;
const COMMAND_OUTPUT: &str = "\nCommand output:\n";

#[derive(Default)]
struct Read {
    data: Option<Value>,
    failed: bool,
}

struct Budget {
    bytes: usize,
    nodes: usize,
    exceeded: bool,
}

/// `readResult`: what a tool answered, out of whatever its provider wrapped it in.
fn read(value: &Value, budget: &mut Budget, depth: usize) -> Read {
    if depth > MAX_DEPTH || budget.nodes == 0 {
        budget.exceeded = true;
        return Read::default();
    }
    budget.nodes -= 1;
    match value {
        Value::String(text) => {
            if text.len() > budget.bytes {
                budget.exceeded = true;
                return Read::default();
            }
            budget.bytes -= text.len();
            if !text
                .trim_start_matches(['\t', '\n', '\r', ' '])
                .starts_with(['{', '[', '"'])
            {
                return Read::default();
            }
            serde_json::from_str(text).map_or_else(
                |_| Read::default(),
                |parsed| read(&parsed, budget, depth + 1),
            )
        }
        Value::Array(blocks) => {
            if blocks.len() > MAX_BLOCKS {
                budget.exceeded = true;
                return Read::default();
            }
            let mut found = Read::default();
            for block in blocks {
                let text = &block["text"];
                let text = if text.is_object() && !text["text"].is_null() {
                    &text["text"]
                } else {
                    text
                };
                let result = read(text, budget, depth + 1);
                found.data = found.data.or(result.data);
                found.failed |= result.failed;
                if budget.exceeded {
                    break;
                }
            }
            found
        }
        Value::Object(record) => {
            let failed = value["isError"] == true
                || value["is_error"] == true
                || value["_tag"] == "OrchestratorMcpFailure"
                || !value["error"].is_null();
            let terminal = value["output"]
                .as_str()
                .and_then(|text| text.split_once(COMMAND_OUTPUT))
                .map(|(_, rest)| Value::String(rest.to_string()));
            let content = record
                .get("structuredContent")
                .filter(|content| !content.is_null())
                .or_else(|| record.get("content").filter(|content| !content.is_null()))
                .or(terminal.as_ref());
            match content {
                Some(content) => {
                    let nested = read(content, budget, depth + 1);
                    Read {
                        failed: failed || nested.failed,
                        ..nested
                    }
                }
                None => Read {
                    data: Some(value.clone()),
                    failed,
                },
            }
        }
        _ => Read::default(),
    }
}

fn result_of(output: &Value) -> (Value, bool, bool) {
    let mut budget = Budget {
        bytes: MAX_PARSED_BYTES,
        nodes: MAX_NODES,
        exceeded: false,
    };
    let result = read(output, &mut budget, 0);
    let data = result.data.filter(|_| !budget.exceeded);
    (data.unwrap_or(Value::Null), result.failed, budget.exceeded)
}

/// Whether the tool name a provider reports is Ocean's `tool`.
fn is_ocean_tool(name: &str, tool: &str) -> bool {
    let trimmed = name.trim_end();
    let label = ["complete", "completed"]
        .iter()
        .find_map(|word| {
            let at = trimmed.len().checked_sub(word.len())?;
            let tail = trimmed.get(at..)?;
            let head = trimmed.get(..at)?;
            (tail.eq_ignore_ascii_case(word) && head.ends_with(char::is_whitespace)).then_some(head)
        })
        .unwrap_or(trimmed)
        .trim();
    let lower = label.to_ascii_lowercase();
    let server = |name: &str| matches!(name, "ocean" | "ocean-direct" | "ocean_direct");
    if let Some(rest) = lower.strip_prefix("mcp__")
        && let Some((found, _)) = rest.split_once("__")
        && !found.is_empty()
    {
        return server(found) && label.get("mcp__".len() + found.len() + 2..) == Some(tool);
    }
    for name in ["ocean-direct", "ocean_direct", "ocean"] {
        if lower.starts_with(name) {
            let rest = &label[name.len()..];
            let after = rest
                .strip_prefix(['.', ':', '/'])
                .or_else(|| rest.trim_start().strip_prefix('·').map(str::trim_start));
            if let Some(after) = after {
                return after == tool;
            }
        }
    }
    if label == tool {
        return true;
    }
    let unprefixed = lower
        .strip_prefix("mcp")
        .and_then(|rest| rest.strip_prefix(['-', '_']))
        .map_or(lower.as_str(), |rest| {
            rest.strip_prefix(['-', '_']).unwrap_or(rest)
        });
    if let Some(rest) = unprefixed.strip_prefix("ocean") {
        let after = rest
            .strip_prefix("__")
            .or_else(|| rest.strip_prefix(['-', '_', '.', ':', '/', ' ']));
        if after.is_some_and(|after| label.get(label.len() - after.len()..) == Some(tool)) {
            return true;
        }
    }
    lower.starts_with("ocean-")
        && label
            .strip_suffix(tool)
            .is_some_and(|head| head.ends_with('_'))
}

/// `claudeMcpToolName`.
fn claude_tool_name(server: &str, tool: &str) -> String {
    let part = |name: &str| -> String {
        name.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect()
    };
    let mut prefix = part(server);
    // Claude collapses and trims `_` in the names of its own connectors.
    if server.starts_with("claude.ai ") {
        prefix = prefix
            .split('_')
            .filter(|piece| !piece.is_empty())
            .collect::<Vec<_>>()
            .join("_");
    }
    format!("mcp__{prefix}__{}", part(tool))
}

fn text_within(value: &Value, limit: usize) -> Option<&str> {
    value
        .as_str()
        .filter(|text| !text.trim().is_empty() && text.encode_utf16().count() <= limit)
}

/// The page, app or recording a tool's row stored.
fn stored_file(item: &Value) -> Option<String> {
    let name = item["toolName"].as_str()?;
    let output = &item["output"];
    let (data, failed, exceeded) = result_of(output);
    if (name == "execute" || is_ocean_tool(name, "html_render")) && !failed {
        let page = &data["htmlRender"];
        if let Some(id) = page["attachmentId"]
            .as_str()
            .filter(|id| !id.is_empty() && id.encode_utf16().count() <= 256)
            && page["title"].is_string()
            && page["height"].is_number()
        {
            return Some(id.to_string());
        }
    }
    if name.contains('.') || name.starts_with("mcp__") {
        let app = &data["oceanMcpApp"];
        if let (Some(id), Some(server), Some(tool), Some(_)) = (
            text_within(&app["attachmentId"], 256),
            text_within(&app["server"], 256),
            text_within(&app["tool"], 256),
            app["resourceUri"]
                .as_str()
                .filter(|uri| uri.encode_utf16().count() <= 4096 && uri.starts_with("ui://")),
        ) && (name == format!("{server}.{tool}") || name == claude_tool_name(server, tool))
        {
            return Some(id.to_string());
        }
    }
    if is_ocean_tool(name, "preview_recording_stop") && !failed && !exceeded {
        return text_within(&data["id"], 256).map(str::to_string);
    }
    None
}

/// The thread segment an attachment id was made for.
fn segment_of(id: &str) -> Option<String> {
    if id.contains(['/', '\\', '.']) {
        return None;
    }
    let stem = match file_extension(id) {
        Some(extension) => id.get(..id.len() - extension.len() - 1)?,
        None => id,
    };
    // `-` and a UUID.
    let segment = stem.get(..stem.len().checked_sub(37)?)?;
    let uuid = stem.get(segment.len() + 1..)?;
    let shaped = uuid.bytes().enumerate().all(|(at, byte)| match at {
        8 | 13 | 18 | 23 => byte == b'-',
        _ => byte.is_ascii_hexdigit(),
    });
    (shaped && !segment.is_empty()).then(|| segment.to_ascii_lowercase())
}

/// The file `item` stored, when it was made for this thread.
pub(super) fn of_item(thread_id: &str, item: &Value) -> Option<String> {
    let segment = thread_segment(thread_id)?;
    stored_file(item).filter(|id| segment_of(id).as_deref() == Some(segment.as_str()))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const ID: &str = "thread-a-11111111-2222-3333-4444-555555555555";

    // Deleting a thread deletes what this finds, so another thread's page and a
    // tool that only looks alike must not be found.
    #[test]
    fn finds_only_this_threads_stored_files() {
        let page = json!({ "htmlRender": { "attachmentId": format!("{ID}-html"), "title": "p", "height": 1 } });
        let row = |name: &str, output: Value| json!({ "toolName": name, "output": output });
        let wrapped = json!({ "content": [{ "type": "text", "text": page.to_string() }] });
        for (name, output) in [
            ("ocean.html_render", page.clone()),
            ("mcp__ocean__html_render", wrapped),
            ("execute", page.clone()),
        ] {
            assert_eq!(
                of_item("thread:a", &row(name, output)),
                Some(format!("{ID}-html")),
                "{name}"
            );
        }
        assert_eq!(of_item("thread:b", &row("execute", page.clone())), None);
        assert_eq!(
            of_item("thread:a", &row("mcp__other__html_render", page.clone())),
            None
        );
        let failed = json!({ "isError": true, "structuredContent": page });
        assert_eq!(of_item("thread:a", &row("html_render", failed)), None);
        let app = json!({ "oceanMcpApp": { "attachmentId": format!("{ID}-json"), "server": "s", "tool": "t", "resourceUri": "ui://x" } });
        assert_eq!(
            of_item("thread:a", &row("s.t", app.clone())),
            Some(format!("{ID}-json"))
        );
        assert_eq!(of_item("thread:a", &row("s.other", app)), None);
    }
}
