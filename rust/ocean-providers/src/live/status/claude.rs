//! Node's Claude status check (`ClaudeProvider.ts`): `claude --version`, then
//! the control requests the SDK sends before a first turn, which say who is
//! signed in and what Claude Code offers.

use std::{
    cmp::Ordering,
    path::{Path, PathBuf},
    time::Duration,
};

use serde_json::{Map, Value, json};
use tokio::time::Instant;

use super::{
    CatalogModel, CheckContext, FolderScan, Probe, Ran, catalog, probe_environment, probe_timeout,
    provider, semver, with_custom_models,
};
use crate::{
    claude_catalog, claude_skills,
    live::{
        ProviderConfig, claude_launch,
        env::{self, Environment},
        now_ms,
        process::{Lines, Program, ProgramSpec},
    },
};

const DRIVER: &str = "claudeAgent";
const CAPABILITIES_TIMEOUT_MS: u64 = 25_000;
const VERSION_TIMEOUT_MS: u64 = 20_000;
/// Usage and settings are asked after initialization, each with this long.
const DETAIL_TIMEOUT: Duration = Duration::from_secs(4);
const MAX_LINE: usize = 64 * 1024 * 1024;
const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
const FAMILIES: [&str; 4] = ["opus", "sonnet", "haiku", "fable"];

fn presentation() -> Value {
    json!({
        "displayName": "Claude",
        "showInteractionModeToggle": true,
        "reportsContextWindow": true,
    })
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn items(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

/// The manifest's Claude models, with Ultracode as a toggle.
fn listed() -> Vec<CatalogModel> {
    let mut models = catalog(DRIVER, now_ms()).unwrap_or_default().models;
    for entry in &mut models {
        let capabilities = &mut entry.model["capabilities"];
        if let Some(options) = capabilities["optionDescriptors"].as_array().cloned() {
            capabilities["optionDescriptors"] =
                Value::Array(claude_catalog::with_ultracode_toggle(options));
        }
    }
    models
}

fn minimum(entry: &CatalogModel) -> Option<&str> {
    entry.adapter["claudeCode"]["minVersion"]
        .as_str()
        .filter(|version| !version.is_empty())
}

/// `resolveClaudeModelsForVersion`.
fn supports(entry: &CatalogModel, version: Option<&str>) -> bool {
    let adapter = &entry.adapter["claudeCode"];
    let maximum = adapter["maxVersionExclusive"]
        .as_str()
        .filter(|version| !version.is_empty());
    if minimum(entry).is_none() && maximum.is_none() {
        return true;
    }
    let Some(version) = version else {
        return false;
    };
    minimum(entry).is_none_or(|minimum| semver::compare(version, minimum) != Ordering::Less)
        && maximum.is_none_or(|maximum| semver::compare(version, maximum) == Ordering::Less)
}

/// `claudeProviderModels`: the settings' models beside the listed ones.
fn with_settings(models: Vec<Value>, config: &ProviderConfig) -> Vec<Value> {
    let mut models = with_custom_models(
        models,
        &config.settings["customModels"],
        &json!({ "optionDescriptors": [] }),
    );
    for model in &mut models {
        if model["isCustom"] != true {
            continue;
        }
        if let Some(options) = model["capabilities"]["optionDescriptors"]
            .as_array()
            .cloned()
        {
            model["capabilities"]["optionDescriptors"] =
                Value::Array(claude_catalog::with_ultracode_toggle(options));
        }
    }
    models
}

fn all_models(config: &ProviderConfig) -> Vec<Value> {
    with_settings(
        listed().into_iter().map(|entry| entry.model).collect(),
        config,
    )
}

fn setup(mut draft: Map<String, Value>, config: &ProviderConfig) -> Map<String, Value> {
    let binary = config.binary_path.trim();
    draft.insert(
        "setup".into(),
        json!({
            "canAuthenticate": true,
            "canInstall": binary.is_empty() || binary == "claude",
        }),
    );
    draft
}

/// What an instance shows before its first check.
pub fn pending_claude(
    config: &ProviderConfig,
    enabled: bool,
    context: &CheckContext,
) -> Map<String, Value> {
    let message = if enabled {
        "Claude provider status has not been checked in this session yet."
    } else {
        "Claude is disabled in Ocean settings."
    };
    let probe = Probe::new(false, "warning").saying(message);
    setup(
        provider(
            presentation(),
            enabled,
            context,
            all_models(config),
            json!([]),
            json!([]),
            probe,
        ),
        config,
    )
}

fn resolve(path: &str) -> PathBuf {
    std::path::absolute(path)
        .map(|path| path.components().collect())
        .unwrap_or_else(|_| PathBuf::from(path))
}

/// `resolveClaudeHomePath`.
pub(super) fn config_directory(config: &ProviderConfig, environment: &Environment) -> PathBuf {
    let home = env::home_directory(&config.host_environment);
    let set = config.home_path.trim();
    if !set.is_empty() {
        return resolve(&env::expand_home(set, &home));
    }
    match env::lookup(environment, "CLAUDE_CONFIG_DIR").map(str::trim) {
        Some(inherited) if !inherited.is_empty() => resolve(inherited),
        _ => resolve(&Path::new(&home).join(".claude").to_string_lossy()),
    }
}

/// Instances reaching one Claude home, even through a link, share sessions.
pub fn claude_continuation_key(config: &ProviderConfig) -> String {
    let environment = claude_launch::instance_environment(config);
    let home = config_directory(config, &environment);
    let real = std::fs::canonicalize(&home).map_or(home, |real| {
        let text = real.to_string_lossy();
        PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(&text))
    });
    format!("claude:home:{}", real.to_string_lossy())
}

/// What the initialize request and the two after it answered.
struct Capabilities {
    account: Value,
    commands: Value,
    models: Value,
    usage: Option<Value>,
    usage_checked_at: String,
    settings: Option<Value>,
}

struct Claude {
    program: Program,
    lines: Lines,
}

impl Claude {
    async fn ask(&self, id: &str, request: Value) {
        let line = json!({ "type": "control_request", "request_id": id, "request": request });
        let _ = self.program.send(line.to_string()).await;
    }

    /// The replies to `ids`, each `None` when it failed or did not come in time.
    async fn replies(&mut self, ids: &[&str], deadline: Instant) -> Vec<Option<Value>> {
        let mut replies: Vec<Option<Option<Value>>> = vec![None; ids.len()];
        while replies.iter().any(Option::is_none) {
            let line = match tokio::time::timeout_at(deadline, self.lines.next()).await {
                Ok(Ok(Some(line))) => line,
                _ => break,
            };
            let Ok(message) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if message["type"] != "control_response" {
                continue;
            }
            let response = &message["response"];
            let Some(index) = ids.iter().position(|id| response["request_id"] == *id) else {
                continue;
            };
            replies[index] =
                Some((response["subtype"] == "success").then(|| response["response"].clone()));
        }
        replies.into_iter().map(Option::flatten).collect()
    }
}

fn has_managed_mcp() -> bool {
    Path::new(if cfg!(windows) {
        r"C:\Program Files\ClaudeCode\managed-mcp.json"
    } else if cfg!(target_os = "macos") {
        "/Library/Application Support/ClaudeCode/managed-mcp.json"
    } else {
        "/etc/claude-code/managed-mcp.json"
    })
    .exists()
}

/// Why the account could not be asked about.
enum ProbeFailure {
    TimedOut,
    Failed,
}

/// `probeClaudeCapabilities`.
async fn capabilities(
    program: &str,
    environment: &Environment,
    cwd: &Path,
    timeout: Duration,
    context: &CheckContext,
    details: bool,
) -> Result<Capabilities, ProbeFailure> {
    let mut environment = probe_environment(environment.clone());
    environment.insert("ENABLE_CLAUDEAI_MCP_SERVERS".into(), "false".into());
    environment.retain(|name, _| !name.eq_ignore_ascii_case("FORCE_CODE_TERMINAL"));
    environment.insert("CLAUDE_CODE_AUTO_CONNECT_IDE".into(), "0".into());
    environment.insert("CLAUDE_CODE_IDE_SKIP_AUTO_INSTALL".into(), "1".into());
    let mut args = vec![
        "--output-format",
        "stream-json",
        "--verbose",
        "--input-format",
        "stream-json",
        "--setting-sources=user,project,local",
        "--strict-mcp-config",
        "--no-session-persistence",
        "--settings",
        r#"{"disableAllHooks":true}"#,
    ];
    // A managed MCP file already excludes the others and forbids the flag.
    if has_managed_mcp() {
        args.retain(|arg| *arg != "--strict-mcp-config");
    }
    let spec = ProgramSpec {
        max_line: MAX_LINE,
        write_timeout: timeout,
        program: program.to_string(),
        args: args.into_iter().map(String::from).collect(),
        environment,
        cwd: Some(cwd.to_path_buf()),
    };
    let deadline = Instant::now() + timeout;
    let Ok((program, lines)) = Program::start(spec, None) else {
        return Err(ProbeFailure::Failed);
    };
    let mut claude = Claude { program, lines };
    claude
        .ask(
            "initialize",
            json!({ "subtype": "initialize", "systemPrompt": [""] }),
        )
        .await;
    let init = claude.replies(&["initialize"], deadline).await.remove(0);
    let Some(init) = init else {
        let failure = if Instant::now() >= deadline {
            ProbeFailure::TimedOut
        } else {
            ProbeFailure::Failed
        };
        claude.program.stop(Duration::from_secs(1)).await;
        return Err(failure);
    };
    if !details {
        claude.program.stop(Duration::from_secs(1)).await;
        return Ok(Capabilities {
            account: Value::Null,
            commands: init["commands"].clone(),
            models: Value::Null,
            usage: None,
            usage_checked_at: context.checked_at.clone(),
            settings: None,
        });
    }
    // Only the limits are wanted, not the transcript scan behind `behaviors`.
    claude
        .ask(
            "usage",
            json!({ "subtype": "get_usage", "skip_behaviors": true }),
        )
        .await;
    claude
        .ask("settings", json!({ "subtype": "get_settings" }))
        .await;
    let mut details = claude
        .replies(&["usage", "settings"], Instant::now() + DETAIL_TIMEOUT)
        .await;
    claude.program.stop(Duration::from_secs(1)).await;
    let settings = details.pop().flatten();
    Ok(Capabilities {
        account: init["account"].clone(),
        commands: init["commands"].clone(),
        models: init["models"].clone(),
        usage: details.pop().flatten(),
        usage_checked_at: context.checked_at.clone(),
        settings,
    })
}

/// `probeClaudeWorkspaceSnapshot`: the skills and commands of a session in `cwd`.
pub(super) async fn claude_folder(
    config: &ProviderConfig,
    cwd: &str,
    machine_commands: &[Value],
    context: &CheckContext,
) -> FolderScan {
    let environment = claude_launch::instance_environment(config);
    let (owned, folder) = (config.clone(), cwd.to_string());
    let skills = tokio::task::spawn_blocking(move || {
        let environment = claude_launch::instance_environment(&owned);
        let home = env::home_directory(&owned.host_environment);
        claude_skills::discover(claude_skills::Search {
            home_path: &owned.home_path,
            launch_args: &owned.launch_args,
            cwd: Some(folder.as_str()),
            environment: &environment,
            home: &home,
        })
        .iter()
        .map(claude_skills::Skill::to_value)
        .collect()
    })
    .await
    .unwrap_or_default();
    // A deleted worktree can never answer; pending would have it asked forever.
    let exists = tokio::fs::try_exists(cwd).await.unwrap_or(true);
    let answered = if exists {
        let program = match config.binary_path.trim() {
            "" => "claude".to_string(),
            path => env::expand_home(path, &env::home_directory(&config.host_environment)),
        };
        let timeout = probe_timeout("claude", CAPABILITIES_TIMEOUT_MS, &environment);
        capabilities(
            &program,
            &environment,
            Path::new(cwd),
            timeout,
            context,
            false,
        )
        .await
        .ok()
    } else {
        None
    };
    FolderScan {
        skills,
        commands_pending: Some(exists && answered.is_none()),
        // With no answer from the folder, the machine's commands are the best known.
        slash_commands: match answered {
            Some(found) => slash_commands(&found.commands),
            // The check's list leads with `/compact` once it has run.
            None if machine_commands
                .iter()
                .any(|command| command["name"] == "compact") =>
            {
                machine_commands.to_vec()
            }
            None => slash_commands(&Value::Null)
                .into_iter()
                .chain(machine_commands.iter().cloned())
                .collect(),
        },
    }
}

/// `parseClaudeInitializationCommands`, after `/compact`, with one entry a name.
fn slash_commands(commands: &Value) -> Vec<Value> {
    let mut listed = vec![json!({
        "name": "compact",
        "description": "Summarize the conversation and reduce context usage",
    })];
    let filled = |value: &Value| {
        value
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(String::from)
    };
    for command in items(commands) {
        let Some(name) = filled(&command["name"]) else {
            continue;
        };
        let description = filled(&command["description"]);
        let hint = filled(&command["argumentHint"]);
        let existing = listed
            .iter_mut()
            .find(|entry| text(&entry["name"]).to_lowercase() == name.to_lowercase());
        let entry = match existing {
            Some(entry) => entry,
            None => {
                listed.push(json!({ "name": name }));
                let last = listed.len() - 1;
                &mut listed[last]
            }
        };
        if entry["description"].is_null()
            && let Some(description) = description
        {
            entry["description"] = json!(description);
        }
        if entry["input"].is_null()
            && let Some(hint) = hint
        {
            entry["input"] = json!({ "hint": hint });
        }
    }
    listed
}

fn without_suffix(value: &str) -> &str {
    let trimmed = value.trim();
    match trimmed.strip_suffix(']').and_then(|head| head.rfind('[')) {
        Some(open) if !trimmed[open + 1..trimmed.len() - 1].contains(']') => trimmed[..open].trim(),
        _ => trimmed,
    }
}

/// `claudeReportedModels`: what Claude Code lists beyond the manifest, such as a
/// gateway's models. The flag says one of them is not the manifest's.
fn reported_models(config: &ProviderConfig, reported: &Value) -> (Vec<Value>, bool) {
    let reported = items(reported);
    let id = |value: &str| without_suffix(value).to_lowercase();
    let mut catalog_ids: Vec<String> = Vec::new();
    for entry in listed() {
        catalog_ids.push(id(&entry.slug));
        catalog_ids.extend(
            items(&entry.model["aliases"])
                .iter()
                .filter_map(Value::as_str)
                .map(id),
        );
    }
    let custom_ids: Vec<String> = items(&config.settings["customModels"])
        .iter()
        .filter_map(|raw| raw.as_str().or_else(|| raw["slug"].as_str()))
        .map(id)
        .collect();
    let in_catalog = |value: &str| catalog_ids.iter().any(|known| known == value);
    let custom = |value: &str| custom_ids.iter().any(|known| known == value);
    let mut known: Vec<String> = catalog_ids.iter().chain(&custom_ids).cloned().collect();
    // A family row's target can also be listed on its own with a label.
    let mut labels: Vec<(String, String)> = Vec::new();
    for info in reported {
        let value = text(&info["value"]).trim();
        let key = id(value);
        let label = text(&info["displayName"]).trim();
        if FAMILIES.contains(&key.as_str())
            || label.is_empty()
            || label == value
            || labels.iter().any(|(seen, _)| *seen == key)
        {
            continue;
        }
        labels.push((key, label.to_string()));
    }
    let mut beyond = false;
    let mut models = Vec::new();
    for info in reported {
        let slug = text(&info["value"]).trim();
        // `default` points at Claude Code's own default, and is no model.
        if slug.is_empty() || slug == "default" {
            continue;
        }
        let value_id = id(slug);
        let resolved_id = id(text(&info["resolvedModel"]));
        let family = FAMILIES.contains(&value_id.as_str());
        let decorated = {
            let mut name = resolved_id.clone();
            for pattern in [
                r"^(?:[a-z-]+\.)?anthropic\.",
                r"-v\d+(?::\d+)?$",
                r"@[^@]*$",
            ] {
                if let Ok(pattern) = regex_lite::Regex::new(pattern) {
                    name = pattern.replace(&name, "").into_owned();
                }
            }
            name
        };
        let gateway = if in_catalog(&value_id) {
            !resolved_id.is_empty()
                && (custom(&value_id) || custom(&resolved_id))
                && !in_catalog(&resolved_id)
                && !in_catalog(&decorated)
        } else {
            custom(&value_id) || !in_catalog(&resolved_id)
        };
        if gateway && !family {
            beyond = true;
        }
        let dated = resolved_id
            .len()
            .checked_sub(9)
            .and_then(|at| resolved_id.split_at_checked(at))
            .filter(|(_, date)| {
                date.starts_with('-') && date[1..].bytes().all(|b| b.is_ascii_digit())
            })
            .map_or(resolved_id.as_str(), |(head, _)| head);
        let routed = (family
            && !resolved_id.is_empty()
            && !in_catalog(&resolved_id)
            && !in_catalog(&decorated)
            && !in_catalog(dated))
        .then(|| without_suffix(text(&info["resolvedModel"])).to_string());
        let ids: Vec<String> = if routed.is_some() {
            vec![resolved_id.clone()]
        } else {
            [value_id.clone(), resolved_id.clone()]
                .into_iter()
                .filter(|id| !id.is_empty())
                .collect()
        };
        if ids.iter().any(|id| known.contains(id)) {
            continue;
        }
        known.extend(ids);
        let efforts: Vec<&str> = if info["supportsEffort"] == true {
            items(&info["supportedEffortLevels"])
                .iter()
                .filter_map(Value::as_str)
                .collect()
        } else {
            Vec::new()
        };
        let name = match &routed {
            Some(routed) => labels
                .iter()
                .find(|(key, _)| *key == resolved_id)
                .map_or_else(|| routed.clone(), |(_, label)| label.clone()),
            None => match text(&info["displayName"]).trim() {
                "" => slug.to_string(),
                label => label.to_string(),
            },
        };
        let options = if efforts.is_empty() {
            json!([])
        } else {
            // `default` is no effort, so choosing it lets Claude Code pick.
            let mut offered =
                vec![json!({ "id": "default", "label": "Default", "isDefault": true })];
            offered.extend(efforts.iter().map(|effort| {
                let label = match *effort {
                    "low" => "Low",
                    "medium" => "Medium",
                    "high" => "High",
                    "xhigh" => "Extra High",
                    "max" => "Max",
                    other => other,
                };
                json!({ "id": effort, "label": label })
            }));
            json!([{ "id": "effort", "label": "Reasoning", "type": "select", "options": offered }])
        };
        models.push(json!({
            "slug": routed.unwrap_or_else(|| slug.to_string()),
            "name": name,
            "isCustom": false,
            "capabilities": { "optionDescriptors": options },
        }));
    }
    (models, beyond)
}

fn rank(effort: &str) -> i32 {
    EFFORTS
        .iter()
        .position(|known| *known == effort)
        .map_or(-1, |at| at as i32)
}

/// A settings file's cap for all models and its `(slug, level)` caps.
type SourceCaps<'a> = (Option<&'a str>, Vec<(String, String)>);

/// One settings file's effort caps.
struct Caps {
    all: Option<String>,
    by_model: Vec<(String, String)>,
}

fn level(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|level| EFFORTS.contains(level))
        .map(String::from)
}

/// `parseClaudeEffortCapSources`.
fn cap_sources(settings: &Value) -> Vec<Caps> {
    let parse = |settings: &Value| {
        let all = level(&settings["maxEffortLevel"]);
        let by_model: Vec<(String, String)> = settings["modelSettings"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(model, own)| Some((model.clone(), level(&own["maxEffortLevel"])?)))
            .collect();
        (all.is_some() || !by_model.is_empty()).then_some(Caps { all, by_model })
    };
    match settings["sources"].as_array() {
        Some(sources) => sources
            .iter()
            .filter_map(|source| parse(&source["settings"]))
            .collect(),
        None => parse(&settings["effective"]).into_iter().collect(),
    }
}

/// The catalog model a `modelSettings` key caps, read as Claude Code reads it.
fn settings_key(listed: &[CatalogModel], key: &str) -> Option<String> {
    let lowered = key.trim().to_lowercase();
    let unsuffixed = lowered.strip_suffix("[1m]").unwrap_or(&lowered);
    if FAMILIES.contains(&unsuffixed) {
        return listed
            .iter()
            .find(|entry| {
                items(&entry.model["aliases"])
                    .iter()
                    .any(|alias| alias == unsuffixed)
            })
            .map(|entry| entry.slug.clone());
    }
    let mut found: Option<&str> = None;
    for entry in listed {
        if lowered.contains(&entry.slug) && entry.slug.len() > found.map_or(0, str::len) {
            found = Some(&entry.slug);
        }
    }
    found.map(String::from)
}

/// `capClaudeCatalogEffort`: efforts above a cap are relabelled, not removed.
fn cap_efforts(mut models: Vec<Value>, sources: &[Caps]) -> Vec<Value> {
    if sources.is_empty() {
        return models;
    }
    let listed = listed();
    // Each file's cap for every model, and its caps for single ones.
    let resolved: Vec<SourceCaps<'_>> = sources
        .iter()
        .map(|source| {
            let mut by_slug: Vec<(String, String)> = Vec::new();
            for (key, level) in &source.by_model {
                let Some(slug) = settings_key(&listed, key) else {
                    continue;
                };
                match by_slug.iter_mut().find(|(seen, _)| *seen == slug) {
                    Some((_, lowest)) if rank(level) < rank(lowest) => lowest.clone_from(level),
                    Some(_) => {}
                    None => by_slug.push((slug, level.clone())),
                }
            }
            (source.all.as_deref(), by_slug)
        })
        .collect();
    for model in &mut models {
        if model["isCustom"] == true {
            continue;
        }
        let slug = text(&model["slug"]).to_string();
        let mut lowest: Option<&str> = None;
        for (all, by_slug) in &resolved {
            let level = by_slug
                .iter()
                .find(|(seen, _)| *seen == slug)
                .map(|(_, level)| level.as_str())
                .or(*all);
            if let Some(level) = level.filter(|level| *level != "max")
                && lowest.is_none_or(|lowest| rank(level) < rank(lowest))
            {
                lowest = Some(level);
            }
        }
        let Some(cap) = lowest.map(rank) else {
            continue;
        };
        let effort_map = listed
            .iter()
            .find(|entry| entry.slug == slug)
            .map(|entry| entry.effort_map.clone())
            .unwrap_or(Value::Null);
        for option in model["capabilities"]["optionDescriptors"]
            .as_array_mut()
            .into_iter()
            .flatten()
        {
            if option["id"] != "effort" || option["type"] != "select" {
                continue;
            }
            let mut best: Option<(i32, String)> = None;
            for choice in items(&option["options"]) {
                let at = rank(text(&choice["id"]));
                if at >= 0 && at <= cap && at > best.as_ref().map_or(-1, |(best, _)| *best) {
                    best = Some((at, text(&choice["label"]).to_string()));
                }
            }
            let Some((top, label)) = best else {
                continue;
            };
            for choice in option["options"].as_array_mut().into_iter().flatten() {
                let id = text(&choice["id"]).to_string();
                // What the catalog sends instead of this effort, if anything.
                let sent = match effort_map.get(&id) {
                    Some(mapped) => mapped.as_str().map_or(-1, rank),
                    None => rank(&id),
                };
                let shown = if rank(&id) >= 0 { rank(&id) } else { sent };
                let runs = if sent >= 0 { sent } else { rank(&id) };
                if shown > top && runs > top {
                    let relabelled = format!("{} (capped to {label})", text(&choice["label"]));
                    choice["label"] = json!(relabelled);
                }
            }
        }
    }
    models
}

/// `formatClaudeVersionUpgradeMessage`.
fn upgrade_message(listed: &[CatalogModel], version: Option<&str>) -> Option<String> {
    let mut unavailable: Vec<(&CatalogModel, &str)> = listed
        .iter()
        .filter_map(|entry| {
            let minimum = minimum(entry)?;
            version
                .is_none_or(|version| semver::compare(version, minimum) == Ordering::Less)
                .then_some((entry, minimum))
        })
        .collect();
    unavailable.sort_by(|left, right| semver::compare(left.1, right.1));
    let (entry, minimum) = unavailable.first()?;
    let label = version.map_or_else(
        || "the installed version".to_string(),
        |version| format!("v{version}"),
    );
    Some(format!(
        "Claude Code {label} is too old for {}. Upgrade to v{minimum} or newer to access it.",
        text(&entry.model["name"])
    ))
}

fn title_case(value: &str) -> String {
    value
        .split(|c: char| c.is_whitespace() || c == '_' || c == '-')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            chars.next().map_or_else(String::new, |first| {
                first.to_uppercase().collect::<String>() + &chars.as_str().to_lowercase()
            })
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn squashed(value: &str) -> String {
    value
        .to_lowercase()
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '_' && *c != '-')
        .collect()
}

fn subscription_label(subscription: &str) -> String {
    let label = match squashed(subscription).as_str() {
        "claudemaxsubscription" | "claudemax5xsubscription" | "max" | "maxplan" | "max5" => {
            "Max".to_string()
        }
        "claudemax20xsubscription" | "max20" => "Ultra".to_string(),
        "claudeenterprisesubscription" | "enterprise" => "Enterprise".to_string(),
        "claudeteamsubscription" | "team" => "Team".to_string(),
        "claudeprosubscription" | "pro" => "Pro".to_string(),
        "claudefreesubscription" | "free" => "Free".to_string(),
        _ => title_case(subscription),
    };
    let plain = squashed(&label);
    match (plain.starts_with("claude"), plain.ends_with("subscription")) {
        (true, true) => label,
        (true, false) => format!("{label} Subscription"),
        (false, true) => format!("Claude {label}"),
        (false, false) => format!("Claude {label} Subscription"),
    }
}

fn has_key(source: &Value) -> bool {
    source
        .as_str()
        .is_some_and(|source| !source.is_empty() && source != "none")
}

/// Only `tokenSource: "none"` with no key and no account says signed out.
fn signed_in(account: &Value) -> bool {
    let provider = account["apiProvider"].as_str();
    provider.is_some_and(|provider| provider != "firstParty")
        || account["tokenSource"].as_str() != Some("none")
        || has_key(&account["apiKeySource"])
        || !text(&account["email"]).is_empty()
        || !text(&account["subscriptionType"]).is_empty()
}

/// The `type`, `label` and `endpoint` the account row shows.
fn account_metadata(account: &Value, endpoint: Option<&str>, custom: bool) -> Option<Value> {
    if account["apiProvider"] == "bedrock" {
        return Some(json!({ "type": "bedrock", "label": "Amazon Bedrock" }));
    }
    if custom {
        let mut metadata = json!({ "type": "customEndpoint", "label": "Custom API endpoint" });
        if let Some(endpoint) = endpoint {
            metadata["endpoint"] = json!(endpoint);
        }
        return Some(metadata);
    }
    let method = squashed(text(&account["tokenSource"]));
    if matches!(
        method.as_str(),
        "apikey" | "anthropicapikey" | "anthropicauthtoken"
    ) || has_key(&account["apiKeySource"])
    {
        return Some(json!({ "type": "apiKey", "label": "Claude API Key" }));
    }
    let subscription = account["subscriptionType"]
        .as_str()
        .filter(|kind| !kind.is_empty())?;
    Some(json!({ "type": subscription, "label": subscription_label(subscription) }))
}

fn iso_from_text(value: &Value) -> Option<String> {
    let at = super::date_ms(value.as_str()?)?;
    Some(crate::codex_exact::format_ms_iso(at))
}

fn percent(value: f64) -> Value {
    let clamped = value.clamp(0.0, 100.0);
    if clamped.fract() == 0.0 {
        json!(clamped as i64)
    } else {
        json!(clamped)
    }
}

fn percent_of(used: &Value, limit: &Value) -> Option<f64> {
    let (used, limit) = (used.as_f64()?, limit.as_f64()?);
    (used >= 0.0 && limit > 0.0).then(|| (used / limit * 100.0).clamp(0.0, 100.0))
}

/// The share of the monthly spend budget used.
fn spend_percent(limits: &Value) -> Option<f64> {
    let spend = &limits["spend"];
    let money = |value: &Value| {
        value["amount_minor"].is_u64()
            && value["exponent"].is_u64()
            && !text(&value["currency"]).trim().is_empty()
    };
    let (used, limit) = (&spend["used"], &spend["limit"]);
    if spend["enabled"] == true
        && money(used)
        && money(limit)
        && text(&used["currency"]).trim() == text(&limit["currency"]).trim()
        && used["exponent"] == limit["exponent"]
        && let Some(share) = percent_of(&used["amount_minor"], &limit["amount_minor"])
    {
        return Some(share);
    }
    let extra = &limits["extra_usage"];
    if extra["is_enabled"] != true {
        return None;
    }
    percent_of(&extra["used_credits"], &extra["monthly_limit"])
        .or_else(|| extra["utilization"].as_f64())
        .filter(|share| *share >= 0.0)
}

/// `claudeUsageResponseToLimits`.
fn usage_limits(response: &Value, checked_at: &str) -> Value {
    let available = response["rate_limits_available"] == true;
    let limits = &response["rate_limits"];
    if !available || !limits.is_object() {
        let reason = if available {
            "probeFailed"
        } else {
            "unsupported"
        };
        return unavailable(checked_at, reason);
    }
    let mut windows: Vec<(u8, String, Value)> = Vec::new();
    let mut add = |rank: u8, id: String, mut window: Value, resets: &Value| {
        if let Some(resets) = iso_from_text(resets) {
            window["resetsAt"] = json!(resets);
        }
        windows.push((rank, id, window));
    };
    for (rank, id, kind, label, minutes) in [
        (0, "five_hour", "session", "Session", 300),
        (1, "seven_day", "weekly", "Weekly", 10_080),
    ] {
        let window = &limits[id];
        if let Some(used) = window["utilization"].as_f64() {
            let entry = json!({
                "id": id,
                "kind": kind,
                "label": label,
                "windowDurationMins": minutes,
                "usedPercent": percent(used),
            });
            add(rank, id.to_string(), entry, &window["resets_at"]);
        }
    }
    for scoped in items(&limits["model_scoped"]) {
        let (Some(name), Some(used)) = (
            scoped["display_name"].as_str(),
            scoped["utilization"].as_f64(),
        ) else {
            continue;
        };
        let id = scoped_window_id(name);
        let entry = json!({
            "id": id,
            "kind": "weekly",
            "label": name,
            "windowDurationMins": 10_080,
            "usedPercent": percent(used),
        });
        add(1, id, entry, &scoped["resets_at"]);
    }
    if let Some(share) = spend_percent(limits) {
        let entry = json!({
            "id": "monthly_spend",
            "kind": "monthly",
            "label": "Monthly spend",
            "usedPercent": percent(share),
        });
        add(2, "monthly_spend".into(), entry, &Value::Null);
    }
    windows.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    let windows: Vec<Value> = windows.into_iter().map(|(_, _, window)| window).collect();
    let mut usage = json!({ "checkedAt": checked_at, "windows": windows });
    let extra = &limits["extra_usage"];
    if extra["is_enabled"] == true && extra["monthly_limit"] == 0 {
        usage["zeroSpendCap"] = json!(true);
    }
    usage
}

/// `claudeScopedWindowId`.
fn scoped_window_id(name: &str) -> String {
    let slug: Vec<String> = name
        .to_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .map(String::from)
        .collect();
    format!("seven_day_{}", slug.join("_"))
}

fn unavailable(checked_at: &str, reason: &str) -> Value {
    json!({ "checkedAt": checked_at, "windows": [], "unavailable": { "reason": reason } })
}

/// The host of an `ANTHROPIC_BASE_URL` that is not Anthropic's own API, and its
/// origin.
fn custom_endpoint(base: &str) -> Option<String> {
    let url = url::Url::parse(base.trim()).ok()?;
    let host = url.host_str().filter(|host| !host.is_empty())?;
    (matches!(url.scheme(), "http" | "https") && host != "api.anthropic.com")
        .then(|| url.origin().ascii_serialization())
}

/// Whether Windows said there is no such command.
fn command_not_found(code: Option<i32>, errors: &str) -> bool {
    cfg!(windows)
        && (code == Some(9009)
            || errors
                .to_lowercase()
                .contains("is not recognized as an internal or external command"))
}

/// `checkClaudeProviderStatus`. Both programs run in `cwd`, which is the
/// server's state folder.
pub async fn claude_status(
    config: &ProviderConfig,
    enabled: bool,
    context: &CheckContext,
    cwd: &Path,
) -> Map<String, Value> {
    if !enabled {
        return pending_claude(config, false, context);
    }
    let environment = claude_launch::instance_environment(config);
    let program = match config.binary_path.trim() {
        "" => "claude".to_string(),
        path => env::expand_home(path, &env::home_directory(&config.host_environment)),
    };
    let listed = listed();
    let failure = |installed: bool, version: Option<String>, message: &str| {
        let mut probe = Probe::new(installed, "error").saying(message);
        probe.version = version;
        setup(
            provider(
                presentation(),
                true,
                context,
                all_models(config),
                json!([]),
                json!([]),
                probe,
            ),
            config,
        )
    };
    let version_environment = probe_environment(environment.clone());
    let version_timeout = probe_timeout("claude", VERSION_TIMEOUT_MS, &environment);
    let asked_timeout = probe_timeout("claude", CAPABILITIES_TIMEOUT_MS, &environment);
    let version_check = super::run(
        &program,
        &["--version"],
        &version_environment,
        Some(cwd),
        version_timeout,
    );
    // Both are started at once; an answer about the account is dropped when the
    // program turns out not to run.
    let asking = capabilities(&program, &environment, cwd, asked_timeout, context, true);
    tokio::pin!(version_check, asking);
    let mut answered = None;
    let ran = loop {
        tokio::select! {
            ran = &mut version_check => break ran,
            result = &mut asking, if answered.is_none() => answered = Some(result),
        }
    };
    let version = match ran {
        Ran::Missing => {
            return failure(
                false,
                None,
                "Claude Agent CLI (`claude`) was not found on PATH.",
            );
        }
        Ran::TimedOut => {
            return failure(
                true,
                None,
                "Claude Agent CLI is installed but failed to run. Timed out while running command.",
            );
        }
        Ran::Done { code, errors, .. } if command_not_found(code, &errors) => {
            return failure(
                false,
                None,
                "Claude Agent CLI (`claude`) was not found on PATH.",
            );
        }
        Ran::Done { code, output, .. } => {
            if code != Some(0) {
                return failure(
                    true,
                    None,
                    "Claude Agent CLI is installed but failed to run.",
                );
            }
            super::generic_version(&output)
        }
    };
    let answered = match answered {
        Some(result) => result,
        None => asking.await,
    };
    let version_ref = version.as_deref();
    let needing_update: Vec<Value> = version_ref.map_or_else(Vec::new, |version| {
        listed
            .iter()
            .filter(|entry| !entry.legacy)
            .filter_map(|entry| {
                let minimum = minimum(entry)?;
                if semver::compare(version, minimum) != Ordering::Less {
                    return None;
                }
                let mut needed = json!({
                    "slug": entry.slug,
                    "name": entry.model["name"],
                    "minVersion": minimum,
                });
                if !entry.model["badge"].is_null() {
                    needed["badge"] = entry.model["badge"].clone();
                }
                Some(needed)
            })
            .collect()
    });
    let capabilities = answered.as_ref().ok();
    let (reported, beyond_catalog) = capabilities.map_or_else(
        || (Vec::new(), false),
        |found| reported_models(config, &found.models),
    );
    let mut offered: Vec<Value> = listed
        .iter()
        .filter(|entry| supports(entry, version_ref))
        .map(|entry| entry.model.clone())
        .collect();
    offered.extend(reported);
    let caps = capabilities
        .and_then(|found| found.settings.as_ref())
        .map_or_else(Vec::new, cap_sources);
    let models = cap_efforts(with_settings(offered, config), &caps);
    let commands = slash_commands(capabilities.map_or(&Value::Null, |found| &found.commands));
    let finish = |probe: Probe| {
        let mut draft = provider(
            presentation(),
            true,
            context,
            models.clone(),
            Value::Array(commands.clone()),
            json!([]),
            probe,
        );
        if !needing_update.is_empty() {
            draft.insert(
                "updateRequiredModels".into(),
                Value::Array(needing_update.clone()),
            );
        }
        setup(draft, config)
    };
    let found = match &answered {
        Ok(found) => found,
        Err(failed) => {
            let mut probe = Probe::new(true, "warning").saying(match failed {
                ProbeFailure::TimedOut => format!(
                    "Timed out after {}s while checking Claude account status.",
                    asked_timeout.as_secs()
                ),
                ProbeFailure::Failed => {
                    "Claude Agent CLI failed while checking account status.".to_string()
                }
            });
            probe.version = version.clone();
            return finish(probe);
        }
    };
    let effective_base = found.settings.as_ref().and_then(|settings| {
        settings["effective"]["env"]["ANTHROPIC_BASE_URL"]
            .as_str()
            .map(String::from)
    });
    let base = effective_base
        .or_else(|| {
            claude_launch::settings_env(&environment)
                .get("ANTHROPIC_BASE_URL")
                .and_then(Value::as_str)
                .map(String::from)
        })
        .or_else(|| env::lookup(&environment, "ANTHROPIC_BASE_URL").map(String::from));
    let endpoint = base.as_deref().and_then(custom_endpoint);
    let custom = endpoint.is_some();
    let account = &found.account;
    if !custom && !signed_in(account) {
        let message = match env::lookup(&environment, "CLAUDE_CONFIG_DIR") {
            None => "Claude Code is not signed in. Sign in to Claude Code in this provider's settings, or run `claude auth login`, then try again.".to_string(),
            Some(directory) => format!(
                "Claude could not authenticate. Sign in to Claude Code in this provider's settings, or run `claude auth login` on this environment's machine from {}, with CLAUDE_CONFIG_DIR set to {}, then start a new thread. For API-key authentication, check this instance's configured credentials.",
                json!(resolve(&cwd.to_string_lossy()).to_string_lossy()),
                json!(directory),
            ),
        };
        let mut probe = Probe::new(true, "error").saying(message);
        probe.version = version.clone();
        probe.auth = json!({ "status": "unauthenticated" });
        return finish(probe);
    }
    let mut auth = json!({ "status": "authenticated" });
    for field in ["email", "workspaceId"] {
        if !text(&account[field]).is_empty() {
            auth[field] = account[field].clone();
        }
    }
    if let Some(Value::Object(metadata)) = account_metadata(account, endpoint.as_deref(), custom)
        && let Some(auth) = auth.as_object_mut()
    {
        auth.extend(metadata);
    }
    let mut probe = Probe::new(true, "ready");
    probe.version = version.clone();
    probe.auth = auth;
    probe.message = upgrade_message(&listed, version_ref);
    probe.usage_limits = Some(match &found.usage {
        Some(response) => usage_limits(response, &found.usage_checked_at),
        None => unavailable(&context.checked_at, "probeFailed"),
    });
    let mut draft = finish(probe);
    // A gateway's cache may be missing models, so those already known are kept.
    if custom && !beyond_catalog {
        draft.insert("modelsIncomplete".into(), json!(true));
    }
    draft
}
