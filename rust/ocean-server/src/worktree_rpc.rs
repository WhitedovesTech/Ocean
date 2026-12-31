//! `vcs.createWorktree` and `vcs.removeWorktree`, with the guards Node runs
//! before it removes one (`workspace/TaskFolders.ts`).

use std::{collections::HashMap, path::Path};

use ocean_git::worktrees::{self, CreateWorktree, Progress};
use serde_json::{Value, json};

use crate::task_folders::ProjectCommandsPermission;
use crate::{
    git::GitRefusal, path_safety, project_file, project_files::default_worktrees_folder,
    state::AppState,
};

fn invalid(name: &str) -> GitRefusal {
    GitRefusal::Invalid(format!("Invalid Git request: {name}"))
}

/// A contract's non-blank string: trimmed, and not empty.
fn text<'a>(payload: &'a Value, name: &str) -> Result<&'a str, GitRefusal> {
    payload[name]
        .as_str()
        .map(|value| value.trim_matches(|c: char| c.is_ascii_whitespace()))
        .filter(|value| !value.is_empty() && !value.contains('\0'))
        .ok_or_else(|| invalid(name))
}

fn optional<'a>(payload: &'a Value, name: &str) -> Result<Option<&'a str>, GitRefusal> {
    if payload.get(name).is_none() {
        return Ok(None);
    }
    text(payload, name).map(Some)
}

fn failed(error: &ocean_git::refs::GitFailure) -> Value {
    let mut value = serde_json::to_value(error).unwrap_or(Value::Null);
    if let Some(object) = value.as_object_mut() {
        object.insert("_tag".into(), json!("GitCommandError"));
    }
    value
}

/// What a new worktree takes from the settings of the project at `cwd`.
pub(crate) struct Chosen {
    worktrees_directory: String,
    default_directory: String,
    submodules: Option<String>,
}

impl Chosen {
    pub(crate) fn read(state: &AppState, project_id: Option<&str>) -> Self {
        let settings = state.settings.snapshot().settings;
        let own = project_id
            .map(|id| &settings["projectSettingsOverrides"][id]["worktreeSubmodules"])
            .and_then(Value::as_str);
        let state_dir = state.settings.state_dir().unwrap_or_default();
        Self {
            worktrees_directory: settings["worktreesDirectory"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
            default_directory: default_worktrees_folder(&state_dir)
                .to_string_lossy()
                .into_owned(),
            submodules: own
                .or_else(|| settings["worktreeSubmodules"].as_str())
                .map(str::to_string),
        }
    }

    /// Fills the submodules of a checkout that was stopped before it had them.
    pub(crate) fn finish_submodules(&self, worktree: &str) {
        worktrees::update_submodules(
            worktree,
            self.submodules.as_deref(),
            &project_file::parse,
            None,
        );
    }

    /// Makes the worktree and records its base for `gh`.
    pub(crate) fn create(
        &self,
        cwd: &str,
        ref_name: &str,
        new_ref_name: Option<&str>,
        base_ref_name: Option<&str>,
        path: Option<&str>,
        progress: Option<&dyn Progress>,
    ) -> Result<worktrees::Created, ocean_git::refs::Failed> {
        let created = worktrees::create_worktree(
            &CreateWorktree {
                cwd,
                ref_name,
                new_ref_name,
                base_ref_name,
                path,
                worktrees_directory: &self.worktrees_directory,
                default_worktrees_directory: &self.default_directory,
                submodules: self.submodules.as_deref(),
                project_file: &project_file::parse,
            },
            progress,
        )?;
        if let (Some(branch), Some(_)) = (new_ref_name, base_ref_name) {
            worktrees::share_branch_base(cwd, branch);
        }
        Ok(created)
    }
}

/// The worktree settings of the project at `cwd`.
pub(crate) fn chosen(state: &AppState, cwd: &str) -> Chosen {
    Chosen::read(state, project_id_at(state, cwd).as_deref())
}

fn project_id_at(state: &AppState, cwd: &str) -> Option<String> {
    state.chat.as_ref()?.project_at(cwd)
}

/// Carries out one request. Blocking.
pub(crate) fn answer(state: &AppState, tag: &str, payload: &Value) -> Result<Value, GitRefusal> {
    let cwd = text(payload, "cwd")?;
    if tag == "vcs.createWorktree" {
        let ref_name = text(payload, "refName")?;
        let new_ref_name = optional(payload, "newRefName")?;
        let base_ref_name = optional(payload, "baseRefName")?;
        // Clients only get a managed folder; the contract requires the null.
        if payload.get("path") != Some(&Value::Null) {
            return Err(invalid("path"));
        }
        if state
            .chat
            .as_ref()
            .is_some_and(|chat| new_ref_name.is_some() && chat.has_repositories_at(cwd))
        {
            return Err(GitRefusal::Failed(json!({
                "_tag": "GitCommandError", "operation": "TaskFolders.create",
                "command": "git worktree add", "cwd": cwd,
                "detail": "Ocean cannot do this yet: a new worktree in a project with several repositories."
            })));
        }
        let chosen = Chosen::read(state, project_id_at(state, cwd).as_deref());
        ocean_git::refs::require_repository("GitWorkflowService.createWorktree", cwd)
            .map_err(|error| GitRefusal::Failed(failed(&error)))?;
        let created = chosen
            .create(cwd, ref_name, new_ref_name, base_ref_name, None, None)
            .map_err(|error| GitRefusal::Failed(failed(&error)))?;
        crate::git::refresh_status_detached(state, cwd);
        return Ok(json!({"worktree": {"path": created.path, "refName": created.ref_name}}));
    }
    let path = text(payload, "path")?;
    let force = match &payload["force"] {
        Value::Null if payload.get("force").is_none() => false,
        Value::Bool(force) => *force,
        _ => return Err(invalid("force")),
    };
    // Set by the server from the connection's scopes, never by the client.
    let permitted = payload["projectCommands"] == true;
    remove(state, cwd, path, force, permitted).map_err(GitRefusal::Failed)?;
    crate::git::refresh_local(path);
    Ok(Value::Null)
}

fn remove(
    state: &AppState,
    cwd: &str,
    path: &str,
    force: bool,
    project_commands: bool,
) -> Result<(), Value> {
    let kept = |detail: String| {
        json!({
            "_tag": "GitCommandError", "operation": "TaskFolders.remove",
            "command": "git worktree remove", "cwd": cwd, "detail": detail
        })
    };
    // As written and as resolved: a project can be added through a link into the worktree.
    let spellings = |value: &str| {
        let mut all = vec![value.to_string()];
        // Touching a network path signs in to its host, so it stays as written.
        if !path_safety::is_network_path(value)
            && let Ok(real) = path_safety::canonicalize_strip_verbatim(Path::new(value))
        {
            all.push(real.to_string_lossy().into_owned());
        }
        all
    };
    let target = ocean_git::worktrees::resolve_path(cwd, path);
    // A task folder takes its own lease, on its project folder.
    let _lease = state
        .db_path
        .as_deref()
        .and_then(|database| {
            crate::task_folder_store::find_containing(database, &target)
                .ok()
                .flatten()
        })
        .is_none()
        .then(|| crate::worktree_lease::hold_blocking(&target));
    let removed = spellings(&target);
    let database = state
        .db_path
        .as_deref()
        .ok_or_else(|| kept("Could not check which projects use the worktree".to_string()))?;
    let (projects, threads) = bound_folders(database)
        .map_err(|_| kept("Could not check which projects use the worktree".to_string()))?;
    for (title, root) in projects {
        let root = ocean_git::worktrees::resolve_path(&root, "");
        if spellings(&root).iter().any(|project| {
            removed
                .iter()
                .any(|removed| same_or_inside(removed, project))
        }) {
            return Err(kept(format!(
                "The worktree is still used by the project \"{title}\"."
            )));
        }
    }
    // Whether a thread's worktree lies in `target`, or it in one.
    let in_use = |threads: &[String], resolved: &mut HashMap<String, String>, target: &str| {
        let real = spellings(target).pop().unwrap_or_default();
        threads.iter().any(|bound| {
            // Touching a network path signs in to its host, so it stays as written.
            let bound_real = resolved.entry(bound.clone()).or_insert_with(|| {
                if path_safety::is_network_path(bound) {
                    bound.clone()
                } else {
                    spellings(bound).pop().unwrap_or_default()
                }
            });
            same_or_inside(target, bound) || same_or_inside(&real, bound_real)
        })
    };
    let permission = || {
        if project_commands {
            ProjectCommandsPermission::Permitted
        } else {
            ProjectCommandsPermission::RequestNotPermitted
        }
    };
    // Every checkout of a task folder, and no thread may have joined by the
    // time the project's own teardown is done.
    let unused = |paths: &[String]| {
        let (_, threads) = bound_folders(database)
            .map_err(|_| "Could not check which threads use the worktree".to_string())?;
        let mut resolved = HashMap::new();
        if paths
            .iter()
            .any(|path| in_use(&threads, &mut resolved, path))
        {
            return Err("The worktree is still used by a thread.".to_string());
        }
        Ok(())
    };
    if let Some(removed) =
        crate::task_folders::remove_at(state, &target, force, &permission, &unused)
    {
        return removed.map_err(kept);
    }
    if in_use(&threads, &mut HashMap::new(), &target) {
        return Err(kept("The worktree is still used by a thread.".to_string()));
    }
    worktrees::remove_worktree(cwd, path, force, false).map_err(|error| failed(&error))
}

type Projects = Vec<(String, String)>;

/// Every live project's folder and every live thread's worktree, archived included.
fn bound_folders(database: &Path) -> rusqlite::Result<(Projects, Vec<String>)> {
    let conn = rusqlite::Connection::open_with_flags(
        database,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    let projects = conn
        .prepare("SELECT title, workspace_root FROM projection_projects WHERE deleted_at IS NULL")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let threads = conn
        .prepare(
            "SELECT DISTINCT json_extract(payload_json, '$.worktreePath')
             FROM orchestration_v2_projection_threads
             WHERE deleted_at IS NULL
               AND json_extract(payload_json, '$.worktreePath') IS NOT NULL",
        )?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok((projects, threads))
}

/// `isSameOrInsideProjectPath` of `packages/shared/src/path.ts`.
pub(crate) fn same_or_inside(root: &str, target: &str) -> bool {
    fn key(value: &str) -> String {
        let value = value.trim();
        let drive = value.len() >= 3
            && value.as_bytes()[0].is_ascii_alphabetic()
            && value.as_bytes()[1] == b':'
            && matches!(value.as_bytes()[2], b'/' | b'\\');
        let trimmed = if value.starts_with('/') {
            value.trim_end_matches('/')
        } else {
            value.trim_end_matches(['/', '\\'])
        };
        let mut trimmed = if trimmed.is_empty() { value } else { trimmed }.to_string();
        if trimmed.len() == 2 && trimmed.ends_with(':') {
            trimmed.push('\\');
        }
        if drive || trimmed.starts_with("\\\\") {
            trimmed = trimmed.replace('/', "\\").to_lowercase();
        }
        trimmed
    }
    let (root, target) = (key(root), key(target));
    if root == target {
        return true;
    }
    let separator = if root.contains('\\') { '\\' } else { '/' };
    let mut prefix = root;
    if !prefix.ends_with(separator) {
        prefix.push(separator);
    }
    target.starts_with(&prefix)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::sync::{Arc, mpsc};
    use std::time::Duration;

    fn git_ok(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .current_dir(dir)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    fn test_state(dir: &Path, db_path: Option<std::path::PathBuf>) -> Arc<AppState> {
        let (auth, _, _) =
            crate::auth::AuthStore::open_sqlite(None, dir.to_path_buf(), 4801, None, None).unwrap();
        Arc::new(AppState {
            auth,
            settings: crate::settings::SettingsStore::load(dir.to_path_buf()),
            label: "test".into(),
            db_path,
            database_migration: None,
            provider_hints: Vec::new(),
            poll_ms: 25,
            db_watch: crate::db_watch::DbWatcher::disabled(),
            unimplemented: crate::errors::UnimplementedLog::new(),
            terminals: Arc::default(),
            chat: None,
            providers: None,
            usage: None,
        })
    }

    #[test]
    fn remove_waits_for_worktree_lease_and_rechecks_threads() {
        let base = std::env::temp_dir().join(format!(
            "ocean-wt-remove-lease-{}",
            ocean_providers::live::random_uuid()
        ));
        let repo = base.join("repo");
        let wt = base.join("wt");
        let state_dir = base.join("state");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&state_dir).unwrap();
        git_ok(&repo, &["init", "-b", "main"]);
        git_ok(&repo, &["config", "user.email", "test@example.com"]);
        git_ok(&repo, &["config", "user.name", "Test"]);
        std::fs::write(repo.join("a.txt"), "hello\n").unwrap();
        git_ok(&repo, &["add", "."]);
        git_ok(&repo, &["commit", "-m", "init"]);
        let wt_str = wt.to_string_lossy().into_owned();
        let repo_str = repo.to_string_lossy().into_owned();
        git_ok(&repo, &["worktree", "add", "-b", "feat", &wt_str, "main"]);

        let db = state_dir.join("statev2.sqlite");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE projection_projects (
                project_id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                workspace_root TEXT NOT NULL,
                deleted_at TEXT
            );
            CREATE TABLE orchestration_v2_projection_threads (
                thread_id TEXT PRIMARY KEY,
                deleted_at TEXT,
                payload_json TEXT NOT NULL
            );",
        )
        .unwrap();

        let state = test_state(&state_dir, Some(db.clone()));
        let lease = crate::worktree_lease::hold_blocking(&wt_str);

        let (tx, rx) = mpsc::channel();
        let (worker_state, worker_repo, worker_wt) =
            (Arc::clone(&state), repo_str.clone(), wt_str.clone());
        let handle = std::thread::spawn(move || {
            let result = remove(&worker_state, &worker_repo, &worker_wt, true, false);
            let _ = tx.send(result);
        });

        let finished_early = rx.recv_timeout(Duration::from_millis(250));
        if finished_early.is_ok() {
            drop(lease);
            handle.join().unwrap();
            let _ = std::fs::remove_dir_all(&base);
            panic!("worktree.remove must wait for worktree_lease before removing");
        }

        let payload = serde_json::json!({ "worktreePath": wt_str }).to_string();
        conn.execute(
            "INSERT INTO orchestration_v2_projection_threads VALUES ('t1', NULL, ?1)",
            [&payload],
        )
        .unwrap();
        drop(conn);
        drop(lease);

        let result = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        handle.join().unwrap();
        let exists = wt.exists();
        let _ = std::fs::remove_dir_all(&base);
        assert!(
            result.is_err(),
            "worktree.remove must refuse after a thread binds the folder while waiting on lease"
        );
        assert!(exists, "worktree folder must remain on disk");
    }
}
