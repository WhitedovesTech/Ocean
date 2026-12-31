//! Bringing a pull request's head into a repository and moving a checkout onto
//! it without losing anything, as Node's `GitVcsDriver`.

use std::{
    fs,
    path::Path,
    time::{Duration, UNIX_EPOCH},
};

use super::{branch_exists, commit::Call, push::fetch_tracking_checked};
use crate::{
    refs::{Failed, GitFailure},
    win_path,
};

const SHORT: Duration = Duration::from_secs(5);

fn plain(operation: &str, cwd: &str, detail: &str) -> Failed {
    GitFailure::plain(operation, "git", cwd, detail)
}

/// Runs a command that must succeed, saying `detail` when it does not.
fn run(operation: &str, cwd: &str, args: &[&str], detail: &str) -> Result<String, Failed> {
    let mut call = Call::new(operation, cwd, args);
    call.english = true;
    let output = call.answer()?;
    if output.code != 0 {
        return Err(call.failure(&output, None, detail));
    }
    Ok(output.stdout_lossy())
}

/// The commit `revision` names.
pub fn resolve_commit(cwd: &str, revision: &str) -> Result<String, Failed> {
    let wanted = format!("{revision}^{{commit}}");
    Ok(Call::new(
        "GitVcsDriver.resolveCommit",
        cwd,
        &["rev-parse", "--verify", &wanted],
    )
    .stdout()?
    .trim()
    .to_string())
}

/// Fetches `reference` into a private ref, so no other fetch can replace it
/// before it is read.
pub fn fetch_ref_commit(
    cwd: &str,
    remote: &str,
    reference: &str,
    token: &str,
) -> Result<String, Failed> {
    let fetched = format!("refs/ocean/fetch-ref/{token}");
    let spec = format!("+{reference}:{fetched}");
    let read = run(
        "GitVcsDriver.fetchRefCommit",
        cwd,
        &[
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            "--",
            remote,
            &spec,
        ],
        "git fetch ref failed",
    )
    .and_then(|_| resolve_commit(cwd, &fetched));
    let drop = ["update-ref", "-d", &fetched];
    let _ = Call::new("GitVcsDriver.fetchRefCommit.dropRef", cwd, &drop).answer();
    read
}

pub fn fetch_ref_into_branch(
    cwd: &str,
    remote: &str,
    reference: &str,
    branch: &str,
) -> Result<(), Failed> {
    let spec = format!("+{reference}:refs/heads/{branch}");
    run(
        "GitVcsDriver.fetchRefIntoBranch",
        cwd,
        &["fetch", "--quiet", "--no-tags", "--", remote, &spec],
        "git fetch ref into branch failed",
    )
    .map(|_| ())
}

/// `git branch` writes a remote start point's upstream itself and fails outright
/// on a locked config, so tracking is recorded afterwards.
pub fn create_branch_at(cwd: &str, branch: &str, start: &str) -> Result<(), Failed> {
    let start = if start == "-" {
        "@{-1}".to_string()
    } else if !start.starts_with("refs/") && branch_exists(cwd, start)? {
        format!("refs/heads/{start}")
    } else {
        start.to_string()
    };
    run(
        "GitVcsDriver.createBranch",
        cwd,
        &["branch", "--no-track", "--", branch, &start],
        "git branch create failed",
    )?;
    let full = Call::new(
        "GitVcsDriver.createBranch.resolveStartPoint",
        cwd,
        &["rev-parse", "--symbolic-full-name", &start],
    )
    .answer()?;
    let tracked = full.stdout_lossy();
    let tracked = tracked.trim();
    if full.code != 0 || !tracked.starts_with("refs/remotes/") {
        return Ok(());
    }
    // The branch is made; a locked config only loses its tracking.
    let option = format!("--set-upstream-to={tracked}");
    let _ = run(
        "GitVcsDriver.createBranch.track",
        cwd,
        &["branch", &option, "--", branch],
        "git branch create failed",
    );
    Ok(())
}

/// Fetches `remote_branch` and points `local` at it.
pub fn fetch_remote_branch(
    cwd: &str,
    remote: &str,
    remote_branch: &str,
    local: &str,
) -> Result<(), Failed> {
    let target = format!("refs/remotes/{remote}/{remote_branch}");
    let spec = format!("+refs/heads/{remote_branch}:{target}");
    run(
        "GitVcsDriver.fetchRemoteBranch.fetch",
        cwd,
        &["fetch", "--quiet", "--no-tags", "--", remote, &spec],
        "Git command exited with a non-zero status.",
    )?;
    if !branch_exists(cwd, local)? {
        return create_branch_at(cwd, local, &target);
    }
    run(
        "GitVcsDriver.fetchRemoteBranch.materialize",
        cwd,
        &["branch", "--force", "--", local, &target],
        "Git command exited with a non-zero status.",
    )
    .map(|_| ())
}

pub fn fetch_remote_tracking_branch(cwd: &str, remote: &str, branch: &str) -> Result<(), Failed> {
    fetch_tracking_checked(cwd, remote, branch)
}

/// Points `branch` at the remote branch, adding the fetch mapping Git insists on.
pub fn set_branch_upstream(
    cwd: &str,
    branch: &str,
    remote: &str,
    name: &str,
) -> Result<(), Failed> {
    let upstream = format!("refs/remotes/{remote}/{name}");
    let args = ["branch", "--set-upstream-to", &upstream, "--", branch];
    let mut call = Call::new("GitVcsDriver.setBranchUpstream", cwd, &args);
    call.english = true;
    let output = call.answer()?;
    if output.code == 0 {
        return Ok(());
    }
    let unmapped = output.stderr_lossy().lines().any(|line| {
        line.starts_with("fatal: cannot set up tracking information; starting point '")
            && line.ends_with("' is not a branch")
    });
    if !unmapped {
        return Err(call.classified(&output));
    }
    let key = format!("remote.{remote}.fetch");
    let mapping = format!("+refs/heads/*:refs/remotes/{remote}/*");
    run(
        "GitVcsDriver.setBranchUpstream.addFetchMapping",
        cwd,
        &["config", "--add", &key, &mapping],
        "Git command exited with a non-zero status.",
    )?;
    call.run().map(|_| ())
}

/// `host/path` of a remote address, to tell two spellings of one repository.
fn repository_key(url: &str) -> String {
    let url = url.trim();
    let rest = match url.split_once("://") {
        Some((_, rest)) => rest.to_string(),
        None => url.replacen(':', "/", 1),
    };
    let rest = rest
        .rsplit_once('@')
        .map_or(rest.as_str(), |(_, rest)| rest);
    let rest = rest.trim_end_matches('/');
    rest.strip_suffix(".git").unwrap_or(rest).to_lowercase()
}

/// The fetch addresses of `git remote -v`, by remote name.
pub fn remote_fetch_urls(cwd: &str) -> Result<Vec<(String, String)>, Failed> {
    let listed = Call::new(
        "GitVcsDriver.ensureRemote.listRemoteUrls",
        cwd,
        &["remote", "-v"],
    )
    .stdout()?;
    Ok(listed
        .lines()
        .filter_map(|line| {
            let (name, rest) = line.split_once('\t')?;
            let (url, direction) = rest.rsplit_once(" (")?;
            // Partial clones append the promisor filter.
            direction
                .starts_with("fetch)")
                .then(|| (name.to_string(), url.to_string()))
        })
        .collect())
}

fn sanitized_remote_name(value: &str) -> String {
    let mut name = String::new();
    for c in value.trim().chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
            name.push(c);
        } else if !name.ends_with('-') {
            name.push('-');
        }
    }
    match name.trim_matches('-') {
        "" => "fork".to_string(),
        name => name.to_string(),
    }
}

/// The remote for `url`, added under `preferred` when there is none.
pub fn ensure_remote(cwd: &str, preferred: &str, url: &str) -> Result<String, Failed> {
    let preferred = sanitized_remote_name(preferred);
    let key = repository_key(url);
    let existing = |remotes: &[(String, String)]| {
        remotes
            .iter()
            .find(|(_, found)| repository_key(found) == key)
            .map(|(name, _)| name.clone())
    };
    let remotes = remote_fetch_urls(cwd)?;
    if let Some(name) = existing(&remotes) {
        return Ok(name);
    }
    let mut name = preferred.clone();
    let mut suffix = 1;
    while remotes.iter().any(|(taken, _)| *taken == name) {
        name = format!("{preferred}-{suffix}");
        suffix += 1;
    }
    match run(
        "GitVcsDriver.ensureRemote.add",
        cwd,
        &["remote", "add", "--", &name, url],
        "Git command exited with a non-zero status.",
    ) {
        Ok(_) => Ok(name),
        // A parallel launch for the same fork may have added it meanwhile.
        Err(failure) => existing(&remote_fetch_urls(cwd)?).ok_or(failure),
    }
}

/// What a refresh of a checkout did.
pub struct Refreshed {
    pub moved: bool,
    pub on_target: bool,
}

const HARDENED: [&str; 4] = [
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.untrackedCache=false",
];

/// Whether the status command prints nothing.
fn is_clean(cwd: &str, args: &[&str]) -> bool {
    let all: Vec<&str> = HARDENED
        .iter()
        .chain(&["-c", "status.showUntrackedFiles=normal"])
        .chain(args)
        .copied()
        .collect();
    let mut call = Call::new("GitVcsDriver.refreshCheckedOutBranch.status", cwd, &all).limit(1);
    call.cut = true;
    call.answer()
        .is_ok_and(|output| output.code == 0 && output.stdout.is_empty() && !output.truncated)
}

fn head_ref(cwd: &str) -> Result<Option<String>, Failed> {
    let mut call = Call::new(
        "GitVcsDriver.refreshCheckedOutBranch.headRef",
        cwd,
        &["symbolic-ref", "--quiet", "HEAD"],
    );
    call.timeout = Some(SHORT);
    let output = call.answer()?;
    Ok((output.code == 0).then(|| output.stdout_lossy().trim().to_string()))
}

/// Removes the lock unless the move installed it as the index.
struct IndexLock(Option<String>);

impl Drop for IndexLock {
    fn drop(&mut self) {
        if let Some(lock) = &self.0 {
            let _ = fs::remove_file(lock);
        }
    }
}

/// Holds the index lock and fills it with the index, keeping its time so Git
/// still distrusts entries written in that second.
fn lock_index(index: &str, lock: &str) -> std::io::Result<()> {
    let mut source = fs::File::open(index)?;
    let mut target = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(lock)?;
    std::io::copy(&mut source, &mut target)?;
    let info = source.metadata()?;
    let modified = info
        .modified()?
        .duration_since(UNIX_EPOCH)
        .map(|age| UNIX_EPOCH + Duration::from_micros(age.as_micros() as u64));
    let mut times = fs::FileTimes::new().set_accessed(info.accessed()?);
    if let Ok(modified) = modified {
        times = times.set_modified(modified);
    }
    target.set_times(times)
}

/// Moves a clean checkout to `target` when nothing would be lost. `branch`
/// names the branch that must be checked out; `reset_when_head` is the commit
/// the checkout may be reset away from.
pub fn refresh_checked_out_branch(
    cwd: &str,
    branch: Option<&str>,
    target: &str,
    reset_when_head: Option<&str>,
) -> Result<Refreshed, Failed> {
    let stayed = |on_target| Refreshed {
        moved: false,
        on_target,
    };
    let head = resolve_commit(cwd, "HEAD")?;
    if head == target {
        let Some(branch) = branch else {
            return Ok(stayed(true));
        };
        // Another branch can sit at the same commit, and a switch can land between reads.
        let reference = format!("refs/heads/{branch}");
        let on = head_ref(cwd)?.as_deref() == Some(reference.as_str())
            && resolve_commit(cwd, &reference)? == target
            && head_ref(cwd)?.as_deref() == Some(reference.as_str());
        return Ok(stayed(on));
    }
    let entry = Call::new(
        "GitVcsDriver.findSubmodules",
        cwd,
        &["ls-tree", "-z", "HEAD", "--", ":/.gitmodules"],
    )
    .stdout()?;
    let submodules = !entry.is_empty();
    let status = [
        "status",
        "--porcelain",
        if submodules {
            "--ignore-submodules=dirty"
        } else {
            "--ignore-submodules=none"
        },
    ];
    let nested = format!("git {}", status.join(" "));
    if !is_clean(cwd, &status)
        || (submodules
            && !is_clean(
                cwd,
                &["submodule", "foreach", "--quiet", "--recursive", &nested],
            ))
    {
        return Ok(stayed(false));
    }
    let ancestor = Call::new(
        "GitVcsDriver.refreshCheckedOutBranch.isAncestor",
        cwd,
        &["merge-base", "--is-ancestor", &head, target],
    )
    .answer()?
    .code
        == 0;
    // Rewritten heads need a reset, only from the commit fetched before.
    if !ancestor && reset_when_head != Some(head.as_str()) {
        return Ok(stayed(false));
    }
    let locked = "GitVcsDriver.refreshCheckedOutBranch.lockIndex";
    let failed = || plain(locked, cwd, "Git index is locked by another command.");
    let location = Call::new(
        "GitVcsDriver.refreshCheckedOutBranch.indexPath",
        cwd,
        &["rev-parse", "--git-path", "index"],
    )
    .stdout()?;
    let base = win_path::real_path(cwd).ok_or_else(failed)?;
    let index = win_path::resolve(&base, location.trim());
    let lock = format!("{index}.lock");
    // Holding index.lock keeps switch, merge and reset from starting.
    if Path::new(&lock).exists() {
        return Err(failed());
    }
    lock_index(&index, &lock).map_err(|_| failed())?;
    let mut held = IndexLock(Some(lock.clone()));
    let now_ref = head_ref(cwd)?;
    let now = resolve_commit(cwd, "HEAD")?;
    let wanted = branch.map(|branch| format!("refs/heads/{branch}"));
    if now != head || wanted.is_some_and(|wanted| now_ref.as_deref() != Some(wanted.as_str())) {
        return Ok(stayed(false));
    }
    if !ancestor {
        // The reset-away commit is kept; a rewritten remote head gives no way back.
        run(
            "GitVcsDriver.refreshCheckedOutBranch.keepPrevious",
            cwd,
            &["update-ref", "refs/ocean/pre-refresh", &head],
            "git failed to record the previous checkout commit",
        )?;
    }
    let checkout = |from: &str, to: &str| -> Result<(), Failed> {
        let args = ["read-tree", "-m", "-u", from, to];
        let env = [("GIT_INDEX_FILE", lock.as_str())];
        let mut call = Call::new("GitVcsDriver.refreshCheckedOutBranch.move", cwd, &args).env(&env);
        // Killing a slow checkout partway strands a half-updated folder.
        call.timeout = None;
        let output = call.answer()?;
        if output.code != 0 {
            let detail = "git failed to move the checkout onto the pull request head";
            return Err(call.failure(&output, None, detail));
        }
        Ok(())
    };
    checkout(&head, target)?;
    let message = format!("refresh: moving to {target}");
    let mut args = vec!["update-ref", "-m", &message];
    match &now_ref {
        None => args.extend(["--no-deref", "HEAD"]),
        Some(reference) => args.push(reference),
    }
    args.extend([target, head.as_str()]);
    if let Err(failure) = run(
        "GitVcsDriver.refreshCheckedOutBranch.moveRef",
        cwd,
        &args,
        "git failed to move the branch onto the pull request head",
    ) {
        let _ = checkout(target, &head);
        return Err(failure);
    }
    fs::rename(&lock, &index).map_err(|_| failed())?;
    held.0 = None;
    Ok(Refreshed {
        moved: true,
        on_target: true,
    })
}
