//! The Node device service, run as a helper. Requests are passed on in the
//! protocol the socket uses, so replies and errors are exactly Node's. Nothing
//! starts until a request needs it, and it stops after a quiet time.

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{ChildStdin, ChildStdout},
    sync::{broadcast, mpsc, oneshot},
};

use super::idle;
use crate::{
    node_helper::{self, Fence, Runtime},
    settings::SettingsStore,
};

const IDLE_LIMIT: Duration = Duration::from_secs(600);
const START_DEADLINE: Duration = Duration::from_secs(60);
const EXIT_GRACE: Duration = Duration::from_secs(10);
/// The id of the helper's own subscription to the device state.
const STATE_ID: &str = "state";

pub const NOT_NAMED: &str =
    "Device features need the Node server files, which this server was not told about.";
const NOT_STARTED: &str =
    "The device helper could not start. Check that Node runs on this machine, then try again.";
const STOPPED: &str = "The device helper stopped. Try again.";

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn idle_limit() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(millis) = std::env::var("OCEAN_DEV_DEVICE_IDLE_MS")
        .ok()
        .and_then(|value| value.parse().ok())
    {
        return Duration::from_millis(millis);
    }
    IDLE_LIMIT
}

/// The state clients see, whether or not the helper is running.
#[derive(Default)]
struct Seen {
    state: Option<Value>,
    /// Added to the helper's revision so revisions only rise.
    offset: Option<i64>,
}

fn revision(state: &Value) -> i64 {
    state["revision"].as_i64().unwrap_or(0)
}

fn same_but_revision(a: &Value, b: &Value) -> bool {
    let strip = |value: &Value| {
        let mut value = value.clone();
        if let Some(fields) = value.as_object_mut() {
            fields.remove("revision");
        }
        value
    };
    strip(a) == strip(b)
}

type Pending = Arc<Mutex<HashMap<String, oneshot::Sender<Value>>>>;

struct Running {
    /// `None` closes the helper's input.
    lines: mpsc::UnboundedSender<Option<String>>,
    pending: Pending,
    alive: Arc<AtomicBool>,
    fence: Arc<Fence>,
    exited: tokio::sync::watch::Receiver<bool>,
}

struct Inner {
    settings: SettingsStore,
    base_dir: PathBuf,
    state_dir: PathBuf,
    home: PathBuf,
    running: tokio::sync::Mutex<Option<Running>>,
    seen: Mutex<Seen>,
    states: broadcast::Sender<Value>,
    /// Requests being answered and streams being proxied.
    busy: AtomicUsize,
    used: Mutex<Instant>,
    next_id: AtomicU64,
    /// Set once a device was opened: a booted one then keeps the helper alive.
    opened: AtomicBool,
    /// Fences of helpers that ended normally. A simulator one of them started
    /// keeps running until this server ends.
    retired: Mutex<Vec<Arc<Fence>>>,
}

#[derive(Clone)]
pub struct Devices(Arc<Inner>);

/// Held while something uses the helper.
pub struct Use(Devices);

impl Drop for Use {
    fn drop(&mut self) {
        *lock(&self.0.0.used) = Instant::now();
        self.0.0.busy.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Devices {
    pub fn new(settings: SettingsStore, home: PathBuf) -> Self {
        let state_dir = settings.state_dir().unwrap_or_default();
        // As Node lays it out: tools sit beside the state folder.
        let base_dir = state_dir
            .file_name()
            .filter(|name| *name == "userdata")
            .and_then(|_| state_dir.parent())
            .map_or_else(|| state_dir.clone(), PathBuf::from);
        let devices = Self(Arc::new(Inner {
            settings,
            base_dir,
            state_dir,
            home,
            running: tokio::sync::Mutex::default(),
            seen: Mutex::default(),
            states: broadcast::channel(256).0,
            busy: AtomicUsize::new(0),
            used: Mutex::new(Instant::now()),
            next_id: AtomicU64::new(1),
            opened: AtomicBool::new(false),
            retired: Mutex::default(),
        }));
        devices.watch_settings();
        devices
    }

    pub fn use_now(&self) -> Use {
        self.0.busy.fetch_add(1, Ordering::AcqRel);
        Use(self.clone())
    }

    /// The state for a new subscriber, and every change after it.
    pub fn subscribe(&self) -> (Value, broadcast::Receiver<Value>) {
        let mut seen = lock(&self.0.seen);
        let changes = self.0.states.subscribe();
        let state = seen
            .state
            .get_or_insert_with(|| idle::snapshot(&self.0.settings, &self.0.base_dir, &self.0.home))
            .clone();
        (state, changes)
    }

    /// While no helper runs, a changed setting is still announced.
    fn watch_settings(&self) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let devices = self.clone();
        let mut changes = self.0.settings.subscribe_changes();
        runtime.spawn(async move {
            while !matches!(
                changes.recv().await,
                Err(broadcast::error::RecvError::Closed)
            ) {
                if devices.alive().await {
                    continue;
                }
                let settings = devices.0.settings.snapshot().settings;
                let mut seen = lock(&devices.0.seen);
                let Some(current) = seen.state.as_ref() else {
                    continue;
                };
                let mut next = current.clone();
                idle::apply_settings(&mut next, &settings);
                if !same_but_revision(&next, current) {
                    next["revision"] = json!(revision(current) + 1);
                    seen.state = Some(next.clone());
                    let _ = devices.0.states.send(next);
                }
            }
        });
    }

    /// A state the helper published.
    fn publish(&self, mut state: Value) {
        let mut seen = lock(&self.0.seen);
        let theirs = revision(&state);
        let offset = match seen.offset {
            Some(offset) => offset,
            None => {
                let shown = seen.state.as_ref();
                let mine = shown.map_or(theirs, revision);
                // Its first state usually repeats what was already shown.
                if shown.is_some_and(|shown| same_but_revision(shown, &state)) {
                    seen.offset = Some(mine - theirs);
                    return;
                }
                let offset = shown.map_or(0, |_| mine + 1 - theirs);
                seen.offset = Some(offset);
                offset
            }
        };
        state["revision"] = json!(theirs + offset);
        seen.state = Some(state.clone());
        let _ = self.0.states.send(state);
    }

    pub async fn alive(&self) -> bool {
        self.0
            .running
            .lock()
            .await
            .as_ref()
            .is_some_and(|running| running.alive.load(Ordering::Acquire))
    }

    /// The device sessions `thread_id` holds. Without a helper nothing is held.
    pub async fn sessions_of(&self, thread_id: &str) -> Vec<Value> {
        if !self.alive().await {
            return Vec::new();
        }
        let seen = lock(&self.0.seen);
        seen.state
            .as_ref()
            .and_then(|state| state["sessions"].as_array())
            .into_iter()
            .flatten()
            .filter(|session| session["threadId"] == thread_id)
            .cloned()
            .collect()
    }

    /// The threads that hold a device.
    pub async fn holders(&self) -> Vec<String> {
        if !self.alive().await {
            return Vec::new();
        }
        let seen = lock(&self.0.seen);
        let mut threads: Vec<String> = seen
            .state
            .as_ref()
            .and_then(|state| state["sessions"].as_array())
            .into_iter()
            .flatten()
            .filter_map(|session| session["threadId"].as_str().map(str::to_string))
            .collect();
        threads.sort_unstable();
        threads.dedup();
        threads
    }

    async fn start(&self) -> Result<Running, &'static str> {
        let runtime = Runtime::from_env().ok_or(NOT_NAMED)?;
        let mut command = runtime.command();
        command
            .arg(&runtime.server)
            .arg("__device-worker")
            .arg(&self.0.base_dir)
            .arg(&self.0.state_dir);
        let helper = node_helper::start(command, true).map_err(|_| NOT_STARTED)?;
        // Its log stays in this server's own folder.
        let logs = self.0.state_dir.join("logs");
        if let Some(mut stderr) = helper.stderr
            && std::fs::create_dir_all(&logs).is_ok()
            && let Ok(mut log) = std::fs::File::create(logs.join("device-helper.log"))
        {
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut stderr, &mut log);
            });
        }
        let mut stdin = ChildStdin::from_std(helper.stdin).map_err(|_| NOT_STARTED)?;
        let stdout = ChildStdout::from_std(helper.stdout).map_err(|_| NOT_STARTED)?;
        let fence = Arc::new(helper.fence);
        let (lines, mut outgoing) = mpsc::unbounded_channel::<Option<String>>();
        tokio::spawn(async move {
            while let Some(Some(line)) = outgoing.recv().await {
                if stdin.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
            }
            // Dropping the input tells the helper to finish.
        });
        let alive = Arc::new(AtomicBool::new(true));
        let pending: Pending = Arc::default();
        let (ready, first) = oneshot::channel();
        let (left, exited) = tokio::sync::watch::channel(false);
        // Only the handle used outside Windows has to be mutable to be waited for.
        #[cfg_attr(windows, allow(unused_mut))]
        let mut child = helper.child;
        tokio::task::spawn_blocking(move || {
            let _ = child.wait();
            let _ = left.send(true);
        });
        lock(&self.0.seen).offset = None;
        let running = Running {
            lines: lines.clone(),
            pending: pending.clone(),
            alive: alive.clone(),
            fence: fence.clone(),
            exited,
        };
        tokio::spawn(self.clone().read(stdout, lines, pending, alive, ready));
        running
            .lines
            .send(Some(request(
                STATE_ID,
                "subscribeDeviceState",
                &json!({}),
                &[],
            )))
            .map_err(|_| NOT_STARTED)?;
        if !tokio::time::timeout(START_DEADLINE, first)
            .await
            .is_ok_and(|received| received.is_ok())
        {
            fence.terminate();
            return Err(NOT_STARTED);
        }
        self.watch_idle();
        Ok(running)
    }

    async fn read(
        self,
        stdout: ChildStdout,
        lines: mpsc::UnboundedSender<Option<String>>,
        pending: Pending,
        alive: Arc<AtomicBool>,
        ready: oneshot::Sender<()>,
    ) {
        let mut ready = Some(ready);
        let mut output = BufReader::new(stdout).lines();
        while let Ok(Some(line)) = output.next_line().await {
            let Ok(message) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let id = message["requestId"].as_str().unwrap_or_default();
            match message["_tag"].as_str() {
                Some("Chunk") if id == STATE_ID => {
                    for state in message["values"].as_array().into_iter().flatten() {
                        self.publish(state.clone());
                    }
                    if let Some(ready) = ready.take() {
                        let _ = ready.send(());
                    }
                    let ack = json!({ "_tag": "Ack", "requestId": STATE_ID });
                    let _ = lines.send(Some(format!("{ack}\n")));
                }
                Some("Exit") => {
                    if let Some(waiting) = lock(&pending).remove(id) {
                        let _ = waiting.send(message["exit"].clone());
                    }
                }
                _ => {}
            }
        }
        alive.store(false, Ordering::Release);
        // Whoever is waiting learns that no answer will come.
        lock(&pending).clear();
    }

    /// Passes one request on. `Err` is why no helper could answer it.
    pub async fn call(
        &self,
        tag: &str,
        payload: &Value,
        headers: &[(&str, String)],
    ) -> Result<Value, &'static str> {
        let _use = self.use_now();
        let (answered, answer) = oneshot::channel();
        {
            let mut running = self.0.running.lock().await;
            if !running
                .as_ref()
                .is_some_and(|running| running.alive.load(Ordering::Acquire))
            {
                *running = Some(self.start().await?);
            }
            let running = running.as_ref().ok_or(NOT_STARTED)?;
            let id = self.0.next_id.fetch_add(1, Ordering::Relaxed).to_string();
            lock(&running.pending).insert(id.clone(), answered);
            running
                .lines
                .send(Some(request(&id, tag, payload, headers)))
                .map_err(|_| STOPPED)?;
        }
        let exit = answer.await.map_err(|_| STOPPED)?;
        let opens = tag == "device.open" || payload["name"] == "device_open";
        if opens && exit["_tag"] == "Success" && exit["value"]["error"].is_null() {
            self.0.opened.store(true, Ordering::Release);
        }
        Ok(exit)
    }

    /// A session is open, or a simulator opened from here is still booted.
    fn in_use(&self) -> bool {
        let seen = lock(&self.0.seen);
        let Some(state) = seen.state.as_ref() else {
            return false;
        };
        let any = |field: &str, matches: fn(&Value) -> bool| {
            state[field]
                .as_array()
                .is_some_and(|all| all.iter().any(matches))
        };
        any("sessions", |_| true)
            || (self.0.opened.load(Ordering::Acquire)
                && any("devices", |device| {
                    device["booted"] == true && device["physical"] != true
                }))
    }

    fn watch_idle(&self) {
        let devices = self.clone();
        let limit = idle_limit();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep((limit / 4).min(Duration::from_secs(30))).await;
                let mut running = devices.0.running.lock().await;
                let Some(current) = running.as_ref() else {
                    return;
                };
                if !current.alive.load(Ordering::Acquire) {
                    return;
                }
                let quiet = devices.0.busy.load(Ordering::Acquire) == 0
                    && lock(&devices.0.used).elapsed() >= limit
                    && !devices.in_use();
                if !quiet {
                    continue;
                }
                if let Some(current) = running.take() {
                    devices.stop(current).await;
                }
                return;
            }
        });
    }

    /// Lets the helper finish its own clean-up, and ends it if it does not.
    async fn stop(&self, running: Running) {
        let Running {
            lines,
            mut exited,
            fence,
            ..
        } = running;
        let _ = lines.send(None);
        let finished = tokio::time::timeout(EXIT_GRACE, exited.wait_for(|exited| *exited))
            .await
            .is_ok_and(|result| result.is_ok());
        if !finished {
            fence.terminate();
            return;
        }
        let mut retired = lock(&self.0.retired);
        retired.retain(|fence| fence.busy());
        if fence.busy() {
            retired.push(fence);
        }
    }
}

fn request(id: &str, tag: &str, payload: &Value, headers: &[(&str, String)]) -> String {
    let message = json!({
        "_tag": "Request",
        "id": id,
        "tag": tag,
        "payload": payload,
        "headers": headers,
    });
    format!("{message}\n")
}
