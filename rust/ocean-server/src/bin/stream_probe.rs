//! Test probe for `scripts/rust-compare/compare-streaming.ts`: runs the
//! streaming filter, the usage checkpoints or the event routing over made-up
//! steps and prints what each step gave.
//!
//! Usage: stream_probe <cases.json>

#![forbid(unsafe_code)]

use ocean_orchestrator::{RouteIdentity, Routing, StreamingFilter, UsageCheckpoints};
use serde_json::{Value, json};

fn run_case(case: &Value) -> Value {
    let mut results = Vec::new();
    let steps = case["steps"].as_array().cloned().unwrap_or_default();
    if case["kind"] == "route" {
        let text = |value: &Value, key: &str| value[key].as_str().unwrap_or_default().to_string();
        let list = |key: &str| -> Vec<String> {
            case[key]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        };
        let identity = RouteIdentity {
            thread_id: text(&case["identity"], "threadId"),
            run_id: text(&case["identity"], "runId"),
            attempt_id: text(&case["identity"], "attemptId"),
            provider_thread_id: text(&case["identity"], "providerThreadId"),
        };
        let inherited: Vec<(String, String)> = case["inherited"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|item| (text(item, "id"), text(item, "runId")))
            .collect();
        let mut routing = Routing::new(
            &identity,
            case["providerTurnId"].as_str(),
            &list("relatedThreads"),
            &list("relatedProviderThreads"),
            &inherited,
        );
        for step in steps {
            let accepted = routing.take(&identity, &step["event"]);
            results.push(json!(accepted));
        }
    } else if case["kind"] == "usage" {
        let mut usage = UsageCheckpoints::default();
        for step in steps {
            let now = step["now"].as_i64().unwrap_or(0);
            let result = if step["take"] == true {
                json!({ "flush": usage.take_due(now) })
            } else if step["finish"] == true {
                json!({ "flush": usage.finish() })
            } else {
                let immediate = step["immediate"] == true;
                let (flush, hold) = usage.offer(&step["event"], now, immediate);
                json!({ "flush": flush, "hold": hold })
            };
            results.push(json!({ "result": result, "due": usage.due_at() }));
        }
    } else {
        let mut filter = StreamingFilter::new(case["mode"].as_str().unwrap_or("paragraph"));
        for step in steps {
            let now = step["now"].as_i64().unwrap_or(0);
            let result = if step["take"] == true {
                json!(filter.take_due(now))
            } else {
                json!(filter.filter(&step["event"], now))
            };
            results.push(json!({ "result": result, "due": filter.next_due() }));
        }
    }
    Value::Array(results)
}

fn run() -> Result<Value, String> {
    let path = std::env::args().nth(1).ok_or("missing cases path")?;
    let cases: Value =
        serde_json::from_str(&std::fs::read_to_string(path).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
    Ok(Value::Array(
        cases
            .as_array()
            .ok_or("cases are not a list")?
            .iter()
            .map(run_case)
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
            eprintln!("stream_probe: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}
