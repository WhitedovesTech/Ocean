//! `/mcp` as Node serves it with Effect's `McpServer`: the streamable HTTP
//! transport, sessions for MCP 2025-06-18 and requests of MCP 2026-07-28
//! without one. Who is admitted, and every refusal, are Node's.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    convert::Infallible,
    sync::{Arc, Mutex},
};

use axum::{
    body::Body,
    extract::State,
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};

use super::{
    Mcp, arguments, catalog, client_input, client_input::Client, credentials::Caller, listing,
    lock, ordered::Ordered, reply, tools,
};
use crate::{
    app::{self, BodyReadError},
    server_config::SERVER_VERSION,
    state::AppState,
};

const SESSION_HEADER: &str = "mcp-session-id";
const VERSION_HEADER: &str = "mcp-protocol-version";
const METHOD_HEADER: &str = "mcp-method";
const NAME_HEADER: &str = "mcp-name";
const WITH_SESSION: &str = "2025-06-18";
const WITHOUT_SESSION: &str = "2026-07-28";
const VERSION_META: &str = "io.modelcontextprotocol/protocolVersion";
const CAPABILITIES_META: &str = "io.modelcontextprotocol/clientCapabilities";
const SERVER_INFO_META: &str = "io.modelcontextprotocol/serverInfo";
const MAX_SESSIONS: usize = 10_000;

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const HEADER_MISMATCH: i64 = -32020;
const UNSUPPORTED_VERSION: i64 = -32022;

/// Every method a request without a session may name.
const SESSIONLESS_METHODS: &[&str] = &[
    "server/discover",
    "tools/list",
    "tools/call",
    "resources/list",
    "resources/templates/list",
    "resources/read",
    "prompts/list",
    "prompts/get",
    "completion/complete",
];

/// The MCP sessions of the clients that keep one. Each belongs to the
/// credential that opened it.
#[derive(Default)]
pub(super) struct Sessions {
    owners: HashMap<String, String>,
    order: VecDeque<String>,
    /// The sessions whose client takes a form.
    elicits: HashSet<String>,
}

impl Sessions {
    fn open(&mut self, owner: &str) -> String {
        while self.order.len() >= MAX_SESSIONS {
            if let Some(oldest) = self.order.pop_front() {
                self.owners.remove(&oldest);
                self.elicits.remove(&oldest);
            }
        }
        let id = uuid::Uuid::new_v4().to_string();
        self.owners.insert(id.clone(), owner.to_string());
        self.order.push_back(id.clone());
        id
    }

    fn belongs(&self, id: &str, owner: &str) -> bool {
        self.owners.get(id).is_some_and(|held| held == owner)
    }

    fn close(&mut self, id: &str) {
        self.owners.remove(id);
        self.elicits.remove(id);
        self.order.retain(|held| held != id);
    }
}

/// How a response is framed.
#[derive(Clone, Copy, Default)]
struct Frame {
    /// The `mcp-protocol-version` a session's replies carry.
    version: Option<&'static str>,
}

fn json_response(status: StatusCode, body: String, frame: Frame) -> Response {
    let mut response = (status, body).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    // As Node's compression layer marks every JSON reply.
    headers.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    if let Some(version) = frame.version {
        headers.insert(VERSION_HEADER, HeaderValue::from_static(version));
    }
    response
}

fn empty(status: StatusCode) -> Response {
    status.into_response()
}

fn quoted(text: &str) -> String {
    Value::from(text).to_string()
}

fn error_body(
    id: &Value,
    code: i64,
    message: &str,
    tag: Option<&str>,
    data: Option<&Value>,
) -> String {
    let mut body = format!(
        r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":{code},"message":{}"#,
        quoted(message)
    );
    if let Some(data) = data {
        body.push_str(&format!(r#","data":{data}"#));
    }
    if let Some(tag) = tag {
        body.push_str(&format!(r#","_tag":{}"#, quoted(tag)));
    }
    body.push_str("}}");
    body
}

fn refusal(
    status: StatusCode,
    id: &Value,
    code: i64,
    message: &str,
    tag: Option<&str>,
) -> Response {
    json_response(
        status,
        error_body(id, code, message, tag, None),
        Frame::default(),
    )
}

fn unsupported_version(status: StatusCode, id: &Value, requested: &str) -> Response {
    let data = json!({ "supported": [WITH_SESSION, WITHOUT_SESSION], "requested": requested });
    json_response(
        status,
        error_body(
            id,
            UNSUPPORTED_VERSION,
            &format!(
                "Unsupported protocol version '{requested}'; supported versions: {WITH_SESSION}, {WITHOUT_SESSION}"
            ),
            None,
            Some(&data),
        ),
        Frame::default(),
    )
}

fn unknown_session(id: &Value) -> Response {
    refusal(
        StatusCode::NOT_FOUND,
        id,
        INVALID_REQUEST,
        "Unknown or expired MCP-Session-Id; send initialize without an MCP-Session-Id header to start a new session",
        None,
    )
}

fn text<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

/// Node's `parseBearerToken`.
fn bearer(headers: &HeaderMap) -> Option<&str> {
    let value = text(headers, "authorization")?;
    let (scheme, token) = value.split_at_checked(7)?;
    let token = token.trim();
    (scheme.eq_ignore_ascii_case("bearer ") && !token.is_empty()).then_some(token)
}

/// Outside clients do not sign in here yet, so no OAuth is offered.
fn unauthorized(presented: bool) -> Response {
    let challenge = if presented {
        r#"Bearer error="invalid_token""#
    } else {
        "Bearer"
    };
    let body = r#"{"error":"invalid_mcp_credential","message":"A valid Ocean MCP credential is required."}"#;
    let mut response = json_response(StatusCode::UNAUTHORIZED, body.to_string(), Frame::default());
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_static(challenge),
    );
    response
}

fn media_types(header: Option<&str>) -> Vec<String> {
    header
        .into_iter()
        .flat_map(|header| header.split(','))
        .filter_map(|part| {
            let mut pieces = part.split(';');
            let media = pieces
                .next()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            let quality = pieces
                .map(|piece| piece.trim().to_ascii_lowercase())
                .find_map(|piece| piece.strip_prefix("q=").map(str::to_string));
            let refused = quality.is_some_and(|quality| {
                !quality
                    .trim()
                    .parse::<f64>()
                    .is_ok_and(|value| value > 0.0 && value <= 1.0)
            });
            (!refused).then_some(media)
        })
        .collect()
}

pub(super) async fn handle(
    State(state): State<Arc<AppState>>,
    method: Method,
    headers: HeaderMap,
    body: Body,
) -> Response {
    // No browser is a client here; refused before credentials, as the spec requires.
    if headers.contains_key(header::ORIGIN) {
        return empty(StatusCode::FORBIDDEN);
    }
    let Some(mcp) = super::installed() else {
        return empty(StatusCode::NOT_FOUND);
    };
    let token = bearer(&headers);
    let Some(mut caller) = token.and_then(|token| mcp.authenticate(token)) else {
        return unauthorized(token.is_some());
    };
    if method == Method::POST {
        caller.forge = listing::on_forge(&state, &caller.thread_id).await;
    }
    match method {
        Method::POST => {
            let body = match app::read_bounded(&headers, body, app::API_MAX_BODY_BYTES).await {
                Ok(body) => body,
                Err(BodyReadError::TooLarge) => return empty(StatusCode::PAYLOAD_TOO_LARGE),
                Err(BodyReadError::Failed) => return empty(StatusCode::BAD_REQUEST),
            };
            post(&state, &mcp, caller, &headers, &body).await
        }
        Method::DELETE => delete(&mcp, &caller, &headers),
        _ => {
            let mut response = empty(StatusCode::METHOD_NOT_ALLOWED);
            response
                .headers_mut()
                .insert(header::ALLOW, HeaderValue::from_static("POST, DELETE"));
            response
        }
    }
}

fn delete(mcp: &Mcp, caller: &Caller, headers: &HeaderMap) -> Response {
    let Some(id) = text(headers, SESSION_HEADER) else {
        return empty(StatusCode::BAD_REQUEST);
    };
    let mut sessions = mcp.sessions();
    if !sessions.belongs(id, &caller.credential_id) {
        return unknown_session(&Value::Null);
    }
    if let Some(version) = text(headers, VERSION_HEADER)
        && version != WITH_SESSION
    {
        return unsupported_version(StatusCode::BAD_REQUEST, &Value::Null, version);
    }
    sessions.close(id);
    empty(StatusCode::NO_CONTENT)
}

/// Where a POSTed message goes once admitted.
struct Admitted {
    /// Sent without a session, under MCP 2026-07-28.
    sessionless: bool,
}

/// Effect's `selectHttpSession`.
fn session_refusal(
    mcp: &Mcp,
    caller: &Caller,
    headers: &HeaderMap,
    id: &Value,
    initialize: bool,
) -> Option<Response> {
    let session = text(headers, SESSION_HEADER);
    if let Some(session) = session
        && !mcp.sessions().belongs(session, &caller.credential_id)
    {
        return Some(unknown_session(id));
    }
    let version = text(headers, VERSION_HEADER).filter(|_| !initialize)?;
    if version != WITH_SESSION && version != WITHOUT_SESSION {
        return Some(unsupported_version(StatusCode::BAD_REQUEST, id, version));
    }
    (session.is_some() && version != WITH_SESSION).then(|| {
        refusal(
            StatusCode::BAD_REQUEST,
            id,
            HEADER_MISMATCH,
            &format!(
                "MCP-Protocol-Version header '{version}' does not match negotiated protocol version '{WITH_SESSION}'"
            ),
            None,
        )
    })
}

/// Effect's `selectHttpProtocol`.
fn select_protocol(
    mcp: &Mcp,
    caller: &Caller,
    headers: &HeaderMap,
    input: &Value,
    id: &Value,
) -> Result<Admitted, Response> {
    let version = text(headers, VERSION_HEADER);
    let metadata = &input["params"]["_meta"];
    let claim = metadata.get(VERSION_META);
    let jsonrpc = input["jsonrpc"] == "2.0";
    let has_request_id = input["id"].is_string() || input["id"].is_number();
    let initialize = jsonrpc && input["method"] == "initialize" && has_request_id;
    let cancellation =
        jsonrpc && input["method"] == "notifications/cancelled" && input.get("id").is_none();
    let sessionless = claim.is_some() || (!initialize && version == Some(WITHOUT_SESSION));
    if !sessionless {
        return match session_refusal(mcp, caller, headers, id, initialize) {
            Some(refused) => Err(refused),
            None => Ok(Admitted { sessionless: false }),
        };
    }
    let bad =
        |code: i64, message: &str| Err(refusal(StatusCode::BAD_REQUEST, id, code, message, None));
    let Some(version) = version else {
        return bad(HEADER_MISMATCH, "MCP-Protocol-Version header is required");
    };
    let claimed = claim.and_then(Value::as_str);
    if !cancellation && (!metadata.is_object() || claimed.is_none()) {
        return bad(INVALID_PARAMS, "Required request metadata is missing");
    }
    if (!cancellation || claim.is_some()) && claimed != Some(version) {
        return bad(
            HEADER_MISMATCH,
            "MCP-Protocol-Version header does not match request metadata",
        );
    }
    if !cancellation && !metadata[CAPABILITIES_META].is_object() {
        return bad(
            INVALID_PARAMS,
            &format!("{CAPABILITIES_META} request metadata is required"),
        );
    }
    if version != WITHOUT_SESSION {
        return Err(unsupported_version(StatusCode::BAD_REQUEST, id, version));
    }
    let method = input["method"].as_str();
    if method.is_none() || text(headers, METHOD_HEADER) != method {
        return bad(
            HEADER_MISMATCH,
            "Mcp-Method header does not match request method",
        );
    }
    let named = match method {
        Some("tools/call" | "prompts/get") => Some("name"),
        Some("resources/read") => Some("uri"),
        _ => None,
    };
    if let Some(key) = named
        && (input["params"][key].as_str().is_none()
            || text(headers, NAME_HEADER) != input["params"][key].as_str())
    {
        return bad(
            HEADER_MISMATCH,
            "Mcp-Name header does not match request parameters",
        );
    }
    Ok(Admitted { sessionless: true })
}

async fn post(
    state: &Arc<AppState>,
    mcp: &Arc<Mcp>,
    caller: Caller,
    headers: &HeaderMap,
    body: &[u8],
) -> Response {
    let null = Value::Null;
    let parsed: Result<Value, _> = serde_json::from_slice(body);

    // A notification MCP 2026-07-28 does not define is acknowledged, as Node does.
    if text(headers, VERSION_HEADER) == Some(WITHOUT_SESSION)
        && let Some(method) = text(headers, METHOD_HEADER)
        && method.starts_with("notifications/")
        && method != "notifications/cancelled"
        && let Ok(message) = &parsed
        && message["jsonrpc"] == "2.0"
        && message["method"] == method
        && message.get("id").is_none()
    {
        return empty(StatusCode::ACCEPTED);
    }

    let reject_media =
        |status: StatusCode, message: &str| refusal(status, &null, INVALID_REQUEST, message, None);
    if media_types(text(headers, "content-type"))
        .first()
        .map(String::as_str)
        != Some("application/json")
    {
        return reject_media(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Content-Type must be application/json",
        );
    }
    let accepted = media_types(text(headers, "accept"));
    if !accepted.iter().any(|media| media == "application/json")
        || !accepted.iter().any(|media| media == "text/event-stream")
    {
        return reject_media(
            StatusCode::NOT_ACCEPTABLE,
            "Accept header must include both application/json and text/event-stream",
        );
    }

    let Ok(input) = parsed else {
        let version = text(headers, VERSION_HEADER);
        if let Some(version) = version
            && version != WITH_SESSION
            && version != WITHOUT_SESSION
        {
            return unsupported_version(StatusCode::BAD_REQUEST, &null, version);
        }
        if version != Some(WITHOUT_SESSION)
            && let Some(refused) = session_refusal(mcp, &caller, headers, &null, false)
        {
            return refused;
        }
        return refusal(
            StatusCode::OK,
            &null,
            PARSE_ERROR,
            "Parse error",
            Some("ParseError"),
        );
    };

    if let Value::Array(batch) = &input {
        if batch.is_empty() {
            return refusal(
                StatusCode::BAD_REQUEST,
                &null,
                INVALID_REQUEST,
                "Invalid Request",
                Some("InvalidRequest"),
            );
        }
        if let Some(refused) = session_refusal(mcp, &caller, headers, &null, false) {
            return refused;
        }
        return refusal(
            StatusCode::BAD_REQUEST,
            &null,
            INVALID_REQUEST,
            "JSON-RPC batches are not supported; send each message in its own POST request",
            Some("InvalidRequest"),
        );
    }

    let id = match input.get("id") {
        Some(id) if id.is_string() || id.is_number() => id.clone(),
        _ => Value::Null,
    };
    let jsonrpc = input["jsonrpc"] == "2.0";
    let has_id = input.get("id").is_some();
    let valid_id = input["id"].is_string() || input["id"].is_number();
    let request = jsonrpc && (!has_id || valid_id) && input["method"].is_string();
    let response = jsonrpc
        && has_id
        && (valid_id || input["id"].is_null())
        && input.get("result").is_some() != input.get("error").is_some();
    let admitted = match select_protocol(mcp, &caller, headers, &input, &id) {
        Ok(admitted) => admitted,
        Err(refused) => return refused,
    };
    if !request && !response {
        return refusal(
            StatusCode::OK,
            &id,
            INVALID_REQUEST,
            "Invalid Request",
            Some("InvalidRequest"),
        );
    }
    let initialize = input["method"] == "initialize";
    let has_session = headers.contains_key(SESSION_HEADER);
    if initialize && has_session {
        return refusal(
            StatusCode::BAD_REQUEST,
            &id,
            INVALID_REQUEST,
            "initialize must not include an MCP-Session-Id header",
            Some("InvalidRequest"),
        );
    }
    if !initialize && !has_session && !admitted.sessionless {
        return refusal(
            StatusCode::BAD_REQUEST,
            &id,
            INVALID_REQUEST,
            "MCP-Session-Id header is required; send initialize to start a session",
            Some("InvalidRequest"),
        );
    }
    let Some(method) = input["method"].as_str() else {
        // A client's answer to a request of ours.
        if let (Some(session), Some(answered)) =
            (text(headers, SESSION_HEADER), input["id"].as_str())
        {
            mcp.asked
                .replied(session, answered, input["result"].clone());
        }
        return json_response(StatusCode::ACCEPTED, String::new(), Frame::default());
    };
    if admitted.sessionless && request && !SESSIONLESS_METHODS.contains(&method) {
        return refusal(
            StatusCode::NOT_FOUND,
            &id,
            METHOD_NOT_FOUND,
            &format!("Method not found: {method}"),
            Some("MethodNotFound"),
        );
    }
    let frame = Frame {
        version: (!admitted.sessionless && !initialize).then_some(WITH_SESSION),
    };
    if !has_id {
        return json_response(StatusCode::ACCEPTED, String::new(), frame);
    }
    let params = &input["params"];
    // Only this tool asks a person, over the call's own reply.
    if method == "tools/call"
        && !admitted.sessionless
        && asks(params)
        && let Some(session) = text(headers, SESSION_HEADER)
        && mcp.sessions().elicits.contains(session)
    {
        return streamed(state, mcp, &caller, headers, session, &input, body, frame);
    }
    let client = if admitted.sessionless {
        Client::Again {
            elicits: client_input::elicits(&params["_meta"][CAPABILITIES_META]),
            responses: params["inputResponses"].clone(),
            state: params["requestState"].as_str().map(String::from),
            asked: Mutex::default(),
        }
    } else {
        Client::Unable
    };
    let context = Context {
        state,
        mcp,
        caller: &caller,
        headers,
        sessionless: admitted.sessionless,
        client: &client,
    };
    match answer(&context, method, &input, body).await {
        Answer::Result(result) => json_response(
            StatusCode::OK,
            format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{result}}}"#),
            frame,
        ),
        // As Node, the notice travels ahead of the result on the same reply.
        Answer::Announced(result) => {
            let notice =
                r#"{"jsonrpc":"2.0","method":"notifications/tools/list_changed","params":{}}"#;
            let body = format!(
                "data: {notice}\n\ndata: {{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{result}}}\n\n"
            );
            let mut response = json_response(StatusCode::OK, body, frame);
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/event-stream"),
            );
            response
        }
        Answer::Initialized(result, session) => {
            let mut response = json_response(
                StatusCode::OK,
                format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{result}}}"#),
                Frame {
                    version: Some(WITH_SESSION),
                },
            );
            if let Ok(session) = HeaderValue::from_str(&session) {
                response.headers_mut().insert(SESSION_HEADER, session);
            }
            response
        }
        Answer::Error(code, message) => {
            // A refused initialize opened no session to name.
            let frame = if initialize { Frame::default() } else { frame };
            let body = error_body(&id, code, &message, None, None);
            if method == "subscriptions/listen" || method == "events/stream" {
                let mut response =
                    json_response(StatusCode::OK, format!("data: {body}\n\n"), frame);
                response.headers_mut().insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("text/event-stream"),
                );
                return response;
            }
            json_response(StatusCode::OK, body, frame)
        }
    }
}

enum Answer {
    Result(String),
    /// A result after which the client's tool list has grown.
    Announced(String),
    Initialized(String, String),
    Error(i64, String),
}

struct Context<'a> {
    state: &'a Arc<AppState>,
    mcp: &'a Arc<Mcp>,
    caller: &'a Caller,
    headers: &'a HeaderMap,
    sessionless: bool,
    client: &'a Client,
}

fn asks(params: &Value) -> bool {
    let name = if params["name"] == listing::TOOL_CALL {
        &params["arguments"]["name"]
    } else {
        &params["name"]
    };
    name == "pull_request_create"
}

/// A tool call whose reply carries the questions it asks, then its result.
#[allow(clippy::too_many_arguments)]
fn streamed(
    state: &Arc<AppState>,
    mcp: &Arc<Mcp>,
    caller: &Caller,
    headers: &HeaderMap,
    session: &str,
    input: &Value,
    body: &[u8],
    frame: Frame,
) -> Response {
    let (send, receive) = tokio::sync::mpsc::unbounded_channel::<String>();
    let client = Client::Session {
        session: session.to_string(),
        send: send.clone(),
    };
    let (state, mcp, caller) = (Arc::clone(state), Arc::clone(mcp), caller.clone());
    let (headers, input, body) = (headers.clone(), input.clone(), body.to_vec());
    tokio::spawn(async move {
        let context = Context {
            state: &state,
            mcp: &mcp,
            caller: &caller,
            headers: &headers,
            sessionless: false,
            client: &client,
        };
        let id = &input["id"];
        let message = match call(&context, &input["params"], &body).await {
            Answer::Result(result) | Answer::Announced(result) => {
                format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{result}}}"#)
            }
            Answer::Initialized(..) => return,
            Answer::Error(code, message) => error_body(id, code, &message, None, None),
        };
        let _ = send.send(message);
    });
    // Ends once the call and everything it asked with are done.
    let events = futures_util::stream::unfold(receive, |mut receive| async move {
        let message = receive.recv().await?;
        Some((Ok::<_, Infallible>(format!("data: {message}\n\n")), receive))
    });
    let mut response = json_response(StatusCode::OK, String::new(), frame);
    *response.body_mut() = Body::from_stream(events);
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    response
}

fn invalid_parameters() -> Answer {
    Answer::Error(INVALID_PARAMS, "Invalid method parameters".to_string())
}

fn server_info() -> String {
    format!(r#"{{"name":"Ocean","version":{}}}"#, quoted(SERVER_VERSION))
}

/// A result under MCP 2026-07-28 says who answered and that it is whole.
fn wrapped(context: &Context<'_>, fields: &str, cached: bool) -> String {
    if !context.sessionless {
        return format!("{{{fields}}}");
    }
    let cache = if cached {
        r#""ttlMs":0,"cacheScope":"private","#
    } else {
        ""
    };
    // A failed tool's fields bring their own `_meta`, which this one joins.
    if let Some(rest) = fields.strip_prefix(r#""_meta":{"#) {
        return format!(
            r#"{{"resultType":"complete",{cache}"_meta":{{"{SERVER_INFO_META}":{},{rest}}}"#,
            server_info()
        );
    }
    format!(
        r#"{{"_meta":{{"{SERVER_INFO_META}":{}}},"resultType":"complete",{cache}{fields}}}"#,
        server_info()
    )
}

async fn answer(context: &Context<'_>, method: &str, input: &Value, body: &[u8]) -> Answer {
    let params = &input["params"];
    match method {
        "initialize" => {
            let valid = params["protocolVersion"].is_string()
                && params["capabilities"].is_object()
                && params["clientInfo"]["name"].is_string()
                && params["clientInfo"]["version"].is_string();
            if !valid {
                return invalid_parameters();
            }
            let mut sessions = context.mcp.sessions();
            let session = sessions.open(&context.caller.credential_id);
            if client_input::elicits(&params["capabilities"]) {
                sessions.elicits.insert(session.clone());
            }
            drop(sessions);
            Answer::Initialized(
                format!(
                    r#"{{"protocolVersion":"{WITH_SESSION}","capabilities":{{"logging":{{}},"tools":{{"listChanged":true}},"completions":{{}}}},"serverInfo":{}}}"#,
                    server_info()
                ),
                session,
            )
        }
        "ping" => Answer::Result("{}".to_string()),
        "server/discover" if context.sessionless => Answer::Result(wrapped(
            context,
            &format!(
                r#""supportedVersions":["{WITH_SESSION}","{WITHOUT_SESSION}"],"capabilities":{{"logging":{{}},"completions":{{}},"tools":{{"listChanged":true}}}}"#
            ),
            true,
        )),
        "tools/list" => {
            let tools = listing::listed(
                context.mcp,
                context.caller,
                context.headers,
                context.sessionless,
            );
            Answer::Result(wrapped(
                context,
                &format!(r#""tools":[{}]"#, tools.join(",")),
                true,
            ))
        }
        "tools/call" => call(context, params, body).await,
        "resources/list" => Answer::Result(wrapped(context, r#""resources":[]"#, true)),
        "resources/templates/list" => {
            Answer::Result(wrapped(context, r#""resourceTemplates":[]"#, true))
        }
        "prompts/list" => Answer::Result(wrapped(context, r#""prompts":[]"#, true)),
        "logging/setLevel" => {
            const LEVELS: &[&str] = &[
                "debug",
                "info",
                "notice",
                "warning",
                "error",
                "critical",
                "alert",
                "emergency",
            ];
            match params["level"].as_str() {
                Some(level) if LEVELS.contains(&level) => Answer::Result("{}".to_string()),
                _ => invalid_parameters(),
            }
        }
        "completion/complete" | "resources/read" | "prompts/get" => invalid_parameters(),
        _ => Answer::Error(METHOD_NOT_FOUND, format!("Method not found: {method}")),
    }
}

async fn call(context: &Context<'_>, params: &Value, body: &[u8]) -> Answer {
    let Some(name) = params["name"].as_str() else {
        return invalid_parameters();
    };
    let arguments = match params.get("arguments") {
        None => json!({}),
        Some(arguments) if arguments.is_object() => arguments.clone(),
        Some(_) => return invalid_parameters(),
    };
    // The names as sent, in their order, for what a refusal lists.
    let ordered = serde_json::from_slice::<Ordered>(body)
        .ok()
        .and_then(|message| message.get("params")?.get("arguments").cloned())
        .unwrap_or_else(|| Ordered::Object(Vec::new()));
    if name == listing::TOOL_SEARCH
        && let Some(tool) = offered(context, name)
    {
        if let Err(message) = arguments::check(tool, &ordered) {
            return Answer::Error(INVALID_PARAMS, message);
        }
        let (found, grew) = tools::search::search(&tool_call(context), &arguments);
        let fields = wrapped(context, &reply::written(&found), false);
        return if grew && !context.sessionless {
            Answer::Announced(fields)
        } else {
            Answer::Result(fields)
        };
    }
    let result = if name == listing::TOOL_CALL && offered(context, name).is_some() {
        proxy(context, &arguments, &ordered).await
    } else {
        run(context, name, arguments, &ordered).await
    };
    // A question for a client without a session is this call's answer.
    if let Client::Again { asked, .. } = context.client
        && let Some(asked) = lock(asked).take()
    {
        return Answer::Result(format!(
            r#"{{"_meta":{{"{SERVER_INFO_META}":{}}},"resultType":"input_required","inputRequests":{},"requestState":{}}}"#,
            server_info(),
            asked["inputRequests"],
            asked["requestState"]
        ));
    }
    match result {
        Ok(fields) => Answer::Result(wrapped(context, &fields, false)),
        Err(message) => Answer::Error(INVALID_PARAMS, message),
    }
}

fn offered(context: &Context<'_>, name: &str) -> Option<&'static catalog::Tool> {
    catalog::find(name).filter(|tool| {
        tools::implemented(name) && listing::offered(context.mcp, context.caller, tool)
    })
}

fn tool_call<'a>(context: &Context<'a>) -> tools::Call<'a> {
    tools::Call {
        state: context.state,
        mcp: context.mcp,
        caller: context.caller,
        headers: context.headers,
        client: context.client,
    }
}

/// One tool's result fields, or why the call itself is refused.
async fn run(
    context: &Context<'_>,
    name: &str,
    arguments: Value,
    ordered: &Ordered,
) -> Result<String, String> {
    let tool = offered(context, name).ok_or_else(|| format!("Tool '{name}' not found"))?;
    if tools::runs_in_a_helper(name) {
        let fields = tools::in_helper(&tool_call(context), name, &ordered.to_text()).await;
        // A helper answers with the reply's members; a refusal has no page.
        if name == "html_render"
            && let Ok(fields) = &fields
            && let Ok(mut reply) = serde_json::from_str::<Value>(&format!("{{{fields}}}"))
            && !reply["structuredContent"]["htmlRender"].is_null()
        {
            keep(context, name, arguments, reply["structuredContent"].take());
        }
        return fields;
    }
    let (mut arguments, mut ordered) = (arguments, ordered.clone());
    arguments::read_written_target(tool, &mut arguments, &mut ordered);
    arguments::check(tool, &ordered)?;
    let input = (name == "send_to_user").then(|| arguments.clone());
    let outcome = tools::call(&tool_call(context), tool, arguments).await;
    if let (Some(input), Ok(result)) = (input, &outcome) {
        keep(context, name, input, result.clone());
    }
    Ok(reply::fields(tool, outcome))
}

fn keep(context: &Context<'_>, name: &str, input: Value, result: Value) {
    context
        .mcp
        .keep(&context.caller.thread_id, name, input, result);
}

/// `tool_call`: any tool by name, for a client whose tool list is fixed.
async fn proxy(
    context: &Context<'_>,
    arguments: &Value,
    ordered: &Ordered,
) -> Result<String, String> {
    if let Ordered::Object(fields) = ordered {
        let unknown: Vec<&str> = fields
            .iter()
            .map(|(key, _)| key.as_str())
            .filter(|key| !matches!(*key, "name" | "arguments" | "toolSummary"))
            .collect();
        if !unknown.is_empty() {
            return Err(arguments::unknown_arguments(
                &unknown,
                &["name", "arguments"],
            ));
        }
    }
    let name = arguments["name"]
        .as_str()
        .map(str::trim)
        .unwrap_or_default();
    if name.is_empty() {
        return Err("name is required.".to_string());
    }
    if name == listing::TOOL_CALL || name == listing::TOOL_SEARCH {
        return Err(format!("Cannot invoke '{name}' via tool_call."));
    }
    let mut inner = match arguments.get("arguments") {
        None => json!({}),
        Some(inner) if inner.is_object() => inner.clone(),
        Some(_) => return Err("arguments must be a JSON object.".to_string()),
    };
    let mut sent = ordered
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| Ordered::Object(Vec::new()));
    let schema = offered(context, name).map(|tool| &tool.input);
    // Antigravity has models add `toolSummary` to every call; a tool that does
    // not declare it must not refuse it.
    let declared = schema
        .and_then(|schema| schema.get("properties")?.get("toolSummary"))
        .is_some();
    if !declared {
        if let Some(fields) = inner.as_object_mut() {
            fields.remove("toolSummary");
        }
        if let Ordered::Object(fields) = &mut sent {
            fields.retain(|(key, _)| key != "toolSummary");
        }
    }
    match (run(context, name, inner, &sent).await, schema) {
        // A refused call is answered with what the tool takes.
        (Err(message), Some(schema)) => Ok(format!(
            r#""content":[{{"type":"text","text":{}}}],"isError":true"#,
            Value::from(format!(
                "{message}\nExpected inputSchema: {}",
                schema.to_text()
            ))
        )),
        (result, _) => result,
    }
}
