//! The tools that need a browser. Node's own handlers answer them in the helper,
//! so their arguments, refusals and results are Node's. Who may call is
//! decided here.

use serde_json::json;

use super::{
    Call,
    context::{self, text},
};
use crate::{agent_access, browser, mcp::reply::Failure, preview};

pub(super) const NAMES: [&str; 16] = [
    "html_preview",
    "html_render",
    "preview_status",
    "preview_open",
    "preview_navigate",
    "preview_resize",
    "preview_set_appearance",
    "preview_snapshot",
    "preview_act",
    "preview_evaluate",
    "preview_wait_for",
    "preview_dialog",
    "preview_recording_start",
    "preview_recording_stop",
    "ocean_preview_list",
    "ocean_preview_close",
];

/// The result's fields, or why the call is refused.
pub(super) async fn run(call: &Call<'_>, name: &str, arguments: &str) -> Result<String, String> {
    let shell =
        context::shell(call, &call.caller.thread_id).map_err(|failure: Failure| failure.message)?;
    let thread = match &shell {
        None => "gone",
        Some(shell) if context::assert_live(call, shell).is_ok() => "live",
        Some(_) => "idle",
    };
    let shell = shell.unwrap_or_default();
    let mode = |key: &str, default: &'static str| {
        let value = text(&shell, key);
        if value.is_empty() {
            default.to_string()
        } else {
            value.to_string()
        }
    };
    // A thread recorded above the administrator's limit reads files no more
    // freely than the limit allows.
    let runtime_mode = match agent_access::ceiling(call.state) {
        Some(max) if mode("runtimeMode", "approval-required") == "full-access" => max,
        _ => mode("runtimeMode", "approval-required"),
    };
    let mut caller = json!({
        "environmentId": call.mcp.environment_id,
        "threadId": call.caller.thread_id,
        "providerSessionId": call.caller.credential_id,
        "providerInstanceId": call.caller.instance_id,
        "requestNamespace": call.caller.credential_id,
        "thread": thread,
        "runtimeMode": runtime_mode,
        "interactionMode": mode("interactionMode", "default"),
    });
    if let Some(theme) = preview::viewer_theme(&call.caller.thread_id) {
        caller["theme"] = theme;
    }
    match browser::tool(name, arguments, caller).await? {
        browser::ToolReply::Result(result) => result
            .strip_prefix('{')
            .and_then(|result| result.strip_suffix('}'))
            .map(str::to_string)
            .ok_or_else(|| "The browser helper's answer is not a result.".to_string()),
        browser::ToolReply::Error(_, message) => Err(message),
    }
}
