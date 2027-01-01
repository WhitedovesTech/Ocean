//! The effect outbox, ported statement for statement from `EffectOutbox.ts`.
//! Both servers read and write these rows, so the claim order, the statuses and
//! the recovery rules must be identical.

use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, Row, params, params_from_iter};
use serde_json::Value;
use tokio::time::MissedTickBehavior;

use crate::{state::AppState, time};

/// Failed rows are kept; they preserve a deleted thread's worktree.
const SETTLED_RETENTION_MS: i64 = 7 * 24 * 60 * 60 * 1000;
const PRUNE_BATCH_SIZE: usize = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Lane {
    Control,
    Turns,
    Titles,
    Housekeeping,
}

impl Lane {
    pub const ALL: [Lane; 4] = [Lane::Control, Lane::Turns, Lane::Titles, Lane::Housekeeping];

    pub fn name(self) -> &'static str {
        match self {
            Lane::Control => "control",
            Lane::Turns => "turns",
            Lane::Titles => "titles",
            Lane::Housekeeping => "housekeeping",
        }
    }

    pub fn from_name(name: &str) -> Option<Lane> {
        Lane::ALL.into_iter().find(|lane| lane.name() == name)
    }
}

/// Every effect type, its lane, and whether it may run again after the process
/// that claimed it died. The others are bound to that process.
pub const EFFECT_TYPES: [(&str, Lane, bool); 18] = [
    ("provider-runtime.continue", Lane::Turns, true),
    ("provider-session.detach", Lane::Control, true),
    (
        "provider-session.apply-model-selection",
        Lane::Control,
        false,
    ),
    ("provider-session.apply-thread-title", Lane::Control, false),
    ("provider-turn.start", Lane::Turns, false),
    ("provider-turn.interrupt", Lane::Control, false),
    ("provider-turn.steer", Lane::Turns, false),
    ("provider-turn.restart", Lane::Turns, false),
    ("runtime-request.respond", Lane::Control, false),
    ("provider-thread.rollback", Lane::Housekeeping, true),
    ("checkpoint.capture", Lane::Housekeeping, true),
    ("scheduled-tasks.cleanup", Lane::Housekeeping, true),
    ("terminal.cleanup", Lane::Housekeeping, true),
    ("preview.cleanup", Lane::Housekeeping, true),
    ("attachment.cleanup", Lane::Housekeeping, true),
    ("thread-content.purge", Lane::Housekeeping, true),
    ("thread-title.generate", Lane::Titles, true),
    ("delegated-tasks.stop", Lane::Control, true),
];

pub fn is_replay_safe(effect_type: &str) -> bool {
    EFFECT_TYPES
        .iter()
        .any(|(name, _, safe)| *name == effect_type && *safe)
}

/// The required fields of each request. A row that lacks them came from a build
/// with another shape and is failed rather than run.
fn required_fields(effect_type: &str) -> Option<&'static [&'static str]> {
    Some(match effect_type {
        "provider-runtime.continue" => &["sourceRunId"],
        "provider-session.detach" => &["providerSessionId"],
        "provider-session.apply-model-selection" => {
            &["providerSessionId", "providerThreadId", "modelSelection"]
        }
        "provider-session.apply-thread-title" => &["title"],
        "provider-turn.start" => &["runId"],
        "provider-turn.interrupt" => &["providerSessionId", "providerThreadId", "providerTurnId"],
        "provider-turn.steer" => &[
            "providerSessionId",
            "providerThreadId",
            "providerTurnId",
            "messageId",
        ],
        "provider-turn.restart" => &[
            "providerSessionId",
            "providerThreadId",
            "providerTurnId",
            "interruptedAttemptId",
            "runId",
        ],
        "runtime-request.respond" => &["providerSessionId", "requestId"],
        "provider-thread.rollback" => &["providerThreadId", "checkpointId", "scopeId"],
        "checkpoint.capture" => &["runId", "scopeId"],
        "scheduled-tasks.cleanup"
        | "terminal.cleanup"
        | "preview.cleanup"
        | "thread-content.purge"
        | "delegated-tasks.stop" => &[],
        "attachment.cleanup" => &["attachmentIds"],
        "thread-title.generate" => &["kind"],
        _ => return None,
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct Effect {
    pub effect_id: String,
    pub command_id: String,
    pub thread_id: String,
    pub effect_type: String,
    pub payload: Value,
    pub status: String,
    pub attempt_count: i64,
    pub available_at: String,
    pub lease_owner: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub completed_at: Option<String>,
    pub last_error: Option<String>,
}

impl Effect {
    /// Whether this build can run the row's request.
    pub fn is_readable(&self) -> bool {
        self.payload["type"].as_str() == Some(self.effect_type.as_str())
            && required_fields(&self.effect_type)
                .is_some_and(|fields| fields.iter().all(|field| !self.payload[*field].is_null()))
    }
}

pub struct NewEffect {
    pub effect_id: String,
    pub command_id: String,
    pub thread_id: String,
    /// The request, with its `type`.
    pub payload: Value,
    pub available_at_ms: Option<i64>,
}

#[derive(Debug, Clone, Default)]
pub enum DelegateFilter {
    #[default]
    None,
    /// Only work a person or a root thread started.
    Foreground,
    /// Skip delegated work for these provider instance and model pairs.
    Blocked(Vec<(String, Option<String>)>),
}

#[derive(Debug, Clone, Default)]
pub struct ClaimOptions {
    pub lane: Option<Lane>,
    pub delegate_filter: DelegateFilter,
    pub exclude_restart_continuations: bool,
    /// Types this server has no executor for. They are never claimed, and they
    /// still hold back later effects of their thread.
    pub unsupported: Vec<String>,
}

/// Effects that only tidy up after a thread.
const CLEANUP_TYPES: [&str; 5] = [
    "terminal.cleanup",
    "preview.cleanup",
    "attachment.cleanup",
    "scheduled-tasks.cleanup",
    "thread-content.purge",
];

fn iso(ms: i64) -> String {
    let ms = ms.max(0) as u64;
    time::format_iso_utc(ms / 1000, (ms % 1000) as u32)
}

const COLUMNS: &str = "effect_id, command_id, thread_id, effect_type, payload_json, status, \
    attempt_count, available_at, lease_owner, created_at, updated_at, completed_at, last_error";

fn effect_from_row(row: &Row<'_>) -> rusqlite::Result<Effect> {
    let payload: String = row.get(4)?;
    Ok(Effect {
        effect_id: row.get(0)?,
        command_id: row.get(1)?,
        thread_id: row.get(2)?,
        effect_type: row.get(3)?,
        payload: serde_json::from_str(&payload).unwrap_or(Value::Null),
        status: row.get(5)?,
        attempt_count: row.get(6)?,
        available_at: row.get(7)?,
        lease_owner: row.get(8)?,
        created_at: row.get(9)?,
        updated_at: row.get(10)?,
        completed_at: row.get(11)?,
        last_error: row.get(12)?,
    })
}

fn quoted_list(values: impl IntoIterator<Item = impl AsRef<str>>) -> String {
    values
        .into_iter()
        .map(|value| format!("'{}'", value.as_ref().replace('\'', "''")))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Retry backoff must block later effects so turns cannot race a pending
/// rollback. Parameters are appended to `args`.
fn claimable_predicate(
    options: &ClaimOptions,
    available_before: Option<&str>,
    args: &mut Vec<String>,
) -> String {
    let mut sql = String::new();
    match available_before {
        Some(now) => {
            args.push(now.to_string());
            sql.push_str(&format!("candidate.available_at <= ?{}", args.len()));
        }
        None => sql.push_str("1 = 1"),
    }
    sql.push_str(" AND candidate.status = 'pending'");

    let blocked = match &options.delegate_filter {
        DelegateFilter::None => None,
        DelegateFilter::Foreground => Some("1 = 1".to_string()),
        DelegateFilter::Blocked(pairs) => {
            args.push(
                Value::from_iter(pairs.iter().map(|(instance, model)| {
                    Value::Array(vec![
                        Value::from(instance.clone()),
                        model.clone().map_or(Value::Null, Value::from),
                    ])
                }))
                .to_string(),
            );
            Some(format!(
                "(EXISTS (
                    SELECT 1 FROM json_each(?{}) block
                    WHERE block.value ->> 0 = r.provider_instance_id
                      AND (block.value ->> 1 IS NULL OR block.value ->> 1 = json_extract(r.payload_json, '$.modelSelection.model'))
                  )
                    OR (r.provider_instance_id, json_extract(r.payload_json, '$.modelSelection.model')) IN (
                    SELECT busy.provider_instance_id, json_extract(busy.payload_json, '$.modelSelection.model')
                    FROM orchestration_v2_effect_outbox running
                    JOIN orchestration_v2_projection_runs busy ON busy.run_id = json_extract(running.payload_json, '$.runId')
                    WHERE running.status = 'running' AND running.effect_type IN ('provider-turn.start', 'provider-turn.restart')
                      AND busy.status = 'starting'
                  ))",
                args.len()
            ))
        }
    };
    if let Some(blocked) = blocked {
        sql.push_str(&format!(
            " AND NOT EXISTS (
                SELECT 1 FROM orchestration_v2_projection_runs r
                JOIN orchestration_v2_projection_threads t ON t.thread_id = r.thread_id
                JOIN orchestration_v2_projection_messages m
                  ON m.message_id = json_extract(r.payload_json, '$.userMessageId')
                WHERE candidate.effect_type IN ('provider-turn.start', 'provider-turn.restart')
                  AND r.run_id = json_extract(candidate.payload_json, '$.runId')
                  AND {blocked}
                  AND json_extract(m.payload_json, '$.createdBy') = 'agent'
                  AND (json_extract(t.payload_json, '$.lineage.relationshipToParent') = 'subagent'
                    OR json_extract(t.payload_json, '$.delegatedFrom') IS NOT NULL)
              )"
        ));
    }

    match options.lane {
        None => {}
        // Also claims types this build does not know (after a downgrade) so
        // they fail as unreadable.
        Some(Lane::Housekeeping) => {
            let others = EFFECT_TYPES
                .iter()
                .filter(|(_, lane, _)| *lane != Lane::Housekeeping)
                .map(|(name, _, _)| *name);
            sql.push_str(&format!(
                " AND candidate.effect_type NOT IN ({})",
                quoted_list(others)
            ));
        }
        Some(wanted) => {
            let own = EFFECT_TYPES
                .iter()
                .filter(|(_, lane, _)| *lane == wanted)
                .map(|(name, _, _)| *name);
            sql.push_str(&format!(
                " AND candidate.effect_type IN ({})",
                quoted_list(own)
            ));
        }
    }
    if !options.unsupported.is_empty() {
        sql.push_str(&format!(
            " AND candidate.effect_type NOT IN ({})",
            quoted_list(&options.unsupported)
        ));
    }

    let mut ignored_blocker = if options.exclude_restart_continuations {
        "active.effect_type != 'provider-runtime.continue'".to_string()
    } else {
        "1 = 1".to_string()
    };
    // Cleanup this server cannot run yet must not hold up the thread's chat.
    let waiting: Vec<&String> = options
        .unsupported
        .iter()
        .filter(|name| CLEANUP_TYPES.contains(&name.as_str()))
        .collect();
    if !waiting.is_empty() {
        ignored_blocker.push_str(&format!(
            " AND active.effect_type NOT IN ({})",
            quoted_list(&waiting)
        ));
    }
    sql.push_str(&format!(
        " AND NOT EXISTS (
            SELECT 1
            FROM orchestration_v2_effect_outbox AS active
            WHERE active.thread_id = candidate.thread_id
              AND active.status IN ('running', 'pending')
              AND (
                active.status = 'running'
                OR (
                  active.status = 'pending'
                  AND active.rowid < candidate.rowid
                  AND {ignored_blocker}
                )
              )
              AND (
                (
                  candidate.effect_type = 'thread-title.generate'
                  AND active.effect_type = 'thread-title.generate'
                )
                OR
                (
                  candidate.effect_type != 'thread-title.generate'
                  AND active.effect_type != 'thread-title.generate'
                )
              )
              AND NOT (
                candidate.effect_type = 'provider-thread.rollback'
                AND COALESCE(json_extract(candidate.payload_json, '$.restoreFiles'), 1) = 0
                AND active.effect_type = 'checkpoint.capture'
              )
              AND NOT (
                candidate.effect_type = 'provider-turn.interrupt'
                AND active.effect_type = 'provider-turn.steer'
              )
          )"
    ));
    if options.exclude_restart_continuations {
        sql.push_str(" AND candidate.effect_type != 'provider-runtime.continue'");
    }
    sql
}

pub fn enqueue(conn: &Connection, effects: &[NewEffect], now_ms: i64) -> rusqlite::Result<()> {
    let now = iso(now_ms);
    for effect in effects {
        conn.execute(
            "INSERT INTO orchestration_v2_effect_outbox (
                effect_id, command_id, thread_id, effect_type, payload_json,
                status, attempt_count, available_at, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, 'pending', 0, ?6, ?7, ?7)
             ON CONFLICT(effect_id) DO NOTHING",
            params![
                effect.effect_id,
                effect.command_id,
                effect.thread_id,
                effect.payload["type"].as_str().unwrap_or_default(),
                effect.payload.to_string(),
                effect.available_at_ms.map_or_else(|| now.clone(), iso),
                now,
            ],
        )?;
    }
    Ok(())
}

pub fn get(conn: &Connection, effect_id: &str) -> rusqlite::Result<Option<Effect>> {
    conn.query_row(
        &format!(
            "SELECT {COLUMNS} FROM orchestration_v2_effect_outbox WHERE effect_id = ?1 LIMIT 1"
        ),
        params![effect_id],
        effect_from_row,
    )
    .optional()
}

fn claim_row(
    conn: &Connection,
    worker_id: &str,
    options: &ClaimOptions,
    now: &str,
) -> rusqlite::Result<Option<Effect>> {
    let mut args = vec![worker_id.to_string(), now.to_string()];
    let predicate = claimable_predicate(options, Some(now), &mut args);
    let eligible = format!("FROM orchestration_v2_effect_outbox AS candidate WHERE {predicate}");
    let first =
        "ORDER BY candidate.available_at, candidate.created_at, candidate.effect_id LIMIT 1";
    let deleted_cleanup = "candidate.effect_type IN (
          'scheduled-tasks.cleanup', 'terminal.cleanup', 'preview.cleanup',
          'attachment.cleanup', 'thread-content.purge'
        )
        AND EXISTS (
          SELECT 1 FROM orchestration_v2_effect_outbox AS purge
          WHERE purge.thread_id = candidate.thread_id
            AND purge.status IN ('pending', 'running')
            AND purge.effect_type = 'thread-content.purge'
        )";
    // Cleanup of a deleted thread waits behind everything else.
    let choose = if matches!(options.lane, None | Some(Lane::Housekeeping)) {
        format!(
            "SELECT COALESCE((
                SELECT candidate.effect_id {eligible}
                  AND oldest.cleanup AND NOT ({deleted_cleanup})
                {first}
              ), oldest.effect_id)
              FROM (
                SELECT candidate.effect_id, ({deleted_cleanup}) AS cleanup
                {eligible} {first}
              ) AS oldest"
        )
    } else {
        format!("SELECT candidate.effect_id {eligible} {first}")
    };
    conn.query_row(
        &format!(
            "UPDATE orchestration_v2_effect_outbox
             SET status = 'running', attempt_count = attempt_count + 1,
                 lease_owner = ?1, updated_at = ?2, last_error = NULL
             WHERE effect_id = ({choose})
             RETURNING {COLUMNS}"
        ),
        params_from_iter(args.iter()),
        effect_from_row,
    )
    .optional()
}

/// Claims the oldest runnable effect. Rows this build cannot read are failed on
/// the way, or they would block their thread forever.
pub fn claim_next(
    conn: &Connection,
    worker_id: &str,
    options: &ClaimOptions,
    now_ms: i64,
) -> rusqlite::Result<Option<Effect>> {
    let now = iso(now_ms);
    loop {
        let Some(effect) = claim_row(conn, worker_id, options, &now)? else {
            return Ok(None);
        };
        if effect.is_readable() {
            return Ok(Some(effect));
        }
        let error = format!(
            "This server build cannot decode the {} effect.",
            effect.effect_type
        );
        fail(conn, &effect.effect_id, worker_id, &error, now_ms)?;
    }
}

pub fn next_claimable_at(
    conn: &Connection,
    options: &ClaimOptions,
) -> rusqlite::Result<Option<String>> {
    let mut args = Vec::new();
    let predicate = claimable_predicate(options, None, &mut args);
    conn.query_row(
        &format!(
            "SELECT candidate.available_at FROM orchestration_v2_effect_outbox AS candidate
             WHERE {predicate}
             ORDER BY candidate.available_at, candidate.created_at, candidate.effect_id LIMIT 1"
        ),
        params_from_iter(args.iter()),
        |row| row.get(0),
    )
    .optional()
}

/// Returns the cancelled ids so their running executions can be interrupted.
pub fn cancel_unsettled(
    conn: &Connection,
    thread_ids: &[String],
    effect_types: &[String],
    reason: &str,
    now_ms: i64,
) -> rusqlite::Result<Vec<String>> {
    if thread_ids.is_empty() || effect_types.is_empty() {
        return Ok(Vec::new());
    }
    let mut statement = conn.prepare(&format!(
        "UPDATE orchestration_v2_effect_outbox
         SET status = 'cancelled', lease_owner = NULL, completed_at = ?1, updated_at = ?1, last_error = ?2
         WHERE thread_id IN ({}) AND status IN ('pending', 'running') AND effect_type IN ({})
         RETURNING effect_id",
        quoted_list(thread_ids),
        quoted_list(effect_types)
    ))?;
    statement
        .query_map(params![iso(now_ms), reason], |row| row.get(0))?
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reconciled {
    pub requeued: usize,
    pub cancelled: usize,
}

/// Startup recovery: work bound to the dead process is cancelled, the rest of
/// what it was running is queued again.
pub fn reconcile_after_process_loss(
    conn: &Connection,
    now_ms: i64,
) -> rusqlite::Result<Reconciled> {
    let now = iso(now_ms);
    let bound = EFFECT_TYPES.iter().filter(|(_, _, safe)| !safe);
    let cancelled = conn.execute(
        &format!(
            "UPDATE orchestration_v2_effect_outbox
             SET status = 'cancelled', lease_owner = NULL, completed_at = ?1, updated_at = ?1,
                 last_error = 'Cancelled because the server process ended before the effect completed.'
             WHERE status IN ('pending', 'running') AND effect_type IN ({})",
            quoted_list(bound.map(|(name, _, _)| *name))
        ),
        params![now],
    )?;
    let safe = EFFECT_TYPES.iter().filter(|(_, _, safe)| *safe);
    let requeued = conn.execute(
        &format!(
            "UPDATE orchestration_v2_effect_outbox
             SET status = 'pending', lease_owner = NULL, available_at = ?1, updated_at = ?1,
                 last_error = 'Requeued after the previous server process ended.'
             WHERE status = 'running' AND effect_type IN ({})",
            quoted_list(safe.map(|(name, _, _)| *name))
        ),
        params![now],
    )?;
    Ok(Reconciled {
        requeued,
        cancelled,
    })
}

/// Each settlement returns false when the worker no longer holds the lease.
pub fn succeed(
    conn: &Connection,
    effect_id: &str,
    worker_id: &str,
    now_ms: i64,
) -> rusqlite::Result<bool> {
    let changed = conn.execute(
        "UPDATE orchestration_v2_effect_outbox
         SET status = 'succeeded', lease_owner = NULL, completed_at = ?1, updated_at = ?1, last_error = NULL
         WHERE effect_id = ?2 AND status = 'running' AND lease_owner = ?3",
        params![iso(now_ms), effect_id, worker_id],
    )?;
    Ok(changed == 1)
}

pub fn retry(
    conn: &Connection,
    effect_id: &str,
    worker_id: &str,
    error: &str,
    delay_ms: i64,
    now_ms: i64,
) -> rusqlite::Result<bool> {
    let changed = conn.execute(
        "UPDATE orchestration_v2_effect_outbox
         SET status = 'pending', available_at = ?1, lease_owner = NULL, updated_at = ?2, last_error = ?3
         WHERE effect_id = ?4 AND status = 'running' AND lease_owner = ?5",
        params![
            iso(now_ms + delay_ms.max(0)),
            iso(now_ms),
            error,
            effect_id,
            worker_id
        ],
    )?;
    Ok(changed == 1)
}

pub fn fail(
    conn: &Connection,
    effect_id: &str,
    worker_id: &str,
    error: &str,
    now_ms: i64,
) -> rusqlite::Result<bool> {
    let changed = conn.execute(
        "UPDATE orchestration_v2_effect_outbox
         SET status = 'failed', lease_owner = NULL, completed_at = ?1, updated_at = ?1, last_error = ?2
         WHERE effect_id = ?3 AND status = 'running' AND lease_owner = ?4",
        params![iso(now_ms), error, effect_id, worker_id],
    )?;
    Ok(changed == 1)
}

/// A restart resend waiting for admission keeps its lease without spending an
/// attempt.
pub fn set_resend_waiting(
    conn: &Connection,
    effect_id: &str,
    worker_id: &str,
    waiting: bool,
) -> rusqlite::Result<bool> {
    let changed = conn.execute(
        "UPDATE orchestration_v2_effect_outbox
         SET attempt_count = ?1
         WHERE effect_id = ?2 AND status = 'running' AND lease_owner = ?3 AND attempt_count = ?4",
        params![
            i64::from(!waiting),
            effect_id,
            worker_id,
            i64::from(waiting)
        ],
    )?;
    Ok(changed == 1)
}

/// Node's `layerPruneWorker`: settled effects past their retention go at start
/// and every hour after.
pub fn start(state: &AppState) {
    let Some(chat) = &state.chat else {
        return;
    };
    let writer = chat.writer.clone();
    tokio::spawn(async move {
        let mut hourly = tokio::time::interval(Duration::from_secs(3_600));
        hourly.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            hourly.tick().await;
            let writer = writer.clone();
            let pruned = tokio::task::spawn_blocking(move || {
                let now_ms = i64::try_from(time::now_unix_secs()).unwrap_or(i64::MAX / 1000) * 1000;
                writer.run(move |conn| prune_settled(conn, now_ms))
            })
            .await;
            if !matches!(pruned, Ok(Ok(Ok(_)))) {
                eprintln!("warning: failed to prune settled effects");
            }
        }
    });
}

pub fn prune_settled(conn: &Connection, now_ms: i64) -> rusqlite::Result<usize> {
    let cutoff = iso(now_ms - SETTLED_RETENTION_MS);
    let mut pruned = 0;
    loop {
        let deleted = conn.execute(
            "DELETE FROM orchestration_v2_effect_outbox
             WHERE rowid IN (
               SELECT rowid
               FROM orchestration_v2_effect_outbox
               WHERE status IN ('succeeded', 'cancelled')
                 AND completed_at < ?1
                 AND NOT (
                   effect_type = 'provider-runtime.continue'
                   AND EXISTS (
                     SELECT 1 FROM orchestration_v2_projection_runs AS recovery_run
                     WHERE recovery_run.thread_id = orchestration_v2_effect_outbox.thread_id
                       AND recovery_run.status IN ('queued', 'preparing', 'starting', 'running', 'waiting')
                       AND json_extract(recovery_run.payload_json, '$.restartContinuationOfRunId') =
                         json_extract(orchestration_v2_effect_outbox.payload_json, '$.sourceRunId')
                   )
                 )
               LIMIT ?2
             )",
            params![cutoff, PRUNE_BATCH_SIZE as i64],
        )?;
        pruned += deleted;
        if deleted < PRUNE_BATCH_SIZE {
            return Ok(pruned);
        }
    }
}

/// Pending work this server cannot run, and what waits behind it.
pub fn pending_of_types(conn: &Connection, types: &[String]) -> rusqlite::Result<Vec<Effect>> {
    if types.is_empty() {
        return Ok(Vec::new());
    }
    let mut statement = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM orchestration_v2_effect_outbox
         WHERE status = 'pending' AND effect_type IN ({})
         ORDER BY rowid",
        quoted_list(types)
    ))?;
    statement.query_map([], effect_from_row)?.collect()
}
