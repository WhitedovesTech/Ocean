//! What Ocean's MCP session changes about a Codex thread: the servers in the
//! thread's config and the context each turn carries, as `CodexAdapter.ts`
//! builds them.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{LazyLock, Mutex};

use serde_json::{Map, Value, json};

use super::{instructions, text};

const SERVER: &str = "ocean";
/// Holds the tools Codex must call directly, never from Code Mode.
const DIRECT_SERVER: &str = "ocean-direct";
const DIRECT_ONLY_TOOLS: [&str; 2] = ["ocean_thread_wait", "delegate_task"];
/// `request_secret` can wait an hour.
const TOOL_TIMEOUT_SECONDS: u64 = 65 * 60;
const THREAD_ENV: &str = "OCEAN_THREAD_ID";
const MCP_SERVER_ENV: &str = "OCEAN_MCP_SERVER";

/// Names of the MCP servers in a `config/read` config.
#[derive(Debug, Default, Clone)]
pub struct ServerNames {
    /// The ones Codex starts per thread.
    stdio: Vec<String>,
    /// The browser servers, with the start limit their config sets.
    browsers: HashMap<String, Option<f64>>,
    pub all: HashSet<String>,
    /// The config was read and leaves the auto-compaction limit unset.
    pub default_compact_limit: bool,
}

/// `config` is `null` when it could not be read.
pub fn server_names(config: &Value) -> ServerNames {
    let mut names = ServerNames {
        default_compact_limit: config.is_object()
            && config["model_auto_compact_token_limit"].is_null(),
        ..ServerNames::default()
    };
    for (name, server) in config["mcp_servers"].as_object().into_iter().flatten() {
        // Codex splits config override keys on every dot.
        if name.contains('.') || !server.is_object() {
            continue;
        }
        names.all.insert(name.clone());
        if server["command"].is_string() {
            names.stdio.push(name.clone());
        }
        if is_browser_server(server) {
            let limit = server["startup_timeout_sec"].as_f64().or_else(|| {
                server["startup_timeout_ms"]
                    .as_f64()
                    .map(|milliseconds| milliseconds / 1000.0)
                    .filter(|seconds| *seconds != 0.0)
            });
            names.browsers.insert(name.clone(), limit);
        }
    }
    names
}

/// Whether a package runner starts the Playwright or Chrome DevTools server
/// itself, with only flags without a value before the package.
fn is_browser_server(server: &Value) -> bool {
    let Some(args) = server["args"].as_array() else {
        return false;
    };
    let command = server["command"].as_str().unwrap_or_default();
    let command = command
        .strip_suffix(".cmd")
        .or_else(|| command.strip_suffix(".exe"))
        .unwrap_or(command);
    let runner = command.rsplit(['/', '\\']).next().unwrap_or(command);
    let mut args = args.iter().map(|arg| arg.as_str().unwrap_or_default());
    match runner {
        "npx" | "bunx" => {}
        "pnpm" | "yarn" if args.next() == Some("dlx") => {}
        "npm" if args.next() == Some("exec") => {}
        _ => return false,
    }
    let package =
        args.find(|arg| !matches!(*arg, "-y" | "--yes" | "-q" | "--quiet" | "--bun" | "--"));
    package.is_some_and(|package| {
        ["@playwright/mcp", "chrome-devtools-mcp"]
            .iter()
            .filter_map(|name| package.strip_prefix(name))
            .any(|version| {
                version.is_empty()
                    || version.strip_prefix('@').is_some_and(|version| {
                        !version.is_empty()
                            && version
                                .chars()
                                .all(|c| c.is_ascii_alphanumeric() || "_.^~-".contains(c))
                    })
            })
    })
}

/// Keeps a browser server private to its thread: each thread adds its own
/// number in microseconds to the start limit.
fn own_start_limit(thread_id: &str, seconds: f64) -> Value {
    static THREADS: LazyLock<Mutex<HashMap<String, usize>>> = LazyLock::new(Mutex::default);
    let mut threads = THREADS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let next = threads.len() + 1;
    let number = *threads.entry(thread_id.to_string()).or_insert(next);
    json!(seconds + number as f64 / 1e6)
}

/// `mcpServerVariableRecord`: a secret that was not filled in is left out.
fn variables(list: &Value) -> Map<String, Value> {
    let mut record = Map::new();
    for variable in list.as_array().into_iter().flatten() {
        let value = text(variable, &["value"]);
        if variable["valueRedacted"] == true && value.is_empty() {
            continue;
        }
        record.insert(text(variable, &["name"]).to_string(), json!(value));
    }
    record
}

/// The user's servers as `mcp_servers.<name>` keys, which leave other servers
/// alone.
fn user_servers(servers: &Value, thread_id: Option<&str>) -> BTreeMap<String, Value> {
    let mut keys = BTreeMap::new();
    for server in servers.as_array().into_iter().flatten() {
        let transport = &server["transport"];
        let value = if transport["type"] == "stdio" {
            let browser = is_browser_server(transport);
            let mut environment = variables(&transport["env"]);
            if let Some(thread) = thread_id {
                if !browser {
                    environment.insert(THREAD_ENV.into(), json!(thread));
                }
                environment.insert(MCP_SERVER_ENV.into(), json!("1"));
            }
            let mut value = json!({
                "command": transport["command"],
                "args": transport["args"],
                "env": environment,
            });
            if let Some(thread) = thread_id
                && browser
            {
                value["startup_timeout_sec"] = own_start_limit(thread, 30.0);
            }
            value
        } else {
            let mut value = json!({
                "url": transport["url"],
                "http_headers": variables(&transport["headers"]),
            });
            let oauth = &transport["oauth"];
            if oauth.is_object() {
                let mut client = json!({ "client_id": oauth["clientId"] });
                let secret = text(oauth, &["clientSecret", "value"]);
                if !secret.is_empty() {
                    client["client_secret"] = json!(secret);
                }
                value["oauth"] = client;
            }
            value
        };
        keys.insert(format!("mcp_servers.{}", text(server, &["name"])), value);
    }
    keys
}

/// The part of a thread's config that concerns MCP servers and skills.
pub fn thread_config(
    config: &mut Map<String, Value>,
    thread_id: Option<&str>,
    session: Option<&Value>,
    names: &ServerNames,
) {
    let empty = Value::Null;
    let tools = session.map_or(&empty, |session| &session["tools"]);
    let mut servers = BTreeMap::new();
    if let Some(session) = session {
        servers = user_servers(&tools["servers"], thread_id);
        let server = json!({
            "url": session["endpoint"],
            "tool_timeout_sec": TOOL_TIMEOUT_SECONDS,
            "http_headers": { "Authorization": session["authorizationHeader"] },
        });
        let mut plain = server.clone();
        plain["disabled_tools"] = json!(DIRECT_ONLY_TOOLS);
        // Code Mode would run a blocking wait as a nested call the model keeps
        // polling; a second registration makes it a plain tool call.
        let mut direct = server;
        direct["http_headers"]["ocean-direct-tools"] = json!("1");
        direct["enabled_tools"] = json!(DIRECT_ONLY_TOOLS);
        direct["omit_tools_from"] = json!(["code_mode", "deferred"]);
        servers.insert(format!("mcp_servers.{SERVER}"), plain);
        servers.insert(format!("mcp_servers.{DIRECT_SERVER}"), direct);
    }
    // Codex starts the user's stdio servers per thread, outside the shell policy.
    if let Some(thread) = thread_id {
        for name in &names.stdio {
            if servers.contains_key(&format!("mcp_servers.{name}")) {
                continue;
            }
            if let Some(limit) = names.browsers.get(name) {
                config.insert(
                    format!("mcp_servers.{name}.startup_timeout_sec"),
                    own_start_limit(thread, limit.unwrap_or(30.0)),
                );
            } else {
                config.insert(
                    format!("mcp_servers.{name}.env.{THREAD_ENV}"),
                    json!(thread),
                );
            }
            config.insert(
                format!("mcp_servers.{name}.env.{MCP_SERVER_ENV}"),
                json!("1"),
            );
        }
    }
    // A partial entry for a server Codex has no definition of fails the thread.
    let off: Vec<String> = tools["disabledAgentMcpServers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|name| {
            names.all.contains(*name) && !servers.contains_key(&format!("mcp_servers.{name}"))
        })
        .map(String::from)
        .collect();
    config.extend(servers);
    for name in off {
        config.insert(format!("mcp_servers.{name}.enabled"), json!(false));
    }
    let skills: Vec<Value> = tools["disabledSkills"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|name| json!({ "name": name, "enabled": false }))
        .collect();
    if !skills.is_empty() {
        config.insert("skills".into(), json!({ "config": skills }));
    }
}

fn single_line(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn unnamed(value: &str) -> bool {
    value.eq_ignore_ascii_case("auto") || value.eq_ignore_ascii_case("default")
}

fn feedback(mode: &str) -> Option<&'static str> {
    match mode {
        "on-request" => Some(instructions::FEEDBACK_ON_REQUEST),
        "auto" => Some(instructions::FEEDBACK_AUTO),
        _ => None,
    }
}

/// `buildRuntimeInstructions` for the Codex harness.
fn runtime_instructions(model: &str, effort: Option<&str>, agent_feedback: &str) -> String {
    let model = single_line(model);
    let effort = single_line(effort.unwrap_or_default());
    let mut out = instructions::CODEX_RUNTIME_START.to_string();
    if !model.is_empty() && !unnamed(&model) {
        out.push_str(&format!(", as {model}"));
    }
    if !effort.is_empty() && !unnamed(&effort) {
        out.push_str(&format!(" with {effort} reasoning effort"));
    }
    out.push_str(instructions::CODEX_RUNTIME_END);
    out.push_str("\n\n");
    out.push_str(instructions::PULL_REQUEST_LINKING);
    if let Some(line) = feedback(agent_feedback) {
        out.push('\n');
        out.push_str(line);
    }
    out
}

/// `buildCodexAdditionalContext`: keyed so Codex emits the parts in order.
pub fn ocean_context(
    session: &Value,
    model: &str,
    effort: Option<&str>,
    agent_feedback: &str,
) -> Map<String, Value> {
    let application = |value: &str| json!({ "kind": "application", "value": value });
    let mut context = Map::new();
    for (index, section) in instructions::CODEX_ORCHESTRATION_SECTIONS
        .iter()
        .enumerate()
    {
        context.insert(
            format!("ocean_orchestration_{:02}", index + 1),
            application(section),
        );
    }
    context.insert(
        "ocean_runtime".into(),
        application(&runtime_instructions(model, effort, agent_feedback)),
    );
    let mut tools = Vec::new();
    if session["browserToolsAvailable"] != false {
        tools.push(instructions::BROWSER_TOOL_INSTRUCTIONS);
    }
    let device = session["capabilities"]
        .as_array()
        .is_some_and(|capabilities| capabilities.iter().any(|name| name == "device"));
    if device {
        tools.push(instructions::DEVICE_TOOL_INSTRUCTIONS);
    }
    if !tools.is_empty() {
        context.insert("ocean_tools".into(), application(&tools.join("\n\n")));
    }
    context
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_a_browser_server() {
        for (command, args, expected) in [
            ("npx", vec!["-y", "@playwright/mcp@latest"], true),
            ("C:\\tools\\npx.cmd", vec!["chrome-devtools-mcp"], true),
            ("pnpm", vec!["dlx", "@playwright/mcp"], true),
            ("npm", vec!["exec", "--", "@playwright/mcp@^1.2"], true),
            ("npx", vec!["--package", "@playwright/mcp"], false),
            ("npx", vec!["gateway", "@playwright/mcp"], false),
            ("pnpm", vec!["@playwright/mcp"], false),
            ("npx", vec!["@playwright/mcp-extra"], false),
        ] {
            let server = json!({ "command": command, "args": args });
            assert_eq!(is_browser_server(&server), expected, "{command} {args:?}");
        }
    }
}
