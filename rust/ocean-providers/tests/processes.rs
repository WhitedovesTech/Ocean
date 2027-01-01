//! What happens to provider programs: started on demand, ended when idle or on
//! shutdown, and never left behind, whatever they do. `fake_provider` stands in
//! for `codex` and `claude`; every test has its own home folder.

#![forbid(unsafe_code)]
#![cfg(windows)]

use std::{
    error::Error,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use ocean_providers::live::status::antigravity_profile_directory;
use ocean_providers::live::{
    Environment, Hooks, IdleRules, Limits, LiveAdapter, LiveError, LiveSession, ProviderConfig,
    ProviderInstance, ProviderKind, SessionEvent, SessionManager,
    process::{ProcessError, Program, ProgramSpec},
};
use serde_json::{Value, json};
use tokio::sync::mpsc::Receiver;

type TestResult = Result<(), Box<dyn Error + Send + Sync>>;

const FAKE: &str = env!("CARGO_BIN_EXE_fake_provider");
const WAIT: Duration = Duration::from_secs(30);

struct Home {
    root: PathBuf,
}

impl Home {
    fn new(name: &str) -> std::io::Result<Self> {
        let root = std::env::temp_dir().join(format!(
            "ocean-processes-{name}-{}",
            ocean_providers::live::random_uuid()
        ));
        std::fs::create_dir_all(&root)?;
        Ok(Self { root })
    }

    fn text(&self, name: &str) -> String {
        self.root.join(name).to_string_lossy().into_owned()
    }

    /// Only what a Windows program needs, and a home of its own.
    fn environment(&self) -> Environment {
        let home = self.root.to_string_lossy().into_owned();
        let system = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        [
            ("SystemRoot", system.clone()),
            ("PATH", format!(r"{system}\System32")),
            ("USERPROFILE", home.clone()),
            ("HOME", home.clone()),
            ("TEMP", home.clone()),
            ("TMP", home),
            ("HOST_SECRET", "from the host".to_string()),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_string(), value))
        .collect()
    }

    fn config(&self, kind: ProviderKind, fault: &str) -> ProviderConfig {
        let (folder, driver) = match kind {
            ProviderKind::Claude => ("claude_transcript.ndjson", "claudeAgent"),
            _ => ("codex_transcript.ndjson", "codex"),
        };
        let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../apps/server/testkit/fixtures/simple")
            .join(folder);
        let variable = |name: &str, value: String| (name.to_string(), Some(value));
        ProviderConfig {
            kind,
            instance_id: driver.into(),
            binary_path: FAKE.into(),
            launch_args: String::new(),
            home_path: String::new(),
            host_environment: self.environment(),
            instance_environment: vec![
                variable("OCEAN_FAKE_SCRIPT", script.to_string_lossy().into_owned()),
                variable("OCEAN_FAKE_LOG", self.text("fake.log")),
                variable("OCEAN_FAKE_STATE", self.text("fake.state")),
                variable("OCEAN_FAKE_FAULT", fault.to_string()),
                variable("INSTANCE_SECRET", "from the instance".to_string()),
                ("HOST_SECRET".to_string(), None),
            ],
            attachments_dir: self.root.join("attachments"),
            server_cwd: self.root.clone(),
            client_version: "0.0.0".into(),
            model_aliases: Default::default(),
            settings: Default::default(),
        }
    }

    fn log(&self) -> Vec<Value> {
        std::fs::read_to_string(self.root.join("fake.log"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    fn open_input(&self, id: &str) -> Value {
        json!({
            "threadId": "thread:test",
            "providerSessionId": id,
            "modelSelection": { "model": "gpt-6-luna" },
            "runtimePolicy": self.policy(),
        })
    }

    fn policy(&self) -> Value {
        json!({
            "runtimeMode": "full-access",
            "interactionMode": "default",
            "cwd": self.root.to_string_lossy(),
        })
    }

    fn thread_input(&self) -> Value {
        json!({
            "threadId": "thread:test",
            "title": "Test",
            "modelSelection": { "model": "gpt-6-luna" },
            "runtimePolicy": self.policy(),
        })
    }

    fn turn_input(&self, thread: &Value) -> Value {
        json!({
            "threadId": "thread:test",
            "runId": "run:test:1",
            "runOrdinal": 1,
            "providerTurnOrdinal": 1,
            "attemptId": "attempt:1",
            "rootNodeId": "node:1",
            "providerThread": thread,
            "appThread": { "title": "Test", "lineage": {} },
            "message": {
                "messageId": "message:1",
                "text": "Respond with the following text: fixture simple ok",
                "attachments": [],
                "createdBy": "user",
                "creationSource": "web",
            },
            "modelSelection": { "model": "gpt-6-luna" },
            "runtimePolicy": self.policy(),
        })
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        // A just-ended program can hold its folder for a moment.
        for _ in 0..50 {
            if std::fs::remove_dir_all(&self.root).is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

fn hooks(limits: Limits) -> Hooks {
    Hooks {
        limits,
        ..Hooks::default()
    }
}

// Generous enough that a busy machine does not look like a hung program.
fn quick() -> Limits {
    Limits {
        initialize: Duration::from_secs(15),
        request: Duration::from_secs(15),
        boot: Duration::from_secs(15),
        control: Duration::from_secs(15),
        write: Duration::from_secs(15),
        ..Limits::default()
    }
}

/// Collects a session's events on their own task, as a host does.
fn collect(mut events: Receiver<SessionEvent>) -> Arc<Mutex<Vec<SessionEvent>>> {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    tokio::spawn(async move {
        while let Some(event) = events.recv().await {
            if let Ok(mut sink) = sink.lock() {
                sink.push(event);
            }
        }
    });
    seen
}

async fn until(mut done: impl FnMut() -> bool) -> bool {
    tokio::time::timeout(WAIT, async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .is_ok()
}

fn failed(events: &Mutex<Vec<SessionEvent>>) -> Option<String> {
    events.lock().ok()?.iter().find_map(|event| match event {
        SessionEvent::Failed { reason, .. } => Some(reason.clone()),
        _ => None,
    })
}

fn completed_turns(events: &Mutex<Vec<SessionEvent>>) -> usize {
    events.lock().map_or(0, |events| {
        events
            .iter()
            .filter(|event| {
                matches!(event, SessionEvent::Provider(event)
                    if event["type"] == "turn.terminal" && event["status"] == "completed")
            })
            .count()
    })
}

fn alive(pid: u32) -> bool {
    ocean_windows::processes()
        .map(|processes| processes.iter().any(|process| process.id == pid))
        .unwrap_or(true)
}

async fn open(
    home: &Home,
    kind: ProviderKind,
    fault: &str,
    limits: Limits,
) -> Result<(Arc<dyn LiveSession>, Arc<Mutex<Vec<SessionEvent>>>), LiveError> {
    let instance = ProviderInstance::new(home.config(kind, fault), hooks(limits));
    let (session, events) = instance.open(&home.open_input("session:1")).await?;
    Ok((session, collect(events)))
}

async fn run_turn(home: &Home, session: &Arc<dyn LiveSession>) -> Result<(), LiveError> {
    let thread = session.ensure_thread(&home.thread_input()).await?;
    session.start_turn(&home.turn_input(&thread)).await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_codex_turn_runs_and_nothing_stays_behind() -> TestResult {
    let home = Home::new("turn")?;
    let (session, events) = open(&home, ProviderKind::Codex, "grandchild", quick()).await?;
    let pid = session.process_id();
    run_turn(&home, &session).await?;
    assert!(until(|| completed_turns(&events) == 1).await);
    assert!(
        session.running_processes() >= 2,
        "the grandchild is in the job"
    );
    let grandchild = home
        .log()
        .iter()
        .find_map(|line| line["grandchild"].as_u64())
        .ok_or("no grandchild")? as u32;
    assert!(alive(grandchild));

    session.close().await?;
    assert_eq!(session.running_processes(), 0);
    assert!(until(|| !alive(pid) && !alive(grandchild)).await);
    assert_eq!(failed(&events), None, "closing is not a failure");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn the_program_gets_the_configured_environment_and_nothing_else() -> TestResult {
    let home = Home::new("environment")?;
    let (session, _events) = open(&home, ProviderKind::Codex, "", quick()).await?;
    session.ensure_thread(&home.thread_input()).await?;
    session.close().await?;
    let start = home.log().remove(0);
    let given = start["start"]["env"].as_object().ok_or("no start record")?;
    assert_eq!(given["INSTANCE_SECRET"], "from the instance");
    // An unresolved secret reference removes the inherited value.
    assert!(!given.contains_key("HOST_SECRET"));
    assert_eq!(given["CODEX_INTERNAL_ORIGINATOR_OVERRIDE"], "Ocean");
    let mut names: Vec<&str> = given.keys().map(String::as_str).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "CODEX_INTERNAL_ORIGINATOR_OVERRIDE",
            "HOME",
            "INSTANCE_SECRET",
            "OCEAN_FAKE_FAULT",
            "OCEAN_FAKE_LOG",
            "OCEAN_FAKE_SCRIPT",
            "OCEAN_FAKE_STATE",
            "PATH",
            "SystemRoot",
            "TEMP",
            "TMP",
            "USERPROFILE",
        ],
        "nothing is inherited from the test process"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn claude_starts_no_program_before_its_first_turn() -> TestResult {
    let home = Home::new("demand")?;
    let (session, events) = open(&home, ProviderKind::Claude, "", quick()).await?;
    let thread = session.ensure_thread(&home.thread_input()).await?;
    assert_eq!(session.process_id(), 0);
    assert!(home.log().is_empty());

    session.start_turn(&home.turn_input(&thread)).await?;
    // The recording ends with the program, so wait for the turn itself.
    assert!(until(|| completed_turns(&events) == 1).await);
    session.close().await?;
    assert_eq!(session.running_processes(), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_program_that_hangs_is_ended() -> TestResult {
    let home = Home::new("hang")?;
    let (session, events) = open(&home, ProviderKind::Codex, "hang:initialize", quick()).await?;
    let pid = session.process_id();
    let result = session.ensure_thread(&home.thread_input()).await;
    assert!(matches!(
        result,
        Err(LiveError::Unresponsive(_) | LiveError::Ended(_))
    ));
    assert!(until(|| failed(&events).is_some()).await);
    assert!(session.ended());
    assert!(until(|| !alive(pid)).await);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_program_that_dies_fails_the_call_and_the_session() -> TestResult {
    let home = Home::new("die")?;
    let (session, events) = open(&home, ProviderKind::Codex, "exit:turn/start:3", quick()).await?;
    let pid = session.process_id();
    let result = run_turn(&home, &session).await;
    assert!(matches!(result, Err(LiveError::Ended(_))), "{result:?}");
    assert!(until(|| failed(&events).is_some()).await);
    let reason = failed(&events).unwrap_or_default();
    assert!(reason.contains("fake provider exits with 3"), "{reason}");
    assert!(!alive(pid));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn claude_dying_in_a_turn_settles_the_turn() -> TestResult {
    let home = Home::new("claude-die")?;
    let (session, events) = open(&home, ProviderKind::Claude, "exit:prompt:5", quick()).await?;
    let thread = session.ensure_thread(&home.thread_input()).await?;
    session.start_turn(&home.turn_input(&thread)).await?;
    let terminal = || {
        events.lock().is_ok_and(|events| {
            events.iter().any(|event| {
                matches!(event, SessionEvent::Provider(event)
                    if event["type"] == "turn.terminal" && event["status"] == "failed")
            })
        })
    };
    assert!(until(terminal).await);
    assert_eq!(session.running_processes(), 0);
    // The session lives on: the next turn starts a new process.
    assert!(!session.ended());
    session.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn broken_json_ends_a_codex_session() -> TestResult {
    let home = Home::new("garbage")?;
    let (session, events) = open(&home, ProviderKind::Codex, "garbage:initialize", quick()).await?;
    let pid = session.process_id();
    let result = session.ensure_thread(&home.thread_input()).await;
    assert!(result.is_err());
    assert!(until(|| failed(&events).is_some()).await);
    assert!(failed(&events).unwrap_or_default().contains("not JSON"));
    assert!(until(|| !alive(pid)).await);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_line_longer_than_the_limit_ends_the_session() -> TestResult {
    let home = Home::new("huge")?;
    let limits = Limits {
        line: 1 << 20,
        ..quick()
    };
    let (session, events) = open(
        &home,
        ProviderKind::Codex,
        "huge:initialize:4000000",
        limits,
    )
    .await?;
    assert!(session.ensure_thread(&home.thread_input()).await.is_err());
    assert!(until(|| failed(&events).is_some()).await);
    assert!(failed(&events).unwrap_or_default().contains("too long"));
    session.close().await?;
    assert_eq!(session.running_processes(), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_flood_of_diagnostics_does_not_block_the_program() -> TestResult {
    let home = Home::new("stderr")?;
    let limits = Limits {
        request: Duration::from_secs(30),
        ..quick()
    };
    let (session, events) = open(&home, ProviderKind::Codex, "stderr:turn/start", limits).await?;
    run_turn(&home, &session).await?;
    assert!(until(|| completed_turns(&events) == 1).await);
    session.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_slow_reader_holds_the_program_back_and_loses_nothing() -> TestResult {
    let home = Home::new("slow")?;
    let limits = Limits {
        events: 1,
        request: Duration::from_secs(30),
        ..quick()
    };
    // 4,000 lines of 4 KiB, far more than the pipe holds, before the reply.
    let instance = ProviderInstance::new(
        home.config(ProviderKind::Codex, "flood:turn/start:4000"),
        hooks(limits),
    );
    let (session, mut events) = instance.open(&home.open_input("session:1")).await?;
    let turn = {
        let session = Arc::clone(&session);
        let thread_input = home.thread_input();
        let template = home.turn_input(&Value::Null);
        tokio::spawn(async move {
            let thread = session.ensure_thread(&thread_input).await?;
            let mut input = template;
            input["providerThread"] = thread;
            session.start_turn(&input).await
        })
    };
    // Nothing is read for a while: the program must be held, not buffered.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!turn.is_finished());
    assert!(!home.log().iter().any(|line| line.get("flooded").is_some()));
    let mut completed = false;
    while !completed {
        let event = tokio::time::timeout(WAIT, events.recv())
            .await?
            .ok_or("the events ended early")?;
        completed = matches!(&event, SessionEvent::Provider(event)
            if event["type"] == "turn.terminal" && event["status"] == "completed");
    }
    turn.await??;
    session.close().await?;
    assert_eq!(session.running_processes(), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_program_that_reads_nothing_does_not_hang_the_writer() -> TestResult {
    let home = Home::new("no-read")?;
    let mut environment = home.environment();
    environment.insert("OCEAN_FAKE_FAULT".into(), "no_read".into());
    environment.insert(
        "OCEAN_FAKE_SCRIPT".into(),
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../apps/server/testkit/fixtures/simple/codex_transcript.ndjson")
            .to_string_lossy()
            .into_owned(),
    );
    let (program, _lines) = Program::start(
        ProgramSpec {
            program: FAKE.into(),
            args: Vec::new(),
            environment,
            cwd: Some(home.root.clone()),
            max_line: 1 << 20,
            write_timeout: Duration::from_secs(2),
        },
        None,
    )?;
    let result = program.send("x".repeat(8 << 20)).await;
    assert!(matches!(result, Err(ProcessError::Stuck)), "{result:?}");
    program.stop(Duration::from_millis(100)).await;
    assert_eq!(program.running(), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn idle_sessions_are_released_and_busy_ones_are_not() -> TestResult {
    let home = Home::new("idle")?;
    let manager = SessionManager::new(IdleRules {
        idle: Duration::from_millis(500),
        max_pin: Duration::from_secs(3600),
        ..IdleRules::default()
    });
    // This program accepts the turn and then says nothing more.
    let instance = ProviderInstance::new(home.config(ProviderKind::Codex, ""), hooks(quick()));
    let opened = manager
        .open(&instance, &home.open_input("session:1"))
        .await?;
    let session = opened.session;
    let events = collect(opened.events.ok_or("a first open has events")?);
    let pid = session.process_id();

    // One session, one process: a second open gives the same one.
    let again = manager
        .open(&instance, &home.open_input("session:1"))
        .await?;
    assert!(again.events.is_none());
    assert_eq!(again.session.process_id(), pid);

    let thread = session.ensure_thread(&home.thread_input()).await?;
    assert!(manager.release_idle().await.is_empty(), "not idle yet");
    session.start_turn(&home.turn_input(&thread)).await?;
    assert!(until(|| completed_turns(&events) == 1).await);
    assert!(
        until(|| session
            .idle_for()
            .is_some_and(|quiet| quiet.as_millis() >= 500))
        .await
    );
    assert_eq!(manager.release_idle().await, ["session:1"]);
    assert!(manager.is_empty());
    assert!(until(|| !alive(pid)).await);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_ends_every_session() -> TestResult {
    let manager = SessionManager::new(IdleRules::default());
    let homes = [Home::new("shutdown-a")?, Home::new("shutdown-b")?];
    let mut pids = Vec::new();
    for (index, home) in homes.iter().enumerate() {
        let instance = ProviderInstance::new(
            home.config(ProviderKind::Codex, "hang:thread/start"),
            hooks(Limits::default()),
        );
        let opened = manager
            .open(&instance, &home.open_input(&format!("session:{index}")))
            .await?;
        pids.push(opened.session.process_id());
    }
    tokio::time::timeout(WAIT, manager.shutdown()).await?;
    assert!(manager.is_empty());
    assert!(until(|| !pids.iter().any(|pid| alive(*pid))).await);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_session_leaves_no_process() -> TestResult {
    let home = Home::new("drop")?;
    let (session, events) = open(&home, ProviderKind::Codex, "grandchild", quick()).await?;
    run_turn(&home, &session).await?;
    assert!(until(|| completed_turns(&events) == 1).await);
    let pid = session.process_id();
    let grandchild = home
        .log()
        .iter()
        .find_map(|line| line["grandchild"].as_u64())
        .ok_or("no grandchild")? as u32;
    drop(session);
    assert!(until(|| !alive(pid) && !alive(grandchild)).await);
    Ok(())
}

/// A session playing the simple recording up to the first frame `cut` matches,
/// then `added`, after which the program only waits.
async fn open_silent(
    home: &Home,
    kind: ProviderKind,
    cut: impl Fn(&Value) -> bool,
    added: Vec<Value>,
) -> Result<
    (Arc<dyn LiveSession>, Arc<Mutex<Vec<SessionEvent>>>),
    Box<dyn std::error::Error + Send + Sync>,
> {
    let mut config = home.config(kind, "");
    let script = home.text("case.ndjson");
    for (name, value) in &mut config.instance_environment {
        if name == "OCEAN_FAKE_SCRIPT" {
            let recorded = std::fs::read_to_string(value.as_deref().unwrap_or_default())?;
            let mut lines = Vec::new();
            for line in recorded.lines() {
                let entry: Value = serde_json::from_str(line)?;
                if cut(&entry["frame"]) {
                    break;
                }
                lines.push(line.to_string());
            }
            lines.extend(
                added
                    .iter()
                    .map(|frame| json!({ "type": "emit_inbound", "frame": frame }).to_string()),
            );
            std::fs::write(&script, lines.join("\n"))?;
            *value = Some(script.clone());
        }
    }
    let limits = Limits {
        retry_budget: Duration::from_millis(600),
        ..quick()
    };
    let instance = ProviderInstance::new(config, hooks(limits));
    let (session, events) = instance.open(&home.open_input("session:1")).await?;
    Ok((session, collect(events)))
}

fn terminal(events: &Mutex<Vec<SessionEvent>>) -> Option<Value> {
    events.lock().ok()?.iter().find_map(|event| match event {
        SessionEvent::Provider(event) if event["type"] == "turn.terminal" => Some(event.clone()),
        _ => None,
    })
}

async fn stalls_as(
    name: &str,
    kind: ProviderKind,
    cut: impl Fn(&Value) -> bool,
    added: Vec<Value>,
    code: &str,
) -> TestResult {
    let home = Home::new(name)?;
    let (session, events) = open_silent(&home, kind, cut, added).await?;
    run_turn(&home, &session).await?;
    assert!(until(|| terminal(&events).is_some()).await, "never failed");
    let ended = terminal(&events).ok_or("no end")?;
    assert_eq!(ended["status"], "failed", "{ended}");
    assert_eq!(ended["failure"]["code"], code, "{ended}");
    assert_eq!(ended["failure"]["retryable"], false, "{ended}");
    session.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_claude_retry_that_goes_silent_fails_the_turn() -> TestResult {
    let retry = json!({
        "type": "system", "subtype": "api_retry", "attempt": 1, "max_retries": 10,
        "retry_delay_ms": 500, "error_status": 529, "error": "overloaded_error",
    });
    stalls_as(
        "claude-retry",
        ProviderKind::Claude,
        |frame| frame["type"] == "assistant",
        vec![retry],
        "api_error_529",
    )
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_claude_request_nothing_answers_fails_the_turn() -> TestResult {
    stalls_as(
        "claude-silent",
        ProviderKind::Claude,
        |frame| frame["type"] == "assistant",
        vec![json!({ "type": "system", "subtype": "status", "status": "requesting" })],
        "claude_request_unanswered",
    )
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_codex_retry_that_runs_out_of_time_fails_the_turn() -> TestResult {
    // The recording's turn, whose error the fake then sends.
    let home = Home::new("codex-retry-ids")?;
    let script = home.config(ProviderKind::Codex, "");
    let recorded = script
        .instance_environment
        .iter()
        .find(|(name, _)| name == "OCEAN_FAKE_SCRIPT")
        .and_then(|(_, value)| value.clone())
        .ok_or("no script")?;
    let started = std::fs::read_to_string(recorded)?
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|entry| entry["frame"]["method"] == "turn/started")
        .ok_or("no turn")?["frame"]["params"]
        .clone();
    let error = json!({ "method": "error", "params": {
        "threadId": started["threadId"], "turnId": started["turn"]["id"], "willRetry": true,
        "error": {
            "message": "Reconnecting... 1/5",
            "codexErrorInfo": { "responseStreamDisconnected": { "httpStatusCode": null } },
            "additionalDetails": null,
        },
    } });
    stalls_as(
        "codex-retry",
        ProviderKind::Codex,
        |frame| frame["params"]["item"]["type"] == "agentMessage",
        vec![error],
        "responseStreamDisconnected",
    )
    .await
}

/// OpenCode and Antigravity go through the same manager as the others.
#[tokio::test(flavor = "multi_thread")]
async fn opencode_sessions_share_one_server_that_stops_when_idle() -> TestResult {
    let home = Home::new("opencode")?;
    let limits = Limits {
        server_idle: Duration::from_millis(200),
        ..quick()
    };
    let instance = ProviderInstance::new(home.config(ProviderKind::OpenCode, ""), hooks(limits));
    let starts = || {
        home.log()
            .iter()
            .filter(|line| line["start"].is_object())
            .count()
    };
    assert_eq!(starts(), 0);
    let manager = SessionManager::new(IdleRules {
        idle: Duration::from_millis(300),
        ..IdleRules::default()
    });
    let first = manager
        .open(&instance, &home.open_input("session:1"))
        .await?;
    let second = manager
        .open(&instance, &home.open_input("session:2"))
        .await?;
    assert_eq!(starts(), 1);
    assert_eq!(first.session.process_id(), second.session.process_id());
    assert!(first.session.running_processes() > 0);

    // One session leaving keeps the server for the other.
    manager.release("session:1").await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(starts(), 1);
    assert!(second.session.running_processes() > 0);
    assert!(until(|| second.session.idle_for() >= Some(Duration::from_millis(300))).await);
    assert_eq!(manager.release_idle().await, ["session:2"]);
    tokio::time::sleep(Duration::from_millis(600)).await;

    // The idle server is gone, so the next session starts another.
    let third = manager
        .open(&instance, &home.open_input("session:3"))
        .await?;
    assert_eq!(starts(), 2);
    manager.shutdown().await;
    instance.shutdown().await?;
    assert_eq!(third.session.running_processes(), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn antigravity_starts_on_open_and_leaves_no_process() -> TestResult {
    let home = Home::new("antigravity")?;
    let mut config = home.config(ProviderKind::Antigravity, "");
    // A custom path has to be the agy CLI by name, as in Node.
    let agy = home
        .root
        .join(if cfg!(windows) { "agy.exe" } else { "agy" });
    std::fs::copy(FAKE, &agy)?;
    config.binary_path = agy.to_string_lossy().into_owned();
    // Node runs the agent in the instance's own profile under the state folder.
    let state = config.attachments_dir.parent().ok_or("no state folder")?;
    let profile = antigravity_profile_directory(state, &config.instance_id);
    let instance = ProviderInstance::new(config, hooks(quick()));
    let manager = SessionManager::new(IdleRules::default());
    let opened = manager
        .open(&instance, &home.open_input("session:1"))
        .await?;
    let start = home
        .log()
        .into_iter()
        .find(|line| line["start"].is_object())
        .ok_or("the agent did not start")?;
    let args = start["start"]["args"].as_array().ok_or("no arguments")?;
    assert_eq!(
        args[..6],
        [
            json!("acp"),
            json!("--gemini-dir"),
            json!(profile.to_string_lossy()),
            json!("--app-data-dir"),
            json!("antigravity-acp"),
            json!("--log-file"),
        ]
    );
    // A log of its own in the profile, as Node gives a session's agent.
    let log = args[6].as_str().map(PathBuf::from).ok_or("no log file")?;
    assert_eq!(args.len(), 7);
    assert!(log.starts_with(profile.join("antigravity-acp").join("log")));
    assert!(opened.session.resumes_after_restart());
    assert_eq!(
        opened.session.idle_timeout(),
        Some(Duration::from_secs(1800))
    );
    assert!(opened.session.running_processes() > 0);
    manager.shutdown().await;
    assert_eq!(opened.session.running_processes(), 0);
    Ok(())
}

/// The `simple` recording with a background subagent that outlives its turn
/// and is then stopped.
fn background_subagent_script(
    home: &Home,
    stop: bool,
) -> Result<PathBuf, Box<dyn Error + Send + Sync>> {
    let source = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../apps/server/testkit/fixtures/simple/claude_transcript.ndjson");
    let task = "a1111111111111111";
    let call = "toolu_agent";
    let kind = if home.root.to_string_lossy().contains("workflow") {
        "local_workflow"
    } else {
        "local_agent"
    };
    let inbound = |frame: Value| {
        json!({ "type": "emit_inbound", "label": frame["type"], "frame": frame }).to_string()
    };
    let launched = [
        inbound(
            json!({ "type": "assistant", "parent_tool_use_id": null, "uuid": "uuid-agent",
            "message": { "id": "msg_agent", "type": "message", "role": "assistant",
                "model": "claude-sonnet-4-6", "stop_reason": "tool_use",
                "content": [{ "type": "tool_use", "id": call, "name": "Agent",
                    "input": { "description": "Watch", "prompt": "Wait.",
                               "run_in_background": true } }] } }),
        ),
        inbound(
            json!({ "type": "system", "subtype": "task_started", "task_id": task,
            "tool_use_id": call, "description": "Watch", "is_backgrounded": true,
            "task_type": kind, "workflow_name": "watch", "prompt": "Wait.", "uuid": "u2" }),
        ),
        inbound(
            json!({ "type": "user", "parent_tool_use_id": null, "uuid": "uuid-launched",
            "message": { "role": "user", "content": [{ "type": "tool_result",
                "tool_use_id": call, "content": "Async agent launched successfully." }] },
            "tool_use_result": { "isAsync": true, "status": "async_launched" } }),
        ),
    ];
    let stopped = [
        json!({ "type": "expect_outbound", "label": "query.stop_task",
                "frame": { "type": "query.stop_task", "taskId": task } })
        .to_string(),
        inbound(
            json!({ "type": "system", "subtype": "task_notification", "task_id": task,
            "tool_use_id": call, "status": "stopped", "summary": "Watch", "uuid": "u3" }),
        ),
    ];
    let mut lines = Vec::new();
    let mut added = false;
    for line in std::fs::read_to_string(source)?.lines() {
        let entry: Value = serde_json::from_str(line)?;
        if !added && entry["frame"]["type"] == "assistant" {
            added = true;
            lines.extend(launched.iter().cloned());
        }
        if entry["type"] == "runtime_exit" {
            // Without a stop, the task ends by itself and wakes the thread.
            lines.extend(stopped.iter().skip(usize::from(!stop)).cloned());
        }
        lines.push(line.to_string());
    }
    let path = home.root.join("background.ndjson");
    std::fs::write(&path, lines.join("\n"))?;
    Ok(path)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_background_subagent_can_be_stopped() -> TestResult {
    let home = Home::new("stop-subagent")?;
    let script = background_subagent_script(&home, true)?;
    let mut config = home.config(ProviderKind::Claude, "");
    config.instance_environment[0].1 = Some(script.to_string_lossy().into_owned());
    let instance = ProviderInstance::new(config, hooks(quick()));
    let (session, events) = instance.open(&home.open_input("session:1")).await?;
    let events = collect(events);
    let thread = session.ensure_thread(&home.thread_input()).await?;
    session.start_turn(&home.turn_input(&thread)).await?;
    assert!(until(|| completed_turns(&events) == 1).await);
    let stop = json!({ "providerThread": thread, "nativeTaskId": "a1111111111111111" });
    let outcome = session
        .stop_subagent(&stop)
        .await?
        .ok_or("the subagent had been resumed")?;
    assert_eq!(outcome["status"], "cancelled");
    // Asked again, the known outcome answers without the program.
    session
        .interrupt_turn(&json!({ "providerThread": thread, "requestRuntimeRestart": true }))
        .await?;
    assert_eq!(session.running_processes(), 0);
    assert_eq!(session.stop_subagent(&stop).await?, Some(outcome));
    session.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wake_claude_never_answers_completes() -> TestResult {
    let home = Home::new("wake")?;
    let script = background_subagent_script(&home, false)?;
    let mut config = home.config(ProviderKind::Claude, "");
    config.instance_environment[0].1 = Some(script.to_string_lossy().into_owned());
    let limits = Limits {
        wake_turn: Duration::from_millis(300),
        ..quick()
    };
    let instance = ProviderInstance::new(config, hooks(limits));
    let (session, events) = instance.open(&home.open_input("session:1")).await?;
    let events = collect(events);
    let thread = session.ensure_thread(&home.thread_input()).await?;
    session.start_turn(&home.turn_input(&thread)).await?;
    let woken = || {
        events.lock().is_ok_and(|events| {
            events
                .iter()
                .any(|event| matches!(event, SessionEvent::ContinuationRequested { .. }))
        })
    };
    assert!(until(woken).await);
    let mut continuation = home.turn_input(&thread);
    continuation["runId"] = json!("run:test:2");
    continuation["runOrdinal"] = json!(2);
    continuation["attemptId"] = json!("attempt:2");
    continuation["message"]["createdBy"] = json!("agent");
    continuation["message"]["creationSource"] = json!("provider");
    session.start_turn(&continuation).await?;
    assert!(until(|| completed_turns(&events) == 2).await);
    session.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_forked_claude_thread_branches_on_its_first_turn() -> TestResult {
    let home = Home::new("fork")?;
    let (session, events) = open(&home, ProviderKind::Claude, "", quick()).await?;
    let thread = session.ensure_thread(&home.thread_input()).await?;
    session.start_turn(&home.turn_input(&thread)).await?;
    assert!(until(|| completed_turns(&events) == 1).await);
    let forked = session
        .fork_thread(&json!({
            "sourceProviderThread": thread,
            "targetThreadId": "thread:fork",
        }))
        .await?;
    assert_eq!(forked["forkedFrom"]["providerThreadId"], thread["id"]);
    let mut turn = home.turn_input(&forked);
    turn["runId"] = json!("run:fork:1");
    turn["attemptId"] = json!("attempt:fork:1");
    session.start_turn(&turn).await?;
    let native = |thread: &Value| {
        thread["nativeThreadRef"]["nativeId"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    };
    let started = || {
        home.log()
            .into_iter()
            .filter_map(|line| line["start"]["args"].as_array().cloned())
            .any(|args| {
                let has = |wanted: String| args.iter().any(|arg| *arg == json!(wanted));
                has("--fork-session".into())
                    && has(format!("--resume={}", native(&thread)))
                    && has(format!("--session-id={}", native(&forked)))
            })
    };
    assert!(until(started).await);
    session.close().await?;
    Ok(())
}

/// The plain recording up to Codex's answer to `thread/start`, then `exchanges`.
fn opened_thread_script(
    home: &Home,
    exchanges: impl FnOnce(&str) -> Vec<Value>,
) -> Result<PathBuf, Box<dyn Error + Send + Sync>> {
    let source = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../apps/server/testkit/fixtures/simple/codex_transcript.ndjson");
    let mut lines = Vec::new();
    let mut asked = None;
    for line in std::fs::read_to_string(source)?.lines() {
        let entry: Value = serde_json::from_str(line)?;
        lines.push(line.to_string());
        if entry["frame"]["method"] == "thread/start" {
            asked = Some(entry["frame"]["id"].clone());
        } else if asked.is_some() && entry["frame"]["id"] == *asked.as_ref().ok_or("no id")? {
            let thread = entry["frame"]["result"]["thread"]["id"]
                .as_str()
                .ok_or("no thread")?;
            lines.extend(exchanges(thread).iter().map(Value::to_string));
            break;
        }
    }
    let path = home.root.join("opened.ndjson");
    std::fs::write(&path, lines.join("\n"))?;
    Ok(path)
}

fn exchange(id: u64, method: &str, params: Value, result: Value) -> [Value; 2] {
    let request = json!({ "id": id, "method": method, "params": params });
    [
        json!({ "type": "expect_outbound", "label": method, "frame": request }),
        json!({ "type": "emit_inbound", "label": method,
                "frame": { "id": id, "result": result } }),
    ]
}

#[tokio::test(flavor = "multi_thread")]
async fn codex_signs_an_mcp_server_in_through_its_callback_page() -> TestResult {
    let home = Home::new("sign-in")?;
    // Codex's callback page, on this machine.
    let page = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = page.local_addr()?.port();
    let authorization = format!(
        "https://auth.test/authorize?redirect_uri=http%3A%2F%2F127.0.0.1%3A{port}%2Fcallback&state=abc"
    );
    let script = opened_thread_script(&home, |thread| {
        let mut entries = Vec::new();
        entries.extend(exchange(
            4,
            "mcpServerStatus/list",
            json!({ "serverName": "docs", "threadId": thread, "detail": "toolsAndAuthOnly" }),
            json!({ "data": [] }),
        ));
        entries.extend(exchange(
            5,
            "mcpServer/oauth/login",
            json!({ "name": "docs", "threadId": thread }),
            json!({ "authorizationUrl": authorization }),
        ));
        entries.push(
            json!({ "type": "emit_inbound", "label": "signed-in", "frame": {
            "method": "mcpServer/oauthLogin/completed",
            "params": { "name": "docs", "success": true },
        } }),
        );
        entries.extend(exchange(
            6,
            "config/mcpServer/reload",
            Value::Null,
            json!({}),
        ));
        entries
    })?;
    let mut config = home.config(ProviderKind::Codex, "");
    for (name, value) in &mut config.instance_environment {
        if name == "OCEAN_FAKE_SCRIPT" {
            *value = Some(script.to_string_lossy().into_owned());
        }
    }
    config
        .instance_environment
        .push(("OCEAN_FAKE_GATED".into(), Some("signed-in".into())));
    let release = home.root.join("fake.state.release.signed_in");
    let visited = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let (mut stream, _) = page.accept().await?;
        let mut request = vec![0u8; 1024];
        let read = stream.read(&mut request).await?;
        request.truncate(read);
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
            .await?;
        std::fs::write(release, "")?;
        Ok::<_, std::io::Error>(String::from_utf8_lossy(&request).into_owned())
    });
    let instance = ProviderInstance::new(config, hooks(quick()));
    let (session, _events) = instance.open(&home.open_input("session:1")).await?;
    let thread = session.ensure_thread(&home.thread_input()).await?;
    let asked = json!({ "providerThread": thread, "server": "docs" });
    let started = session.start_mcp_sign_in(&asked).await?;
    assert_eq!(started["authorizationUrl"], authorization.as_str());

    let mut pasted = asked.clone();
    pasted["callbackUrl"] = json!(format!("127.0.0.1:{port}/callback?code=x&state=other"));
    let refused = session.complete_mcp_sign_in(&pasted).await;
    assert!(
        refused.is_err_and(|error| error.to_string().contains("isn't from this sign-in")),
        "another sign-in's address was taken"
    );
    pasted["callbackUrl"] = json!(format!("127.0.0.1:{port}/callback?code=x&state=abc"));
    session.complete_mcp_sign_in(&pasted).await?;
    let request = tokio::time::timeout(Duration::from_secs(5), visited).await???;
    assert!(
        request.starts_with("GET /callback?code=x&state=abc HTTP/1.1\r\n"),
        "{request}"
    );
    session.reconnect_mcp(&asked).await?;
    session.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn claude_signs_an_mcp_server_in_over_control_requests() -> TestResult {
    let home = Home::new("claude-sign-in")?;
    let source = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../apps/server/testkit/fixtures/simple/claude_transcript.ndjson");
    // The process stays after its turn, waiting for a prompt that never comes.
    let mut lines: Vec<String> = std::fs::read_to_string(source)?
        .lines()
        .filter(|line| !line.contains("\"runtime_exit\""))
        .map(String::from)
        .collect();
    lines.push(
        json!({ "type": "expect_outbound", "label": "prompt.offer",
                "frame": { "type": "prompt.offer" } })
        .to_string(),
    );
    let script = home.root.join("idle.ndjson");
    std::fs::write(&script, lines.join("\n"))?;
    let mut config = home.config(ProviderKind::Claude, "");
    for (name, value) in &mut config.instance_environment {
        if name == "OCEAN_FAKE_SCRIPT" {
            *value = Some(script.to_string_lossy().into_owned());
        }
    }
    let replies = json!({
        "mcp_authenticate": { "requiresUserAction": true, "authUrl": "https://auth.test/a" },
    });
    config
        .instance_environment
        .push(("OCEAN_FAKE_CONTROL".into(), Some(replies.to_string())));
    let instance = ProviderInstance::new(config, hooks(quick()));
    let (session, events) = instance.open(&home.open_input("session:1")).await?;
    let events = collect(events);
    let thread = session.ensure_thread(&home.thread_input()).await?;
    session.start_turn(&home.turn_input(&thread)).await?;
    assert!(until(|| completed_turns(&events) == 1).await, "no turn");
    let mut asked = json!({ "providerThread": thread, "server": "docs" });
    let started = session.start_mcp_sign_in(&asked).await?;
    assert_eq!(started["authorizationUrl"], "https://auth.test/a");
    asked["callbackUrl"] = json!("localhost:9/callback?code=x");
    session.complete_mcp_sign_in(&asked).await?;
    let requests: Vec<Value> = home
        .log()
        .iter()
        .filter_map(|entry| serde_json::from_str::<Value>(entry["in"].as_str()?).ok())
        .map(|frame| frame["request"].clone())
        .filter(|request| {
            request["subtype"]
                .as_str()
                .is_some_and(|subtype| subtype.starts_with("mcp_") && subtype != "mcp_set_servers")
        })
        .collect();
    assert_eq!(
        requests,
        [
            json!({ "subtype": "mcp_authenticate", "serverName": "docs" }),
            json!({ "subtype": "mcp_status" }),
            json!({ "subtype": "mcp_oauth_callback_url", "serverName": "docs",
                    "callbackUrl": "http://localhost:9/callback?code=x" }),
            json!({ "subtype": "mcp_reconnect", "serverName": "docs" }),
        ]
    );
    session.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_codex_version_the_server_refuses_never_opens() -> TestResult {
    let home = Home::new("refused-version")?;
    let mut hooks = hooks(quick());
    let asked = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = Arc::clone(&asked);
    hooks.codex_refusal = Some(Arc::new(move |version: &str| {
        if let Ok(mut seen) = seen.lock() {
            seen.push(version.to_string());
        }
        Some(format!(
            "Codex {version} does not work with this Ocean release."
        ))
    }));
    let instance = ProviderInstance::new(home.config(ProviderKind::Codex, ""), hooks);
    let opened = instance.open(&home.open_input("session:1")).await;
    let refused = opened
        .err()
        .map(|error| error.to_string())
        .unwrap_or_default();
    assert!(
        refused.contains("does not work with this Ocean release"),
        "{refused}"
    );
    let asked = asked.lock().map(|asked| asked.clone()).unwrap_or_default();
    assert_eq!(asked.len(), 1, "{asked:?}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn strict_config_leaves_the_unload_delay_off_an_older_codex() -> TestResult {
    for (version, delayed) in [
        ("0.156.1", true),
        ("0.154.0", true),
        ("0.154.0-alpha.1", false),
        ("0.150.0", false),
    ] {
        let home = Home::new(&format!("strict-{version}"))?;
        let mut config = home.config(ProviderKind::Codex, "");
        config.launch_args = "--strict-config".into();
        config
            .instance_environment
            .push(("OCEAN_FAKE_VERSION".into(), Some(version.into())));
        let instance = ProviderInstance::new(config, hooks(quick()));
        let (session, _events) = instance.open(&home.open_input("session:1")).await?;
        session.ensure_thread(&home.thread_input()).await?;
        let args = home
            .log()
            .iter()
            .find_map(|entry| entry["start"]["args"].as_array().cloned())
            .ok_or("the program never logged its start")?;
        let args: Vec<&str> = args.iter().filter_map(Value::as_str).collect();
        let expected: &[&str] = if delayed {
            &[
                "app-server",
                "-c",
                "thread_unload_delay_secs=0",
                "--strict-config",
            ]
        } else {
            &["app-server", "--strict-config"]
        };
        assert_eq!(args, expected, "{version}");
        session.close().await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_running_workflow_can_be_stopped() -> TestResult {
    let home = Home::new("stop-workflow")?;
    let script = background_subagent_script(&home, true)?;
    let mut config = home.config(ProviderKind::Claude, "");
    config.instance_environment[0].1 = Some(script.to_string_lossy().into_owned());
    let instance = ProviderInstance::new(config, hooks(quick()));
    let (session, events) = instance.open(&home.open_input("session:1")).await?;
    let events = collect(events);
    let thread = session.ensure_thread(&home.thread_input()).await?;
    session.start_turn(&home.turn_input(&thread)).await?;
    assert!(until(|| completed_turns(&events) == 1).await);
    let mut asked = json!({ "providerThread": thread, "taskId": "another" });
    assert!(session.stop_task(&asked).await.is_err());
    asked["taskId"] = json!("a1111111111111111");
    session.stop_task(&asked).await?;
    let stopped = || {
        events.lock().is_ok_and(|events| {
            events.iter().any(|event| {
                matches!(event, SessionEvent::Provider(event)
                    if event["type"] == "subagent.updated"
                        && event["subagent"]["status"] == "cancelled")
            })
        })
    };
    assert!(until(stopped).await, "the workflow never stopped");
    // A stopped workflow takes no second Stop.
    assert!(session.stop_task(&asked).await.is_err());
    session.close().await?;
    Ok(())
}
