//! Guest links as far as they can go without Ocean Connect, which this server
//! does not run: a link needs its tunnel, so none can be made and none opens.
//! These are Node's answers for that state (`guest/GuestShareService.ts`,
//! `guest/http.ts`). Sharing itself is not ported.

use std::sync::Arc;

use axum::{
    Router,
    body::{Body, to_bytes},
    extract::RawQuery,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::{Value, json};

use crate::state::AppState;

const MAX_JSON_BYTES: usize = 64 * 1024;
const MAX_NAME_UTF16: usize = 40;

/// `guestShare.create`. The thread is not looked at: Node refuses before that.
pub(crate) fn create(state: &AppState) -> Result<Value, Value> {
    let enabled = state.settings.snapshot().settings["guestSharingEnabled"] == true;
    let reason = if enabled {
        "connect_unavailable"
    } else {
        "disabled"
    };
    Err(json!({"_tag": "GuestShareCreateError", "reason": reason}))
}

/// `message` is one of the two below, so it needs no escaping.
fn refusal(status: StatusCode, message: &str) -> Response {
    // Written out to keep Node's key order.
    let body = format!(r#"{{"reason":"invalid","message":"{message}"}}"#);
    let headers = [
        (header::CACHE_CONTROL, "no-store"),
        (header::CONTENT_TYPE, "application/json"),
    ];
    (status, headers, body).into_response()
}

fn bad_request() -> Response {
    refusal(StatusCode::BAD_REQUEST, "The request was not valid.")
}

/// No token opens anything here.
async fn not_valid() -> Response {
    refusal(StatusCode::FORBIDDEN, "This guest link is not valid.")
}

/// A route that names what it wants before the session is looked at.
async fn named(query: Option<String>, name: &str) -> Response {
    let given = query
        .as_deref()
        .unwrap_or_default()
        .split('&')
        .map(|pair| pair.split_once('=').unwrap_or((pair, "")))
        .find(|(key, _)| *key == name)
        .is_some_and(|(_, value)| !value.is_empty());
    if given {
        not_valid().await
    } else {
        bad_request()
    }
}

/// Node's `TrimmedNonEmptyString`.
fn trimmed(value: &Value) -> Option<&str> {
    let text = value
        .as_str()?
        .trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    (!text.is_empty()).then_some(text)
}

/// A name is one plain line, so it cannot pass itself off as another.
fn plain_name(name: &str) -> bool {
    name.encode_utf16().count() <= MAX_NAME_UTF16
        && !name.chars().any(|c| {
            c.is_control()
                || matches!(
                    c,
                    '\u{2028}' | '\u{2029}' | '\u{061c}' | '\u{200e}' | '\u{200f}'
                )
                || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
}

async fn redeem(body: Body) -> Response {
    let request: Option<Value> = to_bytes(body, MAX_JSON_BYTES)
        .await
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
    let valid = request.is_some_and(|request| {
        trimmed(&request["credential"]).is_some()
            && trimmed(&request["name"]).is_some_and(plain_name)
    });
    if valid {
        not_valid().await
    } else {
        bad_request()
    }
}

pub(crate) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/guest/redeem", post(redeem))
        .route("/api/guest/session", get(not_valid))
        // The session is checked before the body is read.
        .route("/api/guest/messages", post(not_valid))
        .route("/api/guest/stream", get(not_valid))
        .route(
            "/api/guest/render",
            get(|RawQuery(query): RawQuery| async move { named(query, "item").await }),
        )
        .route(
            "/api/guest/item",
            get(|RawQuery(query): RawQuery| async move { named(query, "item").await }),
        )
        .route(
            "/api/guest/history",
            get(|RawQuery(query): RawQuery| async move { named(query, "cursor").await }),
        )
        .route(
            "/api/guest/command-output",
            get(|RawQuery(query): RawQuery| async move { named(query, "item").await }),
        )
        .route(
            "/api/guest/attachment",
            get(|RawQuery(query): RawQuery| async move { named(query, "id").await }),
        )
        .route(
            "/api/guest/media",
            get(|RawQuery(query): RawQuery| async move { named(query, "path").await }),
        )
}
