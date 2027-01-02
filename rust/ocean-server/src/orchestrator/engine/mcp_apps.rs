//! Node's `McpAppRequests` and `McpAppModelContext`: what an MCP app's page may
//! ask of its thread's agent, and the notes it leaves for the thread's model.
//! Nothing here starts a stopped session: app views must not spend turns.

use std::{collections::HashSet, sync::Arc};

use ocean_orchestrator::{State, is_mcp_app, state::Table};
use ocean_providers::{
    live::{LiveError, LiveSession},
    mcp_app::claude_tool_name,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};

use super::{Engine, SqlState, text};
use crate::time;

const CONTEXT_MAX_BYTES: usize = 16 * 1024;

type Reason = &'static str;

/// The app a tool row is, with the provider thread that ran it.
struct App {
    server: String,
    tool: String,
    provider_thread_id: String,
}

/// The notes a thread's next turn or steer carries, as `appContext`. A `/clear`
/// run drops the notes of the history before it; a rolled back run drops its own.
pub(super) fn add_app_context(reader: &Connection, thread_id: &str, input: &mut Value) {
    match notes(reader, thread_id) {
        Ok(entries) if entries.is_empty() => {}
        Ok(entries) => input["appContext"] = Value::Array(entries),
        Err(error) => eprintln!("reading MCP app model context failed: {error}"),
    }
}

fn notes(reader: &Connection, thread_id: &str) -> rusqlite::Result<Vec<Value>> {
    reader
        .prepare_cached(include_str!("mcp_app_notes.sql"))?
        .query_map([thread_id], |row| {
            let item_id: String = row.get(0)?;
            let key: String = item_id
                .chars()
                .map(|c| match c {
                    'a'..='z' | 'A'..='Z' | '0'..='9' | '_' | '.' | '-' => c,
                    _ => '_',
                })
                .collect();
            Ok(json!({
                "key": format!("mcp_app_{key}"),
                "text": row.get::<_, String>(1)?,
                "updatedAt": row.get::<_, String>(2)?,
            }))
        })?
        .collect()
}

/// A trimmed, non-empty string of the request.
fn named<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    let value = payload[key].as_str()?.trim();
    (!value.is_empty()).then_some(value)
}

/// A tool row's app, accepted only when server and tool match the row's tool,
/// so one tool cannot pose as another server's app.
fn app_of(item: &Value) -> Option<App> {
    let name = item["toolName"].as_str()?;
    let app = &item["output"]["oceanMcpApp"];
    if item["type"] != "dynamic_tool" || !is_mcp_app(app) {
        return None;
    }
    let (server, tool) = (text(app, "server").trim(), text(app, "tool").trim());
    (name == format!("{server}.{tool}") || name == claude_tool_name(server, tool)).then(|| App {
        server: server.to_string(),
        tool: tool.to_string(),
        provider_thread_id: text(item, "providerThreadId").to_string(),
    })
}

fn callable_by_app(tool: &Value) -> bool {
    tool["_meta"]["ui"]["visibility"]
        .as_array()
        .is_none_or(|visibility| visibility.iter().any(|to| to == "app"))
}

fn adapter_failure(error: LiveError) -> Reason {
    match error {
        LiveError::Ended(_) => "session-stopped",
        error => {
            eprintln!("an MCP app request failed: {error}");
            "request-failed"
        }
    }
}

impl Engine {
    /// An `mcpApps.*` request; `None` when the payload is not one.
    pub async fn mcp_app_request(
        &self,
        method: &str,
        payload: &Value,
    ) -> Option<Result<Value, Value>> {
        let thread_id = named(payload, "threadId")?;
        let item_id = named(payload, "itemId")?;
        let answer = match method {
            "mcpApps.toolInfo" => {
                let name = named(payload, "name")?;
                self.mcp_tool_info(thread_id, item_id, name).await
            }
            "mcpApps.callTool" => {
                let name = named(payload, "name")?;
                let arguments = payload.get("arguments").filter(|value| value.is_object())?;
                self.mcp_call_tool(thread_id, item_id, name, arguments)
                    .await
            }
            "mcpApps.readResource" => {
                let uri = named(payload, "uri")?;
                self.mcp_read_resource(thread_id, item_id, uri).await
            }
            "mcpApps.updateModelContext" => {
                let conversation = named(payload, "conversationThreadId")?;
                let content = match payload.get("content") {
                    Some(content) => content.as_array()?.as_slice(),
                    None => &[],
                };
                let structured = match payload.get("structuredContent") {
                    Some(structured) => Some(structured.as_object()?),
                    None => None,
                };
                self.mcp_update_context(thread_id, item_id, conversation, content, structured)
            }
            _ => return None,
        };
        Some(answer.map_err(|reason| {
            json!({ "_tag": "McpAppRequestError", "threadId": thread_id, "reason": reason })
        }))
    }

    fn mcp_app(&self, thread_id: &str, item_id: &str) -> Result<App, Reason> {
        let stored: Option<String> = self
            .inner
            .reader()
            .query_row(
                "SELECT payload_json FROM orchestration_v2_projection_turn_items
                 WHERE thread_id = ?1 AND turn_item_id = ?2",
                params![thread_id, item_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|_| "request-failed")?;
        stored
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .and_then(|item| app_of(&item))
            .filter(|app| !app.provider_thread_id.is_empty())
            .ok_or("not-an-app")
    }

    /// The app, its provider thread and the running session that serves it.
    fn mcp_app_session(
        &self,
        thread_id: &str,
        item_id: &str,
    ) -> Result<(App, Value, Arc<dyn LiveSession>), Reason> {
        let app = self.mcp_app(thread_id, item_id)?;
        let provider_thread = SqlState(&self.inner.reader())
            .rows(thread_id, Table::ProviderThreads)
            .map_err(|_| "request-failed")?
            .into_iter()
            .find(|row| text(row, "id") == app.provider_thread_id)
            .ok_or("session-stopped")?;
        let session = self
            .session(text(&provider_thread, "providerSessionId"))
            .ok_or("session-stopped")?;
        if session.mcp_apps().is_none() {
            return Err("provider-unsupported");
        }
        Ok((app, provider_thread, session))
    }

    async fn mcp_tool(
        session: &Arc<dyn LiveSession>,
        provider_thread: &Value,
        server: &str,
        name: &str,
    ) -> Result<Option<Value>, Reason> {
        let apps = session.mcp_apps().ok_or("provider-unsupported")?;
        let tools = apps
            .list_tools(provider_thread, server)
            .await
            .map_err(adapter_failure)?;
        Ok(tools.into_iter().find(|tool| tool["name"] == name))
    }

    async fn mcp_tool_info(
        &self,
        thread_id: &str,
        item_id: &str,
        name: &str,
    ) -> Result<Value, Reason> {
        let (app, provider_thread, session) = self.mcp_app_session(thread_id, item_id)?;
        let tool = Self::mcp_tool(&session, &provider_thread, &app.server, name).await?;
        let mut info = Map::new();
        info.insert(
            "callable".into(),
            json!(tool.as_ref().is_some_and(callable_by_app)),
        );
        info.insert(
            "readOnly".into(),
            json!(
                tool.as_ref()
                    .is_some_and(|tool| tool["annotations"]["readOnlyHint"] == true)
            ),
        );
        if let Some(tool) = tool {
            if let Some(title) = tool["annotations"]["title"].as_str() {
                info.insert("title".into(), json!(title));
            }
            info.insert("tool".into(), tool);
        }
        Ok(Value::Object(info))
    }

    async fn mcp_call_tool(
        &self,
        thread_id: &str,
        item_id: &str,
        name: &str,
        arguments: &Value,
    ) -> Result<Value, Reason> {
        let (app, provider_thread, session) = self.mcp_app_session(thread_id, item_id)?;
        // Hidden tools are refused here: a check in the page cannot enforce it.
        let tool = Self::mcp_tool(&session, &provider_thread, &app.server, name).await?;
        if !tool.as_ref().is_some_and(callable_by_app) {
            return Err("tool-not-callable");
        }
        let apps = session.mcp_apps().ok_or("provider-unsupported")?;
        apps.call_tool(&provider_thread, &app.server, name, arguments)
            .await
            .map_err(adapter_failure)
    }

    async fn mcp_read_resource(
        &self,
        thread_id: &str,
        item_id: &str,
        uri: &str,
    ) -> Result<Value, Reason> {
        let (app, provider_thread, session) = self.mcp_app_session(thread_id, item_id)?;
        let apps = session.mcp_apps().ok_or("provider-unsupported")?;
        apps.read_resource(&provider_thread, &app.server, uri)
            .await
            .map_err(adapter_failure)
    }

    /// Whether `thread_id` is `ancestor` or a fork of a fork of it.
    fn forked_from(&self, thread_id: &str, ancestor: &str) -> Result<bool, Reason> {
        let reader = self.inner.reader();
        let mut seen = HashSet::new();
        let mut current = thread_id.to_string();
        while seen.insert(current.clone()) {
            if current == ancestor {
                return Ok(true);
            }
            let thread = SqlState(&reader)
                .thread(&current)
                .map_err(|_| "request-failed")?
                .ok_or("request-failed")?;
            let lineage = &thread["lineage"];
            if lineage["relationshipToParent"] != "fork" {
                break;
            }
            let Some(parent) = lineage["parentThreadId"].as_str() else {
                break;
            };
            current = parent.to_string();
        }
        Ok(false)
    }

    /// Replaces the app's note for the conversation; no content removes it.
    /// It works without a running session.
    fn mcp_update_context(
        &self,
        thread_id: &str,
        item_id: &str,
        conversation: &str,
        content: &[Value],
        structured: Option<&Map<String, Value>>,
    ) -> Result<Value, Reason> {
        let app = self.mcp_app(thread_id, item_id)?;
        // A note belongs only to the app's thread or its forks.
        if !self.forked_from(conversation, thread_id)? {
            return Err("not-an-app");
        }
        let mut texts = Vec::new();
        for block in content {
            match block["text"].as_str() {
                Some(text) if block["type"] == "text" => texts.push(text.to_string()),
                _ => return Err("unsupported-content"),
            }
        }
        if let Some(structured) = structured {
            texts.push(serde_json::to_string(structured).map_err(|_| "request-failed")?);
        }
        let note = texts.join("\n");
        if note.len() > CONTEXT_MAX_BYTES {
            return Err("request-failed");
        }
        let (conversation, item_id) = (conversation.to_string(), item_id.to_string());
        let updated_at = time::now_iso_utc();
        self.inner
            .writer
            .execute(move |conn| {
                if note.trim().is_empty() {
                    conn.execute(
                        "DELETE FROM mcp_app_model_context
                         WHERE thread_id = ?1 AND item_id = ?2",
                        params![conversation, item_id],
                    )?;
                } else {
                    conn.execute(
                        "INSERT INTO mcp_app_model_context
                           (thread_id, item_id, server, tool, text, updated_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                         ON CONFLICT(thread_id, item_id)
                         DO UPDATE SET text = excluded.text, updated_at = excluded.updated_at",
                        params![
                            conversation,
                            item_id,
                            app.server,
                            app.tool,
                            note,
                            updated_at
                        ],
                    )?;
                }
                Ok(())
            })
            .map_err(|_| "request-failed")?;
        Ok(Value::Null)
    }
}
