//! Replays a run Node recorded through the Rust orchestrator, for
//! `scripts/rust-compare/compare-runs.ts`.
//!
//! Usage: run_probe <database> <trace.json>
//!
//! A step is a recorded input and the commits Node made after it. The Rust core
//! computes the commits of the steps it ports, with the times and random ids
//! Node used; commits of writers that are not ported are stored as Node made
//! them, and counted.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::{Arc, Mutex},
};

use ocean_orchestrator::{
    Captured, Ids, LiveSession, PendingEffect, PendingEvent, Plan, ProviderInfo, Providers,
    RunConsumer, RunSettings, Settings, TurnStart, capture, capture_command_id,
    handoff_start::SessionFacts, rewound,
};
use ocean_server::{
    orchestrator::{DispatchError, Host, RunServer, SqlState, dispatch, ingest, react},
    writer::{CommitCommandPlan, WriterError, WriterHandle},
};
use rusqlite::{Connection, params};
use serde_json::{Value, json};

/// Writers Node runs that the core does not compute yet.
const VERBATIM: &[&str] = &["sessionOpen", "sessionManager"];

#[derive(Default)]
struct RecordedIds {
    v4: VecDeque<String>,
    v7: VecDeque<String>,
}

#[derive(Clone, Default)]
struct IdQueue(Arc<Mutex<RecordedIds>>);

impl IdQueue {
    fn next(&self, version: fn(&mut RecordedIds) -> &mut VecDeque<String>) -> String {
        self.0
            .lock()
            .ok()
            .and_then(|mut ids| version(&mut ids).pop_front())
            .unwrap_or_else(|| "unrecorded-id".to_string())
    }
}

impl Ids for IdQueue {
    fn uuid_v4(&mut self) -> String {
        self.next(|ids| &mut ids.v4)
    }

    fn uuid_v7(&mut self) -> String {
        self.next(|ids| &mut ids.v7)
    }
}

#[derive(Clone)]
struct FixedProviders(HashMap<String, ProviderInfo>);

impl Providers for FixedProviders {
    fn get(&self, instance_id: &str) -> Option<ProviderInfo> {
        self.0.get(instance_id).cloned()
    }
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn list<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value
        .get(key)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn event(value: &Value) -> PendingEvent {
    let optional = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_string);
    PendingEvent {
        event_id: text(value, "id").to_string(),
        thread_id: text(value, "threadId").to_string(),
        event_type: text(value, "type").to_string(),
        occurred_at: text(value, "occurredAt").to_string(),
        payload: value["payload"].clone(),
        run_id: optional("runId"),
        node_id: optional("nodeId"),
        driver: optional("driver"),
        provider_instance_id: optional("providerInstanceId"),
        raw_event_id: optional("rawEventId"),
        cleanup: value.get("cleanup").and_then(Value::as_bool),
    }
}

fn effect(value: &Value) -> PendingEffect {
    PendingEffect {
        effect_id: text(value, "id").to_string(),
        command_id: text(value, "commandId").to_string(),
        thread_id: text(value, "threadId").to_string(),
        effect_type: text(&value["request"], "type").to_string(),
        payload: value["request"].clone(),
        available_at: None,
    }
}

/// The ids of thread-scoped provider sessions in a payload. Their random part
/// is what a decision allocates.
fn thread_sessions(value: &Value, found: &mut Vec<String>) {
    match value {
        Value::String(text)
            if text.starts_with("provider-session:provider-instance:")
                && text.contains(":thread:") =>
        {
            found.push(text.clone());
        }
        Value::Array(items) => items.iter().for_each(|item| thread_sessions(item, found)),
        Value::Object(fields) => fields
            .values()
            .for_each(|item| thread_sessions(item, found)),
        _ => {}
    }
}

struct Replay {
    writer: WriterHandle,
    reader: Connection,
    host: Arc<Mutex<Host>>,
    ids: IdQueue,
    consumers: HashMap<String, RunConsumer>,
    /// The `responseStreamingMode` setting of the recorded server.
    streaming_mode: String,
    /// The commits that settled each run, in order.
    /// Runs whose turn ended and are not settled yet.
    terminals: HashSet<String>,
    seen_sessions: HashSet<String>,
    /// Events the server has not reacted to yet.
    committed: Vec<PendingEvent>,
    /// The provider sessions Node has reported running.
    sessions: Vec<LiveSession>,
    unsupported: Vec<String>,
}

impl Replay {
    fn set_time(&self, iso: &str) -> Result<(), String> {
        let ms = ocean_orchestrator::time::parse_iso_utc_ms(iso)
            .ok_or_else(|| format!("bad time {iso}"))?;
        self.host.lock().map_err(|_| "poisoned host")?.now_ms = ms;
        Ok(())
    }

    /// Gives the next decisions the ids and the time of the commits Node made.
    fn prepare(&mut self, commits: &[&Value], seen: &mut HashSet<String>) -> Result<(), String> {
        let mut v7 = Vec::new();
        let mut v4 = Vec::new();
        for commit in commits {
            for event in list(commit, "events") {
                if let Some(uuid) = text(event, "id").strip_prefix("event:") {
                    v7.push(uuid.to_string());
                }
                let mut found = Vec::new();
                thread_sessions(&event["payload"], &mut found);
                for session in found {
                    if let Some((_, uuid)) = session.rsplit_once(':')
                        && seen.insert(session.clone())
                    {
                        v4.push(uuid.to_string());
                    }
                }
            }
            for effect in list(commit, "effects") {
                if let Some((_, uuid)) = text(effect, "id").rsplit_once(":event:") {
                    v7.push(uuid.to_string());
                }
            }
        }
        // Time-ordered ids sort in the order they were allocated.
        v7.sort();
        if let Ok(mut ids) = self.ids.0.lock() {
            ids.v7 = v7.into();
            ids.v4 = v4.into();
        }
        if let Some(at) = commits
            .first()
            .and_then(|commit| list(commit, "events").first())
        {
            self.set_time(text(at, "occurredAt"))?;
        }
        Ok(())
    }

    fn note(&mut self, events: &[PendingEvent]) {
        self.committed.extend(events.iter().cloned());
    }

    /// Node reacts to an ended run once its checkpoint is captured, and to a
    /// provider turn that began.
    fn react(&mut self) -> Result<(), String> {
        let events = std::mem::take(&mut self.committed);
        if let Ok(mut host) = self.host.lock() {
            host.live_sessions = self.sessions.clone();
        }
        if let Err(error) = react(&self.writer, &self.reader, &events, &self.host) {
            self.unsupported.push(format!("reaction: {error}"));
        }
        Ok(())
    }

    fn verbatim(&mut self, commit: &Value) -> Result<(), String> {
        let events: Vec<PendingEvent> = list(commit, "events").iter().map(event).collect();
        let effects: Vec<PendingEffect> = list(commit, "effects").iter().map(effect).collect();
        self.note(&events);
        let now = events
            .first()
            .map(|e| e.occurred_at.clone())
            .unwrap_or_default();
        if let Some(command_id) = commit.get("commandId").and_then(Value::as_str) {
            let plan = CommitCommandPlan {
                command_id: command_id.to_string(),
                thread_id: text(commit, "threadId").to_string(),
                command_type: text(commit, "commandType").to_string(),
                accepted_at: text(commit, "acceptedAt").to_string(),
                events,
                effects,
                cancel_unsettled_effects: None,
                keep_stored_context_usage: false,
                fault_point: None,
            };
            self.writer
                .execute_command(command_id.to_string(), move |_| Ok(plan))
                .map_err(|e: WriterError| e.to_string())?;
        } else {
            let plan = Plan {
                events,
                effects,
                ..Plan::default()
            };
            self.writer.write(plan, now).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    fn command(&mut self, data: &Value) -> Result<(), DispatchError> {
        let command = &data["command"];
        if let Ok(mut host) = self.host.lock() {
            // The sessions Node found running when it decided this command.
            host.live_sessions = list(data, "liveSessions")
                .iter()
                .map(live_session)
                .collect();
            self.sessions.extend(host.live_sessions.iter().cloned());
        }
        let outcome = dispatch(&self.writer, &self.reader, command.clone(), &self.host)?;
        let events: Vec<PendingEvent> = outcome
            .stored_events
            .into_iter()
            .map(|stored| stored.event)
            .collect();
        self.note(&events);
        Ok(())
    }

    /// A provider event some other service stores.
    fn ingest(&mut self, input: &Value) -> Result<(), String> {
        let committed =
            ingest(&self.writer, &self.reader, input, &self.host).map_err(|e| e.to_string())?;
        self.note(&committed);
        Ok(())
    }

    fn finalize(&mut self, run_id: &str, commit: Option<&Value>) -> Result<(), String> {
        if !self.terminals.remove(run_id) {
            return Ok(());
        }
        let mut seen = std::mem::take(&mut self.seen_sessions);
        let prepared = self.prepare(&commit.into_iter().collect::<Vec<_>>(), &mut seen);
        self.seen_sessions = seen;
        prepared?;
        let Some(mut consumer) = self.consumers.remove(run_id) else {
            return Ok(());
        };
        let mut server = RunServer::new(&self.writer, &self.reader, &self.host);
        let result = consumer.finalize(&mut server);
        let committed = server.committed;
        self.note(&committed);
        self.consumers.insert(run_id.to_string(), consumer);
        result.map_err(|e| e.to_string())
    }

    fn capture(&mut self, data: &Value) -> Result<(), String> {
        let Some(checkpoint) = data.get("checkpoint") else {
            return Ok(());
        };
        if !list(data, "repositories").is_empty() {
            return Err("capturing tracked repositories is not ported".to_string());
        }
        let run_id = text(data, "runId");
        let captured_at = self
            .host
            .lock()
            .map_err(|_| "poisoned host")?
            .env()
            .now_iso();
        let captured = Captured {
            thread_id: text(data, "threadId"),
            run_id,
            materialized: list(data, "materialized"),
            checkpoint,
            captured_at: &captured_at,
        };
        let plan = {
            let mut host = self.host.lock().map_err(|_| "poisoned host")?;
            let mut env = host.env();
            capture(&SqlState(&self.reader), &captured, &mut env).map_err(|e| e.to_string())?
        };
        if plan.events.is_empty() {
            return Ok(());
        }
        self.note(&plan.events);
        let command_id = capture_command_id(run_id);
        let commit = CommitCommandPlan {
            command_id: command_id.clone(),
            thread_id: text(data, "threadId").to_string(),
            command_type: "checkpoint.capture".to_string(),
            accepted_at: plan.events[0].occurred_at.clone(),
            events: plan.events,
            effects: plan.effects,
            cancel_unsettled_effects: None,
            keep_stored_context_usage: false,
            fault_point: None,
        };
        self.writer
            .execute_command(command_id, move |_| Ok(commit))
            .map_err(|e: WriterError| e.to_string())?;
        // The effect worker settles the capture it ran.
        self.reader
            .execute(
                "UPDATE orchestration_v2_effect_outbox SET status = 'succeeded'
                 WHERE effect_id = ?1",
                params![format!("effect:checkpoint.capture:{run_id}")],
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    fn rollback(&mut self, data: &Value) -> Result<(), String> {
        let plan = {
            let mut host = self.host.lock().map_err(|_| "poisoned host")?;
            let mut env = host.env();
            rewound(
                &SqlState(&self.reader),
                data,
                data.get("snapshot"),
                &mut env,
            )
            .map_err(|e| e.to_string())?
        };
        self.note(&plan.events);
        if let Some(now) = plan.events.first().map(|e| e.occurred_at.clone()) {
            self.writer.write(plan, now).map_err(|e| e.to_string())?;
        }
        // The effect worker settles the rewind it ran.
        self.reader
            .execute(
                "UPDATE orchestration_v2_effect_outbox SET status = 'succeeded'
                 WHERE command_id = ?1 AND effect_type = 'provider-thread.rollback'",
                params![text(data, "requestId")],
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    fn turn_start(&mut self, data: &Value) -> Result<(), String> {
        if data.get("providerSession").is_none() {
            return Ok(());
        }
        let start = TurnStart {
            thread_id: text(data, "threadId"),
            run_id: text(data, "runId"),
            driver: text(data, "driver"),
            provider_session: &data["providerSession"],
            provider_thread: data.get("providerThread"),
            fork_transfer: None,
            fallback_handoff: None,
            recovery_item: None,
            // A recording names no adapter to ask.
            facts: &SessionFacts {
                known_window: None,
                can_reuse: &|_, _| false,
            },
        };
        let settings = RunSettings {
            streaming_mode: self.streaming_mode.clone(),
            background_compaction: false,
            compaction_threshold: None,
        };
        let (consumer, plan) = {
            let mut host = self.host.lock().map_err(|_| "poisoned host")?;
            let mut env = host.env();
            RunConsumer::start(&SqlState(&self.reader), &start, settings, &mut env)
                .map_err(|e| e.to_string())?
        };
        let now = plan
            .events
            .first()
            .map(|e| e.occurred_at.clone())
            .unwrap_or_default();
        self.writer.write(plan, now).map_err(|e| e.to_string())?;
        self.sessions.push(LiveSession {
            id: text(&data["providerSession"], "id").to_string(),
            reports_steer_acceptance: data["reportsSteerAcceptance"] == Value::Bool(true),
            busy: false,
            busy_threads: Vec::new(),
            applies_model_selection: applies_model_selection(&data["providerSession"]),
            own_turn: Default::default(),
        });
        self.consumers
            .insert(consumer.run_id().to_string(), consumer);
        Ok(())
    }

    /// One event the run's loop read from its provider session.
    fn provider_event(&mut self, data: &Value) -> Result<(), String> {
        let run_id = text(data, "runId").to_string();
        let Some(mut consumer) = self.consumers.remove(&run_id) else {
            return Err(format!("an event for a run without a loop: {run_id}"));
        };
        let now = data["now"].as_i64().unwrap_or_default();
        self.host.lock().map_err(|_| "poisoned host")?.now_ms = now;
        let event = &data["event"];
        let mut server = RunServer::new(&self.writer, &self.reader, &self.host);
        let result = if text(event, "type") == "idle_flush" {
            let woke_at = event["at"].as_i64().unwrap_or(0);
            consumer
                .idle_flush(&mut server, woke_at, now)
                .map(|()| false)
        } else {
            consumer.deliver(&mut server, event, now)
        };
        let committed = server.committed;
        self.note(&committed);
        self.consumers.insert(run_id.clone(), consumer);
        // Settling waits for Node's commit of it: the session's own writes
        // come in between.
        if result.map_err(|e| e.to_string())? {
            self.terminals.insert(run_id);
        }
        Ok(())
    }

    /// Computes one step; a step that is not ported is stored as Node made it.
    fn step(&mut self, marker: &Value, commits: &[&Value]) -> Result<(), String> {
        let data = &marker["data"];
        let result = match text(marker, "kind") {
            // Node was cut off before it took this command up.
            "command"
                if data["interrupted"] == Value::Bool(true)
                    && data["receipt"] != Value::Bool(true) =>
            {
                Ok(())
            }
            "command" => match self.command(data) {
                Ok(()) => Ok(()),
                // Node records a refusal as the command's outcome; so does Rust.
                Err(DispatchError::Rejected(_) | DispatchError::Unrecorded(_)) => Ok(()),
                Err(error) => Err(error.to_string()),
            },
            "ingest" => self.ingest(&data["input"]),
            "turnStart" => self.turn_start(data),
            "event" => self.provider_event(data),
            "checkpointCapture" => self.capture(data),
            "rollback" => self.rollback(data),
            _ => Ok(()),
        };
        if let Err(error) = result {
            self.unsupported
                .push(format!("{}: {error}", text(marker, "kind")));
            for commit in commits {
                self.verbatim(commit)?;
            }
        }
        Ok(())
    }
}

/// The drivers whose sessions Node gives `applyModelSelection`.
fn applies_model_selection(session: &Value) -> bool {
    matches!(
        text(session, "driver"),
        "codex" | "claudeAgent" | "antigravity"
    )
}

fn live_session(value: &Value) -> LiveSession {
    LiveSession {
        id: text(value, "id").to_string(),
        reports_steer_acceptance: value["reportsSteerAcceptance"] == Value::Bool(true),
        busy: false,
        busy_threads: Vec::new(),
        applies_model_selection: applies_model_selection(value),
        own_turn: Default::default(),
    }
}

fn run() -> Result<Value, String> {
    let mut args = std::env::args().skip(1);
    let database = PathBuf::from(args.next().ok_or("missing database path")?);
    let trace = args.next().ok_or("missing trace path")?;
    let trace: Value =
        serde_json::from_str(&std::fs::read_to_string(trace).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
    let providers = FixedProviders(
        trace["providers"]
            .as_object()
            .ok_or("missing providers")?
            .iter()
            .map(|(id, info)| {
                (
                    id.clone(),
                    ProviderInfo {
                        driver: text(info, "driver").to_string(),
                        continuation_key: format!("{}:{id}", text(info, "driver")),
                        enabled: true,
                        capabilities: info["capabilities"].clone(),
                    },
                )
            })
            .collect(),
    );
    let ids = IdQueue::default();
    let reader = Connection::open(&database).map_err(|e| e.to_string())?;
    let writer =
        WriterHandle::open_without_owner_lock_for_test(database).map_err(|e| e.to_string())?;
    let host = Arc::new(Mutex::new(Host {
        now_ms: 0,
        ids: Box::new(ids.clone()),
        providers: Box::new(providers),
        settings: Settings::default(),
        caller_limit: None,
        live_sessions: Vec::new(),
    }));
    let entries = list(&trace, "entries");
    // The harness runs every thread in one temporary workspace.
    for entry in entries {
        let command = &entry["data"]["command"];
        if text(command, "type") == "thread.create" {
            reader
                .execute(
                    "INSERT OR IGNORE INTO projection_projects
                       (project_id, title, workspace_root, scripts_json, created_at, updated_at)
                     VALUES (?1, 'recorded', ?2, '[]', '', '')",
                    params![text(command, "projectId"), text(&trace, "cwd")],
                )
                .map_err(|e| e.to_string())?;
        }
    }
    let mut replay = Replay {
        writer,
        reader,
        host,
        ids,
        consumers: HashMap::new(),
        streaming_mode: text(&trace, "streamingMode").to_string(),
        terminals: HashSet::new(),
        seen_sessions: HashSet::new(),
        committed: Vec::new(),
        sessions: Vec::new(),
        unsupported: Vec::new(),
    };

    // A step is computed when its first commit is due; its other commits, and
    // the run's settling one, are then already made.
    let computed = |entry: &Value| {
        text(entry, "kind") == "commit" && !VERBATIM.contains(&text(entry, "origin"))
    };
    let computing = |entry: &Value| {
        matches!(
            text(entry, "kind"),
            "command" | "ingest" | "turnStart" | "event" | "checkpointCapture" | "rollback"
        )
    };
    let mut steps: HashMap<usize, Vec<&Value>> = HashMap::new();
    for entry in entries.iter().filter(|entry| computed(entry)) {
        if !matches!(text(entry, "origin"), "server" | "finalize")
            && let Some(marker) = entry["marker"].as_u64()
        {
            steps.entry(marker as usize).or_default().push(entry);
        }
    }
    let mut seen_sessions: HashSet<String> = HashSet::new();
    let mut executed: HashSet<usize> = HashSet::new();
    let mut computed_commits = 0usize;
    let mut verbatim_commits = 0usize;
    // Steps that write nothing run as soon as anything after them is written.
    let catch_up = |replay: &mut Replay,
                    executed: &mut HashSet<usize>,
                    seen: &mut HashSet<String>,
                    before: usize,
                    sequence: u64|
     -> Result<(), String> {
        for (index, entry) in entries.iter().take(before).enumerate() {
            // A command that stored no events still ran after the writes its
            // receipt's sequence covers.
            let waits = entry["data"]["receiptSequence"]
                .as_u64()
                .is_some_and(|receipt| sequence <= receipt);
            if computing(entry) && !steps.contains_key(&index) && !waits && executed.insert(index) {
                replay.prepare(&[], seen)?;
                replay.step(entry, &[])?;
            }
        }
        Ok(())
    };

    for (index, entry) in entries.iter().enumerate() {
        if text(entry, "kind") != "commit" {
            continue;
        }
        let sequence = entry["sequence"].as_u64().unwrap_or(u64::MAX);
        if !computed(entry) {
            catch_up(
                &mut replay,
                &mut executed,
                &mut seen_sessions,
                index,
                sequence,
            )?;
            verbatim_commits += 1;
            replay.verbatim(entry)?;
            continue;
        }
        computed_commits += 1;
        catch_up(
            &mut replay,
            &mut executed,
            &mut seen_sessions,
            index,
            sequence,
        )?;
        match (text(entry, "origin"), entry["marker"].as_u64()) {
            ("finalize", _) => {
                let run_id = list(entry, "events")
                    .iter()
                    .find(|event| text(event, "type") == "run.updated")
                    .map_or("", |event| text(&event["payload"], "id"));
                if let Err(error) = replay.finalize(run_id, Some(entry)) {
                    replay.unsupported.push(format!("finalize: {error}"));
                    replay.verbatim(entry)?;
                }
            }
            ("server", _) => {
                // Node's reaction to an ended run reads the wall clock.
                replay.prepare(&[entry], &mut seen_sessions)?;
                replay.react()?;
            }
            (_, Some(marker)) => {
                let marker = marker as usize;
                if executed.insert(marker) {
                    let commits = steps.get(&marker).map_or(&[][..], Vec::as_slice);
                    replay.prepare(commits, &mut seen_sessions)?;
                    replay.step(&entries[marker], commits)?;
                }
            }
            (origin, None) => return Err(format!("a {origin} commit without its step")),
        }
    }
    catch_up(
        &mut replay,
        &mut executed,
        &mut seen_sessions,
        entries.len(),
        u64::MAX,
    )?;
    // A run Node did not settle must not be settled here either.
    for run_id in replay.terminals.iter().cloned().collect::<Vec<_>>() {
        if let Err(error) = replay.finalize(&run_id, None) {
            replay.unsupported.push(format!("finalize: {error}"));
        }
    }
    replay.react()?;
    replay.writer.shutdown();
    Ok(json!({
        "computed": computed_commits,
        "verbatim": verbatim_commits,
        "unsupported": replay.unsupported,
    }))
}

fn main() {
    match run() {
        Ok(result) => println!("{result}"),
        Err(error) => {
            eprintln!("run_probe: {error}");
            std::process::exit(1);
        }
    }
}
