//! `orchestrator_capabilities`: the agents a task can be given to, as
//! `OrchestratorMcpService.capabilities` lists them.

use serde_json::{Value, json};

use super::{
    Call,
    context::{shell, text},
    delegation, models, projects,
    settings_of::Settings,
};
use crate::mcp::reply::Outcome;

pub(super) const NAME: &str = "orchestrator_capabilities";

const LISTED_MODEL_LIMIT: usize = 8;
/// Drivers whose whole current catalog is short enough to list.
const FULL_CATALOG: [&str; 3] = ["codex", "claudeAgent", "muse"];

fn list(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn folded(value: &str) -> String {
    value.to_lowercase().replace('ς', "σ")
}

/// The models a person has not hidden, in their order.
fn visible<'a>(provider: &'a Value, preferences: &Value) -> Vec<&'a Value> {
    let hidden = list(&preferences["hiddenModels"]);
    let order = list(&preferences["modelOrder"]);
    let mut models: Vec<&Value> = list(&provider["models"])
        .iter()
        .filter(|model| {
            model["isCustom"] == true || !hidden.iter().any(|slug| *slug == model["slug"])
        })
        .collect();
    models.sort_by_key(|model| {
        order
            .iter()
            .position(|slug| *slug == model["slug"])
            .unwrap_or(order.len())
    });
    models
}

/// The models to show and how many were left out. Whole provider words select
/// the provider; partial words filter models when any match.
fn listed<'a>(
    provider: &'a Value,
    preferences: &Value,
    terms: &[String],
    pinned: impl Fn(&Value) -> bool,
) -> (Vec<&'a Value>, usize) {
    let models = visible(provider, preferences);
    let named = folded(&format!(
        "{} {} {}",
        text(provider, "instanceId"),
        text(provider, "driver"),
        text(provider, "displayName")
    ));
    // Whole ids like "codex-work" and their parts both name the provider.
    let words: Vec<&str> = named
        .split_whitespace()
        .chain(named.split(|c: char| !c.is_alphanumeric()))
        .collect();
    let model_text = |model: &Value| {
        folded(&format!(
            "{} {} {}",
            text(model, "slug"),
            text(model, "name"),
            text(model, "subProvider")
        ))
    };
    let wanted: Vec<&String> = terms
        .iter()
        .filter(|term| {
            !words.contains(&term.as_str())
                && (!named.contains(term.as_str())
                    || models
                        .iter()
                        .any(|model| model_text(model).contains(term.as_str())))
        })
        .collect();
    if !wanted.is_empty() {
        let matches: Vec<&Value> = models
            .into_iter()
            .filter(|model| {
                let held = model_text(model);
                wanted.iter().all(|term| held.contains(term.as_str()))
            })
            .collect();
        let omitted = matches.len().saturating_sub(LISTED_MODEL_LIMIT);
        return (
            matches.into_iter().take(LISTED_MODEL_LIMIT).collect(),
            omitted,
        );
    }
    let current = models.iter().filter(|model| model["isLegacy"] != true);
    let shown: Vec<&Value> = if FULL_CATALOG.contains(&text(provider, "driver")) {
        current.copied().collect()
    } else {
        current.take(LISTED_MODEL_LIMIT).copied().collect()
    };
    let total = models.len();
    let kept: Vec<&Value> = models
        .iter()
        .copied()
        .filter(|model| pinned(model) || shown.iter().any(|one| std::ptr::eq(*one, *model)))
        .collect();
    let omitted = total - kept.len();
    (kept, omitted)
}

/// An option's choices, and the one used when none is chosen.
fn option(descriptor: &Value) -> Value {
    let boolean = descriptor["type"] == "boolean";
    let values: Vec<Value> = if boolean {
        vec![json!(false), json!(true)]
    } else {
        list(&descriptor["options"])
            .iter()
            .map(|choice| choice["id"].clone())
            .collect()
    };
    let current = &descriptor["currentValue"];
    let default = if boolean {
        Some(current.clone()).filter(Value::is_boolean)
    } else if current.as_str().is_some_and(|value| !value.is_empty()) {
        Some(current.clone())
    } else {
        list(&descriptor["options"])
            .iter()
            .find(|choice| choice["isDefault"] == true)
            .map(|choice| choice["id"].clone())
    };
    let mut answer = json!({ "id": descriptor["id"], "values": values });
    if let Some(default) = default {
        answer["default"] = default;
    }
    answer
}

/// A starred model's slug, when it was saved under another of its names.
fn favorite_slug<'a>(provider: &'a Value, saved: &'a str) -> &'a str {
    let models = list(&provider["models"]);
    models
        .iter()
        .find(|model| model["slug"] == saved)
        .or_else(|| {
            models
                .iter()
                .find(|model| list(&model["aliases"]).iter().any(|alias| alias == saved))
        })
        .and_then(|model| model["slug"].as_str())
        .unwrap_or(saved)
}

pub(super) async fn call(call: &Call<'_>, arguments: &Value) -> Outcome {
    let parent = shell(call, &call.caller.thread_id)?;
    let folder = match &parent {
        Some(parent) => match parent["worktreePath"].as_str() {
            Some(path) => Some(path.to_string()),
            None => projects::project(call, text(parent, "projectId"))?
                .map(|project| text(&project, "workspaceRoot").to_string()),
        },
        None => None,
    };
    let saved = Settings::new(&call.state.settings.snapshot().settings);
    let enabled = |instance: &str| {
        parent
            .as_ref()
            .is_none_or(|parent| saved.instance_enabled(text(parent, "projectId"), instance))
    };
    if let Some(registry) = &call.state.providers {
        if arguments["refresh"] == true {
            registry.refresh(None).await;
        } else {
            // Health checks need a client, so one that looks broken is asked
            // again before it is refused.
            let broken: Vec<String> = registry
                .list()
                .iter()
                .filter(|provider| {
                    provider["enabled"] == true
                        && provider["installed"] == true
                        && (provider["status"] == "error"
                            || provider["auth"]["status"] == "unauthenticated")
                        && enabled(text(provider, "instanceId"))
                })
                .map(|provider| text(provider, "instanceId").to_string())
                .collect();
            if !broken.is_empty() {
                registry.refresh(Some(broken)).await;
            }
        }
    }
    let providers: Vec<Value> = models::providers(call)
        .iter()
        .map(|provider| models::with_workspace_models(provider, folder.as_deref()))
        .collect();
    let inherited = parent.as_ref().map(|parent| &parent["modelSelection"]);
    let terms: Vec<String> = folded(arguments["search"].as_str().unwrap_or_default())
        .split_whitespace()
        .map(String::from)
        .collect();
    let descriptors = inherited.and_then(|selection| {
        let provider = models::provider(&providers, selection["instanceId"].as_str()?)?;
        list(&provider["models"])
            .iter()
            .find(|model| model["slug"] == selection["model"])
            .map(|model| list(&model["capabilities"]["optionDescriptors"]))
    });
    let inherited_options: Vec<Value> = inherited
        .map(|selection| list(&selection["options"]))
        .unwrap_or_default()
        .iter()
        .filter(|option| {
            descriptors.is_none_or(|known| known.iter().any(|one| one["id"] == option["id"]))
        })
        .cloned()
        .collect();
    let favorites = saved.get("favorites").clone();
    let preferences = saved.get("providerModelPreferences").clone();
    let described: Vec<Value> = providers
        .iter()
        .map(|provider| {
            let instance = text(provider, "instanceId");
            // Snapshots list instances any project enables; a task is checked
            // against the caller's.
            let held = if enabled(instance) {
                delegation::constraints(provider)
            } else {
                let mut disabled = provider.clone();
                disabled["enabled"] = json!(false);
                delegation::constraints(&disabled)
            };
            let starred = |model: &Value| {
                list(&favorites).iter().any(|favorite| {
                    favorite["provider"] == instance
                        && favorite_slug(provider, text(favorite, "model")) == text(model, "slug")
                })
            };
            let pinned = |model: &Value| {
                model["isCustom"] == true
                    || inherited.is_some_and(|selection| {
                        selection["instanceId"] == instance && selection["model"] == model["slug"]
                    })
                    || starred(model)
            };
            let (models, omitted) = listed(provider, &preferences[instance], &terms, pinned);
            let models: Vec<Value> = models
                .into_iter()
                .map(|model| {
                    let mut entry = json!({ "id": model["slug"] });
                    if text(model, "name").to_lowercase() != text(model, "slug").to_lowercase() {
                        entry["label"] = model["name"].clone();
                    }
                    let options = list(&model["capabilities"]["optionDescriptors"]);
                    if !options.is_empty() {
                        entry["options"] = options.iter().map(option).collect();
                    }
                    if starred(model) {
                        entry["favorite"] = json!(true);
                    }
                    entry
                })
                .collect();
            let mut entry = json!({
                "providerInstanceId": instance,
                "driverKind": provider["driver"],
                "displayName": provider["displayName"],
                "models": models,
                "canRunChildTask": held.is_empty(),
                "canRunCrossProviderChildTask": held.is_empty(),
                "constraints": held,
            });
            if omitted > 0 {
                entry["omittedModels"] = json!(omitted);
            }
            if !list(&provider["supportedRuntimeModes"]).is_empty() {
                entry["runtimeModes"] = provider["supportedRuntimeModes"].clone();
            }
            entry
        })
        .collect();
    let mode = |key: &str, default: &str| {
        parent
            .as_ref()
            .and_then(|parent| parent[key].as_str())
            .unwrap_or(default)
            .to_string()
    };
    Ok(json!({
        "parentThreadId": parent.as_ref().map(|parent| parent["id"].clone()),
        "inheritedProviderInstanceId": inherited.map(|selection| selection["instanceId"].clone()),
        "inheritedModel": inherited.map(|selection| selection["model"].clone()),
        "inheritedOptions": inherited_options,
        "runtimeMode": mode("runtimeMode", "full-access"),
        "interactionMode": mode("interactionMode", "default"),
        "providers": described,
        "features": {
            "appOwnedSubagents": true,
            "asyncPolling": true,
            "cancellation": true,
            "batchThreadCreation": true,
            "threadManagement": true,
            "incrementalThreadRead": true,
            "scheduledTasks": true,
            "maxBatchThreads": 20,
        },
    }))
}
