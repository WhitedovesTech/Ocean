//! Runs a command script through the Rust orchestrator on a database, for
//! `scripts/rust-compare/compare-orchestrator.ts`.
//!
//! Usage: orchestrator_probe <database> <script.json>. Prints one result per step.

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use ocean_orchestrator::{
    Ceiling, DispatchModes, Ids, PendingEffect, PendingEvent, Plan, ProviderInfo, Providers,
    Settings,
};
use ocean_server::{
    orchestrator::{Host, dispatch, ingest, react},
    writer::WriterHandle,
};
use serde_json::{Value, json};

/// The counter the comparison also gives Node, so both allocate the same ids.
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

#[derive(Clone)]
struct FixedProviders(HashMap<String, ProviderInfo>);

impl Providers for FixedProviders {
    fn get(&self, instance_id: &str) -> Option<ProviderInfo> {
        self.0.get(instance_id).cloned()
    }
}

fn text(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn event(value: &Value) -> PendingEvent {
    let optional = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_string);
    PendingEvent {
        event_id: text(value, "id"),
        thread_id: text(value, "threadId"),
        event_type: text(value, "type"),
        occurred_at: text(value, "occurredAt"),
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
        effect_id: text(value, "id"),
        command_id: text(value, "commandId"),
        thread_id: text(value, "threadId"),
        effect_type: text(&value["request"], "type"),
        payload: value["request"].clone(),
        available_at: None,
    }
}

fn run() -> Result<Value, String> {
    let mut args = std::env::args().skip(1);
    let database = PathBuf::from(args.next().ok_or("missing database path")?);
    let script = args.next().ok_or("missing script path")?;
    let script: Value =
        serde_json::from_str(&std::fs::read_to_string(script).map_err(|error| error.to_string())?)
            .map_err(|error| error.to_string())?;
    let providers = FixedProviders(
        script["providers"]
            .as_object()
            .ok_or("missing providers")?
            .iter()
            .map(|(id, info)| {
                (
                    id.clone(),
                    ProviderInfo {
                        driver: text(info, "driver"),
                        continuation_key: format!("{}:{id}", text(info, "driver")),
                        enabled: true,
                        capabilities: info["capabilities"].clone(),
                    },
                )
            })
            .collect(),
    );
    let reader = rusqlite::Connection::open(&database).map_err(|error| error.to_string())?;
    let writer = WriterHandle::open_without_owner_lock_for_test(database)
        .map_err(|error| error.to_string())?;
    let host = Arc::new(Mutex::new(Host {
        now_ms: 0,
        ids: Box::new(CountingIds(0)),
        providers: Box::new(providers),
        settings: Settings {
            thread_groups_enabled: script["threadGroupsEnabled"] == json!(true),
            ceiling: script["ceiling"].as_object().map(|ceiling| Ceiling {
                organization: text(&script["ceiling"], "organization"),
                max_runtime_mode: ceiling["maxRuntimeMode"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
            }),
            provider_instances: script["providerInstances"].clone(),
            project_overrides: script["projectSettingsOverrides"].clone(),
            agent_feedback: String::new(),
            auto_settle: script["autoSettle"].clone(),
            handoff_token_cap: None,
        },
        caller_limit: None,
        live_sessions: Vec::new(),
    }));
    let mut results = Vec::new();
    for step in script["steps"].as_array().ok_or("missing steps")? {
        let now_ms = step["now"].as_i64().ok_or("step without a time")?;
        match host.lock() {
            Ok(mut host) => {
                host.now_ms = now_ms;
                host.caller_limit = step["limit"].as_object().map(|_| DispatchModes {
                    runtime_mode: text(&step["limit"], "runtimeMode"),
                    interaction_mode: text(&step["limit"], "interactionMode"),
                });
            }
            Err(_) => return Err("poisoned host".to_string()),
        }
        let result = if let Some(command) = step.get("command") {
            match dispatch(&writer, &reader, command.clone(), &host) {
                Ok(outcome) => json!({ "ok": true, "replayed": outcome.replayed }),
                Err(error) => json!({ "error": error.to_string() }),
            }
        } else if let Some(input) = step.get("ingest") {
            let ingested = ingest(&writer, &reader, input, &host)
                .and_then(|events| react(&writer, &reader, &events, &host));
            match ingested {
                Ok(()) => json!({ "ok": true, "replayed": false }),
                Err(error) => json!({ "error": error.to_string() }),
            }
        } else {
            let list = |key: &str| step["write"][key].as_array().cloned().unwrap_or_default();
            let written = writer.write(
                Plan {
                    events: list("events").iter().map(event).collect(),
                    effects: list("effects").iter().map(effect).collect(),
                    ..Plan::default()
                },
                ocean_orchestrator::time::format_iso_ms(now_ms),
            );
            match written {
                Ok(()) => json!({ "ok": true, "replayed": false }),
                Err(error) => json!({ "error": error.to_string() }),
            }
        };
        results.push(result);
    }
    writer.shutdown();
    Ok(json!(results))
}

fn main() {
    match run() {
        Ok(results) => println!("{results}"),
        Err(error) => {
            eprintln!("orchestrator_probe: {error}");
            std::process::exit(1);
        }
    }
}
