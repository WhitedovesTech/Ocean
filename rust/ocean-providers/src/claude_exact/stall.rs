//! A request nothing answers, or a retry that runs out of time: Node stops such
//! a turn after `PROVIDER_RETRY_BUDGET_MS` and fails it.

use serde_json::{Value, json};

use super::ClaudeExactEmitter;

/// Which silence a watch waits on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stall {
    /// The API retried and then said nothing more.
    Retry,
    /// A request was sent and nothing came back.
    Unanswered,
}

#[derive(Default)]
pub(super) struct Stalls {
    /// Counts every wait that started, so an old timer does nothing.
    waits: u64,
    /// The request still unanswered.
    unanswered: Option<u64>,
    /// Why the turn now stopping failed.
    pub(super) failure: Option<Value>,
}

impl Stalls {
    pub(super) fn start(&mut self) -> u64 {
        self.waits += 1;
        self.waits
    }

    /// Reads from each frame of the turn whether a request is waiting.
    pub(super) fn observe(&mut self, frame: &Value) {
        let root = frame["parent_tool_use_id"].is_null();
        match frame["type"].as_str() {
            Some("stream_event" | "assistant") if root => self.unanswered = None,
            Some("result") => self.unanswered = None,
            Some("system") if frame["subtype"] == "status" && frame["status"] == "requesting" => {
                self.unanswered = Some(self.start());
            }
            Some("command_lifecycle") if frame["state"] == "started" => {
                self.unanswered = Some(self.start());
            }
            _ => {}
        }
    }
}

impl ClaudeExactEmitter {
    /// The wait now running of one kind.
    pub(crate) fn waiting_on(&self, stall: Stall) -> Option<u64> {
        if !self.in_turn || self.interrupting {
            return None;
        }
        match stall {
            Stall::Retry => self.active_retry.as_ref().map(|retry| retry.notice),
            Stall::Unanswered => self.stalls.unanswered,
        }
    }

    /// Notes why the turn fails, if that wait still runs. The host then stops
    /// the turn.
    pub(crate) fn stalled(&mut self, stall: Stall, wait: u64) -> bool {
        if self.waiting_on(stall) != Some(wait) {
            return false;
        }
        self.stalls.failure = match stall {
            Stall::Retry => self.active_retry.as_ref().map(|retry| {
                let mut failure = retry.failure.clone();
                failure["retryable"] = json!(false);
                failure
            }),
            Stall::Unanswered => Some(json!({
                "class": "transport_error",
                "message": "Claude sent nothing for 10 minutes. The API or a gateway in front of it is not responding.",
                "code": "claude_request_unanswered",
                "retryable": false
            })),
        };
        true
    }
}
