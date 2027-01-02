//! Decisions of the Ocean orchestrator: state plus a command in, events plus
//! effects out. No I/O; the clock, ids and settings are passed in.
//!
//! Each module follows the rules of
//! `apps/server/src/orchestration-v2/Orchestrator.ts`.

#![forbid(unsafe_code)]

pub use stored_item::is_mcp_app;
mod checkpoint;
mod consumer;
mod delegated;
mod delegated_delivery;
mod delegated_results;
pub mod delegated_stop;
mod delete;
mod emit;
mod fork;
mod fork_history;
pub mod fork_start;
pub mod handoff;
pub mod handoff_start;
pub mod idle_window;
pub mod ids;
mod ingest;
mod interrupt;
mod limits;
mod messages;
mod moves;
mod open_work;
mod plan;
mod prepared;
mod progress;
mod pull_wake;
mod pulls;
mod questions;
mod queue;
mod queue_start;
mod records;
pub mod recover_start;
mod recovery;
mod requests;
mod restart_note;
mod rewind;
mod route;
mod rules;
mod run_execution;
pub mod settlement;
pub use questions::{question_reactions, stale_question_wakes};
pub mod state;
mod steer;
mod stored_item;
mod streaming;
mod switch;
pub mod task_result;
pub mod thread_calls;
mod thread_state;
mod threads;
pub mod time;
mod unread;
mod workspace;

use serde_json::Value;

pub use checkpoint::{Captured, capture, capture_command_id};
pub use consumer::{Decide, RunConsumer, RunHost, RunSettings};
pub use delegated_delivery::{
    Reopened, Settled, completion_text, finalise_delivery, reopen_unread_wakes, wake_command,
};
pub use delegated_results::{Finalised, awaits_recovered_question, finalise_child, report_runs};
pub use emit::Emitter;
pub use ids::{Ids, join_id};
pub use ingest::{after_ingest, ingest};
pub use limits::{Ceiling, DispatchModes, check_caller_limit};
pub use plan::{CancelUnsettledEffects, PendingEffect, PendingEvent, Plan};
pub use progress::{Progress, delegated_progress, holds_work, work_active};
pub use pull_wake::{WATCHING, Wake, combine, tidy_queued_wakes};
pub use queue_start::{QueueStart, start_next_queued_run};
pub use recovery::{
    Continuation, PROCESS_BOUND_EFFECTS, REPLAY_SAFE_EFFECTS, Reconciled, RecoveryRecords, Trigger,
    reconcile, restart_continuation,
};
pub use rewind::{RestoreIsolation, repository_rewind_checkpoint, rewound};
pub use route::{RouteIdentity, Routing};
pub use rules::{is_launch_completion, unsent_resume_source};
pub use run_execution::{TurnStart, abandoned_turns, failure_note};
pub use state::{State, StateError};
pub use steer::parked_steers;
pub use streaming::{StreamingFilter, UsageCheckpoints};
pub use switch::running_turn;
pub use thread_state::thread_has_unfinished_work;
pub use unread::{UnreadSteers, unread_steers};
pub use workspace::workspace_move_blocker;

/// What a provider instance can do, as the adapter registry reports it.
#[derive(Debug, Clone)]
pub struct ProviderInfo {
    pub driver: String,
    /// Instances with the same key can resume each other's native threads.
    pub continuation_key: String,
    pub enabled: bool,
    /// The adapter's `OrchestrationV2ProviderCapabilities`.
    pub capabilities: Value,
}

pub trait Providers {
    fn get(&self, instance_id: &str) -> Option<ProviderInfo>;
}

/// A running provider session.
#[derive(Debug, Clone)]
pub struct LiveSession {
    pub id: String,
    /// Whether it says when it has read a steered message.
    pub reports_steer_acceptance: bool,
    /// Whether work outlives its turns, for a session that serves one thread.
    pub busy: bool,
    /// The threads with such work, for a session shared between threads.
    pub busy_threads: Vec<String>,
    /// Whether it takes a model change while a turn runs.
    pub applies_model_selection: bool,
    pub own_turn: OwnTurn,
}

/// Asks a session about a message.
pub type Asks = dyn Fn(&str) -> bool + Send + Sync;

/// Whether a session would give a message a turn of its own and decline it as
/// a steer: one naming a skill, for the agents that have them.
#[derive(Clone, Default)]
pub struct OwnTurn(pub Option<std::sync::Arc<Asks>>);

impl std::fmt::Debug for OwnTurn {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("OwnTurn")
    }
}

/// Server settings the decisions read.
#[derive(Debug, Clone, Default)]
pub struct Settings {
    /// `OCEAN_CONTEXT_HANDOFF_TOKEN_CAP`: how much history a handoff may carry.
    pub handoff_token_cap: Option<i64>,
    pub thread_groups_enabled: bool,
    pub ceiling: Option<Ceiling>,
    /// The `providerInstances` setting.
    pub provider_instances: Value,
    /// The `projectSettingsOverrides` setting.
    pub project_overrides: Value,
    /// The `sidebarAutoSettle*` settings, by their names.
    pub auto_settle: Value,
    /// The `agentFeedback.mode` setting; every prompt carries it.
    pub agent_feedback: String,
}

/// Everything a decision may not read for itself.
pub struct Env<'a> {
    /// The server clock, in milliseconds since 1970. One command reads one instant.
    pub now_ms: i64,
    pub ids: &'a mut dyn Ids,
    pub providers: &'a dyn Providers,
    pub settings: &'a Settings,
    /// The provider sessions whose process is running.
    pub live_sessions: &'a [LiveSession],
    /// Set when an agent sends the command; `None` for a person.
    pub caller_limit: Option<DispatchModes>,
}

impl Env<'_> {
    pub fn now_iso(&self) -> String {
        time::format_iso_ms(self.now_ms)
    }
}

/// Why a command produced no plan.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    /// Node records this in the command's receipt, so a retry is refused too.
    #[error("{0}")]
    Rejected(String),
    /// This command, or this case of it, is not ported. Nothing may be written.
    #[error("Ocean cannot do this yet: {0}")]
    NotSupported(String),
    /// Refused before the command is taken up, so no receipt is written and a
    /// retry runs again.
    #[error("{0}")]
    Unrecorded(String),
    #[error(transparent)]
    State(#[from] StateError),
}

pub(crate) fn rejected(message: impl Into<String>) -> Refusal {
    Refusal::Rejected(message.into())
}

pub(crate) fn not_supported(what: impl Into<String>) -> Refusal {
    Refusal::NotSupported(what.into())
}

/// An old chat of an agent this server does not run yet: it opens and reads as
/// before, and refuses to start anything.
pub(crate) fn unavailable_agent() -> Refusal {
    not_supported("using this agent. Choose another agent to continue this thread")
}

/// `provider-session.detach`: the thread lets go of a session.
fn detach_session(
    state: &dyn State,
    command: &Value,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    let thread_id = rules::text(command, "threadId");
    let session_id = rules::text(command, "providerSessionId");
    let sessions = state.rows(thread_id, state::Table::ProviderSessions)?;
    let Some(session) = rules::by_id(&sessions, session_id) else {
        return Err(rejected(format!(
            "Provider session {session_id} does not belong to thread {thread_id}."
        )));
    };
    let now = env.now_iso();
    let mut payload = serde_json::json!({ "providerSessionId": session_id, "detachedAt": now });
    let mut effect = serde_json::json!({
        "type": "provider-session.detach",
        "providerSessionId": session_id,
    });
    if let Some(reason) = command["reason"].as_str() {
        payload["reason"] = reason.into();
        effect["detail"] = reason.into();
    }
    let meta = emit::Meta::provider(rules::text(session, "providerInstanceId"))
        .driver(rules::text(session, "driver"));
    emit.event(env, "provider-session.detached", thread_id, meta, payload);
    emit.effect(thread_id, session_id, effect);
    Ok(())
}

/// The thread a command is about, which its receipt names.
pub fn command_thread_id(command: &Value) -> Option<&str> {
    let key = match command.get("type").and_then(Value::as_str)? {
        "thread.fork" => "targetThreadId",
        "thread.merge_back" => "targetThreadId",
        "delegated_task.request"
        | "delegated_task.remote.request"
        | "delegated_task.remote.start"
        | "delegated_task.remote.complete"
        | "delegated_task.remote.stop"
        | "thread.created.record"
        | "delegated_task.wake-policy"
        | "delegated_task.completion-delivery.acknowledge"
        | "delegated_task.completion-delivery.dispose" => "parentThreadId",
        _ => "threadId",
    };
    command.get(key).and_then(Value::as_str)
}

/// Decides one command. `command` is the encoded
/// `OrchestrationV2ServerCommand`.
pub fn decide(state: &dyn State, command: &Value, env: &mut Env<'_>) -> Result<Plan, Refusal> {
    let kind = command
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| not_supported("a command without a type"))?;
    let command_id = command
        .get("commandId")
        .and_then(Value::as_str)
        .ok_or_else(|| not_supported("a command without an id"))?;
    check_caller_limit(state, command, env)?;
    let mut emit = Emitter::new(command_id);
    match kind {
        "thread.create" => threads::create(state, command, env, &mut emit)?,
        "message.dispatch" => {
            messages::dispatch(state, command, env, &mut emit)?;
            delegated::record_followup(state, command, None, env, &mut emit)?;
        }
        "delegated_task.request" => delegated::request(state, command, env, &mut emit)?,
        "notification.delivery.accept" => {
            delegated_delivery::accept(state, command, env, &mut emit)?;
        }
        "run.interrupt" => {
            interrupt::interrupt(state, command, env, &mut emit)?;
            if command.get("holdQueue").and_then(Value::as_bool) == Some(true) {
                emit.stop_delegated_tasks(command);
            }
        }
        "thread.background-work.settle" => {
            interrupt::settle_background_work(state, command, env, &mut emit)?;
        }
        "thread.stop" => interrupt::stop_thread(state, command, env, &mut emit)?,
        "provider-session.detach" => detach_session(state, command, env, &mut emit)?,
        "thread.delete" => delete::delete(state, command, env, &mut emit)?,
        "thread.model-selection.set" | "provider.switch" => {
            switch::select(state, command, kind, env, &mut emit)?;
        }
        "thread.handoff.update" => moves::update(state, command, env, &mut emit)?,
        "thread.link-origin.adopt" => moves::adopt(state, command, env, &mut emit)?,
        "thread.fork" => fork::fork(state, command, env, &mut emit)?,
        "thread.merge_back" => fork::merge_back(state, command, env, &mut emit)?,
        "checkpoint.rollback" => rewind::request(state, command, env, &mut emit)?,
        "checkpoint.rollback.fail" => rewind::failed(state, command, env, &mut emit)?,
        "runtime-request.respond" => requests::respond(state, command, env, &mut emit)?,
        "thread.user-input.dismiss" => requests::dismiss(state, command, env, &mut emit)?,
        "runtime-request.delivery.fail" => {
            requests::delivery_failed(state, command, env, &mut emit)?;
        }
        "queue.resume" | "queued-run.start" => queue::resume(state, command, env, &mut emit)?,
        "queued-run.reorder" => queue::reorder(state, command, env, &mut emit)?,
        "queued-run.cancel" => queue::cancel(state, command, env, &mut emit)?,
        "queued-run.edit" => queue::edit(state, command, env, &mut emit)?,
        "queued-message.promote-to-steer" => steer::promote(state, command, env, &mut emit)?,
        other if prepared::handles(other) => {
            prepared::decide(state, command, other, env, &mut emit)?;
        }
        other if records::handles(other) => {
            records::decide(state, command, other, env, &mut emit)?;
        }
        other if pulls::handles(other) => {
            pulls::decide(state, command, other, env, &mut emit)?;
        }
        other if workspace::handles(other) => {
            workspace::decide(state, command, other, env, &mut emit)?;
        }
        other if thread_state::handles(other) => {
            thread_state::decide(state, command, other, env, &mut emit)?;
        }
        other => return Err(not_supported(format!("the {other} command"))),
    }
    let mut plan = emit.finish();
    delegated_delivery::as_notices(state, &mut plan)?;
    limits::refuse_above_ceiling(state, &plan, env)?;
    // These succeed when there is nothing to change.
    let may_be_empty = matches!(
        kind,
        "thread.visit"
            | "thread.group.set"
            | "queued-run.reorder"
            | "thread.background-work.settle"
            | "thread.stop"
            | "thread.pull-request.watch"
            | "thread.pull-request-watch.checks-reopen"
            | "thread.interrupt.unresponsive"
            | "subagent.stop"
    ) || (kind == "run.interrupt"
        && command.get("allowAlreadySettled").and_then(Value::as_bool) == Some(true))
        || (kind == "delegated_task.completion-delivery.acknowledge"
            && command.get("observedByRunId").is_some_and(Value::is_null))
        || (kind == "thread.delete"
            && command.get("onlyIfUnused").and_then(Value::as_bool) == Some(true));
    if plan.events.is_empty() && !may_be_empty {
        return Err(rejected("Command produced no domain events."));
    }
    Ok(plan)
}
