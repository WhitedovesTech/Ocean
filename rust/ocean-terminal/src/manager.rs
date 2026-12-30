//! Terminal sessions with Node's rules (`apps/server/src/terminal/Manager.ts`).
//!
//! One lock guards all session state, and events are queued to subscribers
//! under it, so a snapshot and the events after it never overlap or leave a
//! gap. Threads exist only while a shell runs: an output reader and an exit
//! waiter per shell, and one activity poller.

use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    io::{Read, Write},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Condvar, Mutex, MutexGuard, Weak,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use thiserror::Error;
use tokio::sync::Notify;

use crate::{
    history::BoundedTerminalHistory,
    persist::Persistence,
    protocol::{
        DEFAULT_HISTORY_BYTE_LIMIT, DEFAULT_HISTORY_LINE_LIMIT, DEFAULT_MAX_TERMINAL_BUFFER_BYTES,
        DEFAULT_OPEN_COLS, DEFAULT_OPEN_ROWS, MAX_PENDING_BYTES, MAX_QUEUED_OUTPUT,
        MAX_TERMINAL_LABEL_LENGTH, TerminalAttachStreamEvent as Event, TerminalMetadataStreamEvent,
        TerminalSessionSnapshot, TerminalSessionStatus, TerminalSummary,
        WindowsInitialClearRewriter, coalesce_batch, retain_terminal_snapshot_history,
    },
    sanitize::{
        neutralize_inherited_history, sanitize_chunk, snapshot_history_with_pending,
        unfinished_sequence_replay,
    },
};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const MAX_RETAINED_INACTIVE_SESSIONS: usize = 128;
const MAX_OUTPUT_DELTA_ENTRIES: usize = 4_096;
const MAX_OMITTED_QUERIES_LENGTH: usize = 4_096;
const MAX_PENDING_METADATA_CHANGES: usize = 256;
const OUTPUT_WINDOW: Duration = Duration::from_millis(10);
const ACTIVITY_POLL: Duration = Duration::from_secs(1);
const PASTE_IDLE: Duration = Duration::from_secs(15);
/// This pseudo console asks where the cursor is before it shows anything, and
/// waits. No client is attached yet to answer, so the server does.
const STARTUP_CURSOR_QUERY: &str = "\u{1b}[6n";
const STARTUP_CURSOR_REPLY: &str = "\u{1b}[1;1R";
const PASTE_START: &str = "\u{1b}[200~";
const PASTE_END: &str = "\u{1b}[201~";

/// Inherited environment variables stripped from spawned terminal shells,
/// matching `TERMINAL_ENV_BLOCKLIST` in `apps/server/src/terminal/Manager.ts`.
pub const TERMINAL_ENV_BLOCKLIST: &[&str] = &[
    "PORT",
    "ELECTRON_RENDERER_PORT",
    "ELECTRON_RUN_AS_NODE",
    "TMUX",
    "TMUX_PANE",
    "STY",
    "WINDOW",
    "ZELLIJ",
    "ZELLIJ_SESSION_NAME",
    "ZELLIJ_PANE_ID",
];

#[derive(Debug, Clone, Error)]
pub enum TerminalError {
    #[error("Terminal cwd does not exist: {cwd}")]
    CwdNotFound { cwd: String },
    #[error("Terminal cwd is not a directory: {cwd}")]
    CwdNotDirectory { cwd: String },
    #[error("Failed to read terminal history for thread: {thread_id}, terminal: {terminal_id}")]
    History {
        thread_id: String,
        terminal_id: String,
    },
    #[error("Unknown terminal thread: {thread_id}, terminal: {terminal_id}")]
    SessionLookup {
        thread_id: String,
        terminal_id: String,
    },
    #[error("Terminal is not running for thread: {thread_id}, terminal: {terminal_id}")]
    NotRunning {
        thread_id: String,
        terminal_id: String,
    },
    #[error("Failed to write to terminal for thread: {thread_id}, terminal: {terminal_id}")]
    Write {
        thread_id: String,
        terminal_id: String,
        pid: u32,
        cause: String,
    },
    #[error("Failed to resize terminal for thread: {thread_id}, terminal: {terminal_id}")]
    Resize {
        thread_id: String,
        terminal_id: String,
        pid: u32,
        cols: u16,
        rows: u16,
        cause: String,
    },
    #[error("The terminal process changed")]
    ProcessChanged,
    #[error("Terminal state is unavailable")]
    Unavailable,
}

#[derive(Debug, Clone, Default)]
pub struct LaunchInput {
    pub thread_id: String,
    pub terminal_id: String,
    pub cwd: String,
    /// `None` keeps the session's value.
    pub worktree_path: Option<Option<String>>,
    pub cols: Option<u16>,
    pub rows: Option<u16>,
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default)]
pub struct ObserveInput {
    pub thread_id: String,
    pub terminal_id: String,
    pub supports_sequence_state: bool,
    pub max_history_bytes: Option<usize>,
    pub after_sequence: Option<u64>,
    pub session_generation: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct AttachInput {
    pub observe: ObserveInput,
    pub cwd: Option<String>,
    pub worktree_path: Option<Option<String>>,
    pub cols: Option<u16>,
    pub rows: Option<u16>,
    pub env: BTreeMap<String, String>,
    pub restart_if_not_running: bool,
    pub resume: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WritePhase {
    Start,
    Continue,
    End,
    Abort,
}

#[derive(Debug, Clone, Default)]
pub struct WriteInput {
    pub thread_id: String,
    pub terminal_id: String,
    pub data: String,
    /// The phase of a split write, and whether it is a bracketed paste.
    pub phase: Option<(WritePhase, bool)>,
    /// One byte per UTF-16 code unit instead of UTF-8 text.
    pub binary: bool,
    /// A renderer's answer to a terminal query.
    pub reply: bool,
    pub expected_pid: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct Config {
    /// Where history is kept between runs; `None` keeps it in memory only.
    pub history_dir: Option<PathBuf>,
    pub history_line_limit: usize,
    pub history_byte_limit: usize,
    /// Reported to shells as `TERM_PROGRAM_VERSION`.
    pub version: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            history_dir: None,
            history_line_limit: DEFAULT_HISTORY_LINE_LIMIT,
            history_byte_limit: DEFAULT_HISTORY_BYTE_LIMIT,
            version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }
}

type Key = (String, String);

struct Delta {
    sequence: u64,
    data: String,
    pending_after: bool,
}

struct Process {
    spawn: u64,
    shell: String,
    pid: u32,
    /// Taken to close the pseudo console once the shell has exited.
    master: Option<Box<dyn MasterPty + Send>>,
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    killer: Box<dyn portable_pty::ChildKiller + Send + Sync>,
}

struct Paste {
    owner: String,
    bracketed: bool,
    last_write: Instant,
    trailing: String,
}

struct Session {
    thread_id: String,
    terminal_id: String,
    cwd: String,
    worktree_path: Option<String>,
    env: BTreeMap<String, String>,
    status: TerminalSessionStatus,
    process: Option<Process>,
    history: BoundedTerminalHistory,
    generation: String,
    deltas: VecDeque<Delta>,
    delta_bytes: usize,
    delta_base: u64,
    delta_evicted_through: u64,
    delta_base_pending: bool,
    pending: String,
    omitted: VecDeque<(u64, String)>,
    exit_code: Option<i32>,
    exit_signal: Option<i32>,
    updated_at: String,
    sequence: u64,
    cols: u16,
    rows: u16,
    has_subprocess: bool,
    child_label: Option<String>,
    startup_error: Option<String>,
    paste: Option<Paste>,
}

impl Session {
    fn label(&self) -> String {
        match &self.child_label {
            Some(label) if self.has_subprocess && !label.trim().is_empty() => {
                truncate_label(label.trim())
            }
            _ => truncate_label(&terminal_label(&self.terminal_id)),
        }
    }

    fn summary(&self) -> TerminalSummary {
        TerminalSummary {
            thread_id: self.thread_id.clone(),
            terminal_id: self.terminal_id.clone(),
            cwd: self.cwd.clone(),
            worktree_path: self.worktree_path.clone(),
            status: self.status,
            pid: self.pid(),
            exit_code: self.exit_code,
            exit_signal: self.exit_signal,
            has_running_subprocess: self.has_subprocess,
            label: self.label(),
            updated_at: self.updated_at.clone(),
        }
    }

    fn pid(&self) -> Option<u32> {
        self.process.as_ref().map(|process| process.pid)
    }

    fn advance(&mut self) -> u64 {
        self.sequence += 1;
        self.updated_at = now_iso_utc();
        self.sequence
    }

    fn base_snapshot(&self, history: String, incremental: Option<bool>) -> TerminalSessionSnapshot {
        TerminalSessionSnapshot {
            thread_id: self.thread_id.clone(),
            terminal_id: self.terminal_id.clone(),
            cwd: self.cwd.clone(),
            worktree_path: self.worktree_path.clone(),
            status: self.status,
            pid: self.pid(),
            supports_conditional_writes: Some(true),
            history,
            history_sequence_state: None,
            exit_code: self.exit_code,
            exit_signal: self.exit_signal,
            label: self.label(),
            updated_at: self.updated_at.clone(),
            sequence: Some(self.sequence),
            session_generation: Some(self.generation.clone()),
            incremental,
            cols: Some(self.cols),
            rows: Some(self.rows),
            error: self.startup_error.clone(),
        }
    }

    fn snapshot(&self, supports_sequence_state: bool) -> TerminalSessionSnapshot {
        let (history, state) = snapshot_history_with_pending(
            self.history.text(),
            &self.pending,
            supports_sequence_state,
        );
        TerminalSessionSnapshot {
            history_sequence_state: state,
            ..self.base_snapshot(history, None)
        }
    }

    /// Only what came after the viewer's cursor, when that is still exact.
    fn incremental_history(&self, input: &ObserveInput) -> Option<String> {
        let after = input.after_sequence?;
        if input.session_generation.as_deref()? != self.generation
            || after < self.delta_base
            || after < self.delta_evicted_through
            || after > self.sequence
            || !self.pending.is_empty()
        {
            return None;
        }
        if after == self.sequence {
            return Some(String::new());
        }
        let mut pending_at_boundary = self.delta_base_pending;
        let mut pending_at_tail = pending_at_boundary;
        let mut total = 0;
        let max = input.max_history_bytes.unwrap_or(usize::MAX);
        let mut found = String::new();
        for entry in &self.deltas {
            if entry.sequence <= after {
                pending_at_boundary = entry.pending_after;
                pending_at_tail = entry.pending_after;
                continue;
            }
            if pending_at_boundary {
                return None;
            }
            total += entry.data.len();
            if total > max {
                return None;
            }
            pending_at_tail = entry.pending_after;
            found.push_str(&entry.data);
        }
        (!pending_at_tail).then_some(found)
    }

    fn snapshot_for_attach(&self, input: &ObserveInput) -> TerminalSessionSnapshot {
        match self.incremental_history(input) {
            Some(delta) => self.base_snapshot(delta, Some(true)),
            None => self.snapshot(input.supports_sequence_state),
        }
    }

    fn record_delta(&mut self, sequence: u64, data: String, limit: usize) {
        let pending_after = !self.pending.is_empty();
        if data.len() > limit {
            self.deltas.clear();
            self.delta_bytes = 0;
            self.delta_evicted_through = sequence;
            self.delta_base_pending = pending_after;
            return;
        }
        self.delta_bytes += data.len();
        self.deltas.push_back(Delta {
            sequence,
            data,
            pending_after,
        });
        while self.delta_bytes > limit || self.deltas.len() > MAX_OUTPUT_DELTA_ENTRIES {
            let Some(evicted) = self.deltas.pop_front() else {
                break;
            };
            self.delta_bytes -= evicted.data.len();
            self.delta_evicted_through = evicted.sequence;
            self.delta_base_pending = evicted.pending_after;
        }
    }

    fn record_omitted(&mut self, sequence: u64, queries: String) {
        self.omitted.push_back((sequence, queries));
        let mut length: usize = self.omitted.iter().map(|(_, data)| data.len()).sum();
        while length > MAX_OMITTED_QUERIES_LENGTH {
            let Some((_, data)) = self.omitted.pop_front() else {
                break;
            };
            length -= data.len();
        }
    }

    fn event(&self, sequence: u64) -> (String, String, Option<u64>) {
        (
            self.thread_id.clone(),
            self.terminal_id.clone(),
            Some(sequence),
        )
    }
}

/// Where a viewer's output left off. `generation` is `None` after a clear.
#[derive(Clone, PartialEq)]
struct Delivered {
    sequence: u64,
    generation: Option<String>,
}

#[derive(Default)]
struct Viewer {
    streams: usize,
    grid: Option<(u16, u16)>,
    answers_queries: bool,
    behind: usize,
    delivered: Option<Delivered>,
}

struct Listener {
    key: Key,
    viewer: Option<String>,
    observe: ObserveInput,
    queue: VecDeque<(Event, usize)>,
    queued: usize,
    /// Queued events other than output; any of them is delivered at once.
    lifecycle: usize,
    overflowed: bool,
    notify: Arc<Notify>,
    delivered: Option<Delivered>,
    /// Queries resent after a snapshot count once the next event leaves.
    resending: Option<Delivered>,
}

impl Listener {
    fn push(&mut self, event: Event) {
        let size = event.queued_size();
        self.queued += size;
        if !event.is_output() {
            self.lifecycle += 1;
        }
        self.queue.push_back((event, size));
        self.notify.notify_one();
    }

    fn take(&mut self) -> Option<Event> {
        let (event, size) = self.queue.pop_front()?;
        self.queued -= size;
        if !event.is_output() {
            self.lifecycle -= 1;
        }
        Some(event)
    }

    fn clear(&mut self) {
        self.queue.clear();
        self.queued = 0;
        self.lifecycle = 0;
    }
}

struct MetadataListener {
    changes: VecDeque<(bool, Key)>,
    needs_snapshot: bool,
    notify: Arc<Notify>,
}

#[derive(Default)]
struct State {
    sessions: HashMap<Key, Session>,
    closed: HashSet<Key>,
    viewers: HashMap<Key, HashMap<String, Viewer>>,
    listeners: HashMap<u64, Listener>,
    metadata: HashMap<u64, MetadataListener>,
    polling: bool,
    /// Set once by `shutdown`: no shell may start after its last look.
    stopping: bool,
}

impl State {
    fn session(&self, key: &Key) -> Result<&Session, TerminalError> {
        self.sessions
            .get(key)
            .ok_or_else(|| TerminalError::SessionLookup {
                thread_id: key.0.clone(),
                terminal_id: key.1.clone(),
            })
    }

    fn publish(&mut self, key: &Key, event: Event) {
        let mut overflowed = Vec::new();
        for listener in self.listeners.values_mut() {
            if listener.overflowed || listener.key != *key {
                continue;
            }
            listener.push(event.clone());
            // One snapshot must fit even when history fills the budget.
            let first = listener.queue.front().map_or(0, |(_, size)| *size);
            if listener.queued - first > MAX_QUEUED_OUTPUT {
                listener.clear();
                listener.overflowed = true;
                listener.notify.notify_one();
                overflowed.extend(listener.viewer.clone());
            }
        }
        for viewer in overflowed {
            if let Some(viewer) = self.viewer_mut(key, &viewer) {
                viewer.behind += 1;
            }
        }
    }

    fn metadata_changed(&mut self, key: &Key, removed: bool) {
        for listener in self.metadata.values_mut() {
            if listener.changes.len() >= MAX_PENDING_METADATA_CHANGES {
                listener.needs_snapshot = true;
            } else {
                listener.changes.push_back((removed, key.clone()));
            }
            listener.notify.notify_one();
        }
    }

    fn viewer_mut(&mut self, key: &Key, viewer: &str) -> Option<&mut Viewer> {
        self.viewers.get_mut(key)?.get_mut(viewer)
    }

    /// The smallest attached viewer bounds each axis.
    fn shared_grid(&self, key: &Key) -> Option<(u16, u16)> {
        self.viewers
            .get(key)?
            .values()
            .filter_map(|viewer| viewer.grid)
            .reduce(|a, b| (a.0.min(b.0), a.1.min(b.1)))
    }

    fn summaries(&self) -> Vec<TerminalSummary> {
        let mut all: Vec<_> = self.sessions.values().map(Session::summary).collect();
        all.sort_by(|left, right| {
            (&right.updated_at, &left.thread_id, &left.terminal_id).cmp(&(
                &left.updated_at,
                &right.thread_id,
                &right.terminal_id,
            ))
        });
        all
    }

    /// Only one viewer answers terminal queries.
    fn accepts_reply(&mut self, key: &Key, viewer: Option<&str>) -> bool {
        let Some(viewers) = self.viewers.get_mut(key) else {
            return viewer.is_none();
        };
        if let Some(id) = viewer {
            match viewers.get(id) {
                Some(found) if found.behind == 0 => {
                    if found.answers_queries {
                        return true;
                    }
                }
                _ => return false,
            }
        }
        if viewers
            .values()
            .any(|other| other.answers_queries && other.behind == 0)
        {
            return false;
        }
        for other in viewers.values_mut() {
            other.answers_queries = false;
        }
        if let Some(found) = viewer.and_then(|id| viewers.get_mut(id)) {
            found.answers_queries = true;
        }
        true
    }

    fn resize(&mut self, key: &Key, cols: u16, rows: u16) -> Result<(), TerminalError> {
        let Some(session) = self.sessions.get_mut(key) else {
            return Ok(());
        };
        let Some(process) = session.process.as_ref() else {
            return Ok(());
        };
        if let Some(master) = &process.master {
            master
                .resize(PtySize {
                    rows,
                    cols,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .map_err(|error| TerminalError::Resize {
                    thread_id: key.0.clone(),
                    terminal_id: key.1.clone(),
                    pid: process.pid,
                    cols,
                    rows,
                    cause: error.to_string(),
                })?;
        }
        session.cols = cols;
        session.rows = rows;
        let sequence = session.advance();
        // The new grid rides on an activity event, as in Node.
        let (thread_id, terminal_id, sequence) = session.event(sequence);
        let event = Event::Activity {
            thread_id,
            terminal_id,
            sequence,
            has_running_subprocess: session.has_subprocess,
            label: session.label(),
            cols: Some(cols),
            rows: Some(rows),
        };
        self.publish(key, event);
        self.metadata_changed(key, false);
        Ok(())
    }

    fn apply_shared_grid(&mut self, key: &Key) {
        let Some((cols, rows)) = self.shared_grid(key) else {
            return;
        };
        let changed = self.sessions.get(key).is_some_and(|session| {
            session.status == TerminalSessionStatus::Running
                && (session.cols, session.rows) != (cols, rows)
        });
        if changed {
            let _ = self.resize(key, cols, rows);
        }
    }
}

/// Manages ConPTY terminal sessions with bounded scrollback, incremental
/// replay, shared viewer sizing and whole-tree cleanup.
pub struct TerminalManager {
    config: Config,
    manager_id: String,
    counter: AtomicU64,
    state: Mutex<State>,
    /// Signalled when a split write releases the terminal.
    paste_done: Condvar,
    persistence: Persistence,
}

impl TerminalManager {
    pub fn new(config: Config) -> Arc<Self> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let persistence = Persistence::new(config.history_dir.clone(), config.history_byte_limit);
        Arc::new(Self {
            manager_id: format!("term-mgr-{}-{nanos}", std::process::id()),
            counter: AtomicU64::new(1),
            state: Mutex::new(State::default()),
            paste_done: Condvar::new(),
            persistence,
            config,
        })
    }

    pub fn manager_id(&self) -> &str {
        &self.manager_id
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // A panic is denied by the lints, so a poisoned lock is still usable.
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn next_id(&self) -> u64 {
        self.counter.fetch_add(1, Ordering::Relaxed)
    }

    fn generation(&self) -> String {
        format!("{}:{}", self.manager_id, self.next_id())
    }

    fn delta_limit(&self) -> usize {
        DEFAULT_MAX_TERMINAL_BUFFER_BYTES.min(self.config.history_byte_limit)
    }

    pub fn list(&self) -> Vec<TerminalSummary> {
        self.lock().summaries()
    }

    /// The current snapshot of a session, without subscribing.
    pub fn snapshot(&self, input: &ObserveInput) -> Result<TerminalSessionSnapshot, TerminalError> {
        let key = (input.thread_id.clone(), input.terminal_id.clone());
        Ok(self.lock().session(&key)?.snapshot_for_attach(input))
    }

    pub fn open(
        self: &Arc<Self>,
        input: LaunchInput,
    ) -> Result<TerminalSessionSnapshot, TerminalError> {
        let key = (input.thread_id.clone(), input.terminal_id.clone());
        let replaced = {
            let mut state = self.lock();
            self.open_locked(&mut state, input, false)?
        };
        if let Some(process) = replaced {
            kill(process);
        }
        Ok(self.lock().session(&key)?.snapshot(false))
    }

    /// Opens, restarts or resizes a session. Returns a replaced shell, which
    /// the caller kills once the lock is released.
    fn open_locked(
        self: &Arc<Self>,
        state: &mut State,
        input: LaunchInput,
        supports_sequence_state: bool,
    ) -> Result<Option<Process>, TerminalError> {
        if state.stopping {
            return Err(TerminalError::Unavailable);
        }
        validate_cwd(&input.cwd)?;
        let key = (input.thread_id.clone(), input.terminal_id.clone());
        state.closed.remove(&key);
        // Attached viewers own the size; a caller's own applies when none has one.
        let input = match state.shared_grid(&key) {
            Some((cols, rows)) => LaunchInput {
                cols: Some(cols),
                rows: Some(rows),
                ..input
            },
            None => input,
        };
        let env = input.env.clone();
        let (cols, rows, replaced) = match state.sessions.get_mut(&key) {
            None => {
                let inherited =
                    self.persistence
                        .read(&key)
                        .map_err(|()| TerminalError::History {
                            thread_id: key.0.clone(),
                            terminal_id: key.1.clone(),
                        })?;
                let history = self.inherited_history(&inherited);
                let cols = input.cols.unwrap_or(DEFAULT_OPEN_COLS);
                let rows = input.rows.unwrap_or(DEFAULT_OPEN_ROWS);
                state.sessions.insert(
                    key.clone(),
                    Session {
                        thread_id: key.0.clone(),
                        terminal_id: key.1.clone(),
                        cwd: input.cwd.clone(),
                        worktree_path: input.worktree_path.clone().flatten(),
                        env,
                        status: TerminalSessionStatus::Starting,
                        process: None,
                        history,
                        generation: self.generation(),
                        deltas: VecDeque::new(),
                        delta_bytes: 0,
                        delta_base: 0,
                        delta_evicted_through: 0,
                        delta_base_pending: false,
                        pending: String::new(),
                        omitted: VecDeque::new(),
                        exit_code: None,
                        exit_signal: None,
                        updated_at: now_iso_utc(),
                        sequence: 0,
                        cols,
                        rows,
                        has_subprocess: false,
                        child_label: None,
                        startup_error: None,
                        paste: None,
                    },
                );
                (cols, rows, None)
            }
            Some(session) => {
                let cols = input.cols.unwrap_or(session.cols);
                let rows = input.rows.unwrap_or(session.rows);
                let worktree = input
                    .worktree_path
                    .clone()
                    .unwrap_or_else(|| session.worktree_path.clone());
                let context_changed = session.cwd != input.cwd
                    || session.env != env
                    || session.worktree_path != worktree;
                let finished = matches!(
                    session.status,
                    TerminalSessionStatus::Exited | TerminalSessionStatus::Error
                );
                let mut replaced = None;
                if context_changed || finished {
                    if context_changed {
                        replaced = session.process.take();
                        session.cwd = input.cwd.clone();
                    }
                    session.env = env;
                    session.worktree_path = worktree;
                    session.history.clear();
                    session.pending.clear();
                    self.reset_generation(session);
                    self.persistence.rewrite(&key, session.history.text());
                }
                if session.process.is_some() {
                    if (session.cols, session.rows) != (cols, rows) {
                        state.resize(&key, cols, rows)?;
                    }
                    return Ok(replaced);
                }
                (cols, rows, replaced)
            }
        };
        self.start(state, &key, cols, rows, supports_sequence_state);
        Ok(replaced)
    }

    fn inherited_history(&self, inherited: &str) -> BoundedTerminalHistory {
        let limit_lines = self.config.history_line_limit;
        let limit_bytes = self.config.history_byte_limit;
        let trim = |text: &str, lines: usize, bytes: usize| {
            let mut history = BoundedTerminalHistory::new(lines, bytes);
            history.append(text);
            history.text()
        };
        let text = if inherited.is_empty() {
            String::new()
        } else {
            neutralize_inherited_history(
                &trim(inherited, limit_lines, limit_bytes),
                limit_lines,
                limit_bytes.min(DEFAULT_MAX_TERMINAL_BUFFER_BYTES),
                trim,
            )
        };
        let mut history = BoundedTerminalHistory::new(limit_lines, limit_bytes);
        history.append(&text);
        history
    }

    fn reset_generation(&self, session: &mut Session) {
        session.generation = self.generation();
        session.deltas.clear();
        session.delta_bytes = 0;
        session.delta_base = session.sequence;
        session.delta_evicted_through = session.sequence;
        session.delta_base_pending = !session.pending.is_empty();
        session.omitted.clear();
    }

    /// Starts the shell of an existing session and publishes the outcome.
    fn start(
        self: &Arc<Self>,
        state: &mut State,
        key: &Key,
        cols: u16,
        rows: u16,
        supports_sequence_state: bool,
    ) {
        let Some(session) = state.sessions.get_mut(key) else {
            return;
        };
        session.status = TerminalSessionStatus::Starting;
        session.startup_error = None;
        session.cols = cols;
        session.rows = rows;
        session.exit_code = None;
        session.exit_signal = None;
        session.has_subprocess = false;
        session.child_label = None;
        session.paste = None;
        match self.spawn(session, cols, rows) {
            Ok(()) => {
                session.status = TerminalSessionStatus::Running;
                let sequence = session.advance();
                self.reset_generation(session);
                let snapshot = session.snapshot(supports_sequence_state);
                let (thread_id, terminal_id, sequence) = session.event(sequence);
                state.publish(
                    key,
                    Event::Snapshot {
                        snapshot: snapshot.clone(),
                    },
                );
                let _ = (thread_id, terminal_id, sequence);
                self.ensure_polling(state);
            }
            Err(message) => {
                session.status = TerminalSessionStatus::Error;
                session.startup_error = Some(message.clone());
                let sequence = session.advance();
                self.reset_generation(session);
                let (thread_id, terminal_id, sequence) = session.event(sequence);
                state.publish(
                    key,
                    Event::Error {
                        thread_id,
                        terminal_id,
                        sequence,
                        message,
                    },
                );
                self.evict_inactive(state);
            }
        }
        state.metadata_changed(key, false);
    }

    fn spawn(self: &Arc<Self>, session: &mut Session, cols: u16, rows: u16) -> Result<(), String> {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|error| error.to_string())?;
        // The shell inherits this. Without it Ctrl+C does nothing when the
        // server was started in its own process group.
        #[cfg(windows)]
        ocean_windows::set_ctrl_c_ignored(false).map_err(|error| error.to_string())?;

        let environment = shell_environment(&session.env, &session.thread_id, &self.config.version);
        let mut failures = Vec::new();
        let mut program = String::new();
        let mut started = None;
        for (shell, args) in shell_candidates(&environment) {
            let mut command = CommandBuilder::new(&shell);
            command.args(&args);
            command.cwd(&session.cwd);
            command.env_clear();
            for (name, value) in environment.values() {
                command.env(name, value);
            }
            match pair.slave.spawn_command(command) {
                Ok(child) => {
                    program = shell;
                    started = Some(child);
                    break;
                }
                Err(error) => failures.push(format!("{shell}: {error}")),
            }
        }
        let Some(mut child) = started else {
            return Err(format!(
                "Failed to start a terminal shell ({})",
                failures.join("; ")
            ));
        };
        drop(pair.slave);
        let pid = child.process_id().ok_or("the shell has no process id")?;
        let killer = child.clone_killer();
        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|error| error.to_string())?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|error| error.to_string())?;
        let spawn = self.next_id();
        let writer = Arc::new(Mutex::new(writer));
        let replies = writer.clone();
        session.process = Some(Process {
            spawn,
            shell: program,
            pid,
            master: Some(pair.master),
            writer,
            killer,
        });

        let key = (session.thread_id.clone(), session.terminal_id.clone());
        let manager = Arc::downgrade(self);
        let reader_key = key.clone();
        // Blocks on the pipe, so an idle terminal uses no processor time.
        let reader_thread = thread::Builder::new()
            .name("ocean-pty-read".into())
            .spawn(move || {
                let mut buffer = [0u8; 8192];
                let mut undecoded = Vec::new();
                let mut rewriter = WindowsInitialClearRewriter::new();
                let mut starting = cfg!(windows);
                loop {
                    match reader.read(&mut buffer) {
                        Ok(0) | Err(_) => break,
                        Ok(length) => {
                            undecoded.extend_from_slice(&buffer[..length]);
                            if starting {
                                let query = STARTUP_CURSOR_QUERY.as_bytes();
                                if undecoded.len() < query.len() && query.starts_with(&undecoded) {
                                    continue;
                                }
                                starting = false;
                                if undecoded.starts_with(query) {
                                    let _ = send(&replies, STARTUP_CURSOR_REPLY, false);
                                    undecoded.drain(..query.len());
                                }
                            }
                            let text = rewriter.push(&take_utf8(&mut undecoded));
                            if !text.is_empty() {
                                output(&manager, &reader_key, spawn, &text);
                            }
                        }
                    }
                }
                let mut rest = rewriter.push(&String::from_utf8_lossy(&undecoded));
                rest.push_str(&rewriter.flush());
                if !rest.is_empty() {
                    output(&manager, &reader_key, spawn, &rest);
                }
            })
            .map_err(|error| error.to_string())?;

        let manager = Arc::downgrade(self);
        thread::Builder::new()
            .name("ocean-pty-wait".into())
            .spawn(move || {
                let code = child.wait().ok().map(|status| status.exit_code() as i32);
                // Closing the console flushes the last output and ends the reader.
                let master = manager.upgrade().and_then(|manager| {
                    let mut state = manager.lock();
                    let process = state.sessions.get_mut(&key)?.process.as_mut()?;
                    (process.spawn == spawn)
                        .then(|| process.master.take())
                        .flatten()
                });
                drop(master);
                let _ = reader_thread.join();
                if let Some(manager) = manager.upgrade() {
                    manager.exited(&key, spawn, code);
                }
            })
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    fn output(&self, key: &Key, spawn: u64, data: &str) {
        let mut state = self.lock();
        let limit = self.delta_limit();
        let Some(session) = state.sessions.get_mut(key) else {
            return;
        };
        if session.process.as_ref().map(|process| process.spawn) != Some(spawn) {
            return;
        }
        let mut omitted = Vec::new();
        let sanitized = sanitize_chunk(&session.pending, data, Some(&mut omitted));
        session.pending = sanitized.pending;
        if !sanitized.visible.is_empty() {
            session.history.append(&sanitized.visible);
            self.persistence
                .append(key, &sanitized.visible, &session.history);
        }
        let sequence = session.advance();
        if !omitted.is_empty() {
            session.record_omitted(sequence, omitted.concat());
        }
        session.record_delta(sequence, sanitized.visible, limit);
        let (thread_id, terminal_id, sequence) = session.event(sequence);
        state.publish(
            key,
            Event::Output {
                thread_id,
                terminal_id,
                sequence,
                data: data.to_string(),
            },
        );
    }

    fn exited(&self, key: &Key, spawn: u64, code: Option<i32>) {
        let mut state = self.lock();
        let Some(session) = state.sessions.get_mut(key) else {
            return;
        };
        if session.process.as_ref().map(|process| process.spawn) != Some(spawn) {
            return;
        }
        session.process = None;
        session.paste = None;
        session.has_subprocess = false;
        session.child_label = None;
        session.status = TerminalSessionStatus::Exited;
        session.pending.clear();
        session.omitted.clear();
        session.exit_code = code;
        session.exit_signal = None;
        let sequence = session.advance();
        let (thread_id, terminal_id, sequence) = session.event(sequence);
        self.persistence.flush(key, &session.history);
        state.publish(
            key,
            Event::Exited {
                thread_id,
                terminal_id,
                sequence,
                exit_code: code,
                exit_signal: None,
            },
        );
        state.metadata_changed(key, false);
        self.evict_inactive(&mut state);
        drop(state);
        self.paste_done.notify_all();
    }

    fn evict_inactive(&self, state: &mut State) {
        let mut inactive: Vec<(String, Key)> = state
            .sessions
            .iter()
            .filter(|(_, session)| session.process.is_none())
            .map(|(key, session)| (session.updated_at.clone(), key.clone()))
            .collect();
        inactive.sort();
        let excess = inactive
            .len()
            .saturating_sub(MAX_RETAINED_INACTIVE_SESSIONS);
        for (_, key) in inactive.into_iter().take(excess) {
            if let Some(session) = state.sessions.remove(&key) {
                self.persistence.flush(&key, &session.history);
                self.persistence.forget(&key);
                state.metadata_changed(&key, true);
            }
        }
    }

    /// Attaches a viewer, opening or restarting the session as the input asks.
    pub fn attach(
        self: &Arc<Self>,
        input: AttachInput,
        viewer: &str,
    ) -> Result<Subscription, TerminalError> {
        let key = (
            input.observe.thread_id.clone(),
            input.observe.terminal_id.clone(),
        );
        let mut replaced = None;
        let subscription = {
            let mut state = self.lock();
            let entry = state
                .viewers
                .entry(key.clone())
                .or_default()
                .entry(viewer.to_string())
                .or_default();
            entry.streams += 1;
            // After a viewer's first size, resizes own it: a repeated attach
            // resends the original one.
            entry.grid = entry.grid.or(input.cols.zip(input.rows));
            match self.prepare_attach(&mut state, &key, &input) {
                Ok((process, exists)) => {
                    replaced = process;
                    Ok(self.subscribe(
                        &mut state,
                        key.clone(),
                        Some(viewer.to_string()),
                        input.observe.clone(),
                        exists,
                    ))
                }
                Err(error) => {
                    release_viewer(&mut state, &key, viewer, false);
                    Err(error)
                }
            }
        };
        if let Some(process) = replaced {
            kill(process);
        }
        subscription
    }

    fn prepare_attach(
        self: &Arc<Self>,
        state: &mut State,
        key: &Key,
        input: &AttachInput,
    ) -> Result<(Option<Process>, bool), TerminalError> {
        // Viewers share one grid: the smallest of them.
        let shared = state.shared_grid(key);
        let cols = shared.map(|grid| grid.0).or(input.cols);
        let rows = shared.map(|grid| grid.1).or(input.rows);
        let launch = |cwd: String| LaunchInput {
            thread_id: key.0.clone(),
            terminal_id: key.1.clone(),
            cwd,
            worktree_path: input.worktree_path.clone(),
            cols,
            rows,
            env: input.env.clone(),
        };
        let supports = input.observe.supports_sequence_state;
        let Some(session) = state.sessions.get(key) else {
            // A resumed stream of a terminal that was closed stays closed.
            if input.resume && state.closed.contains(key) {
                return Ok((None, false));
            }
            let Some(cwd) = input.cwd.clone() else {
                return Err(TerminalError::SessionLookup {
                    thread_id: key.0.clone(),
                    terminal_id: key.1.clone(),
                });
            };
            let replaced = self.open_locked(state, launch(cwd), supports)?;
            return Ok((replaced, true));
        };
        if !input.resume
            && session.process.is_none()
            && input.restart_if_not_running
            && let Some(cwd) = input.cwd.clone()
        {
            let replaced = self.open_locked(state, launch(cwd), supports)?;
            return Ok((replaced, true));
        }
        let target = (cols.unwrap_or(session.cols), rows.unwrap_or(session.rows));
        if session.status == TerminalSessionStatus::Running
            && (session.cols, session.rows) != target
        {
            state.resize(key, target.0, target.1)?;
        }
        Ok((None, true))
    }

    /// Watches a session without attaching as a viewer.
    pub fn observe(self: &Arc<Self>, input: ObserveInput) -> Result<Subscription, TerminalError> {
        let key = (input.thread_id.clone(), input.terminal_id.clone());
        let mut state = self.lock();
        state.session(&key)?;
        Ok(self.subscribe(&mut state, key, None, input, true))
    }

    fn subscribe(
        self: &Arc<Self>,
        state: &mut State,
        key: Key,
        viewer: Option<String>,
        observe: ObserveInput,
        exists: bool,
    ) -> Subscription {
        let id = self.next_id();
        let notify = Arc::new(Notify::new());
        let mut listener = Listener {
            key: key.clone(),
            viewer: viewer.clone(),
            observe,
            queue: VecDeque::new(),
            queued: 0,
            lifecycle: 0,
            overflowed: false,
            notify: notify.clone(),
            delivered: None,
            resending: None,
        };
        let first = match state.sessions.get(&key).filter(|_| exists) {
            Some(session) => {
                let mut snapshot = session.snapshot_for_attach(&listener.observe);
                bound_history(&mut snapshot, &listener.observe);
                Event::Snapshot { snapshot }
            }
            None => Event::Closed {
                thread_id: key.0.clone(),
                terminal_id: key.1.clone(),
                sequence: None,
            },
        };
        listener.push(first);
        state.listeners.insert(id, listener);
        Subscription {
            manager: self.clone(),
            id,
            key,
            viewer,
            notify,
            deadline: Instant::now(),
        }
    }

    pub fn write(
        self: &Arc<Self>,
        input: &WriteInput,
        viewer: Option<&str>,
        // Asked again after waiting for another viewer: the sender may be gone.
        still_wanted: &dyn Fn() -> bool,
    ) -> Result<(), TerminalError> {
        let key = (input.thread_id.clone(), input.terminal_id.clone());
        let not_running = || TerminalError::NotRunning {
            thread_id: key.0.clone(),
            terminal_id: key.1.clone(),
        };
        let mut state = self.lock();
        let Some(session) = state.sessions.get(&key) else {
            return Err(match input.expected_pid {
                Some(_) => TerminalError::ProcessChanged,
                None => TerminalError::SessionLookup {
                    thread_id: key.0.clone(),
                    terminal_id: key.1.clone(),
                },
            });
        };
        if let Some(expected) = input.expected_pid
            && (session.pid() != Some(expected) || session.status != TerminalSessionStatus::Running)
        {
            return Err(TerminalError::ProcessChanged);
        }
        let Some(process) = session
            .process
            .as_ref()
            .filter(|_| session.status == TerminalSessionStatus::Running)
        else {
            return match session.status {
                TerminalSessionStatus::Exited => Ok(()),
                _ => Err(not_running()),
            };
        };
        let pid = process.pid;
        let spawn = process.spawn;
        let writer = process.writer.clone();
        let failed = |cause: &str| TerminalError::Write {
            thread_id: key.0.clone(),
            terminal_id: key.1.clone(),
            pid,
            cause: cause.to_string(),
        };
        if input.reply && !state.accepts_reply(&key, viewer) {
            return Ok(());
        }
        // Any write retires the queries this viewer was handed.
        if let Some(delivered) = viewer.and_then(|id| state.viewer_mut(&key, id)?.delivered.clone())
            && let Some(session) = state.sessions.get_mut(&key)
            && delivered
                .generation
                .as_ref()
                .is_none_or(|generation| *generation == session.generation)
        {
            session
                .omitted
                .retain(|(sequence, _)| *sequence > delivered.sequence);
        }
        if input.phase.is_some()
            && (viewer.is_none()
                || input.binary
                || input.reply
                || input.phase.is_some_and(|(_, bracketed)| bracketed) && input.data.is_empty())
        {
            return Err(failed("Invalid split terminal write"));
        }
        match input.phase {
            Some((phase, bracketed)) if phase != WritePhase::Start => {
                let session = state.sessions.get_mut(&key).ok_or_else(not_running)?;
                let Some(paste) = session.paste.as_mut().filter(|paste| {
                    Some(paste.owner.as_str()) == viewer && paste.bracketed == bracketed
                }) else {
                    return match phase {
                        WritePhase::Abort => Ok(()),
                        _ => Err(failed("Split terminal write is no longer active")),
                    };
                };
                if bracketed
                    && phase == WritePhase::End
                    && !format!("{}{}", paste.trailing, input.data).ends_with(PASTE_END)
                {
                    return Err(failed("Missing end of bracketed paste"));
                }
                paste.last_write = Instant::now();
                let data = match phase {
                    WritePhase::Continue => {
                        paste.trailing = tail(&format!("{}{}", paste.trailing, input.data));
                        input.data.clone()
                    }
                    WritePhase::Abort if bracketed => PASTE_END.to_string(),
                    WritePhase::Abort => String::new(),
                    _ => input.data.clone(),
                };
                if phase != WritePhase::Continue {
                    session.paste = None;
                }
                drop(state);
                self.paste_done.notify_all();
                return send(&writer, &data, false).map_err(|error| failed(&error));
            }
            _ => {}
        }
        // Another viewer's split write holds the terminal until it finishes.
        loop {
            let Some(session) = state.sessions.get(&key) else {
                return Err(not_running());
            };
            if session.process.as_ref().map(|process| process.spawn) != Some(spawn) {
                return Err(not_running());
            }
            let Some(active) = &session.paste else {
                break;
            };
            if input.phase.is_some() && Some(active.owner.as_str()) == viewer {
                return Err(failed("Split terminal write already active"));
            }
            state = self
                .paste_done
                .wait_timeout(state, Duration::from_millis(250))
                .map(|(state, _)| state)
                .unwrap_or_else(|poisoned| poisoned.into_inner().0);
            if !still_wanted() {
                return Err(TerminalError::Unavailable);
            }
        }
        if let Some((WritePhase::Start, bracketed)) = input.phase {
            if bracketed && !input.data.starts_with(PASTE_START) {
                return Err(failed("Missing start of bracketed paste"));
            }
            let session = state.sessions.get_mut(&key).ok_or_else(not_running)?;
            session.paste = Some(Paste {
                owner: viewer.unwrap_or_default().to_string(),
                bracketed,
                last_write: Instant::now(),
                trailing: tail(&input.data),
            });
            self.expire_paste(key.clone(), spawn);
        }
        drop(state);
        send(&writer, &input.data, input.binary).map_err(|error| failed(&error))
    }

    /// A sender that disconnects cannot close its bracket, so an idle split
    /// write is closed for it.
    fn expire_paste(self: &Arc<Self>, key: Key, spawn: u64) {
        let manager = Arc::downgrade(self);
        let _ = thread::Builder::new()
            .name("ocean-pty-paste".into())
            .spawn(move || {
                let mut wait = PASTE_IDLE;
                loop {
                    thread::sleep(wait);
                    let Some(manager) = manager.upgrade() else {
                        return;
                    };
                    let mut state = manager.lock();
                    let Some(session) = state.sessions.get_mut(&key) else {
                        return;
                    };
                    let Some(process) = session.process.as_ref().filter(|p| p.spawn == spawn)
                    else {
                        return;
                    };
                    let writer = process.writer.clone();
                    let Some(paste) = &session.paste else {
                        return;
                    };
                    let idle = paste.last_write.elapsed();
                    if idle < PASTE_IDLE {
                        wait = PASTE_IDLE - idle;
                        continue;
                    }
                    let bracketed = paste.bracketed;
                    session.paste = None;
                    drop(state);
                    if bracketed {
                        let _ = send(&writer, PASTE_END, false);
                    }
                    manager.paste_done.notify_all();
                    return;
                }
            });
    }

    pub fn resize(
        &self,
        thread_id: &str,
        terminal_id: &str,
        cols: u16,
        rows: u16,
        viewer: Option<&str>,
    ) -> Result<(), TerminalError> {
        let key = (thread_id.to_string(), terminal_id.to_string());
        let mut state = self.lock();
        if let Some(found) = viewer.and_then(|id| state.viewer_mut(&key, id)) {
            found.grid = Some((cols, rows));
            state.apply_shared_grid(&key);
            return Ok(());
        }
        // A caller that is not attached cannot override the viewers that are.
        if state.shared_grid(&key).is_some() {
            return Ok(());
        }
        let unchanged = state.sessions.get(&key).is_none_or(|session| {
            session.status != TerminalSessionStatus::Running
                || (session.cols, session.rows) == (cols, rows)
        });
        if unchanged {
            return Ok(());
        }
        state.resize(&key, cols, rows)
    }

    pub fn clear(&self, thread_id: &str, terminal_id: &str) -> Result<(), TerminalError> {
        let key = (thread_id.to_string(), terminal_id.to_string());
        let mut state = self.lock();
        state.session(&key)?;
        let Some(session) = state.sessions.get_mut(&key) else {
            return Ok(());
        };
        // Controls inside an unfinished CSI have already run before the clear.
        if session.pending.starts_with("\u{1b}[") {
            session.pending.retain(|c| c > '\u{f}');
        }
        session.history.clear();
        let sequence = session.advance();
        self.reset_generation(session);
        let pending = unfinished_sequence_replay(&session.pending);
        let (thread_id, terminal_id, sequence) = session.event(sequence);
        self.persistence.rewrite(&key, session.history.text());
        state.publish(
            &key,
            Event::Cleared {
                thread_id,
                terminal_id,
                sequence,
                pending_control_sequence: (!pending.is_empty()).then_some(pending),
            },
        );
        Ok(())
    }

    /// The program and process id of a running terminal's shell.
    pub fn shell(&self, thread_id: &str, terminal_id: &str) -> Option<(String, u32)> {
        let key = (thread_id.to_string(), terminal_id.to_string());
        let state = self.lock();
        let process = state.sessions.get(&key)?.process.as_ref()?;
        Some((process.shell.clone(), process.pid))
    }

    /// Closes a terminal whose shell is still `pid` and runs nothing.
    pub fn close_idle(&self, thread_id: &str, terminal_id: &str, pid: u32) {
        #[cfg(windows)]
        let busy = ocean_windows::processes().map_or(true, |all| {
            all.iter().any(|process| process.parent_id == pid)
        });
        #[cfg(not(windows))]
        let busy = true;
        if !busy
            && self
                .shell(thread_id, terminal_id)
                .is_some_and(|(_, now)| now == pid)
        {
            self.close(thread_id, Some(terminal_id), false);
        }
    }

    /// Closes one terminal, or every terminal of a thread.
    pub fn close(&self, thread_id: &str, terminal_id: Option<&str>, delete_history: bool) {
        match terminal_id {
            Some(terminal_id) => {
                let key = (thread_id.to_string(), terminal_id.to_string());
                self.close_session(&key, delete_history);
            }
            None => {
                let keys: Vec<Key> = self
                    .lock()
                    .sessions
                    .keys()
                    .filter(|key| key.0 == thread_id)
                    .cloned()
                    .collect();
                for key in keys {
                    self.close_session(&key, false);
                }
                if delete_history {
                    self.persistence.delete_thread(thread_id);
                }
            }
        }
    }

    fn close_session(&self, key: &Key, delete_history: bool) {
        let process = {
            let mut state = self.lock();
            state.sessions.get_mut(key).and_then(|session| {
                session.paste = None;
                session.process.take()
            })
        };
        // Killed outside the lock; its output is no longer this session's.
        if let Some(process) = process {
            kill(process);
        }
        let mut state = self.lock();
        state.closed.insert(key.clone());
        if let Some(mut session) = state.sessions.remove(key) {
            self.persistence.flush(key, &session.history);
            let sequence = session.advance();
            let (thread_id, terminal_id, sequence) = session.event(sequence);
            state.publish(
                key,
                Event::Closed {
                    thread_id,
                    terminal_id,
                    sequence,
                },
            );
            state.metadata_changed(key, true);
        }
        self.persistence.forget(key);
        if delete_history {
            self.persistence.delete(key);
        }
        drop(state);
        self.paste_done.notify_all();
    }

    /// Kills every shell and writes history out.
    pub fn shutdown(&self) {
        let keys: Vec<Key> = {
            let mut state = self.lock();
            state.stopping = true;
            state.sessions.keys().cloned().collect()
        };
        for key in keys {
            self.close_session(&key, false);
        }
        self.persistence.drain();
    }

    /// Each running shell: its thread, terminal and process id.
    pub fn running(&self) -> Vec<(String, String, u32)> {
        self.lock()
            .sessions
            .iter()
            .filter_map(|((thread_id, terminal_id), session)| {
                Some((thread_id.clone(), terminal_id.clone(), session.pid()?))
            })
            .collect()
    }

    pub fn subscribe_metadata(self: &Arc<Self>) -> MetadataSubscription {
        let id = self.next_id();
        let notify = Arc::new(Notify::new());
        self.lock().metadata.insert(
            id,
            MetadataListener {
                changes: VecDeque::new(),
                needs_snapshot: true,
                notify: notify.clone(),
            },
        );
        MetadataSubscription {
            manager: self.clone(),
            id,
            notify,
        }
    }

    /// One thread polls for running commands, only while a shell runs.
    fn ensure_polling(self: &Arc<Self>, state: &mut State) {
        if state.polling {
            return;
        }
        let manager = Arc::downgrade(self);
        state.polling = thread::Builder::new()
            .name("ocean-pty-activity".into())
            .spawn(move || poll_activity(&manager))
            .is_ok();
    }
}

impl Drop for TerminalManager {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn output(manager: &Weak<TerminalManager>, key: &Key, spawn: u64, data: &str) {
    if let Some(manager) = manager.upgrade() {
        manager.output(key, spawn, data);
    }
}

fn poll_activity(manager: &Weak<TerminalManager>) {
    loop {
        thread::sleep(ACTIVITY_POLL);
        let Some(manager) = manager.upgrade() else {
            return;
        };
        {
            let mut state = manager.lock();
            if state.sessions.values().all(|s| s.process.is_none()) {
                state.polling = false;
                return;
            }
        }
        #[cfg(windows)]
        let Ok(processes) = ocean_windows::processes() else {
            continue;
        };
        #[cfg(not(windows))]
        let processes: Vec<(u32, u32, String)> = Vec::new();
        let mut state = manager.lock();
        let mut changed = Vec::new();
        for (key, session) in &mut state.sessions {
            let Some(pid) = session.pid() else {
                continue;
            };
            #[cfg(windows)]
            let child = processes.iter().find(|process| process.parent_id == pid);
            #[cfg(windows)]
            let label = child.and_then(|child| command_name(&child.name));
            #[cfg(windows)]
            let has = child.is_some();
            #[cfg(not(windows))]
            let (has, label) = {
                let _ = (&processes, pid);
                (false, None)
            };
            if (session.has_subprocess, &session.child_label) == (has, &label) {
                continue;
            }
            session.has_subprocess = has;
            session.child_label = label;
            let sequence = session.advance();
            let (thread_id, terminal_id, sequence) = session.event(sequence);
            changed.push((
                key.clone(),
                Event::Activity {
                    thread_id,
                    terminal_id,
                    sequence,
                    has_running_subprocess: has,
                    label: session.label(),
                    cols: None,
                    rows: None,
                },
            ));
        }
        for (key, event) in changed {
            state.publish(&key, event);
            state.metadata_changed(&key, false);
        }
    }
}

fn command_name(raw: &str) -> Option<String> {
    let base = raw.trim().rsplit(['\\', '/']).next().unwrap_or("").trim();
    let name = match base.len().checked_sub(4) {
        Some(at) if base.is_char_boundary(at) && base[at..].eq_ignore_ascii_case(".exe") => {
            &base[..at]
        }
        _ => base,
    };
    (!name.is_empty()).then(|| truncate_label(name))
}

fn release_viewer(state: &mut State, key: &Key, viewer: &str, behind: bool) {
    let Some(viewers) = state.viewers.get_mut(key) else {
        return;
    };
    let Some(found) = viewers.get_mut(viewer) else {
        return;
    };
    if behind {
        found.behind = found.behind.saturating_sub(1);
    }
    found.streams = found.streams.saturating_sub(1);
    if found.streams > 0 {
        return;
    }
    viewers.remove(viewer);
    if viewers.is_empty() {
        state.viewers.remove(key);
    }
    state.apply_shared_grid(key);
}

/// Cuts a full snapshot down to what a bounded client keeps.
fn bound_history(snapshot: &mut TerminalSessionSnapshot, input: &ObserveInput) {
    let Some(max) = input.max_history_bytes else {
        return;
    };
    if snapshot.incremental == Some(true) {
        return;
    }
    let retained = retain_terminal_snapshot_history(&snapshot.history, max);
    snapshot.history = retained.history;
    if input.supports_sequence_state
        && let Some(state) = retained.history_sequence_state
    {
        snapshot.history_sequence_state = Some(state);
    }
}

/// An attached or observing stream of one session.
pub struct Subscription {
    manager: Arc<TerminalManager>,
    id: u64,
    key: Key,
    viewer: Option<String>,
    notify: Arc<Notify>,
    deadline: Instant,
}

impl Subscription {
    /// The next events to send, coalesced as Node does.
    pub async fn next(&mut self) -> Option<Vec<Event>> {
        loop {
            let wait = {
                let mut state = self.manager.lock();
                if state.listeners.get(&self.id)?.overflowed {
                    self.resync(&mut state);
                }
                let listener = state.listeners.get_mut(&self.id)?;
                if listener.queue.is_empty() {
                    None
                } else {
                    let now = Instant::now();
                    if now >= self.deadline
                        || listener.lifecycle > 0
                        || listener.queued >= MAX_PENDING_BYTES
                    {
                        self.deadline = now + OUTPUT_WINDOW;
                        return Some(self.take_batch(&mut state));
                    }
                    Some(self.deadline - now)
                }
            };
            match wait {
                None => self.notify.notified().await,
                Some(wait) => {
                    let _ = tokio::time::timeout(wait, self.notify.notified()).await;
                }
            }
        }
    }

    fn take_batch(&self, state: &mut State) -> Vec<Event> {
        let Some(listener) = state.listeners.get_mut(&self.id) else {
            return Vec::new();
        };
        let mut batch = Vec::new();
        let mut bytes = 0;
        while let Some((_, size)) = listener.queue.front() {
            if !batch.is_empty() && bytes + size > MAX_PENDING_BYTES {
                break;
            }
            bytes += size;
            let Some(event) = listener.take() else { break };
            batch.push(event);
        }
        let batch = coalesce_batch(batch);
        for event in &batch {
            track_delivered(listener, event);
        }
        let delivered = listener.delivered.clone();
        if let Some(viewer) = &self.viewer
            && let Some(viewer) = state.viewer_mut(&self.key, viewer)
        {
            viewer.delivered = delivered;
        }
        batch
    }

    /// After an overflow: a fresh snapshot, and the queries never delivered.
    fn resync(&self, state: &mut State) {
        if let Some(viewer) = &self.viewer
            && let Some(viewer) = state.viewer_mut(&self.key, viewer)
        {
            viewer.behind = viewer.behind.saturating_sub(1);
        }
        let session = state.sessions.get(&self.key);
        let Some(listener) = state.listeners.get_mut(&self.id) else {
            return;
        };
        listener.overflowed = false;
        listener.clear();
        let Some(session) = session else {
            listener.push(Event::Closed {
                thread_id: self.key.0.clone(),
                terminal_id: self.key.1.clone(),
                sequence: None,
            });
            return;
        };
        let mut snapshot = session.snapshot(listener.observe.supports_sequence_state);
        bound_history(&mut snapshot, &listener.observe);
        listener.push(Event::Snapshot { snapshot });
        let missed: String = match &listener.delivered {
            Some(delivered)
                if delivered
                    .generation
                    .as_ref()
                    .is_none_or(|generation| *generation == session.generation) =>
            {
                session
                    .omitted
                    .iter()
                    .filter(|(sequence, _)| *sequence > delivered.sequence)
                    .map(|(_, data)| data.as_str())
                    .collect()
            }
            _ => String::new(),
        };
        if !missed.is_empty() {
            listener.push(Event::Output {
                thread_id: self.key.0.clone(),
                terminal_id: self.key.1.clone(),
                sequence: None,
                data: missed,
            });
        }
    }
}

fn track_delivered(listener: &mut Listener, event: &Event) {
    if let Some(next) = listener.resending.take() {
        listener.delivered = Some(next);
    }
    match event {
        Event::Snapshot { snapshot } | Event::Restarted { snapshot, .. } => {
            let next = snapshot
                .sequence
                .zip(snapshot.session_generation.clone())
                .map(|(sequence, generation)| Delivered {
                    sequence,
                    generation: Some(generation),
                });
            let resends = next.is_some()
                && listener.delivered.as_ref().is_some_and(|delivered| {
                    delivered.generation.is_none()
                        || delivered.generation == next.as_ref().and_then(|n| n.generation.clone())
                });
            if resends {
                listener.resending = next;
            } else {
                listener.delivered = next;
            }
        }
        Event::Cleared { sequence, .. } => {
            listener.delivered = sequence.map(|sequence| Delivered {
                sequence,
                generation: None,
            });
        }
        Event::Closed { .. } => listener.delivered = None,
        Event::Output { sequence, .. }
        | Event::Exited { sequence, .. }
        | Event::Error { sequence, .. }
        | Event::Activity { sequence, .. } => {
            if let (Some(delivered), Some(sequence)) = (&mut listener.delivered, sequence) {
                delivered.sequence = delivered.sequence.max(*sequence);
            }
        }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        let mut state = self.manager.lock();
        let listener = state.listeners.remove(&self.id);
        if let Some(viewer) = &self.viewer {
            let behind = listener.is_some_and(|listener| listener.overflowed);
            release_viewer(&mut state, &self.key, viewer, behind);
        }
    }
}

/// The list of terminals and its changes.
pub struct MetadataSubscription {
    manager: Arc<TerminalManager>,
    id: u64,
    notify: Arc<Notify>,
}

impl MetadataSubscription {
    pub async fn next(&mut self) -> Option<TerminalMetadataStreamEvent> {
        loop {
            {
                let mut state = self.manager.lock();
                if state.metadata.get(&self.id)?.needs_snapshot {
                    let terminals = state.summaries();
                    let listener = state.metadata.get_mut(&self.id)?;
                    listener.needs_snapshot = false;
                    listener.changes.clear();
                    return Some(TerminalMetadataStreamEvent::Snapshot {
                        terminals,
                        manager_id: Some(self.manager.manager_id.clone()),
                    });
                }
                while let Some((removed, key)) =
                    state.metadata.get_mut(&self.id)?.changes.pop_front()
                {
                    let session = state.sessions.get(&key);
                    match (removed, session) {
                        (true, None) => {
                            return Some(TerminalMetadataStreamEvent::Remove {
                                thread_id: key.0,
                                terminal_id: key.1,
                            });
                        }
                        (false, Some(session)) => {
                            return Some(TerminalMetadataStreamEvent::Upsert {
                                terminal: session.summary(),
                            });
                        }
                        _ => {}
                    }
                }
            }
            self.notify.notified().await;
        }
    }
}

impl Drop for MetadataSubscription {
    fn drop(&mut self) {
        self.manager.lock().metadata.remove(&self.id);
    }
}

fn send(
    writer: &Arc<Mutex<Box<dyn Write + Send>>>,
    data: &str,
    binary: bool,
) -> Result<(), String> {
    let mut writer = writer
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let bytes: Vec<u8> = if binary {
        data.encode_utf16().map(|unit| unit as u8).collect()
    } else {
        data.as_bytes().to_vec()
    };
    writer
        .write_all(&bytes)
        .and_then(|()| writer.flush())
        .map_err(|error| error.to_string())
}

/// The last characters that could begin a split paste end marker.
fn tail(data: &str) -> String {
    let keep = PASTE_END.len() - 1;
    let start = data.chars().count().saturating_sub(keep);
    data.chars().skip(start).collect()
}

/// Kills the shell's whole process tree, and only that tree.
fn kill(mut process: Process) {
    // The console stays open until the tree is walked; closing it first
    // would kill the shell and orphan its children.
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/T", "/F", "/PID", &process.pid.to_string()])
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    #[cfg(not(windows))]
    {
        let _ = Command::new("kill")
            .args(["-TERM", &format!("-{}", process.pid)])
            .status();
    }
    let _ = process.killer.kill();
}

/// Variables by name, ignoring case on Windows.
struct Environment(BTreeMap<String, (String, String)>);

impl Environment {
    fn key(name: &str) -> String {
        if cfg!(windows) {
            name.to_uppercase()
        } else {
            name.to_string()
        }
    }

    fn set(&mut self, name: &str, value: String) {
        let key = Self::key(name);
        let name = self
            .0
            .get(&key)
            .map_or_else(|| name.to_string(), |(found, _)| found.clone());
        self.0.insert(key, (name, value));
    }

    fn get(&self, name: &str) -> Option<&str> {
        self.0
            .get(&Self::key(name))
            .map(|(_, value)| value.as_str())
    }

    fn values(&self) -> impl Iterator<Item = (&String, &String)> {
        self.0.values().map(|(name, value)| (name, value))
    }
}

/// `createTerminalSpawnEnv` in Node.
fn shell_environment(
    runtime: &BTreeMap<String, String>,
    thread_id: &str,
    version: &str,
) -> Environment {
    let mut environment = Environment(BTreeMap::new());
    for (name, value) in std::env::vars_os() {
        let (Ok(name), Ok(value)) = (name.into_string(), value.into_string()) else {
            continue;
        };
        let upper = name.to_uppercase();
        let excluded = (upper.starts_with("OCEAN_") && upper != "OCEAN_HOME")
            || upper.starts_with("VITE_")
            || TERMINAL_ENV_BLOCKLIST.contains(&upper.as_str())
            || (cfg!(windows) && (upper == "TERM_PROGRAM" || upper == "TERM_PROGRAM_VERSION"));
        if !excluded && !name.starts_with('=') {
            environment.set(&name, value);
        }
    }
    environment.set("TERM_PROGRAM", "ocean".into());
    environment.set("TERM_PROGRAM_VERSION", version.to_string());
    for (name, value) in runtime {
        let value = expand_home(name, value, &environment);
        environment.set(name, value);
    }
    environment.set("OCEAN_THREAD_ID", thread_id.to_string());
    if environment.get("COLORTERM").is_none_or(str::is_empty) && !runtime.contains_key("COLORTERM")
    {
        environment.set("COLORTERM", "truecolor".into());
    }
    // fish 4.1+ can wait ten seconds for a reply before a renderer can answer.
    let features = environment.get("fish_features").unwrap_or("").to_string();
    if !features.contains("query-term") {
        let features = if features.is_empty() {
            "no-query-term".to_string()
        } else {
            format!("{features},no-query-term")
        };
        environment.set("fish_features", features);
    }
    environment
}

/// Spawned processes have no shell expansion for the provider home variables.
fn expand_home(name: &str, value: &str, environment: &Environment) -> String {
    let name = name.to_uppercase();
    if !["CODEX_HOME", "CLAUDE_CONFIG_DIR", "GROK_HOME"].contains(&name.as_str()) {
        return value.to_string();
    }
    let Some(home) = environment
        .get("USERPROFILE")
        .or_else(|| environment.get("HOME"))
    else {
        return value.to_string();
    };
    if value == "~" {
        home.to_string()
    } else if let Some(rest) = value
        .strip_prefix("~/")
        .or_else(|| value.strip_prefix("~\\"))
    {
        Path::new(home).join(rest).to_string_lossy().into_owned()
    } else {
        value.to_string()
    }
}

fn normalize_configured_shell(raw: &str, windows: bool) -> String {
    let name = raw.trim();
    if windows && !name.is_empty() && !name.chars().any(|c| matches!(c, ':' | '.' | '\\' | '/')) {
        format!("{name}.exe")
    } else {
        name.to_string()
    }
}

/// The shells Node tries, in its order.
fn shell_candidates(environment: &Environment) -> Vec<(String, Vec<&'static str>)> {
    let configured = environment
        .get("OCEAN_TERMINAL_SHELL")
        .map(str::to_string)
        .or_else(|| std::env::var("OCEAN_TERMINAL_SHELL").ok())
        .map(|name| normalize_configured_shell(&name, cfg!(windows)));
    let system_root = environment
        .get("SystemRoot")
        .or_else(|| environment.get("windir"))
        .unwrap_or("C:\\Windows")
        .to_string();
    let shells: Vec<Option<String>> = if cfg!(windows) {
        vec![
            configured,
            Some("pwsh.exe".into()),
            Some(format!(
                "{system_root}\\System32\\WindowsPowerShell\\v1.0\\powershell.exe"
            )),
            Some("powershell.exe".into()),
            environment.get("ComSpec").map(str::to_string),
            Some(format!("{system_root}\\System32\\cmd.exe")),
            Some("cmd.exe".into()),
        ]
    } else {
        vec![
            configured,
            environment.get("SHELL").map(str::to_string),
            Some("/bin/bash".into()),
            Some("/bin/sh".into()),
        ]
    };
    let mut seen = HashSet::new();
    shells
        .into_iter()
        .flatten()
        .map(|shell| shell.trim().to_string())
        .filter(|shell| !shell.is_empty() && seen.insert(shell.to_lowercase()))
        .map(|shell| {
            let name = shell
                .rsplit(['\\', '/'])
                .next()
                .unwrap_or("")
                .to_lowercase();
            let args = match name.as_str() {
                "pwsh.exe" | "powershell.exe" if cfg!(windows) => vec![
                    "-NoLogo",
                    "-NoExit",
                    "-Command",
                    "[Console]::OutputEncoding = $OutputEncoding = [System.Text.UTF8Encoding]::new()",
                ],
                "bash.exe" | "bash" if cfg!(windows) => vec!["--login", "-i"],
                _ => Vec::new(),
            };
            (shell, args)
        })
        .collect()
}

fn take_utf8(buffer: &mut Vec<u8>) -> String {
    let mut out = String::new();
    loop {
        match std::str::from_utf8(buffer) {
            Ok(valid) => {
                out.push_str(valid);
                buffer.clear();
                return out;
            }
            Err(error) => {
                let valid = error.valid_up_to();
                out.push_str(&String::from_utf8_lossy(&buffer[..valid]));
                let Some(invalid) = error.error_len() else {
                    buffer.drain(..valid);
                    return out;
                };
                out.push('\u{fffd}');
                buffer.drain(..valid + invalid);
            }
        }
    }
}

fn validate_cwd(cwd: &str) -> Result<(), TerminalError> {
    match std::fs::metadata(cwd) {
        Ok(found) if found.is_dir() => Ok(()),
        Ok(_) => Err(TerminalError::CwdNotDirectory {
            cwd: cwd.to_string(),
        }),
        Err(_) => Err(TerminalError::CwdNotFound {
            cwd: cwd.to_string(),
        }),
    }
}

/// `getTerminalLabel` in the shared package.
fn terminal_label(terminal_id: &str) -> String {
    let lower = terminal_id.to_ascii_lowercase();
    let rest = lower
        .strip_prefix("terminal-")
        .or_else(|| lower.strip_prefix("term-"));
    let number = rest.and_then(|rest| {
        let end = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        let (number, suffix) = rest.split_at(end);
        let is_uuid = |value: &str| {
            let parts: Vec<&str> = value.split('-').collect();
            parts.iter().map(|p| p.len()).eq([8, 4, 4, 4, 12])
                && parts
                    .iter()
                    .all(|p| p.chars().all(|c| c.is_ascii_hexdigit()))
        };
        (!number.is_empty() && (suffix.is_empty() || suffix.strip_prefix('-').is_some_and(is_uuid)))
            .then(|| number.to_string())
    });
    number.map_or_else(|| terminal_id.to_string(), |n| format!("Terminal {n}"))
}

fn truncate_label(value: &str) -> String {
    let mut units = 0;
    value
        .chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= MAX_TERMINAL_LABEL_LENGTH
        })
        .collect()
}

pub(crate) fn now_iso_utc() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs();
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (h, m, s) = (rem / 3_600, (rem % 3_600) / 60, rem % 60);
    let (y, mo, d) = civil_from_days(days);
    format!(
        "{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}.{:03}Z",
        now.subsec_millis()
    )
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let mo = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let y = y + i64::from(mo <= 2);
    (y, mo, d)
}

#[cfg(test)]
mod shell_candidate_tests {
    use super::normalize_configured_shell;

    #[test]
    fn windows_bare_configured_shell_gets_exe_suffix() {
        assert_eq!(normalize_configured_shell("pwsh", true), "pwsh.exe");
        assert_eq!(normalize_configured_shell(" bash ", true), "bash.exe");
        assert_eq!(normalize_configured_shell("pwsh.exe", true), "pwsh.exe");
        assert_eq!(
            normalize_configured_shell(r"C:\bin\bash", true),
            r"C:\bin\bash"
        );
        assert_eq!(normalize_configured_shell("bin/bash", true), "bin/bash");
        assert_eq!(normalize_configured_shell("bash", false), "bash");
    }
}
