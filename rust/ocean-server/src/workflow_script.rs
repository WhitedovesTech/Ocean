//! `orchestration.getWorkflowScript`: the script a Claude workflow ran, read
//! only from inside Claude's own `projects` folder.

use std::{
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};

use serde_json::{Value, json};

use crate::node_paths;

const BYTE_CAP: u64 = 256 * 1024;

fn refused(reason: &str, path: &str) -> Value {
    json!({
        "_tag": "OrchestrationGetWorkflowScriptError",
        "reason": reason,
        "scriptPath": path,
    })
}

fn home() -> Option<PathBuf> {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from)
}

fn real(path: &Path) -> Option<PathBuf> {
    node_paths::real_path(path).ok().flatten()
}

fn is_script(path: &Path) -> bool {
    path.extension().is_some_and(|extension| extension == "js")
}

pub(crate) fn read(payload: &Value) -> Result<Value, Value> {
    let asked = payload["scriptPath"].as_str().unwrap_or_default();
    let path = Path::new(asked);
    if !(path.has_root() && is_script(path)) {
        return Err(refused("invalid-path", asked));
    }
    let root = home()
        .and_then(|home| real(&home.join(".claude").join("projects")))
        .ok_or_else(|| refused("root-unavailable", asked))?;
    // The file itself is resolved: a folder inside can still hold a link out.
    let resolved = real(path).ok_or_else(|| refused("not-found", asked))?;
    let shown = resolved.to_string_lossy().into_owned();
    if !resolved.starts_with(&root) {
        return Err(refused("outside-root", &shown));
    }
    if !is_script(&resolved) {
        return Err(refused("not-js", &shown));
    }
    let failed = |_| refused("read-failed", &shown);
    let file = File::open(&resolved).map_err(failed)?;
    let metadata = file.metadata().map_err(failed)?;
    if !metadata.is_file() {
        return Err(refused("not-regular-file", &shown));
    }
    let mut bytes = Vec::new();
    file.take(BYTE_CAP)
        .read_to_end(&mut bytes)
        .map_err(failed)?;
    let truncated = metadata.len() > BYTE_CAP;
    // A character the cap split is held back rather than shown broken.
    let split =
        truncated && std::str::from_utf8(&bytes).is_err_and(|error| error.error_len().is_none());
    if split && let Err(error) = std::str::from_utf8(&bytes) {
        bytes.truncate(error.valid_up_to());
    }
    Ok(json!({
        "scriptPath": shown,
        "contents": String::from_utf8_lossy(&bytes),
        "truncated": truncated,
    }))
}
