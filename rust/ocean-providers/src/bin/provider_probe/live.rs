//! `provider_probe live`: runs a live adapter against the fake provider program
//! with the adapter calls Node's orchestrator made, and prints what came out.
//! Used by `scripts/rust-compare/exact-parity.ts --live`.

use std::{
    collections::{HashMap, VecDeque},
    error::Error,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use ocean_providers::live::{
    self, Environment, Hooks, LiveError, LiveSession, McpSessions, ProviderConfig,
    ProviderInstance, ProviderKind, SessionEvent, ToolApprovals,
};
use serde_json::{Map, Value, json};
use tokio::{sync::watch, task::JoinHandle};

/// The last "waiting" the fake sent: how many so far, and what for.
type Waiting = (u64, String);

const PATIENCE: Duration = Duration::from_secs(20);

/// Ocean's server has saved no approval yet, and can save one.
struct NoneSaved;

impl ToolApprovals for NoneSaved {
    fn saved(&self, _approval: &Value) -> Option<bool> {
        Some(false)
    }
    fn save(&self, _approval: &Value) -> bool {
        true
    }
}

/// The same Ocean MCP session for every thread, as the Node run is given.
struct OneSession(Value);

impl McpSessions for OneSession {
    fn read(&self, _thread_id: &str) -> Option<Value> {
        Some(self.0.clone())
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

struct Call {
    method: String,
    input: Value,
    result: Value,
}

pub fn config(
    kind: ProviderKind,
    setup: &Value,
    log: &str,
    state: &str,
    aliases: HashMap<String, String>,
) -> ProviderConfig {
    let host_environment: Environment = setup["hostEnvironment"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(name, value)| Some((name.clone(), value.as_str()?.to_string())))
        .collect();
    let instance_environment = setup["instanceEnvironment"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|variable| {
            let name = variable["name"].as_str()?.to_string();
            let value = match name.as_str() {
                "OCEAN_FAKE_LOG" => Some(log.to_string()),
                "OCEAN_FAKE_STATE" => Some(state.to_string()),
                _ => variable["value"].as_str().map(String::from),
            };
            Some((name, value))
        })
        .chain([("OCEAN_FAKE_MARK".to_string(), Some("1".to_string()))])
        .collect();
    let path = |name: &str| PathBuf::from(setup[name].as_str().unwrap_or_default());
    ProviderConfig {
        kind,
        instance_id: kind.driver().into(),
        binary_path: setup["binaryPath"].as_str().unwrap_or_default().into(),
        launch_args: setup["launchArgs"].as_str().unwrap_or_default().into(),
        home_path: String::new(),
        host_environment,
        instance_environment,
        attachments_dir: path("attachmentsDir"),
        server_cwd: path("serverCwd"),
        client_version: setup["version"].as_str().unwrap_or_default().into(),
        model_aliases: aliases,
        settings: setup["settings"].clone(),
    }
}

/// The frames a call leads the client to send; empty when it sends nothing.
fn sends(kind: ProviderKind, method: &str) -> &'static [&'static str] {
    if kind == ProviderKind::Claude {
        // Claude's threads are only records until a turn starts a process.
        return match method {
            "startTurn" | "resumeTurn" | "compactThread" | "steerTurn" => &["prompt.offer"],
            "interruptTurn" => &["query.interrupt"],
            "respondToRuntimeRequest" => &["permission.response"],
            "stopSubagent" => &["query.stop_task"],
            _ => &[],
        };
    }
    match method {
        "ensureThread" | "resumeThread" => {
            &["initialize", "config/read", "thread/start", "thread/resume"]
        }
        "applyThreadTitle" => &["thread/name/set"],
        "startTurn" | "resumeTurn" => &[
            "thread/name/set",
            "config/read",
            "turn/start",
            "thread/goal/get",
            "initialize",
            "prompt.offer",
        ],
        "compactThread" => &["thread/compact/start", "prompt.offer"],
        "steerTurn" => &["turn/steer", "prompt.offer"],
        "interruptTurn" => &["turn/interrupt", "thread/goal/set", "query.interrupt"],
        "respondToRuntimeRequest" => &["", "permission.response"],
        "rollbackThread" => &["thread/read", "turn/interrupt", "initialize"],
        "forkThread" => &["config/read", "thread/fork", "initialize"],
        _ => &[],
    }
}

async fn perform(
    session: Arc<dyn LiveSession>,
    method: &str,
    input: &Value,
) -> Result<Value, LiveError> {
    match method {
        "ensureThread" => session.ensure_thread(input).await,
        "resumeThread" => session.resume_thread(input).await,
        "rollbackThread" => session.rollback_thread(input).await,
        "forkThread" => session.fork_thread(input).await,
        "applyThreadTitle" => session.set_thread_title(input).await.map(|()| Value::Null),
        "startTurn" => session.start_turn(input).await.map(|()| Value::Null),
        "resumeTurn" => {
            let mut input = input.clone();
            input["resume"] = json!(true);
            session.start_turn(&input).await.map(|()| Value::Null)
        }
        "compactThread" => session.compact_thread(input).await.map(|()| Value::Null),
        "steerTurn" => session.steer_turn(input).await.map(|()| Value::Null),
        "interruptTurn" => session.interrupt_turn(input).await.map(|()| Value::Null),
        "respondToRuntimeRequest" => session
            .respond_to_request(input)
            .await
            .map(|()| Value::Null),
        "stopSubagent" => session
            .stop_subagent(input)
            .await
            .map(|outcome| outcome.unwrap_or_default()),
        _ => Ok(Value::Null),
    }
}

/// What the host's calls came with.
struct Recording {
    kind: ProviderKind,
    calls: Vec<Call>,
    setup: Value,
    aliases: HashMap<String, String>,
    uuids: VecDeque<String>,
    log: String,
    state: String,
    /// Node's side ran with a clock that stands still, so no delayed flush fired there.
    stopped_clock: bool,
}

async fn drive(recording: Recording) -> Result<Value, Box<dyn Error>> {
    let Recording {
        kind,
        calls,
        setup,
        aliases,
        uuids,
        log,
        state,
        stopped_clock,
    } = recording;
    let events = Arc::new(Mutex::new(Vec::<Value>::new()));
    let times = Arc::new(Mutex::new(Vec::<u64>::new()));
    let errors = Arc::new(Mutex::new(Vec::<String>::new()));
    let results = Arc::new(Mutex::new(Map::new()));
    let (waiting, mut waited) = watch::channel::<Waiting>((0, String::new()));
    let waiting = Arc::new(waiting);
    let uuids = Arc::new(Mutex::new(uuids));
    let (continuations, mut continued) = watch::channel(0u64);
    let continuations = Arc::new(continuations);
    let mut taken = 0u64;
    let sessions: VecDeque<String> = calls
        .iter()
        .filter(|call| call.method == "ensureThread")
        .filter_map(|call| {
            call.result["nativeThreadRef"]["nativeId"]
                .as_str()
                .map(String::from)
        })
        .collect();
    let sessions = Arc::new(Mutex::new(sessions));
    let mut hooks = Hooks {
        session_id: Arc::new(move || {
            sessions
                .lock()
                .ok()
                .and_then(|mut ids| ids.pop_front())
                .unwrap_or_else(live::random_uuid)
        }),
        uuid: Arc::new(move || {
            let Ok(mut uuids) = uuids.lock() else {
                return String::new();
            };
            if uuids.len() > 1 {
                uuids.pop_front().unwrap_or_default()
            } else {
                uuids.front().cloned().unwrap_or_default()
            }
        }),
        ..Hooks::default()
    };
    hooks.text_timers = !stopped_clock;
    if setup["promptSuggestions"] == true {
        hooks.prompt_suggestions = Arc::new(|| true);
    }
    if setup["mcpSession"].is_object() {
        hooks.mcp = Arc::new(OneSession(setup["mcpSession"].clone()));
        hooks.approvals = Arc::new(NoneSaved);
    }
    let marks = Arc::clone(&waiting);
    hooks.traffic = Some(Arc::new(move |_, frame: &Value| {
        let method = if frame["method"] == "$/fake/waiting" {
            &frame["params"]["method"]
        } else if frame["type"] == "$fake_waiting" {
            &frame["method"]
        } else {
            return;
        };
        let method = method.as_str().unwrap_or_default().to_string();
        marks.send_modify(|state| *state = (state.0 + 1, method));
    }));

    // One instance for the recording, as the server holds it.
    let instance = ProviderInstance::new(
        config(kind, &setup, &log, &state, aliases.clone()),
        hooks.clone(),
    );
    let mut session: Option<Arc<dyn LiveSession>> = None;
    let mut running: Option<JoinHandle<()>> = None;
    let mut readers = Vec::new();
    let mut used = 0u64;
    for (index, call) in calls.into_iter().enumerate() {
        if call.method == "openSession" {
            if let Some(task) = running.take() {
                let _ = tokio::time::timeout(PATIENCE, task).await;
            }
            if let Some(previous) = session.take() {
                // Let the recorded frames arrive before the process goes.
                let _ = tokio::time::timeout(
                    PATIENCE,
                    waited.wait_for(|w| w.1.is_empty() || w.1 == "$end"),
                )
                .await;
                previous.close().await?;
            }
            let (opened, mut receiver) = instance.open(&call.input).await?;
            let events = Arc::clone(&events);
            let times = Arc::clone(&times);
            let errors = Arc::clone(&errors);
            let continuations = Arc::clone(&continuations);
            readers.push(tokio::spawn(async move {
                while let Some(event) = receiver.recv().await {
                    match event {
                        SessionEvent::Provider(event) => {
                            if let (Ok(mut events), Ok(mut times)) = (events.lock(), times.lock()) {
                                events.push(event);
                                times.push(now_ms());
                            }
                        }
                        SessionEvent::ContinuationRequested { .. } => {
                            continuations.send_modify(|count| *count += 1);
                        }
                        SessionEvent::Failed { reason, .. } => {
                            if let Ok(mut errors) = errors.lock() {
                                errors.push(format!("session failed: {reason}"));
                            }
                        }
                    }
                }
            }));
            session = Some(opened);
            continue;
        }
        // The scenario let a held frame go here.
        if call.method == "gateReleased" {
            let label = call.input["label"].as_str().unwrap_or_default();
            let wanted = format!("gate:{label}");
            let reached = |w: &Waiting| w.0 > used && w.1 == wanted;
            let seen = tokio::time::timeout(PATIENCE, waited.wait_for(reached))
                .await
                .ok()
                .and_then(Result::ok)
                .map(|seen| seen.0);
            match seen {
                Some(seen) => used = seen,
                None => {
                    if let Ok(mut errors) = errors.lock() {
                        errors.push(format!("the fake never held {label}"));
                    }
                }
            }
            let name: String = label
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                .collect();
            std::fs::write(format!("{state}.release.{name}"), "")?;
            continue;
        }
        let Some(session) = session.clone() else {
            continue;
        };
        if let Some(mut task) = running.take()
            && tokio::time::timeout(PATIENCE, &mut task).await.is_err()
            && let Ok(mut errors) = errors.lock()
        {
            errors.push(format!("the call before {} did not return", call.method));
        }
        let continuation = call.input["message"]["creationSource"] == "provider"
            && call.input["message"]["createdBy"] == "agent";
        if continuation {
            let asked = tokio::time::timeout(PATIENCE, continued.wait_for(|n| *n > taken))
                .await
                .is_ok_and(|seen| seen.is_ok());
            // Frames up to the next send, or up to a held one, are in.
            let idle = |w: &Waiting| w.0 > used;
            let drained = tokio::time::timeout(PATIENCE, waited.wait_for(idle))
                .await
                .is_ok_and(|seen| seen.is_ok());
            taken += 1;
            if (!asked || !drained)
                && let Ok(mut errors) = errors.lock()
            {
                errors.push(format!(
                    "call {index}: the provider asked for no continuation"
                ));
            }
        }
        let expected = sends(kind, &call.method);
        // A replay delivers every frame up to the next thing the host sends
        // before the host acts, so a call that sends nothing waits for that too.
        if kind == ProviderKind::Claude && expected.is_empty() {
            let started = std::time::Instant::now();
            while started.elapsed() < PATIENCE && session.process_id() != 0 {
                let idle = |w: &Waiting| w.0 > used && !w.1.starts_with("gate:");
                if tokio::time::timeout(Duration::from_millis(20), waited.wait_for(idle))
                    .await
                    .is_ok()
                {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if !expected.is_empty() && !continuation {
            // At "$end" the script takes nothing more, as when Node's call sent nothing.
            let wanted =
                |w: &Waiting| w.0 > used && (w.1 == "$end" || expected.contains(&w.1.as_str()));
            let started = std::time::Instant::now();
            let mut seen = None;
            // A Claude process that ended, or has not started, says nothing.
            let mut silent = false;
            while seen.is_none() && !silent && started.elapsed() < PATIENCE {
                seen = tokio::time::timeout(Duration::from_millis(20), waited.wait_for(wanted))
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .map(|seen| seen.0);
                silent =
                    seen.is_none() && kind == ProviderKind::Claude && session.process_id() == 0;
            }
            if let Some(seen) = seen {
                used = seen;
            } else if silent {
                // The next process's first wait is this call's.
                used += 1;
                tokio::time::sleep(Duration::from_millis(100)).await;
            } else {
                let now = waited.borrow().1.clone();
                if let Ok(mut errors) = errors.lock() {
                    errors.push(format!(
                        "call {index} {}: the fake was waiting for {now:?}",
                        call.method
                    ));
                }
            }
        }
        let errors = Arc::clone(&errors);
        let results = Arc::clone(&results);
        running = Some(tokio::spawn(async move {
            match perform(session, &call.method, &call.input).await {
                Ok(result) => {
                    if !result.is_null()
                        && let Ok(mut results) = results.lock()
                    {
                        results.insert(index.to_string(), result);
                    }
                }
                Err(error) => {
                    if let Ok(mut errors) = errors.lock() {
                        errors.push(format!("{}: {error}", call.method));
                    }
                }
            }
        }));
    }
    if let Some(task) = running.take() {
        let _ = tokio::time::timeout(PATIENCE, task).await;
    }
    // The recording is over when the fake says so, or has ended.
    let started = std::time::Instant::now();
    while started.elapsed() < PATIENCE {
        let done = tokio::time::timeout(
            Duration::from_millis(20),
            waited.wait_for(|w| w.1 == "$end"),
        )
        .await
        .is_ok();
        let ended = session
            .as_ref()
            .is_none_or(|session| session.process_id() == 0);
        if done || ended {
            break;
        }
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    if let Some(session) = session.take() {
        session.close().await?;
    }
    for reader in readers {
        let _ = tokio::time::timeout(Duration::from_secs(2), reader).await;
    }
    let events = events.lock().map(|e| e.clone()).unwrap_or_default();
    let errors = errors.lock().map(|e| e.clone()).unwrap_or_default();
    let results = results.lock().map(|r| r.clone()).unwrap_or_default();
    let times = times.lock().map(|t| t.clone()).unwrap_or_default();
    Ok(json!({ "events": events, "times": times, "errors": errors, "results": results }))
}

pub fn run(args: &[String]) -> Result<(), Box<dyn Error>> {
    let [provider, host, log, state] = args else {
        return Err("Usage: provider_probe live <codex|claude> <host.json> <log> <state>".into());
    };
    let kind = match provider.as_str() {
        "codex" => ProviderKind::Codex,
        _ => ProviderKind::Claude,
    };
    let host: Vec<Value> = serde_json::from_str(&std::fs::read_to_string(host)?)?;
    let mut calls = Vec::new();
    let mut setup = Value::Null;
    let mut aliases = HashMap::new();
    let mut uuids = VecDeque::new();
    let mut stopped_clock = false;
    for call in host {
        let method = call["method"].as_str().unwrap_or_default().to_string();
        let input = call["input"].clone();
        match method.as_str() {
            "liveSetup" => setup = input,
            "stoppedClock" => stopped_clock = true,
            // The probe applies the catalog itself.
            "compiledModels" | "gatedLabels" => {}
            "allocatedUuids" => uuids.extend(
                input
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|uuid| uuid.as_str().map(String::from)),
            ),
            "modelAliases" => aliases.extend(
                input
                    .as_object()
                    .into_iter()
                    .flatten()
                    .filter_map(|(name, slug)| Some((name.clone(), slug.as_str()?.to_string()))),
            ),
            _ => calls.push(Call {
                method,
                input,
                result: call["result"].clone(),
            }),
        }
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let output = runtime.block_on(drive(Recording {
        kind,
        calls,
        setup,
        aliases,
        uuids,
        log: log.clone(),
        state: state.clone(),
        stopped_clock,
    }))?;
    println!("{output}");
    Ok(())
}
