//! The `/api/voice` routes, answering as Node's `speech/http.ts`: sign-in first,
//! then the request's shape, then the permission, then the work.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use axum::{
    Extension, Json,
    body::{Body, Bytes},
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use futures_util::StreamExt;
use serde_json::{Value, json};

use super::{
    Voice, cleanup,
    cloud::{self, PROVIDERS, Reason, TranscribeError},
    keys,
    local::{SpeechError, UNLOAD_TIMEOUTS},
    options::{self, Encoding},
    sign_in,
};
use crate::{
    app::{self, BodyReadError},
    auth::{self, AuthFailure, VerifiedSession},
    state::AppState,
    work,
};

pub const MAX_AUDIO_BYTES: usize = 1024 * 1024 * 1024;
const UPLOAD_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// Bounds total bytes buffered across all concurrent voice uploads while letting
/// small uploads proceed side by side.
struct UploadBudget {
    used: Mutex<usize>,
    limit: usize,
}

impl UploadBudget {
    const fn new(limit: usize) -> Self {
        Self {
            used: Mutex::new(0),
            limit,
        }
    }

    fn try_reserve(&self, bytes: usize) -> bool {
        let mut used = self.used.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(next) = used.checked_add(bytes) else {
            return false;
        };
        if next > self.limit {
            return false;
        }
        *used = next;
        true
    }

    fn release(&self, bytes: usize) {
        let mut used = self.used.lock().unwrap_or_else(PoisonError::into_inner);
        *used = used.saturating_sub(bytes);
    }

    #[cfg(test)]
    fn in_use(&self) -> usize {
        *self.used.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct BudgetGuard<'a> {
    budget: &'a UploadBudget,
    reserved: usize,
}

impl<'a> BudgetGuard<'a> {
    fn new(budget: &'a UploadBudget) -> Self {
        Self {
            budget,
            reserved: 0,
        }
    }

    fn reserve(&mut self, bytes: usize) -> bool {
        if !self.budget.try_reserve(bytes) {
            return false;
        }
        self.reserved += bytes;
        true
    }
}

impl Drop for BudgetGuard<'_> {
    fn drop(&mut self) {
        if self.reserved > 0 {
            self.budget.release(self.reserved);
            self.reserved = 0;
        }
    }
}

static UPLOAD_BUDGET: UploadBudget = UploadBudget::new(MAX_AUDIO_BYTES);

#[derive(Debug)]
enum UploadReadError {
    Invalid,
    Busy,
}

async fn read_upload_body<'a>(
    headers: &HeaderMap,
    body: Body,
    limit: usize,
    idle_timeout: Duration,
    budget: &'a UploadBudget,
) -> Result<(Bytes, BudgetGuard<'a>), UploadReadError> {
    if app::announced_length(headers).is_some_and(|length| length > limit) {
        return Err(UploadReadError::Invalid);
    }
    let mut guard = BudgetGuard::new(budget);
    let mut out = Vec::new();
    let mut stream = body.into_data_stream();
    loop {
        let next = tokio::time::timeout(idle_timeout, stream.next())
            .await
            .map_err(|_| UploadReadError::Invalid)?;
        let Some(chunk) = next else {
            break;
        };
        let chunk = chunk.map_err(|_| UploadReadError::Invalid)?;
        if chunk.len() > limit.saturating_sub(out.len()) {
            return Err(UploadReadError::Invalid);
        }
        if !guard.reserve(chunk.len()) {
            return Err(UploadReadError::Busy);
        }
        let needed = out.len() + chunk.len();
        if needed > out.capacity() {
            let target = out.capacity().saturating_mul(2).max(needed).min(limit);
            out.try_reserve_exact(target - out.len())
                .map_err(|_| UploadReadError::Busy)?;
        }
        out.extend_from_slice(&chunk);
    }
    Ok((Bytes::from(out), guard))
}

fn upload_read_error(error: UploadReadError) -> Response {
    match error {
        UploadReadError::Invalid => invalid("invalid_audio"),
        UploadReadError::Busy => invalid("speech_busy"),
    }
}
const OPERATE: &str = "orchestration:operate";
const SETTINGS: &str = "settings:write";
const FILES: &str = "filesystem:read";

type Reply = Result<Response, Response>;
type AppShared = State<Arc<AppState>>;
type Shared = Extension<Voice>;

async fn session(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    method: &'static str,
    uri: &Uri,
) -> Result<VerifiedSession, Response> {
    let (store, headers, path) = (state.auth.clone(), headers.clone(), uri.path().to_string());
    work::auth(move || store.authenticate_headers(&headers, method, &path))
        .await
        .ok_or_else(|| internal(None))?
        .map_err(auth::auth_error_response)
}

fn require(session: &VerifiedSession, scope: &'static str) -> Result<(), Response> {
    if session.has_permission(scope) {
        Ok(())
    } else {
        Err(auth::auth_error_response(AuthFailure::ScopeRequired(scope)))
    }
}

fn invalid(reason: &'static str) -> Response {
    auth::auth_error_response(AuthFailure::InvalidRequest(reason))
}

fn internal(detail: Option<String>) -> Response {
    let mut body = json!({
        "_tag": "EnvironmentInternalError",
        "code": "internal_error",
        "reason": "internal_error",
        "traceId": auth::random_uuid_v4().unwrap_or_else(|_| "unavailable".to_string()).replace('-', ""),
    });
    if let Some(detail) = detail {
        body["detail"] = json!(detail);
    }
    (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response()
}

/// A request the contract refuses to decode: Node answers with no body.
fn undecodable() -> Response {
    StatusCode::BAD_REQUEST.into_response()
}

fn content_type(headers: &HeaderMap, wanted: &str) -> Result<(), Response> {
    let Some(sent) = headers.get(header::CONTENT_TYPE) else {
        return Ok(());
    };
    let sent = sent.to_str().unwrap_or_default();
    let kind = sent
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if kind == wanted {
        return Ok(());
    }
    Err((
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        [(header::CONTENT_TYPE, "text/plain")],
        format!("Unsupported content-type: {kind}"),
    )
        .into_response())
}

async fn json_body(headers: &HeaderMap, body: Body) -> Result<Value, Response> {
    content_type(headers, "application/json")?;
    let bytes = app::read_bounded(headers, body, app::API_MAX_BODY_BYTES)
        .await
        .map_err(|error| match error {
            BodyReadError::TooLarge => StatusCode::PAYLOAD_TOO_LARGE.into_response(),
            BodyReadError::Failed => undecodable(),
        })?;
    serde_json::from_slice::<Value>(&bytes)
        .ok()
        .filter(Value::is_object)
        .ok_or_else(undecodable)
}

/// A string of the length the contract allows.
fn string(body: &Value, field: &str, min: usize, max: usize) -> Result<String, Response> {
    body.get(field)
        .and_then(Value::as_str)
        .filter(|text| (min..=max).contains(&options::length(text)))
        .map(str::to_string)
        .ok_or_else(undecodable)
}

fn ok(value: Value) -> Response {
    Json(value).into_response()
}

fn no_content() -> Response {
    StatusCode::NO_CONTENT.into_response()
}

/// A method that returns nothing, which Node answers with an empty 200.
fn empty() -> Response {
    StatusCode::OK.into_response()
}

fn provider_of(provider: &str) -> Result<&'static str, Response> {
    PROVIDERS
        .into_iter()
        .find(|known| *known == provider)
        .ok_or_else(undecodable)
}

fn cloud_error(provider: &str, reason: Reason) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({
            "_tag": "CloudSpeechError",
            "provider": provider,
            "reason": reason.wire(),
        })),
    )
        .into_response()
}

fn speech_error(error: SpeechError) -> Response {
    match error {
        SpeechError::InvalidAudio => invalid("invalid_audio"),
        SpeechError::Unsupported => invalid("speech_unavailable"),
        SpeechError::Busy | SpeechError::Cancelled => invalid("speech_busy"),
        SpeechError::ModelNotFound => invalid("invalid_command"),
        SpeechError::Operation(detail) => internal(detail),
    }
}

/// A linked model's origin is a path on this machine; only file readers see it.
fn without_host_paths(session: &VerifiedSession, mut value: Value) -> Value {
    if !session.has_permission(FILES)
        && let Some(models) = value["models"].as_array_mut()
    {
        for model in models {
            if let Some(model) = model.as_object_mut() {
                model.remove("linkedFrom");
            }
        }
    }
    value
}

pub async fn cloud_keys(
    State(state): AppShared,
    Extension(voice): Shared,
    uri: Uri,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Reply {
    let session = session(&state, &headers, "GET", &uri).await?;
    let warm = query
        .get("warm")
        .map(|warm| provider_of(warm))
        .transpose()?;
    require(&session, OPERATE)?;
    let mut keys = serde_json::Map::new();
    for provider in PROVIDERS {
        let stored = keys::credential(&voice.settings, provider).map_err(|_| internal(None))?;
        keys.insert(provider.to_string(), json!(stored.is_some()));
    }
    // Fetch the public catalog while the user records.
    if warm == Some("openrouter") && keys.get("openrouter") == Some(&json!(true)) {
        let cloud = voice.cloud.clone();
        tokio::spawn(async move { cloud.models().await.map(|_| ()) });
    }
    Ok(ok(Value::Object(keys)))
}

pub async fn set_cloud_key(
    State(state): AppShared,
    Extension(voice): Shared,
    Path(provider): Path<String>,
    uri: Uri,
    headers: HeaderMap,
    body: Body,
) -> Reply {
    let session = session(&state, &headers, "POST", &uri).await?;
    let body = json_body(&headers, body).await?;
    let provider = provider_of(&provider)?;
    let key = match body.get("key").ok_or_else(undecodable)? {
        Value::Null => None,
        Value::String(key) => {
            let key = key.trim();
            if !cloud::is_api_key(key) {
                return Err(undecodable());
            }
            Some(json!(key))
        }
        reference => {
            let named = reference.get("provider").and_then(Value::as_str);
            let path = reference.get("reference").and_then(Value::as_str);
            let (Some(named), Some(path)) = (named, path) else {
                return Err(undecodable());
            };
            if named.trim().is_empty() || path.trim().is_empty() {
                return Err(undecodable());
            }
            Some(json!({ "provider": named, "reference": path }))
        }
    };
    require(&session, SETTINGS)?;
    // Choosing which stored secret goes where is provider authority.
    if key.as_ref().is_some_and(Value::is_object) {
        require(&session, "providers:manage")?;
    }
    keys::set_credential(&voice.settings, provider, key.as_ref()).map_err(|_| internal(None))?;
    Ok(no_content())
}

/// OpenRouter returns only to https, or to this machine over http.
fn is_callback(value: &str) -> bool {
    reqwest::Url::parse(value).is_ok_and(|url| {
        url.path() == "/api/voice/cloud/openrouter/callback"
            && url.username().is_empty()
            && url.password().is_none()
            && (url.scheme() == "https"
                || (url.scheme() == "http" && url.host_str() == Some("localhost")))
    })
}

pub async fn start_sign_in(
    State(state): AppShared,
    Extension(voice): Shared,
    uri: Uri,
    headers: HeaderMap,
    body: Body,
) -> Reply {
    let session = session(&state, &headers, "POST", &uri).await?;
    let body = json_body(&headers, body).await?;
    let callback = match body.get("callbackUrl").ok_or_else(undecodable)? {
        Value::Null => None,
        _ => Some(string(&body, "callbackUrl", 0, 2048)?),
    };
    require(&session, SETTINGS)?;
    if callback.as_deref().is_some_and(|url| !is_callback(url)) {
        return Err(invalid("invalid_command"));
    }
    let (url, started) = voice
        .sign_ins
        .start(callback.as_deref(), &format!("Ocean ({})", state.label))
        .ok_or_else(|| internal(None))?;
    Ok(ok(json!({ "authorizationUrl": url, "state": started })))
}

pub async fn finish_sign_in(
    State(state): AppShared,
    Extension(voice): Shared,
    uri: Uri,
    headers: HeaderMap,
    body: Body,
) -> Reply {
    let session = session(&state, &headers, "POST", &uri).await?;
    let body = json_body(&headers, body).await?;
    let sign_in_state = string(&body, "state", 1, 128)?;
    let code = body
        .get("code")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|code| !code.is_empty() && options::length(code) <= 4096)
        .ok_or_else(undecodable)?;
    require(&session, SETTINGS)?;
    voice
        .sign_ins
        .finish(&voice.settings, &sign_in_state, code)
        .await
        .map_err(|failure| {
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({ "_tag": "OpenRouterSignInError", "reason": failure.wire() })),
            )
                .into_response()
        })?;
    Ok(no_content())
}

pub async fn sign_in_status(
    State(state): AppShared,
    Extension(voice): Shared,
    uri: Uri,
    headers: HeaderMap,
    body: Body,
) -> Reply {
    let session = session(&state, &headers, "POST", &uri).await?;
    let body = json_body(&headers, body).await?;
    let sign_in_state = string(&body, "state", 1, 128)?;
    require(&session, SETTINGS)?;
    Ok(ok(
        json!({ "status": voice.sign_ins.status(&sign_in_state) }),
    ))
}

fn escape_html(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '&' | '<' | '>' | '"' | '\'' => format!("&#{};", u32::from(c)),
            _ => c.to_string(),
        })
        .collect()
}

/// OpenRouter's redirect carries no credential; the sign-in's state is the proof.
pub async fn sign_in_callback(
    Extension(voice): Shared,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let outcome = match (query.get("state"), query.get("code")) {
        (Some(state), Some(code)) if !state.is_empty() && !code.is_empty() => {
            Some(voice.sign_ins.finish(&voice.settings, state, code).await)
        }
        _ => None,
    };
    let signed_in = matches!(outcome, Some(Ok(())));
    let title = if signed_in {
        "Signed in to OpenRouter"
    } else {
        "OpenRouter sign-in didn’t finish"
    };
    let detail = match outcome {
        Some(Ok(())) => "Return to Ocean. You can close this tab.",
        Some(Err(failure)) => sign_in::Failure::message(failure),
        None => "OpenRouter didn’t send a sign-in. Return to Ocean and sign in again.",
    };
    let page = include_str!("../../../../apps/server/src/speech/signIn.raw.html")
        .replace("__title__", &escape_html(title))
        .replace("__detail__", &escape_html(detail));
    (
        if signed_in {
            StatusCode::OK
        } else {
            StatusCode::BAD_REQUEST
        },
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
            (header::REFERRER_POLICY, "no-referrer"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'",
            ),
        ],
        page,
    )
        .into_response()
}

pub async fn cloud_models(
    State(state): AppShared,
    Extension(voice): Shared,
    uri: Uri,
    headers: HeaderMap,
) -> Reply {
    let session = session(&state, &headers, "GET", &uri).await?;
    require(&session, OPERATE)?;
    let models = voice
        .cloud
        .models()
        .await
        .map_err(|reason| cloud_error("openrouter", reason))?;
    let models: Vec<Value> = models
        .into_iter()
        .map(|model| json!({ "id": model.id, "name": model.name }))
        .collect();
    Ok(ok(json!({ "models": models })))
}

fn upload_type(headers: &HeaderMap) -> Result<(), Response> {
    let announced = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok());
    if announced.is_some_and(|length| length > MAX_AUDIO_BYTES) {
        return Err(invalid("invalid_audio"));
    }
    content_type(headers, "application/octet-stream")
}

pub async fn transcribe_cloud(
    State(state): AppShared,
    Extension(voice): Shared,
    Path(provider): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    uri: Uri,
    headers: HeaderMap,
    body: Body,
) -> Reply {
    let session = session(&state, &headers, "POST", &uri).await?;
    require(&session, OPERATE)?;
    upload_type(&headers)?;
    let provider = provider_of(&provider)?;
    let model = query.get("model");
    if model.is_some_and(|model| !cloud::is_model_id(model)) {
        return Err(undecodable());
    }
    let (body, _guard) = read_upload_body(
        &headers,
        body,
        MAX_AUDIO_BYTES,
        UPLOAD_IDLE_TIMEOUT,
        &UPLOAD_BUDGET,
    )
    .await
    .map_err(upload_read_error)?;
    let (options, encoding, audio) =
        options::decode_upload(&body).ok_or_else(|| invalid("invalid_audio"))?;
    if encoding == Encoding::M4a && !options::has_m4a_header(audio) {
        return Err(invalid("invalid_audio"));
    }
    let text = voice
        .cloud
        .transcribe(
            &voice.settings,
            provider,
            audio,
            &options,
            model.map(String::as_str),
            encoding,
        )
        .await
        .map_err(|error| match error {
            TranscribeError::InvalidAudio => invalid("invalid_audio"),
            TranscribeError::Cloud(reason) => cloud_error(provider, reason),
            TranscribeError::Internal => internal(None),
        })?;
    Ok(ok(json!({ "text": text })))
}

pub async fn status(
    State(state): AppShared,
    Extension(voice): Shared,
    uri: Uri,
    headers: HeaderMap,
) -> Reply {
    let session = session(&state, &headers, "GET", &uri).await?;
    require(&session, OPERATE)?;
    voice.speech.status().await.map(ok).map_err(speech_error)
}

pub async fn prepare(
    State(state): AppShared,
    Extension(voice): Shared,
    uri: Uri,
    headers: HeaderMap,
) -> Reply {
    let session = session(&state, &headers, "POST", &uri).await?;
    require(&session, OPERATE)?;
    voice.speech.prepare().await.map_err(speech_error)?;
    Ok(empty())
}

pub async fn unload(
    State(state): AppShared,
    Extension(voice): Shared,
    uri: Uri,
    headers: HeaderMap,
) -> Reply {
    let session = session(&state, &headers, "POST", &uri).await?;
    require(&session, SETTINGS)?;
    voice.speech.unload().await.map_err(speech_error)?;
    Ok(empty())
}

pub async fn models(
    State(state): AppShared,
    Extension(voice): Shared,
    Query(query): Query<HashMap<String, String>>,
    uri: Uri,
    headers: HeaderMap,
) -> Reply {
    let session = session(&state, &headers, "GET", &uri).await?;
    let benchmarks = match query.get("benchmarks").map(String::as_str) {
        None => false,
        Some("1") => true,
        Some(_) => return Err(undecodable()),
    };
    require(&session, OPERATE)?;
    let models = voice.speech.models(benchmarks).map_err(speech_error)?;
    Ok(ok(without_host_paths(&session, models)))
}

/// `download`, `select`, `cancel` and `remove`: each takes a model id.
pub async fn model_action(
    State(state): AppShared,
    Extension(voice): Shared,
    Path(action): Path<String>,
    uri: Uri,
    headers: HeaderMap,
    body: Body,
) -> Reply {
    if !matches!(action.as_str(), "download" | "select" | "cancel" | "remove") {
        return Err(StatusCode::NOT_FOUND.into_response());
    }
    let session = session(&state, &headers, "POST", &uri).await?;
    let body = json_body(&headers, body).await?;
    let id = string(&body, "modelId", 1, 160)?;
    require(&session, SETTINGS)?;
    let speech = voice.speech.clone();
    let models = match action.as_str() {
        "download" => speech.download(&id).await,
        "select" => speech.select(&id).await,
        "cancel" => speech.cancel_download(&id).await,
        _ => speech.remove(&id).await,
    }
    .map_err(speech_error)?;
    Ok(ok(without_host_paths(&session, models)))
}

pub async fn link(
    State(state): AppShared,
    Extension(voice): Shared,
    uri: Uri,
    headers: HeaderMap,
    body: Body,
) -> Reply {
    let session = session(&state, &headers, "POST", &uri).await?;
    let body = json_body(&headers, body).await?;
    let path = string(&body, "path", 1, 4096)?;
    if path.trim().is_empty() {
        return Err(undecodable());
    }
    require(&session, SETTINGS)?;
    // The request names a path on this machine and the result reveals what is there.
    require(&session, FILES)?;
    voice.speech.link(&path).await.map(ok).map_err(speech_error)
}

pub async fn acceleration(
    State(state): AppShared,
    Extension(voice): Shared,
    uri: Uri,
    headers: HeaderMap,
    body: Body,
) -> Reply {
    let session = session(&state, &headers, "POST", &uri).await?;
    let body = json_body(&headers, body).await?;
    let value = string(&body, "acceleration", 1, 500)?;
    if !(value == "auto"
        || value == "cpu"
        || value.strip_prefix("gpu:").is_some_and(|id| !id.is_empty()))
    {
        return Err(undecodable());
    }
    require(&session, SETTINGS)?;
    voice
        .speech
        .set_acceleration(&value)
        .await
        .map(ok)
        .map_err(speech_error)
}

pub async fn unload_timeout(
    State(state): AppShared,
    Extension(voice): Shared,
    uri: Uri,
    headers: HeaderMap,
    body: Body,
) -> Reply {
    let session = session(&state, &headers, "POST", &uri).await?;
    let body = json_body(&headers, body).await?;
    let value = string(&body, "timeout", 1, 32)?;
    if value != "never" && !UNLOAD_TIMEOUTS.iter().any(|(name, _)| *name == value) {
        return Err(undecodable());
    }
    require(&session, SETTINGS)?;
    voice
        .speech
        .set_unload_timeout(&value)
        .await
        .map(ok)
        .map_err(speech_error)
}

pub async fn transcribe(
    State(state): AppShared,
    Extension(voice): Shared,
    uri: Uri,
    headers: HeaderMap,
    body: Body,
) -> Reply {
    let session = session(&state, &headers, "POST", &uri).await?;
    require(&session, OPERATE)?;
    upload_type(&headers)?;
    let (body, _guard) = read_upload_body(
        &headers,
        body,
        MAX_AUDIO_BYTES,
        UPLOAD_IDLE_TIMEOUT,
        &UPLOAD_BUDGET,
    )
    .await
    .map_err(upload_read_error)?;
    let (options, encoding, audio) =
        options::decode_upload(&body).ok_or_else(|| invalid("invalid_audio"))?;
    let text = voice
        .speech
        .transcribe(audio, &options, encoding)
        .await
        .map_err(speech_error)?;
    Ok(ok(json!({ "text": text })))
}

/// The client keeps the raw transcript when this fails.
pub async fn post_process(
    State(state): AppShared,
    uri: Uri,
    headers: HeaderMap,
    body: Body,
) -> Reply {
    let session = session(&state, &headers, "POST", &uri).await?;
    let request = cleanup::decode(&json_body(&headers, body).await?).ok_or_else(undecodable)?;
    require(&session, OPERATE)?;
    cleanup::clean(&state, request)
        .await
        .map(|text| ok(json!({ "text": text })))
        .map_err(|detail| internal(Some(detail)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::stream;

    #[tokio::test]
    async fn stalled_upload_does_not_block_normal_upload_and_budget_releases() {
        let budget = UploadBudget::new(1024);
        let headers = HeaderMap::new();
        let stalled_body = Body::from_stream(stream::pending::<Result<Bytes, std::io::Error>>());
        let normal_body = Body::from(vec![b'a'; 128]);

        let (stalled, normal) = tokio::join!(
            read_upload_body(
                &headers,
                stalled_body,
                1024,
                Duration::from_millis(120),
                &budget,
            ),
            read_upload_body(
                &headers,
                normal_body,
                1024,
                Duration::from_secs(2),
                &budget,
            ),
        );

        assert!(matches!(stalled, Err(UploadReadError::Invalid)));
        let (bytes, guard) = normal.expect("normal upload must succeed alongside stalled upload");
        assert_eq!(bytes.len(), 128);
        assert_eq!(budget.in_use(), 128);
        drop(guard);
        assert_eq!(budget.in_use(), 0);
    }

    #[tokio::test]
    async fn upload_budget_rejects_bytes_past_limit_and_frees_on_error() {
        let budget = UploadBudget::new(64);
        let headers = HeaderMap::new();
        let first = read_upload_body(
            &headers,
            Body::from(vec![0u8; 40]),
            128,
            Duration::from_secs(1),
            &budget,
        )
        .await
        .unwrap();
        let second = read_upload_body(
            &headers,
            Body::from(vec![0u8; 40]),
            128,
            Duration::from_secs(1),
            &budget,
        )
        .await;
        assert!(matches!(second, Err(UploadReadError::Busy)));
        assert_eq!(budget.in_use(), 40);
        drop(first);
        assert_eq!(budget.in_use(), 0);
    }
}
