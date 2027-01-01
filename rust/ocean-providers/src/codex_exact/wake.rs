//! What wakes Codex once its turn is over: a command or a subagent that ended
//! later. Codex starts a new turn from the detail's text.

use serde_json::Value;

use crate::notification::{Report, Work, notification};

const COMMAND_MAX: usize = 200;
const OUTPUT_TAIL_MAX: usize = 1_000;

pub(crate) struct Wake {
    pub detail: String,
    pub notification: Option<Value>,
}

/// Node's `codexBackgroundCommandDetail` and its command report.
pub(super) fn command(item: &Value) -> Wake {
    let line = item["command"].as_str().unwrap_or_default();
    let exit_code = item["exitCode"].as_i64();
    let shown = match head(line, COMMAND_MAX) {
        cut if cut.len() < line.len() => format!("{cut}..."),
        whole => whole.to_string(),
    };
    let exit = exit_code.map_or_else(String::new, |code| format!(" (exit {code})"));
    let output = item["aggregatedOutput"]
        .as_str()
        .unwrap_or_default()
        .trim_end();
    let tail = tail(output, OUTPUT_TAIL_MAX);
    let mut detail = format!("Background command completed{exit}: {shown}");
    if !tail.is_empty() {
        let cut = if tail.len() < output.len() { "..." } else { "" };
        detail.push_str(&format!("\n\nOutput tail:\n{cut}{tail}"));
    }
    let report = Report {
        work: Work::Command { exit_code },
        label: Some(line.to_string()),
        outcome: match exit_code {
            Some(0) => "completed",
            None => "unknown",
            Some(_) => "failed",
        },
    };
    // Node names the command as the notification's detail, whatever its length.
    let notification = notification(&[report]).map(|mut said| {
        said["detail"] = Value::String(line.to_string());
        said
    });
    Wake {
        detail,
        notification,
    }
}

pub(super) fn subagent(
    title: Option<&str>,
    prompt: &str,
    child_thread_id: &str,
    result: Option<&str>,
    status: &str,
) -> Wake {
    let label = title
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .or_else(|| Some(prompt.trim()).filter(|prompt| !prompt.is_empty()));
    let mut detail = format!("Subagent {status}: {}", label.unwrap_or(child_thread_id));
    if let Some(result) = result.filter(|result| !result.is_empty()) {
        detail.push_str(&format!("\n\nResult:\n{result}"));
    }
    let report = Report {
        work: Work::Subagent {
            child_thread_id: Some(child_thread_id.to_string()),
        },
        label: label.map(str::to_string),
        outcome: if status == "failed" {
            "failed"
        } else {
            "completed"
        },
    };
    Wake {
        detail,
        notification: notification(&[report]),
    }
}

/// The first `max` UTF-16 units, never half a character.
fn head(text: &str, max: usize) -> &str {
    let mut units = 0;
    for (at, c) in text.char_indices() {
        units += c.len_utf16();
        if units > max {
            return &text[..at];
        }
    }
    text
}

/// The last `max` UTF-16 units.
fn tail(text: &str, max: usize) -> &str {
    let mut units = 0;
    for (at, c) in text.char_indices().rev() {
        units += c.len_utf16();
        if units > max {
            return &text[at + c.len_utf8()..];
        }
    }
    text
}
