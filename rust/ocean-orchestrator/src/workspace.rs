//! Moving a thread's workspace, and ending the provider sessions a change of it
//! or of its launch settings leaves behind.

use serde_json::{Value, json};

use crate::{
    Env, Refusal, State, StateError,
    emit::{Emitter, Meta},
    rejected,
    rules::{self, text},
    state::Table,
    thread_state::thread_has_unfinished_work,
};

/// Commands this module decides.
pub(crate) fn handles(command_type: &str) -> bool {
    matches!(
        command_type,
        "thread.workspace.move" | "thread.project.adopt-folder"
    )
}

pub(crate) fn decide(
    state: &dyn State,
    command: &Value,
    command_type: &str,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    let thread_id = text(command, "threadId");
    let Some(thread) = state.thread(thread_id)? else {
        return Err(rejected(format!(
            "No orchestration projection exists for thread {thread_id}."
        )));
    };
    if thread.get("deletedAt").is_some_and(|at| !at.is_null()) {
        return Err(rejected(format!("Thread {thread_id} is deleted.")));
    }
    if command_type == "thread.project.adopt-folder" {
        adopt_folder(state, command, thread, env, emit)
    } else {
        move_workspace(state, command, thread, env, emit)
    }
}

/// `getWorkspaceMoveBlocker`: why the thread cannot move now, as
/// `unfinished-work` or `checkpoint-capture`.
pub fn workspace_move_blocker(
    state: &dyn State,
    thread_id: &str,
) -> Result<Option<&'static str>, StateError> {
    let runs = state.rows(thread_id, Table::Runs)?;
    let requests = state.rows(thread_id, Table::RuntimeRequests)?;
    // A launch without a message has no run, but its setup can still bind a
    // worktree or fail.
    if thread_has_unfinished_work(&runs, &requests) || state.workspace_held(thread_id)? {
        return Ok(Some("unfinished-work"));
    }
    Ok(state
        .unsettled_checkpoint_capture(thread_id)?
        .then_some("checkpoint-capture"))
}

fn move_workspace(
    state: &dyn State,
    command: &Value,
    thread: Value,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    let thread_id = text(command, "threadId");
    let handoff = &thread["handoff"];
    match text(handoff, "state") {
        "departed" => {
            return Err(rejected(format!(
                "This thread moved to {}. Continue it there.",
                text(handoff, "label")
            )));
        }
        "departing" => {
            return Err(rejected(format!(
                "This thread is moving to {}.",
                text(handoff, "label")
            )));
        }
        _ => {}
    }
    let project_id = text(command, "projectId");
    let worktree = &command["worktreePath"];
    if thread["projectId"] != command["expectedProjectId"]
        || thread["worktreePath"] != command["expectedWorktreePath"]
    {
        return Err(rejected("The thread's workspace changed. Try again."));
    }
    let same_project = thread["projectId"] == project_id;
    if thread["lineage"]["sideChat"] == true && !same_project {
        return Err(rejected("Side chats cannot change projects."));
    }
    if !thread["archivedAt"].is_null() || thread["lineage"]["relationshipToParent"] == "subagent" {
        return Err(rejected(
            "Only active threads outside a subagent session can change workspace.",
        ));
    }
    if handoff["state"] == "pending" {
        return Err(rejected(
            "Cancel the current machine move before changing workspace.",
        ));
    }
    if let Some(blocker) = workspace_move_blocker(state, thread_id)? {
        return Err(rejected(if blocker == "unfinished-work" {
            "Finish or stop the thread's current work before moving it."
        } else {
            "This thread is still saving a checkpoint. Try again after it finishes."
        }));
    }
    let Some(root) = state.open_project_root(project_id)? else {
        return Err(rejected("The destination project is unavailable."));
    };
    let cwd = worktree.as_str().unwrap_or(&root);
    if !state.is_directory(cwd)? {
        return Err(rejected(format!(
            "The destination directory is unavailable: {cwd}"
        )));
    }
    let changed = !same_project || thread["worktreePath"] != *worktree;

    let mut moved = thread;
    moved["projectId"] = json!(project_id);
    moved["worktreePath"] = worktree.clone();
    if changed {
        moved["branch"] = Value::Null;
        moved["branchPullRequest"] = Value::Null;
        moved["updatedAt"] = json!(env.now_iso());
    }
    // A repaired project folder keeps the thread's path fields, but live
    // sessions still run in the old folder.
    let ending = sessions_to_end(state, env, thread_id, SessionChange::Workspace, None)?;
    let instance = text(&moved, "providerInstanceId").to_string();
    emit.event(
        env,
        "thread.metadata-updated",
        thread_id,
        Meta::provider(&instance),
        moved,
    );
    end_sessions(env, emit, thread_id, SessionChange::Workspace, &ending);
    Ok(())
}

/// Moves a thread to a project rooted at the folder it already works in, so its
/// cwd never changes.
fn adopt_folder(
    state: &dyn State,
    command: &Value,
    thread: Value,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    let thread_id = text(command, "threadId");
    let refuse = |reason: String| Err(rejected(format!("Thread {thread_id} {reason}")));
    if thread["lineage"]["sideChat"] == true {
        return refuse("is a side chat and cannot change projects.".to_string());
    }
    let runs = state.rows(thread_id, Table::Runs)?;
    let requests = state.rows(thread_id, Table::RuntimeRequests)?;
    if thread_has_unfinished_work(&runs, &requests) {
        return refuse("still has work in progress. Finish or stop it first.".to_string());
    }
    let project_id = text(command, "projectId");
    let Some(target) = state.live_project_root(project_id)? else {
        return refuse(format!("cannot move to missing project {project_id}."));
    };
    // The thread always lands in the project root, so the move must not change
    // its cwd.
    let cwd = match thread["worktreePath"].as_str() {
        Some(path) => Some(path.to_string()),
        None => state.project_root(text(&thread, "projectId"))?,
    };
    if cwd.as_deref() != Some(target.as_str()) {
        return refuse(format!("does not work in {target}."));
    }
    let mut moved = thread;
    moved["projectId"] = json!(project_id);
    moved["worktreePath"] = Value::Null;
    moved["updatedAt"] = json!(env.now_iso());
    let instance = text(&moved, "providerInstanceId").to_string();
    emit.event(
        env,
        "thread.metadata-updated",
        thread_id,
        Meta::provider(&instance),
        moved,
    );
    Ok(())
}

/// A change that ends the sessions running under the old settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionChange {
    Workspace,
    RuntimeMode,
    Tools,
}

/// The attached sessions a change ends, refused when ending one would cut off
/// its work. `turn_blocks` names the change when a running turn refuses it.
pub(crate) fn sessions_to_end(
    state: &dyn State,
    env: &Env<'_>,
    thread_id: &str,
    change: SessionChange,
    turn_blocks: Option<&str>,
) -> Result<Vec<Value>, Refusal> {
    let mut sessions = state.rows(thread_id, Table::ProviderSessions)?;
    sessions.retain(|session| {
        !matches!(text(session, "status"), "stopped" | "error")
            && (change != SessionChange::RuntimeMode
                || session["capabilities"]["sessions"]["supportsRuntimeModeSwitchInSession"]
                    != true)
    });
    if sessions.is_empty() {
        return Ok(sessions);
    }
    // A thread can keep another provider's idle session bound; only the active
    // run's own matters.
    if let Some(blocks) = turn_blocks
        && state.rows(thread_id, Table::Runs)?.iter().any(|run| {
            matches!(text(run, "status"), "starting" | "running")
                && (change != SessionChange::RuntimeMode
                    || sessions
                        .iter()
                        .any(|session| session["providerInstanceId"] == run["providerInstanceId"]))
        })
    {
        return Err(rejected(format!(
            "Thread {thread_id} has an active turn. Stop the current turn to {blocks}."
        )));
    }
    if sessions
        .iter()
        .any(|session| rules::session_is_busy(env, session, thread_id))
    {
        return Err(rejected(
            "The current session is still running background agents or commands, and this change would end them. Wait for them to finish, or press Stop, then try again.",
        ));
    }
    Ok(sessions)
}

pub(crate) fn end_sessions(
    env: &mut Env<'_>,
    emit: &mut Emitter,
    thread_id: &str,
    change: SessionChange,
    sessions: &[Value],
) {
    let reason = match change {
        SessionChange::Workspace => "Workspace changed.",
        SessionChange::RuntimeMode => "Runtime mode changed.",
        SessionChange::Tools => "Tools changed.",
    };
    for session in sessions {
        let id = text(session, "id");
        let meta =
            Meta::provider(text(session, "providerInstanceId")).driver(text(session, "driver"));
        let detached_at = env.now_iso();
        emit.event(
            env,
            "provider-session.detached",
            thread_id,
            meta,
            json!({ "providerSessionId": id, "detachedAt": detached_at, "reason": reason }),
        );
        emit.effect(
            thread_id,
            id,
            json!({
                "type": "provider-session.detach",
                "providerSessionId": id,
                "detail": reason,
            }),
        );
    }
}
