//! The issue tools, over the service the `issues.*` socket methods call.

use std::sync::Arc;

use serde_json::{Map, Value, json};

use super::{
    Call,
    context::{argument, dispatch, guard_threads, shell, text},
};
use crate::{
    issues,
    mcp::reply::{Failure, Outcome},
    source_rpc::{self, Reply},
    state::AppState,
};

pub(super) const NAMES: &[&str] = &[
    "list_issues",
    "read_issue",
    "create_issue",
    "comment_on_issue",
    "set_issue_state",
    "link_issue",
    "unlink_issue",
    "list_thread_issues",
];

/// What the model reads of a tagged error.
fn refusal(error: &Value) -> Failure {
    let (tag, message) = match text(error, "_tag") {
        "IssueUnavailableError" => (
            "IssueUnavailableError",
            match text(error, "reason") {
                "tool-missing" => {
                    "The tool this tracker is read through is not installed or set up."
                }
                "unauthenticated" => "This tracker has no working credentials.",
                _ => "Issues cannot be browsed for this project yet.",
            }
            .to_string(),
        ),
        "IssueOperationError" => (
            "IssueOperationError",
            format!(
                "Issue operation {} failed: {}",
                text(error, "operation"),
                text(error, "detail")
            ),
        ),
        _ => return Failure::failed(text(error, "message")),
    };
    Failure {
        tag,
        message,
        json: error.to_string(),
    }
}

fn tagged(tag: &'static str, message: impl Into<String>) -> Failure {
    let message = message.into();
    Failure {
        tag,
        json: json!({"_tag": tag, "message": message}).to_string(),
        message,
    }
}

fn link_failed() -> Failure {
    tagged("IssueLinkFailedError", "Could not change the issue link.")
}

/// A socket method of the issue service.
async fn method(call: &Call<'_>, tag: &str, payload: Value) -> Result<Value, Failure> {
    match source_rpc::answer(Arc::clone(call.state), tag.to_string(), payload).await {
        Reply::Done(done) => done.map_err(|error| refusal(&error)),
        Reply::Invalid => Err(Failure::invalid(
            "The issue request is not one Ocean can read.",
        )),
    }
}

/// Runs a lookup that talks to the tracker off the async threads.
async fn lookup(
    call: &Call<'_>,
    run: impl FnOnce(&AppState) -> Result<Value, Value> + Send + 'static,
) -> Result<Result<Value, Value>, Failure> {
    let state = Arc::clone(call.state);
    tokio::task::spawn_blocking(move || run(&state))
        .await
        .map_err(|_| Failure::failed("The issue request failed."))
}

fn caller_project(call: &Call<'_>) -> Option<String> {
    let shell = shell(call, &call.caller.thread_id).ok().flatten()?;
    shell["projectId"].as_str().map(String::from)
}

/// Where a key or a new issue goes: `{projectId, tracker, host, scope}`.
async fn project_scope(
    call: &Call<'_>,
    requested: Option<&str>,
    named: Option<&str>,
    key: Option<&str>,
) -> Result<Value, Failure> {
    let project = requested
        .map(String::from)
        .or_else(|| caller_project(call))
        .ok_or_else(|| {
            tagged(
                "IssueProjectRequiredError",
                "Pass projectId: this MCP client is not running inside an Ocean thread.",
            )
        })?;
    let (id, named, key) = (
        project.clone(),
        named.map(String::from),
        key.map(String::from),
    );
    lookup(call, move |state| {
        issues::project_scope(state, &id, named.as_deref(), key.as_deref())
    })
    .await?
    .map_err(|error| {
        if error["_tag"] == "IssueUnavailableError" {
            tagged(
                "IssueProjectNotFoundError",
                format!("Project {project} was not found or has no issue tracker."),
            )
        } else {
            refusal(&error)
        }
    })
}

/// One reference from a URL or a key: `{projectId, tracker, host, scope, key,
/// writable, url}`, with `issue` when finding it already read it.
async fn resolve(
    call: &Call<'_>,
    arguments: &Value,
    project: Option<&str>,
) -> Result<Value, Failure> {
    if let Some(url) = argument(arguments, "url") {
        let preferred = project.map(String::from).or_else(|| caller_project(call));
        let address = url.to_string();
        let mut target = lookup(call, move |state| {
            issues::resolve_url(state, &address, preferred.as_deref())
        })
        .await?
        .map_err(|error| refusal(&error))?;
        target["url"] = json!(url);
        return Ok(target);
    }
    let Some(key) = argument(arguments, "key") else {
        return Err(tagged(
            "IssueTargetIncompleteError",
            "Pass either url, or key (with projectId when not running inside an Ocean thread).",
        ));
    };
    let mut target = project_scope(call, project, None, Some(key)).await?;
    // Every tracker's keys are numbers or case-insensitive like ENG-7.
    target["key"] = json!(key.to_uppercase());
    target["writable"] = json!(true);
    Ok(target)
}

/// The fields that name an issue back to another tool.
fn identity(target: &Value) -> Map<String, Value> {
    ["projectId", "tracker", "host", "scope", "key", "url"]
        .into_iter()
        .filter(|field| !target[*field].is_null())
        .map(|field| (field.to_string(), target[field].clone()))
        .collect()
}

fn reference(target: &Value) -> Value {
    let mut reference = identity(target);
    reference.remove("url");
    Value::Object(reference)
}

async fn detail(call: &Call<'_>, target: &Value) -> Result<Value, Failure> {
    match target.get("issue") {
        Some(issue) => Ok(issue.clone()),
        None => method(call, "issues.detail", reference(target)).await,
    }
}

fn logins(people: &Value) -> Vec<Value> {
    people
        .as_array()
        .into_iter()
        .flatten()
        .map(|person| person["login"].clone())
        .collect()
}

fn names(labels: &Value) -> Vec<Value> {
    labels
        .as_array()
        .into_iter()
        .flatten()
        .map(|label| label["name"].clone())
        .collect()
}

fn each(list: &Value, one: impl Fn(&Value) -> Value) -> Vec<Value> {
    list.as_array().into_iter().flatten().map(one).collect()
}

async fn list(call: &Call<'_>, arguments: &Value) -> Outcome {
    let scope = project_scope(call, argument(arguments, "projectId"), None, None).await?;
    let mut payload = json!({"projectId": scope["projectId"],
        "state": argument(arguments, "state").unwrap_or("open")});
    for field in ["query", "limit", "cursors"] {
        if !arguments[field].is_null() {
            payload[field] = arguments[field].clone();
        }
    }
    let result = method(call, "issues.list", payload).await?;
    let entries = each(&result["entries"], |entry| {
        let mut issue = json!({"author": entry["author"]["login"],
            "assignees": logins(&entry["assignees"]), "labels": names(&entry["labels"])});
        for field in [
            "projectId",
            "tracker",
            "host",
            "scope",
            "key",
            "url",
            "displayKey",
            "title",
            "state",
            "updatedAt",
            "commentCount",
        ] {
            issue[field] = entry[field].clone();
        }
        issue
    });
    let errors = each(
        &result["errors"],
        |error| json!({"projectId": error["projectId"], "message": error["message"]}),
    );
    Ok(json!({"issues": entries, "nextCursors": result["nextCursors"], "errors": errors}))
}

async fn read(call: &Call<'_>, arguments: &Value) -> Outcome {
    let target = resolve(call, arguments, argument(arguments, "projectId")).await?;
    let detail = detail(call, &target).await?;
    let comments = each(&detail["comments"], |comment| {
        let mut read = json!({"id": comment["id"], "author": comment["author"]["login"],
            "body": comment["body"], "createdAt": comment["createdAt"]});
        if comment["internal"] == true {
            read["internal"] = json!(true);
        }
        read
    });
    let pull_requests = each(&detail["linkedPullRequests"], |linked| {
        json!({"url": linked["url"], "title": linked["title"], "state": linked["state"],
            "closesIssue": linked["closesIssue"]})
    });
    let mut issue = Value::Object(identity(&target));
    if issue["url"].is_null() {
        issue["url"] = detail["url"].clone();
    }
    for field in [
        "displayKey",
        "title",
        "state",
        "writable",
        "capabilities",
        "states",
        "createdAt",
        "updatedAt",
        "closedAt",
        "body",
    ] {
        issue[field] = detail[field].clone();
    }
    issue["author"] = detail["author"]["login"].clone();
    issue["assignees"] = json!(logins(&detail["assignees"]));
    issue["labels"] = json!(names(&detail["labels"]));
    issue["comments"] = json!(comments);
    issue["commentsTruncated"] =
        json!(!detail["commentsCursor"].is_null() || detail["commentsUnavailable"] == true);
    issue["linkedPullRequests"] = json!(pull_requests);
    Ok(issue)
}

async fn create(call: &Call<'_>, arguments: &Value) -> Outcome {
    guard_threads(call, &[])?;
    let mut issue = project_scope(
        call,
        argument(arguments, "projectId"),
        argument(arguments, "scope"),
        None,
    )
    .await?;
    let mut payload = issue.clone();
    payload["title"] = arguments["title"].clone();
    payload["body"] = json!(arguments["body"].as_str().unwrap_or_default());
    for field in ["labels", "assignees"] {
        payload[field] = arguments[field]
            .as_array()
            .map_or_else(|| json!([]), |list| json!(list));
    }
    let created = method(call, "issues.create", payload).await?;
    for field in ["key", "url", "displayKey"] {
        issue[field] = created[field].clone();
    }
    Ok(issue)
}

async fn comment(call: &Call<'_>, arguments: &Value) -> Outcome {
    guard_threads(call, &[])?;
    let target = resolve(call, arguments, argument(arguments, "projectId")).await?;
    let mut payload = reference(&target);
    payload["body"] = arguments["body"].clone();
    if let Some(audience) = argument(arguments, "audience") {
        payload["audience"] = json!(audience);
    }
    method(call, "issues.comment", payload).await?;
    Ok(Value::Object(identity(&target)))
}

async fn set_state(call: &Call<'_>, arguments: &Value) -> Outcome {
    guard_threads(call, &[])?;
    let target = resolve(call, arguments, argument(arguments, "projectId")).await?;
    let mut payload = reference(&target);
    payload["state"] = arguments["state"].clone();
    method(call, "issues.setState", payload).await?;
    Ok(Value::Object(identity(&target)))
}

/// The thread a call names, else the caller's own.
fn thread(call: &Call<'_>, arguments: &Value) -> Result<Value, Failure> {
    let id = argument(arguments, "threadId").unwrap_or(&call.caller.thread_id);
    shell(call, id)
        .map_err(|_| link_failed())?
        .filter(|shell| shell["deletedAt"].is_null())
        .ok_or_else(|| {
            tagged(
                "IssueThreadNotFoundError",
                format!("Thread {id} was not found."),
            )
        })
}

fn linked<'a>(thread: &'a Value, target: &Value) -> Option<&'a Value> {
    let same = |link: &&Value| {
        link["tracker"] == target["tracker"]
            && ["host", "scope", "key"].iter().all(|field| {
                text(link, field).trim().to_lowercase() == text(target, field).trim().to_lowercase()
            })
    };
    thread["issues"].as_array()?.iter().find(same)
}

/// Adds or removes one of the thread's issue links.
fn change(call: &Call<'_>, kind: &str, thread: &str, mut command: Value) -> Result<(), Failure> {
    command["type"] = json!(format!("thread.issue.{kind}"));
    command["commandId"] = json!(format!(
        "server:thread-issue-{kind}:{thread}:{}",
        uuid::Uuid::new_v4()
    ));
    command["threadId"] = json!(thread);
    dispatch(call, command).map_err(|_| link_failed())?;
    Ok(())
}

async fn link(call: &Call<'_>, arguments: &Value) -> Outcome {
    guard_threads(call, &[argument(arguments, "threadId")])?;
    let held = thread(call, arguments)?;
    let project = argument(arguments, "projectId").unwrap_or_else(|| text(&held, "projectId"));
    let target = resolve(call, arguments, Some(project)).await?;
    // A project that only lent its tracker to read the issue does not own the
    // link: the asked-for project's issues would never show it.
    if target["writable"] != true && target["projectId"] != project {
        return Err(refusal(
            &json!({"_tag": "IssueOperationError", "operation": "link",
            "detail": format!(
                "Project {project} has no {} issue tracker for {}.",
                text(&target, "host"),
                text(&target, "scope")
            )}),
        ));
    }
    let issue = match target.get("issue") {
        Some(issue) => issue.clone(),
        None => {
            let asked = reference(&target);
            lookup(call, move |state| issues::link_metadata(state, &asked))
                .await?
                .map_err(|error| refusal(&error))?
        }
    };
    let url = match &target["url"] {
        Value::Null => issue["url"].clone(),
        url => url.clone(),
    };
    // Read again: the lookup above took a while.
    let held = thread(call, arguments)?;
    let already = linked(&held, &target).is_some();
    if !already {
        let mut command = reference(&target);
        command["url"] = url.clone();
        command["displayKey"] = issue["displayKey"].clone();
        command["title"] = issue["title"].clone();
        command["source"] = json!("agent");
        change(call, "link", text(&held, "id"), command)?;
    }
    let mut result = identity(&target);
    result.insert("url".to_string(), url);
    result.insert("alreadyLinked".to_string(), json!(already));
    Ok(Value::Object(result))
}

async fn unlink(call: &Call<'_>, arguments: &Value) -> Outcome {
    guard_threads(call, &[argument(arguments, "threadId")])?;
    let held = thread(call, arguments)?;
    let project = argument(arguments, "projectId").unwrap_or_else(|| text(&held, "projectId"));
    let target = resolve(call, arguments, Some(project)).await?;
    let held = thread(call, arguments)?;
    let mut result = identity(&target);
    let Some(existing) = linked(&held, &target) else {
        result.insert("wasLinked".to_string(), json!(false));
        return Ok(Value::Object(result));
    };
    let mut command = reference(&target);
    if let Some(command) = command.as_object_mut() {
        command.remove("projectId");
    }
    change(call, "unlink", text(&held, "id"), command)?;
    result.insert("url".to_string(), existing["url"].clone());
    result.insert("wasLinked".to_string(), json!(true));
    Ok(Value::Object(result))
}

fn thread_links(call: &Call<'_>, arguments: &Value) -> Outcome {
    let held = thread(call, arguments)?;
    let issues = each(&held["issues"], |link| {
        let mut issue = json!({});
        for field in [
            "projectId",
            "tracker",
            "host",
            "scope",
            "key",
            "url",
            "source",
            "displayKey",
            "title",
        ] {
            issue[field] = link[field].clone();
        }
        issue
    });
    Ok(json!({ "issues": issues }))
}

pub(super) async fn call(call: &Call<'_>, name: &str, arguments: &Value) -> Outcome {
    match name {
        "list_issues" => list(call, arguments).await,
        "read_issue" => read(call, arguments).await,
        "create_issue" => create(call, arguments).await,
        "comment_on_issue" => comment(call, arguments).await,
        "set_issue_state" => set_state(call, arguments).await,
        "link_issue" => link(call, arguments).await,
        "unlink_issue" => unlink(call, arguments).await,
        _ => thread_links(call, arguments),
    }
}
