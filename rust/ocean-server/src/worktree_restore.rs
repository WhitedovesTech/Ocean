//! `restoreMissingWorktree.ts`: storage cleanup removes idle worktrees, and the
//! chat's next turn brings its checkout back from the branch. Only a folder
//! that is gone, or holds nothing but build leftovers, is written to.
//!
//! Task folders are not restored: this server neither makes nor removes them.

use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, OnceLock, PoisonError, Weak, atomic::AtomicBool},
    time::Duration,
};

use ocean_git::{refs::Failed, worktrees};
use ocean_terminal::TerminalError;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{
    state::AppState,
    storage::{Store, ThreadLocation},
    worktree_lease,
};

/// `git worktree remove` can leave these behind without a checkout.
const LEFTOVERS: [&str; 2] = ["node_modules", ".next"];

/// Kept in the worktree's Git admin folder: a stopped turn can interrupt a
/// checkout after `git worktree add` and before the submodules are in.
const SUBMODULES_MARK: &str = "ocean-submodules-pending";

static APP: OnceLock<Weak<AppState>> = OnceLock::new();
/// Checkouts whose setup is running, so threads sharing one run it once.
static SETTING_UP: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);
/// Pending setups whose marker could not be written.
static UNMARKED: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);

pub fn serve(state: &Arc<AppState>) {
    let _ = APP.set(Arc::downgrade(state));
}

/// Only folders holding nothing but leftovers count, never user files.
fn leftover(folder: &Path) -> bool {
    if folder.join(".git").try_exists().unwrap_or(true) {
        return false;
    }
    let Ok(mut entries) = fs::read_dir(folder) else {
        return false;
    };
    entries.all(|entry| {
        entry.is_ok_and(|entry| {
            let name = entry.file_name();
            LEFTOVERS.iter().any(|leftover| name == *leftover)
                && entry.file_type().is_ok_and(|kind| kind.is_dir())
        })
    })
}

fn resolve(path: &str) -> String {
    worktrees::resolve_path(path, "")
}

/// The nearest real ancestor plus what is missing below it.
fn real_location(path: &str) -> String {
    let mut existing = Path::new(path);
    let mut missing = Vec::new();
    let mut found = loop {
        if let Ok(real) = crate::path_safety::canonicalize_strip_verbatim(existing) {
            break real;
        }
        let (Some(parent), Some(name)) = (existing.parent(), existing.file_name()) else {
            break existing.to_path_buf();
        };
        missing.push(name);
        existing = parent;
    };
    found.extend(missing.into_iter().rev());
    found.to_string_lossy().into_owned()
}

/// `<managed folder>/<repository>/<branch>`: paths a client names are not
/// trusted with a checkout.
fn managed(state: &AppState, worktree: &str) -> bool {
    let path = Path::new(worktree);
    if !path.is_absolute() || resolve(worktree) != worktree {
        return false;
    }
    let candidate = real_location(worktree);
    crate::project_files::managed_worktree_folders(state)
        .iter()
        .map(|root| real_location(&root.to_string_lossy()))
        .filter(|root| Path::new(root).parent().is_some())
        .any(|root| {
            Path::new(&candidate)
                .strip_prefix(&root)
                .is_ok_and(|below| below.components().count() == 2)
        })
}

fn project_root(state: &AppState, project: &str) -> Option<String> {
    let database = state.db_path.as_deref()?;
    let connection =
        rusqlite::Connection::open_with_flags(database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .ok()?;
    connection
        .query_row(
            "SELECT workspace_root FROM projection_projects WHERE project_id = ?1",
            [project],
            |row| row.get(0),
        )
        .ok()
}

fn words(error: &Failed) -> String {
    error.detail.lines().next().unwrap_or_default().to_string()
}

fn run(cwd: &str, args: &[&str]) -> Option<ocean_git::GitOutput> {
    ocean_git::run_driver_command(Path::new(cwd), args, Duration::from_secs(15)).ok()
}

/// The Git folder's locked worktree records that carry `reason`.
fn locked_records(cwd: &str, reason: &str) -> Vec<std::path::PathBuf> {
    let Some(common) = run(cwd, &["rev-parse", "--git-common-dir"]) else {
        return Vec::new();
    };
    let common = worktrees::resolve_path(cwd, common.stdout_lossy().trim());
    fs::read_dir(Path::new(&common).join("worktrees"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|record| {
            fs::read_to_string(record.join("locked")).is_ok_and(|text| text.trim() == reason)
        })
        .collect()
}

/// Forgets the registration of one missing checkout. `git worktree prune`
/// would also forget the worktrees on a drive that is away.
fn forget(cwd: &str, target: &str) {
    // The invalid value fails the status check Git makes only when the folder
    // exists, so Git never deletes one.
    let remove = [
        "-c",
        "status.showUntrackedFiles=refuse",
        "worktree",
        "remove",
        "--",
        target,
    ];
    let Some(refused) = run(cwd, &remove) else {
        return;
    };
    let reason = format!("ocean-forget {target}");
    let stderr = refused.stderr_lossy();
    if !stderr.contains("/.git' does not exist") && !stderr.contains(&reason) {
        return;
    }
    // The folder is there without a checkout. Lock the record first, so
    // another restore cannot take it meanwhile.
    let path = Path::new(target);
    if fs::symlink_metadata(path).is_ok_and(|meta| meta.is_symlink()) {
        return;
    }
    let _ = run(
        cwd,
        &["worktree", "lock", "--reason", &reason, "--", target],
    );
    let holds_files = fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_some());
    if holds_files {
        let _ = run(cwd, &["worktree", "unlock", "--", target]);
        return;
    }
    for record in locked_records(cwd, &reason) {
        let _ = fs::remove_dir_all(record);
    }
}

/// The folder a chat's branch is checked out in, if any.
fn holder(cwd: &str, branch: &str) -> Option<String> {
    let name = format!("refs/heads/{branch}");
    let listed = run(
        cwd,
        &["for-each-ref", "--format=%(refname) %(worktreepath)", &name],
    )?;
    let listed = listed.stdout_lossy();
    listed
        .lines()
        .find_map(|line| line.strip_prefix(&name)?.strip_prefix(' '))
        .map(str::to_string)
        .filter(|folder| !folder.is_empty())
}

fn has_commit(cwd: &str, name: &str) -> Result<bool, String> {
    ocean_git::launch::has_commit(cwd, name).map_err(|error| words(&error))
}

/// The pushed tracking ref furthest along, which a push keeps current.
fn published(cwd: &str, branch: &str) -> Option<String> {
    let remotes = run(cwd, &["remote"])?.stdout_lossy();
    let mut found: Option<String> = None;
    for remote in remotes
        .lines()
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        let name = format!("refs/remotes/{remote}/{branch}");
        if !has_commit(cwd, &name).unwrap_or(false) {
            continue;
        }
        let ahead = |base: &str, of: &str| {
            run(cwd, &["merge-base", "--is-ancestor", base, of]).is_some_and(|ran| ran.code == 0)
        };
        if found
            .as_ref()
            .is_none_or(|best| !ahead(&name, best) && ahead(best, &name))
        {
            found = Some(name);
        }
    }
    found
}

/// Where a chat's branch that is gone everywhere starts again.
fn base(cwd: &str) -> Result<Option<(String, Option<String>)>, String> {
    let current = ocean_git::refs::current_branch(cwd).map_err(|error| words(&error))?;
    if let Some(current) = current {
        let name = format!("refs/heads/{current}");
        if has_commit(cwd, &name)? {
            return Ok(Some((name.clone(), Some(name))));
        }
    }
    if let Some(remote) = worktrees::primary_remote(cwd) {
        let head = format!("refs/remotes/{remote}/HEAD");
        if has_commit(cwd, &head)? {
            let commit = ocean_git::status::checkout::resolve_commit(cwd, &head)
                .map_err(|error| words(&error))?;
            // From the commit, so the branch does not track the default one.
            return Ok(Some((commit, Some(head))));
        }
    }
    Ok(has_commit(cwd, "HEAD")?.then(|| ("HEAD".to_string(), None)))
}

fn submodules_mark(worktree: &str) -> Option<PathBuf> {
    let link = fs::read_to_string(Path::new(worktree).join(".git")).ok()?;
    let admin = link.trim().strip_prefix("gitdir:")?.trim();
    Some(Path::new(&worktrees::resolve_path(worktree, admin)).join(SUBMODULES_MARK))
}

fn record_submodules(worktree: &str) -> Option<PathBuf> {
    let mark = submodules_mark(worktree)?;
    fs::write(&mark, "").ok().map(|()| mark)
}

/// Marks the submodules pending once Git holds the checkout.
#[derive(Default)]
struct Claim(Mutex<Option<PathBuf>>);

impl worktrees::Progress for Claim {
    fn claimed(&self, path: &str) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = record_submodules(path);
    }
}

/// Why a branch could not be checked out again.
enum Refused {
    /// Carries the words for a person.
    NoBase(String),
    Other(String),
}

fn check_out(state: &AppState, cwd: &str, worktree: &str, branch: &str) -> Result<(), Refused> {
    let chosen = crate::worktree_rpc::chosen(state, cwd);
    forget(cwd, worktree);
    if let Some(held) = holder(cwd, branch) {
        forget(cwd, &held);
    }
    let claim = Claim::default();
    let create = |from: &str, new: Option<&str>, base: Option<&str>| {
        chosen
            .create(cwd, from, new, base, Some(worktree), Some(&claim))
            .map(drop)
            .map_err(|error| Refused::Other(words(&error)))
    };
    let local = ocean_git::launch::local_branch_names(cwd)
        .map_err(|error| Refused::Other(words(&error)))?;
    let made = if local.iter().any(|name| name == branch) {
        create(branch, None, None)
    } else if let Some(pushed) = published(cwd, branch) {
        create(&pushed, Some(branch), None)
    } else {
        let Some((from, base_ref)) = base(cwd).map_err(Refused::Other)? else {
            return Err(Refused::NoBase(format!(
                "Could not recreate branch '{branch}' at {worktree}: the project workspace has no commit to start it from."
            )));
        };
        create(&from, Some(branch), base_ref.as_deref())
    };
    let mark = claim.0.into_inner().unwrap_or_else(PoisonError::into_inner);
    match (&made, mark) {
        (Ok(()), Some(mark)) => drop(fs::remove_file(mark)),
        // A failed hook can leave the checkout before it was claimed.
        (Err(_), None) => drop(record_submodules(worktree)),
        _ => {}
    }
    made
}

/// An idle "No project" folder that cleanup pruned comes back empty.
fn scratch(state: &AppState, project: &str, folder: &str) {
    let path = Path::new(folder);
    if resolve(folder) != folder || path.try_exists().unwrap_or(true) {
        return;
    }
    let (Some(root), Some(state_dir)) = (project_root(state, project), state.settings.state_dir())
    else {
        return;
    };
    let base = state_dir.parent().unwrap_or(&state_dir).join("scratch");
    let parent = path
        .parent()
        .map(|parent| parent.to_string_lossy().into_owned());
    let expected = [
        base.to_string_lossy().into_owned(),
        real_location(&base.to_string_lossy()),
    ];
    if parent.as_deref() == Some(resolve(&root).as_str())
        && parent.is_some_and(|parent| expected.contains(&parent))
        && let Err(error) = fs::create_dir_all(path)
    {
        eprintln!("could not recreate the scratch folder {folder}: {error}");
    }
}

fn setup_mark(state: &AppState, worktree: &str) -> Option<PathBuf> {
    let name: String = Sha256::digest(resolve(worktree).as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Some(
        state
            .settings
            .state_dir()?
            .join("pending-worktree-setup")
            .join(name),
    )
}

/// Records that a recreated checkout still needs its setup. The record is kept
/// until setup succeeds, so a failed or stopped one runs again next turn.
fn mark_setup_pending(state: &AppState, worktree: &str) {
    let written = setup_mark(state, worktree).is_some_and(|mark| {
        mark.parent()
            .is_some_and(|folder| fs::create_dir_all(folder).is_ok())
            && fs::write(mark, "").is_ok()
    });
    if !written {
        eprintln!("failed to record pending worktree setup of {worktree}");
        UNMARKED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(resolve(worktree));
    }
}

fn setup_pending(state: &AppState, worktree: &str) -> bool {
    UNMARKED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .contains(&resolve(worktree))
        || setup_mark(state, worktree).is_some_and(|mark| mark.exists())
}

/// Runs the setup a recreated checkout still needs, once, and waits for it
/// unless its script says not to.
pub(crate) async fn run_setup(thread: &Value) -> Result<(), String> {
    let Some(state) = APP.get().and_then(Weak::upgrade) else {
        return Ok(());
    };
    let Some(worktree) = thread["worktreePath"].as_str().map(str::to_string) else {
        return Ok(());
    };
    if !setup_pending(&state, &worktree) {
        return Ok(());
    }
    let key = resolve(&worktree);
    let claimed = SETTING_UP
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(key.clone());
    if !claimed {
        return Ok(());
    }
    let thread = thread.clone();
    let outcome = tokio::task::spawn_blocking(move || set_up(&state, &thread, &worktree))
        .await
        .unwrap_or_else(|error| Err(error.to_string()));
    SETTING_UP
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&key);
    outcome
}

fn set_up(state: &AppState, thread: &Value, worktree: &str) -> Result<(), String> {
    let project = thread["projectId"].as_str().unwrap_or_default();
    // A failed lookup leaves the record, so setup runs on the next turn.
    let Some(root) = project_root(state, project) else {
        return Ok(());
    };
    let thread_id = thread["id"].as_str().unwrap_or_default();
    let started =
        crate::launch_worktree::start_setup_for_thread(state, thread_id, &root, worktree)?;
    if let Some((running, false)) = started {
        let runtime = tokio::runtime::Handle::current();
        let code = running
            .wait(&runtime, &|_| {}, &AtomicBool::new(false))
            .flatten();
        if code != Some(0) {
            let code = code.map_or_else(|| "no exit code".to_string(), |code| code.to_string());
            return Err(format!("Setup script exited with {code} in '{worktree}'."));
        }
    }
    if let Some(mark) = setup_mark(state, worktree)
        && let Err(error) = fs::remove_file(mark)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        return Err(error.to_string());
    }
    UNMARKED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&resolve(worktree));
    Ok(())
}

/// Brings a thread's missing checkout back. Blocking; the caller holds the
/// folder's lease.
fn restore_blocking(state: &AppState, thread: &Value) -> Result<(), String> {
    let Some(worktree) = thread["worktreePath"].as_str() else {
        return Ok(());
    };
    let project = thread["projectId"].as_str().unwrap_or_default();
    let Some(branch) = thread["branch"].as_str() else {
        scratch(state, project, worktree);
        return Ok(());
    };
    let folder = Path::new(worktree);
    let exists = folder.try_exists().unwrap_or(true);
    let leftovers = exists && leftover(folder);
    let unfinished = (exists && !leftovers)
        .then(|| submodules_mark(worktree).filter(|mark| mark.exists()))
        .flatten();
    if (exists && !leftovers && unfinished.is_none()) || !managed(state, worktree) {
        return Ok(());
    }
    let Some(root) = project_root(state, project) else {
        return Ok(());
    };
    if let Some(mark) = unfinished {
        eprintln!("finishing an interrupted worktree checkout of branch {branch}");
        crate::worktree_rpc::chosen(state, &root).finish_submodules(worktree);
        drop(fs::remove_file(mark));
        return Ok(());
    }
    eprintln!("recreating the missing worktree of branch {branch}");
    // Git's words stay in the log, as in Node.
    let failed = |detail: String| {
        eprintln!("could not recreate the worktree of branch {branch}: {detail}");
        format!("Could not recreate the worktree for branch '{branch}' at {worktree}.")
    };
    // The folder stays: Windows cannot remove a terminal's working folder, and
    // Git accepts an empty one.
    if leftovers {
        for entry in fs::read_dir(folder).map_err(|error| failed(error.to_string()))? {
            let entry = entry.map_err(|error| failed(error.to_string()))?;
            fs::remove_dir_all(entry.path()).map_err(|error| failed(error.to_string()))?;
        }
    }
    let made = check_out(state, &root, worktree, branch).map_err(|refused| match refused {
        Refused::NoBase(message) => message,
        Refused::Other(detail) => failed(detail),
    });
    // A failed hook can leave a usable checkout, which still wants its setup.
    if made.is_ok() || folder.join(".git").try_exists().unwrap_or(false) {
        mark_setup_pending(state, worktree);
    }
    made
}

/// Runs a terminal open or attach, and again after bringing back the thread's
/// worktree when its folder was missing. Blocking.
pub(crate) fn recovering<T>(
    thread_id: &str,
    cwd: Option<&str>,
    attempt: impl Fn() -> Result<T, TerminalError>,
) -> Result<T, TerminalError> {
    match attempt() {
        Err(error @ TerminalError::CwdNotFound { .. }) => {
            if recover(thread_id, cwd) {
                attempt()
            } else {
                Err(error)
            }
        }
        outcome => outcome,
    }
}

fn is_within_worktree(cwd: &str, worktree: &str) -> bool {
    let cwd = resolve(cwd);
    let worktree = resolve(worktree);
    if cfg!(windows) {
        return Path::new(&cwd.to_lowercase()).starts_with(worktree.to_lowercase());
    }
    Path::new(&cwd).starts_with(worktree)
}

fn recover(thread_id: &str, cwd: Option<&str>) -> bool {
    let Some(state) = APP.get().and_then(Weak::upgrade) else {
        return false;
    };
    let Some(thread) = state.db_path.as_deref().and_then(|database| {
        let store = Store::open(database).ok()?;
        let ids = [thread_id.to_string()];
        store
            .read_thread_shells_in_location(Some(&ids), false, ThreadLocation::Any)
            .ok()?
            .into_iter()
            .next()
    }) else {
        return false;
    };
    let Some(worktree) = thread["worktreePath"].as_str() else {
        return false;
    };
    // Only a terminal that asked for a folder in its thread's own worktree.
    if cwd.is_some_and(|cwd| !is_within_worktree(cwd, worktree)) {
        return false;
    }
    let _lease = worktree_lease::hold_blocking(worktree);
    restore_blocking(&state, &thread).is_ok()
}

/// Called before a thread's turn starts.
pub(crate) async fn restore(thread: &Value) -> Result<(), String> {
    let Some(worktree) = thread["worktreePath"].as_str() else {
        return Ok(());
    };
    let Some(state) = APP.get().and_then(Weak::upgrade) else {
        return Ok(());
    };
    let _lease = worktree_lease::hold(worktree).await;
    let thread = thread.clone();
    tokio::task::spawn_blocking(move || restore_blocking(&state, &thread))
        .await
        .map_err(|error| error.to_string())?
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn path_within_worktree_matches_case_insensitively_on_windows() {
        assert!(is_within_worktree(r"C:\repo\wt\sub", r"c:\REPO\WT"));
    }
}
