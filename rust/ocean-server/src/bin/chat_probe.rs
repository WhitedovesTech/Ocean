//! Test probe for `scripts/rust-compare/compare-turns.ts`: runs the chat engine
//! over a database against the fake provider program, driven by the same steps
//! as Node.
//!
//! Usage: chat_probe <database> <script.json>

#![forbid(unsafe_code)]

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use ocean_orchestrator::Settings;
use ocean_providers::live::{
    Environment, Hooks, McpSessions, ProviderConfig, ProviderInstance, ProviderKind,
};
use ocean_server::{
    orchestrator::engine::{
        Engine, EngineConfig, EngineSettings, NoResources, Provider, SystemIds,
    },
    writer::WriterHandle,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

/// Longer than the fake provider's own minute, so a turn it leaves unanswered
/// is seen to end.
const WAIT: Duration = Duration::from_secs(90);
const QUIET: Duration = Duration::from_millis(700);

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// The same Ocean MCP session for every thread, as the Node run is given.
struct OneSession(Value);

impl McpSessions for OneSession {
    fn read(&self, _thread_id: &str) -> Option<Value> {
        Some(self.0.clone())
    }
}

fn hooks(setup: &Value) -> Hooks {
    let mut hooks = Hooks::default();
    if setup["mcpSession"].is_object() {
        hooks.mcp = Arc::new(OneSession(setup["mcpSession"].clone()));
    }
    hooks
}

/// The provider as Node's harness configured it, with this side's own log.
fn provider(setup: &Value, log: &str, state: &str) -> Provider {
    let kind = if text(setup, "driver") == "claudeAgent" {
        ProviderKind::Claude
    } else {
        ProviderKind::Codex
    };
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
        .collect();
    let path = |name: &str| PathBuf::from(text(setup, name));
    let driver = text(setup, "driver").to_string();
    let config = ProviderConfig {
        kind,
        instance_id: driver.clone(),
        binary_path: text(setup, "binaryPath").to_string(),
        launch_args: String::new(),
        home_path: String::new(),
        host_environment,
        instance_environment,
        attachments_dir: path("attachmentsDir"),
        server_cwd: path("serverCwd"),
        client_version: text(setup, "version").to_string(),
        model_aliases: HashMap::new(),
        settings: setup["settings"].clone(),
    };
    Provider {
        continuation_key: format!("{driver}:{driver}"),
        config: setup.clone(),
        adapter: Box::new(ProviderInstance::new(config, hooks(setup))),
    }
}

fn run_row(reader: &Connection, thread: &str, ordinal: i64) -> Result<Option<String>, String> {
    reader
        .query_row(
            "SELECT status FROM orchestration_v2_projection_runs
             WHERE thread_id = ?1 AND ordinal = ?2",
            params![thread, ordinal],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| error.to_string())
}

/// Effects still waiting or running that this server runs.
fn busy(reader: &Connection) -> Result<bool, String> {
    reader
        .query_row(
            "SELECT 1 FROM orchestration_v2_effect_outbox
             WHERE status IN ('pending', 'running') AND effect_type IN
               ('provider-turn.start', 'provider-turn.interrupt', 'provider-turn.steer',
                'runtime-request.respond', 'checkpoint.capture', 'provider-thread.rollback',
                'thread-title.generate', 'provider-session.apply-thread-title') LIMIT 1",
            [],
            |_| Ok(()),
        )
        .optional()
        .map(|row| row.is_some())
        .map_err(|error| error.to_string())
}

async fn until(what: &str, mut done: impl FnMut() -> Result<bool, String>) -> Result<(), String> {
    let deadline = Instant::now() + WAIT;
    while !done()? {
        if Instant::now() > deadline {
            return Err(format!("timed out waiting for {what}"));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Ok(())
}

fn found(reader: &Connection, sql: &str, args: &[&str]) -> Result<bool, String> {
    reader
        .query_row(sql, rusqlite::params_from_iter(args), |_| Ok(()))
        .optional()
        .map(|row| row.is_some())
        .map_err(|error| error.to_string())
}

/// Waits until the providers' events have stopped arriving.
async fn settle(reader: &Connection) -> Result<(), String> {
    let count = || {
        reader
            .query_row("SELECT COUNT(*) FROM orchestration_events", [], |row| {
                row.get::<_, i64>(0)
            })
            .map_err(|error| error.to_string())
    };
    let mut last = count()?;
    let mut since = Instant::now();
    until("events to settle", || {
        let now = count()?;
        if now != last {
            (last, since) = (now, Instant::now());
        }
        Ok(since.elapsed() >= QUIET)
    })
    .await
}

/// The second provider's setup, over what it shares with the first.
fn second(setup: &Value) -> Option<Value> {
    let also = setup.get("also")?.as_object()?;
    let mut merged = setup.clone();
    for (name, value) in also {
        merged[name] = value.clone();
    }
    Some(merged)
}

async fn step(
    engine: &Engine,
    reader: &Connection,
    provider: &dyn Fn() -> Provider,
    folder: &Path,
    step: &Value,
) -> Result<(), String> {
    // New settings while running; `config` marks the instance as changed.
    if let Some(change) = step.get("settings") {
        let mut provider = provider();
        if let Some(config) = change.get("config") {
            provider.config = config.clone();
        }
        engine
            .apply_settings(EngineSettings {
                settings: Settings::default(),
                streaming_mode: "turn".to_string(),
                text_generation: Value::Null,
                providers: HashMap::from([(provider.adapter.instance_id().to_string(), provider)]),
            })
            .await;
        return Ok(());
    }
    // As if the server had been killed: nothing is shut down or written.
    if step.get("crash").is_some() {
        std::process::exit(0);
    }
    // The thread's worktree is somewhere else now, with no command telling its session.
    if let Some(folder) = step.get("moveWorktree").and_then(Value::as_str) {
        Connection::open(reader.path().unwrap_or_default())
            .and_then(|writer| {
                writer.execute(
                    "UPDATE orchestration_v2_projection_threads
                     SET payload_json = json_set(payload_json, '$.worktreePath', ?1)",
                    [folder],
                )
            })
            .map_err(|error| error.to_string())?;
        return Ok(());
    }
    if let Some(command) = step.get("command") {
        let mut command = command.clone();
        // The root node of the run a command names.
        if command["parentNodeId"] == "<rootNode>" {
            command["parentNodeId"] = reader
                .query_row(
                    "SELECT json_extract(payload_json, '$.rootNodeId')
                     FROM orchestration_v2_projection_runs WHERE run_id = ?1",
                    [text(&command, "parentRunId")],
                    |row| row.get::<_, String>(0),
                )
                .map_err(|error| error.to_string())?
                .into();
        }
        return match engine.dispatch(command) {
            Ok(_) => Ok(()),
            Err(error) => {
                eprintln!("refused: {error}");
                Ok(())
            }
        };
    }
    // An agent's thread call; its answer is kept for the comparison.
    if let Some(call) = step.get("call") {
        let (name, input) = call
            .as_object()
            .and_then(|call| call.iter().next())
            .ok_or("a call without a name")?;
        let answer = match name.as_str() {
            "send" => engine.send_to_thread(input.clone()).await,
            "wait" => engine.wait_for_thread(input.clone()).await,
            "interrupt" => engine.interrupt_thread(input.clone()),
            "status" => engine.task_result(input.clone()).await,
            "awaitTask" => engine.wait_for_task(input.clone()).await,
            "cancel" => engine.cancel_task(input.clone()),
            other => return Err(format!("an unknown call: {other}")),
        };
        let answer = match answer {
            Ok(value) => json!({ "success": value }),
            Err(error) => json!({ "failure": error }),
        };
        use std::io::Write as _;
        return std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(folder.join("rust.calls.ndjson"))
            .and_then(|mut file| writeln!(file, "{answer}"))
            .map_err(|error| error.to_string());
    }
    if let Some(name) = step.get("writeFile").and_then(Value::as_str) {
        let folder = folder.join("repo").join(name);
        return std::fs::write(folder, "added\n").map_err(|error| error.to_string());
    }
    if let Some(wait) = step.get("waitRun") {
        let thread = text(wait, "threadId");
        let ordinal = wait["ordinal"].as_i64().unwrap_or(1);
        let status = text(wait, "status");
        return until(&format!("run {ordinal} to be {status}"), || {
            Ok(run_row(reader, thread, ordinal)?.as_deref() == Some(status)
                && (wait["busy"] == json!(true) || !busy(reader)?))
        })
        .await;
    }
    if step.get("waitIdle").is_some() {
        until("the server to be idle", || Ok(!busy(reader)?)).await?;
        return settle(reader).await;
    }
    if let Some(wait) = step.get("waitTurn") {
        let thread = text(wait, "threadId");
        until("a running provider turn", || {
            found(
                reader,
                "SELECT 1 FROM orchestration_v2_projection_provider_turns
                 WHERE thread_id = ?1 AND status = 'running'",
                &[thread],
            )
        })
        .await?;
        return settle(reader).await;
    }
    if let Some(wait) = step.get("waitItem") {
        let thread = text(wait, "threadId");
        let kind = text(wait, "type");
        until(&format!("a {kind} item"), || {
            found(
                reader,
                "SELECT 1 FROM orchestration_v2_projection_turn_items
                 WHERE thread_id = ?1 AND type = ?2",
                &[thread, kind],
            )
        })
        .await?;
        return settle(reader).await;
    }
    if let Some(answer) = step.get("respond") {
        let thread = text(answer, "threadId").to_string();
        let mut request = String::new();
        until("a pending request", || {
            request = reader
                .query_row(
                    "SELECT runtime_request_id FROM orchestration_v2_projection_runtime_requests
                     WHERE thread_id = ?1 AND status = 'pending'",
                    params![thread],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|error| error.to_string())?
                .unwrap_or_default();
            Ok(!request.is_empty())
        })
        .await?;
        settle(reader).await?;
        let mut command = answer.clone();
        command["type"] = json!("runtime-request.respond");
        command["requestId"] = json!(request);
        engine
            .dispatch(command)
            .map_err(|error| error.to_string())?;
        return Ok(());
    }
    Err(format!("an unknown step: {step}"))
}

async fn run(database: PathBuf, script: &Value) -> Result<(), String> {
    let setup = &script["setup"];
    let folder = Path::new(text(script, "dir"));
    let log = folder
        .join("rust.log.ndjson")
        .to_string_lossy()
        .into_owned();
    let state = folder.join("rust.state").to_string_lossy().into_owned();
    let build = || provider(setup, &log, &state);
    let provider_one = build();
    let mut providers =
        HashMap::from([(provider_one.adapter.instance_id().to_string(), provider_one)]);
    if let Some(also) = second(setup) {
        let beside = folder.join("second");
        std::fs::create_dir_all(&beside).map_err(|error| error.to_string())?;
        let file = |name: &str| beside.join(name).to_string_lossy().into_owned();
        let other = provider(&also, &file("rust.log.ndjson"), &file("rust.state"));
        providers.insert(other.adapter.instance_id().to_string(), other);
    }
    let writer = WriterHandle::open_without_owner_lock_for_test(database.clone())
        .map_err(|error| error.to_string())?;
    let engine = Engine::start(
        writer,
        EngineConfig {
            database: database.clone(),
            providers,
            settings: Settings {
                agent_feedback: text(script, "agentFeedback").to_string(),
                ..Settings::default()
            },
            streaming_mode: text(script, "streamingMode").to_string(),
            text_generation: script["textGeneration"].clone(),
            policy_override: script.get("policy").cloned(),
            clock: Arc::new(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |since| {
                        i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
                    })
            }),
            ids: Box::new(SystemIds),
            attachments_dir: setup["attachmentsDir"]
                .as_str()
                .map_or_else(|| folder.join("attachments"), PathBuf::from),
            resources: Arc::new(NoResources),
        },
    )?;
    let reader = Connection::open(&database).map_err(|error| error.to_string())?;
    reader
        .busy_timeout(Duration::from_secs(5))
        .map_err(|error| error.to_string())?;
    let mut result = Ok(());
    for next in script["steps"].as_array().into_iter().flatten() {
        result = step(&engine, &reader, &build, folder, next).await;
        if result.is_err() {
            break;
        }
    }
    engine.shutdown().await;
    result
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::process::ExitCode {
    let mut args = std::env::args().skip(1);
    let result = async {
        let database = PathBuf::from(args.next().ok_or("missing database path")?);
        let script = args.next().ok_or("missing script path")?;
        let script: Value = serde_json::from_str(
            &std::fs::read_to_string(script).map_err(|error| error.to_string())?,
        )
        .map_err(|error| error.to_string())?;
        run(database, &script).await
    }
    .await;
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("chat_probe: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}
