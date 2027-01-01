//! Pure OpenCode 2 SSE event translator matching `packages/provider-opencode/src/server/v2/adapter.ts`.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};

use super::{
    errors::make_execution_failure,
    extras::{NativeGoal, ToolResults, extract_code_mode_calls, strip_sent_text},
    http::SseStreamEvent,
    jobs::started_image,
    shells::{left_running, shell_row},
    subagents::{
        BackgroundTracker, SubagentCallState, subagent_child_thread_id, subagent_output,
        subagent_provider_thread_id,
    },
    tool_items::{
        build_tool_turn_item, open_code_command_failed, open_code_permission_request_kind,
    },
};
use crate::ids;

const DRIVER: &str = "opencode";

pub fn opencode2_capabilities() -> Value {
    json!({
        "sessions": {
            "supportsMultipleProviderThreadsPerSession": true,
            "supportsModelSwitchInSession": true,
            "supportsProviderSwitchingViaHandoff": true,
            "supportsRuntimeModeSwitchInSession": true,
            "pendingRequestsSurviveRestart": false
        },
        "threads": {
            "canCreateEmptyThread": true,
            "canReadThreadSnapshot": true,
            "canRollbackThread": true,
            "canForkThread": true,
            "canForkFromTurn": true,
            "canForkFromSubagentThread": false,
            "exposesNativeThreadId": true
        },
        "turns": {
            "exposesNativeTurnId": false,
            "emitsTurnStarted": true,
            "emitsTurnCompleted": true,
            "supportsInterrupt": true,
            "supportsNativeResume": true,
            "supportsActiveSteering": true,
            "supportsSteeringByInterruptRestart": true,
            "supportsQueuedMessages": true,
            "terminalStatusQuality": "strong",
            "supportsNativeGoals": false
        },
        "streaming": {
            "streamsAssistantText": true,
            "streamsReasoning": true,
            "streamsToolOutput": false,
            "streamsPlanText": false,
            "emitsMessageCompleted": true
        },
        "tools": {
            "exposesToolItemIds": true,
            "emitsToolStarted": true,
            "emitsToolCompleted": true,
            "emitsToolOutput": true,
            "supportsMcpTools": false,
            "supportsDynamicToolCallbacks": false,
            "supportsBackgroundWait": true
        },
        "approvals": {
            "supportsCommandApproval": true,
            "supportsFileReadApproval": true,
            "supportsFileChangeApproval": true,
            "supportsApplyPatchApproval": true,
            "approvalsHaveNativeRequestIds": true,
            "approvalCallbacksAreLiveOnly": true,
            "approvalsCanOriginateFromSubagents": true
        },
        "planning": {
            "emitsPlanUpdated": true,
            "emitsTodoList": true,
            "emitsProposedPlan": false,
            "supportsStructuredQuestions": true,
            "planDeltasHaveItemIds": false
        },
        "subagents": {
            "supportsSubagents": true,
            "exposesSubagentThreadIds": true,
            "emitsSubagentLifecycle": true,
            "canWaitForSubagents": true,
            "canCloseSubagents": false,
            "canForkSubagentThread": false
        },
        "context": {
            "acceptsSystemContext": false,
            "acceptsDeveloperContext": false,
            "acceptsSyntheticUserContext": true,
            "canGenerateSummaries": false,
            "canConsumeHandoffSummaries": true,
            "supportsDeltaHandoff": true,
            "supportsFullThreadHandoff": true,
            "maxRecommendedHandoffChars": null
        },
        "checkpointing": {
            "appCanCheckpointFilesystem": true,
            "supportsNestedCheckpointScopes": true,
            "providerCanRollbackConversation": true,
            "providerRollbackReturnsSnapshot": true,
            "providerCanReadConversationSnapshot": true
        },
        "identity": {
            "nativeThreadIds": "strong",
            "nativeTurnIds": "weak",
            "nativeItemIds": "strong",
            "nativeRequestIds": "strong"
        },
        "runtimePolicy": {
            "enforcement": "native"
        }
    })
}

fn native_ref(native_id: &str) -> Value {
    json!({
        "driver": DRIVER,
        "nativeId": native_id,
        "strength": "strong"
    })
}

fn native_turn_ref(native_id: &str) -> Value {
    json!({
        "driver": DRIVER,
        "nativeId": native_id,
        "strength": "weak"
    })
}

#[derive(Debug, Clone)]
pub struct OpenBlock {
    pub native_id: String,
    pub assistant_message_id: String,
    pub ordinal: u64,
    pub kind: &'static str,
    pub started_at: String,
    pub text: String,
    /// Who the block's node was last published for; a new call to a running child changes it.
    pub published_for: Option<String>,
}

#[derive(Debug, Clone)]
pub struct OpenTool {
    pub id: String,
    pub name: String,
    pub input: Value,
    pub started_at: String,
    pub ordinal: u64,
    /// True only once OpenCode announces the shell/job exists, so backgrounding works.
    pub can_background: bool,
}

#[derive(Debug, Clone, Default)]
pub struct TurnUsage {
    pub input: u64,
    pub cached: u64,
    pub cache_write: u64,
    pub output: u64,
    pub reasoning: u64,
    pub started_steps: u64,
    pub steps: u64,
    pub missed_events: bool,
    pub models: HashSet<String>,
    pub last_step: Option<Value>,
}

#[derive(Debug, Clone)]
pub struct PendingNativeRequest {
    pub request_id: String,
    pub native_id: String,
    pub session_id: String,
    pub kind: PendingRequestKind,
    pub thread_id: String,
    pub node_id: String,
    pub item_id: String,
    pub provider_thread_id: String,
    pub provider_turn_id: String,
    pub answering: bool,
}

#[derive(Debug, Clone)]
pub enum PendingRequestKind {
    Permission {
        action: String,
        resources: Vec<String>,
        save: Vec<String>,
    },
    Form {
        form: Value,
    },
}

#[derive(Debug, Clone)]
pub struct ActiveTurnState {
    pub thread_id: String,
    pub run_id: Option<String>,
    pub run_ordinal: u64,
    pub provider_turn_ordinal: u64,
    pub run_attempt_id: Option<String>,
    pub root_node_id: String,
    pub provider_thread_id: String,
    pub provider_turn_id: String,
    pub native_turn_id: String,
    /// The first message delivered into the turn, where its history begins
    /// when that is not its own prompt.
    pub history_start: Option<String>,
    pub awaiting_first_message: bool,
    pub started_at: String,
    pub texts: HashMap<String, OpenBlock>,
    pub tools: HashMap<String, OpenTool>,
    pub ordinals: HashMap<String, u64>,
    pub next_ordinal: u64,
    pub usage: TurnUsage,
    pub context_window: Option<u64>,
    pub interrupted: bool,
    pub stop_requests: u64,
    pub used_subagents: bool,
    pub compaction_native_id: Option<String>,
    pub compaction_started_at: Option<String>,
    pub compactions: u64,
    pub background: BackgroundTracker,
    pub goal: Option<NativeGoal>,
    pub mcp_server_name: Option<String>,
    pub tool_results: ToolResults,
    /// The provider's retries under way, until it writes again.
    pub retry: Option<Retry>,
    pub retry_windows: u64,
    /// Shells this turn's calls left running, until the tree takes them.
    pub started_shells: Vec<(String, OpenTool)>,
    /// Likewise images being generated (job, path, model) and Code Mode
    /// scripts left running.
    pub started_images: Vec<(String, String, String, OpenTool)>,
    pub started_scripts: Vec<String>,
    /// The app thread Ocean's tools ran for: a subagent's is its root's.
    pub owner_thread_id: String,
    pub provider_session_id: String,
    pub pending_steers: HashMap<String, String>,
    pub steer_message_queue: Vec<String>,
    /// Steers whose prompt request OpenCode accepted; others may still be rejected.
    pub accepted_steers: HashSet<String>,
    pub known_answering_requests: HashSet<String>,
    pub is_command: bool,
    pub execution_started: bool,
    /// For a command, the newest message before it, if there was one.
    pub before: Option<Option<String>>,
    pub tool_scope: String,
    pub is_subagent: bool,
    pub instance_id: String,
}

impl ActiveTurnState {
    pub fn new(
        thread_id: String,
        run_id: Option<String>,
        root_node_id: String,
        provider_thread_id: String,
        provider_turn_id: String,
        started_at: String,
        context_window: Option<u64>,
    ) -> Self {
        let run_ordinal = 1;
        Self {
            thread_id,
            run_id,
            run_ordinal,
            provider_turn_ordinal: run_ordinal,
            run_attempt_id: None,
            root_node_id,
            provider_thread_id,
            native_turn_id: provider_turn_id.clone(),
            history_start: None,
            awaiting_first_message: false,
            provider_turn_id,
            started_at,
            texts: HashMap::new(),
            tools: HashMap::new(),
            ordinals: HashMap::new(),
            next_ordinal: run_ordinal * 100 + 1,
            usage: TurnUsage::default(),
            context_window,
            interrupted: false,
            stop_requests: 0,
            used_subagents: false,
            compaction_native_id: None,
            compaction_started_at: None,
            compactions: 0,
            background: BackgroundTracker::default(),
            goal: None,
            mcp_server_name: None,
            tool_results: ToolResults::default(),
            retry: None,
            retry_windows: 0,
            started_shells: Vec::new(),
            started_images: Vec::new(),
            started_scripts: Vec::new(),
            owner_thread_id: String::new(),
            provider_session_id: String::new(),
            pending_steers: HashMap::new(),
            steer_message_queue: Vec::new(),
            accepted_steers: HashSet::new(),
            known_answering_requests: HashSet::new(),
            is_command: false,
            execution_started: false,
            before: None,
            tool_scope: String::new(),
            is_subagent: false,
            instance_id: DRIVER.to_string(),
        }
    }

    pub fn with_turn_meta(
        mut self,
        run_ordinal: u64,
        run_attempt_id: Option<String>,
        native_turn_id: String,
    ) -> Self {
        self.run_ordinal = run_ordinal;
        self.provider_turn_ordinal = run_ordinal;
        self.run_attempt_id = run_attempt_id;
        self.native_turn_id = native_turn_id;
        self.next_ordinal = run_ordinal * 100 + 1;
        self
    }

    pub fn ordinal_of(&mut self, native_id: &str) -> u64 {
        if let Some(&ord) = self.ordinals.get(native_id) {
            return ord;
        }
        let ord = self.next_ordinal;
        self.next_ordinal += 1;
        self.ordinals.insert(native_id.to_string(), ord);
        ord
    }
}

pub fn provider_turn_json(
    turn: &ActiveTurnState,
    status: &str,
    completed_at: Option<&str>,
    now: &str,
) -> Value {
    let mut pt = json!({
        "id": turn.provider_turn_id,
        "providerThreadId": turn.provider_thread_id,
        "nodeId": turn.root_node_id,
        "runAttemptId": turn.run_attempt_id,
        "nativeTurnRef": native_turn_ref(
            turn.history_start.as_deref().unwrap_or(&turn.native_turn_id),
        ),
        "ordinal": turn.provider_turn_ordinal,
        "status": status,
        "startedAt": turn.started_at,
        "completedAt": completed_at,
    });
    if status != "running" {
        pt["turnTokenUsage"] = turn_token_usage(turn, status);
    }
    if let Some(last) = &turn.usage.last_step {
        pt["tokenUsage"] = step_token_usage(last, turn.context_window, now);
    }
    pt
}

pub fn turn_token_usage(turn: &ActiveTurnState, status: &str) -> Value {
    let complete = status == "completed"
        && !turn.usage.missed_events
        && turn.usage.steps >= turn.usage.started_steps;
    let include_models = turn.usage.steps > 0
        && !turn.usage.models.is_empty()
        && !turn.usage.missed_events
        && turn.usage.steps <= turn.usage.started_steps;
    let mut obj = if turn.usage.steps == 0 {
        json!({
            "usageScope": "main_agent",
            "usageStatus": "unavailable",
            "hasSubagents": turn.used_subagents,
        })
    } else {
        json!({
            "usageScope": "main_agent",
            "usageStatus": if complete { "complete" } else { "partial" },
            "inputTokens": turn.usage.input,
            "cachedInputTokens": turn.usage.cached,
            "cacheCreationTokens": turn.usage.cache_write,
            "outputTokens": turn.usage.output,
            "reasoningTokens": turn.usage.reasoning,
            "hasSubagents": turn.used_subagents,
        })
    };
    if include_models {
        let mut models: Vec<String> = turn.usage.models.iter().cloned().collect();
        models.sort();
        obj["models"] = json!(models);
    }
    obj
}

pub fn step_token_usage(tokens: &Value, max_tokens: Option<u64>, updated_at: &str) -> Value {
    let input = tokens.get("input").and_then(Value::as_u64).unwrap_or(0);
    let output = tokens.get("output").and_then(Value::as_u64).unwrap_or(0);
    let reasoning = tokens.get("reasoning").and_then(Value::as_u64).unwrap_or(0);
    let cache_read = tokens
        .get("cache")
        .and_then(|c| c.get("read"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_write = tokens
        .get("cache")
        .and_then(|c| c.get("write"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let total_input = input + cache_read + cache_write;
    json!({
        "usedTokens": total_input + output,
        "maxTokens": max_tokens,
        "inputTokens": total_input,
        "cachedInputTokens": cache_read,
        "outputTokens": output,
        "reasoningOutputTokens": reasoning,
        "updatedAt": updated_at,
    })
}

fn text_of_content(content: Option<&Value>) -> Option<String> {
    let arr = content?.as_array()?;
    let parts: Vec<&str> = arr
        .iter()
        .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(""))
    }
}

/// Converts OpenCode 2's `form.created` fields into Ocean user-input questions.
pub fn form_questions(form: &Value) -> Result<Vec<Value>, String> {
    let fields = form
        .get("fields")
        .and_then(Value::as_array)
        .ok_or_else(|| "a form without fields".to_string())?;
    let mut questions = Vec::new();
    for field in fields {
        let Some(key) = field.get("key").and_then(Value::as_str) else {
            return Err("a form field without a key".into());
        };
        let header = field.get("title").and_then(Value::as_str).unwrap_or(key);
        let question = field
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or(header);
        let field_type = field
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("string");
        if !matches!(field_type, "string" | "multiselect" | "select") {
            return Err(format!("a {field_type} form field"));
        }
        let multi = field_type == "multiselect"
            || field.get("multiple").and_then(Value::as_bool) == Some(true);
        let custom = field
            .get("custom")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let options: Vec<Value> = field
            .get("options")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|opt| {
                        let val = opt.get("value").and_then(Value::as_str)?;
                        let label = opt.get("label").and_then(Value::as_str).unwrap_or(val);
                        let desc = opt
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or(label);
                        Some(json!({
                            "value": val,
                            "label": label,
                            "description": desc,
                        }))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let q = json!({
            "id": key,
            "header": header,
            "question": question,
            "options": options,
            "multiSelect": multi,
            "allowCustomAnswer": custom,
        });
        questions.push(q);
    }
    Ok(questions)
}

/// Formats Ocean answers into the shape OpenCode 2's `POST /api/session/{id}/form/{formID}/reply` expects.
pub fn form_answer(form: &Value, answers: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    let fields = form
        .get("fields")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    for field in fields {
        let Some(key) = field.get("key").and_then(Value::as_str) else {
            continue;
        };
        let Some(answer) = answers.get(key) else {
            continue;
        };
        let field_type = field
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("string");
        let multi = field_type == "multiselect"
            || field.get("multiple").and_then(Value::as_bool) == Some(true);
        if multi {
            let arr = match answer {
                Value::Array(a) => a.clone(),
                Value::String(s) => vec![json!(s)],
                _ => Vec::new(),
            };
            out.insert(key.to_string(), Value::Array(arr));
        } else {
            let s = match answer {
                Value::String(s) => s.clone(),
                Value::Array(a) if a.len() == 1 => a[0].as_str().unwrap_or_default().to_string(),
                other => other.to_string(),
            };
            out.insert(key.to_string(), json!(s));
        }
    }
    out
}

fn emit_block(
    turn: &mut ActiveTurnState,
    block: &mut OpenBlock,
    completed: bool,
    had_text: bool,
    now: &str,
) -> Vec<Value> {
    if block.text.is_empty() {
        return Vec::new();
    }
    let status = if completed { "completed" } else { "running" };
    let completed_at = if completed { json!(now) } else { Value::Null };
    let node_id = ids::node_from_item(DRIVER, &block.native_id);
    let item_id = ids::turn_item_from_item(DRIVER, &block.native_id);
    let ord = turn.ordinal_of(&block.native_id);
    let node_unchanged = block.kind == "reasoning"
        && !completed
        && had_text
        && block.published_for.as_deref() == Some(turn.provider_turn_id.as_str());
    let mut out = Vec::new();
    if !node_unchanged {
        block.published_for = Some(turn.provider_turn_id.clone());
        let node_kind = if block.kind == "text" {
            "assistant_message"
        } else {
            "reasoning"
        };
        out.push(json!({
            "type": "node.updated",
            "driver": DRIVER,
            "node": {
                "id": node_id,
                "threadId": turn.thread_id,
                "runId": turn.run_id,
                "parentNodeId": turn.root_node_id,
                "rootNodeId": turn.root_node_id,
                "kind": node_kind,
                "status": status,
                "countsForRun": false,
                "providerThreadId": turn.provider_thread_id,
                "providerTurnId": turn.provider_turn_id,
                "nativeItemRef": native_ref(&block.native_id),
                "runtimeRequestId": Value::Null,
                "checkpointScopeId": Value::Null,
                "startedAt": block.started_at,
                "completedAt": completed_at,
            },
        }));
    }
    if block.kind == "reasoning" {
        out.push(json!({
            "type": "turn_item.updated",
            "driver": DRIVER,
            "turnItem": {
                "id": item_id,
                "threadId": turn.thread_id,
                "runId": turn.run_id,
                "nodeId": node_id,
                "providerThreadId": turn.provider_thread_id,
                "providerTurnId": turn.provider_turn_id,
                "nativeItemRef": native_ref(&block.native_id),
                "parentItemId": Value::Null,
                "ordinal": ord,
                "title": Value::Null,
                "type": "reasoning",
                "text": block.text,
                "streaming": !completed,
                "status": status,
                "startedAt": block.started_at,
                "completedAt": completed_at,
                "updatedAt": now,
            },
        }));
    } else {
        let message_id = ids::message_from_item(DRIVER, &block.native_id);
        out.push(json!({
            "type": "message.updated",
            "driver": DRIVER,
            "message": {
                "id": message_id,
                "threadId": turn.thread_id,
                "runId": turn.run_id,
                "nodeId": node_id,
                "role": "assistant",
                "text": block.text,
                "attachments": [],
                "streaming": !completed,
                "createdBy": "agent",
                "creationSource": "provider",
                "createdAt": block.started_at,
                "updatedAt": now,
            },
        }));
        out.push(json!({
            "type": "turn_item.updated",
            "driver": DRIVER,
            "turnItem": {
                "id": item_id,
                "threadId": turn.thread_id,
                "runId": turn.run_id,
                "nodeId": node_id,
                "providerThreadId": turn.provider_thread_id,
                "providerTurnId": turn.provider_turn_id,
                "nativeItemRef": native_ref(&block.native_id),
                "parentItemId": Value::Null,
                "ordinal": ord,
                "title": Value::Null,
                "type": "assistant_message",
                "messageId": message_id,
                "text": block.text,
                "streaming": !completed,
                "status": status,
                "startedAt": block.started_at,
                "completedAt": completed_at,
                "updatedAt": now,
            },
        }));
    }
    out
}

pub fn emit_subagent_triple(
    turn: &ActiveTurnState,
    call: &SubagentCallState,
    result: Option<&str>,
    now: &str,
) -> Vec<Value> {
    let node_id = ids::node_from_item(DRIVER, &call.native_id);
    let item_id = ids::turn_item_from_item(DRIVER, &call.native_id);
    let active = matches!(call.status.as_str(), "pending" | "running");
    let completed_at = if active { Value::Null } else { json!(now) };
    let child_provider_thread_id = call
        .child_session_id
        .as_deref()
        .map(|sid| subagent_provider_thread_id(&turn.instance_id, sid));
    let child_thread_id = call
        .child_session_id
        .as_deref()
        .map(|sid| subagent_child_thread_id(&turn.instance_id, sid));
    let node_provider_thread_id = child_provider_thread_id
        .as_deref()
        .unwrap_or(&turn.provider_thread_id);
    vec![
        json!({
            "type": "node.updated",
            "driver": DRIVER,
            "node": {
                "id": node_id,
                "threadId": turn.thread_id,
                "runId": turn.run_id,
                "parentNodeId": turn.root_node_id,
                "rootNodeId": turn.root_node_id,
                "kind": "subagent",
                "status": call.status,
                "countsForRun": false,
                "providerThreadId": node_provider_thread_id,
                "providerTurnId": turn.provider_turn_id,
                "nativeItemRef": native_ref(&call.native_id),
                "runtimeRequestId": Value::Null,
                "checkpointScopeId": Value::Null,
                "startedAt": call.started_at,
                "completedAt": completed_at,
            },
        }),
        json!({
            "type": "subagent.updated",
            "driver": DRIVER,
            "subagent": {
                "id": node_id,
                "threadId": turn.thread_id,
                "runId": turn.run_id,
                "parentNodeId": turn.root_node_id,
                "origin": "provider_native",
                "createdBy": "agent",
                "driver": DRIVER,
                "providerInstanceId": DRIVER,
                "providerThreadId": child_provider_thread_id,
                "childThreadId": child_thread_id,
                "nativeTaskRef": native_ref(&call.native_id),
                "prompt": call.prompt,
                "title": call.title,
                "model": call.model,
                "status": call.status,
                "result": result,
                "startedAt": call.started_at,
                "completedAt": completed_at,
                "updatedAt": now,
            },
        }),
        json!({
            "type": "turn_item.updated",
            "driver": DRIVER,
            "turnItem": {
                "id": item_id,
                "threadId": turn.thread_id,
                "runId": turn.run_id,
                "nodeId": node_id,
                "providerThreadId": turn.provider_thread_id,
                "providerTurnId": turn.provider_turn_id,
                "nativeItemRef": native_ref(&call.native_id),
                "parentItemId": Value::Null,
                "ordinal": call.ordinal,
                "status": call.status,
                "title": call.title,
                "startedAt": call.started_at,
                "completedAt": completed_at,
                "updatedAt": now,
                "type": "subagent",
                "subagentId": node_id,
                "origin": "provider_native",
                "driver": DRIVER,
                "providerInstanceId": DRIVER,
                "childThreadId": child_thread_id,
                "prompt": call.prompt,
                "result": result,
            },
        }),
    ]
}

pub(crate) fn emit_tool(
    turn: &ActiveTurnState,
    tool: &OpenTool,
    status: &str,
    output: Option<&str>,
    metadata: Option<&Value>,
    now: &str,
) -> Vec<Value> {
    let settled = if status == "completed" && open_code_command_failed(&tool.name, metadata) {
        "failed"
    } else {
        status
    };
    let completed_at = if settled == "running" {
        Value::Null
    } else {
        json!(now)
    };
    let node_id = ids::node_from_item(DRIVER, &tool.id);
    let item_id = ids::turn_item_from_item(DRIVER, &tool.id);
    let base = json!({
        "id": item_id,
        "threadId": turn.thread_id,
        "runId": turn.run_id,
        "nodeId": node_id,
        "providerThreadId": turn.provider_thread_id,
        "providerTurnId": turn.provider_turn_id,
        "nativeItemRef": native_ref(&tool.id),
        "parentItemId": Value::Null,
        "ordinal": tool.ordinal,
        "title": Value::Null,
        "status": settled,
        "startedAt": tool.started_at,
        "completedAt": completed_at,
        "updatedAt": now,
    });
    let item = build_tool_turn_item(base, &tool.name, &tool.input, output, metadata);
    let node_kind = if tool.name == "subagent" {
        "subagent"
    } else {
        "tool_call"
    };
    vec![
        json!({
            "type": "node.updated",
            "driver": DRIVER,
            "node": {
                "id": node_id,
                "threadId": turn.thread_id,
                "runId": turn.run_id,
                "parentNodeId": turn.root_node_id,
                "rootNodeId": turn.root_node_id,
                "kind": node_kind,
                "status": settled,
                "countsForRun": false,
                "providerThreadId": turn.provider_thread_id,
                "providerTurnId": turn.provider_turn_id,
                "nativeItemRef": native_ref(&tool.id),
                "runtimeRequestId": Value::Null,
                "checkpointScopeId": Value::Null,
                "startedAt": tool.started_at,
                "completedAt": completed_at,
            },
        }),
        json!({
            "type": "turn_item.updated",
            "driver": DRIVER,
            "turnItem": item,
        }),
    ]
}

/// The items of the pages and messages a Code Mode script made, to follow the
/// script's own, and that script's output without what they show.
fn recover_code_mode(
    turn: &mut ActiveTurnState,
    tool: &OpenTool,
    output: Option<String>,
    metadata: Option<&Value>,
    now: &str,
) -> (Vec<Value>, Option<String>) {
    let (Some(server), Some(metadata)) = (turn.mcp_server_name.clone(), metadata) else {
        return (Vec::new(), output);
    };
    let mut found: Vec<(usize, &str, Value, Value)> = Vec::new();
    let mut sent = Vec::new();
    for (index, input) in extract_code_mode_calls(metadata, &server, "send_to_user") {
        let result = turn
            .tool_results
            .take(&turn.owner_thread_id, "send_to_user", &input);
        if let Some(message) = result.as_ref().and_then(|r| r["sentMessage"].as_str()) {
            sent.push(message.to_string());
            found.push((
                index,
                "send_to_user",
                json!({ "message": message }),
                json!({ "sentMessage": message }),
            ));
        }
    }
    let output = match output.as_deref().and_then(|o| strip_sent_text(o, &sent, 0)) {
        Some(stripped) if !sent.is_empty() => stripped,
        _ => output,
    };
    for (index, input) in extract_code_mode_calls(metadata, &server, "html_render") {
        let result = turn
            .tool_results
            .take(&turn.owner_thread_id, "html_render", &input);
        let Some(page) = result.map(|mut r| r["htmlRender"].take()) else {
            continue;
        };
        // A script that returns the page already shows it in its own item.
        let shown = page["attachmentId"]
            .as_str()
            .is_none_or(|id| output.as_deref().is_some_and(|o| o.contains(id)));
        if !shown {
            found.push((
                index,
                "html_render",
                json!({ "title": page["title"], "height": page["height"] }),
                json!({ "htmlRender": page }),
            ));
        }
    }
    found.sort_by_key(|(index, ..)| *index);
    let mut events = Vec::new();
    for (index, name, input, result) in found {
        let id = format!("{}:{name}:{index}", tool.id);
        let item = OpenTool {
            ordinal: turn.ordinal_of(&id),
            id,
            name: format!("ocean.{name}"),
            input: input.clone(),
            started_at: tool.started_at.clone(),
            can_background: false,
        };
        let mut pair = emit_tool(turn, &item, "completed", None, None, now);
        if let Some(shown) = pair.get_mut(1).map(|event| &mut event["turnItem"]) {
            shown["type"] = json!("dynamic_tool");
            shown["toolName"] = json!(item.name);
            shown["input"] = input;
            shown["output"] = result;
        }
        events.extend(pair);
    }
    (events, output)
}

#[derive(Debug, Clone)]
pub struct Retry {
    /// Which run of retries this is, so a watcher knows its own.
    pub window: u64,
    pub failure: Value,
    attempt: Value,
    pub delay_ms: i64,
    /// Epoch milliseconds after which a retry without output fails the turn.
    pub deadline: Option<i64>,
    started_at: String,
}

/// The row of a turn's retries, if any are under way.
fn retry_row(
    turn: &mut ActiveTurnState,
    status: &str,
    failure: Option<&Value>,
    now: &str,
) -> Option<Value> {
    let retry = turn.retry.clone()?;
    let failure = failure.unwrap_or(&retry.failure);
    let title = match status {
        "running" => "Provider retry",
        "completed" => "Provider recovered",
        "failed" if failure["class"] == "usage_limit" => "Usage limit reached",
        "failed" => "Provider error",
        _ => "Provider retry stopped",
    };
    let key = format!("terminal-failure:{}", turn.provider_turn_id);
    let ordinal = turn.ordinal_of(&key);
    Some(json!({
        "type": "turn_item.updated",
        "driver": DRIVER,
        "turnItem": {
            "id": ids::turn_item_from_item(DRIVER, &key),
            "threadId": turn.thread_id,
            "runId": turn.run_id,
            "nodeId": turn.root_node_id,
            "providerThreadId": turn.provider_thread_id,
            "providerTurnId": turn.provider_turn_id,
            "nativeItemRef": Value::Null,
            "parentItemId": Value::Null,
            "ordinal": ordinal,
            "status": status,
            "title": title,
            "startedAt": retry.started_at,
            "completedAt": if status == "running" { Value::Null } else { json!(now) },
            "updatedAt": now,
            "type": "error",
            "failure": failure,
            "retry": retry.attempt,
        }
    }))
}

fn emit_compaction(
    turn: &mut ActiveTurnState,
    status: &str,
    summary: Option<&str>,
    now: &str,
) -> Vec<Value> {
    let Some(native_id) = turn.compaction_native_id.clone() else {
        return Vec::new();
    };
    let started_at = turn
        .compaction_started_at
        .clone()
        .unwrap_or_else(|| now.to_string());
    let completed_at = if status == "running" {
        Value::Null
    } else {
        json!(now)
    };
    let ord = turn.ordinal_of(&native_id);
    let title = match status {
        "running" => "Compacting context",
        "completed" => "Context compacted",
        "failed" => "Compaction failed",
        _ => "Compaction interrupted",
    };
    let mut item = json!({
        "id": ids::turn_item_from_item(DRIVER, &native_id),
        "threadId": turn.thread_id,
        "runId": turn.run_id,
        "nodeId": turn.root_node_id,
        "providerThreadId": turn.provider_thread_id,
        "providerTurnId": turn.provider_turn_id,
        "nativeItemRef": native_ref(&native_id),
        "parentItemId": Value::Null,
        "ordinal": ord,
        "status": status,
        "title": title,
        "type": "compaction",
        "driver": DRIVER,
        "startedAt": started_at,
        "completedAt": completed_at,
        "updatedAt": now,
    });
    if let Some(s) = summary.filter(|s| !s.is_empty()) {
        item["summary"] = json!(s);
    }
    if status == "completed" {
        turn.usage.last_step = None;
    }
    if status != "running" {
        turn.compaction_native_id = None;
        turn.compaction_started_at = None;
    }
    vec![json!({
        "type": "turn_item.updated",
        "driver": DRIVER,
        "turnItem": item,
    })]
}

/// Settles all open blocks, tools, and returns the terminal `provider_turn.updated` event.
pub fn settle_turn(
    turn: &mut ActiveTurnState,
    status: &str,
    failure: Option<Value>,
    now: &str,
) -> Vec<Value> {
    let mut out = Vec::new();
    out.extend(retry_row(turn, status, failure.as_ref(), now));
    turn.retry = None;
    let open_blocks: Vec<OpenBlock> = turn.texts.drain().map(|(_, b)| b).collect();
    for mut block in open_blocks {
        out.extend(emit_block(turn, &mut block, true, true, now));
    }
    let open_tools: Vec<OpenTool> = turn.tools.drain().map(|(_, t)| t).collect();
    for tool in open_tools {
        let final_status = if status == "completed" {
            "completed"
        } else {
            "interrupted"
        };
        out.extend(emit_tool(turn, &tool, final_status, None, None, now));
    }
    if turn.is_subagent {
        out.push(json!({
            "type": "node.updated",
            "driver": DRIVER,
            "node": {
                "id": turn.root_node_id,
                "threadId": turn.thread_id,
                "runId": Value::Null,
                "parentNodeId": Value::Null,
                "rootNodeId": turn.root_node_id,
                "kind": "root_turn",
                "status": status,
                "countsForRun": false,
                "providerThreadId": turn.provider_thread_id,
                "providerTurnId": turn.provider_turn_id,
                "nativeItemRef": native_turn_ref(&turn.native_turn_id),
                "runtimeRequestId": Value::Null,
                "checkpointScopeId": Value::Null,
                "startedAt": turn.started_at,
                "completedAt": now,
            },
        }));
    }
    let pt = provider_turn_json(turn, status, Some(now), now);
    out.push(json!({
        "type": "provider_turn.updated",
        "driver": DRIVER,
        "threadId": turn.thread_id,
        "providerTurn": pt,
    }));
    if !turn.is_subagent {
        out.push(json!({
            "type": "turn.terminal",
            "driver": DRIVER,
            "providerThreadId": turn.provider_thread_id,
            "providerTurnId": turn.provider_turn_id,
            "runOrdinal": turn.run_ordinal,
            "threadDisposition": "reusable",
            "status": status,
            "failure": failure,
        }));
    }
    out
}

/// Translates one decoded OpenCode 2 SSE event for an active turn.
/// Returns emitted `ProviderAdapterEvent` JSON values and `Some(terminal_status)` if the turn ended.
pub fn translate_stream_event(
    stream_event: &SseStreamEvent,
    turn: &mut ActiveTurnState,
    pending: &mut HashMap<String, PendingNativeRequest>,
    uuid: &dyn Fn() -> String,
    now: &str,
) -> (Vec<Value>, Option<&'static str>) {
    let event = match stream_event {
        SseStreamEvent::Event(v) => v,
        SseStreamEvent::UnreadableExecutionEnded { execution_type, .. } => {
            let (status, failure) = match execution_type.as_str() {
                "session.execution.succeeded" => (
                    if turn.interrupted {
                        "interrupted"
                    } else {
                        "completed"
                    },
                    None,
                ),
                "session.execution.interrupted" => ("interrupted", None),
                _ => (
                    "failed",
                    Some(json!({
                        "class": "provider_error",
                        "message": "OpenCode ended the turn with an error this version cannot read.",
                    })),
                ),
            };
            return (settle_turn(turn, status, failure, now), Some(status));
        }
        SseStreamEvent::UnreadableExecutionStarted { .. } => return (Vec::new(), None),
    };

    let event_type = event.get("type").and_then(Value::as_str).unwrap_or("");
    let data = event.get("data").unwrap_or(&Value::Null);
    let mut out = Vec::new();

    // Output arriving proves a pending retry got through.
    if matches!(
        event_type,
        "session.text.started" | "session.reasoning.started" | "session.tool.input.started"
    ) {
        out.extend(retry_row(turn, "completed", None, now));
        turn.retry = None;
    }

    match event_type {
        "session.text.started"
        | "session.reasoning.started"
        | "session.text.delta"
        | "session.reasoning.delta"
        | "session.text.ended"
        | "session.reasoning.ended" => {
            let kind = if event_type.starts_with("session.text.") {
                "text"
            } else {
                "reasoning"
            };
            let msg_id = data
                .get("assistantMessageID")
                .and_then(Value::as_str)
                .unwrap_or("msg");
            let ordinal = data.get("ordinal").and_then(Value::as_u64).unwrap_or(0);
            let native_id = format!("{msg_id}:{kind}:{ordinal}");
            let completed = event_type.ends_with(".ended");
            let mut block = turn.texts.remove(&native_id).unwrap_or_else(|| OpenBlock {
                native_id: native_id.clone(),
                assistant_message_id: msg_id.to_string(),
                ordinal,
                kind,
                started_at: now.to_string(),
                text: String::new(),
                published_for: None,
            });
            let had_text = !block.text.is_empty();
            if let Some(delta) = data.get("delta").and_then(Value::as_str) {
                block.text.push_str(delta);
            } else if let Some(full) = data.get("text").and_then(Value::as_str) {
                block.text = full.to_string();
            }
            out.extend(emit_block(turn, &mut block, completed, had_text, now));
            if !completed {
                turn.texts.insert(native_id, block);
            }
        }
        "session.tool.input.started" => {
            let raw_id = data.get("id").and_then(Value::as_str).unwrap_or("tool");
            let name = data.get("name").and_then(Value::as_str).unwrap_or("tool");
            if name == "question" {
                return (out, None);
            }
            let scoped_id = format!("{}{raw_id}", turn.tool_scope);
            let ord = turn.ordinal_of(&scoped_id);
            if name == "subagent" {
                turn.used_subagents = true;
                let call = SubagentCallState {
                    tool_id: raw_id.to_string(),
                    native_id: scoped_id.clone(),
                    child_session_id: None,
                    prompt: String::new(),
                    title: None,
                    model: None,
                    background: false,
                    status: "running".into(),
                    started_at: now.to_string(),
                    ordinal: ord,
                };
                out.extend(emit_subagent_triple(turn, &call, None, now));
                turn.background.subagents.insert(raw_id.to_string(), call);
                turn.tools.insert(
                    raw_id.to_string(),
                    OpenTool {
                        id: scoped_id,
                        name: name.to_string(),
                        input: json!({}),
                        started_at: now.to_string(),
                        ordinal: ord,
                        can_background: false,
                    },
                );
                return (out, None);
            }
            let tool = OpenTool {
                id: scoped_id,
                name: name.to_string(),
                input: json!({}),
                started_at: now.to_string(),
                ordinal: ord,
                can_background: false,
            };
            out.extend(emit_tool(turn, &tool, "running", None, None, now));
            turn.tools.insert(raw_id.to_string(), tool);
        }
        "session.tool.called" => {
            let id = data.get("id").and_then(Value::as_str).unwrap_or("tool");
            let subagent_snap = if let Some(call) = turn.background.subagents.get_mut(id) {
                if let Some(input) = data.get("input") {
                    if let Some(p) = input.get("prompt").and_then(Value::as_str) {
                        call.prompt = p.to_string();
                    }
                    if let Some(d) = input.get("description").and_then(Value::as_str) {
                        call.title = Some(d.to_string());
                    }
                    if let Some(m) = input.get("model").and_then(Value::as_str) {
                        call.model = Some(m.to_string());
                    }
                    call.background =
                        input.get("background").and_then(Value::as_bool) == Some(true);
                }
                Some(call.clone())
            } else {
                None
            };
            if let Some(call) = subagent_snap {
                if let Some(tool) = turn.tools.get_mut(id)
                    && let Some(input) = data.get("input")
                {
                    tool.input = input.clone();
                }
                out.extend(emit_subagent_triple(turn, &call, None, now));
                return (out, None);
            }
            if let Some(tool) = turn.tools.get_mut(id)
                && let Some(input) = data.get("input")
            {
                tool.input = input.clone();
                let snap = tool.clone();
                out.extend(emit_tool(turn, &snap, "running", None, None, now));
            }
        }
        "session.tool.progress" => {
            let id = data.get("id").and_then(Value::as_str).unwrap_or("tool");
            // OpenCode ignores a background move requested before the shell/job exists.
            if let Some(tool) = turn.tools.get_mut(id)
                && let Some(meta) = data.get("metadata")
            {
                if tool.name == "shell" {
                    let shell_started = tool.input.get("background").and_then(Value::as_bool)
                        != Some(true)
                        && meta
                            .get("shellID")
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.is_empty());
                    if shell_started {
                        tool.can_background = true;
                    }
                } else if tool.name == "execute" {
                    tool.can_background =
                        meta.get("background").and_then(Value::as_bool) == Some(true);
                }
            }
            let subagent_snap = if let Some(child_id) = data
                .get("metadata")
                .and_then(|m| m.get("sessionID"))
                .and_then(Value::as_str)
                && let Some(call) = turn.background.subagents.get_mut(id)
            {
                call.child_session_id = Some(child_id.to_string());
                Some(call.clone())
            } else {
                None
            };
            if let Some(call) = subagent_snap {
                out.extend(emit_subagent_triple(turn, &call, None, now));
            }
        }
        "session.execution.started" => {
            turn.execution_started = true;
        }
        "session.inbox.enqueued" => {
            let inbox_id = data.get("inboxID").and_then(Value::as_str).unwrap_or("");
            if !inbox_id.is_empty()
                && turn.execution_started
                && data
                    .get("item")
                    .and_then(|i| i.get("type"))
                    .and_then(Value::as_str)
                    == Some("user")
                && let Some(message_id) = if !turn.steer_message_queue.is_empty() {
                    Some(turn.steer_message_queue.remove(0))
                } else {
                    None
                }
            {
                turn.pending_steers
                    .insert(inbox_id.to_string(), message_id.clone());
                out.push(json!({
                    "type": "steer.updated",
                    "driver": DRIVER,
                    "threadId": turn.thread_id,
                    "runId": turn.run_id,
                    "messageId": message_id,
                    "status": "pending",
                }));
            }
        }
        "session.inbox.delivered" | "session.inbox.cancelled" => {
            let inbox_id = data.get("inboxID").and_then(Value::as_str).unwrap_or("");
            if let Some(message_id) = turn.pending_steers.remove(inbox_id) {
                if event_type == "session.inbox.delivered" {
                    out.push(json!({
                        "type": "steer.updated",
                        "driver": DRIVER,
                        "threadId": turn.thread_id,
                        "runId": turn.run_id,
                        "messageId": message_id,
                        "status": "completed",
                        "atPromptStart": true,
                    }));
                } else if !turn.interrupted {
                    out.push(json!({
                        "type": "steer.updated",
                        "driver": DRIVER,
                        "threadId": turn.thread_id,
                        "runId": turn.run_id,
                        "messageId": message_id,
                        "status": "cancelled",
                    }));
                }
            }
        }
        "shell.created" => {
            turn.background.on_shell_created(data);
        }
        "shell.exited" => {
            // Node stores foreground shell exits internally in `shellInfo` and only surfaces
            // background shell updates after the tool returns without an exit code.
            let _ = turn.background.on_shell_exited(data);
        }
        "session.tool.success" => {
            let id = data.get("id").and_then(Value::as_str).unwrap_or("tool");
            if let Some(tool) = turn.tools.remove(id) {
                if tool.name == "todowrite"
                    && let Some(todos) = data
                        .get("metadata")
                        .and_then(|m| m.get("todos"))
                        .and_then(Value::as_array)
                {
                    let steps: Vec<Value> = todos
                        .iter()
                        .filter_map(|t| {
                            Some(json!({
                                "step": t.get("content").and_then(Value::as_str)?,
                                "status": t.get("status").and_then(Value::as_str).unwrap_or("pending"),
                            }))
                        })
                        .collect();
                    out.push(json!({
                        "type": "plan.updated",
                        "driver": DRIVER,
                        "threadId": turn.thread_id,
                        "providerTurnId": turn.provider_turn_id,
                        "steps": steps,
                    }));
                    return (out, None);
                }
                let output = text_of_content(data.get("content"));
                let metadata = data.get("metadata");
                let subagent_snap = if tool.name == "subagent"
                    && let Some(call) = turn.background.subagents.get_mut(id)
                {
                    if let Some(child_id) = metadata
                        .and_then(|m| m.get("sessionID"))
                        .and_then(Value::as_str)
                    {
                        call.child_session_id = Some(child_id.to_string());
                    }
                    if metadata
                        .and_then(|m| m.get("status"))
                        .and_then(Value::as_str)
                        != Some("running")
                    {
                        call.status = "completed".into();
                    } else {
                        call.background = true;
                    }
                    Some(call.clone())
                } else {
                    None
                };
                if let Some(call) = subagent_snap {
                    let stripped = output.as_deref().map(subagent_output);
                    out.extend(emit_subagent_triple(turn, &call, stripped, now));
                    return (out, None);
                }
                if let Some(shell_id) = left_running(&tool, metadata) {
                    out.extend(shell_row(turn, &tool, shell_id, "running", None, now));
                    turn.started_shells.push((shell_id.to_string(), tool));
                    return (out, None);
                }
                // The call only launched the picture; its report ends the row.
                if let Some((job, path, model)) = started_image(&tool, metadata) {
                    out.extend(emit_tool(turn, &tool, "running", None, None, now));
                    let started = (job.to_string(), path.to_string(), model.to_string(), tool);
                    turn.started_images.push(started);
                    return (out, None);
                }
                if tool.name == "execute"
                    && let Some(job) = metadata.and_then(|m| m["jobID"].as_str())
                {
                    turn.started_scripts.push(job.to_string());
                }
                let (recovered, output) = recover_code_mode(turn, &tool, output, metadata, now);
                out.extend(emit_tool(
                    turn,
                    &tool,
                    "completed",
                    output.as_deref(),
                    metadata,
                    now,
                ));
                out.extend(recovered);
            }
        }
        "session.compaction.started" => {
            let cid = format!("{}:compaction:{}", turn.provider_turn_id, turn.compactions);
            turn.compactions += 1;
            turn.compaction_native_id = Some(cid);
            turn.compaction_started_at = Some(now.to_string());
            out.extend(emit_compaction(turn, "running", None, now));
        }
        "session.compaction.ended" => {
            let summary = data.get("text").and_then(Value::as_str);
            out.extend(emit_compaction(turn, "completed", summary, now));
        }
        "session.compaction.failed" => {
            out.extend(emit_compaction(turn, "failed", None, now));
        }
        "session.retry.scheduled" => {
            let error = data.get("error").unwrap_or(&Value::Null);
            let mut failure = make_execution_failure(error);
            failure["retryable"] = json!(true);
            if let Some(failure) = failure.as_object_mut() {
                failure.remove("resetAt");
            }
            let now_ms = chrono::DateTime::parse_from_rfc3339(now)
                .map(|at| at.timestamp_millis())
                .unwrap_or_default();
            let delay_ms = data["at"].as_i64().map_or(0, |at| (at - now_ms).max(0));
            // OpenCode counts the first request as attempt 1.
            let attempt = data["attempt"]
                .as_i64()
                .unwrap_or(1)
                .saturating_sub(1)
                .max(1);
            let previous = turn.retry.take();
            if previous.is_none() {
                turn.retry_windows += 1;
            }
            turn.retry = Some(Retry {
                window: turn.retry_windows,
                failure,
                attempt: json!({ "attempt": attempt, "maxAttempts": null, "retryDelayMs": delay_ms }),
                delay_ms,
                deadline: previous.as_ref().and_then(|retry| retry.deadline),
                started_at: previous.map_or_else(|| now.to_string(), |retry| retry.started_at),
            });
            out.extend(retry_row(turn, "running", None, now));
        }
        "session.tool.failed" => {
            let id = data.get("id").and_then(Value::as_str).unwrap_or("tool");
            let aborted = data
                .get("error")
                .and_then(|e| e.get("type"))
                .and_then(Value::as_str)
                == Some("aborted");
            let message = data
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str);
            if let Some(tool) = turn.tools.remove(id) {
                let metadata = data.get("metadata");
                let (recovered, message) =
                    recover_code_mode(turn, &tool, message.map(String::from), metadata, now);
                out.extend(emit_tool(
                    turn,
                    &tool,
                    if aborted { "interrupted" } else { "failed" },
                    message.as_deref(),
                    metadata,
                    now,
                ));
                out.extend(recovered);
            }
        }
        "session.step.started" => {
            turn.usage.started_steps += 1;
            if let (Some(pid), Some(mid)) = (
                data.get("model")
                    .and_then(|m| m.get("providerID"))
                    .and_then(Value::as_str),
                data.get("model")
                    .and_then(|m| m.get("id"))
                    .and_then(Value::as_str),
            ) {
                turn.usage.models.insert(format!("{pid}/{mid}"));
            }
        }
        "session.step.ended" | "session.step.failed" => {
            if let Some(tokens) = data.get("tokens") {
                turn.usage.steps += 1;
                let input = tokens.get("input").and_then(Value::as_u64).unwrap_or(0);
                let output = tokens.get("output").and_then(Value::as_u64).unwrap_or(0);
                let reasoning = tokens.get("reasoning").and_then(Value::as_u64).unwrap_or(0);
                let cache_read = tokens
                    .get("cache")
                    .and_then(|c| c.get("read"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let cache_write = tokens
                    .get("cache")
                    .and_then(|c| c.get("write"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                turn.usage.input += input + cache_read + cache_write;
                turn.usage.cached += cache_read;
                turn.usage.cache_write += cache_write;
                turn.usage.output += output + reasoning;
                turn.usage.reasoning += reasoning;
                turn.usage.last_step = Some(tokens.clone());
                out.push(json!({
                    "type": "provider_turn.updated",
                    "driver": DRIVER,
                    "threadId": turn.thread_id,
                    "providerTurn": provider_turn_json(turn, "running", None, now),
                }));
            }
        }
        "permission.asked" => {
            let native_id = data.get("id").and_then(Value::as_str).unwrap_or("perm");
            let session_id = data.get("sessionID").and_then(Value::as_str).unwrap_or("");
            let action = data
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("shell");
            let resources: Vec<String> = data
                .get("resources")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default();
            let save: Vec<String> = data
                .get("save")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default();
            let tool_name = data
                .get("source")
                .and_then(|s| s.get("id"))
                .and_then(Value::as_str)
                .and_then(|tid| turn.tools.get(tid))
                .map(|t| t.name.as_str());
            let request_kind = open_code_permission_request_kind(action, tool_name);
            let request_id =
                ids::runtime_request(DRIVER, &turn.provider_turn_id, native_id, &uuid());
            let node_id = ids::approval_node(&request_id);
            let item_id = ids::approval_turn_item(&request_id);
            let ord = turn.ordinal_of(native_id);
            let prompt = if resources.is_empty() {
                action.to_string()
            } else {
                resources.join("\n")
            };
            let mut options = vec![
                json!({ "decision": "cancel", "label": "Cancel" }),
                json!({ "decision": "decline", "label": "Decline" }),
            ];
            if !save.is_empty() {
                options.push(json!({
                    "decision": "acceptForSession",
                    "label": format!("Allow {} this session", save[0]),
                }));
            }
            options.push(json!({ "decision": "accept", "label": "Approve" }));
            let answering = turn.known_answering_requests.contains(native_id);
            pending.insert(
                request_id.clone(),
                PendingNativeRequest {
                    request_id: request_id.clone(),
                    native_id: native_id.to_string(),
                    session_id: session_id.to_string(),
                    kind: PendingRequestKind::Permission {
                        action: action.to_string(),
                        resources,
                        save,
                    },
                    thread_id: turn.thread_id.clone(),
                    node_id: node_id.clone(),
                    item_id: item_id.clone(),
                    provider_thread_id: turn.provider_thread_id.clone(),
                    provider_turn_id: turn.provider_turn_id.clone(),
                    answering,
                },
            );
            out.push(json!({
                "type": "node.updated",
                "driver": DRIVER,
                "node": {
                    "id": node_id,
                    "threadId": turn.thread_id,
                    "runId": turn.run_id,
                    "parentNodeId": turn.root_node_id,
                    "rootNodeId": turn.root_node_id,
                    "kind": "approval_request",
                    "status": "waiting",
                    "countsForRun": false,
                    "providerThreadId": turn.provider_thread_id,
                    "providerTurnId": turn.provider_turn_id,
                    "nativeItemRef": native_ref(native_id),
                    "runtimeRequestId": request_id,
                    "checkpointScopeId": Value::Null,
                    "startedAt": now,
                    "completedAt": Value::Null,
                },
            }));
            out.push(json!({
                "type": "turn_item.updated",
                "driver": DRIVER,
                "turnItem": {
                    "id": item_id,
                    "threadId": turn.thread_id,
                    "runId": turn.run_id,
                    "nodeId": node_id,
                    "providerThreadId": turn.provider_thread_id,
                    "providerTurnId": turn.provider_turn_id,
                    "nativeItemRef": native_ref(native_id),
                    "parentItemId": Value::Null,
                    "ordinal": ord,
                    "title": action,
                    "type": "approval_request",
                    "requestId": request_id,
                    "requestKind": request_kind,
                    "prompt": prompt,
                    "options": options,
                    "status": "waiting",
                    "startedAt": now,
                    "completedAt": Value::Null,
                    "updatedAt": now,
                },
            }));
            let mut runtime_request = json!({
                "id": request_id,
                "nodeId": node_id,
                "providerTurnId": turn.provider_turn_id,
                "nativeRequestRef": native_ref(native_id),
                "kind": request_kind,
                "status": "pending",
                "createdAt": now,
                "resolvedAt": Value::Null,
            });
            if !turn.provider_session_id.is_empty() {
                runtime_request["responseCapability"] = json!({
                    "type": "live",
                    "providerSessionId": turn.provider_session_id,
                });
            }
            out.push(json!({
                "type": "runtime_request.updated",
                "driver": DRIVER,
                "threadId": turn.thread_id,
                "runtimeRequest": runtime_request,
            }));
        }
        "form.created" => {
            let form = data.get("form").unwrap_or(&Value::Null);
            let native_id = form.get("id").and_then(Value::as_str).unwrap_or("form");
            let session_id = form.get("sessionID").and_then(Value::as_str).unwrap_or("");
            if let Ok(questions) = form_questions(form) {
                let request_id =
                    ids::runtime_request(DRIVER, &turn.provider_turn_id, native_id, &uuid());
                let node_id = ids::approval_node(&request_id);
                let item_id = ids::approval_turn_item(&request_id);
                let ord = turn.ordinal_of(native_id);
                let answering = turn.known_answering_requests.contains(native_id);
                pending.insert(
                    request_id.clone(),
                    PendingNativeRequest {
                        request_id: request_id.clone(),
                        native_id: native_id.to_string(),
                        session_id: session_id.to_string(),
                        kind: PendingRequestKind::Form { form: form.clone() },
                        thread_id: turn.thread_id.clone(),
                        node_id: node_id.clone(),
                        item_id: item_id.clone(),
                        provider_thread_id: turn.provider_thread_id.clone(),
                        provider_turn_id: turn.provider_turn_id.clone(),
                        answering,
                    },
                );
                out.push(json!({
                    "type": "node.updated",
                    "driver": DRIVER,
                    "node": {
                        "id": node_id,
                        "threadId": turn.thread_id,
                        "runId": turn.run_id,
                        "parentNodeId": turn.root_node_id,
                        "rootNodeId": turn.root_node_id,
                        "kind": "user_input_request",
                        "status": "waiting",
                        "countsForRun": false,
                        "providerThreadId": turn.provider_thread_id,
                        "providerTurnId": turn.provider_turn_id,
                        "nativeItemRef": native_ref(native_id),
                        "runtimeRequestId": request_id,
                        "checkpointScopeId": Value::Null,
                        "startedAt": now,
                        "completedAt": Value::Null,
                    },
                }));
                out.push(json!({
                    "type": "turn_item.updated",
                    "driver": DRIVER,
                    "turnItem": {
                        "id": item_id,
                        "threadId": turn.thread_id,
                        "runId": turn.run_id,
                        "nodeId": node_id,
                        "providerThreadId": turn.provider_thread_id,
                        "providerTurnId": turn.provider_turn_id,
                        "nativeItemRef": native_ref(native_id),
                        "parentItemId": Value::Null,
                        "ordinal": ord,
                        "title": "User input",
                        "type": "user_input_request",
                        "requestId": request_id,
                        "questions": questions,
                        "status": "waiting",
                        "startedAt": now,
                        "completedAt": Value::Null,
                        "updatedAt": now,
                    },
                }));
                let mut runtime_request = json!({
                    "id": request_id,
                    "nodeId": node_id,
                    "providerTurnId": turn.provider_turn_id,
                    "nativeRequestRef": native_ref(native_id),
                    "kind": "user_input",
                    "status": "pending",
                    "createdAt": now,
                    "resolvedAt": Value::Null,
                });
                if !turn.provider_session_id.is_empty() {
                    runtime_request["responseCapability"] = json!({
                        "type": "live",
                        "providerSessionId": turn.provider_session_id,
                    });
                }
                out.push(json!({
                    "type": "runtime_request.updated",
                    "driver": DRIVER,
                    "threadId": turn.thread_id,
                    "runtimeRequest": runtime_request,
                }));
            }
        }
        "permission.replied" | "form.replied" | "form.cancelled" => {
            let native_id = if event_type == "permission.replied" {
                data.get("requestID").and_then(Value::as_str).unwrap_or("")
            } else {
                data.get("id").and_then(Value::as_str).unwrap_or("")
            };
            let found_key = pending
                .iter()
                .find(|(_, req)| req.native_id == native_id)
                .map(|(k, _)| k.clone());
            if let Some(key) = found_key
                && let Some(req) = pending.remove(&key)
            {
                if req.answering {
                    return (out, None);
                }
                let resolved = event_type == "form.replied"
                    || (event_type == "permission.replied"
                        && data.get("reply").and_then(Value::as_str) != Some("reject"));
                let status = if resolved { "resolved" } else { "cancelled" };
                let item_status = if resolved { "completed" } else { "cancelled" };
                let req_kind = match &req.kind {
                    PendingRequestKind::Permission { action, .. } => {
                        open_code_permission_request_kind(action, None)
                    }
                    PendingRequestKind::Form { .. } => "user_input",
                };
                out.push(json!({
                    "type": "runtime_request.updated",
                    "driver": DRIVER,
                    "threadId": req.thread_id,
                    "runtimeRequest": {
                        "id": req.request_id,
                        "nodeId": req.node_id,
                        "providerTurnId": req.provider_turn_id,
                        "nativeRequestRef": { "nativeId": req.native_id },
                        "kind": req_kind,
                        "status": status,
                        "resolvedAt": now,
                    },
                }));
                out.push(json!({
                    "type": "node.updated",
                    "driver": DRIVER,
                    "node": { "id": req.node_id, "threadId": req.thread_id, "status": item_status, "completedAt": now },
                }));
                out.push(json!({
                    "type": "turn_item.updated",
                    "driver": DRIVER,
                    "turnItem": { "id": req.item_id, "threadId": req.thread_id, "status": item_status, "completedAt": now, "updatedAt": now },
                }));
            }
        }
        "session.execution.succeeded" => {
            let status = if turn.interrupted {
                "interrupted"
            } else {
                "completed"
            };
            out.extend(settle_turn(turn, status, None, now));
            return (out, Some(status));
        }
        "session.execution.interrupted" => {
            out.extend(settle_turn(turn, "interrupted", None, now));
            return (out, Some("interrupted"));
        }
        "session.execution.failed" => {
            // A reconnect states its own failure; OpenCode sends the error.
            let failure = data.get("failure").cloned().unwrap_or_else(|| {
                make_execution_failure(data.get("error").unwrap_or(&Value::Null))
            });
            out.extend(settle_turn(turn, "failed", Some(failure), now));
            return (out, Some("failed"));
        }
        _ => {}
    }

    (out, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_streaming_text_reasoning_and_token_usage() {
        let mut turn = ActiveTurnState::new(
            "t1".into(),
            Some("r1".into()),
            "root".into(),
            "pt1".into(),
            "turn1".into(),
            "2026-01-01T00:00:00.000Z".into(),
            Some(524288),
        );
        let mut pending = HashMap::new();
        let events = [
            SseStreamEvent::Event(json!({
                "type": "session.step.started",
                "data": { "model": { "providerID": "opencode", "id": "space-bunny-free" } }
            })),
            SseStreamEvent::Event(json!({
                "type": "session.reasoning.delta",
                "data": { "assistantMessageID": "m1", "ordinal": 0, "delta": "thinking" }
            })),
            SseStreamEvent::Event(json!({
                "type": "session.text.delta",
                "data": { "assistantMessageID": "m1", "ordinal": 0, "delta": "hello " }
            })),
            SseStreamEvent::Event(json!({
                "type": "session.text.ended",
                "data": { "assistantMessageID": "m1", "ordinal": 0, "text": "hello world" }
            })),
            SseStreamEvent::Event(json!({
                "type": "session.step.ended",
                "data": { "tokens": { "input": 100, "output": 20, "reasoning": 10, "cache": { "read": 50, "write": 0 } } }
            })),
            SseStreamEvent::Event(json!({
                "type": "session.execution.succeeded",
                "data": {}
            })),
        ];
        let mut all = Vec::new();
        let mut terminal = None;
        for ev in &events {
            let (emitted, done) = translate_stream_event(
                ev,
                &mut turn,
                &mut pending,
                &|| "u1".into(),
                "2026-01-01T00:00:01.000Z",
            );
            all.extend(emitted);
            if done.is_some() {
                terminal = done;
            }
        }
        assert_eq!(terminal, Some("completed"));
        let last = all.last().unwrap_or(&Value::Null);
        assert_eq!(last["type"], "turn.terminal");
        assert_eq!(last["status"], "completed");
        let pturn = all
            .iter()
            .rev()
            .find(|e| e["type"] == "provider_turn.updated")
            .unwrap_or(&Value::Null);
        assert_eq!(
            pturn["providerTurn"]["turnTokenUsage"]["usageStatus"],
            "complete"
        );
        assert_eq!(pturn["providerTurn"]["turnTokenUsage"]["inputTokens"], 150);
        assert_eq!(pturn["providerTurn"]["turnTokenUsage"]["outputTokens"], 30);
        assert_eq!(
            pturn["providerTurn"]["turnTokenUsage"]["models"],
            json!(["opencode/space-bunny-free"])
        );
    }

    #[test]
    fn maps_question_form_and_answers() {
        let form = json!({
            "id": "frm_1",
            "sessionID": "ses_1",
            "fields": [{
                "key": "q0",
                "title": "Color",
                "description": "Which color?",
                "type": "string",
                "options": [
                    { "value": "Red", "label": "Red", "description": "Choose red" },
                    { "value": "Blue", "label": "Blue", "description": "Choose blue" }
                ],
                "custom": true
            }]
        });
        let qs = form_questions(&form).unwrap_or_default();
        assert_eq!(qs.len(), 1);
        assert_eq!(qs[0]["id"], "q0");
        assert_eq!(qs[0]["allowCustomAnswer"], true);
        let mut ans = Map::new();
        ans.insert("q0".into(), json!("blue"));
        assert_eq!(form_answer(&form, &ans).get("q0"), Some(&json!("blue")));
    }

    #[test]
    fn publishes_one_running_reasoning_node_per_block_and_republishes_on_takeover() {
        let mut turn = ActiveTurnState::new(
            "t1".into(),
            Some("r1".into()),
            "root".into(),
            "pt1".into(),
            "turn1".into(),
            "2026-01-01T00:00:00.000Z".into(),
            None,
        );
        let frames = [
            json!({ "type": "session.reasoning.delta", "data": { "assistantMessageID": "m1", "ordinal": 0, "delta": "Is " } }),
            json!({ "type": "session.reasoning.delta", "data": { "assistantMessageID": "m1", "ordinal": 0, "delta": "391 " } }),
            json!({ "type": "session.reasoning.delta", "data": { "assistantMessageID": "m1", "ordinal": 0, "delta": "prime?" } }),
            json!({ "type": "session.reasoning.ended", "data": { "assistantMessageID": "m1", "ordinal": 0, "text": "Is 391 prime?" } }),
        ];
        let mut pending: HashMap<String, PendingNativeRequest> = HashMap::new();
        let mut node_statuses = Vec::new();
        let mut item_texts = Vec::new();
        for frame in &frames {
            let (ev, _) = translate_stream_event(
                &SseStreamEvent::Event(frame.clone()),
                &mut turn,
                &mut pending,
                &|| "u1".into(),
                "2026-01-01T00:00:01.000Z",
            );
            for e in ev {
                if e["type"] == "node.updated" && e["node"]["kind"] == "reasoning" {
                    node_statuses.push(e["node"]["status"].as_str().unwrap_or("").to_string());
                } else if e["type"] == "turn_item.updated" && e["turnItem"]["type"] == "reasoning" {
                    item_texts.push(e["turnItem"]["text"].as_str().unwrap_or("").to_string());
                }
            }
        }
        assert_eq!(node_statuses, vec!["running", "completed"]);
        assert_eq!(
            item_texts,
            vec!["Is ", "Is 391 ", "Is 391 prime?", "Is 391 prime?"]
        );

        let d1 = json!({ "type": "session.reasoning.delta", "data": { "assistantMessageID": "m2", "ordinal": 0, "delta": "One" } });
        let d2 = json!({ "type": "session.reasoning.delta", "data": { "assistantMessageID": "m2", "ordinal": 0, "delta": " two" } });
        let (e1, _) = translate_stream_event(
            &SseStreamEvent::Event(d1),
            &mut turn,
            &mut pending,
            &|| "u1".into(),
            "2026-01-01T00:00:02.000Z",
        );
        assert!(
            e1.iter()
                .any(|e| e["type"] == "node.updated" && e["node"]["status"] == "running")
        );
        turn.provider_turn_id = "turn2".into();
        let (e2, _) = translate_stream_event(
            &SseStreamEvent::Event(d2),
            &mut turn,
            &mut pending,
            &|| "u1".into(),
            "2026-01-01T00:00:03.000Z",
        );
        assert!(
            e2.iter()
                .any(|e| e["type"] == "node.updated" && e["node"]["status"] == "running")
        );
    }
}
