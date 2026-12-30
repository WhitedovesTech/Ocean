//! The conversation Claude Code saved for a session, as far as resuming needs
//! it. Node reads it with the SDK's `getSessionMessages`, which also follows
//! message parents; this reads the main conversation lines in file order.

use std::{
    io::SeekFrom,
    path::{Path, PathBuf},
};

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use super::env;

/// Only trailing messages are inspected on resume, so cap the read window.
const MAX_HISTORY_BYTES: u64 = 8 * 1024 * 1024;

async fn read_tail(path: &Path) -> Option<String> {
    let mut file = tokio::fs::File::open(path).await.ok()?;
    let len = file.metadata().await.ok()?.len();
    let truncated = len > MAX_HISTORY_BYTES;
    if truncated {
        file.seek(SeekFrom::Start(len - MAX_HISTORY_BYTES))
            .await
            .ok()?;
    }
    let mut bytes = Vec::new();
    file.take(MAX_HISTORY_BYTES)
        .read_to_end(&mut bytes)
        .await
        .ok()?;
    let start = if truncated {
        bytes
            .iter()
            .position(|b| *b == b'\n')
            .map_or(bytes.len(), |pos| pos + 1)
    } else {
        0
    };
    Some(String::from_utf8_lossy(&bytes[start..]).into_owned())
}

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
        if let Some(contents) = read_tail(&project.path().join(&file)).await {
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

/// Claude's own report on an inherited background task, written into a compaction copy on resume.
/// Its "This conversation is a copy" notice has `isMeta: true` and no `promptSource`.
#[allow(dead_code)] // Ready for the background-compaction copy cleanup caller once ported to Rust.
pub fn is_compaction_task_notification_entry(entry: &Value) -> bool {
    let prompt_source_ok = entry["promptSource"] == "system"
        || (entry.get("promptSource").is_none() && entry["isMeta"] == true);
    entry["type"] == "user"
        && entry["origin"]["kind"] == "task-notification"
        && prompt_source_ok
        && entry["queueTranscriptOnly"] == true
        && entry["message"]["content"]
            .as_str()
            .is_some_and(|text| text.starts_with("<task-notification>"))
}

/// Whether a background compaction copy holds no real turn after the fork point.
#[allow(dead_code)] // Ready for the background-compaction copy cleanup caller once ported to Rust.
pub fn is_unused_compaction_copy(entries: &[Value], source_uuid: &str) -> bool {
    let fork_at = entries
        .iter()
        .position(|entry| entry["forkedFrom"]["messageUuid"] == source_uuid);
    let Some(fork_at) = fork_at else {
        return false;
    };
    entries[fork_at + 1..].iter().all(|entry| {
        matches!(
            entry["type"].as_str(),
            Some("custom-title" | "queue-operation")
        ) || is_compaction_task_notification_entry(entry)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn discards_failed_compaction_copy_with_only_copy_notice() {
        let notice = "<task-notification>\n<task-id>bg</task-id>\n<note>This conversation is a copy. This background work belongs to the original conversation, and its result goes there. Don't wait for it here.</note>\n</task-notification>";
        let entries = vec![
            json!({ "type": "user", "uuid": "c1", "parentUuid": null, "forkedFrom": { "messageUuid": "s1" } }),
            json!({ "type": "custom-title", "customTitle": "compaction", "sessionId": "copy" }),
            json!({ "type": "queue-operation", "operation": "enqueue", "sessionId": "copy", "content": notice }),
            json!({ "type": "queue-operation", "operation": "dequeue", "sessionId": "copy" }),
            json!({
                "type": "user",
                "uuid": "n1",
                "parentUuid": "c1",
                "isSidechain": false,
                "sessionId": "copy",
                "isMeta": true,
                "origin": { "kind": "task-notification" },
                "queueTranscriptOnly": true,
                "rowSource": "harness",
                "message": { "role": "user", "content": notice }
            }),
            json!({ "type": "queue-operation", "operation": "enqueue", "sessionId": "copy", "content": "/compact" }),
            json!({ "type": "queue-operation", "operation": "dequeue", "sessionId": "copy" }),
        ];
        assert!(is_unused_compaction_copy(&entries, "s1"));
        assert!(!is_unused_compaction_copy(
            &[
                entries[0].clone(),
                json!({ "type": "user", "message": { "role": "user", "content": "real reply" } }),
            ],
            "s1"
        ));
    }
}
