//! `tools.list`: what a thread's sessions get, for Settings to show
//! (`listAgentTools`). Skills come from the providers' own scans.

use std::{cmp::Ordering, collections::BTreeSet};

use ocean_providers::claude_skills::{self, Search};
use rusqlite::OptionalExtension;
use serde_json::{Map, Value, json};

use super::access;
use crate::{chat, settings_write, state::AppState, storage::Store};

/// Node's `localeCompare` for names: punctuation before digits before letters,
/// case only where nothing else differs.
fn name_order(left: &str, right: &str) -> Ordering {
    let rank = |character: char| {
        let punctuation = "_-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$";
        match punctuation.find(character) {
            Some(at) => (0, at as u32),
            None if character.is_numeric() => (1, character as u32),
            None => (
                2,
                u32::from(character.to_lowercase().next().unwrap_or(character)),
            ),
        }
    };
    left.chars()
        .map(rank)
        .cmp(right.chars().map(rank))
        .then_with(|| right.cmp(left))
}

/// The command line or URL, never a secret.
fn summary(transport: &Value) -> String {
    if transport["type"] != "stdio" {
        return transport["url"].as_str().unwrap_or_default().to_string();
    }
    std::iter::once(&transport["command"])
        .chain(transport["args"].as_array().into_iter().flatten())
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join(" ")
}

fn disabled(skills: &[String], name: &str) -> bool {
    let name = name.to_lowercase();
    skills.iter().any(|one| one.to_lowercase() == name)
}

fn read_error(thread_id: &str) -> Value {
    json!({
        "_tag": "AgentToolsListError",
        "message": format!("Couldn't read thread {thread_id}."),
        "cause": {
            "name": "OrchestratorProjectionError",
            "message": format!("Failed to load orchestration projection for thread {thread_id}."),
            "cause": {
                "name": "ProjectionStoreThreadNotFoundError",
                "message": format!("No orchestration projection exists for thread {thread_id}."),
            },
        },
    })
}

/// An id that is there and is no id: Node's decoder refuses the request.
pub(crate) fn invalid(payload: &Value) -> bool {
    ["threadId", "projectId"].iter().any(|key| {
        payload
            .get(key)
            .is_some_and(|id| id.as_str().is_none_or(|id| id.trim().is_empty()))
    })
}

/// The thread's own record, archived or not.
fn thread(state: &AppState, thread_id: &str) -> Result<Value, Value> {
    let found = state.chat.as_ref().and_then(|chat| {
        let id = thread_id.to_string();
        chat.writer
            .run(move |conn| {
                conn.query_row(
                    "SELECT payload_json FROM orchestration_v2_projection_threads
                     WHERE thread_id = ?1 AND deleted_at IS NULL",
                    [id],
                    |row| row.get::<_, String>(0),
                )
                .optional()
            })
            .ok()?
            .ok()?
    });
    found
        .and_then(|payload| serde_json::from_str(&payload).ok())
        .ok_or_else(|| read_error(thread_id))
}

/// The Claude skills an agent in `folder` finds, or with none, the person's
/// own where Claude is installed. The provider check lists none.
fn claude_skills_in(state: &AppState, folder: Option<&str>, providers: &mut [Value]) {
    let settings = state.settings.snapshot().settings;
    let host: std::collections::BTreeMap<String, String> = std::env::vars().collect();
    let home = host
        .get(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .cloned()
        .unwrap_or_default();
    for instance in chat::instances(&settings) {
        if instance.driver != "claudeAgent" || !instance.enabled {
            continue;
        }
        let Some(provider) = providers
            .iter_mut()
            .find(|provider| provider["instanceId"] == instance.id.as_str())
        else {
            continue;
        };
        if folder.is_none() && provider["installed"] != true {
            continue;
        }
        let mut environment = host.clone();
        for (name, value) in &instance.environment {
            if let Some(value) = value {
                environment.insert(name.clone(), value.clone());
            }
        }
        let found = claude_skills::discover(Search {
            home_path: &instance.home_path,
            launch_args: &instance.launch_args,
            cwd: folder,
            environment: &environment,
            home: &home,
        });
        provider["skills"] = found
            .into_iter()
            .map(|skill| {
                let mut listed = json!({ "name": skill.name, "enabled": skill.enabled });
                if let Some(description) = skill.description {
                    listed["description"] = json!(description);
                }
                listed
            })
            .collect();
    }
}

/// Scans `cwd` across every enabled provider instance, matching Node's
/// `tools.list` (`apps/server/src/ws.ts`).
fn scan_folder(state: &AppState, cwd: &str) {
    let Some(registry) = state.providers.as_ref() else {
        return;
    };
    let enabled: Vec<String> = registry
        .list()
        .into_iter()
        .filter(|provider| provider["enabled"] == true)
        .filter_map(|provider| provider["instanceId"].as_str().map(str::to_string))
        .collect();
    if enabled.is_empty() {
        return;
    }
    let scan_cwd = crate::project_files::workspace_scan_directory(state, cwd);
    let registry = std::sync::Arc::clone(registry);
    let cwd = cwd.to_string();
    tokio::runtime::Handle::current().block_on(async move {
        let mut tasks = tokio::task::JoinSet::new();
        for instance_id in enabled {
            let registry = std::sync::Arc::clone(&registry);
            let cwd = cwd.clone();
            let scan_cwd = scan_cwd.clone();
            tasks.spawn(async move {
                registry
                    .scan_folder(&instance_id, &cwd, &scan_cwd, false)
                    .await;
            });
        }
        while tasks.join_next().await.is_some() {}
    });
}

pub(crate) fn answer(state: &AppState, payload: &Value) -> Result<Value, Value> {
    let thread = payload["threadId"]
        .as_str()
        .map(|id| thread(state, id))
        .transpose()?;
    let project_id = thread
        .as_ref()
        .map_or_else(|| &payload["projectId"], |thread| &thread["projectId"])
        .as_str();
    // Claude scans skills per folder: the thread's worktree or project root.
    let folder = thread
        .as_ref()
        .and_then(|thread| thread["worktreePath"].as_str())
        .map(String::from)
        .or_else(|| {
            let project_id = project_id?;
            let store = Store::open(state.db_path.as_deref()?).ok()?;
            store
                .read_projects()
                .ok()?
                .into_iter()
                .find(|project| project["id"] == project_id)?["workspaceRoot"]
                .as_str()
                .map(String::from)
        });

    let saved = state.settings.snapshot().settings;
    let root: Map<String, Value> = saved.as_object().cloned().unwrap_or_default();
    let setting = |key: &str| settings_write::effective(&root, key);
    let project = project_id
        .map(|id| setting("projectSettingsOverrides")[id].clone())
        .unwrap_or_default();
    let overrides = thread
        .as_ref()
        .map(|thread| thread["toolOverrides"].clone())
        .unwrap_or_default();

    let configured = access::project_servers(&setting("mcpServers"), &project);
    let mut effective = configured.clone();
    access::switch_servers(&mut effective, &overrides);
    let mut servers: Vec<(String, Value)> = configured
        .iter()
        .map(|(name, server)| {
            let own = project["mcpServers"][name.as_str()]
                .get("transport")
                .is_some();
            let listed = json!({
                "name": name,
                "summary": summary(&server["transport"]),
                "definedBy": if own { "project" } else { "settings" },
                "settingsEnabled": server["enabled"] != false,
                "enabled": effective[name]["enabled"] != false,
            });
            (name.clone(), listed)
        })
        .collect();
    servers.sort_by(|left, right| name_order(&left.0, &right.0));

    let project_skills = access::project_skills(&setting("disabledSkills"), &project);
    let thread_skills = access::switched_skills(project_skills.clone(), &overrides);

    if let Some(cwd) = folder.as_deref() {
        scan_folder(state, cwd);
    }
    let mut providers = state
        .providers
        .as_ref()
        .map(|registry| registry.list())
        .unwrap_or_default();
    claude_skills_in(state, folder.as_deref(), &mut providers);
    // By lower-case name: the first spelling and description are kept.
    let mut skills: Vec<(String, Value)> = Vec::new();
    let mut seen = BTreeSet::new();
    for provider in &providers {
        let scanned = provider["workspaceSnapshots"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|snapshot| snapshot["cwd"].as_str() == folder.as_deref())
            .map_or(&provider["skills"], |snapshot| &snapshot["skills"]);
        for skill in scanned.as_array().into_iter().flatten() {
            let Some(name) = skill["name"].as_str() else {
                continue;
            };
            if skill["enabled"] == false {
                continue;
            }
            let key = name.to_lowercase();
            if seen.insert(key.clone()) {
                let mut entry = json!({
                    "name": name,
                    "providers": [],
                    "settingsEnabled": !disabled(&project_skills, name),
                    "enabled": !disabled(&thread_skills, name),
                });
                if let Some(description) = skill["description"].as_str() {
                    entry["description"] = json!(description);
                }
                skills.push((key.clone(), entry));
            }
            let instance = &provider["instanceId"];
            if let Some(providers) = skills
                .iter_mut()
                .find(|(known, _)| *known == key)
                .and_then(|(_, entry)| entry["providers"].as_array_mut())
                && !providers.contains(instance)
            {
                providers.push(instance.clone());
            }
        }
    }
    skills.sort_by(|left, right| {
        name_order(
            left.1["name"].as_str().unwrap_or_default(),
            right.1["name"].as_str().unwrap_or_default(),
        )
    });
    Ok(json!({
        "mcpServers": servers.into_iter().map(|(_, server)| server).collect::<Vec<_>>(),
        "skills": skills.into_iter().map(|(_, skill)| skill).collect::<Vec<_>>(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_ordered_as_people_read_them() {
        let mut names = vec!["beta", "Alpha", "alpha", "a-b", "a_b", "a1", "ab"];
        names.sort_by(|left, right| name_order(left, right));
        assert_eq!(names, ["a_b", "a-b", "a1", "ab", "alpha", "Alpha", "beta"]);
    }
}
