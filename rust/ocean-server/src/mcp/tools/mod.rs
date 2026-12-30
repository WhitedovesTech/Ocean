//! The handlers, one module a toolkit. Each calls the service the socket
//! method of the same work calls; a tool with no such service here is not in
//! [`IMPLEMENTED`], so no agent is offered it.

mod context;
mod pins;
mod queue;
pub(super) mod search;
mod threads;
pub(crate) mod timeline;

use std::sync::Arc;

use axum::http::HeaderMap;
use serde_json::Value;

use super::{
    Mcp,
    catalog::Tool,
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
    search::TOOL_SEARCH,
    search::TOOL_CALL,
];

pub(super) fn implemented(name: &str) -> bool {
    IMPLEMENTED.contains(&name)
}

/// The arguments are those the tool's schema admits.
pub(super) async fn call(call: &Call<'_>, tool: &Tool, arguments: Value) -> Outcome {
    match tool.name.as_str() {
        "send_to_user" => threads::send_to_user(call, &arguments),
        "ocean_thread_list" => threads::list(call, &arguments),
        "ocean_thread_read" => timeline::read(call, &arguments),
        "ocean_thread_organize" => threads::organize(call, &arguments),
        "ocean_thread_update" => threads::update(call, &arguments),
        "ocean_thread_transfer" => queue::transfer(call, &arguments),
        "ocean_pending_request" => queue::pending_request(call, &arguments),
        "ocean_queue" => queue::queue(call, &arguments),
        other => Err(Failure::failed(format!("{other} has no handler."))),
    }
}
