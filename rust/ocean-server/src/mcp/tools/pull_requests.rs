//! Linking a thread to its pull requests. The engine stores links for
//! github.com alone, so only its addresses are read here.
//!
//! Not offered: watching, listing and unlinking by state all need the pull
//! request's state, which nothing in this server fetches yet.

use std::sync::Arc;

use reqwest::Url;
use serde_json::{Value, json};

use super::{
    Call,
    context::{argument, dispatch, guard_threads, not_found, shell, store, text},
};
use crate::{
    mcp::reply::{Failure, Outcome},
    repo_identity,
};

pub(super) const NAMES: &[&str] = &[
    "link_pull_request",
    "link_pull_requests",
    "unlink_pull_request",
];

/// Said to a subagent, whose parent reads its reply rather than its links.
const REPORT_NEXT: &str =
    "End your reply with: PR <full URL>, head <SHA>, checks and reviews <state>.";

pub(super) fn tagged(tag: &'static str, message: &str) -> Failure {
    Failure {
        tag,
        message: message.to_string(),
        json: json!({"_tag": tag, "message": message}).to_string(),
    }
}

fn link_failed() -> Failure {
    tagged(
        "PullRequestLinkFailedError",
        "Could not link the pull request.",
    )
}

fn unlink_failed() -> Failure {
    tagged(
        "PullRequestUnlinkFailedError",
        "Could not unlink the pull request.",
    )
}

fn invalid_url() -> Failure {
    tagged(
        "PullRequestUrlInvalidError",
        "This is not a recognised pull request URL. For other HTTP(S) URLs, also pass repository and number.",
    )
}

fn target(host: &str, repository: &str, number: u64, url: String) -> Value {
    json!({"host": host.to_lowercase(), "repository": repository.to_lowercase(),
           "number": number, "url": url})
}

/// `https://<host>/owner/repo/pull/12`.
pub(super) fn from_url(address: &str) -> Result<Value, Failure> {
    let url = Url::parse(address).map_err(|_| invalid_url())?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(invalid_url());
    }
    let parts: Vec<&str> = url.path().split('/').skip(1).collect();
    let [owner, name, "pull", number, ..] = parts[..] else {
        return Err(invalid_url());
    };
    let number = number
        .bytes()
        .all(|byte| byte.is_ascii_digit())
        .then(|| number.parse::<u64>().ok())
        .flatten()
        .filter(|number| *number > 0 && *number < (1 << 53))
        .filter(|_| !owner.is_empty() && !name.is_empty())
        .ok_or_else(invalid_url)?;
    let host = url.host_str().ok_or_else(invalid_url)?;
    Ok(target(
        host,
        &format!("{owner}/{name}"),
        number,
        address.to_string(),
    ))
}

/// The host and `owner/name` of the project the thread is in.
pub(super) async fn remote(call: &Call<'_>, thread: &Value) -> Option<(String, String)> {
    let project = store(call)
        .ok()?
        .read_projects()
        .ok()?
        .into_iter()
        .find(|project| project["id"] == thread["projectId"])?;
    let root = text(&project, "workspaceRoot").to_string();
    let state = Arc::clone(call.state);
    tokio::task::spawn_blocking(move || {
        let identity = repo_identity::resolve(&state, &root)?;
        Some((identity.host().to_string(), identity.display_name.clone()?))
    })
    .await
    .ok()?
}

/// Node's `resolveTarget`: a URL, or a number in a repository that is the
/// thread's project's when none is named.
pub(super) async fn resolve(
    call: &Call<'_>,
    arguments: &Value,
    thread: &Value,
) -> Result<Value, Failure> {
    if let Some(url) = argument(arguments, "url") {
        return from_url(url);
    }
    let project = remote(call, thread).await;
    let named_host = argument(arguments, "host");
    let on_project_host = named_host.is_none_or(|host| {
        project
            .as_ref()
            .is_none_or(|(own, _)| own.eq_ignore_ascii_case(host))
    });
    let repository = argument(arguments, "repository").or_else(|| {
        project
            .as_ref()
            .filter(|_| on_project_host)
            .map(|(_, repository)| repository.as_str())
    });
    let (Some(repository), Some(number)) = (repository, arguments["number"].as_u64()) else {
        return Err(tagged(
            "PullRequestTargetIncompleteError",
            "Pass either url, or both repository and number.",
        ));
    };
    let Some(host) = named_host.or(project.as_ref().map(|(host, _)| host.as_str())) else {
        return Err(tagged(
            "PullRequestHostRequiredError",
            "This thread's project has no recognised remote. Pass host or url.",
        ));
    };
    let shaped = repository
        .split_once('/')
        .is_some_and(|(owner, name)| !owner.is_empty() && !name.is_empty() && !name.contains('/'));
    if !shaped {
        return Err(tagged(
            "PullRequestRepositoryInvalidError",
            "Pass repository as owner/repo, without the host.",
        ));
    }
    let (host, repository) = (host.to_lowercase(), repository.to_lowercase());
    let url = format!("https://{host}/{repository}/pull/{number}");
    Ok(target(&host, &repository, number, url))
}

fn same(left: &Value, right: &Value) -> bool {
    let host = |value: &Value| {
        value["authority"]
            .as_str()
            .unwrap_or_else(|| text(value, "host"))
            .to_lowercase()
    };
    host(left) == host(right)
        && text(left, "repository").eq_ignore_ascii_case(text(right, "repository"))
        && left["number"] == right["number"]
}

fn linked(thread: &Value, target: &Value) -> bool {
    thread["pullRequests"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|link| link["source"] != "stack-dismissed" && same(link, target))
}

/// The thread a call names, else the caller's own.
pub(super) fn thread(
    call: &Call<'_>,
    arguments: &Value,
    failed: Failure,
) -> Result<Value, Failure> {
    let id = argument(arguments, "threadId").unwrap_or(&call.caller.thread_id);
    match shell(call, id) {
        Err(_) => Err(failed),
        Ok(found) => found
            .filter(|shell| shell["deletedAt"].is_null())
            .ok_or_else(|| not_found(call, id, &format!("Thread {id} was not found."))),
    }
}

/// Adds or removes one of the thread's pull request links.
fn change(call: &Call<'_>, kind: &str, thread: &str, target: &Value) -> Result<(), Failure> {
    let mut command = json!({
        "type": format!("thread.pull-request.{kind}"),
        "commandId": format!("server:mcp-pr-{kind}:{thread}:{}", uuid::Uuid::new_v4()),
        "threadId": thread,
        "host": target["host"],
        "repository": target["repository"],
        "number": target["number"],
    });
    if kind == "link" {
        command["url"] = target["url"].clone();
        command["source"] = json!("agent");
    }
    dispatch(call, command)?;
    Ok(())
}

fn subagent(thread: &Value) -> bool {
    thread["lineage"]["relationshipToParent"] == "subagent"
}

async fn link(call: &Call<'_>, arguments: &Value) -> Outcome {
    guard_threads(call, &[argument(arguments, "threadId")])?;
    let held = thread(call, arguments, link_failed())?;
    let mut target = resolve(call, arguments, &held).await?;
    let already = linked(&held, &target);
    if !already {
        change(call, "link", text(&held, "id"), &target).map_err(|_| link_failed())?;
    }
    target["alreadyLinked"] = json!(already);
    if subagent(&held) {
        target["next"] = json!(REPORT_NEXT);
    }
    Ok(target)
}

/// `[{host, repository, numbers}]`, in the order first named.
fn by_repository(targets: &[&Value]) -> Value {
    let mut groups: Vec<Value> = Vec::new();
    for target in targets {
        let found = groups.iter_mut().find(|group| {
            group["host"] == target["host"] && group["repository"] == target["repository"]
        });
        match found {
            Some(group) => {
                if let Some(numbers) = group["numbers"].as_array_mut() {
                    numbers.push(target["number"].clone());
                }
            }
            None => groups.push(json!({"host": target["host"],
                "repository": target["repository"], "numbers": [target["number"]]})),
        }
    }
    json!(groups)
}

async fn link_many(call: &Call<'_>, arguments: &Value) -> Outcome {
    guard_threads(call, &[argument(arguments, "threadId")])?;
    let held = thread(call, arguments, link_failed())?;
    let mut targets: Vec<Value> = Vec::new();
    let mut invalid: Vec<&str> = Vec::new();
    for url in arguments["urls"].as_array().into_iter().flatten() {
        let url = url.as_str().unwrap_or_default().trim();
        match from_url(url) {
            Ok(target) => {
                if !targets.iter().any(|seen| same(seen, &target)) {
                    targets.push(target);
                }
            }
            Err(_) => invalid.push(url),
        }
    }
    let (already, fresh): (Vec<&Value>, Vec<&Value>) =
        targets.iter().partition(|target| linked(&held, target));
    for target in &fresh {
        change(call, "link", text(&held, "id"), target).map_err(|_| link_failed())?;
    }
    let mut result = json!({"linked": by_repository(&fresh),
        "alreadyLinked": by_repository(&already), "linkedCount": targets.len()});
    if !invalid.is_empty() {
        result["invalidUrls"] = json!(invalid);
    }
    if subagent(&held) {
        result["next"] = json!(REPORT_NEXT);
    }
    Ok(result)
}

async fn unlink(call: &Call<'_>, arguments: &Value) -> Outcome {
    guard_threads(call, &[argument(arguments, "threadId")])?;
    let held = thread(call, arguments, unlink_failed())?;
    let mut target = resolve(call, arguments, &held).await?;
    let was = linked(&held, &target);
    if was {
        change(call, "unlink", text(&held, "id"), &target).map_err(|_| unlink_failed())?;
    }
    if let Some(target) = target.as_object_mut() {
        target.remove("url");
    }
    target["wasLinked"] = json!(was);
    Ok(target)
}

pub(super) async fn call(call: &Call<'_>, name: &str, arguments: &Value) -> Outcome {
    match name {
        "link_pull_request" => link(call, arguments).await,
        "link_pull_requests" => link_many(call, arguments).await,
        _ => unlink(call, arguments).await,
    }
}
