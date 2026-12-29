//! The conversation Claude Code saved for a session, as far as resuming needs
//! it. Node reads it with the SDK's `getSessionMessages`, which also follows
//! message parents; this reads the main conversation lines in file order.

use std::path::{Path, PathBuf};

use serde_json::Value;

use super::env;

/// The session's user and assistant messages; empty when there are none.
pub async fn read(environment: &env::Environment, session_id: &str) -> Vec<Value> {
    // A session id names a file, so it must not name a path.
    if session_id.is_empty()
        || !session_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-')
    {
        return Vec::new();
    }
    let directory = env::lookup(environment, "CLAUDE_CONFIG_DIR")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(&env::home_directory(environment)).join(".claude"));
    let file = format!("{session_id}.jsonl");
    let Ok(mut projects) = tokio::fs::read_dir(directory.join("projects")).await else {
        return Vec::new();
    };
    while let Ok(Some(project)) = projects.next_entry().await {
        if let Ok(contents) = tokio::fs::read_to_string(project.path().join(&file)).await {
            return contents
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .filter(|line| {
                    (line["type"] == "user" || line["type"] == "assistant")
                        && line["isSidechain"] != true
                        && line["isMeta"] != true
                })
                .collect();
        }
    }
    Vec::new()
}

pub fn ends_on_failed_request(messages: &[Value]) -> bool {
    messages.last().is_some_and(|last| {
        last["type"] == "assistant" && last["message"]["model"] == "<synthetic>"
    })
}

fn blocks(message: &Value) -> Vec<Value> {
    match &message["message"]["content"] {
        Value::String(text) => vec![serde_json::json!({ "type": "text", "text": text })],
        Value::Array(blocks) => blocks.clone(),
        _ => Vec::new(),
    }
}

/// `claudeResumeSessionAt`: the message to resume at when the conversation
/// ends in an interrupted request.
pub fn resume_session_at(messages: &[Value]) -> Option<String> {
    let mut end = messages.len();
    let mut tool_interrupted = false;
    while end > 0 {
        let message = &messages[end - 1];
        let blocks = blocks(message);
        if message["type"] != "user" || blocks.is_empty() {
            break;
        }
        let interrupted =
            |block: &Value, text: &str| block["type"] == "text" && block["text"] == text;
        const STOP: &str = "[Request interrupted by user]";
        const STOP_TOOL: &str = "[Request interrupted by user for tool use]";
        if blocks
            .iter()
            .all(|block| interrupted(block, STOP) || interrupted(block, STOP_TOOL))
        {
            tool_interrupted |= blocks.iter().any(|block| block["text"] == STOP_TOOL);
            end -= 1;
            continue;
        }
        let refused = blocks.iter().all(|block| {
            block["type"] == "tool_result"
                && block["is_error"] == true
                && block["content"].as_str().is_some_and(|content| {
                    content.starts_with("The user doesn't want to proceed with this tool use.")
                })
        });
        if tool_interrupted && refused {
            end -= 1;
            continue;
        }
        break;
    }
    if end == messages.len() {
        return None;
    }
    while end > 0 && messages[end - 1]["type"] == "queued_command" {
        end -= 1;
    }
    end.checked_sub(1)
        .and_then(|index| messages[index]["uuid"].as_str().map(String::from))
}
