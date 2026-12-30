//! A stand-in for a provider program in the status comparisons: it prints a
//! version, and answers `codex app-server` requests or Claude control requests
//! from a scenario.
//!
//! Beside the program, `<name>.scenario.json` says what to answer, and
//! `<name>.log.jsonl` receives how it was started and every line it read.

#![forbid(unsafe_code)]

use std::{
    env,
    fs::OpenOptions,
    io::{BufRead, Write},
    path::Path,
    process::ExitCode,
};

use serde_json::{Map, Value, json};

/// The variables that say where a program keeps its login and how it was told to run.
const LOGGED: [&str; 12] = [
    "HOME",
    "USERPROFILE",
    "CODEX_HOME",
    "CODEX_SQLITE_HOME",
    "CODEX_INTERNAL_ORIGINATOR_OVERRIDE",
    "CLAUDE_CONFIG_DIR",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_AUTO_CONNECT_IDE",
    "CLAUDE_CODE_IDE_SKIP_AUTO_INSTALL",
    "ENABLE_CLAUDEAI_MCP_SERVERS",
    "MISE_OFFLINE",
    "FAKE_MARKER",
];

fn log(path: &Path, entry: &Value) {
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        // One write, so two stand-ins cannot interleave their lines.
        let _ = file.write_all(format!("{entry}\n").as_bytes());
    }
}

fn answer(line: &Value) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

fn main() -> ExitCode {
    let Ok(program) = env::current_exe() else {
        return ExitCode::from(2);
    };
    let beside = |suffix: &str| program.with_extension(suffix);
    let scenario: Value = std::fs::read_to_string(beside("scenario.json"))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    let journal = beside("log.jsonl");
    let args: Vec<String> = env::args().skip(1).collect();
    let environment: Map<String, Value> = LOGGED
        .iter()
        .filter_map(|name| Some(((*name).to_string(), json!(env::var(name).ok()?))))
        .collect();
    let cwd = env::current_dir()
        .map(|folder| folder.to_string_lossy().into_owned())
        .unwrap_or_default();
    log(
        &journal,
        &json!({ "args": args, "env": environment, "cwd": cwd }),
    );

    if args.iter().any(|arg| arg == "--version" || arg == "-v") {
        // Lets a probe started alongside get its first request in.
        if let Some(delay) = scenario["versionDelayMs"].as_u64() {
            std::thread::sleep(std::time::Duration::from_millis(delay));
        }
        println!("{}", scenario["version"].as_str().unwrap_or_default());
        let code = scenario["versionExit"].as_u64().unwrap_or(0);
        return ExitCode::from(u8::try_from(code).unwrap_or(1));
    }
    if let Some(code) = scenario["exit"].as_u64() {
        eprintln!("{}", scenario["stderr"].as_str().unwrap_or_default());
        return ExitCode::from(u8::try_from(code).unwrap_or(1));
    }

    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        log(&journal, &json!({ "in": message }));
        if message["type"] == "control_request" {
            let subtype = message["request"]["subtype"].as_str().unwrap_or_default();
            let reply = &scenario["control"][subtype];
            if reply.is_null() {
                continue;
            }
            let id = &message["request_id"];
            let response = if let Some(error) = reply["error"].as_str() {
                json!({ "subtype": "error", "request_id": id, "error": error })
            } else {
                json!({ "subtype": "success", "request_id": id, "response": reply })
            };
            answer(&json!({ "type": "control_response", "response": response }));
            continue;
        }
        let (Some(method), Some(id)) = (message["method"].as_str(), message["id"].as_u64()) else {
            continue;
        };
        let reply = &scenario["replies"][method];
        if reply.is_null() {
            continue;
        }
        let mut body = reply.clone();
        // A list asked for in pages holds one reply for each cursor.
        if let Some(cursor) = message["params"]["cursor"].as_str() {
            body = reply["pages"][cursor].clone();
        }
        let answered = if body["error"].is_null() {
            json!({ "id": id, "result": body["result"] })
        } else {
            json!({ "id": id, "error": body["error"] })
        };
        answer(&answered);
    }
    ExitCode::SUCCESS
}
