//! `RestartBackgroundNote.ts`: what a cut-short run owed, and whether it is
//! continued after a restart.

use serde_json::{Value, json};
use unicode_segmentation::UnicodeSegmentation;

use crate::rules::*;

const MAX_LABEL: usize = 160;
const MAX_NOTE_ENTRIES: usize = 10;

fn utf16_len(body: &str) -> usize {
    body.encode_utf16().count()
}

/// At most `limit` UTF-16 units of `body`, without splitting a grapheme.
pub(crate) fn grapheme_prefix(body: &str, limit: usize) -> &str {
    let mut units = 0;
    let mut end = 0;
    for (start, grapheme) in body.grapheme_indices(true) {
        units += utf16_len(grapheme);
        if units > limit {
            break;
        }
        end = start + grapheme.len();
    }
    &body[..end]
}

/// A one-line label of at most `limit` units, or nothing for a blank one.
fn compact(value: Option<&Value>, limit: usize) -> Option<String> {
    let body = value?.as_str()?;
    let body = body
        .split(char::is_whitespace)
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if body.is_empty() {
        return None;
    }
    if utf16_len(&body) <= limit {
        return Some(body);
    }
    Some(format!("{}…", grapheme_prefix(&body, limit - 1)))
}

fn compact_str(body: &str, limit: usize) -> Option<String> {
    compact(Some(&json!(body)), limit)
}

/// A bounded label that keeps its id suffix whole whenever it fits.
fn label_with_id(name: Option<&Value>, fallback: &str, suffix: &str) -> String {
    let budget = MAX_LABEL as i64 - utf16_len(suffix) as i64;
    if budget < 2 {
        return compact_str(&format!("{fallback}{suffix}"), MAX_LABEL)
            .unwrap_or_else(|| fallback.to_string());
    }
    let budget = budget as usize;
    let name = compact(name, budget)
        .or_else(|| compact_str(fallback, budget))
        .unwrap_or_default();
    format!("{name}{suffix}")
}

fn work(kind: &str, label: String, id: Value) -> Value {
    json!({ "kind": kind, "label": label, "id": id })
}

fn owned_by(mut entry: Value, record: &Value) -> Value {
    if let Some(run_id) = opt_text(record, "runId") {
        entry["runId"] = json!(run_id);
    }
    entry
}

/// The work a cancelled turn item stood for. `resume_id` names a native child
/// by its own provider thread.
pub(crate) fn cancelled_item_work(item: &Value, resume_id: Option<&str>) -> Option<Value> {
    let entry = match text(item, "type") {
        "subagent" => {
            let native = text(item, "origin") == "provider_native";
            let native_id = native
                .then(|| resume_id.or_else(|| opt_text(&item["nativeItemRef"], "nativeId")))
                .flatten();
            let suffix = match native_id {
                None => String::new(),
                Some(id) if text(&item["nativeItemRef"], "driver") == "claudeAgent" => {
                    format!(" (id {id}; resume it with SendMessage to '{id}')")
                }
                Some(id) => format!(" (id {id})"),
            };
            let title = if compact(item.get("title"), MAX_LABEL).is_none() {
                item.get("prompt")
            } else {
                item.get("title")
            };
            // Resuming a native child can give it a new turn item each time.
            let id = match resume_id {
                Some(resume) if native => {
                    json!(format!("resume:{}:{resume}", text(item, "driver")))
                }
                _ => item["id"].clone(),
            };
            work("subagent", label_with_id(title, "subagent", &suffix), id)
        }
        "command_execution" => {
            let label = compact(item.get("input"), MAX_LABEL)
                .or_else(|| compact(item.get("title"), MAX_LABEL))
                .unwrap_or_else(|| "background command".to_string());
            let mut entry = work(
                if flag(item, "monitor") {
                    "monitor"
                } else {
                    "shell"
                },
                label,
                item["id"].clone(),
            );
            if text(item, "completionWake") == "always" {
                entry["awaited"] = json!(true);
            }
            entry
        }
        "dynamic_tool" => {
            let monitor = flag(&item["input"], "persistent");
            let label = compact(item.get("title"), MAX_LABEL)
                .or_else(|| compact(item.get("toolName"), MAX_LABEL))
                .unwrap_or_else(|| "background tool".to_string());
            work(
                if monitor { "monitor" } else { "task" },
                label,
                item["id"].clone(),
            )
        }
        _ => return None,
    };
    Some(owned_by(entry, item))
}

/// The provider thread that waits on an item. A native subagent can run on a
/// child thread while its launching turn waits.
pub(crate) fn awaiting_provider_thread<'a>(item: &'a Value, runs: &'a [Value]) -> Option<&'a str> {
    let of_run = opt_text(item, "runId")
        .and_then(|id| by_id(runs, id))
        .and_then(|run| opt_text(run, "providerThreadId"));
    let own = opt_text(item, "providerThreadId");
    if text(item, "type") == "subagent" && text(item, "origin") == "provider_native" {
        of_run.or(own)
    } else {
        own.or(of_run)
    }
}

/// A background task of a provider thread's roster.
pub(crate) fn roster_task_work(task: &Value) -> Value {
    if let Some(parent) = opt_text(task, "parentTaskId") {
        let label = label_with_id(
            task.get("description"),
            "background task",
            &format!(" (subagent {parent})"),
        );
        return owned_by(work("subagent", label, json!(parent)), task);
    }
    let kind = match text(task, "kind") {
        "command" => "shell",
        "subagent" => "subagent",
        "monitor" => "monitor",
        _ => "task",
    };
    let id = text(task, "taskId");
    let label = match compact(task.get("description"), MAX_LABEL) {
        Some(description) => compact_str(&format!("{description} (id {id})"), MAX_LABEL),
        None => compact_str(id, MAX_LABEL),
    }
    .unwrap_or_else(|| "background task".to_string());
    let mut entry = work(kind, label, json!(id));
    if flag(task, "awaited") {
        entry["awaited"] = json!(true);
    }
    owned_by(entry, task)
}

/// A shell or monitor wakes the agent only when it said it waits on it.
pub(crate) fn is_awaited(entry: &Value) -> bool {
    flag(entry, "awaited") || !matches!(text(entry, "kind"), "shell" | "monitor")
}

pub(crate) fn never_started(run: &Value) -> bool {
    !set(run, "startedAt") && !set(run, "restartContinuationOfRunId")
}

/// The run whose continuation carries a provider thread's lost work.
pub(crate) fn latest_started_run<'a>(
    runs: &'a [Value],
    provider_thread_id: &str,
) -> Option<&'a Value> {
    runs.iter()
        .filter(|run| {
            text(run, "providerThreadId") == provider_thread_id
                && !matches!(text(run, "status"), "queued" | "rolled_back")
                && !never_started(run)
        })
        .fold(None, |latest, run| match latest {
            Some(latest) if !run_ran_after(run, latest) => Some(latest),
            _ => Some(run),
        })
}

fn cancelled_work(run: &Value) -> &[Value] {
    run.get("restartCancelledBackgroundWork")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

fn attempt_has_turn(turns: &[Value], run: &Value, status: &str) -> bool {
    turns.iter().any(|turn| {
        turn.get("runAttemptId") == run.get("activeAttemptId") && text(turn, "status") == status
    })
}

fn note_source(run: &Value, attempt_cancelled: bool) -> bool {
    // Failed and interrupted turns never continue.
    matches!(text(run, "status"), "completed" | "waiting" | "cancelled")
        && !cancelled_work(run).is_empty()
        && !attempt_cancelled
}

pub(crate) fn is_note_source(source: &Value, turns: &[Value]) -> bool {
    note_source(source, attempt_has_turn(turns, source, "cancelled"))
}

pub(crate) fn is_continuation_source(source: &Value, turns: &[Value]) -> bool {
    if is_note_source(source, turns) {
        cancelled_work(source).iter().any(is_awaited)
    } else {
        text(source, "status") == "cancelled"
    }
}

/// The provider took the prompt: its turn exists and was not dropped.
fn delivered(turn: &Value) -> bool {
    !flag(turn, "promptDropped")
}

pub(crate) fn continuation_failed_before_prompt(run: &Value, turns: &[Value]) -> bool {
    text(run, "status") == "failed"
        && set(run, "restartContinuationOfRunId")
        && !turns
            .iter()
            .any(|turn| turn.get("runAttemptId") == run.get("activeAttemptId") && delivered(turn))
}

/// Why a run is not continued, or nothing.
#[allow(clippy::too_many_arguments)]
pub(crate) fn continuation_blocked(
    thread: &Value,
    requests: &[Value],
    turns: &[Value],
    items: &[Value],
    source: &Value,
    now: &str,
    settled: bool,
) -> Option<&'static str> {
    if set(thread, "archivedAt") {
        return Some("archived");
    }
    if set(thread, "deletedAt") {
        return Some("deleted");
    }
    if text(thread, "settledOverride") == "settled" {
        return Some("settled");
    }
    if opt_text(thread, "snoozedUntil").is_some_and(|until| until > now) {
        return Some("snoozed");
    }
    let turn = turns
        .iter()
        .filter(|turn| turn.get("runAttemptId") == source.get("activeAttemptId"))
        .fold(None::<&Value>, |latest, turn| match latest {
            Some(latest) if int(latest, "ordinal") >= int(turn, "ordinal") => Some(latest),
            _ => Some(turn),
        });
    if !settled
        && turn.is_some_and(|turn| {
            delivered(turn)
                && matches!(text(turn, "status"), "completed" | "failed" | "interrupted")
        })
    {
        return Some("provider-turn-ended");
    }
    let waiting = requests.iter().any(|request| {
        let capability = text(&request["responseCapability"], "type");
        !matches!(text(request, "kind"), "dynamic_tool_call" | "auth_refresh")
            && capability != "message"
            && (text(request, "status") == "pending"
                || (matches!(text(request, "status"), "expired" | "cancelled")
                    && capability == "not_resumable"
                    && turn.is_some_and(|turn| turn.get("id") == request.get("providerTurnId"))))
    });
    if waiting {
        return Some("runtime-request");
    }
    let secret = items.iter().any(|item| {
        text(item, "type") == "secret_request"
            && item.get("runId") == source.get("id")
            && (text(item, "secretStatus") == "pending"
                || (text(item, "secretStatus") == "cancelled"
                    && set(item, "completedAt")
                    && item.get("completedAt") == source.get("completedAt")))
    });
    secret.then_some("secret-request")
}

/// What merging keeps one of.
fn identity(entry: &Value) -> String {
    let kind = text(entry, "kind");
    let Some(id) = opt_text(entry, "id") else {
        return format!("label:{kind}:{}", text(entry, "label"));
    };
    if kind != "subagent" {
        return format!("work:{id}");
    }
    // Older Codex records stored the turn item for "<call id>:<child id>".
    let renamed = id
        .strip_prefix("turn-item:provider:codex:native-item:")
        .and_then(|rest| rest.split_once("%3A"))
        .filter(|(call, child)| {
            !call.is_empty()
                && !call.contains(':')
                && !child.is_empty()
                && child
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        })
        .map(|(_, child)| format!("resume:codex:{child}"));
    format!("subagent:{}", renamed.as_deref().unwrap_or(id))
}

pub(crate) fn merge_work(groups: &[&[Value]]) -> Vec<Value> {
    let mut seen = Vec::new();
    let mut merged = Vec::new();
    for group in groups {
        for entry in *group {
            let key = identity(entry);
            if !seen.contains(&key) {
                seen.push(key);
                merged.push(entry.clone());
            }
        }
    }
    merged
}

/// The work a continuation of `source` reports, and whether the source had
/// already settled. Running does not prove a prompt arrived, so notes carry on
/// until a completed turn does.
pub(crate) fn continuation_note(
    source: &Value,
    runs: &[Value],
    turns: &[Value],
    attempts: &[Value],
) -> (Vec<Value>, bool) {
    let completed: Vec<&Value> = turns
        .iter()
        .filter(|turn| text(turn, "status") == "completed")
        .filter_map(|turn| turn.get("runAttemptId"))
        .collect();
    let completed_run = |run: &Value| {
        attempts.iter().any(|attempt| {
            attempt.get("runId") == run.get("id")
                && attempt.get("id").is_some_and(|id| completed.contains(&id))
        }) || run
            .get("activeAttemptId")
            .is_some_and(|id| !id.is_null() && completed.contains(&id))
    };
    let mut current = source;
    let mut groups = vec![cancelled_work(current)];
    let mut visited = vec![text(current, "id")];
    while let Some(previous_id) = opt_text(current, "restartContinuationOfRunId") {
        if completed_run(current) {
            break;
        }
        let Some(previous) = by_id(runs, previous_id) else {
            break;
        };
        if visited.contains(&previous_id) {
            break;
        }
        visited.push(previous_id);
        current = previous;
        groups.push(cancelled_work(current));
    }
    groups.reverse();
    let settled = note_source(current, attempt_has_turn(turns, current, "cancelled"));
    (merge_work(&groups), settled)
}

/// The note that tells a continued agent what was cancelled.
pub(crate) fn cancelled_work_note(work: &[Value], provider_exit: bool) -> String {
    let cause = if provider_exit {
        "the agent runtime process exited"
    } else {
        "the Ocean server restarted"
    };
    let mut lines = vec![format!(
        "Note: {cause}, and this background work was cancelled before it finished. It will not report back on its own, so resume or restart what you still need and wait for its result:"
    )];
    lines.extend(
        work.iter()
            .take(MAX_NOTE_ENTRIES)
            .map(|entry| format!("- {}: {}", text(entry, "kind"), text(entry, "label"))),
    );
    if work.len() > MAX_NOTE_ENTRIES {
        lines.push(format!("- and {} more", work.len() - MAX_NOTE_ENTRIES));
    }
    lines.join("\n")
}
