//! The `scheduledTasks.*` requests and the webhook URL.

use std::sync::Arc;

use axum::{
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, Method, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use futures_util::StreamExt as _;
use serde_json::{Value, json};

use super::{Delivered, Incoming, host::tasks, input, template::Request};
use crate::{secret_store, state::AppState};

/// The relay enforces the same cap.
const BODY_BYTES: usize = 1024 * 1024;
/// How much of a larger body is read before the connection is given up.
const DRAINED_BYTES: usize = 16 * BODY_BYTES;

pub(crate) fn is_method(tag: &str) -> bool {
    matches!(
        tag,
        "scheduledTasks.upsert"
            | "scheduledTasks.setEnabled"
            | "scheduledTasks.delete"
            | "scheduledTasks.runNow"
            | "scheduledTasks.rotateWebhookToken"
            | "scheduledTasks.listWebhookDeliveries"
            | "scheduledTasks.getWebhookDelivery"
    )
}

/// Whether the payload passes the contract's schema.
pub(crate) fn accepts(tag: &str, payload: &Value) -> bool {
    let named = |key: &str| input::text(&payload[key]).is_some();
    let flag = |key: &str| payload.get(key).is_none_or(Value::is_boolean);
    match tag {
        "scheduledTasks.upsert" => input::upsert(payload).is_some(),
        "scheduledTasks.setEnabled" => named("id") && payload["enabled"].is_boolean(),
        "scheduledTasks.listWebhookDeliveries" => named("id") && flag("acceptAnyOutcome"),
        "scheduledTasks.getWebhookDelivery" => {
            named("id") && named("deliveryId") && flag("acceptAnyOutcome")
        }
        _ => named("id"),
    }
}

pub(crate) fn answer(state: &AppState, tag: &str, payload: &Value) -> Result<Value, Value> {
    let Some(tasks) = tasks(state) else {
        return Err(json!({
            "_tag": "ScheduledTaskError",
            "message": "Ocean cannot run scheduled tasks on this database.",
        }));
    };
    match tag {
        "scheduledTasks.upsert" => tasks.upsert(payload),
        "scheduledTasks.setEnabled" => tasks.set_enabled(payload),
        "scheduledTasks.delete" => tasks.delete(payload),
        "scheduledTasks.runNow" => tasks.run_now(payload),
        "scheduledTasks.rotateWebhookToken" => tasks.rotate_webhook_token(payload),
        "scheduledTasks.listWebhookDeliveries" => tasks.list_webhook_deliveries(payload),
        _ => tasks.get_webhook_delivery(payload),
    }
    .map_err(|error| error.value())
}

fn reply(status: StatusCode, body: &Value, outcome: &str) -> Response {
    (
        status,
        [
            (
                header::CONTENT_TYPE.as_str(),
                "application/json".to_string(),
            ),
            ("x-ocean-hook-outcome", outcome.to_string()),
        ],
        body.to_string(),
    )
        .into_response()
}

/// The request's headers as Node holds them: lower-case names in the order
/// first sent, repeats joined, and no cookies.
fn headers_of(headers: &HeaderMap) -> Vec<(String, String)> {
    let mut read: Vec<(String, String)> = Vec::new();
    for (name, value) in headers {
        let name = name.as_str();
        if matches!(name, "cookie" | "set-cookie" | crate::peer::PEER) {
            continue;
        }
        // Node reads header bytes one to a character.
        let value: String = value.as_bytes().iter().map(|b| char::from(*b)).collect();
        match read.iter_mut().find(|(found, _)| found == name) {
            Some((_, joined)) => {
                let single = matches!(
                    name,
                    "age"
                        | "authorization"
                        | "content-length"
                        | "content-type"
                        | "etag"
                        | "expires"
                        | "from"
                        | "host"
                        | "if-modified-since"
                        | "if-unmodified-since"
                        | "last-modified"
                        | "location"
                        | "max-forwards"
                        | "proxy-authorization"
                        | "referer"
                        | "retry-after"
                        | "server"
                        | "user-agent"
                );
                if !single {
                    joined.push_str(", ");
                    joined.push_str(&value);
                }
            }
            None => read.push((name.to_string(), value)),
        }
    }
    read
}

/// The body, when it is within the cap, and whether all of it was read. A
/// larger one is read and dropped, as Node does, so the sender gets the answer
/// instead of a reset connection.
async fn read_body(body: Body) -> (Option<Vec<u8>>, bool) {
    let mut chunks = body.into_data_stream();
    let mut kept = Vec::new();
    let mut length = 0_usize;
    while let Some(chunk) = chunks.next().await {
        let Ok(chunk) = chunk else {
            return (None, false);
        };
        length = length.saturating_add(chunk.len());
        if length <= BODY_BYTES {
            kept.extend_from_slice(&chunk);
        } else if length > DRAINED_BYTES {
            return (None, false);
        }
    }
    ((length <= BODY_BYTES).then_some(kept), true)
}

/// A request to a task's webhook URL.
pub(crate) async fn webhook_handler(
    State(state): State<Arc<AppState>>,
    Path((hook_id, token)): Path<(String, String)>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if method == Method::HEAD {
        let mut response = reply(
            StatusCode::METHOD_NOT_ALLOWED,
            &json!({ "error": "method_not_allowed" }),
            "method_not_allowed",
        );
        response.headers_mut().insert(
            header::ALLOW,
            header::HeaderValue::from_static("GET, POST, PUT, PATCH"),
        );
        return response;
    }
    if ![Method::GET, Method::POST, Method::PUT, Method::PATCH].contains(&method) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let announced = headers.get(header::CONTENT_LENGTH).map(|value| {
        value
            .to_str()
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
    });
    let announced_too_large =
        announced.is_some_and(|length| length.is_none_or(|length| length > BODY_BYTES));
    let (body, read) = read_body(body).await;
    if announced_too_large || body.is_none() {
        let error = if announced_too_large {
            "body_too_large"
        } else {
            "body_too_large_or_unreadable"
        };
        let mut response = reply(
            StatusCode::PAYLOAD_TOO_LARGE,
            &json!({ "error": error }),
            "body_too_large",
        );
        // What was not read would be taken for the next request.
        if !read {
            response.headers_mut().insert(
                header::CONNECTION,
                header::HeaderValue::from_static("close"),
            );
        }
        return response;
    }
    let body = body.unwrap_or_default();
    let headers = headers_of(&headers);
    let has = |name: &str| headers.iter().any(|(found, _)| found == name);
    // Only Ocean Connect can vouch for a relayed delivery, which this server
    // has not. A linked environment holds it to deliver again, so its id and
    // time are not lost.
    if has("x-ocean-relay-delivery")
        && has("x-ocean-relay-delivery-id")
        && has("x-ocean-relay-received-at")
        && ["cloud-relay-issuer", "cloud-relay-url"]
            .iter()
            .any(|name| !matches!(secret_store::get(&state, name), Ok(None)))
    {
        let mut response = reply(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({ "error": "relay_proof_unavailable" }),
            "unavailable",
        );
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, header::HeaderValue::from_static("30"));
        return response;
    }
    let not_found = || {
        reply(
            StatusCode::NOT_FOUND,
            &json!({ "error": "hook_not_found" }),
            "not_found",
        )
    };
    let Some(tasks) = tasks(&state).cloned() else {
        return not_found();
    };
    let text = String::from_utf8_lossy(&body);
    let incoming = Incoming {
        hook_id,
        token,
        request: Request {
            method: method.to_string(),
            path: String::new(),
            query: uri.query().unwrap_or_default().to_string(),
            headers,
            body_text: text.strip_prefix('\u{feff}').unwrap_or(&text).to_string(),
        },
        body,
        relay_delivery_id: None,
        received_at: None,
    };
    let triggering = tasks.clone();
    let triggered = tokio::task::spawn_blocking(move || triggering.trigger_webhook(incoming)).await;
    let failed = || {
        reply(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({ "error": "internal_error" }),
            "error",
        )
    };
    let Ok(Ok((delivered, job))) = triggered else {
        return failed();
    };
    if let Some(job) = job {
        tokio::task::spawn_blocking(move || tasks.run_job(job));
    }
    match delivered {
        Delivered::Accepted {
            delivery_id,
            outcome,
        } => reply(
            StatusCode::ACCEPTED,
            &json!({ "deliveryId": delivery_id }),
            outcome,
        ),
        Delivered::NotFound => not_found(),
        Delivered::RejectedSignature => reply(
            StatusCode::UNAUTHORIZED,
            &json!({ "error": "invalid_signature" }),
            "rejected_signature",
        ),
        Delivered::Disabled => reply(
            StatusCode::CONFLICT,
            &json!({ "error": "hook_disabled" }),
            "disabled",
        ),
        Delivered::RateLimited(outcome) => reply(
            StatusCode::TOO_MANY_REQUESTS,
            &json!({ "error": outcome }),
            outcome,
        ),
        Delivered::Expired => reply(
            StatusCode::GONE,
            &json!({ "error": "delivery_too_old" }),
            "expired",
        ),
    }
}
