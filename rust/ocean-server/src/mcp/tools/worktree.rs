//! A thread's branches and worktrees, over the listing `vcs.listRefs` gives.
//!
//! Not offered: `ocean_worktree_handoff` and `ocean_worktree_status`, which have
//! no service here.

use std::{path::Path, sync::Arc};

use serde_json::{Value, json};

use super::{
    Call,
    context::{store, target, text},
};
use crate::{
    git,
    mcp::reply::{Failure, Outcome},
};

pub(super) const NAME: &str = "ocean_worktree_list";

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
