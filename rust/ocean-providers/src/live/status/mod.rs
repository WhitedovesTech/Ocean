//! The status check of each provider: is its program installed, which version,
//! who is signed in, and what it offers. Each check returns Node's
//! `ServerProvider` without the fields only the server knows (instance id,
//! driver, names, continuation).

mod antigravity;
mod antigravity_skills;
mod antigravity_usage;
mod claude;
mod codex;
mod modes;
mod opencode;
mod opencode_usage;
pub mod semver;

use std::{sync::LazyLock, time::Duration};

use serde_json::{Map, Value, json};

pub use antigravity::{
    RowChange, antigravity_auth_issue, antigravity_auth_label, antigravity_profile_directory,
    antigravity_session_row, antigravity_status, pending_antigravity,
};
pub(crate) use antigravity::{
    antigravity_auth_method, refused_version, signed_in as antigravity_signed_in,
    signed_out as antigravity_signed_out,
};
pub use antigravity_usage::{UsageRead, read_antigravity_usage};
pub use claude::{claude_continuation_key, claude_status, pending_claude};
pub(in crate::live) use codex::{Failed, Server};
pub use codex::{codex_home, codex_status, consume_reset_credit, pending_codex};
pub use modes::claude_mode_limits;
pub use opencode::{opencode_status, pending_opencode};

use super::{
    ProviderConfig, ProviderKind,
    env::Environment,
    process::{Program, ProgramSpec},
};
use crate::claude_catalog;

const MANIFEST: &str = include_str!("../../../../../apps/server/src/provider/model-manifest.json");

/// The manifest Node ships with, which is the only one it reads.
pub(crate) static BUNDLED_MANIFEST: LazyLock<Value> =
    LazyLock::new(|| serde_json::from_str(MANIFEST).unwrap_or(Value::Null));

const MAX_PROBE_OUTPUT: usize = 8 * 1024 * 1024;
const PROBE_GRACE: Duration = Duration::from_secs(1);

/// What a composer in one folder is offered.
pub struct FolderScan {
    pub skills: Vec<Value>,
    pub slash_commands: Vec<Value>,
    /// Whether the commands are still to come; unsaid, a failed check says so.
    pub commands_pending: Option<bool>,
}

/// Whether a driver lists what a folder offers.
pub fn scans_folders(kind: ProviderKind) -> bool {
    matches!(
        kind,
        ProviderKind::Claude | ProviderKind::Codex | ProviderKind::Antigravity
    )
}

/// `snapshotForCwd`, given the commands the last check listed. `None` when the
/// driver has no such scan, or it failed.
pub async fn scan_folder(
    config: &ProviderConfig,
    cwd: &str,
    machine_commands: &[Value],
    version: Option<&str>,
    context: &CheckContext,
) -> Option<FolderScan> {
    match config.kind {
        ProviderKind::Claude => {
            Some(claude::claude_folder(config, cwd, machine_commands, context).await)
        }
        ProviderKind::Codex => Some(FolderScan {
            skills: codex::codex_folder_skills(config, cwd).await?,
            slash_commands: machine_commands.to_vec(),
            commands_pending: None,
        }),
        ProviderKind::Antigravity => {
            antigravity_skills::folder(config, cwd, machine_commands, version).await
        }
        ProviderKind::OpenCode => None,
    }
}

/// What a check is told besides the instance's settings.
#[derive(Debug, Clone)]
pub struct CheckContext {
    /// When the check started, as an ISO timestamp.
    pub checked_at: String,
    /// The server package's version, which the compatibility policies name.
    pub ocean_version: String,
}

/// `providerProbeEnvironment`: a mise shim for a missing tool must not download
/// it on every check.
pub(crate) fn probe_environment(mut environment: Environment) -> Environment {
    environment.insert("MISE_OFFLINE".into(), "1".into());
    environment
}

/// `resolveProviderProbeTimeoutMs`: an override only ever extends.
pub(crate) fn probe_timeout(provider: &str, default: u64, environment: &Environment) -> Duration {
    let name = format!("OCEAN_{}_PROBE_TIMEOUT_MS", provider.to_uppercase());
    let asked = super::env::lookup(environment, &name)
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|ms| *ms > default && *ms <= 2_147_483_647);
    Duration::from_millis(asked.unwrap_or(default))
}

pub(crate) enum Ran {
    /// The program ended; `code` is its exit code.
    Done {
        code: Option<i32>,
        output: String,
        errors: String,
    },
    /// It could not be started.
    Missing,
    TimedOut,
}

/// Runs a short command and collects what it prints.
pub(crate) async fn run(
    program: &str,
    args: &[&str],
    environment: &Environment,
    cwd: Option<&std::path::Path>,
    deadline: Duration,
) -> Ran {
    let spec = ProgramSpec {
        max_line: MAX_PROBE_OUTPUT,
        write_timeout: deadline,
        program: program.to_string(),
        args: args.iter().map(|arg| (*arg).to_string()).collect(),
        environment: environment.clone(),
        cwd: cwd.map(std::path::Path::to_path_buf),
    };
    let Ok((child, mut lines)) = Program::start(spec, None) else {
        return Ran::Missing;
    };
    // Node's probes give a program nothing to read.
    child.close_input();
    let read = async {
        let mut output = String::new();
        while let Ok(Some(line)) = lines.next().await {
            if output.len() + line.len() > MAX_PROBE_OUTPUT {
                break;
            }
            output.push_str(&line);
            output.push('\n');
        }
        (child.exit_code().await, output)
    };
    let done = tokio::time::timeout(deadline, read).await;
    let errors = child.stderr_tail();
    child.stop(PROBE_GRACE).await;
    match done {
        Ok((code, output)) => Ran::Done {
            code,
            output,
            errors,
        },
        Err(_) => Ran::TimedOut,
    }
}

/// `parseGenericCliVersion`: the first `X.Y.Z`, with or without a `v`.
pub(crate) fn generic_version(output: &str) -> Option<String> {
    static VERSION: LazyLock<Option<regex_lite::Regex>> =
        LazyLock::new(|| regex_lite::Regex::new(r"\bv?([0-9]+\.[0-9]+\.[0-9]+)\b").ok());
    let found = VERSION.as_ref()?.captures(output)?;
    Some(found.get(1)?.as_str().to_string())
}

/// What a check found, before the settings and the driver's own fields.
pub(crate) struct Probe {
    pub installed: bool,
    pub version: Option<String>,
    /// `ready`, `warning` or `error`.
    pub status: &'static str,
    pub auth: Value,
    pub message: Option<String>,
    pub usage_limits: Option<Value>,
}

impl Probe {
    pub(crate) fn new(installed: bool, status: &'static str) -> Self {
        Self {
            installed,
            version: None,
            status,
            auth: json!({ "status": "unknown" }),
            message: None,
            usage_limits: None,
        }
    }

    pub(crate) fn saying(mut self, message: impl Into<String>) -> Self {
        self.message = Some(message.into());
        self
    }
}

/// `buildServerProvider` without the advisory, which the server adds.
pub(crate) fn provider(
    presentation: Value,
    enabled: bool,
    context: &CheckContext,
    models: Vec<Value>,
    slash_commands: Value,
    skills: Value,
    probe: Probe,
) -> Map<String, Value> {
    let mut provider = match presentation {
        Value::Object(fields) => fields,
        _ => Map::new(),
    };
    provider.insert("enabled".into(), json!(enabled));
    provider.insert("installed".into(), json!(probe.installed));
    provider.insert("version".into(), json!(probe.version));
    let status = if enabled { probe.status } else { "disabled" };
    provider.insert("status".into(), json!(status));
    provider.insert("auth".into(), probe.auth);
    provider.insert(
        "setup".into(),
        json!({ "canAuthenticate": false, "canInstall": false }),
    );
    provider.insert("checkedAt".into(), json!(context.checked_at));
    if let Some(message) = probe.message {
        provider.insert("message".into(), json!(message));
    }
    provider.insert("models".into(), Value::Array(models));
    provider.insert("slashCommands".into(), slash_commands);
    provider.insert("skills".into(), skills);
    if let Some(limits) = probe.usage_limits {
        provider.insert("usageLimits".into(), limits);
    }
    provider
}

/// A custom model the settings name: its slug, label and capabilities.
struct Custom {
    slug: String,
    name: String,
    capabilities: Option<Value>,
}

/// `readCustomModelEntries`.
fn custom_models(setting: &Value) -> Vec<Custom> {
    let mut entries: Vec<Custom> = Vec::new();
    for raw in setting.as_array().into_iter().flatten() {
        let (slug, name, capabilities) = match raw {
            Value::String(slug) => (Some(slug.as_str()), None, &Value::Null),
            Value::Object(_) => (
                raw["slug"].as_str(),
                raw["name"].as_str(),
                &raw["capabilities"],
            ),
            _ => continue,
        };
        let Some(slug) = slug.map(str::trim).filter(|slug| !slug.is_empty()) else {
            continue;
        };
        if entries.iter().any(|entry| entry.slug == slug) {
            continue;
        }
        let name = name.map(str::trim).filter(|name| !name.is_empty());
        entries.push(Custom {
            slug: slug.to_string(),
            name: name.unwrap_or(slug).to_string(),
            capabilities: claude_catalog::custom_options(capabilities)
                .map(|options| json!({ "optionDescriptors": options })),
        });
    }
    entries
}

/// `providerModelsFromSettings`: the built-in models, renamed where the
/// settings say, then the added ones.
pub(crate) fn with_custom_models(
    mut models: Vec<Value>,
    setting: &Value,
    fallback_capabilities: &Value,
) -> Vec<Value> {
    let entries = custom_models(setting);
    if entries.is_empty() {
        return models;
    }
    for model in &mut models {
        let renamed = entries
            .iter()
            .find(|entry| model["slug"] == entry.slug.as_str() && entry.name != entry.slug);
        if let (Some(entry), Some(fields)) = (renamed, model.as_object_mut()) {
            fields.remove("shortName");
            fields.insert("name".into(), json!(entry.name));
        }
    }
    let added: Vec<Value> = entries
        .iter()
        .filter(|entry| !models.iter().any(|model| model["slug"] == entry.slug.as_str()))
        .map(|entry| {
            json!({
                "slug": entry.slug,
                "name": entry.name,
                "isCustom": true,
                "capabilities": entry.capabilities.clone().unwrap_or_else(|| fallback_capabilities.clone()),
            })
        })
        .collect();
    models.extend(added);
    models
}

/// One model of the manifest's list for a driver.
#[derive(Debug, Clone)]
pub(crate) struct CatalogModel {
    pub slug: String,
    /// The `ServerProviderModel` of it.
    pub model: Value,
    pub legacy: bool,
    /// The model's own `adapter`.
    pub adapter: Value,
    /// Its Claude Code profile's `effortMap`.
    pub effort_map: Value,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Catalog {
    pub models: Vec<CatalogModel>,
    pub default_chat: Option<String>,
}

const NEW_BADGE_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// `Date.parse` of an ISO date or timestamp; a date alone is midnight UTC.
pub(crate) fn date_ms(value: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value)
        .map(|at| at.timestamp_millis())
        .ok()
        .or_else(|| {
            let day = chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d").ok()?;
            Some(day.and_hms_opt(0, 0, 0)?.and_utc().timestamp_millis())
        })
}

/// `resolveProviderCatalog`: a model carries the new badge for a week after its
/// release.
pub(crate) fn catalog(driver: &str, now_ms: i64) -> Option<Catalog> {
    let source = &BUNDLED_MANIFEST["providers"][driver];
    let default_chat = source["defaults"]["chat"].as_str().map(String::from);
    let mut models = Vec::new();
    for entry in source["models"].as_array()? {
        let slug = entry["slug"].as_str()?;
        let profile = match entry["profile"].as_str() {
            Some(name) => source["profiles"].get(name)?.clone(),
            None => Value::Null,
        };
        let capabilities = profile["capabilities"].clone();
        let legacy = entry["status"] == "legacy";
        let released = entry["releasedAt"].as_str().and_then(date_ms);
        let new = !legacy && released.is_some_and(|at| now_ms >= at && now_ms - at < NEW_BADGE_MS);
        let mut model = Map::new();
        model.insert("slug".into(), json!(slug));
        model.insert("name".into(), entry["name"].clone());
        for field in ["shortName", "subProvider", "aliases"] {
            if !entry[field].is_null() {
                model.insert(field.into(), entry[field].clone());
            }
        }
        if new {
            model.insert("badge".into(), json!("new"));
        }
        model.insert("isCustom".into(), json!(false));
        if default_chat.as_deref() == Some(slug) {
            model.insert("isDefault".into(), json!(true));
        }
        if legacy {
            model.insert("isLegacy".into(), json!(true));
        }
        model.insert("capabilities".into(), capabilities);
        models.push(CatalogModel {
            slug: slug.to_string(),
            model: Value::Object(model),
            legacy,
            adapter: entry["adapter"].clone(),
            effort_map: profile["adapter"]["claudeCode"]["effortMap"].clone(),
        });
    }
    Some(Catalog {
        models,
        default_chat,
    })
}

/// `classifyCatalogModels` then `applyCatalogDefault`: the manifest says which
/// models are legacy and which is the default.
pub(crate) fn apply_catalog(
    mut models: Vec<Value>,
    catalog: &Catalog,
    family: fn(&str) -> &str,
) -> Vec<Value> {
    for model in &mut models {
        if model["isCustom"] == true {
            continue;
        }
        let slug = model["slug"].as_str().unwrap_or_default().to_string();
        let entry = catalog
            .models
            .iter()
            .find(|entry| entry.slug == slug)
            .or_else(|| {
                catalog
                    .models
                    .iter()
                    .find(|entry| entry.slug == family(&slug))
            });
        let legacy = entry.is_some_and(|entry| entry.legacy);
        if let Some(fields) = model.as_object_mut() {
            if legacy {
                fields.insert("isLegacy".into(), json!(true));
            } else {
                fields.remove("isLegacy");
            }
        }
    }
    let Some(requested) = catalog.default_chat.as_deref() else {
        return models;
    };
    let built_in = |model: &&Value| model["isCustom"] != true;
    let slug_of = |model: &Value| model["slug"].as_str().unwrap_or_default().to_string();
    let Some(slug) = models
        .iter()
        .filter(built_in)
        .find(|model| model["slug"] == requested)
        .or_else(|| {
            models
                .iter()
                .filter(built_in)
                .find(|model| family(&slug_of(model)) == family(requested))
        })
        .map(slug_of)
    else {
        return models;
    };
    let Some(previous) = models
        .iter()
        .find(|model| model["isDefault"] == true && model["slug"] != slug.as_str())
        .cloned()
    else {
        return models;
    };
    let moved: Vec<Value> = previous["aliases"].as_array().cloned().unwrap_or_default();
    for model in &mut models {
        let is_previous = model["slug"] == previous["slug"];
        let is_chosen = model["slug"] == slug.as_str();
        let Some(fields) = model.as_object_mut() else {
            continue;
        };
        if is_previous {
            fields.remove("isDefault");
            fields.remove("aliases");
        } else if is_chosen {
            let mut aliases: Vec<Value> = fields
                .get("aliases")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for alias in &moved {
                if !aliases.contains(alias) {
                    aliases.push(alias.clone());
                }
            }
            fields.insert("isDefault".into(), json!(true));
            if !aliases.is_empty() {
                fields.insert("aliases".into(), Value::Array(aliases));
            }
        }
    }
    models
}

/// The advisory Node derives for a program whose install it does not recognise,
/// or when it could not learn the newest version.
pub fn manual_advisory(version: &Value, checked_at: &Value) -> Value {
    json!({
        "status": "unknown",
        "currentVersion": version,
        "latestVersion": null,
        "updateCommand": null,
        "canUpdate": false,
        "canInstallVersion": false,
        "checkedAt": checked_at,
        "message": null,
    })
}

/// `resolveProviderCompatibility` for the bundled policies.
pub(crate) fn compatibility(
    driver: &str,
    version: Option<&str>,
    ocean_version: &str,
) -> Option<Value> {
    let policy = BUNDLED_MANIFEST["compatibility"]
        .as_array()?
        .iter()
        .find(|policy| {
            policy["driver"] == driver
                && semver::satisfies(
                    ocean_version,
                    policy["oceanRange"].as_str().unwrap_or_default(),
                )
        })?;
    let unprefixed = version.map(|version| version.strip_prefix('v').unwrap_or(version));
    let pattern = policy["versionPattern"]
        .as_str()
        .and_then(|pattern| regex_lite::Regex::new(pattern).ok());
    let stable = unprefixed.map(|version| {
        pattern
            .as_ref()
            .and_then(|pattern| pattern.captures(version))
            .and_then(|found| found.get(1))
            .map_or(version, |found| found.as_str())
    });
    let plain = |version: &str| {
        let parts: Vec<&str> = version.split('.').collect();
        parts.len() == 3
            && parts
                .iter()
                .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
    };
    let status = stable
        .filter(|version| plain(version))
        .and_then(|version| {
            policy["ranges"].as_array()?.iter().find(|entry| {
                semver::satisfies(version, entry["range"].as_str().unwrap_or_default())
            })
        })
        .and_then(|entry| entry["status"].as_str())
        .unwrap_or("unknown");
    let message = match status {
        "broken" => {
            Some("This provider version is known to be incompatible with this Ocean release.")
        }
        "unsupported" => {
            Some("This provider version is outside the supported range for this Ocean release.")
        }
        "graceful" => {
            Some("This provider version has limited compatibility with this Ocean release.")
        }
        _ => None,
    };
    let recommended_version = policy["recommendedVersion"].as_str();
    let recommended_range = policy["recommendedRange"].as_str();
    let message = message.map(|message| match recommended_version.or(recommended_range) {
        Some(recommended) => format!("{message} Use {recommended}."),
        None => message.to_string(),
    });
    Some(json!({
        "status": status,
        "message": message,
        "recommendedVersion": recommended_version,
        "recommendedRange": recommended_range,
    }))
}

/// Ocean's verdict on a version of a driver's CLI.
pub fn compatibility_status(
    driver: &str,
    version: Option<&str>,
    ocean_version: &str,
) -> Option<String> {
    let found = compatibility(driver, version, ocean_version)?;
    found["status"].as_str().map(String::from)
}

/// The one version this release offers to install.
pub fn recommended_version(driver: &str, ocean_version: &str) -> Option<String> {
    let found = compatibility(driver, None, ocean_version)?;
    found["recommendedVersion"].as_str().map(String::from)
}

/// `applyProviderCompatibility`: an installed, enabled provider carries the
/// verdict on its version.
pub fn apply_compatibility(provider: &mut Map<String, Value>, ocean_version: &str) {
    provider.remove("compatibilityAdvisory");
    let on = |name: &str| provider.get(name) == Some(&Value::Bool(true));
    if !on("enabled") || !on("installed") {
        return;
    }
    let driver = provider
        .get("driver")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let version = provider.get("version").and_then(Value::as_str);
    let Some(mut advisory) = compatibility(driver, version, ocean_version) else {
        return;
    };
    let latest = provider
        .get("versionAdvisory")
        .and_then(|advisory| advisory["latestVersion"].as_str());
    if let Some(latest) = latest
        && let Some(found) = compatibility(driver, Some(latest), ocean_version)
    {
        advisory["latestVersionStatus"] = found["status"].clone();
    }
    provider.insert("compatibilityAdvisory".into(), advisory);
}
