//! A message that joins active work: how it is routed, the live steer, the
//! parked steer, a command that stops the turn to go first, and promoting a
//! queued message.

use serde_json::{Map, Value, json};

use crate::{
    Emitter, Env, Refusal, State,
    emit::Meta,
    ids, interrupt, limits,
    messages::{self, Restart, Restarted},
    not_supported, rejected,
    rules::*,
    state::Table,
    unavailable_agent,
};

/// How long an agent's explicitly queued message may wait before later agent
/// sends stop steering past it.
const QUEUED_TURN_STEER_WINDOW_MS: i64 = 5 * 60_000;

/// The dispatch mode after the client's delivery intent is applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Mode {
    Start,
    Queue,
    Defer,
    Steer(String),
    Restart(String),
}

/// The thread's records a routing decision reads.
pub(crate) struct View<'a> {
    pub thread: &'a Value,
    pub runs: &'a [Value],
    pub messages: &'a [Value],
    pub provider_threads: &'a [Value],
    pub provider_turns: &'a [Value],
    pub provider_sessions: &'a [Value],
}

impl View<'_> {
    fn run(&self, id: &str) -> Option<&Value> {
        by_id(self.runs, id)
    }

    fn message_of(&self, run: &Value) -> Option<&Value> {
        by_id(self.messages, text(run, "userMessageId"))
    }

    /// Whether the goal command ends what this run is doing.
    fn goal_stops(&self, goal: Goal, run: &Value) -> bool {
        let status = by_id(self.provider_threads, text(run, "providerThreadId"))
            .map_or("", |thread| text(&thread["goal"], "status"));
        goal.stops_the_run(status) && !self.message_of(run).is_some_and(is_native_maintenance)
    }

    fn session_turns(&self, run: &Value) -> Option<&Value> {
        let provider_thread = by_id(self.provider_threads, text(run, "providerThreadId"))?;
        let session = by_id(
            self.provider_sessions,
            opt_text(provider_thread, "providerSessionId")?,
        )?;
        session.get("capabilities")?.get("turns")
    }

    fn has_running_turn(&self, run: &Value) -> bool {
        self.provider_turns.iter().any(|turn| {
            text(turn, "runAttemptId") == text(run, "activeAttemptId")
                && text(turn, "status") == "running"
        })
    }

    fn maintenance_turn(&self, run: &Value) -> bool {
        self.message_of(run).is_some_and(is_native_maintenance)
    }
}

/// A provider that cannot restart its turn for new input runs a provider switch
/// after the turn.
fn switch_waits_for_turn(turns: &Value) -> bool {
    flag(turns, "supportsQueuedMessages")
        && !(flag(turns, "supportsInterrupt") && flag(turns, "supportsSteeringByInterruptRestart"))
}

fn delivery_intent(view: &View<'_>, command: &Value) -> Result<Mode, Refusal> {
    let Some(intent) = opt_text(command, "deliveryIntent") else {
        let mode = &command["dispatchMode"];
        let target = || text(mode, "targetRunId").to_string();
        return match text(mode, "type") {
            "start_immediately" => Ok(Mode::Start),
            "queue_after_active" => Ok(Mode::Queue),
            "defer_start" => Ok(Mode::Defer),
            "steer_active" => Ok(Mode::Steer(target())),
            "restart_active" => Ok(Mode::Restart(target())),
            other => Err(not_supported(format!("dispatch mode {other}"))),
        };
    };
    let Some(active) = view.runs.iter().rfind(|run| is_active_run(run)) else {
        return Ok(Mode::Start);
    };
    let id = text(active, "id").to_string();
    Ok(match intent {
        "steer" => Mode::Steer(id),
        "restart" => Mode::Restart(id),
        _ => {
            if matches!(text(active, "status"), "preparing" | "starting")
                || !view.has_running_turn(active)
            {
                return Ok(Mode::Queue);
            }
            let turns = view.session_turns(active);
            let can = |key| turns.is_some_and(|turns| flag(turns, key));
            if can("supportsActiveSteering") {
                Mode::Steer(id)
            } else if can("supportsQueuedMessages") {
                Mode::Queue
            } else if can("supportsSteeringByInterruptRestart") {
                Mode::Restart(id)
            } else {
                Mode::Queue
            }
        }
    })
}

/// `resolveMessageDispatch`: maintenance turns and commands cannot be steered.
fn resolve(view: &View<'_>, command: &Value, goal: bool) -> Result<Mode, Refusal> {
    let mode = delivery_intent(view, command)?;
    let Mode::Steer(target_id) = &mode else {
        return Ok(mode);
    };
    let target = view.run(target_id);
    if target.is_some_and(|run| view.maintenance_turn(run)) {
        return Ok(Mode::Queue);
    }
    let cannot = target
        .filter(|run| is_active_run(run))
        .and_then(|run| view.session_turns(run))
        .is_some_and(|turns| {
            !flag(turns, "supportsActiveSteering") && switch_waits_for_turn(turns)
        });
    if cannot || (!goal && is_slash_command(command)) {
        return Ok(Mode::Queue);
    }
    Ok(mode)
}

/// `isLiveRun`: it has a turn, or is about to.
fn live(run: &Value) -> bool {
    matches!(text(run, "status"), "preparing" | "starting" | "running")
}

/// Whether a scheduled task's automatic send may join the target turn as is.
fn unattended_steer_allowed(
    state: &dyn State,
    view: &View<'_>,
    target_id: &str,
    selection: &Value,
    has_attachments: bool,
) -> Result<bool, Refusal> {
    let Some(target) = view.run(target_id) else {
        return Ok(false);
    };
    let turns = view.session_turns(target);
    let can = |key| turns.is_some_and(|turns| flag(turns, key));
    if text(target, "status") != "running"
        || view.message_of(target).is_none_or(is_native_maintenance)
        || !view.has_running_turn(target)
        || view
            .runs
            .iter()
            .any(|run| text(run, "status") == "queued" && flag(run, "queueHeld"))
        || !can("supportsActiveSteering")
        || can("activeSteeringInterruptsTools")
        || (has_attachments
            && turns.and_then(|t| t.get("activeSteeringAcceptsAttachments"))
                == Some(&Value::Bool(false)))
        || !model_selections_equal(&target["modelSelection"], selection)
    {
        return Ok(false);
    }
    let thread_id = text(view.thread, "id");
    Ok(!state
        .rows(thread_id, Table::RuntimeRequests)?
        .iter()
        .any(|request| text(request, "status") == "pending"))
}

fn has_attachments(message: &Value) -> bool {
    message
        .get("attachments")
        .and_then(Value::as_array)
        .is_some_and(|attachments| !attachments.is_empty())
}

/// Whether the run's provider has not begun the turn a steer would join.
fn turn_not_begun(view: &View<'_>, run: &Value) -> bool {
    match text(run, "status") {
        "preparing" | "starting" => true,
        "running" => !view.has_running_turn(run),
        _ => false,
    }
}

/// The adapter's own answer to whether it can steer at all, asked before the
/// session exists.
fn refuse_unsteerable_adapter(env: &Env<'_>, instance_id: &str) -> Result<(), Refusal> {
    let turns = env
        .providers
        .get(instance_id)
        .map(|info| info.capabilities["turns"].clone())
        .ok_or_else(unavailable_agent)?;
    if flag(&turns, "supportsActiveSteering")
        || (flag(&turns, "supportsInterrupt") && flag(&turns, "supportsSteeringByInterruptRestart"))
    {
        Ok(())
    } else {
        Err(not_supported("steering a provider that cannot take input"))
    }
}

/// A message no running turn may take as it is.
fn ensure_steering_message(message: &Value) -> Result<(), Refusal> {
    crate::messages::check_input_length(message)?;
    if is_native_maintenance(message) {
        return Err(rejected(
            if text(message, "text")
                .trim()
                .eq_ignore_ascii_case("/compact")
            {
                "Context compaction must run as a separate turn. Queue it or wait for the active turn to finish."
            } else {
                "Signing out must run as a separate turn. Queue it or wait for the active turn to finish."
            },
        ));
    }
    if crate::rules::parse_goal(message).is_some() {
        return Err(rejected(
            "Goal commands must run as a separate turn. Queue it or wait for the active turn to finish.",
        ));
    }
    Ok(())
}

/// A command that stops the running turn and goes first in the queue.
pub(crate) struct QueuedStop {
    pub run_id: String,
    pub reason: &'static str,
}

pub(crate) struct Routed {
    pub mode: Mode,
    /// The run a parked steer waits for.
    pub parked: Option<String>,
    pub stop: Option<QueuedStop>,
}

/// How this message joins the thread. `selection` is the message's own pick, or
/// the thread's.
pub(crate) fn route(
    state: &dyn State,
    env: &Env<'_>,
    view: &View<'_>,
    command: &Value,
    selection: &Value,
) -> Result<Routed, Refusal> {
    let thread_id = text(view.thread, "id");
    let stopped = |run_id: &str| stop_reached_run(state, thread_id, run_id);
    // A goal command keeps the run it was sent at; it is queued below.
    let goal = goal_command(env, command, text(selection, "instanceId"));
    let mut mode = resolve(view, command, goal.is_some())?;
    let auto = opt_text(command, "deliveryIntent") == Some("auto");

    // The client may still show a running turn while its end is being written.
    if let Mode::Steer(target_id) | Mode::Restart(target_id) = &mode {
        let restart = matches!(mode, Mode::Restart(_));
        if let Some(target) = view.run(target_id) {
            let turn = view
                .provider_turns
                .iter()
                .filter(|turn| {
                    text(turn, "nodeId") == text(target, "rootNodeId")
                        && text(turn, "runAttemptId") == text(target, "activeAttemptId")
                })
                .fold(None::<&Value>, |latest, turn| match latest {
                    Some(latest) if int(latest, "ordinal") >= int(turn, "ordinal") => Some(latest),
                    _ => Some(turn),
                });
            let turn_over = matches!(text(target, "status"), "running" | "waiting")
                && turn.is_some_and(|turn| {
                    let status = text(turn, "status");
                    status == "completed" || (restart && !matches!(status, "pending" | "running"))
                });
            if text(target, "status") == "completed"
                || (restart && !is_active_run(target))
                || turn_over
            {
                mode = Mode::Start;
            }
        }
    }
    // Stop leaves the run reading as running until its provider stops.
    if auto
        && let Mode::Steer(target) | Mode::Restart(target) = &mode
        && stopped(target)?
    {
        mode = Mode::Queue;
    }
    // An agent's automatic send must not overtake its own queued message.
    if auto
        && text(command, "createdBy") == "agent"
        && matches!(mode, Mode::Steer(_) | Mode::Restart(_))
    {
        let pending: Vec<&Value> = view
            .runs
            .iter()
            .filter(|run| text(run, "status") == "queued" && !flag(run, "queueHeld"))
            .collect();
        let waited = pending.iter().any(|run| {
            !set(run, "steerWhenReadyRunId")
                && time_ms(run, "requestedAt")
                    .is_some_and(|at| env.now_ms - at >= QUEUED_TURN_STEER_WINDOW_MS)
        });
        let same_sender = |message: &Value| {
            if text(message, "createdBy") != "agent" {
                return false;
            }
            match command.get("linkedSender") {
                Some(sender) => message.get("linkedSender").is_some_and(|other| {
                    other["environmentId"] == sender["environmentId"]
                        && other["threadId"] == sender["threadId"]
                }),
                None => {
                    message.get("linkedSender").is_none()
                        && message.get("senderThreadId") == command.get("senderThreadId")
                }
            }
        };
        if waited
            || pending
                .iter()
                .filter(|run| !flag(run, "explicitQueue"))
                .filter_map(|run| view.message_of(run))
                .any(same_sender)
        {
            mode = Mode::Queue;
        }
    }
    // A restart Stop reached has only its start left.
    if let Mode::Restart(target) = &mode
        && stopped(target)?
    {
        mode = Mode::Start;
    }
    // A scheduled steer-or-start never stops, restarts or skips a turn.
    if set(command, "scheduledTaskId")
        && auto
        && let Mode::Steer(target) | Mode::Restart(target) = &mode
        && !unattended_steer_allowed(state, view, target, selection, has_attachments(command))?
    {
        mode = Mode::Queue;
    }
    if set(command, "notification")
        && (text(command, "createdBy") != "agent"
            || !matches!(text(command, "creationSource"), "server" | "provider")
            // A restart continuation starts its run at once.
            || (mode != Mode::Queue
                && !(set(command, "restartContinuationOfRunId") && mode == Mode::Start)))
    {
        return Err(rejected(
            "Notifications must be server- or provider-created queued messages.",
        ));
    }
    // News a goal waits on joins the turn working on it.
    let goal_notice = text(command, "creationSource") == "server"
        && match command["notification"]["source"]["kind"].as_str() {
            Some("command" | "background_command") => true,
            Some("monitor") => set(&command["notification"]["source"], "pullRequest"),
            _ => false,
        };
    if mode == Mode::Queue
        && goal_notice
        && !flag(command, "freshContext")
        && !set(command, "steerFollowUpOfRunId")
        && !is_slash_command(command)
        && let Some(run) = view.runs.iter().find(|run| text(run, "status") == "running")
        && view.has_running_turn(run)
        && view.provider_threads.iter().any(|thread| {
            thread["id"] == run["providerThreadId"]
                && set(thread, "providerSessionId")
                && thread["goal"]["status"] == "active"
        })
        && let Some(turns) = view.session_turns(run)
        && flag(turns, "supportsActiveSteering")
        && !flag(turns, "activeSteeringInterruptsTools")
        && !view.maintenance_turn(run)
        && !stopped(text(run, "id"))?
    {
        mode = Mode::Steer(text(run, "id").to_string());
    }
    // News of a delegated task joins the running turn; no turn is stopped for it.
    if mode == Mode::Queue
        && command["notification"]["source"]["kind"] == "delegated_task"
        && !flag(command, "freshContext")
        && !set(command, "steerFollowUpOfRunId")
        && !is_slash_command(command)
    {
        let thread_id = text(view.thread, "id");
        let runs = state.rows(thread_id, Table::Runs)?;
        let messages = state.rows(thread_id, Table::Messages)?;
        if let Some(run) =
            crate::delegated_delivery::steerable(state, env, thread_id, &runs, &messages)?
        {
            mode = Mode::Steer(run);
        }
    }
    // A launch result joins the running turn where the agent reports reading it.
    if mode == Mode::Queue
        && is_launch_completion(command)
        && !flag(command, "freshContext")
        && !set(command, "steerFollowUpOfRunId")
        && !is_slash_command(command)
        && let Some(run) =
            crate::delegated_delivery::launch_notice_target(state, env, text(view.thread, "id"))?
    {
        mode = Mode::Steer(run);
    }
    // A steer that switches provider needs a new turn.
    if let Mode::Steer(target_id) = &mode
        && let Some(picked) = command.get("modelSelection")
        && let Some(target) = view.run(target_id)
        && is_active_run(target)
        && text(target, "providerInstanceId") != text(picked, "instanceId")
        && !stopped(target_id)?
    {
        let fallback;
        let turns = match view.session_turns(target) {
            Some(turns) => turns,
            None => {
                fallback = env
                    .providers
                    .get(text(target, "providerInstanceId"))
                    .ok_or_else(unavailable_agent)?
                    .capabilities;
                &fallback["turns"]
            }
        };
        if switch_waits_for_turn(turns) {
            mode = Mode::Queue;
        }
    }
    // A goal command never joins a turn: one that starts or ends goal work stops
    // the run and goes first, and the rest wait.
    if let Some(goal) = goal {
        let target = match &mode {
            Mode::Steer(target) | Mode::Restart(target) => view.run(target),
            Mode::Queue if set(command, "deliveryIntent") => {
                view.runs.iter().rfind(|run| live(run))
            }
            _ => None,
        };
        let mut stop = None;
        if let Some(target) = target {
            if !flag(command, "unattended") && live(target) && view.goal_stops(goal, target) {
                let run_id = text(target, "id").to_string();
                if !stopped(&run_id)? {
                    stop = Some(QueuedStop {
                        run_id,
                        reason: "Stopped to apply /goal",
                    });
                }
            }
            mode = Mode::Queue;
        }
        return Ok(Routed {
            mode,
            parked: None,
            stop,
        });
    }
    // A provider that can stop a turn but not restart it runs the restart as
    // the next turn.
    let mut stop = None;
    if let Mode::Restart(target_id) = &mode
        && !is_native_maintenance(command)
        && let Some(target) = view.run(target_id)
        && text(target, "status") == "running"
        && let Some(turns) = view.session_turns(target)
        && flag(turns, "supportsInterrupt")
        && flag(turns, "supportsQueuedMessages")
        && !flag(turns, "supportsSteeringByInterruptRestart")
        && !view.maintenance_turn(target)
        && !stopped(target_id)?
    {
        stop = Some(QueuedStop {
            run_id: target_id.clone(),
            reason: "Stopped to send a new message",
        });
        mode = Mode::Queue;
    }
    // A steer for a turn that has not begun waits in the queue for it.
    let mut parked = None;
    if let Mode::Steer(target_id) = &mode
        && let Some(target) = view.run(target_id)
        && turn_not_begun(view, target)
        && !stopped(target_id)?
    {
        if !limits::forbids_parked_steer(env) {
            refuse_unsteerable_adapter(env, text(target, "providerInstanceId"))?;
            ensure_steering_message(command)?;
            parked = Some(target_id.clone());
        }
        mode = Mode::Queue;
    }
    Ok(Routed { mode, parked, stop })
}

/// The message to put into the running turn: a command or a queued message.
pub(crate) struct Steer<'a> {
    pub source: &'a Value,
    pub message_id: &'a str,
    pub selection: &'a Value,
    pub target_run_id: &'a str,
    /// An explicit restart gives up the turn.
    pub restart: bool,
    pub promoted: bool,
    pub asking_provider_thread_id: Option<&'a str>,
}

/// The message fields a sender passes through.
const AUTHOR: &[&str] = &[
    "createdBy",
    "creationSource",
    "scheduledTaskId",
    "senderThreadId",
    "linkedSender",
    "idleCompaction",
];

fn copy(from: &Value, to: &mut Map<String, Value>, keys: &[&str]) {
    for key in keys {
        if let Some(value) = from.get(*key) {
            to.insert((*key).to_string(), value.clone());
        }
    }
}

fn extend(map: &mut Map<String, Value>, value: Value) {
    if let Value::Object(fields) = value {
        map.extend(fields);
    }
}

/// The modes the running turn started with.
fn started_modes<'a>(attempts: &'a [Value], run: &Value) -> (&'a str, &'a str) {
    by_id(attempts, text(run, "activeAttemptId"))
        .and_then(|attempt| attempt.get("startedModes"))
        .map_or(("full-access", "default"), |modes| {
            (text(modes, "runtimeMode"), text(modes, "interactionMode"))
        })
}

/// A live question the running turn waits on never sees a steered message.
fn refuse_behind_question(
    state: &dyn State,
    thread_id: &str,
    turn_id: &str,
) -> Result<(), Refusal> {
    let waiting: Vec<String> = state
        .rows(thread_id, Table::RuntimeRequests)?
        .iter()
        .filter(|request| {
            text(request, "status") == "pending"
                && text(request, "kind") == "user_input"
                && text(&request["responseCapability"], "type") == "live"
                && text(request, "providerTurnId") == turn_id
        })
        .map(|request| text(request, "id").to_string())
        .collect();
    if waiting.is_empty() {
        return Ok(());
    }
    Err(Refusal::Unrecorded(format!(
        "Nothing was sent: thread {thread_id} is waiting on a question, and a message cannot reach it. Read the question with ocean_pending_request action read, threadId {thread_id}, and requestId {}. Answer it with action respond only when the answer follows from the user's instructions; otherwise ask the user. Never guess an answer.",
        waiting.join(" or ")
    )))
}

fn next_ordinal(state: &dyn State, thread_id: &str) -> Result<i64, Refusal> {
    let mut ordinal = state.next_turn_item_ordinal(thread_id)?;
    for item in state.rows(thread_id, Table::TurnItems)? {
        ordinal = ordinal.max(int(&item, "ordinal") + 1);
    }
    Ok(ordinal)
}

fn dismiss_secret_requests(
    state: &dyn State,
    env: &mut Env<'_>,
    emit: &mut Emitter,
    thread_id: &str,
    run_id: &str,
    instance_id: &str,
) -> Result<(), Refusal> {
    let now = env.now_iso();
    for item in state.rows(thread_id, Table::TurnItems)? {
        if text(&item, "type") != "secret_request"
            || text(&item, "runId") != run_id
            || text(&item, "status") != "waiting"
            || text(&item, "secretStatus") != "pending"
        {
            continue;
        }
        let mut payload = item.clone();
        payload["status"] = json!("cancelled");
        payload["secretStatus"] = json!("cancelled");
        payload["completedAt"] = json!(now);
        payload["updatedAt"] = json!(now);
        let meta = Meta {
            run_id: Some(run_id),
            node_id: opt_text(&item, "nodeId"),
            provider_instance_id: Some(instance_id),
            driver: None,
        };
        emit.event(env, "turn-item.updated", thread_id, meta, payload);
    }
    Ok(())
}

/// Where the steering message goes.
struct Placed<'a> {
    run_id: &'a str,
    node_id: &'a str,
    instance_id: &'a str,
    provider_thread_id: &'a Value,
    provider_turn_id: &'a Value,
    pending: bool,
    ordinal: i64,
    model_switch: Option<Value>,
}

/// `appendSteeringMessage`.
fn append_message(
    env: &mut Env<'_>,
    emit: &mut Emitter,
    thread_id: &str,
    steer: &Steer<'_>,
    placed: &Placed<'_>,
) {
    let source = steer.source;
    let now = env.now_iso();
    let mut message = Map::new();
    copy(source, &mut message, AUTHOR);
    extend(
        &mut message,
        json!({
            "id": steer.message_id,
            "threadId": thread_id,
            "runId": placed.run_id,
            "nodeId": placed.node_id,
            "role": "user",
            "text": source["text"],
            "attachments": source["attachments"],
            "streaming": false,
            "createdAt": now,
            "updatedAt": now,
        }),
    );
    copy(
        source,
        &mut message,
        &["context", "delegatedCompletion", "notification"],
    );
    if let Some(asking) = steer.asking_provider_thread_id {
        message.insert("askingProviderThreadId".to_string(), json!(asking));
    }

    let mut item = Map::new();
    copy(source, &mut item, AUTHOR);
    extend(
        &mut item,
        json!({
            "id": ids::user_turn_item(steer.message_id),
            "threadId": thread_id,
            "runId": placed.run_id,
            "nodeId": placed.node_id,
            "providerThreadId": placed.provider_thread_id,
            "providerTurnId": placed.provider_turn_id,
            "nativeItemRef": null,
            "parentItemId": null,
            "ordinal": placed.ordinal,
            "status": if placed.pending { "pending" } else { "completed" },
            "title": null,
            "startedAt": now,
            "completedAt": if placed.pending { Value::Null } else { json!(now) },
            "updatedAt": now,
            "type": "user_message",
            "messageId": steer.message_id,
            "inputIntent": if steer.promoted { "promoted_queued_to_steer" } else { "steer" },
            "text": source["text"],
            "attachments": source["attachments"],
        }),
    );
    copy(source, &mut item, &["context"]);
    if let Some(switch) = &placed.model_switch {
        item.insert("modelSwitch".to_string(), switch.clone());
    }

    let meta = Meta::run(placed.run_id, placed.instance_id).node(placed.node_id);
    let message = Value::Object(message);
    let item = notification_turn_item(Value::Object(item), &message);
    emit.event(env, "message.updated", thread_id, meta.clone(), message);
    emit.event(env, "turn-item.updated", thread_id, meta, item);
}

/// A steer that gives up the turn and starts the run again with the message.
#[allow(clippy::too_many_arguments)]
fn restart(
    state: &dyn State,
    env: &mut Env<'_>,
    emit: &mut Emitter,
    view: &View<'_>,
    steer: &Steer<'_>,
    target: &Value,
    provider_thread: &Value,
    turn: &Value,
    session_id: &str,
) -> Result<(), Refusal> {
    let thread_id = text(view.thread, "id");
    let target_id = text(target, "id");
    let instance_id = text(steer.selection, "instanceId");
    let interrupted = opt_text(target, "activeAttemptId").ok_or_else(|| {
        rejected(format!(
            "Active run {target_id} has no attempt to interrupt."
        ))
    })?;
    let ordinal = next_ordinal(state, thread_id)?;
    let restarted: Restarted = messages::restart_run(
        state,
        env,
        emit,
        &Restart {
            thread: view.thread,
            target,
            provider_thread,
            selection: steer.selection,
            message_id: steer.message_id,
            created_by: &steer.source["createdBy"],
        },
        ordinal,
    )?;
    dismiss_secret_requests(
        state,
        env,
        emit,
        thread_id,
        target_id,
        text(target, "providerInstanceId"),
    )?;
    // Measured on the runs before the restart, so the rewritten run is not its
    // own baseline.
    let model_switch = if restarted.handed_off {
        None
    } else {
        let items = state.rows(thread_id, Table::TurnItems)?;
        messages::model_switch_since(view.runs, &items, steer.selection, None)
    };
    append_message(
        env,
        emit,
        thread_id,
        steer,
        &Placed {
            run_id: target_id,
            node_id: &restarted.root_node_id,
            instance_id,
            provider_thread_id: &restarted.provider_thread_id,
            provider_turn_id: &Value::Null,
            pending: false,
            ordinal: ordinal + i64::from(restarted.handed_off),
            model_switch,
        },
    );
    let turn_id = text(turn, "id");
    let mut request = json!({
        "type": "provider-turn.restart",
        "providerSessionId": session_id,
        "providerThreadId": provider_thread["id"],
        "providerTurnId": turn_id,
        "interruptedAttemptId": interrupted,
        "runId": target_id,
    });
    if let Some(transition) = restarted.transition {
        request["sessionTransition"] = transition;
    }
    emit.effect(thread_id, turn_id, request);
    Ok(())
}

/// `dispatchSteerIntoRun`: the message goes into the running provider turn.
pub(crate) fn into_run(
    state: &dyn State,
    env: &mut Env<'_>,
    emit: &mut Emitter,
    view: &View<'_>,
    steer: &Steer<'_>,
) -> Result<(), Refusal> {
    let thread_id = text(view.thread, "id");
    let target_id = steer.target_run_id;
    let source = steer.source;
    let target = view
        .run(target_id)
        .ok_or_else(|| rejected(format!("Target run {target_id} was not found.")))?;
    ensure_steering_message(source)?;
    if !steer.restart && is_slash_command(source) {
        return Err(rejected(
            "Commands must run as a separate turn. Queue it or wait for the active turn to finish.",
        ));
    }
    if let Some(message) = view.message_of(target)
        && is_native_maintenance(message)
    {
        return Err(rejected(
            if text(message, "text")
                .trim()
                .eq_ignore_ascii_case("/compact")
            {
                "Wait for context compaction to finish before steering the thread."
            } else {
                "Wait for sign-out to finish before steering the thread."
            },
        ));
    }
    let root_node_id = opt_text(target, "rootNodeId")
        .ok_or_else(|| rejected(format!("Target run {target_id} has no root node.")))?;
    let status = text(target, "status");
    if status != "running" {
        return Err(rejected(format!(
            "Target run {target_id} is {status} and cannot be steered."
        )));
    }
    if stop_reached_run(state, thread_id, target_id)? {
        return Err(rejected(format!(
            "Target run {target_id} is stopping and cannot be steered."
        )));
    }
    let provider_thread_id = text(target, "providerThreadId");
    let Some((provider_thread, session_id)) = by_id(view.provider_threads, provider_thread_id)
        .and_then(|thread| Some((thread, opt_text(thread, "providerSessionId")?)))
    else {
        return Err(rejected(format!(
            "Provider thread {provider_thread_id} has no active provider session for steering."
        )));
    };
    let turn = view
        .provider_turns
        .iter()
        .find(|turn| {
            text(turn, "runAttemptId") == text(target, "activeAttemptId")
                && text(turn, "status") == "running"
        })
        .ok_or_else(|| {
            rejected(format!(
                "No running provider turn found for active run {target_id}."
            ))
        })?;
    let turn_id = text(turn, "id");
    let live = env
        .live_sessions
        .iter()
        .find(|session| session.id == session_id)
        .ok_or_else(|| rejected(format!("Provider session {session_id} is not active.")))?;
    let reports_acceptance = live.reports_steer_acceptance;
    let capabilities = by_id(view.provider_sessions, session_id)
        .map(|session| &session["capabilities"]["turns"])
        .ok_or_else(|| not_supported("a provider session that is not recorded"))?;

    let instance_id = text(steer.selection, "instanceId");
    let instance_changed = text(target, "providerInstanceId") != instance_id;
    let attachments_need_restart = has_attachments(source)
        && capabilities.get("activeSteeringAcceptsAttachments") == Some(&Value::Bool(false));
    // An explicit restart, another provider and files a live turn cannot take
    // all give up the turn.
    let forced = steer.restart || instance_changed || attachments_need_restart;
    if forced || !flag(capabilities, "supportsActiveSteering") {
        if !(flag(capabilities, "supportsInterrupt")
            && flag(capabilities, "supportsSteeringByInterruptRestart"))
        {
            let (capability, detail) = (
                if forced || flag(capabilities, "supportsInterrupt") {
                    "interrupt_restart_steering"
                } else {
                    "active_steering"
                },
                if forced {
                    "providerInstanceId cannot satisfy a required interrupt-and-restart"
                } else {
                    "providerInstanceId cannot steer active turns directly or by interrupt-and-restart"
                },
            );
            return Err(rejected(format!(
                "{} cannot satisfy {capability} for command {}: {detail}",
                text(target, "providerInstanceId"),
                emit.command_id(),
            )));
        }
        return restart(
            state,
            env,
            emit,
            view,
            steer,
            target,
            provider_thread,
            turn,
            session_id,
        );
    }

    let attempts = state.rows(thread_id, Table::Attempts)?;
    let (runtime_mode, interaction_mode) = started_modes(&attempts, target);
    limits::refuse_above_caller_limit(env, thread_id, runtime_mode, interaction_mode)?;
    // An agent's steer never reaches a live question; a promotion still steers.
    if !steer.promoted && text(source, "creationSource") == "mcp" {
        refuse_behind_question(state, thread_id, turn_id)?;
    }

    let now = env.now_iso();
    let provider_changed = text(view.thread, "providerInstanceId") != instance_id;
    // A wake or a notice leaves the thread's model alone.
    let carries_selection = !set(source, "delegatedCompletion") && !set(source, "notification");
    if carries_selection
        && (provider_changed
            || !model_selections_equal(&view.thread["modelSelection"], steer.selection))
    {
        let mut thread = view.thread.clone();
        thread["providerInstanceId"] = json!(instance_id);
        thread["modelSelection"] = steer.selection.clone();
        thread["updatedAt"] = json!(now);
        emit.event(
            env,
            if provider_changed {
                "thread.provider-switched"
            } else {
                "thread.model-selection-updated"
            },
            thread_id,
            Meta::provider(instance_id),
            thread,
        );
    }
    let run_instance = text(target, "providerInstanceId");
    // A user's steer releases a secret request the turn waits on.
    if text(source, "createdBy") == "user" && !set(source, "scheduledTaskId") {
        dismiss_secret_requests(state, env, emit, thread_id, target_id, run_instance)?;
    }

    let ordinal = next_ordinal(state, thread_id)?;
    append_message(
        env,
        emit,
        thread_id,
        steer,
        &Placed {
            run_id: target_id,
            node_id: root_node_id,
            instance_id: run_instance,
            provider_thread_id: &provider_thread["id"],
            provider_turn_id: &turn["id"],
            // Pending until the provider says it read the message. A notice is
            // read without a receipt, a launch result is not.
            pending: reports_acceptance
                && (!set(source, "notification") || is_launch_completion(source)),
            ordinal,
            model_switch: None,
        },
    );
    let last_ordinal = view
        .runs
        .iter()
        .map(|run| int(run, "ordinal"))
        .max()
        .unwrap_or(0)
        .max(0);
    let mut request = json!({
        "type": "provider-turn.steer",
        "providerSessionId": session_id,
        "providerThreadId": provider_thread["id"],
        "providerTurnId": turn["id"],
        "messageId": steer.message_id,
        "steerFollowUpAfterRunOrdinal": last_ordinal,
    });
    if carries_selection {
        request["modelSelection"] = steer.selection.clone();
    }
    emit.effect(thread_id, turn_id, request);
    Ok(())
}

/// Moves the other queued messages behind a command that goes first, then stops
/// the running turn for it. `runs` includes the command's own queued run.
#[allow(clippy::too_many_arguments)]
pub(crate) fn stop_for_queued(
    state: &dyn State,
    env: &mut Env<'_>,
    emit: &mut Emitter,
    command: &Value,
    runs: &[Value],
    messages: &[Value],
    queued_run_id: &str,
    stop: Option<&QueuedStop>,
) -> Result<(), Refusal> {
    let thread_id = text(command, "threadId");
    let others = queued_runs_in_delivery_order(runs, messages)
        .into_iter()
        .filter(|run| {
            text(run, "id") != queued_run_id
                && !is_automatic_completion(by_id(messages, text(run, "userMessageId")))
        });
    for (index, run) in others.enumerate() {
        let position = index as i64 + 2;
        if run.get("queuePosition").and_then(Value::as_i64) == Some(position) {
            continue;
        }
        let mut payload = run.clone();
        payload["queuePosition"] = json!(position);
        let meta = Meta {
            run_id: opt_text(run, "id"),
            node_id: opt_text(run, "rootNodeId"),
            provider_instance_id: opt_text(run, "providerInstanceId"),
            driver: None,
        };
        emit.event(env, "run.updated", thread_id, meta, payload);
    }
    let Some(stop) = stop else {
        return Ok(());
    };
    let mut interrupt = json!({
        "type": "run.interrupt",
        "commandId": command["commandId"],
        "threadId": thread_id,
        "runId": stop.run_id,
        "reason": stop.reason,
    });
    if text(command, "type") == "message.dispatch" {
        let stopped_by = command.get("linkedSender").cloned().or_else(|| {
            command
                .get("senderThreadId")
                .map(|sender| json!({ "threadId": sender }))
        });
        if let Some(stopped_by) = stopped_by {
            interrupt["stoppedBy"] = stopped_by;
        }
    }
    // A stop that is refused leaves the queued command waiting for the turn.
    let mut stopping = Emitter::new(emit.command_id());
    match interrupt::interrupt(state, &interrupt, env, &mut stopping) {
        Ok(()) => emit.append(stopping),
        Err(Refusal::Rejected(_)) => {}
        Err(other) => return Err(other),
    }
    Ok(())
}

fn is_automatic_completion(message: Option<&Value>) -> bool {
    message
        .is_some_and(|message| set(message, "delegatedCompletion") || set(message, "notification"))
}

fn queued_meta(run: &Value) -> Meta<'_> {
    Meta::run(text(run, "id"), text(run, "providerInstanceId"))
}

/// `queued-message.promote-to-steer`.
pub(crate) fn promote(
    state: &dyn State,
    command: &Value,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    let thread_id = text(command, "threadId");
    let thread = state.thread(thread_id)?.ok_or_else(|| {
        rejected(format!(
            "No orchestration projection exists for thread {thread_id}."
        ))
    })?;
    if set(&thread, "archivedAt") || set(&thread, "deletedAt") {
        return Err(rejected(format!("Thread {thread_id} is not active.")));
    }
    let runs = hold_run_awaiting_capture(state, state.rows(thread_id, Table::Runs)?)?;
    let messages = state.rows(thread_id, Table::Messages)?;
    let provider_threads = state.rows(thread_id, Table::ProviderThreads)?;
    let provider_turns = state.rows(thread_id, Table::ProviderTurns)?;
    let provider_sessions = state.rows(thread_id, Table::ProviderSessions)?;
    let view = View {
        thread: &thread,
        runs: &runs,
        messages: &messages,
        provider_threads: &provider_threads,
        provider_turns: &provider_turns,
        provider_sessions: &provider_sessions,
    };
    let queued_id = text(command, "queuedRunId");
    let queued = view
        .run(queued_id)
        .filter(|run| text(run, "status") == "queued")
        .ok_or_else(|| rejected(format!("Queued run {queued_id} is not queued.")))?;
    let nodes = state.rows(thread_id, Table::Nodes)?;
    let attempts = state.rows(thread_id, Table::Attempts)?;
    let (Some(node), Some(attempt), Some(message)) = (
        by_id(&nodes, text(queued, "rootNodeId")),
        by_id(&attempts, text(queued, "activeAttemptId")),
        view.message_of(queued),
    ) else {
        return Err(rejected(format!(
            "Queued run {queued_id} is missing message or execution state."
        )));
    };
    if is_automatic_completion(Some(message)) {
        return Err(rejected(
            "Automatic completion deliveries cannot be promoted to Steer.",
        ));
    }
    let selection = if follows_current_conversation(Some(message)) {
        &thread["modelSelection"]
    } else {
        &queued["modelSelection"]
    };
    let target_id = text(command, "targetRunId");
    let target = view.run(target_id);
    let instance = text(selection, "instanceId");
    let goal = goal_command(env, message, instance);
    let slash = goal.is_some() || is_slash_command(message);
    if flag(command, "unattended")
        && (slash
            || !unattended_steer_allowed(
                state,
                &view,
                target_id,
                selection,
                has_attachments(message),
            )?)
    {
        return Err(rejected(
            "The current turn can't take this message as is, so it stays queued.",
        ));
    }
    let now = env.now_iso();
    let first_in_queue = |emit: &mut Emitter, env: &mut Env<'_>| {
        let mut payload = queued.clone();
        payload["queuePosition"] = json!(1);
        let meta = queued_meta(queued).node(text(node, "id"));
        emit.event(env, "run.updated", thread_id, meta, payload);
    };
    // A compacting turn takes no input, so the compaction is skipped instead.
    let compacting = target
        .and_then(|run| view.message_of(run))
        .is_some_and(|m| {
            text(m, "text").trim().eq_ignore_ascii_case("/compact") && !has_attachments(m)
        });
    if let Some(target) = target
        && compacting
    {
        first_in_queue(emit, env);
        let stop =
            (live(target) && !stop_reached_run(state, thread_id, target_id)?).then(|| QueuedStop {
                run_id: target_id.to_string(),
                reason: "Skipped compaction to send a queued message",
            });
        let delivery = state.rows(thread_id, Table::Messages)?;
        return stop_for_queued(
            state,
            env,
            emit,
            command,
            &runs,
            &delivery,
            queued_id,
            stop.as_ref(),
        );
    }
    if flag(queued, "freshContext") {
        return Err(rejected(
            "A message that starts a fresh session can't steer the current turn.",
        ));
    }
    if set(queued, "outputSchema") {
        return Err(rejected(
            "A message that asks for a result can't steer the current turn.",
        ));
    }
    // One the agent would decline as a steer runs next, like a command.
    let own_turn = !slash
        && target.is_some_and(|run| {
            live(run)
                && by_id(view.provider_threads, text(run, "providerThreadId")).is_some_and(
                    |thread| {
                        env.live_sessions.iter().any(|session| {
                            session.id == text(thread, "providerSessionId")
                                && session
                                    .own_turn
                                    .0
                                    .as_ref()
                                    .is_some_and(|asks| asks(text(message, "text")))
                        })
                    },
                )
        });
    if slash || own_turn {
        if flag(command, "unattended") {
            return Err(rejected(
                "The current turn can't take this message as is, so it stays queued.",
            ));
        }
        if goal.is_some() {
            ensure_goal_supported(env, message, instance)?;
        }
        let stop = match (goal, target) {
            (Some(goal), Some(target))
                if live(target)
                    && view.goal_stops(goal, target)
                    && !stop_reached_run(state, thread_id, target_id)? =>
            {
                Some(QueuedStop {
                    run_id: target_id.to_string(),
                    reason: "Stopped to apply /goal",
                })
            }
            _ => None,
        };
        let already_first = queued_runs_in_delivery_order(&runs, &messages)
            .into_iter()
            .find(|run| !is_automatic_completion(by_id(&messages, text(run, "userMessageId"))))
            .is_some_and(|run| text(run, "id") == queued_id);
        if stop.is_none() && already_first {
            return Err(rejected(if own_turn {
                "Skills can't join a running turn; this message will run when the turn ends."
            } else {
                "Commands can't be sent into a running turn; it will run next."
            }));
        }
        first_in_queue(emit, env);
        return stop_for_queued(
            state,
            env,
            emit,
            command,
            &runs,
            &messages,
            queued_id,
            stop.as_ref(),
        );
    }
    if let Some(target) = target
        && turn_not_begun(&view, target)
        && !stop_reached_run(state, thread_id, target_id)?
    {
        if limits::forbids_parked_steer(env) {
            return Err(rejected(
                "The current turn is not running yet. Try again once it is.",
            ));
        }
        ensure_steering_message(message)?;
        refuse_unsteerable_adapter(env, text(target, "providerInstanceId"))?;
        let mut payload = queued.clone();
        payload["steerWhenReadyRunId"] = json!(target_id);
        let meta = queued_meta(queued).node(text(node, "id"));
        emit.event(env, "run.updated", thread_id, meta, payload);
        return Ok(());
    }
    for (event_type, record) in [
        ("run.updated", queued),
        ("run-attempt.updated", attempt),
        ("node.updated", node),
    ] {
        let mut payload = record.clone();
        payload["status"] = json!("cancelled");
        payload["completedAt"] = json!(now);
        if event_type == "run.updated" {
            payload["queuePosition"] = Value::Null;
        }
        let meta = queued_meta(queued).node(text(node, "id"));
        emit.event(env, event_type, thread_id, meta, payload);
    }
    into_run(
        state,
        env,
        emit,
        &view,
        &Steer {
            source: message,
            message_id: text(message, "id"),
            selection,
            target_run_id: target_id,
            restart: false,
            promoted: true,
            asking_provider_thread_id: opt_text(message, "askingProviderThreadId"),
        },
    )
}

/// The promotions owed to a provider turn that just began: each queued message
/// parked for its run, in queue order.
pub fn parked_steers(
    state: &dyn State,
    thread_id: &str,
    provider_turn: &Value,
) -> Result<Vec<Value>, Refusal> {
    if text(provider_turn, "status") != "running" {
        return Ok(Vec::new());
    }
    let runs = state.rows(thread_id, Table::Runs)?;
    let attempt_id = text(provider_turn, "runAttemptId");
    let Some(run) = runs
        .iter()
        .find(|run| text(run, "activeAttemptId") == attempt_id && text(run, "status") == "running")
    else {
        return Ok(Vec::new());
    };
    let run_id = text(run, "id");
    let position = |queued: &Value| {
        queued
            .get("queuePosition")
            .and_then(Value::as_i64)
            .unwrap_or_else(|| int(queued, "ordinal"))
    };
    let mut pending: Vec<&Value> = runs
        .iter()
        .filter(|queued| {
            text(queued, "status") == "queued" && text(queued, "steerWhenReadyRunId") == run_id
        })
        .collect();
    pending.sort_by_key(|queued| position(queued));
    Ok(pending
        .into_iter()
        .map(|queued| {
            let queued_id = text(queued, "id");
            json!({
                "type": "queued-message.promote-to-steer",
                "commandId": format!("command:deferred-steer:{queued_id}:{run_id}:{attempt_id}"),
                "threadId": thread_id,
                "queuedRunId": queued_id,
                "targetRunId": run_id,
            })
        })
        .collect())
}
