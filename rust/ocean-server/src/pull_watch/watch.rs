//! Reading each watched pull request and waking its thread on news
//! (`PullRequestWatchReactor.ts`). GitHub only, which has no checks-only poll;
//! its live event feed is not followed, so news waits for a sweep.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use serde_json::{Value, json};

use super::{Failed, PullRequests, commands, link_key, lock, normalized, settled, visible, wake};
use crate::schedule;

/// A push can target another branch, so an unchanged head cannot hold a
/// watch forever.
const PUSH_GRACE_MS: i64 = 30_000;
const READ_FAILURE_LIMIT: u32 = 8;
const CURSOR_FAILURE_LIMIT: u32 = 3;
/// Without fingerprints, quiet pull requests are read again this often.
const QUIET_REREAD_MS: i64 = 10 * 60_000;
/// Read again despite unchanged fingerprints, which miss comment edits.
const FINGERPRINT_REREAD_MS: i64 = 30 * 60_000;

/// Merge or close commands by item, with the pull requests each names; `None`
/// names any.
type Ends = HashMap<String, Option<Vec<u64>>>;

#[derive(Default)]
pub(crate) struct State {
    /// Passes read watches and record new ones, so they never overlap.
    pass: Mutex<Passes>,
    /// Kept apart, since events arrive while a pass runs.
    agent_ends: Mutex<HashMap<String, Ends>>,
    finished: Mutex<HashSet<String>>,
}

#[derive(Default)]
struct Passes {
    read_failures: HashMap<String, u32>,
    last_reads: HashMap<String, LastRead>,
    tails: HashMap<String, Tails>,
    /// Watches a pass has seen, by thread, pull request and start.
    seen: HashSet<String>,
}

#[derive(Clone)]
struct Pending {
    failures: u32,
    started_at: i64,
    fingerprint: String,
    next: Value,
    seen: HashSet<String>,
    comments: Vec<Value>,
    review_threads: Value,
}

#[derive(Clone)]
struct LastRead {
    pending: Option<Pending>,
    deferred_through: Option<i64>,
    at: i64,
    fingerprint: String,
    in_flight: bool,
    remarks_complete: bool,
    watches: HashSet<String>,
    status: Option<String>,
    remarks: Option<String>,
}

struct Tails {
    fetched_at: i64,
    visible_through: i64,
    /// Each paged thread's comment count and later comments.
    threads: HashMap<String, (u64, Vec<Value>)>,
}

#[derive(Clone)]
struct Target {
    thread: Value,
    link: Value,
    watch: Value,
}

struct Group {
    key: String,
    targets: Vec<Target>,
    /// What the links' snapshots say, so a change there prompts a read.
    fingerprint: String,
}

/// A wake a pass holds back so each thread gets one for all it found.
struct Held {
    group: String,
    target: Target,
    next: Value,
    ended: Option<Value>,
    wake: wake::Wake,
    includes_remarks: bool,
}

#[derive(Clone, PartialEq)]
pub(crate) enum Trigger {
    Sweep,
    /// One pull request, by its key.
    Changed(String),
}

enum Fingerprint {
    Read(Option<(String, String)>),
    /// The host is rate limiting: nothing is read.
    Paused,
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn instant(value: &Value) -> Option<i64> {
    schedule::instant(value.as_str()?, &jiff::tz::TimeZone::UTC)
}

fn watch_key(target: &Target) -> String {
    format!(
        "{} {}",
        text(&target.thread["id"]),
        text(&target.watch["startedAt"])
    )
}

fn life_key(thread_id: &str, link: &Value, watch: &Value) -> String {
    format!(
        "{thread_id} {} {}",
        link_key(link),
        text(&watch["startedAt"])
    )
}

fn identity(link: &Value) -> Value {
    let host = link["authority"]
        .as_str()
        .or_else(|| link["host"].as_str())
        .unwrap_or_default();
    json!({
        "host": normalized(host, "").0,
        "repository": link["repository"],
        "number": link["number"],
    })
}

fn snapshot_fingerprint(target: &Target) -> String {
    let snapshot = &target.link["snapshot"];
    if snapshot.is_null() {
        return String::new();
    }
    [
        "state",
        "updatedAt",
        "checksState",
        "mergeability",
        "rebaseRequired",
        "reviewDecision",
        "isDraft",
    ]
    .iter()
    .map(|key| match &snapshot[*key] {
        Value::String(value) => value.clone(),
        Value::Null => String::new(),
        value => value.to_string(),
    })
    .collect::<Vec<_>>()
    .join(" ")
}

/// Whether to read the detail, and the comments with it.
fn plan(
    group: &Group,
    last: Option<&LastRead>,
    fingerprint: Option<&(String, String)>,
    now: i64,
) -> (bool, bool) {
    let Some(last) = last else {
        return (true, true);
    };
    if group
        .targets
        .iter()
        .any(|t| !last.watches.contains(&watch_key(t)))
    {
        return (true, true);
    }
    // Nothing on the host changes when the no-checks deadline passes, or when
    // a push clears a watch's answer, so either alone prompts a read.
    let checks_due = group.targets.iter().any(|target| {
        target.watch.get("checksPending").is_none()
            || instant(&target.watch["checksAwaitedSince"])
                .is_some_and(|since| now - since >= wake::NO_CHECKS_MS)
    });
    let Some((status, remarks)) = fingerprint else {
        let read = last.in_flight
            || !last.remarks_complete
            || last.fingerprint != group.fingerprint
            || now - last.at >= QUIET_REREAD_MS;
        return (read || checks_due, read);
    };
    let activity = last.remarks.as_ref() != Some(remarks)
        || !last.remarks_complete
        || now - last.at >= FINGERPRINT_REREAD_MS;
    let detail = activity || checks_due || last.status.as_ref() != Some(status) || last.in_flight;
    (detail, activity)
}

/// Why a watch ends without a read of its pull request.
fn ends_without_read(target: &Target) -> bool {
    target.thread["handoff"]["state"] == "departed"
        || settled(&target.thread)
        || target.thread["lineage"]["relationshipToParent"] == "subagent"
}

fn same_watch(left: &Value, right: &Value) -> bool {
    let list = |watch: &Value, key: &str| match &watch[key] {
        Value::Array(items) => items.clone(),
        _ => Vec::new(),
    };
    [
        "failedChecks",
        "passedChecks",
        "owedChecks",
        "awaitingApproval",
        "remarkIds",
    ]
    .iter()
    .all(|key| list(left, key) == list(right, key))
        && (left["approvalAnnounced"] == true) == (right["approvalAnnounced"] == true)
        && [
            "startedAt",
            "headSha",
            "passed",
            "remarksThrough",
            "conflicting",
            "rebaseRequired",
            "mergeQueueRemovalId",
            "wakes",
            "awaitingBaseline",
            "checksAwaitedSince",
            "checksPending",
            "until",
        ]
        .iter()
        .all(|key| left.get(*key) == right.get(*key))
}

/// What a push may have superseded, sent so the engine refuses a stale write.
fn checks_before(command: &mut Value, watch: &Value) {
    if let Some(pending) = watch.get("checksPending") {
        command["checksPendingBefore"] = pending.clone();
    }
    if let Some(pushed) = watch.get("pushedAt") {
        command["pushedAtBefore"] = pushed.clone();
    }
}

impl PullRequests {
    /// The orchestrator applies this only while the same watch is on, so a
    /// stop or restart during the host read wins.
    fn record(
        &self,
        target: &Target,
        next: &Value,
        wake: Option<(&wake::Wake, bool)>,
        ended: Option<&Value>,
    ) -> Result<(), String> {
        let thread = text(&target.thread["id"]);
        let id = uuid::Uuid::new_v4();
        let mut command = identity(&target.link);
        command["type"] = json!("thread.pull-request-watch.sync");
        command["commandId"] = json!(format!("server:pr-watch:{thread}:{id}"));
        command["threadId"] = json!(thread);
        command["startedAt"] = target.watch["startedAt"].clone();
        command["watch"] = next.clone();
        checks_before(&mut command, &target.watch);
        if let Some(ended) = ended {
            command["endedWatch"] = ended.clone();
        }
        if let Some((wake, includes_remarks)) = wake {
            let mut sent = json!({
                "text": wake.text,
                "notification": wake.notification(),
                "messageId": format!("message:pr-watch:{id}"),
            });
            if includes_remarks {
                sent["includesRemarks"] = json!(true);
            }
            command["wake"] = sent;
        }
        self.inner.host.dispatch(command)
    }

    fn end(&self, target: &Target) {
        if let Err(error) = self.record(target, &Value::Null, None, None) {
            eprintln!("pull request watch stop failed: {error}");
        }
    }

    /// Whether the agent's own command merged or closed it, which needs no
    /// wake.
    fn ended_by_agent(&self, target: &Target) -> bool {
        lock(&self.inner.watch.agent_ends)
            .get(text(&target.thread["id"]))
            .is_some_and(|commands| {
                commands.values().any(|named| match named {
                    None => true,
                    Some(numbers) => target.link["number"]
                        .as_u64()
                        .is_some_and(|n| numbers.contains(&n)),
                })
            })
    }

    fn finish_watch(&self, group: &str, target: &Target, detail: &Value, held: &mut Vec<Held>) {
        if self.ended_by_agent(target) {
            self.end(target);
            return;
        }
        let number = target.link["number"].as_u64().unwrap_or_default();
        held.push(Held {
            group: group.to_string(),
            target: target.clone(),
            next: Value::Null,
            ended: None,
            wake: wake::end_message(number, text(&target.link["url"]), detail),
            includes_remarks: false,
        });
    }

    /// Ends watches on links already stored as merged, and leaves the rest. A
    /// merged one's watch holds its thread from settling, so it does not wait
    /// for the host.
    fn end_merged(&self, group: &Group, held: &mut Vec<Held>) -> Vec<Target> {
        let mut rest = Vec::new();
        for target in &group.targets {
            if target.link["snapshot"]["state"] == "merged" {
                self.finish_watch(&group.key, target, &target.link["snapshot"], held);
            } else {
                rest.push(target.clone());
            }
        }
        rest
    }

    fn give_up(&self, target: &Target, failure: &Failed) -> Result<(), String> {
        let number = &target.link["number"];
        let url = text(&target.link["url"]);
        let unusable = match failure {
            Failed::Unavailable(message) => Some(message.as_str()),
            _ => None,
        };
        let wake = wake::Wake {
            text: match unusable {
                None => format!(
                    "Ocean stopped watching pull request #{number} ({url}) because it failed to read it from the host {READ_FAILURE_LIMIT} times in a row. Check it yourself, and call watch_pull_request only if it is still open."
                ),
                Some(message) => format!(
                    "Ocean stopped watching pull request #{number} ({url}) because the Ocean server cannot use the host: {message} Fix that on the server, then call watch_pull_request only if it is still open."
                ),
            },
            outcome: "failed",
            summary: format!(
                "#{number}: stopped watching, {}",
                if unusable.is_none() {
                    "could not read it"
                } else {
                    "host not set up on the server"
                }
            ),
        };
        self.record(target, &Value::Null, Some((&wake, false)), None)
            .or_else(|_| self.record(target, &Value::Null, None, None))
    }

    /// The comments of the threads that have more than one page, read again
    /// only when something moved. `None` when they could not all be read.
    fn remarks(
        &self,
        tails: &mut HashMap<String, Tails>,
        group: &str,
        reference: &Value,
        (comments, review_threads): (Vec<Value>, &Value),
        now: i64,
        reread_ms: i64,
    ) -> Result<Option<Vec<Value>>, Failed> {
        let active = |comment: &Value| {
            instant(&comment["editedAt"]).or_else(|| instant(&comment["createdAt"]))
        };
        let visible_through = comments.iter().filter_map(active).max().unwrap_or(0);
        let paged: Vec<&Value> = review_threads
            .as_array()
            .into_iter()
            .flatten()
            .filter(|thread| !thread["nextCommentsCursor"].is_null())
            .collect();
        let count = |thread: &Value| thread["commentCount"].as_u64().unwrap_or(0);
        // All tails share one watermark, so anything newer refreshes them all.
        let cached = tails.get(group).filter(|cached| {
            now - cached.fetched_at < reread_ms
                && cached.visible_through == visible_through
                && cached.threads.len() == paged.len()
                && paged.iter().all(|thread| {
                    cached
                        .threads
                        .get(text(&thread["id"]))
                        .is_some_and(|(held, _)| *held == count(thread))
                })
        });
        let fetched_at = cached.map_or(now, |cached| cached.fetched_at);
        let mut remarks = comments;
        let mut read = HashMap::new();
        for thread in &paged {
            let id = text(&thread["id"]);
            let held = cached.and_then(|cached| cached.threads.get(id).cloned());
            let (held_count, later) = match held {
                Some(held) => held,
                None => {
                    let mut later: Vec<Value> = Vec::new();
                    let mut cursors = HashSet::new();
                    let mut hidden = 0;
                    let mut cursor = thread["nextCommentsCursor"].as_str().map(String::from);
                    while let Some(at) = cursor {
                        if !cursors.insert(at.clone()) {
                            tails.remove(group);
                            return Ok(None);
                        }
                        let page = match self.inner.host.thread_comments(reference, id, &at) {
                            Ok(page) => page,
                            Err(failure) => {
                                tails.remove(group);
                                return Err(failure);
                            }
                        };
                        for comment in page["comments"].as_array().into_iter().flatten() {
                            let mut comment = comment.clone();
                            comment["kind"] = json!("review-comment");
                            comment["path"] = thread["path"].clone();
                            comment["reviewState"] = Value::Null;
                            match later.iter_mut().find(|held| held["id"] == comment["id"]) {
                                Some(held) => *held = comment,
                                None => later.push(comment),
                            }
                        }
                        hidden += page["hiddenCount"].as_u64().unwrap_or(0);
                        cursor = page["nextCursor"].as_str().map(String::from);
                    }
                    let loaded = thread["comments"].as_array().map_or(0, Vec::len) as u64;
                    if loaded + later.len() as u64 + hidden < count(thread) {
                        tails.remove(group);
                        return Ok(None);
                    }
                    (count(thread), later)
                }
            };
            remarks.extend(later.iter().cloned());
            read.insert(id.to_string(), (held_count, later));
        }
        tails.insert(
            group.to_string(),
            Tails {
                fetched_at,
                visible_through,
                threads: read,
            },
        );
        remarks.sort_by(|a, b| a["createdAt"].as_str().cmp(&b["createdAt"].as_str()));
        Ok(Some(remarks))
    }

    fn read_group(
        &self,
        passes: &mut Passes,
        group: &Group,
        fingerprint: Option<&(String, String)>,
        held: &mut Vec<Held>,
    ) -> Result<(), Failed> {
        let now = self.now();
        let key = group.key.as_str();
        let last = passes.last_reads.get(key).cloned();
        let (read_detail, read_activity) = plan(group, last.as_ref(), fingerprint, now);
        if !read_detail {
            return Ok(());
        }
        let new_watch = last.as_ref().is_none_or(|last| {
            group
                .targets
                .iter()
                .any(|t| !last.watches.contains(&watch_key(t)))
        });
        let mut pending = last
            .as_ref()
            .filter(|_| !new_watch)
            .and_then(|last| last.pending.clone());
        let restart = last.as_ref().is_some_and(|last| !last.remarks_complete) && pending.is_none();
        let remarks_moved = fingerprint.is_some_and(|(_, remarks)| {
            last.as_ref().and_then(|last| last.remarks.as_ref()) != Some(remarks)
        });
        if new_watch || restart || remarks_moved {
            passes.tails.remove(key);
        }
        let Some(first) = group.targets.first() else {
            return Ok(());
        };
        let mut reference = identity(&first.link);
        reference["projectId"] = first.thread["projectId"].clone();
        if fingerprint.is_some() || restart {
            self.inner.host.invalidate(&reference);
        }
        let cursor = pending.as_ref().map(|pending| pending.next.clone());
        let host = &self.inner.host;
        let (detail, activity) = std::thread::scope(|reads| {
            let activity =
                read_activity.then(|| reads.spawn(|| host.activity(&reference, cursor.as_ref())));
            let detail = host.detail(&reference);
            let activity = activity.map(|read| read.join().unwrap_or(Err(Failed::Other)));
            (detail, activity)
        });
        let detail = match detail {
            Ok(detail) => detail,
            Err(failure) => {
                if pending.is_none() {
                    passes.last_reads.remove(key);
                }
                let unended = self.end_merged(group, held);
                if unended.is_empty() {
                    passes.read_failures.remove(key);
                    return Ok(());
                }
                match failure {
                    Failed::RateLimited { .. } => return Ok(()),
                    // The host or the way there can be down longer than the
                    // limit; the watch is kept for its recovery.
                    Failed::Transport => {
                        passes.read_failures.remove(key);
                        return Err(failure);
                    }
                    _ => {}
                }
                let failures = passes.read_failures.entry(key.to_string()).or_insert(0);
                *failures += 1;
                if *failures >= READ_FAILURE_LIMIT
                    && unended
                        .iter()
                        .all(|target| self.give_up(target, &failure).is_ok())
                {
                    passes.read_failures.remove(key);
                }
                return Err(failure);
            }
        };
        passes.read_failures.remove(key);
        if detail["state"] != "open" {
            passes.last_reads.remove(key);
            for target in &group.targets {
                self.finish_watch(key, target, &detail, held);
            }
            return Ok(());
        }
        // A failed comments read leaves the remarks incomplete, so the next
        // pass reads them again.
        let read_failed = |tails: &mut HashMap<String, Tails>,
                           pending: &mut Option<Pending>,
                           failure: &Failed| {
            tails.remove(key);
            if matches!(failure, Failed::RateLimited { .. }) {
                return;
            }
            if let Some(held) = pending {
                held.failures += 1;
                if held.failures >= CURSOR_FAILURE_LIMIT {
                    *pending = None;
                }
            }
            eprintln!("pull request watch activity read failed for {key}: {failure:?}");
        };
        let page = match activity {
            Some(Ok(page)) => Some(page),
            Some(Err(failure)) => {
                read_failed(&mut passes.tails, &mut pending, &failure);
                None
            }
            None => None,
        };
        let mut remarks: Option<Vec<Value>> = None;
        let mut reread = false;
        let mut deferred = last.as_ref().and_then(|last| last.deferred_through);
        // Only top-level remarks page on; a missing thread needs a fresh read.
        if let Some(page) = page.filter(|page| {
            page["commentsTruncated"] != true || page["reviewThreadsTruncated"] == false
        }) {
            let next = page.get("nextRemarks").cloned();
            let stamp = fingerprint.map_or_else(|| group.fingerprint.clone(), |f| f.1.clone());
            let comments: Vec<Value> = page["comments"].as_array().cloned().unwrap_or_default();
            if next.is_some() && pending.is_none() {
                pending = Some(Pending {
                    // Without a host date, only what was seen before is safe.
                    started_at: page["remarksReadAt"]
                        .as_i64()
                        .unwrap_or(0)
                        .max(deferred.unwrap_or(0)),
                    failures: 0,
                    fingerprint: stamp.clone(),
                    next: Value::Null,
                    seen: HashSet::new(),
                    comments: Vec::new(),
                    review_threads: page["reviewThreads"].clone(),
                });
            }
            // A cycle invalidates the scan; a fresh start may give a usable
            // cursor again.
            let cursor = next
                .as_ref()
                .map(|next| {
                    format!(
                        "{}\n{}",
                        text(&next["commentsAfter"]),
                        text(&next["reviewsAfter"])
                    )
                })
                .unwrap_or_default();
            if next.is_some()
                && pending
                    .as_ref()
                    .is_some_and(|held| held.seen.contains(&cursor))
            {
                pending = None;
            } else if let Some(held) = &mut pending {
                let since = group
                    .targets
                    .iter()
                    .filter_map(|t| instant(&t.watch["remarksThrough"]))
                    .min()
                    .unwrap_or(i64::MAX);
                for comment in &comments {
                    let at =
                        instant(&comment["editedAt"]).or_else(|| instant(&comment["createdAt"]));
                    if at.is_some_and(|at| at >= since) {
                        match held.comments.iter_mut().find(|c| c["id"] == comment["id"]) {
                            Some(slot) => *slot = comment.clone(),
                            None => held.comments.push(comment.clone()),
                        }
                    }
                }
                if let Some(next) = &next {
                    held.seen.insert(cursor);
                    held.next = next.clone();
                    held.failures = 0;
                }
            }
            if next.is_none() {
                let (all, threads) = match &pending {
                    Some(held) => (held.comments.clone(), held.review_threads.clone()),
                    None => (comments, page["reviewThreads"].clone()),
                };
                let ttl = if fingerprint.is_none() {
                    QUIET_REREAD_MS
                } else {
                    FINGERPRINT_REREAD_MS
                };
                match self.remarks(
                    &mut passes.tails,
                    key,
                    &reference,
                    (all, &threads),
                    now,
                    ttl,
                ) {
                    Err(failure) => read_failed(&mut passes.tails, &mut pending, &failure),
                    Ok(None) => pending = None,
                    Ok(Some(found)) => remarks = Some(found),
                }
                if let (Some(scan), Some(found)) = (&pending, &remarks) {
                    // A newer tail must not pass an edit to a page read in an
                    // earlier sweep.
                    let snapshot: Vec<Value> = found
                        .iter()
                        .filter(|comment| {
                            let at = instant(&comment["editedAt"])
                                .or_else(|| instant(&comment["createdAt"]));
                            match at {
                                Some(at) if at > scan.started_at => {
                                    deferred = Some(deferred.unwrap_or(0).max(at));
                                    false
                                }
                                _ => true,
                            }
                        })
                        .cloned()
                        .collect();
                    reread = snapshot.len() != found.len() || scan.fingerprint != stamp;
                    remarks = Some(snapshot);
                    pending = None;
                }
            }
        }
        // A fresh read can still show the commit before a push; those watches
        // are left for the next pass.
        let targets: Vec<&Target> = group
            .targets
            .iter()
            .filter(|target| {
                let watch = &target.watch;
                watch.get("pushedAt").is_none()
                    || watch["headSha"].is_null()
                    || detail["headSha"].is_string() && detail["headSha"] != watch["headSha"]
                    || instant(&watch["pushedAt"]).is_some_and(|at| now - at >= PUSH_GRACE_MS)
            })
            .collect();
        let running = detail["checks"]
            .as_array()
            .is_some_and(|checks| checks.iter().any(|c| c["status"] == "pending"));
        let at = match &last {
            Some(last) if !read_activity => last.at,
            _ => passes.tails.get(key).map_or(now, |tails| tails.fetched_at),
        };
        let remarks_complete = if read_activity {
            remarks.is_some() && !reread
        } else {
            last.as_ref().is_some_and(|last| last.remarks_complete)
        };
        passes.last_reads.insert(
            key.to_string(),
            LastRead {
                pending,
                deferred_through: deferred,
                at,
                fingerprint: group.fingerprint.clone(),
                in_flight: detail["mergeability"] == "unknown" || running,
                remarks_complete,
                watches: targets.iter().map(|t| watch_key(t)).collect(),
                status: fingerprint.map(|f| f.0.clone()),
                remarks: fingerprint.map(|f| f.1.clone()),
            },
        );
        for target in targets {
            let report = wake::evaluate(&target.watch, &detail, remarks.as_deref(), now);
            if report.changes.is_empty() {
                if !same_watch(&report.next, &target.watch)
                    && let Err(error) = self.record(target, &report.next, None, None)
                {
                    eprintln!("pull request watch update failed: {error}");
                    passes.last_reads.remove(key);
                }
                continue;
            }
            let wake = wake::message(
                target.link["number"].as_u64().unwrap_or_default(),
                text(&target.link["url"]),
                text(&detail["baseBranch"]),
                report.next["headSha"].as_str(),
                &report,
            );
            let includes_remarks = report
                .changes
                .iter()
                .any(|change| change.kind() == "remarks");
            // An ending watch keeps what this pass saw, so watching again
            // starts from it.
            let (next, ended) = if report.exhausted {
                (Value::Null, Some(report.next))
            } else {
                (report.next, None)
            };
            held.push(Held {
                group: key.to_string(),
                target: target.clone(),
                next,
                ended,
                wake,
                includes_remarks,
            });
        }
        Ok(())
    }

    fn send_one(&self, passes: &mut Passes, item: &Held) {
        let sent = self.record(
            &item.target,
            &item.next,
            Some((&item.wake, item.includes_remarks)),
            item.ended.as_ref(),
        );
        if let Err(error) = sent {
            passes.last_reads.remove(&item.group);
            eprintln!("pull request watch update failed: {error}");
        }
    }

    fn send_together(&self, items: &[Held]) -> Result<(), String> {
        let Some((first, rest)) = items.split_first() else {
            return Ok(());
        };
        let thread = text(&first.target.thread["id"]);
        let id = uuid::Uuid::new_v4();
        let mut command = identity(&first.target.link);
        command["type"] = json!("thread.pull-request-watch.sync");
        command["commandId"] = json!(format!("server:pr-watch:{thread}:{id}"));
        command["threadId"] = json!(thread);
        command["startedAt"] = first.target.watch["startedAt"].clone();
        command["watch"] = first.next.clone();
        checks_before(&mut command, &first.target.watch);
        if let Some(ended) = &first.ended {
            command["endedWatch"] = ended.clone();
        }
        command["others"] = rest
            .iter()
            .map(|item| {
                let mut other = identity(&item.target.link);
                other["startedAt"] = item.target.watch["startedAt"].clone();
                other["watch"] = item.next.clone();
                checks_before(&mut other, &item.target.watch);
                if let Some(ended) = &item.ended {
                    other["endedWatch"] = ended.clone();
                }
                if item.includes_remarks {
                    other["includesRemarks"] = json!(true);
                }
                other
            })
            .collect();
        let wakes: Vec<wake::Wake> = items.iter().map(|item| item.wake.clone()).collect();
        let Some(combined) = wake::combine(&wakes) else {
            return Ok(());
        };
        let mut sent = json!({
            "text": combined.text,
            "notification": combined.notification(),
            "messageId": format!("message:pr-watch:{id}"),
            "sections": items.iter().map(|item| json!({
                "text": item.wake.text,
                "outcome": item.wake.outcome,
                "summary": item.wake.summary,
            })).collect::<Vec<_>>(),
        });
        if first.includes_remarks {
            sent["includesRemarks"] = json!(true);
        }
        command["wake"] = sent;
        self.inner.host.dispatch(command)
    }

    fn send_held(&self, passes: &mut Passes, held: Vec<Held>) {
        let mut threads: Vec<(String, Vec<Held>)> = Vec::new();
        for item in held {
            let thread = text(&item.target.thread["id"]).to_string();
            match threads.iter_mut().find(|(found, _)| *found == thread) {
                Some((_, items)) => items.push(item),
                None => threads.push((thread, vec![item])),
            }
        }
        for (_, items) in threads {
            // A watch that ended or moved during the pass fails the whole
            // command; each then goes on its own.
            if items.len() > 1 && self.send_together(&items).is_ok() {
                continue;
            }
            for item in &items {
                self.send_one(passes, item);
            }
        }
    }

    /// One pass over every watch, or over those of one pull request.
    pub(crate) fn watch_pass(&self, trigger: &Trigger) {
        let mut passes = lock(&self.inner.watch.pass);
        let mut groups: Vec<Group> = Vec::new();
        let mut ending = Vec::new();
        let mut present = HashSet::new();
        for thread in self.threads(None) {
            for link in visible(&thread) {
                let watch = &link["watch"];
                if watch.is_null() {
                    continue;
                }
                let pull = link_key(link);
                if matches!(trigger, Trigger::Changed(wanted) if *wanted != pull) {
                    continue;
                }
                let life = life_key(text(&thread["id"]), link, watch);
                present.insert(life.clone());
                passes.seen.insert(life);
                let target = Target {
                    thread: thread.clone(),
                    link: link.clone(),
                    watch: watch.clone(),
                };
                if ends_without_read(&target) {
                    ending.push(target);
                    continue;
                }
                // The watch survives a failed move, but does not wake the
                // source during it.
                if target.thread["handoff"]["state"] == "departing" {
                    continue;
                }
                // By project, as checkout access differs between them.
                let key = format!("{} {pull}", text(&target.thread["projectId"]));
                match groups.iter_mut().find(|group| group.key == key) {
                    Some(group) => group.targets.push(target),
                    None => groups.push(Group {
                        key,
                        targets: vec![target],
                        fingerprint: String::new(),
                    }),
                }
            }
        }
        for group in &mut groups {
            let mut snapshots: Vec<String> =
                group.targets.iter().map(snapshot_fingerprint).collect();
            snapshots.sort();
            snapshots.dedup();
            group.fingerprint = snapshots.join("\n");
        }
        if *trigger == Trigger::Sweep {
            passes.seen.retain(|life| present.contains(life));
            let keys: HashSet<&str> = groups.iter().map(|g| g.key.as_str()).collect();
            passes
                .read_failures
                .retain(|key, _| keys.contains(key.as_str()));
            passes
                .last_reads
                .retain(|key, _| keys.contains(key.as_str()));
            passes.tails.retain(|key, _| keys.contains(key.as_str()));
        }
        for target in &ending {
            self.end(target);
        }
        // Every fingerprint is asked at once, so the host can batch them.
        let host = &self.inner.host;
        let changed = matches!(trigger, Trigger::Changed(_));
        let fingerprints: Vec<Fingerprint> = std::thread::scope(|reads| {
            let asked: Vec<_> = groups
                .iter()
                .map(|group| {
                    reads.spawn(move || {
                        let Some(first) = group.targets.first() else {
                            return Fingerprint::Read(None);
                        };
                        let mut reference = identity(&first.link);
                        reference["projectId"] = first.thread["projectId"].clone();
                        // The host just reported a change.
                        if changed {
                            host.invalidate(&reference);
                        }
                        match host.fingerprint(&reference) {
                            Ok(found) => Fingerprint::Read(found),
                            Err(Failed::RateLimited { .. }) => Fingerprint::Paused,
                            Err(_) => Fingerprint::Read(None),
                        }
                    })
                })
                .collect();
            asked
                .into_iter()
                .map(|read| read.join().unwrap_or(Fingerprint::Read(None)))
                .collect()
        });
        let mut held = Vec::new();
        for (group, fingerprint) in groups.iter().zip(fingerprints) {
            let Fingerprint::Read(fingerprint) = fingerprint else {
                let _ = self.end_merged(group, &mut held);
                continue;
            };
            // Open views read again only when the host's state moved.
            if changed
                && let Some((status, remarks)) = &fingerprint
                && passes.last_reads.get(&group.key).is_none_or(|last| {
                    last.status.as_ref() != Some(status) || last.remarks.as_ref() != Some(remarks)
                })
                && let Some(first) = group.targets.first()
            {
                let mut reference = identity(&first.link);
                reference["projectId"] = first.thread["projectId"].clone();
                self.inner.host.refresh_views(&reference);
            }
            let read = self.read_group(&mut passes, group, fingerprint.as_ref(), &mut held);
            if let Err(failure) = read {
                eprintln!(
                    "pull request watch check failed for {}: {failure:?}",
                    group.key
                );
            }
        }
        self.send_held(&mut passes, held);
    }

    /// A full read of a thread's watched pull requests, after its agent merged
    /// or closed one.
    fn read_thread_watches(&self, thread_id: &str) {
        let watched: Vec<(String, String)> = self
            .threads(Some(thread_id))
            .iter()
            .flat_map(|thread| {
                let project = text(&thread["projectId"]).to_string();
                visible(thread)
                    .filter(|link| !link["watch"].is_null())
                    .map(|link| (project.clone(), link_key(link)))
                    .collect::<Vec<_>>()
            })
            .collect();
        for (project, pull) in watched {
            // After any pass in flight, which may record a read from before.
            lock(&self.inner.watch.pass)
                .last_reads
                .remove(&format!("{project} {pull}"));
            self.watch_pass(&Trigger::Changed(pull));
        }
    }

    /// What one stored event asks of the watches.
    pub(crate) fn watch_event(&self, kind: &str, thread_id: &str, payload: &Value) {
        let state = &self.inner.watch;
        match kind {
            "run.updated" => {
                let ended = matches!(
                    payload["status"].as_str(),
                    Some("completed" | "failed" | "cancelled" | "interrupted" | "rolled_back")
                );
                // A run can stop before its command reports that it ended.
                if !ended {
                    return;
                }
                let finished = lock(&state.finished).clone();
                let mut ends = lock(&state.agent_ends);
                if let Some(commands) = ends.get_mut(thread_id) {
                    commands.retain(|id, _| finished.contains(id));
                    if commands.is_empty() {
                        ends.remove(thread_id);
                    }
                }
            }
            "turn-item.updated" => self.command_update(thread_id, payload),
            // A watch's first read is its baseline, so it reads now; so does
            // one a push or rerun cleared of its checks answer.
            "thread.pull-request-synced" => {
                let unread: Vec<String> = {
                    let passes = lock(&state.pass);
                    let mut unread = Vec::new();
                    for link in visible(payload) {
                        let watch = &link["watch"];
                        if watch.is_null()
                            || passes.seen.contains(&life_key(thread_id, link, watch))
                                && watch.get("checksPending").is_some()
                        {
                            continue;
                        }
                        let pull = link_key(link);
                        if !unread.contains(&pull) {
                            unread.push(pull);
                        }
                    }
                    unread
                };
                for pull in unread {
                    self.watch_pass(&Trigger::Changed(pull));
                }
            }
            _ => {}
        }
    }

    /// Notes a merge or close command, and reads the thread's watches as one
    /// ends.
    fn command_update(&self, thread_id: &str, item: &Value) {
        let state = &self.inner.watch;
        let id = text(&item["id"]).to_string();
        if lock(&state.finished).contains(&id) {
            return;
        }
        let closes = match item["type"].as_str() {
            Some("command_execution") => {
                let input = text(&item["input"]);
                commands::closes_or_merges(input).then(|| commands::closed_by(input))
            }
            Some("dynamic_tool") => {
                commands::merged_by_tool(text(&item["toolName"]), &item["input"])
            }
            _ => None,
        };
        let remove = || {
            let mut ends = lock(&state.agent_ends);
            if let Some(commands) = ends.get_mut(thread_id) {
                commands.remove(&id);
                if commands.is_empty() {
                    ends.remove(thread_id);
                }
            }
        };
        let Some(closes) = closes else {
            // An update can show `auto` after an earlier one counted it.
            remove();
            return;
        };
        lock(&state.agent_ends)
            .entry(thread_id.to_string())
            .or_default()
            .insert(id.clone(), closes);
        if matches!(
            item["status"].as_str(),
            Some("pending" | "running" | "waiting")
        ) {
            return;
        }
        lock(&state.finished).insert(id.clone());
        // Some providers report a command that failed as completed.
        let succeeded = item["status"] == "completed"
            && match item["type"].as_str() {
                Some("command_execution") => !commands::command_failed(item),
                _ => item["output"]["isError"] != true,
            };
        if !succeeded {
            remove();
        }
        self.read_thread_watches(thread_id);
        remove();
    }
}
