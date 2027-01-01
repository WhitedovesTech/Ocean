//! Exact-text SHA-256 approvals for a project's `worktreeLayout` commands,
//! matching Node's `LayoutCommandApprovals.ts` and
//! `LayoutCommandApprovalWrites.ts`.
//!
//! Only `workspace.approveLayoutCommands` calls `set`: nothing an agent can
//! invoke may record or withdraw an approval.

use std::path::Path;

use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{task_folders, writer::WriterHandle};

fn failed() -> Value {
    task_folders::error(
        "approve",
        "Could not read the worktree layout command approvals.",
    )
}

/// Lowercase hex SHA-256 of the exact UTF-8 command text.
pub(crate) fn command_hash(command: &str) -> String {
    Sha256::digest(command.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub(crate) fn is_approved_conn(
    conn: &Connection,
    project_id: &str,
    kind: &str,
    command: &str,
) -> rusqlite::Result<bool> {
    let stored: Option<String> = conn
        .query_row(
            "SELECT command_hash FROM layout_command_approvals
             WHERE project_id = ?1 AND kind = ?2",
            params![project_id, kind],
            |row| row.get(0),
        )
        .optional()?;
    Ok(stored.is_some_and(|hash| hash == command_hash(command)))
}

pub(crate) fn is_approved(
    db_path: &Path,
    project_id: &str,
    kind: &str,
    command: &str,
) -> Result<bool, Value> {
    let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|_| failed())?;
    conn.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(|_| failed())?;
    is_approved_conn(&conn, project_id, kind, command).map_err(|_| failed())
}

/// Records an approval for the exact text of `command`, or withdraws it when
/// `command` is `None`.
pub(crate) fn set(
    writer: &WriterHandle,
    project_id: &str,
    kind: &str,
    command: Option<&str>,
    approved_at: &str,
) -> Result<(), Value> {
    let project_id = project_id.to_string();
    let kind = kind.to_string();
    let hash = command.map(command_hash);
    let approved_at = approved_at.to_string();
    writer
        .run(move |conn| match hash {
            None => {
                conn.execute(
                    "DELETE FROM layout_command_approvals WHERE project_id = ?1 AND kind = ?2",
                    params![project_id, kind],
                )?;
                Ok::<_, rusqlite::Error>(())
            }
            Some(hash) => {
                conn.execute(
                    "INSERT INTO layout_command_approvals (project_id, kind, command_hash, approved_at)
                     VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT (project_id, kind) DO UPDATE SET
                         command_hash = excluded.command_hash,
                         approved_at = excluded.approved_at",
                    params![project_id, kind, hash, approved_at],
                )?;
                Ok::<_, rusqlite::Error>(())
            }
        })
        .map_err(|_| failed())?
        .map_err(|_| failed())
}
