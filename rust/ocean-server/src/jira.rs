//! Browsing Jira Cloud (`JiraApi.ts`, `JiraIssueTracker.ts`). A scope is a
//! project key and an issue key its own.

use std::{
    sync::LazyLock,
    thread,
    time::{SystemTime, UNIX_EPOCH},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use url::{Url, form_urlencoded};

use crate::{
    adf, answer_shapes,
    state::AppState,
    time,
    tracker::{self, Credential, Failure, Probe, Read},
};

pub(crate) mod write;

const COMMENTS_PAGE: u64 = 50;
const PAGE: u64 = 100;
/// Pages read of a list that only feeds a picker.
const MAX_PAGES: u64 = 5;
const ISSUE_FIELDS: [&str; 9] = [
    "summary",
    "status",
    "project",
    "reporter",
    "assignee",
    "labels",
    "created",
    "updated",
    "resolutiondate",
];

/// The answers asked for, as `JiraApi.ts` declares them.
static SHAPES: LazyLock<Value> = LazyLock::new(|| {
    let text = json!(["u", "s", null]);
    let user = json!({"accountId": "s", "displayName?": text, "emailAddress?": text,
        "accountType?": text, "avatarUrls?": ["u", ["m", "s"], null]});
    let status = json!({"name": "s", "statusCategory?": ["u", {"key": "s"}, null]});
    let someone = json!(["u", user, null]);
    let project = json!({"key": "s", "projectTypeKey?": "s"});
    let history = json!({"id": "s", "author?": someone, "created": "s",
        "items": ["a", {"field": "s", "fromString?": text, "toString?": text}]});
    let issue = json!({"id": "s", "key": "s",
        "fields": {"summary": "s", "status": status, "project?": project,
            "reporter?": someone, "assignee?": someone,
            "labels?": ["u", ["a", "s"], null], "created": "s", "updated": "s",
            "resolutiondate?": text, "description?": "*"},
        "transitions?": ["a", {"id": "s", "name": "s", "to": status}],
        "changelog?": {"histories": ["a", history]}});
    let comment = json!({"id": "s", "author?": someone, "body?": "*", "created": "s",
        "jsdPublic?": ["u", "b", null]});
    json!({
        "user": user,
        "users": ["a", user],
        "projects": {"values": ["a", {"key": "s", "name": "s"}]},
        "search": {"issues": ["a", issue], "nextPageToken?": text},
        "issue": issue,
        "comments": {"comments": ["a", comment], "total": "n"},
        "permissions": {"permissions": ["m", {"havePermission": "b"}]},
        "labels": {"values": ["a", "s"]},
        "issueProject": {"fields": {"project?": project}},
        "issueTypes": {"issueTypes": ["a", {"id": "s", "name": "s", "subtask?": "b"}]},
        "created": {"key": "s"},
        "any": "*",
    })
});

struct Site {
    origin: String,
    authorization: String,
}

/// `acme`, `acme.atlassian.net` or any page of the site, as the origin requests
/// go to. HTTPS only: the email and token ride on every request.
fn origin_of(site: &str) -> Option<String> {
    let trimmed = site.trim();
    let bare = !trimmed.is_empty()
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-');
    let named = if bare {
        format!("{trimmed}.atlassian.net")
    } else {
        trimmed.to_string()
    };
    let addressed = if named.contains("://") {
        named
    } else {
        format!("https://{named}")
    };
    let url = Url::parse(&addressed).ok()?;
    (url.scheme() == "https" && url.host_str().is_some_and(|host| host.contains('.')))
        .then(|| url.origin().ascii_serialization())
}

fn site_of(credential: &Credential) -> Read<Site> {
    let origin = origin_of(credential.field("site")).ok_or_else(|| {
        Failure::unauthenticated("Enter the Jira site as yourteam.atlassian.net.")
    })?;
    let email = credential.field("email").trim();
    if email.is_empty() {
        return Err(Failure::unauthenticated("Enter the Jira account's email."));
    }
    let pair = STANDARD.encode(format!("{email}:{}", credential.token));
    Ok(Site {
        origin,
        authorization: format!("Basic {pair}"),
    })
}

fn connected(state: &AppState, account: Option<&str>) -> Read<Site> {
    let credential = tracker::stored(state, "jira", account)?
        .ok_or_else(|| Failure::unauthenticated("Jira is not connected on this server."))?;
    site_of(&credential)
}

/// The words of a refusal, which Jira writes for people.
fn said(body: &[u8]) -> Option<String> {
    static SHAPE: LazyLock<Value> = LazyLock::new(|| {
        let text = json!(["u", "s", null]);
        json!({"errorMessages?": ["u", ["a", "s"], null],
               "errors?": ["u", ["m", "s"], null], "message?": text})
    });
    let body: Value = serde_json::from_slice(body).ok()?;
    if !answer_shapes::matches(&SHAPE, &body) {
        return None;
    }
    let listed = body["errorMessages"].as_array().into_iter().flatten();
    let by_field = body["errors"]
        .as_object()
        .into_iter()
        .flat_map(|errors| errors.values());
    listed
        .chain(by_field)
        .chain([&body["message"]])
        .filter_map(Value::as_str)
        .map(str::trim)
        .find(|message| !message.is_empty())
        .map(str::to_string)
}

impl Site {
    fn send(
        &self,
        shape: &str,
        method: &str,
        path: &str,
        query: &[(&str, String)],
        body: Option<&Value>,
    ) -> Read<Value> {
        let mut url = format!("{}{path}", self.origin);
        if !query.is_empty() {
            let mut pairs = form_urlencoded::Serializer::new(String::new());
            pairs.extend_pairs(query.iter().map(|(key, value)| (*key, value.as_str())));
            url.push('?');
            url.push_str(&pairs.finish());
        }
        let body = body.map(|body| body.to_string().into_bytes());
        let mut headers = vec![
            ("accept", "application/json"),
            ("authorization", self.authorization.as_str()),
        ];
        if body.is_some() {
            headers.push(("content-type", "application/json"));
        }
        let answer = tracker::send(method, &url, &headers, body.as_deref())
            .ok_or_else(|| Failure::failed("Jira could not be reached."))?;
        let status = answer.status;
        if !(200..300).contains(&status) {
            let words = said(&answer.body);
            return Err(match status {
                429 => {
                    let mut failure =
                        Failure::new("rate-limited", "Jira's rate limit was reached.");
                    let wait = answer.header("retry-after").map(str::trim);
                    failure.retry_at = wait
                        .filter(|value| value.bytes().all(|b| b.is_ascii_digit()))
                        .and_then(|value| value.parse::<i64>().ok())
                        .and_then(|seconds| {
                            let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
                            seconds
                                .checked_mul(1000)?
                                .checked_add(i64::try_from(now.as_millis()).ok()?)
                        });
                    failure
                }
                401 => Failure::unauthenticated("Jira rejected the email or API token."),
                404 => Failure::new(
                    "not-found",
                    words.unwrap_or_else(|| "Jira has nothing at that address.".into()),
                ),
                403 => Failure::failed(
                    words.unwrap_or_else(|| "This Jira account is not allowed to do that.".into()),
                ),
                _ => Failure::failed(
                    words.unwrap_or_else(|| format!("Jira returned HTTP {status}.")),
                ),
            });
        }
        // A write answers 204 with no body.
        if status == 204 && shape == "any" {
            return Ok(Value::Null);
        }
        answer
            .json()
            .filter(|data| answer_shapes::matches(&SHAPES[shape], data))
            .ok_or_else(|| Failure::failed("Jira returned an unexpected body."))
    }

    fn get(&self, shape: &str, path: &str, query: &[(&str, String)]) -> Read<Value> {
        self.send(shape, "GET", path, query, None)
    }

    /// Reads `startAt` pages until Jira has no more or the cap is reached. A
    /// `filtered` endpoint drops entries after paging, so only an empty page
    /// ends it. Also says whether it was cut short.
    fn paged(
        &self,
        filtered: bool,
        read: impl Fn(u64) -> Read<Vec<Value>>,
    ) -> Read<(Vec<Value>, bool)> {
        let mut items = Vec::new();
        for page in 0..MAX_PAGES {
            let batch = read(page * PAGE)?;
            let done = if filtered {
                batch.is_empty()
            } else {
                (batch.len() as u64) < PAGE
            };
            items.extend(batch);
            if done {
                return Ok((items, false));
            }
        }
        Ok((items, true))
    }

    fn myself(&self) -> Read<Value> {
        self.get("user", "/rest/api/3/myself", &[])
    }

    fn search_users(&self, query: &str) -> Read<Vec<Value>> {
        let pairs = [("query", query.to_string()), ("maxResults", "20".into())];
        let users = self.get("users", "/rest/api/3/user/search", &pairs)?;
        Ok(users.as_array().cloned().unwrap_or_default())
    }

    /// Those the project can assign, or the ones `filter` names among them.
    /// Jira drops users after paging, so a short page is not the last.
    fn assignable(&self, project: &str, filter: Option<(&str, &str)>) -> Read<(Vec<Value>, bool)> {
        self.paged(true, |start| {
            let mut pairs = vec![
                ("project", project.to_string()),
                ("startAt", start.to_string()),
                ("maxResults", PAGE.to_string()),
            ];
            if let Some((name, value)) = filter {
                pairs.push((name, value.to_string()));
            }
            let users = self.get("users", "/rest/api/3/user/assignable/search", &pairs)?;
            Ok(array(&users).to_vec())
        })
    }

    /// With the description, the moves the account may make, and the history.
    fn issue(&self, key: &str) -> Read<Value> {
        let mut fields = ISSUE_FIELDS.join(",");
        fields.push_str(",description");
        let query = [
            ("fields", fields),
            ("expand", "transitions,changelog".into()),
        ];
        self.get("issue", &format!("/rest/api/3/issue/{key}"), &query)
    }

    fn comments(&self, key: &str, start: u64) -> Read<Value> {
        let path = format!("/rest/api/3/issue/{key}/comment");
        let query = [
            ("startAt", start.to_string()),
            ("maxResults", COMMENTS_PAGE.to_string()),
            ("orderBy", "-created".into()),
        ];
        self.get("comments", &path, &query)
    }
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn array(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

/// Jira writes `+0000` offsets; a time is shown in UTC.
fn iso(written: &Value) -> Value {
    let value = text(written);
    let read = || -> Option<String> {
        let (day_and_time, mut rest) = (value.get(..19)?, value.get(19..)?);
        let mut millis = 0;
        if let Some(fraction) = rest.strip_prefix('.') {
            let end = fraction
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(fraction.len());
            millis = format!("{:0<3}", &fraction[..end])[..3]
                .parse::<i64>()
                .ok()?;
            rest = &fraction[end..];
        }
        let offset = match rest {
            "" | "Z" => 0,
            _ => {
                let sign = match rest.get(..1)? {
                    "+" => 1,
                    "-" => -1,
                    _ => return None,
                };
                let digits = rest[1..].replace(':', "");
                let hours: i64 = digits.get(..2)?.parse().ok()?;
                let minutes: i64 = digits.get(2..4)?.parse().ok()?;
                sign * (hours * 60 + minutes) * 60_000
            }
        };
        let at = time::parse_iso_utc_ms(&format!("{day_and_time}.{millis:03}Z"))? - offset;
        let at = u64::try_from(at).ok()?;
        Some(time::format_iso_utc(at / 1000, (at % 1000) as u32))
    };
    read().map_or_else(|| written.clone(), Value::String)
}

fn closed(status: &Value) -> bool {
    status["statusCategory"]["key"] == "done"
}

fn state_of(status: &Value) -> Value {
    let category = if closed(status) { "closed" } else { "open" };
    json!({"category": category, "name": status["name"]})
}

/// The login is the display name, which is all Jira Cloud shows of a person.
fn actor(user: &Value) -> Value {
    let login = match text(&user["displayName"]).trim() {
        "" => text(&user["accountId"]),
        name => name,
    };
    let mut actor = json!({"login": login, "name": user["displayName"],
                           "avatarUrl": user["avatarUrls"]["48x48"]});
    if user["accountType"] == "app" {
        actor["isBot"] = json!(true);
    }
    actor
}

fn actor_of(user: &Value) -> Value {
    if user.is_null() {
        Value::Null
    } else {
        actor(user)
    }
}

fn summary(issue: &Value, origin: &str, comments: u64) -> Value {
    let fields = &issue["fields"];
    let key = text(&issue["key"]);
    let closed_at = if closed(&fields["status"]) && !fields["resolutiondate"].is_null() {
        iso(&fields["resolutiondate"])
    } else {
        Value::Null
    };
    let assignees: Vec<Value> = Some(&fields["assignee"])
        .filter(|user| !user.is_null())
        .map(actor)
        .into_iter()
        .collect();
    let labels: Vec<Value> = array(&fields["labels"])
        .iter()
        .map(|name| json!({"name": name, "color": null}))
        .collect();
    json!({
        "key": key,
        "displayKey": key,
        "title": fields["summary"],
        "url": format!("{origin}/browse/{key}"),
        "author": actor_of(&fields["reporter"]),
        "state": state_of(&fields["status"]),
        "createdAt": iso(&fields["created"]),
        "updatedAt": iso(&fields["updated"]),
        "closedAt": closed_at,
        "assignees": assignees,
        "labels": labels,
        "commentCount": comments,
    })
}

/// Where the issue stands and everywhere its workflow lets this account move it.
fn states(issue: &Value) -> Vec<Value> {
    let transitions = array(&issue["transitions"]);
    if transitions.is_empty() {
        return Vec::new();
    }
    // By name, in the order first seen; a later status of one name replaces it.
    let mut named: Vec<&Value> = Vec::new();
    for status in [&issue["fields"]["status"]]
        .into_iter()
        .chain(transitions.iter().map(|transition| &transition["to"]))
    {
        match named
            .iter_mut()
            .find(|found| found["name"] == status["name"])
        {
            Some(found) => *found = status,
            None => named.push(status),
        }
    }
    named.sort_by_key(|status| match status["statusCategory"]["key"].as_str() {
        Some("new") => 0,
        Some("done") => 2,
        _ => 1,
    });
    named.into_iter().map(state_of).collect()
}

fn comment(comment: &Value, issue_url: &str) -> Value {
    let id = text(&comment["id"]);
    let mut shown = json!({
        "id": id,
        "author": actor_of(&comment["author"]),
        "body": adf::to_markdown(&comment["body"]),
        "createdAt": iso(&comment["created"]),
        "url": format!("{issue_url}?focusedCommentId={id}"),
    });
    if comment["jsdPublic"] == false {
        shown["internal"] = json!(true);
    }
    shown
}

fn events(histories: &[Value]) -> Vec<Value> {
    let words = |value: &Value| -> Vec<String> {
        let mut seen = Vec::new();
        for word in text(value).split_whitespace() {
            if !seen.iter().any(|found| found == word) {
                seen.push(word.to_string());
            }
        }
        seen
    };
    let mut events = Vec::new();
    for entry in histories {
        let by = actor_of(&entry["author"]);
        let at = iso(&entry["created"]);
        let mut add = |kind: &str, detail: Option<&str>, suffix: String| {
            let detail = detail.map(str::trim).filter(|detail| !detail.is_empty());
            events.push(
                json!({"id": format!("{}:{suffix}", text(&entry["id"])), "kind": kind,
                "actor": by, "createdAt": at, "detail": detail}),
            );
        };
        // A resolution beside the status change says whether it closed or reopened.
        let resolution = array(&entry["items"])
            .iter()
            .find(|item| item["field"] == "resolution");
        for (index, item) in array(&entry["items"]).iter().enumerate() {
            let (from, to) = (&item["fromString"], &item["toString"]);
            match text(&item["field"]) {
                "status" => {
                    let kind = match resolution {
                        None => "state-changed",
                        Some(resolution) if !resolution["toString"].is_null() => "closed",
                        Some(_) => "reopened",
                    };
                    add(kind, to.as_str(), format!("status{index}"));
                }
                "labels" => {
                    let (before, after) = (words(from), words(to));
                    for label in after.iter().filter(|label| !before.contains(label)) {
                        add("labeled", Some(label), format!("label+{label}"));
                    }
                    for label in before.iter().filter(|label| !after.contains(label)) {
                        add("unlabeled", Some(label), format!("label-{label}"));
                    }
                }
                "assignee" => {
                    if !from.is_null() {
                        add("unassigned", from.as_str(), format!("unassigned{index}"));
                    }
                    if !to.is_null() {
                        add("assigned", to.as_str(), format!("assigned{index}"));
                    }
                }
                "summary" if !to.is_null() => {
                    add("renamed", to.as_str(), format!("summary{index}"));
                }
                _ => {}
            }
        }
    }
    events
}

/// A JQL string literal.
fn quoted(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

/// `ENG-123`, upper-cased.
fn issue_key(key: &str) -> Read<String> {
    let key = key.trim().to_uppercase();
    let fine = key.split_once('-').is_some_and(|(project, number)| {
        project.starts_with(|c: char| c.is_ascii_uppercase())
            && project
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
            && number.starts_with(|c: char| matches!(c, '1'..='9'))
            && number.bytes().all(|b| b.is_ascii_digit())
    });
    fine.then_some(key).ok_or_else(|| {
        Failure::new(
            "not-found",
            "Jira has no issue by that key, or this account cannot see it.",
        )
    })
}

pub(crate) fn probe(credential: &Credential) -> Read<Probe> {
    let site = site_of(credential)?;
    let (me, projects) = thread::scope(|threads| {
        let me = threads.spawn(|| site.myself());
        let projects = site.paged(false, |start| {
            let query = [
                ("startAt", start.to_string()),
                ("maxResults", PAGE.to_string()),
                ("orderBy", "name".into()),
            ];
            let page = site.get("projects", "/rest/api/3/project/search", &query)?;
            Ok(array(&page["values"]).to_vec())
        });
        (me.join(), projects)
    });
    let me = me.map_err(|_| Failure::failed("Jira could not be reached."))??;
    let account = ["displayName", "emailAddress"]
        .iter()
        .map(|key| text(&me[*key]).trim())
        .find(|name| !name.is_empty())
        .unwrap_or_else(|| text(&me["accountId"]));
    Ok(Probe {
        account: account.to_string(),
        workspace: Url::parse(&site.origin)
            .ok()
            .and_then(|url| url.host_str().map(str::to_string)),
        scopes: projects?
            .0
            .iter()
            .filter(|project| {
                !text(&project["key"]).trim().is_empty()
                    && !text(&project["name"]).trim().is_empty()
            })
            .map(|project| json!({"key": project["key"], "name": project["name"]}))
            .collect(),
    })
}

pub(crate) fn viewer(state: &AppState, account: Option<&str>) -> Read<String> {
    let me = connected(state, account)?.myself()?;
    Ok(text(&actor(&me)["login"]).to_string())
}

/// The issue number a search term names in `project`: `ENG-12`, `#12` or `12`.
fn number_of<'a>(query: &'a str, project: &str) -> Option<&'a str> {
    let query = query.trim();
    let digits = match query.split_once('-') {
        Some((prefix, digits)) if prefix.eq_ignore_ascii_case(project) => digits,
        Some(_) => return None,
        None => query.strip_prefix('#').unwrap_or(query),
    };
    (digits.starts_with(|c: char| matches!(c, '1'..='9'))
        && digits.bytes().all(|b| b.is_ascii_digit()))
    .then_some(digits)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn list(
    state: &AppState,
    account: Option<&str>,
    payload: &Value,
    scope: &str,
    cursor: Option<&str>,
    limit: u64,
) -> Read<(Vec<Value>, Option<String>)> {
    let project = scope.trim().to_uppercase();
    let site = connected(state, account)?;
    // The filter names a person as issues do; JQL is only exact about an id.
    let assignee = match payload["assignee"].as_str() {
        None => None,
        Some(named) => {
            let wanted = named.trim().to_lowercase();
            let found = site.search_users(named)?.into_iter().find(|user| {
                user["displayName"]
                    .as_str()
                    .is_some_and(|name| name.trim().to_lowercase() == wanted)
            });
            Some(found.map_or_else(
                || named.to_string(),
                |user| text(&user["accountId"]).to_string(),
            ))
        }
    };
    let query = payload["query"].as_str();
    let number = query.and_then(|query| number_of(query, &project));
    let jql = |with_number: bool| {
        let mut clauses = vec![format!("project = {}", quoted(&project))];
        match payload["state"].as_str() {
            Some("all") => {}
            Some("closed") => clauses.push("statusCategory = Done".into()),
            _ => clauses.push("statusCategory != Done".into()),
        }
        clauses.extend(
            match payload["involvement"].as_str() {
                Some("assigned") => Some("assignee = currentUser()"),
                Some("authored") => Some("reporter = currentUser()"),
                // Jira cannot search for mentions; watching is the nearest.
                Some("mentioned") => Some("watcher = currentUser()"),
                _ => None,
            }
            .map(str::to_string),
        );
        if let Some(assignee) = &assignee {
            clauses.push(format!("assignee = {}", quoted(assignee)));
        }
        for label in array(&payload["labels"]) {
            clauses.push(format!("labels = {}", quoted(text(label))));
        }
        if let Some(query) = query {
            let words = format!("text ~ {}", quoted(query));
            clauses.push(match number.filter(|_| with_number) {
                Some(number) => {
                    let key = quoted(&format!("{project}-{number}"));
                    format!("({words} OR key = {key})")
                }
                None => words,
            });
        }
        let order = if payload["sort"] == "created" {
            "created"
        } else {
            "updated"
        };
        format!("{} ORDER BY {order} DESC", clauses.join(" AND "))
    };
    let run = |with_number: bool| {
        let mut body = json!({"jql": jql(with_number), "maxResults": limit,
                              "fields": ISSUE_FIELDS});
        if let Some(cursor) = cursor {
            body["nextPageToken"] = json!(cursor);
        }
        site.send("search", "POST", "/rest/api/3/search/jql", &[], Some(&body))
    };
    // Jira refuses the whole query over a key that names no issue.
    let page = match run(true) {
        Err(failure) if number.is_some() && failure.reason == "failed" => run(false),
        page => page,
    }?;
    Ok((
        array(&page["issues"])
            .iter()
            .map(|issue| summary(issue, &site.origin, 0))
            .collect(),
        page["nextPageToken"].as_str().map(str::to_string),
    ))
}

pub(crate) fn detail(state: &AppState, account: Option<&str>, key: &str) -> Read<Value> {
    let key = issue_key(key)?;
    let site = connected(state, account)?;
    let (issue, page, allowed, me) = thread::scope(|threads| {
        let page = threads.spawn(|| site.comments(&key, 0));
        let allowed = threads.spawn(|| {
            let query = [
                ("issueKey", key.clone()),
                (
                    "permissions",
                    "TRANSITION_ISSUES,ADD_COMMENTS,EDIT_ISSUES,ASSIGN_ISSUES".into(),
                ),
            ];
            site.get("permissions", "/rest/api/3/mypermissions", &query)
        });
        let me = threads.spawn(|| site.myself());
        let issue = site.issue(&key);
        (issue, page.join(), allowed.join(), me.join())
    });
    let issue = issue?;
    let page = page.map_err(|_| Failure::failed("Jira could not be reached."))??;
    let total = page["total"].as_f64().unwrap_or(0.0).max(0.0) as u64;
    let mut detail = summary(&issue, &site.origin, total);
    let url = text(&detail["url"]).to_string();
    let allowed = allowed.ok().and_then(Result::ok);
    let may = |name: &str| {
        allowed
            .as_ref()
            .is_none_or(|allowed| allowed["permissions"][name]["havePermission"] == true)
    };
    let viewer = me
        .ok()
        .and_then(Result::ok)
        .map_or(Value::Null, |me| actor(&me)["login"].clone());
    let shown = array(&page["comments"]);
    let cursor = (total > shown.len() as u64).then(|| shown.len().to_string());
    for (name, value) in [
        (
            "body",
            json!(adf::to_markdown(&issue["fields"]["description"])),
        ),
        ("viewer", viewer),
        (
            "viewerPermissions",
            json!({"setState": may("TRANSITION_ISSUES"), "comment": may("ADD_COMMENTS"),
                   "edit": may("EDIT_ISSUES"), "labels": may("EDIT_ISSUES"),
                   "assignees": may("ASSIGN_ISSUES")}),
        ),
        ("states", json!(states(&issue))),
        (
            "comments",
            shown.iter().map(|c| comment(c, &url)).collect::<Value>(),
        ),
        ("commentsCursor", json!(cursor)),
        (
            "events",
            json!(events(array(&issue["changelog"]["histories"]))),
        ),
        ("linkedPullRequests", json!([])),
    ] {
        detail[name] = value;
    }
    if issue["fields"]["project"]["projectTypeKey"] == "service_desk" {
        detail["commentAudiences"] = json!(true);
    }
    Ok(detail)
}

pub(crate) fn comments(
    state: &AppState,
    account: Option<&str>,
    key: &str,
    cursor: &str,
) -> Read<Value> {
    let key = issue_key(key)?;
    let start = Some(cursor)
        .filter(|cursor| !cursor.is_empty() && cursor.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|cursor| cursor.parse::<u64>().ok())
        .unwrap_or(0);
    let site = connected(state, account)?;
    let page = site.comments(&key, start)?;
    let total = page["total"].as_f64().unwrap_or(0.0).max(0.0) as u64;
    let shown = array(&page["comments"]);
    let read = start.saturating_add(shown.len() as u64);
    let url = format!("{}/browse/{key}", site.origin);
    Ok(json!({
        "comments": shown.iter().map(|c| comment(c, &url)).collect::<Vec<_>>(),
        "nextCursor": (!shown.is_empty() && read < total).then(|| read.to_string()),
    }))
}

pub(crate) fn candidates(
    state: &AppState,
    account: Option<&str>,
    scope: &str,
    query: Option<&str>,
) -> Read<Value> {
    let project = scope.trim().to_uppercase();
    let site = connected(state, account)?;
    let (labels, people) = thread::scope(|threads| {
        // A person search does not need the label catalogue.
        let labels = threads.spawn(|| match query {
            Some(_) => Ok((Vec::new(), false)),
            None => site.paged(false, |start| {
                let pairs = [
                    ("startAt", start.to_string()),
                    ("maxResults", PAGE.to_string()),
                ];
                let page = site.get("labels", "/rest/api/3/label", &pairs)?;
                Ok(array(&page["values"]).to_vec())
            }),
        });
        let people = site.assignable(&project, query.map(|query| ("query", query)));
        (labels.join(), people)
    });
    let (labels, more_labels) =
        labels.map_err(|_| Failure::failed("Jira could not be reached."))??;
    let (people, more_people) = people?;
    let labels: Vec<Value> = labels
        .iter()
        .filter(|name| !text(name).trim().is_empty())
        .map(|name| json!({"name": name, "color": null, "description": null}))
        .collect();
    let assignees: Vec<Value> = people
        .iter()
        .map(|user| {
            let mut person = actor(user);
            person["id"] = user["accountId"].clone();
            person
        })
        .collect();
    Ok(
        json!({"labels": labels, "assignees": assignees, "assigneeSearch": true,
              "truncated": more_labels || more_people}),
    )
}
