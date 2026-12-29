use std::{future::Future, path::Path, sync::Arc};

use axum::{
    Form, Json, Router,
    body::{Body, Bytes},
    extract::{Path as AxumPath, Query, State, rejection::JsonRejection},
    http::{HeaderMap, Method, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures_util::StreamExt;
use serde::Deserialize;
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
        .merge(device::routes())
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
        let mut response = Json(state.auth.get_session_state(&headers)).into_response();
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

async fn pairing_credential_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    payload: Result<Json<PairingCredentialBody>, JsonRejection>,
) -> Response {
    blocking(work::auth(move || {
        let session =
            match state
                .auth
                .authenticate_headers(&headers, "POST", "/api/auth/pairing-token")
            {
                Ok(session) => session,
                Err(failure) => return auth::auth_error_response(failure),
            };
        // The body is looked at only for a signed-in caller, as Node does.
        let Json(payload) = match payload {
            Ok(payload) => payload,
            Err(rejection) => return rejection.into_response(),
        };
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
    payload: Result<Json<RevokePairingLinkBody>, JsonRejection>,
) -> Response {
    blocking(work::auth(move || {
        let session = match state.auth.authenticate_headers(
            &headers,
            "POST",
            "/api/auth/pairing-links/revoke",
        ) {
            Ok(session) => session,
            Err(failure) => return auth::auth_error_response(failure),
        };
        // The body is looked at only for a signed-in caller, as Node does.
        let Json(payload) = match payload {
            Ok(payload) => payload,
            Err(rejection) => return rejection.into_response(),
        };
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
    payload: Result<Json<RevokeClientBody>, JsonRejection>,
) -> Response {
    blocking(work::auth(move || {
        let session =
            match state
                .auth
                .authenticate_headers(&headers, "POST", "/api/auth/clients/revoke")
            {
                Ok(session) => session,
                Err(failure) => return auth::auth_error_response(failure),
            };
        // The body is looked at only for a signed-in caller, as Node does.
        let Json(payload) = match payload {
            Ok(payload) => payload,
            Err(rejection) => return rejection.into_response(),
        };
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
    payload: Result<Json<ApproveConnectDeviceBody>, JsonRejection>,
) -> Response {
    blocking(work::auth(move || {
        let session = match state.auth.authenticate_headers(
            &headers,
            "POST",
            "/api/auth/connect-devices/approve",
        ) {
            Ok(session) => session,
            Err(failure) => return auth::auth_error_response(failure),
        };
        // The body is looked at only for a signed-in caller, as Node does.
        let Json(payload) = match payload {
            Ok(payload) => payload,
            Err(rejection) => return rejection.into_response(),
        };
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
    payload: Result<Json<RevokeConnectDeviceBody>, JsonRejection>,
) -> Response {
    blocking(work::auth(move || {
        let session = match state.auth.authenticate_headers(
            &headers,
            "POST",
            "/api/auth/connect-devices/revoke",
        ) {
            Ok(session) => session,
            Err(failure) => return auth::auth_error_response(failure),
        };
        // The body is looked at only for a signed-in caller, as Node does.
        let Json(payload) = match payload {
            Ok(payload) => payload,
            Err(rejection) => return rejection.into_response(),
        };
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
    let forwarded = ["cf-ray", "x-forwarded-for", "forwarded"]
        .iter()
        .any(|name| headers.contains_key(*name));
    if claims.size_bytes > attachment_writes::MAX_FILE_BYTES && forwarded {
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
    body: String,
) -> Response {
    let session = match state
        .auth
        .authenticate_headers(&headers, "POST", "/api/pull-requests/diff")
    {
        Ok(session) => session,
        Err(failure) => return auth::auth_error_response(failure),
    };
    if !session.has_permission("orchestration:read") {
        return auth::auth_error_response(AuthFailure::ScopeRequired("orchestration:read"));
    }
    let payload = serde_json::from_str(&body).unwrap_or_default();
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
mod tests {
    use super::PairingCredentialBody;
    use serde_json::json;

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
}
