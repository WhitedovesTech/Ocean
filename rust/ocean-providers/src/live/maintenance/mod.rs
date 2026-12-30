//! Node's provider maintenance (`maintenanceResolver.ts`): how an installed CLI
//! is updated, what its newest version is, and the advisory the app shows.
//!
//! Only install methods that exist on Windows are recognised. Homebrew,
//! MacPorts, the Nix store and Linux dispatchers are not.

mod command;
mod latest;
mod resolve;

use std::{cmp::Ordering, path::Path};

use serde_json::{Value, json};

use super::{
    ProviderConfig, ProviderKind,
    env::Environment,
    status::{codex_home, semver},
};
use crate::antigravity::install as antigravity;

pub use command::{Outcome, describe, failure_message, output, run_update};
pub use latest::{Get, LatestVersions, Lookup, latest_version};
pub use resolve::{Site, antigravity_path, resolve};

/// The command that updates one installation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateAction {
    /// As the person would type it.
    pub command: String,
    pub executable: String,
    pub args: Vec<String>,
    /// Installations with the same key cannot be updated at once.
    pub lock_key: String,
    /// Variables set over the server's own; `None` removes one.
    pub env: Vec<(String, Option<String>)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capabilities {
    pub driver: &'static str,
    pub package_name: Option<&'static str>,
    pub update: Option<UpdateAction>,
    /// Shown instead of an update command for installs Ocean cannot update.
    pub manual_command: Option<String>,
    /// What the instance runs.
    pub install_path: Option<String>,
    /// Names the installation alike across the versions it updates through.
    pub command_path: Option<String>,
    /// Outer `None`: ask the npm registry. `Some(None)`: only `lookup` knows.
    pub latest_version: Option<Option<String>>,
    pub lookup: Option<Lookup>,
    pub cache_key: Option<String>,
    /// An update only starts when the newest version could be read.
    pub require_verified: bool,
}

impl Capabilities {
    /// Ocean cannot update it, and does not know its newest version.
    pub fn manual(driver: &'static str, package_name: Option<&'static str>) -> Self {
        Self {
            driver,
            package_name,
            update: None,
            manual_command: None,
            install_path: None,
            command_path: None,
            latest_version: None,
            lookup: None,
            cache_key: None,
            require_verified: false,
        }
    }

    pub fn lock_key(&self) -> Option<&str> {
        self.update.as_ref().map(|update| update.lock_key.as_str())
    }

    /// The installer's own answer is cached apart from the npm registry entry.
    fn installer_key(&self) -> Option<String> {
        self.lookup.as_ref()?;
        if let Some(key) = &self.cache_key {
            return Some(key.clone());
        }
        if let Some(update) = &self.update {
            let mut key = vec![update.lock_key.clone(), update.executable.clone()];
            key.extend(update.args.clone());
            return Some(key.join("\0"));
        }
        match &self.install_path {
            Some(path) => Some(format!("manual\0{path}")),
            None => self
                .package_name
                .map(|name| format!("npm-registry\0{name}")),
        }
    }

    /// Everything the newest version of this installation is cached under.
    pub fn cache_keys(&self) -> Vec<String> {
        self.package_name
            .map(String::from)
            .into_iter()
            .chain(self.installer_key())
            .collect()
    }
}

/// `installationTargetKey`: instances with the same key are updated by one run.
pub fn target_key(capabilities: &Capabilities) -> Option<String> {
    let update = capabilities.update.as_ref()?;
    let mut key = vec![
        "installation".to_string(),
        capabilities.driver.to_string(),
        update.lock_key.clone(),
        update.executable.clone(),
    ];
    key.extend(update.args.clone());
    Some(key.join("\0"))
}

/// Windows terminals take a quoted word in single quotes.
fn quote_word(word: &str) -> String {
    let safe = !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_./:\\@=-".contains(c));
    if safe {
        return word.to_string();
    }
    let mut quoted = String::from("'");
    for c in word.chars() {
        quoted.push(c);
        if matches!(c, '\'' | '\u{2018}'..='\u{201b}') {
            quoted.push(c);
        }
    }
    quoted.push('\'');
    quoted
}

/// The line the person would type; PowerShell needs `&` before a quoted program.
fn command_line(executable: &str, args: &[String]) -> String {
    let program = quote_word(executable);
    let mut line = if program == executable {
        program
    } else {
        format!("& {program}")
    };
    for arg in args {
        line.push(' ');
        line.push_str(&quote_word(arg));
    }
    line
}

fn plain_version(version: &str) -> bool {
    let parts: Vec<&str> = version.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

/// `makeTargetedProviderUpdateAction`: the command that installs `version`,
/// where the installer can name one.
pub fn targeted_update(capabilities: &Capabilities, version: &str) -> Option<UpdateAction> {
    if !plain_version(version) {
        return None;
    }
    let update = capabilities.update.as_ref()?;
    let package = capabilities.package_name?;
    let key = update.lock_key.as_str();
    let pins = key.starts_with("npm-global:")
        || matches!(
            key,
            "bun-global" | "pnpm-global" | "vite-plus-global" | "yarn-global" | "volta"
        );
    if !pins {
        return None;
    }
    let latest = format!("{package}@latest");
    let index = update
        .args
        .iter()
        .position(|arg| *arg == latest || arg == package)?;
    let previous = update.args[index].clone();
    let pinned = format!("{package}@{version}");
    let mut next = update.clone();
    next.args[index] = pinned.clone();
    if let Some(at) = update.command.rfind(&previous) {
        next.command = format!(
            "{}{pinned}{}",
            &update.command[..at],
            &update.command[at + previous.len()..]
        );
    }
    Some(next)
}

/// pnpm holds `@latest` back to releases of some age, so it is given the exact
/// version the app advertises.
pub fn latest_update(capabilities: &Capabilities, latest: Option<&str>) -> Option<UpdateAction> {
    let update = capabilities.update.as_ref()?;
    match latest {
        Some(latest) if update.lock_key == "pnpm-global" => {
            targeted_update(capabilities, latest).or_else(|| Some(update.clone()))
        }
        _ => Some(update.clone()),
    }
}

const UPDATE_NOW: &str = "Install the update now or review provider settings.";

/// `createProviderVersionAdvisory`.
pub fn advisory(
    capabilities: &Capabilities,
    current: Option<&str>,
    latest: Option<&str>,
    checked_at: &Value,
) -> Value {
    let (status, message) = match (current, latest) {
        (Some(current), Some(latest)) if !current.is_empty() && !latest.is_empty() => {
            if semver::compare(current, latest) == Ordering::Less {
                let message = if capabilities.update.is_some() {
                    UPDATE_NOW.to_string()
                } else if let Some(path) = &capabilities.install_path {
                    format!(
                        "Version {latest} is out. Ocean runs {path}; update it with the app or tool that installed it."
                    )
                } else {
                    format!(
                        "Version {latest} is out. Update it with the app or tool that installed it."
                    )
                };
                ("behind_latest", Some(message))
            } else {
                ("current", None)
            }
        }
        _ => ("unknown", None),
    };
    let command = latest_update(capabilities, latest)
        .map(|update| update.command)
        .or_else(|| capabilities.manual_command.clone());
    json!({
        "status": status,
        "currentVersion": current,
        "latestVersion": latest,
        "updateCommand": command,
        "canUpdate": capabilities.update.is_some(),
        "canInstallVersion": targeted_update(capabilities, "0.0.0").is_some(),
        "checkedAt": checked_at,
        "message": message,
    })
}

/// What an instance's update rules are read from.
pub struct Instance<'a> {
    pub config: &'a ProviderConfig,
    pub state_dir: &'a Path,
    pub ocean_version: &'a str,
    /// Whether the installed OpenCode is 2.x, where known.
    pub opencode_v2: Option<bool>,
    /// Where configured npm lookups keep their cache, apart from the person's.
    pub npm_cache: &'a Path,
}

/// The update rules of the program one instance runs.
pub async fn instance_capabilities(instance: Instance<'_>) -> Capabilities {
    let config = instance.config;
    let host = &config.host_environment;
    let cache = Some(instance.npm_cache);
    match config.kind {
        ProviderKind::Codex => {
            // Ocean's own download of Codex is not in this server.
            if config.settings["setupMode"] == "managed" {
                return Capabilities::manual("codex", None);
            }
            let home = codex_home(config);
            let mut launch = config.clone();
            launch.home_path = home.effective.clone().unwrap_or_default();
            let env = super::codex::environment(&launch);
            let site = Site::Codex {
                shared_home: &home.shared,
            };
            resolve(site, &config.binary_path, &env, cache).await
        }
        ProviderKind::Claude => {
            let env = super::claude_launch::instance_environment(config);
            let site = Site::Claude { server_env: host };
            resolve(site, &config.binary_path, &env, cache).await
        }
        ProviderKind::OpenCode => match instance.opencode_v2 {
            // Updating across generations would convert the shared database.
            None => Capabilities::manual("opencode", None),
            Some(v2) => {
                let env = super::env::merge_instance(host, &config.instance_environment);
                resolve(Site::OpenCode { v2 }, &config.binary_path, &env, cache).await
            }
        },
        ProviderKind::Antigravity => {
            let manual = Capabilities::manual("antigravity", None);
            // A custom executable is the person's to update.
            if !config.binary_path.trim().is_empty() {
                return manual;
            }
            let env = antigravity::environment(host, &config.instance_environment);
            let base = instance.state_dir.parent().unwrap_or(instance.state_dir);
            let found =
                antigravity::resolve(base, &config.binary_path, &env, instance.ocean_version).await;
            match found {
                Ok(executable) if executable.source == antigravity::Source::Path => {
                    let home = super::env::home_directory(&env);
                    antigravity_path(&executable.path, &env, &home)
                }
                _ => manual,
            }
        }
    }
}

/// The server's variables with the update's own on top.
pub fn update_environment(host: &Environment, update: &UpdateAction) -> Environment {
    super::env::merge_instance(host, &update.env)
}

/// The path without the prefix Windows gives a resolved one.
pub(crate) fn real_path(path: &Path) -> Option<String> {
    let real = std::fs::canonicalize(path).ok()?;
    let real = real.to_string_lossy();
    Some(match real.strip_prefix(r"\\?\UNC\") {
        Some(share) => format!(r"\\{share}"),
        None => real.strip_prefix(r"\\?\").unwrap_or(&real).to_string(),
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "a test stops where it fails")]

    use super::*;

    fn npm(prefix: &str) -> Capabilities {
        let args: Vec<String> = ["install", "-g", "--prefix", prefix, "pkg@latest"]
            .map(String::from)
            .to_vec();
        Capabilities {
            update: Some(UpdateAction {
                command: command_line("npm", &args),
                executable: "npm".into(),
                args,
                lock_key: format!("npm-global:{prefix}"),
                env: Vec::new(),
            }),
            ..Capabilities::manual("codex", Some("pkg"))
        }
    }

    #[test]
    fn quotes_a_folder_with_a_space_and_names_a_version() {
        let capabilities = npm("C:\\Program Files\\node");
        let pinned = targeted_update(&capabilities, "1.2.3").unwrap();
        assert_eq!(
            pinned.command,
            "npm install -g --prefix 'C:\\Program Files\\node' pkg@1.2.3"
        );
        assert!(targeted_update(&capabilities, "1.2.3-beta").is_none());
        assert_eq!(command_line("C:\\a b\\c.exe", &[]), "& 'C:\\a b\\c.exe'");
    }
}
