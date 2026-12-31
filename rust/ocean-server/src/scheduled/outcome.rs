//! A dispatch is recorded once accepted, but its turn can still fail, so the
//! run is followed until it ends (`recordRunOutcome`). What is followed is
//! stored, so it is followed again after a restart.

use std::collections::HashSet;

use jiff::Timestamp;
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
/// Matches `MAX_OVERDUE_ARM_MS` in `usageLimitRecovery.ts` (24 hours).
const MAX_OVERDUE_ARM_MS: i64 = 24 * 60 * 60 * 1000;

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

fn clear_held_warning(
    conn: &Connection,
    run: &Followed,
    from_continuation: bool,
) -> rusqlite::Result<bool> {
    if from_continuation {
        conn.execute(
            "UPDATE scheduled_tasks SET last_run_status = 'succeeded', last_run_error = NULL
             WHERE task_id = ?1 AND last_run_at = ?2 AND pending_outcome_message_id = ?3
               AND last_run_status = 'failed'",
            params![run.task_id, run.started_at, run.message_id],
        )
        .map(|changed| changed > 0)
    } else {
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
}

fn is_unsent_cancelled_retry(candidate: &Value) -> bool {
    candidate["status"] == "cancelled"
        && candidate["startedAt"].is_null()
        && (!candidate["usageLimitContinuationOfRunId"].is_null()
            || !candidate["manualContinuationOfRunId"].is_null())
}

fn follow_continuation<'a>(start: &'a Value, runs: &'a [Value]) -> &'a Value {
    let mut ordered: Vec<&Value> = runs.iter().collect();
    ordered.sort_by_key(|run| run["ordinal"].as_i64().unwrap_or(0));
    let mut active = start;
    let mut seen: HashSet<&str> = HashSet::new();
    if let Some(id) = start["id"].as_str() {
        seen.insert(id);
    }
    loop {
        let active_id = active["id"].as_str();
        let active_failed = active["status"] == "failed";
        let next = ordered.iter().copied().find(|candidate| {
            let cid = candidate["id"].as_str();
            cid.is_some_and(|id| !seen.contains(id))
                && !is_unsent_cancelled_retry(candidate)
                && (candidate["restartContinuationOfRunId"].as_str() == active_id
                    || candidate["usageLimitContinuationOfRunId"].as_str() == active_id
                    || (active_failed
                        && candidate["manualContinuationOfRunId"].as_str() == active_id))
        });
        match next {
            Some(next) => {
                if let Some(id) = next["id"].as_str() {
                    seen.insert(id);
                }
                active = next;
            }
            None => return active,
        }
    }
}

fn run_ran_after(left: &Value, right: &Value) -> bool {
    let left_at = left["startedAt"]
        .as_str()
        .or_else(|| left["completedAt"].as_str());
    let right_at = right["startedAt"]
        .as_str()
        .or_else(|| right["completedAt"].as_str());
    match (left_at, right_at) {
        (Some(l), Some(r)) if l != r => l > r,
        _ => left["ordinal"].as_i64().unwrap_or(0) > right["ordinal"].as_i64().unwrap_or(0),
    }
}

fn latest_executed_run(runs: &[Value]) -> Option<&Value> {
    let mut latest: Option<&Value> = None;
    for run in runs {
        if run["status"] == "queued" {
            continue;
        }
        if run["status"] == "cancelled" && run["startedAt"].is_null() {
            continue;
        }
        if latest.is_none_or(|prev| run_ran_after(run, prev)) {
            latest = Some(run);
        }
    }
    latest
}

fn usage_limit_continuation_chain<'a>(run: &'a Value, runs: &'a [Value]) -> Vec<&'a Value> {
    let mut chain = vec![run];
    let mut current = run;
    while chain.len() <= 3 {
        let Some(source_id) = current["usageLimitContinuationOfRunId"].as_str() else {
            break;
        };
        let Some(prev) = runs.iter().find(|c| c["id"].as_str() == Some(source_id)) else {
            break;
        };
        chain.push(prev);
        current = prev;
    }
    chain
}

fn parse_ms(value: &Value) -> Option<i64> {
    value
        .as_str()
        .and_then(|s| s.parse::<Timestamp>().ok())
        .map(|ts| ts.as_millisecond())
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

/// The message, failure class, and reset time of the run's own root error, newest first.
fn root_failure_info(
    items: &[Value],
    run: &Value,
) -> Option<(String, Option<String>, Option<String>)> {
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
        .and_then(|item| {
            let message = item["failure"]["message"].as_str()?.to_string();
            let class = item["failure"]["class"].as_str().map(String::from);
            let reset_at = item["failure"]["resetAt"].as_str().map(String::from);
            Some((message, class, reset_at))
        })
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
        let Some(thread) = thread.filter(|thread| thread["deletedAt"].is_null()) else {
            return ended(false);
        };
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
        // Follow restart, usage-limit, and failed-run manual continuations.
        let run = follow_continuation(current, &runs);
        let status = run["status"].as_str().unwrap_or_default();
        let id = run["id"].as_str().unwrap_or_default();
        let is_continuation = id != run_id;
        let continuing = terminal(status)
            && unsettled_effect(conn, &format!("effect:restart-continuation:{id}"))?;
        if !terminal(status) || continuing {
            let queued = status == "queued";
            let marked = mark_queued(conn, followed, queued)?;
            let cleared = !queued && clear_held_warning(conn, followed, is_continuation)?;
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
            let cleared = clear_held_warning(conn, followed, is_continuation)?;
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
        let failure = root_failure_info(&items, run);
        let failure_class = failure.as_ref().and_then(|(_, class, _)| class.clone());
        let failure_reset = failure.as_ref().and_then(|(_, _, reset)| reset.clone());
        let error = failure.map(|(message, _, _)| message).unwrap_or_else(|| {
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
        let failed = if is_continuation {
            conn.execute(
                "UPDATE scheduled_tasks
                 SET last_run_status = 'failed', last_run_error = ?1, last_run_queued = 0
                 WHERE task_id = ?2 AND last_run_at = ?3 AND pending_outcome_message_id = ?4
                   AND (last_run_status = 'succeeded'
                     OR (last_run_status = 'failed' AND last_run_error = ?5)
                     OR (last_run_status = 'failed' AND last_run_error IS NOT ?1))",
                params![
                    error,
                    followed.task_id,
                    followed.started_at,
                    followed.message_id,
                    HELD_OCCURRENCE_ERROR
                ],
            )? > 0
        } else {
            conn.execute(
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
            )? > 0
        };
        let unqueued = !failed && mark_queued(conn, followed, false)?;
        // Usage-limit recovery continues the thread in a new run; keep following until it settles.
        if status == "failed"
            && !undelivered
            && failure_class.as_deref() == Some("usage_limit")
            && latest_executed_run(&runs).is_some_and(|latest| latest["id"] == run["id"])
        {
            let armed = thread["limitRecovery"]["runId"].as_str() == Some(id)
                && thread["limitRecovery"]["autoResume"] == true;
            let reset_ms = failure_reset
                .as_deref()
                .and_then(|s| s.parse::<Timestamp>().ok())
                .map(|ts| ts.as_millisecond())
                .or_else(|| {
                    usage_limit_continuation_chain(run, &runs)
                        .into_iter()
                        .find_map(|c| {
                            root_failure_info(&items, c)
                                .and_then(|(_, _, reset)| reset)
                                .and_then(|s| s.parse::<Timestamp>().ok())
                                .map(|ts| ts.as_millisecond())
                        })
                });
            let anchor_ms = reset_ms
                .or_else(|| parse_ms(&run["completedAt"]))
                .or_else(|| parse_ms(&run["requestedAt"]))
                .unwrap_or(0);
            if armed || anchor_ms + MAX_OVERDUE_ARM_MS >= self.now() {
                return Ok(Outcome::Waiting {
                    changed: failed || unqueued,
                });
            }
        }
        ended(failed || unqueued)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn follow_continuation_skips_unsent_cancelled_retry_and_follows_usage_limit() {
        let r1 = json!({
            "id": "r1",
            "ordinal": 1,
            "status": "failed",
            "startedAt": "2026-10-19T10:00:00Z",
        });
        let r2_cancelled = json!({
            "id": "r2",
            "ordinal": 2,
            "status": "cancelled",
            "startedAt": Value::Null,
            "usageLimitContinuationOfRunId": "r1",
        });
        let r3 = json!({
            "id": "r3",
            "ordinal": 3,
            "status": "completed",
            "startedAt": "2026-10-19T11:00:00Z",
            "usageLimitContinuationOfRunId": "r1",
        });
        let runs = vec![r1.clone(), r2_cancelled, r3];
        assert_eq!(follow_continuation(&r1, &runs)["id"], "r3");
    }

    #[test]
    fn follow_continuation_follows_manual_retry_only_after_failure() {
        let failed = json!({ "id": "r1", "ordinal": 1, "status": "failed" });
        let retry = json!({
            "id": "r2",
            "ordinal": 2,
            "status": "completed",
            "startedAt": "2026-10-19T11:00:00Z",
            "manualContinuationOfRunId": "r1",
        });
        assert_eq!(
            follow_continuation(&failed, &[failed.clone(), retry.clone()])["id"],
            "r2"
        );

        let ok = json!({ "id": "r1", "ordinal": 1, "status": "completed" });
        assert_eq!(follow_continuation(&ok, &[ok.clone(), retry])["id"], "r1");
    }

    #[test]
    fn clear_held_warning_clears_any_failed_error_only_for_continuation() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE scheduled_tasks (
                task_id TEXT PRIMARY KEY,
                last_run_at TEXT,
                pending_outcome_message_id TEXT,
                last_run_status TEXT,
                last_run_error TEXT
            );
            INSERT INTO scheduled_tasks VALUES ('t1', '2026-10-19T10:00:00Z', 'm1', 'failed', 'usage limit hit');",
        )
        .unwrap();
        let followed = Followed {
            task_id: "t1".into(),
            started_at: "2026-10-19T10:00:00Z".into(),
            thread_id: "th1".into(),
            message_id: "m1".into(),
        };
        assert!(!clear_held_warning(&conn, &followed, false).unwrap());
        assert!(clear_held_warning(&conn, &followed, true).unwrap());
    }
}
