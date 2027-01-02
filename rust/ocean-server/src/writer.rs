use std::{
    borrow::Cow,
    collections::{HashMap, HashSet, VecDeque},
    fmt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    time::Instant,
};

use rusqlite::{Connection, ErrorCode, OptionalExtension, params};
use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::{message_search, ownership::OwnerLock};

/// Tables storing undo/checkpoint snapshots. Owner policy: rows here are never
/// deleted automatically by the server.
pub const UNDO_SNAPSHOT_TABLES: &[&str] = &[
    "checkpoint_diff_blobs",
    "orchestration_v2_projection_checkpoints",
    "orchestration_v2_projection_checkpoint_scopes",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteFaultPoint {
    BeforeBegin,
    AfterEventsBeforeCommit,
    AfterCommit,
}

pub use ocean_orchestrator::{CancelUnsettledEffects, PendingEffect, PendingEvent, Plan};
use ocean_orchestrator::{PROCESS_BOUND_EFFECTS, REPLAY_SAFE_EFFECTS};

#[derive(Debug, Clone)]
pub struct CommandReceipt {
    pub command_id: String,
    pub thread_id: String,
    pub command_type: String,
    pub accepted_at: String,
    pub result_sequence: i64,
    pub status: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct StoredEvent {
    pub sequence: i64,
    pub command_id: Option<String>,
    pub event: PendingEvent,
}

#[derive(Debug, Clone)]
pub struct CommitCommandPlan {
    pub command_id: String,
    pub thread_id: String,
    pub command_type: String,
    pub accepted_at: String,
    pub events: Vec<PendingEvent>,
    pub effects: Vec<PendingEffect>,
    pub cancel_unsettled_effects: Option<CancelUnsettledEffects>,
    pub keep_stored_context_usage: bool,
    pub fault_point: Option<WriteFaultPoint>,
}

#[derive(Debug, Clone)]
pub struct CommitOutcome {
    pub receipt: CommandReceipt,
    pub stored_events: Vec<StoredEvent>,
    pub committed: bool,
    pub replayed: bool,
    pub cancelled_effect_count: usize,
    pub stats: CommandDiskStats,
}

#[derive(Debug, Clone, Default)]
pub struct CommandDiskStats {
    pub wal_bytes_before: u64,
    pub wal_bytes_after: u64,
    pub db_bytes_before: u64,
    pub db_bytes_after: u64,
    pub commits_total: u64,
    pub rollbacks_total: u64,
    pub replays_total: u64,
    pub elapsed_us: u64,
}

#[derive(Debug, Clone)]
pub struct CommitNotice {
    pub sequence: i64,
    pub thread_ids: Vec<String>,
    pub events: Vec<StoredEvent>,
}

#[derive(Debug)]
pub enum WriterError {
    Busy(String),
    Full(String),
    Sqlite(String),
    FaultInjected(WriteFaultPoint),
    ChannelClosed,
    Rejected {
        command_id: String,
        command_type: String,
        message: String,
    },
    /// The command, or this case of it, is not ported. Nothing was written.
    NotSupported(String),
    /// Refused without a receipt. Nothing was written.
    Unrecorded(String),
}

impl fmt::Display for WriterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Busy(msg) => write!(f, "Database is busy or locked: {msg}"),
            Self::Full(msg) => write!(f, "Database or disk is full: {msg}"),
            Self::Sqlite(msg) => write!(f, "Database write error: {msg}"),
            Self::FaultInjected(point) => write!(f, "Injected write fault at {point:?}"),
            Self::ChannelClosed => write!(f, "Writer thread is unavailable"),
            Self::Rejected { message, .. } => write!(f, "{message}"),
            Self::Unrecorded(message) => write!(f, "{message}"),
            Self::NotSupported(what) => write!(f, "Ocean cannot do this yet: {what}"),
        }
    }
}

impl std::error::Error for WriterError {}

impl WriterError {
    pub fn from_sqlite(err: rusqlite::Error) -> Self {
        match &err {
            rusqlite::Error::SqliteFailure(ffi, _)
                if ffi.code == ErrorCode::DatabaseBusy || ffi.code == ErrorCode::DatabaseLocked =>
            {
                Self::Busy(err.to_string())
            }
            rusqlite::Error::SqliteFailure(ffi, _)
                if ffi.code == ErrorCode::DiskFull || ffi.code == ErrorCode::CannotOpen =>
            {
                Self::Full(err.to_string())
            }
            _ => Self::Sqlite(err.to_string()),
        }
    }
}

type PlanFn = Box<dyn FnOnce(&Connection) -> Result<CommitCommandPlan, WriterError> + Send>;
type RejectFn = Box<dyn FnOnce(&Connection) -> Result<CommandReceipt, WriterError> + Send>;
type StatementFn = Box<dyn FnOnce(&Connection) -> rusqlite::Result<()> + Send>;

enum WriterJob {
    Statement {
        job: StatementFn,
        reply: mpsc::Sender<Result<(), WriterError>>,
    },
    CommitPlanned {
        command_id: String,
        planner: PlanFn,
        reply: mpsc::Sender<Result<CommitOutcome, WriterError>>,
    },
    CommitRejected {
        rejector: RejectFn,
        reply: mpsc::Sender<Result<CommandReceipt, WriterError>>,
    },
    Write {
        plan: Box<Plan>,
        now_iso: String,
        reply: mpsc::Sender<Result<(), WriterError>>,
    },
    ConfigureMaxPages {
        max_pages: i64,
        reply: mpsc::Sender<Result<i64, WriterError>>,
    },
    ReserveTurnItem {
        thread_id: String,
        item_id: String,
        run_id: Option<String>,
        reply: mpsc::Sender<Result<(), WriterError>>,
    },
    ReserveRunStart {
        thread_id: String,
        item_id: String,
        run_id: String,
        reply: mpsc::Sender<Result<(), WriterError>>,
    },
    ReconcileOutbox {
        now_iso: String,
        reply: mpsc::Sender<Result<(), WriterError>>,
    },
    Run(Box<dyn FnOnce(&Connection) + Send>),
    Shutdown,
}

#[derive(Default)]
struct MetricsState {
    commits_total: u64,
    rollbacks_total: u64,
    replays_total: u64,
}

/// Single-writer handle guaranteeing all orchestration writes execute serially on
/// one SQLite connection inside the process, while holding the `server-owner.sqlite` lock.
#[derive(Clone)]
pub struct WriterHandle {
    tx: mpsc::Sender<WriterJob>,
    notices: broadcast::Sender<CommitNotice>,
}

impl WriterHandle {
    pub fn open(db_path: PathBuf, owner_lock: OwnerLock) -> Result<Self, WriterError> {
        Self::open_internal(db_path, Some(owner_lock))
    }

    /// For the server, whose private root holds the owner lock for longer than
    /// the writer lives.
    pub(crate) fn open_under_held_lock(db_path: PathBuf) -> Result<Self, WriterError> {
        Self::open_internal(db_path, None)
    }

    /// Runs `job` on the writer's connection, between other writes. A job that
    /// begins a transaction ends it.
    pub(crate) fn run<T, F>(&self, job: F) -> Result<T, WriterError>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> T + Send + 'static,
    {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(WriterJob::Run(Box::new(move |conn| {
                let _ = reply_tx.send(job(conn));
            })))
            .map_err(|_| WriterError::ChannelClosed)?;
        reply_rx.recv().map_err(|_| WriterError::ChannelClosed)
    }

    pub fn open_without_owner_lock_for_test(db_path: PathBuf) -> Result<Self, WriterError> {
        Self::open_internal(db_path, None)
    }

    fn open_internal(db_path: PathBuf, owner_lock: Option<OwnerLock>) -> Result<Self, WriterError> {
        let conn = Connection::open(&db_path).map_err(WriterError::from_sqlite)?;
        conn.busy_timeout(std::time::Duration::from_millis(5000))
            .map_err(WriterError::from_sqlite)?;
        conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA foreign_keys = OFF;")
            .map_err(WriterError::from_sqlite)?;

        let (tx, rx) = mpsc::channel::<WriterJob>();
        let (notices, _rx) = broadcast::channel::<CommitNotice>(256);
        let notices_tx = notices.clone();
        let metrics = Arc::new(Mutex::new(MetricsState::default()));

        std::thread::Builder::new()
            .name("ocean-db-writer".to_string())
            .spawn(move || {
                // Keep ownership lock alive for the entire lifetime of the writer thread.
                let _held_lock = owner_lock;
                run_writer_loop(conn, db_path, rx, notices_tx, metrics);
            })
            .map_err(|err| WriterError::Sqlite(err.to_string()))?;

        Ok(Self { tx, notices })
    }

    pub fn subscribe_commits(&self) -> broadcast::Receiver<CommitNotice> {
        self.notices.subscribe()
    }

    pub fn execute_command<F>(
        &self,
        command_id: String,
        planner: F,
    ) -> Result<CommitOutcome, WriterError>
    where
        F: FnOnce(&Connection) -> Result<CommitCommandPlan, WriterError> + Send + 'static,
    {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(WriterJob::CommitPlanned {
                command_id,
                planner: Box::new(planner),
                reply: reply_tx,
            })
            .map_err(|_| WriterError::ChannelClosed)?;
        reply_rx.recv().map_err(|_| WriterError::ChannelClosed)?
    }

    /// Gives a turn item its position before it is first stored, so one that is
    /// held back keeps its place.
    pub fn reserve_turn_item(
        &self,
        thread_id: String,
        item_id: String,
        run_id: Option<String>,
    ) -> Result<(), WriterError> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(WriterJob::ReserveTurnItem {
                thread_id,
                item_id,
                run_id,
                reply: reply_tx,
            })
            .map_err(|_| WriterError::ChannelClosed)?;
        reply_rx.recv().map_err(|_| WriterError::ChannelClosed)?
    }

    /// Gives a turn item the run's unused first position, ahead of its items,
    /// or the next one once that is taken (`run_start`).
    pub fn reserve_run_start(
        &self,
        thread_id: String,
        item_id: String,
        run_id: String,
    ) -> Result<(), WriterError> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(WriterJob::ReserveRunStart {
                thread_id,
                item_id,
                run_id,
                reply: reply_tx,
            })
            .map_err(|_| WriterError::ChannelClosed)?;
        reply_rx.recv().map_err(|_| WriterError::ChannelClosed)?
    }

    /// Settles the effects a dead process left: those bound to it are
    /// cancelled, those safe to repeat are queued again.
    pub fn reconcile_outbox(&self, now_iso: String) -> Result<(), WriterError> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(WriterJob::ReconcileOutbox {
                now_iso,
                reply: reply_tx,
            })
            .map_err(|_| WriterError::ChannelClosed)?;
        reply_rx.recv().map_err(|_| WriterError::ChannelClosed)?
    }

    /// Commits a plan that no command produced, such as provider output.
    pub fn write(&self, plan: Plan, now_iso: String) -> Result<(), WriterError> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(WriterJob::Write {
                plan: Box::new(plan),
                now_iso,
                reply: reply_tx,
            })
            .map_err(|_| WriterError::ChannelClosed)?;
        reply_rx.recv().map_err(|_| WriterError::ChannelClosed)?
    }

    /// A write that is no event, such as an MCP app's note.
    pub fn execute(
        &self,
        job: impl FnOnce(&Connection) -> rusqlite::Result<()> + Send + 'static,
    ) -> Result<(), WriterError> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(WriterJob::Statement {
                job: Box::new(job),
                reply: reply_tx,
            })
            .map_err(|_| WriterError::ChannelClosed)?;
        reply_rx.recv().map_err(|_| WriterError::ChannelClosed)?
    }

    pub fn commit_rejected(&self, receipt: CommandReceipt) -> Result<CommandReceipt, WriterError> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(WriterJob::CommitRejected {
                rejector: Box::new(move |conn| commit_rejected_tx(conn, &receipt)),
                reply: reply_tx,
            })
            .map_err(|_| WriterError::ChannelClosed)?;
        reply_rx.recv().map_err(|_| WriterError::ChannelClosed)?
    }

    pub fn set_max_page_count(&self, max_pages: i64) -> Result<i64, WriterError> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(WriterJob::ConfigureMaxPages {
                max_pages,
                reply: reply_tx,
            })
            .map_err(|_| WriterError::ChannelClosed)?;
        reply_rx.recv().map_err(|_| WriterError::ChannelClosed)?
    }

    pub fn shutdown(&self) {
        let _ = self.tx.send(WriterJob::Shutdown);
    }
}

fn file_size(path: &Path) -> u64 {
    std::fs::metadata(path).map_or(0, |m| m.len())
}

fn wal_path_for(db_path: &Path) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push("-wal");
    PathBuf::from(os)
}

fn run_writer_loop(
    conn: Connection,
    db_path: PathBuf,
    rx: mpsc::Receiver<WriterJob>,
    notices: broadcast::Sender<CommitNotice>,
    metrics: Arc<Mutex<MetricsState>>,
) {
    let wal_path = wal_path_for(&db_path);
    let mut hints = PromptHints::default();
    while let Ok(job) = rx.recv() {
        match job {
            WriterJob::Shutdown => break,
            WriterJob::Run(job) => {
                job(&conn);
                // A job that failed half way leaves nothing behind.
                if !conn.is_autocommit() {
                    let _ = conn.execute_batch("ROLLBACK;");
                }
            }
            WriterJob::ConfigureMaxPages { max_pages, reply } => {
                let res = conn
                    .query_row(&format!("PRAGMA max_page_count = {max_pages}"), [], |r| {
                        r.get::<_, i64>(0)
                    })
                    .map_err(WriterError::from_sqlite);
                let _ = reply.send(res);
            }
            WriterJob::Write {
                plan,
                now_iso,
                reply,
            } => {
                let res = write_tx(&conn, &mut hints, &plan, &now_iso).map(|stored| {
                    let mut thread_ids: Vec<String> = Vec::new();
                    for event in &stored {
                        if !thread_ids.contains(&event.event.thread_id) {
                            thread_ids.push(event.event.thread_id.clone());
                        }
                    }
                    if let Some(last) = stored.last() {
                        let _ = notices.send(CommitNotice {
                            sequence: last.sequence,
                            thread_ids,
                            events: stored.clone(),
                        });
                    }
                });
                let _ = reply.send(res);
            }
            WriterJob::ReserveRunStart {
                thread_id,
                item_id,
                run_id,
                reply,
            } => {
                // An item carried over from an earlier run moves to this one.
                let moved = conn.execute(
                    "WITH bounds AS (
                       SELECT ordinal * 1000000 AS base
                       FROM orchestration_v2_projection_runs
                       WHERE thread_id = ?1 AND run_id = ?3
                     )
                     UPDATE orchestration_v2_turn_item_positions SET ordinal = (
                       CASE WHEN EXISTS(
                         SELECT 1 FROM orchestration_v2_turn_item_positions
                         WHERE thread_id = ?1 AND ordinal = (SELECT base FROM bounds)
                       ) THEN (
                         SELECT MAX(ordinal) + 1 FROM orchestration_v2_turn_item_positions
                         WHERE thread_id = ?1 AND ordinal BETWEEN (SELECT base FROM bounds)
                           AND (SELECT base + 999999 FROM bounds)
                       ) ELSE (SELECT base FROM bounds) END
                     )
                     WHERE thread_id = ?1 AND turn_item_id = ?2 AND ordinal NOT BETWEEN
                       (SELECT base FROM bounds) AND (SELECT base + 999999 FROM bounds)",
                    params![thread_id, item_id, run_id],
                );
                let res = moved
                    .and_then(|_| {
                        conn.execute(
                            "WITH bounds AS (
                           SELECT ordinal * 1000000 AS base
                           FROM orchestration_v2_projection_runs
                           WHERE thread_id = ?1 AND run_id = ?3
                         )
                         INSERT INTO orchestration_v2_turn_item_positions
                           (thread_id, turn_item_id, ordinal)
                         SELECT ?1, ?2, (
                           CASE WHEN EXISTS(
                             SELECT 1 FROM orchestration_v2_turn_item_positions
                             WHERE thread_id = ?1 AND ordinal = (SELECT base FROM bounds)
                           ) THEN (
                             SELECT MAX(ordinal) + 1 FROM orchestration_v2_turn_item_positions
                             WHERE thread_id = ?1 AND ordinal BETWEEN (SELECT base FROM bounds)
                               AND (SELECT base + 999999 FROM bounds)
                           ) ELSE (SELECT base FROM bounds) END
                         )
                         WHERE NOT EXISTS (
                           SELECT 1 FROM orchestration_v2_turn_item_positions
                           WHERE thread_id = ?1 AND turn_item_id = ?2
                         )",
                            params![thread_id, item_id, run_id],
                        )
                    })
                    .map(|_| ())
                    .map_err(WriterError::from_sqlite);
                let _ = reply.send(res);
            }
            WriterJob::ReserveTurnItem {
                thread_id,
                item_id,
                run_id,
                reply,
            } => {
                // The position store takes the same numbers for a first write.
                let event = PendingEvent {
                    event_id: String::new(),
                    thread_id: thread_id.clone(),
                    event_type: "turn-item.updated".to_string(),
                    occurred_at: String::new(),
                    payload: json!({ "threadId": thread_id, "id": item_id, "runId": run_id }),
                    run_id,
                    node_id: None,
                    driver: None,
                    provider_instance_id: None,
                    raw_event_id: None,
                    cleanup: None,
                };
                let res = positioned(&conn, &event, &HashMap::new(), false, None)
                    .map(|_| ())
                    .map_err(WriterError::from_sqlite);
                let _ = reply.send(res);
            }
            WriterJob::ReconcileOutbox { now_iso, reply } => {
                let _ =
                    reply.send(reconcile_outbox(&conn, &now_iso).map_err(WriterError::from_sqlite));
            }
            WriterJob::Statement { job, reply } => {
                let _ = reply.send(job(&conn).map_err(WriterError::from_sqlite));
            }
            WriterJob::CommitRejected { rejector, reply } => {
                let _ = reply.send(rejector(&conn));
            }
            WriterJob::CommitPlanned {
                command_id,
                planner,
                reply,
            } => {
                let res = run_atomic_command(
                    &conn,
                    &mut hints,
                    &db_path,
                    &wal_path,
                    &command_id,
                    planner,
                    &metrics,
                );
                if let Ok(outcome) = &res
                    && outcome.committed
                    && !outcome.stored_events.is_empty()
                {
                    let mut thread_ids: Vec<String> = Vec::new();
                    let mut seen: HashSet<String> = HashSet::new();
                    for stored in &outcome.stored_events {
                        if seen.insert(stored.event.thread_id.clone()) {
                            thread_ids.push(stored.event.thread_id.clone());
                        }
                    }
                    // Notify subscribers strictly AFTER COMMIT returned Ok.
                    let _ = notices.send(CommitNotice {
                        sequence: outcome.receipt.result_sequence,
                        thread_ids,
                        events: outcome.stored_events.clone(),
                    });
                }
                let _ = reply.send(res);
            }
        }
    }
}

fn run_atomic_command(
    conn: &Connection,
    hints: &mut PromptHints,
    db_path: &Path,
    wal_path: &Path,
    command_id: &str,
    planner: PlanFn,
    metrics: &Arc<Mutex<MetricsState>>,
) -> Result<CommitOutcome, WriterError> {
    let started = Instant::now();
    let wal_before = file_size(wal_path);
    let db_before = file_size(db_path);

    conn.execute_batch("BEGIN IMMEDIATE;")
        .map_err(WriterError::from_sqlite)?;

    // Idempotency check inside the write transaction before running the planner.
    if let Some(existing) = read_receipt(conn, command_id).map_err(|err| {
        let _ = conn.execute_batch("ROLLBACK;");
        WriterError::from_sqlite(err)
    })? {
        let _ = conn.execute_batch("ROLLBACK;");
        let stats = record_metric(
            metrics,
            wal_before,
            wal_path,
            db_before,
            db_path,
            started,
            MetricKind::Replay,
        );
        return Ok(CommitOutcome {
            receipt: existing,
            stored_events: Vec::new(),
            committed: false,
            replayed: true,
            cancelled_effect_count: 0,
            stats,
        });
    }

    let plan = match planner(conn) {
        Ok(plan) => plan,
        Err(err) => {
            let _ = conn.execute_batch("ROLLBACK;");
            record_metric(
                metrics,
                wal_before,
                wal_path,
                db_before,
                db_path,
                started,
                MetricKind::Rollback,
            );
            return Err(err);
        }
    };

    if plan.fault_point == Some(WriteFaultPoint::BeforeBegin) {
        let _ = conn.execute_batch("ROLLBACK;");
        record_metric(
            metrics,
            wal_before,
            wal_path,
            db_before,
            db_path,
            started,
            MetricKind::Rollback,
        );
        return Err(WriterError::FaultInjected(WriteFaultPoint::BeforeBegin));
    }

    let tx_result = apply_plan_in_tx(conn, hints, &plan);
    let (stored_events, receipt, cancelled_count) = match tx_result {
        Ok(ok) => ok,
        Err(err) => {
            let _ = conn.execute_batch("ROLLBACK;");
            record_metric(
                metrics,
                wal_before,
                wal_path,
                db_before,
                db_path,
                started,
                MetricKind::Rollback,
            );
            return Err(err);
        }
    };

    if plan.fault_point == Some(WriteFaultPoint::AfterEventsBeforeCommit) {
        let _ = conn.execute_batch("ROLLBACK;");
        record_metric(
            metrics,
            wal_before,
            wal_path,
            db_before,
            db_path,
            started,
            MetricKind::Rollback,
        );
        return Err(WriterError::FaultInjected(
            WriteFaultPoint::AfterEventsBeforeCommit,
        ));
    }

    if let Err(err) = conn.execute_batch("COMMIT;") {
        let _ = conn.execute_batch("ROLLBACK;");
        record_metric(
            metrics,
            wal_before,
            wal_path,
            db_before,
            db_path,
            started,
            MetricKind::Rollback,
        );
        return Err(WriterError::from_sqlite(err));
    }

    let stats = record_metric(
        metrics,
        wal_before,
        wal_path,
        db_before,
        db_path,
        started,
        MetricKind::Commit,
    );
    if plan.fault_point == Some(WriteFaultPoint::AfterCommit) {
        return Err(WriterError::FaultInjected(WriteFaultPoint::AfterCommit));
    }

    Ok(CommitOutcome {
        receipt,
        stored_events,
        committed: true,
        replayed: false,
        cancelled_effect_count: cancelled_count,
        stats,
    })
}

enum MetricKind {
    Commit,
    Rollback,
    Replay,
}

fn record_metric(
    metrics: &Arc<Mutex<MetricsState>>,
    wal_before: u64,
    wal_path: &Path,
    db_before: u64,
    db_path: &Path,
    started: Instant,
    kind: MetricKind,
) -> CommandDiskStats {
    let wal_after = file_size(wal_path);
    let db_after = file_size(db_path);
    let (commits_total, rollbacks_total, replays_total) = match metrics.lock() {
        Ok(mut m) => {
            match kind {
                MetricKind::Commit => m.commits_total += 1,
                MetricKind::Rollback => m.rollbacks_total += 1,
                MetricKind::Replay => m.replays_total += 1,
            }
            (m.commits_total, m.rollbacks_total, m.replays_total)
        }
        Err(_) => (0, 0, 0),
    };
    CommandDiskStats {
        wal_bytes_before: wal_before,
        wal_bytes_after: wal_after,
        db_bytes_before: db_before,
        db_bytes_after: db_after,
        commits_total,
        rollbacks_total,
        replays_total,
        elapsed_us: started.elapsed().as_micros() as u64,
    }
}

fn commit_rejected_tx(
    conn: &Connection,
    receipt: &CommandReceipt,
) -> Result<CommandReceipt, WriterError> {
    conn.execute_batch("BEGIN IMMEDIATE;")
        .map_err(WriterError::from_sqlite)?;
    if let Some(existing) = read_receipt(conn, &receipt.command_id).map_err(|err| {
        let _ = conn.execute_batch("ROLLBACK;");
        WriterError::from_sqlite(err)
    })? {
        let _ = conn.execute_batch("ROLLBACK;");
        return Ok(existing);
    }
    let latest_seq: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(sequence), 0) FROM orchestration_events
             WHERE aggregate_kind = 'thread' AND stream_id = ?1",
            params![receipt.thread_id],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let mut stored = receipt.clone();
    stored.result_sequence = latest_seq;
    stored.status = "rejected".to_string();
    insert_receipt(conn, &stored).map_err(|err| {
        let _ = conn.execute_batch("ROLLBACK;");
        WriterError::from_sqlite(err)
    })?;
    conn.execute_batch("COMMIT;").map_err(|err| {
        let _ = conn.execute_batch("ROLLBACK;");
        WriterError::from_sqlite(err)
    })?;
    Ok(stored)
}

/// No reader takes a record with an empty id: the client cannot show its chat
/// and the Node server does not start. Such an event is not stored, and an
/// empty reference is stored as none.
fn storable(event: &PendingEvent) -> Option<Cow<'_, PendingEvent>> {
    let blank = |value: &Value| value.as_str().is_some_and(|text| text.trim().is_empty());
    if blank(&event.payload["id"]) {
        eprintln!(
            "not storing a {} without an id on thread {}",
            event.event_type, event.thread_id
        );
        return None;
    }
    const REFERENCES: [&str; 6] = [
        "runId",
        "nodeId",
        "providerSessionId",
        "providerThreadId",
        "providerTurnId",
        "activeProviderThreadId",
    ];
    if !REFERENCES.iter().any(|key| blank(&event.payload[*key])) {
        return Some(Cow::Borrowed(event));
    }
    let mut event = event.clone();
    for key in REFERENCES {
        if blank(&event.payload[key]) {
            eprintln!("storing an empty {key} of a {} as none", event.event_type);
            event.payload[key] = Value::Null;
        }
    }
    Some(Cow::Owned(event))
}

fn apply_plan_in_tx(
    conn: &Connection,
    hints: &mut PromptHints,
    plan: &CommitCommandPlan,
) -> Result<(Vec<StoredEvent>, CommandReceipt, usize), WriterError> {
    let mut stored_events = Vec::with_capacity(plan.events.len());
    // A command that stores nothing is numbered by its own thread's last event.
    let mut last_seq: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(sequence), 0) FROM orchestration_events
             WHERE application_event_version = 2 AND aggregate_kind = 'thread'
               AND stream_id = ?1",
            params![plan.thread_id],
            |r| r.get(0),
        )
        .map_err(WriterError::from_sqlite)?;

    let run_ordinals = run_ordinals(&plan.events);
    for event in &plan.events {
        let Some(event) = storable(event) else {
            continue;
        };
        let event = &positioned(
            conn,
            &event,
            &run_ordinals,
            plan.keep_stored_context_usage,
            None,
        )
        .map_err(WriterError::from_sqlite)?;
        let seq = hints
            .insert(conn, Some(&plan.command_id), event)
            .map_err(WriterError::from_sqlite)?;
        last_seq = seq;
        let stored = StoredEvent {
            sequence: seq,
            command_id: Some(plan.command_id.clone()),
            event: event.as_ref().clone(),
        };
        apply_event_to_projection(conn, &stored).map_err(WriterError::from_sqlite)?;
        stored_events.push(stored);
    }

    if !stored_events.is_empty() {
        record_projected_sequence(conn, last_seq, &plan.accepted_at)
            .map_err(WriterError::from_sqlite)?;
    }

    let mut cancelled_count = 0usize;
    if let Some(cancel) = &plan.cancel_unsettled_effects {
        cancelled_count = cancel_unsettled_effects_in_tx(conn, cancel, &plan.accepted_at)
            .map_err(WriterError::from_sqlite)?;
    }

    for effect in &plan.effects {
        insert_effect(conn, effect, &plan.accepted_at).map_err(WriterError::from_sqlite)?;
    }

    let receipt = CommandReceipt {
        command_id: plan.command_id.clone(),
        thread_id: plan.thread_id.clone(),
        command_type: plan.command_type.clone(),
        accepted_at: plan.accepted_at.clone(),
        result_sequence: last_seq,
        status: "accepted".to_string(),
        error: None,
    };
    insert_receipt(conn, &receipt).map_err(WriterError::from_sqlite)?;

    Ok((stored_events, receipt, cancelled_count))
}

fn write_tx(
    conn: &Connection,
    hints: &mut PromptHints,
    plan: &Plan,
    now_iso: &str,
) -> Result<Vec<StoredEvent>, WriterError> {
    conn.execute_batch("BEGIN IMMEDIATE;")
        .map_err(WriterError::from_sqlite)?;
    let applied = (|| {
        let mut stored_events = Vec::with_capacity(plan.events.len());
        let run_ordinals = run_ordinals(&plan.events);
        for event in &plan.events {
            let Some(event) = storable(event) else {
                continue;
            };
            let event = &positioned(
                conn,
                &event,
                &run_ordinals,
                plan.keep_stored_context_usage,
                plan.move_turn_item_to_end.as_deref(),
            )?;
            let sequence = hints.insert(conn, None, event)?;
            let stored = StoredEvent {
                sequence,
                command_id: None,
                event: event.as_ref().clone(),
            };
            apply_event_to_projection(conn, &stored)?;
            stored_events.push(stored);
        }
        if let Some(last) = stored_events.last() {
            record_projected_sequence(conn, last.sequence, now_iso)?;
        }
        if let Some(cancel) = &plan.cancel_unsettled_effects {
            cancel_unsettled_effects_in_tx(conn, cancel, now_iso)?;
        }
        for effect in &plan.effects {
            insert_effect(conn, effect, now_iso)?;
        }
        conn.execute_batch("COMMIT;")?;
        Ok(stored_events)
    })();
    applied.map_err(|err| {
        let _ = conn.execute_batch("ROLLBACK;");
        WriterError::from_sqlite(err)
    })
}

fn run_ordinals(events: &[PendingEvent]) -> HashMap<String, i64> {
    events
        .iter()
        .filter(|event| matches!(event.event_type.as_str(), "run.created" | "run.updated"))
        .filter_map(|event| {
            Some((
                event.payload.get("id")?.as_str()?.to_string(),
                event.payload.get("ordinal")?.as_i64()?,
            ))
        })
        .collect()
}

/// A turn item's ordinal is its position among its run's items, allocated when
/// it is first committed (`TurnItemPositionStore.ts`).
fn positioned<'a>(
    conn: &Connection,
    event: &'a PendingEvent,
    run_ordinals: &HashMap<String, i64>,
    keep_context_usage: bool,
    move_to_end: Option<&str>,
) -> rusqlite::Result<Cow<'a, PendingEvent>> {
    if event.event_type == "runtime-request.updated" {
        return keeping_recorded_answer(conn, event);
    }
    if event.event_type == "provider-thread.updated"
        && (keep_context_usage || event.run_id.is_some())
    {
        return keeping_newer_context_usage(conn, event, keep_context_usage);
    }
    if event.event_type != "turn-item.updated" {
        return Ok(Cow::Borrowed(event));
    }
    let mut answered = keeping_recorded_question_answer(conn, event)?;
    let item = answered.payload.clone();
    let text = |key: &str| item.get(key).and_then(Value::as_str);
    let (Some(thread_id), Some(item_id)) = (text("threadId"), text("id")) else {
        return Ok(answered);
    };
    let run_id = text("runId");
    let run_ordinal = run_id.and_then(|id| run_ordinals.get(id)).copied();
    // News that belongs to no run goes after the newest run that left the queue.
    let newest_run = run_id.is_none()
        && text("nodeId").is_some()
        && matches!(
            text("type"),
            Some("approval_request" | "user_input_request" | "user_message" | "error")
        );
    let run = match run_ordinal {
        Some(_) => "?3",
        None if newest_run => {
            "(SELECT MAX(ordinal) FROM orchestration_v2_projection_runs
              WHERE thread_id = ?1 AND status <> 'queued')"
        }
        None => {
            "(SELECT ordinal FROM orchestration_v2_projection_runs
              WHERE thread_id = ?1 AND run_id = ?4)"
        }
    };
    let bounds = format!("WITH bounds AS (SELECT {run} * 1000000 AS base)");
    let lo = "(SELECT COALESCE(base,0) FROM bounds)";
    let next = format!(
        "COALESCE((SELECT MAX(ordinal) FROM orchestration_v2_turn_item_positions
           WHERE thread_id = ?1 AND ordinal BETWEEN {lo} AND {lo}+999999), {lo})+1"
    );
    // Binding every number keeps one statement shape per case.
    let values = params![thread_id, item_id, run_ordinal, run_id];
    let keep_existing = text("status") == Some("pending");
    if move_to_end == Some(item_id) {
        conn.execute(
            &format!(
                "{bounds} UPDATE orchestration_v2_turn_item_positions SET ordinal = ({next})
                 WHERE thread_id = ?1 AND turn_item_id = ?2
                   AND ordinal IS NOT (SELECT MAX(ordinal) FROM orchestration_v2_turn_item_positions
                                       WHERE thread_id = ?1
                                         AND ordinal BETWEEN {lo} AND {lo}+999999)
                   AND (?3 IS NULL OR ?3 = ?3) AND (?4 IS NULL OR ?4 = ?4)"
            ),
            values,
        )?;
    } else if !keep_existing && (run_id.is_some() || run_ordinal.is_some()) {
        conn.execute(
            &format!(
                "{bounds} UPDATE orchestration_v2_turn_item_positions SET ordinal = ({next})
                 WHERE thread_id = ?1 AND turn_item_id = ?2
                   AND ordinal NOT BETWEEN (SELECT base FROM bounds)
                                       AND (SELECT base+999999 FROM bounds)
                   AND (?3 IS NULL OR ?3 = ?3) AND (?4 IS NULL OR ?4 = ?4)"
            ),
            values,
        )?;
    }
    conn.execute(
        &format!(
            "{bounds} INSERT INTO orchestration_v2_turn_item_positions(thread_id, turn_item_id, ordinal)
             SELECT ?1, ?2, ({next}) WHERE NOT EXISTS (
               SELECT 1 FROM orchestration_v2_turn_item_positions
               WHERE thread_id = ?1 AND turn_item_id = ?2)
               AND (?3 IS NULL OR ?3 = ?3) AND (?4 IS NULL OR ?4 = ?4)"
        ),
        values,
    )?;
    let ordinal: i64 = conn.query_row(
        "SELECT ordinal FROM orchestration_v2_turn_item_positions
         WHERE thread_id = ?1 AND turn_item_id = ?2",
        params![thread_id, item_id],
        |row| row.get(0),
    )?;
    if item.get("ordinal").and_then(Value::as_i64) != Some(ordinal) {
        answered.to_mut().payload["ordinal"] = json!(ordinal);
    }
    Ok(answered)
}

/// An update that omits a user's answers keeps the recorded ones.
fn keeping_recorded_answer<'a>(
    conn: &Connection,
    event: &'a PendingEvent,
) -> rusqlite::Result<Cow<'a, PendingEvent>> {
    if event.payload.get("kind").and_then(Value::as_str) != Some("user_input")
        || event.payload.get("answers").is_some()
    {
        return Ok(Cow::Borrowed(event));
    }
    let stored: Option<Option<String>> = conn
        .query_row(
            "SELECT json_extract(payload_json, '$.answers')
             FROM orchestration_v2_projection_runtime_requests
             WHERE thread_id = ?1 AND runtime_request_id = ?2",
            params![
                event.thread_id,
                event.payload.get("id").and_then(Value::as_str)
            ],
            |row| row.get(0),
        )
        .optional()?;
    let Some(answers) = stored
        .flatten()
        .and_then(|answers| serde_json::from_str::<Value>(&answers).ok())
    else {
        return Ok(Cow::Borrowed(event));
    };
    let mut kept = event.clone();
    kept.payload["answers"] = answers;
    Ok(Cow::Owned(kept))
}

fn keeping_recorded_question_answer<'a>(
    conn: &Connection,
    event: &'a PendingEvent,
) -> rusqlite::Result<Cow<'a, PendingEvent>> {
    let item = &event.payload;
    if item.get("type").and_then(Value::as_str) != Some("user_input_request")
        || item.get("questionAnswer").is_some()
    {
        return Ok(Cow::Borrowed(event));
    }
    let stored: Option<Option<String>> = conn
        .query_row(
            "SELECT json_extract(payload_json, '$.questionAnswer')
             FROM orchestration_v2_projection_turn_items
             WHERE turn_item_id = ?1 AND thread_id = ?2",
            params![item.get("id").and_then(Value::as_str), event.thread_id],
            |row| row.get(0),
        )
        .optional()?;
    let answer = stored
        .flatten()
        .and_then(|answer| serde_json::from_str::<Value>(&answer).ok());
    match answer {
        Some(answer) if answer.get("requestId") == item.get("requestId") => {
            let mut kept = event.clone();
            kept.payload["questionAnswer"] = answer;
            Ok(Cow::Owned(kept))
        }
        _ => Ok(Cow::Borrowed(event)),
    }
}

/// A run's provider thread snapshot older than the stored one keeps the stored
/// context usage, and its time. With `keep`, the stored usage wins regardless.
fn keeping_newer_context_usage<'a>(
    conn: &Connection,
    event: &'a PendingEvent,
    keep: bool,
) -> rusqlite::Result<Cow<'a, PendingEvent>> {
    let stored: Option<(Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT json_extract(payload_json, '$.contextUsage'),
                    json_extract(payload_json, '$.updatedAt')
             FROM orchestration_v2_projection_provider_threads
             WHERE provider_thread_id = ?1 LIMIT 1",
            params![event.payload.get("id").and_then(Value::as_str)],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let offered = event.payload.get("updatedAt").and_then(Value::as_str);
    let Some((usage, stored_at)) = stored else {
        return Ok(Cow::Borrowed(event));
    };
    // Both are the same fixed-width UTC form, so text order is time order.
    let older = stored_at
        .as_deref()
        .is_some_and(|stored| offered.is_some_and(|offered| stored > offered));
    if !keep && !older {
        return Ok(Cow::Borrowed(event));
    }
    let mut kept = event.clone();
    kept.payload["contextUsage"] = usage
        .and_then(|usage| serde_json::from_str(&usage).ok())
        .unwrap_or(Value::Null);
    if older {
        kept.payload["updatedAt"] = json!(stored_at);
    }
    Ok(Cow::Owned(kept))
}

/// The event that stored each subagent's prompt in full, so later progress
/// events can refer to it (`OrchestrationEventStore.ts`).
#[derive(Default)]
struct PromptHints {
    sequences: HashMap<String, i64>,
    order: VecDeque<String>,
}

impl PromptHints {
    fn key(event: &PendingEvent) -> Option<String> {
        let subagent = event.event_type == "subagent.updated"
            || (event.event_type == "turn-item.updated"
                && event.payload.get("type").and_then(Value::as_str) == Some("subagent"));
        let id = event.payload.get("id").and_then(Value::as_str)?;
        subagent.then(|| format!("{}:{}:{id}", event.thread_id, event.event_type))
    }

    /// The payload to store: the prompt replaced by a reference when the
    /// anchor still holds the same one. Also remembers the anchor for later.
    fn insert(
        &mut self,
        conn: &Connection,
        command_id: Option<&str>,
        event: &PendingEvent,
    ) -> rusqlite::Result<i64> {
        let Some(key) = Self::key(event) else {
            return insert_event(conn, command_id, event);
        };
        let prompt = event.payload.get("prompt").and_then(Value::as_str);
        let mut anchored = None;
        if let Some(&hint) = self.sequences.get(&key) {
            let holds = conn
                .query_row(
                    "SELECT 1 FROM orchestration_events
                     WHERE sequence = ?1 AND aggregate_kind = 'thread' AND stream_id = ?2
                       AND json_type(payload_json, '$.promptSequence') IS NULL
                       AND json_extract(payload_json, '$.prompt') = ?3",
                    params![hint, event.thread_id, prompt],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            if holds {
                anchored = Some(hint);
            }
        }
        let sequence = match anchored {
            Some(hint) => {
                let mut stored = event.clone();
                stored.payload["prompt"] = json!("");
                stored.payload["promptSequence"] = json!(hint);
                insert_event(conn, command_id, &stored)?
            }
            None => insert_event(conn, command_id, event)?,
        };
        if self
            .sequences
            .insert(key.clone(), anchored.unwrap_or(sequence))
            .is_none()
        {
            self.order.push_back(key);
            if self.order.len() > 4096
                && let Some(oldest) = self.order.pop_front()
            {
                self.sequences.remove(&oldest);
            }
        }
        Ok(sequence)
    }
}

fn record_projected_sequence(
    conn: &Connection,
    sequence: i64,
    now_iso: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO orchestration_v2_projection_metadata (
           projection_name, schema_version, last_sequence, updated_at
         ) VALUES ('thread-projections', 2, ?1, ?2)
         ON CONFLICT(projection_name) DO UPDATE SET
           schema_version = excluded.schema_version,
           last_sequence = excluded.last_sequence,
           updated_at = excluded.updated_at",
        params![sequence, now_iso],
    )?;
    Ok(())
}

pub fn read_receipt(
    conn: &Connection,
    command_id: &str,
) -> rusqlite::Result<Option<CommandReceipt>> {
    conn.query_row(
        "SELECT command_id, aggregate_id, command_type, accepted_at, result_sequence, status, error
         FROM orchestration_command_receipts
         WHERE command_id = ?1 AND aggregate_kind = 'thread'
         LIMIT 1",
        params![command_id],
        |row| {
            Ok(CommandReceipt {
                command_id: row.get(0)?,
                thread_id: row.get(1)?,
                command_type: row.get(2)?,
                accepted_at: row.get(3)?,
                result_sequence: row.get(4)?,
                status: row.get(5)?,
                error: row.get(6)?,
            })
        },
    )
    .optional()
}

fn insert_receipt(conn: &Connection, receipt: &CommandReceipt) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO orchestration_command_receipts (
            command_id, aggregate_kind, aggregate_id, accepted_at, result_sequence, status, error, command_type
         ) VALUES (?1, 'thread', ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            receipt.command_id,
            receipt.thread_id,
            receipt.accepted_at,
            receipt.result_sequence,
            receipt.status,
            receipt.error,
            receipt.command_type
        ],
    )?;
    Ok(())
}

fn insert_event(
    conn: &Connection,
    command_id: Option<&str>,
    event: &PendingEvent,
) -> rusqlite::Result<i64> {
    let payload_json = serde_json::to_string(&event.payload).unwrap_or_else(|_| "{}".to_string());
    let metadata_json =
        serde_json::to_string(&event.metadata_json()).unwrap_or_else(|_| "{}".to_string());
    conn.query_row(
        "INSERT INTO orchestration_events (
            event_id, aggregate_kind, stream_id, stream_version, event_type,
            occurred_at, command_id, causation_event_id, correlation_id,
            actor_kind, payload_json, metadata_json, application_event_version
         )
         SELECT
            ?1,
            'thread',
            ?2,
            COALESCE(
                (SELECT MAX(stream_version) + 1
                 FROM orchestration_events
                 WHERE aggregate_kind = 'thread' AND stream_id = ?2),
                0
            ),
            ?3,
            ?4,
            ?5,
            NULL,
            ?5,
            ?6,
            ?7,
            ?8,
            2
         RETURNING sequence",
        params![
            event.event_id,
            event.thread_id,
            event.event_type,
            event.occurred_at,
            command_id,
            event.actor_kind(),
            payload_json,
            metadata_json,
        ],
        |row| row.get(0),
    )
}

fn insert_effect(conn: &Connection, effect: &PendingEffect, now_iso: &str) -> rusqlite::Result<()> {
    let payload_json = serde_json::to_string(&effect.payload).unwrap_or_else(|_| "{}".to_string());
    let available_at = effect.available_at.as_deref().unwrap_or(now_iso);
    conn.execute(
        "INSERT INTO orchestration_v2_effect_outbox (
            effect_id, command_id, thread_id, effect_type, payload_json,
            status, attempt_count, available_at, created_at, updated_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, 'pending', 0, ?6, ?7, ?7)
         ON CONFLICT(effect_id) DO NOTHING",
        params![
            effect.effect_id,
            effect.command_id,
            effect.thread_id,
            effect.effect_type,
            payload_json,
            available_at,
            now_iso
        ],
    )?;
    Ok(())
}

fn reconcile_outbox(conn: &Connection, now_iso: &str) -> rusqlite::Result<()> {
    let quoted = |types: &[&str]| {
        types
            .iter()
            .map(|kind| format!("'{kind}'"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    conn.execute(
        &format!(
            "UPDATE orchestration_v2_effect_outbox
             SET status = 'cancelled', lease_owner = NULL, completed_at = ?1, updated_at = ?1,
                 last_error = 'Cancelled because the server process ended before the effect completed.'
             WHERE status IN ('pending', 'running') AND effect_type IN ({})",
            quoted(&PROCESS_BOUND_EFFECTS)
        ),
        params![now_iso],
    )?;
    conn.execute(
        &format!(
            "UPDATE orchestration_v2_effect_outbox
             SET status = 'pending', lease_owner = NULL, available_at = ?1, updated_at = ?1,
                 last_error = 'Requeued after the previous server process ended.'
             WHERE status = 'running' AND effect_type IN ({})",
            quoted(&REPLAY_SAFE_EFFECTS)
        ),
        params![now_iso],
    )?;
    Ok(())
}

fn cancel_unsettled_effects_in_tx(
    conn: &Connection,
    cancel: &CancelUnsettledEffects,
    now_iso: &str,
) -> rusqlite::Result<usize> {
    if cancel.thread_ids.is_empty() || cancel.effect_types.is_empty() {
        return Ok(0);
    }
    let mut updated = 0usize;
    for thread_id in &cancel.thread_ids {
        for effect_type in &cancel.effect_types {
            updated += conn.execute(
                "UPDATE orchestration_v2_effect_outbox
                 SET status = 'cancelled',
                     lease_owner = NULL,
                     completed_at = ?1,
                     updated_at = ?1,
                     last_error = ?2
                 WHERE thread_id = ?3
                   AND status IN ('pending', 'running')
                   AND effect_type = ?4",
                params![now_iso, cancel.reason, thread_id, effect_type],
            )?;
        }
    }
    Ok(updated)
}

fn apply_event_to_projection(conn: &Connection, stored: &StoredEvent) -> rusqlite::Result<()> {
    let ev = &stored.event;
    match ev.event_type.as_str() {
        "thread.visit-recorded" => {
            let raw: String = conn.query_row(
                "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id = ?1",
                params![ev.thread_id],
                |r| r.get(0),
            )?;
            if let Ok(mut thread) = serde_json::from_str::<Value>(&raw)
                && let Some(obj) = thread.as_object_mut()
            {
                if let Some(last_visited) = ev.payload.get("lastVisitedAt") {
                    obj.insert("lastVisitedAt".to_string(), last_visited.clone());
                }
                if let Some(opens) = ev.payload.get("opens") {
                    obj.insert("opens".to_string(), opens.clone());
                }
                upsert_thread_row(conn, &thread)?;
            }
        }
        "thread.pull-request-link-updated" => apply_pull_request_link(conn, ev)?,
        "thread.created"
        | "thread.archived"
        | "thread.unarchived"
        | "thread.deleted"
        | "thread.settled"
        | "thread.unsettled"
        | "thread.snoozed"
        | "thread.unsnoozed"
        | "thread.auto-settle-set"
        | "thread.pinned"
        | "thread.unpinned"
        | "thread.pin-reordered"
        | "thread.active-reordered"
        | "thread.tags-updated"
        | "thread.tool-overrides-updated"
        | "thread.visited"
        | "thread.marked-unread"
        | "thread.metadata-updated"
        | "thread.pull-request-synced"
        | "thread.issue-synced"
        | "thread.runtime-mode-updated"
        | "thread.interaction-mode-updated"
        | "thread.model-selection-updated"
        | "thread.provider-switched"
        | "thread.guest-share-updated" => {
            if ev.event_type == "thread.settled"
                && ev.payload.get("settledOverride").and_then(Value::as_str) == Some("settled")
                && ev.payload.get("worktreePath").is_some_and(|v| !v.is_null())
                && let Some(settled_at) = ev.payload.get("settledAt").and_then(Value::as_str)
            {
                conn.execute(
                    "INSERT INTO pending_settle_scripts (thread_id, settled_at)
                     SELECT ?1, ?2
                     WHERE NOT EXISTS (
                         SELECT 1 FROM orchestration_v2_projection_threads
                         WHERE thread_id = ?1
                           AND json_extract(payload_json, '$.settledAt') = ?2
                     )
                     ON CONFLICT (thread_id) DO UPDATE SET settled_at = excluded.settled_at",
                    params![ev.thread_id, settled_at],
                )?;
            }
            if ev.event_type == "thread.metadata-updated" {
                let next_wt = ev.payload.get("worktreePath").and_then(Value::as_str);
                conn.execute(
                    "DELETE FROM pending_settle_scripts
                     WHERE thread_id = ?1
                       AND EXISTS (
                           SELECT 1 FROM orchestration_v2_projection_threads
                           WHERE thread_id = ?1
                             AND json_extract(payload_json, '$.worktreePath') IS NOT ?2
                       )",
                    params![ev.thread_id, next_wt],
                )?;
            }
            upsert_thread_row(conn, &ev.payload)?;
            if ev.event_type == "thread.created" {
                record_fork_runs(conn, &ev.payload)?;
            }
        }
        "run.updated" | "run.created" => {
            upsert_run_row(conn, &ev.payload)?;
        }
        "run.background-work-cancelled" => {
            let run_id = ev
                .payload
                .get("runId")
                .and_then(Value::as_str)
                .unwrap_or("");
            let work_json = ev
                .payload
                .get("restartCancelledBackgroundWork")
                .and_then(|v| serde_json::to_string(v).ok())
                .unwrap_or_else(|| "null".to_string());
            conn.execute(
                "UPDATE orchestration_v2_projection_runs
                 SET payload_json = json_set(payload_json, '$.restartCancelledBackgroundWork', json(?1))
                 WHERE run_id = ?2 AND thread_id = ?3",
                params![work_json, run_id, ev.thread_id],
            )?;
        }
        "run.output-submitted" => {
            let run_id = ev
                .payload
                .get("runId")
                .and_then(Value::as_str)
                .unwrap_or("");
            let out_json = ev
                .payload
                .get("output")
                .and_then(|v| serde_json::to_string(v).ok())
                .unwrap_or_else(|| "null".to_string());
            conn.execute(
                "UPDATE orchestration_v2_projection_runs
                 SET payload_json = json_set(payload_json, '$.output', json(?1))
                 WHERE run_id = ?2 AND thread_id = ?3",
                params![out_json, run_id, ev.thread_id],
            )?;
        }
        "run-attempt.updated" | "run-attempt.created" => {
            upsert_attempt_row(conn, &ev.thread_id, &ev.payload)?;
        }
        "node.updated" => {
            upsert_node_row(conn, &ev.payload)?;
        }
        "subagent.updated" => {
            upsert_subagent_row(conn, &ev.payload)?;
        }
        "provider-session.attached" | "provider-session.updated" => {
            upsert_provider_session_row(conn, &ev.thread_id, &ev.payload)?;
            if ev.event_type == "provider-session.attached"
                && let Some(sid) = ev.payload.get("id").and_then(Value::as_str)
            {
                conn.execute(
                    "INSERT OR IGNORE INTO orchestration_v2_projection_provider_session_bindings (
                        provider_session_id, thread_id
                     ) VALUES (?1, ?2)",
                    params![sid, ev.thread_id],
                )?;
            }
        }
        "provider-session.detached" => {
            // Match Node's ProjectionStore: remove the thread binding, keeping the session row intact.
            if let Some(sid) = ev.payload.get("providerSessionId").and_then(Value::as_str) {
                conn.execute(
                    "DELETE FROM orchestration_v2_projection_provider_session_bindings
                     WHERE provider_session_id = ?1 AND thread_id = ?2",
                    params![sid, ev.thread_id],
                )?;
            }
        }
        "provider-thread.updated" => {
            let payload = attributing_background_tasks(conn, ev)?;
            upsert_provider_thread_row(conn, &payload, ev.cleanup == Some(true))?;
        }
        "provider-turn.updated" => {
            upsert_provider_turn_row(conn, &ev.thread_id, &ev.payload)?;
        }
        "runtime-request.updated" => {
            upsert_runtime_request_row(conn, &ev.thread_id, &ev.payload)?;
        }
        "message.updated" => {
            upsert_message_row(conn, &ev.payload)?;
        }
        "plan.updated" => {
            upsert_plan_row(conn, &ev.payload)?;
        }
        "checkpoint-scope.created" => upsert_checkpoint_scope_row(conn, &ev.payload)?,
        "checkpoint.captured" => upsert_checkpoint_row(conn, &ev.payload)?,
        "context-handoff.updated" => upsert_context_handoff_row(conn, &ev.payload)?,
        "context-transfer.created" | "context-transfer.updated" => {
            upsert_context_transfer_row(conn, &ev.payload)?;
        }
        "turn-item.updated" => {
            upsert_turn_item_row(conn, &ev.payload)?;
        }
        _ => {}
    }
    if ev.cleanup != Some(true)
        && !matches!(
            ev.event_type.as_str(),
            "thread.created"
                | "thread.archived"
                | "thread.unarchived"
                | "thread.deleted"
                | "thread.settled"
                | "thread.unsettled"
                | "thread.snoozed"
                | "thread.unsnoozed"
                | "thread.auto-settle-set"
                | "thread.pinned"
                | "thread.unpinned"
                | "thread.pin-reordered"
                | "thread.active-reordered"
                | "thread.tags-updated"
                | "thread.tool-overrides-updated"
                | "thread.visited"
                | "thread.visit-recorded"
                | "thread.marked-unread"
                | "thread.metadata-updated"
                | "thread.pull-request-synced"
                | "thread.issue-synced"
                | "thread.pull-request-link-updated"
                | "thread.runtime-mode-updated"
                | "thread.interaction-mode-updated"
                | "thread.model-selection-updated"
                | "thread.provider-switched"
                | "thread.guest-share-updated"
                | "provider-session.attached"
                | "provider-session.updated"
                | "provider-session.detached"
        )
    {
        conn.execute(
            "UPDATE orchestration_v2_projection_threads
             SET updated_at = ?1,
                 payload_json = json_set(payload_json, '$.updatedAt', ?1)
             WHERE thread_id = ?2",
            params![ev.occurred_at, ev.thread_id],
        )?;
    }
    Ok(())
}

fn field<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(Value::as_str)
}

fn number(payload: &Value, key: &str) -> Option<i64> {
    payload.get(key).and_then(Value::as_i64)
}

fn upsert_checkpoint_scope_row(conn: &Connection, payload: &Value) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO orchestration_v2_projection_checkpoint_scopes (
            scope_id, thread_id, run_id, node_id, provider_thread_id, kind,
            ordinal_within_parent, advances_app_run_count, created_at, payload_json
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT(scope_id) DO UPDATE SET
            thread_id = excluded.thread_id, run_id = excluded.run_id,
            node_id = excluded.node_id, provider_thread_id = excluded.provider_thread_id,
            kind = excluded.kind, ordinal_within_parent = excluded.ordinal_within_parent,
            advances_app_run_count = excluded.advances_app_run_count,
            created_at = excluded.created_at, payload_json = excluded.payload_json",
        params![
            field(payload, "id"),
            field(payload, "threadId"),
            field(payload, "runId"),
            field(payload, "nodeId"),
            field(payload, "providerThreadId"),
            field(payload, "kind"),
            number(payload, "ordinalWithinParent"),
            i64::from(payload.get("advancesAppRunCount") == Some(&Value::Bool(true))),
            field(payload, "createdAt"),
            payload.to_string(),
        ],
    )?;
    Ok(())
}

fn upsert_checkpoint_row(conn: &Connection, payload: &Value) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO orchestration_v2_projection_checkpoints (
            checkpoint_id, thread_id, scope_id, run_id, node_id, ordinal_within_scope,
            app_run_ordinal, status, captured_at, payload_json
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT(checkpoint_id) DO UPDATE SET
            thread_id = excluded.thread_id, scope_id = excluded.scope_id,
            run_id = excluded.run_id, node_id = excluded.node_id,
            ordinal_within_scope = excluded.ordinal_within_scope,
            app_run_ordinal = excluded.app_run_ordinal, status = excluded.status,
            captured_at = excluded.captured_at, payload_json = excluded.payload_json",
        params![
            field(payload, "id"),
            field(payload, "threadId"),
            field(payload, "scopeId"),
            field(payload, "runId"),
            field(payload, "nodeId"),
            number(payload, "ordinalWithinScope"),
            number(payload, "appRunOrdinal"),
            field(payload, "status"),
            field(payload, "capturedAt"),
            payload.to_string(),
        ],
    )?;
    Ok(())
}

fn upsert_context_handoff_row(conn: &Connection, payload: &Value) -> rusqlite::Result<()> {
    let mut record = payload.clone();
    let body_omitted = record
        .as_object_mut()
        .and_then(|object| object.remove("bodyOmitted"))
        == Some(Value::Bool(true));
    let encoded = record.to_string();
    if body_omitted {
        // The stored body is kept; only the record around it changes.
        conn.execute(
            "UPDATE orchestration_v2_projection_context_handoffs
             SET target_run_id = ?1, to_provider_thread_id = ?2, strategy = ?3, status = ?4,
                 updated_at = ?5,
                 payload_json = CASE
                   WHEN json_type(payload_json, '$.history') IS NULL
                     THEN json_set(?6, '$.summaryText', payload_json -> '$.summaryText')
                   ELSE json_set(json_set(?6, '$.summaryText', payload_json -> '$.summaryText'),
                     '$.history', payload_json -> '$.history')
                 END
             WHERE context_handoff_id = ?7 AND thread_id = ?8",
            params![
                field(&record, "targetRunId"),
                field(&record, "toProviderThreadId"),
                field(&record, "strategy"),
                field(&record, "status"),
                field(&record, "updatedAt"),
                encoded,
                field(&record, "id"),
                field(&record, "threadId"),
            ],
        )?;
        return Ok(());
    }
    conn.execute(
        "INSERT INTO orchestration_v2_projection_context_handoffs (
            context_handoff_id, thread_id, target_run_id, to_provider_thread_id, strategy,
            status, updated_at, payload_json
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(context_handoff_id) DO UPDATE SET
            thread_id = excluded.thread_id, target_run_id = excluded.target_run_id,
            to_provider_thread_id = excluded.to_provider_thread_id,
            strategy = excluded.strategy, status = excluded.status,
            updated_at = excluded.updated_at, payload_json = excluded.payload_json",
        params![
            field(&record, "id"),
            field(&record, "threadId"),
            field(&record, "targetRunId"),
            field(&record, "toProviderThreadId"),
            field(&record, "strategy"),
            field(&record, "status"),
            field(&record, "updatedAt"),
            encoded,
        ],
    )?;
    Ok(())
}

fn upsert_context_transfer_row(conn: &Connection, payload: &Value) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO orchestration_v2_projection_context_transfers (
            context_transfer_id, source_thread_id, target_thread_id, target_run_id, type,
            status, updated_at, payload_json
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(context_transfer_id) DO UPDATE SET
            source_thread_id = excluded.source_thread_id,
            target_thread_id = excluded.target_thread_id,
            target_run_id = excluded.target_run_id, type = excluded.type,
            status = excluded.status, updated_at = excluded.updated_at,
            payload_json = excluded.payload_json",
        params![
            field(payload, "id"),
            field(payload, "sourceThreadId"),
            field(payload, "targetThreadId"),
            field(payload, "targetRunId"),
            field(payload, "type"),
            field(payload, "status"),
            field(payload, "updatedAt"),
            payload.to_string(),
        ],
    )?;
    Ok(())
}

fn upsert_thread_row(conn: &Connection, payload: &Value) -> rusqlite::Result<()> {
    let thread_id = payload.get("id").and_then(Value::as_str).unwrap_or("");
    let project_id = payload
        .get("projectId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let title = payload.get("title").and_then(Value::as_str).unwrap_or("");
    let instance_id = payload
        .get("providerInstanceId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let runtime_mode = payload
        .get("runtimeMode")
        .and_then(Value::as_str)
        .unwrap_or("full-access");
    let interaction_mode = payload
        .get("interactionMode")
        .and_then(Value::as_str)
        .unwrap_or("default");
    let active_pt = payload
        .get("activeProviderThreadId")
        .and_then(Value::as_str);
    let created_at = payload
        .get("createdAt")
        .and_then(Value::as_str)
        .unwrap_or("1970-01-01T00:00:00.000Z");
    let updated_at = payload
        .get("updatedAt")
        .and_then(Value::as_str)
        .unwrap_or(created_at);
    let archived_at = payload.get("archivedAt").and_then(Value::as_str);
    let deleted_at = payload.get("deletedAt").and_then(Value::as_str);
    let encoded = serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_string());

    conn.execute(
        "INSERT INTO orchestration_v2_projection_threads (
            thread_id, project_id, title, default_provider, provider_instance_id,
            runtime_mode, interaction_mode, active_provider_thread_id,
            created_at, updated_at, archived_at, deleted_at, payload_json
         ) VALUES (?1, ?2, ?3, ?4, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
         ON CONFLICT(thread_id) DO UPDATE SET
            project_id = excluded.project_id,
            title = excluded.title,
            default_provider = excluded.default_provider,
            provider_instance_id = excluded.provider_instance_id,
            runtime_mode = excluded.runtime_mode,
            interaction_mode = excluded.interaction_mode,
            active_provider_thread_id = excluded.active_provider_thread_id,
            created_at = excluded.created_at,
            updated_at = excluded.updated_at,
            archived_at = excluded.archived_at,
            deleted_at = excluded.deleted_at,
            payload_json = excluded.payload_json",
        params![
            thread_id,
            project_id,
            title,
            instance_id,
            runtime_mode,
            interaction_mode,
            active_pt,
            created_at,
            updated_at,
            archived_at,
            deleted_at,
            encoded
        ],
    )?;
    Ok(())
}

/// A change to one pull request link replaces the thread's links of the same
/// pull request. Stored keys are already normalised.
fn apply_pull_request_link(conn: &Connection, ev: &PendingEvent) -> rusqlite::Result<()> {
    let raw: String = conn.query_row(
        "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id = ?1",
        params![ev.thread_id],
        |row| row.get(0),
    )?;
    let Ok(mut thread) = serde_json::from_str::<Value>(&raw) else {
        return Ok(());
    };
    let key = |link: &Value| {
        let part = |name: &str| {
            link[name]
                .as_str()
                .unwrap_or_default()
                .trim()
                .to_lowercase()
        };
        (part("host"), part("repository"), link["number"].as_i64())
    };
    let updated = key(&ev.payload);
    let mut replaced = false;
    let links: Vec<Value> = thread["pullRequests"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|link| {
            if key(&link) != updated {
                return Some(link);
            }
            (!std::mem::replace(&mut replaced, true)).then(|| ev.payload.clone())
        })
        .collect();
    thread["pullRequests"] = Value::Array(links);
    upsert_thread_row(conn, &thread)
}

/// The source runs a fork shows are fixed when it is made; a later rewind of
/// the source does not take them away.
fn record_fork_runs(conn: &Connection, thread: &Value) -> rusqlite::Result<()> {
    let fork = &thread["forkedFrom"];
    if fork["type"] != "run" {
        return Ok(());
    }
    conn.execute(
        "UPDATE orchestration_v2_projection_threads
         SET fork_run_ids_json = (
           SELECT json_group_array(run_id)
           FROM orchestration_v2_projection_runs
           WHERE thread_id = ?2
             AND ordinal <= (
               SELECT ordinal FROM orchestration_v2_projection_runs
               WHERE thread_id = ?2 AND run_id = ?3
             )
             AND status <> 'rolled_back'
         )
         WHERE thread_id = ?1 AND fork_run_ids_json IS NULL",
        params![
            thread["id"].as_str(),
            fork["threadId"].as_str(),
            fork["runId"].as_str()
        ],
    )?;
    Ok(())
}

fn upsert_run_row(conn: &Connection, payload: &Value) -> rusqlite::Result<()> {
    let run_id = payload.get("id").and_then(Value::as_str).unwrap_or("");
    let thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let ordinal = payload.get("ordinal").and_then(Value::as_i64).unwrap_or(0);
    let instance_id = payload
        .get("providerInstanceId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let provider_thread_id = payload.get("providerThreadId").and_then(Value::as_str);
    let status = payload
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("completed");
    let requested_at = payload
        .get("requestedAt")
        .and_then(Value::as_str)
        .unwrap_or("1970-01-01T00:00:00.000Z");
    let completed_at = payload.get("completedAt").and_then(Value::as_str);
    let encoded = serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_string());
    conn.execute(
        "INSERT INTO orchestration_v2_projection_runs (
            run_id, thread_id, ordinal, provider, provider_instance_id,
            provider_thread_id, status, requested_at, completed_at, payload_json
         ) VALUES (?1, ?2, ?3, ?4, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT(run_id) DO UPDATE SET
            thread_id = excluded.thread_id,
            ordinal = excluded.ordinal,
            provider = excluded.provider,
            provider_instance_id = excluded.provider_instance_id,
            provider_thread_id = excluded.provider_thread_id,
            status = excluded.status,
            requested_at = excluded.requested_at,
            completed_at = excluded.completed_at,
            payload_json = CASE
              WHEN json_type(orchestration_v2_projection_runs.payload_json, '$.output') IS NOT NULL
              THEN json_set(
                CASE
                  WHEN json_type(excluded.payload_json, '$.delegatedCompletion') IS NULL
                    AND json_type(orchestration_v2_projection_runs.payload_json, '$.delegatedCompletion') IS NOT NULL
                  THEN json_set(
                    CASE
                      WHEN json_type(excluded.payload_json, '$.restartCancelledBackgroundWork') IS NULL
                        AND json_type(orchestration_v2_projection_runs.payload_json, '$.restartCancelledBackgroundWork') IS NOT NULL
                      THEN json_set(
                        CASE
                          WHEN json_type(excluded.payload_json, '$.explicitQueue') IS NULL
                            AND json_type(orchestration_v2_projection_runs.payload_json, '$.explicitQueue') IS NOT NULL
                          THEN json_set(excluded.payload_json, '$.explicitQueue', orchestration_v2_projection_runs.payload_json -> '$.explicitQueue')
                          ELSE excluded.payload_json
                        END,
                        '$.restartCancelledBackgroundWork', orchestration_v2_projection_runs.payload_json -> '$.restartCancelledBackgroundWork')
                      ELSE CASE
                        WHEN json_type(excluded.payload_json, '$.explicitQueue') IS NULL
                          AND json_type(orchestration_v2_projection_runs.payload_json, '$.explicitQueue') IS NOT NULL
                        THEN json_set(excluded.payload_json, '$.explicitQueue', orchestration_v2_projection_runs.payload_json -> '$.explicitQueue')
                        ELSE excluded.payload_json
                      END
                    END,
                    '$.delegatedCompletion', orchestration_v2_projection_runs.payload_json -> '$.delegatedCompletion')
                  ELSE CASE
                    WHEN json_type(excluded.payload_json, '$.restartCancelledBackgroundWork') IS NULL
                      AND json_type(orchestration_v2_projection_runs.payload_json, '$.restartCancelledBackgroundWork') IS NOT NULL
                    THEN json_set(
                      CASE
                        WHEN json_type(excluded.payload_json, '$.explicitQueue') IS NULL
                          AND json_type(orchestration_v2_projection_runs.payload_json, '$.explicitQueue') IS NOT NULL
                        THEN json_set(excluded.payload_json, '$.explicitQueue', orchestration_v2_projection_runs.payload_json -> '$.explicitQueue')
                        ELSE excluded.payload_json
                      END,
                      '$.restartCancelledBackgroundWork', orchestration_v2_projection_runs.payload_json -> '$.restartCancelledBackgroundWork')
                    ELSE CASE
                      WHEN json_type(excluded.payload_json, '$.explicitQueue') IS NULL
                        AND json_type(orchestration_v2_projection_runs.payload_json, '$.explicitQueue') IS NOT NULL
                      THEN json_set(excluded.payload_json, '$.explicitQueue', orchestration_v2_projection_runs.payload_json -> '$.explicitQueue')
                      ELSE excluded.payload_json
                    END
                  END
                END,
                '$.output', json_extract(orchestration_v2_projection_runs.payload_json, '$.output'))
              ELSE CASE
                WHEN json_type(excluded.payload_json, '$.delegatedCompletion') IS NULL
                  AND json_type(orchestration_v2_projection_runs.payload_json, '$.delegatedCompletion') IS NOT NULL
                THEN json_set(
                  CASE
                    WHEN json_type(excluded.payload_json, '$.restartCancelledBackgroundWork') IS NULL
                      AND json_type(orchestration_v2_projection_runs.payload_json, '$.restartCancelledBackgroundWork') IS NOT NULL
                    THEN json_set(
                      CASE
                        WHEN json_type(excluded.payload_json, '$.explicitQueue') IS NULL
                          AND json_type(orchestration_v2_projection_runs.payload_json, '$.explicitQueue') IS NOT NULL
                        THEN json_set(excluded.payload_json, '$.explicitQueue', orchestration_v2_projection_runs.payload_json -> '$.explicitQueue')
                        ELSE excluded.payload_json
                      END,
                      '$.restartCancelledBackgroundWork', orchestration_v2_projection_runs.payload_json -> '$.restartCancelledBackgroundWork')
                    ELSE CASE
                      WHEN json_type(excluded.payload_json, '$.explicitQueue') IS NULL
                        AND json_type(orchestration_v2_projection_runs.payload_json, '$.explicitQueue') IS NOT NULL
                      THEN json_set(excluded.payload_json, '$.explicitQueue', orchestration_v2_projection_runs.payload_json -> '$.explicitQueue')
                      ELSE excluded.payload_json
                    END
                  END,
                  '$.delegatedCompletion', orchestration_v2_projection_runs.payload_json -> '$.delegatedCompletion')
                ELSE CASE
                  WHEN json_type(excluded.payload_json, '$.restartCancelledBackgroundWork') IS NULL
                    AND json_type(orchestration_v2_projection_runs.payload_json, '$.restartCancelledBackgroundWork') IS NOT NULL
                  THEN json_set(
                    CASE
                      WHEN json_type(excluded.payload_json, '$.explicitQueue') IS NULL
                        AND json_type(orchestration_v2_projection_runs.payload_json, '$.explicitQueue') IS NOT NULL
                      THEN json_set(excluded.payload_json, '$.explicitQueue', orchestration_v2_projection_runs.payload_json -> '$.explicitQueue')
                      ELSE excluded.payload_json
                    END,
                    '$.restartCancelledBackgroundWork', orchestration_v2_projection_runs.payload_json -> '$.restartCancelledBackgroundWork')
                  ELSE CASE
                    WHEN json_type(excluded.payload_json, '$.explicitQueue') IS NULL
                      AND json_type(orchestration_v2_projection_runs.payload_json, '$.explicitQueue') IS NOT NULL
                    THEN json_set(excluded.payload_json, '$.explicitQueue', orchestration_v2_projection_runs.payload_json -> '$.explicitQueue')
                    ELSE excluded.payload_json
                  END
                END
              END
            END",
        params![
            run_id,
            thread_id,
            ordinal,
            instance_id,
            provider_thread_id,
            status,
            requested_at,
            completed_at,
            encoded
        ],
    )?;
    Ok(())
}

fn upsert_attempt_row(conn: &Connection, thread_id: &str, payload: &Value) -> rusqlite::Result<()> {
    let id = payload.get("id").and_then(Value::as_str).unwrap_or("");
    let run_id = payload.get("runId").and_then(Value::as_str).unwrap_or("");
    let attempt_ordinal = payload
        .get("attemptOrdinal")
        .and_then(Value::as_i64)
        .unwrap_or(1);
    let root_node_id = payload.get("rootNodeId").and_then(Value::as_str);
    let instance_id = payload
        .get("providerInstanceId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let provider_thread_id = payload.get("providerThreadId").and_then(Value::as_str);
    let provider_turn_id = payload.get("providerTurnId").and_then(Value::as_str);
    let status = payload
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("cancelled");
    let encoded = serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_string());
    conn.execute(
        "INSERT INTO orchestration_v2_projection_run_attempts (
            attempt_id, thread_id, run_id, attempt_ordinal, root_node_id,
            provider, provider_instance_id, provider_thread_id, provider_turn_id,
            status, payload_json
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT(attempt_id) DO UPDATE SET
            thread_id = excluded.thread_id,
            run_id = excluded.run_id,
            attempt_ordinal = excluded.attempt_ordinal,
            root_node_id = excluded.root_node_id,
            provider = excluded.provider,
            provider_instance_id = excluded.provider_instance_id,
            provider_thread_id = excluded.provider_thread_id,
            provider_turn_id = excluded.provider_turn_id,
            status = excluded.status,
            payload_json = excluded.payload_json",
        params![
            id,
            thread_id,
            run_id,
            attempt_ordinal,
            root_node_id,
            instance_id,
            provider_thread_id,
            provider_turn_id,
            status,
            encoded
        ],
    )?;
    Ok(())
}

fn upsert_node_row(conn: &Connection, payload: &Value) -> rusqlite::Result<()> {
    let id = payload.get("id").and_then(Value::as_str).unwrap_or("");
    let thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let run_id = payload.get("runId").and_then(Value::as_str);
    let parent_node_id = payload.get("parentNodeId").and_then(Value::as_str);
    let root_node_id = payload
        .get("rootNodeId")
        .and_then(Value::as_str)
        .unwrap_or(id);
    let kind = payload
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("root_turn");
    let status = payload
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("cancelled");
    let started_at = payload.get("startedAt").and_then(Value::as_str);
    let completed_at = payload.get("completedAt").and_then(Value::as_str);
    let encoded = serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_string());
    conn.execute(
        "INSERT INTO orchestration_v2_projection_nodes (
            node_id, thread_id, run_id, parent_node_id, root_node_id,
            kind, status, started_at, completed_at, payload_json
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT(node_id) DO UPDATE SET
            thread_id = excluded.thread_id,
            run_id = excluded.run_id,
            parent_node_id = excluded.parent_node_id,
            root_node_id = excluded.root_node_id,
            kind = excluded.kind,
            status = excluded.status,
            provider_thread_id = NULL,
            provider_turn_id = NULL,
            started_at = excluded.started_at,
            completed_at = excluded.completed_at,
            payload_json = excluded.payload_json",
        params![
            id,
            thread_id,
            run_id,
            parent_node_id,
            root_node_id,
            kind,
            status,
            started_at,
            completed_at,
            encoded
        ],
    )?;
    Ok(())
}

fn upsert_subagent_row(conn: &Connection, payload: &Value) -> rusqlite::Result<()> {
    let id = payload.get("id").and_then(Value::as_str).unwrap_or("");
    let thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let run_id = payload.get("runId").and_then(Value::as_str);
    let parent_node_id = payload
        .get("parentNodeId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let driver = payload.get("driver").and_then(Value::as_str).unwrap_or("");
    let instance_id = payload
        .get("providerInstanceId")
        .and_then(Value::as_str)
        .unwrap_or(driver);
    let provider_thread_id = payload.get("providerThreadId").and_then(Value::as_str);
    let child_thread_id = payload.get("childThreadId").and_then(Value::as_str);
    let origin = payload
        .get("origin")
        .and_then(Value::as_str)
        .unwrap_or("provider_native");
    let status = payload
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("running");
    let started_at = payload.get("startedAt").and_then(Value::as_str);
    let completed_at = payload.get("completedAt").and_then(Value::as_str);
    let updated_at = payload
        .get("updatedAt")
        .and_then(Value::as_str)
        .unwrap_or("1970-01-01T00:00:00.000Z");
    let completion_delivery_state = payload
        .get("completionDelivery")
        .and_then(|d| d.get("state"))
        .and_then(Value::as_str);
    let encoded = serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_string());
    conn.execute(
        "INSERT INTO orchestration_v2_projection_subagents (
            subagent_id, thread_id, run_id, parent_node_id, provider, driver,
            provider_instance_id, provider_thread_id, child_thread_id, origin,
            status, started_at, completed_at, updated_at, completion_delivery_state,
            payload_json
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?5, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
         ON CONFLICT(subagent_id) DO UPDATE SET
            thread_id = excluded.thread_id,
            run_id = excluded.run_id,
            parent_node_id = excluded.parent_node_id,
            provider = excluded.provider,
            driver = excluded.driver,
            provider_instance_id = excluded.provider_instance_id,
            provider_thread_id = excluded.provider_thread_id,
            child_thread_id = excluded.child_thread_id,
            origin = excluded.origin,
            status = excluded.status,
            started_at = excluded.started_at,
            completed_at = excluded.completed_at,
            updated_at = excluded.updated_at,
            completion_delivery_state = COALESCE(
              excluded.completion_delivery_state,
              orchestration_v2_projection_subagents.completion_delivery_state
            ),
            payload_json = CASE
              WHEN json_type(excluded.payload_json, '$.completionDelivery') IS NULL
                AND json_type(orchestration_v2_projection_subagents.payload_json, '$.completionDelivery') IS NOT NULL
              THEN json_set(
                excluded.payload_json,
                '$.completionDelivery',
                json_extract(
                  orchestration_v2_projection_subagents.payload_json,
                  '$.completionDelivery'
                )
              )
              ELSE excluded.payload_json
            END",
        params![
            id,
            thread_id,
            run_id,
            parent_node_id,
            instance_id,
            driver,
            provider_thread_id,
            child_thread_id,
            origin,
            status,
            started_at,
            completed_at,
            updated_at,
            completion_delivery_state,
            encoded
        ],
    )?;
    Ok(())
}

fn upsert_provider_session_row(
    conn: &Connection,
    thread_id: &str,
    payload: &Value,
) -> rusqlite::Result<()> {
    let id = payload.get("id").and_then(Value::as_str).unwrap_or("");
    let driver = payload.get("driver").and_then(Value::as_str).unwrap_or("");
    let instance_id = payload
        .get("providerInstanceId")
        .and_then(Value::as_str)
        .unwrap_or(driver);
    let status = payload
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("ready");
    let updated_at = payload
        .get("updatedAt")
        .and_then(Value::as_str)
        .unwrap_or("1970-01-01T00:00:00.000Z");
    let encoded = serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_string());
    conn.execute(
        "INSERT INTO orchestration_v2_projection_provider_sessions (
            provider_session_id, thread_id, provider, driver, provider_instance_id,
            status, updated_at, payload_json
         ) VALUES (?1, ?2, ?3, ?4, ?3, ?5, ?6, ?7)
         ON CONFLICT(provider_session_id) DO UPDATE SET
            thread_id = excluded.thread_id,
            provider = excluded.provider,
            driver = excluded.driver,
            provider_instance_id = excluded.provider_instance_id,
            status = excluded.status,
            updated_at = excluded.updated_at,
            payload_json = excluded.payload_json",
        params![
            id,
            thread_id,
            instance_id,
            driver,
            status,
            updated_at,
            encoded
        ],
    )?;
    Ok(())
}

fn is_queued_provider_thread_placeholder(payload: &Value) -> bool {
    payload.get("status").and_then(Value::as_str) == Some("not_loaded")
        && payload.get("firstRunOrdinal").is_none_or(Value::is_null)
        && payload.get("nativeThreadRef").is_none_or(Value::is_null)
        && payload.get("providerSessionId").is_none_or(Value::is_null)
}

/// Adapters resend whole rosters without runs, so the projected task keeps the
/// run it first appeared under, and a wait on the user the time it was marked.
fn attributing_background_tasks<'a>(
    conn: &Connection,
    event: &'a PendingEvent,
) -> rusqlite::Result<Cow<'a, Value>> {
    let needs_stamp = |task: &Value| {
        task.get("runId").is_none()
            || (task["needsUserAction"] == Value::Bool(true)
                && task.get("needsUserActionAt").is_none())
    };
    let tasks = event.payload["pendingBackgroundTasks"].as_array();
    if !tasks.is_some_and(|tasks| tasks.iter().any(needs_stamp)) {
        return Ok(Cow::Borrowed(&event.payload));
    }
    let previous: Option<String> = conn
        .query_row(
            "SELECT json_extract(payload_json, '$.pendingBackgroundTasks')
             FROM orchestration_v2_projection_provider_threads
             WHERE provider_thread_id = ?1",
            params![event.payload["id"].as_str()],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();
    let previous: Vec<Value> = previous
        .and_then(|tasks| serde_json::from_str(&tasks).ok())
        .unwrap_or_default();
    let mut payload = event.payload.clone();
    for task in payload["pendingBackgroundTasks"]
        .as_array_mut()
        .into_iter()
        .flatten()
    {
        let prior = previous
            .iter()
            .find(|prior| prior["taskId"] == task["taskId"]);
        let owner = task.get("runId").cloned().or_else(|| match prior {
            Some(prior) => prior.get("runId").cloned(),
            None => event.run_id.as_ref().map(|run_id| json!(run_id)),
        });
        let marked = (task["needsUserAction"] == Value::Bool(true)).then(|| {
            task.get("needsUserActionAt")
                .or_else(|| {
                    prior
                        .filter(|prior| prior["needsUserAction"] == Value::Bool(true))
                        .and_then(|prior| prior.get("needsUserActionAt"))
                })
                .cloned()
                .unwrap_or_else(|| json!(event.occurred_at))
        });
        if let Some(object) = task.as_object_mut() {
            if let Some(owner) = owner {
                object.insert("runId".to_string(), owner);
            }
            if let Some(marked) = marked {
                object.insert("needsUserActionAt".to_string(), marked);
            }
        }
    }
    Ok(Cow::Owned(payload))
}

fn upsert_provider_thread_row(
    conn: &Connection,
    payload: &Value,
    cleanup: bool,
) -> rusqlite::Result<()> {
    let id = payload.get("id").and_then(Value::as_str).unwrap_or("");
    let app_thread_id = payload.get("appThreadId").and_then(Value::as_str);
    let owner_node_id = payload.get("ownerNodeId").and_then(Value::as_str);
    let driver = payload.get("driver").and_then(Value::as_str).unwrap_or("");
    let instance_id = payload
        .get("providerInstanceId")
        .and_then(Value::as_str)
        .unwrap_or(driver);
    let provider_session_id = payload.get("providerSessionId").and_then(Value::as_str);
    let status = payload
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("idle");
    let first_run_ordinal = payload.get("firstRunOrdinal").and_then(Value::as_i64);
    let last_run_ordinal = payload.get("lastRunOrdinal").and_then(Value::as_i64);
    let updated_at = payload
        .get("updatedAt")
        .and_then(Value::as_str)
        .unwrap_or("1970-01-01T00:00:00.000Z");
    let encoded = serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_string());
    conn.execute(
        "INSERT INTO orchestration_v2_projection_provider_threads (
            provider_thread_id, thread_id, owner_node_id, provider, driver,
            provider_instance_id, provider_session_id, status,
            first_run_ordinal, last_run_ordinal, updated_at, payload_json
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?4, ?6, ?7, ?8, ?9, ?10, ?11)
         ON CONFLICT(provider_thread_id) DO UPDATE SET
            thread_id = excluded.thread_id,
            owner_node_id = excluded.owner_node_id,
            provider = excluded.provider,
            driver = excluded.driver,
            provider_instance_id = excluded.provider_instance_id,
            provider_session_id = excluded.provider_session_id,
            status = excluded.status,
            first_run_ordinal = excluded.first_run_ordinal,
            last_run_ordinal = excluded.last_run_ordinal,
            updated_at = excluded.updated_at,
            payload_json = excluded.payload_json",
        params![
            id,
            app_thread_id,
            owner_node_id,
            instance_id,
            driver,
            provider_session_id,
            status,
            first_run_ordinal,
            last_run_ordinal,
            updated_at,
            encoded
        ],
    )?;
    if let Some(tid) = app_thread_id
        && !is_queued_provider_thread_placeholder(payload)
    {
        let existing: Option<String> = conn
            .query_row(
                "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id = ?1 LIMIT 1",
                params![tid],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(raw) = existing
            && let Ok(mut thread) = serde_json::from_str::<Value>(&raw)
            && let Some(obj) = thread.as_object_mut()
        {
            obj.insert("activeProviderThreadId".to_string(), json!(id));
            let next_updated = if cleanup {
                obj.get("updatedAt")
                    .and_then(Value::as_str)
                    .unwrap_or(updated_at)
                    .to_string()
            } else {
                updated_at.to_string()
            };
            obj.insert("updatedAt".to_string(), json!(next_updated));
            let updated_json = serde_json::to_string(&thread).unwrap_or(raw);
            conn.execute(
                "UPDATE orchestration_v2_projection_threads
                 SET active_provider_thread_id = ?1, updated_at = ?2, payload_json = ?3
                 WHERE thread_id = ?4",
                params![id, next_updated, updated_json, tid],
            )?;
        }
    }
    Ok(())
}

fn upsert_provider_turn_row(
    conn: &Connection,
    thread_id: &str,
    payload: &Value,
) -> rusqlite::Result<()> {
    let id = payload.get("id").and_then(Value::as_str).unwrap_or("");
    let mut merged = payload.clone();
    let preserve_usage = payload.get("tokenUsage").is_none()
        && !(payload
            .get("nativeTurnRef")
            .and_then(|r| r.get("driver"))
            .and_then(Value::as_str)
            == Some("opencode")
            && payload.get("completedAt").is_some_and(|v| !v.is_null())
            && payload.get("turnTokenUsage").is_some());
    if preserve_usage {
        let prev_json: Option<String> = conn
            .query_row(
                "SELECT payload_json FROM orchestration_v2_projection_provider_turns WHERE provider_turn_id = ?1 LIMIT 1",
                params![id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(raw) = prev_json
            && let Ok(prev) = serde_json::from_str::<Value>(&raw)
            && let Some(tu) = prev.get("tokenUsage")
            && let Some(obj) = merged.as_object_mut()
        {
            obj.insert("tokenUsage".to_string(), tu.clone());
        }
    }
    let provider_thread_id = merged
        .get("providerThreadId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let node_id = merged.get("nodeId").and_then(Value::as_str).unwrap_or("");
    let run_attempt_id = merged.get("runAttemptId").and_then(Value::as_str);
    let ordinal = merged.get("ordinal").and_then(Value::as_i64).unwrap_or(0);
    let status = merged
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("running");
    let started_at = merged.get("startedAt").and_then(Value::as_str);
    let completed_at = merged.get("completedAt").and_then(Value::as_str);
    let encoded = serde_json::to_string(&merged).unwrap_or_else(|_| "{}".to_string());
    conn.execute(
        "INSERT INTO orchestration_v2_projection_provider_turns (
            provider_turn_id, thread_id, provider_thread_id, node_id, run_attempt_id,
            ordinal, status, started_at, completed_at, payload_json
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT(provider_turn_id) DO UPDATE SET
            thread_id = excluded.thread_id,
            provider_thread_id = excluded.provider_thread_id,
            node_id = excluded.node_id,
            run_attempt_id = excluded.run_attempt_id,
            ordinal = excluded.ordinal,
            status = excluded.status,
            started_at = excluded.started_at,
            completed_at = excluded.completed_at,
            payload_json = excluded.payload_json",
        params![
            id,
            thread_id,
            provider_thread_id,
            node_id,
            run_attempt_id,
            ordinal,
            status,
            started_at,
            completed_at,
            encoded
        ],
    )?;
    Ok(())
}

fn upsert_runtime_request_row(
    conn: &Connection,
    thread_id: &str,
    payload: &Value,
) -> rusqlite::Result<()> {
    let id = payload.get("id").and_then(Value::as_str).unwrap_or("");
    let node_id = payload.get("nodeId").and_then(Value::as_str).unwrap_or("");
    let provider_turn_id = payload.get("providerTurnId").and_then(Value::as_str);
    let kind = payload
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("command");
    let status = payload
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("pending");
    let created_at = payload
        .get("createdAt")
        .and_then(Value::as_str)
        .unwrap_or("1970-01-01T00:00:00.000Z");
    let resolved_at = payload.get("resolvedAt").and_then(Value::as_str);
    let encoded = serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_string());
    conn.execute(
        "INSERT INTO orchestration_v2_projection_runtime_requests (
            runtime_request_id, thread_id, node_id, provider_turn_id,
            kind, status, created_at, resolved_at, payload_json
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT(runtime_request_id) DO UPDATE SET
            thread_id = excluded.thread_id,
            node_id = excluded.node_id,
            provider_turn_id = excluded.provider_turn_id,
            kind = excluded.kind,
            status = excluded.status,
            created_at = excluded.created_at,
            resolved_at = excluded.resolved_at,
            payload_json = excluded.payload_json",
        params![
            id,
            thread_id,
            node_id,
            provider_turn_id,
            kind,
            status,
            created_at,
            resolved_at,
            encoded
        ],
    )?;
    Ok(())
}

fn upsert_message_row(conn: &Connection, payload: &Value) -> rusqlite::Result<()> {
    let id = payload.get("id").and_then(Value::as_str).unwrap_or("");
    let thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let run_id = payload.get("runId").and_then(Value::as_str);
    let node_id = payload.get("nodeId").and_then(Value::as_str);
    let role = payload
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or("assistant");
    let streaming = payload
        .get("streaming")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let streaming_int = i64::from(streaming);
    let created_at = payload
        .get("createdAt")
        .and_then(Value::as_str)
        .unwrap_or("1970-01-01T00:00:00.000Z");
    let updated_at = payload
        .get("updatedAt")
        .and_then(Value::as_str)
        .unwrap_or(created_at);
    let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
    let search_text = if streaming {
        None
    } else {
        message_search::readable_search_text(text)
    };
    let cjk = if streaming {
        None
    } else {
        message_search::cjk_search_pairs(search_text.as_deref().unwrap_or(text))
    };
    let encoded = serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_string());
    if streaming {
        let updated = conn.execute(
            "INSERT INTO orchestration_v2_projection_messages (
                message_id, thread_id, run_id, node_id, role, streaming,
                created_at, updated_at, payload_json, search_text, cjk_bigrams
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT(message_id) DO UPDATE SET
                updated_at = excluded.updated_at,
                payload_json = excluded.payload_json
              WHERE thread_id IS excluded.thread_id
                AND run_id IS excluded.run_id
                AND node_id IS excluded.node_id
                AND role IS excluded.role
                AND streaming IS excluded.streaming
                AND created_at IS excluded.created_at
                AND search_text IS excluded.search_text
                AND cjk_bigrams IS excluded.cjk_bigrams",
            params![
                id,
                thread_id,
                run_id,
                node_id,
                role,
                streaming_int,
                created_at,
                updated_at,
                encoded,
                search_text,
                cjk
            ],
        )?;
        if updated > 0 {
            return Ok(());
        }
    }
    conn.execute(
        "INSERT INTO orchestration_v2_projection_messages (
            message_id, thread_id, run_id, node_id, role, streaming,
            created_at, updated_at, payload_json, search_text, cjk_bigrams
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
         ON CONFLICT(message_id) DO UPDATE SET
            thread_id = excluded.thread_id,
            run_id = excluded.run_id,
            node_id = excluded.node_id,
            role = excluded.role,
            streaming = excluded.streaming,
            created_at = excluded.created_at,
            updated_at = excluded.updated_at,
            payload_json = excluded.payload_json,
            search_text = excluded.search_text,
            cjk_bigrams = excluded.cjk_bigrams",
        params![
            id,
            thread_id,
            run_id,
            node_id,
            role,
            streaming_int,
            created_at,
            updated_at,
            encoded,
            search_text,
            cjk
        ],
    )?;
    Ok(())
}

fn upsert_plan_row(conn: &Connection, payload: &Value) -> rusqlite::Result<()> {
    let id = payload.get("id").and_then(Value::as_str).unwrap_or("");
    let thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let run_id = payload.get("runId").and_then(Value::as_str);
    let node_id = payload.get("nodeId").and_then(Value::as_str);
    let kind = payload
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("todo_list");
    let status = payload
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("active");
    let encoded = serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_string());
    conn.execute(
        "INSERT INTO orchestration_v2_projection_plans (
            plan_id, thread_id, run_id, node_id, kind, status, payload_json
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(plan_id) DO UPDATE SET
            thread_id = excluded.thread_id,
            run_id = excluded.run_id,
            node_id = excluded.node_id,
            kind = excluded.kind,
            status = excluded.status,
            payload_json = excluded.payload_json",
        params![id, thread_id, run_id, node_id, kind, status, encoded],
    )?;
    Ok(())
}

fn is_inline_work_output(item_type: &str, payload_json: &str, tool_name: Option<&str>) -> bool {
    if item_type != "dynamic_tool" {
        return false;
    }
    let lower = payload_json.to_ascii_lowercase();
    if lower.contains("htmlrender")
        || lower.contains("oceanmcpapp")
        || lower.contains("\"viewedimagepath\"")
        || lower.contains("sentmessage")
    {
        return true;
    }
    if let Some(name) = tool_name {
        let nl = name.to_ascii_lowercase();
        if nl.ends_with("delegate_task")
            || nl.ends_with("delegate.task")
            || nl.ends_with("send_to_user")
            || nl.ends_with("ocean_widget_set")
            || nl == "execute"
        {
            return true;
        }
    }
    false
}

fn is_work_active(status: &str) -> bool {
    matches!(status, "pending" | "running" | "waiting")
}

fn upsert_turn_item_row(conn: &Connection, payload: &Value) -> rusqlite::Result<()> {
    let id = payload.get("id").and_then(Value::as_str).unwrap_or("");
    let thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let run_id = payload.get("runId").and_then(Value::as_str);
    let node_id = payload.get("nodeId").and_then(Value::as_str);
    let provider_thread_id = payload.get("providerThreadId").and_then(Value::as_str);
    let provider_turn_id = payload.get("providerTurnId").and_then(Value::as_str);
    let parent_item_id = payload.get("parentItemId").and_then(Value::as_str);
    let ordinal = payload.get("ordinal").and_then(Value::as_i64).unwrap_or(0);
    let item_type = payload.get("type").and_then(Value::as_str).unwrap_or("");
    let status = payload
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("completed");
    let updated_at = payload
        .get("updatedAt")
        .and_then(Value::as_str)
        .unwrap_or("1970-01-01T00:00:00.000Z");
    let tool_name = payload.get("toolName").and_then(Value::as_str);
    let encoded = serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_string());
    let inline_work = i64::from(is_inline_work_output(item_type, &encoded, tool_name));
    if is_work_active(status) {
        let updated = conn.execute(
            "INSERT INTO orchestration_v2_projection_turn_items (
                turn_item_id, thread_id, run_id, node_id, provider_thread_id,
                provider_turn_id, parent_item_id, ordinal, type, status,
                updated_at, payload_json, inline_work_output
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT(turn_item_id) DO UPDATE SET
                updated_at = excluded.updated_at,
                payload_json = excluded.payload_json
              WHERE thread_id IS excluded.thread_id
                AND run_id IS excluded.run_id
                AND node_id IS excluded.node_id
                AND provider_thread_id IS excluded.provider_thread_id
                AND provider_turn_id IS excluded.provider_turn_id
                AND parent_item_id IS excluded.parent_item_id
                AND ordinal IS excluded.ordinal
                AND type IS excluded.type
                AND status IS excluded.status
                AND inline_work_output IS excluded.inline_work_output",
            params![
                id,
                thread_id,
                run_id,
                node_id,
                provider_thread_id,
                provider_turn_id,
                parent_item_id,
                ordinal,
                item_type,
                status,
                updated_at,
                encoded,
                inline_work
            ],
        )?;
        if updated > 0 {
            return Ok(());
        }
    }
    conn.execute(
        "INSERT INTO orchestration_v2_projection_turn_items (
            turn_item_id, thread_id, run_id, node_id, provider_thread_id,
            provider_turn_id, parent_item_id, ordinal, type, status,
            updated_at, payload_json, inline_work_output
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
         ON CONFLICT(turn_item_id) DO UPDATE SET
            thread_id = excluded.thread_id,
            run_id = excluded.run_id,
            node_id = excluded.node_id,
            provider_thread_id = excluded.provider_thread_id,
            provider_turn_id = excluded.provider_turn_id,
            parent_item_id = excluded.parent_item_id,
            ordinal = excluded.ordinal,
            type = excluded.type,
            status = excluded.status,
            updated_at = excluded.updated_at,
            payload_json = excluded.payload_json,
            inline_work_output = excluded.inline_work_output",
        params![
            id,
            thread_id,
            run_id,
            node_id,
            provider_thread_id,
            provider_turn_id,
            parent_item_id,
            ordinal,
            item_type,
            status,
            updated_at,
            encoded,
            inline_work
        ],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::UNDO_SNAPSHOT_TABLES;
    use std::path::Path;

    #[test]
    fn no_source_file_deletes_undo_snapshots_automatically()
    -> Result<(), Box<dyn std::error::Error>> {
        let src_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        for entry in std::fs::read_dir(&src_dir)? {
            let path = entry?.path();
            if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let content = std::fs::read_to_string(&path)?.to_ascii_lowercase();
            for table in UNDO_SNAPSHOT_TABLES {
                let needle = format!("delete from {table}");
                assert!(
                    !content.contains(&needle),
                    "Forbidden automatic undo snapshot deletion found in {}: {needle}",
                    path.display()
                );
            }
        }
        Ok(())
    }
}
