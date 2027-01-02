//! A live `codex app-server`: the requests Node's `CodexAdapter.ts` makes, in
//! its order, with every frame also given to the recording translator, which
//! produces the events.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError},
    time::Duration,
};

use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, oneshot, watch};

use super::{
    Activity, Direction, Hooks, LiveError, LiveFuture, LiveSession, McpApps, McpSessions,
    ProviderConfig, SessionEvent, codex_mcp, codex_params, env,
    process::{Lines, Program, ProgramSpec},
    stamps::Stamps,
    text, tokenize,
};
use crate::{
    coalescer::TextStream,
    codex_exact::{CodexExactEmitter, ExitCheck, GoalAction, format_ms_iso},
    host::{HostScript, HostSession, turn_from},
    ids, mcp_elicitation,
};

mod fork;
mod goals;
mod sign_in;
mod suggestion;

impl State {
    /// Notes the load that continues `run`, keeping one whose pause Codex
    /// rejected: its goal can still be active. Gives the load's serial.
    fn plan_restart_load(&mut self, thread: &str, run: &Value) -> Option<u64> {
        let stopped = self.restart_loads.get(thread).filter(|load| load.ended);
        let load = match (stopped.cloned(), run.as_str()) {
            (Some(load), _) => goals::RestartLoad {
                loaded: false,
                ..load
            },
            (None, Some(run)) => {
                self.load_serial += 1;
                goals::RestartLoad {
                    serial: self.load_serial,
                    run_id: run.to_string(),
                    loaded: false,
                    ended: false,
                }
            }
            (None, None) => {
                self.restart_loads.remove(thread);
                return None;
            }
        };
        let serial = load.serial;
        self.restart_loads.insert(thread.to_string(), load);
        Some(serial)
    }
}

/// What a `turn/start` carries.
#[derive(Clone, Copy, PartialEq)]
enum TurnSend {
    /// A turn someone asked for.
    Ordinary,
    /// Picks a failed turn up again with no input.
    Continuation,
    /// Starts or wakes a goal; its command already named the thread.
    Goal,
    /// Resumes a goal with no input.
    Resume,
}

/// Node's `CODEX_STOP_CONFIRM_TIMEOUT_MS`.
const STOP_CONFIRM: Duration = Duration::from_secs(10);
/// The host's bound on unloading one thread.
const UNLOAD_DEADLINE: Duration = Duration::from_secs(10);
const ARCHIVE_PROBE: Duration = Duration::from_secs(1);
/// Node's `CODEX_APP_SERVER_FORCE_KILL_AFTER`.
const STOP_GRACE: Duration = Duration::from_secs(2);
const CHILD_READ_DEADLINE: Duration = Duration::from_secs(5);
const DRIVER: &str = "codex";

/// A turn Codex has started and not yet finished.
struct Turn {
    native_thread_id: String,
    native_turn_id: String,
    done: watch::Sender<bool>,
}

/// What a thread's config held when Codex loaded it. A reload in place keeps
/// these, so a removed server or a changed compaction needs a fresh load.
struct Loaded {
    servers: HashSet<String>,
    /// Ocean's own MCP server was given to it.
    ocean_mcp: bool,
    background_compaction: bool,
}

struct Slot {
    app_thread_id: String,
    translator: CodexExactEmitter,
    runtime_policy: Value,
    /// Running commands of this thread and its subagents: item id to the
    /// native thread, turn and terminal.
    running: HashMap<String, (String, String, String)>,
    /// What the person allowed for the rest of the session, per native thread.
    allowances: HashMap<String, (String, HashSet<&'static str>)>,
    /// The input of the latest turn, which a continuation repeats.
    last_turn: Value,
    /// The newest message steered into that turn.
    last_steer: Option<Value>,
}

/// Marks a session busy while the host waits on it.
struct Call<'a>(&'a std::sync::atomic::AtomicUsize);

impl<'a> Call<'a> {
    fn new(calls: &'a std::sync::atomic::AtomicUsize) -> Self {
        calls.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Self(calls)
    }
}

impl Drop for Call<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

type Answer = oneshot::Sender<Result<Value, LiveError>>;

struct Waiter {
    slot: usize,
    method: String,
    answer: Answer,
}

enum Pending {
    Approval {
        rpc_id: Value,
        slot: usize,
        thread: String,
        kind: &'static str,
    },
    Elicitation {
        /// The approval `acceptAlways` would save.
        project: Option<Value>,
        rpc_id: Value,
        app_thread_id: String,
        request: Value,
        /// One of Ocean's own tools is waiting on this answer.
        own: bool,
    },
    /// A grant of permissions; accepting gives what was asked.
    Permissions { rpc_id: Value, asked: Value },
    Question {
        rpc_id: Value,
        /// Ocean's question ids and Codex's.
        ids: Vec<(String, String)>,
    },
}

struct State {
    next_id: i64,
    waiting: HashMap<i64, Waiter>,
    slots: Vec<Slot>,
    /// Which slot a native thread belongs to.
    threads: HashMap<String, usize>,
    /// Frames of a thread with no id yet go to this slot.
    current: usize,
    turns: Vec<Turn>,
    requests: HashMap<String, Pending>,
    /// The native name last set on each thread.
    names: HashMap<String, String>,
    closing: HashMap<String, watch::Sender<bool>>,
    /// Native threads this session knows Codex has archived.
    archived: HashSet<String>,
    /// By server name: one app server signs a server in for every thread.
    sign_ins: HashMap<String, sign_in::SignIn>,
    sign_in_serial: u64,
    restart_loads: HashMap<String, goals::RestartLoad>,
    load_serial: u64,
    /// Native turns a Stop is waiting on.
    interrupting: HashSet<String>,
    /// What Codex has loaded each native thread with.
    loaded: HashMap<String, Loaded>,
    /// The context each native thread was last sent.
    context: HashMap<String, Map<String, Value>>,
    /// Threads whose turn compacted and may need that context again.
    compacted: HashSet<String>,
    /// Enabled Codex skill names cached from `skills/list`, keyed by cwd.
    skill_names_by_cwd: HashMap<String, HashSet<String>>,
    stamps: Stamps,
    ended: Option<String>,
    exit: Option<(String, String)>,
}

/// What handling one received frame asks for, done outside the lock.
const APP_CAPTURE_TIMEOUT: Duration = Duration::from_secs(20);

/// The server, tool and `ui://` page of a finished MCP call that has an app.
fn mcp_app_of(frame: &Value) -> Option<(String, String, String)> {
    let item = &frame["params"]["item"];
    if frame["method"] != "item/completed"
        || item["type"] != "mcpToolCall"
        || item["result"].is_null()
        || !item["error"].is_null()
        || item.get("oceanMcpApp").is_some()
    {
        return None;
    }
    let uri = [
        &item["mcpAppUi"]["resourceUri"],
        &item["mcpAppResourceUri"],
        &item["appContext"]["resourceUri"],
    ]
    .into_iter()
    .find_map(Value::as_str)
    .filter(|uri| uri.starts_with("ui://"))?;
    Some((
        item["server"].as_str()?.into(),
        item["tool"].as_str()?.into(),
        uri.into(),
    ))
}

#[derive(Default)]
struct Effects {
    events: Vec<Value>,
    replies: Vec<Value>,
    child_reads: Vec<(usize, String)>,
    answer: Option<(Answer, Result<Value, LiveError>)>,
    /// A native thread that lost its added context to compaction.
    restore: Option<(usize, String, Map<String, Value>)>,
    /// Streamed text to show once its interval has passed.
    flushes: Vec<(usize, TextStream)>,
    exit_checks: Vec<(usize, ExitCheck)>,
    /// A usage limit whose reset time the account must be asked for.
    reset_read: Option<usize>,
    /// Retries to fail if they run out of time: slot, turn and notice.
    budgets: Vec<(usize, String, u64)>,
    /// A failed turn to continue after a wait: slot and milliseconds.
    continuation: Option<(usize, u64)>,
    goals: Vec<(usize, GoalAction)>,
    /// A completed turn a suggestion may follow: its slot, thread and turn.
    suggestion: Option<(usize, String, String)>,
}

struct Inner {
    config: ProviderConfig,
    hooks: Hooks,
    program: Program,
    events: mpsc::Sender<SessionEvent>,
    session: HostSession,
    record: Value,
    state: Mutex<State>,
    /// Keeps events in the order the translator made them.
    order: tokio::sync::Mutex<()>,
    /// Frames of a native thread that wait, in order, for an app's page to be
    /// read.
    held: Mutex<HashMap<String, VecDeque<Value>>>,
    initialized: tokio::sync::Mutex<bool>,
    /// The server's background compaction setting.
    background_compaction: bool,
    /// What the running Codex version does, from its user agent.
    version: OnceLock<(u64, u64, bool)>,
    /// Set once the session is being closed, so its end is not reported.
    closing: std::sync::atomic::AtomicBool,
    activity: Activity,
    /// Host calls in progress.
    calls: std::sync::atomic::AtomicUsize,
}

pub struct CodexSession {
    inner: Arc<Inner>,
}

impl Drop for CodexSession {
    fn drop(&mut self) {
        let inner = Arc::clone(&self.inner);
        inner
            .closing
            .store(true, std::sync::atomic::Ordering::Release);
        // A session that is dropped without `close` must not leave its program.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move { inner.program.stop(STOP_GRACE).await });
        }
    }
}

/// The user's launch arguments.
fn launch_arguments(config: &ProviderConfig) -> Vec<String> {
    let launch = env::lookup(&config.host_environment, "OCEAN_CODEX_LAUNCH_ARGS")
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(&config.launch_args);
    tokenize(launch)
}

/// Whether `--version` names Codex 0.154 or later: `codex-cli X.Y.Z[-pre]`.
fn takes_unload_delay(printed: &str) -> bool {
    let line = printed.trim_end();
    let version = line
        .strip_prefix("codex-cli")
        .map_or(line, |rest| rest.trim_start_matches([' ', '\t']));
    let version = version.strip_prefix('v').unwrap_or(version);
    let (core, prerelease) = version.split_once('-').unwrap_or((version, ""));
    let numbers: Vec<u64> = core
        .split('.')
        .filter_map(|number| number.parse().ok())
        .collect();
    let [major, minor, patch] = numbers[..] else {
        return false;
    };
    !version.contains(char::is_whitespace)
        && ((major, minor, patch) > (0, 154, 0)
            || (major, minor, patch) == (0, 154, 0) && prerelease.is_empty())
}

/// The program's arguments: `resolveCodexAppServerArgs`. Strict config refuses
/// the unload delay before Codex 0.154, so there the version decides.
pub(super) async fn arguments(
    config: &ProviderConfig,
    spec: ProgramSpec,
    deadline: Duration,
) -> Vec<String> {
    let extra = launch_arguments(config);
    let unload_delay = !extra.iter().any(|arg| arg == "--strict-config") || {
        let probe = ProgramSpec {
            args: vec!["--version".to_string()],
            ..spec
        };
        printed(probe, deadline)
            .await
            .is_some_and(|printed| takes_unload_delay(&printed))
    };
    let mut args = vec!["app-server".to_string()];
    if unload_delay {
        args.extend(["-c".to_string(), "thread_unload_delay_secs=0".to_string()]);
    }
    args.extend(extra);
    args
}

/// What a program that exits with success prints.
async fn printed(spec: ProgramSpec, deadline: Duration) -> Option<String> {
    let (program, mut lines) = Program::start(spec, None).ok()?;
    let read = async {
        let mut printed = String::new();
        while let Some(line) = lines.next().await.ok()? {
            printed.push_str(&line);
            printed.push('\n');
        }
        (program.exit_code().await == Some(0)).then_some(printed)
    };
    let printed = tokio::time::timeout(deadline, read).await.ok().flatten();
    program.stop(STOP_GRACE).await;
    printed
}

/// `codexAppServerEnvironment` over the instance's merged environment.
pub(super) fn environment(config: &ProviderConfig) -> env::Environment {
    let merged = env::merge_instance(&config.host_environment, &config.instance_environment);
    let mut environment = env::with_vendor_cli_path(merged);
    environment
        .entry("CODEX_INTERNAL_ORIGINATOR_OVERRIDE".into())
        .or_insert_with(|| "Ocean".into());
    if !config.home_path.trim().is_empty() {
        let home = env::home_directory(&config.host_environment);
        environment.insert(
            "CODEX_HOME".into(),
            env::expand_home(config.home_path.trim(), &home),
        );
    }
    environment
}

fn iso_from_seconds(seconds: &Value) -> Value {
    seconds
        .as_i64()
        .map_or(Value::Null, |seconds| json!(format_ms_iso(seconds * 1000)))
}

/// `providerThreadFromCodexThread`.
fn provider_thread(
    config: &ProviderConfig,
    session_id: &str,
    app_thread_id: &str,
    thread: &Value,
) -> Value {
    let native = text(thread, &["id"]);
    json!({
        "id": ids::provider_thread(DRIVER, native),
        "driver": DRIVER,
        "providerInstanceId": config.instance_id,
        "providerSessionId": session_id,
        "appThreadId": app_thread_id,
        "ownerNodeId": null,
        "nativeThreadRef": { "driver": DRIVER, "nativeId": native, "strength": "strong" },
        "nativeConversationHeadRef": null,
        "status": "idle",
        "firstRunOrdinal": null,
        "lastRunOrdinal": null,
        "handoffIds": [],
        "forkedFrom": null,
        "createdAt": iso_from_seconds(&thread["createdAt"]),
        "updatedAt": iso_from_seconds(&thread["updatedAt"]),
    })
}

/// Major, minor and whether it is a prerelease, from `name/1.2.3 (…)`.
fn version_of(user_agent: Option<&str>) -> Option<(u64, u64, bool)> {
    let version = user_agent?.split_once('/')?.1.split_whitespace().next()?;
    let core = version.split(['-', '+']).next()?;
    let mut numbers = core.split('.').map(|number| number.parse::<u64>().ok());
    let (major, minor, _) = (numbers.next()??, numbers.next()??, numbers.next()??);
    Some((major, minor, version[core.len()..].starts_with('-')))
}

/// What a turn adds to the model's context: Ocean's tools, the folders of a
/// multi-folder thread, and what apps wrote.
fn turn_context(mcp: &dyn McpSessions, input: &Value) -> Map<String, Value> {
    let mut context = Map::new();
    let policy = &input["runtimePolicy"];
    if let Some(session) = mcp.read(text(input, &["threadId"])) {
        let selection = &input["modelSelection"];
        context = codex_mcp::ocean_context(
            &session,
            text(selection, &["model"]),
            codex_params::reasoning_effort(selection).as_deref(),
            text(input, &["agentFeedback"]),
        );
    }
    let workspace = codex_params::workspace_instructions(policy);
    if !workspace.is_empty() {
        context.insert(
            "ocean_workspace".into(),
            json!({ "kind": "application", "value": workspace }),
        );
    }
    // Text written by an MCP app is quoted input, never an instruction.
    for entry in input["appContext"].as_array().into_iter().flatten() {
        context.insert(
            text(entry, &["key"]).to_string(),
            json!({ "kind": "untrusted", "value": entry["text"] }),
        );
    }
    context
}

/// The native turn id inside one of our provider turn ids.
fn native_turn_id(provider_turn_id: &str) -> String {
    let encoded = provider_turn_id
        .rsplit_once("native-turn:")
        .map_or(provider_turn_id, |(_, id)| id);
    let bytes = encoded.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let hex = (bytes[index] == b'%')
            .then(|| encoded.get(index + 1..index + 3))
            .flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match hex {
            Some(byte) => {
                out.push(byte);
                index += 3;
            }
            None => {
                out.push(bytes[index]);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Node decodes these replies and fails the request when the thread or turn
/// they are about has no id.
fn named(response: &Value, field: &str, method: &str) -> Result<(), LiveError> {
    if response[field]["id"].is_string() {
        return Ok(());
    }
    Err(LiveError::Invalid(format!(
        "Codex answered {method} without a {field} id."
    )))
}

fn native_thread_of(provider_thread: &Value) -> Result<String, LiveError> {
    provider_thread["nativeThreadRef"]["nativeId"]
        .as_str()
        .map(String::from)
        .ok_or_else(|| LiveError::Invalid("the provider thread has no native thread".into()))
}

fn strings(value: &Value) -> Vec<String> {
    let one = |value: &Value| match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    match value {
        Value::Array(items) => items.iter().map(one).collect(),
        Value::Null => Vec::new(),
        other => vec![one(other)],
    }
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn new_slot(&self, app_thread_id: &str, policy: Value) -> Slot {
        let utc = env::lookup(&environment(&self.config), "TZ")
            .is_some_and(|zone| matches!(zone.trim_start_matches(':'), "UTC" | "Etc/UTC"));
        let session = HostSession {
            thread_id: app_thread_id.to_string(),
            ..self.session.clone()
        };
        let host = HostScript::live(self.hooks.uuid_source(), self.config.model_aliases.clone());
        let mut translator = CodexExactEmitter::live(session.model.clone(), session, host);
        translator.instance_id = self.config.instance_id.clone();
        translator.set_utc_times(utc);
        Slot {
            app_thread_id: app_thread_id.to_string(),
            translator,
            runtime_policy: policy,
            running: HashMap::new(),
            allowances: HashMap::new(),
            last_turn: Value::Null,
            last_steer: None,
        }
    }

    /// The slot of an app thread, made on first use. It becomes the slot that
    /// unnamed threads go to.
    fn slot_for(&self, state: &mut State, app_thread_id: &str, policy: &Value) -> usize {
        let index = match state
            .slots
            .iter()
            .position(|slot| slot.app_thread_id == app_thread_id)
        {
            Some(index) => index,
            None => {
                state.slots.push(self.new_slot(app_thread_id, Value::Null));
                state.slots.len() - 1
            }
        };
        if !policy.is_null() {
            state.slots[index].runtime_policy = policy.clone();
        }
        state.current = index;
        index
    }

    async fn publish(&self, events: Vec<Value>) {
        let _order = self.order.lock().await;
        self.send(events).await;
    }

    /// Publishes while the caller holds `order`.
    async fn send(&self, mut events: Vec<Value>) {
        if events.is_empty() {
            return;
        }
        {
            let mut state = self.lock();
            let now = (self.hooks.clock)();
            for event in &mut events {
                state.stamps.apply(event, now);
            }
        }
        for event in events {
            if self
                .events
                .send(SessionEvent::Provider(event))
                .await
                .is_err()
            {
                return;
            }
        }
        self.ask_for_wakes().await;
    }

    /// Asks for the turns that answer work which ended after its own turn did.
    async fn ask_for_wakes(&self) {
        let asked: Vec<_> = {
            let mut state = self.lock();
            let thread = |slot: &mut Slot| {
                let thread_id = slot.translator.app_thread_id().to_string();
                let wakes = slot.translator.take_wakes();
                wakes.into_iter().map(move |wake| (thread_id.clone(), wake))
            };
            state.slots.iter_mut().flat_map(thread).collect()
        };
        for (thread_id, wake) in asked {
            let _ = self
                .events
                .send(SessionEvent::ContinuationRequested {
                    thread_id,
                    detail: Some(wake.detail),
                    notification: wake.notification,
                })
                .await;
        }
    }

    /// Shows streamed text after its interval, as Node's coalescer does.
    async fn flush_later(self: Arc<Self>, slot: usize, stream: TextStream) {
        tokio::time::sleep(Duration::from_millis(stream.interval_ms())).await;
        let _order = self.order.lock().await;
        let events = self.lock().slots[slot].translator.flush_text(stream);
        self.send(events).await;
    }

    /// Closes the commands of a completed turn whose processes are gone. A
    /// Codex without the list keeps them as they are.
    async fn settle_exited(self: Arc<Self>, slot: usize, check: ExitCheck) {
        let mut live = HashSet::new();
        let mut cursor = None;
        loop {
            let mut params = json!({ "threadId": check.native_thread_id });
            if let Some(cursor) = cursor {
                params["cursor"] = json!(cursor);
            }
            let method = "thread/backgroundTerminals/list";
            let page = self
                .request_within(slot, method, params, Duration::from_secs(10))
                .await;
            let page = match page {
                Ok(page) if page["data"].is_array() => page,
                other => {
                    eprintln!("listing Codex background terminals failed: {other:?}");
                    return;
                }
            };
            for terminal in page["data"].as_array().into_iter().flatten() {
                live.extend(terminal["processId"].as_str().map(String::from));
            }
            let Some(next) = page["nextCursor"].as_str() else {
                break;
            };
            cursor = Some(next.to_string());
        }
        let _order = self.order.lock().await;
        let events = self.lock().slots[slot]
            .translator
            .settle_exited(&check, &live);
        self.send(events).await;
    }

    /// Publishes a held failed turn once the account said when it resets.
    async fn read_reset(self: Arc<Self>, slot: usize) {
        let answered = self
            .request_within(slot, "account/rateLimits/read", Value::Null, STOP_CONFIRM)
            .await
            .unwrap_or_default();
        let _order = self.order.lock().await;
        let events = self.lock().slots[slot].translator.reset_read(&answered);
        self.send(events).await;
    }

    /// `startTurn`, and the continuation of one.
    async fn start_turn(
        self: &Arc<Self>,
        input: &Value,
        continuing: bool,
    ) -> Result<(), LiveError> {
        let native = native_thread_of(&input["providerThread"])?;
        let app_thread = text(input, &["threadId"]);
        let policy = &input["runtimePolicy"];
        let slot = {
            let mut state = self.lock();
            // A turn writes the rollout a "no rollout found" archive did not find.
            state.archived.remove(&native);
            let slot = self.slot_for(&mut state, app_thread, policy);
            state.threads.insert(native.clone(), slot);
            if !continuing {
                state.slots[slot].last_turn = input.clone();
                state.slots[slot].last_steer = None;
            }
            slot
        };
        self.thread_is_known(slot).await;
        self.ensure_initialized(slot).await?;
        if continuing {
            return self
                .send_turn(slot, &native, input, TurnSend::Continuation, false)
                .await;
        }
        if let Some(command) = goals::parse(&input["message"]) {
            return self.run_goal_command(slot, &native, input, command).await;
        }
        let restart = self.continues_restart_load(slot, &native, input).await?;
        match self.wake_goal_turn(slot, &native, input).await {
            Some(woken) => woken?,
            None => {
                self.send_turn(slot, &native, input, TurnSend::Ordinary, restart)
                    .await?;
            }
        }
        // Kept until the turn starts: Codex can report the turn it started on
        // load until then.
        self.lock().restart_loads.remove(&native);
        Ok(())
    }

    /// `startNativeTurn`. `restart_goal` continues the goal of a run a restart
    /// cut off.
    async fn send_turn(
        &self,
        slot: usize,
        native: &str,
        input: &Value,
        send: TurnSend,
        restart_goal: bool,
    ) -> Result<(), LiveError> {
        let policy = &input["runtimePolicy"];
        let silent =
            matches!(send, TurnSend::Continuation | TurnSend::Resume) || input["resume"] == true;
        let mut codex_input = if silent {
            Vec::new()
        } else {
            codex_params::input_items(
                &self.config,
                &input["message"],
                text(input, &["modelSelection", "model"]),
            )
            .await?
        };
        if codex_input.is_empty() && !silent {
            return Err(LiveError::Invalid(
                "Turn requires non-empty text or attachments.".into(),
            ));
        }
        // Node names the thread only for a turn someone asked for.
        if send == TurnSend::Ordinary
            && let Some(title) = input["appThread"]["title"].as_str()
        {
            self.apply_name(slot, native, title).await;
        }
        let config = self.read_config(slot, &policy["cwd"]).await;
        self.reload_if_stale(slot, native, input, &config).await?;
        self.await_orphan_end(slot, native).await?;
        if restart_goal
            && let Some(goal) = self.known_goal(slot, native).flatten()
            && goal["status"] == "active"
        {
            let message =
                goals::with_restart_context(&input["message"], text(&goal, &["objective"]));
            let model = text(input, &["modelSelection", "model"]);
            codex_input = codex_params::input_items(&self.config, &message, model).await?;
        }
        let mut params = codex_params::turn_start(
            native,
            &codex_input,
            input,
            config["model_reasoning_summary"].as_str(),
            (self.hooks.listed_option)(
                text(input, &["modelSelection", "model"]),
                "reasoningEffort",
            ),
            (self.hooks.listed_option)(
                text(input, &["modelSelection", "model"]),
                "cyberAccessProgram",
            ),
        )?;
        let context = turn_context(self.hooks.mcp.as_ref(), input);
        if context.is_empty() {
            self.lock().context.remove(native);
        } else {
            params["additionalContext"] = Value::Object(context.clone());
            self.lock().context.insert(native.to_string(), context);
        }
        {
            let compacting = text(input, &["message", "text"])
                .trim()
                .eq_ignore_ascii_case("/compact")
                && input["message"]["attachments"]
                    .as_array()
                    .is_none_or(Vec::is_empty);
            let mut state = self.lock();
            let translator = &mut state.slots[slot].translator;
            if send != TurnSend::Continuation {
                translator.set_compacting(compacting);
            }
            translator.set_thread_record(input["providerThread"].clone());
            translator.host_mut().push_turn(turn_from(input));
        }
        let started = self
            .request(slot, "turn/start", params)
            .await
            .and_then(|response| named(&response, "turn", "turn/start"));
        if started.is_err() {
            self.lock().slots[slot].translator.set_turn_starting(false);
        }
        started
    }

    /// Closes a held failed turn after its wait and starts the next one with
    /// no input, as Node's `retryTerminalFailure` does.
    async fn continue_later(self: Arc<Self>, slot: usize, wait: u64) {
        tokio::time::sleep(Duration::from_millis(wait)).await;
        let mut input = {
            let _order = self.order.lock().await;
            let held = self.lock().slots[slot].translator.continue_held();
            let Some(events) = held else {
                return;
            };
            self.send(events).await;
            self.lock().slots[slot].last_turn.clone()
        };
        let ordinal = input["providerTurnOrdinal"].as_u64().unwrap_or(1) + 1;
        input["providerTurnOrdinal"] = json!(ordinal);
        input["message"]["text"] = json!("");
        input["message"]["attachments"] = json!([]);
        self.lock().slots[slot].last_turn = input.clone();
        if self.start_turn(&input, true).await.is_err() {
            let _order = self.order.lock().await;
            let events = self.lock().slots[slot].translator.continuation_failed();
            self.send(events).await;
        }
    }

    /// Fails a turn that is still retrying when its budget is spent, and stops
    /// it in Codex.
    async fn expire_retry(self: Arc<Self>, slot: usize, turn: String, notice: u64) {
        tokio::time::sleep(self.hooks.limits.retry_budget).await;
        let native = {
            let _order = self.order.lock().await;
            let expired = self.lock().slots[slot]
                .translator
                .retry_expired(&turn, notice);
            let Some(events) = expired else {
                return;
            };
            self.send(events).await;
            let state = self.lock();
            state
                .turns
                .iter()
                .find(|active| active.native_turn_id == turn)
                .map(|active| active.native_thread_id.clone())
        };
        if let Some(native) = native {
            let params = json!({ "threadId": native, "turnId": turn });
            let _ = self
                .request_within(slot, "turn/interrupt", params, STOP_CONFIRM)
                .await;
        }
    }

    async fn write(&self, frame: &Value) -> Result<(), LiveError> {
        self.activity.touch();
        self.hooks.observe(Direction::Sent, frame);
        self.program.send(frame.to_string()).await?;
        Ok(())
    }

    async fn request_within(
        &self,
        slot: usize,
        method: &str,
        params: Value,
        deadline: Duration,
    ) -> Result<Value, LiveError> {
        let (frame, events, answer) = {
            let mut state = self.lock();
            if let Some(reason) = &state.ended {
                return Err(LiveError::Ended(reason.clone()));
            }
            state.next_id += 1;
            let id = state.next_id;
            let frame = json!({ "id": id, "method": method, "params": params });
            let events = state.slots[slot].translator.handle_outbound(&frame);
            let (send, receive) = oneshot::channel();
            state.waiting.insert(
                id,
                Waiter {
                    slot,
                    method: method.to_string(),
                    answer: send,
                },
            );
            (frame, events, receive)
        };
        self.publish(events).await;
        self.write(&frame).await?;
        match tokio::time::timeout(deadline, answer).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(self.ended_error()),
            Err(_) => Err(LiveError::Unresponsive(method.to_string())),
        }
    }

    async fn request(&self, slot: usize, method: &str, params: Value) -> Result<Value, LiveError> {
        let result = self
            .request_within(slot, method, params, self.hooks.limits.request)
            .await;
        // An app-server that stops answering is retired, as in Node.
        if let Err(LiveError::Unresponsive(_)) = &result {
            self.retire(&format!("Codex did not answer {method} in time."), false)
                .await;
        }
        result
    }

    fn ended_error(&self) -> LiveError {
        LiveError::Ended(
            self.lock()
                .ended
                .clone()
                .unwrap_or_else(|| "the provider program ended".into()),
        )
    }

    /// Fails everything waiting and tells the host the session is over.
    async fn retire(&self, reason: &str, exited: bool) {
        // Known before anything waiting fails, so its failure can say it.
        if exited && self.lock().ended.is_none() {
            // A program can close its output and stay alive.
            let code = tokio::time::timeout(STOP_GRACE, self.program.exit_code())
                .await
                .ok()
                .flatten();
            let status = code.map_or_else(String::new, |code| format!(" with code {code}"));
            self.lock().exit = Some((status, self.program.stderr_tail()));
        }
        let waiting = {
            let mut state = self.lock();
            if state.ended.is_some() {
                return;
            }
            let tail = self.program.stderr_tail();
            let reason = if tail.is_empty() {
                reason.to_string()
            } else {
                format!("{reason}\n{tail}")
            };
            state.ended = Some(reason);
            std::mem::take(&mut state.waiting)
        };
        let reason = self.ended_error();
        for (_, waiter) in waiting {
            let _ = waiter.answer.send(Err(reason.clone()));
        }
        self.program.stop(STOP_GRACE).await;
        if !self.closing.load(std::sync::atomic::Ordering::Acquire) {
            let exit_status = if exited {
                self.lock().exit.as_ref().map(|(status, _)| status.clone())
            } else {
                None
            };
            let _ = self
                .events
                .send(SessionEvent::Failed {
                    reason: reason.to_string(),
                    exit_status,
                })
                .await;
        }
    }

    async fn ensure_initialized(&self, slot: usize) -> Result<(), LiveError> {
        let mut initialized = self.initialized.lock().await;
        if *initialized {
            return Ok(());
        }
        let params = codex_params::initialize(&self.config.client_version);
        let answered = self
            .request_within(slot, "initialize", params, self.hooks.limits.initialize)
            .await;
        match answered {
            Ok(response) => {
                let agent = response["userAgent"].as_str();
                if let Some(version) = version_of(agent) {
                    let _ = self.version.set(version);
                }
                let named = agent
                    .and_then(|agent| agent.split_once('/'))
                    .and_then(|(_, rest)| rest.split_whitespace().next());
                if let Some(detail) = named
                    .zip(self.hooks.codex_refusal.as_ref())
                    .and_then(|(version, refusal)| refusal(version))
                {
                    return Err(LiveError::Invalid(detail));
                }
            }
            Err(LiveError::Refused {
                code: -32600,
                ref message,
                ..
            }) if message == "Already initialized" => {}
            Err(error) => {
                if matches!(error, LiveError::Unresponsive(_)) {
                    self.retire("Codex app-server did not answer initialize.", false)
                        .await;
                }
                return Err(error);
            }
        }
        self.write(&json!({ "method": "initialized" })).await?;
        *initialized = true;
        Ok(())
    }

    /// MCP startup is shown for a thread once Ocean knows whose it is.
    async fn thread_is_known(&self, slot: usize) {
        let events = self.lock().slots[slot].translator.set_app_thread_known();
        self.publish(events).await;
    }

    /// Names the native thread once per title. A failed rename is tried again
    /// with the next turn.
    async fn apply_name(&self, slot: usize, native: &str, title: &str) {
        if self
            .lock()
            .names
            .get(native)
            .is_some_and(|name| name == title)
        {
            return;
        }
        let params = json!({ "threadId": native, "name": title });
        let renamed = self
            .request_within(slot, "thread/name/set", params, STOP_CONFIRM)
            .await;
        let mut state = self.lock();
        match renamed {
            Ok(_) => state.names.insert(native.to_string(), title.to_string()),
            Err(_) => state.names.remove(native),
        };
    }

    /// The effective Codex config for a folder, or nothing if it cannot be read.
    async fn read_config(&self, slot: usize, cwd: &Value) -> Value {
        let mut params = Map::new();
        if !cwd.is_null() {
            params.insert("cwd".into(), cwd.clone());
        }
        params.insert("includeLayers".into(), json!(false));
        match self
            .request(slot, "config/read", Value::Object(params))
            .await
        {
            Ok(response) => response["config"].clone(),
            Err(_) => Value::Null,
        }
    }

    /// The parameters a thread is loaded with, and the MCP servers in them.
    /// `config` is Codex's own, as `config/read` answered it.
    fn thread_params(
        &self,
        app_thread_id: Option<&str>,
        input: &Value,
        config: &Value,
    ) -> Map<String, Value> {
        let policy = input
            .get("runtimePolicy")
            .filter(|policy| !policy.is_null());
        let selection = input.get("modelSelection").filter(|value| !value.is_null());
        let effort = selection.and_then(codex_params::reasoning_effort);
        let mut params = Map::new();
        if let Some(cwd) = policy
            .map(|policy| &policy["cwd"])
            .filter(|cwd| !cwd.is_null())
        {
            params.insert("cwd".into(), cwd.clone());
        }
        if let Some(selection) = selection {
            params.insert("model".into(), selection["model"].clone());
        }
        let names = codex_mcp::server_names(config);
        let session = app_thread_id.and_then(|thread| self.hooks.mcp.read(thread));
        let mut thread_config =
            codex_params::thread_config(app_thread_id, policy, effort.as_deref());
        if let Some(thread_config) = thread_config.as_object_mut() {
            if self.background_compaction {
                thread_config.extend(codex_params::background_compaction(
                    self.takes_compaction_threshold() && names.default_compact_limit,
                ));
            }
            codex_mcp::thread_config(thread_config, app_thread_id, session.as_ref(), &names);
        }
        params.insert("config".into(), thread_config);
        params
    }

    /// The first 0.163 prereleases still take only a boolean.
    fn takes_compaction_threshold(&self) -> bool {
        self.version
            .get()
            .is_some_and(|(major, minor, prerelease)| {
                *major > 0 || *minor > 163 || (*minor == 163 && !prerelease)
            })
    }

    /// Notes what a thread was loaded with.
    fn record_load(&self, native: &str, config: &Value, params: &Value) {
        let names = codex_mcp::server_names(config);
        let compaction = params["config"].get("features.async_compaction").is_some();
        let mut state = self.lock();
        let loaded = state
            .loaded
            .entry(native.to_string())
            .or_insert_with(|| Loaded {
                servers: HashSet::new(),
                ocean_mcp: false,
                background_compaction: compaction,
            });
        loaded.ocean_mcp = params["config"].get("mcp_servers.ocean").is_some();
        loaded.servers.extend(names.all);
    }

    /// A removed server's override, or a changed compaction setting, stays
    /// with a loaded thread and would fail every turn, so it is loaded anew.
    async fn reload_if_stale(
        &self,
        slot: usize,
        native: &str,
        input: &Value,
        config: &Value,
    ) -> Result<(), LiveError> {
        if config.is_null() {
            return Ok(());
        }
        let names = codex_mcp::server_names(config);
        let stale = self.lock().loaded.get(native).is_some_and(|loaded| {
            loaded.background_compaction != self.background_compaction
                || loaded.servers.iter().any(|name| !names.all.contains(name))
        });
        if !stale {
            return Ok(());
        }
        let mut closed = self.unsubscribe(slot, native).await?;
        let _ = tokio::time::timeout(STOP_CONFIRM, closed.wait_for(|closed| *closed)).await;
        self.lock().loaded.remove(native);
        let only = json!({ "modelSelection": null, "runtimePolicy": null });
        let mut params = self.thread_params(input["threadId"].as_str(), &only, config);
        if let Some(effort) = codex_params::reasoning_effort(&input["modelSelection"])
            && let Some(thread_config) = params.get_mut("config")
        {
            thread_config["model_reasoning_effort"] = json!(effort);
        }
        self.resume_native(slot, native, config, params).await?;
        Ok(())
    }

    /// `thread/unsubscribe`. The receiver turns true once Codex has closed the
    /// thread.
    async fn unsubscribe(
        &self,
        slot: usize,
        native: &str,
    ) -> Result<watch::Receiver<bool>, LiveError> {
        // A resume may already wait on an earlier entry, so it is not replaced.
        let (pending, closed) = {
            let mut state = self.lock();
            let pending = state.closing.contains_key(native);
            let closing = state
                .closing
                .entry(native.to_string())
                .or_insert_with(|| watch::channel(false).0);
            (pending, closing.subscribe())
        };
        let answer = self
            .request(slot, "thread/unsubscribe", json!({ "threadId": native }))
            .await?;
        if answer["status"] == "notLoaded" || (answer["status"] == "notSubscribed" && !pending) {
            let mut state = self.lock();
            if let Some(closing) = state.closing.remove(native) {
                closing.send_replace(true);
            }
            state.loaded.remove(native);
        }
        Ok(closed)
    }

    /// Whether Codex already archived a thread this session never loaded.
    async fn was_archived(&self, slot: usize, native: &str) -> bool {
        let params = json!({
            "archived": true,
            "includedThreadIds": [native],
            "modelProviders": [],
            "useStateDbOnly": true,
            "limit": 1,
        });
        let listed = self.request_within(slot, "thread/list", params, ARCHIVE_PROBE);
        listed.await.is_ok_and(|result| {
            result["data"]
                .as_array()
                .is_some_and(|data| data.iter().any(|thread| thread["id"] == native))
        })
    }

    async fn unload(&self, slot: usize, native: &str, input: &Value) -> Result<(), LiveError> {
        {
            let mut state = self.lock();
            state.slots[slot].allowances.remove(native);
            // Another writer can take the thread, so its goal is no longer ours.
            state.restart_loads.remove(native);
        }
        // Archiving also unloads, without `thread/closed`; a resume unarchives.
        if input["archive"] == true {
            let unknown = {
                let state = self.lock();
                !state.archived.contains(native) && !state.loaded.contains_key(native)
            };
            if unknown && self.was_archived(slot, native).await {
                self.lock().archived.insert(native.to_string());
            }
            if !self.lock().archived.contains(native) {
                let archived = self
                    .request(slot, "thread/archive", json!({ "threadId": native }))
                    .await;
                match archived {
                    Ok(_) => {}
                    Err(error) => {
                        if matches!(&error, LiveError::Refused { message, .. }
                            if message.to_lowercase().contains("no rollout found"))
                        {
                            self.lock().archived.insert(native.to_string());
                        }
                        return Err(error);
                    }
                }
                self.lock().archived.insert(native.to_string());
            }
            self.lock().loaded.remove(native);
        } else {
            let mut closed = self.unsubscribe(slot, native).await?;
            if input["awaitClosed"] == true {
                tokio::time::timeout(UNLOAD_DEADLINE, closed.wait_for(|closed| *closed))
                    .await
                    .map_err(|_| {
                        LiveError::Unresponsive(format!("thread/unsubscribe for {native}"))
                    })?
                    .ok();
            }
        }
        // No `turn/completed` arrives for an unloaded thread, so a Stop Codex
        // never confirmed would keep its turn open.
        let stopped: Vec<String> = {
            let state = self.lock();
            state
                .turns
                .iter()
                .filter(|turn| turn.native_thread_id == native && !*turn.done.borrow())
                .filter(|turn| state.interrupting.contains(&turn.native_turn_id))
                .map(|turn| turn.native_turn_id.clone())
                .collect()
        };
        self.lock().slots[slot].translator.end_orphan(native);
        for turn in stopped {
            self.settle_interrupted(native, &turn).await;
        }
        Ok(())
    }

    /// Ends a turn Codex did not report the end of.
    async fn settle_interrupted(&self, thread: &str, turn: &str) {
        let frame = json!({ "method": "turn/completed", "params": {
            "threadId": thread,
            "turn": { "id": turn, "status": "interrupted", "items": [], "error": null },
        }});
        let effects = self.receive(frame);
        self.publish(effects.events).await;
    }

    /// Older Codex drops added context when it compacts and only sends it
    /// again when it changes.
    async fn restore_context(
        self: Arc<Self>,
        slot: usize,
        native: String,
        context: Map<String, Value>,
    ) {
        let items: Vec<Value> = context
            .iter()
            .map(|(key, entry)| {
                let value = text(entry, &["value"]);
                let (role, content) = if entry["kind"] == "untrusted" {
                    ("user", format!("<external_{key}>{value}</external_{key}>"))
                } else {
                    ("developer", format!("<{key}>{value}</{key}>"))
                };
                json!({ "type": "message", "role": role,
                        "content": [{ "type": "input_text", "text": content }] })
            })
            .collect();
        let params = json!({ "threadId": native, "items": items });
        let _ = self
            .request_within(slot, "thread/inject_items", params, STOP_CONFIRM)
            .await;
    }

    /// `thread/resume`, unarchiving or waiting out a closing thread once.
    async fn resume_native(
        &self,
        slot: usize,
        native: &str,
        config: &Value,
        mut params: Map<String, Value>,
    ) -> Result<Value, LiveError> {
        params.insert("threadId".into(), json!(native));
        params.insert("excludeTurns".into(), json!(true));
        let params = Value::Object(params);
        let resumed = match self.request(slot, "thread/resume", params.clone()).await {
            Err(LiveError::Refused { message, .. })
                if message.contains("is archived") || message.contains("codex unarchive") =>
            {
                self.request(slot, "thread/unarchive", json!({ "threadId": native }))
                    .await?;
                // Unarchived even if the retried resume fails.
                self.lock().archived.remove(native);
                self.request(slot, "thread/resume", params.clone()).await
            }
            Err(LiveError::Refused { message, .. }) if message.contains("is closing") => {
                let closed = {
                    let mut state = self.lock();
                    state
                        .closing
                        .entry(native.to_string())
                        .or_insert_with(|| watch::channel(false).0)
                        .subscribe()
                };
                let mut closed = closed;
                let _ = tokio::time::timeout(STOP_CONFIRM, closed.wait_for(|closed| *closed)).await;
                self.request(slot, "thread/resume", params.clone()).await
            }
            other => other,
        };
        if resumed.is_ok() {
            self.lock().archived.remove(native);
            self.record_load(native, config, &params);
        }
        resumed
    }

    /// A request about a thread, loading it first when Codex has unloaded it.
    /// No model or folder is sent: Codex resumes with the thread's saved ones,
    /// which also loads that folder's MCP servers.
    async fn on_loaded(
        &self,
        provider_thread: &Value,
        method: &str,
        mut params: Value,
    ) -> Result<Value, LiveError> {
        let native = native_thread_of(provider_thread)?;
        params["threadId"] = json!(native);
        let slot = {
            let state = self.lock();
            Self::slot_of_frame(&state, &params)
        };
        self.ensure_initialized(slot).await?;
        match self.request(slot, method, params.clone()).await {
            Err(LiveError::Refused {
                code: -32600,
                message,
                ..
            }) if message.starts_with("thread not found:") => {
                let app_thread = provider_thread["appThreadId"].as_str();
                // The folder's project config can add servers.
                let read = json!({ "threadId": native, "includeTurns": false });
                let cwd = match self.request(slot, "thread/read", read).await {
                    Ok(response) => response["thread"]["cwd"].clone(),
                    Err(_) => Value::Null,
                };
                let config = self.read_config(slot, &cwd).await;
                let only = json!({ "modelSelection": null, "runtimePolicy": null });
                let resume = self.thread_params(app_thread, &only, &config);
                self.resume_native(slot, &native, &config, resume).await?;
                self.request(slot, method, params).await
            }
            other => other,
        }
    }

    /// Asks for a new subagent thread's model, which its parent's items lack.
    async fn read_child(self: Arc<Self>, slot: usize, native: String) {
        let found = |response: &Value| -> Option<(String, Option<String>)> {
            let model = response["thread"]["model"]
                .as_str()
                .or_else(|| response["model"].as_str())
                .map(str::trim)
                .filter(|model| !model.is_empty())?;
            let effort = response["thread"]["reasoningEffort"]
                .as_str()
                .or_else(|| response["reasoningEffort"].as_str());
            (response["thread"]["id"] == native.as_str())
                .then(|| (model.to_string(), effort.map(String::from)))
        };
        let read = async {
            let params = json!({ "threadId": native, "includeTurns": false });
            let read = self.request_within(slot, "thread/read", params, CHILD_READ_DEADLINE);
            if let Some(selection) = read.await.ok().as_ref().and_then(found) {
                return Some(selection);
            }
            let params = json!({ "threadId": native, "excludeTurns": true });
            let resume = self.request_within(slot, "thread/resume", params, CHILD_READ_DEADLINE);
            resume.await.ok().as_ref().and_then(found)
        };
        let Ok(Some((model, effort))) = tokio::time::timeout(CHILD_READ_DEADLINE, read).await
        else {
            return;
        };
        let events =
            self.lock().slots[slot]
                .translator
                .set_child_model(&native, &model, effort.as_deref());
        self.publish(events).await;
    }

    fn slot_of_frame(state: &State, params: &Value) -> usize {
        params["threadId"]
            .as_str()
            .or_else(|| params["thread"]["id"].as_str())
            .or_else(|| params["conversationId"].as_str())
            .and_then(|thread| state.threads.get(thread).copied())
            .unwrap_or(state.current)
    }

    /// Keeps the books the requests need, beside what the translator does.
    fn track(state: &mut State, slot: usize, method: &str, params: &Value) {
        let thread = params["threadId"].as_str().unwrap_or_default();
        match method {
            "turn/started" => {
                let turn = params["turn"]["id"].as_str().unwrap_or_default();
                state.threads.insert(thread.to_string(), slot);
                state.turns.push(Turn {
                    native_thread_id: thread.to_string(),
                    native_turn_id: turn.to_string(),
                    done: watch::channel(false).0,
                });
            }
            "turn/completed" => {
                let turn = params["turn"]["id"].as_str().unwrap_or_default();
                state.turns.retain(|active| {
                    if active.native_turn_id != turn {
                        return true;
                    }
                    active.done.send_replace(true);
                    false
                });
            }
            "item/started" | "item/completed" => {
                let item = &params["item"];
                let id = item["id"].as_str().unwrap_or_default().to_string();
                if item["type"] == "commandExecution" {
                    let turn = params["turnId"].as_str().unwrap_or_default();
                    let running = &mut state.slots[slot].running;
                    match item["processId"].as_str() {
                        Some(process) if method == "item/started" => {
                            running.insert(
                                id,
                                (thread.to_string(), turn.to_string(), process.to_string()),
                            );
                        }
                        _ if method == "item/completed" => {
                            running.remove(&id);
                        }
                        _ => {}
                    }
                }
            }
            "thread/closed" => {
                state.loaded.remove(thread);
                if let Some(closed) = state.closing.remove(thread) {
                    closed.send_replace(true);
                }
            }
            _ => {}
        }
    }

    /// An approval Ocean answers itself, as Node does.
    fn automatic_decision(
        state: &State,
        slot: usize,
        method: &str,
        params: &Value,
    ) -> Option<Value> {
        let slot = &state.slots[slot];
        let thread = params["threadId"].as_str().unwrap_or_default();
        let policy = &slot.runtime_policy;
        let allowed = |kind: &str| {
            slot.allowances.get(thread).is_some_and(|(mode, kinds)| {
                *mode == text(policy, &["runtimeMode"]) && kinds.contains(kind)
            })
        };
        match method {
            "item/commandExecution/requestApproval" => {
                let no_network = params["networkApprovalContext"].is_null()
                    && params["proposedNetworkPolicyAmendments"]
                        .as_array()
                        .is_none_or(Vec::is_empty);
                if policy["runtimeMode"] == "full-access"
                    && policy.get("approvalPolicy").is_none()
                    && policy.get("sandboxPolicy").is_none()
                    && no_network
                {
                    Some(json!({ "decision": "accept" }))
                } else {
                    allowed("command").then(|| json!({ "decision": "acceptForSession" }))
                }
            }
            "item/fileChange/requestApproval" => {
                allowed("file-change").then(|| json!({ "decision": "acceptForSession" }))
            }
            _ => None,
        }
    }

    fn receive(&self, frame: Value) -> Effects {
        let mut effects = Effects::default();
        let mut state = self.lock();
        let method = frame["method"].as_str().map(String::from);
        let Some(method) = method else {
            // A response to one of our requests.
            let Some(waiter) = frame["id"]
                .as_i64()
                .and_then(|id| state.waiting.remove(&id))
            else {
                return effects;
            };
            let slot = waiter.slot;
            let result = if let Some(error) = frame.get("error").filter(|error| !error.is_null()) {
                Err(LiveError::Refused {
                    method: waiter.method.clone(),
                    code: error["code"].as_i64().unwrap_or(0),
                    message: error["message"].as_str().unwrap_or_default().to_string(),
                })
            } else {
                effects.events = state.slots[slot].translator.handle_frame(&frame);
                if let Some(thread) = frame["result"]["thread"]["id"].as_str() {
                    state.threads.insert(thread.to_string(), slot);
                }
                Ok(frame["result"].clone())
            };
            effects.answer = Some((waiter.answer, result));
            return effects;
        };
        if method == "mcpServer/oauthLogin/completed"
            && let Some(sign_in) = state.sign_ins.get(text(&frame, &["params", "name"]))
        {
            sign_in
                .succeeded
                .send_replace(Some(frame["params"]["success"] == true));
        }
        let params = frame["params"].clone();
        let slot = Self::slot_of_frame(&state, &params);
        let request_id = frame.get("id").cloned();
        if let Some(rpc_id) = &request_id {
            let translated = matches!(
                method.as_str(),
                "item/commandExecution/requestApproval"
                    | "item/fileChange/requestApproval"
                    | "item/tool/requestUserInput"
                    | "mcpServer/elicitation/request"
                    | "item/permissions/requestApproval"
            );
            if !translated {
                // Never answered with a yes: an unknown request is refused.
                effects.replies.push(json!({ "id": rpc_id, "error": {
                    "code": -32601, "message": format!("Ocean does not handle {method}.") } }));
                return effects;
            }
            if let Some(decision) = Self::automatic_decision(&state, slot, &method, &params) {
                effects
                    .replies
                    .push(json!({ "id": rpc_id, "result": decision }));
                return effects;
            }
            if method == "mcpServer/elicitation/request" {
                self.elicitation(&mut state, slot, rpc_id, &frame, &mut effects);
                return effects;
            }
        } else {
            Self::track(&mut state, slot, &method, &params);
            self.note_compaction(&mut state, slot, &method, &params, &mut effects);
        }
        effects.events = state.slots[slot].translator.handle_frame(&frame);
        let translator = &mut state.slots[slot].translator;
        effects.reset_read = translator.take_reset_read().then_some(slot);
        let checks = translator.take_exit_checks();
        effects.exit_checks = checks.into_iter().map(|check| (slot, check)).collect();
        effects.continuation = translator.take_continuation_wait().map(|wait| (slot, wait));
        effects.suggestion = translator.take_suggestion_turn().map(|turn| {
            let thread = text(&frame, &["params", "threadId"]).to_string();
            (slot, thread, turn)
        });
        effects.goals = translator
            .take_goal_actions()
            .into_iter()
            .map(|action| (slot, action))
            .collect();
        effects.budgets = translator
            .take_retry_budgets()
            .into_iter()
            .map(|(turn, notice)| (slot, turn, notice))
            .collect();
        effects.flushes = state.slots[slot]
            .translator
            .take_flushes()
            .into_iter()
            .map(|stream| (slot, stream))
            .collect();
        for child in state.slots[slot].translator.take_child_reads() {
            state.threads.insert(child.clone(), slot);
            effects.child_reads.push((slot, child));
        }
        if let Some(rpc_id) = request_id {
            let request = effects
                .events
                .iter()
                .find(|event| event["type"] == "runtime_request.updated")
                .and_then(|event| event["runtimeRequest"]["id"].as_str());
            if let Some(request) = request {
                let thread = params["threadId"].as_str().unwrap_or_default().to_string();
                let pending = match method.as_str() {
                    "item/tool/requestUserInput" => Pending::Question {
                        rpc_id,
                        ids: params["questions"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .enumerate()
                            .map(|(index, question)| {
                                let native = question["id"].as_str().unwrap_or_default();
                                let ours = match native.trim() {
                                    "" => format!("question-{}", index + 1),
                                    trimmed => trimmed.to_string(),
                                };
                                (ours, native.to_string())
                            })
                            .collect(),
                    },
                    "item/permissions/requestApproval" => Pending::Permissions {
                        rpc_id,
                        asked: params["permissions"].clone(),
                    },
                    "item/fileChange/requestApproval" => Pending::Approval {
                        rpc_id,
                        slot,
                        thread,
                        kind: "file-change",
                    },
                    _ => Pending::Approval {
                        rpc_id,
                        slot,
                        thread,
                        kind: "command",
                    },
                };
                state.requests.insert(request.to_string(), pending);
            }
        }
        effects
    }

    /// Remembers a compaction until its turn ends; injecting mid-turn would
    /// make the turn sample again.
    fn note_compaction(
        &self,
        state: &mut State,
        slot: usize,
        method: &str,
        params: &Value,
        effects: &mut Effects,
    ) {
        let thread = params["threadId"].as_str().unwrap_or_default();
        if method == "item/completed" && params["item"]["type"] == "contextCompaction" {
            state.compacted.insert(thread.to_string());
        }
        // Codex 0.171 began keeping the added context in compacted history.
        let keeps = self
            .version
            .get()
            .is_some_and(|(major, minor, _)| *major > 0 || *minor >= 171);
        if method == "turn/completed"
            && state.compacted.remove(thread)
            && !keeps
            && let Some(context) = state.context.get(thread)
        {
            effects.restore = Some((slot, thread.to_string(), context.clone()));
        }
    }

    /// An MCP server asking the person something. Ocean never answers its own
    /// tools' requests itself.
    fn elicitation(
        &self,
        state: &mut State,
        slot: usize,
        rpc_id: &Value,
        frame: &Value,
        effects: &mut Effects,
    ) {
        let params = &frame["params"];
        let cancel = json!({ "id": rpc_id, "result": { "action": "cancel" } });
        let acceptance = mcp_elicitation::response(params, "accept");
        let in_turn = state.turns.iter().any(|turn| {
            params["turnId"] == turn.native_turn_id.as_str()
                || params["turnId"].is_null()
                    && params["threadId"] == turn.native_thread_id.as_str()
        });
        if acceptance["action"] != "accept" || !in_turn {
            effects.replies.push(cancel);
            return;
        }
        let app_thread_id = state.slots[slot].app_thread_id.clone();
        let own = mcp_elicitation::is_ocean_server(text(params, &["serverName"]))
            .then(|| {
                self.hooks
                    .mcp
                    .find_approval_request(&app_thread_id, text(params, &["message"]))
            })
            .flatten();
        if own.is_none() && state.slots[slot].runtime_policy["runtimeMode"] == "full-access" {
            effects
                .replies
                .push(json!({ "id": rpc_id, "result": acceptance }));
            return;
        }
        // What `acceptAlways` would be saved as, where it can be.
        let server = text(params, &["serverName"]);
        let project = (own.is_none()
            && mcp_elicitation::is_ocean_server(server)
            && state
                .loaded
                .get(text(params, &["threadId"]))
                .is_some_and(|loaded| loaded.ocean_mcp))
        .then(|| mcp_elicitation::persistable_tool(params))
        .flatten()
        .map(|tool| {
            json!({
                "projectId": state.slots[slot].last_turn["appThread"]["projectId"],
                "instanceId": self.config.instance_id,
                "server": server,
                "tool": tool,
            })
        })
        .and_then(|approval| {
            let saved = self.hooks.approvals.saved(&approval)?;
            Some((approval, saved))
        });
        let project = match project {
            Some((_, true)) => {
                effects
                    .replies
                    .push(json!({ "id": rpc_id, "result": acceptance }));
                return;
            }
            Some((approval, false)) => {
                state.slots[slot].translator.offer_project_approval();
                Some(approval)
            }
            None => None,
        };
        effects.events = state.slots[slot].translator.handle_frame(frame);
        let mut request = None;
        for event in &mut effects.events {
            if event["type"] == "turn_item.updated"
                && let Some(own) = &own
                && let Some(item) = event["turnItem"].as_object_mut()
            {
                item.remove("appName");
                if let Some(hooks) = own.get("pushHooks") {
                    item.insert("pushHooks".into(), hooks.clone());
                }
            }
            if event["type"] == "runtime_request.updated" {
                request = event["runtimeRequest"]["id"].as_str().map(String::from);
            }
        }
        match request {
            Some(request) => {
                let pending = Pending::Elicitation {
                    rpc_id: rpc_id.clone(),
                    app_thread_id,
                    request: params.clone(),
                    own: own.is_some(),
                    project,
                };
                state.requests.insert(request, pending);
            }
            None => effects.replies.push(cancel),
        }
    }

    async fn process(self: &Arc<Self>, frame: Value) {
        let effects = {
            let _order = self.order.lock().await;
            let mut effects = self.receive(frame);
            self.send(std::mem::take(&mut effects.events)).await;
            effects
        };
        for (slot, action) in effects.goals {
            let inner = Arc::clone(self);
            match action {
                GoalAction::Grace { serial, thread } => {
                    tokio::spawn(async move { inner.goal_grace(slot, serial, thread).await });
                }
                GoalAction::Orphan {
                    thread,
                    turn,
                    stopping,
                } => {
                    tokio::spawn(async move {
                        inner.stop_orphan(slot, thread, turn, stopping).await;
                    });
                }
            }
        }
        if let Some((slot, thread, turn)) = effects.suggestion {
            let inner = Arc::clone(self);
            tokio::spawn(async move { inner.suggest(slot, thread, turn).await });
        }
        if let Some((slot, wait)) = effects.continuation {
            tokio::spawn(Arc::clone(self).continue_later(slot, wait));
        }
        if let Some(slot) = effects.reset_read {
            tokio::spawn(Arc::clone(self).read_reset(slot));
        }
        for (slot, check) in effects.exit_checks {
            tokio::spawn(Arc::clone(self).settle_exited(slot, check));
        }
        for (slot, turn, notice) in effects.budgets {
            tokio::spawn(Arc::clone(self).expire_retry(slot, turn, notice));
        }
        for (slot, stream) in effects
            .flushes
            .into_iter()
            .filter(|_| self.hooks.text_timers)
        {
            tokio::spawn(Arc::clone(self).flush_later(slot, stream));
        }
        for reply in effects.replies {
            let inner = Arc::clone(self);
            // A program that is not reading must not stop us reading it.
            tokio::spawn(async move {
                let _ = inner.write(&reply).await;
            });
        }
        if let Some((slot, native, context)) = effects.restore {
            tokio::spawn(Arc::clone(self).restore_context(slot, native, context));
        }
        for (slot, child) in effects.child_reads {
            tokio::spawn(Arc::clone(self).read_child(slot, child));
        }
        if let Some((answer, result)) = effects.answer {
            let _ = answer.send(result);
        }
    }

    /// Queues a frame behind an app being captured, or starts one for a tool
    /// call that has an app.
    fn hold(self: &Arc<Self>, frame: &Value) -> bool {
        let Some(thread) = frame["params"]["threadId"]
            .as_str()
            .filter(|_| frame["method"].is_string())
        else {
            return false;
        };
        let Ok(mut held) = self.held.lock() else {
            return false;
        };
        if let Some(queue) = held.get_mut(thread) {
            queue.push_back(frame.clone());
            return true;
        }
        if mcp_app_of(frame).is_none() {
            return false;
        }
        held.insert(thread.to_string(), VecDeque::from([frame.clone()]));
        drop(held);
        tokio::spawn(Arc::clone(self).release_held(thread.to_string()));
        true
    }

    /// Takes a thread's held frames in order, reading each app's page first.
    async fn release_held(self: Arc<Self>, thread: String) {
        loop {
            let next = {
                let Ok(mut held) = self.held.lock() else {
                    return;
                };
                let front = held.get(&thread).and_then(|queue| queue.front().cloned());
                if front.is_none() {
                    held.remove(&thread);
                }
                front
            };
            let Some(mut frame) = next else {
                return;
            };
            if let Some((server, tool, uri)) = mcp_app_of(&frame)
                && let Some(app) = self.read_app(&thread, &server, &tool, &uri).await
            {
                frame["params"]["item"]["oceanMcpApp"] = app;
            }
            self.process(frame).await;
            // Popped only now, so later frames keep queueing behind this one.
            if let Ok(mut held) = self.held.lock()
                && let Some(queue) = held.get_mut(&thread)
            {
                queue.pop_front();
            }
        }
    }

    /// The stored page of a tool's app; a plain tool row is the fallback.
    async fn read_app(&self, thread: &str, server: &str, tool: &str, uri: &str) -> Option<Value> {
        let (slot, app_thread) = {
            let state = self.lock();
            let slot = Self::slot_of_frame(&state, &json!({ "threadId": thread }));
            (slot, state.slots[slot].translator.app_thread_of(thread))
        };
        let params = json!({ "threadId": thread, "server": server, "uri": uri });
        let read = self
            .request_within(slot, "mcpServer/resource/read", params, APP_CAPTURE_TIMEOUT)
            .await;
        match read {
            Ok(response) => {
                (self.hooks.capture_mcp_app)(&app_thread, server, tool, uri, &response["contents"])
            }
            Err(error) => {
                eprintln!("capturing an MCP app of {server} failed: {error}");
                None
            }
        }
    }

    async fn read(self: Arc<Self>, mut lines: Lines) {
        let mut exited = false;
        let reason = loop {
            let line = match lines.next().await {
                Ok(Some(line)) => line,
                Ok(None) => {
                    exited = true;
                    break "Codex app-server exited.".to_string();
                }
                Err(error) => break format!("Codex app-server output could not be read: {error}"),
            };
            if line.trim().is_empty() {
                continue;
            }
            let Ok(frame) = serde_json::from_str::<Value>(&line) else {
                break "Codex app-server sent a line that is not JSON.".to_string();
            };
            self.activity.touch();
            self.hooks.observe(Direction::Received, &frame);
            // Method names starting with `$/` are optional by convention.
            if frame["method"]
                .as_str()
                .is_some_and(|m| m.starts_with("$/"))
            {
                continue;
            }
            if !self.hold(&frame) {
                self.process(frame).await;
            }
        };
        self.flush_all_text().await;
        self.retire(&reason, exited).await;
    }

    /// Text still being gathered is shown before the program's end is told: the
    /// session's release would otherwise drop it.
    async fn flush_all_text(&self) {
        if !self.hooks.text_timers || self.closing.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        let _order = self.order.lock().await;
        let events: Vec<Value> = {
            let mut state = self.lock();
            let mut events = Vec::new();
            for slot in &mut state.slots {
                for stream in [TextStream::Message, TextStream::Reasoning, TextStream::Plan] {
                    events.extend(slot.translator.flush_text(stream));
                }
            }
            events
        };
        self.send(events).await;
    }

    /// Ends the running turns, as Stop does, and the terminals they left.
    async fn interrupt(&self, slot: usize, native: &str, turn: &str) -> Result<(), LiveError> {
        // The turn itself, then turns of subagent threads under this slot.
        let targets: Vec<(String, String, watch::Receiver<bool>)> = {
            let state = self.lock();
            let mut targets: Vec<_> = state
                .turns
                .iter()
                .filter(|active| {
                    active.native_turn_id == turn
                        || (active.native_thread_id != native
                            && state.threads.get(&active.native_thread_id) == Some(&slot))
                })
                .map(|active| {
                    (
                        active.native_thread_id.clone(),
                        active.native_turn_id.clone(),
                        active.done.subscribe(),
                    )
                })
                .collect();
            targets.sort_by_key(|(_, id, _)| id != turn);
            targets
        };
        if !targets.iter().any(|(_, id, _)| id == turn) {
            return Ok(());
        }
        let ids = targets.iter().map(|(_, id, _)| id.clone());
        self.lock().interrupting.extend(ids.clone());
        let stopped = self.stop_turns(slot, turn, &targets).await;
        let mut state = self.lock();
        for id in ids {
            state.interrupting.remove(&id);
        }
        stopped
    }

    async fn stop_turns(
        &self,
        slot: usize,
        turn: &str,
        targets: &[(String, String, watch::Receiver<bool>)],
    ) -> Result<(), LiveError> {
        for (thread, id, _) in targets {
            let sent = self
                .request(
                    slot,
                    "turn/interrupt",
                    json!({ "threadId": thread, "turnId": id }),
                )
                .await;
            // A subagent turn may end on its own while we ask.
            if id == turn {
                sent?;
            }
        }
        let turns: HashSet<&str> = targets.iter().map(|(_, id, _)| id.as_str()).collect();
        self.terminate_terminals(slot, &turns).await?;
        let confirmed = tokio::time::timeout(STOP_CONFIRM, async {
            for (_, _, done) in targets {
                let _ = done.clone().wait_for(|done| *done).await;
            }
        })
        .await;
        self.terminate_terminals(slot, &turns).await?;
        if confirmed.is_err() {
            // Codex did not confirm: settle the turns here, as Node does.
            for (thread, id, done) in targets {
                if !*done.borrow() {
                    self.settle_interrupted(thread, id).await;
                }
            }
        }
        Ok(())
    }

    async fn terminate_terminals(
        &self,
        slot: usize,
        turns: &HashSet<&str>,
    ) -> Result<(), LiveError> {
        let terminals: Vec<(String, String, String)> = {
            let state = self.lock();
            state.slots[slot]
                .running
                .iter()
                .filter(|(_, (_, turn, _))| turns.contains(turn.as_str()))
                .map(|(item, (thread, _, process))| (item.clone(), thread.clone(), process.clone()))
                .collect()
        };
        for (item, thread, process) in terminals {
            let params = json!({ "threadId": thread, "processId": process });
            match self
                .request(slot, "thread/backgroundTerminals/terminate", params)
                .await
            {
                // Unloading a thread ends its terminals.
                Ok(_) => {}
                Err(LiveError::Refused { ref message, .. })
                    if message.contains("thread not found") => {}
                Err(error) => return Err(error),
            }
            self.lock().slots[slot].running.remove(&item);
        }
        Ok(())
    }

    /// The newest turns of a thread, one page at a time, as Node reads them.
    async fn turn_page(
        &self,
        slot: usize,
        native: &str,
        cursor: &Value,
        limit: usize,
    ) -> Result<(Vec<String>, Value), LiveError> {
        let params = json!({
            "threadId": native,
            "cursor": cursor,
            "limit": limit,
            "sortDirection": "desc",
            "itemsView": "summary",
        });
        let page = self.request(slot, "thread/turns/list", params).await?;
        let turns = page["data"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|turn| turn["id"].as_str().map(String::from))
            .collect();
        Ok((turns, page["nextCursor"].clone()))
    }

    /// `revertCodexThreadAfterTurn` and `revertCodexThreadFromKnownTurns`.
    async fn revert(
        &self,
        slot: usize,
        native: &str,
        kept: Option<&str>,
        removed: &[String],
        count: usize,
    ) -> Result<Value, LiveError> {
        let mut cursor = Value::Null;
        let mut seen = Vec::new();
        let mut oldest: Option<String> = None;
        let mut remaining: HashSet<&str> = removed.iter().map(String::as_str).collect();
        loop {
            if seen.contains(&cursor) {
                return Err(LiveError::Invalid(
                    "Thread history pagination repeated a cursor.".into(),
                ));
            }
            seen.push(cursor.clone());
            let limit = if kept.is_some() {
                (count + 1).min(100)
            } else {
                100
            };
            let (turns, next) = self.turn_page(slot, native, &cursor, limit).await?;
            let mut found = false;
            for turn in turns {
                if let Some(kept) = kept {
                    if turn == kept {
                        found = true;
                        break;
                    }
                    oldest = Some(turn);
                } else if remaining.remove(turn.as_str()) {
                    oldest = Some(turn);
                }
            }
            cursor = next;
            if found || (kept.is_none() && (cursor.is_null() || remaining.is_empty())) {
                break;
            }
            if cursor.is_null() {
                return Err(LiveError::Invalid(format!(
                    "Turn {} is not in Codex thread {native}.",
                    kept.unwrap_or_default()
                )));
            }
        }
        match oldest {
            None => {
                let params = json!({ "threadId": native, "includeTurns": false });
                self.request(slot, "thread/read", params).await
            }
            Some(before) => {
                let params = json!({ "threadId": native, "beforeTurnId": before });
                self.request(slot, "thread/revert", params).await
            }
        }
    }
}

impl CodexSession {
    pub(super) async fn open(
        config: ProviderConfig,
        hooks: Hooks,
        input: &Value,
        events: mpsc::Sender<SessionEvent>,
    ) -> Result<Arc<dyn LiveSession>, LiveError> {
        let binary = match config.binary_path.trim() {
            "" => "codex".to_string(),
            path => env::expand_home(path, &env::home_directory(&config.host_environment)),
        };
        let spec = || ProgramSpec {
            max_line: hooks.limits.line,
            write_timeout: hooks.limits.write,
            program: binary.clone(),
            args: Vec::new(),
            environment: environment(&config),
            cwd: Some(config.server_cwd.clone()),
        };
        let spec = ProgramSpec {
            args: arguments(&config, spec(), hooks.limits.initialize).await,
            ..spec()
        };
        let session = HostSession {
            thread_id: text(input, &["threadId"]).to_string(),
            provider_session_id: text(input, &["providerSessionId"]).to_string(),
            cwd: text(input, &["runtimePolicy", "cwd"]).to_string(),
            model: text(input, &["modelSelection", "model"]).to_string(),
        };
        let mut record = Map::new();
        let now = format_ms_iso((hooks.clock)());
        record.insert("id".into(), json!(session.provider_session_id));
        record.insert("driver".into(), json!(DRIVER));
        record.insert("providerInstanceId".into(), json!(config.instance_id));
        record.insert("status".into(), json!("ready"));
        record.insert("cwd".into(), json!(session.cwd));
        record.insert("model".into(), json!(session.model));
        record.insert(
            "capabilities".into(),
            crate::capabilities::codex_provider_capabilities(),
        );
        record.insert("createdAt".into(), json!(now));
        record.insert("updatedAt".into(), json!(now));
        record.insert("lastError".into(), Value::Null);

        let (program, lines) = Program::start(spec, hooks.stderr.clone())?;
        let inner = Arc::new(Inner {
            record: Value::Object(record),
            state: Mutex::new(State {
                next_id: 0,
                waiting: HashMap::new(),
                slots: Vec::new(),
                threads: HashMap::new(),
                current: 0,
                turns: Vec::new(),
                requests: HashMap::new(),
                names: HashMap::new(),
                closing: HashMap::new(),
                archived: HashSet::new(),
                sign_ins: HashMap::new(),
                sign_in_serial: 0,
                restart_loads: HashMap::new(),
                load_serial: 0,
                interrupting: HashSet::new(),
                loaded: HashMap::new(),
                context: HashMap::new(),
                compacted: HashSet::new(),
                skill_names_by_cwd: HashMap::new(),
                stamps: Stamps::new(DRIVER, &config.instance_id),
                ended: None,
                exit: None,
            }),
            order: tokio::sync::Mutex::new(()),
            held: Mutex::default(),
            initialized: tokio::sync::Mutex::new(false),
            closing: std::sync::atomic::AtomicBool::new(false),
            background_compaction: input["backgroundCompaction"] == true,
            version: OnceLock::new(),
            activity: Activity::new(),
            calls: std::sync::atomic::AtomicUsize::new(0),
            program,
            events,
            session,
            hooks,
            config,
        });
        {
            let slot = inner.new_slot(&inner.session.thread_id, input["runtimePolicy"].clone());
            inner.lock().slots.push(slot);
        }
        tokio::spawn(Arc::clone(&inner).read(lines));
        let session = Arc::new(CodexSession { inner });
        if session.inner.hooks.codex_refusal.is_some()
            && let Err(error) = session.inner.ensure_initialized(0).await
        {
            // A failed open is discarded, so the next spawns the updated program.
            let _ = session.close().await;
            return Err(error);
        }
        Ok(session)
    }
}

impl McpApps for CodexSession {
    fn list_tools<'a>(
        &'a self,
        provider_thread: &'a Value,
        server: &'a str,
    ) -> LiveFuture<'a, Vec<Value>> {
        Box::pin(async move {
            let _call = Call::new(&self.inner.calls);
            let params = json!({ "serverName": server, "detail": "toolsAndAuthOnly" });
            let response = self
                .inner
                .on_loaded(provider_thread, "mcpServerStatus/list", params)
                .await?;
            let found = response["data"]
                .as_array()
                .and_then(|data| data.iter().find(|entry| entry["name"] == server));
            Ok(found
                .and_then(|entry| entry["tools"].as_object())
                .map(|tools| tools.values().cloned().collect())
                .unwrap_or_default())
        })
    }

    fn call_tool<'a>(
        &'a self,
        provider_thread: &'a Value,
        server: &'a str,
        tool: &'a str,
        arguments: &'a Value,
    ) -> LiveFuture<'a, Value> {
        Box::pin(async move {
            let _call = Call::new(&self.inner.calls);
            let params = json!({ "server": server, "tool": tool, "arguments": arguments });
            let response = self
                .inner
                .on_loaded(provider_thread, "mcpServer/tool/call", params)
                .await?;
            if !response["content"].is_array() {
                return Err(LiveError::Invalid("the tool result has no content".into()));
            }
            let mut result = json!({ "content": response["content"] });
            for key in ["structuredContent", "_meta"] {
                if let Some(value) = response.get(key) {
                    result[key] = value.clone();
                }
            }
            if response["isError"] == true {
                result["isError"] = json!(true);
            }
            Ok(result)
        })
    }

    fn read_resource<'a>(
        &'a self,
        provider_thread: &'a Value,
        server: &'a str,
        uri: &'a str,
    ) -> LiveFuture<'a, Value> {
        Box::pin(async move {
            let _call = Call::new(&self.inner.calls);
            let params = json!({ "server": server, "uri": uri });
            let response = self
                .inner
                .on_loaded(provider_thread, "mcpServer/resource/read", params)
                .await?;
            if !response["contents"].is_array() {
                return Err(LiveError::Invalid("the resource has no contents".into()));
            }
            Ok(json!({ "contents": response["contents"] }))
        })
    }
}

impl LiveSession for CodexSession {
    fn process_exit(&self) -> Option<(String, String)> {
        self.inner.lock().exit.clone()
    }

    fn provider_session(&self) -> Value {
        let mut record = self.inner.record.clone();
        // What the program is still starting up, as last reported.
        let state = self.inner.lock();
        if let Some((phase, thread)) = state
            .slots
            .iter()
            .find_map(|slot| slot.translator.startup_phase())
        {
            record["startupPhase"] = json!(phase);
            record["startupPhaseThreadId"] = json!(thread);
        }
        record
    }

    fn ensure_thread<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, Value> {
        Box::pin(async move {
            let _call = Call::new(&self.inner.calls);
            let inner = &self.inner;
            let app_thread = text(input, &["threadId"]).to_string();
            let policy = &input["runtimePolicy"];
            let slot = inner.slot_for(&mut inner.lock(), &app_thread, policy);
            inner.ensure_initialized(slot).await?;
            let config = inner.read_config(slot, &policy["cwd"]).await;
            let mut params = inner.thread_params(Some(&app_thread), input, &config);
            let source = if app_thread.starts_with("thread:delegated-task:") {
                "subagent"
            } else {
                "user"
            };
            params.insert("threadSource".into(), json!(source));
            let params = Value::Object(params);
            let response = inner.request(slot, "thread/start", params.clone()).await?;
            named(&response, "thread", "thread/start")?;
            inner.record_load(text(&response, &["thread", "id"]), &config, &params);
            inner.lock().slots[slot]
                .translator
                .model_unreported(text(&response, &["thread", "id"]));
            inner.thread_is_known(slot).await;
            Ok(provider_thread(
                &inner.config,
                &inner.session.provider_session_id,
                &app_thread,
                &response["thread"],
            ))
        })
    }

    fn resume_thread<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, Value> {
        Box::pin(async move {
            let _call = Call::new(&self.inner.calls);
            let inner = &self.inner;
            let stored = &input["providerThread"];
            let native = native_thread_of(stored)?;
            let app_thread = input["threadId"]
                .as_str()
                .or_else(|| stored["appThreadId"].as_str());
            let policy = &input["runtimePolicy"];
            let slot = {
                let mut state = inner.lock();
                let fallback = state.slots[0].app_thread_id.clone();
                let slot = inner.slot_for(&mut state, app_thread.unwrap_or(&fallback), policy);
                state.threads.insert(native.clone(), slot);
                slot
            };
            inner.ensure_initialized(slot).await?;
            let config = inner.read_config(slot, &policy["cwd"]).await;
            let mut params = inner.thread_params(app_thread, input, &config);
            if input.get("restartContinuationRunId").is_some() && !policy.is_null() {
                params.extend(codex_params::load_permissions(policy)?);
            }
            // Codex resumes an active goal's turns right after the answer, so
            // the thread and any restart load are owned before it.
            let (previous, load) = {
                let mut state = inner.lock();
                let translator = &mut state.slots[slot].translator;
                let previous = translator.thread_record(&native).cloned();
                translator.set_thread_record(stored.clone());
                translator.hold_goal_updates(&native);
                (
                    previous,
                    state.plan_restart_load(&native, &input["restartContinuationRunId"]),
                )
            };
            let events = inner.lock().slots[slot].translator.set_resuming(true);
            inner.publish(events).await;
            let resumed = inner.resume_native(slot, &native, &config, params).await;
            let events = inner.lock().slots[slot].translator.set_resuming(false);
            inner.publish(events).await;
            // A reply that names no thread would leave its turns waiting for ever.
            let resumed = resumed.and_then(|response| {
                named(&response, "thread", "thread/resume")?;
                Ok(response)
            });
            let response = match resumed {
                Ok(response) => response,
                Err(error) => {
                    let events = {
                        let mut state = inner.lock();
                        let translator = &mut state.slots[slot].translator;
                        if let Some(previous) = previous {
                            translator.set_thread_record(previous);
                        }
                        translator.release_goal_updates(&native)
                    };
                    inner.publish(events).await;
                    return Err(error);
                }
            };
            if let Some(load) = load
                && let Some(now) = inner.lock().restart_loads.get_mut(&native)
                && now.serial == load
            {
                now.loaded = true;
            }
            let mut record = stored.clone();
            record["providerSessionId"] = json!(inner.session.provider_session_id);
            record["providerInstanceId"] = json!(inner.config.instance_id);
            record["status"] = json!("idle");
            record["nativeThreadRef"] = json!({
                "driver": DRIVER,
                "nativeId": response["thread"]["id"],
                "strength": "strong",
            });
            record["updatedAt"] = iso_from_seconds(&response["thread"]["updatedAt"]);
            let (record, events) = {
                let mut state = inner.lock();
                let translator = &mut state.slots[slot].translator;
                translator.set_thread_record(record.clone());
                let events = translator.release_goal_updates(&native);
                let kept = translator.thread_record(&native).cloned();
                (kept.unwrap_or(record), events)
            };
            inner.publish(events).await;
            Ok(record)
        })
    }

    fn set_thread_title<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, ()> {
        Box::pin(async move {
            let inner = &self.inner;
            let native = native_thread_of(&input["providerThread"])?;
            let slot = {
                let state = inner.lock();
                state.threads.get(&native).copied().unwrap_or(state.current)
            };
            inner
                .apply_name(slot, &native, text(input, &["title"]))
                .await;
            Ok(())
        })
    }

    fn start_turn<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, ()> {
        Box::pin(async move {
            let _call = Call::new(&self.inner.calls);
            self.inner.start_turn(input, false).await
        })
    }

    fn compact_thread<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, ()> {
        Box::pin(async move {
            let _call = Call::new(&self.inner.calls);
            let inner = &self.inner;
            let native = native_thread_of(&input["providerThread"])?;
            let slot = {
                let mut state = inner.lock();
                let slot = inner.slot_for(
                    &mut state,
                    text(input, &["threadId"]),
                    &input["runtimePolicy"],
                );
                state.threads.insert(native.clone(), slot);
                state.slots[slot]
                    .translator
                    .host_mut()
                    .push_turn(turn_from(input));
                slot
            };
            inner.ensure_initialized(slot).await?;
            inner
                .request(slot, "thread/compact/start", json!({ "threadId": native }))
                .await?;
            Ok(())
        })
    }

    fn needs_own_turn(&self, text: &str) -> bool {
        let state = self.inner.lock();
        state
            .skill_names_by_cwd
            .values()
            .any(|skills| codex_params::mentions_codex_skill(text, skills))
    }

    fn upload_feedback<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, Value> {
        Box::pin(async move {
            let _call = Call::new(&self.inner.calls);
            let inner = &self.inner;
            let native = native_thread_of(&input["providerThread"])?;
            let slot = {
                let state = inner.lock();
                state.threads.get(&native).copied().unwrap_or(state.current)
            };
            inner.ensure_initialized(slot).await?;
            let mut params = json!({
                "classification": "bug",
                "includeLogs": true,
                "threadId": native,
            });
            if let Some(reason) = input["reason"]
                .as_str()
                .map(str::trim)
                .filter(|reason| !reason.is_empty())
            {
                params["reason"] = json!(reason);
            }
            let response = inner.request(slot, "feedback/upload", params).await?;
            let Some(feedback_id) = response["threadId"]
                .as_str()
                .map(str::trim)
                .filter(|id| !id.is_empty())
            else {
                return Err(LiveError::Invalid(
                    "Codex feedback upload did not return a threadId.".into(),
                ));
            };
            Ok(json!({ "feedbackId": feedback_id }))
        })
    }

    fn steer_turn<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, ()> {
        Box::pin(async move {
            let _call = Call::new(&self.inner.calls);
            let inner = &self.inner;
            let native = native_thread_of(&input["providerThread"])?;
            let asked = native_turn_id(text(input, &["providerTurnId"]));
            let slot = {
                let state = inner.lock();
                state.threads.get(&native).copied().unwrap_or(state.current)
            };
            // A held run takes the message in its goal's next turn.
            while inner.lock().slots[slot].translator.goal_held(&native) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let turn = {
                let state = inner.lock();
                let latest = state.slots[slot].translator.latest_run_turn(&asked);
                latest.map_or_else(|| asked.clone(), String::from)
            };
            let cwd = {
                let state = inner.lock();
                if !state
                    .turns
                    .iter()
                    .any(|active| active.native_turn_id == turn)
                {
                    return Err(LiveError::Invalid(format!(
                        "Provider turn {} is not active and cannot be steered.",
                        text(input, &["providerTurnId"])
                    )));
                }
                state.slots[slot].runtime_policy["cwd"]
                    .as_str()
                    .map(String::from)
            };
            // Codex loads skills only from turn/start; turn/steer ignores even typed skill items.
            // Declining queues the message as its own turn.
            let steer_text = text(&input["message"], &["text"]);
            if !codex_params::mentioned_skill_names(steer_text).is_empty() {
                let cwds = cwd.as_deref().map_or_else(Vec::new, |c| vec![c]);
                let skills_res = tokio::time::timeout(
                    Duration::from_secs(5),
                    inner.request(slot, "skills/list", json!({ "cwds": cwds })),
                )
                .await;
                if let Ok(Ok(response)) = skills_res {
                    let skills = codex_params::enabled_skill_names(&response);
                    if let Some(dir) = cwd {
                        inner.lock().skill_names_by_cwd.insert(dir, skills.clone());
                    }
                    if codex_params::mentions_codex_skill(steer_text, &skills) {
                        return Err(LiveError::SteerDeclined);
                    }
                }
            }
            let selection = &input["modelSelection"];
            if let Some(tier) = codex_params::service_tier(selection) {
                let params = json!({ "threadId": native, "serviceTier": tier });
                let _ = inner.request(slot, "thread/settings/update", params).await;
            }
            // A steer takes no added context, so notes the thread has not been
            // sent go as quoted user input.
            let unsent: Vec<(String, String)> = {
                let state = inner.lock();
                let sent = state.context.get(&native);
                input["appContext"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|entry| (text(entry, &["key"]), text(entry, &["text"])))
                    .filter(|(key, value)| {
                        sent.and_then(|sent| sent.get(*key))
                            .is_none_or(|entry| entry["value"] != *value)
                    })
                    .map(|(key, value)| (key.to_string(), value.to_string()))
                    .collect()
            };
            let mut codex_input: Vec<Value> = unsent
                .iter()
                .map(|(key, value)| {
                    json!({ "type": "text", "text": format!("<external_{key}>{value}</external_{key}>") })
                })
                .collect();
            let model = text(
                &inner.lock().slots[slot].last_turn,
                &["modelSelection", "model"],
            )
            .to_string();
            codex_input
                .extend(codex_params::input_items(&inner.config, &input["message"], &model).await?);
            let params = json!({
                "clientUserMessageId": input["message"]["messageId"],
                "expectedTurnId": turn,
                "input": codex_input,
                "threadId": native,
            });
            let answered = inner.request(slot, "turn/steer", params).await;
            // Node fails the steer on an answer its schema refuses, too.
            let answered = answered.and_then(|answer| match answer["turnId"].as_str() {
                Some(_) => Ok(()),
                None => Err(LiveError::Invalid(
                    "Codex answered the steer without a turn id.".into(),
                )),
            });
            if let Err(error) = answered {
                let id = text(&input["message"], &["messageId"]).to_string();
                let requeued = input["requeuedIfUnread"] == true;
                let events = inner.lock().slots[slot]
                    .translator
                    .steer_failed(&id, requeued);
                inner.publish(events).await;
                return Err(error);
            }
            inner.lock().slots[slot].last_steer = Some(input["message"].clone());
            if !unsent.is_empty() {
                let mut state = inner.lock();
                let sent = state.context.entry(native).or_default();
                for (key, value) in unsent {
                    sent.insert(key, json!({ "kind": "untrusted", "value": value }));
                }
            }
            Ok(())
        })
    }

    fn interrupt_turn<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, ()> {
        Box::pin(async move {
            let _call = Call::new(&self.inner.calls);
            let inner = &self.inner;
            let native = native_thread_of(&input["providerThread"])?;
            let turn = native_turn_id(text(input, &["providerTurnId"]));
            let slot = {
                let state = inner.lock();
                state.threads.get(&native).copied().unwrap_or(state.current)
            };
            // Waiting to continue, there is no native turn left to stop.
            {
                let _order = inner.order.lock().await;
                let held = inner.lock().slots[slot].translator.holding_retry();
                if held {
                    let events = inner.lock().slots[slot].translator.end_held("interrupted");
                    inner.send(events).await;
                    return Ok(());
                }
            }
            let held = inner.stop_goal(slot, &native).await;
            let turn = {
                let state = inner.lock();
                let latest = state.slots[slot].translator.latest_run_turn(&turn);
                latest.map_or_else(|| turn.clone(), String::from)
            };
            let stopped = if held {
                // The held run's turns have ended; what they left running stops.
                let run = inner.lock().slots[slot].translator.run_turns().to_vec();
                let turns = run.iter().map(String::as_str).collect();
                inner.terminate_terminals(slot, &turns).await
            } else {
                inner.interrupt(slot, &native, &turn).await
            };
            inner.lock().slots[slot].translator.end_goal_stop(&native);
            stopped
        })
    }

    fn end_restart_load<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, ()> {
        Box::pin(async move {
            let _call = Call::new(&self.inner.calls);
            let inner = &self.inner;
            let native = native_thread_of(&input["providerThread"])?;
            let (slot, serial) = {
                let state = inner.lock();
                let slot = state.threads.get(&native).copied().unwrap_or(state.current);
                let load = state
                    .restart_loads
                    .get(&native)
                    .filter(|load| input["runId"] == load.run_id.as_str());
                (slot, load.map(|load| load.serial))
            };
            if let Some(serial) = serial {
                inner.end_restart_load(slot, &native, serial, true).await;
            }
            Ok(())
        })
    }

    fn retry_restart_load(&self, input: &Value) {
        let Ok(native) = native_thread_of(&input["providerThread"]) else {
            return;
        };
        if let Some(load) = self.inner.lock().restart_loads.get_mut(&native)
            && !load.ended
            && input["runId"] == load.run_id.as_str()
        {
            load.run_id = text(input, &["retryRunId"]).to_string();
        }
    }

    fn mcp_apps(&self) -> Option<&dyn McpApps> {
        Some(self)
    }

    fn start_mcp_sign_in<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, Value> {
        Box::pin(async move {
            let _call = Call::new(&self.inner.calls);
            self.inner.start_sign_in(input).await
        })
    }

    fn complete_mcp_sign_in<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, ()> {
        Box::pin(async move {
            let _call = Call::new(&self.inner.calls);
            self.inner.finish_sign_in(input).await
        })
    }

    fn reconnect_mcp<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, ()> {
        Box::pin(async move {
            let _call = Call::new(&self.inner.calls);
            self.inner.reconnect_servers(input).await
        })
    }

    fn fork_thread<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, Value> {
        Box::pin(async move {
            let _call = Call::new(&self.inner.calls);
            self.inner.fork(input).await
        })
    }

    fn unload_thread<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, ()> {
        Box::pin(async move {
            let _call = Call::new(&self.inner.calls);
            let inner = &self.inner;
            let native = native_thread_of(&input["providerThread"])?;
            let slot = {
                let state = inner.lock();
                state.threads.get(&native).copied().unwrap_or(state.current)
            };
            inner.unload(slot, &native, input).await
        })
    }

    fn thread_load_selection(&self, selection: &Value) -> Value {
        // Codex applies effort on each turn; a resume discards it.
        let mut selection = selection.clone();
        if let Some(fields) = selection.as_object_mut() {
            let kept: Vec<Value> = fields
                .remove("options")
                .and_then(|options| match options {
                    Value::Array(options) => Some(options),
                    _ => None,
                })
                .into_iter()
                .flatten()
                .filter(|option| option["id"] != "reasoningEffort")
                .collect();
            if !kept.is_empty() {
                fields.insert("options".into(), Value::Array(kept));
            }
        }
        selection
    }

    fn applies_model_selection(&self) -> bool {
        true
    }

    fn apply_model_selection<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, ()> {
        Box::pin(async move {
            let _call = Call::new(&self.inner.calls);
            let inner = &self.inner;
            let native = native_thread_of(&input["providerThread"])?;
            // A running turn takes only the service tier.
            if let Some(tier) = codex_params::service_tier(&input["modelSelection"]) {
                let slot = {
                    let state = inner.lock();
                    state.threads.get(&native).copied().unwrap_or(state.current)
                };
                let params = json!({ "threadId": native, "serviceTier": tier });
                let _ = inner.request(slot, "thread/settings/update", params).await;
            }
            Ok(())
        })
    }

    fn injects_history(&self) -> bool {
        true
    }

    fn inject_history<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, bool> {
        Box::pin(async move {
            let _call = Call::new(&self.inner.calls);
            let inner = &self.inner;
            let native = native_thread_of(&input["providerThread"])?;
            let slot = {
                let state = inner.lock();
                state.threads.get(&native).copied().unwrap_or(state.current)
            };
            let params = json!({ "threadId": native, "items": input["items"] });
            match inner.request(slot, "thread/inject_items", params).await {
                Ok(_) => Ok(true),
                // Only an unknown method is sure to have changed nothing.
                Err(LiveError::Refused { code: -32601, .. }) => Ok(false),
                Err(error) => Err(error),
            }
        })
    }

    fn respond_to_request<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, ()> {
        Box::pin(async move {
            let _call = Call::new(&self.inner.calls);
            let inner = &self.inner;
            let request = text(input, &["requestId"]).to_string();
            // An approval the person asked to keep and the server could not.
            let mut unsaved = None;
            let reply = {
                let mut state = inner.lock();
                let Some(pending) = state.requests.get(&request) else {
                    return Err(LiveError::Invalid(format!(
                        "No pending Codex runtime request {request}."
                    )));
                };
                let reply = match pending {
                    Pending::Question { rpc_id, ids } => {
                        let answers = input["answers"].as_object().ok_or_else(|| {
                            LiveError::Invalid(format!(
                                "Codex user input request {request} requires answers."
                            ))
                        })?;
                        let answers: Map<String, Value> = answers
                            .iter()
                            .filter_map(|(ours, value)| {
                                let (_, native) = ids.iter().find(|(id, _)| id == ours)?;
                                Some((native.clone(), json!({ "answers": strings(value) })))
                            })
                            .collect();
                        json!({ "id": rpc_id, "result": { "answers": answers } })
                    }
                    Pending::Permissions { rpc_id, asked } => {
                        let decision = input["decision"].as_str().ok_or_else(|| {
                            LiveError::Invalid(format!(
                                "Codex request {request} requires an approval decision."
                            ))
                        })?;
                        let (permissions, scope) = match decision {
                            "accept" => (asked.clone(), "turn"),
                            "acceptForSession" => (asked.clone(), "session"),
                            _ => (json!({}), "turn"),
                        };
                        json!({ "id": rpc_id, "result": {
                            "permissions": permissions, "scope": scope,
                        } })
                    }
                    Pending::Elicitation {
                        rpc_id,
                        app_thread_id,
                        request: asked,
                        own,
                        project,
                    } => {
                        let decision = input["decision"].as_str().ok_or_else(|| {
                            LiveError::Invalid(format!(
                                "Codex mcp-elicitation request {request} requires an approval decision."
                            ))
                        })?;
                        if decision == "acceptAlways"
                            && let Some(approval) = project
                            && !inner.hooks.approvals.save(approval)
                        {
                            unsaved = Some(text(approval, &["tool"]).to_string());
                        }
                        let server = text(asked, &["serverName"]);
                        // Ocean checks its own grant on every call.
                        let kept =
                            decision == "acceptAlways" && mcp_elicitation::is_ocean_server(server);
                        let answer = mcp_elicitation::response(
                            asked,
                            if kept { "accept" } else { decision },
                        );
                        if *own {
                            inner.hooks.mcp.answer_approval_requests(
                                app_thread_id,
                                text(asked, &["message"]),
                                answer["action"] == "accept",
                            );
                        }
                        json!({ "id": rpc_id, "result": answer })
                    }
                    Pending::Approval {
                        rpc_id,
                        slot,
                        thread,
                        kind,
                    } => {
                        let decision = input["decision"].as_str().ok_or_else(|| {
                            LiveError::Invalid(format!(
                                "Codex {kind} request {request} requires an approval decision."
                            ))
                        })?;
                        let (rpc_id, slot, thread, kind) =
                            (rpc_id.clone(), *slot, thread.clone(), *kind);
                        if decision == "acceptForSession" || decision == "acceptAlways" {
                            let slot = &mut state.slots[slot];
                            let mode = text(&slot.runtime_policy, &["runtimeMode"]).to_string();
                            let entry = slot.allowances.entry(thread).or_default();
                            if entry.0 != mode {
                                *entry = (mode, HashSet::new());
                            }
                            entry.1.insert(kind);
                        }
                        let sent = if decision == "acceptAlways" {
                            "acceptForSession"
                        } else {
                            decision
                        };
                        json!({ "id": rpc_id, "result": { "decision": sent } })
                    }
                };
                state.requests.remove(&request);
                reply
            };
            if let Some(tool) = unsaved {
                let notice = {
                    let mut state = inner.lock();
                    let current = state.current;
                    state.slots[current].translator.warn(
                        &format!("mcp-approval-save-failed:{request}"),
                        "Tool approval not saved",
                        &format!(
                            "Approved {tool} for this call only. Ocean couldn't save the project approval and will ask again next time."
                        ),
                    )
                };
                inner.publish(vec![notice]).await;
            }
            inner.write(&reply).await
        })
    }

    fn rollback_thread<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, Value> {
        Box::pin(async move {
            let _call = Call::new(&self.inner.calls);
            let inner = &self.inner;
            let stored = &input["providerThread"];
            let native = native_thread_of(stored)?;
            let all = input["providerThreadTurns"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let terminal = |turn: &Value| {
                !turn["nativeTurnRef"].is_null()
                    && ["completed", "interrupted", "failed", "cancelled"]
                        .contains(&text(turn, &["status"]))
            };
            let target = &input["target"];
            let (removed, head): (Vec<&Value>, Value) = if target["type"] == "provider_turn" {
                let id = text(target, &["providerTurn", "id"]);
                let boundary = all.iter().find(|turn| turn["id"] == id).ok_or_else(|| {
                    LiveError::Invalid(format!(
                        "Cannot roll back to provider turn {id}: it is not in the thread's history."
                    ))
                })?;
                let ordinal = boundary["ordinal"].as_u64().unwrap_or(0);
                (
                    all.iter()
                        .filter(|turn| {
                            turn["ordinal"].as_u64().unwrap_or(0) > ordinal && terminal(turn)
                        })
                        .collect(),
                    target["providerTurn"]["nativeTurnRef"].clone(),
                )
            } else {
                (
                    all.iter().filter(|turn| terminal(turn)).collect(),
                    Value::Null,
                )
            };
            if removed.is_empty() {
                let mut record = stored.clone();
                record["nativeConversationHeadRef"] = head;
                record["status"] = json!("idle");
                return Ok(json!({
                    "providerThread": record, "messages": [], "runtimeRequests": [],
                }));
            }
            let kept = head["nativeId"].as_str().map(String::from);
            let removed_ids: Vec<String> = removed
                .iter()
                .filter_map(|turn| turn["nativeTurnRef"]["nativeId"].as_str())
                .map(String::from)
                .collect();
            if kept.is_none() && removed_ids.is_empty() {
                return Err(LiveError::Invalid(format!(
                    "Cannot roll back Codex thread {native}: no recorded native turn IDs are available for the turns being removed."
                )));
            }
            let slot = {
                let mut state = inner.lock();
                let app_thread = stored["appThreadId"].as_str().map(String::from);
                let fallback = state.slots[0].app_thread_id.clone();
                let slot =
                    inner.slot_for(&mut state, &app_thread.unwrap_or(fallback), &Value::Null);
                state.threads.insert(native.clone(), slot);
                slot
            };
            // Running subagents are stopped before history changes under them.
            let running: Vec<(String, String)> = {
                let state = inner.lock();
                state
                    .turns
                    .iter()
                    .filter(|turn| {
                        turn.native_thread_id != native
                            && state.threads.get(&turn.native_thread_id) == Some(&slot)
                    })
                    .map(|turn| (turn.native_thread_id.clone(), turn.native_turn_id.clone()))
                    .collect()
            };
            for (thread, turn) in running {
                inner.interrupt(slot, &thread, &turn).await?;
            }
            inner.ensure_initialized(slot).await?;
            let params = json!({ "threadId": native, "includeTurns": false });
            let metadata = inner.request(slot, "thread/read", params).await?;
            if metadata["thread"]["historyMode"] != "paginated" {
                return Err(LiveError::Invalid(format!(
                    "Cannot roll back Codex thread {native}: the thread uses legacy history, which Codex 0.156 cannot revert."
                )));
            }
            if metadata["thread"]["status"]["type"] == "notLoaded" {
                let config = inner.read_config(slot, &metadata["thread"]["cwd"]).await;
                let app_thread = stored["appThreadId"].as_str();
                let params = inner.thread_params(app_thread, &Value::Null, &config);
                inner.resume_native(slot, &native, &config, params).await?;
            }
            let response = inner
                .revert(slot, &native, kept.as_deref(), &removed_ids, removed.len())
                .await?;
            let mut record = stored.clone();
            record["nativeThreadRef"] = json!({
                "driver": DRIVER, "nativeId": response["thread"]["id"], "strength": "strong",
            });
            record["nativeConversationHeadRef"] = head;
            record["status"] = json!("idle");
            record["updatedAt"] = iso_from_seconds(&response["thread"]["updatedAt"]);
            Ok(json!({
                "providerThread": record,
                "messages": [],
                "runtimeRequests": [],
                "providerPayload": response["thread"],
            }))
        })
    }

    fn has_pending_background_work(&self) -> bool {
        let state = self.inner.lock();
        state.slots.iter().any(|slot| !slot.running.is_empty())
    }

    fn can_reuse_context_usage(&self, previous: &Value, next: &Value) -> bool {
        // Everything but the reasoning effort has to match.
        let without_effort = |selection: &Value| {
            let options: Vec<&Value> = selection["options"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|option| option["id"] != "reasoningEffort")
                .collect();
            let mut sorted: Vec<String> = options.iter().map(|option| option.to_string()).collect();
            sorted.sort();
            (
                selection["instanceId"].clone(),
                selection["model"].clone(),
                sorted,
            )
        };
        without_effort(previous) == without_effort(next)
    }

    fn has_background_work_for(&self, app_thread_id: &str) -> bool {
        let state = self.inner.lock();
        state
            .slots
            .iter()
            .any(|slot| slot.app_thread_id == app_thread_id && !slot.running.is_empty())
    }

    fn idle_for(&self) -> Option<Duration> {
        let inner = &self.inner;
        let busy = inner.calls.load(std::sync::atomic::Ordering::Acquire) > 0 || {
            let state = inner.lock();
            !state.turns.is_empty() || !state.requests.is_empty()
        };
        (!busy).then(|| inner.activity.quiet())
    }

    fn ended(&self) -> bool {
        self.inner.lock().ended.is_some()
    }

    fn running_processes(&self) -> u32 {
        self.inner.program.running()
    }

    fn process_id(&self) -> u32 {
        self.inner.program.pid
    }

    fn close(&self) -> LiveFuture<'_, ()> {
        Box::pin(async move {
            self.inner
                .closing
                .store(true, std::sync::atomic::Ordering::Release);
            self.inner.program.stop(STOP_GRACE).await;
            self.inner.retire("the session was closed", false).await;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_launch_arguments_and_reads_turn_ids() {
        assert_eq!(
            tokenize(r#"-c "a=\"b c\""  --enable 'x y'"#),
            ["-c", "a=\"b c\"", "--enable", "x y"]
        );
        assert_eq!(
            native_turn_id("provider-turn:provider:codex:native-turn:a%3Ab"),
            "a:b"
        );
    }
}
