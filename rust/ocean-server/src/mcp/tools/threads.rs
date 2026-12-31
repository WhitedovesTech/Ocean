//! `send_to_user`, `ocean_thread_list` and `ocean_thread_organize`.

use serde_json::{Map, Value, json};

use super::{
    Call,
    context::{
        argument, assert_live, caller, dispatch, epoch_ms, now_ms, shells, text, writable_thread,
    },
};
use crate::{
    managed_folders::fold_latin,
    mcp::reply::{Failure, Outcome},
    storage::ThreadLocation,
};

const DEFAULT_LIST_LIMIT: usize = 10;
const RESULT_MAX_BYTES: usize = 30_000;
const TASK_DESCRIPTION_MAX_CHARS: usize = 500;
const PULL_REQUEST_PREVIEW_LIMIT: usize = 5;
const INDEFINITE_SNOOZE_UNTIL: &str = "9999-12-31T23:59:59.000Z";

pub(super) fn send_to_user(call: &Call<'_>, arguments: &Value) -> Outcome {
    let caller = caller(call)?;
    assert_live(call, &caller)?;
    Ok(json!({
        "sentMessage": arguments["message"],
        "message": "Shown to the user. Don't repeat it.",
    }))
}

/// A thread's title as a Markdown link label.
fn link_label(label: &str) -> String {
    let collapsed = label.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut escaped = String::new();
    let mut word_start = 0;
    for (index, c) in collapsed.char_indices() {
        if c == ' ' {
            word_start = index + 1;
        }
        if !"[]\\*_`~<&|$".contains(c) {
            escaped.push(c);
            continue;
        }
        // Renderers keep escapes inside an unfinished drive path as written.
        let word = &collapsed[word_start..index];
        let drive = word
            .as_bytes()
            .windows(3)
            .any(|at| at[0].is_ascii_alphabetic() && at[1] == b':' && at[2] == b'\\');
        if drive {
            escaped.push_str(&format!("&#{};", u32::from(c)));
        } else {
            escaped.push('\\');
            escaped.push(c);
        }
    }
    escaped
}

pub(super) fn thread_link(environment_id: &str, thread_id: &str, title: &str) -> String {
    let href = format!("ocean-thread://v2/{environment_id}/{thread_id}");
    let destination = if href.contains(['(', ')']) {
        format!("<{href}>")
    } else {
        href.clone()
    };
    let label = link_label(title);
    if label.is_empty() {
        format!("<{href}>")
    } else {
        format!("[{label}]({destination})")
    }
}

fn settled(shell: &Value) -> bool {
    shell["settledOverride"] == "settled"
}

/// Node's `isSnoozed`: a snooze the thread has not woken from.
pub(super) fn snoozed(shell: &Value, now: i64) -> bool {
    let Some(until) = epoch_ms(&shell["snoozedUntil"]).filter(|until| *until > now) else {
        return false;
    };
    let _ = until;
    let since = epoch_ms(&shell["snoozedAt"]);
    let request = &shell["pendingRuntimeRequest"];
    if request.is_object()
        && (request["kind"] != "user_input"
            || since.is_none_or(|since| {
                epoch_ms(&request["createdAt"]).is_some_and(|created| created > since)
            }))
    {
        return false;
    }
    let woke_on_error = shell["status"] == "failed"
        && since.is_none_or(|since| {
            epoch_ms(&shell["latestRunCompletedAt"]).is_some_and(|completed| completed > since)
        });
    !woke_on_error
}

/// The status a list shows: awaited background work keeps a thread live.
pub(super) fn status(shell: &Value) -> Value {
    if !shell["activityRunStatus"].is_null() {
        return shell["activityRunStatus"].clone();
    }
    if shell["status"] != "failed" {
        let holds = shell["pendingBackgroundTasks"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|task| {
                task["awaited"] == true
                    || matches!(text(task, "kind"), "subagent" | "background_task")
            });
        if holds {
            return json!("waiting");
        }
    }
    shell["status"].clone()
}

/// The first `max` UTF-16 units, without splitting a character.
fn prefix(text: &str, max: usize) -> &str {
    let mut units = 0;
    for (index, c) in text.char_indices() {
        units += c.len_utf16();
        if units > max {
            return &text[..index];
        }
    }
    text
}

pub(super) fn background_tasks(shell: &Value) -> Vec<Value> {
    shell["pendingBackgroundTasks"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|task| {
            let mut shown = Map::new();
            for key in ["taskId", "runId", "kind", "awaited"] {
                if let Some(value) = task.get(key) {
                    shown.insert(key.to_string(), value.clone());
                }
            }
            if let Some(description) = task["description"].as_str() {
                let description =
                    if description.encode_utf16().count() <= TASK_DESCRIPTION_MAX_CHARS {
                        description.to_string()
                    } else {
                        format!(
                            "{}...",
                            prefix(description, TASK_DESCRIPTION_MAX_CHARS - 3).trim_end()
                        )
                    };
                shown.insert("description".to_string(), Value::from(description));
            }
            if task["kind"] == "subagent"
                && let Some(child) = task.get("childThreadId")
            {
                shown.insert("childThreadId".to_string(), child.clone());
            }
            Value::Object(shown)
        })
        .collect()
}

/// The open pull requests a list previews, and how many there are.
pub(super) fn pull_requests(shell: &Value) -> (Vec<Value>, usize, usize) {
    let links: Vec<&Value> = shell["pullRequests"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|link| link["source"] != "stack-dismissed")
        .collect();
    let mut open: Vec<&Value> = links
        .iter()
        .copied()
        .filter(|link| {
            !matches!(
                link["snapshot"]["state"].as_str(),
                Some("merged" | "closed")
            )
        })
        .collect();
    let updated = |link: &Value| {
        let at = if link["snapshot"]["updatedAt"].is_string() {
            &link["snapshot"]["updatedAt"]
        } else {
            &link["linkedAt"]
        };
        epoch_ms(at).unwrap_or(0)
    };
    open.sort_by_key(|link| {
        std::cmp::Reverse((
            link.get("watch").is_some_and(|watch| !watch.is_null()),
            updated(link),
        ))
    });
    let shown = open
        .iter()
        .take(PULL_REQUEST_PREVIEW_LIMIT)
        .map(|link| {
            json!({
                "host": text(link, "host").trim().to_lowercase(),
                "repository": link["repository"],
                "number": link["number"],
                "url": link["url"],
                "source": link["source"],
                "state": link["snapshot"]["state"],
                "watching": link.get("watch").is_some_and(|watch| !watch.is_null()),
                "watchStartedAt": link["watch"]["startedAt"],
            })
        })
        .collect();
    (shown, links.len(), open.len())
}

fn list_item(environment_id: &str, shell: &Value, now: i64, groups: bool) -> Value {
    let (pull_requests, count, open) = pull_requests(shell);
    let snoozed = snoozed(shell, now);
    let mut item = json!({
        "threadId": shell["id"],
        "projectId": shell["projectId"],
        "title": shell["title"],
        "link": thread_link(environment_id, text(shell, "id"), text(shell, "title")),
        "createdBy": shell["createdBy"],
        "creationSource": shell["creationSource"],
        "status": status(shell),
        "latestRunId": shell["latestRunId"],
        "providerInstanceId": shell["modelSelection"]["instanceId"],
        "model": shell["modelSelection"]["model"],
        "runtimeMode": shell["runtimeMode"],
        "interactionMode": shell["interactionMode"],
        "linkedPullRequest": shell["linkedPullRequest"],
        "pullRequests": pull_requests,
        "pullRequestCount": count,
        "openPullRequestCount": open,
        "settled": settled(shell),
        "settledAt": if settled(shell) { shell["settledAt"].clone() } else { Value::Null },
        "snoozed": snoozed,
        "snoozedUntil": if snoozed { shell["snoozedUntil"].clone() } else { Value::Null },
        "pinned": !shell["pinnedAt"].is_null(),
        "blockedOnThreadWait": shell["blockedOnThreadWait"] == true,
        "pendingBackgroundTasks": background_tasks(shell),
        "waitingForInput": !shell["pendingRuntimeRequest"].is_null(),
        "parentThreadId": shell["lineage"]["parentThreadId"],
        "relationshipToParent": shell["lineage"]["relationshipToParent"],
        "itemCount": shell["visibleItemCount"],
        "createdAt": shell["createdAt"],
        "updatedAt": shell["updatedAt"],
    });
    if groups && !shell["group"].is_null() {
        item["group"] = shell["group"].clone();
    }
    if shell["lineage"]["relationshipToParent"] == "subagent"
        && shell["creationSource"] == "provider"
    {
        item["readOnly"] = json!(true);
    }
    if shell["handoff"]["state"] == "departed" {
        item["movedTo"] = json!({
            "environmentId": shell["handoff"]["environmentId"],
            "label": shell["handoff"]["label"],
            "threadId": shell["handoff"]["threadId"],
        });
    }
    if !shell["delegatedFrom"].is_null() {
        item["delegatedFrom"] = shell["delegatedFrom"].clone();
    }
    if !shell["archivedAt"].is_null() {
        item["archivedAt"] = shell["archivedAt"].clone();
    }
    item
}

fn fold(text: &str) -> String {
    let lower = text.to_lowercase();
    let mut folded = String::new();
    for c in lower.chars() {
        let latin = matches!(u32::from(c), 0xC0..=0x24F | 0x1E00..=0x1EFF);
        if latin {
            folded.push_str(&fold_latin(&c.to_string()));
        } else {
            folded.push(c);
        }
    }
    folded.replace('ς', "σ")
}

pub(super) fn list(call: &Call<'_>, arguments: &Value) -> Outcome {
    let caller = caller(call)?;
    let all = arguments["allProjects"] == true;
    let project = (!all).then(|| {
        argument(arguments, "projectId")
            .unwrap_or_else(|| text(&caller, "projectId"))
            .to_string()
    });
    if !all && let Some(wanted) = argument(arguments, "projectId") {
        let projects = super::context::store(call)?
            .read_projects()
            .map_err(|_| super::context::unavailable())?;
        if !projects
            .iter()
            .any(|project| project["id"] == wanted && project["deletedAt"].is_null())
        {
            return Err(Failure::orchestrator(
                "invalid_request",
                format!("Project {wanted} was not found."),
            ));
        }
    }
    let archived = arguments["archived"] == true;
    let location = if archived {
        ThreadLocation::Archived
    } else {
        ThreadLocation::Active
    };
    let subagents = arguments["includeSubagents"] != false;
    let statuses: Vec<&str> = arguments["statuses"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let title = argument(arguments, "titleContains").map(fold);
    let now = now_ms(call);
    let wanted_settled = arguments["settled"].as_bool();
    let wanted_snoozed = arguments["snoozed"].as_bool();
    let mut threads = shells(call, None, location)?;
    threads.retain(|shell| {
        let lineage = &shell["lineage"];
        let listed = if subagents {
            lineage["sideChat"] != true
        } else {
            lineage["relationshipToParent"] != "subagent"
                && lineage["sideChat"] != true
                && lineage["workflowStep"] != true
                && shell["delegatedFrom"].is_null()
        };
        listed
            && project
                .as_deref()
                .is_none_or(|project| shell["projectId"] == project)
            && wanted_settled.is_none_or(|wanted| settled(shell) == wanted)
            && title
                .as_deref()
                .is_none_or(|title| fold(text(shell, "title")).contains(title))
            && (statuses.is_empty()
                || status(shell)
                    .as_str()
                    .is_some_and(|status| statuses.contains(&status)))
            && wanted_snoozed.is_none_or(|wanted| snoozed(shell, now) == wanted)
    });
    // Newest change first, as Node orders them.
    threads.sort_by(|left, right| {
        (epoch_ms(&right["updatedAt"]), text(right, "id"))
            .cmp(&(epoch_ms(&left["updatedAt"]), text(left, "id")))
    });
    let total = threads.len();
    let cursor = arguments["cursor"].as_u64().unwrap_or(0) as usize;
    let limit = arguments["limit"]
        .as_u64()
        .map_or(DEFAULT_LIST_LIMIT, |limit| limit as usize);
    let groups = call.mcp.setting("threadGroupsEnabled") == true;
    let rows: Vec<Value> = threads
        .iter()
        .skip(cursor)
        .take(limit)
        .map(|shell| list_item(&call.mcp.environment_id, shell, now, groups))
        .collect();
    let current = caller["id"].clone();
    // The page ends with `null` or a cursor below `total`: count the wider.
    let envelope = |next: Value| {
        json!({
            "projectId": project, "currentThreadId": current, "total": total,
            "threads": [], "nextCursor": next,
        })
        .to_string()
        .len()
    };
    let mut bytes = envelope(Value::Null).max(envelope(json!(total)));
    let mut kept = 0;
    for row in &rows {
        bytes += row.to_string().len() + usize::from(kept > 0);
        if kept > 0 && bytes > RESULT_MAX_BYTES {
            break;
        }
        kept += 1;
    }
    // A page cut short for size resumes at the first thread left out.
    let resume = if kept < rows.len() {
        cursor + kept
    } else {
        cursor + limit
    };
    Ok(json!({
        "projectId": project,
        "currentThreadId": current,
        "threads": rows.into_iter().take(kept).collect::<Vec<_>>(),
        "nextCursor": (resume < total).then_some(resume),
        "total": total,
    }))
}

/// What `encodeURIComponent` leaves as it is.
pub(super) const COMPONENT: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'!')
    .remove(b'~')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')');

/// `ocean_thread_update`: rename, or ask for a new title.
pub(super) fn update(call: &Call<'_>, arguments: &Value) -> Outcome {
    let target = writable_thread(call, arguments)?;
    let thread_id = text(&target, "id").to_string();
    let action = text(arguments, "action");
    let key = argument(arguments, "clientRequestId")
        .map_or_else(|| uuid::Uuid::new_v4().to_string(), String::from);
    let part = |value: &str| percent_encoding::utf8_percent_encode(value, COMPONENT).to_string();
    let command_id = format!(
        "command:mcp:{}:thread-update:{}:{}:{}",
        part(&call.caller.credential_id),
        part(&thread_id),
        part(action),
        part(&key),
    );
    let mut command = json!({
        "type": "thread.metadata.update",
        "commandId": command_id,
        "threadId": thread_id,
    });
    if action == "regenerate_title" {
        command["regenerateTitle"] = json!(true);
    } else if let Some(title) = arguments["title"].as_str() {
        command["title"] = json!(super::queue::first_line(title).unwrap_or(title.trim()));
    }
    let dispatched = dispatch(call, command)?;
    let thread =
        super::context::shell(call, &thread_id)?.ok_or_else(super::context::unavailable)?;
    let retitle = &thread["titleRegeneration"];
    Ok(json!({
        "threadId": thread_id,
        "action": action,
        "commandId": command_id,
        "sequence": dispatched["sequence"],
        "title": thread["title"],
        "titleRegeneration": retitle.is_object().then(|| json!({
            "requestId": retitle["requestId"],
            "startedAt": retitle["startedAt"],
        })),
        "linkedPullRequest": thread["linkedPullRequest"],
        "updatedAt": thread["updatedAt"],
    }))
}

pub(super) fn organize(call: &Call<'_>, arguments: &Value) -> Outcome {
    let target = writable_thread(call, arguments)?;
    let thread_id = target["id"].clone();
    let action = text(arguments, "action");
    let mut command = json!({ "threadId": thread_id });
    match action {
        "snooze" => {
            command["type"] = json!("thread.snooze");
            command["snoozedUntil"] =
                json!(argument(arguments, "snoozedUntil").unwrap_or(INDEFINITE_SNOOZE_UNTIL));
        }
        "unsnooze" | "unsettle" => {
            command["type"] = json!(format!("thread.{action}"));
            command["reason"] = json!("user");
        }
        "mark_unread" => command["type"] = json!("thread.mark-unread"),
        "pin" => {
            command["type"] = json!("thread.pin");
            // At the top of the pinned threads, as a client places a pin.
            let first = shells(call, None, ThreadLocation::Active)?
                .iter()
                .filter(|shell| !shell["pinnedAt"].is_null())
                .filter_map(|shell| shell["pinOrderKey"].as_str().map(String::from))
                .min();
            if let Some(key) = super::pins::before(first.as_deref()) {
                command["orderKey"] = json!(key);
            }
        }
        "settle" | "archive" => {
            command["type"] = json!(format!("thread.{action}"));
            // An agent closing its own thread is mid-turn: it closes when the
            // turn ends.
            if target["id"] == call.caller.thread_id.as_str()
                && let Some(run) = target["activeRunId"].as_str()
            {
                super::pins::close_after_turn(call, action, &target, run)?;
                return Ok(match action {
                    "archive" => json!({ "archivesWhenTurnEnds": true }),
                    _ => json!({ "settlesWhenTurnEnds": true }),
                });
            }
        }
        other => command["type"] = json!(format!("thread.{other}")),
    }
    dispatch(call, command)
}
