//! `pull_request_create`: push the thread's branch, open its pull request, link
//! it to the thread and stack it on the open ones below.

use std::{path::Path, sync::Arc, time::Duration};

use serde_json::{Value, json};

use super::{
    Call,
    context::{assert_live, caller, dispatch, text},
    forge, projects,
    pull_requests::{self, tagged},
};
use crate::{
    agent_access,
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

/// The hooks a push runs.
const PUSH_HOOKS: [&str; 2] = ["pre-push", "reference-transaction"];

/// Whether the repository has a hook that a push would run, as a file or set in
/// Git's configuration.
fn has_push_hook(cwd: &str) -> bool {
    let cwd = Path::new(cwd);
    let git = |args: &[&str]| {
        ocean_git::run_process_git(cwd, args, None, 64 * 1024, Duration::from_secs(10))
            .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
            .unwrap_or_default()
    };
    let file = PUSH_HOOKS.iter().any(|hook| {
        let path = git(&["rev-parse", "--git-path", &format!("hooks/{hook}")]);
        !path.trim().is_empty() && cwd.join(path.trim()).is_file()
    });
    file || git(&["config", "--get-regexp", r"^hook\..*\.event$"])
        .lines()
        .filter_map(|line| line.split_once(' '))
        .any(|(_, event)| PUSH_HOOKS.contains(&event))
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
    // agent's own commands wait for a person; asking one here is not ported, so
    // they do not run.
    let full_access = agent_access::full_access(call.state, &thread);
    let mut input = json!({
        "cwd": cwd,
        "projectId": project_id,
        "title": arguments["title"],
        "body": arguments["body"],
        "skipHooks": !full_access,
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
    let state = Arc::clone(call.state);
    let hooks_cwd = cwd.clone();
    let (created, hooks_skipped) = tokio::task::spawn_blocking(move || {
        let skipped = !full_access && has_push_hook(&hooks_cwd);
        (pr_create::create_pull_request(&state, &input), skipped)
    })
    .await
    .map_err(|_| forge_error("Could not open the pull request."))?;
    let created = created.map_err(|error| forge_error(forge::message(&error)))?;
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
