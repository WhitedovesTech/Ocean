#![forbid(unsafe_code)]

use std::{
    collections::{BTreeSet, HashMap},
    error::Error,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use ocean_server::{
    app::build_router,
    auth::AuthStore,
    db_watch::DbWatcher,
    errors::{UnimplementedLog, typed_error_for_method},
    protocol::Incoming,
    server_config::SETTINGS_DEFAULTS_DIGEST,
    settings::SettingsStore,
    state::AppState,
    storage::Store,
    thread_wire::{ThreadStreamOptions, build_thread_snapshot_stream_item},
};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Message, client::IntoClientRequest},
};

type TestResult = Result<(), Box<dyn Error + Send + Sync>>;

const FIXTURE: &str = include_str!("fixtures/recorded_protocol.json");

struct SeedDb {
    conn: Connection,
}

impl SeedDb {
    fn create(path: &Path) -> rusqlite::Result<Self> {
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE effect_sql_migrations (migration_id INTEGER PRIMARY KEY);
             INSERT INTO effect_sql_migrations VALUES (178);
             CREATE TABLE projection_projects (
               project_id TEXT PRIMARY KEY, title TEXT NOT NULL, workspace_root TEXT NOT NULL,
               scripts_json TEXT NOT NULL, created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
               deleted_at TEXT, default_model_selection_json TEXT, default_thread_env_mode TEXT,
               favicon_path TEXT, auto_pull INTEGER NOT NULL DEFAULT 0, project_icon_json TEXT,
               pinned_at TEXT, archived_at TEXT, has_custom_title INTEGER NOT NULL DEFAULT 0,
               tracked_folders_json TEXT NOT NULL DEFAULT '[]'
             );
             CREATE TABLE orchestration_events (
               sequence INTEGER PRIMARY KEY, event_id TEXT NOT NULL, application_event_version INTEGER NOT NULL,
               aggregate_kind TEXT NOT NULL, stream_id TEXT NOT NULL, event_type TEXT NOT NULL,
               occurred_at TEXT NOT NULL, command_id TEXT, causation_event_id TEXT, correlation_id TEXT,
               payload_json TEXT NOT NULL, metadata_json TEXT NOT NULL
             );
             CREATE TABLE orchestration_v2_projection_metadata (
               projection_name TEXT PRIMARY KEY, schema_version INTEGER NOT NULL,
               last_sequence INTEGER NOT NULL, updated_at TEXT NOT NULL
             );
             INSERT INTO orchestration_v2_projection_metadata VALUES ('thread-projections', 2, 1, '2026-01-01T00:00:00.000Z');
             CREATE TABLE orchestration_v2_projection_threads (
               thread_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, title TEXT NOT NULL,
               default_provider TEXT NOT NULL, runtime_mode TEXT NOT NULL, interaction_mode TEXT NOT NULL,
               active_provider_thread_id TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
               archived_at TEXT, deleted_at TEXT, payload_json TEXT NOT NULL,
               provider_instance_id TEXT, fork_run_ids_json TEXT
             );
             CREATE TABLE orchestration_v2_projection_thread_item_counts (
               thread_id TEXT PRIMARY KEY, item_count INTEGER NOT NULL
             );
             CREATE TABLE orchestration_v2_projection_runs (
               run_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, ordinal INTEGER NOT NULL,
               provider TEXT NOT NULL, provider_thread_id TEXT, status TEXT NOT NULL,
               requested_at TEXT NOT NULL, completed_at TEXT, payload_json TEXT NOT NULL,
               provider_instance_id TEXT, model_anchor INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE orchestration_v2_projection_run_attempts (
               attempt_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, attempt_ordinal INTEGER NOT NULL,
               payload_json TEXT NOT NULL
             );
             CREATE TABLE orchestration_v2_projection_nodes (
               node_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, started_at TEXT, payload_json TEXT NOT NULL
             );
             CREATE TABLE orchestration_v2_projection_subagents (
               subagent_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, started_at TEXT, payload_json TEXT NOT NULL
             );
             CREATE TABLE orchestration_v2_projection_provider_sessions (
               provider_session_id TEXT PRIMARY KEY, thread_id TEXT, driver TEXT,
               provider_instance_id TEXT, payload_json TEXT NOT NULL
             );
             CREATE TABLE orchestration_v2_projection_provider_session_bindings (
               provider_session_id TEXT NOT NULL, thread_id TEXT NOT NULL,
               PRIMARY KEY (provider_session_id, thread_id)
             );
             CREATE TABLE orchestration_v2_projection_provider_threads (
               provider_thread_id TEXT PRIMARY KEY, thread_id TEXT, first_run_ordinal INTEGER,
               updated_at TEXT NOT NULL, payload_json TEXT NOT NULL
             );
             CREATE TABLE orchestration_v2_projection_provider_turns (
               provider_turn_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, ordinal INTEGER NOT NULL,
               payload_json TEXT NOT NULL
             );
             CREATE TABLE orchestration_v2_projection_runtime_requests (
               runtime_request_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, payload_json TEXT NOT NULL
             );
             CREATE TABLE orchestration_v2_projection_messages (
               message_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, run_id TEXT,
               role TEXT NOT NULL DEFAULT 'user',
               created_at TEXT NOT NULL, updated_at TEXT NOT NULL DEFAULT '2026-01-01T00:00:00.000Z',
               payload_json TEXT NOT NULL
             );
             CREATE TABLE orchestration_v2_projection_plans (
               plan_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, payload_json TEXT NOT NULL
             );
             CREATE TABLE orchestration_v2_turn_item_positions (
               thread_id TEXT NOT NULL, turn_item_id TEXT NOT NULL, ordinal INTEGER NOT NULL,
               PRIMARY KEY (thread_id, turn_item_id)
             );
             CREATE TABLE orchestration_v2_projection_turn_items (
               turn_item_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, run_id TEXT, type TEXT, status TEXT, ordinal INTEGER NOT NULL,
               payload_json TEXT NOT NULL
             );
             CREATE TABLE orchestration_v2_projection_checkpoint_scopes (
               scope_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, ordinal_within_parent INTEGER NOT NULL,
               payload_json TEXT NOT NULL
             );
             CREATE TABLE orchestration_v2_projection_checkpoints (
               checkpoint_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, ordinal_within_scope INTEGER NOT NULL,
               payload_json TEXT NOT NULL
             );
             CREATE TABLE orchestration_v2_projection_context_handoffs (
               handoff_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, payload_json TEXT NOT NULL
             );
             CREATE TABLE orchestration_v2_projection_context_transfers (
               transfer_id TEXT PRIMARY KEY, source_thread_id TEXT NOT NULL,
               target_thread_id TEXT NOT NULL, payload_json TEXT NOT NULL
             );",
        )?;
        Ok(Self { conn })
    }

    fn seed_sample_thread(
        &self,
        thread_id: &str,
        project_id: &str,
        title: &str,
    ) -> rusqlite::Result<()> {
        let now = "2026-01-01T00:00:00.000Z";
        self.conn.execute(
            "INSERT INTO projection_projects (project_id, title, workspace_root, scripts_json, created_at, updated_at)
             VALUES (?1, 'Demo', '.', '[]', ?2, ?2)",
            params![project_id, now],
        )?;
        let thread_payload = json!({
            "createdBy": "user", "creationSource": "web", "id": thread_id, "projectId": project_id,
            "title": title, "providerInstanceId": "devReplay",
            "modelSelection": { "instanceId": "devReplay", "model": "showcase" },
            "runtimeMode": "full-access", "interactionMode": "default",
            "branch": null, "worktreePath": null, "pullRequests": [],
            "lineage": { "parentThreadId": null, "relationshipToParent": null, "rootThreadId": thread_id },
            "forkedFrom": null, "activeProviderThreadId": null,
            "createdAt": now, "updatedAt": now, "archivedAt": null,
            "settledOverride": null, "settledAt": null, "deletedAt": null
        })
        .to_string();
        self.conn.execute(
            "INSERT INTO orchestration_v2_projection_threads (thread_id, project_id, title, default_provider, runtime_mode, interaction_mode, created_at, updated_at, payload_json, provider_instance_id)
             VALUES (?1, ?2, ?3, 'acpRegistry', 'full-access', 'default', ?4, ?4, ?5, 'devReplay')",
            params![thread_id, project_id, title, now, thread_payload],
        )?;
        self.conn.execute(
            "INSERT INTO orchestration_v2_projection_thread_item_counts (thread_id, item_count) VALUES (?1, 1)",
            params![thread_id],
        )?;
        let msg_payload = json!({
            "id": "msg-1", "threadId": thread_id, "role": "user", "text": "Hello", "streaming": false,
            "createdAt": now, "updatedAt": now
        })
        .to_string();
        self.conn.execute(
            "INSERT INTO orchestration_v2_projection_messages (message_id, thread_id, created_at, payload_json)
             VALUES ('msg-1', ?1, ?2, ?3)",
            params![thread_id, now, msg_payload],
        )?;
        let item_payload = json!({
            "id": "ti-1", "threadId": thread_id, "type": "user_message", "messageId": "msg-1",
            "ordinal": 1, "status": "completed", "text": "Hello", "streaming": false,
            "startedAt": now, "completedAt": now, "updatedAt": now
        })
        .to_string();
        self.conn.execute(
            "INSERT INTO orchestration_v2_projection_turn_items (turn_item_id, thread_id, ordinal, payload_json)
             VALUES ('ti-1', ?1, 1, ?2)",
            params![thread_id, item_payload],
        )?;
        let anchor_payload = json!({
            "id": "sub-1", "threadId": thread_id, "prompt": "Resolved anchor prompt",
            "status": "running"
        })
        .to_string();
        self.conn.execute(
            "INSERT INTO orchestration_events VALUES (1, 'ev-1', 2, 'thread', ?1, 'subagent.updated', ?2, 'cmd-1', NULL, NULL, ?3, '{}')",
            params![thread_id, now, anchor_payload],
        )?;
        Ok(())
    }

    fn append_subagent_prompt_ref_event(
        &self,
        thread_id: &str,
        sequence: i64,
        anchor_seq: i64,
    ) -> rusqlite::Result<()> {
        let now = "2026-01-01T00:01:00.000Z";
        let payload = json!({
            "id": "sub-1", "threadId": thread_id, "prompt": "",
            "promptSequence": anchor_seq, "status": "running",
            "title": "Helper", "result": null
        })
        .to_string();
        self.conn.execute(
            "INSERT INTO orchestration_events VALUES (?1, ?2, 2, 'thread', ?3, 'subagent.updated', ?4, 'cmd-2', NULL, NULL, ?5, '{\"runId\":\"run-1\"}')",
            params![sequence, format!("ev-{sequence}"), thread_id, now, payload],
        )?;
        Ok(())
    }
}

fn temp_dir(name: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    std::env::temp_dir().join(format!("ocean-rust-test-{name}-{nanos}"))
}

fn expand_ids(container: &mut Value, ids: &[Value]) {
    let expand_record = |record: &mut serde_json::Map<String, Value>| {
        let keys: Vec<String> = record.keys().cloned().collect();
        for key in keys {
            if key == "id" || key.ends_with("Id") {
                if let Some(idx) = record.get(&key).and_then(Value::as_u64)
                    && let Some(resolved) = ids.get(idx as usize)
                {
                    record.insert(key, resolved.clone());
                }
            } else if key == "item"
                && let Some(Value::Object(item)) = record.get_mut(&key)
            {
                let item_keys: Vec<String> = item.keys().cloned().collect();
                for ik in item_keys {
                    if (ik == "id" || ik.ends_with("Id"))
                        && let Some(idx) = item.get(&ik).and_then(Value::as_u64)
                        && let Some(resolved) = ids.get(idx as usize)
                    {
                        item.insert(ik, resolved.clone());
                    }
                }
            }
        }
    };

    if let Some(map) = container.as_object_mut() {
        for value in map.values_mut() {
            match value {
                Value::Array(items) => {
                    for entry in items {
                        if let Some(rec) = entry.as_object_mut() {
                            expand_record(rec);
                        }
                    }
                }
                Value::Object(rec) => expand_record(rec),
                _ => {}
            }
        }
    }
}

#[test]
fn all_recorded_client_messages_decode_and_unimplemented_errors_are_typed() -> TestResult {
    let fixture: Value = serde_json::from_str(FIXTURE)?;
    let client_messages = fixture["clientMessages"]
        .as_array()
        .ok_or("clientMessages missing")?;
    assert!(!client_messages.is_empty());

    let log = UnimplementedLog::new();
    let handled = BTreeSet::from([
        "subscribeServerConfig",
        "orchestration.subscribeShell",
        "orchestration.subscribeThread",
        "orchestration.getThreadFamily",
    ]);

    for raw in client_messages {
        let decoded: Incoming = serde_json::from_value(raw.clone())?;
        if let Incoming::Request { tag, payload, .. } = decoded
            && !handled.contains(tag.as_str())
        {
            log.record_once(&tag);
            let err = typed_error_for_method(&tag, &payload);
            assert!(err.get("_tag").and_then(Value::as_str).is_some());
        }
    }

    let expected_unimplemented: BTreeSet<String> = fixture["uniqueRequestTags"]
        .as_array()
        .ok_or("uniqueRequestTags missing")?
        .iter()
        .filter_map(Value::as_str)
        .filter(|tag| !handled.contains(*tag))
        .map(ToOwned::to_owned)
        .collect();
    let actual_unimplemented: BTreeSet<String> = log.list().into_iter().collect();
    assert_eq!(actual_unimplemented, expected_unimplemented);
    Ok(())
}

#[tokio::test]
async fn replays_recorded_startup_and_streams_live_prompt_sequence_updates() -> TestResult {
    let dir = temp_dir("live-replay");
    fs::create_dir_all(&dir)?;
    let web_dir = dir.join("web");
    fs::create_dir_all(&web_dir)?;
    fs::write(
        web_dir.join("index.html"),
        "<!doctype html><div id=root></div>",
    )?;

    let db_path = dir.join("statev2.sqlite");
    let seed = SeedDb::create(&db_path)?;
    seed.seed_sample_thread("thr-1", "proj-1", "Proof Thread")?;

    let (auth, env_id, token) = AuthStore::open_sqlite(
        Some(&db_path),
        dir.clone(),
        0,
        Some("env-proof".into()),
        Some("PAIRTOKEN123".into()),
    )?;
    assert_eq!(env_id, "env-proof");
    assert_eq!(token, "PAIRTOKEN123");

    let store = Store::open(&db_path)?;
    let migration = store.read_database_migration()?;
    let hints = store.read_provider_hints()?;
    drop(store);

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    auth.set_port(addr.port());
    let (_body, set_cookie) =
        auth.exchange_browser_session("PAIRTOKEN123", &axum::http::HeaderMap::new(), false)?;
    let cookie_pair = set_cookie
        .to_str()?
        .split(';')
        .next()
        .ok_or("missing cookie pair")?
        .to_string();

    let db_watch = DbWatcher::start(&db_path)?;
    let state = Arc::new(AppState {
        auth,
        settings: SettingsStore::load(dir.clone()),
        label: "Test".into(),
        db_path: Some(db_path.clone()),
        database_migration: migration,
        provider_hints: hints,
        poll_ms: 25,
        db_watch,
        unimplemented: UnimplementedLog::new(),
        terminals: Default::default(),
        chat: None,
        providers: None,
        usage: None,
    });
    let app = build_router(state.clone(), &web_dir);
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let ws_url = format!("ws://{addr}/ws?orchestrationProtocol=2&frameParts=1&ackWindow=4");
    let mut req = ws_url.into_client_request()?;
    req.headers_mut()
        .insert("Cookie", axum::http::HeaderValue::from_str(&cookie_pair)?);
    let (mut socket, _) = connect_async(req).await?;

    // Send config + shell + thread + unimplemented requests.
    for msg in [
        json!({
            "_tag": "Request", "id": 0, "tag": "orchestration.subscribeShell",
            "payload": { "requestCompletionMarker": true, "omitIdleSubagents": true },
            "headers": []
        }),
        json!({
            "_tag": "Request", "id": 1, "tag": "subscribeServerConfig",
            "payload": { "sparseSettings": true, "modelCapabilityProfiles": true, "keybindingsOverridesOnly": true },
            "headers": []
        }),
        json!({
            "_tag": "Request", "id": 2, "tag": "orchestration.subscribeThread",
            "payload": {
                "threadId": "thr-1",
                "requestCompletionMarker": true,
                "acceptBoundedSnapshot": true,
                "acceptCompactTurnItems": true,
                "acceptDedupedBodies": true,
                "acceptCompactIds": true,
                "acceptCompactItemBodies": true
            },
            "headers": []
        }),
        json!({
            "_tag": "Request", "id": 3, "tag": "peerLinks.names",
            "payload": {},
            "headers": []
        }),
    ] {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                msg.to_string().into(),
            ))
            .await?;
    }

    let mut received: HashMap<i64, Vec<Value>> = HashMap::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while received.len() < 4 && tokio::time::Instant::now() < deadline {
        let frame = tokio::time::timeout(Duration::from_secs(2), socket.next()).await?;
        let Some(Ok(tokio_tungstenite::tungstenite::Message::Text(text))) = frame else {
            break;
        };
        let parsed: Value = serde_json::from_str(&text)?;
        if let Some(id) = parsed.get("requestId").and_then(Value::as_i64) {
            received.entry(id).or_default().push(parsed);
        }
    }

    // Shell snapshot + synchronized marker.
    let shell_vals = received[&0][0]["values"].as_array().ok_or("shell values")?;
    assert_eq!(shell_vals[0]["kind"], "snapshot");
    assert_eq!(shell_vals[0]["snapshot"]["threads"][0]["id"], "thr-1");
    assert_eq!(shell_vals[1]["kind"], "synchronized");

    // Config compactSnapshot.
    assert_eq!(received[&1][0]["values"][0]["type"], "compactSnapshot");

    // Thread snapshot with idTable + turnItemsOmitLocalVisible + synchronized marker.
    let thread_vals = received[&2][0]["values"]
        .as_array()
        .ok_or("thread values")?;
    assert_eq!(thread_vals[0]["kind"], "snapshot");
    assert_eq!(thread_vals[0]["turnItemsOmitLocalVisible"], true);
    assert!(thread_vals[0]["ids"].is_array());
    assert_eq!(thread_vals[1]["kind"], "synchronized");

    // Unimplemented method returned proper typed error immediately.
    assert_eq!(received[&3][0]["_tag"], "Exit");
    assert_eq!(received[&3][0]["exit"]["_tag"], "Failure");
    assert_eq!(
        received[&3][0]["exit"]["cause"][0]["error"]["_tag"],
        "PeerLinkError"
    );

    // Append a live event whose prompt references an earlier anchor sequence.
    seed.append_subagent_prompt_ref_event("thr-1", 10, 1)?;
    let mut live_json: Option<Value> = None;
    let live_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while live_json.is_none() && tokio::time::Instant::now() < live_deadline {
        let live_frame = tokio::time::timeout(Duration::from_secs(2), socket.next()).await?;
        let Some(Ok(tokio_tungstenite::tungstenite::Message::Text(live_text))) = live_frame else {
            return Err("expected live event chunk".into());
        };
        let parsed: Value = serde_json::from_str(&live_text)?;
        if parsed["requestId"] == 0 {
            assert_eq!(parsed["values"][0]["kind"], "thread.updated");
        } else if parsed["requestId"] == 2 {
            live_json = Some(parsed);
        }
    }
    let live_json = live_json.ok_or("expected live thread event chunk")?;
    assert_eq!(live_json["_tag"], "Chunk");
    let live_item = &live_json["values"][0];
    assert_eq!(live_item["kind"], "event");
    assert_eq!(live_item["sequence"], 10);
    assert_eq!(
        live_item["event"]["payload"]["prompt"],
        "Resolved anchor prompt"
    );
    assert!(
        live_item["event"]["payload"]
            .get("promptSequence")
            .is_none()
    );

    // Interrupt stops the thread stream cleanly.
    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            json!({"_tag": "Interrupt", "requestId": 2})
                .to_string()
                .into(),
        ))
        .await?;
    let mut int_json: Option<Value> = None;
    let int_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while int_json.is_none() && tokio::time::Instant::now() < int_deadline {
        let interrupt_frame = tokio::time::timeout(Duration::from_secs(2), socket.next()).await?;
        let Some(Ok(tokio_tungstenite::tungstenite::Message::Text(int_text))) = interrupt_frame
        else {
            return Err("expected interrupt exit".into());
        };
        let parsed: Value = serde_json::from_str(&int_text)?;
        if parsed["_tag"] == "Exit" && parsed["requestId"] == 2 {
            int_json = Some(parsed);
        }
    }
    let int_json = int_json.ok_or("expected interrupt exit for request 2")?;
    assert_eq!(int_json["_tag"], "Exit");
    assert_eq!(int_json["exit"]["cause"][0]["_tag"], "Interrupt");

    server.abort();
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn scoped_session_enforces_generated_rpc_permissions() -> TestResult {
    let dir = std::env::temp_dir().join(format!(
        "ocean-scoped-ws-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    ));
    let web_dir = dir.join("web");
    fs::create_dir_all(&web_dir)?;
    fs::write(web_dir.join("index.html"), "<!doctype html>")?;
    let db_path = dir.join("statev2.sqlite");
    let _db = SeedDb::create(&db_path)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let (auth, _env, _tok) = AuthStore::open_sqlite(
        Some(&db_path),
        dir.clone(),
        addr.port(),
        Some("env-s".into()),
        None,
    )?;
    let (_tok, cookie) = auth.issue_scoped_session(&["orchestration:read"])?;
    let cookie_pair = cookie
        .to_str()?
        .split(';')
        .next()
        .ok_or("missing cookie pair")?
        .to_string();

    let state = Arc::new(AppState {
        auth,
        settings: SettingsStore::load(dir.clone()),
        label: "Scoped".into(),
        db_path: Some(db_path.clone()),
        database_migration: Some(178),
        provider_hints: Vec::new(),
        poll_ms: 50,
        db_watch: DbWatcher::disabled(),
        unimplemented: UnimplementedLog::new(),
        terminals: Default::default(),
        chat: None,
        providers: None,
        usage: None,
    });
    let app = build_router(state, &web_dir);
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let ws_url = format!("ws://{addr}/ws?orchestrationProtocol=2&ackWindow=4");
    let mut req = ws_url.into_client_request()?;
    req.headers_mut()
        .insert("Cookie", axum::http::HeaderValue::from_str(&cookie_pair)?);
    let (mut socket, _) = connect_async(req).await?;

    // Allowed: orchestration:read
    socket
        .send(Message::Text(
            json!({
                "_tag": "Request", "id": 1, "tag": "orchestration.getArchivedShellSnapshot",
                "payload": {}, "headers": []
            })
            .to_string()
            .into(),
        ))
        .await?;
    // Denied: orchestration:operate
    socket
        .send(Message::Text(
            json!({
                "_tag": "Request", "id": 2, "tag": "orchestration.dispatchCommand",
                "payload": { "type": "thread.pin", "commandId": "c", "threadId": "t" },
                "headers": []
            })
            .to_string()
            .into(),
        ))
        .await?;
    // Denied: settings:write (maps legacy requiredScope to orchestration:operate)
    socket
        .send(Message::Text(
            json!({
                "_tag": "Request", "id": 3, "tag": "server.updateSettings",
                "payload": { "patch": {} }, "headers": []
            })
            .to_string()
            .into(),
        ))
        .await?;

    let mut replies: std::collections::HashMap<i64, Value> = std::collections::HashMap::new();
    while replies.len() < 3 {
        let msg = tokio::time::timeout(Duration::from_secs(5), socket.next())
            .await?
            .ok_or("ws closed early")??;
        if let Message::Text(text) = msg {
            let parsed: Value = serde_json::from_str(&text)?;
            if let Some(id) = parsed["requestId"].as_i64() {
                replies.insert(id, parsed);
            }
        }
    }

    assert_eq!(replies[&1]["exit"]["_tag"], "Success");
    assert_eq!(
        replies[&2]["exit"]["cause"][0]["error"]["_tag"],
        "EnvironmentAuthorizationError"
    );
    assert_eq!(
        replies[&2]["exit"]["cause"][0]["error"]["requiredPermission"],
        "orchestration:operate"
    );
    assert_eq!(
        replies[&3]["exit"]["cause"][0]["error"]["requiredScope"],
        "orchestration:operate"
    );
    assert_eq!(
        replies[&3]["exit"]["cause"][0]["error"]["requiredPermission"],
        "settings:write"
    );

    server.abort();
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

/// A whole request: one with parts missing is refused before its scopes are
/// asked about, as Node's decoding does.
fn sign_out_message() -> Value {
    json!({
        "type": "message.dispatch", "commandId": "c", "threadId": "t", "messageId": "m",
        "text": "/logout", "attachments": [], "dispatchMode": { "type": "start_immediately" },
        "createdBy": "user", "creationSource": "web"
    })
}

fn make_test_dpop(
    key: &p256::ecdsa::SigningKey,
    method: &str,
    htu: &str,
    jti: &str,
    iat: i64,
    ath: Option<&str>,
) -> Result<String, Box<dyn Error + Send + Sync>> {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use p256::ecdsa::{Signature, signature::hazmat::PrehashSigner};
    use sha2::{Digest, Sha256};

    let point = key.verifying_key().to_sec1_point(false);
    let x = URL_SAFE_NO_PAD.encode(point.x().ok_or("missing x")?);
    let y = URL_SAFE_NO_PAD.encode(point.y().ok_or("missing y")?);
    let header = json!({
        "typ": "dpop+jwt",
        "alg": "ES256",
        "jwk": { "kty": "EC", "crv": "P-256", "x": x, "y": y }
    });
    let mut payload = json!({ "htm": method, "htu": htu, "jti": jti, "iat": iat });
    if let Some(a) = ath {
        payload["ath"] = json!(a);
    }
    let h = URL_SAFE_NO_PAD.encode(header.to_string().as_bytes());
    let p = URL_SAFE_NO_PAD.encode(payload.to_string().as_bytes());
    let digest = Sha256::digest(format!("{h}.{p}").as_bytes());
    let sig: Signature = key.sign_prehash(&digest)?;
    Ok(format!(
        "{h}.{p}.{}",
        URL_SAFE_NO_PAD.encode(sig.to_bytes())
    ))
}

#[tokio::test]
async fn auth_refusals_dpop_ws_ticket_dynamic_scopes_and_live_revocation() -> TestResult {
    use ocean_server::{dpop, wire_names};

    let dir = temp_dir("auth-full");
    fs::create_dir_all(&dir)?;
    let web_dir = dir.join("web");
    fs::create_dir_all(&web_dir)?;
    fs::write(web_dir.join("index.html"), "<!doctype html>")?;
    let db_path = dir.join("statev2.sqlite");
    let _db = SeedDb::create(&db_path)?;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let (auth, _env, pair_token) = AuthStore::open_sqlite(
        Some(&db_path),
        dir.clone(),
        addr.port(),
        Some("env-auth".into()),
        Some("PAIR-AUTH-1".into()),
    )?;
    let db_watch = DbWatcher::start(&db_path)?;
    let state = Arc::new(AppState {
        auth: auth.clone(),
        settings: SettingsStore::load(dir.clone()),
        label: "Auth".into(),
        db_path: Some(db_path.clone()),
        database_migration: Some(178),
        provider_hints: Vec::new(),
        poll_ms: 50,
        db_watch,
        unimplemented: UnimplementedLog::new(),
        terminals: Default::default(),
        chat: None,
        providers: None,
        usage: None,
    });
    let app = build_router(state, &web_dir);
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    // 1. Exchange pairing link for admin cookie.
    let (_b, admin_cookie) =
        auth.exchange_browser_session(&pair_token, &axum::http::HeaderMap::new(), false)?;
    let admin_pair = admin_cookie
        .to_str()?
        .split(';')
        .next()
        .ok_or("missing cookie")?
        .to_string();
    let mut admin_headers = axum::http::HeaderMap::new();
    admin_headers.insert("Cookie", axum::http::HeaderValue::from_str(&admin_pair)?);
    let admin_session = auth.authenticate_headers(&admin_headers, "GET", "/api/auth/session")?;

    // 2. Tampered signature, missing credential, wrong scheme all refused.
    assert!(
        auth.authenticate_headers(&axum::http::HeaderMap::new(), "GET", "/x")
            .is_err()
    );
    let mut bad_hdr = axum::http::HeaderMap::new();
    bad_hdr.insert(
        "Authorization",
        axum::http::HeaderValue::from_static("Bearer abc.invalid"),
    );
    assert!(auth.authenticate_headers(&bad_hdr, "GET", "/x").is_err());

    // 3. Connect-approval pending -> approve -> DPoP exchange -> DPoP WS ticket -> revoke device.
    let key = p256::ecdsa::SigningKey::from_slice(&[3u8; 32])?;
    let point = key.verifying_key().to_sec1_point(false);
    let jkt = dpop::compute_jwk_thumbprint(
        "EC",
        "P-256",
        &base64::Engine::encode(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD,
            point.x().ok_or("x")?,
        ),
        &base64::Engine::encode(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD,
            point.y().ok_or("y")?,
        ),
    );
    let now_s = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs() as i64;
    let ext_conn = Connection::open(&db_path)?;
    ext_conn.execute(
        "INSERT INTO auth_pairing_links
         (id, credential, method, scopes, subject, proof_key_thumbprint, requires_connect_approval, created_at, expires_at)
         VALUES ('pl-connect', 'CONNECT-CRED', 'one-time-token', ?1, 'cloud-connect', ?2, 1, '2026-01-01T00:00:00.000Z', '2099-01-01T00:00:00.000Z')",
        params![json!(["orchestration:read", "settings:write"]).to_string(), jkt],
    )?;
    let mut post_hdr = axum::http::HeaderMap::new();
    post_hdr.insert(
        "Host",
        axum::http::HeaderValue::from_str(&addr.to_string())?,
    );
    let token_url = format!("http://{addr}/oauth/token");
    let proof_pending = make_test_dpop(&key, "POST", &token_url, "jti-pend", now_s, None)?;
    post_hdr.insert("dpop", axum::http::HeaderValue::from_str(&proof_pending)?);
    assert!(matches!(
        auth.exchange_oauth_token(
            &ocean_server::auth::OAuthTokenExchangeInput {
                grant_type: wire_names::TOKEN_EXCHANGE_GRANT_TYPE,
                subject_token: "CONNECT-CRED",
                subject_token_type: wire_names::BOOTSTRAP_TOKEN_TYPE,
                requested_token_type: wire_names::ACCESS_TOKEN_TYPE,
                scope: None,
                client_label: Some("Laptop"),
                client_device_type: Some("desktop"),
                client_os: Some("Windows"),
                request_url: &token_url,
            },
            &post_hdr,
        ),
        Err(ocean_server::auth::AuthFailure::ConnectApprovalPending)
    ));
    assert!(auth.approve_connect_device(&admin_session, "pl-connect")?);

    let proof_ok = make_test_dpop(&key, "POST", &token_url, "jti-ok", now_s, None)?;
    post_hdr.insert("dpop", axum::http::HeaderValue::from_str(&proof_ok)?);
    let issued = auth.exchange_oauth_token(
        &ocean_server::auth::OAuthTokenExchangeInput {
            grant_type: wire_names::TOKEN_EXCHANGE_GRANT_TYPE,
            subject_token: "CONNECT-CRED",
            subject_token_type: wire_names::BOOTSTRAP_TOKEN_TYPE,
            requested_token_type: wire_names::ACCESS_TOKEN_TYPE,
            scope: None,
            client_label: Some("Laptop"),
            client_device_type: Some("desktop"),
            client_os: Some("Windows"),
            request_url: &token_url,
        },
        &post_hdr,
    )?;
    let access_tok = issued["access_token"].as_str().ok_or("access_token")?;

    // Authenticate DPoP token and mint DPoP-bound WS ticket.
    let auth_url = format!("http://{addr}/api/auth/websocket-ticket/rpc");
    let ath = dpop::compute_access_token_hash(access_tok);
    let proof_ws_mint = make_test_dpop(&key, "POST", &auth_url, "jti-wsmint", now_s, Some(&ath))?;
    let mut dpop_hdr = axum::http::HeaderMap::new();
    dpop_hdr.insert(
        "Host",
        axum::http::HeaderValue::from_str(&addr.to_string())?,
    );
    dpop_hdr.insert(
        "Authorization",
        axum::http::HeaderValue::from_str(&format!("DPoP {access_tok}"))?,
    );
    dpop_hdr.insert("dpop", axum::http::HeaderValue::from_str(&proof_ws_mint)?);
    let dpop_session =
        auth.authenticate_headers(&dpop_hdr, "POST", "/api/auth/websocket-ticket/rpc")?;

    // Wrong audience ticket refused.
    let media_ticket = auth.issue_ws_ticket(&dpop_session, Some("media"))?;
    let media_tok = media_ticket["ticket"].as_str().ok_or("ticket")?;
    assert!(
        auth.authenticate_ws_upgrade(&dpop_hdr, Some(media_tok), None, "/ws")
            .is_err()
    );

    // DPoP-bound RPC ticket requires DPoP proof bound to ticket hash, and is single-use.
    let rpc_ticket = auth.issue_ws_ticket(&dpop_session, Some("rpc"))?;
    let rpc_tok = rpc_ticket["ticket"].as_str().ok_or("rpc ticket")?;
    let ws_http_url = format!("http://{addr}/ws");
    assert!(
        auth.authenticate_ws_upgrade(&dpop_hdr, Some(rpc_tok), None, "/ws")
            .is_err()
    );
    let ticket_ath = dpop::compute_access_token_hash(rpc_tok);
    let proof_ws_open = make_test_dpop(
        &key,
        "GET",
        &ws_http_url,
        "jti-wsopen",
        now_s,
        Some(&ticket_ath),
    )?;
    let ws_url =
        format!("ws://{addr}/ws?orchestrationProtocol=2&wsTicket={rpc_tok}&dpop={proof_ws_open}");
    let (mut ws_sock, _) = connect_async(&ws_url).await?;
    // Replay of the exact same ticket fails.
    assert!(
        auth.authenticate_ws_upgrade(&dpop_hdr, Some(rpc_tok), Some(&proof_ws_open), "/ws")
            .is_err()
    );

    // Dynamic scope checks on live socket: project-favicon allowed, workspace-file denied,
    // defaultProjectScripts denied (missing orchestration:operate), /logout denied.
    for msg in [
        json!({ "_tag": "Request", "id": 10, "tag": "assets.createUrl", "payload": { "resource": { "_tag": "project-favicon" } }, "headers": [] }),
        json!({ "_tag": "Request", "id": 11, "tag": "assets.createUrl", "payload": { "resource": { "_tag": "workspace-file" } }, "headers": [] }),
        json!({ "_tag": "Request", "id": 12, "tag": "server.updateSettings", "payload": { "patch": { "defaultProjectScripts": [] } }, "headers": [] }),
        json!({ "_tag": "Request", "id": 13, "tag": "orchestration.dispatchCommand", "payload": sign_out_message(), "headers": [] }),
    ] {
        ws_sock.send(Message::Text(msg.to_string().into())).await?;
    }
    let mut dyn_replies: HashMap<i64, Value> = HashMap::new();
    while dyn_replies.len() < 4 {
        let frame = tokio::time::timeout(Duration::from_secs(3), ws_sock.next())
            .await?
            .ok_or("ws closed")??;
        if let Message::Text(text) = frame {
            let parsed: Value = serde_json::from_str(&text)?;
            if let Some(id) = parsed["requestId"].as_i64() {
                dyn_replies.insert(id, parsed);
            }
        }
    }
    // 10 passed auth (unimplemented typed error, NOT authorization error).
    assert_ne!(
        dyn_replies[&10]["exit"]["cause"][0]["error"]["_tag"],
        "EnvironmentAuthorizationError"
    );
    assert_eq!(
        dyn_replies[&11]["exit"]["cause"][0]["error"]["requiredPermission"],
        "filesystem:read"
    );
    assert_eq!(
        dyn_replies[&12]["exit"]["cause"][0]["error"]["requiredPermission"],
        "orchestration:operate"
    );
    assert_eq!(
        dyn_replies[&13]["exit"]["cause"][0]["error"]["requiredPermission"],
        "orchestration:operate"
    );

    let (_, operator_cookie) = auth.issue_scoped_session(&["orchestration:operate"])?;
    let mut operator_request =
        format!("ws://{addr}/ws?orchestrationProtocol=2").into_client_request()?;
    operator_request.headers_mut().insert(
        "Cookie",
        axum::http::HeaderValue::from_str(
            operator_cookie
                .to_str()?
                .split(';')
                .next()
                .ok_or("missing cookie")?,
        )?,
    );
    let (mut operator_socket, _) = connect_async(operator_request).await?;
    operator_socket.send(Message::Text(json!({"_tag":"Request", "id": 30, "tag":"orchestration.dispatchCommand", "payload": sign_out_message(), "headers":[]}).to_string().into())).await?;
    let message = tokio::time::timeout(Duration::from_secs(3), operator_socket.next())
        .await?
        .ok_or("operator socket closed")??;
    let Message::Text(text) = message else {
        return Err("expected authorization response".into());
    };
    let response: Value = serde_json::from_str(&text)?;
    assert_eq!(
        response["exit"]["cause"][0]["error"]["requiredPermission"],
        "providers:manage"
    );
    operator_socket.close(None).await?;

    // 4. Revoke connect device -> live WS socket closes immediately!
    assert!(auth.revoke_connect_device(&admin_session, &jkt)?);
    let close_msg = tokio::time::timeout(Duration::from_secs(2), ws_sock.next()).await?;
    assert!(matches!(close_msg, Some(Ok(Message::Close(_))) | None));
    assert!(!auth.is_session_active(&dpop_session.session_id));

    // 5. External SQLite revocation (e.g., by Node process) closes a live WS via DbWatcher!
    let (_tok2, ext_cookie) = auth.issue_scoped_session(&["orchestration:read"])?;
    let ext_pair = ext_cookie
        .to_str()?
        .split(';')
        .next()
        .ok_or("cookie")?
        .to_string();
    let mut ext_hdr = axum::http::HeaderMap::new();
    ext_hdr.insert("Cookie", axum::http::HeaderValue::from_str(&ext_pair)?);
    let ext_sess = auth.authenticate_headers(&ext_hdr, "GET", "/api/auth/session")?;
    let mut ext_req = format!("ws://{addr}/ws?orchestrationProtocol=2").into_client_request()?;
    ext_req
        .headers_mut()
        .insert("Cookie", axum::http::HeaderValue::from_str(&ext_pair)?);
    let (mut ext_sock, _) = connect_async(ext_req).await?;
    ext_conn.execute(
        "UPDATE auth_sessions SET revoked_at = '2026-01-01T00:00:01.000Z' WHERE session_id = ?1",
        params![ext_sess.session_id],
    )?;
    let ext_close = tokio::time::timeout(Duration::from_secs(3), ext_sock.next()).await?;
    assert!(matches!(ext_close, Some(Ok(Message::Close(_))) | None));

    // 6. Snapshot never leaks raw pairing tokens or session tokens.
    let snap = auth
        .auth_access_snapshot(&admin_session.session_id)?
        .to_string();
    assert!(!snap.contains("CONNECT-CRED"));
    assert!(!snap.contains(access_tok));
    assert!(!snap.contains(&pair_token));

    server.abort();
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn external_revocation_closes_socket_when_database_watch_is_disabled() -> TestResult {
    let dir = temp_dir("revocation-without-watch");
    fs::create_dir_all(&dir)?;
    let web_dir = dir.join("web");
    fs::create_dir_all(&web_dir)?;
    let db_path = dir.join("statev2.sqlite");
    let external = Connection::open(&db_path)?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let (auth, _, _) = AuthStore::open_sqlite(
        Some(&db_path),
        dir.clone(),
        addr.port(),
        Some("env-poll".into()),
        Some("PAIR-POLL".into()),
    )?;
    let (token, _) = auth.issue_scoped_session(&["orchestration:read"])?;
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        "Authorization",
        axum::http::HeaderValue::from_str(&format!("Bearer {token}"))?,
    );
    let session = auth.authenticate_headers(&headers, "GET", "/ws")?;
    let state = Arc::new(AppState {
        auth,
        settings: SettingsStore::load(dir.clone()),
        label: "Test".into(),
        db_path: Some(db_path),
        database_migration: None,
        provider_hints: Vec::new(),
        poll_ms: 25,
        db_watch: DbWatcher::disabled(),
        unimplemented: UnimplementedLog::new(),
        terminals: Default::default(),
        chat: None,
        providers: None,
        usage: None,
    });
    let app = build_router(state, &web_dir);
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let mut request = format!("ws://{addr}/ws?orchestrationProtocol=2").into_client_request()?;
    request.headers_mut().insert(
        "Authorization",
        axum::http::HeaderValue::from_str(&format!("Bearer {token}"))?,
    );
    let (mut socket, _) = connect_async(request).await?;
    socket
        .send(Message::Text(json!({"_tag":"Ping"}).to_string().into()))
        .await?;
    let pong = tokio::time::timeout(Duration::from_secs(2), socket.next())
        .await?
        .ok_or("socket closed")??;
    assert!(matches!(pong, Message::Text(_)));
    external.execute(
        "UPDATE auth_sessions SET revoked_at = '2026-01-01T00:00:01.000Z' WHERE session_id = ?1",
        params![session.session_id],
    )?;
    let close = tokio::time::timeout(Duration::from_secs(2), socket.next()).await?;
    assert!(matches!(close, Some(Ok(Message::Close(_))) | None));
    server.abort();
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn external_revocation_closes_socket_when_watcher_misses_change() -> TestResult {
    let dir = temp_dir("revocation-missed-watch");
    fs::create_dir_all(&dir)?;
    let web_dir = dir.join("web");
    fs::create_dir_all(&web_dir)?;
    let db_path = dir.join("statev2.sqlite");
    let external = Connection::open(&db_path)?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let (auth, _, _) = AuthStore::open_sqlite(
        Some(&db_path),
        dir.clone(),
        addr.port(),
        Some("env-poll".into()),
        Some("PAIR-POLL".into()),
    )?;
    let (token, _) = auth.issue_scoped_session(&["orchestration:read"])?;
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        "Authorization",
        axum::http::HeaderValue::from_str(&format!("Bearer {token}"))?,
    );
    let session = auth.authenticate_headers(&headers, "GET", "/ws")?;
    let state = Arc::new(AppState {
        auth,
        settings: SettingsStore::load(dir.clone()),
        label: "Test".into(),
        db_path: Some(db_path),
        database_migration: None,
        provider_hints: Vec::new(),
        poll_ms: 25,
        db_watch: DbWatcher::start(&dir.join("unrelated.sqlite"))?,
        unimplemented: UnimplementedLog::new(),
        terminals: Default::default(),
        chat: None,
        providers: None,
        usage: None,
    });
    let app = build_router(state, &web_dir);
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let mut request = format!("ws://{addr}/ws?orchestrationProtocol=2").into_client_request()?;
    request.headers_mut().insert(
        "Authorization",
        axum::http::HeaderValue::from_str(&format!("Bearer {token}"))?,
    );
    let (mut socket, _) = connect_async(request).await?;
    socket
        .send(Message::Text(json!({"_tag":"Ping"}).to_string().into()))
        .await?;
    let pong = tokio::time::timeout(Duration::from_secs(2), socket.next())
        .await?
        .ok_or("socket closed")??;
    assert!(matches!(pong, Message::Text(_)));
    external.execute(
        "UPDATE auth_sessions SET revoked_at = '2026-01-01T00:00:01.000Z' WHERE session_id = ?1",
        params![session.session_id],
    )?;
    let close = tokio::time::timeout(Duration::from_secs(2), socket.next()).await?;
    assert!(matches!(close, Some(Ok(Message::Close(_))) | None));
    server.abort();
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn settings_keybindings_sparse_full_live_auth_access_and_secret_redaction() -> TestResult {
    let dir = temp_dir("settings-live");
    fs::create_dir_all(&dir)?;
    let web_dir = dir.join("web");
    fs::create_dir_all(&web_dir)?;
    fs::write(web_dir.join("index.html"), "<!doctype html>")?;
    let db_path = dir.join("statev2.sqlite");
    let _db = SeedDb::create(&db_path)?;

    let secret_1 = "SUPER_SECRET_API_KEY_111";
    let secret_2 = "SUPER_SECRET_ENV_VAL_222";
    let secret_3 = "SUPER_SECRET_OTLP_PW_333";
    fs::write(
        dir.join("settings.json"),
        format!(
            r#"{{
              "defaultTheme": "ocean",
              "cloudSpeechCredentials": {{ "openai": "{secret_1}" }},
              "providerInstances": {{
                "claude": {{
                  "driver": "claudeAgent",
                  "config": {{ "apiKey": "{secret_1}" }},
                  "environment": [
                    {{ "name": "API_TOKEN", "value": "{secret_2}", "sensitive": true }},
                    {{ "name": "VISIBLE_ENV", "value": "public-ok", "sensitive": false }}
                  ]
                }}
              }},
              "observability": {{
                "otlpTracesUrl": "https://u:{secret_3}@otel.example.com/v1/traces?token={secret_3}"
              }}
            }}"#
        ),
    )?;
    fs::write(
        dir.join("keybindings.json"),
        r#"[{"key":"mod+k","command":"commandPalette.toggle"}]"#,
    )?;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let (auth, _env, pair_token) = AuthStore::open_sqlite(
        Some(&db_path),
        dir.clone(),
        addr.port(),
        Some("env-cfg".into()),
        Some("PAIR-CFG-1".into()),
    )?;
    let settings = SettingsStore::load(dir.clone());
    let state = Arc::new(AppState {
        auth: auth.clone(),
        settings,
        label: "Config".into(),
        db_path: Some(db_path),
        database_migration: Some(178),
        provider_hints: Vec::new(),
        poll_ms: 50,
        db_watch: DbWatcher::disabled(),
        unimplemented: UnimplementedLog::new(),
        terminals: Default::default(),
        chat: None,
        providers: None,
        usage: None,
    });
    let app = build_router(state, &web_dir);
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let (_b, admin_cookie) =
        auth.exchange_browser_session(&pair_token, &axum::http::HeaderMap::new(), false)?;
    let cookie_pair = admin_cookie
        .to_str()?
        .split(';')
        .next()
        .ok_or("cookie")?
        .to_string();
    let mut req = format!("ws://{addr}/ws?orchestrationProtocol=2").into_client_request()?;
    req.headers_mut()
        .insert("Cookie", axum::http::HeaderValue::from_str(&cookie_pair)?);
    let (mut ws, _) = connect_async(req).await?;

    // Send sparse (matching digest), full (mismatched digest), getSettings, getConfig, subscribeAuthAccess.
    for msg in [
        json!({ "_tag": "Request", "id": 1, "tag": "subscribeServerConfig", "payload": { "sparseSettings": true, "settingsDefaultsDigest": SETTINGS_DEFAULTS_DIGEST }, "headers": [] }),
        json!({ "_tag": "Request", "id": 2, "tag": "subscribeServerConfig", "payload": { "sparseSettings": true, "settingsDefaultsDigest": "wrong-digest" }, "headers": [] }),
        json!({ "_tag": "Request", "id": 3, "tag": "server.getSettings", "payload": {}, "headers": [] }),
        json!({ "_tag": "Request", "id": 4, "tag": "server.getConfig", "payload": {}, "headers": [] }),
        json!({ "_tag": "Request", "id": 5, "tag": "subscribeAuthAccess", "payload": {}, "headers": [] }),
    ] {
        ws.send(Message::Text(msg.to_string().into())).await?;
    }

    let mut initial: HashMap<i64, Value> = HashMap::new();
    while initial.len() < 5 {
        let frame = tokio::time::timeout(Duration::from_secs(3), ws.next())
            .await?
            .ok_or("ws closed")??;
        if let Message::Text(text) = frame {
            let parsed: Value = serde_json::from_str(&text)?;
            if let Some(id) = parsed["requestId"].as_i64() {
                initial.entry(id).or_insert(parsed);
            }
        }
    }

    assert_eq!(initial[&1]["values"][0]["type"], "compactSnapshot");
    assert_eq!(initial[&2]["values"][0]["type"], "snapshot");
    assert_eq!(initial[&3]["exit"]["value"]["defaultTheme"], "ocean");
    // Node lists its defaults first and the file's own rules after them.
    assert_eq!(
        initial[&4]["exit"]["value"]["keybindings"]
            .as_array()
            .and_then(|bindings| bindings.last())
            .map(|binding| binding["command"].clone()),
        Some(json!("commandPalette.toggle"))
    );
    assert_eq!(initial[&5]["values"][0]["type"], "snapshot");

    // Confirm no sentinel secret appears in ANY wire answer.
    let all_wire = serde_json::to_string(&initial)?;
    for secret in [secret_1, secret_2, secret_3, pair_token.as_str()] {
        assert!(!all_wire.contains(secret), "wire leaked secret: {secret}");
    }
    assert!(all_wire.contains("public-ok"));

    // Live settings.json edit pushes settingsUpdated over subscribeServerConfig.
    fs::write(dir.join("settings.json"), r#"{"defaultTheme":"nord"}"#)?;
    let mut got_settings_update = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while !got_settings_update && tokio::time::Instant::now() < deadline {
        if let Ok(Some(Ok(Message::Text(text)))) =
            tokio::time::timeout(Duration::from_secs(2), ws.next()).await
        {
            let parsed: Value = serde_json::from_str(&text)?;
            if parsed["requestId"] == 1
                && parsed["values"][0]["type"] == "settingsUpdated"
                && parsed["values"][0]["payload"]["settings"]["defaultTheme"] == "nord"
            {
                got_settings_update = true;
            }
        }
    }
    assert!(got_settings_update, "expected live settingsUpdated event");

    ws.send(Message::Text(
        json!({"_tag": "Ack", "requestId": 5}).to_string().into(),
    ))
    .await?;

    // Minting a pairing link pushes live pairingLinkUpserted on subscribeAuthAccess without credential.
    let mut hdr = axum::http::HeaderMap::new();
    hdr.insert("Cookie", axum::http::HeaderValue::from_str(&cookie_pair)?);
    let admin = auth.authenticate_headers(&hdr, "GET", "/api/auth/session")?;
    let link = auth.issue_pairing_credential(
        &admin,
        Some(&["orchestration:read".into()]),
        Some("desk"),
        Some(300),
        None,
    )?;
    let secret_cred = link["credential"].as_str().ok_or("cred")?;
    let mut got_link_event = false;
    let deadline2 = tokio::time::Instant::now() + Duration::from_secs(3);
    while !got_link_event && tokio::time::Instant::now() < deadline2 {
        if let Ok(Some(Ok(Message::Text(text)))) =
            tokio::time::timeout(Duration::from_secs(2), ws.next()).await
        {
            assert!(
                !text.contains(secret_cred),
                "subscribeAuthAccess leaked credential"
            );
            let parsed: Value = serde_json::from_str(&text)?;
            if parsed["requestId"] == 5 && parsed["values"][0]["type"] == "pairingLinkUpserted" {
                got_link_event = true;
            }
        }
    }
    assert!(got_link_event, "expected live pairingLinkUpserted event");

    // Session lacking access:read is denied subscribeAuthAccess.
    let (_ro_tok, ro_cookie) = auth.issue_scoped_session(&["orchestration:read"])?;
    let ro_pair = ro_cookie.to_str()?.split(';').next().ok_or("ro cookie")?;
    let mut ro_req = format!("ws://{addr}/ws?orchestrationProtocol=2").into_client_request()?;
    ro_req
        .headers_mut()
        .insert("Cookie", axum::http::HeaderValue::from_str(ro_pair)?);
    let (mut ro_ws, _) = connect_async(ro_req).await?;
    ro_ws
        .send(Message::Text(
            json!({ "_tag": "Request", "id": 9, "tag": "subscribeAuthAccess", "payload": {}, "headers": [] })
                .to_string()
                .into(),
        ))
        .await?;
    let ro_reply = tokio::time::timeout(Duration::from_secs(3), ro_ws.next())
        .await?
        .ok_or("ro closed")??;
    let ro_json: Value = serde_json::from_str(ro_reply.to_text()?)?;
    assert_eq!(
        ro_json["exit"]["cause"][0]["error"]["requiredPermission"],
        "access:read"
    );

    server.abort();
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
#[ignore = "requires OCEAN_PROOF_DB pointing to a copied Node SQLite database; never skips silently"]
fn compares_snapshots_and_prompt_refs_against_node_database() -> TestResult {
    let db_env = std::env::var("OCEAN_PROOF_DB").map_err(|_| {
        "NOT COMPARED: set OCEAN_PROOF_DB=<path-to-copied-statev2.sqlite> to compare against Node"
    })?;
    let db_path = Path::new(&db_env);
    if !db_path.exists() {
        return Err(format!(
            "NOT COMPARED: database file does not exist: {}",
            db_path.display()
        )
        .into());
    }
    let fixture: Value = serde_json::from_str(FIXTURE)?;
    let store = Store::open(db_path)?;

    let shell = store.read_shell_snapshot(true)?;
    let node_shell_threads =
        fixture["nodeResponses"]["shellChunks"][0]["values"][0]["snapshot"]["threads"]
            .as_array()
            .ok_or("node shell threads")?;
    let rust_shell_threads = shell["threads"].as_array().ok_or("rust shell threads")?;
    assert_eq!(rust_shell_threads.len(), node_shell_threads.len());

    let node_titles: BTreeSet<&str> = node_shell_threads
        .iter()
        .filter_map(|t| t["title"].as_str())
        .collect();
    let rust_titles: BTreeSet<&str> = rust_shell_threads
        .iter()
        .filter_map(|t| t["title"].as_str())
        .collect();
    assert_eq!(rust_titles, node_titles);

    let options = ThreadStreamOptions {
        accept_bounded_snapshot: true,
        accept_compact_turn_items: true,
        accept_deduped_bodies: true,
        accept_compact_ids: true,
        accept_compact_item_bodies: true,
    };

    for (thread_key, node_key) in [
        ("showcase", "showcaseThreadChunks"),
        ("subagents", "subagentsThreadChunks"),
    ] {
        let thread_id = fixture["threads"][thread_key]
            .as_str()
            .ok_or("thread id missing")?;
        let (seq, projection) = store
            .read_thread_snapshot(thread_id)?
            .ok_or("thread snapshot missing")?;
        let mut rust_item = build_thread_snapshot_stream_item(seq, projection, &options);
        let mut node_item = fixture["nodeResponses"][node_key][0]["values"][0].clone();

        if let Some(ids) = rust_item["ids"].as_array().cloned() {
            expand_ids(&mut rust_item["projection"], &ids);
        }
        if let Some(ids) = node_item["ids"].as_array().cloned() {
            expand_ids(&mut node_item["projection"], &ids);
        }

        let rust_proj = &rust_item["projection"];
        let node_proj = &node_item["projection"];
        assert_eq!(rust_proj["thread"]["title"], node_proj["thread"]["title"]);
        assert_eq!(
            rust_proj["runs"].as_array().map(Vec::len),
            node_proj["runs"].as_array().map(Vec::len)
        );
        assert_eq!(
            rust_proj["messages"].as_array().map(Vec::len),
            node_proj["messages"].as_array().map(Vec::len)
        );
        assert_eq!(
            rust_proj["subagents"].as_array().map(Vec::len),
            node_proj["subagents"].as_array().map(Vec::len)
        );
        assert_eq!(
            rust_proj["visibleTurnItems"].as_array().map(Vec::len),
            node_proj["visibleTurnItems"].as_array().map(Vec::len)
        );
        assert_eq!(rust_proj["turnItems"], json!([]));
        assert_eq!(rust_item["turnItemsOmitLocalVisible"], true);
    }

    // Verify every promptSequence reference on the subagents thread resolves cleanly.
    let sub_id = fixture["threads"]["subagents"]
        .as_str()
        .ok_or("subagents id missing")?;
    let events = store.read_thread_events(sub_id, 0, 500)?;
    assert!(!events.is_empty());
    for row in events {
        let parsed: Value = serde_json::from_str(&row.payload_json)?;
        assert!(
            parsed.get("promptSequence").is_none(),
            "unresolved promptSequence in event {}",
            row.sequence
        );
    }
    Ok(())
}

#[tokio::test]
async fn read_queries_shell_metadata_history_paging_and_path_escape_refusals() -> TestResult {
    let dir = temp_dir("read-parity");
    let workspace = dir.join("Workspace");
    let outside = dir.join("Outside");
    let web_dir = dir.join("web");
    fs::create_dir_all(&workspace)?;
    fs::create_dir_all(&outside)?;
    fs::create_dir_all(&web_dir)?;
    fs::write(web_dir.join("index.html"), "<!doctype html>")?;
    fs::write(workspace.join("hello.txt"), "workspace-content-ok")?;
    fs::write(outside.join("secret.txt"), "outside-secret")?;
    fs::write(workspace.join("hello.png"), "workspace-content-ok")?;
    fs::write(outside.join("shot.png"), "outside-picture")?;

    let db_path = dir.join("statev2.sqlite");
    let seed = SeedDb::create(&db_path)?;
    seed.seed_sample_thread("thr-rich", "proj-1", "Rich Thread")?;

    let now = "2026-01-01T00:00:00.000Z";
    // Add failed run + error item + interrupt request + pending runtime request + proposed plan + goal + pending bg task.
    let run_json = json!({
        "id": "run-fail", "threadId": "thr-rich", "ordinal": 1,
        "providerInstanceId": "devReplay", "modelSelection": { "instanceId": "devReplay", "model": "m" },
        "status": "failed", "requestedAt": now, "startedAt": now, "completedAt": now,
        "backgroundWake": true, "quiet": true
    })
    .to_string();
    seed.conn.execute(
        "INSERT INTO orchestration_v2_projection_runs (run_id, thread_id, ordinal, provider, status, requested_at, completed_at, payload_json)
         VALUES ('run-fail', 'thr-rich', 1, 'acpRegistry', 'failed', ?1, ?1, ?2)",
        params![now, run_json],
    )?;
    seed.conn.execute(
        "INSERT INTO orchestration_v2_projection_turn_items (turn_item_id, thread_id, run_id, type, status, ordinal, payload_json)
         VALUES ('ti-err', 'thr-rich', 'run-fail', 'error', 'failed', 2, ?1)",
        params![json!({
            "id": "ti-err", "threadId": "thr-rich", "runId": "run-fail", "ordinal": 2,
            "type": "error", "status": "failed",
            "failure": { "message": "Rate limited", "errorClass": "usage_limit", "code": "429", "resetAt": "2026-01-01T01:00:00.000Z" }
        }).to_string()],
    )?;
    seed.conn.execute(
        "INSERT INTO orchestration_v2_projection_turn_items (turn_item_id, thread_id, run_id, type, status, ordinal, payload_json)
         VALUES ('ti-stop', 'thr-rich', 'run-fail', 'run_interrupt_request', 'completed', 3, ?1)",
        params![json!({
            "id": "ti-stop", "threadId": "thr-rich", "runId": "run-fail", "ordinal": 3,
            "type": "run_interrupt_request", "status": "completed"
        }).to_string()],
    )?;
    seed.conn.execute(
        "INSERT INTO orchestration_v2_projection_runtime_requests (runtime_request_id, thread_id, payload_json)
         VALUES ('rr-1', 'thr-rich', ?1)",
        params![json!({ "id": "rr-1", "kind": "permission", "status": "pending", "createdAt": now }).to_string()],
    )?;
    seed.conn.execute(
        "INSERT INTO orchestration_v2_projection_plans (plan_id, thread_id, payload_json)
         VALUES ('plan-1', 'thr-rich', ?1)",
        params![json!({ "id": "plan-1", "kind": "proposed_plan", "status": "active" }).to_string()],
    )?;
    seed.conn.execute(
        "UPDATE orchestration_v2_projection_threads SET active_provider_thread_id = 'pt-1',
         payload_json = json_set(payload_json, '$.activeProviderThreadId', 'pt-1') WHERE thread_id = 'thr-rich'",
        [],
    )?;
    seed.conn.execute(
        "INSERT INTO orchestration_v2_projection_provider_threads (provider_thread_id, thread_id, first_run_ordinal, updated_at, payload_json)
         VALUES ('pt-1', 'thr-rich', 1, ?1, ?2)",
        params![now, json!({
            "id": "pt-1", "appThreadId": "thr-rich", "providerInstanceId": "devReplay",
            "goal": { "text": "Finish parity" },
            "pendingBackgroundTasks": [{ "taskId": "bg-1", "kind": "command" }]
        }).to_string()],
    )?;

    // Add a settled older thread for getOlderSettledThreads.
    let settled_json = json!({
        "createdBy": "user", "creationSource": "web", "id": "thr-settled", "projectId": "proj-1",
        "title": "Old Settled", "providerInstanceId": "devReplay",
        "modelSelection": { "instanceId": "devReplay", "model": "showcase" },
        "runtimeMode": "full-access", "interactionMode": "default",
        "branch": null, "worktreePath": null, "pullRequests": [],
        "lineage": { "parentThreadId": null, "relationshipToParent": null, "rootThreadId": "thr-settled" },
        "forkedFrom": null, "activeProviderThreadId": null,
        "createdAt": now, "updatedAt": now, "archivedAt": null,
        "settledOverride": "settled", "settledAt": "2025-12-01T00:00:00.000Z", "deletedAt": null
    })
    .to_string();
    seed.conn.execute(
        "INSERT INTO orchestration_v2_projection_threads (thread_id, project_id, title, default_provider, runtime_mode, interaction_mode, created_at, updated_at, payload_json, provider_instance_id)
         VALUES ('thr-settled', 'proj-1', 'Old Settled', 'acpRegistry', 'full-access', 'default', ?1, ?1, ?2, 'devReplay')",
        params![now, settled_json],
    )?;

    // Add a 520-item thread to verify bounded snapshot paging + HTTP history endpoint.
    let big_json = json!({
        "createdBy": "user", "creationSource": "web", "id": "thr-big", "projectId": "proj-1",
        "title": "Big Paged", "providerInstanceId": "devReplay",
        "modelSelection": { "instanceId": "devReplay", "model": "showcase" },
        "runtimeMode": "full-access", "interactionMode": "default",
        "branch": null, "worktreePath": null, "pullRequests": [],
        "lineage": { "parentThreadId": null, "relationshipToParent": null, "rootThreadId": "thr-big" },
        "forkedFrom": null, "activeProviderThreadId": null,
        "createdAt": now, "updatedAt": now, "archivedAt": null,
        "settledOverride": null, "settledAt": null, "deletedAt": null
    })
    .to_string();
    seed.conn.execute(
        "INSERT INTO orchestration_v2_projection_threads (thread_id, project_id, title, default_provider, runtime_mode, interaction_mode, created_at, updated_at, payload_json, provider_instance_id)
         VALUES ('thr-big', 'proj-1', 'Big Paged', 'acpRegistry', 'full-access', 'default', ?1, ?1, ?2, 'devReplay')",
        params![now, big_json],
    )?;
    for idx in 1..=520i64 {
        seed.conn.execute(
            "INSERT INTO orchestration_v2_projection_turn_items (turn_item_id, thread_id, ordinal, payload_json)
             VALUES (?1, 'thr-big', ?2, ?3)",
            params![
                format!("big-ti-{idx}"),
                idx,
                json!({
                    "id": format!("big-ti-{idx}"), "threadId": "thr-big", "ordinal": idx,
                    "type": "assistant_message", "status": "completed",
                    "text": format!("needle-{idx} item content")
                })
                .to_string()
            ],
        )?;
    }

    // Asset links take their folder from the thread, as the contract says.
    seed.conn.execute(
        "INSERT INTO projection_projects (project_id, title, workspace_root, scripts_json, created_at, updated_at)
         VALUES ('proj-files', 'Files', ?1, '[]', ?2, ?2)",
        params![workspace.to_string_lossy(), now],
    )?;
    seed.conn.execute(
        "INSERT INTO orchestration_v2_projection_threads (thread_id, project_id, title, default_provider, runtime_mode, interaction_mode, created_at, updated_at, payload_json, provider_instance_id)
         VALUES ('thr-files', 'proj-files', 'Files', 'acpRegistry', 'full-access', 'default', ?1, ?1, ?2, 'devReplay')",
        params![now, json!({"id": "thr-files", "projectId": "proj-files", "worktreePath": null}).to_string()],
    )?;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let (auth, _env, pair_token) = AuthStore::open_sqlite(
        Some(&db_path),
        dir.clone(),
        addr.port(),
        Some("env-read".into()),
        Some("PAIR-READ-1".into()),
    )?;
    let state = Arc::new(AppState {
        auth: auth.clone(),
        settings: SettingsStore::load(dir.clone()),
        label: "Read".into(),
        db_path: Some(db_path.clone()),
        database_migration: Some(178),
        provider_hints: Vec::new(),
        poll_ms: 50,
        db_watch: DbWatcher::disabled(),
        unimplemented: UnimplementedLog::new(),
        terminals: Default::default(),
        chat: None,
        providers: None,
        usage: None,
    });
    let app = build_router(state, &web_dir);
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let (_b, admin_cookie) =
        auth.exchange_browser_session(&pair_token, &axum::http::HeaderMap::new(), false)?;
    let cookie_pair = admin_cookie
        .to_str()?
        .split(';')
        .next()
        .ok_or("cookie")?
        .to_string();
    let mut req = format!("ws://{addr}/ws?orchestrationProtocol=2").into_client_request()?;
    req.headers_mut()
        .insert("Cookie", axum::http::HeaderValue::from_str(&cookie_pair)?);
    let (mut ws, _) = connect_async(req).await?;

    let ws_str = workspace.to_string_lossy().into_owned();
    let abs_outside = outside.join("secret.txt").to_string_lossy().into_owned();
    let picture_outside = outside.join("shot.png").to_string_lossy().into_owned();
    let internal = dir.join("secrets").join("asset-access-signing-key.bin");
    let mut msgs = vec![
        json!({ "_tag": "Request", "id": 1, "tag": "orchestration.subscribeShell", "payload": { "requestCompletionMarker": true }, "headers": [] }),
        json!({ "_tag": "Request", "id": 2, "tag": "orchestration.getThreadProjection", "payload": { "threadId": "thr-rich", "fields": ["runs"] }, "headers": [] }),
        json!({ "_tag": "Request", "id": 3, "tag": "orchestration.getTurnItem", "payload": { "threadId": "thr-rich", "itemId": "ti-err" }, "headers": [] }),
        json!({ "_tag": "Request", "id": 4, "tag": "orchestration.getOlderSettledThreads", "payload": { "before": { "settledAt": "2026-01-01T00:00:00.000Z" }, "limit": 0 }, "headers": [] }),
        json!({ "_tag": "Request", "id": 5, "tag": "orchestration.getOlderSettledThreads", "payload": { "before": { "settledAt": "2026-01-01T00:00:00.000Z" }, "limit": 10 }, "headers": [] }),
        json!({ "_tag": "Request", "id": 6, "tag": "orchestration.searchThreads", "payload": { "query": "Hello", "limit": 10 }, "headers": [] }),
        json!({ "_tag": "Request", "id": 7, "tag": "orchestration.searchThread", "payload": { "threadId": "thr-big", "query": "needle-250" }, "headers": [] }),
        json!({ "_tag": "Request", "id": 8, "tag": "orchestration.subscribeThread", "payload": { "threadId": "thr-big", "requestCompletionMarker": true, "acceptBoundedSnapshot": true, "acceptCompactTurnItems": true }, "headers": [] }),
        json!({ "_tag": "Request", "id": 9, "tag": "projects.readFile", "payload": { "cwd": ws_str, "relativePath": "hello.txt" }, "headers": [] }),
        json!({ "_tag": "Request", "id": 10, "tag": "assets.createUrl", "payload": { "resource": { "_tag": "workspace-file", "threadId": "thr-files", "path": "hello.png" } }, "headers": [] }),
        json!({ "_tag": "Request", "id": 11, "tag": "projects.readFile", "payload": { "cwd": ws_str, "relativePath": "../Outside/secret.txt" }, "headers": [] }),
        json!({ "_tag": "Request", "id": 12, "tag": "projects.readFile", "payload": { "cwd": ws_str, "relativePath": abs_outside }, "headers": [] }),
        json!({ "_tag": "Request", "id": 13, "tag": "projects.readFile", "payload": { "cwd": ws_str, "relativePath": r"\\attacker\share\x.txt" }, "headers": [] }),
        json!({ "_tag": "Request", "id": 14, "tag": "projects.readFile", "payload": { "cwd": ws_str, "relativePath": r"\\.\pipe\foo" }, "headers": [] }),
        json!({ "_tag": "Request", "id": 15, "tag": "projects.readFile", "payload": { "cwd": ws_str, "relativePath": "hello.txt:Zone.Identifier" }, "headers": [] }),
        json!({ "_tag": "Request", "id": 16, "tag": "assets.createUrl", "payload": { "resource": { "_tag": "workspace-file", "threadId": "thr-files", "path": "../Outside/shot.png" } }, "headers": [] }),
        json!({ "_tag": "Request", "id": 17, "tag": "assets.createUrl", "payload": { "resource": { "_tag": "media-file", "threadId": "thr-files", "path": picture_outside } }, "headers": [] }),
        json!({ "_tag": "Request", "id": 18, "tag": "assets.createUrl", "payload": { "resource": { "_tag": "workspace-file", "threadId": "thr-files", "path": "hello.png:hidden" } }, "headers": [] }),
        json!({ "_tag": "Request", "id": 19, "tag": "assets.createUrl", "payload": { "resource": { "_tag": "workspace-file", "threadId": "thr-files", "path": r"\\?\C:\Windows\win.ini" } }, "headers": [] }),
        // A file of the server itself is refused even as a download.
        json!({ "_tag": "Request", "id": 23, "tag": "assets.createUrl", "payload": { "resource": { "_tag": "media-file", "threadId": "thr-files", "path": internal, "disposition": "attachment" } }, "headers": [] }),
        json!({ "_tag": "Request", "id": 20, "tag": "orchestration.searchThreadStream", "payload": { "threadId": "thr-big", "query": "needle-100" }, "headers": [] }),
    ];

    // Add NTFS junction escape test on Windows.
    #[cfg(windows)]
    {
        let junction = workspace.join("junc_escape");
        let status = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &junction.to_string_lossy(),
                &outside.to_string_lossy(),
            ])
            .output()?;
        if status.status.success() {
            msgs.push(json!({ "_tag": "Request", "id": 21, "tag": "projects.readFile", "payload": { "cwd": ws_str, "relativePath": "junc_escape/secret.txt" }, "headers": [] }));
            msgs.push(json!({ "_tag": "Request", "id": 22, "tag": "assets.createUrl", "payload": { "resource": { "_tag": "workspace-file", "threadId": "thr-files", "path": r"JUNC_ESCAPE\SHOT.PNG" } }, "headers": [] }));
        }
    }

    let expected_count = msgs.len();
    for msg in msgs {
        ws.send(Message::Text(msg.to_string().into())).await?;
    }

    let mut replies: HashMap<i64, Value> = HashMap::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    while replies.len() < expected_count && tokio::time::Instant::now() < deadline {
        if let Ok(Some(Ok(Message::Text(text)))) =
            tokio::time::timeout(Duration::from_secs(2), ws.next()).await
        {
            let parsed: Value = serde_json::from_str(&text)?;
            if let Some(id) = parsed["requestId"].as_i64() {
                replies.entry(id).or_insert(parsed);
            }
        }
    }
    assert_eq!(replies.len(), expected_count, "missing replies");

    // Rich shell fields.
    let rich_shell = replies[&1]["values"][0]["snapshot"]["threads"]
        .as_array()
        .ok_or("threads")?
        .iter()
        .find(|t| t["id"] == "thr-rich")
        .ok_or("thr-rich missing")?;
    assert_eq!(rich_shell["lastError"], "Rate limited");
    assert_eq!(rich_shell["lastErrorClass"], "usage_limit");
    assert_eq!(rich_shell["lastErrorCode"], "429");
    assert_eq!(rich_shell["usageLimitResetAt"], "2026-01-01T01:00:00.000Z");
    assert_eq!(rich_shell["latestRunStopRequested"], true);
    assert_eq!(rich_shell["latestRunBackgroundWake"], true);
    assert_eq!(rich_shell["latestRunQuiet"], true);
    assert_eq!(rich_shell["pendingRuntimeRequest"]["id"], "rr-1");
    assert_eq!(rich_shell["hasActionableProposedPlan"], true);
    assert_eq!(rich_shell["goal"]["text"], "Finish parity");
    assert_eq!(rich_shell["pendingBackgroundTasks"][0]["taskId"], "bg-1");

    // getThreadProjection slicing, getTurnItem, older settled, searches.
    assert_eq!(
        replies[&2]["exit"]["value"]["runs"]
            .as_array()
            .map(Vec::len),
        Some(1)
    );
    assert_eq!(replies[&2]["exit"]["value"]["messages"], json!([]));
    assert_eq!(replies[&3]["exit"]["value"]["item"]["id"], "ti-err");
    assert_eq!(replies[&4]["exit"]["value"]["counts"][0]["count"], 1);
    assert_eq!(
        replies[&5]["exit"]["value"]["threads"][0]["id"],
        "thr-settled"
    );
    assert_eq!(
        replies[&6]["exit"]["value"]["matches"][0]["threadId"],
        "thr-rich"
    );
    assert_eq!(
        replies[&7]["exit"]["value"]["match"]["entryId"],
        "big-ti-250"
    );
    assert_eq!(replies[&20]["values"][0]["match"]["entryId"], "big-ti-100");

    // Bounded history snapshot + HTTP history page fetch.
    let big_snap = &replies[&8]["values"][0];
    assert_eq!(big_snap["hasMoreHistory"], true);
    let cursor = big_snap["historyCursor"].as_str().ok_or("historyCursor")?;
    assert_eq!(
        big_snap["projection"]["visibleTurnItems"]
            .as_array()
            .map(Vec::len),
        Some(75)
    );

    let hist_req = format!(
        "GET /api/orchestration/threads/thr-big/history?limit=10&cursor={} HTTP/1.1\r\nHost: {addr}\r\nCookie: {cookie_pair}\r\nConnection: close\r\n\r\n",
        url_encode_minimal(cursor)
    );
    let hist_resp = raw_http_get(addr, &hist_req).await?;
    assert!(hist_resp.starts_with("HTTP/1.1 200"));
    assert!(hist_resp.contains("\"hasMoreHistory\":true"));

    // Valid projects.readFile + signed asset URL fetch.
    assert_eq!(
        replies[&9]["exit"]["value"]["contents"],
        "workspace-content-ok"
    );
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    {
        let asset_url = replies[&10]["exit"]["value"]["relativeUrl"]
            .as_str()
            .ok_or("relativeUrl")?;
        let asset_resp = raw_http_get(
            addr,
            &format!("GET {asset_url} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"),
        )
        .await?;
        assert!(asset_resp.starts_with("HTTP/1.1 200"));
        assert!(asset_resp.contains("workspace-content-ok"));
        assert!(
            asset_resp
                .to_ascii_lowercase()
                .contains("x-content-type-options: nosniff")
        );
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    assert_eq!(replies[&10]["exit"]["_tag"], "Failure");

    // All path escapes MUST fail with typed error.
    for id in [11, 13, 14, 15, 16, 18, 19, 23] {
        assert_eq!(
            replies[&id]["exit"]["_tag"], "Failure",
            "expected escape refusal for request {id}: {:?}",
            replies[&id]
        );
    }
    // Node reads a file named by its absolute path (compare-files).
    assert_eq!(replies[&12]["exit"]["value"]["contents"], "outside-secret");
    // Node gives a picture outside the project, also behind a link, a link to
    // that one file.
    assert_eq!(replies[&17]["exit"]["_tag"], "Success", "{}", replies[&17]);
    if let Some(rep) = replies.get(&21) {
        assert_eq!(
            rep["exit"]["value"]["readOnly"], true,
            "a file reached through a link out of the project is read only: {rep}"
        );
    }
    if let Some(rep) = replies.get(&22) {
        assert_eq!(rep["exit"]["_tag"], "Success", "{rep}");
    }

    #[cfg(windows)]
    {
        let _ = fs::remove_dir(workspace.join("junc_escape"));
    }
    server.abort();
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

fn url_encode_minimal(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

async fn raw_http_get(
    addr: std::net::SocketAddr,
    req: &str,
) -> Result<String, Box<dyn Error + Send + Sync>> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(addr).await?;
    stream.write_all(req.as_bytes()).await?;
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// A real server with a real socket whose small receive buffer lets the test
/// leave the server's writes pending.
struct Served {
    dir: PathBuf,
    seed: SeedDb,
    state: Arc<AppState>,
    address: std::net::SocketAddr,
    server: tokio::task::JoinHandle<()>,
}

type Socket = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

impl Served {
    async fn start(name: &str) -> Result<Self, Box<dyn Error + Send + Sync>> {
        let dir = temp_dir(name);
        let web = dir.join("web");
        fs::create_dir_all(&web)?;
        fs::write(web.join("index.html"), "<!doctype html>")?;
        let db_path = dir.join("statev2.sqlite");
        let seed = SeedDb::create(&db_path)?;
        seed.seed_sample_thread("thr-1", "proj-1", "Socket Thread")?;
        // The auth database is separate, as it is in the server.
        let auth_path = dir.join("auth.sqlite");
        fs::File::create(&auth_path)?;
        let (auth, _, _) = AuthStore::open_sqlite(
            Some(&auth_path),
            dir.clone(),
            0,
            Some("env-socket".into()),
            None,
        )?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        auth.set_port(address.port());
        let state = Arc::new(AppState {
            auth,
            settings: SettingsStore::load(dir.clone()),
            label: "Socket".into(),
            db_path: Some(db_path.clone()),
            database_migration: Some(178),
            provider_hints: Vec::new(),
            poll_ms: 50,
            db_watch: DbWatcher::start(&db_path)?,
            unimplemented: UnimplementedLog::new(),
            terminals: Default::default(),
            chat: None,
            providers: None,
            usage: None,
        });
        let app = build_router(state.clone(), &web);
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Ok(Self {
            dir,
            seed,
            state,
            address,
            server,
        })
    }

    fn cookie(&self, scopes: &[&str]) -> Result<String, Box<dyn Error + Send + Sync>> {
        let (_, cookie) = self.state.auth.issue_scoped_session(scopes)?;
        Ok(cookie
            .to_str()?
            .split(';')
            .next()
            .ok_or("missing cookie pair")?
            .to_string())
    }

    async fn connect_with(&self, scopes: &[&str]) -> Result<Socket, Box<dyn Error + Send + Sync>> {
        let socket = tokio::net::TcpStream::connect(self.address).await?;
        let mut request =
            format!("ws://{}/ws?orchestrationProtocol=2", self.address).into_client_request()?;
        request.headers_mut().insert(
            "Cookie",
            axum::http::HeaderValue::from_str(&self.cookie(scopes)?)?,
        );
        let (socket, _) = tokio_tungstenite::client_async(request, socket).await?;
        Ok(socket)
    }

    async fn connect(&self, query: &str) -> Result<Socket, Box<dyn Error + Send + Sync>> {
        let socket = tokio::net::TcpSocket::new_v4()?;
        socket.set_recv_buffer_size(8 * 1024)?;
        let stream = socket.connect(self.address).await?;
        let mut request = format!("ws://{}/ws?orchestrationProtocol=2{query}", self.address)
            .into_client_request()?;
        request.headers_mut().insert(
            "Cookie",
            axum::http::HeaderValue::from_str(
                &self.cookie(&["orchestration:read", "access:read"])?,
            )?,
        );
        let (socket, _) = tokio_tungstenite::client_async(request, stream).await?;
        Ok(socket)
    }

    /// A thread whose projection is far larger than any socket buffer.
    fn seed_big_thread(&self, messages: usize) -> TestResult {
        let text = "x".repeat(64 * 1024);
        // A thread's view lists messages with no row only while their run is under way.
        let run =
            json!({ "id": "run-big", "threadId": "thr-1", "ordinal": 1, "status": "running" });
        self.seed.conn.execute(
            "INSERT INTO orchestration_v2_projection_runs (run_id, thread_id, ordinal, provider, status, requested_at, payload_json)
             VALUES ('run-big', 'thr-1', 1, 'codex', 'running', '2026-01-01T00:00:00.000Z', ?1)",
            params![run.to_string()],
        )?;
        for number in 0..messages {
            let payload = json!({
                "id": format!("big-{number}"), "threadId": "thr-1", "role": "assistant",
                "runId": "run-big", "text": text, "streaming": false,
                "createdAt": "2026-01-01T00:00:00.000Z", "updatedAt": "2026-01-01T00:00:00.000Z"
            });
            self.seed.conn.execute(
                "INSERT INTO orchestration_v2_projection_messages (message_id, thread_id, created_at, payload_json)
                 VALUES (?1, 'thr-1', '2026-01-01T00:00:00.000Z', ?2)",
                params![format!("big-{number}"), payload.to_string()],
            )?;
        }
        Ok(())
    }

    fn stop(self) {
        self.state.terminals.shutdown();
        self.server.abort();
        let _ = fs::remove_dir_all(self.dir);
    }
}

async fn request(socket: &mut Socket, id: i64, tag: &str, payload: Value) -> TestResult {
    let message =
        json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []});
    socket
        .send(Message::Text(message.to_string().into()))
        .await?;
    Ok(())
}

/// The next whole protocol message, joining split frames as the client does.
async fn receive(socket: &mut Socket) -> Result<Value, Box<dyn Error + Send + Sync>> {
    let mut whole = String::new();
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(20), socket.next())
            .await?
            .ok_or("socket closed")??;
        match frame {
            Message::Text(text) => match text.strip_prefix('\u{1e}') {
                Some(part) => whole.push_str(part),
                None => {
                    whole.push_str(&text);
                    return Ok(serde_json::from_str(&whole)?);
                }
            },
            Message::Close(_) => return Err("socket closed".into()),
            _ => {}
        }
    }
}

#[tokio::test]
async fn a_ping_does_not_cut_a_reply_that_is_being_written() -> TestResult {
    let served = Served::start("ping-mid-reply").await?;
    served.seed_big_thread(200)?;
    let mut socket = served.connect("&frameParts=1").await?;
    request(
        &mut socket,
        1,
        "orchestration.getThreadProjection",
        json!({"threadId": "thr-1"}),
    )
    .await?;
    // The first part shows the write has started; the rest stays pending.
    let first = tokio::time::timeout(Duration::from_secs(20), socket.next())
        .await?
        .ok_or("socket closed")??;
    let Message::Text(first) = first else {
        return Err("expected the first part".into());
    };
    assert!(first.starts_with('\u{1e}'), "the reply was not split");
    socket.send(Message::Ping("alive".into())).await?;
    tokio::time::sleep(Duration::from_millis(100)).await;

    let mut whole = first[1..].to_string();
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(20), socket.next())
            .await?
            .ok_or("socket closed during the reply")??;
        match frame {
            Message::Text(text) => match text.strip_prefix('\u{1e}') {
                Some(part) => whole.push_str(part),
                None => {
                    whole.push_str(&text);
                    break;
                }
            },
            Message::Close(_) => return Err("socket closed during the reply".into()),
            _ => {}
        }
    }
    let reply: Value = serde_json::from_str(&whole)?;
    assert_eq!(reply["exit"]["_tag"], "Success");
    assert_eq!(
        reply["exit"]["value"]["messages"].as_array().map(Vec::len),
        Some(201)
    );
    socket
        .send(Message::Text(json!({"_tag": "Ping"}).to_string().into()))
        .await?;
    assert_eq!(receive(&mut socket).await?["_tag"], "Pong");
    served.stop();
    Ok(())
}

#[tokio::test]
async fn a_request_waiting_on_the_database_does_not_delay_other_clients() -> TestResult {
    let served = Served::start("slow-database").await?;
    let mut waiting = served.connect("").await?;
    let mut other = served.connect("").await?;
    for socket in [&mut waiting, &mut other] {
        socket
            .send(Message::Text(json!({"_tag": "Ping"}).to_string().into()))
            .await?;
        assert_eq!(receive(socket).await?["_tag"], "Pong");
    }
    // Holds the database so that the next read of it has to wait.
    let holder = Connection::open(served.dir.join("auth.sqlite"))?;
    holder.execute_batch("BEGIN EXCLUSIVE")?;
    request(&mut waiting, 1, "subscribeAuthAccess", json!({})).await?;
    tokio::time::sleep(Duration::from_millis(50)).await;

    eprintln!("step: locked");
    let started = tokio::time::Instant::now();
    other
        .send(Message::Text(json!({"_tag": "Ping"}).to_string().into()))
        .await?;
    assert_eq!(receive(&mut other).await?["_tag"], "Pong");
    eprintln!("step: ponged after {:?}", started.elapsed());
    let waited = started.elapsed();
    assert!(waited < Duration::from_millis(250), "waited {waited:?}");

    holder.execute_batch("COMMIT")?;
    served.stop();
    Ok(())
}

#[tokio::test]
async fn revocation_closes_a_socket_whose_reply_is_stuck() -> TestResult {
    let served = Served::start("revoke-stalled").await?;
    served.seed_big_thread(200)?;
    let mut stalled = served.connect("&frameParts=1").await?;
    request(
        &mut stalled,
        1,
        "orchestration.getThreadProjection",
        json!({"threadId": "thr-1"}),
    )
    .await?;
    // The write has started and nothing reads the rest of it.
    tokio::time::timeout(Duration::from_secs(20), stalled.next())
        .await?
        .ok_or("socket closed")??;
    let (admin, _) = served.state.auth.issue_scoped_session(&["access:write"])?;
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        "authorization",
        axum::http::HeaderValue::from_str(&format!("Bearer {admin}"))?,
    );
    let admin = served.state.auth.authenticate_headers(
        &headers,
        "POST",
        "/api/auth/clients/revoke-others",
    )?;
    assert_eq!(served.state.auth.revoke_other_sessions(&admin)?, 1);
    tokio::time::sleep(Duration::from_secs(1)).await;

    let mut finished = false;
    loop {
        let next = tokio::time::timeout(Duration::from_secs(5), stalled.next()).await?;
        match next {
            Some(Ok(Message::Text(text))) => finished |= !text.starts_with('\u{1e}'),
            Some(Ok(Message::Close(_)) | Err(_)) | None => break,
            Some(Ok(_)) => {}
        }
    }
    assert!(
        !finished,
        "the revoked client still received the whole reply"
    );
    served.stop();
    Ok(())
}

/// A memory figure of this test process, which also runs the server.
fn process_memory(field: &str) -> Result<u64, Box<dyn Error + Send + Sync>> {
    let output = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command"])
        .arg(format!("(Get-Process -Id {}).{field}", std::process::id()))
        .output()?;
    Ok(String::from_utf8_lossy(&output.stdout).trim().parse()?)
}

/// The largest growth seen over a few seconds.
async fn memory_growth(baseline: u64) -> Result<u64, Box<dyn Error + Send + Sync>> {
    let mut peak = baseline;
    for _ in 0..12 {
        tokio::time::sleep(Duration::from_millis(400)).await;
        let now = tokio::task::spawn_blocking(|| process_memory("PrivateMemorySize64")).await??;
        peak = peak.max(now);
    }
    Ok(peak - baseline)
}

// Memory is measured for the whole process, so these run alone:
// cargo test --test protocol_replay -- --ignored --test-threads=1
#[tokio::test(flavor = "multi_thread")]
#[cfg(windows)]
#[ignore = "measures process memory; run alone"]
async fn replies_for_a_client_that_reads_nothing_are_held_to_a_budget() -> TestResult {
    let served = Served::start("byte-budget").await?;
    served.seed_big_thread(100)?;
    let mut stalled = served.connect("&frameParts=1").await?;
    let mut other = served.connect("").await?;
    let baseline = process_memory("PrivateMemorySize64")?;
    // Forty replies of over six megabytes each.
    for id in 1..=40 {
        request(
            &mut stalled,
            id,
            "orchestration.getThreadProjection",
            json!({"threadId": "thr-1"}),
        )
        .await?;
    }
    let growth = memory_growth(baseline).await?;
    assert!(
        growth < 110 * 1024 * 1024,
        "grew by {} MiB",
        growth / 1024 / 1024
    );
    // Another client is still answered, and the stalled one can still read.
    request(&mut other, 1, "server.getSettings", json!({})).await?;
    assert_eq!(receive(&mut other).await?["exit"]["_tag"], "Success");
    for _ in 1..=20 {
        assert_eq!(receive(&mut stalled).await?["exit"]["_tag"], "Success");
    }
    // A client that goes away with the rest queued gives the budget back.
    drop(stalled);
    let released = tokio::time::timeout(Duration::from_secs(5), async {
        while !ocean_server::socket_output::server_budget_is_free() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    assert!(released.is_ok(), "queued replies were not released");
    served.stop();
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[cfg(windows)]
#[ignore = "measures process memory; run alone"]
async fn a_large_asset_is_not_held_in_memory_for_each_slow_download() -> TestResult {
    use tokio::io::AsyncWriteExt;
    let served = Served::start("asset-stream").await?;
    let workspace = served.dir.with_extension("workspace");
    fs::create_dir_all(&workspace)?;
    let mut large = fs::File::create(workspace.join("large.pdf"))?;
    for _ in 0..48 {
        std::io::Write::write_all(&mut large, &vec![7u8; 1024 * 1024])?;
    }
    drop(large);
    project_at(&served, "large", &workspace, None)?;
    let mut socket = served
        .connect_with(&["orchestration:read", "filesystem:read"])
        .await?;
    let resource = json!({"_tag": "workspace-file", "threadId": "thr-large", "path": "large.pdf"});
    let exit = asset_link(&mut socket, 1, resource).await?;
    let url = exit["value"]["relativeUrl"]
        .as_str()
        .ok_or("missing URL")?
        .to_string();
    // The high-water mark, so a whole-file buffer is seen however briefly.
    let baseline = process_memory("PeakPagedMemorySize64")?;
    let mut downloads = Vec::new();
    for _ in 0..6 {
        let socket = tokio::net::TcpSocket::new_v4()?;
        socket.set_recv_buffer_size(8 * 1024)?;
        let mut stream = socket.connect(served.address).await?;
        stream
            .write_all(format!("GET {url} HTTP/1.1\r\nHost: {}\r\n\r\n", served.address).as_bytes())
            .await?;
        downloads.push(stream);
    }
    tokio::time::sleep(Duration::from_secs(3)).await;
    let growth = process_memory("PeakPagedMemorySize64")?.saturating_sub(baseline);
    assert!(
        growth < 32 * 1024 * 1024,
        "grew by {} MiB",
        growth / 1024 / 1024
    );
    let whole = raw_http_get(
        served.address,
        &format!("GET {url} HTTP/1.1\r\nHost: asset\r\nConnection: close\r\n\r\n"),
    )
    .await?;
    let (head, body) = whole.split_once("\r\n\r\n").ok_or("no response")?;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert_eq!(body.len(), 48 * 1024 * 1024);
    let _ = fs::remove_dir_all(workspace);
    served.stop();
    Ok(())
}

/// Reads and acknowledges one stream until `done` says its values suffice.
async fn read_stream(
    socket: &mut Socket,
    id: i64,
    mut done: impl FnMut(&Value) -> bool,
) -> TestResult {
    loop {
        let message = receive(socket).await?;
        if message["requestId"] != id {
            continue;
        }
        if message["_tag"] != "Chunk" {
            return Err(format!("the stream ended: {message}").into());
        }
        socket
            .send(Message::Text(
                json!({"_tag": "Ack", "requestId": id}).to_string().into(),
            ))
            .await?;
        for value in message["values"].as_array().ok_or("values")? {
            if done(value) {
                return Ok(());
            }
        }
    }
}

impl Served {
    fn admin(&self) -> Result<ocean_server::auth::VerifiedSession, Box<dyn Error + Send + Sync>> {
        let (token, _) = self
            .state
            .auth
            .issue_scoped_session(&["access:write", "orchestration:read"])?;
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            "authorization",
            axum::http::HeaderValue::from_str(&format!("Bearer {token}"))?,
        );
        Ok(self
            .state
            .auth
            .authenticate_headers(&headers, "POST", "/ws")?)
    }

    /// One committed change to an aggregate, at `sequence`.
    fn append_event(&self, kind: &str, stream: &str, sequence: i64) -> rusqlite::Result<()> {
        self.seed.conn.execute(
            "INSERT INTO orchestration_events VALUES (?1, ?2, 2, ?3, ?4, ?5, '{}', 'cmd', NULL, NULL, '2026-01-01T00:02:00.000Z', '{}')",
            params![sequence, format!("event-{sequence}"), kind, stream, format!("{kind}.updated")],
        )?;
        Ok(())
    }
}

#[tokio::test]
async fn access_changes_are_not_lost_when_the_client_falls_behind() -> TestResult {
    let served = Served::start("auth-lag").await?;
    let admin = served.admin()?;
    let mut socket = served.connect("").await?;
    request(&mut socket, 1, "subscribeAuthAccess", json!({})).await?;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut last = String::new();
    for number in 0..300 {
        let link = served.state.auth.issue_pairing_credential(
            &admin,
            Some(&["orchestration:read".to_string()]),
            Some(&format!("link-{number}")),
            None,
            None,
        )?;
        last = link["id"].as_str().ok_or("link id")?.to_string();
    }
    read_stream(&mut socket, 1, |event| {
        event["payload"]["id"] == last.as_str()
            || event["payload"]["pairingLinks"]
                .as_array()
                .is_some_and(|links| links.iter().any(|link| link["id"] == last.as_str()))
    })
    .await?;
    served.stop();
    Ok(())
}

#[tokio::test]
async fn settings_changes_are_not_lost_when_the_client_falls_behind() -> TestResult {
    let served = Served::start("config-lag").await?;
    let mut socket = served.connect("").await?;
    request(&mut socket, 1, "subscribeServerConfig", json!({})).await?;
    tokio::time::sleep(Duration::from_millis(200)).await;
    for days in 1..=200 {
        fs::write(
            served.dir.join("settings.json"),
            format!(r#"{{"sidebarAutoSettleAfterDays":{days}}}"#),
        )?;
        served.state.settings.reload_now();
    }
    read_stream(&mut socket, 1, |event| {
        event
            .to_string()
            .contains("\"sidebarAutoSettleAfterDays\":200")
    })
    .await?;
    served.stop();
    Ok(())
}

#[tokio::test]
async fn a_thread_stream_delivers_more_events_than_one_page() -> TestResult {
    let served = Served::start("thread-pages").await?;
    let mut socket = served.connect("").await?;
    request(
        &mut socket,
        1,
        "orchestration.subscribeThread",
        json!({"threadId": "thr-1", "requestCompletionMarker": true}),
    )
    .await?;
    read_stream(&mut socket, 1, |item| item["kind"] == "synchronized").await?;
    // One commit, so one notification, carrying several pages.
    served.seed.conn.execute_batch("BEGIN")?;
    for sequence in 10..=309 {
        served
            .seed
            .append_subagent_prompt_ref_event("thr-1", sequence, 1)?;
    }
    served.seed.conn.execute_batch("COMMIT")?;
    let mut seen = 9;
    read_stream(&mut socket, 1, |item| {
        if let Some(sequence) = item["sequence"].as_i64() {
            assert_eq!(sequence, seen + 1, "an event was skipped or repeated");
            seen = sequence;
        }
        seen == 309
    })
    .await?;
    served.stop();
    Ok(())
}

#[tokio::test]
async fn a_shell_change_survives_a_failed_read() -> TestResult {
    let served = Served::start("shell-read-failure").await?;
    let mut socket = served.connect("").await?;
    request(
        &mut socket,
        1,
        "orchestration.subscribeShell",
        json!({"requestCompletionMarker": true}),
    )
    .await?;
    read_stream(&mut socket, 1, |item| item["kind"] == "synchronized").await?;
    served.seed.conn.execute_batch(
        "BEGIN;
         UPDATE orchestration_v2_projection_threads
           SET payload_json = json_set(payload_json, '$.title', 'Renamed');
         ALTER TABLE orchestration_v2_projection_runs RENAME TO runs_away;",
    )?;
    served.append_event("thread", "thr-1", 10)?;
    served.seed.conn.execute_batch("COMMIT")?;
    tokio::time::sleep(Duration::from_millis(600)).await;
    served
        .seed
        .conn
        .execute_batch("ALTER TABLE runs_away RENAME TO orchestration_v2_projection_runs")?;
    read_stream(&mut socket, 1, |item| item["thread"]["title"] == "Renamed").await?;

    // A failure that lasts is reported; the stream never goes on with a gap.
    served.seed.conn.execute_batch(
        "BEGIN; ALTER TABLE orchestration_v2_projection_runs RENAME TO runs_away;",
    )?;
    served.append_event("thread", "thr-1", 11)?;
    served.seed.conn.execute_batch("COMMIT")?;
    let ended = read_stream(&mut socket, 1, |_| false).await;
    assert!(ended.err().is_some_and(|error| {
        error
            .to_string()
            .contains("OrchestrationV2GetShellSnapshotError")
    }));
    served.stop();
    Ok(())
}

#[tokio::test]
async fn the_shell_reports_removed_threads_and_changed_projects() -> TestResult {
    let served = Served::start("shell-removal").await?;
    let mut socket = served.connect("").await?;
    request(
        &mut socket,
        1,
        "orchestration.subscribeShell",
        json!({"requestCompletionMarker": true}),
    )
    .await?;
    read_stream(&mut socket, 1, |item| item["kind"] == "synchronized").await?;

    served.seed.conn.execute(
        "UPDATE projection_projects SET title = 'Retitled' WHERE project_id = 'proj-1'",
        [],
    )?;
    served.append_event("project", "proj-1", 10)?;
    read_stream(&mut socket, 1, |item| {
        item["kind"] == "project.updated" && item["project"]["title"] == "Retitled"
    })
    .await?;

    served.seed.conn.execute_batch(
        "UPDATE orchestration_v2_projection_threads SET archived_at = '2026-01-01T00:03:00.000Z'",
    )?;
    served.append_event("thread", "thr-1", 11)?;
    read_stream(&mut socket, 1, |item| {
        item["kind"] == "thread.removed" && item["threadId"] == "thr-1" && item["sequence"] == 11
    })
    .await?;

    served
        .seed
        .conn
        .execute_batch("UPDATE projection_projects SET deleted_at = '2026-01-01T00:04:00.000Z'")?;
    served.append_event("project", "proj-1", 12)?;
    read_stream(&mut socket, 1, |item| {
        item["kind"] == "project.removed" && item["projectId"] == "proj-1"
    })
    .await?;
    served.stop();
    Ok(())
}

#[tokio::test]
async fn a_renewed_session_keeps_its_socket_and_an_expired_one_loses_it() -> TestResult {
    let served = Served::start("renewal").await?;
    let auth_db = Connection::open(served.dir.join("auth.sqlite"))?;
    let expire_in = |seconds: i64, session: &str| {
        auth_db.execute(
            "UPDATE auth_sessions SET expires_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', ?1) WHERE session_id = ?2",
            params![format!("{seconds} seconds"), session],
        )
    };
    let mut sockets = Vec::new();
    for renewed in [true, false] {
        let (token, _) = served
            .state
            .auth
            .issue_scoped_session(&["orchestration:read"])?;
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            "authorization",
            axum::http::HeaderValue::from_str(&format!("Bearer {token}"))?,
        );
        let session = served
            .state
            .auth
            .authenticate_headers(&headers, "GET", "/ws")?;
        expire_in(2, &session.session_id)?;
        // A ticket upgrade takes the session's own deadline, as in Node.
        let ticket = served.state.auth.issue_ws_ticket(&session, None)?;
        let ticket = ticket["ticket"].as_str().ok_or("ticket")?;
        let url = format!(
            "ws://{}/ws?orchestrationProtocol=2&wsTicket={}",
            served.address,
            url_encode_minimal(ticket)
        );
        let (socket, _) = connect_async(url).await?;
        if renewed {
            tokio::time::sleep(Duration::from_millis(500)).await;
            expire_in(3600, &session.session_id)?;
        }
        sockets.push(socket);
    }
    tokio::time::sleep(Duration::from_secs(4)).await;
    let ping = Message::Text(json!({"_tag": "Ping"}).to_string().into());
    let mut answers = Vec::new();
    for socket in &mut sockets {
        let _ = socket.send(ping.clone()).await;
        let reply = tokio::time::timeout(Duration::from_secs(3), socket.next()).await?;
        answers.push(matches!(reply, Some(Ok(Message::Text(_)))));
    }
    assert_eq!(answers, [true, false], "renewed, expired");
    served.stop();
    Ok(())
}

/// How many chunks of a stream arrive before the server waits for the client.
async fn chunks_until_quiet(socket: &mut Socket) -> Result<usize, Box<dyn Error + Send + Sync>> {
    let mut count = 0;
    loop {
        let next = tokio::time::timeout(Duration::from_secs(2), socket.next()).await;
        let Ok(frame) = next else {
            return Ok(count);
        };
        if let Message::Text(text) = frame.ok_or("socket closed")?? {
            assert!(text.contains("\"Chunk\""), "{text}");
            count += 1;
        }
    }
}

#[tokio::test]
async fn each_acknowledgement_releases_the_negotiated_number_of_chunks() -> TestResult {
    let served = Served::start("ack-windows").await?;
    let admin = served.admin()?;
    for window in 1..=4 {
        let mut socket = served.connect(&format!("&ackWindow={window}")).await?;
        request(&mut socket, 1, "subscribeAuthAccess", json!({})).await?;
        // The snapshot is the first of the chunks that may be unacknowledged.
        let mut held = chunks_until_quiet(&mut socket).await?;
        for number in 0..30 {
            served.state.auth.issue_pairing_credential(
                &admin,
                Some(&["orchestration:read".to_string()]),
                Some(&format!("window-{window}-{number}")),
                None,
                None,
            )?;
        }
        held += chunks_until_quiet(&mut socket).await?;
        let limit = if window > 1 { 8 } else { 1 };
        assert_eq!(held, limit, "in flight with window {window}");
        socket
            .send(Message::Text(
                json!({"_tag": "Ack", "requestId": 1}).to_string().into(),
            ))
            .await?;
        assert_eq!(
            chunks_until_quiet(&mut socket).await?,
            window,
            "released with window {window}"
        );
    }
    served.stop();
    Ok(())
}

#[tokio::test]
#[cfg(windows)]
async fn a_terminal_outlives_its_socket_and_shows_its_history_again() -> TestResult {
    let served = Served::start("terminal").await?;
    let target = json!({"threadId": "thread-t", "terminalId": "term-1"});
    let mut launch = target.clone();
    launch["cwd"] = json!(served.dir.to_string_lossy());
    launch["env"] = json!({"OCEAN_TERMINAL_SHELL": "cmd.exe"});
    let printed = |value: &Value| {
        value["type"] == "output"
            && value["data"]
                .as_str()
                .is_some_and(|data| data.contains("OUTLIVES_ME"))
    };

    let mut first = served.connect_with(&["terminal:operate"]).await?;
    request(&mut first, 1, "terminal.attach", launch.clone()).await?;
    read_stream(&mut first, 1, |value| value["type"] == "snapshot").await?;
    let mut typed = target.clone();
    typed["data"] = json!("echo OUTLIVES_^ME\r");
    request(&mut first, 2, "terminal.write", typed).await?;
    read_stream(&mut first, 1, printed).await?;
    drop(first);
    tokio::time::sleep(Duration::from_millis(300)).await;

    // A reader may watch it; typing needs more.
    let mut second = served.connect_with(&["terminal:read"]).await?;
    request(&mut second, 1, "terminal.observe", target.clone()).await?;
    read_stream(&mut second, 1, |value| {
        value["snapshot"]["status"] == "running"
            && value["snapshot"]["history"]
                .as_str()
                .is_some_and(|history| history.contains("OUTLIVES_ME"))
    })
    .await?;
    let mut typed = target.clone();
    typed["data"] = json!("x");
    request(&mut second, 2, "terminal.write", typed).await?;
    let refused = receive(&mut second).await?;
    assert_eq!(
        refused["exit"]["cause"][0]["error"]["requiredPermission"],
        "terminal:operate"
    );
    served.stop();
    Ok(())
}

#[tokio::test]
async fn a_checkout_a_thread_is_working_in_is_not_switched() -> TestResult {
    let served = Served::start("busy-checkout").await?;
    let repo = served.dir.join("repo");
    fs::create_dir_all(&repo)?;
    let git = |arguments: &[&str]| -> TestResult {
        let output = std::process::Command::new("git")
            .current_dir(&repo)
            .args(["-c", "user.name=T", "-c", "user.email=t@example.invalid"])
            .args(arguments)
            .output()?;
        if !output.status.success() {
            return Err(String::from_utf8_lossy(&output.stderr).into());
        }
        Ok(())
    };
    git(&["init", "--initial-branch=main"])?;
    git(&["commit", "--allow-empty", "-m", "one"])?;
    git(&["branch", "other"])?;
    served.seed.conn.execute(
        "UPDATE projection_projects SET workspace_root = ?1 WHERE project_id = 'proj-1'",
        params![repo.to_string_lossy()],
    )?;
    let run = |status: &str| {
        served.seed.conn.execute(
            "INSERT OR REPLACE INTO orchestration_v2_projection_runs
               (run_id, thread_id, ordinal, provider, status, requested_at, payload_json)
             VALUES ('run-1', 'thr-1', 1, 'codex', ?1, '2026-01-01T00:00:00.000Z', '{}')",
            params![status],
        )
    };
    run("running")?;
    let mut socket = served
        .connect_with(&["orchestration:operate", "source-control:write"])
        .await?;
    let switch = json!({"cwd": repo.to_string_lossy(), "refName": "other"});
    request(&mut socket, 1, "vcs.switchRef", switch.clone()).await?;
    let refused = receive(&mut socket).await?;
    assert_eq!(
        refused["exit"]["cause"][0]["error"]["detail"],
        "'Socket Thread' is still working in this checkout. Wait for it to finish, or use a worktree for a separate branch."
    );
    run("completed")?;
    request(&mut socket, 2, "vcs.switchRef", switch).await?;
    assert_eq!(
        receive(&mut socket).await?["exit"]["value"]["refName"],
        "other"
    );
    served.stop();
    Ok(())
}

/// A project at `root` with one thread in it.
fn project_at(served: &Served, id: &str, root: &std::path::Path, icon: Option<&str>) -> TestResult {
    let now = "2026-01-01T00:00:00.000Z";
    served.seed.conn.execute(
        "INSERT INTO projection_projects
           (project_id, title, workspace_root, scripts_json, favicon_path, created_at, updated_at)
         VALUES (?1, 'Files', ?2, '[]', ?3, ?4, ?4)",
        params![id, root.to_string_lossy(), icon, now],
    )?;
    let thread = json!({"id": format!("thr-{id}"), "projectId": id, "worktreePath": null});
    served.seed.conn.execute(
        "INSERT INTO orchestration_v2_projection_threads
           (thread_id, project_id, title, default_provider, runtime_mode, interaction_mode,
            created_at, updated_at, payload_json, provider_instance_id)
         VALUES (?1, ?2, 'Files', 'devReplay', 'full-access', 'default', ?3, ?3, ?4, 'devReplay')",
        params![format!("thr-{id}"), id, now, thread.to_string()],
    )?;
    Ok(())
}

/// Asks for one asset link and returns the reply's exit.
async fn asset_link(
    socket: &mut Socket,
    id: i64,
    resource: Value,
) -> Result<Value, Box<dyn Error + Send + Sync>> {
    request(
        socket,
        id,
        "assets.createUrl",
        json!({"resource": resource}),
    )
    .await?;
    loop {
        let reply = receive(socket).await?;
        if reply["requestId"] == id {
            return Ok(reply["exit"].clone());
        }
    }
}

/// Fetches a link: the response head and the body's bytes.
async fn fetch(
    served: &Served,
    exit: &Value,
) -> Result<(String, Vec<u8>), Box<dyn Error + Send + Sync>> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let url = exit["value"]["relativeUrl"]
        .as_str()
        .ok_or_else(|| format!("no link: {exit}"))?;
    let mut stream = tokio::net::TcpStream::connect(served.address).await?;
    stream
        .write_all(
            format!("GET {url} HTTP/1.1\r\nHost: asset\r\nConnection: close\r\n\r\n").as_bytes(),
        )
        .await?;
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).await?;
    let split = bytes
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or("no response")?;
    let head = String::from_utf8_lossy(&bytes[..split]).to_ascii_lowercase();
    Ok((head, bytes[split + 4..].to_vec()))
}

async fn served_as(served: &Served, exit: &Value, body: &[u8], mime: &str) -> TestResult {
    let (head, bytes) = fetch(served, exit).await?;
    assert!(head.starts_with("http/1.1 200"), "{head}: {exit}");
    assert!(
        head.contains(&format!("content-type: {mime}")),
        "{head}: {exit}"
    );
    assert_eq!(bytes, body, "{exit}");
    Ok(())
}

#[cfg(windows)]
fn junction(link: &std::path::Path, target: &std::path::Path) -> TestResult {
    let made = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .output()?;
    assert!(made.status.success(), "junction setup failed");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[cfg(windows)]
async fn asset_links_accept_ordinary_spellings_of_a_windows_path() -> TestResult {
    let served = Served::start("asset-paths").await?;
    let base = served.dir.with_extension("files");
    let workspace = base.join("Workspace");
    let alias = base.join("alias");
    let deep = format!("{}/{}", "d".repeat(120), "e".repeat(120));
    fs::create_dir_all(workspace.join("sub"))?;
    fs::create_dir_all(workspace.join(&deep))?;
    fs::write(workspace.join("sub/note.pdf"), b"nested")?;
    fs::write(workspace.join("\u{e9}t\u{e9}.pdf"), b"summer")?;
    fs::write(workspace.join(&deep).join("long.pdf"), b"long")?;
    junction(&alias, &workspace)?;
    project_at(&served, "plain", &workspace, None)?;
    project_at(&served, "alias", &alias, None)?;
    let mut socket = served
        .connect_with(&["orchestration:read", "filesystem:read"])
        .await?;
    let text = "application/pdf";
    let forward = workspace.to_string_lossy().replace('\\', "/");
    let cases = [
        (
            "thr-plain",
            "workspace-file",
            "sub/note.pdf".to_string(),
            "nested",
        ),
        (
            "thr-plain",
            "workspace-file",
            r".\sub\note.pdf".to_string(),
            "nested",
        ),
        (
            "thr-plain",
            "workspace-file",
            "SUB/NOTE.PDF".to_string(),
            "nested",
        ),
        (
            "thr-plain",
            "workspace-file",
            "\u{c9}T\u{c9}.pdf".to_string(),
            "summer",
        ),
        (
            "thr-plain",
            "workspace-file",
            format!("{deep}/long.pdf"),
            "long",
        ),
        (
            "thr-plain",
            "media-file",
            format!("{forward}/sub/note.pdf"),
            "nested",
        ),
        (
            "thr-alias",
            "workspace-file",
            "sub/note.pdf".to_string(),
            "nested",
        ),
        (
            "thr-alias",
            "media-file",
            alias
                .join("sub")
                .join("note.pdf")
                .to_string_lossy()
                .into_owned(),
            "nested",
        ),
    ];
    for (id, (thread, kind, path, body)) in (1..).zip(cases) {
        let resource = json!({"_tag": kind, "threadId": thread, "path": path});
        let exit = asset_link(&mut socket, id, resource).await?;
        served_as(&served, &exit, body.as_bytes(), text).await?;
    }
    fs::remove_dir(&alias)?;
    let _ = fs::remove_dir_all(base);
    served.stop();
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[cfg(windows)]
async fn a_link_is_not_followed_once_its_folder_becomes_a_junction() -> TestResult {
    let served = Served::start("asset-swap").await?;
    let workspace = served.dir.with_extension("files");
    let folder = workspace.join("folder");
    let moved = workspace.join("moved");
    let elsewhere = workspace.with_extension("elsewhere");
    fs::create_dir_all(&folder)?;
    fs::create_dir_all(&elsewhere)?;
    fs::write(elsewhere.join("note.pdf"), b"other")?;
    fs::write(folder.join("note.pdf"), b"signed")?;
    project_at(&served, "swap", &workspace, None)?;
    let mut socket = served
        .connect_with(&["orchestration:read", "filesystem:read"])
        .await?;
    let resource =
        json!({"_tag": "workspace-file", "threadId": "thr-swap", "path": r"folder\note.pdf"});
    let exit = asset_link(&mut socket, 1, resource).await?;
    served_as(&served, &exit, b"signed", "application/pdf").await?;
    let file = folder.join("note.pdf");
    let pinned = json!({"_tag": "media-file", "threadId": "thr-swap", "path": file});
    let pinned = asset_link(&mut socket, 2, pinned).await?;
    served_as(&served, &pinned, b"signed", "application/pdf").await?;
    // The same file, now reached through a link the client never asked about:
    // a single-file link serves only the path it named.
    fs::rename(&folder, &moved)?;
    junction(&folder, &moved)?;
    let (head, _) = fetch(&served, &pinned).await?;
    assert!(head.starts_with("http/1.1 404"), "{head}");
    // A project link stops at a junction that leads out of the project.
    fs::remove_dir(&folder)?;
    junction(&folder, &elsewhere)?;
    let (head, _) = fetch(&served, &exit).await?;
    assert!(head.starts_with("http/1.1 404"), "{head}");
    fs::remove_dir(&folder)?;
    let _ = fs::remove_dir_all(workspace);
    let _ = fs::remove_dir_all(elsewhere);
    served.stop();
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn workspace_files_come_from_the_threads_folder() -> TestResult {
    let served = Served::start("asset-root").await?;
    let base = served.dir.with_extension("files");
    let workspace = base.join("workspace");
    let elsewhere = base.join("elsewhere");
    fs::create_dir_all(&workspace)?;
    fs::create_dir_all(&elsewhere)?;
    fs::write(elsewhere.join("other.png"), b"other")?;
    project_at(&served, "root", &workspace, None)?;
    let mut socket = served
        .connect_with(&["orchestration:read", "filesystem:read"])
        .await?;
    // Node drops fields the contract does not name, so a client cannot choose the folder.
    for (id, thread) in [(1, "thr-root"), (2, "thr-gone")] {
        let resource = json!({"_tag": "workspace-file", "threadId": thread, "cwd": elsewhere, "path": "other.png"});
        let exit = asset_link(&mut socket, id, resource).await?;
        assert_eq!(exit["_tag"], "Failure", "{exit}");
        assert_eq!(
            exit["cause"][0]["error"]["resource"]["threadId"], thread,
            "{exit}"
        );
    }
    let _ = fs::remove_dir_all(base);
    served.stop();
    Ok(())
}

/// The smallest .icns that carries a PNG: a header, one entry, and its width.
fn icns_with_png() -> (Vec<u8>, Vec<u8>) {
    let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
    png.extend(128u32.to_be_bytes());
    png.extend(128u32.to_be_bytes());
    png.extend([8, 6, 0, 0, 0]);
    let mut icns = b"icns".to_vec();
    icns.extend((16 + png.len() as u32).to_be_bytes());
    icns.extend(b"ic07");
    icns.extend((8 + png.len() as u32).to_be_bytes());
    icns.extend(&png);
    (icns, png)
}

#[tokio::test(flavor = "multi_thread")]
async fn project_icons_are_found_the_way_node_finds_them() -> TestResult {
    let served = Served::start("icons").await?;
    let base = served.dir.with_extension("icons");
    let outside = base.join("shared");
    fs::create_dir_all(&outside)?;
    fs::write(outside.join("team.apng"), b"external")?;
    // Each project: its files, its configured icon, and what the link must serve.
    let (icns, png) = icns_with_png();
    let external = outside.join("team.apng").to_string_lossy().into_owned();
    type Files<'a> = &'a [(&'a str, &'a [u8])];
    // Project, files, chosen icon, then the served name, bytes, type and source.
    type Case<'a> = (
        &'a str,
        Files<'a>,
        Option<&'a str>,
        &'a str,
        &'a [u8],
        &'a str,
        Option<&'a str>,
    );
    let cases: [Case; 10] = [
        (
            "external",
            &[],
            Some(&external),
            "team.apng",
            b"external",
            "image/apng",
            Some(&external),
        ),
        (
            "wellknown",
            &[("public/favicon.svg", b"<svg/>"), ("assets/logo.png", b"logo")],
            None,
            "favicon.svg",
            b"<svg/>",
            "image/svg+xml",
            Some("public/favicon.svg"),
        ),
        (
            "stale",
            &[("favicon.png", b"root")],
            Some("gone.png"),
            "favicon.png",
            b"root",
            "image/png",
            Some("favicon.png"),
        ),
        (
            "project-file",
            &[
                ("ocean.json", b"{ // the icon\n \"iconPath\": \"art/mark.webp\", }"),
                ("art/mark.webp", b"mark"),
                ("favicon.ico", b"ico"),
            ],
            None,
            "mark.webp",
            b"mark",
            "image/webp",
            Some("art/mark.webp"),
        ),
        (
            "html",
            &[
                (
                    "index.html",
                    b"<!-- <link rel=icon href=/old.png> --><head>\n<link href=\"/img/a%20b.png?v=2\" rel=\"shortcut icon\"></head>",
                ),
                ("old.png", b"old"),
                ("public/img/a b.png", b"declared"),
            ],
            None,
            "a%20b.png",
            b"declared",
            "image/png",
            Some("public/img/a b.png"),
        ),
        (
            "route",
            &[
                (
                    "src/routes/__root.tsx",
                    b"// { rel: \"icon\", href: \"/old.png\" }\nexport const links = () => [{ rel: \"icon\", href: \"/route.gif\" }];",
                ),
                ("old.png", b"old"),
                ("public/route.gif", b"route"),
            ],
            None,
            "route.gif",
            b"route",
            "image/gif",
            Some("public/route.gif"),
        ),
        (
            "fallback",
            &[("static/favicon.png", b"static")],
            None,
            "favicon.png",
            b"static",
            "image/png",
            Some("static/favicon.png"),
        ),
        (
            "icns",
            &[("AppIcon.icns", &icns)],
            None,
            "AppIcon.icns",
            &png,
            "image/png",
            Some("AppIcon.icns"),
        ),
        (
            "none",
            &[],
            None,
            "project-favicon-missing",
            b"",
            "",
            None,
        ),
        (
            "relative",
            &[("brand/icon.jfif", b"brand")],
            Some("brand/icon.jfif"),
            "icon.jfif",
            b"brand",
            "image/jpeg",
            Some("brand/icon.jfif"),
        ),
    ];
    let mut socket = served
        .connect_with(&["orchestration:read", "filesystem:read"])
        .await?;
    for (id, (project, files, icon, name, body, mime, source)) in (1..).zip(cases) {
        let workspace = base.join(project);
        fs::create_dir_all(&workspace)?;
        for (path, contents) in files {
            let target = workspace.join(path);
            fs::create_dir_all(target.parent().ok_or("parent")?)?;
            fs::write(target, contents)?;
        }
        project_at(&served, project, &workspace, icon)?;
        // Another spelling of the folder is the same project on Windows.
        let cwd = workspace.to_string_lossy().into_owned();
        let cwd = if cfg!(windows) {
            cwd.to_uppercase().replace('\\', "/")
        } else {
            cwd
        };
        let exit = asset_link(
            &mut socket,
            id,
            json!({"_tag": "project-favicon", "cwd": cwd}),
        )
        .await?;
        let url = exit["value"]["relativeUrl"]
            .as_str()
            .ok_or_else(|| format!("{project}: {exit}"))?;
        let file = url.rsplit('/').next().ok_or("name")?;
        assert_eq!(
            exit["value"]["expiresAt"].as_i64().ok_or("expiry")? % (30 * 60 * 1000),
            0
        );
        match source {
            Some(source) => {
                let expected = if cfg!(windows) && !source.starts_with(&*external) {
                    source.replace('/', "\\")
                } else {
                    source.to_string()
                };
                assert_eq!(exit["value"]["sourcePath"], expected, "{project}");
                assert!(file.ends_with(&format!("-{name}")), "{project}: {file}");
                served_as(&served, &exit, body, mime).await?;
            }
            None => {
                assert_eq!(file, name, "{project}");
                assert!(exit["value"].get("sourcePath").is_none(), "{project}");
                let (head, _) = fetch(&served, &exit).await?;
                assert!(head.starts_with("http/1.1 404"), "{head}");
            }
        }
    }
    let _ = fs::remove_dir_all(base);
    served.stop();
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn sign_in_requests_follow_the_contract() -> TestResult {
    let served = Served::start("sign-in").await?;
    let cookie = served.cookie(&["access:write", "orchestration:read"])?;
    let (name, value) = cookie.split_once('=').ok_or("cookie")?;
    let address = served.address;
    let post = async |path: &str, cookie: &str, body: &str| {
        raw_http_get(
            address,
            &format!(
                "POST {path} HTTP/1.1\r\nHost: {address}\r\nCookie: {cookie}\r\n\
                 Content-Type: application/json\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{body}",
                body.len()
            ),
        )
        .await
    };
    let ticket = "/api/auth/websocket-ticket";
    assert!(post(ticket, &cookie, "").await?.starts_with("HTTP/1.1 200"));
    // Only this server's own cookie name is read, as in Node for a loopback host.
    for other in [
        "ocean_session",
        &format!("ocean_session_{}", address.port()),
    ] {
        assert_ne!(other, name);
        let reply = post(ticket, &format!("{other}={value}"), "").await?;
        assert!(reply.starts_with("HTTP/1.1 401"), "{other}: {reply}");
    }
    let unknown = post("/api/auth/websocket-ticket/other", &cookie, "").await?;
    assert!(unknown.starts_with("HTTP/1.1 400"), "{unknown}");
    // The contract has no lifetime to choose; Node ignores one that is sent.
    let reply = post(
        "/api/auth/pairing-token",
        &cookie,
        r#"{"scopes":["orchestration:read"],"ttlSeconds":86400}"#,
    )
    .await?;
    assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
    let body: Value = serde_json::from_str(reply.split_once("\r\n\r\n").ok_or("body")?.1)?;
    let listed = served.state.auth.auth_access_snapshot("")?.to_string();
    assert!(listed.contains(body["id"].as_str().ok_or("id")?));
    let lifetime = minutes_from_now(body["expiresAt"].as_str().ok_or("expiry")?)?;
    assert!(lifetime <= 6, "{lifetime} minutes");
    served.stop();
    Ok(())
}

/// Whole minutes from now until an ISO time of today or tomorrow.
fn minutes_from_now(iso: &str) -> Result<i64, Box<dyn Error + Send + Sync>> {
    let part = |from: usize, to: usize| -> Result<i64, Box<dyn Error + Send + Sync>> {
        Ok(iso.get(from..to).ok_or("short time")?.parse()?)
    };
    let then = part(11, 13)? * 60 + part(14, 16)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs() as i64
        / 60;
    Ok((then - now).rem_euclid(24 * 60))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_database_failure_is_reported_without_its_details() -> TestResult {
    let served = Served::start("private-errors").await?;
    // A schema the server cannot read, with a name only the database knows.
    served.seed.conn.execute_batch(
        "ALTER TABLE orchestration_v2_projection_threads RENAME TO private_threads;
         ALTER TABLE projection_projects RENAME TO private_projects;",
    )?;
    let mut socket = served.connect_with(&["orchestration:read"]).await?;
    let requests = [
        ("orchestration.getArchivedShellSnapshot", json!({})),
        (
            "orchestration.getThreadFamily",
            json!({"threadId": "thr-1"}),
        ),
        (
            "orchestration.getThreadProjection",
            json!({"threadId": "thr-1"}),
        ),
        (
            "orchestration.searchThreads",
            json!({"query": "Hello", "limit": 5}),
        ),
        (
            "orchestration.subscribeThread",
            json!({"threadId": "thr-1"}),
        ),
        ("orchestration.subscribeShell", json!({})),
    ];
    for (id, (method, payload)) in (1..).zip(requests) {
        request(&mut socket, id, method, payload).await?;
        let reply = loop {
            let reply = receive(&mut socket).await?;
            if reply["requestId"] == id {
                break reply;
            }
        };
        assert_eq!(reply["exit"]["_tag"], "Failure", "{method}: {reply}");
        let text = reply.to_string().to_lowercase();
        for private in ["no such", "sqlite", "private_", "projection_", "select "] {
            assert!(!text.contains(private), "{method}: {reply}");
        }
    }
    served.stop();
    Ok(())
}
