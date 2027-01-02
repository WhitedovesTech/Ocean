//! A run from its start to its end: what `ProviderTurnStartService` writes once
//! the provider session is ready, and what `RunExecutionService` writes when the
//! turn ends. Both work from the records as they were at the start, so a run
//! keeps them.

use serde_json::{Map, Value, json};

use crate::{
    Env, PendingEffect, PendingEvent, Plan, Refusal, State,
    consumer::child_turns_continue,
    handoff::context_usage_for_handoff,
    handoff_start::{SessionFacts, rewound_handoff},
    ids, not_supported,
    open_work::OpenWork,
    route::RouteIdentity,
    rules::*,
    state::Table,
};

/// The session the adapter opened and the provider thread it loaded.
pub struct TurnStart<'a> {
    pub thread_id: &'a str,
    pub run_id: &'a str,
    pub driver: &'a str,
    pub provider_session: &'a Value,
    /// Absent when the session already held the stored provider thread.
    pub provider_thread: Option<&'a Value>,
    /// The fork the provider made for this turn.
    pub fork_transfer: Option<&'a Value>,
    /// The handoff told to a new session in place of a fork.
    pub fallback_handoff: Option<&'a str>,
    /// The item showing the history a fresh session was given.
    pub recovery_item: Option<&'a Value>,
    /// What the session knows of the models involved.
    pub facts: &'a SessionFacts<'a>,
}

/// A running run.
#[derive(Debug, Clone)]
pub(crate) struct RunExecution {
    run: Value,
    root_node: Value,
    attempt: Value,
    checkpoint_scope_id: String,
    /// The thread's worktree when the run started.
    worktree_path: Value,
    /// The latest snapshot the provider sent of this run's native thread.
    provider_thread: Value,
    /// The history this turn's prompt carried, as it is stored again if the
    /// provider drops the prompt.
    restorable: Vec<Value>,
}

impl Env<'_> {
    pub fn event(&mut self, event_type: &str, thread_id: &str, payload: Value) -> PendingEvent {
        PendingEvent {
            event_id: format!("event:{}", self.ids.uuid_v7()),
            thread_id: thread_id.to_string(),
            event_type: event_type.to_string(),
            occurred_at: self.now_iso(),
            payload,
            run_id: None,
            node_id: None,
            driver: None,
            provider_instance_id: None,
            raw_event_id: None,
            cleanup: None,
        }
    }
}

fn with(record: &Value, changes: Value) -> Value {
    let mut record = record.clone();
    if let (Some(object), Value::Object(changes)) = (record.as_object_mut(), changes) {
        object.extend(changes);
    }
    record
}

/// What the thread's provider reported it holds, on the native thread it is on.
fn measured_context_usage<'a>(
    state: &dyn State,
    thread_id: &str,
    provider_thread: &Value,
    runs: &'a [Value],
) -> Result<Option<(Value, &'a Value)>, Refusal> {
    let Some(native_id) = provider_thread
        .get("nativeThreadRef")
        .and_then(|r| r.get("nativeId"))
    else {
        return Ok(None);
    };
    let attempts = state.rows(thread_id, Table::Attempts)?;
    let turns = state.rows(thread_id, Table::ProviderTurns)?;
    let provider_thread_id = text(provider_thread, "id");
    let mut latest: Option<(Value, &Value, String)> = None;
    for turn in &turns {
        let Some(usage) = turn.get("tokenUsage").filter(|u| !u.is_null()) else {
            continue;
        };
        if text(turn, "providerThreadId") != provider_thread_id {
            continue;
        }
        let Some(attempt) = by_id(&attempts, text(turn, "runAttemptId")) else {
            continue;
        };
        if attempt.get("nativeThreadId") != Some(native_id)
            || text(attempt, "providerThreadId") != provider_thread_id
            || attempt.get("rootNodeId") != turn.get("nodeId")
        {
            continue;
        }
        let Some(run) = by_id(runs, text(attempt, "runId")) else {
            continue;
        };
        let reported = text(usage, "updatedAt");
        if text(run, "status") == "rolled_back"
            || latest
                .as_ref()
                .is_some_and(|(_, _, at)| at.as_str() >= reported)
        {
            continue;
        }
        let mut measured = json!({ "usedTokens": usage["usedTokens"] });
        if usage
            .get("maxTokens")
            .and_then(Value::as_i64)
            .is_some_and(|max| max > 0)
        {
            measured["maxTokens"] = usage["maxTokens"].clone();
        }
        latest = Some((measured, run, reported.to_string()));
    }
    Ok(latest.map(|(usage, run, _)| (usage, run)))
}

/// Native occupancy carries to the next turn on the same native thread.
fn carried_context_usage(
    state: &dyn State,
    thread_id: &str,
    stored: &Value,
    loaded: &Value,
    run: &Value,
    runs: &[Value],
    facts: &SessionFacts<'_>,
) -> Result<Value, Refusal> {
    let native = |thread: &Value| {
        thread
            .get("nativeThreadRef")
            .and_then(|r| r.get("nativeId"))
            .cloned()
    };
    let measured = measured_context_usage(state, thread_id, stored, runs)?;
    let previous_selection = measured
        .as_ref()
        .map(|(_, source)| &source["modelSelection"])
        .or_else(|| {
            runs.iter()
                .rfind(|source| {
                    int(source, "ordinal") < int(run, "ordinal")
                        && set(source, "startedAt")
                        && source.get("providerThreadId") == stored.get("id")
                })
                .map(|source| &source["modelSelection"])
        });
    let same_selection = previous_selection
        .is_none_or(|previous| model_selections_equal(previous, &run["modelSelection"]));
    let thread_usage = [loaded, stored]
        .iter()
        .find_map(|t| t.get("contextUsage").filter(|u| !u.is_null()).cloned());
    let previous = match measured {
        Some((usage, _)) => Some(with(&thread_usage.unwrap_or_else(|| json!({})), usage)),
        None => thread_usage,
    };
    let Some(previous) = previous else {
        return Ok(Value::Null);
    };
    let reuse = same_selection
        || previous_selection
            .is_some_and(|before| (facts.can_reuse)(before, &run["modelSelection"]));
    Ok(context_usage_for_handoff(
        native(loaded) == native(stored),
        same_selection,
        reuse,
        &previous,
        facts.known_window,
    ))
}

fn handoff_ids(stored: &Value, fallback: Option<&str>) -> Value {
    let mut ids = stored["handoffIds"].clone();
    if let (Some(held), Some(fallback)) = (ids.as_array_mut(), fallback) {
        held.push(json!(fallback));
    }
    ids
}

impl RunExecution {
    /// The provider session is ready: the run, its attempt and its node run.
    pub(crate) fn start(
        state: &dyn State,
        start: &TurnStart<'_>,
        env: &mut Env<'_>,
    ) -> Result<(Self, Plan), Refusal> {
        let thread_id = start.thread_id;
        let thread = state
            .thread(thread_id)?
            .ok_or_else(|| not_supported("a turn start without its thread"))?;
        let runs = state.rows(thread_id, Table::Runs)?;
        let run = by_id(&runs, start.run_id)
            .filter(|run| text(run, "status") == "starting" && !set(&thread, "deletedAt"))
            .ok_or_else(|| not_supported("starting a run that is no longer waiting to start"))?;
        let nodes = state.rows(thread_id, Table::Nodes)?;
        let attempts = state.rows(thread_id, Table::Attempts)?;
        let provider_threads = state.rows(thread_id, Table::ProviderThreads)?;
        let messages = state.rows(thread_id, Table::Messages)?;
        let (Some(root_node), Some(attempt), Some(stored), Some(_message)) = (
            by_id(&nodes, text(run, "rootNodeId")),
            by_id(&attempts, text(run, "activeAttemptId")),
            by_id(&provider_threads, text(run, "providerThreadId")),
            by_id(&messages, text(run, "userMessageId")),
        ) else {
            return Err(not_supported("a run without its execution records"));
        };
        let loaded = start.provider_thread.unwrap_or(stored);
        let scope_id = text(root_node, "checkpointScopeId").to_string();
        let instance_id = text(run, "providerInstanceId").to_string();
        let now = env.now_iso();
        let session_id = text(start.provider_session, "id");

        let usage =
            carried_context_usage(state, thread_id, stored, loaded, run, &runs, start.facts)?;
        let first_run_ordinal = stored
            .get("firstRunOrdinal")
            .filter(|v| !v.is_null())
            .unwrap_or(&run["ordinal"])
            .clone();
        let provider_thread = with(
            loaded,
            json!({
                "contextUsage": usage,
                "id": stored["id"],
                "driver": start.driver,
                "providerInstanceId": instance_id,
                "providerSessionId": session_id,
                "appThreadId": thread_id,
                "ownerNodeId": stored["ownerNodeId"],
                "firstRunOrdinal": first_run_ordinal,
                "lastRunOrdinal": run["ordinal"],
                "handoffIds": handoff_ids(stored, start.fallback_handoff),
                "forkedFrom": start
                    .fallback_handoff
                    .map_or_else(|| stored["forkedFrom"].clone(), |_| Value::Null),
                "status": "active",
                "createdAt": stored["createdAt"],
                "updatedAt": now,
            }),
        );
        let started_at = run
            .get("startedAt")
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or_else(|| json!(now));
        let mut run = with(run, json!({ "status": "running", "startedAt": started_at }));
        // The turn takes over the history a rewound one was told.
        let rewound = rewound_handoff(state, thread_id, start.run_id)?;
        if let Some(handoff) = &rewound {
            run["contextHandoffId"] = handoff["id"].clone();
        }
        let mut changes = Map::new();
        if let Some(native_id) = provider_thread
            .get("nativeThreadRef")
            .and_then(|r| r.get("nativeId"))
            .filter(|v| !v.is_null())
        {
            changes.insert("nativeThreadId".to_string(), native_id.clone());
        }
        changes.insert("status".to_string(), json!("running"));
        changes.insert("startedAt".to_string(), json!(now));
        changes.insert(
            "startedModes".to_string(),
            json!({
                "runtimeMode": thread["runtimeMode"],
                "interactionMode": thread["interactionMode"],
            }),
        );
        let attempt = with(attempt, Value::Object(changes));
        let root_node = with(root_node, json!({ "status": "running", "startedAt": now }));

        let mut session = env.event(
            "provider-session.updated",
            thread_id,
            start.provider_session.clone(),
        );
        session.driver = Some(start.driver.to_string());
        session.provider_instance_id = Some(instance_id.clone());
        let mut thread_event = env.event(
            "provider-thread.updated",
            thread_id,
            provider_thread.clone(),
        );
        thread_event.driver = Some(start.driver.to_string());
        thread_event.provider_instance_id = Some(instance_id.clone());
        let execution = Self {
            run,
            root_node,
            attempt,
            checkpoint_scope_id: scope_id,
            worktree_path: thread["worktreePath"].clone(),
            provider_thread,
            restorable: Vec::new(),
        };
        // A fork the provider made is taken up with the turn that uses it.
        let native = &execution.provider_thread["nativeThreadRef"];
        let consumed = start
            .fork_transfer
            .filter(|_| !native.is_null())
            .map(|transfer| {
                let mut consumed = transfer.clone();
                consumed["targetProviderInstanceId"] = json!(instance_id);
                consumed["targetRunId"] = execution.run["id"].clone();
                consumed["status"] = json!("consumed");
                consumed["resolution"] =
                    json!({ "strategy": "native_fork", "providerThreadRef": native });
                consumed["error"] = Value::Null;
                consumed["updatedAt"] = json!(now);
                consumed["consumedAt"] = json!(now);
                let mut event = env.event("context-transfer.updated", thread_id, consumed);
                event.run_id = Some(start.run_id.to_string());
                event.driver = Some(start.driver.to_string());
                event.provider_instance_id = Some(instance_id.clone());
                event
            });
        let mut events = vec![session, thread_event];
        events.extend(consumed);
        // Shown only once the replacement session commits with the running turn.
        events.extend(start.recovery_item.map(|item| {
            let mut event = env.event("turn-item.updated", thread_id, item.clone());
            event.run_id = Some(start.run_id.to_string());
            event.provider_instance_id = Some(instance_id.clone());
            event
        }));
        if let Some(handoff) = &rewound {
            // The item showing it moves to this turn, which shows the switch.
            let items = state.rows(thread_id, Table::TurnItems)?;
            let shown = ids::run_signal_turn_item(
                text(handoff, "targetRunId"),
                &format!("context-handoff:{}", text(handoff, "id")),
            );
            if let Some(prior) =
                by_id(&items, &shown).filter(|item| text(item, "type") == "handoff")
            {
                let mut moved = vec![with(
                    prior,
                    json!({
                        "runId": execution.run["id"],
                        "nodeId": execution.root_node["id"],
                        "providerThreadId": stored["id"],
                        "toProviderThreadId": stored["id"],
                        "toModel": execution.run["modelSelection"]["model"],
                        "updatedAt": now,
                    }),
                )];
                if let Some(prompt) = items.iter().find(|item| {
                    text(item, "type") == "user_message"
                        && item["messageId"] == execution.run["userMessageId"]
                        && set(item, "modelSwitch")
                }) {
                    let mut prompt = prompt.clone();
                    if let Some(fields) = prompt.as_object_mut() {
                        fields.remove("modelSwitch");
                    }
                    moved.push(prompt);
                }
                events.extend(moved.into_iter().map(|item| {
                    let mut event = env.event("turn-item.updated", thread_id, item);
                    event.run_id = Some(start.run_id.to_string());
                    event.provider_instance_id = Some(instance_id.clone());
                    event
                }));
            }
        }
        events.extend([
            execution.run_event(env, "run.updated", execution.run.clone()),
            execution.run_event(env, "run-attempt.updated", execution.attempt.clone()),
            execution.run_event(env, "node.updated", execution.root_node.clone()),
        ]);
        Ok((
            execution,
            Plan {
                events,
                ..Plan::default()
            },
        ))
    }

    fn run_event(&self, env: &mut Env<'_>, event_type: &str, payload: Value) -> PendingEvent {
        let mut event = env.event(event_type, text(&self.run, "threadId"), payload);
        event.run_id = Some(text(&self.run, "id").to_string());
        event.node_id = Some(text(&self.root_node, "id").to_string());
        event.provider_instance_id = Some(text(&self.run, "providerInstanceId").to_string());
        event
    }

    pub(crate) fn set_restorable(&mut self, handoffs: Vec<Value>) {
        self.restorable = handoffs;
    }

    /// The handoffs a dropped prompt puts back.
    fn restored(&self, terminal: &Value, env: &mut Env<'_>) -> Vec<PendingEvent> {
        if terminal["promptDropped"] != json!(true) {
            return Vec::new();
        }
        let now = env.now_iso();
        self.restorable
            .iter()
            .map(|handoff| {
                let payload = with(handoff, json!({ "updatedAt": now }));
                let mut event = self.run_event(env, "context-handoff.updated", payload);
                event.node_id = None;
                event
            })
            .collect()
    }

    pub(crate) fn identity(&self) -> RouteIdentity {
        RouteIdentity {
            thread_id: text(&self.run, "threadId").to_string(),
            run_id: text(&self.run, "id").to_string(),
            attempt_id: text(&self.attempt, "id").to_string(),
            provider_thread_id: text(&self.provider_thread, "id").to_string(),
        }
    }

    pub(crate) fn attempt_provider_turn(&self) -> Option<&str> {
        opt_text(&self.attempt, "providerTurnId")
    }

    pub(crate) fn ordinal(&self) -> i64 {
        int(&self.run, "ordinal")
    }

    pub(crate) fn provider_instance_id(&self) -> &str {
        text(&self.run, "providerInstanceId")
    }

    pub(crate) fn root_node_id(&self) -> &str {
        text(&self.root_node, "id")
    }

    pub(crate) fn provider_thread(&self) -> &Value {
        &self.provider_thread
    }

    pub(crate) fn set_provider_thread(&mut self, snapshot: Value) {
        self.provider_thread = snapshot;
    }

    /// The provider's process is gone and no terminal will come: the run
    /// fails, and what only that process could finish ends with it.
    pub(crate) fn fail_stream(
        &self,
        state: &dyn State,
        root_turn: Option<&str>,
        (class, message): (&str, &str),
        open: &OpenWork,
        env: &mut Env<'_>,
    ) -> Result<Plan, Refusal> {
        let thread_id = text(&self.run, "threadId");
        let run_id = text(&self.run, "id");
        let driver = text(&self.provider_thread, "driver");
        let turns = state.rows(thread_id, Table::ProviderTurns)?;
        let turn = root_turn.and_then(|id| by_id(&turns, id));
        let turn_id = match opt_text(&self.attempt, "providerTurnId") {
            Some(id) => id.to_string(),
            None => ids::join_id(
                "provider-turn",
                &[
                    "provider",
                    driver,
                    "native-turn",
                    &format!("failed:{}", text(&self.attempt, "id")),
                ],
            ),
        };
        let now = env.now_iso();
        let items = state.rows(thread_id, Table::TurnItems)?;
        let of_turn = |item: &&Value| {
            text(item, "runId") == run_id && root_turn == opt_text(item, "providerTurnId")
        };
        let latest = items
            .iter()
            .filter(of_turn)
            .map(|item| int(item, "ordinal"))
            .max()
            .unwrap_or(0)
            .max(turn.map_or(0, |turn| int(turn, "ordinal")) * 100);
        let mut lost = Lost::default();
        for item in items.iter().filter(of_turn) {
            if matches!(text(item, "type"), "command_execution" | "dynamic_tool")
                && !matches!(
                    text(item, "status"),
                    "completed" | "failed" | "interrupted" | "cancelled"
                )
            {
                let ended = with(
                    item,
                    json!({ "status": "interrupted", "completedAt": now, "updatedAt": now }),
                );
                lost.before_attempt
                    .push(self.run_event(env, "turn-item.updated", ended));
            }
        }
        // The process could not be told to stop, so its turn is stored as it was.
        if let Some(turn) =
            turn.filter(|turn| matches!(text(turn, "status"), "pending" | "running"))
        {
            let event = self.run_event(env, "provider-turn.updated", turn.clone());
            lost.before_attempt.push(event);
        }
        let item = json!({
            "id": ids::turn_item_from_provider_item(
                driver,
                &format!("terminal-failure:{turn_id}"),
            ),
            "threadId": thread_id,
            "runId": run_id,
            "nodeId": self.root_node["id"],
            "providerThreadId": self.provider_thread["id"],
            "providerTurnId": turn_id,
            "nativeItemRef": null,
            "parentItemId": null,
            "ordinal": latest + 1,
            "status": "failed",
            "title": "Provider error",
            "startedAt": now,
            "completedAt": now,
            "updatedAt": now,
            "type": "error",
            "failure": {
                "class": class,
                "message": message,
                "code": null,
                "retryable": null,
            },
        });
        lost.failure = Some(self.run_event(env, "turn-item.updated", item));
        let terminal = json!({
            "type": "turn.terminal",
            "status": "failed",
            "providerTurnId": turn_id,
            "threadDisposition": "reusable",
        });
        self.settle_run(state, &terminal, open, lost, env)
    }

    /// Whether the chat left the folder this run started in.
    pub(crate) fn moved(&self, state: &dyn State) -> Result<bool, Refusal> {
        Ok(state
            .thread(text(&self.run, "threadId"))?
            .is_some_and(|thread| thread["worktreePath"] != self.worktree_path))
    }

    pub(crate) fn thread_id(&self) -> &str {
        text(&self.run, "threadId")
    }

    /// The run settles. Its checkpoint capture follows as an effect.
    pub(crate) fn finalize(
        &self,
        state: &dyn State,
        terminal: &Value,
        open: &OpenWork,
        env: &mut Env<'_>,
    ) -> Result<Plan, Refusal> {
        self.settle_run(state, terminal, open, Lost::default(), env)
    }

    fn settle_run(
        &self,
        state: &dyn State,
        terminal: &Value,
        open: &OpenWork,
        lost: Lost,
        env: &mut Env<'_>,
    ) -> Result<Plan, Refusal> {
        let thread_id = text(&self.run, "threadId");
        let run_id = text(&self.run, "id");
        let status = text(terminal, "status");
        let runs = state.rows(thread_id, Table::Runs)?;
        let current = by_id(&runs, run_id).filter(|run| {
            run.get("activeAttemptId") == self.attempt.get("id")
                && matches!(text(run, "status"), "starting" | "running")
        });
        let Some(current) = current else {
            // Stop settled the run first. Its request still wants an answer.
            let mut events = Vec::new();
            if status == "interrupted" && unpaired_interrupt(state, thread_id, run_id)? {
                let now = env.now_iso();
                let item = self.interrupt_result(state, terminal, &now)?;
                events.push(self.run_event(env, "turn-item.updated", item));
            }
            events.extend(self.restored(terminal, env));
            return Ok(Plan {
                events,
                ..Plan::default()
            });
        };
        // Only the attempt that is still running may settle the run.
        if text(current, "status") != "running" {
            return Ok(Plan {
                events: self.restored(terminal, env),
                ..Plan::default()
            });
        }
        let moved = self.moved(state)?;
        // A run cut off only by its own move to another folder finished what
        // it was for, unless someone asked it to stop. What it started did not.
        let handed_off =
            status == "interrupted" && moved && !unpaired_interrupt(state, thread_id, run_id)?;
        // A turn cut short ends what it started.
        let ended = if matches!(status, "interrupted" | "failed" | "cancelled")
            && !child_turns_continue(terminal)
            && !open.is_empty()
        {
            open.end(&self.run, status, env)
        } else {
            Vec::new()
        };
        let status = if handed_off { "completed" } else { status };
        let now = env.now_iso();
        let settled = |record: &Value, extra: Value| {
            with(
                &with(record, json!({ "status": status, "completedAt": now })),
                extra,
            )
        };
        let mut run = settled(&self.run, json!({}));
        // The start snapshot must not overwrite newer delegated results.
        if let Some(run) = run.as_object_mut() {
            run.remove("delegatedCompletion");
        }
        let node = settled(
            &self.root_node,
            json!({ "checkpointScopeId": self.checkpoint_scope_id }),
        );
        let provider_thread = with(
            &self.provider_thread,
            json!({
                "status": if text(terminal, "threadDisposition") == "broken" { "error" } else { "idle" },
                "updatedAt": now,
            }),
        );
        // Node allocates these three ids before the others.
        let run_event = self.run_event(env, "run.updated", run);
        let node_event = self.run_event(env, "node.updated", node);
        let mut thread_event = env.event("provider-thread.updated", thread_id, provider_thread);
        thread_event.provider_instance_id = Some(text(&self.run, "providerInstanceId").to_string());

        let mut events = ended;
        events.extend(lost.before_attempt);
        events.push(self.run_event(
            env,
            "run-attempt.updated",
            settled(&self.attempt, json!({})),
        ));
        if status == "interrupted" {
            let item = self.interrupt_result(state, terminal, &now)?;
            events.push(self.run_event(env, "turn-item.updated", item));
        }
        // Codex reports a hook that stops the turn as completed; its reason stays visible.
        if status == "completed"
            && let Some(reason) = opt_text(terminal, "reason")
        {
            let item = json!({
                "id": ids::run_signal_turn_item(run_id, "provider-stop-reason"),
                "threadId": thread_id,
                "runId": run_id,
                "nodeId": self.root_node["id"],
                "providerThreadId": self.provider_thread["id"],
                "providerTurnId": self.root_node["providerTurnId"],
                "nativeItemRef": null,
                "parentItemId": null,
                "ordinal": int(&self.run, "ordinal") * 100 + 98,
                "status": "completed",
                "title": "Stopped by the provider",
                "startedAt": now,
                "completedAt": now,
                "updatedAt": now,
                "type": "system_notice",
                "level": "warning",
                "message": reason,
            });
            events.push(self.run_event(env, "turn-item.updated", item));
        }
        events.extend(lost.failure);
        events.extend([run_event, node_event, thread_event]);
        events.extend(self.restored(terminal, env));

        let command_id = format!("command:effect:checkpoint.capture:{run_id}");
        Ok(Plan {
            events,
            effects: vec![PendingEffect {
                effect_id: format!("effect:checkpoint.capture:{run_id}"),
                command_id,
                thread_id: thread_id.to_string(),
                effect_type: "checkpoint.capture".to_string(),
                payload: json!({
                    "type": "checkpoint.capture",
                    "runId": run_id,
                    "scopeId": self.checkpoint_scope_id,
                }),
                available_at: None,
            }],
            // A report that arrived after the turn settled may only be stored.
            keep_stored_context_usage: true,
            move_turn_item_to_end: None,
            // A failed attempt can leave a steer waiting ahead of its checkpoint.
            cancel_unsettled_effects: (status == "failed").then(|| crate::CancelUnsettledEffects {
                thread_ids: vec![thread_id.to_string()],
                effect_types: vec!["provider-turn.steer".to_string()],
                reason: format!("Run {run_id} failed during steer delivery."),
            }),
        })
    }

    /// The answer to a Stop, with the reason the Stop gave or the provider's.
    fn interrupt_result(
        &self,
        state: &dyn State,
        terminal: &Value,
        now: &str,
    ) -> Result<Value, Refusal> {
        let thread_id = text(&self.run, "threadId");
        let run_id = text(&self.run, "id");
        let requested = state
            .rows(thread_id, Table::TurnItems)?
            .into_iter()
            .find(|item| {
                text(item, "type") == "run_interrupt_request"
                    && text(item, "runId") == run_id
                    && text(item, "status") == "completed"
            })
            .and_then(|item| opt_text(&item, "message").map(str::to_string));
        let reason = requested
            .as_deref()
            .or_else(|| opt_text(terminal, "reason"))
            .unwrap_or("Stopped by the provider");
        Ok(interrupt_result_item(
            &self.run,
            &self.root_node,
            &self.provider_thread,
            reason,
            now,
        ))
    }
}

/// Turns that runs ended without stopping, still stored as running on the
/// provider thread of the run about to start. They are stopped before that
/// conversation is used again.
pub fn abandoned_turns(
    state: &dyn State,
    thread_id: &str,
    run_id: &str,
    env: &mut Env<'_>,
) -> Result<Vec<PendingEvent>, Refusal> {
    let runs = state.rows(thread_id, Table::Runs)?;
    let Some(run) = by_id(&runs, run_id) else {
        return Ok(Vec::new());
    };
    let provider_thread = text(run, "providerThreadId");
    let attempts = state.rows(thread_id, Table::Attempts)?;
    let ended = |attempt_id: &str| {
        runs.iter().find(|previous| {
            int(previous, "ordinal") < int(run, "ordinal")
                && text(previous, "providerThreadId") == provider_thread
                && matches!(
                    text(previous, "status"),
                    "failed" | "interrupted" | "cancelled" | "rolled_back"
                )
                && (text(previous, "activeAttemptId") == attempt_id
                    || attempts.iter().any(|attempt| {
                        text(attempt, "id") == attempt_id
                            && text(attempt, "runId") == text(previous, "id")
                    }))
        })
    };
    let turns = state.rows(thread_id, Table::ProviderTurns)?;
    let mut events = Vec::new();
    for turn in &turns {
        if text(turn, "providerThreadId") != provider_thread || text(turn, "status") != "running" {
            continue;
        }
        let Some(previous) = ended(text(turn, "runAttemptId")) else {
            continue;
        };
        let now = env.now_iso();
        let stopped = with(turn, json!({ "status": "interrupted", "completedAt": now }));
        let mut event = env.event("provider-turn.updated", thread_id, stopped);
        event.run_id = Some(text(previous, "id").to_string());
        event.node_id = opt_text(turn, "nodeId").map(str::to_string);
        event.provider_instance_id = Some(text(previous, "providerInstanceId").to_string());
        events.push(event);
    }
    Ok(events)
}

/// `previousTurnInterruptedOnFailure`: the run before this one failed and its
/// turn was interrupted for it. A provider records that as the person's doing,
/// so the next turn says otherwise.
pub fn failure_note(
    state: &dyn State,
    thread_id: &str,
    run_id: &str,
) -> Result<Option<&'static str>, Refusal> {
    let runs = state.rows(thread_id, Table::Runs)?;
    let Some(run) = by_id(&runs, run_id) else {
        return Ok(None);
    };
    let earlier: Vec<Value> = runs
        .iter()
        .filter(|other| text(other, "id") != run_id)
        .cloned()
        .collect();
    let Some(previous) =
        crate::restart_note::latest_started_run(&earlier, text(run, "providerThreadId"))
            .filter(|previous| text(previous, "status") == "failed")
    else {
        return Ok(None);
    };
    let turns = state.rows(thread_id, Table::ProviderTurns)?;
    let latest = turns
        .iter()
        .filter(|turn| turn["runAttemptId"] == previous["activeAttemptId"])
        .max_by_key(|turn| int(turn, "ordinal"));
    Ok(latest
        .filter(|turn| text(turn, "status") == "interrupted")
        .map(|_| {
            "Note: Ocean stopped your previous turn because of a server error, not because of the user. A tool call reported as rejected or interrupted by the user in that turn was cut short by that error; no person asked you to stop."
        }))
}

/// What settling writes for a process that is gone.
#[derive(Default)]
struct Lost {
    before_attempt: Vec<PendingEvent>,
    failure: Option<PendingEvent>,
}

/// The row that answers a Stop: the run was interrupted, and why.
pub(crate) fn interrupt_result_item(
    run: &Value,
    root_node: &Value,
    provider_thread: &Value,
    reason: &str,
    now: &str,
) -> Value {
    let run_id = text(run, "id");
    json!({
        "id": ids::run_signal_turn_item(run_id, "interrupt-result"),
        "threadId": run["threadId"],
        "runId": run_id,
        "nodeId": root_node["id"],
        "providerThreadId": provider_thread["id"],
        "providerTurnId": root_node["providerTurnId"],
        "nativeItemRef": null,
        "parentItemId": ids::run_signal_turn_item(run_id, "interrupt-request"),
        "ordinal": int(run, "ordinal") * 100 + 98,
        "status": "interrupted",
        "title": "Interrupted",
        "startedAt": now,
        "completedAt": now,
        "updatedAt": now,
        "type": "run_interrupt_result",
        "message": reason,
    })
}

/// A Stop request with no result yet.
fn unpaired_interrupt(state: &dyn State, thread_id: &str, run_id: &str) -> Result<bool, Refusal> {
    let items = state.rows(thread_id, Table::TurnItems)?;
    let has = |signal: &str| {
        let id = ids::run_signal_turn_item(run_id, signal);
        items.iter().any(|item| text(item, "id") == id)
    };
    Ok(has("interrupt-request") && !has("interrupt-result"))
}
