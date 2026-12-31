//! Keeping each linked pull request's snapshot and stack current, at the pace
//! `PullRequestSyncReactor.ts` asks the host, and reacting to what agents do.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use serde_json::{Map, Value, json};

use super::{Failed, PullRequests, commands, link_key, lock, reference, settled, visible};
use crate::{schedule, scheduled::iso};

const SLOW_MS: i64 = 15 * 60_000;
/// A pull request nobody has changed for this long is read less often.
pub(crate) const QUIET_AFTER_MS: i64 = 30 * 60_000;
pub(crate) const QUIET_SYNC_MS: i64 = 5 * 60_000;
/// One closed this long ago is rarely reopened, so sweeps stop reading it.
const CLOSED_FINAL_MS: i64 = 24 * 60 * 60_000;
/// A failed read waits a sweep, then twice as long after each failure.
const BACKOFF_MS: i64 = 60_000;
/// Reads in flight at once, wider than one batch so they share batches.
const WIDTH: usize = 100;

#[derive(Default)]
pub(crate) struct State {
    last_synced: HashMap<String, i64>,
    requested: HashSet<String>,
    /// Asked while a sweep ran; the next one takes them.
    pending: HashSet<String>,
    queued: bool,
    retry_stacks: HashSet<String>,
    failed: HashMap<String, (i64, i64)>,
    /// Not found, or on a host this server cannot read; asked on the slow
    /// pace until a read works.
    missing: HashSet<String>,
    /// By project and host, as credentials are a project's own.
    paused: HashMap<String, i64>,
}

impl State {
    /// Whether this request needs a sweep queued.
    pub(crate) fn request(&mut self, key: String) -> bool {
        self.pending.insert(key);
        !std::mem::replace(&mut self.queued, true)
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Scope {
    All,
    Requested,
}

#[derive(Clone)]
struct Entry {
    thread: Value,
    link: Value,
}

fn instant(value: &Value) -> Option<i64> {
    schedule::instant(value.as_str()?, &jiff::tz::TimeZone::UTC)
}

/// A side chat's unwatched copy of its parent's link syncs only while the
/// parent does.
fn active(entry: &Entry, group: &[Entry]) -> bool {
    if settled(&entry.thread) {
        return false;
    }
    let lineage = &entry.thread["lineage"];
    if lineage["sideChat"] != true || entry.link.get("watch").is_some() {
        return true;
    }
    group
        .iter()
        .find(|other| {
            other.thread["id"] == lineage["parentThreadId"]
                && other.link["linkedAt"] == entry.link["linkedAt"]
        })
        .is_none_or(|parent| active(parent, group))
}

fn or_null(value: &Value, key: &str) -> Value {
    value.get(key).cloned().unwrap_or(Value::Null)
}

/// The parts of a summary a link's snapshot keeps.
fn snapshot_of(summary: &Value) -> Map<String, Value> {
    let mut fields = Map::new();
    for key in ["state", "title", "headBranch", "baseBranch", "updatedAt"] {
        fields.insert(key.into(), summary[key].clone());
    }
    fields.insert("isDraft".into(), json!(summary["isDraft"] == true));
    fields.insert("closedAt".into(), or_null(summary, "closedAt"));
    fields.insert("mergedAt".into(), or_null(summary, "mergedAt"));
    for key in [
        "author",
        "additions",
        "deletions",
        "changedFiles",
        "reviewDecision",
        "checksState",
        "mergeability",
        "rebaseRequired",
    ] {
        if let Some(value) = summary.get(key) {
            fields.insert(key.into(), value.clone());
        }
    }
    fields
}

/// GitHub answers `unknown` for a moment after the base moves.
fn with_known_mergeability(
    previous: &Value,
    mut fields: Map<String, Value>,
    provider: &Value,
) -> Map<String, Value> {
    if provider == "github"
        && fields.get("state") == Some(&json!("open"))
        && fields.get("mergeability") == Some(&json!("unknown"))
        && fields.get("updatedAt") == previous.get("updatedAt")
        && previous["state"] == "open"
        && let Some(known) = previous.get("mergeability").filter(|m| *m != "unknown")
    {
        fields.insert("mergeability".into(), known.clone());
    }
    fields
}

/// GitHub Enterprise Cloud rotates the token in an avatar's address.
fn avatar(value: &Value) -> Option<String> {
    let text = value.as_str()?;
    let Ok(mut url) = url::Url::parse(text) else {
        return Some(text.to_string());
    };
    let host = url.host_str().unwrap_or_default();
    if host != "ghe.com" && !host.ends_with(".ghe.com") {
        return Some(text.to_string());
    }
    let kept: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(name, _)| name != "token")
        .map(|(n, v)| (n.into_owned(), v.into_owned()))
        .collect();
    if kept.is_empty() {
        url.set_query(None);
    } else {
        url.query_pairs_mut().clear().extend_pairs(kept);
    }
    Some(url.to_string())
}

fn same_snapshot(left: &Value, right: &Map<String, Value>) -> bool {
    let right = Value::Object(right.clone());
    [
        "state",
        "title",
        "headBranch",
        "baseBranch",
        "isDraft",
        "updatedAt",
        "additions",
        "deletions",
        "changedFiles",
        "mergeability",
        "rebaseRequired",
    ]
    .iter()
    .all(|key| left.get(*key) == right.get(*key))
        && ["closedAt", "mergedAt", "reviewDecision", "checksState"]
            .iter()
            .all(|key| or_null(left, key) == or_null(&right, key))
        && left["author"]["login"] == right["author"]["login"]
        && avatar(&left["author"]["avatarUrl"]) == avatar(&right["author"]["avatarUrl"])
}

fn layers(stack: &Value) -> &[Value] {
    stack["layers"].as_array().map_or(&[], Vec::as_slice)
}

fn same_stack(left: &Value, right: &Value) -> bool {
    if left.is_null() || right.is_null() {
        return left.is_null() == right.is_null();
    }
    ["kind", "id", "number", "url", "base"]
        .iter()
        .all(|key| left.get(*key) == right.get(*key))
        && layers(left).len() == layers(right).len()
        && layers(left).iter().zip(layers(right)).all(|(l, r)| {
            ["number", "headBranch", "state"]
                .iter()
                .all(|key| l[*key] == r[*key])
        })
}

/// Stack ids are unique only within a repository.
fn stack_key(link: &Value, stack: &Value) -> String {
    let key = link_key(link);
    let repository = key.rsplit_once('#').map_or(key.as_str(), |(path, _)| path);
    format!("{repository}#stack:{}", stack["id"])
}

fn same_layer_numbers(left: &Value, right: &Value) -> bool {
    layers(left).len() == layers(right).len()
        && layers(left)
            .iter()
            .zip(layers(right))
            .all(|(l, r)| l["number"] == r["number"])
}

/// The host's address for the pull request, when it differs from the link's.
fn host_url(link: &Value, summary: &Value) -> Option<String> {
    let url = summary["url"].as_str()?;
    (Some(url) != link["url"].as_str()
        && commands::pull_request_url(url).map(|(_, _, number)| json!(number))
            == Some(link["number"].clone()))
    .then(|| url.to_string())
}

/// Another layer of the stack `url` belongs to.
fn sibling_url(url: &str, number: &Value) -> Option<String> {
    let number = number.as_u64().filter(|n| *n >= 1)?;
    let (_, _, found) = commands::pull_request_url(url)?;
    let parsed = url::Url::parse(url).ok()?;
    let below = format!("/pull/{found}");
    let path = parsed.path();
    let base = &path[..path.find(&below)?];
    Some(format!(
        "{}{base}/pull/{number}",
        parsed.origin().ascii_serialization()
    ))
}

fn pause_key(entry: &Entry) -> String {
    let reference = reference(&entry.thread["projectId"], &entry.link);
    format!("{}\0{}", entry.thread["projectId"], reference["host"])
}

struct Sweep<'a> {
    service: &'a PullRequests,
    groups: Vec<(String, Vec<Entry>)>,
    now: i64,
    /// Stacks read this sweep, so a sibling flagged by one is compared with
    /// what the host said now.
    read: Mutex<HashMap<String, Value>>,
    /// Links are stored one at a time.
    storing: Mutex<HashSet<String>>,
}

impl Sweep<'_> {
    fn due(&self, key: &str, entries: &[Entry]) -> bool {
        let state = lock(&self.service.inner.sync);
        if state.failed.get(key).is_some_and(|(at, _)| *at > self.now) {
            return false;
        }
        if state.requested.contains(key) {
            return true;
        }
        let active: Vec<&Entry> = entries.iter().filter(|e| active(e, entries)).collect();
        if active.is_empty() {
            return false;
        }
        let since = state
            .last_synced
            .get(key)
            .map_or(i64::MAX, |last| self.now - last);
        if state.missing.contains(key) {
            return since >= SLOW_MS;
        }
        if state.retry_stacks.contains(key) || active.iter().any(|e| e.link["snapshot"].is_null()) {
            return true;
        }
        // Merged ones without a merge time cannot settle threads yet.
        let last = |entry: &&Entry| {
            let snapshot = &entry.link["snapshot"];
            if snapshot["state"] == "merged" {
                !snapshot["mergedAt"].is_null()
            } else {
                snapshot["state"] == "closed"
                    && instant(&snapshot["closedAt"])
                        .is_some_and(|closed| self.now - closed >= CLOSED_FINAL_MS)
            }
        };
        if active.iter().all(last) {
            return false;
        }
        let open: Vec<&&Entry> = active
            .iter()
            .filter(|e| e.link["snapshot"]["state"] == "open")
            .collect();
        if !open.is_empty() {
            let quiet = open.iter().all(|e| {
                instant(&e.link["snapshot"]["updatedAt"])
                    .is_some_and(|updated| self.now - updated >= QUIET_AFTER_MS)
            });
            return !quiet || since >= QUIET_SYNC_MS;
        }
        since >= SLOW_MS
    }

    fn paused(&self, pause: &str, now: i64) -> bool {
        lock(&self.service.inner.sync)
            .paused
            .get(pause)
            .is_some_and(|until| *until > now)
    }

    /// Stores what was read for one thread's link, linking the layers above
    /// and below first so a finished snapshot does not settle the thread early.
    fn store(
        &self,
        entry: &Entry,
        fields: &Map<String, Value>,
        stack: Option<&Value>,
        summary: &Value,
    ) -> Result<(), String> {
        let (thread, link) = (&entry.thread, &entry.link);
        let fields =
            with_known_mergeability(&link["snapshot"], fields.clone(), &summary["provider"]);
        let next = match stack {
            Some(stack) => stack.clone(),
            None => or_null(link, "stack"),
        };
        let url = host_url(link, summary);
        let changed = url.is_some()
            || link["snapshot"].is_null()
            || !same_snapshot(&link["snapshot"], &fields)
            || !same_stack(&link["stack"], &next);
        let host = reference(&thread["projectId"], link)["host"].clone();
        let thread_id = thread["id"].as_str().unwrap_or_default();
        let mut linked = lock(&self.storing);
        let above_and_below = stack.filter(|_| !settled(thread)).map_or(&[][..], layers);
        for layer in above_and_below {
            let sibling = json!({
                "host": host, "repository": link["repository"], "number": layer["number"],
            });
            let key = link_key(&sibling);
            let dedupe = format!("{thread_id}:{key}");
            // A link the person removed counts as present.
            let present = linked.contains(&dedupe)
                || thread["pullRequests"]
                    .as_array()
                    .is_some_and(|links| links.iter().any(|l| link_key(l) == key));
            let url = url.as_deref().or_else(|| link["url"].as_str());
            let Some(url) = url.and_then(|url| sibling_url(url, &layer["number"])) else {
                continue;
            };
            if present {
                continue;
            }
            self.service.inner.host.dispatch(json!({
                "type": "thread.pull-request.link",
                "commandId": format!("server:pr-stack-link:{thread_id}:{}", uuid::Uuid::new_v4()),
                "threadId": thread_id,
                "host": sibling["host"],
                "repository": sibling["repository"],
                "number": sibling["number"],
                "url": url,
                "source": "stack",
            }))?;
            linked.insert(dedupe);
        }
        if changed {
            let mut snapshot = fields;
            snapshot.insert("syncedAt".into(), json!(iso(self.now)));
            let mut command = json!({
                "type": "thread.pull-request-link.sync",
                "commandId": format!("server:pr-sync:{thread_id}:{}", uuid::Uuid::new_v4()),
                "threadId": thread_id,
                "host": host,
                "repository": link["repository"],
                "number": link["number"],
                "snapshot": snapshot,
                "stack": next,
            });
            if let Some(url) = url {
                command["url"] = json!(url);
            }
            self.service.inner.host.dispatch(command)?;
        }
        Ok(())
    }

    fn sync(&self, key: &str, entries: &[Entry]) -> Result<(), Failed> {
        let Some(first) = entries.first() else {
            return Ok(());
        };
        let sync = &self.service.inner.sync;
        let host = &self.service.inner.host;
        let reference = reference(&first.thread["projectId"], &first.link);
        let (asked, retrying) = {
            let state = lock(sync);
            (
                state.requested.contains(key),
                state.retry_stacks.contains(key),
            )
        };
        // A held merged summary is served without asking, so one still missing
        // its merge time is dropped first.
        let unmerged = entries.iter().any(|e| {
            e.link["snapshot"]["state"] == "merged" && e.link["snapshot"]["mergedAt"].is_null()
        });
        let invalidated = asked || unmerged || retrying;
        if invalidated {
            host.invalidate(&reference);
        }
        let summary = match host.summary(&reference) {
            Ok(summary) => summary,
            Err(failure) => {
                if matches!(failure, Failed::NotFound | Failed::Unavailable(_)) {
                    // Asking again next sweep would not change it.
                    let mut state = lock(sync);
                    state.missing.insert(key.to_string());
                    state.last_synced.insert(key.to_string(), self.now);
                    state.requested.remove(key);
                }
                return Err(failure);
            }
        };
        lock(sync).missing.remove(key);
        let fields = snapshot_of(&summary);
        let retrying = lock(sync).retry_stacks.contains(key);
        let needs_stack = asked
            || retrying
            || entries.iter().any(|e| {
                let previous = &e.link["snapshot"];
                previous.is_null()
                    || !same_snapshot(
                        previous,
                        &with_known_mergeability(previous, fields.clone(), &summary["provider"]),
                    )
                    || summary
                        .get("stack")
                        .is_some_and(|stack| e.link["stack"]["number"] != stack["number"])
            });
        let unstacked = summary.get("stack").is_some_and(Value::is_null)
            && entries.iter().all(|e| e.link["stack"].is_null());
        // A sibling can flag this one while its summary is read.
        if !invalidated && retrying && !unstacked {
            host.invalidate(&reference);
        }
        // Consumed before the read: a flag set during it must survive.
        if needs_stack {
            lock(sync).retry_stacks.remove(key);
        }
        let stack = if !needs_stack {
            None
        } else if unstacked {
            Some(Value::Null)
        } else {
            match host.stack(&reference) {
                Ok(Value::Null) => Some(Value::Null),
                Ok(mut stack) => {
                    stack["kind"] = json!("native");
                    Some(stack)
                }
                Err(failure @ Failed::RateLimited { .. }) => {
                    lock(sync).retry_stacks.insert(key.to_string());
                    return Err(failure);
                }
                Err(_) => {
                    lock(sync).retry_stacks.insert(key.to_string());
                    return Ok(());
                }
            }
        };
        if let Some(fetched) = &stack {
            lock(&self.read).insert(key.to_string(), fetched.clone());
            // A new upper layer leaves older members' fields unchanged.
            if !fetched.is_null() {
                let wanted = stack_key(&first.link, fetched);
                let read = lock(&self.read);
                for (other, siblings) in &self.groups {
                    let same_project = siblings
                        .first()
                        .is_some_and(|e| e.thread["projectId"] == first.thread["projectId"]);
                    if other == key || !same_project {
                        continue;
                    }
                    let stale = siblings.iter().any(|e| {
                        let held = read.get(other).unwrap_or(&e.link["stack"]);
                        !held.is_null()
                            && stack_key(&e.link, held) == wanted
                            && !same_layer_numbers(held, fetched)
                    });
                    if stale {
                        lock(sync).retry_stacks.insert(other.clone());
                    }
                }
            }
        }
        {
            let mut state = lock(sync);
            state.last_synced.insert(key.to_string(), self.now);
            state.failed.remove(key);
            state.requested.remove(key);
        }
        for entry in entries {
            if let Err(error) = self.store(entry, &fields, stack.as_ref(), &summary) {
                eprintln!("pull request sync skipped for {key}: {error}");
                lock(sync).retry_stacks.insert(key.to_string());
            }
        }
        Ok(())
    }

    /// Reads a group that is still due, and pauses or backs off on failure.
    fn read_if_due(&self, key: &str, entries: &[Entry]) {
        let Some(first) = entries.first() else {
            return;
        };
        let pause = pause_key(first);
        if !self.due(key, entries) || self.paused(&pause, self.service.now()) {
            return;
        }
        let Err(failure) = self.sync(key, entries) else {
            return;
        };
        let mut state = lock(&self.service.inner.sync);
        if let Failed::RateLimited { retry_at: Some(at) } = failure {
            let until = state.paused.entry(pause).or_insert(at);
            *until = (*until).max(at);
        } else {
            let backoff = state
                .failed
                .get(key)
                .map_or(BACKOFF_MS, |(_, last)| (last * 2).min(SLOW_MS));
            state
                .failed
                .insert(key.to_string(), (self.now + backoff, backoff));
        }
        eprintln!("pull request sync skipped for {key}: {failure:?}");
    }
}

impl PullRequests {
    /// One pass over the linked pull requests that are due.
    pub(crate) fn sweep(&self, scope: Scope) {
        if scope == Scope::Requested {
            lock(&self.inner.sync).queued = false;
        }
        let now = self.now();
        let mut groups: Vec<(String, Vec<Entry>)> = Vec::new();
        let mut places: HashMap<String, usize> = HashMap::new();
        for thread in self.threads(None) {
            for link in visible(&thread) {
                // Reads depend on the project's checkout and credentials.
                let key = format!("{}\0{}", thread["projectId"], link_key(link));
                let place = *places.entry(key.clone()).or_insert_with(|| {
                    groups.push((key, Vec::new()));
                    groups.len() - 1
                });
                groups[place].1.push(Entry {
                    thread: thread.clone(),
                    link: link.clone(),
                });
            }
        }
        {
            let mut state = lock(&self.inner.sync);
            let pending = std::mem::take(&mut state.pending);
            for (key, entries) in &groups {
                let asked = entries
                    .first()
                    .is_some_and(|e| pending.contains(&link_key(&e.link)));
                if !asked {
                    continue;
                }
                state.requested.insert(key.clone());
                // Read at once; a failure after it backs off further.
                if let Some(failed) = state.failed.get_mut(key) {
                    failed.0 = now;
                }
            }
            let known = |key: &String| places.contains_key(key);
            state.last_synced.retain(|key, _| known(key));
            state.retry_stacks.retain(|key| known(key));
            state.failed.retain(|key, _| known(key));
            state.missing.retain(|key| known(key));
            state.requested.retain(|key| known(key));
        }
        let sweep = Sweep {
            service: self,
            groups,
            now,
            read: Mutex::default(),
            storing: Mutex::default(),
        };
        let asked = lock(&self.inner.sync).requested.clone();
        let due: Vec<&(String, Vec<Entry>)> = sweep
            .groups
            .iter()
            .filter(|(key, _)| scope == Scope::All || asked.contains(key))
            .filter(|(key, entries)| {
                sweep.due(key, entries)
                    && entries
                        .first()
                        .is_some_and(|e| !sweep.paused(&pause_key(e), now))
            })
            .collect();
        for wave in due.chunks(WIDTH) {
            std::thread::scope(|threads| {
                for (key, entries) in wave {
                    let sweep = &sweep;
                    threads.spawn(move || sweep.read_if_due(key, entries));
                }
            });
        }
    }

    /// Asks for a fresh read of a thread's pull requests that are not merged.
    fn refresh_unmerged(&self, thread_id: &str) {
        for thread in self.threads(Some(thread_id)) {
            for link in visible(&thread) {
                if matches!(link["snapshot"]["state"].as_str(), Some("open" | "closed")) {
                    self.request_sync(link);
                }
            }
        }
    }

    /// Asks for links that have no snapshot yet, not the ones the host could
    /// not find.
    fn request_unsynced<'a>(&self, thread_id: &str, links: impl Iterator<Item = &'a Value>) {
        let unsynced: Vec<&Value> = links.filter(|link| link["snapshot"].is_null()).collect();
        if unsynced.is_empty() {
            return;
        }
        let project = self
            .threads(Some(thread_id))
            .first()
            .map(|thread| thread["projectId"].clone());
        for link in unsynced {
            let missing = project.as_ref().is_some_and(|project| {
                lock(&self.inner.sync)
                    .missing
                    .contains(&format!("{project}\0{}", link_key(link)))
            });
            if !missing {
                self.request_sync(link);
            }
        }
    }

    /// Links what an ended command opened and, after a push, makes watches
    /// read their checks again.
    fn command_ended(&self, thread_id: &str, item: &Value) {
        let input = item["input"].as_str().unwrap_or_default();
        let id = item["id"].as_str().unwrap_or_default();
        let output = item["output"].as_str().unwrap_or_default();
        for created in commands::created_by(input, output) {
            // Stable per command, so a repeat cannot relink an unlinked one.
            let result = self.inner.host.dispatch(json!({
                "type": "thread.pull-request.link",
                "commandId": format!(
                    "server:pr-created-link:{thread_id}:{id}:{}", link_key(&created)
                ),
                "threadId": thread_id,
                "host": created["host"],
                "repository": created["repository"],
                "number": created["number"],
                "url": created["url"],
                "source": "created",
            }));
            if let Err(error) = result {
                eprintln!("linking a pull request a command created failed: {error}");
            }
        }
        if !commands::pushes(input) {
            return;
        }
        let watching = self.threads(Some(thread_id)).iter().any(|thread| {
            thread["pullRequests"]
                .as_array()
                .is_some_and(|links| links.iter().any(|link| link.get("watch").is_some()))
        });
        if !watching {
            return;
        }
        if let Err(error) = self.inner.host.dispatch(json!({
            "type": "thread.pull-request-watch.checks-reopen",
            "commandId": format!("server:pr-push-checks:{thread_id}:{id}"),
            "threadId": thread_id,
            "afterPush": true,
        })) {
            eprintln!("reopening a watch's checks after a push failed: {error}");
        }
    }

    /// What one stored event asks of the sync.
    pub(crate) fn sync_event(&self, kind: &str, thread_id: &str, payload: &Value) {
        match kind {
            "thread.pull-request-link-updated" => {
                self.request_unsynced(thread_id, std::iter::once(payload));
            }
            "thread.created" | "thread.pull-request-synced" => {
                self.request_unsynced(thread_id, visible(payload));
            }
            // A merge or close by the host's own command sends no word of
            // itself, so the thread's links are read once it ends, and again
            // when the run does, as an automatic merge lands later.
            "turn-item.updated" if payload["type"] == "command_execution" => {
                let working = matches!(
                    payload["status"].as_str(),
                    Some("pending" | "running" | "waiting" | "in_progress")
                );
                let mut refresh = false;
                if commands::closes_or_merges(payload["input"].as_str().unwrap_or_default()) {
                    let mut ran = lock(&self.inner.close_commands);
                    let ended = ran.entry(thread_id.to_string()).or_default();
                    let id = payload["id"].as_str().unwrap_or_default();
                    refresh = !working && ended.insert(id.to_string());
                }
                if !working {
                    self.command_ended(thread_id, payload);
                    if refresh {
                        self.refresh_unmerged(thread_id);
                    }
                }
            }
            // Settled threads are not swept, so they are read once.
            "thread.settled" => self.refresh_unmerged(thread_id),
            "run.updated" => {
                let ended = matches!(
                    payload["status"].as_str(),
                    Some("completed" | "failed" | "cancelled" | "interrupted" | "rolled_back")
                );
                if ended && lock(&self.inner.close_commands).remove(thread_id).is_some() {
                    self.refresh_unmerged(thread_id);
                }
            }
            _ => {}
        }
    }
}
