//! `delegate_task`, `task_status` and `task_cancel`, as
//! `OrchestratorMcpService.ts`: the engine starts, answers about and stops the
//! child; this chooses its agent.

use std::sync::Arc;

use ocean_git::{launch as git, refs};
use percent_encoding::utf8_percent_encode;
use serde_json::{Value, json};

use super::{
    Call,
    context::{argument, assert_live, caller, chat, store, text, unavailable},
    launch::{interaction_mode, runtime_mode},
    models,
    queue::first_line,
    settings_of::Settings,
    threads::{COMPONENT, thread_link},
};
use crate::{
    launch_worktree,
    mcp::reply::{Failure, Outcome},
    orchestrator::engine::Engine,
};

pub(super) const NAMES: [&str; 3] = ["delegate_task", "task_status", "task_cancel"];

const ENDED: [&str; 4] = ["completed", "failed", "cancelled", "interrupted"];

fn stable(call: &Call<'_>, operation: &str, key: &str) -> String {
    let part = |value: &str| utf8_percent_encode(value, COMPONENT).to_string();
    format!(
        "command:mcp:{}:{}:{}",
        part(&call.caller.credential_id),
        part(operation),
        part(key),
    )
}

/// The engine's refusal, already worded as Node's.
fn refused(error: &Value) -> Failure {
    Failure::orchestrator(
        error["code"].as_str().unwrap_or("orchestration_error"),
        text(error, "message"),
    )
}

/// The result as the tools answer: the engine gives the child's title where
/// the agent gets a link.
fn shown(call: &Call<'_>, mut result: Value) -> Value {
    if let Some(fields) = result.as_object_mut() {
        let title = fields.remove("childThreadTitle").unwrap_or(Value::Null);
        if let Some(child) = fields.get("childThreadId").and_then(Value::as_str) {
            let link = thread_link(
                &call.mcp.environment_id,
                child,
                title.as_str().unwrap_or_default(),
            );
            fields.insert("link".into(), json!(link));
        }
    }
    result
}

async fn read(call: &Call<'_>, engine: &Arc<Engine>, task_id: &str, waited: bool) -> Outcome {
    engine
        .task_result(json!({
            "parentThreadId": call.caller.thread_id,
            "taskId": task_id,
            "providerInstanceId": call.caller.instance_id,
            "acknowledge": true,
            "waitTimedOut": waited,
            "acknowledgeCommandId": stable(call, "task-status-acknowledge", task_id),
        }))
        .await
        .map(|result| shown(call, result))
        .map_err(|error| refused(&error))
}

/// A wait that is given up, or ends before the task does, leaves the parent to
/// be woken when it does.
struct Wake {
    engine: Arc<Engine>,
    command: Value,
    owed: bool,
}

impl Drop for Wake {
    fn drop(&mut self) {
        if self.owed
            && let Err(error) = self.engine.dispatch(self.command.clone())
        {
            eprintln!("could not set a delegated task to wake its parent: {error}");
        }
    }
}

async fn wait(
    call: &Call<'_>,
    engine: &Arc<Engine>,
    task_id: &str,
    key: &str,
    timeout: Option<u64>,
) -> Outcome {
    let mut wake = Wake {
        engine: engine.clone(),
        command: json!({
            "type": "delegated_task.wake-policy",
            "commandId": stable(call, "delegate-task-wake-policy", key),
            "parentThreadId": call.caller.thread_id,
            "taskId": task_id,
            "completionWake": "always",
        }),
        owed: true,
    };
    let mut input = json!({
        "parentThreadId": call.caller.thread_id,
        "taskId": task_id,
        "providerInstanceId": call.caller.instance_id,
        "acknowledgeCommandId": stable(call, "task-status-acknowledge", task_id),
    });
    if let Some(timeout) = timeout {
        input["timeoutMs"] = json!(timeout);
    }
    let result = engine
        .wait_for_task(input)
        .await
        .map_err(|error| refused(&error))?;
    wake.owed = !ENDED.contains(&text(&result, "status"));
    drop(wake);
    Ok(shown(call, result))
}

/// Why a provider cannot run a child task, in Node's words.
pub(super) fn constraints(provider: &Value) -> Vec<String> {
    let mut found = Vec::new();
    if provider["availability"] == "unavailable" {
        found.push(
            provider["unavailableReason"]
                .as_str()
                .unwrap_or("Provider driver is unavailable.")
                .to_string(),
        );
    }
    if provider["enabled"] != true {
        // Disabled snapshots hold placeholders for the rest.
        found.push("Provider instance is disabled.".to_string());
        return found;
    }
    if provider["installed"] != true {
        found.push("Provider executable is not installed.".to_string());
    }
    if matches!(provider["status"].as_str(), Some("error" | "disabled")) {
        found.push(provider["message"].as_str().map_or_else(
            || format!("Provider status is {}.", text(provider, "status")),
            String::from,
        ));
    }
    if provider["auth"]["status"] == "unauthenticated" {
        found.push("Provider is not authenticated.".to_string());
    }
    found
}

fn unavailable_provider(message: String) -> Failure {
    Failure::orchestrator("provider_unavailable", message)
}

/// The user's top starred model on the instance, else their top visible one.
fn default_model(saved: &Settings, provider: &Value) -> Option<String> {
    let instance = text(provider, "instanceId");
    let models = provider["models"].as_array()?;
    let preferences = &saved.get("providerModelPreferences")[instance];
    let listed = |key: &str| preferences[key].as_array().cloned().unwrap_or_default();
    let (hidden, order) = (listed("hiddenModels"), listed("modelOrder"));
    let mut visible: Vec<&Value> = models
        .iter()
        .filter(|model| {
            model["isCustom"] == true || !hidden.iter().any(|slug| *slug == model["slug"])
        })
        .collect();
    visible.sort_by_key(|model| {
        order
            .iter()
            .position(|slug| *slug == model["slug"])
            .unwrap_or(order.len())
    });
    let favorites = saved
        .get("favorites")
        .as_array()
        .cloned()
        .unwrap_or_default();
    let starred = |model: &Value| {
        favorites.iter().any(|favorite| {
            favorite["provider"] == instance
                && (favorite["model"] == model["slug"]
                    || model["aliases"]
                        .as_array()
                        .is_some_and(|aliases| aliases.contains(&favorite["model"])))
        })
    };
    visible
        .iter()
        .find(|model| starred(model))
        .or_else(|| visible.first())
        .copied()
        .or_else(|| models.first())
        .and_then(|model| model["slug"].as_str().map(String::from))
}

pub(super) struct Target {
    pub(super) selection: Value,
    pub(super) supported_modes: Value,
}

/// Node's `resolveTarget`: the instance, model and options of a child, from
/// what was asked and what the parent runs.
pub(super) fn target(
    call: &Call<'_>,
    parent: &Value,
    asked: &Value,
    folder: Option<&str>,
    replay: bool,
) -> Result<Target, Failure> {
    let saved = Settings::new(&call.state.settings.snapshot().settings);
    let project_id = text(parent, "projectId");
    let inherited = &parent["modelSelection"];
    let providers = models::providers(call);
    let driver = asked["driverKind"].as_str();
    let mut instance = asked["providerInstanceId"].as_str().map(String::from);
    if instance.is_none()
        && let Some(driver) = driver
    {
        let candidates: Vec<&Value> = providers
            .iter()
            .filter(|provider| provider["driver"] == driver)
            .collect();
        if candidates.is_empty() {
            return Err(unavailable_provider(format!(
                "No V2 provider adapter is registered for driver {driver}."
            )));
        }
        let mut healthy: Vec<&Value> = candidates
            .into_iter()
            .filter(|provider| constraints(provider).is_empty())
            .collect();
        healthy.sort_by_key(|provider| provider["instanceId"] != inherited["instanceId"]);
        instance = healthy
            .iter()
            .filter_map(|provider| provider["instanceId"].as_str())
            .find(|id| replay || saved.instance_enabled(project_id, id))
            .map(String::from);
        if instance.is_none() {
            return Err(unavailable_provider(if healthy.is_empty() {
                format!("No available V2 provider instance for driver {driver}.")
            } else {
                format!("No instance of driver {driver} is enabled for this project.")
            }));
        }
    }
    let instance = instance.unwrap_or_else(|| text(inherited, "instanceId").to_string());
    let provider = models::provider(&providers, &instance).ok_or_else(|| {
        unavailable_provider(format!("Provider instance {instance} is not registered."))
    })?;
    let provider = models::with_workspace_models(provider, folder);
    if let Some(driver) = driver
        && provider["driver"] != driver
    {
        return Err(Failure::invalid(format!(
            "Provider instance {instance} uses driver {}, not {driver}.",
            text(&provider, "driver")
        )));
    }
    let held = constraints(&provider);
    if !held.is_empty() {
        return Err(unavailable_provider(format!(
            "Provider {instance} cannot run a child task: {}",
            held.join(" ")
        )));
    }
    let same_instance = inherited["instanceId"] == instance.as_str();
    let requested = asked["model"].as_str().map(str::trim);
    let model = requested
        .map(String::from)
        .or_else(|| {
            same_instance
                .then(|| inherited["model"].as_str().map(String::from))
                .flatten()
        })
        .or_else(|| {
            if replay {
                provider["models"][0]["slug"].as_str().map(String::from)
            } else {
                default_model(&saved, &provider)
            }
        })
        .ok_or_else(|| {
            Failure::orchestrator(
                "model_unavailable",
                format!("Provider {instance} has no model available for inheritance."),
            )
        })?;
    // Options come as a list or a map; `[]` and `{}` clear the inherited ones.
    let options = models::decoded(&json!({
        "instanceId": instance,
        "model": model,
        "options": asked["options"],
    }))["options"]
        .as_array()
        .cloned();
    let slug_of = |model: &str| {
        models::advertised(&provider, model)
            .and_then(|found| found["slug"].as_str())
            .unwrap_or(model)
            .to_string()
    };
    let inherits = same_instance
        && slug_of(&model) == slug_of(inherited["model"].as_str().unwrap_or_default());
    let checked = match &options {
        None => None,
        Some(options) => {
            let asked = json!({"instanceId": instance, "model": model, "options": options});
            match models::selection(&provider, &asked) {
                Ok(checked) => checked["options"].as_array().cloned(),
                Err(_) if replay => None,
                Err(failure) => return Err(failure),
            }
        }
    };
    // A named model must be listed, with or without options.
    if requested.is_some() && options.is_none() && !replay {
        models::selection(&provider, &json!({"instanceId": instance, "model": model}))?;
    }
    if !replay {
        let held = if same_instance {
            &inherited["options"]
        } else {
            &Value::Null
        };
        let picked = checked.clone().map_or(Value::Null, Value::Array);
        models::refuse_agent_mode(text(parent, "runtimeMode"), &picked, Some(&provider), held)?;
    }
    let descriptors = models::advertised(&provider, &model)
        .and_then(|model| model["capabilities"]["optionDescriptors"].as_array());
    let mut chosen: Option<Vec<Value>> = if inherits {
        inherited["options"].as_array().map(|options| {
            options
                .iter()
                .filter(|option| {
                    descriptors.is_none_or(|all| all.iter().any(|one| one["id"] == option["id"]))
                })
                .cloned()
                .collect()
        })
    } else {
        None
    };
    if let Some(checked) = checked {
        let mut merged = if checked.is_empty() {
            Vec::new()
        } else {
            chosen.unwrap_or_default()
        };
        for option in checked {
            match merged.iter_mut().find(|held| held["id"] == option["id"]) {
                Some(held) => *held = option,
                None => merged.push(option),
            }
        }
        chosen = Some(merged);
    }
    let mut selection = json!({ "instanceId": instance, "model": model });
    if let Some(options) = chosen {
        selection["options"] = Value::Array(options);
    }
    Ok(Target {
        selection,
        supported_modes: provider["supportedRuntimeModes"].clone(),
    })
}

/// The caller's turn under way, or for a background subagent the run that
/// started it, as `(run id, root node)`.
pub(super) fn parent_run(call: &Call<'_>, thread: &Value) -> Result<(String, String), Failure> {
    let not_active = || {
        Failure::orchestrator(
            "parent_not_active",
            "Delegated tasks require an active run owned by this MCP provider session.",
        )
    };
    let run_id = thread["activeRunId"]
        .as_str()
        .or_else(|| thread["latestRunId"].as_str())
        .ok_or_else(not_active)?;
    let (_, records) = store(call)?
        .read_thread_snapshot(&call.caller.thread_id)
        .map_err(|_| unavailable())?
        .ok_or_else(unavailable)?;
    records["runs"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|run| run["id"] == run_id)
        .filter(|run| run["providerInstanceId"] == call.caller.instance_id.as_str())
        .and_then(|run| run["rootNodeId"].as_str())
        .map(|node| (run_id.to_string(), node.to_string()))
        .ok_or_else(not_active)
}

/// Providers run a slash command only when the prompt starts with one.
fn prompt(task: &str, role: Option<&str>) -> String {
    let command = task.trim_start().strip_prefix('/').is_some_and(|rest| {
        let name: String = rest.chars().take_while(|c| !c.is_whitespace()).collect();
        !name.is_empty() && !name.contains('/')
    });
    match role {
        Some(role) if role != "general" && !command => {
            format!("Act as the {role} sub-agent for this task.\n\n{task}")
        }
        _ => task.to_string(),
    }
}

/// Where a task in its own worktree starts: the commit the parent's checkout is
/// at, named by the parent's branch while that still points at it.
async fn own_worktree(call: &Call<'_>, parent: &Value) -> Result<Value, Failure> {
    let project = super::projects::project(call, text(parent, "projectId"))?
        .ok_or_else(|| Failure::invalid("The project was not found."))?;
    let title = text(&project, "title").to_string();
    let root = text(&project, "workspaceRoot").to_string();
    let project_id = text(parent, "projectId").to_string();
    let folders = project["trackedFolders"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let worktree = parent["worktreePath"].as_str().map(str::to_string);
    let branch = parent["branch"].as_str().map(str::to_string);
    let db_path = call.state.db_path.clone();
    tokio::task::spawn_blocking(move || {
        // Compute childWorktreeRepositories matching Node's ThreadLaunchService.
        let child_repos = {
            let parent_folder = worktree
                .as_deref()
                .zip(db_path.as_deref())
                .and_then(|(wt, db)| crate::task_folder_store::find_containing(db, wt).ok().flatten());
            if let Some(parent_folder) = parent_folder {
                let paths: Vec<std::path::PathBuf> = parent_folder
                    .repositories
                    .iter()
                    .map(|r| std::path::PathBuf::from(&r.repository_path))
                    .collect();
                let plan = crate::task_folders::plan(
                    &project_id,
                    &title,
                    std::path::Path::new(&root),
                    &folders,
                    Some(&paths),
                    false,
                    false,
                )
                .map_err(|detail| {
                    Failure::invalid(format!(
                        "{detail} Use isolation \"shared\" to work in the parent's folder."
                    ))
                })?;
                crate::task_folders::require_some_repository(plan.as_ref()).map_err(|detail| {
                    Failure::invalid(format!(
                        "{detail} Use isolation \"shared\" to work in the parent's folder."
                    ))
                })?;
                Some((paths, false))
            } else {
                let plan = crate::task_folders::plan(
                    &project_id,
                    &title,
                    std::path::Path::new(&root),
                    &folders,
                    None,
                    true,
                    false,
                )
                .map_err(|detail| {
                    Failure::invalid(format!(
                        "{detail} Use isolation \"shared\" to work in the parent's folder."
                    ))
                })?;
                crate::task_folders::require_some_repository(plan.as_ref()).map_err(|detail| {
                    Failure::invalid(format!(
                        "{detail} Use isolation \"shared\" to work in the parent's folder."
                    ))
                })?;
                if let Some(plan) = plan
                    && !plan.lays_out_folder
                    && plan.repositories.len() > crate::task_folders::DEFAULT_REPOSITORIES_MAX
                {
                    let paths = plan.repositories.into_iter().map(|r| r.path).collect();
                    Some((paths, true))
                } else {
                    None
                }
            }
        };
        let attach_repos = |mut strategy: Value| {
            if let Some((paths, discovered_optional)) = child_repos {
                strategy["repositories"] = Value::Array(
                    paths
                        .into_iter()
                        .map(|path| json!({ "path": path.to_string_lossy() }))
                        .collect(),
                );
                if discovered_optional {
                    strategy["discoveredOptional"] = json!(true);
                }
            }
            strategy
        };
        // A plain folder has no commit of its own.
        if refs::is_repository(&root) == Some(false) {
            let base = branch.unwrap_or_else(|| "HEAD".to_string());
            return Ok(attach_repos(json!({ "type": "worktree", "baseRef": base })));
        }
        let folder = worktree.as_deref().unwrap_or(&root);
        let base = git::resolve_commit(folder, "HEAD")
            .ok_or_else(|| Failure::invalid("Unable to resolve the parent checkout commit."))?;
        // The worktree is made from the project root, which a checkout in
        // another repository would hand a commit it cannot find.
        if worktree.is_some() && git::resolve_commit(&root, &base).is_none() {
            return Err(Failure::invalid(format!(
                "Isolation \"worktree\" creates the child checkout in project \"{title}\" ({root}), which does not contain the parent checkout's commit. Use isolation \"shared\" to work in the parent's checkout."
            )));
        }
        let at_base = branch.filter(|branch| {
            git::resolve_commit(&root, &format!("refs/heads/{branch}")).as_ref() == Some(&base)
        });
        Ok(attach_repos(json!({
            "type": "worktree",
            "baseRef": at_base.unwrap_or(base),
            "startFromOrigin": false,
        })))
    })
    .await
    .map_err(|_| Failure::failed("The operation could not be completed."))?
}

async fn delegate(call: &Call<'_>, arguments: &Value) -> Outcome {
    let parent = caller(call)?;
    assert_live(call, &parent)?;
    let asked = &arguments["target"];
    if let Some(environment) = asked["environmentId"].as_str()
        && environment != call.mcp.environment_id
    {
        // Node first looks for this project's repository over there.
        let repository = super::projects::project(call, text(&parent, "projectId"))?
            .and_then(|project| crate::repo_identity::wire(text(&project, "workspaceRoot")));
        if asked["projectId"].is_null() && repository.is_none() {
            return Err(Failure::orchestrator(
                "target_required",
                "Pass target.projectId: this thread's project has no repository to match there.",
            ));
        }
        return Err(Failure::invalid(format!(
            "This environment is not linked to {environment}. ocean_environment_links lists the linked ones."
        )));
    }
    if asked["projectId"]
        .as_str()
        .is_some_and(|project| parent["projectId"] != project)
    {
        return Err(Failure::invalid(
            "A local task runs in this thread's project. Omit target.projectId, or pass target.environmentId to run it in that environment's project.",
        ));
    }
    let (run_id, node_id) = parent_run(call, &parent)?;
    let key = argument(arguments, "clientRequestId")
        .map_or_else(|| uuid::Uuid::new_v4().to_string(), String::from);
    let command_id = stable(call, "delegate-task", &key);
    let engine = chat(call)?.engine.clone();
    let replay = engine.has_receipt(&command_id);
    let folder = match parent["worktreePath"].as_str() {
        Some(path) => Some(path.to_string()),
        None => super::projects::project(call, text(&parent, "projectId"))?
            .map(|project| text(&project, "workspaceRoot").to_string()),
    };
    let chosen = target(call, &parent, asked, folder.as_deref(), replay)?;
    let instance = text(&chosen.selection, "instanceId");
    let mode = runtime_mode(
        text(&parent, "runtimeMode"),
        arguments["runtimeMode"].as_str(),
        Some((instance, &chosen.supported_modes)),
    )?;
    let interaction = interaction_mode(
        text(&parent, "interactionMode"),
        arguments["interactionMode"].as_str(),
    )?;
    let project_id = text(&parent, "projectId");
    if !replay
        && !Settings::new(&call.state.settings.snapshot().settings)
            .instance_enabled(project_id, instance)
    {
        return Err(Failure::invalid(format!(
            "Provider instance \"{instance}\" is disabled for project {project_id}."
        )));
    }
    let strategy = if arguments["isolation"] == "worktree" && !replay {
        Some(own_worktree(call, &parent).await?)
    } else {
        None
    };
    let waits = arguments["mode"] == "wait";
    let mut command = json!({
        "type": "delegated_task.request",
        "createdBy": "agent",
        "creationSource": "mcp",
        "commandId": command_id,
        "parentThreadId": call.caller.thread_id,
        "parentRunId": run_id,
        "parentNodeId": node_id,
        "task": prompt(text(arguments, "task").trim(), arguments["role"].as_str()),
        "modelSelection": chosen.selection,
        "runtimeMode": mode,
        "interactionMode": interaction,
        // A waited task answers through this call until the wait is given up.
        "completionWake": if waits { "settled_only" } else { "always" },
    });
    if let Some(title) = arguments["title"].as_str().and_then(first_line) {
        command["title"] = json!(title);
    }
    if let Some(strategy) = &strategy {
        command["workspaceStrategy"] = strategy.clone();
    }
    // A repeat answers about the task it made, which the engine names by the
    // command.
    let repeated = engine.has_accepted_receipt(&command_id);
    let task_id = if repeated {
        ocean_orchestrator::join_id("node", &["delegated-task", &command_id])
    } else {
        let started = engine.delegate_task(command).map_err(|error| {
            Failure::failed(format!(
                "Unable to create delegated task: {}",
                text(&error, "message")
            ))
        })?;
        // The child's run waits for its checkout, which only this call makes.
        if strategy.is_some()
            && let Some(preparation) = chat(call)?.preparation_of(
                &command_id,
                text(&started, "childThreadId"),
                text(&started, "childRunId"),
            )
        {
            launch_worktree::schedule(
                Arc::clone(call.state),
                tokio::runtime::Handle::current(),
                preparation,
            );
        }
        text(&started, "taskId").to_string()
    };
    let task_id = task_id.as_str();
    if waits {
        let mut answer = wait(
            call,
            &engine,
            task_id,
            &key,
            arguments["timeoutMs"].as_u64(),
        )
        .await?;
        // Node answers the first wait as soon as the child's run ends, before it
        // has written the hand-over; a later read names it.
        if !repeated {
            answer["resultContextTransferId"] = Value::Null;
        }
        Ok(answer)
    } else {
        read(call, &engine, task_id, false).await
    }
}

pub(super) async fn call(call: &Call<'_>, name: &str, arguments: &Value) -> Outcome {
    if name == "delegate_task" {
        return delegate(call, arguments).await;
    }
    let parent = caller(call)?;
    assert_live(call, &parent)?;
    let engine = chat(call)?.engine.clone();
    if name == "task_cancel" {
        let mut input = json!({
            "parentThreadId": call.caller.thread_id,
            "taskId": argument(arguments, "taskId").unwrap_or_default(),
            "providerInstanceId": call.caller.instance_id,
            "requestNamespace": call.caller.credential_id,
            "requestKey": argument(arguments, "clientRequestId")
                .map_or_else(|| uuid::Uuid::new_v4().to_string(), String::from),
        });
        // As written: the schema does not trim a reason.
        if let Some(reason) = arguments["reason"].as_str() {
            input["reason"] = json!(reason);
        }
        return engine.cancel_task(input).map_err(|error| refused(&error));
    }
    read(
        call,
        &engine,
        argument(arguments, "taskId").unwrap_or_default(),
        false,
    )
    .await
}
