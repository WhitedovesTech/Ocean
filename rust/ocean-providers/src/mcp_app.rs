//! Claude's side of MCP Apps: how it names tools, which of its permission rules
//! cover an app's calls, and the shapes an app is given. Ports the Claude parts
//! of Node's `ClaudeAdapter` and `@ocean/shared/mcpApp`.

use serde_json::{Map, Value, json};

/// A name as Claude writes it in `mcp__<server>__<tool>`.
fn name_part(name: &str) -> String {
    name.encode_utf16()
        .map(|unit| match u8::try_from(unit) {
            Ok(byte) if byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-' => {
                char::from(byte)
            }
            _ => '_',
        })
        .collect()
}

/// `mcp__<server>__`; `claude.ai ` connector names also collapse their `_`.
fn tool_prefix(server: &str) -> String {
    let mut part = name_part(server);
    if server.starts_with("claude.ai ") {
        part = part
            .split('_')
            .filter(|piece| !piece.is_empty())
            .collect::<Vec<_>>()
            .join("_");
    }
    format!("mcp__{part}__")
}

/// Claude's name for a server's tool.
pub fn claude_tool_name(server: &str, tool: &str) -> String {
    format!("{}{}", tool_prefix(server), name_part(tool))
}

/// Claude routes `mcp__a__b__tool` to server `a` even when `a__b` is connected,
/// so either prefix is ambiguous.
pub(crate) fn overlaps(statuses: &[Value], server: &str) -> bool {
    let prefix = tool_prefix(server);
    statuses
        .iter()
        .filter_map(|status| status["name"].as_str())
        .filter(|name| *name != server)
        .any(|name| {
            let other = tool_prefix(name);
            other.starts_with(&prefix) || prefix.starts_with(&other)
        })
}

pub(crate) fn tools_of<'a>(statuses: &'a [Value], server: &str) -> &'a [Value] {
    statuses
        .iter()
        .find(|status| status["name"] == server)
        .and_then(|status| status["tools"].as_array())
        .map_or(&[], Vec::as_slice)
}

/// The one connected server tool Claude's `name` means, if it is unambiguous.
pub(crate) fn find_tool<'a>(statuses: &'a [Value], name: &str) -> Option<(&'a str, &'a Value)> {
    let mut matches = statuses
        .iter()
        .filter(|status| status["status"] == "connected")
        .filter_map(|status| Some((status["name"].as_str()?, status["tools"].as_array()?)))
        .flat_map(|(server, tools)| {
            tools
                .iter()
                .filter(move |tool| {
                    tool["name"]
                        .as_str()
                        .is_some_and(|tool| claude_tool_name(server, tool) == name)
                })
                .map(move |tool| (server, tool))
        });
    let found = matches.next()?;
    (matches.next().is_none() && !overlaps(statuses, found.0)).then_some(found)
}

/// The `ui://` document a tool's `_meta` names.
pub(crate) fn resource_uri(meta: &Value) -> Option<&str> {
    let named = &meta["ui"]["resourceUri"];
    let uri = if named.is_null() {
        &meta["ui/resourceUri"]
    } else {
        named
    };
    uri.as_str()
        .filter(|uri| uri.encode_utf16().count() <= 4096 && uri.starts_with("ui://"))
}

/// Broader than Claude's own matcher, which also matches server aliases: any
/// `mcp__` rule or wildcard may cover any MCP tool. A false match only refuses
/// an app's call, or asks first.
pub(crate) fn rules_may_cover(rules: &[Value], behaviors: &[&str]) -> bool {
    rules.iter().any(|entry| {
        let rule = entry["rule"].as_str().unwrap_or_default();
        let name = rule.split('(').next().unwrap_or(rule);
        entry["behavior"]
            .as_str()
            .is_some_and(|behavior| behaviors.contains(&behavior))
            && entry["notInEffect"] != true
            && (name.starts_with("mcp__") || name.contains('*'))
    })
}

/// A status tool as MCP names it. An app's calls skip Claude's permission
/// check, so `readOnlyHint`, which skips Ocean's prompt, needs readable rules
/// (`None` when not) with no ask or deny rule that may cover the tool.
pub(crate) fn tool_for_apps(tool: &Value, rules: Option<&[Value]>) -> Value {
    let annotations = &tool["annotations"];
    let trusted = annotations["readOnly"] != true
        || rules.is_some_and(|rules| !rules_may_cover(rules, &["ask", "deny"]));
    let mut hints = Map::new();
    for (from, to) in [
        ("readOnly", "readOnlyHint"),
        ("destructive", "destructiveHint"),
        ("openWorld", "openWorldHint"),
    ] {
        if let Some(value) = annotations.get(from)
            && (from != "readOnly" || trusted)
        {
            hints.insert(to.into(), value.clone());
        }
    }
    let mut shaped = json!({ "name": tool["name"] });
    if let Some(description) = tool.get("description") {
        shaped["description"] = description.clone();
    }
    // Claude reports no input schemas, and apps require one.
    shaped["inputSchema"] = json!({ "type": "object" });
    if let Some(meta) = tool.get("_meta") {
        shaped["_meta"] = meta.clone();
    }
    shaped["annotations"] = Value::Object(hints);
    shaped
}

/// A model turn's MCP result flattens text `content` to a string; an app is
/// given MCP's `CallToolResult`.
pub(crate) fn call_result(value: &Value) -> Value {
    let record = value.as_object();
    let content = record.map_or(Some(value), |record| record.get("content"));
    let content = match content {
        Some(Value::String(text)) => json!([{ "type": "text", "text": text }]),
        Some(Value::Array(blocks)) => Value::Array(blocks.clone()),
        _ => json!([]),
    };
    let mut result = json!({ "content": content });
    if let Some(record) = record {
        if let Some(structured) = record.get("structuredContent") {
            result["structuredContent"] = structured.clone();
        }
        if record.get("isError") == Some(&Value::Bool(true)) {
            result["isError"] = json!(true);
        }
        if let Some(meta) = record.get("_meta") {
            result["_meta"] = meta.clone();
        }
    }
    result
}

fn has_image(value: &Value) -> bool {
    let blocks = value
        .as_array()
        .or_else(|| value["content"].as_array())
        .map_or(std::slice::from_ref(value), Vec::as_slice);
    blocks.iter().any(|block| block["type"] == "image")
}

/// The app's copy of a captured call's result, from Claude's `tool_use_result`
/// and the block's content.
pub(crate) fn claude_result(structured: Option<&Value>, content: Option<&Value>) -> Value {
    let content = content.cloned().unwrap_or(Value::Null);
    let value = match structured.filter(|value| !value.is_null()) {
        Some(structured) if has_image(structured) => structured.clone(),
        Some(structured) => {
            let empty = structured.as_object().is_some_and(Map::is_empty)
                || structured.as_array().is_some_and(Vec::is_empty);
            if empty {
                content
            } else if has_image(&content) {
                json!({ "content": content, "structuredContent": structured })
            } else {
                structured.clone()
            }
        }
        None => content,
    };
    call_result(&value)
}

/// Whether a raw result carries something a client would read as an app, looked
/// for through the envelopes Node's `compactDynamicToolOutput` opens.
pub(crate) fn carries_app(value: &Value) -> bool {
    fn within(value: &Value, depth: u8) -> bool {
        if depth > 8 {
            return false;
        }
        match value {
            Value::String(text) => {
                text.trim_start().starts_with(['{', '['])
                    && serde_json::from_str::<Value>(text)
                        .is_ok_and(|parsed| within(&parsed, depth + 1))
            }
            Value::Array(blocks) => blocks.iter().any(|block| {
                let text = &block["text"];
                within(text.get("text").unwrap_or(text), depth + 1)
            }),
            Value::Object(record) => {
                let nested = ["structuredContent", "content"]
                    .into_iter()
                    .find_map(|key| record.get(key).filter(|value| !value.is_null()));
                match nested {
                    Some(nested) => within(nested, depth + 1),
                    None => record.get("oceanMcpApp").is_some_and(|app| {
                        app["resourceUri"]
                            .as_str()
                            .is_some_and(|uri| uri.starts_with("ui://"))
                            && app["attachmentId"].is_string()
                    }),
                }
            }
            _ => false,
        }
    }
    within(value, 0)
}
