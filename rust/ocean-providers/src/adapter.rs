use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ProviderDriverKind {
    Replay,
    Codex,
    ClaudeAgent,
    OpenCode,
    Antigravity,
    AcpGeneric,
    #[serde(untagged)]
    Other(String),
}

impl ProviderDriverKind {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Replay => "replay",
            Self::Codex => "codex",
            Self::ClaudeAgent => "claudeAgent",
            Self::OpenCode => "opencode",
            Self::Antigravity => "antigravity",
            Self::AcpGeneric => "acpRegistry",
            Self::Other(s) => s.as_str(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RuntimeMode {
    ApprovalRequired,
    AutoAcceptEdits,
    FullAccess,
    #[serde(rename = "read-only")]
    ReadOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum InteractionMode {
    Default,
    Plan,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelSelection {
    pub instance_id: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<(String, Value)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimePolicy {
    pub runtime_mode: RuntimeMode,
    pub interaction_mode: InteractionMode,
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_policy: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_policy: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnMessage {
    pub message_id: String,
    pub text: String,
    #[serde(default)]
    pub created_by: String,
    #[serde(default)]
    pub creation_source: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub carried_steer_message_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderCapabilities {
    pub supports_streaming: bool,
    pub supports_tool_calls: bool,
    pub supports_approvals: bool,
    pub supports_questions: bool,
    pub supports_active_steering: bool,
    pub supports_interrupt: bool,
    pub supports_background_work: bool,
    pub supports_subagents: bool,
    pub supports_rollback: bool,
    pub supports_fork: bool,
    pub supports_native_resume: bool,
    pub supports_compaction: bool,
    pub idle_timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenSessionInput {
    pub thread_id: String,
    pub provider_session_id: String,
    pub model_selection: ModelSelection,
    pub runtime_policy: RuntimePolicy,
    pub resume_native_thread_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnsureThreadInput {
    pub thread_id: String,
    pub title: Option<String>,
    pub model_selection: ModelSelection,
    pub runtime_policy: RuntimePolicy,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartTurnInput {
    pub thread_id: String,
    pub run_id: String,
    pub run_ordinal: u64,
    pub provider_thread_id: String,
    pub message: TurnMessage,
    pub model_selection: ModelSelection,
    pub runtime_policy: RuntimePolicy,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SteerInput {
    pub thread_id: String,
    pub run_id: String,
    pub provider_thread_id: String,
    pub provider_turn_id: String,
    pub message: TurnMessage,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InterruptInput {
    pub provider_thread_id: String,
    pub provider_turn_id: String,
    pub request_runtime_restart: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeRequestResponseInput {
    pub request_id: String,
    pub decision: Option<String>,
    pub feedback: Option<String>,
    pub answers: Option<Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TurnTerminalStatus {
    Completed,
    Interrupted,
    Cancelled,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnknownMessageRecord {
    pub driver: String,
    pub kind: String,
    pub detail: String,
    pub payload: Value,
}

/// Normalized provider events matching the domain concepts of
/// `packages/provider-core/src/server/ProviderAdapter.ts`.
///
/// Unknown upstream frames never panic or drop silently: adapters log them into
/// `WarningLog` and emit `ProviderAdapterEvent::UnknownMessage`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProviderAdapterEvent {
    #[serde(rename = "provider_session.updated")]
    ProviderSessionUpdated {
        driver: String,
        provider_session_id: String,
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    #[serde(rename = "provider_thread.updated")]
    ProviderThreadUpdated {
        driver: String,
        provider_thread_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pending_background_work: Option<bool>,
    },
    #[serde(rename = "provider_turn.updated")]
    ProviderTurnUpdated {
        driver: String,
        provider_thread_id: String,
        provider_turn_id: String,
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        token_usage: Option<Value>,
    },
    #[serde(rename = "thread_model_selection.updated")]
    ThreadModelSelectionUpdated {
        driver: String,
        provider_thread_id: String,
        from_model: Option<String>,
        to_model: String,
        reason: Option<String>,
    },
    #[serde(rename = "node.updated")]
    NodeUpdated {
        driver: String,
        node_id: String,
        kind: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_turn_id: Option<String>,
        status: String,
    },
    #[serde(rename = "subagent.updated")]
    SubagentUpdated {
        driver: String,
        subagent_id: String,
        provider_thread_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        native_thread_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_call_id: Option<String>,
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<Value>,
    },
    #[serde(rename = "message.updated")]
    MessageUpdated {
        driver: String,
        message_id: String,
        role: String,
        text: String,
        streaming: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_turn_id: Option<String>,
    },
    #[serde(rename = "turn_item.updated")]
    TurnItemUpdated {
        driver: String,
        item_id: String,
        item_type: String,
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_turn_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<Value>,
    },
    #[serde(rename = "steer.updated")]
    SteerUpdated {
        driver: String,
        provider_thread_id: String,
        provider_turn_id: String,
        message_id: String,
        status: String,
    },
    #[serde(rename = "background_work.updated")]
    BackgroundWorkUpdated {
        driver: String,
        provider_turn_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        task_id: Option<String>,
        pending: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<Value>,
    },
    #[serde(rename = "command_output.delta")]
    CommandOutputDelta {
        driver: String,
        item_id: String,
        chunk: String,
    },
    #[serde(rename = "runtime_request.updated")]
    RuntimeRequestUpdated {
        driver: String,
        request_id: String,
        provider_thread_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_turn_id: Option<String>,
        kind: String,
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        payload: Option<Value>,
    },
    #[serde(rename = "plan.updated")]
    PlanUpdated {
        driver: String,
        provider_thread_id: String,
        provider_turn_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        explanation: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        steps: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
    #[serde(rename = "thread.reverted")]
    ThreadReverted {
        driver: String,
        provider_thread_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to_turn_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        payload: Option<Value>,
    },
    #[serde(rename = "goal.cleared")]
    GoalCleared {
        driver: String,
        provider_thread_id: String,
    },
    #[serde(rename = "rate_limit.updated")]
    RateLimitUpdated { driver: String, payload: Value },
    #[serde(rename = "turn.terminal")]
    TurnTerminal {
        driver: String,
        provider_thread_id: String,
        provider_turn_id: String,
        status: TurnTerminalStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        token_usage: Option<Value>,
        thread_reusable: bool,
    },
    #[serde(rename = "unknown.message")]
    UnknownMessage {
        driver: String,
        kind: String,
        payload: Value,
    },
    #[serde(rename = "process.exited")]
    ProcessExited {
        driver: String,
        pid: Option<u32>,
        exit_code: Option<i32>,
        unexpected: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stderr_tail: Option<String>,
    },
}

impl ProviderAdapterEvent {
    pub fn event_type(&self) -> &'static str {
        match self {
            Self::ProviderSessionUpdated { .. } => "provider_session.updated",
            Self::ProviderThreadUpdated { .. } => "provider_thread.updated",
            Self::ProviderTurnUpdated { .. } => "provider_turn.updated",
            Self::ThreadModelSelectionUpdated { .. } => "thread_model_selection.updated",
            Self::NodeUpdated { .. } => "node.updated",
            Self::SubagentUpdated { .. } => "subagent.updated",
            Self::MessageUpdated { .. } => "message.updated",
            Self::TurnItemUpdated { .. } => "turn_item.updated",
            Self::SteerUpdated { .. } => "steer.updated",
            Self::BackgroundWorkUpdated { .. } => "background_work.updated",
            Self::CommandOutputDelta { .. } => "command_output.delta",
            Self::RuntimeRequestUpdated { .. } => "runtime_request.updated",
            Self::PlanUpdated { .. } => "plan.updated",
            Self::ThreadReverted { .. } => "thread.reverted",
            Self::GoalCleared { .. } => "goal.cleared",
            Self::RateLimitUpdated { .. } => "rate_limit.updated",
            Self::TurnTerminal { .. } => "turn.terminal",
            Self::UnknownMessage { .. } => "unknown.message",
            Self::ProcessExited { .. } => "process.exited",
        }
    }
}

#[derive(Debug, Error)]
pub enum ProviderAdapterError {
    #[error("Failed to open {driver} session {provider_session_id}: {detail}")]
    OpenSession {
        driver: String,
        provider_session_id: String,
        detail: String,
    },
    #[error("Failed to ensure {driver} thread for {thread_id}: {detail}")]
    EnsureThread {
        driver: String,
        thread_id: String,
        detail: String,
    },
    #[error("Failed to resume {driver} thread {provider_thread_id}: {detail}")]
    ResumeThread {
        driver: String,
        provider_thread_id: String,
        detail: String,
    },
    #[error("Failed to start turn {run_id} on {driver}: {detail}")]
    TurnStart {
        driver: String,
        run_id: String,
        detail: String,
    },
    #[error("{driver} does not support active-run steering on {provider_thread_id}")]
    SteerUnsupported {
        driver: String,
        provider_thread_id: String,
    },
    #[error("Failed to steer {driver} turn {provider_turn_id}: {detail}")]
    Steer {
        driver: String,
        provider_turn_id: String,
        detail: String,
    },
    #[error("Failed to interrupt {driver} turn {provider_turn_id}: {detail}")]
    Interrupt {
        driver: String,
        provider_turn_id: String,
        detail: String,
    },
    #[error("Failed to respond to {driver} request {request_id}: {detail}")]
    RuntimeRequestResponse {
        driver: String,
        request_id: String,
        detail: String,
    },
    #[error("{driver} protocol error: {detail}")]
    Protocol { driver: String, detail: String },
    #[error("{driver} process exited unexpectedly (code={exit_code:?}): {detail}")]
    ProcessExited {
        driver: String,
        exit_code: Option<i32>,
        detail: String,
    },
    #[error("No running {driver} session owns this thread")]
    SessionStopped { driver: String },
    #[error("Unsupported operation on {driver}: {operation}")]
    Unsupported { driver: String, operation: String },
}

#[derive(Clone, Default)]
pub struct WarningLog {
    entries: Arc<Mutex<Vec<UnknownMessageRecord>>>,
}

impl WarningLog {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_unknown(&self, driver: &str, kind: &str, detail: &str, payload: Value) {
        let rec = UnknownMessageRecord {
            driver: driver.to_string(),
            kind: kind.to_string(),
            detail: detail.to_string(),
            payload,
        };
        if let Ok(mut guard) = self.entries.lock() {
            guard.push(rec);
        }
    }

    pub fn snapshot(&self) -> Vec<UnknownMessageRecord> {
        self.entries.lock().map(|g| g.clone()).unwrap_or_default()
    }
}

pub trait ProviderAdapterSession: Send + Sync {
    fn driver(&self) -> &ProviderDriverKind;
    fn provider_session_id(&self) -> &str;
    fn ensure_thread(
        &self,
        input: EnsureThreadInput,
    ) -> BoxFuture<'_, Result<String, ProviderAdapterError>>;
    fn resume_thread(
        &self,
        provider_thread_id: String,
    ) -> BoxFuture<'_, Result<(), ProviderAdapterError>>;
    fn start_turn(
        &self,
        input: StartTurnInput,
    ) -> BoxFuture<'_, Result<Vec<ProviderAdapterEvent>, ProviderAdapterError>>;
    fn steer_turn(&self, input: SteerInput) -> BoxFuture<'_, Result<(), ProviderAdapterError>>;
    fn interrupt_turn(
        &self,
        input: InterruptInput,
    ) -> BoxFuture<'_, Result<(), ProviderAdapterError>>;
    fn respond_to_request(
        &self,
        input: RuntimeRequestResponseInput,
    ) -> BoxFuture<'_, Result<(), ProviderAdapterError>>;
    fn has_pending_background_work(&self) -> bool;
    fn unload_thread(
        &self,
        provider_thread_id: &str,
    ) -> BoxFuture<'_, Result<(), ProviderAdapterError>>;
    fn close(&self) -> BoxFuture<'_, Result<(), ProviderAdapterError>>;
}

pub trait ProviderAdapter: Send + Sync {
    fn instance_id(&self) -> &str;
    fn driver(&self) -> &ProviderDriverKind;
    fn capabilities(&self) -> ProviderCapabilities;
    fn open_session(
        &self,
        input: OpenSessionInput,
    ) -> BoxFuture<'_, Result<Box<dyn ProviderAdapterSession>, ProviderAdapterError>>;
}
