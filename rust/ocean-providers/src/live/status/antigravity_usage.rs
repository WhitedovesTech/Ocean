//! Antigravity's limits, read with `agy usage` as Node's
//! `antigravityUsageLimits.ts` reads them: the CLI ignores `GEMINI_HOME`, so it
//! gets a private copy of the instance's sign-in in a throwaway home.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex, MutexGuard},
    time::{Duration, SystemTime},
};

use serde_json::{Value, json};

use super::{antigravity_auth_method, antigravity_profile_directory};
use crate::{
    antigravity::{install, profile},
    live::{
        ProviderConfig,
        process::{Program, ProgramSpec},
        random_uuid,
    },
};

const MIN_VERSION: [u64; 3] = [1, 5, 22];
const TIMEOUT: Duration = Duration::from_secs(30);
const MAX_OUTPUT: usize = 256 * 1024;
const TOKEN: &str = "antigravity-oauth-token";
const UNIFIED: &str = "antigravity-oauth-token-unified";
const MARKER: &str = "antigravity-oauth-token-unified-session";
const SIGN_IN: &str = "Sign in with Google to see Antigravity limits.";
const UPDATE: &str = "Update Antigravity to 1.5.22 or newer to see limits.";
const FAILED: &str = "Could not read Antigravity limits. Refresh provider status to retry.";

/// What one read found.
pub struct UsageRead {
    pub limits: Value,
    /// Set after a successful read: the account it was of, when `agy` said.
    pub cli_email: Option<Option<String>>,
}

fn unavailable(checked_at: &str, reason: &str, message: Option<&str>) -> UsageRead {
    let mut unavailable = json!({ "reason": reason });
    if let Some(message) = message {
        unavailable["message"] = json!(message);
    }
    UsageRead {
        limits: json!({ "checkedAt": checked_at, "windows": [], "unavailable": unavailable }),
        cli_email: None,
    }
}

/// The token file the next session would use.
fn active_token(profile: &Path, environment: &crate::live::Environment) -> Option<&'static str> {
    let allow = crate::live::env::lookup(environment, "AGY_UNIFIED_LOGIN")
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    if ["", "1", "true", "on"].contains(&allow.as_str()) && profile.join(MARKER).exists() {
        return Some(UNIFIED);
    }
    profile.join(TOKEN).exists().then_some(TOKEN)
}

/// A sign-in file's size and time, which say whether it was replaced. The
/// file itself is never read.
type Stamp = (u64, Option<SystemTime>);

fn stamp(file: &Path) -> Option<Stamp> {
    let found = std::fs::metadata(file).ok()?;
    Some((found.len(), found.modified().ok()))
}

/// The last read of each profile: its sign-in, and the account `agy` logged.
type LastRead = (&'static str, Stamp, Option<String>);
static LAST_READS: LazyLock<Mutex<HashMap<PathBuf, LastRead>>> = LazyLock::new(Mutex::default);

fn last_reads() -> MutexGuard<'static, HashMap<PathBuf, LastRead>> {
    LAST_READS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn profile_of(config: &ProviderConfig, state_dir: &Path) -> PathBuf {
    antigravity_profile_directory(state_dir, &config.instance_id).join("antigravity-acp")
}

/// Without usage access the address goes with the limits.
pub(super) fn forget_account(config: &ProviderConfig, state_dir: &Path) {
    last_reads().remove(&profile_of(config, state_dir));
}

/// The signed-in account a check may name, only with usage access: the one the
/// last read of this sign-in logged.
pub(crate) fn account_email(config: &ProviderConfig, state_dir: &Path) -> Option<String> {
    if !matches!(
        antigravity_auth_method(config),
        "oauth-personal" | "oauth-business"
    ) {
        return None;
    }
    let profile = profile_of(config, state_dir);
    let environment = install::environment(&config.host_environment, &config.instance_environment);
    let token = active_token(&profile, &environment)?;
    let now = stamp(&profile.join(token))?;
    last_reads()
        .get(&profile)
        .filter(|(read, then, _)| *read == token && *then == now)
        .and_then(|(_, _, email)| email.clone())
}

/// `^(gemini|claude and gpt)\s+models$` of a group's name keeps the family.
fn family_name(name: &str) -> &str {
    let lower = name.to_lowercase();
    ["gemini", "claude and gpt"]
        .into_iter()
        .find_map(|family| {
            let rest = lower.strip_prefix(family)?;
            (rest.starts_with(char::is_whitespace) && rest.trim_start() == "models")
                .then(|| name.get(..family.len()))?
        })
        .unwrap_or(name)
}

fn kind_order(kind: &str) -> u8 {
    match kind {
        "session" => 0,
        "weekly" => 1,
        "monthly" => 2,
        _ => 3,
    }
}

/// `antigravityWindowGroup`: Gemini first, then Claude and GPT, then the rest.
fn window_group(window: &Value) -> (u8, String) {
    let id = window["id"].as_str().unwrap_or_default();
    let label = window["label"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    let group = label
        .find(" · ")
        .filter(|at| *at > 0)
        .map(|at| &label[..at])
        .or_else(|| {
            label
                .strip_suffix(" session")
                .or_else(|| label.strip_suffix(" weekly"))
        })
        .map(str::trim)
        .filter(|group| !group.is_empty());
    let prefix = id
        .rsplit_once('-')
        .filter(|(prefix, last)| !prefix.is_empty() && !last.is_empty())
        .map(|(prefix, _)| prefix.to_lowercase());
    let key = prefix
        .clone()
        .or_else(|| {
            group
                .filter(|group| *group != "antigravity")
                .map(String::from)
        })
        .unwrap_or_else(|| id.to_lowercase());
    let starts = |start: &str| {
        prefix
            .as_deref()
            .is_some_and(|p| p == start || p.starts_with(&format!("{start}-")))
    };
    if starts("gemini")
        || label == "session"
        || label == "weekly"
        || label.starts_with("gemini ")
        || group.is_some_and(|group| group.starts_with("gemini"))
    {
        return (0, prefix.unwrap_or_else(|| "gemini".into()));
    }
    if starts("3p")
        || label.starts_with("claude and gpt ")
        || group.is_some_and(|group| group.contains("claude") || group.contains("gpt"))
    {
        return (1, prefix.unwrap_or_else(|| "3p".into()));
    }
    (2, key)
}

/// `antigravityUsageOutputToLimits`.
fn output_limits(output: &str, checked_at: &str) -> UsageRead {
    let failed = || unavailable(checked_at, "probeFailed", Some(FAILED));
    let Ok(read) = serde_json::from_str::<Value>(output.trim()) else {
        return failed();
    };
    let groups = &read["command"]["data"]["groups"];
    let Some(groups) = groups
        .as_array()
        .filter(|_| read["status"] == "SUCCESS" && read["command"]["name"] == "usage")
    else {
        return failed();
    };
    let mut windows = Vec::new();
    for group in groups {
        let name = group["name"]
            .as_str()
            .map(|name| family_name(name.trim()))
            .filter(|name| !name.is_empty());
        for bucket in group["buckets"].as_array().into_iter().flatten() {
            let (Some(id), Some(fraction)) =
                (bucket["id"].as_str(), bucket["remaining_fraction"].as_f64())
            else {
                continue;
            };
            let window = match bucket["window"].as_str() {
                Some("5h") => Some(("session", "Session", 5 * 60)),
                Some("weekly") => Some(("weekly", "Weekly", 7 * 24 * 60)),
                _ => None,
            };
            let family = name.unwrap_or(if id.starts_with("gemini-") {
                "Gemini"
            } else if id.starts_with("3p-") {
                "Claude and GPT"
            } else {
                "Antigravity"
            });
            let label = match window {
                Some((_, label, _)) if family.eq_ignore_ascii_case("gemini") => label.to_string(),
                Some((kind, _, _)) => format!("{family} {kind}"),
                None => format!(
                    "{family} {}",
                    bucket["name"]
                        .as_str()
                        .map(str::trim)
                        .filter(|name| !name.is_empty())
                        .unwrap_or("quota")
                ),
            };
            let used = ((1.0 - fraction) * 100.0).clamp(0.0, 100.0);
            let mut entry = json!({
                "id": id,
                "kind": window.map_or("other", |(kind, _, _)| kind),
                "label": label,
                "usedPercent": used,
            });
            // An untouched bucket reports the Unix epoch: its window has not started.
            if let Some(resets) = bucket["reset_time"]
                .as_str()
                .and_then(super::date_ms)
                .filter(|at| *at > 0)
            {
                entry["resetsAt"] = json!(crate::codex_exact::format_ms_iso(resets));
            }
            if let Some((_, _, minutes)) = window {
                entry["windowDurationMins"] = json!(minutes);
            }
            windows.push(entry);
        }
    }
    if windows.is_empty() {
        return unavailable(
            checked_at,
            "probeFailed",
            Some("Antigravity did not return usable quota information."),
        );
    }
    windows.sort_by_key(|window| {
        let (rank, key) = window_group(window);
        let kind = kind_order(window["kind"].as_str().unwrap_or_default());
        let id = window["id"].as_str().unwrap_or_default().to_string();
        (rank, key, kind, id)
    });
    UsageRead {
        limits: json!({ "checkedAt": checked_at, "windows": windows }),
        cli_email: None,
    }
}

/// The address `agy` logged for the account it read.
fn logged_email(log: &str) -> Option<String> {
    let pattern = regex_lite::Regex::new(
        r"server_oauth\.go:[0-9]+\] applyAuthResult: email=([^,\s@]+@[^,\s@]+), authMethod=",
    )
    .ok()?;
    pattern
        .captures(log)?
        .get(1)
        .map(|found| found.as_str().to_string())
}

fn newer_enough(version: &str) -> bool {
    let core = version.split('-').next().unwrap_or_default();
    let parts: Vec<u64> = core
        .split('.')
        .filter_map(|part| part.parse().ok())
        .collect();
    <[u64; 3]>::try_from(parts).is_ok_and(|version| version >= MIN_VERSION)
}

struct Home(PathBuf);

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// One read; `None` when the sign-in changed under it.
async fn once(config: &ProviderConfig, state_dir: &Path, checked_at: &str) -> Option<UsageRead> {
    let failed = || Some(unavailable(checked_at, "probeFailed", Some(FAILED)));
    let instance = antigravity_profile_directory(state_dir, &config.instance_id);
    let _ = std::fs::remove_file(
        instance
            .join("usage-home")
            .join(".gemini")
            .join("antigravity-cli")
            .join(TOKEN),
    );
    let profile = instance.join("antigravity-acp");
    let environment = install::environment(&config.host_environment, &config.instance_environment);
    let token = active_token(&profile, &environment);
    // A missing profile token must not fall through to another sign-in of the host's.
    let Some(token) = token.filter(|token| profile.join(token).exists()) else {
        last_reads().remove(&profile);
        return Some(unavailable(checked_at, "unsupported", Some(SIGN_IN)));
    };
    let base_dir = state_dir.parent().unwrap_or(state_dir);
    let Ok(executable) = install::resolve(
        base_dir,
        &config.binary_path,
        &environment,
        &config.client_version,
    )
    .await
    else {
        return failed();
    };
    if executable
        .version
        .as_deref()
        .is_some_and(|version| !newer_enough(version))
    {
        return Some(unavailable(checked_at, "unsupported", Some(UPDATE)));
    }
    let home = Home(std::env::temp_dir().join(format!("ocean-agy-usage-{}", random_uuid())));
    let folder = home.0.join(".gemini").join("antigravity-cli");
    let copy = folder.join(token);
    let Some(stored) = stamp(&profile.join(token)) else {
        return failed();
    };
    if crate::live::private_temporary_folder(&folder)
        .and_then(|()| std::fs::copy(profile.join(token), &copy))
        .is_err()
    {
        return failed();
    }
    if token == UNIFIED && std::fs::write(folder.join(MARKER), "").is_err() {
        return failed();
    }
    let log = home.0.join("usage.log");
    let started = Program::start(
        ProgramSpec {
            max_line: MAX_OUTPUT,
            write_timeout: TIMEOUT,
            program: executable.path,
            args: vec![
                "--log-file".into(),
                log.to_string_lossy().into_owned(),
                "usage".into(),
                "--json".into(),
            ],
            environment: profile::usage_environment(&environment, &home.0),
            cwd: Some(home.0.clone()),
        },
        None,
    );
    let Ok((program, mut lines)) = started else {
        return failed();
    };
    program.close_input();
    let read = tokio::time::timeout(TIMEOUT, async {
        let mut output = String::new();
        while let Ok(Some(line)) = lines.next().await {
            if output.len() + line.len() > MAX_OUTPUT {
                break;
            }
            output.push_str(&line);
            output.push('\n');
        }
        (program.exit_code().await, output)
    })
    .await;
    let errors = program.stderr_tail();
    program.stop(Duration::from_secs(2)).await;
    let Ok((code, output)) = read else {
        return failed();
    };
    // A session may have replaced the sign-in while the copy was read.
    if active_token(&profile, &environment) != Some(token)
        || stamp(&profile.join(token)) != Some(stored)
    {
        last_reads().remove(&profile);
        return None;
    }
    if code == Some(0) {
        let mut found = output_limits(&output, checked_at);
        if found.limits["windows"]
            .as_array()
            .is_some_and(|windows| !windows.is_empty())
        {
            let email = std::fs::read_to_string(&log)
                .ok()
                .and_then(|log| logged_email(&log));
            last_reads().insert(profile.clone(), (token, stored, email.clone()));
            found.cli_email = Some(email);
        }
        return Some(found);
    }
    let lower = errors.to_lowercase();
    Some(if lower.contains("please sign in") {
        last_reads().remove(&profile);
        unavailable(checked_at, "unsupported", Some(SIGN_IN))
    } else if errors.contains("unexpected argument \"usage\"") {
        unavailable(checked_at, "unsupported", Some(UPDATE))
    } else {
        unavailable(checked_at, "probeFailed", Some(FAILED))
    })
}

/// Reads an instance's limits. The caller has the user's usage access.
pub async fn read_antigravity_usage(
    config: &ProviderConfig,
    state_dir: &Path,
    checked_at: &str,
) -> UsageRead {
    // API-key and Agent Platform sign-ins have no account quota.
    if !matches!(
        antigravity_auth_method(config),
        "oauth-personal" | "oauth-business"
    ) {
        return unavailable(checked_at, "unsupported", None);
    }
    for _ in 0..2 {
        if let Some(read) = once(config, state_dir, checked_at).await {
            return read;
        }
    }
    unavailable(checked_at, "probeFailed", Some(FAILED))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orders_gemini_before_the_other_families() {
        let output = r#"{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[
            {"name":"Claude and GPT models","buckets":[{"id":"3p-weekly","window":"weekly","remaining_fraction":0.5}]},
            {"name":"Gemini Models","buckets":[{"id":"gemini-weekly","window":"weekly","remaining_fraction":1},
                {"id":"gemini-5h","window":"5h","remaining_fraction":0.25,"reset_time":"1970-01-01T00:00:00Z"}]}]}}}"#;
        let limits = output_limits(output, "now").limits;
        let windows: Vec<_> = limits["windows"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|window| (window["id"].as_str(), window["label"].as_str()))
            .collect();
        assert_eq!(
            windows,
            [
                (Some("gemini-5h"), Some("Session")),
                (Some("gemini-weekly"), Some("Weekly")),
                (Some("3p-weekly"), Some("Claude and GPT weekly")),
            ]
        );
        assert!(limits["windows"][0]["resetsAt"].is_null());
    }
}
