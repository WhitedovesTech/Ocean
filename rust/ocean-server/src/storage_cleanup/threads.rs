//! The questions storage cleanup asks of a chat's shell, and of who shares a
//! worktree (`storageCleanup.ts`).

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use crate::time::parse_iso_utc_ms;

/// `QUEUED_TURN_START_GRACE_MS`.
const QUEUED_TURN_GRACE_MS: i64 = 2 * 60 * 1000;
/// `MAX_OVERDUE_ARM_MS`.
const MAX_OVERDUE_ARM_MS: i64 = 24 * 60 * 60 * 1000;

pub(super) fn text<'a>(thread: &'a Value, name: &str) -> Option<&'a str> {
    thread[name].as_str()
}

pub(super) fn at(thread: &Value, name: &str) -> Option<i64> {
    parse_iso_utc_ms(thread[name].as_str()?)
}

pub(super) fn id(thread: &Value) -> &str {
    thread["id"].as_str().unwrap_or_default()
}

pub(super) fn parent(thread: &Value) -> Option<&str> {
    thread["lineage"]["parentThreadId"].as_str()
}

fn root(thread: &Value) -> Option<&str> {
    thread["lineage"]["rootThreadId"].as_str()
}

pub(super) fn is_subagent(thread: &Value) -> bool {
    thread["lineage"]["relationshipToParent"] == "subagent"
}

/// The settings that decide whether a limited chat still waits for its reset.
#[derive(Clone, Copy)]
pub(super) struct Recovery {
    pub auto_resume: bool,
    pub snooze: bool,
}

fn queued_turn_start(thread: &Value, now: i64) -> bool {
    let Some(message) = at(thread, "latestUserMessageAt") else {
        return false;
    };
    if thread["status"] == "failed" || (now - message).abs() > QUEUED_TURN_GRACE_MS {
        return false;
    }
    thread["latestRunId"].is_null()
        || [
            "latestRunRequestedAt",
            "latestRunStartedAt",
            "latestRunCompletedAt",
        ]
        .iter()
        .all(|name| at(thread, name).is_none_or(|value| value < message))
}

/// `usageLimitNoticeResetAt`.
fn reset_at(thread: &Value, stopped: i64, now: i64) -> Option<String> {
    let reset = text(thread, "usageLimitResetAt");
    let recovery = &thread["limitRecovery"];
    if let Some(reset) = reset
        && parse_iso_utc_ms(reset).is_some_and(|value| value > stopped)
    {
        return Some(reset.to_string());
    }
    let run = text(thread, "latestRunId");
    if run.is_none() || recovery["runId"].as_str() != run {
        return reset.map(String::from);
    }
    let retry = recovery["resetAt"].as_str().and_then(parse_iso_utc_ms);
    let armed = recovery["autoResume"] == true
        || (recovery["snooze"] == true
            && at(thread, "snoozedUntil") == retry
            && retry.is_some_and(|retry| retry > now));
    if armed && retry.is_some_and(|retry| retry > stopped) {
        recovery["resetAt"].as_str().map(String::from)
    } else {
        reset.map(String::from)
    }
}

/// A run held for its usage-limit reset has its work still ahead of it.
fn held_for_limit(thread: &Value, now: i64, settings: Recovery) -> bool {
    if thread["status"] != "failed"
        || thread["lastErrorClass"] != "usage_limit"
        || !thread["archivedAt"].is_null()
        || thread["settledOverride"] == "settled"
    {
        return false;
    }
    let Some(stopped) = at(thread, "latestRunCompletedAt")
        .or_else(|| at(thread, "latestRunRequestedAt"))
        .or_else(|| at(thread, "updatedAt"))
    else {
        // A time that cannot be read is not proof of idleness.
        return true;
    };
    let Some(reset) = reset_at(thread, stopped, now) else {
        return false;
    };
    let reset_ms = parse_iso_utc_ms(&reset);
    let recovery = &thread["limitRecovery"];
    if recovery["runId"] == thread["latestRunId"] && recovery["resetAt"] == reset.as_str() {
        // An auto-resume holds until its continuation replaces the failed run.
        return recovery["autoResume"] == true
            || (recovery["snooze"] == true && reset_ms.is_some_and(|reset| reset > now));
    }
    let Some(reset) = reset_ms else {
        return false;
    };
    if reset <= stopped || now - reset > MAX_OVERDUE_ARM_MS {
        return false;
    }
    settings.auto_resume || (settings.snooze && reset > now)
}

/// `threadIdle`.
pub(super) fn idle(thread: &Value, now: i64, settings: Recovery) -> bool {
    thread["activeRunId"].is_null()
        && matches!(
            thread["status"].as_str(),
            Some("idle" | "completed" | "interrupted" | "failed" | "cancelled" | "rolled_back")
        )
        && thread["pendingBackgroundTasks"]
            .as_array()
            .is_none_or(Vec::is_empty)
        && thread["pendingRuntimeRequest"].is_null()
        && !queued_turn_start(thread, now)
        && !held_for_limit(thread, now, settings)
}

/// Pull request refreshes must not reset the inactivity clock.
pub(super) fn activity(thread: &Value) -> Option<i64> {
    [
        "createdAt",
        "latestUserMessageAt",
        "latestRunRequestedAt",
        "latestRunStartedAt",
        "latestRunCompletedAt",
    ]
    .iter()
    .filter_map(|name| at(thread, name))
    .max()
}

/// Only a complete chain of subagents or side chats within the worktree shares
/// ownership of it.
pub(super) fn owner<'a>(threads: &[&'a Value]) -> Option<&'a Value> {
    if let [only] = threads {
        return Some(only);
    }
    let by_id: HashMap<&str, &Value> = threads.iter().map(|t| (id(t), *t)).collect();
    let mut tops = threads
        .iter()
        .filter(|thread| parent(thread).is_none_or(|parent| !by_id.contains_key(parent)));
    let top = *tops.next()?;
    if tops.next().is_some() {
        return None;
    }
    for thread in threads {
        let mut current = *thread;
        let mut seen = HashSet::new();
        while id(current) != id(top) {
            let shares = is_subagent(current) || current["lineage"]["sideChat"] == true;
            if !seen.insert(id(current)) || !shares || root(current) != root(top) {
                return None;
            }
            current = by_id.get(parent(current)?)?;
        }
    }
    Some(top)
}

/// The thread and the settled ancestor that settled it, or nothing.
pub(super) fn settlement_chain<'a>(
    thread: &'a Value,
    by_id: &HashMap<&str, &'a Value>,
    now: i64,
    settings: Recovery,
) -> Vec<&'a Value> {
    let mut chain = vec![thread];
    let mut current = thread;
    while current["settledAt"].is_null() {
        if !is_subagent(current)
            || current["settledOverride"] == "active"
            || !current["pinnedAt"].is_null()
        {
            return Vec::new();
        }
        let Some(up) = parent(current).and_then(|parent| by_id.get(parent)) else {
            return Vec::new();
        };
        if chain.iter().any(|member| id(member) == id(up))
            || up["projectId"] != thread["projectId"]
            || root(up) != root(thread)
            || !idle(up, now, settings)
        {
            return Vec::new();
        }
        chain.push(up);
        current = up;
    }
    chain
}
