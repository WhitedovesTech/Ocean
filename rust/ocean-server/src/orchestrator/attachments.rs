//! `getThreadAttachmentIds`: the stored files a deleted thread no longer needs.
//! A live fork keeps what it still shows of its sources.

use std::collections::HashSet;

use rusqlite::{Connection, OptionalExtension, params};

use super::rendered_files;

/// The last run a live fork shows, with and without the leaving thread.
const SHOWN_BY_FORKS: &str = "
WITH RECURSIVE showing(thread_id, deleted_at, through) AS (
  SELECT fork.thread_id, fork.deleted_at, fork_run.ordinal
  FROM orchestration_v2_projection_context_transfers AS transfer
  JOIN orchestration_v2_projection_threads AS fork
    ON fork.thread_id = transfer.target_thread_id
  JOIN orchestration_v2_projection_runs AS fork_run
    ON fork_run.run_id = json_extract(fork.payload_json, '$.forkedFrom.runId')
  WHERE transfer.source_thread_id = ?1
    AND transfer.type = 'fork'
    AND fork_run.thread_id = ?1
    AND json_extract(fork.payload_json, '$.forkedFrom.type') = 'run'
    AND json_extract(fork.payload_json, '$.forkedFrom.threadId') = ?1
    AND json_extract(fork.payload_json, '$.lineage.sideChat') IS NOT 1
  UNION
  SELECT child.thread_id, child.deleted_at, showing.through
  FROM showing
  JOIN orchestration_v2_projection_context_transfers AS transfer
    ON transfer.source_thread_id = showing.thread_id AND transfer.type = 'fork'
  JOIN orchestration_v2_projection_threads AS child
    ON child.thread_id = transfer.target_thread_id
  WHERE json_extract(child.payload_json, '$.forkedFrom.type') = 'run'
    AND json_extract(child.payload_json, '$.forkedFrom.threadId') = showing.thread_id
    AND json_extract(child.payload_json, '$.lineage.sideChat') IS NOT 1
)
SELECT
  MAX(through) AS with_fork,
  MAX(CASE WHEN thread_id <> ?2 THEN through END) AS without_fork
FROM showing
WHERE deleted_at IS NULL";

/// Sources this thread was forked from that are already deleted.
const DELETED_SOURCES: &str = "
WITH RECURSIVE source(thread_id) AS (
  SELECT json_extract(thread.payload_json, '$.forkedFrom.threadId')
  FROM orchestration_v2_projection_threads AS thread
  WHERE thread.thread_id = ?1
    AND json_extract(thread.payload_json, '$.forkedFrom.type') = 'run'
    AND json_extract(thread.payload_json, '$.lineage.sideChat') IS NOT 1
  UNION
  SELECT json_extract(thread.payload_json, '$.forkedFrom.threadId')
  FROM orchestration_v2_projection_threads AS thread
  JOIN source USING (thread_id)
  WHERE thread.deleted_at IS NOT NULL
    AND json_extract(thread.payload_json, '$.forkedFrom.type') = 'run'
    AND json_extract(thread.payload_json, '$.lineage.sideChat') IS NOT 1
)
SELECT thread.thread_id
FROM source
JOIN orchestration_v2_projection_threads AS thread USING (thread_id)
WHERE thread.deleted_at IS NOT NULL";

const RUN_ORDINAL: &str = "COALESCE((
  SELECT run.ordinal FROM orchestration_v2_projection_runs AS run
  WHERE run.run_id = RUN_ID
), -1) BETWEEN ?2 AND ?3";

fn ids(
    conn: &Connection,
    sql: &str,
    thread_id: &str,
    from: i64,
    through: i64,
) -> rusqlite::Result<Vec<String>> {
    let mut statement = conn.prepare_cached(sql)?;
    statement
        .query_map(params![thread_id, from, through], |row| row.get(0))?
        .collect()
}

/// The files those runs hold: uploads, and the pages, apps and recordings
/// their tools stored.
fn of_runs(
    conn: &Connection,
    thread_id: &str,
    from: i64,
    through: i64,
) -> rusqlite::Result<Vec<String>> {
    let items = RUN_ORDINAL.replace("RUN_ID", "item.run_id");
    let mut statement = conn.prepare_cached(&format!(
        "SELECT item.payload_json FROM orchestration_v2_projection_turn_items AS item
         WHERE item.thread_id = ?1 AND item.type = 'dynamic_tool' AND {items}
           AND (item.payload_json LIKE '%htmlRender%'
             OR item.payload_json LIKE '%oceanMcpApp%'
             OR item.payload_json LIKE '%preview_recording_stop%')"
    ))?;
    let rendered = statement
        .query_map(params![thread_id, from, through], |row| {
            row.get::<_, String>(0)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut found = of_uploads(conn, thread_id, from, through)?;
    found.extend(rendered.iter().filter_map(|payload| {
        let item = serde_json::from_str(payload).ok()?;
        rendered_files::of_item(thread_id, &item)
    }));
    Ok(found)
}

fn of_uploads(
    conn: &Connection,
    thread_id: &str,
    from: i64,
    through: i64,
) -> rusqlite::Result<Vec<String>> {
    let messages = RUN_ORDINAL.replace("RUN_ID", "message.run_id");
    let items = RUN_ORDINAL.replace("RUN_ID", "item.run_id");
    let mut found = ids(
        conn,
        &format!(
            "SELECT DISTINCT json_extract(attachment.value, '$.id') AS id
             FROM orchestration_v2_projection_messages AS message,
               json_each(message.payload_json, '$.attachments') AS attachment
             WHERE message.thread_id = ?1 AND {messages}"
        ),
        thread_id,
        from,
        through,
    )?;
    found.extend(ids(
        conn,
        &format!(
            "SELECT DISTINCT json_extract(attachment.value, '$.id') AS id
             FROM orchestration_v2_projection_turn_items AS item,
               json_each(item.payload_json, '$.questionAnswer.attachmentsByQuestionId') AS question,
               json_each(question.value) AS attachment
             WHERE item.thread_id = ?1 AND item.type = 'user_input_request' AND {items}"
        ),
        thread_id,
        from,
        through,
    )?);
    Ok(found)
}

/// The files the thread's messages and answers hold, and its guest's waiting
/// ones: what `attachment.cleanup` must leave alone.
pub(super) fn referenced(conn: &Connection, thread_id: &str) -> rusqlite::Result<HashSet<String>> {
    let (all, last) = (-1, 9_007_199_254_740_991);
    let mut found = of_uploads(conn, thread_id, all, last)?;
    found.extend(guest_files(conn, thread_id)?);
    Ok(found.into_iter().collect())
}

/// A guest's waiting files are pending uploads that no message row holds yet.
fn guest_files(conn: &Connection, thread_id: &str) -> rusqlite::Result<Vec<String>> {
    let mut statement = conn.prepare_cached(
        "SELECT DISTINCT json_extract(attachment.value, '$.id') AS id
         FROM orchestration_v2_projection_threads AS thread,
           json_each(thread.payload_json, '$.guestShare.messages') AS message,
           json_each(message.value, '$.attachments') AS attachment
         WHERE thread.thread_id = ?1
           AND json_extract(message.value, '$.status') = 'pending'",
    )?;
    statement
        .query_map(params![thread_id], |row| row.get(0))?
        .collect()
}

/// The files of the runs in this range that no earlier run of the thread holds.
fn unshown(
    conn: &Connection,
    thread_id: &str,
    from: i64,
    through: i64,
) -> rusqlite::Result<Vec<String>> {
    let mut candidates = of_runs(conn, thread_id, from, through)?;
    if from <= -1 || candidates.is_empty() {
        return Ok(candidates);
    }
    let retained: HashSet<String> = of_runs(conn, thread_id, -1, from - 1)?
        .into_iter()
        .collect();
    candidates.retain(|id| !retained.contains(id));
    Ok(candidates)
}

fn shown(
    conn: &Connection,
    thread_id: &str,
    leaving: &str,
) -> rusqlite::Result<(Option<i64>, Option<i64>)> {
    conn.query_row(SHOWN_BY_FORKS, params![thread_id, leaving], |row| {
        Ok((row.get(0)?, row.get(1)?))
    })
}

/// `isRunShownByLiveFork`: deletion keeps a thread's history through the last
/// run a live fork shows.
pub(super) fn run_shown_by_live_fork(
    conn: &Connection,
    thread_id: &str,
    run_id: &str,
) -> rusqlite::Result<bool> {
    let (through, _) = shown(conn, thread_id, thread_id)?;
    Ok(conn
        .query_row(
            "SELECT 1 FROM orchestration_v2_projection_runs
             WHERE thread_id = ?1 AND run_id = ?2 AND ordinal <= ?3",
            params![thread_id, run_id, through],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

pub(super) fn of_deleted_thread(
    conn: &Connection,
    thread_id: &str,
) -> rusqlite::Result<Vec<String>> {
    let after = |ordinal: Option<i64>| ordinal.map_or(-1, |ordinal| ordinal + 1);
    let sources: Vec<String> = {
        let mut statement = conn.prepare_cached(DELETED_SOURCES)?;
        statement
            .query_map(params![thread_id], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?
    };
    let (with_fork, _) = shown(conn, thread_id, thread_id)?;
    // Node's largest run number is JavaScript's.
    let last = 9_007_199_254_740_991;
    let mut found = unshown(conn, thread_id, after(with_fork), last)?;
    found.extend(guest_files(conn, thread_id)?);
    for source in sources {
        let (with_fork, without_fork) = shown(conn, &source, thread_id)?;
        let Some(through) = with_fork else { continue };
        found.extend(unshown(conn, &source, after(without_fork), through)?);
    }
    let mut seen = HashSet::new();
    found.retain(|id| seen.insert(id.clone()));
    Ok(found)
}
