//! Runs an effect-outbox operation script for `compare-effects.ts` and reports
//! each result with the outbox rows after it.

use std::{
    collections::HashMap,
    error::Error,
    io::Read,
    sync::{
        Arc, Mutex,
        atomic::{AtomicI64, Ordering},
    },
};

use ocean_server::{
    effect_outbox::{self as outbox, ClaimOptions, DelegateFilter, Effect, Lane, NewEffect},
    effect_worker::{EffectWorker, Execution, ExecutionError, Executor},
};
use rusqlite::{Connection, types::ValueRef};
use serde_json::{Map, Value, json};

/// Outcomes the script gave each effect, taken one per execution.
#[derive(Clone, Default)]
struct Scripted {
    outcomes: Arc<Mutex<HashMap<String, Vec<String>>>>,
}

impl Executor for Scripted {
    fn unsupported(&self, _effect_type: &str) -> Option<&'static str> {
        None
    }

    fn execute(&self, effect: Effect, _will_retry: bool) -> Execution {
        let outcome = self
            .outcomes
            .lock()
            .ok()
            .and_then(|mut map| {
                let queue = map.get_mut(&effect.effect_id)?;
                (!queue.is_empty()).then(|| queue.remove(0))
            })
            .unwrap_or_else(|| "ok".to_string());
        Box::pin(async move {
            if outcome == "ok" {
                return Ok(());
            }
            if outcome == "hang" {
                std::future::pending::<()>().await;
            }
            let (kind, message) = outcome.split_once(':').unwrap_or(("fail", &outcome));
            Err(ExecutionError {
                message: message.to_string(),
                cannot_settle_run: kind == "gone",
            })
        })
    }
}

fn dump(conn: &Connection) -> rusqlite::Result<Value> {
    let mut statement =
        conn.prepare("SELECT * FROM orchestration_v2_effect_outbox ORDER BY rowid")?;
    let names: Vec<String> = statement
        .column_names()
        .into_iter()
        .map(str::to_string)
        .collect();
    let rows = statement
        .query_map([], |row| {
            let mut object = Map::new();
            for (index, name) in names.iter().enumerate() {
                let value = match row.get_ref(index)? {
                    ValueRef::Integer(number) => json!(number),
                    ValueRef::Text(text) => json!(String::from_utf8_lossy(text)),
                    _ => Value::Null,
                };
                object.insert(name.clone(), value);
            }
            Ok(Value::Object(object))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(Value::Array(rows))
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item.as_str().map(str::to_string))
        .collect()
}

fn claim_options(op: &Value) -> ClaimOptions {
    let delegate_filter = match &op["delegateFilter"] {
        Value::String(_) => DelegateFilter::Foreground,
        Value::Array(pairs) => DelegateFilter::Blocked(
            pairs
                .iter()
                .map(|pair| {
                    (
                        pair[0].as_str().unwrap_or_default().to_string(),
                        pair[1].as_str().map(str::to_string),
                    )
                })
                .collect(),
        ),
        _ => DelegateFilter::None,
    };
    ClaimOptions {
        lane: op["lane"].as_str().and_then(Lane::from_name),
        delegate_filter,
        exclude_restart_continuations: op["excludeRestartContinuations"] == true,
        unsupported: Vec::new(),
    }
}

pub fn run(db: &str) -> Result<(), Box<dyn Error>> {
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input)?;
    let ops: Vec<Value> = serde_json::from_str(&input)?;
    let conn = Connection::open(db)?;
    let clock = Arc::new(AtomicI64::new(0));
    let script = Scripted::default();
    let now = Arc::clone(&clock);
    let worker = EffectWorker::new(
        Connection::open(db)?,
        script.clone(),
        "compare-worker",
        Arc::new(move || now.load(Ordering::SeqCst)),
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let mut results = Vec::new();
    for op in &ops {
        let now_ms = clock.load(Ordering::SeqCst);
        let text = |key: &str| op[key].as_str().unwrap_or_default();
        let worker_id = "compare-worker";
        let result = match text("op") {
            "now" => {
                clock.store(op["ms"].as_i64().unwrap_or(0), Ordering::SeqCst);
                Value::Null
            }
            "sql" => {
                conn.execute_batch(text("sql"))?;
                Value::Null
            }
            "enqueue" => {
                let effects: Vec<NewEffect> = op["effects"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|effect| NewEffect {
                        effect_id: effect["id"].as_str().unwrap_or_default().to_string(),
                        command_id: effect["commandId"].as_str().unwrap_or_default().to_string(),
                        thread_id: effect["threadId"].as_str().unwrap_or_default().to_string(),
                        payload: effect["request"].clone(),
                        available_at_ms: effect["availableAtMs"].as_i64(),
                    })
                    .collect();
                outbox::enqueue(&conn, &effects, now_ms)?;
                Value::Null
            }
            "claim" => json!(
                outbox::claim_next(&conn, worker_id, &claim_options(op), now_ms)?
                    .map(|effect| effect.effect_id)
            ),
            "nextClaimableAt" => json!(outbox::next_claimable_at(&conn, &claim_options(op))?),
            "succeed" => json!(outbox::succeed(&conn, text("id"), worker_id, now_ms)?),
            "retry" => json!(outbox::retry(
                &conn,
                text("id"),
                worker_id,
                text("error"),
                op["delayMs"].as_i64().unwrap_or(0),
                now_ms
            )?),
            "fail" => json!(outbox::fail(
                &conn,
                text("id"),
                worker_id,
                text("error"),
                now_ms
            )?),
            "cancel" => {
                let mut ids = outbox::cancel_unsettled(
                    &conn,
                    &strings(&op["threadIds"]),
                    &strings(&op["types"]),
                    text("reason"),
                    now_ms,
                )?;
                ids.sort();
                json!(ids)
            }
            "reconcile" => {
                let done = outbox::reconcile_after_process_loss(&conn, now_ms)?;
                json!({ "requeued": done.requeued, "cancelled": done.cancelled })
            }
            "resendWaiting" => json!(outbox::set_resend_waiting(
                &conn,
                text("id"),
                worker_id,
                op["waiting"] == true
            )?),
            "prune" => json!(outbox::prune_settled(&conn, now_ms)?),
            "run" | "runCancel" => {
                if let Some(map) = op["outcomes"].as_object()
                    && let Ok(mut outcomes) = script.outcomes.lock()
                {
                    for (id, list) in map {
                        outcomes.insert(id.clone(), strings(list));
                    }
                }
                let lane = op["lane"].as_str().and_then(Lane::from_name);
                let cancel = text("op") == "runCancel";
                let ran = runtime.block_on(async {
                    let running = {
                        let worker = worker.clone();
                        tokio::spawn(
                            async move { worker.run_once(lane, DelegateFilter::None).await },
                        )
                    };
                    if cancel {
                        // The spawned run claims and starts hanging first.
                        for _ in 0..8 {
                            tokio::task::yield_now().await;
                        }
                        let _ = worker.cancel_unsettled(
                            &strings(&op["threadIds"]),
                            &strings(&op["types"]),
                            text("reason"),
                        );
                    }
                    running.await
                })?;
                json!(ran?)
            }
            other => return Err(format!("Unknown effect op: {other}").into()),
        };
        results.push(json!({ "result": result, "rows": dump(&conn)? }));
    }
    println!("{}", Value::Array(results));
    Ok(())
}
