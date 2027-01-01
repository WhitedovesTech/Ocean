//! `acp-mcp-bridge` and `acp-mcp-call`, as Node's `AcpMcpStdioBridge`: the way
//! an ACP agent without HTTP MCP, or its shell, reaches Ocean's tools.

use std::{
    collections::HashMap,
    io::{BufRead as _, Read as _, Write as _},
    sync::{Arc, Mutex},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use tokio::{sync::watch, task::JoinSet};

const PROTOCOL_VERSION: &str = "2025-06-18";
const EXPOSURE_HEADER: &str = "ocean-tool-exposure";

/// Runs the subcommand the program was started with and exits; returns when it
/// was started for something else.
pub async fn answer_acp_mcp_command() {
    let mut arguments = std::env::args().skip(1);
    let command = arguments.next().unwrap_or_default();
    if command != "acp-mcp-bridge" && command != "acp-mcp-call" {
        return;
    }
    let arguments: Vec<String> = arguments.collect();
    std::process::exit(run(&command, &arguments).await);
}

fn fail(code: i32, message: &str) -> i32 {
    let _ = writeln!(std::io::stderr(), "{message}");
    code
}

async fn run(command: &str, arguments: &[String]) -> i32 {
    let (Ok(endpoint), Ok(authorization)) = (
        std::env::var("OCEAN_ACP_MCP_ENDPOINT"),
        std::env::var("OCEAN_ACP_MCP_AUTHORIZATION"),
    ) else {
        return fail(
            2,
            &format!("{command} requires OCEAN_ACP_MCP_ENDPOINT and OCEAN_ACP_MCP_AUTHORIZATION."),
        );
    };
    // The endpoint is this machine's own server.
    let Ok(client) = reqwest::Client::builder().no_proxy().build() else {
        return fail(1, &format!("{command} could not start an HTTP client."));
    };
    let target = Target {
        client,
        endpoint,
        authorization,
        exposure: std::env::var("OCEAN_ACP_MCP_TOOL_EXPOSURE")
            .ok()
            .filter(|mode| matches!(mode.as_str(), "deferred" | "deferred-proxy")),
    };
    if command == "acp-mcp-bridge" {
        relay(Arc::new(target)).await;
        return 0;
    }
    let [tool, given, ..] = arguments else {
        return fail(
            2,
            "acp-mcp-call requires <tool> and <arguments-json>, or - to read it from stdin.",
        );
    };
    // Windows PowerShell 5.1 strips the quotes from JSON passed as an argument.
    let given = if given == "-" {
        let mut text = String::new();
        if std::io::stdin().read_to_string(&mut text).is_err() {
            return fail(2, "acp-mcp-call arguments must be valid JSON.");
        }
        text
    } else {
        given.clone()
    };
    match serde_json::from_str::<Value>(&given) {
        Ok(parsed) if parsed.is_object() => call(&target, tool, parsed).await,
        Ok(_) => fail(2, "acp-mcp-call arguments must be a JSON object."),
        Err(_) => fail(2, "acp-mcp-call arguments must be valid JSON."),
    }
}

struct Target {
    client: reqwest::Client,
    endpoint: String,
    authorization: String,
    exposure: Option<String>,
}

impl Target {
    fn post(
        &self,
        body: String,
        session: Option<&str>,
        protocol: Option<&str>,
    ) -> reqwest::RequestBuilder {
        let mut request = self
            .client
            .post(&self.endpoint)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .header("authorization", &self.authorization)
            .body(body);
        if let Some(exposure) = &self.exposure {
            request = request.header(EXPOSURE_HEADER, exposure);
        }
        if let Some(session) = session {
            request = request.header("mcp-session-id", session);
        }
        if let Some(protocol) = protocol {
            request = request.header("mcp-protocol-version", protocol);
        }
        request
    }
}

/// The JSON-RPC messages of a reply, one JSON value or a stream of events.
async fn payloads(
    mut response: reqwest::Response,
    mut each: impl FnMut(Value),
) -> Result<(), String> {
    let events = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("text/event-stream"));
    let mut pending = Vec::new();
    let mut data = String::new();
    loop {
        let chunk = response.chunk().await.map_err(|error| error.to_string())?;
        let done = chunk.is_none();
        pending.extend_from_slice(chunk.as_deref().unwrap_or_default());
        if !events {
            if done {
                if let Ok(value) = serde_json::from_slice(&pending) {
                    each(value);
                }
                return Ok(());
            }
            continue;
        }
        while let Some(end) = pending.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = pending.drain(..=end).collect();
            let line = String::from_utf8_lossy(&line);
            let line = line.trim_end_matches(['\n', '\r']);
            if let Some(more) = line.strip_prefix("data:") {
                if !data.is_empty() {
                    data.push('\n');
                }
                data.push_str(more.strip_prefix(' ').unwrap_or(more));
            } else if line.is_empty()
                && let Ok(value) = serde_json::from_str(&std::mem::take(&mut data))
            {
                each(value);
            }
        }
        if done {
            if let Ok(value) = serde_json::from_str(&data) {
                each(value);
            }
            return Ok(());
        }
    }
}

/// A 2026-07-28 request names its protocol itself.
fn claimed_protocol(message: &Value) -> Option<&str> {
    message["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"]
        .as_str()
        .filter(|version| !version.is_empty())
}

fn header_value(value: &str) -> String {
    let plain = value.bytes().all(|byte| (0x20..=0x7e).contains(&byte))
        && value.trim() == value
        && !(value.starts_with("=?base64?") && value.ends_with("?="));
    if plain {
        value.to_string()
    } else {
        format!("=?base64?{}?=", STANDARD.encode(value))
    }
}

/// The 2026-07-28 transport requires `Mcp-Method`, and `Mcp-Name` for a named
/// target.
fn routed(request: reqwest::RequestBuilder, message: &Value) -> reqwest::RequestBuilder {
    let Some(method) = message["method"].as_str() else {
        return request;
    };
    let request = request.header("mcp-method", method);
    let named = matches!(method, "tools/call" | "prompts/get" | "resources/read");
    let key = if method == "resources/read" {
        "uri"
    } else {
        "name"
    };
    match message["params"][key].as_str() {
        Some(target) if named => request.header("mcp-name", header_value(target)),
        _ => request,
    }
}

fn emit(message: &Value) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{message}");
    let _ = out.flush();
}

fn emit_error(id: &Value, message: &str, code: i64) {
    emit(&json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } }));
}

#[derive(Default)]
struct Session {
    id: Option<String>,
    protocol: Option<String>,
    generation: u64,
}

async fn forward(target: Arc<Target>, session: Arc<Mutex<Session>>, line: String, message: Value) {
    let (generation, id, protocol) = {
        let Ok(mut session) = session.lock() else {
            return;
        };
        // MCP rejects `initialize` carrying an earlier session's id.
        if message["method"] == "initialize" {
            session.generation += 1;
            session.id = None;
            session.protocol = None;
        }
        (
            session.generation,
            session.id.clone(),
            claimed_protocol(&message)
                .map(String::from)
                .or_else(|| session.protocol.clone()),
        )
    };
    let request = routed(
        target.post(line, id.as_deref(), protocol.as_deref()),
        &message,
    );
    let request_id = message.get("id").cloned();
    let failed = |reason: &str| {
        if let Some(id) = &request_id {
            emit_error(
                id,
                &format!("Ocean MCP bridge request failed: {reason}"),
                -32603,
            );
        }
    };
    let response = match request.send().await {
        Ok(response) => response,
        Err(error) => return failed(&error.to_string()),
    };
    if let Ok(mut session) = session.lock()
        && session.generation == generation
        && let Some(id) = response
            .headers()
            .get("mcp-session-id")
            .and_then(|value| value.to_str().ok())
    {
        session.id = Some(id.to_string());
    }
    if !response.status().is_success() {
        if let Some(id) = &request_id {
            let status = response.status().as_u16();
            emit_error(
                id,
                &format!("Ocean MCP endpoint responded with HTTP {status}."),
                -32603,
            );
        }
        return;
    }
    let outcome = payloads(response, |payload| {
        let entries = match payload {
            Value::Array(entries) => entries,
            one => vec![one],
        };
        for entry in entries {
            if let Some(version) = entry["result"]["protocolVersion"].as_str()
                && !version.is_empty()
                && let Ok(mut session) = session.lock()
                && session.generation == generation
            {
                session.protocol = Some(version.to_string());
            }
            emit(&entry);
        }
    })
    .await;
    if let Err(error) = outcome {
        failed(&error);
    }
}

/// Relays stdin's JSON-RPC lines to the endpoint until stdin closes.
async fn relay(target: Arc<Target>) {
    let (lines, mut incoming) = tokio::sync::mpsc::channel::<String>(64);
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            if lines.blocking_send(line).is_err() {
                break;
            }
        }
    });
    let session = Arc::new(Mutex::new(Session::default()));
    let mut running = JoinSet::new();
    // A 2026-07-28 request is cancelled by closing its HTTP stream.
    let mut cancellable = HashMap::new();
    // Only the handshake is ordered: a reply stream must not hold others back.
    let (settled, settled_seen) = watch::channel(0u64);
    let settled = Arc::new(settled);
    let mut barrier = 0u64;
    while let Some(line) = incoming.recv().await {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            emit_error(&Value::Null, "Parse error", -32700);
            continue;
        };
        if !message.is_object() {
            continue;
        }
        let method = message["method"].as_str().unwrap_or_default();
        if method == "notifications/cancelled"
            && let Some(running) = cancellable.remove(&message["params"]["requestId"].to_string())
        {
            let running: tokio::task::AbortHandle = running;
            running.abort();
            continue;
        }
        let response = message.get("id").is_some()
            && (message.get("result").is_some() || message.get("error").is_some());
        let handshake = matches!(method, "initialize" | "notifications/initialized");
        let waits_for = if response { 0 } else { barrier };
        let gate = handshake.then(|| {
            barrier += 1;
            barrier
        });
        let claimed = claimed_protocol(&message).map(|_| message["id"].to_string());
        let (target, session) = (Arc::clone(&target), Arc::clone(&session));
        let (mut seen, settled) = (settled_seen.clone(), Arc::clone(&settled));
        let task = running.spawn(async move {
            let _ = seen.wait_for(|step| *step >= waits_for).await;
            forward(target, session, line, message).await;
            if let Some(step) = gate {
                settled.send_replace(step);
            }
        });
        if let Some(id) = claimed {
            cancellable.insert(id, task);
        }
        while running.try_join_next().is_some() {}
    }
    while running.join_next().await.is_some() {}
}

/// One tool call on a session of its own, for an agent's terminal.
async fn call(target: &Target, tool: &str, arguments: Value) -> i32 {
    let mut session: Option<String> = None;
    let mut protocol: Option<String> = None;
    let mut ids = 0u64;
    let mut request = async |method: &str, params: Option<Value>, answered: bool| {
        let mut message = json!({ "jsonrpc": "2.0" });
        let id = format!("ocean-cli-{ids}");
        if answered {
            message["id"] = json!(id);
            ids += 1;
        }
        message["method"] = json!(method);
        if let Some(params) = params {
            message["params"] = params;
        }
        let response = target
            .post(message.to_string(), session.as_deref(), protocol.as_deref())
            .send()
            .await
            .map_err(|error| (error.to_string(), None))?;
        if let Some(value) = response
            .headers()
            .get("mcp-session-id")
            .and_then(|value| value.to_str().ok())
        {
            session = Some(value.to_string());
        }
        if !response.status().is_success() {
            let status = response.status().as_u16();
            return Err((
                format!("Ocean MCP endpoint responded with HTTP {status}."),
                None,
            ));
        }
        let mut reply = None;
        payloads(response, |payload| {
            if let Some(version) = payload["result"]["protocolVersion"].as_str() {
                protocol = Some(version.to_string());
            }
            if payload["id"] == json!(id) {
                reply = Some(payload);
            }
        })
        .await
        .map_err(|error| (error, None))?;
        if !answered {
            return Ok(Value::Null);
        }
        match reply {
            Some(reply) if reply.get("error").is_none() => Ok(reply["result"].clone()),
            Some(reply) => Err((
                format!("Ocean MCP {method} failed: {}", reply["error"]),
                Some(reply["error"].clone()),
            )),
            None => Err((format!("Ocean MCP {method} failed."), None)),
        }
    };
    let outcome = async {
        request(
            "initialize",
            Some(json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": { "name": "ocean-acp-cli", "version": "0.0.0" },
            })),
            true,
        )
        .await?;
        request("notifications/initialized", None, false).await?;
        request(
            "tools/call",
            Some(json!({ "name": tool, "arguments": arguments })),
            true,
        )
        .await
    }
    .await;
    if let Some(session) = &session {
        let mut end = target
            .client
            .delete(&target.endpoint)
            .header("authorization", &target.authorization)
            .header("mcp-session-id", session);
        if let Some(protocol) = &protocol {
            end = end.header("mcp-protocol-version", protocol);
        }
        let _ = end.send().await;
    }
    match outcome {
        Err((message, rpc_error)) => {
            // Effect's MCP server words an unknown or hidden tool this way.
            let missing = rpc_error.is_some_and(|error| {
                error["code"] == -32602 && error["message"] == format!("Tool '{tool}' not found")
            });
            if missing {
                fail(
                    1,
                    &format!(
                        "acp-mcp-call: Tool '{tool}' not found. This command reaches only Ocean's own tools; tools of other MCP servers are not served here."
                    ),
                )
            } else {
                let line = message.split_whitespace().collect::<Vec<_>>().join(" ");
                fail(1, &format!("acp-mcp-call {tool} failed: {line}"))
            }
        }
        Ok(mut result) => {
            // A terminal sees both fields, so the text that repeats one goes.
            if let Some(structured) = result.get("structuredContent").map(Value::to_string)
                && let Some(content) = result["content"].as_array_mut()
            {
                content.retain(|part| {
                    !(part["type"] == "text" && part["text"].as_str() == Some(&structured))
                });
            }
            emit(&result);
            0
        }
    }
}
