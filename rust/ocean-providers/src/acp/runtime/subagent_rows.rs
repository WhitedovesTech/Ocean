//! The rows of native subagents, and the following of their transcripts, as
//! `emitSubagent` of provider-acp's adapter.

use super::*;
use crate::acp::subagents::{ChildView, Sibling, SubagentReport, TranscriptRequest};

const TRANSCRIPT_POLLS_MS: [u64; 3] = [1_000, 2_000, 5_000];
/// A subagent can be idle before its transcript records the closing reply.
const TRAILING_POLLS_MS: [u64; 10] = [
    500, 1_000, 1_500, 2_000, 2_000, 3_000, 4_000, 5_000, 5_000, 6_000,
];

#[derive(Debug, Clone)]
pub(super) struct SubagentState {
    pub(super) status: String,
    /// Its launch has ended, and its records say it still works.
    pub(super) at_work: bool,
    call_id: String,
    child_thread_id: String,
    prompt: String,
    title: String,
    model: Option<String>,
    result: Option<String>,
    child_session_id: Option<String>,
    ordinal: u64,
    started_at: String,
    /// The launching tool call, as its updates add up.
    tool: Value,
    child: Arc<Mutex<ChildView>>,
}

/// Where a subagent's rows sit in the parent's turn.
#[derive(Debug, Clone)]
struct Parent {
    instance_id: String,
    thread_id: String,
    run_id: String,
    root_node_id: String,
    provider_thread_id: String,
    provider_turn_id: String,
    root_session_id: String,
}

impl Parent {
    fn of(instance_id: &str, turn: &ActiveTurn) -> Self {
        Self {
            instance_id: instance_id.into(),
            thread_id: turn.thread_id.clone(),
            run_id: turn.run_id.clone(),
            root_node_id: turn.root_node_id.clone(),
            provider_thread_id: turn.provider_thread_id.clone(),
            provider_turn_id: turn.provider_turn_id.clone(),
            root_session_id: turn.native_session_id.clone(),
        }
    }
}

impl SubagentState {
    fn open(&self) -> bool {
        matches!(self.status.as_str(), "pending" | "running")
    }

    fn request(&self, siblings: Vec<Sibling>, finalize: bool) -> TranscriptRequest {
        let root_session_id = self
            .child
            .lock()
            .map(|child| child.root_session_id.clone())
            .unwrap_or_default();
        TranscriptRequest {
            root_session_id,
            task_id: self.call_id.clone(),
            child_session_id: self.child_session_id.clone(),
            title: self.title.clone(),
            prompt: self.prompt.clone(),
            siblings,
            finalize,
        }
    }

    fn result_or_reply(&self) -> Option<String> {
        self.result.clone().or_else(|| {
            self.child
                .lock()
                .ok()
                .map(|child| child.assistant_text.clone())
                .filter(|reply| !reply.is_empty())
        })
    }
}

fn siblings_of(turn: &ActiveTurn, call_id: &str) -> Vec<Sibling> {
    turn.subagents
        .values()
        .filter(|other| other.call_id != call_id)
        .map(|other| Sibling {
            task_id: other.call_id.clone(),
            title: other.title.clone(),
            prompt: other.prompt.clone(),
        })
        .collect()
}

fn thread_title(parent_title: &str, title: &str, prompt: &str, ordinal: usize) -> String {
    let detail = [title, prompt]
        .into_iter()
        .map(str::trim)
        .find(|text| !text.is_empty());
    let Some(detail) = detail else {
        return format!("{parent_title} subagent {ordinal}");
    };
    if detail.chars().count() <= 72 {
        detail.into()
    } else {
        format!("{}...", detail.chars().take(69).collect::<String>())
    }
}

impl AcpSession {
    /// The events for a tool call that launches subagents; `None` for any other.
    pub(super) fn subagent_update(
        &self,
        instance_id: &str,
        turn: &mut ActiveTurn,
        call_id: &str,
        update: &Value,
        now: &str,
    ) -> Option<Vec<Value>> {
        let known = turn.subagents.get(call_id);
        let mut tool = known.map_or_else(|| json!({}), |sub| sub.tool.clone());
        if let (Some(merged), Some(update)) = (tool.as_object_mut(), update.as_object()) {
            for (key, value) in update {
                if !value.is_null() {
                    merged.insert(key.clone(), value.clone());
                }
            }
        }
        let report = self.flavor.subagent_report(&tool)?;
        // A failed launch stays failed.
        if known.is_some_and(|sub| sub.status == "failed") && report.status != "failed" {
            return Some(Vec::new());
        }
        let parent = Parent::of(instance_id, turn);
        let mut out = Vec::new();
        turn.has_subagents = true;
        let mut sub = match turn.subagents.get(call_id) {
            Some(sub) => sub.clone(),
            None => {
                let ordinal = turn.resolve_ordinal(call_id);
                let sub = self.new_subagent(&parent, turn, &report, ordinal, now);
                self.launch_events(&parent, turn, &sub, &mut out);
                sub
            }
        };
        sub.tool = tool;
        sub.status = report.status.into();
        sub.model = report.model.or(sub.model);
        sub.result = report.result.or(sub.result);
        sub.child_session_id = sub.child_session_id.or(report.child_session_id);
        if !sub.open() {
            let siblings = siblings_of(turn, call_id);
            self.drain_now(&sub, siblings, now, &mut out);
        }
        self.row_events(&parent, &sub, now, &mut out);
        turn.subagents.insert(call_id.to_string(), sub);
        Some(out)
    }

    fn new_subagent(
        &self,
        parent: &Parent,
        turn: &ActiveTurn,
        report: &SubagentReport,
        ordinal: u64,
        now: &str,
    ) -> SubagentState {
        let driver = self.flavor.driver();
        let native_thread = format!("{}:task:{}", turn.native_session_id, report.task_id);
        let child_key = ids::join(
            "thread",
            &[
                "provider",
                driver,
                "provider-instance",
                &parent.instance_id,
                "native-thread",
                &native_thread,
            ],
        );
        let child_thread_id = {
            use sha2::{Digest, Sha256};
            let digest = Sha256::digest(child_key.as_bytes());
            let mut out = String::from("thread:subagent:");
            for byte in digest.iter().take(8) {
                use std::fmt::Write;
                let _ = write!(out, "{byte:02x}");
            }
            out
        };
        let scoped = scoped_native_id(&parent.instance_id, &report.task_id);
        let child = ChildView::new(
            driver,
            &parent.instance_id,
            child_thread_id.clone(),
            ids::node_from_item(driver, &format!("{scoped}:child-root")),
            parent.thread_id.clone(),
            parent.root_session_id.clone(),
            report.task_id.clone(),
        );
        SubagentState {
            status: report.status.into(),
            at_work: false,
            call_id: report.task_id.clone(),
            child_thread_id,
            prompt: report.prompt.clone(),
            title: report.title.clone(),
            model: report.model.clone(),
            result: None,
            child_session_id: report.child_session_id.clone(),
            ordinal,
            started_at: now.into(),
            tool: json!({}),
            child: Arc::new(Mutex::new(child)),
        }
    }

    /// The child thread and the prompt it was given.
    fn launch_events(
        &self,
        parent: &Parent,
        turn: &ActiveTurn,
        sub: &SubagentState,
        out: &mut Vec<Value>,
    ) {
        let driver = self.flavor.driver();
        let instance_id = &parent.instance_id;
        let scoped = scoped_native_id(instance_id, &sub.call_id);
        let node_id = ids::node_from_item(driver, &scoped);
        let child_root_id = ids::node_from_item(driver, &format!("{scoped}:child-root"));
        let thread = |key: &str, fallback: &str| {
            turn.app_thread
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or(fallback)
                .to_string()
        };
        let mut model = turn
            .app_thread
            .get("modelSelection")
            .cloned()
            .unwrap_or_else(|| json!({ "instanceId": instance_id, "model": Value::Null }));
        if let Some(named) = &sub.model {
            model["model"] = json!(named);
        }
        let root_thread = turn.app_thread["lineage"]["rootThreadId"]
            .as_str()
            .unwrap_or(&turn.thread_id);
        let title = thread_title(
            &thread("title", "Thread"),
            &sub.title,
            &sub.prompt,
            turn.subagents.len() + 1,
        );
        out.push(json!({
            "type": "app_thread.created",
            "driver": driver,
            "appThread": {
                "id": sub.child_thread_id,
                "createdBy": "agent",
                "creationSource": "provider",
                "projectId": thread("projectId", "project:adapter-harness"),
                "title": title,
                "providerInstanceId": instance_id,
                "modelSelection": model,
                "runtimeMode": thread("runtimeMode", "full-access"),
                "interactionMode": thread("interactionMode", "default"),
                "branch": turn.app_thread.get("branch").cloned().unwrap_or(Value::Null),
                "worktreePath": turn.app_thread.get("worktreePath").cloned().unwrap_or(Value::Null),
                "activeProviderThreadId": Value::Null,
                "lineage": {
                    "parentThreadId": turn.thread_id,
                    "relationshipToParent": "subagent",
                    "rootThreadId": root_thread,
                },
                "forkedFrom": { "type": "node", "nodeId": node_id },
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
        let message_id = ids::message_from_item(driver, &prompt_scoped);
        out.push(json!({
            "type": "message.updated",
            "driver": driver,
            "message": {
                "createdBy": "agent",
                "creationSource": "provider",
                "id": message_id,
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
        out.push(json!({
            "type": "turn_item.updated",
            "driver": driver,
            "turnItem": {
                "id": ids::turn_item_from_item(driver, &prompt_scoped),
                "threadId": sub.child_thread_id,
                "runId": Value::Null,
                "nodeId": child_root_id,
                "providerThreadId": Value::Null,
                "providerTurnId": Value::Null,
                "nativeItemRef": {
                    "driver": driver,
                    "nativeId": format!("{}:prompt", sub.call_id),
                    "strength": "weak",
                },
                "parentItemId": Value::Null,
                "ordinal": 100,
                "status": "completed",
                "title": Value::Null,
                "startedAt": sub.started_at,
                "completedAt": sub.started_at,
                "updatedAt": sub.started_at,
                "messageId": message_id,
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

    /// The subagent's record, its row in the parent and its own thread's root.
    fn row_events(&self, parent: &Parent, sub: &SubagentState, now: &str, out: &mut Vec<Value>) {
        let driver = self.flavor.driver();
        let scoped = scoped_native_id(&parent.instance_id, &sub.call_id);
        let node_id = ids::node_from_item(driver, &scoped);
        let child_root_id = ids::node_from_item(driver, &format!("{scoped}:child-root"));
        let native_ref = json!({
            "driver": driver,
            "nativeId": sub.call_id,
            "strength": "strong",
        });
        let completed = if sub.open() { Value::Null } else { json!(now) };
        let result = sub.result_or_reply();
        out.push(json!({
            "type": "node.updated",
            "driver": driver,
            "node": {
                "id": node_id,
                "threadId": parent.thread_id,
                "runId": parent.run_id,
                "parentNodeId": parent.root_node_id,
                "rootNodeId": parent.root_node_id,
                "kind": "subagent",
                "status": sub.status,
                "countsForRun": false,
                "providerThreadId": parent.provider_thread_id,
                "providerTurnId": parent.provider_turn_id,
                "nativeItemRef": native_ref,
                "runtimeRequestId": Value::Null,
                "checkpointScopeId": Value::Null,
                "startedAt": sub.started_at,
                "completedAt": completed,
            },
        }));
        out.push(self.subagent_event(parent, sub, now));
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
                "status": sub.status,
                "countsForRun": false,
                "providerThreadId": Value::Null,
                "providerTurnId": Value::Null,
                "nativeItemRef": native_ref,
                "runtimeRequestId": Value::Null,
                "checkpointScopeId": Value::Null,
                "startedAt": sub.started_at,
                "completedAt": completed,
            },
        }));
        out.push(json!({
            "type": "turn_item.updated",
            "driver": driver,
            "turnItem": {
                "id": ids::turn_item_from_item(driver, &scoped),
                "threadId": parent.thread_id,
                "runId": parent.run_id,
                "nodeId": node_id,
                "providerThreadId": parent.provider_thread_id,
                "providerTurnId": parent.provider_turn_id,
                "nativeItemRef": native_ref,
                "parentItemId": Value::Null,
                "ordinal": sub.ordinal,
                "status": sub.status,
                "title": sub.title,
                "startedAt": sub.started_at,
                "completedAt": completed,
                "updatedAt": now,
                "type": "subagent",
                "subagentId": node_id,
                "origin": "provider_native",
                "driver": driver,
                "providerInstanceId": parent.instance_id,
                "childThreadId": sub.child_thread_id,
                "prompt": sub.prompt,
                "result": result,
            },
        }));
    }

    fn subagent_event(&self, parent: &Parent, sub: &SubagentState, now: &str) -> Value {
        let driver = self.flavor.driver();
        let scoped = scoped_native_id(&parent.instance_id, &sub.call_id);
        let completed = if sub.open() { Value::Null } else { json!(now) };
        json!({
            "type": "subagent.updated",
            "driver": driver,
            "subagent": {
                "id": ids::node_from_item(driver, &scoped),
                "threadId": parent.thread_id,
                "runId": parent.run_id,
                "parentNodeId": parent.root_node_id,
                "origin": "provider_native",
                "createdBy": "agent",
                "driver": driver,
                "providerInstanceId": parent.instance_id,
                "providerThreadId": Value::Null,
                "childThreadId": sub.child_thread_id,
                "nativeTaskRef": {
                    "driver": driver,
                    "nativeId": sub.call_id,
                    "strength": "strong",
                },
                "prompt": sub.prompt,
                "title": sub.title,
                "result": sub.result_or_reply(),
                "startedAt": sub.started_at,
                "model": sub.model,
                "status": sub.status,
                "completedAt": completed,
                "updatedAt": now,
            },
        })
    }

    /// Reads the whole transcript once, for a subagent that has stopped.
    fn drain_now(
        &self,
        sub: &SubagentState,
        siblings: Vec<Sibling>,
        now: &str,
        out: &mut Vec<Value>,
    ) {
        let Some(read) = self.flavor.transcript_reader() else {
            return;
        };
        let transcript = read(&sub.request(siblings, true));
        if let Ok(mut child) = sub.child.lock() {
            out.extend(child.project(&transcript.entries, true, now));
        }
    }

    /// Ends the turn's subagents: one still running is idle when the turn
    /// completed. Returns whether any of them had failed.
    pub(super) fn settle_subagents(
        &self,
        instance_id: &str,
        turn: &mut ActiveTurn,
        status: &str,
        now: &str,
        out: &mut Vec<Value>,
    ) -> bool {
        let parent = Parent::of(instance_id, turn);
        let mut failed = false;
        let mut subagents: Vec<SubagentState> = turn.subagents.values().cloned().collect();
        subagents.sort_by_key(|sub| sub.ordinal);
        for sub in subagents {
            if let Ok(mut child) = sub.child.lock() {
                child.closed = true;
            }
            if sub.status == "failed" {
                failed = true;
                continue;
            }
            if sub.open() {
                let status = if status == "completed" {
                    "idle"
                } else {
                    status
                };
                self.stop_subagent(&parent, turn, sub, status, now, out);
            }
        }
        failed
    }

    /// A subagent that has stopped: its transcript is read out and its rows closed.
    fn stop_subagent(
        &self,
        parent: &Parent,
        turn: &mut ActiveTurn,
        mut sub: SubagentState,
        status: &str,
        now: &str,
        out: &mut Vec<Value>,
    ) {
        let siblings = siblings_of(turn, &sub.call_id);
        sub.status = status.into();
        sub.at_work = false;
        let mut model = None;
        if let Some(read) = self.flavor.transcript_reader() {
            let transcript = read(&sub.request(siblings.clone(), true));
            model = transcript.model;
            if let Ok(mut child) = sub.child.lock() {
                child.closed = true;
                out.extend(child.project(&transcript.entries, true, now));
            }
        }
        sub.model = model.or(sub.model);
        self.row_events(parent, &sub, now, out);
        let settled = sub.child.lock().is_ok_and(|child| child.replies_settled());
        if sub.status == "idle" && !settled {
            self.drain_later(parent.clone(), sub.clone(), siblings);
        }
        turn.subagents.insert(sub.call_id.clone(), sub);
    }

    /// Idles the subagents whose launch has ended and whose records no longer
    /// say they work, and marks the rest as holding the turn. Whether any stopped.
    pub(super) fn reconcile_subagents(
        &self,
        instance_id: &str,
        turn: &mut ActiveTurn,
        now: &str,
        out: &mut Vec<Value>,
    ) -> bool {
        let Some(at_work) = self.flavor.children_at_work() else {
            return false;
        };
        let launched: Vec<SubagentState> = turn
            .subagents
            .values()
            .filter(|sub| {
                sub.status == "running"
                    && matches!(sub.tool["status"].as_str(), Some("completed" | "failed"))
            })
            .cloned()
            .collect();
        if launched.is_empty() {
            return false;
        }
        let calls: Vec<String> = launched.iter().map(|sub| sub.call_id.clone()).collect();
        let working = at_work(&turn.native_session_id, &calls);
        let parent = Parent::of(instance_id, turn);
        let mut stopped = false;
        for sub in launched {
            if working.contains(&sub.call_id) {
                if let Some(sub) = turn.subagents.get_mut(&sub.call_id) {
                    sub.at_work = true;
                }
            } else {
                self.stop_subagent(&parent, turn, sub, "idle", now, out);
                stopped = true;
            }
        }
        stopped
    }

    /// Follows a running subagent's transcript until the subagent stops.
    pub(super) fn follow_subagent(&self, provider_turn_id: String, call_id: String) {
        let Some(read) = self.flavor.transcript_reader() else {
            return;
        };
        let Some(me) = self.me.get().cloned() else {
            return;
        };
        tokio::spawn(async move {
            let mut idle = 0;
            loop {
                let Some(session) = me.upgrade() else {
                    return;
                };
                let permit = session.transcripts.lock().await;
                let Some(request) = session.state.lock().ok().and_then(|st| {
                    let turn = st.active_turn.as_ref()?;
                    let sub = turn.subagents.get(&call_id)?;
                    (turn.provider_turn_id == provider_turn_id && sub.open())
                        .then(|| sub.request(siblings_of(turn, &call_id), false))
                }) else {
                    return;
                };
                let reader = Arc::clone(&read);
                let Ok(transcript) = tokio::task::spawn_blocking(move || reader(&request)).await
                else {
                    return;
                };
                let now = now_iso(&session.hooks);
                let mut events = Vec::new();
                if let Ok(mut st) = session.state.lock() {
                    let instance_id = st.instance_id.clone();
                    let Some(turn) = st
                        .active_turn
                        .as_mut()
                        .filter(|turn| turn.provider_turn_id == provider_turn_id)
                    else {
                        return;
                    };
                    let parent = Parent::of(&instance_id, turn);
                    let Some(sub) = turn.subagents.get_mut(&call_id) else {
                        return;
                    };
                    if transcript.model.is_some() && transcript.model != sub.model {
                        sub.model = transcript.model.clone();
                        events.push(session.subagent_event(&parent, sub, &now));
                    }
                    if let Ok(mut child) = sub.child.lock() {
                        if child.closed {
                            return;
                        }
                        events.extend(child.project(&transcript.entries, false, &now));
                    }
                }
                let changed = !events.is_empty();
                // Only news, or a turn that waits on it, is worth asking about.
                let mut stopped = false;
                if let Ok(mut st) = session.state.lock() {
                    let instance_id = st.instance_id.clone();
                    if let Some(turn) = st.active_turn.as_mut().filter(|turn| {
                        turn.provider_turn_id == provider_turn_id && (changed || turn.answered)
                    }) {
                        stopped =
                            session.reconcile_subagents(&instance_id, turn, &now, &mut events);
                    }
                }
                for event in events {
                    session.emit_event(event).await;
                }
                drop(permit);
                if stopped {
                    session.close_when_quiet("subagent_stopped");
                }
                drop(session);
                idle = if changed {
                    0
                } else {
                    (idle + 1).min(TRANSCRIPT_POLLS_MS.len() - 1)
                };
                tokio::time::sleep(Duration::from_millis(TRANSCRIPT_POLLS_MS[idle])).await;
            }
        });
    }

    /// Reads on for a reply the transcript had not recorded when the turn ended.
    fn drain_later(&self, parent: Parent, mut sub: SubagentState, siblings: Vec<Sibling>) {
        let Some(read) = self.flavor.transcript_reader() else {
            return;
        };
        let Some(me) = self.me.get().cloned() else {
            return;
        };
        tokio::spawn(async move {
            for pause in TRAILING_POLLS_MS {
                tokio::time::sleep(Duration::from_millis(pause)).await;
                let Some(session) = me.upgrade() else {
                    return;
                };
                let _permit = session.transcripts.lock().await;
                let request = sub.request(siblings.clone(), true);
                let reader = Arc::clone(&read);
                let Ok(transcript) = tokio::task::spawn_blocking(move || reader(&request)).await
                else {
                    return;
                };
                let now = now_iso(&session.hooks);
                let (mut events, settled) = match sub.child.lock() {
                    Ok(mut child) => (
                        child.project(&transcript.entries, true, &now),
                        child.replies_settled(),
                    ),
                    Err(_) => return,
                };
                if !events.is_empty()
                    && sub.result.is_none()
                    && let Some(reply) = sub.result_or_reply()
                {
                    sub.result = Some(reply);
                    events.push(session.subagent_event(&parent, &sub, &now));
                }
                for event in events {
                    session.emit_event(event).await;
                }
                if settled {
                    return;
                }
            }
        });
    }
}
