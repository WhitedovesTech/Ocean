//! GitHub's issue answers in Ocean's shapes (`gitHubIssueJson.ts`,
//! `gitHubIssueTemplates.ts`).

use serde_json::{Map, Value, json};
use yaml_rust2::{Yaml, YamlLoader};

fn trimmed(value: &Value) -> Value {
    match value.as_str().map(str::trim) {
        Some(text) if !text.is_empty() => json!(text),
        _ => Value::Null,
    }
}

/// The non-null members of a connection.
pub(crate) fn nodes(connection: &Value) -> Vec<Value> {
    connection["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|node| !node.is_null())
        .cloned()
        .collect()
}

fn actor(raw: &Value) -> Value {
    let login = trimmed(&raw["login"]);
    if login.is_null() {
        return Value::Null;
    }
    json!({"login": login, "name": trimmed(&raw["name"]), "avatarUrl": trimmed(&raw["avatarUrl"])})
}

fn actors(connection: &Value) -> Vec<Value> {
    nodes(connection)
        .iter()
        .map(actor)
        .filter(|actor| !actor.is_null())
        .collect()
}

fn labels(connection: &Value) -> Vec<Value> {
    nodes(connection)
        .iter()
        .filter(|label| !trimmed(&label["name"]).is_null())
        .map(|label| json!({"name": trimmed(&label["name"]), "color": trimmed(&label["color"])}))
        .collect()
}

pub(crate) fn issue_states() -> Vec<Value> {
    let closed = |name: &str, reason: &str| json!({"category": "closed", "name": name, "closeReason": reason});
    vec![
        json!({"category": "open", "name": "Open"}),
        closed("Completed", "completed"),
        closed("Not planned", "not-planned"),
        closed("Duplicate", "duplicate"),
    ]
}

/// A status's category decides whether it opens or closes the issue, and why.
pub(crate) fn planning_state(status: &Value) -> Value {
    let name = &status["name"];
    if status["category"]["state"] != "CLOSED" {
        return json!({"category": "open", "name": name});
    }
    let mut state = json!({"category": "closed", "name": name});
    if let Some(reason) = status["category"]["stateReason"].as_str()
        && reason != "REOPENED"
    {
        state["closeReason"] = json!(reason.to_lowercase().replacen('_', "-", 1));
    }
    state
}

fn issue_state(raw: &Value) -> Value {
    if !raw["status"].is_null() {
        return planning_state(&raw["status"]);
    }
    let upper = |name: &str| raw[name].as_str().unwrap_or_default().trim().to_uppercase();
    let states = issue_states();
    let index = match (upper("state").as_str(), upper("stateReason").as_str()) {
        ("CLOSED", "COMPLETED") => 1,
        ("CLOSED", "NOT_PLANNED") => 2,
        ("CLOSED", "DUPLICATE") => 3,
        ("CLOSED", _) => return json!({"category": "closed", "name": "Closed"}),
        _ => 0,
    };
    states[index].clone()
}

/// `None` when the answer lacks what every issue has.
fn summary(raw: &Value) -> Option<Value> {
    let number = raw["number"].as_i64()?;
    for name in ["title", "url", "createdAt", "updatedAt"] {
        raw[name].as_str()?;
    }
    Some(json!({
        "key": number.to_string(),
        "displayKey": format!("#{number}"),
        "title": raw["title"],
        "url": raw["url"],
        "author": actor(&raw["author"]),
        "state": issue_state(raw),
        "createdAt": raw["createdAt"],
        "updatedAt": raw["updatedAt"],
        "closedAt": trimmed(&raw["closedAt"]),
        "assignees": actors(&raw["assignees"]),
        "labels": labels(&raw["labels"]),
        "commentCount": raw["comments"]["totalCount"].as_i64().unwrap_or(0).max(0),
    }))
}

const REACTIONS: &[(&str, &str)] = &[
    ("THUMBS_UP", "thumbs-up"),
    ("THUMBS_DOWN", "thumbs-down"),
    ("LAUGH", "laugh"),
    ("HOORAY", "hooray"),
    ("CONFUSED", "confused"),
    ("HEART", "heart"),
    ("ROCKET", "rocket"),
    ("EYES", "eyes"),
];

pub(crate) fn github_reaction(content: &str) -> &'static str {
    REACTIONS
        .iter()
        .find(|(_, ours)| *ours == content)
        .map_or("THUMBS_UP", |(theirs, _)| theirs)
}

/// The viewer is counted but never named.
fn reactions(groups: &Value, viewer: Option<&str>) -> Vec<Value> {
    let viewer = viewer.map(str::to_lowercase);
    groups
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|group| {
            let kind = group["content"].as_str()?.trim().to_uppercase();
            let content = REACTIONS.iter().find(|(theirs, _)| *theirs == kind)?.1;
            let logins: Vec<String> = nodes(&group["named"])
                .iter()
                .filter_map(|node| trimmed(&node["login"]).as_str().map(str::to_string))
                .collect();
            let count = group["reactors"]["totalCount"]
                .as_u64()
                .unwrap_or(0)
                .max(logins.len() as u64);
            let actors: Vec<String> = logins
                .into_iter()
                .filter(|login| viewer.as_deref() != Some(&login.to_lowercase()))
                .collect();
            (count > 0).then(|| {
                json!({"content": content, "count": count, "actors": actors,
                       "viewerHasReacted": group["viewerHasReacted"]})
            })
        })
        .collect()
}

fn pull_request_state(value: &Value) -> &'static str {
    match value
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_uppercase()
        .as_str()
    {
        "MERGED" => "merged",
        "CLOSED" => "closed",
        _ => "open",
    }
}

fn linked(raw: &Value, closes: bool) -> Option<Value> {
    let repository = raw["repository"]["nameWithOwner"].as_str()?;
    Some(json!({
        "repository": repository,
        "number": raw["number"],
        "title": raw["title"],
        "url": raw["url"],
        "state": pull_request_state(&raw["state"]),
        "isDraft": raw["isDraft"].as_bool().unwrap_or(false),
        "closesIssue": closes,
    }))
}

/// The change GitHub recorded; `None` for a kind the page has no words for.
fn event(raw: &Value) -> Option<Map<String, Value>> {
    let (kind, detail) = match raw["__typename"].as_str()? {
        "ClosedEvent" => ("closed", Value::Null),
        "ReopenedEvent" => ("reopened", Value::Null),
        "LabeledEvent" => ("labeled", trimmed(&raw["label"]["name"])),
        "UnlabeledEvent" => ("unlabeled", trimmed(&raw["label"]["name"])),
        "AssignedEvent" => ("assigned", trimmed(&raw["assignee"]["login"])),
        "UnassignedEvent" => ("unassigned", trimmed(&raw["assignee"]["login"])),
        "RenamedTitleEvent" => ("renamed", trimmed(&raw["currentTitle"])),
        "CrossReferencedEvent" => ("referenced", Value::Null),
        _ => return None,
    };
    let mut fields = Map::new();
    fields.insert("kind".into(), json!(kind));
    fields.insert("detail".into(), detail);
    let source = &raw["source"];
    let kind = match source["__typename"].as_str() {
        Some("PullRequest") => "pull-request",
        Some("Issue") => "issue",
        _ => return Some(fields),
    };
    let repository = trimmed(&source["repository"]["nameWithOwner"]);
    let number = source["number"].as_i64().filter(|n| *n > 0);
    if let (Some(repository), Some(number)) = (repository.as_str(), number) {
        fields.insert("detail".into(), json!(format!("{repository}#{number}")));
        let url = trimmed(&source["url"]);
        if !url.is_null() {
            fields.insert(
                "reference".into(),
                json!({"repository": repository, "number": number, "kind": kind, "url": url}),
            );
        }
    }
    Some(fields)
}

fn comments(connection: &Value, viewer: Option<&str>) -> Vec<Value> {
    nodes(connection)
        .iter()
        .filter(|comment| !trimmed(&comment["id"]).is_null())
        .map(|comment| {
            json!({
                "id": trimmed(&comment["id"]),
                "author": actor(&comment["author"]),
                "body": comment["body"].as_str().unwrap_or_default(),
                "createdAt": comment["createdAt"],
                "url": trimmed(&comment["url"]),
                "reactions": reactions(&comment["reactionGroups"], viewer),
            })
        })
        .collect()
}

fn previous_cursor(connection: &Value) -> Value {
    let page = &connection["pageInfo"];
    if page["hasPreviousPage"] == true {
        page["startCursor"].clone()
    } else {
        Value::Null
    }
}

/// `raw` is the issue with every page of its sets; `data` the whole answer.
pub(crate) fn detail(data: &Value, raw: &Value, with_status: bool) -> Option<Value> {
    let repository = &data["repository"];
    let mut issue = raw.clone();
    if !with_status && let Some(issue) = issue.as_object_mut() {
        issue.remove("status");
    }
    raw["assignees"]["nodes"].as_array()?;
    raw["comments"]["pageInfo"].as_object()?;
    let statuses = if with_status {
        nodes(&repository["planningStatuses"])
    } else {
        Vec::new()
    };
    let viewer = trimmed(&data["viewer"]["login"]);
    let viewer = viewer.as_str();

    // Closing references lead; a second mention never weakens the relation.
    let mut links: Vec<(String, Value)> = Vec::new();
    let mut add = |link: Value| {
        let key = format!(
            "{}#{}",
            link["repository"]
                .as_str()
                .unwrap_or_default()
                .to_lowercase(),
            link["number"]
        );
        if !links.iter().any(|(found, _)| *found == key) {
            links.push((key, link));
        }
    };
    for node in nodes(&issue["closedByPullRequestsReferences"]) {
        linked(&node, true).into_iter().for_each(&mut add);
    }
    let mut events = Vec::new();
    for item in nodes(&issue["timelineItems"]) {
        if item["__typename"] == "CrossReferencedEvent"
            && item["source"]["__typename"] == "PullRequest"
        {
            linked(&item["source"], false)
                .into_iter()
                .for_each(&mut add);
        }
        let (Some(mut fields), id, created) = (
            event(&item),
            trimmed(&item["id"]),
            trimmed(&item["createdAt"]),
        ) else {
            continue;
        };
        if id.is_null() || created.is_null() {
            continue;
        }
        fields.insert("id".into(), id);
        fields.insert("actor".into(), actor(&item["actor"]));
        fields.insert("createdAt".into(), created);
        events.push(Value::Object(fields));
    }

    let can_update = issue["viewerCanUpdate"] != false;
    let triage = matches!(
        repository["viewerPermission"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_uppercase()
            .as_str(),
        "ADMIN" | "MAINTAIN" | "WRITE" | "TRIAGE"
    );
    let set_state = match issue["viewerCanSetStatus"].as_bool() {
        Some(can) if with_status && !statuses.is_empty() => json!(can),
        _ if issue["state"] == "CLOSED" => issue["viewerCanReopen"].clone(),
        _ => issue["viewerCanClose"].clone(),
    };
    let mut detail = summary(&issue)?;
    detail["body"] = json!(issue["body"].as_str().unwrap_or_default());
    detail["viewer"] = json!(viewer);
    detail["viewerPermissions"] = json!({"setState": set_state, "comment": true,
        "edit": can_update, "labels": triage, "assignees": triage});
    detail["states"] = if statuses.is_empty() {
        json!(issue_states())
    } else {
        json!(statuses.iter().map(planning_state).collect::<Vec<_>>())
    };
    detail["reactions"] = json!(reactions(&issue["reactionGroups"], viewer));
    detail["comments"] = json!(comments(&issue["comments"], viewer));
    detail["commentsCursor"] = previous_cursor(&issue["comments"]);
    detail["events"] = json!(events);
    detail["linkedPullRequests"] = json!(links.into_iter().map(|(_, l)| l).collect::<Vec<_>>());
    Some(detail)
}

pub(crate) fn search(data: &Value) -> Option<(Vec<Value>, Option<String>)> {
    let search = &data["search"];
    let items = search["nodes"]
        .as_array()?
        .iter()
        .filter(|node| node["__typename"] == "Issue")
        .map(summary)
        .collect::<Option<Vec<_>>>()?;
    let next = (search["pageInfo"]["hasNextPage"] == true)
        .then(|| search["pageInfo"]["endCursor"].as_str().map(str::to_string))
        .flatten();
    Some((items, next))
}

pub(crate) fn comments_page(data: &Value) -> Option<Value> {
    let connection = &data["repository"]["issue"]["comments"];
    connection["nodes"].as_array()?;
    let viewer = data["viewer"]["login"].as_str()?;
    Some(json!({"comments": comments(connection, Some(viewer)),
                "nextCursor": previous_cursor(connection)}))
}

pub(crate) fn candidates(repository: &Value) -> Option<Value> {
    repository["assignableUsers"]["nodes"].as_array()?;
    let found: Vec<Value> = nodes(&repository["labels"])
        .iter()
        .map(|label| {
            json!({"name": label["name"], "color": label["color"],
                   "description": label["description"]})
        })
        .collect();
    let mut assignees = actors(&repository["assignableUsers"]);
    for assignee in &mut assignees {
        assignee["id"] = assignee["login"].clone();
    }
    let more = |set: &str| repository[set]["pageInfo"]["hasNextPage"] == true;
    Some(json!({"labels": found, "assignees": assignees,
                "truncated": more("labels") || more("assignableUsers")}))
}

/// A YAML scalar as the text a form means by it.
fn scalar(value: &Yaml) -> Option<String> {
    match value {
        Yaml::String(text) => Some(text.clone()),
        Yaml::Integer(number) => Some(number.to_string()),
        Yaml::Real(number) => number
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite())
            .map(|n| n.to_string()),
        Yaml::Boolean(flag) => Some(flag.to_string()),
        _ => None,
    }
}

/// An absent or empty key; `Err` when the value has another type.
fn optional<T>(value: &Yaml, read: impl Fn(&Yaml) -> Option<T>) -> Result<Option<T>, ()> {
    match value {
        Yaml::BadValue | Yaml::Null => Ok(None),
        value => read(value).map(Some).ok_or(()),
    }
}

fn names(value: &Yaml) -> Result<Vec<String>, ()> {
    let listed = optional(value, |value| match value {
        Yaml::Array(items) => items.iter().map(scalar).collect::<Option<Vec<_>>>(),
        value => Some(scalar(value)?.split(',').map(str::to_string).collect()),
    })?;
    Ok(listed
        .unwrap_or_default()
        .iter()
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .collect())
}

fn string(value: &Yaml) -> Option<String> {
    value.as_str().map(str::to_string)
}

/// One field of an issue form as Markdown to write under.
fn field_markdown(field: &Yaml) -> Result<String, ()> {
    let kind = field["type"].as_str().ok_or(())?;
    let id = optional(&field["id"], string)?;
    let attributes = &field["attributes"];
    let validations = &field["validations"];
    let value = optional(&attributes["value"], scalar)?;
    let label = optional(&attributes["label"], string)?;
    let description = optional(&attributes["description"], string)?;
    let placeholder = optional(&attributes["placeholder"], scalar)?;
    let render = optional(&attributes["render"], string)?;
    let multiple = optional(&attributes["multiple"], Yaml::as_bool)?;
    let defaults = optional(&attributes["default"], |value| match value {
        Yaml::Integer(index) => Some(vec![*index]),
        Yaml::Array(items) => items.iter().map(Yaml::as_i64).collect(),
        _ => None,
    })?
    .unwrap_or_default();
    let options = optional(&attributes["options"], |value| {
        value
            .as_vec()?
            .iter()
            .map(|option| match scalar(option) {
                Some(label) => Some((label, false)),
                None => Some((
                    scalar(&option["label"])?,
                    optional(&option["required"], Yaml::as_bool).ok()? == Some(true),
                )),
            })
            .collect::<Option<Vec<_>>>()
    })?
    .unwrap_or_default();
    let required = optional(&validations["required"], Yaml::as_bool)?;
    let accept = optional(&validations["accept"], string)?;
    if kind == "markdown" {
        return Ok(value.unwrap_or_default());
    }
    let title = label.or(id).unwrap_or_else(|| kind.to_string());
    let mut sections = vec![format!("### {title}")];
    let full = |text: Option<String>| text.filter(|text| !text.is_empty());
    sections.extend(full(description));
    if required == Some(true) {
        sections.push("Required.".to_string());
    }
    if let Some(example) = full(placeholder) {
        sections.push(format!(
            "Example:\n> {}",
            example.trim().replace('\n', "\n> ")
        ));
    }
    if let Some(format) = full(render) {
        sections.push(format!("Format: {format}"));
    }
    if let Some(accept) = full(accept) {
        sections.push(format!("Accepted files: {accept}"));
    }
    if kind == "checkboxes" {
        let lines: Vec<String> = options
            .iter()
            .map(|(label, required)| {
                let mark = if *required { " (required)" } else { "" };
                format!("- [ ] {label}{mark}")
            })
            .collect();
        sections.push(lines.join("\n"));
    } else if kind == "dropdown" {
        let choose = if multiple == Some(true) {
            "Choose one or more:"
        } else {
            "Choose one:"
        };
        sections.push(choose.to_string());
        let lines: Vec<String> = options
            .iter()
            .enumerate()
            .map(|(index, (label, _))| {
                let chosen = i64::try_from(index).is_ok_and(|i| defaults.contains(&i));
                let mark = if chosen { " (default)" } else { "" };
                format!("- {label}{mark}")
            })
            .collect();
        sections.push(lines.join("\n"));
    }
    sections.extend(full(value));
    sections.retain(|section| !section.is_empty());
    Ok(sections.join("\n\n"))
}

fn form(key: &str, document: &Yaml) -> Result<Value, ()> {
    let name = document["name"].as_str().map(str::trim).ok_or(())?;
    let about = document["description"].as_str().ok_or(())?;
    if name.is_empty() {
        return Err(());
    }
    let body = document["body"]
        .as_vec()
        .ok_or(())?
        .iter()
        .map(field_markdown)
        .collect::<Result<Vec<_>, _>>()?;
    let body: Vec<String> = body.into_iter().filter(|part| !part.is_empty()).collect();
    Ok(json!({
        "key": key,
        "name": name,
        "about": about,
        "title": optional(&document["title"], string)?.unwrap_or_default(),
        "labels": names(&document["labels"])?,
        "assignees": names(&document["assignees"])?,
        "body": body.join("\n\n"),
    }))
}

/// GitHub's Markdown templates, with its issue forms flattened over them.
pub(crate) fn templates(repository: &Value) -> Result<Value, &'static str> {
    let file = |key: &str| key.rsplit('/').next().unwrap_or(key).to_string();
    let mut found: Vec<(String, Value)> = Vec::new();
    let mut set = |key: String, template: Value| match found.iter_mut().find(|(k, _)| *k == key) {
        Some(entry) => entry.1 = template,
        None => found.push((key, template)),
    };
    for template in repository["issueTemplates"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let Some(key) = template["filename"]
            .as_str()
            .filter(|k| !k.trim().is_empty())
        else {
            continue;
        };
        let listed = |set: &str, name: &str| -> Vec<Value> {
            nodes(&template[set])
                .iter()
                .filter(|node| !node[name].is_null())
                .map(|node| node[name].clone())
                .collect()
        };
        let text = |name: &str| template[name].as_str().unwrap_or_default().to_string();
        set(
            file(key),
            json!({"key": key, "name": template["name"], "about": text("about"),
                   "title": text("title"), "body": text("body"),
                   "labels": listed("labels", "name"), "assignees": listed("assignees", "login")}),
        );
    }
    let mut blank = true;
    let directory = &repository["templateDirectory"];
    let entries = (directory["__typename"] == "Tree")
        .then(|| directory["entries"].as_array())
        .flatten();
    for entry in entries.into_iter().flatten() {
        let name = entry["name"].as_str().unwrap_or_default();
        let lower = name.to_lowercase();
        if !(lower.ends_with(".yml") || lower.ends_with(".yaml")) {
            continue;
        }
        let blob = &entry["object"];
        let content = (blob["__typename"] == "Blob" && blob["isTruncated"] != true)
            .then(|| blob["text"].as_str())
            .flatten()
            .ok_or("GitHub returned incomplete issue template contents.")?;
        let config = matches!(lower.as_str(), "config.yml" | "config.yaml");
        let unreadable = "The repository has an unreadable issue template or configuration.";
        let document = YamlLoader::load_from_str(content)
            .ok()
            .map(|mut documents| documents.pop().unwrap_or(Yaml::Null));
        if config {
            let document = document.ok_or(unreadable)?;
            if !matches!(document, Yaml::Null | Yaml::Hash(_)) {
                return Err(unreadable);
            }
            blank = optional(&document["blank_issues_enabled"], Yaml::as_bool)
                .map_err(|()| unreadable)?
                .unwrap_or(true);
        } else if let Some(Ok(template)) = document.map(|document| form(name, &document)) {
            set(name.to_string(), template);
        }
    }
    let templates: Vec<Value> = found.into_iter().map(|(_, t)| t).collect();
    Ok(json!({"templates": templates, "blankIssuesEnabled": blank}))
}
