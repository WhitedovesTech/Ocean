//! `routeProviderEvent`: which of a provider session's events belong to one
//! run. A session reports every thread and turn it works on; a run takes its
//! own, and those of the subagents it started.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use crate::rules::*;

/// The run a route belongs to.
#[derive(Debug, Clone)]
pub struct RouteIdentity {
    pub thread_id: String,
    pub run_id: String,
    pub attempt_id: String,
    pub provider_thread_id: String,
}

/// What the run has been seen to own so far.
#[derive(Debug, Clone, Default)]
pub struct Routing {
    pub owned_threads: HashSet<String>,
    pub root_turn_ended: bool,
    /// Workflow member threads and the coordinator thread that announced them.
    workflow_member_parents: HashMap<String, String>,
    pub owned_provider_threads: HashSet<String>,
    /// Provider turns and the provider thread of each.
    pub owned_provider_turns: HashMap<String, String>,
    /// Background turn items an earlier run left open, by item, with that run.
    inherited_items: HashMap<String, String>,
    pub root_provider_turn: Option<String>,
}

fn settled(status: &str) -> bool {
    !matches!(status, "pending" | "running" | "waiting")
}

pub(crate) fn background_capable(item_type: &str) -> bool {
    matches!(item_type, "command_execution" | "dynamic_tool" | "subagent")
}

impl Routing {
    pub fn new(
        identity: &RouteIdentity,
        provider_turn_id: Option<&str>,
        related_threads: &[String],
        related_provider_threads: &[String],
        inherited_items: &[(String, String)],
    ) -> Self {
        Self {
            owned_threads: std::iter::once(identity.thread_id.clone())
                .chain(related_threads.iter().cloned())
                .collect(),
            owned_provider_threads: std::iter::once(identity.provider_thread_id.clone())
                .chain(related_provider_threads.iter().cloned())
                .collect(),
            owned_provider_turns: provider_turn_id
                .map(|turn| (turn.to_string(), identity.provider_thread_id.clone()))
                .into_iter()
                .collect(),
            inherited_items: inherited_items.iter().cloned().collect(),
            root_provider_turn: provider_turn_id.map(str::to_string),
            ..Self::default()
        }
    }

    pub(crate) fn owns_thread(&self, thread_id: &str) -> bool {
        self.owned_threads.contains(thread_id)
    }

    /// Whether the run takes `event`, recording what it now owns.
    pub fn take(&mut self, identity: &RouteIdentity, event: &Value) -> bool {
        let own_thread = identity.thread_id.as_str();
        let owns_run = |run_id: &Value| run_id.as_str() == Some(identity.run_id.as_str());
        let owns_child = |routing: &Self, thread_id: &str| {
            thread_id != own_thread && routing.owns_thread(thread_id)
        };
        // Plan ids can be scoped to the session, so an active root turn adopts
        // a plan an earlier turn of its thread reported.
        let adopts =
            |routing: &Self, thread_id: &str| thread_id == own_thread && !routing.root_turn_ended;
        match text(event, "type") {
            "app_thread.created" => {
                let thread = &event["appThread"];
                let id = text(thread, "id");
                if id == own_thread {
                    return true;
                }
                let lineage = &thread["lineage"];
                let parent = opt_text(lineage, "parentThreadId");
                let owned = text(lineage, "relationshipToParent") == "subagent"
                    && parent.is_some_and(|parent| {
                        self.owns_thread(parent)
                            && (!self.root_turn_ended
                                || self.workflow_member_parents.get(id).map(String::as_str)
                                    == Some(parent))
                    });
                if owned {
                    self.owned_threads.insert(id.to_string());
                }
                owned
            }
            "thread_model_selection.updated" => text(event, "threadId") == own_thread,
            "provider_thread.updated" => {
                let thread = &event["providerThread"];
                let id = text(thread, "id");
                let belongs = self.owned_provider_threads.contains(id)
                    || opt_text(thread, "appThreadId").is_some_and(|app| self.owns_thread(app));
                if belongs {
                    self.owned_provider_threads.insert(id.to_string());
                }
                belongs
            }
            "provider_turn.updated" => {
                let turn = &event["providerTurn"];
                let id = text(turn, "id");
                let provider_thread = text(turn, "providerThreadId");
                let root = text(turn, "runAttemptId") == identity.attempt_id;
                let belongs = root
                    || (provider_thread != identity.provider_thread_id
                        && self.owned_provider_threads.contains(provider_thread))
                    || self.owned_provider_turns.contains_key(id)
                    || opt_text(event, "threadId").is_some_and(|thread| owns_child(self, thread));
                if belongs {
                    self.owned_provider_turns
                        .insert(id.to_string(), provider_thread.to_string());
                    if root {
                        self.root_provider_turn = Some(id.to_string());
                    }
                }
                belongs
            }
            "node.updated" => {
                let node = &event["node"];
                let thread = text(node, "threadId");
                let belongs = owns_run(&node["runId"])
                    || owns_child(self, thread)
                    || (matches!(text(node, "kind"), "todo_list" | "plan") && adopts(self, thread));
                if belongs && let Some(provider_thread) = opt_text(node, "providerThreadId") {
                    self.owned_provider_threads
                        .insert(provider_thread.to_string());
                }
                belongs
            }
            "subagent.updated" => self.take_subagent(identity, &event["subagent"]),
            "message.updated" => {
                let message = &event["message"];
                owns_run(&message["runId"]) || owns_child(self, text(message, "threadId"))
            }
            "steer.updated" => owns_run(&event["runId"]),
            "turn_item.updated" => {
                let item = &event["turnItem"];
                let thread = text(item, "threadId");
                if owns_run(&item["runId"])
                    || owns_child(self, thread)
                    || (matches!(text(item, "type"), "todo_list" | "proposed_plan")
                        && adopts(self, thread))
                {
                    return true;
                }
                let id = text(item, "id");
                let inherited = thread == own_thread
                    && self
                        .inherited_items
                        .get(id)
                        .is_some_and(|run| opt_text(item, "runId") == Some(run.as_str()))
                    && background_capable(text(item, "type"));
                if inherited && settled(text(item, "status")) {
                    self.inherited_items.remove(id);
                }
                inherited
            }
            "plan.updated" => {
                let plan = &event["plan"];
                let thread = text(plan, "threadId");
                owns_run(&plan["runId"]) || owns_child(self, thread) || adopts(self, thread)
            }
            "runtime_request.updated" => {
                opt_text(event, "threadId").is_some_and(|thread| owns_child(self, thread))
                    || opt_text(&event["runtimeRequest"], "providerTurnId")
                        .is_some_and(|turn| self.owned_provider_turns.contains_key(turn))
            }
            "background_work.updated" => self
                .owned_provider_turns
                .contains_key(text(event, "providerTurnId")),
            "turn.terminal" => {
                let root = self.root_provider_turn.is_some()
                    && self.root_provider_turn.as_deref() == opt_text(event, "providerTurnId");
                if root {
                    self.root_turn_ended = true;
                }
                root
            }
            // The session manager handles the rest; a session's own state too.
            _ => false,
        }
    }

    fn take_subagent(&mut self, identity: &RouteIdentity, subagent: &Value) -> bool {
        let own_thread = identity.thread_id.as_str();
        let run_id = opt_text(subagent, "runId");
        let owns_run = run_id == Some(identity.run_id.as_str());
        let thread = text(subagent, "threadId");
        let child = opt_text(subagent, "childThreadId");
        let native = text(subagent, "origin") == "provider_native";
        let owns_child = |routing: &Self, id: &str| id != own_thread && routing.owns_thread(id);
        // A later run took over a child this run was following.
        if native
            && thread == own_thread
            && run_id.is_some()
            && !owns_run
            && let Some(child) = child
            && owns_child(self, child)
        {
            self.owned_threads.remove(child);
            if let Some(provider_thread) = opt_text(subagent, "providerThreadId") {
                self.owned_provider_threads.remove(provider_thread);
                self.owned_provider_turns
                    .retain(|_, owner| owner != provider_thread);
            }
            return false;
        }
        let belongs = owns_run || owns_child(self, thread);
        // A resume moves a child to the live run, which may not have seen it
        // created.
        if owns_run
            && !self.root_turn_ended
            && !settled(text(subagent, "status"))
            && native
            && let Some(child) = child
        {
            self.owned_threads.insert(child.to_string());
        }
        let (true, Some(workflow), Some(child)) = (owns_run, subagent.get("workflow"), child)
        else {
            return belongs;
        };
        for member in workflow["agents"].as_array().into_iter().flatten() {
            if let Some(member) = opt_text(member, "childThreadId") {
                self.workflow_member_parents
                    .insert(member.to_string(), child.to_string());
            }
        }
        true
    }
}
