//! When a next-prompt suggestion may be asked for and shown, as Node's
//! `promptSuggestion.ts` rules.

use serde_json::Value;

/// What the providers that have no suggestions of their own are asked.
pub(crate) const INSTRUCTION: &str = "Predict the human user's next message in their own words, under 20 words. Never mimic automatic notifications. If there's no clear follow-up, reply with nothing. Output only the message. Do not use tools.";

fn delegated(thread: &Value) -> bool {
    thread["lineage"]["relationshipToParent"] == "subagent" || !thread["delegatedFrom"].is_null()
}

/// Whether a turn's message was typed by a person who can use a suggestion.
pub fn can_suggest(turn: &Value) -> bool {
    let message = &turn["message"];
    let compaction = message["text"]
        .as_str()
        .is_some_and(|text| text.trim().eq_ignore_ascii_case("/compact"))
        && message["attachments"].as_array().is_none_or(Vec::is_empty);
    turn["resume"] != true
        && turn["restartContinuationOfRunId"].is_null()
        && message["createdBy"] == "user"
        && matches!(message["creationSource"].as_str(), Some("web" | "mobile"))
        && message["scheduledTaskId"].is_null()
        && !delegated(&turn["appThread"])
        && !compaction
}

/// The suggestion to offer after `turn`, trimmed; `None` when it is not worth
/// offering.
pub fn offerable(turn: &Value, suggestion: &str) -> Option<String> {
    // A model can echo the note Ocean sends with attachments alone.
    const PLACEHOLDER: &str = "[user attached one or more files without additional text";
    let text = suggestion.trim();
    let lower = text.to_lowercase();
    let unprefixed = lower
        .strip_prefix("ultrathink:")
        .map_or(lower.as_str(), str::trim_start);
    let repeats = unprefixed.starts_with(PLACEHOLDER)
        || (turn["message"]["attachments"]
            .as_array()
            .is_some_and(|attachments| !attachments.is_empty())
            && typed_after_history(turn).to_lowercase() == lower);
    // A pull request watch update arrives as user input and can be imitated.
    let watch_update = lower
        .strip_prefix("update on pull request #")
        .is_some_and(|rest| {
            let after = rest.trim_start_matches(|c: char| c.is_ascii_digit());
            after.len() < rest.len()
                && (after.starts_with(" (") || after.starts_with(',') || after.starts_with(':'))
        });
    let offered = text.chars().any(char::is_alphanumeric)
        && !delegated(&turn["appThread"])
        && !text.starts_with("Delegated task")
        && !watch_update
        && !repeats;
    offered.then(|| text.to_string())
}

/// The message without its inline handoff history, whose length is in UTF-16
/// units.
fn typed_after_history(turn: &Value) -> String {
    let text = turn["message"]["text"].as_str().unwrap_or_default();
    let skip = turn["inlineContextLength"].as_u64().unwrap_or(0) as usize;
    let units: Vec<u16> = text.encode_utf16().skip(skip).collect();
    String::from_utf16_lossy(&units).trim().to_string()
}
