#![forbid(unsafe_code)]

//! Thin live-session probe for comparing Ocean's real Rust adapters
//! (`OpenCodeSession::open` and `AcpSession::open`) against Node's exact event
//! streams in `scripts/rust-compare/exact-opencode-acp.ts` and
//! `scripts/rust-compare/exact-acp-antigravity.ts`.
//!
//! This binary must never construct, modify, drop, or reorder provider events.
//! It only serves fake agent HTTP/SSE or stdio transports, drives host calls,
//! passes fixed clock/UUID hooks, and prints every received event verbatim.

use std::{
    collections::{HashMap, VecDeque},
    error::Error,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use ocean_providers::{
    acp::{AcpSession, GenericAcpFlavor},
    antigravity::AntigravityFlavor,
    live::{Hooks, LiveSession, ProviderConfig, ProviderKind, SessionEvent, env::Environment},
    opencode::{OpenCodeServerConfig, OpenCodeSession, server::SharedServer},
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{Notify, mpsc},
};

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first().map(String::as_str) else {
        return Err(
            "Usage: opencode_acp_probe <replay-opencode2|live-opencode2|live-acp|live-antigravity> <arg1> [arg2]"
                .into(),
        );
    };
    if cmd == "live-antigravity" {
        let scenario = args.get(1).ok_or("Missing Antigravity scenario name")?;
        let cwd_override = args.get(2).map(String::as_str);
        return live_antigravity(scenario, cwd_override);
    }
    let path = PathBuf::from(args.get(1).ok_or("Missing transcript path")?);
    let host: Vec<Value> = match args.get(2) {
        Some(h) => serde_json::from_str(&std::fs::read_to_string(h)?)?,
        None => Vec::new(),
    };
    match cmd {
        "replay-opencode2" | "live-opencode2" => live_opencode2(&path, &host),
        "live-opencode2-fork" => live_opencode2_fork(&path),
        "live-acp" => live_acp(&path, &host),
        other => Err(format!("Unknown subcommand: {other}").into()),
    }
}

fn base_host_env() -> Environment {
    let mut env = Environment::new();
    for key in [
        "PATH",
        "SystemRoot",
        "SYSTEMROOT",
        "TEMP",
        "TMP",
        "HOME",
        "USERPROFILE",
    ] {
        if let Ok(val) = std::env::var(key) {
            env.insert(key.into(), val);
        }
    }
    env
}

fn probe_hooks_with_uuids(uuids: Vec<String>) -> Hooks {
    let idx = AtomicUsize::new(0);
    Hooks {
        clock: Arc::new(|| 2),
        uuid: Arc::new(move || {
            let i = idx.fetch_add(1, Ordering::Relaxed);
            uuids
                .get(i)
                .or_else(|| uuids.last())
                .cloned()
                .unwrap_or_else(|| format!("00000000-0000-4000-8000-{:012}", i + 1))
        }),
        ..Hooks::default()
    }
}

fn probe_hooks() -> Hooks {
    probe_hooks_with_uuids(Vec::new())
}

fn is_turn_terminal(ev: &Value) -> bool {
    ev.get("threadDisposition").is_some()
}

fn is_pending_request(ev: &Value) -> bool {
    ev.get("runtimeRequest")
        .and_then(|r| r.get("status"))
        .and_then(Value::as_str)
        == Some("pending")
}

fn is_assistant_item(ev: &Value) -> bool {
    ev.get("turnItem")
        .and_then(|t| t.get("type"))
        .and_then(Value::as_str)
        == Some("assistant_message")
}

fn is_provider_thread_event(ev: &Value) -> bool {
    ev.get("providerThread").is_some()
}

#[derive(Clone)]
enum FakeSseStep {
    Event(Value),
    Exit,
}

struct FakeOpenCodeState {
    responses: HashMap<String, VecDeque<Value>>,
    sse_steps: VecDeque<FakeSseStep>,
    /// The recorded server exited for good: nothing answers a new stream.
    gone: bool,
    /// A recorded prompt id and the one the adapter sent for it. Node's replay
    /// renames them the same way, or history never holds the turn's start.
    sent_ids: Vec<(String, String)>,
    sse_gate: Arc<Notify>,
    sse_connected: Arc<Notify>,
    steer_sent: Arc<Notify>,
    interrupt_sent: Arc<Notify>,
    replied: Arc<Notify>,
    turn_started: usize,
    wait_for_trigger: bool,
    hold_before_step: bool,
    next_batch_on_prompt: bool,
    has_permission_or_form: bool,
    has_steer: bool,
    has_interrupt: bool,
    root_session_id: Option<String>,
    root_turns_sent: usize,
    child_session_ids: std::collections::HashSet<String>,
}

impl FakeOpenCodeState {
    fn from_transcript(raw: &str) -> Self {
        let mut responses: HashMap<String, VecDeque<Value>> = HashMap::new();
        let mut sse_steps = VecDeque::new();
        let mut has_permission_or_form = false;
        let mut has_steer = false;
        for line in raw.lines() {
            let Ok(entry) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            match entry.get("type").and_then(Value::as_str) {
                Some("runtime_exit") => sse_steps.push_back(FakeSseStep::Exit),
                Some("emit_inbound") => {
                    let frame = &entry["frame"];
                    match frame.get("type").and_then(Value::as_str) {
                        Some("sdk.response") => {
                            if let Some(op) = frame.get("operation").and_then(Value::as_str) {
                                responses
                                    .entry(op.to_string())
                                    .or_default()
                                    .push_back(frame["data"].clone());
                            }
                        }
                        Some("sdk.event") => {
                            let ev = frame["event"].clone();
                            let et = ev.get("type").and_then(Value::as_str).unwrap_or("");
                            if matches!(et, "permission.asked" | "form.created") {
                                has_permission_or_form = true;
                            }
                            if et == "session.inbox.enqueued"
                                && ev["data"]["item"]["type"].as_str() == Some("user")
                            {
                                has_steer = true;
                            }
                            if et != "server.connected" {
                                sse_steps.push_back(FakeSseStep::Event(ev));
                            }
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        Self {
            responses,
            sse_steps,
            gone: false,
            sent_ids: Vec::new(),
            sse_gate: Arc::new(Notify::new()),
            sse_connected: Arc::new(Notify::new()),
            steer_sent: Arc::new(Notify::new()),
            interrupt_sent: Arc::new(Notify::new()),
            replied: Arc::new(Notify::new()),
            turn_started: 0,
            wait_for_trigger: false,
            hold_before_step: false,
            next_batch_on_prompt: false,
            has_permission_or_form,
            has_steer,
            has_interrupt: false,
            root_session_id: None,
            root_turns_sent: 0,
            child_session_ids: std::collections::HashSet::new(),
        }
    }

    fn take_response(&mut self, op: &str) -> Option<Value> {
        self.responses.get_mut(op).and_then(VecDeque::pop_front)
    }
}

fn operation_for_http(method: &str, path: &str) -> &'static str {
    if method == "GET" && path == "/api/model" {
        return "model.list";
    }
    if method == "GET" && path == "/api/command" {
        return "command.list";
    }
    if method == "GET" && path == "/api/agent" {
        return "agent.list";
    }
    if method == "GET" && path == "/api/skill" {
        return "skill.list";
    }
    if method == "POST" && path == "/api/session" {
        return "session.create";
    }
    if method == "POST" && path.ends_with("/prompt") {
        return "session.prompt";
    }
    if method == "POST" && path.ends_with("/command") {
        return "session.command";
    }
    if method == "POST" && path.ends_with("/compact") {
        return "session.compact";
    }
    if method == "POST" && path.ends_with("/interrupt") {
        return "session.interrupt";
    }
    if method == "POST" && path.ends_with("/synthetic") {
        return "session.synthetic";
    }
    if method == "POST" && path.ends_with("/fork") {
        return "session.fork";
    }
    if method == "POST" && path.ends_with("/revert/stage") {
        return "session.revert.stage";
    }
    if method == "POST" && path.ends_with("/revert/commit") {
        return "session.revert.commit";
    }
    if method == "POST" && path.contains("/permission/") && path.ends_with("/reply") {
        return "permission.reply";
    }
    if method == "POST" && path.contains("/form/") && path.ends_with("/reply") {
        return "session.form.reply";
    }
    if method == "GET" && path.contains("/message/") {
        return "session.message.get";
    }
    if method == "GET" && path.ends_with("/message") {
        return "message.list";
    }
    if method == "PATCH" && path.starts_with("/api/session/") {
        return "session.update";
    }
    if method == "PUT" && path.contains("/instructions/") {
        return "session.instructions.entry.put";
    }
    ""
}

async fn read_http_request(stream: &mut TcpStream) -> std::io::Result<(String, String, String)> {
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut buf).await?;
        if n == 0 {
            return Ok((String::new(), String::new(), String::new()));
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

/// `value` with every recorded prompt id replaced by the one sent for it.
fn renamed(state: &Arc<Mutex<FakeOpenCodeState>>, value: &Value) -> Value {
    let Ok(ids) = state.lock().map(|g| g.sent_ids.clone()) else {
        return value.clone();
    };
    let mut text = value.to_string();
    for (from, to) in ids {
        text = text.replace(
            &Value::String(from).to_string(),
            &Value::String(to).to_string(),
        );
    }
    serde_json::from_str(&text).unwrap_or_else(|_| value.clone())
}

async fn write_json(stream: &mut TcpStream, body: &Value) -> std::io::Result<()> {
    let payload = serde_json::to_vec(body).unwrap_or_default();
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    stream.write_all(resp.as_bytes()).await?;
    stream.write_all(&payload).await?;
    stream.flush().await
}

async fn start_replay_opencode_server(
    state: Arc<Mutex<FakeOpenCodeState>>,
) -> std::io::Result<(String, tokio::sync::watch::Sender<bool>)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let url = format!("http://{addr}");
    let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);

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
            let st = Arc::clone(&state);
            tokio::spawn(async move {
                let Ok((method, target, body)) = read_http_request(&mut stream).await else {
                    return;
                };
                if method.is_empty() {
                    return;
                }
                let path = target.split('?').next().unwrap_or(&target).to_string();
                if path == "/api/event" {
                    if st.lock().is_ok_and(|g| g.gone) {
                        tokio::time::sleep(Duration::from_secs(30)).await;
                        return;
                    }
                    let (gate, connected, steer_n, int_n, rep_n) = {
                        let Ok(g) = st.lock() else { return };
                        (
                            Arc::clone(&g.sse_gate),
                            Arc::clone(&g.sse_connected),
                            Arc::clone(&g.steer_sent),
                            Arc::clone(&g.interrupt_sent),
                            Arc::clone(&g.replied),
                        )
                    };
                    connected.notify_waiters();
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\n\r\n",
                        )
                        .await;
                    let _ = stream
                        .write_all(b"data: {\"type\":\"server.connected\",\"data\":{}}\n\n")
                        .await;
                    let _ = stream.flush().await;

                    loop {
                        // Wait until the host starts the turn (or reconnects after exit).
                        let wait_now = st.lock().ok().is_some_and(|g| {
                            g.wait_for_trigger || g.hold_before_step || g.next_batch_on_prompt
                        });
                        if wait_now {
                            let _ =
                                tokio::time::timeout(Duration::from_secs(5), gate.notified()).await;
                        }
                        let next_is_gated_root_start = st.lock().ok().is_some_and(|g| {
                            let Some(FakeSseStep::Event(e)) = g.sse_steps.front() else {
                                return false;
                            };
                            let Some(sid) = e["data"]["sessionID"].as_str() else {
                                return false;
                            };
                            e["type"] == "session.execution.started"
                                && !g.child_session_ids.contains(sid)
                                && g.root_turns_sent >= g.turn_started
                        });
                        if next_is_gated_root_start {
                            let _ =
                                tokio::time::timeout(Duration::from_secs(5), gate.notified()).await;
                        }
                        let step = st.lock().ok().and_then(|mut g| g.sse_steps.pop_front());
                        let Some(step) = step else {
                            // Keep stream open until server stops so no spurious disconnect fires.
                            tokio::time::sleep(Duration::from_secs(30)).await;
                            return;
                        };
                        match step {
                            FakeSseStep::Exit => {
                                if let Ok(mut g) = st.lock() {
                                    g.next_batch_on_prompt = true;
                                    g.gone = g.sse_steps.is_empty();
                                }
                                let _ = stream.shutdown().await;
                                return;
                            }
                            FakeSseStep::Event(ev) => {
                                let et = ev.get("type").and_then(Value::as_str).unwrap_or("");
                                let mut is_steer_wait = false;
                                let mut is_req_wait = false;
                                let mut is_int_wait = false;
                                {
                                    if let Ok(mut g) = st.lock() {
                                        if et == "session.created"
                                            && ev["data"]["parentID"].as_str().is_some()
                                            && let Some(cid) = ev["data"]["sessionID"].as_str()
                                        {
                                            g.child_session_ids.insert(cid.to_string());
                                        }
                                        if et == "session.execution.started"
                                            && let Some(sid) = ev["data"]["sessionID"].as_str()
                                            && !g.child_session_ids.contains(sid)
                                        {
                                            g.root_turns_sent += 1;
                                        }
                                        if et == "session.tool.input.started" && g.has_steer {
                                            g.has_steer = false;
                                            is_steer_wait = true;
                                        }
                                        if matches!(et, "permission.asked" | "form.created")
                                            && g.has_permission_or_form
                                        {
                                            is_req_wait = true;
                                        }
                                        if et == "session.tool.input.started" && g.has_interrupt {
                                            g.has_interrupt = false;
                                            is_int_wait = true;
                                        }
                                    }
                                }
                                let line = format!(
                                    "data: {}\n\n",
                                    serde_json::to_string(&renamed(&st, &ev)).unwrap_or_default()
                                );
                                if stream.write_all(line.as_bytes()).await.is_err() {
                                    return;
                                }
                                let _ = stream.flush().await;
                                tokio::task::yield_now().await;
                                if is_steer_wait {
                                    let _ = tokio::time::timeout(
                                        Duration::from_secs(2),
                                        steer_n.notified(),
                                    )
                                    .await;
                                }
                                if is_req_wait {
                                    let _ = tokio::time::timeout(
                                        Duration::from_secs(2),
                                        rep_n.notified(),
                                    )
                                    .await;
                                }
                                if is_int_wait {
                                    let _ = tokio::time::timeout(
                                        Duration::from_secs(2),
                                        int_n.notified(),
                                    )
                                    .await;
                                }
                            }
                        }
                    }
                }

                if method == "GET" && path == "/api/info" {
                    let _ = write_json(&mut stream, &json!({ "version": "2.0.18" })).await;
                    return;
                }
                let op = operation_for_http(&method, &path);
                let (resp, notify_gate, notify_steer, notify_int, notify_rep) = {
                    let Ok(mut g) = st.lock() else { return };
                    let mut resp = if !op.is_empty() {
                        g.take_response(op)
                    } else {
                        None
                    };
                    let mut ng = None;
                    let mut ns = None;
                    let mut ni = None;
                    let mut nr = None;
                    if op == "session.prompt" && body.contains("\"delivery\":\"steer\"") {
                        ns = Some(Arc::clone(&g.steer_sent));
                    } else if matches!(op, "session.prompt" | "session.command" | "session.compact")
                    {
                        g.turn_started += 1;
                        g.wait_for_trigger = false;
                        g.next_batch_on_prompt = false;
                        ng = Some(Arc::clone(&g.sse_gate));
                        resp = resp.or_else(|| Some(json!({ "data": {} })));
                    } else if op == "session.interrupt" {
                        ni = Some(Arc::clone(&g.interrupt_sent));
                    } else if matches!(op, "permission.reply" | "session.form.reply") {
                        nr = Some(Arc::clone(&g.replied));
                    }
                    (
                        resp.unwrap_or_else(|| json!({ "data": {} })),
                        ng,
                        ns,
                        ni,
                        nr,
                    )
                };
                if op == "session.prompt"
                    && let Some(recorded) = resp["data"]["id"].as_str()
                    && let Ok(sent) = serde_json::from_str::<Value>(&body)
                    && let Some(sent) = sent["id"].as_str()
                    && let Ok(mut g) = st.lock()
                    && !g
                        .sent_ids
                        .iter()
                        .any(|(from, to)| from == recorded || to == sent)
                {
                    g.sent_ids.push((recorded.to_string(), sent.to_string()));
                }
                let _ = write_json(&mut stream, &renamed(&st, &resp)).await;
                if let Some(n) = notify_gate {
                    n.notify_waiters();
                }
                if let Some(n) = notify_steer {
                    n.notify_waiters();
                }
                if let Some(n) = notify_int {
                    n.notify_waiters();
                }
                if let Some(n) = notify_rep {
                    n.notify_waiters();
                }
            });
        }
    });
    Ok((url, stop_tx))
}

fn live_opencode2(transcript_path: &std::path::Path, host: &[Value]) -> Result<(), Box<dyn Error>> {
    let raw = std::fs::read_to_string(transcript_path)?;
    let mut state_inner = FakeOpenCodeState::from_transcript(&raw);
    state_inner.wait_for_trigger = true;
    state_inner.has_interrupt = host.iter().any(|c| c["method"] == "interruptTurn");
    state_inner.root_session_id = host
        .iter()
        .find(|c| matches!(c["method"].as_str(), Some("ensureThread" | "resumeThread")))
        .and_then(|c| c["result"]["nativeThreadRef"]["nativeId"].as_str())
        .map(String::from);
    let sse_connected = Arc::clone(&state_inner.sse_connected);
    let server_state = Arc::new(Mutex::new(state_inner));

    let mut req_uuids = Vec::new();
    for call in host
        .iter()
        .filter(|c| c["method"] == "respondToRuntimeRequest")
    {
        if let Some(req_id) = call["input"]["requestId"].as_str()
            && let Some((_, rest)) = req_id.split_once(":native-request:")
            && let Some((_, uuid_part)) = rest.rsplit_once(':')
        {
            req_uuids.push(uuid_part.to_string());
        }
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async move {
        let (url, stop_tx) = start_replay_opencode_server(Arc::clone(&server_state)).await?;
        let open_input = host
            .iter()
            .find(|c| c["method"] == "openSession")
            .map(|c| c["input"].clone())
            .unwrap_or_else(|| json!({ "runtimePolicy": { "cwd": "." } }));
        let cwd = open_input
            .get("runtimePolicy")
            .and_then(|p| p.get("cwd"))
            .and_then(Value::as_str)
            .unwrap_or(".")
            .to_string();
        let cfg = OpenCodeServerConfig {
            binary_path: String::new(),
            server_url: url,
            server_password: "probe".into(),
            directory: cwd,
            host_environment: Environment::new(),
            instance_environment: Vec::new(),
            disable_background_compaction: false,
        };
        let (tx, mut rx) = mpsc::channel(1024);
        let session = OpenCodeSession::open(
            &SharedServer::new(cfg.clone(), Duration::from_secs(30)),
            "opencode",
            probe_hooks_with_uuids(req_uuids),
            &open_input,
            tx,
        )
        .await?;
        let _ = tokio::time::timeout(Duration::from_secs(5), sse_connected.notified()).await;

        let mut events: Vec<Value> = Vec::new();
        let mut ensure_result = json!({});
        if let Some(call) = host
            .iter()
            .find(|c| matches!(c["method"].as_str(), Some("ensureThread" | "resumeThread")))
        {
            ensure_result = if call["method"] == "resumeThread" {
                session.resume_thread(&call["input"]).await?
            } else {
                session.ensure_thread(&call["input"]).await?
            };
        }

        let steers: Vec<&Value> = host
            .iter()
            .filter(|c| c["method"] == "steerTurn")
            .map(|c| &c["input"])
            .collect();
        let responds: Vec<&Value> = host
            .iter()
            .filter(|c| c["method"] == "respondToRuntimeRequest")
            .map(|c| &c["input"])
            .collect();
        let mut steer_idx = 0usize;
        let mut respond_idx = 0usize;
        let host_calls: Vec<&Value> = host
            .iter()
            .filter(|c| {
                matches!(
                    c["method"].as_str(),
                    Some("startTurn" | "compactThread" | "rollbackThread" | "interruptTurn")
                )
            })
            .collect();

        let mut call_idx = 0usize;
        // Turns the adapter asked for and the host has not started yet.
        let mut asked = 0usize;
        while call_idx < host_calls.len() {
            let call = host_calls[call_idx];
            let method = call["method"].as_str().unwrap_or("");
            if method == "rollbackThread" {
                let _ = session.rollback_thread(&call["input"]).await;
                call_idx += 1;
                continue;
            }
            if !matches!(method, "startTurn" | "compactThread") {
                call_idx += 1;
                continue;
            }
            let mut input = call["input"].clone();
            if input.get("providerThread").is_none() && ensure_result.is_object() {
                input["providerThread"] = ensure_result.clone();
            }
            let interrupt_this = host_calls
                .get(call_idx + 1)
                .is_some_and(|c| c["method"] == "interruptTurn");
            call_idx += 1;

            // Node's host starts a follow-up turn only once it is asked for.
            let follow_up = input["message"]["createdBy"] == "agent"
                && input["message"]["creationSource"] == "provider";
            if follow_up {
                while asked == 0 {
                    match tokio::time::timeout(Duration::from_secs(8), rx.recv()).await {
                        Ok(Some(SessionEvent::Provider(ev))) => events.push(ev),
                        Ok(Some(SessionEvent::ContinuationRequested { .. })) => asked += 1,
                        Ok(Some(_)) => {}
                        Ok(None) | Err(_) => break,
                    }
                }
                asked = asked.saturating_sub(1);
            }

            if method == "compactThread" {
                session.compact_thread(&input).await?;
            } else {
                session.start_turn(&input).await?;
            }

            let mut steered = false;
            let mut interrupted = false;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
            while tokio::time::Instant::now() < deadline {
                let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                match tokio::time::timeout(rem, rx.recv()).await {
                    Ok(Some(SessionEvent::Provider(ev))) => {
                        let is_term = is_turn_terminal(&ev);
                        let is_req = is_pending_request(&ev);
                        let req_id = ev
                            .get("runtimeRequest")
                            .and_then(|r| r.get("id"))
                            .and_then(Value::as_str)
                            .map(String::from);
                        let is_tool = ev
                            .get("turnItem")
                            .and_then(|t| t.get("type"))
                            .and_then(Value::as_str)
                            == Some("command_execution");
                        events.push(ev);
                        if !steered && is_tool && steer_idx < steers.len() {
                            steered = true;
                            let _ = session.steer_turn(steers[steer_idx]).await;
                            steer_idx += 1;
                        }
                        if interrupt_this && !interrupted && is_tool {
                            interrupted = true;
                            let _ = session.interrupt_turn(&json!({})).await;
                        }
                        if is_req && let Some(rid) = req_id {
                            let mut payload = responds
                                .get(respond_idx)
                                .copied()
                                .cloned()
                                .unwrap_or_else(|| json!({ "decision": "accept" }));
                            respond_idx += 1;
                            payload["requestId"] = json!(rid);
                            let _ = session.respond_to_request(&payload).await;
                        }
                        if is_term {
                            break;
                        }
                    }
                    Ok(Some(SessionEvent::ContinuationRequested { .. })) => asked += 1,
                    Ok(Some(_)) => {}
                    Ok(None) | Err(_) => break,
                }
            }
            // Run rollback immediately before any idle wait so disconnect sees it.
            let next_is_rollback = host_calls
                .get(call_idx)
                .is_some_and(|c| c["method"] == "rollbackThread");
            if !next_is_rollback {
                let more_work = host_calls[call_idx..].iter().any(|c| {
                    matches!(
                        c["method"].as_str(),
                        Some("startTurn" | "compactThread" | "rollbackThread")
                    )
                });
                let idle_wait = if more_work {
                    Duration::from_millis(20)
                } else {
                    Duration::from_millis(250)
                };
                while let Ok(Some(event)) = tokio::time::timeout(idle_wait, rx.recv()).await {
                    match event {
                        SessionEvent::Provider(ev) => events.push(ev),
                        SessionEvent::ContinuationRequested { .. } => asked += 1,
                        _ => break,
                    }
                }
            }
        }

        let _ = session.close().await;
        let _ = stop_tx.send(true);
        println!(
            "{}",
            json!({
                "eventCount": events.len(),
                "events": events,
            })
        );
        Ok(())
    })
}

fn live_opencode2_fork(transcript_path: &std::path::Path) -> Result<(), Box<dyn Error>> {
    let raw = std::fs::read_to_string(transcript_path)?;
    let mut state_inner = FakeOpenCodeState::from_transcript(&raw);
    state_inner.wait_for_trigger = true;
    let sse_connected = Arc::clone(&state_inner.sse_connected);
    let server_state = Arc::new(Mutex::new(state_inner));

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async move {
        let (url, stop_tx) = start_replay_opencode_server(Arc::clone(&server_state)).await?;
        let model = json!({ "instanceId": "opencode", "model": "opencode/big-pickle" });
        let policy = json!({
            "runtimeMode": "full-access",
            "interactionMode": "default",
            "cwd": "<work>",
            "workspace": { "folders": [], "extraRoots": [] },
        });
        let cfg = OpenCodeServerConfig {
            binary_path: String::new(),
            server_url: url,
            server_password: "probe".into(),
            directory: "<work>".into(),
            host_environment: Environment::new(),
            instance_environment: Vec::new(),
            disable_background_compaction: false,
        };
        let (tx, mut rx) = mpsc::channel(1024);
        let src_tid = "thread-opencode-fork-src";
        let dst_tid = "thread-opencode-fork-dst";
        let open_input = json!({
            "providerSessionId": "ps-opencode-fork",
            "threadId": src_tid,
            "modelSelection": model,
            "runtimePolicy": policy,
        });
        let session = OpenCodeSession::open(&SharedServer::new(cfg.clone(), Duration::from_secs(30)), "opencode", probe_hooks(), &open_input, tx).await?;
        let _ = tokio::time::timeout(Duration::from_secs(5), sse_connected.notified()).await;
        let src_thread = session
            .ensure_thread(&json!({
                "threadId": src_tid,
                "title": "spike fork",
                "modelSelection": model,
                "runtimePolicy": policy,
            }))
            .await?;
        if let Some(sid) = src_thread["nativeThreadRef"]["nativeId"].as_str()
            && let Ok(mut g) = server_state.lock()
        {
            g.root_session_id = Some(sid.to_string());
        }

        let mut events: Vec<Value> = Vec::new();
        let mut turns: Vec<Value> = Vec::new();
        async fn drain_turn(
            rx: &mut mpsc::Receiver<SessionEvent>,
            events: &mut Vec<Value>,
            turns: &mut Vec<Value>,
        ) {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            while tokio::time::Instant::now() < deadline {
                let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                match tokio::time::timeout(rem, rx.recv()).await {
                    Ok(Some(SessionEvent::Provider(ev))) => {
                        let is_term = is_turn_terminal(&ev);
                        if let Some(pt) = ev.get("providerTurn") {
                            if let Some(pos) = turns.iter().position(|t| t["id"] == pt["id"]) {
                                turns[pos] = pt.clone();
                            } else {
                                turns.push(pt.clone());
                            }
                        }
                        events.push(ev);
                        if is_term {
                            break;
                        }
                    }
                    Ok(Some(_)) => {}
                    Ok(None) | Err(_) => break,
                }
            }
        }

        session
            .start_turn(&json!({
                "threadId": src_tid,
                "runId": "run-fork-1",
                "attemptId": "run-attempt-fork-1:1",
                "rootNodeId": "node-fork-1",
                "runOrdinal": 1,
                "providerTurnOrdinal": 1,
                "providerThread": src_thread,
                "message": { "messageId": "msg-fork-1", "text": "Reply exactly ONE.", "attachments": [] },
                "modelSelection": model,
                "runtimePolicy": policy,
            }))
            .await?;
        drain_turn(&mut rx, &mut events, &mut turns).await;

        session
            .start_turn(&json!({
                "threadId": src_tid,
                "runId": "run-fork-2",
                "attemptId": "run-attempt-fork-2:1",
                "rootNodeId": "node-fork-2",
                "runOrdinal": 2,
                "providerTurnOrdinal": 2,
                "providerThread": src_thread,
                "message": { "messageId": "msg-fork-2", "text": "Reply exactly TWO.", "attachments": [] },
                "modelSelection": model,
                "runtimePolicy": policy,
            }))
            .await?;
        drain_turn(&mut rx, &mut events, &mut turns).await;

        let turn1_id = turns.iter().find(|t| t["ordinal"] == 1).and_then(|t| t["id"].as_str()).map(String::from);
        let mut fork_input = json!({
            "sourceProviderThread": src_thread,
            "sourceProviderTurns": turns,
            "targetThreadId": dst_tid,
            "runtimePolicy": policy,
            "modelSelection": model,
        });
        if let Some(tid) = turn1_id {
            fork_input["providerTurnId"] = json!(tid);
        }
        let forked_thread = session.fork_thread(&fork_input).await?;
        if let Some(sid) = forked_thread["nativeThreadRef"]["nativeId"].as_str()
            && let Ok(mut g) = server_state.lock()
        {
            g.root_session_id = Some(sid.to_string());
        }
        let _ = session
            .set_thread_title(&json!({ "providerThread": forked_thread, "title": "spike fork" }))
            .await;

        session
            .start_turn(&json!({
                "threadId": dst_tid,
                "runId": "run-fork-3",
                "attemptId": "run-attempt-fork-3:1",
                "rootNodeId": "node-fork-3",
                "runOrdinal": 3,
                "providerTurnOrdinal": 1,
                "providerThread": forked_thread,
                "message": { "messageId": "msg-fork-3", "text": "What did you reply last time? Answer in one word.", "attachments": [] },
                "modelSelection": model,
                "runtimePolicy": policy,
            }))
            .await?;
        drain_turn(&mut rx, &mut events, &mut turns).await;

        let _ = session.close().await;
        let _ = stop_tx.send(true);
        println!(
            "{}",
            json!({
                "eventCount": events.len(),
                "forkedNativeId": forked_thread["nativeThreadRef"]["nativeId"],
                "events": events,
            })
        );
        Ok(())
    })
}

fn live_acp(transcript_path: &std::path::Path, host: &[Value]) -> Result<(), Box<dyn Error>> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async move {
        let tmp_dir = std::env::temp_dir().join("ocean-acp-probe");
        std::fs::create_dir_all(&tmp_dir)?;
        let stem = transcript_path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or("scenario");
        let tx_raw = std::fs::read_to_string(transcript_path)?;
        let mut entries = Vec::new();
        for line in tx_raw.lines() {
            if let Ok(v) = serde_json::from_str::<Value>(line)
                && v["type"] != "transcript_start"
            {
                entries.push(v);
            }
        }
        let tx_json_path = tmp_dir.join(format!("{stem}.transcript.json"));
        let status_path = tmp_dir.join(format!("{stem}.status.json"));
        let _ = std::fs::remove_file(&status_path);
        std::fs::write(
            &tx_json_path,
            serde_json::to_string(&json!({ "scenario": stem, "entries": entries }))?,
        )?;
        let cwd = host
            .iter()
            .find(|c| c["method"] == "openSession")
            .and_then(|c| c["input"]["runtimePolicy"]["cwd"].as_str())
            .map(PathBuf::from)
            .unwrap_or_else(|| tmp_dir.clone());
        let _ = std::fs::create_dir_all(&cwd);
        let script_path = std::env::current_dir()?.join("apps/server/scripts/acp-replay-agent.ts");
        let cfg = ProviderConfig {
            kind: ProviderKind::Codex,
            instance_id: "acpRegistry".into(),
            binary_path: "node".into(),
            launch_args: format!(
                "--experimental-strip-types \"{}\"",
                script_path.to_string_lossy().replace('\\', "/")
            ),
            home_path: String::new(),
            host_environment: base_host_env(),
            instance_environment: vec![
                (
                    "OCEAN_ACP_REPLAY_TRANSCRIPT_PATH".into(),
                    Some(tx_json_path.to_string_lossy().into_owned()),
                ),
                (
                    "OCEAN_ACP_REPLAY_STATUS_PATH".into(),
                    Some(status_path.to_string_lossy().into_owned()),
                ),
                (
                    "OCEAN_ACP_REPLAY_WORKSPACE".into(),
                    Some(cwd.to_string_lossy().into_owned()),
                ),
            ],
            attachments_dir: tmp_dir.clone(),
            server_cwd: cwd.clone(),
            client_version: "1.0.0".into(),
            model_aliases: Default::default(),
            settings: Default::default(),
        };

        let open_input = host
            .iter()
            .find(|c| c["method"] == "openSession")
            .map(|c| c["input"].clone())
            .unwrap_or_else(|| json!({ "runtimePolicy": { "cwd": cwd } }));
        let mut req_uuids: Vec<String> = host
            .iter()
            .filter(|c| c["method"] == "respondToRuntimeRequest")
            .filter_map(|c| {
                c["input"]["requestId"]
                    .as_str()
                    .and_then(|s| s.rsplit(':').next())
                    .map(String::from)
            })
            .collect();
        if req_uuids.is_empty()
            && let Some(tid) = open_input.get("threadId").and_then(Value::as_str)
            && let Some(uuid) = tid.rsplit(':').next()
            && uuid.len() == 36
        {
            req_uuids.push(uuid.to_string());
        }
        let hooks = probe_hooks_with_uuids(req_uuids);
        let (tx, mut rx) = mpsc::channel(512);
        let flavor = Arc::new(GenericAcpFlavor);
        let session = AcpSession::open(cfg, hooks, flavor, &open_input, tx).await?;
        let mut events = Vec::new();
        let ensure_input = host
            .iter()
            .find(|c| c["method"] == "ensureThread")
            .map(|c| c["input"].clone())
            .unwrap_or_else(|| json!({}));
        let _ = session.ensure_thread(&ensure_input).await?;
        let responds: Vec<&Value> = host
            .iter()
            .filter(|c| c["method"] == "respondToRuntimeRequest")
            .map(|c| &c["input"])
            .collect();
        let mut respond_idx = 0usize;
        let mut call_idx = 0usize;
        let calls: Vec<&Value> = host
            .iter()
            .filter(|c| matches!(c["method"].as_str(), Some("startTurn" | "interruptTurn")))
            .collect();
        while call_idx < calls.len() {
            if calls[call_idx]["method"] != "startTurn" {
                call_idx += 1;
                continue;
            }
            let turn_session = Arc::clone(&session);
            let turn_input = calls[call_idx]["input"].clone();
            let interrupt_this = calls
                .get(call_idx + 1)
                .is_some_and(|c| c["method"] == "interruptTurn");
            call_idx += 1;
            let mut turn_task =
                tokio::spawn(async move { turn_session.start_turn(&turn_input).await });
            let mut interrupted = false;
            let mut started = false;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            loop {
                tokio::select! {
                    // The turn goes on after its prompt was sent.
                    res = &mut turn_task, if !started => {
                        started = true;
                        if let Ok(Err(e)) = res {
                            events.push(json!({ "type": "probe.start_turn_error", "message": e.to_string() }));
                            break;
                        }
                    }
                    msg = tokio::time::timeout(deadline.saturating_duration_since(tokio::time::Instant::now()), rx.recv()) => {
                        match msg {
                            Ok(Some(SessionEvent::Provider(ev))) => {
                                let is_term = is_turn_terminal(&ev);
                                let is_interrupt_point = if stem == "message_steering" {
                                    is_assistant_item(&ev)
                                } else {
                                    is_provider_thread_event(&ev)
                                };
                                let is_req = is_pending_request(&ev);
                                let req_id = ev
                                    .get("runtimeRequest")
                                    .and_then(|r| r.get("id"))
                                    .and_then(Value::as_str)
                                    .map(String::from);
                                events.push(ev);
                                if interrupt_this && !interrupted && is_interrupt_point {
                                    interrupted = true;
                                    let _ = session.interrupt_turn(&json!({})).await;
                                }
                                if is_req
                                    && let Some(rid) = req_id
                                {
                                    let mut payload = responds
                                        .get(respond_idx)
                                        .copied()
                                        .cloned()
                                        .unwrap_or_else(|| json!({ "decision": "accept" }));
                                    respond_idx += 1;
                                    payload["requestId"] = json!(rid);
                                    let _ = session.respond_to_request(&payload).await;
                                }
                                if is_term {
                                    break;
                                }
                            }
                            Ok(Some(SessionEvent::Failed { reason: msg, .. })) => {
                                events.push(json!({ "type": "probe.session_failed", "message": msg }));
                                break;
                            }
                            Ok(Some(_)) => {}
                            Ok(None) | Err(_) => break,
                        }
                    }
                }
            }
            while let Ok(SessionEvent::Provider(ev)) = rx.try_recv() {
                events.push(ev);
            }
        }
        let _ = session.close().await;
        println!("{}", json!({ "events": events }));
        Ok(())
    })
}

const AGY_PROBE_AGENT_JS: &str = r#"
const readline = require("readline");
const rl = readline.createInterface({ input: process.stdin, terminal: false });
const send = (o) => process.stdout.write(JSON.stringify(o) + "\n");
const scenario = process.env.AGY_SCENARIO || "text_reasoning";
let nextReq = 100;
const pending = new Map();
let activePromptId = null;

rl.on("line", (line) => {
  if (!line.trim()) return;
  const msg = JSON.parse(line);
  if (msg.id !== undefined && msg.method === undefined) {
    const fn = pending.get(msg.id);
    if (fn) { pending.delete(msg.id); fn(msg.result); }
    return;
  }
  const { id, method, params } = msg;
  if (method === "initialize") {
    send({
      jsonrpc: "2.0",
      id,
      result: {
        protocolVersion: 1,
        agentInfo: { name: "Antigravity ACP Server", version: "1.5.11" },
        agentCapabilities: { loadSession: true, sessionCapabilities: { resume: {} }, promptCapabilities: { image: true, embeddedContext: true } },
        authMethods: [{ id: "oauth-personal", name: "Google" }]
      }
    });
  } else if (method === "authenticate") {
    send({ jsonrpc: "2.0", id, result: {} });
  } else if (method === "session/new" || method === "session/load" || method === "session/resume") {
    send({
      jsonrpc: "2.0",
      id,
      result: {
        sessionId: "mock-session-1",
        modes: { currentModeId: "default", availableModes: [{ id: "default", name: "Default" }, { id: "auto_edit", name: "Auto edit" }, { id: "yolo", name: "YOLO" }] },
        models: { currentModelId: "gemini-test-low", availableModels: [{ modelId: "gemini-test-low", name: "Gemini Test Low" }, { modelId: "gemini-test-high", name: "Gemini Test High" }] },
        configOptions: [{ id: "model", name: "Model", category: "model", type: "select", currentValue: "gemini-test-low", options: [{ value: "gemini-test-low", name: "Gemini Test Low" }, { value: "gemini-test-high", name: "Gemini Test High" }] }]
      }
    });
  } else if (method === "session/set_config_option" || method === "session/set_mode" || method === "session/close") {
    send({ jsonrpc: "2.0", id, result: {} });
  } else if (method === "session/cancel") {
    if (activePromptId !== null) {
      const pid = activePromptId; activePromptId = null;
      send({ jsonrpc: "2.0", id: pid, result: { stopReason: "cancelled" } });
    }
  } else if (method === "session/prompt") {
    const sid = params.sessionId;
    const upd = (u) => send({ jsonrpc: "2.0", method: "session/update", params: { sessionId: sid, update: u } });
    const req = (m, p, cb) => { const rid = nextReq++; pending.set(rid, cb); send({ jsonrpc: "2.0", id: rid, method: m, params: p }); };
    if (scenario === "text_reasoning") {
      upd({ sessionUpdate: "agent_thought_chunk", content: { type: "text", text: "Thinking carefully." } });
      upd({ sessionUpdate: "agent_message_chunk", content: { type: "text", text: "Hello " } });
      upd({ sessionUpdate: "agent_message_chunk", content: { type: "text", text: "world!" } });
      send({ jsonrpc: "2.0", id, result: { stopReason: "end_turn" } });
    } else if (scenario === "tools_command_edit") {
      upd({ sessionUpdate: "tool_call", toolCallId: "tc-cmd-1", title: "run_command", kind: "execute", status: "in_progress", rawInput: { CommandLine: "echo hi", Cwd: "/workspace" } });
      upd({ sessionUpdate: "tool_call_update", toolCallId: "tc-cmd-1", status: "completed", rawOutput: { output: "hi\n", exit_code: 0 } });
      upd({ sessionUpdate: "tool_call", toolCallId: "tc-edit-1", title: "edit_file", kind: "edit", status: "in_progress", locations: [{ path: "/workspace/a.txt" }], content: [{ type: "diff", path: "/workspace/a.txt", oldText: "old\n", newText: "new\n" }] });
      upd({ sessionUpdate: "tool_call_update", toolCallId: "tc-edit-1", status: "completed" });
      send({ jsonrpc: "2.0", id, result: { stopReason: "end_turn" } });
    } else if (scenario === "plan_and_update_steps") {
      upd({ sessionUpdate: "plan", entries: [{ content: "Inspect code", priority: "high", status: "completed" }, { content: "Write patch", priority: "medium", status: "in_progress" }] });
      upd({ sessionUpdate: "tool_call", toolCallId: "tc-steps-1", title: "update_steps", kind: "other", status: "completed", rawInput: { steps: [{ title: "Step one", status: "done" }, { title: "Step two", status: "in_progress" }] } });
      send({ jsonrpc: "2.0", id, result: { stopReason: "end_turn" } });
    } else if (scenario === "approval_allow" || scenario === "approval_deny" || scenario === "approval_always_warning") {
      const opts = scenario === "approval_always_warning"
        ? [{ optionId: "allow_once", name: "Allow once", kind: "allow_once" }, { optionId: "allow_always", name: "Allow always", kind: "allow_always", _meta: { "agy.security.warning": { title: "Wide access", message: "Allows shell commands without prompting." } } }, { optionId: "reject_once", name: "Reject", kind: "reject_once" }]
        : [{ optionId: "allow_once", name: "Allow once", kind: "allow_once" }, { optionId: "reject_once", name: "Reject", kind: "reject_once" }];
      req("session/request_permission", { sessionId: sid, toolCall: { toolCallId: "tc-perm", title: "Run command", kind: "execute", status: "pending", rawInput: { CommandLine: "echo hi" } }, options: opts }, () => {
        send({ jsonrpc: "2.0", id, result: { stopReason: "end_turn" } });
      });
    } else if (scenario === "question_interaction") {
      req("session/request_permission", { sessionId: sid, toolCall: { toolCallId: "interaction_q1", title: "Which color?", status: "pending", rawInput: {} }, options: [{ optionId: "1", name: "Red", kind: "allow_once" }, { optionId: "2", name: "Blue", kind: "allow_once" }] }, () => {
        send({ jsonrpc: "2.0", id, result: { stopReason: "end_turn" } });
      });
    } else if (scenario === "question_elicitation") {
      req("elicitation/create", { sessionId: sid, message: "Pick a color", mode: "form", requestedSchema: { type: "object", properties: { color: { type: "string", title: "Color", oneOf: [{ const: "red", title: "Red" }, { const: "blue", title: "Blue" }] } }, required: ["color"] } }, () => {
        send({ jsonrpc: "2.0", id, result: { stopReason: "end_turn" } });
      });
    } else if (scenario === "interrupt") {
      activePromptId = id;
      upd({ sessionUpdate: "agent_message_chunk", content: { type: "text", text: "Partial..." } });
    } else if (scenario === "resume") {
      upd({ sessionUpdate: "agent_message_chunk", content: { type: "text", text: "Resumed ok" } });
      send({ jsonrpc: "2.0", id, result: { stopReason: "end_turn" } });
    } else if (scenario === "quota_error") {
      send({ jsonrpc: "2.0", id, result: { stopReason: "refusal" } });
    } else if (scenario === "sign_in_needed") {
      send({ jsonrpc: "2.0", id, error: { code: -32000, message: "Authentication required" } });
    } else if (scenario === "process_crash") {
      // Node's side of this capture fails the prompt with a defect, not an exit.
      send({ jsonrpc: "2.0", id, error: { code: -32603, message: "Simulated ACP process crash" } });
    } else if (scenario === "subagent_forwarded") {
      upd({ sessionUpdate: "tool_call", toolCallId: "trajectory:4", title: "Running invoke_subagent", kind: "other", status: "in_progress" });
      upd({ sessionUpdate: "tool_call_update", toolCallId: "trajectory:4", status: "completed", rawOutput: "Subagent finished." });
      send({ jsonrpc: "2.0", id, result: { stopReason: "end_turn" } });
    }
  }
});
"#;

fn live_antigravity(scenario: &str, cwd_override: Option<&str>) -> Result<(), Box<dyn Error>> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async move {
        let tmp_dir = std::env::temp_dir().join("ocean-agy-probe");
        std::fs::create_dir_all(&tmp_dir)?;
        let script_path = tmp_dir.join("agy_probe_agent.cjs");
        std::fs::write(&script_path, AGY_PROBE_AGENT_JS)?;
        let worktree_path = cwd_override
            .map(Value::from)
            .unwrap_or_else(|| json!(tmp_dir));
        let runtime_mode = if scenario.starts_with("approval_") || scenario.starts_with("question_")
        {
            "approval-required"
        } else {
            "full-access"
        };
        let cfg = ProviderConfig {
            kind: ProviderKind::Codex,
            instance_id: "antigravity-test".into(),
            binary_path: "node".into(),
            launch_args: format!("\"{}\"", script_path.to_string_lossy().replace('\\', "/")),
            home_path: String::new(),
            host_environment: base_host_env(),
            instance_environment: vec![("AGY_SCENARIO".into(), Some(scenario.into()))],
            attachments_dir: tmp_dir.clone(),
            server_cwd: tmp_dir.clone(),
            client_version: "1.0.0".into(),
            model_aliases: Default::default(),
            settings: Default::default(),
        };
        let open_input = json!({
            "threadId": format!("thread-agy-{scenario}"),
            "providerSessionId": "ps-agy-test",
            "modelSelection": { "instanceId": "antigravity-test", "model": "gemini-test-low" },
            "runtimePolicy": { "runtimeMode": runtime_mode, "interactionMode": "default", "cwd": tmp_dir },
        });
        let (tx, mut rx) = mpsc::channel(512);
        let flavor = Arc::new(AntigravityFlavor::default());
        let session = AcpSession::open(cfg, probe_hooks(), flavor, &open_input, tx).await?;
        let p_thread = session
            .ensure_thread(&json!({
                "threadId": format!("thread-agy-{scenario}"),
                "title": format!("AGY {scenario}"),
                "modelSelection": { "instanceId": "antigravity-test", "model": "gemini-test-low" },
                "runtimePolicy": { "runtimeMode": runtime_mode, "interactionMode": "default", "cwd": tmp_dir },
                "providerSessionId": "ps-agy-test",
            }))
            .await?;
        let mut events = Vec::new();
        let turn_input = json!({
            "appThread": {
                "id": format!("thread-agy-{scenario}"),
                "projectId": "project:adapter-harness",
                "title": format!("AGY {scenario}"),
                "modelSelection": { "instanceId": "antigravity-test", "model": "gemini-test-low" },
                "runtimeMode": runtime_mode,
                "interactionMode": "default",
                "branch": Value::Null,
                "worktreePath": worktree_path,
            },
            "threadId": format!("thread-agy-{scenario}"),
            "runId": "run-agy-1",
            "attemptId": "run-attempt-agy-1:1",
            "runOrdinal": 1,
            "providerTurnOrdinal": 1,
            "rootNodeId": "node-agy-root-1",
            "providerThread": p_thread,
            "message": { "text": "Run scenario", "attachments": [] },
            "modelSelection": { "instanceId": "antigravity-test", "model": "gemini-test-low" },
            "runtimePolicy": { "runtimeMode": runtime_mode, "interactionMode": "default", "cwd": tmp_dir },
        });
        let turn_session = Arc::clone(&session);
        let turn_input_cloned = turn_input.clone();
        let mut turn_task =
            tokio::spawn(async move { turn_session.start_turn(&turn_input_cloned).await });
        let mut interrupted = false;
        let mut started = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            tokio::select! {
                res = &mut turn_task, if !started => {
                    started = true;
                    if let Ok(Err(e)) = res {
                        events.push(json!({ "type": "probe.start_turn_error", "message": e.to_string() }));
                        break;
                    }
                }
                msg = tokio::time::timeout(deadline.saturating_duration_since(tokio::time::Instant::now()), rx.recv()) => {
                    match msg {
                        Ok(Some(SessionEvent::Provider(ev))) => {
                            let is_term = is_turn_terminal(&ev);
                            let is_assistant = is_assistant_item(&ev);
                            let is_req = is_pending_request(&ev);
                            let req_id = ev
                                .get("runtimeRequest")
                                .and_then(|r| r.get("id"))
                                .and_then(Value::as_str)
                                .map(String::from);
                            events.push(ev);
                            if scenario == "interrupt" && !interrupted && is_assistant {
                                interrupted = true;
                                let _ = session.interrupt_turn(&json!({ "threadId": format!("thread-agy-{scenario}") })).await;
                            }
                            if is_req
                                && let Some(rid) = req_id
                            {
                                let payload = match scenario {
                                    "approval_deny" => json!({ "requestId": rid, "decision": "decline" }),
                                    "approval_always_warning" => json!({ "requestId": rid, "decision": "acceptForSession" }),
                                    "question_interaction" => json!({ "requestId": rid, "answers": { "interaction_q1": "2" } }),
                                    "question_elicitation" => json!({ "requestId": rid, "answers": { "color": "blue" } }),
                                    _ => json!({ "requestId": rid, "decision": "accept" }),
                                };
                                let _ = session.respond_to_request(&payload).await;
                            }
                            if is_term {
                                break;
                            }
                        }
                        Ok(Some(SessionEvent::Failed { reason: msg, .. })) => {
                            events.push(json!({ "type": "probe.session_failed", "message": msg }));
                            break;
                        }
                        Ok(Some(_)) => {}
                        Ok(None) | Err(_) => break,
                    }
                }
            }
        }
        while let Ok(SessionEvent::Provider(ev)) = rx.try_recv() {
            events.push(ev);
        }
        let _ = session.close().await;
        println!("{}", json!({ "events": events }));
        Ok(())
    })
}
