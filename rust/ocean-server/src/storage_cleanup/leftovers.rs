//! Git deletes a checkout before its metadata under `<repository>/.git/worktrees`.
//! When the metadata then cannot be deleted no sweep would find it, so it is
//! written down here and retried until it is gone.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use serde_json::{Value, json};

use super::real;
use crate::state::AppState;

fn file(state: &AppState) -> Option<PathBuf> {
    Some(
        state
            .settings
            .state_dir()?
            .join("storage-cleanup-leftovers.json"),
    )
}

/// Only a missing file is empty: an unreadable one may hold records.
fn read(path: &Path) -> Result<Vec<Value>, String> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.to_string()),
    };
    let records: Vec<Value> = serde_json::from_str(&text).map_err(|error| error.to_string())?;
    let whole = records
        .iter()
        .all(|record| record["adminDir"].is_string() && record["entry"].is_object());
    whole
        .then_some(records)
        .ok_or_else(|| "a leftover record is incomplete".to_string())
}

fn write(path: &Path, records: &[Value]) -> Result<(), String> {
    let failed = |error: io::Error| error.to_string();
    if records.is_empty() {
        return match fs::remove_file(path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(failed(error)),
            _ => Ok(()),
        };
    }
    let text = serde_json::to_string_pretty(records).map_err(|error| error.to_string())?;
    let partial = path.with_extension("json.tmp");
    fs::write(&partial, format!("{text}\n"))
        .and_then(|()| fs::rename(&partial, path))
        .map_err(failed)
}

/// Records metadata whose checkout is gone. A refused removal keeps its
/// checkout, and the next sweep looks at that again.
pub(super) fn note(state: &AppState, admin: &str, entry: &Value) {
    let under_worktrees = Path::new(admin)
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|name| name == "worktrees");
    let (Some(path), Some(checkout)) = (file(state), entry["path"].as_str()) else {
        return;
    };
    if !under_worktrees
        || Path::new(checkout).try_exists().unwrap_or(true)
        || !Path::new(admin).try_exists().unwrap_or(true)
    {
        return;
    }
    let written = read(&path).and_then(|mut records| {
        records.retain(|record| record["adminDir"] != admin);
        records.push(json!({ "adminDir": admin, "entry": entry }));
        write(&path, &records)
    });
    if let Err(error) = written {
        eprintln!("storage cleanup could not record leftover git metadata: {error}");
    }
}

fn remove(admin: &str) -> Result<bool, String> {
    match fs::symlink_metadata(Path::new(admin).join("locked")) {
        Ok(_) => return Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.to_string()),
    }
    // Pruning by hand frees the name, and a worktree made since may have it.
    let pointed = match fs::read_to_string(Path::new(admin).join("gitdir")) {
        Ok(gitdir) => Some(ocean_git::worktrees::resolve_path(admin, gitdir.trim())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.to_string()),
    };
    if let Some(git_file) = pointed
        && Path::new(&git_file)
            .try_exists()
            .map_err(|e| e.to_string())?
    {
        let checkout = Path::new(&git_file).parent().ok_or("no checkout folder")?;
        let current = ocean_git::cleanup::admin_dir(&checkout.to_string_lossy())?;
        let lost = || "could not resolve the metadata folder".to_string();
        if real(Path::new(&current)).ok_or_else(lost)? == real(Path::new(admin)).ok_or_else(lost)? {
            return Ok(false);
        }
    }
    fs::remove_dir_all(admin).map_err(|error| error.to_string())?;
    Ok(true)
}

fn outcome(entry: &Value, outcome: &str, reason: String) -> Value {
    let mut entry = entry.clone();
    entry["outcome"] = json!(outcome);
    entry["reason"] = json!(reason);
    entry
}

/// Tries each record again.
pub(super) fn retry(state: &AppState, entries: &mut Vec<Value>) {
    let Some(path) = file(state) else {
        return;
    };
    let records = match read(&path) {
        Ok(records) => records,
        Err(error) => {
            entries.push(json!({
                "kind": "worktree",
                "outcome": "failed",
                "reason": format!("Could not read the record of leftover git metadata: {error}"),
                "path": path, "projectPath": null, "threadId": null,
                "threadTitle": null, "bytes": null, "files": null,
            }));
            return;
        }
    };
    let mut remaining = Vec::new();
    for record in &records {
        let admin = record["adminDir"].as_str().unwrap_or_default();
        if !Path::new(admin).try_exists().unwrap_or(true) {
            continue;
        }
        match remove(admin) {
            Ok(true) => entries.push(outcome(
                &record["entry"],
                "removed",
                "Deleted git metadata an earlier cleanup left behind".into(),
            )),
            Ok(false) => {}
            Err(error) => {
                remaining.push(record.clone());
                entries.push(outcome(
                    &record["entry"],
                    "failed",
                    format!("Git metadata at {admin} could not be deleted: {error}"),
                ));
            }
        }
    }
    if remaining.len() != records.len()
        && let Err(error) = write(&path, &remaining)
    {
        eprintln!("storage cleanup could not update leftover git metadata: {error}");
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn remove_refuses_locked_admin_dir() {
        let dir = std::env::temp_dir().join(format!(
            "ocean-leftover-lock-test-{}",
            ocean_providers::live::random_uuid()
        ));
        let admin = dir.join("worktrees").join("wt1");
        fs::create_dir_all(&admin).unwrap();
        fs::write(
            admin.join("gitdir"),
            dir.join("missing/.git").to_string_lossy().as_bytes(),
        )
        .unwrap();
        fs::write(admin.join("locked"), "user lock").unwrap();
        let removed = remove(&admin.to_string_lossy()).unwrap();
        let exists = admin.exists();
        let _ = fs::remove_dir_all(&dir);
        assert!(!removed, "locked worktree admin dir must not be removed");
        assert!(exists, "locked worktree admin dir must remain on disk");
    }
}
