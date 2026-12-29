//! Which running tools Ocean moves to the background so a waiting steer can be
//! read (`scheduleSteerBackgroundMoves`).

use std::collections::BTreeSet;

use super::ClaudeExactEmitter;

#[derive(Default)]
pub(super) struct Moves {
    /// Unanswered tool calls and the message that made them, in order.
    batches: Vec<(String, String)>,
    backgrounded: BTreeSet<String>,
}

impl Moves {
    pub(super) fn called(&mut self, tool_use_id: &str, message_id: &str) {
        if !self.batches.iter().any(|(id, _)| id == tool_use_id) {
            self.batches
                .push((tool_use_id.to_string(), message_id.to_string()));
        }
    }

    pub(super) fn answered(&mut self, tool_use_id: &str) {
        self.batches.retain(|(id, _)| id != tool_use_id);
    }

    pub(super) fn moved(&mut self, tool_use_id: &str) {
        self.backgrounded.insert(tool_use_id.to_string());
    }

    /// A call later calls of its batch wait for has to finish in front: Claude
    /// would start the next one as soon as it moved.
    fn has_later_call(&self, tool_use_id: &str) -> bool {
        let mut own = None;
        for (id, message) in &self.batches {
            match own {
                Some(own) if own == message => return true,
                _ if id == tool_use_id => own = Some(message),
                _ => {}
            }
        }
        false
    }
}

impl ClaudeExactEmitter {
    pub(crate) fn has_pending_steers(&self) -> bool {
        !self.pending_steers.is_empty()
    }

    /// Running commands and subagents of the turn that could step aside.
    pub(crate) fn movable_tools(&self) -> Vec<String> {
        if !self.in_turn || self.interrupting {
            return Vec::new();
        }
        self.active_tools
            .values()
            .filter(|tool| {
                tool.owner.is_none()
                    && tool.emitted_status == "running"
                    && matches!(tool.tool_name.as_str(), "Bash" | "PowerShell" | "Task")
                    && tool.input["run_in_background"] != true
                    && !self.moves.backgrounded.contains(&tool.tool_use_id)
                    && !self.moves.has_later_call(&tool.tool_use_id)
            })
            .map(|tool| tool.tool_use_id.clone())
            .collect()
    }

    pub(crate) fn tool_moved(&mut self, tool_use_id: &str) {
        self.moves.moved(tool_use_id);
    }
}
