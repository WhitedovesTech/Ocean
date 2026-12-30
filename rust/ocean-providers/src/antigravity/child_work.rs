//! Antigravity forwarded child subagent tool calls, swarm metadata, and
//! edit-location diff helpers matching `AntigravityProtocol.ts`.

use serde_json::Value;

fn is_uuid(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (i, &b) in bytes.iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if b != b'-' {
                return false;
            }
        } else if !b.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

/// `agy acp` forwards concurrent child subagent tool calls onto the root session with
/// `toolCallId = "<childConversationId>:<toolCallId>"`.
pub fn antigravity_child_tool_session_id<'a>(
    tool_call_id: &'a str,
    parent_session_id: &str,
) -> Option<&'a str> {
    let (prefix, suffix) = tool_call_id.split_once(':')?;
    if suffix.trim().is_empty() || prefix == parent_session_id || !is_uuid(prefix) {
        return None;
    }
    Some(prefix)
}

pub fn antigravity_swarm_add_child_session_id(tool_call: &Value) -> Option<String> {
    tool_call
        .get("rawOutput")
        .and_then(|o| o.get("sessionId").or_else(|| o.get("conversationId")))
        .and_then(Value::as_str)
        .filter(|s| is_uuid(s))
        .map(String::from)
}

pub fn antigravity_swarm_add_model(tool_call: &Value) -> Option<String> {
    tool_call
        .get("rawInput")
        .and_then(|i| i.get("model"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(String::from)
}

/// Extracts an edit diff patch when present on an Antigravity tool call.
pub fn antigravity_edit_patch(raw_input: &Value) -> Option<String> {
    raw_input
        .get("diff")
        .or_else(|| raw_input.get("patch"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn detects_forwarded_child_tool_calls_and_swarm_metadata() {
        let child = "12345678-1234-4234-8234-123456789abc";
        let parent = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        assert_eq!(
            antigravity_child_tool_session_id(&format!("{child}:call_1"), parent),
            Some(child)
        );
        assert_eq!(
            antigravity_child_tool_session_id(&format!("{parent}:call_1"), parent),
            None
        );
        assert_eq!(
            antigravity_child_tool_session_id("not-a-uuid:call_1", parent),
            None
        );
        assert_eq!(
            antigravity_swarm_add_child_session_id(
                &json!({ "rawOutput": { "conversationId": child } })
            ),
            Some(child.into())
        );
        assert_eq!(
            antigravity_swarm_add_model(&json!({ "rawInput": { "model": "gemini-fast" } })),
            Some("gemini-fast".into())
        );
    }
}
