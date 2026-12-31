//! What the registry knows about updating each instance, and the version
//! advisory on its row.

use std::{
    sync::{Arc, LazyLock, atomic::Ordering},
    time::{Duration, Instant},
};

use ocean_providers::live::{
    Environment, ProviderKind,
    maintenance::{self, Capabilities, Lookup, UpdateAction},
};
use serde_json::{Map, Value, json};

use super::{ProviderRegistry, on, text};
use crate::{server_config::SERVER_VERSION, time};

const FOUND_TTL: Duration = Duration::from_secs(60 * 60);
/// A stalled lookup does not keep a refresh waiting longer.
const ENRICHMENT_TIMEOUT: Duration = Duration::from_secs(25);

/// The vendors' release channels and the npm registry.
pub(super) fn release_get(url: &str) -> Result<(u16, Vec<u8>), ()> {
    static HTTPS: LazyLock<ureq::Agent> = LazyLock::new(|| crate::github_client::agent(true));
    static LOOPBACK: LazyLock<ureq::Agent> = LazyLock::new(|| crate::github_client::agent(false));
    let asked = release_endpoint(url);
    let agent = if asked == url { &HTTPS } else { &LOOPBACK };
    // Node's fetch follows the channels' redirects.
    let request = agent.get(&asked).config().max_redirects(5).build();
    let url = asked;
    let mut request = request;
    if url.contains("/registry.npmjs.org/") {
        request = request.header("accept", "application/json");
    }
    let mut answer = request.call().map_err(drop)?;
    let status = answer.status().as_u16();
    let body = answer.body_mut().with_config().limit(1 << 20).read_to_vec();
    Ok((status, body.map_err(drop)?))
}

/// Debug builds only: every release address moves under a loopback server, so
/// comparisons never reach a vendor.
fn release_endpoint(url: &str) -> String {
    #[cfg(debug_assertions)]
    if let Ok(base) = std::env::var("OCEAN_DEV_RELEASE_ENDPOINT")
        && base.starts_with("http://127.0.0.1:")
        && let Some((_, rest)) = url.split_once("://")
    {
        return format!("{}/{rest}", base.trim_end_matches('/'));
    }
    url.to_string()
}

fn current_version(row: &Map<String, Value>) -> Option<&str> {
    row.get("installedVersion")
        .or_else(|| row.get("version"))
        .and_then(Value::as_str)
        .filter(|version| !version.is_empty())
}

impl ProviderRegistry {
    pub(crate) fn changed(&self) {
        let _ = self.changes.send(());
    }

    /// Each instance of a driver, and whether it is turned on.
    pub(crate) fn instances(&self, driver: &str) -> Vec<(String, bool)> {
        let mut found: Vec<(String, bool)> = self
            .lock()
            .iter()
            .filter(|(_, entry)| entry.config.kind.driver() == driver)
            .map(|(id, entry)| (id.clone(), entry.enabled))
            .collect();
        found.sort();
        found
    }

    pub(crate) fn row_text(&self, instance_id: &str, field: &str) -> Option<String> {
        self.lock()
            .get(instance_id)?
            .snapshot
            .get(field)?
            .as_str()
            .map(String::from)
    }

    /// Whether a configured OpenCode server still runs another version than the
    /// installed CLI.
    pub(crate) fn needs_restart(&self, instance_id: &str) -> bool {
        let entries = self.lock();
        let Some(row) = entries.get(instance_id).map(|entry| &entry.snapshot) else {
            return false;
        };
        let installed = row.get("installedVersion").and_then(Value::as_str);
        let running = row.get("version").and_then(Value::as_str);
        text(row, "driver") == "opencode" && installed.zip(running).is_some_and(|(a, b)| a != b)
    }

    pub(crate) fn update_environment(&self, update: &UpdateAction) -> Environment {
        let host: Environment = std::env::vars().collect();
        maintenance::update_environment(&host, update)
    }

    /// Who owns the instance's program. Found again after an hour, a settings
    /// change, or when `fresh`.
    pub(crate) async fn capabilities(
        &self,
        instance_id: &str,
        driver: &str,
        fresh: bool,
    ) -> Capabilities {
        let unknown = Capabilities::manual("unknown", None);
        let found = self.lock().get(instance_id).and_then(|entry| {
            (entry.config.kind.driver() == driver).then(|| {
                let version = current_version(&entry.snapshot);
                let v2 = version.map(|version| {
                    let major = version.trim_start_matches('v').split('.').next();
                    major.and_then(|major| major.parse::<u64>().ok()) >= Some(2)
                });
                (
                    entry.config.clone(),
                    entry.enabled,
                    format!("{}{v2:?}", entry.fingerprint),
                    v2,
                )
            })
        });
        let Some((config, enabled, key, v2)) = found else {
            return unknown;
        };
        // A turned-off instance starts no probes of these two.
        let v2 = v2.filter(|_| enabled);
        if !enabled && config.kind == ProviderKind::Antigravity {
            return unknown;
        }
        if !fresh
            && let Some((made, at, capabilities)) = self
                .updates
                .found
                .lock()
                .ok()
                .and_then(|found| found.get(instance_id).cloned())
            && made == key
            && at.elapsed() < FOUND_TTL
        {
            return capabilities;
        }
        let npm_cache = self.cache_dir.join("npm");
        let capabilities = maintenance::instance_capabilities(maintenance::Instance {
            config: &config,
            state_dir: &self.state_dir,
            ocean_version: SERVER_VERSION,
            opencode_v2: v2,
            npm_cache: &npm_cache,
        })
        .await;
        if let Ok(mut found) = self.updates.found.lock() {
            found.insert(
                instance_id.to_string(),
                (key, Instant::now(), capabilities.clone()),
            );
        }
        capabilities
    }

    /// The enabled instances one update of `target_key` serves, with the asked
    /// one first.
    pub(crate) async fn showing(
        &self,
        driver: &str,
        instance_id: &str,
        target_key: &str,
    ) -> Vec<String> {
        let mut shown = vec![instance_id.to_string()];
        for (id, enabled) in self.instances(driver) {
            if id == instance_id || !enabled {
                continue;
            }
            let other = self.capabilities(&id, driver, false).await;
            if maintenance::target_key(&other).as_deref() == Some(target_key) {
                shown.push(id);
            }
        }
        shown
    }

    /// The instance's row with the advisory for these update rules.
    pub(crate) async fn enriched(
        &self,
        instance_id: &str,
        capabilities: &Capabilities,
        fall_back_to_stale: bool,
    ) -> Option<Value> {
        let row = self
            .lock()
            .get(instance_id)
            .map(|entry| entry.snapshot.clone())?;
        let mut enriched = row.clone();
        if let Some(advisory) = self.advisory(&row, capabilities, fall_back_to_stale).await {
            enriched.insert("versionAdvisory".into(), advisory);
        }
        Some(Value::Object(enriched))
    }

    /// `None` leaves the advisory the check came with.
    async fn advisory(
        &self,
        row: &Map<String, Value>,
        capabilities: &Capabilities,
        fall_back_to_stale: bool,
    ) -> Option<Value> {
        let checks = self.update_checks.load(Ordering::Relaxed);
        let current = current_version(row);
        let antigravity = text(row, "driver") == "antigravity";
        let resolves = checks && on(row, "enabled") && on(row, "installed") && current.is_some();
        // Antigravity's row only changes for a standalone install whose channel
        // answered.
        if antigravity && (!resolves || capabilities.lookup != Some(Lookup::AntigravityManifest)) {
            return None;
        }
        let latest = if resolves {
            maintenance::latest_version(&self.updates.versions, capabilities, fall_back_to_stale)
                .await
        } else {
            None
        };
        if antigravity && latest.is_none() {
            return None;
        }
        let checked_at = if resolves && !antigravity {
            json!(time::now_iso_utc())
        } else {
            row.get("checkedAt").cloned().unwrap_or_default()
        };
        Some(maintenance::advisory(
            capabilities,
            current,
            latest.as_deref(),
            &checked_at,
        ))
    }

    /// Looks the newest version up and puts the advisory on the row.
    async fn enrich(self: Arc<Self>, instance_id: String) {
        let Some((driver, fingerprint)) = self
            .lock()
            .get(&instance_id)
            .filter(|entry| entry.enabled)
            .map(|entry| (entry.config.kind.driver(), entry.fingerprint.clone()))
        else {
            return;
        };
        let capabilities = self.capabilities(&instance_id, driver, false).await;
        let Some(row) = self
            .lock()
            .get(&instance_id)
            .map(|entry| entry.snapshot.clone())
        else {
            return;
        };
        let Some(advisory) = self.advisory(&row, &capabilities, true).await else {
            return;
        };
        if advisory["status"] == "current" {
            self.updates.resolved_by_current(&instance_id);
        }
        let snapshot = {
            let mut entries = self.lock();
            let Some(entry) = entries
                .get_mut(&instance_id)
                .filter(|entry| entry.fingerprint == fingerprint)
            else {
                return;
            };
            entry.snapshot.insert("versionAdvisory".into(), advisory);
            super::classify(&mut entry.snapshot);
            entry.snapshot.clone()
        };
        self.remember(&instance_id, &snapshot);
        self.changed();
    }

    /// A check waits for its advisory, but not past the timeout.
    pub(super) async fn enrich_after_check(self: &Arc<Self>, instance_id: &str) {
        let task = tokio::spawn(Arc::clone(self).enrich(instance_id.to_string()));
        let _ = tokio::time::timeout(ENRICHMENT_TIMEOUT, task).await;
    }

    /// Checks every instance the replaced program serves. `false` when the
    /// updated instance is gone.
    pub(crate) async fn refresh_after_update(
        self: &Arc<Self>,
        driver: &str,
        selected: &str,
    ) -> bool {
        let ids: Vec<String> = self
            .instances(driver)
            .into_iter()
            .filter(|(id, enabled)| *enabled || id == selected)
            .map(|(id, _)| id)
            .collect();
        let found = ids.iter().any(|id| id == selected);
        self.refresh(Some(ids)).await;
        found
    }
}
