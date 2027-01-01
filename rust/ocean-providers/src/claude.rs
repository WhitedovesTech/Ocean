use std::collections::{HashMap, HashSet};

use serde_json::Value;

use crate::adapter::{ProviderAdapterEvent, TurnTerminalStatus, WarningLog};

pub const CLAUDE_DRIVER: &str = "claudeAgent";

/// Stateful NDJSON normalizer for Claude's `stream-json` wire messages.
/// Covers all 38 recorded scenarios and logs/preserves unknown messages.
pub struct ClaudeNormalizer {
    warnings: WarningLog,
    session_id: String,
    active_turn_id: String,
    turn_counter: u64,
    active_tasks: HashSet<String>,
    subagent_tasks: HashSet<String>,
    pending_send_user_messages: HashMap<String, String>,
}

impl ClaudeNormalizer {
    pub fn new(warnings: WarningLog) -> Self {
        Self {
            warnings,
            session_id: String::new(),
            active_turn_id: String::new(),
            turn_counter: 0,
            active_tasks: HashSet::new(),
            subagent_tasks: HashSet::new(),
            pending_send_user_messages: HashMap::new(),
        }
    }

    pub fn has_pending_background_work(&self) -> bool {
        !self.active_tasks.is_empty()
    }

    pub fn handle_frame(&mut self, frame: &Value) -> Vec<ProviderAdapterEvent> {
        let Some(frame_type) = frame.get("type").and_then(Value::as_str) else {
            self.warnings.record_unknown(
                CLAUDE_DRIVER,
                "missing_type",
                "Claude frame missing string type",
                frame.clone(),
            );
            return vec![ProviderAdapterEvent::UnknownMessage {
                driver: CLAUDE_DRIVER.to_string(),
                kind: "missing_type".to_string(),
                payload: frame.clone(),
            }];
        };
        if let Some(sid) = frame.get("session_id").and_then(Value::as_str) {
            self.session_id = sid.to_string();
        }
        if self.active_turn_id.is_empty() {
            self.turn_counter += 1;
            self.active_turn_id = format!("claude-turn-{}", self.turn_counter);
        }

        match frame_type {
            "system" => self.handle_system(frame),
            "assistant" => self.handle_assistant(frame),
            "user" => self.handle_user(frame),
            "stream_event" => self.handle_stream_event(frame),
            "rate_limit_event" => vec![ProviderAdapterEvent::RateLimitUpdated {
                driver: CLAUDE_DRIVER.to_string(),
                payload: frame.get("rate_limit_info").cloned().unwrap_or(Value::Null),
            }],
            "permission.request" => {
                let req_id = frame
                    .get("requestId")
                    .or_else(|| frame.get("request_id"))
                    .or_else(|| frame.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or("perm-unknown")
                    .to_string();
                let tool_name = frame
                    .get("toolName")
                    .or_else(|| frame.get("tool_name"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let kind = if tool_name == "AskUserQuestion" {
                    "user_input"
                } else {
                    "permission"
                };
                vec![ProviderAdapterEvent::RuntimeRequestUpdated {
                    driver: CLAUDE_DRIVER.to_string(),
                    request_id: req_id,
                    provider_thread_id: self.session_id.clone(),
                    provider_turn_id: Some(self.active_turn_id.clone()),
                    kind: kind.to_string(),
                    status: "pending".to_string(),
                    payload: Some(frame.clone()),
                }]
            }
            "subagent.found" => {
                let agent_id = frame
                    .get("agentId")
                    .or_else(|| frame.get("agent_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("sub-unknown")
                    .to_string();
                vec![ProviderAdapterEvent::SubagentUpdated {
                    driver: CLAUDE_DRIVER.to_string(),
                    subagent_id: agent_id,
                    provider_thread_id: self.session_id.clone(),
                    native_thread_id: frame
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    tool_call_id: frame
                        .get("toolUseId")
                        .or_else(|| frame.get("tool_use_id"))
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    status: "running".to_string(),
                    prompt: None,
                    result: Some(frame.clone()),
                }]
            }
            "command_lifecycle" => vec![ProviderAdapterEvent::TurnItemUpdated {
                driver: CLAUDE_DRIVER.to_string(),
                item_id: frame
                    .get("id")
                    .or_else(|| frame.get("tool_use_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("cmd")
                    .to_string(),
                item_type: "command_execution".to_string(),
                status: frame
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("running")
                    .to_string(),
                provider_turn_id: Some(self.active_turn_id.clone()),
                text: None,
                detail: Some(frame.clone()),
            }],
            "result" => self.handle_result(frame),
            other => {
                self.warnings.record_unknown(
                    CLAUDE_DRIVER,
                    other,
                    "Unknown Claude frame type",
                    frame.clone(),
                );
                vec![ProviderAdapterEvent::UnknownMessage {
                    driver: CLAUDE_DRIVER.to_string(),
                    kind: other.to_string(),
                    payload: frame.clone(),
                }]
            }
        }
    }

    fn handle_system(&mut self, frame: &Value) -> Vec<ProviderAdapterEvent> {
        let subtype = frame.get("subtype").and_then(Value::as_str).unwrap_or("");
        match subtype {
            "init" => vec![ProviderAdapterEvent::ProviderThreadUpdated {
                driver: CLAUDE_DRIVER.to_string(),
                provider_thread_id: self.session_id.clone(),
                title: None,
                status: Some("ready".to_string()),
                pending_background_work: Some(!self.active_tasks.is_empty()),
            }],
            "hook_started" | "hook_response" | "commands_changed" | "thinking_tokens"
            | "status" => Vec::new(),
            "api_retry" => vec![ProviderAdapterEvent::TurnItemUpdated {
                driver: CLAUDE_DRIVER.to_string(),
                item_id: frame
                    .get("uuid")
                    .and_then(Value::as_str)
                    .unwrap_or("api-retry")
                    .to_string(),
                item_type: "provider_retry".to_string(),
                status: "running".to_string(),
                provider_turn_id: Some(self.active_turn_id.clone()),
                text: frame
                    .get("error")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                detail: Some(frame.clone()),
            }],
            "compact_boundary" => vec![ProviderAdapterEvent::TurnItemUpdated {
                driver: CLAUDE_DRIVER.to_string(),
                item_id: frame
                    .get("uuid")
                    .and_then(Value::as_str)
                    .unwrap_or("compact")
                    .to_string(),
                item_type: "compaction".to_string(),
                status: "completed".to_string(),
                provider_turn_id: Some(self.active_turn_id.clone()),
                text: None,
                detail: frame.get("compact_metadata").cloned(),
            }],
            "background_tasks_changed" => {
                self.active_tasks.clear();
                if let Some(tasks) = frame.get("tasks").and_then(Value::as_array) {
                    for t in tasks {
                        if let Some(id) = t.get("task_id").and_then(Value::as_str) {
                            self.active_tasks.insert(id.to_string());
                        }
                    }
                }
                vec![ProviderAdapterEvent::BackgroundWorkUpdated {
                    driver: CLAUDE_DRIVER.to_string(),
                    provider_turn_id: self.active_turn_id.clone(),
                    task_id: None,
                    pending: !self.active_tasks.is_empty(),
                    detail: frame.get("tasks").cloned(),
                }]
            }
            "task_started" => {
                let task_id = frame
                    .get("task_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let task_type = frame.get("task_type").and_then(Value::as_str).unwrap_or("");
                if !task_id.is_empty() {
                    self.active_tasks.insert(task_id.clone());
                }
                let mut out = vec![ProviderAdapterEvent::BackgroundWorkUpdated {
                    driver: CLAUDE_DRIVER.to_string(),
                    provider_turn_id: self.active_turn_id.clone(),
                    task_id: (!task_id.is_empty()).then_some(task_id.clone()),
                    pending: true,
                    detail: Some(frame.clone()),
                }];
                if task_type == "local_agent" && !task_id.is_empty() {
                    self.subagent_tasks.insert(task_id.clone());
                    out.push(ProviderAdapterEvent::SubagentUpdated {
                        driver: CLAUDE_DRIVER.to_string(),
                        subagent_id: task_id,
                        provider_thread_id: self.session_id.clone(),
                        native_thread_id: None,
                        tool_call_id: frame
                            .get("tool_use_id")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned),
                        status: "running".to_string(),
                        prompt: frame
                            .get("prompt")
                            .or_else(|| frame.get("description"))
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned),
                        result: None,
                    });
                }
                out
            }
            "task_progress" => vec![ProviderAdapterEvent::BackgroundWorkUpdated {
                driver: CLAUDE_DRIVER.to_string(),
                provider_turn_id: self.active_turn_id.clone(),
                task_id: frame
                    .get("task_id")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                pending: true,
                detail: Some(frame.clone()),
            }],
            "task_updated" => {
                let task_id = frame
                    .get("task_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let done = frame
                    .get("patch")
                    .and_then(|p| p.get("status"))
                    .and_then(Value::as_str)
                    .is_some_and(|s| matches!(s, "completed" | "failed" | "stopped" | "cancelled"));
                if done {
                    self.active_tasks.remove(&task_id);
                }
                vec![ProviderAdapterEvent::BackgroundWorkUpdated {
                    driver: CLAUDE_DRIVER.to_string(),
                    provider_turn_id: self.active_turn_id.clone(),
                    task_id: (!task_id.is_empty()).then_some(task_id),
                    pending: !self.active_tasks.is_empty(),
                    detail: Some(frame.clone()),
                }]
            }
            "task_notification" => {
                let task_id = frame
                    .get("task_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                self.active_tasks.remove(&task_id);
                let mut out = vec![ProviderAdapterEvent::BackgroundWorkUpdated {
                    driver: CLAUDE_DRIVER.to_string(),
                    provider_turn_id: self.active_turn_id.clone(),
                    task_id: (!task_id.is_empty()).then_some(task_id.clone()),
                    pending: !self.active_tasks.is_empty(),
                    detail: Some(frame.clone()),
                }];
                if self.subagent_tasks.remove(&task_id) {
                    let status = frame
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("completed")
                        .to_string();
                    out.push(ProviderAdapterEvent::SubagentUpdated {
                        driver: CLAUDE_DRIVER.to_string(),
                        subagent_id: task_id,
                        provider_thread_id: self.session_id.clone(),
                        native_thread_id: None,
                        tool_call_id: frame
                            .get("tool_use_id")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned),
                        status,
                        prompt: None,
                        result: frame.get("summary").cloned(),
                    });
                }
                out
            }
            other => {
                let kind = format!("system:{other}");
                self.warnings.record_unknown(
                    CLAUDE_DRIVER,
                    &kind,
                    "Unknown Claude system subtype",
                    frame.clone(),
                );
                vec![ProviderAdapterEvent::UnknownMessage {
                    driver: CLAUDE_DRIVER.to_string(),
                    kind,
                    payload: frame.clone(),
                }]
            }
        }
    }

    fn handle_assistant(&mut self, frame: &Value) -> Vec<ProviderAdapterEvent> {
        let message = frame.get("message").unwrap_or(&Value::Null);
        let msg_id = frame
            .get("uuid")
            .or_else(|| message.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("assistant-msg")
            .to_string();
        let Some(content) = message.get("content").and_then(Value::as_array) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (idx, block) in content.iter().enumerate() {
            let btype = block.get("type").and_then(Value::as_str).unwrap_or("");
            match btype {
                "text" => {
                    let text = block
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    out.push(ProviderAdapterEvent::MessageUpdated {
                        driver: CLAUDE_DRIVER.to_string(),
                        message_id: format!("{msg_id}:{idx}"),
                        role: "assistant".to_string(),
                        text: text.clone(),
                        streaming: false,
                        provider_turn_id: Some(self.active_turn_id.clone()),
                    });
                    out.push(ProviderAdapterEvent::TurnItemUpdated {
                        driver: CLAUDE_DRIVER.to_string(),
                        item_id: format!("{msg_id}:{idx}"),
                        item_type: "assistant_message".to_string(),
                        status: "completed".to_string(),
                        provider_turn_id: Some(self.active_turn_id.clone()),
                        text: Some(text),
                        detail: None,
                    });
                }
                "thinking" => {
                    let text = block
                        .get("thinking")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned);
                    out.push(ProviderAdapterEvent::TurnItemUpdated {
                        driver: CLAUDE_DRIVER.to_string(),
                        item_id: format!("{msg_id}:think:{idx}"),
                        item_type: "reasoning".to_string(),
                        status: "completed".to_string(),
                        provider_turn_id: Some(self.active_turn_id.clone()),
                        text,
                        detail: None,
                    });
                }
                "tool_use" => {
                    let tool_id = block
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("tool")
                        .to_string();
                    let name = block.get("name").and_then(Value::as_str).unwrap_or("");
                    if name == "SendUserMessage"
                        && frame["parent_tool_use_id"].is_null()
                        && let Some(msg) = block
                            .get("input")
                            .and_then(|input| input.get("message"))
                            .and_then(Value::as_str)
                            .filter(|msg| !msg.trim().is_empty())
                    {
                        self.pending_send_user_messages
                            .insert(tool_id.clone(), msg.to_string());
                    }
                    out.push(ProviderAdapterEvent::TurnItemUpdated {
                        driver: CLAUDE_DRIVER.to_string(),
                        item_id: tool_id,
                        item_type: if name == "Agent" || name == "Task" {
                            "subagent_launch".to_string()
                        } else if name == "WebSearch" {
                            "web_search".to_string()
                        } else {
                            "tool_call".to_string()
                        },
                        status: "running".to_string(),
                        provider_turn_id: Some(self.active_turn_id.clone()),
                        text: Some(name.to_string()),
                        detail: Some(block.clone()),
                    });
                }
                other => {
                    let kind = format!("assistant_block:{other}");
                    self.warnings.record_unknown(
                        CLAUDE_DRIVER,
                        &kind,
                        "Unknown Claude assistant content block",
                        block.clone(),
                    );
                    out.push(ProviderAdapterEvent::UnknownMessage {
                        driver: CLAUDE_DRIVER.to_string(),
                        kind,
                        payload: block.clone(),
                    });
                }
            }
        }
        out
    }

    fn handle_user(&mut self, frame: &Value) -> Vec<ProviderAdapterEvent> {
        let message = frame.get("message").unwrap_or(&Value::Null);
        let msg_id = frame
            .get("uuid")
            .and_then(Value::as_str)
            .unwrap_or("user-msg")
            .to_string();
        let Some(content) = message.get("content") else {
            return Vec::new();
        };
        if let Some(text) = content.as_str() {
            return vec![ProviderAdapterEvent::MessageUpdated {
                driver: CLAUDE_DRIVER.to_string(),
                message_id: msg_id,
                role: "user".to_string(),
                text: text.to_string(),
                streaming: false,
                provider_turn_id: Some(self.active_turn_id.clone()),
            }];
        }
        let Some(blocks) = content.as_array() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (idx, block) in blocks.iter().enumerate() {
            match block.get("type").and_then(Value::as_str).unwrap_or("") {
                "text" => {
                    let text = block
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    out.push(ProviderAdapterEvent::MessageUpdated {
                        driver: CLAUDE_DRIVER.to_string(),
                        message_id: format!("{msg_id}:{idx}"),
                        role: "user".to_string(),
                        text,
                        streaming: false,
                        provider_turn_id: Some(self.active_turn_id.clone()),
                    });
                }
                "tool_result" => {
                    let tool_id = block
                        .get("tool_use_id")
                        .and_then(Value::as_str)
                        .unwrap_or("tool")
                        .to_string();
                    let is_err = block
                        .get("is_error")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    out.push(ProviderAdapterEvent::TurnItemUpdated {
                        driver: CLAUDE_DRIVER.to_string(),
                        item_id: tool_id.clone(),
                        item_type: "tool_call".to_string(),
                        status: if is_err { "failed" } else { "completed" }.to_string(),
                        provider_turn_id: Some(self.active_turn_id.clone()),
                        text: None,
                        detail: Some(block.clone()),
                    });
                    if let Some(sent) = self.pending_send_user_messages.remove(&tool_id) {
                        let non_exec = frame["tool_result_meta"]
                            .as_array()
                            .and_then(|meta| meta.iter().find(|entry| entry["id"] == tool_id))
                            .and_then(|entry| entry.get("non_execution_kind"))
                            .and_then(Value::as_str);
                        if !is_err && non_exec.is_none() && frame["parent_tool_use_id"].is_null() {
                            out.push(ProviderAdapterEvent::MessageUpdated {
                                driver: CLAUDE_DRIVER.to_string(),
                                message_id: format!("{tool_id}:message"),
                                role: "assistant".to_string(),
                                text: sent,
                                streaming: false,
                                provider_turn_id: Some(self.active_turn_id.clone()),
                            });
                        }
                    }
                }
                other => {
                    let kind = format!("user_block:{other}");
                    self.warnings.record_unknown(
                        CLAUDE_DRIVER,
                        &kind,
                        "Unknown Claude user content block",
                        block.clone(),
                    );
                    out.push(ProviderAdapterEvent::UnknownMessage {
                        driver: CLAUDE_DRIVER.to_string(),
                        kind,
                        payload: block.clone(),
                    });
                }
            }
        }
        out
    }

    fn handle_stream_event(&mut self, frame: &Value) -> Vec<ProviderAdapterEvent> {
        let ev = frame.get("event").unwrap_or(&Value::Null);
        let ev_type = ev.get("type").and_then(Value::as_str).unwrap_or("");
        if ev_type == "content_block_delta"
            && let Some(delta) = ev.get("delta")
            && delta.get("type").and_then(Value::as_str) == Some("text_delta")
            && let Some(text) = delta.get("text").and_then(Value::as_str)
        {
            return vec![ProviderAdapterEvent::MessageUpdated {
                driver: CLAUDE_DRIVER.to_string(),
                message_id: format!("{}-stream", self.active_turn_id),
                role: "assistant".to_string(),
                text: text.to_string(),
                streaming: true,
                provider_turn_id: Some(self.active_turn_id.clone()),
            }];
        }
        Vec::new()
    }

    fn handle_result(&mut self, frame: &Value) -> Vec<ProviderAdapterEvent> {
        let subtype = frame
            .get("subtype")
            .and_then(Value::as_str)
            .unwrap_or("success");
        let is_error = frame
            .get("is_error")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || subtype != "success";
        let status = if is_error {
            TurnTerminalStatus::Failed
        } else {
            TurnTerminalStatus::Completed
        };
        let finished_turn = std::mem::take(&mut self.active_turn_id);
        vec![ProviderAdapterEvent::TurnTerminal {
            driver: CLAUDE_DRIVER.to_string(),
            provider_thread_id: self.session_id.clone(),
            provider_turn_id: finished_turn,
            status,
            error: is_error.then(|| {
                frame
                    .get("result")
                    .cloned()
                    .unwrap_or_else(|| frame.clone())
            }),
            token_usage: frame.get("usage").cloned(),
            thread_reusable: !is_error,
        }]
    }
}
