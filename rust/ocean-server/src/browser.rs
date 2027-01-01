//! The preview browser and the agent tools that drive it. Node's browser code
//! answers, run as a helper once a browser feature is first used and stopped
//! again when no tab is left; until then `preview.rs` answers for a server with
//! no tabs. Whoever calls in here has checked permissions; the helper is told
//! only what a call needs.

mod stream;

pub use stream::routes;

use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{BufRead, BufReader, Write},
    path::PathBuf,
    sync::{
        Arc, LazyLock, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt},
    process::{ChildStdin, ChildStdout},
    sync::{mpsc, oneshot, watch},
};

use crate::{
    node_helper::{self, Fence, Runtime},
    preview,
    storage::{Store, ThreadLocation},
    time,
};

/// A line starting with this carries the desktop app's browser channel.
const DESKTOP_LINE: char = 'D';
/// The id of the helper's own subscription to tab events.
const EVENTS_ID: &str = "events";
const START_DEADLINE: Duration = Duration::from_secs(60);
/// How long a helper with no tab and no request stays.
const IDLE_LIMIT: Duration = Duration::from_secs(600);
const EXIT_GRACE: Duration = Duration::from_secs(10);
const TURN_PAUSE: Duration = Duration::from_millis(250);

pub const NOT_STARTED: &str =
    "The browser helper could not start. Check that Node runs on this machine, then try again.";
const STOPPED: &str = "The browser helper stopped. Try again.";

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the helper is started with.
#[derive(Debug, Clone)]
pub struct Setup {
    pub base_dir: PathBuf,
    pub state_dir: PathBuf,
    pub environment_id: String,
    /// The desktop app started this server.
    pub desktop: bool,
}

type Pending = Arc<Mutex<HashMap<String, oneshot::Sender<Value>>>>;
/// `None` closes the helper's input.
type Lines = mpsc::UnboundedSender<Option<String>>;

struct Running {
    lines: Lines,
    pending: Pending,
    alive: Arc<AtomicBool>,
    /// Ends the helper and every browser it started when dropped.
    fence: Fence,
}

/// The tabs the helper has open, as its events tell, so a helper that dies
/// does not leave them on screen.
#[derive(Default)]
struct Tabs {
    open: HashSet<(String, String)>,
    revision: i64,
    epoch: Value,
}

#[derive(Default)]
struct Browser {
    setup: Mutex<Option<Setup>>,
    running: tokio::sync::Mutex<Option<Running>>,
    alive: Mutex<Option<Arc<AtomicBool>>>,
    /// The desktop app's browser pipes: what it says, and where commands go.
    desktop_in: Mutex<Option<File>>,
    desktop_out: Arc<Mutex<Option<File>>>,
    /// The browser profiles each connected client reported.
    profiles: Mutex<HashMap<String, Value>>,
    /// The threads with an agent turn under way.
    turns: Mutex<HashSet<String>>,
    tabs: Mutex<Tabs>,
    used: Mutex<Option<Instant>>,
    next_id: AtomicU64,
}

static BROWSER: LazyLock<Browser> = LazyLock::new(Browser::default);

impl Setup {
    /// As Node lays it out: tools and screenshots sit beside the state folder.
    pub fn new(state_dir: PathBuf, environment_id: String, desktop: bool) -> Self {
        let base_dir = state_dir
            .file_name()
            .filter(|name| *name == "userdata")
            .and_then(|_| state_dir.parent())
            .map_or_else(|| state_dir.clone(), PathBuf::from);
        Self {
            base_dir,
            state_dir,
            environment_id,
            desktop,
        }
    }
}

/// Keeps the desktop app's browser pipes until the server knows its folders.
pub fn desktop_pipes(input: Option<File>, output: Option<File>) {
    *lock(&BROWSER.desktop_in) = input;
    *lock(&BROWSER.desktop_out) = output;
}

/// Names the folders and, with a desktop app, starts listening to its browser.
pub fn configure(setup: Setup) {
    *lock(&BROWSER.setup) = Some(setup);
    let Some(input) = lock(&BROWSER.desktop_in).take() else {
        return;
    };
    let (read, mut lines) = mpsc::unbounded_channel::<String>();
    std::thread::spawn(move || {
        for line in BufReader::new(input).lines() {
            let Ok(line) = line else { break };
            if read.send(line).is_err() {
                break;
            }
        }
    });
    tokio::spawn(async move {
        while let Some(line) = lines.recv().await {
            // The app's tabs exist only for tabs the helper opened, so what it
            // says with no helper running concerns none and starts none.
            if !running() {
                continue;
            }
            let running = BROWSER.running.lock().await;
            if let Some(running) = running.as_ref() {
                let _ = running.lines.send(Some(format!("{DESKTOP_LINE}{line}\n")));
            }
        }
    });
}

/// The desktop app keeps a tab focused while its thread's agent is in a turn.
/// Read from the database as it changes, for the threads with tabs.
pub fn follow_turns(database: PathBuf, mut changes: watch::Receiver<u64>) {
    if lock(&BROWSER.desktop_out).is_none() {
        return;
    }
    tokio::spawn(async move {
        while changes.changed().await.is_ok() {
            // A streaming reply changes the database many times a second.
            tokio::time::sleep(TURN_PAUSE).await;
            changes.borrow_and_update();
            if !running() {
                continue;
            }
            let mut threads: HashSet<String> = lock(&BROWSER.turns).clone();
            threads.extend(
                lock(&BROWSER.tabs)
                    .open
                    .iter()
                    .map(|(thread_id, _)| thread_id.clone()),
            );
            if threads.is_empty() {
                continue;
            }
            let asked: Vec<String> = threads.iter().cloned().collect();
            let database = database.clone();
            let Ok(Ok(shells)) = tokio::task::spawn_blocking(move || {
                Store::open(&database)?.read_thread_shells_in_location(
                    Some(&asked),
                    false,
                    ThreadLocation::Any,
                )
            })
            .await
            else {
                continue;
            };
            for thread_id in threads {
                let active = shells
                    .iter()
                    .any(|shell| shell["id"] == *thread_id && shell["activeRunId"].is_string());
                turn(&thread_id, active).await;
            }
        }
    });
}

/// The desktop renderer can choose to open links with the system browser.
pub(crate) fn thread_link_target() -> &'static str {
    let setup = lock(&BROWSER.setup).clone();
    let Some(setup) = setup.filter(|setup| setup.desktop) else {
        return "app";
    };
    let value =
        crate::settings::read_lenient_json_file(&setup.state_dir.join("client-settings.json"))
            .ok()
            .flatten()
            .unwrap_or_default();
    let settings = value.get("settings").unwrap_or(&value);
    if settings["browserLinkTarget"] == "system" {
        "system"
    } else {
        "app"
    }
}

/// Whether this server can run the browser at all.
pub fn available() -> bool {
    lock(&BROWSER.setup).is_some() && Runtime::from_env().is_some()
}

pub fn running() -> bool {
    lock(&BROWSER.alive)
        .as_ref()
        .is_some_and(|alive| alive.load(Ordering::Acquire))
}

/// Whether the helper, not `preview.rs`, answers this socket method now.
pub fn takes(tag: &str) -> bool {
    let method = matches!(
        tag,
        "preview.open"
            | "preview.resize"
            | "preview.adjust"
            | "preview.close"
            | "preview.list"
            | "preview.reportStatus"
            | "preview.clearProfile"
    );
    method && (running() || (matches!(tag, "preview.open" | "preview.clearProfile") && available()))
}

/// How a request ended, in the socket's own terms.
pub enum Reply {
    Success(Value),
    Failure(Value),
    Defect(Value),
}

fn reply(exit: &Value) -> Reply {
    if exit["_tag"] == "Success" {
        return Reply::Success(exit["value"].clone());
    }
    let cause = &exit["cause"][0];
    match cause["_tag"].as_str() {
        Some("Fail") => Reply::Failure(cause["error"].clone()),
        _ => Reply::Defect(cause["defect"].clone()),
    }
}

/// Answers one `preview.*` request as Node does.
pub async fn answer(tag: &str, payload: &Value) -> Reply {
    match call(tag, payload).await {
        Ok(exit) => reply(&exit),
        Err(reason) => Reply::Defect(json!(reason)),
    }
}

/// An MCP tool's answer: the result object Node writes, or the JSON-RPC error.
pub enum ToolReply {
    Result(String),
    Error(i64, String),
}

/// Runs one of the browser tools for `caller`, as `browserWorker.ts` reads it.
/// `arguments` is the JSON text the agent wrote.
pub async fn tool(name: &str, arguments: &str, caller: Value) -> Result<ToolReply, &'static str> {
    let payload = json!({ "name": name, "arguments": arguments, "caller": caller });
    let exit = call("worker.tool", &payload).await?;
    let value = &exit["value"];
    if let Some(result) = value["result"].as_str() {
        return Ok(ToolReply::Result(result.to_string()));
    }
    if let Some(message) = value["error"]["message"].as_str() {
        let code = value["error"]["code"].as_i64().unwrap_or(-32603);
        return Ok(ToolReply::Error(code, message.to_string()));
    }
    Err(STOPPED)
}

/// The profiles a connection reports, or `None` once it has gone.
pub async fn profiles(connection: String, report: Option<Value>) {
    match &report {
        Some(report) => lock(&BROWSER.profiles).insert(connection.clone(), report.clone()),
        None => lock(&BROWSER.profiles).remove(&connection),
    };
    if running() {
        let payload = json!({ "connection": connection, "report": report });
        let _ = call("worker.profiles", &payload).await;
    }
}

/// An agent turn started or ended.
async fn turn(thread_id: &str, active: bool) {
    let changed = if active {
        lock(&BROWSER.turns).insert(thread_id.to_string())
    } else {
        lock(&BROWSER.turns).remove(thread_id)
    };
    if changed && running() {
        let payload = json!({ "threadId": thread_id, "active": active });
        let _ = call("worker.turn", &payload).await;
    }
}

/// A deleted or settled thread keeps no tabs.
pub async fn close_thread(thread_id: &str) -> Result<(), String> {
    if !running() {
        return Ok(());
    }
    match answer("preview.close", &json!({ "threadId": thread_id })).await {
        Reply::Success(_) => Ok(()),
        Reply::Failure(error) | Reply::Defect(error) => {
            Err(format!("Could not close the browser tabs: {error}"))
        }
    }
}

fn request(id: &str, tag: &str, payload: &Value) -> String {
    let message = json!({
        "_tag": "Request",
        "id": id,
        "tag": tag,
        "payload": payload,
        "headers": [],
    });
    format!("{message}\n")
}

/// Sends one request on a running helper.
fn send(running: &Running, tag: &str, payload: &Value) -> Result<Asked, &'static str> {
    let id = BROWSER.next_id.fetch_add(1, Ordering::Relaxed).to_string();
    let (answered, answer) = oneshot::channel();
    lock(&running.pending).insert(id.clone(), answered);
    *lock(&BROWSER.used) = Some(Instant::now());
    running
        .lines
        .send(Some(request(&id, tag, payload)))
        .map_err(|_| STOPPED)?;
    Ok(Asked {
        id,
        lines: running.lines.clone(),
        pending: running.pending.clone(),
        answer,
    })
}

/// A request in the helper. Giving up on it interrupts it there.
struct Asked {
    id: String,
    lines: Lines,
    pending: Pending,
    answer: oneshot::Receiver<Value>,
}

impl Asked {
    async fn exit(mut self) -> Result<Value, &'static str> {
        (&mut self.answer).await.map_err(|_| STOPPED)
    }
}

impl Drop for Asked {
    fn drop(&mut self) {
        if lock(&self.pending).remove(&self.id).is_some() {
            let interrupt = json!({ "_tag": "Interrupt", "requestId": self.id });
            let _ = self.lines.send(Some(format!("{interrupt}\n")));
        }
    }
}

async fn call(tag: &str, payload: &Value) -> Result<Value, &'static str> {
    let asked = {
        let mut running = BROWSER.running.lock().await;
        send(ensure(&mut running).await?, tag, payload)?
    };
    asked.exit().await
}

async fn ensure(running: &mut Option<Running>) -> Result<&Running, &'static str> {
    if !running
        .as_ref()
        .is_some_and(|running| running.alive.load(Ordering::Acquire))
    {
        *running = Some(start().await?);
    }
    running.as_ref().ok_or(NOT_STARTED)
}

async fn start() -> Result<Running, &'static str> {
    let setup = lock(&BROWSER.setup).clone().ok_or(NOT_STARTED)?;
    let runtime = Runtime::from_env().ok_or(NOT_STARTED)?;
    let mut command = runtime.command();
    command
        .arg(&runtime.server)
        .arg("__browser-worker")
        .arg(&setup.base_dir)
        .arg(&setup.state_dir)
        .arg(&setup.environment_id)
        .arg(if setup.desktop { "desktop" } else { "web" })
        .arg(if lock(&BROWSER.desktop_out).is_some() {
            "desktop-browser"
        } else {
            "no-desktop-browser"
        });
    let helper = node_helper::start(command, true).map_err(|_| NOT_STARTED)?;
    // Its log stays in this server's own folder.
    let logs = setup.state_dir.join("logs");
    if let Some(mut stderr) = helper.stderr
        && std::fs::create_dir_all(&logs).is_ok()
        && let Ok(mut log) = File::create(logs.join("browser-helper.log"))
    {
        std::thread::spawn(move || {
            let _ = std::io::copy(&mut stderr, &mut log);
        });
    }
    let mut stdin = ChildStdin::from_std(helper.stdin).map_err(|_| NOT_STARTED)?;
    let stdout = ChildStdout::from_std(helper.stdout).map_err(|_| NOT_STARTED)?;
    let (lines, mut outgoing) = mpsc::unbounded_channel::<Option<String>>();
    tokio::spawn(async move {
        while let Some(Some(line)) = outgoing.recv().await {
            if stdin.write_all(line.as_bytes()).await.is_err() {
                break;
            }
        }
    });
    let pending = Pending::default();
    let alive = Arc::new(AtomicBool::new(true));
    // Waiting needs `mut` for the child of other systems only.
    #[cfg_attr(windows, allow(unused_mut))]
    let mut child = helper.child;
    tokio::task::spawn_blocking(move || {
        let _ = child.wait();
    });
    tokio::spawn(read(stdout, lines.clone(), pending.clone(), alive.clone()));
    let running = Running {
        lines,
        pending,
        alive: alive.clone(),
        fence: helper.fence,
    };
    *lock(&BROWSER.tabs) = Tabs::default();
    running
        .lines
        .send(Some(request(
            EVENTS_ID,
            "subscribePreviewEvents",
            &json!({}),
        )))
        .map_err(|_| NOT_STARTED)?;
    // Answered after the subscription was taken, so no event is missed.
    let ready = send(&running, "preview.list", &json!({ "threadId": EVENTS_ID }))?;
    if !matches!(
        tokio::time::timeout(START_DEADLINE, ready.exit()).await,
        Ok(Ok(_))
    ) {
        return Err(NOT_STARTED);
    }
    *lock(&BROWSER.alive) = Some(alive);
    let profiles: Vec<(String, Value)> = lock(&BROWSER.profiles)
        .iter()
        .map(|(connection, report)| (connection.clone(), report.clone()))
        .collect();
    for (connection, report) in profiles {
        let payload = json!({ "connection": connection, "report": report });
        send(&running, "worker.profiles", &payload)?.exit().await?;
    }
    let turns: Vec<String> = lock(&BROWSER.turns).iter().cloned().collect();
    for thread_id in turns {
        let payload = json!({ "threadId": thread_id, "active": true });
        send(&running, "worker.turn", &payload)?.exit().await?;
    }
    watch_idle(alive_of(&running));
    Ok(running)
}

fn alive_of(running: &Running) -> Arc<AtomicBool> {
    running.alive.clone()
}

/// Stops this helper once it has had no tab and no request for a while.
fn watch_idle(alive: Arc<AtomicBool>) {
    let limit = idle_limit();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep((limit / 4).min(Duration::from_secs(30))).await;
            let mut running = BROWSER.running.lock().await;
            let Some(current) = running.as_ref() else {
                return;
            };
            if !Arc::ptr_eq(&current.alive, &alive) || !alive.load(Ordering::Acquire) {
                return;
            }
            let quiet = lock(&current.pending).is_empty()
                && lock(&BROWSER.tabs).open.is_empty()
                && lock(&BROWSER.used).is_none_or(|used| used.elapsed() >= limit);
            if !quiet {
                continue;
            }
            if let Some(current) = running.take() {
                alive.store(false, Ordering::Release);
                let _ = current.lines.send(None);
                // It closes its browsers itself; the fence ends what does not.
                tokio::spawn(async move {
                    tokio::time::sleep(EXIT_GRACE).await;
                    drop(current.fence);
                });
            }
            return;
        }
    });
}

fn idle_limit() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(millis) = std::env::var("OCEAN_DEV_BROWSER_IDLE_MS")
        .ok()
        .and_then(|value| value.parse().ok())
    {
        return Duration::from_millis(millis);
    }
    IDLE_LIMIT
}

fn note(event: &Value) {
    let text = |key: &str| event[key].as_str().unwrap_or_default().to_string();
    let mut tabs = lock(&BROWSER.tabs);
    tabs.revision = event["revision"].as_i64().unwrap_or(tabs.revision);
    tabs.epoch = event["serverEpoch"].clone();
    match event["type"].as_str() {
        Some("closed") => tabs.open.remove(&(text("threadId"), text("tabId"))),
        Some("opened") => tabs.open.insert((text("threadId"), text("tabId"))),
        _ => false,
    };
}

/// The helper is gone, so its tabs are.
fn close_lost_tabs() {
    let mut tabs = lock(&BROWSER.tabs);
    let open: Vec<(String, String)> = tabs.open.drain().collect();
    for (thread_id, tab_id) in open {
        tabs.revision += 1;
        preview::relay(json!({
            "type": "closed",
            "threadId": thread_id,
            "tabId": tab_id,
            "createdAt": time::now_iso_utc(),
            "revision": tabs.revision,
            "serverEpoch": tabs.epoch,
        }));
    }
}

async fn read(stdout: ChildStdout, lines: Lines, pending: Pending, alive: Arc<AtomicBool>) {
    let mut output = tokio::io::BufReader::new(stdout).lines();
    while let Ok(Some(line)) = output.next_line().await {
        if let Some(command) = line.strip_prefix(DESKTOP_LINE) {
            write_desktop(command.to_string()).await;
            continue;
        }
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let id = message["requestId"].as_str().unwrap_or_default();
        match message["_tag"].as_str() {
            Some("Chunk") if id == EVENTS_ID => {
                for event in message["values"].as_array().into_iter().flatten() {
                    note(event);
                    preview::relay(event.clone());
                }
                let ack = json!({ "_tag": "Ack", "requestId": EVENTS_ID });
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
    // Stopped on purpose it was already marked, and had no tab.
    if alive.swap(false, Ordering::AcqRel) {
        close_lost_tabs();
    }
    // Whoever is waiting learns that no answer will come.
    lock(&pending).clear();
}

/// The app reads its pipe at its own pace; a frame waits its turn.
async fn write_desktop(command: String) {
    let output = BROWSER.desktop_out.clone();
    let _ = tokio::task::spawn_blocking(move || {
        if let Some(file) = lock(&output).as_mut() {
            let _ = file.write_all(format!("{command}\n").as_bytes());
        }
    })
    .await;
}
