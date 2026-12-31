use crate::keybindings;
use std::{
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
};

use crate::settings_secrets;
use crate::settings_write::{self, PatchError};
use crate::{other_agents, settings_file, settings_load, settings_providers};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use serde_json::{Map, Value, json};
use tokio::sync::broadcast;

pub const SECRET_REDACTED: &str = "\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}";

#[derive(Debug, Clone)]
pub enum ConfigFileChange {
    SettingsUpdated,
    KeybindingsUpdated,
}

#[derive(Debug, Clone)]
pub struct LoadedConfigFiles {
    pub settings: Value,
    pub keybindings: keybindings::State,
    pub keybindings_path: String,
    pub settings_path: String,
    pub issues: Vec<Value>,
}

struct Inner {
    state_dir: PathBuf,
    settings_path: PathBuf,
    keybindings_path: PathBuf,
    /// Set once at startup; a load moves old settings only when it is known.
    database: Option<PathBuf>,
    snapshot: LoadedConfigFiles,
}

impl Inner {
    /// Node's load writes back what it had to move.
    fn migrate(&self) {
        let Some(database) = &self.database else {
            return;
        };
        if let Err(error) = settings_load::migrate(&self.state_dir, &self.settings_path, database) {
            eprintln!("warning: settings.json was not rewritten on load: {error}");
        }
    }
}

/// A new file only its owner can read, as the next start checks for.
pub(crate) fn write_private(path: &std::path::Path, contents: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    #[cfg(windows)]
    let mut file = ocean_windows::create_protected_file(path)?;
    #[cfg(not(windows))]
    let mut file = {
        use std::os::unix::fs::OpenOptionsExt as _;
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?
    };
    file.write_all(contents)?;
    file.sync_all()
}

/// Reads, redacts, and live-watches `<state_dir>/settings.json` and `keybindings.json`.
#[derive(Clone)]
pub struct SettingsStore {
    inner: Arc<Mutex<Inner>>,
    changes: broadcast::Sender<ConfigFileChange>,
    _watcher: Option<Arc<RecommendedWatcher>>,
}

impl SettingsStore {
    pub fn load(state_dir: PathBuf) -> Self {
        let settings_path = state_dir.join("settings.json");
        let keybindings_path = state_dir.join("keybindings.json");
        let snapshot = read_config_files(&settings_path, &keybindings_path);
        let (changes, _rx) = broadcast::channel(64);
        let inner = Arc::new(Mutex::new(Inner {
            state_dir: state_dir.clone(),
            settings_path,
            keybindings_path,
            database: None,
            snapshot,
        }));

        let watcher = start_watcher(state_dir, inner.clone(), changes.clone()).ok();
        Self {
            inner,
            changes,
            _watcher: watcher.map(Arc::new),
        }
    }

    /// The startup load, which can fill the settings from `database` once.
    pub fn migrate_on_load(&self, database: &Path) {
        {
            let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            guard.database = Some(database.to_path_buf());
            guard.migrate();
        }
        self.reload_now();
    }

    pub fn subscribe_changes(&self) -> broadcast::Receiver<ConfigFileChange> {
        self.changes.subscribe()
    }

    pub fn reload_now(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            let next = read_config_files(&guard.settings_path, &guard.keybindings_path);
            let settings_changed = next.settings != guard.snapshot.settings;
            let kb_changed = next.keybindings != guard.snapshot.keybindings;
            guard.snapshot = next;
            drop(guard);
            if settings_changed {
                let _ = self.changes.send(ConfigFileChange::SettingsUpdated);
            }
            if kb_changed {
                let _ = self.changes.send(ConfigFileChange::KeybindingsUpdated);
            }
        }
    }

    pub fn snapshot(&self) -> LoadedConfigFiles {
        self.inner
            .lock()
            .map(|g| g.snapshot.clone())
            .unwrap_or_else(|_| LoadedConfigFiles {
                settings: json!({}),
                keybindings: keybindings::State::default(),
                keybindings_path: "keybindings.json".to_string(),
                settings_path: "settings.json".to_string(),
                issues: Vec::new(),
            })
    }

    /// Returns redacted settings for the client; never includes raw secret values.
    pub fn redacted_settings(&self, client: SettingsClient) -> Value {
        let raw = self.snapshot().settings;
        redact_server_settings(&raw, client)
    }

    /// What a client is sent as the settings: every key, as Node's decoded
    /// settings have them.
    pub fn full_settings(&self, client: SettingsClient) -> Value {
        Self::full_of(&self.snapshot().settings, client)
    }

    /// The same of settings held by the caller.
    pub(crate) fn full_of(settings: &Value, client: SettingsClient) -> Value {
        let mut full = settings_write::DEFAULTS.clone();
        // A struct saved in part keeps its other defaults.
        const PARTIAL: &[&str] = &[
            "observability",
            "storageCleanup",
            "agentFeedback",
            "sourceControlWritingStyle",
            "cloudSpeechCredentials",
        ];
        if let Value::Object(saved) = redact_server_settings(settings, client) {
            for (key, value) in saved {
                match (full.get_mut(&key), value) {
                    (Some(Value::Object(default)), Value::Object(value))
                        if PARTIAL.contains(&key.as_str()) =>
                    {
                        default.extend(value);
                    }
                    (_, value) => {
                        full.insert(key, value);
                    }
                }
            }
        }
        Value::Object(full)
    }

    /// Returns sparse settings containing only entries that differ from `defaults`.
    pub fn sparse_redacted_settings(
        &self,
        defaults: &Map<String, Value>,
        client: SettingsClient,
    ) -> Map<String, Value> {
        let redacted = self.redacted_settings(client);
        let Some(obj) = redacted.as_object() else {
            return Map::new();
        };
        let mut out = Map::new();
        for (key, value) in obj {
            if defaults.get(key) != Some(value) {
                out.insert(key.clone(), value.clone());
            }
        }
        out
    }

    pub fn redacted_settings_file_exists(&self) -> bool {
        self.inner.lock().is_ok_and(|g| g.settings_path.exists())
    }

    /// The bindings in force, their problems, and the file they come from.
    pub fn keybindings(&self) -> (keybindings::State, String) {
        let snap = self.snapshot();
        (snap.keybindings, snap.keybindings_path)
    }

    /// At startup: writes the default shortcuts a saved file does not have yet.
    pub fn sync_default_keybindings(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if let Err(error) = keybindings::sync_defaults(&guard.keybindings_path) {
            eprintln!("syncing default keybindings failed: {error}");
        }
        guard.snapshot = read_config_files(&guard.settings_path, &guard.keybindings_path);
    }

    /// Saves or removes a shortcut and tells every client.
    pub fn change_keybindings(
        &self,
        change: impl FnOnce(&Path) -> Result<keybindings::State, keybindings::Refused>,
    ) -> Result<keybindings::State, keybindings::Refused> {
        // Held across the change, so two saves cannot undo each other.
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let state = change(&guard.keybindings_path)?;
        guard.snapshot.keybindings = state.clone();
        guard.snapshot.issues = state.issues.clone();
        drop(guard);
        let _ = self.changes.send(ConfigFileChange::KeybindingsUpdated);
        Ok(state)
    }

    /// Changes one project's entry of `projectSettingsOverrides` in
    /// `settings.json`.
    pub(crate) fn update_project_overrides(
        &self,
        project_id: &str,
        change: impl FnOnce(&mut Map<String, Value>),
    ) -> std::io::Result<()> {
        self.edit_settings(|root| {
            let all = root
                .entry("projectSettingsOverrides")
                .or_insert_with(|| json!({}));
            let Some(all) = all.as_object_mut() else {
                return;
            };
            let mut entry = all
                .get(project_id)
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            change(&mut entry);
            if entry.is_empty() {
                all.shift_remove(project_id);
            } else {
                all.insert(project_id.to_string(), Value::Object(entry));
            }
            settings_write::derive_legacy_project_maps(root);
        })
    }

    /// What a deleted project leaves: only its cleanup rule, for its threads.
    /// As Node, the file is saved whether or not it named the project.
    pub(crate) fn remove_project_overrides(&self, project_id: &str) -> std::io::Result<()> {
        let entry = settings_load::deleted_project_override(
            self.snapshot().settings["projectSettingsOverrides"].get(project_id),
        );
        let patch = Map::from_iter([(
            "projectSettingsOverrides".to_string(),
            json!({ project_id: entry }),
        )]);
        match self.apply_patch(&patch, None)? {
            Ok(_) => Ok(()),
            Err(_) => Err(std::io::Error::other("the settings were refused")),
        }
    }

    /// Saves a client's change and gives the settings as saved, or nothing when
    /// it is refused. A load that follows the save may change them again.
    pub(crate) fn apply_patch(
        &self,
        patch: &Map<String, Value>,
        mutation: Option<&Value>,
    ) -> std::io::Result<Result<Value, PatchError>> {
        let state_dir = self.state_dir().unwrap_or_default();
        let mut undo = None;
        let written = self.rewrite_settings(|root| {
            let mut next = settings_write::apply(root, patch, mutation)?;
            settings_file::fill(&mut next);
            settings_providers::normalize(&mut next);
            undo = Some(settings_secrets::persist(&state_dir, root, &mut next)?);
            *root = next;
            Ok(())
        });
        // A file that was not written keeps the secrets it named.
        if written.is_err()
            && let Some(undo) = undo
        {
            undo.run();
        }
        written
    }

    /// Changes `settings.json` as it is written; a file that cannot be read
    /// is left alone.
    pub(crate) fn edit_settings(
        &self,
        change: impl FnOnce(&mut Map<String, Value>),
    ) -> std::io::Result<()> {
        let saved = self.rewrite_settings(|root| {
            change(root);
            Ok::<_, std::convert::Infallible>(())
        })?;
        let Ok(_) = saved;
        Ok(())
    }

    fn rewrite_settings<E>(
        &self,
        change: impl FnOnce(&mut Map<String, Value>) -> Result<(), E>,
    ) -> std::io::Result<Result<Value, E>> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let path = guard.settings_path.clone();
        let mut root = match fs::read_to_string(&path) {
            Ok(text) => match read_lenient_json_file(&path) {
                Ok(Some(Value::Object(root))) => root,
                Ok(None) if text.trim().is_empty() || text.trim() == "\u{feff}" => Map::new(),
                // A file that cannot be read is never written over.
                _ => return Err(std::io::Error::other("settings.json cannot be read")),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Map::new(),
            Err(error) => return Err(error),
        };
        // The change meets the settings as a load holds them.
        let others = other_agents::written(&root);
        settings_file::decode(&mut root, &Vec::new());
        let loaded = other_agents::written(&root);
        if let Err(error) = change(&mut root) {
            return Ok(Err(error));
        }
        settings_file::fill(&mut root);
        settings_providers::normalize(&mut root);
        settings_write::keep_idle_mode(&mut root);
        let kept = other_agents::restore(&mut root, &loaded, others);
        settings_file::save(&path, root, &kept)?;
        // Read back before the watcher can, so the reply is what was written.
        let next = read_config_files(&guard.settings_path, &guard.keybindings_path);
        let saved = next.settings.clone();
        let changed = next.settings != guard.snapshot.settings;
        guard.snapshot = next;
        drop(guard);
        if changed {
            let _ = self.changes.send(ConfigFileChange::SettingsUpdated);
        }
        Ok(Ok(saved))
    }

    pub fn state_dir(&self) -> Option<PathBuf> {
        self.inner.lock().ok().map(|g| g.state_dir.clone())
    }
}

fn start_watcher(
    state_dir: PathBuf,
    inner: Arc<Mutex<Inner>>,
    changes: broadcast::Sender<ConfigFileChange>,
) -> Result<RecommendedWatcher, notify::Error> {
    let _ = fs::create_dir_all(&state_dir);
    let settings_name = OsString::from("settings.json");
    let kb_name = OsString::from("keybindings.json");
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
        let (check_settings, check_kb) = match res {
            Ok(event) => {
                if matches!(event.kind, EventKind::Access(_)) {
                    return;
                }
                if event.need_rescan() {
                    (true, true)
                } else {
                    let s = event
                        .paths
                        .iter()
                        .any(|p| p.file_name() == Some(settings_name.as_os_str()));
                    let k = event
                        .paths
                        .iter()
                        .any(|p| p.file_name() == Some(kb_name.as_os_str()));
                    (s, k)
                }
            }
            Err(_) => (true, true),
        };
        if !check_settings && !check_kb {
            return;
        }
        if let Ok(mut guard) = inner.lock() {
            if check_settings {
                guard.migrate();
            }
            let next = read_config_files(&guard.settings_path, &guard.keybindings_path);
            let s_changed = check_settings && next.settings != guard.snapshot.settings;
            let k_changed = check_kb && next.keybindings != guard.snapshot.keybindings;
            guard.snapshot = next;
            drop(guard);
            if s_changed {
                let _ = changes.send(ConfigFileChange::SettingsUpdated);
            }
            if k_changed {
                let _ = changes.send(ConfigFileChange::KeybindingsUpdated);
            }
        }
    })?;
    watcher.watch(&state_dir, RecursiveMode::NonRecursive)?;
    Ok(watcher)
}

fn read_config_files(settings_path: &Path, keybindings_path: &Path) -> LoadedConfigFiles {
    // A client knows only keybinding problems, so a bad settings file is only
    // logged.
    let settings = match read_lenient_json_file(settings_path) {
        Ok(Some(Value::Object(map))) => Value::Object(map),
        Ok(None) => json!({}),
        Ok(Some(_)) => {
            eprintln!("settings.json must contain a JSON object.");
            json!({})
        }
        Err(err) => {
            eprintln!("Failed to parse settings.json: {err}");
            json!({})
        }
    };
    let mut settings = settings;
    if let Some(settings) = settings.as_object_mut() {
        settings_file::decode(settings, &Vec::new());
    }
    let keybindings = keybindings::load(keybindings_path);
    LoadedConfigFiles {
        settings,
        issues: keybindings.issues.clone(),
        keybindings,
        keybindings_path: keybindings_path.to_string_lossy().into_owned(),
        settings_path: settings_path.to_string_lossy().into_owned(),
    }
}

pub(crate) fn read_lenient_json_file(path: &Path) -> Result<Option<Value>, String> {
    if !path.exists() {
        return Ok(None);
    }
    let raw = fs::read_to_string(path).map_err(|e| e.to_string())?;
    let stripped_bom = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    if stripped_bom.trim().is_empty() {
        return Ok(None);
    }
    let cleaned = strip_jsonc_comments_and_trailing_commas(stripped_bom);
    let parsed: Value = serde_json::from_str(&cleaned).map_err(|e| e.to_string())?;
    Ok(Some(parsed))
}

pub(crate) fn strip_jsonc_comments_and_trailing_commas(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    let mut in_string = false;
    let mut escape = false;
    while i < chars.len() {
        let ch = chars[i];
        if in_string {
            out.push(ch);
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if ch == '"' {
            in_string = true;
            out.push(ch);
            i += 1;
            continue;
        }
        if ch == '/' && i + 1 < chars.len() && chars[i + 1] == '/' {
            i += 2;
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if ch == '/' && i + 1 < chars.len() && chars[i + 1] == '*' {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i = (i + 2).min(chars.len());
            continue;
        }
        out.push(ch);
        i += 1;
    }

    // Remove trailing commas immediately before '}' or ']' outside strings.
    let no_comments: Vec<char> = out.chars().collect();
    let mut final_out = String::with_capacity(out.len());
    in_string = false;
    escape = false;
    let mut j = 0;
    while j < no_comments.len() {
        let ch = no_comments[j];
        if in_string {
            final_out.push(ch);
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_string = false;
            }
            j += 1;
            continue;
        }
        if ch == '"' {
            in_string = true;
            final_out.push(ch);
            j += 1;
            continue;
        }
        if ch == ',' {
            let mut k = j + 1;
            while k < no_comments.len() && no_comments[k].is_whitespace() {
                k += 1;
            }
            if k < no_comments.len() && matches!(no_comments[k], '}' | ']') {
                j += 1;
                continue;
            }
        }
        final_out.push(ch);
        j += 1;
    }
    final_out
}

/// Every setting in the contract. One added there stays off the wire until it
/// is listed here, after checking whether it holds a secret.
pub(crate) const SERVED_SETTINGS: &[&str] = &[
    "favorites",
    "providerModelPreferences",
    "worktreeCleanup",
    "storageCleanup",
    "worktreesDirectory",
    "fastWorktreeCheckout",
    "previousWorktreesDirectories",
    "responseStreamingMode",
    "agentFeedback",
    "enableProviderUpdateChecks",
    "autoUpdateProviders",
    "continueThreadsAfterServerUpdate",
    "keepAwakeWhileAgentsWork",
    "requireConnectDeviceApproval",
    "enableAgentBrowserAccess",
    "enablePreviewTunnel",
    "cloudSpeechCredentials",
    "speechModelId",
    "speechAcceleration",
    "speechModelUnloadTimeout",
    "speechProjectCustomWords",
    "speechPostProcessingModelSelection",
    "projectAgentBrowserAccessOverrides",
    "defaultAutoPull",
    "defaultProjectScripts",
    "projectScriptOverrides",
    "projectAutoPullOverrides",
    "defaultModelSelection",
    "fallbackModelSelection",
    "defaultRuntimeMode",
    "projectSettingsOverrides",
    "projectSettingsFolded",
    "providerDisplayNamesMigrated",
    "enableAgentDeviceAccess",
    "enableDeviceSupport",
    "deviceOnboardingCompleted",
    "githubStarPromptDismissed",
    "deviceHosts",
    "easDeviceHosts",
    "simlockDeviceHosts",
    "simlockDeviceHostsEnabled",
    "sidebarAutoSettleAfterDays",
    "compactIdleThreads",
    "idleCompaction",
    "snoozeLimitedThreads",
    "autoResumeLimitedThreads",
    "snoozePresets",
    "hiddenThreadTags",
    "hideTaggedThreads",
    "guestSharingEnabled",
    "threadGroupsEnabled",
    "workflowsEnabled",
    "workflowSkippedRunsKept",
    "promptSuggestionsEnabled",
    "backgroundCompactionEnabled",
    "mcpGatewayEnabled",
    "eagerMcpServers",
    "dismissedMcpSignIns",
    "disabledAgentMcpServers",
    "sidebarAutoSettleKeepPullRequests",
    "sidebarAutoSettleOnMerge",
    "backgroundActivity",
    "automaticGitFetchInterval",
    "providerHealthRefreshInterval",
    "backgroundActivityProfile",
    "defaultTheme",
    "defaultThemeSetAt",
    "defaultAppearance",
    "defaultAppearanceSetAt",
    "defaultSidebarRowLayout",
    "defaultSidebarRowLayoutSetAt",
    "environmentIcon",
    "environmentName",
    "defaultThreadEnvMode",
    "newWorktreesStartFromOrigin",
    "worktreeSubmodules",
    "addProjectBaseDirectory",
    "ghqCloneLayout",
    "textGenerationModelSelection",
    "threadTitleInstructions",
    "branchNamingMode",
    "branchNamePrefix",
    "branchNameInstructions",
    "removeAgentCreditsOnMerge",
    "sourceControlWritingStyle",
    "sourceControlWriterModelSelection",
    "reviewGuidesEnabled",
    "reviewGuideModelSelection",
    "reviewGuideInstructions",
    "pullRequestMergeMethod",
    "providerInstances",
    "observability",
    "sourceControlHosts",
    "offeredSourceControlProviders",
    "usageLimitSources",
    "textGenerators",
    "secretProviders",
    "usageHistoryRetentionDays",
    "usagePriceOverrides",
    "usageModelAliases",
    "usageModelFilter",
    "mcpServers",
    "codexMcpToolApprovals",
    "disabledSkills",
];

/// The fields each provider marks secret. A driver not listed may hold
/// credentials nothing here recognises, so its config stays on the server.
const PROVIDER_SECRET_FIELDS: &[(&str, &[&str])] = &[
    ("acpRegistry", &[]),
    ("antigravity", &["apiKey"]),
    ("claudeAgent", &[]),
    ("codex", &[]),
    ("cursor", &[]),
    ("fx", &[]),
    ("grok", &[]),
    ("kiro", &[]),
    ("muse", &[]),
    ("opencode", &["serverPassword"]),
    ("pi", &[]),
];

/// The same for source control hosts.
const HOST_SECRET_FIELDS: &[(&str, &[&str])] = &[
    ("azure-devops", &[]),
    ("bitbucket", &["accessToken", "apiToken"]),
    ("cursor-origin", &[]),
    ("forgejo", &[]),
    ("gitcafe", &["token"]),
    ("github", &["tokens", "signIns"]),
    ("gitlab", &[]),
    ("tanstack-source", &["tokens", "signIns"]),
];

/// What a project may override. The contract keeps other keys so writers can
/// send them back; they are not sent here, since nothing says what they hold.
const PROJECT_SETTINGS: &[&str] = &[
    "worktreeCleanup",
    "defaultModelSelection",
    "defaultRuntimeMode",
    "defaultThreadEnvMode",
    "newWorktreesStartFromOrigin",
    "worktreeSubmodules",
    "defaultAutoPull",
    "defaultProjectScripts",
    "enableAgentBrowserAccess",
    "enableAgentDeviceAccess",
    "textGenerationModelSelection",
    "threadTitleInstructions",
    "sourceControlWriterModelSelection",
    "reviewGuideModelSelection",
    "reviewGuideInstructions",
    "sourceControlWritingStyle",
    "removeAgentCreditsOnMerge",
    "branchNamingMode",
    "branchNamePrefix",
    "branchNameInstructions",
    "pullRequestMergeMethod",
    "sidebarAutoSettleOnMerge",
    "sidebarAutoSettleAfterDays",
    "sidebarAutoSettleKeepPullRequests",
    "continueThreadsAfterServerUpdate",
    "responseStreamingMode",
    "speechProjectCustomWords",
    "providerInstances",
    "mcpServers",
    "disabledSkills",
];

fn secret_fields(
    known: &'static [(&str, &[&str])],
    name: Option<&str>,
) -> Option<&'static [&'static str]> {
    known
        .iter()
        .find(|(known, _)| Some(*known) == name)
        .map(|(_, fields)| *fields)
}

/// What one connection is told: what its client said it can decode, and how it
/// reaches this server.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SettingsClient {
    /// It reads a saved secret reference; an older one only reads strings.
    pub secret_references: bool,
    /// It reads usage sources other than `cliproxy`.
    pub http_usage_limit_sources: bool,
    /// No relay or tunnel limits its requests, so it may upload larger files.
    pub direct_route: bool,
    pub tailscale_peer: bool,
}

impl SettingsClient {
    /// Node's `readSettingsClient`: the `clientCapabilities` query value.
    pub fn from_capabilities(capabilities: Option<&str>) -> Self {
        let has = |name| capabilities.is_some_and(|all| all.split(',').any(|one| one == name));
        Self {
            secret_references: has("settingsSecretReferences"),
            http_usage_limit_sources: has("httpUsageLimitSources"),
            ..Self::default()
        }
    }
}

/// The secret provider kinds whose configuration this build knows.
const SECRET_PROVIDER_KINDS: &[&str] = &["one_password"];

/// Replaces every text value, keeping the names around it.
fn mask_all_text(value: &mut Value) {
    match value {
        Value::String(text) if !text.is_empty() => *text = SECRET_REDACTED.to_string(),
        Value::Object(map) => map.values_mut().for_each(mask_all_text),
        Value::Array(entries) => entries.iter_mut().for_each(mask_all_text),
        _ => {}
    }
}

/// Hides values under names that say they are secrets, at any depth. For
/// configuration whose shape nothing here knows.
fn redact_named_secrets(value: &mut Value, client: SettingsClient) {
    match value {
        Value::Object(map) => {
            for (key, entry) in map {
                if is_secret_key_name(key) {
                    redact_single_secret_slot(entry, client.secret_references);
                } else {
                    redact_named_secrets(entry, client);
                }
            }
        }
        Value::Array(entries) => {
            for entry in entries {
                redact_named_secrets(entry, client);
            }
        }
        _ => {}
    }
}

/// Redacts every secret field matching Node's `redactServerSettingsForClient` so raw credentials
/// never appear on the wire or in logs.
pub fn redact_server_settings(settings: &Value, client: SettingsClient) -> Value {
    let client_supports_secret_refs = client.secret_references;
    let mut allowed = Map::new();
    if let Some(input) = settings.as_object() {
        for (key, value) in input {
            if !SERVED_SETTINGS.contains(&key.as_str()) {
                continue;
            }
            let mut candidate = value.clone();
            if matches!(key.as_str(), "providerInstances" | "secretProviders") {
                let Some(entries) = candidate.as_object_mut() else {
                    continue;
                };
                // A newer kind's config may hold credentials nothing here
                // recognises, so it never leaves the server.
                if key == "secretProviders" {
                    for entry in entries.values_mut() {
                        if let Some(object) = entry.as_object_mut() {
                            let kind = object.get("kind").and_then(Value::as_str);
                            if !SECRET_PROVIDER_KINDS.iter().any(|k| Some(*k) == kind) {
                                object.remove("config");
                            }
                        }
                    }
                }
            }
            let singleton = Value::Object(Map::from_iter([(key.clone(), candidate)]));
            let Ok(decoded) = serde_json::from_value::<
                ocean_contracts::generated_contracts::rpc::server_getSettings_Response,
            >(singleton) else {
                continue;
            };
            let Ok(Value::Object(mut shaped)) = serde_json::to_value(decoded) else {
                continue;
            };
            if let Some(mut value) = shaped.remove(key) {
                keep_cleanup_rules(key, input, &mut value);
                if let Some(stored) = input.get(key) {
                    keep_order(&mut value, stored);
                }
                allowed.insert(key.clone(), value);
            }
        }
    }
    let mut cloned = Value::Object(allowed);
    let Some(root) = cloned.as_object_mut() else {
        return cloned;
    };

    if let Some(speech) = root.get_mut("cloudSpeechCredentials") {
        redact_secret_object_fields(speech, None, client_supports_secret_refs);
    }
    if let Some(Value::Object(instances)) = root.get_mut("providerInstances") {
        for instance in instances.values_mut() {
            let driver = instance.get("driver").and_then(Value::as_str);
            let listed = secret_fields(PROVIDER_SECRET_FIELDS, driver);
            if let Some(config) = instance.get_mut("config") {
                match listed {
                    Some(listed) => redact_secret_object_fields(
                        config,
                        Some(&|key| listed.contains(&key) || is_secret_key_name(key)),
                        client_supports_secret_refs,
                    ),
                    // A driver this build does not know keeps its entry and
                    // the names in its config. Nothing says which values are
                    // secrets, so none of its text is sent.
                    None => mask_all_text(config),
                }
            }
            if let Some(Value::Array(env)) = instance.get_mut("environment") {
                redact_variable_list(env);
            }
        }
    }
    if let Some(Value::Object(hosts)) = root.get_mut("sourceControlHosts") {
        hosts.retain(|kind, _| secret_fields(HOST_SECRET_FIELDS, Some(kind)).is_some());
        for (kind, fields) in hosts.iter_mut() {
            let listed = secret_fields(HOST_SECRET_FIELDS, Some(kind)).unwrap_or_default();
            redact_secret_object_fields(
                fields,
                Some(&|key| listed.contains(&key) || is_secret_key_name(key)),
                client_supports_secret_refs,
            );
        }
    }
    if let Some(Value::Object(providers)) = root.get_mut("secretProviders") {
        for entry in providers.values_mut() {
            if let Some(config) = entry.get_mut("config") {
                redact_named_secrets(config, client);
            }
        }
    }
    if let Some(Value::Object(sources)) = root.get_mut("usageLimitSources") {
        // Older clients reject the whole settings payload over other kinds.
        if !client.http_usage_limit_sources {
            sources
                .retain(|_, source| source.get("kind").and_then(Value::as_str) == Some("cliproxy"));
        }
        for source in sources.values_mut() {
            redact_secret_object_fields(
                source,
                Some(&is_secret_key_name),
                client_supports_secret_refs,
            );
        }
    }
    if let Some(Value::Object(generators)) = root.get_mut("textGenerators") {
        for generator in generators.values_mut() {
            redact_secret_object_fields(
                generator,
                Some(&is_secret_key_name),
                client_supports_secret_refs,
            );
        }
    }
    if let Some(Value::Array(eas)) = root.get_mut("easDeviceHosts") {
        for host in eas {
            redact_secret_object_fields(
                host,
                Some(&is_secret_key_name),
                client_supports_secret_refs,
            );
        }
    }
    if let Some(Value::Array(simlock)) = root.get_mut("simlockDeviceHosts") {
        for host in simlock {
            redact_secret_object_fields(
                host,
                Some(&is_secret_key_name),
                client_supports_secret_refs,
            );
        }
    }
    if let Some(Value::Object(mcp)) = root.get_mut("mcpServers") {
        for server in mcp.values_mut() {
            redact_mcp_server(server);
        }
    }
    if let Some(Value::Object(overrides)) = root.get_mut("projectSettingsOverrides") {
        for entry in overrides.values_mut() {
            if let Some(entry) = entry.as_object_mut() {
                entry.retain(|key, _| PROJECT_SETTINGS.contains(&key.as_str()));
            }
            if let Some(Value::Object(mcp)) = entry.get_mut("mcpServers") {
                for server in mcp.values_mut() {
                    redact_mcp_server(server);
                }
            }
        }
    }
    if let Some(Value::Object(obs)) = root.get_mut("observability") {
        for val in obs.values_mut() {
            if let Value::String(url) = val {
                *val = Value::String(redact_url(url));
            }
        }
    }
    cloned
}

/// The generated shapes sort what they hold by key; a client lists instances,
/// servers and the like in the order the file has them.
fn keep_order(shaped: &mut Value, stored: &Value) {
    match (shaped, stored) {
        (Value::Object(shaped), Value::Object(stored)) => {
            let mut rest = std::mem::take(shaped);
            for (key, stored) in stored {
                if let Some(mut value) = rest.shift_remove(key) {
                    keep_order(&mut value, stored);
                    shaped.insert(key.clone(), value);
                }
            }
            shaped.append(&mut rest);
        }
        (Value::Array(shaped), Value::Array(stored)) => {
            for (value, stored) in shaped.iter_mut().zip(stored) {
                keep_order(value, stored);
            }
        }
        _ => {}
    }
}

/// The generated shape reads a custom worktree cleanup as the mode alone; its
/// rules hold nothing secret.
fn keep_cleanup_rules(key: &str, stored: &Map<String, Value>, shaped: &mut Value) {
    let restore = |from: &Value, to: &mut Value| {
        if from["mode"] == "custom" && to.is_object() {
            to["rules"] = from["rules"].clone();
        }
    };
    let Some(stored) = stored.get(key) else {
        return;
    };
    match key {
        "worktreeCleanup" => restore(stored, shaped),
        "projectSettingsOverrides" => {
            for (project, entry) in shaped.as_object_mut().into_iter().flatten() {
                if let Some(cleanup) = entry.get_mut("worktreeCleanup") {
                    restore(&stored[project]["worktreeCleanup"], cleanup);
                }
            }
        }
        _ => {}
    }
}

fn is_secret_reference(value: &Value) -> bool {
    let Some(map) = value.as_object() else {
        return false;
    };
    map.get("provider").and_then(Value::as_str).is_some()
        && map
            .get("reference")
            .and_then(Value::as_str)
            .is_some_and(|r| !r.trim().is_empty())
}

pub(crate) fn is_secret_key_name(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "apikey"
            | "api_key"
            | "authtoken"
            | "auth_token"
            | "accesstoken"
            | "access_token"
            | "agenttoken"
            | "agent_token"
            | "managementkey"
            | "management_key"
            | "bearertoken"
            | "bearer_token"
            | "token"
            | "password"
            | "secret"
            | "clientsecret"
            | "client_secret"
            | "privatekey"
            | "private_key"
    ) || lower.ends_with("apikey")
        || lower.ends_with("authtoken")
        || lower.ends_with("accesstoken")
        || lower.ends_with("secret")
        || lower.ends_with("password")
}

fn redact_secret_object_fields(
    value: &mut Value,
    key_filter: Option<&dyn Fn(&str) -> bool>,
    client_supports_secret_refs: bool,
) {
    let Some(map) = value.as_object_mut() else {
        return;
    };
    for (k, v) in map.iter_mut() {
        if let Some(filter) = key_filter
            && !filter(k)
        {
            continue;
        }
        redact_single_secret_slot(v, client_supports_secret_refs);
    }
}

fn redact_single_secret_slot(value: &mut Value, client_supports_secret_refs: bool) {
    if is_secret_reference(value) {
        if !client_supports_secret_refs {
            *value = Value::String(SECRET_REDACTED.to_string());
        }
        return;
    }
    match value {
        Value::String(s) => {
            if !s.is_empty() {
                *s = SECRET_REDACTED.to_string();
            }
        }
        Value::Object(map) => {
            for entry in map.values_mut() {
                redact_single_secret_slot(entry, client_supports_secret_refs);
            }
        }
        _ => {}
    }
}

fn redact_variable_list(vars: &mut [Value]) {
    for var in vars {
        let Some(obj) = var.as_object_mut() else {
            continue;
        };
        let sensitive = obj
            .get("sensitive")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !sensitive {
            continue;
        }
        if let Some(val) = obj.get("value")
            && is_secret_reference(val)
        {
            continue;
        }
        let had_value = obj
            .get("value")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
            || obj
                .get("valueRedacted")
                .and_then(Value::as_bool)
                .unwrap_or(false);
        obj.insert("value".to_string(), json!(""));
        if had_value {
            obj.insert("valueRedacted".to_string(), json!(true));
        }
    }
}

fn redact_mcp_server(server: &mut Value) {
    let Some(transport) = server.get_mut("transport").and_then(Value::as_object_mut) else {
        return;
    };
    if let Some(Value::Array(env)) = transport.get_mut("env") {
        redact_variable_list(env);
    }
    if let Some(Value::Array(headers)) = transport.get_mut("headers") {
        redact_variable_list(headers);
    }
    if let Some(Value::Object(oauth)) = transport.get_mut("oauth")
        && let Some(Value::Object(cs)) = oauth.get_mut("clientSecret")
        && cs
            .get("sensitive")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    {
        let had = cs
            .get("value")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
            || cs
                .get("valueRedacted")
                .and_then(Value::as_bool)
                .unwrap_or(false);
        cs.insert("value".to_string(), json!(""));
        if had {
            cs.insert("valueRedacted".to_string(), json!(true));
        }
    }
}

/// Node's `redactConfiguredUrl`: the userinfo and every query value, since a
/// configured URL may keep a credential under any name.
pub(crate) fn redact_url(raw: &str) -> String {
    let mut url = raw.to_string();
    if let Some((start, at)) = userinfo(raw) {
        url.replace_range(start..at, "REDACTED:REDACTED");
    }
    let Some(query) = url.find('?') else {
        return url;
    };
    let end = match url.find('#') {
        Some(hash) if hash < query => return url,
        hash => hash.unwrap_or(url.len()),
    };
    let redacted: Vec<String> = url[query + 1..end]
        .split('&')
        .map(|part| match part.split_once('=') {
            Some((name, _)) => format!("{name}=REDACTED"),
            None => part.to_string(),
        })
        .collect();
    url.replace_range(query + 1..end, &redacted.join("&"));
    url
}

/// Where the userinfo starts and where its closing `@` is.
fn userinfo(url: &str) -> Option<(usize, usize)> {
    // A browser ignores these, so they must not hide where the authority starts.
    let kept: Vec<(usize, char)> = url
        .char_indices()
        .filter(|(_, c)| !matches!(c, '\t' | '\n' | '\r'))
        .skip_while(|(_, c)| *c <= ' ')
        .collect();
    let at_is = |index: usize| kept.get(index).map(|(_, c)| *c);
    let slash = |c: Option<char>| matches!(c, Some('/' | '\\'));
    let scheme = kept
        .iter()
        .take_while(|(_, c)| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
        .count();
    let has_scheme = scheme > 0
        && at_is(0).is_some_and(|c| c.is_ascii_alphabetic())
        && at_is(scheme) == Some(':');
    let name: String = kept[..scheme]
        .iter()
        .map(|(_, c)| c.to_ascii_lowercase())
        .collect();
    let special = has_scheme && matches!(name.as_str(), "http" | "https" | "ftp" | "ws" | "wss");
    let mut start = if has_scheme { scheme + 1 } else { 0 };
    if special {
        while slash(at_is(start)) {
            start += 1;
        }
    } else if has_scheme {
        if at_is(start) != Some('/') || at_is(start + 1) != Some('/') {
            return None;
        }
        start += 2;
    } else {
        while slash(at_is(start)) {
            start += 1;
        }
        if start < 2 {
            return None;
        }
    }
    let special = special || !has_scheme;
    let end = (start..kept.len())
        .find(|&index| {
            let c = kept[index].1;
            matches!(c, '/' | '?' | '#') || (special && c == '\\')
        })
        .unwrap_or(kept.len());
    let at = (start..end).rev().find(|&index| kept[index].1 == '@')?;
    Some((kept.get(start)?.0, kept[at].0))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MODERN: SettingsClient = SettingsClient {
        secret_references: true,
        http_usage_limit_sources: true,
        direct_route: false,
        tailscale_peer: false,
    };

    #[test]
    fn what_the_client_negotiated_decides_what_it_is_sent() {
        let settings = json!({
            "providerInstances": {
                "later": {"driver": "later", "config": {"region": "secret-region", "nested": [{"opaque": "secret-later"}]}}
            },
            "usageLimitSources": {
                "a": {"kind": "cliproxy", "url": "http://127.0.0.1:1", "managementKey": "secret-key"},
                "b": {"kind": "http", "url": "http://127.0.0.1:2"}
            },
            "cloudSpeechCredentials": {"openai": {"provider": "one", "reference": "op://v/i/f"}}
        });
        assert_eq!(
            SettingsClient::from_capabilities(Some("other,httpUsageLimitSources")),
            SettingsClient {
                http_usage_limit_sources: true,
                ..SettingsClient::default()
            }
        );
        let old = redact_server_settings(&settings, SettingsClient::from_capabilities(None));
        let new = redact_server_settings(&settings, MODERN);
        assert!(old["usageLimitSources"].get("b").is_none(), "{old}");
        assert!(new["usageLimitSources"].get("b").is_some(), "{new}");
        assert_eq!(old["cloudSpeechCredentials"]["openai"], SECRET_REDACTED);
        assert_eq!(
            new["cloudSpeechCredentials"]["openai"]["reference"],
            "op://v/i/f"
        );
        assert_eq!(
            new["providerInstances"]["later"]["config"]["region"],
            SECRET_REDACTED
        );
        assert!(!old.to_string().contains("secret-"), "{old}");
        assert!(!new.to_string().contains("secret-"), "{new}");
    }

    #[test]
    fn unknown_setting_shapes_do_not_expose_credentials() {
        let settings = json!({
            "defaultTheme": "ocean",
            "futureSetting": {"opaque": "secret-top-level"},
            "secretProviders": {"unknown": {"kind": "new-provider", "label": "Unknown", "config": {"opaque": "secret-provider"}}},
            "providerInstances": {"custom": {"driver": "future-driver", "config": {"nested": {"credential": "secret-driver"}}}},
            "projectSettingsOverrides": {"p": {"unknown": {"credential": "secret-project"}}}
        });
        let result = redact_server_settings(&settings, MODERN);
        let output = result.to_string();
        for secret in [
            "secret-top-level",
            "secret-provider",
            "secret-driver",
            "secret-project",
        ] {
            assert!(!output.contains(secret));
        }
        assert_eq!(result["defaultTheme"], "ocean");
    }

    #[test]
    fn configuration_is_kept_with_only_its_secrets_hidden() {
        let settings = json!({
            "providerInstances": {
                "codex": {"driver": "codex", "enabled": true, "config": {"homePath": "kept-home"}},
                "open": {"driver": "opencode", "config": {"serverUrl": "kept-url", "serverPassword": "secret-password"}}
            },
            "defaultModelSelection": {"instanceId": "codex", "model": "kept-model"},
            "mcpServers": {"files": {"transport": {
                "type": "stdio", "command": "kept-command", "args": [],
                "env": [{"name": "KEY", "value": "secret-env", "sensitive": true}]
            }}},
            "projectSettingsOverrides": {"project-1": {
                "branchNamePrefix": "kept-prefix",
                "mcpServers": {"web": {"transport": {
                    "type": "http", "url": "https://kept.example.invalid/mcp",
                    "headers": [{"name": "Authorization", "value": "secret-header", "sensitive": true}]
                }}}
            }},
            "sourceControlHosts": {
                "github": {"tokens": {"kept.example.invalid": "secret-github"}, "signIns": "secret-sign-in"},
                "bitbucket": {"email": "kept-email", "apiToken": "secret-bitbucket"}
            }
        });
        let result = redact_server_settings(&settings, MODERN);
        let output = result.to_string();
        assert!(!output.contains("secret-"), "{output}");
        for kept in [
            "kept-home",
            "kept-url",
            "kept-model",
            "kept-command",
            "kept-prefix",
            "https://kept.example.invalid/mcp",
            "kept-email",
        ] {
            assert!(output.contains(kept), "{kept} is missing: {output}");
        }
        assert_eq!(
            result["providerInstances"]["open"]["config"]["serverPassword"],
            SECRET_REDACTED
        );
    }

    #[test]
    fn saved_urls_are_redacted_as_node_redacts_them() {
        // What Node's `redactConfiguredUrl` returns for each.
        for (saved, shown) in [
            (
                "https://bucket.example.invalid/f?Signature=abc&size=1#part",
                "https://bucket.example.invalid/f?Signature=REDACTED&size=REDACTED#part",
            ),
            (
                "http://user:pass@host.invalid:1/v1",
                "http://REDACTED:REDACTED@host.invalid:1/v1",
            ),
            (
                " HTTPS:\\\\name@host.invalid?flag&x=a@b",
                " HTTPS:\\\\REDACTED:REDACTED@host.invalid?flag&x=REDACTED",
            ),
            (
                "grpc://a@b@host.invalid/p@q",
                "grpc://REDACTED:REDACTED@host.invalid/p@q",
            ),
            ("host.invalid/#x?y=1", "host.invalid/#x?y=1"),
        ] {
            assert_eq!(redact_url(saved), shown, "{saved}");
        }
    }

    #[test]
    fn redacts_all_secret_categories_and_reloads_jsonc_live()
    -> Result<(), Box<dyn std::error::Error>> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ocean-settings-test-{nanos}"));
        fs::create_dir_all(&dir)?;

        let secret_a = "SENTINEL_OPENAI_SECRET_999";
        let secret_b = "SENTINEL_ENV_TOKEN_888";
        let secret_c = "SENTINEL_GH_PAT_777";
        let secret_d = "SENTINEL_MCP_HDR_666";
        let secret_e = "SENTINEL_OTLP_PASS_555";
        let secret_f = "SENTINEL_EAS_TOKEN_444";

        let settings_text = format!(
            r#"{{
              // JSONC comment allowed
              "defaultTheme": "ocean",
              "cloudSpeechCredentials": {{ "openai": "{secret_a}" }},
              "providerInstances": {{
                "claude": {{
                  "driver": "claudeAgent",
                  "config": {{ "apiKey": "{secret_a}" }},
                  "environment": [
                    {{ "name": "TOKEN", "value": "{secret_b}", "sensitive": true }},
                    {{ "name": "PUBLIC_FLAG", "value": "visible", "sensitive": false }},
                  ],
                }}
              }},
              "sourceControlHosts": {{ "github": {{ "token": {{ "github.com": "{secret_c}" }} }} }},
              "easDeviceHosts": [{{ "id": "h1", "accessToken": "{secret_f}" }}],
              "mcpServers": {{
                "srv": {{
                  "transport": {{
                    "type": "http",
                    "headers": [{{ "name": "Authorization", "value": "{secret_d}", "sensitive": true }}],
                    "oauth": {{ "clientSecret": {{ "value": "{secret_d}", "sensitive": true }} }}
                  }}
                }}
              }},
              "observability": {{
                "otlpTracesUrl": "https://user:{secret_e}@otel.example.com/v1/traces?apiKey={secret_e}",
              }},
            }}"#
        );
        fs::write(dir.join("settings.json"), settings_text)?;
        fs::write(
            dir.join("keybindings.json"),
            r#"[{ "key": "mod+k", "command": "commandPalette.toggle" },]"#,
        )?;

        let store = SettingsStore::load(dir.clone());
        let redacted = store.redacted_settings(MODERN);
        let serialized = redacted.to_string();
        for secret in [secret_a, secret_b, secret_c, secret_d, secret_e, secret_f] {
            assert!(!serialized.contains(secret), "secret leaked: {secret}");
        }
        assert!(serialized.contains("visible"));
        assert_eq!(redacted["defaultTheme"], "ocean");
        assert_eq!(
            redacted["providerInstances"]["claude"]["environment"][0]["valueRedacted"],
            true
        );

        let mut defaults = Map::new();
        defaults.insert("defaultTheme".to_string(), json!("default"));
        let sparse = store.sparse_redacted_settings(&defaults, MODERN);
        assert_eq!(sparse.get("defaultTheme"), Some(&json!("ocean")));

        let mut rx = store.subscribe_changes();
        fs::write(dir.join("settings.json"), r#"{"defaultTheme":"midnight"}"#)?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut saw_change = false;
        while std::time::Instant::now() < deadline {
            if let Ok(ConfigFileChange::SettingsUpdated) = rx.try_recv() {
                saw_change = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(saw_change || store.snapshot().settings["defaultTheme"] == "midnight");

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
