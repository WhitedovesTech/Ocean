//! The running server behind [`Host`], and the loop that drives the sync.

use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use tokio::sync::broadcast::error::RecvError;

use super::{Failed, Host, PullRequests, sync::Scope, watch::Trigger};
use crate::{
    chat::Chat,
    linked_threads,
    pr_github::{Failure, Reason},
    pr_projects, pr_service,
    state::AppState,
    writer::WriterError,
};

/// The pause between one sweep's end and the next one's start.
const SWEEP: Duration = Duration::from_secs(60);
const WATCH_SWEEP: Duration = Duration::from_secs(120);
/// The longest the sync's first sweep waits for the first read of the watches.
const FIRST_WATCHES: Duration = Duration::from_secs(10);

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as i64)
}

fn failed((error, failure): (Value, Option<Failure>)) -> Failed {
    let needs = |error: &Value| {
        error["requirement"]
            .as_str()
            .unwrap_or("This host has no working credentials.")
            .to_string()
    };
    match failure {
        Some(failure) => match failure.reason {
            Reason::NotFound => Failed::NotFound,
            Reason::MissingTool | Reason::Unauthenticated => {
                Failed::Unavailable(pr_service::provider_detail(&failure).to_string())
            }
            Reason::RateLimited => Failed::RateLimited {
                retry_at: failure.retry_at,
            },
            Reason::Failed => Failed::Transport,
            Reason::Forbidden => Failed::Other,
        },
        None if error["_tag"] == "PullRequestUnavailableError" => {
            Failed::Unavailable(needs(&error))
        }
        None if error["reason"] == "not-found" => Failed::NotFound,
        None => Failed::Other,
    }
}

pub struct ServerHost {
    state: Weak<AppState>,
    chat: Chat,
}

impl ServerHost {
    fn state(&self) -> Result<Arc<AppState>, Failed> {
        self.state.upgrade().ok_or(Failed::Other)
    }
}

impl Host for ServerHost {
    fn summary(&self, reference: &Value) -> Result<Value, Failed> {
        let state = self.state()?;
        pr_service::synced_summary(&state, reference).map_err(failed)
    }

    fn stack(&self, reference: &Value) -> Result<Value, Failed> {
        let state = self.state()?;
        pr_service::synced_stack(&state, reference).map_err(failed)
    }

    fn invalidate(&self, reference: &Value) {
        pr_service::forget(Some(reference));
    }

    fn refresh_views(&self, reference: &Value) {
        pr_service::forget(Some(reference));
        if let Ok(state) = self.state()
            && let Ok(project) = pr_projects::require(&state, reference)
        {
            let scope = linked_threads::refresh_scope(&project, &reference["number"]);
            linked_threads::emit_refresh(Some(scope), Some("mutation"));
        }
    }

    fn detail(&self, reference: &Value) -> Result<Value, Failed> {
        let state = self.state()?;
        pr_service::watched_detail(&state, reference).map_err(failed)
    }

    fn activity(&self, reference: &Value, cursor: Option<&Value>) -> Result<Value, Failed> {
        let state = self.state()?;
        pr_service::watched_activity(&state, reference, cursor).map_err(failed)
    }

    fn thread_comments(
        &self,
        reference: &Value,
        thread_id: &str,
        cursor: &str,
    ) -> Result<Value, Failed> {
        let state = self.state()?;
        pr_service::watched_thread_comments(&state, reference, thread_id, cursor).map_err(failed)
    }

    fn fingerprint(&self, reference: &Value) -> Result<Option<(String, String)>, Failed> {
        let state = self.state()?;
        pr_service::watched_fingerprint(&state, reference).map_err(failed)
    }

    fn project_repository(&self, project_id: &str) -> Option<(String, String)> {
        let state = self.state().ok()?;
        let store = crate::storage::Store::open(state.db_path.as_deref()?).ok()?;
        let project = store
            .read_projects()
            .ok()?
            .into_iter()
            .find(|project| project["id"] == project_id)?;
        let identity = crate::repo_identity::resolve(&state, project["workspaceRoot"].as_str()?)?;
        let repository = identity.display_name.clone().filter(|_| identity.github)?;
        Some((identity.host().to_string(), repository))
    }

    fn dispatch(&self, command: Value) -> Result<(), String> {
        match self.chat.engine.dispatch(command) {
            Ok(_) => Ok(()),
            Err(crate::orchestrator::DispatchError::Writer(WriterError::Rejected {
                message,
                ..
            })) => Err(message),
            Err(error) => Err(error.to_string()),
        }
    }
}

/// A read or a client saw a pull request's state or draft flag change.
pub fn state_changed(state: &AppState, key: &Value) {
    if let Some(pulls) = state.chat.as_ref().and_then(|chat| chat.pulls.get()) {
        pulls.request_sync(key);
    }
}

/// Starts syncing linked pull requests until the server ends. A server that
/// cannot make changes syncs none.
pub fn start(state: &Arc<AppState>) {
    let Some(chat) = &state.chat else {
        return;
    };
    let host = ServerHost {
        state: Arc::downgrade(state),
        chat: chat.clone(),
    };
    let pulls = PullRequests::new(chat.writer.clone(), Box::new(host), Arc::new(now_ms));
    if chat.pulls.set(pulls.clone()).is_err() {
        return;
    }
    let mut commits = chat.writer.subscribe_commits();
    let server = Arc::downgrade(state);
    // Reactions run one at a time, in the order their events came.
    let (events, received) = std::sync::mpsc::channel::<(String, String, Value)>();
    let reacting = pulls.clone();
    std::thread::spawn(move || {
        for (kind, thread, payload) in received {
            reacting.sync_event(&kind, &thread, &payload);
        }
    });
    // Watch reactions wait on the host, so they queue apart from the sync's.
    let (watched, received) = std::sync::mpsc::channel::<(String, String, Value)>();
    let watching = pulls.clone();
    std::thread::spawn(move || {
        for (kind, thread, payload) in received {
            watching.watch_event(&kind, &thread, &payload);
        }
    });
    tokio::spawn(async move {
        loop {
            match commits.recv().await {
                Ok(notice) => {
                    for stored in notice.events {
                        let event = stored.event;
                        let watches = matches!(
                            event.event_type.as_str(),
                            "run.updated" | "turn-item.updated" | "thread.pull-request-synced"
                        );
                        if watches
                            && watched
                                .send((
                                    event.event_type.clone(),
                                    event.thread_id.clone(),
                                    event.payload.clone(),
                                ))
                                .is_err()
                        {
                            return;
                        }
                        if events
                            .send((event.event_type, event.thread_id, event.payload))
                            .is_err()
                        {
                            return;
                        }
                    }
                }
                Err(RecvError::Lagged(missed)) => {
                    eprintln!("pull request sync missed {missed} commits");
                }
                Err(RecvError::Closed) => return,
            }
        }
    });
    let (watches, server_for_watches) = (pulls.clone(), server.clone());
    // The watches are read first after a start: what they report as changed is
    // then read once by the sync's first sweep, not by it and again after.
    let (first, watched_first) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        let mut first = Some(first);
        while server_for_watches.strong_count() > 0 {
            let pass = watches.clone();
            let _ = tokio::task::spawn_blocking(move || pass.watch_pass(&Trigger::Sweep)).await;
            if let Some(first) = first.take() {
                let _ = first.send(());
            }
            tokio::time::sleep(WATCH_SWEEP).await;
        }
    });
    let sweeping = pulls.clone();
    tokio::spawn(async move {
        let _ = tokio::time::timeout(FIRST_WATCHES, watched_first).await;
        let mut next = tokio::time::Instant::now();
        loop {
            let scope = tokio::select! {
                () = tokio::time::sleep_until(next) => Scope::All,
                () = sweeping.inner.requested.notified() => Scope::Requested,
            };
            if server.strong_count() == 0 {
                return;
            }
            let pass = sweeping.clone();
            let _ = tokio::task::spawn_blocking(move || pass.sweep(scope)).await;
            if scope == Scope::All {
                next = tokio::time::Instant::now() + SWEEP;
            }
        }
    });
}
