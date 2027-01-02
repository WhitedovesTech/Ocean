//! Multi-repository task folders: reading a task folder and adding a tracked
//! repository's worktree to it (`workspace/TaskFolders.ts`).

use std::{
    collections::{HashMap, HashSet},
    fs, io,
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, LazyLock, Mutex, PoisonError},
    time::{Duration, Instant},
};

use ocean_git::{
    launch::{self, RemoteBase},
    refs, worktrees,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    layout_command_approvals, node_paths, project_commands, project_file,
    project_files::default_worktrees_folder,
    state::AppState,
    storage::Store,
    task_folder_store::{self, TaskFolder, TaskFolderRepository},
    time, workspace_folders,
    worktree_rpc::Chosen,
};

pub(crate) const DEFAULT_REPOSITORIES_MAX: usize = 8;
const LAYOUT_COMMAND_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const INHERITED_GIT_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CEILING_DIRECTORIES",
    "GIT_PREFIX",
    "GIT_NAMESPACE",
];

static LAYOUT_LOCKS: LazyLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static FAILED_CREATIONS: LazyLock<Mutex<HashMap<String, FailedCreation>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Clone)]
struct FailedCreation {
    layout_started: bool,
    had_branch: HashSet<PathBuf>,
}

fn layout_lock_for(project_root: &Path) -> Arc<Mutex<()>> {
    let key = path_key(&project_root.to_string_lossy());
    let mut map = LAYOUT_LOCKS.lock().unwrap_or_else(PoisonError::into_inner);
    map.entry(key).or_default().clone()
}

fn path_key(path: &str) -> String {
    let current = std::env::current_dir().unwrap_or_default();
    let resolved = node_paths::resolve(&current, path)
        .to_string_lossy()
        .into_owned();
    if cfg!(windows) {
        resolved.to_lowercase()
    } else {
        resolved
    }
}

pub(crate) fn layout_refused_detail(refusal: &str) -> String {
    format!(
        "This project lays out its worktrees with its own command (worktreeLayout in ocean.json), {refusal}"
    )
}

#[derive(Debug, Clone)]
pub(crate) struct PlannedRepo {
    pub name: String,
    pub path: PathBuf,
}

#[derive(Debug, Clone)]
pub(crate) struct TaskFolderPlan {
    pub project_id: String,
    pub project_root: PathBuf,
    pub project_is_repository: bool,
    pub anchor: PathBuf,
    pub repositories: Vec<PlannedRepo>,
    pub optional_repositories: HashSet<PathBuf>,
    pub tracked_repositories: Vec<PathBuf>,
    pub lays_out_folder: bool,
}

pub(crate) struct CreatedTaskFolder {
    pub task_folder: TaskFolder,
    pub branch: String,
    pub existing_branch_in: HashSet<PathBuf>,
    pub skipped_details: Vec<String>,
    /// The project's own layout command made the checkouts.
    pub laid_out: bool,
    /// A repository's worktree starts from a commit just fetched from its remote.
    pub repositories_from_origin: bool,
}

fn common_ancestor(left: &Path, right: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    let mut a = left.components();
    let mut b = right.components();
    let mut matched = false;
    while let (Some(ca), Some(cb)) = (a.next(), b.next()) {
        let eq = if cfg!(windows) {
            ca.as_os_str()
                .to_string_lossy()
                .eq_ignore_ascii_case(&cb.as_os_str().to_string_lossy())
        } else {
            ca == cb
        };
        if !eq {
            break;
        }
        if matches!(ca, Component::Prefix(_) | Component::RootDir) {
            matched = true;
        }
        out.push(ca);
    }
    (matched && !out.as_os_str().is_empty()).then_some(out)
}

fn layout_anchor(project_root: &Path, repositories: &[PathBuf]) -> (PathBuf, Vec<PathBuf>) {
    let mut anchor = project_root.to_path_buf();
    let mut unreachable = Vec::new();
    for repository in repositories {
        match common_ancestor(&anchor, repository) {
            Some(shared) => anchor = shared,
            None => unreachable.push(repository.clone()),
        }
    }
    (anchor, unreachable)
}

fn normalize_base_branch(base_branch: Option<&str>) -> Option<String> {
    let trimmed = base_branch?.trim_matches(|c: char| c.is_ascii_whitespace());
    (!trimmed.is_empty() && trimmed != "HEAD").then(|| trimmed.to_string())
}

fn collides(existing: &str, candidate: &str) -> bool {
    existing == candidate
        || existing.starts_with(&format!("{candidate}/"))
        || candidate.starts_with(&format!("{existing}/"))
}

fn nests_under_any(branch: &str, lists: &[Vec<String>]) -> bool {
    let key = branch.to_lowercase();
    lists
        .iter()
        .flatten()
        .any(|existing| key.starts_with(&format!("{}/", existing.to_lowercase())))
}

fn free_branch_name(branch: &str, lists: &[Vec<String>]) -> String {
    let desired = if nests_under_any(branch, lists) {
        branch.replace('/', "-")
    } else {
        branch.to_string()
    };
    let taken: HashSet<String> = lists
        .iter()
        .flatten()
        .map(|name| name.to_lowercase())
        .collect();
    let base = desired.to_lowercase();
    if !taken.contains(&base) && !taken.iter().any(|existing| collides(existing, &base)) {
        return desired;
    }
    for n in 2..=10_000 {
        let candidate = format!("{base}-{n}");
        if !taken.contains(&candidate)
            && !taken.iter().any(|existing| collides(existing, &candidate))
        {
            return format!("{desired}-{n}");
        }
    }
    format!(
        "{desired}-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    )
}

fn depth_of(path: &Path) -> usize {
    path.components().count()
}

fn has_commit_or_unknown(path: &Path) -> bool {
    launch::has_commit(&path.to_string_lossy(), "HEAD").unwrap_or(true)
}

pub(crate) fn requested_repositories(strategy: &Value) -> Option<Vec<PathBuf>> {
    let array = strategy.get("repositories")?.as_array()?;
    let current = std::env::current_dir().unwrap_or_default();
    Some(
        array
            .iter()
            .filter_map(|entry| entry["path"].as_str())
            .map(|path| node_paths::resolve(&current, path))
            .collect(),
    )
}

/// `TaskFolders.plan`: plans which repositories belong in a new task folder.
/// Returns `Ok(None)` when the project is a single repository (or plain folder)
/// with no tracked repositories, no requested repositories, and no `worktreeLayout`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn plan(
    project_id: &str,
    project_title: &str,
    project_root: &Path,
    tracked_raw: &[Value],
    requested: Option<&[PathBuf]>,
    uncapped: bool,
    discovered_optional: bool,
) -> Result<Option<TaskFolderPlan>, String> {
    let current = std::env::current_dir().unwrap_or_default();
    let root = node_paths::resolve(&current, &project_root.to_string_lossy());
    let merged = workspace_folders::merge(workspace_folders::discover(&root), tracked_raw);

    struct Classified {
        name: String,
        path: PathBuf,
        git: bool,
        submodule: bool,
        discovered: bool,
    }
    let classified: Vec<Classified> = merged
        .iter()
        .filter_map(|entry| {
            let raw = entry["path"].as_str()?;
            let path = node_paths::resolve(&current, raw);
            let name = entry["name"].as_str().unwrap_or_default().to_string();
            let discovered = entry["discovered"] == true;
            Some(Classified {
                name,
                git: is_repository(&path),
                submodule: is_submodule(&path),
                path,
                discovered,
            })
        })
        .collect();

    let tracked: Vec<&Classified> = classified
        .iter()
        .filter(|folder| folder.git && !folder.submodule && !same_path(&folder.path, &root))
        .collect();
    let layout = read_worktree_layout(&root);
    let requested_empty = requested.is_none_or(|list| list.is_empty());
    if tracked.is_empty() && requested_empty && layout.is_none() {
        return Ok(None);
    }

    let tracked_paths: Vec<PathBuf> = tracked.iter().map(|folder| folder.path.clone()).collect();
    let (anchor, unreachable) = layout_anchor(&root, &tracked_paths);
    let reachable: Vec<&Classified> = tracked
        .iter()
        .copied()
        .filter(|folder| !unreachable.iter().any(|bad| same_path(bad, &folder.path)))
        .collect();
    let reachable_paths: Vec<PathBuf> =
        reachable.iter().map(|folder| folder.path.clone()).collect();

    let (repositories, optional_repositories) = match requested {
        None => {
            let eligible: Vec<&Classified> = reachable
                .iter()
                .copied()
                .filter(|folder| has_commit_or_unknown(&folder.path))
                .collect();
            let chosen = if uncapped || eligible.len() <= DEFAULT_REPOSITORIES_MAX {
                eligible
            } else {
                Vec::new()
            };
            let optional: HashSet<PathBuf> = chosen
                .iter()
                .filter(|folder| folder.discovered)
                .map(|folder| folder.path.clone())
                .collect();
            let repos = chosen
                .into_iter()
                .map(|folder| PlannedRepo {
                    name: folder.name.clone(),
                    path: folder.path.clone(),
                })
                .collect();
            (repos, optional)
        }
        Some(list) => {
            let mut seen = HashSet::new();
            let mut selected: Vec<&Classified> = Vec::new();
            for req in list {
                let req_path = node_paths::resolve(&current, &req.to_string_lossy());
                let found = classified
                    .iter()
                    .find(|candidate| same_path(&candidate.path, &req_path));
                if let Some(folder) = found
                    && folder.submodule
                {
                    continue;
                }
                let Some(folder) = found else {
                    return Err(format!(
                        "\"{}\" is not a tracked folder of project \"{project_title}\".",
                        req.display()
                    ));
                };
                if !folder.git || same_path(&folder.path, &root) {
                    return Err(format!(
                        "\"{}\" is not a Git repository, so it cannot get a worktree.",
                        req.display()
                    ));
                }
                if unreachable.iter().any(|bad| same_path(bad, &folder.path)) {
                    return Err(format!(
                        "\"{}\" shares no common root with the project folder {}, so the two cannot be laid out in one worktree folder.",
                        folder.path.display(),
                        root.display()
                    ));
                }
                let key = path_key(&folder.path.to_string_lossy());
                if seen.insert(key) {
                    selected.push(folder);
                }
            }
            let eligible: Vec<&Classified> = selected
                .into_iter()
                .filter(|folder| has_commit_or_unknown(&folder.path))
                .collect();
            let optional = if discovered_optional {
                eligible
                    .iter()
                    .filter(|folder| folder.discovered)
                    .map(|folder| folder.path.clone())
                    .collect()
            } else {
                HashSet::new()
            };
            let repos = eligible
                .into_iter()
                .map(|folder| PlannedRepo {
                    name: folder.name.clone(),
                    path: folder.path.clone(),
                })
                .collect();
            (repos, optional)
        }
    };

    Ok(Some(TaskFolderPlan {
        project_id: project_id.to_string(),
        project_is_repository: is_repository(&root),
        project_root: root,
        anchor,
        repositories,
        optional_repositories,
        tracked_repositories: reachable_paths,
        lays_out_folder: layout.is_some(),
    }))
}

pub(crate) fn require_some_repository(plan: Option<&TaskFolderPlan>) -> Result<(), String> {
    let Some(plan) = plan else {
        return Ok(());
    };
    if plan.project_is_repository
        || plan.lays_out_folder
        || !plan.repositories.is_empty()
        || plan.tracked_repositories.is_empty()
    {
        return Ok(());
    }
    let tracked = plan.tracked_repositories.len();
    Err(if tracked > DEFAULT_REPOSITORIES_MAX {
        format!(
            "The project tracks {tracked} repositories, more than the {DEFAULT_REPOSITORIES_MAX} a worktree gets by default, so the worktree would hold none of them."
        )
    } else {
        "None of the project's repositories can get a worktree, so the worktree would hold none of them.".to_string()
    })
}

fn allocate_root(state: &AppState, plan: &TaskFolderPlan, branch: &str) -> Result<PathBuf, String> {
    let settings = state.settings.snapshot().settings;
    let configured = settings["worktreesDirectory"]
        .as_str()
        .unwrap_or_default()
        .trim();
    let parent = if configured.is_empty() {
        let state_dir = state.settings.state_dir().unwrap_or_default();
        default_worktrees_folder(&state_dir)
    } else {
        let path = PathBuf::from(configured);
        if !path.is_absolute() || path.parent().is_none() {
            return Err("The worktree location must be an absolute folder on this machine, not a drive root. Change it in Settings → Worktrees.".to_string());
        }
        path
    };
    let mut hasher = Sha256::new();
    hasher.update(format!(
        "{}\0{}\0{branch}",
        plan.project_id,
        plan.anchor.to_string_lossy()
    ));
    let hash: String = hasher
        .finalize()
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let mut prefix = String::new();
    for ch in branch.replace('/', "-").chars() {
        if prefix.len() + ch.len_utf8() > 23 {
            break;
        }
        prefix.push(ch);
    }
    let name = plan
        .anchor
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "workspace".to_string());
    let base = parent.join(name).join(format!("{prefix}-{hash}"));
    let dir_parent = base
        .parent()
        .ok_or_else(|| "Could not create the worktree folder.".to_string())?;
    fs::create_dir_all(dir_parent)
        .map_err(|error| format!("Could not create the worktree folder: {error}"))?;
    for suffix in 1.. {
        let candidate = if suffix == 1 {
            base.clone()
        } else {
            PathBuf::from(format!("{}-{suffix}", base.display()))
        };
        match fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(format!("Could not create the worktree folder: {error}")),
        }
    }
    Err("Could not create the worktree folder.".to_string())
}

fn git_dir_pointer(folder: &Path) -> Option<PathBuf> {
    let contents = fs::read_to_string(folder.join(".git")).ok()?;
    let raw = contents
        .strip_prefix("gitdir: ")?
        .trim_end_matches(['\r', '\n']);
    if raw.is_empty() {
        return None;
    }
    let base = real_path(folder).unwrap_or_else(|| folder.to_path_buf());
    Some(node_paths::resolve(&base, raw))
}

fn common_git_dir(repository_path: &Path) -> PathBuf {
    let Some(git_dir) = git_dir_pointer(repository_path) else {
        return repository_path.join(".git");
    };
    let common = fs::read_to_string(git_dir.join("commondir"))
        .unwrap_or_default()
        .trim()
        .to_string();
    if common.is_empty() {
        git_dir
    } else {
        node_paths::resolve(&git_dir, &common)
    }
}

fn linked_git_dir(repository_path: &Path, worktree_path: &Path) -> Option<PathBuf> {
    let resolved = git_dir_pointer(worktree_path)?;
    let real_resolved = real_path(&resolved).unwrap_or(resolved);
    let common = common_git_dir(repository_path);
    let real_worktrees = real_path(&common).unwrap_or(common).join("worktrees");
    if !workspace_folders::within(&real_resolved, &real_worktrees) {
        return None;
    }
    let registered = fs::read_to_string(real_resolved.join("gitdir"))
        .unwrap_or_default()
        .trim()
        .to_string();
    if registered.is_empty() {
        return None;
    }
    let reg_path = node_paths::resolve(&real_resolved, &registered);
    let reg_parent = reg_path.parent()?;
    same_path(reg_parent, worktree_path).then_some(real_resolved)
}

fn unadoptable(repository_path: &Path, worktree_path: &Path, branch: &str) -> Option<String> {
    if linked_git_dir(repository_path, worktree_path).is_none() {
        return Some(format!(
            "{} is not a Git worktree of {}",
            worktree_path.display(),
            repository_path.display()
        ));
    }
    let head = refs::current_branch(&worktree_path.to_string_lossy())
        .ok()
        .flatten();
    if head.as_deref() == Some(branch) {
        None
    } else {
        Some(format!(
            "{} is not on the branch {branch}",
            worktree_path.display()
        ))
    }
}

fn remove_links(target: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(target) else {
        return true;
    };
    if is_link_or_reparse(target, &meta) {
        return remove_link(target).is_ok();
    }
    if !meta.is_dir() || is_repository(target) {
        return false;
    }
    let mut empty = true;
    if let Ok(entries) = fs::read_dir(target) {
        for entry in entries.flatten() {
            let child = entry.path();
            let Ok(child_meta) = fs::symlink_metadata(&child) else {
                empty = false;
                continue;
            };
            if child_meta.file_type().is_file() || !remove_links(&child) {
                empty = false;
            }
        }
    } else {
        return false;
    }
    empty && fs::remove_dir(target).is_ok()
}

fn holds_only_links(target: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(target) else {
        return true;
    };
    if is_link_or_reparse(target, &meta) {
        return true;
    }
    if !meta.is_dir() || is_repository(target) {
        return false;
    }
    let Ok(entries) = fs::read_dir(target) else {
        return false;
    };
    for entry in entries.flatten() {
        let child = entry.path();
        let Ok(child_meta) = fs::symlink_metadata(&child) else {
            return false;
        };
        if child_meta.file_type().is_file() || !holds_only_links(&child) {
            return false;
        }
    }
    true
}

fn run_shell_command(command: &str, cwd: &Path, envs: &[(&str, String)]) -> Result<(), String> {
    let mut cmd = if cfg!(windows) {
        let mut c = Command::new("cmd.exe");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            c.raw_arg(format!("/d /s /c \"{command}\""));
            c.creation_flags(CREATE_NO_WINDOW);
        }
        c
    } else {
        let mut c = Command::new("sh");
        c.arg("-c").arg(command);
        c
    };
    cmd.current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for key in INHERITED_GIT_ENV {
        cmd.env_remove(key);
    }
    for (key, value) in envs {
        cmd.env(key, value);
    }
    let mut child = cmd
        .spawn()
        .map_err(|error| format!("The project's worktree layout command failed: {error}"))?;
    // So that a command that hangs takes what it started with it, and leaves
    // nothing holding the files that are about to be removed.
    #[cfg(windows)]
    let group = ocean_windows::ProcessGroup::containing(&child).ok();
    // Read as it runs: a command that prints more than a pipe holds would stall.
    let drain = |pipe: Option<Box<dyn io::Read + Send>>| {
        let (sent, got) = std::sync::mpsc::channel();
        if let Some(mut pipe) = pipe {
            std::thread::spawn(move || {
                let mut kept = Vec::new();
                let mut chunk = [0_u8; 8192];
                while let Ok(read @ 1..) = pipe.read(&mut chunk) {
                    if kept.len() < 64 * 1024 {
                        kept.extend_from_slice(&chunk[..read]);
                    }
                }
                let _ = sent.send(kept);
            });
        }
        got
    };
    let _output = drain(child.stdout.take().map(|pipe| Box::new(pipe) as _));
    let errors = drain(child.stderr.take().map(|pipe| Box::new(pipe) as _));
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    return Ok(());
                }
                // Something the command left behind may still hold the pipe.
                let stderr = errors
                    .recv_timeout(Duration::from_secs(2))
                    .map(|kept| String::from_utf8_lossy(&kept).trim().to_string())
                    .unwrap_or_default();
                let detail = if stderr.is_empty() {
                    format!("exited with {}", status.code().unwrap_or(-1))
                } else {
                    stderr
                };
                return Err(format!(
                    "The project's worktree layout command failed: {detail}"
                ));
            }
            Ok(None) => {
                if start.elapsed() >= LAYOUT_COMMAND_TIMEOUT {
                    #[cfg(windows)]
                    if let Some(group) = &group {
                        let _ = group.terminate();
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("The project's worktree layout command timed out.".to_string());
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(error) => {
                return Err(format!(
                    "The project's worktree layout command failed: {error}"
                ));
            }
        }
    }
}

/// Runs a cleared layout command under the project's lock, re-checking
/// `ocean.json`, caller permission, policy, and exact-text SHA-256 approval
/// right before spawning.
#[allow(clippy::too_many_arguments)]
fn run_layout_command(
    db_path: &Path,
    project_id: &str,
    project_root: &Path,
    kind: &str,
    cleared: &ClearedLayoutCommand,
    permission: &dyn Fn() -> ProjectCommandsPermission,
    policy_allows: bool,
    // Asked once the command's turn has come; a command no longer wanted is
    // left unrun.
    wanted: &dyn Fn() -> bool,
    task_folder: &TaskFolder,
    branch: &str,
    base_branch: Option<&str>,
    repositories: &[PathBuf],
    on_before_start: impl FnOnce(),
) -> Result<(), String> {
    let lock = layout_lock_for(project_root);
    let _guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
    if !wanted() {
        return Ok(());
    }
    // The wait can be long: who asked, the file and the approval are read now.
    let now = check_layout_command(
        db_path,
        project_id,
        project_root,
        kind,
        permission(),
        policy_allows,
    );
    let text = match now {
        Some(Ok(ref cmd)) if cmd.text() == cleared.text() => cmd.text().to_string(),
        Some(Err(refusal)) => return Err(layout_refused_detail(&refusal)),
        _ => {
            return Err(layout_refused_detail(
                "which changed while this request waited for its turn. Try again.",
            ));
        }
    };
    on_before_start();
    let repo_list = repositories
        .iter()
        .map(|repo| repo.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("\n");
    let envs = [
        ("OCEAN_PROJECT_ROOT", task_folder.project_root.clone()),
        ("OCEAN_WORKTREE_ROOT", task_folder.root.clone()),
        (
            "OCEAN_WORKTREE_PROJECT_PATH",
            task_folder.project_path.clone(),
        ),
        ("OCEAN_WORKTREE_BRANCH", branch.to_string()),
        (
            "OCEAN_WORKTREE_BASE",
            base_branch.unwrap_or_default().to_string(),
        ),
        ("OCEAN_WORKTREE_REPOSITORIES", repo_list),
    ];
    run_shell_command(&text, project_root, &envs)
}

fn list_branches_in(paths: &[PathBuf]) -> Result<Vec<Vec<String>>, String> {
    paths
        .iter()
        .map(|path| {
            launch::local_branch_names(&path.to_string_lossy())
                .map_err(|failure| format!("Could not list branches: {}", failure.detail))
        })
        .collect()
}

/// What a removal may run of the project's own code, and who it must not
/// disturb.
pub(crate) struct Teardown<'a> {
    /// Read each time a command is about to run.
    pub permission: &'a dyn Fn() -> ProjectCommandsPermission,
    /// Refuses once something else uses the folder.
    pub check_unused: &'a dyn Fn() -> Result<(), String>,
}

/// The project's own `remove` command, before its checkouts go. A command that
/// is refused, fails or times out leaves the removal to carry on as without it.
fn run_remove_command(
    state: &AppState,
    task_folder: &TaskFolder,
    branch: Option<&str>,
    teardown: &Teardown<'_>,
) {
    let Some(db_path) = state.db_path.as_deref() else {
        return;
    };
    let project_root = Path::new(&task_folder.project_root);
    let checked = check_layout_command(
        db_path,
        &task_folder.project_id,
        project_root,
        "remove",
        (teardown.permission)(),
        true,
    );
    let cleared = match checked {
        None => return,
        Some(Err(refusal)) => {
            eprintln!("the project's worktree layout remove command was left out: {refusal}");
            return;
        }
        Some(Ok(cleared)) => cleared,
    };
    let wanted = || (teardown.check_unused)().is_ok();
    if !wanted() {
        return;
    }
    let repositories: Vec<PathBuf> = task_folder
        .repositories
        .iter()
        .map(|repository| PathBuf::from(&repository.repository_path))
        .collect();
    if let Err(detail) = run_layout_command(
        db_path,
        &task_folder.project_id,
        project_root,
        "remove",
        &cleared,
        teardown.permission,
        true,
        &wanted,
        task_folder,
        branch.unwrap_or_default(),
        None,
        &repositories,
        || {},
    ) {
        eprintln!("the project's worktree layout remove command did not finish: {detail}");
    }
}

/// Why a removal left a path.
struct Left {
    path: String,
    why: String,
}

impl std::fmt::Display for Left {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{} ({})", self.path, self.why)
    }
}

fn listed(kept: &[Left]) -> String {
    kept.iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

const HOLDS_KEPT: &str = "holds a repository that was kept";
const ONLY_HERE: &str = "has files that exist only in this folder";

/// Removes a task folder. Answers what it kept, each with why.
fn remove_folder_locked(
    state: &AppState,
    task_folder: &TaskFolder,
    force: bool,
    forget: bool,
    delete_branch: Option<&str>,
    delete_branch_in: Option<&HashSet<PathBuf>>,
    teardown: &Teardown<'_>,
) -> Vec<Left> {
    // Kept until the folder is forgotten: a later try decides the same way.
    let failed = FAILED_CREATIONS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&task_folder.root)
        .cloned();
    let laid_out = failed.as_ref().is_none_or(|f| f.layout_started);
    let keep_branch_in = failed.map(|f| f.had_branch).unwrap_or_default();
    // A folder that never got as far as its layout command has nothing to undo.
    if laid_out {
        run_remove_command(state, task_folder, delete_branch, teardown);
    }
    // Teardown can take minutes. A thread may have joined meanwhile.
    if let Err(reason) = (teardown.check_unused)() {
        return vec![Left {
            path: task_folder.root.clone(),
            why: reason,
        }];
    }
    let mut kept = Vec::new();
    let mut remaining = task_folder.repositories.clone();
    let mut ordered = task_folder.repositories.clone();
    ordered.sort_by_key(|repo| std::cmp::Reverse(depth_of(Path::new(&repo.worktree_path))));

    let holders: Vec<PathBuf> = task_folder
        .repositories
        .iter()
        .map(|repo| PathBuf::from(&repo.worktree_path))
        .chain(
            task_folder
                .project_is_worktree
                .then(|| PathBuf::from(&task_folder.project_path)),
        )
        .collect();

    let forget_within = |remaining: &mut Vec<TaskFolderRepository>, target: &Path| {
        remaining
            .retain(|entry| !workspace_folders::within(Path::new(&entry.worktree_path), target));
        if forget && let Some(chat) = &state.chat {
            let mut snapshot = task_folder.clone();
            snapshot.repositories = remaining.clone();
            let _ = task_folder_store::put(&chat.writer, &snapshot, &time::now_iso_utc());
        }
    };

    for repo in ordered {
        let wt = Path::new(&repo.worktree_path);
        let rp = Path::new(&repo.repository_path);
        if kept
            .iter()
            .any(|left: &Left| workspace_folders::within(Path::new(&left.path), wt))
        {
            kept.push(Left {
                path: repo.worktree_path,
                why: HOLDS_KEPT.into(),
            });
            continue;
        }
        if !wt.exists() {
            if laid_out {
                let _ =
                    worktrees::prune_worktrees(&repo.repository_path, Some(&repo.worktree_path));
            }
        } else {
            let branch_to_delete = delete_branch.filter(|_| {
                !keep_branch_in.iter().any(|p| same_path(p, rp))
                    && delete_branch_in
                        .is_none_or(|allowed| allowed.iter().any(|p| same_path(p, rp)))
            });
            if let Err(error) =
                worktrees::remove_worktree(&repo.repository_path, &repo.worktree_path, force, false)
            {
                eprintln!(
                    "failed to remove task folder worktree {}: {}",
                    repo.worktree_path, error.detail
                );
                kept.push(Left {
                    path: repo.worktree_path,
                    why: error.detail,
                });
                continue;
            }
            if let Some(branch) = branch_to_delete {
                let _ = worktrees::delete_branch(&repo.repository_path, branch);
            }
        }
        let held_by_other = holders
            .iter()
            .any(|holder| !same_path(holder, wt) && workspace_folders::within(wt, holder));
        if !held_by_other {
            forget_within(&mut remaining, wt);
        }
    }

    let project_path = Path::new(&task_folder.project_path);
    let project_holds_kept = kept
        .iter()
        .any(|left| workspace_folders::within(Path::new(&left.path), project_path));
    if task_folder.project_is_worktree {
        if project_holds_kept {
            if project_path.exists() {
                kept.push(Left {
                    path: task_folder.project_path.clone(),
                    why: HOLDS_KEPT.into(),
                });
            }
        } else if project_path.exists() {
            let rp = Path::new(&task_folder.project_root);
            let branch_to_delete = delete_branch.filter(|_| {
                !keep_branch_in.iter().any(|p| same_path(p, rp))
                    && delete_branch_in
                        .is_none_or(|allowed| allowed.iter().any(|p| same_path(p, rp)))
            });
            if let Err(error) = worktrees::remove_worktree(
                &task_folder.project_root,
                &task_folder.project_path,
                force,
                false,
            ) {
                eprintln!(
                    "failed to remove task folder project worktree {}: {}",
                    task_folder.project_path, error.detail
                );
                kept.push(Left {
                    path: task_folder.project_path.clone(),
                    why: error.detail,
                });
            } else if let Some(branch) = branch_to_delete {
                let _ = worktrees::delete_branch(&task_folder.project_root, branch);
            }
        } else if laid_out {
            let _ = worktrees::prune_worktrees(
                &task_folder.project_root,
                Some(&task_folder.project_path),
            );
        }
    } else if !project_holds_kept {
        let mut gone = holds_only_links(project_path) && remove_links(project_path);
        if !gone && force {
            gone = fs::remove_dir_all(project_path).is_ok();
        }
        if !gone && project_path.exists() {
            kept.push(Left {
                path: task_folder.project_path.clone(),
                why: ONLY_HERE.into(),
            });
        }
    }

    if kept.is_empty() {
        let root_path = Path::new(&task_folder.root);
        let mut gone = remove_links(root_path);
        if !gone && force {
            gone = fs::remove_dir_all(root_path).is_ok();
        }
        if !gone && root_path.exists() {
            // Files made only here, by a person or a command: the folder stays
            // known, so it can be removed later.
            kept.push(Left {
                path: task_folder.root.clone(),
                why: ONLY_HERE.into(),
            });
        } else if forget {
            FAILED_CREATIONS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&task_folder.root);
            if let Some(chat) = &state.chat {
                let _ = task_folder_store::remove(&chat.writer, &task_folder.root);
            }
        }
    }
    if !kept.is_empty()
        && forget
        && let Some(chat) = &state.chat
    {
        let mut snapshot = task_folder.clone();
        snapshot.repositories = remaining;
        let _ = task_folder_store::put(&chat.writer, &snapshot, &time::now_iso_utc());
    }
    kept
}

/// Removes a task folder when launch rolls back (after cancellation or a failed
/// setup script), holding the workspace lease so a concurrent repository add
/// finishes first. Returns `true` only when every checkout was removed.
pub(crate) fn remove_for_rollback(
    state: &AppState,
    root: &str,
    branch: Option<&str>,
    delete_branch_in: Option<&HashSet<PathBuf>>,
    permission: &dyn Fn() -> ProjectCommandsPermission,
    is_shared: impl FnOnce(&[String]) -> bool,
) -> bool {
    let Some(db_path) = state.db_path.as_deref() else {
        return false;
    };
    let Ok(Some(task_folder)) = task_folder_store::find_containing(db_path, root) else {
        return false;
    };
    let _guard = crate::worktree_lease::hold_blocking(&task_folder.project_path);
    let Ok(Some(current)) = task_folder_store::find_containing(db_path, root) else {
        return false;
    };
    let mut paths = vec![current.root.clone(), current.project_path.clone()];
    for repo in &current.repositories {
        paths.push(repo.worktree_path.clone());
    }
    if is_shared(&paths) {
        return false;
    }
    // Never force-remove a checkout that gained uncommitted or untracked files.
    let teardown = Teardown {
        permission,
        check_unused: &|| Ok(()),
    };
    let kept = remove_folder_locked(
        state,
        &current,
        false,
        true,
        branch,
        delete_branch_in,
        &teardown,
    );
    if !kept.is_empty() {
        eprintln!(
            "failed to fully roll back task folder {root}: kept {}",
            listed(&kept)
        );
        return false;
    }
    true
}

/// Removes the task folder `root` just made, with its branch `branch`.
pub(crate) fn remove_created(
    state: &AppState,
    root: &str,
    branch: &str,
    permission: &dyn Fn() -> ProjectCommandsPermission,
) {
    let Some(db_path) = state.db_path.as_deref() else {
        return;
    };
    let Ok(Some(found)) = task_folder_store::find_containing(db_path, root) else {
        return;
    };
    let _guard = crate::worktree_lease::hold_blocking(&found.project_path);
    let teardown = Teardown {
        permission,
        check_unused: &|| Ok(()),
    };
    let kept = remove_folder_locked(state, &found, true, true, Some(branch), None, &teardown);
    if !kept.is_empty() {
        eprintln!("failed to remove task folder {root}: kept {}", listed(&kept));
    }
}

/// Removes the task folder holding `target`, if `target` is that folder or its
/// project folder, as `TaskFolders.removeWorktree` does. `None` for any other
/// path. `check` refuses a folder something still uses, given every checkout.
pub(crate) fn remove_at(
    state: &AppState,
    target: &str,
    force: bool,
    permission: &dyn Fn() -> ProjectCommandsPermission,
    check: &dyn Fn(&[String]) -> Result<(), String>,
) -> Option<Result<(), String>> {
    let db_path = state.db_path.as_deref()?;
    let found = match task_folder_store::find_containing(db_path, target) {
        Ok(found) => found?,
        Err(_) => return Some(Err("Could not read task folders.".to_string())),
    };
    let named = |folder: &TaskFolder| {
        [&folder.root, &folder.project_path]
            .into_iter()
            .any(|path| same_path(Path::new(path), Path::new(target)))
    };
    if !named(&found) {
        return None;
    }
    let _guard = crate::worktree_lease::hold_blocking(&found.project_path);
    let current = task_folder_store::find_containing(db_path, target)
        .ok()
        .flatten()
        .filter(|folder| named(folder));
    let Some(current) = current else {
        return Some(Ok(()));
    };
    let mut paths = vec![current.root.clone()];
    paths.extend(
        current
            .repositories
            .iter()
            .map(|repository| repository.worktree_path.clone()),
    );
    let check_unused = || check(&paths);
    if let Err(reason) = check_unused() {
        return Some(Err(reason));
    }
    let teardown = Teardown {
        permission,
        check_unused: &check_unused,
    };
    let kept = remove_folder_locked(state, &current, force, true, None, None, &teardown);
    Some(if kept.is_empty() {
        Ok(())
    } else {
        Err(format!("Kept {}.", listed(&kept)))
    })
}

/// Renames `old_branch` across every checkout in the task folder. On any
/// failure, rolls back every already-renamed checkout to `old_branch`.
pub(crate) fn rename_branch(
    state: &AppState,
    root: &str,
    old_branch: &str,
    new_branch: &str,
) -> Result<String, String> {
    let db_path = state
        .db_path
        .as_deref()
        .ok_or_else(|| "Could not read task folders.".to_string())?;
    let found = task_folder_store::find_containing(db_path, root)
        .map_err(|_| "Could not read task folders.".to_string())?
        .ok_or_else(|| format!("\"{root}\" is not inside a task folder."))?;
    let _guard = crate::worktree_lease::hold_blocking(&found.project_path);
    let task_folder = task_folder_store::find_containing(db_path, root)
        .map_err(|_| "Could not read task folders.".to_string())?
        .ok_or_else(|| format!("\"{root}\" is not inside a task folder."))?;
    if old_branch == new_branch {
        return Ok(old_branch.to_string());
    }
    let mut cwds: Vec<PathBuf> = Vec::new();
    if task_folder.project_is_worktree {
        cwds.push(PathBuf::from(&task_folder.project_path));
    }
    for repo in &task_folder.repositories {
        cwds.push(PathBuf::from(&repo.worktree_path));
    }
    if cwds.is_empty() {
        return Ok(old_branch.to_string());
    }
    let lists: Vec<Vec<String>> = list_branches_in(&cwds)?
        .into_iter()
        .map(|list| list.into_iter().filter(|b| b != old_branch).collect())
        .collect();
    let target = free_branch_name(new_branch, &lists);
    let mut renamed: Vec<PathBuf> = Vec::new();
    for cwd in &cwds {
        let cwd_str = cwd.to_string_lossy();
        match launch::rename_branch(&cwd_str, old_branch, &target) {
            Ok(actual) if actual == target => renamed.push(cwd.clone()),
            Ok(actual) => {
                let _ = launch::rename_branch(&cwd_str, &actual, old_branch);
                for done in renamed.into_iter().rev() {
                    let _ = launch::rename_branch(&done.to_string_lossy(), &target, old_branch);
                }
                return Err(format!(
                    "Could not rename the branch: {target} was taken concurrently in {cwd_str}."
                ));
            }
            Err(error) => {
                for done in renamed.into_iter().rev() {
                    let _ = launch::rename_branch(&done.to_string_lossy(), &target, old_branch);
                }
                return Err(format!("Could not rename the branch: {}", error.detail));
            }
        }
    }
    Ok(target)
}

/// `TaskFolders.create`: creates a task folder containing every planned
/// repository (or runs an approved, exact-text `worktreeLayout.create` command).
/// On any non-optional failure, rolls back every created checkout, branch
/// created by this attempt, link, directory, and DB row.
#[allow(clippy::too_many_arguments)]
pub(crate) fn create(
    state: &AppState,
    task_plan: &TaskFolderPlan,
    requested_branch: &str,
    project_start: (&str, &str),
    base_branch: Option<&str>,
    start_from_origin: bool,
    permission: &dyn Fn() -> ProjectCommandsPermission,
    policy_allows: bool,
    on_claimed: impl FnOnce(&TaskFolder, &str),
) -> Result<CreatedTaskFolder, String> {
    let chat = state
        .chat
        .as_ref()
        .ok_or_else(|| "Changes are not available on this server.".to_string())?;
    let db_path = state
        .db_path
        .as_deref()
        .ok_or_else(|| "Could not read the project.".to_string())?;

    let repo_paths: Vec<PathBuf> = task_plan
        .repositories
        .iter()
        .map(|r| r.path.clone())
        .collect();
    let repo_branch_lists = list_branches_in(&repo_paths)?;
    let project_branch_list = if task_plan.project_is_repository {
        launch::local_branch_names(&task_plan.project_root.to_string_lossy())
            .map_err(|failure| format!("Could not list branches: {}", failure.detail))?
    } else {
        Vec::new()
    };
    let mut all_lists = repo_branch_lists.clone();
    all_lists.push(project_branch_list.clone());
    let adjusted = if crate::launch_worktree::is_temporary_branch(requested_branch)
        && nests_under_any(requested_branch, &all_lists)
    {
        requested_branch.replace('/', "-")
    } else {
        requested_branch.to_string()
    };
    let branch = if project_branch_list
        .iter()
        .any(|existing| collides(existing, &adjusted))
    {
        adjusted
    } else {
        free_branch_name(&adjusted, &all_lists)
    };

    let root = allocate_root(state, task_plan, &branch)?;
    let root_str = root.to_string_lossy().into_owned();
    FAILED_CREATIONS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&root_str);

    let normalized_base = normalize_base_branch(base_branch);
    let rel_project = node_paths::relative(&task_plan.anchor, &task_plan.project_root);
    let project_path = node_paths::resolve(&root, &rel_project);
    let empty = TaskFolder {
        root: root_str.clone(),
        project_id: task_plan.project_id.clone(),
        project_root: task_plan.project_root.to_string_lossy().into_owned(),
        anchor: task_plan.anchor.to_string_lossy().into_owned(),
        project_path: project_path.to_string_lossy().into_owned(),
        project_is_worktree: task_plan.project_is_repository,
        repositories: Vec::new(),
        base_branch: normalized_base,
    };

    let mut checked_out_from = Vec::new();
    if task_plan.project_is_repository {
        checked_out_from.push(task_plan.project_root.clone());
    }
    checked_out_from.extend(task_plan.tracked_repositories.iter().cloned());

    let mut branch_missing_in: HashSet<PathBuf> = task_plan
        .repositories
        .iter()
        .enumerate()
        .filter(|(idx, _)| !repo_branch_lists[*idx].contains(&branch))
        .map(|(_, repo)| repo.path.clone())
        .collect();
    if task_plan.project_is_repository && !project_branch_list.contains(&branch) {
        branch_missing_in.insert(task_plan.project_root.clone());
    }

    let mut created_repos: Vec<TaskFolderRepository> = Vec::new();
    let mut had_branch: HashSet<PathBuf> = HashSet::new();
    let mut branch_made_in: HashSet<PathBuf> = HashSet::new();
    let mut layout_started = false;
    let mut skipped_details: Vec<String> = Vec::new();

    let result = (|| -> Result<CreatedTaskFolder, String> {
        fs::create_dir_all(&root)
            .map_err(|error| format!("Could not create the worktree folder: {error}"))?;
        task_folder_store::put(&chat.writer, &empty, &time::now_iso_utc())?;
        on_claimed(&empty, &branch);

        // Layout command path: MUST clear exact-text approval, permission, and policy first.
        if let Some(layout_check) = check_layout_command(
            db_path,
            &task_plan.project_id,
            &task_plan.project_root,
            "create",
            permission(),
            policy_allows,
        ) {
            let cleared = layout_check.map_err(|refusal| layout_refused_detail(&refusal))?;
            let ran = run_layout_command(
                db_path,
                &task_plan.project_id,
                &task_plan.project_root,
                "create",
                &cleared,
                permission,
                policy_allows,
                &|| true,
                &empty,
                &branch,
                base_branch,
                &repo_paths,
                || {
                    if let Ok(before) = list_branches_in(&checked_out_from) {
                        for (repo_path, list) in checked_out_from.iter().zip(before.iter()) {
                            if list.contains(&branch) {
                                had_branch.insert(repo_path.clone());
                            } else {
                                branch_made_in.insert(repo_path.clone());
                            }
                        }
                    }
                    layout_started = true;
                },
            );
            // Adopt anything the layout command created where a tracked repo belongs,
            // even on failure, so rollback removes it cleanly instead of leaking it.
            let mut refused = Vec::new();
            for repo_path in &task_plan.tracked_repositories {
                let wt_path = mapped(&empty, repo_path);
                if !is_repository(&wt_path) {
                    continue;
                }
                match unadoptable(repo_path, &wt_path, &branch) {
                    None => created_repos.push(TaskFolderRepository {
                        repository_path: repo_path.to_string_lossy().into_owned(),
                        worktree_path: wt_path.to_string_lossy().into_owned(),
                        name: repo_path
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default(),
                    }),
                    Some(reason) => refused.push(reason),
                }
            }
            ran?;
            if !project_path.exists() {
                return Err(format!(
                    "The project's worktree layout command left no folder at {}.",
                    project_path.display()
                ));
            }
            if task_plan.project_is_repository
                && is_repository(&project_path)
                && let Some(reason) = unadoptable(&task_plan.project_root, &project_path, &branch)
            {
                refused.push(reason);
            }
            if !refused.is_empty() {
                return Err(format!(
                    "The project's worktree layout command must make each checkout with git worktree add on the thread's branch: {}.",
                    refused.join("; ")
                ));
            }
            let final_folder = TaskFolder {
                project_is_worktree: task_plan.project_is_repository
                    && is_repository(&project_path),
                repositories: created_repos.clone(),
                ..empty.clone()
            };
            task_folder_store::put(&chat.writer, &final_folder, &time::now_iso_utc())?;
            return Ok(CreatedTaskFolder {
                task_folder: final_folder,
                branch: branch.clone(),
                existing_branch_in: had_branch.clone(),
                skipped_details: Vec::new(),
                laid_out: true,
                repositories_from_origin: false,
            });
        }

        let chosen = Chosen::read(state, Some(&task_plan.project_id));
        if task_plan.project_is_repository {
            if let Some(parent) = project_path.parent() {
                fs::create_dir_all(parent).map_err(|error| error.to_string())?;
            }
            let root_repo = task_plan.project_root.to_string_lossy();
            let wt_str = project_path.to_string_lossy();
            let res = chosen.create(
                &root_repo,
                project_start.0,
                Some(&branch),
                Some(project_start.1),
                Some(&wt_str),
                None,
            );
            if branch_missing_in.contains(&task_plan.project_root)
                && made_the_branch(res.as_ref().err().map(|error| error.detail.as_str()))
            {
                branch_made_in.insert(task_plan.project_root.clone());
            }
            res.map_err(|error| error.detail)?;
        } else {
            link_folder(
                &task_plan.project_root,
                &project_path,
                &task_plan.tracked_repositories,
            )
            .map_err(|error| format!("Could not link the project folder: {error}"))?;
        }

        let mut ordered = task_plan.repositories.clone();
        ordered.sort_by_key(|repo| depth_of(&repo.path));
        let mut skipped: Vec<PathBuf> = Vec::new();
        let mut first_optional_err: Option<String> = None;
        let mut repositories_from_origin = false;
        for repo in &ordered {
            if skipped
                .iter()
                .any(|outer| workspace_folders::within(&repo.path, outer))
            {
                skipped.push(repo.path.clone());
                continue;
            }
            let wt_path = mapped(&empty, &repo.path);
            let repo_str = repo.path.to_string_lossy().into_owned();
            let wt_str = wt_path.to_string_lossy().into_owned();
            let had_branch_already = !branch_missing_in.contains(&repo.path);
            let res = (|| -> Result<(), String> {
                if let Some(parent) = wt_path.parent() {
                    fs::create_dir_all(parent).map_err(|error| error.to_string())?;
                }
                if had_branch_already {
                    chosen
                        .create(&repo_str, &branch, None, None, Some(&wt_str), None)
                        .map(|_| ())
                        .map_err(|error| error.detail)
                } else {
                    let start = repository_start(
                        &repo_str,
                        start_from_origin,
                        empty.base_branch.as_deref(),
                    );
                    let res = chosen.create(
                        &repo_str,
                        &start.ref_name,
                        Some(&branch),
                        Some(&start.base_ref_name),
                        Some(&wt_str),
                        None,
                    );
                    branch_made_in.insert(repo.path.clone());
                    repositories_from_origin |= res.is_ok() && start.from_origin;
                    res.map(|_| ()).map_err(|error| error.detail)
                }
            })();
            match res {
                Ok(()) => created_repos.push(TaskFolderRepository {
                    repository_path: repo_str,
                    worktree_path: wt_str,
                    name: repo.name.clone(),
                }),
                Err(detail) => {
                    let racing = is_already_exists_or_used(&detail);
                    let left_behind = occupied(&wt_path);
                    if left_behind && !racing {
                        remove_checkout(
                            &repo_str,
                            &wt_str,
                            (!had_branch_already).then_some(branch.as_str()),
                        );
                    }
                    if racing {
                        branch_made_in.remove(&repo.path);
                    }
                    let still_occupied = occupied(&wt_path);
                    let optional = task_plan
                        .optional_repositories
                        .iter()
                        .any(|opt| same_path(opt, &repo.path));
                    let message = format!("Could not create the {} worktree: {detail}", repo.name);
                    if optional && !still_occupied {
                        branch_made_in.remove(&repo.path);
                        skipped.push(repo.path.clone());
                        skipped_details.push(message.clone());
                        if first_optional_err.is_none() {
                            first_optional_err = Some(message);
                        }
                    } else {
                        return Err(message);
                    }
                }
            }
        }
        if !task_plan.project_is_repository
            && created_repos.is_empty()
            && let Some(err) = first_optional_err
        {
            return Err(err);
        }
        let final_folder = TaskFolder {
            repositories: created_repos.clone(),
            ..empty.clone()
        };
        task_folder_store::put(&chat.writer, &final_folder, &time::now_iso_utc())?;
        Ok(CreatedTaskFolder {
            task_folder: final_folder,
            branch: branch.clone(),
            existing_branch_in: had_branch.clone(),
            skipped_details,
            laid_out: false,
            repositories_from_origin,
        })
    })();

    if let Err(error) = result {
        FAILED_CREATIONS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                root_str.clone(),
                FailedCreation {
                    layout_started,
                    had_branch: had_branch.clone(),
                },
            );
        let partial = TaskFolder {
            repositories: created_repos,
            ..empty
        };
        let _ = task_folder_store::put(&chat.writer, &partial, &time::now_iso_utc());
        let teardown = Teardown {
            permission,
            check_unused: &|| Ok(()),
        };
        let kept =
            remove_folder_locked(state, &partial, true, true, Some(&branch), None, &teardown);
        if !kept.is_empty() {
            eprintln!(
                "failed task folder was not fully removed ({root_str}): {}",
                listed(&kept)
            );
        }
        if layout_started {
            for cwd in &checked_out_from {
                let wt = mapped(&partial, cwd);
                let _ =
                    worktrees::prune_worktrees(&cwd.to_string_lossy(), Some(&wt.to_string_lossy()));
            }
        }
        for cwd in branch_made_in {
            let _ = worktrees::delete_branch(&cwd.to_string_lossy(), &branch);
        }
        return Err(error);
    }
    result
}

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

/// Whether a branch that was missing is this call's to delete after `failure`:
/// not when Git found it already there, made meanwhile by someone else.
fn made_the_branch(failure: Option<&str>) -> bool {
    !failure.is_some_and(is_already_exists_or_used)
}

fn is_already_exists_or_used(detail: &str) -> bool {
    let lower = detail.to_lowercase();
    lower.contains("already exists")
        || lower.contains("already used by worktree")
        || lower.contains("is already checked out")
        || lower.contains("cannot lock ref")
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
        ocean_windows::create_junction(target, source)
    } else {
        std::os::windows::fs::symlink_file(source, target)
    }
}

#[cfg(not(windows))]
fn link_entry(source: &Path, target: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(source, target)
}

#[cfg(windows)]
fn is_link_or_reparse(target: &Path, meta: &fs::Metadata) -> bool {
    meta.file_type().is_symlink() || ocean_windows::is_reparse_point(target)
}

#[cfg(not(windows))]
fn is_link_or_reparse(_target: &Path, meta: &fs::Metadata) -> bool {
    meta.file_type().is_symlink()
}

fn remove_link(target: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(target)?;
    if cfg!(windows) && is_link_or_reparse(target, &meta) {
        // On Windows, `symlink_metadata().is_dir()` is false for directory junctions
        // and `is_symlink()` can be false for some reparse points.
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
    from_origin: bool,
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
                    from_origin: true,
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
            from_origin: false,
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
        from_origin: false,
    })
}

fn remove_checkout(repository_path: &str, worktree_path: &str, delete_branch: Option<&str>) {
    if let Err(error) = worktrees::remove_worktree(repository_path, worktree_path, true, false) {
        eprintln!(
            "failed to remove task folder worktree {worktree_path}: {}",
            error.detail
        );
    }
    if let Some(branch) = delete_branch
        && let Err(error) = worktrees::delete_branch(repository_path, branch)
    {
        eprintln!(
            "failed to delete task folder branch {branch} in {repository_path}: {}",
            error.detail
        );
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
    let found =
        task_folder_store::find_containing(db_path, worktree_path).map_err(|_| read_failed())?;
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
        .filter(|thread| {
            !thread.deleted && thread.worktree_path.is_some() && thread.branch.is_some()
        })
        .ok_or_else(|| refuse("This thread does not work in a worktree.".to_string()))?;
    let start_from_origin =
        start_from_origin.unwrap_or_else(|| start_from_origin_setting(state, &thread.project_id));
    let worktree = thread
        .worktree_path
        .as_deref()
        .unwrap_or_default()
        .to_string();
    let find_folder = |target: &str| {
        let target = target.to_string();
        chat.writer
            .run(move |conn| task_folder_store::find_containing_conn(conn, &target))
            .map_err(|_| read_failed())?
            .map_err(|_| read_failed())
    };
    let found = find_folder(&worktree)?
        .ok_or_else(|| refuse(format!("\"{worktree}\" is not inside a task folder.")))?;

    let _guard = crate::worktree_lease::hold_blocking(&found.project_path);

    // Re-read under the lease: the thread or folder may have changed while waiting.
    let current_thread = read_thread(thread_id)?
        .filter(|thread| {
            !thread.deleted && thread.worktree_path.is_some() && thread.branch.is_some()
        })
        .ok_or_else(|| refuse("This thread does not work in a worktree.".to_string()))?;
    let task_folder = find_folder(&found.root)?
        .ok_or_else(|| refuse(format!("\"{}\" is not inside a task folder.", found.root)))?;
    let current_worktree = current_thread.worktree_path.as_deref().unwrap_or_default();
    let current_folder = find_folder(current_worktree)?;
    if current_folder.as_ref().map(|folder| folder.root.as_str()) != Some(task_folder.root.as_str())
    {
        return Err(refuse(
            "This thread does not work in a worktree.".to_string(),
        ));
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
    let tracked = workspace_folders::merge(workspace_folders::discover(project_root), &tracked_raw);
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
    let relink = || {
        if was_linked {
            let _ = fs::remove_dir(&worktree_path);
            let _ = link_entry(&repository_path, &worktree_path);
        }
    };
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
        relink();
        return Err(refuse(format!(
            "{} already holds files, so no worktree can go there.",
            worktree_path.display()
        )));
    }

    let repo_str = repository_path.to_string_lossy().into_owned();
    let wt_str = worktree_path.to_string_lossy().into_owned();
    let existing = match launch::local_branch_names(&repo_str) {
        Ok(names) => names.contains(&branch),
        Err(failure) => {
            relink();
            return Err(refuse(format!(
                "Could not list branches: {}",
                failure.detail
            )));
        }
    };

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
        let racing = is_already_exists_or_used(&detail);
        // Git keeps a worktree whose post-checkout hook failed; roll back only
        // a worktree/branch this call actually created (never a racing one).
        if occupied(&worktree_path)
            && !racing
            && linked_git_dir(&repository_path, &worktree_path).is_some()
        {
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
pub(crate) struct ClearedLayoutCommand {
    text: String,
}

impl ClearedLayoutCommand {
    pub(crate) fn text(&self) -> &str {
        &self.text
    }
}

/// Whether `caller` may run a project's `worktreeLayout` command.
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
            return Some(Err(
                "which this request is not permitted to run.".to_string()
            ));
        }
        ProjectCommandsPermission::AgentBelowFullAccess => {
            return Some(Err(
                "which an agent can only have run from a thread in Full access. Switch the calling thread to Full access, or start the worktree thread yourself.".to_string(),
            ));
        }
        ProjectCommandsPermission::Permitted => {}
    }
    if !policy_allows {
        return Some(Err(
            "and policy denies project worktree layout commands.".to_string()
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
            check_layout_command(
                &db_path,
                "p1",
                &dir,
                "create",
                ProjectCommandsPermission::Permitted,
                true
            ),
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
            check_layout_command(
                &db_path,
                "p1",
                &dir,
                "create",
                ProjectCommandsPermission::AgentBelowFullAccess,
                true
            ),
            Some(Err(_))
        ));
        assert!(matches!(
            check_layout_command(
                &db_path,
                "p1",
                &dir,
                "create",
                ProjectCommandsPermission::Permitted,
                false
            ),
            Some(Err(_))
        ));
        // Different kind stays unapproved.
        assert!(matches!(
            check_layout_command(
                &db_path,
                "p1",
                &dir,
                "remove",
                ProjectCommandsPermission::Permitted,
                true
            ),
            Some(Err(_))
        ));
        // One changed character invalidates the approval.
        fs::write(
            dir.join("ocean.json"),
            r#"{"worktreeLayout":{"create":"echo ok!"}}"#,
        )
        .unwrap();
        assert!(matches!(
            check_layout_command(
                &db_path,
                "p1",
                &dir,
                "create",
                ProjectCommandsPermission::Permitted,
                true
            ),
            Some(Err(_))
        ));
        drop(conn);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn link_entry_handles_cmd_metacharacters_and_remove_link_preserves_target() {
        let base = std::env::temp_dir().join(format!("ocean-tf-h1-{}", uuid::Uuid::new_v4()));
        let target = base.join("a & b ^ c %PATH% !VAR! spaces");
        let link = base.join("link & ^ %PATH% !x! dir");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("keep.txt"), b"keep").unwrap();

        link_entry(&target, &link).unwrap();
        assert_eq!(fs::read(link.join("keep.txt")).unwrap(), b"keep");
        remove_link(&link).unwrap();
        assert!(!link.exists());
        assert_eq!(fs::read(target.join("keep.txt")).unwrap(), b"keep");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn a_branch_made_meanwhile_is_not_this_calls_to_delete() {
        let base = std::env::temp_dir().join(format!("ocean-tf-m4-{}", uuid::Uuid::new_v4()));
        let repo = base.join("repo");
        fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .current_dir(&repo)
                .args(args)
                .output()
                .unwrap()
        };
        git(&["init", "-b", "main"]);
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "--allow-empty",
            "-m",
            "first",
        ]);
        git(&["branch", "taken"]);
        let refused = git(&[
            "worktree",
            "add",
            "-b",
            "taken",
            &base.join("wt").to_string_lossy(),
            "main",
        ]);
        assert!(!refused.status.success());
        assert!(!made_the_branch(Some(&String::from_utf8_lossy(
            &refused.stderr
        ))));
        assert!(made_the_branch(Some("error: post-checkout hook failed")));
        assert!(made_the_branch(None));
        let _ = fs::remove_dir_all(&base);
    }
}
