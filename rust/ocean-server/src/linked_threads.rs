//! Linked-thread SQL queries and live refresh subscriptions for pull requests
//! and issues. Mirrors `apps/server/src/pullRequest/linkedThreads.ts`,
//! `apps/server/src/issue/linkedThreads.ts`, and the refresh stream logic in
//! `PullRequestService.ts`.

use std::{
    collections::HashMap,
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use ocean_orchestrator::PendingEvent;
use rusqlite::Connection;
use serde_json::{Value, json};
use tokio::sync::{Notify, broadcast, broadcast::error::RecvError, watch};

use crate::{state::AppState, storage::Store};

const REFRESH_CHANNEL_CAP: usize = 64;

struct RefreshHub {
    stream_id: String,
    sequence: AtomicU64,
    latest: Mutex<Option<Value>>,
    tx: broadcast::Sender<Value>,
    linked_tx: watch::Sender<u64>,
}

static HUB: LazyLock<RefreshHub> = LazyLock::new(|| {
    let (tx, _) = broadcast::channel(REFRESH_CHANNEL_CAP);
    let (linked_tx, _) = watch::channel(0u64);
    RefreshHub {
        stream_id: uuid::Uuid::new_v4().to_string(),
        sequence: AtomicU64::new(0),
        latest: Mutex::new(None),
        tx,
        linked_tx,
    }
});

pub fn emit_refresh(scope: Option<Value>, reason: Option<&str>) -> u64 {
    let rev = HUB.sequence.fetch_add(1, Ordering::SeqCst) + 1;
    let mut event = json!({
        "revision": rev,
        "streamId": HUB.stream_id,
    });
    if let Some(s) = scope {
        event["scope"] = s;
    }
    if let Some(r) = reason {
        event["reason"] = json!(r);
    }
    if let Ok(mut latest) = HUB.latest.lock() {
        *latest = Some(event.clone());
    }
    let _ = HUB.tx.send(event);
    rev
}

/// How far apart refreshes for reorders are held: a running linked thread can
/// reorder its lists on every event.
const REORDER_SPACING: Duration = Duration::from_secs(10);

fn notify_linked_threads_changed() {
    HUB.linked_tx.send_modify(|n| *n = n.saturating_add(1));
}

#[derive(Debug, PartialEq)]
enum Change {
    Changed,
    /// Activity that can reorder the lists.
    Reordered,
}

/// `makeLinkedThreadsChangeDetector`: how each stored event changes the answers
/// of the linked-thread lists.
#[derive(Default)]
struct Detector {
    views: HashMap<String, Option<String>>,
    /// Last activity of each thread with visible links.
    active_at: HashMap<String, String>,
}

impl Detector {
    fn active(&mut self, thread_id: &str, at: &str) -> Option<Change> {
        let previous = self.active_at.get_mut(thread_id)?;
        (at > previous.as_str()).then(|| {
            *previous = at.to_string();
            Change::Reordered
        })
    }

    fn see(&mut self, event: &PendingEvent) -> Option<Change> {
        let thread_id = event.thread_id.as_str();
        if !event.event_type.starts_with("thread.") {
            // A thread not seen since startup may be linked already.
            if !self.views.contains_key(thread_id) {
                return Some(Change::Reordered);
            }
            return self.active(thread_id, &event.occurred_at);
        }
        let thread = &event.payload;
        thread.get("lineage")?;
        let view = linked_view(thread);
        let known = self.views.contains_key(thread_id) || event.event_type == "thread.created";
        let previous = self.views.get(thread_id).cloned().flatten();
        if event.event_type == "thread.deleted" {
            self.views.remove(thread_id);
        } else {
            self.views.insert(thread_id.to_string(), view.clone());
        }
        if view.is_none() {
            self.active_at.remove(thread_id);
        }
        let updated = thread["updatedAt"].as_str().unwrap_or_default();
        if !known || view != previous {
            if view.is_some() {
                self.active_at
                    .insert(thread_id.to_string(), updated.to_string());
            }
            return Some(Change::Changed);
        }
        self.active(thread_id, updated)
    }
}

/// What the lists show of a thread; nothing when they leave it out.
fn linked_view(thread: &Value) -> Option<String> {
    if !thread["deletedAt"].is_null() || thread["lineage"]["sideChat"] == true {
        return None;
    }
    let issues = thread["issues"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|issue| {
            let part = |name: &str| issue[name].as_str().unwrap_or_default();
            thread_issue_key_of(part("tracker"), part("host"), part("scope"), part("key"))
        });
    let mut keys: Vec<String> = crate::pull_watch::visible(thread)
        .map(crate::pull_watch::link_key)
        .chain(issues)
        .collect();
    if keys.is_empty() {
        return None;
    }
    keys.sort();
    let view = json!([
        keys,
        thread["title"],
        thread["projectId"],
        !thread["archivedAt"].is_null(),
        crate::pull_watch::settled(thread),
    ]);
    Some(view.to_string())
}

/// Tells subscribers to read the linked-thread lists again as threads change.
pub fn start(state: &AppState) {
    let Some(chat) = &state.chat else {
        return;
    };
    let mut commits = chat.writer.subscribe_commits();
    let reordered = Arc::new(Notify::new());
    let waiting = Arc::clone(&reordered);
    tokio::spawn(async move {
        loop {
            waiting.notified().await;
            notify_linked_threads_changed();
            tokio::time::sleep(REORDER_SPACING).await;
        }
    });
    tokio::spawn(async move {
        let mut detector = Detector::default();
        loop {
            match commits.recv().await {
                Ok(notice) => {
                    for stored in &notice.events {
                        match detector.see(&stored.event) {
                            Some(Change::Changed) => notify_linked_threads_changed(),
                            Some(Change::Reordered) => reordered.notify_one(),
                            None => {}
                        }
                    }
                }
                // Some change may be among the missed ones.
                Err(RecvError::Lagged(_)) => notify_linked_threads_changed(),
                Err(RecvError::Closed) => return,
            }
        }
    });
}

pub fn subscribe_refreshes() -> (Option<Value>, broadcast::Receiver<Value>) {
    let rx = HUB.tx.subscribe();
    let initial = HUB.latest.lock().ok().and_then(|g| g.clone());
    (initial, rx)
}

pub fn subscribe_linked_thread_refreshes() -> (u64, watch::Receiver<u64>) {
    let rx = HUB.linked_tx.subscribe();
    let current = *rx.borrow();
    (current, rx)
}

pub fn stream_id() -> &'static str {
    &HUB.stream_id
}

pub fn answer(state: &AppState, tag: &str, payload: &Value) -> Result<Value, Value> {
    match tag {
        "pullRequests.linkedThreads" => list_linked_pr_threads(state, payload),
        "issues.linkedThreads" => list_linked_issue_threads(state, payload),
        "pullRequests.invalidate" => invalidate(state, payload),
        "pullRequests.reportState" => report_state(state, payload),
        _ => Err(json!({
            "_tag": "PullRequestOperationError",
            "operation": tag,
            "detail": "Unknown linked-thread operation."
        })),
    }
}

/// `threadIssueKeyOf` of `packages/contracts/src/issue.ts`.
fn thread_issue_key_of(tracker: &str, host: &str, scope: &str, key: &str) -> String {
    let lower = |part: &str| part.trim().to_lowercase();
    format!(
        "{tracker}\0{}\0{}\0{}",
        lower(host),
        lower(scope),
        lower(key)
    )
}

/// `threadPullRequestKeyOf` for a GitHub repository.
fn pr_key(host: &str, repository: &str, number: i64) -> String {
    let host = host.trim().to_lowercase();
    let path = crate::repo_identity::canonical_path(&repository.trim().to_lowercase());
    format!("{host}/{path}#{number}")
}

/// The host a reference leaves out is its project's.
fn project_host(state: &AppState, project_id: &str) -> Option<String> {
    let store = Store::open(state.db_path.as_deref()?).ok()?;
    let root = store
        .read_projects()
        .ok()?
        .into_iter()
        .find(|project| project["id"] == project_id)?["workspaceRoot"]
        .as_str()?
        .to_string();
    crate::repo_identity::resolve(state, &root).map(|identity| identity.host().to_string())
}

fn list_linked_pr_threads(state: &AppState, payload: &Value) -> Result<Value, Value> {
    let Some(project_id) = payload.get("projectId").and_then(Value::as_str) else {
        return Ok(json!({ "threads": [] }));
    };
    let Some(repository) = payload.get("repository").and_then(Value::as_str) else {
        return Ok(json!({ "threads": [] }));
    };
    let Some(number) = payload.get("number").and_then(Value::as_i64) else {
        return Ok(json!({ "threads": [] }));
    };
    let Some(db_path) = state.db_path.as_deref() else {
        return Ok(json!({ "threads": [] }));
    };
    let host = payload.get("host").and_then(Value::as_str);
    let host = match host {
        Some(host) if repository.contains('/') => host.to_string(),
        _ => match host
            .map(str::to_string)
            .or_else(|| project_host(state, project_id))
        {
            Some(host) => host,
            None => return Ok(json!({ "threads": [] })),
        },
    };
    let target_key = pr_key(&host, repository, number);

    let conn = Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|_| {
        json!({
            "_tag": "PullRequestOperationError",
            "operation": "linkedThreads",
            "detail": "Could not load linked threads."
        })
    })?;

    let mut stmt = conn
        .prepare(
            "SELECT t.thread_id AS id, t.project_id AS projectId, t.title,
                    t.archived_at AS archivedAt,
                    (json_extract(t.payload_json, '$.settledAt') IS NOT NULL
                      OR json_extract(t.payload_json, '$.settledOverride') IS 'settled') AS settled,
                    json_extract(link.value, '$.host') AS host,
                    json_extract(link.value, '$.repository') AS repository,
                    json_extract(link.value, '$.number') AS number,
                    json_extract(link.value, '$.url') AS url,
                    t.updated_at AS updatedAt
             FROM orchestration_v2_projection_threads AS t
             JOIN json_each(t.payload_json, '$.pullRequests') AS link
             WHERE t.deleted_at IS NULL
               AND (CASE WHEN json_valid(t.payload_json)
                    THEN json_type(t.payload_json, '$.pullRequests[0]')
                    END) IS NOT NULL
               AND CASE
                 WHEN json_extract(link.value, '$.number') = ?1
                   AND json_extract(link.value, '$.source') != 'stack-dismissed'
                 THEN json_extract(t.payload_json, '$.lineage.sideChat') IS NOT 1
                 ELSE 0
               END
             ORDER BY updatedAt DESC, id ASC",
        )
        .map_err(|_| {
            json!({
                "_tag": "PullRequestOperationError",
                "operation": "linkedThreads",
                "detail": "Could not load linked threads."
            })
        })?;

    let rows = stmt
        .query_map([number], |row| {
            let id: String = row.get(0)?;
            let project_id: String = row.get(1)?;
            let title: String = row.get(2)?;
            let archived_at: Option<String> = row.get(3)?;
            let settled: i64 = row.get(4)?;
            let row_host: Option<String> = row.get(5)?;
            let row_repo: Option<String> = row.get(6)?;
            let row_number: Option<i64> = row.get(7)?;
            Ok((
                id,
                project_id,
                title,
                archived_at,
                settled,
                row_host,
                row_repo,
                row_number,
            ))
        })
        .map_err(|_| {
            json!({
                "_tag": "PullRequestOperationError",
                "operation": "linkedThreads",
                "detail": "Could not load linked threads."
            })
        })?;

    let mut seen: HashMap<String, Value> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for row in rows.flatten() {
        let (id, pid, title, archived_at, settled, row_host, row_repo, row_num) = row;
        let (Some(rh), Some(rr), Some(rn)) = (row_host, row_repo, row_num) else {
            continue;
        };
        if pr_key(&rh, &rr, rn) != target_key {
            continue;
        }
        if !seen.contains_key(&id) {
            order.push(id.clone());
        }
        seen.insert(
            id.clone(),
            json!({
                "id": id,
                "projectId": pid,
                "title": title,
                "archivedAt": archived_at,
                "settled": settled == 1,
            }),
        );
    }
    let threads: Vec<Value> = order
        .into_iter()
        .filter_map(|id| seen.remove(&id))
        .collect();
    Ok(json!({ "threads": threads }))
}

fn list_linked_issue_threads(state: &AppState, payload: &Value) -> Result<Value, Value> {
    let err = || {
        json!({
            "_tag": "IssueOperationError",
            "operation": "linkedThreads",
            "detail": "Could not load linked threads."
        })
    };
    let tracker = payload
        .get("tracker")
        .and_then(Value::as_str)
        .ok_or_else(err)?;
    let host = payload
        .get("host")
        .and_then(Value::as_str)
        .ok_or_else(err)?;
    let scope = payload
        .get("scope")
        .and_then(Value::as_str)
        .ok_or_else(err)?;
    let key = payload.get("key").and_then(Value::as_str).ok_or_else(err)?;
    let Some(db_path) = state.db_path.as_deref() else {
        return Ok(json!({ "threads": [] }));
    };

    let trimmed_key = key.trim();
    let has_non_ascii = !trimmed_key.is_ascii();
    let lower_key = trimmed_key.to_lowercase();
    let target_key = thread_issue_key_of(tracker, host, scope, key);

    let conn = Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|_| err())?;

    let mut stmt = conn
        .prepare(
            "SELECT t.thread_id AS id, t.project_id AS projectId, t.title,
                    t.archived_at AS archivedAt,
                    (json_extract(t.payload_json, '$.settledAt') IS NOT NULL
                      OR json_extract(t.payload_json, '$.settledOverride') IS 'settled') AS settled,
                    json_extract(link.value, '$.tracker') AS tracker,
                    json_extract(link.value, '$.host') AS host,
                    json_extract(link.value, '$.scope') AS scope,
                    json_extract(link.value, '$.key') AS key,
                    t.updated_at AS updatedAt
             FROM orchestration_v2_projection_threads AS t
             JOIN json_each(t.payload_json, '$.issues') AS link
             WHERE t.deleted_at IS NULL
               AND (CASE WHEN json_valid(t.payload_json)
                    THEN json_type(t.payload_json, '$.issues[0]')
                    END) IS NOT NULL
               AND CASE WHEN ?1 = 1
                   OR lower(json_extract(link.value, '$.key')) = ?2
                 THEN json_extract(t.payload_json, '$.lineage.sideChat') IS NOT 1
                 ELSE 0
               END
             ORDER BY updatedAt DESC, id ASC",
        )
        .map_err(|_| err())?;

    let rows = stmt
        .query_map(
            rusqlite::params![if has_non_ascii { 1i64 } else { 0i64 }, lower_key],
            |row| {
                let id: String = row.get(0)?;
                let project_id: String = row.get(1)?;
                let title: String = row.get(2)?;
                let archived_at: Option<String> = row.get(3)?;
                let settled: i64 = row.get(4)?;
                let rt: Option<String> = row.get(5)?;
                let rh: Option<String> = row.get(6)?;
                let rs: Option<String> = row.get(7)?;
                let rk: Option<String> = row.get(8)?;
                Ok((id, project_id, title, archived_at, settled, rt, rh, rs, rk))
            },
        )
        .map_err(|_| err())?;

    let mut seen: HashMap<String, Value> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for row in rows.flatten() {
        let (id, pid, title, archived_at, settled, rt, rh, rs, rk) = row;
        let (Some(rt), Some(rh), Some(rs), Some(rk)) = (rt, rh, rs, rk) else {
            continue;
        };
        if thread_issue_key_of(&rt, &rh, &rs, &rk) != target_key {
            continue;
        }
        if !seen.contains_key(&id) {
            order.push(id.clone());
        }
        seen.insert(
            id.clone(),
            json!({
                "id": id,
                "projectId": pid,
                "title": title,
                "archivedAt": archived_at,
                "settled": settled == 1,
            }),
        );
    }
    let threads: Vec<Value> = order
        .into_iter()
        .filter_map(|id| seen.remove(&id))
        .collect();
    Ok(json!({ "threads": threads }))
}

/// The reference fields a refresh event carries.
fn refresh_reference(reference: &Value) -> Value {
    let mut out = json!({
        "projectId": reference["projectId"],
        "repository": reference["repository"],
        "number": reference["number"],
    });
    if reference["host"].is_string() {
        out["host"] = reference["host"].clone();
    }
    out
}

/// What a refresh about one pull request of a project tells readers.
pub(crate) fn refresh_scope(project: &crate::pr_projects::Project, number: &Value) -> Value {
    let mut scope = json!({
        "projectId": project.id,
        "repositories": [{"host": project.host, "repository": project.repository}],
        "reference": {
            "projectId": project.id,
            "host": project.host,
            "repository": project.repository,
            "number": number,
        },
    });
    if let Some(holding) = crate::pr_list::projects_holding(&project.host, &project.repository) {
        let mut affected = vec![project.id.clone()];
        for id in holding {
            if !affected.contains(&id) {
                affected.push(id);
            }
        }
        scope["projectIds"] = json!(affected);
    }
    scope
}

fn invalidate(state: &AppState, payload: &Value) -> Result<Value, Value> {
    let reference = &payload["reference"];
    if payload["filesViewedOnly"] == true {
        crate::pr_service::forget_viewed();
        return Ok(Value::Null);
    }
    if reference.is_null() {
        crate::pr_held::forget();
        crate::pr_service::forget(None);
        emit_refresh(None, Some("invalidate"));
        return Ok(Value::Null);
    }
    // Refreshing what a panel shows is harmless on any host.
    let project = crate::pr_projects::require(state, reference)
        .ok()
        .or_else(|| crate::pr_projects::holds(state, reference));
    match &project {
        Some(project) => crate::pr_service::forget(Some(&json!({"host": project.host,
            "repository": project.repository, "number": reference["number"]}))),
        None => crate::pr_service::forget(Some(reference)),
    }
    let scope = match project {
        Some(project) => refresh_scope(&project, &reference["number"]),
        None => json!({
            "projectId": reference["projectId"],
            "reference": refresh_reference(reference),
        }),
    };
    emit_refresh(Some(scope), Some("invalidate"));
    Ok(Value::Null)
}

/// Node records the reported state for its background sync, which reads it
/// from the orchestrator; no refresh goes to the panels.
fn report_state(state: &AppState, payload: &Value) -> Result<Value, Value> {
    let reference = &payload["reference"];
    match crate::pr_projects::require(state, reference) {
        // The report has no effect to refuse, so another host's repository
        // answers as Node does.
        Err(error) if crate::pr_projects::holds(state, reference).is_none() => Err(error),
        Err(_) => Ok(Value::Null),
        Ok(project) => {
            if reported(&project.host, reference, payload) {
                let key = json!({"host": project.host, "repository": reference["repository"],
                                 "number": reference["number"]});
                crate::pull_watch::state_changed(state, &key);
            }
            Ok(Value::Null)
        }
    }
}

/// Whether this report says something the last five minutes' did not.
fn reported(host: &str, reference: &Value, payload: &Value) -> bool {
    type Reported = (Value, Value, std::time::Instant);
    static REPORTS: LazyLock<Mutex<HashMap<String, Reported>>> = LazyLock::new(Mutex::default);
    let scope = pr_key(
        host,
        reference["repository"].as_str().unwrap_or_default(),
        reference["number"].as_i64().unwrap_or_default(),
    );
    let (state, draft) = (payload["state"].clone(), payload["isDraft"].clone());
    let mut reports = REPORTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let repeated = reports.get(&scope).is_some_and(|(held, was, at)| {
        *held == state && *was == draft && at.elapsed().as_secs() < 5 * 60
    });
    if !repeated {
        if reports.len() >= 512 {
            reports.clear();
        }
        reports.insert(scope, (state, draft, std::time::Instant::now()));
    }
    !repeated
}
