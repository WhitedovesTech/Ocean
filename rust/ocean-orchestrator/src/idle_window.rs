//! When an idle Claude thread is due a `/compact`, as `IdleCompaction.ts`
//! decides it: the server's sweep asks, and the planner asks again as the
//! message lands.

use std::collections::HashSet;

use serde_json::{Value, json};

use crate::time;

const IDLE_COMPACTION_TEXT: &str = "/compact";

fn parse_ms(value: &Value) -> Option<i64> {
    value.as_str().and_then(time::parse_iso_utc_ms)
}

const MIN_CONTEXT_TOKENS: u64 = 200_000;

const LEAD_MS: i64 = 2 * 60_000;

const CLAUDE_SESSION_CRON_TASK_PREFIX: &str = "claude-session-cron:";

fn is_listed_lineage(lineage: &Value) -> bool {
    lineage["relationshipToParent"].as_str() != Some("subagent")
        && lineage["sideChat"] != Value::Bool(true)
        && lineage["workflowStep"] != Value::Bool(true)
}

fn is_awaited_work(work: &Value) -> bool {
    work["awaited"] == Value::Bool(true)
        || !matches!(work["kind"].as_str(), Some("shell" | "monitor"))
}

fn run_outcome(run: &Value) -> &str {
    let status = run["status"].as_str().unwrap_or_default();
    if matches!(status, "completed" | "cancelled")
        && run["restartCancelledBackgroundWork"]
            .as_array()
            .is_some_and(|list| list.iter().any(is_awaited_work))
    {
        "interrupted"
    } else {
        status
    }
}

fn is_work_active(status: &str) -> bool {
    matches!(status, "pending" | "running" | "waiting")
}

fn blocks_idle_compaction(task: &Value) -> bool {
    let kind = task["kind"].as_str().unwrap_or_default();
    let task_id = task["taskId"].as_str().unwrap_or_default();
    kind == "background_task"
        || (kind == "command" && task_id.starts_with(CLAUDE_SESSION_CRON_TASK_PREFIX))
}

fn derive_pending_native_background_work(
    latest_run: &Value,
    runs: &[Value],
    provider_threads: &[Value],
    turn_items: &[Value],
    active_provider_thread_id: Option<&str>,
) -> Vec<Value> {
    let has_active_run = runs.iter().any(|run| {
        matches!(
            run["status"].as_str(),
            Some("preparing" | "starting" | "running")
        )
    });
    if has_active_run {
        return Vec::new();
    }
    let latest_status = latest_run["status"].as_str().unwrap_or_default();
    if !matches!(
        latest_status,
        "cancelled" | "completed" | "failed" | "interrupted" | "waiting"
    ) {
        return Vec::new();
    }

    let mut tasks = Vec::new();
    let mut seen_ids = HashSet::new();

    for pt in provider_threads {
        if let Some(active_id) = active_provider_thread_id
            && pt["id"].as_str() != Some(active_id)
        {
            continue;
        }
        if let Some(list) = pt["pendingBackgroundTasks"].as_array() {
            for task in list {
                let Some(task_id) = task["taskId"].as_str().filter(|s| !s.is_empty()) else {
                    continue;
                };
                if seen_ids.insert(task_id.to_string()) {
                    tasks.push(task.clone());
                }
            }
        }
    }

    let rolled_back: HashSet<&str> = runs
        .iter()
        .filter(|run| run["status"].as_str() == Some("rolled_back"))
        .filter_map(|run| run["id"].as_str())
        .collect();

    for item in turn_items {
        let item_type = item["type"].as_str().unwrap_or_default();
        if !matches!(item_type, "command_execution" | "dynamic_tool" | "subagent") {
            continue;
        }
        if item_type == "subagent" && item["origin"].as_str() == Some("app_owned") {
            continue;
        }
        let status = item["status"].as_str().unwrap_or_default();
        if !is_work_active(status) {
            continue;
        }
        if item_type == "dynamic_tool" && item["input"]["persistent"] == Value::Bool(true) {
            continue;
        }
        if let Some(run_id) = item["runId"].as_str()
            && rolled_back.contains(run_id)
        {
            continue;
        }
        let task_id = item["nativeItemRef"]["nativeId"]
            .as_str()
            .filter(|s| !s.is_empty())
            .or_else(|| item["id"].as_str())
            .unwrap_or_default();
        if task_id.is_empty() || !seen_ids.insert(task_id.to_string()) {
            continue;
        }
        let kind = match item_type {
            "subagent" => "subagent",
            "command_execution" if item["monitor"] == Value::Bool(true) => "monitor",
            "command_execution" => "command",
            _ => "background_task",
        };
        tasks.push(json!({ "taskId": task_id, "kind": kind }));
    }

    tasks
}

pub fn latest_started_or_non_cancelled_run(runs: &[Value]) -> Option<&Value> {
    runs.iter()
        .filter(|run| {
            run["status"].as_str() != Some("cancelled")
                || (!run["startedAt"].is_null() && run.get("startedAt").is_some())
        })
        .max_by_key(|run| run["ordinal"].as_i64().unwrap_or(i64::MIN))
}

#[derive(Debug)]
pub struct CompactionWindow<'a> {
    pub run_id: &'a str,
    pub start_ms: i64,
    pub end_ms: i64,
    pub has_native_background_work: bool,
}

pub fn idle_compaction_window(records: &Value, now_ms: i64) -> Option<CompactionWindow<'_>> {
    let thread = &records["thread"];
    if !thread["deletedAt"].is_null() || !thread["archivedAt"].is_null() {
        return None;
    }
    if !thread["settledAt"].is_null() || thread["settledOverride"].as_str() == Some("settled") {
        return None;
    }
    if let Some(snoozed_ms) = parse_ms(&thread["snoozedUntil"])
        && snoozed_ms > now_ms
    {
        return None;
    }
    if !is_listed_lineage(&thread["lineage"]) {
        return None;
    }
    let runs = records["runs"].as_array()?;
    let latest_run = latest_started_or_non_cancelled_run(runs)?;
    if run_outcome(latest_run) != "completed" || latest_run["completedAt"].is_null() {
        return None;
    }
    let user_message_id = latest_run["userMessageId"].as_str()?;
    let message = records["messages"]
        .as_array()?
        .iter()
        .find(|m| m["id"].as_str() == Some(user_message_id))?;
    if message["text"]
        .as_str()
        .is_some_and(|t| t.trim().eq_ignore_ascii_case(IDLE_COMPACTION_TEXT))
    {
        return None;
    }

    let empty = Vec::new();
    let provider_threads = records["providerThreads"].as_array().unwrap_or(&empty);
    let turn_items = records["turnItems"].as_array().unwrap_or(&empty);
    let runtime_requests = records["runtimeRequests"].as_array().unwrap_or(&empty);
    let context_transfers = records["contextTransfers"].as_array().unwrap_or(&empty);
    let thread_id = thread["id"].as_str()?;
    let active_pt_id = thread["activeProviderThreadId"].as_str();

    let pending_native = derive_pending_native_background_work(
        latest_run,
        runs,
        provider_threads,
        turn_items,
        active_pt_id,
    );
    if runtime_requests
        .iter()
        .any(|r| r["status"].as_str() == Some("pending"))
        || context_transfers.iter().any(|t| {
            t["type"].as_str() == Some("merge_back")
                && t["targetThreadId"].as_str() == Some(thread_id)
                && t["status"].as_str() == Some("pending")
        })
        || pending_native.iter().any(blocks_idle_compaction)
    {
        return None;
    }

    let active_pt_id = active_pt_id?;
    let pt = provider_threads
        .iter()
        .find(|c| c["id"].as_str() == Some(active_pt_id))?;
    let thread_instance = thread["providerInstanceId"].as_str()?;
    if pt["driver"].as_str() != Some("claudeAgent")
        || pt["id"].as_str() != latest_run["providerThreadId"].as_str()
        || pt["providerInstanceId"].as_str() != Some(thread_instance)
        || latest_run["providerInstanceId"].as_str() != Some(thread_instance)
        || latest_run["modelSelection"]["model"] != thread["modelSelection"]["model"]
    {
        return None;
    }

    let latest_usage = records["providerTurns"]
        .as_array()
        .unwrap_or(&empty)
        .iter()
        .filter(|turn| {
            turn["providerThreadId"].as_str() == Some(active_pt_id)
                && turn.get("tokenUsage").is_some_and(Value::is_object)
        })
        .max_by_key(|turn| parse_ms(&turn["tokenUsage"]["updatedAt"]).unwrap_or(i64::MIN))
        .map(|turn| &turn["tokenUsage"])?;

    if latest_usage["usedTokens"].as_u64().unwrap_or(0) < MIN_CONTEXT_TOKENS {
        return None;
    }
    let end_ms = parse_ms(&latest_usage["promptCacheExpiresAt"])?;
    if now_ms >= end_ms {
        return None;
    }
    Some(CompactionWindow {
        run_id: latest_run["id"].as_str()?,
        start_ms: end_ms - LEAD_MS,
        end_ms,
        has_native_background_work: !pending_native.is_empty(),
    })
}
