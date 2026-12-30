//! The device state before anything uses devices, as the Node service builds it
//! at start: settings, and which tools are already on disk. Looking only; no
//! program is run.

use std::{
    fs,
    path::{Path, PathBuf},
};

use serde_json::{Value, json};

use crate::settings::SettingsStore;

/// The tool versions the Node server pins.
const VERSIONS: &str = include_str!("../../../../apps/server/src/device/deviceToolVersions.json");

/// The fields that follow the settings.
pub fn apply_settings(state: &mut Value, settings: &Value) {
    let flag = |name: &str| settings[name] == true;
    if !flag("enableDeviceSupport") {
        state["hostStatus"] = json!("disabled");
    } else if state["hostStatus"] == "disabled" {
        state["hostStatus"] = json!("idle");
    }
    state["onboardingCompleted"] = json!(flag("deviceOnboardingCompleted"));
    state["agentAccessEnabled"] = json!(flag("enableAgentDeviceAccess"));
}

pub fn snapshot(settings: &SettingsStore, base_dir: &Path, home: &Path) -> Value {
    let settings = settings.snapshot().settings;
    // On the wire Expo and Simlock hosts travel in lists of their own.
    let (mut hosts, mut eas, mut simlock) =
        (vec![local_host(base_dir, home)], Vec::new(), Vec::new());
    for host in configured_hosts(&settings) {
        match host["kind"].as_str() {
            Some("eas") => eas.push(host),
            Some("simlock") => simlock.push(host),
            _ => hosts.push(host),
        }
    }
    let mut state = json!({
        "supportsHostRetry": true,
        "supportsToolUpdate": true,
        "supportsToolInspection": true,
        "supportsEasHosts": true,
        "supportsSimlockHosts": true,
        "hosts": hosts,
        "easHosts": eas,
        "simlockHosts": simlock,
        "hostStatus": "idle",
        "hostStatuses": {},
        "devices": [],
        "sessions": [],
        "hubBasePath": "/api/device-hub",
        "revision": 0,
    });
    apply_settings(&mut state, &settings);
    state
}

/// Hosts on other machines, listed as not yet looked at.
fn configured_hosts(settings: &Value) -> Vec<Value> {
    let mut seen = vec!["local".to_string()];
    let mut hosts = Vec::new();
    let kinds = [
        ("deviceHosts", "ssh", true),
        ("easDeviceHosts", "eas", true),
        (
            "simlockDeviceHosts",
            "simlock",
            settings["simlockDeviceHostsEnabled"] == true,
        ),
    ];
    for (field, kind, enabled) in kinds {
        if !enabled {
            continue;
        }
        for host in settings[field].as_array().into_iter().flatten() {
            let (Some(id), Some(label)) = (host["id"].as_str(), host["label"].as_str()) else {
                continue;
            };
            if seen.iter().any(|known| known == id) {
                continue;
            }
            seen.push(id.to_string());
            let installed = kind != "ssh";
            hosts.push(json!({
                "id": id,
                "label": label,
                "kind": kind,
                "hubInstalled": installed,
                "agentDeviceInstalled": installed,
                "platforms": [],
            }));
        }
    }
    hosts
}

fn required(tool: &str) -> String {
    serde_json::from_str::<Value>(VERSIONS)
        .ok()
        .and_then(|all| all[tool].as_str().map(str::to_string))
        .unwrap_or_default()
}

fn installed(base_dir: &Path, tool: &str, entry: &[&str], version: &str) -> bool {
    let folder = base_dir.join("tools").join(tool).join(version);
    let entry = entry
        .iter()
        .fold(folder.join("node_modules").join(tool), |path, part| {
            path.join(part)
        });
    entry.exists()
        && fs::read_to_string(folder.join(".install-complete"))
            .is_ok_and(|sentinel| sentinel.trim() == version)
}

fn is_version(name: &str) -> bool {
    regex::Regex::new(r"^[0-9]+\.[0-9]+\.[0-9]+(?:-[a-zA-Z0-9.-]+)?$")
        .is_ok_and(|pattern| pattern.is_match(name))
}

/// `None` when the tools folder cannot be read.
fn tool_versions(base_dir: &Path, tool: &str, entry: &[&str]) -> Option<Value> {
    let mut versions = Vec::new();
    match fs::read_dir(base_dir.join("tools").join(tool)) {
        Ok(entries) => {
            for found in entries.flatten() {
                let name = found.file_name().to_string_lossy().into_owned();
                if is_version(&name) && installed(base_dir, tool, entry, &name) {
                    versions.push(name);
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return None,
    }
    versions.sort();
    Some(json!({
        "requiredVersion": required(tool),
        "installedVersions": versions,
        "runningVersion": Value::Null,
    }))
}

const HUB: (&str, &[&str]) = ("expo-device-hub", &["dist", "server", "cli.mjs"]);
const AGENT: (&str, &[&str]) = ("agent-device", &["bin", "agent-device.mjs"]);

fn local_host(base_dir: &Path, home: &Path) -> Value {
    let ios = if cfg!(target_os = "macos") {
        on_path("xcrun")
            .is_none()
            .then(|| "Xcode command line tools were not found.".to_string())
    } else {
        Some("iOS Simulators need macOS with Xcode.".to_string())
    };
    let sdk = android_sdk(home);
    let android = match &sdk.root {
        None => Some("Android SDK was not found. Install it with Android Studio or set ANDROID_HOME to your SDK directory.".to_string()),
        Some(root) if !sdk.adb => Some(format!(
            "Android SDK Platform-Tools are missing from {root}. Install them in Android Studio's SDK Manager."
        )),
        Some(_) => None,
    };
    let platform = |name: &str, reason: Option<String>| match reason {
        None => json!({ "platform": name, "available": true }),
        Some(reason) => json!({ "platform": name, "available": false, "reason": reason }),
    };
    let ready = |(tool, entry): (&str, &[&str])| installed(base_dir, tool, entry, &required(tool));
    let mut host = json!({
        "id": "local",
        "kind": "local",
        "label": "This machine",
        "platforms": [platform("ios", ios), platform("android", android)],
        "hubInstalled": ready(HUB),
        "agentDeviceInstalled": ready(AGENT),
    });
    if let (Some(hub), Some(agent)) = (
        tool_versions(base_dir, HUB.0, HUB.1),
        tool_versions(base_dir, AGENT.0, AGENT.1),
    ) {
        host["tools"] = json!({ "hub": hub, "agent": agent });
    }
    host
}

fn search_path() -> Vec<PathBuf> {
    std::env::var_os("PATH")
        .map(|path| {
            std::env::split_paths(&path)
                .filter(|folder| !folder.as_os_str().is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn on_path(program: &str) -> Option<PathBuf> {
    search_path()
        .into_iter()
        .map(|folder| folder.join(program))
        .find(|file| file.is_file())
}

struct Sdk {
    root: Option<String>,
    adb: bool,
    emulator: bool,
}

fn inspect(root: &Path) -> Sdk {
    let windows = cfg!(windows);
    let file = |folder: &str, name: &str| {
        let name = if windows {
            format!("{name}.exe")
        } else {
            name.to_string()
        };
        root.join(folder).join(name).exists()
    };
    Sdk {
        root: Some(root.to_string_lossy().into_owned()),
        adb: file("platform-tools", "adb"),
        emulator: file("emulator", "emulator"),
    }
}

/// Where the Android SDK is, preferring a complete one over a partial one.
fn android_sdk(home: &Path) -> Sdk {
    let named = |name: &str| {
        std::env::var(name)
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    };
    let explicit: Vec<PathBuf> = ["ANDROID_HOME", "ANDROID_SDK_ROOT"]
        .iter()
        .filter_map(|name| named(name))
        .map(PathBuf::from)
        .collect();
    let local_data = std::env::var_os("LOCALAPPDATA")
        .map_or_else(|| home.join("AppData").join("Local"), PathBuf::from);
    let candidates = explicit.iter().cloned().chain([
        home.join("Library").join("Android").join("sdk"),
        home.join("Android").join("Sdk"),
        local_data.join("Android").join("Sdk"),
    ]);
    let (mut adb_only, mut emulator_only) = (None, None);
    for root in candidates {
        let sdk = inspect(&root);
        if sdk.adb && sdk.emulator {
            return sdk;
        }
        if sdk.adb {
            adb_only.get_or_insert(sdk);
        } else if sdk.emulator {
            emulator_only.get_or_insert(sdk);
        }
    }
    if let Some(sdk) = adb_only {
        return sdk;
    }
    // PATH entries can be slow to read, so they come after the usual places.
    let adb = if cfg!(windows) { "adb.exe" } else { "adb" };
    for folder in search_path() {
        let found = folder.join(adb);
        if !found.exists() {
            continue;
        }
        let resolved = fs::canonicalize(&found).unwrap_or(found);
        if let Some(root) = resolved.parent().and_then(Path::parent) {
            let sdk = inspect(root);
            if sdk.adb || sdk.emulator {
                return sdk;
            }
        }
    }
    if let Some(sdk) = emulator_only {
        return sdk;
    }
    // No real SDK anywhere: report what the configured one is missing.
    explicit.first().map_or(
        Sdk {
            root: None,
            adb: false,
            emulator: false,
        },
        |root| inspect(root),
    )
}
