//! Putting a thread's files back to a checkpoint: whether the folder is the
//! thread's own, the restore, and what happens to the snapshots it makes
//! obsolete. Snapshots are the owner's data: nothing here discards one.

use std::{
    collections::HashMap,
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Component, Path, PathBuf},
    time::Duration,
};

use ocean_git::{
    CaptureOptions, capture_checkpoint, index_locked, list_checkpoint_refs, populated_submodules,
    resolve_checkpoint_commit, restore_checkpoint_with_excludes, run_process_git, save_index,
};
use ocean_orchestrator::RestoreIsolation;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::OwnedMutexGuard;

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

/// Whether the folder holds exactly what the snapshot does, seen by taking
/// another one. A doubt counts as no.
fn holds_snapshot(target: &RestoreTarget, snapshot: &str) -> bool {
    let check = format!("{snapshot}-check");
    let options = CaptureOptions {
        allow_over_limit: true,
        exclude_paths: target.exclude_paths.clone(),
        ..CaptureOptions::default()
    };
    let tree = |name: &str| {
        let spec = format!("{name}^{{tree}}");
        run_process_git(
            &target.cwd,
            &["rev-parse", "--verify", &spec],
            None,
            1_000_000,
            Duration::from_secs(30),
        )
        .ok()
        .filter(|out| out.code == 0)
        .map(|out| out.stdout)
    };
    let same = capture_checkpoint(&target.cwd, &check, &options).is_ok()
        && tree(&check).is_some_and(|held| Some(held) == tree(snapshot));
    let _ = run_process_git(
        &target.cwd,
        &["update-ref", "-d", &check],
        None,
        1_000_000,
        Duration::from_secs(30),
    );
    same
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
#[derive(Clone)]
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

/// What a rewind holds: no settle script runs in the folder, and nothing is
/// removing, recreating or adding to it.
pub(crate) type Lease = (OwnedMutexGuard<()>, OwnedMutexGuard<()>);

pub(crate) async fn take_lease(worktree: Option<String>) -> Option<Lease> {
    let path = worktree.as_deref()?;
    let script = crate::worktree_lease::hold_script(path).await;
    Some((script, crate::worktree_lease::hold(path).await))
}

/// Restores `targets` and hands the lease back. It travels with the blocking
/// work, so a caller that gives up does not release it while files still change.
pub(crate) async fn restore_holding(
    lease: Option<Lease>,
    targets: Vec<RestoreTarget>,
    request_id: String,
) -> Result<Option<Lease>, RestoreError> {
    if targets.is_empty() {
        return Ok(lease);
    }
    let (lease, restored) = tokio::task::spawn_blocking(move || {
        let restored = restore_targets(&targets, &request_id);
        (lease, restored)
    })
    .await
    .map_err(|error| RestoreError::Failed(error.to_string()))?;
    restored?;
    Ok(lease)
}

#[cfg(test)]
pub(crate) async fn restore_under_lease(
    worktree: Option<String>,
    targets: Vec<RestoreTarget>,
    request_id: String,
) -> Result<Option<Lease>, RestoreError> {
    restore_holding(take_lease(worktree).await, targets, request_id).await
}

/// Fails as [`restore_targets`] would before it changes anything, so a rewind
/// that cannot restore the files does not cut the provider's history either.
pub fn verify_restorable(targets: &[RestoreTarget]) -> Result<(), RestoreError> {
    for target in targets {
        if resolve_checkpoint_commit(&target.cwd, &target.checkpoint_ref)
            .map_err(failed)?
            .is_none()
        {
            return Err(RestoreError::Missing);
        }
        if index_locked(&target.cwd).map_err(failed)? {
            return Err(failed("another Git operation holds index.lock"));
        }
    }
    Ok(())
}

/// Restores all `targets` together under sorted per-folder locks
/// (`worktree_lease::lock_cwds`). Every target ref is verified before any
/// folder changes, each target gets its own unconditional safety snapshot, and
/// every exit path after the first target is touched (errors in
/// `kept_snapshots`, `resolve_checkpoint_commit`, `restore_checkpoint`, or a
/// panic) rolls back all touched folders and their saved indexes in reverse
/// order, reporting every unrecovered safety ref.
pub fn restore_targets(
    targets: &[RestoreTarget],
    request_id: &str,
) -> Result<Vec<(PathBuf, String)>, RestoreError> {
    #[cfg(test)]
    {
        restore_targets_inner(targets, request_id, None)
    }
    #[cfg(not(test))]
    {
        restore_targets_inner(targets, request_id)
    }
}

#[cfg(test)]
#[derive(Clone, Copy)]
enum Fault {
    KeptSnapshotsErr(usize),
    ResolveAfterFailErr(usize),
    PanicOnTarget(usize),
    KeptSnapshotsAndFailAllRollbacks(usize),
}

fn restore_targets_inner(
    targets: &[RestoreTarget],
    request_id: &str,
    #[cfg(test)] fault: Option<Fault>,
) -> Result<Vec<(PathBuf, String)>, RestoreError> {
    let cwds: Vec<PathBuf> = targets.iter().map(|target| target.cwd.clone()).collect();
    // Fixed sorted canonical order prevents deadlocks across multi-repo rewinds.
    let _folder_guards = crate::worktree_lease::lock_cwds(&cwds);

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
    let mut panicked: Option<Box<dyn std::any::Any + Send>> = None;

    let forward = catch_unwind(AssertUnwindSafe(|| {
        for (index, target) in targets.iter().enumerate() {
            #[cfg(not(test))]
            let _ = index;
            #[cfg(test)]
            if matches!(fault, Some(Fault::PanicOnTarget(i)) if i == index) {
                #[allow(clippy::panic)]
                {
                    panic!("injected rewind panic");
                }
            }
            let base = format!("{}/pre-rewind-{digest}", scope_of(&target.checkpoint_ref));
            let taken = {
                #[cfg(test)]
                if matches!(
                    fault,
                    Some(Fault::KeptSnapshotsErr(i) | Fault::KeptSnapshotsAndFailAllRollbacks(i))
                        if i == index
                ) {
                    Err(RestoreError::Failed(
                        "injected kept_snapshots failure".to_string(),
                    ))
                } else {
                    kept_snapshots(&target.cwd, &base)
                }
                #[cfg(not(test))]
                {
                    kept_snapshots(&target.cwd, &base)
                }
            };
            let taken = match taken {
                Ok(taken) => taken,
                Err(error) => {
                    failure = Some(error.to_string());
                    break;
                }
            };
            let next = taken.len() + 1;
            let safety = format!("{base}-{next}");
            // The first snapshot of this request is how the folder was before it.
            let original = taken.first().unwrap_or(&safety).clone();
            let staging = save_index(&target.cwd, &digest);
            let restored = restore_checkpoint_with_excludes(
                &target.cwd,
                &target.checkpoint_ref,
                &safety,
                &target.exclude_paths,
            );
            #[cfg(test)]
            let restored = if matches!(fault, Some(Fault::ResolveAfterFailErr(i)) if i == index) {
                restored.and_then(|_| {
                    Err(ocean_git::GitError::Io {
                        operation: "restore_checkpoint".to_string(),
                        detail: "injected restore failure".to_string(),
                    })
                })
            } else {
                restored
            };
            match restored {
                Ok(_) => applied.push(Applied {
                    target,
                    original,
                    base,
                    next_after: next + 1,
                    staging,
                }),
                Err(error) => {
                    let resolved = {
                        #[cfg(test)]
                        if matches!(fault, Some(Fault::ResolveAfterFailErr(i)) if i == index) {
                            Err(ocean_git::GitError::Io {
                                operation: "resolve_checkpoint_commit".to_string(),
                                detail: "injected resolve failure".to_string(),
                            })
                        } else {
                            resolve_checkpoint_commit(&target.cwd, &original)
                        }
                        #[cfg(not(test))]
                        {
                            resolve_checkpoint_commit(&target.cwd, &original)
                        }
                    };
                    match resolved {
                        Ok(Some(_)) => applied.push(Applied {
                            target,
                            original,
                            base,
                            next_after: next + 1,
                            staging,
                        }),
                        Ok(None) => {
                            if let Some(staging) = staging {
                                staging.discard();
                            }
                        }
                        // An unreadable `original` ref may still mean the folder was touched.
                        Err(resolve_error) => {
                            applied.push(Applied {
                                target,
                                original,
                                base,
                                next_after: next + 1,
                                staging,
                            });
                            failure = Some(format!("{error}; could not check {resolve_error}"));
                            break;
                        }
                    }
                    failure = Some(error.to_string());
                    break;
                }
            }
        }
    }));

    if let Err(payload) = forward {
        failure = Some("rewind panicked before completing".to_string());
        panicked = Some(payload);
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

    let mut unrecovered_refs: Vec<String> = Vec::new();
    let mut unrecovered_details: Vec<String> = Vec::new();
    for entry in applied.into_iter().rev() {
        let rollback_safety = format!("{}-{}", entry.base, entry.next_after);
        let rolled_back = {
            #[cfg(test)]
            if matches!(fault, Some(Fault::KeptSnapshotsAndFailAllRollbacks(_))) {
                Err(ocean_git::GitError::Io {
                    operation: "restore_checkpoint".to_string(),
                    detail: "injected rollback failure".to_string(),
                })
            } else {
                restore_checkpoint_with_excludes(
                    &entry.target.cwd,
                    &entry.original,
                    &rollback_safety,
                    &entry.target.exclude_paths,
                )
            }
            #[cfg(not(test))]
            {
                restore_checkpoint_with_excludes(
                    &entry.target.cwd,
                    &entry.original,
                    &rollback_safety,
                    &entry.target.exclude_paths,
                )
            }
        };
        match rolled_back {
            Ok(_) => {
                if let Some(staging) = entry.staging {
                    staging.put_back();
                }
            }
            // Git also fails rewriting a held file that never changed.
            Err(_) if holds_snapshot(entry.target, &entry.original) => {
                if let Some(staging) = entry.staging {
                    staging.put_back();
                }
            }
            Err(put_back) => {
                unrecovered_refs.push(entry.original.clone());
                unrecovered_details.push(format!(
                    "{} ({}): {put_back}",
                    entry.target.cwd.display(),
                    entry.original
                ));
            }
        }
    }
    if let Some(payload) = panicked {
        if !unrecovered_refs.is_empty() {
            eprintln!(
                "rewind panic rollback left folders partly restored: {}",
                unrecovered_details.join("; ")
            );
        }
        std::panic::resume_unwind(payload);
    }
    if !unrecovered_refs.is_empty() {
        unrecovered_refs.reverse();
        unrecovered_details.reverse();
        return Err(RestoreError::PartlyRestored {
            kept_ref: unrecovered_refs.join(", "),
            detail: format!("{error}; {}", unrecovered_details.join("; ")),
        });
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
    let mut folders = vec![cwd.to_path_buf()];
    fn collect_submodules(root: &Path, out: &mut Vec<PathBuf>) {
        for sub in populated_submodules(root) {
            out.push(sub.clone());
            collect_submodules(&sub, out);
        }
    }
    collect_submodules(cwd, &mut folders);
    let _folder_guards = crate::worktree_lease::lock_cwds(&folders);
    keep_stale_refs_locked(cwd, refs, request_id)
}

fn keep_stale_refs_locked(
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
        keep_stale_refs_locked(&submodule, refs, request_id)?;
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

/// The threads between this subagent and `ancestor`, nearest first, ending
/// with `ancestor`. `None` when it does not work under it.
fn subagent_ancestors(
    threads: &HashMap<&str, &Other>,
    thread: &Other,
    ancestor: &str,
) -> Option<Vec<String>> {
    let mut ancestors = Vec::new();
    let mut current = thread;
    let mut seen = Vec::new();
    while !seen.contains(&current.id.as_str()) {
        seen.push(current.id.as_str());
        if current.relationship.as_deref() != Some("subagent") {
            return None;
        }
        let parent = current.parent.as_deref()?;
        ancestors.push(parent.to_string());
        if parent == ancestor {
            return Some(ancestors);
        }
        current = threads.get(parent)?;
    }
    None
}

fn payloads(conn: &Connection, sql: &str, id: &str) -> rusqlite::Result<Vec<Value>> {
    let mut statement = conn.prepare_cached(sql)?;
    let rows = statement.query_map(params![id], |row| row.get::<_, String>(0))?;
    rows.map(|row| Ok(serde_json::from_str(&row?).unwrap_or(Value::Null)))
        .collect()
}

fn has_background_tasks(record: &Value) -> bool {
    record["pendingBackgroundTasks"]
        .as_array()
        .is_some_and(|tasks| !tasks.is_empty())
}

const PROVIDER_THREADS: &str = "SELECT payload_json
     FROM orchestration_v2_projection_provider_threads WHERE thread_id = ?1";

/// Node's `isStoppedPeer` for a subagent: it and what it started are over, so
/// nothing it does can reach the folder again.
fn stopped_subagent(
    conn: &Connection,
    thread_id: &str,
    ancestors: &[String],
) -> rusqlite::Result<bool> {
    // The shell is computed from many tables, by the reader that serves it.
    let Some(database) = conn.path() else {
        return Ok(false);
    };
    let shell = crate::storage::Store::open(Path::new(database))?
        .read_thread_shells_in_location(
            Some(&[thread_id.to_string()]),
            false,
            crate::storage::ThreadLocation::Any,
        )?
        .pop();
    let Some(shell) = shell else {
        return Ok(false);
    };
    let status = shell["status"].as_str().unwrap_or_default();
    let native = shell["lineage"]["relationshipToParent"] == "subagent"
        && shell["creationSource"] == "provider";
    let runs: Vec<String> = conn
        .prepare_cached("SELECT status FROM orchestration_v2_projection_runs WHERE thread_id = ?1")?
        .query_map(params![thread_id], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let unfinished = runs.iter().any(|status| {
        matches!(
            status.as_str(),
            "queued" | "preparing" | "starting" | "running" | "waiting"
        )
    });
    // Failed stays out: errored sessions can keep streaming into the worktree.
    let over = matches!(status, "completed" | "interrupted" | "cancelled")
        || (native && status == "idle" && runs.is_empty());
    let live = !shell["activityRunStatus"].is_null()
        || matches!(
            status,
            "queued" | "preparing" | "starting" | "running" | "waiting"
        )
        || !shell["pendingRuntimeRequest"].is_null()
        || has_background_tasks(&shell);
    let (Some(parent), Some(node)) = (
        shell["lineage"]["parentThreadId"].as_str(),
        shell["forkedFrom"]["nodeId"]
            .as_str()
            .filter(|_| shell["forkedFrom"]["type"] == "node"),
    ) else {
        return Ok(false);
    };
    if !over || !shell["activeRunId"].is_null() || live || unfinished {
        return Ok(false);
    }
    // Native children can be runless: their end is on the parent's task record.
    let origin = if native {
        "provider_native"
    } else {
        "app_owned"
    };
    let task = payloads(
        conn,
        "SELECT payload_json FROM orchestration_v2_projection_subagents WHERE thread_id = ?1",
        parent,
    )?
    .into_iter()
    .find(|task| task["id"] == node && task["childThreadId"] == thread_id);
    let Some(task) = task.filter(|task| {
        matches!(
            task["status"].as_str(),
            Some("completed" | "interrupted" | "cancelled")
        ) && task["origin"] == origin
    }) else {
        return Ok(false);
    };
    if !native && task["status"] == "completed" {
        return Ok(true);
    }
    // Shells of runless threads omit background work, and a stop can leave a
    // tool unsettled.
    let working = conn
        .prepare_cached(
            "SELECT 1 FROM orchestration_v2_projection_turn_items
             WHERE thread_id = ?1
               AND type IN ('command_execution', 'file_change', 'dynamic_tool', 'subagent')
               AND status IN ('pending', 'running', 'waiting')",
        )?
        .exists(params![thread_id])?
        || payloads(conn, PROVIDER_THREADS, thread_id)?
            .iter()
            .any(|thread| thread["status"] == "active" || has_background_tasks(thread));
    if working {
        return Ok(false);
    }
    // Claude can keep a child's unattributed commands on an ancestor's session.
    for ancestor in ancestors {
        if payloads(conn, PROVIDER_THREADS, ancestor)?
            .iter()
            .any(|thread| {
                thread["providerInstanceId"] == task["providerInstanceId"]
                    && has_background_tasks(thread)
            })
        {
            return Ok(false);
        }
    }
    Ok(true)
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
    for other in &threads {
        if other.id == thread_id {
            continue;
        }
        if other.worktree.as_deref() == Some(worktree.as_str()) {
            if other.side_chat && idle_side_chat(conn, &other.id)? {
                continue;
            }
            if let Some(ancestors) = subagent_ancestors(&by_id, other, thread_id)
                && stopped_subagent(conn, &other.id, &ancestors)?
            {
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
    Ok(RestoreIsolation::Isolated)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::orchestrator::snapshots::{checkpoint_ref, is_scope_snapshot_ref, scope_ref_base};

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

    fn make_repo(path: &Path) {
        std::fs::create_dir_all(path).unwrap();
        run_git(path, &["init", "-b", "main"]);
        run_git(path, &["config", "core.autocrlf", "false"]);
        run_git(path, &["config", "user.name", "Test"]);
        run_git(path, &["config", "user.email", "test@example.invalid"]);
        std::fs::write(path.join("app.txt"), "v0\n").unwrap();
        run_git(path, &["add", "-A"]);
        run_git(path, &["commit", "-m", "init"]);
    }

    #[test]
    fn restore_targets_rolls_back_first_repo_and_index_on_kept_snapshots_error() {
        let base = std::env::temp_dir().join(format!("ocean-h3-kept-{}", uuid::Uuid::new_v4()));
        let r1 = base.join("r1");
        let r2 = base.join("r2");
        make_repo(&r1);
        make_repo(&r2);
        let cp1 = checkpoint_ref("h3-kept-1", 0);
        let cp2 = checkpoint_ref("h3-kept-2", 0);
        capture_checkpoint(&r1, &cp1, &CaptureOptions::default()).unwrap();
        capture_checkpoint(&r2, &cp2, &CaptureOptions::default()).unwrap();

        std::fs::write(r1.join("app.txt"), "wip-1\n").unwrap();
        std::fs::write(r1.join("staged.txt"), "staged\n").unwrap();
        std::fs::write(r1.join("untracked.txt"), "keep-me\n").unwrap();
        run_git(&r1, &["add", "staged.txt"]);

        let targets = [
            RestoreTarget {
                cwd: r1.clone(),
                checkpoint_ref: cp1,
                exclude_paths: vec![],
            },
            RestoreTarget {
                cwd: r2.clone(),
                checkpoint_ref: cp2,
                exclude_paths: vec![],
            },
        ];
        let res = restore_targets_inner(&targets, "req-h3-kept", Some(Fault::KeptSnapshotsErr(1)));
        assert!(matches!(res, Err(RestoreError::Failed(_))), "{res:?}");
        assert_eq!(
            std::fs::read_to_string(r1.join("app.txt")).unwrap(),
            "wip-1\n"
        );
        assert_eq!(
            std::fs::read_to_string(r1.join("untracked.txt")).unwrap(),
            "keep-me\n"
        );
        let cached = run_git(&r1, &["diff", "--cached", "--name-only"]);
        assert!(
            cached.lines().any(|line| line == "staged.txt"),
            "index lost: {cached}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn restore_targets_rolls_back_on_panic_and_reports_all_unrecovered_refs() {
        let base = std::env::temp_dir().join(format!("ocean-h3-panic-{}", uuid::Uuid::new_v4()));
        let r1 = base.join("r1");
        let r2 = base.join("r2");
        make_repo(&r1);
        make_repo(&r2);
        let cp1 = checkpoint_ref("h3-panic-1", 0);
        let cp2 = checkpoint_ref("h3-panic-2", 0);
        capture_checkpoint(&r1, &cp1, &CaptureOptions::default()).unwrap();
        capture_checkpoint(&r2, &cp2, &CaptureOptions::default()).unwrap();
        std::fs::write(r1.join("app.txt"), "wip-1\n").unwrap();
        std::fs::write(r2.join("app.txt"), "wip-2\n").unwrap();

        let targets = [
            RestoreTarget {
                cwd: r1.clone(),
                checkpoint_ref: cp1.clone(),
                exclude_paths: vec![],
            },
            RestoreTarget {
                cwd: r2.clone(),
                checkpoint_ref: cp2.clone(),
                exclude_paths: vec![],
            },
            RestoreTarget {
                cwd: r1.clone(),
                checkpoint_ref: cp1.clone(),
                exclude_paths: vec![],
            },
        ];
        let panicked = catch_unwind(AssertUnwindSafe(|| {
            restore_targets_inner(&targets, "req-h3-panic", Some(Fault::PanicOnTarget(1)))
        }));
        assert!(panicked.is_err());
        assert_eq!(
            std::fs::read_to_string(r1.join("app.txt")).unwrap(),
            "wip-1\n"
        );
        assert_eq!(
            std::fs::read_to_string(r2.join("app.txt")).unwrap(),
            "wip-2\n"
        );

        // Resolve error on target 2 still rolls back target 1.
        let resolve_err = restore_targets_inner(
            &targets,
            "req-h3-resolve",
            Some(Fault::ResolveAfterFailErr(1)),
        );
        assert!(matches!(
            resolve_err,
            Err(RestoreError::Failed(_)) | Err(RestoreError::PartlyRestored { .. })
        ));
        for (repo, work) in [(&r1, "wip-1\n"), (&r2, "wip-2\n")] {
            assert_eq!(std::fs::read_to_string(repo.join("app.txt")).unwrap(), work);
        }

        // When BOTH target 0 and target 1 rollbacks fail, report BOTH refs (not only the last).
        let both = restore_targets_inner(
            &targets,
            "req-h3-both",
            Some(Fault::KeptSnapshotsAndFailAllRollbacks(2)),
        );
        match both {
            Err(RestoreError::PartlyRestored { kept_ref, detail }) => {
                let s0 = scope_of(&targets[0].checkpoint_ref);
                let s1 = scope_of(&targets[1].checkpoint_ref);
                assert!(
                    kept_ref.contains(s0) && kept_ref.contains(s1),
                    "expected both safety refs in kept_ref={kept_ref} (detail={detail})"
                );
            }
            other => panic!("expected PartlyRestored with both refs, got: {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn concurrent_opposite_order_restores_and_capture_serialize_safely() {
        let base = std::env::temp_dir().join(format!("ocean-h2-{}", uuid::Uuid::new_v4()));
        let r1 = base.join("r1");
        let r2 = base.join("r2");
        make_repo(&r1);
        make_repo(&r2);
        let cp1 = checkpoint_ref("h2-1", 0);
        let cp2 = checkpoint_ref("h2-2", 0);
        capture_checkpoint(&r1, &cp1, &CaptureOptions::default()).unwrap();
        capture_checkpoint(&r2, &cp2, &CaptureOptions::default()).unwrap();
        std::fs::write(r1.join("u1.txt"), "u1\n").unwrap();
        std::fs::write(r2.join("u2.txt"), "u2\n").unwrap();

        let (r1a, r2a, cp1a, cp2a) = (r1.clone(), r2.clone(), cp1.clone(), cp2.clone());
        let (r1b, r2b, cp1b, cp2b) = (r1.clone(), r2.clone(), cp1.clone(), cp2.clone());
        let (r1c, scope_c) = (r1.clone(), "h2-capture".to_string());
        let first = std::thread::spawn(move || {
            restore_targets(
                &[
                    RestoreTarget {
                        cwd: r1a,
                        checkpoint_ref: cp1a,
                        exclude_paths: vec![],
                    },
                    RestoreTarget {
                        cwd: r2a,
                        checkpoint_ref: cp2a,
                        exclude_paths: vec![],
                    },
                ],
                "req-h2-a",
            )
        });
        let second = std::thread::spawn(move || {
            restore_targets(
                &[
                    RestoreTarget {
                        cwd: r2b,
                        checkpoint_ref: cp2b,
                        exclude_paths: vec![],
                    },
                    RestoreTarget {
                        cwd: r1b,
                        checkpoint_ref: cp1b,
                        exclude_paths: vec![],
                    },
                ],
                "req-h2-b",
            )
        });
        let third = std::thread::spawn(move || {
            crate::orchestrator::snapshots::baseline_with_excludes(&r1c, &scope_c, 0, None, &[])
        });
        let k1 = first.join().unwrap().unwrap();
        let k2 = second.join().unwrap().unwrap();
        third.join().unwrap().unwrap();

        // Whichever rewind ran first kept the untracked file of each folder.
        for (repo, file, refs) in [
            (&r1, "u1.txt", [&k1[0].1, &k2[1].1]),
            (&r2, "u2.txt", [&k1[1].1, &k2[0].1]),
        ] {
            let kept = refs.iter().any(|safety| {
                let spec = format!("{safety}:{file}");
                run_process_git(
                    repo,
                    &["cat-file", "-e", &spec],
                    None,
                    1_000_000,
                    Duration::from_secs(30),
                )
                .is_ok_and(|out| out.code == 0)
            });
            assert!(kept, "{file} is in no safety snapshot of {refs:?}");
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    /// A repository with a checkpoint, then work that is neither committed nor
    /// in that checkpoint.
    fn with_work(name: &str) -> (PathBuf, String) {
        let repo = std::env::temp_dir().join(format!("ocean-{name}-{}", uuid::Uuid::new_v4()));
        make_repo(&repo);
        let checkpoint = checkpoint_ref(name, 0);
        capture_checkpoint(&repo, &checkpoint, &CaptureOptions::default()).unwrap();
        std::fs::write(repo.join("app.txt"), "uncommitted\n").unwrap();
        std::fs::write(repo.join("untracked.txt"), "untracked\n").unwrap();
        (repo, checkpoint)
    }

    fn work_is_there(repo: &Path) {
        let read = |name: &str| std::fs::read_to_string(repo.join(name)).unwrap();
        assert_eq!(read("app.txt"), "uncommitted\n");
        assert_eq!(read("untracked.txt"), "untracked\n");
    }

    fn work_is_kept(repo: &Path, safety: &str) {
        let show = |name: &str| run_git(repo, &["show", &format!("{safety}:{name}")]);
        assert_eq!(show("app.txt"), "uncommitted\n");
        assert_eq!(show("untracked.txt"), "untracked\n");
    }

    /// Whether the thread came to wait behind the one holder. One that finishes
    /// instead did not wait.
    fn queued<T>(thread: &std::thread::JoinHandle<T>, users: impl Fn() -> usize) -> bool {
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        loop {
            if thread.is_finished() {
                return false;
            }
            if users() >= 2 {
                return true;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "neither waited nor ended"
            );
            std::thread::yield_now();
        }
    }

    #[test]
    fn a_rewind_waits_while_another_uses_the_folder() {
        let (repo, checkpoint) = with_work("rewind-waits");
        let held = crate::worktree_lease::lock_cwd(&repo);
        let target = RestoreTarget {
            cwd: repo.clone(),
            checkpoint_ref: checkpoint,
            exclude_paths: vec![],
        };
        let rewind = std::thread::spawn(move || restore_targets(&[target], "req"));
        assert!(queued(&rewind, || crate::worktree_lease::users(&repo).1));
        work_is_there(&repo);
        drop(held);
        let kept = rewind.join().unwrap().unwrap();
        work_is_kept(&repo, &kept[0].1);
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn a_baseline_waits_while_a_rewind_uses_the_folder() {
        let (repo, _) = with_work("capture-waits");
        let users = || crate::worktree_lease::users(&repo).1;

        let held = crate::worktree_lease::lock_cwd(&repo);
        let cwd = repo.clone();
        let baseline = std::thread::spawn(move || {
            crate::orchestrator::snapshots::baseline_with_excludes(&cwd, "waits", 0, None, &[])
        });
        assert!(queued(&baseline, users), "baseline did not wait");
        drop(held);
        baseline.join().unwrap().unwrap();

        work_is_there(&repo);
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn a_capture_after_a_turn_waits_while_a_rewind_uses_the_folder() {
        let (repo, _) = with_work("after-waits");
        let users = || crate::worktree_lease::users(&repo).1;
        let held = crate::worktree_lease::lock_cwd(&repo);
        let cwd = repo.clone();
        let after = std::thread::spawn(move || {
            let scope = serde_json::json!({"id": "waits", "cwd": cwd.to_string_lossy()});
            crate::orchestrator::snapshots::Snapshot {
                scope: &scope,
                node_id: "node",
                captured_at: "2026-01-01T00:00:00.000Z",
                force_missing: false,
            }
            .after_run_with_excludes("run", 1, &[])
        });
        assert!(
            queued(&after, users),
            "the capture after a turn did not wait"
        );
        drop(held);
        after.join().unwrap();

        work_is_there(&repo);
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn moving_stale_refs_waits_while_a_rewind_uses_the_folder() {
        let (repo, checkpoint) = with_work("stale-waits");
        let users = || crate::worktree_lease::users(&repo).1;
        let held = crate::worktree_lease::lock_cwd(&repo);
        let cwd = repo.clone();
        let stale = std::thread::spawn(move || keep_stale_refs(&cwd, &[&checkpoint], "req"));
        assert!(queued(&stale, users), "moving stale refs did not wait");
        drop(held);
        stale.join().unwrap().unwrap();
        work_is_there(&repo);
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// Storage cleanup and worktree restore take the lease this way.
    #[test]
    fn a_rewind_and_the_worktree_lease_exclude_each_other() {
        let (repo, checkpoint) = with_work("lease");
        let path = repo.to_string_lossy().into_owned();
        let target = RestoreTarget {
            cwd: repo.clone(),
            checkpoint_ref: checkpoint,
            exclude_paths: vec![],
        };
        let cleanup = crate::worktree_lease::hold_blocking(&path);
        let (finish, finished) = std::sync::mpsc::channel::<()>();
        let (restored, is_restored) = std::sync::mpsc::channel::<()>();
        let worktree = path.clone();
        let rewind = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            let lease = runtime
                .block_on(restore_under_lease(
                    Some(worktree),
                    vec![target],
                    "req".into(),
                ))
                .unwrap();
            restored.send(()).unwrap();
            // The commit and the stale refs still follow, under the lease.
            finished.recv().unwrap();
            drop(lease);
        });
        assert!(queued(&rewind, || crate::worktree_lease::users(&repo).0));
        work_is_there(&repo);
        drop(cleanup);
        is_restored.recv().unwrap();
        let waiting = path.clone();
        let restore = std::thread::spawn(move || {
            drop(crate::worktree_lease::hold_blocking(&waiting));
        });
        assert!(queued(&restore, || crate::worktree_lease::users(&repo).0));
        finish.send(()).unwrap();
        rewind.join().unwrap();
        restore.join().unwrap();
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[cfg(windows)]
    #[test]
    fn a_held_file_puts_the_folder_back_and_says_so() {
        use std::os::windows::fs::OpenOptionsExt as _;
        let (repo, checkpoint) = with_work("held");
        std::fs::write(repo.join("held.txt"), "held\n").unwrap();
        // Read by anyone, removed by nobody.
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(repo.join("held.txt"))
            .unwrap();
        let target = RestoreTarget {
            cwd: repo.clone(),
            checkpoint_ref: checkpoint,
            exclude_paths: vec![],
        };
        let outcome = restore_targets(&[target], "req");
        assert!(
            matches!(&outcome, Err(RestoreError::Failed(why)) if why.contains("held.txt")),
            "{outcome:?}"
        );
        work_is_there(&repo);
        drop(held);
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn a_rewind_nobody_waits_for_keeps_the_lease() {
        let (repo, checkpoint) = with_work("dropped");
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let held = crate::worktree_lease::lock_cwd(&repo);
        let target = RestoreTarget {
            cwd: repo.clone(),
            checkpoint_ref: checkpoint,
            exclude_paths: vec![],
        };
        let path = repo.to_string_lossy().into_owned();
        let rewind = runtime.spawn(restore_under_lease(Some(path), vec![target], "req".into()));
        while crate::worktree_lease::users(&repo).1 < 2 {
            std::thread::yield_now();
        }
        rewind.abort();
        assert!(runtime.block_on(rewind).is_err());
        assert_eq!(
            crate::worktree_lease::users(&repo).0,
            1,
            "the lease went while the rewind was still to change files"
        );
        drop(held);
        drop(crate::worktree_lease::hold_blocking(
            &repo.to_string_lossy(),
        ));
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn a_rewind_waits_for_a_settle_script() {
        let (repo, checkpoint) = with_work("script");
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let path = repo.to_string_lossy().into_owned();
        let script = runtime.block_on(crate::worktree_lease::hold_script(&path));
        let target = RestoreTarget {
            cwd: repo.clone(),
            checkpoint_ref: checkpoint,
            exclude_paths: vec![],
        };
        let handle = runtime.handle().clone();
        let rewind = std::thread::spawn(move || {
            drop(handle.block_on(restore_under_lease(Some(path), vec![target], "req".into())));
        });
        assert!(queued(&rewind, || crate::worktree_lease::script_users(
            &repo
        )));
        work_is_there(&repo);
        drop(script);
        rewind.join().unwrap();
        let _ = std::fs::remove_dir_all(&repo);
    }
}
