//! Pull request and issue links of a thread, and the watches on pull requests.
//! Only GitHub pull requests: other hosts spell their keys differently and are
//! refused.

use serde_json::{Map, Value, json};

use crate::{
    Emitter, Env, PendingEffect, Refusal, State, emit::Meta, not_supported, pull_wake, rejected,
    rules::*,
};

const GITHUB: &str = "github.com";
pub(crate) const WATCH_MOVED: &str = "The pull request watch ended, its thread settled or a push replaced its head while it was read.";

/// Commands this module decides.
pub(crate) fn handles(command_type: &str) -> bool {
    matches!(
        command_type,
        "thread.pull-request.link"
            | "thread.pull-request.unlink"
            | "thread.pull-request-link.sync"
            | "thread.issue.link"
            | "thread.issue.unlink"
            | "thread.pull-request.watch"
            | "thread.pull-request-watch.sync"
            | "thread.pull-request-watch.checks-reopen"
            | "thread.pull-request.sync"
            | "thread.title.regeneration.complete"
    )
}

/// The pull request a link or command names.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Key {
    repository: String,
    number: i64,
}

fn other_host() -> Refusal {
    not_supported("pull requests of hosts other than GitHub")
}

fn key_of(record: &Value) -> Result<Key, Refusal> {
    let host = opt_text(record, "authority").unwrap_or_else(|| text(record, "host"));
    if !host.trim().eq_ignore_ascii_case(GITHUB) {
        return Err(other_host());
    }
    if let Some(url) = opt_text(record, "url") {
        github_url(url)?;
    }
    Ok(Key {
        repository: text(record, "repository").trim().to_lowercase(),
        number: int(record, "number"),
    })
}

/// The `owner/repository` and number of a GitHub pull request address.
fn github_url(url: &str) -> Result<(String, Option<i64>), Refusal> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .ok_or_else(other_host)?;
    let mut parts = rest.split(['/', '?', '#']);
    if !parts
        .next()
        .is_some_and(|host| host.eq_ignore_ascii_case(GITHUB))
    {
        return Err(other_host());
    }
    let owner = parts.next().unwrap_or_default();
    let name = parts.next().unwrap_or_default();
    let number = (parts.next() == Some("pull"))
        .then(|| parts.next().and_then(|part| part.parse().ok()))
        .flatten();
    Ok((format!("{owner}/{name}").to_lowercase(), number))
}

/// The key of the single link older threads stored.
fn legacy_key(linked: &Value) -> Result<Key, Refusal> {
    let (repository, number) = github_url(text(linked, "url"))?;
    if repository != text(linked, "repository").trim().to_lowercase()
        || number != Some(int(linked, "number"))
    {
        return Err(not_supported(
            "a linked pull request its address does not name",
        ));
    }
    Ok(Key {
        repository,
        number: int(linked, "number"),
    })
}

fn link_of(key: &Key, fields: Value) -> Value {
    let mut link = json!({ "host": GITHUB, "repository": key.repository, "number": key.number });
    extend(&mut link, fields);
    link
}

fn extend(record: &mut Value, fields: Value) {
    if let (Some(target), Value::Object(fields)) = (record.as_object_mut(), fields) {
        target.extend(fields);
    }
}

fn remove(record: &mut Value, keys: &[&str]) {
    if let Some(record) = record.as_object_mut() {
        for key in keys {
            record.remove(*key);
        }
    }
}

/// `threadPullRequestsOf`, with every link's key.
fn links_of(thread: &Value) -> Result<Vec<(Key, Value)>, Refusal> {
    if let Some(links) = thread.get("pullRequests").and_then(Value::as_array) {
        return links
            .iter()
            .map(|link| Ok((key_of(link)?, link.clone())))
            .collect();
    }
    if !set(thread, "linkedPullRequest") {
        return Ok(Vec::new());
    }
    let linked = &thread["linkedPullRequest"];
    let key = legacy_key(linked)?;
    let link = link_of(
        &key,
        json!({
            "url": linked["url"],
            "source": "manual",
            "linkedAt": "1970-01-01T00:00:00.000Z",
            "snapshot": null,
            "stack": null,
        }),
    );
    Ok(vec![(key, link)])
}

pub(crate) fn visible(link: &Value) -> bool {
    text(link, "source") != "stack-dismissed"
}

/// Keeps the watch a link holds, or remembers the one that ended.
pub(crate) fn with_watch(link: &Value, watch: Option<Value>) -> Value {
    let ended = link
        .get("watch")
        .or_else(|| link.get("endedWatch"))
        .cloned();
    let mut link = link.clone();
    remove(&mut link, &["watch", "endedWatch"]);
    if let Some(watch) = watch {
        link["watch"] = watch;
    } else if let Some(ended) = ended {
        link["endedWatch"] = ended;
    }
    link
}

/// Several stored spellings of one pull request become the one that is kept.
/// Returns where it stands.
fn fold_duplicates(links: &mut Vec<(Key, Value)>, at: usize) -> usize {
    let key = links[at].0.clone();
    let group: Vec<usize> = std::iter::once(at)
        .chain((0..links.len()).filter(|index| *index != at && links[*index].0 == key))
        .collect();
    if group.len() == 1 {
        return at;
    }
    let kept = group
        .iter()
        .map(|index| &links[*index].1)
        .find(|link| visible(link))
        .unwrap_or(&links[at].1)
        .clone();
    let survivor = if kept.get("watch").is_some() {
        kept
    } else {
        match group.iter().find_map(|index| links[*index].1.get("watch")) {
            Some(watch) => with_watch(&kept, Some(watch.clone())),
            None => kept,
        }
    };
    links[at].1 = survivor;
    let mut index = 0;
    let mut position = at;
    links.retain(|_| {
        let keep = index == at || !group.contains(&index);
        if !keep && index < at {
            position -= 1;
        }
        index += 1;
        keep
    });
    position
}

fn with_until(mut watch: Value, until: Option<&str>) -> Value {
    let Some(until) = until else { return watch };
    if until == opt_text(&watch, "until").unwrap_or("checks") {
        return watch;
    }
    if until == "merged" {
        watch["until"] = json!(until);
    } else {
        remove(&mut watch, &["until"]);
    }
    watch
}

/// A new watch, which does not repeat what the last one already told.
fn new_watch(command: &Value, link: &Value, started_at: &str) -> Value {
    let ended = link.get("endedWatch");
    let mut watch = json!({
        "startedAt": started_at,
        "headSha": null,
        "failedChecks": [],
        "passed": false,
        "passedChecks": [],
        "conflicting": false,
    });
    let copy = |watch: &mut Value, keys: &[&str]| {
        for key in keys {
            if let Some(value) = ended.and_then(|ended| ended.get(*key)) {
                watch[*key] = value.clone();
            }
        }
    };
    copy(
        &mut watch,
        &[
            "headSha",
            "failedChecks",
            "passed",
            "passedChecks",
            "conflicting",
            "rebaseRequired",
            "awaitingBaseline",
            "owedChecks",
            "awaitingApproval",
            "approvalAnnounced",
            "checksAwaitedSince",
        ],
    );
    if ended.is_none() {
        watch["awaitingBaseline"] = json!("all");
    }
    let pending = command
        .get("checksPending")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| {
            link["snapshot"]["checksState"] == json!("pending")
                || ended.is_some_and(|ended| ended["checksPending"] == json!(true))
        });
    if pending {
        watch["checksPending"] = json!(true);
    }
    extend(
        &mut watch,
        json!({ "remarksThrough": started_at, "remarkIds": [], "wakes": 0 }),
    );
    watch
}

fn synced_watch(existing: &Value, command: &Value) -> Option<Value> {
    if command["watch"].is_null() {
        return None;
    }
    // Only the agent sets `until`, so a read in flight keeps what the watch has.
    let mut watch = with_until(
        command["watch"].clone(),
        Some(opt_text(existing, "until").unwrap_or("checks")),
    );
    // A push cleared the answer while this read was in flight.
    if command.get("checksPendingBefore").is_some() && existing.get("checksPending").is_none() {
        remove(&mut watch, &["checksPending"]);
    }
    Some(watch)
}

fn payloads(links: Vec<(Key, Value)>) -> Value {
    Value::Array(links.into_iter().map(|(_, link)| link).collect())
}

/// `thread.pull-request.link`, `unlink` and `link.sync`. `None` when the thread
/// is left as it was.
fn change_links(
    thread: &Value,
    command: &Value,
    command_type: &str,
    now: &str,
) -> Result<Option<Value>, Refusal> {
    let key = key_of(&json!({
        "host": command["host"],
        "repository": command["repository"],
        "number": command["number"],
    }))?;
    let mut links = links_of(thread)?;
    let at = links.iter().position(|(other, _)| *other == key);
    match command_type {
        "thread.pull-request.link" => {
            let source = text(command, "source");
            let url = text(command, "url");
            github_url(url)?;
            let existing = at.map(|at| links[at].1.clone());
            let undismisses = existing.as_ref().is_some_and(|link| !visible(link))
                && !matches!(source, "stack" | "stack-dismissed");
            if existing.is_some() && !undismisses {
                return Ok(None);
            }
            // A synced link carries the host's address, whose key can differ.
            if existing.is_none()
                && links
                    .iter()
                    .any(|(_, link)| visible(link) && text(link, "url") == url)
            {
                return Ok(None);
            }
            let mut link = match existing {
                Some(mut link) => {
                    extend(
                        &mut link,
                        json!({ "source": source, "linkedAt": now, "url": url }),
                    );
                    link
                }
                None => link_of(
                    &key,
                    json!({
                        "url": url,
                        "source": source,
                        "linkedAt": now,
                        "snapshot": null,
                        "stack": null,
                    }),
                ),
            };
            if let Some(web) = command.get("repositoryWebUrl") {
                link["repositoryWebUrl"] = web.clone();
            }
            // A link hides the branch pull request, so the first one keeps it.
            let mut kept = Vec::new();
            if set(thread, "branchPullRequest") && !links.iter().any(|(_, link)| visible(link)) {
                let branch = &thread["branchPullRequest"];
                let branch_key = legacy_key(branch)?;
                let keeps = source == "manual"
                    || (source == "created" && branch_key.repository != key.repository);
                if keeps
                    && branch_key != key
                    && !links.iter().any(|(other, _)| *other == branch_key)
                {
                    let record = link_of(
                        &branch_key,
                        json!({
                            "url": branch["url"],
                            "source": "manual",
                            "linkedAt": now,
                            "snapshot": null,
                            "stack": null,
                        }),
                    );
                    kept.push((branch_key, record));
                }
            }
            links.retain(|(other, _)| *other != key);
            kept.append(&mut links);
            kept.push((key, link));
            links = kept;
        }
        "thread.pull-request.unlink" => {
            let Some(at) = at else { return Ok(None) };
            let at = fold_duplicates(&mut links, at);
            // The tombstone keeps discovery from bringing the link back.
            let mut link = with_watch(&links[at].1, None);
            extend(
                &mut link,
                json!({ "source": "stack-dismissed", "snapshot": null, "stack": null }),
            );
            remove(&mut link, &["reviewTarget"]);
            links[at].1 = link;
        }
        _ => {
            let Some(at) = at else { return Ok(None) };
            let at = fold_duplicates(&mut links, at);
            let link = &mut links[at].1;
            extend(
                link,
                json!({
                    "host": GITHUB,
                    "repository": key.repository,
                    "snapshot": command["snapshot"],
                    "stack": command["stack"],
                }),
            );
            if let Some(url) = command.get("url") {
                link["url"] = url.clone();
            }
        }
    }
    let mut linked = Value::Null;
    if set(thread, "linkedPullRequest") {
        let legacy = legacy_key(&thread["linkedPullRequest"])?;
        if links
            .iter()
            .any(|(other, link)| visible(link) && *other == legacy)
        {
            linked = thread["linkedPullRequest"].clone();
        }
    }
    let mut updated = thread.clone();
    updated["pullRequests"] = payloads(links);
    updated["linkedPullRequest"] = linked;
    if command_type != "thread.pull-request-link.sync" {
        updated["updatedAt"] = json!(now);
    }
    Ok(Some(updated))
}

/// `thread.pull-request.watch` and `watch.sync`.
fn change_watch(
    thread: &Value,
    command: &Value,
    command_type: &str,
    now: &str,
) -> Result<Option<Value>, Refusal> {
    let key = key_of(&json!({
        "host": command["host"],
        "repository": command["repository"],
        "number": command["number"],
    }))?;
    let asked = command_type == "thread.pull-request.watch";
    let watching = command["watching"] == json!(true);
    let mut links = links_of(thread)?;
    let matches = |(other, link): &(Key, Value)| *other == key && visible(link);
    let dismissed = links
        .iter()
        .find(|(other, _)| *other == key)
        .map(|(_, link)| link.clone());
    if asked
        && watching
        && let Some(expected) = command.get("expectedEndedWatch")
        && let Some((_, current)) = links.iter().find(|entry| matches(entry))
        && current.get("watch").is_none()
        && current["endedWatch"]["startedAt"] != *expected
    {
        return Ok(None);
    }
    let mut added = false;
    if asked
        && watching
        && let Some(given) = command.get("link")
        && !links.iter().any(matches)
    {
        let url = text(given, "url");
        github_url(url)?;
        let mut link = link_of(
            &key,
            json!({
                "url": url,
                "source": given["source"],
                "linkedAt": now,
                "snapshot": null,
                "stack": null,
            }),
        );
        let web = given.get("repositoryWebUrl").or_else(|| {
            dismissed
                .as_ref()
                .and_then(|link| link.get("repositoryWebUrl"))
        });
        if let Some(web) = web {
            link["repositoryWebUrl"] = web.clone();
        }
        if let Some(ended) = dismissed.as_ref().and_then(|link| link.get("endedWatch")) {
            link["endedWatch"] = ended.clone();
        }
        links.retain(|(other, _)| *other != key);
        links.push((key.clone(), link));
        added = true;
    }
    let Some(at) = links.iter().position(matches) else {
        return Ok(None);
    };
    let existing = links[at].1.clone();
    let current = existing.get("watch").cloned();
    let (watch, changed) = if !asked {
        match &current {
            Some(current) if current["startedAt"] == command["startedAt"] => {
                (synced_watch(current, command), true)
            }
            _ => (current.clone(), false),
        }
    } else if !watching {
        (None, current.is_some())
    } else {
        let base = current
            .clone()
            .unwrap_or_else(|| new_watch(command, &existing, now));
        let watch = with_until(base, opt_text(command, "until"));
        let changed = current.as_ref() != Some(&watch);
        (Some(watch), changed)
    };
    if !changed && !added {
        return Ok(None);
    }
    let mut kept = existing;
    if !asked
        && watch.is_none()
        && let Some(ended) = command.get("endedWatch")
    {
        kept["watch"] = ended.clone();
    }
    links[at].1 = with_watch(&kept, watch);
    let mut updated = thread.clone();
    updated["pullRequests"] = payloads(links);
    if asked {
        updated["updatedAt"] = json!(now);
    }
    Ok(Some(updated))
}

/// A push or a CI rerun means the old answer on checks no longer holds.
fn reopen_checks(thread: &Value, command: &Value, now: &str) -> Result<Option<Value>, Refusal> {
    let after_push = command["afterPush"] == json!(true);
    let mut changed = false;
    let mut links = links_of(thread)?;
    for (_, link) in &mut links {
        let Some(watch) = link.get_mut("watch") else {
            continue;
        };
        if !after_push && watch.get("checksPending").is_none() {
            continue;
        }
        changed = true;
        remove(watch, &["checksPending"]);
        if after_push {
            watch["pushedAt"] = json!(now);
        }
    }
    if !changed {
        return Ok(None);
    }
    let mut updated = thread.clone();
    updated["pullRequests"] = payloads(links);
    Ok(Some(updated))
}

fn issue_key(issue: &Value) -> [String; 4] {
    let part = |key: &str| text(issue, key).trim().to_lowercase();
    [
        text(issue, "tracker").to_string(),
        part("host"),
        part("scope"),
        part("key"),
    ]
}

fn change_issues(thread: &Value, command: &Value, command_type: &str, now: &str) -> Option<Value> {
    let mut issues = thread["issues"].as_array().cloned().unwrap_or_default();
    let key = issue_key(command);
    let existing = issues.iter().any(|issue| issue_key(issue) == key);
    if command_type == "thread.issue.unlink" {
        if !existing {
            return None;
        }
        issues.retain(|issue| issue_key(issue) != key);
    } else {
        if existing {
            return None;
        }
        let mut issue = Map::new();
        issue.insert("tracker".into(), command["tracker"].clone());
        issue.insert(
            "host".into(),
            json!(text(command, "host").trim().to_lowercase()),
        );
        issue.insert("scope".into(), json!(text(command, "scope").trim()));
        issue.insert("key".into(), json!(text(command, "key").trim()));
        for field in ["projectId", "url", "displayKey", "title", "source"] {
            issue.insert(field.into(), command[field].clone());
        }
        issue.insert("linkedAt".into(), json!(now));
        issues.push(Value::Object(issue));
    }
    let mut updated = thread.clone();
    updated["issues"] = Value::Array(issues);
    updated["updatedAt"] = json!(now);
    Some(updated)
}

/// What discovery found for the thread's branch.
fn discovered(thread: &Value, command: &Value, now: &str) -> Result<Value, Refusal> {
    let mut updated = thread.clone();
    updated["branchPullRequest"] = command["branchPullRequest"].clone();
    let Some(linked) = command.get("linkedPullRequest") else {
        return Ok(updated);
    };
    let legacy = |record: &Value| -> Result<Option<Key>, Refusal> {
        if record.is_null() {
            return Ok(None);
        }
        legacy_key(record).map(Some)
    };
    let old = legacy(&thread["linkedPullRequest"])?;
    let new = legacy(linked)?;
    let mut links = links_of(thread)?;
    let previous = links
        .iter()
        .find(|(key, _)| Some(key) == new.as_ref())
        .map(|(_, link)| link.clone());
    links.retain(|(key, _)| Some(key) != old.as_ref() && Some(key) != new.as_ref());
    if let Some(key) = new {
        let mut link = link_of(
            &key,
            json!({
                "url": linked["url"],
                "source": "manual",
                "linkedAt": now,
                "snapshot": null,
                "stack": null,
            }),
        );
        for field in ["repositoryWebUrl", "endedWatch"] {
            if let Some(value) = previous.as_ref().and_then(|link| link.get(field)) {
                link[field] = value.clone();
            }
        }
        let watch = previous
            .as_ref()
            .and_then(|link| link.get("watch"))
            .cloned();
        let link = with_watch(&link, watch);
        links.push((key, link));
    }
    updated["linkedPullRequest"] = linked.clone();
    updated["pullRequests"] = payloads(links);
    Ok(updated)
}

fn title_regenerated(thread: &Value, command: &Value, now: &str) -> Value {
    let mut updated = thread.clone();
    if thread["titleRegeneration"]["requestId"] != command["requestId"] {
        return updated;
    }
    if let Some(title) = command.get("title") {
        updated["title"] = title.clone();
        updated["titleRenamed"] = json!(false);
    } else if thread["titleRenamed"] != json!(true) {
        updated["titleRenamed"] = json!(false);
    }
    if let Some(outcome) = command.get("outcome") {
        let mut last = outcome.clone();
        extend(
            &mut last,
            json!({ "requestId": command["requestId"], "completedAt": now }),
        );
        updated["lastTitleRegeneration"] = last;
    }
    updated["titleRegeneration"] = Value::Null;
    updated["updatedAt"] = json!(now);
    updated
}

fn stored_thread(state: &dyn State, thread_id: &str) -> Result<Value, Refusal> {
    let thread = state.thread(thread_id)?.ok_or_else(|| {
        rejected(format!(
            "No orchestration projection exists for thread {thread_id}."
        ))
    })?;
    if set(&thread, "deletedAt") {
        return Err(rejected(format!("Thread {thread_id} is deleted.")));
    }
    Ok(thread)
}

fn settled(thread: &Value) -> bool {
    text(thread, "settledOverride") == "settled" || set(thread, "settledAt")
}

/// Only an active thread of its own may start watching.
fn check_watch(state: &dyn State, thread: &Value, command: &Value) -> Result<(), Refusal> {
    let thread_id = text(thread, "id");
    let subagent = text(&thread["lineage"], "relationshipToParent") == "subagent";
    if subagent && text(thread, "creationSource") == "provider" {
        return Err(rejected(
            "This subagent is run by its provider and cannot take messages. Message the parent thread instead.",
        ));
    }
    if settled(thread) || set(thread, "archivedAt") {
        return Err(rejected(format!(
            "Thread {thread_id} is settled or archived and cannot watch pull requests."
        )));
    }
    if subagent {
        return Err(rejected(format!(
            "Thread {thread_id} is a subagent; its parent thread watches pull requests."
        )));
    }
    // An agent's watch can race the Stop of the run it was started from.
    if command["link"]["source"] == json!("agent") {
        let runs = state.rows(thread_id, crate::state::Table::Runs)?;
        if let Some(run) = latest_executed_run(&runs)
            && stop_reached_run(state, thread_id, text(run, "id"))?
        {
            return Err(rejected(format!("Thread {thread_id} was stopped.")));
        }
    }
    Ok(())
}

/// What discovery read must still be what the thread is.
fn check_discovery(state: &dyn State, thread: &Value, command: &Value) -> Result<(), Refusal> {
    let thread_id = text(thread, "id");
    if set(thread, "archivedAt") {
        return Err(rejected(format!("Thread {thread_id} is archived.")));
    }
    let expected = &command["expected"];
    let same = |key: &str| {
        thread.get(key).unwrap_or(&Value::Null) == expected.get(key).unwrap_or(&Value::Null)
    };
    let project_id = text(command, "projectId");
    let replaced = command.get("linkedPullRequest").is_some()
        && state.latest_sequence(thread_id)? > int(command, "snapshotSequence");
    if state.live_project_root(project_id)?.as_deref() != expected["workspaceRoot"].as_str()
        || replaced
        || text(thread, "projectId") != project_id
        || !same("branch")
        || !same("worktreePath")
        || !same("linkedPullRequest")
        || !same("branchPullRequest")
    {
        return Err(rejected(format!(
            "Thread {thread_id} changed before pull request discovery."
        )));
    }
    Ok(())
}

/// The watches a read reports on: the command's own and the ones beside it.
fn check_read(thread: &Value, command: &Value) -> Result<Vec<Value>, Refusal> {
    let mut entries = vec![command.clone()];
    for other in command["others"].as_array().into_iter().flatten() {
        let mut entry = other.clone();
        entry["type"] = command["type"].clone();
        entry["commandId"] = command["commandId"].clone();
        entry["threadId"] = command["threadId"].clone();
        entries.push(entry);
    }
    let links = links_of(thread)?;
    for entry in &entries {
        let key = key_of(&json!({
            "host": entry["host"],
            "repository": entry["repository"],
            "number": entry["number"],
        }))?;
        let watch = links
            .iter()
            .find(|(other, link)| *other == key && visible(link))
            .and_then(|(_, link)| link.get("watch"));
        let started = watch.is_some_and(|watch| watch["startedAt"] == entry["startedAt"]);
        let pushed = !entry["watch"].is_null()
            && entry.get("pushedAtBefore") != watch.and_then(|watch| watch.get("pushedAt"));
        if !started || pushed {
            return Err(rejected(WATCH_MOVED));
        }
    }
    Ok(entries)
}

/// The link a change to one pull request reports.
fn link_event(
    env: &mut Env<'_>,
    emit: &mut Emitter,
    thread: &Value,
    command: &Value,
) -> Result<(), Refusal> {
    let key = key_of(&json!({
        "host": command["host"],
        "repository": command["repository"],
        "number": command["number"],
    }))?;
    if let Some((_, link)) = links_of(thread)?
        .into_iter()
        .find(|(other, _)| *other == key)
    {
        emit.event(
            env,
            "thread.pull-request-link-updated",
            text(thread, "id"),
            Meta::provider(text(thread, "providerInstanceId")),
            link,
        );
    }
    Ok(())
}

fn thread_event(env: &mut Env<'_>, emit: &mut Emitter, event_type: &str, thread: Value) {
    let thread_id = text(&thread, "id").to_string();
    let provider = text(&thread, "providerInstanceId").to_string();
    emit.event(
        env,
        event_type,
        &thread_id,
        Meta::provider(&provider),
        thread,
    );
}

pub(crate) fn decide(
    state: &dyn State,
    command: &Value,
    command_type: &str,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    let thread_id = text(command, "threadId");
    let thread = stored_thread(state, thread_id)?;
    let now = env.now_iso();
    match command_type {
        "thread.pull-request.link" | "thread.pull-request.unlink" => {
            let updated = change_links(&thread, command, command_type, &now)?;
            // A link that is already there is still reported.
            thread_event(
                env,
                emit,
                "thread.pull-request-synced",
                updated.unwrap_or(thread),
            );
        }
        "thread.pull-request-link.sync" => {
            if let Some(updated) = change_links(&thread, command, command_type, &now)? {
                link_event(env, emit, &updated, command)?;
            }
        }
        "thread.issue.link" | "thread.issue.unlink" => {
            let updated = change_issues(&thread, command, command_type, &now);
            thread_event(env, emit, "thread.issue-synced", updated.unwrap_or(thread));
        }
        "thread.pull-request.watch" => {
            if command["watching"] == json!(true) {
                check_watch(state, &thread, command)?;
            }
            if let Some(updated) = change_watch(&thread, command, command_type, &now)? {
                thread_event(env, emit, "thread.pull-request-synced", updated);
            }
        }
        "thread.pull-request-watch.sync" => {
            let entries = check_read(&thread, command)?;
            let wake = pull_wake::message(&thread, command, &entries)?;
            // The message is added to the thread as these changes leave it.
            let mut current = thread;
            for entry in &entries {
                if let Some(updated) = change_watch(&current, entry, command_type, &now)? {
                    link_event(env, emit, &updated, entry)?;
                    current = updated;
                }
            }
            if let Some(message) = wake {
                pull_wake::send(state, &message, current, env, emit)?;
            }
        }
        "thread.pull-request-watch.checks-reopen" => {
            if let Some(updated) = reopen_checks(&thread, command, &now)? {
                thread_event(env, emit, "thread.pull-request-synced", updated);
            }
        }
        "thread.pull-request.sync" => {
            check_discovery(state, &thread, command)?;
            let updated = discovered(&thread, command, &now)?;
            thread_event(env, emit, "thread.pull-request-synced", updated);
        }
        _ => {
            let updated = title_regenerated(&thread, command, &now);
            let title = (updated["title"] != thread["title"]).then(|| updated["title"].clone());
            thread_event(env, emit, "thread.metadata-updated", updated);
            if let Some(title) = title {
                let command_id = emit.command_id().to_string();
                emit.push_effect(PendingEffect {
                    effect_id: format!("effect:{command_id}:provider-session.apply-thread-title"),
                    command_id,
                    thread_id: thread_id.to_string(),
                    effect_type: "provider-session.apply-thread-title".to_string(),
                    payload: json!({
                        "type": "provider-session.apply-thread-title",
                        "title": title,
                    }),
                    available_at: None,
                });
            }
        }
    }
    Ok(())
}
