//! Antigravity version, auth, session mode, and model helpers matching
//! `apps/server/src/provider/acp/AntigravityConfig.ts` and `AntigravityAcpSupport.ts`.

use serde_json::{Map, Value, json};

use crate::acp::session_config::{AcpSessionModeState, flatten_select_choices};

/// The picker's "let Antigravity choose" model.
pub const ANTIGRAVITY_DEFAULT_MODEL: &str = "antigravity-default";
pub const OPEN_MODEL_ACCESS_RELEASE: [u32; 3] = [1, 5, 1];
pub const PROMPT_STEERING_RELEASE: [u32; 3] = [1, 5, 0];
pub const EAGER_MCP_SERVERS_RELEASE: [u32; 3] = [1, 5, 26];
pub const SKILLS_CONFIG_HOME_RELEASE: [u32; 3] = [1, 5, 30];

pub fn parse_antigravity_version(version: Option<&str>) -> Option<[u32; 3]> {
    let raw = version?.trim();
    let stripped = raw
        .strip_prefix("agy_acp_server_")
        .or_else(|| raw.strip_prefix('v'))
        .unwrap_or(raw);
    let mut parts = stripped.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next()?.parse::<u32>().ok()?;
    let patch_part = parts.next()?;
    let patch_digits: String = patch_part
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if patch_digits.is_empty() {
        return None;
    }
    let patch = patch_digits.parse::<u32>().ok()?;
    Some([major, minor, patch])
}

pub fn compare_antigravity_versions(left: [u32; 3], right: [u32; 3]) -> std::cmp::Ordering {
    left.cmp(&right)
}

pub fn antigravity_serves_ocean(version: &str) -> bool {
    parse_antigravity_version(Some(version))
        .is_none_or(|parsed| parsed >= OPEN_MODEL_ACCESS_RELEASE)
}

pub fn antigravity_steers_with_prompt(initialize_result: &Value) -> bool {
    let ver = initialize_result
        .get("agentInfo")
        .and_then(|i| i.get("version"))
        .and_then(Value::as_str);
    parse_antigravity_version(ver).is_some_and(|parsed| parsed >= PROMPT_STEERING_RELEASE)
}

pub fn antigravity_appends_system_prompt(initialize_result: &Value) -> bool {
    initialize_result
        .get("agentCapabilities")
        .and_then(|c| c.get("_meta"))
        .and_then(|m| m.get("antigravity"))
        .and_then(|a| a.get("systemPrompt"))
        .and_then(|s| s.get("append"))
        .and_then(Value::as_bool)
        == Some(true)
}

pub fn antigravity_session_meta(
    initialize_result: &Value,
    system_prompt_append: Option<&str>,
    eager_mcp_servers: &[String],
) -> Option<Value> {
    let ver = parse_antigravity_version(
        initialize_result
            .get("agentInfo")
            .and_then(|i| i.get("version"))
            .and_then(Value::as_str),
    );
    let mut ag = Map::new();
    if let Some(append) = system_prompt_append
        && antigravity_appends_system_prompt(initialize_result)
    {
        ag.insert("systemPrompt".into(), json!({ "append": append }));
    }
    if !eager_mcp_servers.is_empty() && ver.is_some_and(|v| v >= EAGER_MCP_SERVERS_RELEASE) {
        ag.insert("eagerMcpServers".into(), json!(eager_mcp_servers));
    }
    (!ag.is_empty()).then(|| json!({ "antigravity": Value::Object(ag) }))
}

/// agy 1.5.29 dropped `oauth-business`; fall back to `oauth-personal` when absent.
pub fn antigravity_auth_method_id(auth_method: &str, initialize_result: &Value) -> String {
    if auth_method == "oauth-business"
        && let Some(methods) = initialize_result
            .get("authMethods")
            .and_then(Value::as_array)
        && !methods
            .iter()
            .any(|m| m.get("id").and_then(Value::as_str) == Some(auth_method))
    {
        return "oauth-personal".into();
    }
    auth_method.to_string()
}

pub fn antigravity_session_mode(mode_id: &str, mode_state: Option<&AcpSessionModeState>) -> String {
    if mode_id == "auto" {
        return if mode_state.is_some_and(|s| s.available_modes.iter().any(|m| m.id == "auto")) {
            "auto".into()
        } else {
            "default".into()
        };
    }
    if mode_id == "yolo" || mode_id == "auto_edit" {
        "default".into()
    } else {
        mode_id.to_string()
    }
}

pub fn antigravity_model_options(config_options: &[Value]) -> Vec<Value> {
    let Some(model) = config_options
        .iter()
        .find(|opt| opt.get("id").and_then(Value::as_str) == Some("model"))
    else {
        return Vec::new();
    };
    if model.get("type").and_then(Value::as_str) != Some("select") {
        return Vec::new();
    }
    let Some(options) = model.get("options").and_then(Value::as_array) else {
        return Vec::new();
    };
    flatten_select_choices(options)
        .into_iter()
        .cloned()
        .collect()
}

pub fn antigravity_thinking_config(config_options: &[Value]) -> Option<&Value> {
    config_options.iter().find(|opt| {
        opt.get("category").and_then(Value::as_str) == Some("thought_level")
            && opt.get("type").and_then(Value::as_str) == Some("select")
    })
}

pub fn legacy_antigravity_family<'a>(listed: &'a [String], model: &str) -> Option<&'a str> {
    listed
        .iter()
        .filter(|family| model.starts_with(&format!("{family}-")))
        .max_by_key(|family| family.len())
        .map(String::as_str)
}

/// The model a picker value stands for, and what the session then counts as
/// running, as `applyAntigravityAcpModelSelection`: nothing to send when the
/// default alias names no listed model.
pub fn antigravity_model_write(
    config_options: &[Value],
    picked: &str,
    default: Option<&str>,
) -> Option<(String, String)> {
    let listed: Vec<String> = antigravity_model_options(config_options)
        .iter()
        .filter_map(|option| option["value"].as_str().map(String::from))
        .collect();
    let resolved = if !picked.is_empty() && picked != ANTIGRAVITY_DEFAULT_MODEL {
        picked.to_string()
    } else {
        let default = default?;
        if listed.iter().any(|value| value == default) {
            default.to_string()
        } else {
            // A 1.3 id also sets a thinking level; the alias selects the family shown.
            legacy_antigravity_family(&listed, default)?.to_string()
        }
    };
    // A live session keeps the list it opened with, so agy decides on models added since.
    let applied = if listed.contains(&resolved) {
        resolved.clone()
    } else {
        legacy_antigravity_family(&listed, &resolved)
            .unwrap_or(&resolved)
            .to_string()
    };
    Some((resolved, applied))
}

/// The thinking level to send with a selection, as `applyAntigravityThinkingLevel`:
/// `agy` keeps the session's level when only the model is set, so the model's
/// listed default is sent when none is picked. `(option id, level)`.
pub fn antigravity_thinking_write(
    config_options: &[Value],
    selection: &Value,
    applied: Option<&str>,
    listed_level: impl Fn(&str, &str) -> Option<String>,
) -> Option<(String, String)> {
    let thinking = antigravity_thinking_config(config_options)?;
    let id = thinking["id"].as_str()?;
    let picked = selection["model"].as_str().unwrap_or_default();
    let slug = if picked == ANTIGRAVITY_DEFAULT_MODEL {
        applied
    } else {
        Some(picked)
    };
    let offered = crate::acp::session_config::select_values(thinking);
    let saved = selection["options"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|option| option["id"] == id)
        .and_then(|option| option["value"].as_str().map(String::from));
    let level = [saved, slug.and_then(|slug| listed_level(slug, id))]
        .into_iter()
        .flatten()
        .find(|level| offered.contains(level))?;
    (thinking["currentValue"] != level.as_str()).then(|| (id.to_string(), level))
}

pub fn antigravity_expands_skills_config_home(version: Option<&str>) -> bool {
    parse_antigravity_version(version).is_some_and(|parsed| parsed >= SKILLS_CONFIG_HOME_RELEASE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_versions_and_gates_capabilities() {
        assert_eq!(parse_antigravity_version(Some("v1.5.26")), Some([1, 5, 26]));
        assert_eq!(
            parse_antigravity_version(Some("agy_acp_server_1.5.1-rc1")),
            Some([1, 5, 1])
        );
        assert!(antigravity_serves_ocean("1.5.1"));
        assert!(!antigravity_serves_ocean("1.4.9"));
        assert!(antigravity_serves_ocean("unknown"));
    }

    #[test]
    fn falls_back_oauth_business_when_not_advertised() {
        let init = json!({ "authMethods": [{ "id": "oauth-personal" }] });
        assert_eq!(
            antigravity_auth_method_id("oauth-business", &init),
            "oauth-personal"
        );
        let with_biz =
            json!({ "authMethods": [{ "id": "oauth-business" }, { "id": "oauth-personal" }] });
        assert_eq!(
            antigravity_auth_method_id("oauth-business", &with_biz),
            "oauth-business"
        );
    }

    #[test]
    fn maps_session_modes_and_meta() {
        let init = json!({
            "agentInfo": { "version": "1.5.26" },
            "agentCapabilities": { "_meta": { "antigravity": { "systemPrompt": { "append": true } } } }
        });
        let meta = antigravity_session_meta(&init, Some("hi"), &["ocean".into()]);
        assert_eq!(
            meta,
            Some(json!({
                "antigravity": {
                    "systemPrompt": { "append": "hi" },
                    "eagerMcpServers": ["ocean"]
                }
            }))
        );
        assert_eq!(antigravity_session_mode("yolo", None), "default");
        assert_eq!(antigravity_session_mode("auto", None), "default");
    }
}
