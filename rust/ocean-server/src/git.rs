//! The branch methods: payload limits, the guard against switching a checkout
//! someone is working in, and the live branch name. The other Git methods are
//! not supported and answer with their typed error.

use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, LazyLock, Mutex, PoisonError},
    time::Duration,
};

use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use ocean_git::refs::{self, GitFailure, ListRefsInput, RefKind};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{broadcast, mpsc};

use crate::{path_safety, state::AppState, storage::Store};

const MAX_QUERY_LENGTH: usize = 4_096;
const MAX_LIST_LIMIT: u64 = 200;

/// Told after this server changes a repository.
static CHANGED: LazyLock<broadcast::Sender<()>> = LazyLock::new(|| broadcast::channel(16).0);

/// One part of a folder's status, told to the streams that watch it.
#[derive(Clone)]
pub enum StatusUpdate {
    Local(Value),
    Remote(Value),
}

static STATUS: LazyLock<broadcast::Sender<(Arc<str>, StatusUpdate)>> =
    LazyLock::new(|| broadcast::channel(16).0);

/// Each folder's branch as it is read, for the records that follow it.
static BRANCHES: LazyLock<broadcast::Sender<(String, String)>> =
    LazyLock::new(|| broadcast::channel(64).0);

pub(crate) fn branch_reads() -> broadcast::Receiver<(String, String)> {
    BRANCHES.subscribe()
}

/// Folders with an active full subscriber or `refreshStatus` call (Node's
/// `branchChangesDemand`). Checkouts and local-only refreshes skip branch
/// change totals unless someone currently demands them.
static DEMAND: LazyLock<Mutex<HashMap<String, usize>>> = LazyLock::new(Mutex::default);

struct Demand(String);

impl Demand {
    fn acquire(folder: &str) -> Self {
        let mut demand = DEMAND.lock().unwrap_or_else(PoisonError::into_inner);
        *demand.entry(folder.to_string()).or_insert(0) += 1;
        Self(folder.to_string())
    }
}

impl Drop for Demand {
    fn drop(&mut self) {
        let mut demand = DEMAND.lock().unwrap_or_else(PoisonError::into_inner);
        match demand.get_mut(&self.0) {
            Some(count) if *count > 1 => *count -= 1,
            Some(_) => {
                demand.remove(&self.0);
            }
            None => {}
        }
    }
}

fn wants_branch_changes(folder: &str) -> bool {
    DEMAND
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .contains_key(folder)
}

fn read_local_status(folder: &str) -> Result<Value, Value> {
    let want = wants_branch_changes(folder);
    let local = local_status_value(folder, want)?;
    // A subscriber showing totals arrived mid-read and must not receive it without them.
    if !want && wants_branch_changes(folder) {
        return local_status_value(folder, true);
    }
    Ok(local)
}

pub fn is_git_method(tag: &str) -> bool {
    matches!(
        tag,
        "vcs.listRefs"
            | "vcs.createRef"
            | "vcs.switchRef"
            | "vcs.init"
            | "vcs.refreshBranch"
            | "vcs.refreshStatus"
            | "vcs.pull"
            | "vcs.createWorktree"
            | "vcs.removeWorktree"
    )
}

/// Why a request was not carried out.
pub enum GitRefusal {
    /// A payload outside the contract.
    Invalid(String),
    Failed(Value),
}

fn invalid(name: &str) -> GitRefusal {
    GitRefusal::Invalid(format!("Invalid Git request: {name}"))
}

fn failed(error: &GitFailure) -> GitRefusal {
    let mut value = serde_json::to_value(error).unwrap_or(Value::Null);
    if let Some(object) = value.as_object_mut() {
        object.insert("_tag".into(), json!("GitCommandError"));
    }
    GitRefusal::Failed(value)
}

fn string<'a>(payload: &'a Map<String, Value>, name: &str) -> Result<Option<&'a str>, GitRefusal> {
    match payload.get(name) {
        None => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        Some(_) => Err(invalid(name)),
    }
}

fn boolean(payload: &Map<String, Value>, name: &str) -> Result<bool, GitRefusal> {
    match payload.get(name) {
        None => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(invalid(name)),
    }
}

fn working_folder(payload: &Map<String, Value>) -> Result<&str, GitRefusal> {
    string(payload, "cwd")?
        .filter(|cwd| !cwd.trim().is_empty() && !cwd.contains('\0'))
        .ok_or_else(|| invalid("cwd"))
}

/// A ref name: trimmed, and not empty.
fn ref_name<'a>(value: &'a str, name: &str) -> Result<&'a str, GitRefusal> {
    let trimmed = value.trim_matches(|c: char| c.is_ascii_whitespace());
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err(invalid(name));
    }
    Ok(trimmed)
}

fn required_ref(payload: &Map<String, Value>) -> Result<&str, GitRefusal> {
    ref_name(
        string(payload, "refName")?.ok_or_else(|| invalid("refName"))?,
        "refName",
    )
}

fn list_input(payload: &Map<String, Value>) -> Result<ListRefsInput, GitRefusal> {
    let number = |name: &str, min: u64, max: u64| match payload.get(name) {
        None => Ok(None),
        Some(value) => value
            .as_u64()
            .filter(|value| (min..=max).contains(value))
            .map(|value| Some(value as usize))
            .ok_or_else(|| invalid(name)),
    };
    let query = match string(payload, "query")? {
        None => None,
        Some(value) => {
            let value = ref_name(value, "query")?;
            if value.encode_utf16().count() > MAX_QUERY_LENGTH {
                return Err(invalid("query"));
            }
            Some(value.to_string())
        }
    };
    boolean(payload, "refresh")?;
    Ok(ListRefsInput {
        query,
        cursor: number("cursor", 0, u64::MAX)?,
        include_matching_remote_refs: boolean(payload, "includeMatchingRemoteRefs")?,
        ref_kind: match string(payload, "refKind")? {
            None => None,
            Some("all") => Some(RefKind::All),
            Some("local") => Some(RefKind::Local),
            Some("remote") => Some(RefKind::Remote),
            Some(_) => return Err(invalid("refKind")),
        },
        limit: number("limit", 1, MAX_LIST_LIMIT)?,
    })
}

/// Carries out one request. Blocking.
pub fn answer(state: &AppState, tag: &str, payload: &Value) -> Result<Value, GitRefusal> {
    if matches!(tag, "vcs.createWorktree" | "vcs.removeWorktree") {
        return crate::worktree_rpc::answer(state, tag, payload);
    }
    let empty = Map::new();
    let payload = payload.as_object().unwrap_or(&empty);
    let cwd = working_folder(payload)?;
    match tag {
        "vcs.listRefs" => {
            let input = list_input(payload)?;
            let list = refs::list_refs(cwd, &input).map_err(|error| failed(&error))?;
            Ok(serde_json::to_value(list).unwrap_or(Value::Null))
        }
        "vcs.createRef" => {
            let name = required_ref(payload)?;
            let switch = boolean(payload, "switchRef")?;
            if switch {
                refuse_busy_checkout(state, "GitWorkflowService.createRef", cwd)?;
            }
            refs::create_ref(cwd, name, switch).map_err(|error| failed(&error))?;
            changed();
            if switch {
                refresh_after_checkout(state, cwd);
            } else {
                refresh_status_detached(state, cwd);
            }
            Ok(json!({"refName": name}))
        }
        "vcs.switchRef" => {
            let name = required_ref(payload)?;
            refuse_busy_checkout(state, "GitWorkflowService.switchRef", cwd)?;
            let current = refs::switch_ref(cwd, name);
            changed();
            let current = current.map_err(|error| failed(&error))?;
            refresh_after_checkout(state, cwd);
            Ok(json!({"refName": current}))
        }
        "vcs.init" => {
            match string(payload, "kind")? {
                None | Some("git") => {}
                Some(kind) => {
                    return Err(GitRefusal::Failed(json!({
                        "_tag": "VcsUnsupportedOperationError",
                        "operation": "VcsProvisioningService.resolveRequestedKind",
                        "kind": kind,
                        "detail": "A concrete VCS driver kind is required for repository provisioning."
                    })));
                }
            }
            refs::init_repository(cwd).map_err(|error| {
                GitRefusal::Failed(serde_json::to_value(error).unwrap_or(Value::Null))
            })?;
            changed();
            refresh_status_detached(state, cwd);
            Ok(Value::Null)
        }
        "vcs.pull" => {
            let pulled = refs::pull_current_branch(cwd).map_err(|error| failed(&error))?;
            changed();
            refresh_status_detached(state, cwd);
            Ok(serde_json::to_value(pulled).unwrap_or(Value::Null))
        }
        "vcs.refreshStatus" => {
            let local_only = boolean(payload, "localOnly")?;
            let omit = boolean(payload, "omitResult")?;
            let folder = status_folder(cwd);
            let _demand = Demand::acquire(&folder);
            let local = local_status_value(&folder, true).map_err(GitRefusal::Failed)?;
            publish(&folder, StatusUpdate::Local(local.clone()));
            let remote = if local_only {
                let branch = local.get("refName").and_then(Value::as_str);
                crate::git_remote::cached(&folder, branch).flatten()
            } else {
                let fetch = fetch_interval(state).is_some();
                let remote =
                    remote_status_value(&folder, fetch, true).map_err(GitRefusal::Failed)?;
                publish(&folder, StatusUpdate::Remote(remote.clone()));
                Some(remote).filter(|remote| !remote.is_null())
            };
            changed();
            let mut result = if omit {
                json!({"omitted": true})
            } else {
                merged_status(local, remote)
            };
            // Lets the client keep its branch list while this stays the same.
            if let Some(state) = ocean_git::branch_list_state(&folder) {
                let digest: String = Sha256::digest(state.as_bytes())
                    .iter()
                    .take(16)
                    .map(|byte| format!("{byte:02x}"))
                    .collect();
                result["refsDigest"] = json!(digest);
            }
            Ok(result)
        }
        _ => {
            changed();
            Ok(Value::Null)
        }
    }
}

/// `mergeGitStatusParts`: an unread remote adds the empty one.
fn merged_status(mut local: Value, remote: Option<Value>) -> Value {
    let remote = remote.unwrap_or_else(|| {
        json!({"hasUpstream": false, "aheadCount": 0, "behindCount": 0,
               "aheadOfDefaultCount": 0, "pr": null})
    });
    if let (Some(local), Value::Object(remote)) = (local.as_object_mut(), remote) {
        local.extend(remote);
    }
    local
}

/// Node's `refreshAfterCheckout`: awaits local (without demanding branch
/// totals), then refreshes remote in the background even with no subscriber so
/// the cached status stays current.
pub(crate) fn refresh_after_checkout(state: &AppState, cwd: &str) {
    let fetch = fetch_interval(state).is_some();
    let folder = status_folder(cwd);
    if let Ok(local) = read_local_status(&folder) {
        publish(&folder, StatusUpdate::Local(local));
    }
    std::thread::spawn(move || {
        if let Ok(remote) = remote_status_value(&folder, fetch, true) {
            publish(&folder, StatusUpdate::Remote(remote));
        }
    });
}

/// Node's `refreshGitStatus` (`forkDetach(refreshStatus(cwd))`): demands
/// branch totals and updates both cached parts in the background.
pub(crate) fn refresh_status_detached(state: &AppState, cwd: &str) {
    let fetch = fetch_interval(state).is_some();
    let folder = status_folder(cwd);
    std::thread::spawn(move || {
        let _demand = Demand::acquire(&folder);
        if let Ok(local) = local_status_value(&folder, true) {
            publish(&folder, StatusUpdate::Local(local));
        }
        if let Ok(remote) = remote_status_value(&folder, fetch, true) {
            publish(&folder, StatusUpdate::Remote(remote));
        }
    });
}

/// Tells the subscribers of a removed checkout it is no longer a repository.
pub(crate) fn refresh_local(cwd: &str) {
    let folder = status_folder(cwd);
    changed();
    std::thread::spawn(move || {
        if let Ok(local) = read_local_status(&folder) {
            publish(&folder, StatusUpdate::Local(local));
        }
    });
}

fn publish(folder: &str, update: StatusUpdate) {
    // No stream is the usual case.
    let _ = STATUS.send((Arc::from(folder), update));
}

/// Node's remote status, `null` outside a repository. Blocking.
pub fn remote_status_value(folder: &str, fetch: bool, refresh_pr: bool) -> Result<Value, Value> {
    if !Path::new(folder).is_dir() {
        return Ok(Value::Null);
    }
    crate::git_remote::read(folder, fetch, refresh_pr)
        .map(|value| value.unwrap_or(Value::Null))
        .map_err(|error| match failed(&error) {
            GitRefusal::Failed(value) => value,
            GitRefusal::Invalid(reason) => json!(reason),
        })
}

/// How often the remote is read for a stream that asks; `None` when fetching
/// is turned off.
pub fn fetch_interval(state: &AppState) -> Option<Duration> {
    let millis = state
        .settings
        .snapshot()
        .settings
        .get("automaticGitFetchInterval")
        .and_then(Value::as_u64)
        .unwrap_or(30_000);
    (millis > 0).then(|| Duration::from_millis(millis))
}

/// Node's `normalizeCwd`: where the folder really is, when it can be asked.
pub fn status_folder(cwd: &str) -> String {
    path_safety::canonicalize_strip_verbatim(Path::new(cwd))
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|_| cwd.to_string())
}

fn changed() {
    // No subscriber is the usual case.
    let _ = CHANGED.send(());
}

/// The same guard, for a caller that reports the error itself.
pub(crate) fn busy_checkout(state: &AppState, operation: &str, cwd: &str) -> Result<(), Value> {
    refuse_busy_checkout(state, operation, cwd).map_err(|refusal| match refusal {
        GitRefusal::Failed(error) => error,
        GitRefusal::Invalid(reason) => json!(reason),
    })
}

/// Switching a shared checkout moves every thread working in it, so it is
/// refused while one is running (`git/sharedCheckoutGuard.ts`).
fn refuse_busy_checkout(state: &AppState, operation: &str, cwd: &str) -> Result<(), GitRefusal> {
    let Some(database) = state.db_path.as_deref() else {
        return Ok(());
    };
    let busy = busy_threads(database, cwd).map_err(|_| {
        GitRefusal::Failed(json!({
            "_tag": "GitCommandError", "operation": operation, "command": "git checkout",
            "cwd": cwd, "detail": "Could not check whether a thread is working in this checkout."
        }))
    })?;
    if busy.is_empty() {
        return Ok(());
    }
    Err(GitRefusal::Failed(json!({
        "_tag": "GitCommandError", "operation": operation, "command": "git checkout",
        "cwd": cwd, "detail": describe_busy(&busy)
    })))
}

fn describe_busy(titles: &[String]) -> String {
    let quoted: Vec<String> = titles.iter().map(|title| format!("'{title}'")).collect();
    let names = match quoted.len() {
        0..=2 => quoted.join(" and "),
        more => format!("{} and {} more", quoted[..2].join(", "), more - 2),
    };
    let (is, them) = match quoted.len() {
        1 => ("is", "it"),
        _ => ("are", "them"),
    };
    format!(
        "{names} {is} still working in this checkout. Wait for {them} to finish, or use a worktree for a separate branch."
    )
}

/// Titles of running threads whose folder is in the same checkout as `cwd`.
fn busy_threads(database: &Path, cwd: &str) -> rusqlite::Result<Vec<String>> {
    let store = Store::open(database)?;
    let shell = store.read_shell_snapshot(false)?;
    // Archiving does not stop a run.
    let archived = store.read_archived_shell_snapshot()?;
    let projects = shell["projects"].as_array().cloned().unwrap_or_default();
    let root = |folder: &str| -> String {
        // Touching a network path signs in to its host, so it stays as written.
        if path_safety::is_network_path(folder) {
            return folder.to_lowercase();
        }
        let path = refs::checkout_root(folder).unwrap_or_else(|| folder.to_string());
        std::fs::canonicalize(&path)
            .map_or(path, |found| found.to_string_lossy().into_owned())
            .to_lowercase()
    };
    let target = root(cwd);
    let mut titles = Vec::new();
    let threads = [&shell, &archived]
        .into_iter()
        .flat_map(|snapshot| snapshot["threads"].as_array().into_iter().flatten());
    for thread in threads {
        if thread["activityRunStatus"].is_null() {
            continue;
        }
        let folders: Vec<&str> = match thread["worktreePath"].as_str() {
            Some(worktree) => vec![worktree],
            None => projects
                .iter()
                .filter(|project| project["id"] == thread["projectId"])
                .flat_map(|project| {
                    let tracked = project["trackedFolders"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|folder| folder["path"].as_str());
                    project["workspaceRoot"].as_str().into_iter().chain(tracked)
                })
                .collect(),
        };
        if folders.iter().any(|folder| root(folder) == target) {
            titles.push(thread["title"].as_str().unwrap_or_default().to_string());
        }
    }
    Ok(titles)
}

/// Node's `VcsStatusLocalResult`. Blocking.
pub fn local_status_value(cwd: &str, branch_changes: bool) -> Result<Value, Value> {
    let options = ocean_git::LocalStatusOptions {
        include_divergence: Some(false),
        include_branch_changes: branch_changes,
        ..Default::default()
    };
    // Node's workflow finds no repository where there is no folder.
    let details = if Path::new(cwd).is_dir() {
        ocean_git::status_details_local(cwd, &options).map_err(|error| match failed(&error) {
            GitRefusal::Failed(value) => value,
            GitRefusal::Invalid(reason) => json!(reason),
        })?
    } else {
        ocean_git::non_repository_status()
    };
    if let Some(branch) = &details.branch {
        // Nothing follows it in a probe or a test.
        let _ = BRANCHES.send((cwd.to_string(), branch.clone()));
    }
    let provider = details
        .has_origin_remote
        .then(|| ocean_git::hosting_provider(cwd, details.branch.as_deref()))
        .flatten();
    let mut result = json!({
        "isRepo": details.is_repo,
        "hasPrimaryRemote": details.has_origin_remote,
        "isDefaultRef": details.is_default_branch,
        "refName": details.branch,
        "hasWorkingTreeChanges": details.has_working_tree_changes,
        "workingTree": details.working_tree,
    });
    if let Some(provider) = provider {
        result["sourceControlProvider"] = provider;
    }
    if let Some(head) = details.head_sha.filter(|head| !head.is_empty()) {
        result["headSha"] = json!(head);
    }
    if let Some(changes) = details.branch_changes {
        result["branchChanges"] = json!(changes);
    }
    Ok(result)
}

/// The server is going away.
pub struct Ended;

/// A status stream of one folder: refreshes of it, and checkouts in it.
pub struct StatusWatch {
    folder: Arc<str>,
    head: BranchWatch,
    refreshed: broadcast::Receiver<(Arc<str>, StatusUpdate)>,
    pub include_remote: bool,
    _demand: Option<Demand>,
}

impl StatusWatch {
    /// Blocking.
    pub fn start(payload: &Value) -> Result<Self, GitRefusal> {
        let empty = Map::new();
        let map = payload.as_object().unwrap_or(&empty);
        let cwd = working_folder(map)?;
        let include_remote = map.get("includeRemote") != Some(&Value::Bool(false));
        let refreshed = STATUS.subscribe();
        let folder = status_folder(cwd);
        let demand = include_remote.then(|| Demand::acquire(&folder));
        Ok(Self {
            head: BranchWatch::start(&json!({"cwd": folder}))?,
            folder: Arc::from(folder.as_str()),
            refreshed,
            include_remote,
            _demand: demand,
        })
    }

    pub fn folder(&self) -> Arc<str> {
        self.folder.clone()
    }

    /// The part a refresh read, or `None` when the local status must be read
    /// again.
    pub async fn changed(&mut self) -> Result<Option<StatusUpdate>, Ended> {
        loop {
            tokio::select! {
                found = self.head.head.recv() => return found.map(|()| None).ok_or(Ended),
                found = self.refreshed.recv() => match found {
                    Ok((folder, update)) if folder == self.folder => return Ok(Some(update)),
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(_)) => return Ok(None),
                    Err(broadcast::error::RecvError::Closed) => return Err(Ended),
                },
            }
        }
    }
}

/// Wakes a branch stream when this server changes a repository or the
/// checkout's `HEAD` changes. Watching stops when it is dropped.
pub struct BranchWatch {
    cwd: String,
    changed: broadcast::Receiver<()>,
    head: mpsc::Receiver<()>,
    _watcher: Option<RecommendedWatcher>,
    /// Kept so a folder that is not watched does not end the channel.
    _wake: mpsc::Sender<()>,
}

impl BranchWatch {
    /// Blocking.
    pub fn start(payload: &Value) -> Result<Self, GitRefusal> {
        let empty = Map::new();
        let cwd = working_folder(payload.as_object().unwrap_or(&empty))?.to_string();
        let changed = CHANGED.subscribe();
        let (wake, head) = mpsc::channel(1);
        let sender = wake.clone();
        let watcher = refs::head_directory(&cwd).and_then(|directory| {
            let mut watcher = notify::recommended_watcher(move |event: notify::Result<Event>| {
                let relevant = event.is_ok_and(|event| {
                    !event.kind.is_access()
                        && event
                            .paths
                            .iter()
                            .any(|path| path.file_name().is_some_and(|name| name == "HEAD"))
                });
                if relevant {
                    // A wake already waiting covers this change.
                    let _ = sender.try_send(());
                }
            })
            .ok()?;
            watcher
                .watch(&directory, RecursiveMode::NonRecursive)
                .ok()?;
            Some(watcher)
        });
        Ok(Self {
            cwd,
            changed,
            head,
            _watcher: watcher,
            _wake: wake,
        })
    }

    pub async fn changed(&mut self) -> bool {
        tokio::select! {
            found = self.changed.recv() => !matches!(found, Err(broadcast::error::RecvError::Closed)),
            found = self.head.recv() => found.is_some(),
        }
    }

    pub fn folder(&self) -> Arc<str> {
        Arc::from(self.cwd.as_str())
    }
}

/// The value of a branch stream. Blocking.
pub fn branch_value(cwd: &str) -> Result<Value, Value> {
    refs::branch_status(cwd)
        .map(|(name, is_repo)| json!({"refName": name, "isRepo": is_repo}))
        .map_err(|error| match failed(&error) {
            GitRefusal::Failed(value) => value,
            GitRefusal::Invalid(reason) => json!(reason),
        })
}
