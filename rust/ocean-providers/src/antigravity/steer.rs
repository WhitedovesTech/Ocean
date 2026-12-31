//! Where one reply ends and the answer to a message sent during the turn
//! begins, as Node's `createAntigravityPromptSteerBoundary`. `agy` ends each
//! model reply with `usage_update`, and may finish the reply in flight before it
//! takes the new message.

use crate::acp::steer::{Queued, SteerBoundary, Update};

#[derive(Debug, Default)]
pub struct AntigravitySteerBoundary {
    reply_open: bool,
    /// The first reply after a steer that ends in text answers it.
    answering_steer: bool,
    reply_ends_in_text: bool,
    answered_steer: bool,
    /// `usage_update` precedes the tool calls of its own step, so a reply that
    /// ended in text is complete only once the next step starts without one.
    awaiting_own_tool_call: bool,
}

impl AntigravitySteerBoundary {
    fn resume(&mut self) {
        self.reply_open = true;
        self.answered_steer = false;
    }

    /// Whether a finished reply lets the waiting steers begin.
    fn release(&mut self, has_pending: bool, has_completed: bool) -> bool {
        let release = has_pending && has_completed;
        if release {
            self.answering_steer = true;
        }
        release
    }
}

impl SteerBoundary for AntigravitySteerBoundary {
    fn steer_queued(&mut self, settled: bool, has_pending: bool, has_reply: bool) -> Queued {
        if !self.reply_open && !has_pending && (has_reply || self.answered_steer) {
            self.answering_steer = true;
            return Queued::FinalizePriorReply;
        }
        if self.reply_open || has_pending || !settled {
            return Queued::Defer;
        }
        self.answering_steer = true;
        Queued::Now
    }

    fn update(&mut self, kind: &str, known_tool: bool, pending: bool, completed: bool) -> Update {
        if kind == "usage_update" {
            self.reply_open = false;
            let answered = std::mem::take(&mut self.reply_ends_in_text);
            let previous_complete = self.awaiting_own_tool_call && !answered;
            self.awaiting_own_tool_call = answered;
            if pending {
                return Update::MarkReplyComplete;
            }
            if previous_complete {
                return Update::FinalizeSubstantiveReply;
            }
            if !self.answering_steer || !answered {
                return Update::None;
            }
            self.answering_steer = false;
            self.answered_steer = true;
            return Update::FinalizeReply;
        }
        let tool = matches!(kind, "tool_call" | "tool_call_update");
        let text = kind == "agent_message_chunk";
        let thought = kind == "agent_thought_chunk";
        if !(tool || text || thought || kind == "plan") || (tool && known_tool) {
            return Update::None;
        }
        self.resume();
        if text {
            self.reply_ends_in_text = true;
        }
        if tool {
            self.reply_ends_in_text = false;
        }
        let previous_complete = self.awaiting_own_tool_call && (text || thought);
        self.awaiting_own_tool_call = false;
        if self.release(pending, completed) {
            Update::ReleaseDeferred
        } else if previous_complete {
            Update::FinalizeSubstantiveReply
        } else {
            Update::None
        }
    }

    fn asked(&mut self, known_tool: bool, pending: bool, completed: bool) -> bool {
        if known_tool {
            return false;
        }
        self.resume();
        self.awaiting_own_tool_call = false;
        self.release(pending, completed)
    }
}
