//! `resolveClaudeModeAvailability`: whether Claude's settings turn auto mode
//! off for a folder, read from the files without starting Claude.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::live::{ProviderConfig, claude_launch, env, lenient_json};

/// Whether this settings object turns auto mode off.
fn disables(settings: &Value) -> bool {
    settings["disableAutoMode"] == "disable"
        || settings["permissions"]["disableAutoMode"] == "disable"
}

/// A settings file, `{}` when there is none; `None` when it cannot be read as
/// one, in which case no limit is reported.
fn read(file: &Path) -> Option<Value> {
    let text = match std::fs::read_to_string(file) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(json!({})),
        Err(_) => return None,
    };
    let settings = lenient_json(&text).filter(Value::is_object)?;
    let readable = |value: &Value| value.is_null() || value == "disable" || value == false;
    let permissions = &settings["permissions"];
    (readable(&settings["disableAutoMode"])
        && (permissions.is_null() || permissions.is_object())
        && readable(&permissions["disableAutoMode"])
        && readable(&permissions["disableBypassPermissionsMode"]))
    .then_some(settings)
}

/// The files an administrator manages.
fn managed_files() -> Vec<PathBuf> {
    let folder = PathBuf::from(if cfg!(windows) {
        r"C:\Program Files\ClaudeCode"
    } else if cfg!(target_os = "macos") {
        "/Library/Application Support/ClaudeCode"
    } else {
        "/etc/claude-code"
    });
    let mut files = vec![folder.join("managed-settings.json")];
    let mut added: Vec<PathBuf> = std::fs::read_dir(folder.join("managed-settings.d"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .collect();
    added.sort();
    files.extend(added);
    files
}

/// The permission modes turned off for threads in `cwd`, each with whose
/// settings did it.
pub fn claude_mode_limits(config: &ProviderConfig, cwd: &str) -> Vec<Value> {
    let environment = claude_launch::instance_environment(config);
    let home = env::home_directory(&config.host_environment);
    let config_dir = super::claude::config_directory(config, &environment);
    // A custom home is read here; the usual one is the person's user settings.
    let custom = !config.home_path.trim().is_empty()
        || env::lookup(&environment, "CLAUDE_CONFIG_DIR")
            != env::lookup(&config.host_environment, "CLAUDE_CONFIG_DIR");
    let Some(remote) = read(&config_dir.join("remote-settings.json")) else {
        return Vec::new();
    };
    let own = read(&config_dir.join("settings.json"));
    let Some(own) = (if custom { own.clone() } else { Some(json!({})) }) else {
        return Vec::new();
    };
    let Ok(launch) = claude_launch::launch_args(&config.launch_args)
        .and_then(|arguments| arguments.files(cwd, &home))
    else {
        return Vec::new();
    };
    let launch = launch.settings().cloned().map_or(json!({}), Value::Object);
    let project = Path::new(cwd).join(".claude");
    // Claude Code takes these as plain JSON, unlike the files Ocean reads.
    let readable = |file: &Path| {
        std::fs::read_to_string(file)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .unwrap_or(Value::Null)
    };
    let user = if custom {
        json!({})
    } else {
        readable(&config_dir.join("settings.json"))
    };
    let managed = managed_files().iter().any(|file| disables(&readable(file)));
    let person = disables(&own) || disables(&launch) || disables(&user);
    let folder = disables(&readable(&project.join("settings.json")))
        || disables(&readable(&project.join("settings.local.json")));
    let reason = if managed || disables(&remote) {
        "managed-settings"
    } else if person {
        "user-settings"
    } else if folder {
        "project-settings"
    } else {
        return Vec::new();
    };
    vec![json!({ "mode": "auto", "reason": reason })]
}
