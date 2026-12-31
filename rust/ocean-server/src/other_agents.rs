//! Agents this server does not run: everything but Codex, Claude, OpenCode and
//! Antigravity. A saved instance of one is kept in `settings.json` as written,
//! listed as Node lists a driver it lacks, and its chats stay.

use serde_json::{Map, Value, json};

/// Whether `driver` is one of the agents Ocean's Rust server is for.
pub(crate) fn is_other(driver: &str) -> bool {
    !matches!(driver, "codex" | "claudeAgent" | "opencode" | "antigravity")
}

/// `PROVIDER_DISPLAY_NAMES`.
fn name_of(driver: &str) -> Option<&'static str> {
    Some(match driver {
        "antigravity" => "Antigravity",
        "cursor" => "Grok Build",
        "grok" => "Grok Build (legacy ACP)",
        "fx" => "fx",
        "kiro" => "Kiro",
        "muse" => "Muse Code",
        "acpRegistry" => "ACP Registry",
        "pi" => "Pi",
        _ => return None,
    })
}

/// `buildUnavailableProviderSnapshot`. The web app says of such a row that the
/// agent is not available in this build and its configuration is preserved.
pub(crate) fn row(instance_id: &str, instance: &Value, checked_at: &str) -> Value {
    let driver = instance["driver"].as_str().unwrap_or_default();
    let named = |key: &str| {
        instance[key]
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
    };
    let reason = if driver == "grok" {
        "The legacy Grok Build ACP integration was retired. You can read existing threads and start new work with Grok Build.".to_string()
    } else {
        format!("Driver '{driver}' is not registered in this build.")
    };
    let mut row = json!({
        "instanceId": instance_id,
        "driver": driver,
        "displayName": named("displayName").or_else(|| name_of(driver)).unwrap_or(driver),
        "enabled": false,
        "installed": false,
        "version": null,
        "status": "disabled",
        "auth": {"status": "unknown"},
        "checkedAt": checked_at,
        "message": reason,
        "models": [],
        "slashCommands": [],
        "skills": [],
        "availability": "unavailable",
        "unavailableReason": reason,
    });
    if let Some(color) = named("accentColor") {
        row["accentColor"] = json!(color);
    }
    row
}

/// The instances of other agents a file holds, as written.
pub(crate) fn written(settings: &Map<String, Value>) -> Map<String, Value> {
    settings
        .get("providerInstances")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter(|(_, instance)| instance["driver"].as_str().is_some_and(is_other))
        .map(|(id, instance)| (id.clone(), instance.clone()))
        .collect()
}

/// Puts back, as written, each of `written` that a change left as `loaded` had
/// it, and names them so a save copies them out unchanged.
pub(crate) fn restore(
    settings: &mut Map<String, Value>,
    loaded: &Map<String, Value>,
    written: Map<String, Value>,
) -> Vec<String> {
    let Some(Value::Object(instances)) = settings.get_mut("providerInstances") else {
        return Vec::new();
    };
    let mut kept = Vec::new();
    for (id, written) in written {
        let untouched = instances
            .get(&id)
            .is_some_and(|now| loaded.get(&id) == Some(now));
        if untouched {
            instances.insert(id.clone(), written);
            kept.push(id);
        }
    }
    kept
}
