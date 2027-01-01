//! The service tier of older Codex turns, from Ocean's own chat history
//! (`CodexUsageHistory.ts`).

use std::{collections::HashMap, path::PathBuf};

use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};

use super::records::{Record, Speed};

/// The first `running` event of an attempt comes before any change made while
/// it ran, so it is the selection the turn was started with.
const QUERY: &str = "
WITH matched AS MATERIALIZED (
  SELECT
    attempt.thread_id AS thread_id,
    attempt.run_id AS run_id,
    attempt.attempt_id AS attempt_id,
    json_extract(attempt.payload_json, '$.nativeThreadId') AS native_thread_id,
    json_extract(turn.payload_json, '$.nativeTurnRef.nativeId') AS native_turn_id
  FROM orchestration_v2_projection_provider_turns AS turn
  LEFT JOIN orchestration_v2_projection_run_attempts AS attempt
    ON attempt.attempt_id = turn.run_attempt_id
    AND attempt.thread_id = turn.thread_id
    AND attempt.provider_thread_id = turn.provider_thread_id
  WHERE json_extract(turn.payload_json, '$.nativeTurnRef.driver') = 'codex'
    AND json_extract(turn.payload_json, '$.nativeTurnRef.nativeId') IN (
      SELECT value FROM json_each(?1)
    )
),
matched_streams AS MATERIALIZED (
  SELECT DISTINCT thread_id FROM matched WHERE thread_id IS NOT NULL
),
first_running_selections AS MATERIALIZED (
  SELECT thread_id, run_id, attempt_id, selection_json
  FROM (
    SELECT
      event.stream_id AS thread_id,
      json_extract(event.payload_json, '$.id') AS run_id,
      json_extract(event.payload_json, '$.activeAttemptId') AS attempt_id,
      json_extract(event.payload_json, '$.modelSelection') AS selection_json,
      ROW_NUMBER() OVER (
        PARTITION BY
          event.stream_id,
          json_extract(event.payload_json, '$.id'),
          json_extract(event.payload_json, '$.activeAttemptId')
        ORDER BY event.sequence ASC
      ) AS rn
    FROM matched_streams
    CROSS JOIN orchestration_events AS event
      INDEXED BY orchestration_events_v2_run_updated_idx
    WHERE event.aggregate_kind = 'thread'
      AND event.stream_id = matched_streams.thread_id
      AND event.application_event_version = 2
      AND event.event_type = 'run.updated'
      AND json_extract(event.payload_json, '$.status') = 'running'
      AND json_extract(event.payload_json, '$.activeAttemptId') IN (
        SELECT attempt_id FROM matched WHERE attempt_id IS NOT NULL
      )
  )
  WHERE rn = 1
)
SELECT
  matched.native_thread_id,
  matched.native_turn_id,
  first_running_selections.selection_json
FROM matched
LEFT JOIN first_running_selections
  ON first_running_selections.thread_id = matched.thread_id
  AND first_running_selections.run_id = matched.run_id
  AND first_running_selections.attempt_id = matched.attempt_id
";

type Row = (Option<String>, String, Option<String>);

/// The tier a saved model selection asked for, `None` when it cannot be told.
fn speed_of(selection: &str, model: &str) -> Option<Speed> {
    let selection: Value = serde_json::from_str(selection).ok()?;
    selection["instanceId"].as_str()?;
    if selection["model"].as_str()?.trim() != model {
        return None;
    }
    let mut tier = None;
    for option in selection["options"].as_array().into_iter().flatten() {
        if option["id"] == "serviceTier" {
            tier = Some(option["value"].as_str()?);
        }
    }
    match tier {
        Some("fast" | "priority") => Some(Speed::Fast),
        Some("ultrafast") => Some(Speed::Ultrafast),
        None | Some("default" | "standard") => Some(Speed::Standard),
        Some(_) => None,
    }
}

pub(super) struct History(Option<PathBuf>);

impl History {
    pub(super) fn new(database: Option<PathBuf>) -> History {
        History(database)
    }

    fn rows(&self, turns: &[&str]) -> Option<Vec<Row>> {
        let connection =
            Connection::open_with_flags(self.0.as_ref()?, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
        let mut statement = connection.prepare(QUERY).ok()?;
        statement
            .query_map([json!(turns).to_string()], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .ok()?
            .collect::<Result<_, _>>()
            .ok()
    }

    /// The speed of each (session, turn, model) that history settles. A history
    /// that cannot be read settles none.
    pub(super) fn speeds(&self, records: &[Record]) -> HashMap<(String, String, String), Speed> {
        let turns: Vec<&str> = records
            .iter()
            .filter_map(|record| record.unresolved_turn.as_deref())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        let Some(rows) = self.rows(&turns) else {
            return HashMap::new();
        };
        // A turn matched twice stays unsettled.
        let mut by_turn: HashMap<&str, Option<&Row>> = HashMap::new();
        for row in &rows {
            by_turn
                .entry(row.1.as_str())
                .and_modify(|held| *held = None)
                .or_insert(Some(row));
        }
        let mut speeds = HashMap::new();
        for record in records {
            let Some(turn) = &record.unresolved_turn else {
                continue;
            };
            let Some(Some((thread, _, selection))) = by_turn.get(turn.as_str()) else {
                continue;
            };
            if thread.as_deref() != Some(record.session_id.as_str()) {
                continue;
            }
            if let Some(speed) = selection
                .as_deref()
                .and_then(|selection| speed_of(selection, &record.model))
            {
                speeds.insert(
                    (
                        record.session_id.clone(),
                        turn.clone(),
                        record.model.clone(),
                    ),
                    speed,
                );
            }
        }
        speeds
    }
}
