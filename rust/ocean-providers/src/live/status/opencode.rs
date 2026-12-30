//! Node's OpenCode status check (`packages/provider-opencode/src/server/status.ts`
//! and `versionProbe.ts`) for OpenCode 2, the only version this server runs.

use std::{collections::HashMap, sync::LazyLock, time::Duration};

use ocean_git::refs::compare_names;
use serde_json::{Map, Value, json};

use super::{
    CheckContext, Probe, Ran, opencode_usage, probe_environment, probe_timeout, provider, run,
};
use crate::{
    live::{
        ProviderConfig,
        env::{merge_instance, with_vendor_cli_path},
    },
    opencode::{
        OpenCode2Model, OpenCodeServer, OpenCodeServerConfig, catalog::load_catalog,
        http::OpenCodeHttpClient, http::OpenCodeHttpError,
    },
};

const VERSION_TIMEOUT_MS: u64 = 10_000;
const SERVER_TIMEOUT_MS: u64 = 5_000;
const SETTLE_TIMEOUT_MS: u64 = 5_000;
const SETTLE_SPACING: Duration = Duration::from_millis(250);
/// A cold OpenCode refuses model reads while its plugins activate.
const ACTIVATION_DEADLINE: Duration = Duration::from_secs(120);

fn presentation(version_two: bool) -> Value {
    if version_two {
        // OpenCode has no reviewer; Auto asks like Supervised.
        json!({
            "displayName": "OpenCode",
            "showInteractionModeToggle": true,
            "supportedRuntimeModes":
                ["approval-required", "auto-accept-edits", "auto", "full-access"],
        })
    } else {
        json!({"displayName": "OpenCode", "showInteractionModeToggle": false})
    }
}

/// What a model the settings add can be asked for.
static DEFAULT_CAPABILITIES: LazyLock<Value> = LazyLock::new(|| {
    json!({"optionDescriptors": [
        {
            "id": "variant",
            "label": "Reasoning",
            "type": "select",
            "options": [
                {"id": "low", "label": "Low"},
                {"id": "medium", "label": "Medium", "isDefault": true},
                {"id": "high", "label": "High"},
                {"id": "xhigh", "label": "Extra High"},
            ],
            "currentValue": "medium",
        },
        {
            "id": "agent",
            "label": "Agent",
            "type": "select",
            "options": [
                {"id": "build", "label": "Build", "isDefault": true},
                {"id": "plan", "label": "Plan"},
            ],
            "currentValue": "build",
        },
    ]})
});

fn setting<'a>(config: &'a ProviderConfig, name: &str) -> &'a str {
    config.settings[name].as_str().unwrap_or_default()
}

fn external(config: &ProviderConfig) -> bool {
    !setting(config, "serverUrl").trim().is_empty()
}

fn models_of(config: &ProviderConfig, built_in: Vec<Value>) -> Vec<Value> {
    super::with_custom_models(
        built_in,
        &config.settings["customModels"],
        &DEFAULT_CAPABILITIES,
    )
}

fn draft(
    version_two: bool,
    enabled: bool,
    context: &CheckContext,
    models: Vec<Value>,
    compact: bool,
    probe: Probe,
) -> Map<String, Value> {
    let commands = if compact {
        json!([{
            "name": "compact",
            "description": "Summarize the conversation and reduce context usage",
        }])
    } else {
        json!([])
    };
    provider(
        presentation(version_two),
        enabled,
        context,
        models,
        commands,
        json!([]),
        probe,
    )
}

fn without_check(
    config: &ProviderConfig,
    enabled: bool,
    context: &CheckContext,
) -> Map<String, Value> {
    let message = match (enabled, external(config)) {
        (false, true) => "OpenCode is disabled in Ocean settings. A server URL is configured.",
        (false, false) => "OpenCode is disabled in Ocean settings.",
        (true, _) => "OpenCode provider status has not been checked in this session yet.",
    };
    draft(
        false,
        enabled,
        context,
        models_of(config, Vec::new()),
        false,
        Probe::new(false, "warning").saying(message),
    )
}

/// The row before the first check.
pub fn pending_opencode(
    config: &ProviderConfig,
    enabled: bool,
    context: &CheckContext,
) -> Map<String, Value> {
    without_check(config, enabled, context)
}

/// Why the version could not be found, in the words `formatOpenCodeProbeError`
/// shows for it.
enum Unknown {
    NotInstalled,
    Refused,
    /// The configured server did not answer in time.
    TimedOut,
    /// The probe's own words.
    Said(String),
}

fn failed(config: &ProviderConfig, context: &CheckContext, why: Unknown) -> Map<String, Value> {
    let external = external(config);
    let url = setting(config, "serverUrl");
    let (installed, refused, message) = match why {
        Unknown::Refused => (
            true,
            true,
            "OpenCode server rejected authentication. Check the server URL and password."
                .to_string(),
        ),
        Unknown::TimedOut => (
            true,
            false,
            format!(
                "Couldn't reach the configured OpenCode server at {url}. Check that the server is running and the URL is correct."
            ),
        ),
        Unknown::NotInstalled => (
            false,
            false,
            "OpenCode CLI (`opencode`) is not installed or not on PATH.".to_string(),
        ),
        Unknown::Said(said) if external => (true, false, said),
        Unknown::Said(said) => (
            true,
            false,
            format!("Failed to execute OpenCode CLI health check: {said}"),
        ),
    };
    let mut probe = Probe::new(installed, "error").saying(message);
    if refused {
        probe.auth = json!({"status": "unauthenticated"});
    }
    draft(
        false,
        true,
        context,
        models_of(config, Vec::new()),
        false,
        probe,
    )
}

/// The version an answer to `/api/info` or `/global/health` names.
fn named_version(path: &str, body: &[u8]) -> Option<String> {
    let body: Value = serde_json::from_slice(body).ok()?;
    let fine = if path == "/api/info" {
        body["pid"].is_i64() || body["pid"].is_u64()
    } else {
        body["healthy"] == true
    };
    fine.then(|| body["version"].as_str().map(str::to_string))?
}

/// The major number of a version, as `parseSemver` reads it.
fn major(version: &str) -> Option<u64> {
    let version = version.trim().trim_start_matches('v');
    let core = version.split(['-', '+']).next().unwrap_or_default();
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    parts
        .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
        .then_some(major)
}

async fn server_version(config: &ProviderConfig) -> Result<String, Unknown> {
    let url = setting(config, "serverUrl").trim();
    let lower = url.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return Err(Unknown::Said(
            "The OpenCode server URL is not a valid http:// or https:// URL.".into(),
        ));
    }
    let unreachable = || Unknown::Said("Couldn't reach the OpenCode server.".into());
    let client = OpenCodeHttpClient::new(url, setting(config, "serverPassword"))
        .map_err(|_| unreachable())?;
    let deadline = probe_timeout("opencode", SERVER_TIMEOUT_MS, &config.host_environment);
    for path in ["/api/info", "/global/health"] {
        let answer = tokio::time::timeout(deadline, client.request("GET", path, &[], None))
            .await
            .map_err(|_| Unknown::TimedOut)?
            .map_err(|_| unreachable())?;
        if answer.status == 401 {
            return Err(Unknown::Refused);
        }
        let json = answer
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
            .is_some_and(|(_, kind)| {
                kind.split(';')
                    .next()
                    .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("application/json"))
            });
        if answer.status == 200
            && json
            && let Some(version) = named_version(path, &answer.body)
            && major(&version).is_some()
        {
            return Ok(version);
        }
    }
    Err(Unknown::Said(
        "The server did not identify itself as OpenCode.".into(),
    ))
}

async fn binary_version(config: &ProviderConfig) -> Result<String, Unknown> {
    let binary = match config.binary_path.trim() {
        "" => "opencode",
        binary => binary,
    };
    let environment = probe_environment(with_vendor_cli_path(merge_instance(
        &config.host_environment,
        &config.instance_environment,
    )));
    let deadline = probe_timeout("opencode", VERSION_TIMEOUT_MS, &environment);
    let ran = run(binary, &["--version"], &environment, None, deadline).await;
    match ran {
        Ran::Missing => Err(Unknown::NotInstalled),
        Ran::TimedOut => Err(Unknown::Said(format!(
            "OpenCode CLI version probe timed out after {} seconds.",
            deadline.as_secs_f64()
        ))),
        Ran::Done {
            code,
            output,
            errors,
        } => (code == Some(0))
            .then(|| super::generic_version(&format!("{output}\n{errors}")))
            .flatten()
            .ok_or_else(|| {
                Unknown::Said(
                    "Unable to determine OpenCode version from `opencode --version` output.".into(),
                )
            }),
    }
}

fn activating(error: &OpenCodeHttpError) -> bool {
    matches!(
        error,
        OpenCodeHttpError::Status { status: 503, body }
            if serde_json::from_str::<Value>(body).is_ok_and(|body| body["service"] == "plugin")
    )
}

/// One read of everything the list is made of, to tell whether two agree.
fn fingerprint(models: &[OpenCode2Model]) -> String {
    let mut lines: Vec<String> = models
        .iter()
        .map(|model| {
            let mut variants: Vec<&str> = model.variants.iter().map(|v| v.id.as_str()).collect();
            variants.sort_unstable();
            json!([
                model.provider_id,
                model.id,
                model.name,
                model.provider_name,
                variants,
                model.family,
                model.released,
                model.deprecated,
                model.price.as_ref().map(|p| (p.input, p.output)),
                model.is_default,
            ])
            .to_string()
        })
        .collect();
    lines.sort_unstable();
    lines.join("\n")
}

/// `makeOpenCode2ModelLoader`: waits out plugin activation, then reads until
/// two reads agree.
async fn settled_catalog(
    client: &OpenCodeHttpClient,
    directory: Option<&str>,
    settle: Duration,
) -> Result<Vec<OpenCode2Model>, OpenCodeHttpError> {
    let first = tokio::time::timeout(ACTIVATION_DEADLINE, async {
        loop {
            match load_catalog(client, directory).await {
                Err(error) if activating(&error) => {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                other => return other,
            }
        }
    })
    .await
    .map_err(|_| OpenCodeHttpError::Timeout(ACTIVATION_DEADLINE))??;
    let mut latest = first;
    let _ = tokio::time::timeout(settle, async {
        loop {
            tokio::time::sleep(SETTLE_SPACING).await;
            let Ok(next) = load_catalog(client, directory).await else {
                continue;
            };
            if next.is_empty() {
                continue;
            }
            let agreed = fingerprint(&next) == fingerprint(&latest);
            latest = next;
            if agreed {
                return;
            }
        }
    })
    .await;
    Ok(latest)
}

/// The model list, and the server's own word on usage.
type Asked = (
    Result<Vec<OpenCode2Model>, OpenCodeHttpError>,
    Option<Value>,
);

async fn ask(config: &ProviderConfig, checked_at: &str) -> Result<Asked, OpenCodeHttpError> {
    let server = OpenCodeServer::connect_or_spawn(&OpenCodeServerConfig {
        binary_path: config.binary_path.clone(),
        server_url: setting(config, "serverUrl").to_string(),
        server_password: setting(config, "serverPassword").to_string(),
        directory: config.server_cwd.to_string_lossy().into_owned(),
        host_environment: config.host_environment.clone(),
        instance_environment: config.instance_environment.clone(),
        disable_background_compaction: config.settings["disableBackgroundCompaction"] == true,
    })
    .await?;
    // A configured server may not have this machine's folders.
    let cwd = config.server_cwd.to_string_lossy().into_owned();
    let directory = (!server.external).then_some(cwd.as_str());
    let settle = probe_timeout("opencode", SETTLE_TIMEOUT_MS, &config.host_environment);
    let asked = tokio::join!(
        settled_catalog(&server.client, directory, settle),
        opencode_usage::server_usage(&server.client, directory, checked_at),
    );
    server.close().await;
    Ok(asked)
}

/// Where the usage limits come from, as the check left things.
enum Usage {
    /// OpenCode could not be reached to say.
    Failed,
    /// OpenCode 1 cannot be asked.
    Old,
    Said(Option<Value>),
}

/// What the key on this machine gives, once the user allows reading it.
async fn key_usage(config: &ProviderConfig, enabled: bool, context: &CheckContext) -> Value {
    if config.settings["usageAccess"] != "allowed" {
        return json!({"checkedAt": context.checked_at, "windows": [], "needsUsageAccess": true});
    }
    opencode_usage::go_usage(config, enabled, &context.checked_at, context.https_get).await
}

/// `checkUsageLimits`: the workspace's limits, or else those of a key here.
async fn usage_limits(config: &ProviderConfig, context: &CheckContext, usage: Usage) -> Value {
    let said = match usage {
        Usage::Failed => return opencode_usage::workspace_failed(&context.checked_at),
        Usage::Old => None,
        Usage::Said(Some(said)) if said["unavailable"]["reason"] != "unsupported" => return said,
        Usage::Said(said) => said,
    };
    let mut own = key_usage(config, true, context).await;
    let Some(said) = said else {
        return own;
    };
    // Without a Console workspace the server reports nothing, but a key here
    // still has usage.
    if let Some(fingerprint) = said.get("credentialFingerprint")
        && own["needsUsageAccess"] == true
    {
        own["credentialFingerprint"] = fingerprint.clone();
        return own;
    }
    if own["unavailable"]["reason"] == "unsupported" {
        said
    } else {
        own
    }
}

/// `titleCaseSlug`.
fn title(value: &str) -> String {
    value
        .split(['-', '_', '/'])
        .filter(|segment| !segment.is_empty())
        .map(|segment| {
            let mut chars = segment.chars();
            chars.next().map_or_else(String::new, |first| {
                first.to_uppercase().chain(chars).collect()
            })
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn capabilities(model: &OpenCode2Model) -> Value {
    let variants: Vec<&str> = model.variants.iter().map(|v| v.id.as_str()).collect();
    if variants.is_empty() {
        return json!({"optionDescriptors": []});
    }
    let provider = model.provider_id.as_str();
    let has = |id: &str| variants.contains(&id);
    let inferred = if variants.len() == 1 {
        Some(variants[0])
    } else if provider == "anthropic" || provider.starts_with("google") {
        has("high").then_some("high")
    } else if matches!(provider, "openai" | "opencode" | "opencode-go") {
        if has("medium") {
            Some("medium")
        } else {
            has("high").then_some("high")
        }
    } else {
        None
    };
    // The Default choice sends no variant, so OpenCode's own default stays in reach.
    let mut options = vec![json!({"id": "ocean:default", "label": "Default"})];
    options.extend(variants.iter().map(|id| {
        let label = if *id == "xhigh" {
            "Extra High".to_string()
        } else {
            title(id)
        };
        if Some(*id) == inferred {
            json!({"id": id, "label": label, "isDefault": true})
        } else {
            json!({"id": id, "label": label})
        }
    }));
    json!({"optionDescriptors": [{
        "id": "variant",
        "label": "Reasoning",
        "type": "select",
        "options": options,
        "currentValue": "ocean:default",
    }]})
}

/// An id without its version numbers; a size such as `70b` stays.
fn release_line(id: &str) -> String {
    id.to_lowercase()
        .split(['-', '_'])
        .map(|token| {
            let size = token.strip_suffix(['b', 'm']).is_some_and(|number| {
                let mut parts = number.splitn(2, '.');
                parts.all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
            });
            if size {
                token.to_string()
            } else {
                token
                    .chars()
                    .filter(|c| !c.is_ascii_digit() && *c != '.')
                    .collect()
            }
        })
        .collect()
}

fn price(model: &OpenCode2Model) -> Option<(u64, u64)> {
    model
        .price
        .as_ref()
        .map(|price| (price.input.to_bits(), price.output.to_bits()))
}

/// When a model came out, its line and what it costs.
type Release = (i64, String, Option<(u64, u64)>);

/// OpenRouter dates a rotating alias by its creation, even when its target changes.
fn family_key(model: &OpenCode2Model) -> Option<(&str, &str)> {
    if model.provider_id == "openrouter" && model.id.starts_with('~') {
        return None;
    }
    model
        .family
        .as_deref()
        .map(|family| (model.provider_id.as_str(), family))
}

/// `markOpenCodeLegacy`: deprecated, or its family has a newer release of the
/// same line or price.
fn legacy(models: &[OpenCode2Model]) -> Vec<bool> {
    let mut active: HashMap<(&str, &str), Vec<Release>> = HashMap::new();
    for model in models {
        if let (Some(key), Some(released)) = (family_key(model), model.released)
            && !model.deprecated
        {
            active
                .entry(key)
                .or_default()
                .push((released, release_line(&model.id), price(model)));
        }
    }
    models
        .iter()
        .map(|model| {
            let superseded =
                family_key(model)
                    .zip(model.released)
                    .is_some_and(|(key, released)| {
                        let line = release_line(&model.id);
                        active.get(&key).into_iter().flatten().any(
                            |(other, other_line, other_price)| {
                                *other > released
                                    && (*other_line == line
                                        || (price(model).is_some() && *other_price == price(model)))
                            },
                        )
                    });
            model.deprecated || superseded
        })
        .collect()
}

/// `openCode2ProviderModels`.
fn listed(config: &ProviderConfig, models: &[OpenCode2Model]) -> Vec<Value> {
    // Without OpenCode's own answer, the first listed beats the first by name.
    let default = models
        .iter()
        .position(|model| model.is_default)
        .unwrap_or(0);
    let old = legacy(models);
    let mut listed: Vec<Value> = models
        .iter()
        .enumerate()
        .map(|(at, model)| {
            let mut entry = Map::new();
            entry.insert(
                "slug".into(),
                json!(format!("{}/{}", model.provider_id, model.id)),
            );
            entry.insert("name".into(), json!(model.name));
            let provider = model
                .provider_name
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .unwrap_or(&model.provider_id);
            if provider.to_lowercase() != "opencode" {
                entry.insert("subProvider".into(), json!(provider));
            }
            entry.insert("isCustom".into(), json!(false));
            if at == default {
                entry.insert("isDefault".into(), json!(true));
            }
            entry.insert("capabilities".into(), capabilities(model));
            if old[at] {
                entry.insert("isLegacy".into(), json!(true));
            }
            Value::Object(entry)
        })
        .collect();
    listed.sort_by(|left, right| {
        compare_names(
            left["name"].as_str().unwrap_or_default(),
            right["name"].as_str().unwrap_or_default(),
        )
    });
    models_of(config, listed)
}

/// Whether the configured server is on this machine, so its CLI is this one.
fn local_server(url: &str) -> bool {
    let Some((scheme, rest)) = url.trim().split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return false;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = authority.rsplit('@').next().unwrap_or_default();
    let host = if let Some(end) = host.find(']') {
        &host[..=end]
    } else {
        host.split(':').next().unwrap_or_default()
    };
    host.eq_ignore_ascii_case("localhost")
        || host == "[::1]"
        || host
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|address| address.is_loopback())
}

/// `checkOpenCodeProviderStatus`, with the version of this machine's CLI beside
/// that of a server running on it: the two are updated apart.
pub async fn opencode_status(
    config: &ProviderConfig,
    enabled: bool,
    context: &CheckContext,
) -> Map<String, Value> {
    if !enabled {
        let mut provider = without_check(config, enabled, context);
        let limits = key_usage(config, enabled, context).await;
        provider.insert("usageLimits".into(), limits);
        return provider;
    }
    let installed = async {
        match local_server(setting(config, "serverUrl")) {
            true => binary_version(config).await.ok(),
            false => None,
        }
    };
    let checked = async {
        let (mut provider, usage) = check(config, context).await;
        let limits = usage_limits(config, context, usage).await;
        provider.insert("usageLimits".into(), limits);
        provider
    };
    let (mut provider, installed) = tokio::join!(checked, installed);
    if let Some(version) = installed {
        provider.insert("installedVersion".into(), json!(version));
    }
    provider
}

async fn check(config: &ProviderConfig, context: &CheckContext) -> (Map<String, Value>, Usage) {
    let found = if external(config) {
        server_version(config).await
    } else {
        binary_version(config).await
    };
    let version = match found {
        Ok(version) => version,
        Err(why) => return (failed(config, context, why), Usage::Failed),
    };
    if major(&version).is_some_and(|major| major < 2) {
        let mut probe = Probe::new(true, "error")
            .saying("This server runs OpenCode 2. Update OpenCode to use it.");
        probe.version = Some(version);
        let row = draft(
            false,
            true,
            context,
            models_of(config, Vec::new()),
            false,
            probe,
        );
        return (row, Usage::Old);
    }
    let (found, usage) = match ask(config, &context.checked_at).await {
        Ok((found, said)) => (found, Usage::Said(said)),
        Err(error) => (Err(error), Usage::Failed),
    };
    let (status, message, models) = match found {
        Err(_) => (
            "error",
            "OpenCode could not load its model list.".to_string(),
            models_of(config, Vec::new()),
        ),
        Ok(found) if found.is_empty() => (
            "warning",
            "OpenCode 2 is running, but it did not list any models yet.".to_string(),
            listed(config, &found),
        ),
        Ok(found) => (
            "ready",
            format!(
                "OpenCode {version} lists {} model{}.",
                found.len(),
                if found.len() == 1 { "" } else { "s" }
            ),
            listed(config, &found),
        ),
    };
    let mut probe = Probe::new(true, status).saying(message);
    probe.version = Some(version);
    if status == "ready" {
        probe.auth = json!({"status": "authenticated"});
    }
    (draft(true, true, context, models, true, probe), usage)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_release_line_drops_versions_and_keeps_sizes() {
        assert_eq!(
            release_line("claude-opus-5"),
            release_line("claude-opus-5-5")
        );
        assert_ne!(release_line("llama-3-8b"), release_line("llama-3-70b"));
    }

    #[test]
    fn openrouter_rotating_alias_is_never_paired_for_legacy_status() {
        let model = |provider_id: &str, id: &str, released: i64| OpenCode2Model {
            provider_id: provider_id.into(),
            id: id.into(),
            name: id.into(),
            provider_name: None,
            variants: Vec::new(),
            family: Some("flash".into()),
            released: Some(released),
            deprecated: false,
            price: Some(crate::opencode::catalog::OpenCodePrice {
                input: 1.0,
                output: 5.0,
                cache_read: None,
                cache_write: None,
            }),
            context_limit: None,
            input_limit: None,
            output_limit: None,
            is_default: false,
        };
        let models = vec![
            model("openrouter", "~vendor/flash-latest", 100),
            model("openrouter", "vendor/flash-2", 200),
        ];
        assert_eq!(legacy(&models), vec![false, false]);
    }
}
