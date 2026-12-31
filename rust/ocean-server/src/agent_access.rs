//! When work an agent asked for may go beyond what it could run itself: a
//! project's setup script, a repository's hooks, changes to the environment.
//! As Node's `projectCommandsForAgent`.

use serde_json::Value;

use crate::{
    state::AppState,
    storage::{Store, ThreadLocation},
    task_folders::ProjectCommandsPermission,
};

/// The administrator's `limits.maxRuntimeMode`, when one is set.
pub(crate) fn ceiling(state: &AppState) -> Option<String> {
    state.chat.as_ref()?.engine.max_runtime_mode()
}

/// Full access in the default mode. A thread recorded above the administrator's
/// limit is not in it, whatever it records, and neither is one a link started.
pub(crate) fn full_access(state: &AppState, thread: &Value) -> bool {
    thread["runtimeMode"] == "full-access"
        && thread["interactionMode"] == "default"
        && thread["linkOrigin"].is_null()
        && ceiling(state).is_none_or(|max| max == "full-access")
}

/// Whether the project's own code (setup scripts, layout commands) may run
/// while this thread's workspace is prepared. Who sent the run's message asked
/// for it: an agent's request runs that code only from a thread in full access.
/// A thread that cannot be read might be below it.
pub(crate) fn project_commands_permission(
    state: &AppState,
    thread_id: &str,
    run_id: Option<&str>,
) -> ProjectCommandsPermission {
    let Some(store) = state
        .db_path
        .as_deref()
        .and_then(|path| Store::open(path).ok())
    else {
        return ProjectCommandsPermission::RequestNotPermitted;
    };
    let recorded = |id: &str| {
        store
            .read_thread_shells_in_location(Some(&[id.to_string()]), false, ThreadLocation::Any)
            .ok()?
            .pop()
    };
    let shell = |id: &str| recorded(id).filter(|thread| thread["deletedAt"].is_null());
    let Ok(Some((_, records))) = store.read_thread_snapshot(thread_id) else {
        return ProjectCommandsPermission::RequestNotPermitted;
    };
    let entry = |list: &str, id: &Value| {
        records[list]
            .as_array()?
            .iter()
            .find(|entry| entry["id"] == *id)
    };
    let message = run_id
        .and_then(|id| entry("runs", &Value::from(id)))
        .and_then(|run| entry("messages", &run["userMessageId"]));
    // A person's request stays theirs when the chat is deleted meanwhile, as
    // when that cancels the launch being cleaned up.
    let Some(prepared) = recorded(thread_id) else {
        return ProjectCommandsPermission::RequestNotPermitted;
    };
    let asked_by = message.map_or(&prepared["createdBy"], |message| &message["createdBy"]);
    if asked_by != "agent" {
        return ProjectCommandsPermission::Permitted;
    }
    let asker = message.and_then(|message| message["senderThreadId"].as_str());
    if asker
        .map_or_else(|| Some(prepared.clone()), shell)
        .is_some_and(|thread| full_access(state, &thread))
    {
        ProjectCommandsPermission::Permitted
    } else {
        ProjectCommandsPermission::AgentBelowFullAccess
    }
}

pub(crate) fn project_code_allowed(
    state: &AppState,
    thread_id: &str,
    run_id: Option<&str>,
) -> bool {
    matches!(
        project_commands_permission(state, thread_id, run_id),
        ProjectCommandsPermission::Permitted
    )
}
