//! Extension point for ACP-based providers.
//!
//! Generic ACP Registry agents use `GenericAcpFlavor` and follow the ACP spec
//! strictly. Dedicated first-party drivers (such as Antigravity, and future
//! Qwen Code / Cursor / Devin flavors) implement `AcpFlavor` without adding
//! agent-specific branches to the shared ACP runtime.

use super::session_config::AcpSessionModeState;
use std::{future::Future, pin::Pin, sync::Arc, time::Duration};

use serde_json::{Map, Value, json};

use super::{
    mcp::AcpMcpHandler,
    policy::{AcpPermissionDisposition, AcpRuntimePolicy},
    steer::SteerBoundary,
    subagents::{ChildrenAtWork, SubagentReport, TranscriptReader},
};
use crate::live::{LiveError, ProviderConfig, env::Environment};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeMethod {
    Load,
    Resume,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelBehavior {
    Interrupt,
    WaitForPrompt,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientInfo {
    pub name: String,
    pub title: Option<String>,
    pub version: String,
}

impl ClientInfo {
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("name".into(), json!(self.name));
        if let Some(title) = &self.title {
            obj.insert("title".into(), json!(title));
        }
        obj.insert("version".into(), json!(self.version));
        Value::Object(obj)
    }
}

/// Optional flavor-mapped user-input request delivered over `session/request_permission`.
#[derive(Debug, Clone)]
pub struct FlavorUserInputRequest {
    pub questions: Vec<Value>,
}

/// Extension hooks supplied by an ACP provider driver.
pub trait AcpFlavor: Send + Sync {
    /// Driver identifier (e.g. `"acpRegistry"`, `"antigravity"`).
    fn driver(&self) -> &str;

    /// The driver's `OrchestrationV2ProviderCapabilities`.
    fn capabilities(&self) -> Value {
        crate::capabilities::acp_provider_capabilities()
    }

    /// The program's arguments when the instance configures none.
    fn launch_args(&self, _environment: &Environment) -> Vec<String> {
        Vec::new()
    }

    /// How long a quiet session is kept, when the driver has its own rule.
    fn idle_timeout(&self) -> Option<Duration> {
        None
    }

    /// Client identity sent during `initialize`.
    fn client_info(&self, version: &str) -> ClientInfo {
        ClientInfo {
            name: "ocean".into(),
            title: Some("Ocean".into()),
            version: version.to_string(),
        }
    }

    /// Client capabilities sent during `initialize`.
    fn client_capabilities(&self) -> Value {
        json!({
            "fs": { "readTextFile": false, "writeTextFile": false },
            "terminal": false,
        })
    }

    /// Preferred auth method id chosen from `initialize` result.
    fn auth_method_id(&self, _initialize_result: &Value) -> Option<String> {
        None
    }

    /// The session mode a runtime mode calls for, set before each turn that
    /// changes it.
    fn policy_mode(&self, _runtime_mode: &str) -> Option<String> {
        None
    }

    /// The mode to ask the agent for when `mode` is wanted of what it offers.
    fn session_mode(&self, mode: &str, _offered: Option<&AcpSessionModeState>) -> String {
        mode.to_string()
    }

    /// Whether to authenticate right after `initialize` instead of waiting for `-32000`.
    fn authenticate_eagerly(&self) -> bool {
        false
    }

    /// Whether existing sessions are restored with `session/load` or `session/resume`.
    fn resume_method(&self) -> ResumeMethod {
        ResumeMethod::Load
    }

    /// The content blocks a message's attachments become, after its text.
    /// `None` sends the text alone, which names the saved paths.
    fn attachment_blocks(
        &self,
        _config: &ProviderConfig,
        _attachments: &[Value],
        _capabilities: &Value,
    ) -> Option<Result<Vec<Value>, String>> {
        None
    }

    /// Whether Ocean's tools are offered over HTTP to an agent that takes it.
    fn mcp_over_http(&self) -> bool {
        false
    }

    /// Whether optional tools hide behind `tool_search` and `tool_call`.
    fn proxies_optional_tools(&self) -> bool {
        false
    }

    /// Whether the session already carries what a prompt would tell the agent
    /// about linking pull requests.
    fn appends_system_prompt(&self, _initialize_result: &Value) -> bool {
        false
    }

    /// Whether the agent reports background work after its reply: the turn
    /// stays open for work still running, and later speech asks for a turn.
    fn follows_background_work(&self) -> bool {
        false
    }

    /// Whether the agent takes a prompt sent during a turn as a steer.
    fn steers_with_prompt(&self, _initialize_result: &Value) -> bool {
        false
    }

    /// Splits the replies of one turn that took a steer.
    fn steer_boundary(&self) -> Option<Box<dyn SteerBoundary>> {
        None
    }

    /// Whether a prompt's input token count leaves out what was read from cache.
    fn reports_gemini_usage(&self) -> bool {
        false
    }

    /// Whether the agent may read the files Ocean saved for attachments.
    fn reads_attachments(&self) -> bool {
        false
    }

    /// Why a stored session cannot be taken up in `cwd`, if it cannot.
    fn resume_refusal(&self, _session_id: &str, _cwd: &str) -> Option<String> {
        None
    }

    /// The driver's say on a permission request, given what the policy says.
    fn permission_disposition(
        &self,
        _policy: &AcpRuntimePolicy,
        _request: &Value,
        by_policy: AcpPermissionDisposition,
        _is_ocean_tool: &dyn Fn(&str) -> bool,
    ) -> AcpPermissionDisposition {
        by_policy
    }

    /// The name the chat calls the agent by.
    fn harness_name(&self) -> &str {
        self.driver()
    }

    /// Whether a prompt that stays silent for too long fails the turn.
    fn limits_prompt_inactivity(&self) -> bool {
        false
    }

    /// Whether Stop replaces the process, so a wedged prompt cannot reach the
    /// next turn.
    fn restarts_after_interrupt(&self) -> bool {
        false
    }

    /// Whether `session/cancel` interrupts locally or waits for `session/prompt` to return.
    fn cancel_behavior(&self) -> CancelBehavior {
        CancelBehavior::Interrupt
    }

    /// Whether HTTP MCP servers may be passed even if `initialize` didn't advertise them.
    fn accepts_unadvertised_http_mcp(&self) -> bool {
        false
    }

    /// Optional `_meta` sent on `session/new`, `session/load`, and `session/resume`.
    fn session_meta(&self, _initialize_result: &Value) -> Option<Value> {
        None
    }

    /// Normalizes a `session/update` notification before the shared runtime processes it.
    fn transform_session_update(&self, notification: Value) -> Value {
        notification
    }

    /// Returns custom approval options for `session/request_permission`, or `None` to use spec mapping.
    fn approval_options(&self, _request: &Value) -> Option<Vec<Value>> {
        None
    }

    /// Detects a flavor-specific question carried inside `session/request_permission`.
    fn extract_user_input_request(&self, _request: &Value) -> Option<FlavorUserInputRequest> {
        None
    }

    /// Maps user answers for a flavor-specific question back to a `session/request_permission` response.
    fn make_user_input_response(
        &self,
        _request: &Value,
        _answers: &Map<String, Value>,
    ) -> Option<Value> {
        None
    }

    /// Whether a tool call may keep running after `session/prompt` completes.
    fn tool_outlives_prompt(&self, _tool_call: &Value) -> bool {
        false
    }

    /// Whether `elicitation/create` single choices allow free-text "Other" input.
    fn elicitation_allows_other(&self) -> bool {
        false
    }

    /// Optional flavor adjustment to parsed `elicitation/create` questions.
    fn transform_elicitation_questions(&self, _requested_schema: &Value, _questions: &mut [Value]) {
    }

    /// Observes stderr output; returning `Err` closes the runtime.
    fn on_stderr(&self, _text: &str) -> Result<(), LiveError> {
        Ok(())
    }

    /// Optional host MCP-over-ACP bridge handler for `_mcp/*` requests.
    fn mcp_handler(&self) -> Option<Arc<dyn AcpMcpHandler>> {
        None
    }

    /// Detects a forwarded child subagent session ID encoded inside a tool call ID.
    fn child_tool_session_id<'a>(
        &self,
        _tool_call_id: &'a str,
        _parent_session_id: &str,
    ) -> Option<&'a str> {
        None
    }

    /// What a tool call says about native subagents it launches.
    fn subagent_report(&self, _tool_call: &Value) -> Option<SubagentReport> {
        None
    }

    /// Reads a subagent's transcript, for an agent that keeps one.
    fn transcript_reader(&self) -> Option<TranscriptReader> {
        None
    }

    /// For an agent whose model is sent with every change of selection: what to
    /// send. `None` leaves the switch to the runtime.
    fn model_write(&self, _options: &[Value], _picked: &str) -> Option<Option<(String, String)>> {
        None
    }

    /// `(option id, level)` of the thinking level to send with a selection.
    fn thinking_write(
        &self,
        _options: &[Value],
        _selection: &Value,
        _applied: Option<&str>,
    ) -> Option<(String, String)> {
        None
    }

    /// Servers the agent loads by itself, which are not offered to it again.
    fn own_mcp_servers(&self) -> Vec<String> {
        Vec::new()
    }

    /// What a new process's first prompt waits for.
    fn before_first_prompt(&self) -> Option<Pin<Box<dyn Future<Output = ()> + Send>>> {
        None
    }

    /// Whether a `/compact` prompt compacts the agent's history, so its next
    /// prompt needs Ocean's instructions and notes again.
    fn compacts_by_command(&self) -> bool {
        false
    }

    /// Whether the work a resumed session takes up by itself is cancelled before
    /// a restart's continuation prompt.
    fn cancels_resumed_work(&self, _session_id: &str) -> bool {
        false
    }

    /// Why the program that answered `initialize` must not be used.
    fn initialize_refusal(&self, _initialize_result: &Value) -> Option<String> {
        None
    }

    /// What an approval card says when the agent's own fields say it better.
    fn approval_prompt(&self, _request: &Value) -> Option<String> {
        None
    }

    /// How long after a reply closes to ask whether the prompt will ever be answered.
    fn unsettled_reply_grace(&self) -> Option<Duration> {
        None
    }

    /// Whether the agent's records show a finished reply to the prompt, with
    /// nothing left to wake it.
    fn finished_without_answering(&self, _session_id: &str, _start_index: i64) -> bool {
        false
    }

    /// Whether a refused prompt shows the agent's own message and code.
    fn shows_prompt_errors(&self) -> bool {
        true
    }

    /// What an exit of the program means, when the agent can tell more than its code.
    fn exit_failure(&self, _code: Option<i32>) -> Option<Value> {
        None
    }

    /// Looks for subagents that outlive the call that launched them.
    fn children_at_work(&self) -> Option<ChildrenAtWork> {
        None
    }

    /// A `session/update` of the agent's own file reads as it should read,
    /// when that differs.
    fn repair_update(&self, _params: &Value) -> Option<Value> {
        None
    }

    /// A read this client served or refused. Gives the call a served read
    /// completes, as `(session, call)`.
    fn read_attempted(&self, _path: &str, _served: bool) -> Option<(String, String)> {
        None
    }

    /// A new prompt: earlier unanswered reads take no more credit.
    fn reset_reads(&self) {}

    /// Maps a flavor-specific plan update tool call into ACP plan entries.
    fn update_steps_plan(&self, _tool_call: &Value) -> Option<Vec<Value>> {
        None
    }

    /// Extracts a unified diff patch from a file edit tool call's raw input.
    fn edit_patch(&self, _raw_input: &Value) -> Option<String> {
        None
    }

    /// Captures a baseline cursor before `session/prompt` runs (e.g. session log index).
    fn snapshot_prompt_baseline(&self, _session_id: &str) -> i64 {
        -1
    }

    /// Inspects a `session/prompt` result, optional baseline, and stderr tail for failures.
    fn classify_prompt_outcome(&self, stop_reason: &str, _stderr_tail: &str) -> Option<Value> {
        if stop_reason == "refusal" {
            return Some(json!({
                "class": "provider_error",
                "message": "The agent refused this request. The agent's next turn won't include this message or its reply.",
                "code": "refusal",
                "retryable": Value::Null,
            }));
        }
        None
    }

    /// Extended outcome check receiving the native session id and pre-prompt baseline.
    fn inspect_prompt_outcome(
        &self,
        _session_id: &str,
        _start_index: i64,
        stop_reason: &str,
        stderr_tail: &str,
    ) -> Option<Value> {
        self.classify_prompt_outcome(stop_reason, stderr_tail)
    }
}

/// Strictly spec-compliant flavor for generic ACP Registry and local ACP agents.
#[derive(Debug, Default)]
pub struct GenericAcpFlavor;

impl AcpFlavor for GenericAcpFlavor {
    fn driver(&self) -> &str {
        "acpRegistry"
    }
}
