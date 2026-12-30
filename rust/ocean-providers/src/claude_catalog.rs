//! Node's Claude model catalog (`ClaudeModelCatalog.ts`) and how a model
//! selection becomes launch options (`compileClaudeModelSelection`).

use std::sync::{Arc, OnceLock};

use regex_lite::Regex;
use serde_json::{Map, Value, json};

/// The catalog Node ships with: the same file, not a copy of it.
const BUNDLED: &str = include_str!("../../../apps/server/src/provider/model-manifest.json");

const FAMILY_ALIASES: [&str; 4] = ["opus", "sonnet", "haiku", "fable"];
const EFFORT_LEVELS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

/// A model selection after the catalog has been applied.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CompiledModel {
    pub api_model_id: String,
    pub effort: Option<String>,
    /// An effort that is asked for in the prompt, not as an option.
    pub prompt_effort: Option<String>,
    /// The flag settings the selection asks for.
    pub settings: Map<String, Value>,
    /// The alias of a custom model named like one, which Claude Code would
    /// otherwise expand.
    pub pinned_alias: Option<String>,
}

impl CompiledModel {
    /// Two selections with the same identity need no change on a live process.
    pub fn identity(&self) -> String {
        json!([
            self.api_model_id,
            self.effort,
            self.settings,
            self.pinned_alias
        ])
        .to_string()
    }
}

#[derive(Debug, Clone)]
struct Model {
    slug: String,
    aliases: Vec<String>,
    custom: bool,
    /// `optionDescriptors`.
    options: Vec<Value>,
    /// The `claudeCode` part of the model's profile.
    runtime: Value,
    /// What to send Claude Code instead of the slug, from its own model list.
    api_model: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct ClaudeCatalog {
    models: Vec<Model>,
}

fn id_of(value: &Value) -> &str {
    value["id"].as_str().unwrap_or_default()
}

fn descriptor<'a>(options: &'a [Value], id: &str) -> Option<&'a Value> {
    options.iter().find(|option| id_of(option) == id)
}

fn choices(descriptor: &Value) -> &[Value] {
    descriptor["options"].as_array().map_or(&[], Vec::as_slice)
}

fn default_choice(descriptor: &Value) -> Option<&str> {
    choices(descriptor)
        .iter()
        .find(|choice| choice["isDefault"] == true)
        .map(id_of)
}

fn non_empty(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

/// `resolveDescriptorChoiceValue`.
fn choice_value(descriptor: &Value, raw: Option<&str>) -> Option<String> {
    let fallback = || {
        non_empty(&descriptor["currentValue"])
            .or_else(|| default_choice(descriptor))
            .map(String::from)
    };
    let Some(raw) = raw.map(str::trim).filter(|raw| !raw.is_empty()) else {
        return fallback();
    };
    let offered = choices(descriptor);
    if offered.is_empty() {
        return Some(raw.to_string());
    }
    let listed = offered.iter().any(|choice| id_of(choice) == raw);
    let injected = descriptor["promptInjectedValues"]
        .as_array()
        .is_some_and(|values| values.iter().any(|value| value == raw));
    if injected && listed {
        return default_choice(descriptor).map(String::from);
    }
    if listed {
        return Some(raw.to_string());
    }
    fallback()
}

/// `getProviderOptionDescriptors`: the model's options holding the selection.
fn descriptors(options: &[Value], selections: &[(String, Value)]) -> Vec<Value> {
    let mut selections = selections.to_vec();
    // Ultracode was once an effort level; it ran at xhigh.
    let toggle = options
        .iter()
        .any(|option| id_of(option) == "ultracode" && option["type"] == "boolean");
    let legacy = selections
        .iter()
        .find(|(id, _)| id == "effort")
        .is_some_and(|(_, value)| value == "ultracode");
    if toggle && legacy {
        for (id, value) in &mut selections {
            if id == "effort" && *value == "ultracode" {
                *value = json!("xhigh");
            }
        }
        if !selections.iter().any(|(id, _)| id == "ultracode") {
            selections.push(("ultracode".to_string(), json!(true)));
        }
    }
    options
        .iter()
        .map(|option| {
            let mut option = option.clone();
            let raw = selections
                .iter()
                .find(|(id, _)| id == id_of(&option))
                .map(|(_, value)| value.clone())
                .unwrap_or_else(|| option["currentValue"].clone());
            if option["type"] == "boolean" {
                if raw.is_boolean() {
                    option["currentValue"] = raw;
                }
                return option;
            }
            let chosen = match raw.as_str() {
                Some(raw) => choice_value(&option, Some(raw)),
                None => choice_value(&option, non_empty(&option["currentValue"])),
            };
            match chosen {
                Some(chosen) => option["currentValue"] = json!(chosen),
                None => {
                    if let Some(map) = option.as_object_mut() {
                        map.remove("currentValue");
                    }
                }
            }
            option
        })
        .collect()
}

/// `getProviderOptionCurrentValue` of a string option.
fn current_text(descriptors: &[Value], id: &str) -> Option<String> {
    let option = descriptor(descriptors, id)?;
    if option["type"] == "boolean" {
        return None;
    }
    non_empty(&option["currentValue"])
        .or_else(|| default_choice(option))
        .map(String::from)
}

/// `withUltracodeToggle`.
pub(crate) fn with_ultracode_toggle(mut options: Vec<Value>) -> Vec<Value> {
    let Some(index) = options.iter().position(|option| {
        id_of(option) == "effort"
            && option["type"] == "select"
            && choices(option)
                .iter()
                .any(|choice| id_of(choice) == "ultracode")
    }) else {
        return options;
    };
    let mut effort = options[index].clone();
    let by_default =
        non_empty(&effort["currentValue"]).or_else(|| default_choice(&effort)) == Some("ultracode");
    let has_xhigh = choices(&effort)
        .iter()
        .any(|choice| id_of(choice) == "xhigh");
    let mut offered = Vec::new();
    for choice in choices(&effort) {
        let default = choice["isDefault"] == true;
        if id_of(choice) == "ultracode" {
            if !has_xhigh {
                let mut xhigh = json!({ "id": "xhigh", "label": "Extra High" });
                if default {
                    xhigh["isDefault"] = json!(true);
                }
                offered.push(xhigh);
            }
            continue;
        }
        let mut choice = choice.clone();
        if let Some(map) = choice.as_object_mut() {
            map.remove("isDefault");
            if (by_default && map["id"] == "xhigh") || (!by_default && default) {
                map.insert("isDefault".into(), json!(true));
            }
        }
        offered.push(choice);
    }
    effort["options"] = Value::Array(offered);
    if effort["currentValue"] == "ultracode" {
        effort["currentValue"] = json!("xhigh");
    }
    let mut toggle = json!({ "id": "ultracode", "label": "Ultracode", "type": "boolean" });
    if by_default {
        toggle["currentValue"] = json!(true);
    }
    options.splice(index..=index, [effort, toggle]);
    options
}

/// Whether a custom model's capabilities decode as Node's `ModelCapabilities`.
pub(crate) fn custom_options(capabilities: &Value) -> Option<Vec<Value>> {
    if !capabilities.is_object() {
        return None;
    }
    let listed = match &capabilities["optionDescriptors"] {
        Value::Null => return Some(Vec::new()),
        Value::Array(listed) => listed,
        _ => return None,
    };
    let named =
        |value: &Value| non_empty(&value["id"]).is_some() && non_empty(&value["label"]).is_some();
    let valid = listed.iter().all(|option| {
        named(option)
            && match option["type"].as_str() {
                Some("boolean") => true,
                Some("select") => option["options"]
                    .as_array()
                    .is_some_and(|choices| choices.iter().all(named)),
                _ => false,
            }
    });
    valid.then(|| listed.clone())
}

/// Takes off a trailing `[...]`, such as the context window.
fn without_suffix(value: &str) -> &str {
    let trimmed = value.trim();
    match trimmed.strip_suffix(']').and_then(|head| head.rfind('[')) {
        Some(open) if !trimmed[open + 1..trimmed.len() - 1].contains(']') => trimmed[..open].trim(),
        _ => trimmed,
    }
}

/// Cloud backends decorate Anthropic's own ids.
fn without_backend_decoration(model: &str) -> String {
    let mut name = model.to_string();
    for pattern in [
        r"^(?:[a-z-]+\.)?anthropic\.",
        r"-v\d+(?::\d+)?$",
        r"@[^@]*$",
    ] {
        if let Ok(pattern) = Regex::new(pattern) {
            name = pattern.replace(&name, "").into_owned();
        }
    }
    name
}

/// Node's `trimMessageText`: before further lines, the first line's
/// indentation belongs to them, so only leading blank lines go.
fn trim_message(message: &str) -> &str {
    let mut rest = message;
    while let Some((line, after)) = rest.split_once('\n') {
        if !line.trim().is_empty() {
            break;
        }
        rest = after;
    }
    let rest = rest.trim_end();
    if rest.contains('\n') && !is_slash_command(rest.trim_start()) {
        rest
    } else {
        rest.trim_start()
    }
}

/// Node's `SLASH_COMMAND_PATTERN`.
fn is_slash_command(message: &str) -> bool {
    message.strip_prefix('/').is_some_and(|rest| {
        let name = rest.split(char::is_whitespace).next().unwrap_or_default();
        !name.is_empty() && !name.contains('/')
    })
}

/// `applyClaudePromptEffortPrefix`: Ultrathink is asked for in words.
pub fn with_effort_prefix(message: &str, effort: Option<&str>) -> String {
    let body = trim_message(message);
    if body.is_empty()
        || effort != Some("ultrathink")
        || is_slash_command(body)
        || body.trim_start().starts_with("Ultrathink:")
    {
        return body.to_string();
    }
    format!("Ultrathink:\n{body}")
}

impl ClaudeCatalog {
    /// The catalog that ships with Ocean.
    pub fn bundled() -> Arc<Self> {
        static CATALOG: OnceLock<Arc<ClaudeCatalog>> = OnceLock::new();
        Arc::clone(CATALOG.get_or_init(|| {
            Arc::new(
                serde_json::from_str(BUNDLED)
                    .ok()
                    .and_then(|manifest| Self::from_manifest(&manifest))
                    .unwrap_or_default(),
            )
        }))
    }

    /// From a model manifest the host has refreshed; `None` when it holds no
    /// usable Claude list, so the bundled one should stay.
    pub fn from_manifest(manifest: &Value) -> Option<Self> {
        let driver = &manifest["providers"]["claudeAgent"];
        let mut models: Vec<Model> = Vec::new();
        for entry in driver["models"].as_array()? {
            let slug = entry["slug"].as_str()?;
            if models.iter().any(|model| model.slug == slug) {
                return None;
            }
            let profile = match entry["profile"].as_str() {
                Some(name) => Some(driver["profiles"].get(name)?),
                None => None,
            };
            let part = |name: &str| profile.map_or(Value::Null, |profile| profile[name].clone());
            let runtime = part("adapter")["claudeCode"].clone();
            models.push(Model {
                slug: slug.to_string(),
                aliases: entry["aliases"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|alias| alias.as_str().map(String::from))
                    .collect(),
                custom: false,
                options: with_ultracode_toggle(
                    part("capabilities")["optionDescriptors"]
                        .as_array()
                        .cloned()
                        .unwrap_or_default(),
                ),
                runtime,
                api_model: None,
            });
        }
        Some(Self { models })
    }

    /// `scopeClaudeModelCatalog`: adds the instance's `customModels` setting.
    pub fn with_custom_models(&self, setting: &Value) -> Self {
        let mut entries: Vec<(String, Option<Vec<Value>>)> = Vec::new();
        for raw in setting.as_array().into_iter().flatten() {
            let (slug, capabilities) = match raw {
                Value::String(slug) => (Some(slug.as_str()), &Value::Null),
                Value::Object(_) => (raw["slug"].as_str(), &raw["capabilities"]),
                _ => continue,
            };
            let Some(slug) = slug.map(str::trim).filter(|slug| !slug.is_empty()) else {
                continue;
            };
            if entries.iter().all(|(seen, _)| seen != slug) {
                entries.push((slug.to_string(), custom_options(capabilities)));
            }
        }
        let mut catalog = self.clone();
        if entries.is_empty() {
            return catalog;
        }
        for model in &mut catalog.models {
            model.aliases.retain(|alias| {
                !entries
                    .iter()
                    .any(|(slug, _)| slug.to_lowercase() == alias.to_lowercase())
            });
        }
        for (slug, options) in entries {
            let Some(options) = options else { continue };
            if self.models.iter().any(|model| model.slug == slug) {
                continue;
            }
            catalog.models.push(Model {
                slug,
                aliases: Vec::new(),
                custom: true,
                options: with_ultracode_toggle(options),
                runtime: Value::Null,
                api_model: None,
            });
        }
        catalog
    }

    /// `withClaudeCodeModelRoutes`: on Bedrock, Vertex and the like, sends the
    /// name Claude Code's own list gives. `reported` is its `{value,
    /// resolvedModel}` list.
    pub fn with_routes(&self, reported: &Value) -> Self {
        let mut routes: Vec<(String, String)> = Vec::new();
        for model in reported.as_array().into_iter().flatten() {
            let Some(value) = model["value"].as_str().filter(|value| *value != "default") else {
                continue;
            };
            let wire = without_suffix(model["resolvedModel"].as_str().unwrap_or(value));
            let first_party = without_backend_decoration(wire);
            if first_party == wire {
                continue;
            }
            let Some(entry) = self.find(&first_party) else {
                continue;
            };
            if routes.iter().all(|(slug, _)| *slug != entry.slug) {
                routes.push((entry.slug.clone(), without_suffix(value).to_string()));
            }
        }
        let mut catalog = self.clone();
        for model in &mut catalog.models {
            if let Some((_, api_model)) = routes.iter().find(|(slug, _)| *slug == model.slug) {
                model.api_model = Some(api_model.clone());
            }
        }
        catalog
    }

    fn find(&self, name: &str) -> Option<&Model> {
        let name = name.trim();
        if name.is_empty() {
            return None;
        }
        self.models
            .iter()
            .find(|model| model.slug == name)
            .or_else(|| {
                self.models.iter().find(|model| {
                    model
                        .aliases
                        .iter()
                        .any(|alias| alias.to_lowercase() == name.to_lowercase())
                })
            })
    }

    /// The catalog's slug for a name, or the name when the catalog has none.
    pub fn slug(&self, name: &str) -> String {
        self.find(name)
            .map_or_else(|| name.to_string(), |model| model.slug.clone())
    }

    /// As [`ClaudeCatalog::slug`], for the dated ids Claude reports.
    pub fn reported_slug(&self, reported: &str) -> String {
        let undated = reported
            .len()
            .checked_sub(9)
            .and_then(|at| reported.split_at_checked(at))
            .filter(|(_, date)| {
                date.starts_with('-') && date[1..].bytes().all(|b| b.is_ascii_digit())
            })
            .map_or(reported, |(head, _)| head);
        self.find(reported)
            .or_else(|| self.find(undated))
            .map_or_else(|| reported.to_string(), |model| model.slug.clone())
    }

    /// `compileClaudeModelSelection`.
    pub fn compile(&self, selection: &Value) -> CompiledModel {
        let name = selection["model"].as_str().unwrap_or_default();
        let entry = self.find(name);
        let options = entry.map_or(&[][..], |entry| entry.options.as_slice());
        let selections: Vec<(String, Value)> = selection["options"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|option| {
                Some((option["id"].as_str()?.to_string(), option["value"].clone()))
            })
            .collect();
        let chosen = descriptors(options, &selections);
        let raw = |id: &str| {
            selections
                .iter()
                .find(|(option, _)| option == id)
                .map(|(_, value)| value)
        };
        let raw_effort = raw("effort").and_then(Value::as_str);
        let resolved = match entry {
            None => raw_effort
                .map(str::trim)
                .filter(|effort| EFFORT_LEVELS.contains(effort))
                .map(String::from),
            Some(_) => {
                let selected: Vec<(String, Value)> = raw_effort
                    .filter(|effort| !effort.is_empty())
                    .map(|effort| ("effort".to_string(), json!(effort)))
                    .into_iter()
                    .collect();
                current_text(&descriptors(options, &selected), "effort")
            }
        };
        let effort = resolved.and_then(|effort| {
            let map = entry.and_then(|entry| entry.runtime["effortMap"].as_object());
            match map.and_then(|map| map.get(&effort)) {
                Some(mapped) => mapped.as_str().map(String::from),
                None => Some(effort),
            }
        });
        let supports = |id: &str| {
            chosen
                .iter()
                .any(|option| option["type"] == "boolean" && id_of(option) == id)
        };
        let mut settings = Map::new();
        if (entry.is_none() || supports("thinking"))
            && let Some(Value::Bool(thinking)) = raw("thinking")
        {
            settings.insert("alwaysThinkingEnabled".into(), json!(thinking));
        }
        if supports("fastMode") {
            let fast = raw("fastMode").and_then(Value::as_bool).unwrap_or(false);
            settings.insert("fastMode".into(), json!(fast));
        }
        if let Some(Value::Bool(ultracode)) =
            descriptor(&chosen, "ultracode").map(|option| &option["currentValue"])
        {
            settings.insert("ultracode".into(), json!(ultracode));
        }
        let mut api_model_id = entry.map_or_else(
            || name.to_string(),
            |entry| {
                entry
                    .api_model
                    .clone()
                    .unwrap_or_else(|| entry.slug.clone())
            },
        );
        if let Some(suffixes) = entry.and_then(|entry| entry.runtime["modelSuffixes"].as_object()) {
            for (option, by_value) in suffixes {
                if let Some(suffix) = current_text(&chosen, option)
                    .and_then(|value| by_value[value.as_str()].as_str().map(String::from))
                    && !suffix.is_empty()
                {
                    api_model_id.push_str(&suffix);
                    break;
                }
            }
        }
        let prompt_effort = raw_effort
            .map(str::trim)
            .filter(|effort| !effort.is_empty())
            .filter(|effort| {
                options.iter().any(|option| {
                    option["promptInjectedValues"]
                        .as_array()
                        .is_some_and(|values| values.iter().any(|value| value == *effort))
                })
            })
            .map(String::from);
        // An alias the catalog routes a built-in model to is Claude Code's own.
        let pinned_alias = (FAMILY_ALIASES.contains(&api_model_id.as_str())
            && self.slug(name) == api_model_id)
            .then(|| api_model_id.clone());
        CompiledModel {
            api_model_id,
            effort,
            prompt_effort,
            settings,
            pinned_alias,
        }
    }

    /// `resolveClaudeCatalogContextWindowTokens`.
    pub fn context_window(&self, selection: &Value) -> Option<i64> {
        let entry = self.find(selection["model"].as_str().unwrap_or_default())?;
        if let Some(fixed) = entry.runtime["fixedContextWindowTokens"]
            .as_i64()
            .filter(|tokens| *tokens > 0)
        {
            return Some(fixed);
        }
        let selected: Vec<(String, Value)> = selection["options"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|option| option["id"] == "contextWindow" && option["value"].is_string())
            .map(|option| ("contextWindow".to_string(), option["value"].clone()))
            .collect();
        let window = current_text(&descriptors(&entry.options, &selected), "contextWindow")?;
        entry.runtime["contextWindowTokens"][window.as_str()].as_i64()
    }

    /// Every built-in model's slug and aliases, for checking against Node.
    pub fn names(&self) -> Vec<String> {
        self.models
            .iter()
            .filter(|model| !model.custom)
            .flat_map(|model| std::iter::once(&model.slug).chain(&model.aliases))
            .cloned()
            .collect()
    }
}
