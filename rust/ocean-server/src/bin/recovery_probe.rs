//! Test probe for `scripts/rust-compare/compare-recovery.ts`: starts again on a
//! database a dead server left, as the server does: recovery, then each
//! restart continuation it queued.
//!
//! Usage: recovery_probe <database> <cases.json>

#![forbid(unsafe_code)]

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

use ocean_orchestrator::{
    Continuation, Ids, ProviderInfo, Providers, Settings, Trigger, restart_continuation,
};
use ocean_server::{
    orchestrator::{DispatchError, Host, SqlState, dispatch, recovery::recover},
    writer::WriterHandle,
};
use rusqlite::{Connection, params};
use serde_json::{Value, json};

/// The counter Node's side of the harness also runs.
struct CountingIds(u64);

impl CountingIds {
    fn next(&mut self, version: char) -> String {
        self.0 += 1;
        format!("00000000-0000-{version}000-8000-{:012x}", self.0)
    }
}

impl Ids for CountingIds {
    fn uuid_v4(&mut self) -> String {
        self.next('4')
    }

    fn uuid_v7(&mut self) -> String {
        self.next('7')
    }
}

struct FixedProviders(Vec<(String, ProviderInfo)>);

impl Providers for FixedProviders {
    fn get(&self, instance_id: &str) -> Option<ProviderInfo> {
        self.0
            .iter()
            .find(|(id, _)| id == instance_id)
            .map(|(_, info)| info.clone())
    }
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn run_case(case: &Value, providers: &Value) -> Result<(), String> {
    let database = PathBuf::from(text(case, "database"));
    let continue_threads = case["continue"] == json!(true);
    let now_ms = case["now"].as_i64().ok_or("missing time")?;
    let providers = FixedProviders(
        providers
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
    let reader = Connection::open(&database).map_err(|e| e.to_string())?;
    let writer =
        WriterHandle::open_without_owner_lock_for_test(database).map_err(|e| e.to_string())?;
    let host = Arc::new(Mutex::new(Host {
        now_ms,
        ids: Box::new(CountingIds(0)),
        providers: Box::new(providers),
        settings: Settings::default(),
        caller_limit: None,
        live_sessions: Vec::new(),
    }));
    let fixed = now_ms;
    recover(
        &writer,
        &reader,
        Trigger::Startup,
        &|_| continue_threads,
        &|| fixed,
        &host,
    )
    .map_err(|e| e.to_string())?;

    // The effect worker runs the continuations.
    let continuations: Vec<(String, String, String)> = {
        let mut statement = reader
            .prepare(
                "SELECT effect_id, thread_id, payload_json FROM orchestration_v2_effect_outbox
                 WHERE effect_type = 'provider-runtime.continue' AND status = 'pending'
                 ORDER BY created_at, effect_id",
            )
            .map_err(|e| e.to_string())?;
        statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .map_err(|e| e.to_string())?
            .collect::<Result<_, _>>()
            .map_err(|e| e.to_string())?
    };
    for (effect_id, thread_id, payload) in continuations {
        let request: Value = serde_json::from_str(&payload).map_err(|e| e.to_string())?;
        let command = {
            let mut host = host.lock().map_err(|_| "poisoned host")?;
            let env = host.env();
            restart_continuation(
                &SqlState(&reader),
                &Continuation {
                    thread_id: &thread_id,
                    source_run_id: text(&request, "sourceRunId"),
                    process_loss_count: request["processLossCount"].as_i64(),
                    provider_exit: text(&request, "cause") == "provider_exit",
                    enabled: continue_threads,
                },
                &env,
            )
            .map_err(|e| e.to_string())?
        };
        if let Some(command) = command {
            match dispatch(&writer, &reader, command, &host) {
                Ok(_) | Err(DispatchError::Rejected(_) | DispatchError::Unrecorded(_)) => {}
                Err(error) => return Err(error.to_string()),
            }
        }
        reader
            .execute(
                "UPDATE orchestration_v2_effect_outbox SET status = 'succeeded'
                 WHERE effect_id = ?1",
                params![effect_id],
            )
            .map_err(|e| e.to_string())?;
    }
    writer.shutdown();
    Ok(())
}

fn run() -> Result<Value, String> {
    let path = std::env::args().nth(1).ok_or("missing cases path")?;
    let input: Value =
        serde_json::from_str(&std::fs::read_to_string(path).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
    Ok(Value::Array(
        input["cases"]
            .as_array()
            .ok_or("missing cases")?
            .iter()
            .map(|case| match run_case(case, &input["providers"]) {
                Ok(()) => Value::Null,
                Err(error) => json!(error),
            })
            .collect(),
    ))
}

fn main() -> std::process::ExitCode {
    match run() {
        Ok(output) => {
            println!("{output}");
            std::process::ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("recovery_probe: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}
