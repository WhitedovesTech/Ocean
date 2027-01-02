//! The notes MCP apps leave for the model, as an ACP agent gets them: quoted
//! text ahead of the prompt, once per change.

use std::collections::HashMap;

use serde_json::{Value, json};

/// Note key to the text the session's history holds.
pub(super) type Notes = HashMap<String, String>;

/// The blocks for the entries of `appContext` that differ from `held`, and what
/// is held once they are read. `None` when nothing is new.
pub(super) fn unsent(entries: &Value, held: &Notes) -> Option<(Vec<Value>, Notes)> {
    let mut now = held.clone();
    let mut blocks = Vec::new();
    for entry in entries.as_array().into_iter().flatten() {
        let key = entry["key"].as_str().unwrap_or_default();
        let text = entry["text"].as_str().unwrap_or_default();
        if held.get(key).is_some_and(|sent| sent == text) {
            continue;
        }
        let updated = entry["updatedAt"]
            .as_str()
            .map(|at| format!(" updated_at=\"{at}\""))
            .unwrap_or_default();
        blocks.push(json!({
            "type": "text",
            "text": format!("<external_{key}{updated}>{text}</external_{key}>"),
        }));
        now.insert(key.to_string(), text.to_string());
    }
    (!blocks.is_empty()).then_some((blocks, now))
}

/// `/compact` with nothing else.
pub(super) fn is_bare_compact(message: &Value) -> bool {
    message["text"]
        .as_str()
        .is_some_and(|text| text.trim() == "/compact")
        && message["attachments"].as_array().is_none_or(Vec::is_empty)
}

/// `/compact`, alone or with instructions, and no files.
pub(super) fn is_compact_command(message: &Value) -> bool {
    let text = message["text"].as_str().unwrap_or_default().trim();
    text.strip_prefix("/compact")
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
        && message["attachments"].as_array().is_none_or(Vec::is_empty)
}
