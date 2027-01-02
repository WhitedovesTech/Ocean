//! The server that changes things: one writer for the database and the chat
//! engine on it, built from the providers in Settings.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use ocean_git::refs::current_branch;
use ocean_orchestrator::Settings;
use ocean_providers::live::{
    Environment, ProviderConfig, ProviderInstance, ProviderKind, process::resolve_program,
    random_uuid,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::provider_registry::ProviderRegistry;
use crate::{
    attachment_claims::{self, Claimed},
    orchestrator::{
        DispatchError,
        engine::{Engine, EngineConfig, EngineSettings, Provider, SystemIds, ThreadResources},
    },
    project_commands::{self, ProjectError},
    settings::SettingsStore,
    writer::{CommitOutcome, WriterError, WriterHandle},
};
use crate::{
    launch_worktree::{self, Preparation, Project},
    managed_folders, setup_script, time, workspace_folders,
};

/// One provider instance as Settings has it, for a driver this server runs.
pub(crate) struct Instance {
    pub id: String,
    pub driver: &'static str,
    pub enabled: bool,
    pub binary_path: String,
    pub launch_args: String,
    pub home_path: String,
    pub environment: Vec<(String, Option<String>)>,
    pub custom_models: Vec<String>,
    /// The instance's `config`, for what an adapter reads besides the above.
    pub config: Value,
}

fn text(value: &Value, key: &str) -> String {
    value[key].as_str().unwrap_or_default().trim().to_string()
}

fn instance(id: &str, driver: &'static str, settings: &Value, enabled: bool) -> Instance {
    let config = &settings["config"];
    Instance {
        id: id.to_string(),
        driver,
        enabled: enabled && settings["enabled"] != false && config["enabled"] != false,
        binary_path: text(config, "binaryPath"),
        launch_args: text(config, "launchArgs"),
        home_path: text(config, "homePath"),
        environment: settings["environment"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|variable| {
                let name = variable["name"].as_str()?.to_string();
                // A secret's value is stored elsewhere and is not resolved yet.
                let value = if variable["sensitive"] == true {
                    None
                } else {
                    variable["value"].as_str().map(String::from)
                };
                Some((name, value))
            })
            .collect(),
        custom_models: config["customModels"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(String::from)
            .collect(),
        config: config.clone(),
    }
}

/// The instances of the drivers this server runs: each driver's default one,
/// from `providers` unless `providerInstances` has it, then the added ones.
/// OpenCode and Antigravity stay off until Settings turn them on.
pub(crate) fn instances(settings: &Value) -> Vec<Instance> {
    let written = settings["providerInstances"].as_object();
    let drivers = ["codex", "claudeAgent", "opencode", "antigravity"];
    let on_unsaid = |driver: &str| matches!(driver, "codex" | "claudeAgent");
    let mut out = Vec::new();
    for driver in drivers {
        if written.is_some_and(|all| all.contains_key(driver)) {
            continue;
        }
        let legacy = json!({ "config": settings["providers"][driver] });
        let on = on_unsaid(driver) || legacy["config"]["enabled"] == true;
        out.push(instance(driver, driver, &legacy, on));
    }
    for (id, entry) in written.into_iter().flatten() {
        if let Some(driver) = drivers.into_iter().find(|d| entry["driver"] == *d) {
            let on =
                on_unsaid(driver) || entry["enabled"] == true || entry["config"]["enabled"] == true;
            out.push(instance(id, driver, entry, on));
        }
    }
    out
}

/// What `server.getConfig` says of one configured instance. The programs are
/// not asked for their version or models yet, so `models` is what is known:
/// those already used, the custom ones, or the driver's default.
pub(crate) fn snapshot(instance: &Instance, used: &[String], checked_at: &str) -> Value {
    let (program, default_model) = match instance.driver {
        "codex" => ("codex", DEFAULT_CODEX_MODEL),
        "opencode" => ("opencode", "opencode/default"),
        "antigravity" => ("agy", "default"),
        _ => ("claude", "claude-opus-5-6"),
    };
    let binary = if instance.binary_path.is_empty() {
        program
    } else {
        &instance.binary_path
    };
    let installed = resolve_program(binary, &std::env::vars().collect()).is_file();
    let mut models: Vec<&str> = Vec::new();
    for model in used.iter().chain(&instance.custom_models) {
        if !models.contains(&model.as_str()) {
            models.push(model);
        }
    }
    if models.is_empty() {
        models.push(default_model);
    }
    let models: Vec<Value> = models
        .iter()
        .enumerate()
        .map(|(index, slug)| {
            json!({
                "slug": slug,
                "name": slug,
                "isCustom": instance.custom_models.iter().any(|custom| custom == slug),
                "isDefault": index == 0,
                "capabilities": { "optionDescriptors": [] },
            })
        })
        .collect();
    let status = match (instance.enabled, installed) {
        (false, _) => "disabled",
        (true, true) => "ready",
        (true, false) => "error",
    };
    json!({
        "instanceId": instance.id,
        "driver": instance.driver,
        "continuation": {
            "groupKey": format!("{}:instance:{}", instance.driver, instance.id),
        },
        "investigatesCheckout": false,
        "setup": { "canAuthenticate": false, "canInstall": false },
        "enabled": instance.enabled,
        "installed": installed,
        "version": null,
        "status": status,
        "auth": { "status": "unknown", "canLogout": false },
        "checkedAt": checked_at,
        "models": models,
        "slashCommands": [],
        "skills": [],
    })
}

fn provider(instance: Instance, state_dir: &Path, server_cwd: &Path) -> Provider {
    let kind = match instance.driver {
        "codex" => ProviderKind::Codex,
        "opencode" => ProviderKind::OpenCode,
        "antigravity" => ProviderKind::Antigravity,
        _ => ProviderKind::Claude,
    };
    let host_environment: Environment = std::env::vars().collect();
    let continuation_key = format!("{}:instance:{}", instance.driver, instance.id);
    // What the program is run with. A changed model list keeps its sessions.
    let mut runs_with = instance.config.clone();
    if let Some(fields) = runs_with.as_object_mut() {
        fields.remove("customModels");
    }
    let runs_with = json!({
        "config": runs_with,
        "environment": instance.environment,
    });
    let default_instance = instance.id.clone();
    let hook_instance = instance.id.clone();
    let listed_instance = instance.id.clone();
    let mut hooks = ocean_providers::live::Hooks {
        prompt_suggestions: Arc::new(|| PROMPT_SUGGESTIONS.load(Ordering::Relaxed)),
        listed_option: Arc::new(move |model, option| {
            crate::provider_registry::listed_option(&listed_instance, model, option)
        }),
        default_model: Arc::new(move || crate::provider_registry::default_model(&default_instance)),
        ..crate::mcp::hooks(&hook_instance, kind)
    };
    hooks.substantive_reply = Arc::new(crate::thread_bounded::is_substantive_reply);
    let attachments = state_dir.join("attachments");
    hooks.capture_mcp_app = Arc::new(move |thread, server, tool, uri, contents| {
        crate::mcp_apps::snapshot(&attachments, thread, server, tool, uri, contents)
    });
    let reporting_instance = instance.id.clone();
    hooks.session_report = Arc::new(move |report| {
        crate::provider_registry::session_report(&reporting_instance, report);
    });
    // Comparisons shorten it, so a long turn needs no minutes to prove.
    if let Some(millis) = std::env::var("OCEAN_DEV_PROVIDER_REQUEST_MS")
        .ok()
        .and_then(|value| value.parse().ok())
    {
        hooks.limits.request = std::time::Duration::from_millis(millis);
    }
    Provider {
        continuation_key,
        config: runs_with,
        adapter: Box::new(ProviderInstance::new(
            ProviderConfig {
                kind,
                instance_id: instance.id,
                binary_path: instance.binary_path,
                launch_args: instance.launch_args,
                home_path: instance.home_path,
                host_environment,
                instance_environment: instance.environment,
                attachments_dir: state_dir.join("attachments"),
                server_cwd: server_cwd.to_path_buf(),
                client_version: crate::server_config::SERVER_VERSION.to_string(),
                model_aliases: HashMap::new(),
                settings: instance.config,
            },
            hooks,
        )),
    }
}

/// `promptSuggestionsEnabled`, read as each turn starts.
static PROMPT_SUGGESTIONS: AtomicBool = AtomicBool::new(true);

fn note_prompt_suggestions(settings: &Value) {
    let enabled = settings["promptSuggestionsEnabled"] != false;
    PROMPT_SUGGESTIONS.store(enabled, Ordering::Relaxed);
}

/// The instance that would write text for `id`, if Settings has it switched on.
pub(crate) fn text_provider(state_dir: &Path, settings: &Value, id: &str) -> Option<Provider> {
    let server_cwd = std::env::current_dir().unwrap_or_else(|_| state_dir.to_path_buf());
    instances(settings)
        .into_iter()
        .find(|instance| instance.enabled && instance.id == id)
        .map(|instance| provider(instance, state_dir, &server_cwd))
}

/// Whether a launch may use this thread: active, in the project, and unused.
fn is_empty_thread(
    conn: &rusqlite::Connection,
    thread_id: &str,
    project_id: &str,
) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT COUNT(*) FROM orchestration_v2_projection_threads t
         WHERE t.thread_id = ?1 AND t.project_id = ?2
           AND t.archived_at IS NULL AND t.deleted_at IS NULL
           AND NOT EXISTS (SELECT 1 FROM orchestration_v2_projection_messages m
                           WHERE m.thread_id = t.thread_id)
           AND NOT EXISTS (SELECT 1 FROM orchestration_v2_projection_runs r
                           WHERE r.thread_id = t.thread_id)",
        [thread_id, project_id],
        |row| Ok(row.get::<_, i64>(0)? == 1),
    )
}

/// The thread a start opens: the project's least recently changed listed one.
fn welcome_thread(
    conn: &rusqlite::Connection,
    project_id: &str,
) -> rusqlite::Result<Option<String>> {
    use rusqlite::OptionalExtension as _;
    conn.query_row(
        "SELECT thread_id FROM orchestration_v2_projection_threads
         WHERE project_id = ?1 AND deleted_at IS NULL AND archived_at IS NULL
           AND json_extract(payload_json, '$.lineage.relationshipToParent') IS NOT 'subagent'
           AND json_extract(payload_json, '$.lineage.sideChat') IS NOT 1
           AND json_extract(payload_json, '$.lineage.workflowStep') IS NOT 1
         ORDER BY updated_at ASC, thread_id ASC LIMIT 1",
        [project_id],
        |row| row.get(0),
    )
    .optional()
}

/// The attachment ids the stored messages hold.
fn attached(outcome: &CommitOutcome) -> HashSet<String> {
    outcome
        .stored_events
        .iter()
        .flat_map(|stored| {
            let payload = &stored.event.payload;
            let message = (stored.event.event_type == "message.updated")
                .then(|| payload["attachments"].as_array())
                .flatten();
            let answered = payload["questionAnswer"]["attachmentsByQuestionId"]
                .as_object()
                .into_iter()
                .flat_map(|files| files.values())
                .filter_map(Value::as_array);
            message.into_iter().chain(answered)
        })
        .flatten()
        .filter_map(|attachment| attachment["id"].as_str().map(String::from))
        .collect()
}

pub(crate) struct Launched {
    pub(crate) preparation: Option<Preparation>,
    pub thread_id: String,
    pub resumed: bool,
    pub sequence: Option<i64>,
    /// The new run's status as it was stored, before it was released.
    pub run_status: Option<String>,
}

/// The settlement settings with Node's defaults where the file says nothing;
/// a stored `null` turns the idle limit off.
fn auto_settle(settings: &Value) -> Value {
    let or = |name: &str, default: Value| settings.get(name).cloned().unwrap_or(default);
    json!({
        "sidebarAutoSettleOnMerge": or("sidebarAutoSettleOnMerge", json!(true)),
        "sidebarAutoSettleAfterDays": or("sidebarAutoSettleAfterDays", json!(7)),
        "sidebarAutoSettleKeepPullRequests": or("sidebarAutoSettleKeepPullRequests", json!(false)),
    })
}

/// What the engine takes from the settings, at start and after a change.
fn engine_settings(state_dir: &Path, server_cwd: &Path, settings: &Value) -> EngineSettings {
    let settings = &crate::settings_secrets::materialize(state_dir, settings);
    EngineSettings {
        providers: instances(settings)
            .into_iter()
            .filter(|instance| instance.enabled)
            .map(|instance| {
                (
                    instance.id.clone(),
                    provider(instance, state_dir, server_cwd),
                )
            })
            .collect(),
        settings: Settings {
            handoff_token_cap: Some(ocean_orchestrator::handoff::token_cap(
                std::env::var("OCEAN_CONTEXT_HANDOFF_TOKEN_CAP")
                    .ok()
                    .as_deref(),
            )),
            thread_groups_enabled: settings["threadGroupsEnabled"] == true,
            ceiling: None,
            provider_instances: settings["providerInstances"].clone(),
            project_overrides: settings["projectSettingsOverrides"].clone(),
            auto_settle: auto_settle(settings),
            // Known difference from Node: this server has no feedback tool yet,
            // so agents are not told to use one, whatever the setting says.
            agent_feedback: "off".to_string(),
        },
        streaming_mode: settings["responseStreamingMode"]
            .as_str()
            .unwrap_or("paragraph")
            .to_string(),
        text_generation: json!({
            "textGenerationModelSelection": match &settings["textGenerationModelSelection"] {
                Value::Null => json!({
                    "instanceId": "codex",
                    "model": "gpt-6-luna",
                    "options": [{ "id": "reasoningEffort", "value": "low" }],
                }),
                chosen => chosen.clone(),
            },
            "threadTitleInstructions": settings["threadTitleInstructions"],
            "sourceControlWriterModelSelection": settings["sourceControlWriterModelSelection"],
        }),
    }
}

#[derive(Clone)]
pub struct Chat {
    state_dir: PathBuf,
    /// What the welcome event adds after the first start's project and thread.
    pub(crate) welcome: Arc<Map<String, Value>>,
    pub(crate) writer: WriterHandle,
    pub(crate) engine: Arc<Engine>,
    /// Set once the server runs scheduled tasks.
    pub(crate) scheduled: Arc<std::sync::OnceLock<crate::scheduled::ScheduledTasks>>,
    pub(crate) pulls: Arc<std::sync::OnceLock<crate::pull_watch::PullRequests>>,
}

impl Chat {
    /// Starts on the server's own database. The caller holds the state folder's
    /// owner lock. Provider settings are read once, here.
    pub fn start(
        database: &Path,
        state_dir: &Path,
        settings: &Value,
        resources: Arc<dyn ThreadResources>,
    ) -> Result<Self, String> {
        let writer = WriterHandle::open_under_held_lock(database.to_path_buf())
            .map_err(|error| error.to_string())?;
        let server_cwd = std::env::current_dir().map_err(|error| error.to_string())?;
        note_prompt_suggestions(settings);
        let built = engine_settings(state_dir, &server_cwd, settings);
        let engine = Engine::start(
            writer.clone(),
            EngineConfig {
                database: database.to_path_buf(),
                providers: built.providers,
                settings: built.settings,
                streaming_mode: built.streaming_mode,
                text_generation: built.text_generation,
                policy_override: None,
                clock: Arc::new(now_ms),
                ids: Box::new(SystemIds),
                attachments_dir: state_dir.join("attachments"),
                resources,
            },
        )?;
        engine.start_settlement();
        Ok(Self {
            state_dir: state_dir.to_path_buf(),
            welcome: Arc::default(),
            writer,
            engine: Arc::new(engine),
            scheduled: Arc::default(),
            pulls: Arc::default(),
        })
    }

    /// Lets `/logout` typed in a chat sign its provider out.
    pub fn sign_out_with(&self, providers: &Arc<ProviderRegistry>) {
        crate::provider_auth::sign_out_from_chats(providers.clone(), &self.engine);
    }

    /// Makes the first start's project and thread, unless the environment
    /// turns that off, as Node's web mode does.
    pub fn open_start_folder(&mut self, settings: &SettingsStore) {
        let off = std::env::var("OCEAN_AUTO_BOOTSTRAP_PROJECT_FROM_CWD").is_ok_and(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "false" | "0" | "no" | "off"
            )
        });
        if off {
            return;
        }
        let Ok(cwd) = std::env::current_dir() else {
            return;
        };
        self.welcome = Arc::new(self.bootstrap(settings, &cwd.to_string_lossy()));
    }

    /// The engine takes a saved change now, as Node's does.
    pub async fn apply_settings(&self, state_dir: &Path, settings: &Value) {
        note_prompt_suggestions(settings);
        let server_cwd = std::env::current_dir().unwrap_or_else(|_| state_dir.to_path_buf());
        self.engine
            .apply_settings(engine_settings(state_dir, &server_cwd, settings))
            .await;
    }

    /// Ends the provider processes.
    pub async fn shutdown(self) {
        self.engine.shutdown().await;
    }
}

/// Node's `DEFAULT_MODEL`.
pub(crate) const DEFAULT_CODEX_MODEL: &str = "gpt-6.3-astra";

/// Whether the payload is one of these two requests at all.
pub(crate) fn accepts(tag: &str, payload: &Value) -> bool {
    if tag == "orchestration.launchThread" {
        return is_launch(payload);
    }
    if tag == "projects.mutate" {
        return project_commands::is_mutation(payload);
    }
    // Only the server writes these: a client's card could claim a secret was saved.
    if payload["type"] == "secret_request.record" {
        return false;
    }
    // The engine reads each command's own fields; these it takes on trust.
    let required: &[&str] = match payload["type"].as_str() {
        Some("thread.create" | "message.dispatch") => &["commandId", "createdBy", "creationSource"],
        _ => &["commandId", "type"],
    };
    required.iter().all(|key| {
        payload[*key]
            .as_str()
            .is_some_and(|value| !value.trim().is_empty())
    })
}

fn named(value: &Value) -> bool {
    value.as_str().is_some_and(|text| !text.trim().is_empty())
}

fn is_launch(payload: &Value) -> bool {
    let strategy = &payload["workspaceStrategy"];
    let message = &payload["initialMessage"];
    [
        "commandId",
        "projectId",
        "title",
        "runtimeMode",
        "interactionMode",
    ]
    .iter()
    .all(|key| named(&payload[*key]))
        && named(&payload["modelSelection"]["instanceId"])
        && named(&payload["modelSelection"]["model"])
        && matches!(
            strategy["type"].as_str(),
            Some("root" | "existing_worktree" | "worktree")
        )
        && (strategy["type"] != "existing_worktree" || named(&strategy["worktreePath"]))
        && (message.is_null() || (message["text"].is_string() && message["attachments"].is_array()))
}

/// Whether a command's request has the types Node decodes before reading it.
pub(crate) fn decodes(tag: &str, payload: &Value) -> bool {
    use ocean_contracts::generated_contracts::rpc;
    match tag {
        "orchestration.dispatchCommand" => {
            rpc::orchestration_dispatchCommand_Request::deserialize(payload).is_ok()
        }
        "orchestration.launchThread" => {
            rpc::orchestration_launchThread_Request::deserialize(payload).is_ok()
        }
        "projects.mutate" => rpc::projects_mutate_Request::deserialize(payload).is_ok(),
        _ => true,
    }
}

/// `withCreationProvenance`, for a command a person sends.
fn with_provenance(mut command: Value) -> Value {
    let Some(fields) = command.as_object_mut() else {
        return command;
    };
    let kind = fields
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let stamped = match kind {
        "thread.create" => {
            // Only the server can supply these, when it launches a thread.
            for name in [
                "linkOrigin",
                "delegatedFrom",
                "launchedFrom",
                "initialMessage",
                "reviewPullRequest",
                "workflowRun",
            ] {
                fields.remove(name);
            }
            true
        }
        "message.dispatch"
        | "runtime-request.respond"
        | "thread.fork"
        | "thread.merge_back"
        | "delegated_task.request" => true,
        _ => false,
    };
    if stamped {
        let source = fields
            .get("creationSource")
            .filter(|source| !source.is_null())
            .cloned()
            .unwrap_or_else(|| json!("web"));
        fields.insert("createdBy".to_string(), json!("user"));
        fields.insert("creationSource".to_string(), source);
    }
    command
}

impl Chat {
    fn already_handled(&self, command_id: &str) -> bool {
        let command_id = command_id.to_string();
        self.writer
            .run(move |conn| crate::writer::read_receipt(conn, &command_id))
            .is_ok_and(|receipt| receipt.is_ok_and(|receipt| receipt.is_some()))
    }

    /// Gives a sent message its own copies of the uploads it names.
    /// The files of an answer. Each is claimed for the thread, and an agent
    /// that waits for the answer is also told where they are saved.
    fn claim_answer_files(&self, command: &mut Value) -> Result<Option<Claimed>, String> {
        let Some(given) = command["attachmentsByQuestionId"].as_object().cloned() else {
            return Ok(None);
        };
        let key = |name: &str| command[name].as_str().unwrap_or_default().to_string();
        let (thread_id, command_id, request_id) =
            (key("threadId"), key("commandId"), key("requestId"));
        if self.already_handled(&command_id) {
            return Ok(None);
        }
        let all: Vec<Value> = given
            .values()
            .filter_map(Value::as_array)
            .flatten()
            .cloned()
            .collect();
        if all.is_empty() {
            return Ok(None);
        }
        let keys = [thread_id.clone(), request_id];
        let by_message = self
            .writer
            .run(move |conn| {
                conn.query_row(
                    "SELECT json_extract(payload_json, '$.responseCapability.type')
                     FROM orchestration_v2_projection_runtime_requests
                     WHERE thread_id = ?1 AND json_extract(payload_json, '$.id') = ?2",
                    keys,
                    |row| row.get::<_, Option<String>>(0),
                )
            })
            .is_ok_and(|found| found.is_ok_and(|kind| kind.as_deref() == Some("message")));
        let claimed = attachment_claims::claim(&self.state_dir, &thread_id, &all)?;
        let mut stored = claimed.attachments.iter();
        let folder = self.state_dir.join("attachments");
        let mut files = Map::new();
        let mut answers = command["answers"].as_object().cloned().unwrap_or_default();
        for (question, list) in &given {
            let list: Vec<Value> = stored
                .by_ref()
                .take(list.as_array().map_or(0, Vec::len))
                .cloned()
                .collect();
            if !by_message && !list.is_empty() {
                let lines: Result<Vec<String>, String> = list
                    .iter()
                    .map(|file| ocean_providers::live::answer_reference(&folder, file))
                    .collect();
                let told = match lines {
                    Ok(lines) => lines.join("\n"),
                    Err(error) => {
                        claimed.release_all_but(&HashSet::new());
                        return Err(error);
                    }
                };
                let answer = match answers.remove(question) {
                    Some(Value::Array(mut chosen)) => {
                        chosen.push(json!(told));
                        Value::Array(chosen)
                    }
                    Some(Value::String(text)) if !text.is_empty() => {
                        json!(format!("{text}\n\n{told}"))
                    }
                    _ => json!(told),
                };
                answers.insert(question.clone(), answer);
            }
            files.insert(question.clone(), Value::Array(list));
        }
        command["attachmentsByQuestionId"] = Value::Object(files);
        command["answers"] = Value::Object(answers);
        Ok(Some(claimed))
    }

    fn claim_attachments(&self, command: &mut Value) -> Result<Option<Claimed>, String> {
        if command["type"] == "runtime-request.respond" {
            return self.claim_answer_files(command);
        }
        if !matches!(
            command["type"].as_str(),
            Some("message.dispatch" | "queued-run.edit")
        ) {
            return Ok(None);
        }
        let Some(before) = command["attachments"].as_array().cloned() else {
            return Ok(None);
        };
        let thread_id = command["threadId"].as_str().unwrap_or_default().to_string();
        let command_id = command["commandId"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        // A repeat replays its receipt, even once the upload is gone.
        if self.already_handled(&command_id) {
            return Ok(None);
        }
        let claimed = attachment_claims::claim(&self.state_dir, &thread_id, &before)?;
        command["attachments"] = Value::Array(claimed.attachments.clone());
        if command["context"].is_object() {
            attachment_claims::remap_context(
                &mut command["context"],
                &before,
                &claimed.attachments,
            );
        }
        Ok(Some(claimed))
    }

    /// `orchestration.dispatchCommand`.
    /// `withQueuedAttachmentsOnSignOutText`, for a sender that may not manage
    /// providers: an edit that reads as a sign-out keeps the queued message's
    /// files, which makes it a message, and fails when there are none.
    pub(crate) fn queued_edit_with_files(&self, mut payload: Value) -> Result<Value, ()> {
        let text = payload["text"].as_str().unwrap_or_default();
        if payload["type"] != "queued-run.edit"
            || !payload["attachments"].is_null()
            || !text.trim().eq_ignore_ascii_case("/logout")
        {
            return Ok(payload);
        }
        // A retry of an accepted edit replays its receipt.
        let command_id = payload["commandId"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        if self.already_handled(&command_id) {
            return Ok(payload);
        }
        let keys = [
            payload["threadId"].as_str().unwrap_or_default().to_string(),
            payload["runId"].as_str().unwrap_or_default().to_string(),
        ];
        let files: Option<Value> = self
            .writer
            .run(move |conn| {
                conn.query_row(
                    "SELECT json_extract(m.payload_json, '$.attachments')
                     FROM orchestration_v2_projection_runs r
                     JOIN orchestration_v2_projection_messages m
                       ON m.thread_id = r.thread_id
                      AND m.message_id = json_extract(r.payload_json, '$.userMessageId')
                     WHERE r.thread_id = ?1 AND r.run_id = ?2 AND r.status = 'queued'",
                    keys,
                    |row| row.get::<_, Option<String>>(0),
                )
            })
            .ok()
            .and_then(Result::ok)
            .flatten()
            .and_then(|files| serde_json::from_str(&files).ok());
        match files {
            Some(Value::Array(files)) if !files.is_empty() => {
                payload["attachments"] = Value::Array(files);
                Ok(payload)
            }
            _ => Err(()),
        }
    }

    pub(crate) fn dispatch_command(&self, payload: &Value) -> Result<Value, Value> {
        let refusal = |detail: Option<String>| {
            let mut error = json!({
                "_tag": "OrchestrationV2DispatchCommandError",
                "commandId": payload["commandId"],
                "commandType": payload["type"],
                "message": "Failed to dispatch orchestration V2 command",
            });
            if let Some(detail) = detail {
                error["message"] = json!(detail);
                error["detail"] = json!(detail);
            }
            error
        };
        let mut command = with_provenance(payload.clone());
        let claimed = self
            .claim_attachments(&mut command)
            .map_err(|error| refusal(Some(error)))?;
        let outcome = self.engine.dispatch(command);
        if let Some(claimed) = claimed {
            match &outcome {
                Ok(outcome) => claimed.release_all_but(&attached(outcome)),
                Err(DispatchError::Writer(WriterError::Sqlite(_) | WriterError::ChannelClosed)) => {
                }
                Err(_) => claimed.release_all_but(&HashSet::new()),
            }
        }
        match outcome {
            Ok(outcome) => Ok(json!({ "sequence": outcome.receipt.result_sequence })),
            Err(DispatchError::Writer(
                error @ (WriterError::Rejected { .. }
                | WriterError::Unrecorded(_)
                | WriterError::NotSupported(_)),
            )) => Err(refusal(Some(error.to_string()))),
            Err(DispatchError::Writer(error)) => {
                eprintln!("command failed: {error}");
                Err(refusal(None))
            }
            Err(error) => Err(refusal(Some(error.to_string()))),
        }
    }

    /// `orchestration.launchThread`, without the projection. The caller runs
    /// the returned preparation.
    pub(crate) fn launch_thread(
        &self,
        settings: &SettingsStore,
        input: &Value,
    ) -> Result<Launched, Value> {
        self.launch_as(settings, input, "user", Map::new())
    }

    /// `launch_thread` for an agent's launch, with what only the server may
    /// put on the new thread.
    pub(crate) fn launch_for_agent(
        &self,
        settings: &SettingsStore,
        input: &Value,
        server: Map<String, Value>,
    ) -> Result<Launched, Value> {
        self.launch_as(settings, input, "agent", server)
    }

    fn is_preparing(&self, run_id: &str) -> bool {
        let run_id = run_id.to_string();
        self.writer
            .run(move |conn| {
                conn.query_row(
                    "SELECT status FROM orchestration_v2_projection_runs WHERE run_id = ?1",
                    [run_id],
                    |row| row.get::<_, String>(0),
                )
            })
            .is_ok_and(|status| status.is_ok_and(|status| status == "preparing"))
    }

    /// What a retried run has still to prepare: its message names the branch,
    /// and a worktree the thread already has is used again.
    pub(crate) fn retry_preparation(&self, command: &Value) -> Option<Preparation> {
        let text = |key: &str| command[key].as_str().unwrap_or_default().to_string();
        let mut preparation =
            self.preparation_of(&text("commandId"), &text("threadId"), &text("runId"))?;
        let keys = [text("threadId"), text("runId")];
        let (thread, message) = self
            .writer
            .run(move |conn| {
                conn.query_row(
                    "SELECT t.payload_json, m.payload_json
                     FROM orchestration_v2_projection_runs r
                     JOIN orchestration_v2_projection_threads t ON t.thread_id = r.thread_id
                     LEFT JOIN orchestration_v2_projection_messages m
                       ON m.message_id = json_extract(r.payload_json, '$.userMessageId')
                     WHERE r.thread_id = ?1 AND r.run_id = ?2",
                    keys,
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
                )
            })
            .ok()?
            .ok()?;
        preparation.message = message.and_then(|message| serde_json::from_str(&message).ok());
        let thread: Value = serde_json::from_str(&thread).ok()?;
        if preparation.strategy["type"] == "worktree"
            && let (Some(path), Some(branch)) =
                (thread["worktreePath"].as_str(), thread["branch"].as_str())
        {
            preparation.strategy =
                json!({ "type": "existing_worktree", "worktreePath": path, "branch": branch });
        }
        Some(preparation)
    }

    /// Node's `prepareRun`: what is left to do for a run stored as preparing,
    /// such as a delegated task's in a worktree of its own. The caller hands it
    /// to `launch_worktree::schedule`.
    pub(crate) fn preparation_of(
        &self,
        command_id: &str,
        thread_id: &str,
        run_id: &str,
    ) -> Option<Preparation> {
        let keys = [thread_id.to_string(), run_id.to_string()];
        let (strategy, id, title, root, scripts, folders) = self
            .writer
            .run(move |conn| {
                conn.query_row(
                    "SELECT json_extract(r.payload_json, '$.workspacePreparation'),
                            p.project_id, p.title, p.workspace_root, p.scripts_json,
                            p.tracked_folders_json
                     FROM orchestration_v2_projection_runs r
                     JOIN orchestration_v2_projection_threads t ON t.thread_id = r.thread_id
                     JOIN projection_projects p
                       ON p.project_id = json_extract(t.payload_json, '$.projectId')
                      AND p.deleted_at IS NULL
                     WHERE r.thread_id = ?1 AND r.run_id = ?2 AND r.status = 'preparing'",
                    keys,
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, String>(3)?,
                            row.get::<_, String>(4)?,
                            row.get::<_, String>(5)?,
                        ))
                    },
                )
            })
            .ok()?
            .ok()?;
        Some(Preparation {
            command_id: command_id.to_string(),
            thread_id: thread_id.to_string(),
            run_id: Some(run_id.to_string()),
            project: Project {
                id,
                title,
                root,
                scripts: serde_json::from_str(&scripts).unwrap_or(Value::Null),
                folders: serde_json::from_str(&folders).unwrap_or(Value::Null),
            },
            strategy: serde_json::from_str(&strategy).ok()?,
            message: None,
            project_check_started_at: None,
        })
    }

    fn has_no_worktree(&self, thread_id: &str) -> bool {
        let thread_id = thread_id.to_string();
        self.writer
            .run(move |conn| {
                conn.query_row(
                    "SELECT json_extract(payload_json, '$.worktreePath')
                     FROM orchestration_v2_projection_threads WHERE thread_id = ?1",
                    [thread_id],
                    |row| row.get::<_, Option<String>>(0),
                )
            })
            .is_ok_and(|path| path.is_ok_and(|path| path.is_none()))
    }

    pub(crate) fn launch_as(
        &self,
        settings: &SettingsStore,
        input: &Value,
        created_by: &str,
        server: Map<String, Value>,
    ) -> Result<Launched, Value> {
        let refusal = |message: &str| {
            json!({
                "_tag": "OrchestrationV2ThreadLaunchError",
                "commandId": input["commandId"],
                "projectId": input["projectId"],
                "message": message,
            })
        };
        let failed = || refusal("Failed to launch thread");
        let message = &input["initialMessage"];
        let reuse = input["reuseExistingThread"] == true;
        if reuse && input["threadId"].as_str().is_none() {
            return Err(failed());
        }
        let command_id = input["commandId"].as_str().unwrap_or_default().to_string();
        let project_id = input["projectId"].as_str().unwrap_or_default().to_string();
        let project = self
            .writer
            .run(move |conn| {
                conn.query_row(
                    "SELECT workspace_root, scripts_json, title, tracked_folders_json
                     FROM projection_projects
                     WHERE project_id = ?1 AND deleted_at IS NULL",
                    [project_id],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, String>(3)?,
                        ))
                    },
                )
            })
            .map_err(|_| failed())?;
        let (root, scripts, title, folders) = project.map_err(|_| failed())?;
        let project = Project {
            id: input["projectId"].as_str().unwrap_or_default().to_string(),
            title,
            root: root.clone(),
            scripts: serde_json::from_str(&scripts).unwrap_or(Value::Null),
            folders: serde_json::from_str(&folders).unwrap_or(Value::Null),
        };
        let requested = &input["workspaceStrategy"];
        project_commands::sync_folders(&self.writer, &project.id);
        let claim_id = if reuse {
            format!("{command_id}:initial-message")
        } else {
            command_id.clone()
        };
        let accepted = self.already_handled(&claim_id);
        let checking = (requested["type"] == "worktree" && requested["baseRef"].is_null())
            .then(time::now_iso_utc);
        let mut resolved =
            launch_worktree::resolve_strategy(&project, requested, accepted).map_err(refusal)?;
        if !accepted {
            launch_worktree::check_base(&project, &resolved).map_err(|error| refusal(&error))?;
        }
        let thread_id = match input["threadId"].as_str() {
            Some(id) => id.to_string(),
            // Node's allocator names the project in the id.
            None => format!(
                "thread:project:{}:{}",
                crate::scheduled::encode_component(&project.id),
                random_uuid()
            ),
        };
        // A thread without a project gets a folder of its own.
        if resolved["type"] == "root"
            && !accepted
            && let Some(folder) = managed_folders::folder_for_thread(
                &self.state_dir,
                &project.root,
                &thread_id,
                message["text"]
                    .as_str()
                    .or_else(|| input["title"].as_str())
                    .unwrap_or_default(),
            )
            .map_err(refusal)?
        {
            resolved = json!({ "type": "existing_worktree", "worktreePath": folder });
        }
        let strategy = &resolved;
        let worktree = if strategy["type"] == "existing_worktree" {
            strategy["worktreePath"].clone()
        } else {
            Value::Null
        };
        if reuse && !self.already_handled(&command_id) {
            let thread = input["threadId"].as_str().unwrap_or_default().to_string();
            let project = input["projectId"].as_str().unwrap_or_default().to_string();
            let empty = self
                .writer
                .run(move |conn| is_empty_thread(conn, &thread, &project))
                .map_err(|_| failed())?
                .map_err(|_| failed())?;
            if !empty {
                return Err(failed());
            }
        }
        let branch = match strategy["branch"].as_str() {
            Some(branch) => json!(branch),
            None if strategy["type"] == "root" => current_branch(&root)
                .ok()
                .flatten()
                .map_or(Value::Null, Value::String),
            None => Value::Null,
        };
        let source = input
            .get("creationSource")
            .filter(|source| !source.is_null())
            .cloned()
            .unwrap_or_else(|| json!("web"));
        let mut create = json!({
            "type": "thread.create",
            "commandId": command_id,
            "threadId": thread_id,
            "projectId": input["projectId"],
            "title": input["title"],
            "modelSelection": input["modelSelection"],
            "runtimeMode": input["runtimeMode"],
            "interactionMode": input["interactionMode"],
            "branch": branch,
            "worktreePath": worktree,
            "createdBy": created_by,
            "creationSource": source.clone(),
        });
        // A name the server chose is not renamed after the first message.
        if input["titleRenamed"] == true {
            create["titleRenamed"] = json!(true);
        }
        if let Some(group) = input.get("group") {
            create["group"] = group.clone();
        }
        for (key, value) in server {
            create[key] = value;
        }
        if !message.is_null() {
            let mut first = message.clone();
            if first.get("messageId").is_none() {
                first["messageId"] = json!(format!("message:{}", random_uuid()));
            }
            if input["generateTitle"] == true {
                first["titleSeed"] = input["title"].clone();
            }
            first["workspaceStrategy"] = strategy.clone();
            create["initialMessage"] = first;
        }
        let claimed_files = match message["attachments"].as_array() {
            Some(before) if !before.is_empty() && !self.already_handled(&command_id) => {
                if input["threadId"].as_str().is_none() {
                    return Err(refusal("Uploaded attachments need a thread id at launch."));
                }
                let claimed = attachment_claims::claim(&self.state_dir, &thread_id, before)
                    .map_err(|error| refusal(&error))?;
                let first = &mut create["initialMessage"];
                first["attachments"] = Value::Array(claimed.attachments.clone());
                if first["context"].is_object() {
                    attachment_claims::remap_context(
                        &mut first["context"],
                        before,
                        &claimed.attachments,
                    );
                }
                Some(claimed)
            }
            _ => None,
        };
        let taken = |error: &DispatchError| {
            let mut refused = failed();
            if error
                .to_string()
                .contains("already exists. Use a new thread id")
            {
                refused["threadIdTaken"] = json!(true);
            }
            refused
        };
        // An existing empty thread is claimed first; its message follows.
        let first_message = if reuse {
            let first = create
                .as_object_mut()
                .and_then(|create| create.remove("initialMessage"));
            create = json!({
                "type": "thread.metadata.update",
                "commandId": command_id,
                "threadId": thread_id,
                "expectedEmpty": true,
            });
            first
        } else {
            None
        };
        let mut claimed = self.engine.dispatch(create);
        let reused = claimed.is_ok();
        if let Some(mut first) = first_message.filter(|_| reused) {
            first
                .as_object_mut()
                .map(|first| first.remove("workspaceStrategy"));
            first["type"] = json!("message.dispatch");
            first["commandId"] = json!(format!("{command_id}:initial-message"));
            first["threadId"] = json!(thread_id);
            first["modelSelection"] = input["modelSelection"].clone();
            first["dispatchMode"] = json!({ "type": "defer_start", "workspaceStrategy": strategy });
            first["createdBy"] = json!(created_by);
            first["creationSource"] = source.clone();
            claimed = self.engine.dispatch(first);
        }
        if let Some(files) = claimed_files {
            match &claimed {
                Ok(outcome) => files.release_all_but(&attached(outcome)),
                Err(DispatchError::Writer(WriterError::Sqlite(_) | WriterError::ChannelClosed)) => {
                }
                Err(_) => files.release_all_but(&HashSet::new()),
            }
        }
        let claimed = claimed.map_err(|error| {
            eprintln!("launching a thread failed: {error}");
            taken(&error)
        })?;
        let thread_id = claimed
            .stored_events
            .iter()
            .find(|stored| stored.event.event_type.starts_with("thread."))
            .map_or(thread_id, |stored| stored.event.thread_id.clone());
        let run_id = claimed
            .stored_events
            .iter()
            .find(|stored| stored.event.event_type == "run.created")
            .and_then(|stored| stored.event.payload["id"].as_str().map(String::from));
        let run_status = claimed
            .stored_events
            .iter()
            .find(|stored| stored.event.event_type == "run.created")
            .and_then(|stored| stored.event.payload["status"].as_str().map(String::from));
        // A new worktree, or a checkout with a setup script, is prepared in the
        // background while the run waits.
        let prepares = strategy["type"] == "worktree"
            || (!worktree.is_null()
                && setup_script::setup_of(
                    &settings.snapshot().settings,
                    &project.id,
                    &project.scripts,
                )
                .is_some());
        let mut preparation = None;
        if prepares {
            let still_waiting = match &run_id {
                Some(run_id) => self.is_preparing(run_id),
                None => !claimed.replayed || self.has_no_worktree(&thread_id),
            };
            preparation = still_waiting.then(|| Preparation {
                command_id: command_id.clone(),
                thread_id: thread_id.clone(),
                run_id: run_id.clone(),
                project,
                strategy: strategy.clone(),
                message: (!message.is_null()).then(|| message.clone()),
                project_check_started_at: checking,
            });
        } else if let Some(run_id) = run_id {
            for command in [
                json!({
                    "type": "thread.metadata.update",
                    "commandId": format!("{command_id}:workspace"),
                    "threadId": thread_id,
                    "branch": branch,
                    "worktreePath": worktree,
                }),
                json!({
                    "type": "prepared-run.release",
                    "commandId": format!("{command_id}:release"),
                    "threadId": thread_id,
                    "runId": run_id,
                }),
            ] {
                self.engine.dispatch(command).map_err(|error| {
                    eprintln!("launching a thread failed: {error}");
                    failed()
                })?;
            }
        }
        Ok(Launched {
            preparation,
            thread_id,
            resumed: claimed.replayed,
            sequence: (!message.is_null()).then_some(claimed.receipt.result_sequence),
            run_status,
        })
    }

    /// The project of the folder the server started in, with a thread to open,
    /// as Node's `resolveAutoBootstrapWelcomeTargets`. Returns the fields the
    /// welcome event adds. A folder the project rules refuse stops nothing.
    pub(crate) fn bootstrap(&self, settings: &SettingsStore, cwd: &str) -> Map<String, Value> {
        let mut targets = Map::new();
        let title = cwd
            .split(['/', '\\'])
            .rfind(|part| !part.is_empty())
            .unwrap_or("project");
        let (project_id, created) = match self.project_at(cwd) {
            Some(found) => (found, false),
            None => {
                let project_id = random_uuid();
                let create = json!({
                    "type": "project.create",
                    "commandId": random_uuid(),
                    "projectId": project_id,
                    "title": title,
                    "workspaceRoot": cwd,
                });
                if let Err(error) = self.mutate_project(settings, &create) {
                    eprintln!("skipped bootstrap project: {}", error["message"]);
                    return targets;
                }
                (project_id, true)
            }
        };
        targets.insert("bootstrapProjectId".into(), json!(project_id));
        targets.insert("bootstrapProjectCreated".into(), json!(created));
        let project = project_id.clone();
        let existing = self.writer.run(move |conn| welcome_thread(conn, &project));
        let thread = match existing {
            Ok(Ok(Some(thread))) => Some((thread, false)),
            Ok(Ok(None)) => {
                let current = settings.snapshot().settings;
                let chosen = |key: &str| {
                    let own = &current["projectSettingsOverrides"][&project_id][key];
                    if own.is_null() {
                        current[key].clone()
                    } else {
                        own.clone()
                    }
                };
                let model = match chosen("defaultModelSelection") {
                    Value::Null => json!({ "instanceId": "codex", "model": DEFAULT_CODEX_MODEL }),
                    model => model,
                };
                let mode = match chosen("defaultRuntimeMode") {
                    Value::Null => json!("full-access"),
                    mode => mode,
                };
                let launch = json!({
                    "commandId": random_uuid(),
                    "projectId": project_id,
                    "title": "New thread",
                    "modelSelection": model,
                    "runtimeMode": mode,
                    "interactionMode": "default",
                    "workspaceStrategy": { "type": "root" },
                    "creationSource": "server",
                });
                match self.launch_as(settings, &launch, "system", Map::new()) {
                    Ok(launched) => Some((launched.thread_id, true)),
                    Err(error) => {
                        eprintln!("skipped bootstrap thread: {}", error["message"]);
                        None
                    }
                }
            }
            _ => None,
        };
        if let Some((thread, created)) = thread {
            targets.insert("bootstrapThreadId".into(), json!(thread));
            targets.insert("bootstrapThreadCreated".into(), json!(created));
        }
        targets
    }

    /// Whether the project at `root` works in repositories besides it.
    pub(crate) fn has_repositories_at(&self, root: &str) -> bool {
        let Some(id) = self.project_at(root) else {
            return false;
        };
        self.writer
            .run(move |conn| {
                conn.query_row(
                    "SELECT tracked_folders_json FROM projection_projects WHERE project_id = ?1",
                    [id],
                    |row| row.get::<_, String>(0),
                )
            })
            .ok()
            .and_then(Result::ok)
            .and_then(|text| serde_json::from_str(&text).ok())
            .is_some_and(|folders| workspace_folders::has_repositories(&folders))
    }

    pub(crate) fn project_at(&self, root: &str) -> Option<String> {
        let root = root.to_string();
        self.writer
            .run(move |conn| project_commands::owner(conn, &root))
            .ok()?
            .ok()?
    }

    /// `projects.mutate`.
    pub(crate) fn mutate_project(
        &self,
        settings: &SettingsStore,
        payload: &Value,
    ) -> Result<Value, Value> {
        self.change_project(settings, payload).map_err(|error| {
            json!({
                "_tag": "ProjectMutationError",
                "commandId": payload["commandId"],
                "message": error.message(),
            })
        })
    }

    /// `mutate_project`, saying why it was refused.
    pub(crate) fn change_project(
        &self,
        settings: &SettingsStore,
        mutation: &Value,
    ) -> Result<Value, ProjectError> {
        let delete_thread = |command: Value| {
            self.engine.dispatch(command).map(|_| ()).map_err(|error| {
                eprintln!("deleting a project's thread failed: {error}");
                ProjectError::Failed
            })
        };
        project_commands::mutate(&self.writer, settings, mutation, &delete_thread)
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| i64::try_from(since.as_millis()).unwrap_or(0))
}
