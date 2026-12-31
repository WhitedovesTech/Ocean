//! The checks `thread.auto-settle` repeats on the live records before it
//! settles (`Orchestrator.ts`). A wrong settle runs cleanup, so in doubt a
//! thread stays open.

use serde_json::Value;

use crate::{
    Env, Refusal, State, rejected, rules::*, state::Table,
    thread_calls::latest_restart_continuation, time,
};

/// Node's `QUEUED_TURN_START_GRACE_MS`.
const QUEUED_TURN_START_GRACE_MS: i64 = 2 * 60 * 1_000;

fn at(value: &Value) -> Option<i64> {
    value.as_str().and_then(time::parse_iso_utc_ms)
}

/// What `thread.auto-settle` checks again before it settles.
pub(crate) fn check_auto_settle(
    state: &dyn State,
    command: &Value,
    env: &Env<'_>,
) -> Result<(), Refusal> {
    let thread_id = text(command, "threadId");
    let changed = || {
        rejected(format!(
            "Thread {thread_id} changed before automatic settlement."
        ))
    };
    let thread = state.thread(thread_id)?.ok_or_else(changed)?;
    let snoozed = at(&thread["snoozedUntil"]).is_some_and(|until| until > env.now_ms);
    if thread["settledOverride"] == "settled"
        || (thread["settledOverride"] == "active" && (command["settledAt"].is_null() || !snoozed))
        || at(&thread["updatedAt"]) > at(&command["snapshotAt"])
    {
        return Err(changed());
    }
    if state
        .rows(thread_id, Table::RuntimeRequests)?
        .iter()
        .any(|request| request["status"] == "pending")
    {
        return Err(rejected("The thread is waiting for a runtime request."));
    }
    let runs = state.rows(thread_id, Table::Runs)?;
    let Some(latest) = latest_executed_run(&runs) else {
        return Ok(());
    };
    let recent = at(&latest["completedAt"])
        .is_some_and(|ended| (env.now_ms - ended).abs() < QUEUED_TURN_START_GRACE_MS);
    let continued = latest_restart_continuation(&runs, latest);
    if state.effect_unsettled(&format!(
        "effect:restart-continuation:{}",
        text(continued, "id")
    ))? || (recent
        && latest["status"] == "failed"
        && !latest["restartContinuationOfRunId"].is_null())
    {
        return Err(rejected(
            "The thread is waiting for a restart continuation.",
        ));
    }
    let delegated = thread["lineage"]["relationshipToParent"] == "subagent"
        || !thread["delegatedFrom"].is_null();
    if delegated
        && latest["status"] == "failed"
        && state
            .rows(thread_id, Table::TurnItems)?
            .iter()
            .any(|item| item["runId"] == latest["id"] && item["failure"]["class"] == "usage_limit")
    {
        return Err(rejected(
            "The delegated thread is waiting for usage-limit recovery.",
        ));
    }
    if recent && runs.iter().any(|run| run["status"] == "queued") {
        return Err(rejected(format!(
            "Thread {thread_id} has a queued run that may still start."
        )));
    }
    Ok(())
}
