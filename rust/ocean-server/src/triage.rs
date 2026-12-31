//! `server.prepareTriage`, which Ocean has off (`TriageService.ts`): it never
//! fetches a source repository or prepares a report for one.

use serde_json::{Value, json};

const DISABLED: &str = "Triage is disabled in Ocean because the source repository is private and upstream issue filing is turned off.";

pub(crate) const METHOD: &str = "server.prepareTriage";

/// Whether the payload passes the contract's schema.
pub(crate) fn accepts(payload: &Value) -> bool {
    let Some(client) = payload["client"].as_object() else {
        return false;
    };
    let named = |key: &str| {
        client.get(key).is_none_or(|value| {
            value
                .as_str()
                .is_some_and(|text| !crate::scheduled::json::js_trim(text).is_empty())
        })
    };
    let one_of = |key: &str, allowed: &[&str]| {
        client
            .get(key)
            .is_none_or(|value| value.as_str().is_some_and(|text| allowed.contains(&text)))
    };
    ["label", "os", "deviceModel", "browser", "appVersion"]
        .iter()
        .all(|key| named(key))
        && one_of(
            "deviceType",
            &["desktop", "mobile", "tablet", "bot", "unknown"],
        )
        && one_of("surface", &["web", "desktop", "mobile", "cli"])
        && one_of("webDeployment", &["hosted", "server"])
        && client
            .get("osMajorVersion")
            .is_none_or(|value| value.as_f64().is_some_and(|n| n.fract() == 0.0))
}

pub(crate) fn answer() -> Result<Value, Value> {
    Err(json!({
        "_tag": "ServerPrepareTriageError",
        "cause": { "name": "Error", "message": DISABLED },
    }))
}
