//! Runs claimed effects and settles them, ported from `EffectWorker.ts`.
//!
//! What runs an effect is the [`Executor`]. A type the executor does not support
//! is never claimed: it stays pending, holds back its thread's later effects,
//! and [`EffectWorker::waiting`] names the reason.

use std::{
    collections::HashMap,
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};

use rusqlite::{Connection, ErrorCode};
use tokio::sync::{Semaphore, oneshot, watch};

use crate::effect_outbox::{self as outbox, ClaimOptions, DelegateFilter, Effect, Lane};

const DEFAULT_MAX_ATTEMPTS: i64 = 5;
const MAX_RETRY_DELAY_MS: i64 = 30_000;
const DELEGATED_TASKS_STOP_TIMEOUT: Duration = Duration::from_secs(30);
const LOCK_RETRY: Duration = Duration::from_millis(100);
const LIVENESS_POLL: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionError {
    pub message: String,
    /// The run the effect starts no longer exists, so retrying cannot settle it.
    pub cannot_settle_run: bool,
}

pub type Execution = Pin<Box<dyn Future<Output = Result<(), ExecutionError>> + Send>>;

pub trait Executor: Send + Sync + 'static {
    /// Why this server cannot run the type yet, or `None` when it can.
    fn unsupported(&self, effect_type: &str) -> Option<&'static str>;
    fn execute(&self, effect: Effect, will_retry: bool) -> Execution;
}

#[derive(Debug, thiserror::Error)]
pub enum WorkerError {
    #[error("effect database: {0}")]
    Database(#[from] rusqlite::Error),
    #[error("the worker no longer owns the lease of effect {0}")]
    LostLease(String),
}

/// Milliseconds since the Unix epoch. Injected so recovery and backoff can be
/// tested without waiting.
pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

pub fn system_clock() -> Clock {
    Arc::new(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| {
                i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
            })
    })
}

#[derive(Clone, Copy)]
pub struct LaneOptions {
    pub concurrency: usize,
    pub hard_cap: usize,
    /// How long a slot waits for an effect before claiming other work. A hung
    /// effect keeps its running row, which holds back only its own thread.
    pub slot_wait: Duration,
}

pub fn default_lane_options(lane: Lane) -> LaneOptions {
    let (concurrency, hard_cap, seconds) = match lane {
        Lane::Control => (8, 16, 30),
        Lane::Turns => (20, 64, 10),
        Lane::Titles => (3, 3, 30),
        Lane::Housekeeping => (4, 8, 30),
    };
    LaneOptions {
        concurrency,
        hard_cap,
        slot_wait: Duration::from_secs(seconds),
    }
}

struct Inner<E> {
    executor: E,
    database: Mutex<Connection>,
    worker_id: String,
    max_attempts: i64,
    clock: Clock,
    cancellations: Mutex<HashMap<String, watch::Sender<bool>>>,
    /// Counts wake-ups, so one sent between a claim and the wait is not lost.
    available: watch::Sender<u64>,
}

pub struct EffectWorker<E> {
    inner: Arc<Inner<E>>,
}

impl<E> Clone for EffectWorker<E> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

fn is_locked(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(failure, _)
            if matches!(failure.code, ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
    )
}

/// A provider turn that is already over needs no second interrupt.
fn is_settled_interrupt(effect_type: &str, error: &str) -> bool {
    let error = error.to_lowercase();
    effect_type == "provider-turn.interrupt"
        && [
            "is not active",
            "hard teardown is already in progress",
            "treating as already interrupted",
            "treating as already stopped",
        ]
        .iter()
        .any(|text| error.contains(text))
}

fn owns_starting_run(effect: &Effect) -> bool {
    matches!(
        effect.effect_type.as_str(),
        "provider-turn.start" | "provider-turn.restart"
    ) || (effect.effect_type == "provider-session.detach"
        && !effect.payload["handoffRunId"].is_null())
}

impl<E: Executor> EffectWorker<E> {
    pub fn new(
        database: Connection,
        executor: E,
        worker_id: impl Into<String>,
        clock: Clock,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                executor,
                database: Mutex::new(database),
                worker_id: worker_id.into(),
                max_attempts: DEFAULT_MAX_ATTEMPTS,
                clock,
                cancellations: Mutex::new(HashMap::new()),
                available: watch::channel(0).0,
            }),
        }
    }

    pub fn executor(&self) -> &E {
        &self.inner.executor
    }

    fn database<T>(
        &self,
        work: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        let conn = self
            .inner
            .database
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        work(&conn)
    }

    /// Settlements wait out a locked database: an unsettled row blocks its
    /// thread until the server restarts.
    async fn settle<T>(
        &self,
        work: impl Fn(&Connection) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        loop {
            match self.database(&work) {
                Err(error) if is_locked(&error) => tokio::time::sleep(LOCK_RETRY).await,
                result => return result,
            }
        }
    }

    fn unsupported_types(&self) -> Vec<String> {
        outbox::EFFECT_TYPES
            .iter()
            .filter(|(name, _, _)| self.inner.executor.unsupported(name).is_some())
            .map(|(name, _, _)| (*name).to_string())
            .collect()
    }

    fn claim_options(&self, lane: Option<Lane>, delegate_filter: DelegateFilter) -> ClaimOptions {
        ClaimOptions {
            lane,
            delegate_filter,
            exclude_restart_continuations: false,
            unsupported: self.unsupported_types(),
        }
    }

    /// Pending effects this server leaves alone, each with the reason.
    pub fn waiting(&self) -> Result<Vec<(Effect, &'static str)>, WorkerError> {
        let types = self.unsupported_types();
        let effects = self.database(|conn| outbox::pending_of_types(conn, &types))?;
        Ok(effects
            .into_iter()
            .filter_map(|effect| {
                let reason = self.inner.executor.unsupported(&effect.effect_type)?;
                Some((effect, reason))
            })
            .collect())
    }

    fn signal(&self, effect_id: &str) -> watch::Receiver<bool> {
        let mut signals = self
            .inner
            .cancellations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        signals
            .entry(effect_id.to_string())
            .or_insert_with(|| watch::channel(false).0)
            .subscribe()
    }

    fn clear_signal(&self, effect_id: &str) {
        self.inner
            .cancellations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(effect_id);
    }

    /// Interrupts executions of effects the database already cancelled.
    pub fn signal_cancellations(&self, effect_ids: &[String]) {
        let signals = self
            .inner
            .cancellations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for id in effect_ids {
            if let Some(signal) = signals.get(id) {
                signal.send_replace(true);
            }
        }
        drop(signals);
        self.notify_available();
    }

    pub fn notify_available(&self) {
        self.inner
            .available
            .send_modify(|count| *count = count.wrapping_add(1));
    }

    pub fn cancel_unsettled(
        &self,
        thread_ids: &[String],
        effect_types: &[String],
        reason: &str,
    ) -> Result<Vec<String>, WorkerError> {
        let now = (self.inner.clock)();
        let ids = self.database(|conn| {
            outbox::cancel_unsettled(conn, thread_ids, effect_types, reason, now)
        })?;
        self.signal_cancellations(&ids);
        Ok(ids)
    }

    fn was_cancelled(&self, effect_id: &str) -> rusqlite::Result<bool> {
        Ok(self
            .database(|conn| outbox::get(conn, effect_id))?
            .is_some_and(|effect| effect.status == "cancelled"))
    }

    /// Claims and runs one effect. Returns false when nothing was claimable.
    pub async fn run_once(
        &self,
        lane: Option<Lane>,
        delegate_filter: DelegateFilter,
    ) -> Result<bool, WorkerError> {
        let options = self.claim_options(lane, delegate_filter);
        let now = (self.inner.clock)();
        let worker_id = self.inner.worker_id.as_str();
        let claimed = self.database(|conn| outbox::claim_next(conn, worker_id, &options, now))?;
        let Some(effect) = claimed else {
            return Ok(false);
        };
        // Listen before rereading, so a cancel between the claim and here is seen.
        let mut cancelled = self.signal(&effect.effect_id);
        match self.was_cancelled(&effect.effect_id) {
            Ok(true) => {
                self.clear_signal(&effect.effect_id);
                return Ok(true);
            }
            Ok(false) => {}
            Err(error) => {
                self.requeue(&effect, &error.to_string()).await;
                return Err(error.into());
            }
        }

        let will_retry = effect.attempt_count < self.inner.max_attempts;
        let execution = self.inner.executor.execute(effect.clone(), will_retry);
        let bounded = async {
            if effect.effect_type == "delegated-tasks.stop" {
                tokio::time::timeout(DELEGATED_TASKS_STOP_TIMEOUT, execution)
                    .await
                    .unwrap_or_else(|_| {
                        Err(ExecutionError {
                            message: "Timed out after 30s.".to_string(),
                            cannot_settle_run: false,
                        })
                    })
            } else {
                execution.await
            }
        };
        let outcome = tokio::select! {
            biased;
            result = bounded => Some(result),
            _ = cancelled.wait_for(|cancelled| *cancelled) => None,
        };
        self.clear_signal(&effect.effect_id);
        let Some(outcome) = outcome else {
            return Ok(true);
        };

        let updated = match outcome {
            Ok(()) => {
                return match self.succeed(&effect).await {
                    Ok(true) => Ok(true),
                    Ok(false) if self.was_cancelled(&effect.effect_id)? => Ok(true),
                    Ok(false) => Err(WorkerError::LostLease(effect.effect_id)),
                    Err(error) => {
                        self.recover_after_success(&effect, &error.to_string())
                            .await;
                        Err(error.into())
                    }
                };
            }
            Err(error) if is_settled_interrupt(&effect.effect_type, &error.message) => {
                match self.succeed(&effect).await {
                    Ok(updated) => updated,
                    Err(cause) => {
                        self.terminalize(&effect, &cause.to_string()).await;
                        return Err(cause.into());
                    }
                }
            }
            Err(error)
                if effect.attempt_count >= self.inner.max_attempts
                    && (!owns_starting_run(&effect) || error.cannot_settle_run) =>
            {
                let now = (self.inner.clock)();
                let result = self
                    .settle(|conn| {
                        outbox::fail(conn, &effect.effect_id, worker_id, &error.message, now)
                    })
                    .await;
                match result {
                    Ok(updated) => updated,
                    Err(cause) => {
                        self.terminalize(&effect, &cause.to_string()).await;
                        return Err(cause.into());
                    }
                }
            }
            Err(error) => {
                let exponent = u32::try_from((effect.attempt_count - 1).clamp(0, 30)).unwrap_or(0);
                let delay = (100_i64 << exponent).min(MAX_RETRY_DELAY_MS);
                let now = (self.inner.clock)();
                let result = self
                    .settle(|conn| {
                        outbox::retry(
                            conn,
                            &effect.effect_id,
                            worker_id,
                            &error.message,
                            delay,
                            now,
                        )
                    })
                    .await;
                match result {
                    Ok(updated) => updated,
                    Err(cause) => {
                        self.requeue(&effect, &cause.to_string()).await;
                        return Err(cause.into());
                    }
                }
            }
        };
        if !updated {
            if self.was_cancelled(&effect.effect_id)? {
                return Ok(true);
            }
            return Err(WorkerError::LostLease(effect.effect_id));
        }
        self.notify_available();
        Ok(true)
    }

    async fn succeed(&self, effect: &Effect) -> rusqlite::Result<bool> {
        let now = (self.inner.clock)();
        let worker_id = self.inner.worker_id.as_str();
        let updated = self
            .settle(|conn| outbox::succeed(conn, &effect.effect_id, worker_id, now))
            .await?;
        if updated {
            self.notify_available();
        }
        Ok(updated)
    }

    async fn requeue(&self, effect: &Effect, cause: &str) {
        let now = (self.inner.clock)();
        let worker_id = self.inner.worker_id.as_str();
        let error = format!("Worker failed before settling the claimed effect: {cause}");
        let _ = self
            .settle(|conn| outbox::retry(conn, &effect.effect_id, worker_id, &error, 0, now))
            .await;
    }

    async fn terminalize(&self, effect: &Effect, cause: &str) {
        let now = (self.inner.clock)();
        let worker_id = self.inner.worker_id.as_str();
        let error = format!(
            "Worker failed to settle a process-bound effect after execution started: {cause}"
        );
        let _ = self
            .settle(|conn| outbox::fail(conn, &effect.effect_id, worker_id, &error, now))
            .await;
    }

    /// The work ran but could not be recorded: only replay-safe work runs again.
    async fn recover_after_success(&self, effect: &Effect, cause: &str) {
        if outbox::is_replay_safe(&effect.effect_type) {
            self.requeue(effect, cause).await;
        } else {
            self.terminalize(effect, cause).await;
        }
    }

    /// How long to sleep before the lane can have work again.
    fn idle_delay(&self, lane: Lane, delegate_filter: DelegateFilter) -> Duration {
        let options = self.claim_options(Some(lane), delegate_filter);
        let next = self
            .database(|conn| outbox::next_claimable_at(conn, &options))
            .ok()
            .flatten()
            .and_then(|at| crate::time::parse_iso_utc_ms(&at));
        match next {
            None => LIVENESS_POLL,
            Some(at) => {
                let wait = at - (self.inner.clock)();
                let wait = u64::try_from(wait).unwrap_or(0);
                LIVENESS_POLL.min(Duration::from_millis(if wait > 0 { wait } else { 25 }))
            }
        }
    }

    /// Runs one lane until `shutdown` resolves. Each slot claims again once its
    /// effect finished or outlived the slot wait.
    async fn run_lane(&self, lane: Lane, options: LaneOptions) {
        let hard = Arc::new(Semaphore::new(options.hard_cap));
        let mut slots = tokio::task::JoinSet::new();
        for _ in 0..options.concurrency {
            let worker = self.clone();
            let hard = Arc::clone(&hard);
            slots.spawn(async move {
                let mut available = worker.inner.available.subscribe();
                loop {
                    let Ok(permit) = Arc::clone(&hard).acquire_owned().await else {
                        return;
                    };
                    let free = hard.available_permits() + 1;
                    available.borrow_and_update();
                    // The turns lane keeps one place for a person's own turn.
                    let filter = if lane == Lane::Turns && options.hard_cap > 1 && free <= 1 {
                        DelegateFilter::Foreground
                    } else {
                        DelegateFilter::None
                    };
                    let (done, finished) = oneshot::channel();
                    let running = worker.clone();
                    let claim_filter = filter.clone();
                    // Detached on purpose: it settles its own row when it ends.
                    tokio::spawn(async move {
                        let worked = running.run_once(Some(lane), claim_filter).await;
                        drop(permit);
                        let _ = done.send(worked.ok());
                    });
                    match tokio::time::timeout(options.slot_wait, finished).await {
                        // Still running: claim other work.
                        Err(_) | Ok(Ok(Some(true))) => tokio::task::yield_now().await,
                        // A failed claim can leave overdue rows; cool off.
                        Ok(Ok(None)) | Ok(Err(_)) => {
                            tokio::time::sleep(Duration::from_secs(1)).await;
                        }
                        Ok(Ok(Some(false))) => {
                            let delay = worker.idle_delay(lane, filter);
                            let _ = tokio::time::timeout(delay, available.changed()).await;
                        }
                    }
                }
            });
        }
        while slots.join_next().await.is_some() {}
    }

    pub async fn run_daemon(&self) {
        let mut lanes = tokio::task::JoinSet::new();
        for lane in Lane::ALL {
            let worker = self.clone();
            lanes.spawn(async move { worker.run_lane(lane, default_lane_options(lane)).await });
        }
        while lanes.join_next().await.is_some() {}
    }
}
