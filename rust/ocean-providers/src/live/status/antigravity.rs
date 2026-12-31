//! Node's Antigravity status check (`AntigravityProvider.ts` with the driver's
//! `probe`). It never opens a session: the account and the models are what an
//! earlier sign-in or chat reported, carried over from the last snapshot.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use super::{CheckContext, Probe, compatibility, provider};
use crate::{
    antigravity::{
        config::{OPEN_MODEL_ACCESS_RELEASE, antigravity_serves_ocean},
        install::{self, Source},
    },
    live::ProviderConfig,
};

const SIGN_IN: &str = "Sign in with Google to use Antigravity.";
const UNCHECKED: &str = "Antigravity is installed. Google account access is not checked yet.";
const MODES_WITHOUT_AUTO: [&str; 3] = ["approval-required", "auto-accept-edits", "full-access"];

fn setting<'a>(config: &'a ProviderConfig, name: &str) -> &'a str {
    config.settings[name].as_str().unwrap_or_default().trim()
}

pub(crate) fn antigravity_auth_method(config: &ProviderConfig) -> &str {
    match setting(config, "authMethod") {
        "" => "oauth-personal",
        method => method,
    }
}

/// The name the settings page gives a sign-in method.
pub fn antigravity_auth_label(method: &str) -> &'static str {
    match method {
        "oauth-business" => "Gemini Enterprise",
        "gemini-api-key" => "Gemini API key",
        "agent-platform" => "Agent Platform",
        _ => "Google account",
    }
}

/// What the settings still lack for the chosen method.
pub fn antigravity_auth_issue(config: &ProviderConfig) -> Option<&'static str> {
    let key = !config.settings["apiKey"]
        .as_str()
        .unwrap_or_default()
        .is_empty();
    let project =
        !setting(config, "gcpProject").is_empty() && !setting(config, "gcpLocation").is_empty();
    match antigravity_auth_method(config) {
        "oauth-business" if !project => Some(
            "Gemini Enterprise needs a GCP project and location in the Antigravity provider settings.",
        ),
        "gemini-api-key" if !key => {
            Some("Enter a Gemini API key in the Antigravity provider settings.")
        }
        "agent-platform" if !key && !project => Some(
            "Agent Platform needs an API key, or a GCP project and location, in the Antigravity provider settings.",
        ),
        _ => None,
    }
}

/// The private Gemini home of one instance, hashed so that names differing only
/// in case stay apart.
pub fn antigravity_profile_directory(state_dir: &Path, instance_id: &str) -> PathBuf {
    use sha2::Digest as _;
    let key: String = sha2::Sha256::digest(instance_id.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    state_dir.join("providers").join("antigravity").join(key)
}

/// The modes the last session offered, saved because a check cannot learn them.
fn runtime_modes(profile: &Path, method: &str) -> Value {
    std::fs::read_to_string(profile.join("ocean-runtime-modes.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .filter(|saved| saved["authMethod"] == method && saved["modes"].is_array())
        .map_or_else(|| json!(MODES_WITHOUT_AUTO), |saved| saved["modes"].clone())
}

/// Global hooks and MCP servers can run before a helper can deny a tool request.
pub(crate) fn text_generation_available(profile: &Path) -> bool {
    [("hooks.json", "hooks"), ("mcp_config.json", "mcpServers")]
        .into_iter()
        .all(|(name, field)| {
            let path = profile.join("config").join(name);
            let Ok(info) = std::fs::metadata(&path) else {
                return !path.exists();
            };
            if !info.is_file() || info.len() > 64_000 {
                return false;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                return false;
            };
            // The CLI writes an empty mcp_config.json before any server exists.
            text.trim().is_empty()
                || serde_json::from_str::<Value>(&text).is_ok_and(|read| {
                    let entries = if read[field].is_null() {
                        &read
                    } else {
                        &read[field]
                    };
                    entries.as_object().is_some_and(Map::is_empty)
                })
        })
}

fn draft(
    config: &ProviderConfig,
    enabled: bool,
    context: &CheckContext,
    profile: &Path,
    probe: Probe,
) -> Map<String, Value> {
    let mut draft = provider(
        json!({
            "displayName": "Antigravity",
            "showInteractionModeToggle": false,
            "supportedRuntimeModes": runtime_modes(profile, antigravity_auth_method(config)),
        }),
        enabled,
        context,
        Vec::new(),
        json!([]),
        json!([]),
        probe,
    );
    // Settings can offer Google's script unless they name their own program.
    let binary = config.binary_path.trim();
    draft.insert(
        "setup".into(),
        json!({ "canAuthenticate": true, "canInstall": binary.is_empty() }),
    );
    draft.insert("supportsConversationRollback".into(), json!(true));
    draft.insert("supportsTextGeneration".into(), json!(false));
    draft.insert("workspaceSnapshots".into(), json!([]));
    draft
}

/// The row before the first check.
pub fn pending_antigravity(
    config: &ProviderConfig,
    enabled: bool,
    context: &CheckContext,
    state_dir: &Path,
) -> Map<String, Value> {
    let mut probe = Probe::new(false, "warning").saying(if enabled {
        "Checking Antigravity availability."
    } else {
        "Antigravity is disabled in Ocean settings."
    });
    probe.auth = json!({ "status": "unknown", "type": antigravity_auth_method(config) });
    let profile = antigravity_profile_directory(state_dir, &config.instance_id);
    draft(config, enabled, context, &profile, probe)
}

/// What a check found wrong.
struct Failure {
    message: String,
    /// The version of a runtime this release refuses.
    version: Option<String>,
}

/// The runtime's version, or why it cannot be used. `installable` is cleared
/// when a runtime is already there that Google's script would not replace.
async fn check(
    config: &ProviderConfig,
    context: &CheckContext,
    base_dir: &Path,
    installable: &mut bool,
) -> Result<Option<String>, Failure> {
    let failed = |message: String| Failure {
        message,
        version: None,
    };
    if let Some(issue) = antigravity_auth_issue(config) {
        return Err(failed(issue.into()));
    }
    let environment = install::environment(&config.host_environment, &config.instance_environment);
    let executable = install::resolve(
        base_dir,
        &config.binary_path,
        &environment,
        &context.ocean_version,
    )
    .await
    .map_err(failed)?;
    // Ocean's own download, which would update a managed runtime, is not ported.
    if executable.source == Source::Managed {
        *installable = false;
    }
    let path_version = executable.source == Source::Path && executable.version.is_some();
    let Some(version) = executable.version else {
        return Ok(None);
    };
    let action = if executable.source == Source::Managed {
        "Update it in Antigravity setup".to_string()
    } else {
        format!("Update the Antigravity executable at {}", executable.path)
    };
    let advisory = compatibility("antigravity", Some(&version), &context.ocean_version);
    let message = if let Some(advisory) = advisory.filter(|advisory| advisory["status"] == "broken")
    {
        let target = advisory["recommendedVersion"]
            .as_str()
            .or_else(|| advisory["recommendedRange"].as_str())
            .unwrap_or("a newer version");
        format!(
            "Antigravity {version} does not work with this Ocean release. {action} to {target}, then retry."
        )
    } else if !antigravity_serves_ocean(&version) {
        let [major, minor, patch] = OPEN_MODEL_ACCESS_RELEASE;
        format!(
            "Antigravity {version} only serves allowlisted editors, not Ocean. {action} to {major}.{minor}.{patch} or newer, then retry."
        )
    } else {
        if path_version {
            *installable = false;
        }
        return Ok(Some(version));
    };
    Err(Failure {
        message,
        version: Some(version),
    })
}

/// What a sign-in, a sign-out or a model refresh changes in a row.
pub struct RowChange {
    pub set: Map<String, Value>,
    pub remove: &'static [&'static str],
}

fn account(config: &ProviderConfig) -> Map<String, Value> {
    let method = antigravity_auth_method(config);
    let mut auth = Map::new();
    auth.insert("type".into(), json!(method));
    auth.insert("label".into(), json!(antigravity_auth_label(method)));
    auth
}

fn save_modes(profile: &Path, method: &str, modes: &[&str]) {
    let saved = json!({ "authMethod": method, "modes": modes });
    if std::fs::write(profile.join("ocean-runtime-modes.json"), saved.to_string()).is_err() {
        eprintln!("could not save Antigravity permission modes");
    }
}

/// Node's `onSessionStarted` after a sign-in: the account and what it offers.
pub(crate) fn signed_in(
    config: &ProviderConfig,
    checked_at: &str,
    profile: &Path,
    version: Option<&str>,
    models: Vec<Value>,
    modes: &[String],
) -> RowChange {
    let method = antigravity_auth_method(config);
    let mut auth = account(config);
    auth.insert("status".into(), json!("authenticated"));
    let offered: &[&str] = if modes.iter().any(|mode| mode == "auto") {
        &[
            "approval-required",
            "auto-accept-edits",
            "auto",
            "full-access",
        ]
    } else {
        &MODES_WITHOUT_AUTO
    };
    save_modes(profile, method, offered);
    let listed = super::catalog("antigravity", crate::live::now_ms()).unwrap_or_default();
    let models = super::apply_catalog(models, &listed, |slug| slug);
    let mut set = Map::new();
    set.insert("installed".into(), json!(true));
    set.insert("status".into(), json!("ready"));
    if let Some(version) = version {
        set.insert("version".into(), json!(version));
    }
    set.insert("auth".into(), Value::Object(auth));
    set.insert("checkedAt".into(), json!(checked_at));
    set.insert("models".into(), Value::Array(models));
    set.insert("supportedRuntimeModes".into(), json!(offered));
    set.insert(
        "supportsTextGeneration".into(),
        json!(text_generation_available(profile)),
    );
    RowChange {
        set,
        remove: &["message", "usageLimits"],
    }
}

/// Node's `clearAccountMetadata`.
pub(crate) fn signed_out(config: &ProviderConfig, checked_at: &str, profile: &Path) -> RowChange {
    save_modes(
        profile,
        antigravity_auth_method(config),
        &MODES_WITHOUT_AUTO,
    );
    let credentials = matches!(
        antigravity_auth_method(config),
        "gemini-api-key" | "agent-platform"
    );
    let mut auth = if credentials {
        account(config)
    } else {
        Map::new()
    };
    auth.insert("status".into(), json!("unauthenticated"));
    let message = if credentials {
        format!(
            "Connect with {} to use Antigravity and load models.",
            antigravity_auth_label(antigravity_auth_method(config))
        )
    } else {
        SIGN_IN.to_string()
    };
    let mut set = Map::new();
    set.insert("auth".into(), Value::Object(auth));
    set.insert("status".into(), json!("warning"));
    set.insert("message".into(), json!(message));
    set.insert("checkedAt".into(), json!(checked_at));
    for field in ["models", "slashCommands", "skills", "workspaceSnapshots"] {
        set.insert(field.into(), json!([]));
    }
    set.insert("supportedRuntimeModes".into(), json!(MODES_WITHOUT_AUTO));
    set.insert("supportsTextGeneration".into(), json!(false));
    RowChange {
        set,
        remove: &["usageLimits"],
    }
}

/// Node's `checkAntigravityProvider`. `previous` is the instance's last
/// snapshot, whose account, models and version a check does not replace.
pub async fn antigravity_status(
    config: &ProviderConfig,
    enabled: bool,
    context: &CheckContext,
    state_dir: &Path,
    previous: &Map<String, Value>,
) -> Map<String, Value> {
    if !enabled {
        return pending_antigravity(config, false, context, state_dir);
    }
    let base_dir = state_dir.parent().unwrap_or(state_dir);
    let profile = antigravity_profile_directory(state_dir, &config.instance_id);
    let mut installable = config.binary_path.trim().is_empty();
    let found = check(config, context, base_dir, &mut installable).await;
    let (error, version) = match found {
        Ok(version) => (None, version),
        Err(failure) => (Some(failure.message), failure.version),
    };
    let missing = error.as_deref().is_some_and(|message| {
        let message = message.to_lowercase();
        [
            "not installed",
            "missing",
            "incomplete",
            "changed on disk",
            "does not publish",
        ]
        .iter()
        .any(|words| message.contains(words))
    });
    let mut auth = previous
        .get("auth")
        .cloned()
        .unwrap_or_else(|| json!({ "status": "unknown", "type": antigravity_auth_method(config) }));
    if let Some(auth) = auth.as_object_mut() {
        auth.remove("email");
    }
    let signed_in = auth["status"] == "authenticated";
    let signed_out = auth["status"] == "unauthenticated";
    let credentials = matches!(
        antigravity_auth_method(config),
        "gemini-api-key" | "agent-platform"
    );
    let label = antigravity_auth_label(antigravity_auth_method(config));
    let status = match (&error, signed_in) {
        (Some(_), _) => "error",
        (None, true) => "ready",
        (None, false) => "warning",
    };
    let message = error.clone().or_else(|| {
        (!signed_in).then(|| match (signed_out, credentials) {
            (true, false) => SIGN_IN.to_string(),
            (true, true) => format!("Connect with {label} to use Antigravity and load models."),
            (false, false) => UNCHECKED.to_string(),
            (false, true) => {
                format!("Antigravity is installed. Connect with {label} to load models.")
            }
        })
    });
    let mut probe = Probe::new(!missing, status);
    probe.auth = auth;
    probe.message = message;
    probe.version = version.or_else(|| {
        previous
            .get("version")
            .and_then(Value::as_str)
            .map(String::from)
    });
    let mut next = draft(config, true, context, &profile, probe);
    next.insert(
        "setup".into(),
        json!({ "canAuthenticate": true, "canInstall": installable }),
    );
    // Node's check always names the limits, as null until they are read.
    let mut limits = previous.get("usageLimits").cloned().unwrap_or_default();
    let quota = matches!(
        antigravity_auth_method(config),
        "oauth-personal" | "oauth-business"
    );
    if error.is_none() && !signed_out {
        if !quota {
            limits = json!({
                "checkedAt": context.checked_at,
                "windows": [],
                "unavailable": { "reason": "unsupported" },
            });
        } else if config.settings["usageAccess"] != "allowed" {
            super::antigravity_usage::forget_account(config, state_dir);
            limits =
                json!({ "checkedAt": context.checked_at, "windows": [], "needsUsageAccess": true });
        } else if limits["needsUsageAccess"] == true {
            limits = Value::Null;
        }
    }
    // The address is read with usage access, and belongs to the limits shown.
    if error.is_none() && quota && !signed_out && config.settings["usageAccess"] == "allowed" {
        let email = super::antigravity_usage::account_email(config, state_dir);
        let shown = previous
            .get("auth")
            .and_then(|auth| auth["email"].as_str())
            .map(str::to_lowercase);
        if shown != email.as_deref().map(str::to_lowercase)
            && limits["windows"].as_array().is_some_and(|w| !w.is_empty())
        {
            limits = Value::Null;
        }
        if let (Some(email), Some(auth)) =
            (email, next.get_mut("auth").and_then(Value::as_object_mut))
        {
            auth.insert("email".into(), json!(email));
        }
    }
    next.insert(
        "usageLimits".into(),
        if missing { Value::Null } else { limits },
    );
    if !missing {
        for field in [
            "models",
            "slashCommands",
            "skills",
            "workspaceSnapshots",
            "supportsTextGeneration",
        ] {
            if let Some(kept) = previous.get(field) {
                next.insert(field.into(), kept.clone());
            }
        }
        if error.is_none() {
            next.insert(
                "supportsTextGeneration".into(),
                json!(!signed_out && text_generation_available(&profile)),
            );
        }
    }
    next
}
