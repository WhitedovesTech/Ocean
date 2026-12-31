//! Live OpenCode 2 session implementing `crate::live::LiveSession`.
//!
//! All event projection, multi-session subagent routing, background-task rosters,
//! wake-turn handling, and SSE-disconnect settlement live in `super::sessions::OpenCodeSessionTree`.

use std::{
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
    server::{OpenCodeServer, OpenCodeServerConfig, ServerLease, SharedServer},
    sessions::OpenCodeSessionTree,
    translator::PendingRequestKind,
};
use crate::{
    ids,
    live::{Hooks, LiveError, LiveFuture, LiveSession, SessionEvent},
};

const DRIVER: &str = "opencode";
const DECLINED_MESSAGE: &str = "The user declined this action.";

struct SessionState {
    tree: OpenCodeSessionTree,
    directory: String,
    last_activity: Instant,
    ended: bool,
    instructions_sent: bool,
    grants: Vec<super::mcp::PermissionRule>,
    runtime_mode: String,
    extra_roots: Vec<String>,
    app_thread_id: String,
    mcp_server_name: Option<String>,
    commands: Vec<String>,
}

/// Optional host sink invoked for recovered code-mode tool calls (`html_render`, `send_to_user`).
pub type CodeModeCallSink = Arc<dyn Fn(&str, &Value) + Send + Sync>;

/// Live OpenCode 2 provider session speaking HTTP + SSE to an external or owned server.
pub struct OpenCodeSession {
    server: Arc<OpenCodeServer>,
    lease: ServerLease,
    hooks: Hooks,
    state: Arc<Mutex<SessionState>>,
    events: mpsc::Sender<SessionEvent>,
    stop_tx: watch::Sender<bool>,
    ended_flag: Arc<AtomicBool>,
    code_mode_sink: Arc<Mutex<Option<CodeModeCallSink>>>,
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

fn map_http_err(err: super::http::OpenCodeHttpError) -> LiveError {
    LiveError::Invalid(err.to_string())
}

/// The session permissions of one thread; `None` grants nothing of Ocean's MCP server.
fn thread_rules(
    runtime_mode: &str,
    extra_roots: &[String],
    grants: &[super::mcp::PermissionRule],
    app_thread_id: &str,
    external: bool,
) -> Vec<super::mcp::PermissionRule> {
    let ocean =
        (!app_thread_id.is_empty()).then(|| super::mcp::ocean_mcp_server_name(app_thread_id));
    super::mcp::session_rules(
        runtime_mode,
        extra_roots,
        grants,
        ocean.as_deref(),
        &[],
        &[],
        &[],
        !external,
    )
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

        let tree = OpenCodeSessionTree::new(
            instance_id.to_string(),
            provider_session_id,
            directory.clone(),
            model_name,
            models,
            now,
        );

        let (stop_tx, stop_rx) = watch::channel(false);
        let state = Arc::new(Mutex::new(SessionState {
            tree,
            directory,
            last_activity: Instant::now(),
            ended: false,
            instructions_sent: false,
            grants: Vec::new(),
            runtime_mode: input
                .get("runtimePolicy")
                .and_then(|p| p.get("runtimeMode"))
                .and_then(Value::as_str)
                .unwrap_or("approval-required")
                .to_string(),
            extra_roots: Vec::new(),
            app_thread_id: input
                .get("threadId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            mcp_server_name: None,
            commands,
        }));

        let session = Arc::new(Self {
            server,
            lease,
            hooks,
            state,
            events,
            stop_tx,
            ended_flag: Arc::new(AtomicBool::new(false)),
            code_mode_sink: Arc::new(Mutex::new(None)),
        });

        if let Some(mcp_cfg) = input.get("mcpServer")
            && let Some(name) = mcp_cfg.get("name").and_then(Value::as_str)
            && let Some(cfg) = mcp_cfg.get("config")
        {
            session.register_mcp_server(name, cfg).await?;
        }

        let sse_session = Arc::clone(&session);
        tokio::spawn(async move {
            sse_session.sse_loop(stop_rx).await;
        });

        Ok(session)
    }

    /// Attaches a host callback for recovered code-mode calls (`html_render` / `send_to_user`).
    pub fn set_code_mode_sink(&self, sink: CodeModeCallSink) {
        if let Ok(mut guard) = self.code_mode_sink.lock() {
            *guard = Some(sink);
        }
    }

    /// Registers an MCP server in OpenCode 2's directory and connects it.
    pub async fn register_mcp_server(
        &self,
        server_name: &str,
        config: &Value,
    ) -> Result<(), LiveError> {
        let dir = self
            .state
            .lock()
            .ok()
            .map(|s| s.directory.clone())
            .unwrap_or_default();
        let query = [("location[directory]", dir.as_str())];
        let encoded = ids::encode(server_name);
        let _ = self
            .server
            .client
            .request_json(
                "PUT",
                &format!("/api/experimental/mcp/{encoded}"),
                &query,
                Some(config),
            )
            .await
            .map_err(map_http_err)?;
        let _ = self
            .server
            .client
            .request_json(
                "POST",
                &format!("/api/experimental/mcp/{encoded}/connect"),
                &query,
                Some(&json!({})),
            )
            .await
            .map_err(map_http_err)?;
        if let Ok(mut st) = self.state.lock() {
            st.mcp_server_name = Some(server_name.to_string());
        }
        Ok(())
    }

    /// Removes a previously registered MCP server from OpenCode 2's directory.
    pub async fn remove_mcp_server(&self, server_name: &str) -> Result<(), LiveError> {
        let dir = self
            .state
            .lock()
            .ok()
            .map(|s| s.directory.clone())
            .unwrap_or_default();
        let query = [("location[directory]", dir.as_str())];
        let _ = self
            .server
            .client
            .request_json(
                "DELETE",
                &format!("/api/experimental/mcp/{}", ids::encode(server_name)),
                &query,
                None,
            )
            .await
            .map_err(map_http_err)?;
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
        let before_msg = input
            .get("providerTurnId")
            .and_then(Value::as_str)
            .and_then(|selected_id| {
                let turns = input.get("sourceProviderTurns").and_then(Value::as_array)?;
                let idx = turns
                    .iter()
                    .position(|t| t.get("id").and_then(Value::as_str) == Some(selected_id))?;
                turns
                    .get(idx + 1)
                    .and_then(|t| t.get("nativeTurnRef"))
                    .and_then(|r| r.get("nativeId"))
                    .and_then(Value::as_str)
                    .map(String::from)
            });
        let mut fork_body = json!({});
        if let Some(before) = &before_msg {
            let _ = self
                .server
                .client
                .request_json(
                    "GET",
                    &format!(
                        "/api/session/{}/message/{}",
                        ids::encode(&source_id),
                        ids::encode(before)
                    ),
                    &[],
                    None,
                )
                .await
                .map_err(map_http_err)?;
            fork_body["before"] = json!(before);
        }
        let resp = self
            .server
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
        let (target_dir, runtime_mode, extra_roots, grants) = self
            .state
            .lock()
            .ok()
            .map(|st| {
                (
                    input
                        .get("runtimePolicy")
                        .and_then(|p| p.get("cwd"))
                        .and_then(Value::as_str)
                        .map(String::from)
                        .unwrap_or_else(|| st.directory.clone()),
                    input
                        .get("runtimePolicy")
                        .and_then(|p| p.get("runtimeMode"))
                        .and_then(Value::as_str)
                        .map(String::from)
                        .unwrap_or_else(|| st.runtime_mode.clone()),
                    st.extra_roots.clone(),
                    st.grants.clone(),
                )
            })
            .unwrap_or_default();
        let rules = thread_rules(
            &runtime_mode,
            &extra_roots,
            &grants,
            input
                .get("targetThreadId")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            self.server.external,
        );
        let _ = self
            .server
            .client
            .request_json(
                "PATCH",
                &format!("/api/session/{}", ids::encode(&forked_id)),
                &[],
                Some(&json!({ "permissions": rules })),
            )
            .await
            .map_err(map_http_err)?;
        if !target_dir.is_empty() && !forked_dir.is_empty() && forked_dir != target_dir {
            let _ = self
                .server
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
        let models = load_catalog(&self.server.client, dir.as_deref())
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

    async fn sse_loop(self: Arc<Self>, stop_rx: watch::Receiver<bool>) {
        let res = self
            .server
            .client
            .stream_events_with_disconnect(
                stop_rx,
                Duration::from_millis(200),
                Duration::from_secs(5),
                None,
                |ev| {
                    let now = now_iso(&self.hooks);
                    let (emitted, recovered_calls, background_session) =
                        if let Ok(mut st) = self.state.lock() {
                            st.last_activity = Instant::now();
                            let (emitted, _done, recovered) =
                                st.tree.on_sse_event(&ev, self.hooks.uuid.as_ref(), &now);
                            let bg = match &ev {
                                crate::opencode::http::SseStreamEvent::Event(payload)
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
                            (emitted, recovered, bg)
                        } else {
                            return false;
                        };
                    self.emit_all(emitted);
                    if let Some(sid) = background_session {
                        let client = self.server.client.clone();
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
                    if !recovered_calls.is_empty() {
                        let sink = self.code_mode_sink.lock().ok().and_then(|g| g.clone());
                        for (thread_id, provider_turn_id, tool_name, args) in recovered_calls {
                            if let Some(ref cb) = sink {
                                cb(&tool_name, &args);
                            }
                            self.emit_event(json!({
                                "type": "code_mode.call_recovered",
                                "driver": DRIVER,
                                "threadId": thread_id,
                                "providerTurnId": provider_turn_id,
                                "toolName": tool_name,
                                "input": args,
                            }));
                        }
                    }
                    true
                },
                || {
                    if self.ended_flag.load(Ordering::Relaxed) {
                        return;
                    }
                    let now = now_iso(&self.hooks);
                    let emitted = self
                        .state
                        .lock()
                        .ok()
                        .map(|mut st| st.tree.on_stream_disconnected(&now))
                        .unwrap_or_default();
                    self.emit_all(emitted);
                },
            )
            .await;

        if let Err(err) = res {
            self.settle_on_failure(&err.to_string());
        }
    }

    fn settle_on_failure(&self, reason: &str) {
        self.ended_flag.store(true, Ordering::Relaxed);
        let emitted = if let Ok(mut st) = self.state.lock() {
            st.ended = true;
            let now = now_iso(&self.hooks);
            st.tree.on_stream_disconnected(&now)
        } else {
            Vec::new()
        };
        self.emit_all(emitted);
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
            let runtime_mode = input
                .get("runtimePolicy")
                .and_then(|p| p.get("runtimeMode"))
                .and_then(Value::as_str)
                .unwrap_or("approval-required");
            let model_str = input
                .get("modelSelection")
                .and_then(|m| m.get("model"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let variant = input
                .get("modelSelection")
                .and_then(|m| m.get("options"))
                .and_then(Value::as_array)
                .and_then(|arr| {
                    arr.iter().find_map(|o| {
                        (o.get("id").and_then(Value::as_str) == Some("variant")
                            || o.get("id").and_then(Value::as_str) == Some("effort"))
                        .then(|| o.get("value").and_then(Value::as_str))
                        .flatten()
                    })
                });
            let extra_roots: Vec<String> = input
                .get("runtimePolicy")
                .and_then(|p| p.get("workspace"))
                .and_then(|w| w.get("extraRoots"))
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|root| root.as_str().map(String::from))
                .collect();
            let app_thread_id = input
                .get("threadId")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let mut body = json!({
                "location": { "directory": dir },
                "permissions": thread_rules(
                    runtime_mode,
                    &extra_roots,
                    &[],
                    app_thread_id,
                    self.server.external,
                ),
            });
            if let Some(model_ref) = parse_model_ref(model_str, variant) {
                body["model"] = model_ref;
            }
            let resp = self
                .server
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
                st.runtime_mode = runtime_mode.to_string();
                st.extra_roots = extra_roots;
                st.app_thread_id = thread_id.to_string();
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
            let _ = self
                .server
                .client
                .request_json(
                    "GET",
                    &format!("/api/session/{}", ids::encode(&native_id)),
                    &[],
                    None,
                )
                .await
                .map_err(map_http_err)?;
            let now = now_iso(&self.hooks);
            let thread_id = input
                .get("threadId")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let model_sel = input
                .get("modelSelection")
                .cloned()
                .unwrap_or_else(|| json!({ "instanceId": DRIVER, "model": "" }));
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
                .server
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
            let (session_id, needs_instructions, mcp_name, matched_cmd) = self
                .state
                .lock()
                .ok()
                .and_then(|mut s| {
                    let sid = session_id_for_call(&s, input)?;
                    let send_instr = !s.instructions_sent;
                    s.instructions_sent = true;
                    let cmd = raw_text
                        .strip_prefix('/')
                        .and_then(|rest| rest.split_whitespace().next())
                        .filter(|name| s.commands.iter().any(|c| c == name))
                        .map(String::from);
                    Some((sid, send_instr, s.mcp_server_name.clone(), cmd))
                })
                .ok_or_else(|| {
                    LiveError::Invalid("no active OpenCode session for startTurn".into())
                })?;

            if needs_instructions {
                let instr = input
                    .get("instructions")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let _ = self
                    .server
                    .client
                    .request_json(
                        "PUT",
                        &format!(
                            "/api/experimental/session/{}/instructions/entries/ocean",
                            ids::encode(&session_id)
                        ),
                        &[],
                        Some(&json!({ "value": instr })),
                    )
                    .await;
            }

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

            if let Some(cmd_name) = matched_cmd {
                let args = raw_text
                    .strip_prefix(&format!("/{cmd_name}"))
                    .map(str::trim)
                    .unwrap_or("");
                let _ = self
                    .server
                    .client
                    .request_json(
                        "POST",
                        &format!("/api/session/{}/command", ids::encode(&session_id)),
                        &[],
                        Some(&json!({ "command": cmd_name, "arguments": args })),
                    )
                    .await
                    .map_err(map_http_err)?;
                return Ok(());
            }

            let attachments: Vec<super::attachments::AttachmentDescriptor> = input
                .get("message")
                .and_then(|m| m.get("attachments"))
                .and_then(|a| serde_json::from_value(a.clone()).ok())
                .unwrap_or_default();
            let text = super::attachments::append_attachment_paths(raw_text, &attachments);
            let files = super::attachments::to_opencode_file_parts(&attachments);
            let mut prompt_body = json!({ "text": text });
            if !files.is_empty() {
                prompt_body["files"] = Value::Array(files);
            }
            let _ = self
                .server
                .client
                .request_json(
                    "POST",
                    &format!("/api/session/{}/prompt", ids::encode(&session_id)),
                    &[],
                    Some(&prompt_body),
                )
                .await
                .map_err(map_http_err)?;
            Ok(())
        })
    }

    fn compact_thread<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, ()> {
        Box::pin(async move {
            let (session_id, mcp_name) = self
                .state
                .lock()
                .ok()
                .and_then(|s| Some((session_id_for_call(&s, input)?, s.mcp_server_name.clone())))
                .ok_or_else(|| LiveError::Invalid("no active OpenCode session".into()))?;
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
                .server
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
            let text = input
                .get("message")
                .and_then(|m| m.get("text"))
                .and_then(Value::as_str)
                .unwrap_or_default();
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
            let _ = self
                .server
                .client
                .request_json(
                    "POST",
                    &format!("/api/session/{}/prompt", ids::encode(&session_id)),
                    &[],
                    Some(&json!({ "id": steer_id, "text": text, "delivery": "steer" })),
                )
                .await
                .map_err(map_http_err)?;
            let should_background = self
                .state
                .lock()
                .ok()
                .is_some_and(|mut s| s.tree.on_steer_accepted(&session_id, &steer_id));
            if should_background {
                let client = self.server.client.clone();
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
                .and_then(|mut s| {
                    let sid = session_id_for_call(&s, input)?;
                    s.tree.mark_interrupted(&sid);
                    Some(sid)
                })
                .ok_or_else(|| LiveError::Invalid("no active OpenCode session".into()))?;
            let _ = self
                .server
                .client
                .request_json(
                    "POST",
                    &format!("/api/session/{}/interrupt", ids::encode(&session_id)),
                    &[],
                    Some(&json!({})),
                )
                .await
                .map_err(map_http_err)?;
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
                        let rules_to_write = self.state.lock().ok().and_then(|mut st| {
                            super::mcp::record_session_grants(&mut st.grants, action, save).then(
                                || {
                                    thread_rules(
                                        &st.runtime_mode,
                                        &st.extra_roots,
                                        &st.grants,
                                        &st.app_thread_id,
                                        self.server.external,
                                    )
                                },
                            )
                        });
                        if let Some(rules) = rules_to_write {
                            let _ = self
                                .server
                                .client
                                .request_json(
                                    "PATCH",
                                    &format!("/api/session/{}", ids::encode(&req.session_id)),
                                    &[],
                                    Some(&json!({ "permissions": rules })),
                                )
                                .await;
                        }
                    }
                    if dec == "decline" {
                        let note =
                            format!("The user declined {} {}.", action, resources.join(", "));
                        let _ = self
                            .server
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
                        .server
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
                            .server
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
                            .server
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
        Box::pin(async move {
            let session_id = self
                .state
                .lock()
                .ok()
                .and_then(|mut s| {
                    s.tree.suppress_connecting_on_exit = true;
                    session_id_for_call(&s, input)
                })
                .ok_or_else(|| LiveError::Invalid("no active OpenCode session".into()))?;
            let message_id = input
                .get("messageId")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let staged = self
                .server
                .client
                .request_json(
                    "POST",
                    &format!("/api/session/{}/revert/stage", ids::encode(&session_id)),
                    &[],
                    Some(&json!({ "messageID": message_id })),
                )
                .await
                .map_err(map_http_err)?;
            let _ = self
                .server
                .client
                .request_json(
                    "POST",
                    &format!("/api/session/{}/revert/commit", ids::encode(&session_id)),
                    &[],
                    Some(&json!({})),
                )
                .await
                .map_err(map_http_err)?;
            Ok(staged.unwrap_or(Value::Null))
        })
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
            if st.tree.has_active_turn() || !st.tree.pending_requests.is_empty() {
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
        u32::from(!self.ended_flag.load(Ordering::Relaxed) && !self.server.external)
    }

    fn process_id(&self) -> u32 {
        self.server.pid()
    }

    fn close(&self) -> LiveFuture<'_, ()> {
        Box::pin(async move {
            let mcp_name = self
                .state
                .lock()
                .ok()
                .and_then(|mut s| s.mcp_server_name.take());
            if let Some(name) = mcp_name {
                let _ = self.remove_mcp_server(&name).await;
            }
            self.ended_flag.store(true, Ordering::Relaxed);
            let _ = self.stop_tx.send(true);
            self.lease.release().await;
            Ok(())
        })
    }
}
