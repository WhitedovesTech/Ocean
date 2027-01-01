//! Sends `/compact` to an idle Claude thread shortly before its prompt cache
//! expires, or right away when its continuing scheduled task fires again after
//! expiry (`IdleCompaction.ts` + `IdleCompactionService.ts`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use jiff::Timestamp;
use rusqlite::{Connection, OptionalExtension};
use serde_json::{Value, json};
use tokio::sync::broadcast::error::RecvError;
use tokio::task::AbortHandle;

use crate::state::AppState;
use crate::writer::CommitNotice;
use ocean_orchestrator::idle_window::{
    idle_compaction_window, latest_started_or_non_cancelled_run,
};

pub const IDLE_COMPACTION_TEXT: &str = "/compact";
fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as i64)
}

fn parse_ms(value: &Value) -> Option<i64> {
    value
        .as_str()
        .and_then(|s| s.parse::<Timestamp>().ok())
        .map(|ts| ts.as_millisecond())
}

fn global_idle_compaction(settings: &Value) -> &'static str {
    if let Some(mode) = settings["idleCompaction"].as_str() {
        return match mode {
            "off" => "off",
            "beforeCacheExpires" => "beforeCacheExpires",
            _ => "onReturn",
        };
    }
    match &settings["compactIdleThreads"] {
        Value::String(mode) => match mode.as_str() {
            "off" => "off",
            "beforeCacheExpires" => "beforeCacheExpires",
            _ => "onReturn",
        },
        Value::Bool(true) => "beforeCacheExpires",
        _ => "onReturn",
    }
}

pub fn resolve_idle_compaction(settings: &Value, instance_id: &str) -> &'static str {
    let config_mode = settings["providerInstances"][instance_id]["config"]["idleCompaction"]
        .as_str()
        .unwrap_or("default");
    match config_mode {
        "off" => "off",
        "onReturn" => "onReturn",
        "beforeCacheExpires" => "beforeCacheExpires",
        _ => global_idle_compaction(settings),
    }
}

fn project_instance_enabled(settings: &Value, project_id: &str, instance_id: &str) -> bool {
    if let Some(enabled) = settings["projectSettingsOverrides"][project_id]["providerInstances"]
        [instance_id]["enabled"]
        .as_bool()
    {
        return enabled;
    }
    if let Some(enabled) = settings["providerInstances"][instance_id]["enabled"].as_bool() {
        return enabled;
    }
    true
}

fn is_claude_instance(settings: &Value, instance_id: &str) -> bool {
    if let Some(instance) = settings["providerInstances"]
        .as_object()
        .and_then(|map| map.get(instance_id))
    {
        instance["driver"].as_str() == Some("claudeAgent")
    } else {
        instance_id == "claudeAgent"
    }
}

fn next_scheduled_run_ms(
    thread_id: &str,
    message: &Value,
    scheduled_task: Option<&Value>,
) -> Option<i64> {
    let _task_id = message["scheduledTaskId"].as_str()?;
    let task = scheduled_task?;
    if task["enabled"] != Value::Bool(true) || task["threadId"].as_str() != Some(thread_id) {
        return None;
    }
    let thread_mode = task["threadMode"].as_str().unwrap_or("new_thread");
    if thread_mode != "continue" {
        return None;
    }
    parse_ms(&task["nextRunAt"])
}

/// Pure decision function matching `IdleCompactionService.compactWhenDue`.
pub fn decide(
    settings: &Value,
    records: &Value,
    scheduled_task: Option<&Value>,
    has_unsettled_capture: bool,
    now_ms: i64,
) -> Value {
    let thread = &records["thread"];
    let thread_id = thread["id"].as_str().unwrap_or_default();
    let project_id = thread["projectId"].as_str().unwrap_or_default();
    let instance_id = thread["providerInstanceId"].as_str().unwrap_or_default();
    let mode = resolve_idle_compaction(settings, instance_id);

    if !is_claude_instance(settings, instance_id)
        || mode == "off"
        || !project_instance_enabled(settings, project_id, instance_id)
    {
        return json!({ "action": "skip", "mode": mode });
    }

    let empty = Vec::new();
    let runs = records["runs"].as_array().unwrap_or(&empty);
    let latest_run = latest_started_or_non_cancelled_run(runs);
    let message = latest_run
        .and_then(|run| run["userMessageId"].as_str())
        .and_then(|msg_id| {
            records["messages"]
                .as_array()
                .unwrap_or(&empty)
                .iter()
                .find(|m| m["id"].as_str() == Some(msg_id))
        });
    let next_run_ms = message.and_then(|msg| next_scheduled_run_ms(thread_id, msg, scheduled_task));
    if mode != "beforeCacheExpires" && next_run_ms.is_none() {
        return json!({ "action": "skip", "mode": mode });
    }

    let Some(window) = idle_compaction_window(records, now_ms) else {
        return json!({ "action": "skip", "mode": mode });
    };
    let Some(latest_run) = latest_run else {
        return json!({ "action": "skip", "mode": mode });
    };
    if window.run_id != latest_run["id"].as_str().unwrap_or_default() {
        return json!({ "action": "skip", "mode": mode });
    }

    let compact_now =
        next_run_ms.is_some_and(|next| next > window.end_ms) && !window.has_native_background_work;
    if !compact_now && mode != "beforeCacheExpires" {
        return json!({ "action": "skip", "mode": mode });
    }
    if !compact_now && now_ms < window.start_ms {
        return json!({
            "action": "sleep",
            "mode": mode,
            "sleepMs": window.start_ms - now_ms,
            "runId": window.run_id,
        });
    }
    if latest_run["checkpointId"].is_null() && has_unsettled_capture {
        return json!({ "action": "skip", "mode": mode });
    }
    json!({
        "action": "compact",
        "mode": mode,
        "runId": window.run_id,
        "hasNativeBackgroundWork": window.has_native_background_work,
        "commandId": format!("server:idle-compact:{thread_id}:{}", window.run_id),
    })
}

pub fn dispatch_command(thread_id: &str, run_id: &str) -> Value {
    json!({
        "type": "message.dispatch",
        "commandId": format!("server:idle-compact:{thread_id}:{run_id}"),
        "messageId": format!("idle-compact:{thread_id}:{run_id}"),
        "threadId": thread_id,
        "text": IDLE_COMPACTION_TEXT,
        "attachments": [],
        "createdBy": "agent",
        "creationSource": "server",
        "idleCompaction": "beforeCacheExpires",
        "dispatchMode": { "type": "start_immediately" },
    })
}

fn read_json_rows(
    conn: &Connection,
    sql: &str,
    params: &[&dyn rusqlite::ToSql],
) -> rusqlite::Result<Vec<Value>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map(params, |row| row.get::<_, String>(0))?;
    let mut out = Vec::new();
    for raw in rows {
        if let Ok(value) = serde_json::from_str(&raw?) {
            out.push(value);
        }
    }
    Ok(out)
}

fn load_snapshot(
    conn: &Connection,
    thread_id: &str,
) -> rusqlite::Result<Option<(Value, Option<Value>, bool)>> {
    let thread_raw: Option<String> = conn
        .query_row(
            "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id = ?1",
            [thread_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(thread_raw) = thread_raw else {
        return Ok(None);
    };
    let Ok(thread) = serde_json::from_str::<Value>(&thread_raw) else {
        return Ok(None);
    };
    let runs = read_json_rows(
        conn,
        "SELECT payload_json FROM orchestration_v2_projection_runs
         WHERE thread_id = ?1
           AND (status IN ('preparing', 'starting', 'running', 'rolled_back')
                OR ordinal = (
                    SELECT MAX(ordinal) FROM orchestration_v2_projection_runs
                    WHERE thread_id = ?1
                      AND (status != 'cancelled' OR json_extract(payload_json, '$.startedAt') IS NOT NULL)
                ))",
        &[&thread_id],
    )?;
    let active_pt_id = thread["activeProviderThreadId"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let messages = read_json_rows(
        conn,
        "SELECT payload_json FROM orchestration_v2_projection_messages WHERE thread_id = ?1",
        &[&thread_id],
    )?;
    let provider_threads = if active_pt_id.is_empty() {
        Vec::new()
    } else {
        read_json_rows(
            conn,
            "SELECT payload_json FROM orchestration_v2_projection_provider_threads
             WHERE thread_id = ?1 AND provider_thread_id = ?2",
            &[&thread_id, &active_pt_id],
        )?
    };
    let provider_turns = if active_pt_id.is_empty() {
        Vec::new()
    } else {
        read_json_rows(
            conn,
            "SELECT payload_json FROM orchestration_v2_projection_provider_turns
             WHERE thread_id = ?1 AND provider_thread_id = ?2",
            &[&thread_id, &active_pt_id],
        )?
    };
    let runtime_requests = read_json_rows(
        conn,
        "SELECT payload_json FROM orchestration_v2_projection_runtime_requests
         WHERE thread_id = ?1 AND status = 'pending'",
        &[&thread_id],
    )?;
    let turn_items = read_json_rows(
        conn,
        "SELECT payload_json FROM orchestration_v2_projection_turn_items
         WHERE thread_id = ?1
           AND type IN ('command_execution', 'dynamic_tool', 'subagent')
           AND status IN ('pending', 'running', 'waiting')",
        &[&thread_id],
    )?;
    let context_transfers = read_json_rows(
        conn,
        "SELECT payload_json FROM orchestration_v2_projection_context_transfers
         WHERE target_thread_id = ?1 AND status = 'pending'",
        &[&thread_id],
    )?;
    let has_unsettled_capture: i64 = conn.query_row(
        "SELECT COUNT(*) FROM orchestration_v2_effect_outbox
         WHERE thread_id = ?1 AND effect_type = 'checkpoint.capture'
           AND status IN ('pending', 'running')",
        [thread_id],
        |row| row.get(0),
    )?;
    let scheduled_task_id = latest_started_or_non_cancelled_run(&runs)
        .and_then(|run| run["userMessageId"].as_str())
        .and_then(|msg_id| {
            messages
                .iter()
                .find(|m| m["id"].as_str() == Some(msg_id))
                .and_then(|m| m["scheduledTaskId"].as_str())
        });
    let scheduled_task = match scheduled_task_id {
        Some(task_id) => conn
            .query_row(
                "SELECT enabled, thread_id, thread_mode, next_run_at
                 FROM scheduled_tasks WHERE task_id = ?1",
                [task_id],
                |row| {
                    Ok(json!({
                        "id": task_id,
                        "enabled": row.get::<_, i64>(0)? != 0,
                        "threadId": row.get::<_, Option<String>>(1)?,
                        "threadMode": row.get::<_, String>(2)?,
                        "nextRunAt": row.get::<_, Option<String>>(3)?,
                    }))
                },
            )
            .optional()?,
        None => None,
    };
    let records = json!({
        "thread": thread,
        "runs": runs,
        "messages": messages,
        "providerThreads": provider_threads,
        "providerTurns": provider_turns,
        "runtimeRequests": runtime_requests,
        "turnItems": turn_items,
        "contextTransfers": context_transfers,
    });
    Ok(Some((records, scheduled_task, has_unsettled_capture > 0)))
}

fn completed_threads(notice: &CommitNotice) -> Vec<String> {
    let mut threads = Vec::new();
    for stored in &notice.events {
        if stored.event.event_type == "run.updated"
            && stored.event.payload["status"].as_str() == Some("completed")
            && !threads
                .iter()
                .any(|existing| existing == &stored.event.thread_id)
        {
            threads.push(stored.event.thread_id.clone());
        }
    }
    threads
}

fn should_dispatch_compaction(decision: &Value) -> bool {
    decision["action"].as_str() == Some("compact")
        && decision["hasNativeBackgroundWork"].as_bool() != Some(true)
}

async fn run_for_thread(state: Arc<AppState>, thread_id: String) {
    let Some(chat) = state.chat.clone() else {
        return;
    };
    loop {
        let tid = thread_id.clone();
        let writer = chat.writer.clone();
        let Ok(Ok(Ok(Some((records, task, unsettled))))) =
            tokio::task::spawn_blocking(move || writer.run(move |conn| load_snapshot(conn, &tid)))
                .await
        else {
            return;
        };
        let settings = state.settings.snapshot().settings;
        let decision = decide(&settings, &records, task.as_ref(), unsettled, now_ms());
        match decision["action"].as_str() {
            Some("sleep") => {
                let wait_ms = decision["sleepMs"].as_i64().unwrap_or(0).max(0) as u64;
                tokio::time::sleep(Duration::from_millis(wait_ms)).await;
            }
            Some("compact") => {
                if !should_dispatch_compaction(&decision) {
                    return;
                }
                let Some(run_id) = decision["runId"].as_str() else {
                    return;
                };
                let command = dispatch_command(&thread_id, run_id);
                let _ = chat.engine.dispatch(command);
                return;
            }
            _ => return,
        }
    }
}

/// Starts the in-memory idle compaction listener. Timers live in memory, so a
/// restart skips compactions that were still waiting.
pub fn start(state: &Arc<AppState>) {
    let Some(chat) = &state.chat else {
        return;
    };
    let mut commits = chat.writer.subscribe_commits();
    let server = Arc::downgrade(state);
    let timers: Arc<Mutex<HashMap<String, AbortHandle>>> = Arc::new(Mutex::new(HashMap::new()));
    tokio::spawn(async move {
        loop {
            let notice = match commits.recv().await {
                Ok(notice) => notice,
                Err(RecvError::Lagged(skipped)) => {
                    eprintln!("idle compaction missed {skipped} commit notices due to lag");
                    continue;
                }
                Err(RecvError::Closed) => return,
            };
            let Some(state) = server.upgrade() else {
                return;
            };
            for thread_id in completed_threads(&notice) {
                let handle = tokio::spawn(run_for_thread(Arc::clone(&state), thread_id.clone()))
                    .abort_handle();
                if let Ok(mut map) = timers.lock()
                    && let Some(prev) = map.insert(thread_id, handle)
                {
                    prev.abort();
                }
            }
        }
    });
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn load_snapshot_skips_unstarted_cancelled_latest_run() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE orchestration_v2_projection_threads (thread_id TEXT PRIMARY KEY, payload_json TEXT NOT NULL);
             CREATE TABLE orchestration_v2_projection_runs (thread_id TEXT NOT NULL, ordinal INTEGER NOT NULL, status TEXT NOT NULL, payload_json TEXT NOT NULL);
             CREATE TABLE orchestration_v2_projection_messages (thread_id TEXT NOT NULL, payload_json TEXT NOT NULL);
             CREATE TABLE orchestration_v2_projection_provider_threads (thread_id TEXT NOT NULL, provider_thread_id TEXT NOT NULL, payload_json TEXT NOT NULL);
             CREATE TABLE orchestration_v2_projection_provider_turns (thread_id TEXT NOT NULL, provider_thread_id TEXT NOT NULL, payload_json TEXT NOT NULL);
             CREATE TABLE orchestration_v2_projection_runtime_requests (thread_id TEXT NOT NULL, status TEXT NOT NULL, payload_json TEXT NOT NULL);
             CREATE TABLE orchestration_v2_projection_turn_items (thread_id TEXT NOT NULL, type TEXT NOT NULL, status TEXT NOT NULL, payload_json TEXT NOT NULL);
             CREATE TABLE orchestration_v2_projection_context_transfers (target_thread_id TEXT NOT NULL, status TEXT NOT NULL, payload_json TEXT NOT NULL);
             CREATE TABLE orchestration_v2_effect_outbox (thread_id TEXT NOT NULL, effect_type TEXT NOT NULL, status TEXT NOT NULL);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO orchestration_v2_projection_threads VALUES (?1, ?2)",
            [
                "thread-1",
                r#"{"id":"thread-1","activeProviderThreadId":"pt-1"}"#,
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO orchestration_v2_projection_runs VALUES (?1, 1, 'completed', ?2)",
            [
                "thread-1",
                r#"{"id":"run-1","ordinal":1,"status":"completed","startedAt":"2026-12-30T10:00:00Z","completedAt":"2026-12-30T10:01:00Z","userMessageId":"msg-1"}"#,
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO orchestration_v2_projection_runs VALUES (?1, 2, 'cancelled', ?2)",
            [
                "thread-1",
                r#"{"id":"run-2","ordinal":2,"status":"cancelled","startedAt":null,"completedAt":"2026-12-30T10:02:00Z","userMessageId":"msg-2"}"#,
            ],
        )
        .unwrap();
        let (records, _, _) = load_snapshot(&conn, "thread-1").unwrap().unwrap();
        let runs = records["runs"].as_array().unwrap();
        let latest = latest_started_or_non_cancelled_run(runs);
        assert_eq!(
            latest.and_then(|r| r["id"].as_str()),
            Some("run-1"),
            "unstarted cancelled run at max ordinal must not hide the preceding completed run"
        );
    }

    #[test]
    fn dispatch_command_matches_node_shape() {
        let cmd = dispatch_command("thread-1", "run-2");
        assert_eq!(cmd["type"], "message.dispatch");
        assert_eq!(cmd["commandId"], "server:idle-compact:thread-1:run-2");
        assert_eq!(cmd["messageId"], "idle-compact:thread-1:run-2");
        assert_eq!(cmd["text"], "/compact");
        assert_eq!(cmd["createdBy"], "agent");
        assert_eq!(cmd["creationSource"], "server");
        assert_eq!(cmd["idleCompaction"], "beforeCacheExpires");
        assert_eq!(cmd["dispatchMode"]["type"], "start_immediately");
    }

    #[test]
    fn skips_dispatch_when_native_background_work_is_pending() {
        assert!(should_dispatch_compaction(&json!({
            "action": "compact",
            "hasNativeBackgroundWork": false,
        })));
        assert!(!should_dispatch_compaction(&json!({
            "action": "compact",
            "hasNativeBackgroundWork": true,
        })));
        assert!(!should_dispatch_compaction(&json!({
            "action": "skip",
            "hasNativeBackgroundWork": false,
        })));
    }
}
