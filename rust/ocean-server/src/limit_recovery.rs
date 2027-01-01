//! Threads stopped on a usage limit: arms their recovery and sends the resume at
//! the reset. Node's `UsageLimitRecoveryWorker.ts` and `usageLimitRecovery.ts`.

use std::{path::Path, sync::Arc, time::Duration};

use ocean_orchestrator::time::{format_iso_ms, parse_iso_utc_ms};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde_json::{Value, json};
use tokio::{sync::broadcast::error::RecvError, time::MissedTickBehavior};

use crate::{chat::Chat, state::AppState, writer::CommitNotice};

const TICK: Duration = Duration::from_secs(5);
/// A limit whose reset passed longer ago than this is not armed on its own.
const MAX_OVERDUE_ARM_MS: i64 = 24 * 60 * 60 * 1000;
/// Waits before retrying a resume the provider refused with no later reset.
const REFUSED_RESUME_MINUTES: [i64; 3] = [2, 5, 15];

/// The thread settings a sweep reads.
#[derive(Clone, Copy)]
struct Preferences {
    auto_resume: bool,
    snooze: bool,
}

/// A thread whose last run stopped on its usage limit.
struct Candidate {
    thread: Value,
    run_id: String,
    ended: Option<i64>,
    reset_at: Option<String>,
    /// The run whose refused resume this one was.
    refused_source: Option<String>,
}

pub fn start(state: &Arc<AppState>) {
    let Some(chat) = state.chat.clone() else {
        return;
    };
    let Some(db_path) = state.db_path.clone() else {
        return;
    };
    let mut commits = chat.writer.subscribe_commits();
    let mut changes = state.settings.subscribe_changes();
    let server = Arc::downgrade(state);
    tokio::spawn(async move {
        let mut ticks = tokio::time::interval(TICK);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        // Nothing can be due before the next reset unless something changed.
        let mut changed = true;
        let mut wake_at = None;
        loop {
            tokio::select! {
                notice = commits.recv() => match notice {
                    Ok(notice) => changed |= affects_recovery(&notice),
                    Err(RecvError::Lagged(_)) => changed = true,
                    Err(RecvError::Closed) => return,
                },
                Ok(_) | Err(RecvError::Lagged(_)) = changes.recv() => changed = true,
                _ = ticks.tick() => {
                    let now = now_ms();
                    if !changed && wake_at.is_none_or(|wake| now < wake) {
                        continue;
                    }
                    let Some(state) = server.upgrade() else {
                        return;
                    };
                    let settings = state.settings.snapshot().settings;
                    let preferences = Preferences {
                        auto_resume: settings["autoResumeLimitedThreads"] == true,
                        snooze: settings["snoozeLimitedThreads"] == true,
                    };
                    let (chat, db_path) = (chat.clone(), db_path.clone());
                    let swept = tokio::task::spawn_blocking(move || {
                        sweep(&chat, &db_path, preferences, now)
                    })
                    .await;
                    // A sweep that acted, or failed to, looks again on the next tick.
                    (changed, wake_at) = match swept {
                        Ok(Ok(None)) => (true, None),
                        Ok(Ok(Some(wake))) => (false, wake),
                        Ok(Err(error)) => {
                            eprintln!("limit recovery failed: {error}");
                            (true, None)
                        }
                        Err(_) => (true, None),
                    };
                }
            }
        }
    });
}

/// Events that can make a thread a candidate or change its command.
fn affects_recovery(notice: &CommitNotice) -> bool {
    notice.events.iter().any(|stored| {
        let kind = stored.event.event_type.as_str();
        kind.starts_with("thread.")
            || kind.starts_with("provider-session.")
            || matches!(
                kind,
                "run.created" | "run.updated" | "runtime-request.updated"
            )
            || (kind == "turn-item.updated" && stored.event.payload["type"] == "error")
    })
}

fn now_ms() -> i64 {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    since.map_or(0, |since| {
        i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
    })
}

/// Nothing when it acted; else when to look again, if anything is waiting.
fn sweep(
    chat: &Chat,
    db_path: &Path,
    preferences: Preferences,
    now: i64,
) -> Result<Option<Option<i64>>, String> {
    let failed = |error: rusqlite::Error| error.to_string();
    let reader =
        Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(failed)?;
    reader
        .busy_timeout(Duration::from_secs(5))
        .map_err(failed)?;
    let mut acted = false;
    for candidate in candidates(&reader, preferences, now).map_err(failed)? {
        let Some(command) = command_for(&candidate, preferences, now) else {
            continue;
        };
        acted = true;
        let command = if command["type"] == "thread.metadata.update" {
            match arm(&reader, command).map_err(failed)? {
                Some(command) => command,
                None => continue,
            }
        } else {
            command
        };
        if let Err(error) = chat.engine.dispatch(command) {
            eprintln!(
                "limit recovery for {}: {error}",
                candidate.thread["id"].as_str().unwrap_or_default()
            );
        }
    }
    if acted {
        return Ok(None);
    }
    wake_at(&reader, now).map(Some).map_err(failed)
}

/// `autoArmLimitRecovery`: what the sweep read may have been answered since.
fn arm(reader: &Connection, mut command: Value) -> rusqlite::Result<Option<Value>> {
    let thread: Option<String> = reader
        .query_row(
            "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id = ?1",
            params![command["threadId"].as_str()],
            |row| row.get(0),
        )
        .optional()?;
    let Some(thread) = thread.and_then(|json| serde_json::from_str::<Value>(&json).ok()) else {
        return Ok(None);
    };
    let held = &thread["limitRecovery"];
    let wanted = &command["limitRecovery"];
    if held["runId"] == wanted["runId"] && held["resetAt"] == wanted["resetAt"] {
        return Ok(None);
    }
    // An automatic arm never shortens a snooze the user chose.
    let time = |value: &Value| value.as_str().and_then(parse_iso_utc_ms);
    if time(&thread["snoozedUntil"])
        .zip(time(&wanted["resetAt"]))
        .is_some_and(|(until, reset)| until > reset)
    {
        command["limitRecovery"]["snooze"] = json!(false);
    }
    // A used receipt cannot restore an arm settlement rejected or cleared.
    let used: Option<i64> = reader
        .query_row(
            "SELECT 1 FROM orchestration_command_receipts WHERE command_id = ?1",
            params![command["commandId"].as_str()],
            |row| row.get(0),
        )
        .optional()?;
    if used.is_some() {
        command["commandId"] = json!(format!(
            "command:usage-limit-recovery:retry-arm:{}",
            uuid::Uuid::new_v4()
        ));
    }
    Ok(Some(command))
}

/// `limitRecoveryCommand`.
fn command_for(candidate: &Candidate, preferences: Preferences, now: i64) -> Option<Value> {
    let thread = &candidate.thread;
    let thread_id = thread["id"].as_str()?;
    let reset_at = candidate.reset_at.as_deref()?;
    let reset = parse_iso_utc_ms(reset_at)?;
    // An expired window reported with a fresh failure cannot start a retry loop.
    let updated = || thread["updatedAt"].as_str().and_then(parse_iso_utc_ms);
    if reset <= candidate.ended.or_else(updated)? {
        return None;
    }
    let identity = format!("{thread_id}:{}:{reset}", candidate.run_id);
    let recovery = &thread["limitRecovery"];
    let snoozed = thread["snoozedUntil"]
        .as_str()
        .and_then(parse_iso_utc_ms)
        .is_some_and(|until| until > now);
    if recovery["runId"] != candidate.run_id.as_str() || recovery["resetAt"] != reset_at {
        if now - reset > MAX_OVERDUE_ARM_MS {
            return None;
        }
        // A per-thread resume of the run a refused resume retries still applies.
        let resumes = preferences.auto_resume
            || (recovery["autoResume"] == true
                && recovery["runId"].as_str() == candidate.refused_source.as_deref());
        if !resumes && (!preferences.snooze || reset <= now) {
            return None;
        }
        return Some(json!({
            "type": "thread.metadata.update",
            "commandId": format!("limit-arm:{identity}"),
            "threadId": thread_id,
            "limitRecovery": {
                "runId": candidate.run_id,
                "resetAt": reset_at,
                "autoResume": resumes,
                "snooze": preferences.snooze && reset > now,
            },
        }));
    }
    if recovery["autoResume"] != true || reset > now || snoozed {
        return None;
    }
    let request = recovery["requestId"].as_str();
    let delivery = format!("{identity}:{}", request.unwrap_or("legacy"));
    let mut command = json!({
        "type": "message.dispatch",
        "commandId": format!("limit-resume:{delivery}"),
        "messageId": format!("limit-resume:{delivery}"),
        "threadId": thread_id,
        "usageLimitContinuationOfRunId": candidate.run_id,
        "text": "Continue where you left off.",
        "attachments": [],
        "dispatchMode": { "type": "start_immediately" },
        "createdBy": "agent",
        "creationSource": "server",
    });
    if let Some(request) = request {
        command["usageLimitRecoveryRequestId"] = json!(request);
    }
    Some(command)
}

const LATER_RESET: &str = "COALESCE(julianday(json_extract(item.payload_json, '$.failure.resetAt')) \
    > julianday(COALESCE(r.completed_at, r.requested_at)), 0)";

/// The refused resume `from` retried, when it was one too.
fn refused_source_of(run: &str, from: &str) -> String {
    format!(
        "LEFT JOIN orchestration_v2_projection_runs {run}
           ON {run}.run_id = json_extract({from}.payload_json, '$.usageLimitContinuationOfRunId')
           AND {run}.thread_id = t.thread_id
           AND {run}.status = 'failed'
           AND json_extract({run}.payload_json, '$.usageLimitContinuationOfRunId') IS NOT NULL
           AND COALESCE((
             SELECT json_extract(error.payload_json, '$.failure.class') = 'usage_limit'
               AND NOT COALESCE(julianday(json_extract(error.payload_json, '$.failure.resetAt'))
                 > julianday(COALESCE({run}.completed_at, {run}.requested_at)), 0)
             FROM orchestration_v2_projection_turn_items error
             WHERE error.thread_id = t.thread_id AND error.run_id = {run}.run_id
               AND error.type = 'error' AND error.status = 'failed'
               AND error.node_id IS json_extract({run}.payload_json, '$.rootNodeId')
             ORDER BY error.updated_at DESC, error.ordinal DESC, error.turn_item_id DESC
             LIMIT 1
           ), 0)"
    )
}

/// `getLimitRecoveryCandidates`.
fn candidates(
    reader: &Connection,
    preferences: Preferences,
    now: i64,
) -> rusqlite::Result<Vec<Candidate>> {
    let refused = format!(
        "(json_extract(r.payload_json, '$.usageLimitContinuationOfRunId') IS NOT NULL \
         AND NOT {LATER_RESET})"
    );
    let sql = format!(
        "SELECT t.payload_json, r.run_id, r.completed_at, r.requested_at,
           item.payload_json,
           json_extract(r.payload_json, '$.usageLimitContinuationOfRunId'),
           CASE WHEN {refused}
             THEN 1 + (c1.run_id IS NOT NULL) + (c2.run_id IS NOT NULL)
             ELSE 0
           END,
           (
             SELECT json_extract(session.payload_json, '$.lastError')
             FROM orchestration_v2_projection_provider_session_bindings binding
             CROSS JOIN orchestration_v2_projection_provider_sessions session
               ON session.provider_session_id = binding.provider_session_id
             WHERE binding.thread_id = t.thread_id
               AND session.provider_instance_id = t.provider_instance_id
             ORDER BY session.updated_at DESC, session.provider_session_id DESC
             LIMIT 1
           )
         FROM orchestration_v2_projection_threads t
         INNER JOIN orchestration_v2_projection_runs r ON r.run_id = (
           SELECT latest.run_id FROM orchestration_v2_projection_runs latest
           WHERE latest.thread_id = t.thread_id
             AND latest.status <> 'queued'
             AND NOT (
               latest.status = 'cancelled'
               AND json_extract(latest.payload_json, '$.startedAt') IS NULL
             )
           ORDER BY latest.completed_at IS NULL DESC, latest.completed_at DESC,
             latest.ordinal DESC, latest.run_id DESC
           LIMIT 1
         ) AND r.status = 'failed'
         INNER JOIN orchestration_v2_projection_turn_items item ON item.turn_item_id = (
           SELECT error.turn_item_id FROM orchestration_v2_projection_turn_items error
           WHERE error.thread_id = t.thread_id AND error.run_id = r.run_id
             AND error.type = 'error' AND error.status = 'failed'
             AND error.node_id IS json_extract(r.payload_json, '$.rootNodeId')
           ORDER BY error.updated_at DESC, error.ordinal DESC, error.turn_item_id DESC
           LIMIT 1
         )
         {c1}
         {c2}
         {c3}
         WHERE t.deleted_at IS NULL
           AND t.provider_instance_id = r.provider_instance_id
           AND t.thread_id IN (
             SELECT failure.thread_id FROM orchestration_v2_projection_turn_items failure
             WHERE failure.type = 'error' AND failure.status = 'failed'
               AND CASE WHEN json_valid(failure.payload_json) THEN
                 json_extract(failure.payload_json, '$.failure.class') = 'usage_limit'
                 ELSE 0 END
           )
           AND json_valid(item.payload_json)
           AND json_extract(item.payload_json, '$.failure.class') = 'usage_limit'
           AND ({LATER_RESET} OR ({refused} AND c3.run_id IS NULL))
           AND t.archived_at IS NULL
           AND json_extract(t.payload_json, '$.settledOverride') IS NOT 'settled'
           AND (
             (
               json_extract(t.payload_json, '$.limitRecovery.runId') IS r.run_id
               AND (
                 json_extract(t.payload_json, '$.limitRecovery.resetAt')
                   IS json_extract(item.payload_json, '$.failure.resetAt')
                 OR NOT {LATER_RESET}
               )
               AND json_extract(t.payload_json, '$.limitRecovery.autoResume') = 1
               AND julianday(json_extract(t.payload_json, '$.limitRecovery.resetAt')) <= julianday(?1)
               AND (
                 json_extract(t.payload_json, '$.snoozedUntil') IS NULL
                 OR julianday(json_extract(t.payload_json, '$.snoozedUntil')) <= julianday(?1)
               )
             )
             OR (
               (
                 json_extract(t.payload_json, '$.limitRecovery.runId') IS NOT r.run_id
                 OR (
                   json_extract(t.payload_json, '$.limitRecovery.resetAt')
                     IS NOT json_extract(item.payload_json, '$.failure.resetAt')
                   AND {LATER_RESET}
                 )
               )
               AND (
                 ?2
                 OR (?3 AND julianday(json_extract(item.payload_json, '$.failure.resetAt')) > julianday(?1))
                 OR (
                   {refused}
                   AND json_extract(t.payload_json, '$.limitRecovery.runId')
                     IS json_extract(r.payload_json, '$.usageLimitContinuationOfRunId')
                   AND json_extract(t.payload_json, '$.limitRecovery.autoResume') = 1
                 )
               )
               -- A subagent of a settled, archived or deleted parent is abandoned work.
               AND NOT EXISTS (
                 SELECT 1 FROM orchestration_v2_projection_threads parent
                 WHERE json_extract(t.payload_json, '$.lineage.relationshipToParent') = 'subagent'
                   AND parent.thread_id = json_extract(t.payload_json, '$.lineage.parentThreadId')
                   AND (
                     json_extract(parent.payload_json, '$.settledOverride') = 'settled'
                     OR json_extract(parent.payload_json, '$.archivedAt') IS NOT NULL
                     OR parent.deleted_at IS NOT NULL
                   )
               )
             )
           )
           AND NOT EXISTS (
             SELECT 1 FROM orchestration_v2_projection_runtime_requests request
             WHERE request.thread_id = t.thread_id AND request.status = 'pending'
           )
         ORDER BY t.thread_id",
        c1 = refused_source_of("c1", "r"),
        c2 = refused_source_of("c2", "c1"),
        c3 = refused_source_of("c3", "c2"),
    );
    let mut statement = reader.prepare(&sql)?;
    let rows = statement.query_map(
        params![
            format_iso_ms(now),
            preferences.auto_resume,
            preferences.snooze
        ],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, Option<String>>(7)?,
            ))
        },
    )?;
    let mut found = Vec::new();
    for row in rows {
        let (thread, run_id, completed, requested, item, source, refusals, session_error) = row?;
        let (Ok(thread), Ok(item)) = (
            serde_json::from_str::<Value>(&thread),
            serde_json::from_str::<Value>(&item),
        ) else {
            continue;
        };
        let failure = &item["failure"];
        // A session error other than the failure's own message hides the limit.
        if session_error.is_some_and(|error| failure["message"] != error.as_str()) {
            continue;
        }
        let ended = completed
            .or(requested)
            .as_deref()
            .and_then(parse_iso_utc_ms);
        let refused_source = source.filter(|_| refusals > 0);
        let reset_at = match &refused_source {
            Some(_) => REFUSED_RESUME_MINUTES
                .get(usize::try_from(refusals - 1).unwrap_or(usize::MAX))
                .zip(ended)
                .map(|(minutes, ended)| format_iso_ms(ended + minutes * 60_000)),
            None => failure["resetAt"].as_str().map(str::to_string),
        };
        found.push(Candidate {
            thread,
            run_id,
            ended,
            reset_at,
            refused_source,
        });
    }
    Ok(found)
}

/// `getLimitRecoveryWakeAt`: the next reset or snooze end of an armed thread.
fn wake_at(reader: &Connection, now: i64) -> rusqlite::Result<Option<i64>> {
    let mut statement = reader.prepare(
        "SELECT json_extract(payload_json, '$.limitRecovery.resetAt'),
                json_extract(payload_json, '$.snoozedUntil')
         FROM orchestration_v2_projection_threads
         WHERE deleted_at IS NULL
           AND CASE WHEN json_valid(payload_json)
             THEN json_extract(payload_json, '$.limitRecovery.autoResume') END = 1",
    )?;
    let rows = statement.query_map([], |row| {
        Ok([
            row.get::<_, Option<String>>(0)?,
            row.get::<_, Option<String>>(1)?,
        ])
    })?;
    let mut next: Option<i64> = None;
    for row in rows {
        for at in row?.iter().flatten().filter_map(|at| parse_iso_utc_ms(at)) {
            if at > now && next.is_none_or(|next| at < next) {
                next = Some(at);
            }
        }
    }
    Ok(next)
}
