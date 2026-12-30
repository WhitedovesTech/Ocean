use std::{future::Future, path::Path, sync::Arc};

use axum::{
    Form, Json, Router,
    body::{Body, Bytes},
    extract::{Path as AxumPath, Query, State},
    http::{HeaderMap, Method, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures_util::StreamExt;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::collections::HashMap;

use crate::{
    asset_serve, attachment_writes,
    auth::{self, AuthFailure},
    cors, device,
    server_config::build_descriptor,
    source_rpc,
    state::AppState,
    storage::Store,
    voice, web_client, wire_names, work, ws,
};

#[derive(Deserialize)]
struct BrowserSessionBody {
    credential: String,
}

#[derive(Deserialize)]
struct TokenExchangeForm {
    grant_type: String,
    subject_token: String,
    subject_token_type: String,
    requested_token_type: String,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    client_label: Option<String>,
    #[serde(default)]
    client_device_type: Option<String>,
    #[serde(default)]
    client_os: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PairingCredentialBody {
    #[serde(default)]
    scopes: Option<Vec<String>>,
    #[serde(default)]
    label: Option<String>,
    /// Not in the contract; Node drops it, so a client cannot choose a lifetime.
    #[serde(default, rename = "ttlSeconds")]
    _ttl_seconds: serde::de::IgnoredAny,
    #[serde(default)]
    bind_to_session_key: Option<bool>,
}

#[derive(Deserialize)]
struct RevokePairingLinkBody {
    id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RevokeClientBody {
    session_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApproveConnectDeviceBody {
    pairing_link_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RevokeConnectDeviceBody {
    proof_key_thumbprint: String,
}

pub fn build_router(state: Arc<AppState>, web_dir: &Path) -> Router {
    crate::git_remote::serve(&state);
    let client = Router::new()
        .fallback(web_client::serve)
        .with_state(Arc::new(web_client::WebClient::open(web_dir)));
    with_cors(routes(&state).fallback_service(client), state)
}

/// The routes alone, for a server with no web client to serve.
pub fn build_router_without_client(state: Arc<AppState>) -> Router {
    with_cors(routes(&state), state)
}

fn with_cors(router: Router<Arc<AppState>>, state: Arc<AppState>) -> Router {
    router
        .layer(axum::middleware::from_fn_with_state(
            cors::Cors::from_env(),
            cors::apply,
        ))
        .layer(axum::middleware::from_fn(crate::peer::stamp))
        .with_state(state)
}

fn routes(state: &Arc<AppState>) -> Router<Arc<AppState>> {
    Router::new()
        .route(wire_names::DISCOVERY_PATH, get(discovery_handler))
        .route("/api/auth/session", get(auth_session_handler))
        .route("/api/auth/browser-session", post(browser_session_handler))
        .route("/oauth/token", post(oauth_token_handler))
        .route("/api/auth/websocket-ticket", post(ws_ticket_handler))
        .route(
            "/api/auth/websocket-ticket/{use}",
            post(ws_ticket_for_handler),
        )
        .route("/api/auth/pairing-token", post(pairing_credential_handler))
        .route(
            "/api/auth/pairing-links/revoke",
            post(revoke_pairing_link_handler),
        )
        .route("/api/auth/clients/revoke", post(revoke_client_handler))
        .route(
            "/api/auth/clients/revoke-others",
            post(revoke_other_clients_handler),
        )
        .route(
            "/api/auth/connect-devices/approve",
            post(approve_connect_device_handler),
        )
        .route(
            "/api/auth/connect-devices/revoke",
            post(revoke_connect_device_handler),
        )
        .route("/api/assets/{*asset}", get(asset_serve_handler))
        .route(
            "/api/hooks/{hook_id}/{token}",
            axum::routing::any(crate::scheduled::rpc::webhook_handler),
        )
        .route(
            "/api/attachments/upload/{token}",
            post(attachment_upload_handler),
        )
        .route("/api/pull-requests/diff", post(pull_request_diff_handler))
        .route("/api/orchestration/shell", get(shell_snapshot_handler))
        .route(
            "/api/orchestration/threads/{thread_id}/history",
            get(thread_history_page_handler),
        )
        .route("/api/observability/v1/traces", post(traces_noop_handler))
        .route("/ws", get(ws::ws_handler))
        .merge(voice::routes(state))
        .merge(crate::guest::routes())
        .merge(device::routes())
        .merge(crate::browser::routes())
        .merge(crate::preview_tunnel::routes())
        .merge(crate::mcp::routes())
}

/// Database, key and proof work run on a blocking worker.
async fn blocking(job: impl Future<Output = Option<Response>>) -> Response {
    job.await
        .unwrap_or_else(|| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn discovery_handler(State(state): State<Arc<AppState>>) -> Json<Value> {
    Json(build_descriptor(
        &state.auth.environment_id(),
        &state.label,
        state.database_migration,
        &state.settings,
    ))
}

async fn auth_session_handler(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    blocking(work::auth(move || {
        let session = state.auth.get_session_state(&headers);
        let renamed =
            state
                .auth
                .renamed_cookie(&headers, &session, auth::is_https_request(&headers));
        let mut response = Json(session).into_response();
        if let Some(cookie) = renamed {
            response.headers_mut().insert(header::SET_COOKIE, cookie);
        }
        auth::no_store_headers(&mut response);
        response
    }))
    .await
}

async fn browser_session_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(payload): Json<BrowserSessionBody>,
) -> Response {
    blocking(work::auth(move || {
        let is_https = auth::is_https_request(&headers);
        match state
            .auth
            .exchange_browser_session(&payload.credential, &headers, is_https)
        {
            Ok((body, cookie)) => {
                let mut response = (StatusCode::OK, Json(body)).into_response();
                response.headers_mut().insert(header::SET_COOKIE, cookie);
                auth::no_store_headers(&mut response);
                response
            }
            Err(failure) => {
                let mut response = auth::auth_error_response(failure);
                auth::no_store_headers(&mut response);
                response
            }
        }
    }))
    .await
}

async fn oauth_token_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Form(form): Form<TokenExchangeForm>,
) -> Response {
    blocking(work::auth(move || {
        let request_url = auth::build_request_url(&headers, "/oauth/token");
        let mut response = match state.auth.exchange_oauth_token(
            &auth::OAuthTokenExchangeInput {
                grant_type: &form.grant_type,
                subject_token: &form.subject_token,
                subject_token_type: &form.subject_token_type,
                requested_token_type: &form.requested_token_type,
                scope: form.scope.as_deref(),
                client_label: form.client_label.as_deref(),
                client_device_type: form.client_device_type.as_deref(),
                client_os: form.client_os.as_deref(),
                request_url: &request_url,
            },
            &headers,
        ) {
            Ok(body) => (StatusCode::OK, Json(body)).into_response(),
            Err(failure) => auth::auth_error_response(failure),
        };
        auth::no_store_headers(&mut response);
        response
    }))
    .await
}

async fn ws_ticket_handler(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    blocking(work::auth(move || {
        issue_ws_ticket_response(&state, &headers, "/api/auth/websocket-ticket", None)
    }))
    .await
}

async fn ws_ticket_for_handler(
    State(state): State<Arc<AppState>>,
    AxumPath(audience): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    blocking(work::auth(move || {
        let path = format!("/api/auth/websocket-ticket/{audience}");
        if !matches!(audience.as_str(), "rpc" | "media") {
            let failure = match state.auth.authenticate_headers(&headers, "POST", &path) {
                Ok(_) => AuthFailure::InvalidRequest("invalid_ticket_use"),
                Err(failure) => failure,
            };
            return auth::auth_error_response(failure);
        }
        issue_ws_ticket_response(&state, &headers, &path, Some(&audience))
    }))
    .await
}

fn issue_ws_ticket_response(
    state: &AppState,
    headers: &HeaderMap,
    path: &str,
    audience: Option<&str>,
) -> Response {
    let session = match state.auth.authenticate_headers(headers, "POST", path) {
        Ok(session) => session,
        Err(failure) => return auth::auth_error_response(failure),
    };
    match state.auth.issue_ws_ticket(&session, audience) {
        Ok(body) => {
            let mut response = (StatusCode::OK, Json(body)).into_response();
            auth::no_store_headers(&mut response);
            response
        }
        Err(failure) => auth::auth_error_response(failure),
    }
}

pub(crate) const API_MAX_BODY_BYTES: usize = 1024 * 1024;

pub(crate) enum BodyReadError {
    TooLarge,
    Failed,
}

pub(crate) fn announced_length(headers: &HeaderMap) -> Option<usize> {
    headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<usize>().ok())
}

pub(crate) async fn read_bounded(
    headers: &HeaderMap,
    body: Body,
    limit: usize,
) -> Result<Bytes, BodyReadError> {
    if announced_length(headers).is_some_and(|length| length > limit) {
        return Err(BodyReadError::TooLarge);
    }
    let mut out = Vec::new();
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| BodyReadError::Failed)?;
        if chunk.len() > limit.saturating_sub(out.len()) {
            return Err(BodyReadError::TooLarge);
        }
        out.extend_from_slice(&chunk);
    }
    Ok(Bytes::from(out))
}

fn is_json_content_type(headers: &HeaderMap) -> bool {
    let Some(value) = headers.get(header::CONTENT_TYPE) else {
        return false;
    };
    let Ok(value) = value.to_str() else {
        return false;
    };
    let mime = value
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    mime == "application/json" || (mime.starts_with("application/") && mime.ends_with("+json"))
}

async fn read_json<T: DeserializeOwned>(headers: &HeaderMap, body: Body) -> Result<T, Response> {
    if !is_json_content_type(headers) {
        return Err((
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Expected request with `Content-Type: application/json`",
        )
            .into_response());
    }
    let bytes = read_bounded(headers, body, API_MAX_BODY_BYTES)
        .await
        .map_err(|error| match error {
            BodyReadError::TooLarge => StatusCode::PAYLOAD_TOO_LARGE.into_response(),
            BodyReadError::Failed => StatusCode::BAD_REQUEST.into_response(),
        })?;
    serde_json::from_slice(&bytes).map_err(|error| {
        let status = if error.is_data() {
            StatusCode::UNPROCESSABLE_ENTITY
        } else {
            StatusCode::BAD_REQUEST
        };
        (status, error.to_string()).into_response()
    })
}

async fn authenticate_route(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    method: &'static str,
    path: &'static str,
) -> Result<auth::VerifiedSession, Response> {
    let (store, headers) = (state.auth.clone(), headers.clone());
    work::auth(move || store.authenticate_headers(&headers, method, path))
        .await
        .ok_or_else(|| StatusCode::INTERNAL_SERVER_ERROR.into_response())?
        .map_err(auth::auth_error_response)
}

async fn pairing_credential_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let session =
        match authenticate_route(&state, &headers, "POST", "/api/auth/pairing-token").await {
            Ok(session) => session,
            Err(response) => return response,
        };
    let payload: PairingCredentialBody = match read_json(&headers, body).await {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    blocking(work::auth(move || {
        let thumbprint = if payload.bind_to_session_key == Some(true) {
            match session.proof_key_thumbprint.as_deref() {
                Some(jkt) => Some(jkt),
                None => {
                    return auth::auth_error_response(AuthFailure::InvalidRequest(
                        "session_key_required",
                    ));
                }
            }
        } else {
            None
        };
        let mut response = match state.auth.issue_pairing_credential(
            &session,
            payload.scopes.as_deref(),
            payload.label.as_deref(),
            None,
            thumbprint,
        ) {
            Ok(body) => (StatusCode::OK, Json(body)).into_response(),
            Err(failure) => auth::auth_error_response(failure),
        };
        auth::no_store_headers(&mut response);
        response
    }))
    .await
}

async fn revoke_pairing_link_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let session = match authenticate_route(
        &state,
        &headers,
        "POST",
        "/api/auth/pairing-links/revoke",
    )
    .await
    {
        Ok(session) => session,
        Err(response) => return response,
    };
    let payload: RevokePairingLinkBody = match read_json(&headers, body).await {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    blocking(work::auth(move || {
        match state.auth.revoke_pairing_link(&session, &payload.id) {
            Ok(revoked) => (StatusCode::OK, Json(json!({ "revoked": revoked }))).into_response(),
            Err(failure) => auth::auth_error_response(failure),
        }
    }))
    .await
}

async fn revoke_client_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let session =
        match authenticate_route(&state, &headers, "POST", "/api/auth/clients/revoke").await {
            Ok(session) => session,
            Err(response) => return response,
        };
    let payload: RevokeClientBody = match read_json(&headers, body).await {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    blocking(work::auth(move || {
        match state
            .auth
            .revoke_client_session(&session, &payload.session_id)
        {
            Ok(revoked) => (StatusCode::OK, Json(json!({ "revoked": revoked }))).into_response(),
            Err(failure) => auth::auth_error_response(failure),
        }
    }))
    .await
}

async fn revoke_other_clients_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    blocking(work::auth(move || {
        let session = match state.auth.authenticate_headers(
            &headers,
            "POST",
            "/api/auth/clients/revoke-others",
        ) {
            Ok(session) => session,
            Err(failure) => return auth::auth_error_response(failure),
        };
        match state.auth.revoke_other_sessions(&session) {
            Ok(revoked_count) => (
                StatusCode::OK,
                Json(json!({ "revokedCount": revoked_count })),
            )
                .into_response(),
            Err(failure) => auth::auth_error_response(failure),
        }
    }))
    .await
}

async fn approve_connect_device_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let session = match authenticate_route(
        &state,
        &headers,
        "POST",
        "/api/auth/connect-devices/approve",
    )
    .await
    {
        Ok(session) => session,
        Err(response) => return response,
    };
    let payload: ApproveConnectDeviceBody = match read_json(&headers, body).await {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    blocking(work::auth(move || {
        match state
            .auth
            .approve_connect_device(&session, &payload.pairing_link_id)
        {
            Ok(approved) => (StatusCode::OK, Json(json!({ "approved": approved }))).into_response(),
            Err(failure) => auth::auth_error_response(failure),
        }
    }))
    .await
}

async fn revoke_connect_device_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let session = match authenticate_route(
        &state,
        &headers,
        "POST",
        "/api/auth/connect-devices/revoke",
    )
    .await
    {
        Ok(session) => session,
        Err(response) => return response,
    };
    let payload: RevokeConnectDeviceBody = match read_json(&headers, body).await {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    blocking(work::auth(move || {
        match state
            .auth
            .revoke_connect_device(&session, &payload.proof_key_thumbprint)
        {
            Ok(revoked) => (StatusCode::OK, Json(json!({ "revoked": revoked }))).into_response(),
            Err(failure) => auth::auth_error_response(failure),
        }
    }))
    .await
}

/// `POST /api/attachments/upload/<token>`: the signed link is the permission.
async fn attachment_upload_handler(
    State(state): State<Arc<AppState>>,
    AxumPath(token): AxumPath<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let not_found = || (StatusCode::NOT_FOUND, "Not Found").into_response();
    let Some(state_dir) = state.settings.state_dir() else {
        return not_found();
    };
    let claims_dir = state_dir.clone();
    let claims = work::heavy(move || attachment_writes::upload_claims(&claims_dir, &token))
        .await
        .flatten();
    let Some(claims) = claims else {
        return not_found();
    };
    let announced = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.parse::<u64>().ok());
    if announced.is_some_and(|length| length != Some(claims.size_bytes)) {
        return (
            StatusCode::BAD_REQUEST,
            "Content-Length must match the upload size.",
        )
            .into_response();
    }
    // A relay or tunnel has its own limit, and the bytes travel on this request.
    if claims.size_bytes > attachment_writes::MAX_FILE_BYTES
        && !crate::peer::is_direct_route(&headers)
    {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            "This connection accepts files up to 50 MB.",
        )
            .into_response();
    }
    let failed = || {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to persist upload.",
        )
            .into_response()
    };
    // Disk writes run on a blocking thread fed a part at a time.
    let (sender, mut receiver) = tokio::sync::mpsc::channel::<Bytes>(4);
    let writer = tokio::task::spawn_blocking(move || {
        let mut upload = attachment_writes::Upload::start(&state_dir, &claims)?;
        while let Some(chunk) = receiver.blocking_recv() {
            if !upload.write(&chunk)? {
                break;
            }
        }
        Ok::<_, std::io::Error>(upload)
    });
    let mut parts = body.into_data_stream();
    let mut broken = false;
    while let Some(part) = parts.next().await {
        match part {
            Ok(part) => {
                if sender.send(part).await.is_err() {
                    break;
                }
            }
            Err(_) => {
                broken = true;
                break;
            }
        }
    }
    drop(sender);
    let Ok(Ok(upload)) = writer.await else {
        return failed();
    };
    if broken {
        return failed();
    }
    match work::heavy(move || upload.finish()).await {
        Some(Ok(())) => StatusCode::NO_CONTENT.into_response(),
        Some(Err((status, detail))) => (
            StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            detail,
        )
            .into_response(),
        None => failed(),
    }
}

async fn asset_serve_handler(
    State(state): State<Arc<AppState>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    let Some(state_dir) = state.settings.state_dir() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    // The path as sent: Node decodes the part after the token itself.
    let request = asset_serve::Request {
        method,
        path: uri
            .path()
            .strip_prefix("/api/assets/")
            .unwrap_or("")
            .to_string(),
        query: uri.query().map(str::to_string),
        headers,
    };
    work::heavy(move || asset_serve::serve(&state_dir, state.db_path.as_deref(), &request))
        .await
        .unwrap_or_else(|| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// The shell snapshot over plain HTTP, the same rows the socket stream starts with.
async fn pull_request_diff_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let session =
        match authenticate_route(&state, &headers, "POST", "/api/pull-requests/diff").await {
            Ok(session) => session,
            Err(response) => return response,
        };
    if !session.has_permission("orchestration:read") {
        return auth::auth_error_response(AuthFailure::ScopeRequired("orchestration:read"));
    }
    let bytes = match read_bounded(&headers, body, API_MAX_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(BodyReadError::TooLarge) => return StatusCode::PAYLOAD_TOO_LARGE.into_response(),
        Err(BodyReadError::Failed) => return StatusCode::BAD_REQUEST.into_response(),
    };
    let payload = serde_json::from_slice(&bytes).unwrap_or_default();
    match source_rpc::diff(state, payload).await {
        source_rpc::Reply::Done(Ok(patch)) => Json(patch).into_response(),
        source_rpc::Reply::Done(Err(error)) => {
            (StatusCode::SERVICE_UNAVAILABLE, Json(error)).into_response()
        }
        source_rpc::Reply::Invalid => StatusCode::BAD_REQUEST.into_response(),
    }
}

async fn shell_snapshot_handler(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    blocking(work::heavy(move || {
        let session =
            match state
                .auth
                .authenticate_headers(&headers, "GET", "/api/orchestration/shell")
            {
                Ok(session) => session,
                Err(failure) => return auth::auth_error_response(failure),
            };
        let version = headers
            .get(wire_names::LEGACY_PROTOCOL_HEADER)
            .and_then(|value| value.to_str().ok());
        if version
            != Some(
                crate::server_config::ORCHESTRATION_PROTOCOL_VERSION
                    .to_string()
                    .as_str(),
            )
        {
            return StatusCode::BAD_REQUEST.into_response();
        }
        if !session.has_permission("orchestration:read") {
            return auth::auth_error_response(AuthFailure::ScopeRequired("orchestration:read"));
        }
        let omit_idle = query.get("omitIdleSubagents").map(String::as_str) == Some("1");
        let omit_older = query.get("omitOlderSettled").map(String::as_str) == Some("1");
        let snapshot = state.db_path.as_deref().and_then(|path| {
            Store::open(path)
                .and_then(|store| store.read_trimmed_shell_snapshot(omit_idle, omit_older))
                .ok()
        });
        let mut response = match snapshot {
            Some(snapshot) => (StatusCode::OK, Json(snapshot)).into_response(),
            None => {
                auth::auth_error_response(AuthFailure::Internal("shell snapshot failed".into()))
            }
        };
        auth::no_store_headers(&mut response);
        response
    }))
    .await
}

async fn thread_history_page_handler(
    State(state): State<Arc<AppState>>,
    AxumPath(thread_id): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    blocking(work::heavy(move || {
        let path = format!("/api/orchestration/threads/{thread_id}/history");
        let session = match state.auth.authenticate_headers(&headers, "GET", &path) {
            Ok(s) => s,
            Err(failure) => return auth::auth_error_response(failure),
        };
        if !session.has_permission("orchestration:read") {
            return auth::auth_error_response(AuthFailure::ScopeRequired("orchestration:read"));
        }
        let Some(db_path) = state.db_path.as_deref() else {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "no_database" })),
            )
                .into_response();
        };
        let before_ordinal = query
            .get("cursor")
            .and_then(|c| crate::storage::decode_thread_history_cursor(c))
            .and_then(|v| v.get("o").or_else(|| v.get("p")).and_then(Value::as_i64))
            .unwrap_or(i64::MAX);
        let limit = query
            .get("limit")
            .and_then(|l| l.parse::<usize>().ok())
            .unwrap_or(75);
        let Ok(store) = Store::open(db_path) else {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "db_open_failed" })),
            )
                .into_response();
        };
        match store.read_thread_history_page(&thread_id, before_ordinal, limit) {
            Ok(Some(page)) => {
                let mut resp = (StatusCode::OK, Json(page)).into_response();
                auth::no_store_headers(&mut resp);
                resp
            }
            Ok(None) => StatusCode::NOT_FOUND.into_response(),
            Err(_) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "history_read_failed" })),
            )
                .into_response(),
        }
    }))
    .await
}

async fn traces_noop_handler(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    blocking(work::auth(move || {
        if let Err(failure) =
            state
                .auth
                .authenticate_headers(&headers, "POST", "/api/observability/v1/traces")
        {
            return auth::auth_error_response(failure);
        }
        StatusCode::NO_CONTENT.into_response()
    }))
    .await
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::{BodyReadError, PairingCredentialBody, build_router_without_client, read_bounded};
    use crate::{auth, state::AppState};
    use axum::{
        body::Body,
        http::{HeaderMap, HeaderValue, header},
    };
    use serde_json::json;
    use std::{sync::Arc, time::Duration};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
    };

    #[test]
    fn pairing_requests_refuse_unsupported_access_and_purpose() {
        assert!(serde_json::from_value::<PairingCredentialBody>(json!({"label": "phone"})).is_ok());
        assert!(
            serde_json::from_value::<PairingCredentialBody>(json!({"access": "read-only"}))
                .is_err()
        );
        assert!(
            serde_json::from_value::<PairingCredentialBody>(
                json!({"access": "full-access", "purpose": "peer-link"})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<PairingCredentialBody>(json!({"purpose": "peer-link"}))
                .is_err()
        );
    }

    #[tokio::test]
    async fn read_bounded_rejects_oversized_announced_and_streamed_bodies() {
        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from_static("11"));
        assert!(matches!(
            read_bounded(&headers, Body::from("short"), 10).await,
            Err(BodyReadError::TooLarge)
        ));
        let empty = HeaderMap::new();
        assert!(matches!(
            read_bounded(&empty, Body::from("0123456789abcdef"), 10).await,
            Err(BodyReadError::TooLarge)
        ));
        assert_eq!(
            read_bounded(&empty, Body::from("ok"), 10)
                .await
                .ok()
                .as_deref(),
            Some(&b"ok"[..])
        );
    }

    async fn status_without_sending_body(
        port: u16,
        path: &str,
        content_type: &str,
        content_length: usize,
        auth_header: Option<&str>,
    ) -> u16 {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let auth_line = auth_header
            .map(|value| format!("Authorization: {value}\r\n"))
            .unwrap_or_default();
        let request = format!(
            "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: {content_type}\r\nContent-Length: {content_length}\r\nConnection: close\r\n{auth_line}\r\n"
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut buf = [0u8; 256];
        let read = tokio::time::timeout(Duration::from_secs(3), stream.read(&mut buf))
            .await
            .expect("server waited for body before checking auth or scope")
            .unwrap();
        let line = String::from_utf8_lossy(&buf[..read]);
        line.split_whitespace()
            .nth(1)
            .and_then(|code| code.parse().ok())
            .unwrap_or(0)
    }

    #[tokio::test]
    async fn routes_check_auth_and_scope_before_reading_body() {
        let dir = std::env::temp_dir().join(format!(
            "ocean-auth-before-body-{}",
            auth::random_uuid_v4().unwrap()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let (auth_store, _, _) =
            auth::AuthStore::open_sqlite(None, dir.clone(), 4801, None, None).unwrap();
        let (read_only_token, _) = auth_store
            .issue_scoped_session(&["orchestration:read"])
            .unwrap();
        let state = Arc::new(AppState {
            auth: auth_store,
            settings: crate::settings::SettingsStore::load(dir.clone()),
            label: "test".into(),
            db_path: None,
            database_migration: None,
            provider_hints: Vec::new(),
            poll_ms: 25,
            db_watch: crate::db_watch::DbWatcher::disabled(),
            unimplemented: crate::errors::UnimplementedLog::new(),
            terminals: Arc::default(),
            chat: None,
            providers: None,
            usage: None,
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let port = addr.port();
        crate::mcp::install(
            addr,
            dir.join("statev2.sqlite"),
            dir.clone(),
            state.settings.clone(),
            "env-test".into(),
        );
        let router = build_router_without_client(state);
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        for (path, content_type, length) in [
            (
                "/api/voice/transcribe",
                "application/octet-stream",
                50_000_000,
            ),
            (
                "/api/voice/cloud/openai/transcribe",
                "application/octet-stream",
                50_000_000,
            ),
            ("/api/pull-requests/diff", "application/json", 500_000),
            ("/api/auth/pairing-token", "application/json", 500_000),
            ("/mcp", "application/json", 500_000),
        ] {
            assert_eq!(
                status_without_sending_body(port, path, content_type, length, None).await,
                401,
                "{path} must reject unauthenticated caller before reading body"
            );
        }

        let bearer = format!("Bearer {read_only_token}");
        for path in [
            "/api/voice/transcribe",
            "/api/voice/cloud/openai/transcribe",
        ] {
            assert_eq!(
                status_without_sending_body(
                    port,
                    path,
                    "application/octet-stream",
                    50_000_000,
                    Some(&bearer),
                )
                .await,
                403,
                "{path} must reject caller without orchestration:operate before reading body"
            );
        }

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
