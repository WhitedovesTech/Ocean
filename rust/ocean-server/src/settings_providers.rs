//! Provider settings saved by older builds, read as Node's
//! `migrateLegacyProviderSettings` and `normalizeProviderInstances` read them.
//! Without it a client never learns that the old `providers` map turned one
//! off: its switch shows on beside a "Disabled" status.

use std::path::Path;

use serde_json::{Map, Value, json};

type Object = Map<String, Value>;

/// Drivers a thread history can switch back on.
const RESTORED: [&str; 2] = ["cursor", "opencode"];
/// Drivers that are off until Settings turn them on.
const OFF_BY_DEFAULT: [&str; 7] = [
    "cursor",
    "fx",
    "kiro",
    "muse",
    "pi",
    "opencode",
    "antigravity",
];

/// Which providers saved threads have run, as (driver, instance).
pub(crate) type History = Vec<(String, String)>;

/// Node's slug rule for a driver kind.
fn is_driver_kind(kind: &str) -> bool {
    kind.len() <= 64
        && kind.starts_with(|c: char| c.is_ascii_alphabetic())
        && kind
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Moves the old `providers` map into `providerInstances`.
fn move_legacy(settings: &mut Object, history: &History) {
    if !settings.get("providers").is_some_and(Value::is_object) {
        return;
    }
    let Some(Value::Object(mut legacy)) = settings.shift_remove("providers") else {
        return;
    };
    let mut instances = match settings.shift_remove("providerInstances") {
        Some(Value::Object(instances)) => instances,
        _ => Object::new(),
    };
    for (id, instance) in &mut instances {
        let used = history.iter().any(|(_, instance)| instance == id);
        if let Value::Object(instance) = instance
            && !instance.contains_key("enabled")
            && instance["driver"]
                .as_str()
                .is_some_and(|driver| RESTORED.contains(&driver))
            && used
        {
            instance.insert("enabled".into(), json!(true));
        }
    }
    for driver in RESTORED {
        legacy.entry(driver).or_insert_with(|| json!({}));
    }
    for (driver, blob) in legacy {
        let Value::Object(mut config) = blob else {
            continue;
        };
        if !is_driver_kind(&driver) {
            continue;
        }
        let explicit = config
            .shift_remove("enabled")
            .and_then(|flag| flag.as_bool());
        if let Some(existing) = instances.get_mut(&driver) {
            // Older builds saved enabled-only instances and kept the rest here.
            if existing.get("config").is_none()
                && existing["driver"] == driver.as_str()
                && !config.is_empty()
            {
                existing["config"] = Value::Object(config);
            }
            continue;
        }
        let enabled = explicit.or_else(|| {
            (RESTORED.contains(&driver.as_str()) && history.iter().any(|(name, _)| name == &driver))
                .then_some(true)
        });
        let default = driver != "grok" && !OFF_BY_DEFAULT.contains(&driver.as_str());
        if config.is_empty() && enabled.is_none_or(|enabled| enabled == default) {
            continue;
        }
        let mut instance = Object::new();
        instance.insert("driver".into(), json!(driver));
        if let Some(enabled) = enabled {
            instance.insert("enabled".into(), json!(enabled));
        }
        instance.insert("config".into(), Value::Object(config));
        instances.insert(driver, Value::Object(instance));
    }
    settings.insert("providerInstances".into(), Value::Object(instances));
}

/// An instance's switch is its own `enabled`, not one inside its config; a
/// `false` in either wins.
pub(crate) fn normalize(settings: &mut Object) {
    let Some(Value::Object(instances)) = settings.get_mut("providerInstances") else {
        return;
    };
    for instance in instances.values_mut() {
        let Some(inside) = instance["config"]["enabled"].as_bool() else {
            continue;
        };
        let outside = instance["enabled"].as_bool();
        let enabled = outside != Some(false) && inside && outside.unwrap_or(true);
        instance["enabled"] = json!(enabled);
        if let Some(Value::Object(config)) = instance.get_mut("config") {
            config.shift_remove("enabled");
        }
    }
}

/// What every load of the file applies.
pub(crate) fn migrate(settings: &mut Object, history: &History) {
    move_legacy(settings, history);
    normalize(settings);
}

/// The providers the database's threads ran; none where it cannot be read.
pub(crate) fn history(database: &Path) -> History {
    let Ok(conn) =
        rusqlite::Connection::open_with_flags(database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
    else {
        return History::new();
    };
    let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
    let mut found = History::new();
    for table in ["projection_thread_sessions", "provider_session_runtime"] {
        let query = format!(
            "SELECT DISTINCT provider_name, COALESCE(provider_instance_id, provider_name)
             FROM {table} WHERE provider_name IN ('cursor', 'opencode')"
        );
        let Ok(mut statement) = conn.prepare(&query) else {
            continue;
        };
        if let Ok(rows) = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?))) {
            found.extend(rows.filter_map(Result::ok));
        }
    }
    found
}
