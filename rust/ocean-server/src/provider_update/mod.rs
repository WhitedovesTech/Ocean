//! `server.updateProvider`: Node's `providerMaintenanceRunner`, its command
//! coordinator and installation gate.
//!
//! An update runs apart from the request that asked for it: a killed installer
//! leaves the program half replaced, so it is never cut off.

pub mod auto;
pub use auto::start;
pub(crate) mod gate;
pub(crate) mod machine;

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use ocean_contracts::generated_contracts::rpc;
use ocean_providers::live::{
    maintenance::{self, Capabilities, LatestVersions},
    status,
};
use serde::Deserialize as _;
use serde_json::{Value, json};

use crate::{
    orchestrator::engine::Engine, provider_registry::ProviderRegistry,
    server_config::SERVER_VERSION, time,
};

const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
const BUSY_MESSAGE: &str = "Active turns or a running server are using this provider. Finish or stop them, then try updating again.";
const CHANGED_MESSAGE: &str = "Provider installation changed. Refresh and try again.";
const UNVERIFIED_MESSAGE: &str =
    "Could not verify the latest provider version. Check the network connection and try again.";
const INCOMPATIBLE_MESSAGE: &str = "The latest provider version is incompatible with this Ocean release. Review provider settings.";
const OPENCODE_RESTART_MESSAGE: &str =
    "OpenCode CLI updated. Restart the configured local OpenCode server to use the new version.";

/// What the server keeps about updates, by instance.
pub(crate) struct Updates {
    pub(crate) versions: LatestVersions,
    /// The last update of an instance, and the version it was asked for.
    states: Mutex<HashMap<String, (Value, Option<String>)>>,
    running: Mutex<HashSet<String>>,
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Who owns each instance's program, for the settings it was found with.
    pub(crate) found: Mutex<HashMap<String, (String, Instant, Capabilities)>>,
}

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Updates {
    pub(crate) fn new(get: maintenance::Get) -> Self {
        Self {
            versions: LatestVersions::new(get),
            states: Mutex::default(),
            running: Mutex::default(),
            locks: Mutex::default(),
            found: Mutex::default(),
        }
    }

    pub(crate) fn state(&self, instance_id: &str) -> Option<Value> {
        lock(&self.states)
            .get(instance_id)
            .map(|(state, _)| state.clone())
    }

    /// `None` takes the state away. Says whether anything changed.
    fn set(&self, instance_ids: &[String], state: Option<&Value>, target: Option<&str>) -> bool {
        let mut states = lock(&self.states);
        let mut changed = false;
        for id in instance_ids {
            changed |= match state {
                Some(state) => {
                    let next = (state.clone(), target.map(String::from));
                    states.insert(id.clone(), next.clone()) != Some(next)
                }
                None => states.remove(id).is_some(),
            };
        }
        changed
    }

    fn raw(&self, instance_id: &str) -> Option<(Value, Option<String>)> {
        lock(&self.states).get(instance_id).cloned()
    }

    fn restore(&self, previous: &HashMap<String, Option<(Value, Option<String>)>>) -> bool {
        let mut states = lock(&self.states);
        let mut changed = false;
        for (id, entry) in previous {
            changed |= match entry {
                Some(value) => states.insert(id.clone(), value.clone()) != Some(value.clone()),
                None => states.remove(id).is_some(),
            };
        }
        changed
    }

    /// A current latest version resolves a failed or unchanged update, but not
    /// a failed install of a recommended version.
    pub(crate) fn resolved_by_current(&self, instance_id: &str) {
        let mut states = lock(&self.states);
        if states.get(instance_id).is_some_and(|(state, target)| {
            target.is_none() && matches!(state["status"].as_str(), Some("unchanged" | "failed"))
        }) {
            states.remove(instance_id);
        }
    }
}

fn error(provider: &str, reason: impl Into<String>) -> Value {
    json!({
        "_tag": "ServerProviderUpdateError",
        "provider": provider,
        "reason": reason.into(),
    })
}

fn state(
    status: &str,
    started_at: Option<&str>,
    finished: bool,
    message: impl Into<String>,
    output: Option<String>,
) -> Value {
    json!({
        "status": status,
        "startedAt": started_at,
        "finishedAt": finished.then(time::now_iso_utc),
        "message": message.into(),
        "output": output,
    })
}

type CanStart = Arc<dyn Fn(Option<&str>) -> bool + Send + Sync>;

pub(super) struct AutoPolicy {
    pub(super) drop_if_busy: bool,
    pub(super) can_start: CanStart,
}

struct Run {
    registry: Arc<ProviderRegistry>,
    engine: Option<Arc<Engine>>,
    driver: String,
    instance_id: String,
    target: Option<String>,
    lock_key: String,
    target_key: String,
    /// Instances shown this update's progress.
    shown: Vec<String>,
    started_at: String,
    auto: Option<AutoPolicy>,
    previous: HashMap<String, Option<(Value, Option<String>)>>,
}

impl Run {
    fn save_previous(&mut self, ids: &[String]) {
        if self.auto.is_none() {
            return;
        }
        for id in ids {
            self.previous
                .entry(id.clone())
                .or_insert_with(|| self.registry.updates.raw(id));
        }
    }

    fn restore_previous(&self) {
        if self.registry.updates.restore(&self.previous) {
            self.registry.changed();
        }
    }

    fn publish(&self, value: Option<Value>) {
        if self
            .registry
            .updates
            .set(&self.shown, value.as_ref(), self.target.as_deref())
        {
            self.registry.changed();
        }
    }

    fn running(&self, message: impl Into<String>) {
        self.publish(Some(state(
            "running",
            Some(&self.started_at),
            false,
            message,
            None,
        )));
    }

    fn end(&self, status: &str, message: impl Into<String>, output: Option<String>) {
        self.publish(Some(state(
            status,
            Some(&self.started_at),
            true,
            message,
            output,
        )));
    }

    fn fail(&self, message: impl Into<String>) {
        self.end("failed", message, None);
    }

    async fn fresh(&self) -> Capabilities {
        self.registry
            .capabilities(&self.instance_id, &self.driver, true)
            .await
    }

    /// Instances whose program this run replaces, which drain first.
    async fn sharing(&self, install_path: Option<&str>) -> Vec<String> {
        let mut sharing = vec![self.instance_id.clone()];
        for (id, _) in self.registry.instances(&self.driver) {
            if id == self.instance_id {
                continue;
            }
            let other = self.registry.capabilities(&id, &self.driver, false).await;
            if other.lock_key() == Some(self.lock_key.as_str())
                || (install_path.is_some() && other.install_path.as_deref() == install_path)
            {
                sharing.push(id);
            }
        }
        sharing
    }

    /// The version an update would install now, and Ocean's verdict on it.
    async fn candidate(&self, capabilities: &Capabilities) -> (Option<String>, Option<String>) {
        let version = match &self.target {
            Some(target) => Some(target.clone()),
            None => {
                let versions = &self.registry.updates.versions;
                versions.invalidate(capabilities);
                maintenance::latest_version(versions, capabilities, false).await
            }
        };
        let verdict =
            status::compatibility_status(&self.driver, version.as_deref(), SERVER_VERSION);
        (version, verdict)
    }

    fn incompatible(verdict: Option<&str>) -> bool {
        matches!(verdict, Some("broken" | "unsupported"))
    }

    async fn update(&mut self) {
        self.running("Checking for the latest version");
        // The program may have changed since the lock's key was read.
        let fresh = self.fresh().await;
        if fresh.lock_key() != Some(self.lock_key.as_str()) {
            return self.fail(CHANGED_MESSAGE);
        }
        let fresh_target = maintenance::target_key(&fresh);
        if let Some(next) = fresh_target.filter(|next| *next != self.target_key) {
            let shown = self
                .registry
                .showing(&self.driver, &self.instance_id, &next)
                .await;
            let left: Vec<String> = self
                .shown
                .iter()
                .filter(|id| !shown.contains(id))
                .cloned()
                .collect();
            self.save_previous(&shown);
            self.save_previous(&left);
            if self.registry.updates.set(&left, None, None) {
                self.registry.changed();
            }
            self.shown = shown;
            self.target_key = next;
            self.running("Checking for the latest version");
        }
        let (mut candidate, verdict) = self.candidate(&fresh).await;
        let command = match &self.target {
            Some(target) => maintenance::targeted_update(&fresh, target),
            None => maintenance::latest_update(&fresh, candidate.as_deref()),
        };
        let unverified = self.target.is_none() && fresh.require_verified && candidate.is_none();
        let rejected = match &self.target {
            Some(target) => {
                command.is_none()
                    || status::recommended_version(&self.driver, SERVER_VERSION).as_deref()
                        != Some(target)
                    || verdict.as_deref() != Some("supported")
            }
            None => unverified || Self::incompatible(verdict.as_deref()),
        };
        let Some(command) = command.filter(|_| !rejected) else {
            return self.fail(if self.target.is_some() {
                "This version is no longer recommended or this installer cannot install a specific version. Refresh provider settings."
            } else if unverified {
                UNVERIFIED_MESSAGE
            } else {
                INCOMPATIBLE_MESSAGE
            });
        };
        if let Some(auto) = &self.auto
            && !(auto.can_start)(candidate.as_deref())
        {
            self.restore_previous();
            return;
        }
        if self.target.is_none() {
            let prior = self.registry.row_text(&self.instance_id, "checkedAt");
            self.registry
                .refresh(Some(vec![self.instance_id.clone()]))
                .await;
            let current = self
                .registry
                .enriched(&self.instance_id, &fresh, false)
                .await
                .is_some_and(|row| {
                    prior.is_some()
                        && row["checkedAt"].as_str() != prior.as_deref()
                        && row["installed"] == true
                        && row["status"] != "error"
                        && row["versionAdvisory"]["status"] == "current"
                });
            if current {
                let restart = self.registry.needs_restart(&self.instance_id);
                return self.end(
                    "succeeded",
                    if restart {
                        OPENCODE_RESTART_MESSAGE
                    } else {
                        "Already up to date."
                    },
                    None,
                );
            }
        }
        self.running("Waiting for running provider work to finish.");
        let sharing = self.sharing(fresh.install_path.as_deref()).await;
        let engine = self.engine.clone();
        let drop_if_busy = self.auto.as_ref().is_some_and(|policy| policy.drop_if_busy);
        let _held = if drop_if_busy {
            let Some(held) = gate::try_hold(&sharing) else {
                self.restore_previous();
                return;
            };
            if let Some(engine) = engine
                && engine.release_for_update(&sharing).await
            {
                self.restore_previous();
                return;
            }
            held
        } else {
            let drained = tokio::time::timeout(DRAIN_TIMEOUT, async {
                let held = gate::hold(&sharing).await;
                if let Some(engine) = engine {
                    while engine.release_for_update(&sharing).await {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
                held
            })
            .await;
            let Ok(held) = drained else {
                return self.fail(BUSY_MESSAGE);
            };
            held
        };
        // The drain can take a while; the program may have changed meanwhile.
        let current = self.fresh().await;
        if current.lock_key() != Some(self.lock_key.as_str())
            || maintenance::target_key(&current) != maintenance::target_key(&fresh)
        {
            return self.fail(CHANGED_MESSAGE);
        }
        if should_recheck_candidate(
            self.target.is_none(),
            fresh.require_verified,
            self.auto.is_some(),
        ) {
            self.running("Checking for the latest version");
            let (next_candidate, verdict) = self.candidate(&fresh).await;
            if fresh.require_verified && next_candidate.is_none() {
                return self.fail(UNVERIFIED_MESSAGE);
            }
            if Self::incompatible(verdict.as_deref()) {
                return self.fail(INCOMPATIBLE_MESSAGE);
            }
            candidate = next_candidate;
        }
        if let Some(auto) = &self.auto
            && !(auto.can_start)(candidate.as_deref())
        {
            self.restore_previous();
            return;
        }
        // Marked once this server's own work has drained, so other servers wait
        // for the install alone.
        let location = fresh.command_path.as_deref().or(fresh.lock_key());
        let marked = location.and_then(|at| machine::mark_installing(&self.driver, at));
        self.running(format!("Running {}", maintenance::describe(&command)));
        let environment = self.registry.update_environment(&command);
        let outcome =
            maintenance::run_update(&command, &environment, |line| self.running(line)).await;
        drop(marked);
        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(message) => return self.fail(message),
        };
        let output = maintenance::output(&outcome);
        if outcome.code != Some(0) {
            eprintln!("provider update command failed with {:?}", outcome.code);
            return self.end("failed", maintenance::failure_message(&outcome), output);
        }
        self.running("Verifying the installed version");
        let verified = self.fresh().await;
        self.registry.updates.versions.invalidate(&verified);
        let checked = self
            .registry
            .refresh_after_update(&self.driver, &self.instance_id)
            .await;
        let row = if checked {
            self.registry
                .enriched(&self.instance_id, &verified, false)
                .await
        } else {
            None
        };
        let text = |name: &str| row.as_ref().and_then(|row| row[name].as_str());
        let could_not_verify = row.as_ref().is_none_or(|row| {
            let installed = row
                .get("installedVersion")
                .unwrap_or(&row["version"])
                .as_str();
            row["installed"] != true
                || (row["status"] == "error"
                    && (row["auth"]["status"] != "unauthenticated" || text("version").is_none()))
                || self.target.as_deref().is_some_and(|target| {
                    installed.map(|version| version.strip_prefix('v').unwrap_or(version))
                        != Some(target)
                })
        });
        let startup_failure = text("message")
            .map(str::trim)
            .filter(|message| !message.is_empty() && text("status") == Some("error"));
        let still_outdated = self.target.is_none()
            && row
                .as_ref()
                .is_some_and(|row| row["versionAdvisory"]["status"] == "behind_latest");
        let message = if could_not_verify {
            match startup_failure {
                Some(failure) => {
                    format!("Update command completed, but the provider cannot start: {failure}")
                }
                None => {
                    "Update command completed, but Ocean could not verify the provider version."
                        .into()
                }
            }
        } else if still_outdated {
            "Update command completed, but Ocean still detects an outdated provider version.".into()
        } else if self.registry.needs_restart(&self.instance_id) {
            OPENCODE_RESTART_MESSAGE.into()
        } else {
            "Provider updated.".into()
        };
        let status = if could_not_verify || still_outdated {
            "unchanged"
        } else {
            "succeeded"
        };
        self.end(status, message, output);
    }
}

async fn run(mut run: Run) -> Result<Value, Value> {
    let registry = Arc::clone(&run.registry);
    let drop_if_busy = run.auto.as_ref().is_some_and(|policy| policy.drop_if_busy);
    if !lock(&registry.updates.running).insert(run.target_key.clone()) {
        return Err(error(
            &run.driver,
            "An update is already running for this provider.",
        ));
    }
    let target_key = run.target_key.clone();
    let queue = Arc::clone(
        lock(&registry.updates.locks)
            .entry(run.lock_key.clone())
            .or_default(),
    );
    if drop_if_busy {
        if let Ok(_turn) = queue.try_lock()
            && let Ok(_machine) = machine::try_update_lock(&run.lock_key)
        {
            let shown = run.shown.clone();
            run.save_previous(&shown);
            run.started_at = time::now_iso_utc();
            run.update().await;
        }
    } else {
        run.publish(Some(state(
            "queued",
            None,
            false,
            "Waiting for another provider update to finish.",
            None,
        )));
        let _turn = queue.lock().await;
        let _machine = machine::update_lock(&run.lock_key).await;
        run.started_at = time::now_iso_utc();
        run.update().await;
    }
    lock(&registry.updates.running).remove(&target_key);
    Ok(json!({ "providers": registry.list() }))
}

pub(super) async fn run_auto(
    registry: Arc<ProviderRegistry>,
    engine: Arc<Engine>,
    driver: String,
    instance_id: String,
    capabilities: Capabilities,
    auto: AutoPolicy,
) {
    let (Some(lock_key), Some(target_key)) = (
        capabilities.lock_key().map(String::from),
        maintenance::target_key(&capabilities),
    ) else {
        return;
    };
    let shown = registry.showing(&driver, &instance_id, &target_key).await;
    let _ = run(Run {
        registry,
        engine: Some(engine),
        target: None,
        driver,
        instance_id,
        lock_key,
        target_key,
        shown,
        started_at: String::new(),
        auto: Some(auto),
        previous: HashMap::new(),
    })
    .await;
}

pub(crate) enum Reply {
    Done(Result<Value, Value>),
    Invalid,
}

fn should_recheck_candidate(is_latest: bool, require_verified: bool, is_auto: bool) -> bool {
    is_latest && (require_verified || is_auto)
}

pub(crate) async fn answer(
    registry: Option<Arc<ProviderRegistry>>,
    engine: Option<Arc<Engine>>,
    payload: Value,
) -> Reply {
    if rpc::server_updateProvider_Request::deserialize(&payload).is_err() {
        return Reply::Invalid;
    }
    let driver = payload["provider"].as_str().unwrap_or_default().to_string();
    let unsupported = || {
        Reply::Done(Err(error(
            &driver,
            "This provider does not support one-click updates.",
        )))
    };
    let Some(registry) = registry else {
        return unsupported();
    };
    // A driver's first instance has the driver's name.
    let instance_id = payload["instanceId"]
        .as_str()
        .map_or(driver.as_str(), str::trim)
        .to_string();
    let capabilities = registry.capabilities(&instance_id, &driver, false).await;
    let (Some(lock_key), Some(target_key)) = (
        capabilities.lock_key().map(String::from),
        maintenance::target_key(&capabilities),
    ) else {
        return unsupported();
    };
    let shown = registry.showing(&driver, &instance_id, &target_key).await;
    let task = tokio::spawn(run(Run {
        registry,
        engine,
        target: payload["targetVersion"]
            .as_str()
            .map(|version| version.trim().to_string()),
        driver: driver.clone(),
        instance_id,
        lock_key,
        target_key,
        shown,
        started_at: String::new(),
        auto: None,
        previous: HashMap::new(),
    }));
    Reply::Done(
        task.await
            .unwrap_or_else(|_| Err(error(&driver, "Update command failed."))),
    )
}

#[cfg(test)]
mod tests {
    use super::should_recheck_candidate;

    #[test]
    fn rechecks_candidate_after_drain_for_auto_updates() {
        assert!(should_recheck_candidate(true, false, true));
        assert!(should_recheck_candidate(true, true, false));
        assert!(!should_recheck_candidate(true, false, false));
        assert!(!should_recheck_candidate(false, true, true));
    }
}
