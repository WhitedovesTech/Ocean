//! The progress of each thread's worktree setup, as Node's
//! `project/WorktreeSetupTracker.ts`: the latest snapshot per thread, kept half
//! a minute after it ends.

use std::{
    collections::HashMap,
    sync::{
        Arc, LazyLock, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::time::now_iso_utc;

const STAGE_ORDER: [&str; 5] = ["fetch", "checkout", "submodules", "setup-script", "agent"];
const DETAIL_MAX: usize = 200;
const ERROR_MAX: usize = 2_000;
const TAIL_LINE_MAX: usize = 400;
const TAIL_LINES: usize = 4;
const KEPT: Duration = Duration::from_secs(30);

struct Tracked {
    snapshot: Value,
    /// Set to stop the preparation; `None` once it can no longer be stopped.
    cancel: Option<Arc<AtomicBool>>,
}

#[derive(Default)]
struct Setups {
    threads: HashMap<String, Tracked>,
    sequences: HashMap<String, u64>,
    /// `holdWorkspace`: launches still to bind a worktree, by thread.
    holds: HashMap<String, u32>,
}

/// Keeps a thread's workspace from moving until it is dropped.
pub(crate) struct Hold(String);

pub(crate) fn hold(thread: &str) -> Hold {
    *setups().holds.entry(thread.to_string()).or_default() += 1;
    Hold(thread.to_string())
}

impl Drop for Hold {
    fn drop(&mut self) {
        let mut setups = setups();
        if let Some(count) = setups.holds.get_mut(&self.0) {
            *count -= 1;
            if *count == 0 {
                setups.holds.remove(&self.0);
            }
        }
    }
}

pub(crate) fn holds_workspace(thread: &str) -> bool {
    setups().holds.contains_key(thread)
}

static SETUPS: LazyLock<Mutex<Setups>> = LazyLock::new(Default::default);
static CHANGES: LazyLock<broadcast::Sender<(String, Value)>> =
    LazyLock::new(|| broadcast::channel(64).0);

fn setups() -> MutexGuard<'static, Setups> {
    SETUPS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// At most `max` UTF-16 units, ending in an ellipsis when cut.
fn clamp(text: &str, max: usize) -> String {
    if text.encode_utf16().count() <= max {
        return text.to_string();
    }
    let mut kept = String::new();
    let mut units = 0;
    for character in text.chars() {
        units += character.len_utf16();
        if units > max - 1 {
            break;
        }
        kept.push(character);
    }
    kept.push('\u{2026}');
    kept
}

fn pending(id: &str) -> Value {
    json!({ "id": id, "status": "pending", "startedAt": null, "endedAt": null,
            "percent": null, "detail": null, "tail": [] })
}

fn publish(thread: &str, snapshot: Value) {
    // No subscriber is the usual case.
    let _ = CHANGES.send((thread.to_string(), snapshot));
}

/// Starts a setup and returns the flag that asks it to stop.
pub(crate) fn begin(
    thread: &str,
    branch: Option<&str>,
    base_ref: Option<&str>,
    stages: &[&str],
    project_check_started_at: Option<&str>,
) -> Arc<AtomicBool> {
    let started = now_iso_utc();
    let mut list: Vec<Value> = STAGE_ORDER
        .iter()
        .filter(|id| stages.contains(id))
        .map(|id| pending(id))
        .collect();
    if let Some(at) = project_check_started_at {
        let mut check = pending("check-project");
        check["status"] = json!("done");
        check["startedAt"] = json!(at);
        check["endedAt"] = json!(started);
        list.insert(0, check);
    }
    let cancel = Arc::new(AtomicBool::new(false));
    let mut setups = setups();
    let sequence = setups.sequences.get(thread).map_or(0, |last| last + 1);
    setups.sequences.insert(thread.to_string(), sequence);
    let snapshot = json!({
        "threadId": thread,
        "phase": "running",
        "startedAt": project_check_started_at.unwrap_or(&started),
        "endedAt": null,
        "branch": branch,
        "baseRef": base_ref,
        "worktreePath": null,
        "setupScript": null,
        "stages": list,
        "error": null,
        "sequence": sequence,
        "attemptId": ocean_providers::live::random_uuid(),
    });
    setups.threads.insert(
        thread.to_string(),
        Tracked {
            snapshot: snapshot.clone(),
            cancel: Some(cancel.clone()),
        },
    );
    publish(thread, snapshot);
    cancel
}

pub(crate) fn update(thread: &str, change: impl FnOnce(&mut Value)) -> Option<Value> {
    let mut setups = setups();
    let tracked = setups.threads.get_mut(thread)?;
    change(&mut tracked.snapshot);
    let sequence = tracked.snapshot["sequence"].as_u64().unwrap_or_default() + 1;
    tracked.snapshot["sequence"] = json!(sequence);
    let snapshot = tracked.snapshot.clone();
    setups.sequences.insert(thread.to_string(), sequence);
    publish(thread, snapshot.clone());
    Some(snapshot)
}

fn stage_of(snapshot: &mut Value, id: &str, change: impl FnOnce(&mut Value)) {
    if let Some(stage) = snapshot["stages"]
        .as_array_mut()
        .and_then(|stages| stages.iter_mut().find(|stage| stage["id"] == id))
    {
        change(stage);
    }
}

pub(crate) fn stage(thread: &str, id: &str, change: impl FnOnce(&mut Value)) {
    update(thread, |snapshot| stage_of(snapshot, id, change));
}

pub(crate) fn percent(thread: &str, percent: u32) {
    stage(thread, "checkout", |stage| {
        stage["percent"] = json!(percent)
    });
}

pub(crate) fn detail(thread: &str, id: &str, detail: &str) {
    stage(thread, id, |stage| {
        stage["detail"] = json!(clamp(detail, DETAIL_MAX));
    });
}

pub(crate) fn status(thread: &str, id: &str, status: &str, detail: Option<&str>) {
    let at = now_iso_utc();
    stage(thread, id, |stage| {
        stage["status"] = json!(status);
        if stage["startedAt"].is_null() && status != "pending" {
            stage["startedAt"] = json!(at);
        }
        if status == "running" || status == "pending" {
            stage["endedAt"] = Value::Null;
        } else if stage["endedAt"].is_null() {
            stage["endedAt"] = json!(at);
        }
        if let Some(detail) = detail {
            stage["detail"] = json!(clamp(detail, DETAIL_MAX));
        }
    });
}

pub(crate) fn tail(thread: &str, id: &str, line: &str) {
    stage(thread, id, |stage| {
        if let Some(tail) = stage["tail"].as_array_mut() {
            tail.push(json!(clamp(line, TAIL_LINE_MAX)));
            let extra = tail.len().saturating_sub(TAIL_LINES);
            tail.drain(..extra);
        }
    });
}

/// Ends the setup, `phase` being `done`, `failed` or `cancelled`.
pub(crate) fn finish(thread: &str, phase: &str, error: Option<&str>) {
    let at = now_iso_utc();
    let ended = update(thread, |snapshot| {
        snapshot["phase"] = json!(phase);
        snapshot["endedAt"] = json!(at);
        snapshot["error"] = error.map_or(Value::Null, |error| json!(clamp(error, ERROR_MAX)));
        if let Some(stages) = snapshot["stages"].as_array_mut() {
            for stage in stages
                .iter_mut()
                .filter(|stage| stage["status"] == "running")
            {
                stage["status"] = json!(match phase {
                    "done" => "done",
                    "cancelled" => "skipped",
                    _ => "failed",
                });
                stage["endedAt"] = json!(at);
            }
        }
    });
    let Some(ended) = ended else {
        return;
    };
    uncancellable(thread);
    let thread = thread.to_string();
    thread::spawn(move || {
        thread::sleep(KEPT);
        let mut setups = setups();
        // A later setup of the same thread replaced this one.
        if setups
            .threads
            .get(&thread)
            .is_some_and(|tracked| tracked.snapshot["attemptId"] == ended["attemptId"])
        {
            setups.threads.remove(&thread);
            setups.sequences.remove(&thread);
            publish(&thread, Value::Null);
        }
    });
}

/// Called just before the run is released, so a late cancel cannot undo a
/// thread whose agent has started.
pub(crate) fn uncancellable(thread: &str) {
    if let Some(tracked) = setups().threads.get_mut(thread) {
        tracked.cancel = None;
    }
}

pub(crate) fn cancel(thread: &str) -> bool {
    let setups = setups();
    let Some(tracked) = setups.threads.get(thread) else {
        return false;
    };
    match &tracked.cancel {
        Some(cancel) if tracked.snapshot["phase"] == "running" => {
            cancel.store(true, Ordering::SeqCst);
            true
        }
        _ => false,
    }
}

/// What a subscriber gets first, and the changes after it.
pub(crate) fn subscribe(thread: &str) -> (Value, broadcast::Receiver<(String, Value)>) {
    let setups = setups();
    let changes = CHANGES.subscribe();
    let initial = setups
        .threads
        .get(thread)
        .map_or(Value::Null, |tracked| tracked.snapshot.clone());
    (initial, changes)
}
