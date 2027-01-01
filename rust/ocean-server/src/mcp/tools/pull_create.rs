//! `pull_request_create`: push the thread's branch, open its pull request, link
//! it to the thread and stack it on the open ones below.

use std::{path::Path, sync::Arc};

use serde_json::{Value, json};

use super::{
    Call,
    context::{assert_live, caller, dispatch, text},
    forge, projects,
    pull_requests::{self, tagged},
};
use crate::{
    agent_access,
    mcp::client_input::{Approval, Asker},
    mcp::reply::{Failure, Outcome},
    pr_create, pr_service, pull_watch, workspace_folders,
};

pub(super) const NAME: &str = "pull_request_create";

const HOOKS_SKIPPED: &str = "The repository's push hooks were not run, because this client cannot ask a person to approve them.";
const LABELS_NOT_ADDED: &str =
    "Its labels could not be added. Add them with pull_request_update, which says why if it fails.";
/// Said to a subagent, whose parent reads its reply rather than its links.
const REPORT_NEXT: &str =
    "End your reply with: PR <full URL>, head <SHA>, checks and reviews <state>.";

fn forge_error(detail: impl AsRef<str>) -> Failure {
    tagged("PullRequestForgeError", detail.as_ref())
}

/// Where the branch to open from is checked out. A project of several
/// repositories has its folder in none of them, so it is the one the thread
/// works in.
fn checkout(call: &Call<'_>, thread: &Value, project: &Value) -> Result<String, Failure> {
    let own = thread["worktreePath"]
        .as_str()
        .unwrap_or_else(|| text(project, "workspaceRoot"));
    // A repository with no remote has no identity either; its request must not
    // go to a nested one.
    if crate::repo_identity::wire(text(project, "workspaceRoot")).is_some()
        || Path::new(own).join(".git").exists()
    {
        return Ok(own.to_string());
    }
    let tracked = projects::project(call, text(thread, "projectId"))?
        .and_then(|project| project["folders"].as_array().cloned())
        .unwrap_or_default();
    let found = workspace_folders::discover(Path::new(own));
    let repositories: Vec<Value> = workspace_folders::merge(found, &tracked)
        .into_iter()
        .filter(|folder| Path::new(text(folder, "path")).join(".git").exists())
        .collect();
    match repositories.as_slice() {
        [] => Ok(own.to_string()),
        [only] => Ok(text(only, "path").to_string()),
        several => Err(forge_error(format!(
            "This project's folder is not a repository and holds several ({}), so pull_request_create cannot tell which one to open a PR from.",
            several
                .iter()
                .map(|folder| text(folder, "name"))
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

const DECLINED: &str = "The person declined to run this repository's push hooks. Nothing was pushed and no PR was opened.";
const UNCONFIRMED: &str = "Ocean has no approval from the person for this repository's push hooks. Nothing was pushed and no PR was opened. Call again to ask.";
const KEPT_CHANGING: &str =
    "This repository's push hooks kept changing while approval was asked. Nothing was pushed.";
/// Each request is followed by one push, so the last approval is tried too.
const MAX_REQUESTS: u64 = 3;

fn refused(answer: Approval) -> Failure {
    if answer == Approval::Declined {
        forge_error(DECLINED)
    } else {
        forge_error(UNCONFIRMED)
    }
}

/// The branch and hooks one approval names, hooks kept in the checkout read as
/// the person knows them.
fn named(cwd: &str, unapproved: &Value) -> Value {
    let files: Vec<&str> = unapproved["files"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|file| {
            file.strip_prefix(cwd)
                .filter(|rest| rest.starts_with(['/', '\\']))
                .map_or(file, |rest| &rest[1..])
        })
        .collect();
    json!({
        "branch": unapproved["branch"],
        "files": files,
        "commands": unapproved["commands"],
    })
}

/// What the person approves: the push, the hooks named, and the start of the
/// digest, so edited hooks read differently.
fn question(hooks: &Value, digest: &str) -> String {
    let list = |one: &str, many: &str, items: Vec<String>| match items.split_last() {
        None => None,
        Some((only, [])) => Some(format!("{one} {only}")),
        Some((last, rest)) => Some(format!("{many} {} and {last}", rest.join(", "))),
    };
    let entries = |key: &str| hooks[key].as_array().into_iter().flatten();
    let files = entries("files")
        .filter_map(Value::as_str)
        .map(String::from)
        .collect();
    // A command is quoted whole on one line, so it cannot read as part of the
    // question.
    let commands = entries("commands")
        .map(|hook| format!("{} ({})", text(hook, "name"), hook["command"]))
        .collect();
    let named: Vec<String> = [
        list("hook file", "hook files", files),
        list("configured hook", "configured hooks", commands),
    ]
    .into_iter()
    .flatten()
    .collect();
    format!(
        "Push {} and run this repository's {} (contents {})?",
        text(hooks, "branch"),
        named.join(" and its "),
        digest.get(..8).unwrap_or(digest),
    )
}

/// One attempt to push and open, off the request's task.
async fn open(call: &Call<'_>, input: &Value) -> Result<Result<Value, Value>, Failure> {
    let state = Arc::clone(call.state);
    let input = input.clone();
    tokio::task::spawn_blocking(move || pr_create::create_pull_request(&state, &input))
        .await
        .map_err(|_| forge_error("Could not open the pull request."))
}

/// Opens the pull request, asking the person before their repository's push
/// hooks run. Says whether they were left out.
async fn once_approved(
    call: &Call<'_>,
    cwd: &str,
    mut input: Value,
) -> Result<(Value, bool), Failure> {
    let asker = Asker {
        requests: &call.mcp.asked,
        thread_id: &call.caller.thread_id,
        instance_id: &call.caller.instance_id,
    };
    // Read before any push: a decline pushes nothing, whatever the hooks are by
    // now.
    let reply = asker.answered(call.client, "push-hooks");
    if let Some((_, answer)) = &reply
        && *answer != Approval::Accepted
    {
        return Err(refused(*answer));
    }
    let approved = reply.as_ref().and_then(|(state, _)| {
        let (digest, request) = state.rsplit_once(' ')?;
        Some((digest.to_string(), request.parse::<u64>().ok()?))
    });
    let mut digest = approved.as_ref().map(|(digest, _)| digest.clone());
    let mut requests = approved.map_or(0, |(_, request)| request);
    loop {
        input["approvedDigest"] = json!(digest);
        let unapproved = match open(call, &input).await? {
            Ok(created) => return Ok((created, false)),
            Err(error) if error["_tag"] == "GitPushHooksUnapprovedError" => error,
            Err(error) => return Err(forge_error(forge::message(&error))),
        };
        // A hook edited while the person reads is asked about again; the limit
        // bounds one that keeps changing.
        if requests >= MAX_REQUESTS {
            return Err(forge_error(KEPT_CHANGING));
        }
        requests += 1;
        let hooks = named(cwd, &unapproved);
        let found = text(&unapproved, "digest");
        let answer = asker
            .ask(
                call.client,
                "push-hooks",
                &format!("{found} {requests}"),
                &question(&hooks, found),
                &hooks,
            )
            .await;
        match answer {
            Approval::Accepted => digest = Some(found.to_string()),
            Approval::Unavailable => {
                if let Some(input) = input.as_object_mut() {
                    input.remove("approvedDigest");
                }
                input["skipHooks"] = json!(true);
                let created = open(call, &input)
                    .await?
                    .map_err(|error| forge_error(forge::message(&error)))?;
                return Ok((created, true));
            }
            // Never read: the question is this call's answer.
            Approval::Asked => return Err(forge_error("Waiting for approval.")),
            answer => return Err(refused(answer)),
        }
    }
}

fn link(call: &Call<'_>, thread: &Value, target: &Value) -> Result<(), Failure> {
    let key = pull_watch::link_key(target);
    if pull_watch::visible(thread).any(|link| pull_watch::link_key(link) == key) {
        return Ok(());
    }
    let thread_id = text(thread, "id");
    let command = json!({
        "type": "thread.pull-request.link",
        "commandId": format!("server:mcp-pr-create:{thread_id}:{}", uuid::Uuid::new_v4()),
        "threadId": thread_id,
        "host": target["host"],
        "repository": target["repository"],
        "number": target["number"],
        "url": target["url"],
        "source": "created",
    });
    dispatch(call, command).map(drop).map_err(|_| {
        tagged(
            "PullRequestLinkFailedError",
            "Could not link the pull request.",
        )
    })
}

pub(super) async fn create(call: &Call<'_>, arguments: &Value) -> Outcome {
    let own = caller(call)?;
    assert_live(call, &own)?;
    let thread = pull_requests::thread(
        call,
        &json!({}),
        forge_error("Could not read this thread's project."),
    )?;
    let project_id = text(&thread, "projectId").to_string();
    let project = projects::project(call, &project_id)?.ok_or_else(|| forge::no_project(""))?;
    let cwd = checkout(call, &thread, &project)?;
    // The repository's push hooks are its owner's code. Below full access the
    // agent's own commands wait for a person, so these do too.
    let full_access = agent_access::full_access(call.state, &thread);
    let mut input = json!({
        "cwd": cwd,
        "projectId": project_id,
        "title": arguments["title"],
        "body": arguments["body"],
    });
    for (from, to) in [
        ("head", "headBranch"),
        ("base", "baseBranch"),
        ("draft", "draft"),
        ("private", "private"),
        ("labels", "labels"),
    ] {
        if !arguments[from].is_null() {
            input[to] = arguments[from].clone();
        }
    }
    let (created, hooks_skipped) = if full_access {
        let created = open(call, &input)
            .await?
            .map_err(|error| forge_error(forge::message(&error)))?;
        (created, false)
    } else {
        once_approved(call, &cwd, input).await?
    };
    let not_drafted = created["notDrafted"].as_str();
    let Some(url) = created["url"].as_str() else {
        let mut detail =
            "The host accepted the PR but does not list it yet. Find it with pull_request_list."
                .to_string();
        if not_drafted.is_some() {
            detail.push_str(" It was not made a draft.");
        }
        return Err(forge_error(detail));
    };
    let target = pull_requests::from_url(url)?;
    link(call, &thread, &target)?;
    // Best effort: the request is open either way, and a plain chain still
    // merges layer by layer.
    let mut notes = Vec::new();
    let mut stack = None;
    if arguments["stack"] != false {
        let state = Arc::clone(call.state);
        let asked = json!({
            "projectId": project_id,
            "host": target["host"],
            "repository": target["repository"],
            "number": target["number"],
        });
        let linked = tokio::task::spawn_blocking(move || {
            pr_service::answer(&state, "pullRequests.linkStack", &asked)
        })
        .await
        .map_err(|_| forge_error("Could not open the pull request."))?;
        match linked {
            Ok(made) if !made.is_null() => stack = Some(made),
            Ok(_) => {}
            Err(error) => notes.push(format!(
                "It is open, but not in a native stack: {}",
                forge::message(&error)
            )),
        }
    }
    if hooks_skipped {
        notes.push(HOOKS_SKIPPED.to_string());
    }
    if created["labelsAdded"] == false {
        notes.push(LABELS_NOT_ADDED.to_string());
    }
    if let Some(why) = not_drafted {
        notes.push(format!(
            "It is open, and was not made a draft: {why} Say so, and leave it open."
        ));
    }
    let mut result = json!({
        "host": target["host"],
        "repository": target["repository"],
        "number": target["number"],
        "url": target["url"],
        "headBranch": created["headBranch"],
        "created": created["status"] == "created",
    });
    if let Some(stack) = stack {
        result["stack"] = json!({
            "number": stack["number"],
            "url": stack["url"],
            "numbers": stack["layers"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|layer| layer["number"].clone())
                .collect::<Vec<_>>(),
        });
    }
    if !notes.is_empty() {
        result["note"] = json!(notes.join(" "));
    }
    if thread["lineage"]["relationshipToParent"] == "subagent" {
        result["next"] = json!(REPORT_NEXT);
    }
    Ok(result)
}
