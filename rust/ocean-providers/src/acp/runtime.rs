//! Reusable ACP session runtime implementing `crate::live::LiveSession`.
//!
//! Works with any strict ACP agent via `GenericAcpFlavor`, and with dedicated
//! first-party flavors (Antigravity, and future Qwen Code / Cursor / Devin
//! flavors) via `AcpFlavor`.

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{
        Arc, Mutex, OnceLock, RwLock, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, oneshot};

use super::{
    elicitation::{ElicitationForm, parse_elicitation_form},
    flavor::{AcpFlavor, CancelBehavior, GenericAcpFlavor, ResumeMethod},
    instructions::{
        AcpInstructionState, build_runtime_instructions, wrap_prompt_with_instructions,
    },
    jsonrpc::{IncomingRequest, JsonRpcConnection, JsonRpcInbound},
    mcp::{self, McpOffer},
    policy::{
        AcpChangedPaths, AcpPermissionDisposition, AcpRuntimePolicy,
        acp_changed_paths_of_tool_call, acp_permission_disposition, merge_acp_changed_paths,
    },
    session_config::{
        AcpModelOption, AcpSessionModeState, acp_provider_option_descriptors,
        extract_model_config_id, extract_models, is_acp_thought_level_option,
        parse_session_mode_state,
    },
    steer::{Queued, SteerBoundary, Update},
};
use crate::{
    coalescer::ProviderTextDeltaCoalescer,
    ids,
    live::{
        Hooks, LiveError, LiveFuture, LiveSession, ProviderConfig, SessionEvent, attachments,
        env::{Environment, merge_instance, with_vendor_cli_path},
        process::ProgramSpec,
        tokenize,
    },
    prompt_suggestion,
};

const STARTUP_TIMEOUT: Duration = Duration::from_secs(90);
const CANCEL_TIMEOUT: Duration = Duration::from_secs(15);
const DELTA_FLUSH_MS: u64 = 50;
const ACP_AUTH_REQUIRED_CODE: i64 = -32000;
/// How long a silent prompt is looked at again, so a host that slept is noticed.
const INACTIVITY_SLICE: Duration = Duration::from_secs(60);
const HOST_SLEEP_TOLERANCE: Duration = Duration::from_secs(10);
/// Node's `ACP_DEFERRED_FINALIZE_DEBOUNCE`, `ACP_OPEN_REPLY_QUIET_LIMIT` and
/// Antigravity's `postSettleCommandHold`.
const FINALIZE_QUIET: Duration = Duration::from_secs(3);
const OPEN_REPLY_QUIET: Duration = Duration::from_secs(2 * 60);
const BACKGROUND_HOLD: Duration = Duration::from_secs(30 * 60);
/// The `session/update` kinds that show a prompt is being worked on.
const PROMPT_ACTIVITY: [&str; 12] = [
    "agent_message",
    "agent_message_chunk",
    "agent_thought",
    "agent_thought_chunk",
    "tool_call",
    "tool_call_update",
    "tool_call_content_chunk",
    "terminal_output_chunk",
    "terminal_update",
    "plan",
    "plan_update",
    "plan_removed",
];

/// What a sent prompt ran into.
struct Prompt {
    /// Its place among the turn's prompts; a later one carries the turn on.
    number: u64,
    /// The prompt before it, whose answer is counted first.
    previous: Option<tokio::task::JoinHandle<()>>,
    provider_turn_id: String,
    session_id: String,
    baseline: i64,
    reply: Result<oneshot::Receiver<Result<Value, LiveError>>, LiveError>,
}

#[derive(Debug, Clone)]
struct PendingPermission {
    rpc_id: Value,
    request: Value,
    is_flavor_user_input: bool,
    provider_thread_id: String,
    provider_turn_id: String,
    thread_id: String,
    node_id: String,
    item_id: String,
}

#[derive(Debug, Clone)]
struct PendingElicitation {
    rpc_id: Value,
    form: ElicitationForm,
    provider_thread_id: String,
    provider_turn_id: String,
    thread_id: String,
    node_id: String,
    item_id: String,
}

#[derive(Debug, Clone)]
enum PendingRequest {
    Permission(PendingPermission),
    Elicitation(PendingElicitation),
}

#[derive(Debug, Clone)]
struct SubagentState {
    call_id: String,
    child_thread_id: String,
    prompt: String,
    title: String,
    model: Option<String>,
    status: String,
    ordinal: u64,
    started_at: String,
}

#[derive(Debug)]
struct ActiveTurn {
    thread_id: String,
    run_id: String,
    run_ordinal: u64,
    provider_turn_ordinal: u64,
    attempt_id: String,
    root_node_id: String,
    provider_thread_id: String,
    provider_turn_id: String,
    native_turn_id: String,
    native_session_id: String,
    assistant_text: String,
    assistant_started_at: Option<String>,
    assistant_emitted: bool,
    assistant_seq: u64,
    reasoning_text: String,
    reasoning_started_at: Option<String>,
    reasoning_emitted: bool,
    reasoning_seq: u64,
    elicitation_seq: u64,
    plan_id: Option<String>,
    plan_started_at: Option<String>,
    plan_steps: Vec<Value>,
    item_ordinals: HashMap<String, u64>,
    subagents: HashMap<String, SubagentState>,
    has_subagents: bool,
    tool_calls: HashMap<String, ToolState>,
    app_thread: Value,
    started_at: String,
    cancelling: bool,
    /// What the agent counted for the prompts of this turn.
    usage: Option<Value>,
    /// The number of the latest prompt sent, and the task waiting for it.
    prompts: u64,
    waiting: Option<tokio::task::JoinHandle<()>>,
    boundary: Option<Box<dyn SteerBoundary>>,
    /// Messages sent during the turn that the agent has not begun to answer.
    pending_steers: Vec<String>,
    reply_complete: bool,
    /// The message id the open reply's chunks carry.
    assistant_source_id: Option<String>,
    /// The last closed reply's turn item.
    last_reply: Option<Value>,
    /// The prompt has ended, and the turn stays open for background work.
    answered: bool,
    /// Whether a reply is being written: `usage_update` closes it.
    reply_open: bool,
    /// Counts news of the answered turn, so only a quiet one is closed.
    news: u64,
}

impl ActiveTurn {
    fn resolve_ordinal(&mut self, native_item_id: &str) -> u64 {
        if let Some(&ord) = self.item_ordinals.get(native_item_id) {
            return ord;
        }
        let ord = self.provider_turn_ordinal * 100 + (self.item_ordinals.len() as u64) + 1;
        self.item_ordinals.insert(native_item_id.to_string(), ord);
        ord
    }
}

/// The native id of the reply being written, as `openTextSegment` names it: the
/// agent's message id where it sends one.
fn assistant_native_id(turn: &ActiveTurn) -> String {
    let segment = match turn.assistant_source_id.as_deref() {
        Some(message) => format!("message:{message}"),
        None => turn.assistant_seq.to_string(),
    };
    format!(
        "{}:turn:{}:assistant:{segment}",
        turn.native_session_id, turn.provider_turn_ordinal
    )
}

fn scoped_native_id(instance_id: &str, native_id: &str) -> String {
    format!("provider-instance:{}:{native_id}", ids::encode(instance_id))
}

fn provider_thread_id_for(driver: &str, instance_id: &str, session_id: &str) -> String {
    ids::join(
        "provider-thread",
        &[
            "provider",
            driver,
            "provider-instance",
            instance_id,
            "native-thread",
            session_id,
        ],
    )
}

fn map_plan_status(raw: Option<&str>) -> &'static str {
    match raw {
        Some("completed" | "done") => "completed",
        Some("in_progress" | "inProgress" | "running") => "running",
        _ => "pending",
    }
}

fn acp_request_kind(tool_kind: Option<&str>) -> &'static str {
    match tool_kind {
        Some("execute") => "command",
        Some("edit" | "delete" | "move") => "file_change",
        Some("read" | "search") => "file_read",
        _ => "command",
    }
}

#[derive(Debug, Clone)]
struct ToolState {
    tool_call_id: String,
    kind: Option<String>,
    title: Option<String>,
    status: String,
    raw_input: Value,
    raw_output: Option<Value>,
    content: Option<Value>,
    locations: Option<Value>,
    changed_paths: AcpChangedPaths,
    ordinal: u64,
    started_at: String,
}

struct RuntimeState {
    provider_session: Value,
    provider_session_id: String,
    instance_id: String,
    initialize_result: Value,
    native_session_id: Option<String>,
    provider_thread: Option<Value>,
    model_config_id: Option<String>,
    config_options: Vec<Value>,
    mode_state: Option<AcpSessionModeState>,
    /// The selection, interaction mode and runtime mode the session was last set up for.
    configured: Option<(Value, String, String)>,
    /// The mode and mode options to go back to when plan mode is left.
    native_build: Option<NativeBuild>,
    models: Vec<AcpModelOption>,
    available_commands: Vec<Value>,
    runtime_policy: AcpRuntimePolicy,
    active_turn: Option<ActiveTurn>,
    pending_requests: HashMap<String, PendingRequest>,
    background_tool_ids: HashSet<String>,
    prompt_instruction_state: Option<AcpInstructionState>,
    prompt_runtime_instructions: Option<String>,
    last_activity: Instant,
    /// When the running prompt last showed progress.
    prompt_progress: Instant,
    next_turn_ordinal: u64,
    ended: bool,
    cwd: Option<String>,
    thread_id: Option<String>,
    /// What the agent said with no turn open, for the turn that follows it up.
    wake: Vec<Value>,
    wake_requested: bool,
    /// What the agent asked with no turn open, shown in the follow-up turn.
    held_requests: Vec<IncomingRequest>,
    /// The turn a suggested next prompt belongs to: the last one sent.
    prompted: Option<Value>,
    text_coalescer: ProviderTextDeltaCoalescer,
    reasoning_coalescer: ProviderTextDeltaCoalescer,
}

/// Reusable ACP session instance implementing `LiveSession`.
pub struct AcpSession {
    /// The agent process, replaced when it has to be restarted.
    conn: RwLock<Arc<JsonRpcConnection>>,
    /// Which process `conn` is, so news of an earlier one is ignored.
    generation: AtomicU64,
    restart_required: AtomicBool,
    launch: Launch,
    me: OnceLock<Weak<AcpSession>>,
    flavor: Arc<dyn AcpFlavor>,
    hooks: Hooks,
    config: ProviderConfig,
    state: Arc<Mutex<RuntimeState>>,
    events: mpsc::Sender<SessionEvent>,
    ended_flag: Arc<AtomicBool>,
    turn_cancel_wait: Arc<Mutex<Option<oneshot::Sender<()>>>>,
    request_timeout: Duration,
}

/// How the agent is started, and started again.
pub(crate) struct Launch {
    pub program: String,
    pub args: Vec<String>,
    pub environment: Environment,
    pub cwd: Option<PathBuf>,
    pub client_version: String,
}

/// Starts the agent, introduces this client and signs in.
pub(crate) async fn connect(
    launch: &Launch,
    hooks: &Hooks,
    flavor: &Arc<dyn AcpFlavor>,
) -> Result<
    (
        Arc<JsonRpcConnection>,
        mpsc::Receiver<JsonRpcInbound>,
        Value,
    ),
    LiveError,
> {
    let stderr_flavor = Arc::clone(flavor);
    let host_stderr = hooks.stderr.clone();
    let stderr_error = Arc::new(Mutex::new(None::<LiveError>));
    let stderr_error_slot = Arc::clone(&stderr_error);
    let stderr_obs = Some(Arc::new(move |text: &str| {
        if let Some(obs) = &host_stderr {
            obs(text);
        }
        if let Err(err) = stderr_flavor.on_stderr(text)
            && let Ok(mut guard) = stderr_error_slot.lock()
            && guard.is_none()
        {
            *guard = Some(err);
        }
    }) as Arc<dyn Fn(&str) + Send + Sync>);

    let (conn, inbound) = JsonRpcConnection::spawn(
        ProgramSpec {
            max_line: hooks.limits.line,
            write_timeout: hooks.limits.write,
            program: launch.program.clone(),
            args: launch.args.clone(),
            environment: launch.environment.clone(),
            cwd: launch.cwd.clone(),
        },
        stderr_obs,
        hooks.traffic.clone(),
    )?;

    let client_info = flavor.client_info(&launch.client_version).to_json();
    let mut client_caps = flavor.client_capabilities();
    if let Some(obj) = client_caps.as_object_mut() {
        let session = obj.entry("session").or_insert_with(|| json!({}));
        session["notices"] = json!({});
        session["compaction"] = json!({});
    }
    // Node sends the version 2 shape beside this one, which keeps only
    // what that version's schema names.
    let mut newer = Map::new();
    if !client_caps["session"]["promptSuggestions"].is_null() {
        newer.insert("session".into(), json!({ "promptSuggestions": {} }));
    }
    if client_caps["auth"]["terminal"] == true {
        newer.insert("auth".into(), json!({ "terminal": {} }));
    }
    for field in ["elicitation", "_meta"] {
        if !client_caps[field].is_null() {
            newer.insert(field.into(), client_caps[field].clone());
        }
    }
    let init_params = json!({
        "protocolVersion": 2,
        "info": client_info.clone(),
        "capabilities": newer,
        "clientCapabilities": client_caps,
        "clientInfo": client_info,
    });
    let initialize_result = conn
        .request("initialize", init_params, STARTUP_TIMEOUT)
        .await?;

    if let Some(err) = stderr_error.lock().ok().and_then(|mut g| g.take()) {
        conn.close().await;
        return Err(err);
    }

    if flavor.authenticate_eagerly()
        && let Some(method_id) = select_auth_method(
            &initialize_result,
            flavor.auth_method_id(&initialize_result).as_deref(),
        )
    {
        conn.request(
            "authenticate",
            json!({ "methodId": method_id }),
            STARTUP_TIMEOUT,
        )
        .await?;
    }
    Ok((conn, inbound, initialize_result))
}

/// Factory for opening ACP sessions with any `AcpFlavor`.
pub struct AcpInstance {
    config: ProviderConfig,
    hooks: Hooks,
    flavor: Arc<dyn AcpFlavor>,
}

impl AcpInstance {
    pub fn new(config: ProviderConfig, hooks: Hooks, flavor: Arc<dyn AcpFlavor>) -> Self {
        Self {
            config,
            hooks,
            flavor,
        }
    }

    pub fn generic(config: ProviderConfig, hooks: Hooks) -> Self {
        Self::new(config, hooks, Arc::new(GenericAcpFlavor))
    }

    pub async fn open(
        &self,
        input: &Value,
    ) -> Result<(Arc<AcpSession>, mpsc::Receiver<SessionEvent>), LiveError> {
        let (tx, rx) = mpsc::channel(self.hooks.limits.events.max(1));
        let session = AcpSession::open(
            self.config.clone(),
            self.hooks.clone(),
            Arc::clone(&self.flavor),
            input,
            tx,
        )
        .await?;
        Ok((session, rx))
    }
}

/// The first text-only suggestion that can be offered; empty withdraws the
/// last one, since accepting inserts plain text.
fn suggested_text(turn: &Value, suggestions: &Value) -> String {
    let blocks = suggestions
        .as_array()
        .into_iter()
        .flatten()
        .find_map(|one| {
            let blocks = one["prompt"].as_array()?;
            blocks
                .iter()
                .all(|block| block["type"] == "text")
                .then_some(blocks)
        });
    blocks
        .and_then(|blocks| {
            let text: String = blocks
                .iter()
                .filter_map(|block| block["text"].as_str())
                .collect();
            prompt_suggestion::offerable(turn, &text)
        })
        .unwrap_or_default()
}

/// A version 2 agent names a config option `configId`; Node reads it as the
/// `id` of version 1.
fn version_one_options(message: &Value) -> Value {
    let mut message = message.clone();
    if let Some(options) = message
        .get_mut("configOptions")
        .and_then(Value::as_array_mut)
    {
        for option in options {
            if option.get("id").is_none()
                && let Some(id) = option.get("configId").cloned()
            {
                option["id"] = id;
            }
        }
    }
    message
}

/// Node's `negotiatedCapabilities`: what the agent's `initialize` reply adds.
fn negotiated_capabilities(flavor: &dyn AcpFlavor, initialize: &Value) -> Value {
    let mut capabilities = flavor.capabilities();
    let loads = initialize["agentCapabilities"]["loadSession"] == true;
    capabilities["threads"]["canReadThreadSnapshot"] = json!(loads);
    capabilities["checkpointing"]["providerCanReadConversationSnapshot"] = json!(loads);
    capabilities["tools"]["supportsMcpTools"] = json!(true);
    capabilities["turns"]["supportsNativeGoals"] = json!(false);
    if flavor.steers_with_prompt(initialize) {
        capabilities["turns"]["supportsActiveSteering"] = json!(true);
    }
    capabilities
}

/// Node's `acpPerTurnPromptUsage`. Antigravity's input count leaves out what
/// it read from cache.
fn turn_token_usage(usage: Option<&Value>, subagents: bool, status: &str, gemini: bool) -> Value {
    let Some(usage) = usage else {
        return json!({
            "usageScope": "main_agent",
            "usageStatus": "unavailable",
            "hasSubagents": subagents,
        });
    };
    let count = |key: &str| usage[key].as_u64();
    let cached = count("cachedReadTokens");
    let input = count("inputTokens").unwrap_or(0) + cached.filter(|_| gemini).unwrap_or(0);
    let output = count("outputTokens").unwrap_or(0);
    let mut out = json!({
        "usageScope": "main_agent",
        "usageStatus": if status == "completed" { "complete" } else { "partial" },
        "hasSubagents": subagents,
        "inputTokens": input,
        "outputTokens": output,
    });
    // A part never exceeds what it is part of.
    let cached = cached.map(|cached| cached.min(input));
    if let Some(cached) = cached {
        out["cachedInputTokens"] = json!(cached);
    }
    if let Some(written) = count("cachedWriteTokens") {
        out["cacheCreationTokens"] = json!(written.min(input - cached.unwrap_or(0)));
    }
    if let Some(thought) = count("thoughtTokens") {
        out["reasoningTokens"] = json!(thought.min(output));
    }
    out
}

/// Node's `addAcpUsage`: the counts of every prompt of a turn.
fn add_usage(total: Option<Value>, usage: &Value) -> Option<Value> {
    if !usage.is_object() {
        return total;
    }
    let Some(mut total) = total else {
        return Some(usage.clone());
    };
    for (key, value) in usage.as_object().into_iter().flatten() {
        if let Some(value) = value.as_u64() {
            total[key] = json!(total[key].as_u64().unwrap_or(0) + value);
        }
    }
    Some(total)
}

/// This server's program, which also relays stdio to its MCP endpoint.
fn own_program() -> String {
    std::env::current_exe()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn now_iso(hooks: &Hooks) -> String {
    let ms = (hooks.clock)();
    format_unix_ms(ms)
}

fn format_unix_ms(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000);
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let hour = sod / 3600;
    let minute = (sod % 3600) / 60;
    let second = sod % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// Howard Hinnant's civil-from-days algorithm (UTC, proleptic Gregorian).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}

fn select_auth_method(initialize_result: &Value, preferred: Option<&str>) -> Option<String> {
    let methods = initialize_result
        .get("authMethods")
        .and_then(Value::as_array)?;
    if let Some(pref) = preferred.map(str::trim).filter(|s| !s.is_empty()) {
        return methods
            .iter()
            .find(|m| m.get("id").and_then(Value::as_str) == Some(pref))
            .and_then(|m| m.get("id").and_then(Value::as_str))
            .map(String::from);
    }
    methods
        .iter()
        .find(|m| {
            let t = m.get("type").and_then(Value::as_str);
            t.is_none() || t == Some("agent")
        })
        .and_then(|m| m.get("id").and_then(Value::as_str))
        .map(String::from)
}

/// The option id Node gives a mode the user picked by hand.
const SESSION_MODE_OPTION_ID: &str = "_ocean/session-mode";

struct NativeBuild {
    mode: Option<String>,
    options: Vec<(String, Value)>,
}

fn is_mode_option(option: &Value) -> bool {
    option["category"] == "mode" && option["type"] == "select"
}

fn is_plan_mode(id: &str) -> bool {
    let name = id.rsplit('#').next().unwrap_or(id);
    name == "plan" || name == "architect"
}

/// The values of a select option, whether or not they are grouped.
fn choices(option: &Value) -> Vec<&str> {
    option["options"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|entry| match entry["options"].as_array() {
            Some(group) => group.iter().filter_map(|c| c["value"].as_str()).collect(),
            None => entry["value"].as_str().into_iter().collect::<Vec<_>>(),
        })
        .collect()
}

fn runtime_policy_from_input(input: &Value, fallback_cwd: Option<&str>) -> AcpRuntimePolicy {
    let policy = input.get("runtimePolicy");
    let runtime_mode = policy
        .and_then(|p| p.get("runtimeMode"))
        .and_then(Value::as_str)
        .unwrap_or("approval-required")
        .to_string();
    let cwd = policy
        .and_then(|p| p.get("cwd"))
        .and_then(Value::as_str)
        .or(fallback_cwd)
        .map(String::from);
    let approval_policy = policy.and_then(|p| p.get("approvalPolicy")).cloned();
    let sandbox_policy = policy.and_then(|p| p.get("sandboxPolicy")).cloned();
    let extra_roots = policy
        .and_then(|p| p.get("workspace"))
        .and_then(|w| w.get("extraRoots"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    AcpRuntimePolicy {
        runtime_mode,
        cwd,
        approval_policy,
        sandbox_policy,
        extra_roots,
    }
}

fn pick_permission_option_id(request: &Value, decision: &str) -> Option<String> {
    let options = request.get("options").and_then(Value::as_array)?;
    let wanted_kinds: &[&str] = match decision {
        "accept" => &["allow_once", "allow_always"],
        "acceptForSession" | "acceptAlways" => &["allow_always", "allow_once"],
        "decline" => &["reject_once", "reject_always"],
        _ => return None,
    };
    for kind in wanted_kinds {
        if let Some(id) = options
            .iter()
            .find(|opt| opt.get("kind").and_then(Value::as_str) == Some(*kind))
            .and_then(|opt| opt.get("optionId").and_then(Value::as_str))
            .filter(|s| !s.trim().is_empty())
        {
            return Some(id.to_string());
        }
    }
    None
}

fn map_tool_status(raw: Option<&str>) -> &'static str {
    match raw {
        Some("pending") => "pending",
        Some("in_progress" | "inProgress" | "running") => "running",
        Some("completed" | "done" | "succeeded") => "completed",
        Some("failed" | "error") => "failed",
        Some("cancelled" | "canceled") => "interrupted",
        _ => "running",
    }
}

fn format_tool_output(tool_call: &ToolState) -> Option<String> {
    if let Some(content) = tool_call.content.as_ref().and_then(Value::as_array) {
        let mut texts = Vec::new();
        for entry in content {
            if entry.get("type").and_then(Value::as_str) == Some("content")
                && let Some(text) = entry
                    .get("content")
                    .and_then(|c| c.get("text"))
                    .and_then(Value::as_str)
            {
                texts.push(text.to_string());
            } else if entry.get("type").and_then(Value::as_str) == Some("diff")
                && let Some(path) = entry.get("path").and_then(Value::as_str)
            {
                texts.push(path.to_string());
            }
        }
        if !texts.is_empty() {
            return Some(texts.join("\n"));
        }
    }
    tool_call.raw_output.as_ref().map(|v| match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    })
}

/// Bytes an agent reports as a list of numbers.
fn byte_text(value: &Value) -> Option<String> {
    let entries = value.as_array().filter(|entries| !entries.is_empty())?;
    let bytes: Option<Vec<u8>> = entries
        .iter()
        .map(|entry| entry.as_i64().map(|number| number as u8))
        .collect();
    Some(String::from_utf8_lossy(&bytes?).into_owned()).filter(|text| !text.is_empty())
}

/// Node's `textFromUnknown`: the text an agent's tool output holds.
fn text_from_unknown(value: &Value) -> Option<String> {
    if let Some(text) = value.as_str() {
        return Some(text.to_string());
    }
    if let Some(text) = byte_text(value) {
        return Some(text);
    }
    if let Some(entries) = value.as_array() {
        let parts: Vec<String> = entries
            .iter()
            .filter_map(text_from_unknown)
            .filter(|text| !text.is_empty())
            .collect();
        return (!parts.is_empty()).then(|| parts.join("\n"));
    }
    let record = value.as_object()?;
    for key in [
        "output_for_prompt",
        "stdout",
        "stderr",
        "output",
        "combinedOutput",
        "combined_output",
        "content",
        "text",
        "message",
    ] {
        let Some(direct) = record.get(key) else {
            continue;
        };
        if let Some(text) = direct.as_str().filter(|text| !text.is_empty()) {
            let stderr = (key == "stdout")
                .then(|| record.get("stderr").and_then(Value::as_str))
                .flatten()
                .filter(|text| !text.is_empty());
            return Some(match stderr {
                Some(stderr) if text.ends_with('\n') => format!("{text}{stderr}"),
                Some(stderr) => format!("{text}\n{stderr}"),
                None => text.to_string(),
            });
        }
        if let Some(text) = text_from_unknown(direct).filter(|text| !text.is_empty()) {
            return Some(text);
        }
    }
    record
        .get("Result")
        .or_else(|| record.get("result"))
        .filter(|result| result.is_object())
        .and_then(text_from_unknown)
}

fn extract_text_from_content(content: &Value) -> Option<String> {
    if let Some(text) = content.get("text").and_then(Value::as_str) {
        return Some(text.to_string());
    }
    if let Some(arr) = content.as_array() {
        let joined: String = arr
            .iter()
            .filter_map(|item| item.get("text").and_then(Value::as_str))
            .collect();
        if !joined.is_empty() {
            return Some(joined);
        }
    }
    None
}

impl AcpSession {
    pub async fn open(
        config: ProviderConfig,
        hooks: Hooks,
        flavor: Arc<dyn AcpFlavor>,
        input: &Value,
        events: mpsc::Sender<SessionEvent>,
    ) -> Result<Arc<Self>, LiveError> {
        let env = with_vendor_cli_path(merge_instance(
            &config.host_environment,
            &config.instance_environment,
        ));
        let cwd = input
            .get("runtimePolicy")
            .and_then(|p| p.get("cwd"))
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .or_else(|| Some(config.server_cwd.clone()));
        let program = if !config.binary_path.trim().is_empty() {
            config.binary_path.trim().to_string()
        } else {
            return Err(LiveError::Invalid(format!(
                "binaryPath is required for ACP driver {}",
                flavor.driver()
            )));
        };
        let mut args = tokenize(&config.launch_args);
        if args.is_empty() {
            args = flavor.launch_args(&env);
        }
        let mut environment = env;
        if let Some(session) = input["threadId"]
            .as_str()
            .and_then(|thread| hooks.mcp.read(thread))
        {
            let launcher = config
                .attachments_dir
                .parent()
                .and_then(mcp::write_call_launcher);
            environment.extend(mcp::process_environment(
                &session,
                &own_program(),
                launcher.as_deref(),
            ));
        }
        let launch = Launch {
            program,
            args,
            environment,
            cwd: cwd.clone(),
            client_version: config.client_version.clone(),
        };
        let (conn, inbound, initialize_result) = connect(&launch, &hooks, &flavor).await?;

        let now = now_iso(&hooks);
        let provider_session_id = input
            .get("providerSessionId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| format!("provider-session:{}", (hooks.uuid)()));
        let provider_session = json!({
            "id": provider_session_id,
            "driver": flavor.driver(),
            "providerInstanceId": config.instance_id,
            "status": "ready",
            "cwd": cwd.as_ref().map(|p| p.to_string_lossy().into_owned()),
            "capabilities": negotiated_capabilities(flavor.as_ref(), &initialize_result),
            "createdAt": now,
            "updatedAt": now,
        });

        let runtime_policy =
            runtime_policy_from_input(input, cwd.as_ref().and_then(|p| p.to_str()));
        let state = Arc::new(Mutex::new(RuntimeState {
            provider_session,
            provider_session_id,
            instance_id: config.instance_id.clone(),
            initialize_result,
            native_session_id: None,
            provider_thread: None,
            model_config_id: None,
            config_options: Vec::new(),
            mode_state: None,
            configured: None,
            native_build: None,
            models: Vec::new(),
            available_commands: Vec::new(),
            runtime_policy,
            active_turn: None,
            pending_requests: HashMap::new(),
            background_tool_ids: HashSet::new(),
            prompt_instruction_state: None,
            prompt_runtime_instructions: None,
            last_activity: Instant::now(),
            prompt_progress: Instant::now(),
            next_turn_ordinal: 1,
            ended: false,
            cwd: cwd.as_ref().and_then(|p| p.to_str()).map(String::from),
            thread_id: input["threadId"].as_str().map(String::from),
            prompted: None,
            wake: Vec::new(),
            wake_requested: false,
            held_requests: Vec::new(),
            text_coalescer: ProviderTextDeltaCoalescer::new(DELTA_FLUSH_MS),
            reasoning_coalescer: ProviderTextDeltaCoalescer::new(DELTA_FLUSH_MS),
        }));

        let request_timeout = hooks.limits.request;
        let session = Arc::new(Self {
            conn: RwLock::new(conn),
            generation: AtomicU64::new(0),
            restart_required: AtomicBool::new(false),
            launch,
            me: OnceLock::new(),
            flavor,
            hooks,
            config,
            state,
            events,
            ended_flag: Arc::new(AtomicBool::new(false)),
            turn_cancel_wait: Arc::new(Mutex::new(None)),
            request_timeout,
        });

        let _ = session.me.set(Arc::downgrade(&session));
        tokio::spawn(Arc::clone(&session).inbound_loop(0, inbound));

        let flush_session = Arc::clone(&session);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(DELTA_FLUSH_MS));
            loop {
                interval.tick().await;
                if flush_session.ended() {
                    break;
                }
                flush_session.flush_coalesced_deltas().await;
            }
        });

        Ok(session)
    }

    fn conn(&self) -> Arc<JsonRpcConnection> {
        match self.conn.read() {
            Ok(conn) => Arc::clone(&conn),
            Err(poisoned) => Arc::clone(&poisoned.into_inner()),
        }
    }

    /// Returns the models advertised by the ACP session so far.
    pub fn models(&self) -> Vec<AcpModelOption> {
        self.state
            .lock()
            .map(|s| s.models.clone())
            .unwrap_or_default()
    }

    /// Returns normalized option descriptors (`sessionConfig.ts`).
    pub fn option_descriptors(&self) -> Vec<Value> {
        self.state
            .lock()
            .map(|s| acp_provider_option_descriptors(&s.config_options, s.mode_state.as_ref()))
            .unwrap_or_default()
    }

    /// Switches a session config option via `session/set_config_option`.
    pub async fn set_config_option(
        &self,
        config_id: &str,
        value: Value,
    ) -> Result<Value, LiveError> {
        let session_id = self
            .state
            .lock()
            .ok()
            .and_then(|s| s.native_session_id.clone())
            .ok_or_else(|| LiveError::Invalid("no active ACP session".into()))?;
        let mut params = json!({ "sessionId": session_id, "configId": config_id, "value": value });
        // Version 2 says what kind of value it is.
        if self
            .state
            .lock()
            .is_ok_and(|st| st.initialize_result.get("info").is_some())
        {
            params["type"] = json!(if params["value"].is_boolean() {
                "boolean"
            } else {
                "id"
            });
        }
        let resp = self
            .conn()
            .request("session/set_config_option", params, self.request_timeout)
            .await?;
        self.apply_config_update_from_response(&resp);
        Ok(resp)
    }

    fn mode_state(&self) -> Option<AcpSessionModeState> {
        self.state.lock().ok()?.mode_state.clone()
    }

    fn config_options(&self) -> Vec<Value> {
        self.state
            .lock()
            .map(|st| st.config_options.clone())
            .unwrap_or_default()
    }

    /// Node's `setMode`: a `category: "mode"` config option when there is one,
    /// `session/set_mode` for agents that only list `modes`.
    async fn choose_mode(&self, mode_id: &str) -> Result<(), LiveError> {
        let modes = self.mode_state();
        let mode_id = &self.flavor.session_mode(mode_id, modes.as_ref());
        if modes
            .as_ref()
            .is_some_and(|modes| modes.current_mode_id == *mode_id)
        {
            return Ok(());
        }
        let option = self.config_options().into_iter().find(is_mode_option);
        let id = option.as_ref().and_then(|option| option["id"].as_str());
        if id.is_none() && modes.is_some() {
            return self.set_mode(mode_id).await;
        }
        self.set_config_option(id.unwrap_or("mode"), json!(mode_id))
            .await?;
        if let Ok(mut st) = self.state.lock()
            && let Some(modes) = &mut st.mode_state
        {
            modes.current_mode_id = mode_id.clone();
        }
        Ok(())
    }

    /// Sets an option the session lists, unless it already has that value or
    /// does not offer it.
    async fn choose_option(&self, id: &str, value: &Value) -> Result<(), LiveError> {
        let options = self.config_options();
        let Some(option) = options.iter().find(|option| option["id"] == id) else {
            return Ok(());
        };
        if option["currentValue"] == *value
            || (option["type"] == "select"
                && value
                    .as_str()
                    .is_some_and(|value| !choices(option).contains(&value)))
        {
            return Ok(());
        }
        self.set_config_option(id, value.clone()).await?;
        Ok(())
    }

    /// Node's `configureSession`: before a turn, when the model selection, the
    /// interaction mode or the runtime mode changed since the last one.
    async fn configure_session(&self, input: &Value) -> Result<(), LiveError> {
        let policy = &input["runtimePolicy"];
        let selection = input["modelSelection"].clone();
        let interaction = policy["interactionMode"].as_str().unwrap_or("default");
        let runtime = policy["runtimeMode"]
            .as_str()
            .unwrap_or("approval-required");
        let wanted = (selection, interaction.to_string(), runtime.to_string());
        if self
            .state
            .lock()
            .is_ok_and(|st| st.configured.as_ref() == Some(&wanted))
        {
            return Ok(());
        }
        self.switch_to(input).await;
        let selections = input["modelSelection"]["options"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let mut chosen_mode = None;
        for selection in &selections {
            let Some(id) = selection["id"].as_str() else {
                continue;
            };
            if id == SESSION_MODE_OPTION_ID {
                chosen_mode = selection["value"].as_str();
            } else {
                self.choose_option(id, &selection["value"]).await?;
            }
        }
        let policy_mode = self.flavor.policy_mode(runtime);
        if let Some(mode) = &policy_mode {
            self.choose_mode(mode).await?;
        }
        if let Some(mode) = chosen_mode
            && self
                .mode_state()
                .is_some_and(|modes| modes.available_modes.iter().any(|m| m.id == mode))
        {
            self.choose_mode(mode).await?;
        }
        let modes = self.mode_state();
        let plan_options: Vec<Value> = self
            .config_options()
            .into_iter()
            .filter(|option| {
                option["type"] == "select"
                    && matches!(
                        option["category"].as_str(),
                        Some("mode" | "collaboration_mode")
                    )
            })
            .collect();
        if interaction == "plan" {
            if let Ok(mut st) = self.state.lock() {
                st.native_build.get_or_insert_with(|| NativeBuild {
                    mode: modes.as_ref().map(|modes| modes.current_mode_id.clone()),
                    options: plan_options
                        .iter()
                        .filter_map(|option| {
                            Some((
                                option["id"].as_str()?.to_string(),
                                option["currentValue"].clone(),
                            ))
                        })
                        .collect(),
                });
            }
            let plan = modes
                .as_ref()
                .and_then(|modes| modes.available_modes.iter().find(|m| is_plan_mode(&m.id)));
            if let Some(plan) = plan {
                self.choose_mode(&plan.id).await?;
            }
            for option in &plan_options {
                if let Some(id) = option["id"].as_str()
                    && let Some(plan) = choices(option).into_iter().find(|c| is_plan_mode(c))
                {
                    self.choose_option(id, &json!(plan)).await?;
                }
            }
        } else if let Some(build) = self
            .state
            .lock()
            .ok()
            .and_then(|mut st| st.native_build.take())
        {
            if policy_mode.is_none()
                && let Some(mode) = &build.mode
                && self
                    .mode_state()
                    .is_some_and(|modes| modes.available_modes.iter().any(|m| m.id == *mode))
            {
                self.choose_mode(mode).await?;
            }
            for (id, value) in &build.options {
                let is_mode = self
                    .config_options()
                    .iter()
                    .any(|option| option["id"] == *id && is_mode_option(option));
                if !(is_mode && policy_mode.is_some()) {
                    self.choose_option(id, value).await?;
                }
            }
        }
        if let Ok(mut st) = self.state.lock() {
            st.configured = Some(wanted);
        }
        Ok(())
    }

    /// The handshake and the session's offer: initialize's reply, the config
    /// options and the permission modes.
    pub fn setup(&self) -> (Value, Vec<Value>, Vec<String>) {
        self.state
            .lock()
            .map(|s| {
                let modes = s.mode_state.as_ref().map_or_else(Vec::new, |modes| {
                    modes
                        .available_modes
                        .iter()
                        .map(|mode| mode.id.clone())
                        .collect()
                });
                (s.initialize_result.clone(), s.config_options.clone(), modes)
            })
            .unwrap_or_default()
    }

    /// One request outside a thread.
    pub async fn request(&self, method: &str, params: Value) -> Result<Value, LiveError> {
        self.conn()
            .request(method, params, self.request_timeout)
            .await
    }

    /// Ends the agent and everything it started, for a session with no thread
    /// to settle.
    pub async fn shut_down(&self) {
        self.ended_flag.store(true, Ordering::SeqCst);
        self.conn().close().await;
    }

    /// Switches the active model on the running ACP session.
    pub async fn set_model(&self, model_id: &str) -> Result<(), LiveError> {
        let (session_id, model_config_id) = self
            .state
            .lock()
            .ok()
            .map(|s| (s.native_session_id.clone(), s.model_config_id.clone()))
            .unwrap_or((None, None));
        let Some(session_id) = session_id else {
            return Err(LiveError::Invalid("no active ACP session".into()));
        };
        if let Some(config_id) = model_config_id {
            self.set_config_option(&config_id, json!(model_id)).await?;
        } else {
            self.conn()
                .request(
                    "session/set_model",
                    json!({ "sessionId": session_id, "modelId": model_id }),
                    self.request_timeout,
                )
                .await?;
        }
        Ok(())
    }

    /// Moves the session to the input's model, when it names another one.
    async fn switch_to(&self, input: &Value) {
        let Some(model) = input
            .get("modelSelection")
            .and_then(|m| m.get("model"))
            .and_then(Value::as_str)
            .filter(|m| !m.is_empty() && !m.eq_ignore_ascii_case("default"))
        else {
            return;
        };
        let needs_switch = self
            .state
            .lock()
            .ok()
            .and_then(|s| {
                s.config_options
                    .iter()
                    .find(|option| {
                        Some(&option["id"])
                            == s.model_config_id.as_ref().map(|id| json!(id)).as_ref()
                    })
                    .and_then(|option| option["currentValue"].as_str().map(str::to_string))
                    .or_else(|| {
                        s.models
                            .iter()
                            .find(|m| m.is_current == Some(true))
                            .map(|m| m.id.clone())
                    })
            })
            .is_some_and(|current| current != model);
        if needs_switch {
            let _ = self.set_model(model).await;
        }
    }

    /// Switches the active mode on the running ACP session via `session/set_mode`.
    pub async fn set_mode(&self, mode_id: &str) -> Result<(), LiveError> {
        let session_id = self
            .state
            .lock()
            .ok()
            .and_then(|s| s.native_session_id.clone())
            .ok_or_else(|| LiveError::Invalid("no active ACP session".into()))?;
        self.conn()
            .request(
                "session/set_mode",
                json!({ "sessionId": session_id, "modeId": mode_id }),
                self.request_timeout,
            )
            .await?;
        if let Ok(mut st) = self.state.lock()
            && let Some(mode_state) = &mut st.mode_state
        {
            mode_state.current_mode_id = mode_id.to_string();
        }
        Ok(())
    }

    /// Lists sessions advertised by the agent via `session/list`.
    pub async fn list_sessions(&self, cursor: Option<&str>) -> Result<Value, LiveError> {
        let mut params = Map::new();
        if let Some(c) = cursor {
            params.insert("cursor".into(), json!(c));
        }
        self.conn()
            .request("session/list", Value::Object(params), self.request_timeout)
            .await
    }

    async fn emit_event(&self, event: Value) {
        // A full queue waits: dropping one would lose what the chat shows.
        let _ = self.events.send(SessionEvent::Provider(event)).await;
    }

    fn apply_session_setup(&self, response: &Value) {
        let response = &version_one_options(response);
        if let Ok(mut st) = self.state.lock() {
            if let Some(opts) = response.get("configOptions").and_then(Value::as_array) {
                st.config_options = opts.clone();
                st.model_config_id = extract_model_config_id(opts);
            }
            if let Some(mode_state) = parse_session_mode_state(response) {
                st.mode_state = Some(mode_state);
            }
            let models = extract_models(response);
            if !models.is_empty() {
                st.models = models;
            }
            st.last_activity = Instant::now();
        }
    }

    fn apply_config_update_from_response(&self, response: &Value) {
        let response = &version_one_options(response);
        if let Some(opts) = response.get("configOptions").and_then(Value::as_array)
            && let Ok(mut st) = self.state.lock()
        {
            st.config_options = opts.clone();
            st.model_config_id = extract_model_config_id(opts);
            if let Some(modes) = parse_session_mode_state(response) {
                st.mode_state = Some(modes);
            }
            let models = extract_models(response);
            if !models.is_empty() {
                st.models = models;
            }
        }
    }

    async fn setup_session_request(
        &self,
        method: &str,
        mut params: Map<String, Value>,
    ) -> Result<Value, LiveError> {
        let init_result = self
            .state
            .lock()
            .ok()
            .map(|s| s.initialize_result.clone())
            .unwrap_or_else(|| json!({}));
        if let Some(meta) = self.flavor.session_meta(&init_result) {
            params.insert("_meta".into(), meta);
        }
        match self
            .conn()
            .request(method, Value::Object(params.clone()), STARTUP_TIMEOUT)
            .await
        {
            Ok(resp) => Ok(resp),
            Err(LiveError::Refused { code, .. }) if code == ACP_AUTH_REQUIRED_CODE => {
                let auth_id = select_auth_method(
                    &init_result,
                    self.flavor.auth_method_id(&init_result).as_deref(),
                )
                .ok_or_else(|| {
                    LiveError::Invalid(
                        "ACP authentication required but no auth method available".into(),
                    )
                })?;
                self.conn()
                    .request(
                        "authenticate",
                        json!({ "methodId": auth_id }),
                        STARTUP_TIMEOUT,
                    )
                    .await?;
                self.conn()
                    .request(method, Value::Object(params), STARTUP_TIMEOUT)
                    .await
            }
            Err(other) => Err(other),
        }
    }

    async fn inbound_loop(
        self: Arc<Self>,
        generation: u64,
        mut rx: mpsc::Receiver<JsonRpcInbound>,
    ) {
        while let Some(msg) = rx.recv().await {
            // A process that was replaced is still drained, but no longer heard.
            let current = self.generation.load(Ordering::SeqCst) == generation;
            match msg {
                JsonRpcInbound::Reply(reply) => reply.pass_on(),
                JsonRpcInbound::Notification { method, params } if current => {
                    if method == "session/update" {
                        let normalized = self.flavor.transform_session_update(
                            json!({ "method": method, "params": params }),
                        );
                        let inner = normalized.get("params").cloned().unwrap_or(params);
                        self.handle_session_update(&inner).await;
                    }
                }
                JsonRpcInbound::Request(req) if current => {
                    self.handle_incoming_request(req).await;
                }
                JsonRpcInbound::Closed(reason) => {
                    if current {
                        let message = reason.unwrap_or_else(|| "ACP agent exited".into());
                        self.settle_on_close(&message).await;
                    }
                    break;
                }
                _ => {}
            }
        }
    }

    async fn settle_on_close(&self, reason: &str) {
        self.ended_flag.store(true, Ordering::Relaxed);
        let events_to_emit = if let Ok(mut st) = self.state.lock() {
            st.ended = true;
            let now = now_iso(&self.hooks);
            let mut out = self.drain_pending_events(&mut st, "cancelled", &now);
            if let Some(mut turn) = st.active_turn.take() {
                let failure = json!({
                    "class": "provider_error",
                    "message": "Provider turn failed.",
                    "code": Value::Null,
                    "retryable": Value::Null,
                });
                let instance_id = st.instance_id.clone();
                let mut p_thread = st.provider_thread.clone();
                out.extend(self.settle_turn_events(
                    &instance_id,
                    &mut p_thread,
                    &mut turn,
                    "failed",
                    Some(failure),
                    &now,
                ));
                st.provider_thread = p_thread;
            }
            out
        } else {
            Vec::new()
        };
        for ev in events_to_emit {
            self.emit_event(ev).await;
        }
        let _ = self
            .events
            .send(SessionEvent::Failed {
                reason: reason.to_string(),
                exit_status: None,
            })
            .await;
        if let Ok(mut waiter) = self.turn_cancel_wait.lock()
            && let Some(tx) = waiter.take()
        {
            let _ = tx.send(());
        }
    }

    /// Replaces the agent process. Gives the session the new one starts with, as
    /// Node's replacement runtime does.
    async fn restart(&self, input: &Value) -> Result<String, LiveError> {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.conn().close().await;
        let generation = self.generation.load(Ordering::SeqCst);
        let (conn, inbound, initialize_result) =
            connect(&self.launch, &self.hooks, &self.flavor).await?;
        if let Ok(mut slot) = self.conn.write() {
            *slot = conn;
        }
        let me = self.me.get().and_then(Weak::upgrade);
        if let Some(me) = me {
            tokio::spawn(me.inbound_loop(generation, inbound));
        }
        let cwd = self.state.lock().ok().and_then(|mut st| {
            st.initialize_result = initialize_result;
            // The new process holds none of what the old one was set up with.
            st.configured = None;
            st.native_build = None;
            st.native_session_id = None;
            st.cwd.clone()
        });
        let cwd = input["runtimePolicy"]["cwd"]
            .as_str()
            .map(String::from)
            .or(cwd)
            .unwrap_or_else(|| ".".into());
        let session_id = self.new_session(&cwd).await?;
        self.restart_required.store(false, Ordering::SeqCst);
        Ok(session_id)
    }

    fn needs_restart(&self) -> bool {
        self.restart_required.load(Ordering::SeqCst)
    }

    /// Before a turn: a replaced process takes the thread's session up again.
    async fn restart_for_turn(&self, input: &Value) -> Result<(), LiveError> {
        let (session_id, cwd) = self
            .state
            .lock()
            .map(|st| (st.native_session_id.clone(), st.cwd.clone()))
            .unwrap_or_default();
        self.restart(input).await?;
        if let Some(session_id) = session_id {
            let cwd = input["runtimePolicy"]["cwd"]
                .as_str()
                .map(String::from)
                .or(cwd)
                .unwrap_or_else(|| ".".into());
            let response = self.resume_session(&session_id, &cwd).await?;
            self.apply_session_setup(&response);
            if let Ok(mut st) = self.state.lock() {
                st.native_session_id = Some(session_id);
            }
        }
        Ok(())
    }

    /// `session/new`, which becomes the thread's session and has none of what
    /// earlier prompts told the agent.
    async fn new_session(&self, cwd: &str) -> Result<String, LiveError> {
        let mut params = Map::new();
        params.insert("cwd".into(), json!(cwd));
        params.insert("mcpServers".into(), json!(self.mcp_servers()));
        let response = self.setup_session_request("session/new", params).await?;
        let session_id = response["sessionId"]
            .as_str()
            .ok_or_else(|| LiveError::Invalid("session/new response missing sessionId".into()))?
            .to_string();
        self.apply_session_setup(&response);
        if let Ok(mut st) = self.state.lock() {
            st.native_session_id = Some(session_id.clone());
            st.prompt_instruction_state = None;
            st.prompt_runtime_instructions = None;
        }
        Ok(session_id)
    }

    /// `session/resume` or `session/load`, as the driver restores a session.
    async fn resume_session(&self, session_id: &str, cwd: &str) -> Result<Value, LiveError> {
        let method = match self.flavor.resume_method() {
            ResumeMethod::Load => "session/load",
            ResumeMethod::Resume => "session/resume",
        };
        let mut params = Map::new();
        params.insert("sessionId".into(), json!(session_id));
        params.insert("cwd".into(), json!(cwd));
        params.insert("mcpServers".into(), json!(self.mcp_servers()));
        self.setup_session_request(method, params).await
    }

    /// The `mcpServers` the thread's tools are offered as.
    fn mcp_servers(&self) -> Vec<Value> {
        let (thread, initialize) = self
            .state
            .lock()
            .map(|st| (st.thread_id.clone(), st.initialize_result.clone()))
            .unwrap_or_default();
        let session = thread.and_then(|thread| self.hooks.mcp.read(&thread));
        let mut servers = McpOffer {
            session: session.as_ref(),
            program: own_program(),
            over_http: self.flavor.mcp_over_http(),
            proxy_tools: self.flavor.proxies_optional_tools(),
            environment: &self.launch.environment,
        }
        .servers(&initialize, self.flavor.accepts_unadvertised_http_mcp());
        // A version 2 agent names every transport; version 1 leaves stdio out.
        if initialize.get("info").is_some() {
            for server in &mut servers {
                if server.get("type").is_none() {
                    server["type"] = json!("stdio");
                }
            }
        }
        servers
    }

    /// Waits for a prompt's answer. A driver with an inactivity limit gives up
    /// on one that goes silent while nothing is running or being asked.
    async fn await_prompt(
        &self,
        mut answer: oneshot::Receiver<Result<Value, LiveError>>,
        provider_turn_id: &str,
        number: u64,
    ) -> Option<Result<Value, LiveError>> {
        let closed = || Err(LiveError::Ended("the ACP agent exited".into()));
        if !self.flavor.limits_prompt_inactivity() {
            return Some(answer.await.unwrap_or_else(|_| closed()));
        }
        let limit = self.hooks.limits.prompt_inactivity;
        loop {
            let (idle, held) = self
                .state
                .lock()
                .map(|st| {
                    let held = !st.pending_requests.is_empty()
                        || st.active_turn.as_ref().is_some_and(|turn| {
                            turn.tool_calls.values().any(|tool| {
                                matches!(tool.status.as_str(), "pending" | "running" | "waiting")
                            }) || turn
                                .subagents
                                .values()
                                .any(|sub| matches!(sub.status.as_str(), "pending" | "running"))
                        });
                    (st.prompt_progress.elapsed(), held)
                })
                .unwrap_or((Duration::ZERO, false));
            let remaining = limit.saturating_sub(idle);
            if remaining.is_zero() {
                if !held && !self.superseded(provider_turn_id, number) {
                    return None;
                }
                self.note_progress();
                continue;
            }
            let slice = remaining.min(INACTIVITY_SLICE);
            let started = Instant::now();
            tokio::select! {
                result = &mut answer => return Some(result.unwrap_or_else(|_| closed())),
                () = tokio::time::sleep(slice) => {}
            }
            // Host sleep is not agent silence.
            if started.elapsed() > slice + HOST_SLEEP_TOLERANCE {
                self.note_progress();
            }
        }
    }

    /// Whether a later prompt of the same turn has been sent.
    /// Waits for a sent prompt on a task of its own, so the thread is free.
    fn follow(&self, prompt: Prompt) -> Result<(), LiveError> {
        let Some(me) = self.me.get().and_then(Weak::upgrade) else {
            return Err(LiveError::Ended("the ACP session is closing".into()));
        };
        let turn_id = prompt.provider_turn_id.clone();
        let task = tokio::spawn(me.settle_prompt(prompt));
        if let Ok(mut st) = self.state.lock()
            && let Some(turn) = st.active_turn.as_mut()
            && turn.provider_turn_id == turn_id
        {
            turn.waiting = Some(task);
        }
        Ok(())
    }

    fn superseded(&self, provider_turn_id: &str, number: u64) -> bool {
        self.state.lock().is_ok_and(|st| {
            st.active_turn.as_ref().is_some_and(|turn| {
                turn.provider_turn_id == provider_turn_id && turn.prompts > number
            })
        })
    }

    fn note_progress(&self) {
        if let Ok(mut st) = self.state.lock() {
            st.prompt_progress = Instant::now();
        }
    }

    /// Whether a prompt that ended well leaves its turn open: work it started
    /// still runs, and the agent reports on it in this turn.
    async fn hold_for_background(
        &self,
        turn_id: &str,
        outcome: &Option<Result<Value, LiveError>>,
        clean: bool,
    ) -> bool {
        let ended_well =
            clean && matches!(outcome, Some(Ok(response)) if response["stopReason"] != "cancelled");
        if !ended_well || !self.flavor.follows_background_work() {
            return false;
        }
        let now = now_iso(&self.hooks);
        let events = if let Ok(mut st) = self.state.lock() {
            let running = !st.background_tool_ids.is_empty();
            let instance_id = st.instance_id.clone();
            let Some(turn) = st
                .active_turn
                .as_mut()
                .filter(|turn| turn.provider_turn_id == turn_id && !turn.cancelling && running)
            else {
                return false;
            };
            turn.answered = true;
            let mut out = Vec::new();
            self.finalize_reply(&instance_id, turn, &now, false, &mut out);
            out
        } else {
            return false;
        };
        for event in events {
            self.emit_event(event).await;
        }
        // `agy` can lose the end of a command, which would keep the turn open.
        if let Some(me) = self.me.get().and_then(Weak::upgrade) {
            let turn_id = turn_id.to_string();
            tokio::spawn(async move {
                tokio::time::sleep(BACKGROUND_HOLD).await;
                me.close_answered_turn(&turn_id, None, "completed").await;
            });
        }
        true
    }

    /// Ends the turn a sent prompt belongs to with what came of it.
    async fn settle_prompt(self: Arc<Self>, prompt: Prompt) {
        let outcome = match prompt.reply {
            Ok(answer) => {
                self.await_prompt(answer, &prompt.provider_turn_id, prompt.number)
                    .await
            }
            Err(error) => Some(Err(error)),
        };
        // Earlier answers are counted first; one that never comes is not waited for.
        if let Some(previous) = prompt.previous {
            let _ = tokio::time::timeout(Duration::from_secs(2), previous).await;
        }
        let done_at = now_iso(&self.hooks);
        let running = |st: &RuntimeState| {
            st.active_turn
                .as_ref()
                .is_some_and(|turn| turn.provider_turn_id == prompt.provider_turn_id)
        };
        if let Some(Ok(response)) = &outcome
            && let Ok(mut st) = self.state.lock()
            && running(&st)
            && let Some(turn) = st.active_turn.as_mut()
        {
            turn.usage = add_usage(turn.usage.take(), &response["usage"]);
        }
        // A later prompt carries the turn on.
        if self.superseded(&prompt.provider_turn_id, prompt.number) {
            return;
        }
        // Outcome inspection reads the agent's files, so it runs unlocked.
        let failure = match &outcome {
            Some(Ok(response)) => {
                let stop_reason = response["stopReason"].as_str().unwrap_or("end_turn");
                self.flavor.inspect_prompt_outcome(
                    &prompt.session_id,
                    prompt.baseline,
                    stop_reason,
                    &self.conn().stderr_tail(),
                )
            }
            _ => None,
        };
        let silent = outcome.is_none();
        if self
            .hold_for_background(&prompt.provider_turn_id, &outcome, failure.is_none())
            .await
        {
            return;
        }
        let events = if let Ok(mut st) = self.state.lock()
            && running(&st)
        {
            let _ = st.text_coalescer.flush_dirty();
            let _ = st.reasoning_coalescer.flush_dirty();
            let mut out = self.drain_pending_events(&mut st, "cancelled", &done_at);
            let Some(mut turn) = st.active_turn.take() else {
                return;
            };
            let (status, failure) = match &outcome {
                Some(Ok(response)) => {
                    let stop_reason = response["stopReason"].as_str().unwrap_or("end_turn");
                    let status = if turn.cancelling || stop_reason == "cancelled" {
                        "interrupted"
                    } else if failure.is_some() {
                        "failed"
                    } else {
                        "completed"
                    };
                    (status, failure)
                }
                Some(Err(err)) => {
                    let status = if turn.cancelling && !matches!(err, LiveError::Refused { .. }) {
                        "interrupted"
                    } else {
                        "failed"
                    };
                    let failure = (status == "failed").then(|| {
                        let (msg, code) = match err {
                            LiveError::Refused { code, .. } if *code == ACP_AUTH_REQUIRED_CODE => (
                                "The provider needs you to sign in. Sign in from its provider settings or with its own CLI or app, then retry the turn.".to_string(),
                                Value::Null,
                            ),
                            LiveError::Refused { code, message, .. } => {
                                (message.clone(), json!(code.to_string()))
                            }
                            _ => ("Provider turn failed.".to_string(), Value::Null),
                        };
                        json!({
                            "class": "provider_error",
                            "message": msg,
                            "code": code,
                            "retryable": Value::Null,
                        })
                    });
                    (status, failure)
                }
                None => {
                    let limit = self.hooks.limits.prompt_inactivity;
                    let minutes = ((limit.as_secs() + 30) / 60).max(1);
                    let unit = if minutes == 1 { "minute" } else { "minutes" };
                    let open: Vec<ToolState> = turn
                        .tool_calls
                        .values()
                        .filter(|tool| {
                            !matches!(tool.status.as_str(), "completed" | "failed" | "interrupted")
                        })
                        .cloned()
                        .collect();
                    let instance_id = st.instance_id.clone();
                    for tool in open {
                        out.extend(self.tool_events(
                            &instance_id,
                            &turn,
                            &tool,
                            "failed",
                            &done_at,
                        ));
                    }
                    (
                        "failed",
                        Some(json!({
                            "class": "provider_error",
                            "message": format!(
                                "{} sent nothing for {minutes} {unit}, so Ocean stopped the turn and restarted the agent. Send a message to continue.",
                                self.flavor.harness_name()
                            ),
                            "code": Value::Null,
                            "retryable": Value::Null,
                        })),
                    )
                }
            };
            // A message the agent did not take up is for the host to send again.
            if status != "completed" {
                for message_id in std::mem::take(&mut turn.pending_steers) {
                    out.push(self.steer_event(&turn, &message_id, "pending"));
                }
            }
            if status != "completed" {
                st.prompt_instruction_state = None;
                st.prompt_runtime_instructions = Some("__resend__".into());
            }
            let instance_id = st.instance_id.clone();
            let mut pt = st.provider_thread.clone();
            out.extend(self.settle_turn_events(
                &instance_id,
                &mut pt,
                &mut turn,
                status,
                failure,
                &done_at,
            ));
            st.provider_thread = pt;
            out
        } else {
            return;
        };
        if silent {
            // The agent may still be working; a new process takes the next turn.
            self.restart_required.store(true, Ordering::SeqCst);
            self.generation.fetch_add(1, Ordering::SeqCst);
            self.conn().close().await;
        }
        for ev in events {
            self.emit_event(ev).await;
        }
        if let Ok(mut waiter) = self.turn_cancel_wait.lock()
            && let Some(tx) = waiter.take()
        {
            let _ = tx.send(());
        }
    }

    /// Splits the replies around a steer before this update is shown.
    fn apply_boundary(
        &self,
        instance_id: &str,
        turn: &mut ActiveTurn,
        update: &Value,
        kind: &str,
        now: &str,
        out: &mut Vec<Value>,
    ) {
        let (pending, completed) = (!turn.pending_steers.is_empty(), turn.reply_complete);
        let known = update["toolCallId"]
            .as_str()
            .is_some_and(|id| turn.tool_calls.contains_key(id));
        let Some(boundary) = turn.boundary.as_mut() else {
            return;
        };
        match boundary.update(kind, known, pending, completed) {
            Update::MarkReplyComplete => turn.reply_complete = true,
            Update::ReleaseDeferred => self.release_steers(instance_id, turn, now, out),
            Update::FinalizeReply => {
                self.finalize_reply(instance_id, turn, now, false, out);
            }
            Update::FinalizeSubstantiveReply => {
                self.finalize_reply(instance_id, turn, now, true, out);
            }
            Update::None => {}
        }
    }

    /// Closes the latest reply as an answer of its own.
    fn finalize_reply(
        &self,
        instance_id: &str,
        turn: &mut ActiveTurn,
        now: &str,
        only_substantive: bool,
        out: &mut Vec<Value>,
    ) {
        let text = if turn.assistant_text.is_empty() {
            turn.last_reply
                .as_ref()
                .and_then(|item| item["text"].as_str())
                .unwrap_or_default()
        } else {
            &turn.assistant_text
        };
        if text.trim().is_empty() || (only_substantive && !(self.hooks.substantive_reply)(text)) {
            return;
        }
        self.close_assistant_segment(instance_id, turn, now, out);
        if let Some(item) = turn.last_reply.as_mut()
            && item["phase"] != "final_answer"
        {
            item["phase"] = json!("final_answer");
            item["updatedAt"] = json!(now);
            out.push(json!({
                "type": "turn_item.updated",
                "driver": self.flavor.driver(),
                "turnItem": item,
            }));
        }
    }

    fn steer_event(&self, turn: &ActiveTurn, message_id: &str, status: &str) -> Value {
        json!({
            "type": "steer.updated",
            "driver": self.flavor.driver(),
            "threadId": turn.thread_id,
            "runId": turn.run_id,
            "messageId": message_id,
            "status": status,
        })
    }

    /// The agent has begun to answer the waiting messages.
    fn release_steers(
        &self,
        instance_id: &str,
        turn: &mut ActiveTurn,
        now: &str,
        out: &mut Vec<Value>,
    ) {
        turn.reply_complete = false;
        self.finalize_reply(instance_id, turn, now, false, out);
        for message_id in std::mem::take(&mut turn.pending_steers) {
            out.push(self.steer_event(turn, &message_id, "pending"));
            let mut completed = self.steer_event(turn, &message_id, "completed");
            completed["atPromptStart"] = json!(true);
            out.push(completed);
        }
    }

    /// A permission or question shows the agent has moved on.
    fn asked(
        &self,
        instance_id: &str,
        turn: &mut ActiveTurn,
        tool_call: Option<&str>,
        now: &str,
        out: &mut Vec<Value>,
    ) {
        let known = tool_call.is_some_and(|id| turn.tool_calls.contains_key(id));
        let (pending, completed) = (!turn.pending_steers.is_empty(), turn.reply_complete);
        if turn
            .boundary
            .as_mut()
            .is_some_and(|boundary| boundary.asked(known, pending, completed))
        {
            self.release_steers(instance_id, turn, now, out);
        }
    }

    fn drain_pending_events(&self, st: &mut RuntimeState, status: &str, now: &str) -> Vec<Value> {
        let driver = self.flavor.driver();
        let item_status = if status == "resolved" {
            "completed"
        } else {
            "cancelled"
        };
        let drained: Vec<(String, PendingRequest)> = st.pending_requests.drain().collect();
        let mut out = Vec::new();
        for (request_id, req) in drained {
            let (thread_id, node_id, item_id) = match &req {
                PendingRequest::Permission(p) => (&p.thread_id, &p.node_id, &p.item_id),
                PendingRequest::Elicitation(e) => (&e.thread_id, &e.node_id, &e.item_id),
            };
            out.push(json!({
                "type": "node.updated",
                "driver": driver,
                "node": { "id": node_id, "threadId": thread_id, "status": item_status, "completedAt": now },
            }));
            out.push(json!({
                "type": "runtime_request.updated",
                "driver": driver,
                "threadId": thread_id,
                "runtimeRequest": { "id": request_id, "status": status, "resolvedAt": now },
            }));
            out.push(json!({
                "type": "turn_item.updated",
                "driver": driver,
                "turnItem": { "id": item_id, "threadId": thread_id, "status": item_status, "completedAt": now, "updatedAt": now },
            }));
        }
        out
    }

    fn close_reasoning_segment(
        &self,
        instance_id: &str,
        turn: &mut ActiveTurn,
        now: &str,
        out: &mut Vec<Value>,
    ) {
        if !turn.reasoning_emitted || turn.reasoning_text.is_empty() {
            return;
        }
        let driver = self.flavor.driver();
        let started = turn
            .reasoning_started_at
            .clone()
            .unwrap_or_else(|| now.to_string());
        let native_id = format!(
            "{}:turn:{}:reasoning:{}",
            turn.native_session_id, turn.provider_turn_ordinal, turn.reasoning_seq
        );
        let scoped = scoped_native_id(instance_id, &native_id);
        let node_id = ids::node_from_item(driver, &scoped);
        let turn_item_id = ids::turn_item_from_item(driver, &scoped);
        let ordinal = turn.resolve_ordinal(&native_id);
        let native_ref = json!({ "driver": driver, "nativeId": native_id, "strength": "weak" });
        out.push(json!({
            "type": "node.updated",
            "driver": driver,
            "node": {
                "id": node_id,
                "threadId": turn.thread_id,
                "runId": turn.run_id,
                "parentNodeId": turn.root_node_id,
                "rootNodeId": turn.root_node_id,
                "kind": "reasoning",
                "status": "completed",
                "countsForRun": false,
                "providerThreadId": turn.provider_thread_id,
                "providerTurnId": turn.provider_turn_id,
                "nativeItemRef": native_ref,
                "runtimeRequestId": Value::Null,
                "checkpointScopeId": Value::Null,
                "startedAt": started,
                "completedAt": now,
            },
        }));
        out.push(json!({
            "type": "turn_item.updated",
            "driver": driver,
            "turnItem": {
                "id": turn_item_id,
                "threadId": turn.thread_id,
                "runId": turn.run_id,
                "nodeId": node_id,
                "providerThreadId": turn.provider_thread_id,
                "providerTurnId": turn.provider_turn_id,
                "nativeItemRef": native_ref,
                "parentItemId": Value::Null,
                "ordinal": ordinal,
                "status": "completed",
                "title": Value::Null,
                "startedAt": started,
                "completedAt": now,
                "updatedAt": now,
                "type": "reasoning",
                "text": turn.reasoning_text,
                "streaming": false,
            },
        }));
        turn.reasoning_text.clear();
        turn.reasoning_started_at = None;
        turn.reasoning_emitted = false;
        turn.reasoning_seq += 1;
    }

    fn close_assistant_segment(
        &self,
        instance_id: &str,
        turn: &mut ActiveTurn,
        now: &str,
        out: &mut Vec<Value>,
    ) {
        if !turn.assistant_emitted || turn.assistant_text.is_empty() {
            return;
        }
        let driver = self.flavor.driver();
        let started = turn
            .assistant_started_at
            .clone()
            .unwrap_or_else(|| now.to_string());
        let native_id = assistant_native_id(turn);
        let scoped = scoped_native_id(instance_id, &native_id);
        let node_id = ids::node_from_item(driver, &scoped);
        let message_id = ids::message_from_item(driver, &scoped);
        let turn_item_id = ids::turn_item_from_item(driver, &scoped);
        let ordinal = turn.resolve_ordinal(&native_id);
        let native_ref = json!({ "driver": driver, "nativeId": native_id, "strength": "weak" });
        out.push(json!({
            "type": "node.updated",
            "driver": driver,
            "node": {
                "id": node_id,
                "threadId": turn.thread_id,
                "runId": turn.run_id,
                "parentNodeId": turn.root_node_id,
                "rootNodeId": turn.root_node_id,
                "kind": "assistant_message",
                "status": "completed",
                "countsForRun": false,
                "providerThreadId": turn.provider_thread_id,
                "providerTurnId": turn.provider_turn_id,
                "nativeItemRef": native_ref,
                "runtimeRequestId": Value::Null,
                "checkpointScopeId": Value::Null,
                "startedAt": started,
                "completedAt": now,
            },
        }));
        out.push(json!({
            "type": "message.updated",
            "driver": driver,
            "message": {
                "createdBy": "agent",
                "creationSource": "provider",
                "id": message_id,
                "threadId": turn.thread_id,
                "runId": turn.run_id,
                "nodeId": node_id,
                "role": "assistant",
                "text": turn.assistant_text,
                "attachments": [],
                "streaming": false,
                "createdAt": started,
                "updatedAt": now,
            },
        }));
        out.push(json!({
            "type": "turn_item.updated",
            "driver": driver,
            "turnItem": {
                "id": turn_item_id,
                "threadId": turn.thread_id,
                "runId": turn.run_id,
                "nodeId": node_id,
                "providerThreadId": turn.provider_thread_id,
                "providerTurnId": turn.provider_turn_id,
                "nativeItemRef": native_ref,
                "parentItemId": Value::Null,
                "ordinal": ordinal,
                "status": "completed",
                "title": Value::Null,
                "startedAt": started,
                "completedAt": now,
                "updatedAt": now,
                "type": "assistant_message",
                "messageId": message_id,
                "text": turn.assistant_text,
                "streaming": false,
            },
        }));
        turn.last_reply = out.last().map(|event| event["turnItem"].clone());
        turn.assistant_text.clear();
        turn.assistant_started_at = None;
        turn.assistant_emitted = false;
        turn.assistant_source_id = None;
        turn.assistant_seq += 1;
    }

    fn settle_turn_events(
        &self,
        instance_id: &str,
        provider_thread: &mut Option<Value>,
        turn: &mut ActiveTurn,
        status: &str,
        failure: Option<Value>,
        now: &str,
    ) -> Vec<Value> {
        let driver = self.flavor.driver();
        let mut out = Vec::new();
        self.close_reasoning_segment(instance_id, turn, now, &mut out);
        self.close_assistant_segment(instance_id, turn, now, &mut out);
        let open_tools: Vec<ToolState> = turn
            .tool_calls
            .values()
            .filter(|t| !matches!(t.status.as_str(), "completed" | "failed" | "interrupted"))
            .cloned()
            .collect();
        if status == "completed" {
            for tool in open_tools {
                out.extend(self.tool_events(instance_id, turn, &tool, "completed", now));
            }
        }
        let mut effective_status = status;
        let mut effective_failure = failure;
        let open_subs: Vec<SubagentState> = turn.subagents.values().cloned().collect();
        for sub in open_subs {
            let sub_status = if sub.status == "failed" {
                effective_status = "failed";
                if effective_failure.is_none() {
                    effective_failure = Some(json!({
                        "class": "provider_error",
                        "message": "Provider turn failed.",
                        "code": Value::Null,
                        "retryable": Value::Null,
                    }));
                }
                "failed"
            } else if status == "completed" {
                "idle"
            } else {
                status
            };
            let scoped = scoped_native_id(instance_id, &sub.call_id);
            let node_id = ids::node_from_item(driver, &scoped);
            let turn_item_id = ids::turn_item_from_item(driver, &scoped);
            let child_root_id = ids::node_from_item(driver, &format!("{scoped}:child-root"));
            let native_ref = json!({
                "driver": driver,
                "nativeId": sub.call_id,
                "strength": "strong",
            });
            out.push(json!({
                "type": "node.updated",
                "driver": driver,
                "node": {
                    "id": node_id,
                    "threadId": turn.thread_id,
                    "runId": turn.run_id,
                    "parentNodeId": turn.root_node_id,
                    "rootNodeId": turn.root_node_id,
                    "kind": "subagent",
                    "status": sub_status,
                    "countsForRun": false,
                    "providerThreadId": turn.provider_thread_id,
                    "providerTurnId": turn.provider_turn_id,
                    "nativeItemRef": native_ref,
                    "runtimeRequestId": Value::Null,
                    "checkpointScopeId": Value::Null,
                    "startedAt": sub.started_at,
                    "completedAt": now,
                },
            }));
            out.push(json!({
                "type": "subagent.updated",
                "driver": driver,
                "subagent": {
                    "id": node_id,
                    "threadId": turn.thread_id,
                    "runId": turn.run_id,
                    "parentNodeId": turn.root_node_id,
                    "origin": "provider_native",
                    "createdBy": "agent",
                    "driver": driver,
                    "providerInstanceId": instance_id,
                    "providerThreadId": Value::Null,
                    "childThreadId": sub.child_thread_id,
                    "nativeTaskRef": native_ref,
                    "prompt": sub.prompt,
                    "title": sub.title,
                    "result": Value::Null,
                    "startedAt": sub.started_at,
                    "model": sub.model,
                    "status": sub_status,
                    "completedAt": now,
                    "updatedAt": now,
                },
            }));
            out.push(json!({
                "type": "node.updated",
                "driver": driver,
                "node": {
                    "id": child_root_id,
                    "threadId": sub.child_thread_id,
                    "runId": Value::Null,
                    "parentNodeId": Value::Null,
                    "rootNodeId": child_root_id,
                    "kind": "root_turn",
                    "status": sub_status,
                    "countsForRun": false,
                    "providerThreadId": Value::Null,
                    "providerTurnId": Value::Null,
                    "nativeItemRef": native_ref,
                    "runtimeRequestId": Value::Null,
                    "checkpointScopeId": Value::Null,
                    "startedAt": sub.started_at,
                    "completedAt": now,
                },
            }));
            out.push(json!({
                "type": "turn_item.updated",
                "driver": driver,
                "turnItem": {
                    "id": turn_item_id,
                    "threadId": turn.thread_id,
                    "runId": turn.run_id,
                    "nodeId": node_id,
                    "providerThreadId": turn.provider_thread_id,
                    "providerTurnId": turn.provider_turn_id,
                    "nativeItemRef": native_ref,
                    "parentItemId": Value::Null,
                    "ordinal": sub.ordinal,
                    "status": sub_status,
                    "title": sub.title,
                    "startedAt": sub.started_at,
                    "completedAt": now,
                    "updatedAt": now,
                    "type": "subagent",
                    "subagentId": node_id,
                    "origin": "provider_native",
                    "driver": driver,
                    "providerInstanceId": instance_id,
                    "childThreadId": sub.child_thread_id,
                    "prompt": sub.prompt,
                    "result": Value::Null,
                },
            }));
        }
        let status = effective_status;
        let failure = effective_failure;
        out.push(json!({
            "type": "provider_turn.updated",
            "driver": driver,
            "threadId": turn.thread_id,
            "providerTurn": {
                "id": turn.provider_turn_id,
                "providerThreadId": turn.provider_thread_id,
                "nodeId": turn.root_node_id,
                "runAttemptId": turn.attempt_id,
                "nativeTurnRef": {
                    "driver": driver,
                    "nativeId": turn.native_turn_id,
                    "strength": "weak",
                },
                "ordinal": turn.provider_turn_ordinal,
                "status": status,
                "startedAt": turn.started_at,
                "completedAt": now,
                "turnTokenUsage": turn_token_usage(
                    turn.usage.as_ref(),
                    turn.has_subagents,
                    status,
                    self.flavor.reports_gemini_usage(),
                ),
            },
        }));
        if let Some(pt) = provider_thread.as_mut() {
            pt["status"] = json!("active");
            if pt.get("firstRunOrdinal").is_none_or(Value::is_null) {
                pt["firstRunOrdinal"] = json!(turn.run_ordinal);
            }
            pt["lastRunOrdinal"] = json!(turn.run_ordinal);
            pt["updatedAt"] = json!(now);
            out.push(json!({
                "type": "provider_thread.updated",
                "driver": driver,
                "providerThread": pt.clone(),
            }));
        }
        if status == "failed" {
            let failure_ord =
                turn.resolve_ordinal(&format!("terminal-failure:{}", turn.provider_turn_id));
            out.push(json!({
                "type": "turn.terminal",
                "driver": driver,
                "providerThreadId": turn.provider_thread_id,
                "providerTurnId": turn.provider_turn_id,
                "runOrdinal": turn.run_ordinal,
                "failureItemOrdinal": failure_ord,
                "status": status,
                "failure": failure.unwrap_or_else(|| json!({
                    "class": "provider_error",
                    "message": "Provider turn failed.",
                    "code": Value::Null,
                    "retryable": Value::Null,
                })),
                "threadDisposition": "reusable",
            }));
        } else {
            out.push(json!({
                "type": "turn.terminal",
                "driver": driver,
                "providerThreadId": turn.provider_thread_id,
                "providerTurnId": turn.provider_turn_id,
                "runOrdinal": turn.run_ordinal,
                "status": status,
                "failure": Value::Null,
                "threadDisposition": "reusable",
            }));
        }
        out
    }

    fn tool_events(
        &self,
        instance_id: &str,
        turn: &ActiveTurn,
        tool: &ToolState,
        status: &str,
        now: &str,
    ) -> Vec<Value> {
        let driver = self.flavor.driver();
        let node_status = match status {
            "pending" => "running",
            other => other,
        };
        let completed_at = if matches!(status, "running" | "pending" | "waiting") {
            Value::Null
        } else {
            json!(now)
        };
        let node_completed_at = if matches!(node_status, "running" | "pending" | "waiting") {
            Value::Null
        } else {
            json!(now)
        };
        let native_key = format!("{}:tool:{}", turn.native_session_id, tool.tool_call_id);
        let scoped = scoped_native_id(instance_id, &native_key);
        let node_id = ids::node_from_item(driver, &scoped);
        let turn_item_id = ids::turn_item_from_item(driver, &scoped);
        let native_ref =
            json!({ "driver": driver, "nativeId": tool.tool_call_id, "strength": "strong" });
        let item_type = match tool.kind.as_deref() {
            Some("execute") => "command_execution",
            Some("edit" | "delete" | "move") => "file_change",
            Some("search") => "file_search",
            _ => "dynamic_tool",
        };
        let node = json!({
            "type": "node.updated",
            "driver": driver,
            "node": {
                "id": node_id,
                "threadId": turn.thread_id,
                "runId": turn.run_id,
                "parentNodeId": turn.root_node_id,
                "rootNodeId": turn.root_node_id,
                "kind": "tool_call",
                "status": node_status,
                "countsForRun": true,
                "providerThreadId": turn.provider_thread_id,
                "providerTurnId": turn.provider_turn_id,
                "nativeItemRef": native_ref,
                "runtimeRequestId": Value::Null,
                "checkpointScopeId": Value::Null,
                "startedAt": tool.started_at,
                "completedAt": node_completed_at,
            },
        });
        let title = match item_type {
            "command_execution" => json!("Ran command"),
            "file_change" => json!("Changed files"),
            _ => {
                if tool.kind.as_deref() == Some("read")
                    && let Some(path) = tool.raw_input.get("path").and_then(Value::as_str)
                    && !path.is_empty()
                {
                    json!(format!("Read {path}"))
                } else {
                    json!(
                        tool.title
                            .as_deref()
                            .unwrap_or(tool.kind.as_deref().unwrap_or("Tool"))
                    )
                }
            }
        };
        let mut item = json!({
            "id": turn_item_id,
            "threadId": turn.thread_id,
            "runId": turn.run_id,
            "nodeId": node_id,
            "providerThreadId": turn.provider_thread_id,
            "providerTurnId": turn.provider_turn_id,
            "nativeItemRef": native_ref,
            "parentItemId": Value::Null,
            "ordinal": tool.ordinal,
            "status": status,
            "title": title,
            "startedAt": tool.started_at,
            "completedAt": completed_at,
            "updatedAt": now,
            "type": item_type,
        });
        match item_type {
            "command_execution" => {
                let cmd = tool
                    .raw_input
                    .get("command")
                    .or_else(|| tool.raw_input.get("CommandLine"))
                    .or_else(|| tool.raw_input.get("command_line"))
                    .and_then(Value::as_str)
                    .or(tool.title.as_deref())
                    .unwrap_or("command");
                item["input"] = json!(cmd);
                let reported = tool.raw_output.as_ref().or(tool.content.as_ref());
                let output = reported
                    .and_then(text_from_unknown)
                    .filter(|text| !text.is_empty())
                    .or_else(|| tool.content.as_ref().and_then(text_from_unknown));
                if let Some(output) = output {
                    item["output"] = json!(output);
                }
                if let Some(raw_out) = &tool.raw_output
                    && let Some(exit_code) = raw_out
                        .get("exit_code")
                        .or_else(|| raw_out.get("exitCode"))
                        .and_then(Value::as_i64)
                {
                    item["exitCode"] = json!(exit_code);
                }
            }
            "file_change" => {
                let file_name = tool
                    .locations
                    .as_ref()
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                    .and_then(|loc| loc.get("path"))
                    .and_then(Value::as_str)
                    .or_else(|| match &tool.changed_paths {
                        AcpChangedPaths::Known(list) => list.first().map(String::as_str),
                        _ => None,
                    });
                if let Some(name) = file_name {
                    item["fileName"] = json!(name);
                }
                item["operation"] = json!(match tool.kind.as_deref() {
                    Some("delete") => "delete",
                    Some("move") => "move",
                    _ => "edit",
                });
                let diff = tool
                    .content
                    .as_ref()
                    .and_then(Value::as_array)
                    .and_then(|arr| {
                        arr.iter().find_map(|entry| {
                            if entry.get("type").and_then(Value::as_str) != Some("diff") {
                                return None;
                            }
                            let path = entry.get("path").and_then(Value::as_str).unwrap_or("file");
                            let old_text =
                                entry.get("oldText").and_then(Value::as_str).unwrap_or("");
                            let new_text =
                                entry.get("newText").and_then(Value::as_str).unwrap_or("");
                            let old_lines: Vec<&str> = old_text.lines().collect();
                            let new_lines: Vec<&str> = new_text.lines().collect();
                            let mut s = format!(
                                "--- {path}\n+++ {path}\n@@ -1,{} +1,{} @@\n",
                                old_lines.len(),
                                new_lines.len()
                            );
                            for l in old_lines {
                                s.push('-');
                                s.push_str(l);
                                s.push('\n');
                            }
                            for l in new_lines {
                                s.push('+');
                                s.push_str(l);
                                s.push('\n');
                            }
                            Some(s)
                        })
                    })
                    .or_else(|| self.flavor.edit_patch(&tool.raw_input));
                if let Some(diff) = diff {
                    item["diffStr"] = json!(diff);
                }
            }
            _ => {
                let tool_name = tool
                    .raw_input
                    .get("name")
                    .and_then(Value::as_str)
                    .or(match tool.kind.as_deref() {
                        Some("read") => Some("Read"),
                        _ => None,
                    })
                    .or(tool.title.as_deref())
                    .or(tool.kind.as_deref())
                    .unwrap_or("Tool");
                item["toolName"] = json!(tool_name);
                item["input"] = tool.raw_input.clone();
                if let Some(raw_out) = &tool.raw_output {
                    item["output"] = raw_out.clone();
                } else if let Some(output) = format_tool_output(tool) {
                    item["output"] = json!(output);
                }
            }
        }
        vec![
            node,
            json!({
                "type": "turn_item.updated",
                "driver": driver,
                "turnItem": item,
            }),
        ]
    }

    async fn flush_coalesced_deltas(&self) {
        let now = now_iso(&self.hooks);
        let driver = self.flavor.driver();
        let mut out = Vec::new();
        if let Ok(mut st) = self.state.lock() {
            let instance_id = st.instance_id.clone();
            let text_updates = st.text_coalescer.flush_dirty();
            let reasoning_updates = st.reasoning_coalescer.flush_dirty();
            if let Some(turn) = &mut st.active_turn {
                for upd in text_updates {
                    if !turn.assistant_emitted || turn.assistant_text.is_empty() {
                        continue;
                    }
                    let scoped = scoped_native_id(&instance_id, &upd.item_id);
                    let message_id = ids::message_from_item(driver, &scoped);
                    let node_id = ids::node_from_item(driver, &scoped);
                    let turn_item_id = ids::turn_item_from_item(driver, &scoped);
                    let ordinal = turn.resolve_ordinal(&upd.item_id);
                    let native_ref =
                        json!({ "driver": driver, "nativeId": upd.item_id, "strength": "weak" });
                    let started = turn
                        .assistant_started_at
                        .clone()
                        .unwrap_or_else(|| now.clone());
                    out.push(json!({
                        "type": "message.updated",
                        "driver": driver,
                        "message": {
                            "createdBy": "agent",
                            "creationSource": "provider",
                            "id": message_id,
                            "threadId": turn.thread_id,
                            "runId": turn.run_id,
                            "nodeId": node_id,
                            "role": "assistant",
                            "text": turn.assistant_text,
                            "attachments": [],
                            "streaming": true,
                            "createdAt": started,
                            "updatedAt": now,
                        },
                    }));
                    out.push(json!({
                        "type": "turn_item.updated",
                        "driver": driver,
                        "turnItem": {
                            "id": turn_item_id,
                            "threadId": turn.thread_id,
                            "runId": turn.run_id,
                            "nodeId": node_id,
                            "providerThreadId": turn.provider_thread_id,
                            "providerTurnId": turn.provider_turn_id,
                            "nativeItemRef": native_ref,
                            "parentItemId": Value::Null,
                            "ordinal": ordinal,
                            "status": "running",
                            "title": Value::Null,
                            "startedAt": started,
                            "completedAt": Value::Null,
                            "updatedAt": now,
                            "type": "assistant_message",
                            "messageId": message_id,
                            "text": turn.assistant_text,
                            "streaming": true,
                        },
                    }));
                }
                for upd in reasoning_updates {
                    if !turn.reasoning_emitted || turn.reasoning_text.is_empty() {
                        continue;
                    }
                    let scoped = scoped_native_id(&instance_id, &upd.item_id);
                    let node_id = ids::node_from_item(driver, &scoped);
                    let turn_item_id = ids::turn_item_from_item(driver, &scoped);
                    let ordinal = turn.resolve_ordinal(&upd.item_id);
                    let native_ref =
                        json!({ "driver": driver, "nativeId": upd.item_id, "strength": "weak" });
                    let started = turn
                        .reasoning_started_at
                        .clone()
                        .unwrap_or_else(|| now.clone());
                    out.push(json!({
                        "type": "turn_item.updated",
                        "driver": driver,
                        "turnItem": {
                            "id": turn_item_id,
                            "threadId": turn.thread_id,
                            "runId": turn.run_id,
                            "nodeId": node_id,
                            "providerThreadId": turn.provider_thread_id,
                            "providerTurnId": turn.provider_turn_id,
                            "nativeItemRef": native_ref,
                            "parentItemId": Value::Null,
                            "ordinal": ordinal,
                            "status": "running",
                            "title": Value::Null,
                            "startedAt": started,
                            "completedAt": Value::Null,
                            "updatedAt": now,
                            "type": "reasoning",
                            "text": turn.reasoning_text,
                            "streaming": true,
                        },
                    }));
                }
            }
        }
        for ev in out {
            self.emit_event(ev).await;
        }
    }

    fn emit_plan_update(
        &self,
        instance_id: &str,
        turn: &mut ActiveTurn,
        entries: &[Value],
        now: &str,
        out: &mut Vec<Value>,
    ) {
        let driver = self.flavor.driver();
        let plan_id = turn
            .plan_id
            .get_or_insert_with(|| {
                ids::plan(&turn.thread_id, driver, &turn.run_id, &(self.hooks.uuid)())
            })
            .clone();
        let started = turn
            .plan_started_at
            .get_or_insert_with(|| now.to_string())
            .clone();
        let steps: Vec<Value> = entries
            .iter()
            .enumerate()
            .map(|(idx, e)| {
                json!({
                    "id": format!("acp-step-{}", idx + 1),
                    "text": e.get("content").and_then(Value::as_str).unwrap_or_default(),
                    "status": map_plan_status(e.get("status").and_then(Value::as_str)),
                })
            })
            .collect();
        turn.plan_steps = steps.clone();
        let native_id = format!(
            "{}:turn:{}:plan:legacy",
            turn.native_session_id, turn.provider_turn_ordinal
        );
        let scoped = scoped_native_id(instance_id, &native_id);
        let node_id = ids::node_from_item(driver, &scoped);
        let turn_item_id = ids::turn_item_from_item(driver, &scoped);
        let ordinal = turn.resolve_ordinal(&native_id);
        let native_ref = json!({ "driver": driver, "nativeId": native_id, "strength": "weak" });
        let all_completed = !steps.is_empty() && steps.iter().all(|s| s["status"] == "completed");
        let item_status = if all_completed {
            "completed"
        } else {
            "running"
        };
        let completed_at = if all_completed {
            json!(now)
        } else {
            Value::Null
        };
        out.push(json!({
            "type": "node.updated",
            "driver": driver,
            "node": {
                "id": node_id,
                "threadId": turn.thread_id,
                "runId": turn.run_id,
                "parentNodeId": turn.root_node_id,
                "rootNodeId": turn.root_node_id,
                "kind": "todo_list",
                "status": item_status,
                "countsForRun": false,
                "providerThreadId": turn.provider_thread_id,
                "providerTurnId": turn.provider_turn_id,
                "nativeItemRef": native_ref,
                "runtimeRequestId": Value::Null,
                "checkpointScopeId": Value::Null,
                "startedAt": started,
                "completedAt": completed_at,
            },
        }));
        out.push(json!({
            "type": "plan.updated",
            "driver": driver,
            "plan": {
                "id": plan_id,
                "threadId": turn.thread_id,
                "runId": turn.run_id,
                "nodeId": node_id,
                "status": if all_completed { "completed" } else { "active" },
                "kind": "todo_list",
                "steps": steps,
            },
        }));
        out.push(json!({
            "type": "turn_item.updated",
            "driver": driver,
            "turnItem": {
                "id": turn_item_id,
                "threadId": turn.thread_id,
                "runId": turn.run_id,
                "nodeId": node_id,
                "providerThreadId": turn.provider_thread_id,
                "providerTurnId": turn.provider_turn_id,
                "nativeItemRef": native_ref,
                "parentItemId": Value::Null,
                "ordinal": ordinal,
                "status": item_status,
                "title": Value::Null,
                "startedAt": started,
                "completedAt": completed_at,
                "updatedAt": now,
                "type": "todo_list",
                "planId": plan_id,
                "steps": steps,
            },
        }));
    }

    pub async fn handle_session_update(&self, params: &Value) {
        let Some(update) = params.get("update") else {
            return;
        };
        let Some(kind) = update.get("sessionUpdate").and_then(Value::as_str) else {
            return;
        };
        let now = now_iso(&self.hooks);
        let driver = self.flavor.driver();
        let mut to_emit = Vec::new();
        if let Some(thread_id) = self.keep_for_follow_up(params, update, kind) {
            let _ = self
                .events
                .send(SessionEvent::ContinuationRequested {
                    thread_id,
                    detail: None,
                    notification: None,
                })
                .await;
        }
        if let Ok(mut st) = self.state.lock() {
            st.last_activity = Instant::now();
            if PROMPT_ACTIVITY.contains(&kind) {
                st.prompt_progress = Instant::now();
            }
            let instance_id = st.instance_id.clone();
            if let Some(turn) = st.active_turn.as_mut() {
                self.apply_boundary(&instance_id, turn, update, kind, &now, &mut to_emit);
            }
            match kind {
                "prompt_suggestions_update" => {
                    let session = params["sessionId"].as_str();
                    if session == st.native_session_id.as_deref()
                        && self.flavor.client_capabilities()["session"]["promptSuggestions"]
                            .is_object()
                        && (self.hooks.prompt_suggestions)()
                        && let Some(turn) = st.prompted.as_ref()
                        && prompt_suggestion::can_suggest(turn)
                    {
                        to_emit.push(json!({
                            "type": "prompt_suggestion.updated",
                            "driver": driver,
                            "threadId": turn["threadId"],
                            "runId": turn["runId"],
                            "text": suggested_text(turn, &update["suggestions"]),
                        }));
                    }
                }
                "available_commands_update" => {
                    if let Some(cmds) = update.get("availableCommands").and_then(Value::as_array) {
                        st.available_commands = cmds.clone();
                    }
                }
                "config_option_update" => {
                    let update = &version_one_options(update);
                    if let Some(opts) = update.get("configOptions").and_then(Value::as_array) {
                        st.config_options = opts.clone();
                        st.model_config_id = extract_model_config_id(opts);
                        let models = extract_models(update);
                        if !models.is_empty() {
                            st.models = models;
                        }
                    }
                }
                "current_mode_update" => {
                    if let Some(mode_id) = update.get("currentModeId").and_then(Value::as_str)
                        && let Some(mode_state) = &mut st.mode_state
                    {
                        mode_state.current_mode_id = mode_id.to_string();
                    }
                }
                "agent_message_chunk" => {
                    if let Some(chunk) = update.get("content").and_then(extract_text_from_content)
                        && !chunk.is_empty()
                        && let Some(turn) = st.active_turn.as_mut()
                    {
                        let source = update["messageId"].as_str().filter(|id| !id.is_empty());
                        if source.is_some()
                            && turn.assistant_source_id.is_some()
                            && turn.assistant_source_id.as_deref() != source
                        {
                            self.close_assistant_segment(&instance_id, turn, &now, &mut to_emit);
                        }
                        if turn.assistant_source_id.is_none() {
                            turn.assistant_source_id = source.map(String::from);
                        }
                        let (turn_id, native_id) = {
                            self.close_reasoning_segment(&instance_id, turn, &now, &mut to_emit);
                            let nid = assistant_native_id(turn);
                            if turn.assistant_started_at.is_none() {
                                turn.assistant_started_at = Some(now.clone());
                            }
                            turn.assistant_text.push_str(&chunk);
                            if !turn.assistant_emitted {
                                turn.assistant_emitted = true;
                                let scoped = scoped_native_id(&instance_id, &nid);
                                let node_id = ids::node_from_item(driver, &scoped);
                                let message_id = ids::message_from_item(driver, &scoped);
                                let turn_item_id = ids::turn_item_from_item(driver, &scoped);
                                let ordinal = turn.resolve_ordinal(&nid);
                                let native_ref = json!({ "driver": driver, "nativeId": nid, "strength": "weak" });
                                let started = turn
                                    .assistant_started_at
                                    .clone()
                                    .unwrap_or_else(|| now.clone());
                                to_emit.push(json!({
                                    "type": "node.updated",
                                    "driver": driver,
                                    "node": {
                                        "id": node_id,
                                        "threadId": turn.thread_id,
                                        "runId": turn.run_id,
                                        "parentNodeId": turn.root_node_id,
                                        "rootNodeId": turn.root_node_id,
                                        "kind": "assistant_message",
                                        "status": "running",
                                        "countsForRun": false,
                                        "providerThreadId": turn.provider_thread_id,
                                        "providerTurnId": turn.provider_turn_id,
                                        "nativeItemRef": native_ref,
                                        "runtimeRequestId": Value::Null,
                                        "checkpointScopeId": Value::Null,
                                        "startedAt": started,
                                        "completedAt": Value::Null,
                                    },
                                }));
                                to_emit.push(json!({
                                    "type": "message.updated",
                                    "driver": driver,
                                    "message": {
                                        "createdBy": "agent",
                                        "creationSource": "provider",
                                        "id": message_id,
                                        "threadId": turn.thread_id,
                                        "runId": turn.run_id,
                                        "nodeId": node_id,
                                        "role": "assistant",
                                        "text": turn.assistant_text,
                                        "attachments": [],
                                        "streaming": true,
                                        "createdAt": started,
                                        "updatedAt": now,
                                    },
                                }));
                                to_emit.push(json!({
                                    "type": "turn_item.updated",
                                    "driver": driver,
                                    "turnItem": {
                                        "id": turn_item_id,
                                        "threadId": turn.thread_id,
                                        "runId": turn.run_id,
                                        "nodeId": node_id,
                                        "providerThreadId": turn.provider_thread_id,
                                        "providerTurnId": turn.provider_turn_id,
                                        "nativeItemRef": native_ref,
                                        "parentItemId": Value::Null,
                                        "ordinal": ordinal,
                                        "status": "running",
                                        "title": Value::Null,
                                        "startedAt": started,
                                        "completedAt": Value::Null,
                                        "updatedAt": now,
                                        "type": "assistant_message",
                                        "messageId": message_id,
                                        "text": turn.assistant_text,
                                        "streaming": true,
                                    },
                                }));
                                (String::new(), String::new())
                            } else {
                                (turn.provider_turn_id.clone(), nid)
                            }
                        };
                        if !turn_id.is_empty() {
                            st.text_coalescer.append(&turn_id, &native_id, &chunk);
                        }
                    }
                }
                "agent_thought_chunk" => {
                    if let Some(chunk) = update.get("content").and_then(extract_text_from_content)
                        && !chunk.is_empty()
                        && let Some(turn) = st.active_turn.as_mut()
                    {
                        let (turn_id, native_id) = {
                            self.close_assistant_segment(&instance_id, turn, &now, &mut to_emit);
                            let nid = format!(
                                "{}:turn:{}:reasoning:{}",
                                turn.native_session_id,
                                turn.provider_turn_ordinal,
                                turn.reasoning_seq
                            );
                            if turn.reasoning_started_at.is_none() {
                                turn.reasoning_started_at = Some(now.clone());
                            }
                            turn.reasoning_text.push_str(&chunk);
                            if !turn.reasoning_emitted {
                                turn.reasoning_emitted = true;
                                let scoped = scoped_native_id(&instance_id, &nid);
                                let node_id = ids::node_from_item(driver, &scoped);
                                let turn_item_id = ids::turn_item_from_item(driver, &scoped);
                                let ordinal = turn.resolve_ordinal(&nid);
                                let native_ref = json!({ "driver": driver, "nativeId": nid, "strength": "weak" });
                                let started = turn
                                    .reasoning_started_at
                                    .clone()
                                    .unwrap_or_else(|| now.clone());
                                to_emit.push(json!({
                                    "type": "node.updated",
                                    "driver": driver,
                                    "node": {
                                        "id": node_id,
                                        "threadId": turn.thread_id,
                                        "runId": turn.run_id,
                                        "parentNodeId": turn.root_node_id,
                                        "rootNodeId": turn.root_node_id,
                                        "kind": "reasoning",
                                        "status": "running",
                                        "countsForRun": false,
                                        "providerThreadId": turn.provider_thread_id,
                                        "providerTurnId": turn.provider_turn_id,
                                        "nativeItemRef": native_ref,
                                        "runtimeRequestId": Value::Null,
                                        "checkpointScopeId": Value::Null,
                                        "startedAt": started,
                                        "completedAt": Value::Null,
                                    },
                                }));
                                to_emit.push(json!({
                                    "type": "turn_item.updated",
                                    "driver": driver,
                                    "turnItem": {
                                        "id": turn_item_id,
                                        "threadId": turn.thread_id,
                                        "runId": turn.run_id,
                                        "nodeId": node_id,
                                        "providerThreadId": turn.provider_thread_id,
                                        "providerTurnId": turn.provider_turn_id,
                                        "nativeItemRef": native_ref,
                                        "parentItemId": Value::Null,
                                        "ordinal": ordinal,
                                        "status": "running",
                                        "title": Value::Null,
                                        "startedAt": started,
                                        "completedAt": Value::Null,
                                        "updatedAt": now,
                                        "type": "reasoning",
                                        "text": turn.reasoning_text,
                                        "streaming": true,
                                    },
                                }));
                                (String::new(), String::new())
                            } else {
                                (turn.provider_turn_id.clone(), nid)
                            }
                        };
                        if !turn_id.is_empty() {
                            st.reasoning_coalescer.append(&turn_id, &native_id, &chunk);
                        }
                    }
                }
                "tool_call" | "tool_call_update" => {
                    if let Some(call_id) = update.get("toolCallId").and_then(Value::as_str)
                        && st.active_turn.is_some()
                    {
                        let parent_sid = st.native_session_id.clone().unwrap_or_default();
                        let child_sid = self
                            .flavor
                            .child_tool_session_id(call_id, &parent_sid)
                            .map(String::from);
                        let swarm_info = self.flavor.swarm_add_info(update);
                        let is_subagent = child_sid.is_some()
                            || swarm_info.is_some()
                            || self.flavor.is_subagent_tool_call(update);
                        let plan_entries = self.flavor.update_steps_plan(update);
                        let Some(turn) = &mut st.active_turn else {
                            return;
                        };
                        self.close_reasoning_segment(&instance_id, turn, &now, &mut to_emit);
                        self.close_assistant_segment(&instance_id, turn, &now, &mut to_emit);
                        if let Some(entries) = plan_entries {
                            self.emit_plan_update(&instance_id, turn, &entries, &now, &mut to_emit);
                        } else if is_subagent || turn.subagents.contains_key(call_id) {
                            turn.has_subagents = true;
                            let ord = turn.resolve_ordinal(call_id);
                            let child_key = ids::join(
                                "thread",
                                &[
                                    "provider",
                                    driver,
                                    "provider-instance",
                                    &instance_id,
                                    "native-thread",
                                    &format!("{}:task:{call_id}", turn.native_session_id),
                                ],
                            );
                            let child_thread_id = {
                                use sha2::{Digest, Sha256};
                                let digest = Sha256::digest(child_key.as_bytes());
                                let mut out = String::from("thread:subagent:");
                                for b in digest.iter().take(8) {
                                    use std::fmt::Write;
                                    let _ = write!(out, "{b:02x}");
                                }
                                out
                            };
                            let is_new = !turn.subagents.contains_key(call_id);
                            let entry =
                                turn.subagents
                                    .entry(call_id.to_string())
                                    .or_insert_with(|| SubagentState {
                                        call_id: call_id.to_string(),
                                        child_thread_id,
                                        prompt: update
                                            .get("title")
                                            .and_then(Value::as_str)
                                            .unwrap_or("Subagent")
                                            .to_string(),
                                        title: "Antigravity subagent batch".to_string(),
                                        model: swarm_info.as_ref().and_then(|(_, m)| m.clone()),
                                        status: "running".to_string(),
                                        ordinal: ord,
                                        started_at: now.clone(),
                                    });
                            if let Some(t) = update.get("title").and_then(Value::as_str) {
                                entry.prompt = t.to_string();
                            }
                            if let Some((_, ref m)) = swarm_info
                                && m.is_some()
                            {
                                entry.model = m.clone();
                            }
                            if update.get("status").and_then(Value::as_str) == Some("failed") {
                                entry.status = "failed".to_string();
                            }
                            let sub = entry.clone();
                            let scoped = scoped_native_id(&instance_id, &sub.call_id);
                            let node_id = ids::node_from_item(driver, &scoped);
                            let turn_item_id = ids::turn_item_from_item(driver, &scoped);
                            let child_root_id =
                                ids::node_from_item(driver, &format!("{scoped}:child-root"));
                            let native_ref = json!({
                                "driver": driver,
                                "nativeId": sub.call_id,
                                "strength": "strong",
                            });
                            if is_new {
                                let parent_model = turn
                                    .app_thread
                                    .get("modelSelection")
                                    .cloned()
                                    .unwrap_or_else(|| json!({ "instanceId": instance_id, "model": Value::Null }));
                                let child_model = if let Some(m) = &sub.model {
                                    let mut cm = parent_model;
                                    cm["model"] = json!(m);
                                    cm
                                } else {
                                    parent_model
                                };
                                let parent_root = turn
                                    .app_thread
                                    .get("lineage")
                                    .and_then(|l| l.get("rootThreadId"))
                                    .and_then(Value::as_str)
                                    .unwrap_or(&turn.thread_id);
                                let project_id = turn
                                    .app_thread
                                    .get("projectId")
                                    .and_then(Value::as_str)
                                    .unwrap_or("project:adapter-harness");
                                let runtime_mode = turn
                                    .app_thread
                                    .get("runtimeMode")
                                    .and_then(Value::as_str)
                                    .unwrap_or("full-access");
                                let interaction_mode = turn
                                    .app_thread
                                    .get("interactionMode")
                                    .and_then(Value::as_str)
                                    .unwrap_or("default");
                                let worktree_path = turn
                                    .app_thread
                                    .get("worktreePath")
                                    .cloned()
                                    .unwrap_or(Value::Null);
                                to_emit.push(json!({
                                    "type": "app_thread.created",
                                    "driver": driver,
                                    "appThread": {
                                        "id": sub.child_thread_id,
                                        "createdBy": "agent",
                                        "creationSource": "provider",
                                        "projectId": project_id,
                                        "title": sub.title,
                                        "providerInstanceId": instance_id,
                                        "modelSelection": child_model,
                                        "runtimeMode": runtime_mode,
                                        "interactionMode": interaction_mode,
                                        "branch": turn.app_thread.get("branch").cloned().unwrap_or(Value::Null),
                                        "worktreePath": worktree_path,
                                        "activeProviderThreadId": Value::Null,
                                        "lineage": {
                                            "parentThreadId": turn.thread_id,
                                            "relationshipToParent": "subagent",
                                            "rootThreadId": parent_root,
                                        },
                                        "forkedFrom": {
                                            "type": "node",
                                            "nodeId": node_id,
                                        },
                                        "createdAt": sub.started_at,
                                        "updatedAt": sub.started_at,
                                        "archivedAt": Value::Null,
                                        "settledOverride": Value::Null,
                                        "settledAt": Value::Null,
                                        "lastVisitedAt": Value::Null,
                                        "deletedAt": Value::Null,
                                        "titleRegeneration": Value::Null,
                                        "titleRenamed": false,
                                        "linkedPullRequest": Value::Null,
                                        "pullRequests": [],
                                        "issues": [],
                                        "snoozedUntil": Value::Null,
                                        "snoozedAt": Value::Null,
                                        "pinnedAt": Value::Null,
                                        "pinOrderKey": Value::Null,
                                        "autoSettleDisabledAt": Value::Null,
                                        "guestShare": Value::Null,
                                    },
                                }));
                                let prompt_scoped = format!("{scoped}:prompt");
                                let prompt_msg_id = ids::message_from_item(driver, &prompt_scoped);
                                let prompt_item_id =
                                    ids::turn_item_from_item(driver, &prompt_scoped);
                                let prompt_ref = json!({
                                    "driver": driver,
                                    "nativeId": format!("{}:prompt", sub.call_id),
                                    "strength": "weak",
                                });
                                to_emit.push(json!({
                                    "type": "message.updated",
                                    "driver": driver,
                                    "message": {
                                        "createdBy": "agent",
                                        "creationSource": "provider",
                                        "id": prompt_msg_id,
                                        "threadId": sub.child_thread_id,
                                        "runId": Value::Null,
                                        "nodeId": child_root_id,
                                        "role": "user",
                                        "senderThreadId": turn.thread_id,
                                        "text": sub.prompt,
                                        "attachments": [],
                                        "streaming": false,
                                        "createdAt": sub.started_at,
                                        "updatedAt": sub.started_at,
                                    },
                                }));
                                to_emit.push(json!({
                                    "type": "turn_item.updated",
                                    "driver": driver,
                                    "turnItem": {
                                        "id": prompt_item_id,
                                        "threadId": sub.child_thread_id,
                                        "runId": Value::Null,
                                        "nodeId": child_root_id,
                                        "providerThreadId": Value::Null,
                                        "providerTurnId": Value::Null,
                                        "nativeItemRef": prompt_ref,
                                        "parentItemId": Value::Null,
                                        "ordinal": 100,
                                        "status": "completed",
                                        "title": Value::Null,
                                        "startedAt": sub.started_at,
                                        "completedAt": sub.started_at,
                                        "updatedAt": sub.started_at,
                                        "messageId": prompt_msg_id,
                                        "text": sub.prompt,
                                        "createdBy": "agent",
                                        "creationSource": "provider",
                                        "type": "user_message",
                                        "senderThreadId": turn.thread_id,
                                        "inputIntent": "turn_start",
                                        "attachments": [],
                                    },
                                }));
                            }
                            to_emit.push(json!({
                                "type": "node.updated",
                                "driver": driver,
                                "node": {
                                    "id": node_id,
                                    "threadId": turn.thread_id,
                                    "runId": turn.run_id,
                                    "parentNodeId": turn.root_node_id,
                                    "rootNodeId": turn.root_node_id,
                                    "kind": "subagent",
                                    "status": sub.status,
                                    "countsForRun": false,
                                    "providerThreadId": turn.provider_thread_id,
                                    "providerTurnId": turn.provider_turn_id,
                                    "nativeItemRef": native_ref,
                                    "runtimeRequestId": Value::Null,
                                    "checkpointScopeId": Value::Null,
                                    "startedAt": sub.started_at,
                                    "completedAt": Value::Null,
                                },
                            }));
                            to_emit.push(json!({
                                "type": "subagent.updated",
                                "driver": driver,
                                "subagent": {
                                    "id": node_id,
                                    "threadId": turn.thread_id,
                                    "runId": turn.run_id,
                                    "parentNodeId": turn.root_node_id,
                                    "origin": "provider_native",
                                    "createdBy": "agent",
                                    "driver": driver,
                                    "providerInstanceId": instance_id,
                                    "providerThreadId": Value::Null,
                                    "childThreadId": sub.child_thread_id,
                                    "nativeTaskRef": native_ref,
                                    "prompt": sub.prompt,
                                    "title": sub.title,
                                    "result": Value::Null,
                                    "startedAt": sub.started_at,
                                    "model": sub.model,
                                    "status": sub.status,
                                    "completedAt": Value::Null,
                                    "updatedAt": now,
                                },
                            }));
                            to_emit.push(json!({
                                "type": "node.updated",
                                "driver": driver,
                                "node": {
                                    "id": child_root_id,
                                    "threadId": sub.child_thread_id,
                                    "runId": Value::Null,
                                    "parentNodeId": Value::Null,
                                    "rootNodeId": child_root_id,
                                    "kind": "root_turn",
                                    "status": sub.status,
                                    "countsForRun": false,
                                    "providerThreadId": Value::Null,
                                    "providerTurnId": Value::Null,
                                    "nativeItemRef": native_ref,
                                    "runtimeRequestId": Value::Null,
                                    "checkpointScopeId": Value::Null,
                                    "startedAt": sub.started_at,
                                    "completedAt": Value::Null,
                                },
                            }));
                            to_emit.push(json!({
                                "type": "turn_item.updated",
                                "driver": driver,
                                "turnItem": {
                                    "id": turn_item_id,
                                    "threadId": turn.thread_id,
                                    "runId": turn.run_id,
                                    "nodeId": node_id,
                                    "providerThreadId": turn.provider_thread_id,
                                    "providerTurnId": turn.provider_turn_id,
                                    "nativeItemRef": native_ref,
                                    "parentItemId": Value::Null,
                                    "ordinal": sub.ordinal,
                                    "status": sub.status,
                                    "title": sub.title,
                                    "startedAt": sub.started_at,
                                    "completedAt": Value::Null,
                                    "updatedAt": now,
                                    "type": "subagent",
                                    "subagentId": node_id,
                                    "origin": "provider_native",
                                    "driver": driver,
                                    "providerInstanceId": instance_id,
                                    "childThreadId": sub.child_thread_id,
                                    "prompt": sub.prompt,
                                    "result": Value::Null,
                                },
                            }));
                        } else {
                            let native_tool_key =
                                format!("{}:tool:{call_id}", turn.native_session_id);
                            let ord = turn.resolve_ordinal(&native_tool_key);
                            let entry =
                                turn.tool_calls
                                    .entry(call_id.to_string())
                                    .or_insert_with(|| ToolState {
                                        tool_call_id: call_id.to_string(),
                                        kind: None,
                                        title: None,
                                        status: "pending".into(),
                                        raw_input: json!({}),
                                        raw_output: None,
                                        content: None,
                                        locations: None,
                                        changed_paths: AcpChangedPaths::Known(Vec::new()),
                                        ordinal: ord,
                                        started_at: now.clone(),
                                    });
                            if let Some(k) = update.get("kind").and_then(Value::as_str) {
                                entry.kind = Some(k.to_string());
                            }
                            if let Some(t) = update.get("title").and_then(Value::as_str) {
                                entry.title = Some(t.to_string());
                            }
                            if let Some(raw_in) = update.get("rawInput") {
                                entry.raw_input = raw_in.clone();
                            }
                            if let Some(raw_out) = update.get("rawOutput") {
                                entry.raw_output = Some(raw_out.clone());
                            }
                            if let Some(content) = update.get("content") {
                                entry.content = Some(content.clone());
                            }
                            if let Some(locations) = update.get("locations") {
                                entry.locations = Some(locations.clone());
                            }
                            let new_paths = acp_changed_paths_of_tool_call(update);
                            entry.changed_paths = merge_acp_changed_paths(
                                Some(&entry.changed_paths),
                                Some(&new_paths),
                            );
                            entry.status =
                                map_tool_status(update.get("status").and_then(Value::as_str))
                                    .to_string();
                            // A command that fails as the turn is stopped was cut off.
                            if turn.cancelling && entry.status == "failed" {
                                entry.status = "interrupted".to_string();
                            }
                            let snapshot = entry.clone();
                            to_emit.extend(self.tool_events(
                                &instance_id,
                                turn,
                                &snapshot,
                                &snapshot.status,
                                &now,
                            ));
                            let outlives = self.flavor.tool_outlives_prompt(&json!({
                                "toolCallId": snapshot.tool_call_id,
                                "kind": snapshot.kind,
                                "title": snapshot.title,
                                "rawInput": snapshot.raw_input,
                            }));
                            if outlives && matches!(snapshot.status.as_str(), "pending" | "running")
                            {
                                st.background_tool_ids.insert(snapshot.tool_call_id.clone());
                            } else if matches!(
                                snapshot.status.as_str(),
                                "completed" | "failed" | "interrupted"
                            ) {
                                st.background_tool_ids.remove(&snapshot.tool_call_id);
                            }
                        }
                    }
                }
                "plan" => {
                    if let Some(entries) = update.get("entries").and_then(Value::as_array)
                        && let Some(turn) = &mut st.active_turn
                    {
                        self.close_reasoning_segment(&instance_id, turn, &now, &mut to_emit);
                        self.close_assistant_segment(&instance_id, turn, &now, &mut to_emit);
                        self.emit_plan_update(&instance_id, turn, entries, &now, &mut to_emit);
                    }
                }
                "usage_update" => {
                    if let (Some(used), Some(size)) = (
                        update.get("used").and_then(Value::as_u64),
                        update.get("size").and_then(Value::as_u64),
                    ) && let Some(pt) = &mut st.provider_thread
                    {
                        pt["contextUsage"] = json!({
                            "usedTokens": used,
                            "maxTokens": size,
                        });
                        pt["updatedAt"] = json!(now);
                        to_emit.push(json!({
                            "type": "provider_thread.updated",
                            "driver": driver,
                            "providerThread": pt.clone(),
                        }));
                    }
                }
                "session_info_update" => {
                    if let Some(title) = update.get("title").and_then(Value::as_str)
                        && let Some(pt) = &mut st.provider_thread
                    {
                        pt["title"] = json!(title);
                        pt["updatedAt"] = json!(now);
                        to_emit.push(json!({
                            "type": "provider_thread.updated",
                            "driver": driver,
                            "providerThread": pt.clone(),
                        }));
                    }
                }
                _ => {}
            }
        }
        for ev in to_emit {
            self.emit_event(ev).await;
        }
        self.close_when_quiet(kind);
    }

    /// Keeps an update that arrives with no turn open, when the agent speaks up
    /// after background work. The thread to start a turn for, once it has said
    /// something worth one.
    fn keep_for_follow_up(&self, params: &Value, update: &Value, kind: &str) -> Option<String> {
        if !self.flavor.follows_background_work() || self.needs_restart() {
            return None;
        }
        let mut st = self.state.lock().ok()?;
        if st.active_turn.is_some()
            || st.prompted.is_none()
            || params["sessionId"].as_str() != st.native_session_id.as_deref()
        {
            return None;
        }
        let spoken = update["content"]["text"]
            .as_str()
            .is_some_and(|text| !text.trim().is_empty());
        let tool = matches!(kind, "tool_call" | "tool_call_update");
        let evidence = match kind {
            "agent_message_chunk" => spoken,
            "agent_thought_chunk" | "plan" | "usage_update" => true,
            _ => tool,
        };
        if !evidence {
            return None;
        }
        st.wake.push(params.clone());
        let finished = matches!(update["status"].as_str(), Some("completed" | "failed"));
        if st.wake_requested || !(kind == "agent_message_chunk" && spoken || tool && finished) {
            return None;
        }
        st.wake_requested = true;
        st.thread_id.clone()
    }

    /// Closes an answered turn once nothing runs and the agent stays quiet.
    fn close_when_quiet(&self, kind: &str) {
        let Some(me) = self.me.get().and_then(Weak::upgrade) else {
            return;
        };
        let Ok(mut st) = self.state.lock() else {
            return;
        };
        let running = !st.background_tool_ids.is_empty() || !st.pending_requests.is_empty();
        let Some(turn) = st.active_turn.as_mut() else {
            return;
        };
        match kind {
            "usage_update" => turn.reply_open = false,
            "agent_message_chunk" | "agent_thought_chunk" | "tool_call" | "tool_call_update" => {
                turn.reply_open = true;
            }
            _ => {}
        }
        if !turn.answered {
            return;
        }
        turn.news += 1;
        if running {
            return;
        }
        let quiet = if turn.reply_open {
            OPEN_REPLY_QUIET
        } else {
            FINALIZE_QUIET
        };
        let (turn_id, news) = (turn.provider_turn_id.clone(), turn.news);
        drop(st);
        tokio::spawn(async move {
            tokio::time::sleep(quiet).await;
            me.close_answered_turn(&turn_id, Some(news), "completed")
                .await;
        });
    }

    /// Ends a turn whose prompt ended earlier, unless it has had news since.
    async fn close_answered_turn(&self, turn_id: &str, news: Option<u64>, status: &str) {
        let now = now_iso(&self.hooks);
        let events = if let Ok(mut st) = self.state.lock()
            && st.active_turn.as_ref().is_some_and(|turn| {
                turn.answered
                    && turn.provider_turn_id == turn_id
                    && news.is_none_or(|news| turn.news == news)
            }) {
            let _ = st.text_coalescer.flush_dirty();
            let _ = st.reasoning_coalescer.flush_dirty();
            let mut out = self.drain_pending_events(&mut st, "cancelled", &now);
            let Some(mut turn) = st.active_turn.take() else {
                return;
            };
            let instance_id = st.instance_id.clone();
            let mut pt = st.provider_thread.clone();
            out.extend(self.settle_turn_events(
                &instance_id,
                &mut pt,
                &mut turn,
                status,
                None,
                &now,
            ));
            st.provider_thread = pt;
            out
        } else {
            return;
        };
        for event in events {
            self.emit_event(event).await;
        }
    }

    /// Holds a question asked with no turn open, and asks for the turn to show
    /// it in. Gives the request back when it is not one of those.
    async fn hold_for_follow_up(&self, req: IncomingRequest) -> Option<IncomingRequest> {
        let asks = matches!(
            req.method.as_str(),
            "session/request_permission" | "elicitation/create"
        );
        if !asks || !self.flavor.follows_background_work() || self.needs_restart() {
            return Some(req);
        }
        let thread_id = {
            let Ok(mut st) = self.state.lock() else {
                return Some(req);
            };
            if st.active_turn.is_some() || st.prompted.is_none() {
                return Some(req);
            }
            st.held_requests.push(req);
            (!std::mem::replace(&mut st.wake_requested, true))
                .then(|| st.thread_id.clone())
                .flatten()
        };
        if let Some(thread_id) = thread_id {
            let _ = self
                .events
                .send(SessionEvent::ContinuationRequested {
                    thread_id,
                    detail: None,
                    notification: None,
                })
                .await;
        }
        None
    }

    async fn handle_incoming_request(&self, req: IncomingRequest) {
        let Some(req) = self.hold_for_follow_up(req).await else {
            return;
        };
        match req.method.as_str() {
            "session/request_permission" => {
                self.handle_permission_request(req).await;
            }
            "elicitation/create" => {
                self.handle_elicitation_request(req).await;
            }
            "fs/read_text_file" => {
                let (cwd, extra_roots) = self
                    .state
                    .lock()
                    .ok()
                    .map(|st| {
                        let c = st
                            .runtime_policy
                            .cwd
                            .clone()
                            .or_else(|| st.cwd.clone())
                            .unwrap_or_default();
                        let roots: Vec<PathBuf> = st
                            .runtime_policy
                            .extra_roots
                            .iter()
                            .map(PathBuf::from)
                            .collect();
                        (PathBuf::from(c), roots)
                    })
                    .unwrap_or_else(|| (PathBuf::new(), Vec::new()));
                let mut extra_roots = extra_roots;
                if self.flavor.reads_attachments() {
                    extra_roots.push(self.config.attachments_dir.clone());
                }
                let caps = self.flavor.client_capabilities();
                let allowed = caps
                    .get("fs")
                    .and_then(|f| f.get("readTextFile"))
                    .and_then(Value::as_bool)
                    == Some(true);
                if !allowed {
                    let _ = self
                        .conn()
                        .respond_error(req.id, -32601, "fs/read_text_file not enabled", None)
                        .await;
                    return;
                }
                match super::fs::handle_read_text_file(&req.params, &cwd, &extra_roots) {
                    Ok(result) => {
                        let _ = self.conn().respond(req.id, result).await;
                    }
                    Err(err) => {
                        let _ = self
                            .conn()
                            .respond_error(req.id, err.code(), &err.message(), None)
                            .await;
                    }
                }
            }
            "_mcp/connect" => {
                if let Some(handler) = self.flavor.mcp_handler() {
                    match handler.connect(&req.params).await {
                        Ok(res) => {
                            let _ = self.conn().respond(req.id, res).await;
                        }
                        Err(err) => {
                            let _ = self
                                .conn()
                                .respond_error(req.id, -32000, &err.to_string(), None)
                                .await;
                        }
                    }
                } else {
                    let _ = self
                        .conn()
                        .respond(
                            req.id,
                            json!({ "ok": false, "error": "no MCP bridge attached" }),
                        )
                        .await;
                }
            }
            "_mcp/message" => {
                if let Some(handler) = self.flavor.mcp_handler() {
                    match handler.message(&req.params).await {
                        Ok(res) => {
                            let _ = self.conn().respond(req.id, res).await;
                        }
                        Err(err) => {
                            let _ = self
                                .conn()
                                .respond_error(req.id, -32000, &err.to_string(), None)
                                .await;
                        }
                    }
                } else {
                    let _ = self
                        .conn()
                        .respond(
                            req.id,
                            json!({ "ok": false, "error": "no MCP bridge attached" }),
                        )
                        .await;
                }
            }
            "_mcp/disconnect" => {
                if let Some(handler) = self.flavor.mcp_handler() {
                    let res = handler
                        .disconnect(&req.params)
                        .await
                        .unwrap_or_else(|_| json!({}));
                    let _ = self.conn().respond(req.id, res).await;
                } else {
                    let _ = self.conn().respond(req.id, json!({})).await;
                }
            }
            "_mcp/notification" => {
                if let Some(handler) = self.flavor.mcp_handler() {
                    let _ = handler.notification(&req.params).await;
                }
                let _ = self.conn().respond(req.id, json!({})).await;
            }
            _ => {
                let _ = self
                    .conn()
                    .respond_error(
                        req.id,
                        -32601,
                        &format!("Method not supported: {}", req.method),
                        None,
                    )
                    .await;
            }
        }
    }

    async fn handle_permission_request(&self, req: IncomingRequest) {
        let now = now_iso(&self.hooks);
        let driver = self.flavor.driver();
        if let Some(user_input) = self.flavor.extract_user_input_request(&req.params) {
            let emit_batch = if let Ok(mut st) = self.state.lock() {
                let instance_id = st.instance_id.clone();
                let provider_session_id = st.provider_session_id.clone();
                let Some(turn) = &mut st.active_turn else {
                    return;
                };
                let mut events = Vec::new();
                self.close_reasoning_segment(&instance_id, turn, &now, &mut events);
                self.asked(
                    &instance_id,
                    turn,
                    req.params["toolCall"]["toolCallId"].as_str(),
                    &now,
                    &mut events,
                );
                self.close_assistant_segment(&instance_id, turn, &now, &mut events);
                let native_id = req
                    .params
                    .get("toolCall")
                    .and_then(|t| t.get("toolCallId"))
                    .and_then(Value::as_str)
                    .unwrap_or("interaction")
                    .to_string();
                let question_item_key = format!("{}:question:{native_id}", turn.native_session_id);
                let scoped = scoped_native_id(&instance_id, &question_item_key);
                let request_id = ids::runtime_request(
                    driver,
                    &turn.provider_turn_id,
                    &native_id,
                    &(self.hooks.uuid)(),
                );
                let node_id = ids::node_from_item(driver, &scoped);
                let item_id = ids::turn_item_from_item(driver, &scoped);
                let ord = turn.resolve_ordinal(&question_item_key);
                let native_ref = json!({
                    "driver": driver,
                    "nativeId": question_item_key,
                    "strength": "weak",
                });
                let native_req_ref = json!({
                    "driver": driver,
                    "nativeId": native_id,
                    "strength": "weak",
                });
                let pending = PendingPermission {
                    rpc_id: req.id,
                    request: req.params,
                    is_flavor_user_input: true,
                    provider_thread_id: turn.provider_thread_id.clone(),
                    provider_turn_id: turn.provider_turn_id.clone(),
                    thread_id: turn.thread_id.clone(),
                    node_id: node_id.clone(),
                    item_id: item_id.clone(),
                };
                events.push(json!({
                    "type": "node.updated",
                    "driver": driver,
                    "node": {
                        "id": node_id,
                        "threadId": pending.thread_id,
                        "runId": turn.run_id,
                        "parentNodeId": turn.root_node_id,
                        "rootNodeId": turn.root_node_id,
                        "kind": "user_input_request",
                        "status": "waiting",
                        "countsForRun": false,
                        "providerThreadId": pending.provider_thread_id,
                        "providerTurnId": pending.provider_turn_id,
                        "nativeItemRef": native_ref,
                        "runtimeRequestId": request_id,
                        "checkpointScopeId": Value::Null,
                        "startedAt": now,
                        "completedAt": Value::Null,
                    },
                }));
                events.push(json!({
                    "type": "runtime_request.updated",
                    "driver": driver,
                    "threadId": pending.thread_id,
                    "runtimeRequest": {
                        "id": request_id,
                        "nodeId": node_id,
                        "providerTurnId": pending.provider_turn_id,
                        "nativeRequestRef": native_req_ref,
                        "kind": "user_input",
                        "status": "pending",
                        "responseCapability": {
                            "type": "live",
                            "providerSessionId": provider_session_id,
                        },
                        "createdAt": now,
                        "resolvedAt": Value::Null,
                    },
                }));
                events.push(json!({
                    "type": "turn_item.updated",
                    "driver": driver,
                    "turnItem": {
                        "id": item_id,
                        "threadId": pending.thread_id,
                        "runId": turn.run_id,
                        "nodeId": node_id,
                        "providerThreadId": pending.provider_thread_id,
                        "providerTurnId": pending.provider_turn_id,
                        "nativeItemRef": native_ref,
                        "parentItemId": Value::Null,
                        "ordinal": ord,
                        "status": "waiting",
                        "title": Value::Null,
                        "startedAt": now,
                        "completedAt": Value::Null,
                        "updatedAt": now,
                        "type": "user_input_request",
                        "requestId": request_id,
                        "questions": user_input.questions,
                    },
                }));
                st.pending_requests
                    .insert(request_id, PendingRequest::Permission(pending));
                events
            } else {
                Vec::new()
            };
            for ev in emit_batch {
                self.emit_event(ev).await;
            }
            return;
        }

        let (mut tool_kind, changed_paths, mut prompt, native_id) = {
            let tool_call = req.params.get("toolCall").unwrap_or(&Value::Null);
            let cmd_prompt = tool_call
                .get("rawInput")
                .and_then(|r| {
                    r.get("CommandLine")
                        .or_else(|| r.get("command"))
                        .or_else(|| r.get("command_line"))
                })
                .and_then(Value::as_str);
            (
                tool_call
                    .get("kind")
                    .and_then(Value::as_str)
                    .map(String::from),
                acp_changed_paths_of_tool_call(tool_call),
                cmd_prompt
                    .or_else(|| tool_call.get("title").and_then(Value::as_str))
                    .map(String::from),
                tool_call
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .unwrap_or("permission")
                    .to_string(),
            )
        };
        if let Ok(st) = self.state.lock()
            && let Some(turn) = &st.active_turn
            && let Some(existing) = turn.tool_calls.get(&native_id)
        {
            if tool_kind.is_none() {
                tool_kind = existing.kind.clone();
            }
            if let Some(cmd) = existing
                .raw_input
                .get("CommandLine")
                .or_else(|| existing.raw_input.get("command"))
                .or_else(|| existing.raw_input.get("command_line"))
                .and_then(Value::as_str)
            {
                prompt = Some(cmd.to_string());
            } else if prompt.is_none() {
                prompt = existing.title.clone();
            }
        }
        let prompt = prompt.unwrap_or_else(|| "Approve tool call".to_string());
        let disposition = self
            .state
            .lock()
            .ok()
            .map(|st| {
                let by_policy = acp_permission_disposition(
                    &st.runtime_policy,
                    tool_kind.as_deref(),
                    &changed_paths,
                );
                self.flavor.permission_disposition(
                    &st.runtime_policy,
                    &req.params,
                    by_policy,
                    &|name| self.hooks.mcp.is_ocean_tool(name),
                )
            })
            .unwrap_or(AcpPermissionDisposition::Ask);

        match disposition {
            AcpPermissionDisposition::Allow => {
                let outcome = pick_permission_option_id(&req.params, "accept")
                    .map(|option_id| json!({ "outcome": { "outcome": "selected", "optionId": option_id } }))
                    .unwrap_or_else(|| json!({ "outcome": { "outcome": "cancelled" } }));
                let _ = self.conn().respond(req.id, outcome).await;
                return;
            }
            AcpPermissionDisposition::Deny => {
                let outcome = pick_permission_option_id(&req.params, "decline")
                    .map(|option_id| json!({ "outcome": { "outcome": "selected", "optionId": option_id } }))
                    .unwrap_or_else(|| json!({ "outcome": { "outcome": "cancelled" } }));
                let _ = self.conn().respond(req.id, outcome).await;
                return;
            }
            AcpPermissionDisposition::Ask => {}
        }

        let options = self.flavor.approval_options(&req.params);
        let request_kind = acp_request_kind(tool_kind.as_deref());

        let mut cancel_rpc = None;
        let emit_batch = if let Ok(mut st) = self.state.lock() {
            let instance_id = st.instance_id.clone();
            let provider_session_id = st.provider_session_id.clone();
            if let Some(turn) = &mut st.active_turn {
                let mut events = Vec::new();
                self.close_reasoning_segment(&instance_id, turn, &now, &mut events);
                self.asked(
                    &instance_id,
                    turn,
                    Some(native_id.as_str()),
                    &now,
                    &mut events,
                );
                self.close_assistant_segment(&instance_id, turn, &now, &mut events);
                let request_id = ids::runtime_request(
                    driver,
                    &turn.provider_turn_id,
                    &native_id,
                    &(self.hooks.uuid)(),
                );
                let node_id = ids::approval_node(&request_id);
                let item_id = ids::approval_turn_item(&request_id);
                let ord =
                    turn.resolve_ordinal(&format!("{}:approval:{native_id}", turn.native_turn_id));
                let native_ref = json!({
                    "driver": driver,
                    "nativeId": native_id,
                    "strength": "weak",
                });
                let pending = PendingPermission {
                    rpc_id: req.id,
                    request: req.params,
                    is_flavor_user_input: false,
                    provider_thread_id: turn.provider_thread_id.clone(),
                    provider_turn_id: turn.provider_turn_id.clone(),
                    thread_id: turn.thread_id.clone(),
                    node_id: node_id.clone(),
                    item_id: item_id.clone(),
                };
                events.push(json!({
                    "type": "node.updated",
                    "driver": driver,
                    "node": {
                        "id": node_id,
                        "threadId": pending.thread_id,
                        "runId": turn.run_id,
                        "parentNodeId": turn.root_node_id,
                        "rootNodeId": turn.root_node_id,
                        "kind": "approval_request",
                        "status": "waiting",
                        "countsForRun": false,
                        "providerThreadId": pending.provider_thread_id,
                        "providerTurnId": pending.provider_turn_id,
                        "nativeItemRef": native_ref,
                        "runtimeRequestId": request_id,
                        "checkpointScopeId": Value::Null,
                        "startedAt": now,
                        "completedAt": Value::Null,
                    },
                }));
                events.push(json!({
                    "type": "runtime_request.updated",
                    "driver": driver,
                    "threadId": pending.thread_id,
                    "runtimeRequest": {
                        "id": request_id,
                        "nodeId": node_id,
                        "providerTurnId": pending.provider_turn_id,
                        "nativeRequestRef": native_ref,
                        "kind": request_kind,
                        "status": "pending",
                        "responseCapability": {
                            "type": "live",
                            "providerSessionId": provider_session_id,
                        },
                        "createdAt": now,
                        "resolvedAt": Value::Null,
                    },
                }));
                events.push(json!({
                    "type": "turn_item.updated",
                    "driver": driver,
                    "turnItem": {
                        "id": item_id,
                        "threadId": pending.thread_id,
                        "runId": turn.run_id,
                        "nodeId": node_id,
                        "providerThreadId": pending.provider_thread_id,
                        "providerTurnId": pending.provider_turn_id,
                        "nativeItemRef": native_ref,
                        "parentItemId": Value::Null,
                        "ordinal": ord,
                        "status": "waiting",
                        "title": Value::Null,
                        "startedAt": now,
                        "completedAt": Value::Null,
                        "updatedAt": now,
                        "type": "approval_request",
                        "requestId": request_id,
                        "requestKind": request_kind,
                        "prompt": prompt,
                    },
                }));
                if let (Some(opts), Some(last)) = (options, events.last_mut()) {
                    last["turnItem"]["options"] = json!(opts);
                }
                st.pending_requests
                    .insert(request_id, PendingRequest::Permission(pending));
                events
            } else {
                cancel_rpc = Some(req.id);
                Vec::new()
            }
        } else {
            Vec::new()
        };
        if let Some(id) = cancel_rpc {
            let _ = self
                .conn()
                .respond(id, json!({ "outcome": { "outcome": "cancelled" } }))
                .await;
            return;
        }
        for ev in emit_batch {
            self.emit_event(ev).await;
        }
    }

    async fn handle_elicitation_request(&self, req: IncomingRequest) {
        let message = req
            .params
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Please provide input.");
        let requested_schema = req.params.get("requestedSchema").unwrap_or(&Value::Null);
        let Some(form) = parse_elicitation_form(
            requested_schema,
            message,
            self.flavor.elicitation_allows_other(),
        ) else {
            let _ = self
                .conn()
                .respond(req.id, json!({ "action": "decline" }))
                .await;
            return;
        };
        let now = now_iso(&self.hooks);
        let driver = self.flavor.driver();
        let mut cancel_rpc = None;
        let emit_batch = if let Ok(mut st) = self.state.lock() {
            let instance_id = st.instance_id.clone();
            let provider_session_id = st.provider_session_id.clone();
            if let Some(turn) = &mut st.active_turn {
                let mut events = Vec::new();
                self.close_reasoning_segment(&instance_id, turn, &now, &mut events);
                self.asked(&instance_id, turn, None, &now, &mut events);
                self.close_assistant_segment(&instance_id, turn, &now, &mut events);
                let native_id = format!(
                    "{}:turn:{}:elicitation:{}",
                    turn.native_session_id, turn.provider_turn_ordinal, turn.elicitation_seq
                );
                turn.elicitation_seq += 1;
                let scoped = scoped_native_id(&instance_id, &native_id);
                let request_id = ids::runtime_request(
                    driver,
                    &turn.provider_turn_id,
                    &native_id,
                    &(self.hooks.uuid)(),
                );
                let node_id = ids::node_from_item(driver, &scoped);
                let item_id = ids::turn_item_from_item(driver, &scoped);
                let ord = turn.resolve_ordinal(&native_id);
                let native_ref = json!({
                    "driver": driver,
                    "nativeId": native_id,
                    "strength": "weak",
                });
                let mut questions = form.questions.clone();
                self.flavor
                    .transform_elicitation_questions(requested_schema, &mut questions);
                let pending = PendingElicitation {
                    rpc_id: req.id,
                    form,
                    provider_thread_id: turn.provider_thread_id.clone(),
                    provider_turn_id: turn.provider_turn_id.clone(),
                    thread_id: turn.thread_id.clone(),
                    node_id: node_id.clone(),
                    item_id: item_id.clone(),
                };
                events.push(json!({
                    "type": "node.updated",
                    "driver": driver,
                    "node": {
                        "id": node_id,
                        "threadId": pending.thread_id,
                        "runId": turn.run_id,
                        "parentNodeId": turn.root_node_id,
                        "rootNodeId": turn.root_node_id,
                        "kind": "user_input_request",
                        "status": "waiting",
                        "countsForRun": false,
                        "providerThreadId": pending.provider_thread_id,
                        "providerTurnId": pending.provider_turn_id,
                        "nativeItemRef": native_ref,
                        "runtimeRequestId": request_id,
                        "checkpointScopeId": Value::Null,
                        "startedAt": now,
                        "completedAt": Value::Null,
                    },
                }));
                events.push(json!({
                    "type": "runtime_request.updated",
                    "driver": driver,
                    "threadId": pending.thread_id,
                    "runtimeRequest": {
                        "id": request_id,
                        "nodeId": node_id,
                        "providerTurnId": pending.provider_turn_id,
                        "nativeRequestRef": native_ref,
                        "kind": "user_input",
                        "status": "pending",
                        "responseCapability": {
                            "type": "live",
                            "providerSessionId": provider_session_id,
                        },
                        "createdAt": now,
                        "resolvedAt": Value::Null,
                    },
                }));
                events.push(json!({
                    "type": "turn_item.updated",
                    "driver": driver,
                    "turnItem": {
                        "id": item_id,
                        "threadId": pending.thread_id,
                        "runId": turn.run_id,
                        "nodeId": node_id,
                        "providerThreadId": pending.provider_thread_id,
                        "providerTurnId": pending.provider_turn_id,
                        "nativeItemRef": native_ref,
                        "parentItemId": Value::Null,
                        "ordinal": ord,
                        "status": "waiting",
                        "title": Value::Null,
                        "startedAt": now,
                        "completedAt": Value::Null,
                        "updatedAt": now,
                        "type": "user_input_request",
                        "requestId": request_id,
                        "questions": questions,
                    },
                }));
                st.pending_requests
                    .insert(request_id, PendingRequest::Elicitation(pending));
                events
            } else {
                cancel_rpc = Some(req.id);
                Vec::new()
            }
        } else {
            Vec::new()
        };
        if let Some(id) = cancel_rpc {
            let _ = self.conn().respond(id, json!({ "action": "cancel" })).await;
            return;
        }
        for ev in emit_batch {
            self.emit_event(ev).await;
        }
    }
}

impl LiveSession for AcpSession {
    fn applies_model_selection(&self) -> bool {
        self.flavor.driver() == "antigravity"
    }

    fn apply_model_selection<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, ()> {
        Box::pin(async move {
            self.switch_to(input).await;
            Ok(())
        })
    }

    fn provider_session(&self) -> Value {
        self.state
            .lock()
            .map(|s| s.provider_session.clone())
            .unwrap_or_else(|_| json!({}))
    }

    fn ensure_thread<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, Value> {
        Box::pin(async move {
            if let Some(existing) = input
                .get("existingProviderThread")
                .and_then(|t| t.get("nativeThreadRef"))
                .and_then(|r| r.get("nativeId"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                let mut resume_input = input.clone();
                resume_input["providerThread"] = input["existingProviderThread"].clone();
                resume_input["providerThread"]["nativeThreadRef"]["nativeId"] = json!(existing);
                return self.resume_thread(&resume_input).await;
            }
            let cwd = input
                .get("runtimePolicy")
                .and_then(|p| p.get("cwd"))
                .and_then(Value::as_str)
                .map(String::from)
                .or_else(|| self.state.lock().ok().and_then(|s| s.cwd.clone()))
                .unwrap_or_else(|| ".".into());
            let policy = runtime_policy_from_input(input, Some(&cwd));
            if let Ok(mut st) = self.state.lock()
                && let Some(thread) = input["threadId"].as_str()
            {
                st.thread_id = Some(thread.to_string());
            }
            let session_id = if self.needs_restart() {
                self.restart(input).await?
            } else {
                self.new_session(&cwd).await?
            };
            let now = now_iso(&self.hooks);
            let driver = self.flavor.driver();
            let thread_id = input
                .get("threadId")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let (instance_id, provider_session_id) = self
                .state
                .lock()
                .map(|s| (s.instance_id.clone(), s.provider_session_id.clone()))
                .unwrap_or_default();
            let provider_thread = json!({
                "id": provider_thread_id_for(driver, &instance_id, &session_id),
                "driver": driver,
                "providerInstanceId": instance_id,
                "providerSessionId": provider_session_id,
                "appThreadId": thread_id,
                "ownerNodeId": Value::Null,
                "nativeThreadRef": { "driver": driver, "nativeId": session_id, "strength": "strong" },
                "nativeConversationHeadRef": Value::Null,
                "status": "idle",
                "firstRunOrdinal": Value::Null,
                "lastRunOrdinal": Value::Null,
                "handoffIds": [],
                "forkedFrom": Value::Null,
                "contextUsage": Value::Null,
                "nativeMetadata": { "itemIdentityVersion": 2 },
                "createdAt": now,
                "updatedAt": now,
            });
            if let Ok(mut st) = self.state.lock() {
                st.provider_thread = Some(provider_thread.clone());
                st.runtime_policy = policy;
                st.cwd = Some(cwd);
            }
            Ok(provider_thread)
        })
    }

    fn resume_thread<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, Value> {
        Box::pin(async move {
            let native_id = input
                .get("providerThread")
                .and_then(|t| t.get("nativeThreadRef"))
                .and_then(|r| r.get("nativeId"))
                .and_then(Value::as_str)
                .or_else(|| input.get("sessionId").and_then(Value::as_str))
                .ok_or_else(|| LiveError::Invalid("resumeThread missing native session id".into()))?
                .to_string();
            let cwd = input
                .get("runtimePolicy")
                .and_then(|p| p.get("cwd"))
                .and_then(Value::as_str)
                .map(String::from)
                .or_else(|| self.state.lock().ok().and_then(|s| s.cwd.clone()))
                .unwrap_or_else(|| ".".into());
            let policy = runtime_policy_from_input(input, Some(&cwd));
            if self.needs_restart() {
                self.restart(input).await?;
            }
            // The session that is already active is not loaded again: the next
            // turn sets it up for what changed.
            let active = self.state.lock().ok().and_then(|mut st| {
                if st.native_session_id.as_deref() != Some(native_id.as_str()) || st.ended {
                    return None;
                }
                st.runtime_policy = policy.clone();
                st.provider_thread.clone()
            });
            if let Some(provider_thread) = active {
                return Ok(provider_thread);
            }
            if let Ok(mut st) = self.state.lock() {
                st.configured = None;
                st.native_build = None;
                if let Some(thread) = input["providerThread"]["appThreadId"]
                    .as_str()
                    .or_else(|| input["threadId"].as_str())
                {
                    st.thread_id = Some(thread.to_string());
                }
            }
            if let Some(reason) = self.flavor.resume_refusal(&native_id, &cwd) {
                return Err(LiveError::Invalid(reason));
            }
            let resp = self.resume_session(&native_id, &cwd).await?;
            self.apply_session_setup(&resp);
            let now = now_iso(&self.hooks);
            let driver = self.flavor.driver();
            let mut provider_thread = input.get("providerThread").cloned().unwrap_or_else(|| {
                json!({
                    "id": ids::provider_thread(driver, &native_id),
                    "driver": driver,
                    "nativeThreadRef": { "nativeId": native_id },
                    "createdAt": now,
                })
            });
            provider_thread["status"] = json!("idle");
            provider_thread["updatedAt"] = json!(now);
            if let Ok(mut st) = self.state.lock() {
                st.native_session_id = Some(native_id);
                st.provider_thread = Some(provider_thread.clone());
                st.runtime_policy = policy;
                st.cwd = Some(cwd);
            }
            Ok(provider_thread)
        })
    }

    fn set_thread_title<'a>(&'a self, _input: &'a Value) -> LiveFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn start_turn<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, ()> {
        Box::pin(async move {
            if self.needs_restart() {
                self.restart_for_turn(input).await?;
            }
            let (
                session_id,
                instance_id,
                provider_thread_id,
                default_turn_ordinal,
                prev_instruction_state,
                prev_runtime_instructions,
            ) = self
                .state
                .lock()
                .ok()
                .and_then(|mut s| {
                    let sid = s.native_session_id.clone()?;
                    let inst = s.instance_id.clone();
                    let ptid = input
                        .get("providerThread")
                        .and_then(|t| t.get("id"))
                        .and_then(Value::as_str)
                        .map(String::from)
                        .or_else(|| {
                            s.provider_thread
                                .as_ref()
                                .and_then(|t| t.get("id"))
                                .and_then(Value::as_str)
                                .map(String::from)
                        })
                        .unwrap_or_else(|| {
                            provider_thread_id_for(self.flavor.driver(), &inst, &sid)
                        });
                    let ord = s.next_turn_ordinal;
                    s.next_turn_ordinal += 1;
                    s.last_activity = Instant::now();
                    Some((
                        sid,
                        inst,
                        ptid,
                        ord,
                        s.prompt_instruction_state.clone(),
                        s.prompt_runtime_instructions.clone(),
                    ))
                })
                .ok_or_else(|| LiveError::Invalid("no active ACP session for startTurn".into()))?;

            self.configure_session(input).await?;

            let driver = self.flavor.driver();
            let run_ordinal = input
                .get("runOrdinal")
                .and_then(Value::as_u64)
                .unwrap_or(default_turn_ordinal);
            let provider_turn_ordinal = input
                .get("providerTurnOrdinal")
                .and_then(Value::as_u64)
                .unwrap_or(default_turn_ordinal);
            let native_turn_id = format!("{session_id}:turn:{provider_turn_ordinal}");
            let provider_turn_id =
                ids::provider_turn(driver, &scoped_native_id(&instance_id, &native_turn_id));
            let thread_id = input
                .get("threadId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let run_id = input
                .get("runId")
                .and_then(Value::as_str)
                .map(String::from)
                .unwrap_or_else(|| format!("run:{thread_id}:{run_ordinal}"));
            let attempt_id = input
                .get("attemptId")
                .and_then(Value::as_str)
                .map(String::from)
                .unwrap_or_else(|| format!("run-attempt:{run_id}:1"));
            let root_node_id = input
                .get("rootNodeId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let raw_prompt_text = input
                .get("message")
                .and_then(|m| m.get("text"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let interaction_mode = input
                .get("runtimePolicy")
                .and_then(|p| p.get("interactionMode"))
                .and_then(Value::as_str)
                .unwrap_or("default")
                .to_string();
            let is_native_slash = raw_prompt_text.trim_start().starts_with('/');
            let tools = self.hooks.mcp.read(&thread_id);
            let has = |capability: &str| {
                tools.as_ref().is_some_and(|session| {
                    session["capabilities"]
                        .as_array()
                        .is_some_and(|all| all.iter().any(|one| one == capability))
                })
            };
            let instruction_state = AcpInstructionState {
                interaction_mode,
                has_ocean_mcp: tools.is_some(),
                has_device_tools: has("device"),
                has_browser_tools: has("preview"),
                tool_exposure: self
                    .flavor
                    .proxies_optional_tools()
                    .then(|| "deferred-proxy".to_string()),
            };
            let has_tools = instruction_state.has_ocean_mcp;
            let attached = input["message"]["attachments"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let message_text =
                attachments::text_with_paths(&self.config, &raw_prompt_text, &attached);
            let capabilities = self
                .state
                .lock()
                .map(|st| st.initialize_result["agentCapabilities"]["promptCapabilities"].clone())
                .unwrap_or_default();
            let blocks = self
                .flavor
                .attachment_blocks(&self.config, &attached, &capabilities)
                .transpose();
            let Ok(blocks) = blocks else {
                return Err(LiveError::Invalid(
                    "Failed to build ACP attachment prompt".into(),
                ));
            };
            let wrapped_text = if is_native_slash {
                message_text
            } else {
                wrap_prompt_with_instructions(
                    &message_text,
                    &instruction_state,
                    prev_instruction_state.as_ref(),
                )
            };
            // A driver that sends attachments itself also trims the text.
            let prompt_text = match &blocks {
                Some(_) => wrapped_text.trim(),
                None => &wrapped_text,
            };
            let model_opt = input
                .get("modelSelection")
                .and_then(|m| m.get("model"))
                .and_then(Value::as_str);
            let (effort, carried) = self
                .state
                .lock()
                .map(|st| {
                    let effort = st
                        .config_options
                        .iter()
                        .find(|option| is_acp_thought_level_option(option))
                        .and_then(|option| option["currentValue"].as_str())
                        .map(String::from);
                    (
                        effort,
                        self.flavor.appends_system_prompt(&st.initialize_result),
                    )
                })
                .unwrap_or_default();
            let feedback = has_tools
                .then(|| input["agentFeedback"].as_str())
                .flatten()
                .unwrap_or("off");
            let mut runtime_instructions = build_runtime_instructions(
                self.flavor.harness_name(),
                model_opt,
                effort.as_deref(),
                feedback,
                !carried,
            );
            let workspace = crate::live::codex_params::workspace_instructions(
                input.get("runtimePolicy").unwrap_or(&Value::Null),
            );
            if !workspace.is_empty() {
                runtime_instructions = format!("{runtime_instructions}\n\n{workspace}");
            }
            // The agent keeps its own history, so they are sent when they change.
            let include_runtime_instructions = !is_native_slash
                && prev_runtime_instructions.as_deref() != Some(runtime_instructions.as_str());
            let mut prompt_blocks = Vec::new();
            if !prompt_text.is_empty() {
                prompt_blocks.push(json!({ "type": "text", "text": prompt_text }));
            }
            prompt_blocks.extend(blocks.into_iter().flatten());
            if prompt_blocks.is_empty() {
                return Err(LiveError::Invalid(
                    "ACP turn requires non-empty text or attachments".into(),
                ));
            }
            if include_runtime_instructions {
                prompt_blocks.push(json!({ "type": "text", "text": runtime_instructions }));
            }
            let now = now_iso(&self.hooks);

            let active_pt = if let Ok(mut st) = self.state.lock() {
                st.runtime_policy = runtime_policy_from_input(input, st.cwd.as_deref());
                st.prompt_instruction_state = Some(instruction_state);
                if include_runtime_instructions {
                    st.prompt_runtime_instructions = Some(runtime_instructions);
                }
                if let Some(pt) = st.provider_thread.as_mut() {
                    pt["id"] = json!(provider_thread_id);
                    pt["status"] = json!("active");
                    if let Some(first) = input
                        .get("providerThread")
                        .and_then(|t| t.get("firstRunOrdinal"))
                    {
                        pt["firstRunOrdinal"] = first.clone();
                    }
                    if let Some(last) = input
                        .get("providerThread")
                        .and_then(|t| t.get("lastRunOrdinal"))
                    {
                        pt["lastRunOrdinal"] = last.clone();
                    }
                    if let Some(goal) = input.get("providerThread").and_then(|t| t.get("goal")) {
                        pt["goal"] = goal.clone();
                    }
                    if let Some(bg) = input
                        .get("providerThread")
                        .and_then(|t| t.get("pendingBackgroundTasks"))
                    {
                        pt["pendingBackgroundTasks"] = bg.clone();
                    }
                    pt["updatedAt"] = json!(now);
                }
                st.active_turn = Some(ActiveTurn {
                    thread_id: thread_id.clone(),
                    run_id,
                    run_ordinal,
                    provider_turn_ordinal,
                    attempt_id: attempt_id.clone(),
                    root_node_id: root_node_id.clone(),
                    provider_thread_id: provider_thread_id.clone(),
                    provider_turn_id: provider_turn_id.clone(),
                    native_turn_id: native_turn_id.clone(),
                    native_session_id: session_id.clone(),
                    assistant_text: String::new(),
                    assistant_started_at: None,
                    assistant_emitted: false,
                    assistant_seq: 0,
                    reasoning_text: String::new(),
                    reasoning_started_at: None,
                    reasoning_emitted: false,
                    reasoning_seq: 0,
                    elicitation_seq: 0,
                    plan_id: None,
                    plan_started_at: None,
                    plan_steps: Vec::new(),
                    item_ordinals: HashMap::new(),
                    subagents: HashMap::new(),
                    has_subagents: false,
                    tool_calls: HashMap::new(),
                    app_thread: input.get("appThread").cloned().unwrap_or_else(|| json!({})),
                    started_at: now.clone(),
                    cancelling: false,
                    usage: None,
                    prompts: 1,
                    waiting: None,
                    boundary: self.flavor.steer_boundary(),
                    pending_steers: Vec::new(),
                    reply_complete: false,
                    assistant_source_id: None,
                    last_reply: None,
                    answered: false,
                    reply_open: false,
                    news: 0,
                });
                st.provider_thread.clone()
            } else {
                None
            };

            self.emit_event(json!({
                "type": "provider_turn.updated",
                "driver": driver,
                "threadId": thread_id,
                "providerTurn": {
                    "id": provider_turn_id,
                    "providerThreadId": provider_thread_id,
                    "nodeId": root_node_id,
                    "runAttemptId": attempt_id,
                    "nativeTurnRef": {
                        "driver": driver,
                        "nativeId": native_turn_id,
                        "strength": "weak",
                    },
                    "ordinal": provider_turn_ordinal,
                    "status": "running",
                    "startedAt": now,
                    "completedAt": Value::Null,
                },
            }))
            .await;
            if let Some(pt) = active_pt {
                self.emit_event(json!({
                    "type": "provider_thread.updated",
                    "driver": driver,
                    "providerThread": pt,
                }))
                .await;
            }

            let follow_up = self.flavor.follows_background_work()
                && input["message"]["createdBy"] == "agent"
                && input["message"]["creationSource"] == "provider";
            let kept = self
                .state
                .lock()
                .map(|mut st| {
                    st.wake_requested = false;
                    st.prompted = Some(input.clone());
                    let kept = (
                        std::mem::take(&mut st.wake),
                        std::mem::take(&mut st.held_requests),
                    );
                    if follow_up && let Some(turn) = st.active_turn.as_mut() {
                        turn.answered = true;
                    }
                    kept
                })
                .unwrap_or_default();
            let (updates, requests) = kept;
            if follow_up {
                // As Node shows them: the question first, then what led to it.
                for request in requests {
                    self.handle_incoming_request(request).await;
                }
                for params in updates {
                    self.handle_session_update(&params).await;
                }
                self.close_when_quiet("");
                return Ok(());
            }
            // A new turn of the person's own leaves old questions unanswered.
            for request in requests {
                let _ = self
                    .conn()
                    .respond(request.id, json!({ "outcome": { "outcome": "cancelled" } }))
                    .await;
            }
            let baseline = self.flavor.snapshot_prompt_baseline(&session_id);
            self.note_progress();
            let reply = self
                .conn()
                .send(
                    "session/prompt",
                    json!({
                        "sessionId": session_id,
                        "prompt": prompt_blocks,
                    }),
                )
                .await;
            let prompt = Prompt {
                number: 1,
                previous: None,
                provider_turn_id,
                session_id,
                baseline,
                reply,
            };
            // Stop, approvals and answers reach the agent while the turn runs.
            self.follow(prompt)
        })
    }

    fn compact_thread<'a>(&'a self, _input: &'a Value) -> LiveFuture<'a, ()> {
        Box::pin(async {
            Err(LiveError::Unsupported(format!(
                "{} does not support compaction",
                self.flavor.driver()
            )))
        })
    }

    /// Sends the message as a prompt of its own while the turn's prompt is
    /// open, which `agy` takes as a steer.
    fn steer_turn<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, ()> {
        Box::pin(async move {
            let (initialize, capabilities) = self
                .state
                .lock()
                .map(|st| {
                    let initialize = st.initialize_result.clone();
                    let prompts = initialize["agentCapabilities"]["promptCapabilities"].clone();
                    (initialize, prompts)
                })
                .unwrap_or_default();
            if !self.flavor.steers_with_prompt(&initialize) {
                return Err(LiveError::Unsupported(format!(
                    "{} does not support active steering",
                    self.flavor.driver()
                )));
            }
            let message = &input["message"];
            let attached = message["attachments"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let text = attachments::text_with_paths(
                &self.config,
                message["text"].as_str().unwrap_or_default(),
                &attached,
            );
            let Ok(blocks) = self
                .flavor
                .attachment_blocks(&self.config, &attached, &capabilities)
                .transpose()
            else {
                return Err(LiveError::Invalid(
                    "Failed to build ACP attachment prompt".into(),
                ));
            };
            let text = match &blocks {
                Some(_) => text.trim(),
                None => &text,
            };
            let mut prompt = Vec::new();
            if !text.is_empty() {
                prompt.push(json!({ "type": "text", "text": text }));
            }
            prompt.extend(blocks.into_iter().flatten());

            let wanted = input["providerTurnId"].as_str().unwrap_or_default();
            let now = now_iso(&self.hooks);
            let (session_id, number, previous, events) = {
                let mut st = self
                    .state
                    .lock()
                    .map_err(|_| LiveError::Ended("the ACP session is gone".into()))?;
                let asking = !st.pending_requests.is_empty();
                let instance_id = st.instance_id.clone();
                let Some(turn) = st
                    .active_turn
                    .as_mut()
                    .filter(|turn| turn.provider_turn_id == wanted && !turn.cancelling)
                else {
                    return Err(LiveError::Invalid(format!(
                        "Provider turn {wanted} is not active and cannot be steered."
                    )));
                };
                if asking {
                    return Err(LiveError::SteerDeclined);
                }
                let mut events = Vec::new();
                let has_reply = turn.assistant_emitted || turn.last_reply.is_some();
                let pending = !turn.pending_steers.is_empty();
                let queued = turn
                    .boundary
                    .as_mut()
                    .map(|boundary| boundary.steer_queued(false, pending, has_reply));
                match queued {
                    Some(Queued::FinalizePriorReply) => {
                        self.finalize_reply(&instance_id, turn, &now, false, &mut events);
                    }
                    Some(Queued::Defer) => {
                        turn.pending_steers.push(
                            message["messageId"]
                                .as_str()
                                .unwrap_or_default()
                                .to_string(),
                        );
                    }
                    _ => {}
                }
                turn.prompts += 1;
                let (number, previous) = (turn.prompts, turn.waiting.take());
                let session_id = turn.native_session_id.clone();
                st.prompt_progress = Instant::now();
                (session_id, number, previous, events)
            };
            for event in events {
                self.emit_event(event).await;
            }
            let baseline = self.flavor.snapshot_prompt_baseline(&session_id);
            let reply = self
                .conn()
                .send(
                    "session/prompt",
                    json!({ "sessionId": session_id, "prompt": prompt }),
                )
                .await;
            self.follow(Prompt {
                number,
                previous,
                provider_turn_id: wanted.to_string(),
                session_id,
                baseline,
                reply,
            })
        })
    }

    fn interrupt_turn<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, ()> {
        Box::pin(async move {
            let restart =
                input["requestRuntimeRestart"] == true && self.flavor.restarts_after_interrupt();
            let answered = self.state.lock().ok().and_then(|st| {
                let turn = st.active_turn.as_ref().filter(|turn| turn.answered)?;
                input["providerTurnId"]
                    .as_str()
                    .is_none_or(|id| id == turn.provider_turn_id)
                    .then(|| turn.provider_turn_id.clone())
            });
            if let Some(turn_id) = answered {
                if restart {
                    self.restart_required.store(true, Ordering::SeqCst);
                }
                self.close_answered_turn(&turn_id, None, "interrupted")
                    .await;
                return Ok(());
            }
            let (session_id, asked, events) = {
                let mut st = self
                    .state
                    .lock()
                    .map_err(|_| LiveError::Ended("the ACP session is gone".into()))?;
                let session_id = st
                    .native_session_id
                    .clone()
                    .ok_or_else(|| LiveError::Invalid("no active ACP session".into()))?;
                let wanted = input["providerTurnId"].as_str();
                match &mut st.active_turn {
                    Some(turn) if wanted.is_none_or(|id| id == turn.provider_turn_id) => {
                        turn.cancelling = true;
                    }
                    // The turn has ended, so there is no prompt to cancel.
                    _ => return Ok(()),
                }
                // What the agent is waiting for is answered before it is stopped.
                let asked: Vec<(Value, Value)> = st
                    .pending_requests
                    .values()
                    .map(|request| match request {
                        PendingRequest::Permission(p) => (
                            p.rpc_id.clone(),
                            json!({ "outcome": { "outcome": "cancelled" } }),
                        ),
                        PendingRequest::Elicitation(e) => {
                            (e.rpc_id.clone(), json!({ "action": "cancel" }))
                        }
                    })
                    .collect();
                let now = now_iso(&self.hooks);
                let events = self.drain_pending_events(&mut st, "cancelled", &now);
                (session_id, asked, events)
            };
            if restart {
                self.restart_required.store(true, Ordering::SeqCst);
            }
            for (rpc_id, answer) in asked {
                self.conn().respond(rpc_id, answer).await?;
            }
            for event in events {
                self.emit_event(event).await;
            }
            let wait_rx = if self.flavor.cancel_behavior() == CancelBehavior::WaitForPrompt {
                let (tx, rx) = oneshot::channel();
                if let Ok(mut waiter) = self.turn_cancel_wait.lock() {
                    *waiter = Some(tx);
                }
                Some(rx)
            } else {
                None
            };
            self.conn()
                .notify("session/cancel", json!({ "sessionId": session_id }))
                .await?;
            if let Some(rx) = wait_rx {
                let _ = tokio::time::timeout(CANCEL_TIMEOUT, rx).await;
            }
            Ok(())
        })
    }

    fn respond_to_request<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, ()> {
        Box::pin(async move {
            let request_id = input
                .get("requestId")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    LiveError::Invalid("respondToRuntimeRequest missing requestId".into())
                })?;
            let decision = input
                .get("decision")
                .and_then(Value::as_str)
                .unwrap_or("accept");
            let answers = input
                .get("answers")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();

            let pending = self
                .state
                .lock()
                .ok()
                .and_then(|mut st| st.pending_requests.remove(request_id))
                .ok_or_else(|| {
                    LiveError::Invalid(format!("no pending ACP request {request_id}"))
                })?;

            self.note_progress();
            let now = now_iso(&self.hooks);
            let driver = self.flavor.driver();
            let (rpc_id, response_payload, resolved_status, thread_id, node_id, item_id) =
                match pending {
                    PendingRequest::Permission(perm) => {
                        let payload = if perm.is_flavor_user_input {
                            if decision == "cancel" || decision == "decline" {
                                json!({ "outcome": { "outcome": "cancelled" } })
                            } else {
                                self.flavor
                                    .make_user_input_response(&perm.request, &answers)
                                    .unwrap_or_else(
                                        || json!({ "outcome": { "outcome": "cancelled" } }),
                                    )
                            }
                        } else if decision == "cancel" {
                            json!({ "outcome": { "outcome": "cancelled" } })
                        } else {
                            pick_permission_option_id(&perm.request, decision)
                                .map(|id| json!({ "outcome": { "outcome": "selected", "optionId": id } }))
                                .unwrap_or_else(|| json!({ "outcome": { "outcome": "cancelled" } }))
                        };
                        let status = if decision == "cancel" || decision == "decline" {
                            "cancelled"
                        } else {
                            "resolved"
                        };
                        (
                            perm.rpc_id,
                            payload,
                            status,
                            perm.thread_id,
                            perm.node_id,
                            perm.item_id,
                        )
                    }
                    PendingRequest::Elicitation(el) => {
                        let (payload, status) = if decision == "decline" {
                            (json!({ "action": "decline" }), "cancelled")
                        } else if decision == "cancel" {
                            (json!({ "action": "cancel" }), "cancelled")
                        } else if let Some(content) = el.form.content(&answers) {
                            (
                                json!({ "action": "accept", "content": Value::Object(content) }),
                                "resolved",
                            )
                        } else {
                            (json!({ "action": "cancel" }), "cancelled")
                        };
                        (
                            el.rpc_id,
                            payload,
                            status,
                            el.thread_id,
                            el.node_id,
                            el.item_id,
                        )
                    }
                };

            self.conn().respond(rpc_id, response_payload).await?;
            let _ = (now, driver, resolved_status, thread_id, node_id, item_id);
            Ok(())
        })
    }

    /// The agent cannot go back, so the thread goes on in a new session.
    fn rollback_thread<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, Value> {
        Box::pin(async move {
            let (busy, cwd) = self
                .state
                .lock()
                .map(|st| (st.active_turn.is_some(), st.cwd.clone()))
                .unwrap_or_default();
            let mut provider_thread = input["providerThread"].clone();
            if busy {
                return Err(LiveError::Invalid(format!(
                    "Cannot roll back ACP provider thread {} while a turn is active",
                    provider_thread["id"].as_str().unwrap_or_default()
                )));
            }
            if let Ok(mut st) = self.state.lock()
                && let Some(thread) = provider_thread["appThreadId"].as_str()
            {
                st.thread_id = Some(thread.to_string());
            }
            let session_id = if self.needs_restart() {
                self.restart(input).await?
            } else {
                self.new_session(&cwd.unwrap_or_else(|| ".".into())).await?
            };
            let now = now_iso(&self.hooks);
            let driver = self.flavor.driver();
            provider_thread["nativeThreadRef"] =
                json!({ "driver": driver, "nativeId": session_id, "strength": "strong" });
            provider_thread["nativeConversationHeadRef"] = Value::Null;
            provider_thread["nativeMetadata"]["itemIdentityVersion"] = json!(2);
            provider_thread["status"] = json!("idle");
            provider_thread["updatedAt"] = json!(now);
            if let Ok(mut st) = self.state.lock() {
                st.provider_thread = Some(provider_thread.clone());
            }
            Ok(json!({
                "providerThread": provider_thread,
                "messages": [],
                "runtimeRequests": [],
            }))
        })
    }

    fn resumes_after_restart(&self) -> bool {
        self.state.lock().is_ok_and(|state| {
            let agent = &state.initialize_result["agentCapabilities"];
            agent["loadSession"] == true || !agent["sessionCapabilities"]["resume"].is_null()
        })
    }

    fn idle_timeout(&self) -> Option<Duration> {
        self.flavor.idle_timeout()
    }

    fn has_pending_background_work(&self) -> bool {
        self.state
            .lock()
            .is_ok_and(|st| !st.background_tool_ids.is_empty())
    }

    fn idle_for(&self) -> Option<Duration> {
        self.state.lock().ok().and_then(|st| {
            if st.active_turn.is_some()
                || !st.wake.is_empty()
                || !st.held_requests.is_empty()
                || !st.pending_requests.is_empty()
                || !st.background_tool_ids.is_empty()
            {
                None
            } else {
                Some(st.last_activity.elapsed())
            }
        })
    }

    fn ended(&self) -> bool {
        self.ended_flag.load(Ordering::Relaxed)
    }

    fn running_processes(&self) -> u32 {
        self.conn().running_processes()
    }

    fn process_id(&self) -> u32 {
        self.conn().pid()
    }

    fn close(&self) -> LiveFuture<'_, ()> {
        Box::pin(async move {
            self.ended_flag.store(true, Ordering::Relaxed);
            let session_id = self
                .state
                .lock()
                .ok()
                .and_then(|s| s.native_session_id.clone());
            if let Some(sid) = session_id {
                let _ = self
                    .conn()
                    .request(
                        "session/close",
                        json!({ "sessionId": sid }),
                        Duration::from_secs(2),
                    )
                    .await;
            }
            self.conn().close().await;
            Ok(())
        })
    }
}
