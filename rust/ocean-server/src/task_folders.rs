//! Multi-repository task folders: reading a task folder and adding a tracked
//! repository's worktree to it (`workspace/TaskFolders.ts`).

use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, PoisonError},
};

use ocean_git::{
    launch::{self, RemoteBase},
    refs, worktrees,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use crate::{
    layout_command_approvals, node_paths, project_commands, project_file,
    state::AppState,
    storage::Store,
    task_folder_store::{self, TaskFolder, TaskFolderRepository},
    time, workspace_folders,
    worktree_rpc::Chosen,
};

static LEASES: LazyLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub(crate) fn error(operation: &str, detail: impl Into<String>) -> Value {
    json!({
        "_tag": "TaskFolderError",
        "operation": operation,
        "detail": detail.into(),
    })
}

fn read_failed() -> Value {
    error("read", "Could not read task folders.")
}

fn lease_for(project_path: &str) -> Arc<Mutex<()>> {
    let current = std::env::current_dir().unwrap_or_default();
    let resolved = node_paths::resolve(&current, project_path)
        .to_string_lossy()
        .into_owned();
    let key = if cfg!(windows) {
        resolved.to_lowercase()
    } else {
        resolved
    };
    let mut map = LEASES.lock().unwrap_or_else(PoisonError::into_inner);
    map.entry(key).or_default().clone()
}

fn same_path(left: &Path, right: &Path) -> bool {
    workspace_folders::within(left, right) && workspace_folders::within(right, left)
}

/// Git needs a gitfile or a `.git` directory with `HEAD`.
pub(crate) fn is_repository(folder: &Path) -> bool {
    let entry = folder.join(".git");
    let Ok(meta) = fs::metadata(&entry) else {
        return false;
    };
    !meta.is_dir() || entry.join("HEAD").exists()
}

fn is_submodule(folder: &Path) -> bool {
    for owner in folder.ancestors().skip(1) {
        if !is_repository(owner) {
            continue;
        }
        let declared = fs::read_to_string(owner.join(".gitmodules")).unwrap_or_default();
        let Ok(relative) = folder.strip_prefix(owner) else {
            return false;
        };
        let relative = relative.to_string_lossy().replace('\\', "/");
        return workspace_folders::gitmodules_paths(&declared).contains(&relative);
    }
    false
}

fn occupied(target: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(target) else {
        return false;
    };
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return true;
    }
    fs::read_dir(target)
        .map(|mut entries| entries.next().is_some())
        .unwrap_or(true)
}

fn real_path(target: &Path) -> Option<PathBuf> {
    crate::path_safety::canonicalize_strip_verbatim(target).ok()
}

fn read_link_target(target: &Path) -> Option<PathBuf> {
    let link = fs::read_link(target).ok()?;
    let parent = target.parent().unwrap_or_else(|| Path::new(""));
    Some(node_paths::resolve(parent, &link.to_string_lossy()))
}

#[cfg(windows)]
fn link_entry(source: &Path, target: &Path) -> io::Result<()> {
    let meta = fs::metadata(source)?;
    if meta.is_dir() {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let status = std::process::Command::new("cmd")
            .raw_arg(format!(
                r#"/d /s /c "mklink /J "{}" "{}"""#,
                target.display(),
                source.display()
            ))
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()?;
        status
            .success()
            .then_some(())
            .ok_or_else(|| io::Error::other("mklink failed"))
    } else {
        std::os::windows::fs::symlink_file(source, target)
    }
}

#[cfg(not(windows))]
fn link_entry(source: &Path, target: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(source, target)
}

fn remove_link(target: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(target)?;
    if cfg!(windows) && meta.file_type().is_symlink() {
        // On Windows, `symlink_metadata().is_dir()` is false for directory junctions.
        fs::remove_dir(target).or_else(|_| fs::remove_file(target))
    } else if cfg!(windows) && meta.is_dir() {
        fs::remove_dir(target)
    } else {
        fs::remove_file(target)
    }
}

fn link_folder(source: &Path, target: &Path, tracked_repositories: &[PathBuf]) -> io::Result<()> {
    fs::create_dir_all(target)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == ".git" {
            continue;
        }
        let source_entry = source.join(&name);
        if tracked_repositories
            .iter()
            .any(|repo| same_path(repo, &source_entry))
        {
            continue;
        }
        let link = target.join(&name);
        if fs::symlink_metadata(&link).is_ok() {
            continue;
        }
        if tracked_repositories
            .iter()
            .any(|repo| workspace_folders::within(repo, &source_entry))
        {
            link_folder(&source_entry, &link, tracked_repositories)?;
        } else {
            link_entry(&source_entry, &link)?;
        }
    }
    Ok(())
}

/// Makes room for a worktree at `relative` inside a linked plain project folder.
fn open_linked_path(source_root: &Path, target_root: &Path, relative: &Path) -> io::Result<bool> {
    let destination = source_root.join(relative);
    let mut source = source_root.to_path_buf();
    let mut target = target_root.to_path_buf();
    let parts: Vec<_> = relative.components().collect();
    for (index, part) in parts.iter().enumerate() {
        source.push(part);
        target.push(part);
        let last = index + 1 == parts.len();
        if let Some(link) = read_link_target(&target) {
            if !same_path(&link, &source) {
                return Ok(false);
            }
            remove_link(&target)?;
            if !last {
                link_folder(&source, &target, std::slice::from_ref(&destination))?;
            }
        } else if !last {
            fs::create_dir_all(&target)?;
        }
    }
    Ok(true)
}

fn mapped(task_folder: &TaskFolder, source: &Path) -> PathBuf {
    let relative = node_paths::relative(Path::new(&task_folder.anchor), source);
    node_paths::resolve(Path::new(&task_folder.root), &relative)
}

struct WorktreeStart {
    ref_name: String,
    base_ref_name: String,
}

fn repository_start(
    cwd: &str,
    start_from_origin: bool,
    base_branch: Option<&str>,
) -> WorktreeStart {
    let start_at = |branch_name: Option<&str>| -> Option<WorktreeStart> {
        let branch_name = branch_name.filter(|b| !b.is_empty() && *b != "HEAD")?;
        let local_ref = format!("refs/heads/{branch_name}");
        let local = launch::has_commit(cwd, &local_ref).unwrap_or(false);
        if !local && !launch::remote_branch_exists(cwd, "origin", branch_name).unwrap_or(false) {
            return None;
        }
        if start_from_origin && (local || launch::remote_exists(cwd, "origin").unwrap_or(false)) {
            let base = if local {
                launch::remote_base(cwd, branch_name).ok().flatten()
            } else {
                Some(RemoteBase {
                    remote: "origin".to_string(),
                    branch: branch_name.to_string(),
                })
            };
            if let Some(base) = base
                && let Ok(Some((commit_sha, remote_ref_name))) = launch::fetch_base(cwd, &base)
            {
                return Some(WorktreeStart {
                    ref_name: commit_sha,
                    base_ref_name: format!("refs/remotes/{remote_ref_name}"),
                });
            }
        }
        let ref_name = if local {
            local_ref
        } else {
            format!("refs/remotes/origin/{branch_name}")
        };
        Some(WorktreeStart {
            base_ref_name: ref_name.clone(),
            ref_name,
        })
    };
    let wanted = base_branch.map(|branch| {
        branch
            .strip_prefix("refs/heads/")
            .or_else(|| branch.strip_prefix("refs/remotes/origin/"))
            .or_else(|| branch.strip_prefix("origin/"))
            .unwrap_or(branch)
    });
    if let Some(selected) = start_at(wanted) {
        return selected;
    }
    let default_branch = launch::default_branch(cwd, "origin")
        .ok()
        .flatten()
        .or_else(|| refs::current_branch(cwd).ok().flatten());
    start_at(default_branch.as_deref()).unwrap_or_else(|| WorktreeStart {
        ref_name: "HEAD".to_string(),
        base_ref_name: "HEAD".to_string(),
    })
}

fn remove_checkout(repository_path: &str, worktree_path: &str, delete_branch: Option<&str>) {
    let _ = worktrees::remove_worktree(repository_path, worktree_path, true, false);
    if let Some(branch) = delete_branch {
        let _ = worktrees::delete_branch(repository_path, branch);
    }
}

struct ThreadShell {
    project_id: String,
    worktree_path: Option<String>,
    branch: Option<String>,
    deleted: bool,
}

fn read_thread_shell(conn: &Connection, thread_id: &str) -> rusqlite::Result<Option<ThreadShell>> {
    conn.query_row(
        "SELECT project_id,
                json_extract(payload_json, '$.worktreePath'),
                json_extract(payload_json, '$.branch'),
                deleted_at IS NOT NULL
         FROM orchestration_v2_projection_threads
         WHERE thread_id = ?1",
        params![thread_id],
        |row| {
            Ok(ThreadShell {
                project_id: row.get(0)?,
                worktree_path: row.get(1)?,
                branch: row.get(2)?,
                deleted: row.get::<_, i64>(3)? != 0,
            })
        },
    )
    .optional()
}

fn start_from_origin_setting(state: &AppState, project_id: &str) -> bool {
    let settings = state.settings.snapshot().settings;
    settings["projectSettingsOverrides"][project_id]["newWorktreesStartFromOrigin"]
        .as_bool()
        .or_else(|| settings["newWorktreesStartFromOrigin"].as_bool())
        .unwrap_or(true)
}

/// `workspace.taskFolder`: the task folder containing `worktree_path`, or null.
pub(crate) fn find(state: &AppState, worktree_path: &str) -> Result<Value, Value> {
    let db_path = state.db_path.as_deref().ok_or_else(read_failed)?;
    let found = task_folder_store::find_containing(db_path, worktree_path)
        .map_err(|_| read_failed())?;
    Ok(json!({ "taskFolder": found.as_ref().map(TaskFolder::to_json) }))
}

/// `workspace.addTaskFolderRepository`: adds a tracked Git repository's
/// worktree to a thread's task folder, on the thread's branch.
pub(crate) fn add_repository(
    state: &AppState,
    thread_id: &str,
    raw_repository_path: &str,
    start_from_origin: Option<bool>,
) -> Result<Value, Value> {
    let refuse = |detail: String| error("add-repository", detail);
    let chat = state
        .chat
        .as_ref()
        .ok_or_else(|| refuse("Changes are not available on this server.".to_string()))?;
    let read_thread = |id: &str| {
        let id = id.to_string();
        chat.writer
            .run(move |conn| read_thread_shell(conn, &id))
            .map_err(|detail| refuse(format!("Could not read the thread: {detail}")))?
            .map_err(|detail| refuse(format!("Could not read the thread: {detail}")))
    };
    let thread = read_thread(thread_id)?
        .filter(|thread| !thread.deleted && thread.worktree_path.is_some() && thread.branch.is_some())
        .ok_or_else(|| refuse("This thread does not work in a worktree.".to_string()))?;
    let start_from_origin =
        start_from_origin.unwrap_or_else(|| start_from_origin_setting(state, &thread.project_id));
    let worktree = thread.worktree_path.as_deref().unwrap_or_default().to_string();
    let find_folder = |target: &str| {
        let target = target.to_string();
        chat.writer
            .run(move |conn| task_folder_store::find_containing_conn(conn, &target))
            .map_err(|_| read_failed())?
            .map_err(|_| read_failed())
    };
    let found = find_folder(&worktree)?
        .ok_or_else(|| refuse(format!("\"{worktree}\" is not inside a task folder.")))?;

    let lease = lease_for(&found.project_path);
    let _guard = lease.lock().unwrap_or_else(PoisonError::into_inner);

    // Re-read under the lease: the thread or folder may have changed while waiting.
    let current_thread = read_thread(thread_id)?
        .filter(|thread| !thread.deleted && thread.worktree_path.is_some() && thread.branch.is_some())
        .ok_or_else(|| refuse("This thread does not work in a worktree.".to_string()))?;
    let task_folder = find_folder(&found.root)?
        .ok_or_else(|| refuse(format!("\"{}\" is not inside a task folder.", found.root)))?;
    let current_worktree = current_thread.worktree_path.as_deref().unwrap_or_default();
    let current_folder = find_folder(current_worktree)?;
    if current_folder.as_ref().map(|folder| folder.root.as_str()) != Some(task_folder.root.as_str())
    {
        return Err(refuse("This thread does not work in a worktree.".to_string()));
    }

    // The thread record lags a branch rename, so a live checkout is authoritative.
    let checked_out = if task_folder.project_is_worktree {
        Some(task_folder.project_path.as_str())
    } else {
        task_folder
            .repositories
            .first()
            .map(|repository| repository.worktree_path.as_str())
    };
    let branch = checked_out
        .and_then(|path| refs::current_branch(path).ok().flatten())
        .or(current_thread.branch)
        .unwrap_or_default();

    let project = project_commands::one(&chat.writer, &task_folder.project_id)
        .map_err(|_| refuse("Could not read the project.".to_string()))?
        .ok_or_else(|| refuse(format!("Project {} was not found.", task_folder.project_id)))?;
    let project_root = Path::new(project["workspaceRoot"].as_str().unwrap_or_default());
    let tracked_raw = project["trackedFolders"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let current_dir = std::env::current_dir().unwrap_or_default();
    let repository_path = node_paths::resolve(&current_dir, raw_repository_path);
    let tracked =
        workspace_folders::merge(workspace_folders::discover(project_root), &tracked_raw);
    let folder = tracked
        .iter()
        .find(|candidate| {
            candidate["path"].as_str().is_some_and(|path| {
                same_path(&node_paths::resolve(&current_dir, path), &repository_path)
            })
        })
        .ok_or_else(|| {
            refuse(format!(
                "\"{raw_repository_path}\" is not a tracked folder of the project."
            ))
        })?;
    let folder_name = folder["name"].as_str().unwrap_or_default().to_string();
    if !is_repository(&repository_path) {
        return Err(refuse(format!(
            "\"{raw_repository_path}\" is not a Git repository."
        )));
    }
    if is_submodule(&repository_path) {
        return Err(refuse(format!(
            "{folder_name} is a submodule, so it comes with its repository."
        )));
    }
    if task_folder
        .repositories
        .iter()
        .any(|entry| same_path(Path::new(&entry.repository_path), &repository_path))
    {
        return Err(refuse(format!(
            "{folder_name} already has a worktree in this thread."
        )));
    }
    if !workspace_folders::within(&repository_path, Path::new(&task_folder.anchor)) {
        return Err(refuse(format!(
            "{folder_name} lies outside the folders this thread's worktree was laid out for. Start a new worktree thread to include it."
        )));
    }

    let worktree_path = mapped(&task_folder, &repository_path);
    let inside_linked_project = !task_folder.project_is_worktree
        && workspace_folders::within(&repository_path, Path::new(&task_folder.project_root))
        && !same_path(&repository_path, Path::new(&task_folder.project_root));
    let was_linked = inside_linked_project
        && matches!(
            (real_path(&worktree_path), real_path(&repository_path)),
            (Some(wt_real), Some(repo_real)) if same_path(&wt_real, &repo_real)
        );
    if inside_linked_project {
        let rel = node_paths::relative(Path::new(&task_folder.project_root), &repository_path);
        let opened = open_linked_path(
            Path::new(&task_folder.project_root),
            Path::new(&task_folder.project_path),
            Path::new(&rel),
        )
        .map_err(|detail| refuse(format!("Could not prepare the folder: {detail}")))?;
        if !opened {
            return Err(refuse(format!(
                "{} already holds files, so no worktree can go there.",
                worktree_path.display()
            )));
        }
    }
    if occupied(&worktree_path) {
        return Err(refuse(format!(
            "{} already holds files, so no worktree can go there.",
            worktree_path.display()
        )));
    }

    let relink = || {
        if was_linked {
            let _ = fs::remove_dir(&worktree_path);
            let _ = link_entry(&repository_path, &worktree_path);
        }
    };

    let repo_str = repository_path.to_string_lossy().into_owned();
    let wt_str = worktree_path.to_string_lossy().into_owned();
    let existing = launch::local_branch_names(&repo_str)
        .map_err(|failure| refuse(format!("Could not list branches: {}", failure.detail)))?
        .contains(&branch);

    let chosen = Chosen::read(state, Some(&task_folder.project_id));
    let created = (|| -> Result<(), String> {
        if let Some(parent) = worktree_path.parent() {
            fs::create_dir_all(parent).map_err(|err| err.to_string())?;
        }
        if existing {
            chosen
                .create(&repo_str, &branch, None, None, Some(&wt_str), None)
                .map(|_| ())
                .map_err(|failure| failure.detail)
        } else {
            let start = repository_start(
                &repo_str,
                start_from_origin,
                task_folder.base_branch.as_deref(),
            );
            chosen
                .create(
                    &repo_str,
                    &start.ref_name,
                    Some(&branch),
                    Some(&start.base_ref_name),
                    Some(&wt_str),
                    None,
                )
                .map(|_| ())
                .map_err(|failure| failure.detail)
        }
    })();
    if let Err(detail) = created {
        // Git keeps a worktree whose post-checkout hook failed; roll it back cleanly.
        if occupied(&worktree_path) {
            remove_checkout(
                &repo_str,
                &wt_str,
                if existing {
                    None
                } else {
                    Some(branch.as_str())
                },
            );
        }
        relink();
        return Err(refuse(format!(
            "Could not create the {folder_name} worktree: {detail}"
        )));
    }

    let mut updated = task_folder;
    updated.repositories.push(TaskFolderRepository {
        repository_path: repo_str.clone(),
        worktree_path: wt_str.clone(),
        name: folder_name,
    });
    let created_at = time::now_iso_utc();
    if let Err(detail) = task_folder_store::put(&chat.writer, &updated, &created_at) {
        eprintln!("recording added task folder repository failed: {detail}");
        remove_checkout(
            &repo_str,
            &wt_str,
            if existing {
                None
            } else {
                Some(branch.as_str())
            },
        );
        relink();
        return Err(read_failed());
    }
    Ok(updated.to_json())
}

fn read_worktree_layout(project_root: &Path) -> Option<project_file::WorktreeLayout> {
    let contents = fs::read_to_string(project_root.join("ocean.json")).ok()?;
    project_file::worktree_layout(&contents)
}

/// Only `check_layout_command` constructs this, so no unapproved or disallowed
/// command text can ever be executed.
#[allow(dead_code)]
pub(crate) struct ClearedLayoutCommand {
    text: String,
}

#[allow(dead_code)]
impl ClearedLayoutCommand {
    pub(crate) fn text(&self) -> &str {
        &self.text
    }
}

/// Whether `caller` may run a project's `worktreeLayout` command.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProjectCommandsPermission {
    Permitted,
    RequestNotPermitted,
    AgentBelowFullAccess,
}

/// Checks `ocean.json`, caller permission, managed policy, and exact-text
/// SHA-256 approval for `kind` (`"create"` or `"remove"`).
///
/// Returns `Ok(None)` when no command is declared, `Ok(Some(Err(refusal)))`
/// when a command is declared but must not run, or `Ok(Some(Ok(cleared)))`
/// when cleared to execute that exact text.
#[allow(dead_code)]
pub(crate) fn check_layout_command(
    db_path: &Path,
    project_id: &str,
    project_root: &Path,
    kind: &str,
    permission: ProjectCommandsPermission,
    policy_allows: bool,
) -> Option<Result<ClearedLayoutCommand, String>> {
    let layout = read_worktree_layout(project_root)?;
    let text = match kind {
        "create" => layout.create,
        "remove" => layout.remove?,
        _ => return None,
    };
    match permission {
        ProjectCommandsPermission::RequestNotPermitted => {
            return Some(Err("which this request is not permitted to run.".to_string()));
        }
        ProjectCommandsPermission::AgentBelowFullAccess => {
            return Some(Err(
                "which an agent can only have run from a thread in Full access.".to_string(),
            ));
        }
        ProjectCommandsPermission::Permitted => {}
    }
    if !policy_allows {
        return Some(Err(
            "and policy denies project worktree layout commands.".to_string(),
        ));
    }
    let approved = layout_command_approvals::is_approved(db_path, project_id, kind, &text)
        .unwrap_or_else(|detail| {
            eprintln!("could not verify worktree layout command approval: {detail}");
            false
        });
    if !approved {
        return Some(Err(
            "which nobody has approved as it is written now. Review and approve it in the web or desktop app, under Worktree layout in the project's settings or when starting a worktree thread there.".to_string(),
        ));
    }
    Some(Ok(ClearedLayoutCommand { text }))
}

/// `workspace.layoutCommands`: lists a project's declared `worktreeLayout`
/// commands and whether this exact text is approved.
pub(crate) fn layout_commands(state: &AppState, project_id: &str) -> Result<Value, Value> {
    let db_path = state
        .db_path
        .as_deref()
        .ok_or_else(|| error("read", "Could not read the project."))?;
    let projects = Store::open(db_path)
        .and_then(|store| store.read_projects())
        .map_err(|_| error("read", "Could not read the project."))?;
    let project = projects
        .iter()
        .find(|row| row["id"] == project_id)
        .ok_or_else(|| error("read", format!("Project {project_id} was not found.")))?;
    let root = Path::new(project["workspaceRoot"].as_str().unwrap_or_default());
    let Some(layout) = read_worktree_layout(root) else {
        return Ok(json!({ "commands": [] }));
    };
    let mut declared: Vec<(&str, String)> = vec![("create", layout.create)];
    if let Some(remove) = layout.remove {
        declared.push(("remove", remove));
    }
    let mut commands = Vec::with_capacity(declared.len());
    for (kind, command) in declared {
        let approved = layout_command_approvals::is_approved(db_path, project_id, kind, &command)?;
        commands.push(json!({
            "kind": kind,
            "command": command,
            "approved": approved,
        }));
    }
    Ok(json!({ "commands": commands }))
}

/// `workspace.approveLayoutCommands`: records or withdraws exact-text
/// approvals for a project, then returns the updated command list.
pub(crate) fn approve_layout_commands(
    state: &AppState,
    project_id: &str,
    approvals: &[(String, Option<String>)],
) -> Result<Value, Value> {
    let chat = state.chat.as_ref().ok_or_else(|| {
        error(
            "approve",
            "Could not read the worktree layout command approvals.",
        )
    })?;
    let now = time::now_iso_utc();
    for (kind, command) in approvals {
        layout_command_approvals::set(&chat.writer, project_id, kind, command.as_deref(), &now)?;
    }
    layout_commands(state, project_id)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn unapproved_or_modified_layout_command_is_never_cleared() {
        let dir = std::env::temp_dir().join(format!("ocean-layout-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("statev2.sqlite");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "CREATE TABLE layout_command_approvals (
                project_id TEXT NOT NULL,
                kind TEXT NOT NULL,
                command_hash TEXT NOT NULL,
                approved_at TEXT NOT NULL,
                PRIMARY KEY (project_id, kind)
            )",
            [],
        )
        .unwrap();
        fs::write(
            dir.join("ocean.json"),
            r#"{"worktreeLayout":{"create":"echo ok","remove":"echo rm"}}"#,
        )
        .unwrap();

        // Unapproved must refuse.
        assert!(matches!(
            check_layout_command(&db_path, "p1", &dir, "create", ProjectCommandsPermission::Permitted, true),
            Some(Err(_))
        ));

        // Record approval for exact text.
        conn.execute(
            "INSERT INTO layout_command_approvals (project_id, kind, command_hash, approved_at)
             VALUES ('p1', 'create', ?1, '2026-12-30T00:00:00.000Z')",
            params![layout_command_approvals::command_hash("echo ok")],
        )
        .unwrap();
        assert!(matches!(
            check_layout_command(&db_path, "p1", &dir, "create", ProjectCommandsPermission::Permitted, true),
            Some(Ok(ref cmd)) if cmd.text() == "echo ok"
        ));
        // Wrong caller permission or policy denies even when approved.
        assert!(matches!(
            check_layout_command(&db_path, "p1", &dir, "create", ProjectCommandsPermission::AgentBelowFullAccess, true),
            Some(Err(_))
        ));
        assert!(matches!(
            check_layout_command(&db_path, "p1", &dir, "create", ProjectCommandsPermission::Permitted, false),
            Some(Err(_))
        ));
        // Different kind stays unapproved.
        assert!(matches!(
            check_layout_command(&db_path, "p1", &dir, "remove", ProjectCommandsPermission::Permitted, true),
            Some(Err(_))
        ));
        // One changed character invalidates the approval.
        fs::write(
            dir.join("ocean.json"),
            r#"{"worktreeLayout":{"create":"echo ok!"}}"#,
        )
        .unwrap();
        assert!(matches!(
            check_layout_command(&db_path, "p1", &dir, "create", ProjectCommandsPermission::Permitted, true),
            Some(Err(_))
        ));
        drop(conn);
        let _ = fs::remove_dir_all(&dir);
    }
}
