//! The running server behind [`Host`], and the scheduler that drives the
//! service.

use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use jiff::tz::TimeZone;
use rusqlite::OptionalExtension;
use serde_json::{Value, json};
use tokio::runtime::Handle;
use tokio::sync::broadcast::error::RecvError;

use super::{Host, ScheduledTasks, lock};
use crate::{
    chat::Chat,
    launch_worktree, secret_store, settings_secrets,
    state::AppState,
    workspace_folders,
    writer::{CommitNotice, WriterError},
};

const TICK: Duration = Duration::from_secs(5);
/// How long after it was entered a secret reference still works.
const SECRET_REF_MS: i64 = 24 * 60 * 60 * 1000;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as i64)
}

pub struct ChatHost {
    state: Weak<AppState>,
    chat: Chat,
    runtime: Handle,
    /// One reference is used once, however many saves ask for it.
    secrets: Mutex<()>,
}

impl ChatHost {
    fn state(&self) -> Result<Arc<AppState>, String> {
        self.state
            .upgrade()
            .ok_or_else(|| "The server is shutting down.".to_string())
    }

    /// The folder, scripts and tracked folders of a project that exists.
    fn project(&self, project_id: &str) -> Option<(String, Value)> {
        let id = project_id.to_string();
        let found = self.chat.writer.run(move |conn| {
            conn.query_row(
                "SELECT workspace_root, tracked_folders_json FROM projection_projects
                 WHERE project_id = ?1 AND deleted_at IS NULL",
                [id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()
        });
        let (root, folders) = found.ok()?.ok()??;
        Some((root, serde_json::from_str(&folders).unwrap_or(Value::Null)))
    }
}

impl Host for ChatHost {
    fn launch(&self, input: &Value) -> Result<String, String> {
        let state = self.state()?;
        let project = input["projectId"].as_str().unwrap_or_default();
        if self.project(project).is_none() {
            return Err("Project not found.".to_string());
        }
        let created_by = input["createdBy"].as_str().unwrap_or("user");
        let mut launched = self
            .chat
            .launch_as(&state.settings, input, created_by, serde_json::Map::new())
            .map_err(|error| {
                error["message"]
                    .as_str()
                    .unwrap_or("Failed to launch thread")
                    .to_string()
            })?;
        if let Some(preparation) = launched.preparation.take() {
            launch_worktree::schedule(state, self.runtime.clone(), preparation);
        }
        Ok(launched.thread_id)
    }

    fn dispatch(&self, command: Value) -> Result<(), String> {
        let id = command["commandId"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let kind = command["type"].as_str().unwrap_or_default().to_string();
        match self.chat.engine.dispatch(command) {
            Ok(_) => Ok(()),
            // A refusal is worded for the person; anything else is not.
            Err(crate::orchestrator::DispatchError::Writer(WriterError::Rejected {
                message,
                ..
            })) => Err(message),
            Err(crate::orchestrator::DispatchError::Writer(
                error @ WriterError::NotSupported(_),
            )) => Err(error.to_string()),
            Err(error) => {
                eprintln!("scheduled dispatch failed: {error}");
                Err(format!(
                    "Failed to dispatch orchestration command {kind} ({id})."
                ))
            }
        }
    }

    fn resolve_strategy(&self, project_id: &str, strategy: &Value) -> Value {
        let repositories = strategy["repositories"]
            .as_array()
            .is_some_and(|picked| !picked.is_empty());
        if strategy["type"] != "worktree" || repositories {
            return strategy.clone();
        }
        match self.project(project_id) {
            // A plain folder has no repository to check out; one that holds
            // repositories gets a task folder.
            Some((root, folders))
                if ocean_git::refs::is_repository(&root) == Some(false)
                    && !workspace_folders::has_repositories(&folders) =>
            {
                json!({ "type": "root" })
            }
            _ => strategy.clone(),
        }
    }

    fn instance_enabled(&self, project_id: &str, instance_id: &str) -> bool {
        let Ok(state) = self.state() else {
            return false;
        };
        let settings = state.settings.snapshot().settings;
        if settings["providerInstances"][instance_id]["driver"] == "grok" {
            return false;
        }
        let chosen = &settings["projectSettingsOverrides"][project_id]["providerInstances"]
            [instance_id]["enabled"];
        if let Some(chosen) = chosen.as_bool() {
            return chosen;
        }
        let state_dir = state.settings.state_dir().unwrap_or_default();
        crate::chat::instances(&settings_secrets::materialize(&state_dir, &settings))
            .iter()
            .any(|instance| instance.id == instance_id && instance.enabled)
    }

    fn take_secret(&self, reference: &str, project_id: &str) -> Result<String, &'static str> {
        let invalid = "That secretRef is not valid.";
        let token = reference.strip_prefix("secret-ref:").ok_or(invalid)?;
        let hex = token.len() == 32
            && token
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if !hex {
            return Err(invalid);
        }
        let _one = lock(&self.secrets);
        let state = self.state().map_err(|_| "Could not read the secret.")?;
        let name = format!("secret-request-{token}");
        let stored = secret_store::get(&state, &name).map_err(|_| "Could not read the secret.")?;
        let gone = "That secretRef was already used or does not exist. Ask the user again with request_secret.";
        let stored: Value = stored
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .ok_or(gone)?;
        let (Some(value), Some(saved)) = (stored["value"].as_str(), stored["savedAt"].as_f64())
        else {
            return Err(gone);
        };
        if stored["projectId"] != project_id {
            return Err(gone);
        }
        if now_ms() - saved as i64 > SECRET_REF_MS {
            let _ = secret_store::remove(&state, &name);
            return Err("That secretRef expired. Ask the user again with request_secret.");
        }
        // If it cannot be deleted it is not handed out, so it works once.
        secret_store::remove(&state, &name)
            .map_err(|_| "Could not use that secretRef. Try again.")?;
        Ok(value.to_string())
    }
}

/// Which of a commit's events the tasks care about: a thread gone or moved,
/// and a run that may have ended.
fn concerns(notice: &CommitNotice) -> (bool, bool) {
    let mut threads = false;
    let mut runs = false;
    for stored in &notice.events {
        let kind = stored.event.event_type.as_str();
        threads |= kind.starts_with("thread.");
        runs |= kind.starts_with("run.");
    }
    (threads, runs)
}

/// Starts the service on the server's database and runs it until the server
/// ends. A server that cannot make changes runs no tasks.
pub fn start(state: &Arc<AppState>) {
    let Some(chat) = &state.chat else {
        return;
    };
    let host = ChatHost {
        state: Arc::downgrade(state),
        chat: chat.clone(),
        runtime: Handle::current(),
        secrets: Mutex::default(),
    };
    let tasks = ScheduledTasks::new(
        chat.writer.clone(),
        Box::new(host),
        Arc::new(now_ms),
        TimeZone::system(),
    );
    if chat.scheduled.set(tasks.clone()).is_err() {
        return;
    }
    let mut commits = chat.writer.subscribe_commits();
    let server = Arc::downgrade(state);
    tokio::spawn(async move {
        let recovering = tasks.clone();
        // Runs a dead server left come first, so none is taken as due.
        let _ = tokio::task::spawn_blocking(move || {
            recovering.recover();
            let _ = recovering.follow_threads();
        })
        .await;
        let mut ticks = tokio::time::interval(TICK);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = ticks.tick() => {
                    if server.strong_count() == 0 {
                        return;
                    }
                    let ticking = tasks.clone();
                    let jobs = tokio::task::spawn_blocking(move || ticking.tick()).await;
                    for job in jobs.unwrap_or_default() {
                        let running = tasks.clone();
                        tokio::task::spawn_blocking(move || running.run_job(job));
                    }
                }
                notice = commits.recv() => {
                    let (threads, runs) = match notice {
                        Ok(notice) => concerns(&notice),
                        Err(RecvError::Lagged(_)) => (true, true),
                        Err(RecvError::Closed) => return,
                    };
                    if threads || runs {
                        let following = tasks.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            if threads {
                                let _ = following.follow_threads();
                            }
                            following.check_outcomes();
                        })
                        .await;
                    }
                }
            }
        }
    });
}

/// The service of a server that runs tasks.
pub(crate) fn tasks(state: &AppState) -> Option<&ScheduledTasks> {
    state.chat.as_ref()?.scheduled.get()
}
