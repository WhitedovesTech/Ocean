//! Automatic provider updates (`ProviderAutoUpdate.ts`): installs newer
//! vendor releases through the original installers once they have remained the
//! latest compatible version for 24 hours and no agent is working.

use std::{
    collections::HashSet,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use ocean_providers::live::maintenance;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use crate::{chat::Chat, provider_registry::ProviderRegistry, state::AppState};

use super::{AutoPolicy, machine, run_auto};

const DAY_MS: i64 = 86_400_000;
const INITIAL_DELAY: Duration = Duration::from_secs(5 * 60);
const SWEEP_INTERVAL: Duration = Duration::from_secs(30 * 60);
const WORK_POLL_INTERVAL: Duration = Duration::from_secs(2);
const LEASE_RETRY_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, PartialEq, Eq)]
struct StoredRelease {
    version: String,
    install_at: i64,
    attempts: i64,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as i64)
}

fn strip_v(version: &str) -> &str {
    version.strip_prefix('v').unwrap_or(version)
}

/// Pure rule matching Node's `ProviderAutoUpdate.sweep`, used by both the
/// background sweeper and `scripts/rust-compare/compare-provider-auto-update.ts`.
pub fn evaluate_release(case: &Value) -> Value {
    let flag = |key: &str| case[key].as_bool().unwrap_or(false);
    let eligible = flag("autoUpdateProviders")
        && flag("enableProviderUpdateChecks")
        && !flag("hasProviderWork")
        && !flag("machineBusy");
    if !eligible {
        return json!({ "action": "stop" });
    }
    let latest = case["latestVersion"].as_str().filter(|s| !s.is_empty());
    if !flag("enabled")
        || case["versionStatus"].as_str() != Some("behind_latest")
        || !flag("canUpdate")
        || latest.is_none()
    {
        return json!({ "action": "skip" });
    }
    let latest = latest.unwrap_or_default();
    if matches!(
        case["compatibility"].as_str(),
        Some("broken" | "unsupported")
    ) {
        return json!({ "action": "delete" });
    }
    if flag("skippedInstallation") {
        return json!({ "action": "skip" });
    }
    let now_ms = case["nowMs"].as_i64().unwrap_or(0);
    let stored = case["stored"].as_object();
    let stored_version = stored.and_then(|s| s["version"].as_str());
    if stored_version != Some(latest) {
        return json!({
            "action": "record_and_wait",
            "version": latest,
            "installAt": now_ms + DAY_MS,
            "attempts": 0,
        });
    }
    let install_at = stored.and_then(|s| s["installAt"].as_i64()).unwrap_or(0);
    let attempts = stored.and_then(|s| s["attempts"].as_i64()).unwrap_or(0);
    if now_ms < install_at || attempts >= 2 {
        return json!({ "action": "wait" });
    }
    let version_matches = match case["candidateVersion"].as_str() {
        None => true,
        Some(candidate) => strip_v(candidate) == strip_v(latest),
    };
    json!({
        "action": "install",
        "canStart": version_matches && eligible,
    })
}

fn load_release(conn: &Connection, installation: &str) -> rusqlite::Result<Option<StoredRelease>> {
    conn.query_row(
        "SELECT version, install_at, attempts FROM provider_auto_update_releases WHERE installation = ?1",
        [installation],
        |row| {
            Ok(StoredRelease {
                version: row.get(0)?,
                install_at: row.get(1)?,
                attempts: row.get(2)?,
            })
        },
    )
    .optional()
}

fn delete_release(conn: &Connection, installation: &str) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM provider_auto_update_releases WHERE installation = ?1",
        [installation],
    )?;
    Ok(())
}

fn record_release(
    conn: &Connection,
    installation: &str,
    version: &str,
    install_at: i64,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO provider_auto_update_releases (installation, version, install_at, attempts) VALUES (?1, ?2, ?3, 0)",
        params![installation, version, install_at],
    )?;
    Ok(())
}

fn bump_attempt(conn: &Connection, installation: &str, install_at: i64) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE provider_auto_update_releases SET attempts = attempts + 1, install_at = ?1 WHERE installation = ?2",
        params![install_at, installation],
    )?;
    Ok(())
}

fn is_eligible_with(state: &AppState, chat: &Chat, machine_busy: &impl Fn() -> bool) -> bool {
    let settings = state.settings.snapshot().settings;
    settings["autoUpdateProviders"] == true
        && settings["enableProviderUpdateChecks"] != false
        && !chat.engine.has_provider_work()
        && !machine_busy()
}

/// Runs one automatic provider update pass using original vendor installers
/// only (via `provider_update::run_auto`).
pub(crate) async fn sweep(state: &Arc<AppState>, chat: &Chat, registry: &Arc<ProviderRegistry>) {
    if !is_eligible_with(state, chat, &machine::machine_has_work) {
        return;
    }
    let ids = registry.instance_ids();
    registry.refresh(Some(ids.clone())).await;
    let now = now_ms();
    let mut skipped_installations = HashSet::new();

    for instance_id in ids {
        let Some(next) = registry
            .list()
            .into_iter()
            .find(|p| p["instanceId"].as_str() == Some(instance_id.as_str()))
        else {
            continue;
        };
        let Some(driver) = next["driver"].as_str().map(String::from) else {
            continue;
        };
        let enabled = next["enabled"].as_bool().unwrap_or(false);
        let version_status = next["versionAdvisory"]["status"].as_str();
        let can_update = next["versionAdvisory"]["canUpdate"]
            .as_bool()
            .unwrap_or(false);
        let latest = next["versionAdvisory"]["latestVersion"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(String::from);
        let compatibility = next["compatibilityAdvisory"]["latestVersionStatus"].as_str();
        if !enabled || version_status != Some("behind_latest") || !can_update {
            continue;
        }
        let Some(latest) = latest else {
            continue;
        };
        let capabilities = registry.capabilities(&instance_id, &driver, false).await;
        let installation =
            maintenance::target_key(&capabilities).unwrap_or_else(|| instance_id.clone());
        if matches!(compatibility, Some("broken" | "unsupported")) {
            let writer = chat.writer.clone();
            let key = installation.clone();
            let _ = tokio::task::spawn_blocking(move || {
                writer.run(move |conn| delete_release(conn, &key))
            })
            .await;
            continue;
        }
        if skipped_installations.contains(&installation) {
            continue;
        }
        let writer = chat.writer.clone();
        let key = installation.clone();
        let Ok(Ok(Ok(stored))) =
            tokio::task::spawn_blocking(move || writer.run(move |conn| load_release(conn, &key)))
                .await
        else {
            continue;
        };
        let stored_value = stored.as_ref().map(|r| {
            json!({
                "version": r.version,
                "installAt": r.install_at,
                "attempts": r.attempts,
            })
        });
        let decision = evaluate_release(&json!({
            "autoUpdateProviders": true,
            "enableProviderUpdateChecks": true,
            "hasProviderWork": false,
            "machineBusy": false,
            "enabled": enabled,
            "versionStatus": version_status,
            "canUpdate": can_update,
            "latestVersion": latest,
            "compatibility": compatibility,
            "stored": stored_value,
            "skippedInstallation": false,
            "nowMs": now,
            "candidateVersion": latest,
        }));
        match decision["action"].as_str() {
            Some("record_and_wait") => {
                let install_at = decision["installAt"].as_i64().unwrap_or(now + DAY_MS);
                let writer = chat.writer.clone();
                let key = installation.clone();
                let version = latest.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    writer.run(move |conn| record_release(conn, &key, &version, install_at))
                })
                .await;
                continue;
            }
            Some("install") => {}
            _ => continue,
        }
        if !is_eligible_with(state, chat, &machine::machine_has_work) {
            return;
        }
        let finished_at = next["updateState"]["finishedAt"].as_str().map(String::from);
        let state_check = Arc::clone(state);
        let chat_check = chat.clone();
        let expected_latest = latest.clone();
        let policy = AutoPolicy {
            drop_if_busy: true,
            can_start: Arc::new(move |version| {
                let matches =
                    version.is_none_or(|candidate| strip_v(candidate) == strip_v(&expected_latest));
                matches && is_eligible_with(&state_check, &chat_check, &machine::machine_has_work)
            }),
        };
        run_auto(
            Arc::clone(registry),
            Arc::clone(&chat.engine),
            driver,
            instance_id.clone(),
            capabilities,
            policy,
        )
        .await;
        let after_finished_at = registry
            .list()
            .into_iter()
            .find(|p| p["instanceId"].as_str() == Some(instance_id.as_str()))
            .and_then(|p| p["updateState"]["finishedAt"].as_str().map(String::from));
        if after_finished_at != finished_at {
            let writer = chat.writer.clone();
            let key = installation;
            let next_install_at = now + DAY_MS;
            let _ = tokio::task::spawn_blocking(move || {
                writer.run(move |conn| bump_attempt(conn, &key, next_install_at))
            })
            .await;
        } else {
            skipped_installations.insert(installation);
        }
    }
}

/// Starts the cross-server work-lease publisher and the automatic provider
/// update timer (5 min initial delay, 30 min interval).
pub fn start(state: &Arc<AppState>) {
    let (Some(chat), Some(registry)) = (state.chat.clone(), state.providers.clone()) else {
        return;
    };
    let lease_engine = Arc::clone(&chat.engine);
    let work_notify = lease_engine.work_notify();
    tokio::spawn(async move {
        let mut held: Option<machine::Held> = None;
        loop {
            if lease_engine.has_provider_work() {
                if held.is_none() {
                    match machine::work_lease() {
                        Some(lease) => held = Some(lease),
                        None => {
                            eprintln!("warning: could not hold provider work lease");
                            tokio::time::sleep(LEASE_RETRY_INTERVAL).await;
                            continue;
                        }
                    }
                }
            } else {
                held = None;
            }
            tokio::select! {
                () = work_notify.notified() => {}
                () = tokio::time::sleep(WORK_POLL_INTERVAL) => {}
            }
        }
    });

    let server = Arc::downgrade(state);
    tokio::spawn(async move {
        tokio::time::sleep(INITIAL_DELAY).await;
        loop {
            let Some(state) = server.upgrade() else {
                return;
            };
            sweep(&state, &chat, &registry).await;
            drop(state);
            tokio::time::sleep(SWEEP_INTERVAL).await;
        }
    });
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    fn test_conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE provider_auto_update_releases (
                installation TEXT PRIMARY KEY,
                version TEXT NOT NULL,
                install_at INTEGER NOT NULL,
                attempts INTEGER NOT NULL
            );",
        )
        .unwrap();
        conn
    }

    #[test]
    fn release_table_tracks_soak_retry_and_delete() {
        let conn = test_conn();
        assert_eq!(load_release(&conn, "codex:/bin/codex").unwrap(), None);

        record_release(&conn, "codex:/bin/codex", "2.0.0", 1_000 + DAY_MS).unwrap();
        assert_eq!(
            load_release(&conn, "codex:/bin/codex").unwrap(),
            Some(StoredRelease {
                version: "2.0.0".into(),
                install_at: 1_000 + DAY_MS,
                attempts: 0,
            })
        );

        bump_attempt(&conn, "codex:/bin/codex", 2_000 + DAY_MS).unwrap();
        assert_eq!(
            load_release(&conn, "codex:/bin/codex").unwrap(),
            Some(StoredRelease {
                version: "2.0.0".into(),
                install_at: 2_000 + DAY_MS,
                attempts: 1,
            })
        );

        record_release(&conn, "codex:/bin/codex", "2.1.0", 3_000 + DAY_MS).unwrap();
        assert_eq!(
            load_release(&conn, "codex:/bin/codex").unwrap(),
            Some(StoredRelease {
                version: "2.1.0".into(),
                install_at: 3_000 + DAY_MS,
                attempts: 0,
            })
        );

        delete_release(&conn, "codex:/bin/codex").unwrap();
        assert_eq!(load_release(&conn, "codex:/bin/codex").unwrap(), None);
    }
}
