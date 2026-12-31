//! Asking the person behind an MCP client (`McpClientInput`), and the requests
//! Ocean's own tools leave for the thread's adapter to show as approval cards.

use std::{
    collections::{HashMap, HashSet},
    sync::Mutex,
};

use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use super::lock;

/// The newest requests kept for a thread.
const MAX_KEPT: usize = 8;

struct Kept {
    id: String,
    message: String,
    push_hooks: Value,
    /// What an answer is given for.
    state: String,
    /// What the person answered once an adapter showed it.
    approved: Option<bool>,
}

#[derive(Default)]
pub(super) struct Requests {
    kept: Mutex<HashMap<String, Vec<Kept>>>,
    /// Provider instances whose adapter shows these requests itself, so only
    /// the person's answer in the app approves one.
    shown: Mutex<HashSet<String>>,
    /// Questions sent to a client with a session, by session and request id.
    waiting: Mutex<HashMap<(String, String), oneshot::Sender<Value>>>,
}

impl Requests {
    pub(super) fn shows(&self, instance_id: &str) {
        lock(&self.shown).insert(instance_id.to_string());
    }

    /// The request a question with this message is about, if Ocean asked it.
    pub(super) fn find(&self, thread_id: &str, message: &str) -> Option<Value> {
        lock(&self.kept)
            .get(thread_id)?
            .iter()
            .find(|kept| kept.message == message)
            .map(|kept| json!({ "message": kept.message, "pushHooks": kept.push_hooks }))
    }

    /// The person's answer. A request's first answer stands.
    pub(super) fn answer(&self, thread_id: &str, message: &str, approved: bool) {
        for kept in lock(&self.kept).get_mut(thread_id).into_iter().flatten() {
            if kept.message == message && kept.approved.is_none() {
                kept.approved = Some(approved);
            }
        }
    }

    fn record(&self, thread_id: &str, message: &str, push_hooks: &Value, state: &str) -> String {
        let id = uuid::Uuid::new_v4().to_string();
        let mut all = lock(&self.kept);
        let kept = all.entry(thread_id.to_string()).or_default();
        kept.push(Kept {
            id: id.clone(),
            message: message.to_string(),
            push_hooks: push_hooks.clone(),
            state: state.to_string(),
            approved: None,
        });
        let over = kept.len().saturating_sub(MAX_KEPT);
        kept.drain(..over);
        id
    }

    fn take(&self, thread_id: &str, id: &str) -> Option<Kept> {
        let mut all = lock(&self.kept);
        let kept = all.get_mut(thread_id)?;
        let at = kept.iter().position(|kept| kept.id == id)?;
        Some(kept.remove(at))
    }

    /// A client's answer to a question sent over its session.
    pub(super) fn replied(&self, session: &str, id: &str, result: Value) {
        if let Some(waiting) = lock(&self.waiting).remove(&(session.to_string(), id.to_string())) {
            let _ = waiting.send(result);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Approval {
    Accepted,
    Declined,
    /// The client said the person accepted, and Ocean, which showed the
    /// request itself, has no approval from them for it.
    Unconfirmed,
    /// The question is this call's answer, and the client calls again.
    Asked,
    Unavailable,
}

/// How the client of one call can be asked.
pub(crate) enum Client {
    Unable,
    /// A client without a session is asked by a call's answer and calls again.
    Again {
        /// Whether it can put a form to a person.
        elicits: bool,
        responses: Value,
        state: Option<String>,
        asked: Mutex<Option<Value>>,
    },
    /// A client with a session is asked over the call's own reply.
    Session {
        session: String,
        send: mpsc::UnboundedSender<String>,
    },
}

/// Whether a client that says this about itself takes a form. One that names no
/// mode does; one naming only URLs does not.
pub(super) fn elicits(capabilities: &Value) -> bool {
    let elicitation = &capabilities["elicitation"];
    elicitation.is_object()
        && !(elicitation.get("form").is_none() && elicitation.get("url").is_some())
}

/// A request's state goes out with its record's id after it, so the reply ends
/// that record and no other.
fn sent(state: &str) -> (&str, Option<&str>) {
    match state.rsplit_once(" request=") {
        Some((state, id)) if id.len() == 36 && uuid::Uuid::parse_str(id).is_ok() => {
            (state, Some(id))
        }
        _ => (state, None),
    }
}

fn form(message: &str) -> Value {
    json!({
        "mode": "form",
        "message": message,
        "requestedSchema": { "type": "object", "properties": {} },
    })
}

/// The calling thread and where its requests are kept.
pub(super) struct Asker<'a> {
    pub(super) requests: &'a Requests,
    pub(super) thread_id: &'a str,
    pub(super) instance_id: &'a str,
}

impl Asker<'_> {
    fn accepted(&self, id: Option<&str>, state: Option<&str>) -> Approval {
        let request = id.and_then(|id| self.requests.take(self.thread_id, id));
        if !lock(&self.requests.shown).contains(self.instance_id) {
            return Approval::Accepted;
        }
        let approved = request.is_some_and(|request| {
            request.approved == Some(true) && state.is_none_or(|state| request.state == state)
        });
        if approved {
            Approval::Accepted
        } else {
            Approval::Unconfirmed
        }
    }

    fn forget(&self, id: Option<&str>) {
        if let Some(id) = id {
            self.requests.take(self.thread_id, id);
        }
    }

    /// The reply this call brings to `key`, with the state of the request it
    /// answers. Read once, before anything a decline rules out.
    pub(super) fn answered(&self, client: &Client, key: &str) -> Option<(String, Approval)> {
        let Client::Again {
            responses, state, ..
        } = client
        else {
            return None;
        };
        let answer = responses.get(key)?;
        let (state, id) = sent(state.as_deref()?);
        let approval = if answer["action"] == "accept" {
            self.accepted(id, Some(state))
        } else {
            self.forget(id);
            Approval::Declined
        };
        Some((state.to_string(), approval))
    }

    /// Asks the person to approve `message`. `state` names what is being
    /// approved: an answer counts only for the state it was given for.
    pub(super) async fn ask(
        &self,
        client: &Client,
        key: &str,
        state: &str,
        message: &str,
        push_hooks: &Value,
    ) -> Approval {
        let record = || {
            self.requests
                .record(self.thread_id, message, push_hooks, state)
        };
        match client {
            Client::Session { session, send } => {
                let request = uuid::Uuid::new_v4().to_string();
                let (answer, answered) = oneshot::channel();
                lock(&self.requests.waiting).insert((session.clone(), request.clone()), answer);
                let recorded = record();
                // Over a session Node leaves out the mode, which is the default.
                let mut params = form(message);
                if let Some(params) = params.as_object_mut() {
                    params.remove("mode");
                }
                let question = json!({
                    "jsonrpc": "2.0",
                    "id": request,
                    "method": "elicitation/create",
                    "params": params,
                });
                let reply = if send.send(question.to_string()).is_ok() {
                    // A client that goes away gives no answer.
                    tokio::select! {
                        reply = answered => reply.ok(),
                        () = send.closed() => None,
                    }
                } else {
                    None
                };
                lock(&self.requests.waiting).remove(&(session.clone(), request));
                // A request that ends without an answer is not an approval.
                let approval = if reply.is_some_and(|reply| reply["action"] == "accept") {
                    self.accepted(Some(&recorded), None)
                } else {
                    Approval::Declined
                };
                self.forget(Some(&recorded));
                approval
            }
            Client::Again {
                elicits: true,
                responses,
                state: given,
                asked,
            } => {
                let given = given.as_deref().map(sent);
                if let Some(answer) = responses.get(key)
                    && let Some((sent_state, id)) = given
                    && sent_state == state
                {
                    if answer["action"] == "accept" {
                        return self.accepted(id, Some(sent_state));
                    }
                    self.forget(id);
                    return Approval::Declined;
                }
                self.forget(given.and_then(|(_, id)| id));
                let recorded = record();
                *lock(asked) = Some(json!({
                    "inputRequests": {
                        key: { "method": "elicitation/create", "params": form(message) },
                    },
                    "requestState": format!("{state} request={recorded}"),
                }));
                Approval::Asked
            }
            Client::Again { .. } | Client::Unable => Approval::Unavailable,
        }
    }
}
