//! The Diagnostics page's processes, resource history and trace summary, as
//! Node's `resourceTelemetry` and `diagnostics` modules answer them. The
//! sampling is the resource monitor's, the same program Node runs.

mod history;
mod host_resources;
mod model;
mod monitor;
mod trace;

use std::{
    collections::HashMap,
    fs::File,
    io::Write as _,
    path::PathBuf,
    sync::{
        Arc, LazyLock, Mutex, MutexGuard, OnceLock, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
};

use serde_json::{Value, json};
use tokio::{sync::broadcast, task::AbortHandle};

use model::{Counters, Desktop, Previous, Process, Snapshot};
use monitor::{Event, Health, Monitor};

pub(crate) const STREAM: &str = "subscribeResourceTelemetry";
const SAMPLE_INTERVAL_MS: u64 = 1_000;
const BATTERY_SAMPLE_INTERVAL_MS: u64 = 5_000;
const CONSTRAINED_SAMPLE_INTERVAL_MS: u64 = 15_000;
const UNDESCRIBED: &str = "Desktop telemetry descriptor is unavailable in 'web' mode.";

/// The sidecar the desktop app named at start.
static NAMED_MONITOR: OnceLock<String> = OnceLock::new();
/// The last telemetry of the desktop app, whether it sends any, and whether it greeted us.
static DESKTOP: LazyLock<Mutex<(bool, bool, Option<Desktop>)>> = LazyLock::new(Default::default);
/// Where the desktop app is told that the page wants its process metrics.
static DESKTOP_CONTROL: OnceLock<Mutex<File>> = OnceLock::new();
/// The one telemetry service; its sidecar starts at the first request.
static SERVICE: OnceLock<Arc<Telemetry>> = OnceLock::new();

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

/// A `DateTime.Utc` on the wire.
fn format_ms_iso(millis: i64) -> String {
    let millis = u64::try_from(millis).unwrap_or(0);
    crate::time::format_iso_utc(millis / 1_000, (millis % 1_000) as u32)
}

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn name_monitor(path: &str) {
    let _ = NAMED_MONITOR.set(path.to_string());
}

pub(crate) fn desktop_connected(control: Option<File>) {
    lock(&DESKTOP).0 = true;
    if let Some(control) = control {
        let _ = DESKTOP_CONTROL.set(Mutex::new(control));
    }
}

pub(crate) fn desktop_hello() {
    lock(&DESKTOP).1 = true;
}

/// One `desktopTelemetry` message.
pub(crate) fn desktop_sample(message: &Value) {
    if let Ok(sample) = serde_json::from_value::<Desktop>(message.clone()) {
        lock(&DESKTOP).2 = Some(sample.clone());
        if let Some(telemetry) = SERVICE.get() {
            telemetry.ingest_desktop(sample);
        }
    }
}

fn demand(enabled: bool) {
    if let Some(control) = DESKTOP_CONTROL.get() {
        let line = format!(
            "{}\n",
            json!({"version": 1, "type": "setDiagnosticsDemand", "enabled": enabled})
        );
        let _ = lock(control).write_all(line.as_bytes());
    }
}

fn some(value: impl Into<Value>) -> Value {
    json!({"_tag": "Some", "value": value.into()})
}

fn optional(value: Option<impl Into<Value>>) -> Value {
    value.map_or_else(|| json!({"_tag": "None"}), some)
}

fn sample_interval() -> u64 {
    let desktop = lock(&DESKTOP);
    let Some(power) = desktop.2.as_ref().map(|sample| &sample.power) else {
        return SAMPLE_INTERVAL_MS;
    };
    if power["stale"] == true || power["source"] == "unknown" {
        SAMPLE_INTERVAL_MS
    } else if power["suspended"] == true
        || power["locked"] == "true"
        || power["lowPowerMode"] == "true"
        || matches!(power["thermalState"].as_str(), Some("serious" | "critical"))
    {
        CONSTRAINED_SAMPLE_INTERVAL_MS
    } else if power["onBattery"] == "true" {
        BATTERY_SAMPLE_INTERVAL_MS
    } else {
        SAMPLE_INTERVAL_MS
    }
}

/// What the last sample made.
struct Latest {
    read_at: i64,
    processes: Vec<Process>,
    groups: Value,
}

struct State {
    native: Option<Arc<Snapshot>>,
    previous: Previous,
    counters: Counters,
    last_sequence: i64,
    generation: u32,
    latest: Latest,
}

pub(crate) struct Telemetry {
    monitor: Monitor,
    state: Mutex<State>,
    changes: broadcast::Sender<()>,
    watchers: AtomicUsize,
    pump: Mutex<Option<AbortHandle>>,
}

/// The one telemetry service; its sidecar starts at the first request.
pub(crate) fn service() -> Arc<Telemetry> {
    Arc::clone(SERVICE.get_or_init(|| {
        let named = [
            std::env::var("OCEAN_RESOURCE_MONITOR_PATH").ok(),
            NAMED_MONITOR.get().cloned(),
        ];
        let now = now_ms();
        let empty = model::merge(model::Merge {
            server_pid: std::process::id(),
            sidecar_pid: None,
            fallback_sampled_at_ms: now,
            native: None,
            desktop: None,
            electron_roots: &HashMap::new(),
            previous: &Previous::new(),
            counters: Counters::default(),
            update_previous: false,
            accumulate: false,
        });
        Arc::new(Telemetry {
            monitor: Monitor::new(monitor::find(&named)),
            state: Mutex::new(State {
                native: None,
                previous: Previous::new(),
                counters: Counters::default(),
                last_sequence: -1,
                generation: 0,
                latest: Latest {
                    read_at: now,
                    groups: empty.groups(),
                    processes: Vec::new(),
                },
            }),
            changes: broadcast::channel(8).0,
            watchers: AtomicUsize::new(0),
            pump: Mutex::new(None),
        })
    }))
}

impl Telemetry {
    /// Makes a sample the latest, unless a later one already is.
    fn ingest(&self, sample: Arc<Snapshot>) {
        let health = self.monitor.health();
        let desktop = lock(&DESKTOP).2.clone();
        let mut state = lock(&self.state);
        if health.restarts < state.generation
            || health.restarts == state.generation && sample.sequence <= state.last_sequence
        {
            return;
        }
        let mut roots: HashMap<u32, Option<i64>> = sample
            .external_processes
            .iter()
            .flatten()
            .map(|process| (process.pid, process.start_time_ms))
            .collect();
        if let Some(desktop) = &desktop {
            roots.entry(desktop.electron_pid).or_insert(None);
        }
        let merged = model::merge(model::Merge {
            server_pid: std::process::id(),
            sidecar_pid: health.pid,
            fallback_sampled_at_ms: state.latest.read_at,
            native: Some(&sample),
            desktop: desktop.as_ref(),
            electron_roots: &roots,
            previous: &state.previous,
            counters: state.counters,
            update_previous: true,
            accumulate: true,
        });
        state.latest = Latest {
            read_at: merged.sampled_at_ms,
            groups: merged.groups(),
            processes: merged
                .deltas
                .into_iter()
                .map(|delta| delta.process)
                .collect(),
        };
        state.previous = merged.previous;
        state.counters = merged.counters;
        state.last_sequence = sample.sequence;
        state.generation = health.restarts;
        state.native = Some(sample);
        drop(state);
        let _ = self.changes.send(());
    }

    fn ingest_desktop(&self, desktop: Desktop) {
        let health = self.monitor.health();
        let mut state = lock(&self.state);
        let native = state.native.clone();
        let mut roots: HashMap<u32, Option<i64>> = native
            .as_deref()
            .and_then(|sample| sample.external_processes.as_deref())
            .into_iter()
            .flatten()
            .map(|process| (process.pid, process.start_time_ms))
            .collect();
        roots.entry(desktop.electron_pid).or_insert(None);
        let merged = model::merge(model::Merge {
            server_pid: std::process::id(),
            sidecar_pid: health.pid,
            fallback_sampled_at_ms: state.latest.read_at,
            native: native.as_deref(),
            desktop: Some(&desktop),
            electron_roots: &roots,
            previous: &state.previous,
            counters: state.counters,
            update_previous: false,
            accumulate: false,
        });
        state.latest = Latest {
            read_at: merged.sampled_at_ms,
            groups: merged.groups(),
            processes: merged
                .deltas
                .into_iter()
                .map(|delta| delta.process)
                .collect(),
        };
        drop(state);
        if self.watchers.load(Ordering::SeqCst) > 0 {
            let _ = self.changes.send(());
        }
    }

    async fn refresh(&self) -> Result<(), String> {
        let sample = self.monitor.sample().await?;
        self.ingest(Arc::new(sample));
        Ok(())
    }

    fn health(&self, native: &Health, snapshot: Option<&Snapshot>) -> Value {
        let desktop = lock(&DESKTOP);
        let (status, sampled, error) = match (desktop.0, desktop.1, &desktop.2) {
            (false, _, _) => ("unavailable", None, Some(UNDESCRIBED)),
            (true, false, None) => ("starting", None, None),
            (true, true, None) => ("healthy", None, None),
            (true, _, Some(sample)) => ("healthy", Some(sample.sampled_at_unix_ms), None),
        };
        let count = |of: fn(&Snapshot) -> i64| snapshot.map_or(0, of);
        json!({
            "native": {
                "status": native.status,
                "lastSampleAt": optional(native.last_sample_at.map(format_ms_iso)),
                "lastError": optional(native.last_error.clone()),
            },
            "desktop": {
                "status": status,
                "lastSampleAt": optional(sampled.map(format_ms_iso)),
                "lastError": optional(error),
            },
            "sidecarVersion": optional(native.version.clone()),
            "sidecarPid": optional(native.pid),
            "restartCount": native.restarts,
            "collectionDurationMicros": count(|s| s.collection_duration_micros),
            "scannedProcessCount": count(|s| s.scanned_process_count),
            "retainedProcessCount": count(|s| s.retained_process_count),
            "inaccessibleProcessCount": count(|s| s.inaccessible_process_count),
        })
    }

    /// The latest `ResourceTelemetrySnapshot`.
    pub(crate) fn snapshot(&self) -> Value {
        let native = self.monitor.health();
        let desktop = lock(&DESKTOP).2.clone();
        let state = lock(&self.state);
        let read_at = format_ms_iso(state.latest.read_at);
        let power = desktop.as_ref().map_or_else(
            || {
                json!({
                    "source": "unknown",
                    "idle": "unknown",
                    "idleSeconds": null,
                    "locked": "unknown",
                    "suspended": false,
                    "onBattery": "unknown",
                    "lowPowerMode": "unknown",
                    "thermalState": "unknown",
                    "stale": true,
                    "updatedAt": read_at,
                })
            },
            |desktop| desktop.power.clone(),
        );
        json!({
            "readAt": read_at,
            "sampleIntervalMs": self.monitor.interval_ms(),
            "processes": state.latest.processes,
            "groups": state.latest.groups,
            "power": power,
            "speedLimitPercent": optional(desktop.and_then(|d| d.speed_limit_percent)),
            "attribution": {"readAt": format_ms_iso(now_ms()), "entries": []},
            "health": self.health(&native, state.native.as_deref()),
        })
    }

    /// Samples while someone watches; the guard ends it.
    async fn watch(self: &Arc<Self>) -> Guard {
        if self.watchers.fetch_add(1, Ordering::SeqCst) == 0 {
            demand(true);
            let mut events = self.monitor.subscribe();
            let telemetry = Arc::clone(self);
            let task = tokio::spawn(async move {
                loop {
                    match events.recv().await {
                        Ok(Event::Sample(sample)) => telemetry.ingest(sample),
                        Ok(Event::Health) => {
                            let _ = telemetry.changes.send(());
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {}
                        Err(broadcast::error::RecvError::Closed) => return,
                    }
                }
            });
            *lock(&self.pump) = Some(task.abort_handle());
            self.monitor.set_collection(sample_interval(), true).await;
            let _ = self.refresh().await;
        }
        Guard(Arc::clone(self))
    }

    async fn history(&self, payload: &Value) -> (history::History, Health, Option<Arc<Snapshot>>) {
        let number = |name: &str| payload[name].as_i64().unwrap_or(0);
        let (window, bucket) = history::normalize(number("windowMs"), number("bucketMs"));
        let snapshots = match self.monitor.history(window).await {
            Ok(snapshots) => snapshots,
            Err(error) => {
                eprintln!("could not read the resource monitor's history: {error}");
                Vec::new()
            }
        };
        let health = self.monitor.health();
        let desktop = lock(&DESKTOP).2.clone();
        let built = history::build(history::Input {
            read_at: now_ms(),
            window_ms: window,
            bucket_ms: bucket,
            since: payload["sinceTimestamp"].as_i64(),
            server_pid: std::process::id(),
            sidecar_pid: health.pid,
            desktop: desktop.as_ref(),
            snapshots,
        });
        let native = lock(&self.state).native.clone();
        (built, health, native)
    }
}

pub(crate) struct Guard(Arc<Telemetry>);

impl Drop for Guard {
    fn drop(&mut self) {
        if self.0.watchers.fetch_sub(1, Ordering::SeqCst) != 1 {
            return;
        }
        demand(false);
        if let Some(pump) = lock(&self.0.pump).take() {
            pump.abort();
        }
        let telemetry = Arc::clone(&self.0);
        tokio::spawn(async move {
            // A watcher may have come back before this runs.
            if telemetry.watchers.load(Ordering::SeqCst) == 0 {
                telemetry.monitor.set_collection(0, false).await;
            }
        });
    }
}

/// One client's live view.
pub(crate) struct Watch {
    telemetry: Arc<Telemetry>,
    changes: broadcast::Receiver<()>,
    guard: Option<Guard>,
}

impl Watch {
    pub(crate) fn new() -> Self {
        let telemetry = service();
        Self {
            changes: telemetry.changes.subscribe(),
            telemetry,
            guard: None,
        }
    }

    /// The latest snapshot first, then one at each change.
    pub(crate) async fn next(&mut self) -> Result<Value, Value> {
        if self.guard.is_none() {
            self.guard = Some(self.telemetry.watch().await);
            self.changes = self.telemetry.changes.subscribe();
        } else {
            while let Err(error) = self.changes.recv().await {
                if error == broadcast::error::RecvError::Closed {
                    std::future::pending::<()>().await;
                }
            }
        }
        Ok(self.telemetry.snapshot())
    }
}

/// `formatElapsed`.
fn elapsed(run_time_ms: i64) -> String {
    let total = run_time_ms.max(0) / 1_000;
    let (hours, minutes, seconds) = (total / 3_600, total % 3_600 / 60, total % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

/// The descendants the page may end.
fn signalable(category: &str) -> bool {
    matches!(category, "server-child" | "provider-root" | "terminal-root")
}

fn label(process: &Process) -> &str {
    [&process.command, &process.name]
        .into_iter()
        .find(|text| !text.is_empty())
        .map_or("unknown", String::as_str)
}

async fn process_diagnostics(telemetry: &Telemetry) -> Value {
    let _ = telemetry.refresh().await;
    let health = telemetry.monitor.health();
    let state = lock(&telemetry.state);
    let processes: Vec<Value> = state
        .latest
        .processes
        .iter()
        .filter(|process| signalable(process.category))
        .map(|process| {
            json!({
                "pid": process.identity.pid,
                "startTimeMs": process.identity.start_time_ms,
                "ppid": process.ppid,
                "pgid": {"_tag": "None"},
                "status": if process.status.is_empty() { "Unknown" } else { &process.status },
                "cpuPercent": process.cpu_percent,
                "rssBytes": process.resident_bytes,
                "elapsed": elapsed(process.run_time_ms),
                "command": label(process),
                "name": label(process),
                "depth": process.depth.saturating_sub(1),
                "childPids": process.child_pids,
            })
        })
        .collect();
    let total = |name: &str| {
        processes
            .iter()
            .filter_map(|process| process[name].as_f64())
            .sum::<f64>()
    };
    json!({
        "serverPid": std::process::id(),
        "readAt": format_ms_iso(state.latest.read_at),
        "processCount": processes.len(),
        "totalRssBytes": processes
            .iter()
            .filter_map(|process| process["rssBytes"].as_i64())
            .sum::<i64>(),
        "totalCpuPercent": total("cpuPercent"),
        "processes": processes,
        "error": optional(health.last_error.map(|message| json!({"message": message}))),
    })
}

/// Ends a descendant of this server, checked against a fresh sample and again
/// on the handle that ends it.
async fn signal(telemetry: &Telemetry, pid: u32, started: i64, signal: &str) -> Value {
    let refused = |message: String| json!({"pid": pid, "signal": signal, "signaled": false, "message": some(message)});
    if pid == std::process::id() {
        return refused("Refusing to signal the Ocean server process.".into());
    }
    if telemetry.refresh().await.is_err() {
        return refused(format!(
            "Could not refresh process {pid}; refusing to signal a stale identity."
        ));
    }
    let category = lock(&telemetry.state)
        .latest
        .processes
        .iter()
        .find(|process| process.identity.pid == pid && process.identity.start_time_ms == started)
        .map(|process| process.category);
    let stale = || format!("Process {pid} no longer matches the selected process identity.");
    let Some(category) = category else {
        return refused(stale());
    };
    if !signalable(category) {
        return refused(format!(
            "Process {pid} is not a signalable Ocean backend descendant."
        ));
    }
    match terminate(pid, started) {
        Ok(true) => json!({
            "pid": pid,
            "signal": signal,
            "signaled": true,
            "message": {"_tag": "None"},
        }),
        Ok(false) => refused(stale()),
        Err(_) => refused("Failed to signal process.".into()),
    }
}

#[cfg(windows)]
fn terminate(pid: u32, started: i64) -> std::io::Result<bool> {
    ocean_windows::terminate_if_started(pid, u64::try_from(started).unwrap_or(0))
}

#[cfg(not(windows))]
fn terminate(_pid: u32, _started: i64) -> std::io::Result<bool> {
    Err(std::io::ErrorKind::Unsupported.into())
}

/// `ProcessResourceMonitor`: the history of the server's own processes.
async fn process_history(telemetry: &Telemetry, payload: &Value) -> Value {
    let (history, health, _) = telemetry.history(payload).await;
    let processes: Vec<Value> = history
        .processes
        .iter()
        .filter(|process| {
            matches!(
                process["category"].as_str(),
                Some("server" | "server-child" | "provider-root" | "terminal-root")
            )
        })
        .map(|process| {
            let identity = &process["identity"];
            let text = |name: &str| {
                process[name]
                    .as_str()
                    .filter(|text| !text.is_empty())
                    .map(String::from)
            };
            let label = text("command")
                .or_else(|| text("name"))
                .unwrap_or_else(|| "unknown".into());
            json!({
                "processKey": format!("{}:{}", identity["pid"], identity["startTimeMs"]),
                "pid": identity["pid"],
                "ppid": process["ppid"],
                "command": label,
                "name": label,
                "depth": process["depth"],
                "isServerRoot": process["category"] == "server",
                "firstSeenAt": process["firstSeenAt"],
                "lastSeenAt": process["lastSeenAt"],
                "currentCpuPercent": process["currentCpuPercent"],
                "avgCpuPercent": process["avgCpuPercent"],
                "maxCpuPercent": process["maxCpuPercent"],
                "cpuSecondsApprox": process["cpuTimeMs"].as_f64().unwrap_or(0.0) / 1_000.0,
                "currentRssBytes": process["currentRssBytes"],
                "maxRssBytes": process["peakRssBytes"],
                "sampleCount": process["sampleCount"],
            })
        })
        .collect();
    let total: f64 = processes
        .iter()
        .filter_map(|process| process["cpuSecondsApprox"].as_f64())
        .sum();
    let buckets: Vec<Value> = history
        .backend_buckets
        .into_iter()
        .map(|mut bucket| {
            if let Some(fields) = bucket.as_object_mut() {
                fields.remove("ioReadBytes");
                fields.remove("ioWriteBytes");
            }
            bucket
        })
        .collect();
    let mut reply = json!({
        "readAt": format_ms_iso(now_ms()),
        "windowMs": history.window_ms,
        "bucketMs": history.bucket_ms,
        "sampleIntervalMs": telemetry.monitor.interval_ms(),
        "retainedSampleCount": history.retained_samples,
        "totalCpuSecondsApprox": total,
        "buckets": buckets,
        "topProcesses": processes,
        "error": optional(health.last_error.map(|message| json!({
            "failureTag": "ProcessDiagnosticsQueryFailedError",
            "message": message,
        }))),
    });
    if history.incremental {
        reply["incremental"] = json!(true);
    }
    reply
}

async fn telemetry_history(telemetry: &Telemetry, payload: &Value) -> Value {
    let (history, health, native) = telemetry.history(payload).await;
    let mut reply = json!({
        "readAt": format_ms_iso(now_ms()),
        "windowMs": history.window_ms,
        "bucketMs": history.bucket_ms,
        "sampleIntervalMs": telemetry.monitor.interval_ms(),
        "retainedSampleCount": history.retained_samples,
        "buckets": history.buckets,
        "topProcesses": history.processes,
        "health": telemetry.health(&health, native.as_deref()),
    });
    if history.incremental {
        reply["incremental"] = json!(true);
    }
    reply
}

pub(crate) fn handles(tag: &str) -> bool {
    matches!(
        tag,
        "server.getHostResources"
            | "server.getProcessDiagnostics"
            | "server.getProcessResourceHistory"
            | "server.getResourceTelemetryHistory"
            | "server.retryResourceTelemetry"
            | "server.signalProcess"
            | "server.getTraceDiagnostics"
    )
}

/// Answers a request `handles` accepts; `None` for a payload the contract refuses.
pub(crate) async fn answer(tag: &str, payload: &Value, logs: Option<PathBuf>) -> Option<Value> {
    if tag == "server.getHostResources" {
        let state_dir = logs.as_deref().and_then(std::path::Path::parent);
        return Some(host_resources::read(state_dir).await);
    }
    if tag == "server.getTraceDiagnostics" {
        let logs = logs?;
        return tokio::task::spawn_blocking(move || trace::read(&logs))
            .await
            .ok();
    }
    let telemetry = service();
    let number = |name: &str| payload[name].as_u64();
    Some(match tag {
        "server.getProcessDiagnostics" => process_diagnostics(&telemetry).await,
        "server.retryResourceTelemetry" => {
            let accepted = telemetry.monitor.restart().await;
            json!({"accepted": accepted, "snapshot": telemetry.snapshot()})
        }
        "server.signalProcess" => {
            let pid = number("pid").and_then(|pid| u32::try_from(pid).ok())?;
            let started = payload["startTimeMs"].as_u64()?;
            let name = payload["signal"]
                .as_str()
                .filter(|name| matches!(*name, "SIGINT" | "SIGKILL"))?;
            signal(&telemetry, pid, i64::try_from(started).ok()?, name).await
        }
        _ => {
            number("windowMs").zip(number("bucketMs"))?;
            if tag == "server.getProcessResourceHistory" {
                process_history(&telemetry, payload).await
            } else {
                telemetry_history(&telemetry, payload).await
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_elapsed_time_as_node_does() {
        assert_eq!(elapsed(5_999), "0:05");
        assert_eq!(elapsed(3_723_000), "1:02:03");
    }
}
