//! `issues.*` (`IssueService.ts`, `GitHubIssueTracker.ts`). Linear and Jira are
//! read and changed by their own modules.

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{LazyLock, Mutex, OnceLock, PoisonError},
    time::{Duration, Instant},
};

use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};

use crate::{
    fan_out,
    github_auth::CredentialError,
    github_client::{self, ApiError},
    github_queries as queries, issue_json as read, jira, linear, repo_identity,
    state::AppState,
    storage::Store,
    time, tracker,
};

mod agent;

pub(crate) use agent::{link_metadata, project_scope, resolve_url};

const DETAIL_TTL: Duration = Duration::from_secs(30);
/// Scopes read at once, and projects looked up at once.
const SCOPE_CONCURRENCY: usize = 4;

#[derive(Clone)]
struct Scope {
    project_id: String,
    project_title: String,
    tracker: String,
    host: String,
    scope: String,
    /// The Linear or Jira account the scope is read with, after the first.
    account: Option<String>,
}

impl Scope {
    fn standalone(&self) -> bool {
        self.tracker != "github"
    }

    fn capabilities(&self) -> Value {
        if self.standalone() {
            tracker::capabilities(&self.tracker)
        } else {
            capabilities()
        }
    }

    /// One read of a scope serves every project on it; also the cursor's name.
    fn list_key(&self) -> String {
        let scope = self.scope.to_lowercase();
        match &self.account {
            None => format!("{} {scope}", self.host),
            Some(account) => format!("{} {account}/{scope}", self.host),
        }
    }

    fn viewer_key(&self) -> String {
        match &self.account {
            None => self.host.clone(),
            Some(account) => format!("{} {account}", self.host),
        }
    }
}

/// Why the tracker did not answer, in the words Node uses.
struct Failure {
    tracker: String,
    reason: &'static str,
    detail: String,
    retry_at: Option<i64>,
}

impl Failure {
    fn new(reason: &'static str, detail: &str) -> Self {
        Self {
            tracker: "github".to_string(),
            reason,
            detail: detail.to_string(),
            retry_at: None,
        }
    }

    /// What Linear or Jira answered with.
    fn from_tracker(tracker: &str, failure: tracker::Failure) -> Self {
        let detail = match failure.detail.trim() {
            "" => "The issue tracker request failed.",
            detail => detail,
        };
        Self {
            tracker: tracker.to_string(),
            retry_at: failure.retry_at,
            ..Self::new(failure.reason, detail)
        }
    }

    fn not_found() -> Self {
        Self::new("not-found", "GitHub could not find the requested issue.")
    }

    fn unreadable(operation: &str) -> Self {
        let detail = format!("GitHub returned an unreadable {operation} response.");
        Self::new("failed", &detail)
    }

    fn from_api(operation: &str, error: &ApiError) -> Self {
        let reason = match error {
            ApiError::Credential(CredentialError::CliMissing) => "missing-tool",
            ApiError::Credential(CredentialError::NotSignedIn | CredentialError::HostDisabled)
            | ApiError::Unauthorized => "unauthenticated",
            ApiError::RateLimited(_) | ApiError::Paused(_) => "rate-limited",
            ApiError::NotFound => "not-found",
            ApiError::Unreadable => return Self::unreadable(operation),
            _ => "failed",
        };
        let detail = match reason {
            "missing-tool" => "GitHub CLI is not installed.",
            "unauthenticated" => "GitHub authentication is unavailable. Sign in and retry.",
            "rate-limited" => "GitHub API rate limit exceeded.",
            "not-found" => "GitHub could not find the requested issue.",
            _ => "The GitHub issue request failed.",
        };
        let mut failure = Self::new(reason, detail);
        failure.retry_at = match error {
            ApiError::RateLimited(retry_at) => *retry_at,
            ApiError::Paused(retry_at) => Some(*retry_at),
            _ => None,
        };
        failure
    }

    fn unusable(&self) -> bool {
        matches!(self.reason, "missing-tool" | "unauthenticated")
    }

    fn to_error(&self, operation: &str) -> Value {
        if self.unusable() {
            let reason = if self.reason == "missing-tool" {
                "tool-missing"
            } else {
                "unauthenticated"
            };
            return json!({"_tag": "IssueUnavailableError", "reason": reason,
                          "tracker": self.tracker});
        }
        let mut error = operation_error(operation, &self.detail);
        if matches!(self.reason, "not-found" | "rate-limited") {
            error["reason"] = json!(self.reason);
        }
        if let Some(at) = self.retry_at {
            error["retryAt"] = json!(at);
        }
        error
    }
}

fn operation_error(operation: &str, detail: &str) -> Value {
    json!({"_tag": "IssueOperationError", "operation": operation, "detail": detail})
}

fn unsupported(operation: &str, what: &str) -> Value {
    operation_error(operation, &format!("This tracker does not support {what}."))
}

fn tracker_unsupported() -> Value {
    json!({"_tag": "IssueUnavailableError", "reason": "tracker-unsupported"})
}

fn text<'a>(value: &'a Value, name: &str) -> &'a str {
    value[name].as_str().unwrap_or_default()
}

fn capabilities() -> Value {
    json!({"create": true, "edit": true, "comment": true, "labels": true, "assignees": true,
           "reactions": true, "templates": true, "linkedPullRequests": true, "events": true,
           "search": true})
}

/// A project's Linear or Jira binding.
struct Binding {
    tracker: String,
    account: Option<String>,
    scopes: Vec<String>,
}

fn bound_elsewhere(db_path: PathBuf) -> rusqlite::Result<HashMap<String, Binding>> {
    let connection = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut statement = connection.prepare(
        "SELECT project_id, tracker, account_id, scope, additional_scopes FROM issue_tracker_bindings",
    )?;
    let rows = statement.query_map([], |row| {
        let mut scopes = vec![row.get::<_, String>(3)?];
        let more: Vec<String> = serde_json::from_str(&row.get::<_, String>(4)?).unwrap_or_default();
        scopes.extend(more);
        let binding = Binding {
            tracker: row.get(1)?,
            account: row.get(2)?,
            scopes,
        };
        Ok((row.get::<_, String>(0)?, binding))
    })?;
    rows.collect()
}

struct Listed {
    supported: Vec<Scope>,
    /// `(host, tracker, project)` of trackers this server cannot browse.
    unimplemented: Vec<(String, String, String)>,
}

fn read_projects(state: &AppState) -> Result<Vec<Value>, Value> {
    let unread = || operation_error("listProjects", "The project list could not be read.");
    let db_path = state.db_path.clone().ok_or_else(unread)?;
    Store::open(&db_path)
        .and_then(|store| store.read_projects())
        .map_err(|_| unread())
}

/// Where each project's issues live: a bound tracker, then its repositories.
fn list_projects(
    state: &AppState,
    project_id: Option<&str>,
    excluded: &Value,
) -> Result<Listed, Value> {
    let projects = read_projects(state)?;
    let bindings = state
        .db_path
        .clone()
        .and_then(|db_path| bound_elsewhere(db_path).ok())
        .ok_or_else(|| {
            let detail = "The project's issue tracker binding could not be read.";
            operation_error("listProjects", detail)
        })?;
    let mut listed = Listed {
        supported: Vec::new(),
        unimplemented: Vec::new(),
    };
    let projects: Vec<Value> = projects
        .into_iter()
        .filter(|project| {
            let id = text(project, "id");
            project_id.is_none_or(|wanted| wanted == id)
                && !excluded
                    .as_array()
                    .is_some_and(|excluded| excluded.iter().any(|value| value == id))
        })
        .collect();
    let identities = fan_out::map(&projects, SCOPE_CONCURRENCY, |project| {
        repo_identity::resolve(state, text(project, "workspaceRoot"))
    });
    for (project, identity) in projects.iter().zip(identities) {
        let id = text(project, "id");
        let entry = |tracker: &str, host: &str, scope: String, account: Option<String>| Scope {
            project_id: id.to_string(),
            project_title: text(project, "title").to_string(),
            tracker: tracker.to_string(),
            host: host.to_string(),
            scope,
            account,
        };
        // The tracker bound in Settings leads, as the one chosen for the project.
        if let Some(binding) = bindings.get(id)
            && let Some(host) = tracker::host(&binding.tracker)
        {
            for scope in &binding.scopes {
                let account = binding.account.clone();
                listed
                    .supported
                    .push(entry(&binding.tracker, host, scope.clone(), account));
            }
        }
        let Some(identity) = identity else {
            continue;
        };
        let host = identity.host().to_string();
        let Some(primary) = identity.display_name.clone() else {
            continue;
        };
        if !identity.github {
            if let Some(tracker) = repo_identity::other_forge(&identity.remote_url) {
                listed
                    .unimplemented
                    .push((host, tracker.to_string(), id.to_string()));
            }
            continue;
        }
        let mut scopes = vec![primary];
        // A fork's `origin` has issues of its own.
        if let Some(origin) = identity.fork_origin()
            && !origin.eq_ignore_ascii_case(&scopes[0])
        {
            scopes.push(origin);
        }
        for scope in scopes {
            listed.supported.push(entry("github", &host, scope, None));
        }
    }
    Ok(listed)
}

/// The checkout that serves a reference, and whether the reference is one of
/// the project's own repositories; others are read-only.
fn require_project(state: &AppState, payload: &Value) -> Result<(Scope, bool), Value> {
    let listed = list_projects(state, Some(text(payload, "projectId")), &Value::Null)?;
    let tracker = text(payload, "tracker");
    let host = payload["host"]
        .as_str()
        .map(|host| host.trim().to_lowercase());
    let scope = text(payload, "scope").trim();
    let on_tracker = || listed.supported.iter().filter(|s| s.tracker == tracker);
    // A project with no binding, the No project included, still serves a
    // tracker's references with its first account.
    if on_tracker().next().is_none()
        && let Some(served) = tracker::host(tracker)
    {
        let id = text(payload, "projectId");
        let project = read_projects(state)?
            .into_iter()
            .find(|project| project["id"] == id)
            .filter(|_| host.as_ref().is_none_or(|host| host == served))
            .ok_or_else(tracker_unsupported)?;
        let project = Scope {
            project_id: id.to_string(),
            project_title: text(&project, "title").to_string(),
            tracker: tracker.to_string(),
            host: served.to_string(),
            scope: scope.to_string(),
            account: None,
        };
        return Ok((project, true));
    }
    let on_host: Vec<&Scope> = on_tracker()
        .filter(|s| host.as_ref().is_none_or(|host| *host == s.host))
        .collect();
    let own = on_host
        .iter()
        .find(|candidate| candidate.scope.eq_ignore_ascii_case(scope));
    let served = own.or(on_host.first()).ok_or_else(tracker_unsupported)?;
    let mut served = (*served).clone();
    served.scope = scope.to_string();
    Ok((served, own.is_some()))
}

fn require_writable(state: &AppState, payload: &Value, operation: &str) -> Result<Scope, Value> {
    let (project, writable) = require_project(state, payload)?;
    if writable {
        return Ok(project);
    }
    let detail = "This issue belongs to a repository outside the selected project and cannot be changed from here.";
    let mut error = operation_error(operation, detail);
    error["reason"] = json!("read-only");
    Err(error)
}

/// `owner/name`, refused when GitHub could not address it.
fn repository(scope: &str) -> Result<(&str, &str), Failure> {
    let refused = || {
        Failure::new(
            "failed",
            "A repository was named that GitHub cannot address.",
        )
    };
    let (owner, name) = scope.split_once('/').ok_or_else(refused)?;
    let fine = owner
        .bytes()
        .next()
        .is_some_and(|b| b.is_ascii_alphanumeric())
        && owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && !name.is_empty()
        && !matches!(name, "." | "..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
    fine.then_some((owner, name)).ok_or_else(refused)
}

struct Issue<'a> {
    owner: &'a str,
    name: &'a str,
    number: i32,
}

impl Issue<'_> {
    fn path(&self) -> String {
        format!("repos/{}/{}/issues/{}", self.owner, self.name, self.number)
    }

    fn variables(&self) -> Value {
        json!({"owner": self.owner, "name": self.name, "number": self.number})
    }
}

fn issue<'a>(scope: &'a str, key: &str) -> Result<Issue<'a>, Failure> {
    let (owner, name) = repository(scope)?;
    let digits = !key.starts_with('0') && key.bytes().all(|b| b.is_ascii_digit());
    let number = key.parse().ok().filter(|_| digits);
    Ok(Issue {
        owner,
        name,
        number: number.ok_or_else(Failure::not_found)?,
    })
}

struct Call<'a> {
    state: &'a AppState,
    host: &'a str,
    operation: &'static str,
    /// Somebody is waiting for a write, so a background pause does not hold it.
    urgent: bool,
}

impl Call<'_> {
    fn graphql(&self, query: (&str, &str), variables: Value) -> Result<Value, ApiError> {
        github_client::graphql(self.state, self.host, self.urgent, query, variables)
    }

    fn query(&self, query: (&str, &str), variables: Value) -> Result<Value, Failure> {
        self.graphql(query, variables)
            .map_err(|error| Failure::from_api(self.operation, &error))
    }

    /// The repository part of an answer.
    fn repository(&self, mut data: Value) -> Result<Value, Failure> {
        match data.get_mut("repository") {
            Some(repository) => Ok(repository.take()),
            None => Err(Failure::unreadable(self.operation)),
        }
    }

    /// Statuses are a github.com preview; where refused, the older query runs.
    fn with_statuses(
        &self,
        with: (&str, &str),
        without: (&str, &str),
        variables: &Value,
    ) -> Result<(Value, bool), Failure> {
        if self.host.eq_ignore_ascii_case("github.com") {
            match self.graphql(with, variables.clone()) {
                Ok(data) => return Ok((data, true)),
                Err(error) if refuses_statuses(&error) => {}
                Err(error) => return Err(Failure::from_api(self.operation, &error)),
            }
        }
        Ok((self.query(without, variables.clone())?, false))
    }

    fn rest(&self, method: &str, path: &str, body: &Value) -> Result<Value, Failure> {
        let answer = github_client::rest(self.state, self.host, None, method, path, Some(body))
            .map_err(|error| Failure::from_api(self.operation, &error))?;
        Ok(answer.json().unwrap_or_default())
    }
}

fn refuses_statuses(error: &ApiError) -> bool {
    let ApiError::Failed { messages, .. } = error else {
        return false;
    };
    messages.iter().any(|message| {
        let message = message.to_lowercase();
        message.contains("planningstatus")
            || message.contains("viewercansetstatus")
            || message
                .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                .any(|word| word == "status")
    })
}

struct Detail {
    at: Instant,
    issue: Value,
}

static DETAILS: LazyLock<Mutex<HashMap<String, Detail>>> = LazyLock::new(Default::default);

fn detail_key(project: &Scope, key: &str) -> String {
    let account = project.account.as_deref().unwrap_or_default();
    [
        &project.tracker,
        &project.host,
        account,
        &project.scope,
        key,
    ]
    .join(" ")
    .to_lowercase()
}

fn forget(project: &Scope, key: &str) {
    DETAILS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&detail_key(project, key));
}

/// Finishes the pages of labels, assignees and linked pull requests, since an
/// edit replaces whole sets.
fn complete(call: &Call, target: &Issue, raw: &mut Value) -> Result<(), Failure> {
    let incomplete = |detail| Failure::new("failed", detail);
    let mut seen = Vec::new();
    let sets = ["labels", "assignees", "closedByPullRequestsReferences"];
    let mut pages: Vec<Value> = sets
        .iter()
        .map(|set| raw[*set]["pageInfo"].clone())
        .collect();
    while pages.iter().any(|page| page["hasNextPage"] == true) {
        let cursors: Vec<Value> = pages
            .iter()
            .map(|page| {
                if page["hasNextPage"] == true {
                    page["endCursor"].clone()
                } else {
                    Value::Null
                }
            })
            .collect();
        let stuck = pages
            .iter()
            .zip(&cursors)
            .any(|(page, cursor)| page["hasNextPage"] == true && cursor.is_null());
        if stuck || seen.contains(&cursors) {
            return Err(incomplete(
                "GitHub did not return complete issue labels, assignees or linked pull requests.",
            ));
        }
        seen.push(cursors.clone());
        let mut variables = target.variables();
        for (name, value) in [
            ("labelsCursor", &cursors[0]),
            ("assigneesCursor", &cursors[1]),
            ("closingPullRequestsCursor", &cursors[2]),
        ] {
            variables[name] = value.clone();
        }
        variables["withLabels"] = json!(!cursors[0].is_null());
        variables["withAssignees"] = json!(!cursors[1].is_null());
        variables["withClosingPullRequests"] = json!(!cursors[2].is_null());
        let data = call.query(queries::ISSUE_COLLECTIONS, variables)?;
        let next = &data["repository"]["issue"];
        if next.is_null() {
            return Err(Failure::not_found());
        }
        for (index, set) in sets.iter().enumerate() {
            if cursors[index].is_null() {
                continue;
            }
            if next[*set].is_null() {
                return Err(incomplete(match index {
                    0 => "GitHub did not return complete issue labels.",
                    1 => "GitHub did not return complete issue assignees.",
                    _ => "GitHub did not return complete linked pull requests.",
                }));
            }
            pages[index] = next[*set]["pageInfo"].clone();
            let more = next[*set]["nodes"].as_array().cloned().unwrap_or_default();
            if let Some(nodes) = raw[*set]["nodes"].as_array_mut() {
                nodes.extend(more);
            }
        }
    }
    Ok(())
}

fn read_issue(call: &Call, scope: &str, key: &str) -> Result<Value, Failure> {
    let target = issue(scope, key)?;
    let (mut data, with_status) = call.with_statuses(
        queries::ISSUE_DETAIL_WITH_STATUS,
        queries::ISSUE_DETAIL,
        &target.variables(),
    )?;
    if data["repository"]["issue"].is_null() {
        return Err(Failure::not_found());
    }
    let mut raw = data["repository"]["issue"].take();
    complete(call, &target, &mut raw)?;
    read::detail(&data, &raw, with_status).ok_or_else(|| Failure::unreadable(call.operation))
}

fn read_one(state: &AppState, project: &Scope, key: &str) -> Result<Value, Failure> {
    let account = project.account.as_deref();
    let tracked = |failure| Failure::from_tracker(&project.tracker, failure);
    match project.tracker.as_str() {
        "linear" => linear::detail(state, account, key).map_err(tracked),
        "jira" => jira::detail(state, account, key).map_err(tracked),
        _ => {
            let call = Call {
                state,
                host: &project.host,
                operation: "getIssue",
                urgent: false,
            };
            read_issue(&call, &project.scope, key)
        }
    }
}

fn detail(state: &AppState, payload: &Value) -> Result<Value, Value> {
    let (project, writable) = require_project(state, payload)?;
    let key = text(payload, "key");
    if payload["refresh"] == true {
        forget(&project, key);
    }
    let cache_key = detail_key(&project, key);
    let cached = DETAILS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&cache_key)
        .filter(|detail| detail.at.elapsed() < DETAIL_TTL)
        .map(|detail| detail.issue.clone());
    let issue = match cached {
        Some(issue) => issue,
        None => {
            let issue =
                read_one(state, &project, key).map_err(|failure| failure.to_error("detail"))?;
            let mut details = DETAILS.lock().unwrap_or_else(PoisonError::into_inner);
            if details.len() >= 512 {
                details.clear();
            }
            details.insert(
                cache_key,
                Detail {
                    at: Instant::now(),
                    issue: issue.clone(),
                },
            );
            issue
        }
    };
    Ok(described(issue, &project, writable))
}

/// A tracker's answer, placed in the project that read it.
fn described(mut issue: Value, project: &Scope, writable: bool) -> Value {
    for (name, value) in [
        ("tracker", json!(project.tracker)),
        ("host", json!(project.host)),
        ("scope", json!(project.scope)),
        ("projectId", json!(project.project_id)),
        ("projectTitle", json!(project.project_title)),
        ("writable", json!(writable)),
        ("capabilities", project.capabilities()),
    ] {
        issue[name] = value;
    }
    issue
}

/// Quoted, so no character in it can start a search qualifier of its own.
fn quoted(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

fn search_query(payload: &Value, scope: &str, viewer: Option<&str>) -> String {
    let state = text(payload, "state");
    let sort = payload["sort"].as_str().unwrap_or("updated");
    let mut terms = vec!["is:issue".to_string(), format!("repo:{}", scope.trim())];
    if state != "all" {
        terms.push(format!("is:{state}"));
    }
    if let Some(viewer) = viewer {
        let qualifier = match text(payload, "involvement") {
            "assigned" => "assignee",
            "authored" => "author",
            _ => "mentions",
        };
        terms.push(format!("{qualifier}:{viewer}"));
    }
    for label in payload["labels"].as_array().into_iter().flatten() {
        terms.push(format!(
            "label:{}",
            quoted(label.as_str().unwrap_or_default())
        ));
    }
    if let Some(assignee) = payload["assignee"].as_str() {
        terms.push(format!("assignee:{}", quoted(assignee)));
    }
    terms.push(format!("sort:{sort}-desc"));
    terms.extend(text(payload, "query").split_whitespace().map(quoted));
    terms.join(" ")
}

fn list_issues(
    call: &Call,
    payload: &Value,
    scope: &str,
    viewer: Option<&str>,
    cursor: Option<&str>,
) -> Result<(Vec<Value>, Option<String>), Failure> {
    repository(scope)?;
    let limit = payload["limit"].as_u64().unwrap_or(50).clamp(1, 100);
    let mut variables = json!({"q": search_query(payload, scope, viewer), "rows": limit});
    if let Some(cursor) = cursor {
        variables["cursor"] = json!(cursor);
    }
    let (data, _) = call.with_statuses(
        queries::ISSUE_SEARCH_WITH_STATUS,
        queries::ISSUE_SEARCH,
        &variables,
    )?;
    read::search(&data).ok_or_else(|| Failure::unreadable(call.operation))
}

/// The account involvement filters compare against.
fn viewer_of(state: &AppState, scope: &Scope) -> Result<String, Failure> {
    let account = scope.account.as_deref();
    let tracked = |failure| Failure::from_tracker(&scope.tracker, failure);
    match scope.tracker.as_str() {
        "linear" => linear::viewer(state, account).map_err(tracked),
        "jira" => jira::viewer(state, account).map_err(tracked),
        _ => {
            let call = Call {
                state,
                host: &scope.host,
                operation: "getViewer",
                urgent: false,
            };
            let data = call.query(queries::ISSUE_VIEWER, json!({}))?;
            data["viewer"]["login"]
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| Failure::unreadable("getViewer"))
        }
    }
}

type Page = (Vec<Value>, Option<String>);

fn list_one(
    state: &AppState,
    payload: &Value,
    scope: &Scope,
    viewer: Option<&str>,
    cursor: Option<&str>,
    limit: u64,
) -> Result<Page, Failure> {
    let account = scope.account.as_deref();
    let tracked = |failure| Failure::from_tracker(&scope.tracker, failure);
    let team = &scope.scope;
    match scope.tracker.as_str() {
        "linear" => {
            linear::list(state, account, payload, team, viewer, cursor, limit).map_err(tracked)
        }
        "jira" => jira::list(state, account, payload, team, cursor, limit).map_err(tracked),
        _ => {
            let call = Call {
                state,
                host: &scope.host,
                operation: "listIssues",
                urgent: false,
            };
            list_issues(&call, payload, team, viewer, cursor)
        }
    }
}

/// When a tracker's time was, whichever way it wrote it.
fn instant(written: &str) -> i64 {
    time::parse_iso_utc_ms(written)
        .or_else(|| time::parse_iso_utc_ms(&written.replace('Z', ".000Z")))
        .unwrap_or(i64::MIN)
}

fn list(state: &AppState, payload: &Value) -> Result<Value, Value> {
    let listed = list_projects(
        state,
        payload["projectId"].as_str(),
        &payload["excludeProjectIds"],
    )?;
    let only = payload["host"].as_str().map(str::to_lowercase);
    let involvement = payload["involvement"].as_str().unwrap_or("all");
    // Worktrees of one repository are separate projects; each is read once.
    let mut scopes: Vec<(String, &Scope)> = Vec::new();
    for scope in &listed.supported {
        let key = scope.list_key();
        if only.as_ref().is_none_or(|host| *host == scope.host)
            && !scopes.iter().any(|(found, _)| *found == key)
        {
            scopes.push((key, scope));
        }
    }

    let mut trackers: Vec<(String, Value)> = Vec::new();
    let mut counted: Vec<(&str, &str)> = Vec::new();
    for project in &listed.supported {
        let key = (project.host.as_str(), project.project_id.as_str());
        // Every host is named, so a narrowed page can switch to another.
        if counted.contains(&key) {
            continue;
        }
        counted.push(key);
        match trackers.iter_mut().find(|(host, _)| *host == project.host) {
            Some((_, summary)) => {
                let count = summary["projectCount"].as_u64().unwrap_or(0) + 1;
                summary["projectCount"] = json!(count);
            }
            None => trackers.push((
                project.host.clone(),
                json!({"tracker": project.tracker, "host": project.host, "projectCount": 1,
                       "capabilities": project.capabilities(), "configured": true,
                       "detail": null}),
            )),
        }
    }

    let mut entries: Vec<Value> = Vec::new();
    let mut errors: Vec<Value> = Vec::new();
    let mut cursors = serde_json::Map::new();
    let mut unusable: HashMap<String, String> = HashMap::new();
    let mut usable: Vec<String> = Vec::new();
    let limit = payload["limit"].as_u64().unwrap_or(50);
    // A continuation names the scopes it wants.
    let asked: Vec<(&String, &Scope, Option<&str>)> = scopes
        .iter()
        .map(|(key, scope)| (key, *scope, payload["cursors"][key.as_str()].as_str()))
        .filter(|(_, _, cursor)| !payload["cursors"].is_object() || cursor.is_some())
        .collect();
    // Scopes read by one account ask who it is once.
    type Viewer = Result<String, (&'static str, String)>;
    let viewers: HashMap<String, OnceLock<Viewer>> = asked
        .iter()
        .filter(|_| involvement != "all")
        .map(|(_, scope, _)| (scope.viewer_key(), OnceLock::new()))
        .collect();
    let pages = fan_out::map(&asked, SCOPE_CONCURRENCY, |(_, scope, cursor)| {
        let viewer = viewers.get(&scope.viewer_key()).map(|held| {
            held.get_or_init(|| {
                viewer_of(state, scope).map_err(|failure| (failure.reason, failure.detail))
            })
        });
        match viewer {
            Some(Err((reason, detail))) => Err(Failure::new(reason, detail)),
            viewer => {
                let viewer = viewer.and_then(|viewer| viewer.as_deref().ok());
                list_one(state, payload, scope, viewer, *cursor, limit)
            }
        }
    });
    for ((key, scope, cursor), page) in asked.iter().zip(pages) {
        let (key, cursor) = (*key, *cursor);
        match page {
            Err(failure) => {
                if let Some(cursor) = cursor {
                    cursors.insert(key.clone(), json!(cursor));
                }
                if failure.unusable() {
                    unusable.insert(scope.host.clone(), failure.detail.clone());
                } else {
                    usable.push(scope.host.clone());
                }
                // A fork reads two repositories; the failure names its own.
                let forked = listed.supported.iter().any(|other| {
                    other.project_id == scope.project_id && other.scope != scope.scope
                });
                let title = if forked {
                    format!("{} ({})", scope.project_title, scope.scope)
                } else {
                    scope.project_title.clone()
                };
                errors.push(json!({"projectId": scope.project_id, "projectTitle": title,
                                   "message": failure.detail}));
            }
            Ok((items, next)) => {
                usable.push(scope.host.clone());
                for mut item in items {
                    item["tracker"] = json!(scope.tracker);
                    item["host"] = json!(scope.host);
                    item["scope"] = json!(scope.scope);
                    item["projectId"] = json!(scope.project_id);
                    item["projectTitle"] = json!(scope.project_title);
                    entries.push(item);
                }
                if let Some(next) = next {
                    cursors.insert(key.clone(), json!(next));
                }
            }
        }
    }
    for (host, summary) in &mut trackers {
        if let Some(detail) = unusable.get(host)
            && !usable.contains(host)
        {
            summary["configured"] = json!(false);
            summary["detail"] = json!(detail);
        }
    }
    let mut elsewhere: Vec<(&str, &str, Vec<&str>)> = Vec::new();
    for (host, tracker, project) in &listed.unimplemented {
        match elsewhere.iter_mut().find(|(found, _, _)| found == host) {
            Some((_, _, projects)) if !projects.contains(&project.as_str()) => {
                projects.push(project);
            }
            Some(_) => {}
            None => elsewhere.push((host, tracker, vec![project])),
        }
    }
    for (host, tracker, projects) in elsewhere {
        let summary = json!({"tracker": tracker, "host": host, "projectCount": projects.len(),
            "capabilities": null, "configured": false,
            "detail": "Issues cannot be browsed for this host yet."});
        match trackers.iter_mut().find(|(found, _)| found == host) {
            Some(entry) => entry.1 = summary,
            None => trackers.push((host.to_string(), summary)),
        }
    }
    let field = if payload["sort"] == "created" {
        "createdAt"
    } else {
        "updatedAt"
    };
    entries.sort_by(|a, b| {
        let (a, b) = (text(a, field), text(b, field));
        instant(b).cmp(&instant(a)).then_with(|| b.cmp(a))
    });
    let viewers: serde_json::Map<String, Value> = viewers
        .into_iter()
        .filter_map(|(host, viewer)| Some((host, json!(viewer.into_inner()?.ok()?))))
        .collect();
    let read: Vec<Value> = scopes
        .iter()
        .map(|(_, s)| {
            json!({"projectId": s.project_id, "tracker": s.tracker, "host": s.host, "scope": s.scope})
        })
        .collect();
    let trackers: Vec<Value> = trackers.into_iter().map(|(_, summary)| summary).collect();
    Ok(
        json!({"viewers": viewers, "trackers": trackers, "entries": entries, "errors": errors,
              "nextCursors": cursors, "scopes": read}),
    )
}

fn comments(state: &AppState, payload: &Value) -> Result<Value, Value> {
    let (project, _) = require_project(state, payload)?;
    if project.standalone() {
        let account = project.account.as_deref();
        let (key, cursor) = (text(payload, "key"), text(payload, "cursor"));
        let page = match project.tracker.as_str() {
            "linear" => linear::comments(state, account, key, cursor),
            _ => jira::comments(state, account, key, cursor),
        };
        return page.map_err(|failure| {
            Failure::from_tracker(&project.tracker, failure).to_error("comments")
        });
    }
    let call = Call {
        state,
        host: &project.host,
        operation: "getComments",
        urgent: false,
    };
    let page = || -> Result<Value, Failure> {
        let target = issue(&project.scope, text(payload, "key"))?;
        let mut variables = target.variables();
        variables["cursor"] = payload["cursor"].clone();
        let data = call.query(queries::ISSUE_COMMENTS, variables)?;
        if data["repository"]["issue"].is_null() {
            return Err(Failure::not_found());
        }
        read::comments_page(&data).ok_or_else(|| Failure::unreadable(call.operation))
    };
    page().map_err(|failure| failure.to_error("comments"))
}

fn templates(state: &AppState, payload: &Value) -> Result<Value, Value> {
    let (project, _) = require_project(state, payload)?;
    if project.tracker == "jira" {
        return Err(unsupported("templates", "issue templates"));
    }
    if project.tracker == "linear" {
        let account = project.account.as_deref();
        return linear::templates(state, account, &project.scope).map_err(|failure| {
            Failure::from_tracker(&project.tracker, failure).to_error("templates")
        });
    }
    let call = Call {
        state,
        host: &project.host,
        operation: "listTemplates",
        urgent: false,
    };
    let templates = || -> Result<Value, Failure> {
        let (owner, name) = repository(&project.scope)?;
        let variables = json!({"owner": owner, "name": name});
        let data = call.query(queries::ISSUE_TEMPLATES, variables)?;
        let repository = call.repository(data)?;
        if repository.is_null() {
            return Err(Failure::not_found());
        }
        read::templates(&repository).map_err(|detail| Failure::new("failed", detail))
    };
    templates().map_err(|failure| failure.to_error("templates"))
}

fn candidates(state: &AppState, payload: &Value) -> Result<Value, Value> {
    let (project, _) = require_project(state, payload)?;
    if project.standalone() {
        let account = project.account.as_deref();
        let query = Some(text(payload, "query").trim()).filter(|query| !query.is_empty());
        let found = match project.tracker.as_str() {
            "linear" => linear::candidates(state, account, &project.scope),
            _ => jira::candidates(state, account, &project.scope, query),
        };
        return found.map_err(|failure| {
            Failure::from_tracker(&project.tracker, failure).to_error("candidates")
        });
    }
    let call = Call {
        state,
        host: &project.host,
        operation: "listCandidates",
        urgent: true,
    };
    let candidates = || -> Result<Value, Failure> {
        let (owner, name) = repository(&project.scope)?;
        let variables = json!({"owner": owner, "name": name});
        let data = call.query(queries::ISSUE_CANDIDATES, variables)?;
        let repository = call.repository(data)?;
        if repository.is_null() {
            return Err(Failure::not_found());
        }
        read::candidates(&repository).ok_or_else(|| Failure::unreadable(call.operation))
    };
    candidates().map_err(|failure| failure.to_error("candidates"))
}

fn create(state: &AppState, payload: &Value) -> Result<Value, Value> {
    let project = require_writable(state, payload, "create")?;
    if project.standalone() {
        let (account, scope) = (project.account.as_deref(), &project.scope);
        let made = match project.tracker.as_str() {
            "linear" => linear::write::create(state, account, scope, payload),
            _ => jira::write::create(state, account, scope, payload),
        };
        return made.map_err(|failure| {
            Failure::from_tracker(&project.tracker, failure).to_error("create")
        });
    }
    let call = Call {
        state,
        host: &project.host,
        operation: "create",
        urgent: true,
    };
    let create = || -> Result<Value, Failure> {
        let (owner, name) = repository(&project.scope)?;
        let body = json!({"title": payload["title"], "body": payload["body"],
            "labels": payload["labels"], "assignees": payload["assignees"]});
        let made = call.rest("POST", &format!("repos/{owner}/{name}/issues"), &body)?;
        let url = made["html_url"]
            .as_str()
            .map(str::trim)
            .filter(|u| !u.is_empty());
        match (made["number"].as_i64(), url) {
            (Some(number), Some(url)) => Ok(json!({"key": number.to_string(),
                "displayKey": format!("#{number}"), "url": url})),
            _ => Err(Failure::unreadable("create")),
        }
    };
    create().map_err(|failure| failure.to_error("create"))
}

/// The node behind an issue. REST's issue endpoints also take pull requests,
/// so this is asked before writing.
fn verified<'a>(call: &Call, scope: &'a str, key: &str) -> Result<(Issue<'a>, Value), Failure> {
    let target = issue(scope, key)?;
    let mut data = call.query(queries::ISSUE_NODE_ID, target.variables())?;
    let found = data["repository"]["issue"].take();
    if found.is_null() {
        return Err(Failure::not_found());
    }
    Ok((target, found))
}

/// Runs a write on Linear or Jira, after which the next read must ask again.
fn tracked_write(
    project: &Scope,
    key: &str,
    operation: &str,
    done: Result<(), tracker::Failure>,
) -> Result<Value, Value> {
    forget(project, key);
    done.map(|()| Value::Null)
        .map_err(|failure| Failure::from_tracker(&project.tracker, failure).to_error(operation))
}

/// Runs a write, after which the next read must ask GitHub again.
fn write(
    state: &AppState,
    project: &Scope,
    key: &str,
    service: &str,
    operation: &'static str,
    run: impl FnOnce(&Call) -> Result<(), Failure>,
) -> Result<Value, Value> {
    let call = Call {
        state,
        host: &project.host,
        operation,
        urgent: true,
    };
    let done = run(&call);
    forget(project, key);
    done.map(|()| Value::Null)
        .map_err(|failure| failure.to_error(service))
}

fn comment(state: &AppState, payload: &Value) -> Result<Value, Value> {
    let project = require_writable(state, payload, "comment")?;
    let body = text(payload, "body");
    if body.trim().is_empty() {
        return Err(operation_error("comment", "A comment needs some text."));
    }
    if payload["audience"] == "internal" && project.tracker != "jira" {
        return Err(unsupported("comment", "internal notes"));
    }
    let key = text(payload, "key");
    if project.standalone() {
        let (account, scope) = (project.account.as_deref(), &project.scope);
        let done = match project.tracker.as_str() {
            "linear" => linear::write::comment(state, account, scope, key, body),
            _ => {
                let audience = payload["audience"].as_str();
                jira::write::comment(state, account, scope, key, body, audience)
            }
        };
        return tracked_write(&project, key, "comment", done);
    }
    write(state, &project, key, "comment", "comment", |call| {
        let (target, _) = verified(call, &project.scope, key)?;
        let path = format!("{}/comments", target.path());
        call.rest("POST", &path, &json!({ "body": body }))
            .map(|_| ())
    })
}

/// Whether GitHub applied every name asked for and no other.
fn same_names(wanted: &Value, applied: &Value, field: &str) -> bool {
    let lower = |text: &str| text.trim().to_lowercase();
    let mut wanted: Vec<String> = wanted
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|name| name.as_str().map(lower))
        .collect();
    let mut applied: Vec<String> = applied
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.as_str().or_else(|| entry[field].as_str()).map(lower))
        .collect();
    for names in [&mut wanted, &mut applied] {
        names.sort();
        names.dedup();
    }
    wanted == applied
}

fn update(state: &AppState, payload: &Value) -> Result<Value, Value> {
    let project = require_writable(state, payload, "update")?;
    let mut body = json!({});
    for name in ["title", "body", "labels", "assignees"] {
        if !payload[name].is_null() {
            body[name] = payload[name].clone();
        }
    }
    if body.as_object().is_none_or(serde_json::Map::is_empty) {
        return Err(operation_error("update", "Nothing to change."));
    }
    let key = text(payload, "key");
    if project.standalone() {
        let (account, scope) = (project.account.as_deref(), &project.scope);
        let done = match project.tracker.as_str() {
            "linear" => linear::write::update(state, account, scope, key, payload),
            _ => jira::write::update(state, account, scope, key, payload),
        };
        return tracked_write(&project, key, "update", done);
    }
    write(state, &project, key, "update", "update", |call| {
        let (target, _) = verified(call, &project.scope, key)?;
        let answer = call.rest("PATCH", &target.path(), &body)?;
        // Without triage access GitHub drops these and still reports success.
        let readable = answer["labels"].is_array() && answer["assignees"].is_array();
        let dropped = [("labels", "name"), ("assignees", "login")]
            .iter()
            .any(|(set, field)| {
                !payload[*set].is_null() && !same_names(&payload[*set], &answer[*set], field)
            });
        if readable && dropped {
            let detail = "GitHub did not apply the labels or assignees. Changing them needs triage access to the repository.";
            return Err(Failure::new("failed", detail));
        }
        Ok(())
    })
}

fn set_state(state: &AppState, payload: &Value) -> Result<Value, Value> {
    let project = require_writable(state, payload, "setState")?;
    let key = text(payload, "key");
    let wanted = text(payload, "state");
    if project.standalone() {
        let (account, scope) = (project.account.as_deref(), &project.scope);
        let done = match project.tracker.as_str() {
            "linear" => linear::write::set_state(state, account, scope, key, wanted),
            _ => jira::write::set_state(state, account, scope, key, wanted),
        };
        return tracked_write(&project, key, "setState", done);
    }
    write(state, &project, key, "setState", "setState", |call| {
        let (target, node) = verified(call, &project.scope, key)?;
        let statuses = if project.host.eq_ignore_ascii_case("github.com") {
            match call.graphql(queries::ISSUE_STATUSES, target.variables()) {
                Ok(data) => read::nodes(&data["repository"]["planningStatuses"]),
                Err(error) if refuses_statuses(&error) => Vec::new(),
                Err(error) => return Err(Failure::from_api(call.operation, &error)),
            }
        } else {
            Vec::new()
        };
        let status = statuses.iter().find(|status| status["name"] == wanted);
        // Closing as a duplicate by status needs the original, which nothing
        // names, so that goes over REST.
        if let Some(status) = status
            && status["category"]["key"] != "duplicate"
        {
            let variables = json!({"issueId": node["id"], "statusId": status["id"]});
            return call.query(queries::SET_ISSUE_STATUS, variables).map(|_| ());
        }
        if status.is_none() && !statuses.is_empty() {
            let detail = format!("This repository has no \"{wanted}\" issue status.");
            return Err(Failure::new("failed", &detail));
        }
        let chosen = match status {
            Some(status) => Some(read::planning_state(status)),
            None => read::issue_states()
                .into_iter()
                .find(|state| state["name"] == wanted),
        };
        let Some(chosen) = chosen else {
            let detail = format!("A GitHub issue has no \"{wanted}\" state.");
            return Err(Failure::new("failed", &detail));
        };
        let reason = chosen["closeReason"]
            .as_str()
            .map(|reason| reason.replacen('-', "_", 1));
        // GitHub ignores a new reason unless the state changes.
        if let Some(reason) = &reason
            && node["state"] == "CLOSED"
            && node["stateReason"].as_str().map(str::to_lowercase).as_ref() != Some(reason)
        {
            let detail = "GitHub cannot change why a closed issue was closed. Reopen it, then close it again.";
            return Err(Failure::new("failed", detail));
        }
        let mut body = json!({"state": chosen["category"]});
        if let Some(reason) = reason {
            body["state_reason"] = json!(reason);
        }
        call.rest("PATCH", &target.path(), &body).map(|_| ())
    })
}

fn react(state: &AppState, payload: &Value) -> Result<Value, Value> {
    let project = require_writable(state, payload, "react")?;
    if project.tracker == "jira" {
        return Err(unsupported("react", "reactions"));
    }
    let key = text(payload, "key");
    if project.standalone() {
        let (account, scope) = (project.account.as_deref(), &project.scope);
        let done = linear::write::react(state, account, scope, key, payload);
        return tracked_write(&project, key, "react", done);
    }
    write(state, &project, key, "react", "setReaction", |call| {
        let subject = match payload["subjectId"].as_str() {
            None => verified(call, &project.scope, key)?.1["id"].clone(),
            // Node ids are global: prove the comment belongs to this issue.
            Some(comment) => {
                let target = issue(&project.scope, key)?;
                let mut variables = target.variables();
                variables["commentId"] = json!(comment);
                let data = call.query(queries::ISSUE_COMMENT_SCOPE, variables)?;
                let expected = &data["repository"]["issue"]["id"];
                if expected.is_null()
                    || data["node"]["__typename"] != "IssueComment"
                    || data["node"]["issue"]["id"] != *expected
                {
                    let detail = "The comment does not belong to the selected issue.";
                    return Err(Failure::new("failed", detail));
                }
                json!(comment)
            }
        };
        let content = read::github_reaction(text(payload, "content"));
        let variables = json!({"subjectId": subject, "content": content});
        let query = if payload["reacted"] == true {
            queries::ADD_REACTION
        } else {
            queries::REMOVE_REACTION
        };
        call.query(query, variables).map(|_| ())
    })
}

pub(crate) fn answer(state: &AppState, tag: &str, payload: &Value) -> Result<Value, Value> {
    match tag {
        "issues.list" => list(state, payload),
        // GitHub reads linked issues one at a time.
        "issues.summaries" => {
            require_project(state, payload)?;
            Err(unsupported("summaries", "reading linked issues together"))
        }
        "issues.detail" => detail(state, payload),
        "issues.comments" => comments(state, payload),
        "issues.templates" => templates(state, payload),
        "issues.candidates" => candidates(state, payload),
        "issues.create" => create(state, payload),
        "issues.comment" => comment(state, payload),
        "issues.update" => update(state, payload),
        "issues.setState" => set_state(state, payload),
        _ => react(state, payload),
    }
}
