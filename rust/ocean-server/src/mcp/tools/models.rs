//! Whether a model and its options can be asked for, as the checks of Node's
//! `OrchestratorMcpService` decide it.

use std::collections::HashSet;

use serde_json::{Value, json};

use super::Call;
use crate::mcp::reply::Failure;

const LISTED_MODEL_LIMIT: usize = 8;

fn list(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

/// Every provider instance's last status, as clients are told of them.
pub(super) fn providers(call: &Call<'_>) -> Vec<Value> {
    call.state
        .providers
        .as_ref()
        .map(|registry| registry.list())
        .unwrap_or_default()
}

pub(super) fn provider<'a>(providers: &'a [Value], instance_id: &str) -> Option<&'a Value> {
    providers
        .iter()
        .find(|provider| provider["instanceId"] == instance_id)
}

/// The provider with the models a folder's own config adds to it.
pub(super) fn with_workspace_models(provider: &Value, folder: Option<&str>) -> Value {
    let mut provider = provider.clone();
    let models = folder.and_then(|folder| {
        list(&provider["workspaceSnapshots"])
            .iter()
            .find(|snapshot| snapshot["cwd"] == folder)
            .map(|snapshot| snapshot["models"].clone())
    });
    if let Some(models) = models.filter(Value::is_array) {
        provider["models"] = models;
    }
    provider
}

pub(super) fn advertised<'a>(provider: &'a Value, model: &str) -> Option<&'a Value> {
    let models = list(&provider["models"]);
    models
        .iter()
        .find(|candidate| candidate["slug"] == model)
        .or_else(|| {
            models.iter().find(|candidate| {
                list(&candidate["aliases"])
                    .iter()
                    .any(|alias| text(alias).to_lowercase() == model.to_lowercase())
            })
        })
}

fn hint(models: &[Value], requested: &str) -> String {
    let last = |slug: &str| slug.rsplit('/').next().unwrap_or_default().to_lowercase();
    let wanted = last(requested);
    let slugs = |models: &[&Value]| {
        models
            .iter()
            .take(LISTED_MODEL_LIMIT)
            .map(|model| text(&model["slug"]))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let close: Vec<&Value> = models
        .iter()
        .filter(|model| last(text(&model["slug"])) == wanted)
        .collect();
    if !close.is_empty() {
        return format!("Did you mean {}?", slugs(&close));
    }
    let mut listed: Vec<&Value> = models.iter().collect();
    listed.sort_by_key(|model| model["isLegacy"] == true);
    let omitted = match models.len().saturating_sub(LISTED_MODEL_LIMIT) {
        0 => String::new(),
        more => format!(" and {more} more; orchestrator_capabilities with search finds them"),
    };
    format!("Advertised models: {}{omitted}.", slugs(&listed))
}

fn with_v(version: &str) -> String {
    if version.starts_with('v') {
        version.to_string()
    } else {
        format!("v{version}")
    }
}

/// A provider that lists no models accepts any slug.
fn require_advertised(provider: &Value, model: &str) -> Result<(), Failure> {
    let models = list(&provider["models"]);
    if models.is_empty() || advertised(provider, model).is_some() {
        return Ok(());
    }
    let instance = text(&provider["instanceId"]);
    let update = list(&provider["updateRequiredModels"])
        .iter()
        .find(|candidate| candidate["slug"] == model);
    let message = match update {
        None => format!(
            "Model {model} is not advertised by provider {instance}. {}",
            hint(models, model)
        ),
        Some(update) => {
            let detected = provider["installedVersion"]
                .as_str()
                .or_else(|| provider["version"].as_str())
                .map_or_else(|| "an unknown version".to_string(), with_v);
            format!(
                "Model {model} needs provider {instance} at {} or newer, but the detected CLI is {detected}. Ask the user to update it or point the provider's binary path at a newer install.",
                with_v(text(&update["minVersion"]))
            )
        }
    };
    Err(Failure::orchestrator("model_unavailable", message))
}

/// Ultracode was a Claude effort level before it became its own toggle.
fn legacy_ultracode(descriptors: &[Value], options: Vec<Value>) -> Vec<Value> {
    let ultracode = |one: &Value| one["id"] == "effort" && one["value"] == "ultracode";
    let toggle = descriptors
        .iter()
        .any(|one| one["id"] == "ultracode" && one["type"] == "boolean");
    if !toggle || !options.iter().any(ultracode) {
        return options;
    }
    let held = options.iter().any(|one| one["id"] == "ultracode");
    let mut options: Vec<Value> = options
        .into_iter()
        .map(|one| {
            if ultracode(&one) {
                json!({"id": "effort", "value": "xhigh"})
            } else {
                one
            }
        })
        .collect();
    if !held {
        options.push(json!({"id": "ultracode", "value": true}));
    }
    options
}

fn problems(selections: &[Value], descriptors: Option<&[Value]>) -> Vec<String> {
    let mut problems = Vec::new();
    let mut seen = HashSet::new();
    for selection in selections {
        let id = text(&selection["id"]);
        if !seen.insert(id) {
            problems.push(format!("Option {id} was specified more than once."));
            continue;
        }
        let Some(descriptors) = descriptors else {
            continue;
        };
        let Some(descriptor) = descriptors.iter().find(|one| one["id"] == id) else {
            let known = descriptors
                .iter()
                .map(|one| text(&one["id"]))
                .collect::<Vec<_>>()
                .join(", ");
            let known = if known.is_empty() { "none" } else { &known };
            problems.push(format!("Unknown option {id}; supported options: {known}."));
            continue;
        };
        if descriptor["type"] == "boolean" && !selection["value"].is_boolean() {
            problems.push(format!("Option {id} expects a boolean value."));
            continue;
        }
        let choices = list(&descriptor["options"]);
        if descriptor["type"] == "select"
            && !choices.iter().any(|one| one["id"] == selection["value"])
        {
            let choices = choices
                .iter()
                .map(|one| text(&one["id"]))
                .collect::<Vec<_>>()
                .join(", ");
            problems.push(format!("Option {id} must be one of: {choices}."));
        }
    }
    problems
}

/// The selection as Node decodes it, or null when none was given.
pub(super) fn decoded(asked: &Value) -> Value {
    if asked.is_null() {
        return Value::Null;
    }
    let trimmed = |value: &Value| value.as_str().map(|text| text.trim().to_string());
    let mut selection = json!({
        "instanceId": trimmed(&asked["instanceId"]).or_else(|| trimmed(&asked["provider"])),
        "model": trimmed(&asked["model"]),
    });
    match &asked["options"] {
        Value::Object(options) => {
            selection["options"] = options
                .iter()
                .filter_map(|(id, value)| {
                    let id = id.trim();
                    let value = match value {
                        Value::String(text) if !text.trim().is_empty() => json!(text.trim()),
                        Value::Bool(flag) => json!(flag),
                        _ => return None,
                    };
                    (!id.is_empty()).then(|| json!({ "id": id, "value": value }))
                })
                .collect();
        }
        Value::Array(options) => selection["options"] = Value::Array(options.clone()),
        _ => {}
    }
    selection
}

/// The selection a new thread is given: the model advertised, its options among
/// those the model has.
pub(super) fn selection(provider: &Value, asked: &Value) -> Result<Value, Failure> {
    let model = text(&asked["model"]);
    require_advertised(provider, model)?;
    let descriptors = advertised(provider, model)
        .and_then(|model| model["capabilities"]["optionDescriptors"].as_array());
    let Some(options) = asked["options"].as_array() else {
        return Ok(asked.clone());
    };
    let options = legacy_ultracode(descriptors.map_or(&[], Vec::as_slice), options.clone());
    let invalid = problems(&options, descriptors.map(Vec::as_slice));
    if !invalid.is_empty() {
        return Err(Failure::invalid(format!(
            "Model {model} on provider {} rejected options: {}",
            text(&provider["instanceId"]),
            invalid.join(" ")
        )));
    }
    let mut checked = asked.clone();
    checked["options"] = Value::Array(options);
    Ok(checked)
}

/// An agent's own session mode can skip the approvals a runtime mode asks for,
/// so only a full-access caller may pick one it does not already run with.
pub(super) fn refuse_agent_mode(
    caller_mode: &str,
    picked: &Value,
    provider: Option<&Value>,
    held: &Value,
) -> Result<(), Failure> {
    if caller_mode == "full-access" {
        return Ok(());
    }
    let is_mode = |selection: &Value| {
        selection["id"] == "_ocean/session-mode"
            || provider.is_some_and(|provider| {
                list(&provider["models"]).iter().any(|model| {
                    list(&model["capabilities"]["optionDescriptors"])
                        .iter()
                        .any(|one| one["id"] == selection["id"] && one["role"] == "mode")
                })
            })
    };
    let pick = list(picked).iter().find(|selection| {
        is_mode(selection)
            && !list(held)
                .iter()
                .any(|held| held["id"] == selection["id"] && held["value"] == selection["value"])
    });
    match pick {
        None => Ok(()),
        Some(pick) => Err(Failure::orchestrator(
            "runtime_mode_escalation_denied",
            format!(
                "Option {} sets the agent's own mode, which Ocean cannot hold to {caller_mode}. Only a full-access caller may set it; leave it out.",
                text(&pick["id"])
            ),
        )),
    }
}
