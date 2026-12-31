//! `git.resolvePullRequest` and `git.preparePullRequestThread`: finding a pull
//! request and checking it out, in this folder or in a worktree of its own.

use std::{fs, path::Path, sync::Arc};

use ocean_git::{
    refs::{self, ListRefsInput, RefKind},
    status::{
        checkout::{self, resolve_commit},
        commit::Call,
    },
};
use serde_json::{Value, json};

use crate::{
    auth, github_client,
    pr_github::{self},
    repo_identity,
    stacked_action::Stopped,
    state::AppState,
};

/// A pull request as GitHub describes it.
struct Pr {
    number: u64,
    title: String,
    url: String,
    base: String,
    head: String,
    state: &'static str,
    head_sha: Option<String>,
    cross: Option<bool>,
    head_repository: Option<String>,
    head_owner: Option<String>,
}

impl Pr {
    fn read(node: &Value) -> Option<Self> {
        let text = |value: &Value| value.as_str().map(str::to_string);
        let state = match node["state"].as_str()? {
            "MERGED" => "merged",
            "CLOSED" if node["mergedAt"].is_string() => "merged",
            "CLOSED" => "closed",
            _ => "open",
        };
        Some(Self {
            number: node["number"].as_u64()?,
            title: node["title"].as_str()?.trim().to_string(),
            url: text(&node["url"])?,
            base: text(&node["baseRefName"])?,
            head: text(&node["headRefName"])?,
            state,
            head_sha: text(&node["headRefOid"]),
            cross: node["isCrossRepository"].as_bool(),
            head_repository: text(&node["headRepository"]["nameWithOwner"])
                .filter(|name| !name.trim().is_empty()),
            head_owner: text(&node["headRepositoryOwner"]["login"])
                .filter(|name| !name.trim().is_empty()),
        })
    }

    /// The same from the REST listing.
    fn read_rest(row: &Value) -> Option<Self> {
        let repository = row["head"]["repo"]["full_name"].as_str();
        let base = row["base"]["repo"]["full_name"].as_str();
        let state = match row["state"].as_str()? {
            _ if row["merged_at"].is_string() => "MERGED",
            "closed" => "CLOSED",
            _ => "OPEN",
        };
        Self::read(&json!({
            "number": row["number"],
            "title": row["title"],
            "url": row["html_url"],
            "baseRefName": row["base"]["ref"],
            "headRefName": row["head"]["ref"],
            "headRefOid": row["head"]["sha"],
            "state": state,
            "isCrossRepository": repository
                .zip(base)
                .map(|(head, base)| !head.eq_ignore_ascii_case(base)),
            "headRepository": {"nameWithOwner": repository},
            "headRepositoryOwner": {"login": row["head"]["repo"]["owner"]["login"]},
        }))
    }

    fn resolved(&self) -> Value {
        json!({
            "number": self.number,
            "title": self.title,
            "url": self.url,
            "baseBranch": self.base,
            "headBranch": self.head,
            "state": self.state,
        })
    }

    fn settled_head(&self) -> Option<&str> {
        self.head_sha
            .as_deref()
            .filter(|sha| self.state != "open" && is_commit_sha(sha))
    }
}

fn is_commit_sha(value: &str) -> bool {
    (7..=64).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The GitHub repository a request is about.
struct Locator {
    host: String,
    /// `owner/name`.
    repository: String,
}

fn checkout_repository(state: &AppState, cwd: &str) -> Option<Locator> {
    let identity = repo_identity::resolve(state, cwd).filter(|identity| identity.github)?;
    Some(Locator {
        host: identity.host().to_string(),
        repository: identity.display_name.clone()?,
    })
}

enum Reference<'a> {
    Number(u64),
    Url(Locator, u64),
    Branch(&'a str),
}

fn parse(reference: &str) -> Reference<'_> {
    let trimmed = reference.trim();
    let digits = trimmed.strip_prefix('#').unwrap_or(trimmed);
    let number = |text: &str| {
        (!text.starts_with('0') && text.bytes().all(|b| b.is_ascii_digit()))
            .then(|| text.parse::<u64>().ok())
            .flatten()
    };
    if let Some(found) = number(digits) {
        return Reference::Number(found);
    }
    let url = url::Url::parse(trimmed)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https"));
    if let Some(url) = url {
        let parts: Vec<&str> = url.path().split('/').collect();
        if let [_, owner, name, "pull", pull, ..] = parts[..]
            && !owner.is_empty()
            && !name.is_empty()
            && let Some(found) = number(pull)
            && let Some(host) = url.host_str()
        {
            let host = match url.port() {
                Some(port) => format!("{host}:{port}"),
                None => host.to_string(),
            };
            let repository = format!("{owner}/{name}");
            return Reference::Url(Locator { host, repository }, found);
        }
    }
    Reference::Branch(trimmed)
}

fn provider_failure(
    cwd: &str,
    operation: &str,
    reference: Option<&str>,
    reason: Option<&str>,
    detail: &str,
) -> Stopped {
    let mut error = json!({
        "_tag": "SourceControlProviderError",
        "provider": "github",
        "operation": operation,
        "cwd": cwd,
        "detail": detail,
    });
    if let Some(reference) = reference {
        error["reference"] = json!(reference);
    }
    if let Some(reason) = reason {
        error["reason"] = json!(reason);
    }
    Stopped {
        message: format!("Source control provider github failed in {operation}: {detail}"),
        error,
    }
}

const NOT_FOUND: &str = "Pull request not found. Check the PR number or URL and try again.";

struct Request<'a> {
    state: &'a Arc<AppState>,
    cwd: &'a str,
}

impl Request<'_> {
    fn unsupported(&self, operation: &str, reference: &str) -> Stopped {
        provider_failure(
            self.cwd,
            operation,
            Some(reference),
            None,
            "No unknown source control provider is registered.",
        )
    }

    fn read(&self, operation: &str, reference: &str) -> Result<Pr, Stopped> {
        let missing = |detail: &str| {
            provider_failure(
                self.cwd,
                operation,
                Some(reference),
                Some("not-found"),
                detail,
            )
        };
        let unreadable = || {
            provider_failure(
                self.cwd,
                operation,
                Some(reference),
                None,
                "GitHub returned an invalid pull request.",
            )
        };
        let (locator, number) = match parse(reference) {
            Reference::Number(number) => (
                checkout_repository(self.state, self.cwd)
                    .ok_or_else(|| self.unsupported(operation, reference))?,
                number,
            ),
            Reference::Url(locator, number) => (locator, number),
            Reference::Branch(branch) => {
                let locator = checkout_repository(self.state, self.cwd)
                    .ok_or_else(|| self.unsupported(operation, reference))?;
                let owned = branch
                    .split_once(':')
                    .filter(|(owner, name)| !owner.is_empty() && !name.is_empty());
                // `gh pr view <branch>` prefers an open one, then the newest of any state.
                let found = |all: bool| -> Result<Option<Pr>, Stopped> {
                    // GraphQL cannot filter heads by owner.
                    if owned.is_some() {
                        let query: String = url::form_urlencoded::Serializer::new(String::new())
                            .append_pair("head", branch)
                            .append_pair("state", if all { "all" } else { "open" })
                            .append_pair("sort", "created")
                            .append_pair("direction", "desc")
                            .append_pair("per_page", "100")
                            .finish();
                        let path = format!("repos/{}/pulls?{query}", locator.repository);
                        let answer = github_client::rest(
                            self.state,
                            &locator.host,
                            Some(&locator.repository),
                            "GET",
                            &path,
                            None,
                        )
                        .map_err(|_| unreadable())?;
                        let rows = answer.json().ok_or_else(unreadable)?;
                        return Ok(rows
                            .as_array()
                            .and_then(|rows| rows.iter().find_map(Pr::read_rest)));
                    }
                    let states: &[&str] = if all {
                        &["OPEN", "CLOSED", "MERGED"]
                    } else {
                        &["OPEN"]
                    };
                    let nodes = pr_github::head_pull_requests(
                        self.state,
                        &locator.host,
                        &locator.repository,
                        branch,
                        states,
                        1,
                    )
                    .map_err(|_| unreadable())?;
                    Ok(nodes.first().and_then(Pr::read))
                };
                let pr = match found(false)? {
                    Some(pr) => Some(pr),
                    None => found(true)?,
                };
                return pr.ok_or_else(|| {
                    provider_failure(self.cwd, operation, Some(reference), None, NOT_FOUND)
                });
            }
        };
        let node = pr_github::pull_request_by_number(
            self.state,
            &locator.host,
            &locator.repository,
            number,
        )
        .map_err(|detail| provider_failure(self.cwd, operation, Some(reference), None, &detail))?;
        if node.is_null() {
            return Err(missing(NOT_FOUND));
        }
        Pr::read(&node).ok_or_else(unreadable)
    }

    /// The repository's clone addresses and default branch.
    fn repository(&self, host: &str, repository: &str) -> Option<Value> {
        let path = format!("repos/{repository}");
        github_client::rest(self.state, host, Some(repository), "GET", &path, None)
            .ok()?
            .json()
    }

    fn git(&self, operation: &str, args: &[&str]) -> Result<String, Stopped> {
        Ok(Call::new(operation, self.cwd, args).stdout()?)
    }

    /// `origin`, else the first remote.
    fn primary_remote(&self) -> Result<String, Stopped> {
        let origin = ["remote", "get-url", "--", "origin"];
        if Call::new("GitVcsDriver.remoteExists", self.cwd, &origin)
            .answer()?
            .code
            == 0
        {
            return Ok("origin".to_string());
        }
        self.git("GitVcsDriver.listRemoteNames", &["remote"])?
            .lines()
            .map(str::trim)
            .find(|name| !name.is_empty())
            .map(str::to_string)
            .ok_or_else(|| Stopped::from(refs::GitFailure::no_remote(self.cwd)))
    }

    /// The first fetch address of a remote.
    fn remote_url(&self, remote: &str) -> Option<String> {
        let key = format!("remote.{remote}.url");
        let args = ["config", "-z", "--get-all", key.as_str()];
        let listed = Call::new("GitManager.readRemoteUrl", self.cwd, &args)
            .answer()
            .ok()?
            .stdout_lossy();
        listed
            .split('\0')
            .next()
            .filter(|url| !url.is_empty())
            .map(str::to_string)
    }

    fn origin_is_ssh(&self) -> bool {
        self.remote_url("origin").is_some_and(|url| {
            url.starts_with("ssh://")
                || (!url.contains("://")
                    && url.split_once(':').is_some_and(|(host, _)| host.len() > 1))
        })
    }

    /// The remote of the fork a pull request comes from, added if need be.
    fn head_remote(&self, pr: &Pr, repository: &str) -> Result<String, Stopped> {
        let host = url::Url::parse(&pr.url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_string))
            .unwrap_or_else(|| "github.com".to_string());
        let urls = self.repository(&host, repository).ok_or_else(|| {
            provider_failure(
                self.cwd,
                "getRepositoryCloneUrls",
                None,
                None,
                "GitHub could not read the repository.",
            )
        })?;
        let url = if self.origin_is_ssh() {
            &urls["ssh_url"]
        } else {
            &urls["html_url"]
        };
        let preferred = pr
            .head_owner
            .as_deref()
            .or_else(|| repository.split('/').next())
            .unwrap_or("fork");
        Ok(checkout::ensure_remote(
            self.cwd,
            preferred,
            url.as_str().unwrap_or_default(),
        )?)
    }

    /// Best effort: the branch tracks the pull request's head.
    fn track_head(&self, pr: &Pr, cwd: &str, local: &str) {
        let inner = Request {
            state: self.state,
            cwd,
        };
        let _ = (|| -> Result<(), Stopped> {
            let remote = match &pr.head_repository {
                Some(repository) => inner.head_remote(pr, repository)?,
                None if pr.cross != Some(true) => inner.primary_remote()?,
                None => return Ok(()),
            };
            checkout::fetch_remote_tracking_branch(cwd, &remote, &pr.head)?;
            checkout::set_branch_upstream(cwd, local, &remote, &pr.head)?;
            Ok(())
        })();
    }

    /// The remote and ref holding the pull request's own head.
    fn head_ref(&self, pr: &Pr) -> Result<(String, String), Stopped> {
        Ok((
            self.primary_remote()?,
            format!("refs/pull/{}/head", pr.number),
        ))
    }

    fn fetch_head_commit(&self, pr: &Pr) -> Result<String, Stopped> {
        let (remote, reference) = self.head_ref(pr)?;
        let token = auth::random_uuid_v4().unwrap_or_default();
        Ok(checkout::fetch_ref_commit(
            self.cwd, &remote, &reference, &token,
        )?)
    }

    fn materialize_head(&self, pr: &Pr, local: &str) -> Result<(), Stopped> {
        let primary = (|| -> Result<(), Stopped> {
            match &pr.head_repository {
                Some(repository) => {
                    let remote = self.head_remote(pr, repository)?;
                    checkout::fetch_remote_branch(self.cwd, &remote, &pr.head, local)?;
                    checkout::set_branch_upstream(self.cwd, local, &remote, &pr.head)?;
                }
                None => {
                    let (remote, reference) = self.head_ref(pr)?;
                    checkout::fetch_ref_into_branch(self.cwd, &remote, &reference, local)?;
                }
            }
            Ok(())
        })();
        if primary.is_ok() {
            return Ok(());
        }
        let (remote, reference) = self.head_ref(pr)?;
        checkout::fetch_ref_into_branch(self.cwd, &remote, &reference, local).map_err(|_| {
            let repository = pr.head_repository.as_deref();
            Stopped {
                message: format!(
                    "Failed to materialize pull request #{} branch {} as {local}.",
                    pr.number, pr.head
                ),
                error: json!({
                    "_tag": "GitPullRequestMaterializationError",
                    "cwd": self.cwd,
                    "pullRequestNumber": pr.number,
                    "headRepository": repository,
                    "headBranch": pr.head,
                    "localBranch": local,
                }),
            }
        })
    }

    /// A branch for a closed or merged pull request at the commit it ended on.
    fn materialize_settled(&self, pr: &Pr, sha: &str, local: &str) -> Result<String, Stopped> {
        let recorded = || resolve_commit(self.cwd, sha).ok();
        let mut head = recorded();
        if head.is_none() {
            let _ = self.fetch_head_commit(pr);
            head = recorded();
        }
        if head.is_none() {
            let remote = match &pr.head_repository {
                Some(repository) => self.head_remote(pr, repository).ok(),
                None if pr.cross != Some(true) => self.primary_remote().ok(),
                None => None,
            };
            if let Some(remote) = remote {
                let _ = checkout::fetch_remote_tracking_branch(self.cwd, &remote, &pr.head);
            }
            head = recorded();
        }
        let Some(head) = head else {
            return Err(Stopped::manager(
                "preparePullRequestThread",
                self.cwd,
                None,
                format!(
                    "Pull request #{} is no longer open, and the commit it ended on is gone from its host, so it can't be checked out.",
                    pr.number
                ),
            ));
        };
        checkout::create_branch_at(self.cwd, local, &head)?;
        Ok(head)
    }

    /// Node's GitHub `checkoutPullRequest`: switches this folder to the head.
    fn check_out_here(&self, pr: &Pr, reference: &str) -> Result<(), Stopped> {
        let base = match parse(reference) {
            Reference::Url(locator, _) => locator,
            _ => checkout_repository(self.state, self.cwd)
                .ok_or_else(|| self.unsupported("checkoutChangeRequest", reference))?,
        };
        let named = pr.head_repository.as_deref();
        let cross = pr.cross.unwrap_or_else(|| {
            named.is_some_and(|name| !name.eq_ignore_ascii_case(&base.repository))
        });
        let owner = pr.head_owner.clone().or_else(|| {
            named
                .and_then(|name| name.split('/').next())
                .map(str::to_string)
        });
        let remotes = checkout::remote_fetch_urls(self.cwd)?;
        let remote_for = |repository: &str| {
            let wanted = format!("{}/{}", base.host, repository).to_lowercase();
            remotes
                .iter()
                .find(|(_, url)| remote_key(url) == wanted)
                .map(|(name, _)| name.clone())
        };
        let base_remote = || match remote_for(&base.repository) {
            Some(name) => Ok(name),
            None => self.primary_remote(),
        };
        let gone = |detail: &str| {
            provider_failure(
                self.cwd,
                "checkoutChangeRequest",
                Some(reference),
                None,
                detail,
            )
        };
        // Never reset the default branch; a fork's is prefixed with its owner.
        let default = if cross {
            self.repository(&base.host, &base.repository)
                .ok_or_else(|| gone("GitHub could not read the repository."))?["default_branch"]
                .as_str()
                .map(str::to_string)
        } else {
            None
        };
        let local = match &owner {
            Some(owner) if cross && default.as_deref() == Some(pr.head.as_str()) => {
                format!("{owner}/{}", pr.head)
            }
            _ => pr.head.clone(),
        };
        let head_remote = || -> Result<String, Stopped> {
            if !cross {
                return base_remote();
            }
            let repository = named.ok_or_else(|| gone("The fork is gone."))?;
            if let Some(name) = remote_for(repository) {
                return Ok(name);
            }
            self.head_remote(pr, repository)
        };
        let exists = ocean_git::launch::local_branch_names(self.cwd)?.contains(&local);
        let fetched = head_remote().and_then(|remote| {
            checkout::fetch_remote_tracking_branch(self.cwd, &remote, &pr.head)?;
            Ok(remote)
        });
        let (target, upstream) = match fetched {
            Ok(remote) => (format!("refs/remotes/{remote}/{}", pr.head), Some(remote)),
            Err(_) => {
                let remote = base_remote()?;
                let reference = format!("refs/pull/{}/head", pr.number);
                self.git(
                    "GitHubSourceControlProvider.fetchPullRef",
                    &["fetch", "--quiet", "--no-tags", "--", &remote, &reference],
                )?;
                (resolve_commit(self.cwd, "FETCH_HEAD")?, None)
            }
        };
        if !exists {
            checkout::create_branch_at(self.cwd, &local, &target)?;
        }
        refs::switch_ref(self.cwd, &local)?;
        if exists {
            self.git(
                "GitHubSourceControlProvider.sync",
                &["merge", "--ff-only", "--quiet", &target],
            )?;
        }
        // Tracking is set after the sync, so a failed checkout keeps the old upstream.
        if let Some(remote) = upstream {
            checkout::set_branch_upstream(self.cwd, &local, &remote, &pr.head)?;
        }
        Ok(())
    }

    fn local_head_branch(&self, name: &str) -> Result<Option<Option<String>>, Stopped> {
        let mut cursor = None;
        loop {
            let list = refs::list_refs(
                self.cwd,
                &ListRefsInput {
                    query: Some(name.to_string()),
                    cursor,
                    ref_kind: Some(RefKind::Local),
                    ..ListRefsInput::default()
                },
            )?;
            if let Some(found) = list.refs.into_iter().find(|found| found.name == name) {
                return Ok(Some(found.worktree_path));
            }
            cursor = list.next_cursor;
            if cursor.is_none() {
                return Ok(None);
            }
        }
    }
}

/// `host/owner/name` of a remote address, lower case.
fn remote_key(url: &str) -> String {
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

/// A branch name of its own for a fork's pull request.
fn worktree_branch_name(pr: &Pr, locals: &[String]) -> String {
    if pr.cross != Some(true) {
        return pr.head.clone();
    }
    let fragment = crate::launch_worktree::branch_fragment(&pr.head);
    // Git cannot nest a ref under another, nor over one.
    let creatable = |name: &str| {
        let segments: Vec<&str> = name.split('/').collect();
        (1..segments.len()).all(|end| !locals.contains(&segments[..end].join("/")))
            && !locals
                .iter()
                .any(|branch| branch.starts_with(&format!("{name}/")))
    };
    let preferred = format!("ocean/pr-{}/{fragment}", pr.number);
    if creatable(&preferred) {
        return preferred;
    }
    let flat = format!("ocean-pr-{}-{}", pr.number, fragment.replace('/', "-"));
    let mut candidate = flat.clone();
    let mut attempt = 1;
    while !creatable(&candidate) {
        attempt += 1;
        candidate = format!("{flat}-{attempt}");
    }
    candidate
}

fn canonical(path: &str) -> String {
    fs::canonicalize(path).map_or_else(
        |_| path.to_string(),
        |found| found.to_string_lossy().to_lowercase(),
    )
}

const MAIN_REPOSITORY: &str = "This PR branch is already checked out in the main repo. Use Local, or switch the main repo off that branch before creating a worktree thread.";

impl Request<'_> {
    /// Advances a worktree the branch is already checked out in.
    fn reuse(&self, pr: &Pr, path: &str, local: &str, thread: Option<&str>) -> Value {
        let inner = Request {
            state: self.state,
            cwd: path,
        };
        let upstream_before = resolve_commit(path, "@{upstream}").ok();
        self.track_head(pr, path, local);
        let refreshed = (|| -> Result<checkout::Refreshed, Stopped> {
            let target = match inner.fetch_head_commit(pr) {
                Ok(commit) => commit,
                Err(cause) if pr.state != "open" => match pr.head_sha.as_deref() {
                    Some(sha) if is_commit_sha(sha) => resolve_commit(path, sha)?,
                    _ => return Err(cause),
                },
                Err(cause) => {
                    // Only a branch that follows the pull request's own head stands in.
                    let wanted = format!("refs/heads/{local}");
                    let listed = Call::new(
                        "GitManager.preparePullRequestThread.upstreamRef",
                        path,
                        &[
                            "for-each-ref",
                            "--format=%(refname)%00%(upstream)%00%(upstream:remotename)%00%(upstream:remoteref)",
                            &wanted,
                        ],
                    )
                    .stdout()?;
                    let line = listed
                        .split('\n')
                        .find(|line| line.split('\0').next() == Some(wanted.as_str()))
                        .unwrap_or_default();
                    let mut fields = line.split('\0').skip(1);
                    let upstream = fields.next().unwrap_or_default();
                    let remote = fields.next().unwrap_or_default();
                    let remote_ref = fields.next().unwrap_or_default();
                    if upstream.is_empty()
                        || remote.is_empty()
                        || remote == "."
                        || remote_ref != format!("refs/heads/{}", pr.head)
                    {
                        return Err(cause);
                    }
                    resolve_commit(path, upstream)?
                }
            };
            Ok(checkout::refresh_checked_out_branch(
                path,
                Some(local),
                &target,
                upstream_before.as_deref(),
            )?)
        })()
        .unwrap_or(checkout::Refreshed {
            moved: false,
            on_target: false,
        });
        // Setup can disrupt other threads here; rerun it only when the checkout moved.
        if refreshed.moved {
            self.run_setup(thread, path);
        }
        json!({
            "pullRequest": pr.resolved(),
            "branch": local,
            "worktreePath": path,
            "isOnPullRequestHead": refreshed.on_target,
        })
    }

    /// Claims an existing branch's fresh worktree and moves it onto the head.
    fn refresh_new(&self, pr: &Pr, path: &str, local: &str) -> Result<bool, Stopped> {
        let inner = Request {
            state: self.state,
            cwd: path,
        };
        let upstream_before = resolve_commit(path, "@{upstream}").ok();
        self.track_head(pr, path, local);
        let fetched = inner.fetch_head_commit(pr).ok().filter(|commit| {
            pr.head_sha
                .as_deref()
                .is_none_or(|sha| sha == commit.as_str())
        });
        let target = fetched.or_else(|| {
            resolve_commit(path, "@{upstream}")
                .ok()
                .filter(|commit| pr.head_sha.as_deref() == Some(commit.as_str()))
        });
        let target = match target {
            Some(target) => target,
            // A settled request's recorded head only confirms a checkout already there.
            None => {
                let refused = || {
                    Stopped::manager(
                        "preparePullRequestThread",
                        path,
                        None,
                        "The configured upstream does not match the pull request head.",
                    )
                };
                let sha = pr.settled_head().ok_or_else(refused)?;
                let recorded = resolve_commit(path, sha)?;
                if recorded != resolve_commit(path, "HEAD")? {
                    return Err(refused());
                }
                recorded
            }
        };
        let head = resolve_commit(path, "HEAD")?;
        // A head that was ever published loses nothing when reset.
        let lines = |args: &[&str]| -> Vec<String> {
            Call::new(
                "GitManager.preparePullRequestThread.publishedHead",
                path,
                args,
            )
            .answer()
            .ok()
            .filter(|output| output.code == 0)
            .map(|output| {
                output
                    .stdout_lossy()
                    .split('\n')
                    .filter(|line| !line.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
        };
        let published = !lines(&["for-each-ref", "--contains", &head, "refs/remotes"]).is_empty()
            || lines(&["log", "--walk-reflogs", "--format=%H", "@{upstream}"]).contains(&head);
        let refreshed = checkout::refresh_checked_out_branch(
            path,
            Some(local),
            &target,
            if published {
                Some(head.as_str())
            } else {
                upstream_before.as_deref()
            },
        )?;
        Ok(refreshed.on_target)
    }

    fn run_setup(&self, thread: Option<&str>, worktree: &str) {
        if let Some(thread) = thread {
            crate::launch_worktree::run_setup_for_thread(self.state, thread, self.cwd, worktree);
        }
    }

    fn worktree(&self, local: &str) -> Result<String, Stopped> {
        let chosen = crate::worktree_rpc::chosen(self.state, self.cwd);
        let create = || chosen.create(self.cwd, local, None, None, None, None);
        // Git words the refusal differently when the new worktree gets the
        // deleted one's path, so the entry decides, not the reason.
        let created = create().or_else(|error| {
            if self.release_deleted_worktree(local) {
                create()
            } else {
                Err(error)
            }
        })?;
        Ok(created.path)
    }

    /// Git keeps a branch reserved for a worktree whose folder was deleted by
    /// hand. Only that entry goes, and a locked one stays: `git worktree prune`
    /// also drops worktrees that were moved or are on an unmounted drive.
    fn release_deleted_worktree(&self, local: &str) -> bool {
        let reference = format!("refs/heads/{local}");
        let Ok(listed) = self.git(
            "GitManager.preparePullRequestThread.reservedWorktree",
            &["for-each-ref", "--format=%(worktreepath)", &reference],
        ) else {
            return false;
        };
        let path = listed.strip_suffix('\n').unwrap_or(&listed);
        if path.is_empty() || Path::new(path).try_exists().unwrap_or(true) {
            return false;
        }
        self.git(
            "GitManager.preparePullRequestThread.releaseWorktree",
            &["worktree", "remove", "--", path],
        )
        .is_ok()
    }

    fn prepare(&self, pr: &Pr, thread: Option<&str>) -> Result<Value, Stopped> {
        // Branch worktree paths name the checkout root, above a nested project.
        let root = self.git(
            "GitManager.preparePullRequestThread.worktreeRoot",
            &["rev-parse", "--show-toplevel"],
        )?;
        let root = canonical(root.strip_suffix('\n').unwrap_or(&root));
        let locals: Vec<String> = if pr.cross == Some(true) {
            self.git(
                "GitManager.preparePullRequestThread.localBranches",
                &["for-each-ref", "--format=%(refname:lstrip=2)", "refs/heads"],
            )?
            .split('\n')
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .collect()
        } else {
            Vec::new()
        };
        let local = worktree_branch_name(pr, &locals);
        let in_use = |found: &Option<Option<String>>| -> Result<Option<Value>, Stopped> {
            let Some(Some(path)) = found else {
                return Ok(None);
            };
            if canonical(path) == root {
                return Err(Stopped::manager(
                    "preparePullRequestThread",
                    self.cwd,
                    None,
                    MAIN_REPOSITORY,
                ));
            }
            Ok(Some(self.reuse(pr, path, &local, thread)))
        };
        let existing = self.local_head_branch(&local)?;
        if let Some(reused) = in_use(&existing)? {
            return Ok(reused);
        }
        // Materializing would force this branch onto the head.
        if existing.is_some() {
            let path = self.worktree(&local)?;
            let on_head = self.refresh_new(pr, &path, &local).unwrap_or(false);
            self.run_setup(thread, &path);
            return Ok(json!({
                "pullRequest": pr.resolved(),
                "branch": local,
                "worktreePath": path,
                "isOnPullRequestHead": on_head,
            }));
        }
        let settled = match pr.settled_head() {
            Some(sha) => Some(self.materialize_settled(pr, sha, &local)?),
            None => {
                self.materialize_head(pr, &local)?;
                None
            }
        };
        if let Some(reused) = in_use(&self.local_head_branch(&local)?)? {
            return Ok(reused);
        }
        let path = self.worktree(&local)?;
        self.track_head(pr, &path, &local);
        self.run_setup(thread, &path);
        // A same-repository head's branch name can be moved by another checkout.
        let on_head = settled
            .is_none_or(|commit| resolve_commit(&path, "HEAD").is_ok_and(|head| head == commit));
        Ok(json!({
            "pullRequest": pr.resolved(),
            "branch": local,
            "worktreePath": path,
            "isOnPullRequestHead": on_head,
        }))
    }
}

/// `#12` is 12.
fn normalized(reference: &str) -> String {
    let trimmed = reference.trim();
    match trimmed.strip_prefix('#') {
        Some(digits) if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) => {
            digits.to_string()
        }
        _ => trimmed.to_string(),
    }
}

pub(crate) fn answer(state: &Arc<AppState>, tag: &str, payload: &Value) -> Result<Value, Value> {
    let cwd = payload["cwd"].as_str().unwrap_or_default();
    let reference = normalized(payload["reference"].as_str().unwrap_or_default());
    let workflow = if tag == "git.resolvePullRequest" {
        "GitWorkflowService.resolvePullRequest"
    } else {
        "GitWorkflowService.preparePullRequestThread"
    };
    if refs::require_repository(workflow, cwd).is_err() {
        let detail = "Failed to resolve the VCS driver for this Git workflow.";
        return Err(Stopped::manager(workflow, cwd, None, detail).error);
    }
    let request = Request { state, cwd };
    let run = || -> Result<Value, Stopped> {
        let pr = request.read("getChangeRequest", &reference)?;
        if tag == "git.resolvePullRequest" {
            return Ok(json!({"pullRequest": pr.resolved()}));
        }
        let thread = payload["threadId"].as_str().map(str::trim);
        let result = if payload["mode"] == "local" {
            let root = refs::checkout_root(cwd).unwrap_or_else(|| cwd.to_string());
            crate::git::busy_checkout(state, workflow, &root).map_err(|error| Stopped {
                message: String::new(),
                error,
            })?;
            let changes = request.git(
                "GitManager.preparePullRequestThread.trackedChanges",
                &["status", "--porcelain", "--untracked-files=no"],
            )?;
            if !changes.trim().is_empty() {
                return Err(Stopped::manager(
                    "preparePullRequestThread",
                    cwd,
                    None,
                    format!(
                        "This repository has uncommitted changes. Commit or stash them before checking out pull request #{} here, or check it out in its own folder.",
                        pr.number
                    ),
                ));
            }
            request.check_out_here(&pr, &reference)?;
            let details = ocean_git::status_details_remote(cwd, false)?;
            let branch = details.branch.unwrap_or_else(|| pr.head.clone());
            request.track_head(&pr, cwd, &branch);
            // Some hosts only switch branches; advance by the lossless refresh.
            let on_head = pr
                .head_sha
                .as_deref()
                .filter(|sha| is_commit_sha(sha))
                .is_some_and(|sha| {
                    resolve_commit(cwd, sha)
                        .and_then(|commit| {
                            checkout::refresh_checked_out_branch(cwd, None, &commit, None)
                        })
                        .is_ok_and(|refreshed| refreshed.on_target)
                });
            json!({
                "pullRequest": pr.resolved(),
                "branch": branch,
                "worktreePath": null,
                "isOnPullRequestHead": on_head,
            })
        } else {
            request.prepare(&pr, thread)?
        };
        if let Some(branch) = result["branch"].as_str() {
            let key = format!("branch.{branch}.ocean-pull-request");
            let _ = Call::new(
                "GitVcsDriver.writeConfigValue",
                cwd,
                &["config", &key, &pr.url],
            )
            .run();
        }
        Ok(result)
    };
    let done = run();
    if tag != "git.resolvePullRequest" && done.is_ok() {
        crate::git::refresh_status_detached(state, cwd);
    }
    done.map_err(|stopped| stopped.error)
}
