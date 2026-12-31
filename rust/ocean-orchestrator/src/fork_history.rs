//! What a fork or merge-back carries of another thread's history:
//! `readForkHistoryItems` and the timeline's visibility rule.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use crate::{
    State, StateError,
    handoff::{self, HistoryItem, HistoryMode},
    rules::*,
    state::Table,
};

/// A run that was queued, or cancelled before it started.
fn held(run: &Value) -> bool {
    text(run, "status") == "queued"
        || (text(run, "status") == "cancelled" && !set(run, "startedAt"))
}

/// `createOrchestrationV2TurnItemVisibility`: rolled-back runs and cancelled
/// queued messages are not part of the conversation.
pub(crate) fn visible<'a>(
    runs: &[Value],
    attempts: &[Value],
    items: &[&'a Value],
) -> Vec<&'a Value> {
    let mut statuses: HashMap<&str, &str> = HashMap::new();
    for run in runs {
        if text(run, "status") == "rolled_back" || held(run) {
            statuses.insert(text(run, "id"), text(run, "status"));
        } else {
            statuses.remove(text(run, "id"));
        }
    }
    let superseded: HashSet<(&str, &str)> = attempts
        .iter()
        .filter(|attempt| text(attempt, "status") == "superseded")
        .map(|attempt| (text(attempt, "runId"), text(attempt, "rootNodeId")))
        .collect();
    if statuses.is_empty() && superseded.is_empty() {
        return items.to_vec();
    }
    let interrupted: HashSet<&Value> = if superseded.is_empty() {
        HashSet::new()
    } else {
        items
            .iter()
            .filter(|item| {
                text(item, "type") == "run_interrupt_request" && text(item, "status") != "cancelled"
            })
            .map(|item| &item["runId"])
            .collect()
    };
    items
        .iter()
        .copied()
        .filter(|item| {
            let status = item["runId"].as_str().and_then(|id| statuses.get(id));
            if status == Some(&"rolled_back") {
                return false;
            }
            if matches!(status, Some(&"queued" | &"cancelled"))
                && text(item, "type") == "user_message"
                && text(item, "inputIntent") == "queued_turn"
            {
                return false;
            }
            !(text(item, "type") == "run_interrupt_result"
                && item["runId"]
                    .as_str()
                    .zip(item["nodeId"].as_str())
                    .is_some_and(|key| superseded.contains(&key))
                && !interrupted.contains(&item["runId"]))
        })
        .collect()
}

/// The rows of `source`'s own runs through `through` since its latest `/clear`,
/// and whether a `/clear` cut anything off.
fn own_history(
    state: &dyn State,
    source: &Value,
    runs: &[Value],
    attempts: &[Value],
    through: i64,
    fork: &Value,
    mode: HistoryMode,
) -> Result<(Vec<HistoryItem>, bool), StateError> {
    let inherited: HashSet<String> = state
        .fork_source_run_ids(text(fork, "id"))?
        .into_iter()
        .collect();
    let through_runs: Vec<Value> = runs
        .iter()
        .filter(|run| int(run, "ordinal") <= through && inherited.contains(text(run, "id")))
        .map(|run| {
            // The fork keeps what a later rewind of the source took away.
            let mut run = run.clone();
            if text(&run, "status") == "rolled_back" {
                let status = if run["startedAt"].is_null() {
                    "cancelled"
                } else {
                    "completed"
                };
                run["status"] = Value::from(status);
            }
            run
        })
        .collect();
    let mut run_ids: Vec<Option<&str>> = through_runs
        .iter()
        .map(|run| Some(text(run, "id")))
        .collect();
    if text(source, "historyOrigin") == "v1_import" {
        run_ids.push(None);
    }
    let items = state.handoff_items(text(source, "id"), Some(&run_ids), mode)?;
    let loaded: Vec<&Value> = items.iter().filter_map(HistoryItem::item).collect();
    let rows: Vec<Value> = loaded.iter().map(|item| (*item).clone()).collect();
    let boundary = context_boundary_ordinal(&through_runs, &rows);
    let since: Vec<&Value> = if boundary == 0 {
        loaded
    } else {
        let kept: HashSet<&str> = through_runs
            .iter()
            .filter(|run| int(run, "ordinal") >= boundary)
            .map(|run| text(run, "id"))
            .collect();
        loaded
            .into_iter()
            .filter(|item| item["runId"].as_str().is_some_and(|id| kept.contains(id)))
            .collect()
    };
    let shown: HashSet<String> = visible(&through_runs, attempts, &since)
        .into_iter()
        .map(|item| text(item, "id").to_string())
        .collect();
    let cleared: HashSet<&str> = through_runs
        .iter()
        .filter(|run| int(run, "ordinal") < boundary)
        .map(|run| text(run, "id"))
        .collect();
    let kept = items
        .into_iter()
        .filter(|item| match item {
            // Tool rows are hidden only with their run, and none here is rolled back.
            HistoryItem::Unread { run_id, .. } => match run_id {
                None => boundary == 0,
                Some(run_id) => !cleared.contains(run_id.as_str()),
            },
            _ => shown.contains(item.id()),
        })
        .collect();
    Ok((kept, boundary > 0))
}

/// `readInheritedHandoffItems`: what `thread` took over from the threads it
/// was forked from, oldest first.
pub(crate) fn inherited(
    state: &dyn State,
    thread: &Value,
    mode: HistoryMode,
) -> Result<Vec<HistoryItem>, StateError> {
    let mut segments: Vec<Vec<HistoryItem>> = Vec::new();
    let mut seen = HashSet::from([text(thread, "id").to_string()]);
    let mut current = thread.clone();
    while text(&current["forkedFrom"], "type") == "run" {
        let source_id = text(&current["forkedFrom"], "threadId").to_string();
        let run_id = text(&current["forkedFrom"], "runId").to_string();
        if !seen.insert(source_id.clone()) {
            break;
        }
        let Some(source) = state.thread(&source_id)? else {
            break;
        };
        let runs = state.rows(&source_id, Table::Runs)?;
        let attempts = state.rows(&source_id, Table::Attempts)?;
        let Some(fork_run) = runs.iter().find(|run| text(run, "id") == run_id) else {
            break;
        };
        let through = int(fork_run, "ordinal");
        let (own, cleared) =
            own_history(state, &source, &runs, &attempts, through, &current, mode)?;
        segments.push(own);
        if cleared {
            break;
        }
        current = source;
    }
    segments.reverse();
    Ok(segments.into_iter().flatten().collect())
}

/// What a portable fork from the run at `through` carries: inherited rows, then
/// the source's own.
pub(crate) fn forked(
    state: &dyn State,
    source: &Value,
    runs: &[Value],
    attempts: &[Value],
    through: i64,
    fork: &Value,
) -> Result<Vec<HistoryItem>, StateError> {
    let (own, cleared) = own_history(
        state,
        source,
        runs,
        attempts,
        through,
        fork,
        HistoryMode::Bounded,
    )?;
    if cleared {
        return Ok(own);
    }
    let mut items = inherited(state, source, HistoryMode::Bounded)?;
    items.extend(own);
    Ok(items)
}

/// `readSideChatDigest`: one line per visible row of these runs, oldest first,
/// read newest first until the context cap is filled.
pub(crate) fn digest(
    state: &dyn State,
    source_id: &str,
    runs: &[Value],
    attempts: &[Value],
    run_ids: &[Option<&str>],
) -> Result<Vec<(Option<String>, String)>, StateError> {
    const PAGE: usize = 32;
    let mut lines: Vec<(Option<String>, String)> = Vec::new();
    let mut size = 0;
    let mut before: Option<(i64, String)> = None;
    loop {
        let page = state.turn_item_tail(
            source_id,
            run_ids,
            before.as_ref().map(|(ordinal, id)| (*ordinal, id.as_str())),
            PAGE,
        )?;
        let rows: Vec<&Value> = page.iter().collect();
        for item in visible(runs, attempts, &rows) {
            let Some(line) = handoff::summarize_item(item) else {
                continue;
            };
            // The line that crosses the cap stays in, so the note still says
            // that earlier rows were left out.
            size += handoff::utf16_len(&line) + 1;
            lines.push((item["runId"].as_str().map(str::to_string), line));
            if size >= 8_000 {
                lines.reverse();
                return Ok(lines);
            }
        }
        let Some(oldest) = page.last().filter(|_| page.len() >= PAGE) else {
            lines.reverse();
            return Ok(lines);
        };
        before = Some((int(oldest, "ordinal"), text(oldest, "id").to_string()));
    }
}

/// What a merge-back carries: the source's visible rows through `through`
/// since its latest `/clear`.
pub(crate) fn delta(
    state: &dyn State,
    source_id: &str,
    runs: &[Value],
    attempts: &[Value],
    through: i64,
) -> Result<Vec<HistoryItem>, StateError> {
    let source_runs: Vec<Value> = runs
        .iter()
        .filter(|run| int(run, "ordinal") <= through)
        .cloned()
        .collect();
    let run_ids: Vec<Option<&str>> = source_runs
        .iter()
        .map(|run| Some(text(run, "id")))
        .collect();
    let items = state.handoff_items(source_id, Some(&run_ids), HistoryMode::All)?;
    let rows: Vec<Value> = items
        .iter()
        .filter_map(HistoryItem::item)
        .cloned()
        .collect();
    let boundary = context_boundary_ordinal(&source_runs, &rows);
    let kept: HashSet<&str> = source_runs
        .iter()
        .filter(|run| int(run, "ordinal") >= boundary)
        .map(|run| text(run, "id"))
        .collect();
    let since: Vec<&Value> = items
        .iter()
        .filter_map(HistoryItem::item)
        .filter(|item| boundary == 0 || item["runId"].as_str().is_some_and(|id| kept.contains(id)))
        .collect();
    let shown: HashSet<&str> = visible(runs, attempts, &since)
        .into_iter()
        .map(|item| text(item, "id"))
        .collect();
    Ok(items
        .iter()
        .filter(|item| shown.contains(item.id()))
        .cloned()
        .collect())
}

/// `visibleDeltaRunOrdinals`: the runs the items come from.
pub(crate) fn covered_ordinals<'a>(
    runs: &[Value],
    items: impl Iterator<Item = &'a HistoryItem>,
) -> (i64, i64) {
    let ordinals = items.filter_map(|item| {
        let run_id = match item {
            HistoryItem::Item(item) => item["runId"].as_str(),
            HistoryItem::Unread { run_id, .. } => run_id.as_deref(),
            HistoryItem::Skipped { .. } => None,
        }?;
        runs.iter()
            .find(|run| text(run, "id") == run_id)
            .map(|run| int(run, "ordinal"))
    });
    ordinals
        .fold(None, |range: Option<(i64, i64)>, ordinal| {
            Some(range.map_or((ordinal, ordinal), |(from, to)| {
                (from.min(ordinal), to.max(ordinal))
            }))
        })
        .unwrap_or((1, 1))
}
