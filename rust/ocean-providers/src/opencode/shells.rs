//! Shell commands that outlive the call that started them: their row stays
//! running and listed with the thread until they exit, report or are stopped.
//! Node's `shells`, `emitShell` and `stopShell`.

use serde_json::{Value, json};

use super::{
    sessions::OpenCodeSessionTree,
    translator::{ActiveTurnState, OpenTool, emit_tool},
};

pub(crate) struct BackgroundShell {
    pub id: String,
    pub session_id: String,
    pub command: String,
    tool: OpenTool,
    /// The turn that started it, whose row it is.
    turn: ActiveTurnState,
}

/// The shell a finished tool call left running, if it left one.
pub(crate) fn left_running<'a>(tool: &OpenTool, metadata: Option<&'a Value>) -> Option<&'a str> {
    let metadata = metadata?;
    let ended =
        !metadata["exit"].is_null() || !metadata["signal"].is_null() || metadata["timeout"] == true;
    (tool.name == "shell" && !ended)
        .then(|| metadata["shellID"].as_str())
        .flatten()
}

/// The row of a shell's command, whose native item is the shell itself.
pub(crate) fn shell_row(
    turn: &ActiveTurnState,
    tool: &OpenTool,
    shell_id: &str,
    status: &str,
    exit: Option<i64>,
    now: &str,
) -> Vec<Value> {
    let metadata = json!({ "shellID": shell_id, "exit": exit });
    let mut events = emit_tool(turn, tool, status, None, Some(&metadata), now);
    if let Some(item) = events.get_mut(1) {
        item["turnItem"]["nativeItemRef"]["nativeId"] = json!(shell_id);
    }
    events
}

impl OpenCodeSessionTree {
    /// Keeps the shells a session's turn left running.
    pub(crate) fn keep_shells(&mut self, session_id: &str, now: &str, events: &mut Vec<Value>) {
        let Some(node) = self.nodes.get_mut(session_id) else {
            return;
        };
        if node.turn.started_shells.is_empty() {
            return;
        }
        for (id, tool) in std::mem::take(&mut node.turn.started_shells) {
            let command = tool.input["command"]
                .as_str()
                .unwrap_or("Shell command")
                .to_string();
            self.shells.push(BackgroundShell {
                id,
                session_id: session_id.to_string(),
                command,
                tool,
                turn: node.turn.clone(),
            });
        }
        self.sync_roster_ancestors(session_id, now, events);
    }

    pub(crate) fn shell_command(&self, shell_id: &str) -> Option<String> {
        self.shells
            .iter()
            .find(|shell| shell.id == shell_id)
            .map(|shell| shell.command.clone())
    }

    /// The running shells of the sessions `ids` names.
    pub(crate) fn shells_of<'a>(
        &'a self,
        ids: &'a [String],
    ) -> impl Iterator<Item = &'a BackgroundShell> {
        self.shells
            .iter()
            .filter(|shell| ids.contains(&shell.session_id))
    }

    /// Ends a shell's row, if it is still running.
    pub(crate) fn settle_shell(
        &mut self,
        shell_id: &str,
        status: &str,
        exit: Option<i64>,
        now: &str,
        events: &mut Vec<Value>,
    ) {
        let Some(at) = self.shells.iter().position(|shell| shell.id == shell_id) else {
            return;
        };
        let shell = self.shells.remove(at);
        events.extend(shell_row(
            &shell.turn,
            &shell.tool,
            &shell.id,
            status,
            exit,
            now,
        ));
        self.sync_roster_ancestors(&shell.session_id, now, events);
    }

    /// Settles what `shell.exited`, `shell.deleted` or a report says ended.
    pub(crate) fn on_shell_end(&mut self, event: &Value, now: &str, events: &mut Vec<Value>) {
        let data = &event["data"];
        match event["type"].as_str().unwrap_or_default() {
            kind @ ("shell.exited" | "shell.deleted") => {
                let exit = data["exit"].as_i64();
                let status = if kind == "shell.deleted" || data["status"] == "killed" {
                    "interrupted"
                } else if exit == Some(0) {
                    "completed"
                } else {
                    "failed"
                };
                if let Some(id) = data["id"].as_str() {
                    self.settle_shell(id, status, exit, now, events);
                }
            }
            "session.inbox.enqueued" => {
                let metadata = &data["item"]["payload"]["metadata"];
                if metadata["source"] == "codemode"
                    && let Some(id) = metadata["jobID"].as_str()
                {
                    self.end_script(id, now, events);
                }
                if metadata["source"] == "shell"
                    && let Some(id) = metadata["shellID"].as_str()
                {
                    let status = match metadata["state"].as_str() {
                        Some("error") => "failed",
                        Some("cancelled") => "interrupted",
                        _ => "completed",
                    };
                    self.settle_shell(id, status, None, now, events);
                }
            }
            _ => {}
        }
    }
}
