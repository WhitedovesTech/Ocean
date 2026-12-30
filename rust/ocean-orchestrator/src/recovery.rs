//! `ProviderRuntimeRecoveryService`: what the server writes for one thread when
//! it starts again (or shuts down) and no provider process survived. Runs cut
//! short are cancelled, unsent prompts are kept, and a run that may continue
//! gets its continuation effect.

use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};

use crate::{
    CancelUnsettledEffects, Env, PendingEffect, PendingEvent, Refusal, State, ids, restart_note::*,
    rules::*, state::Table,
};

/// Effects a dead server process leaves that nothing may run again.
pub const PROCESS_BOUND_EFFECTS: [&str; 7] = [
    "provider-session.apply-model-selection",
    "provider-session.apply-thread-title",
    "provider-turn.start",
    "provider-turn.interrupt",
    "provider-turn.steer",
    "provider-turn.restart",
    "runtime-request.respond",
];

/// Effects that are safe to run again after the process ended.
pub const REPLAY_SAFE_EFFECTS: [&str; 11] = [
    "provider-runtime.continue",
    "provider-session.detach",
    "provider-thread.rollback",
    "checkpoint.capture",
    "scheduled-tasks.cleanup",
    "terminal.cleanup",
    "preview.cleanup",
    "attachment.cleanup",
    "thread-content.purge",
    "thread-title.generate",
    "delegated-tasks.stop",
];

/// A resend left at shutdown is only replayed this soon.
const MAX_USER_RESEND_AGE_MS: i64 = 30 * 60_000;
const MAX_RESENDS: usize = 3;
const MAX_CONTINUATION_CHAIN: i64 = 3;
const CONTINUATION_LOOP_WINDOW_MS: i64 = 5 * 60_000;
const CONTINUE_PROMPT: &str = "Continue where you left off. Your last turn was cut short, so a command or other action it started may have finished or may still be running. Before you repeat one that changes state, confirm it did not take effect and is not still running; if you cannot tell, say so instead of repeating it.";

/// The slice of one thread that recovery reads, as
/// `getRuntimeRecoveryProjection` selects it.
#[derive(Debug, Clone, Default)]
pub struct RecoveryRecords {
    pub thread: Value,
    pub runs: Vec<Value>,
    pub attempts: Vec<Value>,
    pub nodes: Vec<Value>,
    pub subagents: Vec<Value>,
    pub provider_sessions: Vec<Value>,
    pub provider_threads: Vec<Value>,
    pub provider_turns: Vec<Value>,
    pub requests: Vec<Value>,
    /// Streaming messages of active runs.
    pub messages: Vec<Value>,
    pub turn_items: Vec<Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    Startup,
    Shutdown,
}

impl Trigger {
    fn name(self) -> &'static str {
        match self {
            Self::Startup => "startup",
            Self::Shutdown => "shutdown",
        }
    }

    fn past(self) -> &'static str {
        match self {
            Self::Startup => "restarted",
            Self::Shutdown => "shut down",
        }
    }
}

/// One thread's recovery.
#[derive(Debug, Default)]
pub struct Reconciled {
    /// The receipt's command id, when anything is written.
    pub command_id: String,
    pub events: Vec<PendingEvent>,
    /// The restart continuation, committed with the events.
    pub effects: Vec<PendingEffect>,
    /// Unsettled effects of the thread to cancel, with or without events.
    pub cancel: Option<CancelUnsettledEffects>,
    /// Prompts to send again, written after the outbox is drained.
    pub resends: Vec<PendingEffect>,
}

fn active(status: &str) -> bool {
    matches!(status, "pending" | "running" | "waiting")
}

fn app_owned_delegation(task: &Value) -> bool {
    text(task, "origin") == "app_owned" && (set(task, "childThreadId") || set(task, "remoteChild"))
}

fn background_capable(item_type: &str) -> bool {
    matches!(item_type, "command_execution" | "dynamic_tool" | "subagent")
}

fn with(record: &Value, changes: Value) -> Value {
    let mut record = record.clone();
    if let (Some(object), Value::Object(changes)) = (record.as_object_mut(), changes) {
        object.extend(changes);
    }
    record
}

fn cancelled_item(item: &Value, now: &str) -> Value {
    if text(item, "type") == "secret_request" && text(item, "secretStatus") == "pending" {
        return with(
            item,
            json!({
                "status": "cancelled",
                "secretStatus": "cancelled",
                "completedAt": now,
                "updatedAt": now,
            }),
        );
    }
    let mut cancelled = with(
        item,
        json!({ "status": "cancelled", "completedAt": now, "updatedAt": now }),
    );
    if item.get("streaming").is_some() {
        cancelled["streaming"] = json!(false);
    }
    cancelled
}

fn unread_steer(item: &Value) -> bool {
    text(item, "status") == "pending"
        && match text(item, "type") {
            "user_message" => matches!(
                text(item, "inputIntent"),
                "steer" | "promoted_queued_to_steer"
            ),
            "notification" => {
                text(&item["source"], "kind") == "system"
                    && set(&item["source"], "launchedThreadId")
            }
            _ => false,
        }
}

/// Events as they are pushed: each takes its id then.
struct Events<'a, 'e> {
    env: &'a mut Env<'e>,
    thread_id: String,
    list: Vec<PendingEvent>,
}

#[derive(Default, Clone, Copy)]
struct Route<'a> {
    run_id: Option<&'a str>,
    node_id: Option<&'a str>,
    instance: Option<&'a str>,
    driver: Option<&'a str>,
}

impl Events<'_, '_> {
    fn push(&mut self, event_type: &str, route: Route<'_>, payload: Value) {
        let mut event = self.env.event(event_type, &self.thread_id, payload);
        event.run_id = route.run_id.map(str::to_string);
        event.node_id = route.node_id.map(str::to_string);
        event.provider_instance_id = route.instance.map(str::to_string);
        event.driver = route.driver.map(str::to_string);
        self.list.push(event);
    }

    fn written(&self, event_type: &str) -> HashSet<String> {
        self.list
            .iter()
            .filter(|event| event.event_type == event_type)
            .map(|event| text(&event.payload, "id").to_string())
            .collect()
    }
}

fn of_run<'a>(run: &'a Value) -> Route<'a> {
    Route {
        run_id: opt_text(run, "id"),
        instance: opt_text(run, "providerInstanceId"),
        ..Route::default()
    }
}

fn message_by_id<'a>(messages: &'a [Value], run: &Value) -> Option<&'a Value> {
    by_id(messages, text(run, "userMessageId"))
}

pub(crate) fn stop_requested(
    state: &dyn State,
    thread: &Value,
    source: &Value,
) -> Result<bool, Refusal> {
    let requested = |thread_id: &str, run_id: &str| -> Result<bool, Refusal> {
        Ok(state.rows(thread_id, Table::TurnItems)?.iter().any(|item| {
            text(item, "type") == "run_interrupt_request"
                && text(item, "status") == "completed"
                && text(item, "runId") == run_id
        }))
    };
    if requested(text(thread, "id"), text(source, "id"))? {
        return Ok(true);
    }
    let lineage = &thread["lineage"];
    let task_id = opt_text(source, "delegatedTaskId").or_else(|| {
        (text(&thread["forkedFrom"], "type") == "node")
            .then(|| opt_text(&thread["forkedFrom"], "nodeId"))
            .flatten()
    });
    let (Some(parent), Some(task_id)) = (opt_text(lineage, "parentThreadId"), task_id) else {
        return Ok(false);
    };
    if text(lineage, "relationshipToParent") != "subagent" {
        return Ok(false);
    }
    let subagents = state.rows(parent, Table::Subagents)?;
    // A settled task no longer owns later work in its thread.
    let Some(task) = by_id(&subagents, task_id)
        .filter(|task| set(task, "runId") && !set(task, "result") && active(text(task, "status")))
    else {
        return Ok(false);
    };
    requested(parent, text(task, "runId"))
}

/// A shell or monitor the provider thread still waits on.
fn open_awaited_work(records: &RecoveryRecords, provider_thread: &Value) -> bool {
    let id = text(provider_thread, "id");
    records.turn_items.iter().any(|item| {
        active(text(item, "status"))
            && !(text(item, "type") == "subagent" && app_owned_delegation(item))
            && cancelled_item_work(item, None).is_some_and(|work| is_awaited(&work))
            && awaiting_provider_thread(item, &records.runs) == Some(id)
    }) || (!set(provider_thread, "ownerNodeId")
        && provider_thread["pendingBackgroundTasks"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|task| is_awaited(&roster_task_work(task))))
}

/// `restartContinuationRun`: the run a restart should continue.
fn continuation_run<'a>(
    records: &'a RecoveryRecords,
    runs: &'a [Value],
    sessions: &[&Value],
    now: &str,
) -> Option<&'a Value> {
    let run = runs
        .iter()
        .filter(|run| text(run, "status") != "queued" && !never_started(run))
        .fold(None::<&Value>, |latest, run| match latest {
            Some(latest) if !run_ran_after(run, latest) => Some(latest),
            _ => Some(run),
        })?;
    let status = text(run, "status");
    let prepared = status == "starting" && set(run, "restartContinuationOfRunId");
    let settled = matches!(status, "completed" | "waiting");
    if status != "running" && !prepared && !settled {
        return None;
    }
    let thread = &records.thread;
    if continuation_blocked(
        thread,
        &records.requests,
        &records.provider_turns,
        &records.turn_items,
        run,
        now,
        settled,
    )
    .is_some()
    {
        return None;
    }
    let live_turn_required = !prepared && !settled;
    if thread.get("providerInstanceId") != run.get("providerInstanceId") {
        return None;
    }
    let provider_thread = by_id(&records.provider_threads, text(run, "providerThreadId"))?;
    let native = &provider_thread["nativeThreadRef"];
    let thread_status = text(provider_thread, "status");
    if provider_thread.get("appThreadId") != thread.get("id")
        || set(provider_thread, "ownerNodeId")
        || provider_thread.get("providerInstanceId") != run.get("providerInstanceId")
        || !set(native, "nativeId")
        || text(native, "strength") != "strong"
        || native.get("driver") != provider_thread.get("driver")
        || (live_turn_required && thread_status != "active")
        || matches!(thread_status, "closed" | "archived")
    {
        return None;
    }
    let session = sessions
        .iter()
        .find(|session| session.get("id") == provider_thread.get("providerSessionId"))?;
    if session.get("providerInstanceId") != run.get("providerInstanceId")
        || session.get("driver") != provider_thread.get("driver")
        || (!prepared && matches!(text(session, "status"), "stopped" | "error"))
    {
        return None;
    }
    if settled {
        return open_awaited_work(records, provider_thread).then_some(run);
    }
    if live_turn_required
        && !records.provider_turns.iter().any(|turn| {
            turn.get("providerThreadId") == provider_thread.get("id")
                && turn.get("runAttemptId") == run.get("activeAttemptId")
                && text(turn, "status") == "running"
        })
    {
        return None;
    }
    Some(run)
}

/// Runs the provider never accepted read as never started.
fn rewind_unaccepted(state: &dyn State, records: &RecoveryRecords) -> Result<Vec<Value>, Refusal> {
    let thread_id = text(&records.thread, "id");
    let candidates: HashSet<&str> = records
        .runs
        .iter()
        .filter(|run| {
            (text(run, "status") == "running"
                || (text(run, "status") == "starting" && set(run, "startedAt")))
                && set(run, "activeAttemptId")
        })
        .map(|run| text(run, "id"))
        .collect();
    let mut runs = records.runs.clone();
    if candidates.is_empty() {
        return Ok(runs);
    }
    let attempts = state.rows(thread_id, Table::Attempts)?;
    let turns = state.rows(thread_id, Table::ProviderTurns)?;
    for run in &mut runs {
        let id = text(run, "id");
        if !candidates.contains(id) {
            continue;
        }
        let accepted = turns.iter().any(|turn| {
            turn.get("runAttemptId") == run.get("activeAttemptId")
                || attempts.iter().any(|attempt| {
                    text(attempt, "runId") == id && attempt.get("id") == turn.get("runAttemptId")
                })
        });
        if !accepted {
            run["status"] = json!("starting");
            run["startedAt"] = Value::Null;
        }
    }
    Ok(runs)
}

/// Reconciles one thread. `stopped` holds the sessions earlier threads of this
/// pass stopped, which still count as live for a continuation.
pub fn reconcile(
    state: &dyn State,
    records: &RecoveryRecords,
    trigger: Trigger,
    continue_after_restart: bool,
    stopped: &HashMap<String, Value>,
    env: &mut Env<'_>,
) -> Result<Reconciled, Refusal> {
    let thread = &records.thread;
    let thread_id = text(thread, "id").to_string();
    let now_ms = env.now_ms;
    let now = env.now_iso();
    let stored_runs = &records.runs;
    let all_runs = rewind_unaccepted(state, records)?;

    let mut runs: Vec<&Value> = Vec::new();
    for run in all_runs.iter().filter(|run| {
        matches!(
            text(run, "status"),
            "preparing" | "starting" | "running" | "waiting"
        ) || text(run, "status") == "queued"
    }) {
        if !is_active_run(run) {
            continue;
        }
        if text(run, "status") == "waiting" {
            let command = format!("command:effect:checkpoint.capture:{}", text(run, "id"));
            let replayable = state.effects_of_command(&command)?.iter().any(|effect| {
                text(effect, "type") == "checkpoint.capture"
                    && matches!(text(effect, "status"), "pending" | "running")
            });
            if replayable {
                continue;
            }
        }
        runs.push(run);
    }

    let pending_requests: Vec<&Value> = records
        .requests
        .iter()
        .filter(|request| text(request, "status") == "pending")
        .collect();
    let question_item = |request: &Value| {
        records.turn_items.iter().rfind(|item| {
            text(item, "type") == "user_input_request" && item.get("requestId") == request.get("id")
        })
    };
    let native_subagent_thread = text(&thread["lineage"], "relationshipToParent") == "subagent"
        && text(thread, "creationSource") == "provider";
    // A lost callback cannot resume; a stored question is answered by message.
    let questions: Vec<&Value> = pending_requests
        .iter()
        .copied()
        .filter(|request| {
            text(request, "kind") == "user_input"
                && text(&request["responseCapability"], "type") == "live"
                && !native_subagent_thread
                && question_item(request).is_some_and(|item| {
                    item.get("nodeId") == request.get("nodeId")
                        && item["questions"].as_array().is_some_and(|questions| {
                            !questions.is_empty()
                                && questions
                                    .iter()
                                    .all(|q| !text(q, "question").trim().is_empty())
                        })
                })
        })
        .collect();
    let message_requests: Vec<&Value> = pending_requests
        .iter()
        .copied()
        .filter(|request| {
            questions.iter().any(|q| q.get("id") == request.get("id"))
                || (text(&request["responseCapability"], "type") == "message"
                    && (text(request, "kind") != "user_input"
                        || question_item(request)
                            .is_some_and(|item| item.get("nodeId") == request.get("nodeId"))))
        })
        .collect();
    let kept_nodes: HashSet<&str> = message_requests
        .iter()
        .map(|request| text(request, "nodeId"))
        .collect();
    let requests: Vec<&Value> = pending_requests
        .iter()
        .copied()
        .filter(|request| {
            !message_requests
                .iter()
                .any(|m| m.get("id") == request.get("id"))
        })
        .collect();
    // Delegated task rows stay open: the child settles them.
    let delegated_nodes: HashSet<&str> = records
        .subagents
        .iter()
        .filter(|task| app_owned_delegation(task))
        .map(|task| text(task, "id"))
        .chain(
            records
                .turn_items
                .iter()
                .filter(|item| text(item, "type") == "subagent" && app_owned_delegation(item))
                .map(|item| text(item, "subagentId")),
        )
        .collect();
    let detail = format!(
        "Cancelled because the server {} before the provider work completed.",
        trigger.past()
    );
    let command_id = format!(
        "command:runtime-reconcile:{}:{thread_id}:{now}",
        trigger.name()
    );

    let unstarted: Vec<&Value> = runs
        .iter()
        .copied()
        .filter(|run| {
            text(run, "status") == "starting"
                && never_started(run)
                && !records
                    .provider_turns
                    .iter()
                    .any(|turn| turn.get("runAttemptId") == run.get("activeAttemptId"))
                && !pending_requests.iter().any(|request| {
                    records.nodes.iter().any(|node| {
                        node.get("id") == request.get("nodeId")
                            && node.get("runId") == run.get("id")
                    })
                })
        })
        .collect();
    let queued: Vec<&Value> = all_runs
        .iter()
        .filter(|run| text(run, "status") == "queued")
        .collect();
    let messages = state.rows(&thread_id, Table::Messages)?;
    let pending_messages: Vec<Value> = unstarted
        .iter()
        .chain(queued.iter())
        .filter_map(|run| message_by_id(&messages, run).cloned())
        .collect();
    let buffered: HashSet<&str> = queued
        .iter()
        .filter_map(|run| message_by_id(&messages, run))
        .filter(|message| is_buffered_provider_notification(message))
        .map(|message| text(message, "id"))
        .collect();
    let retryable: HashSet<&str> = pending_messages
        .iter()
        .filter(|message| {
            text(message, "createdBy") == "user"
                && !set(message, "scheduledTaskId")
                && !set(message, "notification")
                && !set(message, "delegatedCompletion")
        })
        .map(|message| text(message, "id"))
        .collect();

    let resend_candidates: Vec<&Value> = if continue_after_restart {
        unstarted
            .iter()
            .copied()
            .filter(|run| {
                let message_id = text(run, "userMessageId");
                if retryable.contains(message_id) {
                    // Only a first send that was never even started.
                    return int(run, "ordinal") == 1
                        && stored_runs.len() == 1
                        && text(&stored_runs[0], "status") == "starting"
                        && !set(&stored_runs[0], "startedAt")
                        && !flag(run, "queueHeld")
                        && pending_requests.is_empty();
                }
                // Nobody reviews a delegated, agent-sent or scheduled prompt.
                pending_messages.iter().any(|message| {
                    text(message, "id") == message_id
                        && !set(message, "notification")
                        && !set(message, "delegatedCompletion")
                        && (set(message, "scheduledTaskId")
                            || text(message, "creationSource") == "mcp")
                })
            })
            .collect()
    } else {
        Vec::new()
    };

    let mut result = Reconciled {
        command_id: command_id.clone(),
        ..Reconciled::default()
    };
    let mut resent: Vec<&Value> = Vec::new();
    for run in resend_candidates {
        let run_id = text(run, "id");
        if continuation_blocked(
            thread,
            &records.requests,
            &records.provider_turns,
            &records.turn_items,
            run,
            &now,
            false,
        )
        .is_some()
            || stop_requested(state, thread, run)?
        {
            continue;
        }
        let resend_command = format!("command:restart-resend:{run_id}");
        let earlier = state.effects_of_command(&resend_command)?;
        // Without a fresh unclaimed resend left at shutdown, a crash or a
        // stale quit needs the user to review their prompt.
        if trigger == Trigger::Startup
            && retryable.contains(text(run, "userMessageId"))
            && !earlier.iter().any(|effect| {
                text(effect, "status") == "pending"
                    && int(effect, "attemptCount") == 0
                    && time_ms(effect, "createdAt")
                        .is_some_and(|at| now_ms - at <= MAX_USER_RESEND_AGE_MS)
            })
        {
            continue;
        }
        if earlier
            .iter()
            .filter(|effect| int(effect, "attemptCount") > 0)
            .count()
            >= MAX_RESENDS
        {
            continue;
        }
        resent.push(run);
        result.resends.push(PendingEffect {
            effect_id: format!("effect:restart-resend:{run_id}:{command_id}"),
            command_id: resend_command,
            thread_id: thread_id.clone(),
            effect_type: "provider-turn.start".to_string(),
            payload: json!({ "type": "provider-turn.start", "runId": run_id }),
            available_at: None,
        });
    }

    let mut events = Events {
        env,
        thread_id: thread_id.clone(),
        list: Vec::new(),
    };
    for run in &resent {
        events.push("run.updated", of_run(run), (*run).clone());
    }
    let is_resent = |run: &Value| resent.iter().any(|r| r.get("id") == run.get("id"));
    let retryable_runs: Vec<&Value> = unstarted
        .iter()
        .copied()
        .filter(|run| retryable.contains(text(run, "userMessageId")) && !is_resent(run))
        .collect();
    let kept: Vec<&Value> = retryable_runs
        .iter()
        .chain(resent.iter())
        .copied()
        .collect();
    for run in &kept {
        for attempt in records.attempts.iter().filter(|attempt| {
            attempt.get("id") == run.get("activeAttemptId") && text(attempt, "status") == "running"
        }) {
            let route = Route {
                node_id: opt_text(attempt, "rootNodeId"),
                ..of_run(run)
            };
            events.push(
                "run-attempt.updated",
                route,
                with(attempt, json!({ "status": "pending", "startedAt": null })),
            );
        }
        for node in records.nodes.iter().filter(|node| {
            node.get("id") == run.get("rootNodeId") && text(node, "status") == "running"
        }) {
            let route = Route {
                node_id: opt_text(node, "id"),
                ..of_run(run)
            };
            events.push(
                "node.updated",
                route,
                with(node, json!({ "status": "pending", "startedAt": null })),
            );
        }
    }
    let turn_items = state.rows(&thread_id, Table::TurnItems)?;
    let user_items = |run_ids: &HashSet<&str>| -> Vec<&Value> {
        turn_items
            .iter()
            .filter(|item| {
                text(item, "type") == "user_message" && run_ids.contains(text(item, "runId"))
            })
            .collect()
    };
    let retryable_ids: HashSet<&str> = retryable_runs.iter().map(|run| text(run, "id")).collect();
    for item in user_items(&retryable_ids) {
        if !retryable.contains(text(item, "messageId")) {
            continue;
        }
        let route = Route {
            run_id: opt_text(item, "runId"),
            ..Route::default()
        };
        events.push(
            "turn-item.updated",
            route,
            with(
                item,
                json!({
                    "inputIntent": "queued_turn",
                    "status": "pending",
                    "startedAt": null,
                    "completedAt": null,
                    "updatedAt": now,
                }),
            ),
        );
    }
    let mut cut: Vec<&Value> = runs
        .iter()
        .copied()
        .filter(|run| !kept.iter().any(|k| k.get("id") == run.get("id")))
        .collect();
    let queued_owned: Vec<Value> = queued.iter().map(|run| (*run).clone()).collect();
    let in_order = queued_runs_in_delivery_order(&queued_owned, &pending_messages);
    let held: Vec<&Value> = retryable_runs
        .iter()
        .copied()
        .chain(in_order.iter().copied())
        .collect();
    for (index, run) in held.iter().enumerate() {
        if buffered.contains(text(run, "userMessageId")) {
            // A buffered wake's output is gone with the process.
            if let Some(original) = all_runs.iter().find(|r| r.get("id") == run.get("id")) {
                cut.push(original);
            }
            continue;
        }
        if flag(run, "queueHeld") && retryable_runs.is_empty() {
            continue;
        }
        let mut payload = with(run, json!({ "status": "queued", "queueHeld": true }));
        if !retryable_runs.is_empty() {
            payload["queuePosition"] = json!(index + 1);
        }
        events.push("run.updated", of_run(run), payload);
    }
    runs = cut;

    let unsent_resumes: HashSet<&str> = runs
        .iter()
        .filter(|run| !set(run, "startedAt") && set(run, "usageLimitContinuationOfRunId"))
        .map(|run| text(run, "id"))
        .collect();
    let recovery = &thread["limitRecovery"];
    // The unsent resume spent the worker's request id; a fresh one sends again.
    if flag(recovery, "autoResume") && !unsent_resumes.is_empty() {
        let limit = with(recovery, json!({ "requestId": command_id }));
        events.push(
            "thread.metadata-updated",
            Route::default(),
            with(thread, json!({ "limitRecovery": limit, "updatedAt": now })),
        );
    }
    let unsent_prompts = user_items(&unsent_resumes);
    let unsent_prompt_ids: HashSet<&str> =
        unsent_prompts.iter().map(|item| text(item, "id")).collect();
    for item in unsent_prompts {
        let mut payload = item.clone();
        if active(text(item, "status")) {
            payload["status"] = json!("cancelled");
            payload["completedAt"] = json!(now);
        }
        payload["inputIntent"] = json!("queued_turn");
        payload["updatedAt"] = json!(now);
        let route = Route {
            run_id: opt_text(item, "runId"),
            ..Route::default()
        };
        events.push("turn-item.updated", route, payload);
    }
    for question in &questions {
        let route = Route {
            node_id: opt_text(question, "nodeId"),
            ..Route::default()
        };
        events.push(
            "runtime-request.updated",
            route,
            with(
                question,
                json!({ "responseCapability": { "type": "message" } }),
            ),
        );
    }
    for request in &requests {
        let route = Route {
            node_id: opt_text(request, "nodeId"),
            ..Route::default()
        };
        events.push(
            "runtime-request.updated",
            route,
            with(
                request,
                json!({
                    "status": if trigger == Trigger::Startup { "expired" } else { "cancelled" },
                    "responseCapability": {
                        "type": "not_resumable",
                        "reason": format!(
                            "The server {} before this runtime request was resolved.",
                            trigger.past()
                        ),
                    },
                    "resolvedAt": now,
                }),
            ),
        );
        // A run this pass cuts ends its own cards; a background subagent's
        // belong to no run.
        let in_cut = |run_id: Option<&str>| {
            run_id.is_some_and(|id| runs.iter().any(|run| text(run, "id") == id))
        };
        if let Some(node) = records
            .nodes
            .iter()
            .find(|node| node.get("id") == request.get("nodeId"))
            && !in_cut(opt_text(node, "runId"))
        {
            let route = Route {
                run_id: opt_text(node, "runId"),
                node_id: opt_text(node, "id"),
                ..Route::default()
            };
            events.push(
                "node.updated",
                route,
                with(node, json!({ "status": "cancelled", "completedAt": now })),
            );
        }
        if let Some(card) = records.turn_items.iter().find(|item| {
            matches!(
                text(item, "type"),
                "approval_request" | "user_input_request"
            ) && item.get("requestId") == request.get("id")
        }) && !in_cut(opt_text(card, "runId"))
        {
            let route = Route {
                run_id: opt_text(card, "runId"),
                node_id: opt_text(card, "nodeId"),
                ..Route::default()
            };
            events.push("turn-item.updated", route, cancelled_item(card, &now));
        }
    }

    // Work the continuation is told about, by the thread that waits on it.
    let mut lost: Vec<(String, Vec<Value>)> = Vec::new();
    let mut lost_native: HashSet<String> = HashSet::new();
    let record_work = |lost: &mut Vec<(String, Vec<Value>)>, thread: Option<&str>, work: Value| {
        let Some(thread) = thread else { return };
        match lost.iter_mut().find(|(id, _)| id == thread) {
            Some((_, list)) => list.push(work),
            None => lost.push((thread.to_string(), vec![work])),
        }
    };
    let record_item =
        |lost: &mut Vec<(String, Vec<Value>)>, lost_native: &mut HashSet<String>, item: &Value| {
            if !background_capable(text(item, "type")) {
                return;
            }
            let awaiting = awaiting_provider_thread(item, &all_runs);
            let own = (opt_text(item, "providerThreadId") != awaiting)
                .then(|| by_id(&records.provider_threads, text(item, "providerThreadId")))
                .flatten();
            let resume = own.and_then(|thread| opt_text(&thread["nativeThreadRef"], "nativeId"));
            let Some(mut work) = cancelled_item_work(item, resume) else {
                return;
            };
            let native_id = opt_text(&item["nativeItemRef"], "nativeId");
            // The roster lists this shell too: record it once, keeping its wait.
            let roster = native_id
                .filter(|_| text(item, "type") == "command_execution")
                .and_then(|native| {
                    by_id(&records.provider_threads, awaiting?)?["pendingBackgroundTasks"]
                        .as_array()?
                        .iter()
                        .find(|task| {
                            text(task, "taskId") == native || text(task, "nativeItemId") == native
                        })
                });
            if roster.is_some_and(|task| flag(task, "awaited")) {
                work["awaited"] = json!(true);
            }
            record_work(lost, awaiting, work);
            if let Some(native) = native_id {
                lost_native.insert(native.to_string());
            }
            if let Some(task) = roster {
                lost_native.insert(text(task, "taskId").to_string());
            }
        };

    for run in &runs {
        let run_id = text(run, "id");
        // A cancelled run is skipped by the next send; an unbound worktree
        // setup stays retryable, as after Stop.
        let status = if text(run, "status") == "preparing"
            && text(&run["workspacePreparation"], "type") == "worktree"
            && !set(thread, "worktreePath")
        {
            "interrupted"
        } else {
            "cancelled"
        };
        events.push(
            "run.updated",
            of_run(run),
            with(
                run,
                json!({ "status": status, "queuePosition": null, "completedAt": now }),
            ),
        );
        for attempt in records.attempts.iter().filter(|attempt| {
            text(attempt, "runId") == run_id
                && matches!(text(attempt, "status"), "pending" | "running")
        }) {
            let route = Route {
                node_id: opt_text(attempt, "rootNodeId"),
                ..of_run(run)
            };
            events.push(
                "run-attempt.updated",
                route,
                with(attempt, json!({ "status": status, "completedAt": now })),
            );
        }
        for node in records.nodes.iter().filter(|node| {
            let id = text(node, "id");
            text(node, "runId") == run_id
                && !kept_nodes.contains(id)
                && !delegated_nodes.contains(id)
                && active(text(node, "status"))
        }) {
            let route = Route {
                node_id: opt_text(node, "id"),
                ..of_run(run)
            };
            events.push(
                "node.updated",
                route,
                with(node, json!({ "status": status, "completedAt": now })),
            );
        }
        for turn in records.provider_turns.iter().filter(|turn| {
            matches!(text(turn, "status"), "pending" | "running")
                && records.attempts.iter().any(|attempt| {
                    attempt.get("id") == turn.get("runAttemptId")
                        && text(attempt, "runId") == run_id
                })
        }) {
            let route = Route {
                node_id: opt_text(turn, "nodeId"),
                ..of_run(run)
            };
            events.push(
                "provider-turn.updated",
                route,
                with(turn, json!({ "status": "cancelled", "completedAt": now })),
            );
        }
        for message in records
            .messages
            .iter()
            .filter(|m| text(m, "runId") == run_id && flag(m, "streaming"))
        {
            let route = Route {
                node_id: opt_text(message, "nodeId"),
                ..of_run(run)
            };
            events.push(
                "message.updated",
                route,
                with(message, json!({ "streaming": false, "updatedAt": now })),
            );
        }
        for item in records.turn_items.iter().filter(|item| {
            text(item, "runId") == run_id
                && !unsent_prompt_ids.contains(text(item, "id"))
                && !opt_text(item, "nodeId").is_some_and(|node| kept_nodes.contains(node))
                && !(text(item, "type") == "subagent" && app_owned_delegation(item))
                // Cards answered by message wait on the user, not the run.
                && !matches!(
                    text(item, "type"),
                    "link_request" | "feedback_request" | "handoff_request"
                )
                && !unread_steer(item)
                && active(text(item, "status"))
        }) {
            // Cut native subagents do not resume; the continuation restarts them.
            if text(run, "status") == "waiting"
                || (text(item, "type") == "subagent" && text(item, "origin") == "provider_native")
            {
                record_item(&mut lost, &mut lost_native, item);
            }
            let payload = if status == "interrupted" && text(item, "type") == "command_execution" {
                with(
                    item,
                    json!({
                        "status": status,
                        "title": "Workspace preparation interrupted",
                        "output": detail,
                        "completedAt": now,
                        "updatedAt": now,
                    }),
                )
            } else {
                cancelled_item(item, &now)
            };
            let route = Route {
                node_id: opt_text(item, "nodeId"),
                ..of_run(run)
            };
            events.push("turn-item.updated", route, payload);
        }
        // Queued runs and unsent resumes leave no turn to explain.
        if text(run, "status") == "queued" || unsent_resumes.contains(run_id) {
            continue;
        }
        let mut row = json!({
            "threadId": thread_id,
            "runId": run_id,
            "nodeId": run["rootNodeId"],
            "providerThreadId": run["providerThreadId"],
            "providerTurnId": null,
            "nativeItemRef": null,
            "parentItemId": null,
            // The position is allocated as it is stored.
            "ordinal": 0,
            "startedAt": now,
            "completedAt": now,
            "updatedAt": now,
        });
        // Clients offer Retry on the row Stop writes.
        let fields = if status == "interrupted" {
            json!({
                "id": ids::run_signal_turn_item(run_id, "interrupt-result"),
                "type": "run_interrupt_result",
                "status": status,
                "title": "Interrupted",
                "message": format!("The server {} during worktree setup.", trigger.past()),
            })
        } else {
            json!({
                "id": ids::run_signal_turn_item(run_id, "server-recovery"),
                "type": "system_notice",
                "status": "completed",
                "title": if trigger == Trigger::Startup {
                    "Server restarted"
                } else {
                    "Server shut down"
                },
                "message": detail,
            })
        };
        row = with(&row, fields);
        let route = Route {
            node_id: opt_text(run, "rootNodeId"),
            ..of_run(run)
        };
        events.push("turn-item.updated", route, row);
    }

    // Blocking waits die with their turn; child results wake the parent later.
    let cut_ids: HashSet<&str> = runs.iter().map(|run| text(run, "id")).collect();
    for task in records.subagents.iter().filter(|task| {
        text(task, "origin") == "app_owned"
            && cut_ids.contains(text(task, "runId"))
            && text(task, "completionWake") == "settled_only"
            && active(text(task, "status"))
    }) {
        let route = Route {
            run_id: opt_text(task, "runId"),
            node_id: opt_text(task, "id"),
            instance: opt_text(task, "providerInstanceId"),
            driver: opt_text(task, "driver"),
        };
        events.push(
            "subagent.updated",
            route,
            with(
                task,
                json!({ "completionWake": "always", "updatedAt": now }),
            ),
        );
    }
    // Past this point nothing belongs to a run this pass cut.
    let cut_events = events.list.len();

    let mut stale_nodes: HashSet<&str> = HashSet::new();
    for item in &records.turn_items {
        if cut_ids.contains(text(item, "runId"))
            || !background_capable(text(item, "type"))
            || !active(text(item, "status"))
            || (text(item, "type") == "subagent" && app_owned_delegation(item))
        {
            continue;
        }
        let instance = opt_text(item, "runId")
            .and_then(|id| by_id(&all_runs, id))
            .and_then(|run| opt_text(run, "providerInstanceId"))
            .or_else(|| {
                (text(item, "type") == "subagent")
                    .then(|| opt_text(item, "providerInstanceId"))
                    .flatten()
            })
            .or_else(|| {
                by_id(&records.provider_threads, text(item, "providerThreadId"))
                    .and_then(|thread| opt_text(thread, "providerInstanceId"))
            })
            .or_else(|| {
                records
                    .provider_threads
                    .first()
                    .and_then(|thread| opt_text(thread, "providerInstanceId"))
            })
            .or_else(|| opt_text(thread, "providerInstanceId"));
        record_item(&mut lost, &mut lost_native, item);
        let route = Route {
            run_id: opt_text(item, "runId"),
            node_id: opt_text(item, "nodeId"),
            instance,
            ..Route::default()
        };
        events.push("turn-item.updated", route, cancelled_item(item, &now));
        if let Some(node) = records
            .nodes
            .iter()
            .find(|node| node.get("id") == item.get("nodeId") && active(text(node, "status")))
            && stale_nodes.insert(text(node, "id"))
        {
            let route = Route {
                node_id: opt_text(node, "id"),
                ..route
            };
            events.push(
                "node.updated",
                route,
                with(node, json!({ "status": "cancelled", "completedAt": now })),
            );
        }
    }
    end_orphaned_subagents(records, &mut events, &now);
    end_runless_turns(records, &mut events, &now);

    for provider_thread in &records.provider_threads {
        let needs_idle = text(provider_thread, "status") == "active";
        let roster = provider_thread["pendingBackgroundTasks"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if !needs_idle && roster.is_empty() {
            continue;
        }
        if !set(provider_thread, "ownerNodeId") {
            for task in &roster {
                let id = text(task, "taskId");
                // A recorded subagent covers the shells it started.
                if lost_native.contains(id)
                    || opt_text(task, "parentTaskId")
                        .is_some_and(|parent| lost_native.contains(parent))
                {
                    continue;
                }
                lost_native.insert(id.to_string());
                record_work(
                    &mut lost,
                    opt_text(provider_thread, "id"),
                    roster_task_work(task),
                );
            }
        }
        let route = Route {
            instance: opt_text(provider_thread, "providerInstanceId"),
            driver: opt_text(provider_thread, "driver"),
            ..Route::default()
        };
        events.push(
            "provider-thread.updated",
            route,
            with(
                provider_thread,
                json!({
                    "status": if needs_idle { json!("idle") } else { provider_thread["status"].clone() },
                    "pendingBackgroundTasks": [],
                    "updatedAt": now,
                }),
            ),
        );
    }
    for session in records.provider_sessions.iter().filter(|session| {
        let status = text(session, "status");
        (status != "stopped" && status != "error")
            || (status == "error"
                && session["extensionStatuses"]
                    .as_array()
                    .is_some_and(|list| !list.is_empty()))
    }) {
        let errored = text(session, "status") == "error";
        let mut payload = with(
            session,
            json!({
                "status": if errored { "error" } else { "stopped" },
                "updatedAt": now,
                "lastError": if errored { session["lastError"].clone() } else { Value::Null },
            }),
        );
        if session.get("extensionStatuses").is_some() {
            payload["extensionStatuses"] = json!([]);
        }
        let route = Route {
            instance: opt_text(session, "providerInstanceId"),
            driver: opt_text(session, "driver"),
            ..Route::default()
        };
        events.push("provider-session.updated", route, payload);
    }
    for (provider_thread_id, work) in &lost {
        let Some(note_run) = latest_started_run(&all_runs, provider_thread_id) else {
            continue;
        };
        let earlier = note_run["restartCancelledBackgroundWork"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        // Its own event: a stale run snapshot could undo other changes.
        events.push(
            "run.background-work-cancelled",
            of_run(note_run),
            json!({
                "runId": note_run["id"],
                "restartCancelledBackgroundWork": merge_work(&[&earlier, work]),
            }),
        );
    }

    let mut events = events.list;
    if continue_after_restart && trigger == Trigger::Startup {
        // A shared session stopped on an earlier thread was live at the start.
        let mut sessions: Vec<&Value> = records.provider_sessions.iter().collect();
        for provider_thread in &records.provider_threads {
            if let Some(session) =
                opt_text(provider_thread, "providerSessionId").and_then(|id| stopped.get(id))
            {
                match sessions
                    .iter_mut()
                    .find(|s| s.get("id") == session.get("id"))
                {
                    Some(current) => *current = session,
                    None => sessions.push(session),
                }
            }
        }
        if let Some(run) = continuation_run(records, &all_runs, &sessions, &now) {
            let mut process_losses = 1;
            // Ordinary upgrades must not use up an unfinished turn's allowance.
            if let Some(source) = opt_text(run, "restartContinuationOfRunId")
                && !matches!(text(run, "status"), "completed" | "waiting")
                && let Some(previous) =
                    state.effect_request(&format!("effect:restart-continuation:{source}"))?
                && text(&previous, "type") == "provider-runtime.continue"
            {
                process_losses += int(&previous, "processLossCount");
            }
            let run_id = text(run, "id");
            result.effects.push(PendingEffect {
                effect_id: format!("effect:restart-continuation:{run_id}"),
                command_id: command_id.clone(),
                thread_id: thread_id.clone(),
                effect_type: "provider-runtime.continue".to_string(),
                payload: json!({
                    "type": "provider-runtime.continue",
                    "sourceRunId": run_id,
                    "processLossCount": process_losses,
                }),
                available_at: None,
            });
        }
    }
    // With nothing to store, the continuation is dropped with the events.
    if events.is_empty() {
        result.effects.clear();
    }
    for event in events.iter_mut().skip(cut_events) {
        event.cleanup = Some(true);
    }
    result.events = events;
    result.cancel = Some(CancelUnsettledEffects {
        thread_ids: vec![thread_id],
        effect_types: PROCESS_BOUND_EFFECTS
            .iter()
            .map(|kind| (*kind).to_string())
            .collect(),
        reason: detail,
    });
    Ok(result)
}

/// No native subagent outlives the provider process that ran it.
fn end_orphaned_subagents(records: &RecoveryRecords, events: &mut Events<'_, '_>, now: &str) {
    for subagent in &records.subagents {
        if text(subagent, "origin") != "provider_native" {
            continue;
        }
        let id = text(subagent, "id");
        let node = by_id(&records.nodes, id);
        let item = records
            .turn_items
            .iter()
            .find(|item| text(item, "type") == "subagent" && text(item, "subagentId") == id);
        let route = Route {
            run_id: opt_text(subagent, "runId"),
            node_id: Some(id),
            instance: opt_text(subagent, "providerInstanceId"),
            driver: None,
        };
        let task_route = Route {
            driver: opt_text(subagent, "driver"),
            ..route
        };
        // Events of a subagent belong to its own thread.
        let thread = text(subagent, "threadId").to_string();
        let own = std::mem::replace(&mut events.thread_id, thread);
        if flag(subagent, "parked") && text(subagent, "status") == "idle" {
            if !events.written("subagent.updated").contains(id) {
                let mut payload = subagent.clone();
                if let Some(object) = payload.as_object_mut() {
                    object.remove("parked");
                }
                payload["updatedAt"] = json!(now);
                events.push("subagent.updated", task_route, payload);
            }
            events.thread_id = own;
            continue;
        }
        if active(text(subagent, "status")) && !events.written("subagent.updated").contains(id) {
            events.push(
                "subagent.updated",
                task_route,
                with(
                    subagent,
                    json!({ "status": "cancelled", "completedAt": now, "updatedAt": now }),
                ),
            );
        }
        if let Some(node) = node
            && active(text(node, "status"))
            && !events.written("node.updated").contains(id)
        {
            events.push(
                "node.updated",
                route,
                with(node, json!({ "status": "cancelled", "completedAt": now })),
            );
        }
        if let Some(item) = item
            && active(text(item, "status"))
            && !events
                .written("turn-item.updated")
                .contains(text(item, "id"))
        {
            events.push(
                "turn-item.updated",
                route,
                with(
                    item,
                    json!({ "status": "cancelled", "completedAt": now, "updatedAt": now }),
                ),
            );
        }
        events.thread_id = own;
    }
}

/// A native subagent's thread has no run to settle its root turns.
fn end_runless_turns(records: &RecoveryRecords, events: &mut Events<'_, '_>, now: &str) {
    let ended_nodes = events.written("node.updated");
    let ended_items = events.written("turn-item.updated");
    let ended_turns = events.written("provider-turn.updated");
    let instance = text(&records.thread, "providerInstanceId").to_string();
    for node in records.nodes.iter().filter(|node| {
        text(node, "kind") == "root_turn" && !set(node, "runId") && active(text(node, "status"))
    }) {
        let node_id = text(node, "id");
        let route = Route {
            node_id: Some(node_id),
            instance: Some(&instance),
            ..Route::default()
        };
        if !ended_nodes.contains(node_id) {
            events.push(
                "node.updated",
                route,
                with(node, json!({ "status": "cancelled", "completedAt": now })),
            );
        }
        for item in records.turn_items.iter().filter(|item| {
            text(item, "nodeId") == node_id
                && !set(item, "runId")
                && active(text(item, "status"))
                && !ended_items.contains(text(item, "id"))
        }) {
            let mut payload = with(
                item,
                json!({ "status": "cancelled", "completedAt": now, "updatedAt": now }),
            );
            if matches!(text(item, "type"), "reasoning" | "assistant_message") {
                payload["streaming"] = json!(false);
            }
            events.push("turn-item.updated", route, payload);
        }
        for turn in records.provider_turns.iter().filter(|turn| {
            text(turn, "nodeId") == node_id
                && !set(turn, "runAttemptId")
                && active(text(turn, "status"))
                && !ended_turns.contains(text(turn, "id"))
        }) {
            events.push(
                "provider-turn.updated",
                route,
                with(turn, json!({ "status": "cancelled", "completedAt": now })),
            );
        }
    }
}

/// A `provider-runtime.continue` effect.
#[derive(Debug, Clone)]
pub struct Continuation<'a> {
    pub thread_id: &'a str,
    pub source_run_id: &'a str,
    /// Set by startup recovery: how many dead processes this turn has seen.
    pub process_loss_count: Option<i64>,
    /// The provider's process exited under a live server.
    pub provider_exit: bool,
    /// `continueThreadsAfterServerUpdate` for the thread's project.
    pub enabled: bool,
}

/// `continueRestartedRun`: the send that continues a cut-short run, if it
/// still should.
pub fn restart_continuation(
    state: &dyn State,
    effect: &Continuation<'_>,
    env: &Env<'_>,
) -> Result<Option<Value>, Refusal> {
    let thread_id = effect.thread_id;
    let source_id = effect.source_run_id;
    if !effect.enabled {
        return Ok(None);
    }
    let Some(thread) = state.thread(thread_id)? else {
        return Ok(None);
    };
    let message_id = format!("message:restart-continuation:{source_id}");
    let messages = state.rows(thread_id, Table::Messages)?;
    if by_id(&messages, &message_id).is_some() {
        return Ok(None);
    }
    let runs = state.rows(thread_id, Table::Runs)?;
    let turns = state.rows(thread_id, Table::ProviderTurns)?;
    let Some(source) = by_id(&runs, source_id) else {
        return Ok(None);
    };
    if !is_continuation_source(source, &turns) && !continuation_failed_before_prompt(source, &turns)
    {
        return Ok(None);
    }
    let requests = state.rows(thread_id, Table::RuntimeRequests)?;
    let items = state.rows(thread_id, Table::TurnItems)?;
    let now = env.now_iso();
    if continuation_blocked(
        &thread,
        &requests,
        &turns,
        &items,
        source,
        &now,
        is_note_source(source, &turns),
    )
    .is_some()
        || superseded(&runs, source)
        || thread.get("providerInstanceId") != source.get("providerInstanceId")
    {
        return Ok(None);
    }
    // A turn that keeps crashing the server would otherwise restart forever.
    let window = time_ms(source, "completedAt")
        .or_else(|| time_ms(source, "requestedAt"))
        .unwrap_or(0)
        - CONTINUATION_LOOP_WINDOW_MS;
    let mut chain = 0;
    let mut current = Some(source);
    while let Some(run) = current
        && let Some(previous) = opt_text(run, "restartContinuationOfRunId")
        && chain < MAX_CONTINUATION_CHAIN
    {
        if time_ms(run, "requestedAt").is_some_and(|at| at < window) {
            break;
        }
        chain += 1;
        current = by_id(&runs, previous);
    }
    let exhausted = match effect.process_loss_count {
        None => chain >= MAX_CONTINUATION_CHAIN,
        Some(losses) => losses > MAX_CONTINUATION_CHAIN,
    };
    if exhausted || stop_requested(state, &thread, source)? {
        return Ok(None);
    }
    if by_id(&messages, text(source, "userMessageId")).is_some_and(is_native_maintenance) {
        return Ok(None);
    }
    let attempts = state.rows(thread_id, Table::Attempts)?;
    let (work, settled) = continuation_note(source, &runs, &turns, &attempts);
    let note = (!work.is_empty()).then(|| cancelled_work_note(&work, effect.provider_exit));
    let body = match note {
        None => CONTINUE_PROMPT.to_string(),
        Some(note) if settled => note,
        Some(note) => format!("{note}\n\n{CONTINUE_PROMPT}"),
    };
    let summary = if effect.provider_exit {
        "The agent runtime exited and stopped background work"
    } else if settled {
        "Ocean restarted and stopped background work"
    } else {
        "Ocean restarted and resumed this turn"
    };
    Ok(Some(json!({
        "type": "message.dispatch",
        "commandId": format!("command:restart-continuation:{source_id}"),
        "threadId": thread_id,
        "messageId": message_id,
        "text": body,
        "notification": {
            "source": { "kind": "system" },
            "outcome": "updated",
            "summary": summary,
            "detail": body,
        },
        "attachments": [],
        "modelSelection": source["modelSelection"],
        "dispatchMode": { "type": "start_immediately" },
        "createdBy": "agent",
        "creationSource": "server",
        "restartContinuationOfRunId": source_id,
    })))
}

/// Whether a run that did start came after `source`.
pub(crate) fn superseded(runs: &[Value], source: &Value) -> bool {
    runs.iter().any(|run| {
        run.get("id") != source.get("id")
            && text(run, "status") != "queued"
            && !cancelled_before_start(run)
            && run_ran_after(run, source)
    })
}
