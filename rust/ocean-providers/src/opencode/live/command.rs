//! A slash command. `session.command` replies only when its whole turn has
//! ended, so the turn belongs to the events once OpenCode starts it; one that
//! never starts it is settled by the reply. Node's command path in `submit`.

use std::{pin::pin, time::Duration};

use serde_json::{Value, json};

use super::{OpenCodeSession, history::COMMAND_CURSOR, map_http_err};
use crate::{ids, live::LiveError, opencode::sessions::CommandTurn};

const ACTIVE_CHECK_TIMEOUT: Duration = Duration::from_secs(5);
const UNCONFIRMED: &str = "Ocean couldn't confirm how the OpenCode command ended.";

impl OpenCodeSession {
    pub(super) async fn run_command(
        &self,
        session_id: &str,
        name: &str,
        text: &str,
        control: bool,
    ) -> Result<(), LiveError> {
        // The command takes no id of ours; what OpenCode holds now is older.
        let page = self.newest_page(session_id).await.map_err(map_http_err)?;
        let before = page["data"][0]["id"].as_str().map(String::from);
        // Where a rewind finds the command again: history from here on.
        let previous = page["cursor"]["previous"].as_str();
        let boundary = (previous.is_some() || before.is_none())
            .then(|| format!("{COMMAND_CURSOR}{}", previous.unwrap_or_default()));
        let Some(interrupted) = self
            .state
            .lock()
            .ok()
            .and_then(|mut st| st.tree.begin_command(session_id, before.clone(), boundary))
        else {
            return Ok(());
        };
        if interrupted {
            self.end_turn(session_id, "interrupted", None);
            return Ok(());
        }
        if control {
            return self.control_goal(session_id, text).await.map_err(|error| {
                if let Ok(mut st) = self.state.lock() {
                    st.tree.abandon_turn(session_id);
                }
                LiveError::Invalid(error)
            });
        }
        let client = self.server().client.clone().without_request_timeout();
        let path = format!("/api/session/{}/command", ids::encode(session_id));
        let body = json!({ "name": name, "text": text });
        let mut reply =
            tokio::spawn(async move { client.request_json("POST", &path, &[], Some(&body)).await });
        loop {
            let mut started = pin!(self.execution_started.notified());
            started.as_mut().enable();
            if self.command_turn(session_id) == CommandTurn::Started {
                return Ok(());
            }
            tokio::select! {
                replied = &mut reply => {
                    let replied = replied.map_err(|error| LiveError::Invalid(error.to_string()))?;
                    if let Err(error) = replied {
                        if let Ok(mut st) = self.state.lock() {
                            st.tree.abandon_turn(session_id);
                        }
                        return Err(map_http_err(error));
                    }
                    break;
                }
                () = started => {}
            }
        }
        self.settle_quiet_command(session_id, before.as_deref())
            .await;
        Ok(())
    }

    /// Ends the turn of a command that answered without calling the model: no
    /// event ever will.
    async fn settle_quiet_command(&self, session_id: &str, before: Option<&str>) {
        if self.command_turn(session_id) != CommandTurn::Idle {
            return;
        }
        let client = self.server().client.clone();
        let active = tokio::time::timeout(
            ACTIVE_CHECK_TIMEOUT,
            client.request_json("GET", "/api/session/active", &[], None),
        )
        .await;
        let Ok(Ok(active)) = active else {
            self.fail_command(session_id);
            return;
        };
        if active.is_some_and(|body| body["data"].get(session_id).is_some()) {
            return;
        }
        // One that already ran left history; its events may still be on the way.
        let newest = tokio::time::timeout(ACTIVE_CHECK_TIMEOUT, self.newest_page(session_id));
        let Ok(Ok(newest)) = newest.await else {
            self.fail_command(session_id);
            return;
        };
        let message = &newest["data"][0];
        let ran = message["id"].as_str() != before
            && matches!(
                message["type"].as_str(),
                Some("user" | "assistant" | "idle")
            );
        if !ran && self.command_turn(session_id) == CommandTurn::Idle {
            // The translation says interrupted for a turn the user stopped.
            self.end_turn(session_id, "succeeded", None);
        }
    }

    fn fail_command(&self, session_id: &str) {
        if self.command_turn(session_id) == CommandTurn::Idle {
            self.end_turn(
                session_id,
                "failed",
                Some(json!({ "class": "provider_error", "message": UNCONFIRMED })),
            );
        }
    }

    fn command_turn(&self, session_id: &str) -> CommandTurn {
        self.state
            .lock()
            .map(|st| st.tree.command_turn(session_id))
            .unwrap_or(CommandTurn::Ended)
    }

    /// The newest message, with the cursor to what comes after it.
    async fn newest_page(
        &self,
        session_id: &str,
    ) -> Result<Value, crate::opencode::http::OpenCodeHttpError> {
        let path = format!("/api/session/{}/message", ids::encode(session_id));
        let page = self
            .server()
            .client
            .request_json("GET", &path, &[("limit", "1"), ("order", "desc")], None)
            .await?;
        Ok(page.unwrap_or_default())
    }
}
