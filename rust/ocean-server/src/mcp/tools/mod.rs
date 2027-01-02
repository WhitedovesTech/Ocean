//! The handlers, one module a toolkit. Each calls the service the socket
//! method of the same work calls; a tool with no such service here is not in
//! [`IMPLEMENTED`], so no agent is offered it.

mod attachments;
mod browser;
mod calls;
mod capabilities;
mod context;
mod create_threads;
mod delegation;
mod device;
mod environment;
mod forge;
mod handoff;
mod helper_call;
mod issues;
mod launch;
mod models;
mod pins;
mod projects;
mod pull_create;
mod pull_guides;
mod pull_requests;
mod pull_status;
mod queue;
mod schedules;
pub(super) mod search;
mod secrets;
mod settings_of;
mod thread_config;
mod threads;
pub(crate) mod timeline;
mod worktree;

use std::sync::Arc;

use axum::http::HeaderMap;
use serde_json::Value;

use super::{
    Mcp,
    catalog::Tool,
    client_input,
    credentials::Caller,
    reply::{Failure, Outcome},
};
use crate::state::AppState;

/// What one call works with.
pub(super) struct Call<'a> {
    pub(super) state: &'a Arc<AppState>,
    pub(super) mcp: &'a Arc<Mcp>,
    pub(super) caller: &'a Caller,
    pub(super) headers: &'a HeaderMap,
    /// How the calling client can be asked for a person's approval.
    pub(super) client: &'a client_input::Client,
}

const IMPLEMENTED: &[&str] = &[
    "send_to_user",
    "ocean_thread_list",
    "ocean_thread_read",
    "ocean_thread_organize",
    "ocean_thread_update",
    "ocean_thread_transfer",
    "ocean_pending_request",
    "ocean_queue",
    worktree::NAME,
    worktree::STATUS,
    handoff::NAME,
    search::TOOL_SEARCH,
    search::TOOL_CALL,
    launch::NAME,
    secrets::NAME,
];

/// The tools that change the environment rather than a thread.
const ENVIRONMENT_WRITES: [&str; 7] = [
    "run_scheduled_task_now",
    "ocean_project_create",
    "ocean_project_update",
    "ocean_project_delete",
    "ocean_project_clone",
    "ocean_environment_preferences_update",
    "ocean_mcp_server_update",
];

/// A call naming another machine never acts on this one. No machine is linked
/// here yet, so it is refused as Node refuses one it has no link to, after the
/// checks Node makes before it forwards a call.
fn elsewhere(call: &Call<'_>, tool: &Tool, arguments: &Value) -> Result<(), Failure> {
    let Some(environment) = arguments["environmentId"].as_str().map(str::trim) else {
        return Ok(());
    };
    if environment == call.mcp.environment_id {
        return Ok(());
    }
    let reads = serde_json::from_str::<Value>(tool.newer)
        .is_ok_and(|tool| tool["annotations"]["readOnlyHint"] == true);
    if ENVIRONMENT_WRITES.contains(&tool.name.as_str()) {
        context::writes_environment(call)?;
    } else if !reads {
        let caller = context::caller(call)?;
        context::assert_live(call, &caller)?;
    }
    Err(Failure::invalid(format!(
        "This environment is not linked to {environment}. ocean_environment_links lists the linked ones."
    )))
}

pub(super) fn implemented(name: &str) -> bool {
    IMPLEMENTED.contains(&name)
        || issues::NAMES.contains(&name)
        || pull_requests::NAMES.contains(&name)
        || pull_status::NAMES.contains(&name)
        || pull_guides::NAMES.contains(&name)
        || thread_config::NAMES.contains(&name)
        || name == pull_create::NAME
        || name == capabilities::NAME
        || name == create_threads::NAME
        || forge::NAMES.contains(&name)
        || projects::NAMES.contains(&name)
        || environment::NAMES.contains(&name)
        || attachments::NAMES.contains(&name)
        || calls::NAMES.contains(&name)
        || schedules::NAMES.contains(&name)
        || delegation::NAMES.contains(&name)
        || (browser::NAMES.contains(&name) && crate::browser::available())
        || (device::NAMES.contains(&name) && crate::node_helper::installed().is_some())
}

pub(super) fn runs_in_a_helper(name: &str) -> bool {
    browser::NAMES.contains(&name) || device::NAMES.contains(&name)
}

/// The fields of the result of a tool a helper answers. Its arguments are
/// checked by the handler that runs it.
pub(super) async fn in_helper(
    call: &Call<'_>,
    name: &str,
    arguments: &str,
) -> Result<String, String> {
    if device::NAMES.contains(&name) {
        device::run(call, name, arguments).await
    } else {
        browser::run(call, name, arguments).await
    }
}

/// The arguments are those the tool's schema admits.
pub(super) async fn call(call: &Call<'_>, tool: &Tool, arguments: Value) -> Outcome {
    elsewhere(call, tool, &arguments)?;
    match tool.name.as_str() {
        launch::NAME => launch::launch(call, &arguments).await,
        secrets::NAME => secrets::request(call, &arguments).await,
        name if delegation::NAMES.contains(&name) => delegation::call(call, name, &arguments).await,
        name if schedules::NAMES.contains(&name) => schedules::call(call, name, &arguments).await,
        name if calls::NAMES.contains(&name) => calls::call(call, name, &arguments).await,
        name if projects::NAMES.contains(&name) => projects::call(call, name, &arguments).await,
        "ocean_thread_send_attachments" => attachments::send(call, &arguments).await,
        name if attachments::NAMES.contains(&name) => attachments::call(call, name, &arguments),
        name if environment::NAMES.contains(&name) => {
            environment::call(call, name, &arguments).await
        }
        "send_to_user" => threads::send_to_user(call, &arguments),
        "ocean_thread_list" => threads::list(call, &arguments),
        "ocean_thread_read" => timeline::read(call, &arguments),
        "ocean_thread_organize" => threads::organize(call, &arguments),
        "ocean_thread_update" => threads::update(call, &arguments),
        "ocean_thread_transfer" => queue::transfer(call, &arguments),
        "ocean_pending_request" => queue::pending_request(call, &arguments),
        "ocean_queue" => queue::queue(call, &arguments),
        worktree::NAME => worktree::list(call, &arguments).await,
        worktree::STATUS => worktree::status(call).await,
        handoff::NAME => handoff::handoff(call, &arguments).await,
        name if issues::NAMES.contains(&name) => issues::call(call, name, &arguments).await,
        name if forge::NAMES.contains(&name) => forge::call(call, name, &arguments).await,
        name if pull_requests::NAMES.contains(&name) => {
            pull_requests::call(call, name, &arguments).await
        }
        pull_create::NAME => pull_create::create(call, &arguments).await,
        name if thread_config::NAMES.contains(&name) => thread_config::call(call, name, &arguments),
        name if pull_guides::NAMES.contains(&name) => {
            pull_guides::call(call, name, &arguments).await
        }
        capabilities::NAME => capabilities::call(call, &arguments).await,
        create_threads::NAME => create_threads::call(call, &arguments).await,
        name if pull_status::NAMES.contains(&name) => {
            pull_status::call(call, name, &arguments).await
        }
        other => Err(Failure::failed(format!("{other} has no handler."))),
    }
}
