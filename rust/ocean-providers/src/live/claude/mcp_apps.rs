//! MCP Apps on a Claude process: capturing an app with its tool row, the
//! requests its page may make, and the notes it leaves for the model.

use std::{collections::VecDeque, sync::Arc, time::Duration};

use base64::Engine as _;
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};
use tokio::task::JoinHandle;

use super::{ClaudeSession, Inner, Program, State};
use crate::{
    live::{LiveError, LiveFuture, McpApps},
    mcp_app,
};

/// Without these, tools carry no `_meta.ui` and a model-shaped result would
/// reach the app.
const CAPABILITIES: [&str; 3] = [
    "mcp_tool_ui_meta_v1",
    "mcp_read_resource_v1",
    "mcp_call_result_not_for_model_v1",
];

/// A slow capture delays only this session's stream, and only this long.
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(20);

fn supported(state: &State) -> bool {
    CAPABILITIES
        .iter()
        .all(|needed| state.capabilities.contains(*needed))
}

/// `^\/[^\s/]+(?:\s|$)`: a command, which runs only when it opens the prompt.
fn is_slash_command(content: &str) -> bool {
    content.strip_prefix('/').is_some_and(|rest| {
        let word = rest
            .find(|c: char| c.is_whitespace() || c == '/')
            .unwrap_or(rest.len());
        word > 0 && !rest[word..].starts_with('/')
    })
}

/// Puts the notes the conversation does not hold ahead of the prompt, as quoted
/// user input. Gives every note's digest and the bytes added, or `None` when
/// nothing was: a slash command takes none, and they wait for the next turn.
pub(super) fn add_notes(
    content: &mut Value,
    composed: bool,
    entries: &Value,
    seen: &Value,
) -> Option<(Value, u64)> {
    if !composed && content.as_str().is_some_and(is_slash_command) {
        return None;
    }
    let mut digests = Map::new();
    let mut blocks = Vec::new();
    for entry in entries.as_array().into_iter().flatten() {
        let key = entry["key"].as_str().unwrap_or_default();
        let text = entry["text"].as_str().unwrap_or_default();
        let digest = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(Sha256::digest(text.as_bytes()));
        if seen[key] != digest.as_str() {
            let updated = entry["updatedAt"]
                .as_str()
                .map(|at| format!(" updated_at=\"{at}\""))
                .unwrap_or_default();
            blocks.push(json!({
                "type": "text",
                "text": format!("<external_{key}{updated}>{text}</external_{key}>"),
            }));
        }
        digests.insert(key.to_string(), json!(digest));
    }
    if blocks.is_empty() {
        return None;
    }
    let bytes = serde_json::to_string(&blocks).map_or(0, |written| written.len() as u64);
    match content.take() {
        Value::Array(rest) => blocks.extend(rest),
        text => blocks.push(json!({ "type": "text", "text": text })),
    }
    *content = Value::Array(blocks);
    Some((Value::Object(digests), bytes))
}

impl Inner {
    /// Holds the stream behind a result whose app is still being read: the
    /// answers to that read arrive on the same stream. `releasing` is the task
    /// that lets the held frames go.
    pub(super) fn hold(
        self: &Arc<Self>,
        program: &Arc<Program>,
        message: &Value,
        releasing: &mut Option<JoinHandle<()>>,
    ) -> bool {
        let kind = message["type"].as_str().unwrap_or_default();
        if kind.starts_with("control") || kind == "keep_alive" {
            return false;
        }
        let mut state = self.lock();
        if message["type"] == "system"
            && message["subtype"] == "init"
            && message["parent_tool_use_id"].is_null()
        {
            state.capabilities = message["capabilities"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|name| name.as_str().map(String::from))
                .collect();
        }
        if let Some(held) = state.held.as_mut() {
            held.push_back(message.clone());
            return true;
        }
        if !supported(&state) || state.translator.app_calls(message).1.is_empty() {
            return false;
        }
        state.held = Some(VecDeque::from([message.clone()]));
        drop(state);
        *releasing = Some(tokio::spawn(
            Arc::clone(self).release_held(Arc::clone(program)),
        ));
        true
    }

    async fn release_held(self: Arc<Self>, program: Arc<Program>) {
        loop {
            let (mut message, thread, calls) = {
                let mut state = self.lock();
                let Some(message) = state.held.as_mut().and_then(VecDeque::pop_front) else {
                    state.held = None;
                    return;
                };
                let (thread, calls) = if supported(&state) {
                    state.translator.app_calls(&message)
                } else {
                    Default::default()
                };
                (message, thread, calls)
            };
            for (call, name) in calls {
                let capture = self.capture_app(&program, &thread, &name);
                match tokio::time::timeout(CAPTURE_TIMEOUT, capture).await {
                    Ok(Ok(Some(app))) => message["oceanMcpApps"][&call] = app,
                    Ok(Ok(None)) => {}
                    Ok(Err(error)) => eprintln!("capturing an MCP app of {name} failed: {error}"),
                    Err(_) => eprintln!("capturing an MCP app of {name} took too long"),
                }
            }
            self.process(&program, message).await;
        }
    }

    async fn capture_app(
        &self,
        program: &Program,
        thread: &str,
        name: &str,
    ) -> Result<Option<Value>, LiveError> {
        let statuses = self.server_statuses(program).await?;
        let Some((server, tool)) = mcp_app::find_tool(&statuses, name) else {
            return Ok(None);
        };
        let Some(uri) = mcp_app::resource_uri(&tool["_meta"]) else {
            return Ok(None);
        };
        let request = json!({ "subtype": "mcp_read_resource", "serverName": server, "uri": uri });
        let read = self.control(program, request, CAPTURE_TIMEOUT).await?;
        Ok((self.hooks.capture_mcp_app)(
            thread,
            server,
            tool["name"].as_str().unwrap_or_default(),
            uri,
            &read["contents"],
        ))
    }

    async fn server_statuses(&self, program: &Program) -> Result<Vec<Value>, LiveError> {
        let request = json!({ "subtype": "mcp_status" });
        let reply = self
            .control(program, request, self.hooks.limits.request)
            .await?;
        Ok(reply["mcpServers"].as_array().cloned().unwrap_or_default())
    }

    /// The live process that ran an app's tool; an app never starts one. Servers
    /// can connect after capture, so a colliding name is checked every time.
    async fn app_statuses(
        &self,
        provider_thread: &Value,
        server: &str,
    ) -> Result<(Arc<Program>, Vec<Value>), LiveError> {
        let program = self.process_of(provider_thread)?;
        if !supported(&self.lock()) {
            return Err(LiveError::Invalid(
                "This Claude process does not support MCP Apps.".into(),
            ));
        }
        let statuses = self.server_statuses(&program).await?;
        if mcp_app::overlaps(&statuses, server) {
            return Err(LiveError::Invalid(
                "Another MCP server's tool names overlap this app's server.".into(),
            ));
        }
        Ok((program, statuses))
    }

    async fn permission_rules(&self, program: &Program) -> Result<Vec<Value>, LiveError> {
        let request = json!({ "subtype": "list_permission_rules" });
        let reply = self
            .control(program, request, self.hooks.limits.request)
            .await?;
        reply["state"]["rules"].as_array().cloned().ok_or_else(|| {
            LiveError::Invalid("Claude's permission rules could not be read.".into())
        })
    }
}

impl McpApps for ClaudeSession {
    fn list_tools<'a>(
        &'a self,
        provider_thread: &'a Value,
        server: &'a str,
    ) -> LiveFuture<'a, Vec<Value>> {
        Box::pin(async move {
            let (program, statuses) = self.inner.app_statuses(provider_thread, server).await?;
            let rules = self.inner.permission_rules(&program).await.ok();
            Ok(mcp_app::tools_of(&statuses, server)
                .iter()
                .map(|tool| mcp_app::tool_for_apps(tool, rules.as_deref()))
                .collect())
        })
    }

    fn call_tool<'a>(
        &'a self,
        provider_thread: &'a Value,
        server: &'a str,
        tool: &'a str,
        arguments: &'a Value,
    ) -> LiveFuture<'a, Value> {
        Box::pin(async move {
            let inner = &self.inner;
            let (program, statuses) = inner.app_statuses(provider_thread, server).await?;
            let name = mcp_app::claude_tool_name(server, tool);
            let same = mcp_app::tools_of(&statuses, server)
                .iter()
                .filter_map(|candidate| candidate["name"].as_str())
                .filter(|candidate| mcp_app::claude_tool_name(server, candidate) == name)
                .count();
            // `a.b` and `a_b` reach Claude as one name, so the tool that was
            // checked may not be the one that runs.
            if same > 1 {
                return Err(LiveError::Invalid(
                    "Another tool on this MCP server has the same Claude tool name.".into(),
                ));
            }
            // `mcp_call` skips Claude's permission check, so its deny rules are
            // applied here.
            let rules = inner.permission_rules(&program).await?;
            if mcp_app::rules_may_cover(&rules, &["deny"]) {
                return Err(LiveError::Invalid(format!(
                    "A Claude deny rule may cover {name}, so it was not called."
                )));
            }
            let request = json!({
                "subtype": "mcp_call",
                "tool": name,
                "arguments": arguments,
                "result_not_for_model": true,
            });
            let reply = inner
                .control(&program, request, inner.hooks.limits.request)
                .await?;
            Ok(mcp_app::call_result(&reply))
        })
    }

    fn read_resource<'a>(
        &'a self,
        provider_thread: &'a Value,
        server: &'a str,
        uri: &'a str,
    ) -> LiveFuture<'a, Value> {
        Box::pin(async move {
            let inner = &self.inner;
            let (program, _) = inner.app_statuses(provider_thread, server).await?;
            let request =
                json!({ "subtype": "mcp_read_resource", "serverName": server, "uri": uri });
            let reply = inner
                .control(&program, request, inner.hooks.limits.request)
                .await?;
            if !reply["contents"].is_array() {
                return Err(LiveError::Invalid("the resource has no contents".into()));
            }
            Ok(json!({ "contents": reply["contents"] }))
        })
    }
}
