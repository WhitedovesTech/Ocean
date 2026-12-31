//! Persistence for `task_folders`, matching Node's `workspace/TaskFolderStore.ts`.

use std::path::{Component, Path, PathBuf};

use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{node_paths, path_safety, writer::WriterHandle};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TaskFolderRepository {
    pub repository_path: String,
    pub worktree_path: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TaskFolder {
    pub root: String,
    pub project_id: String,
    pub project_root: String,
    pub anchor: String,
    pub project_path: String,
    pub project_is_worktree: bool,
    pub repositories: Vec<TaskFolderRepository>,
    pub base_branch: Option<String>,
}

impl TaskFolder {
    pub(crate) fn to_json(&self) -> Value {
        let mut value = json!({
            "root": self.root,
            "projectId": self.project_id,
            "projectRoot": self.project_root,
            "anchor": self.anchor,
            "projectPath": self.project_path,
            "projectIsWorktree": self.project_is_worktree,
            "repositories": self.repositories,
        });
        if let Some(base_branch) = self.base_branch.as_deref().filter(|b| !b.is_empty()) {
            value["baseBranch"] = json!(base_branch);
        }
        value
    }
}

/// Nearest existing ancestor resolved through links plus any missing tail.
pub(crate) fn real_location(target: &Path) -> PathBuf {
    let mut missing = Vec::new();
    let mut cursor = std::path::absolute(target).unwrap_or_else(|_| target.to_path_buf());
    let mut real = loop {
        if !path_safety::is_network_path(&cursor.to_string_lossy())
            && let Ok(real) = path_safety::canonicalize_strip_verbatim(&cursor)
        {
            break real;
        }
        let Some(parent) = cursor.parent() else {
            break cursor;
        };
        if let Some(name) = cursor.file_name() {
            missing.push(name.to_os_string());
        }
        cursor = parent.to_path_buf();
    };
    real.extend(missing.into_iter().rev());
    real.components()
        .filter(|part| *part != Component::CurDir)
        .collect()
}

fn has_table(conn: &Connection) -> rusqlite::Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'task_folders'",
            [],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<TaskFolder> {
    let repositories_json: String = row.get(6)?;
    let repositories: Vec<TaskFolderRepository> = serde_json::from_str(&repositories_json)
        .map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                6,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?;
    let base_branch: Option<String> = row.get(7)?;
    Ok(TaskFolder {
        root: row.get(0)?,
        project_id: row.get(1)?,
        project_root: row.get(2)?,
        anchor: row.get(3)?,
        project_path: row.get(4)?,
        project_is_worktree: row.get::<_, i64>(5)? != 0,
        repositories,
        base_branch: base_branch.filter(|branch| !branch.is_empty()),
    })
}

fn candidates_for(target: &str) -> Vec<String> {
    let current = std::env::current_dir().unwrap_or_default();
    let named = node_paths::resolve(&current, target);
    let real = real_location(&named);
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for path in named.ancestors().chain(real.ancestors()) {
        let text = path.to_string_lossy().into_owned();
        if seen.insert(text.clone()) {
            out.push(text);
        }
    }
    out
}

pub(crate) fn find_containing_conn(
    conn: &Connection,
    target: &str,
) -> rusqlite::Result<Option<TaskFolder>> {
    if !node_paths::is_absolute(target) || !has_table(conn)? {
        return Ok(None);
    }
    let candidates = candidates_for(target);
    if candidates.is_empty() {
        return Ok(None);
    }
    let placeholders = (1..=candidates.len())
        .map(|i| format!("?{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT root, project_id, project_root, anchor, project_path,
                project_is_worktree, repositories_json, base_branch
         FROM task_folders
         WHERE root IN ({placeholders}) OR real_root IN ({placeholders})
         ORDER BY length(root) DESC
         LIMIT 1"
    );
    let params = rusqlite::params_from_iter(candidates.iter().map(String::as_str));
    conn.query_row(&sql, params, from_row).optional()
}

pub(crate) fn find_containing(
    db_path: &Path,
    target: &str,
) -> rusqlite::Result<Option<TaskFolder>> {
    if !node_paths::is_absolute(target) {
        return Ok(None);
    }
    let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    find_containing_conn(&conn, target)
}

pub(crate) fn put(
    writer: &WriterHandle,
    task_folder: &TaskFolder,
    created_at: &str,
) -> Result<(), String> {
    let repositories_json =
        serde_json::to_string(&task_folder.repositories).map_err(|error| error.to_string())?;
    let real_root = real_location(Path::new(&task_folder.root))
        .to_string_lossy()
        .into_owned();
    let folder = task_folder.clone();
    let created_at = created_at.to_string();
    let base_branch = folder.base_branch.filter(|b| !b.is_empty());
    writer
        .run(move |conn| {
            conn.execute(
                "INSERT INTO task_folders (
                    root, real_root, project_id, project_root, anchor, project_path,
                    project_is_worktree, repositories_json, base_branch, created_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                ON CONFLICT (root) DO UPDATE SET
                    real_root = excluded.real_root,
                    project_path = excluded.project_path,
                    project_is_worktree = excluded.project_is_worktree,
                    repositories_json = excluded.repositories_json,
                    base_branch = excluded.base_branch",
                params![
                    folder.root,
                    real_root,
                    folder.project_id,
                    folder.project_root,
                    folder.anchor,
                    folder.project_path,
                    i64::from(folder.project_is_worktree),
                    repositories_json,
                    base_branch,
                    created_at,
                ],
            )?;
            Ok::<_, rusqlite::Error>(())
        })
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())
}

#[allow(dead_code)]
pub(crate) fn remove(writer: &WriterHandle, root: &str) -> Result<(), String> {
    let root = root.to_string();
    writer
        .run(move |conn| {
            conn.execute("DELETE FROM task_folders WHERE root = ?1", params![root])?;
            Ok::<_, rusqlite::Error>(())
        })
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())
}
