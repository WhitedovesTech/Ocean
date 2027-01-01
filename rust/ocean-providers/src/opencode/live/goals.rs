//! OpenCode 2's native goals, from 2.2.5: Node's `readGoal`, `updateGoal`,
//! `refreshGoal` and the `/goal` turns. A turn stays open while its goal is
//! active, as OpenCode goes on by itself round after round.

use std::time::Duration;

use serde_json::{Value, json};

use super::{OpenCodeSession, now_iso};
use crate::{
    ids,
    opencode::{extras::decode_native_goal, http::SseStreamEvent},
};

const READ_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) fn supports_goals(version: &str) -> bool {
    let mut parts = version
        .split(['.', '-', '+'])
        .map(|part| part.parse::<u64>().unwrap_or(0));
    let mut next = || parts.next().unwrap_or(0);
    (next(), next(), next()) >= (2, 2, 5)
}

/// What a `/goal` message asks, as Node's `parseGoalCommand`; `set` and
/// `resume` run like any command.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum GoalCommand {
    /// Only reads the goal.
    Show,
    /// Changes the goal without the model taking a turn.
    Control,
    Run,
}

pub(super) fn goal_command(message: &Value) -> Option<GoalCommand> {
    if message["attachments"]
        .as_array()
        .is_some_and(|list| !list.is_empty())
    {
        return None;
    }
    let rest = message["text"].as_str()?.trim().strip_prefix("/goal")?;
    if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
        return None;
    }
    Some(match rest.trim().to_lowercase().as_str() {
        "" | "edit" => GoalCommand::Show,
        "clear" | "pause" => GoalCommand::Control,
        _ => GoalCommand::Run,
    })
}

impl OpenCodeSession {
    /// Asks OpenCode for a session's goal; a change that arrived meanwhile
    /// wins over the answer.
    pub(super) async fn read_goal(&self, session_id: &str) {
        let Some((revision, directory)) = self
            .state
            .lock()
            .ok()
            .map(|st| (st.tree.goal_revision(session_id), st.directory.clone()))
        else {
            return;
        };
        let client = self.server().client.clone();
        let query = [("location[directory]", directory.as_str())];
        let body = json!({ "input": { "sessionID": session_id } });
        let read = tokio::time::timeout(
            READ_TIMEOUT,
            client.request_json("POST", "/api/rpc/opencode.goal/get", &query, Some(&body)),
        )
        .await;
        let goal = match read {
            Ok(Ok(Some(reply))) => decode_native_goal(&reply["output"]).ok(),
            _ => None,
        };
        let now = now_iso(&self.hooks);
        let applied = self.state.lock().ok().map(|mut st| match goal {
            Some(goal) if st.tree.goal_revision(session_id) == revision => {
                st.tree.set_goal(session_id, goal.as_ref(), &now)
            }
            _ => (None, st.tree.goal_read_failed(session_id, revision)),
        });
        self.apply_goal(session_id, applied);
    }

    fn apply_goal(&self, session_id: &str, applied: Option<(Option<Value>, bool)>) {
        let Some((event, release)) = applied else {
            return;
        };
        if let Some(event) = event {
            self.emit_event(event);
        }
        if release {
            self.end_turn(session_id, "succeeded", None);
        }
    }

    /// Reads the goal again behind the events.
    fn refresh_goal(&self, session_id: &str) {
        let Some(session) = self.me.upgrade() else {
            return;
        };
        let session_id = session_id.to_string();
        tokio::spawn(async move { session.read_goal(&session_id).await });
    }

    /// Keeps the end of a turn whose goal is still active, and the goal's own
    /// changes out of the turn's translation.
    pub(super) fn goal_takes(&self, event: &SseStreamEvent) -> bool {
        let SseStreamEvent::Event(payload) = event else {
            return false;
        };
        let Some(session_id) = payload["data"]["sessionID"].as_str() else {
            return false;
        };
        match payload["type"].as_str() {
            Some("rpc.opencode.goal.changed") => {
                match decode_native_goal(&payload["data"]["goal"]) {
                    Ok(goal) => {
                        let now = now_iso(&self.hooks);
                        let applied = self
                            .state
                            .lock()
                            .ok()
                            .map(|mut st| st.tree.set_goal(session_id, goal.as_ref(), &now));
                        self.apply_goal(session_id, applied);
                    }
                    Err(error) => {
                        eprintln!("could not read an OpenCode goal update: {error}");
                        self.refresh_goal(session_id);
                    }
                }
                true
            }
            Some("session.execution.succeeded") => {
                let Some(refresh) = self
                    .state
                    .lock()
                    .ok()
                    .and_then(|mut st| st.tree.hold_for_goal(session_id))
                else {
                    return false;
                };
                // OpenCode can pause a goal without saying so here.
                if refresh {
                    self.refresh_goal(session_id);
                }
                true
            }
            _ => false,
        }
    }

    /// Ends a `/goal` turn the model took no part in, goal or not.
    pub(super) fn end_control_turn(&self, session_id: &str) {
        if let Ok(mut st) = self.state.lock() {
            st.tree.release_goal_hold(session_id);
        }
        self.end_turn(session_id, "succeeded", None);
    }

    /// `pause` and `clear`: OpenCode changes the goal and no turn follows.
    pub(super) async fn control_goal(
        &self,
        session_id: &str,
        argument: &str,
    ) -> Result<(), String> {
        let client = self.server().client.clone();
        let path = format!("/api/session/{}/command", ids::encode(session_id));
        let body = json!({ "name": "goal", "text": argument });
        match client.request_json("POST", &path, &[], Some(&body)).await {
            Ok(_) => {}
            // Pausing or clearing a missing goal is nothing to do, as for Codex.
            Err(error) if error.to_string().contains("No goal is set.") => {}
            Err(error) => return Err(error.to_string()),
        }
        self.end_control_turn(session_id);
        Ok(())
    }
}
