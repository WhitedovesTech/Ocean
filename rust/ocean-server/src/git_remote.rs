//! The remote part of Git status: how the branch stands against its upstream,
//! and its pull request, asked of GitHub with the sign-in Ocean holds.

use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex, OnceLock, PoisonError, Weak},
    time::{Duration, Instant},
};

use serde_json::{Value, json};

use crate::state::AppState;

const PR_CACHE: Duration = Duration::from_secs(60);
const PR_SETTLED_CACHE: Duration = Duration::from_secs(5 * 60);
const PR_FAILURE_CACHE: Duration = Duration::from_secs(20);
const PR_FAILURE_CACHE_MAX: Duration = Duration::from_secs(15 * 60);
const CACHE_CAPACITY: usize = 256;

/// The last remote status read of each folder, with the branch it was read for.
/// `None` for a folder that is not a repository.
static REMOTES: LazyLock<Mutex<HashMap<String, Remote>>> = LazyLock::new(Mutex::default);
/// The branch a status was read for, and the status.
type Remote = (Option<String>, Option<Value>);

struct Lookup {
    until: Instant,
    /// Lookups that failed in a row, which wait longer each time.
    failures: u32,
    pr: Option<PullRequest>,
}

type Flights = HashMap<(String, String), Arc<Mutex<()>>>;

/// One lookup per key at a time: a reader that waited takes its answer.
static FLIGHTS: LazyLock<Mutex<Flights>> = LazyLock::new(Mutex::default);

fn flight(key: &(String, String)) -> Arc<Mutex<()>> {
    let mut flights = FLIGHTS.lock().unwrap_or_else(PoisonError::into_inner);
    if flights.len() >= CACHE_CAPACITY && !flights.contains_key(key) {
        flights.retain(|_, held| Arc::strong_count(held) > 1);
    }
    flights.entry(key.clone()).or_default().clone()
}

#[derive(Clone)]
struct PullRequest {
    value: Value,
    merged_at: Value,
    closed_at: Value,
    head_sha: String,
    base: String,
    state: &'static str,
}

/// Keyed by folder, then by what decides which pull request is asked for.
static LOOKUPS: LazyLock<Mutex<HashMap<(String, String), Lookup>>> = LazyLock::new(Mutex::default);

pub(crate) fn cached(folder: &str, branch: Option<&str>) -> Option<Option<Value>> {
    REMOTES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(folder)
        .filter(|(cached_branch, _)| cached_branch.as_deref() == branch)
        .map(|(_, value)| value.clone())
}

/// Reads the remote status now and remembers it. `refresh_pr` asks GitHub again
/// rather than using a recent answer. Blocking.
pub(crate) fn read(
    folder: &str,
    fetch: bool,
    refresh_pr: bool,
) -> Result<Option<Value>, Box<ocean_git::refs::GitFailure>> {
    let details = ocean_git::status_details_remote(folder, fetch)?;
    let value = details.is_repo.then(|| {
        let pr = details
            .branch
            .as_deref()
            .filter(|_| details.has_primary_remote)
            .and_then(|branch| lookup(folder, branch, &details, refresh_pr))
            // Merged and closed matches on the default branch are its history.
            .filter(|pr| !details.is_default_branch || pr.state == "open");
        // Squash and rebase merges leave HEAD unreachable from the base.
        let shipped = pr.as_ref().is_some_and(|pr| {
            pr.state == "merged"
                && details
                    .default_branch
                    .as_deref()
                    .map_or(pr.base == "main" || pr.base == "master", |base| {
                        pr.base == base
                    })
                && ocean_git::resolve_head_oid(std::path::Path::new(folder))
                    .is_ok_and(|head| head.as_deref() == Some(pr.head_sha.as_str()))
        });
        let has_upstream = details.upstream_ref.is_some();
        json!({
            "hasUpstream": has_upstream,
            "aheadCount": if shipped && !has_upstream { 0 } else { details.ahead_count },
            "behindCount": details.behind_count,
            "aheadOfDefaultCount": if shipped { 0 } else { details.ahead_of_default_count },
            "pr": pr.map(|pr| pr.value),
        })
    });
    let mut remotes = REMOTES.lock().unwrap_or_else(PoisonError::into_inner);
    if remotes.len() >= CACHE_CAPACITY && !remotes.contains_key(folder) {
        remotes.clear();
    }
    remotes.insert(folder.to_string(), (details.branch.clone(), value.clone()));
    Ok(value)
}

/// The output of a Git command that succeeded.
fn answer(folder: &str, args: &[&str]) -> Option<String> {
    let output =
        ocean_git::run_driver_command(std::path::Path::new(folder), args, Duration::from_secs(5))
            .ok()?;
    (output.code == 0).then(|| output.stdout_lossy().trim().to_string())
}

fn remote_default(folder: &str, remote: &str) -> Option<String> {
    let head = format!("refs/remotes/{remote}/HEAD");
    answer(folder, &["symbolic-ref", "--quiet", &head])?
        .strip_prefix(&format!("refs/remotes/{remote}/"))
        .map(str::to_string)
}

fn remotes(folder: &str) -> Vec<String> {
    answer(folder, &["remote"])
        .unwrap_or_default()
        .lines()
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .collect()
}

// The commands below are Node's own, which the comparisons hold Rust to.
fn repository_of(folder: &str, remote: &str) -> Option<String> {
    let key = format!("remote.{remote}.url");
    let urls = answer(folder, &["config", "-z", "--get-all", &key])?;
    ocean_git::github_address(urls.split('\0').next()?)
}

/// `findPublishedBranchRemote`: the one remote holding this branch's commit, or
/// an ancestor of it.
fn published_remote(folder: &str, branch: &str) -> Option<String> {
    let names = remotes(folder);
    if names.is_empty() {
        return None;
    }
    let local_ref = format!("refs/heads/{branch}");
    let mut args = vec![
        "for-each-ref".to_string(),
        "--format=%(refname)%00%(objectname)".to_string(),
        local_ref.clone(),
    ];
    args.extend(
        names
            .iter()
            .map(|name| format!("refs/remotes/{name}/{branch}")),
    );
    let listed = answer(folder, &args.iter().map(String::as_str).collect::<Vec<_>>())?;
    let commits: HashMap<&str, &str> = listed
        .lines()
        .filter_map(|line| line.trim().split_once('\0'))
        .collect();
    let local = *commits.get(local_ref.as_str())?;
    let held: Vec<(&String, &str)> = names
        .iter()
        .filter_map(|name| {
            let oid = commits.get(format!("refs/remotes/{name}/{branch}").as_str())?;
            Some((name, *oid))
        })
        .collect();
    let mut exact = held.iter().filter(|(_, oid)| *oid == local);
    if let Some((remote, _)) = exact.next() {
        return exact.next().is_none().then(|| (*remote).clone());
    }
    let mut behind = held
        .iter()
        .filter(|(_, oid)| answer(folder, &["merge-base", "--is-ancestor", oid, local]).is_some());
    let (remote, _) = behind.next()?;
    behind.next().is_none().then(|| (*remote).clone())
}

/// `findRemoteTrackingRemote`: a remote that has a branch of this name.
fn tracking_remote(folder: &str, branch: &str, preferred: &str) -> Option<String> {
    let names = remotes(folder);
    if names.is_empty() {
        return None;
    }
    let mut args = vec![
        "for-each-ref".to_string(),
        "--format=%(refname)".to_string(),
    ];
    args.extend(
        names
            .iter()
            .map(|name| format!("refs/remotes/{name}/{branch}")),
    );
    let listed = answer(folder, &args.iter().map(String::as_str).collect::<Vec<_>>())?;
    let having: Vec<&String> = names
        .iter()
        .filter(|name| {
            let wanted = format!("refs/remotes/{name}/{branch}");
            listed.lines().any(|line| line.trim() == wanted)
        })
        .collect();
    [preferred, "origin"]
        .into_iter()
        .find_map(|name| having.iter().find(|remote| **remote == name))
        .or_else(|| having.first())
        .map(|remote| (*remote).clone())
}

/// A branch `gh`'s checkout of a pull request was given: `ocean/pr-1/...`.
fn pull_request_branch(branch: &str) -> bool {
    branch
        .strip_prefix("ocean/pr-")
        .or_else(|| branch.strip_prefix("ocean-pr-"))
        .is_some_and(|rest| {
            let number = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
            number > 0 && rest[number..].starts_with(['/', '-'])
        })
}

/// `resolveLookupHeadContext`: the repository and head a branch's pull request
/// is looked up by, or `None` for a branch that has none of its own.
fn lookup_head(
    folder: &str,
    branch: &str,
    remote: &str,
    repository: String,
    upstream: Option<&str>,
    default: Option<&str>,
) -> Option<(String, String)> {
    if upstream.is_none()
        && let Some(published) = published_remote(folder, branch)
        && published != remote
    {
        return Some((repository_of(folder, &published)?, branch.to_string()));
    }
    // The head is named as the remote knows it.
    let head = upstream
        .and_then(|upstream| upstream.strip_prefix(&format!("{remote}/")))
        .unwrap_or(branch)
        .to_string();
    if head == branch {
        return Some((repository, head));
    }
    // A fork's default branch can be a pull request's head. When that fork is
    // `origin` it is also where new branches start, so only a pull request's own
    // branch takes it.
    let fork = if remote == "origin" {
        pull_request_branch(branch) && repository_of(folder, "upstream").is_some()
    } else {
        match (
            repository_of(folder, "origin"),
            repository_of(folder, remote),
        ) {
            (Some(origin), Some(own)) => !origin.eq_ignore_ascii_case(&own),
            (_, own) => own.is_some() && remotes(folder).len() > 1,
        }
    };
    if fork {
        return Some((repository, head));
    }
    // A push publishes a branch under its own name, so a differently named
    // upstream is the base it was cut from.
    let own = pull_request_branch(branch)
        || branch.ends_with(&format!("/{head}"))
            && upstream.is_some_and(|upstream| upstream.ends_with(&format!("/{branch}")));
    let base = !own
        || default == Some(head.as_str())
        || default.is_none() && matches!(head.as_str(), "main" | "master")
        || ["ocean-merge-base", "gh-merge-base"]
            .iter()
            .find_map(|key| {
                answer(
                    folder,
                    &["config", "--get", &format!("branch.{branch}.{key}")],
                )
            })
            .is_some_and(|named| named == head);
    if !base {
        return Some((repository, head));
    }
    let tracking = tracking_remote(folder, branch, remote)?;
    Some((repository_of(folder, &tracking)?, branch.to_string()))
}

/// The branch's pull request. A failed lookup keeps what was last known.
fn lookup(
    folder: &str,
    branch: &str,
    details: &ocean_git::RemoteStatusDetails,
    refresh: bool,
) -> Option<PullRequest> {
    let (remote, repository) = ocean_git::github_repository(folder, Some(branch))?;
    let (repository, head) = lookup_head(
        folder,
        branch,
        &remote,
        repository,
        details.upstream_ref.as_deref(),
        details.default_branch.as_deref(),
    )?;
    if details.upstream_ref.is_none() && never_published(folder, branch, &head) {
        return None;
    }
    let key = (
        folder.to_string(),
        [
            branch,
            details.upstream_ref.as_deref().unwrap_or_default(),
            details.default_branch.as_deref().unwrap_or_default(),
            &repository,
            &head,
        ]
        .join("\0"),
    );
    let flight = flight(&key);
    let _one = flight.lock().unwrap_or_else(PoisonError::into_inner);
    let (known, failures) = {
        let mut lookups = LOOKUPS.lock().unwrap_or_else(PoisonError::into_inner);
        let found = lookups.get(&key);
        if let Some(found) = found
            && !refresh
            && Instant::now() < found.until
        {
            return found.pr.clone();
        }
        let before = (
            found.and_then(|found| found.pr.clone()),
            found.map_or(0, |found| found.failures),
        );
        // A forced read follows a change in the folder: nothing read there
        // before it stands.
        if refresh {
            lookups.retain(|(cached, _), _| cached != folder);
        }
        before
    };
    let (pr, failures, kept_for) = match ask_github(
        folder,
        &repository,
        &head,
        details.default_branch.as_deref(),
    ) {
        Ok(pr) => {
            // An open pull request changes; no pull request, or a finished one,
            // rarely does.
            let open = pr.as_ref().is_some_and(|pr| pr.state == "open");
            (pr, 0, if open { PR_CACHE } else { PR_SETTLED_CACHE })
        }
        Err(_) => {
            let wait = PR_FAILURE_CACHE * 2u32.pow(failures.min(6));
            (known, failures + 1, wait.min(PR_FAILURE_CACHE_MAX))
        }
    };
    let mut lookups = LOOKUPS.lock().unwrap_or_else(PoisonError::into_inner);
    if lookups.len() >= CACHE_CAPACITY && !lookups.contains_key(&key) {
        lookups.clear();
    }
    lookups.insert(
        key,
        Lookup {
            until: Instant::now() + kept_for,
            failures,
            pr: pr.clone(),
        },
    );
    pr
}

/// `isUnpublishedBranch`: a branch that was never pushed has no pull request to
/// ask about. That is so when nothing configures where it goes, and the clone
/// tracks remotes but none of them has it. A read that fails asks anyway.
fn never_published(folder: &str, branch: &str, head: &str) -> bool {
    let read = |args: &[&str]| {
        ocean_git::run_driver_command(std::path::Path::new(folder), args, Duration::from_secs(5))
            .ok()
    };
    let config = |name: String| {
        let found = read(&["config", "--get", &name])?;
        let value = found.stdout_lossy().trim().to_string();
        (found.code == 0 && !value.is_empty()).then_some(value)
    };
    let remote = config(format!("branch.{branch}.remote"));
    if remote.is_some_and(|remote| remote != ".")
        && config(format!("branch.{branch}.merge")).is_some()
    {
        return false;
    }
    let listed = |args: &[&str]| {
        read(args)
            .filter(|found| found.code == 0)
            .map(|found| found.stdout_lossy())
    };
    let any = [
        "for-each-ref",
        "--count=1",
        "--format=%(refname)",
        "refs/remotes",
    ];
    if !listed(&any).is_some_and(|refs| !refs.trim().is_empty()) {
        return false;
    }
    let Some(remotes) = listed(&["remote"]) else {
        return false;
    };
    let tracked: Vec<String> = remotes
        .lines()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(|name| format!("refs/remotes/{name}/{head}"))
        .collect();
    if tracked.is_empty() {
        return true;
    }
    let mut args = vec!["for-each-ref", "--format=%(refname)"];
    args.extend(tracked.iter().map(String::as_str));
    listed(&args).is_some_and(|refs| {
        !refs
            .lines()
            .any(|found| tracked.iter().any(|name| name == found.trim()))
    })
}

/// Whose settings and saved sign-ins the lookup reads with.
static APP: OnceLock<Weak<AppState>> = OnceLock::new();

pub(crate) fn serve(state: &Arc<AppState>) {
    let _ = APP.set(Arc::downgrade(state));
}

/// Asks GitHub itself about the branch `head` of `head_repository`, in the
/// repository this checkout's pull requests go to. `None` when it cannot
/// answer: signed out, offline or refused.
fn ask_github(
    folder: &str,
    head_repository: &str,
    head: &str,
    default: Option<&str>,
) -> Result<Option<PullRequest>, String> {
    // Node's words for a lookup that failed.
    let failed = |detail: &str| {
        format!("Source control provider github failed in listChangeRequests: {detail}")
    };
    let unlisted = || failed("GitHub could not list the pull requests.");
    let state = APP.get().and_then(Weak::upgrade).ok_or_else(unlisted)?;
    let base = crate::repo_identity::resolve(&state, folder)
        .filter(|base| base.github)
        .ok_or_else(unlisted)?;
    let repository = base.display_name.as_deref().ok_or_else(unlisted)?;
    // `host/owner/name`.
    let owner = head_repository
        .split('/')
        .nth(1)
        .filter(|_| default == Some(head));
    let found = match owner {
        Some(owner) => crate::pr_github::pull_requests_by_owner_head(
            &state,
            base.host(),
            repository,
            owner,
            head,
        ),
        None => crate::pr_github::pull_requests_by_head(&state, base.host(), repository, head),
    }
    .map_err(|failure| failed(&failure.detail))?;
    // `host/owner/name`, without the host.
    let head_repository = head_repository
        .split_once('/')
        .map_or(head_repository, |(_, path)| path);
    let found: Vec<Value> = found
        .into_iter()
        .filter(|pr| heads_from(pr, head, head_repository, repository))
        .collect();
    Ok(chosen(&found))
}

/// A branch's pull request as storage cleanup reads it.
pub(crate) struct BranchPull {
    pub state: &'static str,
    pub merged_at: Value,
    pub closed_at: Value,
    pub base: String,
    pub head_ref: String,
    pub head_sha: String,
    pub url: String,
}

/// The pull request of `branch`, asked for afresh. `None` where the checkout has
/// none or is not on GitHub; an error where GitHub could not be asked.
pub(crate) fn branch_pull_request(
    folder: &str,
    branch: &str,
) -> Result<Option<BranchPull>, String> {
    let Some((remote, repository)) = ocean_git::github_repository(folder, Some(branch)) else {
        return Ok(None);
    };
    let upstream = format!("{branch}@{{upstream}}");
    let tracked = ocean_git::run_driver_command(
        std::path::Path::new(folder),
        &["rev-parse", "--abbrev-ref", &upstream],
        Duration::from_secs(5),
    )
    .map_err(|error| error.to_string())?;
    // Without an upstream Git prints the name it was asked about and fails.
    let listed = tracked.stdout_lossy();
    let upstream = (tracked.code == 0).then(|| listed.trim());
    let default = remote_default(folder, &remote);
    let Some((repository, head)) = lookup_head(
        folder,
        branch,
        &remote,
        repository,
        upstream,
        default.as_deref(),
    ) else {
        return Ok(None);
    };
    let head = head.as_str();
    if upstream.is_none() && never_published(folder, branch, head) {
        return Ok(None);
    }
    let state = APP
        .get()
        .and_then(Weak::upgrade)
        .ok_or("the server is stopping")?;
    let on_github = crate::repo_identity::resolve(&state, folder).is_some_and(|base| base.github);
    if !on_github {
        return Ok(None);
    }
    let found = ask_github(folder, &repository, head, default.as_deref())?;
    Ok(found.map(|pull| BranchPull {
        state: pull.state,
        merged_at: pull.merged_at,
        closed_at: pull.closed_at,
        base: pull.base,
        head_ref: pull.value["headRef"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        head_sha: pull.head_sha,
        url: pull.value["url"].as_str().unwrap_or_default().to_string(),
    }))
}

/// Whether a pull request with this head name is this branch's, rather than
/// that of a same-named branch elsewhere.
pub(crate) fn heads_from(pr: &Value, head: &str, head_repository: &str, repository: &str) -> bool {
    if pr["headRefName"] != head {
        return false;
    }
    let fork = !head_repository.eq_ignore_ascii_case(repository);
    let cross = pr["isCrossRepository"].as_bool();
    let named = pr["headRepository"]["nameWithOwner"].as_str();
    let owner = pr["headRepositoryOwner"]["login"].as_str();
    // A same-repository head may still carry its name from before a rename.
    let same = !fork && cross == Some(false);
    if !same && named.is_some_and(|name| !name.eq_ignore_ascii_case(head_repository)) {
        return false;
    }
    let expected = head_repository.split('/').next().unwrap_or_default();
    if owner.is_some_and(|owner| !owner.eq_ignore_ascii_case(expected)) {
        return false;
    }
    let identified = named.is_some() || owner.is_some();
    if fork {
        cross != Some(false) && identified
    } else {
        cross != Some(true) || identified
    }
}

/// A time as Node writes it, to the millisecond.
fn with_millis(time: String) -> String {
    crate::commands::parse_iso_to_millis(&time)
        .and_then(|millis| u64::try_from(millis).ok())
        .map_or(time, |millis| {
            crate::time::format_iso_utc(millis / 1000, u32::try_from(millis % 1000).unwrap_or(0))
        })
}

/// The open pull request, else the one changed last.
fn chosen(found: &[Value]) -> Option<PullRequest> {
    let text = |value: &Value, key: &str| {
        value
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    let pr = found
        .iter()
        .max_by_key(|pr| (text(pr, "state") == "OPEN", text(pr, "updatedAt")))?;
    let state = match text(pr, "state").as_str() {
        "OPEN" => "open",
        "MERGED" => "merged",
        _ => "closed",
    };
    let updated = text(pr, "updatedAt");
    let mut value = json!({
        "number": pr.get("number")?.as_u64()?,
        "title": text(pr, "title").trim(),
        "url": text(pr, "url"),
        "baseRef": text(pr, "baseRefName"),
        "headRef": text(pr, "headRefName"),
        "state": state,
        "updatedAt": (!updated.is_empty()).then(|| with_millis(updated)),
    });
    if pr.get("isDraft") == Some(&Value::Bool(true)) {
        value["isDraft"] = json!(true);
    }
    Some(PullRequest {
        value,
        merged_at: pr.get("mergedAt").cloned().unwrap_or(Value::Null),
        closed_at: pr.get("closedAt").cloned().unwrap_or(Value::Null),
        head_sha: text(pr, "headRefOid"),
        base: text(pr, "baseRefName"),
        state,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_open_pull_request_is_chosen_over_a_newer_closed_one() {
        let row = |number: u64, state: &str, updated: &str| {
            json!({"number": number, "title": " t ", "state": state, "updatedAt": updated,
                   "url": "u", "baseRefName": "main", "headRefName": "h", "headRefOid": "a"})
        };
        let found = chosen(&[
            row(1, "OPEN", "2026-01-01T00:00:00Z"),
            row(2, "CLOSED", "2026-02-01T00:00:00Z"),
        ]);
        assert_eq!(found.as_ref().map(|pr| pr.state), Some("open"));
        assert_eq!(found.map(|pr| pr.value["number"].clone()), Some(json!(1)));
        assert!(chosen(&[]).is_none());
    }
}
