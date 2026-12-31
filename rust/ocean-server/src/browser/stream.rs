//! `/api/preview-stream/*`: the screencast socket, downloads and uploads of the
//! browser helper's tabs. This server checks who asks and watches the session;
//! the helper serves Node's own route on a loopback port only it and this
//! server know the secret of.

use std::{sync::Arc, sync::LazyLock};

use axum::{
    Router,
    body::Body,
    extract::{FromRequestParts, Request, State, ws::WebSocketUpgrade},
    http::{HeaderMap, HeaderName, Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::any,
};
use futures_util::StreamExt;
use serde_json::{Value, json};

use crate::{device, state::AppState, ws};

const PREFIX: &str = "/api/preview-stream";
const SECRET_HEADER: &str = "x-ocean-helper-secret";
const SCOPES_HEADER: &str = "x-ocean-helper-scopes";
const OPERATE: &str = "preview:operate";

pub fn routes() -> Router<Arc<AppState>> {
    Router::new().route("/api/preview-stream/{*path}", any(handle))
}

/// A plain answer with the content type Node's carries.
fn text(status: StatusCode, body: &'static str) -> Response {
    (status, [(header::CONTENT_TYPE, "text/plain")], body).into_response()
}

async fn handle(State(state): State<Arc<AppState>>, request: Request) -> Response {
    let path = request.uri().path().to_string();
    let route = path.strip_prefix(PREFIX).unwrap_or_default().to_string();
    let method = request.method().clone();
    let upgrade = request
        .headers()
        .get(header::UPGRADE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case("websocket"));
    // Node's router takes every GET below the prefix, and the upload's POST.
    let scope = match (&method, route.as_str()) {
        (&Method::GET, "/download") => "orchestration:read",
        (&Method::POST, "/upload") => OPERATE,
        (&Method::GET, "/upload") => {
            return text(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed");
        }
        (&Method::GET, "/ws") if upgrade => "orchestration:read",
        (&Method::GET, _) => return text(StatusCode::NOT_FOUND, "Not Found"),
        (&Method::POST, "/download") => "orchestration:read",
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    let query = request.uri().query().unwrap_or_default().to_string();
    let pairs: Vec<(String, String)> = reqwest::Url::parse(&format!("http://helper/?{query}"))
        .map(|url| url.query_pairs().into_owned().collect())
        .unwrap_or_default();
    let of = |name: &str| {
        pairs
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
    };
    let ticket = of("wsTicket").filter(|ticket| !ticket.trim().is_empty());
    let session =
        match device::allowed(&state, request.headers(), &method, &path, ticket, scope).await {
            Ok(session) => session,
            Err(refused) => {
                // Read away what is being uploaded, or closing the connection
                // under it loses the answer.
                let mut body = request.into_body().into_data_stream();
                while let Some(Ok(_)) = body.next().await {}
                return refused;
            }
        };
    if route == "/ws"
        && ["threadId", "tabId"]
            .iter()
            .any(|name| of(name).is_none_or(|value| value.is_empty()))
    {
        return text(StatusCode::NOT_FOUND, "Not Found");
    }
    let found = match super::call("worker.stream", &json!(null)).await {
        Ok(exit) => exit["value"].clone(),
        Err(reason) => return text(StatusCode::SERVICE_UNAVAILABLE, reason),
    };
    let scopes: Vec<&str> = ["orchestration:read", OPERATE]
        .into_iter()
        .filter(|scope| session.has_permission(scope))
        .collect();
    let Some(target) = Target::new(&found, &scopes, &path, &pairs) else {
        return text(StatusCode::SERVICE_UNAVAILABLE, super::NOT_STARTED);
    };
    if upgrade && route == "/ws" {
        let Some((auth_changes, db_changes)) =
            ws::subscribe_session_changes(&state.auth, &state.db_watch, &session.session_id)
        else {
            return StatusCode::UNAUTHORIZED.into_response();
        };
        let ended = ws::monitor_session(state.clone(), session, auth_changes, db_changes);
        let (mut parts, _) = request.into_parts();
        let socket = match WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
            Ok(socket) => socket,
            Err(refused) => return refused.into_response(),
        };
        return socket.on_upgrade(move |socket| async move {
            let url = target.url.replacen("http", "ws", 1);
            tokio::select! {
                () = device::pump(socket, &url, &target.headers) => {}
                () = ended => {}
            }
        });
    }
    forward(request, target).await
}

/// The helper's address for one request, with what proves it came from here.
struct Target {
    url: String,
    headers: Vec<(&'static str, String)>,
}

impl Target {
    fn new(found: &Value, scopes: &[&str], path: &str, pairs: &[(String, String)]) -> Option<Self> {
        let port = found["port"].as_u64()?;
        let secret = found["secret"].as_str()?.to_string();
        let mut url = reqwest::Url::parse(&format!("http://127.0.0.1:{port}{path}")).ok()?;
        // The ticket is used up here and never reaches the helper.
        let kept: Vec<&(String, String)> =
            pairs.iter().filter(|(key, _)| key != "wsTicket").collect();
        if !kept.is_empty() {
            url.query_pairs_mut().extend_pairs(kept);
        }
        Some(Self {
            url: url.into(),
            headers: vec![(SECRET_HEADER, secret), (SCOPES_HEADER, scopes.join(" "))],
        })
    }
}

async fn forward(request: Request, target: Target) -> Response {
    // Without these settings the request must not go out at all.
    static CLIENT: LazyLock<Option<reqwest::Client>> = LazyLock::new(|| {
        reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(std::time::Duration::from_secs(10))
            .build()
            .ok()
    });
    let Some(client) = CLIENT.as_ref() else {
        return StatusCode::BAD_GATEWAY.into_response();
    };
    let method = request.method().clone();
    let mut headers = HeaderMap::new();
    for (name, value) in request.headers() {
        if !matches!(
            name.as_str(),
            "host"
                | "connection"
                | "cookie"
                | "authorization"
                | "dpop"
                | "content-length"
                | crate::peer::PEER
        ) {
            headers.append(name.clone(), value.clone());
        }
    }
    let mut upstream = client.request(method.clone(), &target.url).headers(headers);
    for (name, value) in &target.headers {
        upstream = upstream.header(HeaderName::from_static(name), value);
    }
    if method == Method::POST {
        upstream = upstream.body(reqwest::Body::wrap_stream(
            request.into_body().into_data_stream(),
        ));
    }
    let Ok(response) = upstream.send().await else {
        return StatusCode::BAD_GATEWAY.into_response();
    };
    let status = response.status();
    let mut headers = HeaderMap::new();
    for (name, value) in response.headers() {
        if !matches!(name.as_str(), "transfer-encoding" | "connection" | "date") {
            headers.append(name.clone(), value.clone());
        }
    }
    let body = response.bytes_stream().boxed();
    (status, headers, Body::from_stream(body)).into_response()
}
