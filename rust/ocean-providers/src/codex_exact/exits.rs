//! Commands still running when their turn completed. Codex may never report
//! the end of one whose process is gone, so it is asked which are left:
//! Node's `settleExitedCommandItems`.

use std::collections::HashSet;

use serde_json::{Value, json};

use super::{CodexExactEmitter, DRIVER, TS, ids};

/// What one completed turn left running.
pub(crate) struct ExitCheck {
    pub native_thread_id: String,
    /// `(item, command, startedAt, ordinal)`.
    commands: Vec<(String, String, String, u64)>,
    run_id: String,
    root_node_id: String,
    provider_thread_id: String,
    provider_turn_id: String,
}

impl CodexExactEmitter {
    pub(super) fn outlive_turn(
        &mut self,
        native_thread_id: &str,
        commands: Vec<(String, String, String, u64)>,
    ) {
        if commands.is_empty() {
            return;
        }
        self.late_commands
            .extend(commands.iter().map(|(id, ..)| id.clone()));
        let check = ExitCheck {
            native_thread_id: native_thread_id.to_string(),
            commands,
            run_id: self.current_run_id(),
            root_node_id: self.current_root_node_id(),
            provider_thread_id: self.provider_thread_id.clone(),
            provider_turn_id: self.turn_id.clone(),
        };
        self.exit_checks.push(check);
    }

    pub(crate) fn take_exit_checks(&mut self) -> Vec<ExitCheck> {
        std::mem::take(&mut self.exit_checks)
    }

    /// Cancels the rows of the commands that are not among the `live`
    /// processes. A later completion of one still counts.
    pub(crate) fn settle_exited(
        &mut self,
        check: &ExitCheck,
        live: &HashSet<String>,
    ) -> Vec<Value> {
        // A command whose process Codex never named may own any unclaimed one.
        let claimed: HashSet<&String> = self
            .late_commands
            .iter()
            .filter_map(|id| self.command_processes.get(id))
            .collect();
        let unclaimed_live = live.iter().any(|process| !claimed.contains(process));
        let mut out = Vec::new();
        for (item_id, command, started_at, ordinal) in &check.commands {
            if !self.late_commands.contains(item_id) {
                continue;
            }
            let running = self
                .command_processes
                .get(item_id)
                .map_or(unclaimed_live, |process| live.contains(process));
            if running {
                continue;
            }
            let node_id = ids::node_from_item(DRIVER, item_id);
            let item_ref = json!({ "driver": DRIVER, "nativeId": item_id, "strength": "strong" });
            out.push(json!({
                "type": "node.updated",
                "driver": DRIVER,
                "node": {
                    "id": node_id,
                    "threadId": self.app_thread_id,
                    "runId": check.run_id,
                    "parentNodeId": check.root_node_id,
                    "rootNodeId": check.root_node_id,
                    "kind": "tool_call",
                    "status": "cancelled",
                    "countsForRun": false,
                    "providerThreadId": check.provider_thread_id,
                    "providerTurnId": check.provider_turn_id,
                    "nativeItemRef": item_ref,
                    "runtimeRequestId": null,
                    "checkpointScopeId": null,
                    "startedAt": started_at,
                    "completedAt": TS,
                }
            }));
            out.push(json!({
                "type": "turn_item.updated",
                "driver": DRIVER,
                "turnItem": {
                    "id": ids::turn_item_from_item(DRIVER, item_id),
                    "threadId": self.app_thread_id,
                    "runId": check.run_id,
                    "nodeId": node_id,
                    "providerThreadId": check.provider_thread_id,
                    "providerTurnId": check.provider_turn_id,
                    "nativeItemRef": item_ref,
                    "parentItemId": null,
                    "ordinal": ordinal,
                    "status": "cancelled",
                    "title": null,
                    "startedAt": started_at,
                    "completedAt": TS,
                    "updatedAt": TS,
                    "type": "command_execution",
                    "input": command,
                }
            }));
        }
        out
    }
}
