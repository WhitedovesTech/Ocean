//! `WorktreeBranchSync.ts`: when Git says a worktree is on another branch, the
//! record of every thread that works there follows.

use std::{collections::HashMap, sync::Arc};

use ocean_git::refs;
use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::{git, state::AppState};

struct Recorded {
    id: String,
    worktree: String,
    thread: Value,
}

fn threads(state: &AppState) -> Vec<Recorded> {
    let Some(chat) = &state.chat else {
        return Vec::new();
    };
    chat.writer
        .run(|conn| {
            let mut statement = conn.prepare(
                "SELECT thread_id, payload_json FROM orchestration_v2_projection_threads
                 WHERE deleted_at IS NULL
                   AND json_extract(payload_json, '$.worktreePath') IS NOT NULL",
            )?;
            let rows = statement.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            rows.collect::<Result<Vec<_>, _>>()
        })
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(id, payload)| {
            let thread: Value = serde_json::from_str(&payload).ok()?;
            let worktree = thread["worktreePath"].as_str()?.to_string();
            Some(Recorded {
                id,
                worktree,
                thread,
            })
        })
        .collect()
}

fn reconcile(state: &AppState, folder: &str, branch: &str) {
    let mut sharing: Vec<Recorded> = threads(state)
        .into_iter()
        .filter(|recorded| {
            recorded.thread["branch"] != branch && git::status_folder(&recorded.worktree) == folder
        })
        .collect();
    // Each update stamps the thread, so this order keeps the list's.
    sharing.sort_by(|left, right| {
        let key = |recorded: &Recorded| {
            (
                !recorded.thread["archivedAt"].is_null(),
                recorded.thread["updatedAt"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                recorded.id.clone(),
            )
        };
        key(left).cmp(&key(right))
    });
    // A status may wait behind a rename or another checkout.
    if sharing.is_empty() || refs::current_branch(folder).ok().flatten().as_deref() != Some(branch)
    {
        return;
    }
    let Some(chat) = &state.chat else {
        return;
    };
    for recorded in sharing {
        let update = json!({
            "type": "thread.metadata.update",
            "commandId": uuid::Uuid::new_v4().to_string(),
            "threadId": recorded.id,
            "branch": branch,
            "expectedBranch": recorded.thread["branch"],
            "expectedWorktreePath": recorded.worktree,
        });
        if let Err(error) = chat.engine.dispatch(update) {
            eprintln!("a worktree branch update was rejected: {error}");
        }
    }
}

/// Follows every branch the server reads for as long as it runs.
pub fn start(state: &Arc<AppState>) {
    if state.chat.is_none() {
        return;
    }
    let state = Arc::clone(state);
    let mut branches = git::branch_reads();
    tokio::spawn(async move {
        // The last branch read of each folder: only a change is followed.
        let mut seen: HashMap<String, String> = HashMap::new();
        loop {
            let (folder, branch) = match branches.recv().await {
                Ok(read) => read,
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    seen.clear();
                    continue;
                }
                Err(broadcast::error::RecvError::Closed) => return,
            };
            if seen.insert(folder.clone(), branch.clone()).as_ref() == Some(&branch) {
                continue;
            }
            let state = Arc::clone(&state);
            let followed = tokio::task::spawn_blocking(move || {
                reconcile(&state, &git::status_folder(&folder), &branch);
            })
            .await;
            if followed.is_err() {
                eprintln!("following a worktree's branch failed");
            }
        }
    });
}
