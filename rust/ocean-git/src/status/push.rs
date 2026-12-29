//! Where a branch is pushed and the push itself, as Node's `GitVcsDriver`.

use std::{
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

use super::{
    commit::{Call, CommitProgress, watched},
    find_base_branch_for_no_upstream, find_primary_remote_name, list_remote_names,
    read_branch_base, read_config_value, status_details_remote,
};
use crate::refs::{Failed, GitFailure, classify_failure, fetch_failure_detail, reason_detail};

const FETCH_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// What a push did.
#[derive(Debug, Clone)]
pub struct Pushed {
    pub pushed: bool,
    pub branch: String,
    pub upstream_branch: Option<String>,
    /// Whether the branch now tracks what it was pushed to.
    pub set_upstream: Option<bool>,
    /// The push remote, when it is not the upstream's.
    pub push_remote: Option<String>,
}

struct Upstream {
    remote: String,
    branch: String,
    reference: String,
}

struct Destination {
    remote: String,
    branch: String,
    publishes: bool,
    upstream: Option<Upstream>,
    push_remote: Option<String>,
}

fn failed(cwd: &str, detail: impl Into<String>) -> Failed {
    let mut failure = GitFailure::plain("GitVcsDriver.pushCurrentBranch", "git", cwd, detail);
    failure.argument_count = Some(1);
    failure
}

/// Differently named upstreams are bases, not publish targets.
fn is_alias_of_upstream_head(branch: &str, upstream_branch: &str, upstream_ref: &str) -> bool {
    branch == upstream_branch
        || (branch.ends_with(&format!("/{upstream_branch}"))
            && upstream_ref.ends_with(&format!("/{branch}")))
}

fn publish_branch_name<'a>(branch: &'a str, remote: &str) -> &'a str {
    branch
        .trim_matches(|c: char| c.is_ascii_whitespace())
        .strip_prefix(remote)
        .and_then(|rest| rest.strip_prefix('/'))
        .filter(|rest| !rest.is_empty())
        .unwrap_or(branch)
}

fn config(cwd: &str, key: &str) -> Result<Option<String>, Failed> {
    read_config_value(cwd, key)
}

/// `branch.<name>.pushRemote`, else `remote.pushDefault`.
fn configured_push_remote(cwd: &str, branch: &str) -> Result<Option<String>, Failed> {
    let read = |operation: &str, key: &str| -> Result<String, Failed> {
        Ok(Call::new(operation, cwd, &["config", "--get", key])
            .answer()?
            .stdout_lossy()
            .trim_matches(|c: char| c.is_ascii_whitespace())
            .to_string())
    };
    let branch_remote = read(
        "GitVcsDriver.resolvePushRemoteName.branchPushRemote",
        &format!("branch.{branch}.pushRemote"),
    )?;
    if !branch_remote.is_empty() {
        return Ok(Some(branch_remote));
    }
    let default = read(
        "GitVcsDriver.resolvePushRemoteName.remotePushDefault",
        "remote.pushDefault",
    )?;
    Ok(Some(default).filter(|name| !name.is_empty()))
}

fn push_remote_name(
    cwd: &str,
    branch: &str,
    fallback: Option<&str>,
) -> Result<Option<String>, Failed> {
    if let Some(configured) = configured_push_remote(cwd, branch)? {
        return Ok(Some(configured));
    }
    if let Some(fallback) = fallback {
        return Ok(Some(fallback.to_string()));
    }
    Ok(find_primary_remote_name(cwd).unwrap_or(None))
}

fn current_upstream_ref(cwd: &str, branch: &str) -> Result<Option<String>, Failed> {
    let spec = format!("{branch}@{{upstream}}");
    let output = Call::new(
        "GitVcsDriver.resolveCurrentUpstream",
        cwd,
        &["rev-parse", "--symbolic-full-name", &spec],
    )
    .answer()?
    .stdout_lossy();
    let line = output.trim_matches(|c: char| c.is_ascii_whitespace());
    let line = line
        .strip_prefix("refs/remotes/")
        .or_else(|| line.strip_prefix("refs/heads/"))
        .unwrap_or(line);
    Ok(Some(line)
        .filter(|line| !line.is_empty() && *line != spec)
        .map(str::to_string))
}

fn split_upstream(cwd: &str, reference: String) -> Option<Upstream> {
    let mut remotes = list_remote_names(cwd, &[]).unwrap_or_default();
    remotes.sort_by_key(|name| std::cmp::Reverse(name.len()));
    let known = remotes.iter().find_map(|remote| {
        let branch = reference.strip_prefix(remote.as_str())?.strip_prefix('/')?;
        Some((remote.clone(), branch.to_string()))
    });
    let (remote, branch) = known.or_else(|| {
        reference
            .split_once('/')
            .map(|(remote, branch)| (remote.to_string(), branch.to_string()))
    })?;
    (!remote.is_empty() && !branch.is_empty()).then_some(Upstream {
        remote,
        branch,
        reference,
    })
}

fn destination(cwd: &str, branch: &str, has_upstream: bool) -> Result<Option<Destination>, Failed> {
    let branch_remote = format!("branch.{branch}.remote");
    if !has_upstream {
        // A deleted upstream keeps its config: republish to it when it was this
        // branch's own, otherwise it was the base, so keep that before publishing.
        let mut gone = None;
        let mut gone_base = None;
        let merge = config(cwd, &format!("branch.{branch}.merge"))?;
        let merge = merge
            .as_deref()
            .and_then(|value| value.strip_prefix("refs/heads/"))
            .filter(|value| !value.is_empty());
        let configured = config(cwd, &branch_remote)?;
        if let Some(merge) = merge
            && let Some(remote) = configured.as_deref().filter(|remote| *remote != ".")
        {
            let reference = format!("{remote}/{merge}");
            let found = Upstream {
                remote: remote.to_string(),
                branch: merge.to_string(),
                reference: reference.clone(),
            };
            if is_alias_of_upstream_head(branch, merge, &reference) {
                gone = Some(found);
            } else {
                gone_base = Some(found);
            }
        }
        let Some(remote) =
            push_remote_name(cwd, branch, gone.as_ref().map(|gone| gone.remote.as_str()))?
        else {
            return Ok(None);
        };
        let name = match &gone {
            Some(gone) => gone.branch.clone(),
            // A gone local upstream still gets the full local name.
            None if configured.as_deref() == Some(".") => branch.to_string(),
            None => publish_branch_name(branch, &remote).to_string(),
        };
        return Ok(Some(Destination {
            remote,
            branch: name,
            publishes: true,
            upstream: gone_base,
            push_remote: None,
        }));
    }

    if config(cwd, &branch_remote)?.as_deref() == Some(".") {
        let Some(local) = current_upstream_ref(cwd, branch).unwrap_or(None) else {
            return Ok(None);
        };
        // A local upstream is a base; publish under the full local name.
        let Some(remote) = push_remote_name(cwd, branch, None).unwrap_or(None) else {
            return Ok(None);
        };
        return Ok(Some(Destination {
            remote,
            branch: branch.to_string(),
            publishes: true,
            upstream: Some(Upstream {
                remote: ".".to_string(),
                branch: local.clone(),
                reference: local,
            }),
            push_remote: None,
        }));
    }

    // The named branch's upstream, not HEAD's, which may have moved.
    let Some(upstream) = current_upstream_ref(cwd, branch)
        .unwrap_or(None)
        .and_then(|reference| split_upstream(cwd, reference))
    else {
        return Ok(None);
    };
    if is_alias_of_upstream_head(branch, &upstream.branch, &upstream.reference) {
        // A fork workflow pushes to the push remote and keeps the upstream for pulls.
        let push_remote = configured_push_remote(cwd, branch)
            .unwrap_or(None)
            .filter(|remote| *remote != upstream.remote);
        return Ok(Some(Destination {
            remote: push_remote
                .clone()
                .unwrap_or_else(|| upstream.remote.clone()),
            branch: upstream.branch.clone(),
            publishes: false,
            upstream: Some(upstream),
            push_remote,
        }));
    }
    let remote = push_remote_name(cwd, branch, None)
        .unwrap_or(None)
        .unwrap_or_else(|| upstream.remote.clone());
    let name = publish_branch_name(branch, &remote).to_string();
    Ok(Some(Destination {
        remote,
        branch: name,
        publishes: true,
        upstream: Some(upstream),
        push_remote: None,
    }))
}

/// Where a push of `branch` would go: remote, branch and whether by push remote.
pub fn push_target(
    cwd: &str,
    branch: &str,
    has_upstream: bool,
) -> Result<Option<(String, String, bool)>, Failed> {
    Ok(destination(cwd, branch, has_upstream)?
        .map(|found| (found.remote, found.branch, found.push_remote.is_some())))
}

fn remote_contains(cwd: &str, remote_ref: &str, head: &str) -> bool {
    let reference = format!("refs/remotes/{remote_ref}");
    Call::new(
        "GitVcsDriver.pushCurrentBranch.publishContainsHead",
        cwd,
        &["merge-base", "--is-ancestor", head, &reference],
    )
    .answer()
    .is_ok_and(|output| output.code == 0)
}

/// Only an answering remote without the branch proves it was deleted.
fn remote_branch_gone(cwd: &str, remote: &str, branch: &str) -> bool {
    let reference = format!("refs/heads/{branch}");
    let args = [
        "ls-remote",
        "--exit-code",
        "--heads",
        "--",
        remote,
        &reference,
    ];
    let mut call = Call::new(
        "GitVcsDriver.pushCurrentBranch.remoteBranchGone",
        cwd,
        &args,
    );
    call.english = true;
    call.timeout = Some(FETCH_TIMEOUT);
    let Ok(output) = call.answer() else {
        return false;
    };
    match output.code {
        2 => true,
        // The pattern also matches a longer ref that ends with it.
        0 => !output
            .stdout_lossy()
            .split('\n')
            .any(|line| line.ends_with(&format!("\t{reference}"))),
        _ => false,
    }
}

/// A fetched ref is evidence of the push destination only when both are one URL.
fn pushes_only_to_fetch_url(cwd: &str, remote: &str) -> bool {
    let read = |operation: &str, args: &[&str]| {
        Call::new(operation, cwd, args).stdout().unwrap_or_default()
    };
    let fetch = read(
        "GitVcsDriver.pushesOnlyToFetchUrl.fetchUrl",
        &["remote", "get-url", "--", remote],
    );
    let push = read(
        "GitVcsDriver.pushesOnlyToFetchUrl.pushUrls",
        &["remote", "get-url", "--push", "--all", "--", remote],
    );
    fetch
        .strip_suffix('\n')
        .is_some_and(|url| !url.contains('\n'))
        && push == fetch
}

/// Node's `fetchRemoteTrackingBranch`.
pub(super) fn fetch_tracking_checked(cwd: &str, remote: &str, branch: &str) -> Result<(), Failed> {
    let spec = format!("+refs/heads/{branch}:refs/remotes/{remote}/{branch}");
    let args = ["fetch", "--quiet", "--no-tags", "--", remote, &spec];
    let mut call = Call::new("GitVcsDriver.fetchRemoteTrackingBranch", cwd, &args);
    call.english = true;
    call.timeout = Some(FETCH_TIMEOUT);
    let output = call.answer()?;
    if output.code == 0 {
        return Ok(());
    }
    let stderr = output.stderr_lossy();
    let reason = classify_failure(&stderr);
    let detail = fetch_failure_detail(&stderr).unwrap_or_else(|| reason_detail(reason));
    Err(call.failure(&output, reason, detail))
}

fn fetch_tracking(cwd: &str, remote: &str, branch: &str) -> bool {
    fetch_tracking_checked(cwd, remote, branch).is_ok()
}

pub(super) fn write_config(cwd: &str, key: &str, value: &str) -> Result<(), Failed> {
    let args = ["config", "--", key, value];
    let mut call = Call::new("GitVcsDriver.writeConfigValue", cwd, &args);
    call.english = true;
    let mut attempt = 0;
    loop {
        let output = call.answer()?;
        if output.code == 0 {
            return Ok(());
        }
        // Git never waits for .git/config.lock, and another Git can hold it.
        if classify_failure(&output.stderr_lossy()) == Some("config_locked") && attempt < 10 {
            attempt += 1;
            thread::sleep(Duration::from_millis(50));
            continue;
        }
        return Err(call.classified(&output));
    }
}

/// `push -u` exits 0 without the upstream when the config is locked, so it is
/// recorded by writes that retry.
fn record_upstream(cwd: &str, branch: &str, remote: &str, published: &str) -> bool {
    let record = || -> Result<(), Failed> {
        write_config(
            cwd,
            &format!("branch.{branch}.merge"),
            &format!("refs/heads/{published}"),
        )?;
        write_config(cwd, &format!("branch.{branch}.remote"), remote)?;
        let rebase = config(cwd, "branch.autoSetupRebase")?;
        if matches!(rebase.as_deref(), Some("always" | "remote")) {
            write_config(cwd, &format!("branch.{branch}.rebase"), "true")?;
        }
        Ok(())
    };
    record().is_ok()
}

/// Watches for the one hook that can stop a push.
#[derive(Default)]
struct PrePush(Mutex<Option<String>>);

impl CommitProgress for PrePush {
    fn output(&self, _: &str, _: &str) {}
    fn hook_started(&self, _: &str) {}
    fn hook_finished(&self, name: &str, exit_code: Option<i64>, _: u64, nested: bool) {
        if name != "pre-push" || nested || exit_code == Some(0) {
            return;
        }
        let status = exit_code.map_or_else(
            || "failed".to_string(),
            |code| format!("exited with status {code}"),
        );
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(format!(
            "The pre-push hook {status}. Push this branch from a terminal to see its output."
        ));
    }
}

fn run_push(
    operation: &str,
    cwd: &str,
    args: &[&str],
    hooks: bool,
    cancel: &AtomicBool,
) -> Result<(), Failed> {
    let mut without: Vec<&str> = vec!["-c", "core.hooksPath=/dev/null"];
    without.extend_from_slice(args);
    let mut call = Call::new(operation, cwd, if hooks { args } else { &without });
    call.english = true;
    // A deadline could leave the remote half told.
    call.timeout = None;
    call.cancel = Some(cancel);
    let pre_push = PrePush::default();
    let output = watched(call, &pre_push)?;
    if output.code == 0 {
        return Ok(());
    }
    let hook = pre_push
        .0
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    Err(match hook {
        Some(detail) => call.failure(&output, Some("push_hook_failed"), &detail),
        None => {
            let reason = classify_failure(&output.stderr_lossy());
            call.failure(&output, reason, reason_detail(reason))
        }
    })
}

/// Pushes the checked-out branch, or `fallback` from a detached read, running
/// the repository's hooks only when `hooks`.
pub fn push_current_branch(
    cwd: &str,
    fallback: Option<&str>,
    expected: Option<&str>,
    hooks: bool,
    cancel: &AtomicBool,
) -> Result<Pushed, Failed> {
    // Fetches first so the branch, upstream and divergence reads stay close together.
    let details = status_details_remote(cwd, true)?;
    if let Some(expected) = expected
        && details.branch.as_deref() != Some(expected)
    {
        return Err(failed(
            cwd,
            format!("{expected} is no longer checked out at {cwd}. Nothing was pushed."),
        ));
    }
    let Some(branch) = details.branch.as_deref().or(fallback) else {
        return Err(failed(cwd, "Cannot push from detached HEAD."));
    };
    if cancel.load(Ordering::Relaxed) {
        return Err(failed(cwd, "Git command was cancelled."));
    }
    // Pushed by its own ref, so a checkout that changes meanwhile sends no other commits.
    let source = match &details.branch {
        Some(name) => format!("refs/heads/{name}"),
        None => "HEAD".to_string(),
    };
    let has_upstream = details.upstream_ref.is_some();
    let no_delta = details.ahead_count == 0 && details.behind_count == 0;
    let found = destination(cwd, branch, has_upstream)?;
    let skipped = |upstream_branch: Option<String>, push_remote: Option<String>| Pushed {
        pushed: false,
        branch: branch.to_string(),
        upstream_branch,
        set_upstream: None,
        push_remote,
    };
    if no_delta && has_upstream {
        match found.as_ref().and_then(|found| {
            found
                .push_remote
                .as_ref()
                .map(|remote| (remote, &found.branch))
        }) {
            None => {
                // A local upstream and a separate push URL leave the destination unchecked.
                let up_to_date = found.as_ref().is_none_or(|found| {
                    found
                        .upstream
                        .as_ref()
                        .is_none_or(|upstream| upstream.remote != ".")
                        && pushes_only_to_fetch_url(cwd, &found.remote)
                        // A branch that tracks a base has no remote branch yet.
                        && (found.publishes
                            || !remote_branch_gone(cwd, &found.remote, &found.branch))
                });
                if up_to_date {
                    return Ok(skipped(details.upstream_ref.clone(), None));
                }
            }
            Some((remote, name)) => {
                let reference = format!("{remote}/{name}");
                // The local ref can be stale when the branch was deleted elsewhere.
                if pushes_only_to_fetch_url(cwd, remote)
                    && fetch_tracking(cwd, remote, name)
                    && remote_contains(cwd, &reference, &source)
                {
                    return Ok(skipped(Some(reference), Some(remote.clone())));
                }
            }
        }
    } else if no_delta
        && find_base_branch_for_no_upstream(cwd, branch, false)
            .unwrap_or(None)
            .is_some()
    {
        let Some(found) = &found else {
            return Ok(skipped(None, None));
        };
        // The diff base can contain HEAD while the publish branch is still behind.
        if remote_contains(cwd, &format!("{}/{}", found.remote, found.branch), &source)
            && pushes_only_to_fetch_url(cwd, &found.remote)
        {
            return Ok(skipped(None, None));
        }
    }

    if found.is_none()
        && (!has_upstream
            || config(cwd, &format!("branch.{branch}.remote"))?.as_deref() == Some("."))
    {
        return Err(failed(
            cwd,
            "Cannot push because no git remote is configured for this repository.",
        ));
    }

    let done =
        |upstream_branch: Option<String>, set_upstream: bool, push_remote: Option<String>| Pushed {
            pushed: true,
            branch: branch.to_string(),
            upstream_branch,
            set_upstream: Some(set_upstream),
            push_remote,
        };

    if let Some(found) = &found
        && found.publishes
    {
        // Publishing retargets the upstream, so keep its comparison base first.
        if let Some(upstream) = &found.upstream
            && read_branch_base(cwd, branch)?.is_none()
        {
            write_config(
                cwd,
                &format!("branch.{branch}.ocean-merge-base"),
                &upstream.branch,
            )?;
            let key = format!("branch.{branch}.ocean-merge-base-ref");
            if config(cwd, &key)?.is_none() {
                let value = if upstream.remote == "." {
                    format!("refs/heads/{}", upstream.branch)
                } else {
                    format!("refs/remotes/{}", upstream.reference)
                };
                write_config(cwd, &key, &value)?;
            }
        }
        let refspec = format!("{source}:refs/heads/{}", found.branch);
        run_push(
            if found.upstream.is_some() {
                "GitVcsDriver.pushCurrentBranch.pushOwnBranch"
            } else {
                "GitVcsDriver.pushCurrentBranch.pushWithUpstream"
            },
            cwd,
            &["push", "--", &found.remote, &refspec],
            hooks,
            cancel,
        )?;
        let recorded = record_upstream(cwd, branch, &found.remote, &found.branch);
        return Ok(done(
            Some(format!("{}/{}", found.remote, found.branch)),
            recorded,
            None,
        ));
    }

    if let Some(found) = &found
        && let Some(upstream) = &found.upstream
    {
        let refspec = format!("{source}:refs/heads/{}", found.branch);
        run_push(
            "GitVcsDriver.pushCurrentBranch.pushUpstream",
            cwd,
            &["push", "--", &found.remote, &refspec],
            hooks,
            cancel,
        )?;
        let shown = match &found.push_remote {
            Some(_) => format!("{}/{}", found.remote, found.branch),
            None => upstream.reference.clone(),
        };
        return Ok(done(Some(shown), false, found.push_remote.clone()));
    }

    if let Some(expected) = expected {
        // A plain push sends whatever is checked out now.
        return Err(failed(
            cwd,
            format!("Could not resolve where to push {expected}. Nothing was pushed."),
        ));
    }
    run_push(
        "GitVcsDriver.pushCurrentBranch.push",
        cwd,
        &["push"],
        hooks,
        cancel,
    )?;
    Ok(done(details.upstream_ref.clone(), false, None))
}
