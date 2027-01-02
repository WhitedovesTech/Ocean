//! `agy` never completes a subagent's `client_view_file` call, then fails every
//! open call with the next unrelated step error. A read Ocean served is
//! reported completed instead. Node's `makeAntigravityReadRepair`.

use serde_json::{Value, json};

struct Read {
    call: String,
    path: String,
    session: String,
    served: Option<bool>,
}

#[derive(Default)]
pub(super) struct ReadRepair {
    /// Reads not yet settled, oldest first.
    open: Vec<Read>,
    /// The agent runs a client tool in a background task, so its request can
    /// come before the call is announced.
    early: Vec<(String, bool)>,
}

fn read_path(update: &Value) -> Option<&str> {
    let title = update["title"].as_str()?;
    if !["Running client_view_file", "Run client_view_file?"].contains(&title) {
        return None;
    }
    let located = &update["locations"][0]["path"];
    let target = if located.is_null() {
        &update["rawInput"]["absolute_path"]
    } else {
        located
    };
    target.as_str().filter(|path| !path.is_empty())
}

impl ReadRepair {
    /// Earlier prompts' rows are settled, and their unanswered reads must not
    /// take credit.
    pub(super) fn reset(&mut self) {
        self.open.clear();
        self.early.clear();
    }

    /// Each `fs/read_text_file` request answers the oldest open read of its
    /// path. Gives the call a served read completes, as `(session, call)`.
    pub(super) fn attempted(&mut self, path: &str, served: bool) -> Option<(String, String)> {
        let waiting = self
            .open
            .iter_mut()
            .find(|read| read.path == path && read.served.is_none());
        let Some(read) = waiting else {
            self.early.push((path.to_string(), served));
            return None;
        };
        read.served = Some(served);
        served.then(|| (read.session.clone(), read.call.clone()))
    }

    /// The `session/update` parameters as they should read, when they differ.
    pub(super) fn repair(&mut self, params: &Value) -> Option<Value> {
        let update = &params["update"];
        if !matches!(
            update["sessionUpdate"].as_str(),
            Some("tool_call" | "tool_call_update")
        ) {
            return None;
        }
        let call = update["toolCallId"].as_str()?;
        let mut at = self.open.iter().position(|read| read.call == call);
        if at.is_none()
            && let Some(path) = read_path(update)
        {
            let early = self.early.iter().position(|(early, _)| early == path);
            let served = early.map(|at| self.early.remove(at).1);
            at = Some(self.open.len());
            self.open.push(Read {
                call: call.to_string(),
                path: path.to_string(),
                session: params["sessionId"].as_str().unwrap_or_default().to_string(),
                served,
            });
        }
        let served = at.is_some_and(|at| self.open[at].served == Some(true));
        let completed = || {
            let mut repaired = params.clone();
            repaired["update"]["status"] = json!("completed");
            repaired
        };
        match update["status"].as_str() {
            Some("pending" | "in_progress") => served.then(completed),
            Some(status @ ("completed" | "failed")) => {
                if let Some(at) = at {
                    self.open.remove(at);
                }
                (status == "failed" && served).then(|| {
                    let mut repaired = completed();
                    if let Some(update) = repaired["update"].as_object_mut() {
                        update.remove("rawOutput");
                    }
                    repaired
                })
            }
            _ => None,
        }
    }
}
