//! Node's Codex status check (`CodexProvider.ts`): what a short-lived
//! `codex app-server` says of its version, account, models, skills and limits.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::Duration,
};

use serde_json::{Map, Value, json};
use tokio::time::Instant;

use super::{
    CheckContext, Probe, apply_catalog, catalog, generic_version, probe_environment, probe_timeout,
    provider, semver, with_custom_models,
};
use crate::{
    codex_exact::format_ms_iso,
    live::{
        ProviderConfig, codex,
        env::{self, Environment},
        now_ms,
        process::{Lines, Program, ProgramSpec},
    },
};

const DRIVER: &str = "codex";
const PROBE_TIMEOUT_MS: u64 = 20_000;
const DISCOVERY_MARGIN: Duration = Duration::from_millis(250);
const CONFIG_TIMEOUT: Duration = Duration::from_secs(3);
const CATALOG_REFRESH_TIMEOUT: Duration = Duration::from_secs(3);
const CATALOG_REFRESH_POLL: Duration = Duration::from_millis(100);
const FORCE_KILL_AFTER: Duration = Duration::from_secs(2);
/// The longest line taken from the app-server.
const MAX_LINE: usize = 64 * 1024 * 1024;

/// Where an instance's Codex keeps its login and history.
#[derive(Debug, Clone)]
pub struct CodexHome {
    /// The home the instance shares, which names its sessions.
    pub shared: String,
    /// The home the program is started with, when the settings name one.
    pub effective: Option<String>,
}

impl CodexHome {
    pub fn continuation_key(&self) -> String {
        format!("codex:home:{}", self.shared)
    }
}

fn resolve(path: &str) -> String {
    std::path::absolute(path)
        .map(|path| path.components().collect::<PathBuf>())
        .map_or_else(
            |_| path.to_string(),
            |path| path.to_string_lossy().into_owned(),
        )
}

/// `resolveCodexHomeLayout`, after the driver takes `CODEX_HOME` from the
/// instance's environment when the settings name no home.
pub fn codex_home(config: &ProviderConfig) -> CodexHome {
    let merged = env::merge_instance(&config.host_environment, &config.instance_environment);
    let home = env::home_directory(&config.host_environment);
    let set = Some(config.home_path.trim())
        .filter(|path| !path.is_empty())
        .or_else(|| {
            env::lookup(&merged, "CODEX_HOME")
                .map(str::trim)
                .filter(|path| !path.is_empty())
        });
    match set {
        Some(path) => {
            let shared = resolve(&env::expand_home(path, &home));
            CodexHome {
                effective: Some(shared.clone()),
                shared,
            }
        }
        None => CodexHome {
            shared: resolve(&Path::new(&home).join(".codex").to_string_lossy()),
            effective: None,
        },
    }
}

fn presentation() -> Value {
    json!({
        "displayName": "Codex",
        "showInteractionModeToggle": true,
        "reportsContextWindow": true,
    })
}

fn slash_commands() -> Value {
    json!([
        { "name": "compact", "description": "Summarize the conversation and reduce context usage" },
        {
            "name": "goal",
            "description": "Set a goal Codex keeps working toward until it is done",
            "input": { "hint": "Objective, or pause, resume, clear" },
        },
        {
            "name": "feedback",
            "description": "Send this thread and Codex logs to OpenAI",
            "input": { "hint": "Describe the issue (optional)" },
        },
    ])
}

fn family(slug: &str) -> &str {
    if slug.starts_with("openai.gpt-") {
        &slug["openai.".len()..]
    } else {
        slug
    }
}

fn custom_only(config: &ProviderConfig) -> Vec<Value> {
    with_custom_models(Vec::new(), &config.settings["customModels"], &Value::Null)
}

/// The manifest's say on a draft, and the driver's setup actions.
fn finish(mut draft: Map<String, Value>, config: &ProviderConfig) -> Map<String, Value> {
    let listed = catalog(DRIVER, now_ms()).unwrap_or_default();
    let version = draft
        .get("version")
        .and_then(Value::as_str)
        .map(|version| version.strip_prefix('v').unwrap_or(version).to_string())
        .filter(|version| semver::is_version(version));
    let models: Vec<Value> = draft
        .get("models")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    // Codex leaves out models released after it was.
    let needing_update: Vec<Value> = version.map_or_else(Vec::new, |version| {
        let offered: Vec<&str> = models
            .iter()
            .filter_map(|model| model["slug"].as_str())
            .map(family)
            .collect();
        listed
            .models
            .iter()
            .filter(|entry| !entry.legacy && !offered.contains(&family(&entry.slug)))
            .filter_map(|entry| {
                let minimum = entry.adapter["codex"]["minVersion"].as_str()?.trim();
                if !semver::is_version(minimum)
                    || semver::compare(&version, minimum) != std::cmp::Ordering::Less
                {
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
    let models = apply_catalog(models, &listed, family);
    draft.insert("models".into(), Value::Array(models));
    if !needing_update.is_empty() {
        draft.insert("updateRequiredModels".into(), Value::Array(needing_update));
    }
    let binary = config.binary_path.trim();
    draft.insert(
        "setup".into(),
        json!({
            "canAuthenticate": true,
            // Ocean's own download of a managed Codex is not ported.
            "canInstall": (binary.is_empty() || binary == "codex")
                && config.settings["setupMode"] != "managed",
        }),
    );
    draft
}

/// What an instance shows before its first check.
pub fn pending_codex(
    config: &ProviderConfig,
    enabled: bool,
    context: &CheckContext,
) -> Map<String, Value> {
    let (message, commands) = if enabled {
        (
            "Codex provider status has not been checked in this session yet.",
            slash_commands(),
        )
    } else {
        ("Codex is disabled in Ocean settings.", json!([]))
    };
    let probe = Probe::new(false, "warning").saying(message);
    finish(
        provider(
            presentation(),
            enabled,
            context,
            custom_only(config),
            commands,
            json!([]),
            probe,
        ),
        config,
    )
}

/// An error the app-server answered a request with, or the reason it could not.
pub(crate) struct Failed {
    pub code: Option<i64>,
    pub message: String,
}

/// A short conversation with `codex app-server`.
pub(crate) struct Server {
    program: Program,
    lines: Lines,
    next: u64,
    answered: HashMap<u64, Result<Value, Failed>>,
    /// The parameters of each finished sign-in the program has told of.
    signed_in: Vec<Value>,
}

impl Server {
    pub(crate) fn new(program: Program, lines: Lines) -> Self {
        Self {
            program,
            lines,
            next: 0,
            answered: HashMap::new(),
            signed_in: Vec::new(),
        }
    }

    /// Sends a message that has no answer.
    pub(crate) async fn notify(&self, method: &str) {
        let _ = self
            .program
            .send(json!({ "method": method }).to_string())
            .await;
    }

    pub(crate) async fn stop(&self, grace: Duration) {
        self.program.stop(grace).await;
    }

    /// The next `account/login/completed`, or why the program ended.
    pub(crate) async fn sign_in_completed(&mut self) -> Result<Value, Failed> {
        loop {
            if !self.signed_in.is_empty() {
                return Ok(self.signed_in.remove(0));
            }
            match self.lines.next().await {
                Ok(Some(line)) => self.take(&line),
                _ => return Err(self.exited().await),
            }
        }
    }

    /// Resolves when the program's output ends.
    pub(crate) async fn ended(&mut self) -> Failed {
        while let Ok(Some(line)) = self.lines.next().await {
            self.take(&line);
        }
        self.exited().await
    }

    pub(crate) async fn send(&mut self, method: &str, params: Option<Value>) -> u64 {
        self.next += 1;
        let mut request = json!({ "id": self.next, "method": method });
        if let Some(params) = params {
            request["params"] = params;
        }
        // A program that stopped reading is noticed when the reply is awaited.
        let _ = self.program.send(request.to_string()).await;
        self.next
    }

    /// Why the program ended, as Node words it.
    async fn exited(&self) -> Failed {
        let code = tokio::time::timeout(FORCE_KILL_AFTER, self.program.exit_code())
            .await
            .ok()
            .flatten();
        let mut message = match code {
            Some(code) => format!("Codex App Server process exited with code {code}"),
            None => "Codex App Server process exited".to_string(),
        };
        let stderr = self.program.stderr_tail();
        if !stderr.trim().is_empty() {
            message.push_str(": ");
            message.push_str(stderr.trim());
        }
        Failed {
            code: None,
            message,
        }
    }

    /// Keeps the reply or finished sign-in a line holds.
    fn take(&mut self, line: &str) {
        let Ok(message) = serde_json::from_str::<Value>(line) else {
            return;
        };
        if message["method"] == "account/login/completed" {
            self.signed_in.push(message["params"].clone());
        }
        // Its requests and other notifications are not part of these calls.
        let Some(answered) = message["id"]
            .as_u64()
            .filter(|_| message["method"].is_null())
        else {
            return;
        };
        let answer = match &message["error"] {
            Value::Null => Ok(message["result"].clone()),
            error => Err(Failed {
                code: error["code"].as_i64(),
                message: error["message"].as_str().unwrap_or_default().to_string(),
            }),
        };
        self.answered.insert(answered, answer);
    }

    /// The reply to request `id`; `None` when `deadline` passes first.
    pub(crate) async fn reply(
        &mut self,
        id: u64,
        deadline: Instant,
    ) -> Option<Result<Value, Failed>> {
        loop {
            if let Some(answer) = self.answered.remove(&id) {
                return Some(answer);
            }
            match tokio::time::timeout_at(deadline, self.lines.next()).await {
                Err(_) => return None,
                Ok(Ok(Some(line))) => self.take(&line),
                Ok(_) => return Some(Err(self.exited().await)),
            }
        }
    }
}

fn effort_label(effort: &str) -> &str {
    match effort {
        "none" => "None",
        "minimal" => "Minimal",
        "low" => "Low",
        "medium" => "Medium",
        "high" => "High",
        "xhigh" => "Extra High",
        "max" => "Max",
        "ultra" => "Ultra",
        "persistent" => "Persistent",
        other => other,
    }
}

fn program_label(program: &str) -> &str {
    match program {
        "standard" => "Standard",
        "daybreakBlue" => "Daybreak Blue",
        "daybreakRed" => "Daybreak Red",
        other => other,
    }
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn items(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

/// One `model/list` entry as a `ServerProviderModel`.
fn model(listed: &Value) -> Value {
    let slug = text(&listed["model"]);
    let preferred = if family(slug) == "gpt-6-astra" {
        "medium"
    } else {
        text(&listed["defaultReasoningEffort"])
    };
    let mut options = Vec::new();
    let efforts: Vec<Value> = items(&listed["supportedReasoningEfforts"])
        .iter()
        .map(|entry| {
            let effort = text(&entry["reasoningEffort"]);
            let mut option = json!({ "id": effort, "label": effort_label(effort) });
            if effort == preferred {
                option["isDefault"] = json!(true);
            }
            option
        })
        .collect();
    if !efforts.is_empty() {
        let chosen = efforts
            .iter()
            .find(|option| option["isDefault"] == true)
            .map(|option| option["id"].clone());
        let mut descriptor = json!({
            "id": "reasoningEffort",
            "label": "Reasoning",
            "type": "select",
            "options": efforts,
        });
        if let Some(chosen) = chosen.filter(|id| !text(id).is_empty()) {
            descriptor["currentValue"] = chosen;
        }
        options.push(descriptor);
    }
    let tiers: Vec<Value> = if items(&listed["serviceTiers"]).is_empty() {
        items(&listed["additionalSpeedTiers"])
            .iter()
            .map(|id| {
                let id = text(id);
                let name = if id == "fast" { "Fast" } else { id };
                json!({ "id": id, "name": name, "description": "" })
            })
            .collect()
    } else {
        items(&listed["serviceTiers"]).to_vec()
    };
    if !tiers.is_empty() {
        let chosen = listed["defaultServiceTier"]
            .as_str()
            .filter(|wanted| tiers.iter().any(|tier| tier["id"] == *wanted))
            .unwrap_or("default");
        let mut standard = json!({ "id": "default", "label": "Standard" });
        if chosen == "default" {
            standard["isDefault"] = json!(true);
        }
        let mut offered = vec![standard];
        offered.extend(tiers.iter().map(|tier| {
            let id = text(&tier["id"]);
            let description = if id == "ultrafast" {
                "Even faster, more expensive"
            } else {
                text(&tier["description"])
            };
            let mut option = json!({ "id": id, "label": tier["name"] });
            if !description.is_empty() {
                option["description"] = json!(description);
            }
            if chosen == id {
                option["isDefault"] = json!(true);
            }
            option
        }));
        options.push(json!({
            "id": "serviceTier",
            "label": "Service Tier",
            "type": "select",
            "options": offered,
            "currentValue": chosen,
        }));
    }
    let programs: Vec<&str> = items(&listed["availableAccessPrograms"]["cyber"])
        .iter()
        .filter_map(Value::as_str)
        .collect();
    if !programs.is_empty() {
        let standard = programs.contains(&"standard");
        let chosen = if standard { "standard" } else { programs[0] };
        let mut all = programs.clone();
        if !standard {
            all.insert(0, "standard");
        }
        let offered: Vec<Value> = all
            .iter()
            .map(|program| {
                let mut option = json!({ "id": program, "label": program_label(program) });
                if *program == chosen {
                    option["isDefault"] = json!(true);
                }
                option
            })
            .collect();
        options.push(json!({
            "id": "cyberAccessProgram",
            "label": "Cyber Access",
            "type": "select",
            "options": offered,
            "currentValue": chosen,
        }));
    }
    let mut model = json!({
        "slug": slug,
        "name": listed["displayName"],
        "isCustom": false,
        "capabilities": { "optionDescriptors": options },
    });
    if listed["isDefault"] == true {
        model["isDefault"] = json!(true);
    }
    if items(&listed["inputModalities"])
        .iter()
        .any(|modality| modality == "audio")
    {
        model["supportsAudioInput"] = json!(true);
    }
    model
}

/// Runs `update` on every select option of `id`.
fn each_descriptor(
    models: &mut [Value],
    id: &str,
    mut update: impl FnMut(&mut Value, bool) -> bool,
) {
    for model in models {
        let custom = model["isCustom"] == true;
        let Some(options) = model["capabilities"]["optionDescriptors"].as_array_mut() else {
            continue;
        };
        options.retain_mut(|option| {
            if option["id"] != id || option["type"] != "select" {
                return true;
            }
            update(option, custom)
        });
    }
}

/// `withConfiguredSelectDefault`.
fn choose(option: &mut Value, value: &str) {
    option["currentValue"] = json!(value);
    for choice in option["options"].as_array_mut().into_iter().flatten() {
        let chosen = choice["id"] == value;
        if let Some(fields) = choice.as_object_mut() {
            fields.remove("isDefault");
            if chosen {
                fields.insert("isDefault".into(), json!(true));
            }
        }
    }
}

/// What the config says of the cyber access programs.
struct CyberAccess {
    /// `None` when `config/read` failed.
    daybreak: Option<bool>,
    unavailable: bool,
}

/// The preferred default model, the configured service tier and cyber access.
fn configured(
    mut models: Vec<Value>,
    service_tier: Option<&str>,
    cyber: &CyberAccess,
) -> Vec<Value> {
    const PREFERRED: [&str; 4] = [
        "gpt-6.3-astra",
        "gpt-6-astra",
        "gpt-5.6-sol",
        "gpt-5.6-terra",
    ];
    let preferred = PREFERRED.iter().find_map(|wanted| {
        models
            .iter()
            .find(|model| model["isCustom"] != true && family(text(&model["slug"])) == *wanted)
            .map(|model| model["slug"].clone())
    });
    if let Some(preferred) = preferred {
        for model in &mut models {
            let chosen = model["slug"] == preferred;
            if let Some(fields) = model.as_object_mut() {
                if chosen {
                    fields.insert("isDefault".into(), json!(true));
                } else {
                    fields.remove("isDefault");
                }
            }
        }
    }
    if let Some(tier) = service_tier.filter(|tier| !tier.is_empty()) {
        each_descriptor(&mut models, "serviceTier", |option, _| {
            let chosen = items(&option["options"])
                .iter()
                .find(|choice| {
                    choice["id"] == tier || (tier == "fast" && choice["id"] == "priority")
                })
                .map(|choice| text(&choice["id"]).to_string());
            if let Some(chosen) = chosen {
                choose(option, &chosen);
            }
            true
        });
    }
    each_descriptor(&mut models, "cyberAccessProgram", |option, custom| {
        if custom || cyber.unavailable {
            return false;
        }
        if cyber.daybreak.is_none() {
            if let Some(fields) = option.as_object_mut() {
                fields.remove("currentValue");
            }
            for choice in option["options"].as_array_mut().into_iter().flatten() {
                if let Some(fields) = choice.as_object_mut() {
                    fields.remove("isDefault");
                }
            }
        }
        true
    });
    if cyber.daybreak == Some(true) {
        each_descriptor(&mut models, "cyberAccessProgram", |option, _| {
            let chosen = ["daybreakBlue", "daybreakRed"].into_iter().find(|program| {
                items(&option["options"])
                    .iter()
                    .any(|choice| choice["id"] == *program)
            });
            if let Some(chosen) = chosen {
                choose(option, chosen);
            }
            true
        });
    }
    models
}

/// `parseCodexSkillsListResponse`: the folder's own skills, else all of them.
fn skills(response: &Value, cwd: &str) -> Vec<Value> {
    let entries = items(&response["data"]);
    let listed: Vec<&Value> = match entries.iter().find(|entry| entry["cwd"] == cwd) {
        Some(entry) => items(&entry["skills"]).iter().collect(),
        None => entries
            .iter()
            .flat_map(|entry| items(&entry["skills"]))
            .collect(),
    };
    listed
        .into_iter()
        .map(|skill| {
            let mut parsed = json!({
                "name": skill["name"],
                "path": skill["path"],
                "enabled": skill["enabled"],
            });
            let interface = &skill["interface"];
            let short = skill["shortDescription"]
                .as_str()
                .or_else(|| interface["shortDescription"].as_str());
            for (field, value) in [
                ("description", skill["description"].as_str()),
                ("scope", skill["scope"].as_str()),
                ("displayName", interface["displayName"].as_str()),
                ("shortDescription", short),
            ] {
                if let Some(value) = value.filter(|value| !value.is_empty()) {
                    parsed[field] = json!(value);
                }
            }
            parsed
        })
        .collect()
}

/// `codexSupportedRuntimeModes`: the modes managed requirements allow.
fn supported_modes(requirements: &Value) -> Option<Value> {
    let allowed = requirements["requirements"]["allowedSandboxModes"].as_array()?;
    let modes: Vec<&str> = [
        ("approval-required", "read-only"),
        ("auto-accept-edits", "workspace-write"),
        ("auto", "workspace-write"),
        ("full-access", "danger-full-access"),
    ]
    .into_iter()
    .filter(|(_, sandbox)| allowed.iter().any(|mode| mode == sandbox))
    .map(|(mode, _)| mode)
    .collect();
    (!modes.is_empty()).then(|| json!(modes))
}

fn plan_label(plan: &str) -> Option<&'static str> {
    Some(match plan {
        "free" => "ChatGPT Free Subscription",
        "go" => "ChatGPT Go Subscription",
        "plus" => "ChatGPT Plus Subscription",
        "pro" => "ChatGPT Pro 200 Subscription",
        "prolite" => "ChatGPT Pro 100 Subscription",
        "promax" => "ChatGPT Pro 500 Subscription",
        "self_serve_business_prolite" => "ChatGPT Business Premium Subscription",
        "team" | "self_serve_business_usage_based" | "business" => "ChatGPT Business Subscription",
        "ent26" | "enterprise_cbp_automation" | "enterprise_cbp_usage_based" | "enterprise" => {
            "ChatGPT Enterprise Subscription"
        }
        "edu" | "edu_plus" | "edu_pro" => "ChatGPT Edu Subscription",
        "unknown" => "ChatGPT Subscription",
        _ => return None,
    })
}

/// `codexRouteBaseUrl`: `Some(None)` is Codex's own OpenAI default, `None` a
/// route that cannot be read.
fn route_url(config: &Value) -> Option<Option<&str>> {
    if !config.is_object() {
        return None;
    }
    let provider = config["model_provider"].as_str().unwrap_or("openai");
    if provider == "openai" {
        return Some(
            config["openai_base_url"]
                .as_str()
                .filter(|url| !url.is_empty()),
        );
    }
    let listed = config["model_providers"].get(provider)?;
    Some(listed["base_url"].as_str())
}

/// `routesToNativeOpenai`.
fn native_openai(config: &Value) -> bool {
    match route_url(config) {
        None => false,
        Some(None) => true,
        Some(Some(base)) => url::Url::parse(base).is_ok_and(|url| {
            url.scheme() == "https"
                && matches!(url.host_str(), Some("api.openai.com" | "chatgpt.com"))
        }),
    }
}

/// `codexCustomEndpoint`: a custom route's origin, never its path or secrets.
fn custom_endpoint(config: &Value) -> Option<String> {
    let url = url::Url::parse(route_url(config)??).ok()?;
    (matches!(url.scheme(), "http" | "https") && !native_openai(config))
        .then(|| url.origin().ascii_serialization())
}

/// `codexRoutesSpendNativeQuota`: a stored login does not mean this
/// provider's traffic spends its quota.
fn spends_native_quota(account: &Value, config: &Value) -> bool {
    account["requiresOpenaiAuth"] == true
        && account["account"]["type"] != "apiKey"
        && native_openai(config)
}

/// `models_cache.json`'s `fetched_at`, which app-server rewrites at startup.
async fn catalog_fetched_at(codex_home: &str) -> Option<i64> {
    let text = tokio::fs::read_to_string(Path::new(codex_home).join("models_cache.json"))
        .await
        .ok()?;
    let stamp: Value = serde_json::from_str(&text).ok()?;
    super::date_ms(stamp["fetched_at"].as_str()?)
}

/// Every page of `model/list`; `None` when the deadline passes.
async fn all_models(server: &mut Server, deadline: Instant) -> Result<Option<Vec<Value>>, Failed> {
    let mut models = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let params = match &cursor {
            Some(cursor) => json!({ "cursor": cursor }),
            None => json!({}),
        };
        let id = server.send("model/list", Some(params)).await;
        let Some(response) = server.reply(id, deadline).await else {
            return Ok(None);
        };
        let response = response?;
        models.extend(items(&response["data"]).iter().map(model));
        cursor = response["nextCursor"]
            .as_str()
            .filter(|cursor| !cursor.is_empty())
            .map(String::from);
        if cursor.is_none() {
            return Ok(Some(models));
        }
    }
}

/// What the app-server said.
struct Snapshot {
    account: Value,
    version: Option<String>,
    models: Option<Vec<Value>>,
    skills: Vec<Value>,
    config: Option<Value>,
    native_usage: bool,
    rate_limits: Option<Result<Value, Failed>>,
    supported_modes: Option<Value>,
}

async fn converse(
    server: &mut Server,
    client_version: &str,
    cwd: &str,
    deadline: Instant,
) -> Result<Option<Snapshot>, Failed> {
    let spawned_at = now_ms();
    let initialize = server
        .send(
            "initialize",
            Some(json!({
                "capabilities": { "experimentalApi": true },
                "clientInfo": { "name": "Ocean", "title": "Ocean", "version": client_version },
            })),
        )
        .await;
    let Some(initialized) = server.reply(initialize, deadline).await else {
        return Ok(None);
    };
    let initialized = initialized?;
    let _ = server
        .program
        .send(json!({ "method": "initialized" }).to_string())
        .await;
    let version = initialized["userAgent"]
        .as_str()
        .and_then(|agent| agent.split_once('/'))
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .map(String::from);
    let codex_home = text(&initialized["codexHome"]).to_string();

    let account = server.send("account/read", Some(json!({}))).await;
    let Some(account) = server.reply(account, deadline).await else {
        return Ok(None);
    };
    let account = account?;
    let mut snapshot = Snapshot {
        version,
        models: Some(Vec::new()),
        skills: Vec::new(),
        config: None,
        native_usage: false,
        rate_limits: None,
        supported_modes: None,
        account,
    };
    if snapshot.account["account"].is_null() && snapshot.account["requiresOpenaiAuth"] == true {
        return Ok(Some(snapshot));
    }

    // Optional discovery must finish before the whole check's deadline.
    let discovery = deadline - DISCOVERY_MARGIN;
    let asked_skills = server
        .send("skills/list", Some(json!({ "cwds": [cwd] })))
        .await;
    let asked_config = server
        .send("config/read", Some(json!({ "includeLayers": false })))
        .await;
    let config_deadline = discovery.min(Instant::now() + CONFIG_TIMEOUT);
    let asked_requirements = server.send("configRequirements/read", None).await;

    snapshot.models = all_models(server, discovery).await?;
    if snapshot.account["account"]["type"] == "chatgpt" && snapshot.models.is_some() {
        // The catalog is refreshed online at startup; list again once it has been.
        let until = discovery.min(Instant::now() + CATALOG_REFRESH_TIMEOUT);
        let mut refreshed = false;
        while Instant::now() < until {
            if catalog_fetched_at(&codex_home)
                .await
                .is_some_and(|at| at >= spawned_at)
            {
                refreshed = true;
                break;
            }
            tokio::time::sleep(CATALOG_REFRESH_POLL).await;
        }
        if refreshed && let Some(models) = all_models(server, discovery).await? {
            snapshot.models = Some(models);
        }
    }
    if let Some(response) = server.reply(asked_skills, discovery).await {
        snapshot.skills = skills(&response?, cwd);
    }
    snapshot.config = server
        .reply(asked_config, config_deadline)
        .await
        .and_then(Result::ok)
        .map(|response| response["config"].clone());
    snapshot.native_usage = snapshot
        .config
        .as_ref()
        .is_some_and(|config| spends_native_quota(&snapshot.account, config));
    if snapshot.native_usage {
        let asked = server
            .send("account/rateLimits/read", Some(Value::Null))
            .await;
        snapshot.rate_limits = Some(server.reply(asked, discovery).await.unwrap_or_else(|| {
            Err(Failed {
                code: None,
                message: "Codex did not answer the usage request.".into(),
            })
        }));
    }
    snapshot.supported_modes = server
        .reply(
            asked_requirements,
            discovery.min(Instant::now() + CONFIG_TIMEOUT),
        )
        .await
        .and_then(Result::ok)
        .and_then(|response| supported_modes(&response));
    Ok(Some(snapshot))
}

/// `codexRateLimitsFailureMessage`.
fn rate_limit_failure(failed: &Failed) -> String {
    match failed.code {
        Some(code) => format!("Codex could not read usage (JSON-RPC {code})."),
        None if failed
            .message
            .starts_with("Codex App Server process exited") =>
        {
            "Codex exited before it could report usage.".into()
        }
        None => "Codex did not answer the usage request.".into(),
    }
}

fn iso_from_seconds(value: &Value) -> Option<String> {
    let seconds = value
        .as_f64()
        .filter(|value| value.is_finite() && *value > 0.0)?;
    Some(format_ms_iso((seconds * 1000.0) as i64))
}

fn percent(value: f64) -> Value {
    let clamped = value.clamp(0.0, 100.0);
    if clamped.fract() == 0.0 {
        json!(clamped as i64)
    } else {
        json!(clamped)
    }
}

/// `codexRateLimitsToLimits`.
fn usage_limits(rate_limits: &Value, checked_at: &str) -> Value {
    let by_id = &rate_limits["rateLimitsByLimitId"]["codex"];
    let snapshot = if by_id.is_null() {
        &rate_limits["rateLimits"]
    } else {
        by_id
    };
    let mut windows: Vec<(u8, String, Value)> = Vec::new();
    // A model's own limits stay out of the main allowance.
    if snapshot["limitId"]
        .as_str()
        .is_none_or(|id| id.is_empty() || id == "codex")
    {
        let monthly_plan = snapshot["planType"] == "free" || snapshot["planType"] == "go";
        for (id, fallback) in [
            ("primary", if monthly_plan { 30 * 24 * 60 } else { 5 * 60 }),
            ("secondary", 7 * 24 * 60),
        ] {
            let window = &snapshot[id];
            let Some(used) = window["usedPercent"].as_f64() else {
                continue;
            };
            let minutes = window["windowDurationMins"].as_i64().unwrap_or(fallback);
            let (rank, kind, label) = if minutes >= 30 * 24 * 60 {
                (2, "monthly", "Monthly")
            } else if minutes >= 7 * 24 * 60 {
                (1, "weekly", "Weekly")
            } else {
                (0, "session", "Session")
            };
            let mut entry = json!({
                "id": id,
                "kind": kind,
                "label": label,
                "usedPercent": percent(used),
                "windowDurationMins": minutes,
            });
            if let Some(resets) = iso_from_seconds(&window["resetsAt"]) {
                entry["resetsAt"] = json!(resets);
            }
            windows.push((rank, id.to_string(), entry));
        }
        let individual = &snapshot["individualLimit"];
        if let Some(remaining) = individual["remainingPercent"].as_f64() {
            let mut entry = json!({
                "id": "individual",
                "kind": "monthly",
                "label": "Monthly credit limit",
                "usedPercent": percent(100.0 - remaining),
            });
            if let Some(resets) = iso_from_seconds(&individual["resetsAt"]) {
                entry["resetsAt"] = json!(resets);
            }
            windows.push((2, "individual".into(), entry));
        }
    }
    windows.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    let windows: Vec<Value> = windows.into_iter().map(|(_, _, entry)| entry).collect();
    let mut limits = json!({ "checkedAt": checked_at, "windows": windows });
    let summary = &rate_limits["rateLimitResetCredits"];
    if let Some(available) = summary["availableCount"].as_i64() {
        let next = items(&summary["credits"])
            .iter()
            .filter(|credit| credit["status"] == "available")
            .filter_map(|credit| credit["expiresAt"].as_i64())
            .min();
        let mut credits = json!({ "availableCount": available.max(0) });
        if let Some(expires) = next.and_then(|at| iso_from_seconds(&json!(at))) {
            credits["nextExpiresAt"] = json!(expires);
        }
        limits["resetCredits"] = credits;
    }
    limits
}

fn unavailable(checked_at: &str, reason: &str, message: Option<String>) -> Value {
    let mut unavailable = json!({ "reason": reason });
    if let Some(message) = message {
        unavailable["message"] = json!(message);
    }
    json!({ "checkedAt": checked_at, "windows": [], "unavailable": unavailable })
}

fn draft_of(
    snapshot: Snapshot,
    config: &ProviderConfig,
    home: &CodexHome,
    context: &CheckContext,
) -> Map<String, Value> {
    let account = &snapshot.account["account"];
    let limits = snapshot
        .rate_limits
        .as_ref()
        .and_then(|read| read.as_ref().ok());
    let kind = account["type"].as_str();
    let label = match kind {
        Some("apiKey") => Some("OpenAI API Key"),
        Some("amazonBedrock") => Some("Amazon Bedrock"),
        Some("gcp") => Some("Google Cloud Vertex AI"),
        Some("chatgpt") => limits
            .and_then(|limits| limits["rateLimits"]["planType"].as_str())
            .filter(|plan| *plan != "unknown")
            .and_then(plan_label)
            .or_else(|| account["planType"].as_str().and_then(plan_label)),
        _ => None,
    };
    let status = if account.is_null() {
        "unknown"
    } else {
        "authenticated"
    };
    let mut auth = json!({ "status": status });
    let email = account["email"]
        .as_str()
        .filter(|_| kind == Some("chatgpt"))
        .filter(|email| !email.is_empty());
    let workspace = limits
        .and_then(|limits| limits["accountId"].as_str())
        .map(str::trim)
        .filter(|id| !id.is_empty());
    for (field, value) in [
        ("type", kind),
        ("label", label),
        ("email", email),
        ("workspaceId", workspace),
    ] {
        if let Some(value) = value {
            auth[field] = json!(value);
        }
    }
    let signed_out = account.is_null() && snapshot.account["requiresOpenaiAuth"] == true;
    let message = signed_out.then(|| match &home.effective {
        Some(path) => format!(
            "Codex CLI is not signed in. Sign in from Codex's provider settings, or run `codex login` with CODEX_HOME set to {}.",
            json!(path)
        ),
        None => "Codex CLI is not signed in. Sign in from Codex's provider settings, or run `codex login`.".to_string(),
    });
    if signed_out {
        auth = json!({ "status": "unauthenticated" });
    }
    let checked_at = context.checked_at.as_str();
    let usage = if !snapshot.native_usage && message.is_none() {
        unavailable(checked_at, "unsupported", None)
    } else {
        match &snapshot.rate_limits {
            Some(Ok(read)) => usage_limits(read, checked_at),
            failed => {
                let said = match failed {
                    Some(Err(failed)) => Some(rate_limit_failure(failed)),
                    _ => message.clone(),
                };
                unavailable(checked_at, "probeFailed", said)
            }
        }
    };
    let cyber_config = snapshot.config.as_ref();
    let cyber = CyberAccess {
        daybreak: cyber_config.map(|config| config["daybreak"] == true),
        // An unread config cannot rule out an API key with the programs turned off.
        unavailable: kind == Some("apiKey")
            && cyber_config
                .is_none_or(|config| config["features"]["api_key_cyber_access_programs"] == false),
    };
    let fallback = snapshot
        .models
        .iter()
        .flatten()
        .find(|model| !model["capabilities"].is_null())
        .map_or(Value::Null, |model| model["capabilities"].clone());
    let models = with_custom_models(
        snapshot.models.clone().unwrap_or_default(),
        &config.settings["customModels"],
        &fallback,
    );
    let service_tier = cyber_config.and_then(|config| config["service_tier"].as_str());
    let models = configured(models, service_tier, &cyber);
    let endpoint = cyber_config.and_then(custom_endpoint);
    if let Some(endpoint) = endpoint {
        auth["endpoint"] = json!(endpoint);
    }
    let catalog_missing = snapshot.models.is_none();
    let state = if catalog_missing {
        "warning"
    } else if signed_out {
        "error"
    } else {
        "ready"
    };
    let mut probe = Probe::new(true, state);
    probe.version = snapshot.version.clone();
    probe.auth = auth;
    probe.message = message.or_else(|| {
        catalog_missing.then(|| "Codex did not return its model catalog in time.".to_string())
    });
    probe.usage_limits = Some(usage);
    let mut presentation = presentation();
    if let Some(modes) = snapshot.supported_modes {
        presentation["supportedRuntimeModes"] = modes;
    }
    provider(
        presentation,
        true,
        context,
        models,
        slash_commands(),
        Value::Array(snapshot.skills),
        probe,
    )
}

/// The version `--version` names, for a program too old to initialize.
async fn cli_version(
    program: &str,
    environment: &Environment,
    cwd: &Path,
    deadline: Duration,
) -> Option<String> {
    match super::run(program, &["--version"], environment, Some(cwd), deadline).await {
        super::Ran::Done {
            code: Some(0),
            output,
            ..
        } => generic_version(&output),
        _ => None,
    }
}

/// `checkCodexProviderStatus`, with the model catalog and setup actions the
/// driver adds.
/// Calls `account/rateLimitResetCredit/consume` on a fresh `codex app-server`.
pub async fn consume_reset_credit(
    config: &ProviderConfig,
    idempotency_key: &str,
) -> Option<String> {
    let home = codex_home(config);
    let binary = match config.binary_path.trim() {
        "" => "codex".to_string(),
        path => env::expand_home(path, &env::home_directory(&config.host_environment)),
    };
    let mut launch = config.clone();
    launch.binary_path = binary.clone();
    launch.home_path = home.effective.unwrap_or_default();
    let environment = probe_environment(codex::environment(&launch));
    let timeout = Duration::from_secs(20);
    let spec = |args| ProgramSpec {
        max_line: MAX_LINE,
        write_timeout: timeout,
        program: binary.clone(),
        args,
        environment: environment.clone(),
        cwd: Some(config.server_cwd.clone()),
    };
    let args = codex::arguments(&launch, spec(Vec::new()), timeout).await;
    let (program, lines) = Program::start(spec(args), None).ok()?;
    let mut server = Server::new(program, lines);
    let deadline = Instant::now() + timeout;
    let answered = async {
        let initialize = server
            .send(
                "initialize",
                Some(json!({
                    "capabilities": { "experimentalApi": true },
                    "clientInfo": { "name": "Ocean", "title": "Ocean", "version": config.client_version },
                })),
            )
            .await;
        server.reply(initialize, deadline).await?.ok()?;
        server.notify("initialized").await;
        let asked = server
            .send(
                "account/rateLimitResetCredit/consume",
                Some(json!({ "idempotencyKey": idempotency_key })),
            )
            .await;
        server.reply(asked, deadline).await?.ok()
    }
    .await;
    server.program.stop(FORCE_KILL_AFTER).await;
    let outcome = answered
        .as_ref()
        .and_then(|response| response["outcome"].as_str())?;
    matches!(
        outcome,
        "reset" | "nothingToReset" | "noCredit" | "alreadyRedeemed"
    )
    .then(|| outcome.to_string())
}

/// `probeSkills`: what `codex app-server` lists for `cwd`. `None` when it does
/// not answer.
pub(super) async fn codex_folder_skills(config: &ProviderConfig, cwd: &str) -> Option<Vec<Value>> {
    let home = codex_home(config);
    let binary = match config.binary_path.trim() {
        "" => "codex".to_string(),
        path => env::expand_home(path, &env::home_directory(&config.host_environment)),
    };
    let mut launch = config.clone();
    launch.binary_path = binary.clone();
    launch.home_path = home.effective.unwrap_or_default();
    let environment = probe_environment(codex::environment(&launch));
    let timeout = probe_timeout(DRIVER, PROBE_TIMEOUT_MS, &environment);
    let spec = |args| ProgramSpec {
        max_line: MAX_LINE,
        write_timeout: timeout,
        program: binary.clone(),
        args,
        environment: environment.clone(),
        cwd: Some(config.server_cwd.clone()),
    };
    let args = codex::arguments(&launch, spec(Vec::new()), timeout).await;
    let (program, lines) = Program::start(spec(args), None).ok()?;
    let mut server = Server::new(program, lines);
    let deadline = Instant::now() + timeout;
    let answered = async {
        let initialize = server
            .send(
                "initialize",
                Some(json!({
                    "capabilities": { "experimentalApi": true },
                    "clientInfo": { "name": "Ocean", "title": "Ocean", "version": config.client_version },
                })),
            )
            .await;
        server.reply(initialize, deadline).await?.ok()?;
        server.notify("initialized").await;
        let asked = server
            .send(
                "skills/list",
                Some(json!({ "cwds": [cwd], "forceReload": true })),
            )
            .await;
        server.reply(asked, deadline).await?.ok()
    }
    .await;
    server.program.stop(FORCE_KILL_AFTER).await;
    answered.map(|response| skills(&response, cwd))
}

pub async fn codex_status(
    config: &ProviderConfig,
    enabled: bool,
    context: &CheckContext,
) -> Map<String, Value> {
    if !enabled {
        return pending_codex(config, false, context);
    }
    let home = codex_home(config);
    let binary = match config.binary_path.trim() {
        "" => "codex".to_string(),
        path => env::expand_home(path, &env::home_directory(&config.host_environment)),
    };
    let mut launch = config.clone();
    launch.binary_path = binary.clone();
    launch.home_path = home.effective.clone().unwrap_or_default();
    let environment = probe_environment(codex::environment(&launch));
    let timeout = probe_timeout(DRIVER, PROBE_TIMEOUT_MS, &environment);
    let cwd = config.server_cwd.to_string_lossy().into_owned();
    let spec = ProgramSpec {
        max_line: MAX_LINE,
        write_timeout: timeout,
        program: binary.clone(),
        args: Vec::new(),
        environment: environment.clone(),
        cwd: Some(config.server_cwd.clone()),
    };
    let args = codex::arguments(&launch, spec, timeout).await;
    let started = Program::start(
        ProgramSpec {
            max_line: MAX_LINE,
            write_timeout: timeout,
            program: binary.clone(),
            args,
            environment: environment.clone(),
            cwd: Some(config.server_cwd.clone()),
        },
        None,
    );
    let failure = |installed: bool, version: Option<String>, message: String| {
        let mut probe = Probe::new(installed, "error").saying(message);
        probe.version = version;
        finish(
            provider(
                presentation(),
                true,
                context,
                custom_only(config),
                slash_commands(),
                json!([]),
                probe,
            ),
            config,
        )
    };
    let Ok((program, lines)) = started else {
        let hint = if binary == "codex" {
            " Installing ChatGPT or Codex desktop may not add codex to PATH."
        } else {
            " Make sure the configured executable exists and can be run."
        };
        return failure(
            false,
            None,
            format!(
                "Could not start Codex CLI (`{binary}`). Check Settings → Providers → Codex → Binary path on the server.{hint}"
            ),
        );
    };
    let mut server = Server::new(program, lines);
    let deadline = Instant::now() + timeout;
    let said = converse(&mut server, &config.client_version, &cwd, deadline).await;
    server.program.stop(FORCE_KILL_AFTER).await;
    match said {
        Ok(Some(snapshot)) => finish(draft_of(snapshot, config, &home, context), config),
        Ok(None) => failure(
            true,
            None,
            "Timed out while checking Codex app-server provider status.".into(),
        ),
        Err(failed) => {
            let version = cli_version(
                &binary,
                &environment,
                &config.server_cwd,
                probe_timeout(DRIVER, 4_000, &environment),
            )
            .await;
            failure(
                true,
                version,
                format!(
                    "Codex app-server provider probe failed: {}.",
                    failed.message
                ),
            )
        }
    }
}
