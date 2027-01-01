use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};

mod continuation;
mod goals;
mod items;
mod wake;
pub(crate) use goals::{GoalAction, goal_from_codex};
mod failures;
mod stream;
mod usage;

use crate::{
    capabilities::codex_provider_capabilities,
    coalescer::{ProviderTextDeltaCoalescer, TextStream},
    host::{HostScript, HostSession, HostTurn},
    ids, mcp_elicitation,
    replay::ReplayTranscript,
};

const DRIVER: &str = "codex";
pub(crate) const TS: &str = "1970-01-01T00:00:00.002Z";

#[derive(Clone)]
struct SubagentState {
    native_thread_id: String,
    root_subagent_node_id: String,
    app_thread_id: String,
    provider_thread_id: String,
    subagent_id: String,
    subagent_turn_item_id: String,
    subagent_turn_item_ordinal: u64,
    subagent_native_id: String,
    subagent_native_item_id: String,
    subagent_title: Option<String>,
    subagent_prompt: String,
    subagent_model: Option<String>,
    subagent_reasoning_effort: Option<String>,
    is_collab: bool,
    subagent_status: String,
    subagent_result: Option<String>,
    subagent_progress: Option<String>,
    subagent_started_at: String,
    subagent_completed_at: Option<String>,
    child_root_node_id: String,
    parent_thread_id: String,
    parent_run_id: Option<String>,
    parent_node_id: String,
    parent_provider_turn_id: String,
    turn_id: Option<String>,
    native_turn_id: Option<String>,
    turn_ordinal: u64,
    next_item_ordinal: u64,
    item_ordinals: HashMap<String, u64>,
    item_started_at: HashMap<String, String>,
    has_subagents: bool,
    forked_from_provider_thread_id: String,
    forked_from_provider_turn_id: String,
    emitted_user_messages: HashSet<String>,
    skip_prompt_echo: Option<String>,
}

/// Emits exact `ProviderAdapterEvent` wire JSON matching Node's `CodexAdapter.ts`
/// field-for-field, including `ProviderTextDeltaCoalescer` behavior.
pub struct CodexExactEmitter {
    items: items::ItemWork,
    model: String,
    session_id: String,
    host: HostScript,
    /// The `startTurn` the current turn runs for.
    turn: HostTurn,
    cwd: String,
    app_thread_id: String,
    provider_thread_id: String,
    root_native_thread_id: Option<String>,
    run_ordinal: u64,
    turn_id: String,
    native_turn_id: String,
    next_item_ordinal: u64,
    /// Per native thread.
    usage: HashMap<String, usage::ThreadUsage>,
    /// When Codex says the current turn began, where it has said.
    turn_started_at: Option<i64>,
    /// The next MCP approval can be kept for the project.
    project_approval: bool,
    /// The completed root turn a next-prompt suggestion may follow.
    suggest_after: Option<String>,
    /// The native thread the latest `turn/start` named.
    turn_thread: String,
    root_has_subagents: bool,
    goals: goals::Goals,
    coalescer: ProviderTextDeltaCoalescer,
    reasoning: ProviderTextDeltaCoalescer,
    plans: ProviderTextDeltaCoalescer,
    /// Reasoning parts in the order they appeared.
    reasoning_parts: Vec<stream::ReasoningPart>,
    message_phases: HashMap<String, String>,
    async_messages: HashSet<String>,
    /// Per native turn: its final answers, and the texts already shown.
    final_messages: HashMap<String, Vec<String>>,
    completed_answers: HashMap<String, HashSet<String>>,
    latest_message: HashMap<String, String>,
    plan_ids: HashMap<String, String>,
    /// Native turns that ended without completing.
    stopped_turns: HashSet<String>,
    flushes: Vec<TextStream>,
    failures: failures::Failures,
    continuation: continuation::Continuation,
    starting_mcps: HashSet<String>,
    reported_startup_phase: Option<String>,
    app_thread_known: bool,
    resuming: bool,
    saw_revert: bool,
    in_turn: bool,
    rerouted_turn_models: HashMap<String, String>,
    rerouted_threads: HashSet<String>,
    pending_steers: HashSet<String>,
    item_started_at: HashMap<String, String>,
    item_ordinals: HashMap<String, u64>,
    active_commands: Vec<(String, String, String, u64)>,
    /// Commands still running when their turn completed: their end wakes Codex.
    late_commands: HashSet<String>,
    /// Wake-ups to ask the server for, not yet taken.
    wakes: Vec<wake::Wake>,
    file_change_items: HashMap<String, (String, String, Value)>,
    subagents: HashMap<String, SubagentState>,
    warnings: Vec<String>,
    child_reads: Vec<String>,
    pub(crate) instance_id: String,
}

impl CodexExactEmitter {
    pub fn new(transcript: &ReplayTranscript, mut host: HostScript) -> Self {
        let session = host.next_session().unwrap_or_default();
        let turn = host.peek_turn().cloned().unwrap_or_default();
        let model = transcript
            .header
            .metadata
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("gpt-6-luna")
            .to_string();
        Self::build(model, session, turn, host)
    }

    /// A translator for a running session: the host pushes each turn as it starts it.
    pub(crate) fn live(model: String, session: HostSession, host: HostScript) -> Self {
        let turn = HostTurn {
            thread_id: session.thread_id.clone(),
            ..HostTurn::default()
        };
        let mut translator = Self::build(model, session, turn, host);
        // Which app thread a native one belongs to is not known until it is started or loaded.
        translator.app_thread_known = false;
        translator
    }

    /// Node learns a new or forked thread's model only when Codex reports its
    /// settings, so its turns name none until then, as after a reroute.
    pub(crate) fn model_unreported(&mut self, native: &str) {
        self.rerouted_threads.insert(native.to_string());
    }

    pub(crate) fn set_app_thread_known(&mut self) -> Vec<Value> {
        self.app_thread_known = true;
        self.report_startup_phase()
    }

    pub(crate) fn host_mut(&mut self) -> &mut HostScript {
        &mut self.host
    }

    /// Native ids of new subagent threads whose model is not known yet.
    pub(crate) fn take_child_reads(&mut self) -> Vec<String> {
        std::mem::take(&mut self.child_reads)
    }

    /// `resumeThread` shows the thread as resuming until Codex answers.
    pub(crate) fn set_resuming(&mut self, resuming: bool) -> Vec<Value> {
        // Loading a thread is also how Ocean says whose it is.
        self.app_thread_known = true;
        self.resuming = resuming;
        self.report_startup_phase()
    }

    /// The model Codex reported for a subagent thread after it was created.
    pub(crate) fn set_child_model(
        &mut self,
        native_thread_id: &str,
        model: &str,
        effort: Option<&str>,
    ) -> Vec<Value> {
        let Some(mut subagent) = self.subagents.get(native_thread_id).cloned() else {
            return Vec::new();
        };
        let effort = effort.map(String::from);
        if subagent.subagent_model.as_deref() == Some(model)
            && subagent.subagent_reasoning_effort == effort
        {
            return Vec::new();
        }
        subagent.subagent_model = Some(model.to_string());
        subagent.subagent_reasoning_effort = effort;
        let event = self.subagent_event(&subagent);
        self.subagents
            .insert(native_thread_id.to_string(), subagent);
        vec![event]
    }

    fn build(model: String, session: HostSession, turn: HostTurn, host: HostScript) -> Self {
        Self {
            items: items::ItemWork::default(),
            child_reads: Vec::new(),
            instance_id: DRIVER.to_string(),
            model,
            session_id: session.provider_session_id,
            cwd: session.cwd,
            app_thread_id: session.thread_id,
            provider_thread_id: turn.provider_thread_id.clone(),
            root_native_thread_id: None,
            run_ordinal: turn.run_ordinal.max(1),
            turn,
            host,
            turn_id: String::new(),
            native_turn_id: String::new(),
            next_item_ordinal: 101,
            usage: HashMap::new(),
            turn_started_at: None,
            project_approval: false,
            suggest_after: None,
            turn_thread: String::new(),
            root_has_subagents: false,
            goals: goals::Goals::default(),
            coalescer: ProviderTextDeltaCoalescer::new(TextStream::Message.interval_ms()),
            reasoning: ProviderTextDeltaCoalescer::new(TextStream::Reasoning.interval_ms()),
            plans: ProviderTextDeltaCoalescer::new(TextStream::Plan.interval_ms()),
            reasoning_parts: Vec::new(),
            message_phases: HashMap::new(),
            async_messages: HashSet::new(),
            final_messages: HashMap::new(),
            completed_answers: HashMap::new(),
            latest_message: HashMap::new(),
            plan_ids: HashMap::new(),
            stopped_turns: HashSet::new(),
            flushes: Vec::new(),
            failures: failures::Failures::default(),
            continuation: continuation::Continuation::default(),
            starting_mcps: HashSet::new(),
            reported_startup_phase: None,
            app_thread_known: true,
            resuming: false,
            saw_revert: false,
            in_turn: false,
            rerouted_turn_models: HashMap::new(),
            rerouted_threads: HashSet::new(),
            pending_steers: HashSet::new(),
            item_started_at: HashMap::new(),
            item_ordinals: HashMap::new(),
            active_commands: Vec::new(),
            late_commands: HashSet::new(),
            wakes: Vec::new(),
            file_change_items: HashMap::new(),
            subagents: HashMap::new(),
            warnings: Vec::new(),
        }
    }

    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    fn current_run_id(&self) -> String {
        self.turn.run_id.clone()
    }

    fn current_root_node_id(&self) -> String {
        self.turn.root_node_id.clone()
    }

    pub(crate) fn app_thread_id(&self) -> &str {
        &self.app_thread_id
    }

    pub(crate) fn take_wakes(&mut self) -> Vec<wake::Wake> {
        std::mem::take(&mut self.wakes)
    }

    fn current_run_attempt_id(&self) -> String {
        self.turn.attempt_id.clone()
    }

    pub fn replay_exact(&mut self, transcript: &ReplayTranscript) -> Vec<Value> {
        let mut out = Vec::new();
        for entry in &transcript.entries {
            match entry {
                crate::replay::ReplayTranscriptEntry::ExpectOutbound { frame, .. } => {
                    out.extend(self.handle_outbound(frame));
                }
                crate::replay::ReplayTranscriptEntry::EmitInbound { frame, .. } => {
                    out.extend(self.handle_frame(frame));
                }
                crate::replay::ReplayTranscriptEntry::RuntimeExit { .. } => {
                    self.app_thread_known = false;
                    self.resuming = false;
                    self.saw_revert = false;
                    self.starting_mcps.clear();
                    self.reported_startup_phase = None;
                    self.in_turn = false;
                    self.active_commands.clear();
                }
                _ => {}
            }
        }
        out
    }

    /// The startup phase last reported, and the thread it belongs to.
    pub(crate) fn startup_phase(&self) -> Option<(&str, &str)> {
        let phase = self.reported_startup_phase.as_deref()?;
        Some((phase, &self.app_thread_id))
    }

    fn report_startup_phase(&mut self) -> Vec<Value> {
        let next_phase = if self.resuming {
            Some("resume".to_string())
        } else if self.app_thread_known && !self.starting_mcps.is_empty() {
            Some("mcp".to_string())
        } else {
            None
        };
        if next_phase != self.reported_startup_phase {
            self.reported_startup_phase = next_phase.clone();
            vec![self.session_event(next_phase.as_deref())]
        } else {
            Vec::new()
        }
    }

    /// The turn's first news, and the thread's goal if it changed.
    fn turn_running(&mut self, thread: &str) -> Vec<Value> {
        let turn = self.base_turn_obj("running", None);
        let mut out = vec![json!({
            "type": "provider_turn.updated",
            "driver": DRIVER,
            "threadId": self.app_thread_id,
            "providerTurn": Value::Object(turn),
        })];
        // Node keeps the record the turn was asked with, even a continued one's.
        if !self.turn.provider_thread.is_null() {
            self.set_thread_record(self.turn.provider_thread.clone());
        }
        out.extend(self.publish_goal(thread));
        out
    }

    /// Codex prints its times in UTC, as its `TZ` told it to.
    pub(crate) fn set_utc_times(&mut self, utc: bool) {
        self.failures.utc = utc;
    }

    pub(crate) fn offer_project_approval(&mut self) {
        self.project_approval = true;
    }

    /// `emitSystemNotice`: a warning among the current turn's items.
    pub(crate) fn warn(&mut self, native_item_id: &str, title: &str, message: &str) -> Value {
        let ordinal = self.allocate_ordinal(native_item_id);
        json!({
            "type": "turn_item.updated",
            "driver": DRIVER,
            "turnItem": {
                "id": ids::turn_item_from_item(DRIVER, native_item_id),
                "threadId": self.app_thread_id,
                "runId": self.current_run_id(),
                "nodeId": self.current_root_node_id(),
                "providerThreadId": self.provider_thread_id,
                "providerTurnId": self.turn_id,
                "nativeItemRef": { "driver": DRIVER, "nativeId": native_item_id, "strength": "weak" },
                "parentItemId": null,
                "ordinal": ordinal,
                "type": "system_notice",
                "status": "completed",
                "title": title,
                "message": message,
                "level": "warning",
                "startedAt": TS,
                "completedAt": TS,
                "updatedAt": TS,
            },
        })
    }

    pub(crate) fn take_suggestion_turn(&mut self) -> Option<String> {
        self.suggest_after.take()
    }

    /// Takes on the `startTurn` the next frames run for.
    fn begin_host_turn(&mut self, turn: HostTurn) {
        self.run_ordinal = turn.run_ordinal;
        self.provider_thread_id = turn.provider_thread_id.clone();
        self.turn = turn;
        self.new_run();
    }

    pub(crate) fn handle_outbound(&mut self, frame: &Value) -> Vec<Value> {
        let method = frame.get("method").and_then(Value::as_str).unwrap_or("");
        if (method == "turn/start" || method == "thread/compact/start")
            && let Some(turn) = self.host.next_turn()
        {
            self.begin_host_turn(turn);
        }
        if method == "turn/start"
            && let Some(thread) = frame["params"]["threadId"].as_str()
        {
            self.set_turn_starting(true);
            self.turn_thread = thread.to_string();
        }
        if method == "thread/revert" {
            self.saw_revert = true;
            return Vec::new();
        }
        if method == "thread/resume" && self.saw_revert {
            self.resuming = true;
            return self.report_startup_phase();
        }
        if method == "turn/steer"
            && let Some(msg_id) = frame
                .get("params")
                .and_then(|p| p.get("clientUserMessageId"))
                .and_then(Value::as_str)
        {
            self.pending_steers.insert(msg_id.to_string());
            return vec![self.steer_event(msg_id, "pending")];
        }
        Vec::new()
    }

    fn steer_event(&self, message_id: &str, status: &str) -> Value {
        json!({
            "type": "steer.updated",
            "driver": DRIVER,
            "threadId": self.app_thread_id,
            "runId": self.current_run_id(),
            "messageId": message_id,
            "status": status,
        })
    }

    /// Codex recording a steer's message is what proves it was read.
    fn recorded_steer(&mut self, item: &Value) -> Option<Value> {
        let id = item["clientId"].as_str()?;
        if item["type"] != "userMessage" || !self.pending_steers.remove(id) {
            return None;
        }
        let mut event = self.steer_event(id, "completed");
        event["atPromptStart"] = json!(true);
        Some(event)
    }

    /// A steer Codex did not take no longer waits to be read. One the engine
    /// queues again is reported unread.
    pub(crate) fn steer_failed(&mut self, message_id: &str, requeued: bool) -> Vec<Value> {
        if !self.pending_steers.remove(message_id) {
            return Vec::new();
        }
        let status = if requeued { "cancelled" } else { "completed" };
        vec![self.steer_event(message_id, status)]
    }

    fn session_event(&self, startup_phase: Option<&str>) -> Value {
        let mut session = Map::new();
        session.insert("id".into(), json!(self.session_id));
        session.insert("driver".into(), json!(DRIVER));
        session.insert("providerInstanceId".into(), json!(self.instance_id));
        session.insert("status".into(), json!("ready"));
        session.insert("cwd".into(), json!(self.cwd));
        session.insert("model".into(), json!(self.model));
        session.insert("capabilities".into(), codex_provider_capabilities());
        session.insert("createdAt".into(), json!(TS));
        session.insert("updatedAt".into(), json!(TS));
        session.insert("lastError".into(), Value::Null);
        if let Some(phase) = startup_phase {
            session.insert("startupPhase".into(), json!(phase));
            session.insert("startupPhaseThreadId".into(), json!(self.app_thread_id));
        }
        json!({
            "type": "provider_session.updated",
            "driver": DRIVER,
            "providerSession": Value::Object(session),
        })
    }

    fn base_turn_obj(&self, status: &str, completed_at: Option<&str>) -> Map<String, Value> {
        let mut turn = Map::new();
        turn.insert("id".into(), json!(self.turn_id));
        turn.insert("providerThreadId".into(), json!(self.provider_thread_id));
        turn.insert("nodeId".into(), json!(self.current_root_node_id()));
        turn.insert("runAttemptId".into(), json!(self.current_run_attempt_id()));
        turn.insert(
            "nativeTurnRef".into(),
            json!({
                "driver": DRIVER,
                "nativeId": self.native_turn_id,
                "strength": "strong"
            }),
        );
        turn.insert("ordinal".into(), json!(self.turn.provider_turn_ordinal));
        turn.insert("status".into(), json!(status));
        let started_at = self
            .turn_started_at
            .map_or_else(|| TS.to_string(), |seconds| format_ms_iso(seconds * 1000));
        turn.insert("startedAt".into(), json!(started_at));
        turn.insert(
            "completedAt".into(),
            completed_at.map_or(Value::Null, |s| json!(s)),
        );
        turn
    }

    /// The card and the request of one approval.
    fn approval_request(
        &mut self,
        item_id: &str,
        parent_node_id: Option<String>,
        kind: &str,
        details: Map<String, Value>,
    ) -> Vec<Value> {
        let parent_node_id = parent_node_id.unwrap_or_else(|| ids::node_from_item(DRIVER, item_id));
        let req_id = ids::runtime_request(DRIVER, &self.turn_id, item_id, &self.host.next_uuid());
        let enc_req = ids::encode(&req_id);
        let node_id = format!("node:runtime-request:{enc_req}");
        let turn_item_id = format!("turn-item:runtime-request:{enc_req}");
        let ord = self.allocate_ordinal(&req_id);
        let run_id = self.current_run_id();
        let root_node_id = self.current_root_node_id();
        let native_item = json!({ "driver": DRIVER, "nativeId": item_id, "strength": "strong" });
        let mut item = json!({
            "id": turn_item_id,
            "threadId": self.app_thread_id,
            "runId": run_id,
            "nodeId": node_id,
            "providerThreadId": self.provider_thread_id,
            "providerTurnId": self.turn_id,
            "nativeItemRef": native_item,
            "parentItemId": null,
            "ordinal": ord,
            "status": "waiting",
            "title": null,
            "startedAt": TS,
            "completedAt": null,
            "updatedAt": TS,
            "type": "approval_request",
            "requestId": req_id,
            "requestKind": kind,
        });
        if let Some(item) = item.as_object_mut() {
            item.extend(details);
        }
        vec![
            json!({
                "type": "node.updated",
                "driver": DRIVER,
                "node": {
                    "id": node_id,
                    "threadId": self.app_thread_id,
                    "runId": run_id,
                    "parentNodeId": parent_node_id,
                    "rootNodeId": root_node_id,
                    "kind": "approval_request",
                    "status": "waiting",
                    "countsForRun": false,
                    "providerThreadId": self.provider_thread_id,
                    "providerTurnId": self.turn_id,
                    "nativeItemRef": native_item,
                    "runtimeRequestId": req_id,
                    "checkpointScopeId": null,
                    "startedAt": TS,
                    "completedAt": null
                }
            }),
            json!({ "type": "turn_item.updated", "driver": DRIVER, "turnItem": item }),
            json!({
                "type": "runtime_request.updated",
                "driver": DRIVER,
                "threadId": self.app_thread_id,
                "runtimeRequest": {
                    "id": req_id,
                    "nodeId": node_id,
                    "providerTurnId": self.turn_id,
                    "nativeRequestRef": native_item,
                    "kind": kind,
                    "status": "pending",
                    "responseCapability": {
                        "type": "live",
                        "providerSessionId": self.session_id
                    },
                    "createdAt": TS,
                    "resolvedAt": null
                }
            }),
        ]
    }

    fn allocate_ordinal(&mut self, native_id: &str) -> u64 {
        if let Some(&ord) = self.item_ordinals.get(native_id) {
            return ord;
        }
        let ord = self.next_item_ordinal;
        self.next_item_ordinal += 1;
        self.item_ordinals.insert(native_id.to_string(), ord);
        ord
    }

    fn current_plan_id(&mut self) -> String {
        let uuid = self.host.next_uuid();
        ids::plan(&self.app_thread_id, DRIVER, &self.current_run_id(), &uuid)
    }

    fn resolve_completed_model(
        &mut self,
        native_thread_id: &str,
        native_turn_id: &str,
    ) -> Option<String> {
        if let Some(rerouted) = self.rerouted_turn_models.remove(native_turn_id) {
            return Some(rerouted);
        }
        if self.rerouted_threads.contains(native_thread_id) {
            None
        } else {
            Some(self.model.clone())
        }
    }

    /// What output that proves a retry worked looks like.
    fn progress_of<'a>(&self, frame: &'a Value) -> Option<&'a str> {
        let params = &frame["params"];
        let item = &params["item"];
        let text = |key: &str| item[key].as_str().is_some_and(|text| !text.is_empty());
        let parts = |key: &str| {
            item[key]
                .as_array()
                .is_some_and(|parts| parts.iter().any(|part| part != ""))
        };
        let replied = || {
            matches!(item["type"].as_str(), Some("agentMessage" | "plan")) && text("text")
                || item["type"] == "reasoning" && (parts("summary") || parts("content"))
        };
        let progressed = match frame["method"].as_str()? {
            "item/agentMessage/delta"
            | "item/reasoning/summaryTextDelta"
            | "item/reasoning/textDelta"
            | "item/plan/delta" => params["delta"].as_str().is_some_and(|d| !d.is_empty()),
            "turn/plan/updated" => true,
            "item/started" => {
                matches!(
                    item["type"].as_str(),
                    Some(
                        "commandExecution"
                            | "fileChange"
                            | "mcpToolCall"
                            | "dynamicToolCall"
                            | "collabAgentToolCall"
                            | "webSearch"
                            | "imageView"
                            | "imageGeneration"
                            | "sleep"
                    )
                ) || replied()
            }
            "item/completed" => replied(),
            _ => false,
        };
        progressed.then(|| params["turnId"].as_str()).flatten()
    }

    pub(crate) fn handle_frame(&mut self, frame: &Value) -> Vec<Value> {
        if self.of_orphan(frame) {
            return Vec::new();
        }
        // What a late interrupt's retry is judged by.
        match frame["method"].as_str() {
            Some("item/completed") if frame["params"]["item"]["type"] == "userMessage" => {
                self.continuation.prompt_recorded = true;
            }
            Some("item/agentMessage/delta" | "item/reasoning/textDelta") => {
                self.continuation.answered = true;
            }
            _ => {}
        }
        let recovered = self
            .progress_of(frame)
            .and_then(|turn| self.retry_recovered(turn));
        let mut out: Vec<Value> = recovered.into_iter().collect();
        out.extend(self.handle_method(frame));
        out
    }

    fn handle_method(&mut self, frame: &Value) -> Vec<Value> {
        let Some(method) = frame.get("method").and_then(Value::as_str) else {
            if let Some(turn_id) = frame
                .get("result")
                .and_then(|r| r.get("turn"))
                .and_then(|t| t.get("id"))
                .and_then(Value::as_str)
            {
                self.native_turn_id = turn_id.to_string();
                self.turn_id = format!("provider-turn:provider:{DRIVER}:native-turn:{turn_id}");
                self.next_item_ordinal = self.turn.provider_turn_ordinal * 100 + 1;
                self.usage
                    .entry(self.turn_thread.clone())
                    .or_default()
                    .begin(turn_id);
                self.in_turn = true;
                self.set_turn_starting(false);
                self.note_run_turn(turn_id);
                self.adopt_retry();
                self.app_thread_known = true;
                self.resuming = false;
                self.starting_mcps.clear();
                self.root_has_subagents = false;
                self.turn_started_at = frame["result"]["turn"]["startedAt"].as_i64();
                let mut out = self.report_startup_phase();
                out.extend(self.turn_running(&self.turn_thread.clone()));
                return out;
            }
            if self.resuming
                && frame
                    .get("result")
                    .and_then(|r| r.get("thread"))
                    .and_then(|t| t.get("id"))
                    .is_some()
            {
                self.resuming = false;
                self.app_thread_known = true;
                return self.report_startup_phase();
            }
            return Vec::new();
        };
        let params = frame.get("params").unwrap_or(&Value::Null);
        match method {
            "mcpServer/startupStatus/updated" => {
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let st = params.get("status").and_then(Value::as_str).unwrap_or("");
                if st == "starting" {
                    self.starting_mcps.insert(name.to_string());
                } else {
                    self.starting_mcps.remove(name);
                }
                if self.starting_mcps.is_empty() || self.in_turn {
                    self.starting_mcps.clear();
                }
                self.report_startup_phase()
            }
            "model/rerouted" => {
                if let (Some(tid), Some(turn_id), Some(to_model)) = (
                    params.get("threadId").and_then(Value::as_str),
                    params.get("turnId").and_then(Value::as_str),
                    params.get("toModel").and_then(Value::as_str),
                ) {
                    self.rerouted_turn_models
                        .insert(turn_id.to_string(), to_model.to_string());
                    self.rerouted_threads.insert(tid.to_string());
                }
                Vec::new()
            }
            "thread/settings/updated" => {
                if let Some(tid) = params.get("threadId").and_then(Value::as_str) {
                    self.rerouted_threads.remove(tid);
                }
                if let Some(m) = params
                    .get("threadSettings")
                    .and_then(|s| s.get("model"))
                    .and_then(Value::as_str)
                {
                    self.model = m.to_string();
                }
                Vec::new()
            }
            "turn/started" => {
                let tid = params.get("threadId").and_then(Value::as_str).unwrap_or("");
                if self.subagents.contains_key(tid) {
                    return self.handle_child_turn_started(tid, params);
                }
                let native_turn_id = params
                    .get("turn")
                    .and_then(|t| t.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                // Registered already when `turn/start` was answered.
                if self.in_turn && self.native_turn_id == native_turn_id {
                    return Vec::new();
                }
                let mut out = self.adopt_held(tid);
                if out.is_empty() && self.orphan_turn(tid, native_turn_id) {
                    return out;
                }
                self.set_turn_starting(false);
                self.note_run_turn(native_turn_id);
                self.native_turn_id = native_turn_id.to_string();
                self.turn_id =
                    format!("provider-turn:provider:{DRIVER}:native-turn:{native_turn_id}");
                self.root_has_subagents = false;
                self.turn_started_at = params["turn"]["startedAt"].as_i64();
                self.in_turn = true;
                self.usage
                    .entry(tid.to_string())
                    .or_default()
                    .begin(native_turn_id);
                out.extend(self.turn_running(tid));
                out
            }
            "thread/goal/updated" | "thread/goal/cleared" => {
                let tid = params.get("threadId").and_then(Value::as_str).unwrap_or("");
                self.goal_reported(tid, &params["goal"])
            }
            "item/started" => {
                let tid = params.get("threadId").and_then(Value::as_str).unwrap_or("");
                let item = params.get("item").unwrap_or(&Value::Null);
                let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
                if item_type == "subAgentActivity" {
                    return self.handle_subagent_activity(tid, item, true);
                }
                if item_type == "collabAgentToolCall" {
                    let cid = item.get("id").and_then(Value::as_str).unwrap_or("");
                    let _ = self.allocate_thread_ordinal(tid, cid);
                    return Vec::new();
                }
                if item_type == "agentMessage" {
                    self.note_message(params["turnId"].as_str().unwrap_or_default(), item);
                }
                if items::handles(item_type)
                    || self.subagents.contains_key(tid) && items::child_handles(item_type)
                {
                    return self.tool_item(params, false);
                }
                if self.subagents.contains_key(tid) {
                    return self.handle_child_item_started(tid, params, item, item_type);
                }
                if let Some(event) = self.recorded_steer(item) {
                    return vec![event];
                }
                let item_id = item.get("id").and_then(Value::as_str).unwrap_or("");
                let started_at = params
                    .get("startedAtMs")
                    .and_then(Value::as_i64)
                    .map(format_ms_iso)
                    .unwrap_or_else(|| TS.to_string());
                self.item_started_at
                    .insert(item_id.to_string(), started_at.clone());
                if item_type == "commandExecution" {
                    let ord = self.allocate_ordinal(item_id);
                    let node_id = ids::node_from_item(DRIVER, item_id);
                    let turn_item_id = ids::turn_item_from_item(DRIVER, item_id);
                    let run_id = self.current_run_id();
                    let root_node_id = self.current_root_node_id();
                    let cmd = item.get("command").and_then(Value::as_str).unwrap_or("");
                    self.active_commands.push((
                        item_id.to_string(),
                        cmd.to_string(),
                        started_at.clone(),
                        ord,
                    ));
                    return vec![
                        json!({
                            "type": "node.updated",
                            "driver": DRIVER,
                            "node": {
                                "id": node_id,
                                "threadId": self.app_thread_id,
                                "runId": run_id,
                                "parentNodeId": root_node_id,
                                "rootNodeId": root_node_id,
                                "kind": "tool_call",
                                "status": "running",
                                "countsForRun": false,
                                "providerThreadId": self.provider_thread_id,
                                "providerTurnId": self.turn_id,
                                "nativeItemRef": {
                                    "driver": DRIVER,
                                    "nativeId": item_id,
                                    "strength": "strong"
                                },
                                "runtimeRequestId": null,
                                "checkpointScopeId": null,
                                "startedAt": started_at,
                                "completedAt": null
                            }
                        }),
                        json!({
                            "type": "turn_item.updated",
                            "driver": DRIVER,
                            "turnItem": {
                                "id": turn_item_id,
                                "threadId": self.app_thread_id,
                                "runId": run_id,
                                "nodeId": node_id,
                                "providerThreadId": self.provider_thread_id,
                                "providerTurnId": self.turn_id,
                                "nativeItemRef": {
                                    "driver": DRIVER,
                                    "nativeId": item_id,
                                    "strength": "strong"
                                },
                                "parentItemId": null,
                                "ordinal": ord,
                                "status": "running",
                                "title": null,
                                "startedAt": started_at,
                                "completedAt": null,
                                "updatedAt": TS,
                                "type": "command_execution",
                                "input": cmd,
                                "completionWake": "always"
                            }
                        }),
                    ];
                }
                if item_type == "fileChange" {
                    let ord = self.allocate_ordinal(item_id);
                    let node_id = ids::node_from_item(DRIVER, item_id);
                    let turn_item_id = ids::turn_item_from_item(DRIVER, item_id);
                    let run_id = self.current_run_id();
                    let root_node_id = self.current_root_node_id();
                    let (file_name, diff_str, changes) = build_file_change_payload(item);
                    self.file_change_items.insert(
                        item_id.to_string(),
                        (file_name.clone(), diff_str.clone(), changes.clone()),
                    );
                    return vec![
                        json!({
                            "type": "node.updated",
                            "driver": DRIVER,
                            "node": {
                                "id": node_id,
                                "threadId": self.app_thread_id,
                                "runId": run_id,
                                "parentNodeId": root_node_id,
                                "rootNodeId": root_node_id,
                                "kind": "tool_call",
                                "status": "running",
                                "countsForRun": false,
                                "providerThreadId": self.provider_thread_id,
                                "providerTurnId": self.turn_id,
                                "nativeItemRef": {
                                    "driver": DRIVER,
                                    "nativeId": item_id,
                                    "strength": "strong"
                                },
                                "runtimeRequestId": null,
                                "checkpointScopeId": null,
                                "startedAt": started_at,
                                "completedAt": null
                            }
                        }),
                        json!({
                            "type": "turn_item.updated",
                            "driver": DRIVER,
                            "turnItem": {
                                "id": turn_item_id,
                                "threadId": self.app_thread_id,
                                "runId": run_id,
                                "nodeId": node_id,
                                "providerThreadId": self.provider_thread_id,
                                "providerTurnId": self.turn_id,
                                "nativeItemRef": {
                                    "driver": DRIVER,
                                    "nativeId": item_id,
                                    "strength": "strong"
                                },
                                "parentItemId": null,
                                "ordinal": ord,
                                "status": "running",
                                "title": null,
                                "startedAt": started_at,
                                "completedAt": null,
                                "updatedAt": TS,
                                "type": "file_change",
                                "fileName": file_name,
                                "diffStr": diff_str,
                                "changes": changes,
                            }
                        }),
                    ];
                }
                if item_type == "webSearch" {
                    let ord = self.allocate_ordinal(item_id);
                    let node_id = ids::node_from_item(DRIVER, item_id);
                    let turn_item_id = ids::turn_item_from_item(DRIVER, item_id);
                    let run_id = self.current_run_id();
                    let root_node_id = self.current_root_node_id();
                    return vec![
                        json!({
                            "type": "node.updated",
                            "driver": DRIVER,
                            "node": {
                                "id": node_id,
                                "threadId": self.app_thread_id,
                                "runId": run_id,
                                "parentNodeId": root_node_id,
                                "rootNodeId": root_node_id,
                                "kind": "tool_call",
                                "status": "running",
                                "countsForRun": false,
                                "providerThreadId": self.provider_thread_id,
                                "providerTurnId": self.turn_id,
                                "nativeItemRef": {
                                    "driver": DRIVER,
                                    "nativeId": item_id,
                                    "strength": "strong"
                                },
                                "runtimeRequestId": null,
                                "checkpointScopeId": null,
                                "startedAt": started_at,
                                "completedAt": null
                            }
                        }),
                        json!({
                            "type": "turn_item.updated",
                            "driver": DRIVER,
                            "turnItem": {
                                "id": turn_item_id,
                                "threadId": self.app_thread_id,
                                "runId": run_id,
                                "nodeId": node_id,
                                "providerThreadId": self.provider_thread_id,
                                "providerTurnId": self.turn_id,
                                "nativeItemRef": {
                                    "driver": DRIVER,
                                    "nativeId": item_id,
                                    "strength": "strong"
                                },
                                "parentItemId": null,
                                "ordinal": ord,
                                "status": "running",
                                "title": null,
                                "startedAt": started_at,
                                "completedAt": null,
                                "updatedAt": TS,
                                "type": "web_search"
                            }
                        }),
                    ];
                }
                Vec::new()
            }
            "item/commandExecution/outputDelta" => {
                let item_id = params.get("itemId").and_then(Value::as_str).unwrap_or("");
                let delta = params.get("delta").and_then(Value::as_str).unwrap_or("");
                vec![json!({
                    "type": "command_output.delta",
                    "driver": DRIVER,
                    "threadId": self.app_thread_id,
                    "itemId": ids::turn_item_from_item(DRIVER, item_id),
                    "chunk": delta,
                })]
            }
            "error" => self.on_error(params),
            "account/rateLimits/updated" => self.rate_limits_updated(params),
            "item/plan/delta" => {
                let turn = params["turnId"].as_str().unwrap_or_default().to_string();
                let item_id = params["itemId"].as_str().unwrap_or_default();
                let delta = params["delta"].as_str().unwrap_or_default();
                self.plan_delta(&turn, item_id, delta);
                Vec::new()
            }
            "turn/plan/updated" => {
                let turn_id = params
                    .get("turnId")
                    .and_then(Value::as_str)
                    .unwrap_or(&self.native_turn_id);
                let native_id = format!("turn-plan:{turn_id}");
                let encoded = ids::encode(&native_id);
                let ord = self.allocate_ordinal(&native_id);
                let node_id = format!("node:provider:{DRIVER}:native-item:{encoded}");
                let turn_item_id = format!("turn-item:provider:{DRIVER}:native-item:{encoded}");
                // Every update of one turn's plan is the same plan.
                let plan_id = match self.plan_ids.get(&native_id) {
                    Some(id) => id.clone(),
                    None => {
                        let id = self.current_plan_id();
                        self.plan_ids.insert(native_id.clone(), id.clone());
                        id
                    }
                };
                let run_id = self.current_run_id();
                let root_node_id = self.current_root_node_id();
                let steps: Vec<Value> = params
                    .get("plan")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .enumerate()
                            .map(|(idx, step)| {
                                let st = match step.get("status").and_then(Value::as_str) {
                                    Some("inProgress" | "running") => "running",
                                    Some("completed") => "completed",
                                    _ => "pending",
                                };
                                json!({
                                    "id": format!("step-{}", idx + 1),
                                    "text": step.get("step").and_then(Value::as_str).unwrap_or(""),
                                    "status": st,
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                vec![
                    json!({
                        "type": "node.updated",
                        "driver": DRIVER,
                        "node": {
                            "id": node_id,
                            "threadId": self.app_thread_id,
                            "runId": run_id,
                            "parentNodeId": root_node_id,
                            "rootNodeId": root_node_id,
                            "kind": "todo_list",
                            "status": "completed",
                            "countsForRun": false,
                            "providerThreadId": self.provider_thread_id,
                            "providerTurnId": self.turn_id,
                            "nativeItemRef": {
                                "driver": DRIVER,
                                "nativeId": native_id,
                                "strength": "strong"
                            },
                            "runtimeRequestId": null,
                            "checkpointScopeId": null,
                            "startedAt": TS,
                            "completedAt": TS
                        }
                    }),
                    json!({
                        "type": "plan.updated",
                        "driver": DRIVER,
                        "plan": {
                            "id": plan_id,
                            "threadId": self.app_thread_id,
                            "runId": run_id,
                            "nodeId": node_id,
                            "kind": "todo_list",
                            "status": "active",
                            "steps": steps,
                        }
                    }),
                    json!({
                        "type": "turn_item.updated",
                        "driver": DRIVER,
                        "turnItem": {
                            "id": turn_item_id,
                            "threadId": self.app_thread_id,
                            "runId": run_id,
                            "nodeId": node_id,
                            "providerThreadId": self.provider_thread_id,
                            "providerTurnId": self.turn_id,
                            "nativeItemRef": {
                                "driver": DRIVER,
                                "nativeId": native_id,
                                "strength": "strong"
                            },
                            "parentItemId": null,
                            "ordinal": ord,
                            "status": "completed",
                            "title": null,
                            "startedAt": TS,
                            "completedAt": TS,
                            "updatedAt": TS,
                            "type": "todo_list",
                            "planId": plan_id,
                            "steps": steps,
                        }
                    }),
                ]
            }
            "item/commandExecution/requestApproval" => {
                let tid = params.get("threadId").and_then(Value::as_str).unwrap_or("");
                let item_id = params.get("itemId").and_then(Value::as_str).unwrap_or("");
                let cmd = params.get("command").and_then(Value::as_str).unwrap_or("");
                let cwd = params.get("cwd").and_then(Value::as_str).unwrap_or("");
                let prompt = if cwd.is_empty() {
                    cmd.to_string()
                } else {
                    format!("{cmd}\ncwd {cwd}")
                };
                let mut details = Map::new();
                details.insert("prompt".into(), json!(prompt));
                if let Some(reason) = params.get("reason").and_then(Value::as_str) {
                    details.insert("reason".into(), json!(reason));
                }
                let parent = self
                    .subagents
                    .get(tid)
                    .map(|sa| sa.root_subagent_node_id.clone());
                self.approval_request(item_id, parent, "command", details)
            }
            "item/fileChange/requestApproval" => {
                let item_id = params.get("itemId").and_then(Value::as_str).unwrap_or("");
                let prompt = self
                    .file_change_items
                    .get(item_id)
                    .map(|(_, _, changes)| {
                        changes
                            .as_array()
                            .map(|arr| {
                                arr.iter()
                                    .map(|c| {
                                        format!(
                                            "{} {}",
                                            c.get("operation")
                                                .and_then(Value::as_str)
                                                .unwrap_or("update"),
                                            c.get("path").and_then(Value::as_str).unwrap_or("")
                                        )
                                    })
                                    .collect::<Vec<_>>()
                                    .join("\n")
                            })
                            .unwrap_or_default()
                    })
                    .unwrap_or_default();
                let mut details = Map::new();
                details.insert("prompt".into(), json!(prompt));
                if let Some(reason) = params.get("reason").and_then(Value::as_str) {
                    details.insert("reason".into(), json!(reason));
                }
                self.approval_request(item_id, None, "file-change", details)
            }
            "item/permissions/requestApproval" => {
                let tid = params["threadId"].as_str().unwrap_or_default();
                let item_id = params["itemId"].as_str().unwrap_or_default();
                let (kind, prompt) = permissions_request(&params["permissions"]);
                let mut details = Map::new();
                if let Some(prompt) = prompt {
                    details.insert("prompt".into(), json!(prompt));
                }
                if let Some(reason) = params["reason"].as_str().map(str::trim)
                    && !reason.is_empty()
                {
                    details.insert("reason".into(), json!(reason));
                }
                let parent = self
                    .subagents
                    .get(tid)
                    .map(|sa| sa.root_subagent_node_id.clone());
                self.approval_request(item_id, parent, kind, details)
            }
            "mcpServer/elicitation/request" => {
                let server = params
                    .get("serverName")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let item_id = match params.get("elicitationId").and_then(Value::as_str) {
                    Some(id) if params["mode"] == "url" => id.to_string(),
                    _ => format!("mcp-elicitation:{server}"),
                };
                // Codex cannot remember an approval of Ocean's own tools; the
                // server does, where it can for this call.
                let project = std::mem::take(&mut self.project_approval);
                let options: Vec<Value> = mcp_elicitation::codex_options(params)
                    .into_iter()
                    .filter_map(|mut option| {
                        if option["decision"] != "acceptAlways"
                            || !mcp_elicitation::is_ocean_server(server)
                        {
                            return Some(option);
                        }
                        project.then(|| {
                            option["label"] = json!("Always allow in this project");
                            option["scope"] = json!("project");
                            option
                        })
                    })
                    .collect();
                let mut details = Map::new();
                if let Some(message) = params.get("message").and_then(Value::as_str) {
                    details.insert("prompt".into(), json!(message));
                }
                details.insert(
                    "appName".into(),
                    json!(mcp_elicitation::codex_app_name(params)),
                );
                details.insert("options".into(), json!(options));
                self.approval_request(&item_id, None, "mcp-elicitation", details)
            }
            "item/tool/requestUserInput" => {
                let item_id = params.get("itemId").and_then(Value::as_str).unwrap_or("");
                let ord = self.allocate_ordinal(item_id);
                let node_id = ids::node_from_item(DRIVER, item_id);
                let turn_item_id = ids::turn_item_from_item(DRIVER, item_id);
                let req_id =
                    ids::runtime_request(DRIVER, &self.turn_id, item_id, &self.host.next_uuid());
                let run_id = self.current_run_id();
                let root_node_id = self.current_root_node_id();
                let questions: Vec<Value> = params
                    .get("questions")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .map(|q| {
                                let opts: Vec<Value> = q
                                    .get("options")
                                    .and_then(Value::as_array)
                                    .map(|oa| {
                                        oa.iter()
                                            .map(|o| {
                                                json!({
                                                    "label": o.get("label").and_then(Value::as_str).unwrap_or(""),
                                                    "description": o.get("description").and_then(Value::as_str).unwrap_or(""),
                                                })
                                            })
                                            .collect()
                                    })
                                    .unwrap_or_default();
                                json!({
                                    "id": q.get("id").and_then(Value::as_str).unwrap_or(""),
                                    "header": q.get("header").and_then(Value::as_str).unwrap_or(""),
                                    "question": q.get("question").and_then(Value::as_str).unwrap_or(""),
                                    "options": opts,
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                vec![
                    json!({
                        "type": "node.updated",
                        "driver": DRIVER,
                        "node": {
                            "id": node_id,
                            "threadId": self.app_thread_id,
                            "runId": run_id,
                            "parentNodeId": root_node_id,
                            "rootNodeId": root_node_id,
                            "kind": "user_input_request",
                            "status": "waiting",
                            "countsForRun": false,
                            "providerThreadId": self.provider_thread_id,
                            "providerTurnId": self.turn_id,
                            "nativeItemRef": {
                                "driver": DRIVER,
                                "nativeId": item_id,
                                "strength": "strong"
                            },
                            "runtimeRequestId": req_id,
                            "checkpointScopeId": null,
                            "startedAt": TS,
                            "completedAt": null
                        }
                    }),
                    json!({
                        "type": "turn_item.updated",
                        "driver": DRIVER,
                        "turnItem": {
                            "id": turn_item_id,
                            "threadId": self.app_thread_id,
                            "runId": run_id,
                            "nodeId": node_id,
                            "providerThreadId": self.provider_thread_id,
                            "providerTurnId": self.turn_id,
                            "nativeItemRef": {
                                "driver": DRIVER,
                                "nativeId": item_id,
                                "strength": "strong"
                            },
                            "parentItemId": null,
                            "ordinal": ord,
                            "status": "waiting",
                            "title": null,
                            "startedAt": TS,
                            "completedAt": null,
                            "updatedAt": TS,
                            "type": "user_input_request",
                            "requestId": req_id,
                            "questions": questions,
                        }
                    }),
                    json!({
                        "type": "runtime_request.updated",
                        "driver": DRIVER,
                        "threadId": self.app_thread_id,
                        "runtimeRequest": {
                            "id": req_id,
                            "nodeId": node_id,
                            "providerTurnId": self.turn_id,
                            "nativeRequestRef": {
                                "driver": DRIVER,
                                "nativeId": item_id,
                                "strength": "strong"
                            },
                            "kind": "user_input",
                            "status": "pending",
                            "responseCapability": {
                                "type": "live",
                                "providerSessionId": self.session_id
                            },
                            "createdAt": TS,
                            "resolvedAt": null
                        }
                    }),
                ]
            }
            "item/agentMessage/delta"
            | "item/reasoning/summaryTextDelta"
            | "item/reasoning/textDelta" => {
                let turn = params["turnId"].as_str().unwrap_or_default().to_string();
                let item_id = params["itemId"].as_str().unwrap_or_default();
                let delta = params["delta"].as_str().unwrap_or_default();
                if method == "item/agentMessage/delta" {
                    self.message_delta(&turn, item_id, delta);
                } else {
                    let (stream, at) = if method == "item/reasoning/textDelta" {
                        ("content", "contentIndex")
                    } else {
                        ("summary", "summaryIndex")
                    };
                    let index = params[at].as_u64().unwrap_or(0);
                    self.reasoning_delta(&turn, item_id, stream, index, delta);
                }
                Vec::new()
            }
            "item/completed" => {
                let tid = params.get("threadId").and_then(Value::as_str).unwrap_or("");
                let item = params.get("item").unwrap_or(&Value::Null);
                let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
                if item_type == "subAgentActivity" {
                    return self.handle_subagent_activity(tid, item, false);
                }
                if item_type == "collabAgentToolCall" {
                    return self.handle_collab_tool_call(tid, item, false);
                }
                if items::handles(item_type)
                    || self.subagents.contains_key(tid) && items::child_handles(item_type)
                {
                    return self.tool_item(params, true);
                }
                if self.subagents.contains_key(tid) {
                    return self.handle_child_item_completed(tid, params, item, item_type);
                }
                // A command can finish after the turn that started it.
                let late = item["id"]
                    .as_str()
                    .is_some_and(|id| self.late_commands.contains(id));
                if !self.in_turn && !late {
                    return Vec::new();
                }
                if let Some(event) = self.recorded_steer(item) {
                    return vec![event];
                }
                if item_type == "agentMessage" {
                    let turn = self.native_turn_id.clone();
                    return self.complete_message(&turn, item);
                }
                if item_type == "reasoning" {
                    let turn = self.native_turn_id.clone();
                    return self.complete_reasoning(&turn, item);
                }
                if item_type == "commandExecution" {
                    let item_id = item.get("id").and_then(Value::as_str).unwrap_or("");
                    self.active_commands.retain(|(id, _, _, _)| id != item_id);
                    if self.late_commands.remove(item_id) && !self.in_turn {
                        self.wakes.push(wake::command(item));
                    }
                    let started_at = self
                        .item_started_at
                        .remove(item_id)
                        .unwrap_or_else(|| TS.to_string());
                    let status = match item.get("status").and_then(Value::as_str) {
                        Some("failed") => "failed",
                        Some("declined" | "interrupted") => "cancelled",
                        _ => "completed",
                    };
                    let ord = self.allocate_ordinal(item_id);
                    let node_id = ids::node_from_item(DRIVER, item_id);
                    let turn_item_id = ids::turn_item_from_item(DRIVER, item_id);
                    let run_id = self.current_run_id();
                    let root_node_id = self.current_root_node_id();
                    let cmd = item.get("command").and_then(Value::as_str).unwrap_or("");
                    let mut ti = Map::new();
                    ti.insert("id".into(), json!(turn_item_id));
                    ti.insert("threadId".into(), json!(self.app_thread_id));
                    ti.insert("runId".into(), json!(run_id));
                    ti.insert("nodeId".into(), json!(node_id));
                    ti.insert("providerThreadId".into(), json!(self.provider_thread_id));
                    ti.insert("providerTurnId".into(), json!(self.turn_id));
                    ti.insert(
                        "nativeItemRef".into(),
                        json!({
                            "driver": DRIVER,
                            "nativeId": item_id,
                            "strength": "strong"
                        }),
                    );
                    ti.insert("parentItemId".into(), Value::Null);
                    ti.insert("ordinal".into(), json!(ord));
                    ti.insert("status".into(), json!(status));
                    ti.insert("title".into(), Value::Null);
                    ti.insert("startedAt".into(), json!(started_at));
                    ti.insert("completedAt".into(), json!(TS));
                    ti.insert("updatedAt".into(), json!(TS));
                    ti.insert("type".into(), json!("command_execution"));
                    ti.insert("input".into(), json!(cmd));
                    if let Some(output) = item.get("aggregatedOutput").and_then(Value::as_str) {
                        ti.insert("output".into(), json!(output));
                    }
                    if let Some(exit_code) = item.get("exitCode").and_then(Value::as_i64) {
                        ti.insert("exitCode".into(), json!(exit_code));
                    }
                    ti.insert("completionWake".into(), json!("always"));
                    return vec![
                        json!({
                            "type": "node.updated",
                            "driver": DRIVER,
                            "node": {
                                "id": node_id,
                                "threadId": self.app_thread_id,
                                "runId": run_id,
                                "parentNodeId": root_node_id,
                                "rootNodeId": root_node_id,
                                "kind": "tool_call",
                                "status": status,
                                "countsForRun": false,
                                "providerThreadId": self.provider_thread_id,
                                "providerTurnId": self.turn_id,
                                "nativeItemRef": {
                                    "driver": DRIVER,
                                    "nativeId": item_id,
                                    "strength": "strong"
                                },
                                "runtimeRequestId": null,
                                "checkpointScopeId": null,
                                "startedAt": started_at,
                                "completedAt": TS
                            }
                        }),
                        json!({
                            "type": "turn_item.updated",
                            "driver": DRIVER,
                            "turnItem": Value::Object(ti),
                        }),
                    ];
                }
                if item_type == "fileChange" {
                    let item_id = item.get("id").and_then(Value::as_str).unwrap_or("");
                    let started_at = self
                        .item_started_at
                        .remove(item_id)
                        .unwrap_or_else(|| TS.to_string());
                    let status = match item.get("status").and_then(Value::as_str) {
                        Some("failed") => "failed",
                        Some("declined" | "interrupted") => "cancelled",
                        _ => "completed",
                    };
                    let ord = self.allocate_ordinal(item_id);
                    let node_id = ids::node_from_item(DRIVER, item_id);
                    let turn_item_id = ids::turn_item_from_item(DRIVER, item_id);
                    let run_id = self.current_run_id();
                    let root_node_id = self.current_root_node_id();
                    let (file_name, diff_str, changes) = self
                        .file_change_items
                        .remove(item_id)
                        .unwrap_or_else(|| build_file_change_payload(item));
                    return vec![
                        json!({
                            "type": "node.updated",
                            "driver": DRIVER,
                            "node": {
                                "id": node_id,
                                "threadId": self.app_thread_id,
                                "runId": run_id,
                                "parentNodeId": root_node_id,
                                "rootNodeId": root_node_id,
                                "kind": "tool_call",
                                "status": status,
                                "countsForRun": false,
                                "providerThreadId": self.provider_thread_id,
                                "providerTurnId": self.turn_id,
                                "nativeItemRef": {
                                    "driver": DRIVER,
                                    "nativeId": item_id,
                                    "strength": "strong"
                                },
                                "runtimeRequestId": null,
                                "checkpointScopeId": null,
                                "startedAt": started_at,
                                "completedAt": TS
                            }
                        }),
                        json!({
                            "type": "turn_item.updated",
                            "driver": DRIVER,
                            "turnItem": {
                                "id": turn_item_id,
                                "threadId": self.app_thread_id,
                                "runId": run_id,
                                "nodeId": node_id,
                                "providerThreadId": self.provider_thread_id,
                                "providerTurnId": self.turn_id,
                                "nativeItemRef": {
                                    "driver": DRIVER,
                                    "nativeId": item_id,
                                    "strength": "strong"
                                },
                                "parentItemId": null,
                                "ordinal": ord,
                                "status": status,
                                "title": null,
                                "startedAt": started_at,
                                "completedAt": TS,
                                "updatedAt": TS,
                                "type": "file_change",
                                "fileName": file_name,
                                "diffStr": diff_str,
                                "changes": changes,
                            }
                        }),
                    ];
                }
                if item_type == "webSearch" {
                    let item_id = item.get("id").and_then(Value::as_str).unwrap_or("");
                    let started_at = self
                        .item_started_at
                        .remove(item_id)
                        .unwrap_or_else(|| TS.to_string());
                    let ord = self.allocate_ordinal(item_id);
                    let node_id = ids::node_from_item(DRIVER, item_id);
                    let turn_item_id = ids::turn_item_from_item(DRIVER, item_id);
                    let run_id = self.current_run_id();
                    let root_node_id = self.current_root_node_id();
                    let mut patterns = Vec::new();
                    if let Some(q) = item.get("query").and_then(Value::as_str)
                        && !q.is_empty()
                    {
                        patterns.push(json!(q));
                    }
                    return vec![
                        json!({
                            "type": "node.updated",
                            "driver": DRIVER,
                            "node": {
                                "id": node_id,
                                "threadId": self.app_thread_id,
                                "runId": run_id,
                                "parentNodeId": root_node_id,
                                "rootNodeId": root_node_id,
                                "kind": "tool_call",
                                "status": "completed",
                                "countsForRun": false,
                                "providerThreadId": self.provider_thread_id,
                                "providerTurnId": self.turn_id,
                                "nativeItemRef": {
                                    "driver": DRIVER,
                                    "nativeId": item_id,
                                    "strength": "strong"
                                },
                                "runtimeRequestId": null,
                                "checkpointScopeId": null,
                                "startedAt": started_at,
                                "completedAt": TS
                            }
                        }),
                        json!({
                            "type": "turn_item.updated",
                            "driver": DRIVER,
                            "turnItem": {
                                "id": turn_item_id,
                                "threadId": self.app_thread_id,
                                "runId": run_id,
                                "nodeId": node_id,
                                "providerThreadId": self.provider_thread_id,
                                "providerTurnId": self.turn_id,
                                "nativeItemRef": {
                                    "driver": DRIVER,
                                    "nativeId": item_id,
                                    "strength": "strong"
                                },
                                "parentItemId": null,
                                "ordinal": ord,
                                "status": "completed",
                                "title": null,
                                "startedAt": started_at,
                                "completedAt": TS,
                                "updatedAt": TS,
                                "type": "web_search",
                                "patterns": patterns,
                            }
                        }),
                    ];
                }
                if item_type == "plan" {
                    let turn = self.native_turn_id.clone();
                    return self.complete_plan(&turn, item);
                }
                Vec::new()
            }
            "thread/tokenUsage/updated" => {
                let tid = params.get("threadId").and_then(Value::as_str).unwrap_or("");
                let turn = params.get("turnId").and_then(Value::as_str).unwrap_or("");
                self.usage
                    .entry(tid.to_string())
                    .or_default()
                    .add(turn, params.get("tokenUsage").unwrap_or(&Value::Null));
                if self.subagents.contains_key(tid) {
                    return self.handle_child_token_usage(tid, params);
                }
                if !self.in_turn {
                    return Vec::new();
                }
                let usage = params.get("tokenUsage").unwrap_or(&Value::Null);
                let total = usage.get("total").unwrap_or(&Value::Null);
                let last = usage.get("last").unwrap_or(total);
                let max_tokens = usage
                    .get("modelContextWindow")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let input_tok = last.get("inputTokens").and_then(Value::as_i64).unwrap_or(0);
                let cached = last
                    .get("cachedInputTokens")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let output_tok = last
                    .get("outputTokens")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let reasoning_tok = last
                    .get("reasoningOutputTokens")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let used = last
                    .get("totalTokens")
                    .and_then(Value::as_i64)
                    .unwrap_or(input_tok + output_tok);
                let mut turn = self.base_turn_obj("running", None);
                turn.insert(
                    "tokenUsage".into(),
                    json!({
                        "usedTokens": used,
                        "maxTokens": max_tokens,
                        "inputTokens": input_tok,
                        "cachedInputTokens": cached,
                        "outputTokens": output_tok,
                        "reasoningOutputTokens": reasoning_tok,
                        "updatedAt": TS,
                    }),
                );
                self.context_reported(tid, u64::try_from(used).unwrap_or(0));
                vec![json!({
                    "type": "provider_turn.updated",
                    "driver": DRIVER,
                    "threadId": self.app_thread_id,
                    "providerTurn": Value::Object(turn),
                })]
            }
            "turn/completed" => {
                let native_thread_id = params.get("threadId").and_then(Value::as_str).unwrap_or("");
                if self.subagents.contains_key(native_thread_id) {
                    return self.handle_child_turn_completed(native_thread_id, params);
                }
                let turn_obj = params.get("turn").unwrap_or(&Value::Null);
                let native_turn_id = turn_obj
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or(&self.native_turn_id)
                    .to_string();
                // Already settled here when its retry ran out of time.
                if self.failures.orphaned.remove(&native_turn_id) {
                    return Vec::new();
                }
                if let Some(events) = self.hold_for_retry(frame) {
                    return events;
                }
                let raw_status = turn_obj
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("completed");
                let status = match raw_status {
                    "interrupted" => "interrupted",
                    "cancelled" => "cancelled",
                    "failed" => "failed",
                    _ => "completed",
                };
                self.failures.failed_at = turn_obj.get("completedAt").and_then(Value::as_i64);
                let completed_at = self
                    .failures
                    .failed_at
                    .map_or_else(|| TS.to_string(), |secs| format_ms_iso(secs * 1000));
                let resolved_model =
                    self.resolve_completed_model(native_thread_id, &native_turn_id);
                let mut turn = self.base_turn_obj(status, Some(&completed_at));
                let mut usage_obj = self
                    .usage
                    .entry(native_thread_id.to_string())
                    .or_default()
                    .complete(
                        &native_turn_id,
                        status == "completed",
                        self.root_has_subagents,
                    );
                if let Some(m) = resolved_model {
                    usage_obj.insert("models".into(), json!([m]));
                    turn.insert("model".into(), json!(m));
                }
                turn.insert("turnTokenUsage".into(), Value::Object(usage_obj));
                let holds = status == "completed"
                    && !self.continuation.continuing
                    && self.holds_for_goal(native_thread_id);
                let turn_id = self.native_turn_id.clone();
                let mut out: Vec<Value> = self
                    .retry_ended(&turn_id, status, false)
                    .into_iter()
                    .collect();
                out.extend(self.end_text(&turn_id, status != "completed"));
                out.extend(self.finish_items(&native_turn_id, status));
                let ended = json!({
                    "type": "provider_turn.updated",
                    "driver": DRIVER,
                    "threadId": self.app_thread_id,
                    "providerTurn": Value::Object(turn),
                });
                let held = holds.then_some(ended.clone());
                if !holds {
                    out.push(ended);
                }
                if status == "interrupted" {
                    let run_id = self.current_run_id();
                    let root_node_id = self.current_root_node_id();
                    for (item_id, cmd, started_at, ord) in self.active_commands.drain(..) {
                        let node_id = ids::node_from_item(DRIVER, &item_id);
                        let turn_item_id = ids::turn_item_from_item(DRIVER, &item_id);
                        out.push(json!({
                            "type": "node.updated",
                            "driver": DRIVER,
                            "node": {
                                "id": node_id,
                                "threadId": self.app_thread_id,
                                "runId": run_id,
                                "parentNodeId": root_node_id,
                                "rootNodeId": root_node_id,
                                "kind": "tool_call",
                                "status": "interrupted",
                                "countsForRun": false,
                                "providerThreadId": self.provider_thread_id,
                                "providerTurnId": self.turn_id,
                                "nativeItemRef": {
                                    "driver": DRIVER,
                                    "nativeId": item_id,
                                    "strength": "strong"
                                },
                                "runtimeRequestId": null,
                                "checkpointScopeId": null,
                                "startedAt": started_at,
                                "completedAt": completed_at
                            }
                        }));
                        out.push(json!({
                            "type": "turn_item.updated",
                            "driver": DRIVER,
                            "turnItem": {
                                "id": turn_item_id,
                                "threadId": self.app_thread_id,
                                "runId": run_id,
                                "nodeId": node_id,
                                "providerThreadId": self.provider_thread_id,
                                "providerTurnId": self.turn_id,
                                "nativeItemRef": {
                                    "driver": DRIVER,
                                    "nativeId": item_id,
                                    "strength": "strong"
                                },
                                "parentItemId": null,
                                "ordinal": ord,
                                "status": "interrupted",
                                "title": null,
                                "startedAt": started_at,
                                "completedAt": completed_at,
                                "updatedAt": completed_at,
                                "type": "command_execution",
                                "input": cmd,
                            }
                        }));
                    }
                } else {
                    let left = self.active_commands.drain(..).map(|(id, ..)| id);
                    if status == "completed" {
                        self.late_commands.extend(left);
                    } else {
                        left.for_each(drop);
                    }
                }
                // A continued turn ends without ending the run.
                if !self.continuation.continuing {
                    let terminal = self.terminal(&turn_id, status, &turn_obj["error"]);
                    match (held, terminal) {
                        (Some(ended), Some(terminal)) => {
                            self.hold_run(native_thread_id, ended, terminal);
                        }
                        (_, terminal) => {
                            out.extend(terminal);
                            if status == "completed" {
                                self.suggest_after = Some(native_turn_id.clone());
                            }
                        }
                    }
                }
                self.in_turn = false;
                out
            }
            "thread/started" => {
                if self.root_native_thread_id.is_none()
                    && let Some(tid) = params
                        .get("thread")
                        .and_then(|t| t.get("id"))
                        .and_then(Value::as_str)
                {
                    self.root_native_thread_id = Some(tid.to_string());
                }
                Vec::new()
            }
            "configWarning"
            | "remoteControl/status/changed"
            | "account/updated"
            | "thread/name/updated"
            | "thread/status/changed"
            | "thread/reverted"
            | "item/reasoning/summaryPartAdded"
            | "serverRequest/resolved" => Vec::new(),
            other => {
                self.warnings
                    .push(format!("unmapped codex exact notification: {other}"));
                Vec::new()
            }
        }
    }

    fn subagent_event(&self, sa: &SubagentState) -> Value {
        let mut obj = Map::new();
        obj.insert("id".into(), json!(sa.subagent_id));
        obj.insert("threadId".into(), json!(sa.parent_thread_id));
        obj.insert(
            "runId".into(),
            sa.parent_run_id
                .as_deref()
                .map_or(Value::Null, |r| json!(r)),
        );
        obj.insert("parentNodeId".into(), json!(sa.parent_node_id));
        obj.insert("origin".into(), json!("provider_native"));
        obj.insert("createdBy".into(), json!("agent"));
        obj.insert("driver".into(), json!(DRIVER));
        obj.insert("providerInstanceId".into(), json!(self.instance_id));
        obj.insert("providerThreadId".into(), json!(sa.provider_thread_id));
        obj.insert("childThreadId".into(), json!(sa.app_thread_id));
        obj.insert(
            "nativeTaskRef".into(),
            json!({
                "driver": DRIVER,
                "nativeId": sa.subagent_native_id,
                "strength": "strong"
            }),
        );
        obj.insert("prompt".into(), json!(sa.subagent_prompt));
        obj.insert(
            "title".into(),
            sa.subagent_title
                .as_deref()
                .map_or(Value::Null, |t| json!(t)),
        );
        obj.insert(
            "model".into(),
            sa.subagent_model
                .as_deref()
                .map_or(Value::Null, |m| json!(m)),
        );
        if let Some(ref m) = sa.subagent_model {
            let options = match &sa.subagent_reasoning_effort {
                Some(re) if !re.is_empty() => json!([{"id": "reasoningEffort", "value": re}]),
                _ => json!([]),
            };
            obj.insert(
                "modelSelection".into(),
                json!({"instanceId": self.instance_id, "model": m, "options": options}),
            );
        }
        obj.insert("status".into(), json!(sa.subagent_status));
        obj.insert(
            "result".into(),
            sa.subagent_result
                .as_deref()
                .map_or(Value::Null, |r| json!(r)),
        );
        obj.insert("startedAt".into(), json!(sa.subagent_started_at));
        obj.insert(
            "completedAt".into(),
            sa.subagent_completed_at
                .as_deref()
                .map_or(Value::Null, |c| json!(c)),
        );
        obj.insert("updatedAt".into(), json!(TS));
        if let Some(ref prog) = sa.subagent_progress {
            obj.insert("progress".into(), json!(prog));
        }
        json!({
            "type": "subagent.updated",
            "driver": DRIVER,
            "subagent": Value::Object(obj),
        })
    }

    fn subagent_turn_item_event(&self, sa: &SubagentState) -> Value {
        let mut ti = Map::new();
        ti.insert("id".into(), json!(sa.subagent_turn_item_id));
        ti.insert("threadId".into(), json!(sa.parent_thread_id));
        ti.insert(
            "runId".into(),
            sa.parent_run_id
                .as_deref()
                .map_or(Value::Null, |r| json!(r)),
        );
        ti.insert("nodeId".into(), json!(sa.subagent_id));
        ti.insert("providerThreadId".into(), json!(sa.provider_thread_id));
        ti.insert("providerTurnId".into(), json!(sa.parent_provider_turn_id));
        ti.insert(
            "nativeItemRef".into(),
            json!({
                "driver": DRIVER,
                "nativeId": sa.subagent_native_id,
                "strength": "strong"
            }),
        );
        ti.insert("parentItemId".into(), Value::Null);
        ti.insert("ordinal".into(), json!(sa.subagent_turn_item_ordinal));
        ti.insert("status".into(), json!(sa.subagent_status));
        ti.insert(
            "title".into(),
            sa.subagent_title
                .as_deref()
                .map_or(Value::Null, |t| json!(t)),
        );
        ti.insert("startedAt".into(), json!(sa.subagent_started_at));
        ti.insert(
            "completedAt".into(),
            sa.subagent_completed_at
                .as_deref()
                .map_or(Value::Null, |c| json!(c)),
        );
        ti.insert("updatedAt".into(), json!(TS));
        ti.insert("type".into(), json!("subagent"));
        ti.insert("subagentId".into(), json!(sa.subagent_id));
        ti.insert("origin".into(), json!("provider_native"));
        ti.insert("driver".into(), json!(DRIVER));
        ti.insert("providerInstanceId".into(), json!(self.instance_id));
        ti.insert("childThreadId".into(), json!(sa.app_thread_id));
        ti.insert("prompt".into(), json!(sa.subagent_prompt));
        ti.insert(
            "result".into(),
            sa.subagent_result
                .as_deref()
                .map_or(Value::Null, |r| json!(r)),
        );
        if let Some(ref prog) = sa.subagent_progress {
            ti.insert("progress".into(), json!(prog));
        }
        json!({
            "type": "turn_item.updated",
            "driver": DRIVER,
            "turnItem": Value::Object(ti),
        })
    }

    fn subagent_child_provider_thread_event(
        &self,
        sa: &SubagentState,
        status: &str,
        updated_at: &str,
    ) -> Value {
        json!({
            "type": "provider_thread.updated",
            "driver": DRIVER,
            "providerThread": {
                "id": sa.provider_thread_id,
                "driver": DRIVER,
                "providerInstanceId": self.instance_id,
                "providerSessionId": self.session_id,
                "appThreadId": sa.app_thread_id,
                "ownerNodeId": null,
                "nativeThreadRef": {
                    "driver": DRIVER,
                    "nativeId": sa.native_thread_id,
                    "strength": "strong"
                },
                "nativeConversationHeadRef": null,
                "status": status,
                "firstRunOrdinal": null,
                "lastRunOrdinal": null,
                "handoffIds": [],
                "forkedFrom": {
                    "providerThreadId": sa.forked_from_provider_thread_id,
                    "providerTurnId": sa.forked_from_provider_turn_id
                },
                "createdAt": TS,
                "updatedAt": updated_at
            }
        })
    }

    fn allocate_thread_ordinal(&mut self, parent_tid: &str, key: &str) -> u64 {
        if let Some(parent) = self.subagents.get_mut(parent_tid) {
            if let Some(&ord) = parent.item_ordinals.get(key) {
                return ord;
            }
            let ord = parent.next_item_ordinal;
            parent.next_item_ordinal += 1;
            parent.item_ordinals.insert(key.to_string(), ord);
            ord
        } else {
            self.allocate_ordinal(key)
        }
    }

    fn handle_collab_tool_call(
        &mut self,
        parent_tid: &str,
        item: &Value,
        started: bool,
    ) -> Vec<Value> {
        if started {
            return Vec::new();
        }
        let tool = item.get("tool").and_then(Value::as_str).unwrap_or("");
        let item_id = item.get("id").and_then(Value::as_str).unwrap_or("");
        let receivers: Vec<String> = item
            .get("receiverThreadIds")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();
        let states = item.get("agentsStates").and_then(Value::as_object);
        let mut out = Vec::new();
        match tool {
            "spawnAgent" => {
                let prompt = item
                    .get("prompt")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let model = item
                    .get("model")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(String::from);
                let reasoning_effort = item
                    .get("reasoningEffort")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(String::from);
                let title = if prompt.chars().count() > 72 {
                    let mut t: String = prompt.chars().take(69).collect();
                    t.push_str("...");
                    t
                } else {
                    prompt.clone()
                };
                for child_tid in receivers {
                    if self.subagents.contains_key(&child_tid) {
                        continue;
                    }
                    let native_id = format!("{item_id}:{child_tid}");
                    let encoded = ids::encode(&native_id);
                    let subagent_id = format!("node:provider:{DRIVER}:native-item:{encoded}");
                    let child_root_node_id =
                        format!("node:provider:{DRIVER}:native-item:{encoded}%3Athread-root");
                    let turn_item_id = format!("turn-item:provider:{DRIVER}:native-item:{encoded}");
                    let prompt_native_id = format!("{native_id}:prompt");
                    let prompt_enc = ids::encode(&prompt_native_id);
                    let prompt_msg_id =
                        format!("message:provider:{DRIVER}:native-item:{prompt_enc}");
                    let prompt_ti_id =
                        format!("turn-item:provider:{DRIVER}:native-item:{prompt_enc}");
                    let child_app_thread_id = ids::subagent_thread(DRIVER, &child_tid);
                    let child_provider_thread_id =
                        format!("provider-thread:provider:{DRIVER}:native-thread:{child_tid}");
                    let ord = self.allocate_thread_ordinal(parent_tid, &native_id);
                    let (
                        parent_thread_id,
                        parent_run_id,
                        parent_node_id,
                        parent_provider_turn_id,
                        parent_provider_thread_id,
                        root_subagent_node_id,
                    ) = if let Some(parent_sa) = self.subagents.get_mut(parent_tid) {
                        parent_sa.has_subagents = true;
                        (
                            parent_sa.app_thread_id.clone(),
                            None,
                            parent_sa.child_root_node_id.clone(),
                            parent_sa.turn_id.clone().unwrap_or_default(),
                            parent_sa.provider_thread_id.clone(),
                            parent_sa.root_subagent_node_id.clone(),
                        )
                    } else {
                        self.root_has_subagents = true;
                        (
                            self.app_thread_id.clone(),
                            Some(self.current_run_id()),
                            self.current_root_node_id(),
                            self.turn_id.clone(),
                            self.provider_thread_id.clone(),
                            subagent_id.clone(),
                        )
                    };
                    let mut sa = SubagentState {
                        native_thread_id: child_tid.clone(),
                        root_subagent_node_id,
                        app_thread_id: child_app_thread_id,
                        provider_thread_id: child_provider_thread_id,
                        subagent_id,
                        subagent_turn_item_id: turn_item_id,
                        subagent_turn_item_ordinal: ord,
                        subagent_native_id: native_id,
                        subagent_native_item_id: item_id.to_string(),
                        subagent_title: None,
                        subagent_prompt: prompt.clone(),
                        subagent_model: model.clone(),
                        subagent_reasoning_effort: reasoning_effort.clone(),
                        is_collab: true,
                        subagent_status: "running".to_string(),
                        subagent_result: None,
                        subagent_progress: None,
                        subagent_started_at: TS.to_string(),
                        subagent_completed_at: None,
                        child_root_node_id,
                        parent_thread_id,
                        parent_run_id,
                        parent_node_id,
                        parent_provider_turn_id,
                        turn_id: None,
                        native_turn_id: None,
                        turn_ordinal: 0,
                        next_item_ordinal: 101,
                        item_ordinals: HashMap::new(),
                        item_started_at: HashMap::new(),
                        has_subagents: false,
                        forked_from_provider_thread_id: parent_provider_thread_id,
                        forked_from_provider_turn_id: self
                            .subagents
                            .get(parent_tid)
                            .and_then(|p| p.turn_id.clone())
                            .unwrap_or_else(|| self.turn_id.clone()),
                        emitted_user_messages: HashSet::new(),
                        skip_prompt_echo: Some(prompt.clone()),
                    };
                    let parent_run_val = sa
                        .parent_run_id
                        .as_deref()
                        .map_or(Value::Null, |r| json!(r));
                    let sel_model = model.as_deref().unwrap_or(&self.model);
                    let sel_opts = match &reasoning_effort {
                        Some(re) if !re.is_empty() => {
                            json!([{"id": "reasoningEffort", "value": re}])
                        }
                        _ => json!([]),
                    };
                    out.push(json!({
                        "type": "app_thread.created",
                        "driver": DRIVER,
                        "appThread": {
                            "createdBy": "agent",
                            "creationSource": "provider",
                            "id": sa.app_thread_id,
                            "projectId": self.turn.project_id,
                            "title": title,
                            "providerInstanceId": self.instance_id,
                            "modelSelection": {
                                "instanceId": self.instance_id,
                                "model": sel_model,
                                "options": sel_opts
                            },
                            "runtimeMode": "full-access",
                            "interactionMode": "default",
                            "branch": null,
                            "worktreePath": null,
                            "pullRequests": [],
                            "activeProviderThreadId": sa.provider_thread_id,
                            "lineage": {
                                "parentThreadId": sa.parent_thread_id,
                                "relationshipToParent": "subagent",
                                "rootThreadId": self.app_thread_id
                            },
                            "forkedFrom": {
                                "type": "node",
                                "nodeId": sa.subagent_id
                            },
                            "createdAt": TS,
                            "updatedAt": TS,
                            "archivedAt": null,
                            "settledOverride": null,
                            "settledAt": null,
                            "snoozedUntil": null,
                            "snoozedAt": null,
                            "lastVisitedAt": null,
                            "deletedAt": null,
                            "titleRegeneration": null,
                            "titleRenamed": false,
                            "linkedPullRequest": null,
                            "issues": [],
                            "pinnedAt": null,
                            "pinOrderKey": null,
                            "autoSettleDisabledAt": null,
                            "guestShare": null
                        }
                    }));
                    out.push(json!({
                        "type": "node.updated",
                        "driver": DRIVER,
                        "node": {
                            "id": sa.subagent_id,
                            "threadId": sa.parent_thread_id,
                            "runId": parent_run_val,
                            "parentNodeId": sa.parent_node_id,
                            "rootNodeId": sa.parent_node_id,
                            "kind": "subagent",
                            "status": "running",
                            "countsForRun": false,
                            "providerThreadId": sa.provider_thread_id,
                            "providerTurnId": sa.parent_provider_turn_id,
                            "nativeItemRef": {
                                "driver": DRIVER,
                                "nativeId": sa.subagent_native_item_id,
                                "strength": "strong"
                            },
                            "runtimeRequestId": null,
                            "checkpointScopeId": null,
                            "startedAt": TS,
                            "completedAt": null
                        }
                    }));
                    out.push(json!({
                        "type": "node.updated",
                        "driver": DRIVER,
                        "node": {
                            "id": sa.child_root_node_id,
                            "threadId": sa.app_thread_id,
                            "runId": null,
                            "parentNodeId": null,
                            "rootNodeId": sa.child_root_node_id,
                            "kind": "root_turn",
                            "status": "running",
                            "countsForRun": false,
                            "providerThreadId": sa.provider_thread_id,
                            "providerTurnId": null,
                            "nativeItemRef": {
                                "driver": DRIVER,
                                "nativeId": sa.subagent_native_id,
                                "strength": "strong"
                            },
                            "runtimeRequestId": null,
                            "checkpointScopeId": null,
                            "startedAt": TS,
                            "completedAt": null
                        }
                    }));
                    out.push(self.subagent_child_provider_thread_event(&sa, "idle", TS));
                    out.push(json!({
                        "type": "message.updated",
                        "driver": DRIVER,
                        "message": {
                            "createdBy": "agent",
                            "creationSource": "provider",
                            "id": prompt_msg_id,
                            "threadId": sa.app_thread_id,
                            "runId": null,
                            "nodeId": sa.child_root_node_id,
                            "role": "user",
                            "senderThreadId": sa.parent_thread_id,
                            "text": prompt,
                            "attachments": [],
                            "streaming": false,
                            "createdAt": TS,
                            "updatedAt": TS
                        }
                    }));
                    out.push(json!({
                        "type": "turn_item.updated",
                        "driver": DRIVER,
                        "turnItem": {
                            "id": prompt_ti_id,
                            "threadId": sa.app_thread_id,
                            "runId": null,
                            "nodeId": sa.child_root_node_id,
                            "providerThreadId": sa.provider_thread_id,
                            "providerTurnId": null,
                            "nativeItemRef": {
                                "driver": DRIVER,
                                "nativeId": prompt_native_id,
                                "strength": "strong"
                            },
                            "parentItemId": null,
                            "ordinal": 100,
                            "status": "completed",
                            "title": null,
                            "startedAt": TS,
                            "completedAt": TS,
                            "updatedAt": TS,
                            "messageId": prompt_msg_id,
                            "text": prompt,
                            "createdBy": "agent",
                            "creationSource": "provider",
                            "type": "user_message",
                            "senderThreadId": sa.parent_thread_id,
                            "inputIntent": "turn_start",
                            "attachments": []
                        }
                    }));
                    out.push(self.subagent_event(&sa));
                    out.push(self.subagent_turn_item_event(&sa));
                    if states
                        .and_then(|m| m.get(&child_tid))
                        .and_then(|s| s.get("status"))
                        .and_then(Value::as_str)
                        == Some("pendingInit")
                    {
                        sa.subagent_status = "pending".to_string();
                        out.push(self.subagent_event(&sa));
                        out.push(self.subagent_turn_item_event(&sa));
                    }
                    if sa.subagent_model.is_none() {
                        self.child_reads.push(child_tid.clone());
                    }
                    self.subagents.insert(child_tid, sa);
                }
            }
            "wait" => {
                for child_tid in receivers {
                    if let Some(sa) = self.subagents.get_mut(&child_tid) {
                        if let Some(st) = states.and_then(|m| m.get(&child_tid)) {
                            if st.get("status").and_then(Value::as_str) == Some("completed") {
                                sa.subagent_status = "completed".to_string();
                                if sa.subagent_completed_at.is_none() {
                                    sa.subagent_completed_at = Some(TS.to_string());
                                }
                            }
                            if let Some(msg) = st.get("message").and_then(Value::as_str) {
                                sa.subagent_result = Some(msg.to_string());
                            }
                        }
                        let sa = sa.clone();
                        out.push(self.subagent_event(&sa));
                        out.push(self.subagent_turn_item_event(&sa));
                    }
                }
            }
            "resumeAgent" | "sendInput" => {
                for child_tid in receivers {
                    if let Some(sa) = self.subagents.get(&child_tid).cloned() {
                        out.push(self.subagent_event(&sa));
                        out.push(self.subagent_turn_item_event(&sa));
                    }
                }
            }
            _ => {}
        }
        out
    }

    fn handle_subagent_activity(
        &mut self,
        parent_tid: &str,
        item: &Value,
        started: bool,
    ) -> Vec<Value> {
        let kind = item.get("kind").and_then(Value::as_str).unwrap_or("");
        let child_tid = item
            .get("agentThreadId")
            .and_then(Value::as_str)
            .unwrap_or("");
        if kind == "completed" {
            if let Some(sa) = self.subagents.get_mut(child_tid) {
                sa.subagent_status = "completed".to_string();
                if sa.subagent_completed_at.is_none() {
                    sa.subagent_completed_at = Some(TS.to_string());
                }
                let sa = sa.clone();
                return vec![self.subagent_event(&sa), self.subagent_turn_item_event(&sa)];
            }
            return Vec::new();
        }
        if kind != "started" || !started || child_tid.is_empty() {
            return Vec::new();
        }
        if self.subagents.contains_key(child_tid) {
            return Vec::new();
        }
        let item_id = item.get("id").and_then(Value::as_str).unwrap_or("");
        let agent_path = item
            .get("agentPath")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let native_id = format!("{item_id}:{child_tid}");
        let encoded = ids::encode(&native_id);
        let subagent_id = format!("node:provider:{DRIVER}:native-item:{encoded}");
        let child_root_node_id =
            format!("node:provider:{DRIVER}:native-item:{encoded}%3Athread-root");
        let turn_item_id = format!("turn-item:provider:{DRIVER}:native-item:{encoded}");
        let child_app_thread_id = ids::subagent_thread(DRIVER, child_tid);
        let child_provider_thread_id =
            format!("provider-thread:provider:{DRIVER}:native-thread:{child_tid}");
        let ord = self.allocate_thread_ordinal(parent_tid, &native_id);

        let (
            parent_thread_id,
            parent_run_id,
            parent_node_id,
            parent_provider_turn_id,
            parent_provider_thread_id,
            root_subagent_node_id,
        ) = if let Some(parent_sa) = self.subagents.get_mut(parent_tid) {
            parent_sa.has_subagents = true;
            (
                parent_sa.app_thread_id.clone(),
                None,
                parent_sa.child_root_node_id.clone(),
                parent_sa.turn_id.clone().unwrap_or_default(),
                parent_sa.provider_thread_id.clone(),
                parent_sa.root_subagent_node_id.clone(),
            )
        } else {
            self.root_has_subagents = true;
            (
                self.app_thread_id.clone(),
                Some(self.current_run_id()),
                self.current_root_node_id(),
                self.turn_id.clone(),
                self.provider_thread_id.clone(),
                subagent_id.clone(),
            )
        };

        let sa = SubagentState {
            native_thread_id: child_tid.to_string(),
            root_subagent_node_id,
            app_thread_id: child_app_thread_id,
            provider_thread_id: child_provider_thread_id,
            subagent_id,
            subagent_turn_item_id: turn_item_id,
            subagent_turn_item_ordinal: ord,
            subagent_native_id: native_id,
            subagent_native_item_id: item_id.to_string(),
            subagent_title: Some(agent_path),
            subagent_prompt: String::new(),
            subagent_model: None,
            subagent_reasoning_effort: None,
            is_collab: false,
            subagent_status: "running".to_string(),
            subagent_result: None,
            subagent_progress: None,
            subagent_started_at: TS.to_string(),
            subagent_completed_at: None,
            child_root_node_id,
            parent_thread_id,
            parent_run_id,
            parent_node_id,
            parent_provider_turn_id,
            turn_id: None,
            native_turn_id: None,
            turn_ordinal: 0,
            next_item_ordinal: 101,
            item_ordinals: HashMap::new(),
            item_started_at: HashMap::new(),
            has_subagents: false,
            forked_from_provider_thread_id: parent_provider_thread_id,
            forked_from_provider_turn_id: self
                .subagents
                .get(parent_tid)
                .and_then(|p| p.turn_id.clone())
                .unwrap_or_else(|| self.turn_id.clone()),
            emitted_user_messages: HashSet::new(),
            skip_prompt_echo: None,
        };
        let parent_run_val = sa
            .parent_run_id
            .as_deref()
            .map_or(Value::Null, |r| json!(r));
        let out = vec![
            json!({
                "type": "app_thread.created",
                "driver": DRIVER,
                "appThread": {
                    "createdBy": "agent",
                    "creationSource": "provider",
                    "id": sa.app_thread_id,
                    "projectId": self.turn.project_id,
                    "title": sa.subagent_title,
                    "providerInstanceId": self.instance_id,
                    "modelSelection": {
                        "instanceId": self.instance_id,
                        "model": self.model,
                        "options": []
                    },
                    "runtimeMode": "full-access",
                    "interactionMode": "default",
                    "branch": null,
                    "worktreePath": null,
                    "pullRequests": [],
                    "activeProviderThreadId": sa.provider_thread_id,
                    "lineage": {
                        "parentThreadId": sa.parent_thread_id,
                        "relationshipToParent": "subagent",
                        "rootThreadId": self.app_thread_id
                    },
                    "forkedFrom": {
                        "type": "node",
                        "nodeId": sa.subagent_id
                    },
                    "createdAt": TS,
                    "updatedAt": TS,
                    "archivedAt": null,
                    "settledOverride": null,
                    "settledAt": null,
                    "snoozedUntil": null,
                    "snoozedAt": null,
                    "lastVisitedAt": null,
                    "deletedAt": null,
                    "titleRegeneration": null,
                    "titleRenamed": false,
                    "linkedPullRequest": null,
                    "issues": [],
                    "pinnedAt": null,
                    "pinOrderKey": null,
                    "autoSettleDisabledAt": null,
                    "guestShare": null
                }
            }),
            json!({
                "type": "node.updated",
                "driver": DRIVER,
                "node": {
                    "id": sa.subagent_id,
                    "threadId": sa.parent_thread_id,
                    "runId": parent_run_val,
                    "parentNodeId": sa.parent_node_id,
                    "rootNodeId": sa.parent_node_id,
                    "kind": "subagent",
                    "status": "running",
                    "countsForRun": false,
                    "providerThreadId": sa.provider_thread_id,
                    "providerTurnId": sa.parent_provider_turn_id,
                    "nativeItemRef": {
                        "driver": DRIVER,
                        "nativeId": sa.subagent_native_item_id,
                        "strength": "strong"
                    },
                    "runtimeRequestId": null,
                    "checkpointScopeId": null,
                    "startedAt": TS,
                    "completedAt": null
                }
            }),
            json!({
                "type": "node.updated",
                "driver": DRIVER,
                "node": {
                    "id": sa.child_root_node_id,
                    "threadId": sa.app_thread_id,
                    "runId": null,
                    "parentNodeId": null,
                    "rootNodeId": sa.child_root_node_id,
                    "kind": "root_turn",
                    "status": "running",
                    "countsForRun": false,
                    "providerThreadId": sa.provider_thread_id,
                    "providerTurnId": null,
                    "nativeItemRef": {
                        "driver": DRIVER,
                        "nativeId": sa.subagent_native_id,
                        "strength": "strong"
                    },
                    "runtimeRequestId": null,
                    "checkpointScopeId": null,
                    "startedAt": TS,
                    "completedAt": null
                }
            }),
            self.subagent_child_provider_thread_event(&sa, "idle", TS),
            self.subagent_event(&sa),
            self.subagent_turn_item_event(&sa),
        ];
        if sa.subagent_model.is_none() {
            self.child_reads.push(child_tid.to_string());
        }
        self.subagents.insert(child_tid.to_string(), sa);
        out
    }

    fn handle_child_turn_started(&mut self, tid: &str, params: &Value) -> Vec<Value> {
        let turn = params.get("turn").unwrap_or(&Value::Null);
        let native_turn_id = turn
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let started_at = turn
            .get("startedAt")
            .and_then(Value::as_i64)
            .map(|s| format_ms_iso(s * 1000))
            .unwrap_or_else(|| TS.to_string());
        let turn_id = format!("provider-turn:provider:{DRIVER}:native-turn:{native_turn_id}");
        let root_node_id = self.current_root_node_id();
        let root_run_id = self.current_run_id();
        let root_turn_id = self.turn_id.clone();
        let Some(sa) = self.subagents.get_mut(tid) else {
            return Vec::new();
        };
        sa.turn_ordinal += 1;
        sa.next_item_ordinal = sa.turn_ordinal * 100 + 1;
        if sa.is_collab && sa.turn_ordinal >= 2 {
            sa.child_root_node_id = format!(
                "{}%3Athread-root",
                ids::node_from_item(DRIVER, &native_turn_id)
            );
            sa.parent_node_id = root_node_id;
            sa.parent_run_id = Some(root_run_id);
            sa.parent_provider_turn_id = root_turn_id;
        }
        sa.turn_id = Some(turn_id.clone());
        sa.native_turn_id = Some(native_turn_id.clone());
        sa.subagent_started_at = started_at.clone();
        sa.subagent_completed_at = None;
        sa.subagent_result = None;
        sa.subagent_status = "running".to_string();
        sa.has_subagents = false;
        let sa = sa.clone();
        self.usage
            .entry(tid.to_string())
            .or_default()
            .begin(&native_turn_id);
        vec![
            self.subagent_event(&sa),
            self.subagent_turn_item_event(&sa),
            self.subagent_child_provider_thread_event(&sa, "active", TS),
            json!({
                "type": "provider_turn.updated",
                "driver": DRIVER,
                "threadId": sa.app_thread_id,
                "providerTurn": {
                    "id": turn_id,
                    "providerThreadId": sa.provider_thread_id,
                    "nodeId": sa.child_root_node_id,
                    "runAttemptId": null,
                    "nativeTurnRef": {
                        "driver": DRIVER,
                        "nativeId": native_turn_id,
                        "strength": "strong"
                    },
                    "ordinal": sa.turn_ordinal,
                    "status": "running",
                    "startedAt": started_at,
                    "completedAt": null
                }
            }),
            json!({
                "type": "node.updated",
                "driver": DRIVER,
                "node": {
                    "id": sa.child_root_node_id,
                    "threadId": sa.app_thread_id,
                    "runId": null,
                    "parentNodeId": null,
                    "rootNodeId": sa.child_root_node_id,
                    "kind": "root_turn",
                    "status": "running",
                    "countsForRun": false,
                    "providerThreadId": sa.provider_thread_id,
                    "providerTurnId": turn_id,
                    "nativeItemRef": {
                        "driver": DRIVER,
                        "nativeId": sa.subagent_native_id,
                        "strength": "strong"
                    },
                    "runtimeRequestId": null,
                    "checkpointScopeId": null,
                    "startedAt": started_at,
                    "completedAt": null
                }
            }),
        ]
    }

    fn handle_child_item_started(
        &mut self,
        tid: &str,
        params: &Value,
        item: &Value,
        item_type: &str,
    ) -> Vec<Value> {
        let item_id = item.get("id").and_then(Value::as_str).unwrap_or("");
        let started_at = params
            .get("startedAtMs")
            .and_then(Value::as_i64)
            .map(format_ms_iso)
            .unwrap_or_else(|| TS.to_string());
        let Some(sa) = self.subagents.get_mut(tid) else {
            return Vec::new();
        };
        sa.item_started_at
            .insert(item_id.to_string(), started_at.clone());
        if item_type == "userMessage"
            && let Some(content) = item.get("content").and_then(Value::as_array)
            && sa.turn_ordinal >= 2
        {
            let text = content
                .iter()
                .filter_map(|c| c.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n");
            let ord = if let Some(&existing) = sa.item_ordinals.get(item_id) {
                existing
            } else {
                let o = sa.next_item_ordinal;
                sa.next_item_ordinal += 1;
                sa.item_ordinals.insert(item_id.to_string(), o);
                o
            };
            let sa = sa.clone();
            let turn_id = sa.turn_id.clone().unwrap_or_default();
            let msg_id = ids::message_from_item(DRIVER, item_id);
            let turn_item_id = ids::turn_item_from_item(DRIVER, item_id);
            return vec![
                json!({
                    "type": "message.updated",
                    "driver": DRIVER,
                    "message": {
                        "createdBy": "agent",
                        "creationSource": "provider",
                        "id": msg_id,
                        "threadId": sa.app_thread_id,
                        "runId": null,
                        "nodeId": sa.child_root_node_id,
                        "role": "user",
                        "senderThreadId": sa.parent_thread_id,
                        "text": text,
                        "attachments": [],
                        "streaming": false,
                        "createdAt": started_at,
                        "updatedAt": started_at
                    }
                }),
                json!({
                    "type": "turn_item.updated",
                    "driver": DRIVER,
                    "turnItem": {
                        "id": turn_item_id,
                        "threadId": sa.app_thread_id,
                        "runId": null,
                        "nodeId": sa.child_root_node_id,
                        "providerThreadId": sa.provider_thread_id,
                        "providerTurnId": turn_id,
                        "nativeItemRef": {
                            "driver": DRIVER,
                            "nativeId": item_id,
                            "strength": "strong"
                        },
                        "parentItemId": null,
                        "ordinal": ord,
                        "status": "completed",
                        "title": null,
                        "startedAt": started_at,
                        "completedAt": started_at,
                        "updatedAt": started_at,
                        "messageId": msg_id,
                        "text": text,
                        "createdBy": "agent",
                        "creationSource": "provider",
                        "type": "user_message",
                        "senderThreadId": sa.parent_thread_id,
                        "inputIntent": "turn_start",
                        "attachments": []
                    }
                }),
            ];
        }
        if item_type == "commandExecution" {
            let ord = if let Some(&existing) = sa.item_ordinals.get(item_id) {
                existing
            } else {
                let o = sa.next_item_ordinal;
                sa.next_item_ordinal += 1;
                sa.item_ordinals.insert(item_id.to_string(), o);
                o
            };
            let cmd = item.get("command").and_then(Value::as_str).unwrap_or("");
            sa.subagent_progress = Some(cmd.to_string());
            let sa = sa.clone();
            let node_id = ids::node_from_item(DRIVER, item_id);
            let turn_item_id = ids::turn_item_from_item(DRIVER, item_id);
            let turn_id = sa.turn_id.clone().unwrap_or_default();
            return vec![
                json!({
                    "type": "node.updated",
                    "driver": DRIVER,
                    "node": {
                        "id": node_id,
                        "threadId": sa.app_thread_id,
                        "runId": null,
                        "parentNodeId": sa.child_root_node_id,
                        "rootNodeId": sa.child_root_node_id,
                        "kind": "tool_call",
                        "status": "running",
                        "countsForRun": false,
                        "providerThreadId": sa.provider_thread_id,
                        "providerTurnId": turn_id,
                        "nativeItemRef": {
                            "driver": DRIVER,
                            "nativeId": item_id,
                            "strength": "strong"
                        },
                        "runtimeRequestId": null,
                        "checkpointScopeId": null,
                        "startedAt": started_at,
                        "completedAt": null
                    }
                }),
                json!({
                    "type": "turn_item.updated",
                    "driver": DRIVER,
                    "turnItem": {
                        "id": turn_item_id,
                        "threadId": sa.app_thread_id,
                        "runId": null,
                        "nodeId": node_id,
                        "providerThreadId": sa.provider_thread_id,
                        "providerTurnId": turn_id,
                        "nativeItemRef": {
                            "driver": DRIVER,
                            "nativeId": item_id,
                            "strength": "strong"
                        },
                        "parentItemId": null,
                        "ordinal": ord,
                        "status": "running",
                        "title": null,
                        "startedAt": started_at,
                        "completedAt": null,
                        "updatedAt": TS,
                        "type": "command_execution",
                        "input": cmd
                    }
                }),
                self.subagent_event(&sa),
                self.subagent_turn_item_event(&sa),
            ];
        }
        Vec::new()
    }

    fn handle_child_item_completed(
        &mut self,
        tid: &str,
        _params: &Value,
        item: &Value,
        item_type: &str,
    ) -> Vec<Value> {
        let item_id = item.get("id").and_then(Value::as_str).unwrap_or("");
        let Some(sa) = self.subagents.get_mut(tid) else {
            return Vec::new();
        };
        let started_at = sa
            .item_started_at
            .get(item_id)
            .cloned()
            .unwrap_or_else(|| TS.to_string());
        let turn_id = sa.turn_id.clone().unwrap_or_default();
        let native_turn_id = sa.native_turn_id.clone().unwrap_or_default();
        if item_type == "agentMessage" {
            let raw_text = item.get("text").and_then(Value::as_str).unwrap_or("");
            let phase = item
                .get("phase")
                .and_then(Value::as_str)
                .unwrap_or("final_answer");
            let mut out = self.complete_message(&native_turn_id, item);
            if phase != "commentary"
                && !out.is_empty()
                && let Some(sa) = self.subagents.get_mut(tid)
            {
                sa.subagent_result = Some(raw_text.to_string());
                let sa = sa.clone();
                out.push(self.subagent_event(&sa));
                out.push(self.subagent_turn_item_event(&sa));
            }
            return out;
        }
        if item_type == "commandExecution" {
            let status = match item.get("status").and_then(Value::as_str) {
                Some("failed") => "failed",
                Some("declined" | "interrupted") => "cancelled",
                _ => "completed",
            };
            let ord = if let Some(&existing) = sa.item_ordinals.get(item_id) {
                existing
            } else {
                let o = sa.next_item_ordinal;
                sa.next_item_ordinal += 1;
                sa.item_ordinals.insert(item_id.to_string(), o);
                o
            };
            let cmd = item.get("command").and_then(Value::as_str).unwrap_or("");
            let node_id = ids::node_from_item(DRIVER, item_id);
            let turn_item_id = ids::turn_item_from_item(DRIVER, item_id);
            let mut ti = Map::new();
            ti.insert("id".into(), json!(turn_item_id));
            ti.insert("threadId".into(), json!(sa.app_thread_id));
            ti.insert("runId".into(), Value::Null);
            ti.insert("nodeId".into(), json!(node_id));
            ti.insert("providerThreadId".into(), json!(sa.provider_thread_id));
            ti.insert("providerTurnId".into(), json!(turn_id));
            ti.insert(
                "nativeItemRef".into(),
                json!({
                    "driver": DRIVER,
                    "nativeId": item_id,
                    "strength": "strong"
                }),
            );
            ti.insert("parentItemId".into(), Value::Null);
            ti.insert("ordinal".into(), json!(ord));
            ti.insert("status".into(), json!(status));
            ti.insert("title".into(), Value::Null);
            ti.insert("startedAt".into(), json!(started_at));
            ti.insert("completedAt".into(), json!(TS));
            ti.insert("updatedAt".into(), json!(TS));
            ti.insert("type".into(), json!("command_execution"));
            ti.insert("input".into(), json!(cmd));
            if let Some(output) = item.get("aggregatedOutput").and_then(Value::as_str) {
                ti.insert("output".into(), json!(output));
            }
            if let Some(exit_code) = item.get("exitCode").and_then(Value::as_i64) {
                ti.insert("exitCode".into(), json!(exit_code));
            }
            return vec![
                json!({
                    "type": "node.updated",
                    "driver": DRIVER,
                    "node": {
                        "id": node_id,
                        "threadId": sa.app_thread_id,
                        "runId": null,
                        "parentNodeId": sa.child_root_node_id,
                        "rootNodeId": sa.child_root_node_id,
                        "kind": "tool_call",
                        "status": status,
                        "countsForRun": false,
                        "providerThreadId": sa.provider_thread_id,
                        "providerTurnId": turn_id,
                        "nativeItemRef": {
                            "driver": DRIVER,
                            "nativeId": item_id,
                            "strength": "strong"
                        },
                        "runtimeRequestId": null,
                        "checkpointScopeId": null,
                        "startedAt": started_at,
                        "completedAt": TS
                    }
                }),
                json!({
                    "type": "turn_item.updated",
                    "driver": DRIVER,
                    "turnItem": Value::Object(ti),
                }),
            ];
        }
        if item_type == "reasoning" {
            return self.complete_reasoning(&native_turn_id, item);
        }
        if item_type == "userMessage"
            && let Some(content) = item.get("content").and_then(Value::as_array)
        {
            let text = content
                .iter()
                .filter_map(|c| c.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n");
            if sa.turn_ordinal == 1 && sa.skip_prompt_echo.as_deref() == Some(text.as_str()) {
                return Vec::new();
            }
            let msg_id = ids::message_from_item(DRIVER, item_id);
            let turn_item_id = ids::turn_item_from_item(DRIVER, item_id);
            let first = sa.emitted_user_messages.insert(item_id.to_string());
            let ord = if let Some(&existing) = sa.item_ordinals.get(item_id) {
                existing
            } else if first {
                let o = sa.next_item_ordinal;
                sa.next_item_ordinal += 1;
                sa.item_ordinals.insert(item_id.to_string(), o);
                o
            } else {
                100
            };
            return vec![
                json!({
                    "type": "message.updated",
                    "driver": DRIVER,
                    "message": {
                        "createdBy": "agent",
                        "creationSource": "provider",
                        "id": msg_id,
                        "threadId": sa.app_thread_id,
                        "runId": null,
                        "nodeId": sa.child_root_node_id,
                        "role": "user",
                        "senderThreadId": sa.parent_thread_id,
                        "text": text,
                        "attachments": [],
                        "streaming": false,
                        "createdAt": started_at,
                        "updatedAt": started_at
                    }
                }),
                json!({
                    "type": "turn_item.updated",
                    "driver": DRIVER,
                    "turnItem": {
                        "id": turn_item_id,
                        "threadId": sa.app_thread_id,
                        "runId": null,
                        "nodeId": sa.child_root_node_id,
                        "providerThreadId": sa.provider_thread_id,
                        "providerTurnId": turn_id,
                        "nativeItemRef": {
                            "driver": DRIVER,
                            "nativeId": item_id,
                            "strength": "strong"
                        },
                        "parentItemId": null,
                        "ordinal": ord,
                        "status": "completed",
                        "title": null,
                        "startedAt": started_at,
                        "completedAt": started_at,
                        "updatedAt": started_at,
                        "messageId": msg_id,
                        "text": text,
                        "createdBy": "agent",
                        "creationSource": "provider",
                        "type": "user_message",
                        "senderThreadId": sa.parent_thread_id,
                        "inputIntent": "turn_start",
                        "attachments": []
                    }
                }),
            ];
        }
        Vec::new()
    }

    fn handle_child_token_usage(&mut self, tid: &str, params: &Value) -> Vec<Value> {
        let usage = params.get("tokenUsage").unwrap_or(&Value::Null);
        let total = usage.get("total").unwrap_or(&Value::Null);
        let last = usage.get("last").unwrap_or(total);
        let max_tokens = usage
            .get("modelContextWindow")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let input_tok = last.get("inputTokens").and_then(Value::as_i64).unwrap_or(0);
        let cached = last
            .get("cachedInputTokens")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let output_tok = last
            .get("outputTokens")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let reasoning_tok = last
            .get("reasoningOutputTokens")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let used = last
            .get("totalTokens")
            .and_then(Value::as_i64)
            .unwrap_or(input_tok + output_tok);
        let Some(sa) = self.subagents.get_mut(tid) else {
            return Vec::new();
        };
        let turn_id = sa.turn_id.clone().unwrap_or_default();
        let native_turn_id = sa.native_turn_id.clone().unwrap_or_default();
        vec![json!({
            "type": "provider_turn.updated",
            "driver": DRIVER,
            "threadId": sa.app_thread_id,
            "providerTurn": {
                "id": turn_id,
                "providerThreadId": sa.provider_thread_id,
                "nodeId": sa.child_root_node_id,
                "runAttemptId": null,
                "nativeTurnRef": {
                    "driver": DRIVER,
                    "nativeId": native_turn_id,
                    "strength": "strong"
                },
                "ordinal": sa.turn_ordinal,
                "status": "running",
                "startedAt": sa.subagent_started_at,
                "completedAt": null,
                "tokenUsage": {
                    "usedTokens": used,
                    "maxTokens": max_tokens,
                    "inputTokens": input_tok,
                    "cachedInputTokens": cached,
                    "outputTokens": output_tok,
                    "reasoningOutputTokens": reasoning_tok,
                    "updatedAt": TS,
                }
            }
        })]
    }

    fn handle_child_turn_completed(&mut self, tid: &str, params: &Value) -> Vec<Value> {
        let turn_obj = params.get("turn").unwrap_or(&Value::Null);
        let raw_status = turn_obj
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("completed");
        let status = match raw_status {
            "interrupted" => "interrupted",
            "cancelled" => "cancelled",
            "failed" => "failed",
            _ => "completed",
        };
        let completed_at = turn_obj
            .get("completedAt")
            .and_then(Value::as_i64)
            .map(|secs| format_ms_iso(secs * 1000))
            .unwrap_or_else(|| TS.to_string());
        let ending = self
            .subagents
            .get(tid)
            .and_then(|child| child.native_turn_id.clone());
        let mut ended_text = match ending {
            Some(turn) => {
                let mut out: Vec<Value> =
                    self.retry_ended(&turn, status, true).into_iter().collect();
                out.extend(self.end_text(&turn, status != "completed"));
                out.extend(self.finish_items(&turn, status));
                out
            }
            None => Vec::new(),
        };
        let Some(sa) = self.subagents.get_mut(tid) else {
            return ended_text;
        };
        sa.subagent_status = status.to_string();
        // Node keeps the first completion time a child reported.
        sa.subagent_completed_at
            .get_or_insert_with(|| completed_at.clone());
        let has_sub = sa.has_subagents;
        let turn_id = sa.turn_id.clone().unwrap_or_default();
        let native_turn_id = sa.native_turn_id.clone().unwrap_or_default();
        let sa = sa.clone();
        // Codex does not wake a finished turn for its subagent's result.
        if matches!(status, "completed" | "failed")
            && !self.subagents.contains_key(&sa.parent_thread_id)
            && !self.in_turn
        {
            self.wakes.push(wake::subagent(
                sa.subagent_title.as_deref(),
                &sa.subagent_prompt,
                &sa.app_thread_id,
                sa.subagent_result.as_deref(),
                status,
            ));
        }
        let parent_run_val = sa
            .parent_run_id
            .as_deref()
            .map_or(Value::Null, |r| json!(r));
        let mut usage_obj = self.usage.entry(tid.to_string()).or_default().complete(
            &native_turn_id,
            status == "completed",
            has_sub,
        );
        let mut completed_turn = Map::new();
        completed_turn.insert("id".into(), json!(turn_id));
        completed_turn.insert("providerThreadId".into(), json!(sa.provider_thread_id));
        completed_turn.insert("nodeId".into(), json!(sa.child_root_node_id));
        completed_turn.insert("runAttemptId".into(), Value::Null);
        completed_turn.insert(
            "nativeTurnRef".into(),
            json!({
                "driver": DRIVER,
                "nativeId": native_turn_id,
                "strength": "strong"
            }),
        );
        completed_turn.insert("ordinal".into(), json!(sa.turn_ordinal));
        completed_turn.insert("status".into(), json!(status));
        completed_turn.insert("startedAt".into(), json!(sa.subagent_started_at));
        completed_turn.insert("completedAt".into(), json!(completed_at));
        if sa.is_collab
            && let Some(ref m) = sa.subagent_model
        {
            usage_obj.insert("models".into(), json!([m]));
            completed_turn.insert("model".into(), json!(m));
        }
        completed_turn.insert("turnTokenUsage".into(), Value::Object(usage_obj));
        ended_text.extend(vec![
            json!({
                "type": "provider_turn.updated",
                "driver": DRIVER,
                "threadId": sa.app_thread_id,
                "providerTurn": Value::Object(completed_turn)
            }),
            json!({
                "type": "node.updated",
                "driver": DRIVER,
                "node": {
                    "id": sa.child_root_node_id,
                    "threadId": sa.app_thread_id,
                    "runId": null,
                    "parentNodeId": null,
                    "rootNodeId": sa.child_root_node_id,
                    "kind": "root_turn",
                    "status": status,
                    "countsForRun": false,
                    "providerThreadId": sa.provider_thread_id,
                    "providerTurnId": turn_id,
                    "nativeItemRef": {
                        "driver": DRIVER,
                        "nativeId": sa.subagent_native_id,
                        "strength": "strong"
                    },
                    "runtimeRequestId": null,
                    "checkpointScopeId": null,
                    "startedAt": sa.subagent_started_at,
                    "completedAt": completed_at
                }
            }),
            self.subagent_child_provider_thread_event(&sa, "idle", &completed_at),
            json!({
                "type": "node.updated",
                "driver": DRIVER,
                "node": {
                    "id": sa.subagent_id,
                    "threadId": sa.parent_thread_id,
                    "runId": parent_run_val,
                    "parentNodeId": sa.parent_node_id,
                    "rootNodeId": sa.parent_node_id,
                    "kind": "subagent",
                    "status": status,
                    "countsForRun": false,
                    "providerThreadId": sa.provider_thread_id,
                    "providerTurnId": sa.parent_provider_turn_id,
                    "nativeItemRef": {
                        "driver": DRIVER,
                        "nativeId": sa.subagent_native_id,
                        "strength": "strong"
                    },
                    "runtimeRequestId": null,
                    "checkpointScopeId": null,
                    "startedAt": sa.subagent_started_at,
                    "completedAt": completed_at
                }
            }),
            self.subagent_event(&sa),
            self.subagent_turn_item_event(&sa),
        ]);
        ended_text
    }
}

fn build_file_change_payload(item: &Value) -> (String, String, Value) {
    let mut file_name = String::new();
    let mut diffs = Vec::new();
    let mut changes = Vec::new();
    if let Some(arr) = item.get("changes").and_then(Value::as_array) {
        for ch in arr {
            let path = ch.get("path").and_then(Value::as_str).unwrap_or("");
            let op = ch
                .get("kind")
                .and_then(|k| k.get("type"))
                .and_then(Value::as_str)
                .unwrap_or("update");
            if file_name.is_empty() {
                file_name = path.to_string();
            }
            changes.push(json!({ "operation": op, "path": path }));
            if let Some(raw_diff) = ch.get("diff").and_then(Value::as_str) {
                if op == "add" {
                    let lines: Vec<&str> = raw_diff.split_inclusive('\n').collect();
                    let body = lines.iter().map(|l| format!("+{l}")).collect::<String>();
                    let body_nl = if body.ends_with('\n') {
                        body
                    } else {
                        format!("{body}\n")
                    };
                    diffs.push(format!(
                        "diff --git \"a/{path}\" \"b/{path}\"\nnew file mode 100644\n--- /dev/null\n+++ \"b/{path}\"\n@@ -0,0 +1,{} @@\n{body_nl}",
                        lines.len().max(1)
                    ));
                } else {
                    diffs.push(raw_diff.to_string());
                }
            }
        }
    }
    (file_name, diffs.join("\n"), Value::Array(changes))
}

/// What kind of approval a grant of permissions is, and the lines it shows.
fn permissions_request(permissions: &Value) -> (&'static str, Option<String>) {
    let file_system = &permissions["fileSystem"];
    let entries: Vec<&Value> = file_system["entries"]
        .as_array()
        .into_iter()
        .flatten()
        .collect();
    let paths = |access: &str| {
        file_system[access]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
    };
    let requests = |access: &str| {
        !paths(access).is_empty() || entries.iter().any(|entry| entry["access"] == access)
    };
    let kind = if requests("write") {
        "file-change"
    } else if requests("read") {
        "file-read"
    } else {
        "command"
    };
    let mut lines: Vec<String> = Vec::new();
    let mut add = |line: String| {
        if !lines.contains(&line) {
            lines.push(line);
        }
    };
    for access in ["read", "write"] {
        for path in paths(access) {
            add(format!("{access} {path}"));
        }
    }
    for entry in &entries {
        let access = entry["access"].as_str().unwrap_or_default();
        add(format!("{access} {}", path_label(&entry["path"])));
    }
    if permissions["network"]["enabled"] == true {
        add("network".to_string());
    }
    let prompt = (!lines.is_empty()).then(|| lines.join("\n"));
    (kind, prompt)
}

/// `codexFileSystemPathLabel`.
fn path_label(path: &Value) -> String {
    let text = |value: &Value| value.as_str().unwrap_or_default().to_string();
    let joined = |parts: [&Value; 2]| {
        parts
            .iter()
            .filter_map(|part| part.as_str())
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("/")
    };
    match path["type"].as_str() {
        Some("path") => text(&path["path"]),
        Some("glob_pattern") => text(&path["pattern"]),
        _ => {
            let special = &path["value"];
            match special["kind"].as_str() {
                Some("root") => "/ (entire filesystem)".to_string(),
                Some("slash_tmp") => "/tmp".to_string(),
                Some("tmpdir") => "temporary directory".to_string(),
                Some("minimal") => "minimal system paths".to_string(),
                Some("project_roots") => joined([&json!("project roots"), &special["subpath"]]),
                _ => Some(joined([&special["path"], &special["subpath"]]))
                    .filter(|label| !label.is_empty())
                    .unwrap_or_else(|| "unknown path".to_string()),
            }
        }
    }
}

pub(crate) fn format_ms_iso(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let rem_ms = ms.rem_euclid(1000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let h = rem / 3_600;
    let m = (rem % 3_600) / 60;
    let s = rem % 60;
    let (y, mo, d) = civil_from_days(days);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}.{rem_ms:03}Z")
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let mo = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let y = y + i64::from(mo <= 2);
    (y, mo, d)
}
