//! Live OpenCode 2 session implementing `crate::live::LiveSession`.
//!
//! All event projection, multi-session subagent routing, background-task rosters,
//! wake-turn handling, and SSE-disconnect settlement live in `super::sessions::OpenCodeSessionTree`.

mod instructions;
mod mcp_servers;

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};

use super::{
    catalog::{OpenCode2Model, load_catalog, parse_model_ref},
    http::SseStreamEvent,
    mcp::PermissionRule,
    server::{OpenCodeServer, OpenCodeServerConfig, ServerLease, SharedServer},
    sessions::OpenCodeSessionTree,
    translator::PendingRequestKind,
};
use crate::{
    ids,
    live::{Hooks, LiveError, LiveFuture, LiveSession, ProviderConfig, SessionEvent},
};

const DRIVER: &str = "opencode";
const DECLINED_MESSAGE: &str = "The user declined this action.";

struct SessionState {
    tree: OpenCodeSessionTree,
    directory: String,
    last_activity: Instant,
    ended: bool,
    /// What each session was last told.
    instructions: HashMap<String, String>,
    /// What each OpenCode session of this one was told it may do.
    access: HashMap<String, Access>,
    /// Path allows of each agent, by folder.
    agent_paths: HashMap<String, HashMap<String, Vec<PermissionRule>>>,
    commands: Vec<String>,
    wakes: wake::Wakes,
}

/// Live OpenCode 2 provider session speaking HTTP + SSE to an external or owned server.
pub struct OpenCodeSession {
    shared: Arc<SharedServer>,
    lease: Mutex<Arc<ServerLease>>,
    hooks: Hooks,
    state: Arc<Mutex<SessionState>>,
    events: mpsc::Sender<SessionEvent>,
    stop_tx: watch::Sender<bool>,
    ended_flag: Arc<AtomicBool>,
    execution_started: tokio::sync::Notify,
    me: std::sync::Weak<Self>,
    /// Where the host saved attachments; a bare session has none.
    files: std::sync::OnceLock<ProviderConfig>,
    mcp: mcp_servers::Threads,
}

/// Factory for opening OpenCode 2 live sessions.
pub struct OpenCodeInstance {
    server: Arc<SharedServer>,
    instance_id: String,
    hooks: Hooks,
}

impl OpenCodeInstance {
    pub fn new(server_config: OpenCodeServerConfig, instance_id: String, hooks: Hooks) -> Self {
        Self {
            server: SharedServer::new(server_config, hooks.limits.server_idle),
            instance_id,
            hooks,
        }
    }

    pub async fn open(
        &self,
        input: &Value,
    ) -> Result<(Arc<OpenCodeSession>, mpsc::Receiver<SessionEvent>), LiveError> {
        let (tx, rx) = mpsc::channel(self.hooks.limits.events.max(1));
        let session = OpenCodeSession::open(
            &self.server,
            &self.instance_id,
            self.hooks.clone(),
            input,
            tx,
        )
        .await?;
        Ok((session, rx))
    }
}

fn now_iso(hooks: &Hooks) -> String {
    let ms = (hooks.clock)();
    let secs = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000);
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let hour = sod / 3600;
    let minute = (sod % 3600) / 60;
    let second = sod % 60;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

mod command;
mod goals;
mod history;
mod interrupt;
mod jobs;
mod recover;
mod skills;
mod stop;
mod wake;
pub(crate) use recover::{Running, Start};

fn map_http_err(err: super::http::OpenCodeHttpError) -> LiveError {
    LiveError::Invalid(err.to_string())
}

#[derive(Clone)]
struct Access {
    app_thread_id: String,
    agent: String,
    /// The model OpenCode holds for the session, as it names it.
    model: Value,
    /// The runtime policy the rules were last built from.
    policy: Value,
    grants: Vec<PermissionRule>,
    /// What OpenCode holds; written again only when it differs.
    written: Vec<PermissionRule>,
}

impl Access {
    fn new(app_thread_id: &str, policy: Value) -> Self {
        Self {
            app_thread_id: app_thread_id.to_string(),
            agent: "build".to_string(),
            model: Value::Null,
            policy,
            grants: Vec::new(),
            written: Vec::new(),
        }
    }
}

/// What a session OpenCode already has says about its agent and permissions.
fn native_access(access: &mut Access, session: &Value) {
    if let Some(agent) = session.get("agent").and_then(Value::as_str) {
        access.agent = agent.to_string();
    }
    access.model = session["model"].clone();
    access.written = session
        .get("permissions")
        .and_then(|rules| serde_json::from_value(rules.clone()).ok())
        .unwrap_or_default();
}

fn plan_mode(policy: &Value) -> bool {
    policy.get("interactionMode").and_then(Value::as_str) == Some("plan")
}

fn runtime_mode(policy: &Value) -> &str {
    policy
        .get("runtimeMode")
        .and_then(Value::as_str)
        .unwrap_or("approval-required")
}

/// A selection as OpenCode names it: the model and its chosen variant.
fn selected_model(selection: &Value) -> Option<Value> {
    let variant = selection["options"].as_array().and_then(|options| {
        options
            .iter()
            .find(|option| option["id"] == "variant" || option["id"] == "effort")
            .and_then(|option| option["value"].as_str())
    });
    parse_model_ref(selection["model"].as_str().unwrap_or_default(), variant)
}

/// OpenCode reports a session created without a variant as variant "default".
fn same_model(left: &Value, right: &Value) -> bool {
    let variant = |model: &Value| model["variant"].as_str().unwrap_or("default").to_string();
    left["providerID"] == right["providerID"]
        && left["id"] == right["id"]
        && variant(left) == variant(right)
}

/// An agent's allows for folders and edits, which Ocean's rules must not undo.
fn path_allows(agent: &Value) -> Vec<PermissionRule> {
    agent
        .get("permissions")
        .and_then(|rules| serde_json::from_value::<Vec<PermissionRule>>(rules.clone()).ok())
        .unwrap_or_default()
        .into_iter()
        .filter(|rule| {
            rule.effect == "allow"
                && rule.resource != "*"
                && (rule.action == "edit" || rule.action == "external_directory")
        })
        .collect()
}

fn session_id_for_call(st: &SessionState, input: &Value) -> Option<String> {
    input
        .get("providerThread")
        .and_then(|t| t.get("nativeThreadRef"))
        .and_then(|r| r.get("nativeId"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or_else(|| st.tree.active_root_session_id.clone())
}

async fn load_commands(client: &super::http::OpenCodeHttpClient, directory: &str) -> Vec<String> {
    let query = [("location[directory]", directory)];
    let Ok(Some(body)) = client
        .request_json(
            "GET",
            "/api/command",
            if directory.is_empty() { &[] } else { &query },
            None,
        )
        .await
    else {
        return Vec::new();
    };
    let arr = body
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| body.as_array());
    arr.map(|items| {
        items
            .iter()
            .filter_map(|c| c.get("name").and_then(Value::as_str).map(String::from))
            .collect()
    })
    .unwrap_or_default()
}

impl OpenCodeSession {
    /// Set once, by the host that knows the attachment folder.
    pub(crate) fn read_attachments_with(&self, config: ProviderConfig) {
        let _ = self.files.set(config);
    }

    /// The prompt's text and images for `message`.
    fn prompt_parts(&self, message: &Value) -> (String, Vec<super::attachments::Image>) {
        let config = self.files.get();
        let images = if self.server().external {
            Vec::new()
        } else {
            super::attachments::images(config, &message["attachments"])
        };
        (super::attachments::prompt_text(config, message), images)
    }

    fn native_goals(&self) -> bool {
        self.state.lock().is_ok_and(|st| st.tree.native_goals)
    }

    /// Names in `body` the skills `message` mentions, looked up in `cwd` or
    /// the session's folder.
    async fn add_skills(&self, body: &mut Value, cwd: Option<&str>, message: &Value) {
        let directory = match cwd {
            Some(cwd) => cwd.to_string(),
            None => self
                .state
                .lock()
                .map_or_else(|_| String::new(), |st| st.directory.clone()),
        };
        let text = message["text"].as_str().unwrap_or_default();
        let skills = self.skills_mentioned(&directory, text).await;
        if !skills.is_empty() {
            body["skills"] = Value::Array(skills);
        }
    }

    /// Sends a prompt, without the images OpenCode cannot decode. False when a
    /// Stop arrived while it refused one, so nothing was sent.
    async fn send_prompt(
        &self,
        session_id: &str,
        body: &Value,
        images: Vec<super::attachments::Image>,
    ) -> Result<bool, LiveError> {
        let client = self.server().client.clone();
        let route = format!("/api/session/{}/prompt", ids::encode(session_id));
        let stops = || {
            self.state
                .lock()
                .map_or(0, |st| st.tree.stop_requests(session_id))
        };
        let before = stops();
        super::attachments::post_prompt(&client, &route, body, images, || stops() != before)
            .await
            .map_err(map_http_err)
    }

    /// The server now borrowed; a lost one is replaced.
    fn server(&self) -> Arc<OpenCodeServer> {
        let lease = match self.lease.lock() {
            Ok(lease) => lease,
            Err(poisoned) => poisoned.into_inner(),
        };
        Arc::clone(&lease.server)
    }

    pub async fn open(
        shared: &Arc<SharedServer>,
        instance_id: &str,
        hooks: Hooks,
        input: &Value,
        events: mpsc::Sender<SessionEvent>,
    ) -> Result<Arc<Self>, LiveError> {
        let lease = shared.borrow().await.map_err(map_http_err)?;
        let server = Arc::clone(&lease.server);
        let directory = input
            .get("runtimePolicy")
            .and_then(|p| p.get("cwd"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(shared.directory())
            .to_string();

        let models = load_catalog(
            &server.client,
            (!directory.is_empty()).then_some(directory.as_str()),
        )
        .await
        .unwrap_or_default();
        let commands = load_commands(&server.client, &directory).await;

        let now = now_iso(&hooks);
        let provider_session_id = input
            .get("providerSessionId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| format!("provider-session:{}", (hooks.uuid)()));
        let model_name = input
            .get("modelSelection")
            .and_then(|m| m.get("model"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        let mut tree = OpenCodeSessionTree::new(
            instance_id.to_string(),
            provider_session_id,
            directory.clone(),
            model_name,
            models,
            now,
        );
        tree.set_native_goals(goals::supports_goals(&server.version));
        let mcp = Arc::clone(&hooks.mcp);
        tree.tool_results = super::extras::ToolResults::new(move |thread_id, tool, input| {
            mcp.take_tool_result(thread_id, tool, input)
        });

        let (stop_tx, stop_rx) = watch::channel(false);
        let state = Arc::new(Mutex::new(SessionState {
            tree,
            directory,
            last_activity: Instant::now(),
            ended: false,
            instructions: HashMap::new(),
            access: HashMap::new(),
            agent_paths: HashMap::new(),
            commands,
            wakes: wake::Wakes::default(),
        }));

        let session = Arc::new_cyclic(|me| Self {
            me: me.clone(),
            shared: Arc::clone(shared),
            lease: Mutex::new(Arc::new(lease)),
            hooks,
            state,
            events,
            stop_tx,
            ended_flag: Arc::new(AtomicBool::new(false)),
            execution_started: tokio::sync::Notify::new(),
            files: std::sync::OnceLock::new(),
            mcp: tokio::sync::Mutex::default(),
        });

        let sse_session = Arc::clone(&session);
        tokio::spawn(async move {
            sse_session.sse_loop(stop_rx).await;
        });

        Ok(session)
    }

    /// The path allows of `agents` in `directory`, asked of OpenCode once. A new
    /// server lists no agents for its first moments.
    async fn paths_for(&self, directory: &str, agents: &[&str]) -> Vec<PermissionRule> {
        let known = self
            .state
            .lock()
            .ok()
            .and_then(|st| st.agent_paths.get(directory).cloned());
        let known = match known {
            Some(known) => known,
            None => {
                let query = [("location[directory]", directory)];
                let listed = tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        let body = self
                            .server()
                            .client
                            .request_json("GET", "/api/agent", &query, None)
                            .await?
                            .unwrap_or(Value::Null);
                        if let Some(list) = body["data"].as_array().filter(|list| !list.is_empty())
                        {
                            return Ok::<_, super::http::OpenCodeHttpError>(list.clone());
                        }
                        tokio::time::sleep(Duration::from_millis(250)).await;
                    }
                })
                .await;
                let Ok(Ok(listed)) = listed else {
                    eprintln!("could not list OpenCode agents; their path rules are skipped");
                    return Vec::new();
                };
                let known: HashMap<String, Vec<PermissionRule>> = listed
                    .iter()
                    .filter_map(|agent| {
                        Some((agent["id"].as_str()?.to_string(), path_allows(agent)))
                    })
                    .collect();
                if let Ok(mut st) = self.state.lock() {
                    st.agent_paths.insert(directory.to_string(), known.clone());
                }
                known
            }
        };
        let mut paths: Vec<PermissionRule> = Vec::new();
        for rule in agents
            .iter()
            .filter_map(|agent| known.get(*agent))
            .flatten()
        {
            if !paths.contains(rule) {
                paths.push(rule.clone());
            }
        }
        paths
    }

    /// The permissions `access` should hold under its policy.
    async fn rules_for(&self, access: &Access) -> Vec<PermissionRule> {
        let policy = &access.policy;
        let mode = runtime_mode(policy);
        let plan = plan_mode(policy);
        let paths = if mode == "full-access" && !plan {
            Vec::new()
        } else {
            let directory = match policy.get("cwd").and_then(Value::as_str) {
                Some(cwd) if !cwd.is_empty() => cwd.to_string(),
                _ => self
                    .state
                    .lock()
                    .ok()
                    .map(|st| st.directory.clone())
                    .unwrap_or_default(),
            };
            let agents: &[&str] = if plan {
                &[access.agent.as_str(), "plan"]
            } else {
                &[access.agent.as_str()]
            };
            self.paths_for(&directory, agents).await
        };
        let extra_roots: Vec<String> = policy
            .get("workspace")
            .and_then(|w| w.get("extraRoots"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|root| root.as_str().map(String::from))
            .collect();
        let ocean = (!access.app_thread_id.is_empty())
            .then(|| super::mcp::ocean_mcp_server_name(&access.app_thread_id));
        let session = (!access.app_thread_id.is_empty())
            .then(|| self.hooks.mcp.read(&access.app_thread_id))
            .flatten();
        let users: Vec<String> = mcp_servers::user_servers(&access.app_thread_id, session.as_ref())
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        // Registered but no longer the thread's: a removal that failed.
        let stale: Vec<String> = (self.registered_users(&access.app_thread_id).await)
            .into_iter()
            .filter(|name| !users.contains(name))
            .collect();
        let disabled_skills: Vec<String> = session
            .iter()
            .filter_map(|session| session["tools"]["disabledSkills"].as_array())
            .flatten()
            .filter_map(|skill| skill.as_str().map(String::from))
            .collect();
        super::mcp::session_rules(
            mode,
            &extra_roots,
            &access.grants,
            plan,
            &paths,
            ocean.as_deref(),
            &users,
            &stale,
            &disabled_skills,
            !self.server().external,
        )
    }

    /// Sends the session its permissions, when they differ from what it holds.
    async fn write_rules(&self, session_id: &str, mut access: Access) -> Result<(), LiveError> {
        let rules = self.rules_for(&access).await;
        if rules != access.written {
            self.server()
                .client
                .request_json(
                    "PATCH",
                    &format!("/api/session/{}", ids::encode(session_id)),
                    &[],
                    Some(&json!({ "permissions": rules })),
                )
                .await
                .map_err(map_http_err)?;
            access.written = rules;
        }
        if let Ok(mut st) = self.state.lock() {
            st.access.insert(session_id.to_string(), access);
        }
        Ok(())
    }

    fn access_of(&self, session_id: &str) -> Option<Access> {
        self.state.lock().ok()?.access.get(session_id).cloned()
    }

    /// Puts the session on the agent and permissions of the turn about to start.
    async fn prepare_access(&self, session_id: &str, policy: &Value) -> Result<(), LiveError> {
        let Some(mut access) = self.access_of(session_id) else {
            return Ok(());
        };
        access.policy = policy.clone();
        // The plan agent first, so the rules keep its own path allows.
        let agent = if plan_mode(policy) { "plan" } else { "build" };
        if agent != access.agent {
            self.server()
                .client
                .request_json(
                    "POST",
                    &format!("/api/session/{}/agent", ids::encode(session_id)),
                    &[],
                    Some(&json!({ "agent": agent })),
                )
                .await
                .map_err(map_http_err)?;
            access.agent = agent.to_string();
        }
        self.write_rules(session_id, access.clone()).await?;
        // Subagents still at work outlive the turn that gave them their access.
        let children = self
            .state
            .lock()
            .ok()
            .map(|st| st.tree.running_child_session_ids())
            .unwrap_or_default();
        for child in children {
            let mut theirs = self
                .access_of(&child)
                .unwrap_or_else(|| Access::new(&access.app_thread_id, Value::Null));
            theirs.policy = policy.clone();
            if let Err(error) = self.write_rules(&child, theirs).await {
                eprintln!("could not update a subagent's permissions: {error}");
            }
        }
        Ok(())
    }

    /// Switches the session's model when the selection names another one.
    async fn prepare_model(&self, session_id: &str, selection: &Value) -> Result<(), LiveError> {
        let Some(mut access) = self.access_of(session_id) else {
            return Ok(());
        };
        let Some(model) = selected_model(selection) else {
            return Ok(());
        };
        if same_model(&model, &access.model) {
            return Ok(());
        }
        self.server()
            .client
            .request_json(
                "POST",
                &format!("/api/session/{}/model", ids::encode(session_id)),
                &[],
                Some(&json!({ "model": model })),
            )
            .await
            .map_err(map_http_err)?;
        access.model = model;
        if let Ok(mut st) = self.state.lock() {
            st.access.insert(session_id.to_string(), access);
        }
        Ok(())
    }

    /// Forks a quiet OpenCode 2 session, optionally before the turn following `providerTurnId`.
    pub async fn fork_thread(&self, input: &Value) -> Result<Value, LiveError> {
        let source = input
            .get("sourceProviderThread")
            .ok_or_else(|| LiveError::Invalid("forkThread missing sourceProviderThread".into()))?;
        let source_id = source
            .get("nativeThreadRef")
            .and_then(|r| r.get("nativeId"))
            .and_then(Value::as_str)
            .ok_or_else(|| LiveError::Invalid("forkThread missing native session id".into()))?
            .to_string();
        let turns = &input["sourceProviderTurns"];
        let before = match input["providerTurnId"].as_str() {
            Some(selected_id) => {
                let selected = turns
                    .as_array()
                    .and_then(|turns| turns.iter().find(|turn| turn["id"] == selected_id))
                    .ok_or_else(|| {
                        LiveError::Invalid(format!(
                            "OpenCode fork boundary turn {selected_id} was not found"
                        ))
                    })?;
                let thread = source["id"].as_str().unwrap_or_default();
                self.boundary_after(&source_id, turns, thread, Some(selected), true)
                    .await?
            }
            None => None,
        };
        let mut fork_body = json!({});
        if let Some(before) = &before {
            fork_body["before"] = json!(before);
        }
        let resp = self
            .server()
            .client
            .request_json(
                "POST",
                &format!("/api/session/{}/fork", ids::encode(&source_id)),
                &[],
                Some(&fork_body),
            )
            .await
            .map_err(map_http_err)?
            .unwrap_or(Value::Null);
        let data = resp.get("data").unwrap_or(&resp);
        let forked_id = data
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| LiveError::Invalid("session.fork response missing id".into()))?
            .to_string();
        let forked_dir = data
            .get("location")
            .and_then(|l| l.get("directory"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let target_dir = input
            .get("runtimePolicy")
            .and_then(|p| p.get("cwd"))
            .and_then(Value::as_str)
            .map(String::from)
            .or_else(|| self.state.lock().ok().map(|st| st.directory.clone()))
            .unwrap_or_default();
        let mut access = Access::new(
            input
                .get("targetThreadId")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            input.get("runtimePolicy").cloned().unwrap_or(Value::Null),
        );
        native_access(&mut access, data);
        self.write_rules(&forked_id, access).await?;
        if !target_dir.is_empty() && !forked_dir.is_empty() && forked_dir != target_dir {
            let _ = self
                .server()
                .client
                .request_json(
                    "POST",
                    &format!("/api/session/{}/move", ids::encode(&forked_id)),
                    &[],
                    Some(&json!({ "directory": target_dir })),
                )
                .await
                .map_err(map_http_err)?;
        }
        let now = now_iso(&self.hooks);
        let mut forked_from = json!({
            "providerThreadId": source.get("id").cloned().unwrap_or(Value::Null),
        });
        if let Some(pid) = input.get("providerTurnId").and_then(Value::as_str) {
            forked_from["providerTurnId"] = json!(pid);
        }
        let mut model_sel = input
            .get("modelSelection")
            .cloned()
            .or_else(|| {
                source
                    .get("nativeMetadata")
                    .and_then(|m| m.get("modelSelection"))
                    .cloned()
            })
            .unwrap_or_else(|| json!({ "instanceId": DRIVER, "model": "" }));
        if model_sel.get("options").is_none() {
            model_sel["options"] = json!([{ "id": "variant", "value": "default" }]);
        }
        let target_tid = input
            .get("targetThreadId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let provider_thread = json!({
            "id": ids::provider_thread(DRIVER, &forked_id),
            "driver": DRIVER,
            "providerInstanceId": self.state.lock().ok().map(|s| s.tree.instance_id.clone()).unwrap_or_else(|| DRIVER.into()),
            "providerSessionId": self.state.lock().ok().map(|s| s.tree.provider_session_id.clone()).unwrap_or_default(),
            "appThreadId": target_tid,
            "ownerNodeId": input.get("ownerNodeId").cloned().unwrap_or(Value::Null),
            "nativeThreadRef": { "driver": DRIVER, "nativeId": forked_id, "strength": "strong" },
            "nativeConversationHeadRef": Value::Null,
            "status": "idle",
            "firstRunOrdinal": Value::Null,
            "lastRunOrdinal": Value::Null,
            "handoffIds": [],
            "forkedFrom": forked_from,
            "nativeMetadata": { "modelSelection": model_sel },
            "createdAt": now,
            "updatedAt": now,
        });
        if let Ok(mut st) = self.state.lock() {
            st.tree.register_root_thread(
                &forked_id,
                provider_thread.clone(),
                json!({ "id": target_tid }),
                &now,
            );
        }
        Ok(provider_thread)
    }

    pub fn models(&self) -> Vec<OpenCode2Model> {
        self.state
            .lock()
            .map(|s| s.tree.models.clone())
            .unwrap_or_default()
    }

    pub async fn refresh_models(&self) -> Result<Vec<OpenCode2Model>, LiveError> {
        let dir = self.state.lock().ok().map(|s| s.directory.clone());
        let models = load_catalog(&self.server().client, dir.as_deref())
            .await
            .map_err(map_http_err)?;
        if let Ok(mut st) = self.state.lock() {
            st.tree.models = models.clone();
        }
        Ok(models)
    }

    fn emit_event(&self, event: Value) {
        let _ = self.events.try_send(SessionEvent::Provider(event));
    }

    fn emit_all(&self, events: Vec<Value>) {
        for ev in events {
            self.emit_event(ev);
        }
    }

    /// Watches a provider that started retrying.
    fn limit_retries(&self, ev: &SseStreamEvent) {
        let SseStreamEvent::Event(payload) = ev else {
            return;
        };
        if payload["type"] != "session.retry.scheduled" {
            return;
        }
        let Some(session_id) = payload["data"]["sessionID"].as_str() else {
            return;
        };
        let now = (self.hooks.clock)();
        let budget = i64::try_from(self.hooks.limits.retry_budget.as_millis()).unwrap_or(i64::MAX);
        let window = self
            .state
            .lock()
            .ok()
            .and_then(|mut st| st.tree.schedule_retry(session_id, now, budget));
        if let (Some(window), Some(session)) = (window, self.me.upgrade()) {
            session.watch_retry(session_id.to_string(), window);
        }
    }

    fn handle_event(&self, ev: &SseStreamEvent) {
        if self.hold(ev) || self.goal_takes(ev) {
            return;
        }
        let now = now_iso(&self.hooks);
        let (emitted, background_session) = if let Ok(mut st) = self.state.lock() {
            st.last_activity = Instant::now();
            let (emitted, _done) = st.tree.on_sse_event(ev, self.hooks.uuid.as_ref(), &now);
            let bg = match ev {
                SseStreamEvent::Event(payload)
                    if payload.get("type").and_then(Value::as_str)
                        == Some("session.tool.progress") =>
                {
                    payload
                        .get("data")
                        .and_then(|d| d.get("sessionID"))
                        .and_then(Value::as_str)
                        .filter(|sid| st.tree.needs_background_for_steer(sid))
                        .map(String::from)
                }
                _ => None,
            };
            (emitted, bg)
        } else {
            return;
        };
        self.emit_all(emitted);
        self.limit_retries(ev);
        self.note_delivery(ev);
        self.image_report(ev);
        if let Some(row) = self.delivered(ev) {
            self.emit_event(row);
        }
        if let SseStreamEvent::Event(payload) = ev
            && payload.get("type").and_then(Value::as_str) == Some("session.execution.started")
        {
            self.execution_started.notify_waiters();
        }
        if let Some(sid) = background_session {
            let client = self.server().client.clone();
            tokio::spawn(async move {
                let _ = client
                    .request_json(
                        "POST",
                        &format!("/api/session/{}/background", ids::encode(&sid)),
                        &[],
                        Some(&json!({})),
                    )
                    .await;
            });
        }
    }

    fn settle_on_failure(&self, reason: &str) {
        self.ended_flag.store(true, Ordering::Relaxed);
        self.fail_turns(reason);
        if let Ok(mut st) = self.state.lock() {
            st.ended = true;
        }
        let _ = self.events.try_send(SessionEvent::Failed {
            reason: reason.to_string(),
            exit_status: None,
        });
    }
}

impl LiveSession for OpenCodeSession {
    fn provider_session(&self) -> Value {
        self.state
            .lock()
            .map(|s| s.tree.provider_session.clone())
            .unwrap_or_else(|_| json!({}))
    }

    fn ensure_thread<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, Value> {
        Box::pin(async move {
            if let Some(existing) = input
                .get("existingProviderThread")
                .and_then(|t| t.get("nativeThreadRef"))
                .and_then(|r| r.get("nativeId"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                let mut resume_input = input.clone();
                resume_input["providerThread"] = input["existingProviderThread"].clone();
                resume_input["providerThread"]["nativeThreadRef"]["nativeId"] = json!(existing);
                return self.resume_thread(&resume_input).await;
            }
            let dir = input
                .get("runtimePolicy")
                .and_then(|p| p.get("cwd"))
                .and_then(Value::as_str)
                .map(String::from)
                .or_else(|| self.state.lock().ok().map(|s| s.directory.clone()))
                .unwrap_or_default();
            let model_str = input
                .get("modelSelection")
                .and_then(|m| m.get("model"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let mut access = Access::new(
                input
                    .get("threadId")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                input.get("runtimePolicy").cloned().unwrap_or(Value::Null),
            );
            access.policy["cwd"] = json!(dir);
            let rules = self.rules_for(&access).await;
            let mut body = json!({
                "location": { "directory": dir },
                "permissions": rules,
            });
            access.written = rules;
            if let Some(model) = selected_model(&input["modelSelection"]) {
                access.model = model.clone();
                body["model"] = model;
            }
            let resp = self
                .server()
                .client
                .request_json("POST", "/api/session", &[], Some(&body))
                .await
                .map_err(map_http_err)?
                .unwrap_or(Value::Null);
            let session_id = resp
                .get("data")
                .and_then(|d| d.get("id"))
                .or_else(|| resp.get("id"))
                .and_then(Value::as_str)
                .ok_or_else(|| LiveError::Invalid("session.create response missing id".into()))?
                .to_string();
            let now = now_iso(&self.hooks);
            let thread_id = input
                .get("threadId")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let model_sel = input
                .get("modelSelection")
                .cloned()
                .unwrap_or_else(|| json!({ "instanceId": DRIVER, "model": model_str }));
            let provider_thread = if let Ok(mut st) = self.state.lock() {
                st.directory = dir;
                st.access.insert(session_id.clone(), access);
                let pt = st
                    .tree
                    .build_provider_thread(&session_id, thread_id, model_sel, &now);
                st.tree.register_root_thread(
                    &session_id,
                    pt.clone(),
                    json!({ "id": thread_id }),
                    &now,
                );
                pt
            } else {
                json!({})
            };
            Ok(provider_thread)
        })
    }

    fn fork_thread<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, Value> {
        Box::pin(OpenCodeSession::fork_thread(self, input))
    }

    fn resume_thread<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, Value> {
        Box::pin(async move {
            let native_id = input
                .get("providerThread")
                .and_then(|t| t.get("nativeThreadRef"))
                .and_then(|r| r.get("nativeId"))
                .and_then(Value::as_str)
                .or_else(|| input.get("sessionId").and_then(Value::as_str))
                .ok_or_else(|| LiveError::Invalid("resumeThread missing native session id".into()))?
                .to_string();
            let native = self
                .server()
                .client
                .request_json(
                    "GET",
                    &format!("/api/session/{}", ids::encode(&native_id)),
                    &[],
                    None,
                )
                .await
                .map_err(map_http_err)?
                .unwrap_or(Value::Null);
            let now = now_iso(&self.hooks);
            let thread_id = input
                .get("threadId")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let model_sel = input
                .get("modelSelection")
                .cloned()
                .unwrap_or_else(|| json!({ "instanceId": DRIVER, "model": "" }));
            let mut access = self.access_of(&native_id).unwrap_or_else(|| {
                let mut access = Access::new(thread_id, Value::Null);
                native_access(&mut access, native.get("data").unwrap_or(&native));
                access
            });
            if let Some(policy) = input.get("runtimePolicy") {
                access.policy = policy.clone();
            }
            self.write_rules(&native_id, access).await?;
            let provider_thread = if let Ok(mut st) = self.state.lock() {
                let mut pt = input.get("providerThread").cloned().unwrap_or_else(|| {
                    st.tree
                        .build_provider_thread(&native_id, thread_id, model_sel, &now)
                });
                pt["status"] = json!("idle");
                pt["updatedAt"] = json!(now);
                st.tree.register_root_thread(
                    &native_id,
                    pt.clone(),
                    json!({ "id": thread_id }),
                    &now,
                );
                pt
            } else {
                json!({})
            };
            if self.native_goals() {
                self.read_goal(&native_id).await;
            }
            Ok(provider_thread)
        })
    }

    fn set_thread_title<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, ()> {
        Box::pin(async move {
            let session_id = self
                .state
                .lock()
                .ok()
                .and_then(|s| session_id_for_call(&s, input))
                .ok_or_else(|| LiveError::Invalid("no active OpenCode session".into()))?;
            let title = input
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let _ = self
                .server()
                .client
                .request_json(
                    "PATCH",
                    &format!("/api/session/{}", ids::encode(&session_id)),
                    &[],
                    Some(&json!({ "title": title })),
                )
                .await
                .map_err(map_http_err)?;
            Ok(())
        })
    }

    fn start_turn<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, ()> {
        Box::pin(async move {
            let raw_text = input
                .get("message")
                .and_then(|m| m.get("text"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            let thread_id = input["threadId"].as_str().unwrap_or_default();
            // Tool calls carry the thread's Ocean server name, registered or not.
            let mcp_name =
                (!thread_id.is_empty()).then(|| super::mcp::ocean_mcp_server_name(thread_id));
            let (session_id, matched_cmd) = self
                .state
                .lock()
                .ok()
                .and_then(|s| {
                    let sid = session_id_for_call(&s, input)?;
                    let bare = input["message"]["attachments"]
                        .as_array()
                        .is_none_or(Vec::is_empty);
                    let cmd = raw_text
                        .trim()
                        .strip_prefix('/')
                        .filter(|_| bare)
                        .map(|rest| rest.split_once(char::is_whitespace).unwrap_or((rest, "")))
                        .filter(|(name, _)| s.commands.iter().any(|c| c == name))
                        .map(|(name, text)| (name.to_string(), text.trim_start().to_string()));
                    Some((sid, cmd))
                })
                .ok_or_else(|| {
                    LiveError::Invalid("no active OpenCode session for startTurn".into())
                })?;

            if let Some(policy) = input.get("runtimePolicy") {
                self.prepare_access(&session_id, policy).await?;
            }
            self.prepare_model(&session_id, &input["modelSelection"])
                .await?;

            let mut ocean = false;
            if !thread_id.is_empty() {
                let directory = match input["runtimePolicy"]["cwd"].as_str() {
                    Some(cwd) if !cwd.is_empty() => cwd.to_string(),
                    _ => self
                        .state
                        .lock()
                        .ok()
                        .map(|st| st.directory.clone())
                        .unwrap_or_default(),
                };
                ocean = self.prepare_mcp(thread_id, &directory).await;
            }

            self.put_instructions(&session_id, input, ocean).await;

            let now = now_iso(&self.hooks);
            let is_command = matched_cmd.is_some();
            let start_events = self
                .state
                .lock()
                .ok()
                .map(|mut st| {
                    st.last_activity = Instant::now();
                    st.tree
                        .start_turn(&session_id, input, mcp_name, is_command, &now)
                })
                .unwrap_or_default();
            self.emit_all(start_events);

            // A turn OpenCode already runs: nothing is sent for it.
            let continuation = Self::is_continuation(&input["message"]);
            let played = self.play_wake(&session_id, continuation);
            if continuation {
                if !played {
                    self.end_turn(&session_id, "succeeded", None);
                }
                return Ok(());
            }

            let goal = self
                .native_goals()
                .then(|| goals::goal_command(&input["message"]))
                .flatten();
            if goal == Some(goals::GoalCommand::Show) {
                self.read_goal(&session_id).await;
                self.end_control_turn(&session_id);
                return Ok(());
            }

            if let Some((name, text)) = matched_cmd {
                let control = goal == Some(goals::GoalCommand::Control);
                return self.run_command(&session_id, &name, &text, control).await;
            }

            let (text, images) = self.prompt_parts(&input["message"]);
            // Named after the turn, so a reconnect finds where it began.
            let mut prompt_body = json!({ "text": text });
            if let Some(id) = self
                .state
                .lock()
                .ok()
                .and_then(|st| st.tree.prompt_id(&session_id))
            {
                prompt_body["id"] = json!(id);
            }
            let cwd = input["runtimePolicy"]["cwd"].as_str();
            self.add_skills(&mut prompt_body, cwd, &input["message"])
                .await;
            if !self.send_prompt(&session_id, &prompt_body, images).await? {
                self.end_turn(&session_id, "interrupted", None);
            }
            Ok(())
        })
    }

    fn compact_thread<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, ()> {
        Box::pin(async move {
            let session_id = self
                .state
                .lock()
                .ok()
                .and_then(|s| session_id_for_call(&s, input))
                .ok_or_else(|| LiveError::Invalid("no active OpenCode session".into()))?;
            let mcp_name = input["threadId"]
                .as_str()
                .map(super::mcp::ocean_mcp_server_name);
            let now = now_iso(&self.hooks);
            let start_events = self
                .state
                .lock()
                .ok()
                .map(|mut st| {
                    st.last_activity = Instant::now();
                    st.tree
                        .start_turn(&session_id, input, mcp_name, false, &now)
                })
                .unwrap_or_default();
            self.emit_all(start_events);
            let _ = self
                .server()
                .client
                .request_json(
                    "POST",
                    &format!("/api/session/{}/compact", ids::encode(&session_id)),
                    &[],
                    Some(&json!({})),
                )
                .await
                .map_err(map_http_err)?;
            Ok(())
        })
    }

    fn steer_turn<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, ()> {
        Box::pin(async move {
            let (text, images) = self.prompt_parts(&input["message"]);
            let steer_id = input
                .get("message")
                .and_then(|m| m.get("messageId"))
                .and_then(Value::as_str)
                .map(String::from)
                .unwrap_or_else(|| format!("steer-{}", (self.hooks.uuid)()));
            let (session_id, steer_ev) = self
                .state
                .lock()
                .ok()
                .and_then(|mut s| {
                    let sid = session_id_for_call(&s, input)?;
                    let ev = s.tree.on_steer_sent(&sid, &steer_id);
                    Some((sid, ev))
                })
                .ok_or_else(|| LiveError::Invalid("no active OpenCode session".into()))?;
            if let Some(ev) = steer_ev {
                self.emit_event(ev);
            }
            // OpenCode takes only ids that start `msg_`.
            let mut body = json!({
                "id": format!("msg_ocean_steer_{session_id}:{steer_id}"),
                "text": text,
                "delivery": "steer",
            });
            self.add_skills(&mut body, None, &input["message"]).await;
            self.send_prompt(&session_id, &body, images).await?;
            let should_background = self
                .state
                .lock()
                .ok()
                .is_some_and(|mut s| s.tree.on_steer_accepted(&session_id, &steer_id));
            if should_background {
                let client = self.server().client.clone();
                let sid = session_id;
                tokio::spawn(async move {
                    let _ = client
                        .request_json(
                            "POST",
                            &format!("/api/session/{}/background", ids::encode(&sid)),
                            &[],
                            Some(&json!({})),
                        )
                        .await;
                });
            }
            Ok(())
        })
    }

    fn interrupt_turn<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, ()> {
        Box::pin(async move {
            let session_id = self
                .state
                .lock()
                .ok()
                .and_then(|s| session_id_for_call(&s, input))
                .ok_or_else(|| LiveError::Invalid("no active OpenCode session".into()))?;
            // A user's Stop ends what runs behind the turn; steering leaves it.
            if input["requestRuntimeRestart"] == true {
                self.stop_background(&session_id).await;
            }
            // Nothing to stop once the turn it names has ended.
            let turn = input["providerTurnId"].as_str();
            let running = self
                .state
                .lock()
                .is_ok_and(|mut s| s.tree.mark_interrupted(&session_id, turn));
            if !running {
                return Ok(());
            }
            self.stop_turn(&session_id).await?;
            Ok(())
        })
    }

    fn respond_to_request<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, ()> {
        Box::pin(async move {
            let request_id = input
                .get("requestId")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    LiveError::Invalid("respondToRuntimeRequest missing requestId".into())
                })?;
            let decision = input.get("decision").and_then(Value::as_str);
            let answers = input
                .get("answers")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();

            let req = self
                .state
                .lock()
                .ok()
                .and_then(|mut st| st.tree.begin_answering_request(request_id))
                .ok_or_else(|| {
                    LiveError::Invalid(format!("no pending OpenCode request {request_id}"))
                })?;

            match &req.kind {
                PendingRequestKind::Permission {
                    action,
                    resources,
                    save,
                } => {
                    let dec = decision.unwrap_or("decline");
                    if matches!(dec, "acceptForSession" | "acceptAlways") && !save.is_empty() {
                        let root = self
                            .state
                            .lock()
                            .ok()
                            .and_then(|st| st.tree.active_root_session_id.clone())
                            .unwrap_or_else(|| req.session_id.clone());
                        if let Some(mut access) = self.access_of(&root)
                            && super::mcp::record_session_grants(&mut access.grants, action, save)
                            && let Err(error) = self.write_rules(&root, access).await
                        {
                            eprintln!("could not record a permission for this session: {error}");
                        }
                    }
                    if dec == "decline" {
                        let note =
                            format!("The user declined {} {}.", action, resources.join(", "));
                        let _ = self
                            .server()
                            .client
                            .request_json(
                                "POST",
                                &format!("/api/session/{}/synthetic", ids::encode(&req.session_id)),
                                &[],
                                Some(&json!({
                                    "text": note,
                                    "delivery": "steer",
                                    "resume": false,
                                })),
                            )
                            .await;
                    }
                    let approves = matches!(dec, "accept" | "acceptForSession" | "acceptAlways");
                    let mut body = json!({
                        "decision": if approves { "once" } else { "reject" },
                    });
                    if dec == "decline" {
                        body["message"] = json!(DECLINED_MESSAGE);
                    }
                    let _ = self
                        .server()
                        .client
                        .request_json(
                            "POST",
                            &format!(
                                "/api/session/{}/permission/{}/reply",
                                ids::encode(&req.session_id),
                                ids::encode(&req.native_id)
                            ),
                            &[],
                            Some(&body),
                        )
                        .await
                        .map_err(map_http_err)?;
                }
                PendingRequestKind::Form { form } => {
                    let has_answer =
                        !answers.is_empty() && !matches!(decision, Some("decline" | "cancel"));
                    if has_answer {
                        let answer = super::translator::form_answer(form, &answers);
                        let _ = self
                            .server()
                            .client
                            .request_json(
                                "POST",
                                &format!(
                                    "/api/session/{}/form/{}/reply",
                                    ids::encode(&req.session_id),
                                    ids::encode(&req.native_id)
                                ),
                                &[],
                                Some(&json!({ "answer": answer })),
                            )
                            .await
                            .map_err(map_http_err)?;
                    } else {
                        let _ = self
                            .server()
                            .client
                            .request_json(
                                "DELETE",
                                &format!(
                                    "/api/session/{}/form/{}",
                                    ids::encode(&req.session_id),
                                    ids::encode(&req.native_id)
                                ),
                                &[],
                                None,
                            )
                            .await
                            .map_err(map_http_err)?;
                    }
                }
            }
            let now = now_iso(&self.hooks);
            let session_ev = self
                .state
                .lock()
                .ok()
                .and_then(|mut st| st.tree.finish_answering_request(&now));
            if let Some(ev) = session_ev {
                self.emit_event(ev);
            }
            Ok(())
        })
    }

    fn rollback_thread<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, Value> {
        Box::pin(self.roll_back(input))
    }

    // The server is shared and outlives the session, so work does too.
    fn background_work_ends_with_process(&self) -> bool {
        false
    }

    fn has_pending_background_work(&self) -> bool {
        self.state
            .lock()
            .ok()
            .is_some_and(|st| st.tree.has_pending_background_work())
    }

    fn idle_for(&self) -> Option<Duration> {
        self.state.lock().ok().and_then(|st| {
            if st.tree.has_active_turn()
                || !st.tree.pending_requests.is_empty()
                || st.wakes.holding()
            {
                None
            } else {
                Some(st.last_activity.elapsed())
            }
        })
    }

    fn ended(&self) -> bool {
        self.ended_flag.load(Ordering::Relaxed)
    }

    fn running_processes(&self) -> u32 {
        u32::from(!self.ended_flag.load(Ordering::Relaxed) && !self.server().external)
    }

    fn process_id(&self) -> u32 {
        self.server().pid()
    }

    fn unload_thread<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, ()> {
        Box::pin(async move {
            if let Some(thread_id) = input["providerThread"]["appThreadId"].as_str() {
                self.remove_thread_mcp(thread_id).await;
            }
            Ok(())
        })
    }

    fn close(&self) -> LiveFuture<'_, ()> {
        Box::pin(async move {
            self.remove_mcp().await;
            self.ended_flag.store(true, Ordering::Relaxed);
            let _ = self.stop_tx.send(true);
            let lease = self.lease.lock().ok().map(|lease| Arc::clone(&lease));
            if let Some(lease) = lease {
                lease.release().await;
            }
            Ok(())
        })
    }
}
