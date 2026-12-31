//! Node's automatic continuation of a root turn that failed because the model
//! was at capacity, or because a proxy rejected an interrupt late: the run
//! goes on in a new native turn with no input.

use std::collections::HashMap;

use serde_json::{Value, json};

use super::{CodexExactEmitter, DRIVER};
use crate::{failure::provider_failure, ids};

#[derive(Default)]
pub(super) struct Continuation {
    /// Tries made for each reason in this run.
    attempts: HashMap<&'static str, u32>,
    /// The failed end, held back until the wait is over.
    held: Option<Value>,
    /// The wait to start, in milliseconds, since the last call.
    wait: Option<u64>,
    /// The held end is being published: the run goes on.
    pub(super) continuing: bool,
    /// The turn whose retry row moves to the next native turn.
    from: Option<String>,
    /// Codex has recorded this turn's prompt.
    pub(super) prompt_recorded: bool,
    /// Text or thought has arrived since the last late-interrupt retry.
    pub(super) answered: bool,
    /// A bare `/compact` is never continued.
    pub(super) compacting: bool,
}

/// The error a proxy gives when an interrupt arrives after the response ended.
fn late_interrupt(message: &str) -> bool {
    serde_json::from_str::<Value>(message).is_ok_and(|said| {
        said["type"] == "error"
            && said["status"] == 400
            && said["error"]["type"] == "invalid_request_error"
            && said["error"]["message"] == "no active upstream websocket for response.interrupt"
    })
}

impl CodexExactEmitter {
    /// Holds a failed `turn/completed` that will be continued, and gives the
    /// running retry row; `None` when the turn ends as it says.
    pub(super) fn hold_for_retry(&mut self, frame: &Value) -> Option<Vec<Value>> {
        let turn = &frame["params"]["turn"];
        if self.continuation.continuing
            || turn["status"] != "failed"
            || self.continuation.compacting
        {
            return None;
        }
        let turn_id = self.native_turn_id.clone();
        let error = &turn["error"];
        let said = self.failures.notified_of(&turn_id);
        let code = match &error["codexErrorInfo"] {
            Value::Null => said.as_ref().and_then(|said| said.1.clone()),
            Value::String(code) => Some(code.clone()),
            Value::Object(object) => object.keys().next().cloned(),
            _ => None,
        };
        let message = error["message"]
            .as_str()
            .map(String::from)
            .or_else(|| said.as_ref().map(|said| said.0.clone()));
        // Only the first retry can rely on a recorded prompt alone.
        let late = code.as_deref() == Some("other")
            && (self.continuation.answered
                || !self.continuation.attempts.contains_key("late")
                    && self.continuation.prompt_recorded)
            && message.as_deref().is_some_and(late_interrupt);
        if code.as_deref() != Some("serverOverloaded") && !late {
            return None;
        }
        let (reason, limit) = if late { ("late", 2) } else { ("capacity", 5) };
        let attempt = self.continuation.attempts.get(reason).copied().unwrap_or(0) + 1;
        if attempt > limit {
            return None;
        }
        self.continuation.attempts.insert(reason, attempt);
        if late {
            self.continuation.answered = false;
        }
        let delay = (2_000u64 << (attempt - 1)).min(30_000);
        let shown = said
            .as_ref()
            .map(|said| said.2.clone())
            .or_else(|| error["message"].as_str().map(String::from));
        let failure = provider_failure(
            shown.as_deref(),
            code.as_deref(),
            "provider_error",
            Some(true),
        );
        let message = message.unwrap_or_else(|| "Selected model is at capacity.".to_string());
        let key = self.failure_key(&turn_id);
        let fallback_id = self
            .scope(&turn_id)
            .map(|scope| {
                ids::turn_item_from_item(
                    DRIVER,
                    &format!("terminal-failure:{}", scope.provider_turn_id),
                )
            })
            .unwrap_or_default();
        let ordinal = self.ordinal_in(&turn_id, &key);
        self.begin_retry(
            &turn_id,
            (message, code, error["codexErrorInfo"].clone(), failure),
            json!({ "attempt": attempt, "maxAttempts": limit, "retryDelayMs": delay }),
            (ordinal, fallback_id),
        );
        let row = self.retry_row(&turn_id, "running");
        self.continuation.held = Some(frame.clone());
        self.continuation.wait = Some(delay);
        Some(row.into_iter().collect())
    }

    /// The wait to start before [`CodexExactEmitter::continue_held`].
    pub(crate) fn take_continuation_wait(&mut self) -> Option<u64> {
        self.continuation.wait.take()
    }

    pub(crate) fn holding_retry(&self) -> bool {
        self.continuation.held.is_some()
    }

    /// Closes the failed provider turn without ending the run; `None` when
    /// nothing is held any more.
    pub(crate) fn continue_held(&mut self) -> Option<Vec<Value>> {
        let frame = self.continuation.held.take()?;
        self.continuation.from = Some(self.native_turn_id.clone());
        self.continuation.continuing = true;
        let events = self.handle_frame(&frame);
        self.continuation.continuing = false;
        Some(events)
    }

    /// Ends the run while it waits, as `status` says.
    pub(crate) fn end_held(&mut self, status: &str) -> Vec<Value> {
        let Some(mut frame) = self.continuation.held.take() else {
            return Vec::new();
        };
        self.continuation.wait = None;
        frame["params"]["turn"]["status"] = json!(status);
        // The run ends now, not when Codex finished the failed turn.
        frame["params"]["turn"]["completedAt"] = Value::Null;
        self.continuation.continuing = true;
        let turn = self.native_turn_id.clone();
        let mut events: Vec<Value> = self.retry_ended(&turn, status, false).into_iter().collect();
        self.continuation.continuing = false;
        events.extend(self.handle_frame(&frame));
        events
    }

    /// Ends the run when the turn that should continue it could not start.
    pub(crate) fn continuation_failed(&mut self) -> Vec<Value> {
        let Some(from) = self.continuation.from.take() else {
            return Vec::new();
        };
        let mut events: Vec<Value> = self.retry_row(&from, "failed").into_iter().collect();
        events.extend(self.terminal(&from, "failed", &json!({})));
        events
    }

    /// The new native turn takes over the retry row of the one it continues.
    pub(super) fn adopt_retry(&mut self) {
        if let Some(from) = self.continuation.from.take() {
            let to = self.native_turn_id.clone();
            self.failures.move_retry(&from, &to);
        }
    }

    /// A turn that is not a continuation starts its counts again.
    pub(super) fn new_run(&mut self) {
        if self.continuation.from.is_none() {
            self.goals.run_turns.clear();
            self.continuation = Continuation {
                compacting: self.continuation.compacting,
                ..Continuation::default()
            };
        }
    }

    /// Whether the turn about to start may be continued if it fails.
    pub(crate) fn set_compacting(&mut self, compacting: bool) {
        self.continuation.compacting = compacting;
    }
}
