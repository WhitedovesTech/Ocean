//! Running `ocean-resource-monitor`, the sampler Node runs too, and speaking its
//! protocol: one JSON message a line each way.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use ocean_providers::live::{
    process::{Lines, Program, ProgramSpec},
    random_uuid,
};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc, oneshot};

use super::model::Snapshot;

const PROTOCOL: u64 = 3;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const SAMPLE_TIMEOUT: Duration = Duration::from_secs(10);
const HISTORY_TIMEOUT: Duration = Duration::from_secs(15);
/// The longest message: a chunk of kept history.
const MAX_LINE: usize = 32 * 1024 * 1024;

/// How the sidecar is, as Node's `NativeTelemetryClientHealth` says it.
#[derive(Debug, Clone)]
pub struct Health {
    pub status: &'static str,
    pub last_sample_at: Option<i64>,
    pub last_error: Option<String>,
    pub version: Option<String>,
    pub pid: Option<u32>,
    pub restarts: u32,
}

impl Default for Health {
    fn default() -> Self {
        Self {
            status: "starting",
            last_sample_at: None,
            last_error: None,
            version: None,
            pid: None,
            restarts: 0,
        }
    }
}

enum Waiting {
    Sample(oneshot::Sender<Snapshot>),
    History(Vec<Snapshot>, oneshot::Sender<Vec<Snapshot>>),
}

#[derive(Default)]
struct Shared {
    health: Mutex<Health>,
    waiting: Mutex<HashMap<String, Waiting>>,
}

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the sidecar said on its own.
#[derive(Debug, Clone)]
pub enum Event {
    Sample(Arc<Snapshot>),
    Health,
}

struct Running {
    input: mpsc::Sender<String>,
    /// Dropped with this value, which ends the sidecar.
    _stop: oneshot::Sender<()>,
}

pub struct Monitor {
    path: Option<PathBuf>,
    shared: Arc<Shared>,
    events: broadcast::Sender<Event>,
    running: tokio::sync::Mutex<Option<Running>>,
    /// The sampling interval and whether snapshots are streamed, kept for a
    /// sidecar started later.
    control: Mutex<(u64, bool)>,
}

/// The sidecar binary: the one named, else one shipped beside this program.
pub fn find(named: &[Option<String>]) -> Option<PathBuf> {
    let file = if cfg!(windows) {
        "ocean-resource-monitor.exe"
    } else {
        "ocean-resource-monitor"
    };
    let beside = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    let arch = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x64"
    };
    let os = if cfg!(windows) { "win32" } else { "linux" };
    let shipped = beside.into_iter().flat_map(|folder| {
        [
            folder
                .join("resource-monitor")
                .join(format!("{os}-{arch}"))
                .join(file),
            folder.join("resource-monitor").join(file),
            folder.join(file),
        ]
    });
    named
        .iter()
        .flatten()
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .chain(shipped)
        .find(|path| path.is_file())
}

impl Monitor {
    pub fn new(path: Option<PathBuf>) -> Self {
        let shared = Arc::new(Shared::default());
        if path.is_none() {
            let arch = if cfg!(target_arch = "aarch64") {
                "arm64"
            } else {
                "x64"
            };
            let os = if cfg!(windows) { "win32" } else { "linux" };
            let mut health = lock(&shared.health);
            health.status = "unavailable";
            health.last_error = Some(format!(
                "Resource monitor binary was not found for {os}/{arch}."
            ));
        }
        Self {
            path,
            shared,
            events: broadcast::channel(16).0,
            running: tokio::sync::Mutex::new(None),
            control: Mutex::new((0, false)),
        }
    }

    pub fn health(&self) -> Health {
        lock(&self.shared.health).clone()
    }

    pub fn interval_ms(&self) -> u64 {
        lock(&self.control).0
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    /// The pipe to a running sidecar, started when there is none.
    async fn input(&self) -> Result<mpsc::Sender<String>, String> {
        let mut running = self.running.lock().await;
        if let Some(found) = running.as_ref().filter(|found| !found.input.is_closed()) {
            return Ok(found.input.clone());
        }
        if running.take().is_some() {
            lock(&self.shared.health).restarts += 1;
        }
        let path = self
            .path
            .as_ref()
            .ok_or("Resource monitor binary was not found.")?;
        let started = self.start(path).await;
        match started {
            Ok(found) => {
                let input = found.input.clone();
                *running = Some(found);
                Ok(input)
            }
            Err(error) => {
                let mut health = lock(&self.shared.health);
                health.status = "unavailable";
                health.last_error = Some(error.clone());
                drop(health);
                let _ = self.events.send(Event::Health);
                Err(error)
            }
        }
    }

    async fn start(&self, path: &Path) -> Result<Running, String> {
        let spawned = |error: ocean_providers::live::ProcessError| error.to_string();
        let (program, lines) = Program::start(
            ProgramSpec {
                max_line: MAX_LINE,
                write_timeout: Duration::from_secs(5),
                program: path.to_string_lossy().into_owned(),
                args: Vec::new(),
                environment: std::env::vars().collect(),
                cwd: None,
            },
            None,
        )
        .map_err(spawned)?;
        {
            let mut health = lock(&self.shared.health);
            health.status = "starting";
            health.version = None;
            health.pid = None;
        }
        let (input, queued) = mpsc::channel::<String>(32);
        let (stop, stopped) = oneshot::channel();
        let (hello, greeted) = oneshot::channel();
        tokio::spawn(converse(
            program,
            lines,
            queued,
            stopped,
            hello,
            Arc::clone(&self.shared),
            self.events.clone(),
        ));
        tokio::time::timeout(HANDSHAKE_TIMEOUT, greeted)
            .await
            .map_err(|_| "The resource monitor did not start in time.".to_string())?
            .map_err(|_| "The resource monitor exited as it started.".to_string())?;
        let (interval, streaming) = *lock(&self.control);
        if streaming {
            let _ = input
                .send(
                    json!({"version": PROTOCOL, "type": "setStreaming", "enabled": true})
                        .to_string(),
                )
                .await;
        }
        let configure = json!({
            "version": PROTOCOL,
            "type": "configure",
            "rootPid": std::process::id(),
            "sampleIntervalMs": interval,
            "externalProcesses": [],
        });
        let _ = input.send(configure.to_string()).await;
        let mut health = lock(&self.shared.health);
        health.status = "healthy";
        drop(health);
        let _ = self.events.send(Event::Health);
        Ok(Running { input, _stop: stop })
    }

    async fn send(&self, message: Value) -> Result<(), String> {
        self.input()
            .await?
            .send(message.to_string())
            .await
            .map_err(|_| "The resource monitor stopped.".to_string())
    }

    /// Sets how often it samples by itself, zero for never.
    pub async fn set_collection(&self, interval_ms: u64, streaming: bool) {
        let before = std::mem::replace(&mut *lock(&self.control), (interval_ms, streaming));
        // One not started yet takes these when it is.
        if self.running.lock().await.is_none() {
            return;
        }
        if before.1 != streaming {
            let _ = self
                .send(json!({"version": PROTOCOL, "type": "setStreaming", "enabled": streaming}))
                .await;
        }
        if before.0 != interval_ms {
            let _ = self
                .send(json!({
                    "version": PROTOCOL,
                    "type": "setSampleInterval",
                    "sampleIntervalMs": interval_ms,
                }))
                .await;
        }
    }

    async fn ask<T>(
        &self,
        request_id: String,
        waiting: Waiting,
        message: Value,
        answered: oneshot::Receiver<T>,
        limit: Duration,
    ) -> Result<T, String> {
        lock(&self.shared.waiting).insert(request_id.clone(), waiting);
        let found = match self.send(message).await {
            Ok(()) => match tokio::time::timeout(limit, answered).await {
                Ok(Ok(found)) => Ok(found),
                _ => Err("The resource monitor did not answer.".to_string()),
            },
            Err(error) => Err(error),
        };
        lock(&self.shared.waiting).remove(&request_id);
        found
    }

    /// A sample taken now.
    pub async fn sample(&self) -> Result<Snapshot, String> {
        let id = random_uuid();
        let (answer, answered) = oneshot::channel();
        let message = json!({"version": PROTOCOL, "type": "sampleNow", "requestId": id});
        self.ask(
            id,
            Waiting::Sample(answer),
            message,
            answered,
            SAMPLE_TIMEOUT,
        )
        .await
    }

    /// The samples it kept of the last `window_ms`.
    pub async fn history(&self, window_ms: i64) -> Result<Vec<Snapshot>, String> {
        let id = random_uuid();
        let (answer, answered) = oneshot::channel();
        let message = json!({
            "version": PROTOCOL,
            "type": "readHistory",
            "requestId": id,
            "windowMs": window_ms,
        });
        let waiting = Waiting::History(Vec::new(), answer);
        self.ask(id, waiting, message, answered, HISTORY_TIMEOUT)
            .await
    }

    /// Starts a sidecar that is down again. One that runs or is starting is
    /// left alone, as Node leaves it.
    pub async fn restart(&self) -> bool {
        let down = !matches!(self.health().status, "healthy" | "starting")
            && self
                .running
                .lock()
                .await
                .as_ref()
                .is_none_or(|running| running.input.is_closed());
        if down {
            let _ = self.input().await;
        }
        down
    }
}

/// Passes messages both ways until the sidecar ends or is told to.
async fn converse(
    program: Program,
    mut lines: Lines,
    mut queued: mpsc::Receiver<String>,
    mut stopped: oneshot::Receiver<()>,
    hello: oneshot::Sender<()>,
    shared: Arc<Shared>,
    events: broadcast::Sender<Event>,
) {
    let mut hello = Some(hello);
    loop {
        tokio::select! {
            _ = &mut stopped => break,
            message = queued.recv() => {
                let Some(message) = message else { break };
                if program.send(message).await.is_err() {
                    break;
                }
            }
            line = lines.next() => {
                let Ok(Some(line)) = line else { break };
                let Ok(mut event) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if event["version"] != PROTOCOL {
                    lock(&shared.health).last_error =
                        Some("The resource monitor speaks another protocol version.".into());
                    break;
                }
                match event["type"].as_str() {
                    Some("hello") => {
                        let mut health = lock(&shared.health);
                        health.version = event["sidecarVersion"].as_str().map(String::from);
                        health.pid = event["sidecarPid"]
                            .as_u64()
                            .and_then(|pid| u32::try_from(pid).ok());
                        health.last_error = None;
                        drop(health);
                        if let Some(hello) = hello.take() {
                            let _ = hello.send(());
                        }
                    }
                    Some("snapshot") => {
                        let Ok(snapshot) = serde_json::from_value::<Snapshot>(event) else {
                            continue;
                        };
                        {
                            let mut health = lock(&shared.health);
                            health.status = "healthy";
                            health.last_error = None;
                            health.last_sample_at = Some(snapshot.sampled_at_unix_ms);
                        }
                        let request = snapshot.request_id.clone();
                        let _ = events.send(Event::Sample(Arc::new(snapshot.clone())));
                        if let Some(id) = request {
                            let mut waiting = lock(&shared.waiting);
                            if let Some(Waiting::Sample(answer)) = waiting.remove(&id) {
                                let _ = answer.send(snapshot);
                            }
                        }
                    }
                    Some("historyChunk") => {
                        let id = event["requestId"].as_str().unwrap_or_default().to_string();
                        let done = event["done"] == true;
                        let chunk: Vec<Snapshot> =
                            serde_json::from_value(event["snapshots"].take()).unwrap_or_default();
                        let mut waiting = lock(&shared.waiting);
                        if let Some(Waiting::History(mut kept, answer)) = waiting.remove(&id) {
                            kept.extend(chunk);
                            if done {
                                let _ = answer.send(kept);
                            } else {
                                waiting.insert(id, Waiting::History(kept, answer));
                            }
                        }
                    }
                    Some("error") => {
                        let mut health = lock(&shared.health);
                        health.status = "degraded";
                        health.last_error = event["message"].as_str().map(String::from);
                        drop(health);
                        let _ = events.send(Event::Health);
                    }
                    _ => {}
                }
            }
        }
    }
    program.stop(Duration::from_secs(2)).await;
    lock(&shared.waiting).clear();
    {
        let mut health = lock(&shared.health);
        if health.status != "unavailable" {
            health.status = "degraded";
        }
    }
    let _ = events.send(Event::Health);
}
