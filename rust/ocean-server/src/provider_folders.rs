//! What clients that load folders on demand are sent of a provider's row: the
//! one folder they asked about, and only names of the machine's catalog.

use std::collections::HashSet;

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

fn items(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

/// The machine catalog's command names and skills without their descriptions.
fn names(provider: &Value) -> (Value, Value) {
    let commands = items(&provider["slashCommands"])
        .map(|command| json!({ "name": command["name"] }))
        .collect();
    let skills = items(&provider["skills"])
        .map(|skill| {
            let mut kept = skill.clone();
            if let Some(fields) = kept.as_object_mut() {
                fields.shift_remove("description");
                fields.shift_remove("shortDescription");
            }
            kept
        })
        .collect();
    (Value::Array(commands), Value::Array(skills))
}

/// Changes when the full catalog does, so a client knows to fetch it again.
fn digest(provider: &Value) -> String {
    let catalog = json!([provider["slashCommands"], provider["skills"]]).to_string();
    Sha256::digest(catalog.as_bytes())
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// `withoutWorkspaceSnapshots`. `catalogs` names the instances whose catalog
/// the client fetches by folder.
pub(crate) fn stripped(
    providers: Vec<Value>,
    catalogs: &HashSet<String>,
    digests: bool,
) -> Vec<Value> {
    providers
        .into_iter()
        .map(|mut provider| {
            let by_folder = provider["instanceId"]
                .as_str()
                .is_some_and(|id| catalogs.contains(id));
            if let Some(row) = provider.as_object_mut() {
                row.shift_remove("workspaceSnapshots");
            }
            if by_folder {
                let hash = digests.then(|| digest(&provider));
                let (commands, skills) = names(&provider);
                match hash {
                    // Compaction is offered before the catalog is loaded.
                    Some(hash) => {
                        provider["slashCommands"] = items(&commands)
                            .filter(|command| command["name"] == "compact")
                            .cloned()
                            .collect();
                        provider["skills"] = json!([]);
                        provider["catalogDigest"] = json!(hash);
                    }
                    None => {
                        provider["slashCommands"] = commands;
                        provider["skills"] = skills;
                    }
                }
            }
            provider
        })
        .collect()
}

/// The reply to a request for one folder.
pub(crate) fn reply(
    providers: Vec<Value>,
    instance: &str,
    cwd: &str,
    catalogs: bool,
    machine_catalog: bool,
) -> Vec<Value> {
    providers
        .into_iter()
        .filter(|provider| provider["instanceId"] == instance)
        .map(|provider| {
            let mut folders: Vec<Value> = items(&provider["workspaceSnapshots"])
                .filter(|folder| folder["cwd"] == cwd)
                .cloned()
                .collect();
            if folders.is_empty() && catalogs {
                folders.push(json!({
                    "cwd": cwd,
                    "checkedAt": provider["checkedAt"],
                    "slashCommands": provider["slashCommands"],
                    "slashCommandsPending": true,
                    "skills": provider["skills"],
                }));
            }
            let catalog = machine_catalog.then(|| (names(&provider), digest(&provider)));
            let mut row: Map<String, Value> = provider.as_object().cloned().unwrap_or_default();
            // Callers read only the folder; the config stream carries the rest.
            row.insert("models".into(), json!([]));
            row.insert("slashCommands".into(), json!([]));
            row.insert("skills".into(), json!([]));
            if let Some(((commands, skills), hash)) = catalog {
                row.insert("slashCommands".into(), commands);
                row.insert("skills".into(), skills);
                row.insert("catalogDigest".into(), json!(hash));
            }
            row.insert("workspaceSnapshots".into(), Value::Array(folders));
            Value::Object(row)
        })
        .collect()
}
