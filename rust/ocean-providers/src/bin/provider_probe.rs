#![forbid(unsafe_code)]

#[path = "provider_probe/live.rs"]
mod live_driver;
#[path = "provider_probe/measure.rs"]
mod measure;

use std::{error::Error, path::PathBuf};

use ocean_providers::live::codex_audio;
use ocean_providers::{
    ClaudeExactEmitter, CodexExactEmitter, HostScript, ReplayTranscript, WarningLog,
    claude_catalog::{ClaudeCatalog, with_effort_prefix},
    claude_skills::{self, Search},
    live::Environment,
};
use serde_json::{Value, json};

/// What each file in `folder` is judged to be: `name -> [is audio, decoded]`.
fn audio(folder: &str) -> Result<(), Box<dyn std::error::Error>> {
    let mut judged = serde_json::Map::new();
    for entry in std::fs::read_dir(folder)? {
        let path = entry?.path();
        let bytes = std::fs::read(&path)?;
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let extension = codex_audio::EXTENSIONS
            .iter()
            .find(|extension| name.ends_with(*extension))
            .copied()
            .unwrap_or_default();
        let is_audio = codex_audio::is_audio(&bytes, extension);
        let decoded = codex_audio::decoded_bytes(&bytes, extension);
        judged.insert(name.into_owned(), json!([is_audio, decoded]));
    }
    println!("{}", serde_json::Value::Object(judged));
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first().map(String::as_str) else {
        return Err(
            "Usage: provider_probe <replay|replay-exact|live|measure|catalog|skills|audio> <args...>"
                .into(),
        );
    };
    match cmd {
        "live" => live_driver::run(&args[1..]),
        "measure" => measure::run(&args[1..]),
        "catalog" => catalog(args.get(1).ok_or("Missing the cases file")?),
        "skills" => skills(args.get(1).ok_or("Missing the cases file")?),
        "audio" => audio(args.get(1).ok_or("Missing the files folder")?),
        "replay" => {
            let path = PathBuf::from(args.get(1).ok_or("Missing transcript path")?);
            let warnings = WarningLog::new();
            let transcript = ReplayTranscript::from_file(&path)?;
            let events = transcript.replay_normalized(&warnings)?;
            println!(
                "{}",
                json!({
                    "provider": transcript.header.provider,
                    "protocol": transcript.header.protocol,
                    "scenario": transcript.header.scenario,
                    "eventCount": events.len(),
                    "events": events,
                    "warnings": warnings.snapshot(),
                })
            );
            Ok(())
        }
        "replay-exact" => {
            let path = PathBuf::from(args.get(1).ok_or("Missing transcript path")?);
            let transcript = ReplayTranscript::from_file(&path)?;
            let host = match args.get(2) {
                Some(path) => HostScript::from_json(&std::fs::read_to_string(path)?)?,
                None => HostScript::default(),
            };
            let (events, warnings) = match transcript.header.provider.as_str() {
                "codex" => {
                    let mut emitter = CodexExactEmitter::new(&transcript, host);
                    let events = emitter.replay_exact(&transcript);
                    (events, emitter.warnings().to_vec())
                }
                "claudeAgent" => {
                    let mut emitter = ClaudeExactEmitter::new(&transcript, host);
                    let events = emitter.replay_exact(&transcript);
                    (events, emitter.warnings().to_vec())
                }
                other => return Err(format!("Unsupported exact provider: {other}").into()),
            };
            println!(
                "{}",
                json!({
                    "provider": transcript.header.provider,
                    "protocol": transcript.header.protocol,
                    "scenario": transcript.header.scenario,
                    "eventCount": events.len(),
                    "events": events,
                    "warnings": warnings,
                })
            );
            Ok(())
        }
        other => Err(format!("Unknown subcommand: {other}").into()),
    }
}

/// Compiles model selections and prompts, for comparing with Node.
fn catalog(cases: &str) -> Result<(), Box<dyn Error>> {
    let cases: Value = serde_json::from_str(&std::fs::read_to_string(cases)?)?;
    let catalog = ClaudeCatalog::bundled()
        .with_custom_models(&cases["customModels"])
        .with_routes(&cases["reportedModels"]);
    let compiled: Vec<Value> = cases["selections"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|selection| {
            let model = catalog.compile(selection);
            json!({
                "apiModelId": model.api_model_id,
                "effort": model.effort,
                "promptEffort": model.prompt_effort,
                "settings": model.settings,
                "pinnedAlias": model.pinned_alias,
                "contextWindow": catalog.context_window(selection),
            })
        })
        .collect();
    let prompts: Vec<String> = cases["prompts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|prompt| with_effort_prefix(prompt, Some("ultrathink")))
        .collect();
    println!("{}", json!({ "compiled": compiled, "prompts": prompts }));
    Ok(())
}

/// Finds the skills and plans dispatches, for comparing with Node.
fn skills(cases: &str) -> Result<(), Box<dyn Error>> {
    let cases: Value = serde_json::from_str(&std::fs::read_to_string(cases)?)?;
    let text = |name: &str| cases[name].as_str().unwrap_or_default();
    let environment: Environment = cases["environment"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(name, value)| Some((name.clone(), value.as_str()?.to_string())))
        .collect();
    let search = Search {
        home_path: text("homePath"),
        launch_args: text("launchArgs"),
        cwd: cases["cwd"].as_str(),
        environment: &environment,
        home: text("home"),
    };
    let found: Vec<Value> = claude_skills::discover(search)
        .into_iter()
        .map(|skill| {
            let mut out = json!({
                "name": skill.name,
                "path": skill.path,
                "enabled": skill.enabled,
                "scope": skill.scope,
            });
            if let Some(description) = skill.description {
                out["description"] = json!(description);
            }
            if skill.user_invocation_only {
                out["userInvocationOnly"] = json!(true);
            }
            if !skill.user_invocable {
                out["userInvocable"] = json!(false);
            }
            out
        })
        .collect();
    let invocable = claude_skills::invocable(search);
    let plans: Vec<Value> = cases["prompts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|prompt| {
            let plan = claude_skills::plan_dispatch(prompt, &invocable, 0).map(|plan| {
                let mut out = json!({ "commandText": plan.command });
                if let Some(leading) = plan.leading {
                    out["leadingText"] = json!(leading);
                }
                out
            });
            json!({ "mention": claude_skills::has_mention(prompt), "plan": plan })
        })
        .collect();
    println!("{}", json!({ "skills": found, "plans": plans }));
    Ok(())
}
