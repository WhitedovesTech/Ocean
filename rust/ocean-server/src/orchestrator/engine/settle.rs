//! Threads that settle on their own, as `ThreadSettlementService`: a full
//! pass each minute, and one over a thread whose work just ended.
//!
//! The rules are `crate::settlement`'s. Not here, each leaving the thread
//! open: a quiet wake run.

use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex, PoisonError},
    time::Duration,
};

use ocean_orchestrator::{State, time};
use ocean_providers::live::random_uuid;
use rusqlite::{Connection, OptionalExtension};
use serde_json::{Value, json};
use tokio::{sync::broadcast::error::RecvError, time::Instant};

use super::{Engine, Inner, SettleRun, SettleScript, lock, text};
use crate::{orchestrator::SqlState, settlement, storage::Store, writer::StoredEvent};

const SWEEP_EVERY: Duration = Duration::from_secs(60);
/// How long an answer about a branch's pull request is kept.
const LOOKUP_EVERY: Duration = Duration::from_secs(10 * 60);

/// Settle scripts run one at a time: each may clean up across a repository.
static SCRIPT_SLOT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
/// A script still running after this no longer holds back the next.
const SCRIPT_SLOT_TIME: Duration = Duration::from_secs(5 * 60);

/// Queued settlements whose thread has closed its idle shells, by thread id. Only
/// their scripts may start: the close would take a script's new shell with it.
type Released = Arc<Mutex<HashMap<String, String>>>;

/// What a queued settlement's thread and worktree say now.
enum Due {
    Drop,
    /// Another open thread still works there.
    Wait,
    Run {
        settled_at: String,
        project_id: String,
        worktree: String,
        /// Settlements this run's script covers too.
        covered: Vec<String>,
    },
}

type Lookups = Mutex<HashMap<(String, String), (Instant, Option<Value>)>>;
static LOOKUPS: LazyLock<Lookups> = LazyLock::new(Lookups::default);

/// Node's `getSettlementCandidates`. A waiting link card keeps its thread out
/// whatever came after it.
const CANDIDATES: &str = "
SELECT t.thread_id FROM orchestration_v2_projection_threads t
LEFT JOIN orchestration_v2_projection_runs r ON r.run_id = (
  SELECT latest.run_id FROM orchestration_v2_projection_runs latest
  WHERE latest.thread_id = t.thread_id
  ORDER BY latest.ordinal DESC, latest.run_id DESC LIMIT 1)
WHERE t.deleted_at IS NULL AND t.archived_at IS NULL
  AND (?1 IS NULL OR t.thread_id = ?1)
  AND (json_extract(t.payload_json, '$.settledOverride') IS NULL
    OR (json_extract(t.payload_json, '$.settledOverride') = 'active'
      AND json_extract(t.payload_json, '$.snoozedUntil') IS NOT NULL))
  AND json_extract(t.payload_json, '$.pinnedAt') IS NULL
  AND json_extract(t.payload_json, '$.autoSettleDisabledAt') IS NULL
  AND (
    json_extract(t.payload_json, '$.lineage.relationshipToParent') IS NOT 'subagent'
    OR NOT EXISTS (
      SELECT 1 FROM orchestration_v2_projection_threads parent
      WHERE parent.thread_id = json_extract(t.payload_json, '$.lineage.parentThreadId')
        AND parent.deleted_at IS NULL AND parent.archived_at IS NULL
        AND json_extract(parent.payload_json, '$.settledOverride') IS NOT 'settled')
    OR (
      (r.status IN ('completed', 'interrupted', 'failed', 'cancelled', 'rolled_back')
        OR (r.run_id IS NULL AND EXISTS (
          SELECT 1 FROM orchestration_v2_projection_subagents task
          WHERE task.child_thread_id = t.thread_id)))
      AND NOT EXISTS (
        SELECT 1 FROM orchestration_v2_projection_subagents task
        WHERE task.child_thread_id = t.thread_id
          AND ((task.status NOT IN ('completed', 'failed', 'cancelled', 'interrupted')
              AND NOT (task.origin = 'provider_native' AND task.status = 'idle'
                AND task.completed_at IS NOT NULL))
            OR task.completion_delivery_state IN ('pending', 'claimed')))))
  AND NOT EXISTS (
    SELECT 1 FROM orchestration_v2_projection_runs active
    WHERE active.thread_id = t.thread_id
      AND active.status IN ('preparing', 'starting', 'running', 'waiting'))
  AND NOT EXISTS (
    SELECT 1 FROM orchestration_v2_projection_runtime_requests request
    WHERE request.thread_id = t.thread_id AND request.status = 'pending')
  AND NOT EXISTS (
    SELECT 1 FROM orchestration_v2_projection_turn_items link
    WHERE link.thread_id = t.thread_id AND link.type = 'link_request'
      AND link.status = 'waiting')
  AND NOT EXISTS (
    SELECT 1 FROM orchestration_v2_effect_outbox rewind
    WHERE rewind.thread_id = t.thread_id
      AND rewind.effect_type = 'provider-thread.rollback'
      AND rewind.status IN ('pending', 'running'))
ORDER BY t.updated_at ASC, t.thread_id ASC";

/// Whether an undo of the thread is still to be carried out.
const REWINDING: &str = "
SELECT 1 FROM orchestration_v2_effect_outbox
WHERE thread_id = ?1 AND effect_type = 'provider-thread.rollback'
  AND status IN ('pending', 'running')";

/// The last message of a person, or of an agent's own tools.
const RESUMED_AT: &str = "
SELECT updated_at FROM orchestration_v2_projection_messages
WHERE thread_id = ?1 AND role = 'user'
  AND (json_extract(payload_json, '$.createdBy') = 'user'
    OR (json_extract(payload_json, '$.createdBy') = 'agent'
      AND json_extract(payload_json, '$.creationSource') = 'mcp'))
ORDER BY updated_at DESC, message_id DESC LIMIT 1";

/// Timeline work still under way. The thread summary lists only what the
/// provider reports as pending; Node's also lists these.
const PENDING_ITEMS: &str = "
SELECT EXISTS(
  SELECT 1 FROM orchestration_v2_projection_turn_items item
  LEFT JOIN orchestration_v2_projection_runs run ON run.run_id = item.run_id
  WHERE item.thread_id = ?1 AND item.type IN ('subagent', 'dynamic_tool')
    AND item.status IN ('pending', 'running', 'waiting')
    AND run.status IS NOT 'rolled_back'
    AND json_extract(item.payload_json, '$.input.persistent') IS NOT 1)";

/// Whether this event can end what kept a thread open.
fn may_end_work(stored: &StoredEvent) -> bool {
    let event = &stored.event;
    let status = text(&event.payload, "status");
    match event.event_type.as_str() {
        "run.updated" => matches!(
            status,
            "completed" | "interrupted" | "failed" | "cancelled" | "rolled_back"
        ),
        "subagent.updated" => !ocean_orchestrator::work_active(status),
        "provider-thread.updated" => {
            !ocean_orchestrator::holds_work(&event.payload["pendingBackgroundTasks"])
        }
        "provider-session.detached"
        | "thread.pull-request-link-updated"
        | "thread.pull-request-synced" => true,
        _ => false,
    }
}

impl Engine {
    /// Settles threads that are due, from now on. The server calls this once.
    pub fn start_settlement(&self) {
        let inner = Arc::downgrade(&self.inner);
        let mut commits = self.inner.writer.subscribe_commits();
        tokio::spawn(async move {
            let released = Released::default();
            // Settlements whose script had not started before the last stop.
            if let Some(inner) = inner.upgrade() {
                lock(&released).extend(inner.queued_scripts());
                let released = Arc::clone(&released);
                tokio::spawn(async move { inner.run_settle_scripts(&released).await });
            }
            let mut due = Instant::now();
            loop {
                // Settled by anyone, also by hand.
                let mut settled = Vec::new();
                // The last open thread of a worktree may just have left it.
                let mut left = false;
                let swept = tokio::select! {
                    () = tokio::time::sleep_until(due) => {
                        due = Instant::now() + SWEEP_EVERY;
                        vec![None]
                    }
                    notice = commits.recv() => match notice {
                        Ok(notice) => {
                            left = notice.events.iter().any(|stored| {
                                matches!(
                                    stored.event.event_type.as_str(),
                                    "thread.settled"
                                        | "thread.archived"
                                        | "thread.deleted"
                                        | "thread.metadata-updated"
                                )
                            });
                            settled.extend(
                                notice
                                    .events
                                    .iter()
                                    .filter(|stored| stored.event.event_type == "thread.settled")
                                    .map(|stored| stored.event.thread_id.clone()),
                            );
                            let mut threads: Vec<Option<String>> = notice
                                .events
                                .iter()
                                .filter(|stored| may_end_work(stored))
                                .map(|stored| Some(stored.event.thread_id.clone()))
                                .collect();
                            threads.dedup();
                            threads
                        }
                        Err(RecvError::Lagged(_)) => vec![None],
                        Err(RecvError::Closed) => return,
                    },
                };
                let Some(inner) = inner.upgrade() else {
                    return;
                };
                if left {
                    let inner = Arc::clone(&inner);
                    let released = Arc::clone(&released);
                    tokio::spawn(async move { inner.run_settle_scripts(&released).await });
                }
                for thread_id in settled {
                    // It may wait for a rewind, which must not hold up sweeps.
                    let inner = Arc::clone(&inner);
                    let released = Arc::clone(&released);
                    tokio::spawn(async move {
                        inner.clean_up_settled(&thread_id, &released).await;
                    });
                }
                for thread_id in swept {
                    if let Err(error) = inner.settle_due(thread_id.as_deref()) {
                        eprintln!("automatic thread settlement failed: {error}");
                    }
                }
            }
        });
    }
}

impl Inner {
    /// The settings as Node reads them, and one project's over the global ones.
    fn settle_settings(&self, project_id: Option<&str>) -> Value {
        let host = lock(&self.host);
        let mut settings = host.settings.auto_settle.clone();
        match project_id {
            Some(project_id) => {
                let own = &host.settings.project_overrides[project_id];
                for (name, value) in own.as_object().into_iter().flatten() {
                    settings[name.as_str()] = value.clone();
                }
            }
            None => {
                settings["projectSettingsOverrides"] = host.settings.project_overrides.clone();
            }
        }
        settings
    }

    /// Queued settlements as thread and settle time, oldest first.
    fn queued_scripts(&self) -> Vec<(String, String)> {
        let reader = self.reader();
        let read = || -> rusqlite::Result<Vec<(String, String)>> {
            reader
                .prepare_cached(
                    "SELECT thread_id, settled_at FROM pending_settle_scripts ORDER BY settled_at",
                )?
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect()
        };
        read().unwrap_or_default()
    }

    /// Runs what is queued and due, oldest settlement first.
    async fn run_settle_scripts(self: Arc<Self>, released: &Released) {
        let queued: Vec<String> = {
            let released = lock(released);
            self.queued_scripts()
                .into_iter()
                .filter(|(thread_id, settled_at)| released.get(thread_id) == Some(settled_at))
                .map(|(thread_id, _)| thread_id)
                .collect()
        };
        for thread_id in queued {
            if let Err(error) = self.run_settle_script(&thread_id).await {
                eprintln!("running a settle script failed: {error}");
            }
        }
    }

    async fn run_settle_script(self: &Arc<Self>, thread_id: &str) -> Result<(), String> {
        // Holding it from the check to the dequeue, no script runs twice.
        let _slot = SCRIPT_SLOT
            .acquire()
            .await
            .map_err(|error| error.to_string())?;
        let Some(due) = self
            .due_script(thread_id)
            .map_err(|error| error.to_string())?
        else {
            return Ok(());
        };
        let Due::Run {
            settled_at,
            project_id,
            worktree,
            covered,
        } = due
        else {
            return match due {
                Due::Drop => self.dequeue_script(thread_id),
                _ => Ok(()),
            };
        };
        // Held while the script runs, so a rewind waits for it to end.
        let script = crate::worktree_lease::hold_script(&worktree).await;
        // A rewind or the folder's removal holds it until done.
        let lease = crate::worktree_lease::hold(&worktree).await;
        // Left queued; an undo comes first.
        if self
            .reader()
            .prepare(REWINDING)
            .and_then(|mut statement| statement.exists([thread_id]))
            .map_err(|error| error.to_string())?
        {
            return Ok(());
        }
        // Checked again: the thread may have moved on while this waited.
        if !matches!(
            self.due_script(thread_id).map_err(|error| error.to_string())?,
            Some(Due::Run { settled_at: still, .. }) if still == settled_at
        ) {
            return Ok(());
        }
        let inner = Arc::clone(self);
        let id = thread_id.to_string();
        let started = tokio::task::spawn_blocking(move || {
            let (root, own): (String, String) = inner
                .reader()
                .query_row(
                    "SELECT workspace_root, scripts_json FROM projection_projects
                     WHERE project_id = ?1",
                    [&project_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .map_err(|error| error.to_string())?;
            inner.resources.start_settle_script(&SettleScript {
                thread_id: &id,
                project_id: &project_id,
                own: &serde_json::from_str(&own).unwrap_or(Value::Null),
                project_root: &root,
                worktree: &worktree,
            })
        })
        .await
        .map_err(|error| error.to_string())?;
        drop(lease);
        match started {
            Ok(SettleRun::NotWritten) => Ok(()),
            Ok(SettleRun::NoScript) => self.dequeue_script(thread_id),
            Ok(SettleRun::Running(wait)) => {
                for id in covered.iter().map(String::as_str).chain([thread_id]) {
                    self.dequeue_script(id)?;
                }
                let finished = tokio::task::spawn_blocking(move || {
                    let ended = wait();
                    drop(script);
                    ended
                });
                if tokio::time::timeout(SCRIPT_SLOT_TIME, finished)
                    .await
                    .is_err()
                {
                    eprintln!("a settle script is still running; the next one starts");
                }
                Ok(())
            }
            // It would fail again on every start.
            Err(error) => {
                self.dequeue_script(thread_id)?;
                Err(error)
            }
        }
    }

    fn dequeue_script(&self, thread_id: &str) -> Result<(), String> {
        let path = self.reader().path().map(String::from);
        let write = || -> rusqlite::Result<()> {
            let database = Connection::open(path.unwrap_or_default())?;
            database.busy_timeout(Duration::from_secs(5))?;
            database.execute(
                "DELETE FROM pending_settle_scripts WHERE thread_id = ?1",
                [thread_id],
            )?;
            Ok(())
        };
        write().map_err(|error| error.to_string())
    }

    /// What to do about the thread's queued script, if it has one.
    fn due_script(&self, thread_id: &str) -> rusqlite::Result<Option<Due>> {
        let reader = self.reader();
        let queued: Option<String> = reader
            .query_row(
                "SELECT settled_at FROM pending_settle_scripts WHERE thread_id = ?1",
                [thread_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(settled_at) = queued else {
            return Ok(None);
        };
        type Row = (String, Option<String>, Option<String>, String);
        let row: Option<Row> = reader
            .query_row(
                "SELECT project_id, json_extract(payload_json, '$.worktreePath'),
                        json_extract(payload_json, '$.lineage.parentThreadId'),
                        COALESCE(json_extract(payload_json, '$.settledOverride'), '')
                 FROM orchestration_v2_projection_threads
                 WHERE thread_id = ?1 AND deleted_at IS NULL",
                [thread_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        let Some((project_id, Some(worktree), parent, state)) = row else {
            return Ok(Some(Due::Drop));
        };
        if state != "settled" || !std::path::Path::new(&worktree).exists() {
            return Ok(Some(Due::Drop));
        }
        // id, parent, settled, archived, queued
        type Other = (String, Option<String>, bool, bool, bool);
        let there: Vec<Other> = reader
            .prepare_cached(
                "SELECT t.thread_id, json_extract(t.payload_json, '$.lineage.parentThreadId'),
                        json_extract(t.payload_json, '$.settledOverride') IS 'settled',
                        t.archived_at IS NOT NULL,
                        EXISTS(SELECT 1 FROM pending_settle_scripts p
                               WHERE p.thread_id = t.thread_id)
                 FROM orchestration_v2_projection_threads t
                 WHERE t.deleted_at IS NULL
                   AND json_extract(t.payload_json, '$.worktreePath') = ?1",
            )?
            .query_map([&worktree], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let is_there = |id: &str| there.iter().any(|other| other.0 == id);
        // The parent's worktree is the parent's to clean.
        if parent.as_deref().is_some_and(is_there) {
            return Ok(Some(Due::Drop));
        }
        let used = there.iter().any(|(id, parent, settled, archived, _)| {
            id != thread_id && !archived && !settled && !parent.as_deref().is_some_and(is_there)
        });
        if used {
            return Ok(Some(Due::Wait));
        }
        let covered = there
            .iter()
            .filter(|(id, _, settled, _, queued)| id != thread_id && *settled && *queued)
            .map(|other| other.0.clone())
            .collect();
        Ok(Some(Due::Run {
            settled_at,
            project_id,
            worktree,
            covered,
        }))
    }

    /// `cleanUpSettledThread`: the idle shells close, then the queued script
    /// may start, then the preview tabs close.
    async fn clean_up_settled(self: Arc<Self>, thread_id: &str, released: &Released) {
        let failed = |error: String| eprintln!("cleaning up a settled thread failed: {error}");
        let settled = self.close_settled_shells(thread_id).await;
        // Released even if the thread was taken up again, so its script is dropped.
        let queued = self
            .queued_scripts()
            .into_iter()
            .find(|(queued, _)| queued == thread_id);
        if let Some((thread_id, settled_at)) = queued {
            lock(released).insert(thread_id, settled_at);
            let inner = Arc::clone(&self);
            let released = Arc::clone(released);
            tokio::spawn(async move { inner.run_settle_scripts(&released).await });
        }
        // Last, so a slow page unload cannot hold back the settle script.
        if settled && let Err(error) = self.resources.close_previews(thread_id).await {
            failed(error);
        }
    }

    /// False when the thread is no longer settled.
    async fn close_settled_shells(&self, thread_id: &str) -> bool {
        let settled = || -> Option<Option<String>> {
            self.reader()
                .query_row(
                    "SELECT json_extract(payload_json, '$.worktreePath')
                     FROM orchestration_v2_projection_threads
                     WHERE thread_id = ?1 AND deleted_at IS NULL
                       AND json_extract(payload_json, '$.settledOverride') = 'settled'",
                    [thread_id],
                    |row| row.get(0),
                )
                .ok()
        };
        let Some(worktree) = settled() else {
            return false;
        };
        // A rewind or the folder's removal holds it until done.
        let _lease = match worktree.as_deref() {
            Some(path) => Some(crate::worktree_lease::hold(path).await),
            None => None,
        };
        // The thread may have been taken up again while this waited.
        if settled().is_none() {
            return false;
        }
        if let Err(error) = self.resources.close_idle_terminals(thread_id).await {
            eprintln!("cleaning up a settled thread failed: {error}");
        }
        true
    }

    /// The pull request of the thread's branch: `Some(None)` when it has
    /// none, `None` when that cannot be told, or another thread links it.
    fn branch_pull_request(&self, shell: &Value) -> Option<Option<Value>> {
        let branch = text(shell, "branch").to_string();
        let worktree = shell["worktreePath"]
            .as_str()
            .filter(|path| std::path::Path::new(path).join(".git").exists());
        let folder = match worktree {
            Some(path) => path.to_string(),
            None => SqlState(&self.reader())
                .project_root(text(shell, "projectId"))
                .ok()
                .flatten()?,
        };
        let key = (folder, branch);
        let cached = LOOKUPS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key)
            .filter(|(at, _)| at.elapsed() < LOOKUP_EVERY)
            .map(|(_, found)| found.clone());
        let found = match cached {
            Some(found) => found,
            None => {
                // It runs Git and asks GitHub.
                let found = tokio::task::block_in_place(|| {
                    crate::git_remote::branch_pull_request(&key.0, &key.1)
                })
                .ok()?
                .map(|pull| {
                    json!({
                        "state": pull.state,
                        "url": pull.url,
                        "mergedAt": pull.merged_at,
                        "closedAt": pull.closed_at,
                    })
                });
                LOOKUPS
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(key, (Instant::now(), found.clone()));
                found
            }
        };
        // A pull request another thread links is that thread's to settle by.
        if let Some(pull) = &found
            && pull["state"] != "open"
        {
            let elsewhere: bool = self
                .reader()
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_threads
                     WHERE thread_id <> ?1
                       AND instr(json_extract(payload_json, '$.pullRequests'), ?2) > 0)",
                    [text(shell, "id"), text(pull, "url")],
                    |row| row.get(0),
                )
                .ok()?;
            if elsewhere {
                return None;
            }
        }
        Some(found)
    }

    /// Whether a delegated task or a tool call of the thread is still working.
    pub(super) fn has_pending_items(&self, thread_id: &str) -> Result<bool, String> {
        self.reader()
            .query_row(PENDING_ITEMS, [thread_id], |row| row.get(0))
            .map_err(|error| error.to_string())
    }

    /// One pass over every candidate, or over one thread.
    fn settle_due(&self, thread_id: Option<&str>) -> Result<(), String> {
        let database = self.reader().path().map(std::path::PathBuf::from);
        let ids: Vec<String> = {
            let reader = self.reader();
            candidates(&reader, thread_id).map_err(|error| error.to_string())?
        };
        let (Some(database), false) = (database, ids.is_empty()) else {
            return Ok(());
        };
        let shells = Store::open(&database)
            .and_then(|store| store.read_thread_shells(Some(&ids), false))
            .map_err(|error| error.to_string())?;
        let enabled = settlement::auto_settlement_configured(&self.settle_settings(None));
        for mut shell in shells {
            let id = text(&shell, "id").to_string();
            let now_ms = (self.clock)();
            let resumed: Option<String> = self
                .reader()
                .query_row(RESUMED_AT, [&id], |row| row.get(0))
                .optional()
                .map_err(|error| error.to_string())?;
            shell["latestResumingMessageAt"] = json!(resumed);
            // A delegated thread settles once its own work is done.
            let delegated = shell["lineage"]["relationshipToParent"] == "subagent"
                || !shell["delegatedFrom"].is_null();
            if !(enabled || delegated) || !settlement::is_auto_settlement_candidate(&shell, now_ms)
            {
                continue;
            }
            let settled_at = if delegated {
                if settlement::is_snoozed(&shell, now_ms) {
                    continue;
                }
                None
            } else {
                let settings = self.settle_settings(Some(text(&shell, "projectId")));
                let keep = settings["sidebarAutoSettleKeepPullRequests"] == true;
                let resolve = |pull_request: Option<&Value>| {
                    settlement::resolve_auto_settlement_at(
                        &shell,
                        pull_request,
                        now_ms,
                        settings["sidebarAutoSettleAfterDays"].as_f64(),
                        settings["sidebarAutoSettleOnMerge"] == true,
                        keep,
                    )
                };
                let mut at = resolve(None);
                // A branch with no link may have a pull request: one that ended
                // settles the thread, an open one may keep it.
                let linked = shell["pullRequests"].as_array().is_some_and(|links| {
                    links.iter().any(|link| link["source"] != "stack-dismissed")
                });
                if !linked && shell["branch"].is_string() && (at.is_none() || keep) {
                    // In doubt the thread stays open.
                    let Some(pull_request) = self.branch_pull_request(&shell) else {
                        continue;
                    };
                    at = resolve(pull_request.as_ref());
                }
                match at {
                    Some(at) => Some(time::format_iso_ms(at)),
                    None => continue,
                }
            };
            // Settling would end a watch, and drop a reviewer's later comments.
            let watching = shell["pullRequests"].as_array().is_some_and(|links| {
                links
                    .iter()
                    .any(|link| link["source"] != "stack-dismissed" && !link["watch"].is_null())
            });
            // A terminal still running a program keeps its thread open.
            if watching || self.has_pending_items(&id)? || self.resources.terminals_busy(&id) {
                continue;
            }
            let mut command = json!({
                "type": "thread.auto-settle",
                "commandId": format!("server:auto-settle:{id}:{}", random_uuid()),
                "threadId": id,
                "snapshotAt": shell["updatedAt"],
            });
            if let Some(at) = settled_at {
                command["settledAt"] = json!(at);
            }
            // Refused when the thread changed since it was read.
            let _ = self.dispatch(command);
        }
        Ok(())
    }
}

fn candidates(reader: &Connection, thread_id: Option<&str>) -> rusqlite::Result<Vec<String>> {
    let mut statement = reader.prepare_cached(CANDIDATES)?;
    statement
        .query_map([thread_id], |row| row.get(0))?
        .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_thread_with_an_undo_to_carry_out_does_not_settle() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(include_str!("../../schema.sql"))
            .unwrap();
        conn.execute(
            "INSERT INTO orchestration_v2_projection_threads
             (thread_id, project_id, title, default_provider, runtime_mode, interaction_mode,
              created_at, updated_at, payload_json)
             VALUES ('t', 'p', 't', 'codex', 'full-access', 'default', '', '', '{}')",
            [],
        )
        .unwrap();
        assert_eq!(candidates(&conn, None).unwrap(), ["t"]);
        conn.execute(
            "INSERT INTO orchestration_v2_effect_outbox
             (effect_id, command_id, thread_id, effect_type, payload_json, status,
              available_at, created_at, updated_at)
             VALUES ('e', 'c', 't', 'provider-thread.rollback', '{}', 'pending', '', '', '')",
            [],
        )
        .unwrap();
        assert!(candidates(&conn, None).unwrap().is_empty());
    }
}
