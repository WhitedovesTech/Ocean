//! Node's native goals over the app server: `/goal`, pausing, the grace for a
//! goal's next turn, and the loads a server restart leaves behind.

use std::time::Duration;

use serde_json::{Value, json};
use tokio::time::Instant;

use super::{Inner, LiveError, TurnSend, text};
use crate::{codex_exact::goal_from_codex, host::turn_from};

/// Codex starts the next goal turn milliseconds after the last one completes.
const GRACE: Duration = Duration::from_secs(5);
/// A claimed hold keeps the run open no longer than this.
const PAUSE_DEADLINE: Duration = Duration::from_secs(10);
/// Stop still has to interrupt the turn after an unanswered pause.
const STOP_PAUSE_DEADLINE: Duration = Duration::from_secs(1);
/// `codex_protocol::protocol::MAX_THREAD_GOAL_OBJECTIVE_CHARS`.
const MAX_OBJECTIVE_CHARS: usize = 4_000;

/// A thread loaded to continue a run a server restart cut off.
#[derive(Clone)]
pub(super) struct RestartLoad {
    pub(super) serial: u64,
    pub(super) run_id: String,
    /// Codex accepted the load.
    pub(super) loaded: bool,
    /// Its run is over.
    pub(super) ended: bool,
}

pub(super) enum GoalCommand {
    Show,
    Clear,
    Pause,
    Resume,
    Set(String),
}

/// `parseCodexGoalCommand`.
pub(super) fn parse(message: &Value) -> Option<GoalCommand> {
    if message["attachments"]
        .as_array()
        .is_some_and(|list| !list.is_empty())
    {
        return None;
    }
    let rest = text(message, &["text"]).trim().strip_prefix("/goal")?;
    if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let argument = rest.trim();
    Some(match argument.to_lowercase().as_str() {
        "" | "edit" => GoalCommand::Show,
        "clear" => GoalCommand::Clear,
        "pause" => GoalCommand::Pause,
        "resume" => GoalCommand::Resume,
        // Codex cannot edit a goal; setting this would replace the current one.
        lower if lower.starts_with("edit") && lower[4..].starts_with(char::is_whitespace) => {
            GoalCommand::Show
        }
        _ => GoalCommand::Set(argument.to_string()),
    })
}

/// A Codex without goals has none to read.
fn unsupported(error: &LiveError) -> bool {
    matches!(error, LiveError::Refused { code, message, .. }
        if *code == -32601
            || (*code == -32600
                && (message == "goals feature is disabled"
                    || message.starts_with("Invalid request: unknown variant"))))
}

/// The message of the turn that continues a goal after a restart. An empty one
/// reads to the agent as a request to stop, so it says the goal still stands.
pub(super) fn with_restart_context(message: &Value, objective: &str) -> Value {
    let context = format!(
        "This thread's goal was not paused or changed, and it is still active. Do not call create_goal. For context, the goal is: {objective}"
    );
    let mut message = message.clone();
    let said = text(&message, &["text"]);
    message["text"] = json!(if said.is_empty() {
        context
    } else {
        format!("{said}\n\n{context}")
    });
    message
}

impl Inner {
    /// Runs `change` on the slot's translator and publishes what it gives.
    async fn translate(
        &self,
        slot: usize,
        change: impl FnOnce(&mut crate::codex_exact::CodexExactEmitter) -> Vec<Value>,
    ) {
        let _order = self.order.lock().await;
        let events = change(&mut self.lock().slots[slot].translator);
        self.send(events).await;
    }

    pub(super) fn known_goal(&self, slot: usize, thread: &str) -> Option<Option<Value>> {
        self.lock().slots[slot]
            .translator
            .goal(thread)
            .map(|goal| goal.cloned())
    }

    fn goal_status(&self, slot: usize, thread: &str) -> Option<String> {
        self.known_goal(slot, thread)
            .flatten()
            .map(|goal| text(&goal, &["status"]).to_string())
    }

    /// `thread/goal/set` with a new status; the answer is the goal now.
    async fn set_goal_status(
        &self,
        slot: usize,
        thread: &str,
        status: &str,
        deadline: Option<Duration>,
    ) -> Result<Option<Value>, LiveError> {
        let params = json!({ "threadId": thread, "status": status });
        let answer = match deadline {
            Some(deadline) => {
                self.request_within(slot, "thread/goal/set", params, deadline)
                    .await?
            }
            None => self.request(slot, "thread/goal/set", params).await?,
        };
        Ok(goal_from_codex(&answer["goal"]))
    }

    fn keep_goal(&self, slot: usize, thread: &str, goal: Option<Value>) {
        self.lock().slots[slot].translator.set_goal(thread, goal);
    }

    /// Reads a goal Codex has not reported yet. It reports one only after it
    /// answers the load, and an unknown goal is not an absent one.
    async fn read_unreported_goal(&self, slot: usize, thread: &str) -> Result<(), LiveError> {
        if self.known_goal(slot, thread).is_some() {
            return Ok(());
        }
        let params = json!({ "threadId": thread });
        let answer = match self.request(slot, "thread/goal/get", params).await {
            Err(error) if unsupported(&error) => Ok(json!({ "goal": null })),
            answer => answer,
        };
        // A report that arrived meanwhile is the answer.
        let reported = self.known_goal(slot, thread).is_some();
        match answer {
            _ if reported => Ok(()),
            Err(error) => Err(error),
            Ok(answer) => {
                let goal = goal_from_codex(&answer["goal"]);
                self.translate(slot, |translator| {
                    translator.record_goal(thread, goal, None);
                    translator.publish_goal(thread)
                })
                .await;
                Ok(())
            }
        }
    }

    /// Whether this turn continues the goal for a run a restart cut off. Any
    /// other turn on a restart load means that run never took the goal over.
    pub(super) async fn continues_restart_load(
        &self,
        slot: usize,
        thread: &str,
        input: &Value,
    ) -> Result<bool, LiveError> {
        let load = self.lock().restart_loads.get(thread).cloned();
        let abandoned = load.as_ref().is_some_and(|load| load.ended && load.loaded)
            || (input["restartContinuationOfRunId"].is_null()
                && load.as_ref().map(|load| load.run_id.as_str()) != input["runId"].as_str());
        if abandoned {
            if let Some(load) = load {
                self.end_restart_load(slot, thread, load.serial, false)
                    .await;
                let kept = self
                    .lock()
                    .restart_loads
                    .get(thread)
                    .is_some_and(|now| now.serial == load.serial);
                if kept {
                    return Err(LiveError::Invalid(
                        "Codex did not pause the stopped goal; the new turn was not started."
                            .into(),
                    ));
                }
            }
            return Ok(false);
        }
        // A turn Codex started on load must stop before this one.
        self.read_unreported_goal(slot, thread).await?;
        Ok(true)
    }

    /// Ends a restart load whose run did not take the goal over, so the goal
    /// pauses as it does for a turn no run owns.
    pub(super) async fn end_restart_load(
        &self,
        slot: usize,
        thread: &str,
        serial: u64,
        run_ended: bool,
    ) {
        let owned = || {
            self.lock()
                .restart_loads
                .get(thread)
                .is_some_and(|load| load.serial == serial)
        };
        {
            let mut state = self.lock();
            let Some(load) = state
                .restart_loads
                .get_mut(thread)
                .filter(|load| load.serial == serial)
            else {
                return;
            };
            if !load.loaded {
                // The goal is not yet Ocean's to pause.
                if run_ended {
                    load.ended = true;
                } else {
                    state.restart_loads.remove(thread);
                }
                return;
            }
        }
        self.lock().slots[slot].translator.hold_goal_updates(thread);
        let paused = async {
            self.read_unreported_goal(slot, thread).await?;
            if !owned() {
                return Ok(());
            }
            if self.goal_status(slot, thread).as_deref() == Some("active") {
                let goal = self.set_goal_status(slot, thread, "paused", None).await?;
                self.lock().slots[slot]
                    .translator
                    .record_goal(thread, goal, None);
            }
            if owned() {
                self.lock().restart_loads.remove(thread);
            }
            Ok::<(), LiveError>(())
        }
        .await;
        if paused.is_err() && owned() {
            let mut state = self.lock();
            if let Some(load) = state.restart_loads.get_mut(thread) {
                if run_ended {
                    load.ended = true;
                }
                if !load.ended {
                    state.restart_loads.remove(thread);
                }
            }
        }
        self.translate(slot, |translator| translator.release_goal_updates(thread))
            .await;
    }

    /// A turn that wakes a goal Ocean paused to wait; `None` when an ordinary
    /// `turn/start` follows.
    pub(super) async fn wake_goal_turn(
        &self,
        slot: usize,
        thread: &str,
        input: &Value,
    ) -> Option<Result<(), LiveError>> {
        let projected = &input["providerThread"]["goal"];
        if projected["status"] == "paused"
            && projected["resumeOnWake"] == true
            && self.known_goal(slot, thread).is_none()
        {
            let params = json!({ "threadId": thread });
            match self.request(slot, "thread/goal/get", params).await {
                Ok(answer) => {
                    let goal = goal_from_codex(&answer["goal"]);
                    self.translate(slot, |translator| {
                        translator.record_goal(thread, goal, Some(projected));
                        translator.publish_goal(thread)
                    })
                    .await;
                }
                Err(error) => return Some(Err(error)),
            }
        }
        let woken = self.lock().slots[slot].translator.wake_paused(thread)
            && self.goal_status(slot, thread).as_deref() == Some("paused");
        if woken {
            return Some(
                self.activate_goal(slot, thread, input, TurnSend::Goal)
                    .await,
            );
        }
        None
    }

    pub(super) async fn run_goal_command(
        &self,
        slot: usize,
        thread: &str,
        input: &Value,
        command: GoalCommand,
    ) -> Result<(), LiveError> {
        if let GoalCommand::Set(objective) = &command {
            let length = objective.chars().count();
            if length > MAX_OBJECTIVE_CHARS {
                return Err(LiveError::Invalid(format!(
                    "The goal objective is {length} characters; Codex supports at most {MAX_OBJECTIVE_CHARS}. Shorten it and send /goal again. The current goal was not changed."
                )));
            }
        }
        let result = self.goal_command(slot, thread, input, command).await;
        self.translate(slot, |translator| translator.release_goal_updates(thread))
            .await;
        result
    }

    async fn goal_command(
        &self,
        slot: usize,
        thread: &str,
        input: &Value,
        command: GoalCommand,
    ) -> Result<(), LiveError> {
        self.lock().slots[slot]
            .translator
            .set_thread_record(input["providerThread"].clone());
        let answer = self
            .request(slot, "thread/goal/get", json!({ "threadId": thread }))
            .await?;
        let current = goal_from_codex(&answer["goal"]);
        self.lock().slots[slot]
            .translator
            .record_goal(thread, current.clone(), None);
        let reply = |reply: Option<String>| async move {
            let turn = turn_from(input);
            self.translate(slot, |translator| {
                translator.goal_command_turn(turn, thread, reply.as_deref())
            })
            .await;
            Ok(())
        };
        let none = || Some("No goal is set.".to_string());
        if matches!(command, GoalCommand::Show) {
            let said = current.as_ref().map(|goal| {
                format!(
                    "Goal {}: {}",
                    text(goal, &["status"]).replacen('_', " ", 1),
                    text(goal, &["objective"])
                )
            });
            return reply(said.or_else(none)).await;
        }
        self.lock().slots[slot].translator.take_wake_pause(thread);
        self.lock().restart_loads.remove(thread);
        match command {
            GoalCommand::Clear => {
                let params = json!({ "threadId": thread });
                let answer = self.request(slot, "thread/goal/clear", params).await?;
                self.keep_goal(slot, thread, None);
                return reply((answer["cleared"] != true).then(none).flatten()).await;
            }
            GoalCommand::Pause if current.is_some() => {
                let goal = self.set_goal_status(slot, thread, "paused", None).await?;
                self.keep_goal(slot, thread, goal);
                return reply(None).await;
            }
            GoalCommand::Pause => return reply(none()).await,
            GoalCommand::Resume if current.is_none() => return reply(none()).await,
            _ => {}
        }
        let mut turn = input.clone();
        let send = match &command {
            GoalCommand::Set(objective) => {
                self.lock().slots[slot].translator.hold_goal_updates(thread);
                if current.is_some() {
                    let params = json!({ "threadId": thread });
                    self.request(slot, "thread/goal/clear", params).await?;
                }
                // Paused until our turn starts, so Codex cannot start one first.
                let params = json!({
                    "threadId": thread, "objective": objective, "status": "paused",
                });
                let answer = self.request(slot, "thread/goal/set", params).await?;
                self.keep_goal(slot, thread, goal_from_codex(&answer["goal"]));
                // A bare objective is echoed back, and "start this goal" gets a
                // `create_goal` call that Codex rejects.
                turn["message"]["text"] = json!(format!(
                    "This thread's goal is already set. Do not call create_goal. Start working on it now: {objective}"
                ));
                TurnSend::Goal
            }
            _ => TurnSend::Resume,
        };
        self.activate_goal(slot, thread, &turn, send).await
    }

    /// Starts a turn and then activates its paused goal; Stop cancels that.
    async fn activate_goal(
        &self,
        slot: usize,
        thread: &str,
        input: &Value,
        send: TurnSend,
    ) -> Result<(), LiveError> {
        let woken = {
            let mut state = self.lock();
            let translator = &mut state.slots[slot].translator;
            let woken = translator.take_wake_pause(thread);
            translator.begin_activation(thread);
            woken
        };
        let before = self.known_goal(slot, thread);
        let wake_objective = woken
            .then(|| before.clone().flatten())
            .flatten()
            .map(|goal| text(&goal, &["objective"]).to_string());
        let stopped = || {
            self.lock().slots[slot]
                .translator
                .activation_stopped(thread)
        };
        let activated = async {
            if let Some(title) = input["appThread"]["title"].as_str() {
                self.apply_name(slot, thread, title).await;
            }
            self.send_turn(slot, thread, input, send, false).await?;
            if stopped() {
                return Ok(());
            }
            // A blocked update can land while the first turn starts.
            let after = self.known_goal(slot, thread);
            if after != before
                && after
                    .flatten()
                    .is_some_and(|goal| goal["status"] == "blocked")
            {
                return Ok(());
            }
            let goal = self.set_goal_status(slot, thread, "active", None).await?;
            self.keep_goal(slot, thread, goal);
            if stopped() {
                let goal = self.set_goal_status(slot, thread, "paused", None).await?;
                self.keep_goal(slot, thread, goal);
            }
            Ok::<(), LiveError>(())
        }
        .await;
        let still_waiting = activated.is_err()
            && !stopped()
            && self.known_goal(slot, thread).flatten().is_some_and(|goal| {
                goal["status"] == "paused"
                    && goal["objective"].as_str() == wake_objective.as_deref()
            });
        if still_waiting {
            self.translate(slot, |translator| translator.restore_wake_pause(thread))
                .await;
        }
        self.translate(slot, |translator| translator.end_activation(thread))
            .await;
        activated
    }

    /// Pauses an active goal as Stop begins, and ends a run held for it; true
    /// when the held run was this one.
    pub(super) async fn stop_goal(&self, slot: usize, thread: &str) -> bool {
        self.lock().slots[slot].translator.begin_goal_stop(thread);
        if self.goal_status(slot, thread).as_deref() == Some("active")
            && let Ok(goal) = self
                .set_goal_status(slot, thread, "paused", Some(STOP_PAUSE_DEADLINE))
                .await
        {
            self.keep_goal(slot, thread, goal);
        }
        let _order = self.order.lock().await;
        let events = self.lock().slots[slot].translator.stop_held(thread);
        let held = events.is_some();
        self.send(events.unwrap_or_default()).await;
        held
    }

    /// Gives Codex its grace to continue a held run, then pauses the goal.
    pub(super) async fn goal_grace(&self, slot: usize, serial: u64, thread: String) {
        let app_thread = self.lock().slots[slot].app_thread_id.clone();
        // A continuation would only report that a delegated task is still running.
        let waits = self
            .hooks
            .mcp
            .read(&app_thread)
            .is_some_and(|session| session["hasPendingWake"] == true);
        if !waits {
            tokio::time::sleep(GRACE).await;
        }
        let claimed = {
            let _order = self.order.lock().await;
            self.lock().slots[slot].translator.claim_hold(serial)
        };
        let Some(claimed) = claimed else {
            self.translate(slot, |translator| translator.release_hold(&thread))
                .await;
            return;
        };
        if let Ok(goal) = self
            .set_goal_status(slot, &thread, "paused", Some(PAUSE_DEADLINE))
            .await
        {
            let wake = waits && goal.as_ref().is_some_and(|goal| goal["status"] == "paused");
            self.keep_goal(slot, &thread, goal);
            self.translate(slot, |translator| {
                if wake {
                    translator.restore_wake_pause(&thread)
                } else {
                    translator.publish_goal(&thread)
                }
            })
            .await;
        }
        self.translate(slot, |translator| {
            translator.settle_claimed(claimed, "completed")
        })
        .await;
        let ended = self.lock().slots[slot].translator.take_suggestion_turn();
        if let Some(turn) = ended {
            self.suggest(slot, thread.clone(), turn).await;
        }
        self.lock().slots[slot].translator.end_goal_stop(&thread);
    }

    /// Stops a turn Codex started that no run owns.
    pub(super) async fn stop_orphan(
        &self,
        slot: usize,
        thread: String,
        turn: String,
        stopping: bool,
    ) {
        // After a restart the cut-off run's turn continues the goal.
        let ended = {
            let mut state = self.lock();
            let load = state.restart_loads.get_mut(&thread);
            match load {
                Some(load) if load.ended => {
                    // This turn shows Codex accepted the load.
                    load.loaded = true;
                    Some(Some(load.serial))
                }
                Some(_) if !stopping => Some(None),
                _ => None,
            }
        };
        match ended {
            Some(Some(serial)) => self.end_restart_load(slot, &thread, serial, true).await,
            // The run's turn takes the goal over, so it stays active.
            Some(None) => {}
            None => {
                let _ = self.set_goal_status(slot, &thread, "paused", None).await;
            }
        }
        let params = json!({ "threadId": thread, "turnId": turn });
        let _ = self.request(slot, "turn/interrupt", params).await;
    }

    /// A turn that never ends fails the next start: its prompt would join it.
    pub(super) async fn await_orphan_end(
        &self,
        slot: usize,
        thread: &str,
    ) -> Result<(), LiveError> {
        let deadline = Instant::now() + self.hooks.limits.request;
        while self.lock().slots[slot].translator.orphan_running(thread) {
            if Instant::now() >= deadline {
                return Err(LiveError::Invalid(format!(
                    "Codex did not report the end of the previous turn within {}s; the new turn was not started.",
                    self.hooks.limits.request.as_secs()
                )));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok(())
    }
}
