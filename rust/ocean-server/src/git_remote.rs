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
const CACHE_CAPACITY: usize = 256;

/// The last remote status read of each folder, with the branch it was read for.
/// `None` for a folder that is not a repository.
static REMOTES: LazyLock<Mutex<HashMap<String, (Option<String>, Option<Value>)>>> =
    LazyLock::new(Mutex::default);

struct Lookup {
    read_at: Instant,
    pr: Option<PullRequest>,
}

#[derive(Clone)]
struct PullRequest {
    value: Value,
    head_sha: String,
    base: String,
    state: &'static str,
}

/// Keyed by repository and head branch.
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

/// The branch's pull request. A failed lookup keeps what was last known.
fn lookup(
    folder: &str,
    branch: &str,
    details: &ocean_git::RemoteStatusDetails,
    refresh: bool,
) -> Option<PullRequest> {
    let (remote, repository) = ocean_git::github_repository(folder, Some(branch))?;
    // The head is named as the remote knows it.
    let head = details
        .upstream_ref
        .as_deref()
        .and_then(|upstream| upstream.strip_prefix(&format!("{remote}/")))
        .unwrap_or(branch)
        .to_string();
    let key = (repository.clone(), head.clone());
    let known = {
        let lookups = LOOKUPS.lock().unwrap_or_else(PoisonError::into_inner);
        let found = lookups.get(&key);
        if let Some(found) = found
            && !refresh
            && found.read_at.elapsed() < PR_CACHE
        {
            return found.pr.clone();
        }
        found.and_then(|found| found.pr.clone())
    };
    let pr = match ask_github(folder, &repository, &head) {
        Some(pr) => pr,
        None => known,
    };
    let mut lookups = LOOKUPS.lock().unwrap_or_else(PoisonError::into_inner);
    if lookups.len() >= CACHE_CAPACITY && !lookups.contains_key(&key) {
        lookups.clear();
    }
    lookups.insert(
        key,
        Lookup {
            read_at: Instant::now(),
            pr: pr.clone(),
        },
    );
    pr
}

/// Whose settings and saved sign-ins the lookup reads with.
static APP: OnceLock<Weak<AppState>> = OnceLock::new();

pub(crate) fn serve(state: &Arc<AppState>) {
    let _ = APP.set(Arc::downgrade(state));
}

/// Asks GitHub itself about the branch `head` of `head_repository`, in the
/// repository this checkout's pull requests go to. `None` when it cannot
/// answer: signed out, offline or refused.
fn ask_github(folder: &str, head_repository: &str, head: &str) -> Option<Option<PullRequest>> {
    let state = APP.get()?.upgrade()?;
    let base = crate::repo_identity::resolve(&state, folder).filter(|base| base.github)?;
    let repository = base.display_name.as_deref()?;
    let found = crate::pr_github::pull_requests_by_head(&state, base.host(), repository, head)?;
    // `host/owner/name`, without the host.
    let head_repository = head_repository
        .split_once('/')
        .map_or(head_repository, |(_, path)| path);
    let found: Vec<Value> = found
        .into_iter()
        .filter(|pr| heads_from(pr, head, head_repository, repository))
        .collect();
    Some(chosen(&found))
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
