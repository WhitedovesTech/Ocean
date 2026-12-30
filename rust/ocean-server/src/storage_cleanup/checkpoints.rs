//! `cleanCheckpointRefs`: the undo snapshots of deleted chats go with them.
//! A chat that exists keeps every snapshot, and so does a deleted one a fork
//! still shows. Only refs under this server's own prefixes are deleted, and a
//! repository that cannot be read keeps everything.

use std::{
    collections::{HashMap, HashSet},
    path::Path,
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use rusqlite::Connection;

use super::{real, worktrees::is_wsl_share};
use crate::{orchestrator::snapshots, state::AppState};

const BATCH: usize = 50;
const LISTING: usize = 16 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(30);

/// Deleted chats whose snapshots nothing shows and whose own work is done,
/// with their checkpoint scopes. Only a tombstone makes a chat a candidate:
/// another Ocean home can own refs in the same repository.
const CANDIDATES: &str = "
WITH RECURSIVE retained_checkpoint_threads(thread_id) AS MATERIALIZED (
  -- Only deleted threads are cleaned, so seed from what live run forks show.
  SELECT CASE WHEN json_valid(payload_json)
    THEN json_extract(payload_json, '$.forkedFrom.threadId') END
  FROM orchestration_v2_projection_threads
  WHERE deleted_at IS NULL
    AND (CASE WHEN json_valid(payload_json)
      THEN json_extract(payload_json, '$.forkedFrom.type') END) = 'run'
  UNION
  SELECT json_extract(t.payload_json, '$.forkedFrom.threadId')
  FROM orchestration_v2_projection_threads t
  JOIN retained_checkpoint_threads retained ON retained.thread_id = t.thread_id
  WHERE json_extract(t.payload_json, '$.forkedFrom.type') = 'run'
)
SELECT t.thread_id, t.deleted_at,
  json_extract(t.payload_json, '$.worktreePath'),
  p.workspace_root, s.scope_id,
  json_extract(s.payload_json, '$.cwd'),
  json_type(s.payload_json, '$.repositoryPath') = 'text'
FROM orchestration_v2_projection_threads t
LEFT JOIN projection_projects p ON p.project_id = t.project_id
LEFT JOIN orchestration_v2_projection_checkpoint_scopes s ON s.thread_id = t.thread_id
WHERE t.deleted_at IS NOT NULL
  AND t.thread_id NOT IN (
    SELECT thread_id FROM retained_checkpoint_threads WHERE thread_id IS NOT NULL
  )
  AND NOT EXISTS (
    SELECT 1 FROM orchestration_v2_effect_outbox e
    WHERE e.thread_id = t.thread_id AND e.status IN ('pending', 'running')
  )";

struct Row {
    thread: String,
    deleted_at: String,
    worktree: Option<String>,
    project: Option<String>,
    scope: Option<String>,
    cwd: Option<String>,
    repository_scope: bool,
}

fn candidates(connection: &Connection) -> rusqlite::Result<Vec<Row>> {
    let mut statement = connection.prepare(CANDIDATES)?;
    statement
        .query_map([], |row| {
            Ok(Row {
                thread: row.get(0)?,
                deleted_at: row.get(1)?,
                worktree: row.get(2)?,
                project: row.get(3)?,
                scope: row.get(4)?,
                cwd: row.get(5)?,
                repository_scope: row.get::<_, Option<bool>>(6)?.unwrap_or(false),
            })
        })?
        .collect()
}

fn resolve(path: &str) -> String {
    ocean_git::worktrees::resolve_path(path, "")
}

/// Output of a Git command that succeeded and was read.
fn git(cwd: &str, args: &[&str], stdin: Option<&[u8]>) -> Option<String> {
    let output = ocean_git::run_process_git(Path::new(cwd), args, stdin, LISTING, TIMEOUT).ok()?;
    (output.code == 0 && !output.truncated).then(|| output.stdout_lossy())
}

/// The deletion each chat had when the sweep first saw it: a chat imported
/// again, or deleted again, is left for the next sweep.
fn still_deleted(
    connection: &Connection,
    then: &HashMap<String, String>,
) -> rusqlite::Result<HashSet<String>> {
    Ok(candidates(connection)?
        .into_iter()
        .filter(|row| then.get(&row.thread) == Some(&row.deleted_at))
        .map(|row| row.thread)
        .collect())
}

#[derive(Default)]
struct Repository {
    cwd: String,
    prefixes: HashSet<String>,
    scopes: HashSet<String>,
}

/// Whether a ref is one snapshot under a prefix this pass owns.
fn owned(name: &str, prefixes: &HashSet<String>, scope_prefixes: &HashMap<String, String>) -> bool {
    let Some(at) = name.rfind('/') else {
        return false;
    };
    let (prefix, last) = name.split_at(at + 1);
    let number = |text: &str| {
        !text.is_empty()
            && text.bytes().all(|b| b.is_ascii_digit())
            && (text == "0" || !text.starts_with('0'))
    };
    prefixes.contains(prefix)
        && (number(last)
            || (scope_prefixes.contains_key(prefix)
                && last
                    .strip_suffix("-start")
                    .is_some_and(|turn| number(turn) && turn != "0")))
}

pub(super) fn clean(state: &AppState) -> Result<(), String> {
    let Some(chat) = state.chat.as_ref() else {
        return Ok(());
    };
    let failed = |error: rusqlite::Error| error.to_string();
    let rows = chat
        .writer
        .run(|connection| candidates(connection))
        .map_err(|error| error.to_string())?
        .map_err(failed)?;
    if rows.is_empty() {
        return Ok(());
    }
    let deleted_at: HashMap<String, String> = rows
        .iter()
        .map(|row| (row.thread.clone(), row.deleted_at.clone()))
        .collect();
    // Every place that may name a repository holding a chat's refs.
    let mut targets: HashMap<String, HashSet<String>> = HashMap::new();
    let mut owner_of_prefix: HashMap<String, String> = HashMap::new();
    let mut owner_of_scope: HashMap<String, String> = HashMap::new();
    let mut scope_prefixes: HashMap<String, String> = HashMap::new();
    let mut checkouts: HashMap<String, Vec<(String, Option<String>)>> = HashMap::new();
    for row in &rows {
        let thread = URL_SAFE_NO_PAD.encode(&row.thread);
        let mut prefixes = vec![format!("refs/ocean/checkpoints/{thread}/turn/")];
        if let Some(scope) = &row.scope {
            let first = snapshots::checkpoint_ref(scope, 0);
            let prefix = first[..first.len() - 1].to_string();
            scope_prefixes.insert(prefix.clone(), scope.clone());
            owner_of_scope.insert(scope.clone(), row.thread.clone());
            prefixes.push(prefix);
            if let Some(cwd) = row.cwd.as_deref().filter(|cwd| !is_wsl_share(cwd)) {
                let cwd = resolve(cwd);
                checkouts
                    .entry(cwd.clone())
                    .or_default()
                    .push((scope.clone(), None));
                // A worktree's scope is also held by its project's repository.
                if !row.repository_scope
                    && let (Some(worktree), Some(root)) = (&row.worktree, &row.project)
                    && !is_wsl_share(root)
                    && resolve(worktree) == cwd
                {
                    checkouts
                        .entry(resolve(root))
                        .or_default()
                        .push((scope.clone(), Some(cwd)));
                }
            }
        }
        for prefix in &prefixes {
            owner_of_prefix.insert(prefix.clone(), row.thread.clone());
        }
        // A worktree may be gone; its refs live in the shared repository.
        for place in [&row.cwd, &row.worktree, &row.project]
            .into_iter()
            .flatten()
        {
            if !is_wsl_share(place) {
                targets
                    .entry(resolve(place))
                    .or_default()
                    .extend(prefixes.iter().cloned());
            }
        }
    }
    let mut repositories: HashMap<String, Repository> = HashMap::new();
    for (cwd, prefixes) in targets {
        if !Path::new(&cwd).try_exists().unwrap_or(false) {
            continue;
        }
        let common = git(
            &cwd,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
            None,
        );
        let Some(common) = common.and_then(|found| real(Path::new(found.trim()))) else {
            continue;
        };
        let repository = repositories.entry(common).or_insert_with(|| Repository {
            cwd: cwd.clone(),
            ..Repository::default()
        });
        repository.prefixes.extend(prefixes);
        let Some(scopes) = checkouts.get(&cwd) else {
            continue;
        };
        // Git answers from an enclosing repository when a nested one is gone,
        // so a scope counts only where this is the checkout rooted at its cwd.
        let top = git(
            &cwd,
            &["rev-parse", "--path-format=absolute", "--show-toplevel"],
            None,
        );
        let rooted = top
            .and_then(|top| real(Path::new(top.trim())))
            .zip(real(Path::new(&cwd)))
            .is_some_and(|(top, here)| top == here);
        if !rooted {
            continue;
        }
        for (scope, removed) in scopes {
            if removed
                .as_ref()
                .is_none_or(|worktree| !Path::new(worktree).try_exists().unwrap_or(true))
            {
                repository.scopes.insert(scope.clone());
            }
        }
    }
    let mut cleaned = HashSet::new();
    for repository in repositories.into_values() {
        // Small sets need not list the refs of chats that exist.
        let patterns: Vec<String> = if repository.prefixes.len() <= 64 {
            repository
                .prefixes
                .iter()
                .map(|prefix| prefix.trim_end_matches('/').to_string())
                .collect()
        } else {
            vec![
                "refs/ocean/checkpoints/".into(),
                "refs/ocean/orchestration-v2/checkpoints/".into(),
            ]
        };
        let mut args = vec!["for-each-ref", "--format=%(refname)"];
        args.extend(patterns.iter().map(String::as_str));
        let listed =
            ocean_git::run_process_git(Path::new(&repository.cwd), &args, None, LISTING, TIMEOUT);
        let Ok(listed) = listed else {
            continue;
        };
        if listed.code != 0 {
            continue;
        }
        let names = listed.stdout_lossy();
        let cut = listed.truncated;
        let then = deleted_at.clone();
        let owners = owner_of_prefix.clone();
        let scopes_of_refs = scope_prefixes.clone();
        let scope_owners = owner_of_scope.clone();
        // On the writer, so no chat can come back between the check and the
        // deletion.
        let done = chat
            .writer
            .run(move |connection| -> Result<Vec<String>, String> {
                let current =
                    still_deleted(connection, &then).map_err(|error| error.to_string())?;
                let mut prefixes = repository.prefixes;
                prefixes.retain(|prefix| {
                    owners
                        .get(prefix)
                        .is_some_and(|owner| current.contains(owner))
                });
                let refs: Vec<&str> = names
                    .lines()
                    .filter(|name| owned(name, &prefixes, &scopes_of_refs))
                    .collect();
                if !refs.is_empty() {
                    let input: String = refs
                        .iter()
                        .map(|name| format!("delete {name}\0\0"))
                        .collect();
                    // Removes a symbolic ref itself, never its target.
                    git(
                        &repository.cwd,
                        &["update-ref", "--no-deref", "-z", "--stdin"],
                        Some(input.as_bytes()),
                    )
                    .ok_or("could not delete checkpoint refs")?;
                }
                // A cut-off listing can hide refs of any scope.
                if cut {
                    return Ok(Vec::new());
                }
                let mut finished: Vec<String> = repository
                    .scopes
                    .into_iter()
                    .filter(|scope| {
                        scope_owners
                            .get(scope)
                            .is_some_and(|owner| current.contains(owner))
                    })
                    .collect();
                // Refs found here prove this repository held the scope.
                finished.extend(refs.iter().filter_map(|name| {
                    let prefix = &name[..name.rfind('/')? + 1];
                    scopes_of_refs.get(prefix).cloned()
                }));
                Ok(finished)
            })
            .map_err(|error| error.to_string())?;
        match done {
            Ok(finished) => cleaned.extend(finished),
            Err(error) => eprintln!("checkpoint ref cleanup failed: {error}"),
        }
    }
    if cleaned.is_empty() {
        return Ok(());
    }
    // A scope's rows are the only record of its prefix, so they go last.
    let cleaned: Vec<String> = cleaned.into_iter().collect();
    for batch in cleaned.chunks(BATCH) {
        let batch = batch.to_vec();
        let then = deleted_at.clone();
        let owners = owner_of_scope.clone();
        chat.writer
            .run(move |connection| -> rusqlite::Result<()> {
                let current = still_deleted(connection, &then)?;
                let transaction = connection.unchecked_transaction()?;
                for scope in batch.iter().filter(|scope| {
                    owners
                        .get(*scope)
                        .is_some_and(|owner| current.contains(owner))
                }) {
                    for table in [
                        "orchestration_v2_projection_checkpoints",
                        "orchestration_v2_projection_checkpoint_scopes",
                    ] {
                        transaction.execute(
                            &format!(
                                "DELETE FROM {table} WHERE scope_id = ?1 AND EXISTS (
                                   SELECT 1 FROM orchestration_v2_projection_threads t
                                   WHERE t.thread_id = {table}.thread_id
                                     AND t.deleted_at IS NOT NULL)"
                            ),
                            [scope],
                        )?;
                    }
                }
                transaction.commit()
            })
            .map_err(|error| error.to_string())?
            .map_err(failed)?;
    }
    Ok(())
}
