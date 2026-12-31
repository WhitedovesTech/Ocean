//! Opening a pull request for the checked-out branch, as Node's `GitManager`
//! does with its GitHub provider: which repository the head is in, which branch
//! it goes into, whether one is already open, and what to call it.

use std::{fs, sync::Arc};

use ocean_git::status::{
    commit::Call,
    push::{Pushed, push_target},
    review::collapse_binary_patches,
};
use ocean_providers::scm_prompt::{self, PrPrompt};
use serde_json::{Value, json};

use crate::{
    github_client, repo_identity,
    stacked_action::{Stopped, Writer},
    state::AppState,
};

/// What this host calls a pull request.
pub(crate) struct Terms {
    pub short: &'static str,
    pub with_article: &'static str,
    pub singular: &'static str,
}

const PULL_REQUEST: Terms = Terms {
    short: "PR",
    with_article: "a PR",
    singular: "pull request",
};
const CHANGE_REQUEST: Terms = Terms {
    short: "change request",
    with_article: "a change request",
    singular: "change request",
};

/// The GitHub repository pull requests of this checkout go to.
struct Target {
    host: String,
    /// `owner/name`.
    repository: String,
}

fn target(state: &AppState, cwd: &str) -> Option<Target> {
    let identity = repo_identity::resolve(state, cwd).filter(|identity| identity.github)?;
    Some(Target {
        host: identity.host().to_string(),
        repository: identity.display_name.clone()?,
    })
}

pub(crate) fn terms(state: &AppState, cwd: &str) -> &'static Terms {
    if target(state, cwd).is_some() {
        &PULL_REQUEST
    } else {
        &CHANGE_REQUEST
    }
}

fn config(cwd: &str, key: &str) -> Option<String> {
    let output = Call::new(
        "GitVcsDriver.readConfigValue",
        cwd,
        &["config", "--get", key],
    )
    .answer()
    .ok()?
    .stdout_lossy();
    let value = output.trim_matches(|c: char| c.is_ascii_whitespace());
    (!value.is_empty()).then(|| value.to_string())
}

/// `owner/name` of the repository a remote is, and its owner.
fn remote_repository(cwd: &str, remote: &str) -> Option<String> {
    let key = format!("remote.{remote}.url");
    let args = ["config", "-z", "--get-all", key.as_str()];
    let listed = Call::new("GitManager.readRemoteUrl", cwd, &args)
        .answer()
        .ok()?
        .stdout_lossy();
    let url = listed.split('\0').next().filter(|url| !url.is_empty())?;
    let path = match url.split_once("://") {
        Some((_, rest)) => rest.split_once('/')?.1,
        None => url.split_once(':')?.1,
    };
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let (owner, name) = path.rsplit_once('/')?;
    let owner = owner.rsplit('/').next()?;
    (!owner.is_empty() && !name.is_empty()).then(|| format!("{owner}/{name}"))
}

/// The branch as the host knows it.
struct Head {
    branch: String,
    /// `owner/name` it was pushed to.
    repository: Option<String>,
    cross: bool,
    remote: Option<String>,
}

impl Head {
    fn selector(&self) -> String {
        match self.repository.as_deref().filter(|_| self.cross) {
            Some(repository) => {
                let owner = repository.split('/').next().unwrap_or_default();
                format!("{owner}:{}", self.branch)
            }
            None => self.branch.clone(),
        }
    }
}

/// `remote_override` is the remote a push just used, when not the branch's own.
fn head_context(
    state: &AppState,
    cwd: &str,
    branch: &str,
    upstream: Option<&str>,
    remote_override: Option<&str>,
) -> Head {
    let branch_remote = remote_override
        .map(str::to_string)
        .or_else(|| config(cwd, &format!("branch.{branch}.remote")));
    let remote = branch_remote.clone().filter(|remote| remote != ".");
    let named = upstream
        .filter(|_| branch_remote.as_deref() != Some("."))
        .and_then(|upstream| {
            let prefix = remote.as_deref()?;
            upstream.strip_prefix(prefix)?.strip_prefix('/')
        })
        .filter(|name| !name.is_empty());
    let head_branch = named.unwrap_or(branch).to_string();
    let repository = remote_repository(cwd, remote.as_deref().unwrap_or("origin"));
    let cross = match (&repository, target(state, cwd)) {
        (Some(head), Some(target)) => !head.eq_ignore_ascii_case(&target.repository),
        _ => false,
    };
    Head {
        branch: head_branch,
        repository,
        cross,
        remote,
    }
}

struct Found {
    number: u64,
    url: String,
    base: String,
    head: String,
    title: String,
    draft: bool,
}

/// The pull request a create reply holds, only when it is as whole as Node
/// wants it (`restPullRequestRecord`). Anything less is read back from the host.
fn answered(record: &Value) -> Option<Found> {
    let text = |value: &Value| {
        value
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
    };
    let absent_or_text = |key: &str| {
        record
            .get(key)
            .is_some_and(|value| value.is_null() || value.is_string())
    };
    let head = &record["head"];
    let repository = head.get("repo")?;
    let described = repository.is_null()
        || [
            &repository["name"],
            &repository["full_name"],
            &repository["owner"]["login"],
            &repository["owner"]["type"],
        ]
        .iter()
        .all(|value| value.is_string());
    if !described
        || !record["state"].is_string()
        || !record.get("draft").is_none_or(Value::is_boolean)
        || !absent_or_text("merged_at")
        || !absent_or_text("closed_at")
        || !record["base"]["repo"]["full_name"].is_string()
        || !head["sha"].is_string()
    {
        return None;
    }
    text(&record["updated_at"])
        .filter(|updated| updated.starts_with(|c: char| c.is_ascii_digit()))?;
    Some(Found {
        number: record["number"].as_u64().filter(|number| *number > 0)?,
        url: text(&record["html_url"])?,
        base: text(&record["base"]["ref"])?,
        head: text(&head["ref"])?,
        title: text(&record["title"])?,
        draft: record["draft"] == true,
    })
}

/// The open pull request of this head, into `base` when one is named.
fn find_open(
    state: &AppState,
    cwd: &str,
    head: &Head,
    base: Option<&str>,
) -> Result<Option<Found>, Stopped> {
    // A host that is not GitHub lists nothing.
    let Some(target) = target(state, cwd) else {
        return Ok(None);
    };
    let listed = crate::pr_github::head_pull_requests(
        state,
        &target.host,
        &target.repository,
        &head.branch,
        &["OPEN"],
        100,
    )
    .ok_or_else(|| {
        provider_failure(
            "github",
            "listChangeRequests",
            cwd,
            &head.selector(),
            "GitHub could not list the pull requests.",
        )
    })?;
    let head_repository = head.repository.as_deref().unwrap_or(&target.repository);
    Ok(listed
        .iter()
        .filter(|pr| pr["state"] == "OPEN")
        .filter(|pr| {
            crate::git_remote::heads_from(pr, &head.branch, head_repository, &target.repository)
        })
        .find(|pr| base.is_none_or(|base| pr["baseRefName"] == base))
        .and_then(|pr| {
            let text = |key: &str| pr[key].as_str().unwrap_or_default().to_string();
            Some(Found {
                number: pr["number"].as_u64()?,
                url: text("url"),
                base: text("baseRefName"),
                head: text("headRefName"),
                title: text("title").trim().to_string(),
                draft: pr["isDraft"] == true,
            })
        }))
}

fn provider_failure(
    provider: &str,
    operation: &str,
    cwd: &str,
    reference: &str,
    detail: &str,
) -> Stopped {
    Stopped {
        error: json!({
            "_tag": "SourceControlProviderError",
            "provider": provider,
            "operation": operation,
            "cwd": cwd,
            "reference": reference,
            "detail": detail,
        }),
        message: format!("Source control provider {provider} failed in {operation}: {detail}"),
    }
}

/// Posts the pull request. `Err` carries Node's reason and words.
fn create(
    state: &AppState,
    target: &Target,
    request: &Value,
) -> Result<github_client::Answer, (Option<&'static str>, String)> {
    use github_client::ApiError;
    let path = format!("repos/{}/pulls", target.repository);
    let call = github_client::Call {
        method: "POST",
        body: Some(request),
        ..github_client::Call::get(&path)
    };
    let (answer, _) = github_client::call(state, &target.host, &target.repository, true, call)
        .map_err(|error| match error {
            ApiError::Unauthorized => (
                Some("unauthenticated"),
                "GitHub is not authenticated. Run `gh auth login` (or set GH_TOKEN) and retry."
                    .to_string(),
            ),
            ApiError::RateLimited(_) | ApiError::Paused(_) => (
                Some("rate-limited"),
                "GitHub API rate limit exceeded.".to_string(),
            ),
            ApiError::Unreachable => (Some("unreachable"), "GitHub request failed.".to_string()),
            _ => (None, "GitHub request failed.".to_string()),
        })?;
    let status = answer.status;
    if (200..300).contains(&status) {
        return Ok(answer);
    }
    if status == 404 {
        return Err((
            Some("not-found"),
            format!(
                "GitHub could not find the repository {} on {}, or the credential cannot see it.",
                target.repository, target.host
            ),
        ));
    }
    let said = answer
        .json()
        .and_then(|body| body["message"].as_str().map(str::to_string));
    let reason = match status {
        403 => Some("forbidden"),
        422 => Some("invalid"),
        _ => None,
    };
    Err((
        reason,
        said.map_or_else(
            || format!("GitHub returned HTTP {status}."),
            |said| format!("GitHub returned an error: {said}"),
        ),
    ))
}

fn refused(cwd: &str, selector: &str, reason: Option<&str>, detail: String) -> Stopped {
    let mut stopped = provider_failure("github", "createChangeRequest", cwd, selector, &detail);
    if let Some(reason) = reason {
        stopped.error["reason"] = json!(reason);
    }
    stopped
}

fn resolves(cwd: &str, reference: &str) -> bool {
    Call::new(
        "GitVcsDriver.resolveBranchName",
        cwd,
        &["rev-parse", "--verify", "--quiet", reference],
    )
    .answer()
    .is_ok_and(|output| output.code == 0)
}

fn without_ref_prefix(reference: &str) -> &str {
    reference
        .strip_prefix("refs/heads/")
        .or_else(|| reference.strip_prefix("refs/remotes/"))
        .map_or(reference, |rest| {
            if reference.starts_with("refs/remotes/") {
                rest.split_once('/').map_or(rest, |(_, branch)| branch)
            } else {
                rest
            }
        })
}

fn default_branch(state: &AppState, cwd: &str) -> Option<String> {
    let target = target(state, cwd)?;
    let answer = github_client::rest(
        state,
        &target.host,
        Some(&target.repository),
        "GET",
        &format!("repos/{}", target.repository),
        None,
    )
    .ok()?;
    answer.json()?["default_branch"]
        .as_str()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
}

/// The branch a pull request goes into, and the ref its changes are read from.
fn base(
    state: &AppState,
    cwd: &str,
    branch: &str,
    upstream: Option<&str>,
    head: &Head,
) -> (String, String) {
    let same = |name: String| (name.clone(), name);
    if let Some(reference) = config(cwd, &format!("branch.{branch}.ocean-merge-base-ref"))
        && (reference.starts_with("refs/heads/") || reference.starts_with("refs/remotes/"))
        && resolves(cwd, &reference)
    {
        return (without_ref_prefix(&reference).to_string(), reference);
    }
    let configured = config(cwd, &format!("branch.{branch}.ocean-merge-base"))
        .or_else(|| config(cwd, &format!("branch.{branch}.gh-merge-base")));
    if let Some(configured) = configured {
        let local = if configured.starts_with("refs/") {
            configured.clone()
        } else {
            format!("refs/heads/{configured}")
        };
        if resolves(cwd, &local) {
            let name = without_ref_prefix(&local).to_string();
            let shadows = configured.contains('/')
                && !configured.starts_with("refs/")
                && resolves(cwd, &format!("refs/remotes/{configured}"));
            let reference = if configured.starts_with("refs/") || shadows {
                local
            } else {
                name.clone()
            };
            return (name, reference);
        }
        if configured.contains('/') && !configured.starts_with("refs/") {
            let remote = format!("refs/remotes/{configured}");
            if resolves(cwd, &remote) {
                return (without_ref_prefix(&remote).to_string(), remote);
            }
        }
        if resolves(cwd, &configured) {
            return same(without_ref_prefix(&configured).to_string());
        }
    }
    if let Some(upstream) = upstream
        && !head.cross
        && let Some(remote) = head.remote.as_deref()
        && let Some(name) = upstream
            .strip_prefix(remote)
            .and_then(|rest| rest.strip_prefix('/'))
        && !name.is_empty()
        && name != branch
    {
        return same(name.to_string());
    }
    if let Some(name) = default_branch(state, cwd) {
        return same(name);
    }
    let remote_head = |remote: &str| {
        let prefix = format!("refs/remotes/{remote}/");
        let output = Call::new(
            "GitVcsDriver.resolveDefaultBranchName",
            cwd,
            &["symbolic-ref", &format!("{prefix}HEAD")],
        )
        .answer()
        .ok()?
        .stdout_lossy();
        output.trim().strip_prefix(&prefix).map(str::to_string)
    };
    let primary = head.remote.clone().unwrap_or_else(|| "origin".to_string());
    if let Some(name) = remote_head("origin").or_else(|| remote_head(&primary)) {
        return same(name);
    }
    same("main".to_string())
}

/// The ref the pull request's changes are read from, preferring the remote's.
fn range_base(cwd: &str, base: &str) -> String {
    if base.starts_with("refs/") {
        return base.to_string();
    }
    let mut remotes: Vec<String> = Call::new("GitVcsDriver.listRemoteNames", cwd, &["remote"])
        .stdout()
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect();
    let primary = remotes
        .iter()
        .find(|name| *name == "origin")
        .or_else(|| remotes.first())
        .cloned();
    let Some(primary) = primary else {
        return base.to_string();
    };
    remotes.sort_by_key(|name| std::cmp::Reverse(name.len()));
    let named = remotes.iter().any(|remote| {
        base.strip_prefix(remote.as_str())
            .is_some_and(|rest| rest.len() > 1 && rest.starts_with('/'))
    });
    let tracking = if named {
        base.to_string()
    } else {
        format!("{primary}/{base}")
    };
    let reference = format!("refs/remotes/{tracking}^{{commit}}");
    Call::new(
        "GitVcsDriver.resolveRemoteTrackingCommit",
        cwd,
        &["rev-parse", "--verify", &reference],
    )
    .stdout()
    .map_or_else(|_| base.to_string(), |sha| sha.trim().to_string())
}

/// Refuses before anything is committed when the checkout is the base itself.
pub(crate) fn refuse_base_head(
    state: &Arc<AppState>,
    cwd: &str,
    branch: &str,
    has_upstream: bool,
) -> Result<(), Stopped> {
    let Some((remote, name, _)) = push_target(cwd, branch, has_upstream)? else {
        return Ok(());
    };
    let upstream = format!("{remote}/{name}");
    let head = head_context(state, cwd, branch, Some(&upstream), Some(&remote));
    if head.cross {
        return Ok(());
    }
    let details = ocean_git::status_details_remote(cwd, false)?;
    let (base, _) = base(state, cwd, branch, details.upstream_ref.as_deref(), &head);
    if base != name || find_open(state, cwd, &head, None)?.is_some() {
        return Ok(());
    }
    Err(Stopped::manager(
        "runStackedAction",
        cwd,
        Some("head-is-base"),
        format!(
            "{base} is the base branch. Check out a feature branch to create {}.",
            terms(state, cwd).with_article
        ),
    ))
}

/// The open pull request's address, for the button after a push.
pub(crate) fn open_url(
    state: &Arc<AppState>,
    cwd: &str,
    branch: &str,
    upstream: Option<&str>,
) -> Option<String> {
    let head = head_context(state, cwd, branch, upstream, None);
    find_open(state, cwd, &head, None)
        .ok()
        .flatten()
        .map(|found| found.url)
}

/// Hands the recorded base to `gh`, which keeps it under its own key.
pub(crate) fn share_branch_base(state: &AppState, cwd: &str, branch: &str) {
    let Some(base) = config(cwd, &format!("branch.{branch}.ocean-merge-base")) else {
        return;
    };
    if target(state, cwd).is_some() {
        let key = format!("branch.{branch}.gh-merge-base");
        let _ = Call::new(
            "GitVcsDriver.writeConfigValue",
            cwd,
            &["config", &key, &base],
        )
        .run();
    }
}

/// What the writing style settings ask of commits and pull requests.
pub(crate) struct Policy {
    pub commit: Option<String>,
    pub request: Option<String>,
    pub conventional: bool,
    pub own: bool,
}

const CONVENTIONAL_COMMIT: &str = "Use Conventional Commits when generating commit subjects. Prefer the narrowest accurate type and include a scope only when it is obvious from the diff. Start the description after the colon with a lowercase word, never a proper noun or acronym, because commitlint rejects a capitalized description.";
const CONVENTIONAL_REQUEST: &str = "Keep the change request title concise. When the listed commits use Conventional Commits, write the title as a Conventional Commit subject too, for example 'feat(web): add a recorder', with the narrowest accurate type, a scope only when obvious, and a lowercase description. Otherwise do not force Conventional Commit syntax into the title.";
const REPOSITORY_COMMIT: &str =
    "Follow the repository's established commit message style when examples are available.";
const REPOSITORY_REQUEST: &str = "Follow the repository's established change request title and body style when examples are available.";

/// An instruction file of this repository, if it is small and really inside it.
fn instructions(cwd: &str, name: &str) -> Option<String> {
    let root = fs::canonicalize(cwd).ok()?;
    let file = fs::canonicalize(root.join(name)).ok()?;
    let inside = file.starts_with(&root) && file != root;
    let info = fs::metadata(&file).ok()?;
    if !inside || !info.is_file() || info.len() > 20_000 {
        return None;
    }
    let text = fs::read_to_string(file).ok()?;
    Some(text.trim().to_string()).filter(|text| !text.is_empty())
}

pub(crate) fn style_policy(cwd: &str, writer: &Writer) -> Policy {
    let mut policy = Policy {
        commit: None,
        request: None,
        conventional: false,
        own: false,
    };
    match writer.style["mode"].as_str() {
        Some("conventional_commits") => {
            policy.commit = Some(CONVENTIONAL_COMMIT.to_string());
            policy.request = Some(CONVENTIONAL_REQUEST.to_string());
            policy.conventional = true;
        }
        Some("custom") => {
            let custom = writer.style["customInstructions"]
                .as_str()
                .filter(|text| !text.is_empty())
                .map(str::to_string);
            policy.commit.clone_from(&custom);
            policy.request = custom;
            policy.own = true;
        }
        _ => {
            let subjects: Vec<String> = Call::new(
                "GitManager.readRecentCommitSubjects",
                cwd,
                &[
                    "log",
                    "-n",
                    "20",
                    "--no-merges",
                    "--no-show-signature",
                    "--encoding=UTF-8",
                    "--pretty=format:%s",
                ],
            )
            .stdout()
            .unwrap_or_default()
            .split('\n')
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect();
            let agents = instructions(cwd, "AGENTS.md");
            let instance = writer.selection["instanceId"].as_str().unwrap_or_default();
            let claude = (instance.starts_with("claude"))
                .then(|| instructions(cwd, "CLAUDE.md"))
                .flatten()
                // Often a link to or copy of AGENTS.md.
                .filter(|text| Some(text) != agents.as_ref());
            let mut examples = Vec::new();
            if !subjects.is_empty() {
                examples.push(format!(
                    "Recent commit subjects from this repository:\n{}",
                    subjects.join("\n")
                ));
            }
            if let Some(text) = &agents {
                examples.push(format!("Local AGENTS.md:\n{text}"));
            }
            if let Some(text) = &claude {
                examples.push(format!("Local CLAUDE.md:\n{text}"));
            }
            let with = |base: &str| {
                if examples.is_empty() {
                    base.to_string()
                } else {
                    format!("{base}\n\n{}", examples.join("\n\n"))
                }
            };
            policy.commit = Some(with(REPOSITORY_COMMIT));
            policy.request = Some(with(REPOSITORY_REQUEST));
        }
    }
    policy
}

const TEMPLATE_PATHS: [&str; 12] = [
    ".github/pull_request_template.md",
    ".github/PULL_REQUEST_TEMPLATE.md",
    ".github/pull_request_template.txt",
    ".github/PULL_REQUEST_TEMPLATE.txt",
    "pull_request_template.md",
    "PULL_REQUEST_TEMPLATE.md",
    "pull_request_template.txt",
    "PULL_REQUEST_TEMPLATE.txt",
    "docs/pull_request_template.md",
    "docs/PULL_REQUEST_TEMPLATE.md",
    "docs/pull_request_template.txt",
    "docs/PULL_REQUEST_TEMPLATE.txt",
];
const TEMPLATE_DIRECTORIES: [&str; 3] = [
    ".github/pull_request_template",
    "pull_request_template",
    "docs/pull_request_template",
];

/// The repository's committed pull request template at `treeish`.
fn template(cwd: &str, treeish: &str) -> Option<String> {
    // grep finds the names whatever their case, which ls-tree cannot.
    let mut specs: Vec<String> = TEMPLATE_PATHS
        .iter()
        .map(|path| format!(":(top,icase,literal){path}"))
        .collect();
    for directory in TEMPLATE_DIRECTORIES {
        specs.push(format!(":(top,icase,glob){directory}/*.md"));
        specs.push(format!(":(top,icase,glob){directory}/*.txt"));
    }
    let mut args = vec![
        "grep",
        "-G",
        "--no-color",
        "-l",
        "-z",
        "--full-name",
        "--no-recurse-submodules",
        "-e",
        "^",
        treeish,
        "--",
    ];
    args.extend(specs.iter().map(String::as_str));
    let prefix = format!("{treeish}:");
    let named: Vec<String> = Call::new("gitHubChangeRequestTemplate.findTemplatePaths", cwd, &args)
        .limit(100_000)
        .stdout()
        .unwrap_or_default()
        .split('\0')
        .filter_map(|path| path.strip_prefix(&prefix).map(str::to_string))
        .collect();
    let mut args = vec!["ls-tree", "-r", "-z", "--full-tree", treeish, "--"];
    args.extend(TEMPLATE_PATHS);
    args.extend(
        named
            .iter()
            .map(String::as_str)
            .filter(|path| !TEMPLATE_PATHS.contains(path)),
    );
    let listed = Call::new("gitHubChangeRequestTemplate.listTemplates", cwd, &args)
        .limit(100_000)
        .stdout()
        .ok()?;
    // (object id, path) of each committed regular file.
    let entries: Vec<(&str, &str)> = listed
        .split('\0')
        .filter_map(|record| {
            let (meta, path) = record.split_once('\t')?;
            let mut meta = meta.split(' ');
            let mode = meta.next()?;
            let kind = meta.next()?;
            let id = meta.next()?;
            (kind == "blob" && matches!(mode, "100644" | "100755")).then_some((id, path))
        })
        .collect();
    let read = |id: &str| -> Option<String> {
        let args = ["cat-file", "blob", id];
        let mut call =
            Call::new("gitHubChangeRequestTemplate.readTemplateBlob", cwd, &args).limit(8_000);
        call.cut = true;
        let output = call.run().ok()?;
        let text = output.stdout_lossy();
        let text = text.trim();
        if text.is_empty() {
            return None;
        }
        Some(if output.truncated && !text.ends_with("[truncated]") {
            format!("{text}\n\n[truncated]")
        } else {
            text.to_string()
        })
    };
    for location in [".github/", "", "docs/"] {
        let paths: Vec<&str> = TEMPLATE_PATHS
            .into_iter()
            .filter(|path| path.rfind('/').map_or("", |at| &path[..=at]) == location)
            .collect();
        let exact = paths
            .iter()
            .flat_map(|path| entries.iter().filter(move |entry| entry.1 == *path));
        let cased = entries.iter().filter(|entry| {
            !paths.contains(&entry.1) && paths.iter().any(|path| path.eq_ignore_ascii_case(entry.1))
        });
        if let Some(found) = exact.chain(cased).find_map(|entry| read(entry.0)) {
            return Some(found);
        }
    }
    for directory in TEMPLATE_DIRECTORIES {
        let prefix = format!("{directory}/");
        let mut found = entries
            .iter()
            .filter(|(_, path)| {
                let lower = path.to_lowercase();
                lower.strip_prefix(&prefix).is_some_and(|rest| {
                    !rest.contains('/') && (rest.ends_with(".md") || rest.ends_with(".txt"))
                })
            })
            .filter_map(|(id, _)| read(id));
        if let Some(first) = found.next() {
            // With several there is no telling which one is meant.
            return found.next().is_none().then_some(first);
        }
    }
    None
}

/// Commits, stat and patch of what the pull request would hold.
fn range_context(cwd: &str, base: &str) -> Result<(String, String, String), Stopped> {
    let commits = format!("{base}..HEAD");
    let changes = format!("{base}...HEAD");
    let read = |operation: &str, args: &[&str], limit: usize| -> Result<String, Stopped> {
        let mut call = Call::new(operation, cwd, args).limit(limit);
        call.cut = true;
        Ok(call.stdout()?)
    };
    let log = read(
        "GitVcsDriver.readRangeContext.log",
        &[
            "log",
            "--oneline",
            "--no-color",
            "--no-decorate",
            "--no-show-signature",
            "--encoding=UTF-8",
            "--end-of-options",
            &commits,
        ],
        19_000,
    )?;
    let stat = read(
        "GitVcsDriver.readRangeContext.diffStat",
        &[
            "-c",
            "diff.relative=false",
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--ignore-submodules=none",
            "--stat",
            "--no-color",
            "--end-of-options",
            &changes,
        ],
        19_000,
    )?;
    let patch = read(
        "GitVcsDriver.readRangeContext.diffPatch",
        &[
            "-c",
            "diff.relative=false",
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--ignore-submodules=none",
            "--no-color",
            "--submodule=short",
            "--patch",
            "--minimal",
            "--end-of-options",
            &changes,
        ],
        59_000,
    )?;
    Ok((log, stat, collapse_binary_patches(&patch)))
}

type Ask<'a> = dyn Fn(&str, &str, &str, &str) -> Result<Value, Stopped> + 'a;

/// Where a new pull request's words come from.
pub(crate) enum Content<'a> {
    /// A model writes them from the branch's changes.
    Written {
        writer: &'a Writer,
        ask: &'a Ask<'a>,
    },
    /// The caller wrote them, and may name the base and ask for a draft.
    Given {
        title: &'a str,
        body: &'a str,
        base: Option<&'a str>,
        draft: bool,
    },
}

pub(crate) struct Open<'a> {
    pub state: &'a Arc<AppState>,
    pub cwd: &'a str,
    pub fallback_branch: Option<&'a str>,
    pub expected_branch: Option<&'a str>,
    /// The push this action just made.
    pub pushed: Option<&'a Pushed>,
    pub content: Content<'a>,
    pub phase: &'a dyn Fn(&str),
}

fn failed(cwd: &str, reason: &str, detail: impl Into<String>) -> Stopped {
    Stopped::manager("runPrStep", cwd, Some(reason), detail)
}

/// Where the published branch is, checked against the remote itself.
fn published_head(
    cwd: &str,
    branch: &str,
    target: Option<(String, String)>,
) -> Result<(String, String), Stopped> {
    if let Some((remote, name)) = target {
        let reference = format!("refs/heads/{name}");
        let commit = Call::new(
            "GitVcsDriver.resolveCommit",
            cwd,
            &[
                "rev-parse",
                "--verify",
                &format!("refs/heads/{branch}^{{commit}}"),
            ],
        )
        .stdout()?
        .trim()
        .to_string();
        let args = [
            "ls-remote",
            "--refs",
            "--exit-code",
            "--",
            remote.as_str(),
            reference.as_str(),
        ];
        let mut call = Call::new("GitManager.verifyPublishedPrHead", cwd, &args);
        call.timeout = Some(std::time::Duration::from_secs(20));
        let output = call.answer()?;
        if output.truncated || !matches!(output.code, 0 | 2) {
            return Err(Stopped::manager(
                "runPrStep",
                cwd,
                None,
                "Could not verify the remote branch for the pull request.",
            ));
        }
        let listed = output.stdout_lossy();
        // Git can also return refs with the same suffix.
        let published = listed
            .split('\n')
            .filter_map(|line| line.split_once('\t'))
            .find(|(_, found)| *found == reference)
            .map(|(id, _)| id);
        if published == Some(commit.as_str()) {
            let upstream = format!("{remote}/{name}");
            return Ok((remote, upstream));
        }
        if published.is_some() {
            return Err(failed(
                cwd,
                "unpushed-commits",
                "The remote branch points to a different commit. Push before opening the pull request.",
            ));
        }
    }
    Err(failed(
        cwd,
        "not-pushed",
        "Current branch has not been pushed. Push before creating a PR.",
    ))
}

fn result(status: &str, found: &Found) -> Value {
    json!({
        "status": status,
        "url": found.url,
        "number": found.number,
        "baseBranch": found.base,
        "headBranch": found.head,
        "title": found.title,
    })
}

/// Opens the pull request, or reports the one already open.
pub(crate) fn open(input: &Open<'_>) -> Result<Value, Stopped> {
    let (state, cwd) = (input.state, input.cwd);
    let details = ocean_git::status_details_remote(cwd, false)?;
    let terms = terms(state, cwd);
    if let Some(expected) = input.expected_branch
        && details.branch.as_deref() != Some(expected)
    {
        return Err(Stopped::manager(
            "createPullRequest",
            cwd,
            Some("head-moved"),
            format!(
                "{expected} is no longer checked out at {cwd}. No pull request was opened. Try again."
            ),
        ));
    }
    let Some(branch) = details.branch.as_deref().or(input.fallback_branch) else {
        return Err(failed(
            cwd,
            "detached-head",
            "Cannot create a pull request from detached HEAD.",
        ));
    };
    let pushed = input
        .pushed
        .and_then(|pushed| Some((pushed.push_remote.clone()?, pushed.upstream_branch.clone()?)));
    // A restricted fetch refspec can leave a published branch without an upstream.
    let head_ref = if details.upstream_ref.is_some() {
        pushed.clone()
    } else {
        let target = match &pushed {
            Some((remote, upstream)) => upstream
                .strip_prefix(remote.as_str())
                .and_then(|rest| rest.strip_prefix('/'))
                .map(|name| (remote.clone(), name.to_string())),
            None => push_target(cwd, branch, false)?.map(|(remote, name, _)| (remote, name)),
        };
        Some(published_head(cwd, branch, target)?)
    };
    let head = match &head_ref {
        Some((remote, upstream)) => head_context(state, cwd, branch, Some(upstream), Some(remote)),
        None => head_context(state, cwd, branch, details.upstream_ref.as_deref(), None),
    };
    let (requested, draft) = match &input.content {
        Content::Given { base, draft, .. } => (*base, *draft),
        Content::Written { .. } => (None, false),
    };
    // A head can have open ones into several bases; only one into the asked
    // for base is this one.
    if let Some(existing) = find_open(state, cwd, &head, requested)? {
        return Ok(result("opened_existing", &existing));
    }
    // A PR opened from the remote branch would leave out commits not pushed yet.
    if details.upstream_ref.is_some() && pushed.is_none() && details.ahead_count > 0 {
        let plural = if details.ahead_count == 1 { "" } else { "s" };
        return Err(failed(
            cwd,
            "unpushed-commits",
            format!(
                "The branch has {} unpushed commit{plural}. Push before opening the PR.",
                details.ahead_count
            ),
        ));
    }
    let (base, base_ref) = match requested {
        Some(base) => (base.to_string(), base.to_string()),
        None => base(state, cwd, branch, details.upstream_ref.as_deref(), &head),
    };

    let (title, body) = match &input.content {
        Content::Given { title, body, .. } => (title.to_string(), body.to_string()),
        Content::Written { writer, ask } => {
            (input.phase)(&format!("Generating {} content...", terms.short));
            let range = range_base(cwd, &base_ref);
            let (commits, stat, patch) = range_context(cwd, &range)?;
            let policy = style_policy(cwd, writer);
            let template = (writer.style["followChangeRequestTemplates"] != false
                && target(state, cwd).is_some())
            .then(|| template(cwd, &range))
            .flatten();
            let commits = limit(&commits, 20_000);
            let stat = limit(&stat, 20_000);
            let patch = limit(&patch, 60_000);
            let prompt = scm_prompt::pr_prompt(&PrPrompt {
                base_branch: &base,
                head_branch: &head.branch,
                commit_summary: &commits,
                diff_summary: &stat,
                diff_patch: &patch,
                template: template.as_deref(),
                thread_context: None,
                produced_by: &[],
                instructions: policy.request.as_deref(),
                own_instructions: policy.own,
            });
            let reply = ask(
                "generatePrContent",
                "pr_content",
                &prompt,
                scm_prompt::PR_SCHEMA,
            )?;
            let (Some(title), Some(body)) = (reply["title"].as_str(), reply["body"].as_str())
            else {
                return Err(Stopped::text(
                    "generatePrContent",
                    "The model returned invalid structured output.",
                ));
            };
            (scm_prompt::pr_title(title), body.trim().to_string())
        }
    };

    (input.phase)(&format!("Creating {}...", terms.singular));
    let selector = head.selector();
    let Some(target) = target(state, cwd) else {
        return Err(provider_failure(
            "unknown",
            "createChangeRequest",
            cwd,
            &selector,
            "No unknown source control provider is registered.",
        ));
    };
    let request = json!({
        "base": base,
        "head": selector,
        "title": title,
        "body": body,
        "maintainer_can_modify": true,
    });
    let mut request = request;
    if draft {
        request["draft"] = json!(true);
    }
    let answer = create(state, &target, &request)
        .map_err(|(reason, detail)| refused(cwd, &selector, reason, detail))?;
    // The pull request is open now, so a reply that cannot be read only loses its details.
    let created = match answer.json().as_ref().and_then(answered) {
        Some(found) => Some(found),
        None => find_open(state, cwd, &head, Some(&base)).ok().flatten(),
    };
    Ok(match created {
        Some(found) => {
            let mut opened = result("created", &found);
            // Node says so only of a draft.
            if found.draft {
                opened["isDraft"] = json!(true);
            }
            opened
        }
        None => json!({
            "status": "created",
            "baseBranch": base,
            "headBranch": head.branch,
            "title": title,
        }),
    })
}

fn limit(value: &str, max: usize) -> String {
    let mut used = 0;
    for (at, character) in value.char_indices() {
        used += character.len_utf16();
        if used > max {
            return format!("{}\n\n[truncated]", &value[..at]);
        }
    }
    value.to_string()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::range_context;
    use std::path::Path;
    use std::process::Command;

    fn git(cwd: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(cwd)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn range_context_includes_submodule_updates_despite_user_diff_config() {
        let root = std::env::temp_dir().join(format!(
            "ocean-pr-range-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let sub = root.join("sub");
        let main = root.join("main");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(&main).unwrap();

        git(&sub, &["init", "--quiet", "--initial-branch=main"]);
        std::fs::write(sub.join("a.txt"), "v1\n").unwrap();
        git(&sub, &["add", "a.txt"]);
        git(&sub, &["commit", "--quiet", "-m", "v1"]);

        git(&main, &["init", "--quiet", "--initial-branch=main"]);
        git(
            &main,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "--quiet",
                sub.to_str().unwrap(),
                "lib",
            ],
        );
        git(&main, &["commit", "--quiet", "-m", "add lib"]);

        std::fs::write(sub.join("a.txt"), "v2\n").unwrap();
        git(&sub, &["add", "a.txt"]);
        git(&sub, &["commit", "--quiet", "-m", "v2"]);
        let updated = git(&sub, &["rev-parse", "HEAD"]);

        let lib = main.join("lib");
        git(&lib, &["fetch", "--quiet", "origin"]);
        git(&lib, &["checkout", "--quiet", &updated]);
        git(&main, &["add", "lib"]);
        git(&main, &["commit", "--quiet", "-m", "update lib"]);

        git(&main, &["config", "diff.ignoreSubmodules", "all"]);
        git(&main, &["config", "diff.submodule", "log"]);

        let (_log, stat, patch) = range_context(main.to_str().unwrap(), "HEAD~1")
            .unwrap_or_else(|e| panic!("range_context failed: {}", e.message));
        let _ = std::fs::remove_dir_all(&root);
        assert!(stat.contains("lib"), "expected lib in stat:\n{stat}");
        assert!(
            patch.contains(&format!("+Subproject commit {updated}")),
            "expected short submodule patch in:\n{patch}"
        );
    }
}
