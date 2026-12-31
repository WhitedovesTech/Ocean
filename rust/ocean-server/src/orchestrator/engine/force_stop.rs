//! `forceStopThread` of `ThreadManagementService.ts`, for a turn that ignores
//! Stop: the run is settled, then the thread's sessions are torn down. Node's
//! per-thread process scopes exist only on Linux, so nothing is `killed` here.

use super::{Engine, Inner, Told, lock, text};
use crate::orchestrator::SqlState;
use ocean_orchestrator::{State, state::Table};
use serde_json::{Value, json};
use std::{collections::BTreeSet, time::Duration};
use tokio::sync::oneshot;

const REASON: &str = "Force stopped by user";
/// Teardown waits on the provider's own exit; past this it goes on alone.
const RELEASE_WAIT: Duration = Duration::from_secs(10);

fn working(run: &Value) -> bool {
    matches!(
        text(run, "status"),
        "preparing" | "starting" | "running" | "waiting"
    )
}

/// Node's `OrchestrationV2ForceStopThreadError`, without its cause.
fn refused(thread_id: &str, superseded: bool) -> Value {
    let mut error = json!({
        "_tag": "OrchestrationV2ForceStopThreadError",
        "threadId": thread_id,
    });
    if superseded {
        error["reason"] = json!("superseded");
    }
    error
}

impl Engine {
    /// `input` is `{threadId, runId?}`; the answer is `{outcome,
    /// sharedWithThreadIds}`. `runId` is the run the person saw ignore Stop.
    pub async fn force_stop_thread(&self, input: &Value) -> Result<Value, Value> {
        let thread_id = text(input, "threadId").to_string();
        let failed = |error: String| {
            eprintln!("force stop of {thread_id} failed: {error}");
            refused(&thread_id, false)
        };
        let (runs, provider_threads) = {
            let reader = self.inner.reader();
            let state = SqlState(&reader);
            if state.thread(&thread_id).ok().flatten().is_none() {
                return Err(refused(&thread_id, false));
            }
            let rows = |table: Table| state.rows(&thread_id, table).map_err(|e| e.to_string());
            (
                rows(Table::Runs).map_err(failed)?,
                rows(Table::ProviderThreads).map_err(failed)?,
            )
        };
        // The active run, else the latest that started: queued ones never ran.
        let ordinal = |run: &&Value| run["ordinal"].as_i64();
        let target = runs
            .iter()
            .filter(|run| working(run))
            .max_by_key(ordinal)
            .or_else(|| {
                runs.iter()
                    .filter(|run| text(run, "status") != "queued")
                    .max_by_key(ordinal)
            });
        if let Some(asked) = input["runId"].as_str()
            && target.is_none_or(|run| run["id"] != asked)
        {
            return Err(refused(&thread_id, true));
        }
        let sessions: BTreeSet<String> = provider_threads
            .iter()
            .filter(|thread| thread["appThreadId"] == thread_id.as_str())
            .filter_map(|thread| thread["providerSessionId"].as_str().map(String::from))
            .collect();
        // A run that ended may still hold background work to settle.
        if let Some(run) = target {
            let turn = {
                let reader = self.inner.reader();
                SqlState(&reader)
                    .rows(&thread_id, Table::ProviderTurns)
                    .map_err(|error| failed(error.to_string()))?
                    .into_iter()
                    .rfind(|turn| {
                        turn["runAttemptId"] == run["activeAttemptId"]
                            && (!working(run) || text(turn, "status") == "running")
                    })
            };
            let now = (self.inner.clock)();
            let command_id = format!("server:force-stop:{}:{now}", text(run, "id"));
            let command = match turn {
                Some(turn) => Some(json!({
                    "type": "thread.background-work.settle",
                    "commandId": command_id,
                    "threadId": thread_id,
                    "providerThreadId": turn["providerThreadId"],
                    "providerTurnId": turn["id"],
                    "reason": REASON,
                })),
                None => working(run).then(|| {
                    json!({
                        "type": "run.interrupt",
                        "commandId": command_id,
                        "threadId": thread_id,
                        "runId": run["id"],
                        "reason": REASON,
                        "allowAlreadySettled": true,
                    })
                }),
            };
            if let Some(command) = command {
                self.dispatch(command)
                    .map_err(|error| failed(error.to_string()))?;
            }
        }
        // Settling can start a queued follow-up on the same session, which is
        // not this stop's to end.
        let through = target.and_then(|run| run["ordinal"].as_i64()).unwrap_or(0);
        let mut shared = BTreeSet::new();
        let mut detached = false;
        let mut releasing = false;
        for session_id in sessions {
            let Some(session) = self.inner.sessions.get(&session_id) else {
                continue;
            };
            let others = self.inner.other_working_threads(&session_id, &thread_id);
            if !others.is_empty() {
                shared.extend(others);
                detached = true;
                self.inner.detach_thread(&session_id, &thread_id).await;
                continue;
            }
            if session.ended() {
                continue;
            }
            if self
                .inner
                .later_run_active(&session_id, &thread_id, through)
            {
                detached = true;
                self.inner.detach_thread(&session_id, &thread_id).await;
                continue;
            }
            let (done, ended) = oneshot::channel();
            let told = Told::Retire(done, Some(REASON.to_string()));
            if self.inner.try_tell(&session_id, told).is_ok()
                && tokio::time::timeout(RELEASE_WAIT, ended).await.is_err()
            {
                releasing = true;
            }
        }
        let outcome = if detached {
            "shared"
        } else if releasing {
            "releasing"
        } else {
            "released"
        };
        Ok(json!({ "outcome": outcome, "sharedWithThreadIds": shared }))
    }
}

impl Inner {
    /// The other threads of a shared process that still need it.
    fn other_working_threads(&self, session_id: &str, thread_id: &str) -> Vec<String> {
        let Some(session) = self.sessions.get(session_id) else {
            return Vec::new();
        };
        if session.provider_session()["capabilities"]["sessions"]["supportsMultipleProviderThreadsPerSession"]
            != true
        {
            return Vec::new();
        }
        let attached: Vec<String> = match lock(&self.pumps).get(session_id) {
            Some(pump) => lock(&pump.threads).iter().cloned().collect(),
            None => return Vec::new(),
        };
        let reader = self.reader();
        let state = SqlState(&reader);
        attached
            .into_iter()
            .filter(|other| other != thread_id)
            .filter(|other| {
                // A thread that cannot be read may still be working.
                session.has_background_work_for(other)
                    || state
                        .rows(other, Table::Runs)
                        .map_or(true, |runs| runs.iter().any(working))
            })
            .collect()
    }

    /// Whether a run after `through` works on this session. An unreadable
    /// thread counts, so its session is kept.
    fn later_run_active(&self, session_id: &str, thread_id: &str, through: i64) -> bool {
        let reader = self.reader();
        let state = SqlState(&reader);
        let (Ok(runs), Ok(threads)) = (
            state.rows(thread_id, Table::Runs),
            state.rows(thread_id, Table::ProviderThreads),
        ) else {
            return true;
        };
        runs.iter().any(|run| {
            working(run)
                && run["ordinal"].as_i64().is_some_and(|at| at > through)
                && threads.iter().any(|thread| {
                    thread["id"] == run["providerThreadId"]
                        && thread["providerSessionId"] == session_id
                })
        })
    }
}
