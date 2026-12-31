//! Multi-session state machine for OpenCode 2 matching
//! `packages/provider-opencode/src/server/v2/adapter.ts`.
//!
//! Owns the root/child/grandchild session tree, background task roster,
//! wake-turn routing, model-drift updates, `provider_session` status, and
//! SSE-disconnect settlement so `OpenCodeSession` and unit tests share one source of truth.

use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};

use super::{
    catalog::OpenCode2Model,
    http::SseStreamEvent,
    subagents::{
        SubagentCallState, build_child_provider_thread, build_pending_subagent_task,
        build_subagent_app_thread, subagent_child_thread_id, subagent_output,
        subagent_provider_thread_id,
    },
    translator::{
        ActiveTurnState, PendingNativeRequest, emit_subagent_triple, opencode2_capabilities,
        provider_turn_json, translate_stream_event,
    },
};
use crate::ids;

const DRIVER: &str = "opencode";

/// Recovered code-mode call tuple: `(thread_id, provider_turn_id, tool_name, input)`.
pub type RecoveredCodeModeCall = (String, String, String, Value);

#[derive(Debug, Clone)]
struct AnnouncedChild {
    title: Option<String>,
    model: Option<String>,
}

#[derive(Debug, Clone)]
struct SubagentRecord {
    parent_session_id: String,
    call: SubagentCallState,
    child_session_id: Option<String>,
    turn_snapshot: ActiveTurnState,
    pending_prompt: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SessionNode {
    pub app_thread: Value,
    pub provider_thread: Value,
    pub turn: ActiveTurnState,
    pub turn_active: bool,
    pub is_subagent: bool,
    pub parent_session_id: Option<String>,
    owner_call_key: Option<String>,
    child_turns: u64,
    pub pending_wake: bool,
    pending_wake_inbox_id: Option<String>,
    published_pbw: bool,
    call_keys: Vec<String>,
    pending_steer_queue: Vec<String>,
    last_completed_text: Option<(String, String, String, u64)>,
}

/// Complete OpenCode 2 multi-session event projector.
pub struct OpenCodeSessionTree {
    pub instance_id: String,
    pub provider_session_id: String,
    pub cwd: String,
    pub model_name: String,
    pub capabilities: Value,
    pub created_at: String,
    pub active_root_session_id: Option<String>,
    pub provider_session: Value,
    pub models: Vec<OpenCode2Model>,
    pub nodes: HashMap<String, SessionNode>,
    calls: HashMap<String, SubagentRecord>,
    announced: HashMap<String, AnnouncedChild>,
    pub pending_requests: HashMap<String, PendingNativeRequest>,
    pub known_answering_requests: HashSet<String>,
    pub suppress_connecting_on_exit: bool,
}

impl OpenCodeSessionTree {
    pub fn new(
        instance_id: String,
        provider_session_id: String,
        cwd: String,
        model_name: String,
        models: Vec<OpenCode2Model>,
        created_at: String,
    ) -> Self {
        let capabilities = opencode2_capabilities();
        let provider_session = make_session_json(
            &provider_session_id,
            &instance_id,
            "ready",
            &cwd,
            &model_name,
            &capabilities,
            &created_at,
            &created_at,
            None,
        );
        Self {
            instance_id,
            provider_session_id,
            cwd,
            model_name,
            capabilities,
            created_at,
            active_root_session_id: None,
            provider_session,
            models,
            nodes: HashMap::new(),
            calls: HashMap::new(),
            announced: HashMap::new(),
            pending_requests: HashMap::new(),
            known_answering_requests: HashSet::new(),
            suppress_connecting_on_exit: false,
        }
    }

    pub fn make_session(&mut self, status: &str, startup_phase: Option<&str>, now: &str) -> Value {
        let s = make_session_json(
            &self.provider_session_id,
            &self.instance_id,
            status,
            &self.cwd,
            &self.model_name,
            &self.capabilities,
            &self.created_at,
            now,
            startup_phase,
        );
        self.provider_session = s.clone();
        s
    }

    pub fn model_context_window(&self, selection: &str) -> Option<u64> {
        let base = selection.split('@').next().unwrap_or(selection);
        if let Some((pid, mid)) = base.split_once('/')
            && let Some(lim) = self
                .models
                .iter()
                .find(|m| m.provider_id == pid && m.id == mid)
                .and_then(|m| m.input_limit.or(m.context_limit))
        {
            return Some(lim);
        }
        self.models
            .first()
            .and_then(|m| m.input_limit.or(m.context_limit))
    }

    pub fn build_provider_thread(
        &self,
        native_id: &str,
        app_thread_id: &str,
        mut model_selection: Value,
        now: &str,
    ) -> Value {
        if model_selection.get("options").is_none() {
            model_selection["options"] = json!([{ "id": "variant", "value": "default" }]);
        }
        json!({
            "id": ids::provider_thread(DRIVER, native_id),
            "driver": DRIVER,
            "providerInstanceId": self.instance_id,
            "providerSessionId": self.provider_session_id,
            "appThreadId": app_thread_id,
            "ownerNodeId": Value::Null,
            "nativeThreadRef": {
                "driver": DRIVER,
                "nativeId": native_id,
                "strength": "strong",
            },
            "nativeConversationHeadRef": Value::Null,
            "status": "idle",
            "firstRunOrdinal": Value::Null,
            "lastRunOrdinal": Value::Null,
            "handoffIds": [],
            "forkedFrom": Value::Null,
            "nativeMetadata": {
                "modelSelection": model_selection,
            },
            "createdAt": now,
            "updatedAt": now,
        })
    }

    pub fn register_root_thread(
        &mut self,
        native_id: &str,
        provider_thread: Value,
        app_thread: Value,
        now: &str,
    ) {
        let pt_id = provider_thread["id"].as_str().unwrap_or("").to_string();
        let thread_id = app_thread["id"]
            .as_str()
            .or_else(|| provider_thread["appThreadId"].as_str())
            .unwrap_or("")
            .to_string();
        if let Some(model) = provider_thread["nativeMetadata"]["modelSelection"]["model"]
            .as_str()
            .filter(|m| !m.is_empty())
            && self.model_name.is_empty()
        {
            self.model_name = model.to_string();
        }
        let ctx_win = self.model_context_window(&self.model_name);
        let mut turn = ActiveTurnState::new(
            thread_id,
            None,
            String::new(),
            pt_id,
            String::new(),
            now.to_string(),
            ctx_win,
        );
        turn.instance_id = self.instance_id.clone();
        turn.provider_session_id = self.provider_session_id.clone();
        turn.known_answering_requests = self.known_answering_requests.clone();
        self.nodes.insert(
            native_id.to_string(),
            SessionNode {
                app_thread,
                provider_thread,
                turn,
                turn_active: false,
                is_subagent: false,
                parent_session_id: None,
                owner_call_key: None,
                child_turns: 0,
                pending_wake: false,
                pending_wake_inbox_id: None,
                published_pbw: false,
                call_keys: Vec::new(),
                pending_steer_queue: Vec::new(),
                last_completed_text: None,
            },
        );
        self.active_root_session_id = Some(native_id.to_string());
    }

    pub fn active_root_turn(&self) -> Option<&ActiveTurnState> {
        let sid = self.active_root_session_id.as_deref()?;
        let node = self.nodes.get(sid)?;
        node.turn_active.then_some(&node.turn)
    }

    pub fn has_active_turn(&self) -> bool {
        self.nodes.values().any(|n| n.turn_active)
    }

    /// The sessions of subagents that are still at work.
    pub fn running_child_session_ids(&self) -> Vec<String> {
        self.calls
            .values()
            .filter(|record| record.call.status == "running")
            .filter_map(|record| record.child_session_id.clone())
            .collect()
    }

    pub fn has_pending_background_work(&self) -> bool {
        self.nodes.keys().any(|sid| self.has_background(sid))
    }

    pub fn start_turn(
        &mut self,
        native_id: &str,
        input: &Value,
        mcp_server_name: Option<String>,
        is_command: bool,
        now: &str,
    ) -> Vec<Value> {
        let model_str = input
            .get("modelSelection")
            .and_then(|m| m.get("model"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.model_name)
            .to_string();
        if self.model_name.is_empty() && !model_str.is_empty() {
            self.model_name = model_str.clone();
        }
        let ctx_win = self.model_context_window(&model_str);
        if !self.nodes.contains_key(native_id) {
            let pt = input.get("providerThread").cloned().unwrap_or_else(|| {
                let model_sel = input.get("modelSelection").cloned().unwrap_or_else(
                    || json!({ "instanceId": self.instance_id, "model": model_str }),
                );
                let tid = input.get("threadId").and_then(Value::as_str).unwrap_or("");
                self.build_provider_thread(native_id, tid, model_sel, now)
            });
            let app_t = input.get("appThread").cloned().unwrap_or_else(|| json!({}));
            self.register_root_thread(native_id, pt, app_t, now);
        } else if let Some(node) = self.nodes.get_mut(native_id) {
            if let Some(app_t) = input.get("appThread").filter(|v| v.is_object()) {
                node.app_thread = app_t.clone();
            }
            if let Some(pt) = input.get("providerThread").filter(|v| v.is_object()) {
                // Keep live status/pbw fields while adopting caller-supplied metadata/fields.
                if let Some(id) = pt.get("id").and_then(Value::as_str) {
                    node.provider_thread["id"] = json!(id);
                }
                if let Some(meta) = pt.get("nativeMetadata").filter(|v| v.is_object()) {
                    node.provider_thread["nativeMetadata"] = meta.clone();
                }
                for key in ["contextUsage", "goal", "pendingBackgroundTasks"] {
                    if let Some(val) = pt.get(key)
                        && node.provider_thread.get(key).is_none()
                    {
                        node.provider_thread[key] = val.clone();
                    }
                }
            }
        }
        self.active_root_session_id = Some(native_id.to_string());

        let (pt_id, is_wake, steer_queue, pbw) = {
            let pbw = self.has_background(native_id);
            let Some(node) = self.nodes.get(native_id) else {
                return Vec::new();
            };
            (
                node.provider_thread["id"]
                    .as_str()
                    .unwrap_or("")
                    .to_string(),
                node.pending_wake,
                node.pending_steer_queue.clone(),
                pbw,
            )
        };
        let thread_id = input
            .get("threadId")
            .and_then(Value::as_str)
            .unwrap_or("thread-1")
            .to_string();
        let run_id = input.get("runId").and_then(Value::as_str).map(String::from);
        let run_ordinal = input.get("runOrdinal").and_then(Value::as_u64).unwrap_or(1);
        let provider_turn_ordinal = input
            .get("providerTurnOrdinal")
            .and_then(Value::as_u64)
            .unwrap_or(run_ordinal);
        let attempt_id = input
            .get("attemptId")
            .and_then(Value::as_str)
            .map(String::from);
        let root_node_id = input
            .get("rootNodeId")
            .and_then(Value::as_str)
            .unwrap_or("root-1")
            .to_string();
        let attempt_key = attempt_id.as_deref().unwrap_or("run-attempt:1");
        let native_turn_key = format!("{native_id}:attempt:{attempt_key}");
        let provider_turn_id = ids::provider_turn(DRIVER, &native_turn_key);
        let native_turn_id = if is_wake {
            format!("{native_id}:wake:{attempt_key}")
        } else {
            format!("msg_ocean_turn_{native_id}:{attempt_key}")
        };
        let mut turn = ActiveTurnState::new(
            thread_id,
            run_id,
            root_node_id,
            pt_id,
            provider_turn_id,
            now.to_string(),
            ctx_win,
        )
        .with_turn_meta(run_ordinal, attempt_id, native_turn_id);
        turn.provider_turn_ordinal = provider_turn_ordinal;
        turn.next_ordinal = provider_turn_ordinal * 100 + 1;
        turn.instance_id = self.instance_id.clone();
        turn.provider_session_id = self.provider_session_id.clone();
        turn.known_answering_requests = self.known_answering_requests.clone();
        turn.steer_message_queue = steer_queue;
        turn.mcp_server_name = mcp_server_name;
        turn.is_command = is_command;

        let mut events = Vec::new();
        if let Some(node) = self.nodes.get_mut(native_id) {
            node.turn = turn;
            node.turn_active = true;
            node.pending_steer_queue.clear();
            if node.provider_thread["firstRunOrdinal"].is_null() {
                node.provider_thread["firstRunOrdinal"] = json!(run_ordinal);
            }
            node.provider_thread["status"] = json!("active");
            node.provider_thread["lastRunOrdinal"] = json!(run_ordinal);
            node.provider_thread["updatedAt"] = json!(now);
            node.published_pbw = pbw;
            events.push(json!({
                "type": "provider_turn.updated",
                "driver": DRIVER,
                "threadId": node.turn.thread_id,
                "providerTurn": provider_turn_json(&node.turn, "running", None, now),
            }));
            events.push(json!({
                "type": "provider_thread.updated",
                "driver": DRIVER,
                "providerThread": node.provider_thread.clone(),
                "pendingBackgroundWork": pbw,
            }));
        }
        events.push(json!({
            "type": "provider_session.updated",
            "driver": DRIVER,
            "providerSession": self.make_session("running", None, now),
        }));
        events
    }

    pub fn on_steer_sent(&mut self, native_id: &str, message_id: &str) -> Option<Value> {
        let node = self.nodes.get_mut(native_id)?;
        if node.turn_active {
            node.turn.steer_message_queue.push(message_id.to_string());
            Some(json!({
                "type": "steer.updated",
                "driver": DRIVER,
                "threadId": node.turn.thread_id,
                "runId": node.turn.run_id,
                "messageId": message_id,
                "status": "pending",
            }))
        } else {
            node.pending_steer_queue.push(message_id.to_string());
            None
        }
    }

    pub fn on_steer_accepted(&mut self, native_id: &str, message_id: &str) -> bool {
        let Some(node) = self.nodes.get_mut(native_id) else {
            return false;
        };
        if !node.turn_active || node.turn.interrupted {
            return false;
        }
        node.turn.accepted_steers.insert(message_id.to_string());
        node.turn.tools.values().any(|tool| tool.can_background)
    }

    /// True when an accepted steer is waiting behind a shell/job OpenCode can move to background.
    pub fn needs_background_for_steer(&self, native_id: &str) -> bool {
        let Some(node) = self.nodes.get(native_id) else {
            return false;
        };
        node.turn_active
            && !node.turn.interrupted
            && !node.turn.accepted_steers.is_empty()
            && (!node.turn.pending_steers.is_empty() || !node.turn.steer_message_queue.is_empty())
            && node.turn.tools.values().any(|tool| tool.can_background)
    }

    pub fn mark_interrupted(&mut self, native_id: &str) {
        if let Some(node) = self.nodes.get_mut(native_id) {
            node.turn.interrupted = true;
        }
    }

    pub fn begin_answering_request(&mut self, request_id: &str) -> Option<PendingNativeRequest> {
        let mut req = self.pending_requests.remove(request_id)?;
        req.answering = true;
        self.known_answering_requests.insert(req.native_id.clone());
        for node in self.nodes.values_mut() {
            node.turn
                .known_answering_requests
                .insert(req.native_id.clone());
        }
        Some(req)
    }

    pub fn finish_answering_request(&mut self, now: &str) -> Option<Value> {
        if !self.pending_requests.is_empty() {
            return None;
        }
        let status = if self.nodes.values().any(|n| !n.is_subagent && n.turn_active) {
            "running"
        } else {
            "ready"
        };
        Some(json!({
            "type": "provider_session.updated",
            "driver": DRIVER,
            "providerSession": self.make_session(status, None, now),
        }))
    }

    pub fn on_sse_event(
        &mut self,
        event: &SseStreamEvent,
        uuid: &dyn Fn() -> String,
        now: &str,
    ) -> (Vec<Value>, Option<&'static str>, Vec<RecoveredCodeModeCall>) {
        let mut events = Vec::new();
        let mut recovered_calls = Vec::new();
        let SseStreamEvent::Event(frame_ev) = event else {
            return (events, None, recovered_calls);
        };
        let ev_type = frame_ev.get("type").and_then(Value::as_str).unwrap_or("");
        let data = frame_ev.get("data").unwrap_or(&Value::Null);
        let root_sid = match self.active_root_session_id.clone() {
            Some(s) => s,
            None => return (events, None, recovered_calls),
        };

        if ev_type == "session.created" {
            if let Some(sid) = data.get("sessionID").and_then(Value::as_str)
                && !self.nodes.contains_key(sid)
            {
                let model = data.get("model").and_then(|m| {
                    Some(format!(
                        "{}/{}",
                        m.get("providerID")?.as_str()?,
                        m.get("id")?.as_str()?
                    ))
                });
                let title = data.get("title").and_then(Value::as_str).map(String::from);
                self.announced
                    .insert(sid.to_string(), AnnouncedChild { title, model });
            }
            return (events, None, recovered_calls);
        }

        let target_sid = if matches!(
            ev_type,
            "permission.asked"
                | "form.created"
                | "permission.replied"
                | "form.replied"
                | "form.cancelled"
        ) {
            root_sid.clone()
        } else {
            data.get("sessionID")
                .and_then(Value::as_str)
                .unwrap_or(&root_sid)
                .to_string()
        };

        if ev_type == "session.inbox.enqueued"
            && let Some(payload) = data.get("item").and_then(|i| i.get("payload"))
            && payload
                .get("metadata")
                .and_then(|m| m.get("source"))
                .and_then(Value::as_str)
                == Some("subagent")
            && let Some(child_id) = payload
                .get("metadata")
                .and_then(|m| m.get("childID"))
                .and_then(Value::as_str)
        {
            let outcome = payload
                .get("metadata")
                .and_then(|m| m.get("state"))
                .and_then(Value::as_str);
            let status = match outcome {
                Some("failed") => "failed",
                Some("cancelled") => "cancelled",
                _ => "completed",
            };
            let output = payload
                .get("text")
                .and_then(Value::as_str)
                .map(subagent_output);
            let matching_key = self.nodes.get(&target_sid).and_then(|n| {
                n.call_keys
                    .iter()
                    .find(|k| {
                        self.calls
                            .get(*k)
                            .is_some_and(|r| r.child_session_id.as_deref() == Some(child_id))
                    })
                    .cloned()
            });
            if let Some(target_node) = self.nodes.get_mut(&target_sid) {
                target_node.pending_wake = true;
                target_node.pending_wake_inbox_id = data
                    .get("inboxID")
                    .and_then(Value::as_str)
                    .map(String::from);
            }
            if let Some(ck) = matching_key {
                self.settle_subagent_call(&ck, status, output, now, &mut events);
            } else {
                self.sync_roster_ancestors(&target_sid, now, &mut events);
            }
            return (events, None, recovered_calls);
        }

        if ev_type == "session.inbox.enqueued"
            && let Some(node) = self.nodes.get_mut(&target_sid)
            && !node.is_subagent
            && !node.turn.steer_message_queue.is_empty()
            && node.turn.pending_steers.is_empty()
            && let Some(inbox_id) = data.get("inboxID").and_then(Value::as_str)
        {
            let msg_id = node.turn.steer_message_queue.remove(0);
            node.turn
                .pending_steers
                .insert(inbox_id.to_string(), msg_id);
            return (events, None, recovered_calls);
        }

        if ev_type == "session.execution.started" {
            if let Some(node) = self.nodes.get_mut(&target_sid) {
                if node.turn_active {
                    node.turn.execution_started = true;
                    return (events, None, recovered_calls);
                }
                if node.is_subagent {
                    node.child_turns += 1;
                    let tnum = node.child_turns;
                    let native_turn_id = format!("{target_sid}:turn:{tnum}");
                    let root_node_id =
                        ids::node_from_item(DRIVER, &format!("{native_turn_id}:root"));
                    let pt_id = node.provider_thread["id"]
                        .as_str()
                        .unwrap_or("")
                        .to_string();
                    let p_turn_id = ids::provider_turn(DRIVER, &native_turn_id);
                    let owner_key = node.owner_call_key.clone();
                    let (sender_thread_id, prompt_opt) = owner_key
                        .as_deref()
                        .and_then(|k| self.calls.get_mut(k))
                        .map(|r| (r.turn_snapshot.thread_id.clone(), r.pending_prompt.take()))
                        .unwrap_or_default();
                    let ctx_win = node.turn.context_window;
                    let mut child_turn = ActiveTurnState::new(
                        node.app_thread["id"].as_str().unwrap_or("").to_string(),
                        None,
                        root_node_id.clone(),
                        pt_id.clone(),
                        p_turn_id.clone(),
                        now.to_string(),
                        ctx_win,
                    )
                    .with_turn_meta(tnum, None, native_turn_id.clone());
                    child_turn.instance_id = self.instance_id.clone();
                    child_turn.tool_scope = format!("{target_sid}:");
                    child_turn.is_subagent = true;
                    child_turn.provider_session_id = self.provider_session_id.clone();
                    child_turn.known_answering_requests = self.known_answering_requests.clone();
                    child_turn.execution_started = true;
                    child_turn.next_ordinal = tnum * 100 + 1;

                    events.push(json!({
                        "type": "node.updated",
                        "driver": DRIVER,
                        "node": {
                            "id": root_node_id,
                            "threadId": child_turn.thread_id,
                            "runId": Value::Null,
                            "parentNodeId": Value::Null,
                            "rootNodeId": root_node_id,
                            "kind": "root_turn",
                            "status": "running",
                            "countsForRun": false,
                            "providerThreadId": pt_id,
                            "providerTurnId": p_turn_id,
                            "nativeItemRef": { "driver": DRIVER, "nativeId": native_turn_id, "strength": "weak" },
                            "runtimeRequestId": Value::Null,
                            "checkpointScopeId": Value::Null,
                            "startedAt": now,
                            "completedAt": Value::Null,
                        },
                    }));
                    events.push(json!({
                        "type": "provider_turn.updated",
                        "driver": DRIVER,
                        "threadId": child_turn.thread_id,
                        "providerTurn": provider_turn_json(&child_turn, "running", None, now),
                    }));
                    if let Some(prompt) = prompt_opt.filter(|p| !p.is_empty()) {
                        let prompt_nid = format!("{native_turn_id}:prompt");
                        let msg_id = ids::message_from_item(DRIVER, &prompt_nid);
                        let item_id = ids::turn_item_from_item(DRIVER, &prompt_nid);
                        let ord = child_turn.ordinal_of(&prompt_nid);
                        events.push(json!({
                            "type": "message.updated",
                            "driver": DRIVER,
                            "message": {
                                "createdBy": "agent",
                                "creationSource": "provider",
                                "id": msg_id,
                                "threadId": child_turn.thread_id,
                                "runId": Value::Null,
                                "nodeId": root_node_id,
                                "role": "user",
                                "senderThreadId": sender_thread_id,
                                "text": prompt,
                                "attachments": [],
                                "streaming": false,
                                "createdAt": now,
                                "updatedAt": now,
                            },
                        }));
                        events.push(json!({
                            "type": "turn_item.updated",
                            "driver": DRIVER,
                            "turnItem": {
                                "id": item_id,
                                "threadId": child_turn.thread_id,
                                "runId": Value::Null,
                                "nodeId": root_node_id,
                                "providerThreadId": pt_id,
                                "providerTurnId": p_turn_id,
                                "nativeItemRef": { "driver": DRIVER, "nativeId": prompt_nid, "strength": "weak" },
                                "parentItemId": Value::Null,
                                "ordinal": ord,
                                "status": "completed",
                                "title": Value::Null,
                                "startedAt": now,
                                "completedAt": now,
                                "updatedAt": now,
                                "messageId": msg_id,
                                "text": prompt,
                                "createdBy": "agent",
                                "creationSource": "provider",
                                "type": "user_message",
                                "senderThreadId": sender_thread_id,
                                "inputIntent": "turn_start",
                                "attachments": [],
                            },
                        }));
                    }
                    node.turn = child_turn;
                    node.turn_active = true;
                    self.sync_roster_ancestors(&target_sid, now, &mut events);
                }
            }
            return (events, None, recovered_calls);
        }

        if ev_type == "session.inbox.delivered"
            && let Some(node) = self.nodes.get_mut(&target_sid)
            && !node.is_subagent
            && node.pending_wake
            && node.pending_wake_inbox_id.as_deref() == data.get("inboxID").and_then(Value::as_str)
            && let Some(inbox_id) = data.get("inboxID").and_then(Value::as_str)
        {
            node.turn.native_turn_id = inbox_id.to_string();
        }

        if !self.nodes.contains_key(&target_sid) {
            return (events, None, recovered_calls);
        }

        if ev_type == "session.tool.input.started"
            && data.get("name").and_then(Value::as_str) == Some("subagent")
        {
            let raw_id = data.get("id").and_then(Value::as_str).unwrap_or("tool");
            let call_key = format!("{target_sid}:{raw_id}");
            let Some((call_snap, turn_snap)) = self.nodes.get_mut(&target_sid).map(|node| {
                let scoped_id = format!("{}{raw_id}", node.turn.tool_scope);
                let ord = node.turn.ordinal_of(&scoped_id);
                node.turn.used_subagents = true;
                let call = SubagentCallState {
                    tool_id: raw_id.to_string(),
                    native_id: scoped_id,
                    child_session_id: None,
                    prompt: String::new(),
                    title: None,
                    model: None,
                    background: false,
                    status: "running".into(),
                    started_at: now.to_string(),
                    ordinal: ord,
                };
                node.call_keys.push(call_key.clone());
                (call, node.turn.clone())
            }) else {
                return (events, None, recovered_calls);
            };
            events.extend(emit_subagent_triple(&turn_snap, &call_snap, None, now));
            self.calls.insert(
                call_key,
                SubagentRecord {
                    parent_session_id: target_sid,
                    call: call_snap,
                    child_session_id: None,
                    turn_snapshot: turn_snap,
                    pending_prompt: None,
                },
            );
            return (events, None, recovered_calls);
        }

        if ev_type == "session.tool.called" {
            let raw_id = data.get("id").and_then(Value::as_str).unwrap_or("tool");
            let call_key = format!("{target_sid}:{raw_id}");
            if let Some(rec) = self.calls.get_mut(&call_key) {
                if let Some(input) = data.get("input") {
                    if let Some(p) = input.get("prompt").and_then(Value::as_str) {
                        rec.call.prompt = p.to_string();
                    }
                    if let Some(d) = input.get("description").and_then(Value::as_str) {
                        rec.call.title = Some(d.to_string());
                    }
                    if let Some(m) = input.get("model").and_then(Value::as_str) {
                        rec.call.model = Some(m.to_string());
                    }
                    rec.call.background =
                        input.get("background").and_then(Value::as_bool) == Some(true);
                }
                let call_snap = rec.call.clone();
                let turn_snap = rec.turn_snapshot.clone();
                events.extend(emit_subagent_triple(&turn_snap, &call_snap, None, now));
                self.sync_roster_ancestors(&target_sid, now, &mut events);
                return (events, None, recovered_calls);
            }
        }

        if ev_type == "session.tool.progress" {
            let raw_id = data.get("id").and_then(Value::as_str).unwrap_or("tool");
            let call_key = format!("{target_sid}:{raw_id}");
            if self.calls.contains_key(&call_key)
                && let Some(child_id) = data
                    .get("metadata")
                    .and_then(|m| m.get("sessionID"))
                    .and_then(Value::as_str)
            {
                self.attach_child_session(&call_key, child_id, now, &mut events);
                return (events, None, recovered_calls);
            }
        }

        if ev_type == "session.tool.success" {
            let raw_id = data.get("id").and_then(Value::as_str).unwrap_or("tool");
            let call_key = format!("{target_sid}:{raw_id}");
            if self.calls.contains_key(&call_key) {
                if let Some(child_id) = data
                    .get("metadata")
                    .and_then(|m| m.get("sessionID"))
                    .and_then(Value::as_str)
                {
                    self.attach_child_session(&call_key, child_id, now, &mut events);
                }
                if data
                    .get("metadata")
                    .and_then(|m| m.get("status"))
                    .and_then(Value::as_str)
                    == Some("running")
                {
                    let needs_emit = self.calls.get_mut(&call_key).and_then(|rec| {
                        if !rec.call.background {
                            rec.call.background = true;
                            Some((rec.call.clone(), rec.turn_snapshot.clone()))
                        } else {
                            None
                        }
                    });
                    if let Some((call_snap, turn_snap)) = needs_emit {
                        events.extend(emit_subagent_triple(&turn_snap, &call_snap, None, now));
                        self.sync_roster_ancestors(&target_sid, now, &mut events);
                    }
                } else {
                    let text_out = data
                        .get("content")
                        .and_then(Value::as_array)
                        .and_then(|arr| {
                            let parts: Vec<&str> = arr
                                .iter()
                                .filter_map(|p| {
                                    (p.get("type").and_then(Value::as_str) == Some("text"))
                                        .then(|| p.get("text").and_then(Value::as_str))
                                        .flatten()
                                })
                                .collect();
                            (!parts.is_empty()).then(|| parts.join("\n"))
                        });
                    let stripped = text_out.as_deref().map(subagent_output);
                    self.settle_subagent_call(&call_key, "completed", stripped, now, &mut events);
                }
                return (events, None, recovered_calls);
            }
        }

        if ev_type == "session.step.started"
            && let (Some(pid), Some(mid)) = (
                data.get("model")
                    .and_then(|m| m.get("providerID"))
                    .and_then(Value::as_str),
                data.get("model")
                    .and_then(|m| m.get("id"))
                    .and_then(Value::as_str),
            )
            && let Some(node) = self.nodes.get_mut(&target_sid)
        {
            let reported = format!("{pid}/{mid}");
            let cur = node.provider_thread["nativeMetadata"]["modelSelection"]["model"]
                .as_str()
                .unwrap_or("");
            if !cur.is_empty() && cur != reported {
                node.provider_thread["nativeMetadata"]["modelSelection"]["model"] = json!(reported);
                node.provider_thread["updatedAt"] = json!(now);
                events.push(json!({
                    "type": "provider_thread.updated",
                    "driver": DRIVER,
                    "providerThread": node.provider_thread.clone(),
                    "pendingBackgroundWork": node.published_pbw,
                }));
            }
        }

        let is_sub = self.nodes.get(&target_sid).is_some_and(|n| n.is_subagent);
        let had_pending = !self.pending_requests.is_empty();
        let (batch, done, newly_recovered) = {
            let Some(node) = self.nodes.get_mut(&target_sid) else {
                return (events, None, recovered_calls);
            };
            let prev_cm = node.turn.recovered_code_mode_calls.len();
            let (batch, done) = translate_stream_event(
                event,
                &mut node.turn,
                &mut self.pending_requests,
                uuid,
                now,
            );
            let recovered = if prev_cm < node.turn.recovered_code_mode_calls.len() {
                node.turn.recovered_code_mode_calls[prev_cm..]
                    .iter()
                    .map(|(tool_name, args)| {
                        (
                            node.turn.thread_id.clone(),
                            node.turn.provider_turn_id.clone(),
                            tool_name.clone(),
                            args.clone(),
                        )
                    })
                    .collect()
            } else {
                Vec::new()
            };
            if !is_sub
                && ev_type == "session.text.ended"
                && let Some(ti) = batch.iter().find(|e| {
                    e.get("turnItem")
                        .and_then(|t| t.get("type"))
                        .and_then(Value::as_str)
                        == Some("assistant_message")
                })
                && let (Some(nid), Some(sat), Some(txt), Some(ord)) = (
                    ti["turnItem"]["nativeItemRef"]["nativeId"].as_str(),
                    ti["turnItem"]["startedAt"].as_str(),
                    ti["turnItem"]["text"].as_str(),
                    ti["turnItem"]["ordinal"].as_u64(),
                )
            {
                node.last_completed_text =
                    Some((nid.to_string(), sat.to_string(), txt.to_string(), ord));
            }
            (batch, done, recovered)
        };
        recovered_calls.extend(newly_recovered);
        let has_pending = !self.pending_requests.is_empty();

        if let Some(status) = done {
            if is_sub {
                events.extend(batch);
                let pbw_after = {
                    if let Some(node) = self.nodes.get_mut(&target_sid) {
                        node.turn_active = false;
                        node.pending_wake = false;
                        node.pending_wake_inbox_id = None;
                    }
                    self.has_background(&target_sid)
                };
                if pbw_after {
                    if let Some(node) = self.nodes.get_mut(&target_sid) {
                        node.provider_thread["status"] = json!("idle");
                        node.provider_thread["updatedAt"] = json!(now);
                        node.published_pbw = true;
                        events.push(json!({
                            "type": "provider_thread.updated",
                            "driver": DRIVER,
                            "providerThread": node.provider_thread.clone(),
                            "pendingBackgroundWork": true,
                        }));
                    }
                } else {
                    self.sync_roster_ancestors(&target_sid, now, &mut events);
                }
                return (events, None, recovered_calls);
            }
            if let Some(term_ev) = batch.last()
                && term_ev.get("threadDisposition").is_some()
            {
                for ev in &batch[..batch.len() - 1] {
                    events.push(ev.clone());
                }
                let pbw = {
                    if let Some(root) = self.nodes.get_mut(&target_sid) {
                        root.turn_active = false;
                        root.pending_wake = false;
                        root.pending_wake_inbox_id = None;
                    }
                    self.has_background(&target_sid)
                };
                if let Some(root) = self.nodes.get_mut(&target_sid) {
                    root.provider_thread["status"] = json!("idle");
                    root.provider_thread["updatedAt"] = json!(now);
                    root.published_pbw = pbw;
                    events.push(json!({
                        "type": "provider_thread.updated",
                        "driver": DRIVER,
                        "providerThread": root.provider_thread.clone(),
                        "pendingBackgroundWork": pbw,
                    }));
                }
                events.push(json!({
                    "type": "provider_session.updated",
                    "driver": DRIVER,
                    "providerSession": self.make_session("ready", None, now),
                }));
                events.push(term_ev.clone());
                return (events, Some(status), recovered_calls);
            }
        }
        events.extend(batch);
        if !had_pending && has_pending {
            events.push(json!({
                "type": "provider_session.updated",
                "driver": DRIVER,
                "providerSession": self.make_session("waiting", None, now),
            }));
        } else if had_pending && !has_pending {
            events.push(json!({
                "type": "provider_session.updated",
                "driver": DRIVER,
                "providerSession": self.make_session("running", None, now),
            }));
        }
        (events, done, recovered_calls)
    }

    pub fn on_stream_disconnected(&mut self, now: &str) -> Vec<Value> {
        let mut events = Vec::new();
        let Some(root_sid) = self.active_root_session_id.clone() else {
            return events;
        };
        let root_active = self.nodes.get(&root_sid).is_some_and(|n| n.turn_active);
        if !root_active {
            if !self.suppress_connecting_on_exit {
                events.push(json!({
                    "type": "provider_session.updated",
                    "driver": DRIVER,
                    "providerSession": self.make_session("ready", Some("connecting"), now),
                }));
            }
            return events;
        }
        let running_connecting = self.make_session("running", Some("connecting"), now);
        events.push(json!({
            "type": "provider_session.updated",
            "driver": DRIVER,
            "providerSession": running_connecting,
        }));
        let (pt_snapshot, term_ev, pt_turn_ev) = {
            let Some(root) = self.nodes.get_mut(&root_sid) else {
                return events;
            };
            let turn = &mut root.turn;
            let mut open_blocks: Vec<_> = turn.texts.drain().map(|(_, b)| b).collect();
            if open_blocks.is_empty()
                && let Some((native_id, started_at, text, ord)) = root.last_completed_text.take()
            {
                let node_id = ids::node_from_item(DRIVER, &native_id);
                let item_id = ids::turn_item_from_item(DRIVER, &native_id);
                let msg_id = ids::message_from_item(DRIVER, &native_id);
                events.push(json!({
                    "type": "node.updated",
                    "driver": DRIVER,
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
                        "nativeItemRef": { "driver": DRIVER, "nativeId": native_id, "strength": "strong" },
                        "runtimeRequestId": Value::Null,
                        "checkpointScopeId": Value::Null,
                        "startedAt": started_at,
                        "completedAt": now,
                    },
                }));
                events.push(json!({
                    "type": "message.updated",
                    "driver": DRIVER,
                    "message": {
                        "id": msg_id,
                        "threadId": turn.thread_id,
                        "runId": turn.run_id,
                        "nodeId": node_id,
                        "role": "assistant",
                        "text": text,
                        "attachments": [],
                        "streaming": false,
                        "createdBy": "agent",
                        "creationSource": "provider",
                        "createdAt": started_at,
                        "updatedAt": now,
                    },
                }));
                events.push(json!({
                    "type": "turn_item.updated",
                    "driver": DRIVER,
                    "turnItem": {
                        "id": item_id,
                        "threadId": turn.thread_id,
                        "runId": turn.run_id,
                        "nodeId": node_id,
                        "providerThreadId": turn.provider_thread_id,
                        "providerTurnId": turn.provider_turn_id,
                        "nativeItemRef": { "driver": DRIVER, "nativeId": native_id, "strength": "strong" },
                        "parentItemId": Value::Null,
                        "ordinal": ord,
                        "title": Value::Null,
                        "type": "assistant_message",
                        "messageId": msg_id,
                        "text": text,
                        "streaming": false,
                        "status": "completed",
                        "startedAt": started_at,
                        "completedAt": now,
                        "updatedAt": now,
                    },
                }));
            }
            for block in open_blocks.drain(..) {
                if !block.text.is_empty() {
                    let node_id = ids::node_from_item(DRIVER, &block.native_id);
                    let item_id = ids::turn_item_from_item(DRIVER, &block.native_id);
                    let msg_id = ids::message_from_item(DRIVER, &block.native_id);
                    let ord = turn.ordinal_of(&block.native_id);
                    events.push(json!({
                        "type": "node.updated",
                        "driver": DRIVER,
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
                            "nativeItemRef": { "driver": DRIVER, "nativeId": block.native_id, "strength": "strong" },
                            "runtimeRequestId": Value::Null,
                            "checkpointScopeId": Value::Null,
                            "startedAt": block.started_at,
                            "completedAt": now,
                        },
                    }));
                    events.push(json!({
                        "type": "message.updated",
                        "driver": DRIVER,
                        "message": {
                            "id": msg_id,
                            "threadId": turn.thread_id,
                            "runId": turn.run_id,
                            "nodeId": node_id,
                            "role": "assistant",
                            "text": block.text,
                            "attachments": [],
                            "streaming": false,
                            "createdBy": "agent",
                            "creationSource": "provider",
                            "createdAt": block.started_at,
                            "updatedAt": now,
                        },
                    }));
                    events.push(json!({
                        "type": "turn_item.updated",
                        "driver": DRIVER,
                        "turnItem": {
                            "id": item_id,
                            "threadId": turn.thread_id,
                            "runId": turn.run_id,
                            "nodeId": node_id,
                            "providerThreadId": turn.provider_thread_id,
                            "providerTurnId": turn.provider_turn_id,
                            "nativeItemRef": { "driver": DRIVER, "nativeId": block.native_id, "strength": "strong" },
                            "parentItemId": Value::Null,
                            "ordinal": ord,
                            "title": Value::Null,
                            "type": "assistant_message",
                            "messageId": msg_id,
                            "text": block.text,
                            "streaming": false,
                            "status": "completed",
                            "startedAt": block.started_at,
                            "completedAt": now,
                            "updatedAt": now,
                        },
                    }));
                }
            }
            let open_tools: Vec<_> = turn.tools.drain().map(|(_, t)| t).collect();
            for tool in open_tools {
                let node_id = ids::node_from_item(DRIVER, &tool.id);
                let item_id = ids::turn_item_from_item(DRIVER, &tool.id);
                let cmd = tool
                    .input
                    .get("command")
                    .and_then(Value::as_str)
                    .unwrap_or("{}");
                events.push(json!({
                    "type": "node.updated",
                    "driver": DRIVER,
                    "node": {
                        "id": node_id,
                        "threadId": turn.thread_id,
                        "runId": turn.run_id,
                        "parentNodeId": turn.root_node_id,
                        "rootNodeId": turn.root_node_id,
                        "kind": "tool_call",
                        "status": "failed",
                        "countsForRun": false,
                        "providerThreadId": turn.provider_thread_id,
                        "providerTurnId": turn.provider_turn_id,
                        "nativeItemRef": { "driver": DRIVER, "nativeId": tool.id, "strength": "strong" },
                        "runtimeRequestId": Value::Null,
                        "checkpointScopeId": Value::Null,
                        "startedAt": tool.started_at,
                        "completedAt": now,
                    },
                }));
                events.push(json!({
                    "type": "turn_item.updated",
                    "driver": DRIVER,
                    "turnItem": {
                        "id": item_id,
                        "threadId": turn.thread_id,
                        "runId": turn.run_id,
                        "nodeId": node_id,
                        "providerThreadId": turn.provider_thread_id,
                        "providerTurnId": turn.provider_turn_id,
                        "nativeItemRef": { "driver": DRIVER, "nativeId": tool.id, "strength": "strong" },
                        "parentItemId": Value::Null,
                        "ordinal": tool.ordinal,
                        "title": Value::Null,
                        "type": "command_execution",
                        "input": cmd,
                        "output": "Command cancelled",
                        "status": "failed",
                        "startedAt": tool.started_at,
                        "completedAt": now,
                        "updatedAt": now,
                    },
                }));
            }
            let pt_turn_ev = json!({
                "type": "provider_turn.updated",
                "driver": DRIVER,
                "threadId": turn.thread_id,
                "providerTurn": provider_turn_json(turn, "interrupted", Some(now), now),
            });
            root.provider_thread["status"] = json!("idle");
            root.provider_thread["updatedAt"] = json!(now);
            let pt_snapshot = json!({
                "type": "provider_thread.updated",
                "driver": DRIVER,
                "providerThread": root.provider_thread.clone(),
                "pendingBackgroundWork": false,
            });
            let term_ev = json!({
                "type": "turn.terminal",
                "driver": DRIVER,
                "providerThreadId": turn.provider_thread_id,
                "providerTurnId": turn.provider_turn_id,
                "runOrdinal": turn.run_ordinal,
                "threadDisposition": "reusable",
                "status": "interrupted",
                "failure": Value::Null,
            });
            root.turn_active = false;
            (pt_snapshot, term_ev, pt_turn_ev)
        };
        events.push(pt_turn_ev);
        events.push(pt_snapshot);
        events.push(json!({
            "type": "provider_session.updated",
            "driver": DRIVER,
            "providerSession": self.make_session("ready", Some("connecting"), now),
        }));
        events.push(term_ev);
        events.push(json!({
            "type": "provider_session.updated",
            "driver": DRIVER,
            "providerSession": self.make_session("ready", None, now),
        }));
        events
    }

    fn sessions_of(&self, root_id: &str) -> Vec<String> {
        let mut out = vec![root_id.to_string()];
        let mut stack = vec![root_id.to_string()];
        while let Some(sid) = stack.pop() {
            let mut children = Vec::new();
            if let Some(node) = self.nodes.get(&sid) {
                for ck in &node.call_keys {
                    if let Some(rec) = self.calls.get(ck)
                        && let Some(cid) = &rec.child_session_id
                    {
                        children.push(cid.clone());
                    }
                }
            }
            for (nid, n) in &self.nodes {
                if n.parent_session_id.as_deref() == Some(sid.as_str()) {
                    children.push(nid.clone());
                }
            }
            for cid in children {
                if !out.contains(&cid) {
                    out.push(cid.clone());
                    stack.push(cid);
                }
            }
        }
        out
    }

    fn has_background(&self, sid: &str) -> bool {
        for s in self.sessions_of(sid) {
            let Some(node) = self.nodes.get(&s) else {
                continue;
            };
            if node.pending_wake {
                return true;
            }
            if (node.is_subagent || s != sid) && node.turn_active {
                return true;
            }
            for ck in &node.call_keys {
                if let Some(rec) = self.calls.get(ck)
                    && rec.call.background
                    && matches!(rec.call.status.as_str(), "pending" | "running")
                {
                    return true;
                }
            }
        }
        false
    }

    fn pending_tasks_for(&self, sid: &str) -> Vec<Value> {
        let mut tasks = Vec::new();
        for s in self.sessions_of(sid) {
            let Some(node) = self.nodes.get(&s) else {
                continue;
            };
            for ck in &node.call_keys {
                if let Some(rec) = self.calls.get(ck)
                    && rec.call.background
                    && matches!(rec.call.status.as_str(), "pending" | "running")
                {
                    let child_tid = rec
                        .child_session_id
                        .as_deref()
                        .map(|cid| subagent_child_thread_id(&self.instance_id, cid));
                    tasks.push(build_pending_subagent_task(
                        &rec.call.native_id,
                        rec.call.title.as_deref(),
                        child_tid.as_deref(),
                    ));
                }
            }
        }
        tasks
    }

    fn sync_roster(&mut self, sid: &str, now: &str, events: &mut Vec<Value>) {
        let pbw = self.has_background(sid);
        let tasks = self.pending_tasks_for(sid);
        let Some(node) = self.nodes.get_mut(sid) else {
            return;
        };
        let current = node
            .provider_thread
            .get("pendingBackgroundTasks")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if node.published_pbw == pbw && current == tasks {
            return;
        }
        node.published_pbw = pbw;
        node.provider_thread["pendingBackgroundTasks"] = json!(tasks);
        node.provider_thread["updatedAt"] = json!(now);
        events.push(json!({
            "type": "provider_thread.updated",
            "driver": DRIVER,
            "providerThread": node.provider_thread.clone(),
            "pendingBackgroundWork": pbw,
        }));
    }

    fn sync_roster_ancestors(&mut self, sid: &str, now: &str, events: &mut Vec<Value>) {
        let mut cur = Some(sid.to_string());
        while let Some(id) = cur {
            self.sync_roster(&id, now, events);
            cur = self
                .nodes
                .get(&id)
                .and_then(|n| n.parent_session_id.clone());
        }
    }

    fn attach_child_session(
        &mut self,
        call_key: &str,
        child_id: &str,
        now: &str,
        events: &mut Vec<Value>,
    ) {
        if self
            .calls
            .get(call_key)
            .and_then(|r| r.child_session_id.as_ref())
            .is_some()
        {
            return;
        }
        let info = self.announced.remove(child_id);
        let Some(rec) = self.calls.get_mut(call_key) else {
            return;
        };
        let parent_sid = rec.parent_session_id.clone();
        if let Some(m) = info.as_ref().and_then(|i| i.model.clone()) {
            rec.call.model = Some(m);
        }
        if rec.call.title.is_none() {
            rec.call.title = info.as_ref().and_then(|i| i.title.clone());
        }
        rec.child_session_id = Some(child_id.to_string());
        rec.call.child_session_id = Some(child_id.to_string());
        let parent_node_id = ids::node_from_item(DRIVER, &rec.call.native_id);
        let child_thread_id = subagent_child_thread_id(&self.instance_id, child_id);
        let child_pt_id = subagent_provider_thread_id(&self.instance_id, child_id);
        let parent_app_thread = self
            .nodes
            .get(&parent_sid)
            .map(|n| n.app_thread.clone())
            .unwrap_or_else(|| json!({}));
        let parent_model_sel = self
            .nodes
            .get(&parent_sid)
            .map(|n| n.provider_thread["nativeMetadata"]["modelSelection"].clone())
            .filter(|v| v.is_object())
            .unwrap_or_else(|| json!({ "instanceId": self.instance_id, "model": "" }));
        let model_str = rec
            .call
            .model
            .clone()
            .or_else(|| {
                parent_app_thread["modelSelection"]["model"]
                    .as_str()
                    .map(String::from)
            })
            .unwrap_or_default();
        let mut child_model_sel = parent_model_sel;
        child_model_sel["model"] = json!(model_str);
        let title = rec
            .call
            .title
            .clone()
            .unwrap_or_else(|| format!("Subagent {}", rec.call.ordinal));
        let child_app_thread = build_subagent_app_thread(
            &parent_app_thread,
            &child_thread_id,
            &parent_node_id,
            &child_pt_id,
            &self.instance_id,
            &model_str,
            &title,
            now,
        );
        let child_pt = build_child_provider_thread(
            &child_pt_id,
            &self.provider_session_id,
            &self.instance_id,
            &child_thread_id,
            &parent_node_id,
            child_id,
            child_model_sel,
            now,
        );
        let call_snap = rec.call.clone();
        let turn_snap = rec.turn_snapshot.clone();
        rec.pending_prompt = Some(call_snap.prompt.clone());

        events.push(json!({
            "type": "app_thread.created",
            "driver": DRIVER,
            "appThread": child_app_thread,
        }));
        events.push(json!({
            "type": "provider_thread.updated",
            "driver": DRIVER,
            "providerThread": child_pt,
            "pendingBackgroundWork": false,
        }));
        events.extend(emit_subagent_triple(&turn_snap, &call_snap, None, now));

        let mut placeholder_turn = ActiveTurnState::new(
            child_thread_id,
            None,
            String::new(),
            child_pt_id,
            String::new(),
            now.to_string(),
            turn_snap.context_window,
        );
        placeholder_turn.instance_id = self.instance_id.clone();
        placeholder_turn.tool_scope = format!("{child_id}:");
        placeholder_turn.is_subagent = true;
        placeholder_turn.provider_session_id = self.provider_session_id.clone();
        placeholder_turn.known_answering_requests = self.known_answering_requests.clone();

        self.nodes.insert(
            child_id.to_string(),
            SessionNode {
                app_thread: child_app_thread,
                provider_thread: child_pt,
                turn: placeholder_turn,
                turn_active: false,
                is_subagent: true,
                parent_session_id: Some(parent_sid.clone()),
                owner_call_key: Some(call_key.to_string()),
                child_turns: 0,
                pending_wake: false,
                pending_wake_inbox_id: None,
                published_pbw: false,
                call_keys: Vec::new(),
                pending_steer_queue: Vec::new(),
                last_completed_text: None,
            },
        );
        self.sync_roster_ancestors(&parent_sid, now, events);
    }

    fn settle_subagent_call(
        &mut self,
        call_key: &str,
        status: &str,
        result: Option<&str>,
        now: &str,
        events: &mut Vec<Value>,
    ) {
        let Some((parent_sid, child_sid, call_snap, turn_snap)) =
            self.calls.get_mut(call_key).and_then(|rec| {
                if !matches!(rec.call.status.as_str(), "pending" | "running") {
                    return None;
                }
                rec.call.status = status.to_string();
                Some((
                    rec.parent_session_id.clone(),
                    rec.child_session_id.clone(),
                    rec.call.clone(),
                    rec.turn_snapshot.clone(),
                ))
            })
        else {
            return;
        };
        if let Some(parent) = self.nodes.get_mut(&parent_sid) {
            parent.call_keys.retain(|k| k != call_key);
        }
        if let Some(cid) = child_sid {
            let pbw = self.has_background(&cid);
            if let Some(child) = self.nodes.get_mut(&cid)
                && (child.provider_thread["status"] != "idle" || child.published_pbw != pbw)
            {
                child.provider_thread["status"] = json!("idle");
                child.provider_thread["updatedAt"] = json!(now);
                child.published_pbw = pbw;
                events.push(json!({
                    "type": "provider_thread.updated",
                    "driver": DRIVER,
                    "providerThread": child.provider_thread.clone(),
                    "pendingBackgroundWork": pbw,
                }));
            }
        }
        events.extend(emit_subagent_triple(&turn_snap, &call_snap, result, now));
        self.sync_roster_ancestors(&parent_sid, now, events);
    }
}

#[allow(clippy::too_many_arguments)]
fn make_session_json(
    provider_session_id: &str,
    instance_id: &str,
    status: &str,
    cwd: &str,
    model_name: &str,
    capabilities: &Value,
    created_at: &str,
    updated_at: &str,
    startup_phase: Option<&str>,
) -> Value {
    let mut s = json!({
        "id": provider_session_id,
        "driver": DRIVER,
        "providerInstanceId": instance_id,
        "status": status,
        "cwd": cwd,
        "model": model_name,
        "capabilities": capabilities,
        "createdAt": created_at,
        "updatedAt": updated_at,
        "lastError": Value::Null,
    });
    if let Some(phase) = startup_phase {
        s["startupPhase"] = json!(phase);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_nested_child_ownership_and_emits_disconnect_settlement() {
        let now = "1970-01-01T00:00:00.002Z";
        let mut tree = OpenCodeSessionTree::new(
            "opencode".into(),
            "ps-1".into(),
            "/work".into(),
            "opencode/big-pickle".into(),
            Vec::new(),
            now.into(),
        );
        let pt = tree.build_provider_thread(
            "ses_root",
            "thread-root",
            json!({ "instanceId": "opencode", "model": "opencode/big-pickle" }),
            now,
        );
        tree.register_root_thread(
            "ses_root",
            pt,
            json!({
                "id": "thread-root",
                "projectId": "proj-1",
                "modelSelection": { "instanceId": "opencode", "model": "opencode/big-pickle" },
                "runtimeMode": "full-access",
                "interactionMode": "default",
            }),
            now,
        );
        let start = tree.start_turn(
            "ses_root",
            &json!({
                "threadId": "thread-root",
                "runId": "run-1",
                "runOrdinal": 1,
                "attemptId": "run-attempt:1",
                "rootNodeId": "node-root",
            }),
            None,
            false,
            now,
        );
        assert_eq!(start.len(), 3);
        assert_eq!(start[0]["type"], "provider_turn.updated");
        assert_eq!(start[1]["type"], "provider_thread.updated");
        assert_eq!(start[2]["type"], "provider_session.updated");

        let disc = tree.on_stream_disconnected(now);
        assert_eq!(
            disc.last()
                .and_then(|v| v["providerSession"]["status"].as_str()),
            Some("ready")
        );
        assert!(
            disc.iter()
                .any(|v| v["type"] == "turn.terminal" && v["status"] == "interrupted")
        );
    }

    #[test]
    fn backgrounds_command_only_after_steer_accepted_and_shell_started() {
        let now = "2026-12-30T00:00:00.000Z";
        let mut tree = OpenCodeSessionTree::new(
            "opencode".into(),
            "ps-1".into(),
            "/work".into(),
            "opencode/big-pickle".into(),
            Vec::new(),
            now.into(),
        );
        let pt = tree.build_provider_thread(
            "ses_root",
            "thread-root",
            json!({ "instanceId": "opencode", "model": "opencode/big-pickle" }),
            now,
        );
        tree.register_root_thread(
            "ses_root",
            pt,
            json!({
                "id": "thread-root",
                "projectId": "proj-1",
                "modelSelection": { "instanceId": "opencode", "model": "opencode/big-pickle" },
                "runtimeMode": "full-access",
                "interactionMode": "default",
            }),
            now,
        );
        tree.start_turn(
            "ses_root",
            &json!({
                "threadId": "thread-root",
                "runId": "run-1",
                "runOrdinal": 1,
                "attemptId": "run-attempt:1",
                "rootNodeId": "node-root",
            }),
            None,
            false,
            now,
        );
        let _ = tree.on_sse_event(
            &SseStreamEvent::Event(json!({
                "type": "session.execution.started",
                "data": { "sessionID": "ses_root" }
            })),
            &|| "u1".to_string(),
            now,
        );
        assert!(tree.on_steer_sent("ses_root", "steer-1").is_some());
        assert!(!tree.needs_background_for_steer("ses_root"));
        assert!(!tree.on_steer_accepted("ses_root", "steer-1"));
        let _ = tree.on_sse_event(
            &SseStreamEvent::Event(json!({
                "type": "session.tool.input.started",
                "data": { "sessionID": "ses_root", "id": "call-1", "name": "shell" }
            })),
            &|| "u2".to_string(),
            now,
        );
        assert!(!tree.needs_background_for_steer("ses_root"));
        let _ = tree.on_sse_event(
            &SseStreamEvent::Event(json!({
                "type": "session.tool.progress",
                "data": { "sessionID": "ses_root", "id": "call-1", "metadata": { "shellID": "sh_1" } }
            })),
            &|| "u3".to_string(),
            now,
        );
        assert!(tree.needs_background_for_steer("ses_root"));
    }
}
