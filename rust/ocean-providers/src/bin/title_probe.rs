//! Test probe for `scripts/rust-compare/compare-titles.ts`: writes a title for
//! each case with the Rust adapters, and formats conversations for a retitle.
//!
//! Usage: title_probe <cases.json>

#![forbid(unsafe_code)]

use std::{collections::HashMap, path::PathBuf};

use ocean_providers::{
    live::{Hooks, LiveAdapter, ProviderConfig, ProviderInstance, ProviderKind},
    title_context,
};
use serde_json::{Value, json};

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_string()
}

async fn answer(case: &Value) -> Value {
    if let Some(messages) = case["messages"].as_array() {
        let (message, attachments) = title_context(messages);
        return json!({ "message": message, "attachments": attachments });
    }
    let environment = |name: &str| {
        case[name]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(name, value)| (name.clone(), text(value)))
    };
    let kind = if case["driver"] == "claudeAgent" {
        ProviderKind::Claude
    } else {
        ProviderKind::Codex
    };
    let config = ProviderConfig {
        kind,
        instance_id: text(&case["request"]["modelSelection"]["instanceId"]),
        binary_path: text(&case["binaryPath"]),
        launch_args: text(&case["launchArgs"]),
        home_path: String::new(),
        host_environment: environment("environment").collect(),
        instance_environment: Vec::new(),
        attachments_dir: PathBuf::from(text(&case["attachmentsDir"])),
        server_cwd: PathBuf::from(text(&case["request"]["cwd"])),
        client_version: "0.0.0".to_string(),
        model_aliases: HashMap::new(),
        settings: Value::Null,
    };
    let adapter = ProviderInstance::new(config, Hooks::default());
    match adapter.generate_title(&case["request"]).await {
        Ok(title) => json!({ "title": title }),
        Err(error) => json!({ "error": error.to_string() }),
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::process::ExitCode {
    let cases = std::env::args()
        .nth(1)
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|contents| serde_json::from_str::<Value>(&contents).ok());
    let Some(Value::Array(cases)) = cases else {
        eprintln!("title_probe: expected a file holding a list of cases");
        return std::process::ExitCode::FAILURE;
    };
    let mut answers = Vec::new();
    for case in &cases {
        answers.push(answer(case).await);
    }
    println!("{}", Value::Array(answers));
    std::process::ExitCode::SUCCESS
}
