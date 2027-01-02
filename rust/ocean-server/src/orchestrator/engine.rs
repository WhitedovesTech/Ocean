//! The server that runs chat: it takes commands, runs the effects they queue
//! against live provider sessions, and stores what the providers report.
//!
//! One lock is held while a decision reads the state and commits it, which is
//! what Node's per-thread locks give it. A turn that needs more than this
//! (handoffs, fork histories, several folders) fails with a reason.

mod branch;
mod cleanup;
mod continuation;
mod force_stop;
mod handoff;
mod mcp_apps;
mod rewind;
mod settle;
mod signout;
mod suggestions;
pub use signout::SignOut;
mod tasks;
mod threads;
mod title;
mod workflows;

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError, RwLock, Weak,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use ocean_orchestrator::{
    Captured, Continuation, Ids, ProviderInfo, Providers, RunConsumer, RunSettings, Settings,
    State, Trigger, TurnStart, abandoned_turns, capture, capture_command_id, failure_note,
    handoff::{message_reference, with_sender_note},
    handoff_start::SessionFacts,
    handoff_start::rewound_handoff,
    recover_start::{LostHistory, StartFailure, lacks_kept_turns, lost_history, start_failure},
    restart_continuation, running_turn,
    state::Table,
    time, unsent_resume_source,
};
use ocean_providers::live::{
    LiveAdapter, LiveError, LiveSession, SessionEvent, SessionManager, random_uuid,
};
use rusqlite::Connection;
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc, oneshot};

use super::{
    DispatchError, Host, RunServer, SqlState, dispatch, dispatch_cancelling, finalise_delegated,
    react, recover_delegated, recovery::recover, send_owed_wakes, snapshots,
};
use crate::{
    effect_outbox::Effect,
    effect_worker::{EffectWorker, Execution, ExecutionError, Executor},
    provider_update::gate,
    writer::{CommitCommandPlan, CommitOutcome, PendingEvent, Plan, WriterHandle},
};
pub use cleanup::{NoResources, ResourceFuture, SettleRun, SettleScript, ThreadResources};
use handoff::ForkStart;

/// How often idle sessions are looked for.
const IDLE_SWEEP: Duration = Duration::from_secs(15);

/// How long a provider has to let go of a detached thread.
const UNLOAD_WAIT: Duration = Duration::from_secs(10);

/// How long a Stop waits for the provider to end its turn.
const INTERRUPT_WAIT: Duration = Duration::from_secs(30);

/// One configured provider instance.
pub struct Provider {
    pub continuation_key: String,
    /// What the adapter runs the program with: path, arguments, home,
    /// environment. [`Engine::apply_settings`] replaces an instance only when
    /// this changes, so leave the model list and display name out of it.
    pub config: Value,
    pub adapter: Box<dyn LiveAdapter>,
}

/// The settings the engine works from, as a whole.
pub struct EngineSettings {
    pub settings: Settings,
    /// `responseStreamingMode`; a project's own comes from the settings.
    pub streaming_mode: String,
    /// The enabled instances, by id.
    pub providers: HashMap<String, Provider>,
    /// `textGenerationModelSelection` and `threadTitleInstructions`; a
    /// project's own come from the settings.
    pub text_generation: Value,
}

pub struct EngineConfig {
    pub database: std::path::PathBuf,
    pub providers: HashMap<String, Provider>,
    pub settings: Settings,
    /// `responseStreamingMode`.
    pub streaming_mode: String,
    /// As in [`EngineSettings`].
    pub text_generation: Value,
    /// Fields laid over each provider policy, as Node's test layer does. The
    /// server leaves it unset.
    pub policy_override: Option<Value>,
    pub clock: Arc<dyn Fn() -> i64 + Send + Sync>,
    pub ids: Box<dyn Ids + Send>,
    /// Where messages' uploaded files are kept.
    pub attachments_dir: std::path::PathBuf,
    /// Terminals, previews and devices, to let go of with a thread.
    pub resources: Arc<dyn ThreadResources>,
}

/// Random ids, as the server allocates them.
pub struct SystemIds;

impl Ids for SystemIds {
    fn uuid_v4(&mut self) -> String {
        random_uuid()
    }

    fn uuid_v7(&mut self) -> String {
        let millis = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_millis());
        let time = format!("{millis:012x}");
        let random = random_uuid();
        format!("{}-{}-7{}", &time[..8], &time[8..12], &random[15..])
    }
}

struct Instances(HashMap<String, ProviderInfo>);

impl Providers for Instances {
    fn get(&self, instance_id: &str) -> Option<ProviderInfo> {
        self.0.get(instance_id).cloned()
    }
}

/// What Node says where a provider has no way to continue without a message.
const RESUME_UNSUPPORTED: &str =
    "This provider cannot resume without a new message. Send a message to continue.";

/// What the engine tells a session's loop.
enum Told {
    Follow(Box<RunConsumer>),
    /// The provider did not take a run's turn.
    StartFailed(String, String),
    /// The history a run's prompt carries, put back if it is dropped.
    Restorable(String, Vec<Value>),
    /// The session's instance was reconfigured or removed, or with a reason
    /// for its runs, signed in or out.
    Retire(oneshot::Sender<()>, Option<String>),
    /// Answered once everything the provider has said so far is stored.
    CatchUp(oneshot::Sender<()>),
    /// A thread let go of the session: its runs end now.
    Detached(String, oneshot::Sender<()>),
    /// Keeps what the provider says about its runs until the sender is gone,
    /// so a record of the turn's start is stored ahead of it.
    Hold(oneshot::Receiver<()>),
    /// While held, handles the next queued event and answers.
    Step(oneshot::Sender<()>),
}

/// A Stop waiting for its turn to be settled.
struct Settle {
    thread_id: String,
    payload: Value,
    command: Value,
    done: oneshot::Sender<Result<(), String>>,
}

/// A session's event loop, and the threads attached to it.
struct Pump {
    /// Tells a session's loop apart from the one a reopened session gets.
    generation: u64,
    told: mpsc::UnboundedSender<Told>,
    threads: Arc<Mutex<Vec<String>>>,
    /// What each attached thread was last loaded with.
    loaded: HashMap<String, String>,
    /// A session with no thread left still reports through this one.
    last_detached: Option<String>,
}

struct ActiveCall {
    count: Arc<AtomicUsize>,
    notify: Arc<Notify>,
}

impl ActiveCall {
    fn enter(count: &Arc<AtomicUsize>, notify: &Arc<Notify>) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        notify.notify_one();
        Self {
            count: Arc::clone(count),
            notify: Arc::clone(notify),
        }
    }
}

impl Drop for ActiveCall {
    fn drop(&mut self) {
        self.count.fetch_sub(1, Ordering::SeqCst);
        self.notify.notify_one();
    }
}

struct Inner {
    writer: WriterHandle,
    reader: Mutex<Connection>,
    host: Arc<Mutex<Host>>,
    providers: RwLock<HashMap<String, Arc<Provider>>>,
    sessions: SessionManager,
    pumps: Mutex<HashMap<String, Pump>>,
    settling: Mutex<Vec<Settle>>,
    generations: std::sync::atomic::AtomicU64,
    active_calls: Arc<AtomicUsize>,
    work_notify: Arc<Notify>,
    worker: std::sync::OnceLock<EffectWorker<Effects>>,
    streaming_mode: Mutex<String>,
    text_generation: Mutex<Value>,
    /// Where Claude runs when it writes a title.
    title_directory: std::path::PathBuf,
    policy_override: Option<Value>,
    clock: Arc<dyn Fn() -> i64 + Send + Sync>,
    attachments_dir: std::path::PathBuf,
    resources: Arc<dyn ThreadResources>,
    sign_out: std::sync::OnceLock<SignOut>,
    suggestions: suggestions::Suggestions,
    command_outputs: Arc<crate::command_output::CommandOutputHub>,
}

fn infos(providers: &HashMap<String, Arc<Provider>>) -> Box<Instances> {
    Box::new(Instances(
        providers
            .iter()
            .map(|(id, provider)| {
                (
                    id.clone(),
                    ProviderInfo {
                        driver: provider.adapter.driver().to_string(),
                        continuation_key: provider.continuation_key.clone(),
                        enabled: true,
                        capabilities: provider.adapter.capabilities(),
                    },
                )
            })
            .collect(),
    ))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn set(value: &Value, key: &str) -> bool {
    value.get(key).is_some_and(|value| !value.is_null())
}

fn by_id(rows: Vec<Value>, id: &Value) -> Option<Value> {
    rows.into_iter().find(|row| &row["id"] == id)
}

fn failure(error: impl std::fmt::Display) -> ExecutionError {
    ExecutionError {
        message: error.to_string(),
        cannot_settle_run: false,
    }
}

fn event(thread_id: &str, event_type: &str, at: &str, payload: Value) -> PendingEvent {
    PendingEvent {
        event_id: String::new(),
        thread_id: thread_id.to_string(),
        event_type: event_type.to_string(),
        occurred_at: at.to_string(),
        payload,
        run_id: None,
        node_id: None,
        driver: None,
        provider_instance_id: None,
        raw_event_id: None,
        cleanup: None,
    }
}

/// An open session and whether the thread was just attached to it.
struct Opening {
    session: Arc<dyn LiveSession>,
    session_id: String,
    attach: bool,
}

/// What a turn start reads before it opens a session.
struct Starting {
    thread: Value,
    run: Value,
    provider_thread: Value,
    session: Option<Value>,
    scope: Value,
    policy: Value,
    driver: String,
}

impl Inner {
    fn provider(&self, instance_id: &str) -> Result<Arc<Provider>, String> {
        self.providers
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(instance_id)
            .cloned()
            .ok_or_else(|| format!("No provider adapter is registered for {instance_id}."))
    }

    /// `resolveProjectSettings` for how a project's turns stream.
    fn streaming_mode(&self, project_id: &str) -> String {
        let own = lock(&self.host).settings.project_overrides[project_id]["responseStreamingMode"]
            .as_str()
            .map(String::from);
        own.unwrap_or_else(|| lock(&self.streaming_mode).clone())
    }

    fn reader(&self) -> MutexGuard<'_, Connection> {
        let reader = lock(&self.reader);
        let now = (self.clock)();
        let mut host = lock(&self.host);
        host.now_ms = now;
        host.live_sessions = lock(&self.pumps)
            .iter()
            .filter_map(|(id, pump)| {
                let session = self.sessions.get(id).filter(|session| !session.ended())?;
                // As in Node, only these say when they have read a steer.
                let driver = session.provider_session()["driver"].clone();
                let busy_threads = lock(&pump.threads)
                    .iter()
                    .filter(|thread| session.has_background_work_for(thread))
                    .cloned()
                    .collect();
                Some(ocean_orchestrator::LiveSession {
                    id: id.clone(),
                    reports_steer_acceptance: driver == "codex" || driver == "claudeAgent",
                    busy: session.has_pending_background_work(),
                    busy_threads,
                    applies_model_selection: session.applies_model_selection(),
                    own_turn: ocean_orchestrator::OwnTurn(Some({
                        let session = Arc::clone(&session);
                        Arc::new(move |text: &str| session.needs_own_turn(text))
                    })),
                })
            })
            .collect();
        drop(host);
        reader
    }

    /// `endRestartLoad`: a continued run that ended interrupted or failed,
    /// with nothing continuing it, lets go of what its load kept running.
    fn end_restart_loads(&self, reader: &Connection, events: &[PendingEvent]) {
        for event in events {
            let ended = match event.event_type.as_str() {
                "run.updated"
                    if matches!(text(&event.payload, "status"), "interrupted" | "failed")
                        && set(&event.payload, "restartContinuationOfRunId") =>
                {
                    text(&event.payload, "id")
                }
                "turn-item.updated"
                    if text(&event.payload, "type") == "run_interrupt_request"
                        && set(&event.payload, "runId") =>
                {
                    text(&event.payload, "runId")
                }
                _ => continue,
            };
            let state = SqlState(reader);
            let rows = |table: Table| state.rows(&event.thread_id, table).unwrap_or_default();
            let runs = rows(Table::Runs);
            let Some(run) = runs.iter().find(|run| text(run, "id") == ended) else {
                continue;
            };
            let source = &run["restartContinuationOfRunId"];
            if source.is_null()
                || !matches!(text(run, "status"), "interrupted" | "failed")
                || runs
                    .iter()
                    .any(|other| other["restartContinuationOfRunId"] == run["id"])
            {
                continue;
            }
            let Some(provider_thread) =
                by_id(rows(Table::ProviderThreads), &run["providerThreadId"])
            else {
                continue;
            };
            let Some(session) = self
                .sessions
                .get(text(&provider_thread, "providerSessionId"))
            else {
                continue;
            };
            // A retry that ended before its start left the load with the run
            // it retries.
            session.retry_restart_load(&json!({
                "providerThread": provider_thread,
                "runId": source,
                "retryRunId": run["id"],
            }));
            let input = json!({ "providerThread": provider_thread, "runId": run["id"] });
            tokio::spawn(async move {
                if let Err(error) = session.end_restart_load(&input).await {
                    eprintln!("ending a restart load failed: {error}");
                }
            });
        }
    }

    fn wake_worker(&self) {
        if let Some(worker) = self.worker.get() {
            worker.notify_available();
        }
    }

    fn dispatch(&self, command: Value) -> Result<CommitOutcome, DispatchError> {
        self.dispatch_cancelling(command, None)
    }

    /// Brings the parent's task up to a child no event has touched.
    fn finalise_delegated(&self, child_id: &str) -> Result<(), Value> {
        let reader = self.reader();
        finalise_delegated(&self.writer, &reader, child_id, None, &self.host)
            .map_err(|error| json!({ "message": error.to_string() }))
    }

    fn dispatch_cancelling(
        &self,
        command: Value,
        cancel: Option<Value>,
    ) -> Result<CommitOutcome, DispatchError> {
        let reader = self.reader();
        let outcome = dispatch_cancelling(&self.writer, &reader, command, cancel, &self.host)?;
        // A repeated command reacts to nothing: it did all that the first time.
        let events: Vec<PendingEvent> = outcome
            .stored_events
            .iter()
            .filter(|_| !outcome.replayed)
            .map(|stored| stored.event.clone())
            .collect();
        react(&self.writer, &reader, &events, &self.host)?;
        self.end_restart_loads(&reader, &events);
        drop(reader);
        self.work_notify.notify_one();
        self.wake_worker();
        Ok(outcome)
    }

    /// Stores events a service writes itself, with their ids.
    fn write_events(
        &self,
        reader: &Connection,
        mut events: Vec<PendingEvent>,
    ) -> Result<(), String> {
        if events.is_empty() {
            return Ok(());
        }
        let now = time::format_iso_ms(lock(&self.host).now_ms);
        {
            let mut host = lock(&self.host);
            for event in &mut events {
                event.event_id = format!("event:{}", host.ids.uuid_v7());
            }
        }
        let react_to = events.clone();
        self.writer
            .write(
                Plan {
                    events,
                    ..Plan::default()
                },
                now,
            )
            .map_err(|error| error.to_string())?;
        react(&self.writer, reader, &react_to, &self.host).map_err(|error| error.to_string())
    }

    fn session_events(
        &self,
        reader: &Connection,
        event_type: &str,
        threads: &[String],
        record: &Value,
    ) -> Result<(), String> {
        let now = time::format_iso_ms(lock(&self.host).now_ms);
        let events = threads
            .iter()
            .map(|thread_id| {
                let mut written = event(thread_id, event_type, &now, record.clone());
                written.driver = record["driver"].as_str().map(str::to_string);
                written.provider_instance_id =
                    record["providerInstanceId"].as_str().map(str::to_string);
                written
            })
            .collect();
        self.write_events(reader, events)
    }

    /// The runtime policy a thread's provider session works under.
    fn policy(&self, thread: &Value) -> Result<Value, String> {
        let cwd = match thread["worktreePath"].as_str() {
            Some(path) => path.to_string(),
            None => SqlState(&self.reader())
                .project_root(text(thread, "projectId"))
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "Project not found.".to_string())?,
        };
        let mut policy = json!({
            "runtimeMode": thread["runtimeMode"],
            "interactionMode": thread["interactionMode"],
            "cwd": cwd,
        });
        if let Some(ceiling) = &lock(&self.host).settings.ceiling {
            policy["maxRuntimeMode"] = json!(ceiling.max_runtime_mode);
        }
        if let Some(workspace) = crate::workspace_folders::policy_workspace_conn(
            &self.reader(),
            text(thread, "projectId"),
            thread["worktreePath"].as_str(),
        ) {
            policy["workspace"] = workspace;
        }
        if let Some(fields) = self.policy_override.as_ref().and_then(Value::as_object) {
            for (name, value) in fields {
                policy[name] = value.clone();
            }
        }
        Ok(policy)
    }

    fn starting(&self, thread_id: &str, run_id: &str) -> Result<Option<Starting>, String> {
        let reader = self.reader();
        let state = SqlState(&reader);
        let rows = |table: Table| state.rows(thread_id, table).map_err(|e| e.to_string());
        let Some(thread) = state.thread(thread_id).map_err(|e| e.to_string())? else {
            return Ok(None);
        };
        let Some(run) = by_id(rows(Table::Runs)?, &json!(run_id)) else {
            return Err(format!("Run {run_id} was not found."));
        };
        if set(&thread, "deletedAt") || text(&run, "status") != "starting" {
            return Ok(None);
        }
        let root_node = by_id(rows(Table::Nodes)?, &run["rootNodeId"]);
        let attempt = by_id(rows(Table::Attempts)?, &run["activeAttemptId"]);
        let provider_thread = by_id(rows(Table::ProviderThreads)?, &run["providerThreadId"]);
        let message = by_id(rows(Table::Messages)?, &run["userMessageId"]);
        let scope = match &root_node {
            Some(node) => by_id(rows(Table::CheckpointScopes)?, &node["checkpointScopeId"]),
            None => None,
        };
        let (Some(_), Some(provider_thread), Some(_), Some(scope)) =
            (attempt, provider_thread, message, scope)
        else {
            return Err(format!(
                "Run {run_id} is missing its execution projection state."
            ));
        };
        let session = by_id(
            rows(Table::ProviderSessions)?,
            &provider_thread["providerSessionId"],
        );
        let instance = text(&run["modelSelection"], "instanceId");
        let driver = self.provider(instance)?.adapter.driver().to_string();
        // The policy reads the database itself, and this lock is not re-entrant.
        drop(reader);
        let policy = self.policy(&thread)?;
        Ok(Some(Starting {
            thread,
            run,
            provider_thread,
            session,
            scope,
            policy,
            driver,
        }))
    }

    fn run_is_running(&self, thread_id: &str, run_id: &str) -> Result<bool, String> {
        let reader = self.reader();
        let runs = SqlState(&reader)
            .rows(thread_id, Table::Runs)
            .map_err(|e| e.to_string())?;
        Ok(by_id(runs, &json!(run_id)).is_some_and(|run| text(&run, "status") == "running"))
    }

    async fn start_turn(
        self: &Arc<Self>,
        thread_id: &str,
        run_id: &str,
        will_retry: bool,
    ) -> Result<(), String> {
        let Some(start) = self.starting(thread_id, run_id)? else {
            return Ok(());
        };
        let Starting {
            thread,
            run,
            provider_thread,
            session: stored_session,
            scope,
            policy,
            driver,
        } = start;
        if self
            .answered_command(thread_id, run_id, &provider_thread)
            .await?
        {
            return Ok(());
        }
        self.stop_abandoned_turns(thread_id, run_id, &provider_thread)
            .await?;
        // Storage cleanup removes idle worktrees; the chat's next turn brings
        // its checkout back before the snapshot reads it.
        if let Err(message) = crate::worktree_restore::restore(&thread).await {
            if will_retry {
                return Err(message);
            }
            // Git can refuse the checkout, as while the branch is checked out in
            // the project folder. A folder still missing is offered the same
            // recovery as one the provider finds missing.
            let missing = thread["worktreePath"]
                .as_str()
                .filter(|folder| !std::path::Path::new(folder).try_exists().unwrap_or(true))
                .map(|folder| {
                    format!("This thread's workspace folder no longer exists or is not a directory: {folder}")
                });
            return self.fail_starting(
                thread_id,
                run_id,
                &StartFailure {
                    signal: "worktree-recreate-failure",
                    title: "Couldn't recreate thread workspace",
                    class: "provider_error",
                    message: missing.as_deref().unwrap_or(&message),
                    code: missing.is_some().then_some("ocean_workspace_missing"),
                },
            );
        }
        if let Err(message) = crate::worktree_restore::run_setup(&thread).await {
            return self.fail_starting(
                thread_id,
                run_id,
                &StartFailure {
                    signal: "worktree-setup-failure",
                    title: "Couldn't set up restored workspace",
                    class: "provider_error",
                    message: &message,
                    code: None,
                },
            );
        }
        // A restarted run may already have edited the folder.
        if !set(&run, "startedAt") {
            let repo_scopes: Vec<(String, String)> = {
                let reader = self.reader();
                let side_chat = SqlState(&reader)
                    .thread(thread_id)
                    .ok()
                    .flatten()
                    .is_some_and(|t| t["lineage"]["sideChat"] == true);
                if side_chat {
                    Vec::new()
                } else {
                    let project_id = text(&thread, "projectId");
                    let worktree_path = thread["worktreePath"].as_str();
                    let folders = crate::workspace_folders::for_thread_conn(&reader, worktree_path);
                    let submodules = crate::workspace_folders::submodules_conn(
                        &reader,
                        project_id,
                        worktree_path,
                        &folders,
                    );
                    folders
                        .into_iter()
                        .chain(submodules)
                        .map(|folder| {
                            let repo_path =
                                folder.repository_path.as_deref().unwrap_or(&folder.path);
                            (
                                snapshots::repository_scope_id(thread_id, repo_path),
                                folder.path,
                            )
                        })
                        .collect()
                }
            };
            let cwd = std::path::PathBuf::from(text(&scope, "cwd"));
            let scope_id = text(&scope, "id").to_string();
            let run_id_owned = run_id.to_string();
            let ordinal = run["ordinal"].as_i64().unwrap_or(1) - 1;
            let taken = tokio::task::spawn_blocking(move || {
                let mut all_scopes: Vec<(&str, &str)> =
                    vec![(scope_id.as_str(), cwd.to_str().unwrap_or_default())];
                for (id, path) in &repo_scopes {
                    all_scopes.push((id.as_str(), path.as_str()));
                }
                let nested = if repo_scopes.is_empty() {
                    Vec::new()
                } else {
                    snapshots::nested_scope_paths(&all_scopes)
                };
                let exclude_for = |id: &str| -> &[String] {
                    nested
                        .iter()
                        .find(|(scope_id, _)| scope_id == id)
                        .map_or(&[][..], |(_, paths)| paths.as_slice())
                };
                let root_result = snapshots::baseline_with_excludes(
                    &cwd,
                    &scope_id,
                    ordinal,
                    None,
                    exclude_for(&scope_id),
                );
                for (repo_id, repo_cwd) in &repo_scopes {
                    if let Err(error) = snapshots::baseline_with_excludes(
                        std::path::Path::new(repo_cwd),
                        repo_id,
                        ordinal,
                        None,
                        exclude_for(repo_id),
                    ) {
                        eprintln!(
                            "repository checkpoint baseline failed for run {run_id_owned}: {error}"
                        );
                    }
                }
                root_result
            })
            .await
            .map_err(|error| error.to_string())?;
            // A turn still runs when its snapshot could not be taken.
            if let Err(error) = taken {
                eprintln!("checkpoint baseline failed for run {run_id}: {error}");
            }
        }
        let suggests = {
            let reader = self.reader();
            allows_suggestions(&SqlState(&reader), thread_id, &thread, &run)?
        };
        let Opening {
            session,
            session_id,
            attach,
        } = match self
            .open_session(
                thread_id,
                &run["modelSelection"],
                &provider_thread,
                stored_session.as_ref(),
                &policy,
                suggests,
            )
            .await
        {
            Err(error) if !will_retry => {
                return self.fail_starting(
                    thread_id,
                    run_id,
                    &StartFailure {
                        signal: "provider-session-open-failure",
                        title: "Provider session failed to open",
                        class: "provider_error",
                        message: &error,
                        code: None,
                    },
                );
            }
            opened => opened?,
        };
        let loading = ForkStart {
            thread: &thread,
            run: &run,
            provider_thread: &provider_thread,
            session: &session,
            session_id: &session_id,
            policy: &policy,
        };
        let fork = self.load_fork(&loading, will_retry).await?;
        let (fork_transfer, fallback_handoff, forked) = match fork {
            Some(fork) => (fork.transfer, fork.fallback_handoff, Some(fork.loaded)),
            None => (None, None, None),
        };
        let mut recovered = None;
        let lost = if forked.is_none() && !provider_thread["nativeThreadRef"].is_null() {
            let driver = session.provider_session()["driver"].clone();
            let reader = self.reader();
            lost_history(
                &SqlState(&reader),
                thread_id,
                run_id,
                driver.as_str().unwrap_or_default(),
            )
            .map_err(|error| error.to_string())?
        } else {
            None
        };
        // A rewind can leave a provider a fresh session without the kept turns.
        let lacks = if forked.is_none()
            && lost.is_none()
            && session.provider_session()["capabilities"]["checkpointing"]["providerCanRollbackConversation"]
                != true
        {
            let reader = self.reader();
            let state = SqlState(&reader);
            let rewound = rewound_handoff(&state, thread_id, run_id)
                .map_err(|error| error.to_string())?
                .is_some();
            lacks_kept_turns(&state, thread_id, run_id)
                .map_err(|error| error.to_string())?
                .filter(|_| !rewound)
        } else {
            None
        };
        // Its background work would be lost with the conversation.
        if lost == Some(LostHistory::Rejected) && session.has_background_work_for(thread_id) {
            return Err("The target provider still has background work running. Wait for it to finish or stop it before retrying the handoff.".to_string());
        }
        let loaded = if let Some(forked) = forked {
            forked
        } else if lost.is_some() || lacks == Some(false) {
            let fresh = self.recover_session(&loading).await?;
            recovered = Some(fresh.item);
            fresh.loaded
        } else if provider_thread["nativeThreadRef"].is_null() {
            let input = json!({
                "threadId": thread_id,
                "title": thread["title"],
                "modelSelection": run["modelSelection"],
                "runtimePolicy": policy,
                "providerSessionId": session_id,
                "existingProviderThread": provider_thread,
            });
            session
                .ensure_thread(&input)
                .await
                .map_err(|error| error.to_string())?
        } else {
            if set(&run, "restartContinuationOfRunId") {
                session.retry_restart_load(&json!({
                    "providerThread": provider_thread,
                    "runId": run["restartContinuationOfRunId"],
                    "retryRunId": run_id,
                }));
            }
            // Loaded again when the thread was detached from a shared process,
            // or what it was loaded with has changed.
            let key = load_key(&session, &provider_thread, &run["modelSelection"], &policy);
            if !attach && self.is_loaded(&session_id, thread_id, &key) {
                provider_thread.clone()
            } else {
                let mut input = json!({
                    "providerThread": provider_thread,
                    "threadId": thread_id,
                    "modelSelection": run["modelSelection"],
                    "runtimePolicy": policy,
                });
                // A continued run loads the permissions its turn will use.
                if set(&run, "restartContinuationOfRunId") {
                    input["restartContinuationRunId"] = json!(run_id);
                }
                match session.resume_thread(&input).await {
                    Ok(loaded) => loaded,
                    // The program may have resumed it without answering; a fresh
                    // session would split the conversation.
                    Err(error @ (LiveError::Unresponsive(_) | LiveError::Blocked(_))) => {
                        return Err(error.to_string());
                    }
                    Err(error) => {
                        eprintln!("recovering provider context in a fresh session: {error}");
                        let (caught_up, done) = oneshot::channel();
                        if self.try_tell(&session_id, Told::CatchUp(caught_up)).is_ok() {
                            let _ = done.await;
                        }
                        let fresh = self.recover_session(&loading).await?;
                        recovered = Some(fresh.item);
                        fresh.loaded
                    }
                }
            }
        };
        // Nothing has reached the rewound session yet, so it takes the summary.
        if lacks == Some(true) && recovered.is_none() {
            recovered = Some(self.record_recovery(thread_id, run_id)?);
        }
        self.mark_loaded(
            &session_id,
            thread_id,
            load_key(&session, &loaded, &run["modelSelection"], &policy),
        );
        let resume_fell_back = recovered.is_some();
        let recovery_item = recovered.flatten();
        // What the program said while loading is stored before the turn is.
        let (caught_up, done) = oneshot::channel();
        if self.try_tell(&session_id, Told::CatchUp(caught_up)).is_ok() {
            let _ = done.await;
        }
        let history = self.history_of(thread_id, run_id, &loaded, &session, resume_fell_back)?;
        // Only Codex and Claude continue a turn without a message; context still
        // waiting makes it a prompted turn, which any agent takes.
        let bare_resume = {
            let reader = self.reader();
            let state = SqlState(&reader);
            matches!(resumption(&state, thread_id, &run)?, Resumption::Native)
                && prompt_of(&state, thread_id, run_id)?.is_none_or(|(_, note)| note.is_none())
        };
        if bare_resume
            && history
                .as_ref()
                .is_none_or(|history| !history.has_context())
            && !matches!(driver.as_str(), "codex" | "claudeAgent")
        {
            return self.fail_starting(
                thread_id,
                run_id,
                &StartFailure {
                    signal: "resume-unsupported",
                    title: "Native resume is unavailable",
                    class: "provider_error",
                    message: RESUME_UNSUPPORTED,
                    code: None,
                },
            );
        }

        let turn = {
            let reader = self.reader();
            let record = session.provider_session();
            let selection = run_selection(&SqlState(&reader), thread_id, run_id)?;
            let facts = SessionFacts {
                known_window: session.model_context_window(&selection),
                can_reuse: &|previous, next| session.can_reuse_context_usage(previous, next),
            };
            let start = TurnStart {
                thread_id,
                run_id,
                driver: &driver,
                provider_session: &record,
                provider_thread: Some(&loaded),
                fork_transfer: fork_transfer.as_ref(),
                fallback_handoff: fallback_handoff.as_deref(),
                recovery_item: recovery_item.as_ref(),
                facts: &facts,
            };
            let settings = RunSettings {
                streaming_mode: self.streaming_mode(text(&thread, "projectId")),
                background_compaction: false,
                compaction_threshold: None,
            };
            let (consumer, plan) = {
                let mut host = lock(&self.host);
                let mut env = host.env();
                RunConsumer::start(&SqlState(&reader), &start, settings, &mut env)
                    .map_err(|error| error.to_string())?
            };
            let events = plan.events.clone();
            let now = time::format_iso_ms(lock(&self.host).now_ms);
            // The item of a history given to this turn belongs at its start.
            for event in &events {
                if event.event_type == "turn-item.updated" && event.payload["type"] == "handoff" {
                    self.writer
                        .reserve_run_start(
                            thread_id.to_string(),
                            text(&event.payload, "id").to_string(),
                            run_id.to_string(),
                        )
                        .map_err(|error| error.to_string())?;
                }
            }
            if !events.is_empty() {
                self.writer
                    .write(plan, now)
                    .map_err(|error| error.to_string())?;
            }
            let lost = self
                .try_tell(&session_id, Told::Follow(Box::new(consumer)))
                .err();
            react(&self.writer, &reader, &events, &self.host).map_err(|e| e.to_string())?;
            match lost {
                // The session ended while the run was being stored.
                Some(Told::Follow(run)) => {
                    drop(reader);
                    self.fail_runs(&mut vec![*run], &stream_failure(None, ""));
                    return Ok(());
                }
                _ => {
                    let previous = provider_thread["nativeThreadRef"]["nativeId"].as_str();
                    let references = session.provider_session()["driver"] == "codex";
                    turn_input(&reader, &thread, run_id, &policy, previous, references)?
                }
            }
        };
        let Some((turn, note)) = turn else {
            return Ok(());
        };
        if let Err(error) = self
            .start_with_history(&session_id, &session, turn, note, history)
            .await
        {
            eprintln!("provider turn start failed for run {run_id}: {error}");
            // A failed start can leave the native thread gone, so the next one
            // asks the adapter to load it again.
            self.forget_loaded(&session_id, thread_id);
            // With the session gone its runs have already failed with it.
            let _ = self.try_tell(&session_id, Told::StartFailed(run_id.to_string(), error));
        }
        Ok(())
    }

    /// A run start on its last attempt fails the run instead of retrying for
    /// ever, as `failStartingRun`.
    fn give_up_start(
        &self,
        thread_id: &str,
        run_id: &str,
        will_retry: bool,
        started: Result<(), String>,
    ) -> Result<(), String> {
        match started {
            Err(error) if !will_retry => {
                eprintln!("last run start attempt failed for run {run_id}: {error}");
                self.fail_starting(
                    thread_id,
                    run_id,
                    &StartFailure {
                        signal: "provider-turn-start-failure",
                        title: "Turn failed to start",
                        class: "unknown",
                        message: "Ocean could not start this turn. Send the message again; \
                                  if it keeps failing, check the server logs.",
                        code: None,
                    },
                )
            }
            started => started,
        }
    }

    fn fail_starting(
        &self,
        thread_id: &str,
        run_id: &str,
        failure: &StartFailure<'_>,
    ) -> Result<(), String> {
        let reader = self.reader();
        let (plan, now) = {
            let mut host = lock(&self.host);
            let mut env = host.env();
            let plan = start_failure(&SqlState(&reader), thread_id, run_id, failure, &mut env)
                .map_err(|refusal| refusal.to_string())?;
            (plan, env.now_iso())
        };
        if plan.events.is_empty() {
            return Ok(());
        }
        let events = plan.events.clone();
        self.writer
            .write(plan, now)
            .map_err(|error| error.to_string())?;
        react(&self.writer, &reader, &events, &self.host).map_err(|error| error.to_string())
    }

    /// Opens the session of a provider thread, or finds it open, and attaches
    /// the thread to it.
    async fn open_session(
        self: &Arc<Self>,
        thread_id: &str,
        selection: &Value,
        provider_thread: &Value,
        stored_session: Option<&Value>,
        policy: &Value,
        suggests: bool,
    ) -> Result<Opening, String> {
        let instance_id = text(selection, "instanceId").to_string();
        let provider = self.provider(&instance_id)?;
        let session_id = text(provider_thread, "providerSessionId").to_string();
        // Stored under a blank id, one session would answer for every thread without one.
        if session_id.is_empty() {
            return Err("the thread's agent session has no id".into());
        }
        let mut open = json!({
            "threadId": thread_id,
            "providerSessionId": session_id,
            "modelSelection": selection,
            "runtimePolicy": policy,
            "initialTurnAllowsPromptSuggestions": suggests,
            "promptSuggestions": false,
            "backgroundCompaction": false,
        });
        if let Some(record) = stored_session {
            open["resumeFromSession"] = record.clone();
        }
        if let Some(native) = provider_thread["nativeThreadRef"]["nativeId"].as_str()
            && provider_thread["status"] != "error"
        {
            open["initialNativeThreadId"] = json!(native);
        }
        // A runtime of one thread keeps the directory it started in for its
        // later restarts, so a moved workspace needs a new one.
        if self.sessions.get(&session_id).is_some_and(|session| {
            let info = session.provider_session();
            info["capabilities"]["sessions"]["supportsMultipleProviderThreadsPerSession"] != true
                && info["cwd"] != policy["cwd"]
        }) {
            self.release(&session_id, None, None).await;
        }
        // An update replacing the program makes a launch wait for it.
        let _active = ActiveCall::enter(&self.active_calls, &self.work_notify);
        let turn = gate::enter(&instance_id).await;
        crate::provider_update::machine::wait_while_installing(provider.adapter.driver(), None)
            .await;
        let opened = self
            .sessions
            .open(provider.adapter.as_ref(), &open)
            .await
            .map_err(|error| error.to_string())?;
        let session = opened.session;
        if let Some(events) = opened.events {
            self.spawn_pump(&session_id, events);
        }
        drop(turn);
        // Settings can change while the program starts.
        if !Arc::ptr_eq(&provider, &self.provider(&instance_id)?) {
            self.release(&session_id, None, None).await;
            return Err("Provider configuration changed before session start.".to_string());
        }
        let threads = {
            let pumps = lock(&self.pumps);
            let pump = pumps
                .get(&session_id)
                .ok_or_else(|| "The provider session has ended.".to_string())?;
            Arc::clone(&pump.threads)
        };
        let attach = {
            let mut threads = lock(&threads);
            let attach = !threads.iter().any(|id| id == thread_id);
            if attach {
                threads.push(thread_id.to_string());
            }
            attach
        };
        if attach {
            let reader = self.reader();
            self.session_events(
                &reader,
                "provider-session.attached",
                std::slice::from_ref(&thread_id.to_string()),
                &session.provider_session(),
            )?;
        }
        Ok(Opening {
            session,
            session_id,
            attach,
        })
    }

    fn is_loaded(&self, session_id: &str, thread_id: &str, key: &str) -> bool {
        lock(&self.pumps)
            .get(session_id)
            .is_some_and(|pump| pump.loaded.get(thread_id).is_some_and(|held| held == key))
    }

    fn mark_loaded(&self, session_id: &str, thread_id: &str, key: String) {
        if let Some(pump) = lock(&self.pumps).get_mut(session_id) {
            pump.loaded.insert(thread_id.to_string(), key);
        }
    }

    fn forget_loaded(&self, session_id: &str, thread_id: &str) {
        if let Some(pump) = lock(&self.pumps).get_mut(session_id) {
            pump.loaded.remove(thread_id);
        }
    }

    /// Stops the turns earlier runs left running on this conversation.
    async fn stop_abandoned_turns(
        &self,
        thread_id: &str,
        run_id: &str,
        provider_thread: &Value,
    ) -> Result<(), String> {
        let events = {
            let reader = self.reader();
            let mut host = lock(&self.host);
            let mut env = host.env();
            abandoned_turns(&SqlState(&reader), thread_id, run_id, &mut env)
                .map_err(|error| error.to_string())?
        };
        let Some(turn) = events.last().map(|event| event.payload["id"].clone()) else {
            return Ok(());
        };
        // A session that is still open may still be working on it.
        if let Some(session) = self
            .sessions
            .get(text(provider_thread, "providerSessionId"))
        {
            session
                .interrupt_turn(&json!({
                    "providerThread": provider_thread,
                    "providerTurnId": turn,
                    "requestRuntimeRestart": true,
                }))
                .await
                .map_err(|error| error.to_string())?;
        }
        let now = time::format_iso_ms(lock(&self.host).now_ms);
        let reader = self.reader();
        let react_to = events.clone();
        self.writer
            .write(
                Plan {
                    events,
                    ..Plan::default()
                },
                now,
            )
            .map_err(|error| error.to_string())?;
        react(&self.writer, &reader, &react_to, &self.host).map_err(|error| error.to_string())
    }

    /// Hands the session's loop something, or gives it back if it has ended.
    fn try_tell(&self, session_id: &str, told: Told) -> Result<(), Told> {
        match lock(&self.pumps).get(session_id) {
            Some(pump) => pump.told.send(told).map_err(|unsent| unsent.0),
            None => Err(told),
        }
    }

    fn spawn_pump(self: &Arc<Self>, session_id: &str, events: mpsc::Receiver<SessionEvent>) {
        let (told, receiver) = mpsc::unbounded_channel();
        let threads = Arc::new(Mutex::new(Vec::new()));
        let generation = self
            .generations
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        lock(&self.pumps).insert(
            session_id.to_string(),
            Pump {
                generation,
                told,
                threads,
                loaded: HashMap::new(),
                last_detached: None,
            },
        );
        tokio::spawn(pump(
            Arc::downgrade(self),
            session_id.to_string(),
            generation,
            events,
            receiver,
        ));
    }

    /// Stores a provider's news about its session.
    fn session_updated(&self, session_id: &str, provider: &Value) {
        if text(provider, "type") != "provider_session.updated" {
            return;
        }
        let reader = self.reader();
        let threads = lock(&self.pumps)
            .get(session_id)
            .map(|pump| lock(&pump.threads).clone())
            .unwrap_or_default();
        if let Err(error) = self.session_events(
            &reader,
            "provider-session.updated",
            &threads,
            &provider["providerSession"],
        ) {
            eprintln!("storing a provider session update failed: {error}");
        }
    }

    /// Handles what the provider has said, in its order, except that news of
    /// the session is stored before a turn's end: Node's session manager writes
    /// it apart from the runs and gets there first.
    async fn handle_queued(
        &self,
        session_id: &str,
        consumers: &mut Vec<RunConsumer>,
        queued: &mut VecDeque<SessionEvent>,
    ) {
        while let Some(event) = queued.pop_front() {
            match event {
                SessionEvent::Provider(event) => {
                    // Live command output bypasses persistence so floods cannot delay domain events.
                    if event["type"] == "command_output.delta" {
                        if let (Some(thread_id), Some(item_id), Some(chunk)) = (
                            event["threadId"].as_str(),
                            event["itemId"].as_str(),
                            event["chunk"].as_str(),
                        ) {
                            let replace = event["replace"] == true;
                            self.command_outputs
                                .append(thread_id, item_id, chunk, replace);
                        }
                        continue;
                    }
                    if ends_a_turn(&event) {
                        let mut later = VecDeque::new();
                        for next in queued.drain(..) {
                            match next {
                                SessionEvent::Provider(news) if is_session_news(&news) => {
                                    self.session_updated(session_id, &news);
                                }
                                other => later.push_back(other),
                            }
                        }
                        *queued = later;
                    }
                    self.session_updated(session_id, &event);
                    if event["type"] == "prompt_suggestion.updated" {
                        self.suggested(&event);
                    }
                    if event["type"] == "turn_item.updated"
                        && event["turnItem"]["type"] == "command_execution"
                        && !crate::command_output::is_active_status(
                            event["turnItem"]["status"].as_str(),
                        )
                        && let (Some(thread_id), Some(item_id)) = (
                            event["turnItem"]["threadId"].as_str(),
                            event["turnItem"]["id"].as_str(),
                        )
                    {
                        self.command_outputs.finish(thread_id, item_id);
                    }
                    self.deliver_to(session_id, consumers, &event);
                }
                SessionEvent::Failed {
                    reason,
                    exit_status,
                } => {
                    eprintln!("provider session {session_id} failed: {reason}");
                    self.session_failed(session_id, consumers, exit_status.as_deref(), &reason)
                        .await;
                }
                SessionEvent::ContinuationRequested {
                    thread_id,
                    detail,
                    notification,
                } => {
                    if let Err(error) = self.continue_thread(&thread_id, detail, notification) {
                        eprintln!("could not continue a thread for its provider: {error}");
                    }
                }
            }
        }
    }

    /// One provider event, for every run of the session that it belongs to.
    fn deliver_to(&self, session_id: &str, consumers: &mut Vec<RunConsumer>, provider: &Value) {
        let reader = self.reader();
        let now = (self.clock)();
        let mut committed = Vec::new();
        let mut interrupts = Vec::new();
        for consumer in consumers.iter_mut() {
            let mut server = RunServer::new(&self.writer, &reader, &self.host);
            let result = consumer
                .deliver(&mut server, provider, now)
                .and_then(|due| {
                    if due {
                        consumer.finalize(&mut server)
                    } else {
                        Ok(())
                    }
                });
            if let Err(error) = result {
                eprintln!("run {}: {error}", consumer.run_id());
            }
            committed.append(&mut server.committed);
            interrupts.append(&mut server.interrupts);
        }
        self.settle_waiting(&reader);
        if let Err(error) = react(&self.writer, &reader, &committed, &self.host) {
            eprintln!("reaction failed: {error}");
        }
        self.end_restart_loads(&reader, &committed);
        drop(reader);
        let session = self.sessions.get(session_id);
        let pending = session
            .as_ref()
            .is_some_and(|session| session.has_pending_background_work());
        consumers.retain(|consumer| !consumer.done(pending));
        if let Some(session) = session {
            for (provider_thread, turn_id) in interrupts {
                let session = Arc::clone(&session);
                tokio::spawn(async move {
                    let input = json!({
                        "providerThread": provider_thread,
                        "providerTurnId": turn_id,
                    });
                    if let Err(error) = session.interrupt_turn(&input).await {
                        eprintln!("interrupting a late turn failed: {error}");
                    }
                });
            }
        }
        self.wake_worker();
    }

    /// Stores what a run held back until now.
    fn flush(&self, consumers: &mut [RunConsumer], woke_at: i64) {
        let reader = self.reader();
        let now = (self.clock)();
        let mut committed = Vec::new();
        for consumer in consumers.iter_mut() {
            if consumer.next_wake().is_none_or(|due| due > now) {
                continue;
            }
            let mut server = RunServer::new(&self.writer, &reader, &self.host);
            if let Err(error) = consumer.idle_flush(&mut server, woke_at, now) {
                eprintln!("run {}: {error}", consumer.run_id());
            }
            committed.append(&mut server.committed);
        }
        if let Err(error) = react(&self.writer, &reader, &committed, &self.host) {
            eprintln!("reaction failed: {error}");
        }
    }

    fn turn_target(&self, thread_id: &str, payload: &Value) -> Result<(Value, Value), String> {
        let reader = self.reader();
        let state = SqlState(&reader);
        let rows = |table: Table| state.rows(thread_id, table).map_err(|e| e.to_string());
        let provider_thread = by_id(rows(Table::ProviderThreads)?, &payload["providerThreadId"]);
        let turn = by_id(rows(Table::ProviderTurns)?, &payload["providerTurnId"]);
        match (provider_thread, turn) {
            (Some(provider_thread), Some(turn))
                if provider_thread["providerSessionId"] == payload["providerSessionId"]
                    && turn["providerThreadId"] == provider_thread["id"] =>
            {
                Ok((provider_thread, turn))
            }
            _ => Err("The recorded provider execution target is no longer valid.".to_string()),
        }
    }

    async fn interrupt(&self, effect: &Effect) -> Result<(), String> {
        let payload = &effect.payload;
        if set(payload, "subagent") {
            return self.stop_subagent(effect).await;
        }
        let (provider_thread, turn) = self.turn_target(&effect.thread_id, payload)?;
        let session_id = text(payload, "providerSessionId");
        let settle = json!({
            "type": "thread.background-work.settle",
            "commandId": format!("{}:background-work-settled", effect.effect_id),
            "threadId": effect.thread_id,
            "providerThreadId": payload["providerThreadId"],
            "providerTurnId": payload["providerTurnId"],
        });
        // A released session has no process to stop.
        if let Some(session) = self.sessions.get(session_id) {
            // Waits from before the interrupt: the turn can end while it is
            // sent, and the settle goes ahead of what the run's end starts.
            let waiting = (text(&turn, "status") == "running").then(|| {
                let (done, settled) = oneshot::channel();
                lock(&self.settling).push(Settle {
                    thread_id: effect.thread_id.clone(),
                    payload: payload.clone(),
                    command: settle.clone(),
                    done,
                });
                settled
            });
            if let Err(error) = session
                .interrupt_turn(&json!({
                    "providerThread": provider_thread,
                    "providerTurnId": turn["id"],
                    "requestRuntimeRestart": true,
                }))
                .await
            {
                lock(&self.settling).retain(|waiting| waiting.command != settle);
                return Err(error.to_string());
            }
            if let Some(mut settled) = waiting {
                // A turn that reports nothing more may have settled already.
                self.settle_waiting(&self.reader());
                match tokio::time::timeout(INTERRUPT_WAIT, &mut settled).await {
                    Ok(Ok(result)) => return result,
                    Ok(Err(_)) | Err(_) => {
                        lock(&self.settling).retain(|waiting| waiting.command != settle);
                    }
                }
            }
        }
        match self.dispatch(settle) {
            Ok(_) | Err(DispatchError::Rejected(_)) => Ok(()),
            Err(error) => Err(error.to_string()),
        }
    }

    /// Stops one native subagent, and ends its records once the provider says
    /// how it ended.
    async fn stop_subagent(&self, effect: &Effect) -> Result<(), String> {
        let payload = &effect.payload;
        let (provider_thread, _) = self.turn_target(&effect.thread_id, payload)?;
        let session_id = text(payload, "providerSessionId");
        let session = self
            .sessions
            .get(session_id)
            .ok_or("No live provider session can confirm this subagent's outcome.")?;
        let stopped = session
            .stop_subagent(&json!({
                "providerThread": provider_thread,
                "nativeTaskId": payload["subagent"]["nativeTaskId"],
                "requestedAt": effect.created_at,
            }))
            .await
            .map_err(|error| error.to_string())?;
        // Nothing to end: the task was resumed since the Stop was asked.
        let Some(outcome) = stopped else {
            return Ok(());
        };
        // What the program said about the task is stored first: the settle only
        // ends what that left running.
        let (caught_up, done) = oneshot::channel();
        if self.try_tell(session_id, Told::CatchUp(caught_up)).is_ok() {
            let _ = done.await;
        }
        match self.dispatch(json!({
            "type": "thread.background-work.settle",
            "commandId": format!("{}:background-work-settled", effect.effect_id),
            "threadId": effect.thread_id,
            "providerThreadId": payload["providerThreadId"],
            "providerTurnId": payload["providerTurnId"],
            "subagent": {
                "id": payload["subagent"]["id"],
                "stoppedAt": effect.created_at,
                "outcome": outcome,
            },
        })) {
            Ok(_) | Err(DispatchError::Rejected(_)) => Ok(()),
            Err(error) => Err(error.to_string()),
        }
    }

    /// Ends what a Stop was waiting on as soon as its turn and attempt are
    /// settled, ahead of what the run's end starts, as in Node.
    fn settle_waiting(&self, reader: &Connection) {
        let ready: Vec<Settle> = {
            let mut waiting = lock(&self.settling);
            let (ready, still): (Vec<_>, Vec<_>) = waiting.drain(..).partition(|settle| {
                !still_running(reader, &settle.thread_id, &settle.payload["providerTurnId"])
            });
            *waiting = still;
            ready
        };
        for settle in ready {
            let result = match dispatch(&self.writer, reader, settle.command, &self.host) {
                Ok(_) | Err(DispatchError::Rejected(_)) => Ok(()),
                Err(error) => Err(error.to_string()),
            };
            let _ = settle.done.send(result);
        }
    }

    async fn await_settled(&self, thread_id: &str, payload: &Value) {
        let deadline = tokio::time::Instant::now() + INTERRUPT_WAIT;
        while tokio::time::Instant::now() < deadline {
            let running = self
                .turn_target(thread_id, payload)
                .is_ok_and(|(_, turn)| text(&turn, "status") == "running");
            if !running {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Stops the turn being replaced, then starts the run that replaces it.
    async fn restart(self: &Arc<Self>, effect: &Effect, will_retry: bool) -> Result<(), String> {
        let payload = &effect.payload;
        let (provider_thread, turn) = self.turn_target(&effect.thread_id, payload)?;
        let session_id = text(payload, "providerSessionId");
        if let Some(session) = self.sessions.get(session_id) {
            session
                .interrupt_turn(&json!({
                    "providerThread": provider_thread,
                    "providerTurnId": turn["id"],
                }))
                .await
                .map_err(|error| error.to_string())?;
            self.await_settled(&effect.thread_id, payload).await;
            let running = self
                .turn_target(&effect.thread_id, payload)
                .is_ok_and(|(_, turn)| text(&turn, "status") == "running");
            if running {
                return Err(format!(
                    "Provider turn {} did not terminalize before restart.",
                    text(&turn, "id")
                ));
            }
        }
        if set(payload, "sessionTransition") {
            self.detach(effect).await;
        }
        let run_id = text(payload, "runId");
        let started = self.start_turn(&effect.thread_id, run_id, will_retry).await;
        self.give_up_start(&effect.thread_id, run_id, will_retry, started)
    }

    /// Tells a running turn's session about a changed model, if it can take it
    /// and the turn is still the one the change was made during.
    async fn apply_model(&self, effect: &Effect) -> Result<(), String> {
        let running = {
            let reader = self.reader();
            running_turn(&SqlState(&reader), &effect.thread_id).map_err(|e| e.to_string())?
        };
        let Some(provider_thread) = running else {
            return Ok(());
        };
        let session_id = text(&effect.payload, "providerSessionId");
        if provider_thread["id"] != effect.payload["providerThreadId"]
            || text(&provider_thread, "providerSessionId") != session_id
        {
            return Ok(());
        }
        let Some(session) = self.sessions.get(session_id) else {
            return Ok(());
        };
        session
            .apply_model_selection(&json!({
                "providerThread": provider_thread,
                "modelSelection": effect.payload["modelSelection"],
            }))
            .await
            .map_err(|error| error.to_string())
    }

    /// Gives a renamed thread's conversation its new name, if it is open.
    async fn rename(&self, effect: &Effect) -> Result<(), String> {
        let provider_thread = {
            let reader = self.reader();
            let state = SqlState(&reader);
            let Some(thread) = state.thread(&effect.thread_id).map_err(|e| e.to_string())? else {
                return Ok(());
            };
            let rows = state
                .rows(&effect.thread_id, Table::ProviderThreads)
                .map_err(|e| e.to_string())?;
            by_id(rows, &thread["activeProviderThreadId"])
        };
        let Some(provider_thread) = provider_thread else {
            return Ok(());
        };
        let Some(session) = self
            .sessions
            .get(text(&provider_thread, "providerSessionId"))
        else {
            return Ok(());
        };
        session
            .set_thread_title(&json!({
                "providerThread": provider_thread,
                "title": effect.payload["title"],
            }))
            .await
            .map_err(|error| error.to_string())
    }

    async fn steer(&self, effect: &Effect) -> Result<(), String> {
        let payload = &effect.payload;
        let (provider_thread, turn) = self.turn_target(&effect.thread_id, payload)?;
        let message = {
            let reader = self.reader();
            let state = SqlState(&reader);
            let messages = state
                .rows(&effect.thread_id, Table::Messages)
                .map_err(|e| e.to_string())?;
            by_id(messages, &payload["messageId"])
                .ok_or_else(|| "The steering message was not found.".to_string())?
        };
        if text(&turn, "status") != "running" {
            if text(&turn, "status") == "completed" {
                return self.follow_up(effect, &message, false);
            }
            return Err(
                "The provider turn ended before the steering message was delivered.".to_string(),
            );
        }
        let session = self
            .sessions
            .get(text(payload, "providerSessionId"))
            .ok_or_else(|| "Provider session is not active.".to_string())?;
        let body = (session.provider_session()["driver"] == "codex")
            .then(|| message_reference(&message, false))
            .flatten();
        let mut input = json!({
            "threadId": effect.thread_id,
            "providerThread": provider_thread,
            "providerTurnId": turn["id"],
            "message": {
                "messageId": message["id"],
                "text": with_sender_note(
                    &message,
                    body.as_deref().unwrap_or_else(|| text(&message, "text")),
                ),
                "attachments": message["attachments"],
                "createdBy": message["createdBy"],
                "creationSource": message["creationSource"],
            },
        });
        carry_sender(&message, &mut input["message"]);
        mcp_apps::add_app_context(&self.reader(), &effect.thread_id, &mut input);
        if set(payload, "modelSelection") {
            input["modelSelection"] = payload["modelSelection"].clone();
        }
        // A launch result the agent never reads is queued again.
        if ocean_orchestrator::is_launch_completion(&message) {
            input["requeuedIfUnread"] = json!(true);
        }
        match session.steer_turn(&input).await {
            Ok(()) => {
                // A wake steered into the turn is delivered once taken.
                if set(&message, "delegatedCompletion") {
                    let command = json!({
                        "type": "notification.delivery.accept",
                        "commandId": format!("command:mailbox-accepted:{}", effect.effect_id),
                        "threadId": effect.thread_id,
                        "messageId": message["id"],
                    });
                    self.dispatch(command).map_err(|error| error.to_string())?;
                }
                Ok(())
            }
            Err(LiveError::SteerDeclined) => self.follow_up(effect, &message, true),
            // The turn can complete while the steer is on its way.
            Err(_)
                if self
                    .turn_target(&effect.thread_id, payload)
                    .is_ok_and(|(_, turn)| text(&turn, "status") == "completed") =>
            {
                self.follow_up(effect, &message, false)
            }
            Err(error) => Err(error.to_string()),
        }
    }

    /// Queues a steer the running turn did not take, behind it, as Node's
    /// effect worker does.
    fn follow_up(&self, effect: &Effect, message: &Value, declined: bool) -> Result<(), String> {
        let run = {
            let reader = self.reader();
            let runs = SqlState(&reader)
                .rows(&effect.thread_id, Table::Runs)
                .map_err(|e| e.to_string())?;
            by_id(runs, &message["runId"])
                .ok_or_else(|| "The steering message was not found.".to_string())?
        };
        let mut command = json!({
            "type": "message.dispatch",
            "commandId": format!("command:steer-follow-up:{}", effect.effect_id),
            "threadId": effect.thread_id,
            "messageId": message["id"],
            "steerFollowUpOfRunId": run["id"],
            "text": message["text"],
            "attachments": message["attachments"],
            "dispatchMode": { "type": "queue_after_active" },
            "createdBy": message["createdBy"],
            "creationSource": message["creationSource"],
        });
        if let Some(after) = effect.payload.get("steerFollowUpAfterRunOrdinal") {
            command["steerFollowUpAfterRunOrdinal"] = after.clone();
        }
        for key in [
            "context",
            "linkedSender",
            "delegatedCompletion",
            "notification",
            "scheduledTaskId",
            "senderThreadId",
        ] {
            if let Some(value) = message.get(key).filter(|value| !value.is_null()) {
                command[key] = value.clone();
            }
        }
        if declined && set(&effect.payload, "modelSelection") {
            command["modelSelection"] = effect.payload["modelSelection"].clone();
        } else if set(message, "delegatedCompletion") {
            command["modelSelection"] = run["modelSelection"].clone();
        }
        match self.dispatch(command) {
            Ok(_) | Err(DispatchError::Rejected(_)) => Ok(()),
            Err(error) => Err(error.to_string()),
        }
    }

    async fn respond(&self, effect: &Effect) -> Result<(), String> {
        let payload = &effect.payload;
        let session = self
            .sessions
            .get(text(payload, "providerSessionId"))
            .ok_or_else(|| "Provider session is not active for this request.".to_string())?;
        session
            .respond_to_request(payload)
            .await
            .map_err(|error| error.to_string())
    }

    fn answer_not_delivered(&self, effect: &Effect) {
        let recorded = self.dispatch(json!({
            "type": "runtime-request.delivery.fail",
            "commandId": format!("{}:delivery-failed", effect.command_id),
            "threadId": effect.thread_id,
            "requestId": effect.payload["requestId"],
        }));
        if let Err(error) = recorded {
            eprintln!("recording an answer delivery failure failed: {error:?}");
        }
    }

    async fn checkpoint(&self, effect: &Effect) -> Result<(), String> {
        let thread_id = effect.thread_id.as_str();
        let run_id = text(&effect.payload, "runId").to_string();
        let (run, root_node, scope, baselines, side_chat, repo_targets) = {
            let reader = self.reader();
            let state = SqlState(&reader);
            let rows = |table: Table| state.rows(thread_id, table).map_err(|e| e.to_string());
            let run = by_id(rows(Table::Runs)?, &json!(run_id));
            let settled = |status: &str| {
                matches!(status, "completed" | "interrupted" | "cancelled" | "failed")
            };
            let incomplete =
                "The persisted checkpoint capture target is incomplete or was discarded.";
            // A checkpoint on a settled run means this effect already ran.
            if run.as_ref().is_some_and(|run| {
                (set(run, "checkpointId") && settled(text(run, "status")))
                    || text(run, "status") == "rolled_back"
            }) {
                return Ok(());
            }
            let root_node = match &run {
                Some(run) => by_id(rows(Table::Nodes)?, &run["rootNodeId"]),
                None => None,
            };
            let scope = by_id(rows(Table::CheckpointScopes)?, &effect.payload["scopeId"]);
            let (Some(run), Some(root_node), Some(scope)) = (run, root_node, scope) else {
                return Err(incomplete.to_string());
            };
            if !(text(&run, "status") == "waiting" || settled(text(&run, "status")))
                || root_node["checkpointScopeId"] != scope["id"]
            {
                return Err(incomplete.to_string());
            }
            // Snapshots a new baseline must not replace: ready ones, and ones
            // that are a run's only record.
            let baselines: Vec<i64> = rows(Table::Checkpoints)?
                .iter()
                .filter(|checkpoint| {
                    checkpoint["scopeId"] == scope["id"]
                        && match text(checkpoint, "status") {
                            "ready" => true,
                            "missing" | "error" => set(checkpoint, "runId"),
                            _ => false,
                        }
                })
                .filter_map(|checkpoint| checkpoint["ordinalWithinScope"].as_i64())
                .collect();
            let side_chat = state
                .thread(thread_id)
                .map_err(|e| e.to_string())?
                .is_some_and(|thread| thread["lineage"]["sideChat"] == true);
            let repo_targets: Vec<(Value, bool, bool)> = if side_chat {
                Vec::new()
            } else if let Some(thread) = state.thread(thread_id).map_err(|e| e.to_string())? {
                let project_id = text(&thread, "projectId");
                let worktree_path = thread["worktreePath"].as_str();
                let folders = crate::workspace_folders::for_thread_conn(&reader, worktree_path);
                let submodules = crate::workspace_folders::submodules_conn(
                    &reader,
                    project_id,
                    worktree_path,
                    &folders,
                );
                let existing_scopes = rows(Table::CheckpointScopes)?;
                let existing_checkpoints = rows(Table::Checkpoints)?;
                folders
                    .into_iter()
                    .chain(submodules)
                    .map(|folder| {
                        let prepared = snapshots::make_repository_scope(&scope, &folder);
                        let id = text(&prepared, "id");
                        let recorded = existing_scopes
                            .iter()
                            .find(|candidate| text(candidate, "id") == id);
                        let changed = recorded.is_none_or(|rec| {
                            rec["cwd"] != prepared["cwd"] || rec["label"] != prepared["label"]
                        });
                        let target = match recorded {
                            Some(rec) if changed => {
                                let mut updated = prepared.clone();
                                updated["runId"] = rec["runId"].clone();
                                updated["nodeId"] = rec["nodeId"].clone();
                                updated["createdAt"] = rec["createdAt"].clone();
                                updated
                            }
                            Some(rec) => rec.clone(),
                            None => prepared,
                        };
                        let baseline_recorded = existing_checkpoints.iter().any(|cp| {
                            cp["scopeId"] == target["id"]
                                && cp["ordinalWithinScope"].as_i64()
                                    == Some((run["ordinal"].as_i64().unwrap_or(1) - 1).max(0))
                                && matches!(text(cp, "status"), "ready" | "missing" | "error")
                        });
                        (target, changed, baseline_recorded)
                    })
                    .collect()
            } else {
                Vec::new()
            };
            (run, root_node, scope, baselines, side_chat, repo_targets)
        };
        let captured_at = time::format_iso_ms((self.clock)());
        let requested_at = text(&run, "requestedAt").to_string();
        let ordinal = run["ordinal"].as_i64().unwrap_or(1);
        let node_id = text(&root_node, "id").to_string();
        let run_instance_id = text(&run, "providerInstanceId").to_string();
        let work = {
            let (scope, run_id) = (scope.clone(), run_id.clone());
            let (node_id, requested_at, captured_at) =
                (node_id.clone(), requested_at.clone(), captured_at.clone());
            tokio::task::spawn_blocking(move || {
                let mut all_scopes: Vec<(&str, &str)> =
                    vec![(text(&scope, "id"), text(&scope, "cwd"))];
                for (target, _, _) in &repo_targets {
                    all_scopes.push((text(target, "id"), text(target, "cwd")));
                }
                let nested = if repo_targets.is_empty() {
                    Vec::new()
                } else {
                    snapshots::nested_scope_paths(&all_scopes)
                };
                let exclude_for = |id: &str| -> &[String] {
                    nested
                        .iter()
                        .find(|(scope_id, _)| scope_id == id)
                        .map_or(&[][..], |(_, paths)| paths.as_slice())
                };
                let previous = (ordinal - 1).max(0);
                let materialize = |ordinal| {
                    snapshots::Snapshot {
                        scope: &scope,
                        node_id: &node_id,
                        captured_at: &requested_at,
                        force_missing: side_chat,
                    }
                    .materialize(ordinal)
                };
                let mut materialized = Vec::new();
                if previous != 0 && !baselines.contains(&0) {
                    materialized.push(materialize(0));
                }
                if !baselines.contains(&previous) {
                    materialized.push(materialize(previous));
                }
                let checkpoint = snapshots::Snapshot {
                    scope: &scope,
                    node_id: &node_id,
                    captured_at: &captured_at,
                    force_missing: side_chat,
                }
                .after_run_with_excludes(
                    &run_id,
                    ordinal,
                    exclude_for(text(&scope, "id")),
                );
                let mut repo_captures: Vec<(Option<Value>, Option<Value>, Value)> = Vec::new();
                for (target, scope_changed, baseline_recorded) in repo_targets {
                    let excludes = exclude_for(text(&target, "id"));
                    let repo_checkpoint = snapshots::Snapshot {
                        scope: &target,
                        node_id: &node_id,
                        captured_at: &captured_at,
                        force_missing: false,
                    }
                    .after_run_with_excludes(&run_id, ordinal, excludes);
                    let repo_baseline = if baseline_recorded {
                        None
                    } else {
                        Some(
                            snapshots::Snapshot {
                                scope: &target,
                                node_id: &node_id,
                                captured_at: &requested_at,
                                force_missing: false,
                            }
                            .materialize(previous),
                        )
                    };
                    let has_files = repo_checkpoint["files"]
                        .as_array()
                        .is_some_and(|files| !files.is_empty());
                    let keep = repo_checkpoint["status"] != "ready"
                        || has_files
                        || repo_baseline
                            .as_ref()
                            .is_some_and(|base| base["status"] != "ready");
                    if keep {
                        repo_captures.push((
                            scope_changed.then_some(target),
                            repo_baseline,
                            repo_checkpoint,
                        ));
                    }
                }
                (materialized, checkpoint, repo_captures)
            })
            .await
            .map_err(|error| error.to_string())?
        };
        let (materialized, checkpoint, repo_captures) = work;
        let reader = self.reader();
        let mut plan = {
            let mut host = lock(&self.host);
            let mut env = host.env();
            let captured = Captured {
                thread_id,
                run_id: &run_id,
                materialized: &materialized,
                checkpoint: &checkpoint,
                captured_at: &captured_at,
            };
            let mut plan =
                capture(&SqlState(&reader), &captured, &mut env).map_err(|e| e.to_string())?;
            if !plan.events.is_empty() && !repo_captures.is_empty() {
                let driver = plan.events.iter().find_map(|event| event.driver.clone());
                let mut repo_events = Vec::new();
                for (new_scope, baseline, repo_checkpoint) in repo_captures {
                    if let Some(scope_payload) = new_scope {
                        let mut event =
                            env.event("checkpoint-scope.created", thread_id, scope_payload);
                        event.run_id = Some(run_id.clone());
                        event.node_id = Some(node_id.clone());
                        event.provider_instance_id = Some(run_instance_id.clone());
                        repo_events.push(event);
                    }
                    if let Some(base_payload) = baseline {
                        let mut event = env.event("checkpoint.captured", thread_id, base_payload);
                        event.node_id = Some(node_id.clone());
                        event.driver = driver.clone();
                        event.provider_instance_id = Some(run_instance_id.clone());
                        repo_events.push(event);
                    }
                    let mut event = env.event("checkpoint.captured", thread_id, repo_checkpoint);
                    event.run_id = Some(run_id.clone());
                    event.node_id = Some(node_id.clone());
                    event.driver = driver.clone();
                    event.provider_instance_id = Some(run_instance_id.clone());
                    repo_events.push(event);
                }
                for event in &mut repo_events {
                    event.occurred_at.clone_from(&captured_at);
                }
                repo_events.extend(plan.events);
                plan.events = repo_events;
            }
            plan
        };
        if plan.events.is_empty() {
            return Ok(());
        }
        let events = plan.events.clone();
        let command_id = capture_command_id(&run_id);
        let commit = CommitCommandPlan {
            command_id: command_id.clone(),
            thread_id: thread_id.to_string(),
            command_type: "checkpoint.capture".to_string(),
            accepted_at: events[0].occurred_at.clone(),
            events: std::mem::take(&mut plan.events),
            effects: plan.effects,
            cancel_unsettled_effects: None,
            keep_stored_context_usage: false,
            fault_point: None,
        };
        self.writer
            .execute_command(command_id, move |_| Ok(commit))
            .map_err(|error| error.to_string())?;
        react(&self.writer, &reader, &events, &self.host).map_err(|e| e.to_string())
    }

    fn continue_run(&self, effect: &Effect) -> Result<(), String> {
        let command = {
            let reader = self.reader();
            let mut host = lock(&self.host);
            let env = host.env();
            restart_continuation(
                &SqlState(&reader),
                &Continuation {
                    thread_id: &effect.thread_id,
                    source_run_id: text(&effect.payload, "sourceRunId"),
                    process_loss_count: effect.payload["processLossCount"].as_i64(),
                    provider_exit: text(&effect.payload, "cause") == "provider_exit",
                    enabled: true,
                },
                &env,
            )
            .map_err(|e| e.to_string())?
        };
        match command.map(|command| self.dispatch(command)) {
            None | Some(Ok(_) | Err(DispatchError::Rejected(_) | DispatchError::Unrecorded(_))) => {
            }
            Some(Err(error)) => return Err(error.to_string()),
        }
        send_owed_wakes(&self.writer, &self.reader(), &effect.thread_id, &self.host)
            .map_err(|error| error.to_string())
    }

    async fn detach(&self, effect: &Effect) {
        let session_id = text(&effect.payload, "providerSessionId");
        self.detach_thread(session_id, &effect.thread_id).await;
    }

    /// A thread lets go of a provider session, which ends once no thread holds
    /// it.
    async fn detach_thread(&self, session_id: &str, thread_id: &str) {
        let attached = {
            let mut pumps = lock(&self.pumps);
            let Some(pump) = pumps.get_mut(session_id) else {
                return;
            };
            let unused = {
                let mut threads = lock(&pump.threads);
                let before = threads.len();
                threads.retain(|id| *id != thread_id);
                (before != threads.len()).then(|| threads.is_empty())
            };
            if unused.is_some() {
                pump.last_detached = Some(thread_id.to_string());
                pump.loaded.remove(thread_id);
            }
            unused
        };
        let Some(unused) = attached else {
            return;
        };
        let (done, ended) = oneshot::channel();
        if self
            .try_tell(session_id, Told::Detached(thread_id.to_string(), done))
            .is_ok()
        {
            let _ = ended.await;
        }
        let Some(session) = self.sessions.get(session_id) else {
            return;
        };
        // A provider that shares a process between threads keeps it until idle.
        let shared = session.provider_session()["capabilities"]["sessions"]["supportsMultipleProviderThreadsPerSession"]
            == true;
        if !shared {
            if unused {
                // The status still needs a thread to be stored through.
                self.release(session_id, Some(thread_id), None).await;
            }
            return;
        }
        // The process lets go of the thread's conversations.
        let provider_threads = {
            let reader = self.reader();
            SqlState(&reader)
                .rows(thread_id, Table::ProviderThreads)
                .unwrap_or_default()
        };
        for provider_thread in provider_threads {
            if text(&provider_thread, "providerSessionId") != session_id
                || provider_thread["nativeThreadRef"].is_null()
            {
                continue;
            }
            let input = json!({ "providerThread": provider_thread, "archive": false });
            match tokio::time::timeout(UNLOAD_WAIT, session.unload_thread(&input)).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => eprintln!("unloading a detached thread failed: {error}"),
                Err(_) => eprintln!("unloading a detached thread timed out"),
            }
        }
    }

    /// The provider's process ended under its session: the session and every
    /// run it was serving fail.
    async fn session_failed(
        &self,
        session_id: &str,
        consumers: &mut Vec<RunConsumer>,
        exit_status: Option<&str>,
        output: &str,
    ) {
        let message = stream_failure(exit_status, output);
        self.release(session_id, None, Some(&message)).await;
        self.fail_runs(consumers, &message);
    }

    /// Ends a session whose instance is gone or whose sign-in changed, and the
    /// runs it was serving.
    async fn retire_session(
        &self,
        session_id: &str,
        consumers: &mut Vec<RunConsumer>,
        reason: Option<String>,
    ) {
        // Node's manual shutdown cancels what was asked; a sign-in change is one.
        let unanswered = if reason.is_some() {
            "cancelled"
        } else {
            "expired"
        };
        self.release_as(session_id, None, None, unanswered).await;
        // Node keeps the reason as the failure's cause; the chat shows only that
        // the event stream closed.
        self.fail_runs(consumers, &stream_failure(None, ""));
    }

    /// Fails runs no provider process will report the end of.
    fn fail_runs(&self, consumers: &mut Vec<RunConsumer>, message: &str) {
        self.end_runs(consumers, |run, server| run.stream_failed(server, message));
    }

    /// Ends the runs of a thread that let go of its session.
    fn detached_runs(&self, consumers: &mut Vec<RunConsumer>, thread_id: &str) {
        let (mut gone, kept): (Vec<_>, Vec<_>) = std::mem::take(consumers)
            .into_iter()
            .partition(|run| run.thread_id() == thread_id);
        *consumers = kept;
        let message = stream_failure(None, "");
        self.end_runs(&mut gone, |run, server| run.detached(server, &message));
    }

    fn fail_start(&self, consumers: &mut Vec<RunConsumer>, run_id: &str, message: &str) {
        let (mut failed, kept): (Vec<_>, Vec<_>) = std::mem::take(consumers)
            .into_iter()
            .partition(|run| run.run_id() == run_id);
        *consumers = kept;
        self.end_runs(&mut failed, |run, server| run.start_failed(server, message));
    }

    fn end_runs(
        &self,
        consumers: &mut Vec<RunConsumer>,
        end: impl Fn(&mut RunConsumer, &mut RunServer<'_>) -> Result<(), ocean_orchestrator::Refusal>,
    ) {
        let reader = self.reader();
        let mut committed = Vec::new();
        for consumer in consumers.iter_mut() {
            let mut server = RunServer::new(&self.writer, &reader, &self.host);
            if let Err(error) = end(consumer, &mut server) {
                eprintln!("run {}: {error}", consumer.run_id());
            }
            committed.append(&mut server.committed);
        }
        consumers.clear();
        self.settle_waiting(&reader);
        if let Err(error) = react(&self.writer, &reader, &committed, &self.host) {
            eprintln!("reaction failed: {error}");
        }
        drop(reader);
        self.wake_worker();
    }

    /// Ends a session and records that it stopped, or why it failed.
    async fn release(&self, session_id: &str, detached: Option<&str>, failure: Option<&str>) {
        self.release_as(session_id, detached, failure, "expired")
            .await;
    }

    /// `unanswered` is what a request only this process could hear becomes.
    async fn release_as(
        &self,
        session_id: &str,
        detached: Option<&str>,
        failure: Option<&str>,
        unanswered: &str,
    ) {
        let Some(pump) = lock(&self.pumps).remove(session_id) else {
            return;
        };
        let Some(session) = self.sessions.get(session_id) else {
            return;
        };
        let mut record = session.provider_session();
        self.sessions.release(session_id).await;
        let attached = lock(&pump.threads).clone();
        let detached = detached
            .map(str::to_string)
            .or_else(|| pump.last_detached.clone().filter(|_| attached.is_empty()));
        let threads = match &detached {
            Some(thread) => vec![thread.clone()],
            None => attached,
        };
        let reader = self.reader();
        let now = time::format_iso_ms(lock(&self.host).now_ms);
        if let Some(fields) = record.as_object_mut() {
            fields.remove("startupPhase");
            fields.remove("startupPhaseThreadId");
            if fields.contains_key("extensionStatuses") {
                fields.insert("extensionStatuses".to_string(), json!([]));
            }
        }
        record["status"] = json!(if failure.is_some() {
            "error"
        } else {
            "stopped"
        });
        record["updatedAt"] = json!(now);
        record["lastError"] = json!(failure);
        let mut stored =
            self.session_events(&reader, "provider-session.updated", &threads, &record);
        if let (Ok(()), Some(thread)) = (&stored, &detached) {
            let mut gone = event(
                thread,
                "provider-session.detached",
                &now,
                json!({ "providerSessionId": session_id, "detachedAt": now }),
            );
            gone.driver = record["driver"].as_str().map(str::to_string);
            gone.provider_instance_id = record["providerInstanceId"].as_str().map(str::to_string);
            stored = self.write_events(&reader, vec![gone]);
        }
        if stored.is_ok() {
            let failed = failure.is_some();
            stored = self.expire_requests(&reader, session_id, &threads, failed, unanswered);
        }
        if let Err(error) = stored {
            eprintln!("recording a released session failed: {error}");
        }
    }

    /// Questions and approvals only the released process could have heard.
    fn expire_requests(
        &self,
        reader: &Connection,
        session_id: &str,
        threads: &[String],
        failed: bool,
        unanswered: &str,
    ) -> Result<(), String> {
        let state = SqlState(reader);
        let now = time::format_iso_ms(lock(&self.host).now_ms);
        let reason = if failed {
            "Provider session failed before this runtime request was resolved."
        } else {
            "Provider session was closed before this runtime request was resolved."
        };
        let ended = if failed { "failed" } else { "cancelled" };
        let mut events = Vec::new();
        for thread_id in threads {
            let rows = |table: Table| state.rows(thread_id, table).map_err(|e| e.to_string());
            let requests = rows(Table::RuntimeRequests)?;
            let pending = requests.iter().filter(|request| {
                text(request, "status") == "pending"
                    && text(&request["responseCapability"], "type") == "live"
                    && text(&request["responseCapability"], "providerSessionId") == session_id
            });
            for request in pending {
                let mut answered = request.clone();
                answered["status"] = json!(unanswered);
                answered["responseCapability"] =
                    json!({ "type": "not_resumable", "reason": reason });
                answered["resolvedAt"] = json!(now);
                events.push(event(thread_id, "runtime-request.updated", &now, answered));
                if let Some(mut node) = by_id(rows(Table::Nodes)?, &request["nodeId"]) {
                    node["status"] = json!(ended);
                    node["completedAt"] = json!(now);
                    events.push(event(thread_id, "node.updated", &now, node));
                }
                let asked = rows(Table::TurnItems)?.into_iter().find(|item| {
                    matches!(
                        text(item, "type"),
                        "approval_request" | "user_input_request"
                    ) && item["requestId"] == request["id"]
                });
                if let Some(mut item) = asked {
                    item["status"] = json!(ended);
                    item["completedAt"] = json!(now);
                    item["updatedAt"] = json!(now);
                    events.push(event(thread_id, "turn-item.updated", &now, item));
                }
            }
        }
        self.write_events(reader, events)
    }

    /// Releases the sessions nothing has happened in for a while.
    async fn release_idle(&self) {
        for session_id in self.sessions.idle_sessions() {
            self.release(&session_id, None, None).await;
        }
    }
}

/// Node's banner for a provider event stream that closed on its own. The
/// program's output only picks the advice; it is never shown.
fn stream_failure(exit_status: Option<&str>, output: &str) -> String {
    const CLOSED: &str = "The provider event stream closed unexpectedly";
    let Some(status) = exit_status else {
        return format!(
            "{CLOSED}. Retry the turn; if it keeps failing, check the provider and server logs."
        );
    };
    let advice = if output.contains("Operation not permitted") || output.contains("EPERM") {
        "It was denied access to a file or folder (EPERM). On macOS, allow Ocean under System Settings > Privacy & Security > Files and Folders, or move the project out of Desktop, Documents, or Downloads, then retry the turn."
    } else {
        "Check the server logs for the provider's output, then retry the turn."
    };
    format!("{CLOSED}: the provider process exited{status}. {advice}")
}

/// The run's message, and what the server says ahead of it.
/// Whether the run continues another with no new message, and, where the
/// provider never took that one's message, the message to send instead.
fn resumption(state: &SqlState<'_>, thread_id: &str, run: &Value) -> Result<Resumption, String> {
    let rows = |table: Table| state.rows(thread_id, table).map_err(|e| e.to_string());
    if !set(run, "manualContinuationOfRunId") {
        return Ok(Resumption::None);
    }
    let attempts = rows(Table::Attempts)?;
    let steered = by_id(attempts.clone(), &run["activeAttemptId"])
        .is_some_and(|attempt| attempt["reason"] == "steering_restart");
    if steered {
        return Ok(Resumption::None);
    }
    let runs = rows(Table::Runs)?;
    let turns = rows(Table::ProviderTurns)?;
    let Some(source) = unsent_resume_source(run, &runs, &attempts, &turns) else {
        return Ok(Resumption::Native);
    };
    Ok(
        match by_id(rows(Table::Messages)?, &source["userMessageId"]) {
            Some(message) => Resumption::Unsent(message),
            None => Resumption::Native,
        },
    )
}

enum Resumption {
    None,
    /// The provider picks the turn up where it stopped.
    Native,
    Unsent(Value),
}

/// Node's `canSuggestPrompt` for the run a session opens for.
fn allows_suggestions(
    state: &SqlState<'_>,
    thread_id: &str,
    thread: &Value,
    run: &Value,
) -> Result<bool, String> {
    let messages = state
        .rows(thread_id, Table::Messages)
        .map_err(|e| e.to_string())?;
    let Some(message) = by_id(messages, &run["userMessageId"]) else {
        return Ok(false);
    };
    let resume = !matches!(resumption(state, thread_id, run)?, Resumption::None);
    let mut turn = json!({ "appThread": thread, "message": message, "resume": resume });
    if let Some(source) = run.get("restartContinuationOfRunId") {
        turn["restartContinuationOfRunId"] = source.clone();
    }
    Ok(ocean_providers::can_suggest(&turn))
}

/// The message whose words go to the provider, with what the server adds.
fn prompt_of(
    state: &SqlState<'_>,
    thread_id: &str,
    run_id: &str,
) -> Result<Option<(Value, Option<String>)>, String> {
    let rows = |table: Table| state.rows(thread_id, table).map_err(|e| e.to_string());
    let Some(run) = by_id(rows(Table::Runs)?, &json!(run_id)) else {
        return Ok(None);
    };
    let Some(mut message) = by_id(rows(Table::Messages)?, &run["userMessageId"]) else {
        return Ok(None);
    };
    if let Resumption::Unsent(unsent) = resumption(state, thread_id, &run)? {
        message = unsent;
    }
    let note = failure_note(state, thread_id, run_id).map_err(|error| error.to_string())?;
    // A command goes to the provider as it was typed.
    let note = note.filter(|_| !message["text"].as_str().is_some_and(is_slash_command));
    let note = note.map(str::to_string);
    Ok(Some((message, note)))
}

fn run_selection(state: &SqlState<'_>, thread_id: &str, run_id: &str) -> Result<Value, String> {
    let runs = state
        .rows(thread_id, Table::Runs)
        .map_err(|e| e.to_string())?;
    Ok(by_id(runs, &json!(run_id))
        .map(|run| run["modelSelection"].clone())
        .unwrap_or_default())
}

/// `ProviderAdapterTurnInput` for the run as its start stored it, with the
/// user's own text, and what the server adds to it. `thread` is as the start
/// read it: a rename since then reaches the provider on its own.
fn turn_input(
    reader: &Connection,
    thread: &Value,
    run_id: &str,
    policy: &Value,
    previous_native: Option<&str>,
    references: bool,
) -> Result<Option<(Value, Option<String>)>, String> {
    let state = SqlState(reader);
    let thread_id = text(thread, "id");
    let rows = |table: Table| state.rows(thread_id, table).map_err(|e| e.to_string());
    let runs = rows(Table::Runs)?;
    let Some(run) = runs.iter().find(|run| text(run, "id") == run_id).cloned() else {
        return Ok(None);
    };
    // A Stop accepted while the session opened leaves nothing to prompt.
    if text(&run, "status") != "running" {
        return Ok(None);
    }
    let attempts = rows(Table::Attempts)?;
    let attempt_id = text(&run, "activeAttemptId").to_string();
    let provider_thread = by_id(rows(Table::ProviderThreads)?, &run["providerThreadId"])
        .ok_or_else(|| "The provider thread was not stored.".to_string())?;
    let (said, note) = prompt_of(&state, thread_id, run_id)?
        .ok_or_else(|| "The turn's message was not found.".to_string())?;
    let message = by_id(rows(Table::Messages)?, &run["userMessageId"])
        .ok_or_else(|| "The turn's message was not found.".to_string())?;
    let turns: Vec<Value> = rows(Table::ProviderTurns)?
        .into_iter()
        .filter(|turn| turn["providerThreadId"] == provider_thread["id"])
        .collect();
    // Turns an earlier attempt started but never stored still take a number.
    let run_ordinal = |attempt: &Value| {
        runs.iter()
            .find(|run| run["id"] == attempt["runId"])
            .and_then(|run| run["ordinal"].as_i64())
            .unwrap_or(0)
    };
    let mut started: Vec<&Value> = attempts
        .iter()
        .filter(|attempt| {
            attempt["providerThreadId"] == provider_thread["id"]
                && text(attempt, "id") != attempt_id
                && set(attempt, "startedAt")
        })
        .collect();
    started.sort_by_key(|attempt| (run_ordinal(attempt), attempt["attemptOrdinal"].as_i64()));
    let stored = started.iter().rposition(|attempt| {
        turns
            .iter()
            .any(|turn| turn["runAttemptId"] == attempt["id"])
    });
    let unstored = started.len() as i64 - 1 - stored.map_or(-1, |index| index as i64);
    let last = turns
        .iter()
        .filter_map(|turn| turn["ordinal"].as_i64())
        .max()
        .unwrap_or(0)
        .max(0);
    let accepted: Vec<&Value> = attempts
        .iter()
        .filter(|attempt| {
            attempt["providerThreadId"] == provider_thread["id"]
                && turns.iter().any(|turn| {
                    turn["runAttemptId"] == attempt["id"] && turn["promptDropped"] != json!(true)
                })
        })
        .collect();
    let native = provider_thread["nativeThreadRef"]["nativeId"].as_str();
    let has_turns = accepted
        .iter()
        .any(|attempt| native.is_some() && attempt["nativeThreadId"].as_str() == native)
        || (!accepted.is_empty()
            && native == previous_native
            && !accepted
                .iter()
                .any(|attempt| set(attempt, "nativeThreadId")));
    // The message that opens a thread is its task and is sent whole.
    let follow_up = runs
        .iter()
        .find(|source| source["id"] == run["restartContinuationOfRunId"])
        .unwrap_or(&run);
    let opens_thread = follow_up["ordinal"] == 1
        && !attempts.iter().any(|attempt| {
            attempt["runId"] == follow_up["id"] && attempt["reason"] == "steering_restart"
        });
    let body = references
        .then(|| message_reference(&said, opens_thread))
        .flatten();
    let prompt = json!(with_sender_note(
        &said,
        body.as_deref().unwrap_or_else(|| text(&said, "text")),
    ));
    let mut input = json!({
        "nativeThreadHasTurns": has_turns,
        "appThread": thread,
        "threadId": thread_id,
        "runId": run_id,
        "runOrdinal": run["ordinal"],
        "providerTurnOrdinal": last + 1 + unstored,
        "attemptId": attempt_id,
        "rootNodeId": run["rootNodeId"],
        "providerThread": provider_thread,
        "message": {
            "messageId": message["id"],
            "text": prompt,
            "attachments": said["attachments"],
            "createdBy": message["createdBy"],
            "creationSource": message["creationSource"],
        },
        "modelSelection": run["modelSelection"],
        "runtimePolicy": policy,
    });
    mcp_apps::add_app_context(reader, thread_id, &mut input);
    carry_sender(&message, &mut input["message"]);
    if matches!(resumption(&state, thread_id, &run)?, Resumption::Native) {
        input["resume"] = json!(true);
        input["message"] = json!({
            "messageId": message["id"],
            "text": "",
            "attachments": [],
            "createdBy": "user",
            "creationSource": "server",
        });
    }
    if let Some(source) = run.get("restartContinuationOfRunId") {
        input["restartContinuationOfRunId"] = source.clone();
    }
    Ok(Some((input, note)))
}

fn is_session_news(event: &Value) -> bool {
    text(event, "type") == "provider_session.updated"
}

fn restore_on_drop(consumers: &mut [RunConsumer], run_id: &str, handoffs: Vec<Value>) {
    if let Some(consumer) = consumers.iter_mut().find(|run| run.run_id() == run_id) {
        consumer.restore_on_drop(handoffs);
    }
}

fn is_startup_news(event: &Value) -> bool {
    is_session_news(event) && set(&event["providerSession"], "startupPhase")
}

/// The provider turn's last news, or the event that finalises its run.
fn ends_a_turn(event: &Value) -> bool {
    text(event, "type") == "turn.terminal"
        || text(event, "type") == "provider_turn.updated"
            && matches!(
                text(&event["providerTurn"], "status"),
                "completed" | "failed" | "interrupted" | "cancelled"
            )
}

/// Who sent a message, for the adapter, when not the person in the chat.
fn carry_sender(message: &Value, input: &mut Value) {
    for field in ["scheduledTaskId", "senderThreadId"] {
        if set(message, field) {
            input[field] = message[field].clone();
        }
    }
}

/// `providerThreadLoadKey`: the native thread, what it was loaded with, and
/// the policy, which holds the environment.
fn load_key(
    session: &Arc<dyn LiveSession>,
    provider_thread: &Value,
    selection: &Value,
    policy: &Value,
) -> String {
    let native = &provider_thread["nativeThreadRef"];
    let thread = if native.is_null() {
        provider_thread["id"].clone()
    } else {
        json!([native["driver"], native["nativeId"]])
    };
    json!([thread, session.thread_load_selection(selection), policy]).to_string()
}

/// Whether a provider turn, or the attempt it serves, has not settled.
fn still_running(reader: &Connection, thread_id: &str, turn_id: &Value) -> bool {
    let state = SqlState(reader);
    let rows = |table: Table| state.rows(thread_id, table).unwrap_or_default();
    let Some(turn) = by_id(rows(Table::ProviderTurns), turn_id) else {
        return false;
    };
    text(&turn, "status") == "running"
        || by_id(rows(Table::Attempts), &turn["runAttemptId"])
            .is_some_and(|attempt| matches!(text(&attempt, "status"), "pending" | "running"))
}

/// A command goes to the provider as it was typed.
fn is_slash_command(said: &str) -> bool {
    said.trim_start()
        .strip_prefix('/')
        .and_then(|rest| rest.split(char::is_whitespace).next())
        .is_some_and(|name| !name.is_empty() && !name.contains('/'))
}

/// Reads one session's events for as long as the engine and the session live.
async fn pump(
    inner: Weak<Inner>,
    session_id: String,
    generation: u64,
    mut events: mpsc::Receiver<SessionEvent>,
    mut told: mpsc::UnboundedReceiver<Told>,
) {
    let mut consumers: Vec<RunConsumer> = Vec::new();
    // Events taken from the channel and not yet handled.
    let mut queued: VecDeque<SessionEvent> = VecDeque::new();
    let mut held: Option<oneshot::Receiver<()>> = None;
    loop {
        let wake = consumers.iter().filter_map(RunConsumer::next_wake).min();
        let Some(engine) = inner.upgrade() else {
            return;
        };
        let delay = wake
            .map(|due| Duration::from_millis(u64::try_from(due - (engine.clock)()).unwrap_or(0)));
        drop(engine);
        let flush = async {
            match delay {
                Some(delay) => tokio::time::sleep(delay).await,
                None => std::future::pending().await,
            }
        };
        let released = async {
            match &mut held {
                Some(release) => {
                    let _ = release.await;
                }
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            // A run must be followed before the events of its turn are read.
            Some(message) = told.recv() => {
                let Some(engine) = inner.upgrade() else {
                    return;
                };
                match message {
                    Told::Follow(run) => consumers.push(*run),
                    Told::StartFailed(run_id, message) => {
                        engine.fail_start(&mut consumers, &run_id, &message);
                    }
                    Told::Restorable(run_id, handoffs) => {
                        restore_on_drop(&mut consumers, &run_id, handoffs);
                    }
                    Told::Retire(done, reason) => {
                        engine.retire_session(&session_id, &mut consumers, reason).await;
                        let _ = done.send(());
                        break;
                    }
                    Told::Hold(release) => held = Some(release),
                    Told::Detached(thread_id, done) => {
                        while let Ok(next) = events.try_recv() {
                            queued.push_back(next);
                        }
                        engine
                            .handle_queued(&session_id, &mut consumers, &mut queued)
                            .await;
                        engine.detached_runs(&mut consumers, &thread_id);
                        let _ = done.send(());
                    }
                    Told::Step(done) => {
                        while let Ok(next) = events.try_recv() {
                            queued.push_back(next);
                        }
                        let mut one: VecDeque<SessionEvent> = queued.pop_front().into_iter().collect();
                        engine
                            .handle_queued(&session_id, &mut consumers, &mut one)
                            .await;
                        let _ = done.send(());
                    }
                    Told::CatchUp(done) => {
                        while let Ok(next) = events.try_recv() {
                            queued.push_back(next);
                        }
                        engine
                            .handle_queued(&session_id, &mut consumers, &mut queued)
                            .await;
                        let _ = done.send(());
                    }
                }
            }
            event = events.recv() => {
                let Some(engine) = inner.upgrade() else {
                    return;
                };
                let Some(event) = event else {
                    break;
                };
                queued.push_back(event);
                while let Ok(next) = events.try_recv() {
                    queued.push_back(next);
                }
                // A run followed meanwhile must see the events of its turn.
                while let Ok(message) = told.try_recv() {
                    match message {
                        Told::Follow(run) => consumers.push(*run),
                        Told::StartFailed(run_id, message) => {
                            engine.fail_start(&mut consumers, &run_id, &message);
                        }
                        Told::Restorable(run_id, handoffs) => {
                            restore_on_drop(&mut consumers, &run_id, handoffs);
                        }
                        Told::Retire(done, reason) => {
                            engine.retire_session(&session_id, &mut consumers, reason).await;
                            let _ = done.send(());
                            return;
                        }
                        Told::Hold(release) => held = Some(release),
                        Told::Detached(thread_id, done) => {
                            engine
                                .handle_queued(&session_id, &mut consumers, &mut queued)
                                .await;
                            engine.detached_runs(&mut consumers, &thread_id);
                            let _ = done.send(());
                        }
                        Told::Step(done) => {
                            let mut one: VecDeque<SessionEvent> =
                                queued.pop_front().into_iter().collect();
                            engine
                                .handle_queued(&session_id, &mut consumers, &mut one)
                                .await;
                            let _ = done.send(());
                        }
                        Told::CatchUp(done) => {
                            engine
                                .handle_queued(&session_id, &mut consumers, &mut queued)
                                .await;
                            let _ = done.send(());
                        }
                    }
                }
                if held.is_some() {
                    // Node stores what a start is still doing while it waits
                    // for the provider to take the turn.
                    let mut waiting = VecDeque::new();
                    for next in queued.drain(..) {
                        match next {
                            SessionEvent::Provider(news) if is_startup_news(&news) => {
                                engine.session_updated(&session_id, &news);
                            }
                            other => waiting.push_back(other),
                        }
                    }
                    queued = waiting;
                } else {
                    engine
                        .handle_queued(&session_id, &mut consumers, &mut queued)
                        .await;
                }
            }
            () = released => {
                held = None;
                let Some(engine) = inner.upgrade() else {
                    return;
                };
                engine
                    .handle_queued(&session_id, &mut consumers, &mut queued)
                    .await;
            }
            () = flush => {
                if let (Some(engine), Some(wake)) = (inner.upgrade(), wake) {
                    engine.flush(&mut consumers, wake);
                }
            }
        }
    }
    if let Some(engine) = inner.upgrade() {
        let mut pumps = lock(&engine.pumps);
        if pumps
            .get(&session_id)
            .is_some_and(|pump| pump.generation == generation)
        {
            pumps.remove(&session_id);
        }
    }
}

/// Runs the effects the engine supports.
#[derive(Clone)]
pub struct Effects(Weak<Inner>);

impl Executor for Effects {
    fn unsupported(&self, effect_type: &str) -> Option<&'static str> {
        match effect_type {
            "provider-turn.start"
            | "provider-turn.interrupt"
            | "provider-turn.steer"
            | "provider-turn.restart"
            | "provider-session.apply-thread-title"
            | "provider-session.apply-model-selection"
            | "runtime-request.respond"
            | "checkpoint.capture"
            | "provider-runtime.continue"
            | "provider-session.detach"
            | "provider-thread.rollback"
            | "thread-title.generate"
            | "scheduled-tasks.cleanup"
            | "delegated-tasks.stop"
            | "terminal.cleanup"
            | "preview.cleanup"
            | "attachment.cleanup"
            | "thread-content.purge" => None,
            _ => Some("this server does not run it yet"),
        }
    }

    fn execute(&self, effect: Effect, will_retry: bool) -> Execution {
        let engine = self.0.upgrade();
        Box::pin(async move {
            let Some(engine) = engine else {
                return Err(failure("the server is shutting down"));
            };
            let result = match effect.effect_type.as_str() {
                "provider-turn.start" => {
                    let run_id = text(&effect.payload, "runId");
                    let started = engine
                        .start_turn(&effect.thread_id, run_id, will_retry)
                        .await;
                    engine.give_up_start(&effect.thread_id, run_id, will_retry, started)
                }
                "provider-turn.interrupt" => engine.interrupt(&effect).await,
                "provider-turn.steer" => engine.steer(&effect).await,
                "provider-turn.restart" => engine.restart(&effect, will_retry).await,
                "provider-session.apply-thread-title" => engine.rename(&effect).await,
                "provider-session.apply-model-selection" => engine.apply_model(&effect).await,
                "runtime-request.respond" => {
                    let answered = engine.respond(&effect).await;
                    if answered.is_err() && !will_retry {
                        engine.answer_not_delivered(&effect);
                    }
                    answered
                }
                "checkpoint.capture" => engine.checkpoint(&effect).await,
                "provider-runtime.continue" => engine.continue_run(&effect),
                "provider-thread.rollback" => engine.rewind(&effect, will_retry).await,
                "thread-title.generate" => engine.title(&effect).await,
                "delegated-tasks.stop" => engine.stop_children(&effect),
                "provider-session.detach" => {
                    engine.detach(&effect).await;
                    Ok(())
                }
                _ => engine.cleanup(&effect).await,
            };
            engine.wake_worker();
            result.map_err(failure)
        })
    }
}

/// The running chat server over one database.
pub struct Engine {
    inner: Arc<Inner>,
    daemon: tokio::task::JoinHandle<()>,
    idle: tokio::task::JoinHandle<()>,
}

impl Engine {
    /// The administrator's `limits.maxRuntimeMode`, when one is set.
    pub fn max_runtime_mode(&self) -> Option<String> {
        lock(&self.inner.host)
            .settings
            .ceiling
            .as_ref()
            .map(|ceiling| ceiling.max_runtime_mode.clone())
    }

    /// Recovers what a dead process left, then runs effects. The caller holds
    /// the database's owner lock through `writer`.
    pub fn start(writer: WriterHandle, config: EngineConfig) -> Result<Self, String> {
        let reader = Connection::open(&config.database).map_err(|e| e.to_string())?;
        reader
            .busy_timeout(Duration::from_secs(5))
            .map_err(|e| e.to_string())?;
        let providers: HashMap<String, Arc<Provider>> = config
            .providers
            .into_iter()
            .map(|(id, provider)| (id, Arc::new(provider)))
            .collect();
        let host = Arc::new(Mutex::new(Host {
            now_ms: (config.clock)(),
            ids: config.ids,
            providers: infos(&providers),
            settings: config.settings,
            caller_limit: None,
            live_sessions: Vec::new(),
        }));
        let clock = || (config.clock)();
        recover(&writer, &reader, Trigger::Startup, &|_| true, &clock, &host)
            .map_err(|error| error.to_string())?;
        recover_delegated(&writer, &reader, &host);
        let inner = Arc::new(Inner {
            writer,
            reader: Mutex::new(reader),
            host,
            providers: RwLock::new(providers),
            sessions: SessionManager::new(Default::default()),
            pumps: Mutex::default(),
            settling: Mutex::default(),
            generations: std::sync::atomic::AtomicU64::default(),
            active_calls: Arc::new(AtomicUsize::default()),
            work_notify: Arc::new(Notify::new()),
            worker: std::sync::OnceLock::new(),
            streaming_mode: Mutex::new(config.streaming_mode),
            text_generation: Mutex::new(config.text_generation),
            title_directory: config.database.with_file_name("claude-title"),
            policy_override: config.policy_override,
            clock: config.clock,
            attachments_dir: config.attachments_dir,
            resources: config.resources,
            sign_out: std::sync::OnceLock::new(),
            suggestions: Default::default(),
            command_outputs: Arc::new(crate::command_output::CommandOutputHub::new()),
        });
        let database = Connection::open(&config.database).map_err(|e| e.to_string())?;
        database
            .busy_timeout(Duration::from_secs(5))
            .map_err(|e| e.to_string())?;
        let clock = Arc::clone(&inner.clock);
        let worker = EffectWorker::new(
            database,
            Effects(Arc::downgrade(&inner)),
            format!("rust:{}", std::process::id()),
            clock,
        );
        let _ = inner.worker.set(worker.clone());
        let daemon = tokio::spawn(async move { worker.run_daemon().await });
        let swept = Arc::downgrade(&inner);
        let idle = tokio::spawn(async move {
            loop {
                tokio::time::sleep(IDLE_SWEEP).await;
                let Some(engine) = swept.upgrade() else {
                    return;
                };
                engine.release_idle().await;
            }
        });
        Ok(Self {
            inner,
            daemon,
            idle,
        })
    }

    /// Takes new settings, at the moments Node's take effect: commands decide
    /// by them from now on, a turn that is running keeps what it started with,
    /// and an instance that is gone or whose `config` changed loses its open
    /// sessions, failing their runs, before this returns.
    pub async fn apply_settings(&self, new: EngineSettings) {
        let inner = &self.inner;
        let retired: HashMap<String, Arc<Provider>> = {
            let mut current = inner
                .providers
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            let mut next = HashMap::new();
            for (id, provider) in new.providers {
                // An unchanged instance keeps its adapter and what it learned.
                let kept = current.get(&id).filter(|old| {
                    old.config == provider.config
                        && old.continuation_key == provider.continuation_key
                        && old.adapter.driver() == provider.adapter.driver()
                });
                next.insert(id, kept.cloned().unwrap_or_else(|| Arc::new(provider)));
            }
            let retired = current
                .iter()
                .filter(|(id, old)| next.get(*id).is_none_or(|new| !Arc::ptr_eq(old, new)))
                .map(|(id, old)| (id.clone(), Arc::clone(old)))
                .collect();
            {
                let mut host = lock(&inner.host);
                host.providers = infos(&next);
                host.settings = new.settings;
            }
            *lock(&inner.streaming_mode) = new.streaming_mode;
            *lock(&inner.text_generation) = new.text_generation;
            *current = next;
            retired
        };
        let open: Vec<String> = lock(&inner.pumps).keys().cloned().collect();
        let mut ending = Vec::new();
        for session_id in open {
            let instance = inner
                .sessions
                .get(&session_id)
                .map(|session| session.provider_session()["providerInstanceId"].clone());
            if instance
                .as_ref()
                .and_then(Value::as_str)
                .is_some_and(|instance| retired.contains_key(instance))
            {
                let (done, ended) = oneshot::channel();
                if inner
                    .try_tell(&session_id, Told::Retire(done, None))
                    .is_ok()
                {
                    ending.push(ended);
                }
            }
        }
        for ended in ending {
            let _ = ended.await;
        }
        for provider in retired.values() {
            if let Err(error) = provider.adapter.shutdown().await {
                eprintln!("stopping a provider failed: {error}");
            }
        }
        inner.wake_worker();
    }

    /// Before an update replaces a program: releases the instances' idle
    /// sessions that keep it open, and says whether any is still working.
    pub(crate) async fn release_for_update(&self, instances: &[String]) -> bool {
        let open: Vec<String> = lock(&self.inner.pumps).keys().cloned().collect();
        let mut busy = false;
        for session_id in open {
            let Some(session) = self.session(&session_id) else {
                continue;
            };
            let record = session.provider_session();
            let belongs = record["providerInstanceId"]
                .as_str()
                .is_some_and(|id| instances.iter().any(|instance| instance == id));
            if !belongs {
                continue;
            }
            if session.idle_for().is_some() && !session.has_pending_background_work() {
                // Only Codex keeps its program open for as long as a session lasts.
                if record["driver"] == "codex" {
                    self.inner.release(&session_id, None, None).await;
                }
            } else {
                busy = true;
            }
        }
        if busy {
            return true;
        }
        let reader = self.inner.reader();
        has_active_provider_work_for_instances_in_db(&reader, instances)
    }

    pub(crate) fn work_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.inner.work_notify)
    }

    /// Whether any session, one-off call, queued/active run, or background work
    /// may be using a provider CLI.
    pub(crate) fn has_provider_work(&self) -> bool {
        if self.inner.active_calls.load(Ordering::SeqCst) > 0 {
            return true;
        }
        let open: Vec<String> = lock(&self.inner.pumps).keys().cloned().collect();
        if open.into_iter().any(|session_id| {
            self.session(&session_id).is_some_and(|session| {
                session.idle_for().is_none() || session.has_pending_background_work()
            })
        }) {
            return true;
        }
        let reader = self.inner.reader();
        has_active_provider_work_in_db(&reader)
    }

    pub fn command_outputs(&self) -> Arc<crate::command_output::CommandOutputHub> {
        Arc::clone(&self.inner.command_outputs)
    }

    /// An open provider session, for calls that are not commands: MCP sign-in
    /// and reconnecting.
    pub fn session(&self, provider_session_id: &str) -> Option<Arc<dyn LiveSession>> {
        self.inner
            .sessions
            .get(provider_session_id)
            .filter(|session| !session.ended())
    }

    /// Why the thread cannot move to another workspace now, as
    /// `unfinished-work` or `checkpoint-capture`.
    pub fn workspace_move_blocker(&self, thread_id: &str) -> Result<Option<&'static str>, String> {
        ocean_orchestrator::workspace_move_blocker(&SqlState(&self.inner.reader()), thread_id)
            .map_err(|error| error.to_string())
    }

    /// Takes a client's command.
    pub fn dispatch(&self, command: Value) -> Result<CommitOutcome, DispatchError> {
        self.inner.dispatch(command)
    }

    /// A one-off agent job outside any thread: one reply in the shape of
    /// `schema`, from the model `request` names. `request` is Node's text
    /// generation input: `modelSelection`, `cwd`, `attachments`, `threadSource`.
    pub async fn generate_text(
        &self,
        request: &Value,
        prompt: &str,
        schema: &str,
    ) -> Result<Value, String> {
        let instance_id = text(&request["modelSelection"], "instanceId");
        let _active = ActiveCall::enter(&self.inner.active_calls, &self.inner.work_notify);
        let _turn = gate::enter(instance_id).await;
        let provider = self.inner.provider(instance_id)?;
        crate::provider_update::machine::wait_while_installing(provider.adapter.driver(), None)
            .await;
        let mut request = request.clone();
        if request["titleDirectory"].is_null() {
            request["titleDirectory"] = json!(self.inner.title_directory);
        }
        provider
            .adapter
            .generate_text(&request, prompt, schema)
            .await
            .map_err(|error| error.to_string())
    }

    /// Ends every provider process and stops running effects. The server
    /// shares the engine with its requests, so this borrows it.
    pub async fn shutdown(&self) {
        self.daemon.abort();
        self.idle.abort();
        // The server shares the engine with its requests, so this borrows it
        // and waits for the daemon without taking it.
        while !self.daemon.is_finished() {
            tokio::task::yield_now().await;
        }
        // Newest first, as Node's scopes close.
        let mut open: Vec<(u64, String)> = lock(&self.inner.pumps)
            .iter()
            .map(|(id, pump)| (pump.generation, id.clone()))
            .collect();
        open.sort_unstable_by_key(|(generation, _)| std::cmp::Reverse(*generation));
        for (_, session_id) in open {
            self.inner.release(&session_id, None, None).await;
        }
        self.inner.sessions.shutdown().await;
        let providers: Vec<Arc<Provider>> = self
            .inner
            .providers
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .cloned()
            .collect();
        for provider in providers {
            if let Err(error) = provider.adapter.shutdown().await {
                eprintln!("stopping a provider failed: {error}");
            }
        }
        self.inner.writer.shutdown();
    }
}

// Matches Node's KeepAwake.hasProviderWork (omits INDEXED BY so minimal test schemas work too).
fn has_active_provider_work_in_db(conn: &Connection) -> bool {
    conn.query_row(
        "SELECT (
            EXISTS (
                SELECT 1 FROM orchestration_v2_projection_runs
                WHERE status IN ('queued', 'preparing', 'starting', 'running', 'waiting')
            )
            OR EXISTS (
                SELECT 1 FROM orchestration_v2_projection_provider_threads AS provider_thread
                WHERE (CASE WHEN json_valid(provider_thread.payload_json)
                       THEN json_array_length(provider_thread.payload_json, '$.pendingBackgroundTasks') > 0
                       ELSE 0 END)
                  AND NOT EXISTS (
                    SELECT 1 FROM orchestration_v2_projection_threads AS owner
                    WHERE owner.thread_id = provider_thread.thread_id AND owner.deleted_at IS NOT NULL
                  )
                  AND EXISTS (
                    SELECT 1 FROM json_each(
                      CASE WHEN json_valid(provider_thread.payload_json)
                      THEN provider_thread.payload_json ELSE '{}' END,
                      '$.pendingBackgroundTasks'
                    ) AS task
                    WHERE json_extract(task.value, '$.awaited') = 1
                      OR json_extract(task.value, '$.kind') IN ('subagent', 'background_task')
                  )
            )
        ) AS active",
        [],
        |row| row.get::<_, i64>(0),
    )
    .map(|active| active == 1)
    .unwrap_or(true)
}

fn has_active_provider_work_for_instances_in_db(conn: &Connection, instances: &[String]) -> bool {
    if instances.is_empty() {
        return false;
    }
    let placeholders = std::iter::repeat_n("?", instances.len())
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT (
            EXISTS (
                SELECT 1 FROM orchestration_v2_projection_runs AS run
                LEFT JOIN orchestration_v2_projection_threads AS owner
                  ON owner.thread_id = run.thread_id
                WHERE run.status IN ('queued', 'preparing', 'starting', 'running', 'waiting')
                  AND COALESCE(
                      NULLIF(run.provider_instance_id, ''),
                      CASE WHEN json_valid(run.payload_json)
                           THEN NULLIF(json_extract(run.payload_json, '$.providerInstanceId'), '') END,
                      CASE WHEN json_valid(owner.payload_json)
                           THEN NULLIF(json_extract(owner.payload_json, '$.providerInstanceId'), '') END
                  ) IN ({placeholders})
            )
            OR EXISTS (
                SELECT 1 FROM orchestration_v2_projection_provider_threads AS provider_thread
                LEFT JOIN orchestration_v2_projection_threads AS owner
                  ON owner.thread_id = provider_thread.thread_id
                WHERE (CASE WHEN json_valid(provider_thread.payload_json)
                       THEN json_array_length(provider_thread.payload_json, '$.pendingBackgroundTasks') > 0
                       ELSE 0 END)
                  AND NOT (owner.deleted_at IS NOT NULL)
                  AND COALESCE(
                      NULLIF(provider_thread.provider_instance_id, ''),
                      CASE WHEN json_valid(provider_thread.payload_json)
                           THEN NULLIF(json_extract(provider_thread.payload_json, '$.providerInstanceId'), '') END,
                      CASE WHEN json_valid(owner.payload_json)
                           THEN NULLIF(json_extract(owner.payload_json, '$.providerInstanceId'), '') END
                  ) IN ({placeholders})
                  AND EXISTS (
                    SELECT 1 FROM json_each(
                      CASE WHEN json_valid(provider_thread.payload_json)
                      THEN provider_thread.payload_json ELSE '{{}}' END,
                      '$.pendingBackgroundTasks'
                    ) AS task
                    WHERE json_extract(task.value, '$.awaited') = 1
                      OR json_extract(task.value, '$.kind') IN ('subagent', 'background_task')
                  )
            )
        ) AS active"
    );
    let params = instances.iter().chain(instances.iter());
    conn.query_row(&sql, rusqlite::params_from_iter(params), |row| {
        row.get::<_, i64>(0)
    })
    .map(|active| active == 1)
    .unwrap_or(true)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    fn test_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE orchestration_v2_projection_threads (
                thread_id TEXT PRIMARY KEY,
                deleted_at TEXT,
                payload_json TEXT NOT NULL
            );
            CREATE TABLE orchestration_v2_projection_runs (
                run_id TEXT PRIMARY KEY,
                thread_id TEXT NOT NULL,
                status TEXT NOT NULL,
                provider_instance_id TEXT,
                payload_json TEXT NOT NULL
            );
            CREATE TABLE orchestration_v2_projection_provider_threads (
                provider_thread_id TEXT PRIMARY KEY,
                thread_id TEXT,
                provider_instance_id TEXT,
                payload_json TEXT NOT NULL
            );",
        )
        .unwrap();
        conn
    }

    #[test]
    fn has_active_provider_work_matches_node_keep_awake() {
        for status in ["queued", "preparing", "starting", "running", "waiting"] {
            let conn = test_db();
            conn.execute(
                "INSERT INTO orchestration_v2_projection_threads VALUES ('t1', NULL, '{\"providerInstanceId\":\"claudeAgent\"}')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO orchestration_v2_projection_runs VALUES ('r1', 't1', ?1, 'claudeAgent', '{}')",
                [status],
            )
            .unwrap();
            assert!(
                has_active_provider_work_in_db(&conn),
                "run status {status} must block provider updates"
            );
            assert!(
                has_active_provider_work_for_instances_in_db(&conn, &["claudeAgent".into()]),
                "run status {status} must block updates for its own instance"
            );
        }

        // All four drivers blocked by active runs.
        for driver in ["codex", "claudeAgent", "opencode", "antigravity"] {
            let conn = test_db();
            let thread_json = format!(r#"{{"providerInstanceId":"{driver}"}}"#);
            conn.execute(
                "INSERT INTO orchestration_v2_projection_threads VALUES ('t1', NULL, ?1)",
                [&thread_json],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO orchestration_v2_projection_runs VALUES ('r1', 't1', 'queued', ?1, '{}')",
                [driver],
            )
            .unwrap();
            assert!(has_active_provider_work_for_instances_in_db(
                &conn,
                &[driver.to_string()]
            ));
            assert!(!has_active_provider_work_for_instances_in_db(
                &conn,
                &["other".to_string()]
            ));
        }

        // Awaited/subagent/background_task pending tasks block; deleted threads & unawaited shell do not.
        let conn = test_db();
        conn.execute(
            "INSERT INTO orchestration_v2_projection_threads VALUES ('live', NULL, '{}')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO orchestration_v2_projection_threads VALUES ('gone', '2026-12-30T00:00:00Z', '{}')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO orchestration_v2_projection_provider_threads VALUES ('pt-gone', 'gone', 'codex', '{\"pendingBackgroundTasks\":[{\"kind\":\"subagent\"}]}')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO orchestration_v2_projection_provider_threads VALUES ('pt-shell', 'live', 'codex', '{\"pendingBackgroundTasks\":[{\"kind\":\"shell\",\"awaited\":false}]}')",
            [],
        )
        .unwrap();
        assert!(!has_active_provider_work_in_db(&conn));
        conn.execute(
            "INSERT INTO orchestration_v2_projection_provider_threads VALUES ('pt-bg', 'live', 'opencode', '{\"pendingBackgroundTasks\":[{\"kind\":\"background_task\"}]}')",
            [],
        )
        .unwrap();
        assert!(has_active_provider_work_in_db(&conn));
        assert!(has_active_provider_work_for_instances_in_db(
            &conn,
            &["opencode".to_string()]
        ));
    }
}
