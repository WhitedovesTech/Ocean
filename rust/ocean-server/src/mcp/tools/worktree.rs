//! A thread's branches and worktrees, over the listing `vcs.listRefs` gives.
//!
//! Not offered: `ocean_worktree_handoff`, which needs the engine to carry a turn
//! over to the new folder.

use std::{path::Path, sync::Arc};

use serde_json::{Value, json};

use ocean_git::refs;

use super::{
    Call,
    context::{self, store, target, text},
    settings_of::Settings,
};
use crate::{
    git,
    mcp::reply::{Failure, Outcome},
};

pub(super) const NAME: &str = "ocean_worktree_list";
pub(super) const STATUS: &str = "ocean_worktree_status";

/// Node's `WorktreeMcpFailure`.
fn refused(code: &str, message: impl AsRef<str>) -> Failure {
    Failure {
        tag: "WorktreeMcpFailure",
        message: message.as_ref().to_string(),
        json: format!(
            r#"{{"_tag":"WorktreeMcpFailure","code":{},"message":{}}}"#,
            Value::from(code),
            Value::from(message.as_ref())
        ),
    }
}

/// Where the caller's thread works, asking Git for the branch: the record only
/// follows it while a client watches or a turn ends.
pub(super) async fn status(call: &Call<'_>) -> Outcome {
    let thread_id = &call.caller.thread_id;
    let thread = context::shell(call, thread_id)?
        .filter(|thread| thread["deletedAt"].is_null())
        .ok_or_else(|| {
            refused(
                "thread_not_found",
                format!("Thread '{thread_id}' was not found."),
            )
        })?;
    let project_id = text(&thread, "projectId");
    let root = store(call)?
        .read_projects()
        .map_err(|_| unavailable())?
        .into_iter()
        .find(|project| project["id"] == project_id)
        .map(|project| text(&project, "workspaceRoot").to_string())
        .ok_or_else(|| {
            refused(
                "project_not_found",
                format!("Project '{project_id}' was not found for thread '{thread_id}'."),
            )
        })?;
    let from_origin = Settings::new(&call.state.settings.snapshot().settings)
        .for_project(project_id, "newWorktreesStartFromOrigin")
        == true;
    let worktree = thread["worktreePath"].as_str().map(String::from);
    let recorded = thread["branch"].as_str().map(String::from);
    let state = Arc::clone(call.state);
    let folder = worktree.clone();
    let known = recorded.clone();
    let checked_out = tokio::task::spawn_blocking(move || {
        let folder = folder?;
        let branch = refs::current_branch(&folder).ok().flatten()?;
        // Publishing it brings every thread of this worktree up to date.
        if known.as_deref() != Some(branch.as_str()) {
            git::refresh_after_checkout(&state, &folder);
        }
        Some(branch)
    })
    .await
    .map_err(|_| unavailable())?;
    Ok(json!({
        "attached": worktree.is_some(),
        "worktreePath": worktree,
        "branch": checked_out.or(recorded),
        "projectWorkspaceRoot": root,
        "defaultStartFromOrigin": from_origin,
    }))
}

fn unavailable() -> Failure {
    Failure::failed("The operation could not be completed.")
}

pub(super) async fn list(call: &Call<'_>, arguments: &Value) -> Outcome {
    let thread = target(call, arguments)?;
    let root = store(call)?
        .read_projects()
        .map_err(|_| unavailable())?
        .into_iter()
        .find(|project| project["id"] == thread["projectId"])
        .map(|project| text(&project, "workspaceRoot").to_string())
        .ok_or_else(|| Failure::invalid("The project was not found."))?;
    let mut asked = arguments.clone();
    if let Some(asked) = asked.as_object_mut() {
        asked.remove("threadId");
        asked.retain(|_, value| !value.is_null());
    }
    // Storage cleanup removes a worktree but keeps its path on the thread;
    // leftovers can keep the folder.
    let worktree = thread["worktreePath"]
        .as_str()
        .filter(|path| *path != root && Path::new(path).exists())
        .map(String::from);
    let state = Arc::clone(call.state);
    tokio::task::spawn_blocking(move || {
        let refs = |folder: &str| {
            let mut payload = asked.clone();
            payload["cwd"] = json!(folder);
            git::answer(&state, "vcs.listRefs", &payload).map_err(|_| unavailable())
        };
        match worktree.map(|folder| refs(&folder)).transpose()? {
            Some(listed) if listed["isRepo"] == true => Ok(listed),
            _ => refs(&root),
        }
    })
    .await
    .map_err(|_| unavailable())?
}
