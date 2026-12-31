#![forbid(unsafe_code)]

use std::{error::Error, fs, path::PathBuf};

use ocean_providers::{ProviderAdapterEvent, ReplayTranscript, WarningLog};
use ocean_server::{
    ownership::OwnerLock,
    writer::{CommitCommandPlan, PendingEvent, WriterHandle},
};
use rusqlite::{Connection, params};
use serde_json::json;

type TestResult = Result<(), Box<dyn Error + Send + Sync>>;

fn temp_dir(name: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    std::env::temp_dir().join(format!(
        "ocean-prov-db-{name}-{}-{nanos}",
        std::process::id()
    ))
}

fn create_minimal_write_db(path: &std::path::Path) -> rusqlite::Result<()> {
    let conn = Connection::open(path)?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         CREATE TABLE effect_sql_migrations (migration_id INTEGER PRIMARY KEY);
         INSERT INTO effect_sql_migrations VALUES (178);
         CREATE TABLE orchestration_events (
           sequence INTEGER PRIMARY KEY AUTOINCREMENT, event_id TEXT NOT NULL,
           aggregate_kind TEXT NOT NULL, stream_id TEXT NOT NULL, stream_version INTEGER NOT NULL,
           event_type TEXT NOT NULL, occurred_at TEXT NOT NULL, command_id TEXT,
           causation_event_id TEXT, correlation_id TEXT, actor_kind TEXT NOT NULL,
           payload_json TEXT NOT NULL, metadata_json TEXT NOT NULL,
           application_event_version INTEGER NOT NULL
         );
         CREATE TABLE orchestration_command_receipts (
           command_id TEXT PRIMARY KEY, aggregate_kind TEXT NOT NULL, aggregate_id TEXT NOT NULL,
           accepted_at TEXT NOT NULL, result_sequence INTEGER NOT NULL, status TEXT NOT NULL,
           error TEXT, command_type TEXT NOT NULL DEFAULT ''
         );
         CREATE TABLE orchestration_v2_effect_outbox (
           effect_id TEXT PRIMARY KEY, command_id TEXT NOT NULL, thread_id TEXT NOT NULL,
           effect_type TEXT NOT NULL, payload_json TEXT NOT NULL, status TEXT NOT NULL,
           attempt_count INTEGER NOT NULL DEFAULT 0, lease_owner TEXT,
           available_at TEXT NOT NULL, created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
           completed_at TEXT, last_error TEXT
         );
         CREATE TABLE orchestration_v2_projection_metadata (
           projection_name TEXT PRIMARY KEY, schema_version INTEGER NOT NULL,
           last_sequence INTEGER NOT NULL, updated_at TEXT NOT NULL
         );
         INSERT INTO orchestration_v2_projection_metadata VALUES ('thread-projections', 2, 0, '2026-06-01T12:00:00.000Z');
         CREATE TABLE orchestration_v2_projection_threads (
           thread_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, title TEXT NOT NULL,
           default_provider TEXT NOT NULL, runtime_mode TEXT NOT NULL, interaction_mode TEXT NOT NULL,
           active_provider_thread_id TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
           archived_at TEXT, deleted_at TEXT, payload_json TEXT NOT NULL,
           provider_instance_id TEXT, fork_run_ids_json TEXT
         );
         CREATE TABLE orchestration_v2_projection_runs (
           run_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, ordinal INTEGER NOT NULL,
           provider TEXT NOT NULL, provider_thread_id TEXT, status TEXT NOT NULL,
           requested_at TEXT NOT NULL, completed_at TEXT, payload_json TEXT NOT NULL,
           provider_instance_id TEXT, model_anchor INTEGER NOT NULL DEFAULT 0
         );
         CREATE TABLE orchestration_v2_projection_run_attempts (
           attempt_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, run_id TEXT NOT NULL,
           attempt_ordinal INTEGER NOT NULL, root_node_id TEXT, provider TEXT,
           provider_instance_id TEXT, provider_thread_id TEXT, provider_turn_id TEXT,
           status TEXT, payload_json TEXT NOT NULL
         );
         CREATE TABLE orchestration_v2_projection_nodes (
           node_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, run_id TEXT,
           parent_node_id TEXT, root_node_id TEXT, kind TEXT, status TEXT,
           provider_thread_id TEXT, provider_turn_id TEXT,
           started_at TEXT, completed_at TEXT, payload_json TEXT NOT NULL
         );
         CREATE TABLE orchestration_v2_projection_subagents (
           subagent_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, run_id TEXT,
           parent_node_id TEXT NOT NULL, provider TEXT NOT NULL, driver TEXT NOT NULL,
           provider_instance_id TEXT NOT NULL, provider_thread_id TEXT, child_thread_id TEXT,
           origin TEXT NOT NULL, status TEXT NOT NULL, started_at TEXT, completed_at TEXT,
           updated_at TEXT NOT NULL, completion_delivery_state TEXT, payload_json TEXT NOT NULL
         );
         CREATE TABLE orchestration_v2_projection_provider_sessions (
           provider_session_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL,
           provider TEXT NOT NULL, driver TEXT NOT NULL, provider_instance_id TEXT NOT NULL,
           status TEXT NOT NULL, updated_at TEXT NOT NULL, payload_json TEXT NOT NULL
         );
         CREATE TABLE orchestration_v2_projection_provider_threads (
           provider_thread_id TEXT PRIMARY KEY, thread_id TEXT, owner_node_id TEXT,
           provider TEXT NOT NULL, driver TEXT NOT NULL, provider_instance_id TEXT NOT NULL,
           provider_session_id TEXT, status TEXT NOT NULL, first_run_ordinal INTEGER,
           last_run_ordinal INTEGER, updated_at TEXT NOT NULL, payload_json TEXT NOT NULL
         );
         CREATE TABLE orchestration_v2_projection_provider_turns (
           provider_turn_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL,
           provider_thread_id TEXT NOT NULL, node_id TEXT NOT NULL, run_attempt_id TEXT,
           ordinal INTEGER NOT NULL, status TEXT NOT NULL, started_at TEXT,
           completed_at TEXT, payload_json TEXT NOT NULL
         );
         CREATE TABLE orchestration_v2_turn_item_positions (
           thread_id TEXT NOT NULL, turn_item_id TEXT NOT NULL, ordinal INTEGER NOT NULL,
           PRIMARY KEY (thread_id, turn_item_id)
         );
         CREATE TABLE orchestration_v2_projection_turn_items (
           turn_item_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, run_id TEXT,
           node_id TEXT, provider_thread_id TEXT, provider_turn_id TEXT, parent_item_id TEXT,
           ordinal INTEGER NOT NULL, type TEXT, status TEXT, updated_at TEXT,
           payload_json TEXT NOT NULL, inline_work_output INTEGER NOT NULL DEFAULT 0
         );
         CREATE TABLE orchestration_v2_projection_runtime_requests (
           runtime_request_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL,
           node_id TEXT, provider_turn_id TEXT, kind TEXT, status TEXT,
           created_at TEXT, resolved_at TEXT, payload_json TEXT NOT NULL
         );
         CREATE TABLE orchestration_v2_projection_messages (
           message_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, run_id TEXT,
           node_id TEXT, role TEXT NOT NULL, streaming INTEGER NOT NULL DEFAULT 0,
           created_at TEXT NOT NULL, updated_at TEXT NOT NULL, payload_json TEXT NOT NULL,
           search_text TEXT, cjk_bigrams TEXT
         );
         CREATE TABLE orchestration_v2_projection_plans (
           plan_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, run_id TEXT,
           node_id TEXT, kind TEXT NOT NULL, status TEXT NOT NULL, payload_json TEXT NOT NULL
         );
         CREATE TABLE orchestration_v2_projection_provider_session_bindings (
           provider_session_id TEXT NOT NULL, thread_id TEXT NOT NULL,
           PRIMARY KEY (provider_session_id, thread_id)
         );
         CREATE TABLE orchestration_v2_pending_settle_scripts (
           thread_id TEXT PRIMARY KEY, script_json TEXT NOT NULL, created_at TEXT NOT NULL
         );",
    )?;
    Ok(())
}

fn events_to_pending(
    driver: &str,
    thread_id: &str,
    run_id: &str,
    cmd_id: &str,
    events: &[ProviderAdapterEvent],
) -> Vec<PendingEvent> {
    let mut out = Vec::new();
    let mut item_ordinal = 0i64;
    for (idx, ev) in events.iter().enumerate() {
        let now = "2026-06-01T12:00:00.000Z".to_string();
        match ev {
            ProviderAdapterEvent::NodeUpdated {
                node_id,
                kind,
                status,
                ..
            } => {
                out.push(PendingEvent {
                    event_id: format!("ev:{cmd_id}:{idx}"),
                    thread_id: thread_id.to_string(),
                    event_type: "node.updated".to_string(),
                    occurred_at: now.clone(),
                    payload: json!({
                        "id": node_id,
                        "threadId": thread_id,
                        "kind": kind,
                        "status": status,
                        "startedAt": now,
                    }),
                    run_id: Some(run_id.to_string()),
                    node_id: Some(node_id.clone()),
                    driver: Some(driver.to_string()),
                    provider_instance_id: Some(driver.to_string()),
                    raw_event_id: Some(format!("raw:{idx}")),
                    cleanup: None,
                });
            }
            ProviderAdapterEvent::TurnItemUpdated {
                item_id,
                item_type,
                status,
                text,
                ..
            } => {
                item_ordinal += 1;
                out.push(PendingEvent {
                    event_id: format!("ev:{cmd_id}:{idx}"),
                    thread_id: thread_id.to_string(),
                    event_type: "turn-item.updated".to_string(),
                    occurred_at: now.clone(),
                    payload: json!({
                        "id": item_id,
                        "threadId": thread_id,
                        "runId": run_id,
                        "type": item_type,
                        "ordinal": item_ordinal,
                        "status": status,
                        "text": text,
                        "startedAt": now,
                        "updatedAt": now,
                    }),
                    run_id: Some(run_id.to_string()),
                    node_id: None,
                    driver: Some(driver.to_string()),
                    provider_instance_id: Some(driver.to_string()),
                    raw_event_id: Some(format!("raw:{idx}")),
                    cleanup: None,
                });
            }
            ProviderAdapterEvent::TurnTerminal { status, .. } => {
                let st = match status {
                    ocean_providers::TurnTerminalStatus::Completed => "completed",
                    ocean_providers::TurnTerminalStatus::Interrupted => "interrupted",
                    ocean_providers::TurnTerminalStatus::Cancelled => "cancelled",
                    ocean_providers::TurnTerminalStatus::Failed => "failed",
                };
                out.push(PendingEvent {
                    event_id: format!("ev:{cmd_id}:{idx}"),
                    thread_id: thread_id.to_string(),
                    event_type: "run.updated".to_string(),
                    occurred_at: now.clone(),
                    payload: json!({
                        "id": run_id,
                        "threadId": thread_id,
                        "ordinal": 1,
                        "provider": driver,
                        "providerInstanceId": driver,
                        "status": st,
                        "requestedAt": now,
                        "completedAt": now,
                    }),
                    run_id: Some(run_id.to_string()),
                    node_id: None,
                    driver: Some(driver.to_string()),
                    provider_instance_id: Some(driver.to_string()),
                    raw_event_id: Some(format!("raw:{idx}")),
                    cleanup: None,
                });
            }
            _ => {}
        }
    }
    out
}

#[test]
fn commits_recorded_codex_and_claude_events_through_package_06_writer() -> TestResult {
    let fixtures =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../apps/server/testkit/fixtures");
    for (driver, file) in [
        ("codex", "simple/codex_transcript.ndjson"),
        ("claudeAgent", "simple/claude_transcript.ndjson"),
    ] {
        let dir = temp_dir(driver);
        fs::create_dir_all(&dir)?;
        let db_path = dir.join("statev2.sqlite");
        create_minimal_write_db(&db_path)?;

        let owner_lock = OwnerLock::acquire(&dir)?;
        let writer = WriterHandle::open(db_path.clone(), owner_lock)?;

        let warnings = WarningLog::new();
        let transcript = ReplayTranscript::from_file(&fixtures.join(file))?;
        let norm_events = transcript.replay_normalized(&warnings)?;
        assert!(warnings.snapshot().is_empty());

        let thread_id = format!("thread:{driver}:simple");
        let run_id = format!("run:{driver}:1");
        let cmd_id = format!("cmd:{driver}:simple");
        let pending = events_to_pending(driver, &thread_id, &run_id, &cmd_id, &norm_events);
        let expected_count = pending.len() as i64;
        assert!(
            expected_count >= 2,
            "{driver} expected turn items + terminal run"
        );

        let outcome = writer.execute_command(cmd_id.clone(), move |_conn| {
            Ok(CommitCommandPlan {
                command_id: cmd_id.clone(),
                thread_id: thread_id.clone(),
                command_type: "provider.replay".to_string(),
                accepted_at: "2026-06-01T12:00:00.000Z".to_string(),
                events: pending,
                effects: Vec::new(),
                cancel_unsettled_effects: None,
                keep_stored_context_usage: false,
                fault_point: None,
            })
        })?;
        assert!(outcome.committed);
        assert_eq!(outcome.stored_events.len() as i64, expected_count);
        writer.shutdown();

        let ro = Connection::open(&db_path)?;
        let ev_count: i64 = ro.query_row("SELECT COUNT(*) FROM orchestration_events", [], |r| {
            r.get(0)
        })?;
        let run_status: String = ro.query_row(
            "SELECT status FROM orchestration_v2_projection_runs WHERE run_id = ?1",
            params![run_id],
            |r| r.get(0),
        )?;
        let receipt_seq: i64 = ro.query_row(
            "SELECT result_sequence FROM orchestration_command_receipts WHERE command_id = ?1",
            params![format!("cmd:{driver}:simple")],
            |r| r.get(0),
        )?;
        let meta_seq: i64 = ro.query_row(
            "SELECT last_sequence FROM orchestration_v2_projection_metadata WHERE projection_name = 'thread-projections'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(ev_count, expected_count);
        assert_eq!(run_status, "completed");
        assert_eq!(receipt_seq, expected_count);
        assert_eq!(meta_seq, expected_count);
        drop(ro);
        let _ = fs::remove_dir_all(&dir);
    }
    Ok(())
}
