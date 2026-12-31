use std::collections::HashMap;

use serde_json::Value;

use crate::adapter::{ProviderAdapterEvent, TurnTerminalStatus, WarningLog};

pub const CODEX_DRIVER: &str = "codex";

#[derive(Debug, Clone, Default)]
struct ActiveTurnState {
    assistant_text: HashMap<String, String>,
    reasoning_text: HashMap<String, String>,
    plan_text: HashMap<String, String>,
    pending_steers: Vec<String>,
}

/// Stateful JSON-RPC normalizer for the Codex app-server protocol.
/// Handles all 26 recorded scenarios without dropping unknown messages.
pub struct CodexNormalizer {
    warnings: WarningLog,
    current_thread_id: String,
    current_turn_id: String,
    turns: HashMap<String, ActiveTurnState>,
    item_types: HashMap<String, String>,
    open_requests: HashMap<String, String>,
}

impl CodexNormalizer {
    pub fn new(warnings: WarningLog) -> Self {
        Self {
            warnings,
            current_thread_id: String::new(),
            current_turn_id: String::new(),
            turns: HashMap::new(),
            item_types: HashMap::new(),
            open_requests: HashMap::new(),
        }
    }

    pub fn track_pending_steer(&mut self, turn_id: &str, message_id: &str) {
        self.turns
            .entry(turn_id.to_string())
            .or_default()
            .pending_steers
            .push(message_id.to_string());
    }

    pub fn handle_frame(&mut self, frame: &Value) -> Vec<ProviderAdapterEvent> {
        let Some(obj) = frame.as_object() else {
            self.warnings.record_unknown(
                CODEX_DRIVER,
                "non_object",
                "Codex frame was not a JSON object",
                frame.clone(),
            );
            return vec![ProviderAdapterEvent::UnknownMessage {
                driver: CODEX_DRIVER.to_string(),
                kind: "non_object".to_string(),
                payload: frame.clone(),
            }];
        };

        // JSON-RPC result responses (no `method` field).
        if !obj.contains_key("method") {
            return self.handle_result_frame(obj);
        }

        let Some(method) = obj.get("method").and_then(Value::as_str) else {
            self.warnings.record_unknown(
                CODEX_DRIVER,
                "invalid_method",
                "Codex frame had non-string method",
                frame.clone(),
            );
            return vec![ProviderAdapterEvent::UnknownMessage {
                driver: CODEX_DRIVER.to_string(),
                kind: "invalid_method".to_string(),
                payload: frame.clone(),
            }];
        };
        let params = obj.get("params").unwrap_or(&Value::Null);

        // Server-initiated request (has both `method` and `id`).
        if let Some(id_val) = obj.get("id") {
            return self.handle_server_request(id_val, method, params, frame);
        }

        self.handle_notification(method, params, frame)
    }

    fn handle_result_frame(
        &mut self,
        obj: &serde_json::Map<String, Value>,
    ) -> Vec<ProviderAdapterEvent> {
        let Some(result) = obj.get("result") else {
            if let Some(err) = obj.get("error") {
                return vec![ProviderAdapterEvent::UnknownMessage {
                    driver: CODEX_DRIVER.to_string(),
                    kind: "rpc_error".to_string(),
                    payload: err.clone(),
                }];
            }
            return Vec::new();
        };
        if let Some(thread) = result.get("thread")
            && let Some(tid) = thread.get("id").and_then(Value::as_str)
        {
            self.current_thread_id = tid.to_string();
            let title = thread
                .get("name")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let status = thread
                .get("status")
                .and_then(|s| s.get("type"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            return vec![ProviderAdapterEvent::ProviderThreadUpdated {
                driver: CODEX_DRIVER.to_string(),
                provider_thread_id: tid.to_string(),
                title,
                status,
                pending_background_work: None,
            }];
        }
        if let Some(turn) = result.get("turn")
            && let Some(turn_id) = turn.get("id").and_then(Value::as_str)
        {
            self.current_turn_id = turn_id.to_string();
            self.turns.entry(turn_id.to_string()).or_default();
            let status = normalize_codex_turn_status(
                turn.get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("inProgress"),
            );
            return vec![ProviderAdapterEvent::ProviderTurnUpdated {
                driver: CODEX_DRIVER.to_string(),
                provider_thread_id: self.current_thread_id.clone(),
                provider_turn_id: turn_id.to_string(),
                status: status.to_string(),
                token_usage: None,
            }];
        }
        Vec::new()
    }

    fn handle_server_request(
        &mut self,
        id_val: &Value,
        method: &str,
        params: &Value,
        raw: &Value,
    ) -> Vec<ProviderAdapterEvent> {
        let req_id = value_id_string(id_val);
        let thread_id = str_field(params, "threadId")
            .unwrap_or(&self.current_thread_id)
            .to_string();
        let turn_id = str_field(params, "turnId").map(ToOwned::to_owned);
        let kind = match method {
            "item/commandExecution/requestApproval" => "command_approval",
            "item/fileChange/requestApproval" => "file_change_approval",
            "item/tool/requestUserInput" => "user_input",
            other => {
                self.warnings.record_unknown(
                    CODEX_DRIVER,
                    other,
                    "Unknown Codex server request method",
                    raw.clone(),
                );
                return vec![ProviderAdapterEvent::UnknownMessage {
                    driver: CODEX_DRIVER.to_string(),
                    kind: other.to_string(),
                    payload: raw.clone(),
                }];
            }
        };
        self.open_requests.insert(req_id.clone(), thread_id.clone());
        vec![ProviderAdapterEvent::RuntimeRequestUpdated {
            driver: CODEX_DRIVER.to_string(),
            request_id: req_id,
            provider_thread_id: thread_id,
            provider_turn_id: turn_id,
            kind: kind.to_string(),
            status: "pending".to_string(),
            payload: Some(params.clone()),
        }]
    }

    fn handle_notification(
        &mut self,
        method: &str,
        params: &Value,
        raw: &Value,
    ) -> Vec<ProviderAdapterEvent> {
        match method {
            "configWarning" | "remoteControl/status/changed" | "account/updated" => Vec::new(),
            "account/rateLimits/updated" => vec![ProviderAdapterEvent::RateLimitUpdated {
                driver: CODEX_DRIVER.to_string(),
                payload: params.get("rateLimits").cloned().unwrap_or(Value::Null),
            }],
            "mcpServer/startupStatus/updated" | "thread/settings/updated" => Vec::new(),
            "thread/started" => {
                let thread = params.get("thread").unwrap_or(&Value::Null);
                if let Some(tid) = str_field(thread, "id") {
                    self.current_thread_id = tid.to_string();
                    vec![ProviderAdapterEvent::ProviderThreadUpdated {
                        driver: CODEX_DRIVER.to_string(),
                        provider_thread_id: tid.to_string(),
                        title: str_field(thread, "name").map(ToOwned::to_owned),
                        status: thread
                            .get("status")
                            .and_then(|s| s.get("type"))
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned),
                        pending_background_work: None,
                    }]
                } else {
                    Vec::new()
                }
            }
            "thread/name/updated" => {
                let tid = str_field(params, "threadId")
                    .unwrap_or(&self.current_thread_id)
                    .to_string();
                vec![ProviderAdapterEvent::ProviderThreadUpdated {
                    driver: CODEX_DRIVER.to_string(),
                    provider_thread_id: tid,
                    title: str_field(params, "threadName").map(ToOwned::to_owned),
                    status: None,
                    pending_background_work: None,
                }]
            }
            "thread/status/changed" => {
                let tid = str_field(params, "threadId")
                    .unwrap_or(&self.current_thread_id)
                    .to_string();
                let status = params
                    .get("status")
                    .and_then(|s| s.get("type"))
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                vec![ProviderAdapterEvent::ProviderThreadUpdated {
                    driver: CODEX_DRIVER.to_string(),
                    provider_thread_id: tid,
                    title: None,
                    status,
                    pending_background_work: None,
                }]
            }
            "thread/tokenUsage/updated" => {
                let tid = str_field(params, "threadId")
                    .unwrap_or(&self.current_thread_id)
                    .to_string();
                let turn_id = str_field(params, "turnId")
                    .unwrap_or(&self.current_turn_id)
                    .to_string();
                vec![ProviderAdapterEvent::ProviderTurnUpdated {
                    driver: CODEX_DRIVER.to_string(),
                    provider_thread_id: tid,
                    provider_turn_id: turn_id,
                    status: "running".to_string(),
                    token_usage: params.get("tokenUsage").cloned(),
                }]
            }
            "thread/reverted" => {
                let tid = str_field(params, "threadId")
                    .unwrap_or(&self.current_thread_id)
                    .to_string();
                vec![ProviderAdapterEvent::ThreadReverted {
                    driver: CODEX_DRIVER.to_string(),
                    provider_thread_id: tid,
                    to_turn_id: str_field(params, "turnId").map(ToOwned::to_owned),
                    payload: Some(params.clone()),
                }]
            }
            "thread/goal/cleared" => {
                let tid = str_field(params, "threadId")
                    .unwrap_or(&self.current_thread_id)
                    .to_string();
                vec![ProviderAdapterEvent::GoalCleared {
                    driver: CODEX_DRIVER.to_string(),
                    provider_thread_id: tid,
                }]
            }
            "model/rerouted" => {
                let tid = str_field(params, "threadId")
                    .unwrap_or(&self.current_thread_id)
                    .to_string();
                vec![ProviderAdapterEvent::ThreadModelSelectionUpdated {
                    driver: CODEX_DRIVER.to_string(),
                    provider_thread_id: tid,
                    from_model: str_field(params, "fromModel").map(ToOwned::to_owned),
                    to_model: str_field(params, "toModel").unwrap_or("").to_string(),
                    reason: str_field(params, "reason").map(ToOwned::to_owned),
                }]
            }
            "serverRequest/resolved" => {
                let req_id = params
                    .get("requestId")
                    .map(value_id_string)
                    .unwrap_or_default();
                let tid = str_field(params, "threadId")
                    .map(ToOwned::to_owned)
                    .or_else(|| self.open_requests.remove(&req_id))
                    .unwrap_or_else(|| self.current_thread_id.clone());
                vec![ProviderAdapterEvent::RuntimeRequestUpdated {
                    driver: CODEX_DRIVER.to_string(),
                    request_id: req_id,
                    provider_thread_id: tid,
                    provider_turn_id: str_field(params, "turnId").map(ToOwned::to_owned),
                    kind: "resolved".to_string(),
                    status: "resolved".to_string(),
                    payload: Some(params.clone()),
                }]
            }
            "turn/started" => {
                let tid = str_field(params, "threadId")
                    .unwrap_or(&self.current_thread_id)
                    .to_string();
                let turn = params.get("turn").unwrap_or(&Value::Null);
                let turn_id = str_field(turn, "id").unwrap_or("").to_string();
                self.current_thread_id = tid.clone();
                self.current_turn_id = turn_id.clone();
                self.turns.entry(turn_id.clone()).or_default();
                vec![
                    ProviderAdapterEvent::ProviderTurnUpdated {
                        driver: CODEX_DRIVER.to_string(),
                        provider_thread_id: tid,
                        provider_turn_id: turn_id.clone(),
                        status: "running".to_string(),
                        token_usage: None,
                    },
                    ProviderAdapterEvent::NodeUpdated {
                        driver: CODEX_DRIVER.to_string(),
                        node_id: format!("root_turn:{turn_id}"),
                        kind: "root_turn".to_string(),
                        provider_turn_id: Some(turn_id),
                        status: "running".to_string(),
                    },
                ]
            }
            "turn/completed" => {
                let tid = str_field(params, "threadId")
                    .unwrap_or(&self.current_thread_id)
                    .to_string();
                let turn = params.get("turn").unwrap_or(&Value::Null);
                let turn_id = str_field(turn, "id")
                    .unwrap_or(&self.current_turn_id)
                    .to_string();
                let raw_status = str_field(turn, "status").unwrap_or("completed");
                let status = match raw_status {
                    "interrupted" => TurnTerminalStatus::Interrupted,
                    "cancelled" => TurnTerminalStatus::Cancelled,
                    "failed" => TurnTerminalStatus::Failed,
                    _ => TurnTerminalStatus::Completed,
                };
                let mut out = Vec::new();
                if let Some(state) = self.turns.remove(&turn_id) {
                    for msg_id in state.pending_steers {
                        out.push(ProviderAdapterEvent::SteerUpdated {
                            driver: CODEX_DRIVER.to_string(),
                            provider_thread_id: tid.clone(),
                            provider_turn_id: turn_id.clone(),
                            message_id: msg_id,
                            status: if status == TurnTerminalStatus::Completed {
                                "completed".to_string()
                            } else {
                                "cancelled".to_string()
                            },
                        });
                    }
                }
                out.push(ProviderAdapterEvent::TurnTerminal {
                    driver: CODEX_DRIVER.to_string(),
                    provider_thread_id: tid,
                    provider_turn_id: turn_id,
                    status,
                    error: turn.get("error").filter(|v| !v.is_null()).cloned(),
                    token_usage: None,
                    thread_reusable: status != TurnTerminalStatus::Failed,
                });
                out
            }
            "turn/plan/updated" => {
                let tid = str_field(params, "threadId")
                    .unwrap_or(&self.current_thread_id)
                    .to_string();
                let turn_id = str_field(params, "turnId")
                    .unwrap_or(&self.current_turn_id)
                    .to_string();
                vec![ProviderAdapterEvent::PlanUpdated {
                    driver: CODEX_DRIVER.to_string(),
                    provider_thread_id: tid,
                    provider_turn_id: turn_id,
                    explanation: str_field(params, "explanation").map(ToOwned::to_owned),
                    steps: params.get("plan").cloned(),
                    text: None,
                }]
            }
            "item/started" => self.handle_item_lifecycle(params, false),
            "item/completed" => self.handle_item_lifecycle(params, true),
            "item/agentMessage/delta" => {
                let turn_id = str_field(params, "turnId")
                    .unwrap_or(&self.current_turn_id)
                    .to_string();
                let item_id = str_field(params, "itemId").unwrap_or("").to_string();
                let delta = str_field(params, "delta").unwrap_or("");
                let full_text = {
                    let state = self.turns.entry(turn_id.clone()).or_default();
                    let buf = state.assistant_text.entry(item_id.clone()).or_default();
                    buf.push_str(delta);
                    buf.clone()
                };
                vec![ProviderAdapterEvent::MessageUpdated {
                    driver: CODEX_DRIVER.to_string(),
                    message_id: item_id,
                    role: "assistant".to_string(),
                    text: full_text,
                    streaming: true,
                    provider_turn_id: Some(turn_id),
                }]
            }
            "item/commandExecution/outputDelta" => {
                let item_id = str_field(params, "itemId").unwrap_or("").to_string();
                let delta = str_field(params, "delta").unwrap_or("").to_string();
                vec![ProviderAdapterEvent::CommandOutputDelta {
                    driver: CODEX_DRIVER.to_string(),
                    item_id,
                    chunk: delta,
                }]
            }
            "item/plan/delta" => {
                let tid = str_field(params, "threadId")
                    .unwrap_or(&self.current_thread_id)
                    .to_string();
                let turn_id = str_field(params, "turnId")
                    .unwrap_or(&self.current_turn_id)
                    .to_string();
                let item_id = str_field(params, "itemId").unwrap_or("").to_string();
                let delta = str_field(params, "delta").unwrap_or("");
                let full_text = {
                    let state = self.turns.entry(turn_id.clone()).or_default();
                    let buf = state.plan_text.entry(item_id).or_default();
                    buf.push_str(delta);
                    buf.clone()
                };
                vec![ProviderAdapterEvent::PlanUpdated {
                    driver: CODEX_DRIVER.to_string(),
                    provider_thread_id: tid,
                    provider_turn_id: turn_id,
                    explanation: None,
                    steps: None,
                    text: Some(full_text),
                }]
            }
            "item/reasoning/summaryPartAdded" => Vec::new(),
            "item/reasoning/summaryTextDelta" => {
                let turn_id = str_field(params, "turnId")
                    .unwrap_or(&self.current_turn_id)
                    .to_string();
                let item_id = str_field(params, "itemId").unwrap_or("").to_string();
                let delta = str_field(params, "delta").unwrap_or("");
                let full_text = {
                    let state = self.turns.entry(turn_id.clone()).or_default();
                    let buf = state.reasoning_text.entry(item_id.clone()).or_default();
                    buf.push_str(delta);
                    buf.clone()
                };
                vec![ProviderAdapterEvent::TurnItemUpdated {
                    driver: CODEX_DRIVER.to_string(),
                    item_id,
                    item_type: "reasoning".to_string(),
                    status: "running".to_string(),
                    provider_turn_id: Some(turn_id),
                    text: Some(full_text),
                    detail: None,
                }]
            }
            other => {
                self.warnings.record_unknown(
                    CODEX_DRIVER,
                    other,
                    "Unknown Codex notification method",
                    raw.clone(),
                );
                vec![ProviderAdapterEvent::UnknownMessage {
                    driver: CODEX_DRIVER.to_string(),
                    kind: other.to_string(),
                    payload: raw.clone(),
                }]
            }
        }
    }

    fn handle_item_lifecycle(
        &mut self,
        params: &Value,
        completed: bool,
    ) -> Vec<ProviderAdapterEvent> {
        let tid = str_field(params, "threadId")
            .unwrap_or(&self.current_thread_id)
            .to_string();
        let turn_id = str_field(params, "turnId")
            .unwrap_or(&self.current_turn_id)
            .to_string();
        let item = params.get("item").unwrap_or(&Value::Null);
        let item_id = str_field(item, "id").unwrap_or("").to_string();
        let item_type = str_field(item, "type").unwrap_or("unknown").to_string();
        self.item_types.insert(item_id.clone(), item_type.clone());
        let status = str_field(item, "status")
            .map(normalize_codex_item_status)
            .unwrap_or(if completed { "completed" } else { "running" });

        match item_type.as_str() {
            "userMessage" => {
                let text = extract_content_text(item.get("content"));
                vec![
                    ProviderAdapterEvent::MessageUpdated {
                        driver: CODEX_DRIVER.to_string(),
                        message_id: item_id.clone(),
                        role: "user".to_string(),
                        text: text.clone(),
                        streaming: false,
                        provider_turn_id: Some(turn_id.clone()),
                    },
                    ProviderAdapterEvent::TurnItemUpdated {
                        driver: CODEX_DRIVER.to_string(),
                        item_id,
                        item_type: "user_message".to_string(),
                        status: status.to_string(),
                        provider_turn_id: Some(turn_id),
                        text: Some(text),
                        detail: None,
                    },
                ]
            }
            "agentMessage" => {
                let text = str_field(item, "text")
                    .map(ToOwned::to_owned)
                    .unwrap_or_default();
                let mut out = vec![ProviderAdapterEvent::MessageUpdated {
                    driver: CODEX_DRIVER.to_string(),
                    message_id: item_id.clone(),
                    role: "assistant".to_string(),
                    text: text.clone(),
                    streaming: !completed,
                    provider_turn_id: Some(turn_id.clone()),
                }];
                if completed {
                    out.push(ProviderAdapterEvent::TurnItemUpdated {
                        driver: CODEX_DRIVER.to_string(),
                        item_id: item_id.clone(),
                        item_type: "assistant_message".to_string(),
                        status: "completed".to_string(),
                        provider_turn_id: Some(turn_id.clone()),
                        text: Some(text),
                        detail: None,
                    });
                    out.push(ProviderAdapterEvent::NodeUpdated {
                        driver: CODEX_DRIVER.to_string(),
                        node_id: format!("assistant_message:{item_id}"),
                        kind: "assistant_message".to_string(),
                        provider_turn_id: Some(turn_id),
                        status: "completed".to_string(),
                    });
                }
                out
            }
            "reasoning" => {
                let summary = item
                    .get("summary")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .filter(|s| !s.is_empty());
                vec![ProviderAdapterEvent::TurnItemUpdated {
                    driver: CODEX_DRIVER.to_string(),
                    item_id,
                    item_type: "reasoning".to_string(),
                    status: status.to_string(),
                    provider_turn_id: Some(turn_id),
                    text: summary,
                    detail: None,
                }]
            }
            "commandExecution" => vec![ProviderAdapterEvent::TurnItemUpdated {
                driver: CODEX_DRIVER.to_string(),
                item_id,
                item_type: "command_execution".to_string(),
                status: status.to_string(),
                provider_turn_id: Some(turn_id),
                text: str_field(item, "command").map(ToOwned::to_owned),
                detail: Some(item.clone()),
            }],
            "fileChange" => vec![ProviderAdapterEvent::TurnItemUpdated {
                driver: CODEX_DRIVER.to_string(),
                item_id,
                item_type: "file_change".to_string(),
                status: status.to_string(),
                provider_turn_id: Some(turn_id),
                text: None,
                detail: Some(item.clone()),
            }],
            "plan" => {
                let text = str_field(item, "text").map(ToOwned::to_owned);
                vec![
                    ProviderAdapterEvent::PlanUpdated {
                        driver: CODEX_DRIVER.to_string(),
                        provider_thread_id: tid,
                        provider_turn_id: turn_id.clone(),
                        explanation: None,
                        steps: None,
                        text: text.clone(),
                    },
                    ProviderAdapterEvent::TurnItemUpdated {
                        driver: CODEX_DRIVER.to_string(),
                        item_id,
                        item_type: "proposed_plan".to_string(),
                        status: status.to_string(),
                        provider_turn_id: Some(turn_id),
                        text,
                        detail: None,
                    },
                ]
            }
            "webSearch" => vec![ProviderAdapterEvent::TurnItemUpdated {
                driver: CODEX_DRIVER.to_string(),
                item_id,
                item_type: "web_search".to_string(),
                status: status.to_string(),
                provider_turn_id: Some(turn_id),
                text: str_field(item, "query").map(ToOwned::to_owned),
                detail: Some(item.clone()),
            }],
            "collabAgentToolCall" => {
                let prompt = str_field(item, "prompt").map(ToOwned::to_owned);
                let receivers = item
                    .get("receiverThreadIds")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                vec![ProviderAdapterEvent::SubagentUpdated {
                    driver: CODEX_DRIVER.to_string(),
                    subagent_id: item_id.clone(),
                    provider_thread_id: tid,
                    native_thread_id: receivers,
                    tool_call_id: Some(item_id),
                    status: status.to_string(),
                    prompt,
                    result: item.get("agentsStates").cloned(),
                }]
            }
            "subAgentActivity" => {
                let kind = str_field(item, "kind");
                // Messaging a finished child does not start a turn or leave it running.
                if kind == Some("interacted") {
                    return Vec::new();
                }
                let sub_tid = str_field(item, "agentThreadId").map(ToOwned::to_owned);
                let sub_status = kind.map(normalize_codex_item_status).unwrap_or(status);
                vec![ProviderAdapterEvent::SubagentUpdated {
                    driver: CODEX_DRIVER.to_string(),
                    subagent_id: item_id.clone(),
                    provider_thread_id: tid,
                    native_thread_id: sub_tid,
                    tool_call_id: Some(item_id),
                    status: sub_status.to_string(),
                    prompt: str_field(item, "agentPath").map(ToOwned::to_owned),
                    result: Some(item.clone()),
                }]
            }
            other => {
                self.warnings.record_unknown(
                    CODEX_DRIVER,
                    other,
                    "Unknown Codex item type",
                    item.clone(),
                );
                vec![ProviderAdapterEvent::UnknownMessage {
                    driver: CODEX_DRIVER.to_string(),
                    kind: format!("item:{other}"),
                    payload: item.clone(),
                }]
            }
        }
    }
}

fn normalize_codex_turn_status(raw: &str) -> &'static str {
    match raw {
        "inProgress" => "running",
        "completed" => "completed",
        "interrupted" => "interrupted",
        "cancelled" => "cancelled",
        "failed" => "failed",
        _ => "running",
    }
}

fn normalize_codex_item_status(raw: &str) -> &'static str {
    match raw {
        "inProgress" | "started" | "running" => "running",
        "completed" | "finished" | "done" => "completed",
        "failed" | "error" => "failed",
        "declined" | "cancelled" | "interrupted" | "stopped" => "cancelled",
        _ => "running",
    }
}

fn str_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn value_id_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn extract_content_text(content: Option<&Value>) -> String {
    let Some(arr) = content.and_then(Value::as_array) else {
        return String::new();
    };
    arr.iter()
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn interacted_subagent_activity_does_not_emit_running_subagent() {
        let mut normalizer = CodexNormalizer::new(WarningLog::default());
        let events = normalizer.handle_frame(&json!({
            "method": "item/started",
            "params": {
                "threadId": "thread-root",
                "item": {
                    "type": "subAgentActivity",
                    "id": "item-1",
                    "kind": "interacted",
                    "agentThreadId": "child-1",
                    "agentPath": "/root/worker"
                }
            }
        }));
        assert!(events.is_empty());
    }
}
