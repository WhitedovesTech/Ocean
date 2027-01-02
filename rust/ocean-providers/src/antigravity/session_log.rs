//! Read-only Antigravity session SQLite log reader matching
//! `apps/server/src/provider/acp/AntigravityTurnOutcome.ts`.
//!
//! Opens `conversations/<sessionId>.db` strictly read-only, verifies it is not
//! a symlink, and inspects only steps added after `start_index`.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};

use super::errors::{AntigravityTurnFailure, classify_turn_failure};

const ERROR_STEP_TYPE: i64 = 17;
const PLANNER_RESPONSE_STEP_TYPE: i64 = 15;
const MAX_ERROR_PAYLOAD_BYTES: i64 = 16_384;
const MAX_PLANNER_PAYLOAD_BYTES: i64 = 1024 * 1024;
const DONE_STEP_STATUS: i64 = 3;
const STEP_PLANNER_RESPONSE: u64 = 20;
const PLANNER_TOOL_CALLS: u64 = 7;
const USER_INPUT_STEP_TYPE: i64 = 14;
const CHECKPOINT_STEP_TYPE: i64 = 23;
const STEP_USER_INPUT: u64 = 19;
const USER_INPUT_TEXT: u64 = 2;

fn is_valid_session_id(session_id: &str) -> bool {
    !session_id.is_empty()
        && session_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Returns the unlinked regular database file path for `session_id`, if present.
pub fn conversation_db_path(profile_dir: &Path, session_id: &str) -> Option<PathBuf> {
    if !is_valid_session_id(session_id) {
        return None;
    }
    let dir = profile_dir.join("antigravity-acp").join("conversations");
    let dir_meta = std::fs::symlink_metadata(&dir).ok()?;
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return None;
    }
    let file = dir.join(format!("{session_id}.db"));
    let file_meta = std::fs::symlink_metadata(&file).ok()?;
    if file_meta.file_type().is_symlink() || !file_meta.is_file() {
        return None;
    }
    Some(file)
}

fn open_read_only(path: &Path) -> Option<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags).ok()?;
    let _ = conn.busy_timeout(std::time::Duration::from_millis(100));
    let has_steps: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'steps'",
            [],
            |row| row.get(0),
        )
        .ok();
    has_steps.map(|_| conn)
}

/// Reads the highest step index currently in the session log (`-1` if absent or unreadable).
pub fn read_last_step_index(profile_dir: &Path, session_id: &str) -> i64 {
    let Some(path) = conversation_db_path(profile_dir, session_id) else {
        return -1;
    };
    let Some(conn) = open_read_only(&path) else {
        return -1;
    };
    conn.query_row("SELECT max(idx) FROM steps", [], |row| {
        row.get::<_, Option<i64>>(0)
    })
    .ok()
    .flatten()
    .unwrap_or(-1)
}

/// Inspects steps added after `start_index` for an upstream API error reported as `end_turn`.
pub fn inspect_session_log_outcome(
    profile_dir: &Path,
    session_id: &str,
    start_index: i64,
    stop_reason: &str,
) -> Option<AntigravityTurnFailure> {
    let Some(path) = conversation_db_path(profile_dir, session_id) else {
        return classify_turn_failure(stop_reason, None, false);
    };
    let Some(conn) = open_read_only(&path) else {
        return classify_turn_failure(stop_reason, None, false);
    };
    let last_step: Option<(i64, Vec<u8>)> = conn
        .query_row(
            "SELECT step_type, substr(step_payload, 1, ?1) FROM steps WHERE idx > ?2 ORDER BY idx DESC LIMIT 1",
            rusqlite::params![MAX_ERROR_PAYLOAD_BYTES, start_index],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .ok();
    let reached_model: bool = conn
        .query_row(
            "SELECT 1 FROM steps WHERE idx > ?1 AND step_type = ?2 LIMIT 1",
            rusqlite::params![start_index, PLANNER_RESPONSE_STEP_TYPE],
            |_| Ok(true),
        )
        .unwrap_or(false);
    let error_text = match last_step {
        Some((step_type, payload)) if step_type == ERROR_STEP_TYPE => {
            Some(String::from_utf8_lossy(&payload).into_owned())
        }
        _ => None,
    };
    classify_turn_failure(stop_reason, error_text.as_deref(), reached_model)
}

/// Whether the newest step after `start_index` is a finished planner reply that
/// asks for no tool, or the checkpoint a `/compact` ends with, so nothing is
/// left to do.
pub fn reply_is_final(profile_dir: &Path, session_id: &str, start_index: i64) -> bool {
    let read = || -> Option<bool> {
        let conn = open_read_only(&conversation_db_path(profile_dir, session_id)?)?;
        let (idx, kind, status, format, payload): (i64, i64, Option<i64>, i64, Vec<u8>) = conn
            .query_row(
                "SELECT idx, step_type, status, step_format, step_payload FROM steps WHERE idx > ?1 AND length(step_payload) <= ?2 AND idx = (SELECT max(idx) FROM steps)",
                rusqlite::params![start_index, MAX_PLANNER_PAYLOAD_BYTES],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .ok()?;
        if kind == CHECKPOINT_STEP_TYPE && status == Some(DONE_STEP_STATUS) {
            let input: Vec<u8> = conn
                .query_row(
                    "SELECT step_payload FROM steps WHERE idx = ?1 AND idx > ?2 AND step_type = ?3 AND step_format = 0 AND length(step_payload) <= ?4",
                    rusqlite::params![
                        idx - 1,
                        start_index,
                        USER_INPUT_STEP_TYPE,
                        MAX_PLANNER_PAYLOAD_BYTES
                    ],
                    |row| row.get(0),
                )
                .ok()?;
            return Some(is_compact_input(&input));
        }
        if kind != PLANNER_RESPONSE_STEP_TYPE || status != Some(DONE_STEP_STATUS) || format != 0 {
            return Some(false);
        }
        let planner = super::session_files::fields(&payload)?
            .into_iter()
            .find_map(|(field, value)| (field == STEP_PLANNER_RESPONSE).then_some(value))?;
        Some(
            super::session_files::fields(planner)?
                .iter()
                .all(|(field, _)| *field != PLANNER_TOOL_CALLS),
        )
    };
    read().unwrap_or(false)
}

fn is_compact_input(payload: &[u8]) -> bool {
    let first = |bytes, number| {
        super::session_files::fields(bytes)?
            .into_iter()
            .find_map(|(field, value)| (field == number).then_some(value))
    };
    first(payload, STEP_USER_INPUT)
        .and_then(|input| first(input, USER_INPUT_TEXT))
        .is_some_and(|text| text.trim_ascii() == b"/compact")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_post_prompt_error_step_and_rejects_bad_ids() {
        let dir = std::env::temp_dir().join(format!("ocean-ag-log-{}", std::process::id()));
        let conv = dir.join("antigravity-acp").join("conversations");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&conv);
        let db_path = conv.join("ses-1.db");
        if let Ok(conn) = Connection::open(&db_path) {
            let _ = conn.execute(
                "CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER, step_payload BLOB)",
                [],
            );
            let _ = conn.execute(
                "INSERT INTO steps (idx, step_type, step_payload) VALUES (1, 15, X'6f6b')",
                [],
            );
            let baseline = read_last_step_index(&dir, "ses-1");
            assert_eq!(baseline, 1);
            assert!(inspect_session_log_outcome(&dir, "ses-1", baseline, "end_turn").is_none());
            let _ = conn.execute(
                "INSERT INTO steps (idx, step_type, step_payload) VALUES (2, 17, ?1)",
                rusqlite::params![
                    b"Error 429, Message: Quota hit, Status: RESOURCE_EXHAUSTED".as_slice()
                ],
            );
            let failure = inspect_session_log_outcome(&dir, "ses-1", baseline, "end_turn");
            assert_eq!(
                failure.as_ref().map(|f| f.failure["class"].as_str()),
                Some(Some("usage_limit"))
            );
        }
        assert_eq!(conversation_db_path(&dir, "../escape"), None);
        // A finished /compact ends in a checkpoint, not in a planner reply.
        if let Ok(conn) = Connection::open(conv.join("ses-2.db")) {
            let _ = conn.execute(
                "CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER, status INTEGER, step_format INTEGER, step_payload BLOB)",
                [],
            );
            // Step field 19 (the input), holding its field 2, the text.
            let input = [&[0x9a, 0x01, 10, 0x12, 8][..], b"/compact"].concat();
            let _ = conn.execute(
                "INSERT INTO steps VALUES (1, 14, 3, 0, ?1), (2, 23, 3, 0, X'')",
                rusqlite::params![input],
            );
            assert!(reply_is_final(&dir, "ses-2", -1));
            assert!(
                !reply_is_final(&dir, "ses-2", 1),
                "the input was an earlier prompt's"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
