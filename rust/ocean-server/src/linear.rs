//! Browsing Linear (`LinearApi.ts`, `LinearIssueTracker.ts`). A scope is a team
//! key and an issue key its identifier.

use std::{
    sync::LazyLock,
    thread,
    time::{SystemTime, UNIX_EPOCH},
};

use regex_lite::Regex;
use serde_json::{Map, Value, json};

use crate::{
    answer_shapes, linear_queries as queries,
    state::AppState,
    tracker::{self, Failure, Probe, Read},
};

pub(crate) mod write;

const COMMENTS_PAGE: u64 = 50;
const CLOSED_TYPES: [&str; 3] = ["completed", "canceled", "duplicate"];
/// The order Linear lists a workflow in.
const STATE_ORDER: [&str; 7] = [
    "triage",
    "backlog",
    "unstarted",
    "started",
    "completed",
    "canceled",
    "duplicate",
];
/// Linear takes the emoji on a write and may answer with its short name.
const REACTIONS: [(&str, &str, &str); 8] = [
    ("thumbs-up", "👍", "+1"),
    ("thumbs-down", "👎", "-1"),
    ("laugh", "😄", "smile"),
    ("hooray", "🎉", "tada"),
    ("confused", "😕", "confused"),
    ("heart", "❤️", "heart"),
    ("rocket", "🚀", "rocket"),
    ("eyes", "👀", "eyes"),
];

fn address() -> String {
    std::env::var("OCEAN_LINEAR_API_URL")
        .unwrap_or_else(|_| "https://api.linear.app/graphql".into())
}

/// Linear's reset headers are epoch milliseconds.
fn reset_at(value: Option<&str>) -> Option<i64> {
    let at: i64 = value?.trim().parse().ok()?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_millis();
    (u128::try_from(at).ok()? > now).then_some(at)
}

/// Sends one operation with `token`, and reads Linear's refusals.
fn call(token: &str, (name, document): (&str, &str), variables: Value) -> Read<Value> {
    let body =
        json!({"query": document, "operationName": name, "variables": variables}).to_string();
    let headers = [
        (
            "accept",
            "application/graphql-response+json, application/json",
        ),
        ("authorization", token),
        ("content-type", "application/json"),
    ];
    let answer = tracker::send_linear("POST", &address(), &headers, Some(body.as_bytes()))
        .ok_or_else(|| Failure::failed("Linear could not be reached."))?;
    let status = answer.status;
    let mut body = answer.json().unwrap_or_default();
    let errors = body["errors"].as_array().cloned().unwrap_or_default();
    let coded = |code: &str| {
        errors
            .iter()
            .any(|error| error["extensions"]["code"] == code)
    };
    if status == 429 || coded("RATELIMITED") {
        let reset = answer
            .header("x-ratelimit-requests-reset")
            .or_else(|| answer.header("x-ratelimit-complexity-reset"));
        let mut failure = Failure::new("rate-limited", "Linear's rate limit was reached.");
        failure.retry_at = reset_at(reset);
        return Err(failure);
    }
    if status == 401 || status == 403 || coded("AUTHENTICATION_ERROR") {
        return Err(Failure::unauthenticated("Linear rejected the API key."));
    }
    if let Some(first) = errors.first() {
        let said = first["message"].as_str().unwrap_or_default().trim();
        return Err(Failure::failed(if said.is_empty() {
            "Linear refused the request."
        } else {
            said
        }));
    }
    if !(200..300).contains(&status) {
        let detail = format!("Linear returned HTTP {status} with an unexpected body.");
        return Err(Failure::failed(detail));
    }
    let data = body["data"].take();
    if !answer_shapes::fits(name, &data) {
        return Err(Failure::failed("Linear returned an unexpected body."));
    }
    Ok(data)
}

/// The saved key, for a request about a connected account.
fn token(state: &AppState, account: Option<&str>) -> Read<String> {
    tracker::stored(state, "linear", account)?
        .map(|credential| credential.token)
        .ok_or_else(|| Failure::unauthenticated("Linear is not connected on this server."))
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn nodes(connection: &Value) -> &[Value] {
    connection["nodes"].as_array().map_or(&[], Vec::as_slice)
}

fn next_cursor(connection: &Value) -> Value {
    let page = &connection["pageInfo"];
    if page["hasNextPage"] == true {
        page["endCursor"].clone()
    } else {
        Value::Null
    }
}

/// How a person shows in a picker and an event.
fn user_name(user: &Value) -> String {
    ["displayName", "name", "email", "id"]
        .iter()
        .find_map(|key| user[*key].as_str())
        .unwrap_or_default()
        .to_string()
}

fn actor(user: &Value) -> Value {
    let login = match text(&user["displayName"]) {
        "" => text(&user["id"]),
        handle => handle,
    };
    json!({"login": login, "name": user["name"], "avatarUrl": user["avatarUrl"]})
}

/// The person, else the integration that acted.
fn actor_of(user: &Value, bot: &Value) -> Value {
    if !user.is_null() {
        return actor(user);
    }
    let Some(name) = bot["userDisplayName"]
        .as_str()
        .or_else(|| bot["name"].as_str())
        .filter(|name| !name.is_empty())
    else {
        return Value::Null;
    };
    let login = bot["name"].as_str().unwrap_or(name);
    json!({"isBot": true, "login": login, "name": name, "avatarUrl": bot["avatarUrl"]})
}

fn closed(state: &Value) -> bool {
    CLOSED_TYPES.contains(&text(&state["type"]))
}

fn state_of(state: &Value) -> Value {
    if closed(state) {
        json!({"category": "closed", "name": state["name"], "closeReason": state["type"]})
    } else {
        json!({"category": "open", "name": state["name"]})
    }
}

fn summary(issue: &Value, comments: usize) -> Value {
    let closed_at = [&issue["completedAt"], &issue["canceledAt"]]
        .into_iter()
        .find(|at| !at.is_null())
        .cloned()
        .unwrap_or_default();
    let assignees: Vec<Value> = Some(&issue["assignee"])
        .filter(|user| !user.is_null())
        .map(actor)
        .into_iter()
        .collect();
    let labels: Vec<Value> = nodes(&issue["labels"])
        .iter()
        .map(|label| json!({"name": label["name"], "color": label["color"]}))
        .collect();
    json!({
        "key": issue["identifier"],
        "displayKey": issue["identifier"],
        "title": issue["title"],
        "url": issue["url"],
        "author": actor_of(&issue["creator"], &issue["botActor"]),
        "state": state_of(&issue["state"]),
        "createdAt": issue["createdAt"],
        "updatedAt": issue["updatedAt"],
        "closedAt": closed_at,
        "assignees": assignees,
        "labels": labels,
        "commentCount": comments,
    })
}

fn content_of(emoji: &Value) -> Option<&'static str> {
    REACTIONS
        .iter()
        .find(|(_, symbol, name)| emoji == symbol || emoji == name)
        .map(|(content, _, _)| *content)
}

fn reactions(list: &Value, viewer: &Value) -> Vec<Value> {
    let mut grouped: Vec<Value> = Vec::new();
    for reaction in list.as_array().into_iter().flatten() {
        let Some(content) = content_of(&reaction["emoji"]) else {
            continue;
        };
        let user = &reaction["user"];
        let mine = !user.is_null() && user["id"] == *viewer;
        let at = grouped
            .iter()
            .position(|group| group["content"] == content)
            .unwrap_or_else(|| {
                grouped.push(json!({"content": content, "count": 0, "actors": [],
                                    "viewerHasReacted": false}));
                grouped.len() - 1
            });
        let group = &mut grouped[at];
        group["count"] = json!(group["count"].as_u64().unwrap_or(0) + 1);
        if mine {
            group["viewerHasReacted"] = json!(true);
        } else if !user.is_null()
            && let Some(actors) = group["actors"].as_array_mut()
        {
            actors.push(json!(user_name(user)));
        }
    }
    grouped
}

fn comment(comment: &Value, viewer: &Value) -> Value {
    json!({
        "id": comment["id"],
        "author": actor_of(&comment["user"], &comment["botActor"]),
        "body": comment["body"],
        "createdAt": comment["createdAt"],
        "url": comment["url"],
        "reactions": reactions(&comment["reactions"], viewer),
    })
}

fn events(history: &[Value]) -> Vec<Value> {
    let mut events = Vec::new();
    for entry in history {
        let by = actor_of(&entry["actor"], &entry["botActor"]);
        let mut add = |kind: &str, detail: Value, suffix: String| {
            events.push(
                json!({"id": format!("{}:{suffix}", text(&entry["id"])), "kind": kind,
                "actor": by, "createdAt": entry["createdAt"], "detail": detail}),
            );
        };
        let (from, to) = (&entry["fromState"], &entry["toState"]);
        if !to.is_null() && to["id"] != from["id"] {
            let was = !from.is_null() && closed(from);
            let kind = match (closed(to), was) {
                (true, false) => "closed",
                (false, true) => "reopened",
                _ => "state-changed",
            };
            add(kind, to["name"].clone(), "state".into());
        }
        for (field, kind, mark) in [
            ("addedLabels", "labeled", '+'),
            ("removedLabels", "unlabeled", '-'),
        ] {
            for label in entry[field].as_array().into_iter().flatten() {
                let suffix = format!("label{mark}{}", text(&label["id"]));
                add(kind, label["name"].clone(), suffix);
            }
        }
        let (from, to) = (&entry["fromAssignee"], &entry["toAssignee"]);
        if !from.is_null() && from["id"] != to["id"] {
            add("unassigned", json!(user_name(from)), "unassigned".into());
        }
        if !to.is_null() && to["id"] != from["id"] {
            add("assigned", json!(user_name(to)), "assigned".into());
        }
        if !entry["toTitle"].is_null() && entry["toTitle"] != entry["fromTitle"] {
            add("renamed", entry["toTitle"].clone(), "title".into());
        }
    }
    events
}

static PULL_REQUEST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^https://(?:github\.com/([^/]+/[^/]+)/pull|gitlab\.com/(.+?)/-/merge_requests)/(\d+)/?(?:[?#]|$)",
    )
    .unwrap_or_else(|error| unreachable!("{error}"))
});

/// Linear's integrations record change requests as attachments.
fn linked(attachments: &[Value]) -> Vec<Value> {
    let mut seen = Vec::new();
    let mut linked = Vec::new();
    for attachment in attachments {
        let url = text(&attachment["url"]);
        let Some(found) = PULL_REQUEST.captures(url) else {
            continue;
        };
        if seen.contains(&url) {
            continue;
        }
        seen.push(url);
        let repository = found.get(1).or_else(|| found.get(2)).map(|m| m.as_str());
        let Ok(number) = found[3].parse::<u64>() else {
            continue;
        };
        let title = match text(&attachment["title"]).trim() {
            "" => url,
            title => title,
        };
        let status = &attachment["metadata"]["status"];
        let state = match status.as_str() {
            Some("merged") => "merged",
            Some("closed") => "closed",
            _ => "open",
        };
        let draft = status == "draft" || attachment["metadata"]["draft"] == true;
        linked.push(
            json!({"repository": repository, "number": number, "title": title,
            "url": url, "state": state, "isDraft": draft, "closesIssue": false}),
        );
    }
    linked
}

/// `ENG-123`, or none for anything that is not a Linear identifier.
fn identifier(key: &str) -> Option<String> {
    let key = key.trim();
    let (team, number) = key.split_once('-')?;
    let fine = team.starts_with(|c: char| c.is_ascii_alphabetic())
        && team.bytes().all(|b| b.is_ascii_alphanumeric())
        && number.starts_with(|c: char| matches!(c, '1'..='9'))
        && number.bytes().all(|b| b.is_ascii_digit());
    fine.then(|| key.to_ascii_uppercase())
}

fn not_found() -> Failure {
    Failure::new(
        "not-found",
        "Linear has no issue by that identifier, or this account cannot see it.",
    )
}

pub(crate) fn probe(token: &str) -> Read<Probe> {
    let data = call(token, queries::OCEAN_VIEWER, json!({}))?;
    Ok(Probe {
        account: user_name(&data["viewer"]),
        workspace: data["organization"]["urlKey"].as_str().map(str::to_string),
        scopes: nodes(&data["teams"])
            .iter()
            .map(|team| json!({"key": team["key"], "name": team["name"]}))
            .collect(),
    })
}

/// The handle involvement filters compare against.
pub(crate) fn viewer(state: &AppState, account: Option<&str>) -> Read<String> {
    let data = call(&token(state, account)?, queries::OCEAN_VIEWER, json!({}))?;
    Ok(text(&actor(&data["viewer"])["login"]).to_string())
}

/// A search term naming an issue number of `team`: `ENG-12`, `#12` or `12`.
fn number_of(query: &str, team: &str) -> Option<u64> {
    let query = query.trim();
    let digits = match query.split_once('-') {
        Some((prefix, digits)) if prefix.eq_ignore_ascii_case(team) => digits,
        Some(_) => return None,
        None => query.strip_prefix('#').unwrap_or(query),
    };
    let fine = !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit());
    digits.parse().ok().filter(|_| fine)
}

pub(crate) fn list(
    state: &AppState,
    account: Option<&str>,
    payload: &Value,
    scope: &str,
    viewer: Option<&str>,
    cursor: Option<&str>,
    limit: u64,
) -> Read<(Vec<Value>, Option<String>)> {
    let team = scope.trim().to_uppercase();
    let mut filter = Map::new();
    filter.insert("team".into(), json!({"key": {"eq": team}}));
    if let Some(viewer) = viewer {
        let named = json!({"displayName": {"eq": viewer}});
        let (field, value) = match payload["involvement"].as_str() {
            Some("assigned") => ("assignee", named),
            Some("authored") => ("creator", named),
            _ => ("subscribers", json!({ "some": named })),
        };
        filter.insert(field.into(), value);
    }
    match payload["state"].as_str() {
        Some("all") => {}
        Some("closed") => {
            filter.insert("state".into(), json!({"type": {"in": CLOSED_TYPES}}));
        }
        _ => {
            filter.insert("state".into(), json!({"type": {"nin": CLOSED_TYPES}}));
        }
    }
    let mut clauses = Vec::new();
    if let Some(assignee) = payload["assignee"].as_str() {
        clauses.push(json!({"assignee": {"displayName": {"eq": assignee}}}));
    }
    for label in payload["labels"].as_array().into_iter().flatten() {
        clauses.push(json!({"labels": {"some": {"name": {"eq": label}}}}));
    }
    if !clauses.is_empty() {
        filter.insert("and".into(), json!(clauses));
    }
    if let Some(query) = payload["query"].as_str() {
        let mut any = vec![
            json!({"title": {"containsIgnoreCase": query}}),
            json!({"description": {"containsIgnoreCase": query}}),
        ];
        if let Some(number) = number_of(query, &team) {
            any.push(json!({"number": {"eq": number}}));
        }
        filter.insert("or".into(), json!(any));
    }
    let order = if payload["sort"] == "created" {
        "createdAt"
    } else {
        "updatedAt"
    };
    let variables = json!({"first": limit, "after": cursor, "filter": filter, "orderBy": order});
    let data = call(&token(state, account)?, queries::OCEAN_ISSUES, variables)?;
    let issues = &data["issues"];
    Ok((
        nodes(issues)
            .iter()
            .map(|issue| summary(issue, 0))
            .collect(),
        next_cursor(issues).as_str().map(str::to_string),
    ))
}

fn read_issue(token: &str, identifier: &str, comments: u64) -> Read<Value> {
    let variables = json!({"id": identifier, "comments": comments});
    match call(token, queries::OCEAN_ISSUE, variables) {
        Ok(mut data) => Ok(data["issue"].take()),
        // Linear answers an unknown identifier with an error, not with null.
        Err(failure)
            if failure.reason == "failed"
                && failure.detail.to_lowercase().contains("not found") =>
        {
            Err(not_found())
        }
        Err(failure) => Err(failure),
    }
}

pub(crate) fn detail(state: &AppState, account: Option<&str>, key: &str) -> Read<Value> {
    let identifier = identifier(key).ok_or_else(not_found)?;
    let token = token(state, account)?;
    let (issue, me) = thread::scope(|threads| {
        let me = threads.spawn(|| call(&token, queries::OCEAN_VIEWER, json!({})));
        let issue = read_issue(&token, &identifier, COMMENTS_PAGE);
        (issue, me.join().ok().and_then(Result::ok))
    });
    let issue = issue?;
    let me = me.map_or(Value::Null, |mut data| data["viewer"].take());
    let id = &me["id"];
    let mut states: Vec<&Value> = nodes(&issue["team"]["states"]).iter().collect();
    states.sort_by(|a, b| {
        let rank = |state: &Value| {
            let order = STATE_ORDER.iter().position(|kind| state["type"] == *kind);
            order.map_or(-1, |at| at as i64)
        };
        let position = |state: &Value| state["position"].as_f64().unwrap_or(0.0);
        rank(a)
            .cmp(&rank(b))
            .then(position(a).total_cmp(&position(b)))
    });
    let comments = nodes(&issue["comments"]);
    let mut detail = summary(&issue, comments.len());
    // Label edits replace the whole set, so the detail carries every label.
    detail["labels"] = nodes(&issue["allLabels"])
        .iter()
        .map(|label| json!({"name": label["name"], "color": label["color"]}))
        .collect();
    let viewer = if me.is_null() {
        Value::Null
    } else {
        actor(&me)["login"].clone()
    };
    for (name, value) in [
        ("body", json!(text(&issue["description"]))),
        ("viewer", viewer),
        (
            "viewerPermissions",
            json!({"setState": true, "comment": true, "edit": true, "labels": true,
                   "assignees": true}),
        ),
        (
            "states",
            states.into_iter().map(state_of).collect::<Value>(),
        ),
        ("reactions", json!(reactions(&issue["reactions"], id))),
        (
            "comments",
            comments.iter().map(|c| comment(c, id)).collect::<Value>(),
        ),
        ("commentsCursor", next_cursor(&issue["comments"])),
        ("events", json!(events(nodes(&issue["history"])))),
        (
            "linkedPullRequests",
            json!(linked(nodes(&issue["attachments"]))),
        ),
    ] {
        detail[name] = value;
    }
    Ok(detail)
}

pub(crate) fn comments(
    state: &AppState,
    account: Option<&str>,
    key: &str,
    cursor: &str,
) -> Read<Value> {
    let identifier = identifier(key).ok_or_else(not_found)?;
    let token = token(state, account)?;
    let variables = json!({"id": identifier, "first": COMMENTS_PAGE, "after": cursor});
    let data = call(&token, queries::OCEAN_COMMENTS, variables)?;
    if data["issue"].is_null() {
        return Err(Failure::new("not-found", "This issue no longer exists."));
    }
    let page = &data["issue"]["comments"];
    let reacted = nodes(page)
        .iter()
        .any(|c| c["reactions"].as_array().is_some_and(|r| !r.is_empty()));
    let viewer = reacted
        .then(|| call(&token, queries::OCEAN_VIEWER, json!({})).ok())
        .flatten()
        .map_or(Value::Null, |mut data| data["viewer"]["id"].take());
    Ok(json!({
        "comments": nodes(page).iter().map(|c| comment(c, &viewer)).collect::<Vec<_>>(),
        "nextCursor": next_cursor(page),
    }))
}

/// A team with the workspace-wide labels its issues may also carry.
fn team(state: &AppState, account: Option<&str>, scope: &str) -> Read<(Value, Vec<Value>, bool)> {
    let variables = json!({"key": scope.trim().to_uppercase()});
    let mut data = call(&token(state, account)?, queries::OCEAN_TEAM, variables)?;
    let team = data["teams"]["nodes"].get_mut(0).map(Value::take);
    let Some(team) = team else {
        let detail = format!("No Linear team has the key \"{scope}\".");
        return Err(Failure::failed(detail));
    };
    let truncated = [
        &team["states"],
        &team["labels"],
        &team["members"],
        &data["issueLabels"],
    ]
    .iter()
    .any(|connection| connection["pageInfo"]["hasNextPage"] == true);
    let labels = nodes(&team["labels"])
        .iter()
        .chain(nodes(&data["issueLabels"]))
        .cloned()
        .collect();
    Ok((team, labels, truncated))
}

/// Linear sends a template's data as a JSON string, and has sent an object.
fn template_data(written: &Value) -> Value {
    let data = match written {
        Value::String(text) => serde_json::from_str(text).unwrap_or_default(),
        other => other.clone(),
    };
    static SHAPE: LazyLock<Value> = LazyLock::new(|| {
        let words = json!(["u", "s", null]);
        json!({"title?": words, "description?": "*", "descriptionData?": "*",
               "labelIds?": ["u", ["a", "s"], null], "assigneeId?": words})
    });
    if answer_shapes::matches(&SHAPE, &data) {
        data
    } else {
        json!({})
    }
}

pub(crate) fn templates(state: &AppState, account: Option<&str>, scope: &str) -> Read<Value> {
    let (team, labels, _) = team(state, account, scope)?;
    let mut templates = Vec::new();
    let mut external = Vec::new();
    for template in nodes(&team["templates"]) {
        if template["type"] != "issue" {
            continue;
        }
        let data = template_data(&template["templateData"]);
        let about = text(&template["description"]);
        let body = template["content"]
            .as_str()
            .or_else(|| data["description"].as_str());
        // Form fields or rich text cannot be held by the composer.
        if template["hasFormFields"] == true
            || (body.is_none() && !data["descriptionData"].is_null())
        {
            let Ok(mut url) = url::Url::parse("https://linear.app/team/") else {
                continue;
            };
            if let Ok(mut path) = url.path_segments_mut() {
                path.pop_if_empty().push(text(&team["key"])).push("new");
            }
            url.query_pairs_mut()
                .append_pair("template", text(&template["id"]));
            external.push(json!({"name": template["name"], "about": about, "url": url.as_str()}));
            continue;
        }
        let named: Vec<&Value> = data["labelIds"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|id| labels.iter().find(|label| label["id"] == *id))
            .map(|label| &label["name"])
            .collect();
        let assignees: Vec<&str> = data["assigneeId"]
            .as_str()
            .filter(|id| !id.is_empty())
            .into_iter()
            .collect();
        templates.push(
            json!({"key": template["id"], "name": template["name"], "about": about,
            "title": text(&data["title"]), "body": body.unwrap_or_default(),
            "labels": named, "assignees": assignees}),
        );
    }
    Ok(
        json!({"templates": templates, "externalTemplates": external,
              "blankIssuesEnabled": true}),
    )
}

pub(crate) fn candidates(state: &AppState, account: Option<&str>, scope: &str) -> Read<Value> {
    let (team, labels, truncated) = team(state, account, scope)?;
    let labels: Vec<Value> = labels
        .iter()
        .map(|label| {
            json!({"name": label["name"], "color": label["color"],
                   "description": label["description"]})
        })
        .collect();
    let assignees: Vec<Value> = nodes(&team["members"])
        .iter()
        .map(|user| {
            let mut person = actor(user);
            person["id"] = user["id"].clone();
            person
        })
        .collect();
    Ok(json!({"labels": labels, "assignees": assignees, "truncated": truncated}))
}
