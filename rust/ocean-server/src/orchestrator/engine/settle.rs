//! Threads that settle on their own, as `ThreadSettlementService`: a full
//! pass each minute, and one over a thread whose work just ended.
//!
//! The rules are `crate::settlement`'s. Not here, each leaving the thread
//! open: a pull request found only by its branch, a quiet wake run, and settle
//! scripts.

use std::{sync::Arc, time::Duration};

use ocean_orchestrator::time;
use ocean_providers::live::random_uuid;
use rusqlite::{Connection, OptionalExtension};
use serde_json::{Value, json};
use tokio::{sync::broadcast::error::RecvError, time::Instant};

use super::{Engine, Inner, lock, text};
use crate::{settlement, storage::Store, writer::StoredEvent};

const SWEEP_EVERY: Duration = Duration::from_secs(60);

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
ORDER BY t.updated_at ASC, t.thread_id ASC";

/// The last message of a person, or of an agent's own tools.
const RESUMED_AT: &str = "
SELECT updated_at FROM orchestration_v2_projection_messages
WHERE thread_id = ?1 AND role = 'user'
  AND (json_extract(payload_json, '$.createdBy') = 'user'
    OR (json_extract(payload_json, '$.createdBy') = 'agent'
      AND json_extract(payload_json, '$.creationSource') = 'mcp'))
ORDER BY updated_at DESC, message_id DESC LIMIT 1";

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
            let mut due = Instant::now();
            loop {
                let swept = tokio::select! {
                    () = tokio::time::sleep_until(due) => {
                        due = Instant::now() + SWEEP_EVERY;
                        vec![None]
                    }
                    notice = commits.recv() => match notice {
                        Ok(notice) => {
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
                // Its branch may have an open pull request, which is not looked up here.
                if settlement::should_defer_for_keep_pull_requests(&shell, keep) {
                    continue;
                }
                let at = settlement::resolve_auto_settlement_at(
                    &shell,
                    None,
                    now_ms,
                    settings["sidebarAutoSettleAfterDays"].as_f64(),
                    settings["sidebarAutoSettleOnMerge"] == true,
                    keep,
                );
                match at {
                    Some(at) => Some(time::format_iso_ms(at)),
                    None => continue,
                }
            };
            // A terminal still running a program keeps its thread open.
            if self.resources.terminals_busy(&id) {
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
