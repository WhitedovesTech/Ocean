//! Streamed text of replies, reasoning and proposed plans: what `CodexAdapter.ts`
//! shows while it arrives, when it completes and when its turn ends.

use serde_json::{Value, json};

use super::{CodexExactEmitter, DRIVER, TS};
use crate::{
    coalescer::{ProviderTextDeltaUpdate, TextStream},
    ids,
};

/// One part of a reasoning item, which streams on its own.
pub(super) struct ReasoningPart {
    pub(super) key: String,
    turn_id: String,
    item_id: String,
    stream: &'static str,
    index: u64,
}

/// Where the items of an active turn go.
#[derive(Clone)]
pub(super) struct Scope {
    pub(super) app_thread_id: String,
    pub(super) run_id: Value,
    pub(super) provider_thread_id: String,
    pub(super) provider_turn_id: String,
    pub(super) root_node_id: String,
}

impl CodexExactEmitter {
    /// Flushes asked for since the last call; the host runs each after its
    /// interval. A replay has no time pass, so it never asks.
    pub(crate) fn take_flushes(&mut self) -> Vec<TextStream> {
        std::mem::take(&mut self.flushes)
    }

    /// Shows what has arrived of every unfinished text of one kind.
    pub(crate) fn flush_text(&mut self, stream: TextStream) -> Vec<Value> {
        let coalescer = match stream {
            TextStream::Message => &mut self.coalescer,
            TextStream::Reasoning => &mut self.reasoning,
            TextStream::Plan => &mut self.plans,
        };
        let updates = coalescer.flush_dirty();
        updates
            .into_iter()
            .flat_map(|update| self.text_events(stream, &update))
            .collect()
    }

    fn text_events(&mut self, stream: TextStream, update: &ProviderTextDeltaUpdate) -> Vec<Value> {
        match stream {
            TextStream::Message => self.message_events(
                &update.turn_id,
                &update.item_id,
                &update.text,
                update.completed,
                update.discarded,
            ),
            TextStream::Reasoning => {
                self.reasoning_events(&update.item_id, &update.text, update.completed)
            }
            TextStream::Plan => self.plan_events(
                &update.turn_id,
                &update.item_id,
                &update.text,
                update.completed,
            ),
        }
    }

    pub(super) fn scope(&self, turn_id: &str) -> Option<Scope> {
        if self.in_turn && self.native_turn_id == turn_id {
            return Some(Scope {
                app_thread_id: self.app_thread_id.clone(),
                run_id: json!(self.current_run_id()),
                provider_thread_id: self.provider_thread_id.clone(),
                provider_turn_id: self.turn_id.clone(),
                root_node_id: self.current_root_node_id(),
            });
        }
        let child = self
            .subagents
            .values()
            .find(|child| child.native_turn_id.as_deref() == Some(turn_id))?;
        Some(Scope {
            app_thread_id: child.app_thread_id.clone(),
            run_id: Value::Null,
            provider_thread_id: child.provider_thread_id.clone(),
            provider_turn_id: child.turn_id.clone().unwrap_or_default(),
            root_node_id: child.child_root_node_id.clone(),
        })
    }

    /// The place of an item among its turn's items.
    pub(super) fn ordinal_in(&mut self, turn_id: &str, key: &str) -> u64 {
        if self.native_turn_id != turn_id
            && let Some(child) = self
                .subagents
                .values_mut()
                .find(|child| child.native_turn_id.as_deref() == Some(turn_id))
        {
            if let Some(&ordinal) = child.item_ordinals.get(key) {
                return ordinal;
            }
            let ordinal = child.next_item_ordinal;
            child.next_item_ordinal += 1;
            child.item_ordinals.insert(key.to_string(), ordinal);
            return ordinal;
        }
        self.allocate_ordinal(key)
    }

    pub(super) fn note_started(&mut self, turn_id: &str, item_id: &str, at_ms: Option<i64>) {
        let at = at_ms.map_or_else(|| TS.to_string(), super::format_ms_iso);
        let child = self
            .subagents
            .values_mut()
            .find(|child| child.native_turn_id.as_deref() == Some(turn_id));
        match child {
            Some(child) if self.native_turn_id != turn_id => &mut child.item_started_at,
            _ => &mut self.item_started_at,
        }
        .insert(item_id.to_string(), at);
    }

    pub(super) fn started_at(&mut self, turn_id: &str, item_id: &str) -> String {
        let child = self
            .subagents
            .values()
            .find(|child| child.native_turn_id.as_deref() == Some(turn_id));
        let known = match child {
            Some(child) if self.native_turn_id != turn_id => child.item_started_at.get(item_id),
            _ => self.item_started_at.get(item_id),
        };
        known.cloned().unwrap_or_else(|| TS.to_string())
    }

    /// An `item/started` or `item/completed` of a reply says how it is phased.
    pub(super) fn note_message(&mut self, turn_id: &str, item: &Value) {
        let id = item["id"].as_str().unwrap_or_default();
        if let Some(phase) = item["phase"].as_str() {
            self.message_phases
                .insert(id.to_string(), phase.to_string());
        }
        if item["delivery"] == "async" {
            self.async_messages.insert(id.to_string());
        }
        if item["phase"].is_null() || item["phase"] == "final_answer" {
            let finals = self.final_messages.entry(turn_id.to_string()).or_default();
            if !finals.iter().any(|known| known == id) {
                finals.push(id.to_string());
            }
        }
    }

    pub(super) fn message_delta(&mut self, turn_id: &str, item_id: &str, delta: &str) {
        // Whitespace alone shows nothing, so it supersedes no earlier reply.
        if !self.async_messages.contains(item_id) && !delta.trim().is_empty() {
            self.latest_message
                .insert(turn_id.to_string(), item_id.to_string());
        }
        if self.coalescer.append(turn_id, item_id, delta) {
            self.flushes.push(TextStream::Message);
        }
    }

    pub(super) fn reasoning_delta(
        &mut self,
        turn_id: &str,
        item_id: &str,
        stream: &'static str,
        index: u64,
        delta: &str,
    ) {
        if delta.is_empty() || self.scope(turn_id).is_none() {
            return;
        }
        let key = self.reasoning_part(turn_id, item_id, stream, index);
        // Its place is taken now, so later tools stay after it.
        self.ordinal_in(turn_id, &key);
        if self.reasoning.append(turn_id, &key, delta) {
            self.flushes.push(TextStream::Reasoning);
        }
    }

    pub(super) fn plan_delta(&mut self, turn_id: &str, item_id: &str, delta: &str) {
        if self.scope(turn_id).is_none() {
            return;
        }
        if self.plans.append(turn_id, item_id, delta) {
            self.flushes.push(TextStream::Plan);
        }
    }

    fn reasoning_part(
        &mut self,
        turn_id: &str,
        item_id: &str,
        stream: &'static str,
        index: u64,
    ) -> String {
        let key = json!([turn_id, item_id, stream, index]).to_string();
        if !self.reasoning_parts.iter().any(|part| part.key == key) {
            self.reasoning_parts.push(ReasoningPart {
                key: key.clone(),
                turn_id: turn_id.to_string(),
                item_id: item_id.to_string(),
                stream,
                index,
            });
        }
        key
    }

    /// Completes a reply, with the text the item ends with.
    pub(super) fn complete_message(&mut self, turn_id: &str, item: &Value) -> Vec<Value> {
        self.note_message(turn_id, item);
        let id = item["id"].as_str().unwrap_or_default();
        let text = item["text"].as_str().unwrap_or_default();
        if !text.trim().is_empty() && !self.async_messages.contains(id) {
            self.latest_message
                .insert(turn_id.to_string(), id.to_string());
        }
        self.coalescer.complete(turn_id, id, Some(text), true);
        if (item["phase"].is_null() || item["phase"] == "final_answer")
            && !self.async_messages.contains(id)
        {
            self.answer_completed(turn_id, id, text);
        }
        let events = self.message_events(turn_id, id, text, true, false);
        if let Some(finals) = self.final_messages.get_mut(turn_id) {
            finals.retain(|known| known != id);
        }
        events
    }

    pub(super) fn message_events(
        &mut self,
        turn_id: &str,
        item_id: &str,
        text: &str,
        completed: bool,
        discarded: bool,
    ) -> Vec<Value> {
        let Some(scope) = self.scope(turn_id) else {
            return Vec::new();
        };
        let finals = self.final_messages.get(turn_id);
        let is_final = finals.is_some_and(|finals| finals.iter().any(|known| known == item_id));
        let first = finals.and_then(|finals| finals.first());
        // A retried final answer is shown once.
        if is_final && !discarded {
            let seen = self.completed_answers.get(turn_id);
            let any_seen = seen.is_some_and(|seen| !seen.is_empty());
            let tagged = self
                .message_phases
                .get(item_id)
                .is_some_and(|phase| phase == "final_answer");
            let duplicate = completed
                && any_seen
                && (text.is_empty() || tagged && seen.is_some_and(|seen| seen.contains(text)));
            let deferred =
                tagged && !completed && (any_seen || first.is_none_or(|first| first != item_id));
            if duplicate || deferred {
                return Vec::new();
            }
        }
        let interrupted = completed && self.stopped_turns.contains(turn_id);
        let status = if discarded {
            "cancelled"
        } else if interrupted {
            "interrupted"
        } else if completed {
            "completed"
        } else {
            "running"
        };
        let ordinal = self.ordinal_in(turn_id, item_id);
        let started_at = self.started_at(turn_id, item_id);
        let completed_at = if completed { json!(TS) } else { Value::Null };
        let node_id = ids::node_from_item(DRIVER, item_id);
        let message_id = ids::message_from_item(DRIVER, item_id);
        let native = json!({ "driver": DRIVER, "nativeId": item_id, "strength": "strong" });
        let mut out = vec![json!({
            "type": "node.updated",
            "driver": DRIVER,
            "node": {
                "id": node_id,
                "threadId": scope.app_thread_id,
                "runId": scope.run_id,
                "parentNodeId": scope.root_node_id,
                "rootNodeId": scope.root_node_id,
                "kind": "assistant_message",
                "status": status,
                "countsForRun": false,
                "providerThreadId": scope.provider_thread_id,
                "providerTurnId": scope.provider_turn_id,
                "nativeItemRef": native,
                "runtimeRequestId": null,
                "checkpointScopeId": null,
                "startedAt": started_at,
                "completedAt": completed_at
            }
        })];
        if completed && !discarded {
            out.push(json!({
                "type": "message.updated",
                "driver": DRIVER,
                "message": {
                    "createdBy": "agent",
                    "creationSource": "provider",
                    "id": message_id,
                    "threadId": scope.app_thread_id,
                    "runId": scope.run_id,
                    "nodeId": node_id,
                    "role": "assistant",
                    "text": text,
                    "attachments": [],
                    "streaming": false,
                    "createdAt": started_at,
                    "updatedAt": TS
                }
            }));
        }
        let mut item = json!({
            "id": ids::turn_item_from_item(DRIVER, item_id),
            "threadId": scope.app_thread_id,
            "runId": scope.run_id,
            "nodeId": node_id,
            "providerThreadId": scope.provider_thread_id,
            "providerTurnId": scope.provider_turn_id,
            "nativeItemRef": native,
            "parentItemId": null,
            "ordinal": ordinal,
            "status": status,
            "title": null,
            "startedAt": started_at,
            "completedAt": completed_at,
            "updatedAt": TS,
            "type": "assistant_message",
            "messageId": message_id,
            "text": text,
            "streaming": !completed
        });
        if let Some(phase) = self.message_phases.get(item_id) {
            item["phase"] = json!(phase);
        }
        if self.async_messages.contains(item_id) {
            item["delivery"] = json!("async");
        }
        out.push(json!({ "type": "turn_item.updated", "driver": DRIVER, "turnItem": item }));
        if is_final && completed && !discarded {
            self.completed_answers
                .entry(turn_id.to_string())
                .or_default()
                .insert(text.to_string());
        }
        out
    }

    /// Completes every part of a reasoning item.
    pub(super) fn complete_reasoning(&mut self, turn_id: &str, item: &Value) -> Vec<Value> {
        let item_id = item["id"].as_str().unwrap_or_default();
        for stream in ["summary", "content"] {
            let parts = item[stream].as_array().map_or(0, Vec::len);
            for index in 0..parts {
                self.reasoning_part(turn_id, item_id, stream, index as u64);
            }
        }
        let parts: Vec<(String, &'static str, u64)> = self
            .reasoning_parts
            .iter()
            .filter(|part| part.turn_id == turn_id && part.item_id == item_id)
            .map(|part| (part.key.clone(), part.stream, part.index))
            .collect();
        let mut out = Vec::new();
        for (key, stream, index) in parts {
            let ends_with = item[stream][index as usize]
                .as_str()
                .filter(|text| !text.is_empty());
            let (text, _) = self.reasoning.complete(turn_id, &key, ends_with, false);
            if !text.is_empty() {
                out.extend(self.reasoning_events(&key, &text, true));
            }
            self.reasoning_parts.retain(|part| part.key != key);
        }
        out
    }

    fn reasoning_events(&mut self, key: &str, text: &str, completed: bool) -> Vec<Value> {
        let Some(part) = self.reasoning_parts.iter().find(|part| part.key == key) else {
            return Vec::new();
        };
        let (turn_id, item_id) = (part.turn_id.clone(), part.item_id.clone());
        let Some(scope) = self.scope(&turn_id) else {
            return Vec::new();
        };
        let status = if self.stopped_turns.contains(&turn_id) {
            "interrupted"
        } else if completed {
            "completed"
        } else {
            "running"
        };
        let ordinal = self.ordinal_in(&turn_id, key);
        let completed_at = if completed { json!(TS) } else { Value::Null };
        let encoded = ids::encode(key);
        let node_id = format!("node:provider:{DRIVER}:native-item:{encoded}");
        let native = json!({ "driver": DRIVER, "nativeId": item_id, "strength": "strong" });
        vec![
            json!({
                "type": "node.updated",
                "driver": DRIVER,
                "node": {
                    "id": node_id,
                    "threadId": scope.app_thread_id,
                    "runId": scope.run_id,
                    "parentNodeId": scope.root_node_id,
                    "rootNodeId": scope.root_node_id,
                    "kind": "reasoning",
                    "status": status,
                    "countsForRun": false,
                    "providerThreadId": scope.provider_thread_id,
                    "providerTurnId": scope.provider_turn_id,
                    "nativeItemRef": native,
                    "runtimeRequestId": null,
                    "checkpointScopeId": null,
                    "startedAt": TS,
                    "completedAt": completed_at
                }
            }),
            json!({
                "type": "turn_item.updated",
                "driver": DRIVER,
                "turnItem": {
                    "id": format!("turn-item:provider:{DRIVER}:native-item:{encoded}"),
                    "threadId": scope.app_thread_id,
                    "runId": scope.run_id,
                    "nodeId": node_id,
                    "providerThreadId": scope.provider_thread_id,
                    "providerTurnId": scope.provider_turn_id,
                    "nativeItemRef": native,
                    "parentItemId": null,
                    "ordinal": ordinal,
                    "status": status,
                    "title": null,
                    "startedAt": TS,
                    "completedAt": completed_at,
                    "updatedAt": TS,
                    "type": "reasoning",
                    "text": text,
                    "streaming": !completed
                }
            }),
        ]
    }

    /// Completes a proposed plan.
    pub(super) fn complete_plan(&mut self, turn_id: &str, item: &Value) -> Vec<Value> {
        let item_id = item["id"].as_str().unwrap_or_default();
        let ends_with = item["text"].as_str().filter(|text| !text.is_empty());
        let (text, _) = self.plans.complete(turn_id, item_id, ends_with, true);
        self.plan_events(turn_id, item_id, &text, true)
    }

    fn plan_events(
        &mut self,
        turn_id: &str,
        item_id: &str,
        markdown: &str,
        completed: bool,
    ) -> Vec<Value> {
        let Some(scope) = self.scope(turn_id) else {
            return Vec::new();
        };
        let status = if completed && self.stopped_turns.contains(turn_id) {
            "interrupted"
        } else if completed {
            "completed"
        } else {
            "running"
        };
        let ordinal = self.ordinal_in(turn_id, item_id);
        let started_at = self.started_at(turn_id, item_id);
        let completed_at = if completed { json!(TS) } else { Value::Null };
        let plan_id = match self.plan_ids.get(item_id) {
            Some(plan_id) => plan_id.clone(),
            None => {
                let plan_id = self.current_plan_id();
                self.plan_ids.insert(item_id.to_string(), plan_id.clone());
                plan_id
            }
        };
        let node_id = format!("node:provider:{DRIVER}:native-item:{item_id}");
        let native = json!({ "driver": DRIVER, "nativeId": item_id, "strength": "strong" });
        vec![
            json!({
                "type": "node.updated",
                "driver": DRIVER,
                "node": {
                    "id": node_id,
                    "threadId": scope.app_thread_id,
                    "runId": scope.run_id,
                    "parentNodeId": scope.root_node_id,
                    "rootNodeId": scope.root_node_id,
                    "kind": "plan",
                    "status": status,
                    "countsForRun": false,
                    "providerThreadId": scope.provider_thread_id,
                    "providerTurnId": scope.provider_turn_id,
                    "nativeItemRef": native,
                    "runtimeRequestId": null,
                    "checkpointScopeId": null,
                    "startedAt": started_at,
                    "completedAt": completed_at
                }
            }),
            json!({
                "type": "plan.updated",
                "driver": DRIVER,
                "plan": {
                    "id": plan_id,
                    "threadId": scope.app_thread_id,
                    "runId": scope.run_id,
                    "nodeId": node_id,
                    "kind": "proposed_plan",
                    "status": "active",
                    "markdown": markdown,
                }
            }),
            json!({
                "type": "turn_item.updated",
                "driver": DRIVER,
                "turnItem": {
                    "id": format!("turn-item:provider:{DRIVER}:native-item:{item_id}"),
                    "threadId": scope.app_thread_id,
                    "runId": scope.run_id,
                    "nodeId": node_id,
                    "providerThreadId": scope.provider_thread_id,
                    "providerTurnId": scope.provider_turn_id,
                    "nativeItemRef": native,
                    "parentItemId": null,
                    "ordinal": ordinal,
                    "status": status,
                    "title": null,
                    "startedAt": started_at,
                    "completedAt": completed_at,
                    "updatedAt": TS,
                    "type": "proposed_plan",
                    "planId": plan_id,
                    "markdown": markdown,
                    "streaming": !completed,
                }
            }),
        ]
    }

    /// Ends every text the turn left unfinished. A reply a later one replaced,
    /// as after a silent stream retry, is withdrawn.
    pub(super) fn end_text(&mut self, turn_id: &str, stopped: bool) -> Vec<Value> {
        if stopped {
            self.stopped_turns.insert(turn_id.to_string());
        }
        let latest = self.latest_message.remove(turn_id);
        let asynchronous = &self.async_messages;
        let mut abandoned = |item: &str| {
            latest.as_deref().is_some_and(|latest| latest != item) && !asynchronous.contains(item)
        };
        let replies = self.coalescer.flush_turn(turn_id, Some(&mut abandoned));
        let thoughts = self.reasoning.flush_turn(turn_id, None);
        let plans = self.plans.flush_turn(turn_id, None);
        let mut out = Vec::new();
        for (stream, updates) in [
            (TextStream::Message, replies),
            (TextStream::Reasoning, thoughts),
            (TextStream::Plan, plans),
        ] {
            for update in updates {
                out.extend(self.text_events(stream, &update));
            }
        }
        self.reasoning_parts.retain(|part| part.turn_id != turn_id);
        self.final_messages.remove(turn_id);
        self.completed_answers.remove(turn_id);
        out
    }
}
