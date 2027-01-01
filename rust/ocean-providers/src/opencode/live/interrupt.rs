//! Stop, including a run OpenCode dropped without an end event (a full disk
//! does that), and Node's limit on a provider that keeps retrying.

use std::{sync::Arc, time::Duration};

use serde_json::{Value, json};

use super::{OpenCodeSession, map_http_err};
use crate::{ids, live::LiveError};

const INTERRUPT_TIMEOUT: Duration = Duration::from_secs(10);
const ACTIVE_CHECK_TIMEOUT: Duration = Duration::from_secs(5);
const ABORT_TIMEOUT: Duration = Duration::from_secs(2);

impl OpenCodeSession {
    /// Stops the running turn `session_id`. An OpenCode that had nothing to
    /// stop is asked whether the run it started is still there.
    pub(super) async fn stop_turn(&self, session_id: &str) -> Result<(), LiveError> {
        let client = self.server().client.clone();
        let path = format!("/api/session/{}/interrupt", ids::encode(session_id));
        let body = json!({});
        let reply = tokio::time::timeout(
            INTERRUPT_TIMEOUT,
            client.request_json("POST", &path, &[], Some(&body)),
        )
        .await;
        let reply = match reply {
            Ok(Ok(reply)) => reply,
            Ok(Err(error)) => {
                self.release_stop(session_id);
                return Err(map_http_err(error));
            }
            Err(_) => return Err(LiveError::Invalid("OpenCode did not stop in time".into())),
        };
        if reply.is_none_or(|reply| reply["interrupted"] != false) {
            return Ok(());
        }
        // Before the run's start is seen, an idle session may still be about
        // to run the prompt.
        if self.run_started(session_id) {
            let active = tokio::time::timeout(
                ACTIVE_CHECK_TIMEOUT,
                client.request_json("GET", "/api/session/active", &[], None),
            )
            .await;
            match active {
                Ok(Ok(active)) => {
                    if active.is_none_or(|active| active["data"].get(session_id).is_none()) {
                        self.end_turn(session_id, "interrupted", None);
                        return Ok(());
                    }
                }
                Ok(Err(error)) => {
                    self.release_stop(session_id);
                    return Err(map_http_err(error));
                }
                Err(_) => {
                    self.release_stop(session_id);
                    return Err(LiveError::Invalid("OpenCode did not answer in time".into()));
                }
            }
        }
        self.release_stop(session_id);
        Err(LiveError::Invalid(format!(
            "OpenCode session {session_id} had nothing running to stop"
        )))
    }

    fn run_started(&self, session_id: &str) -> bool {
        self.state
            .lock()
            .is_ok_and(|st| st.tree.run_started(session_id))
    }

    /// A Stop that did not reach OpenCode leaves the turn as it was.
    fn release_stop(&self, session_id: &str) {
        if let Ok(mut st) = self.state.lock() {
            st.tree.release_stop(session_id);
        }
    }

    /// Ends the turn of `session_id` when its provider is still retrying at the
    /// budget, as the Codex and Claude adapters do.
    pub(super) fn watch_retry(self: &Arc<Self>, session_id: String, window: u64) {
        let session = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                let Some(session) = session.upgrade() else {
                    return;
                };
                let now = (session.hooks.clock)();
                let Some((deadline, failure)) = session
                    .state
                    .lock()
                    .ok()
                    .and_then(|st| st.tree.retry_window(&session_id, window))
                else {
                    return;
                };
                if let Ok(wait) = u64::try_from(deadline - now)
                    && wait > 0
                {
                    drop(session);
                    tokio::time::sleep(Duration::from_millis(wait)).await;
                    continue;
                }
                session.fail_retrying(&session_id, failure).await;
                return;
            }
        });
    }

    async fn fail_retrying(&self, session_id: &str, mut failure: Value) {
        failure["retryable"] = Value::Null;
        self.end_turn(session_id, "failed", Some(failure));
        let client = self.server().client.clone();
        let path = format!("/api/session/{}/interrupt", ids::encode(session_id));
        let body = json!({});
        let stopped = client.request_json("POST", &path, &[], Some(&body));
        if !matches!(
            tokio::time::timeout(ABORT_TIMEOUT, stopped).await,
            Ok(Ok(_))
        ) {
            eprintln!("could not stop a provider that kept retrying");
        }
    }
}
