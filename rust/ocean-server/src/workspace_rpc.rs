//! `workspace.listFolders` and `workspace.scanFolders`, as Node's
//! `WorkspaceFolders` answers them.

use std::path::Path;

use serde_json::{Value, json};

use crate::{
    asset_links::expand_home, node_paths, project_files::git, state::AppState, storage::Store,
    workspace_folders,
};

pub(crate) fn is_method(tag: &str) -> bool {
    matches!(tag, "workspace.listFolders" | "workspace.scanFolders")
}

/// A request outside the contract, which Node answers with a defect.
pub(crate) fn accepts(tag: &str, payload: &Value) -> bool {
    let key = match tag {
        "workspace.listFolders" => "projectId",
        _ => "workspaceRoot",
    };
    payload[key]
        .as_str()
        .is_some_and(|text| !text.trim().is_empty())
}

pub(crate) fn answer(state: &AppState, tag: &str, payload: &Value) -> Result<Value, Value> {
    match tag {
        "workspace.listFolders" => list(state, payload["projectId"].as_str().unwrap_or_default()),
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
