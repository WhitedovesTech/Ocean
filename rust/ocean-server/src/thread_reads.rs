//! `orchestration.getThreadTitles`, `getThreadLinkMetadata` and
//! `getWorktreeThreadIds`: small reads of the thread projection.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};
use serde_json::{Map, Value, json};

use crate::{node_paths, path_safety::is_network_path, worktree_rpc::same_or_inside};

pub(crate) fn is_method(tag: &str) -> bool {
    matches!(
        tag,
        "orchestration.getThreadTitles"
            | "orchestration.getThreadLinkMetadata"
            | "orchestration.getWorktreeThreadIds"
    )
}

type Read = fn(&Connection, &Value) -> rusqlite::Result<Value>;

pub(crate) fn answer(database: Option<&Path>, tag: &str, payload: &Value) -> Result<Value, Value> {
    let (message, read): (&str, Read) = match tag {
        "orchestration.getThreadTitles" => ("Failed to load thread titles", titles),
        "orchestration.getThreadLinkMetadata" => ("Failed to load thread link metadata", links),
        _ => ("Failed to load the worktree's threads", worktree_threads),
    };
    let failed = || json!({ "_tag": "OrchestrationV2GetShellSnapshotError", "message": message });
    let database = database.ok_or_else(failed)?;
    Connection::open_with_flags(database, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .and_then(|connection| {
            connection.busy_timeout(std::time::Duration::from_secs(5))?;
            read(&connection, payload)
        })
        .map_err(|error| {
            eprintln!("{message}: {error}");
            failed()
        })
}

/// The live threads among the asked ids, each as `row` shows it.
fn asked(
    connection: &Connection,
    payload: &Value,
    row: impl Fn(String, String) -> Value,
) -> rusqlite::Result<Value> {
    let ids = payload["threadIds"].to_string();
    let mut statement = connection.prepare(
        "SELECT thread_id, title, project_id FROM orchestration_v2_projection_threads
         WHERE deleted_at IS NULL AND thread_id IN (SELECT value FROM json_each(?1))",
    )?;
    let found = statement.query_map([ids], |columns| {
        let id: String = columns.get(0)?;
        Ok((id, row(columns.get(1)?, columns.get(2)?)))
    })?;
    Ok(Value::Object(
        found.collect::<rusqlite::Result<Map<_, _>>>()?,
    ))
}

fn titles(connection: &Connection, payload: &Value) -> rusqlite::Result<Value> {
    asked(connection, payload, |title, _| json!(title))
}

fn links(connection: &Connection, payload: &Value) -> rusqlite::Result<Value> {
    asked(
        connection,
        payload,
        |title, project| json!({ "title": title, "projectId": project }),
    )
}

/// Every thread, archived too, bound to the worktree or a folder inside it.
fn worktree_threads(connection: &Connection, payload: &Value) -> rusqlite::Result<Value> {
    let wanted = payload["worktreePath"].as_str().unwrap_or_default().trim();
    // Touching a network path signs in to its host, so those stay as written.
    let real = |path: &str| {
        if is_network_path(path) {
            return path.to_string();
        }
        node_paths::real_path(Path::new(path))
            .ok()
            .flatten()
            .map(PathBuf::into_os_string)
            .and_then(|path| path.into_string().ok())
            .unwrap_or_else(|| path.to_string())
    };
    let wanted_real = real(wanted);
    let mut statement = connection.prepare(
        "SELECT thread_id, json_extract(payload_json, '$.worktreePath')
         FROM orchestration_v2_projection_threads
         WHERE deleted_at IS NULL
           AND json_extract(payload_json, '$.worktreePath') IS NOT NULL",
    )?;
    let bound = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let ids: Vec<String> = bound
        .into_iter()
        .filter(|(_, folder)| {
            same_or_inside(wanted, folder) || same_or_inside(&wanted_real, &real(folder))
        })
        .map(|(id, _)| id)
        .collect();
    Ok(json!({ "threadIds": ids }))
}
