//! An agent's uploads and sending them to a thread (`toolkits/attachment`).

use std::{
    collections::HashMap,
    sync::{Mutex, PoisonError},
};

use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::{Call, calls, context};
use crate::{
    attachment_claims, attachment_writes, auth,
    mcp::reply::{Failure, Outcome},
    storage::Store,
};

pub(super) const NAMES: [&str; 3] = [
    "ocean_attachment_prepare_upload",
    "ocean_attachment_discard",
    SEND,
];
const SEND: &str = "ocean_thread_send_attachments";

/// Who prepared each upload that was not yet sent or discarded.
static OWNERS: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);

fn owners<R>(run: impl FnOnce(&mut HashMap<String, String>) -> R) -> R {
    let mut owners = OWNERS.lock().unwrap_or_else(PoisonError::into_inner);
    run(owners.get_or_insert_default())
}

fn unavailable() -> Failure {
    Failure::failed("The operation could not be completed.")
}

/// What the request names, the same for the same request.
fn digest(value: &Value) -> String {
    fn write(value: &Value, out: &mut String) {
        match value {
            Value::Object(fields) => {
                let mut fields: Vec<_> = fields.iter().collect();
                fields.sort_by_key(|(name, _)| *name);
                for (name, value) in fields {
                    out.push_str(&Value::from(name.as_str()).to_string());
                    write(value, out);
                }
                out.push('}');
            }
            Value::Array(items) => {
                out.push('[');
                items.iter().for_each(|item| write(item, out));
                out.push(']');
            }
            value => out.push_str(&value.to_string()),
        }
    }
    let mut text = String::new();
    write(value, &mut text);
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The files named, each a pending upload or one the thread already holds.
fn resolve(call: &Call<'_>, thread_id: &str, named: &[Value]) -> Result<Vec<Value>, Failure> {
    if named.iter().all(attachment_claims::is_pending) {
        return Ok(named.to_vec());
    }
    let db = call.state.db_path.as_deref().ok_or_else(unavailable)?;
    let projection = Store::open(db)
        .and_then(|store| store.read_thread_snapshot(thread_id))
        .map_err(|_| unavailable())?
        .map(|(_, projection)| projection)
        .ok_or_else(unavailable)?;
    let held: HashMap<&str, &Value> = projection["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|message| message["attachments"].as_array())
        .flatten()
        .filter_map(|attachment| Some((attachment["id"].as_str()?, attachment)))
        .collect();
    named
        .iter()
        .map(|attachment| {
            if attachment_claims::is_pending(attachment) {
                return Ok(attachment.clone());
            }
            let id = attachment["id"].as_str().unwrap_or_default();
            held.get(id).map(|held| (*held).clone()).ok_or_else(|| {
                Failure::invalid(
                    "Attachments must be pending uploads or already belong to the target thread.",
                )
            })
        })
        .collect()
}

pub(super) async fn send(call: &Call<'_>, arguments: &Value) -> Outcome {
    let id = context::argument(arguments, "threadId").unwrap_or(&call.caller.thread_id);
    context::guard_threads(call, &[Some(id)])?;
    let thread = context::target(call, arguments)?;
    calls::sendable(call, &thread, id)?;
    if !thread["archivedAt"].is_null() {
        return Err(Failure::invalid(
            "Unarchive the target thread before sending attachments.",
        ));
    }
    let named = arguments["attachments"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let attachments = resolve(call, id, named)?;
    let message = context::argument(arguments, "message").unwrap_or_default();
    let key = context::argument(arguments, "clientRequestId");
    let (command_id, message_id) = match key {
        // A key names one command. The request is in the message id, taken
        // before claiming renames the uploads.
        Some(key) => {
            let command_id = calls::stable(call, "command", "thread-send-attachments", key);
            let request = json!([command_id, id, message, attachments]);
            let message_id = format!("message:mcp:attachments:{}", digest(&request));
            (command_id, message_id)
        }
        None => {
            let command_id = format!("mcp:{}", uuid::Uuid::new_v4());
            (command_id.clone(), command_id)
        }
    };
    let mut input = json!({
        "projectId": thread["projectId"],
        "commandId": command_id,
        "threadId": id,
        "senderThreadId": call.caller.thread_id,
        "messageId": message_id,
        "text": message,
        "attachments": attachments,
        "mode": "auto",
        "createdBy": "agent",
        "creationSource": "mcp",
    });
    let engine = context::chat(call)?.engine.clone();
    let doing = format!("send to thread {id}");
    let failed = |error: Value| {
        if key.is_some() && error["_tag"] == "ThreadManagementDurableRunProjectionError" {
            Failure::invalid(
                "This clientRequestId was already used for another send. Use a new key for a new message.",
            )
        } else {
            calls::refused(&error, &doing)
        }
    };
    // Only the first call of a key needs the pending files.
    let claimed = if key.is_some() && engine.has_accepted_receipt(&command_id) {
        None
    } else {
        let state_dir = call.state.settings.state_dir().ok_or_else(unavailable)?;
        match attachment_claims::claim(&state_dir, id, &attachments) {
            Ok(claimed) => Some(claimed),
            // A refused send's retry replays its refusal, even once the upload is gone.
            Err(_) if engine.has_receipt(&command_id) => None,
            Err(error) => return Err(Failure::failed(error)),
        }
    };
    if let Some(claimed) = &claimed {
        input["attachments"] = json!(claimed.attachments);
    }
    let sent = engine.send_to_thread(input).await;
    if let Some(claimed) = claimed {
        match &sent {
            Ok(sent) => claimed.release_all_but(
                &sent["message"]["attachments"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|attachment| Some(attachment["id"].as_str()?.to_string()))
                    .collect(),
            ),
            Err(_) if !engine.has_accepted_receipt(&command_id) => {
                claimed.release_all_but(&Default::default());
            }
            Err(_) => {}
        }
    }
    let sent = sent.map_err(failed)?;
    Ok(json!({
        "threadId": id,
        "messageId": message_id,
        "runId": sent["run"]["id"],
        "status": sent["run"]["status"],
    }))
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
