//! Putting a thread's files back to a checkpoint: whether the folder is the
//! thread's own, the restore, and what happens to the snapshots it makes
//! obsolete. Snapshots are the owner's data: nothing here discards one.

use std::{
    collections::HashMap,
    path::{Component, Path, PathBuf},
    time::Duration,
};

use ocean_git::{
    list_checkpoint_refs, populated_submodules, resolve_checkpoint_commit,
    restore_checkpoint_with_excludes, run_process_git, save_index,
};
use ocean_orchestrator::RestoreIsolation;
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};

#[derive(Debug, thiserror::Error)]
pub enum RestoreError {
    #[error("Checkpoint ref is unavailable.")]
    Missing,
    #[error("The files could not be restored: {0}")]
    Failed(String),
    /// The folder is partly restored; its earlier state is under `kept_ref`.
    #[error(
        "A failed rewind left the folder partly restored; its earlier state is in {kept_ref}: {detail}"
    )]
    PartlyRestored { kept_ref: String, detail: String },
}

fn failed(error: impl std::fmt::Display) -> RestoreError {
    RestoreError::Failed(error.to_string())
}

fn short_digest(value: &str) -> String {
    let digest = Sha256::digest(value.as_bytes());
    digest
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// `refs/ocean/<scope>/ordinal/<n>` belongs to `refs/ocean/<scope>`.
fn scope_of(checkpoint_ref: &str) -> &str {
    checkpoint_ref
        .rsplit_once("/ordinal/")
        .or_else(|| checkpoint_ref.rsplit_once('/'))
        .map_or(checkpoint_ref, |(scope, _)| scope)
}

/// The snapshots this rewind request already took, oldest first.
fn kept_snapshots(cwd: &Path, base: &str) -> Result<Vec<String>, RestoreError> {
    let scope = scope_of(base)
        .strip_prefix(ocean_git::CHECKPOINT_REF_PREFIX)
        .unwrap_or_default();
    let prefix = format!("{base}-");
    let mut found: Vec<(u64, String)> = list_checkpoint_refs(cwd, Some(scope))
        .map_err(failed)?
        .into_iter()
        .filter_map(|name| {
            let number = name.strip_prefix(&prefix)?.parse().ok()?;
            Some((number, name))
        })
        .collect();
    found.sort();
    Ok(found.into_iter().map(|(_, name)| name).collect())
}

/// One folder to restore during a rewind.
pub struct RestoreTarget {
    pub cwd: PathBuf,
    pub checkpoint_ref: String,
    pub exclude_paths: Vec<String>,
}

/// Restores `checkpoint_ref` into `cwd`. The folder's state before the rewind
/// stays under the returned ref, including after a retry of the same request.
/// A rewind that fails leaves what was staged as it was.
#[allow(dead_code)]
pub fn restore_files(
    cwd: &Path,
    checkpoint_ref: &str,
    request_id: &str,
) -> Result<String, RestoreError> {
    let mut refs = restore_targets(
        &[RestoreTarget {
            cwd: cwd.to_path_buf(),
            checkpoint_ref: checkpoint_ref.to_string(),
            exclude_paths: Vec::new(),
        }],
        request_id,
    )?;
    Ok(refs.pop().map(|(_, safety)| safety).unwrap_or_default())
}

/// Restores all `targets` together. Every target ref is verified before any
/// folder changes, each target gets its own unconditional safety snapshot, and
/// a failure partway rolls back every touched folder in reverse order.
pub fn restore_targets(
    targets: &[RestoreTarget],
    request_id: &str,
) -> Result<Vec<(PathBuf, String)>, RestoreError> {
    for target in targets {
        if resolve_checkpoint_commit(&target.cwd, &target.checkpoint_ref)
            .map_err(failed)?
            .is_none()
        {
            return Err(RestoreError::Missing);
        }
    }
    let digest = short_digest(request_id);
    struct Applied<'a> {
        target: &'a RestoreTarget,
        original: String,
        base: String,
        next_after: usize,
        staging: Option<ocean_git::SavedIndex>,
    }
    let mut applied: Vec<Applied<'_>> = Vec::with_capacity(targets.len());
    let mut failure: Option<String> = None;

    for target in targets {
        let base = format!("{}/pre-rewind-{digest}", scope_of(&target.checkpoint_ref));
        let taken = kept_snapshots(&target.cwd, &base)?;
        let next = taken.len() + 1;
        let safety = format!("{base}-{next}");
        // The first snapshot of this request is how the folder was before it.
        let original = taken.first().unwrap_or(&safety).clone();
        let staging = save_index(&target.cwd, &digest);
        match restore_checkpoint_with_excludes(
            &target.cwd,
            &target.checkpoint_ref,
            &safety,
            &target.exclude_paths,
        ) {
            Ok(_) => applied.push(Applied {
                target,
                original,
                base,
                next_after: next + 1,
                staging,
            }),
            Err(error) => {
                let touched = resolve_checkpoint_commit(&target.cwd, &original)
                    .map_err(failed)?
                    .is_some();
                if touched {
                    applied.push(Applied {
                        target,
                        original,
                        base,
                        next_after: next + 1,
                        staging,
                    });
                } else if let Some(staging) = staging {
                    staging.discard();
                }
                failure = Some(error.to_string());
                break;
            }
        }
    }

    let Some(error) = failure else {
        let mut kept = Vec::with_capacity(applied.len());
        for entry in applied {
            if let Some(staging) = entry.staging {
                staging.discard();
            }
            kept.push((entry.target.cwd.clone(), entry.original));
        }
        return Ok(kept);
    };

    let mut unrecovered: Option<(String, String)> = None;
    for entry in applied.into_iter().rev() {
        let rollback_safety = format!("{}-{}", entry.base, entry.next_after);
        match restore_checkpoint_with_excludes(
            &entry.target.cwd,
            &entry.original,
            &rollback_safety,
            &entry.target.exclude_paths,
        ) {
            Ok(_) => {
                if let Some(staging) = entry.staging {
                    staging.put_back();
                }
            }
            Err(put_back) => {
                unrecovered = Some((entry.original, format!("{error}; {put_back}")));
            }
        }
    }
    if let Some((kept_ref, detail)) = unrecovered {
        return Err(RestoreError::PartlyRestored { kept_ref, detail });
    }
    Err(RestoreError::Failed(error))
}

fn git(cwd: &Path, args: &[&str]) -> Result<(), RestoreError> {
    let output =
        run_process_git(cwd, args, None, 1_000_000, Duration::from_secs(30)).map_err(failed)?;
    if output.code == 0 {
        Ok(())
    } else {
        Err(failed(output.stderr_lossy().trim()))
    }
}

/// Moves the snapshots of discarded turns out of their ordinal names, which a
/// later turn would otherwise take for its own. Each is only renamed once the
/// new name holds the same commit.
pub fn keep_stale_refs(
    cwd: &Path,
    refs: &[&str],
    request_id: &str,
) -> Result<Vec<String>, RestoreError> {
    let request = short_digest(request_id);
    let mut kept = Vec::new();
    for name in refs {
        let Some(commit) = resolve_checkpoint_commit(cwd, name).map_err(failed)? else {
            continue;
        };
        let ordinal = name.rsplit_once('/').map_or("", |(_, ordinal)| ordinal);
        let target = format!(
            "{}/discarded-{request}-{ordinal}-{}",
            scope_of(name),
            &commit[..commit.len().min(12)]
        );
        match resolve_checkpoint_commit(cwd, &target).map_err(failed)? {
            Some(existing) if existing == commit => {}
            Some(_) => return Err(failed(format!("{target} holds another snapshot"))),
            // The empty old value refuses to overwrite.
            None => git(cwd, &["update-ref", &target, &commit, ""])?,
        }
        // Removes the old name only while it still holds the copied commit.
        git(cwd, &["update-ref", "-d", name, &commit])?;
        kept.push(target);
    }
    for submodule in populated_submodules(cwd) {
        keep_stale_refs(&submodule, refs, request_id)?;
    }
    Ok(kept)
}

/// What Git and sandboxes resolve a path to: the nearest real ancestor plus
/// what is missing.
fn real_location(target: &Path) -> PathBuf {
    let mut missing = Vec::new();
    let mut cursor = std::path::absolute(target).unwrap_or_else(|_| target.to_path_buf());
    let mut real = loop {
        if let Ok(real) = std::fs::canonicalize(&cursor) {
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
    // `..` in a missing tail does not reach above what exists.
    real.components()
        .filter(|part| *part != Component::CurDir)
        .collect()
}

fn overlaps(left: &Path, right: &Path) -> bool {
    left.starts_with(right) || right.starts_with(left)
}

pub(super) fn in_task_folder(conn: &Connection, path: &str) -> rusqlite::Result<bool> {
    Ok(crate::task_folder_store::find_containing_conn(conn, path)?.is_some())
}

struct Other {
    id: String,
    project_id: String,
    worktree: Option<String>,
    parent: Option<String>,
    relationship: Option<String>,
    side_chat: bool,
}

fn paths_by_thread(conn: &Connection, sql: &str) -> rusqlite::Result<HashMap<String, Vec<String>>> {
    let mut statement = conn.prepare(sql)?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
    })?;
    let mut paths: HashMap<String, Vec<String>> = HashMap::new();
    for row in rows {
        let (thread, path) = row?;
        if let Some(path) = path {
            paths.entry(thread).or_default().push(path);
        }
    }
    Ok(paths)
}

/// A side chat that only answered questions and has nothing left to run.
fn idle_side_chat(conn: &Connection, thread_id: &str) -> rusqlite::Result<bool> {
    Ok(!conn
        .prepare_cached(
            "SELECT 1 FROM orchestration_v2_projection_turn_items
             WHERE thread_id = ?1 AND type IN ('command_execution', 'file_change', 'dynamic_tool')
             UNION ALL
             SELECT 1 FROM orchestration_v2_projection_runs
             WHERE thread_id = ?1
               AND status IN ('queued', 'preparing', 'starting', 'running', 'waiting')",
        )?
        .exists(params![thread_id])?)
}

/// Whether the thread is a subagent working under `ancestor`.
fn subagent_of(threads: &HashMap<&str, &Other>, thread: &Other, ancestor: &str) -> bool {
    let mut current = thread;
    let mut seen = Vec::new();
    while !seen.contains(&current.id.as_str()) {
        seen.push(current.id.as_str());
        if current.relationship.as_deref() != Some("subagent") {
            return false;
        }
        let Some(parent) = current.parent.as_deref() else {
            return false;
        };
        if parent == ancestor {
            return true;
        }
        let Some(next) = threads.get(parent) else {
            return false;
        };
        current = next;
    }
    false
}

/// `isCheckpointRestoreIsolated`.
pub(super) fn isolation(
    conn: &Connection,
    thread_id: &str,
    scope_cwd: &str,
) -> rusqlite::Result<RestoreIsolation> {
    let worktree: Option<String> = conn.query_row(
        "SELECT json_extract(payload_json, '$.worktreePath')
         FROM orchestration_v2_projection_threads WHERE thread_id = ?1",
        params![thread_id],
        |row| row.get(0),
    )?;
    let Some(worktree) = worktree else {
        return Ok(RestoreIsolation::Shared);
    };
    let restored = real_location(Path::new(scope_cwd));
    if restored != real_location(Path::new(&worktree)) {
        return Ok(RestoreIsolation::Shared);
    }
    let mut restored_folders = vec![restored];
    if let Some(task_folder) = crate::task_folder_store::find_containing_conn(conn, &worktree)? {
        for repository in task_folder.repositories {
            restored_folders.push(real_location(Path::new(&repository.worktree_path)));
        }
    }
    let threads: Vec<Other> = {
        let mut statement = conn.prepare(
            "SELECT thread_id, project_id,
                    json_extract(payload_json, '$.worktreePath'),
                    json_extract(payload_json, '$.lineage.parentThreadId'),
                    json_extract(payload_json, '$.lineage.relationshipToParent'),
                    json_extract(payload_json, '$.lineage.sideChat')
             FROM orchestration_v2_projection_threads
             WHERE deleted_at IS NULL
             ORDER BY archived_at IS NOT NULL, updated_at ASC, thread_id ASC",
        )?;
        statement
            .query_map([], |row| {
                Ok(Other {
                    id: row.get(0)?,
                    project_id: row.get(1)?,
                    worktree: row.get(2)?,
                    parent: row.get(3)?,
                    relationship: row.get(4)?,
                    side_chat: row.get::<_, Option<bool>>(5)? == Some(true),
                })
            })?
            .collect::<rusqlite::Result<_>>()?
    };
    let by_id: HashMap<&str, &Other> = threads
        .iter()
        .map(|thread| (thread.id.as_str(), thread))
        .collect();
    let scopes = paths_by_thread(
        conn,
        "SELECT thread_id, json_extract(payload_json, '$.cwd')
         FROM orchestration_v2_projection_checkpoint_scopes",
    )?;
    let sessions = paths_by_thread(
        conn,
        "SELECT binding.thread_id, json_extract(session.payload_json, '$.cwd')
         FROM orchestration_v2_projection_provider_sessions AS session
         JOIN orchestration_v2_projection_provider_session_bindings AS binding
           ON binding.provider_session_id = session.provider_session_id
         WHERE session.status <> 'stopped' AND json_extract(session.payload_json,
           '$.capabilities.sessions.supportsMultipleProviderThreadsPerSession') = 0",
    )?;
    let mut unproven = false;
    for other in &threads {
        if other.id == thread_id {
            continue;
        }
        if other.worktree.as_deref() == Some(worktree.as_str()) {
            if other.side_chat && idle_side_chat(conn, &other.id)? {
                continue;
            }
            if other.side_chat || subagent_of(&by_id, other, thread_id) {
                unproven = true;
                continue;
            }
        }
        let mut paths: Vec<String> = other.worktree.iter().cloned().collect();
        paths.extend(scopes.get(&other.id).into_iter().flatten().cloned());
        paths.extend(sessions.get(&other.id).into_iter().flatten().cloned());
        if other.worktree.is_none() {
            let root: Option<String> = conn
                .query_row(
                    "SELECT workspace_root FROM projection_projects WHERE project_id = ?1",
                    params![other.project_id],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(root) = root else {
                return Ok(RestoreIsolation::Shared);
            };
            paths.push(root);
        }
        if paths.iter().any(|path| {
            let candidate = real_location(Path::new(path));
            restored_folders
                .iter()
                .any(|folder| overlaps(folder, &candidate))
        }) {
            return Ok(RestoreIsolation::Shared);
        }
    }
    Ok(if unproven {
        RestoreIsolation::Unproven
    } else {
        RestoreIsolation::Isolated
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::orchestrator::snapshots::{checkpoint_ref, is_scope_snapshot_ref, scope_ref_base};
    use ocean_git::{CaptureOptions, capture_checkpoint};

    fn run_git(cwd: &Path, args: &[&str]) -> String {
        let out = run_process_git(cwd, args, None, 1_000_000, Duration::from_secs(30)).unwrap();
        assert_eq!(out.code, 0, "git {:?}: {}", args, out.stderr_lossy());
        out.stdout_lossy()
    }

    #[test]
    fn kept_pre_rewind_and_discarded_refs_are_cleaned_with_scope_and_block_nothing() {
        let dir = std::env::temp_dir().join(format!("ocean-rewind-refs-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        run_git(&dir, &["init", "-b", "main"]);
        run_git(&dir, &["config", "user.name", "Test"]);
        run_git(&dir, &["config", "user.email", "test@example.invalid"]);
        std::fs::write(dir.join("app.txt"), "v0\n").unwrap();
        run_git(&dir, &["add", "-A"]);
        run_git(&dir, &["commit", "-m", "init"]);

        let scope = "scope-deleted-chat";
        let other_scope = "scope-live-chat";
        let base = scope_ref_base(scope);

        let cp0 = checkpoint_ref(scope, 0);
        let cp1 = checkpoint_ref(scope, 1);
        let other_cp0 = checkpoint_ref(other_scope, 0);
        capture_checkpoint(&dir, &cp0, &CaptureOptions::default()).unwrap();
        capture_checkpoint(&dir, &other_cp0, &CaptureOptions::default()).unwrap();

        std::fs::write(dir.join("app.txt"), "v1\n").unwrap();
        capture_checkpoint(&dir, &cp1, &CaptureOptions::default()).unwrap();

        // Two rewinds (including a retry with the same request id) + discarded ref.
        let kept1 = restore_files(&dir, &cp0, "req-1").unwrap();
        std::fs::write(dir.join("app.txt"), "wip\n").unwrap();
        let kept1_retry = restore_files(&dir, &cp0, "req-1").unwrap();
        assert_eq!(kept1, kept1_retry);
        let kept2 = restore_files(&dir, &cp0, "req-2").unwrap();
        assert!(kept1.starts_with(&format!("{base}pre-rewind-")));
        assert!(kept2.starts_with(&format!("{base}pre-rewind-")));
        let discarded = keep_stale_refs(&dir, &[&cp1], "req-2").unwrap();
        assert_eq!(discarded.len(), 1);
        assert!(discarded[0].starts_with(&format!("{base}discarded-")));

        // Subsequent capture and diff still work unaffected by kept refs.
        std::fs::write(dir.join("app.txt"), "after-rewind\n").unwrap();
        capture_checkpoint(&dir, &cp1, &CaptureOptions::default()).unwrap();

        let all_before = run_git(&dir, &["for-each-ref", "--format=%(refname)"]);
        let to_delete: Vec<&str> = all_before
            .lines()
            .filter(|name| is_scope_snapshot_ref(name, &base))
            .collect();
        // Expect: ordinal/0, ordinal/1, pre-rewind (req-1 -1, req-1 -2, req-2 -1), discarded.
        assert!(to_delete.len() >= 6, "refs: {to_delete:?}");

        let stdin: String = to_delete
            .iter()
            .map(|name| format!("delete {name}\0\0"))
            .collect();
        let del = run_process_git(
            &dir,
            &["update-ref", "--no-deref", "-z", "--stdin"],
            Some(stdin.as_bytes()),
            1_000_000,
            Duration::from_secs(30),
        )
        .unwrap();
        assert_eq!(del.code, 0, "{}", del.stderr_lossy());

        let all_after = run_git(&dir, &["for-each-ref", "--format=%(refname)"]);
        assert!(
            all_after.lines().all(|name| !name.starts_with(&base)),
            "leaked refs under {base}: {all_after}"
        );
        assert!(
            all_after.lines().any(|name| name == other_cp0),
            "foreign scope ref should survive: {all_after}"
        );
        assert!(
            all_after.lines().any(|name| name == "refs/heads/main"),
            "branch ref should survive: {all_after}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
