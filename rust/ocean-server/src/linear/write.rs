//! Changing Linear issues (`LinearIssueTracker.ts`). A write is refused unless
//! its issue sits in the bound team.

use std::thread;

use serde_json::{Map, Value, json};

use super::{
    Failure, REACTIONS, Read, call, content_of, identifier, not_found, read_issue, team, text,
    token,
};
use crate::{linear_queries as queries, state::AppState};

/// Sends a mutation, refused when Linear answers that it did nothing.
fn apply(token: &str, query: (&str, &str), field: &str, variables: Value) -> Read<()> {
    let data = call(token, query, variables)?;
    if data[field]["success"] == true {
        Ok(())
    } else {
        Err(Failure::failed("Linear did not apply the change."))
    }
}

/// The issue a write names: an identifier from another team, or one that moved
/// away, still resolves in Linear.
fn team_issue(token: &str, scope: &str, key: &str) -> Read<Value> {
    let identifier = identifier(key).ok_or_else(not_found)?;
    // One comment, not none: Linear refuses a page of zero.
    let issue = read_issue(token, &identifier, 1)?;
    if issue.is_null() {
        return Err(not_found());
    }
    let wanted = scope.trim().to_uppercase();
    let found = text(&issue["team"]["key"]);
    if found != wanted {
        let detail = format!(
            "{} belongs to Linear team {found}, not {wanted}.",
            text(&issue["identifier"])
        );
        return Err(Failure::failed(detail));
    }
    Ok(issue)
}

/// Label names as ids, among the team's and the workspace's.
fn label_ids(labels: &[Value], names: &Value) -> Read<Vec<Value>> {
    names
        .as_array()
        .into_iter()
        .flatten()
        .map(|name| {
            let wanted = text(name).trim().to_lowercase();
            labels
                .iter()
                .find(|label| text(&label["name"]).to_lowercase() == wanted)
                .map(|label| label["id"].clone())
                .ok_or_else(|| {
                    let name = text(name);
                    let detail = format!("Linear has no label named \"{name}\" for this team.");
                    Failure::failed(detail)
                })
        })
        .collect()
}

/// A Linear issue has one assignee at most.
fn assignee_id(team: &Value, assignees: &Value) -> Read<Value> {
    let named = assignees.as_array().map_or(&[][..], Vec::as_slice);
    let Some(first) = named.first() else {
        return Ok(Value::Null);
    };
    if named.len() > 1 {
        return Err(Failure::failed("A Linear issue has one assignee at most."));
    }
    let first = text(first);
    let lower = first.to_lowercase();
    super::nodes(&team["members"])
        .iter()
        .find(|user| {
            text(&user["id"]) == first
                || ["email", "displayName"].iter().any(|key| {
                    user[*key]
                        .as_str()
                        .is_some_and(|value| value.to_lowercase() == lower)
                })
        })
        .map(|user| user["id"].clone())
        .ok_or_else(|| Failure::failed(format!("\"{first}\" is not a member of this Linear team.")))
}

pub(crate) fn create(
    state: &AppState,
    account: Option<&str>,
    scope: &str,
    payload: &Value,
) -> Read<Value> {
    let (team, labels, _) = team(state, account, scope)?;
    let labels = label_ids(&labels, &payload["labels"])?;
    let assignee = assignee_id(&team, &payload["assignees"])?;
    let mut input = json!({"teamId": team["id"], "title": payload["title"],
        "description": payload["body"], "labelIds": labels});
    if !assignee.is_null() {
        input["assigneeId"] = assignee;
    }
    let token = token(state, account)?;
    let variables = json!({ "input": input });
    let data = call(&token, queries::OCEAN_ISSUE_CREATE, variables)?;
    let made = &data["issueCreate"];
    if made["success"] != true || made["issue"].is_null() {
        return Err(Failure::failed("Linear did not create the issue."));
    }
    let issue = &made["issue"];
    Ok(
        json!({"key": issue["identifier"], "displayKey": issue["identifier"],
              "url": issue["url"]}),
    )
}

pub(crate) fn comment(
    state: &AppState,
    account: Option<&str>,
    scope: &str,
    key: &str,
    body: &str,
) -> Read<()> {
    identifier(key).ok_or_else(not_found)?;
    let token = token(state, account)?;
    let issue = team_issue(&token, scope, key)?;
    let variables = json!({"input": {"issueId": issue["id"], "body": body}});
    apply(
        &token,
        queries::OCEAN_COMMENT_CREATE,
        "commentCreate",
        variables,
    )
}

fn change(token: &str, identifier: &Value, input: Value) -> Read<()> {
    let variables = json!({"id": identifier, "input": input});
    apply(token, queries::OCEAN_ISSUE_UPDATE, "issueUpdate", variables)
}

pub(crate) fn update(
    state: &AppState,
    account: Option<&str>,
    scope: &str,
    key: &str,
    payload: &Value,
) -> Read<()> {
    // Checked first, so a malformed key does not start the team read.
    identifier(key).ok_or_else(not_found)?;
    let token = token(state, account)?;
    let named = !payload["labels"].is_null() || !payload["assignees"].is_null();
    let (issue, found) = thread::scope(|threads| {
        let found = named.then(|| threads.spawn(|| team(state, account, scope)));
        let issue = team_issue(&token, scope, key);
        (issue, found.map(|found| found.join()))
    });
    let issue = issue?;
    let found = match found {
        None => None,
        Some(found) => Some(found.map_err(|_| Failure::failed("Linear could not be reached."))??),
    };
    let mut input = Map::new();
    if !payload["title"].is_null() {
        input.insert("title".into(), payload["title"].clone());
    }
    if !payload["body"].is_null() {
        input.insert("description".into(), payload["body"].clone());
    }
    if let Some((team, labels, _)) = &found {
        if !payload["labels"].is_null() {
            let ids = label_ids(labels, &payload["labels"])?;
            input.insert("labelIds".into(), json!(ids));
        }
        if !payload["assignees"].is_null() {
            let id = assignee_id(team, &payload["assignees"])?;
            input.insert("assigneeId".into(), id);
        }
    }
    change(&token, &issue["identifier"], Value::Object(input))
}

pub(crate) fn set_state(
    state: &AppState,
    account: Option<&str>,
    scope: &str,
    key: &str,
    wanted: &str,
) -> Read<()> {
    identifier(key).ok_or_else(not_found)?;
    let token = token(state, account)?;
    let issue = team_issue(&token, scope, key)?;
    let found = super::nodes(&issue["team"]["states"])
        .iter()
        .find(|state| state["name"] == wanted)
        .ok_or_else(|| {
            let detail = format!("This team's workflow has no \"{wanted}\" state.");
            Failure::failed(detail)
        })?;
    change(
        &token,
        &issue["identifier"],
        json!({"stateId": found["id"]}),
    )
}

pub(crate) fn react(
    state: &AppState,
    account: Option<&str>,
    scope: &str,
    key: &str,
    payload: &Value,
) -> Read<()> {
    identifier(key).ok_or_else(not_found)?;
    let token = token(state, account)?;
    let issue = team_issue(&token, scope, key)?;
    let content = text(&payload["content"]);
    let emoji = REACTIONS
        .iter()
        .find(|(name, _, _)| *name == content)
        .map_or("", |(_, symbol, _)| *symbol);
    let comment = payload["subjectId"].as_str();
    let adding = payload["reacted"] == true;
    // Comment ids are global: prove the comment belongs to this issue.
    let mut subject = match comment {
        None if adding => None,
        None => {
            let variables = json!({"id": issue["id"]});
            let mut data = call(&token, queries::OCEAN_ISSUE_REACTIONS, variables)?;
            Some((issue["id"].clone(), data["issue"]["reactions"].take()))
        }
        Some(comment) => {
            let variables = json!({ "id": comment });
            let mut data = call(&token, queries::OCEAN_COMMENT_REACTIONS, variables)?;
            let comment = &mut data["comment"];
            Some((comment["issue"]["id"].clone(), comment["reactions"].take()))
        }
    };
    if subject.as_ref().is_some_and(|(id, _)| *id != issue["id"]) {
        let detail = "The comment does not belong to the selected issue.";
        return Err(Failure::failed(detail));
    }
    let Some((_, reactions)) = subject.take().filter(|_| !adding) else {
        let input = match comment {
            None => json!({"issueId": issue["id"], "emoji": emoji}),
            Some(comment) => json!({"commentId": comment, "emoji": emoji}),
        };
        return apply(
            &token,
            queries::OCEAN_REACTION_CREATE,
            "reactionCreate",
            json!({ "input": input }),
        );
    };
    let matching: Vec<&Value> = reactions
        .as_array()
        .into_iter()
        .flatten()
        .filter(|reaction| {
            !reaction["user"].is_null() && content_of(&reaction["emoji"]) == Some(content)
        })
        .collect();
    if matching.is_empty() {
        return Ok(());
    }
    let viewer = call(&token, queries::OCEAN_VIEWER, json!({}))?;
    let mine = matching
        .iter()
        .find(|reaction| reaction["user"]["id"] == viewer["viewer"]["id"]);
    match mine {
        Some(reaction) => apply(
            &token,
            queries::OCEAN_REACTION_DELETE,
            "reactionDelete",
            json!({"id": reaction["id"]}),
        ),
        None => Ok(()),
    }
}
