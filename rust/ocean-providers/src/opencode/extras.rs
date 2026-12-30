//! OpenCode 2 native goals and Code Mode `html_render` / `send_to_user` recovery.

use serde::{Deserialize, Serialize};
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

/// Extracts nested `html_render` tool invocations from OpenCode Code Mode metadata.
pub fn extract_code_mode_calls(
    metadata: &Value,
    server_name: &str,
    tool_name: &str,
) -> Vec<(usize, Value)> {
    let qualified = format!("{server_name}_{tool_name}");
    let Some(calls) = metadata.get("calls").and_then(Value::as_array) else {
        return Vec::new();
    };
    calls
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| {
            let name = entry
                .get("tool")
                .or_else(|| entry.get("name"))
                .and_then(Value::as_str)?;
            if name == qualified || name == tool_name {
                Some((index, entry.get("input").cloned().unwrap_or(Value::Null)))
            } else {
                None
            }
        })
        .collect()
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
            "calls": [
                { "name": "ocean-abc_html_render", "input": { "title": "Chart" } },
                { "name": "other_tool", "input": {} },
                { "name": "ocean-abc_send_to_user", "input": { "text": "hi" } }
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
