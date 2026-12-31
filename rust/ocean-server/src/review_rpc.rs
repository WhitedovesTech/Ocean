//! `review.*`, as Node's `review/ReviewService.ts`.

use std::path::{Path, PathBuf};

use ocean_git::status::review::{self, ContentsInput, Failed, FileInput, PreviewInput};
use serde_json::{Value, json};

use crate::{assets, node_paths, project_files, state::AppState, time};

pub(crate) fn is_method(tag: &str) -> bool {
    matches!(
        tag,
        "review.getDiffPreview" | "review.getDiffFileContents" | "review.getBranchCommits"
    )
}

const SOURCE_KINDS: &[&str] = &["working-tree", "branch-range", "commit"];
const CHANGE_TYPES: &[&str] = &["change", "rename-pure", "rename-changed", "new", "deleted"];
const FILE_GROUP_LIMIT: usize = 32;

/// A ref name as the contract decodes it: trimmed, and not blank.
fn trimmed_ref(value: &mut Option<String>) -> bool {
    let Some(name) = value else { return true };
    *name = name
        .trim_matches(|c: char| c.is_ascii_whitespace())
        .to_string();
    !name.is_empty()
}

fn accepted_file(file: &FileInput) -> bool {
    !file.path.is_empty()
        && file.previous_path.as_deref() != Some("")
        && SOURCE_KINDS.contains(&file.source_kind.as_str())
        && file
            .change_type
            .as_deref()
            .is_none_or(|kind| CHANGE_TYPES.contains(&kind))
}

/// An optional key holds a value of its type, never `null`.
fn no_null(payload: &Value, keys: &[&str]) -> bool {
    keys.iter()
        .all(|key| payload.get(key).is_none_or(|value| !value.is_null()))
}

fn preview_input(payload: &Value) -> Option<PreviewInput> {
    let optional = [
        "baseRef",
        "mergeBase",
        "commitSha",
        "sourceKind",
        "completionToken",
        "file",
        "files",
    ];
    if !no_null(payload, &optional) {
        return None;
    }
    let file_objects = payload["file"].is_object().then_some(&payload["file"]);
    let listed = payload["files"].as_array();
    if file_objects
        .into_iter()
        .chain(listed.into_iter().flatten())
        .any(|file| file.get("previousPath").is_none())
    {
        return None;
    }
    let mut input: PreviewInput = serde_json::from_value(payload.clone()).ok()?;
    let merge_base = |value: &str| {
        value == "HEAD"
            || (matches!(value.len(), 40 | 64)
                && value
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
    };
    if let Some(sha) = &mut input.commit_sha {
        *sha = sha.trim().to_string();
    }
    let accepted = !input.cwd.trim().is_empty()
        && trimmed_ref(&mut input.base_ref)
        && input.merge_base.as_deref().is_none_or(merge_base)
        && input.commit_sha.as_deref() != Some("")
        && input
            .source_kind
            .as_deref()
            .is_none_or(|kind| kind == "working-tree" || kind == "branch-range")
        && input.file.as_ref().is_none_or(accepted_file)
        && input.files.as_ref().is_none_or(|files| {
            (1..=FILE_GROUP_LIMIT).contains(&files.len()) && files.iter().all(accepted_file)
        });
    accepted.then_some(input)
}

fn contents_input(payload: &Value) -> Option<ContentsInput> {
    if payload.get("baseRef").is_none() || payload.get("headRef").is_none() {
        return None;
    }
    let mut input: ContentsInput = serde_json::from_value(payload.clone()).ok()?;
    let accepted = !input.cwd.trim().is_empty()
        && SOURCE_KINDS.contains(&input.source_kind.as_str())
        && CHANGE_TYPES.contains(&input.change_type.as_str())
        && trimmed_ref(&mut input.base_ref)
        && trimmed_ref(&mut input.head_ref)
        && !input.old_path.is_empty()
        && !input.new_path.is_empty();
    accepted.then_some(input)
}

fn commits_input(payload: &Value) -> Option<(String, Option<String>)> {
    if !no_null(payload, &["baseRef"]) {
        return None;
    }
    let cwd = payload["cwd"].as_str()?.to_string();
    let mut base = match payload.get("baseRef") {
        None => None,
        Some(value) => Some(value.as_str()?.to_string()),
    };
    (!cwd.trim().is_empty() && trimmed_ref(&mut base)).then_some((cwd, base))
}

/// Whether the payload is inside the contract.
pub(crate) fn accepts(tag: &str, payload: &Value) -> bool {
    match tag {
        "review.getDiffPreview" => preview_input(payload).is_some(),
        "review.getDiffFileContents" => contents_input(payload).is_some(),
        _ => commits_input(payload).is_some(),
    }
}

/// A diff is read only inside the server's folder or a workspace Ocean knows.
fn bound(state: &AppState, method: &str, subject: &str, cwd: &str) -> Result<(), Value> {
    let current = std::env::current_dir().unwrap_or_default();
    let real = |path: PathBuf| node_paths::real_path(&path).ok().flatten().unwrap_or(path);
    let candidate = real(node_paths::resolve(&current, cwd));
    if project_files::inside(&real(current.clone()), &candidate).is_some()
        || project_files::known_workspace(state, &candidate)
    {
        return Ok(());
    }
    Err(json!({
        "_tag": "VcsRepositoryDetectionError",
        "operation": format!("ReviewService.{method}"),
        "cwd": cwd,
        "detail": format!("Review {subject} cwd must stay within the configured workspace root."),
    }))
}

fn git_error(error: Failed) -> Value {
    let mut value = serde_json::to_value(error).unwrap_or(Value::Null);
    if let Some(object) = value.as_object_mut() {
        object.insert("_tag".into(), json!("GitCommandError"));
    }
    value
}

/// Carries out one accepted request. Blocking.
pub(crate) fn answer(state: &AppState, tag: &str, payload: &Value) -> Result<Value, Value> {
    let invalid = || json!("Invalid request payload.");
    match tag {
        "review.getDiffPreview" => {
            let input = preview_input(payload).ok_or_else(invalid)?;
            bound(state, "getDiffPreview", "diff preview", &input.cwd)?;
            let mut reply = review::diff_preview(&input).map_err(git_error)?;
            reply.insert("generatedAt".into(), json!(time::now_iso_utc()));
            Ok(Value::Object(reply))
        }
        "review.getDiffFileContents" => {
            let input = contents_input(payload).ok_or_else(invalid)?;
            bound(
                state,
                "getDiffFileContents",
                "diff file contents",
                &input.cwd,
            )?;
            if !review::in_repository(&input.cwd).map_err(git_error)? {
                return Err(json!({
                    "_tag": "VcsUnsupportedOperationError",
                    "operation": "ReviewService.getDiffFileContents",
                    "kind": "unknown",
                    "detail": "Unchanged diff expansion currently requires a Git repository.",
                }));
            }
            let state_dir = state.settings.state_dir();
            let internal = |path: &Path| {
                state_dir
                    .as_deref()
                    .is_some_and(|state_dir| assets::is_server_internal(state_dir, path))
            };
            review::file_contents(&input, &internal).map_err(git_error)
        }
        _ => {
            let (cwd, base) = commits_input(payload).ok_or_else(invalid)?;
            bound(state, "getBranchCommits", "commit list", &cwd)?;
            review::branch_commits(&cwd, base.as_deref()).map_err(git_error)
        }
    }
}
