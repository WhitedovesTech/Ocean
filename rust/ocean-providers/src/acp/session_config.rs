//! Session mode and configuration option mapping matching
//! `packages/provider-acp/src/server/sessionConfig.ts`.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const ACP_SESSION_MODE_OPTION_ID: &str = "_ocean/session-mode";
/// Encodes a valid empty ACP choice as a non-empty Ocean ID; map back before applying.
pub const ACP_EMPTY_OPTION_VALUE: &str = "_ocean/empty";

const MAX_OPTION_DESCRIPTORS: usize = 16;
const MAX_OPTION_CHOICES: usize = 64;
const MAX_TEXT_LENGTH: usize = 256;
const MAX_DESCRIPTION_LENGTH: usize = 1_024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpSessionMode {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpSessionModeState {
    pub current_mode_id: String,
    pub available_modes: Vec<AcpSessionMode>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpModelOption {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_current: Option<bool>,
}

/// Longer than `MAX_TEXT_LENGTH`, so no advertised value is ever offered under this ID.
pub fn literal_empty_option_value() -> String {
    let mut s = format!("{ACP_EMPTY_OPTION_VALUE}/");
    while s.len() < 257 {
        s.push('_');
    }
    s
}

/// The values a select option offers, its groups opened.
pub(crate) fn select_values(option: &Value) -> Vec<String> {
    option["options"]
        .as_array()
        .map(|options| flatten_select_choices(options))
        .unwrap_or_default()
        .into_iter()
        .filter_map(|choice| choice["value"].as_str().map(String::from))
        .collect()
}

fn bounded_text(value: Option<&str>, maximum: usize) -> String {
    value
        .unwrap_or("")
        .trim()
        .chars()
        .take(maximum)
        .collect::<String>()
}

fn bounded_opaque_value(value: &str, maximum: usize) -> Option<String> {
    if !value.is_empty() && value == value.trim() && value.chars().count() <= maximum {
        Some(value.to_string())
    } else {
        None
    }
}

/// The Ocean choice ID for an ACP select value, or `None` when Ocean cannot offer it.
pub fn acp_choice_id(value: &str) -> Option<String> {
    if value.is_empty() {
        Some(ACP_EMPTY_OPTION_VALUE.to_string())
    } else if value == ACP_EMPTY_OPTION_VALUE {
        Some(literal_empty_option_value())
    } else {
        bounded_opaque_value(value, MAX_TEXT_LENGTH)
    }
}

/// Reverses `acp_choice_id` back to the native ACP wire value.
pub fn decode_acp_choice_id(choice_id: &str) -> &str {
    if choice_id == ACP_EMPTY_OPTION_VALUE {
        ""
    } else if choice_id.starts_with("_ocean/empty/_") && choice_id.len() == 257 {
        ACP_EMPTY_OPTION_VALUE
    } else {
        choice_id
    }
}

pub fn is_acp_thought_level_option(option: &Value) -> bool {
    let category = option.get("category").and_then(Value::as_str);
    let kind = option.get("type").and_then(Value::as_str);
    category == Some("thought_level") || (category == Some("thinking") && kind == Some("select"))
}

/// Flattens grouped or flat ACP select options into plain option entries.
pub fn flatten_select_choices(options: &[Value]) -> Vec<&Value> {
    let mut out = Vec::new();
    for candidate in options {
        if let Some(group_options) = candidate.get("options").and_then(Value::as_array) {
            out.extend(group_options.iter());
        } else if candidate.get("value").is_some() {
            out.push(candidate);
        }
    }
    out
}

pub fn parse_session_mode_state(session_response: &Value) -> Option<AcpSessionModeState> {
    let modes_value = session_response.get("modes");
    let (current_mode_id, raw_modes): (String, Vec<AcpSessionMode>) =
        if let Some(modes) = modes_value.and_then(Value::as_object) {
            let current = modes.get("currentModeId").and_then(Value::as_str)?;
            let arr = modes.get("availableModes").and_then(Value::as_array)?;
            let parsed = arr
                .iter()
                .filter_map(|m| {
                    let id = m.get("id").and_then(Value::as_str)?.trim();
                    let name = m.get("name").and_then(Value::as_str)?.trim();
                    if id.is_empty() || name.is_empty() {
                        return None;
                    }
                    let description = m
                        .get("description")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(String::from);
                    Some(AcpSessionMode {
                        id: id.to_string(),
                        name: name.to_string(),
                        description,
                    })
                })
                .collect();
            (current.trim().to_string(), parsed)
        } else {
            let mode_opt = session_response
                .get("configOptions")
                .and_then(Value::as_array)?
                .iter()
                .find(|opt| {
                    opt.get("category").and_then(Value::as_str) == Some("mode")
                        && opt.get("type").and_then(Value::as_str) == Some("select")
                })?;
            let current = mode_opt.get("currentValue").and_then(Value::as_str)?;
            let opts = mode_opt.get("options").and_then(Value::as_array)?;
            let parsed = flatten_select_choices(opts)
                .into_iter()
                .filter_map(|m| {
                    let id = m.get("value").and_then(Value::as_str)?.trim();
                    let name = m.get("name").and_then(Value::as_str)?.trim();
                    if id.is_empty() || name.is_empty() {
                        return None;
                    }
                    let description = m
                        .get("description")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(String::from);
                    Some(AcpSessionMode {
                        id: id.to_string(),
                        name: name.to_string(),
                        description,
                    })
                })
                .collect();
            (current.trim().to_string(), parsed)
        };

    if current_mode_id.is_empty() || raw_modes.is_empty() {
        return None;
    }
    Some(AcpSessionModeState {
        current_mode_id,
        available_modes: raw_modes,
    })
}

/// Finds the config option representing the session model (`category == "model"` or `id == "model"`).
pub fn find_model_config_option(config_options: &[Value]) -> Option<&Value> {
    config_options
        .iter()
        .find(|opt| opt.get("category").and_then(Value::as_str) == Some("model"))
        .or_else(|| {
            config_options
                .iter()
                .find(|opt| opt.get("id").and_then(Value::as_str) == Some("model"))
        })
}

pub fn extract_model_config_id(config_options: &[Value]) -> Option<String> {
    find_model_config_option(config_options)
        .and_then(|opt| opt.get("id").and_then(Value::as_str))
        .map(String::from)
}

/// Extracts the model catalog advertised in a session setup response or config options update.
pub fn extract_models(session_response: &Value) -> Vec<AcpModelOption> {
    if let Some(config_options) = session_response
        .get("configOptions")
        .and_then(Value::as_array)
        && let Some(model_opt) = find_model_config_option(config_options)
        && model_opt.get("type").and_then(Value::as_str) == Some("select")
        && let Some(options) = model_opt.get("options").and_then(Value::as_array)
    {
        let current = model_opt.get("currentValue").and_then(Value::as_str);
        return flatten_select_choices(options)
            .into_iter()
            .filter_map(|entry| {
                let id = entry.get("value").and_then(Value::as_str)?;
                let name = entry
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(id);
                let description = entry
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from);
                Some(AcpModelOption {
                    id: id.to_string(),
                    name: name.to_string(),
                    description,
                    is_current: current.map(|c| c == id),
                })
            })
            .collect();
    }

    if let Some(models) = session_response.get("models").and_then(Value::as_object) {
        let current = models.get("currentModelId").and_then(Value::as_str);
        if let Some(available) = models.get("availableModels").and_then(Value::as_array) {
            return available
                .iter()
                .filter_map(|entry| {
                    let id = entry.get("modelId").and_then(Value::as_str)?;
                    let name = entry
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or(id);
                    let description = entry
                        .get("description")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(String::from);
                    Some(AcpModelOption {
                        id: id.to_string(),
                        name: name.to_string(),
                        description,
                        is_current: current.map(|c| c == id),
                    })
                })
                .collect();
        }
    }

    Vec::new()
}

fn select_choices(candidates: &[Value], current_value: Option<&str>) -> Vec<Value> {
    let mut seen = HashSet::new();
    let mut choices = Vec::new();
    for candidate in candidates {
        let raw_value = candidate
            .get("value")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let Some(id) = acp_choice_id(raw_value) else {
            continue;
        };
        if seen.contains(&id) {
            continue;
        }
        if choices.len() >= MAX_OPTION_CHOICES && current_value != Some(id.as_str()) {
            continue;
        }
        seen.insert(id.clone());
        let label_raw = bounded_text(
            candidate.get("name").and_then(Value::as_str),
            MAX_TEXT_LENGTH,
        );
        let label = if !label_raw.is_empty() {
            label_raw
        } else if !raw_value.is_empty() {
            raw_value.to_string()
        } else {
            id.clone()
        };
        let description = bounded_text(
            candidate.get("description").and_then(Value::as_str),
            MAX_DESCRIPTION_LENGTH,
        );
        let mut obj = serde_json::Map::new();
        obj.insert("id".into(), json!(id));
        obj.insert("label".into(), json!(label));
        if !description.is_empty() {
            obj.insert("description".into(), json!(description));
        }
        choices.push(Value::Object(obj));
        if choices.len() >= MAX_OPTION_CHOICES && current_value.is_none_or(|c| seen.contains(c)) {
            break;
        }
    }
    choices
}

fn capped_choice_ids(choices: &[Value]) -> Vec<String> {
    choices
        .iter()
        .take(MAX_OPTION_CHOICES)
        .filter_map(|c| c.get("id").and_then(Value::as_str).map(String::from))
        .collect()
}

pub fn acp_provider_option_descriptors(
    config_options: &[Value],
    mode_state: Option<&AcpSessionModeState>,
) -> Vec<Value> {
    let mut descriptors = Vec::new();
    let mut seen = HashSet::new();
    let mut mirrored_mode_sets: Vec<HashSet<String>> = Vec::new();
    let mut has_mode_category = false;

    for option in config_options {
        let category = option.get("category").and_then(Value::as_str);
        if matches!(category, Some("model" | "collaboration_mode")) {
            continue;
        }
        let Some(raw_id) = option.get("id").and_then(Value::as_str) else {
            continue;
        };
        let Some(id) = bounded_opaque_value(raw_id, MAX_TEXT_LENGTH) else {
            continue;
        };
        if !seen.insert(id.clone()) {
            continue;
        }
        let label_raw = bounded_text(option.get("name").and_then(Value::as_str), MAX_TEXT_LENGTH);
        let label = if label_raw.is_empty() {
            id.clone()
        } else {
            label_raw
        };
        let description = bounded_text(
            option.get("description").and_then(Value::as_str),
            MAX_DESCRIPTION_LENGTH,
        );
        let opt_type = option.get("type").and_then(Value::as_str);
        if opt_type == Some("boolean") {
            if category == Some("mode") {
                has_mode_category = true;
            }
            let mut obj = serde_json::Map::new();
            obj.insert("id".into(), json!(id));
            obj.insert("label".into(), json!(label));
            if !description.is_empty() {
                obj.insert("description".into(), json!(description));
            }
            obj.insert("type".into(), json!("boolean"));
            obj.insert(
                "currentValue".into(),
                json!(
                    option
                        .get("currentValue")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                ),
            );
            if category == Some("mode") {
                obj.insert("role".into(), json!("mode"));
            }
            descriptors.push(Value::Object(obj));
            if descriptors.len() == MAX_OPTION_DESCRIPTORS {
                return descriptors;
            }
            continue;
        }
        let current_value = option
            .get("currentValue")
            .and_then(Value::as_str)
            .and_then(acp_choice_id);
        let raw_opts = option
            .get("options")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let flat: Vec<Value> = flatten_select_choices(raw_opts)
            .into_iter()
            .cloned()
            .collect();
        let choices = select_choices(&flat, current_value.as_deref());
        if choices.is_empty() {
            seen.remove(&id);
            continue;
        }
        if category == Some("mode") {
            has_mode_category = true;
        }
        let is_thought = is_acp_thought_level_option(option);
        if is_thought {
            mirrored_mode_sets.push(capped_choice_ids(&choices).into_iter().collect());
        }
        let mut obj = serde_json::Map::new();
        obj.insert("id".into(), json!(id));
        obj.insert("label".into(), json!(label));
        if !description.is_empty() {
            obj.insert("description".into(), json!(description));
        }
        obj.insert("type".into(), json!("select"));
        if let Some(cur) = current_value.as_deref()
            && choices
                .iter()
                .any(|c| c.get("id").and_then(Value::as_str) == Some(cur))
        {
            obj.insert("currentValue".into(), json!(cur));
        }
        obj.insert("options".into(), Value::Array(choices));
        if is_thought {
            obj.insert("role".into(), json!("reasoning"));
        } else if category == Some("mode") {
            obj.insert("role".into(), json!("mode"));
        }
        descriptors.push(Value::Object(obj));
        if descriptors.len() == MAX_OPTION_DESCRIPTORS {
            return descriptors;
        }
    }

    if let Some(mode_state) = mode_state
        && !has_mode_category
    {
        let current_value = acp_choice_id(&mode_state.current_mode_id);
        let candidates: Vec<Value> = mode_state
            .available_modes
            .iter()
            .map(|m| {
                let mut o = serde_json::Map::new();
                o.insert("value".into(), json!(m.id));
                o.insert("name".into(), json!(m.name));
                if let Some(d) = &m.description {
                    o.insert("description".into(), json!(d));
                }
                Value::Object(o)
            })
            .collect();
        let choices = select_choices(&candidates, current_value.as_deref());
        let mode_ids = capped_choice_ids(&choices);
        let duplicates_known = mirrored_mode_sets
            .iter()
            .any(|set| set.len() == mode_ids.len() && mode_ids.iter().all(|id| set.contains(id)));
        if choices.len() > 1 && !duplicates_known && !seen.contains(ACP_SESSION_MODE_OPTION_ID) {
            let mut obj = serde_json::Map::new();
            obj.insert("id".into(), json!(ACP_SESSION_MODE_OPTION_ID));
            obj.insert("label".into(), json!("Mode"));
            obj.insert(
                "description".into(),
                json!("Session mode advertised by the ACP agent."),
            );
            obj.insert("type".into(), json!("select"));
            if let Some(cur) = current_value.as_deref()
                && choices
                    .iter()
                    .any(|c| c.get("id").and_then(Value::as_str) == Some(cur))
            {
                obj.insert("currentValue".into(), json!(cur));
            }
            obj.insert("options".into(), Value::Array(choices));
            obj.insert("role".into(), json!("mode"));
            descriptors.push(Value::Object(obj));
        }
    }

    descriptors.truncate(MAX_OPTION_DESCRIPTORS);
    descriptors
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_and_decodes_empty_choice() {
        assert_eq!(acp_choice_id(""), Some(ACP_EMPTY_OPTION_VALUE.to_string()));
        assert_eq!(decode_acp_choice_id(ACP_EMPTY_OPTION_VALUE), "");
        let lit = acp_choice_id(ACP_EMPTY_OPTION_VALUE).unwrap_or_default();
        assert_eq!(lit.len(), 257);
        assert_eq!(decode_acp_choice_id(&lit), ACP_EMPTY_OPTION_VALUE);
    }

    #[test]
    fn extracts_models_from_config_options_and_legacy_models() {
        let from_config = json!({
            "configOptions": [{
                "id": "model",
                "category": "model",
                "type": "select",
                "currentValue": "m2",
                "options": [
                    { "value": "m1", "name": "Model One" },
                    { "group": "fast", "options": [{ "value": "m2", "name": "Model Two", "description": "fast" }] }
                ]
            }]
        });
        let models = extract_models(&from_config);
        assert_eq!(models.len(), 2);
        assert_eq!(models[1].id, "m2");
        assert_eq!(models[1].is_current, Some(true));

        let legacy = json!({
            "models": {
                "currentModelId": "a",
                "availableModels": [{ "modelId": "a", "name": "Alpha" }]
            }
        });
        let legacy_models = extract_models(&legacy);
        assert_eq!(legacy_models.len(), 1);
        assert_eq!(legacy_models[0].id, "a");
        assert_eq!(legacy_models[0].is_current, Some(true));
    }

    #[test]
    fn parses_mode_state_and_descriptors() {
        let resp = json!({
            "modes": {
                "currentModeId": "default",
                "availableModes": [
                    { "id": "default", "name": "Default" },
                    { "id": "auto", "name": "Auto", "description": "Automatic" }
                ]
            },
            "configOptions": [
                {
                    "id": "thinking",
                    "name": "Thinking",
                    "category": "thought_level",
                    "type": "select",
                    "currentValue": "high",
                    "options": [{ "value": "low", "name": "Low" }, { "value": "high", "name": "High" }]
                }
            ]
        });
        let mode_state = parse_session_mode_state(&resp);
        assert_eq!(
            mode_state.as_ref().map(|m| m.current_mode_id.as_str()),
            Some("default")
        );
        let descriptors = acp_provider_option_descriptors(
            resp["configOptions"].as_array().map_or(&[], Vec::as_slice),
            mode_state.as_ref(),
        );
        assert_eq!(descriptors.len(), 2);
        assert_eq!(descriptors[0]["role"], "reasoning");
        assert_eq!(descriptors[1]["id"], ACP_SESSION_MODE_OPTION_ID);
    }
}
