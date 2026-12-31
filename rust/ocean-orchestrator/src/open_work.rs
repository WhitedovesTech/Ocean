//! The subagents, nodes and items a run's provider still has open. A turn that
//! does not complete ends them with it (`cascadeTerminalizeRunOwnedSubagents`).

use serde_json::{Value, json};

use crate::{Env, PendingEvent, rules::*};

/// A map that keeps insertion order as JavaScript's `Map` does: setting a
/// present key keeps its place.
#[derive(Debug, Clone, Default)]
pub(crate) struct Ordered(Vec<(String, Value)>);

impl Ordered {
    pub fn set(&mut self, key: &str, value: Value) {
        match self.0.iter_mut().find(|(k, _)| k == key) {
            Some((_, current)) => *current = value,
            None => self.0.push((key.to_string(), value)),
        }
    }

    pub fn delete(&mut self, key: &str) {
        self.0.retain(|(k, _)| k != key);
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        self.0.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    pub fn values(&self) -> impl Iterator<Item = &Value> {
        self.0.iter().map(|(_, v)| v)
    }

    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(|(k, _)| k.as_str())
    }

    pub fn retain(&mut self, keep: impl Fn(&str, &Value) -> bool) {
        self.0.retain(|(k, v)| keep(k, v));
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct OpenWork {
    /// By node id.
    pub subagents: Ordered,
    /// `subagent` turn items, by subagent node id.
    pub turn_items: Ordered,
    /// Turn items of child threads, by item id.
    pub child_turn_items: Ordered,
    pub nodes: Ordered,
    pub linked_child_threads: Vec<String>,
}

fn settled(status: &str) -> bool {
    !matches!(status, "pending" | "running" | "waiting")
}

impl OpenWork {
    pub fn link(&mut self, child_thread: Option<&str>) {
        if let Some(child) = child_thread
            && !self.linked_child_threads.iter().any(|id| id == child)
        {
            self.linked_child_threads.push(child.to_string());
        }
    }

    pub fn is_empty(&self) -> bool {
        self.subagents.is_empty()
            && self.turn_items.is_empty()
            && self.child_turn_items.is_empty()
            && self.nodes.is_empty()
    }

    /// The events that end what is still open, in `status`.
    pub fn end(&self, run: &Value, status: &str, env: &mut Env<'_>) -> Vec<PendingEvent> {
        let run_id = text(run, "id");
        let run_thread = text(run, "threadId");
        let instance = text(run, "providerInstanceId");
        let now = env.now_iso();
        // Lifetime links count: a subagent may settle before its thread does.
        let mut children: Vec<&str> = self
            .linked_child_threads
            .iter()
            .map(String::as_str)
            .collect();
        children.extend(
            self.subagents
                .values()
                .chain(self.turn_items.values())
                .filter_map(|item| opt_text(item, "childThreadId")),
        );
        let mut keys: Vec<&str> = Vec::new();
        for key in self
            .subagents
            .keys()
            .chain(self.turn_items.keys())
            .chain(self.nodes.keys())
        {
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
        let mut events = Vec::new();
        let finished = |record: &Value, updated: bool| {
            let mut payload = record.clone();
            payload["status"] = json!(status);
            payload["completedAt"] = json!(now);
            if updated {
                payload["updatedAt"] = json!(now);
            }
            payload
        };
        for key in keys {
            if let Some(task) = self.subagents.get(key)
                && !settled(text(task, "status"))
            {
                let mut event = env.event(
                    "subagent.updated",
                    text(task, "threadId"),
                    finished(task, true),
                );
                event.run_id = Some(run_id.to_string());
                event.node_id = Some(text(task, "id").to_string());
                event.driver = opt_text(task, "driver").map(str::to_string);
                event.provider_instance_id =
                    opt_text(task, "providerInstanceId").map(str::to_string);
                events.push(event);
            }
            if let Some(node) = self.nodes.get(key) {
                let thread = text(node, "threadId");
                let ours = (thread == run_thread && text(node, "runId") == run_id)
                    || children.contains(&thread);
                if ours && !settled(text(node, "status")) {
                    let mut event = env.event("node.updated", thread, finished(node, false));
                    event.run_id = Some(opt_text(node, "runId").unwrap_or(run_id).to_string());
                    event.node_id = Some(text(node, "id").to_string());
                    event.provider_instance_id = Some(instance.to_string());
                    events.push(event);
                }
            }
            if let Some(item) = self.turn_items.get(key)
                && text(item, "runId") == run_id
                && !settled(text(item, "status"))
            {
                let mut event = env.event(
                    "turn-item.updated",
                    text(item, "threadId"),
                    finished(item, true),
                );
                event.run_id = Some(run_id.to_string());
                event.node_id = opt_text(item, "nodeId").map(str::to_string);
                event.provider_instance_id = Some(instance.to_string());
                events.push(event);
            }
        }
        for item in self.child_turn_items.values() {
            let thread = text(item, "threadId");
            if !children.contains(&thread) || settled(text(item, "status")) {
                continue;
            }
            let mut payload = finished(item, true);
            if item.get("streaming").is_some() {
                payload["streaming"] = json!(false);
            }
            let mut event = env.event("turn-item.updated", thread, payload);
            event.run_id = Some(opt_text(item, "runId").unwrap_or(run_id).to_string());
            event.node_id = opt_text(item, "nodeId").map(str::to_string);
            event.provider_instance_id = Some(instance.to_string());
            events.push(event);
        }
        events
    }
}
