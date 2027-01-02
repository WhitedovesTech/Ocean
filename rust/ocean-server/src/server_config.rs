use std::collections::BTreeMap;
use std::sync::LazyLock;

use serde_json::{Map, Value, json};

use crate::{
    attachment_writes,
    auth::AuthStore,
    chat, keybindings,
    settings::{SettingsClient, SettingsStore},
    time,
};

pub const SERVER_VERSION: &str = "0.1.17";
pub const ORCHESTRATION_PROTOCOL_VERSION: u32 = 2;
pub const SETTINGS_DEFAULTS_DIGEST: &str = "06c3bb7cfde2aa96";

#[derive(Debug, Clone)]
pub struct ProviderHint {
    pub instance_id: String,
    pub driver: String,
    pub models: Vec<String>,
}

/// What Node's `ServerEnvironment` describes: its settings name wins over
/// `label`, the machine's.
pub fn build_descriptor(
    environment_id: &str,
    label: &str,
    database_migration: Option<i64>,
    settings: &SettingsStore,
) -> Value {
    let settings = settings.snapshot().settings;
    let named = settings["environmentName"]
        .as_str()
        .map(str::trim)
        .filter(|name| !name.is_empty());
    let mut platform = json!({ "os": platform_os(), "arch": platform_arch() });
    if let Some(machine) = crate::machine::kind() {
        platform["machine"] = json!(machine);
    }
    let mut listed = capabilities();
    crate::desktop_update::advertise(&mut listed);
    let mut descriptor = json!({
        "environmentId": environment_id,
        "label": named.unwrap_or(label),
        "platform": platform,
        "serverVersion": SERVER_VERSION,
        "orchestrationProtocolVersion": ORCHESTRATION_PROTOCOL_VERSION,
        "capabilities": listed,
    });
    if let (Some(migration), Some(obj)) = (database_migration, descriptor.as_object_mut()) {
        obj.insert("databaseMigration".to_string(), json!(migration));
    }
    descriptor
}

/// Only what this server does: a client hides what is left out, and a claim it
/// cannot keep shows a screen that fails. `compare-descriptor-socket.ts` holds
/// this list to Node's and to the methods answered here.
fn capabilities() -> Value {
    // In two parts: one `json!` of this size passes the macro's recursion limit.
    let mut capabilities = json!({
        "repositoryIdentity": true,
        "commandOutputStreaming": true,
        "reviewFileGroups": true,
        "connectionProbe": true,
        "databaseStorage": true,
        "storageCleanup": true,
        "storageCleanupRun": true,
        "settledWorktreeCleanup": true,
        "projectWorktreeCleanup": true,
        "attachmentUploads": true,
        "fileAttachments": { "maxUploadBytes": attachment_writes::MAX_FILE_BYTES },
        "accessTokenRenewal": true,
        "sessionKeyPairing": true,
        "issueTrackerAccounts": true,
        "environmentIcon": true,
        "environmentName": true,
        "previewTunnelSetting": true,
        "serverBrowser": crate::browser::available(),
        "htmlPreviewTheme": crate::browser::available(),
        "windowsDrivePaths": cfg!(windows),
        "triage": false,
        "voiceTranscription": crate::voice::local_available(),
        "cloudVoiceTranscription": true,
        "voicePcm16": true,
        "voiceSynthesis": false,
        "voiceM4a": if crate::voice::m4a_decodes() { "decode" } else { "passthrough" },
        "sideChats": true,
        "vcsBranchStatus": true,
        "inlineMessageContext": true,
        "requiredWorktreeBootstrap": true,
        "projectOrganization": true,
        "projectCloneTracking": true,
        "ignoredFileListing": true,
        "ignoredFileSearch": true,
        "projectSettingsOverrides": true,
        "projectProviderInstanceOverrides": true,
        "worktreesDirectory": true,
        "threadProjectFromScratch": true
    });
    let threads = json!({
        "threadSettlement": true,
        "threadWorkspaceMoves": true,
        // The other agents run on the Node server only.
        "providerDrivers": ["codex", "claudeAgent", "opencode", "antigravity"],
        "managedProviderAccounts": false,
        "workflows": false,
        "guestLinks": false,
        "backgroundCompaction": false,
        "sourceControlHosts": ["github"],
        "threadSnooze": true,
        "threadPinning": true,
        "threadPinReorder": true,
        "threadActiveReorder": true,
        "threadAutoSettlement": true,
        "threadAutoSettlementScope": true,
        "threadAutoSettleOptOut": true,
        "threadGroups": true,
        "threadStop": true,
        "threadRestartContinuation": true,
        "threadTitleRegeneration": true,
        "freshContext": true,
        "questionAttachments": true,
        "oneTimeSchedules": true,
        "scheduledTaskGateScripts": true,
        "scheduledTaskSendMode": true,
        "scheduledTaskThreadModes": true,
        "threadVisitedTracking": true,
        "threadPullRequests": true,
        "threadPullRequestLinking": true,
        "threadPullRequestWatch": true,
        "pullRequests": true,
        "pullRequestChecks": true,
        "pullRequestStackActions": true,
        "linkedThreadRefreshes": true,
        "issues": true,
        "issueLinkedThreads": true,
        "gitLabIssueSummaries": true,
        "shellThreadFamilies": true,
        "shellOlderSettled": true,
        "wsAckWindow": 4
    });
    if let (Some(all), Value::Object(threads)) = (capabilities.as_object_mut(), threads) {
        all.extend(threads);
    }
    capabilities
}

pub fn build_config_object(
    auth: &AuthStore,
    settings_store: &SettingsStore,
    label: &str,
    database_migration: Option<i64>,
    provider_hints: &[ProviderHint],
    request_payload: &Value,
    client: SettingsClient,
) -> (Value, bool) {
    let env_id = auth.environment_id();
    let mut descriptor = build_descriptor(&env_id, label, database_migration, settings_store);
    if client.direct_route {
        let mut limit = json!({ "maxUploadBytes": attachment_writes::MAX_DIRECT_FILE_BYTES });
        if client.tailscale_peer {
            limit["tailscalePeer"] = json!(true);
        }
        descriptor["capabilities"]["fileAttachments"] = limit;
    }
    let auth_desc = auth.descriptor();
    let providers = build_providers(provider_hints, &settings_store.snapshot().settings);

    let (bound, keybindings_path) = settings_store.keybindings();
    let omit_keybindings = request_payload
        .get("omitKeybindings")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let compact_keybindings = request_payload
        .get("keybindingsOverridesOnly")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        && keybindings::holds_defaults(request_payload.get("keybindingsDefaultsDigest"));
    let (bindings, kb_overrides_only, issues) = if omit_keybindings {
        (json!([]), false, Vec::new())
    } else {
        let (bindings, compacted) = bound.bindings(compact_keybindings);
        (bindings, compacted, bound.issues)
    };

    let want_sparse = request_payload
        .get("sparseSettings")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        && match request_payload
            .get("settingsDefaultsDigest")
            .and_then(Value::as_str)
        {
            Some(digest) => digest == SETTINGS_DEFAULTS_DIGEST,
            None => false,
        };
    let want_profiles = request_payload
        .get("modelCapabilityProfiles")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let want_compact = want_sparse || want_profiles;

    let mut config = json!({
        "environment": descriptor,
        "auth": auth_desc,
        "cwd": ".",
        "keybindingsConfigPath": keybindings_path,
        "keybindings": bindings,
        "issues": issues,
        "providers": providers,
        "availableEditors": [],
        "remoteOpenTargets": [],
        "directEndpoints": auth.direct_endpoints(),
        "observability": {
            "logsDirectoryPath": "logs",
            "localTracingEnabled": false,
            "otlpTracesEnabled": false,
            "otlpMetricsEnabled": false,
            "otlpLogsEnabled": false,
            "relayTracingAllowed": false
        },
        "shellResumeCompletionMarker": true,
        "shellThreadFamilies": true,
        "shellOlderSettled": true,
        "threadResumeCompletionMarker": true,
        "threadSnapshotPagination": true,
        "threadFind": true,
        "threadFindProgressive": true,
        "secretRequestReferences": true,
        "pastedSecretFiles": true,
        "pastedSecretReferences": true,
        "serverTime": time::now_iso_utc(),
    });
    if let (Some(state_dir), Some(obj)) = (settings_store.state_dir(), config.as_object_mut()) {
        let (scratch, projects) = crate::managed_folders::offered(&state_dir);
        if let Some(scratch) = scratch {
            obj.insert("scratchWorkspaceRoot".into(), json!(scratch));
        }
        obj.insert("newProjectsRoot".into(), json!(projects));
    }
    if let Some(obj) = config.as_object_mut() {
        crate::editors::offer(obj);
    }

    if let Some(obj) = config.as_object_mut() {
        if kb_overrides_only {
            obj.insert("keybindingsOverridesOnly".to_string(), json!(true));
        }
        let redacted = settings_store.redacted_settings(client);
        if want_compact {
            let mut sparse = match redacted.as_object() {
                Some(map) if want_sparse => map.clone(),
                Some(map) => map.clone(),
                None => Map::new(),
            };
            if !sparse.contains_key("defaultModelSelection")
                && let Some(first) = provider_hints.first()
                && let Some(model) = first.models.first()
            {
                sparse.insert(
                    "defaultModelSelection".to_string(),
                    json!({
                        "instanceId": first.instance_id,
                        "model": model
                    }),
                );
            }
            obj.insert("sparseSettings".to_string(), Value::Object(sparse));
            obj.insert("modelCapabilityProfiles".to_string(), json!({}));
        } else {
            let mut full = match settings_store.full_settings(client) {
                Value::Object(full) => full,
                _ => Map::new(),
            };
            if !full.contains_key("defaultModelSelection") {
                let default_model = provider_hints.first().and_then(|hint| {
                    hint.models.first().map(|model| {
                        json!({
                            "instanceId": hint.instance_id,
                            "model": model
                        })
                    })
                });
                full.insert(
                    "defaultModelSelection".to_string(),
                    default_model.unwrap_or(Value::Null),
                );
            }
            full.entry("providerInstances".to_string())
                .or_insert_with(|| json!({}));
            obj.insert("settings".to_string(), Value::Object(full));
        }
    }

    (config, want_compact)
}

pub fn build_config_event(
    auth: &AuthStore,
    settings_store: &SettingsStore,
    label: &str,
    database_migration: Option<i64>,
    provider_hints: &[ProviderHint],
    request_payload: &Value,
    client: SettingsClient,
) -> Value {
    let (config, is_compact) = build_config_object(
        auth,
        settings_store,
        label,
        database_migration,
        provider_hints,
        request_payload,
        client,
    );
    json!({
        "version": 1,
        "type": if is_compact { "compactSnapshot" } else { "snapshot" },
        "config": config
    })
}

/// When this server became ready, the same for every subscriber.
static STARTED_AT: LazyLock<String> = LazyLock::new(time::now_iso_utc);

/// Node's `welcome` and `ready` events.
pub(crate) fn lifecycle_events(
    auth: &AuthStore,
    label: &str,
    database_migration: Option<i64>,
    targets: Option<&Map<String, Value>>,
    settings: &SettingsStore,
) -> Vec<Value> {
    let environment = build_descriptor(&auth.environment_id(), label, database_migration, settings);
    let cwd = std::env::current_dir()
        .map(|folder| folder.to_string_lossy().into_owned())
        .unwrap_or_else(|_| ".".into());
    let project = cwd
        .split(['/', '\\'])
        .rfind(|part| !part.is_empty())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("project")
        .to_string();
    let mut welcome = json!({"environment": environment, "cwd": cwd, "projectName": project});
    if let (Some(welcome), Some(targets)) = (welcome.as_object_mut(), targets) {
        welcome.extend(targets.clone());
    }
    vec![
        json!({"version": 1, "sequence": 1, "type": "welcome", "payload": welcome}),
        json!({"version": 1, "sequence": 2, "type": "ready",
               "payload": {"at": *STARTED_AT, "environment": environment}}),
    ]
}

fn build_providers(hints: &[ProviderHint], settings: &Value) -> Vec<Value> {
    let checked_at = time::now_iso_utc();
    let mut grouped: BTreeMap<&str, (&str, Vec<&str>)> = BTreeMap::new();
    for hint in hints {
        let entry = grouped
            .entry(hint.instance_id.as_str())
            .or_insert((hint.driver.as_str(), Vec::new()));
        for model in &hint.models {
            if !entry.1.contains(&model.as_str()) {
                entry.1.push(model.as_str());
            }
        }
    }

    // Settings describe the drivers this server runs; the database, any other
    // instance its threads used.
    let configured: Vec<Value> = chat::instances(settings)
        .iter()
        .map(|instance| {
            let used: Vec<String> = grouped
                .remove(instance.id.as_str())
                .map(|(_, models)| models.into_iter().map(String::from).collect())
                .unwrap_or_default();
            chat::snapshot(instance, &used, &checked_at)
        })
        .collect();
    let used_only = grouped.into_iter().map(|(instance_id, (driver, models))| {
        let model_values: Vec<Value> = models
            .iter()
            .enumerate()
            .map(|(index, slug)| {
                json!({
                    "slug": slug,
                    "name": slug,
                    "isCustom": false,
                    "isDefault": index == 0,
                    "capabilities": { "optionDescriptors": [] }
                })
            })
            .collect();
        if crate::other_agents::is_other(driver) {
            return crate::other_agents::row(instance_id, &json!({"driver": driver}), &checked_at);
        }
        json!({
            "instanceId": instance_id,
            "driver": driver,
            "displayName": instance_id,
            "continuation": { "groupKey": format!("{driver}:instance:{instance_id}") },
            "investigatesCheckout": false,
            "setup": { "canAuthenticate": false, "canInstall": false },
            "enabled": true,
            "installed": true,
            "version": "1",
            "status": "ready",
            "auth": { "status": "unknown", "canLogout": false },
            "checkedAt": checked_at,
            "models": model_values,
            "slashCommands": [],
            "skills": []
        })
    });
    configured.into_iter().chain(used_only).collect()
}

pub fn platform_os() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "windows",
        "linux" => "linux",
        _ => "unknown",
    }
}

pub fn platform_arch() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        _ => "other",
    }
}
