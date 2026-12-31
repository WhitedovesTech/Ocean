//! Extension point for ACP-based providers.
//!
//! Generic ACP Registry agents use `GenericAcpFlavor` and follow the ACP spec
//! strictly. Dedicated first-party drivers (such as Antigravity, and future
//! Qwen Code / Cursor / Devin flavors) implement `AcpFlavor` without adding
//! agent-specific branches to the shared ACP runtime.

use super::session_config::AcpSessionModeState;
use std::{sync::Arc, time::Duration};

use serde_json::{Map, Value, json};

use super::mcp::AcpMcpHandler;
use crate::live::{LiveError, env::Environment};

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

    /// Extracts `(child_session_id, model)` from a subagent spawn tool call.
    fn swarm_add_info(&self, _tool_call: &Value) -> Option<(Option<String>, Option<String>)> {
        None
    }

    /// Returns true if this tool call represents a provider-native subagent batch.
    fn is_subagent_tool_call(&self, _tool_call: &Value) -> bool {
        false
    }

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
