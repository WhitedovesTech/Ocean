//! Reusable MCP-over-ACP bridge trait matching `packages/provider-acp/src/server/mcpOverAcpBridge.ts`.

use std::path::Path;

use serde_json::{Value, json};

use crate::live::{LiveFuture, env::Environment, process::resolve_program};

/// Host-supplied handler for ACP `_mcp/*` requests (connect, message, disconnect, notification).
pub trait AcpMcpHandler: Send + Sync {
    fn connect<'a>(&'a self, params: &'a Value) -> LiveFuture<'a, Value>;
    fn message<'a>(&'a self, params: &'a Value) -> LiveFuture<'a, Value>;
    fn disconnect<'a>(&'a self, params: &'a Value) -> LiveFuture<'a, Value>;
    fn notification<'a>(&'a self, _params: &'a Value) -> LiveFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }
}

/// Default no-op bridge returning method-not-supported when the host has no MCP servers attached.
#[derive(Debug, Default)]
pub struct DisabledAcpMcpHandler;

impl AcpMcpHandler for DisabledAcpMcpHandler {
    fn connect<'a>(&'a self, _params: &'a Value) -> LiveFuture<'a, Value> {
        Box::pin(async { Ok(json!({ "ok": false, "error": "MCP bridge disabled" })) })
    }

    fn message<'a>(&'a self, _params: &'a Value) -> LiveFuture<'a, Value> {
        Box::pin(async { Ok(json!({ "ok": false, "error": "MCP bridge disabled" })) })
    }

    fn disconnect<'a>(&'a self, _params: &'a Value) -> LiveFuture<'a, Value> {
        Box::pin(async { Ok(json!({})) })
    }
}

/// The header that asks Ocean's server to hide its optional tools.
const TOOL_EXPOSURE_HEADER: &str = "ocean-tool-exposure";
/// The subcommand of the server's own program that relays stdio to its MCP endpoint.
pub const BRIDGE_COMMAND: &str = "acp-mcp-bridge";

/// Copied from Node's `ACP_MCP_CALL_LAUNCHER`.
const CALL_LAUNCHER: &str = "@echo off\r\n\
setlocal EnableExtensions DisableDelayedExpansion\r\n\
set \"ELECTRON_RUN_AS_NODE=1\"\r\n\
if not defined OCEAN_ACP_MCP_ENTRYPOINT goto packaged\r\n\
\"%OCEAN_ACP_MCP_NODE%\" \"%OCEAN_ACP_MCP_ENTRYPOINT%\" acp-mcp-call %*\r\n\
exit /b %errorlevel%\r\n\
:packaged\r\n\
\"%OCEAN_ACP_MCP_NODE%\" acp-mcp-call %*\r\n";

/// Writes the script a Windows agent's shell calls Ocean's tools with.
pub fn write_call_launcher(state_dir: &Path) -> Option<String> {
    if !cfg!(windows) {
        return None;
    }
    let folder = state_dir.join("acp");
    let path = folder.join("acp-mcp-call.cmd");
    let written =
        std::fs::create_dir_all(&folder).and_then(|()| std::fs::write(&path, CALL_LAUNCHER));
    match written {
        Ok(()) => Some(path.to_string_lossy().into_owned()),
        Err(error) => {
            eprintln!("Could not write the ACP terminal tool launcher: {error}");
            None
        }
    }
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}

/// Node's `mcpServerVariableRecord` as the name and value pairs ACP takes.
fn pairs(list: &Value) -> Vec<Value> {
    let mut record: Vec<(&str, &str)> = Vec::new();
    for variable in list.as_array().into_iter().flatten() {
        let (name, value) = (text(variable, "name"), text(variable, "value"));
        if variable["valueRedacted"] == true && value.is_empty() {
            continue;
        }
        match record.iter_mut().find(|(known, _)| *known == name) {
            Some(known) => known.1 = value,
            None => record.push((name, value)),
        }
    }
    record
        .into_iter()
        .map(|(name, value)| json!({ "name": name, "value": value }))
        .collect()
}

/// What an agent is offered of a thread's MCP session.
pub struct McpOffer<'a> {
    /// Node's `McpProviderSessionConfig`, if the thread has one.
    pub session: Option<&'a Value>,
    /// The server program, which also runs the stdio bridge.
    pub program: String,
    /// The driver takes Ocean's server over HTTP when the agent has it.
    pub over_http: bool,
    /// The driver hides optional tools behind `tool_search` and `tool_call`.
    pub proxy_tools: bool,
    /// The environment a bare command name is looked up in.
    pub environment: &'a Environment,
}

impl McpOffer<'_> {
    /// The `mcpServers` of a session request, as Node chooses them from what
    /// the agent's `initialize` reply takes.
    pub fn servers(&self, initialize: &Value, unadvertised_http: bool) -> Vec<Value> {
        let Some(session) = self.session else {
            return Vec::new();
        };
        let endpoint = text(session, "endpoint");
        let authorization = text(session, "authorizationHeader");
        let advertised = initialize["agentCapabilities"]["mcpCapabilities"]["http"] == true;
        let gateway = format!("{endpoint}/up/");
        let user = session["tools"]["servers"].as_array().into_iter().flatten();
        let routed = |server: &Value| {
            server["transport"]["type"] != "stdio"
                && text(&server["transport"], "url").starts_with(&gateway)
        };
        let entry = |server: &Value| {
            let transport = &server["transport"];
            if transport["type"] == "stdio" {
                let command = text(transport, "command");
                let resolved = resolve_program(command, self.environment);
                json!({
                    "name": server["name"],
                    "command": resolved.to_string_lossy(),
                    "args": transport["args"],
                    "env": pairs(&transport["env"]),
                })
            } else {
                json!({
                    "type": "http",
                    "name": server["name"],
                    "url": transport["url"],
                    "headers": pairs(&transport["headers"]),
                })
            }
        };
        let mut servers = Vec::new();
        if self.over_http && advertised {
            let mut headers = vec![json!({ "name": "Authorization", "value": authorization })];
            if self.proxy_tools {
                headers.push(json!({ "name": TOOL_EXPOSURE_HEADER, "value": "deferred-proxy" }));
            }
            servers.push(json!({
                "type": "http", "name": "ocean", "url": endpoint, "headers": headers,
            }));
            servers.extend(user.map(entry));
        } else {
            let mut env = vec![
                json!({ "name": "ELECTRON_RUN_AS_NODE", "value": "1" }),
                json!({ "name": "OCEAN_ACP_MCP_ENDPOINT", "value": endpoint }),
                json!({ "name": "OCEAN_ACP_MCP_AUTHORIZATION", "value": authorization }),
            ];
            if self.proxy_tools {
                env.push(
                    json!({ "name": "OCEAN_ACP_MCP_TOOL_EXPOSURE", "value": "deferred-proxy" }),
                );
            }
            servers.push(json!({
                "name": "ocean",
                "command": self.program,
                "args": [BRIDGE_COMMAND],
                "env": env,
            }));
            let all: Vec<&Value> = user.collect();
            servers.extend(
                all.iter()
                    .filter(|server| !routed(server))
                    .map(|s| entry(s)),
            );
            // Servers Ocean signed in to are reached through the bridge too.
            servers.extend(all.iter().filter(|server| routed(server)).map(|server| {
                json!({
                    "name": server["name"],
                    "command": self.program,
                    "args": [BRIDGE_COMMAND],
                    "env": [
                        { "name": "ELECTRON_RUN_AS_NODE", "value": "1" },
                        { "name": "OCEAN_ACP_MCP_ENDPOINT", "value": server["transport"]["url"] },
                        { "name": "OCEAN_ACP_MCP_AUTHORIZATION", "value": authorization },
                    ],
                })
            }));
        }
        // An agent that does not take HTTP rejects the whole session over one entry.
        if !(advertised || unadvertised_http) {
            servers.retain(|server| server["type"] != "http");
        }
        servers
    }
}

/// The variables every process of the agent inherits, so that a tool run from
/// its shell finds its thread and Ocean's tools.
pub fn process_environment(
    session: &Value,
    program: &str,
    call_launcher: Option<&str>,
) -> Vec<(String, String)> {
    let mut variables = vec![
        ("OCEAN_THREAD_ID".into(), text(session, "threadId").into()),
        (
            "OCEAN_ACP_MCP_ENDPOINT".into(),
            text(session, "endpoint").into(),
        ),
        (
            "OCEAN_ACP_MCP_AUTHORIZATION".into(),
            text(session, "authorizationHeader").into(),
        ),
        ("OCEAN_ACP_MCP_NODE".into(), program.into()),
    ];
    if let Some(launcher) = call_launcher {
        variables.push(("OCEAN_ACP_MCP_CALL".into(), launcher.into()));
    }
    variables
}
