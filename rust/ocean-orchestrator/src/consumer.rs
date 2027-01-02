//! The loop of `RunExecutionService` that reads a provider session's events for
//! one run: which events are the run's, which streaming snapshots are stored,
//! what is still open, and when the run ends.

use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};

use crate::{
    Env, PendingEvent, Plan, Refusal, State, TurnStart, after_ingest, ingest,
    ingest::native_thread_branch,
    open_work::{OpenWork, Ordered},
    route::{RouteIdentity, Routing, background_capable},
    rules::*,
    run_execution::RunExecution,
    state::{Table, decoding_defaults},
    streaming::{StreamingFilter, UsageCheckpoints, streamed_thread},
};

/// Decides against the stored state; each plan is committed in turn.
pub type Decide<'a> = dyn FnMut(&dyn State, &mut Env<'_>) -> Result<Vec<Plan>, Refusal> + 'a;

/// What the run loop needs from the server.
pub trait RunHost {
    /// Decides and commits, and returns the events stored.
    fn commit(&mut self, decide: &mut Decide<'_>) -> Result<Vec<PendingEvent>, Refusal>;
    /// A streaming item that is held back takes its place in the timeline now.
    fn reserve_turn_item(
        &mut self,
        thread_id: &str,
        item_id: &str,
        run_id: Option<&str>,
    ) -> Result<(), Refusal>;
    /// The branch checked out in a folder, if it is on one.
    fn checked_out_branch(&mut self, _folder: &str) -> Option<String> {
        None
    }
    /// Stops a provider turn that began after its run was stopped.
    fn interrupt_turn(&mut self, provider_thread: &Value, provider_turn_id: &str);
}

/// The settings a run reads once, as it starts.
#[derive(Debug, Clone)]
pub struct RunSettings {
    /// `responseStreamingMode`: `token`, `paragraph` or `turn`.
    pub streaming_mode: String,
    /// `backgroundCompactionEnabled`, for a provider that can compact aside.
    pub background_compaction: bool,
    /// The provider's own compaction threshold, where its usage reports none.
    pub compaction_threshold: Option<i64>,
}

/// The share of the compaction threshold at which compacting aside starts.
const COMPACTION_START_RATIO: f64 = 0.65;

fn settled(status: &str) -> bool {
    !matches!(status, "pending" | "running" | "waiting")
}

fn turn_over(status: &str) -> bool {
    matches!(status, "completed" | "interrupted" | "failed" | "cancelled")
}

/// A failed turn whose child turns go on and report their own ends.
pub(crate) fn child_turns_continue(terminal: &Value) -> bool {
    text(terminal, "status") == "failed" && flag(terminal, "childTurnsContinue")
}

fn set_member(list: &mut Vec<String>, id: &str, present: bool) {
    let found = list.iter().any(|entry| entry == id);
    if present && !found {
        list.push(id.to_string());
    } else if !present && found {
        list.retain(|entry| entry != id);
    }
}

/// One running run and what it follows of its provider session.
pub struct RunConsumer {
    execution: RunExecution,
    provider_session_id: String,
    identity: RouteIdentity,
    routing: Routing,
    streaming: StreamingFilter,
    usage: UsageCheckpoints,
    settings: RunSettings,
    compaction_trigger: Option<String>,
    terminal: Option<Value>,
    finalized: bool,
    idle_closed: bool,
    owner_lost: bool,
    ownership_checked: bool,
    pending_background_turns: Vec<String>,
    child_turns: Vec<String>,
    /// Subagent id to the thread it runs on.
    child_subagents: Ordered,
    background_items: Vec<String>,
    open: OpenWork,
    root_snapshot_pending: bool,
    child_snapshot_pending: Vec<String>,
    inherited: HashMap<String, String>,
    reserved: HashSet<String>,
}

impl RunConsumer {
    /// Starts the run and follows it.
    pub fn start(
        state: &dyn State,
        start: &TurnStart<'_>,
        settings: RunSettings,
        env: &mut Env<'_>,
    ) -> Result<(Self, Plan), Refusal> {
        // Related work of earlier runs, read as the turn start reads it.
        let thread_id = start.thread_id;
        let mut subagents: Vec<Value> = state
            .rows(thread_id, Table::Subagents)?
            .into_iter()
            .filter(|task| {
                text(task, "origin") == "provider_native" && text(task, "status") == "completed"
            })
            .collect();
        subagents.sort_by(|a, b| text(a, "id").cmp(text(b, "id")));
        let related = |key: &str| -> Vec<String> {
            subagents
                .iter()
                .filter_map(|task| opt_text(task, key).map(str::to_string))
                .collect()
        };
        let (execution, plan) = RunExecution::start(state, start, env)?;
        let identity = execution.identity();
        let runs = state.rows(thread_id, Table::Runs)?;
        let ordinal = by_id(&runs, &identity.run_id).map_or(0, |run| int(run, "ordinal"));
        let inherited: Vec<(String, String)> = state
            .rows(thread_id, Table::TurnItems)?
            .iter()
            .filter(|item| {
                text(item, "providerThreadId") == identity.provider_thread_id
                    && background_capable(text(item, "type"))
                    && !settled(text(item, "status"))
                    && runs.iter().any(|run| {
                        run.get("id") == item.get("runId")
                            && int(run, "ordinal") < ordinal
                            && matches!(text(run, "status"), "interrupted" | "failed" | "cancelled")
                    })
            })
            .map(|item| {
                (
                    text(item, "id").to_string(),
                    text(item, "runId").to_string(),
                )
            })
            .collect();
        let routing = Routing::new(
            &identity,
            execution.attempt_provider_turn(),
            &related("childThreadId"),
            &related("providerThreadId"),
            &inherited,
        );
        Ok((
            Self {
                provider_session_id: text(start.provider_session, "id").to_string(),
                identity,
                routing,
                streaming: StreamingFilter::new(&settings.streaming_mode),
                usage: UsageCheckpoints::default(),
                settings,
                compaction_trigger: None,
                terminal: None,
                finalized: false,
                idle_closed: false,
                owner_lost: false,
                ownership_checked: false,
                pending_background_turns: Vec::new(),
                child_turns: Vec::new(),
                child_subagents: Ordered::default(),
                background_items: inherited.iter().map(|(id, _)| id.clone()).collect(),
                open: OpenWork::default(),
                root_snapshot_pending: false,
                child_snapshot_pending: Vec::new(),
                inherited: inherited.into_iter().collect(),
                reserved: HashSet::new(),
                execution,
            },
            plan,
        ))
    }

    /// Keeps what a dropped prompt has to put back.
    pub fn restore_on_drop(&mut self, handoffs: Vec<Value>) {
        self.execution.set_restorable(handoffs);
    }

    pub fn run_id(&self) -> &str {
        &self.identity.run_id
    }

    pub fn thread_id(&self) -> &str {
        self.execution.thread_id()
    }

    /// When the loop next has something held back to store, if nothing arrives.
    pub fn next_wake(&self) -> Option<i64> {
        if self.idle_closed {
            return None;
        }
        [self.streaming.next_due(), self.usage.due_at()]
            .into_iter()
            .flatten()
            .min()
    }

    fn ingest_input(&self, event: &Value) -> Value {
        json!({
            "providerSessionId": self.provider_session_id,
            "providerInstanceId": self.execution.provider_instance_id(),
            "threadId": self.identity.thread_id,
            "runId": self.identity.run_id,
            "nodeId": self.execution.root_node_id(),
            "event": event,
        })
    }

    /// Stores `delivered`, the form of `event` that goes in now.
    fn store(
        &mut self,
        host: &mut dyn RunHost,
        event: &Value,
        delivered: &Value,
    ) -> Result<usize, Refusal> {
        let mut input = self.ingest_input(delivered);
        let root_update = text(event, "type") == "provider_thread.updated"
            && text(&event["providerThread"], "id") == self.identity.provider_thread_id;
        let after_terminal = self.terminal.is_some();
        if root_update {
            // A late snapshot writes only while the thread is still this run's.
            if after_terminal {
                input["writeIfProviderThreadOwner"] = json!({
                    "providerThreadId": self.identity.provider_thread_id,
                    "runId": self.identity.run_id,
                    "activeAttemptId": self.identity.attempt_id,
                    "expectedLastRunOrdinal": self.execution.ordinal(),
                });
            } else {
                input["writeIfRunCurrent"] = json!({
                    "runId": self.identity.run_id,
                    "activeAttemptId": self.identity.attempt_id,
                    "expectedStatus": "running",
                });
            }
        }
        let stored = host.commit(&mut |state, env| ingest(state, &input, env).map(|p| vec![p]))?;
        if !stored.is_empty() {
            host.commit(&mut |state, env| after_ingest(state, &input, env))?;
        }
        // Git renames before it scans stored threads, so one created after that
        // scan still names the old branch.
        for created in stored
            .iter()
            .filter(|_| text(event, "type") == "app_thread.created")
        {
            let thread = &created.payload;
            if created.event_type != "thread.created" {
                continue;
            }
            let (Some(folder), Some(branch)) =
                (thread["worktreePath"].as_str(), thread["branch"].as_str())
            else {
                continue;
            };
            if let Some(head) = host
                .checked_out_branch(folder)
                .filter(|head| head != branch)
            {
                host.commit(&mut |_, env| {
                    Ok(vec![native_thread_branch(&input, thread, &head, env)])
                })?;
            }
        }
        if root_update && after_terminal && stored.is_empty() {
            self.owner_lost = true;
        }
        Ok(stored.len())
    }

    /// Whether the run still is the attempt this loop follows, and running.
    fn still_running(&self, host: &mut dyn RunHost) -> Result<bool, Refusal> {
        let mut running = false;
        let identity = &self.identity;
        host.commit(&mut |state, _| {
            running = state
                .rows(&identity.thread_id, Table::Runs)?
                .iter()
                .any(|run| {
                    text(run, "id") == identity.run_id
                        && text(run, "activeAttemptId") == identity.attempt_id
                        && text(run, "status") == "running"
                });
            Ok(Vec::new())
        })?;
        Ok(running)
    }

    /// The crossing of the compaction threshold, which is stored at once.
    fn crosses_compaction(&mut self, turn: &Value) -> bool {
        if !self.settings.background_compaction || text(turn, "status") != "running" {
            return false;
        }
        let usage = turn.get("tokenUsage").filter(|usage| !usage.is_null());
        let threshold = usage
            .and_then(|usage| usage.get("autoCompactThreshold").and_then(Value::as_i64))
            .or(self.settings.compaction_threshold);
        let trigger = usage
            .zip(threshold)
            .filter(|(usage, threshold)| {
                int(usage, "usedTokens") as f64 >= COMPACTION_START_RATIO * *threshold as f64
            })
            .map(|(_, threshold)| format!("{}:{threshold}", text(turn, "id")));
        let crosses = trigger.is_some() && trigger != self.compaction_trigger;
        self.compaction_trigger = trigger;
        crosses
    }

    /// Takes one event of the provider session. Returns whether the run's turn
    /// ended, after which [`Self::finalize`] settles it.
    pub fn deliver(
        &mut self,
        host: &mut dyn RunHost,
        event: &Value,
        now: i64,
    ) -> Result<bool, Refusal> {
        if !self.route(event) {
            return Ok(false);
        }
        let kind = text(event, "type");
        // The held usage goes in before the turn's end.
        if kind == "turn.terminal"
            && let Some(pending) = self.usage.finish()
        {
            self.store(host, &pending, &pending)?;
        }
        let turn = &event["providerTurn"];
        let root_turn = kind == "provider_turn.updated"
            && text(turn, "runAttemptId") == self.identity.attempt_id
            && text(turn, "providerThreadId") == self.identity.provider_thread_id;
        if root_turn {
            let immediate = self.crosses_compaction(turn);
            let (flush, hold) = self.usage.offer(event, now, immediate);
            if let Some(flush) = flush {
                self.store(host, &flush, &flush)?;
            }
            if hold {
                return Ok(false);
            }
        }
        let delivered = self.streaming.filter(event, now);
        let mut stored = 0;
        let started = root_turn && !turn_over(text(turn, "status")) && !self.ownership_checked;
        if let Some(delivered) = &delivered {
            stored = self.store(host, event, delivered)?;
            // A Stop that came before the turn was stored never reached it.
            if started {
                self.ownership_checked = true;
                if !self.still_running(host)? {
                    host.interrupt_turn(self.execution.provider_thread(), text(turn, "id"));
                }
            }
        } else if kind == "turn_item.updated" {
            let item = &event["turnItem"];
            let id = text(item, "id");
            if matches!(text(item, "type"), "assistant_message" | "reasoning")
                && flag(item, "streaming")
                && !self.reserved.contains(id)
            {
                host.reserve_turn_item(text(item, "threadId"), id, opt_text(item, "runId"))?;
                self.reserved.insert(id.to_string());
            }
        }
        if kind == "provider_thread.updated" {
            let thread = &event["providerThread"];
            let pending = event.get("pendingBackgroundWork");
            if text(thread, "id") == self.identity.provider_thread_id {
                if stored > 0 {
                    let mut snapshot = thread.clone();
                    decoding_defaults(Some(Table::ProviderThreads), &mut snapshot);
                    self.root_snapshot_pending = pending == Some(&Value::Bool(true))
                        || snapshot["pendingBackgroundTasks"]
                            .as_array()
                            .is_some_and(|tasks| !tasks.is_empty());
                    self.execution.set_provider_thread(snapshot);
                }
            } else if let Some(Value::Bool(pending)) = pending {
                set_member(
                    &mut self.child_snapshot_pending,
                    text(thread, "id"),
                    *pending,
                );
            }
        }
        if kind == "background_work.updated" {
            set_member(
                &mut self.pending_background_turns,
                text(event, "providerTurnId"),
                flag(event, "pending"),
            );
        }
        if kind == "turn.terminal" {
            self.terminal = Some(event.clone());
        }
        self.track(event, delivered.is_some());
        Ok(kind == "turn.terminal")
    }

    /// Routes one event, and lets go of a child a later run took over.
    fn route(&mut self, event: &Value) -> bool {
        let moved = (text(event, "type") == "subagent.updated")
            .then(|| &event["subagent"])
            .and_then(|task| Some((task, opt_text(task, "childThreadId")?)))
            .filter(|(_, child)| self.routing.owns_thread(child));
        let accepted = self.routing.take(&self.identity, event);
        let Some((task, child)) = moved else {
            return accepted;
        };
        if self.routing.owns_thread(child) {
            return accepted;
        }
        let task_id = text(task, "id").to_string();
        let mut subagent_ids = vec![task_id.clone()];
        subagent_ids.extend(
            self.open
                .subagents
                .values()
                .filter(|entry| text(entry, "threadId") == child)
                .map(|entry| text(entry, "id").to_string()),
        );
        let detached: Vec<String> = self
            .open
            .child_turn_items
            .values()
            .chain(self.open.turn_items.values())
            .filter(|item| text(item, "threadId") == child || text(item, "nodeId") == task_id)
            .map(|item| text(item, "id").to_string())
            .collect();
        self.open
            .child_turn_items
            .retain(|_, item| text(item, "threadId") != child);
        self.open.turn_items.delete(&task_id);
        self.open
            .subagents
            .retain(|id, _| !subagent_ids.iter().any(|gone| gone == id));
        self.open
            .nodes
            .retain(|id, node| id != task_id && text(node, "threadId") != child);
        self.open.linked_child_threads.retain(|id| id != child);
        self.child_subagents.retain(|id, thread| {
            !subagent_ids.iter().any(|gone| gone == id) && thread.as_str() != Some(child)
        });
        let owned = &self.routing.owned_provider_turns;
        self.child_turns.retain(|id| owned.contains_key(id));
        self.pending_background_turns
            .retain(|id| owned.contains_key(id));
        let threads = &self.routing.owned_provider_threads;
        self.child_snapshot_pending
            .retain(|id| threads.contains(id));
        self.background_items.retain(|id| !detached.contains(id));
        accepted
    }

    /// `trackChildLifecycle`: what is still running under this run.
    fn track(&mut self, event: &Value, deliverable: bool) {
        let run_id = self.identity.run_id.clone();
        let run_thread = self.identity.thread_id.clone();
        match text(event, "type") {
            "provider_turn.updated" => {
                let turn = &event["providerTurn"];
                let id = text(turn, "id");
                let root = text(turn, "runAttemptId") == self.identity.attempt_id
                    || self.routing.root_provider_turn.as_deref() == Some(id);
                if !root {
                    set_member(&mut self.child_turns, id, !turn_over(text(turn, "status")));
                }
            }
            "subagent.updated" => {
                let task = &event["subagent"];
                let id = text(task, "id");
                let thread = text(task, "threadId");
                let of_run = text(task, "runId") == run_id;
                let of_child = thread != run_thread && self.routing.owns_thread(thread);
                let done = settled(text(task, "status"));
                if of_run || of_child {
                    if done {
                        self.child_subagents.delete(id);
                    } else {
                        self.child_subagents.set(id, json!(thread));
                    }
                }
                // A provider records nested native subagents on the child
                // thread without a run; they end with this run too.
                if of_run
                    || (of_child
                        && !set(task, "runId")
                        && text(task, "origin") == "provider_native")
                {
                    self.open.link(opt_text(task, "childThreadId"));
                    if done {
                        self.open.subagents.delete(id);
                    } else {
                        self.open.subagents.set(id, task.clone());
                    }
                }
            }
            "node.updated" => {
                let node = &event["node"];
                let thread = text(node, "threadId");
                let root_subagent =
                    text(node, "kind") == "subagent" && text(node, "runId") == run_id;
                let of_child = thread != run_thread && self.routing.owns_thread(thread);
                if !root_subagent
                    && !(of_child && (!set(node, "runId") || text(node, "runId") == run_id))
                {
                    return;
                }
                if settled(text(node, "status")) {
                    self.open.nodes.delete(text(node, "id"));
                } else {
                    self.open.nodes.set(text(node, "id"), node.clone());
                }
            }
            "turn_item.updated" => {
                let item = &event["turnItem"];
                let id = text(item, "id");
                let thread = text(item, "threadId");
                let of_run = text(item, "runId") == run_id;
                let of_child = thread != run_thread && self.routing.owns_thread(thread);
                let inherited = thread == run_thread
                    && set(item, "runId")
                    && self.inherited.get(id).map(String::as_str) == opt_text(item, "runId");
                let done = settled(text(item, "status"));
                if background_capable(text(item, "type")) && (of_run || of_child || inherited) {
                    set_member(&mut self.background_items, id, !done);
                }
                if of_child && (!set(item, "runId") || of_run) && deliverable {
                    if done {
                        self.open.child_turn_items.delete(id);
                    } else {
                        self.open.child_turn_items.set(id, item.clone());
                    }
                }
                if of_run && text(item, "type") == "subagent" {
                    self.open.link(opt_text(item, "childThreadId"));
                    let task = text(item, "subagentId");
                    if done {
                        self.open.turn_items.delete(task);
                    } else {
                        self.open.turn_items.set(task, item.clone());
                    }
                }
            }
            _ => {}
        }
    }

    /// The timer of held snapshots fired. `woke_at` is when it was set for.
    pub fn idle_flush(
        &mut self,
        host: &mut dyn RunHost,
        woke_at: i64,
        now: i64,
    ) -> Result<(), Refusal> {
        if self.idle_closed {
            return Ok(());
        }
        let now = now.max(woke_at);
        if let Some(pending) = self.usage.take_due(now) {
            self.store(host, &pending, &pending)?;
        }
        for event in self.streaming.take_due(now) {
            // Settling the run closed its messages; only children may stream.
            if self.finalized && streamed_thread(&event) == Some(&self.identity.thread_id) {
                continue;
            }
            // The held text's child may have gone to another run since.
            if !self.routing.clone().take(&self.identity, &event) {
                continue;
            }
            self.store(host, &event, &event)?;
            self.track(&event, true);
        }
        Ok(())
    }

    /// Settles the run whose turn ended.
    pub fn finalize(&mut self, host: &mut dyn RunHost) -> Result<(), Refusal> {
        if self.finalized {
            return Ok(());
        }
        let Some(terminal) = self.terminal.clone() else {
            return Ok(());
        };
        let execution = &self.execution;
        let open = &self.open;
        host.commit(&mut |state, env| {
            execution
                .finalize(state, &terminal, open, env)
                .map(|plan| vec![plan])
        })?;
        if matches!(
            text(&terminal, "status"),
            "interrupted" | "failed" | "cancelled"
        ) && !child_turns_continue(&terminal)
        {
            self.open = OpenWork::default();
            self.idle_closed = true;
        }
        self.finalized = true;
        Ok(())
    }

    /// The provider's process is gone, so this run fails now.
    pub fn stream_failed(&mut self, host: &mut dyn RunHost, message: &str) -> Result<(), Refusal> {
        self.fail(host, ("unknown", message))
    }

    /// The session let go of this run's thread, so its turn will never report
    /// an end. One that moved its own chat settles as cut off; any other fails.
    pub fn detached(&mut self, host: &mut dyn RunHost, message: &str) -> Result<(), Refusal> {
        if self.finalized {
            return Ok(());
        }
        let mut moved = false;
        let execution = &self.execution;
        host.commit(&mut |state, _| {
            moved = execution.moved(state)?;
            Ok(Vec::new())
        })?;
        if !moved {
            return self.stream_failed(host, message);
        }
        self.terminal = Some(json!({
            "type": "turn.terminal",
            "status": "interrupted",
            "providerTurnId": self.routing.root_provider_turn,
            "threadDisposition": "reusable",
        }));
        self.finalize(host)
    }

    /// The provider did not take the turn.
    pub fn start_failed(&mut self, host: &mut dyn RunHost, message: &str) -> Result<(), Refusal> {
        self.fail(host, ("provider_error", message))
    }

    fn fail(&mut self, host: &mut dyn RunHost, failure: (&str, &str)) -> Result<(), Refusal> {
        if self.finalized {
            return Ok(());
        }
        if let Some(pending) = self.usage.finish() {
            self.store(host, &pending, &pending)?;
        }
        let execution = &self.execution;
        let root = self.routing.root_provider_turn.as_deref();
        let open = &self.open;
        host.commit(&mut |state, env| {
            execution
                .fail_stream(state, root, failure, open, env)
                .map(|plan| vec![plan])
        })?;
        self.open = OpenWork::default();
        self.idle_closed = true;
        self.finalized = true;
        Ok(())
    }

    /// Whether the loop can stop reading the session. `pending_work` is the
    /// adapter's own answer for this run's native thread.
    pub fn done(&self, pending_work: bool) -> bool {
        let Some(terminal) = &self.terminal else {
            return false;
        };
        let cut_short = text(terminal, "status") != "completed" && !child_turns_continue(terminal);
        if !cut_short
            && !(self.pending_background_turns.is_empty()
                && self.child_turns.is_empty()
                && self.child_subagents.is_empty())
        {
            return false;
        }
        let background = self.root_snapshot_pending || pending_work;
        if cut_short {
            return text(terminal, "status") != "failed" || self.owner_lost || !background;
        }
        if !self.background_items.is_empty() || !self.child_snapshot_pending.is_empty() {
            return false;
        }
        self.owner_lost || !background
    }
}
