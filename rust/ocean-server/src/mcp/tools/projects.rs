//! The project tools: Node's `toolkits/project`, over the commands
//! `projects.mutate` and the clone method run.

use std::{
    path::Path,
    sync::{Arc, atomic::AtomicBool},
};

use serde_json::{Map, Value, json};

use super::{
    Call,
    context::{chat, store, text, unavailable as unreadable, writes_environment},
    models,
    settings_of::Settings,
};
use crate::{
    managed_folders,
    mcp::reply::{Failure, Outcome},
    project_clones, project_commands,
    project_commands::ProjectError,
    repo_identity, source_control,
};

pub(super) const NAMES: [&str; 6] = [
    "ocean_project_list",
    "ocean_project_read",
    "ocean_project_create",
    "ocean_project_update",
    "ocean_project_delete",
    "ocean_project_clone",
];

const DEFAULT_LIMIT: u64 = 20;
const MAX_LIMIT: u64 = 100;
/// The fields where `null` clears a value; elsewhere it says nothing.
const CLEARABLE: [&str; 4] = [
    "defaultModelSelection",
    "projectIcon",
    "faviconPath",
    "defaultThreadEnvMode",
];

fn not_found() -> Failure {
    Failure::invalid("The project was not found.")
}

fn operation() -> Failure {
    Failure::failed("The operation could not be completed.")
}

fn settings(call: &Call<'_>) -> Settings {
    Settings::new(&call.state.settings.snapshot().settings)
}

/// One that is not deleted.
pub(super) fn project(call: &Call<'_>, id: &str) -> Result<Option<Value>, Failure> {
    let writer = &chat(call)?.writer;
    project_commands::one(writer, id).map_err(|_| operation())
}

/// As clients see it: with the repository it is in.
fn identified(mut project: Value) -> Value {
    project["repositoryIdentity"] =
        repo_identity::wire(text(&project, "workspaceRoot")).unwrap_or(Value::Null);
    project
}

/// A project just made: Node looks for its icon afterwards.
fn made(call: &Call<'_>, project: Value) -> Value {
    let mut project = saved(call, project);
    project["faviconPath"] = Value::Null;
    project
}

/// With the model, actions and pulling that new threads use.
fn saved(call: &Call<'_>, project: Value) -> Value {
    let mut project = identified(project);
    settings(call).apply(&mut project);
    project
}

fn refused(call: &Call<'_>, error: ProjectError, id: &str, root: Option<&str>) -> Failure {
    let taken = root.is_some_and(|root| {
        chat(call)
            .ok()
            .and_then(|chat| chat.project_at(root))
            .is_some_and(|other| other != id)
    });
    if taken {
        return Failure::invalid("The workspace is already registered to a project.");
    }
    match error {
        ProjectError::Refused(text) if text.ends_with("is not empty.") => {
            Failure::invalid("The project is not empty; force=true is required to delete it.")
        }
        ProjectError::Refused(text) => Failure::invalid(text),
        ProjectError::Unsupported(_) => Failure::invalid(error.message()),
        ProjectError::Failed => operation(),
    }
}

/// The mutation a call asks for, without the arguments that say nothing.
fn mutation(arguments: &Value, kind: &str, command_id: &str, project_id: &str) -> Value {
    let mut fields: Map<String, Value> = arguments.as_object().cloned().unwrap_or_default();
    fields.remove("environmentId");
    fields.retain(|key, value| !value.is_null() || CLEARABLE.contains(&key.as_str()));
    if let Some(selection) = fields.get_mut("defaultModelSelection") {
        *selection = models::decoded(selection);
    }
    fields.insert("type".into(), json!(kind));
    fields.insert("commandId".into(), json!(command_id));
    fields.insert("projectId".into(), json!(project_id));
    Value::Object(fields)
}

fn mutate(call: &Call<'_>, mutation: &Value) -> Result<Value, Failure> {
    let id = text(mutation, "projectId").to_string();
    if !project_commands::is_mutation(mutation) {
        return Err(Failure::invalid("Invalid project fields."));
    }
    chat(call)?
        .change_project(&call.state.settings, mutation)
        .map_err(|error| refused(call, error, &id, mutation["workspaceRoot"].as_str()))
}

fn command_id() -> String {
    format!("mcp:{}", uuid::Uuid::new_v4())
}

fn list(call: &Call<'_>, arguments: &Value) -> Outcome {
    super::context::caller(call)?;
    let cursor = arguments["cursor"].as_u64().unwrap_or(0) as usize;
    let limit = arguments["limit"]
        .as_u64()
        .unwrap_or(DEFAULT_LIMIT)
        .min(MAX_LIMIT) as usize;
    let all = project_commands::listed(&chat(call)?.writer).map_err(|_| operation())?;
    let total = all.len();
    let page: Vec<Value> = all
        .into_iter()
        .skip(cursor)
        .take(limit)
        .map(|project| saved(call, project))
        .collect();
    Ok(json!({
        "projects": page,
        "nextCursor": (cursor + limit < total).then_some(cursor + limit),
    }))
}

fn read(call: &Call<'_>, arguments: &Value) -> Outcome {
    super::context::caller(call)?;
    let project = project(call, text(arguments, "projectId").trim())?.ok_or_else(not_found)?;
    Ok(saved(call, project))
}

fn create(call: &Call<'_>, arguments: &Value) -> Outcome {
    writes_environment(call)?;
    let model = &arguments["defaultModelSelection"];
    let filled = |key: &str| {
        arguments[key]
            .as_array()
            .is_some_and(|list| !list.is_empty())
    };
    if arguments["workspaceRoot"].is_null() {
        if filled("scripts")
            || filled("trackedFolders")
            || !arguments["createWorkspaceRootIfMissing"].is_null()
            || !model.is_null()
        {
            return Err(Failure::invalid(
                "A project started from its title takes only a title; set scripts or defaultModelSelection afterwards with ocean_project_update.",
            ));
        }
        let state_dir = call.state.settings.state_dir().ok_or_else(operation)?;
        let created = managed_folders::create_named(
            chat(call)?,
            &call.state.settings,
            &state_dir,
            text(arguments, "title").trim(),
        )
        .map_err(|error| Failure::failed(text(&error, "message")))?;
        let id = text(&created, "projectId").to_string();
        let mut project = made(call, project(call, &id)?.ok_or_else(operation)?);
        if let Some(error) = created["commitError"].as_str() {
            project["commitError"] = json!(error);
        }
        return Ok(project);
    }
    if !model.is_null() {
        return Err(Failure::invalid(
            "Creating a project does not set its default model; set defaultModelSelection afterwards with ocean_project_update.",
        ));
    }
    let id = command_id();
    let mut mutation = mutation(arguments, "project.create", &id, &id);
    if let Some(fields) = mutation.as_object_mut() {
        fields.remove("defaultModelSelection");
    }
    let created = mutate(call, &mutation)?;
    Ok(made(call, created))
}

fn update(call: &Call<'_>, arguments: &Value) -> Outcome {
    writes_environment(call)?;
    let id = text(arguments, "projectId").trim().to_string();
    project(call, &id)?.ok_or_else(not_found)?;
    let updated = mutate(
        call,
        &mutation(arguments, "project.update", &command_id(), &id),
    )?;
    Ok(saved(call, updated))
}

/// Deleting removes the project and its threads; its folder is not touched.
fn delete(call: &Call<'_>, arguments: &Value) -> Outcome {
    writes_environment(call)?;
    let id = text(arguments, "projectId").trim().to_string();
    let found = project(call, &id)?;
    let scratch = call
        .state
        .settings
        .state_dir()
        .and_then(|state_dir| managed_folders::offered(&state_dir).0);
    if let (Some(found), Some(scratch)) = (&found, scratch)
        && Path::new(text(found, "workspaceRoot")) == Path::new(&scratch)
    {
        return Err(Failure::invalid(
            "\"No project\" is the built-in scratch project and cannot be deleted through MCP. The user can remove it in Settings.",
        ));
    }
    found.ok_or_else(not_found)?;
    let deleted = mutate(
        call,
        &mutation(arguments, "project.delete", &command_id(), &id),
    )?;
    project_clones::discard(&id);
    Ok(identified(deleted))
}

async fn clone(call: &Call<'_>, arguments: &Value) -> Outcome {
    writes_environment(call)?;
    let mut payload = arguments.as_object().cloned().unwrap_or_default();
    payload.remove("environmentId");
    payload.retain(|_, value| !value.is_null());
    let payload = Value::Object(payload);
    let state = Arc::clone(call.state);
    let cloned = tokio::task::spawn_blocking(move || {
        source_control::clone_repository(&state, &payload, &AtomicBool::new(false))
    })
    .await
    .map_err(|_| operation())?;
    cloned.map_err(|error| Failure::failed(text(&error, "detail")))
}

pub(super) async fn call(call: &Call<'_>, name: &str, arguments: &Value) -> Outcome {
    // A store that cannot be read is told apart from a project that is not there.
    store(call).map_err(|_| unreadable())?;
    match name {
        "ocean_project_list" => list(call, arguments),
        "ocean_project_read" => read(call, arguments),
        "ocean_project_create" => create(call, arguments),
        "ocean_project_update" => update(call, arguments),
        "ocean_project_delete" => delete(call, arguments),
        _ => clone(call, arguments).await,
    }
}
