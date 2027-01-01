//! Rules several decisions share, over stored payloads.

use std::collections::HashSet;

use serde_json::Value;

use crate::{Env, Refusal, State, StateError, rejected, state::Table, time};

pub(crate) fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

pub(crate) fn opt_text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

pub(crate) fn int(value: &Value, key: &str) -> i64 {
    value.get(key).and_then(Value::as_i64).unwrap_or(0)
}

pub(crate) fn flag(value: &Value, key: &str) -> bool {
    value.get(key).and_then(Value::as_bool) == Some(true)
}

/// Present and not null.
pub(crate) fn set(value: &Value, key: &str) -> bool {
    value.get(key).is_some_and(|v| !v.is_null())
}

pub(crate) fn time_ms(value: &Value, key: &str) -> Option<i64> {
    opt_text(value, key).and_then(time::parse_iso_utc_ms)
}

pub(crate) fn by_id<'a>(rows: &'a [Value], id: &str) -> Option<&'a Value> {
    rows.iter().find(|row| text(row, "id") == id)
}

/// `sessionHasBackgroundWork`: whether ending the session for this thread would
/// cut work off.
pub(crate) fn session_is_busy(env: &crate::Env<'_>, session: &Value, thread_id: &str) -> bool {
    let shared =
        session["capabilities"]["sessions"]["supportsMultipleProviderThreadsPerSession"] == true;
    env.live_sessions
        .iter()
        .find(|open| open.id == text(session, "id"))
        .is_some_and(|open| {
            if shared {
                open.busy_threads.iter().any(|id| id == thread_id)
            } else {
                open.busy
            }
        })
}

/// A run that still owns the thread's provider turn.
pub(crate) fn is_active_run(run: &Value) -> bool {
    matches!(
        text(run, "status"),
        "preparing" | "starting" | "running" | "waiting"
    )
}

pub(crate) fn cancelled_before_start(run: &Value) -> bool {
    text(run, "status") == "cancelled"
        && !set(run, "startedAt")
        && !set(run, "restartContinuationOfRunId")
}

/// Held queues can execute out of ordinal order; unfinished runs count as latest.
pub(crate) fn run_ran_after(run: &Value, other: &Value) -> bool {
    let end = |r: &Value| time_ms(r, "completedAt").unwrap_or(i64::MAX);
    if end(run) == end(other) {
        int(run, "ordinal") > int(other, "ordinal")
    } else {
        end(run) > end(other)
    }
}

pub(crate) fn latest_executed_run(runs: &[Value]) -> Option<&Value> {
    let mut latest: Option<&Value> = None;
    for run in runs {
        let status = text(run, "status");
        if status == "queued" || (status == "cancelled" && !set(run, "startedAt")) {
            continue;
        }
        if latest.is_none_or(|current| run_ran_after(run, current)) {
            latest = Some(run);
        }
    }
    latest
}

pub(crate) fn next_run_ordinal(runs: &[Value]) -> i64 {
    runs.iter()
        .map(|run| int(run, "ordinal"))
        .max()
        .unwrap_or(0)
        .max(0)
        + 1
}

/// Commands decide as if the latest run were still `waiting` until its turn-end
/// capture commits, so steers and queued turns line up behind the capture.
pub(crate) fn hold_run_awaiting_capture(
    state: &dyn State,
    mut runs: Vec<Value>,
) -> Result<Vec<Value>, StateError> {
    let latest = runs
        .iter()
        .filter(|run| text(run, "status") != "queued" && !cancelled_before_start(run))
        .max_by_key(|run| int(run, "ordinal"));
    let Some(latest) = latest else {
        return Ok(runs);
    };
    if text(latest, "status") != "completed" || set(latest, "checkpointId") {
        return Ok(runs);
    }
    let id = text(latest, "id").to_string();
    if !state.effect_unsettled(&format!("effect:checkpoint.capture:{id}"))? {
        return Ok(runs);
    }
    if let Some(run) = runs.iter_mut().find(|run| text(run, "id") == id)
        && let Some(run) = run.as_object_mut()
    {
        run.insert("status".to_string(), "waiting".into());
        run.insert("completedAt".to_string(), Value::Null);
    }
    Ok(runs)
}

/// Whether a Stop for this run is recorded and not withdrawn.
pub(crate) fn stop_reached_run(
    state: &dyn State,
    thread_id: &str,
    run_id: &str,
) -> Result<bool, StateError> {
    Ok(state.rows(thread_id, Table::TurnItems)?.iter().any(|item| {
        text(item, "type") == "run_interrupt_request"
            && text(item, "runId") == run_id
            && text(item, "status") != "cancelled"
    }))
}

/// Ordinal of the latest started, not rolled back, fresh-context run.
pub(crate) fn context_boundary_ordinal(runs: &[Value], turn_items: &[Value]) -> i64 {
    runs.iter().fold(0, |boundary, run| {
        let status = text(run, "status");
        if flag(run, "freshContext")
            && status != "queued"
            && status != "rolled_back"
            && !cancelled_before_start(run)
            && int(run, "ordinal") > boundary
            && !is_scheduled_fresh_run(run, turn_items)
        {
            int(run, "ordinal")
        } else {
            boundary
        }
    })
}

/// The schedule that sent the run's prompt, when one did.
pub(crate) fn scheduled_run_task_id<'a>(run: &Value, turn_items: &'a [Value]) -> Option<&'a str> {
    let prompts = turn_items.iter().filter(|item| {
        text(item, "type") == "user_message"
            && matches!(text(item, "inputIntent"), "turn_start" | "queued_turn")
    });
    let by_run = prompts
        .clone()
        .filter(|item| text(item, "runId") == text(run, "id"))
        .min_by_key(|item| int(item, "ordinal"));
    by_run
        .or_else(|| {
            prompts
                .clone()
                .find(|item| text(item, "messageId") == text(run, "userMessageId"))
        })
        .and_then(|item| opt_text(item, "scheduledTaskId"))
}

pub(crate) fn is_scheduled_fresh_run(run: &Value, turn_items: &[Value]) -> bool {
    flag(run, "freshContext") && scheduled_run_task_id(run, turn_items).is_some()
}

/// `delegatedCompletion` and `notification` messages queue in their own lanes.
fn queue_lane(message: Option<&Value>) -> usize {
    match message {
        Some(message) if set(message, "delegatedCompletion") => 0,
        Some(message) if set(message, "notification") => 1,
        _ => 2,
    }
}

/// Queued runs in the order they will start.
pub(crate) fn queued_runs_in_delivery_order<'a>(
    runs: &'a [Value],
    messages: &[Value],
) -> Vec<&'a Value> {
    let mut queued: Vec<&Value> = runs
        .iter()
        .filter(|run| text(run, "status") == "queued")
        .collect();
    if queued.len() < 2 {
        return queued;
    }
    let lane_of = |run: &Value| queue_lane(by_id(messages, text(run, "userMessageId")));
    let position = |run: &Value| {
        run.get("queuePosition")
            .and_then(Value::as_i64)
            .unwrap_or_else(|| int(run, "ordinal"))
    };
    queued.sort_by_key(|run| (position(run), int(run, "ordinal")));
    if queued.iter().all(|run| lane_of(run) == 2) {
        return queued;
    }
    let lanes: [Vec<&Value>; 3] = [0, 1, 2].map(|lane| {
        queued
            .iter()
            .copied()
            .filter(|run| lane_of(run) == lane)
            .collect()
    });
    let mut index = [0usize; 3];
    let mut ordered = Vec::with_capacity(queued.len());
    loop {
        let mut next: Option<(usize, &Value)> = None;
        for (lane, runs) in lanes.iter().enumerate() {
            if let Some(run) = runs.get(index[lane])
                && next.is_none_or(|(_, best)| {
                    time_ms(run, "requestedAt") < time_ms(best, "requestedAt")
                })
            {
                next = Some((lane, run));
            }
        }
        let Some((lane, run)) = next else {
            return ordered;
        };
        ordered.push(run);
        index[lane] += 1;
    }
}

pub(crate) fn model_selections_equal(left: &Value, right: &Value) -> bool {
    let options = |selection: &Value| {
        let mut options: Vec<(String, Value)> = selection
            .get("options")
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .map(|option| {
                        (
                            text(option, "id").to_string(),
                            option.get("value").cloned().unwrap_or(Value::Null),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        options.sort_by(|a, b| a.0.cmp(&b.0));
        options
    };
    text(left, "instanceId") == text(right, "instanceId")
        && text(left, "model") == text(right, "model")
        && options(left) == options(right)
}

/// `/compact` and `/logout`, which the provider runs itself.
pub(crate) fn is_native_maintenance(message: &Value) -> bool {
    let no_attachments = message
        .get("attachments")
        .and_then(Value::as_array)
        .is_none_or(Vec::is_empty);
    no_attachments
        && matches!(
            text(message, "text").trim().to_lowercase().as_str(),
            "/compact" | "/logout"
        )
}

/// A whole message such as `/review args`.
pub(crate) fn is_slash_command(message: &Value) -> bool {
    let no_attachments = message
        .get("attachments")
        .and_then(Value::as_array)
        .is_none_or(Vec::is_empty);
    let Some(rest) = text(message, "text").trim().strip_prefix('/') else {
        return false;
    };
    let name_len = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | ':' | '-')))
        .unwrap_or(rest.len());
    no_attachments
        && name_len > 0
        && rest[name_len..]
            .chars()
            .next()
            .is_none_or(char::is_whitespace)
}

/// A wake whose output the provider already produced and buffered.
pub(crate) fn is_buffered_provider_notification(message: &Value) -> bool {
    text(message, "createdBy") == "agent"
        && text(message, "creationSource") == "provider"
        && set(message, "notification")
        && !set(message, "delegatedCompletion")
}

/// Whether the message's model follows the conversation, not its queued run.
pub(crate) fn follows_current_conversation(message: Option<&Value>) -> bool {
    message.is_some_and(|message| {
        set(message, "delegatedCompletion")
            || flag(message, "followsThreadSelection")
            || (message
                .get("notification")
                .and_then(|n| n.get("source"))
                .is_some_and(|source| text(source, "kind") == "monitor")
                && !is_buffered_provider_notification(message))
    })
}

/// Task reports are delivered by rules of their own, which are not ported.
pub(crate) fn has_unported_notification(message: &Value) -> bool {
    message
        .get("notification")
        .and_then(|n| n.get("source"))
        .is_some_and(|source| text(source, "kind") == "delegated_task")
}

/// The server telling a thread how a thread it launched ended. It is steered
/// only where the agent confirms reading it, and queued again until it does.
pub fn is_launch_completion(message: &Value) -> bool {
    let source = &message["notification"]["source"];
    message["creationSource"] == "server"
        && source["kind"] == "system"
        && set(source, "launchedThreadId")
}

/// The timeline shows a notification message as a notice, not a user prompt.
pub(crate) fn notification_turn_item(mut item: Value, message: &Value) -> Value {
    let (Some(Value::Object(notification)), Some(fields)) =
        (message.get("notification"), item.as_object_mut())
    else {
        return item;
    };
    for key in [
        "messageId",
        "inputIntent",
        "text",
        "attachments",
        "createdBy",
        "creationSource",
        "scheduledTaskId",
        "modelSwitch",
    ] {
        fields.remove(key);
    }
    fields.insert("type".to_string(), "notification".into());
    fields.extend(notification.clone());
    item
}

/// A `/goal` command, as `parseGoalCommand` reads one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Goal {
    Show,
    Clear,
    Pause,
    Resume,
    Set,
}

impl Goal {
    /// `goalCommandStopsActiveRun`: whether it starts or ends goal work.
    pub(crate) fn stops_the_run(self, status: &str) -> bool {
        match self {
            Goal::Set | Goal::Resume => true,
            Goal::Clear | Goal::Pause => status == "active",
            Goal::Show => false,
        }
    }
}

pub(crate) fn parse_goal(message: &Value) -> Option<Goal> {
    if message["attachments"]
        .as_array()
        .is_some_and(|attachments| !attachments.is_empty())
    {
        return None;
    }
    let argument = text(message, "text").trim().strip_prefix("/goal")?;
    if argument.chars().next().is_some_and(|c| !c.is_whitespace()) {
        return None;
    }
    Some(match argument.trim().to_lowercase().as_str() {
        "" | "edit" => Goal::Show,
        "clear" => Goal::Clear,
        "pause" => Goal::Pause,
        "resume" => Goal::Resume,
        _ => Goal::Set,
    })
}

/// The driver, when the instance runs `/goal` itself.
fn goal_driver(env: &Env<'_>, instance_id: &str) -> Option<String> {
    let info = env.providers.get(instance_id)?;
    let native = info.capabilities["turns"]["supportsNativeGoals"] == true;
    (native || matches!(info.driver.as_str(), "codex" | "claudeAgent")).then_some(info.driver)
}

/// The message's goal command, when the instance it goes to takes one.
pub(crate) fn goal_command(env: &Env<'_>, message: &Value, instance_id: &str) -> Option<Goal> {
    parse_goal(message).filter(|_| goal_driver(env, instance_id).is_some())
}

/// A goal control the agent lacks could be taken for a new objective.
pub(crate) fn ensure_goal_supported(
    env: &Env<'_>,
    message: &Value,
    instance_id: &str,
) -> Result<(), Refusal> {
    let Some(goal) = parse_goal(message).filter(|goal| *goal != Goal::Set) else {
        return Ok(());
    };
    match goal_driver(env, instance_id).as_deref() {
        Some("antigravity") => Err(rejected(
            "Antigravity accepts /goal followed by an objective. Interrupt the running turn, then ask Antigravity to stop the current goal.",
        )),
        Some("claudeAgent") if matches!(goal, Goal::Pause | Goal::Resume) => Err(rejected(
            "Claude goals cannot be paused or resumed. Send /goal clear to remove the goal.",
        )),
        _ => Ok(()),
    }
}

/// The run whose message a resume still has to send: the provider never took it.
/// `unsentManualContinuationSource`.
pub fn unsent_resume_source<'a>(
    run: &Value,
    runs: &'a [Value],
    attempts: &[Value],
    turns: &[Value],
) -> Option<&'a Value> {
    let accepted: HashSet<&str> = turns
        .iter()
        .filter(|turn| turn["promptDropped"] != true)
        .map(|turn| text(turn, "runAttemptId"))
        .collect();
    let latest = |run_id: &str, matches: &dyn Fn(&Value) -> bool| {
        attempts
            .iter()
            .filter(|attempt| text(attempt, "runId") == run_id && matches(attempt))
            .map(|attempt| int(attempt, "attemptOrdinal"))
            .max()
            .unwrap_or(0)
    };
    let mut source_id = opt_text(run, "manualContinuationOfRunId");
    let mut visited = HashSet::new();
    while let Some(id) = source_id.filter(|id| visited.insert(*id)) {
        let source = runs.iter().find(|source| text(source, "id") == id)?;
        let taken = latest(id, &|attempt| accepted.contains(text(attempt, "id")));
        // Only a later steering restart's message is unsent after one was taken.
        if latest(id, &|attempt| text(attempt, "reason") == "steering_restart") > taken {
            return Some(source);
        }
        if taken > 0 {
            return None;
        }
        source_id = opt_text(source, "manualContinuationOfRunId");
        if source_id.is_none() {
            return Some(source);
        }
    }
    None
}

/// The failure the latest attempt of a failed run reported at its root.
pub(crate) fn latest_root_failure<'a>(run: &Value, turn_items: &'a [Value]) -> Option<&'a Value> {
    if text(run, "status") != "failed" {
        return None;
    }
    turn_items
        .iter()
        .filter(|item| {
            text(item, "type") == "error"
                && text(item, "status") == "failed"
                && text(item, "runId") == text(run, "id")
                && item.get("nodeId") == run.get("rootNodeId")
        })
        .max_by_key(|item| {
            (
                time_ms(item, "updatedAt"),
                int(item, "ordinal"),
                text(item, "id"),
            )
        })
        .and_then(|item| item.get("failure"))
}

/// Waits before retrying a resume the provider refused with no later reset.
const REFUSED_RESUME_MINUTES: [i64; 3] = [2, 5, 15];

/// A usage-limit failure's reset when it is after the run ended; None when the
/// run was not limited.
fn later_limit_reset(run: &Value, turn_items: &[Value]) -> Option<Option<String>> {
    let failure = latest_root_failure(run, turn_items)?;
    if text(failure, "class") != "usage_limit" {
        return None;
    }
    let ended = time_ms(run, "completedAt").or_else(|| time_ms(run, "requestedAt"))?;
    Some(
        opt_text(failure, "resetAt")
            .filter(|at| time::parse_iso_utc_ms(at).is_some_and(|reset| reset > ended))
            .map(String::from),
    )
}

/// The run a usage limit stopped the thread on: `usageLimitBlockedRun`.
pub(crate) fn usage_limit_blocked_run<'a>(
    runs: &'a [Value],
    turn_items: &[Value],
) -> Option<&'a Value> {
    latest_executed_run(runs).filter(|run| {
        text(run, "status") == "failed"
            && latest_root_failure(run, turn_items)
                .is_some_and(|failure| text(failure, "class") == "usage_limit")
    })
}

/// When recovery may resume `run`: `usageLimitRecoveryResetAt`.
pub(crate) fn usage_limit_reset_at(
    run: &Value,
    runs: &[Value],
    turn_items: &[Value],
) -> Option<String> {
    if let Some(at) = later_limit_reset(run, turn_items)? {
        return Some(at);
    }
    let mut refusals = 0;
    let mut current = run;
    while refusals <= REFUSED_RESUME_MINUTES.len()
        && set(current, "usageLimitContinuationOfRunId")
        && later_limit_reset(current, turn_items) == Some(None)
    {
        refusals += 1;
        let source = text(current, "usageLimitContinuationOfRunId");
        match by_id(runs, source) {
            Some(run) => current = run,
            None => break,
        }
    }
    let minutes = REFUSED_RESUME_MINUTES.get(refusals.checked_sub(1)?)?;
    let ended = time_ms(run, "completedAt").or_else(|| time_ms(run, "requestedAt"))?;
    Some(time::format_iso_ms(ended + minutes * 60_000))
}

/// A provider's latest run stopped on its usage limit and nothing ran after it.
/// With `now_ms` (automatic starts), a run on another provider since does not
/// lift a reported reset still in the future.
pub(crate) fn usage_limit_holds_queue(
    runs: &[Value],
    turn_items: &[Value],
    sessions: &[Value],
    instance_id: &str,
    now_ms: Option<i64>,
) -> bool {
    let session_error = sessions
        .iter()
        .filter(|s| text(s, "providerInstanceId") == instance_id)
        .max_by_key(|s| time_ms(s, "updatedAt"))
        .and_then(|s| opt_text(s, "lastError"));
    let own: Vec<Value> = runs
        .iter()
        .filter(|run| text(run, "providerInstanceId") == instance_id)
        .cloned()
        .collect();
    let Some(limited) = latest_executed_run(&own).filter(|run| text(run, "status") == "failed")
    else {
        return false;
    };
    let failure = latest_root_failure(limited, turn_items);
    let class = failure.map(|f| text(f, "class"));
    // A session error that is not this failure's message hides its class.
    let message = failure.map(|f| text(f, "message"));
    if session_error.is_some_and(|error| Some(error) != message) || class != Some("usage_limit") {
        return false;
    }
    if latest_executed_run(runs).is_some_and(|run| text(run, "id") == text(limited, "id")) {
        return true;
    }
    now_ms.is_some_and(|now| {
        failure
            .and_then(|f| time_ms(f, "resetAt"))
            .is_some_and(|reset| reset > now)
    })
}
