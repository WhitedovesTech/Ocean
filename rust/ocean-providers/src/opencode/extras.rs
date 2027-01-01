//! OpenCode 2 native goals and Code Mode `html_render` / `send_to_user` recovery.

use serde::{Deserialize, Serialize};
use std::sync::Arc;

use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeGoal {
    pub objective: String,
    pub status: String,
    pub rounds: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Decodes `rpc.opencode.goal.changed`'s `goal` field (`null` clears the goal).
pub fn decode_native_goal(value: &Value) -> Result<Option<NativeGoal>, &'static str> {
    if value.is_null() {
        return Ok(None);
    }
    let obj = value.as_object().ok_or("goal must be an object or null")?;
    let objective = obj
        .get("objective")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or("goal missing objective")?
        .to_string();
    let status = obj
        .get("status")
        .and_then(Value::as_str)
        .filter(|s| matches!(*s, "active" | "paused" | "complete"))
        .ok_or("invalid goal status")?
        .to_string();
    let rounds = obj
        .get("rounds")
        .and_then(Value::as_u64)
        .ok_or("invalid goal rounds")?;
    let reason = obj.get("reason").and_then(Value::as_str).map(String::from);
    Ok(Some(NativeGoal {
        objective,
        status,
        rounds,
        reason,
    }))
}

/// The calls of one Ocean tool a finished Code Mode script reports, each with
/// its place among them. Their results are not reported.
pub fn extract_code_mode_calls(
    metadata: &Value,
    server_name: &str,
    tool_name: &str,
) -> Vec<(usize, Value)> {
    let qualified = format!("{server_name}.{tool_name}");
    let Some(calls) = metadata.get("toolCalls").and_then(Value::as_array) else {
        return Vec::new();
    };
    calls
        .iter()
        .enumerate()
        .filter(|(_, call)| call["tool"] == qualified.as_str() && call["status"] == "completed")
        .filter(|(_, call)| call["input"].is_object())
        .map(|(index, call)| (index, call["input"].clone()))
        .collect()
}

/// Takes the result Ocean kept of one of its own tools: thread, tool, input.
type TakeResult = dyn Fn(&str, &str, &Value) -> Option<Value> + Send + Sync;

#[derive(Clone, Default)]
pub struct ToolResults(Option<Arc<TakeResult>>);

impl ToolResults {
    pub fn new(take: impl Fn(&str, &str, &Value) -> Option<Value> + Send + Sync + 'static) -> Self {
        Self(Some(Arc::new(take)))
    }

    pub fn take(&self, thread_id: &str, tool: &str, input: &Value) -> Option<Value> {
        self.0
            .as_ref()
            .and_then(|take| take(thread_id, tool, input))
    }
}

impl std::fmt::Debug for ToolResults {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ToolResults")
    }
}

const MAX_UNWRAP: usize = 4;

/// A script that returns what it sent would show it twice. Gives `None` when
/// the text holds none of it, `Some(None)` when nothing else is left.
pub fn strip_sent_text(text: &str, sent: &[String], depth: usize) -> Option<Option<String>> {
    if depth >= MAX_UNWRAP || !text.trim_start().starts_with(['{', '[', '"']) {
        return None;
    }
    let parsed: Value = serde_json::from_str(text.trim()).ok()?;
    if let Value::String(inner) = &parsed {
        let inner = strip_sent_text(inner, sent, depth + 1)?;
        return Some(inner.map(|text| Value::String(text).to_string()));
    }
    let stripped = strip_sent_value(&parsed, sent, depth + 1);
    (stripped.as_ref() != Some(&parsed)).then(|| stripped.map(|value| value.to_string()))
}

fn strip_sent_value(value: &Value, sent: &[String], depth: usize) -> Option<Value> {
    match value {
        Value::Array(entries) => {
            let next: Vec<Value> = entries
                .iter()
                .filter_map(|entry| strip_sent_value(entry, sent, depth))
                .collect();
            (next == *entries || !next.is_empty()).then_some(Value::Array(next))
        }
        Value::Object(record)
            if record.get("type") == Some(&Value::from("text")) && value["text"].is_string() =>
        {
            match strip_sent_text(value["text"].as_str().unwrap_or_default(), sent, depth) {
                None => Some(value.clone()),
                Some(text) => {
                    let alone = record.keys().all(|key| key == "type" || key == "text");
                    if text.is_none() && alone {
                        return None;
                    }
                    let mut next = value.clone();
                    next["text"] = Value::String(text.unwrap_or_default());
                    Some(next)
                }
            }
        }
        Value::Object(record) => {
            let mut next = serde_json::Map::new();
            let mut changed = false;
            for (key, entry) in record {
                if key == "sentMessage"
                    && entry
                        .as_str()
                        .is_some_and(|text| sent.iter().any(|s| s == text))
                {
                    changed = true;
                    continue;
                }
                // These hold results as JSON text too, which the client reads.
                let envelope = matches!(key.as_str(), "structuredContent" | "result" | "content");
                let stripped = match entry.as_str() {
                    Some(text) if envelope => match strip_sent_text(text, sent, depth + 1) {
                        Some(text) => text.map(Value::String),
                        None => Some(entry.clone()),
                    },
                    _ if envelope => strip_sent_value(entry, sent, depth),
                    _ => Some(entry.clone()),
                };
                changed |= stripped.as_ref() != Some(entry);
                if let Some(stripped) = stripped {
                    next.insert(key.clone(), stripped);
                }
            }
            if !changed {
                return Some(value.clone());
            }
            (!next.is_empty()).then_some(Value::Object(next))
        }
        _ => Some(value.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn decodes_native_goals_and_code_mode_calls() {
        assert_eq!(decode_native_goal(&Value::Null), Ok(None));
        let g = decode_native_goal(&json!({
            "objective": "Ship parity",
            "status": "active",
            "rounds": 2,
            "reason": "in progress"
        }));
        assert_eq!(g.ok().flatten().map(|x| x.rounds), Some(2));
        assert!(
            decode_native_goal(&json!({ "objective": "", "status": "active", "rounds": 0 }))
                .is_err()
        );

        let meta = json!({
            "toolCalls": [
                { "tool": "ocean-abc.html_render", "status": "completed", "input": { "title": "Chart" } },
                { "name": "other_tool", "input": {} },
                { "tool": "ocean-abc.send_to_user", "status": "completed", "input": { "text": "hi" } }
            ]
        });
        assert_eq!(
            extract_code_mode_calls(&meta, "ocean-abc", "html_render").len(),
            1
        );
        assert_eq!(
            extract_code_mode_calls(&meta, "ocean-abc", "send_to_user").len(),
            1
        );
    }
}
