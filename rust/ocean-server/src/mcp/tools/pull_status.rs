//! A thread's pull requests as a whole: listing them, unlinking by state,
//! watching one, and its checks' logs and reruns.

use std::{collections::HashMap, collections::HashSet, sync::Arc};

use ocean_orchestrator::time;
use serde_json::{Value, json};

use super::{
    Call,
    context::{argument, assert_live, caller, chat, guard_threads, not_found, text},
    forge,
    pull_requests::{self, tagged},
};
use crate::{
    mcp::reply::{Failure, Outcome},
    pr_checks, pr_review,
    pull_watch::{link_key, normalized},
};

pub(super) const NAMES: &[&str] = &[
    "list_thread_pull_requests",
    "unlink_pull_requests",
    "watch_pull_request",
    "unwatch_pull_request",
    "ci_logs",
    "ci_rerun",
    "pull_request_review",
];

const PAGE_SIZE: usize = 50;
const ENDED_WATCH: &str = "so there is nothing to watch. Report that and end your turn.";
const CHECKS_PASSED: &str = "Checks already pass on this head, so no wake will come for them. Act on that now; the watch still wakes you on later changes.";

fn list_failed() -> Failure {
    tagged(
        "PullRequestListFailedError",
        "Could not list the pull request.",
    )
}

fn unlink_failed() -> Failure {
    tagged(
        "PullRequestUnlinkFailedError",
        "Could not unlink the pull request.",
    )
}

const UNREADABLE: &str = "Could not read this thread's project.";

fn forge_error(detail: impl AsRef<str>) -> Failure {
    tagged("PullRequestForgeError", detail.as_ref())
}

/// The links a person has not dismissed.
fn visible(thread: &Value) -> Vec<&Value> {
    crate::pull_watch::visible(thread).collect()
}

fn state_of(link: &Value) -> &str {
    link["snapshot"]["state"].as_str().unwrap_or("open")
}

fn host_and_repository(link: &Value) -> (String, String) {
    let host = link["authority"]
        .as_str()
        .or_else(|| link["host"].as_str())
        .unwrap_or_default();
    normalized(host, text(link, "repository"))
}

/// A stack the host made, or one read from the branches the links name.
struct Chain<'a> {
    kind: &'static str,
    layers: Vec<&'a Value>,
    /// 0 for the base, the parent's depth plus one above it.
    depths: Vec<usize>,
}

/// A request that landed before the one from its base branch was linked is not
/// a layer on it.
fn landed_before_linked(link: &Value, parent: &Value) -> bool {
    if link["snapshot"].is_null() || state_of(link) == "open" {
        return false;
    }
    let at = |value: &Value| value.as_str().and_then(time::parse_iso_utc_ms);
    let landed = at(&link["snapshot"]["mergedAt"]).or_else(|| at(&link["snapshot"]["closedAt"]));
    matches!((landed, at(&parent["linkedAt"])), (Some(landed), Some(linked)) if landed < linked)
}

/// `resolveThreadPullRequestChains`.
fn chains<'a>(visible: &[&'a Value]) -> Vec<Chain<'a>> {
    let mut chains = Vec::new();
    let mut placed: HashSet<String> = HashSet::new();

    let mut stacks: Vec<(String, Vec<&Value>)> = Vec::new();
    for link in visible {
        if link["stack"].is_null() {
            continue;
        }
        let (host, repository) = host_and_repository(link);
        let key = format!("{host}/{repository}#stack:{}", link["stack"]["id"]);
        match stacks.iter_mut().find(|(known, _)| *known == key) {
            Some((_, members)) => members.push(link),
            None => stacks.push((key, vec![link])),
        }
    }
    for (_, mut members) in stacks {
        // Saved snapshots can lag behind newer members of the same stack.
        let numbers: HashSet<u64> = members
            .iter()
            .filter_map(|m| m["number"].as_u64())
            .collect();
        let layers_of = |link: &Value| -> Vec<u64> {
            link["stack"]["layers"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|layer| layer["number"].as_u64())
                .collect()
        };
        let covered = |layers: &[u64]| layers.iter().filter(|n| numbers.contains(n)).count();
        let mut layers = layers_of(members[0]);
        let mut coverage = covered(&layers);
        for member in &members[1..] {
            let candidate = layers_of(member);
            let count = covered(&candidate);
            if count > coverage || (count == coverage && candidate.len() > layers.len()) {
                layers = candidate;
                coverage = count;
            }
        }
        members.sort_by_key(|member| {
            layers
                .iter()
                .position(|number| member["number"].as_u64() == Some(*number))
                .unwrap_or(layers.len())
        });
        placed.extend(members.iter().map(|member| link_key(member)));
        chains.push(Chain {
            kind: "native",
            depths: (0..members.len()).collect(),
            layers: members,
        });
    }

    let remaining: Vec<&Value> = visible
        .iter()
        .copied()
        .filter(|link| !placed.contains(&link_key(link)))
        .collect();
    let branch_key = |link: &Value, branch: &str| {
        let (host, repository) = host_and_repository(link);
        format!("{host}/{repository}:{branch}")
    };
    let mut heads: HashMap<String, Vec<&Value>> = HashMap::new();
    for link in &remaining {
        if !link["snapshot"].is_null() {
            let key = branch_key(link, text(&link["snapshot"], "headBranch"));
            heads.entry(key).or_default().push(link);
        }
    }
    // A reopened branch keeps its ended requests; its single open one is the
    // parent.
    let by_head: HashMap<String, &Value> = heads
        .into_iter()
        .filter_map(|(key, candidates)| {
            let pick: Vec<&Value> = if candidates.len() == 1 {
                candidates
            } else {
                candidates
                    .into_iter()
                    .filter(|link| state_of(link) == "open")
                    .collect()
            };
            (pick.len() == 1).then(|| (key, pick[0]))
        })
        .collect();
    let parent_of = |link: &'a Value| -> Option<&'a Value> {
        if link["snapshot"].is_null() {
            return None;
        }
        let key = branch_key(link, text(&link["snapshot"], "baseBranch"));
        let parent = *by_head.get(&key)?;
        (!std::ptr::eq(parent, link) && !landed_before_linked(link, parent)).then_some(parent)
    };
    let mut children: HashMap<String, Vec<&Value>> = HashMap::new();
    for link in &remaining {
        if let Some(parent) = parent_of(link) {
            children.entry(link_key(parent)).or_default().push(link);
        }
    }
    for base in &remaining {
        if parent_of(base).is_some() {
            continue;
        }
        let (mut layers, mut depths) = (Vec::new(), Vec::new());
        let mut pending = vec![(*base, 0)];
        while let Some((link, depth)) = pending.pop() {
            let key = link_key(link);
            // Two links with one identity would otherwise expand forever.
            if !placed.insert(key.clone()) {
                continue;
            }
            layers.push(link);
            depths.push(depth);
            for child in children.get(&key).into_iter().flatten().rev() {
                pending.push((child, depth + 1));
            }
        }
        if !layers.is_empty() {
            chains.push(Chain {
                kind: "derived",
                layers,
                depths,
            });
        }
    }
    // A cycle of bases has no base to start from.
    for link in &remaining {
        if !placed.contains(&link_key(link)) {
            chains.push(Chain {
                kind: "derived",
                layers: vec![link],
                depths: vec![0],
            });
        }
    }
    chains
}

fn entry(link: &Value, chains: &[Chain<'_>]) -> Value {
    let key = link_key(link);
    let stack = chains
        .iter()
        .filter(|chain| chain.layers.len() > 1)
        .find_map(|chain| {
            let index = chain
                .layers
                .iter()
                .position(|layer| link_key(layer) == key)?;
            Some(json!({
                "kind": chain.kind,
                "position": chain.depths[index] + 1,
                "size": chain.layers.len(),
            }))
        });
    json!({
        "host": host_and_repository(link).0,
        "repository": link["repository"],
        "number": link["number"],
        "url": link["url"],
        "source": link["source"],
        "watching": !link["watch"].is_null(),
        "state": link["snapshot"]["state"],
        "title": link["snapshot"]["title"],
        "headBranch": link["snapshot"]["headBranch"],
        "baseBranch": link["snapshot"]["baseBranch"],
        "isDraft": link["snapshot"]["isDraft"],
        "stack": stack,
    })
}

/// A total order that survives unlinking: the cursor names a position, so
/// removing requests already returned cannot skip later ones.
fn position(link: &Value) -> String {
    format!(
        "{} {} {} {:0>10}",
        text(link, "linkedAt"),
        text(link, "host"),
        text(link, "repository"),
        link["number"].to_string()
    )
}

fn list(call: &Call<'_>, arguments: &Value) -> Outcome {
    let thread = pull_requests::thread(call, arguments, list_failed())?;
    let links = visible(&thread);
    let chains = chains(&links);
    let states: Vec<&str> = arguments["states"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let cursor = arguments["cursor"].as_str();
    let mut after: Vec<(String, &Value)> = links
        .iter()
        // An empty list is no filter.
        .filter(|link| states.is_empty() || states.contains(&state_of(link)))
        .map(|link| (position(link), *link))
        .filter(|(position, _)| cursor.is_none_or(|cursor| position.as_str() > cursor))
        .collect();
    after.sort_by(|left, right| left.0.cmp(&right.0));
    let page = &after[..after.len().min(PAGE_SIZE)];
    let keys: HashSet<String> = page.iter().map(|(_, link)| link_key(link)).collect();
    Ok(json!({
        "pullRequests": page.iter().map(|(_, link)| entry(link, &chains)).collect::<Vec<_>>(),
        // Stacks with a request on this page, whole.
        "chains": chains
            .iter()
            .filter(|chain| chain.layers.iter().any(|layer| keys.contains(&link_key(layer))))
            .map(|chain| json!({
                "kind": chain.kind,
                "numbers": chain.layers.iter().map(|layer| layer["number"].clone()).collect::<Vec<_>>(),
            }))
            .collect::<Vec<_>>(),
        "nextCursor": if after.len() > page.len() {
            page.last().map(|(position, _)| position.clone())
        } else {
            None
        },
    }))
}

fn unlink(call: &Call<'_>, arguments: &Value) -> Outcome {
    guard_threads(call, &[argument(arguments, "threadId")])?;
    let thread = pull_requests::thread(call, arguments, unlink_failed())?;
    let states = arguments["states"].as_array().cloned().unwrap_or_default();
    let links = visible(&thread);
    let matching: Vec<(String, String, Value, String)> = links
        .iter()
        .filter_map(|link| {
            let state = link["snapshot"]["state"].as_str()?;
            states.iter().any(|wanted| wanted == state).then(|| {
                let (host, repository) = host_and_repository(link);
                (host, repository, link["number"].clone(), state.to_string())
            })
        })
        .collect();
    for (host, repository, number, _) in &matching {
        let target = json!({"host": host, "repository": repository, "number": number});
        pull_requests::change(call, "unlink", text(&thread, "id"), &target)
            .map_err(|_| unlink_failed())?;
    }
    // Numbers grouped by repository and state keep a large batch's result small.
    let mut groups: Vec<(&str, &str, &str, Vec<&Value>)> = Vec::new();
    for (host, repository, number, state) in &matching {
        match groups
            .iter_mut()
            .find(|group| group.0 == host && group.1 == repository && group.2 == state)
        {
            Some(group) => group.3.push(number),
            None => groups.push((host, repository, state, vec![number])),
        }
    }
    Ok(json!({
        "unlinked": groups
            .iter()
            .map(|(host, repository, state, numbers)| json!({
                "host": host, "repository": repository, "state": state, "numbers": numbers,
            }))
            .collect::<Vec<_>>(),
        "unlinkedCount": matching.len(),
        "remaining": links.len() - matching.len(),
    }))
}

async fn watch(call: &Call<'_>, arguments: &Value, watching: bool) -> Outcome {
    guard_threads(call, &[argument(arguments, "threadId")])?;
    let thread_id = argument(arguments, "threadId")
        .unwrap_or(&call.caller.thread_id)
        .to_string();
    let pulls = chat(call)?.pulls.get().cloned().ok_or_else(list_failed)?;
    let mut target = json!({});
    for key in ["url", "repository", "number", "host"] {
        if !arguments[key].is_null() {
            target[key] = arguments[key].clone();
        }
    }
    let until = arguments["until"].as_str().map(str::to_string);
    let watched = {
        let thread_id = thread_id.clone();
        tokio::task::spawn_blocking(move || {
            pulls.set_watching(&thread_id, &target, watching, until.as_deref())
        })
        .await
        .map_err(|_| list_failed())?
    };
    let mut result = watched.map_err(|error| {
        if error.tag == "PullRequestWatchThreadNotFoundError" {
            not_found(call, &thread_id, &error.message)
        } else {
            tagged(error.tag, &error.message)
        }
    })?;
    let next = if let Some(state) = result["state"].as_str() {
        Some(format!("This PR is already {state}, {ENDED_WATCH}"))
    } else if result["checksState"] == "passing" {
        Some(CHECKS_PASSED.to_string())
    } else {
        result["snoozedUntil"].as_str().map(|until| {
            format!(
                "This thread stays snoozed until {until}, so it is not back in the user's inbox. If you hand the work back, say the thread is snoozed rather than in their inbox."
            )
        })
    };
    if let Some(next) = next {
        result["next"] = json!(next);
    }
    Ok(result)
}

/// The request's identity with what was read about its checks.
fn identified(reference: &Value, url: Value, checks: Value) -> Value {
    json!({
        "host": reference["host"],
        "repository": reference["repository"],
        "number": reference["number"],
        "url": url,
        "checks": checks,
    })
}

async fn checks(call: &Call<'_>, name: &str, arguments: &Value) -> Outcome {
    let rerun = name == "ci_rerun";
    if rerun {
        let own = caller(call)?;
        assert_live(call, &own)?;
    }
    let forge::Located { target, reference } = forge::locate(call, arguments).await?;
    let url = target["url"].clone();
    let mut input = reference.clone();
    if let Some(check) = argument(arguments, "check") {
        input["check"] = json!(check);
    }
    if !rerun {
        input["tailLines"] = json!(arguments["tailLines"].as_u64().unwrap_or(200));
    }
    let state = Arc::clone(call.state);
    let thread_id = call.caller.thread_id.clone();
    let read = tokio::task::spawn_blocking(move || {
        if rerun {
            pr_checks::rerun_checks(&state, Some(&thread_id), &input)
        } else {
            pr_checks::check_logs(&state, &input)
        }
    })
    .await
    .map_err(|_| forge_error(UNREADABLE))?
    .map_err(|error| forge_error(forge::message(&error)))?;
    Ok(identified(&reference, url, read))
}

async fn review(call: &Call<'_>, arguments: &Value) -> Outcome {
    let own = caller(call)?;
    assert_live(call, &own)?;
    if arguments["verdict"] == "approve" && argument(arguments, "expectedHeadSha").is_none() {
        return Err(forge_error(
            "Approving needs expectedHeadSha: the headSha pull_request_read reported for the commits you reviewed.",
        ));
    }
    let forge::Located { target, reference } = forge::locate(call, arguments).await?;
    let url = target["url"].clone();
    let mut input = reference.clone();
    for key in ["verdict", "body", "comments", "expectedHeadSha"] {
        if !arguments[key].is_null() {
            input[key] = arguments[key].clone();
        }
    }
    let state = Arc::clone(call.state);
    tokio::task::spawn_blocking(move || pr_review::submit_review(&state, &input))
        .await
        .map_err(|_| forge_error(UNREADABLE))?
        .map_err(|error| forge_error(forge::message(&error)))?;
    Ok(json!({
        "host": reference["host"],
        "repository": reference["repository"],
        "number": reference["number"],
        "url": url,
    }))
}

pub(super) async fn call(call: &Call<'_>, name: &str, arguments: &Value) -> Outcome {
    match name {
        "pull_request_review" => review(call, arguments).await,
        "list_thread_pull_requests" => list(call, arguments),
        "unlink_pull_requests" => unlink(call, arguments),
        "watch_pull_request" => watch(call, arguments, true).await,
        "unwatch_pull_request" => watch(call, arguments, false).await,
        _ => checks(call, name, arguments).await,
    }
}
