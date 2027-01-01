//! `request_secret`: a card in the thread, waited on until the user answers it.
//! The agent gets a ref or a file path, never the value.

use std::{sync::Arc, time::Duration};

use percent_encoding::utf8_percent_encode;
use serde_json::{Value, json};
use tokio::time::Instant;

use super::{
    Call,
    context::{argument, assert_live, caller, chat, store, text, unavailable},
    threads::COMPONENT,
};
use crate::{
    mcp::reply::{Failure, Outcome},
    secret_requests::{self, asked, is_over},
};

pub(super) const NAME: &str = "request_secret";

const POLL: Duration = Duration::from_millis(500);
const DEFAULT_TIMEOUT_MS: u64 = 10 * 60 * 1_000;
const MAX_TIMEOUT_MS: u64 = 60 * 60 * 1_000;

/// What the agent reads when its card ends without a secret.
fn note(status: &str) -> &'static str {
    match status {
        "declined" => {
            "The user declined. Don't ask for it in chat or another way; say what's blocked and go on without it."
        }
        "cancelled" => {
            "The card closed with the run. Ask again with a new clientRequestId only if the secret is still needed."
        }
        _ => {
            "No answer in time. Don't ask in chat; ask again with a new clientRequestId only if it is still needed."
        }
    }
}

/// Only this call can hand the agent its ref, so the card must not outlive it:
/// a timeout, a failed wait or an abandoned call closes it as cancelled.
struct Card {
    chat: crate::chat::Chat,
    command: Value,
    open: bool,
}

impl Drop for Card {
    fn drop(&mut self) {
        if self.open
            && let Err(error) = self.chat.engine.dispatch(self.command.clone())
        {
            eprintln!("could not close a secret request card: {error}");
        }
    }
}

fn not_active() -> Failure {
    Failure::orchestrator(
        "parent_not_active",
        "Asking for a secret requires an active run owned by this MCP provider session.",
    )
}

/// The caller's turn under way, as `(run id, its root node)`.
fn active_run(call: &Call<'_>, thread: &Value) -> Result<(String, String), Failure> {
    let run_id = thread["activeRunId"].as_str().ok_or_else(not_active)?;
    let (_, records) = store(call)?
        .read_thread_snapshot(&call.caller.thread_id)
        .map_err(|_| unavailable())?
        .ok_or_else(unavailable)?;
    records["runs"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|run| run["id"] == run_id)
        .filter(|run| run["providerInstanceId"] == call.caller.instance_id.as_str())
        .and_then(|run| run["rootNodeId"].as_str())
        .map(|node| (run_id.to_string(), node.to_string()))
        .ok_or_else(not_active)
}

pub(super) async fn request(call: &Call<'_>, arguments: &Value) -> Outcome {
    let thread = caller(call)?;
    assert_live(call, &thread)?;
    let thread_id = call.caller.thread_id.as_str();
    let (run_id, node_id) = active_run(call, &thread)?;
    let fields = &arguments["fields"];
    let value = argument(arguments, "value");
    let asked_delivery = argument(arguments, "delivery");
    if !fields.is_null() && (value.is_some() || asked_delivery == Some("secretRef")) {
        return Err(Failure::invalid(
            "`fields` values are saved as files. Leave out `value` and `delivery: \"secretRef\"`.",
        ));
    }
    let to_file = !fields.is_null() || asked_delivery == Some("file");
    let request_key = argument(arguments, "clientRequestId")
        .map_or_else(|| uuid::Uuid::new_v4().to_string(), String::from);
    // A secret the user already pasted needs no card: it goes straight to a file.
    if let Some(value) = value {
        if asked_delivery == Some("secretRef") {
            return Err(Failure::invalid(
                "A pasted `value` is saved as a file. Leave out `delivery: \"secretRef\"`.",
            ));
        }
        let file = secret_requests::save_pasted(
            call.state,
            thread_id,
            &call.caller.credential_id,
            &request_key,
            value,
        )
        .map_err(|failed| Failure::failed(failed.message()))?;
        return Ok(json!({ "status": "saved", "file": file }));
    }
    let part = |value: &str| utf8_percent_encode(value, COMPONENT).to_string();
    let key = format!("{run_id}:{request_key}");
    let item_id = format!(
        "turn-item:secret-request:{}:{}",
        part(thread_id),
        part(&key)
    );
    let record = |status: &str| {
        let mut command = json!({
            "type": "secret_request.record",
            "commandId": format!(
                "command:mcp:{}:{}:{}",
                part(&call.caller.credential_id),
                part(&format!("secret-{status}")),
                part(&key),
            ),
            "threadId": thread_id,
            "runId": run_id,
            "nodeId": node_id,
            "turnItemId": item_id,
            "label": text(arguments, "label").trim(),
            "reason": text(arguments, "reason").trim(),
            "secretStatus": status,
        });
        for name in ["url", "placeholder", "fields"] {
            if !arguments[name].is_null() {
                command[name] = arguments[name].clone();
            }
        }
        if to_file {
            command["delivery"] = json!("file");
        }
        command
    };
    let chat = chat(call)?.clone();
    chat.engine.dispatch(record("pending")).map_err(|error| {
        Failure::failed(format!("Could not record the secret request: {error}"))
    })?;
    let mut card = Card {
        chat,
        command: record("cancelled"),
        open: true,
    };
    let timeout = arguments["timeoutMs"]
        .as_u64()
        .unwrap_or(DEFAULT_TIMEOUT_MS)
        .min(MAX_TIMEOUT_MS);
    let deadline = Instant::now() + Duration::from_millis(timeout);
    let state = Arc::clone(call.state);
    let status = loop {
        let found = asked(&state, thread_id, &item_id).map_err(|failed| {
            Failure::failed(format!(
                "Unable to read the secret request: {}",
                failed.message()
            ))
        })?;
        let answered = found
            .card
            .as_ref()
            .and_then(|card| card["secretStatus"].as_str())
            .filter(|status| *status != "pending");
        if let Some(status) = answered {
            card.open = false;
            break status.to_string();
        }
        // The turn ended, or a steer restarted it under a new root: the card
        // can never be answered into the attempt that asked.
        let superseded = found
            .run
            .as_ref()
            .is_none_or(|run| is_over(run) || run["rootNodeId"] != node_id.as_str());
        if superseded {
            break "cancelled".to_string();
        }
        if Instant::now() >= deadline {
            break "timed_out".to_string();
        }
        tokio::time::sleep(POLL.min(deadline.saturating_duration_since(Instant::now()))).await;
    };
    drop(card);
    if status != "saved" {
        return Ok(json!({ "status": status, "note": note(&status) }));
    }
    if to_file {
        let saved = secret_requests::save_to_file(call.state, thread_id, &item_id)
            .map_err(|failed| Failure::failed(failed.message()))?;
        let mut result = json!({ "status": status });
        for name in ["file", "files"] {
            if !saved[name].is_null() {
                result[name] = saved[name].clone();
            }
        }
        return Ok(result);
    }
    let secret_ref = secret_requests::saved_ref(call.state, thread_id, &item_id).ok_or_else(|| {
        Failure::failed(
            "The user saved the secret, but it could not be read. Ask again with a new clientRequestId.",
        )
    })?;
    Ok(json!({ "status": status, "secretRef": secret_ref }))
}
