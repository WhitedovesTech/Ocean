//! Follows the event stream, and comes back when it is lost: the server is
//! borrowed again (a dead one is replaced), then what OpenCode did meanwhile is
//! read and put through the same translation as live events. Node's `follow`,
//! `reconnect` and `reconcile`.

use std::{collections::HashSet, sync::Arc, sync::atomic::Ordering, time::Duration};

use serde_json::{Map, Value, json};
use tokio::sync::watch;

use super::{OpenCodeSession, now_iso};
use crate::{
    ids,
    opencode::{
        http::{OpenCodeEventStream, OpenCodeHttpClient, OpenCodeHttpError, SseStreamEvent},
        server::{OpenCodeServer, ServerLease},
    },
};

const RECONNECT_ATTEMPTS: usize = 5;
const RECONNECT_DELAY: Duration = Duration::from_secs(2);
const RECONNECT_DELAY_MAX: Duration = Duration::from_secs(30);
const RECONCILE_TIMEOUT: Duration = Duration::from_secs(15);
const LOST: &str = "The OpenCode event stream was lost and could not reconnect.";
const FAILED_UNSEEN: &str = "OpenCode ended the turn with an error while Ocean was reconnecting.";

/// A turn that was running when the stream was lost.
pub(crate) struct Running {
    pub session_id: String,
    pub start: Option<Start>,
}

/// Where a turn began in history: what is older is not its own.
pub(crate) enum Start {
    /// The prompt it was sent with.
    Prompt(String),
    /// The newest message before a command, which takes no id.
    After(Option<String>),
}

enum Ended {
    Missing,
    Unseen,
    Outcome(String),
}

impl OpenCodeSession {
    pub(super) async fn sse_loop(self: Arc<Self>, mut stop: watch::Receiver<bool>) {
        tokio::select! {
            () = self.follow() => {}
            _ = stop.wait_for(|stopped| *stopped) => {}
        }
    }

    async fn follow(&self) {
        let mut delay = Duration::from_millis(200);
        let mut stream = loop {
            match self.server().client.open_event_stream().await {
                Ok(stream) => break stream,
                Err(_) => tokio::time::sleep(delay).await,
            }
            delay = (delay * 2).min(Duration::from_secs(5));
        };
        loop {
            while let Ok(Some(event)) = stream.next_event().await {
                self.handle_event(&event);
            }
            if self.ended_flag.load(Ordering::Relaxed) {
                return;
            }
            self.show_phase(Some("connecting"));
            let Some(next) = self.reconnect().await else {
                self.show_phase(None);
                self.settle_on_failure(LOST);
                return;
            };
            stream = next;
            self.show_phase(None);
        }
    }

    fn show_phase(&self, phase: Option<&str>) {
        let now = now_iso(&self.hooks);
        let event = self.state.lock().ok().map(|mut st| {
            st.tree.startup_phase = phase.map(String::from);
            let status = if !st.tree.pending_requests.is_empty() {
                "waiting"
            } else if st.tree.has_active_turn() {
                "running"
            } else {
                "ready"
            };
            json!({
                "type": "provider_session.updated",
                "driver": super::DRIVER,
                "providerSession": st.tree.make_session(status, phase, &now),
            })
        });
        self.emit_all(event.into_iter().collect());
    }

    async fn reconnect(&self) -> Option<OpenCodeEventStream> {
        for attempt in 0..RECONNECT_ATTEMPTS {
            if attempt > 0 {
                tokio::time::sleep(RECONNECT_DELAY).await;
            }
            let Ok(lease) = self.shared.borrow().await else {
                continue;
            };
            let Some(stream) = open_while_alive(&lease.server).await else {
                lease.release().await;
                continue;
            };
            let previous = self.replace_lease(lease);
            previous.release().await;
            self.forget_ocean_mcp().await;
            match tokio::time::timeout(RECONCILE_TIMEOUT, self.reconcile()).await {
                Ok(Ok(())) => return Some(stream),
                _ => continue,
            }
        }
        None
    }

    /// Settles or resumes every turn from what OpenCode holds, and shows the
    /// requests it asked while nobody listened.
    async fn reconcile(&self) -> Result<(), OpenCodeHttpError> {
        let (running, asked) = match self.state.lock() {
            Ok(mut st) => {
                // What a held wake missed cannot be read back.
                st.wakes = Default::default();
                (
                    st.tree.running_turns(),
                    !st.tree.pending_requests.is_empty(),
                )
            }
            Err(_) => return Ok(()),
        };
        if running.is_empty() && !asked {
            return Ok(());
        }
        let goals = self.state.lock().map_or_else(
            |_| Vec::new(),
            |mut st| {
                let supported = st.tree.native_goals;
                let roots = st.tree.forget_goals();
                if supported { roots } else { Vec::new() }
            },
        );
        for session_id in goals {
            self.read_goal(&session_id).await;
        }
        self.recover_jobs().await;
        let client = self.server().client.clone();
        let active = data(
            client
                .request_json("GET", "/api/session/active", &[], None)
                .await?,
        )
        .as_object()
        .cloned()
        .unwrap_or_default();
        for turn in &running {
            let ended = self.backfill(&client, turn).await?;
            if matches!(ended, Ended::Missing) {
                self.end_turn(&turn.session_id, "interrupted", None);
                continue;
            }
            if active.contains_key(&turn.session_id) {
                continue;
            }
            match ended {
                Ended::Outcome(outcome) if outcome == "succeeded" => {
                    self.end_turn(&turn.session_id, "succeeded", None);
                }
                Ended::Outcome(outcome) if outcome == "failed" => self.end_turn(
                    &turn.session_id,
                    "failed",
                    Some(json!({ "class": "provider_error", "message": FAILED_UNSEEN })),
                ),
                _ => self.end_turn(&turn.session_id, "interrupted", None),
            }
        }
        self.recover_requests(&client, &active).await
    }

    pub(super) fn end_turn(&self, session_id: &str, outcome: &str, failure: Option<Value>) {
        let mut body = json!({ "sessionID": session_id });
        if let Some(failure) = failure {
            body["failure"] = failure;
        }
        self.replay(&format!("session.execution.{outcome}"), body);
    }

    /// Ends every running turn as failed: the server is out of reach for good.
    pub(super) fn fail_turns(&self, message: &str) {
        let running = self
            .state
            .lock()
            .map(|st| st.tree.running_turns())
            .unwrap_or_default();
        for turn in running {
            self.end_turn(
                &turn.session_id,
                "failed",
                Some(json!({ "class": "transport_error", "message": message })),
            );
        }
    }

    fn replay(&self, event_type: &str, body: Value) {
        self.handle_event(&SseStreamEvent::Event(
            json!({ "type": event_type, "data": body }),
        ));
    }

    /// Replays the messages of `turn` and says how OpenCode ended it, if it did.
    async fn backfill(
        &self,
        client: &OpenCodeHttpClient,
        turn: &Running,
    ) -> Result<Ended, OpenCodeHttpError> {
        let (start, inclusive) = match &turn.start {
            Some(Start::Prompt(id)) => (Some(id.as_str()), true),
            Some(Start::After(id)) => (id.as_deref(), false),
            None => return Ok(Ended::Unseen),
        };
        let path = format!("/api/session/{}/message", ids::encode(&turn.session_id));
        let mut read: Vec<Value> = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let mut query = vec![("limit", "50")];
            match &cursor {
                Some(cursor) => query.push(("cursor", cursor.as_str())),
                None => query.push(("order", "desc")),
            }
            let page = match client.request_json("GET", &path, &query, None).await {
                Ok(page) => page.unwrap_or(Value::Null),
                Err(OpenCodeHttpError::Status { status: 404, .. }) => return Ok(Ended::Missing),
                Err(error) => return Err(error),
            };
            let mut found = false;
            for message in page["data"].as_array().into_iter().flatten() {
                found = start.is_some_and(|start| message["id"] == start);
                if !found || inclusive {
                    read.push(message.clone());
                }
                if found {
                    break;
                }
            }
            cursor = page["cursor"]["next"].as_str().map(String::from);
            if found {
                break;
            }
            // Without the start in history, all that was read is older; a
            // command in an empty session owns all of it.
            if cursor.is_none() {
                if start.is_some() {
                    return Ok(Ended::Unseen);
                }
                break;
            }
        }
        for message in read.iter().rev() {
            if message["type"] == "assistant" {
                self.replay_assistant(&turn.session_id, message);
            }
        }
        Ok(read
            .iter()
            .find(|message| message["type"] == "idle")
            .and_then(|idle| idle["outcome"].as_str())
            .map_or(Ended::Unseen, |outcome| Ended::Outcome(outcome.into())))
    }

    fn replay_assistant(&self, session_id: &str, message: &Value) {
        let parts = message["content"].as_array().cloned().unwrap_or_default();
        let message_id = message["id"].as_str().unwrap_or_default();
        let streamed = !message["time"]["streamed"].is_null();
        let (mut texts, mut reasonings) = (0u64, 0u64);
        for (index, part) in parts.iter().enumerate() {
            let kind = part["type"].as_str().unwrap_or_default();
            match kind {
                "text" | "reasoning" => {
                    let counter = if kind == "text" {
                        &mut texts
                    } else {
                        &mut reasonings
                    };
                    let ordinal = *counter;
                    *counter += 1;
                    // A block's text is saved when it ends, so the last one of a
                    // response still streaming keeps what already arrived.
                    let open = !streamed && index + 1 == parts.len();
                    if open {
                        continue;
                    }
                    self.replay(
                        &format!("session.{kind}.ended"),
                        json!({
                            "sessionID": session_id,
                            "assistantMessageID": message_id,
                            "ordinal": ordinal,
                            "text": part["text"],
                        }),
                    );
                }
                "tool" => self.replay_tool(session_id, part),
                _ => {}
            }
        }
    }

    fn replay_tool(&self, session_id: &str, part: &Value) {
        let id = &part["id"];
        let known = self.state.lock().is_ok_and(|st| {
            st.tree
                .has_open_tool(session_id, id.as_str().unwrap_or_default())
        });
        let state = &part["state"];
        let body = |extra: Value| {
            let mut body = Map::from_iter([
                ("sessionID".to_string(), json!(session_id)),
                ("id".to_string(), id.clone()),
            ]);
            body.extend(extra.as_object().cloned().unwrap_or_default());
            Value::Object(body)
        };
        if !known {
            self.replay(
                "session.tool.input.started",
                body(json!({ "name": part["name"] })),
            );
            if state["input"].is_object() {
                self.replay(
                    "session.tool.called",
                    body(json!({ "input": state["input"] })),
                );
            }
        }
        match state["status"].as_str() {
            Some("completed") => self.replay(
                "session.tool.success",
                body(json!({ "content": state["content"], "metadata": state["metadata"] })),
            ),
            Some("error") => self.replay(
                "session.tool.failed",
                body(json!({ "error": state["error"], "metadata": state["metadata"] })),
            ),
            _ => {}
        }
    }

    async fn recover_requests(
        &self,
        client: &OpenCodeHttpClient,
        active: &Map<String, Value>,
    ) -> Result<(), OpenCodeHttpError> {
        let owned: Vec<String> = match self.state.lock() {
            Ok(st) => active
                .keys()
                .filter(|id| st.tree.nodes.contains_key(*id))
                .cloned()
                .collect(),
            Err(_) => return Ok(()),
        };
        let mut listed = HashSet::new();
        for session_id in owned {
            let base = format!("/api/session/{}", ids::encode(&session_id));
            for (route, asked) in [("permission", "permission.asked"), ("form", "form.created")] {
                let found = data(
                    client
                        .request_json("GET", &format!("{base}/{route}"), &[], None)
                        .await?,
                );
                for request in found.as_array().into_iter().flatten() {
                    let Some(native_id) = request["id"].as_str() else {
                        continue;
                    };
                    listed.insert(native_id.to_string());
                    let shown = self.state.lock().is_ok_and(|st| {
                        st.tree.known_answering_requests.contains(native_id)
                            || st
                                .tree
                                .pending_requests
                                .values()
                                .any(|pending| pending.native_id == native_id)
                    });
                    if shown {
                        continue;
                    }
                    let mut request = request.clone();
                    request["sessionID"] = json!(session_id);
                    self.replay(
                        asked,
                        if route == "form" {
                            json!({ "form": request })
                        } else {
                            request
                        },
                    );
                }
            }
        }
        // What OpenCode no longer asks was settled while nobody listened.
        let stale: Vec<String> = match self.state.lock() {
            Ok(st) => st
                .tree
                .pending_requests
                .values()
                .filter(|pending| !listed.contains(&pending.native_id))
                .map(|pending| pending.native_id.clone())
                .collect(),
            Err(_) => return Ok(()),
        };
        for native_id in stale {
            self.replay("form.cancelled", json!({ "id": native_id }));
        }
        Ok(())
    }

    fn replace_lease(&self, lease: ServerLease) -> Arc<ServerLease> {
        let lease = Arc::new(lease);
        match self.lease.lock() {
            Ok(mut held) => std::mem::replace(&mut *held, lease),
            Err(poisoned) => std::mem::replace(&mut *poisoned.into_inner(), lease),
        }
    }
}

/// Opens the event stream, waiting on a server of ours for as long as it runs:
/// its exit, not a count of tries, says it is gone.
async fn open_while_alive(server: &OpenCodeServer) -> Option<OpenCodeEventStream> {
    let mut delay = RECONNECT_DELAY;
    loop {
        if let Ok(stream) = server.client.open_event_stream().await {
            return Some(stream);
        }
        if server.external || server.exited() {
            return None;
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(RECONNECT_DELAY_MAX);
    }
}

fn data(body: Option<Value>) -> Value {
    body.map(|mut body| body["data"].take()).unwrap_or_default()
}
