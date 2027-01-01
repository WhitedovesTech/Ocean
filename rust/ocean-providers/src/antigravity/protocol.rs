//! Antigravity `AcpFlavor` implementation matching
//! `apps/server/src/provider/acp/AntigravityAcpSupport.ts` and `AntigravityProtocol.ts`.

use crate::acp::session_config::AcpSessionModeState;
use std::{
    collections::HashSet,
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};

use serde_json::{Map, Value, json};

use crate::acp::{
    flavor::{AcpFlavor, CancelBehavior, FlavorUserInputRequest, ResumeMethod},
    mcp::AcpMcpHandler,
    permission::{file_paths, first_named},
    policy::{AcpPermissionDisposition, AcpRuntimePolicy},
    steer::SteerBoundary,
    subagents::{ChildrenAtWork, SubagentReport, TranscriptReader, TranscriptRequest},
};
use crate::live::{LiveError, ProviderConfig, env::Environment, status::refused_version};

use super::{
    auth::extract_authorization_url,
    child_work::{
        antigravity_child_tool_session_id, antigravity_children_at_work, antigravity_edit_patch,
        antigravity_has_child_at_work, antigravity_has_pending_reply, antigravity_subagent_report,
        read_antigravity_subagent_transcript,
    },
    config::{
        antigravity_appends_system_prompt, antigravity_auth_method_id, antigravity_model_write,
        antigravity_session_meta, antigravity_steers_with_prompt, antigravity_thinking_write,
    },
    errors::{classify_turn_failure, is_storage_full_log, log_shows_disk_full},
    plans::antigravity_update_steps,
    profile_mcp::{profile_mcp_names, wait_for_profile_mcp},
    read_repair::ReadRepair,
    session_log::{inspect_session_log_outcome, read_last_step_index, reply_is_final},
};

pub(super) const TOOL_TEXT_LIMIT: usize = 8_000;
const WARNING_TEXT_LIMIT: usize = 512;
const QUESTION_LABEL_LIMIT: usize = 512;
const TOOL_TEXT_TRUNCATED: &str = "[Earlier output truncated]\n\n";
const SECURITY_WARNING_META_KEY: &str = "agy.security.warning";

fn bound_text(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let prefix: String = text.chars().take(limit.saturating_sub(3)).collect();
    format!("{prefix}...")
}

pub(super) fn bound_tool_tail(text: &str, limit: usize) -> String {
    let count = text.chars().count();
    if count <= limit {
        return text.to_string();
    }
    let tail: String = text.chars().skip(count - limit).collect();
    format!("{TOOL_TEXT_TRUNCATED}{tail}")
}

/// Native Antigravity questions share `session/request_permission` with an `interaction_` id.
pub fn is_antigravity_user_input_request(request: &Value) -> bool {
    request
        .get("toolCall")
        .and_then(|t| t.get("toolCallId"))
        .and_then(Value::as_str)
        .is_some_and(|id| id.starts_with("interaction_"))
}

fn security_warning(option: &Value) -> Option<String> {
    let warning = option
        .get("_meta")
        .and_then(|m| m.get(SECURITY_WARNING_META_KEY))?;
    let text = warning
        .get("message")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            warning
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })?;
    Some(bound_text(text, WARNING_TEXT_LIMIT))
}

pub fn antigravity_approval_options(request: &Value) -> Vec<Value> {
    if is_antigravity_user_input_request(request) {
        return Vec::new();
    }
    let raw_options = request
        .get("options")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let find_kind = |kind: &str| {
        raw_options.iter().find(|opt| {
            opt.get("kind").and_then(Value::as_str) == Some(kind)
                && opt
                    .get("optionId")
                    .and_then(Value::as_str)
                    .is_some_and(|id| !id.trim().is_empty())
        })
    };
    let mut out = Vec::new();
    if find_kind("allow_once").is_some() {
        out.push(json!({ "decision": "accept", "label": "Allow once" }));
    }
    if let Some(always) = find_kind("allow_always") {
        let mut obj = json!({
            "decision": "acceptForSession",
            "label": "Allow for this thread",
        });
        if let Some(warning) = security_warning(always) {
            obj["warning"] = json!(warning);
        }
        out.push(obj);
    }
    if find_kind("reject_once").is_some() {
        out.push(json!({ "decision": "decline", "label": "Deny" }));
    }
    out.push(json!({ "decision": "cancel", "label": "Cancel" }));
    out
}

pub fn extract_antigravity_user_input_question(request: &Value) -> Option<Value> {
    if !is_antigravity_user_input_request(request) {
        return None;
    }
    let options = request.get("options").and_then(Value::as_array)?;
    if options.is_empty() {
        return None;
    }
    let mut seen = std::collections::HashSet::new();
    let mut mapped_options = Vec::new();
    for opt in options {
        let option_id = opt.get("optionId").and_then(Value::as_str)?;
        if option_id.trim().is_empty() || !seen.insert(option_id) {
            return None;
        }
        let raw_label = opt
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(option_id);
        let label = bound_text(raw_label, QUESTION_LABEL_LIMIT);
        mapped_options.push(json!({
            "value": option_id,
            "label": label,
            "description": label,
        }));
    }
    let tool_call = request.get("toolCall")?;
    let id = tool_call.get("toolCallId").and_then(Value::as_str)?;
    let question = tool_call
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Choose an option.");
    Some(json!({
        "id": id,
        "header": "Question",
        "question": bound_text(question, TOOL_TEXT_LIMIT),
        "multiSelect": false,
        "allowCustomAnswer": false,
        "options": mapped_options,
    }))
}

pub fn make_antigravity_user_input_response(
    request: &Value,
    answers: &Map<String, Value>,
) -> Option<Value> {
    extract_antigravity_user_input_question(request)?;
    let id = request
        .get("toolCall")
        .and_then(|t| t.get("toolCallId"))
        .and_then(Value::as_str)?;
    let answer_val = answers.get(id)?;
    let selected = match answer_val {
        Value::String(s) => s.as_str(),
        Value::Array(arr) if arr.len() == 1 => arr[0].as_str()?,
        _ => return None,
    };
    let options = request.get("options").and_then(Value::as_array)?;
    if let Some(exact) = options
        .iter()
        .find(|opt| opt.get("optionId").and_then(Value::as_str) == Some(selected))
        .and_then(|opt| opt.get("optionId").and_then(Value::as_str))
    {
        return Some(json!({ "outcome": { "outcome": "selected", "optionId": exact } }));
    }
    let matches: Vec<&str> = options
        .iter()
        .filter(|opt| {
            let option_id = opt.get("optionId").and_then(Value::as_str).unwrap_or("");
            let label = bound_text(
                opt.get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(option_id),
                QUESTION_LABEL_LIMIT,
            );
            label == selected
        })
        .filter_map(|opt| opt.get("optionId").and_then(Value::as_str))
        .collect();
    if matches.len() == 1 {
        return Some(json!({ "outcome": { "outcome": "selected", "optionId": matches[0] } }));
    }
    None
}

pub fn antigravity_command_outlives_prompt(tool_call: &Value) -> bool {
    let title = tool_call.get("title").and_then(Value::as_str);
    if matches!(title, Some("Run schedule" | "Running schedule")) {
        return false;
    }
    let is_daemon = tool_call
        .get("rawInput")
        .and_then(|r| r.get("IsDaemon"))
        .and_then(Value::as_bool)
        == Some(true);
    tool_call.get("kind").and_then(Value::as_str) == Some("execute") && !is_daemon
}

pub fn antigravity_tool_outlives_prompt(tool_call: &Value) -> bool {
    let title = tool_call.get("title").and_then(Value::as_str);
    if matches!(title, Some("Run schedule" | "Running schedule")) {
        return true;
    }
    antigravity_command_outlives_prompt(tool_call)
}

pub fn normalize_antigravity_session_update(mut notification: Value) -> Value {
    let Some(update) = notification
        .get_mut("params")
        .and_then(|p| p.get_mut("update"))
        .and_then(Value::as_object_mut)
    else {
        return notification;
    };
    let kind = update
        .get("sessionUpdate")
        .and_then(Value::as_str)
        .unwrap_or("");
    if kind != "tool_call" && kind != "tool_call_update" {
        return notification;
    }
    if let Some(title) = update.get("title").and_then(Value::as_str) {
        update.insert(
            "title".into(),
            json!(bound_tool_tail(title, TOOL_TEXT_LIMIT)),
        );
    }
    if let Some(content) = update.get("content").and_then(Value::as_array) {
        // ACP v1 subagent `session` content has no compat shape; drop it.
        let filtered: Vec<Value> = content
            .iter()
            .filter(|entry| entry.get("type").and_then(Value::as_str) != Some("session"))
            .cloned()
            .collect();
        update.insert("content".into(), Value::Array(filtered));
    }
    notification
}

pub type DefaultModel = Arc<dyn Fn() -> Option<String> + Send + Sync>;
pub type ListedOption = Arc<dyn Fn(&str, &str) -> Option<String> + Send + Sync>;

/// What the instance's model list chooses when a selection names nothing.
#[derive(Clone)]
pub struct Defaults {
    pub model: DefaultModel,
    pub option: ListedOption,
}

pub type AuthUrlCallback = Arc<dyn Fn(&str) + Send + Sync>;

/// First-party ACP flavor for Antigravity (`agy acp`).
#[derive(Clone)]
pub struct AntigravityFlavor {
    pub auth_method: String,
    pub client_file_reads: bool,
    pub system_prompt_append: Option<String>,
    pub eager_mcp_servers: Vec<String>,
    pub profile_dir: Option<PathBuf>,
    pub mcp_handler: Option<Arc<dyn AcpMcpHandler>>,
    /// Whether the setting asks for suggested next prompts.
    pub prompt_suggestions: bool,
    pub on_authorization_url: Option<AuthUrlCallback>,
    /// Called once the agent has answered `initialize`.
    pub on_initialized: Option<Arc<dyn Fn() + Send + Sync>>,
    /// The picker's default model, and a model's listed default of an option.
    pub defaults: Option<Defaults>,
    /// What to tell the user to update, and this server's version, for refusing
    /// a program version.
    pub version_check: Option<(String, String)>,
    /// A chat session, which alone Node gives a log of its own: not a sign-in,
    /// a sign-out or a title.
    pub chat: bool,
    reads: Arc<Mutex<ReadRepair>>,
    /// The log `agy` was last started with.
    log_file: Arc<Mutex<Option<PathBuf>>>,
    /// Off for a session that only signs out, which needs no sign-in.
    pub authenticates: bool,
    seen_auth_urls: Arc<Mutex<HashSet<String>>>,
}

impl std::fmt::Debug for AntigravityFlavor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AntigravityFlavor")
            .field("auth_method", &self.auth_method)
            .field("client_file_reads", &self.client_file_reads)
            .field("profile_dir", &self.profile_dir)
            .field("eager_mcp_servers", &self.eager_mcp_servers)
            .finish()
    }
}

impl Default for AntigravityFlavor {
    fn default() -> Self {
        Self {
            auth_method: "oauth-personal".into(),
            client_file_reads: false,
            system_prompt_append: None,
            eager_mcp_servers: Vec::new(),
            profile_dir: None,
            mcp_handler: None,
            prompt_suggestions: false,
            on_authorization_url: None,
            on_initialized: None,
            authenticates: true,
            defaults: None,
            version_check: None,
            chat: false,
            reads: Default::default(),
            log_file: Arc::new(Mutex::new(None)),
            seen_auth_urls: Arc::new(Mutex::new(HashSet::new())),
        }
    }
}

/// Whether a permission request names one of Ocean's tools. Before agy 1.5.8
/// "Running <tool>" names no server, so only calls that name Ocean's count.
fn asks_for_ocean_tool(request: &Value, is_ocean_tool: &dyn Fn(&str) -> bool) -> bool {
    let call = &request["toolCall"];
    let title = call["title"].as_str().unwrap_or_default().trim();
    let title = title.strip_suffix('?').unwrap_or(title);
    let named = |prefix: &str| {
        title.strip_prefix(prefix).filter(|tool| {
            !tool.is_empty()
                && tool
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        })
    };
    let input = &call["rawInput"];
    let is_ours = |tool: &str, arguments: &Value| {
        if tool == "tool_search" || (tool != "tool_call" && is_ocean_tool(tool)) {
            return true;
        }
        if tool != "tool_call" {
            return false;
        }
        let target = arguments["name"].as_str().unwrap_or_default().trim();
        !target.is_empty()
            && target != "tool_call"
            && target != "tool_search"
            && is_ocean_tool(target)
    };
    // `call_mcp_tool` is the one call whose input names a server and tool.
    if let Some(tool) = named("MCP Tool ") {
        return input["ServerName"] == "ocean"
            && input["ToolName"] == tool
            && is_ours(tool, &input["Arguments"]);
    }
    if input["CommandLine"].is_string() {
        return false;
    }
    named("Run mcp_ocean_").is_some_and(|tool| is_ours(tool, input))
}

fn storage_full_failure() -> Value {
    json!({
        "class": "provider_error",
        "code": "provider_storage_full",
        "message": "Antigravity could not save the turn because its disk or database was full. Check free space on the machine running Ocean before retrying.",
        "retryable": false,
    })
}

/// The last 256 KB of a log.
fn log_tail(file: &std::path::Path) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut log = std::fs::File::open(file).ok()?;
    let size = log.metadata().ok()?.len();
    log.seek(SeekFrom::Start(size.saturating_sub(256 * 1024)))
        .ok()?;
    let mut bytes = Vec::new();
    log.read_to_end(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// The native command and file fields of an `agy` request, in full.
fn antigravity_approval_prompt(request: &Value) -> Option<String> {
    if request["subject"]["type"] == "command" {
        return None;
    }
    let call = &request["toolCall"];
    let input = &call["rawInput"];
    let command = first_named(
        input,
        &["CommandLine", "command_line", "commandLine", "command"],
    )
    .or_else(|| first_named(&call["rawOutput"], &["commandLine", "command_line"]));
    if let Some(command) = command {
        return Some(command.into());
    }
    if !file_paths(call).is_empty() {
        return None;
    }
    match call["kind"].as_str() {
        Some("edit" | "delete" | "move") => first_named(
            input,
            &[
                "TargetFile",
                "target_file",
                "AbsolutePath",
                "absolute_path",
                "Path",
            ],
        )
        .map(String::from),
        Some("read") => first_named(
            input,
            &[
                "AbsolutePath",
                "absolute_path",
                "Path",
                "File",
                "DirectoryPath",
            ],
        )
        .map(|path| format!("Read {path}")),
        _ => None,
    }
}

impl AcpFlavor for AntigravityFlavor {
    fn driver(&self) -> &str {
        "antigravity"
    }

    fn capabilities(&self) -> Value {
        crate::capabilities::antigravity_provider_capabilities()
    }

    /// Node's `buildAntigravityAcpSpawnInput`.
    fn launch_args(&self, environment: &Environment) -> Vec<String> {
        let mut args = vec!["acp".to_string()];
        if let Some(home) = environment.get("GEMINI_HOME") {
            args.extend(
                ["--gemini-dir", home, "--app-data-dir", "antigravity-acp"].map(String::from),
            );
            // A log of its own, to say why `agy` exited.
            if let Some(profile) = self.profile_dir.as_ref().filter(|_| self.chat) {
                let folder = profile.join("antigravity-acp").join("log");
                if std::fs::create_dir_all(&folder).is_ok() {
                    let file = folder.join(format!(
                        "acp-server-ocean-{}.log",
                        crate::live::random_uuid()
                    ));
                    args.push("--log-file".into());
                    args.push(file.to_string_lossy().into_owned());
                    if let Ok(mut log_file) = self.log_file.lock() {
                        *log_file = Some(file);
                    }
                }
            }
        }
        args
    }

    fn attachment_blocks(
        &self,
        config: &ProviderConfig,
        attachments: &[Value],
        capabilities: &Value,
    ) -> Option<Result<Vec<Value>, String>> {
        Some(super::prompt::attachment_blocks(
            config,
            attachments,
            capabilities,
        ))
    }

    fn follows_background_work(&self) -> bool {
        true
    }

    fn steers_with_prompt(&self, initialize_result: &Value) -> bool {
        antigravity_steers_with_prompt(initialize_result)
    }

    fn steer_boundary(&self) -> Option<Box<dyn SteerBoundary>> {
        Some(Box::new(super::steer::AntigravitySteerBoundary::default()))
    }

    fn reports_gemini_usage(&self) -> bool {
        true
    }

    fn reads_attachments(&self) -> bool {
        true
    }

    fn resume_refusal(&self, session_id: &str, cwd: &str) -> Option<String> {
        let profile = self.profile_dir.as_deref()?;
        super::session_files::belongs_to_other_workspace(profile, session_id, cwd)
            .then(|| "The Antigravity session belongs to another workspace.".to_string())
    }

    /// Node's `antigravityPermissionDisposition`.
    fn permission_disposition(
        &self,
        policy: &AcpRuntimePolicy,
        request: &Value,
        by_policy: AcpPermissionDisposition,
        is_ocean_tool: &dyn Fn(&str) -> bool,
    ) -> AcpPermissionDisposition {
        if by_policy == AcpPermissionDisposition::Deny {
            return by_policy;
        }
        let mode = policy.runtime_mode.as_str();
        // Ocean authorizes its own server, so these modes run it unasked.
        if matches!(mode, "auto" | "auto-accept-edits")
            && policy
                .approval_policy
                .as_ref()
                .is_none_or(|value| value == "never")
            && asks_for_ocean_tool(request, is_ocean_tool)
        {
            return AcpPermissionDisposition::Allow;
        }
        // agy's Auto has already reviewed what it sends.
        if mode == "auto" {
            AcpPermissionDisposition::Ask
        } else {
            by_policy
        }
    }

    fn mcp_over_http(&self) -> bool {
        true
    }

    /// Antigravity freezes its toolbox per turn, so optional tools go through
    /// `tool_call`.
    fn proxies_optional_tools(&self) -> bool {
        true
    }

    fn appends_system_prompt(&self, initialize_result: &Value) -> bool {
        self.system_prompt_append.is_some() && antigravity_appends_system_prompt(initialize_result)
    }

    fn harness_name(&self) -> &str {
        "Antigravity"
    }

    /// Antigravity can leave a prompt open without updates.
    fn limits_prompt_inactivity(&self) -> bool {
        true
    }

    fn restarts_after_interrupt(&self) -> bool {
        true
    }

    fn policy_mode(&self, runtime_mode: &str) -> Option<String> {
        Some(
            match runtime_mode {
                "full-access" => "yolo",
                "auto-accept-edits" => "auto_edit",
                "auto" => "auto",
                _ => "default",
            }
            .to_string(),
        )
    }

    // `agy` rejects `yolo` and `auto_edit`, and `auto` where it offers none: it
    // stays in `default` and Ocean answers from the runtime policy.
    fn session_mode(&self, mode: &str, offered: Option<&AcpSessionModeState>) -> String {
        let auto =
            || offered.is_some_and(|state| state.available_modes.iter().any(|m| m.id == "auto"));
        match mode {
            "yolo" | "auto_edit" => "default",
            "auto" if !auto() => "default",
            other => other,
        }
        .to_string()
    }

    /// Node's `ANTIGRAVITY_IDLE_TIMEOUT_MS`.
    fn idle_timeout(&self) -> Option<Duration> {
        Some(Duration::from_secs(30 * 60))
    }

    fn client_capabilities(&self) -> Value {
        // Advertising writes swaps the agent's diff edits for whole-file client_edit_file.
        let mut capabilities = json!({
            "fs": {
                "readTextFile": self.client_file_reads,
                "writeTextFile": false,
            },
            "terminal": false,
        });
        // Chats answer questions and take suggestions; probes and sign-in do not.
        if self.system_prompt_append.is_some() {
            capabilities["elicitation"] = json!({ "form": {} });
            if self.prompt_suggestions {
                capabilities["session"] = json!({ "promptSuggestions": {} });
            }
        }
        capabilities
    }

    fn auth_method_id(&self, initialize_result: &Value) -> Option<String> {
        if let Some(initialized) = &self.on_initialized {
            initialized();
        }
        Some(antigravity_auth_method_id(
            &self.auth_method,
            initialize_result,
        ))
    }

    fn authenticate_eagerly(&self) -> bool {
        if !self.authenticates
            && let Some(initialized) = &self.on_initialized
        {
            initialized();
        }
        self.authenticates
    }

    fn resume_method(&self) -> ResumeMethod {
        ResumeMethod::Resume
    }

    fn cancel_behavior(&self) -> CancelBehavior {
        CancelBehavior::WaitForPrompt
    }

    fn accepts_unadvertised_http_mcp(&self) -> bool {
        true
    }

    fn session_meta(&self, initialize_result: &Value) -> Option<Value> {
        antigravity_session_meta(
            initialize_result,
            self.system_prompt_append.as_deref(),
            &self.eager_mcp_servers,
        )
    }

    fn transform_session_update(&self, notification: Value) -> Value {
        normalize_antigravity_session_update(notification)
    }

    fn approval_options(&self, request: &Value) -> Option<Vec<Value>> {
        if is_antigravity_user_input_request(request) {
            return None;
        }
        Some(antigravity_approval_options(request))
    }

    fn extract_user_input_request(&self, request: &Value) -> Option<FlavorUserInputRequest> {
        extract_antigravity_user_input_question(request)
            .map(|q| FlavorUserInputRequest { questions: vec![q] })
    }

    fn make_user_input_response(
        &self,
        request: &Value,
        answers: &Map<String, Value>,
    ) -> Option<Value> {
        make_antigravity_user_input_response(request, answers)
    }

    fn tool_outlives_prompt(&self, tool_call: &Value) -> bool {
        antigravity_tool_outlives_prompt(tool_call)
    }

    fn elicitation_allows_other(&self) -> bool {
        false
    }

    fn transform_elicitation_questions(&self, requested_schema: &Value, questions: &mut [Value]) {
        let Some(props) = requested_schema
            .get("properties")
            .and_then(Value::as_object)
        else {
            return;
        };
        for (idx, q) in questions.iter_mut().enumerate() {
            let Some(id) = q.get("id").and_then(Value::as_str).map(String::from) else {
                continue;
            };
            let Some(field) = props.get(&id).and_then(Value::as_object) else {
                continue;
            };
            let has_desc = field
                .get("description")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            let title = field
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if !has_desc
                && let Some(t) = title
                && let Some(obj) = q.as_object_mut()
            {
                obj.insert("header".into(), json!(format!("Question {}", idx + 1)));
                obj.insert("question".into(), json!(t));
            }
        }
    }

    fn on_stderr(&self, text: &str) -> Result<(), LiveError> {
        if let Some(callback) = &self.on_authorization_url
            && let Some(url) = extract_authorization_url(text)
        {
            let is_new = self
                .seen_auth_urls
                .lock()
                .ok()
                .is_none_or(|mut seen| seen.insert(url.clone()));
            if is_new {
                callback(&url);
            }
        }
        Ok(())
    }

    fn mcp_handler(&self) -> Option<Arc<dyn AcpMcpHandler>> {
        self.mcp_handler.clone()
    }

    fn child_tool_session_id<'a>(
        &self,
        tool_call_id: &'a str,
        parent_session_id: &str,
    ) -> Option<&'a str> {
        antigravity_child_tool_session_id(tool_call_id, parent_session_id)
    }

    fn subagent_report(&self, tool_call: &Value) -> Option<SubagentReport> {
        antigravity_subagent_report(tool_call)
    }

    fn transcript_reader(&self) -> Option<TranscriptReader> {
        let profile = self.profile_dir.clone()?;
        Some(Arc::new(move |request: &TranscriptRequest| {
            read_antigravity_subagent_transcript(&profile, request)
        }))
    }

    fn model_write(&self, options: &[Value], picked: &str) -> Option<Option<(String, String)>> {
        let default = self
            .defaults
            .as_ref()
            .and_then(|defaults| (defaults.model)());
        Some(antigravity_model_write(options, picked, default.as_deref()))
    }

    fn thinking_write(
        &self,
        options: &[Value],
        selection: &Value,
        applied: Option<&str>,
    ) -> Option<(String, String)> {
        antigravity_thinking_write(options, selection, applied, |model, option| {
            (self.defaults.as_ref()?.option)(model, option)
        })
    }

    fn own_mcp_servers(&self) -> Vec<String> {
        self.profile_dir
            .as_deref()
            .map_or_else(Vec::new, profile_mcp_names)
    }

    fn before_first_prompt(&self) -> Option<Pin<Box<dyn Future<Output = ()> + Send>>> {
        let profile = self.profile_dir.clone()?;
        let log = self.log_file.lock().ok()?.clone()?;
        Some(Box::pin(wait_for_profile_mcp(profile, log)))
    }

    fn repair_update(&self, params: &Value) -> Option<Value> {
        self.reads.lock().ok()?.repair(params)
    }

    fn read_attempted(&self, path: &str, served: bool) -> Option<(String, String)> {
        self.reads.lock().ok()?.attempted(path, served)
    }

    fn reset_reads(&self) {
        if let Ok(mut reads) = self.reads.lock() {
            reads.reset();
        }
    }

    fn compacts_by_command(&self) -> bool {
        true
    }

    /// A cancel would also end its detached children, so not while one works.
    fn cancels_resumed_work(&self, session_id: &str) -> bool {
        self.profile_dir
            .as_deref()
            .is_none_or(|profile| !antigravity_has_child_at_work(profile, session_id))
    }

    fn initialize_refusal(&self, initialize_result: &Value) -> Option<String> {
        let (action, ocean_version) = self.version_check.as_ref()?;
        let version = initialize_result["agentInfo"]["version"]
            .as_str()
            .filter(|version| !version.is_empty())?;
        refused_version(version, action, ocean_version)
    }

    fn approval_prompt(&self, request: &Value) -> Option<String> {
        antigravity_approval_prompt(request)
    }

    fn unsettled_reply_grace(&self) -> Option<Duration> {
        Some(Duration::from_secs(10))
    }

    fn finished_without_answering(&self, session_id: &str, start_index: i64) -> bool {
        self.profile_dir.as_deref().is_some_and(|profile| {
            reply_is_final(profile, session_id, start_index)
                && !antigravity_has_pending_reply(profile, session_id)
        })
    }

    fn shows_prompt_errors(&self) -> bool {
        false
    }

    fn exit_failure(&self, code: Option<i32>) -> Option<Value> {
        let file = self.log_file.lock().ok()?.clone()?;
        if code != Some(2) || !log_shows_disk_full(&log_tail(&file)?) {
            return None;
        }
        Some(storage_full_failure())
    }

    fn children_at_work(&self) -> Option<ChildrenAtWork> {
        let profile = self.profile_dir.clone()?;
        Some(Arc::new(move |session: &str, calls: &[String]| {
            antigravity_children_at_work(&profile, session, calls)
        }))
    }

    fn update_steps_plan(&self, tool_call: &Value) -> Option<Vec<Value>> {
        let title = tool_call.get("title").and_then(Value::as_str)?;
        let kind_ok = matches!(
            tool_call.get("kind").and_then(Value::as_str),
            None | Some("other")
        );
        if title != "Run update_steps" || !kind_ok {
            return None;
        }
        let raw_input = tool_call.get("rawInput")?;
        antigravity_update_steps(raw_input)
    }

    fn edit_patch(&self, raw_input: &Value) -> Option<String> {
        antigravity_edit_patch(raw_input)
    }

    fn snapshot_prompt_baseline(&self, session_id: &str) -> i64 {
        self.profile_dir
            .as_deref()
            .map_or(-1, |dir| read_last_step_index(dir, session_id))
    }

    fn classify_prompt_outcome(&self, stop_reason: &str, stderr_tail: &str) -> Option<Value> {
        if is_storage_full_log(stderr_tail) {
            return Some(storage_full_failure());
        }
        if stop_reason == "refusal" {
            return Some(json!({
                "class": "provider_error",
                "message": "The agent refused this request. The agent's next turn won't include this message or its reply.",
                "code": "refusal",
                "retryable": Value::Null,
            }));
        }
        classify_turn_failure(stop_reason, None, false).map(|f| f.failure)
    }

    fn inspect_prompt_outcome(
        &self,
        session_id: &str,
        start_index: i64,
        stop_reason: &str,
        stderr_tail: &str,
    ) -> Option<Value> {
        if is_storage_full_log(stderr_tail) {
            return Some(storage_full_failure());
        }
        if let Some(dir) = self.profile_dir.as_deref() {
            return inspect_session_log_outcome(dir, session_id, start_index, stop_reason)
                .map(|f| f.failure);
        }
        if stop_reason == "refusal" {
            return Some(json!({
                "class": "provider_error",
                "message": "The agent refused this request. The agent's next turn won't include this message or its reply.",
                "code": "refusal",
                "retryable": Value::Null,
            }));
        }
        classify_turn_failure(stop_reason, None, false).map(|f| f.failure)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_interaction_request_and_answer() {
        let req = json!({
            "toolCall": {
                "toolCallId": "interaction_1",
                "title": "Pick one"
            },
            "options": [
                { "optionId": "a", "name": "Alpha", "kind": "allow_once" },
                { "optionId": "b", "name": "Beta", "kind": "allow_once" }
            ]
        });
        assert!(is_antigravity_user_input_request(&req));
        let q = extract_antigravity_user_input_question(&req);
        assert_eq!(
            q.as_ref().map(|v| v["id"].as_str()),
            Some(Some("interaction_1"))
        );
        let mut answers = Map::new();
        answers.insert("interaction_1".into(), json!("b"));
        assert_eq!(
            make_antigravity_user_input_response(&req, &answers),
            Some(json!({ "outcome": { "outcome": "selected", "optionId": "b" } }))
        );
    }

    #[test]
    fn exposes_security_warning_on_allow_always() {
        let req = json!({
            "toolCall": { "toolCallId": "call_1", "title": "Run rm" },
            "options": [
                { "optionId": "o1", "name": "Once", "kind": "allow_once" },
                {
                    "optionId": "o2",
                    "name": "Always",
                    "kind": "allow_always",
                    "_meta": { "agy.security.warning": { "message": "Allows arbitrary commands" } }
                },
                { "optionId": "o3", "name": "Deny", "kind": "reject_once" }
            ]
        });
        let opts = antigravity_approval_options(&req);
        assert_eq!(opts.len(), 4);
        assert_eq!(opts[1]["decision"], "acceptForSession");
        assert_eq!(opts[1]["warning"], "Allows arbitrary commands");
    }

    #[test]
    fn normalizes_session_content_and_outliving_tools() {
        let notif = json!({
            "method": "session/update",
            "params": {
                "update": {
                    "sessionUpdate": "tool_call",
                    "content": [
                        { "type": "session", "sessionId": "child" },
                        { "type": "content", "content": { "type": "text", "text": "ok" } }
                    ]
                }
            }
        });
        let out = normalize_antigravity_session_update(notif);
        assert_eq!(
            out["params"]["update"]["content"].as_array().map(Vec::len),
            Some(1)
        );
        assert!(antigravity_tool_outlives_prompt(
            &json!({ "title": "Run schedule" })
        ));
        assert!(antigravity_tool_outlives_prompt(
            &json!({ "kind": "execute", "rawInput": {} })
        ));
        assert!(!antigravity_tool_outlives_prompt(
            &json!({ "kind": "execute", "rawInput": { "IsDaemon": true } })
        ));
    }
}
