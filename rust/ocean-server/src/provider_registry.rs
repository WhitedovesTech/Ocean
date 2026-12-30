//! Node's provider registry: the status of every provider instance Settings has,
//! checked in the background, remembered on disk, and pushed to clients.

mod updates;

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
};

use ocean_providers::live::{
    Environment, ProviderConfig, ProviderKind,
    status::{self, CheckContext},
};
use serde_json::{Map, Value, json};
use tokio::sync::broadcast;

use crate::{chat, other_agents, server_config::SERVER_VERSION, time};

/// The order Node lists drivers in; others follow by name.
const DRIVER_ORDER: [&str; 7] = [
    "codex",
    "claudeAgent",
    "cursor",
    "opencode",
    "antigravity",
    "fx",
    "kiro",
];

struct Entry {
    snapshot: Map<String, Value>,
    /// What the check is run with. A change builds the instance again.
    fingerprint: String,
    config: ProviderConfig,
    enabled: bool,
    display_name: Option<String>,
    accent_color: Option<String>,
    /// Held while a check runs, so one instance is checked once at a time.
    checking: Arc<tokio::sync::Mutex<u64>>,
}

pub struct ProviderRegistry {
    state_dir: PathBuf,
    cache_dir: PathBuf,
    server_cwd: PathBuf,
    entries: Mutex<HashMap<String, Entry>>,
    /// Rows of saved instances of agents this server does not run.
    others: Mutex<Vec<Map<String, Value>>>,
    changes: broadcast::Sender<()>,
    pub(crate) sign_ins: crate::provider_auth::SignIns,
    pub(crate) installs: crate::provider_install::Installs,
    pub(crate) updates: crate::provider_update::Updates,
    /// `enableProviderUpdateChecks`.
    update_checks: AtomicBool,
}

fn context() -> CheckContext {
    CheckContext {
        checked_at: time::now_iso_utc(),
        ocean_version: SERVER_VERSION.to_string(),
        https_get,
    }
}

fn https_get(url: &str, bearer: &str) -> Result<(u16, Vec<u8>), ()> {
    static AGENT: LazyLock<ureq::Agent> = LazyLock::new(|| crate::github_client::agent(true));
    let mut answer = AGENT
        .get(url)
        .header("authorization", format!("Bearer {bearer}"))
        .call()
        .map_err(drop)?;
    let status = answer.status().as_u16();
    // A body that cannot be read is an answer that cannot be read.
    let body = answer.body_mut().with_config().limit(1 << 20).read_to_vec();
    Ok((status, body.unwrap_or_default()))
}

/// The drivers this server can check.
fn kind(driver: &str) -> Option<ProviderKind> {
    match driver {
        "codex" => Some(ProviderKind::Codex),
        "claudeAgent" => Some(ProviderKind::Claude),
        "opencode" => Some(ProviderKind::OpenCode),
        "antigravity" => Some(ProviderKind::Antigravity),
        _ => None,
    }
}

impl ProviderRegistry {
    /// Reads the settings and what was last found. Nothing is run yet.
    pub fn open(state_dir: &Path, settings: &Value) -> Arc<Self> {
        let home = state_dir.parent().unwrap_or(state_dir);
        let (changes, _) = broadcast::channel(16);
        let registry = Arc::new(Self {
            state_dir: state_dir.to_path_buf(),
            cache_dir: home.join("caches"),
            server_cwd: std::env::current_dir().unwrap_or_default(),
            entries: Mutex::new(HashMap::new()),
            others: Mutex::new(Vec::new()),
            changes,
            sign_ins: Default::default(),
            installs: Default::default(),
            updates: crate::provider_update::Updates::new(updates::release_get),
            update_checks: AtomicBool::new(true),
        });
        registry.reconcile(settings);
        registry
    }

    pub fn subscribe(&self) -> broadcast::Receiver<()> {
        self.changes.subscribe()
    }

    pub(crate) fn instance_ids(&self) -> Vec<String> {
        self.lock().keys().cloned().collect()
    }

    pub(crate) fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    pub(crate) fn instances_of(&self, driver: &str) -> Vec<String> {
        self.lock()
            .iter()
            .filter(|(_, entry)| entry.config.kind.driver() == driver)
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// What signing an instance in runs, and a mark that changes when it does.
    pub(crate) fn sign_in_target(&self, instance_id: &str) -> Option<(ProviderConfig, String)> {
        self.lock()
            .get(instance_id)
            .map(|entry| (entry.config.clone(), entry.fingerprint.clone()))
    }

    /// The instance's `auth.status` as last checked.
    pub(crate) fn auth_status(&self, instance_id: &str) -> Option<String> {
        self.lock().get(instance_id)?.snapshot.get("auth")?["status"]
            .as_str()
            .map(String::from)
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, Entry>> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn config(&self, instance: chat::Instance, kind: ProviderKind) -> ProviderConfig {
        let host_environment: Environment = std::env::vars().collect();
        ProviderConfig {
            kind,
            instance_id: instance.id,
            binary_path: instance.binary_path,
            launch_args: instance.launch_args,
            home_path: instance.home_path,
            host_environment,
            instance_environment: instance.environment,
            attachments_dir: self.state_dir.join("attachments"),
            server_cwd: self.server_cwd.clone(),
            client_version: SERVER_VERSION.to_string(),
            model_aliases: HashMap::new(),
            settings: instance.config,
        }
    }

    /// Applies the settings. Returns the instances whose status is now unknown.
    pub fn reconcile(&self, settings: &Value) -> Vec<String> {
        let settings = crate::settings_secrets::materialize(&self.state_dir, settings);
        let checks = settings["enableProviderUpdateChecks"] != false;
        // A change means every advisory has to be read again.
        let rechecks = self.update_checks.swap(checks, Ordering::Relaxed) != checks;
        let written = &settings["providerInstances"];
        let checked_at = time::now_iso_utc();
        *self
            .others
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = written
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(_, instance)| {
                instance["driver"]
                    .as_str()
                    .is_some_and(other_agents::is_other)
            })
            .filter_map(|(id, instance)| {
                other_agents::row(id, instance, &checked_at)
                    .as_object()
                    .cloned()
            })
            .collect();
        let mut wanted = HashMap::new();
        for instance in chat::instances(&settings) {
            let Some(kind) = kind(instance.driver) else {
                continue;
            };
            let id = instance.id.clone();
            let display = |field: &str| {
                written[id.as_str()][field]
                    .as_str()
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .map(String::from)
            };
            let (display_name, accent_color) = (display("displayName"), display("accentColor"));
            let enabled = instance.enabled;
            let mut config = self.config(instance, kind);
            // The grant sits beside the instance's config, not in it.
            if matches!(kind, ProviderKind::Antigravity | ProviderKind::OpenCode)
                && written[id.as_str()]["usageAccess"] == "allowed"
                && let Some(settings) = config.settings.as_object_mut()
            {
                settings.insert("usageAccess".into(), json!("allowed"));
            }
            let fingerprint = json!([
                config.kind.driver(),
                enabled,
                config.binary_path,
                config.launch_args,
                config.home_path,
                config.instance_environment,
                config.settings,
            ])
            .to_string();
            wanted.insert(
                id,
                (config, enabled, fingerprint, display_name, accent_color),
            );
        }
        let mut entries = self.lock();
        entries.retain(|id, _| wanted.contains_key(id));
        let mut changed = Vec::new();
        for (id, (config, enabled, fingerprint, display_name, accent_color)) in wanted {
            match entries.get_mut(&id) {
                Some(entry) if entry.fingerprint == fingerprint => {
                    // A rename alone restamps what the instance already reported.
                    if entry.display_name != display_name || entry.accent_color != accent_color {
                        entry.display_name = display_name;
                        entry.accent_color = accent_color;
                        stamp_names(entry);
                    }
                }
                _ => {
                    let mut entry = Entry {
                        snapshot: Map::new(),
                        fingerprint,
                        config,
                        enabled,
                        display_name,
                        accent_color,
                        checking: Arc::default(),
                    };
                    let draft = pending(&entry.config, enabled, &self.state_dir);
                    entry.snapshot = stamp(&entry, draft);
                    if let Some(cached) = self.cached(&id) {
                        hydrate(&mut entry.snapshot, &cached);
                    }
                    classify(&mut entry.snapshot);
                    entries.insert(id.clone(), entry);
                    changed.push(id);
                }
            }
        }
        if rechecks {
            changed = entries.keys().cloned().collect();
        }
        drop(entries);
        let _ = self.changes.send(());
        changed
    }

    /// Applies what a sign-in or sign-out found to an instance's row.
    pub(crate) fn change_row(&self, instance_id: &str, change: status::RowChange) {
        let snapshot = {
            let mut entries = self.lock();
            let Some(entry) = entries.get_mut(instance_id) else {
                return;
            };
            for field in change.remove {
                entry.snapshot.remove(*field);
            }
            entry.snapshot.extend(change.set);
            classify(&mut entry.snapshot);
            entry.snapshot.clone()
        };
        self.remember(instance_id, &snapshot);
        let _ = self.changes.send(());
    }

    /// `getProviderRuntimeModeLimits`: the modes an instance's settings turn
    /// off for threads in `cwd`.
    pub fn mode_limits(&self, instance_id: &str, cwd: &str) -> Vec<Value> {
        let config = self
            .lock()
            .get(instance_id)
            .filter(|entry| entry.config.kind == ProviderKind::Claude)
            .map(|entry| entry.config.clone());
        config.map_or_else(Vec::new, |config| status::claude_mode_limits(&config, cwd))
    }

    /// Every instance's last status, in Node's order.
    pub fn list(&self) -> Vec<Value> {
        let mut providers: Vec<Map<String, Value>> = self
            .lock()
            .values()
            .map(|entry| entry.snapshot.clone())
            .collect();
        providers.extend(
            self.others
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .cloned(),
        );
        providers.sort_by(|left, right| {
            let key = |provider: &Map<String, Value>| {
                let text = |name: &str| {
                    provider
                        .get(name)
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string()
                };
                let driver = text("driver");
                let rank = DRIVER_ORDER
                    .iter()
                    .position(|known| *known == driver)
                    .unwrap_or(DRIVER_ORDER.len());
                (rank, driver, text("displayName"), text("instanceId"))
            };
            key(left).cmp(&key(right))
        });
        for provider in &mut providers {
            let id = text(provider, "instanceId").to_string();
            match self.updates.state(&id) {
                Some(state) => provider.insert("updateState".into(), state),
                None => provider.remove("updateState"),
            };
        }
        providers.into_iter().map(Value::Object).collect()
    }

    fn cache_file(&self, instance_id: &str) -> Option<PathBuf> {
        (!instance_id.contains(['/', '\\']) && instance_id != "..")
            .then(|| self.cache_dir.join(format!("{instance_id}.json")))
    }

    fn cached(&self, instance_id: &str) -> Option<Map<String, Value>> {
        let text = std::fs::read_to_string(self.cache_file(instance_id)?).ok()?;
        match serde_json::from_str(&text).ok()? {
            Value::Object(cached) => Some(cached),
            _ => None,
        }
    }

    fn remember(&self, instance_id: &str, snapshot: &Map<String, Value>) {
        let Some(file) = self.cache_file(instance_id) else {
            return;
        };
        let mut kept = snapshot.clone();
        for field in ["updateState", "workspaceSnapshots", "workspaceRescannedAt"] {
            kept.remove(field);
        }
        let Ok(text) = serde_json::to_string_pretty(&Value::Object(kept)) else {
            return;
        };
        let partial = file.with_extension("json.tmp");
        let written = std::fs::create_dir_all(&self.cache_dir)
            .and_then(|()| std::fs::write(&partial, format!("{text}\n")))
            .and_then(|()| std::fs::rename(&partial, &file));
        if written.is_err() {
            eprintln!("could not remember the status of provider {instance_id}");
        }
    }

    /// Checks one instance. A caller that waited for a check already running
    /// takes its result.
    async fn check(self: &Arc<Self>, instance_id: &str) {
        let Some(checking) = self
            .lock()
            .get(instance_id)
            .map(|entry| entry.checking.clone())
        else {
            return;
        };
        let before = checking.try_lock().map(|done| *done).ok();
        let mut done = checking.lock().await;
        if before.is_none() && *done > 0 {
            return;
        }
        let Some((config, enabled, fingerprint, previous)) =
            self.lock().get(instance_id).map(|entry| {
                (
                    entry.config.clone(),
                    entry.enabled,
                    entry.fingerprint.clone(),
                    entry.snapshot.clone(),
                )
            })
        else {
            return;
        };
        let context = context();
        let draft = match config.kind {
            ProviderKind::Codex => status::codex_status(&config, enabled, &context).await,
            // Node runs Claude in the state folder: a wrapper scoped to the
            // server's folder could refuse to run there.
            ProviderKind::Claude => {
                status::claude_status(&config, enabled, &context, &self.state_dir).await
            }
            ProviderKind::OpenCode => status::opencode_status(&config, enabled, &context).await,
            ProviderKind::Antigravity => {
                status::antigravity_status(&config, enabled, &context, &self.state_dir, &previous)
                    .await
            }
        };
        *done += 1;
        // Read after the row is out, as Node does: a read can take half a minute.
        let reads_usage = config.kind == ProviderKind::Antigravity
            && enabled
            && config.settings["usageAccess"] == "allowed";
        let snapshot = {
            let mut entries = self.lock();
            // Settings can replace the instance while it is checked.
            let Some(entry) = entries
                .get_mut(instance_id)
                .filter(|entry| entry.fingerprint == fingerprint)
            else {
                return;
            };
            let mut next = stamp(entry, draft);
            advise(&entry.snapshot, &mut next, &context);
            merge(&entry.snapshot, &mut next);
            keep_usage(&entry.snapshot, &mut next);
            classify(&mut next);
            entry.snapshot = next.clone();
            next
        };
        self.remember(instance_id, &snapshot);
        let _ = self.changes.send(());
        self.enrich_after_check(instance_id).await;
        if reads_usage
            && on(&snapshot, "installed")
            && text(&snapshot, "status") != "error"
            && auth_status(&snapshot) != "unauthenticated"
        {
            let registry = Arc::clone(self);
            let instance_id = instance_id.to_string();
            tokio::spawn(async move { registry.read_usage(&instance_id, config).await });
        }
    }

    /// Adds an Antigravity instance's limits to its row.
    async fn read_usage(&self, instance_id: &str, config: ProviderConfig) {
        let read =
            status::read_antigravity_usage(&config, &self.state_dir, &time::now_iso_utc()).await;
        let previous = self
            .lock()
            .get(instance_id)
            .map(|entry| entry.snapshot.clone());
        let Some(previous) = previous else {
            return;
        };
        let mut set = Map::new();
        // A failed read keeps the windows already shown.
        let shown = previous
            .get("usageLimits")
            .is_some_and(|limits| limits["windows"].as_array().is_some_and(|w| !w.is_empty()));
        if !(shown && read.limits["unavailable"]["reason"] == "probeFailed") {
            set.insert("usageLimits".into(), read.limits);
        }
        if let Some(email) = read.cli_email
            && auth_status(&previous) != "unauthenticated"
            && let Some(mut auth) = previous.get("auth").and_then(Value::as_object).cloned()
        {
            match email {
                Some(email) => auth.insert("email".into(), json!(email)),
                None => auth.remove("email"),
            };
            set.insert("auth".into(), Value::Object(auth));
        }
        self.change_row(instance_id, status::RowChange { set, remove: &[] });
    }

    /// Checks the named instances side by side, or all of them.
    pub async fn refresh(self: &Arc<Self>, instance_ids: Option<Vec<String>>) {
        let ids = instance_ids.unwrap_or_else(|| self.lock().keys().cloned().collect());
        let checks: Vec<_> = ids
            .into_iter()
            .map(|id| {
                let registry = Arc::clone(self);
                tokio::spawn(async move { registry.check(&id).await })
            })
            .collect();
        for check in checks {
            let _ = check.await;
        }
    }

    /// Checks everything now, then again whatever a settings change touches.
    pub fn watch(self: &Arc<Self>, settings: crate::settings::SettingsStore) {
        let mut changes = settings.subscribe_changes();
        let registry = Arc::clone(self);
        tokio::spawn(async move {
            let checking = Arc::clone(&registry);
            tokio::spawn(async move { checking.refresh(None).await });
            loop {
                match changes.recv().await {
                    Ok(crate::settings::ConfigFileChange::SettingsUpdated)
                    | Err(broadcast::error::RecvError::Lagged(_)) => {
                        let changed = registry.reconcile(&settings.snapshot().settings);
                        let checking = Arc::clone(&registry);
                        tokio::spawn(async move { checking.refresh(Some(changed)).await });
                    }
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Closed) => return,
                }
            }
        });
    }
}

fn pending(config: &ProviderConfig, enabled: bool, state_dir: &Path) -> Map<String, Value> {
    let context = context();
    match config.kind {
        ProviderKind::Claude => status::pending_claude(config, enabled, &context),
        ProviderKind::OpenCode => status::pending_opencode(config, enabled, &context),
        ProviderKind::Antigravity => {
            status::pending_antigravity(config, enabled, &context, state_dir)
        }
        ProviderKind::Codex => status::pending_codex(config, enabled, &context),
    }
}

/// Adds what only the server knows: the instance, its names and continuation.
fn stamp(entry: &Entry, draft: Map<String, Value>) -> Map<String, Value> {
    let driver = entry.config.kind.driver();
    let mut snapshot = draft;
    snapshot.insert("instanceId".into(), json!(entry.config.instance_id));
    snapshot.insert("driver".into(), json!(driver));
    if let Some(name) = &entry.display_name {
        snapshot.insert("displayName".into(), json!(name));
    }
    if let Some(color) = &entry.accent_color {
        snapshot.insert("accentColor".into(), json!(color));
    }
    let key = match entry.config.kind {
        ProviderKind::Codex => status::codex_home(&entry.config).continuation_key(),
        ProviderKind::Claude => status::claude_continuation_key(&entry.config),
        _ => format!("{driver}:instance:{}", entry.config.instance_id),
    };
    snapshot.insert("continuation".into(), json!({ "groupKey": key }));
    snapshot.insert(
        "investigatesCheckout".into(),
        json!(matches!(
            entry.config.kind,
            ProviderKind::Codex | ProviderKind::Claude
        )),
    );
    snapshot
}

fn stamp_names(entry: &mut Entry) {
    let default = match entry.config.kind {
        ProviderKind::Claude => "Claude",
        ProviderKind::OpenCode => "OpenCode",
        ProviderKind::Antigravity => "Antigravity",
        ProviderKind::Codex => "Codex",
    };
    let name = entry.display_name.clone().unwrap_or_else(|| default.into());
    entry.snapshot.insert("displayName".into(), json!(name));
    match &entry.accent_color {
        Some(color) => entry.snapshot.insert("accentColor".into(), json!(color)),
        None => entry.snapshot.remove("accentColor"),
    };
}

/// The advisory a check comes with, before the newest version is looked up:
/// the last answer for the same installed version stays, so a known update does
/// not blink out on every recheck.
fn advise(
    previous: &Map<String, Value>,
    snapshot: &mut Map<String, Value>,
    context: &CheckContext,
) {
    // A turned-off provider is not looked up at all. Antigravity's own check
    // says what there is to update.
    if !on(snapshot, "enabled") {
        return;
    }
    // The CLI on this machine is what an update changes, where it is known.
    let version = snapshot
        .get("installedVersion")
        .or_else(|| snapshot.get("version"))
        .cloned()
        .unwrap_or(Value::Null);
    if let Some(known) = previous.get("versionAdvisory")
        && on(snapshot, "installed")
        && known["latestVersion"].is_string()
        && known["currentVersion"] == version
    {
        snapshot.insert("versionAdvisory".into(), known.clone());
        return;
    }
    if text(snapshot, "driver") == "antigravity" {
        return;
    }
    let advisory = status::manual_advisory(&version, &json!(context.checked_at));
    snapshot.insert("versionAdvisory".into(), advisory);
}

fn classify(snapshot: &mut Map<String, Value>) {
    status::apply_compatibility(snapshot, SERVER_VERSION);
}

fn text<'a>(snapshot: &'a Map<String, Value>, name: &str) -> &'a str {
    snapshot
        .get(name)
        .and_then(Value::as_str)
        .unwrap_or_default()
}

fn on(snapshot: &Map<String, Value>, name: &str) -> bool {
    snapshot.get(name) == Some(&Value::Bool(true))
}

fn models(snapshot: &Map<String, Value>) -> Vec<Value> {
    snapshot
        .get("models")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn auth_status(snapshot: &Map<String, Value>) -> &str {
    snapshot
        .get("auth")
        .and_then(|auth| auth["status"].as_str())
        .unwrap_or_default()
}

/// `shouldRetainMissingProviderModels` for Codex and Claude.
fn keeps_missing_models(next: &Map<String, Value>) -> bool {
    if text(next, "driver") == "claudeAgent" {
        return text(next, "status") != "ready" || on(next, "modelsIncomplete");
    }
    if text(next, "driver") == "antigravity" {
        // Its check neither signs in nor lists models.
        if !on(next, "enabled") || auth_status(next) == "unauthenticated" {
            return false;
        }
        let status = text(next, "status");
        return status == "warning" && auth_status(next) == "unknown"
            || !on(next, "installed") && status == "warning"
            || on(next, "installed") && status == "error";
    }
    if !on(next, "enabled") || auth_status(next) == "unauthenticated" {
        return false;
    }
    let pending = !on(next, "installed") && text(next, "status") == "warning";
    let incomplete = on(next, "installed") && matches!(text(next, "status"), "error" | "warning");
    pending || incomplete
}

fn has_options(model: &Value) -> bool {
    model["capabilities"]["optionDescriptors"]
        .as_array()
        .is_some_and(|options| !options.is_empty())
}

/// A select that arrives without a default keeps the one it had.
fn keep_defaults(mut capabilities: Value, previous: &Value) -> Value {
    let Some(previous) = previous["optionDescriptors"].as_array() else {
        return capabilities;
    };
    for option in capabilities["optionDescriptors"]
        .as_array_mut()
        .into_iter()
        .flatten()
    {
        if option["type"] != "select" || !option["currentValue"].is_null() {
            continue;
        }
        let kept = previous
            .iter()
            .find(|old| old["id"] == option["id"] && old["type"] == "select")
            .map(|old| old["currentValue"].clone())
            .filter(|value| {
                !value.is_null()
                    && option["options"]
                        .as_array()
                        .is_some_and(|offered| offered.iter().any(|choice| choice["id"] == *value))
            });
        if let Some(kept) = kept {
            option["currentValue"] = kept;
        }
    }
    capabilities
}

/// `mergeProviderSnapshot`: a check that could not list models keeps those it
/// had.
/// A usage read that fails keeps the limits already shown for the same account
/// (`resolveUsageLimitsAfterProbe`).
fn keep_usage(previous: &Map<String, Value>, next: &mut Map<String, Value>) {
    let account = |row: &Map<String, Value>| {
        let auth = row.get("auth")?;
        Some((auth["email"].clone(), auth["workspaceId"].clone()))
    };
    let failed = next
        .get("usageLimits")
        .is_some_and(|limits| limits["unavailable"]["reason"] == "probeFailed");
    if let Some(shown) = previous.get("usageLimits")
        && failed
        && shown.get("unavailable").is_none()
        && account(previous) == account(next)
    {
        next.insert("usageLimits".into(), shown.clone());
    }
}

fn merge(previous: &Map<String, Value>, next: &mut Map<String, Value>) {
    let retain = keeps_missing_models(next);
    let listed = models(next);
    let before = models(previous);
    let updates: Vec<Value> = next
        .get("updateRequiredModels")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let retainable: Vec<Value> = before
        .iter()
        .filter(|model| {
            model["isCustom"] != true
                && !updates.iter().any(|needed| needed["slug"] == model["slug"])
        })
        .cloned()
        .collect();
    let merged = if retain && listed.is_empty() && !retainable.is_empty() {
        retainable
    } else {
        let keep_default =
            !listed.is_empty() && !listed.iter().any(|model| model["isDefault"] == true);
        let mut merged: Vec<Value> = listed
            .into_iter()
            .map(|mut model| {
                let Some(old) = before.iter().find(|old| old["slug"] == model["slug"]) else {
                    return model;
                };
                model["capabilities"] = if !has_options(&model) && has_options(old) {
                    old["capabilities"].clone()
                } else {
                    keep_defaults(model["capabilities"].take(), &old["capabilities"])
                };
                if keep_default && old["isDefault"] == true {
                    model["isDefault"] = json!(true);
                    let mut aliases: Vec<Value> = Vec::new();
                    for alias in [&model["aliases"], &old["aliases"]]
                        .into_iter()
                        .filter_map(Value::as_array)
                        .flatten()
                    {
                        if !aliases.contains(alias) {
                            aliases.push(alias.clone());
                        }
                    }
                    if !aliases.is_empty() {
                        model["aliases"] = Value::Array(aliases);
                    }
                }
                model
            })
            .collect();
        if retain {
            let added: Vec<Value> = retainable
                .into_iter()
                .filter(|old| !merged.iter().any(|model| model["slug"] == old["slug"]))
                .collect();
            merged.extend(added);
        }
        merged
    };
    // One failed check after a ready one is often transient.
    let keeps_ready = on(next, "enabled")
        && on(next, "installed")
        && matches!(text(next, "status"), "error" | "warning")
        && auth_status(next) != "unauthenticated"
        && !merged.is_empty()
        && (text(previous, "status") == "ready"
            || (on(previous, "modelsRetained")
                && previous.get("checkedAt") == next.get("checkedAt")));
    next.insert("models".into(), Value::Array(merged));
    if keeps_ready {
        next.insert("modelsRetained".into(), json!(true));
    }
}

/// `hydrateCachedProvider`: what the last run found, shown until it is checked
/// again.
fn hydrate(snapshot: &mut Map<String, Value>, cached: &Map<String, Value>) {
    let same = |name: &str| snapshot.get(name) == cached.get(name);
    if !same("instanceId") || !same("driver") || !on(snapshot, "enabled") || !same("enabled") {
        return;
    }
    let mut listed = models(snapshot);
    let added: Vec<Value> = models(cached)
        .into_iter()
        .filter(|old| {
            old["isCustom"] != true && !listed.iter().any(|model| model["slug"] == old["slug"])
        })
        .collect();
    listed.extend(added);
    snapshot.insert("models".into(), Value::Array(listed));
    snapshot.remove("message");
    for field in [
        "installed",
        "version",
        "status",
        "auth",
        "checkedAt",
        "slashCommands",
        "skills",
        "message",
    ] {
        if let Some(value) = cached.get(field) {
            snapshot.insert(field.into(), value.clone());
        }
    }
}
