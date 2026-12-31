//! Changing Jira issues (`JiraIssueTracker.ts`). A write is refused unless its
//! key is one of the bound project's.

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::{Map, Value, json};

use super::{Failure, PAGE, Read, Site, array, connected, issue_key, text};
use crate::{adf, state::AppState};

/// What `encodeURIComponent` leaves as it is.
const COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'!')
    .remove(b'~')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')');

fn project_key(scope: &str) -> String {
    scope.trim().to_uppercase()
}

/// The key a write names.
fn own_key(scope: &str, key: &str) -> Read<String> {
    let key = issue_key(key)?;
    let project = project_key(scope);
    if !key.starts_with(&format!("{project}-")) {
        let detail = format!("{key} does not belong to Jira project {project}.");
        return Err(Failure::failed(detail));
    }
    Ok(key)
}

fn same_text(value: &Value, wanted: &str) -> bool {
    value
        .as_str()
        .is_some_and(|value| value.trim().to_lowercase() == wanted.trim().to_lowercase())
}

/// The account a client named by display name, email or id, among those the
/// project assigns; null to unassign.
fn account_id(site: &Site, scope: &str, assignees: &Value) -> Read<Value> {
    let named = array(assignees);
    let Some(first) = named.first() else {
        return Ok(Value::Null);
    };
    if named.len() > 1 {
        return Err(Failure::failed("A Jira issue has one assignee at most."));
    }
    let first = text(first);
    let project = project_key(scope);
    let matches = |user: &Value| {
        text(&user["accountId"]) == first
            || same_text(&user["displayName"], first)
            || same_text(&user["emailAddress"], first)
    };
    let (users, _) = site.assignable(&project, None)?;
    let mut found = users.into_iter().find(|user| matches(user));
    // Jira hides users after paging, so the pages read never prove one missing.
    if found.is_none() {
        found = site.search_users(first)?.into_iter().find(|u| matches(u));
        // A search past the pages sends an account id, which user search does
        // not match.
        let worded = first
            .chars()
            .any(|c| c.is_whitespace() || c == '@' || c == '\u{feff}');
        if found.is_none() && !worded {
            let (users, _) = site.assignable(&project, Some(("accountId", first)))?;
            found = users.into_iter().find(|user| user["accountId"] == first);
        }
    }
    found.map(|user| user["accountId"].clone()).ok_or_else(|| {
        let detail = format!("\"{first}\" cannot be assigned issues in this Jira project.");
        Failure::failed(detail)
    })
}

fn label_names(labels: &Value) -> Read<Vec<String>> {
    array(labels)
        .iter()
        .map(|label| {
            let label = text(label);
            let name = label.trim();
            if name.chars().any(|c| c.is_whitespace() || c == '\u{feff}') {
                let detail = format!("A Jira label has no spaces: \"{label}\".");
                return Err(Failure::failed(detail));
            }
            Ok(name.to_string())
        })
        .collect()
}

pub(crate) fn create(
    state: &AppState,
    account: Option<&str>,
    scope: &str,
    payload: &Value,
) -> Read<Value> {
    let project = project_key(scope);
    let site = connected(state, account)?;
    let path = format!(
        "/rest/api/3/issue/createmeta/{}/issuetypes",
        utf8_percent_encode(&project, COMPONENT)
    );
    let query = [("maxResults", PAGE.to_string())];
    let types = site.get("issueTypes", &path, &query)?;
    let types = array(&types["issueTypes"]);
    let labels = label_names(&payload["labels"])?;
    let assignee = account_id(&site, scope, &payload["assignees"])?;
    // Jira files nothing without a type; a Task is the one nearly every
    // project has.
    let kind = types
        .iter()
        .find(|kind| kind["name"] == "Task")
        .or_else(|| types.iter().find(|kind| kind["subtask"] != true))
        .ok_or_else(|| {
            let detail =
                format!("Jira project {project} has no issue type this account can create.");
            Failure::failed(detail)
        })?;
    let mut fields = json!({"project": {"key": project}, "issuetype": {"id": kind["id"]},
                            "summary": payload["title"]});
    let body = text(&payload["body"]);
    if !body.trim().is_empty() {
        fields["description"] = adf::from_markdown(body);
    }
    if !labels.is_empty() {
        fields["labels"] = json!(labels);
    }
    if !assignee.is_null() {
        fields["assignee"] = json!({ "accountId": assignee });
    }
    let made = site.send(
        "created",
        "POST",
        "/rest/api/3/issue",
        &[],
        Some(&json!({ "fields": fields })),
    )?;
    let key = text(&made["key"]);
    Ok(json!({"key": key, "displayKey": key,
              "url": format!("{}/browse/{key}", site.origin)}))
}

pub(crate) fn comment(
    state: &AppState,
    account: Option<&str>,
    scope: &str,
    key: &str,
    body: &str,
    audience: Option<&str>,
) -> Read<()> {
    let key = own_key(scope, key)?;
    let body = adf::from_markdown(body);
    let site = connected(state, account)?;
    let path = format!("/rest/api/3/issue/{key}");
    let query = [("fields", "project".to_string())];
    let issue = site.get("issueProject", &path, &query)?;
    let service_desk = issue["fields"]["project"]["projectTypeKey"] == "service_desk";
    if !service_desk && audience == Some("internal") {
        let detail =
            format!("{key} is not in a Service Management project, so it has no internal notes.");
        return Err(Failure::failed(detail));
    }
    let mut sent = json!({ "body": body });
    // A service desk comment is a reply the customer sees unless marked internal.
    if service_desk {
        sent["properties"] = json!([{"key": "sd.public.comment",
            "value": {"internal": audience != Some("public")}}]);
    }
    let path = format!("{path}/comment");
    site.send("any", "POST", &path, &[], Some(&sent))
        .map(|_| ())
}

pub(crate) fn update(
    state: &AppState,
    account: Option<&str>,
    scope: &str,
    key: &str,
    payload: &Value,
) -> Read<()> {
    let key = own_key(scope, key)?;
    let site = connected(state, account)?;
    let body = payload["body"].as_str();
    if body.is_some() {
        let current = site.issue(&key)?;
        if adf::has_unwritable_content(&current["fields"]["description"]) {
            let detail = "This description holds formatting Markdown cannot keep, such as attachments, mentions, panels or colored text. Edit it in Jira.";
            return Err(Failure::failed(detail));
        }
    }
    let mut fields = Map::new();
    if !payload["title"].is_null() {
        fields.insert("summary".into(), payload["title"].clone());
    }
    if let Some(body) = body {
        fields.insert("description".into(), adf::from_markdown(body));
    }
    if !payload["labels"].is_null() {
        fields.insert("labels".into(), json!(label_names(&payload["labels"])?));
    }
    if !payload["assignees"].is_null() {
        let id = account_id(&site, scope, &payload["assignees"])?;
        let assignee = if id.is_null() {
            Value::Null
        } else {
            json!({ "accountId": id })
        };
        fields.insert("assignee".into(), assignee);
    }
    let path = format!("/rest/api/3/issue/{key}");
    let sent = json!({ "fields": fields });
    site.send("any", "PUT", &path, &[], Some(&sent)).map(|_| ())
}

pub(crate) fn set_state(
    state: &AppState,
    account: Option<&str>,
    scope: &str,
    key: &str,
    wanted: &str,
) -> Read<()> {
    let key = own_key(scope, key)?;
    let site = connected(state, account)?;
    let issue = site.issue(&key)?;
    let current = text(&issue["fields"]["status"]["name"]);
    if current == wanted {
        return Ok(());
    }
    let transitions = array(&issue["transitions"]);
    // A move's own name picks one of several reaching the same status.
    let named = transitions.iter().find(|move_| move_["name"] == wanted);
    let reaching: Vec<&Value> = transitions
        .iter()
        .filter(|move_| move_["to"]["name"] == wanted)
        .collect();
    if named.is_none() && reaching.len() > 1 {
        let moves: Vec<String> = reaching
            .iter()
            .map(|move_| format!("\"{}\"", text(&move_["name"])))
            .collect();
        let detail = format!(
            "Several moves reach \"{wanted}\": {}. Name the move to make.",
            moves.join(", ")
        );
        return Err(Failure::failed(detail));
    }
    let chosen = named.or_else(|| reaching.first().copied()).ok_or_else(|| {
        let detail =
            format!("This issue's workflow has no move to \"{wanted}\" from \"{current}\".");
        Failure::failed(detail)
    })?;
    let path = format!("/rest/api/3/issue/{key}/transitions");
    let sent = json!({"transition": {"id": chosen["id"]}});
    site.send("any", "POST", &path, &[], Some(&sent))
        .map(|_| ())
}
