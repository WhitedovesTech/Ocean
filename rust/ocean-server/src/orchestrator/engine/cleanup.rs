//! The effects that let go of what an archived or deleted thread held:
//! `ResourceCleanupService.ts` and the thread purge of `ProjectionMaintenance.ts`.

use std::{collections::HashSet, future::Future, path::Path, pin::Pin};

use rusqlite::{Connection, params};

use super::{Effect, Inner};
use crate::{attachments, orchestrator::attachments as held, time, writer::WriterHandle};

pub type ResourceFuture<'a> = Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>>;

/// What a thread holds in the server rather than in the database.
pub trait ThreadResources: Send + Sync {
    /// Ends the thread's shells and deletes their history.
    fn close_terminals<'a>(&'a self, thread_id: &'a str) -> ResourceFuture<'a>;
    /// Closes the thread's preview tabs.
    fn close_previews<'a>(&'a self, thread_id: &'a str) -> ResourceFuture<'a>;
    /// Releases the thread's device claims; the devices stay booted.
    fn close_devices<'a>(&'a self, thread_id: &'a str) -> ResourceFuture<'a>;
    /// Whether one of the thread's shells still runs a program.
    fn terminals_busy(&self, thread_id: &str) -> bool;
    /// Types the project's settle script into a terminal of its own. Blocks.
    fn start_settle_script(&self, script: &SettleScript<'_>) -> Result<SettleRun, String>;
    /// Ends the thread's shells that run nothing, keeping their history.
    fn close_idle_terminals<'a>(&'a self, thread_id: &'a str) -> ResourceFuture<'a>;
}

pub struct SettleScript<'a> {
    pub thread_id: &'a str,
    pub project_id: &'a str,
    /// The project's own scripts, as stored.
    pub own: &'a serde_json::Value,
    pub project_root: &'a str,
    pub worktree: &'a str,
}

pub enum SettleRun {
    NoScript,
    /// The shell did not take it; the settlement stays queued.
    NotWritten,
    /// Typed. The call blocks until it has ended.
    Running(Box<dyn FnOnce() + Send>),
}

/// For a host that keeps none of these.
pub struct NoResources;

impl ThreadResources for NoResources {
    fn terminals_busy(&self, _thread_id: &str) -> bool {
        false
    }

    fn close_idle_terminals<'a>(&'a self, _thread_id: &'a str) -> ResourceFuture<'a> {
        Box::pin(async { Ok(()) })
    }

    fn start_settle_script(&self, _script: &SettleScript<'_>) -> Result<SettleRun, String> {
        Ok(SettleRun::NoScript)
    }

    fn close_terminals<'a>(&'a self, _thread_id: &'a str) -> ResourceFuture<'a> {
        Box::pin(async { Ok(()) })
    }

    fn close_previews<'a>(&'a self, _thread_id: &'a str) -> ResourceFuture<'a> {
        Box::pin(async { Ok(()) })
    }

    fn close_devices<'a>(&'a self, _thread_id: &'a str) -> ResourceFuture<'a> {
        Box::pin(async { Ok(()) })
    }
}

/// Node bounds how long one purge statement holds the writer.
const PURGE_BATCH_SIZE: i64 = 50;
const DELETED_TITLE: &str = "Deleted thread";
/// `DELETED_THREAD_CONTENT_TABLES`: every table that holds conversation text.
const CONTENT_TABLES: &[&str] = &[
    "orchestration_v2_turn_item_positions",
    "orchestration_v2_projection_turn_items",
    "orchestration_v2_projection_messages",
    "orchestration_v2_projection_nodes",
    "orchestration_v2_projection_runs",
    "orchestration_v2_projection_subagents",
    "orchestration_v2_projection_context_handoffs",
    "orchestration_v2_projection_runtime_requests",
    "orchestration_v2_projection_plans",
    "mcp_app_model_context",
    "projection_thread_messages",
];

/// Whether the delete's own purge may take the thread. A live fork still shows
/// its sources, earlier effects still read it, and a live parent settles its
/// delegated task from its runs.
const PURGEABLE: &str = "
WITH RECURSIVE shown(thread_id) AS (
  SELECT CASE WHEN json_valid(payload_json)
    THEN json_extract(payload_json, '$.forkedFrom.threadId') END
  FROM orchestration_v2_projection_threads
  WHERE deleted_at IS NULL
    AND (CASE WHEN json_valid(payload_json)
      THEN json_extract(payload_json, '$.forkedFrom.type') END) = 'run'
  UNION
  SELECT transfer.source_thread_id
  FROM orchestration_v2_projection_context_transfers AS transfer
  JOIN orchestration_v2_projection_threads AS target
    ON target.thread_id = transfer.target_thread_id
  WHERE transfer.type = 'merge_back' AND transfer.status = 'pending'
    AND target.deleted_at IS NULL
  UNION
  SELECT json_extract(fork.payload_json, '$.forkedFrom.threadId')
  FROM shown
  JOIN orchestration_v2_projection_threads AS fork ON fork.thread_id = shown.thread_id
  WHERE json_extract(fork.payload_json, '$.forkedFrom.type') = 'run'
),
candidate(thread_id) AS (
  SELECT ?1
  UNION
  SELECT json_extract(fork.payload_json, '$.forkedFrom.threadId')
  FROM candidate
  JOIN orchestration_v2_projection_threads AS fork
    ON fork.thread_id = candidate.thread_id
  WHERE json_extract(fork.payload_json, '$.forkedFrom.type') = 'run'
)
SELECT thread.thread_id
FROM candidate
JOIN orchestration_v2_projection_threads AS thread ON thread.thread_id = candidate.thread_id
WHERE thread.deleted_at IS NOT NULL
  AND thread.thread_id NOT IN (SELECT thread_id FROM shown WHERE thread_id IS NOT NULL)
  AND NOT EXISTS (
    SELECT 1 FROM orchestration_v2_effect_outbox AS effect
    WHERE effect.thread_id = thread.thread_id
      AND effect.status IN ('pending', 'running')
      AND effect.effect_type NOT IN ('thread-content.purge', 'thread-title.generate')
  )
  AND NOT EXISTS (
    SELECT 1 FROM orchestration_v2_projection_subagents AS task
    JOIN orchestration_v2_projection_threads AS parent ON parent.thread_id = task.thread_id
    WHERE task.child_thread_id = thread.thread_id
      AND task.status IN ('idle', 'pending', 'running', 'waiting')
      AND parent.deleted_at IS NULL
  )";

/// A re-import restores a deleted thread in one transaction, and each purge
/// statement commits on its own, so each checks again.
const STILL_DELETED: &str = "EXISTS (
  SELECT 1 FROM orchestration_v2_projection_threads
  WHERE thread_id = ?1 AND deleted_at IS NOT NULL
)";

const TOMBSTONE: &str = "(
  SELECT json_remove(json_set(payload_json, '$.title', 'Deleted thread'), '$.guestShare')
  FROM orchestration_v2_projection_threads WHERE thread_id = ?1
)";

fn execute(writer: &WriterHandle, sql: String, thread_id: &str) -> Result<usize, String> {
    let thread_id = thread_id.to_string();
    writer
        .run(move |conn| conn.execute(&sql, params![thread_id]))
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())
}

/// Deletes in batches, so a huge thread never holds the writer for long.
fn drain(writer: &WriterHandle, sql: &str, thread_id: &str) -> Result<(), String> {
    while execute(writer, sql.to_string(), thread_id)? >= PURGE_BATCH_SIZE as usize {}
    Ok(())
}

fn purge(writer: &WriterHandle, deleted: &str, now: &str) -> Result<(), String> {
    let candidate = deleted.to_string();
    let threads: Vec<String> = writer
        .run(move |conn| purgeable(conn, &candidate))
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())?;
    for thread_id in &threads {
        purge_thread(writer, thread_id, now)?;
    }
    Ok(())
}

fn purgeable(conn: &Connection, deleted: &str) -> rusqlite::Result<Vec<String>> {
    conn.prepare(PURGEABLE)?
        .query_map(params![deleted], |row| row.get(0))?
        .collect()
}

fn purge_thread(writer: &WriterHandle, thread_id: &str, now: &str) -> Result<(), String> {
    let run = |sql: String| execute(writer, sql, thread_id).map(|_| ());
    let stream = "application_event_version = 2 AND aggregate_kind = 'thread' AND stream_id = ?1";
    let kept = "event_type NOT IN ('thread.created', 'thread.deleted')
        AND NOT (event_type = 'run.updated'
          AND json_extract(payload_json, '$.status') = 'running')";
    run(format!(
        "UPDATE orchestration_events
         SET payload_json = json_remove(
           json_set(payload_json, '$.title', '{DELETED_TITLE}'), '$.guestShare')
         WHERE {stream} AND event_type IN ('thread.created', 'thread.deleted')
           AND {STILL_DELETED}"
    ))?;
    // The head row only holds the stream's position, so any other head becomes
    // the tombstone.
    run(format!(
        "UPDATE orchestration_events
         SET event_type = 'thread.deleted', payload_json = {TOMBSTONE}, metadata_json = '{{}}'
         WHERE sequence = (SELECT MAX(sequence) FROM orchestration_events WHERE {stream})
           AND {kept} AND {STILL_DELETED}"
    ))?;
    for table in CONTENT_TABLES {
        drain(
            writer,
            &format!(
                "DELETE FROM {table} WHERE rowid IN (
                   SELECT rowid FROM {table} WHERE thread_id = ?1 LIMIT {PURGE_BATCH_SIZE}
                 ) AND {STILL_DELETED}"
            ),
            thread_id,
        )?;
    }
    // Keeps only what the pruner keeps for any stream: replay still delivers
    // the deletion. Newest first, so a row goes before the anchor it borrows.
    drain(
        writer,
        &format!(
            "DELETE FROM orchestration_events WHERE sequence IN (
               SELECT sequence FROM orchestration_events
                 INDEXED BY idx_orchestration_events_agent_stream_sequence
               WHERE {stream} AND {kept}
                 AND sequence < (SELECT MAX(sequence) FROM orchestration_events WHERE {stream})
               ORDER BY sequence DESC
               LIMIT {PURGE_BATCH_SIZE}
             ) AND {STILL_DELETED}"
        ),
        thread_id,
    )?;
    // Settled requests can hold answers, feedback and titles. A failed one stays
    // as the marker that keeps a deleted thread's worktree, so only its text goes.
    run(format!(
        "DELETE FROM orchestration_v2_effect_outbox
         WHERE thread_id = ?1 AND status IN ('succeeded', 'cancelled') AND {STILL_DELETED}"
    ))?;
    run(format!(
        "UPDATE orchestration_v2_effect_outbox
         SET payload_json = CASE
           WHEN json_type(payload_json, '$.title') = 'text'
             THEN json_set(payload_json, '$.title', '{DELETED_TITLE}')
           ELSE json_remove(payload_json, '$.feedback', '$.answers')
         END,
           last_error = NULL
         WHERE thread_id = ?1 AND status = 'failed' AND {STILL_DELETED}"
    ))?;
    // Its v1 events then go with the imported-history prune, and no import
    // refills it.
    run(format!(
        "UPDATE orchestration_v2_legacy_imports SET transcript_imported_at = '{now}'
         WHERE thread_id = ?1 AND transcript_imported_at IS NULL AND {STILL_DELETED}"
    ))?;
    // Last, because the new title is what marks the purge as done.
    run(format!(
        "UPDATE projection_threads SET title = '{DELETED_TITLE}'
         WHERE thread_id = ?1 AND {STILL_DELETED}"
    ))?;
    run(format!(
        "UPDATE orchestration_v2_projection_threads
         SET title = '{DELETED_TITLE}', payload_json = {TOMBSTONE}
         WHERE thread_id = ?1 AND deleted_at IS NOT NULL"
    ))
}

/// `ScheduledTaskService.deleteForThread`: only tasks that still target it.
fn delete_scheduled_tasks(conn: &Connection, thread_id: &str) -> rusqlite::Result<()> {
    let transaction = conn.unchecked_transaction()?;
    transaction.execute(
        "DELETE FROM scheduled_task_webhook_deliveries
         WHERE task_id IN (SELECT task_id FROM scheduled_tasks WHERE thread_id = ?1)",
        params![thread_id],
    )?;
    transaction.execute(
        "DELETE FROM scheduled_tasks WHERE thread_id = ?1",
        params![thread_id],
    )?;
    transaction.commit()
}

/// Removes every file it can, then reports the first that stayed.
fn remove_files(folder: &Path, ids: &[String]) -> Result<(), String> {
    let mut failed = None;
    for id in ids {
        if let Err(error) = attachments::remove_stored(folder, id) {
            failed.get_or_insert_with(|| format!("Could not remove attachment {id}: {error}"));
        }
    }
    failed.map_or(Ok(()), Err)
}

async fn blocking(
    work: impl FnOnce() -> Result<(), String> + Send + 'static,
) -> Result<(), String> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| error.to_string())?
}

impl Inner {
    pub(super) async fn cleanup(&self, effect: &Effect) -> Result<(), String> {
        let thread_id = effect.thread_id.clone();
        match effect.effect_type.as_str() {
            "terminal.cleanup" => {
                // Both are tried, whichever fails.
                let terminals = self.resources.close_terminals(&thread_id).await;
                let devices = self.resources.close_devices(&thread_id).await;
                terminals.and(devices)
            }
            "preview.cleanup" => self.resources.close_previews(&thread_id).await,
            "attachment.cleanup" => {
                // Another message or answer may share a file, or a stale queued
                // edit may restore it.
                let referenced = if effect.payload["skipReferenced"] == true {
                    held::referenced(&self.reader(), &thread_id)
                        .map_err(|error| error.to_string())?
                } else {
                    HashSet::new()
                };
                let ids: Vec<String> = effect.payload["attachmentIds"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|id| id.as_str())
                    .filter(|id| !referenced.contains(*id))
                    .map(String::from)
                    .collect();
                let folder = self.attachments_dir.clone();
                blocking(move || remove_files(&folder, &ids)).await
            }
            "scheduled-tasks.cleanup" => {
                let writer = self.writer.clone();
                blocking(move || {
                    writer
                        .run(move |conn| delete_scheduled_tasks(conn, &thread_id))
                        .map_err(|error| error.to_string())?
                        .map_err(|error| error.to_string())
                })
                .await
            }
            "thread-content.purge" => {
                let writer = self.writer.clone();
                blocking(move || purge(&writer, &thread_id, &time::now_iso_utc())).await
            }
            other => Err(format!("{other} is not a cleanup effect")),
        }
    }
}
