//! `create_threads`: new top-level threads in the caller's checkout, as
//! `OrchestratorMcpService.createThreads`.

use percent_encoding::utf8_percent_encode;
use serde_json::{Value, json};
use unicode_segmentation::UnicodeSegmentation as _;

use super::{
    Call,
    context::{argument, assert_live, caller, chat, store, text, unavailable},
    delegation,
    launch::{self, interaction_mode, runtime_mode},
    projects,
    queue::first_line,
    settings_of::Settings,
    threads::{COMPONENT, thread_link},
};
use crate::mcp::reply::{Failure, Outcome};

pub(super) const NAME: &str = "create_threads";

/// The longest title taken from a prompt, in UTF-16 units as Node counts.
const TITLE_UNITS: usize = 80;

fn title(parent: &str, asked: &Value, index: usize) -> String {
    let detail = asked["title"].as_str().and_then(first_line).or_else(|| {
        let prompt = asked["prompt"].as_str()?.trim();
        prompt
            .split(['\r', '\n', '\u{2028}', '\u{2029}'])
            .next()
            .map(str::trim)
            .filter(|line| !line.is_empty())
    });
    let Some(detail) = detail else {
        return format!("{parent} thread {}", index + 1);
    };
    if detail.encode_utf16().count() <= TITLE_UNITS {
        return detail.to_string();
    }
    let mut units = 0;
    let kept: String = detail
        .graphemes(true)
        .take_while(|grapheme| {
            units += grapheme.encode_utf16().count();
            units <= TITLE_UNITS - 3
        })
        .collect();
    format!("{kept}...")
}

/// The thread's runs, oldest first.
fn runs(call: &Call<'_>, thread_id: &str) -> Result<Vec<Value>, Failure> {
    let (_, records) = store(call)?
        .read_thread_snapshot(thread_id)
        .map_err(|_| unavailable())?
        .ok_or_else(unavailable)?;
    Ok(records["runs"].as_array().cloned().unwrap_or_default())
}

pub(super) async fn call(call: &Call<'_>, arguments: &Value) -> Outcome {
    let parent = caller(call)?;
    assert_live(call, &parent)?;
    let (parent_run, parent_node) = delegation::parent_run(call, &parent).map_err(|_| {
        Failure::orchestrator(
            "parent_not_active",
            "Thread creation requires an active run owned by this MCP provider session.",
        )
    })?;
    let project_id = text(&parent, "projectId");
    let folder = match parent["worktreePath"].as_str() {
        Some(path) => Some(path.to_string()),
        None => projects::project(call, project_id)?
            .map(|project| text(&project, "workspaceRoot").to_string()),
    };
    let key = argument(arguments, "clientRequestId")
        .map_or_else(|| uuid::Uuid::new_v4().to_string(), String::from);
    let part = |value: &str| utf8_percent_encode(value, COMPONENT).to_string();
    let (namespace, key) = (part(&call.caller.credential_id), part(&key));
    let engine = chat(call)?.engine.clone();
    let mut created = Vec::new();
    for (index, request) in arguments["threads"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        let command_id =
            |operation: &str| format!("command:mcp:{namespace}:{operation}:{key}:{index}");
        let thread_id = format!("thread:mcp:{namespace}:{key}:{index}");
        let replay = engine.has_receipt(&command_id("create-thread"));
        let committed = if replay {
            super::context::shell(call, &thread_id)?
        } else {
            None
        };
        // A repeat keeps the instance the first call settled on.
        let mut asked = request["target"].clone();
        if let Some(instance) = committed
            .as_ref()
            .and_then(|thread| thread["modelSelection"]["instanceId"].as_str())
        {
            if asked.is_null() {
                asked = json!({});
            }
            asked["providerInstanceId"] = json!(instance);
        }
        let chosen = delegation::target(call, &parent, &asked, folder.as_deref(), replay)?;
        let instance = text(&chosen.selection, "instanceId").to_string();
        let mode = runtime_mode(
            text(&parent, "runtimeMode"),
            request["runtimeMode"].as_str(),
            Some((&instance, &chosen.supported_modes)),
        )?;
        let interaction = interaction_mode(
            text(&parent, "interactionMode"),
            request["interactionMode"].as_str(),
        )?;
        if !replay
            && !Settings::new(&call.state.settings.snapshot().settings)
                .instance_enabled(project_id, &instance)
        {
            return Err(Failure::invalid(format!(
                "Provider instance \"{instance}\" is disabled for project {project_id}."
            )));
        }
        let refused = |step: &str, error: &str| {
            Failure::failed(format!("Unable to {step} thread {}: {error}", index + 1))
        };
        let prompt = request["prompt"].as_str();
        let message = prompt.map(|prompt| {
            json!({
                "senderThreadId": call.caller.thread_id,
                "messageId": format!("message:mcp:{namespace}:{key}:{index}"),
                "text": prompt,
                "attachments": [],
            })
        });
        let mut command = json!({
            "type": "thread.create",
            "createdBy": "agent",
            "creationSource": "mcp",
            "commandId": command_id("create-thread"),
            "threadId": thread_id,
            "projectId": project_id,
            "title": title(text(&parent, "title"), request, index),
            "modelSelection": chosen.selection,
            "runtimeMode": mode,
            "interactionMode": interaction,
            "branch": parent["branch"],
            "worktreePath": parent["worktreePath"],
            "launchedFrom": { "threadId": call.caller.thread_id },
        });
        if request["title"]
            .as_str()
            .is_some_and(|title| !title.trim().is_empty())
        {
            command["titleRenamed"] = json!(true);
        }
        for key in ["toolOverrides", "linkOrigin"] {
            if !parent[key].is_null() {
                command[key] = parent[key].clone();
            }
        }
        if let Some(message) = &message {
            command["initialMessage"] = message.clone();
        }
        engine
            .dispatch(command)
            .map_err(|error| refused("create", &error.to_string()))?;
        let made = super::context::shell(call, &thread_id)?.ok_or_else(unavailable)?;
        // A replayed creation that carried no prompt has no run yet.
        if let Some(mut message) = message
            && runs(call, &thread_id)?.is_empty()
        {
            message["type"] = json!("message.dispatch");
            message["createdBy"] = json!("agent");
            message["creationSource"] = json!("mcp");
            message["commandId"] = json!(command_id("dispatch-thread"));
            message["threadId"] = json!(thread_id);
            message["modelSelection"] = made["modelSelection"].clone();
            message["dispatchMode"] = json!({ "type": "start_immediately" });
            engine
                .dispatch(message)
                .map_err(|error| refused("start", &error.to_string()))?;
        }
        let run = runs(call, &thread_id)?.pop();
        engine
            .dispatch(json!({
                "type": "thread.created.record",
                "commandId": command_id("record-created-thread"),
                "parentThreadId": call.caller.thread_id,
                "parentRunId": parent_run,
                "parentNodeId": parent_node,
                "targetThreadId": thread_id,
                "targetRunId": run.as_ref().map(|run| run["id"].clone()),
            }))
            .map_err(|error| {
                Failure::failed(format!(
                    "Unable to record thread {} in the parent timeline: {error}",
                    index + 1
                ))
            })?;
        // A retry leaves the thread's group to the user.
        if !replay {
            launch::group_with_caller(call, &thread_id);
        }
        let name = text(&made, "title");
        created.push(json!({
            "threadId": thread_id,
            "link": thread_link(&call.mcp.environment_id, &thread_id, name),
            "runId": run.as_ref().map(|run| run["id"].clone()),
            "status": run.as_ref().map_or_else(|| json!("idle"), |run| run["status"].clone()),
            "title": name,
            "createdBy": made["createdBy"],
            "creationSource": made["creationSource"],
            "providerInstanceId": made["modelSelection"]["instanceId"],
            "model": made["modelSelection"]["model"],
        }));
    }
    Ok(json!({ "threads": created }))
}
