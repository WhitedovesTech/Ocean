//! `/api/device-hub/*`, as `DeviceHubProxy.ts`: the loopback hub can run shell
//! commands, so only the listed paths reach it, after this server has checked
//! who asks.

use std::{collections::HashMap, sync::Arc, sync::LazyLock};

use axum::{
    body::Body,
    extract::{
        FromRequestParts, Request, State,
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{SinkExt, StreamExt};
use regex::RegexSet;
use serde_json::{Value, json};
use tokio_tungstenite::{connect_async, tungstenite};

use super::{devices, frames};
use crate::{
    auth::{self, AuthFailure},
    state::AppState,
    work, ws,
};

pub const PREFIX: &str = "/api/device-hub";

fn set(patterns: &[&str]) -> RegexSet {
    RegexSet::new(patterns).unwrap_or_else(|_| RegexSet::empty())
}

static ALLOWED: LazyLock<RegexSet> = LazyLock::new(|| {
    set(&[
        r"^/api/devices$",
        r"^/vendor/serve-sim/api$",
        r"^/vendor/serve-sim/api/screenshot$",
        r"^/vendor/serve-sim/api/event-log(/events)?$",
        r"^/vendor/serve-sim/helper/[^/]+/(stream\.mjpeg|stream\.avcc|config|health|ax|foreground)$",
        r"^/vendor/serve-sim/helper/[^/]+/panel/(1|3)/stream\.avcc$",
        r"^/vendor/serve-sim/helper/[^/]+/webrtc/(offer|close)$",
        r"^/vendor/serve-sim/appstate$",
        r"^/vendor/serve-emu/api$",
        r"^/vendor/serve-emu/api/(devices|screenshot|stream-mode|stream-settings|accessibility|fold)$",
        r"^/vendor/serve-emu/health$",
    ])
});

/// Paths that take methods besides GET.
static MUTABLE: LazyLock<RegexSet> = LazyLock::new(|| {
    set(&[
        r"^/vendor/serve-sim/api/screenshot$",
        // Opening and closing a view of the stream, so read access.
        r"^/vendor/serve-sim/helper/[^/]+/webrtc/(offer|close)$",
        r"^/vendor/serve-emu/webrtc/(offer|close)$",
        r"^/vendor/serve-emu/api/(screenshot|stream-mode|stream-settings)$",
        r"^/vendor/serve-emu/api/fold$",
    ])
});

static SOCKETS: LazyLock<RegexSet> = LazyLock::new(|| {
    set(&[
        r"^/api/devices/ws$",
        r"^/vendor/serve-sim/helper/ws$",
        r"^/vendor/serve-emu/ws$",
    ])
});

static CONTROLS: LazyLock<RegexSet> =
    LazyLock::new(|| set(&[r"/api/(stream-(mode|settings)|fold)$"]));

const DROPPED_REQUEST: [&str; 13] = [
    "host",
    "connection",
    "upgrade",
    "sec-websocket-key",
    "sec-websocket-version",
    "sec-websocket-extensions",
    "sec-websocket-protocol",
    "cookie",
    "authorization",
    "dpop",
    "content-length",
    "accept-encoding",
    // The client's HTTPS hop would make the hub reject the loopback origin.
    "x-forwarded-proto",
];

/// A cookie or a site-data header from the hub would land on Ocean's origin.
const DROPPED_RESPONSE: [&str; 5] = [
    "content-encoding",
    "transfer-encoding",
    "connection",
    "set-cookie",
    "clear-site-data",
];

fn text(status: StatusCode, body: &'static str) -> Response {
    (status, body).into_response()
}

/// Where the helper says a request goes.
struct Target {
    url: String,
    headers: HashMap<String, String>,
    protocols: Vec<String>,
}

fn pairs(query: &str) -> Vec<(String, String)> {
    reqwest::Url::parse(&format!("http://hub/?{query}"))
        .map(|url| url.query_pairs().into_owned().collect())
        .unwrap_or_default()
}

fn encoded(pairs: &[(String, String)]) -> String {
    let Ok(mut url) = reqwest::Url::parse("http://hub/") else {
        return String::new();
    };
    if pairs.is_empty() {
        return String::new();
    }
    url.query_pairs_mut().extend_pairs(pairs);
    url.query().unwrap_or_default().to_string()
}

/// Sign-in by a media ticket in the address, or by the request's own headers.
pub(crate) async fn allowed(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    method: &Method,
    path: &str,
    ticket: Option<String>,
    scope: &'static str,
) -> Result<auth::VerifiedSession, Response> {
    let (store, headers, path) = (state.auth.clone(), headers.clone(), path.to_string());
    let method = method.as_str().to_string();
    let proof = headers
        .get("dpop")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let session = work::auth(move || match ticket {
        Some(ticket) => {
            store.authenticate_media_upgrade(&headers, Some(&ticket), proof.as_deref(), &path)
        }
        None => store.authenticate_headers(&headers, &method, &path),
    })
    .await
    .ok_or_else(|| StatusCode::INTERNAL_SERVER_ERROR.into_response())?
    .map_err(auth::auth_error_response)?;
    if !session.has_permission(scope) {
        return Err(auth::auth_error_response(AuthFailure::ScopeRequired(scope)));
    }
    Ok(session)
}

pub async fn handle(State(state): State<Arc<AppState>>, request: Request) -> Response {
    let path = request.uri().path().to_string();
    let hub_path = path.strip_prefix(PREFIX).unwrap_or("").to_string();
    let hub_path = if hub_path.is_empty() {
        "/".to_string()
    } else {
        hub_path
    };
    let upgrade = request
        .headers()
        .get(header::UPGRADE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case("websocket"));
    let listed = if upgrade {
        SOCKETS.is_match(&hub_path)
    } else {
        ALLOWED.is_match(&hub_path) || MUTABLE.is_match(&hub_path)
    };
    if !listed {
        return text(StatusCode::NOT_FOUND, "Not Found");
    }
    let method = request.method().clone();
    let read_only = method == Method::GET || method == Method::HEAD;
    if !upgrade && !(if read_only { &ALLOWED } else { &MUTABLE }).is_match(&hub_path) {
        return text(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed");
    }
    let controls =
        (upgrade && hub_path != "/api/devices/ws") || (!read_only && CONTROLS.is_match(&hub_path));
    let query = pairs(request.uri().query().unwrap_or(""));
    let of = |name: &str| {
        query
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
    };
    let scope = if controls {
        "orchestration:operate"
    } else {
        "orchestration:read"
    };
    let ticket = of("wsTicket").filter(|ticket| !ticket.trim().is_empty());
    let session = match allowed(&state, request.headers(), &method, &path, ticket, scope).await {
        Ok(session) => session,
        Err(refused) => return refused,
    };
    let devices = devices(&state);
    let not_running = || text(StatusCode::SERVICE_UNAVAILABLE, "Device hub is not running");
    // A stream never starts the helper: without one there is no hub.
    if !devices.alive().await {
        return not_running();
    }
    let in_use = devices.use_now();
    // The ticket is consumed here and never reaches the hub.
    let kept: Vec<(String, String)> = query
        .iter()
        .filter(|(key, _)| key != "wsTicket" && key != "hostId")
        .cloned()
        .collect();
    let mut asked = json!({ "path": hub_path, "search": encoded(&kept) });
    if let Some(host) = of("hostId") {
        asked["hostId"] = json!(host);
    }
    let screenshot = matches!(
        hub_path.as_str(),
        "/vendor/serve-sim/api/screenshot" | "/vendor/serve-emu/api/screenshot"
    );
    let found = match devices.call("worker.hub", &asked, &[]).await {
        Ok(exit) => exit["value"].clone(),
        Err(_) => return not_running(),
    };
    match found["status"].as_str() {
        Some("ready") => {}
        Some("not-found") => return text(StatusCode::NOT_FOUND, "Not Found"),
        _ => return not_running(),
    }
    if screenshot && let Some(device) = of("device") {
        let asked = json!({ "hostId": found["hostId"], "deviceId": device });
        let png = devices
            .call("worker.screenshot", &asked, &[])
            .await
            .ok()
            .and_then(|exit| STANDARD.decode(exit["value"]["png"].as_str()?).ok());
        return match png {
            Some(png) => (
                [
                    (header::CONTENT_TYPE, "image/png"),
                    (header::CACHE_CONTROL, "no-store, no-transform"),
                ],
                png,
            )
                .into_response(),
            None => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        };
    }
    let target = Target {
        url: found["url"].as_str().unwrap_or_default().to_string(),
        headers: serde_json::from_value(found["headers"].clone()).unwrap_or_default(),
        protocols: serde_json::from_value(found["protocols"].clone()).unwrap_or_default(),
    };
    // Ends the stream when the session does.
    let Some((auth_changes, db_changes)) =
        ws::subscribe_session_changes(&state.auth, &state.db_watch, &session.session_id)
    else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let ended = ws::monitor_session(state.clone(), session, auth_changes, db_changes);
    if upgrade {
        let (mut parts, _) = request.into_parts();
        let socket = match WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
            Ok(socket) => socket,
            Err(refused) => return refused.into_response(),
        };
        return socket.on_upgrade(move |socket| async move {
            let _use = in_use;
            let mut headers: Vec<(&str, String)> = target
                .headers
                .iter()
                .map(|(name, value)| (name.as_str(), value.clone()))
                .collect();
            let url = target.url.replacen("http", "ws", 1);
            if !target.protocols.is_empty() {
                headers.push(("sec-websocket-protocol", target.protocols.join(", ")));
            }
            tokio::select! {
                () = pump(socket, &url, &headers) => {}
                () = ended => {}
            }
        });
    }
    forward(request, target, in_use, ended).await
}

fn upstream_origin(url: &str) -> Option<String> {
    let url = reqwest::Url::parse(url).ok()?;
    Some(url.origin().ascii_serialization())
}

fn forwarded(headers: &HeaderMap, target: &Target) -> HeaderMap {
    let mut kept = HeaderMap::new();
    for (name, value) in headers {
        if !DROPPED_REQUEST.contains(&name.as_str()) && name.as_str() != crate::peer::PEER {
            kept.append(name.clone(), value.clone());
        }
    }
    // serve-emu refuses changes whose Origin differs from the request's.
    if kept.contains_key(header::ORIGIN)
        && let Some(origin) =
            upstream_origin(&target.url).and_then(|origin| HeaderValue::from_str(&origin).ok())
    {
        kept.insert(header::ORIGIN, origin);
    }
    for (name, value) in &target.headers {
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            kept.insert(name, value);
        }
    }
    kept
}

async fn forward(
    request: Request,
    target: Target,
    in_use: super::Use,
    ended: impl Future<Output = ()> + Send + 'static,
) -> Response {
    static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
        reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(std::time::Duration::from_secs(10))
            .build()
            .unwrap_or_default()
    });
    let method = request.method().clone();
    let headers = forwarded(request.headers(), &target);
    let mut upstream = CLIENT.request(method.clone(), &target.url).headers(headers);
    if method != Method::GET && method != Method::HEAD {
        upstream = upstream.body(reqwest::Body::wrap_stream(
            request.into_body().into_data_stream(),
        ));
    }
    let Ok(Ok(response)) =
        tokio::time::timeout(std::time::Duration::from_secs(30), upstream.send()).await
    else {
        return StatusCode::BAD_GATEWAY.into_response();
    };
    let status = response.status();
    let mut headers = HeaderMap::new();
    for (name, value) in response.headers() {
        if !DROPPED_RESPONSE.contains(&name.as_str()) {
            headers.append(name.clone(), value.clone());
        }
    }
    // Long streams must not be buffered, and nothing here renders as a page.
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, no-transform"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; sandbox"),
    );
    let still = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|kind| kind.starts_with("multipart/x-mixed-replace"));
    if still {
        headers.remove(header::CONTENT_LENGTH);
    }
    let stream = Box::pin(response.bytes_stream());
    let body = if still {
        Box::pin(frames::repeat_still_frame(stream))
            as std::pin::Pin<Box<dyn futures_util::Stream<Item = _> + Send>>
    } else {
        stream
    };
    let body = body.take_until(ended).inspect(move |_| {
        // Held by the stream, so the helper is in use while it is watched.
        let _ = &in_use;
    });
    (status, headers, Body::from_stream(body)).into_response()
}

/// Passes a socket on to `url`, both ways, until either end closes it.
pub(crate) async fn pump(client: WebSocket, url: &str, headers: &[(&str, String)]) {
    let Some(request) = socket_request(url, headers) else {
        return;
    };
    let Ok(Ok((hub, _))) =
        tokio::time::timeout(std::time::Duration::from_secs(10), connect_async(request)).await
    else {
        return;
    };
    let (mut to_hub, mut from_hub) = hub.split();
    let (mut to_client, mut from_client) = client.split();
    let downward = async {
        while let Some(Ok(message)) = from_hub.next().await {
            let message = match message {
                tungstenite::Message::Text(text) => Message::text(text.as_str()),
                tungstenite::Message::Binary(bytes) => Message::Binary(bytes),
                tungstenite::Message::Close(frame) => {
                    let frame = frame.map(|frame| CloseFrame {
                        code: frame.code.into(),
                        reason: frame.reason.as_str().into(),
                    });
                    let _ = to_client.send(Message::Close(frame)).await;
                    break;
                }
                _ => continue,
            };
            if to_client.send(message).await.is_err() {
                break;
            }
        }
    };
    let upward = async {
        while let Some(Ok(message)) = from_client.next().await {
            let message = match message {
                Message::Text(text) => tungstenite::Message::text(text.as_str()),
                Message::Binary(bytes) => tungstenite::Message::Binary(bytes),
                Message::Close(_) => break,
                _ => continue,
            };
            if to_hub.send(message).await.is_err() {
                break;
            }
        }
        let _ = to_hub.close().await;
    };
    tokio::select! {
        () = downward => {}
        () = upward => {}
    }
}

fn socket_request(
    url: &str,
    headers: &[(&str, String)],
) -> Option<tungstenite::handshake::client::Request> {
    use tungstenite::client::IntoClientRequest;
    let mut request = url.into_client_request().ok()?;
    for (name, value) in headers {
        request.headers_mut().insert(
            tungstenite::http::HeaderName::from_bytes(name.as_bytes()).ok()?,
            value.parse().ok()?,
        );
    }
    Some(request)
}

/// Whether a helper's reply reports success.
pub fn succeeded(exit: &Value) -> bool {
    exit["_tag"] == "Success"
}
