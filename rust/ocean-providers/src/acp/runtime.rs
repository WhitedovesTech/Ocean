//! Reusable ACP session runtime implementing `crate::live::LiveSession`.
//!
//! Works with any strict ACP agent via `GenericAcpFlavor`, and with dedicated
//! first-party flavors (Antigravity, and future Qwen Code / Cursor / Devin
//! flavors) via `AcpFlavor`.

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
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
    policy::{
        AcpChangedPaths, AcpPermissionDisposition, AcpRuntimePolicy,
        acp_changed_paths_of_tool_call, acp_permission_disposition, merge_acp_changed_paths,
    },
    session_config::{
        AcpModelOption, AcpSessionModeState, acp_provider_option_descriptors,
        extract_model_config_id, extract_models, parse_session_mode_state,
    },
};
use crate::{
    coalescer::ProviderTextDeltaCoalescer,
    ids,
    live::{
        Hooks, LiveError, LiveFuture, LiveSession, ProviderConfig, SessionEvent,
        env::{merge_instance, with_vendor_cli_path},
        process::ProgramSpec,
        tokenize,
    },
};

const STARTUP_TIMEOUT: Duration = Duration::from_secs(90);
const CANCEL_TIMEOUT: Duration = Duration::from_secs(15);
const DELTA_FLUSH_MS: u64 = 50;
const ACP_AUTH_REQUIRED_CODE: i64 = -32000;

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

#[derive(Debug, Clone)]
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
    next_turn_ordinal: u64,
    ended: bool,
    cwd: Option<String>,
    text_coalescer: ProviderTextDeltaCoalescer,
    reasoning_coalescer: ProviderTextDeltaCoalescer,
}

/// Reusable ACP session instance implementing `LiveSession`.
pub struct AcpSession {
    conn: Arc<JsonRpcConnection>,
    flavor: Arc<dyn AcpFlavor>,
    hooks: Hooks,
    state: Arc<Mutex<RuntimeState>>,
    events: mpsc::Sender<SessionEvent>,
    ended_flag: Arc<AtomicBool>,
    turn_cancel_wait: Arc<Mutex<Option<oneshot::Sender<()>>>>,
    request_timeout: Duration,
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

/// Protocol 2 names a config option `configId`; everything here reads `id`, as
/// Node's client does after renaming it.
fn with_option_ids(message: &Value) -> Value {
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
        let stderr_flavor = Arc::clone(&flavor);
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
                program,
                args,
                environment: env,
                cwd: cwd.clone(),
            },
            stderr_obs,
            hooks.traffic.clone(),
        )?;

        let client_info = flavor.client_info(&config.client_version).to_json();
        let mut client_caps = flavor.client_capabilities();
        if let Some(obj) = client_caps.as_object_mut() {
            obj.entry("session")
                .or_insert_with(|| json!({ "notices": {}, "compaction": {} }));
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
            "capabilities": flavor.capabilities(),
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
            next_turn_ordinal: 1,
            ended: false,
            cwd: cwd.as_ref().and_then(|p| p.to_str()).map(String::from),
            text_coalescer: ProviderTextDeltaCoalescer::new(DELTA_FLUSH_MS),
            reasoning_coalescer: ProviderTextDeltaCoalescer::new(DELTA_FLUSH_MS),
        }));

        let request_timeout = hooks.limits.request;
        let session = Arc::new(Self {
            conn,
            flavor,
            hooks,
            state,
            events,
            ended_flag: Arc::new(AtomicBool::new(false)),
            turn_cancel_wait: Arc::new(Mutex::new(None)),
            request_timeout,
        });

        let loop_session = Arc::clone(&session);
        tokio::spawn(async move {
            loop_session.inbound_loop(inbound).await;
        });

        let flush_session = Arc::clone(&session);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(DELTA_FLUSH_MS));
            loop {
                interval.tick().await;
                if flush_session.ended() {
                    break;
                }
                flush_session.flush_coalesced_deltas();
            }
        });

        Ok(session)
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
        // Protocol 2 names the kind of value.
        let second = self.state.lock().is_ok_and(|st| {
            st.initialize_result["protocolVersion"]
                .as_u64()
                .is_some_and(|version| version >= 2)
        });
        if second {
            params["type"] = json!(if params["value"].is_boolean() {
                "boolean"
            } else {
                "id"
            });
        }
        let resp = self
            .conn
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
        self.conn
            .request(method, params, self.request_timeout)
            .await
    }

    /// Ends the agent and everything it started, for a session with no thread
    /// to settle.
    pub async fn shut_down(&self) {
        self.ended_flag.store(true, Ordering::SeqCst);
        self.conn.close().await;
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
            self.conn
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
        self.conn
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
        self.conn
            .request("session/list", Value::Object(params), self.request_timeout)
            .await
    }

    fn emit_event(&self, event: Value) {
        let _ = self.events.try_send(SessionEvent::Provider(event));
    }

    fn apply_session_setup(&self, response: &Value) {
        let response = &with_option_ids(response);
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
        let response = &with_option_ids(response);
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
            .conn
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
                self.conn
                    .request(
                        "authenticate",
                        json!({ "methodId": auth_id }),
                        STARTUP_TIMEOUT,
                    )
                    .await?;
                self.conn
                    .request(method, Value::Object(params), STARTUP_TIMEOUT)
                    .await
            }
            Err(other) => Err(other),
        }
    }

    async fn inbound_loop(self: Arc<Self>, mut rx: mpsc::Receiver<JsonRpcInbound>) {
        while let Some(msg) = rx.recv().await {
            match msg {
                JsonRpcInbound::Notification { method, params } => {
                    if method == "session/update" {
                        let normalized = self.flavor.transform_session_update(
                            json!({ "method": method, "params": params }),
                        );
                        let inner = normalized.get("params").cloned().unwrap_or(params);
                        self.handle_session_update(&inner);
                    }
                }
                JsonRpcInbound::Request(req) => {
                    self.handle_incoming_request(req).await;
                }
                JsonRpcInbound::Closed(reason) => {
                    let message = reason.unwrap_or_else(|| "ACP agent exited".into());
                    self.settle_on_close(&message);
                    break;
                }
            }
        }
    }

    fn settle_on_close(&self, reason: &str) {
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
            self.emit_event(ev);
        }
        let _ = self.events.try_send(SessionEvent::Failed {
            reason: reason.to_string(),
            exit_status: None,
        });
        if let Ok(mut waiter) = self.turn_cancel_wait.lock()
            && let Some(tx) = waiter.take()
        {
            let _ = tx.send(());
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
        let native_id = format!(
            "{}:turn:{}:assistant:{}",
            turn.native_session_id, turn.provider_turn_ordinal, turn.assistant_seq
        );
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
        turn.assistant_text.clear();
        turn.assistant_started_at = None;
        turn.assistant_emitted = false;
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
                "turnTokenUsage": {
                    "usageScope": "main_agent",
                    "usageStatus": "unavailable",
                    "hasSubagents": turn.has_subagents,
                },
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
                if let Some(raw_out) = &tool.raw_output {
                    if let Some(out_str) = raw_out.get("output").and_then(Value::as_str) {
                        item["output"] = json!(out_str);
                    } else if let Some(out_str) = raw_out.as_str() {
                        item["output"] = json!(out_str);
                    }
                    if let Some(exit_code) = raw_out
                        .get("exit_code")
                        .or_else(|| raw_out.get("exitCode"))
                        .and_then(Value::as_i64)
                    {
                        item["exitCode"] = json!(exit_code);
                    }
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

    fn flush_coalesced_deltas(&self) {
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
            self.emit_event(ev);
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

    pub fn handle_session_update(&self, params: &Value) {
        let Some(update) = params.get("update") else {
            return;
        };
        let Some(kind) = update.get("sessionUpdate").and_then(Value::as_str) else {
            return;
        };
        let now = now_iso(&self.hooks);
        let driver = self.flavor.driver();
        let mut to_emit = Vec::new();
        if let Ok(mut st) = self.state.lock() {
            st.last_activity = Instant::now();
            let instance_id = st.instance_id.clone();
            match kind {
                "available_commands_update" => {
                    if let Some(cmds) = update.get("availableCommands").and_then(Value::as_array) {
                        st.available_commands = cmds.clone();
                    }
                }
                "config_option_update" => {
                    let update = &with_option_ids(update);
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
                        let (turn_id, native_id) = {
                            self.close_reasoning_segment(&instance_id, turn, &now, &mut to_emit);
                            let nid = format!(
                                "{}:turn:{}:assistant:{}",
                                turn.native_session_id,
                                turn.provider_turn_ordinal,
                                turn.assistant_seq
                            );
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
                            let snapshot = entry.clone();
                            let turn_snap = turn.clone();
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
                            to_emit.extend(self.tool_events(
                                &instance_id,
                                &turn_snap,
                                &snapshot,
                                &snapshot.status,
                                &now,
                            ));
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
            self.emit_event(ev);
        }
    }

    async fn handle_incoming_request(&self, req: IncomingRequest) {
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
                let caps = self.flavor.client_capabilities();
                let allowed = caps
                    .get("fs")
                    .and_then(|f| f.get("readTextFile"))
                    .and_then(Value::as_bool)
                    == Some(true);
                if !allowed {
                    let _ = self
                        .conn
                        .respond_error(req.id, -32601, "fs/read_text_file not enabled", None)
                        .await;
                    return;
                }
                match super::fs::handle_read_text_file(&req.params, &cwd, &extra_roots) {
                    Ok(result) => {
                        let _ = self.conn.respond(req.id, result).await;
                    }
                    Err(err) => {
                        let _ = self
                            .conn
                            .respond_error(req.id, err.code(), &err.message(), None)
                            .await;
                    }
                }
            }
            "_mcp/connect" => {
                if let Some(handler) = self.flavor.mcp_handler() {
                    match handler.connect(&req.params).await {
                        Ok(res) => {
                            let _ = self.conn.respond(req.id, res).await;
                        }
                        Err(err) => {
                            let _ = self
                                .conn
                                .respond_error(req.id, -32000, &err.to_string(), None)
                                .await;
                        }
                    }
                } else {
                    let _ = self
                        .conn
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
                            let _ = self.conn.respond(req.id, res).await;
                        }
                        Err(err) => {
                            let _ = self
                                .conn
                                .respond_error(req.id, -32000, &err.to_string(), None)
                                .await;
                        }
                    }
                } else {
                    let _ = self
                        .conn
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
                    let _ = self.conn.respond(req.id, res).await;
                } else {
                    let _ = self.conn.respond(req.id, json!({})).await;
                }
            }
            "_mcp/notification" => {
                if let Some(handler) = self.flavor.mcp_handler() {
                    let _ = handler.notification(&req.params).await;
                }
                let _ = self.conn.respond(req.id, json!({})).await;
            }
            _ => {
                let _ = self
                    .conn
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
                self.emit_event(ev);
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
                acp_permission_disposition(&st.runtime_policy, tool_kind.as_deref(), &changed_paths)
            })
            .unwrap_or(AcpPermissionDisposition::Ask);

        match disposition {
            AcpPermissionDisposition::Allow => {
                let outcome = pick_permission_option_id(&req.params, "accept")
                    .map(|option_id| json!({ "outcome": { "outcome": "selected", "optionId": option_id } }))
                    .unwrap_or_else(|| json!({ "outcome": { "outcome": "cancelled" } }));
                let _ = self.conn.respond(req.id, outcome).await;
                return;
            }
            AcpPermissionDisposition::Deny => {
                let outcome = pick_permission_option_id(&req.params, "decline")
                    .map(|option_id| json!({ "outcome": { "outcome": "selected", "optionId": option_id } }))
                    .unwrap_or_else(|| json!({ "outcome": { "outcome": "cancelled" } }));
                let _ = self.conn.respond(req.id, outcome).await;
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
                .conn
                .respond(id, json!({ "outcome": { "outcome": "cancelled" } }))
                .await;
            return;
        }
        for ev in emit_batch {
            self.emit_event(ev);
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
                .conn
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
            let _ = self.conn.respond(id, json!({ "action": "cancel" })).await;
            return;
        }
        for ev in emit_batch {
            self.emit_event(ev);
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
            let mut params = Map::new();
            params.insert("cwd".into(), json!(cwd));
            params.insert("mcpServers".into(), json!([]));
            let resp = self.setup_session_request("session/new", params).await?;
            let session_id = resp
                .get("sessionId")
                .and_then(Value::as_str)
                .ok_or_else(|| LiveError::Invalid("session/new response missing sessionId".into()))?
                .to_string();
            self.apply_session_setup(&resp);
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
                st.native_session_id = Some(session_id);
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
            }
            let method = match self.flavor.resume_method() {
                ResumeMethod::Load => "session/load",
                ResumeMethod::Resume => "session/resume",
            };
            let mut params = Map::new();
            params.insert("sessionId".into(), json!(native_id));
            params.insert("cwd".into(), json!(cwd));
            params.insert("mcpServers".into(), json!([]));
            let resp = self.setup_session_request(method, params).await?;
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
            let instruction_state = AcpInstructionState {
                interaction_mode,
                has_ocean_mcp: false,
                has_device_tools: false,
                has_browser_tools: false,
                tool_exposure: None,
            };
            let wrapped_text = if is_native_slash {
                raw_prompt_text.clone()
            } else {
                wrap_prompt_with_instructions(
                    &raw_prompt_text,
                    &instruction_state,
                    prev_instruction_state.as_ref(),
                )
            };
            let model_opt = input
                .get("modelSelection")
                .and_then(|m| m.get("model"))
                .and_then(Value::as_str);
            let runtime_instructions =
                build_runtime_instructions(driver, model_opt, None, "off", true);
            let include_runtime_instructions = !is_native_slash
                && (input
                    .get("sendRuntimeInstructions")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                    || prev_runtime_instructions.as_deref() == Some("__resend__"))
                && prev_runtime_instructions.as_deref() != Some(runtime_instructions.as_str());
            let mut prompt_blocks = vec![json!({ "type": "text", "text": wrapped_text })];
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
            }));
            if let Some(pt) = active_pt {
                self.emit_event(json!({
                    "type": "provider_thread.updated",
                    "driver": driver,
                    "providerThread": pt,
                }));
            }

            let baseline = self.flavor.snapshot_prompt_baseline(&session_id);
            let prompt_res = self
                .conn
                .request(
                    "session/prompt",
                    json!({
                        "sessionId": session_id,
                        "prompt": prompt_blocks,
                    }),
                    self.request_timeout,
                )
                .await;

            if let Ok(mut waiter) = self.turn_cancel_wait.lock()
                && let Some(tx) = waiter.take()
            {
                let _ = tx.send(());
            }

            let done_at = now_iso(&self.hooks);
            let settle_events = match prompt_res {
                Ok(resp) => {
                    let stop_reason = resp
                        .get("stopReason")
                        .and_then(Value::as_str)
                        .unwrap_or("end_turn");
                    let failure = self.flavor.inspect_prompt_outcome(
                        &session_id,
                        baseline,
                        stop_reason,
                        &self.conn.stderr_tail(),
                    );
                    if let Ok(mut st) = self.state.lock() {
                        let _ = st.text_coalescer.flush_dirty();
                        let _ = st.reasoning_coalescer.flush_dirty();
                        let mut out = self.drain_pending_events(&mut st, "cancelled", &done_at);
                        if let Some(mut turn) = st.active_turn.take() {
                            let status = if turn.cancelling || stop_reason == "cancelled" {
                                "interrupted"
                            } else if failure.is_some() {
                                "failed"
                            } else {
                                "completed"
                            };
                            if status != "completed" {
                                st.prompt_instruction_state = None;
                                st.prompt_runtime_instructions = Some("__resend__".into());
                            }
                            let inst = st.instance_id.clone();
                            let mut pt = st.provider_thread.clone();
                            out.extend(self.settle_turn_events(
                                &inst, &mut pt, &mut turn, status, failure, &done_at,
                            ));
                            st.provider_thread = pt;
                        }
                        out
                    } else {
                        Vec::new()
                    }
                }
                Err(err) => {
                    if let Ok(mut st) = self.state.lock() {
                        let _ = st.text_coalescer.flush_dirty();
                        let _ = st.reasoning_coalescer.flush_dirty();
                        let mut out = self.drain_pending_events(&mut st, "cancelled", &done_at);
                        if let Some(mut turn) = st.active_turn.take() {
                            let status =
                                if turn.cancelling && !matches!(&err, LiveError::Refused { .. }) {
                                    "interrupted"
                                } else {
                                    "failed"
                                };
                            let failure = (status == "failed").then(|| {
                                let (msg, code) = match &err {
                                    LiveError::Refused { code, .. }
                                        if *code == ACP_AUTH_REQUIRED_CODE =>
                                    {
                                        (
                                            "The provider needs you to sign in. Sign in from its provider settings or with its own CLI or app, then retry the turn.".to_string(),
                                            Value::Null,
                                        )
                                    }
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
                            let inst = st.instance_id.clone();
                            let mut pt = st.provider_thread.clone();
                            out.extend(self.settle_turn_events(
                                &inst, &mut pt, &mut turn, status, failure, &done_at,
                            ));
                            st.provider_thread = pt;
                        }
                        out
                    } else {
                        Vec::new()
                    }
                }
            };
            for ev in settle_events {
                self.emit_event(ev);
            }
            Ok(())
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

    fn steer_turn<'a>(&'a self, _input: &'a Value) -> LiveFuture<'a, ()> {
        Box::pin(async {
            Err(LiveError::Unsupported(format!(
                "{} does not support active steering",
                self.flavor.driver()
            )))
        })
    }

    fn interrupt_turn<'a>(&'a self, _input: &'a Value) -> LiveFuture<'a, ()> {
        Box::pin(async move {
            let session_id = self
                .state
                .lock()
                .ok()
                .and_then(|mut st| {
                    if let Some(turn) = &mut st.active_turn {
                        turn.cancelling = true;
                    }
                    st.native_session_id.clone()
                })
                .ok_or_else(|| LiveError::Invalid("no active ACP session".into()))?;
            let wait_rx = if self.flavor.cancel_behavior() == CancelBehavior::WaitForPrompt {
                let (tx, rx) = oneshot::channel();
                if let Ok(mut waiter) = self.turn_cancel_wait.lock() {
                    *waiter = Some(tx);
                }
                Some(rx)
            } else {
                None
            };
            self.conn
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

            self.conn.respond(rpc_id, response_payload).await?;
            let _ = (now, driver, resolved_status, thread_id, node_id, item_id);
            Ok(())
        })
    }

    fn rollback_thread<'a>(&'a self, _input: &'a Value) -> LiveFuture<'a, Value> {
        Box::pin(async {
            Err(LiveError::Unsupported(format!(
                "{} does not support rollback",
                self.flavor.driver()
            )))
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
        self.conn.running_processes()
    }

    fn process_id(&self) -> u32 {
        self.conn.pid()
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
                    .conn
                    .request(
                        "session/close",
                        json!({ "sessionId": sid }),
                        Duration::from_secs(2),
                    )
                    .await;
            }
            self.conn.close().await;
            Ok(())
        })
    }
}
