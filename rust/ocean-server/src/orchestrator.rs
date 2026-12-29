//! Runs `ocean-orchestrator` decisions against the database: what it reads, and
//! how a command's receipt and events are committed.

use ocean_orchestrator::{
    Decide, DispatchModes, Env, Ids, LiveSession, PendingEvent, Plan, Providers, QueueStart,
    Refusal, RestoreIsolation, RunHost, Settings, State, StateError, check_caller_limit,
    command_thread_id,
    handoff::{self, HISTORY_TYPES, HistoryItem, HistoryMode, TOOL_ROWS_READ, TOOL_TYPES},
    state::{Table, decoding_defaults},
};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

mod attachments;
pub mod engine;
pub mod recovery;
pub mod restore;
pub mod snapshots;

use crate::writer::{
    CommandReceipt, CommitCommandPlan, CommitOutcome, WriterError, WriterHandle, read_receipt,
};

/// Reads the projections through the writer's own connection, so a decision
/// sees exactly the state it commits on.
pub struct SqlState<'a>(pub &'a Connection);

fn state_error(error: impl std::fmt::Display) -> StateError {
    StateError(error.to_string())
}

fn payload(text: &str) -> Result<Value, StateError> {
    serde_json::from_str(text).map_err(state_error)
}

impl SqlState<'_> {
    fn number(&self, sql: &str, id: &str) -> Result<i64, StateError> {
        self.0
            .query_row(sql, params![id], |row| row.get::<_, Option<i64>>(0))
            .map(|value| value.unwrap_or(0))
            .map_err(state_error)
    }

    fn exists(&self, sql: &str, id: &str) -> Result<bool, StateError> {
        self.0
            .query_row(sql, params![id], |_| Ok(()))
            .optional()
            .map(|row| row.is_some())
            .map_err(state_error)
    }
}

impl State for SqlState<'_> {
    fn turn_item_tail(
        &self,
        thread_id: &str,
        run_ids: &[Option<&str>],
        before: Option<(i64, &str)>,
        limit: usize,
    ) -> Result<Vec<serde_json::Value>, StateError> {
        if run_ids.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<&str> = run_ids.iter().flatten().copied().collect();
        let imported = run_ids.len() > ids.len();
        let listed = serde_json::Value::from(ids).to_string();
        let mut statement = self
            .0
            .prepare_cached(
                "SELECT payload_json FROM orchestration_v2_projection_turn_items
                 WHERE thread_id = ?1 AND inline_work_output >= 0
                   AND type IN ('user_message', 'assistant_message', 'command_execution',
                                'file_change', 'checkpoint', 'handoff')
                   AND (run_id IN (SELECT value FROM json_each(?2))
                        OR (?3 AND run_id IS NULL))
                   AND (?4 IS NULL OR (ordinal, turn_item_id) < (?4, ?5))
                 ORDER BY ordinal DESC, turn_item_id DESC LIMIT ?6",
            )
            .map_err(state_error)?;
        let rows = statement
            .query_map(
                params![
                    thread_id,
                    listed,
                    imported,
                    before.map(|(ordinal, _)| ordinal),
                    before.map(|(_, id)| id),
                    i64::try_from(limit).unwrap_or(i64::MAX),
                ],
                |row| row.get::<_, String>(0),
            )
            .map_err(state_error)?;
        rows.map(|row| {
            let mut record = payload(&row.map_err(state_error)?)?;
            decoding_defaults(Some(Table::TurnItems), &mut record);
            Ok(record)
        })
        .collect()
    }

    fn fork_source_run_ids(&self, thread_id: &str) -> Result<Vec<String>, StateError> {
        let listed: Option<String> = self
            .0
            .query_row(
                "SELECT COALESCE(fork.fork_run_ids_json, (
                   SELECT json_group_array(run.run_id)
                   FROM orchestration_v2_projection_runs AS run
                   WHERE run.thread_id = json_extract(fork.payload_json, '$.forkedFrom.threadId')
                     AND run.ordinal <= (
                       SELECT ordinal FROM orchestration_v2_projection_runs
                       WHERE run_id = json_extract(fork.payload_json, '$.forkedFrom.runId')
                     )
                     AND NOT COALESCE(
                       run.status = 'rolled_back'
                         AND julianday(run.completed_at) < julianday(fork.created_at), 0
                     )
                 ))
                 FROM orchestration_v2_projection_threads AS fork WHERE fork.thread_id = ?1",
                params![thread_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(state_error)?
            .flatten();
        Ok(listed
            .and_then(|listed| serde_json::from_str(&listed).ok())
            .unwrap_or_default())
    }

    fn handoff_items(
        &self,
        thread_id: &str,
        run_ids: Option<&[Option<&str>]>,
        mode: HistoryMode,
    ) -> Result<Vec<HistoryItem>, StateError> {
        if run_ids.is_some_and(<[_]>::is_empty) {
            return Ok(Vec::new());
        }
        let ids: Vec<&str> = run_ids.into_iter().flatten().flatten().copied().collect();
        let imported = run_ids.is_some_and(|run_ids| run_ids.len() > ids.len());
        let listed = serde_json::Value::from(ids).to_string();
        let mut statement = self
            .0
            .prepare_cached(
                "SELECT rowid, turn_item_id, run_id, type, ordinal
                 FROM orchestration_v2_projection_turn_items
                 WHERE thread_id = ?1
                   AND (?4 OR run_id IN (SELECT value FROM json_each(?2))
                        OR (?3 AND run_id IS NULL))
                 ORDER BY ordinal, turn_item_id",
            )
            .map_err(state_error)?;
        let keys = statement
            .query_map(
                params![thread_id, listed, imported, run_ids.is_none()],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, i64>(4)?,
                    ))
                },
            )
            .map_err(state_error)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(state_error)?;
        // Tool rows older than any handoff could hold are never loaded.
        let mut past = vec![false; keys.len()];
        if matches!(mode, HistoryMode::Switch | HistoryMode::Bounded) {
            let mut read = std::collections::HashMap::new();
            for (index, key) in keys.iter().enumerate().rev() {
                if !TOOL_TYPES.contains(&key.3.as_str()) {
                    continue;
                }
                let count: &mut usize = read.entry(key.3.as_str()).or_default();
                if *count >= TOOL_ROWS_READ {
                    past[index] = true;
                } else {
                    *count += 1;
                }
            }
        }
        let mut stored = self
            .0
            .prepare_cached(
                "SELECT payload_json FROM orchestration_v2_projection_turn_items
                 WHERE rowid = ?1",
            )
            .map_err(state_error)?;
        let mut items = Vec::new();
        for ((rowid, id, run_id, kind, ordinal), past) in keys.into_iter().zip(past) {
            let told = HISTORY_TYPES.contains(&kind.as_str());
            if past {
                items.push(HistoryItem::Unread {
                    id,
                    run_id,
                    ordinal,
                });
            } else if !told && mode == HistoryMode::Switch {
                items.push(HistoryItem::Skipped { id });
            } else if told || mode != HistoryMode::TurnStart {
                let row: String = stored
                    .query_row(params![rowid], |row| row.get(0))
                    .map_err(state_error)?;
                let mut record = payload(&row)?;
                decoding_defaults(Some(Table::TurnItems), &mut record);
                items.push(HistoryItem::Item(handoff::compact_item(record)));
            }
        }
        Ok(items)
    }

    fn thread(&self, thread_id: &str) -> Result<Option<Value>, StateError> {
        self.0
            .query_row(
                "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id = ?1",
                params![thread_id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(state_error)?
            .map(|text| {
                let mut thread = payload(&text)?;
                decoding_defaults(None, &mut thread);
                Ok(thread)
            })
            .transpose()
    }

    fn rows(&self, thread_id: &str, table: Table) -> Result<Vec<Value>, StateError> {
        let sql = match table {
            Table::Runs => {
                "SELECT payload_json FROM orchestration_v2_projection_runs
                 WHERE thread_id = ?1 ORDER BY ordinal"
            }
            Table::Attempts => {
                "SELECT payload_json FROM orchestration_v2_projection_run_attempts
                 WHERE thread_id = ?1 ORDER BY run_id, attempt_ordinal"
            }
            Table::Nodes => {
                "SELECT payload_json FROM orchestration_v2_projection_nodes
                 WHERE thread_id = ?1 ORDER BY COALESCE(started_at, ''), node_id"
            }
            Table::Subagents => {
                "SELECT payload_json FROM orchestration_v2_projection_subagents
                 WHERE thread_id = ?1 ORDER BY COALESCE(started_at, ''), subagent_id"
            }
            Table::ProviderThreads => {
                "SELECT payload_json FROM orchestration_v2_projection_provider_threads
                 WHERE thread_id = ?1
                 ORDER BY COALESCE(first_run_ordinal, 0), provider_thread_id"
            }
            Table::ProviderTurns => {
                "SELECT payload_json FROM orchestration_v2_projection_provider_turns
                 WHERE thread_id = ?1 ORDER BY provider_thread_id, ordinal"
            }
            Table::ProviderSessions => {
                "SELECT s.payload_json FROM orchestration_v2_projection_provider_sessions AS s
                 INNER JOIN orchestration_v2_projection_provider_session_bindings AS b
                   ON b.provider_session_id = s.provider_session_id
                 WHERE b.thread_id = ?1 ORDER BY s.updated_at, s.provider_session_id"
            }
            Table::RuntimeRequests => {
                "SELECT payload_json FROM orchestration_v2_projection_runtime_requests
                 WHERE thread_id = ?1 ORDER BY created_at, runtime_request_id"
            }
            Table::Messages => {
                "SELECT payload_json FROM orchestration_v2_projection_messages
                 WHERE thread_id = ?1 ORDER BY created_at, message_id"
            }
            Table::TurnItems => {
                "SELECT payload_json FROM orchestration_v2_projection_turn_items
                 WHERE thread_id = ?1 ORDER BY ordinal, turn_item_id"
            }
            Table::Plans => {
                "SELECT payload_json FROM orchestration_v2_projection_plans
                 WHERE thread_id = ?1 ORDER BY plan_id"
            }
            Table::CheckpointScopes => {
                "SELECT payload_json FROM orchestration_v2_projection_checkpoint_scopes
                 WHERE thread_id = ?1 ORDER BY ordinal_within_parent, scope_id"
            }
            Table::Checkpoints => {
                "SELECT payload_json FROM orchestration_v2_projection_checkpoints
                 WHERE thread_id = ?1 ORDER BY scope_id, ordinal_within_scope"
            }
            Table::ContextHandoffs => {
                "SELECT payload_json FROM orchestration_v2_projection_context_handoffs
                 WHERE thread_id = ?1 ORDER BY rowid"
            }
            Table::ContextTransfers => {
                "SELECT payload_json FROM orchestration_v2_projection_context_transfers
                 WHERE target_thread_id = ?1 ORDER BY rowid"
            }
        };
        let mut statement = self.0.prepare_cached(sql).map_err(state_error)?;
        let rows = statement
            .query_map(params![thread_id], |row| row.get::<_, String>(0))
            .map_err(state_error)?;
        let mut out = Vec::new();
        for row in rows {
            let mut record = payload(&row.map_err(state_error)?)?;
            decoding_defaults(Some(table), &mut record);
            out.push(record);
        }
        Ok(out)
    }

    fn next_turn_item_ordinal(&self, thread_id: &str) -> Result<i64, StateError> {
        Ok(self.number(
            "SELECT MAX(ordinal) FROM orchestration_v2_projection_turn_items WHERE thread_id = ?1",
            thread_id,
        )? + 1)
    }

    fn message_count(&self, thread_id: &str) -> Result<i64, StateError> {
        self.number(
            "SELECT COUNT(*) FROM orchestration_v2_projection_messages WHERE thread_id = ?1",
            thread_id,
        )
    }

    fn project_root(&self, project_id: &str) -> Result<Option<String>, StateError> {
        self.0
            .query_row(
                "SELECT workspace_root FROM projection_projects WHERE project_id = ?1",
                params![project_id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(state_error)
    }

    fn effect_unsettled(&self, effect_id: &str) -> Result<bool, StateError> {
        self.exists(
            "SELECT 1 FROM orchestration_v2_effect_outbox
             WHERE effect_id = ?1 AND status IN ('pending', 'running')",
            effect_id,
        )
    }

    fn side_chats(&self, parent_thread_id: &str) -> Result<Vec<String>, StateError> {
        let mut statement = self
            .0
            .prepare_cached(
                "SELECT t.thread_id
                 FROM orchestration_v2_projection_context_transfers AS ct
                 INNER JOIN orchestration_v2_projection_threads AS t
                   ON t.thread_id = ct.target_thread_id
                 WHERE ct.source_thread_id = ?1 AND ct.type = 'fork'
                   AND t.deleted_at IS NULL
                   AND json_extract(t.payload_json, '$.lineage.sideChat') = 1
                 ORDER BY ct.updated_at ASC, t.thread_id ASC",
            )
            .map_err(state_error)?;
        let rows = statement
            .query_map(params![parent_thread_id], |row| row.get(0))
            .map_err(state_error)?;
        rows.map(|row| row.map_err(state_error)).collect()
    }

    fn nested_threads(&self, thread_id: &str) -> Result<Vec<(String, String)>, StateError> {
        let mut statement = self
            .0
            .prepare_cached(
                "SELECT t.thread_id, json_extract(t.payload_json, '$.lineage.parentThreadId')
                 FROM orchestration_v2_projection_threads t
                 WHERE CASE WHEN json_valid(t.payload_json)
                     THEN json_extract(t.payload_json, '$.lineage.rootThreadId') END = (
                     SELECT json_extract(member.payload_json, '$.lineage.rootThreadId')
                     FROM orchestration_v2_projection_threads member
                     WHERE member.thread_id = ?1
                   )
                   AND t.deleted_at IS NULL
                   AND json_extract(t.payload_json, '$.lineage.parentThreadId') IS NOT NULL
                   AND (json_extract(t.payload_json, '$.lineage.relationshipToParent') = 'subagent'
                     OR json_extract(t.payload_json, '$.lineage.sideChat') = 1)
                 ORDER BY t.thread_id",
            )
            .map_err(state_error)?;
        let rows = statement
            .query_map(params![thread_id], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(state_error)?;
        rows.map(|row| row.map_err(state_error)).collect()
    }

    fn run_shown_by_live_fork(&self, thread_id: &str, run_id: &str) -> Result<bool, StateError> {
        attachments::run_shown_by_live_fork(self.0, thread_id, run_id).map_err(state_error)
    }

    fn live_project_root(&self, project_id: &str) -> Result<Option<String>, StateError> {
        self.0
            .query_row(
                "SELECT workspace_root FROM projection_projects
                 WHERE project_id = ?1 AND deleted_at IS NULL",
                params![project_id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(state_error)
    }

    fn latest_sequence(&self, thread_id: &str) -> Result<i64, StateError> {
        self.number(
            "SELECT MAX(sequence) FROM orchestration_events
             WHERE application_event_version = 2 AND aggregate_kind = 'thread' AND stream_id = ?1",
            thread_id,
        )
    }

    fn in_task_folder(&self, path: &str) -> Result<bool, StateError> {
        restore::in_task_folder(self.0, path).map_err(state_error)
    }

    fn restore_isolation(
        &self,
        thread_id: &str,
        scope_cwd: &str,
    ) -> Result<RestoreIsolation, StateError> {
        restore::isolation(self.0, thread_id, scope_cwd).map_err(state_error)
    }

    fn attachment_ids(&self, thread_id: &str) -> Result<Option<Vec<String>>, StateError> {
        attachments::of_deleted_thread(self.0, thread_id).map_err(state_error)
    }

    fn first_steer(&self, thread_id: &str, message_id: &str) -> Result<Option<Value>, StateError> {
        let payload: Option<String> = self
            .0
            .query_row(
                "SELECT payload_json FROM orchestration_v2_effect_outbox
                 WHERE thread_id = ?1 AND effect_type = 'provider-turn.steer'
                   AND json_extract(payload_json, '$.messageId') = ?2
                 ORDER BY rowid LIMIT 1",
                params![thread_id, message_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(state_error)?;
        payload
            .map(|payload| serde_json::from_str(&payload).map_err(state_error))
            .transpose()
    }

    fn effects_of_command(&self, command_id: &str) -> Result<Vec<Value>, StateError> {
        let mut statement = self
            .0
            .prepare(
                "SELECT effect_type, status, attempt_count, created_at
                 FROM orchestration_v2_effect_outbox
                 WHERE command_id = ?1 ORDER BY created_at, effect_id",
            )
            .map_err(state_error)?;
        let rows = statement
            .query_map(params![command_id], |row| {
                Ok(json!({
                    "type": row.get::<_, String>(0)?,
                    "status": row.get::<_, String>(1)?,
                    "attemptCount": row.get::<_, i64>(2)?,
                    "createdAt": row.get::<_, String>(3)?,
                }))
            })
            .map_err(state_error)?;
        rows.collect::<Result<_, _>>().map_err(state_error)
    }

    fn effect_request(&self, effect_id: &str) -> Result<Option<Value>, StateError> {
        let payload: Option<String> = self
            .0
            .query_row(
                "SELECT payload_json FROM orchestration_v2_effect_outbox WHERE effect_id = ?1",
                params![effect_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(state_error)?;
        payload
            .map(|payload| serde_json::from_str(&payload).map_err(state_error))
            .transpose()
    }

    fn command_has_unsettled_effect(&self, command_id: &str) -> Result<bool, StateError> {
        self.exists(
            "SELECT 1 FROM orchestration_v2_effect_outbox
             WHERE command_id = ?1 AND status IN ('pending', 'running') LIMIT 1",
            command_id,
        )
    }
}

/// What a command's dispatch needs from the server. It is shared with the writer
/// thread, which decides.
pub struct Host {
    pub now_ms: i64,
    pub ids: Box<dyn Ids + Send>,
    pub providers: Box<dyn Providers + Send>,
    pub settings: Settings,
    /// Set while an agent's command is dispatched.
    pub caller_limit: Option<DispatchModes>,
    /// The provider sessions whose process is running.
    pub live_sessions: Vec<LiveSession>,
}

impl Host {
    /// The environment of the next decision.
    pub fn env(&mut self) -> Env<'_> {
        Env {
            now_ms: self.now_ms,
            ids: self.ids.as_mut(),
            providers: self.providers.as_ref(),
            settings: &self.settings,
            live_sessions: &self.live_sessions,
            caller_limit: self.caller_limit.clone(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DispatchError {
    /// Refused now and recorded, as Node records it.
    #[error("{0}")]
    Rejected(String),
    /// Refused now without a record, so a retry runs again.
    #[error("{0}")]
    Unrecorded(String),
    #[error("Command {command_id} was previously rejected: {detail}")]
    PreviouslyRejected { command_id: String, detail: String },
    #[error(
        "Command {command_id} was already handled for thread {receipt_thread_id} and cannot be replayed for {command_thread_id}."
    )]
    IdConflict {
        command_id: String,
        receipt_thread_id: String,
        command_thread_id: String,
    },
    #[error(transparent)]
    Writer(#[from] WriterError),
}

/// Dispatches one command: decide, then commit its events, effects and receipt
/// in one transaction. A repeat of a command returns its receipt.
pub fn dispatch(
    writer: &WriterHandle,
    reader: &Connection,
    command: Value,
    host: &Arc<Mutex<Host>>,
) -> Result<CommitOutcome, DispatchError> {
    let kind = command
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let thread_id = command_thread_id(&command).unwrap_or_default().to_string();
    let queued_run_id = command
        .get("runId")
        .and_then(Value::as_str)
        .map(str::to_string);
    // A send first starts whatever waits, in a commit of its own, so it queues
    // behind it. A repeated command does not.
    let sends = kind == "message.dispatch"
        && command
            .get("dispatchMode")
            .and_then(|mode| mode.get("type"))
            .and_then(Value::as_str)
            .is_some_and(|mode| {
                matches!(
                    mode,
                    "start_immediately" | "queue_after_active" | "defer_start"
                )
            })
        && command.get("restartContinuationOfRunId").is_none()
        && command.get("steerFollowUpOfRunId").is_none();
    let command_id = command
        .get("commandId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let repeated = read_receipt(reader, command_id)
        .map_err(WriterError::from_sqlite)?
        .is_some();
    if !repeated {
        // A caller's limit is checked before anything is written.
        let mut host = lock(host);
        let env = host.env();
        check_caller_limit(&SqlState(reader), &command, &env)
            .map_err(|refusal| DispatchError::Unrecorded(refusal.to_string()))?;
    }
    if sends && !repeated {
        // A send can beat the run-end reaction, so its unread steers go first.
        place_unread_steers(writer, reader, &thread_id, None, host)?;
        start_queue(
            writer,
            reader,
            &thread_id,
            &QueueStart {
                latest_run_ended: true,
                ..QueueStart::default()
            },
            host,
        )?;
    }
    // Lowering a mode can free a queue that waited under the ceiling.
    let mode_changed = kind == "thread.runtime-mode.set" && lock(host).settings.ceiling.is_some();
    // A steer follow-up takes its place first and starts the queue after it commits.
    let follow_up = command.get("steerFollowUpOfRunId").is_some();
    let outcome = commit(writer, command, host)?;
    // Resuming a queue starts it, once the command is committed (also when
    // the command is a repeat).
    if follow_up {
        start_queue(
            writer,
            reader,
            &thread_id,
            &QueueStart {
                latest_run_ended: true,
                ..QueueStart::default()
            },
            host,
        )?;
    }
    if mode_changed || matches!(kind.as_str(), "queue.resume" | "queued-run.start") {
        start_queue(
            writer,
            reader,
            &thread_id,
            &QueueStart {
                queued_run_id: queued_run_id
                    .as_deref()
                    .filter(|_| kind == "queued-run.start"),
                user_started: !mode_changed,
                ..QueueStart::default()
            },
            host,
        )?;
    }
    Ok(outcome)
}

/// Places the steers an ended run never confirmed reading.
pub fn place_unread_steers(
    writer: &WriterHandle,
    reader: &Connection,
    thread_id: &str,
    run_ids: Option<&[&str]>,
    host: &Arc<Mutex<Host>>,
) -> Result<(), DispatchError> {
    let unread = {
        let mut host = lock(host);
        let mut env = host.env();
        ocean_orchestrator::unread_steers(&SqlState(reader), thread_id, run_ids, &mut env)
            .map_err(|refusal| DispatchError::Unrecorded(refusal.to_string()))?
    };
    for plan in unread.notices {
        let now_iso = ocean_orchestrator::time::format_iso_ms(lock(host).now_ms);
        writer.write(plan, now_iso)?;
    }
    for mut command in unread.follow_ups {
        match dispatch(writer, reader, command.clone(), host) {
            // Only a confirmed rejection may switch ids.
            Err(DispatchError::PreviouslyRejected { command_id, .. }) => {
                command["commandId"] = Value::String(command_id.replacen(
                    "command:unread-steer:",
                    "command:unread-steer-retry:",
                    1,
                ));
                ignore_refusal(dispatch(writer, reader, command, host))?;
            }
            outcome => ignore_refusal(outcome)?,
        }
    }
    Ok(())
}

/// A follow-up the server sends for itself only logs a refusal.
fn ignore_refusal(outcome: Result<CommitOutcome, DispatchError>) -> Result<(), DispatchError> {
    match outcome {
        Ok(_)
        | Err(
            DispatchError::Rejected(_)
            | DispatchError::Unrecorded(_)
            | DispatchError::PreviouslyRejected { .. },
        ) => Ok(()),
        Err(error) => Err(error),
    }
}

/// What the server does after events are committed: an ended run places its
/// unread steers and starts the next message, and a provider turn that began
/// takes the messages parked for it.
pub fn react(
    writer: &WriterHandle,
    reader: &Connection,
    events: &[PendingEvent],
    host: &Arc<Mutex<Host>>,
) -> Result<(), DispatchError> {
    let field = |event: &PendingEvent, key: &str| {
        event
            .payload
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    for event in events {
        let status = field(event, "status");
        match event.event_type.as_str() {
            "run.updated"
                if matches!(
                    status.as_str(),
                    "completed" | "failed" | "cancelled" | "interrupted" | "rolled_back"
                ) =>
            {
                let run_id = field(event, "id");
                place_unread_steers(writer, reader, &event.thread_id, Some(&[&run_id]), host)?;
                let options = QueueStart {
                    ended_run_id: Some(&run_id),
                    failed_run_id: (status == "failed").then_some(run_id.as_str()),
                    ..QueueStart::default()
                };
                start_queue(writer, reader, &event.thread_id, &options, host)?;
            }
            "provider-turn.updated" => {
                let commands = ocean_orchestrator::parked_steers(
                    &SqlState(reader),
                    &event.thread_id,
                    &event.payload,
                )
                .map_err(|refusal| DispatchError::Unrecorded(refusal.to_string()))?;
                for command in commands {
                    ignore_refusal(dispatch(writer, reader, command, host))?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// The server behind a run's loop.
pub struct RunServer<'a> {
    pub writer: &'a WriterHandle,
    pub reader: &'a Connection,
    pub host: &'a Arc<Mutex<Host>>,
    /// Events committed and not reacted to yet.
    pub committed: Vec<PendingEvent>,
    /// Provider turns to interrupt: their provider thread and turn id.
    pub interrupts: Vec<(Value, String)>,
}

impl<'a> RunServer<'a> {
    pub fn new(
        writer: &'a WriterHandle,
        reader: &'a Connection,
        host: &'a Arc<Mutex<Host>>,
    ) -> Self {
        Self {
            writer,
            reader,
            host,
            committed: Vec::new(),
            interrupts: Vec::new(),
        }
    }
}

fn refused(error: impl std::fmt::Display) -> Refusal {
    Refusal::State(StateError(error.to_string()))
}

impl RunHost for RunServer<'_> {
    fn commit(&mut self, decide: &mut Decide<'_>) -> Result<Vec<PendingEvent>, Refusal> {
        // The writer is the only one writing, and the loop waits for each commit.
        let (plans, now_iso) = {
            let mut host = lock(self.host);
            let mut env = host.env();
            let plans = decide(&SqlState(self.reader), &mut env)?;
            let now_iso = ocean_orchestrator::time::format_iso_ms(env.now_ms);
            (plans, now_iso)
        };
        let mut stored = Vec::new();
        for plan in plans {
            if plan.events.is_empty() && plan.effects.is_empty() {
                continue;
            }
            stored.extend(plan.events.iter().cloned());
            self.writer.write(plan, now_iso.clone()).map_err(refused)?;
        }
        self.committed.extend(stored.iter().cloned());
        Ok(stored)
    }

    fn reserve_turn_item(
        &mut self,
        thread_id: &str,
        item_id: &str,
        run_id: Option<&str>,
    ) -> Result<(), Refusal> {
        self.writer
            .reserve_turn_item(
                thread_id.to_string(),
                item_id.to_string(),
                run_id.map(str::to_string),
            )
            .map_err(refused)
    }

    fn interrupt_turn(&mut self, provider_thread: &Value, provider_turn_id: &str) {
        self.interrupts
            .push((provider_thread.clone(), provider_turn_id.to_string()));
    }
}

/// Writes what starting the next queued message produces.
pub fn start_queue(
    writer: &WriterHandle,
    reader: &Connection,
    thread_id: &str,
    options: &QueueStart<'_>,
    host: &Arc<Mutex<Host>>,
) -> Result<(), DispatchError> {
    let plan = {
        let mut host = lock(host);
        let mut env = host.env();
        ocean_orchestrator::start_next_queued_run(&SqlState(reader), thread_id, options, &mut env)
            .map_err(|refusal| DispatchError::Unrecorded(refusal.to_string()))?
    };
    if !plan.events.is_empty() {
        let now_iso = ocean_orchestrator::time::format_iso_ms(lock(host).now_ms);
        writer.write(plan, now_iso)?;
    }
    Ok(())
}

fn commit(
    writer: &WriterHandle,
    command: Value,
    host: &Arc<Mutex<Host>>,
) -> Result<CommitOutcome, DispatchError> {
    let text = |key: &str| {
        command
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let command_id = text("commandId");
    let command_type = text("type");
    let thread_id = command_thread_id(&command).unwrap_or_default().to_string();
    let now_iso = ocean_orchestrator::time::format_iso_ms(lock(host).now_ms);

    let planner_ids = (command_id.clone(), command_type.clone(), thread_id.clone());
    let planner_now = now_iso.clone();
    let planner_host = Arc::clone(host);
    let outcome = writer.execute_command(command_id.clone(), move |conn| {
        let (command_id, command_type, thread_id) = planner_ids;
        let mut host = lock(&planner_host);
        let mut env = host.env();
        match ocean_orchestrator::decide(&SqlState(conn), &command, &mut env) {
            Ok(plan) => Ok(CommitCommandPlan {
                accepted_at: plan
                    .events
                    .last()
                    .map_or(planner_now, |event| event.occurred_at.clone()),
                command_id,
                thread_id,
                command_type,
                events: plan.events,
                effects: plan.effects,
                cancel_unsettled_effects: plan.cancel_unsettled_effects,
                keep_stored_context_usage: plan.keep_stored_context_usage,
                fault_point: None,
            }),
            // The steer was already accepted; a refused placement is retried.
            Err(Refusal::Rejected(message)) if command.get("steerFollowUpOfRunId").is_some() => {
                Err(WriterError::Unrecorded(message))
            }
            Err(Refusal::Rejected(message)) => Err(WriterError::Rejected {
                command_id,
                command_type,
                message,
            }),
            Err(Refusal::NotSupported(what)) => Err(WriterError::NotSupported(what)),
            Err(Refusal::Unrecorded(message)) => Err(WriterError::Unrecorded(message)),
            Err(Refusal::State(error)) => Err(WriterError::Sqlite(error.to_string())),
        }
    });

    match outcome {
        Ok(outcome) if outcome.replayed => {
            let receipt = &outcome.receipt;
            if receipt.status == "rejected" {
                Err(DispatchError::PreviouslyRejected {
                    command_id,
                    detail: receipt
                        .error
                        .clone()
                        .unwrap_or_else(|| "Previously rejected.".to_string()),
                })
            } else if receipt.thread_id != thread_id {
                Err(DispatchError::IdConflict {
                    command_id,
                    receipt_thread_id: receipt.thread_id.clone(),
                    command_thread_id: thread_id,
                })
            } else {
                Ok(outcome)
            }
        }
        Ok(outcome) => Ok(outcome),
        Err(WriterError::Rejected { message, .. }) => {
            writer.commit_rejected(CommandReceipt {
                command_id,
                thread_id,
                command_type,
                accepted_at: now_iso,
                result_sequence: 0,
                status: "rejected".to_string(),
                error: Some(message.clone()),
            })?;
            Err(DispatchError::Rejected(message))
        }
        Err(WriterError::Unrecorded(message)) => Err(DispatchError::Unrecorded(message)),
        Err(error) => Err(DispatchError::Writer(error)),
    }
}

fn lock(host: &Mutex<Host>) -> MutexGuard<'_, Host> {
    host.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Stores what one provider event produces. Returns why when it is not ported.
pub fn ingest(
    writer: &WriterHandle,
    reader: &Connection,
    input: &Value,
    host: &Arc<Mutex<Host>>,
) -> Result<Vec<PendingEvent>, DispatchError> {
    let decide = |after: bool| -> Result<Vec<Plan>, DispatchError> {
        let mut host = lock(host);
        let mut env = host.env();
        let state = SqlState(reader);
        let plans = if after {
            ocean_orchestrator::after_ingest(&state, input, &mut env)
        } else {
            ocean_orchestrator::ingest(&state, input, &mut env).map(|plan| vec![plan])
        };
        plans.map_err(|refusal| DispatchError::Unrecorded(refusal.to_string()))
    };
    let now_iso = ocean_orchestrator::time::format_iso_ms(lock(host).now_ms);
    let plans = decide(false)?;
    let stored = plans.iter().any(|plan| !plan.events.is_empty());
    let mut committed = Vec::new();
    for plan in plans {
        if !plan.events.is_empty() {
            committed.extend(plan.events.iter().cloned());
            writer.write(plan, now_iso.clone())?;
        }
    }
    if stored {
        for plan in decide(true)? {
            committed.extend(plan.events.iter().cloned());
            writer.write(plan, now_iso.clone())?;
        }
    }
    Ok(committed)
}
