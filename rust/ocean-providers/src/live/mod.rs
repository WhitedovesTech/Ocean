//! Live provider sessions: a real program on the other side, spoken to exactly
//! as Node's adapters speak to it, with the recording translators turning what
//! it says into the same `ProviderAdapterEvent` values.
//!
//! Inputs are the values Node passes to its adapter methods (`openSession`,
//! `ensureThread`, `startTurn`, ...) and results are the values it returns, so
//! the orchestrator hands over records it already holds.

pub(crate) mod attachments;
pub use attachments::answer_reference;
pub mod auth;
mod child;
mod claude;
mod claude_chrome;
mod claude_history;
mod claude_memory;
mod claude_launch;
mod claude_settings;
mod claude_tasks;
mod codex;
pub mod codex_audio;
mod codex_mcp;
pub(crate) mod codex_params;
pub mod env;
pub mod install;
pub(crate) mod instructions;
pub mod maintenance;
mod manager;
mod oauth;
pub mod process;
mod stamps;
pub mod status;
mod title;

use std::{
    collections::HashMap,
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde_json::Value;
use tokio::sync::mpsc;

pub(crate) use self::{
    attachments::{MAX_ATTACHMENT_BYTES, MAX_ATTACHMENT_PAGES},
    claude_settings::lenient_json,
};
pub use self::{
    env::Environment,
    manager::{IdleRules, Opened, SessionManager},
    process::ProcessError,
};
pub use crate::claude_catalog::{ClaudeCatalog, CompiledModel};
use crate::{
    acp::AcpSession,
    antigravity::{self, AntigravityFlavor},
    host::UuidSource,
    opencode::{
        OpenCodeServerConfig, OpenCodeSession, server::SharedServer,
        translator::opencode2_capabilities,
    },
};

/// Events waiting to be read. When it is full the program's output is left in
/// its pipe, so memory stays bounded and nothing is lost.
const EVENT_QUEUE: usize = 256;

/// When a session last sent or received anything.
#[derive(Debug)]
pub(super) struct Activity {
    since: Instant,
    last_millis: AtomicU64,
}

impl Activity {
    fn new() -> Self {
        Self {
            since: Instant::now(),
            last_millis: AtomicU64::new(0),
        }
    }

    fn touch(&self) {
        self.last_millis
            .store(self.since.elapsed().as_millis() as u64, Ordering::Relaxed);
    }

    fn quiet(&self) -> Duration {
        let last = Duration::from_millis(self.last_millis.load(Ordering::Relaxed));
        self.since.elapsed().saturating_sub(last)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderKind {
    Codex,
    Claude,
    OpenCode,
    Antigravity,
}

impl ProviderKind {
    /// Node's `ProviderDriverKind`.
    pub fn driver(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claudeAgent",
            Self::OpenCode => "opencode",
            Self::Antigravity => "antigravity",
        }
    }
}

/// One provider instance, as the server holds it.
#[derive(Debug, Clone)]
pub struct ProviderConfig {
    pub kind: ProviderKind,
    pub instance_id: String,
    /// The `binaryPath` setting; empty means the driver's program on PATH.
    pub binary_path: String,
    /// The `launchArgs` setting.
    pub launch_args: String,
    /// Codex's `homePath` setting; empty leaves `CODEX_HOME` alone.
    pub home_path: String,
    /// The server process's own environment.
    pub host_environment: Environment,
    /// The instance's variables; `None` is a secret that was not resolved.
    pub instance_environment: Vec<(String, Option<String>)>,
    pub attachments_dir: PathBuf,
    /// The server's working directory, which Codex starts in.
    pub server_cwd: PathBuf,
    /// Ocean's version, which Codex is told.
    pub client_version: String,
    /// Model names the catalog maps to a slug.
    pub model_aliases: HashMap<String, String>,
    /// The instance's settings as Node holds them, for what a driver reads
    /// besides the fields above: OpenCode's `serverUrl`, `serverPassword` and
    /// `disableBackgroundCompaction`, Antigravity's `authMethod`, Claude's
    /// `customModels`, `autoCompactWindow` and the `reportedModels` of its
    /// last status check.
    pub settings: Value,
}

/// The person's saved approvals of Ocean's MCP tools, by
/// `{projectId, instanceId, server, tool}`: Node's `codexMcpToolApprovals`.
pub trait ToolApprovals: Send + Sync {
    /// Whether the approval is saved; `None` when the tool is not one of
    /// Ocean's, whose approval cannot be kept.
    fn saved(&self, _approval: &Value) -> Option<bool> {
        None
    }
    /// Saves it; false when it could not be.
    fn save(&self, _approval: &Value) -> bool {
        false
    }
}

struct NoApprovals;

impl ToolApprovals for NoApprovals {}

/// The reason a Codex version must not run, if it must not.
pub type CodexRefusal = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// `(model, option)` to the value the model list has chosen.
pub type ListedOption = Arc<dyn Fn(&str, &str) -> Option<String> + Send + Sync>;

/// What the host supplies instead of the clock and random numbers.
#[derive(Clone)]
pub struct Hooks {
    /// The time now in milliseconds since 1970.
    pub clock: Arc<dyn Fn() -> i64 + Send + Sync>,
    pub uuid: Arc<dyn Fn() -> String + Send + Sync>,
    /// The id of a new native Claude session.
    pub session_id: Arc<dyn Fn() -> String + Send + Sync>,
    /// The server's Claude model catalog, read at each turn so a refreshed
    /// manifest applies without a restart.
    pub claude_catalog: Arc<dyn Fn() -> Arc<ClaudeCatalog> + Send + Sync>,
    /// What the instance's model list has chosen for `(model, option)` when
    /// the selection names nothing.
    pub listed_option: ListedOption,
    /// The slug the instance's model list marks as its default.
    pub default_model: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    /// Node's `isSubstantiveReply`: whether a reply reads as an answer.
    pub substantive_reply: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    /// Whether the server's prompt suggestions setting is on, read at each
    /// turn.
    pub prompt_suggestions: Arc<dyn Fn() -> bool + Send + Sync>,
    /// The server's compatibility rules: the reason a Codex version must not
    /// run, if it must not. With it set, a Codex session initializes as it
    /// opens, so a refused program is never used.
    pub codex_refusal: Option<CodexRefusal>,
    /// The token usage of a `thread/sample` Codex answered for a suggestion,
    /// for the usage records the server keeps (Node's `CodexSampleUsage`):
    /// `{instanceId, nativeThreadId, nativeTurnId, model, serviceTier,
    /// response}`.
    pub sample_usage: Arc<dyn Fn(&Value) + Send + Sync>,
    /// Stores the page of a tool that has an app and gives what its row keeps
    /// of it: the app thread, MCP server, tool, `ui://` address and the
    /// resource's contents.
    pub capture_mcp_app: McpAppCapture,
    /// What a chat's agent session says about its provider: `{type: "started",
    /// initialize, configOptions, modes, commands, cwd, resumed}`,
    /// `{type: "commands", commands, cwd}` or `{type: "configOptions",
    /// configOptions}`.
    pub session_report: Arc<dyn Fn(&Value) + Send + Sync>,
    pub approvals: Arc<dyn ToolApprovals>,
    /// The MCP sessions the host mints for its threads.
    pub mcp: Arc<dyn McpSessions>,
    /// Sees every frame in both directions, for protocol logs.
    pub traffic: Option<TrafficObserver>,
    /// Sees the program's diagnostic output.
    pub stderr: Option<process::StderrObserver>,
    /// Whether streaming text is shown while its item is still running. A
    /// comparison with a replay whose clock stands still turns it off.
    pub text_timers: bool,
    pub limits: Limits,
}

pub type McpAppCapture = Arc<dyn Fn(&str, &str, &str, &str, &Value) -> Option<Value> + Send + Sync>;

/// Node's `McpProviderSessions`, as far as the adapters use it.
///
/// A session is Node's `McpProviderSessionConfig` as JSON: `endpoint`,
/// `authorizationHeader`, `browserToolsAvailable`, `capabilities` (a list) and
/// `tools` (`servers`, `disabledSkills`, `disabledAgentMcpServers`,
/// `fingerprint`).
pub trait McpSessions: Send + Sync {
    /// The session a thread's tools run in, if it has one.
    fn read(&self, _thread_id: &str) -> Option<Value> {
        None
    }

    /// The request one of Ocean's own tools is waiting on, if this is it.
    fn find_approval_request(&self, _thread_id: &str, _message: &str) -> Option<Value> {
        None
    }

    /// Passes on the person's answer to such a request.
    fn answer_approval_requests(&self, _thread_id: &str, _message: &str, _approved: bool) {}

    /// Whether one of Ocean's own tools has this name.
    fn is_ocean_tool(&self, _name: &str) -> bool {
        false
    }

    /// A thread's turns run in this provider session from now on.
    fn attached(&self, _thread_id: &str, _provider_session_id: &str) {}

    /// Takes what one of Ocean's own tools gave a thread for this input, for
    /// an agent that reports the call but not its result.
    fn take_tool_result(&self, _thread_id: &str, _tool: &str, _input: &Value) -> Option<Value> {
        None
    }

    /// The provider session ended, and with it what its threads were given.
    fn released(&self, _provider_session_id: &str) {}
}

/// A host that gives threads no tools.
struct NoMcp;

impl McpSessions for NoMcp {}

/// How long, and how much, a program is waited for.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Codex's first answer (`CODEX_INITIALIZE_TIMEOUT`).
    pub initialize: Duration,
    /// Any later Codex request (`CODEX_APP_SERVER_REQUEST_DEADLINE`).
    pub request: Duration,
    /// Claude's first answer (`CLAUDE_BOOT_TIMEOUT`).
    pub boot: Duration,
    /// A later Claude control request.
    pub control: Duration,
    /// How long a provider may keep retrying before the turn is failed
    /// (`PROVIDER_RETRY_BUDGET_MS`).
    pub retry_budget: Duration,
    /// A write the program does not take.
    pub write: Duration,
    /// How long a server shared by an instance's sessions outlives the last one
    /// (`OPENCODE_SERVER_IDLE_TTL`).
    pub server_idle: Duration,
    /// The longest line read from a program.
    pub line: usize,
    /// How long a turn that continues a wake waits for Claude to begin it
    /// (`CLAUDE_WAKE_TURN_START_DEADLINE`).
    pub wake_turn: Duration,
    /// How long a prompt of a driver with an inactivity limit may stay silent
    /// while nothing runs or is asked.
    pub prompt_inactivity: Duration,
    /// How long a loading ACP session may replay nothing (Node's
    /// `startupRequestTimeout`).
    pub acp_load: Duration,
    /// Events held for the host before the program's output is left unread.
    pub events: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            initialize: Duration::from_secs(30),
            request: Duration::from_secs(120),
            boot: Duration::from_secs(180),
            control: Duration::from_secs(60),
            retry_budget: Duration::from_secs(10 * 60),
            write: process::WRITE_TIMEOUT,
            server_idle: Duration::from_secs(30),
            wake_turn: Duration::from_secs(2 * 60),
            prompt_inactivity: Duration::from_secs(15 * 60),
            line: process::MAX_LINE,
            acp_load: Duration::from_secs(90),
            events: EVENT_QUEUE,
        }
    }
}

pub type TrafficObserver = Arc<dyn Fn(Direction, &Value) + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Sent,
    Received,
}

/// The time now in milliseconds since 1970.
pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as i64)
}

impl Default for Hooks {
    fn default() -> Self {
        Self {
            clock: Arc::new(now_ms),
            uuid: Arc::new(random_uuid),
            session_id: Arc::new(random_uuid),
            claude_catalog: Arc::new(ClaudeCatalog::bundled),
            listed_option: Arc::new(|_, _| None),
            default_model: Arc::new(|| None),
            substantive_reply: Arc::new(|text| text.trim().chars().count() >= 120),
            prompt_suggestions: Arc::new(|| false),
            sample_usage: Arc::new(|_| {}),
            capture_mcp_app: Arc::new(|_, _, _, _, _| None),
            session_report: Arc::new(|_| {}),
            codex_refusal: None,
            approvals: Arc::new(NoApprovals),
            mcp: Arc::new(NoMcp),
            traffic: None,
            stderr: None,
            text_timers: true,
            limits: Limits::default(),
        }
    }
}

impl Hooks {
    fn antigravity_defaults(&self) -> antigravity::protocol::Defaults {
        antigravity::protocol::Defaults {
            model: Arc::clone(&self.default_model),
            option: Arc::clone(&self.listed_option),
        }
    }

    fn uuid_source(&self) -> UuidSource {
        UuidSource(Arc::clone(&self.uuid))
    }

    fn observe(&self, direction: Direction, frame: &Value) {
        if let Some(traffic) = &self.traffic {
            traffic(direction, frame);
        }
    }
}

/// A version 4 UUID from the system's random numbers.
pub fn random_uuid() -> String {
    let mut bytes = [0u8; 16];
    if getrandom::fill(&mut bytes).is_err() {
        // Ids only need to be unique; the clock is the fallback.
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos());
        bytes = nanos.to_le_bytes();
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum LiveError {
    #[error(transparent)]
    Process(#[from] ProcessError),
    /// The program answered a request with an error.
    #[error("{method} failed: {message}")]
    Refused {
        method: String,
        code: i64,
        message: String,
    },
    #[error("the provider did not answer {0} in time")]
    Unresponsive(String),
    #[error("the provider session has ended: {0}")]
    Ended(String),
    /// Something Node does that this adapter does not yet do. Nothing was sent.
    #[error("not supported by the Rust adapter yet: {0}")]
    Unsupported(String),
    #[error("{0}")]
    Invalid(String),
    /// Refused so that work still running is not ended; said as it is.
    #[error("{0}")]
    Blocked(String),
    /// The running turn cannot take this message; queue it as the next turn.
    #[error("the provider needs a turn of its own for this message")]
    SteerDeclined,
}

#[derive(Debug, Clone)]
pub enum SessionEvent {
    /// A `ProviderAdapterEvent`, as Node's adapters publish it.
    Provider(Value),
    /// The provider has work for the thread: the host should start the turn it
    /// asked for, as Node's `ProviderContinuationRequests` does.
    ContinuationRequested {
        thread_id: String,
        /// The message's text, when the provider has its own.
        detail: Option<String>,
        /// The thread notification the message carries.
        notification: Option<Value>,
    },
    /// The session is over and cannot be used again. Node fails its event
    /// stream here, and the session manager settles the runs.
    Failed {
        reason: String,
        /// Set when the program exited by itself: " with code 1", or empty.
        exit_status: Option<String>,
    },
}

pub type LiveFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, LiveError>> + Send + 'a>>;

/// Node's optional `mcpApps`: the MCP requests an app's own page may make of
/// the server its tool came from.
pub trait McpApps: Send + Sync {
    /// The server's tools, as the program lists them.
    fn list_tools<'a>(
        &'a self,
        provider_thread: &'a Value,
        server: &'a str,
    ) -> LiveFuture<'a, Vec<Value>>;
    /// Node's `McpAppCallToolResult`.
    fn call_tool<'a>(
        &'a self,
        provider_thread: &'a Value,
        server: &'a str,
        tool: &'a str,
        arguments: &'a Value,
    ) -> LiveFuture<'a, Value>;
    /// `{contents}`.
    fn read_resource<'a>(
        &'a self,
        provider_thread: &'a Value,
        server: &'a str,
        uri: &'a str,
    ) -> LiveFuture<'a, Value>;
}

/// One open provider session: Node's `ProviderAdapterSessionRuntime`. Every
/// provider implements this and [`LiveAdapter`]; the orchestrator and server
/// use nothing else of them.
///
/// Values are Node's own JSON, both ways: each `input` is what Node passes the
/// adapter method of the same name, each result is what it returns, and every
/// [`SessionEvent::Provider`] is a `ProviderAdapterEvent` to hand to ingestion
/// as it is, in the order received.
///
/// - Read the events while calling these: a method that waits for the program
///   cannot finish if the events in front of its answer are never taken.
/// - A method returning means the provider took the request, not that the work
///   is done. A turn is done at its `turn.terminal` event.
/// - `runtime_request.updated` asks the person; answer with
///   `respond_to_request` (`decision` for an approval, `answers` for a
///   question).
/// - [`SessionEvent::ContinuationRequested`]: the provider has work of its own;
///   start the turn that continues the thread.
/// - [`SessionEvent::Failed`]: the session is gone. Fail its runs, close it and
///   open another; later calls return [`LiveError::Ended`].
/// - Keep sessions in a [`SessionManager`], which releases idle ones and ends
///   all of them at shutdown.
pub trait LiveSession: Send + Sync {
    /// The `OrchestrationV2ProviderSession` record.
    fn provider_session(&self) -> Value;
    /// Starts a native thread and gives its `OrchestrationV2ProviderThread`.
    fn ensure_thread<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, Value>;
    /// Loads a stored native thread and gives the updated record.
    fn resume_thread<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, Value>;
    /// Names the native thread.
    fn set_thread_title<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, ()>;
    /// `startTurn` and `resumeTurn`. The model and the modes come with it.
    fn start_turn<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, ()>;
    fn compact_thread<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, ()>;
    fn upload_feedback<'a>(&'a self, _input: &'a Value) -> LiveFuture<'a, Value> {
        Box::pin(async { Err(LiveError::Unsupported("feedback uploads".into())) })
    }
    fn steer_turn<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, ()>;
    /// Node's `normalizeThreadLoadModelSelection`: what of a selection a
    /// loaded thread is bound to. A change in it loads the thread again.
    fn thread_load_selection(&self, selection: &Value) -> Value {
        selection.clone()
    }
    /// Whether `apply_model_selection` exists, as Node's optional
    /// `applyModelSelection`.
    fn applies_model_selection(&self) -> bool {
        false
    }
    /// A model changed while a turn runs: `{providerThread, modelSelection}`.
    fn apply_model_selection<'a>(&'a self, _input: &'a Value) -> LiveFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }
    /// Node's `needsOwnTurn`: whether a steer with this text would be declined.
    fn needs_own_turn(&self, _text: &str) -> bool {
        false
    }
    /// Node's `owesBackgroundWake`: true when background work ended and still owes a wake turn.
    fn owes_background_wake(&self) -> bool {
        false
    }
    fn interrupt_turn<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, ()>;
    /// None for an agent that cannot serve app pages.
    fn mcp_apps(&self) -> Option<&dyn McpApps> {
        None
    }
    /// Starts signing the MCP server `{providerThread, server}` in; gives
    /// `{authorizationUrl}`, null when it already is. An agent that cannot
    /// sign servers in refuses.
    fn start_mcp_sign_in<'a>(&'a self, _input: &'a Value) -> LiveFuture<'a, Value> {
        Box::pin(async { Err(LiveError::Unsupported("MCP sign-in".into())) })
    }
    /// Finishes it with the address the browser came back to, as
    /// `{providerThread, server, callbackUrl}`.
    fn complete_mcp_sign_in<'a>(&'a self, _input: &'a Value) -> LiveFuture<'a, ()> {
        Box::pin(async { Err(LiveError::Unsupported("MCP sign-in".into())) })
    }
    /// Reconnects the signed-in server `{providerThread, server}`.
    fn reconnect_mcp<'a>(&'a self, _input: &'a Value) -> LiveFuture<'a, ()> {
        Box::pin(async { Err(LiveError::Unsupported("MCP sign-in".into())) })
    }
    /// The run `{providerThread, runId}` that a restart cut off is over, so
    /// the goal loaded for it pauses: Node's `endRestartLoad`.
    fn end_restart_load<'a>(&'a self, _input: &'a Value) -> LiveFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }
    /// The cut-off run is retried as `{providerThread, runId, retryRunId}`.
    fn retry_restart_load(&self, _input: &Value) {}
    /// Lets go of one thread on a session that stays open, as when the host
    /// detaches it. The input is `{providerThread, archive?, awaitClosed?}`.
    fn unload_thread<'a>(&'a self, _input: &'a Value) -> LiveFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }
    /// Asks the running workflow `{providerThread, taskId}` to stop.
    fn stop_task<'a>(&'a self, _input: &'a Value) -> LiveFuture<'a, ()> {
        Box::pin(async { Err(LiveError::Unsupported("stopping a task".into())) })
    }
    /// Stops one of the thread's native subagents. Gives its `{status,
    /// completedAt, result}`, or nothing when it has since been resumed.
    fn stop_subagent<'a>(&'a self, _input: &'a Value) -> LiveFuture<'a, Option<Value>> {
        Box::pin(async { Err(LiveError::Unsupported("stopping a subagent".into())) })
    }
    /// Answers an approval or a question named by `requestId`.
    fn respond_to_request<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, ()>;
    fn rollback_thread<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, Value>;
    /// Branches a thread, at a provider turn or as it is, and gives the new
    /// thread's `OrchestrationV2ProviderThread`.
    fn fork_thread<'a>(&'a self, _input: &'a Value) -> LiveFuture<'a, Value> {
        Box::pin(async { Err(LiveError::Unsupported("forking a thread".into())) })
    }
    /// Work that outlives its turn, which idle cleanup must not end.
    fn has_pending_background_work(&self) -> bool;
    /// Node's `hasPendingBackgroundWorkForThread`, for a session that serves
    /// several threads.
    fn has_background_work_for(&self, _app_thread_id: &str) -> bool {
        self.has_pending_background_work()
    }
    /// How the program exited, if it did: Node's exit status (" with code 1")
    /// and what the program printed, which picks the advice shown.
    fn process_exit(&self) -> Option<(String, String)> {
        None
    }
    /// Node's `getModelContextWindow`: the window of a model selection, when
    /// the provider knows it before a turn reports usage.
    fn model_context_window(&self, _selection: &Value) -> Option<i64> {
        None
    }
    /// Node's `canReuseContextUsage`: whether usage one selection reported
    /// still holds after moving to another.
    fn can_reuse_context_usage(&self, _previous: &Value, _next: &Value) -> bool {
        false
    }
    /// Whether `inject_history` exists, as Node's optional `injectHistory`.
    fn injects_history(&self) -> bool {
        false
    }
    /// Node's `injectHistory`, with `{providerThread, items}` where `items` are
    /// Node's `historyResponseItems`. False when the program cannot.
    fn inject_history<'a>(&'a self, _input: &'a Value) -> LiveFuture<'a, bool> {
        Box::pin(async { Ok(false) })
    }
    /// How long nothing has happened; `None` while a turn, a request or a call
    /// is open.
    fn idle_for(&self) -> Option<Duration>;
    /// Whether a new session can take up the thread where this one left it.
    fn resumes_after_restart(&self) -> bool {
        true
    }
    /// The driver's own idle time, instead of [`IdleRules`]'.
    fn idle_timeout(&self) -> Option<Duration> {
        None
    }
    /// Whether background work stops with the session's process, so releasing
    /// the session would kill it.
    fn background_work_ends_with_process(&self) -> bool {
        true
    }
    /// Whether the session can no longer be used.
    fn ended(&self) -> bool;
    /// Processes of this session that are still running.
    fn running_processes(&self) -> u32;
    fn process_id(&self) -> u32;
    /// Ends the program and everything it started.
    fn close(&self) -> LiveFuture<'_, ()>;
}

/// An open session and where its events arrive.
pub type OpenedSession = (Arc<dyn LiveSession>, mpsc::Receiver<SessionEvent>);

/// One configured provider instance for the life of the server: Node's
/// `ProviderAdapter`. See [`LiveSession`] for the contract of what it opens.
pub trait LiveAdapter: Send + Sync {
    /// The host's MCP sessions, which hear when a session ends.
    fn mcp(&self) -> Option<Arc<dyn McpSessions>> {
        None
    }

    fn instance_id(&self) -> &str;
    /// Node's `ProviderDriverKind`.
    fn driver(&self) -> &'static str;
    /// The adapter's `OrchestrationV2ProviderCapabilities`.
    fn capabilities(&self) -> Value;
    /// Opens a session from the value of Node's `openSession` call. Events are
    /// queued up to [`Limits::events`]; a full queue stops reading the program.
    fn open_session<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, OpenedSession>;
    /// Ends what the instance keeps between sessions. The host calls this after
    /// [`SessionManager::shutdown`].
    fn shutdown(&self) -> LiveFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    /// Node's `generateThreadTitle`: `request` holds its input, and for Claude
    /// the `titleDirectory` it runs in.
    fn generate_title<'a>(&'a self, _request: &'a Value) -> LiveFuture<'a, String> {
        Box::pin(async {
            Err(LiveError::Invalid(
                "This provider cannot write titles in the Rust server yet.".to_string(),
            ))
        })
    }
    /// Node's `generateBranchName`, before it is formatted.
    fn generate_branch_name<'a>(&'a self, _request: &'a Value) -> LiveFuture<'a, String> {
        Box::pin(async {
            Err(LiveError::Invalid(
                "This provider cannot name branches in the Rust server yet.".to_string(),
            ))
        })
    }

    /// A reply in the shape of `schema` to `prompt`, outside any session.
    fn generate_text<'a>(
        &'a self,
        _request: &'a Value,
        _prompt: &'a str,
        _schema: &'a str,
    ) -> LiveFuture<'a, Value> {
        Box::pin(async {
            Err(LiveError::Invalid(
                "This provider cannot write text in the Rust server yet.".to_string(),
            ))
        })
    }
}

/// A new folder in the temporary directory that only this user reads.
fn private_temporary_folder(path: &std::path::Path) -> std::io::Result<()> {
    let mut folder = std::fs::DirBuilder::new();
    folder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut folder, 0o700);
    folder.create(path)
}

/// The `agy` an instance runs and the private profile it runs in, as a config
/// the ACP session can start, with the profile's folder.
pub(crate) async fn antigravity_launch(
    config: ProviderConfig,
) -> Result<(ProviderConfig, PathBuf), LiveError> {
    let state_dir = config
        .attachments_dir
        .parent()
        .ok_or_else(|| LiveError::Invalid("No state folder.".into()))?
        .to_path_buf();
    if let Some(issue) = status::antigravity_auth_issue(&config) {
        return Err(LiveError::Invalid(issue.into()));
    }
    let environment =
        antigravity::install::environment(&config.host_environment, &config.instance_environment);
    let executable = antigravity::install::resolve(
        state_dir.parent().unwrap_or(&state_dir),
        &config.binary_path,
        &environment,
        &config.client_version,
    )
    .await
    .map_err(LiveError::Invalid)?;
    let profile = status::antigravity_profile_directory(&state_dir, &config.instance_id);
    let helper = std::env::current_exe().map_err(|error| LiveError::Invalid(error.to_string()))?;
    let environment = antigravity::profile::prepare(
        &profile,
        &environment,
        &antigravity::profile::Auth::of(&config),
        &helper,
    )
    .map_err(LiveError::Invalid)?;
    let mut launch = config;
    launch.binary_path = executable.path;
    launch.launch_args = String::new();
    launch.host_environment = environment;
    launch.instance_environment = Vec::new();
    Ok((launch, profile))
}

/// The adapter of any provider. What it has learned, and a server its sessions
/// share, outlive them.
pub struct ProviderInstance {
    config: ProviderConfig,
    hooks: Hooks,
    claude: Arc<std::sync::Mutex<claude::Memory>>,
    opencode: OnceLock<Arc<SharedServer>>,
}

impl ProviderInstance {
    pub fn new(config: ProviderConfig, hooks: Hooks) -> Self {
        Self {
            config,
            hooks,
            claude: Arc::default(),
            opencode: OnceLock::new(),
        }
    }

    /// The one OpenCode server this instance's sessions and text share.
    fn shared_opencode(&self) -> &Arc<SharedServer> {
        self.opencode.get_or_init(|| {
            SharedServer::new(opencode_config(&self.config), self.hooks.limits.server_idle)
        })
    }

    fn writer<'a>(
        &'a self,
        defaults: &'a crate::antigravity::protocol::Defaults,
    ) -> title::Writer<'a> {
        title::Writer {
            config: &self.config,
            defaults,
            opencode: (self.config.kind == ProviderKind::OpenCode).then(|| self.shared_opencode()),
        }
    }

    /// Opens a session from the value of Node's `openSession` call.
    pub async fn open(&self, input: &Value) -> Result<OpenedSession, LiveError> {
        let (events, receiver) = mpsc::channel(self.hooks.limits.events.max(1));
        let (config, hooks) = (self.config.clone(), self.hooks.clone());
        let session: Arc<dyn LiveSession> = match config.kind {
            ProviderKind::Codex => codex::CodexSession::open(config, hooks, input, events).await?,
            ProviderKind::Claude => {
                let memory = Arc::clone(&self.claude);
                claude::ClaudeSession::open(config, hooks, memory, input, events).await?
            }
            ProviderKind::OpenCode => {
                let server = Arc::clone(self.shared_opencode());
                let session =
                    OpenCodeSession::open(&server, &config.instance_id, hooks, input, events)
                        .await?;
                session.read_attachments_with(config);
                session
            }
            ProviderKind::Antigravity => {
                let base = config
                    .attachments_dir
                    .parent()
                    .and_then(std::path::Path::parent)
                    .map(antigravity::install::managed_directory);
                let (config, profile) = antigravity_launch(config).await?;
                let mut flavor = AntigravityFlavor::default();
                flavor.chat = true;
                let managed = base.is_some_and(|base| {
                    std::path::Path::new(&config.binary_path).starts_with(base)
                });
                let action = if managed {
                    "Update it in Antigravity setup".to_string()
                } else {
                    format!(
                        "Update the Antigravity executable at {}",
                        config.binary_path
                    )
                };
                flavor.version_check = Some((action, config.client_version.clone()));
                flavor.defaults = Some(hooks.antigravity_defaults());
                flavor.auth_method = antigravity::profile::Auth::of(&config).method;
                flavor.profile_dir = Some(profile);
                flavor.client_file_reads = true;
                flavor.system_prompt_append = Some(instructions::PULL_REQUEST_LINKING.to_string());
                flavor.eager_mcp_servers = vec!["ocean".to_string()];
                flavor.prompt_suggestions = input["initialTurnAllowsPromptSuggestions"] == true
                    && (hooks.prompt_suggestions)();
                AcpSession::open(config, hooks, Arc::new(flavor), input, events).await?
            }
        };
        Ok((session, receiver))
    }
}

impl LiveAdapter for ProviderInstance {
    fn mcp(&self) -> Option<Arc<dyn McpSessions>> {
        Some(Arc::clone(&self.hooks.mcp))
    }

    fn instance_id(&self) -> &str {
        &self.config.instance_id
    }

    fn driver(&self) -> &'static str {
        self.config.kind.driver()
    }

    fn capabilities(&self) -> Value {
        match self.config.kind {
            ProviderKind::Codex => crate::capabilities::codex_provider_capabilities(),
            ProviderKind::Claude => crate::capabilities::claude_provider_capabilities(),
            ProviderKind::OpenCode => opencode2_capabilities(),
            ProviderKind::Antigravity => crate::capabilities::antigravity_provider_capabilities(),
        }
    }

    fn open_session<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, OpenedSession> {
        Box::pin(self.open(input))
    }

    fn generate_text<'a>(
        &'a self,
        request: &'a Value,
        prompt: &'a str,
        schema: &'a str,
    ) -> LiveFuture<'a, Value> {
        Box::pin(async move {
            let scratch = std::env::temp_dir().join(format!("ocean-text-{}", random_uuid()));
            tokio::fs::create_dir_all(&scratch)
                .await
                .map_err(|error| LiveError::Invalid(error.to_string()))?;
            let catalog = (self.hooks.claude_catalog)();
            let reply = title::structured(
                self.writer(&self.hooks.antigravity_defaults()),
                request["threadSource"].as_str(),
                &catalog,
                &scratch,
                request,
                prompt,
                schema,
            )
            .await;
            if let Err(error) = tokio::fs::remove_dir_all(&scratch).await {
                eprintln!("removing generated text's temporary files failed: {error}");
            }
            reply.map_err(|error| LiveError::Invalid(error.to_string()))
        })
    }

    fn generate_title<'a>(&'a self, request: &'a Value) -> LiveFuture<'a, String> {
        Box::pin(async move {
            let scratch = std::env::temp_dir().join(format!("ocean-title-{}", random_uuid()));
            tokio::fs::create_dir_all(&scratch)
                .await
                .map_err(|error| LiveError::Invalid(error.to_string()))?;
            let catalog = (self.hooks.claude_catalog)();
            let defaults = self.hooks.antigravity_defaults();
            let title = title::generate(self.writer(&defaults), &catalog, &scratch, request).await;
            if let Err(error) = tokio::fs::remove_dir_all(&scratch).await {
                eprintln!("removing a title's temporary files failed: {error}");
            }
            title.map_err(|error| LiveError::Invalid(error.to_string()))
        })
    }

    fn generate_branch_name<'a>(&'a self, request: &'a Value) -> LiveFuture<'a, String> {
        Box::pin(async move {
            let scratch = std::env::temp_dir().join(format!("ocean-title-{}", random_uuid()));
            tokio::fs::create_dir_all(&scratch)
                .await
                .map_err(|error| LiveError::Invalid(error.to_string()))?;
            let catalog = (self.hooks.claude_catalog)();
            let defaults = self.hooks.antigravity_defaults();
            let name =
                title::generate_branch(self.writer(&defaults), &catalog, &scratch, request).await;
            if let Err(error) = tokio::fs::remove_dir_all(&scratch).await {
                eprintln!("removing a branch name's temporary files failed: {error}");
            }
            name.map_err(|error| LiveError::Invalid(error.to_string()))
        })
    }

    fn shutdown(&self) -> LiveFuture<'_, ()> {
        Box::pin(async move {
            if let Some(server) = self.opencode.get() {
                server.close().await;
            }
            Ok(())
        })
    }
}

fn opencode_config(config: &ProviderConfig) -> OpenCodeServerConfig {
    let setting = |name: &str| {
        config.settings[name]
            .as_str()
            .unwrap_or_default()
            .to_string()
    };
    OpenCodeServerConfig {
        binary_path: config.binary_path.clone(),
        server_url: setting("serverUrl"),
        server_password: setting("serverPassword"),
        directory: config.server_cwd.to_string_lossy().into_owned(),
        host_environment: config.host_environment.clone(),
        instance_environment: config.instance_environment.clone(),
        disable_background_compaction: config.settings["disableBackgroundCompaction"] == true,
    }
}

/// Node's `tokenizeCliArgs`: words split by spaces, quotes keep them together.
pub(crate) fn tokenize(input: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    let mut started = false;
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        match quote {
            Some(open) if c == open => quote = None,
            Some('"') if c == '\\' && matches!(chars.peek(), Some('"' | '\\' | '$' | '`')) => {
                word.extend(chars.next());
            }
            Some(_) => word.push(c),
            None if c == '"' || c == '\'' => {
                quote = Some(c);
                started = true;
            }
            None if c.is_whitespace() => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            None => {
                word.push(c);
                started = true;
            }
        }
    }
    if started {
        words.push(word);
    }
    words
}

fn text<'a>(value: &'a Value, path: &[&str]) -> &'a str {
    let mut current = value;
    for key in path {
        current = &current[*key];
    }
    current.as_str().unwrap_or_default()
}
