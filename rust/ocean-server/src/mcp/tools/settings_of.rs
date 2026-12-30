//! What a project's settings come to, for the three things the project tools
//! answer with, as `resolveProjectSettings` and `resolveProjectScripts` read
//! them.

use serde_json::{Map, Value};

use crate::settings_write;

const OFF_BY_DEFAULT: [&str; 7] = [
    "cursor",
    "fx",
    "kiro",
    "muse",
    "pi",
    "opencode",
    "antigravity",
];

fn object(value: &Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

/// The saved settings, with defaults read on demand.
pub(super) struct Settings(Map<String, Value>);

impl Settings {
    pub(super) fn new(saved: &Value) -> Self {
        Self(object(saved))
    }

    pub(super) fn get(&self, key: &str) -> Value {
        settings_write::effective(&self.0, key)
    }

    /// A setting as the project reads it.
    pub(super) fn for_project(&self, project_id: &str, key: &str) -> Value {
        match self.get("projectSettingsOverrides")[project_id].get(key) {
            Some(own) => own.clone(),
            None => self.get(key),
        }
    }

    pub(super) fn instance_enabled(&self, project_id: &str, instance_id: &str) -> bool {
        let instances = self.get("providerInstances");
        let instance = instances.get(instance_id);
        if instance.is_some_and(|instance| instance["driver"] == "grok") {
            return false;
        }
        let own = &self.get("projectSettingsOverrides")[project_id]["providerInstances"]
            [instance_id]["enabled"];
        if let Some(enabled) = own.as_bool() {
            return enabled;
        }
        // Codex and Claude are also switched off by the older `providers` map.
        let saved = Value::Object(self.0.clone());
        if let Some(found) = crate::chat::instances(&saved)
            .into_iter()
            .find(|found| found.id == instance_id)
        {
            return found.enabled;
        }
        let Some(instance) = instance else {
            return false;
        };
        let listed = instance["enabled"].as_bool();
        let configured = instance["config"]["enabled"].as_bool();
        if listed == Some(false) || configured == Some(false) {
            return false;
        }
        listed.or(configured).unwrap_or_else(|| {
            !OFF_BY_DEFAULT.contains(&instance["driver"].as_str().unwrap_or_default())
        })
    }

    /// A hidden model would be swapped for another by clients.
    fn hidden(&self, instance_id: &str, model: &str) -> bool {
        let hidden = &self.get("providerModelPreferences")[instance_id]["hiddenModels"];
        let listed = |value: &Value| value.as_array().cloned().unwrap_or_default();
        listed(hidden).iter().any(|one| one == model)
            && !listed(&self.get("providerInstances")[instance_id]["config"]["customModels"])
                .iter()
                .any(|entry| entry == model || entry["slug"] == model)
    }

    /// The project's saved overrides, with its own fields until they are
    /// folded into them.
    fn overrides(&self, project: &Value) -> Map<String, Value> {
        let id = project["id"].as_str().unwrap_or_default();
        let mut own = object(&self.get("projectSettingsOverrides")[id]);
        if self.get("projectSettingsFolded") != true {
            for key in ["defaultModelSelection", "defaultThreadEnvMode"] {
                if !project[key].is_null() {
                    own.entry(key).or_insert_with(|| project[key].clone());
                }
            }
        }
        own
    }

    /// Puts the settings that new threads use in place of the project's own.
    pub(super) fn apply(&self, project: &mut Value) {
        let id = project["id"].as_str().unwrap_or_default().to_string();
        let own = self.overrides(project);
        let model = own
            .get("defaultModelSelection")
            .filter(|model| {
                model.is_null() || {
                    let instance = model["instanceId"].as_str().unwrap_or_default();
                    self.instance_enabled(&id, instance)
                        && !self.hidden(instance, model["model"].as_str().unwrap_or_default())
                }
            })
            .cloned()
            .unwrap_or(Value::Null);
        let auto_pull = own
            .get("defaultAutoPull")
            .cloned()
            .unwrap_or_else(|| self.get("defaultAutoPull"));
        let scripts = match own.get("defaultProjectScripts") {
            Some(scripts) => scripts.clone(),
            None if self.get("projectSettingsFolded") == true => self.get("defaultProjectScripts"),
            None => match self.get("projectScriptOverrides").get(&id) {
                Some(Value::Null) => self.get("defaultProjectScripts"),
                Some(legacy) => legacy.clone(),
                None if project["scripts"]
                    .as_array()
                    .is_some_and(|own| !own.is_empty()) =>
                {
                    project["scripts"].clone()
                }
                None => self.get("defaultProjectScripts"),
            },
        };
        project["defaultModelSelection"] = model;
        project["autoPull"] = auto_pull;
        project["scripts"] = scripts;
    }
}
