//! Node's native goals: what Codex reports of a thread's goal, and the run held
//! open while an active goal is due its next turn.

use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};

use super::{CodexExactEmitter, DRIVER, TS};
use crate::{host::HostTurn, ids};

#[derive(Default)]
pub(super) struct Goals {
    /// Per native thread; absent until Codex reports it or is asked.
    known: HashMap<String, Option<Value>>,
    /// The root provider thread records goals are published on.
    threads: HashMap<String, Value>,
    paused_for_wake: HashSet<String>,
    /// Threads whose updates wait until a load or `/goal` set is done.
    held_updates: HashSet<String>,
    /// Stops in progress, per thread.
    stops: HashMap<String, u32>,
    /// Goals being activated, and whether Stop cancelled that.
    activating: HashMap<String, bool>,
    hold: Option<Hold>,
    holds: u64,
    /// The turn Codex runs on its own, which no run owns.
    orphan: Option<(String, String)>,
    actions: Vec<GoalAction>,
    /// A `turn/start` is out and no turn has begun.
    starting: bool,
    /// The native turns of the current run, oldest first.
    pub(super) run_turns: Vec<String>,
}

/// A completed turn whose run waits for the goal's next one.
struct Hold {
    serial: u64,
    thread: String,
    turn: Value,
    terminal: Value,
}

/// What the live adapter has to do for a goal.
#[derive(Debug)]
pub(crate) enum GoalAction {
    /// Give Codex its grace to start the next turn of the held run `serial`.
    Grace { serial: u64, thread: String },
    /// Stop a turn no run owns.
    Orphan {
        thread: String,
        turn: String,
        /// A Stop is in progress.
        stopping: bool,
    },
}

/// `providerGoalFromCodex`.
pub(crate) fn goal_from_codex(goal: &Value) -> Option<Value> {
    let objective = goal["objective"].as_str().unwrap_or_default().trim();
    if goal.is_null() || objective.is_empty() {
        return None;
    }
    let status = match goal["status"].as_str() {
        Some("usageLimited") => "usage_limited",
        Some("budgetLimited") => "budget_limited",
        other => other.unwrap_or("active"),
    };
    let count = |key: &str| goal[key].as_i64().unwrap_or(0).max(0);
    Some(json!({
        "objective": objective,
        "status": status,
        "tokensUsed": count("tokensUsed"),
        "tokenBudget": goal["tokenBudget"],
        "timeUsedSeconds": count("timeUsedSeconds"),
    }))
}

impl CodexExactEmitter {
    /// Keeps a root provider thread's record, to publish its goal on.
    pub(crate) fn set_thread_record(&mut self, record: Value) {
        if let Some(native) = record["nativeThreadRef"]["nativeId"].as_str() {
            self.goals.threads.insert(native.to_string(), record);
        }
    }

    pub(crate) fn thread_record(&self, thread: &str) -> Option<&Value> {
        self.goals.threads.get(thread)
    }

    /// Sets a goal Codex answered a request with.
    pub(crate) fn set_goal(&mut self, thread: &str, goal: Option<Value>) {
        self.goals.known.insert(thread.to_string(), goal);
    }

    /// `completeGoalCommandTurn`: a `/goal` turn Codex never sees.
    pub(crate) fn goal_command_turn(
        &mut self,
        turn: HostTurn,
        thread: &str,
        reply: Option<&str>,
    ) -> Vec<Value> {
        let native = format!("goal-command:{}", turn.attempt_id);
        self.begin_host_turn(turn);
        self.native_turn_id.clone_from(&native);
        self.turn_id = ids::provider_turn(DRIVER, &native);
        self.next_item_ordinal = self.turn.provider_turn_ordinal * 100 + 1;
        self.turn_started_at = None;
        self.in_turn = true;
        let provider_turn = |emitter: &Self, status: &str, completed_at: Option<&str>| {
            let mut turn = emitter.base_turn_obj(status, completed_at);
            turn.insert("nativeTurnRef".into(), Value::Null);
            json!({
                "type": "provider_turn.updated",
                "driver": DRIVER,
                "threadId": emitter.app_thread_id,
                "providerTurn": Value::Object(turn),
            })
        };
        let mut out = vec![provider_turn(self, "running", None)];
        out.extend(self.publish_goal(thread));
        if let Some(reply) = reply {
            out.extend(self.complete_message(&native, &json!({ "id": native, "text": reply })));
        }
        out.push(provider_turn(self, "completed", Some(TS)));
        out.push(json!({
            "type": "turn.terminal",
            "driver": DRIVER,
            "providerThreadId": self.provider_thread_id,
            "providerTurnId": self.turn_id,
            "runOrdinal": self.run_ordinal,
            "status": "completed",
            "failure": null,
            "threadDisposition": "reusable",
        }));
        self.in_turn = false;
        out
    }

    pub(crate) fn goal(&self, thread: &str) -> Option<Option<&Value>> {
        self.goals.known.get(thread).map(Option::as_ref)
    }

    pub(crate) fn goal_active(&self, thread: &str) -> bool {
        self.goal(thread)
            .flatten()
            .is_some_and(|goal| goal["status"] == "active")
    }

    /// `recordNativeGoal`, keeping what `record` says it was paused for.
    pub(crate) fn record_goal(
        &mut self,
        thread: &str,
        goal: Option<Value>,
        previous: Option<&Value>,
    ) {
        let status = goal.as_ref().and_then(|goal| goal["status"].as_str());
        if status != Some("paused") {
            self.goals.paused_for_wake.remove(thread);
        } else if !self.goals.known.contains_key(thread) {
            let kept = previous
                .filter(|previous| !previous.is_null())
                .or_else(|| self.goals.threads.get(thread).map(|record| &record["goal"]));
            if kept.is_some_and(|kept| {
                kept["status"] == "paused"
                    && kept["resumeOnWake"] == true
                    && goal
                        .as_ref()
                        .is_some_and(|goal| goal["objective"] == kept["objective"])
            }) {
                self.goals.paused_for_wake.insert(thread.to_string());
            }
        }
        self.goals.known.insert(thread.to_string(), goal);
    }

    /// The thread's `provider_thread.updated`, when its goal has changed.
    pub(crate) fn publish_goal(&mut self, thread: &str) -> Vec<Value> {
        if self.goals.held_updates.contains(thread) {
            return Vec::new();
        }
        let Some(native_goal) = self.goals.known.get(thread).cloned() else {
            return Vec::new();
        };
        let Some(record) = self.goals.threads.get_mut(thread) else {
            return Vec::new();
        };
        let mut goal = native_goal.unwrap_or(Value::Null);
        if goal["status"] == "paused" && self.goals.paused_for_wake.contains(thread) {
            goal["resumeOnWake"] = json!(true);
        }
        if record["goal"] == goal {
            return Vec::new();
        }
        record["goal"] = goal;
        record["updatedAt"] = json!(TS);
        vec![json!({
            "type": "provider_thread.updated",
            "driver": DRIVER,
            "providerThread": record,
        })]
    }

    /// `thread/goal/updated` or `thread/goal/cleared`.
    pub(super) fn goal_reported(&mut self, thread: &str, goal: &Value) -> Vec<Value> {
        self.record_goal(thread, goal_from_codex(goal), None);
        let mut out = self.publish_goal(thread);
        if goal["status"] != "active" {
            out.extend(self.release_hold(thread));
        }
        out
    }

    pub(crate) fn hold_goal_updates(&mut self, thread: &str) {
        self.goals.held_updates.insert(thread.to_string());
    }

    pub(crate) fn release_goal_updates(&mut self, thread: &str) -> Vec<Value> {
        if !self.goals.held_updates.remove(thread) {
            return Vec::new();
        }
        self.publish_goal(thread)
    }

    pub(crate) fn begin_goal_stop(&mut self, thread: &str) {
        *self.goals.stops.entry(thread.to_string()).or_default() += 1;
        if let Some(stopped) = self.goals.activating.get_mut(thread) {
            *stopped = true;
        }
    }

    pub(crate) fn end_goal_stop(&mut self, thread: &str) {
        if let Some(stops) = self.goals.stops.get_mut(thread) {
            *stops -= 1;
            if *stops == 0 {
                self.goals.stops.remove(thread);
            }
        }
    }

    pub(crate) fn goal_stopping(&self, thread: &str) -> bool {
        self.goals.stops.contains_key(thread)
    }

    /// The objective a wake is continuing, once, when the goal waited for one.
    pub(crate) fn take_wake_pause(&mut self, thread: &str) -> bool {
        self.goals.paused_for_wake.remove(thread)
    }

    pub(crate) fn wake_paused(&self, thread: &str) -> bool {
        self.goals.paused_for_wake.contains(thread)
    }

    pub(crate) fn restore_wake_pause(&mut self, thread: &str) -> Vec<Value> {
        self.goals.paused_for_wake.insert(thread.to_string());
        self.publish_goal(thread)
    }

    pub(crate) fn begin_activation(&mut self, thread: &str) {
        self.goals.activating.insert(thread.to_string(), false);
    }

    pub(crate) fn activation_stopped(&self, thread: &str) -> bool {
        self.goals.activating.get(thread).copied().unwrap_or(true)
    }

    pub(crate) fn end_activation(&mut self, thread: &str) -> Vec<Value> {
        self.goals.activating.remove(thread);
        if self.goal_active(thread) {
            return Vec::new();
        }
        self.release_hold(thread)
    }

    /// Whether a root turn that completed keeps its run open.
    pub(super) fn holds_for_goal(&self, thread: &str) -> bool {
        self.goal_active(thread) || self.goals.activating.get(thread) == Some(&false)
    }

    /// Keeps the turn's own end back until the goal's next turn or its release.
    pub(super) fn hold_run(&mut self, thread: &str, turn: Value, terminal: Value) {
        self.goals.holds += 1;
        let serial = self.goals.holds;
        self.goals.hold = Some(Hold {
            serial,
            thread: thread.to_string(),
            turn,
            terminal,
        });
        self.goals.actions.push(GoalAction::Grace {
            serial,
            thread: thread.to_string(),
        });
    }

    fn settle(&mut self, hold: Hold, status: &str) -> Vec<Value> {
        if status == "completed" {
            self.suggest_after = hold.turn["providerTurn"]["nativeTurnRef"]["nativeId"]
                .as_str()
                .map(String::from);
        }
        let mut terminal = hold.terminal;
        terminal["status"] = json!(status);
        vec![hold.turn, terminal]
    }

    pub(crate) fn release_hold(&mut self, thread: &str) -> Vec<Value> {
        if self.goals.stops.contains_key(thread) {
            return Vec::new();
        }
        match self.goals.hold.take_if(|hold| hold.thread == thread) {
            Some(hold) => self.settle(hold, "completed"),
            None => Vec::new(),
        }
    }

    /// Takes the hold `serial` from any turn Codex might still start, so its
    /// goal can be paused: `claimGoalHold`.
    pub(crate) fn claim_hold(&mut self, serial: u64) -> Option<ClaimedHold> {
        let thread = self
            .goals
            .hold
            .as_ref()
            .filter(|hold| hold.serial == serial)?
            .thread
            .clone();
        if self.goal_stopping(&thread) || !self.goal_active(&thread) {
            return None;
        }
        let hold = self.goals.hold.take()?;
        self.begin_goal_stop(&thread);
        Some(ClaimedHold(hold))
    }

    pub(crate) fn settle_claimed(&mut self, claimed: ClaimedHold, status: &str) -> Vec<Value> {
        self.settle(claimed.0, status)
    }

    /// Ends the held run as Stop does; nothing when it is not this run's.
    pub(crate) fn stop_held(&mut self, thread: &str) -> Option<Vec<Value>> {
        let hold = self.goals.hold.take_if(|hold| hold.thread == thread)?;
        Some(self.settle(hold, "interrupted"))
    }

    /// Whether the run on `thread` is held for its goal.
    pub(crate) fn goal_held(&self, thread: &str) -> bool {
        self.goals
            .hold
            .as_ref()
            .is_some_and(|hold| hold.thread == thread)
    }

    /// A turn Codex started while the run is held carries the run on, under
    /// the next provider turn; this gives the held turn's own end.
    pub(super) fn adopt_held(&mut self, thread: &str) -> Vec<Value> {
        let Some(hold) = self.goals.hold.take_if(|hold| hold.thread == thread) else {
            return Vec::new();
        };
        self.turn.provider_turn_ordinal += 1;
        self.next_item_ordinal = self.turn.provider_turn_ordinal * 100 + 1;
        vec![hold.turn]
    }

    /// Whether a turn Codex started on its own has no run; it is stopped.
    pub(super) fn orphan_turn(&mut self, thread: &str, turn: &str) -> bool {
        let stopping = self.goal_stopping(thread);
        if self.in_turn
            || self.goals.starting
            || !self.goals.threads.contains_key(thread)
            || !(self.goal_active(thread) || stopping)
        {
            return false;
        }
        self.goals.orphan = Some((thread.to_string(), turn.to_string()));
        self.goals.actions.push(GoalAction::Orphan {
            thread: thread.to_string(),
            turn: turn.to_string(),
            stopping,
        });
        true
    }

    pub(crate) fn set_turn_starting(&mut self, starting: bool) {
        self.goals.starting = starting;
    }

    /// Whether the frame belongs to a turn no run owns, whose events nothing
    /// takes. Its end forgets it.
    pub(super) fn of_orphan(&mut self, frame: &Value) -> bool {
        let Some((thread, turn)) = &self.goals.orphan else {
            return false;
        };
        let params = &frame["params"];
        if params["threadId"] != thread.as_str() {
            return false;
        }
        let named = params["turnId"]
            .as_str()
            .or_else(|| params["turn"]["id"].as_str());
        if named != Some(turn.as_str()) {
            return false;
        }
        if frame["method"] == "turn/completed" {
            self.goals.orphan = None;
        }
        true
    }

    pub(crate) fn orphan_running(&self, thread: &str) -> bool {
        self.goals
            .orphan
            .as_ref()
            .is_some_and(|orphan| orphan.0 == thread)
    }

    pub(crate) fn end_orphan(&mut self, thread: &str) {
        self.goals.orphan.take_if(|orphan| orphan.0 == thread);
    }

    pub(crate) fn take_goal_actions(&mut self) -> Vec<GoalAction> {
        std::mem::take(&mut self.goals.actions)
    }

    /// The newest native turn of the run `turn` belongs to.
    pub(crate) fn latest_run_turn(&self, turn: &str) -> Option<&str> {
        if !self.goals.run_turns.iter().any(|known| known == turn) {
            return None;
        }
        self.goals.run_turns.last().map(String::as_str)
    }

    pub(crate) fn run_turns(&self) -> &[String] {
        &self.goals.run_turns
    }

    /// Notes a native turn of the current run.
    pub(super) fn note_run_turn(&mut self, turn: &str) {
        if !self.goals.run_turns.iter().any(|known| known == turn) {
            self.goals.run_turns.push(turn.to_string());
        }
    }
}

/// A held run no turn can take up any more.
pub(crate) struct ClaimedHold(Hold);
