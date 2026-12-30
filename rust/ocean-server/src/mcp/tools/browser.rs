//! The tools that need a browser. Node's own handlers answer them in the helper,
//! so their arguments, refusals and results are Node's. Who may call is
//! decided here.

use super::{Call, helper_call};
use crate::{browser, preview};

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
    let mut caller = helper_call::caller(call)?;
    if let Some(theme) = preview::viewer_theme(&call.caller.thread_id) {
        caller["theme"] = theme;
    }
    match browser::tool(name, arguments, caller).await? {
        browser::ToolReply::Result(result) => helper_call::fields(&result),
        browser::ToolReply::Error(_, message) => Err(message),
    }
}
