//! Cloning a repository for a new project while clients watch, as Node's
//! `project/ProjectCloneTracker.ts`. One clone per destination; a failed or
//! cancelled one can be retried, and deleting the project discards it.

use std::{
    fs,
    path::Path,
    sync::{
        Arc, LazyLock, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use tokio::sync::watch;

use crate::{
    source_control::{self, Prepared, Watch},
    state::AppState,
    time::now_iso_utc,
};

const DETAIL_MAX: usize = 200;
const ERROR_MAX: usize = 2_000;
const DONE_KEPT: Duration = Duration::from_secs(30);
/// Git prints nothing while a transfer waits on a dead connection.
const STALL_AFTER: Duration = Duration::from_secs(20);

#[derive(Clone)]
struct Tracked {
    snapshot: Value,
    prepared: Arc<Prepared>,
    subdirectory: Option<String>,
    /// Set to stop the running clone, and told when its thread has ended.
    cancel: Arc<AtomicBool>,
    ended: Arc<Mutex<()>>,
}

#[derive(Default)]
struct Clones {
    /// In the order they were started.
    entries: Vec<(String, Tracked)>,
    sequence: u64,
}

impl Clones {
    fn get(&mut self, project: &str) -> Option<&mut Tracked> {
        self.entries
            .iter_mut()
            .find(|(id, _)| id == project)
            .map(|(_, tracked)| tracked)
    }

    fn list(&self) -> Value {
        Value::Array(
            self.entries
                .iter()
                .map(|(_, tracked)| tracked.snapshot.clone())
                .collect(),
        )
    }
}

static CLONES: LazyLock<Mutex<Clones>> = LazyLock::new(Default::default);
/// Start, cancel, retry and discard run one at a time.
static ACTIONS: Mutex<()> = Mutex::new(());
static CHANGES: LazyLock<watch::Sender<Value>> = LazyLock::new(|| watch::channel(json!([])).0);

fn held<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The list as it is now and after each change; a slow reader gets the newest.
pub(crate) fn subscribe() -> watch::Receiver<Value> {
    CHANGES.subscribe()
}

fn publish(clones: &Clones) {
    CHANGES.send_replace(clones.list());
}

fn change(project: &str, apply: impl FnOnce(&mut Value)) {
    let mut clones = held(&CLONES);
    clones.sequence += 1;
    let sequence = clones.sequence;
    let Some(tracked) = clones.get(project) else {
        return;
    };
    apply(&mut tracked.snapshot);
    tracked.snapshot["sequence"] = json!(sequence);
    publish(&clones);
}

fn remove(project: &str) {
    let mut clones = held(&CLONES);
    let before = clones.entries.len();
    clones.entries.retain(|(id, _)| id != project);
    if clones.entries.len() != before {
        publish(&clones);
    }
}

fn clamp(text: &str, max: usize) -> String {
    if text.encode_utf16().count() <= max {
        return text.to_string();
    }
    let mut units = 0;
    let mut kept: String = text
        .chars()
        .take_while(|c| {
            units += c.len_utf16();
            units < max
        })
        .collect();
    kept.push('\u{2026}');
    kept
}

/// `parseGitCloneProgressLine`: the stage, percent and rate of one line.
fn progress_line(line: &str) -> Option<(&'static str, Option<u64>, Option<String>)> {
    let line = line.trim();
    let stage = [
        ("remote: Enumerating objects", "counting"),
        ("remote: Counting objects", "counting"),
        ("remote: Compressing objects", "counting"),
        ("Receiving objects", "receiving"),
        ("Resolving deltas", "resolving"),
        ("Updating files", "checkout"),
        ("Checking out files", "checkout"),
        ("Filtering content", "checkout"),
    ]
    .iter()
    .find(|(prefix, _)| line.starts_with(prefix))?
    .1;
    let counted = line.match_indices(':').find_map(|(at, _)| {
        let rest = line[at + 1..]
            .strip_prefix(char::is_whitespace)?
            .trim_start();
        let (percent, rest) = rest.split_once('%')?;
        let percent: u64 = percent.parse().ok()?;
        let rest = rest.strip_prefix(char::is_whitespace)?.trim_start();
        let (done, rest) = rest.strip_prefix('(')?.split_once('/')?;
        let (total, tail) = rest.split_once(')')?;
        done.parse::<u64>().ok()?;
        total.parse::<u64>().ok()?;
        Some((percent, tail))
    });
    let Some((percent, tail)) = counted else {
        return Some((stage, None, None));
    };
    let mut tail = tail.trim_end();
    tail = tail.strip_suffix(", done.").map_or(tail, str::trim_end);
    if !tail.is_empty() && !tail.starts_with(',') {
        return Some((stage, None, None));
    }
    let detail = tail.get(1..).unwrap_or_default().trim();
    Some((
        stage,
        Some(percent.min(100)),
        (!detail.is_empty() && detail != "done.").then(|| detail.to_string()),
    ))
}

fn finish(project: &str, phase: &str, error: Option<&str>) {
    let at = now_iso_utc();
    change(project, |snapshot| {
        snapshot["phase"] = json!(phase);
        snapshot["endedAt"] = json!(at);
        if phase == "done" {
            snapshot["percent"] = json!(100);
        }
        snapshot["stalled"] = json!(false);
        snapshot["error"] = error.map_or(Value::Null, |error| json!(clamp(error, ERROR_MAX)));
    });
}

/// Points the project at its folder, or the chosen one below it.
fn cloned(state: &AppState, project: &str, tracked: &Tracked) {
    let root = &tracked.prepared.path;
    let inside = tracked.subdirectory.as_deref().and_then(|below| {
        let below = Path::new(below);
        let plain = below
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_)));
        let nested = root.join(below);
        (plain && nested.is_dir()).then_some(nested)
    });
    let folder = inside.unwrap_or_else(|| root.clone());
    // The folder was empty when the project was made.
    crate::repo_identity::refresh(&folder.to_string_lossy());
    let update = json!({
        "type": "project.update",
        "commandId": format!("project-clone-done:{project}"),
        "projectId": project,
        "workspaceRoot": folder.to_string_lossy(),
    });
    let Some(chat) = &state.chat else {
        return;
    };
    if let Err(error) = chat.mutate_project(&state.settings, &update) {
        eprintln!("updating a cloned project failed: {error}");
    }
    crate::git::refresh_status_detached(state, &folder.to_string_lossy());
}

fn run(state: Arc<AppState>, project: String, tracked: Tracked) {
    let started = thread::Builder::new()
        .name("ocean-clone".into())
        .spawn(move || {
            let _running = held(&tracked.ended);
            let heard = Arc::new(Mutex::new(Instant::now()));
            let finished = Arc::new(AtomicBool::new(false));
            {
                let (project, heard, finished) = (project.clone(), heard.clone(), finished.clone());
                thread::spawn(move || {
                    let mut told = None;
                    while !finished.load(Ordering::SeqCst) {
                        thread::sleep(Duration::from_millis(500));
                        let last = *held(&heard);
                        if last.elapsed() >= STALL_AFTER && told != Some(last) {
                            told = Some(last);
                            change(&project, |snapshot| snapshot["stalled"] = json!(true));
                        }
                    }
                });
            }
            let on_line = |line: &str| {
                let Some((stage, percent, detail)) = progress_line(line) else {
                    return;
                };
                *held(&heard) = Instant::now();
                change(&project, |snapshot| {
                    snapshot["stage"] = json!(stage);
                    snapshot["percent"] = json!(percent);
                    snapshot["detail"] = json!(detail.map(|detail| clamp(&detail, DETAIL_MAX)));
                    snapshot["stalled"] = json!(false);
                });
            };
            let outcome = source_control::clone_prepared(
                &tracked.prepared,
                &Watch {
                    on_line: Some(&on_line),
                    cancel: &tracked.cancel,
                },
            );
            finished.store(true, Ordering::SeqCst);
            match outcome {
                Ok(_) => {
                    cloned(&state, &project, &tracked);
                    finish(&project, "done", None);
                    let attempt = tracked.cancel.clone();
                    let project = project.clone();
                    thread::spawn(move || {
                        thread::sleep(DONE_KEPT);
                        let same = held(&CLONES)
                            .get(&project)
                            .is_some_and(|now| Arc::ptr_eq(&now.cancel, &attempt));
                        if same {
                            remove(&project);
                        }
                    });
                }
                Err(_) if tracked.cancel.load(Ordering::SeqCst) => {
                    finish(&project, "cancelled", None);
                }
                Err(error) => {
                    let detail = error["detail"]
                        .as_str()
                        .unwrap_or("The repository could not be cloned.");
                    finish(&project, "failed", Some(detail));
                }
            }
        });
    if let Err(error) = started {
        eprintln!("starting a clone failed: {error}");
    }
}

/// Only a partial clone may be deleted: other files arrived after the folder
/// was found empty.
fn discard_folder(path: &Path) -> Result<(), Value> {
    let fail = |detail: &str| {
        json!({"_tag": "SourceControlRepositoryError", "provider": "unknown",
               "operation": "discardClone", "detail": detail})
    };
    let names: Vec<_> = match fs::read_dir(path) {
        Ok(entries) => entries
            .collect::<std::io::Result<Vec<_>>>()
            .map_err(|_| fail("The clone destination could not be inspected."))?
            .into_iter()
            .map(|entry| entry.file_name())
            .collect(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(_) => return Err(fail("The clone destination could not be inspected.")),
    };
    if !names.is_empty() && !names.iter().any(|name| name == ".git") {
        return Err(fail(
            "Destination path contains files that are not from the clone.",
        ));
    }
    let failed = || fail("The partial clone could not be removed.");
    // Git closes its files a moment after it is stopped.
    for attempt in 0.. {
        // `remove_dir_all` removes a link inside, never what it points at.
        match fs::remove_dir_all(path) {
            Ok(()) => break,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(_) if attempt == 20 => return Err(failed()),
            Err(_) => thread::sleep(Duration::from_millis(100)),
        }
    }
    fs::create_dir_all(path).map_err(|_| failed())
}

fn start(state: &Arc<AppState>, payload: &Value) -> Result<Value, Value> {
    let prepared = source_control::prepare_clone(state, payload)?;
    let project = payload["projectId"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let title = payload["title"].as_str().unwrap_or_default().trim();
    let destination = prepared.path.to_string_lossy().into_owned();
    let remote_url = prepared.remote_url();
    let repository = prepared.repository();
    let busy = || {
        json!({"_tag": "SourceControlRepositoryError",
               "provider": payload["provider"].as_str().unwrap_or("unknown"),
               "operation": "cloneRepository",
               "detail": "A clone into this destination is already in progress."})
    };
    {
        let clones = held(&CLONES);
        let overlaps = |(id, tracked): &&(String, Tracked)| {
            *id == project || tracked.prepared.path == prepared.path
        };
        // A failed or cancelled clone left nothing, so a fresh start replaces it.
        if clones
            .entries
            .iter()
            .filter(overlaps)
            .any(|(_, tracked)| tracked.snapshot["phase"] == "running")
        {
            return Err(busy());
        }
    }
    let chat = state.chat.as_ref().ok_or_else(busy)?;
    let create = json!({
        "type": "project.create",
        "commandId": format!("project-clone-create:{project}"),
        "projectId": project,
        "title": title,
        "workspaceRoot": destination,
        "createWorkspaceRootIfMissing": true,
    });
    let project = match chat.mutate_project(&state.settings, &create) {
        Ok(_) => project,
        // A failed clone's project still owns its empty folder after a restart
        // forgot the clone; clone for that project instead.
        Err(error) if error["_tag"] == "ProjectWorkspaceConflictError" => {
            error["conflictingProjectId"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        }
        Err(_) => {
            return Err(json!({"_tag": "OrchestrationDispatchCommandError",
                              "message": "Failed to create clone project."}));
        }
    };
    let snapshot = json!({
        "projectId": project,
        "remoteUrl": remote_url,
        "destinationPath": destination,
        "repository": repository,
        "phase": "running",
        "stage": "connecting",
        "percent": null,
        "detail": null,
        "stalled": false,
        "error": null,
        "startedAt": now_iso_utc(),
        "endedAt": null,
    });
    let tracked = Tracked {
        snapshot,
        subdirectory: payload["subdirectory"].as_str().map(str::to_string),
        cancel: Arc::default(),
        ended: Arc::default(),
        prepared: Arc::new(prepared),
    };
    {
        let mut clones = held(&CLONES);
        let path = tracked.prepared.path.clone();
        clones
            .entries
            .retain(|(id, other)| *id != project && other.prepared.path != path);
        clones.sequence += 1;
        let mut tracked = tracked.clone();
        tracked.snapshot["sequence"] = json!(clones.sequence);
        clones.entries.push((project.clone(), tracked));
        publish(&clones);
    }
    run(state.clone(), project.clone(), tracked);
    Ok(json!({"projectId": project, "cwd": destination,
              "remoteUrl": remote_url, "repository": repository}))
}

fn tracked(project: &str) -> Option<Tracked> {
    held(&CLONES).get(project).cloned()
}

/// Stops a running clone and waits for it to end.
fn stop(tracked: &Tracked) {
    tracked.cancel.store(true, Ordering::SeqCst);
    drop(held(&tracked.ended));
}

fn cancel(project: &str) -> bool {
    let Some(entry) = tracked(project).filter(|entry| entry.snapshot["phase"] == "running") else {
        return false;
    };
    stop(&entry);
    // Git may have finished while the stop was landing.
    let phase = tracked(project).map(|entry| entry.snapshot["phase"].clone());
    if phase.as_ref().is_some_and(|phase| phase == "done") {
        return true;
    }
    if phase.is_some_and(|phase| phase == "running") {
        finish(project, "cancelled", None);
    }
    let _ = discard_folder(&entry.prepared.path);
    true
}

fn retry(state: &Arc<AppState>, project: &str) -> Result<bool, Value> {
    let Some(entry) = tracked(project).filter(|entry| {
        matches!(
            entry.snapshot["phase"].as_str(),
            Some("failed" | "cancelled")
        )
    }) else {
        return Ok(false);
    };
    // The thread that reported the failure may still be ending.
    drop(held(&entry.ended));
    discard_folder(&entry.prepared.path)?;
    let at = now_iso_utc();
    change(project, |snapshot| {
        snapshot["phase"] = json!("running");
        snapshot["stage"] = json!("connecting");
        for name in ["percent", "detail", "error", "endedAt"] {
            snapshot[name] = Value::Null;
        }
        snapshot["stalled"] = json!(false);
        snapshot["startedAt"] = json!(at);
    });
    let Some(mut again) = tracked(project) else {
        return Ok(false);
    };
    again.cancel = Arc::default();
    if let Some(entry) = held(&CLONES).get(project) {
        entry.cancel = again.cancel.clone();
    }
    run(state.clone(), project.to_string(), again);
    Ok(true)
}

/// Forgets a project's clone when the project is deleted, removing what an
/// unfinished one left.
pub(crate) fn discard(project: &str) {
    let _one = held(&ACTIONS);
    let Some(entry) = tracked(project) else {
        return;
    };
    if entry.snapshot["phase"] == "running" {
        stop(&entry);
    }
    // A complete checkout is the user's.
    if tracked(project).is_some_and(|now| now.snapshot["phase"] != "done") {
        let _ = discard_folder(&entry.prepared.path);
    }
    remove(project);
}

/// Whether a thread cannot be launched in this project yet.
pub(crate) fn blocks(project: &str) -> bool {
    tracked(project).is_some_and(|entry| entry.snapshot["phase"] != "done")
}

pub(crate) fn is_method(tag: &str) -> bool {
    matches!(
        tag,
        "projectClone.start" | "projectClone.cancel" | "projectClone.retry"
    )
}

/// Carries out one request. Blocking.
pub(crate) fn answer(state: &Arc<AppState>, tag: &str, payload: &Value) -> Result<Value, Value> {
    let _one = held(&ACTIONS);
    let project = payload["projectId"].as_str().unwrap_or_default();
    match tag {
        "projectClone.start" => start(state, payload),
        "projectClone.cancel" => Ok(json!({"applied": cancel(project)})),
        _ => Ok(json!({"applied": retry(state, project)?})),
    }
}
