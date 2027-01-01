//! Which folders hold each provider's history, and only for instances the user
//! let Ocean read (`claudeUsage.ts`, `codexUsage.ts` and the service's
//! instance rules).

use std::path::{Path, PathBuf};

use ocean_providers::live::{ProviderConfig, ProviderKind, env, status};
use serde_json::{Value, json};

use super::reader::Format;
use crate::chat;

/// The readers in Node's order. Scan readers have no folders to name yet.
pub(super) const READERS: [(&str, &str, Option<Format>); 4] = [
    ("claudeAgent", "claude", Some(Format::Claude)),
    ("codex", "codex", Some(Format::Codex)),
    ("opencode", "opencode", None),
    ("antigravity", "antigravity", None),
];

/// `resolveProviderInstanceEnabled`.
pub(super) fn enabled(driver: &str, instance: &Value) -> bool {
    let configured = instance["config"]["enabled"].as_bool();
    let own = instance["enabled"].as_bool();
    if own == Some(false) || configured == Some(false) {
        return false;
    }
    own.or(configured)
        .unwrap_or(matches!(driver, "codex" | "claudeAgent"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Access {
    Allowed,
    Unasked,
}

/// The enabled instances of a driver with that answer on usage access, the
/// default one included when the settings do not write it.
pub(super) fn instances<'a>(
    settings: &'a Value,
    driver: &'a str,
    access: Access,
) -> Vec<(String, Value)> {
    let written = settings["providerInstances"].as_object();
    let mut entries: Vec<(String, Value)> = written
        .into_iter()
        .flatten()
        .filter(|(_, instance)| instance["driver"] == driver)
        .map(|(id, instance)| (id.clone(), instance.clone()))
        .collect();
    if !written.is_some_and(|all| all.contains_key(driver)) {
        entries.push((driver.to_string(), json!({"driver": driver})));
    }
    entries.retain(|(_, instance)| {
        enabled(driver, instance)
            && match access {
                Access::Allowed => instance["usageAccess"] == "allowed",
                Access::Unasked => instance["usageAccess"].is_null(),
            }
    });
    entries
}

fn resolve(path: &Path) -> String {
    std::path::absolute(path)
        .map_or_else(
            |_| path.to_path_buf(),
            |path| path.components().collect::<PathBuf>(),
        )
        .to_string_lossy()
        .into_owned()
}

/// A folder of history, and the roots under the same identity.
#[derive(Debug, Clone)]
pub(super) struct Directory {
    pub dir: String,
    /// The first is the one history is being written to.
    pub roots: Option<Vec<String>>,
}

fn config(id: &str, instance: &Value, kind: ProviderKind, state_dir: &Path) -> ProviderConfig {
    let settings = json!({"providerInstances": {id: instance}});
    let found = chat::instances(&settings)
        .into_iter()
        .find(|found| found.id == id);
    let (home_path, environment) = found.map_or_else(Default::default, |found| {
        (found.home_path, found.environment)
    });
    ProviderConfig {
        kind,
        instance_id: id.to_string(),
        binary_path: String::new(),
        launch_args: String::new(),
        home_path,
        host_environment: std::env::vars().collect(),
        instance_environment: environment,
        attachments_dir: state_dir.join("attachments"),
        server_cwd: state_dir.to_path_buf(),
        client_version: String::new(),
        model_aliases: Default::default(),
        settings: instance["config"].clone(),
    }
}

/// The data folders of an Antigravity instance.
pub(super) fn antigravity_folders(id: &str, instance: &Value, state_dir: &Path) -> Vec<String> {
    let config = config(id, instance, ProviderKind::Antigravity, state_dir);
    let home = env::home_directory(&config.host_environment);
    let merged = env::merge_instance(&config.host_environment, &config.instance_environment);
    super::antigravity::data_folders(&merged, &home)
}

/// The data folders of an OpenCode instance.
pub(super) fn opencode_folders(id: &str, instance: &Value, state_dir: &Path) -> Vec<String> {
    let config = config(id, instance, ProviderKind::OpenCode, state_dir);
    let home = env::home_directory(&config.host_environment);
    let merged = env::merge_instance(&config.host_environment, &config.instance_environment);
    super::opencode::data_folders(&merged, &home)
}

/// Where an instance's history is. Finding it only resolves paths.
pub(super) fn directories(
    driver: &str,
    id: &str,
    instance: &Value,
    state_dir: &Path,
) -> Vec<Directory> {
    match driver {
        "claudeAgent" => {
            let config = config(id, instance, ProviderKind::Claude, state_dir);
            let home = env::home_directory(&config.host_environment);
            let merged =
                env::merge_instance(&config.host_environment, &config.instance_environment);
            let configured = instance["config"]["homePath"]
                .as_str()
                .unwrap_or_default()
                .trim();
            let folder = if !configured.is_empty() {
                PathBuf::from(env::expand_home(configured, &home))
            } else {
                match env::lookup(&merged, "CLAUDE_CONFIG_DIR").map(str::trim) {
                    Some(inherited) if !inherited.is_empty() => PathBuf::from(inherited),
                    _ => Path::new(&home).join(".claude"),
                }
            };
            vec![Directory {
                dir: resolve(&folder.join("projects")),
                roots: None,
            }]
        }
        "codex" => {
            let config = config(id, instance, ProviderKind::Codex, state_dir);
            let shared = PathBuf::from(status::codex_home(&config).shared);
            let sessions = resolve(&shared.join("sessions"));
            let hex: String = id.bytes().map(|byte| format!("{byte:02x}")).collect();
            vec![Directory {
                dir: sessions.clone(),
                roots: Some(vec![
                    sessions,
                    resolve(&shared.join("archived_sessions")),
                    state_dir
                        .join("usage")
                        .join("codex-samples")
                        .join(hex)
                        .to_string_lossy()
                        .into_owned(),
                ]),
            }]
        }
        _ => Vec::new(),
    }
}
