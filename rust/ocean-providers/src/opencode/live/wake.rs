//! A turn OpenCode starts by itself once background work reports. Its events
//! are held, a continuation is asked for, and the run that starts plays them.
//! Node's `onWake`, `runWake` and `takeRunningWake`.

use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};

use super::OpenCodeSession;
use crate::{
    live::SessionEvent,
    notification::{Report, Work, notification},
    opencode::http::SseStreamEvent,
};

/// A report that reached the session and no turn has shown yet.
pub(super) struct Reported {
    inbox_id: String,
    /// The shell, subagent or script that reported.
    source_id: String,
    text: String,
    report: Report,
}

#[derive(Default)]
pub(super) struct Wake {
    events: Vec<SseStreamEvent>,
    running: bool,
    /// The user stopped what it reports: it is dropped when it ends.
    stopped: bool,
    /// The report OpenCode queued first: the turn's history begins there.
    first: Option<String>,
}

/// What each root session of this one holds for later.
#[derive(Default)]
pub(super) struct Wakes {
    reports: HashMap<String, Vec<Reported>>,
    held: HashMap<String, Wake>,
    /// Commands and subagents the user stopped, whose reports wake nothing.
    pub(super) stopped: HashSet<String>,
}

impl Wakes {
    pub(super) fn holding(&self) -> bool {
        !self.held.is_empty()
    }

    /// Drops what a session holds, and says whether a wake of it still runs.
    pub(super) fn discard(&mut self, session_id: &str) -> bool {
        self.reports.remove(session_id);
        match self.held.get_mut(session_id) {
            Some(wake) if wake.running => {
                wake.stopped = true;
                true
            }
            _ => {
                self.held.remove(session_id);
                false
            }
        }
    }
}

fn session_of(event: &SseStreamEvent) -> Option<&str> {
    match event {
        SseStreamEvent::Event(payload) => payload["data"]["sessionID"].as_str(),
        SseStreamEvent::UnreadableExecutionEnded { session_id, .. }
        | SseStreamEvent::UnreadableExecutionStarted { session_id } => Some(session_id),
    }
}

fn kind_of(event: &SseStreamEvent) -> &str {
    match event {
        SseStreamEvent::Event(payload) => payload["type"].as_str().unwrap_or_default(),
        SseStreamEvent::UnreadableExecutionEnded { .. } => "session.execution.succeeded",
        SseStreamEvent::UnreadableExecutionStarted { .. } => "session.execution.started",
    }
}

fn outcome(state: Option<&str>) -> &'static str {
    match state {
        Some("completed") => "completed",
        Some("error") => "failed",
        Some("cancelled") => "cancelled",
        _ => "unknown",
    }
}

impl OpenCodeSession {
    /// Takes an event that no turn of ours should see yet.
    pub(super) fn hold(&self, event: &SseStreamEvent) -> bool {
        let Some(session_id) = session_of(event) else {
            return false;
        };
        let kind = kind_of(event);
        let Ok(mut st) = self.state.lock() else {
            return false;
        };
        let st = &mut *st;
        // A subagent's events wait with the root that holds them.
        let root = st.tree.root_of(session_id);
        if let Some(wake) = st.wakes.held.get_mut(&root) {
            wake.events.push(event.clone());
            if session_id == root && kind.starts_with("session.execution.") {
                wake.running = kind == "session.execution.started";
                if wake.stopped && !wake.running {
                    st.wakes.held.remove(&root);
                }
            }
            return true;
        }
        if session_id != root || !st.tree.is_root(session_id) {
            return false;
        }
        if let SseStreamEvent::Event(payload) = event
            && kind == "session.inbox.enqueued"
            && let Some(reported) = read_report(&st.tree, &payload["data"])
        {
            st.wakes.reports.entry(root).or_default().push(reported);
            return false;
        }
        if kind != "session.execution.started" {
            return false;
        }
        let Some(app_thread_id) = st.tree.idle_thread(session_id) else {
            return false;
        };
        let delivered = st.wakes.reports.remove(&root).unwrap_or_default();
        // Every report of what the user stopped: the turn is not wanted.
        let stopped = !delivered.is_empty()
            && delivered
                .iter()
                .all(|r| st.wakes.stopped.contains(&r.source_id));
        for reported in &delivered {
            st.wakes.stopped.remove(&reported.source_id);
        }
        st.wakes.held.insert(
            root.clone(),
            Wake {
                events: vec![event.clone()],
                running: true,
                stopped,
                first: delivered.first().map(|r| r.inbox_id.clone()),
            },
        );
        if stopped {
            let client = self.server().client.clone();
            tokio::spawn(async move {
                let path = format!("/api/session/{}/interrupt", crate::ids::encode(&root));
                let body = json!({});
                if let Err(error) = client.request_json("POST", &path, &[], Some(&body)).await {
                    eprintln!("could not stop a turn OpenCode started: {error}");
                }
            });
            return true;
        }
        let detail: Vec<&str> = delivered.iter().map(|r| r.text.as_str()).collect();
        let reports: Vec<Report> = delivered.iter().map(|r| r.report.clone()).collect();
        let _ = self.events.try_send(SessionEvent::ContinuationRequested {
            thread_id: app_thread_id,
            detail: (!detail.is_empty()).then(|| detail.join("\n\n")),
            notification: notification(&reports),
        });
        true
    }

    /// Moves a turn's start to the first of its own messages to be delivered.
    pub(super) fn note_delivery(&self, event: &SseStreamEvent) {
        let SseStreamEvent::Event(payload) = event else {
            return;
        };
        let (Some("session.inbox.delivered"), Some(session_id), Some(inbox_id)) = (
            payload["type"].as_str(),
            payload["data"]["sessionID"].as_str(),
            payload["data"]["inboxID"].as_str(),
        ) else {
            return;
        };
        let Ok(mut st) = self.state.lock() else {
            return;
        };
        let report = st
            .wakes
            .reports
            .get(session_id)
            .is_some_and(|reports| reports.iter().any(|r| r.inbox_id == inbox_id));
        let ours = report
            || inbox_id.starts_with("msg_ocean_steer_")
            || st.tree.prompt_id(session_id).as_deref() == Some(inbox_id);
        if ours {
            st.tree.start_history_at(session_id, inbox_id);
        }
    }

    /// The row a report gets when it reaches a turn under way.
    pub(super) fn delivered(&self, event: &SseStreamEvent) -> Option<Value> {
        let SseStreamEvent::Event(payload) = event else {
            return None;
        };
        if payload["type"] != "session.inbox.delivered" {
            return None;
        }
        let session_id = payload["data"]["sessionID"].as_str()?;
        let inbox_id = payload["data"]["inboxID"].as_str()?;
        let now = super::now_iso(&self.hooks);
        let mut st = self.state.lock().ok()?;
        let st = &mut *st;
        let reports = st.wakes.reports.get_mut(session_id)?;
        let at = reports.iter().position(|r| r.inbox_id == inbox_id)?;
        let said = notification(std::slice::from_ref(&reports[at].report))?;
        let row = st
            .tree
            .notification_item(session_id, inbox_id, said, &now)?;
        reports.remove(at);
        Some(row)
    }

    /// Plays what a wake of `session_id` held into the turn just started: any
    /// for its own continuation, and one still running for a prompt, which
    /// joins that execution. Says whether there was one.
    pub(super) fn play_wake(&self, session_id: &str, continuation: bool) -> bool {
        let events = self.state.lock().ok().and_then(|mut st| {
            let wanted = st
                .wakes
                .held
                .get(session_id)
                .is_some_and(|wake| !wake.stopped && (continuation || wake.running));
            let wake = wanted.then(|| st.wakes.held.remove(session_id)).flatten()?;
            if let Some(first) = &wake.first {
                st.tree.start_history_at(session_id, first);
            }
            Some(wake.events)
        });
        let Some(events) = events else {
            return false;
        };
        for event in &events {
            self.handle_event(event);
        }
        true
    }
}

/// The background work a synthetic message reports, if it reports any.
fn read_report(
    tree: &crate::opencode::sessions::OpenCodeSessionTree,
    data: &Value,
) -> Option<Reported> {
    let item = &data["item"];
    if item["type"] != "synthetic" {
        return None;
    }
    let payload = &item["payload"];
    let metadata = &payload["metadata"];
    let (work, label) = match metadata["source"].as_str()? {
        "codemode" => (Work::BackgroundTask, Some("Code Mode script".to_string())),
        "shell" => {
            let command = metadata["shellID"]
                .as_str()
                .and_then(|id| tree.shell_command(id));
            (
                Work::Command { exit_code: None },
                command.or_else(|| payload["description"].as_str().map(String::from)),
            )
        }
        "subagent" => {
            let child = metadata["childID"].as_str()?;
            let (title, thread) = tree.subagent_named(child);
            (
                Work::Subagent {
                    child_thread_id: thread,
                },
                title.or_else(|| metadata["description"].as_str().map(String::from)),
            )
        }
        _ => return None,
    };
    Some(Reported {
        inbox_id: data["inboxID"].as_str()?.to_string(),
        source_id: ["shellID", "childID", "jobID"]
            .iter()
            .find_map(|key| metadata[*key].as_str())
            .unwrap_or_default()
            .to_string(),
        text: payload["text"].as_str().unwrap_or_default().to_string(),
        report: Report {
            work,
            label,
            outcome: outcome(metadata["state"].as_str()),
        },
    })
}

impl OpenCodeSession {
    /// Whether this turn continues what OpenCode started by itself.
    pub(super) fn is_continuation(message: &Value) -> bool {
        message["createdBy"] == json!("agent") && message["creationSource"] == json!("provider")
    }
}
