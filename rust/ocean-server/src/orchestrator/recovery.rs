//! Recovery after the server process ended: which threads it reads, what it
//! reads of each, and the order it writes them in.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use ocean_orchestrator::{
    Plan, RecoveryRecords, Trigger, reconcile,
    state::{Table, decoding_defaults},
};
use rusqlite::{Connection, Params, params};
use serde_json::Value;

use super::{DispatchError, Host, SqlState, lock};
use crate::writer::{CommitCommandPlan, WriterHandle};

/// Whether a thread of this project continues after a restart.
pub type ContinueSetting<'a> = dyn Fn(&str) -> bool + 'a;

/// The threads with something a dead process left, oldest first.
const THREADS: &str = "
WITH pending_provider_threads AS MATERIALIZED (
  SELECT provider_thread_id, thread_id, owner_node_id
  FROM orchestration_v2_projection_provider_threads
  WHERE status = 'active'
     OR CASE WHEN json_valid(payload_json)
          THEN json_array_length(payload_json, '$.pendingBackgroundTasks') > 0 ELSE 0 END
),
pending_sessions AS MATERIALIZED (
  SELECT provider_session_id, thread_id, status
  FROM orchestration_v2_projection_provider_sessions
  WHERE status <> 'stopped'
    AND (status <> 'error' OR CASE WHEN json_valid(payload_json)
      THEN json_array_length(payload_json, '$.extensionStatuses') > 0 ELSE 0 END)
)
SELECT thread_id FROM orchestration_v2_projection_threads
WHERE deleted_at IS NULL AND thread_id IN (
  SELECT thread_id FROM (
    SELECT thread_id, status, payload_json FROM orchestration_v2_projection_runs
    WHERE status IN ('queued', 'preparing', 'starting', 'running', 'waiting')
  )
  -- A held queue already went through recovery.
  WHERE status <> 'queued' OR CASE WHEN json_valid(payload_json)
    THEN json_extract(payload_json, '$.queueHeld') IS NOT 1 ELSE 1 END
  UNION ALL
  SELECT thread_id FROM orchestration_v2_projection_runtime_requests WHERE status = 'pending'
  UNION ALL
  SELECT (
    SELECT bindings.thread_id
    FROM orchestration_v2_projection_provider_session_bindings AS bindings
    JOIN orchestration_v2_projection_threads AS threads ON threads.thread_id = bindings.thread_id
    WHERE bindings.provider_session_id = sessions.provider_session_id
      AND threads.deleted_at IS NULL
    ORDER BY bindings.thread_id LIMIT 1
  )
  FROM pending_sessions AS sessions
  UNION ALL
  SELECT sessions.thread_id FROM pending_sessions AS sessions
  WHERE sessions.status <> 'error' AND sessions.thread_id IS NOT NULL
    AND NOT EXISTS (
      SELECT 1 FROM orchestration_v2_projection_provider_session_bindings AS bindings
      WHERE bindings.provider_session_id = sessions.provider_session_id
    )
  UNION ALL
  SELECT thread_id FROM pending_provider_threads
  UNION ALL
  SELECT nodes.thread_id FROM pending_provider_threads
  CROSS JOIN orchestration_v2_projection_nodes AS nodes
    ON nodes.node_id = pending_provider_threads.owner_node_id
  UNION ALL
  SELECT subagents.thread_id FROM pending_provider_threads
  CROSS JOIN orchestration_v2_projection_subagents AS subagents
    ON subagents.provider_thread_id = pending_provider_threads.provider_thread_id
  WHERE subagents.origin = 'provider_native'
  UNION ALL
  SELECT live.thread_id FROM (
    SELECT DISTINCT thread_id FROM orchestration_v2_projection_nodes
    WHERE status IN ('pending', 'starting', 'running', 'waiting')
  ) AS live
  WHERE EXISTS (
    SELECT 1 FROM orchestration_v2_projection_subagents AS task
    WHERE task.child_thread_id = live.thread_id
  )
  AND EXISTS (
    SELECT 1 FROM orchestration_v2_projection_nodes AS node
    WHERE node.thread_id = live.thread_id
      AND node.status IN ('pending', 'starting', 'running', 'waiting')
      AND node.run_id IS NULL AND node.kind = 'root_turn'
  )
  UNION ALL
  SELECT thread_id FROM orchestration_v2_projection_subagents
  WHERE origin = 'provider_native' AND status IN ('pending', 'running', 'waiting')
  UNION ALL
  SELECT item.thread_id FROM orchestration_v2_projection_turn_items AS item
  WHERE NOT EXISTS (
      SELECT 1 FROM orchestration_v2_projection_runs AS run
      WHERE run.run_id = item.run_id AND run.status = 'rolled_back'
    )
    AND type IN ('command_execution', 'dynamic_tool', 'subagent')
    AND status IN ('pending', 'running', 'waiting')
  UNION ALL
  SELECT thread_id FROM orchestration_v2_effect_outbox WHERE status IN ('pending', 'running')
)
ORDER BY updated_at ASC, thread_id ASC";

const ACTIVE_RUNS: &str = "SELECT run_id FROM orchestration_v2_projection_runs
  WHERE thread_id = ?1 AND status IN ('queued', 'preparing', 'starting', 'running', 'waiting')";

const RUNS: &str = "
SELECT payload_json FROM orchestration_v2_projection_runs AS run
WHERE run.rowid IN (
  SELECT rowid FROM orchestration_v2_projection_runs
  WHERE thread_id = ?1 AND status IN ('queued', 'preparing', 'starting', 'running', 'waiting')
  UNION
  SELECT rowid FROM (
    SELECT latest.rowid FROM orchestration_v2_projection_runs AS latest
    WHERE latest.thread_id = ?1 ORDER BY latest.ordinal DESC LIMIT 1
  )
  UNION
  -- The latest ended run of each provider thread with lost background work.
  SELECT (
    SELECT ended.rowid FROM orchestration_v2_projection_runs AS ended
    WHERE ended.thread_id = ?1
      AND ended.provider_thread_id = roster.provider_thread_id
      AND ended.status NOT IN (
        'queued', 'preparing', 'starting', 'running', 'waiting', 'rolled_back')
      AND NOT (
        json_type(ended.payload_json, '$.startedAt') = 'null'
        AND json_type(ended.payload_json, '$.restartContinuationOfRunId') IS NULL)
    ORDER BY ended.completed_at IS NULL DESC, ended.completed_at DESC, ended.ordinal DESC
    LIMIT 1
  )
  FROM orchestration_v2_projection_provider_threads AS roster
  WHERE roster.thread_id = ?1
    AND CASE WHEN json_valid(roster.payload_json)
      THEN json_array_length(roster.payload_json, '$.pendingBackgroundTasks') > 0 ELSE 0 END
  UNION
  SELECT matched.rowid
  FROM orchestration_v2_projection_turn_items AS item
  CROSS JOIN orchestration_v2_projection_runs AS matched ON matched.run_id = item.run_id
  WHERE item.thread_id = ?1
    AND item.type IN ('command_execution', 'dynamic_tool', 'subagent')
    AND item.status IN ('pending', 'running', 'waiting')
    AND item.run_id IS NOT NULL
    AND matched.thread_id = ?1
)
ORDER BY run.ordinal ASC";

fn payloads(
    conn: &Connection,
    sql: &str,
    values: impl Params,
    table: Option<Table>,
) -> Result<Vec<Value>, DispatchError> {
    let read = || -> rusqlite::Result<Vec<String>> {
        let mut statement = conn.prepare(sql)?;
        statement
            .query_map(values, |row| row.get::<_, String>(0))?
            .collect()
    };
    read()
        .map_err(|e| DispatchError::Unrecorded(e.to_string()))?
        .into_iter()
        .map(|payload| {
            let mut record: Value = serde_json::from_str(&payload)
                .map_err(|e| DispatchError::Unrecorded(e.to_string()))?;
            decoding_defaults(table, &mut record);
            Ok(record)
        })
        .collect()
}

/// `getRuntimeRecoveryProjection`.
fn records(conn: &Connection, thread_id: &str) -> Result<RecoveryRecords, DispatchError> {
    let of_thread =
        |sql: &str, table: Option<Table>| payloads(conn, sql, params![thread_id], table);
    let thread = of_thread(
        "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id = ?1",
        None,
    )?
    .into_iter()
    .next()
    .ok_or_else(|| DispatchError::Unrecorded(format!("Thread {thread_id} was not found.")))?;
    Ok(RecoveryRecords {
        thread,
        runs: of_thread(RUNS, Some(Table::Runs))?,
        attempts: of_thread(
            &format!(
                "SELECT payload_json FROM orchestration_v2_projection_run_attempts
                 WHERE thread_id = ?1 AND run_id IN ({ACTIVE_RUNS})
                 ORDER BY run_id ASC, attempt_ordinal ASC"
            ),
            Some(Table::Attempts),
        )?,
        nodes: of_thread(
            &format!(
                "SELECT node.payload_json FROM orchestration_v2_projection_nodes AS node
                 WHERE node.thread_id = ?1
                   AND node.status IN ('pending', 'starting', 'running', 'waiting')
                   AND (
                     (node.run_id IS NULL AND node.kind = 'root_turn')
                     OR node.node_id IN (
                       SELECT node_id FROM orchestration_v2_projection_runtime_requests
                       WHERE thread_id = ?1 AND status = 'pending')
                     OR node.run_id IN ({ACTIVE_RUNS})
                     OR node.node_id IN (
                       SELECT item.node_id FROM orchestration_v2_projection_turn_items AS item
                       WHERE item.thread_id = ?1
                         AND item.type IN ('command_execution', 'dynamic_tool', 'subagent')
                         AND item.status IN ('pending', 'running', 'waiting'))
                     OR node.node_id IN (
                       SELECT json_extract(item.payload_json, '$.subagentId')
                       FROM orchestration_v2_projection_turn_items AS item
                       WHERE item.thread_id = ?1 AND item.type = 'subagent'
                         AND item.status IN ('pending', 'running', 'waiting'))
                     OR node.node_id IN (
                       SELECT subagent_id FROM orchestration_v2_projection_subagents
                       WHERE thread_id = ?1 AND origin = 'provider_native'
                         AND status IN ('pending', 'running', 'waiting'))
                   )
                 ORDER BY COALESCE(node.started_at, ''), node.node_id ASC"
            ),
            Some(Table::Nodes),
        )?,
        subagents: of_thread(
            &format!(
                "SELECT subagent.payload_json FROM orchestration_v2_projection_subagents AS subagent
                 WHERE subagent.thread_id = ?1
                   AND (subagent.status IN ('pending', 'starting', 'running', 'waiting')
                     OR (subagent.status = 'idle'
                       AND json_extract(subagent.payload_json, '$.parked') = 1))
                   AND (
                     subagent.origin = 'provider_native'
                     OR subagent.run_id IN ({ACTIVE_RUNS})
                     OR subagent.subagent_id IN (
                       SELECT json_extract(item.payload_json, '$.subagentId')
                       FROM orchestration_v2_projection_turn_items AS item
                       WHERE item.thread_id = ?1 AND item.type = 'subagent'
                         AND item.status IN ('pending', 'running', 'waiting'))
                   )
                 ORDER BY COALESCE(subagent.started_at, ''), subagent.subagent_id ASC"
            ),
            Some(Table::Subagents),
        )?,
        provider_sessions: of_thread(
                "SELECT session.payload_json
                 FROM orchestration_v2_projection_provider_sessions AS session
                 WHERE (
                     session.provider_session_id IN (
                       SELECT binding.provider_session_id
                       FROM orchestration_v2_projection_provider_session_bindings AS binding
                       WHERE binding.thread_id = ?1)
                     AND (
                       session.status NOT IN ('stopped', 'error')
                       OR (session.status = 'error' AND CASE WHEN json_valid(session.payload_json)
                         THEN json_array_length(session.payload_json, '$.extensionStatuses') > 0
                         ELSE 0 END)
                       OR session.provider_session_id IN (
                         SELECT provider_thread.provider_session_id
                         FROM orchestration_v2_projection_provider_threads AS provider_thread
                         WHERE provider_thread.provider_thread_id IN (
                           SELECT run.provider_thread_id
                           FROM orchestration_v2_projection_runs AS run
                           WHERE run.thread_id = ?1
                             AND run.status IN (
                               'queued', 'preparing', 'starting', 'running', 'waiting')))
                     )
                   )
                   -- This thread detached it, which keeps its status.
                   OR (
                     session.thread_id = ?1
                     AND session.status NOT IN ('stopped', 'error')
                     AND NOT EXISTS (
                       SELECT 1 FROM orchestration_v2_projection_provider_session_bindings AS binding
                       WHERE binding.provider_session_id = session.provider_session_id)
                   )
                 ORDER BY session.updated_at ASC, session.provider_session_id ASC",
            Some(Table::ProviderSessions),
        )?,
        provider_threads: of_thread(
            "SELECT provider_thread.payload_json
             FROM orchestration_v2_projection_provider_threads AS provider_thread
             WHERE provider_thread.provider_thread_id IN (
                 SELECT provider_thread_id FROM orchestration_v2_projection_provider_threads
                 WHERE thread_id = ?1
                 UNION
                 SELECT owned.provider_thread_id
                 FROM orchestration_v2_projection_provider_threads AS owned
                 CROSS JOIN orchestration_v2_projection_nodes AS owner
                   ON owner.node_id = owned.owner_node_id
                 WHERE owned.owner_node_id IS NOT NULL AND owner.thread_id = ?1
                 UNION
                 SELECT provider_thread_id FROM orchestration_v2_projection_subagents
                 WHERE thread_id = ?1 AND provider_thread_id IS NOT NULL
                   AND origin = 'provider_native'
               )
               AND (
                 provider_thread.status = 'active'
                 OR CASE WHEN json_valid(provider_thread.payload_json)
                   THEN json_array_length(
                     provider_thread.payload_json, '$.pendingBackgroundTasks') > 0
                   ELSE 0 END
                 OR provider_thread.provider_thread_id IN (
                   SELECT run.provider_thread_id FROM orchestration_v2_projection_runs AS run
                   WHERE run.thread_id = ?1
                     AND run.status IN ('queued', 'preparing', 'starting', 'running', 'waiting'))
                 OR provider_thread.provider_thread_id IN (
                   SELECT item.provider_thread_id
                   FROM orchestration_v2_projection_turn_items AS item
                   WHERE item.thread_id = ?1 AND item.status IN ('pending', 'running', 'waiting'))
                 OR provider_thread.provider_thread_id IN (
                   SELECT run.provider_thread_id
                   FROM orchestration_v2_projection_turn_items AS item
                   JOIN orchestration_v2_projection_runs AS run ON run.run_id = item.run_id
                   WHERE item.thread_id = ?1 AND item.status IN ('pending', 'running', 'waiting'))
               )
             ORDER BY COALESCE(provider_thread.first_run_ordinal, 0),
               provider_thread.provider_thread_id ASC",
            Some(Table::ProviderThreads),
        )?,
        provider_turns: of_thread(
            &format!(
                "SELECT turn.payload_json
                 FROM orchestration_v2_projection_provider_turns AS turn
                 WHERE turn.thread_id = ?1
                   AND turn.status IN ('pending', 'starting', 'running', 'waiting')
                   AND (
                     turn.run_attempt_id IN (
                       SELECT attempt_id FROM orchestration_v2_projection_run_attempts
                       WHERE thread_id = ?1 AND run_id IN ({ACTIVE_RUNS}))
                     OR (
                       turn.run_attempt_id IS NULL
                       AND turn.node_id IN (
                         SELECT node_id FROM orchestration_v2_projection_nodes
                         WHERE thread_id = ?1 AND run_id IS NULL AND kind = 'root_turn'
                           AND status IN ('pending', 'running', 'waiting'))
                     )
                   )
                 ORDER BY turn.provider_thread_id ASC, turn.ordinal ASC"
            ),
            Some(Table::ProviderTurns),
        )?,
        requests: of_thread(
            "SELECT payload_json FROM orchestration_v2_projection_runtime_requests
             WHERE thread_id = ?1 AND status = 'pending'
             ORDER BY created_at ASC, runtime_request_id ASC",
            Some(Table::RuntimeRequests),
        )?,
        messages: of_thread(
            "SELECT message.payload_json FROM orchestration_v2_projection_runs AS message_run
             CROSS JOIN orchestration_v2_projection_messages AS message
               ON message.run_id = message_run.run_id
             WHERE message_run.thread_id = ?1
               AND message_run.status IN ('queued', 'preparing', 'starting', 'running', 'waiting')
               AND message.thread_id = ?1 AND message.streaming = 1
             ORDER BY message.created_at ASC, message.message_id ASC",
            Some(Table::Messages),
        )?,
        turn_items: of_thread(
            &format!(
                "SELECT item.payload_json
                 FROM orchestration_v2_projection_turn_items AS item
                 WHERE item.thread_id = ?1
                   AND item.status IN ('pending', 'running', 'waiting')
                   AND (
                     item.run_id IN ({ACTIVE_RUNS})
                     OR item.type IN ('command_execution', 'dynamic_tool', 'subagent')
                     OR (
                       item.type IN ('approval_request', 'user_input_request')
                       AND json_extract(item.payload_json, '$.requestId') IN (
                         SELECT runtime_request_id
                         FROM orchestration_v2_projection_runtime_requests
                         WHERE thread_id = ?1 AND status = 'pending'))
                     OR (
                       item.run_id IS NULL
                       AND item.node_id IN (
                         SELECT node_id FROM orchestration_v2_projection_nodes
                         WHERE thread_id = ?1 AND run_id IS NULL AND kind = 'root_turn'
                           AND status IN ('pending', 'running', 'waiting'))
                     )
                   )
                 ORDER BY item.ordinal ASC, item.turn_item_id ASC"
            ),
            Some(Table::TurnItems),
        )?,
    })
}

/// Reconciles every thread, drains the outbox the dead process left, then
/// writes the prompts to send again. Nothing else may run meanwhile.
///
/// The events it stores are not for [`super::react`]: Node's reactions skip the
/// run updates a reconcile wrote unless they hold a queue, which only a
/// delegated task reads.
pub fn recover(
    writer: &WriterHandle,
    reader: &Connection,
    trigger: Trigger,
    continues: &ContinueSetting<'_>,
    clock: &dyn Fn() -> i64,
    host: &Arc<Mutex<Host>>,
) -> Result<(), DispatchError> {
    let read = |sql: &str| -> rusqlite::Result<Vec<String>> {
        let mut statement = reader.prepare(sql)?;
        statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect()
    };
    let threads = read(THREADS).map_err(|e| DispatchError::Unrecorded(e.to_string()))?;
    let mut stopped: HashMap<String, Value> = HashMap::new();
    let mut resends = Vec::new();
    for thread_id in threads {
        let records = records(reader, &thread_id)?;
        let enabled = continues(records.thread["projectId"].as_str().unwrap_or_default());
        let (reconciled, now_iso) = {
            let mut host = lock(host);
            // Each thread reads the time, as in Node: the order of what
            // recovery schedules follows it.
            host.now_ms = clock();
            let mut env = host.env();
            let reconciled = reconcile(
                &SqlState(reader),
                &records,
                trigger,
                enabled,
                &stopped,
                &mut env,
            )
            .map_err(|refusal| DispatchError::Unrecorded(refusal.to_string()))?;
            (reconciled, env.now_iso())
        };
        for session in &records.provider_sessions {
            if !matches!(session["status"].as_str(), Some("stopped" | "error")) {
                stopped.insert(
                    session["id"].as_str().unwrap_or_default().to_string(),
                    session.clone(),
                );
            }
        }
        resends.extend(reconciled.resends);
        if reconciled.events.is_empty() {
            writer.write(
                Plan {
                    cancel_unsettled_effects: reconciled.cancel,
                    ..Plan::default()
                },
                now_iso,
            )?;
            continue;
        }
        let command_id = reconciled.command_id.clone();
        let plan = CommitCommandPlan {
            accepted_at: now_iso,
            command_id: command_id.clone(),
            thread_id,
            command_type: "provider-runtime.reconcile".to_string(),
            events: reconciled.events,
            effects: reconciled.effects,
            cancel_unsettled_effects: reconciled.cancel,
            keep_stored_context_usage: false,
            fault_point: None,
        };
        writer.execute_command(command_id, move |_| Ok(plan))?;
    }
    let now_iso = {
        let mut host = lock(host);
        host.env().now_iso()
    };
    writer.reconcile_outbox(now_iso.clone())?;
    if !resends.is_empty() {
        writer.write(
            Plan {
                effects: resends,
                ..Plan::default()
            },
            now_iso,
        )?;
    }
    Ok(())
}
