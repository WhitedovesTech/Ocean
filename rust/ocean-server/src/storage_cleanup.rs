//! `storageCleanup.ts`: what Settings lets the server delete on its own, and the
//! report of what the last pass did. Every category is off until a person turns
//! it on, and a doubt about a file or folder keeps it.

mod checkpoints;
mod leftovers;
mod measure;
mod orphans;
mod threads;
mod worktrees;

use std::{
    collections::{HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, SystemTime},
};

use serde_json::{Value, json};
use tokio::sync::watch;

use crate::{attachment_writes, state::AppState, time};

const DAY: Duration = Duration::from_secs(24 * 60 * 60);
const SWEEP_INTERVAL: Duration = Duration::from_secs(60 * 60);
const REPORT_ENTRY_LIMIT: usize = 200;
/// `attachmentStore.ts`: a longer id shares its cut segment with others.
const THREAD_SEGMENT_MAX: usize = 80;

/// The last pass's report, `null` before the first.
static REPORT: LazyLock<watch::Sender<Value>> = LazyLock::new(|| watch::channel(Value::Null).0);
/// One pass at a time.
static SWEEPING: Mutex<()> = Mutex::new(());
/// Whether a pass nobody asked for is already waiting its turn.
static QUEUED: AtomicBool = AtomicBool::new(false);

pub(crate) fn reports() -> watch::Receiver<Value> {
    REPORT.subscribe()
}

/// What deleted chats' worktrees still wait for, which decides whether a session
/// stop is worth a sweep.
struct Deletions {
    waiting: bool,
    kept: Vec<String>,
    seen: u64,
    swept: u64,
}

static DELETIONS: Mutex<Deletions> = Mutex::new(Deletions {
    waiting: true,
    kept: Vec::new(),
    seen: 0,
    swept: 0,
});

fn deletions() -> std::sync::MutexGuard<'static, Deletions> {
    DELETIONS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `pathKey`: paths compared as Windows does.
fn key(path: &str) -> String {
    let path = ocean_git::worktrees::resolve_path(path, "");
    if cfg!(windows) {
        path.to_lowercase()
    } else {
        path
    }
}

/// Whether `target` is below `root`, not the folder itself.
fn inside(root: &str, target: &str) -> bool {
    let (root, target) = (key(root), key(target));
    target.len() > root.len()
        && target.starts_with(&root)
        && (root.ends_with(std::path::MAIN_SEPARATOR)
            || target[root.len()..].starts_with(std::path::MAIN_SEPARATOR))
}

fn real(path: &Path) -> Option<String> {
    crate::path_safety::canonicalize_strip_verbatim(path)
        .ok()
        .map(|path| path.to_string_lossy().into_owned())
}

/// Whether a committed event makes a sweep worth running.
fn wants_sweep(state: &AppState, event: &crate::writer::StoredEvent) -> bool {
    let mut deletions = deletions();
    if event.event.event_type == "thread.deleted" {
        deletions.seen += 1;
        return true;
    }
    let status = event.event.payload["status"].as_str();
    if event.event.event_type != "provider-session.updated"
        || !matches!(status, Some("stopped" | "error"))
    {
        return false;
    }
    if !deletions.waiting && deletions.seen == deletions.swept {
        let cwd = key(event.event.payload["cwd"].as_str().unwrap_or_default());
        let kept = deletions
            .kept
            .iter()
            .any(|worktree| key(worktree) == cwd || inside(worktree, &cwd));
        if !kept {
            return false;
        }
    }
    drop(deletions);
    if !worktrees::removes_deleted(&state.settings.snapshot().settings) {
        return false;
    }
    // A session can report an error and still be running.
    let session = event.event.payload["id"].as_str().unwrap_or_default();
    status != Some("error")
        || state
            .chat
            .as_ref()
            .is_none_or(|chat| chat.engine.session(session).is_none())
}

/// Runs a pass now and answers its report.
pub(crate) fn run_now(state: &AppState) -> Value {
    let _one = SWEEPING.lock().unwrap_or_else(PoisonError::into_inner);
    sweep(state, "manual")
}

fn request_sweep(state: &Arc<AppState>) {
    if QUEUED.swap(true, Ordering::AcqRel) {
        return;
    }
    let state = state.clone();
    thread::spawn(move || {
        let _one = SWEEPING.lock().unwrap_or_else(PoisonError::into_inner);
        QUEUED.store(false, Ordering::Release);
        sweep(&state, "automatic");
    });
}

/// What of the settings a pass depends on.
fn rules(settings: &Value) -> Value {
    let projects: serde_json::Map<String, Value> = settings["projectSettingsOverrides"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, own)| !own["worktreeCleanup"].is_null())
        .map(|(id, own)| (id.clone(), own["worktreeCleanup"].clone()))
        .collect();
    json!([
        settings["storageCleanup"],
        settings["worktreeCleanup"],
        projects
    ])
}

/// The next committed events, or never where nothing can be committed.
async fn committed(
    commits: &mut Option<tokio::sync::broadcast::Receiver<crate::writer::CommitNotice>>,
) -> Option<Vec<crate::writer::StoredEvent>> {
    let Some(receiver) = commits else {
        return std::future::pending().await;
    };
    match receiver.recv().await {
        Ok(notice) => Some(notice.events),
        // Events were missed, so nothing is known about them.
        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => None,
        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
            *commits = None;
            Some(Vec::new())
        }
    }
}

/// Sweeps once now, then hourly, whenever the rules change, when a chat is
/// deleted and when a session a deleted chat waits for stops.
pub fn start(state: &Arc<AppState>) {
    let mut changes = state.settings.subscribe_changes();
    let mut last = rules(&state.settings.snapshot().settings);
    let state = state.clone();
    let mut commits = state
        .chat
        .as_ref()
        .map(|chat| chat.writer.subscribe_commits());
    tokio::spawn(async move {
        let mut hourly = tokio::time::interval(SWEEP_INTERVAL);
        loop {
            tokio::select! {
                _ = hourly.tick() => request_sweep(&state),
                events = committed(&mut commits) => {
                    let wanted = match events {
                        None => true,
                        Some(events) => {
                            let mut any = false;
                            for event in &events {
                                any |= wants_sweep(&state, event);
                            }
                            any
                        }
                    };
                    if wanted {
                        request_sweep(&state);
                    }
                }
                changed = changes.recv() => {
                    if matches!(changed, Err(tokio::sync::broadcast::error::RecvError::Closed)) {
                        return;
                    }
                    let next = rules(&state.settings.snapshot().settings);
                    if next != last {
                        last = next;
                        request_sweep(&state);
                    }
                }
            }
        }
    });
}

fn entry(
    kind: &str,
    outcome: &str,
    reason: String,
    bytes: Option<u64>,
    files: Option<u64>,
) -> Value {
    json!({
        "kind": kind, "outcome": outcome, "reason": reason, "path": null,
        "projectPath": null, "threadId": null, "threadTitle": null,
        "bytes": bytes, "files": files,
    })
}

#[derive(Default)]
struct Removed {
    files: u64,
    bytes: u64,
}

fn sweep(state: &AppState, trigger: &str) -> Value {
    let started = time::now_iso_utc();
    let now = SystemTime::now();
    let settings = state.settings.snapshot().settings;
    let rules = &settings["storageCleanup"];
    let mut entries = Vec::new();
    let deletions_at_start = deletions().seen;
    if let Err(error) = checkpoints::clean(state) {
        eprintln!("checkpoint ref cleanup failed: {error}");
    }
    leftovers::retry(state, &mut entries);
    let milliseconds = now
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()
        .and_then(|since| i64::try_from(since.as_millis()).ok())
        .unwrap_or_default();
    let swept = worktrees::clean(state, trigger, milliseconds, &mut entries);
    let swept = swept.unwrap_or_else(|reason| {
        eprintln!("worktree cleanup failed: {reason}");
        entries.push(entry("worktree", "failed", reason, None, None));
        worktrees::Swept {
            waiting: true,
            kept: Vec::new(),
        }
    });
    {
        let mut deletions = deletions();
        deletions.waiting = swept.waiting;
        deletions.kept = swept.kept;
        deletions.swept = deletions_at_start;
    }
    let state_dir = state.settings.state_dir().unwrap_or_default();
    for (kind, key, folder, label, singular) in [
        (
            "browser-artifacts",
            "browserArtifactsAfterDays",
            "browser-artifacts",
            "browser artifacts",
            "browser artifact",
        ),
        (
            "logs",
            "logsAfterDays",
            "logs",
            "rotated logs",
            "rotated log",
        ),
    ] {
        let Some(days) = rules[key].as_u64() else {
            continue;
        };
        let mut removed = Removed::default();
        let pass = Files {
            state,
            root: state_dir.join(folder),
            key,
            days,
            now,
            logs: kind == "logs",
        };
        match pass.clean(&mut removed) {
            Ok(()) => entries.push(match removed.files {
                0 => entry(kind, "kept", "No expired files".into(), None, None),
                files => entry(
                    kind,
                    "removed",
                    format!(
                        "Removed {files} {}",
                        if files == 1 { singular } else { label }
                    ),
                    Some(removed.bytes),
                    Some(files),
                ),
            }),
            Err(reason) => {
                eprintln!("storage file cleanup failed for {kind}: {reason}");
                let some = (removed.files > 0).then_some(());
                entries.push(entry(
                    kind,
                    "failed",
                    reason,
                    some.map(|()| removed.bytes),
                    some.map(|()| removed.files),
                ));
            }
        }
    }
    let report = report(trigger, started, entries);
    REPORT.send_replace(report.clone());
    report
}

fn report(trigger: &str, started: String, mut entries: Vec<Value>) -> Value {
    let count = |outcome: &str| {
        entries
            .iter()
            .filter(|entry| entry["outcome"] == outcome)
            .count()
    };
    let counts = json!({
        "removed": count("removed"), "kept": count("kept"), "failed": count("failed"),
    });
    let freed: u64 = entries
        .iter()
        .filter(|entry| entry["outcome"] != "kept")
        .filter_map(|entry| entry["bytes"].as_u64())
        .sum();
    // Failures first, then what went, then folders no chat owns.
    entries.sort_by_key(|entry| match entry["outcome"].as_str() {
        Some("failed") => 0,
        Some("removed") => 1,
        _ if entry["kind"] == "worktree" && entry["threadId"].is_null() => 2,
        _ => 3,
    });
    let omitted = entries.len().saturating_sub(REPORT_ENTRY_LIMIT);
    entries.truncate(REPORT_ENTRY_LIMIT);
    json!({
        "trigger": trigger, "startedAt": started, "finishedAt": time::now_iso_utc(),
        "entries": entries, "counts": counts, "bytesFreed": freed, "omittedCount": omitted,
    })
}

/// A file failure as Node words it.
fn failure(operation: &str, path: &Path, error: &io::Error) -> String {
    let kind = match error.kind() {
        io::ErrorKind::PermissionDenied => "PermissionDenied",
        io::ErrorKind::NotFound => "NotFound",
        io::ErrorKind::ResourceBusy => "Busy",
        _ => "Unknown",
    };
    format!("{kind}: FileSystem.{operation} ({})", path.display())
}

/// The bytes removing `path` gives back: none while another name holds them.
fn reclaimable(path: &Path) -> io::Result<u64> {
    let file = fs::File::open(path)?;
    #[cfg(windows)]
    let (allocated, links) = ocean_windows::file_usage(&file)?;
    #[cfg(unix)]
    let (allocated, links) = {
        use std::os::unix::fs::MetadataExt;
        let found = file.metadata()?;
        (found.blocks() * 512, found.nlink() as u32)
    };
    Ok(if links == 1 { allocated } else { 0 })
}

/// Whether `path` is reached by no link: where it really is is where it says.
fn direct(path: &Path) -> io::Result<bool> {
    let real = crate::path_safety::canonicalize_strip_verbatim(path)?;
    Ok(real == path)
}

/// One category's files.
struct Files<'a> {
    state: &'a AppState,
    root: PathBuf,
    key: &'a str,
    days: u64,
    now: SystemTime,
    logs: bool,
}

/// Which deleted chats a provider log belongs to, by its path below the logs.
type Owners = HashMap<PathBuf, Vec<String>>;

impl Files<'_> {
    fn expired(&self, found: &fs::Metadata) -> bool {
        let age = DAY.saturating_mul(u32::try_from(self.days).unwrap_or(u32::MAX));
        found
            .modified()
            .ok()
            .zip(self.now.checked_sub(age))
            .is_some_and(|(modified, limit)| modified < limit)
    }

    /// False once the person changed the rule, which ends the pass.
    fn remove(&self, path: &Path, removed: &mut Removed) -> Result<bool, String> {
        let current = self.state.settings.snapshot().settings;
        if current["storageCleanup"][self.key].as_u64() != Some(self.days) {
            return Ok(false);
        }
        let bytes = reclaimable(path).map_err(|error| failure("stat", path, &error))?;
        fs::remove_file(path).map_err(|error| failure("remove", path, &error))?;
        removed.files += 1;
        removed.bytes += bytes;
        Ok(true)
    }

    fn clean(&self, removed: &mut Removed) -> Result<(), String> {
        if !self.root.exists() {
            return Ok(());
        }
        // A symlinked parent (a linked home) is fine; a symlinked folder is not.
        let real = |path: &Path| {
            crate::path_safety::canonicalize_strip_verbatim(path)
                .map_err(|error| failure("realPath", path, &error))
        };
        let root = real(&self.root)?;
        let (Some(parent), Some(name)) = (self.root.parent(), self.root.file_name()) else {
            return Ok(());
        };
        if root != real(parent)?.join(name) {
            return Ok(());
        }
        let owners = if self.logs {
            self.deleted_thread_logs()?
        } else {
            Owners::new()
        };
        let mut expired_logs = Vec::new();
        self.visit(&root, &root, &owners, removed, &mut expired_logs)?;
        if expired_logs.is_empty() {
            return Ok(());
        }
        // Read again: a new chat may share a file name with a deleted one.
        let current = self.deleted_thread_logs()?;
        for path in expired_logs {
            let Ok(below) = path.strip_prefix(&root) else {
                continue;
            };
            let key = log_key(below);
            let held: HashSet<&String> = owners.get(&key).into_iter().flatten().collect();
            let still = current
                .get(&key)
                .is_some_and(|now| now.iter().all(|owner| held.contains(owner)));
            let Ok(found) = fs::symlink_metadata(&path) else {
                continue;
            };
            if still
                && found.is_file()
                && self.expired(&found)
                && direct(&path).unwrap_or(false)
                && !self.remove(&path, removed)?
            {
                break;
            }
        }
        Ok(())
    }

    fn visit(
        &self,
        root: &Path,
        directory: &Path,
        owners: &Owners,
        removed: &mut Removed,
        expired_logs: &mut Vec<PathBuf>,
    ) -> Result<bool, String> {
        let listed = |error: io::Error| failure("readDirectory", directory, &error);
        for found in fs::read_dir(directory).map_err(listed)? {
            let found = found.map_err(listed)?;
            let path = found.path();
            let kind = found.file_type().map_err(listed)?;
            let owned = path
                .strip_prefix(root)
                .ok()
                .filter(|below| owners.contains_key(&log_key(below)));
            let eligible =
                !self.logs || rotated(&found.file_name().to_string_lossy()) || owned.is_some();
            if kind.is_symlink() || (kind.is_file() && !eligible) {
                continue;
            }
            let stat =
                fs::symlink_metadata(&path).map_err(|error| failure("stat", &path, &error))?;
            if stat.is_symlink() || !direct(&path).map_err(|e| failure("realPath", &path, &e))? {
                continue;
            }
            if stat.is_dir() && self.logs {
                if !self.visit(root, &path, owners, removed, expired_logs)? {
                    return Ok(false);
                }
            } else if stat.is_file() && eligible && self.expired(&stat) {
                if owned.is_some() {
                    expired_logs.push(path);
                } else if !self.remove(&path, removed)? {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// The provider logs of deleted chats that no live chat writes to.
    fn deleted_thread_logs(&self) -> Result<Owners, String> {
        let Some(chat) = self.state.chat.as_ref() else {
            return Ok(Owners::new());
        };
        let rows = chat
            .writer
            .run(|conn| -> rusqlite::Result<Vec<(String, bool)>> {
                conn.prepare(
                    "SELECT thread_id, deleted_at IS NOT NULL
                     FROM orchestration_v2_projection_threads",
                )?
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect()
            })
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        let name = |thread: &str| Path::new("provider").join(log_name(thread));
        let live: HashSet<PathBuf> = rows
            .iter()
            .filter(|(_, deleted)| !deleted)
            .map(|(thread, _)| log_key(&name(thread)))
            .collect();
        let mut owners = Owners::new();
        for (thread, _) in rows.iter().filter(|(_, deleted)| *deleted) {
            let file = name(thread);
            let key = log_key(&file);
            if !live.contains(&key) {
                owners.entry(key).or_default().push(thread.clone());
            }
        }
        Ok(owners)
    }
}

fn log_key(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        return PathBuf::from(path.to_string_lossy().to_lowercase());
    }
    #[cfg(not(windows))]
    {
        path.to_path_buf()
    }
}

/// `providerThreadLogPath`: the file a chat's provider events go to.
fn log_name(thread: &str) -> String {
    let segment = match attachment_writes::thread_segment(thread) {
        None => "_global".to_string(),
        Some(segment) if thread.encode_utf16().count() <= THREAD_SEGMENT_MAX => segment,
        Some(segment) => {
            use sha2::{Digest, Sha256};
            let hash: String = Sha256::digest(thread.as_bytes())
                .iter()
                .take(8)
                .map(|byte| format!("{byte:02x}"))
                .collect();
            format!("{segment}-{hash}")
        }
    };
    format!("events.{segment}.log")
}

/// `name.log.1` or `name.ndjson.2`: a log already rotated away from.
fn rotated(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(stem, number)| {
        !number.is_empty()
            && number.bytes().all(|byte| byte.is_ascii_digit())
            && (stem.ends_with(".log") || stem.ends_with(".ndjson"))
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn log_key_case_collides_on_windows() {
        assert_eq!(
            log_key(Path::new("provider/events.ThreadA.log")),
            log_key(Path::new("provider/events.threada.log"))
        );
    }
}
