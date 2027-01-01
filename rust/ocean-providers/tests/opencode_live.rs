//! End-to-end tests for `OpenCodeSession` against a fake OpenCode 2 HTTP/SSE server,
//! plus replay of real `opencode2_*` fixture transcripts.

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use ocean_providers::{
    live::{Hooks, LiveSession, McpSessions, SessionEvent, env::Environment},
    opencode::{
        OpenCodeInstance, OpenCodeServerConfig,
        http::SseStreamEvent,
        translator::{ActiveTurnState, translate_stream_event},
    },
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{mpsc, watch},
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[derive(Default)]
struct ServerState {
    requests: Vec<(String, String, String)>,
    sse_tx: Option<mpsc::UnboundedSender<Value>>,
}

async fn read_http_request(stream: &mut TcpStream) -> std::io::Result<(String, String, String)> {
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut buf).await?;
        if n == 0 {
            return Ok(("".into(), "".into(), "".into()));
        }
        raw.extend_from_slice(&buf[..n]);
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8_lossy(&raw[..header_end]).into_owned();
    let first_line = head.lines().next().unwrap_or("");
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("").to_string();
    let content_length = head
        .lines()
        .find_map(|line| {
            let (k, v) = line.split_once(':')?;
            k.eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    let mut body = raw[header_end..].to_vec();
    while body.len() < content_length {
        let n = stream.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&buf[..n]);
    }
    body.truncate(content_length);
    Ok((method, target, String::from_utf8_lossy(&body).into_owned()))
}

async fn write_json(stream: &mut TcpStream, status: &str, body: &Value) -> std::io::Result<()> {
    let payload = serde_json::to_vec(body).unwrap_or_default();
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    stream.write_all(resp.as_bytes()).await?;
    stream.write_all(&payload).await?;
    stream.flush().await
}

async fn start_fake_opencode()
-> std::io::Result<(String, Arc<Mutex<ServerState>>, watch::Sender<bool>)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let url = format!("http://{addr}");
    let state = Arc::new(Mutex::new(ServerState::default()));
    let srv_state = Arc::clone(&state);
    let (stop_tx, mut stop_rx) = watch::channel(false);

    tokio::spawn(async move {
        loop {
            let accepted = tokio::select! {
                res = listener.accept() => match res {
                    Ok(pair) => pair,
                    Err(_) => break,
                },
                _ = stop_rx.changed() => break,
            };
            let (mut stream, _) = accepted;
            let st = Arc::clone(&srv_state);
            tokio::spawn(async move {
                let Ok((method, target, body)) = read_http_request(&mut stream).await else {
                    return;
                };
                if method.is_empty() {
                    return;
                }
                let path = target.split('?').next().unwrap_or(&target).to_string();
                if let Ok(mut guard) = st.lock() {
                    guard
                        .requests
                        .push((method.clone(), path.clone(), body.clone()));
                }
                if path == "/api/event" {
                    let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
                    if let Ok(mut guard) = st.lock() {
                        guard.sse_tx = Some(tx);
                    }
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\n\r\n",
                        )
                        .await;
                    let _ = stream
                        .write_all(b"data: {\"type\":\"server.connected\",\"data\":{}}\n\n")
                        .await;
                    let _ = stream.flush().await;
                    while let Some(ev) = rx.recv().await {
                        let line = format!(
                            "data: {}\n\n",
                            serde_json::to_string(&ev).unwrap_or_default()
                        );
                        if stream.write_all(line.as_bytes()).await.is_err() {
                            break;
                        }
                        let _ = stream.flush().await;
                    }
                    return;
                }
                match (method.as_str(), path.as_str()) {
                    ("GET", "/api/info") => {
                        let _ = write_json(&mut stream, "200 OK", &json!({ "version": "2.0.18" }))
                            .await;
                    }
                    ("GET", "/api/model") => {
                        let _ = write_json(
                            &mut stream,
                            "200 OK",
                            &json!({
                                "data": [{
                                    "id": "space-bunny-free",
                                    "providerID": "opencode",
                                    "name": "Space Bunny Free",
                                    "variants": [{ "id": "high" }],
                                    "limit": { "context": 1048576, "input": 524288, "output": 524288 }
                                }]
                            }),
                        )
                        .await;
                    }
                    ("GET", "/api/provider") => {
                        let _ = write_json(
                            &mut stream,
                            "200 OK",
                            &json!({ "data": [{ "id": "opencode", "name": "OpenCode" }] }),
                        )
                        .await;
                    }
                    ("GET", "/api/model/default") => {
                        let _ = write_json(
                            &mut stream,
                            "200 OK",
                            &json!({ "data": { "providerID": "opencode", "id": "space-bunny-free" } }),
                        )
                        .await;
                    }
                    ("POST", "/api/session") => {
                        let _ = write_json(
                            &mut stream,
                            "200 OK",
                            &json!({ "data": { "id": "ses_fake_1", "title": "test" } }),
                        )
                        .await;
                    }
                    ("GET", "/api/session/ses_fake_1") => {
                        let _ = write_json(
                            &mut stream,
                            "200 OK",
                            &json!({ "data": { "id": "ses_fake_1" } }),
                        )
                        .await;
                    }
                    ("PUT", p) if p.contains("/instructions/entries/ocean") => {
                        let _ = stream
                            .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                            .await;
                    }
                    ("PATCH", "/api/session/ses_fake_1") => {
                        let _ = write_json(
                            &mut stream,
                            "200 OK",
                            &json!({ "data": { "id": "ses_fake_1" } }),
                        )
                        .await;
                    }
                    ("POST", "/api/session/ses_fake_1/prompt") => {
                        let _ = write_json(
                            &mut stream,
                            "200 OK",
                            &json!({ "data": { "id": "msg_u1" } }),
                        )
                        .await;
                    }
                    ("POST", "/api/session/ses_fake_1/model") => {
                        let _ = stream
                            .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                            .await;
                    }
                    ("POST", "/api/session/ses_fake_1/interrupt") => {
                        let _ = stream
                            .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                            .await;
                    }
                    ("POST", "/api/session/ses_fake_1/synthetic") => {
                        let _ = write_json(
                            &mut stream,
                            "200 OK",
                            &json!({ "data": { "id": "msg_s1" } }),
                        )
                        .await;
                    }
                    ("POST", p) if p.contains("/permission/") && p.ends_with("/reply") => {
                        let _ = stream
                            .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                            .await;
                    }
                    ("POST", p) if p.contains("/form/") && p.ends_with("/reply") => {
                        let _ = stream
                            .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                            .await;
                    }
                    ("PUT", p) if p.starts_with("/api/experimental/mcp/") => {
                        let _ = write_json(&mut stream, "200 OK", &json!({ "ok": true })).await;
                    }
                    ("POST", p)
                        if p.starts_with("/api/experimental/mcp/") && p.ends_with("/connect") =>
                    {
                        let _ = write_json(&mut stream, "200 OK", &json!({ "ok": true })).await;
                    }
                    ("DELETE", p) if p.starts_with("/api/experimental/mcp/") => {
                        let _ = stream
                            .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                            .await;
                    }
                    ("GET", p) if p.starts_with("/api/session/ses_fake_1/message/") => {
                        let _ = write_json(
                            &mut stream,
                            "200 OK",
                            &json!({ "data": { "id": "msg_2", "type": "user" } }),
                        )
                        .await;
                    }
                    ("POST", "/api/session/ses_fake_1/fork") => {
                        let _ = write_json(
                            &mut stream,
                            "200 OK",
                            &json!({ "data": { "id": "ses_fork_1", "location": { "directory": "/work" } } }),
                        )
                        .await;
                    }
                    ("PATCH", "/api/session/ses_fork_1") => {
                        let _ = write_json(
                            &mut stream,
                            "200 OK",
                            &json!({ "data": { "id": "ses_fork_1" } }),
                        )
                        .await;
                    }
                    ("POST", "/api/session/ses_fork_1/move") => {
                        let _ = write_json(
                            &mut stream,
                            "200 OK",
                            &json!({ "data": { "id": "ses_fork_1" } }),
                        )
                        .await;
                    }
                    _ => {
                        let _ = write_json(&mut stream, "404 Not Found", &json!({ "error": path }))
                            .await;
                    }
                }
            });
        }
    });

    Ok((url, state, stop_tx))
}

/// Node's budget is ten minutes, so no comparison can wait it out.
#[tokio::test]
async fn fails_a_turn_whose_provider_keeps_retrying() -> TestResult {
    let (url, state, stop_tx) = start_fake_opencode().await?;
    let cfg = OpenCodeServerConfig {
        binary_path: String::new(),
        server_url: url,
        server_password: "secret".into(),
        directory: "/work".into(),
        host_environment: Environment::new(),
        instance_environment: Vec::new(),
        disable_background_compaction: false,
    };
    let mut hooks = Hooks::default();
    hooks.limits.retry_budget = Duration::from_millis(50);
    let instance = OpenCodeInstance::new(cfg, "opencode".into(), hooks);
    let (session, mut rx) = instance
        .open(&json!({ "providerSessionId": "ps-retry", "runtimePolicy": { "cwd": "/work" } }))
        .await?;
    wait_for_sse(&state).await;
    let model = json!({ "instanceId": "opencode", "model": "opencode/space-bunny-free" });
    let thread = session
        .ensure_thread(&json!({
            "threadId": "thread-retry",
            "modelSelection": model,
            "runtimePolicy": { "cwd": "/work", "runtimeMode": "full-access" },
        }))
        .await?;
    session
        .start_turn(&json!({
            "threadId": "thread-retry",
            "runId": "run-retry",
            "rootNodeId": "node-retry",
            "providerThread": thread,
            "message": { "text": "go", "attachments": [] },
            "modelSelection": model,
        }))
        .await?;
    push_sse(
        &state,
        json!({
            "type": "session.retry.scheduled",
            "data": {
                "sessionID": thread["nativeThreadRef"]["nativeId"],
                "assistantMessageID": "msg_retry",
                "attempt": 2,
                "at": 0,
                "error": { "type": "provider.overloaded", "message": "made-up overload" }
            }
        }),
    );
    let ended = recv_until(&mut rx, |e| e["type"] == "turn.terminal")
        .await
        .ok_or("the turn was not ended")?;
    assert_eq!(ended["status"], "failed");
    assert!(ended["failure"]["retryable"].is_null());

    session.close().await?;
    let _ = stop_tx.send(true);
    Ok(())
}

fn push_sse(state: &Arc<Mutex<ServerState>>, event: Value) {
    if let Ok(guard) = state.lock()
        && let Some(tx) = &guard.sse_tx
    {
        let _ = tx.send(event);
    }
}

async fn wait_for_sse(state: &Arc<Mutex<ServerState>>) {
    for _ in 0..50 {
        if state.lock().ok().is_some_and(|g| g.sse_tx.is_some()) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn recv_until(
    rx: &mut mpsc::Receiver<SessionEvent>,
    pred: impl Fn(&Value) -> bool,
) -> Option<Value> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(250), rx.recv()).await {
            Ok(Some(SessionEvent::Provider(ev))) => {
                if pred(&ev) {
                    return Some(ev);
                }
            }
            Ok(Some(_)) => {}
            Ok(None) => return None,
            Err(_) => {}
        }
    }
    None
}

#[tokio::test]
async fn live_opencode_lifecycle_tools_approvals_questions_interrupt_and_models() -> TestResult {
    let (url, srv_state, stop_srv) = start_fake_opencode().await?;
    let hooks = Hooks {
        clock: Arc::new(|| 1_700_000_000_000),
        uuid: Arc::new(|| "00000000-0000-4000-8000-000000000001".into()),
        ..Hooks::default()
    };
    let inst = OpenCodeInstance::new(
        OpenCodeServerConfig {
            binary_path: String::new(),
            server_url: url,
            server_password: "secret".into(),
            directory: ".".into(),
            host_environment: Environment::new(),
            instance_environment: Vec::new(),
            disable_background_compaction: false,
        },
        "opencode".into(),
        hooks,
    );
    let (session, mut rx) = inst
        .open(&json!({ "runtimePolicy": { "cwd": "." } }))
        .await?;
    wait_for_sse(&srv_state).await;

    let models = session.models();
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].id, "space-bunny-free");
    assert!(models[0].is_default);

    let pt = session
        .ensure_thread(&json!({
            "threadId": "thread-1",
            "modelSelection": { "model": "opencode/space-bunny-free", "options": [{ "id": "variant", "value": "high" }] },
            "runtimePolicy": { "cwd": ".", "runtimeMode": "approval-required" }
        }))
        .await?;
    assert_eq!(pt["nativeThreadRef"]["nativeId"], "ses_fake_1");
    session
        .set_thread_title(&json!({ "title": "My Thread" }))
        .await?;

    session
        .start_turn(&json!({
            "threadId": "thread-1",
            "runId": "run-1",
            "rootNodeId": "root-1",
            "providerThread": pt,
            "modelSelection": { "model": "opencode/space-bunny-free" },
            "message": { "text": "hello" }
        }))
        .await?;

    push_sse(
        &srv_state,
        json!({
            "type": "session.step.started",
            "data": { "model": { "providerID": "opencode", "id": "space-bunny-free" } }
        }),
    );
    push_sse(
        &srv_state,
        json!({
            "type": "session.text.delta",
            "data": { "assistantMessageID": "m1", "ordinal": 0, "delta": "hi " }
        }),
    );
    push_sse(
        &srv_state,
        json!({
            "type": "session.tool.input.started",
            "data": { "id": "tc1", "name": "shell" }
        }),
    );
    push_sse(
        &srv_state,
        json!({
            "type": "session.tool.called",
            "data": { "id": "tc1", "input": { "command": "echo hi" } }
        }),
    );
    push_sse(
        &srv_state,
        json!({
            "type": "permission.asked",
            "data": {
                "id": "per_1",
                "sessionID": "ses_fake_1",
                "action": "shell",
                "resources": ["echo hi"],
                "save": ["echo *"],
                "source": { "id": "tc1" }
            }
        }),
    );

    let perm_ev = recv_until(&mut rx, |e| {
        e["type"] == "runtime_request.updated" && e["runtimeRequest"]["status"] == "pending"
    })
    .await
    .ok_or("missing permission.asked event")?;
    let perm_id = perm_ev["runtimeRequest"]["id"]
        .as_str()
        .ok_or("missing perm request id")?
        .to_string();
    session
        .respond_to_request(&json!({ "requestId": perm_id, "decision": "decline" }))
        .await?;

    push_sse(
        &srv_state,
        json!({
            "type": "form.created",
            "data": {
                "form": {
                    "id": "frm_1",
                    "sessionID": "ses_fake_1",
                    "fields": [{
                        "key": "q0",
                        "title": "Color",
                        "description": "Pick a color",
                        "type": "string",
                        "options": [{ "value": "red", "label": "Red" }, { "value": "blue", "label": "Blue" }],
                        "custom": true
                    }]
                }
            }
        }),
    );
    let form_ev = recv_until(&mut rx, |e| {
        e["type"] == "runtime_request.updated"
            && e["runtimeRequest"]["kind"] == "user_input"
            && e["runtimeRequest"]["status"] == "pending"
    })
    .await
    .ok_or("missing form.created event")?;
    let form_id = form_ev["runtimeRequest"]["id"]
        .as_str()
        .ok_or("missing form request id")?
        .to_string();
    session
        .respond_to_request(&json!({ "requestId": form_id, "answers": { "q0": "blue" } }))
        .await?;

    push_sse(
        &srv_state,
        json!({
            "type": "session.tool.success",
            "data": { "id": "tc1", "content": [{ "type": "text", "text": "hi\n" }], "metadata": { "exit": 0 } }
        }),
    );
    push_sse(
        &srv_state,
        json!({
            "type": "session.text.ended",
            "data": { "assistantMessageID": "m1", "ordinal": 0, "text": "hi done" }
        }),
    );
    push_sse(
        &srv_state,
        json!({
            "type": "session.step.ended",
            "data": { "tokens": { "input": 10, "output": 5, "reasoning": 0, "cache": { "read": 2, "write": 0 } } }
        }),
    );
    push_sse(
        &srv_state,
        json!({ "type": "session.execution.succeeded", "data": {} }),
    );

    let done_ev = recv_until(&mut rx, |e| {
        e["type"] == "provider_turn.updated" && e["providerTurn"]["status"] == "completed"
    })
    .await
    .ok_or("missing completed turn event")?;
    assert_eq!(
        done_ev["providerTurn"]["turnTokenUsage"]["usageStatus"],
        "complete"
    );
    assert_eq!(done_ev["providerTurn"]["turnTokenUsage"]["inputTokens"], 12);

    // Resume + interrupt + rate limit error.
    let resumed = session
        .resume_thread(&json!({ "providerThread": pt }))
        .await?;
    assert_eq!(resumed["status"], "idle");
    session
        .start_turn(&json!({
            "threadId": "thread-1",
            "runId": "run-2",
            "rootNodeId": "root-2",
            "providerThread": resumed,
            "message": { "text": "wait" }
        }))
        .await?;
    session.interrupt_turn(&json!({})).await?;
    push_sse(
        &srv_state,
        json!({ "type": "session.execution.interrupted", "data": {} }),
    );
    let int_ev = recv_until(&mut rx, |e| {
        e["type"] == "provider_turn.updated" && e["providerTurn"]["status"] == "interrupted"
    })
    .await
    .ok_or("missing interrupted event")?;
    assert_eq!(int_ev["providerTurn"]["status"], "interrupted");

    session.close().await?;
    let _ = stop_srv.send(true);

    let reqs = srv_state
        .lock()
        .map(|g| g.requests.clone())
        .unwrap_or_default();
    assert!(
        reqs.iter()
            .any(|(_, p, _)| p == "/api/session/ses_fake_1/synthetic")
    );
    assert!(
        reqs.iter()
            .any(|(_, p, _)| p == "/api/session/ses_fake_1/permission/per_1/reply")
    );
    assert!(
        reqs.iter()
            .any(|(_, p, _)| p == "/api/session/ses_fake_1/form/frm_1/reply")
    );
    assert!(
        reqs.iter()
            .any(|(_, p, _)| p == "/api/session/ses_fake_1/interrupt")
    );
    Ok(())
}

type FixtureReplay = (Vec<Value>, Option<&'static str>);

fn replay_fixture_events(fixture_name: &str) -> Result<FixtureReplay, Box<dyn std::error::Error>> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../apps/server/testkit/fixtures")
        .join(fixture_name)
        .join("opencode_transcript.ndjson");
    let raw = std::fs::read_to_string(&path)?;
    let mut turn = ActiveTurnState::new(
        "thread-1".into(),
        Some("run-1".into()),
        "root-1".into(),
        "provider-thread:opencode:ses_1".into(),
        "provider-turn:opencode:turn-1".into(),
        "2026-09-28T00:00:00.000Z".into(),
        Some(524_288),
    );
    let mut pending = HashMap::new();
    let mut emitted = Vec::new();
    let mut terminal = None;
    for line in raw.lines() {
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if entry["type"] != "emit_inbound" {
            continue;
        }
        if entry["frame"]["type"] != "sdk.event" {
            continue;
        }
        let ev = entry["frame"]["event"].clone();
        let (batch, done) = translate_stream_event(
            &SseStreamEvent::Event(ev),
            &mut turn,
            &mut pending,
            &|| "00000000-0000-4000-8000-000000000001".into(),
            "2026-09-28T00:00:01.000Z",
        );
        emitted.extend(batch);
        if done.is_some() {
            terminal = done;
        }
    }
    Ok((emitted, terminal))
}

#[test]
fn replays_opencode2_simple_permission_and_question_recordings() -> TestResult {
    let (simple, simple_done) = replay_fixture_events("opencode2_simple")?;
    assert_eq!(simple_done, Some("completed"));
    let last_simple = simple
        .iter()
        .rev()
        .find(|e| e["type"] == "provider_turn.updated")
        .ok_or("empty simple events")?;
    assert_eq!(
        last_simple["providerTurn"]["turnTokenUsage"]["usageStatus"],
        "complete"
    );
    assert_eq!(
        last_simple["providerTurn"]["turnTokenUsage"]["inputTokens"],
        8701 + 489
    );
    assert_eq!(
        last_simple["providerTurn"]["turnTokenUsage"]["outputTokens"],
        113 + 147
    );
    assert_eq!(
        last_simple["providerTurn"]["turnTokenUsage"]["reasoningTokens"],
        147
    );
    assert_eq!(
        last_simple["providerTurn"]["turnTokenUsage"]["models"],
        json!(["opencode/space-bunny-free"])
    );
    assert!(simple.iter().any(|e| {
        e["type"] == "turn_item.updated"
            && e["turnItem"]["type"] == "assistant_message"
            && e["turnItem"]["text"]
                .as_str()
                .is_some_and(|t| t.contains("391 is not prime"))
    }));

    let (perm, perm_done) = replay_fixture_events("opencode2_permission")?;
    assert_eq!(perm_done, Some("completed"));
    assert!(perm.iter().any(|e| {
        e["type"] == "runtime_request.updated"
            && e["runtimeRequest"]["kind"] == "command"
            && e["runtimeRequest"]["status"] == "pending"
    }));
    assert!(perm.iter().any(|e| {
        e["type"] == "runtime_request.updated" && e["runtimeRequest"]["status"] == "resolved"
    }));

    let (question, q_done) = replay_fixture_events("opencode2_question")?;
    assert_eq!(q_done, Some("completed"));
    assert!(question.iter().any(|e| {
        e["type"] == "turn_item.updated"
            && e["turnItem"]["type"] == "user_input_request"
            && e["turnItem"]["questions"][0]["id"] == "q0"
    }));
    assert!(question.iter().any(|e| {
        e["type"] == "runtime_request.updated"
            && e["runtimeRequest"]["kind"] == "user_input"
            && e["runtimeRequest"]["status"] == "resolved"
    }));
    Ok(())
}

/// A host that gives the thread Ocean's tools.
struct OceanTools;

impl McpSessions for OceanTools {
    fn read(&self, _thread_id: &str) -> Option<Value> {
        Some(json!({ "endpoint": "http://127.0.0.1:9/mcp", "authorizationHeader": "Bearer t" }))
    }
}

#[tokio::test]
async fn wires_mcp_status_steer_and_reasoning() -> TestResult {
    let (url, state, stop_tx) = start_fake_opencode().await?;
    let cfg = OpenCodeServerConfig {
        binary_path: String::new(),
        server_url: url,
        server_password: "secret".into(),
        directory: "/work".into(),
        host_environment: Environment::new(),
        instance_environment: Vec::new(),
        disable_background_compaction: false,
    };
    let hooks = Hooks {
        clock: Arc::new(|| 1_790_000_000_000),
        uuid: Arc::new(|| "00000000-0000-4000-8000-000000000099".into()),
        mcp: Arc::new(OceanTools),
        ..Hooks::default()
    };
    let open_input = json!({
        "threadId": "thread-wire-1",
        "providerSessionId": "ps-wire-1",
        "runtimePolicy": { "cwd": "/work" },
    });
    let instance = OpenCodeInstance::new(cfg, "opencode".into(), hooks);
    let (session, mut rx) = instance.open(&open_input).await?;
    wait_for_sse(&state).await;

    let pt = session
        .ensure_thread(&json!({
            "threadId": "thread-wire-1",
            "modelSelection": { "instanceId": "opencode", "model": "opencode/space-bunny-free" },
            "runtimePolicy": { "cwd": "/work", "runtimeMode": "approval-required" },
        }))
        .await?;
    session
        .start_turn(&json!({
            "threadId": "thread-wire-1",
            "runId": "run-wire-1",
            "rootNodeId": "node-wire-1",
            "providerThread": pt,
            "message": { "text": "go", "attachments": [] },
            "modelSelection": { "instanceId": "opencode", "model": "opencode/space-bunny-free" },
        }))
        .await?;

    let running_ev = recv_until(&mut rx, |e| {
        e["type"] == "provider_session.updated" && e["providerSession"]["status"] == "running"
    })
    .await;
    assert!(
        running_ev.is_some(),
        "expected provider_session waiting/running transition"
    );

    session
        .steer_turn(&json!({ "message": { "messageId": "steer-1", "text": "hint" } }))
        .await?;
    let steer_ev = recv_until(&mut rx, |e| {
        e["type"] == "steer.updated" && e["status"] == "pending" && e["messageId"] == "steer-1"
    })
    .await;
    assert!(steer_ev.is_some(), "expected steer.updated(pending)");

    push_sse(
        &state,
        json!({
            "type": "session.reasoning.delta",
            "data": { "assistantMessageID": "m_r1", "ordinal": 0, "delta": "thinking..." }
        }),
    );
    let reason_ev = recv_until(&mut rx, |e| {
        e["type"] == "turn_item.updated"
            && e["turnItem"]["type"] == "reasoning"
            && e["turnItem"]["streaming"] == true
            && e["turnItem"]["text"] == "thinking..."
    })
    .await;
    assert!(reason_ev.is_some(), "expected coalesced reasoning delta");

    push_sse(
        &state,
        json!({
            "type": "permission.asked",
            "data": { "sessionID": "ses_fake_1", "id": "perm_w1", "action": "shell", "resources": ["ls"] }
        }),
    );
    let req_ev = recv_until(&mut rx, |e| {
        e["type"] == "runtime_request.updated" && e["runtimeRequest"]["status"] == "pending"
    })
    .await
    .ok_or("missing pending request")?;
    let waiting_ev = recv_until(&mut rx, |e| {
        e["type"] == "provider_session.updated" && e["providerSession"]["status"] == "waiting"
    })
    .await;
    assert!(
        waiting_ev.is_some(),
        "expected provider_session.updated(waiting)"
    );
    let req_id = req_ev["runtimeRequest"]["id"]
        .as_str()
        .ok_or("missing req id")?;
    session
        .respond_to_request(&json!({ "requestId": req_id, "decision": "accept" }))
        .await?;
    let resumed_ev = recv_until(&mut rx, |e| {
        e["type"] == "provider_session.updated" && e["providerSession"]["status"] == "running"
    })
    .await;
    assert!(
        resumed_ev.is_some(),
        "expected provider_session.updated(running) after reply"
    );

    session.close().await?;
    let _ = stop_tx.send(true);
    let reqs = state.lock().map(|g| g.requests.clone()).unwrap_or_default();
    // Ocean's own endpoint may be out of an external server's reach.
    assert!(
        !reqs
            .iter()
            .any(|(_, p, _)| p.starts_with("/api/experimental/mcp/"))
    );
    Ok(())
}

#[test]
fn probe_contains_no_provider_event_type_literals() {
    let src = include_str!("../src/bin/opencode_acp_probe.rs");
    for forbidden in [
        "\"provider_turn.updated\"",
        "\"provider_thread.updated\"",
        "\"provider_session.updated\"",
        "\"node.updated\"",
        "\"turn_item.updated\"",
        "\"message.updated\"",
        "\"subagent.updated\"",
        "\"app_thread.created\"",
        "\"turn.terminal\"",
        "\"steer.updated\"",
        "\"runtime_request.updated\"",
        "\"plan.updated\"",
    ] {
        assert!(
            !src.contains(forbidden),
            "opencode_acp_probe.rs must not construct or match event type {forbidden}"
        );
    }
}

#[tokio::test]
async fn forks_session_with_before_boundary_and_moves_worktree() -> TestResult {
    let (url, state, stop_tx) = start_fake_opencode().await?;
    let hooks = Hooks {
        clock: Arc::new(|| 1_790_000_000_000),
        uuid: Arc::new(|| "00000000-0000-4000-8000-000000000077".into()),
        ..Hooks::default()
    };
    let inst = OpenCodeInstance::new(
        OpenCodeServerConfig {
            binary_path: String::new(),
            server_url: url,
            server_password: "secret".into(),
            directory: "/work".into(),
            host_environment: Environment::new(),
            instance_environment: Vec::new(),
            disable_background_compaction: false,
        },
        "opencode".into(),
        hooks,
    );
    let (session, _rx) = inst
        .open(&json!({ "runtimePolicy": { "cwd": "/work" } }))
        .await?;
    wait_for_sse(&state).await;
    let src = session
        .ensure_thread(&json!({
            "threadId": "thread-src",
            "modelSelection": { "model": "opencode/space-bunny-free" },
            "runtimePolicy": { "cwd": "/work", "runtimeMode": "full-access" }
        }))
        .await?;
    let forked = session
        .fork_thread(&json!({
            "sourceProviderThread": src,
            "providerTurnId": "pt-1",
            "sourceProviderTurns": [
                { "id": "pt-1", "providerThreadId": src["id"], "ordinal": 1,
                  "nativeTurnRef": { "nativeId": "msg_1" } },
                { "id": "pt-2", "providerThreadId": src["id"], "ordinal": 2,
                  "nativeTurnRef": { "nativeId": "msg_2" } }
            ],
            "targetThreadId": "thread-dst",
            "runtimePolicy": { "cwd": "/work-fork", "runtimeMode": "full-access" }
        }))
        .await?;
    assert_eq!(forked["nativeThreadRef"]["nativeId"], "ses_fork_1");
    assert_eq!(forked["forkedFrom"]["providerTurnId"], "pt-1");
    assert_eq!(forked["appThreadId"], "thread-dst");
    session.close().await?;
    let _ = stop_tx.send(true);
    let reqs = state.lock().map(|g| g.requests.clone()).unwrap_or_default();
    assert!(
        reqs.iter()
            .any(|(m, p, _)| m == "GET" && p == "/api/session/ses_fake_1/message/msg_2")
    );
    assert!(reqs.iter().any(|(m, p, b)| m == "POST"
        && p == "/api/session/ses_fake_1/fork"
        && b.contains("\"before\":\"msg_2\"")));
    assert!(
        reqs.iter()
            .any(|(m, p, _)| m == "PATCH" && p == "/api/session/ses_fork_1")
    );
    assert!(reqs.iter().any(|(m, p, b)| m == "POST"
        && p == "/api/session/ses_fork_1/move"
        && b.contains("/work-fork")));
    Ok(())
}
