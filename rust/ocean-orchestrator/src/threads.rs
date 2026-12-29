//! `thread.create`.

use serde_json::{Map, Value, json};

use crate::{
    Emitter, Env, Refusal, State, emit::Meta, messages, not_supported, rejected, rules::*,
};

pub(crate) fn create(
    state: &dyn State,
    command: &Value,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    let thread_id = text(command, "threadId");
    // Tombstones reserve their ids too; recreating one would overwrite its history.
    if state.thread(thread_id)?.is_some() {
        return Err(rejected(format!(
            "Thread {thread_id} already exists. Use a new thread id."
        )));
    }
    if set(command, "importedNativeThread") {
        return Err(not_supported("importing a native thread"));
    }
    let now = env.now_iso();
    let instance_id = command
        .get("modelSelection")
        .map(|selection| text(selection, "instanceId"))
        .unwrap_or("")
        .to_string();

    let mut thread = Map::new();
    let copy = |thread: &mut Map<String, Value>, key: &str| {
        if let Some(value) = command.get(key) {
            thread.insert(key.to_string(), value.clone());
        }
    };
    copy(&mut thread, "createdBy");
    copy(&mut thread, "creationSource");
    thread.insert("id".to_string(), json!(thread_id));
    copy(&mut thread, "projectId");
    copy(&mut thread, "title");
    if flag(command, "titleRenamed") {
        thread.insert("titleRenamed".to_string(), json!(true));
    }
    thread.insert("providerInstanceId".to_string(), json!(instance_id));
    for key in [
        "modelSelection",
        "runtimeMode",
        "interactionMode",
        "branch",
        "worktreePath",
        "toolOverrides",
    ] {
        copy(&mut thread, key);
    }
    // Clients hide groups while the setting is off; a thread one still asks to group starts ungrouped.
    if env.settings.thread_groups_enabled && set(command, "group") {
        copy(&mut thread, "group");
    }
    thread.insert("activeProviderThreadId".to_string(), Value::Null);
    let pull_requests: Vec<Value> = command
        .get("reviewPullRequest")
        .filter(|review| !review.is_null())
        .map(|review| {
            let mut link = review.clone();
            if let Some(link) = link.as_object_mut() {
                link.insert("source".to_string(), json!("agent"));
                link.insert("reviewTarget".to_string(), json!(true));
                link.insert("linkedAt".to_string(), json!(now));
                link.insert("snapshot".to_string(), Value::Null);
                link.insert("stack".to_string(), Value::Null);
            }
            link
        })
        .into_iter()
        .collect();
    thread.insert("pullRequests".to_string(), json!(pull_requests));
    copy(&mut thread, "linkOrigin");
    // Only stamped work names a remote parent, so a client cannot claim one.
    if set(command, "linkOrigin") && set(command, "delegatedFrom") {
        copy(&mut thread, "delegatedFrom");
    } else {
        copy(&mut thread, "launchedFrom");
    }
    copy(&mut thread, "workflowRun");
    let mut lineage = json!({
        "parentThreadId": null,
        "relationshipToParent": null,
        "rootThreadId": thread_id,
    });
    if set(command, "workflowRun") {
        lineage["workflowStep"] = json!(true);
    }
    thread.insert("lineage".to_string(), lineage);
    thread.insert("forkedFrom".to_string(), Value::Null);
    thread.insert("createdAt".to_string(), json!(now));
    thread.insert("updatedAt".to_string(), json!(now));
    for key in [
        "archivedAt",
        "settledOverride",
        "settledAt",
        "snoozedUntil",
        "snoozedAt",
        "lastVisitedAt",
        "deletedAt",
    ] {
        thread.insert(key.to_string(), Value::Null);
    }
    let thread = Value::Object(thread);
    emit.event(
        env,
        "thread.created",
        thread_id,
        Meta::provider(&instance_id),
        thread.clone(),
    );
    if let Some(initial) = initial_message(command) {
        messages::dispatch_to(state, &initial, thread, env, emit)?;
    }
    Ok(())
}

/// The message a `thread.create` starts with, as a dispatch of its own.
fn initial_message(command: &Value) -> Option<Value> {
    let mut message = command
        .get("initialMessage")
        .filter(|m| !m.is_null())?
        .as_object()?
        .clone();
    let strategy = message.remove("workspaceStrategy");
    message.insert("type".to_string(), json!("message.dispatch"));
    for (key, from) in [
        ("commandId", "commandId"),
        ("threadId", "threadId"),
        ("modelSelection", "modelSelection"),
        ("createdBy", "createdBy"),
        ("creationSource", "creationSource"),
    ] {
        if let Some(value) = command.get(from) {
            message.insert(key.to_string(), value.clone());
        }
    }
    message.insert(
        "dispatchMode".to_string(),
        match strategy {
            Some(strategy) => json!({ "type": "defer_start", "workspaceStrategy": strategy }),
            None => json!({ "type": "start_immediately" }),
        },
    );
    Some(Value::Object(message))
}
