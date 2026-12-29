//! The environment tools: Node's `toolkits/environment`, over the settings
//! `server.updateSettings` writes.

use serde_json::{Map, Value, json};
use unicode_segmentation::UnicodeSegmentation;

use super::{
    Call,
    context::{caller, text, writes_environment},
    projects,
    settings_of::Settings,
};
use crate::{
    mcp::reply::{Failure, Outcome},
    secret_requests, server_config, settings_secrets, settings_write,
};

pub(super) const NAMES: [&str; 4] = [
    "ocean_environment_read",
    "ocean_environment_preferences_update",
    "ocean_mcp_servers_read",
    "ocean_mcp_server_update",
];

const INSTRUCTIONS_LIMIT: usize = 4_000;

fn operation() -> Failure {
    Failure::failed("The operation could not be completed.")
}

fn object(value: &Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

/// The longest run of whole graphemes within the limit of code points.
fn cut(text: &str, limit: usize) -> &str {
    let mut counted = 0;
    let mut end = 0;
    for (at, grapheme) in text.grapheme_indices(true) {
        counted += grapheme.chars().count();
        if counted > limit {
            break;
        }
        end = at + grapheme.len();
    }
    &text[..end]
}

fn preferences(call: &Call<'_>) -> Value {
    let settings = Settings::new(&call.state.settings.snapshot().settings);
    let mut writing = object(&settings.get("sourceControlWritingStyle"));
    let instructions = writing
        .get("customInstructions")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let kept = cut(&instructions, INSTRUCTIONS_LIMIT);
    let truncated = kept.len() < instructions.len();
    writing.insert("customInstructions".into(), json!(kept));
    writing.insert("truncated".into(), json!(truncated));
    let mut preferences = json!({
        "environmentName": settings.get("environmentName"),
        "newWorktreesStartFromOrigin": settings.get("newWorktreesStartFromOrigin"),
        "enableProviderUpdateChecks": settings.get("enableProviderUpdateChecks"),
        "backgroundActivity": { "profile": settings.get("backgroundActivity")["profile"] },
        "sourceControlWritingStyle": writing,
    });
    // Unset until someone chooses one.
    let mode = settings.get("defaultThreadEnvMode");
    if !mode.is_null() {
        preferences["defaultThreadEnvMode"] = mode;
    }
    preferences
}

/// `machine` is left out, as servers without it do.
fn read(call: &Call<'_>) -> Outcome {
    caller(call)?;
    let descriptor = server_config::build_descriptor(
        &call.mcp.environment_id,
        &call.state.label,
        call.state.database_migration,
        &call.state.settings,
    );
    Ok(json!({
        "environmentId": descriptor["environmentId"],
        "label": descriptor["label"],
        "serverVersion": descriptor["serverVersion"],
        "platform": descriptor["platform"],
        "preferences": preferences(call),
    }))
}

/// Saves a patch as `server.updateSettings` does, and lets chats see it.
async fn save(call: &Call<'_>, patch: Value) -> Result<(), Failure> {
    if !settings_write::accepts(&patch) {
        return Err(Failure::invalid("These settings cannot be saved."));
    }
    let patch = object(&patch);
    match call.state.settings.apply_patch(&patch, None) {
        Ok(Ok(())) => {}
        _ => return Err(operation()),
    }
    if let (Some(chat), Some(state_dir)) = (&call.state.chat, call.state.settings.state_dir()) {
        let settings = call.state.settings.snapshot().settings;
        chat.apply_settings(&state_dir, &settings).await;
    }
    Ok(())
}

async fn update_preferences(call: &Call<'_>, arguments: &Value) -> Outcome {
    writes_environment(call)?;
    let mut patch = object(arguments);
    patch.remove("environmentId");
    patch.retain(|_, value| !value.is_null());
    save(call, Value::Object(patch)).await?;
    Ok(preferences(call))
}

/// Servers as the tools show them: a secret only as `{ stored }`.
fn view(servers: &Value) -> Value {
    let value = |variable: &Value| {
        if variable["sensitive"] == true {
            json!({ "stored": variable["value"] != "" })
        } else {
            variable["value"].clone()
        }
    };
    let values = |variables: &Value| -> Map<String, Value> {
        variables
            .as_array()
            .into_iter()
            .flatten()
            .map(|variable| (text(variable, "name").to_string(), value(variable)))
            .collect()
    };
    let servers: Map<String, Value> = object(servers)
        .into_iter()
        .map(|(name, server)| {
            let transport = &server["transport"];
            let enabled = &server["enabled"];
            let shown = if transport.is_null() {
                json!({ "enabled": enabled })
            } else if transport["type"] == "stdio" {
                json!({
                    "enabled": enabled,
                    "command": transport["command"],
                    "args": transport["args"],
                    "env": values(&transport["env"]),
                })
            } else {
                let mut shown = json!({
                    "enabled": enabled,
                    "url": transport["url"],
                    "headers": values(&transport["headers"]),
                });
                let oauth = &transport["oauth"];
                if !oauth.is_null() {
                    let mut client = json!({ "clientId": oauth["clientId"] });
                    if !oauth["clientSecret"].is_null() {
                        client["clientSecret"] = value(&oauth["clientSecret"]);
                    }
                    shown["oauth"] = client;
                }
                shown
            };
            (name, shown)
        })
        .collect();
    json!({ "servers": servers })
}

fn require_project(call: &Call<'_>, id: &str) -> Result<(), Failure> {
    projects::project(call, id)?
        .map(|_| ())
        .ok_or_else(|| Failure::invalid("The project was not found."))
}

/// The servers with their secrets' values, to know which are held.
fn servers(call: &Call<'_>, project_id: Option<&str>) -> Value {
    let saved = call.state.settings.snapshot().settings;
    let state_dir = call.state.settings.state_dir().unwrap_or_default();
    let saved = settings_secrets::materialize(&state_dir, &saved);
    let settings = Settings::new(&saved);
    match project_id {
        None => settings.get("mcpServers"),
        Some(id) => settings.get("projectSettingsOverrides")[id]["mcpServers"].clone(),
    }
}

fn read_servers(call: &Call<'_>, arguments: &Value) -> Outcome {
    caller(call)?;
    let project_id = arguments["projectId"].as_str().map(str::trim);
    if let Some(id) = project_id {
        require_project(call, id)?;
    }
    Ok(view(&servers(call, project_id)))
}

/// The server a call describes, checked as Node checks it. `secret` takes the
/// value a `secretRef` holds, for the project of the thread that asked.
fn server_config_of(
    server: &Value,
    existing: &Value,
    secret: &dyn Fn(&str) -> Result<String, Failure>,
) -> Result<Value, Failure> {
    let given = |key: &str| !server[key].is_null();
    if given("command") == given("url") {
        return Err(Failure::invalid("Give either `command` or `url`."));
    }
    if given("command") && given("headers") {
        return Err(Failure::invalid("`headers` go with `url`."));
    }
    if given("url") && (given("args") || given("env")) {
        return Err(Failure::invalid("`args` and `env` go with `command`."));
    }
    if given("command") && given("oauth") {
        return Err(Failure::invalid("`oauth` goes with `url`."));
    }
    let stdio = given("command");
    let entries = object(&server[if stdio { "env" } else { "headers" }]);
    // Secrets are stored by transport, so one survives only on the same one.
    let transport = &existing["transport"];
    let same = !transport.is_null() && stdio == (transport["type"] == "stdio");
    let stored: Vec<&str> = same
        .then(|| &transport[if stdio { "env" } else { "headers" }])
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|variable| variable["sensitive"] == true && variable["value"] != "")
        .filter_map(|variable| variable["name"].as_str())
        .collect();
    // Checked before any secretRef is used: each one is good for a single save.
    for (name, value) in &entries {
        if value["stored"] == true && !stored.contains(&name.as_str()) {
            return Err(Failure::invalid(format!("No secret is stored for {name}.")));
        }
    }
    let client = &server["oauth"]["clientSecret"];
    let holds_client = transport["type"] == "http"
        && transport["oauth"]["clientSecret"]["sensitive"] == true
        && transport["oauth"]["clientSecret"]["value"] != "";
    if client["stored"] == true && !holds_client {
        return Err(Failure::invalid(
            "No OAuth client secret is stored for this server.",
        ));
    }
    let taken = |value: &Value| -> Result<String, Failure> {
        let held = secret(text(value, "secretRef"))?;
        Ok(format!("{}{held}", text(value, "prefix")))
    };
    let kept = || json!({ "value": "", "sensitive": true, "valueRedacted": true });
    let mut variables = Vec::new();
    for (name, value) in &entries {
        if let Some(plain) = value.as_str() {
            variables.push(json!({ "name": name, "value": plain, "sensitive": false }));
        } else if value["stored"] == true {
            let mut variable = kept();
            variable["name"] = json!(name);
            variables.push(variable);
        } else {
            variables.push(json!({ "name": name, "value": taken(value)?, "sensitive": true }));
        }
    }
    let client_secret = if client.is_null() {
        None
    } else if let Some(plain) = client.as_str() {
        Some(json!({ "value": plain, "sensitive": false }))
    } else if client["stored"] == true {
        Some(kept())
    } else {
        Some(json!({ "value": taken(client)?, "sensitive": true }))
    };
    let enabled = server["enabled"].as_bool().unwrap_or(true);
    let transport = if stdio {
        json!({
            "type": "stdio",
            "command": text(server, "command").trim(),
            "args": if given("args") { server["args"].clone() } else { json!([]) },
            "env": variables,
        })
    } else {
        let mut http = json!({
            "type": "http",
            "url": text(server, "url").trim(),
            "headers": variables,
        });
        if given("oauth") {
            let mut oauth = json!({ "clientId": text(&server["oauth"], "clientId").trim() });
            if let Some(client_secret) = client_secret {
                oauth["clientSecret"] = client_secret;
            }
            http["oauth"] = oauth;
        }
        http
    };
    Ok(json!({ "enabled": enabled, "transport": transport }))
}

/// A project's entry: its own server, or with only `enabled`, a switch on the
/// environment's.
fn project_entry(
    server: &Value,
    existing: &Value,
    inherited: &Value,
    secret: &dyn Fn(&str) -> Result<String, Failure>,
) -> Result<Value, Failure> {
    let given = |key: &str| !server[key].is_null();
    if given("command") || given("url") {
        return server_config_of(server, existing, secret);
    }
    if given("args") || given("env") || given("headers") {
        return Err(Failure::invalid(
            "Give `command` or `url`, or only `enabled` to switch the environment's.",
        ));
    }
    if inherited.is_null() {
        return Err(Failure::invalid(
            "The environment has no server by that name to switch.",
        ));
    }
    Ok(json!({ "enabled": server["enabled"].as_bool().unwrap_or(true) }))
}

async fn update_server(call: &Call<'_>, arguments: &Value) -> Outcome {
    let caller = writes_environment(call)?;
    let asking = text(&caller, "projectId").to_string();
    // A `secretRef` is good only for the project of the thread that asked.
    let secret = |secret_ref: &str| {
        secret_requests::consume(call.state, secret_ref, &asking)
            .map_err(|failed| Failure::invalid(failed.message()))
    };
    let project_id = arguments["projectId"].as_str().map(str::trim);
    let name = text(arguments, "name").trim();
    let server = &arguments["server"];
    let environment = servers(call, None);
    let Some(project_id) = project_id else {
        let config = if server.is_null() {
            Value::Null
        } else {
            server_config_of(server, &environment[name], &secret)?
        };
        save(call, json!({ "mcpServers": { name: config } })).await?;
        return Ok(view(&servers(call, None)));
    };
    require_project(call, project_id)?;
    let entry = if server.is_null() {
        None
    } else {
        let existing = &servers(call, Some(project_id))[name];
        Some(project_entry(
            server,
            existing,
            &environment[name],
            &secret,
        )?)
    };
    // The project's entry as saved, whose secrets stay where they are.
    let saved = call.state.settings.snapshot().settings;
    let mut own = object(&saved["projectSettingsOverrides"][project_id]);
    let mut held = object(own.get("mcpServers").unwrap_or(&Value::Null));
    match entry {
        Some(entry) => held.insert(name.to_string(), entry),
        None => held.remove(name),
    };
    own.insert("mcpServers".into(), Value::Object(held));
    save(
        call,
        json!({ "projectSettingsOverrides": { project_id: own } }),
    )
    .await?;
    Ok(view(&servers(call, Some(project_id))))
}

pub(super) async fn call(call: &Call<'_>, name: &str, arguments: &Value) -> Outcome {
    match name {
        "ocean_environment_read" => read(call),
        "ocean_environment_preferences_update" => update_preferences(call, arguments).await,
        "ocean_mcp_servers_read" => read_servers(call, arguments),
        _ => update_server(call, arguments).await,
    }
}
