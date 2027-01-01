//! `workspace.listFolders`, `workspace.scanFolders`, `workspace.taskFolder`,
//! `workspace.addTaskFolderRepository`, `workspace.layoutCommands`, and
//! `workspace.approveLayoutCommands`, as Node's `WorkspaceFolders` and
//! `TaskFolders` answer them.

use std::path::Path;

use serde_json::{Value, json};

use crate::{
    asset_links::expand_home, node_paths, project_files::git, state::AppState, storage::Store,
    task_folders, workspace_folders,
};

const LAYOUT_COMMAND_MAX_LENGTH: usize = 4_096;

pub(crate) fn is_method(tag: &str) -> bool {
    matches!(
        tag,
        "workspace.listFolders"
            | "workspace.scanFolders"
            | "workspace.taskFolder"
            | "workspace.addTaskFolderRepository"
            | "workspace.layoutCommands"
            | "workspace.approveLayoutCommands"
    )
}

fn non_blank(value: &Value) -> bool {
    value.as_str().is_some_and(|text| !text.trim().is_empty())
}

fn valid_approvals(value: &Value) -> bool {
    value.as_array().is_some_and(|items| {
        items.iter().all(|item| {
            let kind_ok = matches!(item["kind"].as_str(), Some("create" | "remove"));
            let command_ok = match &item["command"] {
                Value::Null => true,
                Value::String(text) => text.encode_utf16().count() <= LAYOUT_COMMAND_MAX_LENGTH,
                _ => false,
            };
            kind_ok && command_ok
        })
    })
}

/// A request outside the contract, which Node answers with a defect.
pub(crate) fn accepts(tag: &str, payload: &Value) -> bool {
    match tag {
        "workspace.listFolders" | "workspace.layoutCommands" => non_blank(&payload["projectId"]),
        "workspace.approveLayoutCommands" => {
            non_blank(&payload["projectId"]) && valid_approvals(&payload["approvals"])
        }
        "workspace.taskFolder" => non_blank(&payload["worktreePath"]),
        "workspace.addTaskFolderRepository" => {
            non_blank(&payload["threadId"]) && non_blank(&payload["repositoryPath"])
        }
        _ => non_blank(&payload["workspaceRoot"]),
    }
}

pub(crate) fn answer(state: &AppState, tag: &str, payload: &Value) -> Result<Value, Value> {
    match tag {
        "workspace.listFolders" => list(state, payload["projectId"].as_str().unwrap_or_default()),
        "workspace.layoutCommands" => task_folders::layout_commands(
            state,
            payload["projectId"].as_str().unwrap_or_default().trim(),
        ),
        "workspace.approveLayoutCommands" => {
            let approvals: Vec<(String, Option<String>)> = payload["approvals"]
                .as_array()
                .map(|items| {
                    items
                        .iter()
                        .map(|item| {
                            (
                                item["kind"].as_str().unwrap_or_default().to_string(),
                                item["command"].as_str().map(str::to_string),
                            )
                        })
                        .collect()
                })
                .unwrap_or_default();
            task_folders::approve_layout_commands(
                state,
                payload["projectId"].as_str().unwrap_or_default().trim(),
                &approvals,
            )
        }
        "workspace.taskFolder" => task_folders::find(
            state,
            payload["worktreePath"].as_str().unwrap_or_default().trim(),
        ),
        "workspace.addTaskFolderRepository" => task_folders::add_repository(
            state,
            payload["threadId"].as_str().unwrap_or_default().trim(),
            payload["repositoryPath"]
                .as_str()
                .unwrap_or_default()
                .trim(),
            None,
        ),
        _ => scan(payload["workspaceRoot"].as_str().unwrap_or_default()),
    }
}

fn failed(operation: &str, detail: String) -> Value {
    json!({"_tag": "WorkspaceFoldersError", "operation": operation, "detail": detail})
}

fn scan(written: &str) -> Result<Value, Value> {
    let current = std::env::current_dir().unwrap_or_default();
    let root = node_paths::resolve(&current, &expand_home(written.trim()));
    workspace_folders::scan(&root)
        .ok_or_else(|| failed("scan", format!("Could not read {}.", root.display())))
}

fn list(state: &AppState, project: &str) -> Result<Value, Value> {
    let unread = || failed("list", "Failed to read project.".to_string());
    let db_path = state.db_path.as_deref().ok_or_else(unread)?;
    let projects = Store::open(db_path)
        .and_then(|store| store.read_projects())
        .map_err(|_| unread())?;
    let row = projects
        .iter()
        .find(|row| row["id"] == project)
        .ok_or_else(|| failed("list", format!("Project {project} was not found.")))?;
    let tracked = row["trackedFolders"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let root = Path::new(row["workspaceRoot"].as_str().unwrap_or_default());
    let folders: Vec<Value> = workspace_folders::merge(workspace_folders::discover(root), &tracked)
        .into_iter()
        .map(classified)
        .collect();
    Ok(json!({"folders": folders}))
}

fn classified(mut folder: Value) -> Value {
    let path = folder["path"].as_str().unwrap_or_default().to_string();
    let path = Path::new(&path);
    if path.join(".git").exists() {
        folder["state"] = "git".into();
        // With `--quiet`, a HEAD with no commit exits 1; a broken repository 128.
        let head = [
            "-c",
            "core.fsmonitor=false",
            "rev-parse",
            "--verify",
            "--quiet",
            "HEAD^{commit}",
        ];
        if matches!(git(path, &head, None, 4096), Some((1, _))) {
            folder["hasCommits"] = false.into();
        }
    } else {
        folder["state"] = if path.exists() { "plain" } else { "missing" }.into();
    }
    folder
}
