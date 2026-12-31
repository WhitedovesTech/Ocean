//! Reading and changing pull requests, over the service the `pullRequests.*`
//! socket methods call.
//!
//! Not offered: `pull_request_create` (Git actions), `pull_request_review`
//! (placing line comments), `ci_logs` and `ci_rerun` (check logs).

use std::sync::Arc;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};

use super::{
    Call,
    context::{argument, guard_threads, store, text},
    pull_requests::{resolve, tagged, thread},
};
use crate::{
    mcp::reply::{Failure, Outcome},
    pr_service,
    source_rpc::{self, Reply},
};

pub(super) const NAMES: &[&str] = &[
    "pull_request_list",
    "pull_request_read",
    "pull_request_update",
    "pull_request_respond",
    "pull_request_merge",
];

/// Keeps one conversation page near the size of a capped CI log.
const PAGE_UNITS: usize = 32_000;
const THREAD_COMMENT_PAGES: usize = 4;

fn forge(detail: impl Into<String>) -> Failure {
    tagged("PullRequestForgeError", &detail.into())
}

pub(super) fn no_project(repository: &str) -> Failure {
    tagged(
        "PullRequestProjectNotFoundError",
        &no_project_message(repository),
    )
}

pub(super) fn no_project_message(repository: &str) -> String {
    format!(
        "No project in this environment is a checkout of {repository}, so its pull requests cannot be read here. Add one with ocean_project_create."
    )
}

/// A service error in the words its message has in Node.
pub(super) fn message(error: &Value) -> String {
    match text(error, "_tag") {
        "PullRequestOperationError" => format!(
            "Pull request operation {} failed: {}",
            text(error, "operation"),
            text(error, "detail")
        ),
        "GitManagerError" => format!(
            "Git manager failed in {}: {}",
            text(error, "operation"),
            text(error, "detail")
        ),
        "SourceControlProviderError" => format!(
            "Source control provider {} failed in {}: {}",
            text(error, "provider"),
            text(error, "operation"),
            text(error, "detail")
        ),
        "GitPullRequestNotOpenedError" => {
            let branch = text(error, "branch");
            let pushed = match (text(error, "push"), error["pushedTo"].as_str()) {
                ("pushed", Some(to)) => format!("Pushed {branch} to {to}"),
                ("pushed", None) => format!("Pushed {branch}"),
                ("not_needed", _) => format!("{branch} needed no push"),
                _ => format!("{branch} was already pushed"),
            };
            format!(
                "{pushed}, but could not open the pull request. {}",
                message(&error["cause"])
            )
        }
        "PullRequestUnavailableError" => {
            let requirement = error["requirement"].as_str();
            match text(error, "reason") {
                "cli-missing" => requirement
                    .unwrap_or("The tool this host is read through is not installed or set up.")
                    .to_string(),
                "cli-unauthenticated" => requirement
                    .unwrap_or("This host has no working credentials.")
                    .to_string(),
                "repository-without-project" => match error["host"].as_str() {
                    Some(host) => format!(
                        "No project in Ocean is on {host}. Add any {host} project to read its change requests."
                    ),
                    None => format!(
                        "{} is not a project in Ocean. Add it as a project to read its change requests.",
                        error["repository"].as_str().unwrap_or("This repository")
                    ),
                },
                _ => "Change requests cannot be browsed for this project's host yet.".to_string(),
            }
        }
        _ => error["message"]
            .as_str()
            .or_else(|| error["detail"].as_str())
            .unwrap_or_default()
            .to_string(),
    }
}

/// A socket method of the pull request service; its error as it came.
async fn ask(call: &Call<'_>, tag: &str, payload: Value) -> Result<Value, Value> {
    let state = Arc::clone(call.state);
    let reply = if tag == "pullRequests.diff" {
        source_rpc::diff(state, payload).await
    } else {
        source_rpc::answer(state, tag.to_string(), payload).await
    };
    match reply {
        Reply::Done(done) => done,
        Reply::Invalid => {
            Err(json!({"message": "The pull request request is not one Ocean can read."}))
        }
    }
}

async fn method(call: &Call<'_>, tag: &str, payload: Value) -> Result<Value, Failure> {
    ask(call, tag, payload)
        .await
        .map_err(|error| forge(message(&error)))
}

/// `ref` with more fields.
fn with(reference: &Value, more: Value) -> Value {
    let mut payload = reference.clone();
    if let (Some(payload), Value::Object(more)) = (payload.as_object_mut(), more) {
        payload.extend(more);
    }
    payload
}

fn identity(target: &Value) -> Value {
    json!({"host": target["host"], "repository": target["repository"],
           "number": target["number"], "url": target["url"]})
}

pub(super) struct Located {
    pub(super) target: Value,
    /// `{projectId, host, repository, number}`.
    pub(super) reference: Value,
}

/// Node's `locate`: the pull request the arguments name, else the one of the
/// thread's branch.
pub(super) async fn locate(call: &Call<'_>, arguments: &Value) -> Result<Located, Failure> {
    let unread = || forge("Could not read this thread's project.");
    let own = thread(call, &json!({}), unread())?;
    let project = store(call)?
        .read_projects()
        .map_err(|_| unread())?
        .into_iter()
        .find(|project| project["id"] == own["projectId"]);
    let named_repository = argument(arguments, "repository");
    let Some(project) = project else {
        return Err(no_project(named_repository.unwrap_or_default()));
    };
    let links: Vec<&Value> = own["pullRequests"]
        .as_array()
        .into_iter()
        .flatten()
        .collect();
    // Status sync sets `branchPullRequest`, so a pull request this thread just
    // opened counts too, unless it is another branch's.
    let opened = own["branchPullRequest"]
        .is_null()
        .then(|| {
            links.iter().rev().find(|link| {
                link["source"] == "created"
                    && (link["snapshot"].is_null()
                        || link["snapshot"]["headBranch"] == own["branch"])
            })
        })
        .flatten()
        .copied();
    let branch = Some(&own["branchPullRequest"])
        .filter(|branch| !branch.is_null())
        .or(opened);
    let identity = super::pull_requests::remote(call, &own).await;
    let number = arguments["number"].as_u64();
    let target_repository = named_repository.or(identity.as_ref().map(|(_, name)| name.as_str()));
    let named = match number {
        None => branch.map(|known| {
            json!({"url": known["url"], "repository": known["repository"],
                   "number": known["number"]})
        }),
        Some(number) => {
            // A number names a pull request on the project's own host when it
            // has one; links only fill in a missing host.
            let matched: Vec<&&Value> = links
                .iter()
                .filter(|link| {
                    link["source"] != "stack-dismissed"
                        && link["number"] == number
                        && identity
                            .as_ref()
                            .is_none_or(|(host, _)| text(link, "host").eq_ignore_ascii_case(host))
                        && target_repository.is_none_or(|repository| {
                            text(link, "repository").eq_ignore_ascii_case(repository)
                        })
                })
                .collect();
            Some(match matched[..] {
                [known] => json!({"url": known["url"], "repository": known["repository"],
                                  "number": known["number"]}),
                _ => json!({"number": number, "repository": target_repository}),
            })
        }
    };
    let Some(named) = named else {
        return Err(tagged(
            "PullRequestBranchHasNoneError",
            "This thread's branch has no known PR. Pass number, or open one with pull_request_create.",
        ));
    };
    let target = resolve(call, &named, &own).await?;
    let reference = json!({"projectId": project["id"], "host": target["host"],
        "repository": target["repository"], "number": target["number"]});
    // Not synced yet, so only the host knows which branch it was opened from.
    if number.is_none() && opened.is_some_and(|opened| opened["snapshot"].is_null()) {
        let summary = method(call, "pullRequests.summary", reference.clone()).await?;
        if summary["headBranch"] != own["branch"] {
            return Err(tagged(
                "PullRequestBranchHasNoneError",
                "This thread's branch has no known PR. Pass number, or open one with pull_request_create.",
            ));
        }
    }
    Ok(Located { target, reference })
}

fn invalid_cursor() -> Failure {
    tagged(
        "PullRequestCursorInvalidError",
        "This cursor is not from this tool. Pass a nextCursor from its last result.",
    )
}

fn decode_cursor(cursor: &str) -> Result<Value, Failure> {
    URL_SAFE_NO_PAD
        .decode(cursor.trim_end_matches('='))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or_else(invalid_cursor)
}

fn encode_cursor(json: &str) -> Value {
    json!(URL_SAFE_NO_PAD.encode(json))
}

/// Where one page of a read continues from.
enum Cursor {
    Diff(String),
    Artifacts {
        page: u64,
        artifact: Option<Value>,
        head: Option<String>,
    },
    Conversation {
        threads: Option<u64>,
        comments: Option<u64>,
        include_resolved: bool,
    },
}

fn read_cursor(cursor: &str) -> Result<Cursor, Failure> {
    let value = decode_cursor(cursor)?;
    let offset = |key: &str| match value.get(key) {
        Some(Value::Null) => Some(None),
        Some(offset) => offset.as_u64().map(Some),
        None => None,
    };
    if let Some(diff) = value["diff"]
        .as_str()
        .filter(|diff| !diff.trim().is_empty())
    {
        return Ok(Cursor::Diff(diff.to_string()));
    }
    if let Some(page) = value["artifacts"].as_u64().filter(|page| *page > 0) {
        return Ok(Cursor::Artifacts {
            page,
            artifact: value.get("artifact").cloned(),
            head: value["headSha"].as_str().map(String::from),
        });
    }
    match (
        offset("threads"),
        offset("comments"),
        value["includeResolved"].as_bool(),
    ) {
        (Some(threads), Some(comments), Some(include_resolved)) => Ok(Cursor::Conversation {
            threads,
            comments,
            include_resolved,
        }),
        _ => Err(invalid_cursor()),
    }
}

struct Page<'a> {
    threads: Vec<&'a Value>,
    comments: Vec<&'a Value>,
    next: Value,
}

/// Review threads come first: they hold the feedback an agent acts on. Offsets
/// index the unfiltered lists, whose order resolving a thread does not change.
fn conversation_page<'a>(
    activity: &'a Value,
    threads: Option<u64>,
    comments: Option<u64>,
    include_resolved: bool,
) -> Page<'a> {
    let list = |key: &str| activity[key].as_array().map_or(&[][..], Vec::as_slice);
    let (all_threads, all_comments) = (list("reviewThreads"), list("comments"));
    let start = |offset: Option<u64>, length: usize| {
        offset.map(|offset| usize::try_from(offset).unwrap_or(length).min(length))
    };
    let mut thread = start(threads, all_threads.len());
    let mut comment = start(comments, all_comments.len());
    let mut page = Page {
        threads: Vec::new(),
        comments: Vec::new(),
        next: Value::Null,
    };
    let mut size = 0;
    let mut fits = |item: &Value, empty: bool| {
        let next = size + item.to_string().encode_utf16().count();
        if next > PAGE_UNITS && !empty {
            return false;
        }
        size = next;
        true
    };
    while let Some(at) = thread.filter(|at| *at < all_threads.len()) {
        let next = &all_threads[at];
        if include_resolved || next["isResolved"] != true {
            if !fits(next, page.threads.is_empty()) {
                break;
            }
            page.threads.push(next);
        }
        thread = Some(at + 1);
    }
    let threads_done = thread.is_none_or(|at| at == all_threads.len());
    if threads_done {
        while let Some(at) = comment.filter(|at| *at < all_comments.len()) {
            let next = &all_comments[at];
            if !fits(next, page.threads.is_empty() && page.comments.is_empty()) {
                break;
            }
            page.comments.push(next);
            comment = Some(at + 1);
        }
    }
    if !(threads_done && comment.is_none_or(|at| at == all_comments.len())) {
        let written = |offset: Option<usize>| {
            offset.map_or_else(|| "null".to_string(), |offset| offset.to_string())
        };
        page.next = encode_cursor(&format!(
            r#"{{"threads":{},"comments":{},"includeResolved":{include_resolved}}}"#,
            written(thread),
            written(comment)
        ));
    }
    page
}

fn checks_summary(checks: &Value) -> Value {
    let (mut passed, mut skipped, mut neutral, mut pending) = (0, 0, 0, 0);
    let mut incomplete = false;
    let mut failed = Vec::new();
    for check in checks.as_array().into_iter().flatten() {
        if check["placeholder"] == true {
            incomplete = true;
            continue;
        }
        match text(check, "status") {
            "failure" | "cancelled" => failed.push(check["name"].clone()),
            "pending" | "action-required" => pending += 1,
            "skipped" => skipped += 1,
            "neutral" => neutral += 1,
            "success" => passed += 1,
            _ => {}
        }
    }
    let mut summary = json!({"passed": passed, "pending": pending, "failed": failed});
    if skipped > 0 {
        summary["skipped"] = json!(skipped);
    }
    if neutral > 0 {
        summary["neutral"] = json!(neutral);
    }
    if incomplete {
        summary["incomplete"] = json!(true);
    }
    summary
}

/// A comment as a read gives it, with the named fields it carries.
fn comment(comment: &Value, more: &[&str]) -> Value {
    let mut read = json!({"author": comment["author"]["login"], "body": comment["body"],
        "createdAt": comment["createdAt"]});
    if comment["editedAt"]
        .as_str()
        .is_some_and(|at| !at.is_empty())
    {
        read["editedAt"] = comment["editedAt"].clone();
    }
    for field in more {
        if let Some(value) = comment.get(*field) {
            read[*field] = value.clone();
        }
    }
    read
}

/// A review thread with the comments past its first page, where the host pages them.
async fn whole_thread(call: &Call<'_>, reference: &Value, review: &Value) -> Value {
    let mut comments: Vec<Value> = review["comments"].as_array().cloned().unwrap_or_default();
    let mut cursor = review["nextCommentsCursor"].clone();
    for _ in 0..THREAD_COMMENT_PAGES {
        if cursor.is_null() {
            break;
        }
        let payload = with(
            reference,
            json!({"threadId": review["id"], "cursor": cursor}),
        );
        let Ok(read) = ask(call, "pullRequests.threadComments", payload).await else {
            break;
        };
        comments.extend(read["comments"].as_array().cloned().unwrap_or_default());
        cursor = read["nextCursor"].clone();
    }
    let comments: Vec<Value> = comments.iter().map(|one| comment(one, &[])).collect();
    json!({"id": review["id"], "path": review["path"], "line": review["line"],
        "isResolved": review["isResolved"], "isOutdated": review["isOutdated"],
        "comments": comments, "moreComments": !cursor.is_null()})
}

/// One page of CI reports, or nothing where the host or the token has none.
async fn artifacts(
    call: &Call<'_>,
    reference: &Value,
    detail: &Value,
    page: u64,
    artifact: Option<&Value>,
) -> Result<Option<Value>, Failure> {
    if detail["capabilities"]["artifacts"] != true {
        return Ok(None);
    }
    let payload = with(
        reference,
        json!({"headSha": detail["headSha"], "page": page}),
    );
    let state = Arc::clone(call.state);
    let read = tokio::task::spawn_blocking(move || pr_service::artifact_reports(&state, &payload))
        .await
        .map_err(|_| forge("The request failed."))?;
    let reports = match read {
        Ok(reports) => reports,
        Err(error)
            if matches!(
                text(&error, "reason"),
                "not-found" | "provider-unsupported" | "forbidden"
            ) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(forge(message(&error))),
    };
    let mut rows: Vec<&Value> = reports["items"].as_array().into_iter().flatten().collect();
    if let Some(wanted) = artifact {
        rows = rows
            .into_iter()
            .find(|row| row["number"] == *wanted || row["name"] == *wanted)
            .into_iter()
            .collect();
    }
    let items: Vec<Value> = rows
        .into_iter()
        .map(|row| {
            let mut item = json!({});
            for field in ["number", "name", "type", "commitSha", "updatedAt"] {
                if let Some(value) = row.get(field) {
                    item[field] = value.clone();
                }
            }
            if artifact.is_some() {
                item["body"] = row["body"].clone();
                if row["truncated"] == true {
                    item["truncated"] = json!(true);
                }
            }
            item
        })
        .collect();
    let more = reports["hasNextPage"] == true && (artifact.is_none() || items.is_empty());
    let next = if more {
        let artifact =
            artifact.map_or_else(String::new, |wanted| format!(r#","artifact":{wanted}"#));
        let head = detail["headSha"]
            .as_str()
            .map_or_else(String::new, |head| format!(r#","headSha":{}"#, json!(head)));
        encode_cursor(&format!(r#"{{"artifacts":{}{artifact}{head}}}"#, page + 1))
    } else {
        Value::Null
    };
    Ok(Some(json!({"items": items, "nextCursor": next})))
}

async fn read(call: &Call<'_>, arguments: &Value) -> Outcome {
    let cursor = argument(arguments, "cursor").map(read_cursor).transpose()?;
    let located = locate(call, arguments).await?;
    let reference = &located.reference;
    // A cursor continues the one section it came from, with that read's options.
    let sections: Vec<&str> = match &cursor {
        None => arguments["include"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect(),
        Some(Cursor::Diff(_)) => vec!["diff"],
        Some(Cursor::Artifacts { .. }) => vec!["artifacts"],
        Some(Cursor::Conversation {
            threads, comments, ..
        }) => [threads.map(|_| "threads"), comments.map(|_| "comments")]
            .into_iter()
            .flatten()
            .collect(),
    };
    let wants = |section: &str| sections.contains(&section);
    let include_resolved = match &cursor {
        Some(Cursor::Conversation {
            include_resolved, ..
        }) => *include_resolved,
        _ => arguments["includeResolved"] == true,
    };

    let detail = method(call, "pullRequests.detail", reference.clone()).await?;
    let activity = method(call, "pullRequests.activity", reference.clone()).await?;
    let diff = if wants("diff") {
        let mut payload = reference.clone();
        if let Some(Cursor::Diff(cursor)) = &cursor {
            payload["cursor"] = json!(cursor);
        }
        Some(method(call, "pullRequests.diff", payload).await?)
    } else {
        None
    };
    if let Some(Cursor::Artifacts { head, .. }) = &cursor
        && head.as_deref() != detail["headSha"].as_str()
    {
        return Err(invalid_cursor());
    }
    let asked = match &cursor {
        None => arguments
            .get("artifact")
            .filter(|value| !value.is_null())
            .cloned(),
        _ => None,
    };
    let reports = if wants("artifacts") || asked.is_some() {
        let (page, artifact) = match &cursor {
            Some(Cursor::Artifacts { page, artifact, .. }) => (*page, artifact.clone()),
            _ => (1, asked.clone()),
        };
        artifacts(call, reference, &detail, page, artifact.as_ref()).await?
    } else {
        None
    };

    let mut result = identity(&located.target);
    for field in [
        "title",
        "state",
        "isDraft",
        "headBranch",
        "baseBranch",
        "mergeability",
    ] {
        result[field] = detail[field].clone();
    }
    if let Some(visibility) = detail.get("visibility") {
        result["visibility"] = visibility.clone();
    }
    result["author"] = detail["author"]["login"].clone();
    for field in ["headSha", "behindBy", "autoMergeEnabled"] {
        result[field] = detail[field].clone();
    }
    result["checks"] = checks_summary(&detail["checks"]);
    result["unresolvedThreads"] = json!(
        activity["reviewThreads"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|review| review["isResolved"] != true)
            .count()
    );
    let threads_cut = activity["reviewThreadsTruncated"] == true;
    if threads_cut {
        result["unresolvedThreadsTruncated"] = json!(true);
    }
    if wants("body") {
        result["body"] = detail["body"].clone();
    }
    if wants("checks") {
        result["checkRuns"] = detail["checks"].clone();
    }
    if let Some(reports) = reports {
        result["artifacts"] = reports;
    }
    let (wants_threads, wants_comments) = (wants("threads"), wants("comments"));
    if wants_threads || wants_comments {
        let (threads, comments) = match &cursor {
            Some(Cursor::Conversation {
                threads, comments, ..
            }) => (*threads, *comments),
            _ => (wants_threads.then_some(0), wants_comments.then_some(0)),
        };
        let page = conversation_page(&activity, threads, comments, include_resolved);
        let mut conversation = json!({});
        if wants_threads {
            let mut whole = Vec::new();
            for review in &page.threads {
                whole.push(whole_thread(call, reference, review).await);
            }
            conversation["reviewThreads"] = json!(whole);
        }
        if wants_comments {
            let comments: Vec<Value> = page
                .comments
                .iter()
                .map(|one| comment(one, &["id", "kind", "path", "reviewState"]))
                .collect();
            conversation["comments"] = json!(comments);
        }
        conversation["truncated"] = json!(
            (wants_comments && activity["commentsTruncated"] == true)
                || (wants_threads && threads_cut)
        );
        conversation["nextCursor"] = page.next;
        result["conversation"] = conversation;
    }
    if let Some(diff) = diff {
        let next = diff["nextCursor"].as_str().map_or(Value::Null, |next| {
            encode_cursor(&format!(r#"{{"diff":{}}}"#, json!(next)))
        });
        result["diff"] = json!({"patch": diff["patch"], "truncated": diff["truncated"],
            "nextCursor": next});
    }
    Ok(result)
}

async fn list(call: &Call<'_>, arguments: &Value) -> Outcome {
    let own = thread(
        call,
        &json!({}),
        forge("Could not read this thread's project."),
    )?;
    let mut payload = json!({"projectId": own["projectId"],
        "state": argument(arguments, "state").unwrap_or("open"),
        "involvement": argument(arguments, "involvement").unwrap_or("all"),
        "limit": arguments["limit"].as_u64().unwrap_or(30)});
    let query = argument(arguments, "query");
    if let Some(query) = query {
        payload["query"] = json!(query);
    }
    if let Some(cursor) = argument(arguments, "cursor") {
        let cursors = decode_cursor(cursor)?;
        if !cursors
            .as_object()
            .is_some_and(|cursors| cursors.values().all(Value::is_string))
        {
            return Err(invalid_cursor());
        }
        payload["cursors"] = cursors;
    }
    let listed = method(call, "pullRequests.list", payload).await?;
    let entries = listed["entries"].as_array().map_or(&[][..], Vec::as_slice);
    if entries.is_empty()
        && let Some(failure) = listed["errors"]
            .as_array()
            .and_then(|errors| errors.first())
    {
        return Err(forge(text(failure, "message")));
    }
    let pull_requests: Vec<Value> = entries
        .iter()
        .map(|entry| {
            let mut row = json!({"author": entry["author"]["login"],
                "reviewDecision": entry["reviewDecision"], "checksState": entry["checksState"]});
            for field in [
                "number",
                "title",
                "url",
                "headBranch",
                "baseBranch",
                "state",
                "isDraft",
                "updatedAt",
            ] {
                row[field] = entry[field].clone();
            }
            row
        })
        .collect();
    let next = listed["nextCursors"]
        .as_object()
        .filter(|cursors| !cursors.is_empty())
        .map_or(Value::Null, |_| {
            encode_cursor(&listed["nextCursors"].to_string())
        });
    let mut result = json!({"pullRequests": pull_requests, "truncated": listed["truncated"],
        "nextCursor": next});
    let unsearched: Vec<&str> = listed["providers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|provider| provider["searchesOnHost"] != true)
        .map(|provider| text(provider, "host"))
        .collect();
    if query.is_some() && !unsearched.is_empty() {
        result["note"] = json!(format!(
            "query was not applied on {}, which cannot search PRs. PRs from there may not match: check each one, and follow nextCursor for more.",
            unsearched.join(", ")
        ));
    }
    Ok(result)
}

fn nothing_to_do(detail: &str) -> Failure {
    tagged("PullRequestNothingToDoError", detail)
}

/// A login or team, matched to the host's own reviewer id.
async fn reviewer(call: &Call<'_>, reference: &Value, name: &str) -> Result<Value, Failure> {
    let payload = with(reference, json!({"query": name}));
    let found = method(call, "pullRequests.reviewerCandidates", payload).await?;
    let wanted = name.to_lowercase();
    found["candidates"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|candidate| {
            text(candidate, "login").to_lowercase() == wanted
                || text(candidate, "id").to_lowercase() == wanted
        })
        .map(|candidate| json!({"id": candidate["id"], "kind": candidate["kind"]}))
        .ok_or_else(|| {
            forge(format!(
                "No reviewer named {name} can be requested on this PR."
            ))
        })
}

async fn update(call: &Call<'_>, arguments: &Value) -> Outcome {
    guard_threads(call, &[])?;
    let given = |key: &str| arguments.get(key).filter(|value| !value.is_null());
    let changes = [
        "title",
        "body",
        "ready",
        "state",
        "addLabels",
        "removeLabels",
        "requestReviewers",
    ];
    if changes.iter().all(|key| given(key).is_none()) {
        return Err(nothing_to_do(
            "Pass title, body, ready, state, addLabels, removeLabels, or requestReviewers.",
        ));
    }
    let located = locate(call, arguments).await?;
    let reference = &located.reference;
    if given("title").is_some() || given("body").is_some() {
        let mut payload = reference.clone();
        for field in ["title", "body"] {
            if let Some(value) = given(field) {
                payload[field] = value.clone();
            }
        }
        method(call, "pullRequests.update", payload).await?;
    }
    for (key, applied) in [("addLabels", true), ("removeLabels", false)] {
        if let Some(labels) = given(key) {
            let payload = with(reference, json!({"labels": labels, "applied": applied}));
            method(call, "pullRequests.setLabels", payload).await?;
        }
    }
    if let Some(names) = given("requestReviewers") {
        let mut reviewers = Vec::new();
        for name in names.as_array().into_iter().flatten() {
            let name = name.as_str().unwrap_or_default().trim();
            reviewers.push(reviewer(call, reference, name).await?);
        }
        let payload = with(
            reference,
            json!({"reviewers": reviewers, "requested": true}),
        );
        method(call, "pullRequests.requestReviewers", payload).await?;
    }
    if let Some(ready) = given("ready") {
        let action = if *ready == true { "ready" } else { "draft" };
        let payload = with(reference, json!({"action": action}));
        method(call, "pullRequests.runAction", payload).await?;
    }
    if let Some(state) = given("state") {
        let action = if *state == "closed" {
            "close"
        } else {
            "reopen"
        };
        let payload = with(reference, json!({"action": action}));
        method(call, "pullRequests.runAction", payload).await?;
    }
    Ok(identity(&located.target))
}

async fn respond(call: &Call<'_>, arguments: &Value) -> Outcome {
    guard_threads(call, &[])?;
    let body = arguments["body"].as_str();
    let review = argument(arguments, "reviewThreadId");
    let resolved = arguments["resolved"].as_bool();
    if body.is_none() && (review.is_none() || resolved.is_none()) {
        return Err(nothing_to_do("Pass body, or reviewThreadId with resolved."));
    }
    if review.is_none() && resolved.is_some() {
        return Err(nothing_to_do("resolved needs reviewThreadId."));
    }
    let located = locate(call, arguments).await?;
    let reference = &located.reference;
    if let Some(body) = body {
        let (tag, payload) = match review {
            None => ("pullRequests.comment", json!({"body": body})),
            Some(review) => (
                "pullRequests.replyToThread",
                json!({"threadId": review, "body": body}),
            ),
        };
        method(call, tag, with(reference, payload)).await?;
    }
    if let (Some(review), Some(resolved)) = (review, resolved) {
        let payload = with(reference, json!({"threadId": review, "resolved": resolved}));
        ask(call, "pullRequests.setThreadResolution", payload)
            .await
            .map_err(|error| {
                let error = message(&error);
                forge(if body.is_none() {
                    error
                } else {
                    // A retry with the body would post the reply twice.
                    format!(
                        "The reply was posted, but setting resolved failed: {error} Retry without body."
                    )
                })
            })?;
    }
    let mut result = identity(&located.target);
    result["replied"] = json!(body.is_some());
    result["resolved"] = json!(resolved);
    Ok(result)
}

/// Whether `head` is the commit `expected` names, in full or shortened.
fn is_head(head: &str, expected: &str) -> bool {
    let wanted = expected.to_lowercase();
    if wanted.len() >= 7 && wanted.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        head.to_lowercase().starts_with(&wanted)
    } else {
        head == expected
    }
}

/// The stack layers up to the target, pinned to the heads read here; the host
/// refuses if any moved. A native stack must already exist.
async fn stack_scope(call: &Call<'_>, reference: &Value, expected: &str) -> Result<Value, Failure> {
    let stack = method(call, "pullRequests.stack", reference.clone()).await?;
    let layers = stack["layers"].as_array().map_or(&[][..], Vec::as_slice);
    let number = &reference["number"];
    let Some(end) = layers.iter().position(|layer| layer["number"] == *number) else {
        return Err(forge(format!(
            "PR #{number} has no open PR below it to stack with, or this host has no native stacks. Merge it without stack."
        )));
    };
    let mut heads = Vec::new();
    for layer in &layers[..=end] {
        if layer["state"] == "merged" {
            continue;
        }
        let head = layer["headSha"].as_str();
        let head = if layer["number"] != *number {
            head
        } else {
            Some(
                head.filter(|head| is_head(head, expected))
                    .unwrap_or(expected),
            )
        };
        let Some(head) = head else {
            return Err(forge(format!(
                "The host did not report PR #{}'s head, so the stack cannot be pinned. Try again.",
                layer["number"]
            )));
        };
        heads.push(json!({"number": layer["number"], "headSha": head}));
    }
    Ok(json!({"stackNumber": stack["number"], "expectedStackHeads": heads}))
}

async fn merge(call: &Call<'_>, arguments: &Value) -> Outcome {
    guard_threads(call, &[])?;
    let located = locate(call, arguments).await?;
    let reference = &located.reference;
    let expected = argument(arguments, "expectedHeadSha").unwrap_or_default();
    let auto = arguments["auto"] == true;
    let action = if auto { "enable-auto-merge" } else { "merge" };
    let mut payload = with(
        reference,
        json!({"action": action, "expectedHeadSha": expected}),
    );
    if let Some(method) = argument(arguments, "method") {
        payload["mergeMethod"] = json!(method);
    }
    if arguments["stack"] == true {
        payload = with(&payload, stack_scope(call, reference, expected).await?);
    }
    method(call, "pullRequests.runAction", payload).await?;
    // The host has acted by now, so a failed read is not a failed merge: an
    // error here would invite a second merge.
    let mut result = identity(&located.target);
    let summary = with(reference, json!({"allowStale": false}));
    match ask(call, "pullRequests.summary", summary).await {
        Ok(after) => result["state"] = after["state"].clone(),
        Err(error) => {
            let done = if auto {
                "Auto-merge is on"
            } else {
                "The host accepted the merge"
            };
            let again = if auto { "enable it" } else { "merge" };
            result["state"] = Value::Null;
            result["note"] = json!(format!(
                "{done}, but reading the PR afterwards failed: {} Do not {again} again. pull_request_read shows its state.",
                message(&error)
            ));
        }
    }
    Ok(result)
}

pub(super) async fn call(call: &Call<'_>, name: &str, arguments: &Value) -> Outcome {
    match name {
        "pull_request_list" => list(call, arguments).await,
        "pull_request_read" => read(call, arguments).await,
        "pull_request_update" => update(call, arguments).await,
        "pull_request_respond" => respond(call, arguments).await,
        _ => merge(call, arguments).await,
    }
}
