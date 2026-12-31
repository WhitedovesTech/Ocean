//! `pullRequests.*` reads (`PullRequestService.ts`): which checkout serves a
//! reference, listings across projects, and how long each answer is kept.

#![allow(
    clippy::result_large_err,
    reason = "a refusal carries the reply it sends"
)]

use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex, PoisonError},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::{Value, json};

use crate::{
    github_client,
    pr_github::{self as github, Failure, Gh, Held, Reason},
    pr_list,
    pr_projects::{self, Project},
    pr_write,
    state::AppState,
};

const MINUTE: Duration = Duration::from_secs(60);
const TEN_MINUTES: Duration = Duration::from_secs(600);
/// Long enough that "held" answers outlive any page that shows them.
const DAY: Duration = Duration::from_secs(86_400);

pub(crate) type Reply = Result<Value, Value>;

/// Answers kept for a while; identical reads asked at once are made once.
struct Shared {
    held: Held<Value>,
    flights: Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

impl Shared {
    fn new(capacity: usize) -> Self {
        Self {
            held: Held::new(capacity),
            flights: Mutex::default(),
        }
    }

    fn read(
        &self,
        key: &str,
        ttl: impl Fn(&Value) -> Duration,
        load: impl FnOnce() -> Reply,
    ) -> Reply {
        if let Some(value) = self.held.get(key) {
            return Ok(value);
        }
        let flights = || self.flights.lock().unwrap_or_else(PoisonError::into_inner);
        let flight = flights().entry(key.to_string()).or_default().clone();
        let _flying = flight.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(value) = self.held.get(key) {
            return Ok(value);
        }
        let result = load();
        if let Ok(value) = &result {
            self.held.put(key.to_string(), value.clone(), ttl(value));
        }
        flights().remove(key);
        result
    }
}

struct Caches {
    detail: Shared,
    /// The last detail answered, served while a newer one is read.
    last_detail: Held<Value>,
    /// The last summary answered, which `summary` returns without reading.
    last_summary: Held<Value>,
    summary: Shared,
    stack: Shared,
    preview: Shared,
    checks: Shared,
    activity: Shared,
    diff: Shared,
    viewed: Shared,
    breakdown: Shared,
    artifacts: Shared,
    stats: Held<Value>,
    list: Shared,
}

static CACHES: LazyLock<Caches> = LazyLock::new(|| Caches {
    detail: Shared::new(128),
    last_detail: Held::new(128),
    last_summary: Held::new(128),
    summary: Shared::new(128),
    stack: Shared::new(128),
    preview: Shared::new(128),
    checks: Shared::new(128),
    activity: Shared::new(128),
    diff: Shared::new(128),
    viewed: Shared::new(128),
    breakdown: Shared::new(128),
    artifacts: Shared::new(16),
    stats: Held::new(2_048),
    list: Shared::new(64),
});

/// Drops what is held about one pull request, or everything.
pub(crate) fn forget(reference: Option<&Value>) {
    let caches = &*CACHES;
    let scope = reference.map(|reference| {
        scope_of(
            reference["host"].as_str().unwrap_or_default(),
            reference["repository"].as_str().unwrap_or_default(),
            reference["number"].as_u64().unwrap_or_default(),
        )
    });
    let keyed = [
        &caches.detail.held,
        &caches.last_detail,
        &caches.last_summary,
        &caches.summary.held,
        &caches.stack.held,
        &caches.preview.held,
        &caches.checks.held,
        &caches.activity.held,
        &caches.diff.held,
        &caches.viewed.held,
        &caches.breakdown.held,
        &caches.artifacts.held,
    ];
    for held in keyed {
        match &scope {
            // A reference without a host names every host's repository.
            Some(scope) => held.forget(|key| {
                key.split('\0')
                    .next()
                    .is_some_and(|found| found.ends_with(scope.as_str()))
            }),
            None => held.clear(),
        }
    }
    if reference.is_none() {
        forget_listings();
    }
}

/// Drops every listing, as after a change. A refresh of one pull request keeps
/// them, as Node does.
pub(crate) fn forget_listings() {
    CACHES.stats.clear();
    CACHES.list.held.clear();
}

/// What the viewer has ticked off can change outside Ocean.
pub(crate) fn forget_viewed() {
    CACHES.viewed.held.clear();
}

fn scope_of(host: &str, repository: &str, number: u64) -> String {
    format!(
        "{}/{}#{number}",
        host.to_lowercase(),
        repository.trim().to_lowercase()
    )
}

/// Account choices decide who reads which repository, so a change drops what
/// was read as the previous account.
fn follow_account_choices(state: &AppState) {
    static CHOICES: Mutex<Option<String>> = Mutex::new(None);
    let choices = state.settings.snapshot().settings["sourceControlHosts"].to_string();
    let mut held = CHOICES.lock().unwrap_or_else(PoisonError::into_inner);
    if held.as_ref().is_some_and(|held| *held != choices) {
        crate::pr_held::forget();
        forget(None);
    }
    *held = Some(choices);
}

pub(crate) fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |now| u64::try_from(now.as_millis()).unwrap_or(u64::MAX))
}

pub(crate) fn operation_error(operation: &str, detail: &str) -> Value {
    json!({"_tag": "PullRequestOperationError", "operation": operation, "detail": detail})
}

const MISSING_TOOL: &str = "No GitHub credential on the server. Set GH_TOKEN, or install the GitHub CLI (https://cli.github.com/) and run `gh auth login`.";
const NOT_SIGNED_IN: &str = "GitHub has no working credential for this host. Run `gh auth login`, or check the account and hosts in Settings → Source control & issues.";

/// What a host nobody can use needs, else GitHub's own words.
pub(crate) fn provider_detail(failure: &Failure) -> &str {
    match failure.reason {
        Reason::MissingTool => MISSING_TOOL,
        Reason::Unauthenticated => NOT_SIGNED_IN,
        _ => &failure.detail,
    }
}

pub(crate) fn wire(operation: &str, failure: &Failure) -> Value {
    let unavailable = |reason: &str, requirement: &str| {
        json!({"_tag": "PullRequestUnavailableError", "reason": reason, "provider": "github",
               "requirement": requirement})
    };
    match failure.reason {
        Reason::MissingTool => unavailable("cli-missing", MISSING_TOOL),
        Reason::Unauthenticated => unavailable("cli-unauthenticated", NOT_SIGNED_IN),
        reason => {
            let mut error = operation_error(operation, &failure.detail);
            if reason == Reason::NotFound {
                error["reason"] = json!("not-found");
            }
            error
        }
    }
}

/// The checkout a reference reads through and the number it names.
#[derive(Clone)]
struct Target {
    project: Project,
    number: u64,
    /// The key every cache files this reference under.
    key: String,
}

fn target(state: &AppState, payload: &Value) -> Result<Target, Value> {
    let project = pr_projects::require(state, payload)?;
    let number = payload["number"].as_u64().unwrap_or_default();
    let fingerprint =
        github_client::credential(state, &project.host, Some(&project.repository), false)
            .map_or(0, |held| github::fingerprint(&held.token));
    let key = format!(
        "{}\0{}\0{}\0{fingerprint}",
        scope_of(&project.host, &project.repository, number),
        project.id,
        payload["expectedAccountId"].as_str().unwrap_or_default(),
    );
    Ok(Target {
        project,
        number,
        key,
    })
}

fn gh<'a>(state: &'a AppState, project: &'a Project, urgent: bool) -> Gh<'a> {
    Gh {
        state,
        host: &project.host,
        repository: &project.repository,
        urgent,
    }
}

impl Target {
    fn gh<'a>(&'a self, state: &'a AppState, urgent: bool) -> Gh<'a> {
        gh(state, &self.project, urgent)
    }
}

/// Refuses a request routed to an account other than the signed-in one.
fn verify_account(state: &AppState, payload: &Value) -> Result<(), Value> {
    let Some(expected) = payload["expectedAccountId"].as_str() else {
        return Ok(());
    };
    let rejected = || {
        operation_error(
            "routeIdentity",
            "The signed-in account could not be verified before starting the operation.",
        )
    };
    let project = pr_projects::require(state, payload).map_err(|_| rejected())?;
    let host = payload["host"].as_str().map(str::to_lowercase);
    let identity = gh(state, &project, true).identity();
    if host.as_deref() != Some(project.host.as_str())
        || !identity.is_ok_and(|identity| identity.account_id == expected)
    {
        return Err(rejected());
    }
    Ok(())
}

fn routing_identity(state: &AppState, payload: &Value) -> Reply {
    let host = payload["host"].as_str().unwrap_or_default().to_lowercase();
    let projects = pr_projects::list(state, None, Some(&host)).map_err(|_| list_error())?;
    if projects.is_empty() {
        return Err(pr_projects::unavailable(&[]));
    }
    let identity = Gh {
        state,
        host: &host,
        repository: payload["repository"].as_str().unwrap_or_default().trim(),
        urgent: true,
    }
    .identity()
    .map_err(|failure| wire("routeIdentity", &failure))?;
    Ok(
        json!({"accountId": identity.account_id, "viewer": identity.login, "host": host,
               "provider": "github"}),
    )
}

fn routing(state: &AppState, payload: &Value) -> Reply {
    let found = target(state, payload)?;
    let identity = found
        .gh(state, true)
        .identity()
        .map_err(|failure| wire("routeIdentity", &failure))?;
    Ok(json!({"host": found.project.host, "provider": "github",
              "accountId": identity.account_id, "viewer": identity.login,
              "projectTitle": found.project.title,
              "workspaceRoot": found.project.workspace_root}))
}

pub(crate) fn list_error() -> Value {
    operation_error("listProjects", "The project list could not be read.")
}

/// A summary as `summary` answers it, from GitHub's or from a detail.
fn summary_reply(project: &Project, found: &Value, observed: u64) -> Value {
    let mut summary = json!({
        "provider": "github",
        "projectId": project.id,
        "repository": project.repository,
        "number": found["number"],
        "title": found["title"],
        "url": found["url"],
        "state": found["state"],
        "headBranch": found["headBranch"],
        "baseBranch": found["baseBranch"],
        "closedAt": found["closedAt"],
        "mergedAt": found["mergedAt"],
        "updatedAt": found["updatedAt"],
        "observedAt": observed,
    });
    for key in [
        "isDraft",
        "author",
        "additions",
        "deletions",
        "changedFiles",
        "reviewDecision",
        "checksState",
        "mergeability",
        "stack",
        "autoMergeEnabled",
        "autoMergeMethod",
        "mergeQueue",
        "headSha",
    ] {
        if let Some(value) = found.get(key) {
            summary[key] = value.clone();
        }
    }
    summary
}

/// The summary a change of state answers with.
pub(crate) fn action_reply(project: &Project, summary: &Value) -> Value {
    summary_reply(project, summary, now_millis())
}

/// Keeps the newer of two readings of one pull request.
fn record_summary(key: &str, next: &Value) {
    let older = CACHES
        .last_summary
        .get(key)
        .is_some_and(|held| next["updatedAt"].as_str() < held["updatedAt"].as_str());
    if !older {
        CACHES.last_summary.put(key.to_string(), next.clone(), DAY);
    }
}

fn summary(state: &AppState, payload: &Value) -> Reply {
    let found = target(state, payload)?;
    if payload["allowStale"] != false
        && let Some(held) = CACHES.last_summary.get(&found.key)
    {
        return Ok(held);
    }
    let value = CACHES.summary.read(
        &found.key,
        |_| MINUTE,
        || {
            let summary = found
                .gh(state, false)
                .summary(found.number)
                .map_err(|failure| wire("summary", &failure))?;
            Ok(summary_reply(&found.project, &summary, now_millis()))
        },
    )?;
    record_summary(&found.key, &value);
    Ok(value)
}

/// The summary a background sync reads (`recoverTransientFailure: false`):
/// the one held only when it is of a merged pull request. A failure keeps what
/// GitHub said of it; `None` when another read's failure was shared.
pub(crate) fn synced_summary(
    state: &AppState,
    reference: &Value,
) -> Result<Value, (Value, Option<Failure>)> {
    follow_account_choices(state);
    let found = target(state, reference).map_err(|error| (error, None))?;
    if let Some(held) = CACHES
        .last_summary
        .get(&found.key)
        .filter(|held| held["state"] == "merged")
    {
        return Ok(held);
    }
    let mut failed = None;
    let value = CACHES.summary.read(
        &found.key,
        |_| MINUTE,
        || {
            let summary = found
                .gh(state, false)
                .summary(found.number)
                .map_err(|failure| {
                    let error = wire("summary", &failure);
                    failed = Some(failure);
                    error
                })?;
            Ok(summary_reply(&found.project, &summary, now_millis()))
        },
    );
    match value {
        Ok(value) => {
            record_summary(&found.key, &value);
            Ok(value)
        }
        Err(error) => Err((error, failed)),
    }
}

/// The stack without each layer's details, which the sync does not keep.
pub(crate) fn synced_stack(
    state: &AppState,
    reference: &Value,
) -> Result<Value, (Value, Option<Failure>)> {
    let found = target(state, reference).map_err(|error| (error, None))?;
    found
        .gh(state, false)
        .stack(found.number, false)
        .map_err(|failure| (wire("stack", &failure), Some(failure)))
}

/// What a watch reads of a pull request, keeping what GitHub said of a
/// failure.
pub(crate) type Watched<T> = Result<T, (Value, Option<Failure>)>;

/// The full detail, read now or joined to the read in flight
/// (`allowStale: false`).
pub(crate) fn watched_detail(state: &AppState, reference: &Value) -> Watched<Value> {
    let found = target(state, reference).map_err(|error| (error, None))?;
    let value = read_detail(state, &found).map_err(|error| (error, None))?;
    CACHES.last_detail.put(found.key, value.clone(), DAY);
    Ok(value)
}

/// The remarks and threads as the conversation read gives them; a later page
/// is read afresh.
pub(crate) fn watched_activity(
    state: &AppState,
    reference: &Value,
    cursor: Option<&Value>,
) -> Watched<Value> {
    let found = target(state, reference).map_err(|error| (error, None))?;
    let mut failed = None;
    let mut read = || {
        found
            .gh(state, false)
            .conversation_remarks(found.number, cursor)
            .map_err(|failure| {
                let error = wire("activity", &failure);
                failed = Some(failure);
                error
            })
    };
    let value = match cursor {
        Some(_) => read(),
        None => CACHES
            .activity
            .read(&format!("{}conversation", found.key), |_| MINUTE, read),
    };
    value.map_err(|error| (error, failed))
}

pub(crate) fn watched_thread_comments(
    state: &AppState,
    reference: &Value,
    thread_id: &str,
    cursor: &str,
) -> Watched<Value> {
    let found = target(state, reference).map_err(|error| (error, None))?;
    found
        .gh(state, false)
        .conversation_thread_comments(found.number, thread_id, cursor)
        .map_err(|failure| (wire("threadComments", &failure), Some(failure)))
}

pub(crate) fn watched_fingerprint(
    state: &AppState,
    reference: &Value,
) -> Watched<Option<(String, String)>> {
    let found = target(state, reference).map_err(|error| (error, None))?;
    found
        .gh(state, false)
        .watch_fingerprint(found.number)
        .map_err(|failure| (wire("watchFingerprint", &failure), Some(failure)))
}

fn stack(state: &AppState, payload: &Value) -> Reply {
    let found = target(state, payload)?;
    CACHES.stack.read(
        &found.key,
        |_| MINUTE,
        || {
            found
                .gh(state, false)
                .stack(found.number, true)
                .map_err(|failure| wire("stack", &failure))
        },
    )
}

/// Stacks a pull request on the open ones below it, as Node's `linkStack` does.
/// Not a client method: the agent tools call it.
fn link_stack(state: &AppState, payload: &Value) -> Reply {
    let found = target(state, payload)?;
    let stack = found
        .gh(state, true)
        .link_stack(found.number)
        .map_err(|failure| wire("linkStack", &failure))?;
    // Every layer's held stack is stale now, not just this one's.
    for layer in stack["layers"].as_array().into_iter().flatten() {
        let number = layer["number"].as_u64().unwrap_or_default();
        forget(Some(&json!({"host": found.project.host,
            "repository": found.project.repository, "number": number})));
        forget_listings();
        let scope = crate::linked_threads::refresh_scope(&found.project, &json!(number));
        crate::linked_threads::emit_refresh(Some(scope), Some("mutation"));
    }
    Ok(stack)
}

fn capabilities() -> Value {
    json!({
        "diff": true,
        "comment": true,
        "actions": pr_list::ACTIONS,
        "mergeMethods": ["merge", "squash", "rebase"],
        "deleteBranch": true,
        "updateMethods": ["merge", "rebase"],
        "search": true,
        "reactions": true,
        "mentions": true,
        "referenceSigils": ["#"],
        "viewedFiles": "host",
        "review": {"inlineComment": true, "rangeComment": true, "reply": true, "resolve": true,
                   "verdicts": ["comment", "approve", "request-changes"]},
        "reviewers": {"request": true, "listCandidates": true, "searchCandidates": true},
        "edit": {"changeRequest": true, "comment": true, "maintainerEdits": true},
        "artifacts": true,
        "stacks": true,
        "stackActions": true,
        "stackAutoMerge": true,
        "labels": true,
        "checksAlwaysReport": true,
        "withheldFileDiff": true,
    })
}

fn detail_ttl(value: &Value) -> Duration {
    if value["state"] == "merged" {
        TEN_MINUTES
    } else {
        MINUTE
    }
}

/// A newer detail reading whose state or draft flag differs from the last one
/// has the linked threads' snapshots read again.
fn note_reading(state: &AppState, project: &Project, number: u64, read: &Value, observed: u64) {
    /// State, draft flag, last change and when it was read.
    type Reading = (Value, Value, String, u64);
    static READINGS: LazyLock<Mutex<HashMap<String, Reading>>> = LazyLock::new(Mutex::default);
    let next = (
        read["state"].clone(),
        read["isDraft"].clone(),
        read["updatedAt"].as_str().unwrap_or_default().to_string(),
        observed,
    );
    let scope = scope_of(&project.host, &project.repository, number);
    let changed = {
        let mut readings = READINGS.lock().unwrap_or_else(PoisonError::into_inner);
        let current = readings.get(&scope);
        let supersedes = current.is_none_or(|(state, _, updated, seen)| {
            !(*state == "merged" && next.0 != "merged")
                && if next.2 == *updated {
                    next.3 >= *seen
                } else {
                    next.2 > *updated
                }
        });
        if !supersedes {
            return;
        }
        let changed =
            current.is_none_or(|(state, draft, _, _)| *state != next.0 || *draft != next.1);
        if readings.len() >= 512 {
            readings.clear();
        }
        readings.insert(scope, next);
        changed
    };
    if changed {
        let key = json!({"host": project.host, "repository": project.repository, "number": number});
        crate::pull_watch::state_changed(state, &key);
    }
}

fn detail_uncached(state: &AppState, found: &Target) -> Reply {
    let gh = found.gh(state, true);
    let mut read = gh
        .detail(found.number)
        .map_err(|failure| wire("detail", &failure))?;
    let observed = now_millis();
    let viewer = gh.viewer().ok();
    let project = &found.project;
    note_reading(state, project, found.number, &read, observed);
    let mut detail = json!({
        "provider": "github",
        "capabilities": capabilities(),
        "projectId": project.id,
        "projectTitle": project.title,
        "workspaceRoot": project.workspace_root,
        "repository": project.repository,
        "observedAt": observed,
    });
    for key in [
        "number",
        "title",
        "body",
        "url",
        "author",
        "state",
        "isDraft",
        "mergeability",
        "additions",
        "deletions",
        "changedFiles",
        "headBranch",
        "headRepositoryNameWithOwner",
        "baseBranch",
        "createdAt",
        "updatedAt",
        "mergedAt",
        "closedAt",
        "reviewers",
        "labels",
        "checks",
        "mergeCapabilities",
        "viewerPermissions",
        "baseComparison",
        "behindBy",
        "autoMergeEnabled",
        "autoMergeMethod",
        "mergeQueue",
        "maintainerCanModify",
        "workflowApprovalsRequired",
        "mergeQueueRemoval",
        "reviewDecision",
    ] {
        if let Some(value) = read.get_mut(key) {
            detail[key] = value.take();
        }
    }
    for key in ["headSha", "mergeCommitSha", "mergedBy"] {
        if let Some(value) = read.get_mut(key).filter(|value| !value.is_null()) {
            detail[key] = value.take();
        }
    }
    if let Some(viewer) = viewer {
        detail["viewer"] = json!(viewer);
    }
    Ok(detail)
}

/// Reads the detail, or joins the read in flight, and files what else it tells.
fn read_detail(state: &AppState, found: &Target) -> Reply {
    let value = CACHES.detail.read(&found.key, detail_ttl, || {
        let value = detail_uncached(state, found)?;
        if CACHES.checks.held.get(&found.key).is_none() {
            CACHES.checks.held.put(
                found.key.clone(),
                checks_reply(&value, value["observedAt"].as_u64().unwrap_or_default()),
                Duration::from_secs(15),
            );
        }
        CACHES.stats.put(
            found.key.clone(),
            json!({"projectId": value["projectId"], "host": found.project.host,
                   "repository": value["repository"], "number": value["number"],
                   "additions": value["additions"], "deletions": value["deletions"]}),
            MINUTE,
        );
        Ok(value)
    })?;
    let summary = detail_summary(&found.key, &value);
    record_summary(&found.key, &summary);
    Ok(value)
}

fn detail_summary(key: &str, detail: &Value) -> Value {
    // A detail carries no review or check summary, so the last one stays.
    let mut summary = CACHES.last_summary.get(key).unwrap_or_else(|| json!({}));
    for name in [
        "provider",
        "projectId",
        "repository",
        "number",
        "title",
        "url",
        "state",
        "isDraft",
        "author",
        "additions",
        "deletions",
        "changedFiles",
        "mergeability",
        "headBranch",
        "baseBranch",
        "closedAt",
        "mergedAt",
        "updatedAt",
        "observedAt",
    ] {
        summary[name] = detail[name].clone();
    }
    summary
}

fn detail(state: &Arc<AppState>, payload: &Value) -> Reply {
    let found = target(state, payload)?;
    let held = CACHES.last_detail.get(&found.key);
    if payload["allowStale"] != false
        && let Some(held) = held
    {
        if CACHES.detail.held.get(&found.key).is_none() {
            let state = state.clone();
            std::thread::spawn(move || {
                if let Ok(value) = read_detail(&state, &found) {
                    CACHES.last_detail.put(found.key, value, DAY);
                }
            });
        }
        return Ok(held);
    }
    let value = read_detail(state, &found)?;
    CACHES.last_detail.put(found.key, value.clone(), DAY);
    Ok(value)
}

fn checks_reply(detail: &Value, observed: u64) -> Value {
    let mut checks = json!({"state": detail["state"], "checks": detail["checks"],
                            "observedAt": observed});
    if let Some(required) = detail.get("workflowApprovalsRequired") {
        checks["workflowApprovalsRequired"] = required.clone();
    }
    checks
}

fn checks(state: &AppState, payload: &Value) -> Reply {
    let found = target(state, payload)?;
    CACHES.checks.read(
        &found.key,
        |_| Duration::from_secs(15),
        || {
            let read = found
                .gh(state, false)
                .checked(found.number)
                .map_err(|failure| wire("checks", &failure))?;
            Ok(checks_reply(&read, now_millis()))
        },
    )
}

fn preview_fields(value: &Value) -> Value {
    let mut preview = json!({});
    for key in [
        "projectId",
        "repository",
        "number",
        "title",
        "url",
        "author",
        "state",
        "isDraft",
        "createdAt",
    ] {
        preview[key] = value[key].clone();
    }
    preview
}

fn preview(state: &AppState, payload: &Value) -> Reply {
    let found = target(state, payload)?;
    if let Some(detail) = CACHES.detail.held.get(&found.key) {
        return Ok(preview_fields(&detail));
    }
    CACHES.preview.read(&found.key, detail_ttl, || {
        let mut read = found
            .gh(state, false)
            .preview(found.number)
            .map_err(|failure| wire("preview", &failure))?;
        read["projectId"] = json!(found.project.id);
        read["repository"] = json!(found.project.repository);
        Ok(preview_fields(&read))
    })
}

/// A listing's rows answer a preview before anyone asks GitHub for one.
pub(crate) fn seed_previews(state: &AppState, entries: &[Value]) {
    for entry in entries.iter().take(64).rev() {
        if let Ok(found) = target(state, entry)
            && CACHES.preview.held.get(&found.key).is_none()
        {
            let preview = preview_fields(entry);
            let ttl = detail_ttl(&preview);
            CACHES.preview.held.put(found.key, preview, ttl);
        }
    }
}

fn read_activity(state: &AppState, found: &Target) -> Reply {
    CACHES.activity.read(
        &found.key,
        |_| {
            let merged = CACHES
                .last_summary
                .get(&found.key)
                .is_some_and(|held| held["state"] == "merged");
            if merged { TEN_MINUTES } else { MINUTE }
        },
        || {
            found
                .gh(state, true)
                .activity(found.number)
                .map_err(|failure| wire("activity", &failure))
        },
    )
}

fn thread_comments(state: &AppState, payload: &Value) -> Reply {
    let found = target(state, payload)?;
    found
        .gh(state, false)
        .thread_comments(
            found.number,
            payload["threadId"].as_str().unwrap_or_default(),
            payload["cursor"].as_str().unwrap_or_default(),
        )
        .map_err(|failure| wire("threadComments", &failure))
}

/// A host reads a commit's diff from the repository, so a named commit is only
/// the one the pull request's own list gives for it.
fn listed_commit(
    state: &AppState,
    found: &Target,
    payload: &Value,
    operation: &str,
) -> Result<Option<String>, Value> {
    let Some(wanted) = payload["commit"].as_str().map(str::to_lowercase) else {
        return Ok(None);
    };
    let activity = read_activity(state, found)?;
    let sha = (7..=64).contains(&wanted.len()) && wanted.bytes().all(|b| b.is_ascii_hexdigit());
    let listed: Vec<&str> = activity["commits"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|commit| commit["oid"].as_str())
        .filter(|oid| sha && oid.to_lowercase().starts_with(&wanted))
        .collect();
    match listed[..] {
        [oid] => Ok(Some(oid.to_string())),
        _ => {
            let mut error =
                operation_error(operation, "This commit is not part of the change request.");
            error["reason"] = json!("not-found");
            Err(error)
        }
    }
}

fn read_diff(
    state: &AppState,
    found: &Target,
    cursor: Option<&str>,
    commit: Option<&str>,
    path: Option<&str>,
) -> Reply {
    // A push changes the diff, so the pull request's last change is part of the key.
    let updated = match commit {
        None => CACHES
            .last_summary
            .get(&found.key)
            .map(|held| held["updatedAt"].to_string()),
        Some(_) => None,
    };
    let key = format!("{}\0{}", found.key, json!([cursor, commit, updated, path]));
    let ttl = if commit.is_some() {
        TEN_MINUTES
    } else {
        MINUTE
    };
    CACHES.diff.read(
        &key,
        |_| ttl,
        || {
            found
                .gh(state, false)
                .diff(found.number, path, cursor, commit)
                .map_err(|failure| wire("diff", &failure))
        },
    )
}

/// `POST /api/pull-requests/diff`.
pub(crate) fn diff(state: &AppState, payload: &Value) -> Reply {
    follow_account_choices(state);
    let found = target(state, payload)?;
    let commit = listed_commit(state, &found, payload, "diff")?;
    read_diff(
        state,
        &found,
        payload["cursor"].as_str(),
        commit.as_deref(),
        payload["path"].as_str(),
    )
}

fn file_contents(state: &AppState, payload: &Value) -> Reply {
    let found = target(state, payload)?;
    let commit = listed_commit(state, &found, payload, "diffFileContents")?;
    let field = |key: &str| payload[key].as_str().unwrap_or_default();
    let (change, old, new) = (field("changeType"), field("oldPath"), field("newPath"));
    // Reading a pull request does not grant reading the repository with the
    // project's credential, so only its changed files open.
    let mut cursor: Option<String> = None;
    let mut walked = 0;
    loop {
        let slice = read_diff(state, &found, cursor.as_deref(), commit.as_deref(), None)?;
        let changed = crate::pr_diff::file_paths(slice["patch"].as_str().unwrap_or_default())
            .iter()
            .any(|(from, to)| from == old && to == new);
        if changed {
            break;
        }
        walked += 1;
        cursor = slice["nextCursor"].as_str().map(str::to_string);
        if cursor.is_none() || walked >= 1_000 {
            let mut error = operation_error(
                "diffFileContents",
                "This file is not part of the change request.",
            );
            error["reason"] = json!("not-found");
            return Err(error);
        }
    }
    found
        .gh(state, false)
        .file_contents(found.number, commit.as_deref(), change, old, new)
        .map_err(|failure| wire("diffFileContents", &failure))
}

fn files_viewed(state: &AppState, payload: &Value) -> Reply {
    let found = target(state, payload)?;
    CACHES.viewed.read(
        &found.key,
        |_| Duration::from_secs(15),
        || {
            found
                .gh(state, false)
                .files_viewed(found.number)
                .map_err(|failure| wire("filesViewed", &failure))
        },
    )
}

fn change_breakdown(state: &AppState, payload: &Value) -> Reply {
    let found = target(state, payload)?;
    CACHES.breakdown.read(&found.key, detail_ttl, || {
        found
            .gh(state, false)
            .change_breakdown(found.number)
            .map_err(|failure| wire("changeBreakdown", &failure))
    })
}

/// The host's reports as read: `{items, hasNextPage}`. An agent reads these
/// rows whole; the socket method narrows them to what the app shows.
pub(crate) fn artifact_reports(state: &AppState, payload: &Value) -> Reply {
    let found = target(state, payload)?;
    let page = payload["page"].as_u64().unwrap_or(1);
    let sha = payload["headSha"].as_str();
    let key = format!("{}\0{}", found.key, json!([page, sha]));
    CACHES.artifacts.read(
        &key,
        |_| MINUTE,
        || {
            found
                .gh(state, false)
                .artifacts(found.number, page, sha)
                .map_err(|failure| wire("artifacts", &failure))
        },
    )
}

fn artifacts(state: &AppState, payload: &Value) -> Reply {
    let mut read = artifact_reports(state, payload)?;
    let more = read["hasNextPage"].take();
    let items = read["items"]
        .as_array_mut()
        .map(std::mem::take)
        .unwrap_or_default();
    let wanted = &payload["html"];
    if wanted.is_object() {
        let report = items.iter().find(|item| {
            item["number"] == wanted["number"] && item["updatedAt"] == wanted["updatedAt"]
        });
        let html = report.and_then(|report| report.get("html"));
        return Ok(json!({"items": [], "hasNextPage": more, "html": html}));
    }
    let items: Vec<Value> = items
        .into_iter()
        .map(|item| {
            let updated = item.get("html").map(|_| &item["updatedAt"]);
            json!({"number": item["number"], "name": item["name"], "author": item["author"],
                   "commitSha": item["commitSha"], "markdown": item["markdown"],
                   "htmlUpdatedAt": updated})
        })
        .collect();
    Ok(json!({"items": items, "hasNextPage": more}))
}

fn reviewer_candidates(state: &AppState, payload: &Value) -> Reply {
    const OPERATION: &str = "reviewerCandidates";
    let found = target(state, payload)?;
    let gh = found.gh(state, true);
    let permissions = gh
        .permissions(found.number)
        .map_err(|failure| wire(OPERATION, &failure))?;
    if permissions["requestReviewers"] != true {
        return Err(operation_error(
            OPERATION,
            "You need write access on this repository to ask for a review.",
        ));
    }
    gh.reviewer_candidates(found.number, payload["query"].as_str())
        .map_err(|failure| wire(OPERATION, &failure))
}

fn label_candidates(state: &AppState, payload: &Value) -> Reply {
    const OPERATION: &str = "labelCandidates";
    let found = target(state, payload)?;
    let gh = found.gh(state, true);
    let permissions = gh
        .permissions(found.number)
        .map_err(|failure| wire(OPERATION, &failure))?;
    if permissions["labels"] == false {
        return Err(operation_error(
            OPERATION,
            "You need triage access on this repository to change its labels.",
        ));
    }
    gh.label_candidates(found.number)
        .map_err(|failure| wire(OPERATION, &failure))
}

/// The guide saved for this pull request.
pub(crate) fn stored_guide(state: &AppState, project: &Project, number: u64) -> Reply {
    let failed = || operation_error("reviewGuide", "Could not read the stored review guide.");
    let Some(path) = state.db_path.as_deref() else {
        return Ok(Value::Null);
    };
    let database = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|_| failed())?;
    let guide: Option<String> = database
        .query_row(
            "SELECT guide_json FROM pull_request_review_guides
             WHERE host = ?1 AND repository = ?2 AND number = ?3",
            (
                project.host.to_lowercase(),
                project.repository.to_lowercase(),
                i64::try_from(number).unwrap_or_default(),
            ),
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| failed())?;
    match guide {
        Some(text) => serde_json::from_str(&text).map_err(|_| failed()),
        None => Ok(Value::Null),
    }
}

fn review_guide(state: &Arc<AppState>, payload: &Value) -> Reply {
    let project = pr_projects::require(state, payload).map_err(|_| {
        operation_error(
            "reviewGuide",
            "Could not identify this pull request's host.",
        )
    })?;
    let number = payload["number"].as_u64().unwrap_or_default();
    let guide = stored_guide(state, &project, number)?;
    let detail = detail(state, payload)?;
    let head = detail.get("headSha").cloned().unwrap_or(Value::Null);
    let run = crate::review_guide::run(&project.host, &project.repository, number);
    Ok(json!({"guide": guide, "run": run, "currentHeadSha": head}))
}

fn stats(state: &AppState, payload: &Value) -> Reply {
    let refs = payload["refs"].as_array().map_or(&[][..], Vec::as_slice);
    let targets: Vec<Target> = refs
        .iter()
        .filter_map(|reference| target(state, reference).ok())
        .collect();
    let mut held = Vec::new();
    let mut missing: Vec<&Target> = Vec::new();
    for found in &targets {
        match CACHES.stats.get(&found.key) {
            Some(stat) => held.push(stat),
            None if missing.iter().any(|other| other.key == found.key) => {}
            None => missing.push(found),
        }
    }
    for stat in pr_list::stats(state, missing.iter().map(|t| (&t.project, t.number)))? {
        if let Some(found) = missing.iter().find(|found| {
            stat["projectId"] == found.project.id.as_str()
                && stat["host"] == found.project.host.as_str()
                && stat["repository"] == found.project.repository.as_str()
                && stat["number"] == found.number
        }) {
            CACHES.stats.put(found.key.clone(), stat.clone(), MINUTE);
        }
        held.push(stat);
    }
    Ok(json!({"stats": held}))
}

fn list(state: &AppState, payload: &Value) -> Reply {
    CACHES.list.read(
        &payload.to_string(),
        |_| Duration::from_secs(30),
        || pr_list::list(state, payload),
    )
}

/// The reads of `pullRequests.*`.
pub(crate) fn answer(state: &Arc<AppState>, tag: &str, payload: &Value) -> Reply {
    follow_account_choices(state);
    let method = tag.strip_prefix("pullRequests.").unwrap_or(tag);
    match method {
        "list" => return list(state, payload),
        "listStats" => return stats(state, payload),
        "filterOptions" => return pr_list::filter_options(state, payload),
        "routingIdentity" => return routing_identity(state, payload),
        _ => {}
    }
    verify_account(state, payload)?;
    match method {
        "routing" => routing(state, payload),
        "summary" => summary(state, payload),
        "stack" => stack(state, payload),
        "detail" => detail(state, payload),
        "preview" => preview(state, payload),
        "checks" => checks(state, payload),
        "activity" => read_activity(state, &target(state, payload)?),
        "artifacts" => artifacts(state, payload),
        "reviewGuide" => review_guide(state, payload),
        "linkStack" => link_stack(state, payload),
        "generateReviewGuide" => crate::review_guide::generate(state, payload).map(|mut reply| {
            // Only the agent tool says whether this call started the run.
            if let Some(reply) = reply.as_object_mut() {
                reply.remove("started");
            }
            reply
        }),
        "threadComments" => thread_comments(state, payload),
        "diffFileContents" => file_contents(state, payload),
        "filesViewed" => files_viewed(state, payload),
        "changeBreakdown" => change_breakdown(state, payload),
        "reviewerCandidates" => reviewer_candidates(state, payload),
        "labelCandidates" => label_candidates(state, payload),
        "runAction"
        | "update"
        | "comment"
        | "updateComment"
        | "submitReview"
        | "replyToThread"
        | "setThreadResolution"
        | "setReaction"
        | "requestReviewers"
        | "setLabels"
        | "setFilesViewed" => pr_write::answer(state, method, payload),
        _ => Err(operation_error(method, "This server cannot do that yet.")),
    }
}
