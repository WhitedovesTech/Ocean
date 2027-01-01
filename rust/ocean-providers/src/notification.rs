//! What a thread says of background work that reported, as Node's
//! `backgroundWorkNotification`.

use serde_json::{Value, json};
use unicode_segmentation::UnicodeSegmentation;

const LABEL_MAX: usize = 80;
const GROUPS: [&str; 4] = ["failed", "cancelled", "updated", "completed"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Work {
    Subagent { child_thread_id: Option<String> },
    Command { exit_code: Option<i64> },
    Monitor,
    BackgroundTask,
}

#[derive(Debug, Clone)]
pub struct Report {
    pub work: Work,
    pub label: Option<String>,
    /// `completed`, `failed`, `cancelled`, `updated` or `unknown`.
    pub outcome: &'static str,
}

/// The first line of a label, cut to what a notification shows.
fn short(label: Option<&str>) -> Option<String> {
    let line = label?.trim().split('\n').next()?.trim();
    if line.is_empty() {
        return None;
    }
    if line.encode_utf16().count() <= LABEL_MAX {
        return Some(line.to_string());
    }
    let mut kept = String::new();
    let mut units = 0;
    for grapheme in line.graphemes(true) {
        units += grapheme.encode_utf16().count();
        if units > LABEL_MAX - 1 {
            break;
        }
        kept.push_str(grapheme);
    }
    Some(format!("{kept}…"))
}

fn nouns(work: Option<&Work>) -> (&'static str, &'static str) {
    match work {
        Some(Work::Subagent { .. }) => ("Subagent", "subagents"),
        Some(Work::Command { .. }) => ("Command", "commands"),
        Some(Work::Monitor) => ("Monitor", "monitors"),
        _ => ("Background task", "background tasks"),
    }
}

fn verb(outcome: &str) -> &'static str {
    match outcome {
        "failed" => "failed",
        "cancelled" => "was stopped",
        "updated" => "updated",
        _ => "finished",
    }
}

fn group_verb(group: &str, count: usize) -> &'static str {
    match group {
        "cancelled" if count != 1 => "were stopped",
        other => verb(other),
    }
}

fn named(report: &Report, first: bool) -> String {
    let noun = nouns(Some(&report.work)).0;
    let noun = if first {
        noun.to_string()
    } else {
        noun.to_lowercase()
    };
    match short(report.label.as_deref()) {
        Some(label) => format!("{noun} \"{label}\""),
        None => noun,
    }
}

/// A command says what it exited with.
fn exit_suffix(report: &Report) -> String {
    match report.work {
        Work::Command {
            exit_code: Some(code),
        } => format!(" (exit {code})"),
        _ => String::new(),
    }
}

fn join_names(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [only] => only.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// Whether every report is of one kind of work.
fn same_kind(reports: &[Report]) -> bool {
    reports
        .windows(2)
        .all(|pair| std::mem::discriminant(&pair[0].work) == std::mem::discriminant(&pair[1].work))
}

fn summary(reports: &[Report]) -> String {
    if let [only] = reports {
        let said = match only.work {
            Work::Monitor if only.outcome == "updated" => "reported new output",
            _ => verb(only.outcome),
        };
        return format!("{} {}{}", named(only, true), said, exit_suffix(only));
    }
    let groups: Vec<(&str, usize)> = GROUPS
        .iter()
        .map(|group| {
            let count = reports
                .iter()
                .filter(|report| {
                    let outcome = if report.outcome == "unknown" {
                        "completed"
                    } else {
                        report.outcome
                    };
                    outcome == *group
                })
                .count();
            (*group, count)
        })
        .filter(|(_, count)| *count > 0)
        .collect();
    if reports.len() > 3 || reports.iter().all(|r| short(r.label.as_deref()).is_none()) {
        let kind = same_kind(reports).then(|| &reports[0].work);
        let (one, many) = nouns(kind);
        let parts: Vec<String> = groups
            .iter()
            .enumerate()
            .map(|(index, (group, count))| {
                let noun = match (index, *count) {
                    (0, 1) => format!(" {}", one.to_lowercase()),
                    (0, _) => format!(" {many}"),
                    _ => String::new(),
                };
                format!("{count}{noun} {}", group_verb(group, *count))
            })
            .collect();
        return join_names(&parts);
    }
    let names: Vec<String> = reports
        .iter()
        .enumerate()
        .map(|(index, report)| named(report, index == 0))
        .collect();
    let exits: Vec<String> = reports.iter().map(exit_suffix).collect();
    if let [(group, _)] = groups.as_slice() {
        let names: Vec<String> = names
            .iter()
            .zip(&exits)
            .map(|(name, exit)| format!("{name}{exit}"))
            .collect();
        return format!(
            "{} {}",
            join_names(&names),
            group_verb(group, reports.len())
        );
    }
    let said: Vec<String> = names
        .iter()
        .zip(reports)
        .map(|(name, report)| format!("{name} {}{}", verb(report.outcome), exit_suffix(report)))
        .collect();
    join_names(&said)
}

/// In the encoded form Node stores and sends, which older clients read too.
fn source(reports: &[Report]) -> Value {
    if !same_kind(reports) {
        return json!({ "kind": "background_task" });
    }
    match &reports[0].work {
        Work::Subagent { child_thread_id } => {
            let mut source = json!({ "kind": "background_task", "work": "subagent" });
            if let Some(thread) = child_thread_id.as_ref().filter(|_| reports.len() == 1) {
                source["childThreadId"] = json!(thread);
            }
            source
        }
        Work::Command { .. } => {
            json!({ "kind": "background_command", "commandCount": reports.len() })
        }
        Work::Monitor => json!({ "kind": "monitor" }),
        Work::BackgroundTask => json!({ "kind": "background_task" }),
    }
}

/// The notification for `reports`; none without any.
pub fn notification(reports: &[Report]) -> Option<Value> {
    let first = reports.first()?;
    let outcome = if reports.iter().any(|r| r.outcome == "failed") {
        "failed"
    } else if reports.iter().any(|r| r.outcome == "cancelled") {
        "cancelled"
    } else if reports.iter().all(|r| r.outcome == "completed") {
        "completed"
    } else if reports.iter().any(|r| r.outcome == "updated") {
        "updated"
    } else {
        "unknown"
    };
    let mut said = json!({
        "source": source(reports),
        "outcome": outcome,
        "summary": summary(reports),
    });
    // A lone subagent's thread is the source's own.
    if reports.len() > 1 {
        let threads: Vec<Value> = reports
            .iter()
            .filter_map(|report| {
                let Work::Subagent {
                    child_thread_id: Some(thread),
                } = &report.work
                else {
                    return None;
                };
                let mut named = json!({ "threadId": thread });
                if let Some(title) = short(report.label.as_deref()) {
                    named["title"] = json!(title);
                }
                Some(named)
            })
            .collect();
        if !threads.is_empty() {
            said["threads"] = Value::Array(threads);
        }
    } else if matches!(first.work, Work::Command { .. })
        && let Some(command) = first.label.as_deref().map(str::trim)
        && !command.is_empty()
        && short(Some(command)).as_deref() != Some(command)
    {
        said["detail"] = json!(command);
    }
    Some(said)
}
