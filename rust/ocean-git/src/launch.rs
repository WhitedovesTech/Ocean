//! What preparing a new thread's worktree asks Git, as Node's
//! `GitWorkflowService` and `GitVcsDriverCore.fetchRemote` do.

use std::{ffi::OsStr, path::Path, time::Duration};

use crate::refs::{Failed, GitFailure, classify_failure, driver_failure, require_repository};
use crate::runner::{GitOutput, RunGitOptions, Runner, run_git_with_options};
use crate::status::list_remote_names;

const FETCH_TIMEOUT: Duration = Duration::from_secs(5 * 60);

fn run(
    operation: &str,
    cwd: &str,
    args: &[&str],
    env: &[(&str, &OsStr)],
    timeout: Duration,
) -> Result<GitOutput, Failed> {
    let options = RunGitOptions {
        timeout: Some(timeout),
        ..RunGitOptions::new(Runner::Driver, true)
    };
    run_git_with_options(operation, Path::new(cwd), args, env, None, options)
        .map_err(|error| driver_failure(operation, cwd, args.len(), &error))
}

fn usual(operation: &str, cwd: &str, args: &[&str]) -> Result<GitOutput, Failed> {
    run(operation, cwd, args, &[], Duration::from_secs(30))
}

/// The commit `revision` names, when it names one here.
pub fn resolve_commit(cwd: &str, revision: &str) -> Option<String> {
    let revision = format!("{revision}^{{commit}}");
    let output = usual(
        "GitVcsDriver.resolveCommit",
        cwd,
        &["rev-parse", "--verify", &revision],
    )
    .ok()?;
    (output.code == 0).then(|| output.stdout_lossy().trim().to_string())
}

/// Whether `name` names a commit.
pub fn has_commit(cwd: &str, name: &str) -> Result<bool, Failed> {
    require_repository("GitWorkflowService.hasCommit", cwd)?;
    let revision = format!("{name}^{{commit}}");
    Ok(usual(
        "GitWorkflowService.hasCommit",
        cwd,
        &["rev-parse", "--verify", &revision],
    )?
    .code
        == 0)
}

/// Whether any ref is called `name`, local or remote.
pub fn has_ref_named(cwd: &str, name: &str) -> Result<bool, Failed> {
    // Pattern characters would widen the match.
    if name.contains(['*', '?', '[', '\\']) {
        return Ok(false);
    }
    require_repository("GitWorkflowService.hasRefNamed", cwd)?;
    let pattern = format!("refs/**/{name}");
    let output = usual(
        "GitWorkflowService.hasRefNamed",
        cwd,
        &["for-each-ref", "--count=1", "--format=%(refname)", &pattern],
    )?;
    Ok(!output.stdout_lossy().trim().is_empty())
}

pub fn remote_branch_exists(cwd: &str, remote: &str, name: &str) -> Result<bool, Failed> {
    crate::status::remote_branch_exists(cwd, remote, name)
}

pub fn remote_exists(cwd: &str, remote: &str) -> Result<bool, Failed> {
    Ok(list_remote_names(cwd, &[])?
        .iter()
        .any(|known| known == remote))
}

pub fn local_branch_names(cwd: &str) -> Result<Vec<String>, Failed> {
    let output = usual(
        "GitVcsDriver.listLocalBranchNames",
        cwd,
        &[
            "branch",
            "--list",
            "--no-column",
            "--format=%(refname:lstrip=2)",
        ],
    )?;
    Ok(output
        .stdout_lossy()
        .split('\n')
        .map(|line| line.trim_matches(|c: char| c.is_ascii_whitespace()))
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect())
}

/// The branch `<remote>/HEAD` points at, when the remote still has it.
pub fn default_branch(cwd: &str, remote: &str) -> Result<Option<String>, Failed> {
    let head = format!("refs/remotes/{remote}/HEAD");
    let output = usual(
        "GitVcsDriver.resolveDefaultBranchName",
        cwd,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--symbolic-full-name",
            &head,
        ],
    )?;
    if output.code != 0 {
        return Ok(None);
    }
    let prefix = format!("refs/remotes/{remote}/");
    Ok(output
        .stdout_lossy()
        .trim()
        .strip_prefix(&prefix)
        .filter(|name| !name.is_empty())
        .map(str::to_string))
}

/// A branch on a remote that a new worktree can start from.
#[derive(Debug, Clone)]
pub struct RemoteBase {
    pub remote: String,
    pub branch: String,
}

pub fn remote_base(cwd: &str, name: &str) -> Result<Option<RemoteBase>, Failed> {
    let mut remotes = list_remote_names(cwd, &[])?;
    remotes.sort_by_key(|name| std::cmp::Reverse(name.len()));
    let exact = format!("refs/heads/{name}");
    // Upstream atoms read config even before the tracking ref has been fetched.
    let listed = usual(
        "GitVcsDriver.resolveWorktreeBaseRemote",
        cwd,
        &[
            "for-each-ref",
            "--format=%(refname)\t%(upstream:remotename)\t%(upstream:remoteref)",
            &exact,
        ],
    )?;
    if listed.code != 0 {
        return Err(exit_failure(
            "GitVcsDriver.resolveWorktreeBaseRemote",
            cwd,
            3,
            &listed,
        ));
    }
    let text = listed.stdout_lossy();
    let local = text
        .split('\n')
        .map(|line| line.split('\t').collect::<Vec<_>>())
        .find(|fields| fields[0] == exact);
    let target = match local {
        // A remote of "." tracks another local branch; it is not a remote name.
        Some(fields) => {
            let remote = fields.get(1).copied().unwrap_or_default();
            fields
                .get(2)
                .and_then(|merge| merge.strip_prefix("refs/heads/"))
                .filter(|_| remotes.iter().any(|known| known == remote))
                .map(|branch| (remote.to_string(), branch.to_string()))
        }
        None => remotes.iter().find_map(|remote| {
            name.strip_prefix(remote.as_str())?
                .strip_prefix('/')
                .filter(|branch| !branch.is_empty())
                .map(|branch| (remote.clone(), branch.to_string()))
        }),
    };
    let (remote, branch) = target.unwrap_or_else(|| ("origin".to_string(), name.to_string()));
    let odd = |c: char| c <= ' ' || "\u{7f}~^:?*[\\".contains(c);
    // `<remote>/HEAD` is a pointer, and a revision expression is no branch name.
    let named = remotes.contains(&remote)
        && branch != "HEAD"
        && !branch.starts_with('-')
        && !branch.contains(odd)
        && !branch.contains("..")
        && !branch.contains("@{");
    Ok(named.then_some(RemoteBase { remote, branch }))
}

fn exit_failure(operation: &str, cwd: &str, arguments: usize, output: &GitOutput) -> Failed {
    let stderr = output.stderr_lossy();
    let reason = classify_failure(&stderr);
    let mut failure = GitFailure::plain(operation, "git", cwd, crate::refs::reason_detail(reason));
    failure.argument_count = Some(arguments);
    failure.exit_code = Some(output.code);
    failure.stdout_length = Some(output.stdout_lossy().encode_utf16().count());
    failure.stderr_length = Some(stderr.encode_utf16().count());
    failure.reason = reason;
    failure
}

/// `key=value` appended after the configuration the server inherited.
/// Leaves malformed `GIT_CONFIG_COUNT` untouched for Git to report.
fn config_env_from(inherited: Option<&str>, entries: &[(&str, &str)]) -> Vec<(String, String)> {
    let count = match inherited {
        None | Some("") => Some(0),
        Some(value) => crate::runner::parse_config_count(value),
    };
    let Some((count, next)) =
        count.and_then(|count| Some((count, count.checked_add(entries.len())?)))
    else {
        return Vec::new();
    };
    let mut env = vec![("GIT_CONFIG_COUNT".to_string(), next.to_string())];
    for (offset, (key, value)) in entries.iter().enumerate() {
        env.push((
            format!("GIT_CONFIG_KEY_{}", count + offset),
            (*key).to_string(),
        ));
        env.push((
            format!("GIT_CONFIG_VALUE_{}", count + offset),
            (*value).to_string(),
        ));
    }
    env
}

fn config_env(entries: &[(&str, &str)]) -> Vec<(String, String)> {
    let inherited = std::env::var("GIT_CONFIG_COUNT").ok();
    config_env_from(inherited.as_deref(), entries)
}

/// Fetches the base's branch and returns its commit and `remote/branch`, or
/// `None` when the remote no longer has it.
pub fn fetch_base(cwd: &str, base: &RemoteBase) -> Result<Option<(String, String)>, Failed> {
    const OPERATION: &str = "GitVcsDriver.fetchRemote";
    let RemoteBase { remote, branch } = base;
    let refspec = format!("+refs/heads/{branch}:refs/remotes/{remote}/{branch}");
    let args = ["fetch", "--quiet", "--no-tags", "--", remote, &refspec];
    let mut quiet: Vec<(String, String)> = [
        ("GCM_INTERACTIVE", "never"),
        ("GIT_ASKPASS", ""),
        ("GIT_TERMINAL_PROMPT", "0"),
        ("SSH_ASKPASS", ""),
        ("SSH_ASKPASS_REQUIRE", "never"),
        ("LANGUAGE", "C"),
    ]
    .map(|(name, value)| (name.to_string(), value.to_string()))
    .to_vec();
    if std::env::var("OCEAN_GIT_PRESERVE_ASKPASS").as_deref() == Ok("1") {
        quiet[1].1 = std::env::var("GIT_ASKPASS").unwrap_or_default();
    }
    // Without these, a dead HTTP socket waits out the whole timeout.
    let mut bounded = quiet.clone();
    bounded.extend(config_env(&[
        ("http.lowSpeedLimit", "1000"),
        ("http.lowSpeedTime", "30"),
    ]));
    let attempt = |env: &[(String, String)]| {
        let env: Vec<(&str, &OsStr)> = env
            .iter()
            .map(|(name, value)| (name.as_str(), OsStr::new(value)))
            .collect();
        run(OPERATION, cwd, &args, &env, FETCH_TIMEOUT)
    };
    let mut output = attempt(&bounded)?;
    if output.code != 0 && worth_a_second_fetch(&output.stderr_lossy()) {
        output = attempt(&quiet)?;
    }
    if output.code != 0 {
        let stderr = output.stderr_lossy();
        let missing = format!("fatal: couldn't find remote ref refs/heads/{branch}");
        if stderr.lines().any(|line| line == missing) {
            return Ok(None);
        }
        let mut failure = exit_failure(OPERATION, cwd, args.len(), &output);
        failure.reason = None;
        failure.detail = crate::refs::fetch_failure_detail(&stderr)
            .map_or_else(|| format!("git fetch {remote} failed"), str::to_string);
        return Err(failure);
    }
    let tracking = format!("refs/remotes/{remote}/{branch}^{{commit}}");
    let found = usual(
        "GitVcsDriver.fetchWorktreeBaseCommit",
        cwd,
        &["rev-parse", "--verify", "--quiet", &tracking],
    )?;
    Ok((found.code == 0).then(|| {
        (
            found.stdout_lossy().trim().to_string(),
            format!("{remote}/{branch}"),
        )
    }))
}

/// A lost ref lock or a stalled socket succeeds on a rerun.
fn worth_a_second_fetch(stderr: &str) -> bool {
    crate::refs::is_ref_lock_failure(stderr)
        || stderr.lines().any(|line| {
            let line = line.trim().to_lowercase();
            line.starts_with("error: rpc failed; curl ")
                || (line.starts_with("fatal: unable to access ")
                    && line.contains(": operation too slow"))
        })
}

/// `renameBranch`: renames to `wanted`, or a free name like it, and returns
/// the name taken.
pub fn rename_branch(cwd: &str, old: &str, wanted: &str) -> Result<String, Failed> {
    static NAMING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    if old == wanted {
        return Ok(wanted.to_string());
    }
    require_repository("GitWorkflowService.renameBranch", cwd)?;
    // Parallel launches often generate one name; the second must see the first's.
    let _held = NAMING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let listed = usual(
        "GitVcsDriver.resolveAvailableBranchName",
        cwd,
        &["for-each-ref", "--format=%(refname:strip=2)", "refs/heads/"],
    )?;
    if listed.code != 0 {
        return Err(exit_failure(
            "GitVcsDriver.resolveAvailableBranchName",
            cwd,
            3,
            &listed,
        ));
    }
    let target = free_name(&listed.stdout_lossy(), wanted);
    let renamed = usual(
        "GitVcsDriver.renameBranch",
        cwd,
        &["branch", "-m", "--", old, &target],
    )?;
    if renamed.code != 0 {
        let exists = |name: &str| {
            usual(
                "GitVcsDriver.branchExists",
                cwd,
                &[
                    "show-ref",
                    "--verify",
                    "--quiet",
                    &format!("refs/heads/{name}"),
                ],
            )
            .is_ok_and(|output| output.code == 0)
        };
        // Git exits non-zero after moving the ref when the config is locked.
        if exists(old) || !exists(&target) {
            let mut failure = exit_failure("GitVcsDriver.renameBranch", cwd, 5, &renamed);
            failure.detail = "git branch rename failed".to_string();
            return Err(failure);
        }
    }
    Ok(target)
}

/// `resolveAvailableBranchName`, over one name per line. Case variants are
/// taken too: loose refs can live on a case-insensitive disk.
fn free_name(listed: &str, wanted: &str) -> String {
    let branches: std::collections::HashSet<String> = listed
        .split('\n')
        .filter(|name| !name.is_empty())
        .map(str::to_lowercase)
        .collect();
    // A branch nested under a name blocks it as surely as one with the name.
    let mut blocked = branches.clone();
    for branch in &branches {
        for (at, _) in branch.match_indices('/') {
            blocked.insert(branch[..at].to_string());
        }
    }
    // An ancestor ref blocks every suffix beneath it, so flatten to a sibling.
    let under_one = wanted
        .match_indices('/')
        .any(|(at, _)| branches.contains(&wanted[..at].to_lowercase()));
    let desired = if under_one {
        wanted.replace('/', "-")
    } else {
        wanted.to_string()
    };
    if !blocked.contains(&desired.to_lowercase()) {
        return desired;
    }
    let mut suffix = 1_u64;
    loop {
        let candidate = format!("{desired}-{suffix}");
        if !blocked.contains(&candidate.to_lowercase()) {
            return candidate;
        }
        suffix += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_env_leaves_malformed_inherited_count_untouched() {
        assert!(config_env_from(Some("bad"), &[("http.lowSpeedLimit", "1000")]).is_empty());
        assert_eq!(
            config_env_from(Some("2"), &[("http.lowSpeedLimit", "1000")]),
            vec![
                ("GIT_CONFIG_COUNT".to_string(), "3".to_string()),
                (
                    "GIT_CONFIG_KEY_2".to_string(),
                    "http.lowSpeedLimit".to_string(),
                ),
                ("GIT_CONFIG_VALUE_2".to_string(), "1000".to_string()),
            ]
        );
    }
}
