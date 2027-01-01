//! Pushing a branch and opening its pull request with the title and body an
//! agent wrote, behind the `pull_request_create` tool
//! (`GitManager.createPullRequest`). GitHub only.

use std::fs;
use std::sync::{Arc, atomic::AtomicBool};

use ocean_git::status::{
    commit::Call,
    push::{Pushed, push_current_branch, push_target},
};
use serde_json::{Value, json};

use crate::{
    pr_service, pull_request_open, pull_watch::parse_url, stacked_action::Stopped, state::AppState,
};

const OPERATION: &str = "createPullRequest";

fn stopped(cwd: &str, reason: &str, detail: impl Into<String>) -> Stopped {
    Stopped::manager(OPERATION, cwd, Some(reason), detail)
}

/// The checkout that has `branch`, so a thread elsewhere can open it.
fn worktree_of_branch(cwd: &str, branch: &str) -> Result<String, Stopped> {
    let name = format!("refs/heads/{branch}");
    let listed = Call::new(
        "GitManager.worktreeOfBranch",
        cwd,
        &[
            "for-each-ref",
            "--format=%(refname)%00%(worktreepath)%00",
            &name,
        ],
    )
    .stdout()?;
    // The pattern also matches refs under `<branch>/`, and a path may hold a
    // newline.
    let fields: Vec<&str> = listed
        .split('\0')
        .map(|field| field.strip_prefix('\n').unwrap_or(field))
        .collect();
    let Some(worktree) = fields
        .chunks(2)
        .find(|pair| pair.first() == Some(&name.as_str()))
        .map(|pair| pair.get(1).copied().unwrap_or_default())
    else {
        return Err(stopped(
            cwd,
            "branch-missing",
            format!("This repository has no local branch {branch}. Nothing was pushed."),
        ));
    };
    if worktree.is_empty() {
        return Err(stopped(
            cwd,
            "branch-not-checked-out",
            format!(
                "{branch} is not checked out in any worktree of this repository. Nothing was pushed. Check it out in a worktree, then try again."
            ),
        ));
    }
    // Git keeps the path of a worktree moved by hand, and anything may be there
    // now.
    let common = |checkout: &str| {
        let folder = fs::canonicalize(checkout).ok()?;
        let found = Call::new(
            "GitManager.worktreeOfBranch.commonDir",
            checkout,
            &["rev-parse", "--git-common-dir"],
        )
        .stdout()
        .ok()?;
        fs::canonicalize(folder.join(found.strip_suffix('\n').unwrap_or(&found))).ok()
    };
    let own = common(cwd);
    if own.is_none() || own != common(worktree) {
        return Err(stopped(
            cwd,
            "worktree-stale",
            format!(
                "{worktree}, where Git lists {branch}, is not a worktree of this repository now. Nothing was pushed. Run git worktree repair or prune, then try again."
            ),
        ));
    }
    Ok(worktree.to_string())
}

fn head_moved(cwd: &str, wanted: Option<&str>, branch: Option<&str>) -> Result<(), Stopped> {
    match wanted {
        Some(wanted) if Some(wanted) != branch => Err(stopped(
            cwd,
            "head-moved",
            format!(
                "{wanted} is no longer checked out at {cwd}. No pull request was opened. Try again."
            ),
        )),
        _ => Ok(()),
    }
}

/// The push, after `approved`: the digest of the hooks a person approved, or
/// null for none yet. Where the repository has other hooks nothing is pushed.
fn pushed_with_approval(
    state: &AppState,
    cwd: &str,
    branch: Option<&str>,
    approved: &Value,
    push: impl FnOnce() -> Result<Pushed, Stopped>,
) -> Result<Pushed, Stopped> {
    let hooks = ocean_git::hooks::push_hooks(cwd).map_err(|_| {
        stopped(
            cwd,
            "push-hooks-unreadable",
            "Could not read the repository's push hooks. Nothing was pushed.",
        )
    })?;
    let Some(hooks) = hooks else {
        return push();
    };
    if approved.as_str() != Some(hooks.digest.as_str()) {
        let commands: Vec<Value> = hooks
            .commands
            .iter()
            .map(|(name, command)| json!({ "name": name, "command": command }))
            .collect();
        let branch = branch.unwrap_or_default();
        let message =
            format!("Pushing {branch} would run repository hooks that were not approved.");
        return Err(Stopped {
            error: json!({
                "_tag": "GitPushHooksUnapprovedError",
                "branch": branch,
                "files": hooks.files,
                "commands": commands,
                "digest": hooks.digest,
            }),
            message,
        });
    }
    let state_dir = state
        .settings
        .state_dir()
        .ok_or_else(|| stopped(cwd, "push-failed", "This server keeps no state."))?;
    ocean_git::hooks::with_approved_hooks(cwd, &state_dir, &hooks, push)?
}

fn push(
    state: &AppState,
    cwd: &str,
    branch: Option<&str>,
    expected: Option<&str>,
    approved: Option<&Value>,
) -> Result<Pushed, Stopped> {
    let cancel = AtomicBool::new(false);
    let run = || push_branch(cwd, branch, expected, &cancel);
    let pushed = match approved {
        Some(approved) => pushed_with_approval(state, cwd, branch, approved, run)?,
        None => run()?,
    };
    if pushed.pushed {
        pull_request_open::share_branch_base(state, cwd, &pushed.branch);
    }
    Ok(pushed)
}

fn push_branch(
    cwd: &str,
    branch: Option<&str>,
    expected: Option<&str>,
    cancel: &AtomicBool,
) -> Result<Pushed, Stopped> {
    push_current_branch(cwd, branch, expected, cancel).map_err(|failed| {
        let reason = failed
            .reason
            .map(|reason| format!(" ({reason})"))
            .unwrap_or_default();
        stopped(
            cwd,
            "push-failed",
            format!(
                "Could not push {}: {}{reason}",
                branch.unwrap_or_default(),
                failed.detail
            ),
        )
    })
}

fn push_and_open(state: &Arc<AppState>, cwd: &str, input: &Value) -> Result<Value, Stopped> {
    let head = input["headBranch"].as_str();
    let status = ocean_git::status_details_remote(cwd, false)?;
    let branch = status.branch.as_deref();
    head_moved(cwd, head, branch)?;
    let has_upstream = status.upstream_ref.is_some();
    let needs_push = match branch {
        None => false,
        // A current upstream says nothing about a separate push remote.
        Some(branch) => {
            !has_upstream
                || status.ahead_count > 0
                || push_target(cwd, branch, true)
                    .unwrap_or(None)
                    .is_some_and(|target| target.2)
        }
    };
    if needs_push && let Some(branch) = branch {
        pull_request_open::refuse_base_head(state, cwd, branch, has_upstream)?;
    }
    let pushed = needs_push
        .then(|| push(state, cwd, branch, head, input.get("approvedDigest")))
        .transpose()?;
    // Publishing records the upstream, which the pull request needs to find its
    // head.
    if !has_upstream
        && let Some(done) = &pushed
        && done.pushed
        && done.set_upstream == Some(false)
    {
        return Err(stopped(
            cwd,
            "upstream-not-recorded",
            format!(
                "Pushed {} to {}, but could not record it as the branch's upstream. Set the upstream, then try again.",
                branch.unwrap_or_default(),
                done.upstream_branch.as_deref().unwrap_or_default(),
            ),
        ));
    }
    let opened = pull_request_open::open(&pull_request_open::Open {
        state,
        cwd,
        fallback_branch: None,
        expected_branch: head,
        pushed: pushed.as_ref(),
        content: pull_request_open::Content::Given {
            title: input["title"].as_str().unwrap_or_default(),
            body: input["body"].as_str().unwrap_or_default(),
            base: input["baseBranch"].as_str(),
            draft: input["draft"] == true,
        },
        phase: &|_| {},
    });
    opened.map_err(|cause| {
        let Some(branch) = branch.filter(|_| pushed.is_some() || has_upstream) else {
            return cause;
        };
        // The branch reached the remote, so a retry must not read this as a
        // failed push.
        let done = pushed.as_ref().filter(|done| done.pushed);
        let branch = done.map_or(branch, |done| done.branch.as_str());
        let how = match &pushed {
            _ if done.is_some() => "pushed",
            None => "not_needed",
            Some(_) => "already_pushed",
        };
        let mut error = json!({
            "_tag": "GitPullRequestNotOpenedError",
            "cwd": cwd,
            "branch": branch,
            "push": how,
            "cause": cause.error,
        });
        if let Some(to) = done.and_then(|done| done.upstream_branch.as_deref()) {
            error["pushedTo"] = json!(to);
        }
        let said = match (how, done.and_then(|done| done.upstream_branch.as_deref())) {
            ("pushed", Some(to)) => format!("Pushed {branch} to {to}"),
            ("pushed", None) => format!("Pushed {branch}"),
            ("not_needed", _) => format!("{branch} needed no push"),
            _ => format!("{branch} was already pushed"),
        };
        Stopped {
            error,
            message: format!("{said}, but could not open the pull request."),
        }
    })
}

/// What a pull request operation's error says to a person.
fn said(error: &Value) -> String {
    match (error["operation"].as_str(), error["detail"].as_str()) {
        (Some(operation), Some(detail)) => {
            format!("Pull request operation {operation} failed: {detail}")
        }
        _ => error["requirement"]
            .as_str()
            .unwrap_or("This host has no working credentials.")
            .to_string(),
    }
}

fn reference(project_id: &Value, result: &Value) -> Option<Value> {
    let (host, repository, number) = parse_url(result["url"].as_str()?)?;
    Some(json!({"projectId": project_id, "host": host,
                "repository": repository, "number": number}))
}

/// Makes it a draft, or says why it is not one.
fn draft(state: &Arc<AppState>, project_id: &Value, result: &Value) -> Option<String> {
    let Some(reference) = reference(project_id, result) else {
        return Some("The host does not list it yet.".to_string());
    };
    if result["status"] == "opened_existing" {
        let mut fresh = reference.clone();
        fresh["allowStale"] = json!(false);
        match pr_service::answer(state, "pullRequests.summary", &fresh) {
            Ok(summary) if summary["isDraft"] == true => return None,
            Ok(_) => {}
            Err(error) => return Some(said(&error)),
        }
    }
    let mut action = reference;
    action["action"] = json!("draft");
    pr_service::answer(state, "pullRequests.runAction", &action)
        .err()
        .map(|error| said(&error))
}

/// Pushes the branch checked out at `cwd` (or `headBranch`, wherever it is
/// checked out) and opens its pull request. `input` is `{cwd, projectId,
/// headBranch?, title, body, baseBranch?, draft?, private?, labels?,
/// skipHooks?}`; the answer is Node's `GitCreatePullRequestResult` and errors
/// are its tagged errors.
///
/// The repository's push hooks run unless `skipHooks`, or `approvedDigest`,
/// which a caller that may not run the owner's code sends: only the hooks a
/// person approved run, else nothing is pushed.
pub fn create_pull_request(state: &Arc<AppState>, input: &Value) -> Result<Value, Value> {
    let given = input["cwd"].as_str().unwrap_or_default();
    let cwd = match input["headBranch"].as_str() {
        Some(branch) => worktree_of_branch(given, branch).map_err(|stopped| stopped.error)?,
        None => given.to_string(),
    };
    if input["private"] == true {
        return Err(stopped(
            &cwd,
            "private-unsupported",
            "GitHub has no private pull requests. Nothing was pushed. Leave out private to open a public one.",
        )
        .error);
    }
    let run = || push_and_open(state, &cwd, input);
    // A caller that may not run the repository's hooks gets them off for every
    // Git command, not only the push.
    let limited = input["skipHooks"] == true || input.get("approvedDigest").is_some();
    let opened = if limited {
        ocean_git::hooks::without_hooks(&cwd, run).map_err(|failed| Stopped::from(failed).error)?
    } else {
        run()
    };
    let mut result = opened.map_err(|stopped| stopped.error)?;
    let project_id = &input["projectId"];
    // One just opened was asked for as a draft already.
    if input["draft"] == true
        && result["status"] != "created"
        && let Some(why) = draft(state, project_id, &result)
    {
        result["notDrafted"] = json!(why);
    }
    if input["labels"].is_array() {
        let added = reference(project_id, &result).is_some_and(|mut labels| {
            labels["labels"] = input["labels"].clone();
            labels["applied"] = json!(true);
            pr_service::answer(state, "pullRequests.setLabels", &labels).is_ok()
        });
        result["labelsAdded"] = json!(added);
    }
    Ok(result)
}
