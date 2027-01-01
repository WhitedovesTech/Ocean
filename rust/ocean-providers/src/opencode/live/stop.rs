//! A user's Stop also ends what runs behind the turn: background commands,
//! background subagents and a turn OpenCode was about to take up by itself.
//! Node's `stopBackground`.

use std::time::Duration;

use serde_json::json;

use super::{OpenCodeSession, now_iso};
use crate::ids;

const STOP_TIMEOUT: Duration = Duration::from_secs(5);

impl OpenCodeSession {
    pub(super) async fn stop_background(&self, session_id: &str) {
        let (shells, children, directory) = match self.state.lock() {
            Ok(st) => (
                st.tree.shell_ids(session_id),
                st.tree.background_children(session_id),
                st.directory.clone(),
            ),
            Err(_) => return,
        };
        let client = self.server().client.clone();
        for id in shells {
            let path = format!("/api/shell/{}", ids::encode(&id));
            let query = [("location[directory]", directory.as_str())];
            let removed = client.request_json("DELETE", &path, &query, None);
            if !matches!(tokio::time::timeout(STOP_TIMEOUT, removed).await, Ok(Ok(_))) {
                eprintln!("could not stop a background command");
                continue;
            }
            self.settle(|st, now, events| {
                st.wakes.stopped.insert(id.clone());
                st.tree.settle_shell(&id, "interrupted", None, now, events);
            });
        }
        let scripts = match self.state.lock() {
            Ok(st) => st.tree.script_ids(session_id),
            Err(_) => return,
        };
        for id in scripts {
            let path = format!("/api/experimental/job/{}/cancel", ids::encode(&id));
            let body = json!({});
            let cancelled = client.request_json("POST", &path, &[], Some(&body));
            if !matches!(
                tokio::time::timeout(STOP_TIMEOUT, cancelled).await,
                Ok(Ok(_))
            ) {
                eprintln!("could not stop a background script");
                continue;
            }
            self.settle(|st, now, events| {
                st.wakes.stopped.insert(id.clone());
                st.tree.end_script(&id, now, events);
            });
        }
        for (call_key, child) in children {
            if !self.interrupt_session(&child).await {
                continue;
            }
            self.settle(|st, now, events| {
                st.wakes.stopped.insert(child.clone());
                st.tree
                    .settle_subagent_call(&call_key, "interrupted", None, now, events);
            });
        }
        let running = match self.state.lock() {
            Ok(mut st) => st.wakes.discard(session_id),
            Err(_) => return,
        };
        if running {
            self.interrupt_session(session_id).await;
        }
    }

    async fn interrupt_session(&self, session_id: &str) -> bool {
        let client = self.server().client.clone();
        let path = format!("/api/session/{}/interrupt", ids::encode(session_id));
        let body = json!({});
        let interrupted = client.request_json("POST", &path, &[], Some(&body));
        matches!(
            tokio::time::timeout(STOP_TIMEOUT, interrupted).await,
            Ok(Ok(_))
        )
    }

    fn settle(
        &self,
        change: impl FnOnce(&mut super::SessionState, &str, &mut Vec<serde_json::Value>),
    ) {
        let now = now_iso(&self.hooks);
        let mut events = Vec::new();
        if let Ok(mut st) = self.state.lock() {
            change(&mut st, &now, &mut events);
        }
        self.emit_all(events);
    }
}
