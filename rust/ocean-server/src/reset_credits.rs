//! `provider.consumeResetCredit`: serialize Codex redemptions per auth folder
//! and reuse one idempotency key until the app-server returns an outcome.

use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex, PoisonError},
    time::Duration,
};

use ocean_providers::live::{ProviderKind, status};
use serde_json::{Value, json};

use crate::{auth, provider_registry::ProviderRegistry};

const OPERATION: &str = "consume-reset-credit";

struct AccountState {
    lock: tokio::sync::Mutex<()>,
    pending_key: Mutex<Option<String>>,
}

static ACCOUNTS: LazyLock<Mutex<HashMap<String, Arc<AccountState>>>> =
    LazyLock::new(Default::default);

fn account_state(key: &str) -> Arc<AccountState> {
    let mut map = ACCOUNTS.lock().unwrap_or_else(PoisonError::into_inner);
    Arc::clone(map.entry(key.to_string()).or_insert_with(|| {
        Arc::new(AccountState {
            lock: tokio::sync::Mutex::new(()),
            pending_key: Mutex::new(None),
        })
    }))
}

fn setup_error(instance_id: &str, detail: &str) -> Value {
    json!({
        "_tag": "ProviderSetupError",
        "instanceId": instance_id,
        "operation": OPERATION,
        "detail": detail,
    })
}

fn confirmed(outcome: &str, before: Option<&str>, limits: Option<&Value>) -> bool {
    if outcome != "reset" {
        return true;
    }
    let Some(limits) = limits.filter(|value| !value.is_null()) else {
        return false;
    };
    let checked_at = limits["checkedAt"].as_str();
    let probe_failed = limits["unavailable"]["reason"].as_str() == Some("probeFailed");
    checked_at.is_some() && checked_at != before && !probe_failed
}

pub(crate) async fn consume(
    registry: Option<&Arc<ProviderRegistry>>,
    instance_id: &str,
) -> Result<Value, Value> {
    let Some(registry) = registry else {
        return Err(setup_error(instance_id, "Provider instance not found."));
    };
    let Some((config, enabled, before_limits)) = registry.reset_credit_target(instance_id) else {
        return Err(setup_error(instance_id, "Provider instance not found."));
    };
    if !enabled {
        return Err(setup_error(instance_id, "This provider is disabled."));
    }
    if config.kind != ProviderKind::Codex {
        return Err(setup_error(
            instance_id,
            "This provider does not bank reset credits.",
        ));
    }
    let home = status::codex_home(&config);
    let account_key = home.effective.unwrap_or(home.shared);
    let account = account_state(&account_key);
    let _guard = account.lock.lock().await;
    let idempotency_key = {
        let mut pending = account
            .pending_key
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match pending.as_deref() {
            Some(existing) => existing.to_string(),
            None => {
                let key = auth::random_uuid_v4().map_err(|_| {
                    setup_error(instance_id, "Codex could not redeem the reset credit.")
                })?;
                *pending = Some(key.clone());
                key
            }
        }
    };
    let outcome = status::consume_reset_credit(&config, &idempotency_key)
        .await
        .ok_or_else(|| setup_error(instance_id, "Codex could not redeem the reset credit."))?;
    *account
        .pending_key
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = None;

    let before_checked_at = before_limits
        .as_ref()
        .and_then(|limits| limits["checkedAt"].as_str());
    let mut ok = false;
    for attempt in 0..4 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_secs(1 << (attempt - 1))).await;
        }
        registry.refresh(Some(vec![instance_id.to_string()])).await;
        let current = registry.usage_limits(instance_id);
        if confirmed(&outcome, before_checked_at, current.as_ref()) {
            ok = true;
            break;
        }
    }
    if !ok {
        return Err(setup_error(
            instance_id,
            "The reset was applied, but Codex could not confirm the new limits. Refresh to check.",
        ));
    }
    Ok(json!({ "outcome": outcome }))
}
