//! `/api/preview/tunnel`, as `PreviewTunnel.ts`: carries a remote desktop's
//! preview traffic to this machine's loopback ports, one TCP connection per
//! socket. Raw bytes, so pages keep their own origin, sockets and TLS.

use std::{
    sync::{Arc, OnceLock},
    time::Duration,
};

use axum::{
    Router,
    extract::{
        FromRequestParts, Request, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderName, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use futures_util::{SinkExt, StreamExt};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::broadcast::error::RecvError,
};

use crate::{device, settings::SettingsStore, state::AppState, ws};

const ROUTE: &str = "/api/preview/tunnel";
/// Marks a refusal about the port itself, so a client can tell "nothing listens
/// there" from a proxy answering for an environment that is down.
const PORT_REFUSED: HeaderName = HeaderName::from_static("x-ocean-tunnel-port-refused");
/// Marks a refusal because the tunnel is switched off here.
const DISABLED: HeaderName = HeaderName::from_static("x-ocean-tunnel-disabled");
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const CHUNK: usize = 64 * 1024;

static SERVED_PORT: OnceLock<u16> = OnceLock::new();

/// The port this server listens on, which the tunnel never reaches.
pub fn served_on(port: u16) {
    let _ = SERVED_PORT.set(port);
}

pub fn routes() -> Router<Arc<AppState>> {
    Router::new().route(ROUTE, get(handle))
}

fn text(status: StatusCode, body: String) -> Response {
    (status, [(header::CONTENT_TYPE, "text/plain")], body).into_response()
}

fn refused(status: StatusCode, marker: HeaderName, body: String) -> Response {
    let mut response = text(status, body);
    response
        .headers_mut()
        .insert(marker, header::HeaderValue::from_static("1"));
    response
}

/// A managed policy could also forbid it, but this server does not start where
/// one is set.
fn enabled(settings: &SettingsStore) -> bool {
    settings.snapshot().settings["enablePreviewTunnel"] != false
}

/// Loopback only, IPv4 first.
async fn dial(port: u16) -> Option<TcpStream> {
    for host in ["127.0.0.1", "::1"] {
        if let Ok(Ok(stream)) =
            tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((host, port))).await
        {
            return Some(stream);
        }
    }
    None
}

async fn handle(State(state): State<Arc<AppState>>, request: Request) -> Response {
    let upgrade = request
        .headers()
        .get(header::UPGRADE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case("websocket"));
    let pairs: Vec<(String, String)> = reqwest::Url::parse(&format!(
        "http://tunnel/?{}",
        request.uri().query().unwrap_or_default()
    ))
    .map(|url| url.query_pairs().into_owned().collect())
    .unwrap_or_default();
    let of = |name: &str| {
        pairs
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
    };
    let port = of("port")
        .and_then(|port| port.trim().parse::<u16>().ok())
        .filter(|port| *port > 0);
    let Some(port) = port.filter(|_| upgrade) else {
        return text(StatusCode::BAD_REQUEST, "Bad Request".to_string());
    };
    let ticket = of("wsTicket").filter(|ticket| !ticket.trim().is_empty());
    let method = request.method().clone();
    let session = match device::allowed(
        &state,
        request.headers(),
        &method,
        ROUTE,
        ticket,
        "terminal:operate",
    )
    .await
    {
        Ok(session) => session,
        Err(refused) => return refused,
    };
    // Watched before the setting is read, so a switch-off while dialling counts.
    let mut changes = state.settings.subscribe_changes();
    if !enabled(&state.settings) {
        return refused(
            StatusCode::FORBIDDEN,
            DISABLED,
            "The preview tunnel is turned off on this Ocean server.".to_string(),
        );
    }
    // Tunnelling to this server would hand the page an unauthenticated loopback
    // client.
    if SERVED_PORT.get() == Some(&port) {
        return refused(
            StatusCode::FORBIDDEN,
            PORT_REFUSED,
            format!("Port {port} is this Ocean server's own port."),
        );
    }
    // Dialled before the upgrade so a dead port fails the handshake. Not 502,
    // which a proxy in front of the environment replaces with its own page.
    let Some(upstream) = dial(port).await else {
        return refused(
            StatusCode::NOT_FOUND,
            PORT_REFUSED,
            format!("Nothing accepted a connection on loopback port {port}."),
        );
    };
    // A tunnel is raw TCP into the host, so it closes with its session like the
    // app's socket, and when the tunnel is switched off.
    let Some((auth_changes, db_changes)) =
        ws::subscribe_session_changes(&state.auth, &state.db_watch, &session.session_id)
    else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let ended = ws::monitor_session(state.clone(), session, auth_changes, db_changes);
    let settings = state.settings.clone();
    let turned_off = async move {
        while matches!(changes.recv().await, Ok(_) | Err(RecvError::Lagged(_))) {
            if !enabled(&settings) {
                return;
            }
        }
        std::future::pending::<()>().await;
    };
    let (mut parts, _) = request.into_parts();
    let socket = match WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
        Ok(socket) => socket,
        Err(refused) => return refused.into_response(),
    };
    socket.on_upgrade(move |socket| async move {
        tokio::select! {
            () = pump(socket, upstream) => {}
            () = ended => {}
            () = turned_off => {}
        }
    })
}

/// Each side is read only as fast as the other takes it.
async fn pump(client: WebSocket, upstream: TcpStream) {
    let (mut from_port, mut to_port) = upstream.into_split();
    let (mut to_client, mut from_client) = client.split();
    let downward = async {
        let mut chunk = vec![0; CHUNK];
        while let Ok(read @ 1..) = from_port.read(&mut chunk).await {
            let message = Message::Binary(chunk[..read].to_vec().into());
            if to_client.send(message).await.is_err() {
                break;
            }
        }
        let _ = to_client.close().await;
    };
    let upward = async {
        while let Some(Ok(message)) = from_client.next().await {
            let bytes = match &message {
                Message::Binary(bytes) => bytes.as_ref(),
                Message::Text(text) => text.as_bytes(),
                Message::Close(_) => break,
                _ => continue,
            };
            if to_port.write_all(bytes).await.is_err() {
                break;
            }
        }
    };
    tokio::select! {
        () = downward => {}
        () = upward => {}
    }
}
