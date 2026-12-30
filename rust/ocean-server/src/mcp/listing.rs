//! Which tools a chat's agent is offered: Node's `EnabledWhen` checks, then
//! what a client that lists only some of them asked to see. A tool whose
//! service this server lacks is offered to nobody.

use std::sync::Arc;

use axum::http::HeaderMap;

use super::{
    Mcp,
    catalog::{self, Gate, Tool},
    credentials::Caller,
    tools,
};
use crate::{
    repo_identity,
    state::AppState,
    storage::{Store, ThreadLocation},
};

/// Codex registers these two a second time, as plain tool calls.
const DIRECT_ONLY: &[&str] = &["ocean_thread_wait", "delegate_task"];
/// What a client that defers tools lists before it searches.
const DIRECT: &[&str] = &[
    "orchestrator_capabilities",
    "delegate_task",
    "task_status",
    TOOL_SEARCH,
];
pub(super) const TOOL_SEARCH: &str = "tool_search";
pub(super) const TOOL_CALL: &str = "tool_call";

/// Whether Node would offer and accept this tool for the caller.
pub(super) fn offered(mcp: &Mcp, caller: &Caller, tool: &Tool) -> bool {
    match tool.gate {
        Gate::All | Gate::Thread | Gate::LinksOn => true,
        Gate::Forge => caller.forge,
        Gate::NotSubagent => !caller.subagent,
        Gate::BackgroundWait => caller.capabilities.contains("background-wait"),
        // No outside client or linked environment signs in here yet.
        Gate::OutsideClient | Gate::Linked | Gate::WorkflowEvents => false,
        Gate::ThreadGroups => mcp.setting("threadGroupsEnabled") == true,
        Gate::Feedback => {
            let feedback = mcp.setting("agentFeedback");
            feedback["mode"].as_str().is_some_and(|mode| mode != "off")
        }
    }
}

/// Whether the thread's project is on a forge the pull request tools can read.
/// What cannot be read is offered, as Node offers it.
pub(super) async fn on_forge(state: &Arc<AppState>, thread_id: &str) -> bool {
    let (state, thread_id) = (Arc::clone(state), thread_id.to_string());
    tokio::task::spawn_blocking(move || {
        let Some(store) = state
            .db_path
            .as_deref()
            .and_then(|path| Store::open(path).ok())
        else {
            return true;
        };
        let ids = [thread_id];
        let Ok(Some(thread)) = store
            .read_thread_shells_in_location(Some(&ids), false, ThreadLocation::Any)
            .map(|mut shells| shells.pop())
        else {
            return true;
        };
        let Ok(projects) = store.read_projects() else {
            return true;
        };
        projects
            .iter()
            .find(|project| project["id"] == thread["projectId"])
            .and_then(|project| project["workspaceRoot"].as_str())
            .and_then(|root| repo_identity::resolve(&state, root))
            .is_some_and(|identity| identity.github)
    })
    .await
    .unwrap_or(true)
}

/// The `tools/list` entries for this request.
pub(super) fn listed(
    mcp: &Mcp,
    caller: &Caller,
    headers: &HeaderMap,
    sessionless: bool,
) -> Vec<&'static str> {
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
    };
    let direct_only = header("ocean-direct-tools") == Some("1");
    let mode = header("ocean-tool-exposure")
        .filter(|mode| *mode == "deferred" || *mode == "deferred-proxy");
    catalog::tools()
        .iter()
        .filter(|tool| tools::implemented(&tool.name) && offered(mcp, caller, tool))
        .filter(|tool| {
            let name = tool.name.as_str();
            if direct_only && !DIRECT_ONLY.contains(&name) {
                return false;
            }
            match mode {
                None => name != TOOL_SEARCH && name != TOOL_CALL,
                Some("deferred-proxy") => DIRECT.contains(&name) || name == TOOL_CALL,
                Some(_) => DIRECT.contains(&name) || mcp.loaded(&caller.credential_id, name),
            }
        })
        .map(|tool| if sessionless { tool.newer } else { tool.older })
        .collect()
}
