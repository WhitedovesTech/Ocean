//! What `compare-effects.ts` cannot cover: the daemon with a hung effect, and
//! types this server has no executor for.

use ocean_server::{
    effect_outbox::{self as outbox, Effect, NewEffect},
    effect_worker::{EffectWorker, Execution, Executor, system_clock},
};
use rusqlite::Connection;
use serde_json::json;
use tokio::sync::mpsc;

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// The next effect the executor started; fails instead of hanging the run.
async fn next(starts: &mut mpsc::UnboundedReceiver<String>) -> Result<String, String> {
    tokio::time::timeout(std::time::Duration::from_secs(10), starts.recv())
        .await
        .map_err(|_| "no effect started within 10s".to_string())?
        .ok_or_else(|| "executor closed".to_string())
}

struct Recording {
    started: mpsc::UnboundedSender<String>,
}

impl Executor for Recording {
    fn unsupported(&self, effect_type: &str) -> Option<&'static str> {
        (effect_type == "provider-turn.start").then_some("no provider sessions yet")
    }

    fn execute(&self, effect: Effect, _will_retry: bool) -> Execution {
        let _ = self.started.send(effect.effect_id.clone());
        Box::pin(async move {
            if effect.effect_id == "hung" {
                std::future::pending::<()>().await;
            }
            Ok(())
        })
    }
}

fn effect(id: &str, thread: &str, effect_type: &str) -> NewEffect {
    NewEffect {
        effect_id: id.to_string(),
        command_id: format!("command:{id}"),
        thread_id: thread.to_string(),
        payload: json!({ "type": effect_type, "runId": "run:1", "scopeId": "scope:1" }),
        available_at_ms: None,
    }
}

#[tokio::test]
async fn hung_and_unsupported_effects_hold_back_only_their_own_thread() -> TestResult {
    let dir = std::env::temp_dir().join(format!("ocean-effect-worker-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("effects.sqlite");
    let conn = Connection::open(&path)?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         CREATE TABLE orchestration_v2_effect_outbox (
           effect_id TEXT PRIMARY KEY, command_id TEXT NOT NULL, thread_id TEXT NOT NULL,
           effect_type TEXT NOT NULL, payload_json TEXT NOT NULL, status TEXT NOT NULL,
           attempt_count INTEGER NOT NULL, available_at TEXT NOT NULL, lease_owner TEXT,
           lease_expires_at TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
           completed_at TEXT, last_error TEXT);",
    )?;
    outbox::enqueue(
        &conn,
        &[
            effect("hung", "thread:hung", "checkpoint.capture"),
            effect("behind-hung", "thread:hung", "terminal.cleanup"),
            effect("unsupported", "thread:blocked", "provider-turn.start"),
            effect("behind-unsupported", "thread:blocked", "terminal.cleanup"),
            effect("free-1", "thread:free", "checkpoint.capture"),
            effect("free-2", "thread:free", "terminal.cleanup"),
        ],
        system_clock()(),
    )?;

    let (started, mut starts) = mpsc::unbounded_channel();
    let worker = EffectWorker::new(
        Connection::open(&path)?,
        Recording { started },
        "worker",
        system_clock(),
    );
    let daemon = tokio::spawn({
        let worker = worker.clone();
        async move { worker.run_daemon().await }
    });

    let mut ran = Vec::new();
    while ran.len() < 3 {
        ran.push(
            next(&mut starts)
                .await
                .map_err(|error| format!("{error}; ran {ran:?}"))?,
        );
    }
    ran.sort();
    assert_eq!(ran, ["free-1", "free-2", "hung"]);
    let waiting = worker.waiting()?;
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].0.effect_id, "unsupported");
    assert_eq!(waiting[0].1, "no provider sessions yet");

    // Cancelling the hung effect frees what waited behind it.
    worker.cancel_unsettled(
        &["thread:hung".to_string()],
        &["checkpoint.capture".to_string()],
        "stopped",
    )?;
    assert_eq!(next(&mut starts).await?, "behind-hung");

    daemon.abort();
    let status = |id: &str| -> Result<String, Box<dyn std::error::Error>> {
        Ok(outbox::get(&conn, id)?.ok_or("missing effect")?.status)
    };
    assert_eq!(status("hung")?, "cancelled");
    assert_eq!(status("unsupported")?, "pending");
    assert_eq!(status("behind-unsupported")?, "pending");
    drop(conn);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
