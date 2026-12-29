//! A dispatch is recorded once accepted, but its turn can still fail, so the
//! run is followed until it ends (`recordRunOutcome`). What is followed is
//! stored, so it is followed again after a restart.

use rusqlite::{Connection, params};
use serde_json::Value;

use super::{
    ScheduledTasks, TaskError, lock,
    run::{HELD_OCCURRENCE_ERROR, unsettled_effect, unsettled_steers},
    store,
};

/// How long a finished run may still show a steer as unread before the steer
/// counts as never delivered.
const UNREAD_GRACE_MS: i64 = 30_000;

/// The run being followed.
#[derive(Clone)]
struct Followed {
    task_id: String,
    started_at: String,
    thread_id: String,
    message_id: String,
}

enum Outcome {
    /// Nothing more is coming; `changed` says whether a list shows it.
    Ended {
        changed: bool,
    },
    Waiting {
        changed: bool,
    },
}

fn terminal(status: &str) -> bool {
    matches!(
        status,
        "completed" | "failed" | "cancelled" | "interrupted" | "rolled_back"
    )
}

/// The task reads as queued while its message waits in a queued run.
fn mark_queued(conn: &Connection, run: &Followed, queued: bool) -> rusqlite::Result<bool> {
    conn.execute(
        "UPDATE scheduled_tasks SET last_run_queued = ?1
         WHERE task_id = ?2 AND last_run_at = ?3 AND pending_outcome_message_id = ?4
           AND last_run_queued != ?1",
        params![queued, run.task_id, run.started_at, run.message_id],
    )
    .map(|changed| changed > 0)
}

fn clear_held_warning(conn: &Connection, run: &Followed) -> rusqlite::Result<bool> {
    conn.execute(
        "UPDATE scheduled_tasks SET last_run_status = 'succeeded', last_run_error = NULL
         WHERE task_id = ?1 AND last_run_at = ?2 AND pending_outcome_message_id = ?3
           AND last_run_status = 'failed' AND last_run_error = ?4",
        params![
            run.task_id,
            run.started_at,
            run.message_id,
            HELD_OCCURRENCE_ERROR
        ],
    )
    .map(|changed| changed > 0)
}

fn finish(conn: &Connection, run: &Followed) -> rusqlite::Result<bool> {
    conn.execute(
        "UPDATE scheduled_tasks
         SET pending_outcome_thread_id = NULL, pending_outcome_message_id = NULL
         WHERE task_id = ?1 AND pending_outcome_message_id = ?2",
        params![run.task_id, run.message_id],
    )
    .map(|changed| changed > 0)
}

/// The message of the run's own root error, newest first.
fn root_failure(items: &[Value], run: &Value) -> Option<String> {
    if run["status"] != "failed" {
        return None;
    }
    items
        .iter()
        .filter(|item| {
            item["type"] == "error"
                && item["status"] == "failed"
                && item["runId"] == run["id"]
                && item["nodeId"] == run["rootNodeId"]
        })
        .max_by_key(|item| {
            (
                item["updatedAt"].as_str().map(String::from),
                item["ordinal"].as_i64(),
                item["id"].as_str().map(String::from),
            )
        })
        .and_then(|item| item["failure"]["message"].as_str().map(String::from))
}

impl ScheduledTasks {
    pub fn check_outcomes(&self) {
        let ids = self.database(
            TaskError::new("Could not read the runs being followed."),
            |conn| {
                conn.prepare(
                    "SELECT task_id FROM scheduled_tasks
                     WHERE pending_outcome_message_id IS NOT NULL AND last_run_at IS NOT NULL",
                )?
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()
            },
        );
        for id in ids.unwrap_or_default() {
            self.check_outcome(&id);
        }
    }

    /// Records what has happened to a task's last run since it was sent.
    pub(crate) fn check_outcome(&self, task_id: &str) {
        let service = self.clone();
        let id = task_id.to_string();
        let checked = self.database(
            TaskError::of(task_id, "Could not record scheduled run outcome"),
            move |conn| {
                let tx = store::begin(conn)?;
                let Some(row) = store::find(&tx, &id)? else {
                    return Ok(false);
                };
                let (Some(started_at), Some(thread_id), Some(message_id)) = (
                    row.last_run_at,
                    row.pending_outcome_thread_id,
                    row.pending_outcome_message_id,
                ) else {
                    return Ok(false);
                };
                let run = Followed {
                    task_id: row.task_id,
                    started_at,
                    thread_id,
                    message_id,
                };
                let changed = match service.follow(&tx, &run)? {
                    Outcome::Waiting { changed } => changed,
                    Outcome::Ended { changed } => {
                        lock(&service.inner.unread).remove(&run.task_id);
                        finish(&tx, &run)? || changed
                    }
                };
                tx.commit()?;
                Ok(changed)
            },
        );
        if checked.unwrap_or(false) {
            self.changed();
        }
    }

    fn follow(&self, conn: &Connection, followed: &Followed) -> rusqlite::Result<Outcome> {
        let ended = |changed| Ok(Outcome::Ended { changed });
        let thread_id = followed.thread_id.as_str();
        let thread = store::thread(conn, thread_id)?;
        if thread.is_none_or(|thread| !thread["deletedAt"].is_null()) {
            return ended(false);
        }
        let message = store::record(
            conn,
            "orchestration_v2_projection_messages",
            "message_id",
            &followed.message_id,
        )?;
        let run_id = message
            .as_ref()
            .and_then(|message| message["runId"].as_str());
        let Some(run_id) = run_id else {
            return ended(mark_queued(conn, followed, false)?);
        };
        let runs = store::records(conn, "orchestration_v2_projection_runs", thread_id)?;
        let Some(current) = runs.iter().find(|run| run["id"] == run_id) else {
            return ended(false);
        };
        // A restart's continuation carries the run on.
        let mut run = current;
        for _ in 0..runs.len() {
            match runs
                .iter()
                .find(|next| next["restartContinuationOfRunId"] == run["id"])
            {
                Some(next) => run = next,
                None => break,
            }
        }
        let status = run["status"].as_str().unwrap_or_default();
        let id = run["id"].as_str().unwrap_or_default();
        let continuing = terminal(status)
            && unsettled_effect(conn, &format!("effect:restart-continuation:{id}"))?;
        if !terminal(status) || continuing {
            let queued = status == "queued";
            let marked = mark_queued(conn, followed, queued)?;
            let cleared = !queued && clear_held_warning(conn, followed)?;
            return Ok(Outcome::Waiting {
                changed: marked || cleared,
            });
        }
        // A message steered into another run's turn is settled once delivered.
        let mut undelivered = false;
        if current["userMessageId"] != followed.message_id.as_str() {
            if unsettled_steers(conn, thread_id, &followed.message_id)?
                || unsettled_effect(conn, &format!("effect:checkpoint.capture:{run_id}"))?
            {
                return Ok(Outcome::Waiting { changed: false });
            }
            let items = store::records(conn, "orchestration_v2_projection_turn_items", thread_id)?;
            let unread = items.iter().any(|item| {
                item["type"] == "user_message"
                    && item["status"] == "pending"
                    && item["messageId"] == followed.message_id.as_str()
                    && (item["runId"] == run_id || item["runId"] == id)
            });
            if unread {
                let now = self.now();
                let since = *lock(&self.inner.unread)
                    .entry(followed.task_id.clone())
                    .or_insert(now);
                if now - since < UNREAD_GRACE_MS {
                    return Ok(Outcome::Waiting { changed: false });
                }
                undelivered = true;
            }
        }
        if status == "completed" && !undelivered {
            let cleared = clear_held_warning(conn, followed)?;
            let unqueued = mark_queued(conn, followed, false)?;
            // A one-time task whose turn completed at or after its time is
            // spent. A paused one also has no next run, so that proves nothing.
            let spent = conn.execute(
                "DELETE FROM scheduled_tasks
                 WHERE task_id = ?1 AND last_run_at = ?2 AND pending_outcome_message_id = ?3
                   AND last_run_status = 'succeeded' AND next_run_at IS NULL
                   AND json_extract(schedule_json, '$.type') = 'once'
                   AND julianday(last_run_at) >= julianday(json_extract(schedule_json, '$.runAt'))",
                params![followed.task_id, followed.started_at, followed.message_id],
            )? > 0;
            if spent {
                for table in [
                    "scheduled_task_webhook_pending",
                    "scheduled_task_webhook_replay_keys",
                ] {
                    conn.execute(
                        &format!("DELETE FROM {table} WHERE task_id = ?1"),
                        [&followed.task_id],
                    )?;
                }
            }
            return ended(cleared || unqueued || spent);
        }
        // A cancelled queued run never delivered its message, so it failed too.
        let items = store::records(conn, "orchestration_v2_projection_turn_items", thread_id)?;
        let error = root_failure(&items, run).unwrap_or_else(|| {
            match status {
                "completed" => "The turn ended without reading this prompt.",
                "failed" => "The run failed.",
                "interrupted" => "The run was stopped.",
                "cancelled" => "The run was cancelled.",
                _ => "The run was rolled back.",
            }
            .to_string()
        });
        // Clears Queued in the same write, so no read sees it succeeded.
        let failed = conn.execute(
            "UPDATE scheduled_tasks
             SET last_run_status = 'failed', last_run_error = ?1, last_run_queued = 0
             WHERE task_id = ?2 AND last_run_at = ?3 AND pending_outcome_message_id = ?4
               AND (last_run_status = 'succeeded'
                 OR (last_run_status = 'failed' AND last_run_error = ?5))",
            params![
                error,
                followed.task_id,
                followed.started_at,
                followed.message_id,
                HELD_OCCURRENCE_ERROR
            ],
        )? > 0;
        let unqueued = !failed && mark_queued(conn, followed, false)?;
        ended(failed || unqueued)
    }
}
