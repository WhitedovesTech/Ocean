//! What each connected client says it is doing, and the power state of the
//! computer, as Node's `BackgroundPolicy` keeps them. Work nobody asked for
//! runs only while some client is in front and the computer is not saving.

use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use serde_json::Value;

const DEFAULT_TTL_MS: f64 = 45_000.0;
const MAX_TTL_MS: f64 = 120_000.0;
const MAX_LEASES_PER_CONNECTION: usize = 16;

struct Lease {
    in_front: bool,
    low_power: bool,
    updated: Instant,
    expires: Instant,
}

/// Leases by connection and then by the client id it names.
type Leases = HashMap<String, HashMap<String, Lease>>;

static LEASES: LazyLock<Mutex<Leases>> = LazyLock::new(Mutex::default);
/// The desktop app's latest report of the computer's power state.
static HOST: LazyLock<Mutex<Value>> = LazyLock::new(Mutex::default);

pub fn set_host_power(power: Value) {
    *HOST.lock().unwrap_or_else(PoisonError::into_inner) = power;
}

fn leases() -> MutexGuard<'static, Leases> {
    LEASES.lock().unwrap_or_else(PoisonError::into_inner)
}

fn literal(value: &Value, allowed: &[&str]) -> bool {
    value.as_str().is_some_and(|text| allowed.contains(&text))
}

fn scope(value: &Value) -> bool {
    let text = |key: &str| value[key].is_string();
    match value["type"].as_str() {
        Some("server-config" | "diagnostics") => true,
        Some("provider-status") => value.get("instanceId").is_none() || text("instanceId"),
        Some("vcs-status" | "git-refs") => text("cwd"),
        Some("thread") => text("threadId"),
        _ => false,
    }
}

/// `server.reportClientActivity`. `false` for a payload the contract refuses.
pub fn report(connection: &str, payload: &Value) -> bool {
    let client = payload["clientId"].as_str().map(str::trim);
    let flag = |key: &str| payload[key].as_bool();
    let optional =
        |key: &str, allowed: &[&str]| payload.get(key).is_none_or(|value| literal(value, allowed));
    let (Some(client), Some(visible), Some(focused), Some(interacted)) = (
        client.filter(|id| !id.is_empty() && id.encode_utf16().count() <= 128),
        flag("visible"),
        flag("focused"),
        flag("recentlyInteracted"),
    ) else {
        return false;
    };
    let ttl = payload.get("ttlMs");
    if !literal(
        &payload["clientKind"],
        &["web", "desktop-renderer", "mobile", "unknown"],
    ) || !optional("appState", &["active", "inactive", "background", "unknown"])
        || !optional("lowPowerMode", &["true", "false", "unknown"])
        || !payload["scopes"]
            .as_array()
            .is_some_and(|scopes| scopes.iter().all(scope))
        || ttl.is_some_and(|ttl| !ttl.is_number())
        || !payload["observedAt"].is_string()
    {
        return false;
    }
    let ttl = ttl
        .and_then(Value::as_f64)
        .unwrap_or(DEFAULT_TTL_MS)
        .clamp(1_000.0, MAX_TTL_MS);
    let now = Instant::now();
    let mut all = leases();
    let mine = all.entry(connection.to_string()).or_default();
    mine.retain(|_, lease| lease.expires > now);
    if !mine.contains_key(client)
        && mine.len() >= MAX_LEASES_PER_CONNECTION
        && let Some(oldest) = mine
            .iter()
            .min_by_key(|(_, lease)| lease.updated)
            .map(|(id, _)| id.clone())
    {
        mine.remove(&oldest);
    }
    mine.insert(
        client.to_string(),
        Lease {
            in_front: visible && (focused || interacted),
            low_power: payload["lowPowerMode"] == "true",
            updated: now,
            expires: now + Duration::from_millis(ttl as u64),
        },
    );
    true
}

/// The connection closed.
pub fn forget(connection: &str) {
    leases().remove(connection);
}

/// The pause settings Node resolves, from the chosen preset and overrides.
struct Pauses {
    on_client_low_power: bool,
    on_host_locked: bool,
    on_host_low_power: bool,
    on_battery: bool,
}

fn pauses(settings: &Value) -> Pauses {
    let chosen = &settings["backgroundActivity"];
    let untouched = chosen["profile"].as_str().is_none_or(|p| p == "balanced")
        && chosen.get("baseProfile").is_none()
        && chosen["overrides"].as_object().is_none_or(|o| o.is_empty());
    let older = settings["backgroundActivityProfile"].as_str();
    let custom = chosen["profile"] == "custom";
    let profile = match older {
        Some(older) if untouched => Some(older),
        _ if custom => chosen["baseProfile"].as_str(),
        _ => chosen["profile"].as_str(),
    };
    let resolved = |key: &str, preset: bool| {
        custom
            .then(|| chosen["overrides"][key].as_bool())
            .flatten()
            .unwrap_or(preset)
    };
    let saves = profile != Some("performance");
    Pauses {
        on_client_low_power: resolved("pauseWhenClientLowPower", saves),
        on_host_locked: resolved("pauseWhenHostLocked", true),
        on_host_low_power: resolved("pauseWhenHostLowPower", saves),
        on_battery: resolved("pauseWhenOnBattery", profile == Some("battery-saver")),
    }
}

/// Node's `isHostConstrained`; nothing known, or out of date, holds nothing.
fn host_is_constrained(pauses: &Pauses) -> bool {
    let power = HOST.lock().unwrap_or_else(PoisonError::into_inner);
    let on = |key: &str| power[key] == "true";
    power["stale"] == false
        && (power["suspended"] == true
            || (pauses.on_host_locked && on("locked"))
            || matches!(power["thermalState"].as_str(), Some("serious" | "critical"))
            || (pauses.on_host_low_power && on("lowPowerMode"))
            || (pauses.on_battery && on("onBattery")))
}

/// Node's `shouldRunOpportunisticWork`.
pub fn should_run_opportunistic_work(settings: &Value) -> bool {
    let pauses = pauses(settings);
    if host_is_constrained(&pauses) {
        return false;
    }
    let now = Instant::now();
    leases().values().flat_map(HashMap::values).any(|lease| {
        lease.expires > now && lease.in_front && !(pauses.on_client_low_power && lease.low_power)
    })
}
