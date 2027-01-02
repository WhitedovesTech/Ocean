//! Launching a thread that needs a workspace prepared first: the checks Node
//! makes before it accepts one, and the preparation that follows in the
//! background (`orchestration-v2/ThreadLaunchService.ts`).

use std::{
    collections::HashSet,
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use ocean_git::{launch as git, refs, worktrees};
use serde_json::{Value, json};
use tokio::runtime::Handle;

use crate::{
    agent_access, setup_script, state::AppState, task_folders, worktree_rpc::Chosen,
    worktree_setup as tracker,
};

const STAGES: [&str; 5] = ["fetch", "checkout", "submodules", "setup-script", "agent"];

#[derive(Debug, Clone)]
pub(crate) struct Project {
    pub id: String,
    pub title: String,
    pub root: String,
    pub scripts: Value,
    /// The folders it tracks besides its own.
    pub folders: Value,
}

/// What is left to do once the thread and its preparing run are stored.
#[derive(Debug, Clone)]
pub(crate) struct Preparation {
    pub command_id: String,
    pub thread_id: String,
    pub run_id: Option<String>,
    pub project: Project,
    /// `worktree` or `existing_worktree`.
    pub strategy: Value,
    pub message: Option<Value>,
    pub project_check_started_at: Option<String>,
}

fn non_git(root: &str) -> bool {
    refs::is_repository(root) == Some(false)
}

/// `resolveClientWorkspaceStrategy`: a worktree request without a base.
/// `accepted` says this launch was stored before, so its retry replays.
pub(crate) fn resolve_strategy(
    project: &Project,
    strategy: &Value,
    accepted: bool,
) -> Result<Value, &'static str> {
    if strategy["type"] != "worktree" {
        return Ok(strategy.clone());
    }
    let mut resolved = strategy.clone();
    let plain_base = strategy["plainProjectBaseRef"].clone();
    if let Some(fields) = resolved.as_object_mut() {
        fields.remove("plainProjectBaseRef");
    }
    let base = strategy["baseRef"].as_str();
    let folders_slice = project.folders.as_array().map_or(&[][..], Vec::as_slice);
    let requested = task_folders::requested_repositories(strategy);
    let has_task_folder = task_folders::plan(
        &project.id,
        &project.title,
        std::path::Path::new(&project.root),
        folders_slice,
        requested.as_deref(),
        false,
        strategy["discoveredOptional"] == true,
    )
    .ok()
    .flatten()
    .is_some();
    if non_git(&project.root) && !has_task_folder {
        // A plain folder with no tracked repositories or layout has no checkout.
        return Ok(json!({ "type": "root" }));
    }
    if base.is_some() {
        return Ok(resolved);
    }
    if accepted {
        resolved["baseRef"] = if plain_base.is_string() {
            plain_base
        } else {
            json!("HEAD")
        };
        return Ok(resolved);
    }
    Err("Select a base branch before sending in New worktree mode.")
}

/// Node's `isTemporaryWorktreeBranch`: `ocean/<8 hex>`, its flat form, or
/// `ocean/<uuid>`.
pub(crate) fn is_temporary_branch(name: &str) -> bool {
    let name = name.trim().to_lowercase();
    let hex = |part: &str, length: usize| {
        part.len() == length && part.bytes().all(|byte| byte.is_ascii_hexdigit())
    };
    let Some(rest) = name.strip_prefix("ocean") else {
        return false;
    };
    if let Some(token) = rest.strip_prefix('-') {
        return hex(token, 8);
    }
    rest.strip_prefix('/').is_some_and(|token| {
        let parts: Vec<&str> = token.split('-').collect();
        hex(token, 8)
            || matches!(parts.as_slice(), [a, b, c, d, e]
                if hex(a, 8) && hex(b, 4) && hex(c, 4) && hex(d, 4) && hex(e, 12)
                    && c.starts_with('4') && d.starts_with(['8', '9', 'a', 'b']))
    })
}

/// `checkWorktreeBase`: refused before anything is made.
pub(crate) fn check_base(project: &Project, strategy: &Value) -> Result<(), String> {
    if strategy["type"] != "worktree" {
        return Ok(());
    }
    let Project { title, root, .. } = project;
    let folders_slice = project.folders.as_array().map_or(&[][..], Vec::as_slice);
    let requested = task_folders::requested_repositories(strategy);
    let task_plan = task_folders::plan(
        &project.id,
        title,
        std::path::Path::new(root),
        folders_slice,
        requested.as_deref(),
        false,
        strategy["discoveredOptional"] == true,
    )?;
    if let Some(plan) = &task_plan
        && !plan.project_is_repository
    {
        return Ok(());
    }
    let base = strategy["baseRef"].as_str().unwrap_or_default();
    if refs::checkout_root(root).is_none() {
        return Err(if refs::is_repository(root).is_none() {
            format!(
                "Git cannot use the repository of project \"{title}\" ({root}), so it cannot get a worktree. Check the repository's Git configuration, such as a core.worktree that points outside the project folder."
            )
        } else {
            format!("Project \"{title}\" ({root}) is not a Git repository.")
        });
    }
    let previous = |name: &str| {
        // `git worktree add` reads `-` as the previous checkout.
        if name == "-" {
            "@{-1}".to_string()
        } else {
            name.to_string()
        }
    };
    let resolves_in = || -> Result<bool, refs::Failed> {
        if strategy["startFromOrigin"] == true
            && let Some(remote) = git::remote_base(root, base)?
            && git::fetch_base(root, &remote)?.is_some()
        {
            return Ok(true);
        }
        if git::has_ref_named(root, base)? {
            return Ok(true);
        }
        Ok(!git::has_commit(root, "HEAD")?)
    };
    // `:/text` is a commit search, which cannot be asked for a commit type.
    let resolves = base.starts_with(':')
        || git::has_commit(root, &previous(base)).unwrap_or(true)
        || resolves_in().unwrap_or(true);
    if !resolves {
        return Err(format!(
            "Base ref \"{base}\" does not resolve to a commit in project \"{title}\" ({root})."
        ));
    }
    let Some(branch) = strategy["branch"].as_str() else {
        return Ok(());
    };
    let local = git::local_branch_names(root).unwrap_or_default();
    if local.iter().any(|existing| existing == branch) {
        return Err(format!(
            "Branch \"{branch}\" already exists in project \"{title}\"."
        ));
    }
    // Temporary names that collide are flattened later.
    if is_temporary_branch(branch) {
        return Ok(());
    }
    if let Some(other) = local.iter().find(|existing| {
        existing.starts_with(&format!("{branch}/")) || branch.starts_with(&format!("{existing}/"))
    }) {
        return Err(format!(
            "Branch \"{branch}\" cannot be created in project \"{title}\": branch \"{other}\" exists."
        ));
    }
    Ok(())
}

/// `sanitizeBranchFragment` of `packages/shared/src/git.ts`.
pub(crate) fn branch_fragment(raw: &str) -> String {
    let folded = crate::managed_folders::fold_latin(raw)
        .trim()
        .to_lowercase();
    let mut out = String::new();
    for c in folded.chars().filter(|c| !matches!(c, '\'' | '"' | '`')) {
        let c = if c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '/' | '_' | '-') {
            c
        } else {
            '-'
        };
        if (c == '/' || c == '-') && out.ends_with(c) {
            continue;
        }
        out.push(c);
    }
    let cut: String = out.trim_matches(['/', '_', '-']).chars().take(64).collect();
    let cut = cut.trim_end_matches(['.', '/', '_', '-']);
    if cut.is_empty() {
        "update".to_string()
    } else {
        cut.to_string()
    }
}

/// A model's answer in the form the naming mode wants.
fn generated_branch(raw: &str, mode: &str, prefix: &str) -> String {
    match mode {
        "custom" => raw.trim().to_string(),
        "static" => formatted_branch(&branch_fragment(raw), mode, prefix),
        _ => branch_fragment(raw),
    }
}

/// `branchNameFromTitle`: none for a title in other letters than Latin ones.
fn branch_from_title(title: &str) -> Option<String> {
    let folded = crate::managed_folders::fold_latin(title).to_lowercase();
    if folded
        .chars()
        .any(|c| c.is_alphabetic() && !c.is_ascii_lowercase())
        || !folded.chars().any(|c| c.is_ascii_lowercase())
    {
        return None;
    }
    let name = branch_fragment(title).replace('/', "-");
    if name.len() <= 40 {
        return Some(name);
    }
    let mut cut: String = name.chars().take(41).collect();
    if let Some(at) = cut.rfind('-') {
        cut.truncate(at);
    }
    Some(cut.chars().take(40).collect())
}

/// A static or custom naming mode's form of a name.
pub(crate) fn formatted_branch(raw: &str, mode: &str, prefix: &str) -> String {
    if mode == "custom" {
        return raw.trim().to_string();
    }
    let prefix = prefix
        .split('/')
        .map(|part| {
            let mut clean = String::new();
            for c in part.chars() {
                let c = if c.is_ascii_alphanumeric() || c == '_' {
                    c
                } else {
                    '-'
                };
                if c != '-' || !clean.ends_with('-') {
                    clean.push(c);
                }
            }
            clean.trim_matches('-').to_string()
        })
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("/");
    if prefix.is_empty() {
        raw.to_string()
    } else {
        format!("{prefix}/{raw}")
    }
}

static SCHEDULED: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);

/// Runs the preparation on a thread of its own, once per launch at a time.
pub(crate) fn schedule(state: Arc<AppState>, runtime: Handle, preparation: Preparation) {
    let command = preparation.command_id.clone();
    if !SCHEDULED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(command.clone())
    {
        return;
    }
    // Held before the launch returns, so a move asked for next sees it.
    let hold =
        (preparation.strategy["type"] == "worktree").then(|| tracker::hold(&preparation.thread_id));
    let started = thread::Builder::new()
        .name("ocean-prepare".into())
        .spawn(move || {
            prepare(&state, &runtime, &preparation, hold);
            SCHEDULED
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&preparation.command_id);
        });
    if let Err(error) = started {
        eprintln!("preparing a thread failed to start: {error}");
    }
}

enum Stop {
    Cancelled,
    Failed(String),
}

fn during(step: &str, cause: impl std::fmt::Display) -> Stop {
    Stop::Failed(format!(
        "Workspace preparation failed during {step}: {cause}"
    ))
}

pub(crate) fn git_message(error: &refs::GitFailure) -> String {
    let reason = error
        .reason
        .map_or_else(String::new, |reason| format!(" ({reason})"));
    format!(
        "Git command failed in {} ({}): {}{reason}",
        error.operation, error.cwd, error.detail
    )
}

fn provision(error: refs::Failed) -> Stop {
    during("provision worktree", git_message(&error))
}

/// What the preparation has made so far, so a failure can undo it.
#[derive(Default)]
struct Made {
    worktree: Mutex<Option<String>>,
    task_folder_root: Mutex<Option<String>>,
    branch: Mutex<Option<String>>,
    existing_branch_in: Mutex<HashSet<std::path::PathBuf>>,
    recorded: AtomicBool,
    released: AtomicBool,
    hold: Mutex<Option<tracker::Hold>>,
}

/// How a new branch is named for this project.
struct Naming {
    mode: String,
    prefix: String,
    instructions: String,
}

impl Naming {
    fn read(settings: &Value, project: &str) -> Self {
        let chosen = |key: &str, fallback: &str| {
            project_setting(settings, project, key)
                .as_str()
                .unwrap_or(fallback)
                .to_string()
        };
        Self {
            mode: chosen("branchNamingMode", "static"),
            prefix: chosen("branchNamePrefix", "ocean"),
            instructions: chosen("branchNameInstructions", ""),
        }
    }
}

/// Starts writing the branch's name, so it overlaps the fetch and the checkout.
fn name_branch(
    state: &Arc<AppState>,
    runtime: &Handle,
    task: &Preparation,
    naming: &Naming,
    cwd: &str,
) -> Option<tokio::task::JoinHandle<Result<String, String>>> {
    let message = task.message.as_ref()?;
    let text = message["text"].as_str().unwrap_or_default();
    // A title somebody chose for the work gives the name without a model.
    if naming.mode == "static" {
        let chosen = thread_of(state, &task.thread_id).and_then(|thread| {
            let title = thread["title"].as_str()?;
            let chosen = thread["titleRenamed"] == true
                || thread["lineage"]["relationshipToParent"] == "subagent";
            let repeats = text
                .trim_start()
                .starts_with(title.strip_suffix("...").unwrap_or(title));
            (chosen && !repeats).then(|| branch_from_title(title))?
        });
        if let Some(name) = chosen {
            let name = formatted_branch(&name, "static", &naming.prefix);
            return Some(runtime.spawn(async move { Ok(name) }));
        }
    }
    let chat = state.chat.as_ref()?;
    let engine = chat.engine.clone();
    let project = task.project.id.clone();
    let request = json!({
        "cwd": cwd,
        "message": text,
        "attachments": message["attachments"],
        "mode": naming.mode,
        "instructions": naming.instructions,
    });
    let (mode, prefix) = (naming.mode.clone(), naming.prefix.clone());
    Some(runtime.spawn(async move {
        let raw = engine.branch_name(&project, request).await?;
        Ok(generated_branch(&raw, &mode, &prefix))
    }))
}

fn thread_of(state: &AppState, thread_id: &str) -> Option<Value> {
    let record = query(
        state,
        "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id = ?1",
        thread_id,
    )?;
    serde_json::from_str(&record).ok()
}

/// Threads in the same checkout that still show the old name.
fn sharing(state: &AppState, worktree: &str, old: &str, owner: &str) -> Vec<String> {
    let (worktree, old, owner) = (worktree.to_string(), old.to_string(), owner.to_string());
    let Some(chat) = &state.chat else {
        return Vec::new();
    };
    chat.writer
        .run(move |conn| {
            let mut statement = conn.prepare(
                "SELECT thread_id FROM orchestration_v2_projection_threads
                 WHERE deleted_at IS NULL AND thread_id <> ?3
                   AND json_extract(payload_json, '$.worktreePath') = ?1
                   AND json_extract(payload_json, '$.branch') = ?2",
            )?;
            statement
                .query_map([worktree, old, owner], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default()
}

/// Gives the worktree's temporary branch its generated name. A failure leaves
/// the old name and a note on the run.
fn rename_branch(
    state: &AppState,
    task: &Preparation,
    worktree: &str,
    old: &str,
    name: Result<String, String>,
) -> Option<String> {
    let renamed = name.and_then(|name| {
        git::rename_branch(worktree, old, &name).map_err(|error| git_message(&error))
    });
    let renamed = match renamed {
        Ok(renamed) => renamed,
        Err(detail) => {
            if let (Some(chat), Some(run)) = (&state.chat, &task.run_id)
                && let Err(error) =
                    chat.engine
                        .branch_not_renamed(&task.thread_id, run, old, &detail)
            {
                eprintln!("could not record the branch rename failure: {error}");
            }
            return None;
        }
    };
    let update = |thread: &str, suffix: &str, extra: Value| {
        let mut command = json!({
            "type": "thread.metadata.update",
            "commandId": format!("{}:branch-rename{suffix}", task.command_id),
            "threadId": thread,
            "branch": renamed,
            "expectedBranch": old,
            "expectedWorktreePath": worktree,
        });
        if let (Some(command), Value::Object(extra)) = (command.as_object_mut(), extra) {
            command.extend(extra);
        }
        if let Err(Stop::Failed(error)) = dispatch(state, "update thread", command) {
            eprintln!("thread worktree branch update failed: {error}");
        }
    };
    update(&task.thread_id, "", json!({ "worktreePath": worktree }));
    for thread in sharing(state, worktree, old, &task.thread_id) {
        update(&thread, &format!(":{thread}"), json!({}));
    }
    Some(renamed)
}

struct Following<'a> {
    thread: &'a str,
    cancel: &'a AtomicBool,
    made: &'a Made,
    branch: &'a str,
    submodules_told: Mutex<Option<Instant>>,
}

impl worktrees::Progress for Following<'_> {
    fn claimed(&self, path: &str) {
        *held(&self.made.worktree) = Some(path.to_string());
        *held(&self.made.branch) = Some(self.branch.to_string());
    }

    fn checkout_percent(&self, percent: u32) {
        tracker::percent(self.thread, percent);
    }

    fn submodules_started(&self) {
        tracker::status(self.thread, "checkout", "done", None);
        tracker::status(self.thread, "submodules", "running", None);
    }

    fn submodules_disabled(&self, from_project_file: bool) {
        let source = if from_project_file {
            "ocean.json"
        } else {
            "settings"
        };
        let detail = format!("disabled in {source}");
        tracker::status(self.thread, "submodules", "skipped", Some(&detail));
    }

    fn submodule_line(&self, line: &str) {
        let named = line
            .trim_start()
            .strip_prefix("Submodule path '")
            .and_then(|rest| rest.split_once("': ").map(|(path, _)| path));
        if let Some(path) = named {
            tracker::detail(self.thread, "submodules", path);
            return;
        }
        if !line.contains('%') {
            return;
        }
        // Git redraws on every percent; one update a second is enough.
        let mut told = held(&self.submodules_told);
        if told.is_some_and(|at| at.elapsed() < Duration::from_secs(1)) {
            return;
        }
        *told = Some(Instant::now());
        let words = line.split_whitespace().collect::<Vec<_>>().join(" ");
        tracker::detail(self.thread, "submodules", &words);
    }

    fn submodules_finished(&self, error: Option<&str>) {
        match error {
            None => tracker::status(self.thread, "submodules", "done", None),
            Some(detail) => {
                tracker::status(self.thread, "submodules", "warning", Some(detail));
            }
        }
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }
}

fn held<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn query(state: &AppState, sql: &'static str, id: &str) -> Option<String> {
    let id = id.to_string();
    state
        .chat
        .as_ref()?
        .writer
        .run(move |conn| {
            conn.query_row(sql, [id], |row| row.get::<_, Option<String>>(0))
                .ok()
                .flatten()
        })
        .ok()
        .flatten()
}

fn run_status(state: &AppState, run_id: &str) -> Option<String> {
    query(
        state,
        "SELECT status FROM orchestration_v2_projection_runs WHERE run_id = ?1",
        run_id,
    )
}

fn dispatch(state: &AppState, step: &str, command: Value) -> Result<(), Stop> {
    let chat = state
        .chat
        .as_ref()
        .ok_or_else(|| during(step, "no engine"))?;
    chat.engine
        .dispatch(command)
        .map(|_| ())
        .map_err(|error| during(step, error))
}

/// Settings a project may choose for itself.
fn project_setting<'a>(settings: &'a Value, project: &str, key: &str) -> &'a Value {
    let own = &settings["projectSettingsOverrides"][project][key];
    if own.is_null() { &settings[key] } else { own }
}

fn prepare(
    state: &Arc<AppState>,
    runtime: &Handle,
    task: &Preparation,
    hold: Option<tracker::Hold>,
) {
    let thread = task.thread_id.as_str();
    let worktree_launch = task.strategy["type"] == "worktree";
    let cancel = if worktree_launch {
        tracker::begin(
            thread,
            task.strategy["branch"].as_str(),
            task.strategy["baseRef"].as_str(),
            &STAGES,
            task.project_check_started_at.as_deref(),
        )
    } else {
        Arc::new(AtomicBool::new(false))
    };
    let made = Made {
        hold: Mutex::new(hold),
        ..Made::default()
    };
    let Err(stop) = run_steps(state, runtime, task, &cancel, &made) else {
        return;
    };
    let (phase, error) = match &stop {
        Stop::Cancelled => ("cancelled", None),
        Stop::Failed(detail) => ("failed", Some(detail.as_str())),
    };
    tracker::finish(thread, phase, error);
    let cancelled = matches!(stop, Stop::Cancelled);
    let path = held(&made.worktree).clone();
    if worktree_launch
        && let Some(path) = path
        && ((cancelled && !made.released.load(Ordering::SeqCst))
            || !made.recorded.load(Ordering::SeqCst))
    {
        roll_back(state, task, &path, held(&made.branch).as_deref(), &made);
    }
    let Some(run_id) = &task.run_id else {
        eprintln!("thread workspace preparation failed: {}", task.command_id);
        return;
    };
    let message = match stop {
        Stop::Cancelled => "Workspace preparation failed: Worktree setup cancelled.".to_string(),
        Stop::Failed(detail) => detail,
    };
    // A run that was stopped meanwhile is already settled.
    if run_status(state, run_id).as_deref() != Some("preparing") {
        return;
    }
    let failed = dispatch(
        state,
        "fail run",
        json!({
            "type": "prepared-run.fail",
            "commandId": format!("{}:fail", task.command_id),
            "threadId": thread,
            "runId": run_id,
            "failure": {
                "class": "validation_error",
                "message": bounded(&message),
                "code": null,
                "retryable": false,
            },
        }),
    );
    if let Err(Stop::Failed(error)) = failed {
        eprintln!("recording a failed preparation failed: {error}");
    }
}

/// A provider failure's message limit.
fn bounded(message: &str) -> String {
    message.chars().take(2_000).collect()
}

fn is_shared_paths(state: &AppState, owner_thread_id: &str, targets: &[String]) -> bool {
    let Some(chat) = state.chat.as_ref() else {
        // Doubt keeps the folder.
        return true;
    };
    let spellings = |value: &str| {
        let mut all = vec![value.to_string()];
        if !crate::path_safety::is_network_path(value)
            && let Ok(real) =
                crate::path_safety::canonicalize_strip_verbatim(std::path::Path::new(value))
        {
            all.push(real.to_string_lossy().into_owned());
        }
        all
    };
    let target_spellings: Vec<String> = targets
        .iter()
        .flat_map(|target| spellings(target))
        .collect();
    let owner = owner_thread_id.to_string();
    chat.writer
        .run(move |conn| {
            let mut threads_stmt = conn.prepare(
                "SELECT json_extract(payload_json, '$.worktreePath')
                 FROM orchestration_v2_projection_threads
                 WHERE deleted_at IS NULL AND thread_id <> ?1
                   AND json_extract(payload_json, '$.worktreePath') IS NOT NULL",
            )?;
            let thread_paths = threads_stmt
                .query_map([owner], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut projects_stmt = conn.prepare(
                "SELECT workspace_root FROM projection_projects WHERE deleted_at IS NULL",
            )?;
            let project_paths = projects_stmt
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok::<_, rusqlite::Error>(
                thread_paths
                    .iter()
                    .chain(project_paths.iter())
                    .any(|bound| {
                        let bound_spellings = spellings(bound);
                        target_spellings.iter().any(|target| {
                            bound_spellings.iter().any(|candidate| {
                                crate::worktree_rpc::same_or_inside(target, candidate)
                                    || crate::worktree_rpc::same_or_inside(candidate, target)
                            })
                        })
                    }),
            )
        })
        // A doubt keeps the folder.
        .map_or(true, |found| found.unwrap_or(true))
}

fn roll_back(state: &AppState, task: &Preparation, path: &str, branch: Option<&str>, made: &Made) {
    let task_folder_root = held(&made.task_folder_root).clone();
    roll_back_with(
        state,
        task,
        path,
        branch,
        made,
        task_folder_root.as_deref(),
        |targets| is_shared_paths(state, &task.thread_id, targets),
    );
}

fn roll_back_with(
    state: &AppState,
    task: &Preparation,
    path: &str,
    branch: Option<&str>,
    made: &Made,
    task_folder_root: Option<&str>,
    is_shared: impl FnOnce(&[String]) -> bool,
) {
    if let Some(tf_root) = task_folder_root {
        let existing = held(&made.existing_branch_in).clone();
        let allowed = if existing.is_empty() {
            None
        } else {
            let mut set = HashSet::new();
            let folders_slice = task
                .project
                .folders
                .as_array()
                .map_or(&[][..], Vec::as_slice);
            if let Ok(Some(plan)) = task_folders::plan(
                &task.project.id,
                &task.project.title,
                std::path::Path::new(&task.project.root),
                folders_slice,
                None,
                true,
                false,
            ) {
                if plan.project_is_repository && !existing.contains(&plan.project_root) {
                    set.insert(plan.project_root);
                }
                for repo in plan.tracked_repositories {
                    if !existing.contains(&repo) {
                        set.insert(repo);
                    }
                }
            }
            Some(set)
        };
        // `remove_for_rollback` acquires the task folder's workspace lease, checks
        // `is_shared` under it across all repositories, and avoids force removal.
        let permission = || {
            agent_access::project_commands_permission(
                state,
                &task.thread_id,
                task.run_id.as_deref(),
            )
        };
        if !task_folders::remove_for_rollback(
            state,
            tf_root,
            branch,
            allowed.as_ref(),
            &permission,
            is_shared,
        ) {
            return;
        }
    } else {
        let _lease = crate::worktree_lease::hold_blocking(path);
        if is_shared(&[path.to_string()]) {
            return;
        }
        let cwd = &task.project.root;
        // Never force-remove a worktree that gained uncommitted or untracked files.
        if let Err(error) = worktrees::remove_worktree(cwd, path, false, false) {
            eprintln!(
                "failed to remove an abandoned thread worktree: {}",
                error.detail
            );
            return;
        }
        if let Some(branch) = branch {
            let _ = worktrees::delete_branch(cwd, branch);
        }
    }
    let _ = dispatch(
        state,
        "update thread",
        json!({
            "type": "thread.metadata.update",
            "commandId": format!("{}:cancel-workspace", task.command_id),
            "threadId": task.thread_id,
            "expectedWorktreePath": if made.recorded.load(Ordering::SeqCst) {
                json!(path)
            } else {
                Value::Null
            },
            "worktreePath": null,
            "branch": null,
        }),
    );
}

/// The start of the new worktree: the commit to check out and the base it names.
fn fallback_base(root: &str, remote: Option<&str>) -> Option<(String, String)> {
    if let Some(remote) = remote
        && let Ok(Some(branch)) = git::default_branch(root, remote)
    {
        let base = git::RemoteBase {
            remote: remote.to_string(),
            branch: branch.clone(),
        };
        match git::fetch_base(root, &base) {
            Ok(Some((commit, name))) => return Some((commit, format!("refs/remotes/{name}"))),
            // The branch is gone and its tracking ref is stale.
            Ok(None) => {}
            Err(_) => {
                let tracking = format!("refs/remotes/{remote}/{branch}");
                if git::has_commit(root, &tracking).unwrap_or(false) {
                    return Some((tracking.clone(), tracking));
                }
            }
        }
    }
    if let Ok(Some(current)) = refs::current_branch(root) {
        return Some((current.clone(), current));
    }
    git::has_commit(root, "HEAD")
        .unwrap_or(false)
        .then(|| ("HEAD".to_string(), "HEAD".to_string()))
}

fn primary_remote(root: &str) -> Option<String> {
    ocean_git::worktrees::primary_remote(root)
}

fn run_steps(
    state: &Arc<AppState>,
    runtime: &Handle,
    task: &Preparation,
    cancel: &Arc<AtomicBool>,
    made: &Made,
) -> Result<(), Stop> {
    let thread = task.thread_id.as_str();
    let run = task.run_id.as_deref();
    let root = task.project.root.as_str();
    let settings = state.settings.snapshot().settings;
    // A run the person stopped ends the preparation too.
    let check = || -> Result<(), Stop> {
        let stopped = run.is_some_and(|run| {
            matches!(
                run_status(state, run).as_deref(),
                Some("interrupted" | "cancelled")
            )
        });
        if stopped || cancel.load(Ordering::SeqCst) {
            Err(Stop::Cancelled)
        } else {
            Ok(())
        }
    };
    let progress = |phase: &str| -> Result<(), Stop> {
        let Some(run) = run else {
            return Ok(());
        };
        dispatch(
            state,
            "update thread",
            json!({
                "type": "prepared-run.progress",
                "commandId": format!("{}:progress:{phase}", task.command_id),
                "threadId": thread,
                "runId": run,
                "phase": phase,
            }),
        )
    };

    let worktree_launch = task.strategy["type"] == "worktree";
    let requested = task.strategy["branch"].as_str();
    let temporary = worktree_launch && requested.is_none();
    let mut branch: Option<String> = requested.map(str::to_string);
    let naming = Naming::read(&settings, &task.project.id);
    if temporary {
        let token = ocean_providers::live::random_uuid().replace('-', "");
        let mut name = format!("ocean/{}", &token[..8]);
        if naming.mode == "static" || naming.mode == "custom" {
            name = formatted_branch(&token[..8], &naming.mode, &naming.prefix);
        }
        branch = Some(name);
    }
    let mut worktree = (task.strategy["type"] == "existing_worktree")
        .then(|| task.strategy["worktreePath"].as_str().map(str::to_string))
        .flatten();

    // The agent waits for this name, so it is asked for first.
    let naming_task = (worktree_launch || worktree.is_some())
        .then_some(branch.as_deref())
        .flatten()
        .filter(|name| temporary || is_temporary_branch(name))
        .and_then(|_| {
            let cwd = worktree.as_deref().unwrap_or(root);
            name_branch(state, runtime, task, &naming, cwd)
        });

    if worktree_launch {
        let folders_slice = task
            .project
            .folders
            .as_array()
            .map_or(&[][..], Vec::as_slice);
        let requested_repos = task_folders::requested_repositories(&task.strategy);
        let task_plan = task_folders::plan(
            &task.project.id,
            &task.project.title,
            std::path::Path::new(root),
            folders_slice,
            requested_repos.as_deref(),
            false,
            task.strategy["discoveredOptional"] == true,
        )
        .map_err(|detail| during("provision worktree", detail))?;
        let project_is_repo = task_plan.as_ref().is_none_or(|p| p.project_is_repository);

        progress("worktree")?;
        check()?;
        let base = task.strategy["baseRef"].as_str().unwrap_or("HEAD");
        let mut start = base.to_string();
        let mut base_name = base.to_string();
        let remote = if project_is_repo && task.strategy["startFromOrigin"] == true {
            git::remote_base(root, base).map_err(provision)?
        } else {
            None
        };
        tracker::status(
            thread,
            "fetch",
            if remote.is_some() {
                "running"
            } else {
                "skipped"
            },
            None,
        );
        let mut fetched = false;
        if let Some(remote) = &remote {
            if let Some((commit, name)) = git::fetch_base(root, remote).map_err(provision)? {
                start = commit;
                base_name = format!("refs/remotes/{name}");
                fetched = true;
            }
            tracker::status(thread, "fetch", "done", None);
        }
        let previous = if start == "-" { "@{-1}" } else { &start };
        let resolves = !project_is_repo
            || fetched
            || start.starts_with(':')
            || git::has_commit(root, previous).map_err(provision)?;
        if !resolves {
            let remote = remote
                .as_ref()
                .map(|remote| remote.remote.clone())
                .or_else(|| primary_remote(root));
            if let Some((commit, name)) = fallback_base(root, remote.as_deref()) {
                start = commit;
                base_name.clone_from(&name);
                tracker::update(thread, |snapshot| snapshot["baseRef"] = json!(name));
            }
        }
        let mut name = branch.clone().unwrap_or_default();
        if project_is_repo && (temporary || is_temporary_branch(&name)) {
            let parts: Vec<&str> = name.split('/').collect();
            for depth in 1..parts.len() {
                let parent = format!("refs/heads/{}", parts[..depth].join("/"));
                if git::has_commit(root, &parent).map_err(provision)? {
                    name = if temporary {
                        name.replace('/', "-")
                    } else {
                        let lower = name.trim().to_lowercase();
                        let at = lower.find(['-', '/']).map_or(0, |at| at + 1);
                        format!(
                            "ocean-{}",
                            lower.chars().skip(at).take(8).collect::<String>()
                        )
                    };
                    break;
                }
            }
        }
        check()?;
        tracker::status(thread, "checkout", "running", None);
        let (created_path, created_branch, warning_detail) = if let Some(plan) = &task_plan {
            let permission = || agent_access::project_commands_permission(state, thread, run);
            let created = task_folders::create(
                state,
                plan,
                &name,
                (&start, &base_name),
                Some(base),
                task.strategy["startFromOrigin"] == true,
                &permission,
                true,
                |folder, claimed_branch| {
                    *held(&made.task_folder_root) = Some(folder.root.clone());
                    *held(&made.worktree) = Some(folder.project_path.clone());
                    *held(&made.branch) = Some(claimed_branch.to_string());
                },
            )
            .map_err(|detail| {
                if cancel.load(Ordering::SeqCst) {
                    Stop::Cancelled
                } else {
                    during("provision worktree", detail)
                }
            })?;
            *held(&made.existing_branch_in) = created.existing_branch_in;
            let warning = (!created.skipped_details.is_empty()).then(|| {
                let joined = created
                    .skipped_details
                    .iter()
                    .map(|detail| detail.trim_end_matches('.'))
                    .collect::<Vec<_>>()
                    .join("; ");
                let pronoun = if created.skipped_details.len() == 1 {
                    "it"
                } else {
                    "them"
                };
                format!("{joined}. Continued without {pronoun}.")
            });
            (created.task_folder.project_path, created.branch, warning)
        } else {
            let following = Following {
                thread,
                cancel,
                made,
                branch: &name,
                submodules_told: Mutex::new(None),
            };
            let created = Chosen::read(state, Some(&task.project.id))
                .create(
                    root,
                    &start,
                    Some(&name),
                    Some(&base_name),
                    None,
                    Some(&following),
                )
                .map_err(|error| {
                    if cancel.load(Ordering::SeqCst) {
                        Stop::Cancelled
                    } else {
                        provision(error)
                    }
                })?;
            (created.path, created.ref_name, None)
        };
        *held(&made.worktree) = Some(created_path.clone());
        *held(&made.branch) = Some(created_branch.clone());
        tracker::update(thread, |snapshot| {
            snapshot["worktreePath"] = json!(created_path);
            snapshot["branch"] = json!(created_branch);
            if let Some(stages) = snapshot["stages"].as_array_mut() {
                for stage in stages {
                    if stage["id"] == "submodules" && stage["status"] == "pending" {
                        stage["status"] = json!("skipped");
                        stage["detail"] = json!("none");
                    }
                }
            }
        });
        match warning_detail {
            Some(detail) => tracker::status(thread, "checkout", "warning", Some(&detail)),
            None => tracker::status(thread, "checkout", "done", None),
        }
        crate::git::refresh_status_detached(state, root);
        worktree = Some(created_path);
        branch = Some(created_branch);
    }
    check()?;

    let recorded_branch = branch.clone().or_else(|| {
        worktree
            .as_deref()
            .and_then(|path| refs::current_branch(path).ok().flatten())
    });
    dispatch(
        state,
        "update thread",
        json!({
            "type": "thread.metadata.update",
            "commandId": format!("{}:workspace", task.command_id),
            "threadId": thread,
            "branch": recorded_branch,
            "worktreePath": worktree,
        }),
    )?;
    made.recorded.store(true, Ordering::SeqCst);

    if run.is_some() && worktree.is_some() {
        progress("setup")?;
    }
    tracker::status(thread, "setup-script", "running", None);
    // Asked here, as fetching and checking out in between can take minutes.
    let allowed = worktree.is_some()
        && agent_access::project_code_allowed(state, thread, task.run_id.as_deref());
    let script = worktree.as_deref().filter(|_| allowed).and_then(|path| {
        setup_script::setup_of(&settings, &task.project.id, &task.project.scripts)
            .map(|script| (path, script))
    });
    let mut waiting = None;
    if let Some((path, script)) = script {
        let text = |name: &str| script[name].as_str().unwrap_or_default().to_string();
        let terminals = state.terminals.get(state.settings.state_dir());
        let started = setup_script::start(
            &terminals,
            runtime,
            &setup_script::Script {
                thread_id: thread,
                id: &text("id"),
                command: &text("command"),
                project_root: root,
                worktree: path,
                settle_terminal: None,
                observed: true,
                may_type: &|| {
                    agent_access::project_code_allowed(state, thread, task.run_id.as_deref())
                },
            },
        )
        .map_err(|error| during("run setup script", error))?;
        match started {
            Some(running) => {
                tracker::update(thread, |snapshot| {
                    snapshot["setupScript"] = json!({
                        "name": text("name"),
                        "command": text("command"),
                        "terminalId": running.terminal_id,
                    });
                });
                let asynchronous = script["async"] != false;
                if asynchronous {
                    waiting = Some(running);
                } else {
                    let code = follow(runtime, thread, running, cancel)?;
                    if code != Some(0) {
                        return Err(during(
                            "run setup script",
                            format!("Setup script exited with {}.", exit_text(code)),
                        ));
                    }
                    if let Some(registry) = state.providers.clone() {
                        let cwd = path.to_string();
                        runtime.spawn(async move {
                            registry.rescan_workspace(&cwd, &cwd).await;
                        });
                    }
                }
            }
            None => {
                // Refused as it was about to be typed, or no shell started.
                let allowed =
                    agent_access::project_code_allowed(state, thread, task.run_id.as_deref());
                let status = if allowed { "done" } else { "skipped" };
                tracker::status(thread, "setup-script", status, None);
            }
        }
    } else {
        tracker::status(thread, "setup-script", "skipped", None);
    }

    // The agent must start on the branch name the thread will show.
    if let Some(naming_task) = naming_task
        && let (Some(path), Some(old)) = (worktree.as_deref(), recorded_branch.as_deref())
    {
        let name = runtime
            .block_on(naming_task)
            .unwrap_or_else(|error| Err(error.to_string()));
        let task_folder_root = held(&made.task_folder_root).clone();
        if let Some(tf_root) = task_folder_root {
            let renamed =
                name.and_then(|wanted| task_folders::rename_branch(state, &tf_root, old, &wanted));
            match renamed {
                Ok(renamed) => {
                    let command = json!({
                        "type": "thread.metadata.update",
                        "commandId": format!("{}:branch-rename", task.command_id),
                        "threadId": thread,
                        "branch": renamed,
                        "expectedBranch": old,
                        "expectedWorktreePath": path,
                        "worktreePath": path,
                    });
                    if let Err(Stop::Failed(error)) = dispatch(state, "update thread", command) {
                        eprintln!("thread worktree branch update failed: {error}");
                    }
                    *held(&made.branch) = Some(renamed);
                }
                Err(detail) => {
                    if let (Some(chat), Some(run_id)) = (&state.chat, &task.run_id) {
                        let _ = chat.engine.branch_not_renamed(thread, run_id, old, &detail);
                    }
                }
            }
        } else if let Some(renamed) = rename_branch(state, task, path, old, name) {
            *held(&made.branch) = Some(renamed);
        }
    }

    check()?;
    tracker::uncancellable(thread);
    tracker::status(thread, "agent", "running", None);
    if let Some(run) = run {
        dispatch(
            state,
            "release run",
            json!({
                "type": "prepared-run.release",
                "commandId": format!("{}:release", task.command_id),
                "threadId": thread,
                "runId": run,
            }),
        )?;
    }
    made.released.store(true, Ordering::SeqCst);
    // The thread works in its worktree from here; the setup script may go on.
    *held(&made.hold) = None;
    tracker::status(thread, "agent", "done", None);
    if let Some(running) = waiting {
        // Recorded when the script ends; the agent already started.
        follow(runtime, thread, running, cancel)?;
    }
    tracker::finish(thread, "done", None);
    Ok(())
}

fn exit_text(code: Option<i32>) -> String {
    code.map_or_else(|| "no exit code".to_string(), |code| code.to_string())
}

/// Waits for the setup script, records how it ended and returns its exit code.
/// Starts the project's setup script in a thread's terminal and leaves it
/// running, as for a checkout prepared from a pull request.
pub(crate) fn run_setup_for_thread(
    state: &AppState,
    thread: &str,
    project_root: &str,
    worktree: &str,
) {
    if let Err(error) = start_setup_for_thread(state, thread, project_root, worktree) {
        eprintln!("the setup script of a prepared checkout did not start: {error}");
    }
}

/// Starts the project's setup script, if it has one: the running script and
/// whether nothing waits for it.
pub(crate) fn start_setup_for_thread(
    state: &AppState,
    thread: &str,
    project_root: &str,
    worktree: &str,
) -> Result<Option<(setup_script::Running, bool)>, String> {
    let (Some(chat), Some(database)) = (&state.chat, state.db_path.as_deref()) else {
        return Ok(None);
    };
    let Some(project) = chat.project_at(project_root) else {
        return Ok(None);
    };
    let scripts =
        rusqlite::Connection::open_with_flags(database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .and_then(|store| {
                store.query_row(
                    "SELECT scripts_json FROM projection_projects WHERE project_id = ?1",
                    [&project],
                    |row| row.get::<_, String>(0),
                )
            })
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .unwrap_or_default();
    let settings = state.settings.snapshot().settings;
    let Some(script) = setup_script::setup_of(&settings, &project, &scripts) else {
        return Ok(None);
    };
    let text = |name: &str| script[name].as_str().unwrap_or_default().to_string();
    let terminals = state.terminals.get(state.settings.state_dir());
    let runtime = tokio::runtime::Handle::try_current().map_err(|error| error.to_string())?;
    let running = setup_script::start(
        &terminals,
        &runtime,
        &setup_script::Script {
            thread_id: thread,
            id: &text("id"),
            command: &text("command"),
            project_root,
            worktree,
            settle_terminal: None,
            observed: true,
            may_type: &|| true,
        },
    )
    .map_err(|error| error.to_string())?
    .ok_or("the terminal of the setup script did not start")?;
    Ok(Some((running, script["async"] != false)))
}

fn follow(
    runtime: &Handle,
    thread: &str,
    running: setup_script::Running,
    cancel: &AtomicBool,
) -> Result<Option<i32>, Stop> {
    let on_line = |line: &str| tracker::tail(thread, "setup-script", line);
    let Some(code) = running.wait(runtime, &on_line, cancel) else {
        return Err(Stop::Cancelled);
    };
    tracker::status(
        thread,
        "setup-script",
        if code == Some(0) { "done" } else { "failed" },
        Some(&format!("exited with {}", exit_text(code))),
    );
    Ok(code)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::process::Command;
    use std::sync::mpsc;

    fn git_ok(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .current_dir(dir)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    fn test_env(label: &str) -> (std::path::PathBuf, Arc<AppState>, Preparation, String, Made) {
        let base = std::env::temp_dir().join(format!(
            "ocean-launch-rollback-{label}-{}",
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

        let (auth, _, _) =
            crate::auth::AuthStore::open_sqlite(None, state_dir.clone(), 4801, None, None).unwrap();
        let state = Arc::new(AppState {
            auth,
            settings: crate::settings::SettingsStore::load(state_dir),
            label: "test".into(),
            db_path: None,
            database_migration: None,
            provider_hints: Vec::new(),
            poll_ms: 25,
            db_watch: crate::db_watch::DbWatcher::disabled(),
            unimplemented: crate::errors::UnimplementedLog::new(),
            terminals: Arc::default(),
            chat: None,
            providers: None,
            usage: None,
        });
        let task = Preparation {
            command_id: "cmd-1".into(),
            thread_id: "thread-1".into(),
            run_id: None,
            project: Project {
                id: "proj-1".into(),
                title: "Repo".into(),
                root: repo_str,
                scripts: Value::Null,
                folders: Value::Null,
            },
            strategy: json!({ "type": "worktree" }),
            message: None,
            project_check_started_at: None,
        };
        let made = Made::default();
        (base, state, task, wt_str, made)
    }

    #[test]
    fn roll_back_keeps_worktree_when_chat_state_unavailable() {
        let (base, state, task, wt_str, made) = test_env("doubt");
        let wt = Path::new(&wt_str);
        roll_back(&state, &task, &wt_str, Some("feat"), &made);
        let exists = wt.exists();
        let _ = std::fs::remove_dir_all(&base);
        assert!(
            exists,
            "roll_back must keep worktree when chat state cannot be checked (doubt = keep)"
        );
    }

    #[test]
    fn roll_back_keeps_worktree_when_folder_has_untracked_files() {
        let (base, state, task, wt_str, made) = test_env("dirty");
        let wt = Path::new(&wt_str);
        let user_file = wt.join("user-work.txt");
        std::fs::write(&user_file, "important\n").unwrap();
        roll_back_with(&state, &task, &wt_str, Some("feat"), &made, None, |_| false);
        let kept = user_file.exists();
        let _ = std::fs::remove_dir_all(&base);
        assert!(
            kept,
            "roll_back must not force-remove a worktree that gained files"
        );
    }

    #[test]
    fn roll_back_waits_for_worktree_lease_before_shared_check() {
        let (base, state, task, wt_str, made) = test_env("lease");
        let wt = Path::new(&wt_str);
        let lease = crate::worktree_lease::hold_blocking(&wt_str);
        let thread_added = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let worker_flag = Arc::clone(&thread_added);
        let worker_wt = wt_str.clone();
        let handle = std::thread::spawn(move || {
            roll_back_with(&state, &task, &worker_wt, Some("feat"), &made, None, |_| {
                worker_flag.load(Ordering::SeqCst)
            });
            let _ = tx.send(());
        });

        let finished_early = rx.recv_timeout(Duration::from_millis(250));
        if finished_early.is_ok() {
            drop(lease);
            handle.join().unwrap();
            let _ = std::fs::remove_dir_all(&base);
            panic!("roll_back must wait for worktree_lease before checking or removing");
        }

        thread_added.store(true, Ordering::SeqCst);
        drop(lease);
        rx.recv_timeout(Duration::from_secs(10)).unwrap();
        handle.join().unwrap();
        let exists = wt.exists();
        let _ = std::fs::remove_dir_all(&base);
        assert!(
            exists,
            "roll_back must keep worktree when shared check sees a thread after acquiring lease"
        );
    }

    #[test]
    fn roll_back_task_folder_waits_for_lease_checks_all_repos_and_keeps_dirty_repo() {
        let base = std::env::temp_dir().join(format!(
            "ocean-launch-tf-rollback-{}",
            ocean_providers::live::random_uuid()
        ));
        let repo_a = base.join("repo-a");
        let repo_b = base.join("repo-b");
        let tf_root = base.join("task-root");
        let wt_a = tf_root.join("repo-a");
        let wt_b = tf_root.join("repo-b");
        let state_dir = base.join("state");
        for dir in [&repo_a, &repo_b, &tf_root, &state_dir] {
            std::fs::create_dir_all(dir).unwrap();
        }
        for repo in [&repo_a, &repo_b] {
            git_ok(repo, &["init", "-b", "main"]);
            git_ok(repo, &["config", "user.email", "test@example.com"]);
            git_ok(repo, &["config", "user.name", "Test"]);
            std::fs::write(repo.join("a.txt"), "hello\n").unwrap();
            git_ok(repo, &["add", "."]);
            git_ok(repo, &["commit", "-m", "init"]);
        }
        let wt_a_str = wt_a.to_string_lossy().into_owned();
        let wt_b_str = wt_b.to_string_lossy().into_owned();
        let repo_a_str = repo_a.to_string_lossy().into_owned();
        let repo_b_str = repo_b.to_string_lossy().into_owned();
        let tf_root_str = tf_root.to_string_lossy().into_owned();
        git_ok(
            &repo_a,
            &["worktree", "add", "-b", "feat", &wt_a_str, "main"],
        );
        git_ok(
            &repo_b,
            &["worktree", "add", "-b", "feat", &wt_b_str, "main"],
        );
        std::fs::write(wt_b.join("user-work.txt"), "keep me\n").unwrap();

        let db = state_dir.join("statev2.sqlite");
        let conn = rusqlite::Connection::open(&db).unwrap();
        let repos_json = json!([{
            "repositoryPath": repo_b_str,
            "worktreePath": wt_b_str,
            "name": "repo-b",
        }])
        .to_string();
        let real_root = crate::task_folder_store::real_location(&tf_root)
            .to_string_lossy()
            .into_owned();
        conn.execute_batch(
            "CREATE TABLE task_folders (
                root TEXT PRIMARY KEY,
                real_root TEXT NOT NULL,
                project_id TEXT NOT NULL,
                project_root TEXT NOT NULL,
                anchor TEXT NOT NULL,
                project_path TEXT NOT NULL,
                project_is_worktree INTEGER NOT NULL,
                repositories_json TEXT NOT NULL,
                base_branch TEXT,
                created_at TEXT NOT NULL
            );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO task_folders VALUES (?1, ?2, 'proj-1', ?3, ?4, ?5, 1, ?6, NULL, '2026-12-31T00:00:00.000Z')",
            rusqlite::params![
                tf_root_str,
                real_root,
                repo_a_str,
                base.to_string_lossy().into_owned(),
                wt_a_str,
                repos_json,
            ],
        )
        .unwrap();
        drop(conn);

        let (auth, _, _) =
            crate::auth::AuthStore::open_sqlite(None, state_dir.clone(), 4801, None, None).unwrap();
        let state = Arc::new(AppState {
            auth,
            settings: crate::settings::SettingsStore::load(state_dir),
            label: "test".into(),
            db_path: Some(db),
            database_migration: None,
            provider_hints: Vec::new(),
            poll_ms: 25,
            db_watch: crate::db_watch::DbWatcher::disabled(),
            unimplemented: crate::errors::UnimplementedLog::new(),
            terminals: Arc::default(),
            chat: None,
            providers: None,
            usage: None,
        });
        let task = Preparation {
            command_id: "cmd-tf".into(),
            thread_id: "thread-tf".into(),
            run_id: None,
            project: Project {
                id: "proj-1".into(),
                title: "Repo A".into(),
                root: repo_a_str,
                scripts: Value::Null,
                folders: Value::Null,
            },
            strategy: json!({ "type": "worktree" }),
            message: None,
            project_check_started_at: None,
        };
        let made = Made::default();

        // First prove the lease is held and all repo paths are passed to is_shared.
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_worker = Arc::clone(&seen);
        let lease = crate::worktree_lease::hold_blocking(&wt_a_str);
        let (tx, rx) = mpsc::channel();
        let (s1, t1, m1, tf1, wa1) = (
            Arc::clone(&state),
            task.clone(),
            Made::default(),
            tf_root_str.clone(),
            wt_a_str.clone(),
        );
        let handle = std::thread::spawn(move || {
            roll_back_with(&s1, &t1, &wa1, Some("feat"), &m1, Some(&tf1), |targets| {
                *held(&seen_worker) = targets.to_vec();
                true
            });
            let _ = tx.send(());
        });
        assert!(
            rx.recv_timeout(Duration::from_millis(250)).is_err(),
            "task-folder roll_back must wait for worktree_lease"
        );
        drop(lease);
        rx.recv_timeout(Duration::from_secs(10)).unwrap();
        handle.join().unwrap();
        let checked = held(&seen).clone();
        assert!(checked.iter().any(|p| p == &wt_a_str));
        assert!(checked.iter().any(|p| p == &wt_b_str));
        assert!(wt_a.exists() && wt_b.join("user-work.txt").exists());

        // Now allow removal: dirty repo-b must be kept (never force-removed), and
        // because repo-b sits inside tf_root, its files survive.
        roll_back_with(
            &state,
            &task,
            &wt_a_str,
            Some("feat"),
            &made,
            Some(&tf_root_str),
            |_| false,
        );
        let kept_dirty = wt_b.join("user-work.txt").exists();
        let _ = std::fs::remove_dir_all(&base);
        assert!(
            kept_dirty,
            "multi-repo roll_back must not force-remove a repo checkout that gained files"
        );
    }
}
