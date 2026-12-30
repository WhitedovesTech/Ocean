//! `orchestration.getTurnDiff` and `getFullThreadDiff`, as Node's
//! `checkpointing/CheckpointDiffQuery.ts`.

use std::path::Path;

use ocean_git::status::review::collapse_binary_patches;
use ocean_git::turn_diff::{self, Comparison, DIFF_MAX_BYTES};
use serde_json::{Value, json};

use crate::{orchestrator::snapshots::checkpoint_ref, state::AppState, storage::Store};

const TRUNCATED: &str = "\n\n[truncated]";
/// Windows limits a command line; room is left for the rest of Git's arguments.
const MAX_PATHSPEC_CHARS: usize = 24_000;

pub(crate) fn is_method(tag: &str) -> bool {
    matches!(
        tag,
        "orchestration.getTurnDiff" | "orchestration.getFullThreadDiff"
    )
}

struct Changed {
    path: String,
    previous: Option<String>,
}

fn changed_files(numstat: &str) -> Vec<Changed> {
    let records: Vec<&str> = numstat.split('\0').collect();
    let mut files = Vec::new();
    let mut index = 0;
    while index < records.len() {
        let record = records[index];
        index += 1;
        let mut parts = record.splitn(3, '\t');
        let count = |part: Option<&str>| {
            part.is_some_and(|part| {
                part == "-" || !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit())
            })
        };
        if !count(parts.next()) || !count(parts.next()) {
            continue;
        }
        let Some(mut path) = parts.next().map(str::to_string) else {
            continue;
        };
        let mut previous = None;
        if path.is_empty() {
            previous = records.get(index).map(|path| (*path).to_string());
            path = records
                .get(index + 1)
                .copied()
                .unwrap_or_default()
                .to_string();
            index += 2;
        }
        if !path.is_empty() {
            files.push(Changed { path, previous });
        }
    }
    files.sort_by(|a, b| ocean_git::refs::compare_names(&a.path, &b.path));
    files
}

/// The paths to show, or `None` to keep every changed file: what a pull or
/// rebase brought in is not the turn's work.
fn retained(comparison: &Comparison<'_>) -> Option<Vec<Changed>> {
    let authored = turn_diff::authored_paths(comparison).ok().flatten()?;
    let numstat = turn_diff::diff(comparison, true, None, 1_000_000).ok()?;
    let files = changed_files(&String::from_utf8_lossy(&numstat));
    let total = files.len();
    let kept: Vec<Changed> = files
        .into_iter()
        .filter(|file| {
            authored.contains(&file.path)
                || file
                    .previous
                    .as_ref()
                    .is_some_and(|previous| authored.contains(previous))
        })
        .collect();
    (kept.len() != total).then_some(kept)
}

fn batches(files: &[Changed]) -> Vec<Vec<String>> {
    let mut batches = Vec::new();
    let mut batch: Vec<String> = Vec::new();
    let mut length = 0;
    for file in files {
        let paths: Vec<String> = file.previous.iter().chain([&file.path]).cloned().collect();
        let size: usize = paths
            .iter()
            .map(|path| path.encode_utf16().count() + 16)
            .sum();
        if !batch.is_empty() && length + size > MAX_PATHSPEC_CHARS {
            batches.push(std::mem::take(&mut batch));
            length = 0;
        }
        batch.extend(paths);
        length += size;
    }
    if !batch.is_empty() {
        batches.push(batch);
    }
    batches
}

fn patch_between(comparison: &Comparison<'_>, max_bytes: usize) -> Result<String, ()> {
    let files = retained(comparison);
    let batches = files.map(|files| batches(&files));
    let batches: Vec<Option<&[String]>> = match &batches {
        None => vec![None],
        Some(batches) => batches.iter().map(|batch| Some(batch.as_slice())).collect(),
    };
    let mut diff = String::new();
    let mut remaining = max_bytes;
    for paths in batches {
        // One extra byte tells an exact fit from a cut patch.
        let raw = turn_diff::diff(comparison, false, paths, remaining + 1).map_err(|_| ())?;
        let patch = collapse_binary_patches(&String::from_utf8_lossy(&raw));
        diff.push_str(&patch);
        if raw.len() > remaining {
            let mut end = max_bytes.saturating_sub(TRUNCATED.len()).min(diff.len());
            while !diff.is_char_boundary(end) {
                end -= 1;
            }
            diff.truncate(end);
            diff.push_str(TRUNCATED);
            break;
        }
        remaining = remaining.saturating_sub(patch.len());
    }
    Ok(diff)
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}

fn number(value: &Value, key: &str) -> u64 {
    value[key].as_u64().unwrap_or_default()
}

fn rows<'a>(projection: &'a Value, key: &str) -> &'a [Value] {
    projection[key].as_array().map_or(&[], Vec::as_slice)
}

/// `nestedScopePaths`: the checkouts inside each scope's folder, which the outer
/// one would otherwise record as gitlinks.
fn nested_paths<'a>(scopes: &[&'a Value]) -> Vec<(&'a str, Vec<String>)> {
    let resolved: Vec<(&str, String)> = scopes
        .iter()
        .map(|scope| {
            let cwd = text(scope, "cwd");
            let real = std::fs::canonicalize(cwd)
                .map(|path| {
                    path.to_string_lossy()
                        .trim_start_matches(r"\\?\")
                        .to_string()
                })
                .unwrap_or_else(|_| ocean_git::worktrees::resolve_path(cwd, ""));
            (text(scope, "id"), real)
        })
        .collect();
    let mut nested = Vec::new();
    for (id, outer) in &resolved {
        let inside: Vec<String> = resolved
            .iter()
            .filter_map(|(_, inner)| {
                let relative = Path::new(inner).strip_prefix(outer).ok()?;
                let relative = relative.to_string_lossy().replace('\\', "/");
                (!relative.is_empty()).then_some(relative)
            })
            .collect();
        if inside.is_empty() {
            continue;
        }
        let modules =
            std::fs::read_to_string(Path::new(outer).join(".gitmodules")).unwrap_or_default();
        let submodules: Vec<String> = modules
            .lines()
            .filter_map(|line| {
                let (key, value) = line.split_once('=')?;
                (key.trim() == "path").then(|| value.trim().trim_matches('"').to_string())
            })
            .collect();
        let mut excluded: Vec<String> = Vec::new();
        for relative in &inside {
            let under = inside
                .iter()
                .chain(&submodules)
                .any(|other| relative.starts_with(&format!("{other}/")));
            if !submodules.contains(relative) && !under && !excluded.contains(relative) {
                excluded.push(relative.clone());
            }
        }
        if !excluded.is_empty() {
            nested.push((*id, excluded));
        }
    }
    nested
}

/// A repository's records for a turn range: the baseline before its first
/// change to its last turn checkpoint.
fn repository_range(
    checkpoints: &[Value],
    scope: &str,
    from: u64,
    to: u64,
) -> Option<(String, String)> {
    let mut ready: Vec<&Value> = checkpoints
        .iter()
        .filter(|checkpoint| {
            text(checkpoint, "scopeId") == scope
                && text(checkpoint, "status") == "ready"
                && (from..=to).contains(&number(checkpoint, "ordinalWithinScope"))
        })
        .collect();
    ready.sort_by_key(|checkpoint| number(checkpoint, "ordinalWithinScope"));
    let first = *ready.first()?;
    let last = *ready
        .iter()
        .rev()
        .find(|checkpoint| !checkpoint["runId"].is_null())?;
    (first["id"] != last["id"]).then(|| {
        (
            text(first, "ref").to_string(),
            text(last, "ref").to_string(),
        )
    })
}

fn relative(from: &str, to: &str) -> String {
    Path::new(to)
        .strip_prefix(from)
        .map(|path| path.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| to.replace('\\', "/"))
}

/// The patches of the repositories inside the thread's folder, sharing what its
/// own patch left of the limit.
#[allow(clippy::too_many_arguments)]
fn repository_diffs(
    projection: &Value,
    thread_cwd: &str,
    from: u64,
    to: u64,
    ignore_whitespace: bool,
    nested: &[(&str, Vec<String>)],
    thread_diff: &mut String,
) -> Vec<Value> {
    let mut remaining = DIFF_MAX_BYTES.saturating_sub(thread_diff.len());
    let mut repositories: Vec<Value> = Vec::new();
    if remaining <= TRUNCATED.len() && thread_diff.ends_with(TRUNCATED) {
        return repositories;
    }
    let checkpoints = rows(projection, "checkpoints");
    for scope in rows(projection, "checkpointScopes")
        .iter()
        .filter(|scope| scope["repositoryPath"].is_string())
    {
        let Some((first, last)) = repository_range(checkpoints, text(scope, "id"), from, to) else {
            continue;
        };
        let exclude = nested
            .iter()
            .find(|(id, _)| *id == text(scope, "id"))
            .map_or(&[][..], |(_, paths)| paths);
        let cwd = text(scope, "cwd");
        let comparison = Comparison {
            cwd,
            from: &first,
            to: &last,
            ignore_whitespace,
            exclude,
        };
        if !turn_diff::diff(&comparison, true, None, 1_000_000).is_ok_and(|out| !out.is_empty()) {
            continue;
        }
        if remaining <= TRUNCATED.len() {
            let ends_cut = repositories.last().map_or_else(
                || thread_diff.ends_with(TRUNCATED),
                |last| text(last, "diff").ends_with(TRUNCATED),
            );
            if ends_cut {
                break;
            }
            // A list of only what a pull brought in leaves nothing out.
            if retained(&comparison).is_some_and(|files| files.is_empty()) {
                continue;
            }
            match repositories.last_mut() {
                None => thread_diff.push_str(TRUNCATED),
                Some(last) => {
                    let diff = format!("{}{TRUNCATED}", text(last, "diff"));
                    last["diff"] = json!(diff);
                }
            }
            break;
        }
        let diff = patch_between(&comparison, remaining).unwrap_or_default();
        if diff.is_empty() {
            continue;
        }
        remaining = remaining.saturating_sub(diff.len());
        let name = scope["label"].as_str().map_or_else(
            || {
                Path::new(cwd)
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default()
            },
            str::to_string,
        );
        repositories.push(json!({
            "name": name,
            "repositoryPath": scope["repositoryPath"].as_str().unwrap_or(cwd),
            "relativePath": relative(thread_cwd, cwd),
            "diff": diff,
        }));
    }
    repositories
}

/// `Err` answers with the method's fixed message.
fn turn_diff_of(
    projection: &Value,
    thread_id: &str,
    from: u64,
    to: u64,
    ignore_whitespace: bool,
) -> Result<Value, ()> {
    let result = |diff: String, repositories: Option<Vec<Value>>| {
        let mut value = json!({
            "threadId": thread_id,
            "fromTurnCount": from,
            "toTurnCount": to,
            "diff": diff,
        });
        if let Some(repositories) = repositories {
            value["repositories"] = Value::Array(repositories);
        }
        value
    };
    let settled: Vec<&str> = rows(projection, "runs")
        .iter()
        .filter(|run| {
            matches!(
                text(run, "status"),
                "completed" | "interrupted" | "cancelled" | "failed"
            )
        })
        .map(|run| text(run, "id"))
        .collect();
    let scopes = rows(projection, "checkpointScopes");
    let checkpoints = rows(projection, "checkpoints");
    let has_repositories = scopes
        .iter()
        .any(|scope| scope["repositoryPath"].is_string());
    let turns: Vec<&Value> = checkpoints
        .iter()
        .filter(|checkpoint| {
            matches!(text(checkpoint, "status"), "ready" | "missing")
                && !checkpoint["appRunOrdinal"].is_null()
                && checkpoint["runId"]
                    .as_str()
                    .is_some_and(|run| settled.contains(&run))
        })
        .collect();
    let latest = turns
        .iter()
        .map(|checkpoint| number(checkpoint, "appRunOrdinal"))
        .max()
        .unwrap_or_default();
    if to > latest {
        return Err(());
    }
    let target = *turns
        .iter()
        .find(|checkpoint| number(checkpoint, "appRunOrdinal") == to)
        .ok_or(())?;
    let to_scope = scopes
        .iter()
        .find(|scope| scope["id"] == target["scopeId"])
        .ok_or(())?;
    let cwd = text(to_scope, "cwd");
    let nested = has_repositories.then(|| {
        let mut wanted = vec![to_scope];
        wanted.extend(scopes.iter().filter(|scope| {
            scope["repositoryPath"].is_string()
                && checkpoints.iter().any(|checkpoint| {
                    checkpoint["scopeId"] == scope["id"]
                        && !checkpoint["runId"].is_null()
                        && number(checkpoint, "ordinalWithinScope") <= to
                })
        }));
        nested_paths(&wanted)
    });
    let with_repositories = |mut diff: String| {
        let repositories = nested.as_ref().map(|nested| {
            repository_diffs(
                projection,
                cwd,
                from,
                to,
                ignore_whitespace,
                nested,
                &mut diff,
            )
        });
        result(diff, repositories)
    };
    if text(target, "status") == "missing" {
        return Ok(with_repositories(String::new()));
    }
    let exists = |reference: &str| {
        ocean_git::resolve_checkpoint_commit(Path::new(cwd), reference)
            .ok()
            .flatten()
            .is_some()
    };
    let target_ordinal = number(target, "ordinalWithinScope");
    // Capture compares against the checkpoint before it, whatever ran then.
    let parent = (from > 0 && to == from + 1)
        .then(|| {
            checkpoints.iter().find(|checkpoint| {
                text(checkpoint, "status") != "stale"
                    && checkpoint["scopeId"] == target["scopeId"]
                    && number(checkpoint, "ordinalWithinScope") + 1 == target_ordinal
            })
        })
        .flatten()
        .filter(|parent| text(parent, "status") == "ready" || exists(text(parent, "ref")))
        .map(|parent| text(parent, "ref").to_string());
    let first_scope = (from == 0)
        .then(|| scopes.iter().find(|scope| scope["kind"] == "root_run"))
        .flatten();
    let mut start = if from == 0 {
        first_scope.map(|scope| checkpoint_ref(text(scope, "id"), 0))
    } else {
        parent.or_else(|| {
            turns
                .iter()
                .find(|checkpoint| {
                    text(checkpoint, "status") == "ready"
                        && number(checkpoint, "appRunOrdinal") == from
                })
                .map(|checkpoint| text(checkpoint, "ref").to_string())
        })
    };
    let missing_baseline = match (first_scope, &start) {
        (Some(scope), Some(reference)) if from == 0 => {
            checkpoints.iter().any(|checkpoint| {
                checkpoint["scopeId"] == scope["id"]
                    && number(checkpoint, "ordinalWithinScope") == 0
                    && matches!(text(checkpoint, "status"), "missing" | "error")
            }) && !exists(reference)
        }
        _ => false,
    };
    if missing_baseline {
        start = None;
    }
    if missing_baseline || (from > 0 && start.is_none()) {
        let mut candidates: Vec<&Value> = checkpoints
            .iter()
            .filter(|checkpoint| {
                checkpoint["scopeId"] == to_scope["id"]
                    && text(checkpoint, "status") != "stale"
                    && checkpoint["runId"]
                        .as_str()
                        .is_none_or(|run| settled.contains(&run))
                    && if from == 0 {
                        number(checkpoint, "ordinalWithinScope") > 0
                    } else {
                        checkpoint["appRunOrdinal"].as_u64() == Some(from)
                            && !checkpoint["runId"].is_null()
                    }
            })
            .collect();
        candidates.sort_by_key(|checkpoint| number(checkpoint, "ordinalWithinScope"));
        start = candidates
            .iter()
            .find(|candidate| {
                number(candidate, "ordinalWithinScope") < target_ordinal
                    && (text(candidate, "status") == "ready" || exists(text(candidate, "ref")))
            })
            .map(|candidate| text(candidate, "ref").to_string());
    }
    let start = start.ok_or(())?;
    let exclude = nested
        .as_ref()
        .and_then(|nested| {
            nested
                .iter()
                .find(|(id, _)| *id == text(to_scope, "id"))
                .map(|(_, paths)| paths.as_slice())
        })
        .unwrap_or_default();
    let diff = patch_between(
        &Comparison {
            cwd,
            from: &start,
            to: text(target, "ref"),
            ignore_whitespace,
            exclude,
        },
        DIFF_MAX_BYTES,
    )?;
    Ok(with_repositories(diff))
}

/// The contract refuses a range that runs backwards.
pub(crate) fn invalid(payload: &Value) -> bool {
    payload["fromTurnCount"]
        .as_u64()
        .is_some_and(|from| from > number(payload, "toTurnCount"))
}

/// Carries out one request. Blocking.
pub(crate) fn answer(state: &AppState, tag: &str, payload: &Value) -> Result<Value, Value> {
    let full = tag == "orchestration.getFullThreadDiff";
    let failed = || {
        if full {
            json!({"_tag": "OrchestrationGetFullThreadDiffError",
                   "message": "Failed to load full thread diff"})
        } else {
            json!({"_tag": "OrchestrationGetTurnDiffError",
                   "message": "Failed to load turn diff"})
        }
    };
    let thread_id = text(payload, "threadId");
    let from = if full {
        0
    } else {
        number(payload, "fromTurnCount")
    };
    let to = number(payload, "toTurnCount");
    if from == to {
        return Ok(json!({"threadId": thread_id, "fromTurnCount": from,
                         "toTurnCount": to, "diff": ""}));
    }
    let ignore_whitespace = payload["ignoreWhitespace"].as_bool().unwrap_or(true);
    let database = state.db_path.as_deref().ok_or_else(failed)?;
    let store = Store::open(database).map_err(|_| failed())?;
    let (_, projection) = store
        .read_thread_snapshot(thread_id)
        .map_err(|_| failed())?
        .ok_or_else(failed)?;
    turn_diff_of(&projection, thread_id, from, to, ignore_whitespace).map_err(|()| failed())
}
