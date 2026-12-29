//! The one-time move of the old per-project database columns and settings maps
//! into `projectSettingsOverrides`, as Node's `foldLegacyProjectSettings` does
//! when it loads settings.

use std::path::Path;

use serde_json::{Map, Value, json};

use crate::settings::SettingsStore;

type Object = Map<String, Value>;

struct Row {
    project: String,
    model: Option<String>,
    env_mode: Option<String>,
    auto_pull: i64,
    scripts: String,
}

const MAPS: [(&str, &str); 3] = [
    (
        "projectAgentBrowserAccessOverrides",
        "enableAgentBrowserAccess",
    ),
    ("projectAutoPullOverrides", "defaultAutoPull"),
    ("projectScriptOverrides", "defaultProjectScripts"),
];

/// Node's `ModelSelection`: `None` when the stored text is not one.
fn model_selection(text: &str) -> Option<Value> {
    let raw: Value = serde_json::from_str(text).ok()?;
    let word = |value: &Value| {
        value
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let instance = match raw.get("instanceId") {
        Some(instance) => word(instance),
        None => raw["provider"]
            .as_str()
            .and_then(|_| word(&raw["provider"])),
    }?;
    let mut selection = json!({ "instanceId": instance, "model": word(&raw["model"])? });
    match &raw["options"] {
        Value::Null => {}
        Value::Array(options) => {
            if !options.iter().all(|option| {
                word(&option["id"]).is_some()
                    && (option["value"].is_boolean() || word(&option["value"]).is_some())
            }) {
                return None;
            }
            selection["options"] = raw["options"].clone();
        }
        // The old object form becomes a list.
        Value::Object(options) => {
            let list: Vec<Value> = options
                .iter()
                .filter(|(id, _)| !id.trim().is_empty())
                .filter_map(|(id, value)| {
                    let value = match value {
                        Value::Bool(_) => value.clone(),
                        _ => Value::String(word(value)?),
                    };
                    Some(json!({ "id": id.trim(), "value": value }))
                })
                .collect();
            selection["options"] = Value::Array(list);
        }
        _ => return None,
    }
    Some(selection)
}

/// Node's `ProjectScripts`: a list with one bad script decodes to nothing.
fn scripts(text: &str) -> Option<Vec<Value>> {
    let list: Vec<Value> = serde_json::from_str(text).ok()?;
    let named = |script: &Value, key: &str| {
        script[key]
            .as_str()
            .is_some_and(|value| !value.trim().is_empty())
    };
    let valid = |script: &Value| {
        let optional_flag = |key: &str| script.get(key).is_none_or(|value| value.is_boolean());
        named(script, "id")
            && named(script, "name")
            && named(script, "command")
            && matches!(
                script["icon"].as_str(),
                Some("play" | "test" | "lint" | "configure" | "build" | "debug")
            )
            && script["runOnWorktreeCreate"].is_boolean()
            && ["runOnSettle", "stopOnSettle", "async", "autoOpenPreview"]
                .iter()
                .all(|key| optional_flag(key))
            && script
                .get("previewUrl")
                .is_none_or(|_| named(script, "previewUrl"))
    };
    list.iter().all(valid).then_some(list)
}

fn rows(database: &Path) -> rusqlite::Result<Vec<Row>> {
    let conn = rusqlite::Connection::open_with_flags(
        database,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    conn.prepare(
        "SELECT project_id, default_model_selection_json, default_thread_env_mode,
                auto_pull, scripts_json
         FROM projection_projects WHERE deleted_at IS NULL",
    )?
    .query_map([], |row| {
        Ok(Row {
            project: row.get(0)?,
            model: row.get(1)?,
            env_mode: row.get(2)?,
            auto_pull: row.get(3)?,
            scripts: row.get(4)?,
        })
    })?
    .collect()
}

fn object(value: Option<&Value>) -> Object {
    value
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

fn set(entries: &mut Object, project: &str, key: &str, value: Value) {
    let entry = entries
        .entry(project.to_string())
        .or_insert_with(|| json!({}));
    if let Some(entry) = entry.as_object_mut()
        && !entry.contains_key(key)
    {
        entry.insert(key.to_string(), value);
    }
}

fn fold(settings: &mut Object, rows: &[Row]) {
    if settings.get("projectSettingsFolded") == Some(&Value::Bool(true)) {
        return;
    }
    let maps: Vec<Object> = MAPS
        .iter()
        .map(|(map, _)| object(settings.get(*map)))
        .collect();
    if rows.is_empty() && maps.iter().all(Object::is_empty) {
        return;
    }
    let mut entries = object(settings.get("projectSettingsOverrides"));
    for (map, key) in [(0, MAPS[0].1), (1, MAPS[1].1)] {
        for (project, value) in &maps[map] {
            set(&mut entries, project, key, value.clone());
        }
    }
    // A stored null resets to the machine's scripts, so the project's own
    // must not come back.
    let mut reset = Vec::new();
    for (project, value) in &maps[2] {
        if value.is_null() {
            reset.push(project.clone());
        } else {
            set(&mut entries, project, MAPS[2].1, value.clone());
        }
    }
    for row in rows {
        if let Some(model) = row.model.as_deref().and_then(model_selection) {
            set(&mut entries, &row.project, "defaultModelSelection", model);
        }
        if let Some(mode @ ("local" | "worktree")) = row.env_mode.as_deref() {
            set(
                &mut entries,
                &row.project,
                "defaultThreadEnvMode",
                json!(mode),
            );
        }
        if row.auto_pull == 1 {
            set(&mut entries, &row.project, "defaultAutoPull", json!(true));
        }
        if let Some(list) = scripts(&row.scripts)
            && !list.is_empty()
            && !reset.contains(&row.project)
        {
            set(
                &mut entries,
                &row.project,
                "defaultProjectScripts",
                Value::Array(list),
            );
        }
    }
    entries.retain(|_, entry| entry.as_object().is_some_and(|entry| !entry.is_empty()));
    for (map, key) in MAPS {
        let values: Object = entries
            .iter()
            .filter_map(|(project, entry)| Some((project.clone(), entry.get(key)?.clone())))
            .collect();
        if values.is_empty() {
            settings.remove(map);
        } else {
            settings.insert(map.to_string(), Value::Object(values));
        }
    }
    if entries.is_empty() {
        settings.remove("projectSettingsOverrides");
    } else {
        settings.insert(
            "projectSettingsOverrides".to_string(),
            Value::Object(entries),
        );
    }
    settings.insert("projectSettingsFolded".to_string(), json!(true));
}

/// Folds the database's old project columns into `settings.json` once. A
/// database without them, or a settings file that cannot be read, is left.
pub fn fold_legacy_projects(settings: &SettingsStore, database: &Path) {
    let held = settings.snapshot().settings;
    if held["projectSettingsFolded"] == true {
        return;
    }
    let Ok(rows) = rows(database) else {
        return;
    };
    let pending = !rows.is_empty()
        || MAPS
            .iter()
            .any(|(map, _)| held[*map].as_object().is_some_and(|map| !map.is_empty()));
    if !pending {
        return;
    }
    if let Err(error) = settings.edit_settings(|root| fold(root, &rows)) {
        eprintln!("warning: project settings were not moved into settings.json: {error}");
    }
}
