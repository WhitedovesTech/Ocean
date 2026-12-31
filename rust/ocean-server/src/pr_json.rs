//! GitHub's pull request answers in Ocean's shapes (`gitHubPullRequestJson.ts`,
//! `pullRequestChecks.ts`, `changedFileKind.ts`).

use std::{collections::HashMap, sync::LazyLock};

use regex_lite::Regex;
use serde_json::{Map, Value, json};

use crate::answer_shapes;
pub(crate) use crate::issue_json::nodes;

pub(crate) fn trimmed(value: &Value) -> Value {
    match value.as_str().map(str::trim) {
        Some(text) if !text.is_empty() => json!(text),
        _ => Value::Null,
    }
}

fn text(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

fn upper(value: &Value) -> String {
    value.as_str().unwrap_or_default().trim().to_uppercase()
}

/// Copies `key` when the answer has it.
fn carry(into: &mut Value, key: &str, from: &Value) {
    if let Some(value) = from.get(key) {
        into[key] = value.clone();
    }
}

pub(crate) fn actor(raw: &Value) -> Value {
    let Some(login) = text(&raw["login"]) else {
        return Value::Null;
    };
    let mut actor = json!({"login": login, "name": trimmed(&raw["name"]),
                           "avatarUrl": trimmed(&raw["avatarUrl"])});
    if raw["__typename"] == "Bot" {
        actor["isBot"] = json!(true);
    }
    actor
}

pub(crate) fn requested_team(raw: &Value) -> Value {
    match text(&raw["combinedSlug"]) {
        Some(login) => json!({"login": login, "name": trimmed(&raw["teamName"]),
                              "avatarUrl": trimmed(&raw["teamAvatarUrl"])}),
        None => Value::Null,
    }
}

fn commit_actor(raw: &Value) -> Option<Value> {
    let login = text(&raw["user"]["login"]).or_else(|| text(&raw["name"]))?;
    Some(json!({"login": login, "name": trimmed(&raw["name"]),
                "avatarUrl": trimmed(&raw["avatarUrl"])}))
}

pub(crate) fn state_of(raw: &Value) -> &'static str {
    if !trimmed(&raw["mergedAt"]).is_null() {
        return "merged";
    }
    match upper(&raw["state"]).as_str() {
        "MERGED" => "merged",
        "CLOSED" => "closed",
        _ => "open",
    }
}

pub(crate) fn mergeability(value: &Value) -> &'static str {
    match upper(value).as_str() {
        "MERGEABLE" => "mergeable",
        "CONFLICTING" => "conflicting",
        _ => "unknown",
    }
}

fn merge_method(value: &Value) -> Option<&'static str> {
    match upper(value).as_str() {
        "MERGE" => Some("merge"),
        "SQUASH" => Some("squash"),
        "REBASE" => Some("rebase"),
        _ => None,
    }
}

fn auto_merge_fields(raw: &Value, into: &mut Value) {
    if let Some(request) = raw.get("autoMergeRequest") {
        into["autoMergeEnabled"] = json!(!request.is_null() || raw["isInMergeQueue"] == true);
    }
    if let Some(method) = merge_method(&raw["autoMergeRequest"]["mergeMethod"]) {
        into["autoMergeMethod"] = json!(method);
    }
    let entry = &raw["mergeQueueEntry"];
    if raw["isInMergeQueue"] == true && !entry.is_null() {
        let state = entry["state"].as_str().unwrap_or_default();
        into["mergeQueue"] = json!({"state": state.to_lowercase().replace('_', "-"),
                                    "position": entry["position"]});
    }
}

fn review_decision(value: &Value, reviews: &[Value]) -> Value {
    let summarized = match upper(value).as_str() {
        "APPROVED" => Some("approved"),
        "CHANGES_REQUESTED" => Some("changes-requested"),
        "REVIEW_REQUIRED" => Some("review-required"),
        _ => None,
    };
    if matches!(summarized, Some("approved" | "changes-requested")) {
        return json!(summarized);
    }
    let states: Vec<String> = reviews
        .iter()
        .filter(|review| review["isMinimized"] != true)
        .map(|review| upper(&review["state"]))
        .collect();
    if states.iter().any(|state| state == "CHANGES_REQUESTED") {
        return json!("changes-requested");
    }
    if summarized.is_none() && states.iter().any(|state| state == "APPROVED") {
        return json!("approved");
    }
    json!(summarized)
}

pub(crate) fn labels(raw: &[Value]) -> Vec<Value> {
    raw.iter()
        .filter_map(|label| {
            Some(
                json!({"name": text(&label["name"])?, "color": trimmed(&label["color"]),
                        "description": trimmed(&label["description"])}),
            )
        })
        .collect()
}

fn check_status(raw: &Value) -> &'static str {
    let status = upper(&raw["status"]);
    if raw["status"].is_string() && !status.is_empty() && status != "COMPLETED" {
        return "pending";
    }
    let conclusion = if raw["conclusion"].is_null() {
        &raw["state"]
    } else {
        &raw["conclusion"]
    };
    match upper(conclusion).as_str() {
        "SUCCESS" => "success",
        "ACTION_REQUIRED" => "action-required",
        "FAILURE" | "ERROR" | "TIMED_OUT" | "STARTUP_FAILURE" => "failure",
        "CANCELLED" => "cancelled",
        "SKIPPED" => "skipped",
        "PENDING" | "EXPECTED" => "pending",
        _ => "neutral",
    }
}

/// A check run or commit status, flattened as the listing reads them.
pub(crate) fn check_contexts(raw: &[Value]) -> Vec<Value> {
    raw.iter()
        .map(|check| {
            let mut check = check.clone();
            if check["__typename"] == "CheckRun" {
                let run = check["checkSuite"]["workflowRun"].clone();
                check["workflowName"] = run["workflow"]["name"].clone();
                check["workflowRun"] = run;
            }
            check
        })
        .collect()
}

struct CheckEntry {
    check: Value,
    workflow: String,
    /// When it finished; a pending one is newer than anything finished.
    at: Option<String>,
}

fn timestamp(value: &Value) -> Option<String> {
    text(value).filter(|at| at != "0001-01-01T00:00:00Z")
}

fn check_entries(raw: &[Value]) -> Vec<CheckEntry> {
    let lineage = |run: &Value| {
        format!(
            "{} {}",
            run["workflow"]["id"].as_str().unwrap_or_default(),
            run["event"].as_str().unwrap_or_default()
        )
    };
    let mut newest: HashMap<String, i64> = HashMap::new();
    for check in raw {
        let run = &check["workflowRun"];
        if !matches!(
            run["event"].as_str(),
            Some("pull_request" | "pull_request_target")
        ) {
            continue;
        }
        let number = run["runNumber"].as_i64().unwrap_or_default();
        let name = text(&check["name"]).unwrap_or_default();
        for key in [lineage(run), format!("{} {name}", lineage(run))] {
            let held = newest.entry(key).or_insert(number);
            *held = (*held).max(number);
        }
    }
    raw.iter()
        .filter_map(|check| {
            let name = text(&check["name"]).or_else(|| text(&check["context"]))?;
            let status = check_status(check);
            let run = &check["workflowRun"];
            if status == "cancelled" && !run.is_null() {
                let replaced_by = if check["isRequired"] == true {
                    format!("{} {name}", lineage(run))
                } else {
                    lineage(run)
                };
                let number = run["runNumber"].as_i64().unwrap_or_default();
                if number < *newest.get(&replaced_by).unwrap_or(&number) {
                    return None;
                }
            }
            let url = text(&check["detailsUrl"]).or_else(|| text(&check["targetUrl"]));
            let mut found = json!({"name": name, "status": status,
                "description": trimmed(&check["description"]), "url": url});
            if check["isRequired"].is_boolean() {
                found["required"] = check["isRequired"].clone();
            }
            Some(CheckEntry {
                check: found,
                workflow: text(&check["workflowName"]).unwrap_or_default(),
                at: if status == "pending" {
                    Some("9999-12-31T23:59:59Z".into())
                } else {
                    timestamp(&check["completedAt"]).or_else(|| timestamp(&check["startedAt"]))
                },
            })
        })
        .collect()
}

/// The newest of each check, failures first, named by workflow where two share a name.
pub(crate) fn checks(raw: &[Value]) -> Vec<Value> {
    let mut kept: Vec<CheckEntry> = Vec::new();
    for entry in check_entries(raw) {
        let held = kept.iter_mut().find(|held| {
            held.workflow == entry.workflow && held.check["name"] == entry.check["name"]
        });
        match held {
            Some(held) => {
                let newer = match (&entry.at, &held.at) {
                    (None, held) => held.is_none(),
                    (Some(_), None) => true,
                    (Some(at), Some(held)) => at >= held,
                };
                if newer {
                    *held = entry;
                }
            }
            None => kept.push(entry),
        }
    }
    let mut names: HashMap<String, u32> = HashMap::new();
    for entry in &kept {
        *names.entry(entry.check["name"].to_string()).or_default() += 1;
    }
    let mut checks: Vec<Value> = kept
        .into_iter()
        .map(|entry| {
            let mut check = entry.check;
            if !entry.workflow.is_empty() && names[&check["name"].to_string()] > 1 {
                check["name"] = json!(format!(
                    "{} / {}",
                    entry.workflow,
                    check["name"].as_str().unwrap_or_default()
                ));
            }
            check
        })
        .collect();
    checks.sort_by_key(|check| !matches!(check["status"].as_str(), Some("failure" | "cancelled")));
    checks
}

pub(crate) fn rollup_state(raw: &[Value]) -> Value {
    let mut statuses: Vec<String> = checks(raw)
        .iter()
        .filter_map(|check| check["status"].as_str().map(str::to_string))
        .collect();
    statuses.extend(
        raw.iter()
            .filter(|check| {
                trimmed(&check["name"]).is_null() && trimmed(&check["context"]).is_null()
            })
            .map(|check| check_status(check).to_string()),
    );
    let any = |wanted: &[&str]| statuses.iter().any(|s| wanted.contains(&s.as_str()));
    if statuses.is_empty() {
        Value::Null
    } else if any(&["failure", "cancelled"]) {
        json!("failing")
    } else if any(&["pending", "action-required"]) {
        json!("pending")
    } else if any(&["success"]) {
        json!("passing")
    } else {
        Value::Null
    }
}

fn commit_rollups(commits: &Value) -> Vec<Value> {
    nodes(commits)
        .iter()
        .filter_map(|node| text(&node["commit"]["statusCheckRollup"]["state"]))
        .map(|state| json!({"state": state}))
        .collect()
}

pub(crate) fn stack_membership(raw: &Value) -> Option<Value> {
    let (stack, entry) = (&raw["stack"], &raw["stackEntry"]);
    (stack.is_object() && entry.is_object()).then(|| {
        json!({"number": stack["number"], "size": stack["size"],
               "base": stack["baseRefName"], "position": entry["position"]})
    })
}

/// What a listing and a detail both say about a pull request. `requests` are the
/// flattened review requests.
fn list_item(raw: &Value, requests: &[Value], reviews: &[Value], rollup: &[Value]) -> Value {
    let logins: Vec<String> = requests.iter().filter_map(|r| text(&r["login"])).collect();
    let team = requests.iter().any(|request| {
        text(&request["login"]).is_none()
            && (text(&request["slug"]).is_some() || text(&request["name"]).is_some())
    });
    json!({
        "number": raw["number"],
        "title": raw["title"],
        "url": raw["url"],
        "author": actor(&raw["author"]),
        "headBranch": raw["headRefName"],
        "baseBranch": raw["baseRefName"],
        "state": state_of(raw),
        "isDraft": raw["isDraft"].as_bool().unwrap_or(false),
        "mergeability": mergeability(&raw["mergeable"]),
        "reviewDecision": review_decision(&raw["reviewDecision"], reviews),
        "additions": raw["additions"].as_u64().unwrap_or(0),
        "deletions": raw["deletions"].as_u64().unwrap_or(0),
        "createdAt": raw["createdAt"],
        "updatedAt": raw["updatedAt"],
        "reviewRequestLogins": logins,
        "hasTeamReviewRequest": team,
        "labels": labels(&nodes(&raw["labels"])),
        "checksState": rollup_state(rollup),
    })
}

fn verdict_reviews(pr: &Value) -> Vec<Value> {
    let mut reviews = nodes(&pr["latestReviews"]);
    reviews.extend(nodes(&pr["latestOpinionatedReviews"]));
    reviews
}

/// One row of a search or listing, with its repository. `None` for a row that
/// is not a pull request.
pub(crate) fn row(node: &Value) -> Option<(Value, Option<String>)> {
    for key in [
        "id",
        "title",
        "url",
        "headRefName",
        "baseRefName",
        "createdAt",
        "updatedAt",
    ] {
        node.get(key)?.as_str()?;
    }
    node.get("number")?.as_u64()?;
    let requests: Vec<Value> = nodes(&node["reviewRequests"])
        .iter()
        .filter_map(|request| {
            let reviewer = &request["requestedReviewer"];
            match text(&reviewer["login"]) {
                Some(login) => Some(json!({"login": login})),
                None => text(&reviewer["slug"]).map(|slug| json!({"slug": slug})),
            }
        })
        .collect();
    // github.com rows carry the stack and the rollup together: bad ones drop both.
    let dot_com = answer_shapes::fits("PullRequestRowDotCom", node);
    let rollup = if dot_com {
        text(&node["statusCheckRollup"]["state"])
            .map(|state| json!({"state": state}))
            .into_iter()
            .collect()
    } else if answer_shapes::fits("PullRequestRowChecks", node) {
        commit_rollups(&node["commits"])
    } else {
        Vec::new()
    };
    let mut item = list_item(node, &requests, &verdict_reviews(node), &rollup);
    item["nodeId"] = node["id"].clone();
    if dot_com && let Some(stack) = stack_membership(node) {
        item["stack"] = stack;
    }
    Some((item, text(&node["repository"]["nameWithOwner"])))
}

pub(crate) fn next_cursor(page_info: &Value) -> Option<String> {
    (page_info["hasNextPage"] == true)
        .then(|| text(&page_info["endCursor"]))
        .flatten()
}

/// What a change of state answers with.
pub(crate) fn action_summary(pr: &Value) -> Value {
    let mut summary = json!({
        "number": pr["number"],
        "title": pr["title"],
        "url": pr["url"],
        "headBranch": pr["headRefName"],
        "baseBranch": pr["baseRefName"],
        "state": state_of(pr),
        "isDraft": pr["isDraft"],
        "updatedAt": pr["updatedAt"],
        "mergedAt": trimmed(&pr["mergedAt"]),
        "closedAt": trimmed(&pr["closedAt"]),
        "author": actor(&pr["author"]),
        "headSha": pr["headRefOid"],
    });
    auto_merge_fields(pr, &mut summary);
    summary
}

pub(crate) fn summary(pr: &Value) -> Value {
    let mut summary = json!({
        "number": pr["number"],
        "title": pr["title"],
        "url": pr["url"],
        "headBranch": pr["headRefName"],
        "baseBranch": pr["baseRefName"],
        "state": state_of(pr),
        "isDraft": pr["isDraft"],
        "closedAt": trimmed(&pr["closedAt"]),
        "mergedAt": trimmed(&pr["mergedAt"]),
        "updatedAt": pr["updatedAt"],
        "author": actor(&pr["author"]),
        "additions": pr["additions"],
        "deletions": pr["deletions"],
        "changedFiles": pr["changedFiles"],
        "reviewDecision": review_decision(&pr["reviewDecision"], &verdict_reviews(pr)),
        "checksState": rollup_state(&commit_rollups(&pr["commits"])),
        "mergeability": mergeability(&pr["mergeable"]),
    });
    if pr.get("stack").is_some() {
        summary["stack"] = stack_membership(pr).unwrap_or(Value::Null);
    }
    summary
}

pub(crate) fn preview(pr: &Value) -> Value {
    let mut preview = pr.clone();
    preview["author"] = actor(&pr["author"]);
    preview["state"] = json!(state_of(pr));
    preview
}

pub(crate) fn can_write(permission: &Value) -> bool {
    permission.is_null() || matches!(upper(permission).as_str(), "ADMIN" | "MAINTAIN" | "WRITE")
}

fn can_triage(permission: &Value) -> bool {
    upper(permission) == "TRIAGE" || can_write(permission)
}

pub(crate) fn merge_capabilities(repository: &Value) -> Value {
    json!({"merge": repository["mergeCommitAllowed"], "squash": repository["squashMergeAllowed"],
           "rebase": repository["rebaseMergeAllowed"]})
}

pub(crate) fn apply_merge_rules(capabilities: &mut Value, rules: &Value) {
    for rule in nodes(rules) {
        if rule["type"] == "REQUIRED_LINEAR_HISTORY" {
            capabilities["merge"] = json!(false);
        }
        let parameters = &rule["parameters"];
        if parameters["__typename"] != "PullRequestParameters" {
            continue;
        }
        let Some(allowed) = parameters["allowedMergeMethods"].as_array() else {
            continue;
        };
        for (method, name) in [
            ("merge", "MERGE"),
            ("squash", "SQUASH"),
            ("rebase", "REBASE"),
        ] {
            if !allowed.iter().any(|found| found == name) {
                capabilities[method] = json!(false);
            }
        }
    }
}

/// `PullRequestCore` as the detail reads it; `None` when GitHub named no pull request.
pub(crate) fn core(data: &Value) -> Option<Value> {
    let repository = &data["repository"];
    let pr = &repository["pullRequest"];
    if !repository.is_object() || !pr.is_object() {
        return None;
    }
    let rollup = nodes(&pr["commits"])
        .first()
        .map(|node| node["commit"]["statusCheckRollup"].clone())
        .unwrap_or_default();
    let contexts = &rollup["contexts"];
    let reviewers: Vec<Value> = nodes(&pr["reviewRequests"])
        .iter()
        .map(|request| request["requestedReviewer"].clone())
        .filter(|reviewer| !reviewer.is_null())
        .collect();
    let requests: Vec<Value> = reviewers
        .iter()
        .map(|reviewer| {
            let name = reviewer.get("teamName").unwrap_or(&reviewer["name"]);
            json!({"login": reviewer["login"], "slug": reviewer["slug"], "name": name})
        })
        .collect();
    let raw_checks = if rollup.is_object() && rollup.get("contexts").is_none() {
        vec![json!({
            "context": "Overall check status",
            "state": rollup["state"],
            "description": "Individual checks are unavailable with the current GitHub credential.",
            "targetUrl": format!("{}/checks", pr["url"].as_str().unwrap_or_default()),
        })]
    } else {
        check_contexts(&nodes(contexts))
    };
    let mut core = list_item(pr, &requests, &[], &raw_checks);
    if let Some(removal) = nodes(&pr["mergeQueueRemovals"]).last()
        && removal.get("id").is_some()
    {
        core["mergeQueueRemoval"] = json!({"id": removal["id"],
            "removedAt": removal["createdAt"], "reason": trimmed(&removal["reason"])});
    }
    core["reviewRequestTeams"] = reviewers
        .iter()
        .map(requested_team)
        .filter(|team| !team.is_null())
        .collect();
    if pr["isCrossRepository"].is_boolean() {
        core["isCrossRepository"] = pr["isCrossRepository"].clone();
    }
    core["headRepositoryOwner"] = trimmed(&pr["headRepositoryOwner"]["login"]);
    core["headSha"] = trimmed(&pr["headRefOid"]);
    core["body"] = json!(pr["body"].as_str().unwrap_or_default());
    core["changedFiles"] = json!(pr["changedFiles"].as_u64().unwrap_or(0));
    core["mergedAt"] = trimmed(&pr["mergedAt"]);
    core["closedAt"] = trimmed(&pr["closedAt"]);
    core["checks"] = json!(checks(&raw_checks));
    auto_merge_fields(pr, &mut core);
    core["headRepositoryNameWithOwner"] = trimmed(&pr["headRepository"]["nameWithOwner"]);
    core["maintainerCanModify"] = pr["maintainerCanModify"].clone();
    core["canEditMaintainerEdits"] = json!(
        pr["state"] == "OPEN"
            && pr["isCrossRepository"] == true
            && pr["viewerDidAuthor"] == true
            && pr["headRepositoryOwner"]["__typename"] == "User"
            && !pr["headRepository"].is_null()
            && !pr["headRef"].is_null()
    );
    core["mergeCommitSha"] = trimmed(&pr["mergeCommit"]["oid"]);
    core["mergedBy"] = actor(&pr["mergedBy"]);
    let permission = &repository["viewerPermission"];
    core["viewerAccess"] = json!({
        "canWrite": can_write(permission),
        "approvalAdvisory": permission == "READ" || permission == "TRIAGE",
        "canDeleteBranch": pr["headRepository"].get("viewerPermission").is_some_and(can_write)
            && !pr["headRef"].is_null(),
        "canTriage": can_triage(permission),
        "canUpdate": pr["viewerCanUpdate"] != false,
        "didAuthor": pr["viewerDidAuthor"] == true,
        "canMergeNow": matches!(pr["mergeStateStatus"].as_str(), Some("CLEAN" | "HAS_HOOKS" | "UNSTABLE")),
        "mergeCapabilities": merge_capabilities(repository),
        "autoMergeAllowed": repository["autoMergeAllowed"],
    });
    let compare = &pr["baseRef"]["compare"];
    core["comparison"] = if pr["state"] != "OPEN" || !compare.is_object() {
        Value::Null
    } else {
        json!({"behindBy": compare["behindBy"], "viewerCanUpdate": pr["viewerCanUpdateBranch"]})
    };
    core["checksTruncated"] = json!(contexts["pageInfo"]["hasNextPage"] == true);
    Some(core)
}

/// The next page of a head commit's checks: its sha, the checks and the cursor.
pub(crate) fn check_page(data: &Value) -> Option<(Value, Vec<Value>, Option<String>)> {
    let pr = data["repository"]
        .get("pullRequest")
        .filter(|pr| pr.is_object())?;
    let contexts = &pr["commits"]["nodes"][0]["commit"]["statusCheckRollup"]["contexts"];
    Some((
        pr["headRefOid"].clone(),
        check_contexts(&nodes(contexts)),
        next_cursor(&contexts["pageInfo"]),
    ))
}

pub(crate) fn reactions(groups: &Value, viewer: Option<&str>) -> Vec<Value> {
    let viewer = viewer.map(str::to_lowercase);
    let mut reactions = Vec::new();
    for group in groups.as_array().into_iter().flatten() {
        let content = match upper(&group["content"]).as_str() {
            "THUMBS_UP" => "thumbs-up",
            "THUMBS_DOWN" => "thumbs-down",
            "LAUGH" => "laugh",
            "HOORAY" => "hooray",
            "CONFUSED" => "confused",
            "HEART" => "heart",
            "ROCKET" => "rocket",
            "EYES" => "eyes",
            _ => continue,
        };
        let logins: Vec<String> = nodes(&group["named"])
            .iter()
            .filter_map(|node| text(&node["login"]))
            .collect();
        let count = group["reactors"]["totalCount"]
            .as_u64()
            .unwrap_or(0)
            .max(logins.len() as u64);
        if count == 0 {
            continue;
        }
        let actors: Vec<String> = logins
            .into_iter()
            .filter(|login| viewer.as_ref().is_none_or(|v| login.to_lowercase() != *v))
            .collect();
        reactions.push(json!({"content": content, "count": count, "actors": actors,
                              "viewerHasReacted": group["viewerHasReacted"]}));
    }
    reactions
}

/// Whether somebody other than the viewer, who is never named, is behind these totals.
pub(crate) fn has_reactors_to_name(reactions: &Value) -> bool {
    reactions.as_array().into_iter().flatten().any(|reaction| {
        reaction["count"].as_u64().unwrap_or(0) > u64::from(reaction["viewerHasReacted"] == true)
    })
}

/// Conversation comments and reviews, oldest first.
pub(crate) fn remarks(comments: &[Value], reviews: &[Value]) -> Vec<Value> {
    let remark = |raw: &Value, kind: &str, created: Value, state: Value| {
        json!({"id": raw["id"], "kind": kind, "author": actor(&raw["author"]),
               "body": raw["body"].as_str().unwrap_or_default(), "createdAt": created,
               "editedAt": raw["lastEditedAt"], "url": trimmed(&raw["url"]),
               "path": null, "reviewState": state})
    };
    let mut found: Vec<Value> = comments
        .iter()
        .filter(|comment| comment["isMinimized"] != true)
        .map(|comment| {
            remark(
                comment,
                "issue-comment",
                comment["createdAt"].clone(),
                Value::Null,
            )
        })
        .collect();
    found.extend(reviews.iter().filter_map(|review| {
        let submitted = text(&review["submittedAt"])?;
        let state = trimmed(&review["state"]);
        let verdict = matches!(
            state.as_str().map(str::to_uppercase).as_deref(),
            Some("APPROVED" | "CHANGES_REQUESTED" | "DISMISSED")
        );
        let empty = review["body"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .is_empty();
        (review["isMinimized"] != true && !(empty && !verdict))
            .then(|| remark(review, "review", json!(submitted), state))
    }));
    sort_by_created(&mut found);
    found
}

pub(crate) fn sort_by_created(comments: &mut [Value]) {
    comments.sort_by(|a, b| a["createdAt"].as_str().cmp(&b["createdAt"].as_str()));
}

fn thread_comment(comment: &Value, viewer: Option<&str>) -> Value {
    let mut found = json!({"id": comment["id"], "author": actor(&comment["author"]),
        "body": comment["body"], "createdAt": comment["createdAt"],
        "editedAt": comment["lastEditedAt"], "url": trimmed(&comment["url"])});
    if let Some(review) = text(&comment["pullRequestReview"]["url"]) {
        found["reviewUrl"] = json!(review);
    }
    if comment.get("reactionGroups").is_some() {
        found["reactions"] = json!(reactions(&comment["reactionGroups"], viewer));
    }
    found
}

/// A thread's visible comments; `count` covers those on later pages too.
pub(crate) struct Thread {
    pub thread: Value,
    pub count: u64,
    pub next_comments: Option<String>,
}

pub(crate) struct ThreadPage {
    pub threads: Vec<Thread>,
    pub next: Option<String>,
    /// Every comment author, to learn avatars and bots from.
    pub authors: Vec<Value>,
}

pub(crate) fn thread_page(threads: &Value, viewer: Option<&str>) -> ThreadPage {
    let found = nodes(threads);
    let authors = found
        .iter()
        .flat_map(|thread| nodes(&thread["comments"]))
        .map(|comment| comment["author"].clone())
        .collect();
    let entries = found
        .iter()
        .filter_map(|thread| {
            let path = thread["path"].as_str().filter(|path| !path.is_empty())?;
            let id = text(&thread["id"])?;
            let loaded = nodes(&thread["comments"]);
            let visible: Vec<Value> = loaded
                .iter()
                .filter(|comment| comment["isMinimized"] != true)
                .map(|comment| thread_comment(comment, viewer))
                .collect();
            if visible.is_empty() {
                return None;
            }
            let hidden = (loaded.len() - visible.len()) as u64;
            let line = thread["line"].as_u64().filter(|line| *line > 0);
            let side = if upper(&thread["diffSide"]) == "LEFT" {
                "left"
            } else {
                "right"
            };
            Some(Thread {
                count: thread["comments"]["totalCount"]
                    .as_u64()
                    .unwrap_or(0)
                    .saturating_sub(hidden),
                next_comments: next_cursor(&thread["comments"]["pageInfo"]),
                thread: json!({"id": id, "path": path, "line": line, "side": side,
                    "isResolved": thread["isResolved"], "isOutdated": thread["isOutdated"],
                    "comments": visible}),
            })
        })
        .collect();
    ThreadPage {
        threads: entries,
        next: next_cursor(&threads["pageInfo"]),
        authors,
    }
}

/// Avatars and bot logins the answer named.
#[derive(Default)]
pub(crate) struct Actors {
    pub avatars: HashMap<String, String>,
    pub bots: Vec<String>,
}

impl Actors {
    pub fn learn<'a>(&mut self, raws: impl IntoIterator<Item = &'a Value>) {
        for raw in raws {
            let Some(login) = text(&raw["login"]) else {
                continue;
            };
            if let Some(avatar) = text(&raw["avatarUrl"]) {
                self.avatars.insert(login.clone(), avatar);
            }
            if raw["__typename"] == "Bot" && !self.bots.contains(&login) {
                self.bots.push(login);
            }
        }
    }
}

pub(crate) fn dismissals(connection: &Value, into: &mut HashMap<String, String>) {
    for node in nodes(connection) {
        if let (Some(id), Some(message)) =
            (text(&node["review"]["id"]), text(&node["dismissalMessage"]))
        {
            into.insert(id, message);
        }
    }
}

/// A dismissed review with no words of its own says why it was dismissed.
pub(crate) fn review_body(comment: &Value, dismissals: &HashMap<String, String>) -> Value {
    static HIDDEN: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"(?s)<!--.*?-->").ok());
    let body = comment["body"].as_str().unwrap_or_default();
    let dismissed = comment["kind"] == "review" && upper(&comment["reviewState"]) == "DISMISSED";
    let silent = HIDDEN
        .as_ref()
        .is_some_and(|hidden| hidden.replace_all(body, "").trim().is_empty());
    if dismissed
        && silent
        && let Some(message) = comment["id"].as_str().and_then(|id| dismissals.get(id))
    {
        return json!(message);
    }
    json!(body)
}

pub(crate) fn thread_comments(data: &Value) -> (bool, Value) {
    let viewer = text(&data["viewer"]["login"]);
    let thread = if data["node"]["__typename"] == "PullRequestReviewThread" {
        &data["node"]
    } else {
        &Value::Null
    };
    let pull_request = data["repository"]["pullRequest"].get("id");
    let loaded = nodes(&thread["comments"]);
    let visible: Vec<Value> = loaded
        .iter()
        .filter(|comment| comment["isMinimized"] != true)
        .map(|comment| thread_comment(comment, viewer.as_deref()))
        .collect();
    let belongs = pull_request.is_some() && pull_request == thread["pullRequest"].get("id");
    let page = json!({"hiddenCount": loaded.len() - visible.len(), "comments": visible,
                      "nextCursor": next_cursor(&thread["comments"]["pageInfo"])});
    (belongs, page)
}

pub(crate) fn activity_commits(pr: &Value) -> (Vec<Value>, Vec<Value>) {
    let found = nodes(&pr["commits"]);
    let ids = found
        .iter()
        .map(|node| &node["commit"])
        .filter(|commit| commit["parents"]["totalCount"].as_u64().unwrap_or(0) <= 1)
        .map(|commit| commit["id"].clone())
        .collect();
    let commits = found
        .iter()
        .map(|node| {
            let commit = &node["commit"];
            let authors: Vec<Value> = nodes(&commit["authors"])
                .iter()
                .filter_map(commit_actor)
                .collect();
            json!({"oid": commit["oid"], "messageHeadline": commit["messageHeadline"],
                   "committedDate": commit["committedDate"], "authors": authors})
        })
        .collect();
    (commits, ids)
}

/// Line counts per commit, by oid.
pub(crate) fn commit_stats(data: &Value) -> HashMap<String, Map<String, Value>> {
    data["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|commit| commit["__typename"] == "Commit")
        .map(|commit| {
            let count = |key: &str| json!(commit[key].as_i64().unwrap_or(0).max(0));
            let mut stats = Map::from_iter([
                ("additions".to_string(), count("additions")),
                ("deletions".to_string(), count("deletions")),
            ]);
            if !commit["changedFilesIfAvailable"].is_null() {
                stats.insert("changedFiles".into(), count("changedFilesIfAvailable"));
            }
            (
                commit["oid"].as_str().unwrap_or_default().to_string(),
                stats,
            )
        })
        .collect()
}

pub(crate) fn reviewer_candidates(data: &Value, query: Option<&str>) -> Option<Value> {
    let repository = data.get("repository").filter(|r| r.is_object())?;
    let pr = &repository["pullRequest"];
    let author = text(&pr["author"]["login"]);
    // (kind and id, candidate), in the order first named.
    let mut candidates: Vec<(String, Value)> = Vec::new();
    for request in nodes(&pr["reviewRequests"]) {
        let raw = &request["requestedReviewer"];
        let slug = text(&raw["slug"]);
        let Some(id) = slug.clone().or_else(|| text(&raw["login"])) else {
            continue;
        };
        let kind = if slug.is_some() { "team" } else { "user" };
        let login = match &slug {
            Some(_) => text(&raw["combinedSlug"]).unwrap_or_else(|| id.clone()),
            None => id.clone(),
        };
        let name = raw.get("teamName").unwrap_or(&raw["name"]);
        let avatar = raw.get("teamAvatarUrl").unwrap_or(&raw["avatarUrl"]);
        let key = format!("{kind} {id}");
        let candidate = json!({"id": id, "kind": kind, "login": login, "name": trimmed(name),
            "avatarUrl": trimmed(avatar), "isRequested": true});
        match candidates.iter_mut().find(|(found, _)| *found == key) {
            Some(found) => found.1 = candidate,
            None => candidates.push((key, candidate)),
        }
    }
    let mut matches = Vec::new();
    for node in nodes(&repository["assignableUsers"]) {
        let Some(login) = text(&node["login"]) else {
            continue;
        };
        matches.push(login.clone());
        let key = format!("user {login}");
        if Some(&login) == author.as_ref() || candidates.iter().any(|(found, _)| *found == key) {
            continue;
        }
        let candidate = json!({"id": login, "kind": "user", "login": login,
            "name": trimmed(&node["name"]), "avatarUrl": trimmed(&node["avatarUrl"]),
            "isRequested": false});
        candidates.push((key, candidate));
    }
    let searched = query.is_some_and(|query| !query.trim().is_empty());
    let candidates: Vec<Value> = candidates
        .into_iter()
        .map(|(_, candidate)| candidate)
        .filter(|candidate| {
            !searched
                || (candidate["kind"] == "user"
                    && matches
                        .iter()
                        .any(|login| candidate["id"] == login.as_str()))
        })
        .collect();
    Some(json!({"candidates": candidates,
                "truncated": repository["assignableUsers"]["pageInfo"]["hasNextPage"]}))
}

pub(crate) fn label_candidates(data: &Value) -> Option<Value> {
    let repository = data.get("repository").filter(|r| r.is_object())?;
    let mut applied: Vec<String> = Vec::new();
    for label in nodes(&repository["pullRequest"]["labels"]) {
        if let Some(name) = text(&label["name"])
            && !applied.contains(&name)
        {
            applied.push(name);
        }
    }
    let mut listed: Vec<Value> = Vec::new();
    for node in nodes(&repository["labels"]) {
        let Some(name) = text(&node["name"]) else {
            continue;
        };
        let candidate = json!({"name": name, "color": trimmed(&node["color"]),
            "description": trimmed(&node["description"]), "isApplied": applied.contains(&name)});
        match listed
            .iter_mut()
            .find(|found| found["name"] == name.as_str())
        {
            Some(found) => *found = candidate,
            None => listed.push(candidate),
        }
    }
    let mut candidates: Vec<Value> = applied
        .iter()
        .filter(|name| !listed.iter().any(|found| found["name"] == name.as_str()))
        .map(|name| json!({"name": name, "color": null, "description": null, "isApplied": true}))
        .collect();
    candidates.append(&mut listed);
    Some(json!({"candidates": candidates,
                "truncated": repository["labels"]["pageInfo"]["hasNextPage"] == true}))
}

/// A page of filter options and whether the host has more.
pub(crate) type Options = (Vec<Value>, bool);

pub(crate) fn repository_labels(data: &Value) -> Option<Options> {
    let repository = data.get("repository").filter(|r| r.is_object())?;
    let items = nodes(&repository["labels"])
        .iter()
        .filter_map(|node| {
            Some(json!({"name": text(&node["name"])?, "color": trimmed(&node["color"])}))
        })
        .collect();
    Some((
        items,
        repository["labels"]["pageInfo"]["hasNextPage"] == true,
    ))
}

pub(crate) fn repository_authors(data: &Value) -> Option<Options> {
    let repository = data.get("repository").filter(|r| r.is_object())?;
    let items = nodes(&repository["mentionableUsers"])
        .iter()
        .filter_map(|node| {
            Some(
                json!({"login": text(&node["login"])?, "name": trimmed(&node["name"]),
                        "avatarUrl": trimmed(&node["avatarUrl"])}),
            )
        })
        .collect();
    Some((
        items,
        repository["mentionableUsers"]["pageInfo"]["hasNextPage"] == true,
    ))
}

fn reference_candidate(node: &Value) -> Option<Value> {
    let (kind, state) = match node["__typename"].as_str() {
        Some("Issue") => (
            "issue",
            if node["issueState"] == "OPEN" {
                "open"
            } else {
                "closed"
            },
        ),
        Some("PullRequest") => (
            "change-request",
            match node["pullRequestState"].as_str() {
                Some("OPEN") => "open",
                Some("MERGED") => "merged",
                _ => "closed",
            },
        ),
        _ => return None,
    };
    Some(
        json!({"reference": format!("#{}", node["number"]), "kind": kind,
                "number": node["number"], "title": node["title"], "state": state}),
    )
}

pub(crate) fn repository_references(data: &Value) -> Options {
    let exact = data["repository"]
        .get("issueOrPullRequest")
        .filter(|found| !found.is_null())
        .cloned();
    let items = exact
        .into_iter()
        .chain(nodes(&data["search"]))
        .filter_map(|node| reference_candidate(&node))
        .collect();
    (items, data["search"]["pageInfo"]["hasNextPage"] == true)
}

/// What the signed-in account may do, from `ViewerPermissions`.
pub(crate) fn viewer_access(data: &Value) -> Option<Value> {
    let repository = data.get("repository").filter(|r| r.is_object())?;
    let pr = &repository["pullRequest"];
    let permission = &repository["viewerPermission"];
    Some(json!({
        "autoMergeAllowed": repository["autoMergeAllowed"],
        "canWrite": can_write(permission),
        "canDeleteBranch": pr["headRepository"].get("viewerPermission").is_some_and(can_write),
        "canTriage": can_triage(permission),
        "canUpdate": pr["viewerCanUpdate"] != false,
        "didAuthor": pr["viewerDidAuthor"] == true,
        "headSha": pr["headRefOid"],
    }))
}

pub(crate) fn files_viewed_page(data: &Value) -> (Vec<Value>, Option<String>) {
    let files = &data["repository"]["pullRequest"]["files"];
    let found = nodes(files)
        .iter()
        .filter(|node| node["path"].as_str().is_some_and(|path| !path.is_empty()))
        .map(|node| {
            let state = match upper(&node["viewerViewedState"]).as_str() {
                "VIEWED" => "viewed",
                "DISMISSED" => "dismissed",
                _ => "unviewed",
            };
            json!({"path": node["path"], "state": state})
        })
        .collect();
    (found, next_cursor(&files["pageInfo"]))
}

pub(crate) fn file_stats_page(data: &Value) -> (Vec<Value>, Option<String>) {
    let files = &data["repository"]["pullRequest"]["files"];
    let found = nodes(files)
        .into_iter()
        .filter(|node| node["path"].as_str().is_some_and(|path| !path.is_empty()))
        .collect();
    (found, next_cursor(&files["pageInfo"]))
}

/// A REST pull request in the shape the GraphQL head lookup answers with.
pub(crate) fn rest_head_row(pr: &Value) -> Value {
    let state = match pr["state"].as_str() {
        _ if !pr["merged_at"].is_null() => "MERGED",
        Some("open") => "OPEN",
        _ => "CLOSED",
    };
    let head = &pr["head"]["repo"];
    json!({
        "number": pr["number"],
        "title": pr["title"],
        "url": pr["html_url"],
        "baseRefName": pr["base"]["ref"],
        "headRefName": pr["head"]["ref"],
        "headRefOid": pr["head"]["sha"],
        "state": state,
        "isDraft": pr["draft"],
        "mergedAt": pr["merged_at"],
        "closedAt": pr["closed_at"],
        "updatedAt": pr["updated_at"],
        "isCrossRepository": head["full_name"] != pr["base"]["repo"]["full_name"],
        "headRepository": {"name": head["name"], "nameWithOwner": head["full_name"]},
        "headRepositoryOwner": {"login": head["owner"]["login"]},
    })
}

/// The newest stack holding a pull request; `Err` when the answer is not one.
pub(crate) fn stack(raw: &Value) -> Result<Value, ()> {
    let stacks = raw.as_array().ok_or(())?;
    let Some(found) = stacks.first() else {
        return Ok(Value::Null);
    };
    let number = found["number"].as_i64().ok_or(())?;
    let id = match &found["id"] {
        Value::Null => text(&found["node_id"]).unwrap_or_else(|| number.to_string()),
        Value::String(id) => id.clone(),
        id => id.to_string(),
    };
    let url = match text(&found["html_url"]) {
        Some(url) => url,
        None => found["url"].as_str().ok_or(())?.to_string(),
    };
    let base = match &found["base"] {
        Value::String(base) => base.clone(),
        base => base["ref"].as_str().ok_or(())?.to_string(),
    };
    let layers = found["pull_requests"]
        .as_array()
        .ok_or(())?
        .iter()
        .map(|pr| {
            let mut layer = json!({"number": pr["number"].as_i64().ok_or(())?,
                "headBranch": pr["head"]["ref"].as_str().ok_or(())?,
                "state": state_of(&json!({"state": pr["state"], "mergedAt": pr["merged_at"]}))});
            carry(&mut layer, "title", pr);
            if let Some(draft) = pr.get("draft") {
                layer["isDraft"] = draft.clone();
            }
            if let Some(sha) = pr["head"].get("sha") {
                layer["headSha"] = sha.clone();
            }
            Ok(layer)
        })
        .collect::<Result<Vec<Value>, ()>>()?;
    Ok(json!({"id": id, "number": number, "url": url, "base": base, "layers": layers}))
}

/// Sorts a changed file by its path alone.
fn file_kind(path: &str) -> &'static str {
    const GENERATED_FILES: &[&str] = &[
        ".terraform.lock.hcl",
        "bun.lock",
        "bun.lockb",
        "cargo.lock",
        "composer.lock",
        "deno.lock",
        "flake.lock",
        "gemfile.lock",
        "go.sum",
        "go.work.sum",
        "gradle.lockfile",
        "mix.lock",
        "module.bazel.lock",
        "npm-shrinkwrap.json",
        "package-lock.json",
        "package.resolved",
        "packages.lock.json",
        "pdm.lock",
        "pipfile.lock",
        "pixi.lock",
        "pnpm-lock.yaml",
        "podfile.lock",
        "poetry.lock",
        "pubspec.lock",
        "uv.lock",
        "yarn.lock",
    ];
    const MOCK_DIRS: &[&str] = &[
        "__fixtures__",
        "__mocks__",
        "__snapshots__",
        "fakes",
        "fixture",
        "fixtures",
        "mock",
        "mocks",
        "stubs",
        "testdata",
    ];
    const TEST_DIRS: &[&str] = &[
        "__tests__",
        "__test__",
        "cypress",
        "e2e",
        "evals",
        "spec",
        "specs",
        "test",
        "tests",
    ];
    static PATTERNS: LazyLock<Vec<Option<Regex>>> = LazyLock::new(|| {
        [
            r"(?i)(^zz_generated\.|\.generated\.|\.gen\.|\.(g|freezed)\.dart$|\.designer\.cs$|\.g(\.i)?\.cs$|\.pb\.(gw\.)?go$|\.(pb|grpc)\.swift$|\.pb(grpc|enum|json|server)?\.dart$|_pb2(_grpc)?\.pyi?$|_pb\.(js|ts|d\.ts)$|\.pb\.(cc|h)$|\.min\.(js|css)$|\.([cm]?js|jsx|d\.[cm]?ts|css)\.map$)",
            r"(?i)(\.snap$|\.(mocks?|fixtures?|stubs?|fakes?)\.[^.]+$)",
            r"^([Mm]ocks?|[Ff]ixtures?|[Ss]tubs?|[Ff]akes?)([-_.A-Z]|$)",
            r"(?i)(\.(test|spec|e2e|eval|stories)\.[^.]+$|\.(test|spec)-d\.[cm]?[jt]sx?$|\.cy\.[cm]?[jt]sx?$|_(tests?|spec)\.[^.]+$|^test_.+\.py$|^tests\.(py|rs)$|^conftest\.py$|^(vitest|jest)\.setup\.[^.]+$|\.bats$)",
            r"(Tests?|Spec)\.(java|kt|kts|scala|groovy|cs|php|swift|m)$",
            r"(?i)^(test|spec)\.([cm]?[jt]s|[jt]sx)$",
            r"(?i)^(?:readme|changelog|contributing|authors|contributors|license|licence|copying|notice)$|\.(md|mdx|markdown|rst|adoc|txt)$",
            r"^(?:LICEN[SC]E|Licen[sc]e|COPYING)[-_][\w-]+(?:\.\d+)*$",
            r"(?i)^(requirements.*|(dev|test)-requirements|constraints.*|CMakeLists|robots|llms)\.txt$",
            r"(?i)(^|/)requirements/[^/]+\.txt$",
        ]
        .iter()
        .map(|pattern| Regex::new(pattern).ok())
        .collect()
    });
    let is = |index: usize, text: &str| PATTERNS[index].as_ref().is_some_and(|p| p.is_match(text));
    let mut segments: Vec<&str> = path.split('/').collect();
    let name = segments.pop().unwrap_or_default();
    let in_dir = |dirs: &[&str]| segments.iter().any(|s| dirs.contains(&&*s.to_lowercase()));
    if GENERATED_FILES.contains(&&*name.to_lowercase())
        || is(0, name)
        || in_dir(&["__generated__", "_generated", "generated"])
    {
        "generated"
    } else if is(1, name) || is(2, name) || in_dir(MOCK_DIRS) {
        "mocks"
    } else if is(3, name) || is(4, name) || is(5, name) || in_dir(TEST_DIRS) {
        "tests"
    } else if (is(6, name) || is(7, name)) && !is(8, name) && !is(9, path) {
        "docs"
    } else {
        "code"
    }
}

/// Changed lines by kind of file.
pub(crate) fn change_breakdown(files: &[Value]) -> Value {
    let mut breakdown = json!({});
    for kind in ["code", "tests", "mocks", "generated", "docs"] {
        breakdown[kind] = json!({"additions": 0, "deletions": 0});
    }
    for file in files {
        let bucket = &mut breakdown[file_kind(file["path"].as_str().unwrap_or_default())];
        for key in ["additions", "deletions"] {
            bucket[key] =
                json!(bucket[key].as_u64().unwrap_or(0) + file[key].as_u64().unwrap_or(0));
        }
    }
    breakdown
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn files_sort_by_what_their_path_says() {
        let kinds = [
            "Cargo.lock",
            "src/__mocks__/a.ts",
            "src/a.test.ts",
            "README",
            "requirements/base.txt",
            "src/Latest.java",
        ]
        .map(file_kind);
        assert_eq!(
            kinds,
            ["generated", "mocks", "tests", "docs", "code", "code"]
        );
    }

    #[test]
    fn a_newer_run_replaces_a_cancelled_one() {
        let run = |number: i64, conclusion: &str| {
            json!({"name": "build", "status": "COMPLETED", "conclusion": conclusion,
                   "completedAt": format!("2026-01-0{number}T00:00:00Z"),
                   "workflowName": "CI",
                   "workflowRun": {"event": "pull_request", "runNumber": number, "workflow": {"id": "W"}}})
        };
        let found = checks(&[run(2, "SUCCESS"), run(1, "CANCELLED")]);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0]["status"], "success");
    }

    #[test]
    fn opinionated_approval_survives_a_later_comment() {
        let pr = json!({
            "id": "PR_1",
            "number": 7,
            "title": "Bot approved then commented",
            "url": "https://github.com/acme/app/pull/7",
            "headRefName": "feature",
            "baseRefName": "main",
            "createdAt": "2026-01-01T00:00:00Z",
            "updatedAt": "2026-01-02T00:00:00Z",
            "state": "OPEN",
            "isDraft": false,
            "mergeable": "MERGEABLE",
            "reviewDecision": null,
            "additions": 1,
            "deletions": 0,
            "changedFiles": 1,
            "latestReviews": { "nodes": [{ "state": "COMMENTED", "isMinimized": false, "author": { "login": "bot" } }] },
            "latestOpinionatedReviews": { "nodes": [{ "state": "APPROVED", "isMinimized": false }] },
            "reviewRequests": { "nodes": [] },
            "labels": { "nodes": [] },
            "commits": { "nodes": [] },
        });
        let (listed, _) = row(&pr).expect("row parses");
        assert_eq!(listed["reviewDecision"], "approved");
        assert_eq!(summary(&pr)["reviewDecision"], "approved");
    }
}
