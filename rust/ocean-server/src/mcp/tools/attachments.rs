//! An agent's pending uploads (`toolkits/attachment`). Sending them
//! (`ocean_thread_send_attachments`) is not ported yet.

use std::{
    collections::HashMap,
    sync::{Mutex, PoisonError},
};

use serde_json::{Value, json};

use super::{Call, context};
use crate::{
    attachment_writes, auth,
    mcp::reply::{Failure, Outcome},
};

pub(super) const NAMES: [&str; 2] = [
    "ocean_attachment_prepare_upload",
    "ocean_attachment_discard",
];

/// Who prepared each upload that was not yet sent or discarded.
static OWNERS: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);

fn owners<R>(run: impl FnOnce(&mut HashMap<String, String>) -> R) -> R {
    let mut owners = OWNERS.lock().unwrap_or_else(PoisonError::into_inner);
    run(owners.get_or_insert_default())
}

fn unavailable() -> Failure {
    Failure::failed("The operation could not be completed.")
}

pub(super) fn call(call: &Call<'_>, name: &str, arguments: &Value) -> Outcome {
    // Only a chat with a turn under way changes anything.
    let caller = context::caller(call)?;
    context::assert_live(call, &caller)?;
    let state_dir = call.state.settings.state_dir().ok_or_else(unavailable)?;
    let owner = &call.caller.thread_id;
    if name == "ocean_attachment_prepare_upload" {
        let upload = &arguments["upload"];
        if !attachment_writes::accepts("attachments.createUploadUrl", upload) {
            return Err(Failure::invalid("This file cannot be uploaded."));
        }
        let mut prepared =
            attachment_writes::create_upload_url(&state_dir, upload).map_err(|_| unavailable())?;
        let id = prepared["attachmentId"].as_str().unwrap_or_default();
        owners(|all| all.insert(id.to_string(), owner.clone()));
        // A hosted client cannot see the address it was set up with.
        let relative = prepared["relativeUrl"].as_str().unwrap_or_default();
        let url = auth::build_request_url(call.headers, relative);
        prepared["uploadUrl"] = json!(url);
        return Ok(prepared);
    }
    let id = arguments["attachmentId"]
        .as_str()
        .unwrap_or_default()
        .trim();
    if !owners(|all| all.get(id) == Some(owner)) {
        return Err(Failure::invalid(
            "Only the caller that prepared a pending upload can discard it.",
        ));
    }
    attachment_writes::delete_pending(&state_dir, arguments);
    owners(|all| all.remove(id));
    Ok(json!({}))
}
