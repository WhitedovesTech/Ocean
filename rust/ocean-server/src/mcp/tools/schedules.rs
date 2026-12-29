//! The scheduled task tools, over the service the app's own methods use.

use serde_json::{Value, json};
use unicode_segmentation::UnicodeSegmentation;

use super::{
    Call,
    context::{argument, assert_live, caller, shell, text, writes_environment},
    launch::{interaction_mode, runtime_mode},
    projects,
    queue::first_line,
    threads::{COMPONENT, thread_link},
};
use crate::{
    mcp::reply::{Failure, Outcome},
    scheduled::{self, ScheduledTasks},
};

pub(super) const NAMES: [&str; 4] = [
    "schedule_task",
    "list_scheduled_tasks",
    "delete_scheduled_task",
    "run_scheduled_task_now",
];

fn service<'a>(call: &Call<'a>) -> Result<&'a ScheduledTasks, Failure> {
    scheduled::tasks(call.state)
        .ok_or_else(|| Failure::failed("The operation could not be completed."))
}

fn all(call: &Call<'_>, doing: &str) -> Result<Vec<Value>, Failure> {
    service(call)?
        .list()
        .map(|list| list["tasks"].as_array().cloned().unwrap_or_default())
        .map_err(|error| Failure::failed(format!("Could not {doing}: {}", error.message)))
}

fn rank(mode: &str) -> u8 {
    match mode {
        "approval-required" => 0,
        "auto-accept-edits" => 1,
        "auto" => 2,
        _ => 3,
    }
}

/// The modes a task's runs execute at: its own, and its bound thread's.
fn run_modes(call: &Call<'_>, task: &Value) -> Result<Vec<Value>, Failure> {
    let mut modes = vec![task.clone()];
    if let Some(thread) = task["threadId"].as_str()
        && let Some(bound) = shell(call, thread)?.filter(|shell| shell["deletedAt"].is_null())
    {
        modes.push(bound);
    }
    Ok(modes)
}

/// A caller may change only a task whose runs stay within its own modes, so
/// editing a prompt cannot run work above its limits.
fn require_within(call: &Call<'_>, task: &Value, caller: &Value) -> Result<(), Failure> {
    for modes in run_modes(call, task)? {
        runtime_mode(
            text(caller, "runtimeMode"),
            modes["runtimeMode"].as_str(),
            None,
        )?;
        interaction_mode(
            text(caller, "interactionMode"),
            modes["interactionMode"].as_str(),
        )?;
    }
    Ok(())
}

fn thread_mode(task: &Value) -> &str {
    task["threadMode"].as_str().unwrap_or_else(|| {
        if task["threadId"].is_null() {
            "new_thread"
        } else {
            "continue"
        }
    })
}

/// A task as the tools show it. `webhook` is its address, for a caller allowed
/// to start its runs.
fn summary(task: &Value, may_run: bool) -> Value {
    let mode = thread_mode(task);
    let queued = task["lastRunQueued"] == true;
    let status =
        if task["lastRunStatus"] == "succeeded" && (queued || task["lastRunInProgress"] == true) {
            json!("running")
        } else {
            task["lastRunStatus"].clone()
        };
    let mut shown = json!({
        "scheduledTaskId": task["id"],
        "title": task["title"],
        "prompt": task["prompt"],
        "enabled": task["enabled"],
        "projectId": task["projectId"],
        "boundThreadId": task["threadId"],
        "freshSession": mode == "fresh_session",
        "sendMode": if mode == "continue" { task["sendMode"].clone() } else { json!("queue") },
        "schedule": task["schedule"],
        "nextRunAt": task["nextRunAt"],
        "lastRunStatus": status,
    });
    if queued {
        shown["lastRunQueued"] = json!(true);
    }
    let blocked = &task["blockedByPolicy"];
    let webhook = &task["webhook"];
    if may_run && blocked.is_null() && !webhook["url"].is_null() {
        shown["webhookUrl"] = webhook["url"].clone();
    }
    if webhook.is_object() {
        shown["webhookSignature"] = json!(if webhook["hasSecret"] == true {
            "set"
        } else {
            "none"
        });
    }
    if !blocked.is_null() {
        shown["blockedByPolicy"] = blocked.clone();
    }
    shown
}

/// The base a scheduled run's new worktree gets: the remote's default branch,
/// else a conventional one.
fn base_ref(root: &str) -> String {
    let exists = |name: &str| ocean_git::launch::has_commit(root, name).unwrap_or(false);
    let conventional = ["main", "master"];
    if let Some(remote) = ocean_git::worktrees::primary_remote(root) {
        let default = ocean_git::launch::default_branch(root, &remote)
            .ok()
            .flatten();
        // Fetch does not update a recorded HEAD, so it can outlive its branch.
        let found = default
            .iter()
            .map(String::as_str)
            .chain(conventional)
            .find(|branch| exists(&format!("refs/remotes/{remote}/{branch}")));
        if let Some(branch) = found {
            return format!("{remote}/{branch}");
        }
    }
    conventional
        .into_iter()
        .find(|branch| exists(&format!("refs/heads/{branch}")))
        .unwrap_or("main")
        .to_string()
}

fn workspace(call: &Call<'_>, bound: bool, project_id: &str) -> Result<Value, Failure> {
    if bound {
        return Ok(json!({ "type": "root" }));
    }
    let project = project(call, project_id)?;
    Ok(json!({
        "type": "worktree",
        "baseRef": base_ref(text(&project, "workspaceRoot")),
        "startFromOrigin": true,
    }))
}

fn project(call: &Call<'_>, id: &str) -> Result<Value, Failure> {
    projects::project(call, id)?
        .ok_or_else(|| Failure::invalid(format!("Project {id} was not found.")))
}

/// Node's `writingCaller`: a turn under way.
fn writing(call: &Call<'_>) -> Result<Value, Failure> {
    let caller = caller(call)?;
    assert_live(call, &caller)?;
    Ok(caller)
}

fn bound_elsewhere() -> Failure {
    Failure::invalid(
        "bindToCurrentThread binds to this thread, which belongs to a different project.",
    )
}

fn create(call: &Call<'_>, arguments: &Value) -> Outcome {
    let caller = writing(call)?;
    let (prompt, schedule) = (&arguments["prompt"], &arguments["schedule"]);
    if prompt.is_null() || schedule.is_null() {
        return Err(Failure::invalid(
            "A new scheduled task needs `prompt` and `schedule`.",
        ));
    }
    let project_id = argument(arguments, "projectId")
        .unwrap_or_else(|| text(&caller, "projectId"))
        .to_string();
    project(call, &project_id)?;
    let own = caller["projectId"] == project_id.as_str();
    let bind = arguments["bindToCurrentThread"].as_bool().unwrap_or(own);
    if bind && !own {
        return Err(bound_elsewhere());
    }
    let prompt = prompt.as_str().unwrap_or_default().trim();
    let derived: String = first_line(prompt)
        .unwrap_or_default()
        .graphemes(true)
        .take(80)
        .collect();
    let title = arguments["title"]
        .as_str()
        .and_then(first_line)
        .map(String::from)
        .unwrap_or_else(|| {
            if derived.is_empty() {
                "Scheduled task".to_string()
            } else {
                derived
            }
        });
    let command_id = argument(arguments, "clientRequestId").map(|key| {
        let part =
            |value: &str| percent_encoding::utf8_percent_encode(value, COMPONENT).to_string();
        format!(
            "command:mcp:{}:schedule-task:{}",
            part(&call.caller.credential_id),
            part(key),
        )
    });
    let mode = if arguments["freshSession"] == true {
        "fresh_session"
    } else if bind {
        "continue"
    } else {
        "new_thread"
    };
    let mut input = json!({
        "title": title,
        "prompt": prompt,
        "enabled": arguments["enabled"].as_bool().unwrap_or(true),
        "schedule": schedule,
        "projectId": project_id,
        "threadId": bind.then(|| caller["id"].clone()),
        "threadMode": mode,
        "workspaceStrategy": workspace(call, bind, &project_id)?,
        "modelSelection": caller["modelSelection"],
        "runtimeMode": caller["runtimeMode"],
        "interactionMode": caller["interactionMode"],
        "createdBy": "agent",
        "creationSource": "mcp",
        "createdFrom": { "threadId": caller["id"] },
    });
    if !arguments["sendMode"].is_null() {
        input["sendMode"] = arguments["sendMode"].clone();
    }
    if let Some(command_id) = &command_id {
        input["commandId"] = json!(command_id);
        // A replayed key rewrites the task it made, which its user may since
        // have raised or rebound.
        let made = format!("scheduled-task:{command_id}");
        if let Some(task) = all(call, "load scheduled task")?
            .iter()
            .find(|task| task["id"] == made.as_str())
        {
            require_within(call, task, &caller)?;
        }
    }
    let saved = service(call)?
        .upsert(&input)
        .map_err(|error| Failure::failed(format!("Could not schedule task: {}", error.message)))?;
    let task = &saved["task"];
    // The webhook's address only for a caller that may start its runs.
    let may_run = run_modes(call, task).is_ok_and(|modes| {
        modes.iter().all(|modes| {
            rank(text(modes, "runtimeMode")) <= rank(text(&caller, "runtimeMode"))
                && !(text(modes, "interactionMode") == "default"
                    && text(&caller, "interactionMode") == "plan")
        })
    });
    Ok(summary(task, may_run))
}

/// A task the caller may change.
fn changeable(call: &Call<'_>, id: &str, caller: &Value) -> Result<Value, Failure> {
    let task = all(call, "load scheduled task")?
        .into_iter()
        .find(|task| task["id"] == id)
        .ok_or_else(|| {
            Failure::orchestrator(
                "task_not_found",
                format!("Scheduled task {id} was not found."),
            )
        })?;
    require_within(call, &task, caller)?;
    Ok(task)
}

fn update(call: &Call<'_>, arguments: &Value) -> Outcome {
    let caller = writing(call)?;
    let id = argument(arguments, "scheduledTaskId").unwrap_or_default();
    let existing = changeable(call, id, &caller)?;
    let project_id = text(&existing, "projectId");
    let bind = arguments["bindToCurrentThread"].as_bool();
    let fresh = arguments["freshSession"].as_bool();
    if bind == Some(true) && caller["projectId"] != project_id {
        return Err(bound_elsewhere());
    }
    // A save keeps a bound thread unless the task goes back to new threads.
    if bind == Some(false) && fresh == Some(true) && !existing["threadId"].is_null() {
        return Err(Failure::invalid(
            "To move this task to a new thread with fresh sessions, first unbind it with bindToCurrentThread: false, then set freshSession: true in a second call.",
        ));
    }
    let thread_id = match bind {
        None => existing["threadId"].clone(),
        Some(true) => caller["id"].clone(),
        Some(false) => Value::Null,
    };
    // The workspace changes only with the binding, so unbinding cannot leave
    // runs in the shared checkout.
    let workspace_strategy = if thread_id.is_null() == existing["threadId"].is_null() {
        existing["workspaceStrategy"].clone()
    } else {
        workspace(call, !thread_id.is_null(), project_id)?
    };
    let held = thread_mode(&existing);
    let mode = if fresh.is_none() && bind.is_none() {
        held
    } else if fresh.unwrap_or(bind != Some(false) && held == "fresh_session") {
        "fresh_session"
    } else if thread_id.is_null() && (bind == Some(false) || held == "new_thread") {
        "new_thread"
    } else {
        "continue"
    };
    let or_held = |key: &str| {
        arguments
            .get(key)
            .filter(|value| !value.is_null())
            .unwrap_or(&existing[key])
            .clone()
    };
    let title = arguments["title"]
        .as_str()
        .and_then(first_line)
        .map_or_else(|| existing["title"].clone(), |title| json!(title));
    let mut input = json!({
        "id": existing["id"],
        "requireExisting": true,
        "title": title,
        "prompt": or_held("prompt"),
        "enabled": or_held("enabled"),
        "schedule": or_held("schedule"),
        "projectId": project_id,
        "threadId": thread_id,
        "threadMode": mode,
        "workspaceStrategy": workspace_strategy,
        "modelSelection": existing["modelSelection"],
        "runtimeMode": existing["runtimeMode"],
        "interactionMode": existing["interactionMode"],
        "createdBy": existing["createdBy"],
        "creationSource": existing["creationSource"],
    });
    // Omitted keeps the stored mode, which may be one only Settings offers.
    if !arguments["sendMode"].is_null() {
        input["sendMode"] = arguments["sendMode"].clone();
    }
    let saved = service(call)?.upsert(&input).map_err(|error| {
        Failure::failed(format!(
            "Could not update scheduled task: {}",
            error.message
        ))
    })?;
    Ok(summary(&saved["task"], false))
}

fn list(call: &Call<'_>, arguments: &Value) -> Outcome {
    let caller = caller(call)?;
    let project_id = argument(arguments, "projectId").unwrap_or_else(|| text(&caller, "projectId"));
    let wanted = argument(arguments, "scheduledTaskId");
    let tasks: Vec<Value> = all(call, "list scheduled tasks")?
        .iter()
        .filter(|task| {
            task["projectId"] == project_id && wanted.is_none_or(|wanted| task["id"] == wanted)
        })
        .map(|task| {
            let mut shown = summary(task, false);
            if wanted.is_none()
                && let Some(shown) = shown.as_object_mut()
            {
                shown.remove("prompt");
            }
            shown
        })
        .collect();
    Ok(json!({ "tasks": tasks }))
}

fn delete(call: &Call<'_>, arguments: &Value) -> Outcome {
    let caller = writing(call)?;
    let id = argument(arguments, "scheduledTaskId").unwrap_or_default();
    let existing = changeable(call, id, &caller)?;
    service(call)?
        .delete(&json!({ "id": existing["id"] }))
        .map_err(|error| {
            Failure::failed(format!(
                "Could not delete scheduled task: {}",
                error.message
            ))
        })?;
    Ok(json!({ "scheduledTaskId": existing["id"], "deleted": true }))
}

fn run_now(call: &Call<'_>, arguments: &Value) -> Outcome {
    writes_environment(call)?;
    let id = argument(arguments, "taskId").unwrap_or_default();
    let known = service(call)?
        .list()
        .map_err(|_| Failure::failed("The operation could not be completed."))?;
    if !known["tasks"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|task| task["id"] == id)
    {
        return Err(Failure::invalid("The scheduled task was not found."));
    }
    let (ran, thread_id) = service(call)?
        .run_now_with_thread(&json!({ "id": id }))
        .map_err(|error| Failure::failed(error.message))?;
    let task = &ran["task"];
    let mut result = summary(task, false);
    let mut shown = json!({
        "taskId": task["id"],
        "threadId": thread_id,
        "lastRunStatus": result["lastRunStatus"].take(),
    });
    if let Some(thread_id) = &thread_id {
        shown["link"] = json!(thread_link(&call.mcp.environment_id, thread_id, ""));
    }
    if task["lastRunQueued"] == true {
        shown["lastRunQueued"] = json!(true);
    }
    for key in ["lastRunError", "runCount", "nextRunAt"] {
        shown[key] = task[key].clone();
    }
    Ok(shown)
}

/// These wait on the store and on runs, so they leave the request's task.
pub(super) async fn call(call: &Call<'_>, name: &str, arguments: &Value) -> Outcome {
    let state = std::sync::Arc::clone(call.state);
    let mcp = std::sync::Arc::clone(call.mcp);
    let caller = call.caller.clone();
    let headers = call.headers.clone();
    let arguments = arguments.clone();
    let name = name.to_string();
    tokio::task::spawn_blocking(move || {
        let call = Call {
            state: &state,
            mcp: &mcp,
            caller: &caller,
            headers: &headers,
        };
        match name.as_str() {
            "schedule_task" if arguments["scheduledTaskId"].is_null() => create(&call, &arguments),
            "schedule_task" => update(&call, &arguments),
            "list_scheduled_tasks" => list(&call, &arguments),
            "delete_scheduled_task" => delete(&call, &arguments),
            _ => run_now(&call, &arguments),
        }
    })
    .await
    .map_err(|_| Failure::failed("The operation could not be completed."))?
}
