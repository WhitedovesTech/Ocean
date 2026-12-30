//! What a restart does to work a dead server left, on a real database. The
//! exact rows are compared with Node by `scripts/rust-compare/compare-recovery.ts`.

use std::{
    error::Error,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use ocean_orchestrator::{Ids, Plan, ProviderInfo, Providers, Settings, Trigger};
use ocean_server::{
    effect_outbox::{self, ClaimOptions},
    orchestrator::{Host, dispatch, recovery::recover},
    writer::{PendingEvent, WriterHandle},
};
use rusqlite::{Connection, params};
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn Error>>;

const NOW_MS: i64 = 1_780_315_201_000;
const NOW: &str = "2026-06-01T12:00:01.000Z";

struct CountingIds(u64);

impl Ids for CountingIds {
    fn uuid_v4(&mut self) -> String {
        self.0 += 1;
        format!("00000000-0000-4000-8000-{:012x}", self.0)
    }

    fn uuid_v7(&mut self) -> String {
        self.uuid_v4()
    }
}

struct AnyProvider;

impl Providers for AnyProvider {
    fn get(&self, instance_id: &str) -> Option<ProviderInfo> {
        Some(ProviderInfo {
            driver: instance_id.to_string(),
            continuation_key: instance_id.to_string(),
            enabled: true,
            capabilities: json!({ "sessions": {}, "turns": {}, "threads": {} }),
        })
    }
}

fn event(thread: &str, event_type: &str, payload: &Value, run_id: Option<&str>) -> PendingEvent {
    PendingEvent {
        event_id: format!("event:{thread}:{event_type}"),
        thread_id: thread.to_string(),
        event_type: event_type.to_string(),
        occurred_at: NOW.to_string(),
        payload: payload.clone(),
        run_id: run_id.map(str::to_string),
        node_id: None,
        driver: Some("codex".to_string()),
        provider_instance_id: Some("codex".to_string()),
        raw_event_id: None,
        cleanup: None,
    }
}

struct Server {
    directory: PathBuf,
    writer: WriterHandle,
    reader: Connection,
    host: Arc<Mutex<Host>>,
}

impl Server {
    fn start(name: &str) -> Result<Self, Box<dyn Error>> {
        let directory =
            std::env::temp_dir().join(format!("ocean-recovery-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory)?;
        let database = directory.join("statev2.sqlite");
        let schema = Connection::open(&database)?;
        schema.execute_batch(include_str!("fixtures/orchestration_schema.sql"))?;
        schema.execute_batch(
            "PRAGMA journal_mode = WAL;
             INSERT INTO orchestration_v2_projection_metadata
               VALUES ('thread-projections', 2, 0, '2026-06-01T12:00:00.000Z');
             INSERT INTO projection_projects (project_id, title, workspace_root, scripts_json,
               created_at, updated_at) VALUES ('project:1', 'project', '.', '[]', '', '');",
        )?;
        drop(schema);
        Ok(Self {
            writer: WriterHandle::open_without_owner_lock_for_test(database.clone())?,
            reader: Connection::open(database)?,
            host: Arc::new(Mutex::new(Host {
                now_ms: NOW_MS,
                ids: Box::new(CountingIds(0)),
                providers: Box::new(AnyProvider),
                settings: Settings::default(),
                caller_limit: None,
                live_sessions: Vec::new(),
            })),
            directory,
        })
    }

    /// A thread whose first message has a run waiting on its provider.
    fn send(&self, thread: &str, provider: &str) -> TestResult {
        let model = json!({ "instanceId": provider, "model": "model" });
        for command in [
            json!({ "type": "thread.create", "createdBy": "user", "creationSource": "web",
                "commandId": format!("create:{thread}"), "threadId": thread,
                "projectId": "project:1", "title": thread, "modelSelection": model,
                "runtimeMode": "full-access", "interactionMode": "default",
                "branch": null, "worktreePath": null }),
            json!({ "type": "message.dispatch", "createdBy": "user", "creationSource": "web",
                "commandId": format!("send:{thread}"), "threadId": thread,
                "messageId": format!("message:{thread}"), "text": "Work", "attachments": [],
                "modelSelection": model, "dispatchMode": { "type": "start_immediately" } }),
        ] {
            dispatch(&self.writer, &self.reader, command, &self.host)?;
        }
        Ok(())
    }

    fn one(&self, sql: &str, value: &str) -> Result<String, Box<dyn Error>> {
        Ok(self
            .reader
            .query_row(sql, params![value], |row| row.get(0))?)
    }

    fn run_status(&self, thread: &str) -> Result<String, Box<dyn Error>> {
        self.one(
            "SELECT status FROM orchestration_v2_projection_runs WHERE thread_id = ?1",
            thread,
        )
    }

    /// The provider took the turn up.
    fn provider_started(&self, thread: &str) -> TestResult {
        let mut run: Value = serde_json::from_str(&self.one(
            "SELECT payload_json FROM orchestration_v2_projection_runs WHERE thread_id = ?1",
            thread,
        )?)?;
        run["status"] = json!("running");
        run["startedAt"] = json!(NOW);
        let turn = json!({ "id": format!("turn:{thread}"), "providerThreadId": run["providerThreadId"],
            "nodeId": run["rootNodeId"], "runAttemptId": run["activeAttemptId"],
            "nativeTurnRef": null, "ordinal": 1, "status": "running", "startedAt": NOW,
            "completedAt": null });
        self.writer.write(
            Plan {
                events: vec![
                    event(thread, "run.updated", &run, run["id"].as_str()),
                    event(thread, "provider-turn.updated", &turn, run["id"].as_str()),
                ],
                ..Plan::default()
            },
            NOW.to_string(),
        )?;
        Ok(())
    }

    fn restart(&self) -> TestResult {
        // Recovery holds the host while it reads the clock.
        let now = self.host.lock().map_or(0, |host| host.now_ms);
        recover(
            &self.writer,
            &self.reader,
            Trigger::Startup,
            &|_| false,
            &|| now,
            &self.host,
        )?;
        Ok(())
    }

    fn stop(self) {
        self.writer.shutdown();
        drop(self.reader);
        let _ = std::fs::remove_dir_all(self.directory);
    }
}

#[test]
fn a_restart_ends_the_turn_it_lost_and_drops_its_effects() -> TestResult {
    let server = Server::start("mid-turn")?;
    server.send("thread:a", "codex")?;
    let claimed = effect_outbox::claim_next(
        &server.reader,
        "dead-worker",
        &ClaimOptions::default(),
        NOW_MS,
    )?
    .ok_or("no effect to claim")?;
    server.provider_started("thread:a")?;

    server.restart()?;

    assert_eq!(server.run_status("thread:a")?, "cancelled");
    let effect = server.one(
        "SELECT status FROM orchestration_v2_effect_outbox WHERE effect_id = ?1",
        &claimed.effect_id,
    )?;
    assert_eq!(effect, "cancelled");
    server.stop();
    Ok(())
}

#[test]
fn an_approval_nobody_can_answer_expires_and_each_thread_recovers_on_its_own() -> TestResult {
    let server = Server::start("approval")?;
    server.send("thread:a", "codex")?;
    server.send("thread:b", "claudeAgent")?;
    server.provider_started("thread:a")?;
    let run = server.one(
        "SELECT run_id FROM orchestration_v2_projection_runs WHERE thread_id = ?1",
        "thread:a",
    )?;
    let node = json!({ "id": "node:request", "threadId": "thread:a", "runId": run,
        "parentNodeId": null, "rootNodeId": "node:request", "kind": "approval_request",
        "status": "waiting", "countsForRun": false, "providerThreadId": null,
        "providerTurnId": null, "nativeItemRef": null, "runtimeRequestId": "request:1",
        "checkpointScopeId": null, "startedAt": NOW, "completedAt": null });
    let request = json!({ "id": "request:1", "nodeId": "node:request", "providerTurnId": null,
        "nativeRequestRef": null, "kind": "command", "status": "pending",
        "responseCapability": { "type": "live", "providerSessionId": "session:1" },
        "createdAt": NOW, "resolvedAt": null });
    server.writer.write(
        Plan {
            events: vec![
                event("thread:a", "node.updated", &node, Some(&run)),
                event("thread:a", "runtime-request.updated", &request, Some(&run)),
            ],
            ..Plan::default()
        },
        NOW.to_string(),
    )?;

    server.restart()?;

    let status = |sql: &str, id: &str| server.one(sql, id);
    assert_eq!(
        status(
            "SELECT status FROM orchestration_v2_projection_runtime_requests
             WHERE runtime_request_id = ?1",
            "request:1",
        )?,
        "expired"
    );
    assert_eq!(
        status(
            "SELECT status FROM orchestration_v2_projection_nodes WHERE node_id = ?1",
            "node:request",
        )?,
        "cancelled"
    );
    assert_eq!(server.run_status("thread:a")?, "cancelled");
    // Thread B's turn never reached its provider, so it goes back to its queue.
    assert_eq!(server.run_status("thread:b")?, "queued");
    server.stop();
    Ok(())
}
