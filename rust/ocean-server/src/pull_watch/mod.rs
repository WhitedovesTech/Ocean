//! The pull requests linked to threads: their status kept current
//! (`PullRequestSyncReactor.ts`), and a watched one waking its thread on news.

pub mod commands;
mod host;
mod sync;
pub mod wake;
mod watch;
mod watching;

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use rusqlite::Connection;
use serde_json::{Value, json};
use tokio::sync::Notify;

pub use host::{ServerHost, start, state_changed};
pub use watching::WatchError;
pub(crate) use watching::parse_url;

use crate::writer::WriterHandle;

/// Why a read of a pull request's host failed.
#[derive(Debug, Clone, PartialEq)]
pub enum Failed {
    NotFound,
    /// No credential or tool for the host, and what it needs.
    Unavailable(String),
    RateLimited {
        retry_at: Option<i64>,
    },
    /// The host or the way there broke, which a later read may not.
    Transport,
    Other,
}

/// What the watching and syncing read and change.
pub trait Host: Send + Sync + 'static {
    /// `pullRequests.summary`, not the reading held from before unless it is
    /// of a merged one.
    fn summary(&self, reference: &Value) -> Result<Value, Failed>;
    /// The stack a pull request is in, without each layer's details; null when
    /// in none.
    fn stack(&self, reference: &Value) -> Result<Value, Failed>;
    /// Drops what is held about a pull request.
    fn invalidate(&self, reference: &Value);
    /// Has open pull request views read it again too.
    fn refresh_views(&self, reference: &Value);
    /// `pullRequests.detail`, read now or joined to a read in flight.
    fn detail(&self, reference: &Value) -> Result<Value, Failed>;
    /// The remarks and threads, from `cursor` on.
    fn activity(&self, reference: &Value, cursor: Option<&Value>) -> Result<Value, Failed>;
    fn thread_comments(
        &self,
        reference: &Value,
        thread_id: &str,
        cursor: &str,
    ) -> Result<Value, Failed>;
    /// A cheap summary of what a change on the host moves, batched with other
    /// watches'; nothing for one not found.
    fn fingerprint(&self, reference: &Value) -> Result<Option<(String, String)>, Failed>;
    /// The GitHub host and `owner/name` of the project's own checkout.
    fn project_repository(&self, project_id: &str) -> Option<(String, String)>;
    fn dispatch(&self, command: Value) -> Result<(), String>;
}

pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A key's parts as stored links are compared.
pub(crate) fn normalized(host: &str, repository: &str) -> (String, String) {
    (
        host.trim().to_lowercase(),
        crate::repo_identity::canonical_path(&repository.trim().to_lowercase()),
    )
}

/// `threadPullRequestKeyOf`.
pub(crate) fn link_key(link: &Value) -> String {
    let host = link["authority"]
        .as_str()
        .or_else(|| link["host"].as_str())
        .unwrap_or_default();
    let (host, repository) = normalized(host, link["repository"].as_str().unwrap_or_default());
    format!("{host}/{repository}#{}", link["number"])
}

/// A thread's links, without the ones a person dismissed.
pub(crate) fn visible(thread: &Value) -> impl Iterator<Item = &Value> {
    thread["pullRequests"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|link| link["source"] != "stack-dismissed")
}

pub(crate) fn settled(thread: &Value) -> bool {
    thread["settledOverride"] == "settled" || !thread["settledAt"].is_null()
}

/// The threads holding links, oldest change first; only `thread_id`'s when
/// given.
pub(crate) fn threads_with_links(
    conn: &Connection,
    thread_id: Option<&str>,
) -> rusqlite::Result<Vec<Value>> {
    // The filter of the index Node's sweeps walk.
    let sql = "SELECT payload_json FROM orchestration_v2_projection_threads
        WHERE deleted_at IS NULL AND (?1 IS NULL OR thread_id = ?1) AND archived_at IS NULL
          AND (CASE WHEN json_valid(payload_json) THEN json_type(payload_json, '$.pullRequests[0]') END) IS NOT NULL
        ORDER BY updated_at ASC, thread_id ASC";
    let mut statement = conn.prepare(sql)?;
    let rows = statement.query_map([thread_id], |row| row.get::<_, String>(0))?;
    Ok(rows
        .collect::<rusqlite::Result<Vec<_>>>()?
        .iter()
        .filter_map(|text| serde_json::from_str(text).ok())
        .collect())
}

pub(crate) struct Inner {
    pub(crate) writer: WriterHandle,
    pub(crate) host: Box<dyn Host>,
    pub(crate) clock: Clock,
    pub(crate) sync: Mutex<sync::State>,
    /// Wakes the loop for a sweep of the pull requests asked for.
    pub(crate) requested: Notify,
    /// Threads that ran a merge or close command, with the ones already read
    /// for.
    pub(crate) close_commands: Mutex<HashMap<String, HashSet<String>>>,
    pub(crate) watch: watch::State,
    pub(crate) calls: watching::Calls,
}

#[derive(Clone)]
pub struct PullRequests {
    pub(crate) inner: Arc<Inner>,
}

impl PullRequests {
    pub fn new(writer: WriterHandle, host: Box<dyn Host>, clock: Clock) -> Self {
        Self {
            inner: Arc::new(Inner {
                writer,
                host,
                clock,
                sync: Mutex::default(),
                requested: Notify::new(),
                close_commands: Mutex::default(),
                watch: watch::State::default(),
                calls: watching::Calls::default(),
            }),
        }
    }

    pub(crate) fn now(&self) -> i64 {
        (self.inner.clock)()
    }

    pub(crate) fn threads(&self, thread_id: Option<&str>) -> Vec<Value> {
        let thread_id = thread_id.map(String::from);
        let found = self
            .inner
            .writer
            .run(move |conn| threads_with_links(conn, thread_id.as_deref()));
        match found {
            Ok(Ok(threads)) => threads,
            other => {
                eprintln!("could not read linked pull requests: {:?}", other.err());
                Vec::new()
            }
        }
    }

    /// A rerun makes a watch's finished checks stale, so the thread keeps
    /// working until a read sees them run.
    pub fn checks_reran(&self, thread_id: &str) {
        let waiting = self
            .threads(Some(thread_id))
            .iter()
            .any(|thread| visible(thread).any(|link| link["watch"].get("checksPending").is_some()));
        if !waiting {
            return;
        }
        let id = uuid::Uuid::new_v4();
        if let Err(error) = self.inner.host.dispatch(json!({
            "type": "thread.pull-request-watch.checks-reopen",
            "commandId": format!("server:mcp-ci-rerun-checks:{thread_id}:{id}"),
            "threadId": thread_id,
        })) {
            eprintln!("reopening a watch's checks after a rerun failed: {error}");
        }
    }

    /// Reads a pull request again on the next sweep, a merged or closed one
    /// too; a paused host waits until its pause ends.
    pub fn request_sync(&self, key: &Value) {
        if lock(&self.inner.sync).request(link_key(key)) {
            self.inner.requested.notify_one();
        }
    }
}

/// The reference a link is read by.
pub(crate) fn reference(project_id: &Value, link: &Value) -> Value {
    let host = link["authority"]
        .as_str()
        .or_else(|| link["host"].as_str())
        .unwrap_or_default();
    json!({
        "projectId": project_id,
        "host": normalized(host, "").0,
        "repository": link["repository"],
        "number": link["number"],
    })
}
