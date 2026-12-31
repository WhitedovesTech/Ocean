//! A stand-in for a provider program in the status comparisons: it prints a
//! version, and answers `codex app-server` requests or Claude control requests
//! from a scenario.
//!
//! Beside the program, `<name>.scenario.json` says what to answer, and
//! `<name>.log.jsonl` receives how it was started and every line it read.
//! `claude auth ...` follows the scenario's `auth`, keeping the sign-in in
//! `<name>.signed-in`; `agy acp --login` follows its `auth.login`. An ACP
//! program's replies are asked for with `jsonrpc`, and answered with it.
//! Standing in for an installer's shell, it waits `sleepMs` and copies itself
//! to each of `installs`, with that program's scenario.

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
const LOGGED: [&str; 17] = [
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
    "BROWSER",
    "GEMINI_HOME",
    "SSH_CONNECTION",
    "AGY_CLI_FORCE_FILE_TOKEN_STORAGE",
    "AGY_ACP_FORCE_FILE_STORAGE",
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
    if let Some(pause) = scenario["sleepMs"].as_u64() {
        std::thread::sleep(std::time::Duration::from_millis(pause));
    }
    for install in scenario["installs"].as_array().into_iter().flatten() {
        let Some(path) = install["path"].as_str().map(Path::new) else {
            continue;
        };
        let _ = std::fs::copy(&program, path);
        let _ = std::fs::write(
            path.with_extension("scenario.json"),
            install["scenario"].to_string(),
        );
    }
    if let Some(code) = scenario["exit"].as_u64() {
        eprintln!("{}", scenario["stderr"].as_str().unwrap_or_default());
        return ExitCode::from(u8::try_from(code).unwrap_or(1));
    }

    if args.iter().any(|arg| arg == "usage") {
        return usage(&scenario["usage"], &args, &journal);
    }

    if args.first().is_some_and(|arg| arg == "auth") {
        return sign_in(&scenario["auth"], &args, &beside("signed-in"), &journal);
    }
    if args.iter().any(|arg| arg == "--login") {
        let login = ["auth".to_string(), "login".to_string()];
        return sign_in(&scenario["auth"], &login, &beside("signed-in"), &journal);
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
        // A list asked for in pages holds one reply for each cursor, and a
        // choice may hold one for each value.
        if let Some(cursor) = message["params"]["cursor"].as_str() {
            body = reply["pages"][cursor].clone();
        }
        if let Some(value) = message["params"]["value"].as_str()
            && !reply["values"][value].is_null()
        {
            body = reply["values"][value].clone();
        }
        if let Some(said) = reply["stderr"].as_str() {
            eprintln!("{said}");
        }
        if let Some(delay) = reply["delayMs"].as_u64() {
            std::thread::sleep(std::time::Duration::from_millis(delay));
        }
        let mut answered = if body["error"].is_null() {
            json!({ "id": id, "result": body["result"] })
        } else {
            json!({ "id": id, "error": body["error"] })
        };
        if !message["jsonrpc"].is_null() {
            answered["jsonrpc"] = message["jsonrpc"].clone();
        }
        answer(&answered);
        // What the program says on its own after a request, such as a finished sign-in.
        let notice = &scenario["notify"][method];
        if !notice.is_null() {
            if let Some(delay) = notice["afterMs"].as_u64() {
                std::thread::sleep(std::time::Duration::from_millis(delay));
            }
            answer(&json!({ "method": notice["method"], "params": notice["params"] }));
        }
    }
    ExitCode::SUCCESS
}

/// `agy usage --json`: notes the sign-in it was handed in its home, writes the
/// scenario's `log` where `--log-file` says, and answers as told.
fn usage(scenario: &Value, args: &[String], journal: &Path) -> ExitCode {
    let token = env::var_os("HOME").map(|home| {
        Path::new(&home)
            .join(".gemini")
            .join("antigravity-cli")
            .join("antigravity-oauth-token")
    });
    let handed = token.and_then(|token| std::fs::read_to_string(token).ok());
    log(journal, &json!({ "token": handed }));
    let file = args
        .iter()
        .position(|arg| arg == "--log-file")
        .and_then(|at| args.get(at + 1));
    if let (Some(file), Some(text)) = (file, scenario["log"].as_str()) {
        let _ = std::fs::write(file, text);
    }
    if let Some(text) = scenario["stderr"].as_str() {
        eprintln!("{text}");
    }
    if !scenario["output"].is_null() {
        println!("{}", scenario["output"]);
    }
    let code = scenario["exit"].as_u64().unwrap_or(0);
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}

/// `claude auth login`, `status` and `logout`.
fn sign_in(scenario: &Value, args: &[String], marker: &Path, journal: &Path) -> ExitCode {
    let command = args.get(1).map(String::as_str).unwrap_or_default();
    let step = &scenario[command];
    let code = ExitCode::from(u8::try_from(step["exit"].as_u64().unwrap_or(0)).unwrap_or(1));
    match command {
        "login" => {
            for line in step["print"].as_array().into_iter().flatten() {
                println!("{}", line.as_str().unwrap_or_default());
            }
            let _ = std::io::stdout().flush();
            if step["readCode"] == true {
                let mut line = String::new();
                if std::io::stdin().lock().read_line(&mut line).unwrap_or(0) == 0 {
                    return ExitCode::from(1);
                }
                log(journal, &json!({ "code": line.trim_end() }));
            }
            if step["signs"] == true {
                let _ = std::fs::write(marker, "yes");
            }
        }
        "status" => println!("{}", json!({ "loggedIn": marker.exists() })),
        "logout" => {
            let _ = std::fs::remove_file(marker);
        }
        _ => return ExitCode::from(2),
    }
    code
}
