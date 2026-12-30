//! What a chat's agent may use: Node's `agentAccessSettings` and
//! `resolveAgentTools`, from the settings and the chat's own switches.

use std::collections::BTreeSet;

use ocean_providers::live::ProviderKind;
use serde_json::{Map, Value, json};

use super::Mcp;
use crate::{settings_secrets, settings_write};

pub(super) struct Access {
    pub(super) browser: bool,
    pub(super) device: bool,
    /// Node's `McpProviderSessionTools`.
    pub(super) tools: Value,
}

/// Whether the provider can hold a turn open for background work.
pub(super) fn background_wait(kind: ProviderKind) -> bool {
    let capabilities = match kind {
        ProviderKind::Codex => ocean_providers::capabilities::codex_provider_capabilities(),
        ProviderKind::Claude => ocean_providers::capabilities::claude_provider_capabilities(),
        ProviderKind::OpenCode => ocean_providers::opencode::translator::opencode2_capabilities(),
        ProviderKind::Antigravity => {
            ocean_providers::capabilities::antigravity_provider_capabilities()
        }
    };
    capabilities["tools"]["supportsBackgroundWait"] == true
}

fn object(value: &Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

fn names(value: &Value) -> impl Iterator<Item = &str> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

/// The environment's servers, then the project's entries by name.
pub(super) fn project_servers(environment: &Value, project: &Value) -> Map<String, Value> {
    let mut servers = object(environment);
    for (name, entry) in object(&project["mcpServers"]) {
        if entry.get("transport").is_some() {
            servers.insert(
                name,
                json!({ "enabled": entry["enabled"], "transport": entry["transport"] }),
            );
        } else if let Some(inherited) = servers.get_mut(&name) {
            inherited["enabled"] = entry["enabled"].clone();
        }
    }
    servers
}

/// A thread switches servers, it never defines one.
pub(super) fn switch_servers(servers: &mut Map<String, Value>, thread_overrides: &Value) {
    for (name, on) in object(&thread_overrides["mcpServers"]) {
        if let Some(server) = servers.get_mut(&name) {
            server["enabled"] = on;
        }
    }
}

fn switch_skill(skills: &mut Vec<String>, name: &str, off: bool) {
    let same = |other: &String| other.to_lowercase() == name.to_lowercase();
    if !off {
        skills.retain(|other| !same(other));
    } else if !skills.iter().any(same) {
        skills.push(name.to_string());
    }
}

/// The skills switched off for a project.
pub(super) fn project_skills(environment: &Value, project: &Value) -> Vec<String> {
    let mut skills: Vec<String> = names(environment).map(String::from).collect();
    for (name, off) in object(&project["disabledSkills"]) {
        switch_skill(&mut skills, &name, off == true);
    }
    skills
}

/// The skills switched off for a thread of that project.
pub(super) fn switched_skills(mut skills: Vec<String>, thread_overrides: &Value) -> Vec<String> {
    for (name, on) in object(&thread_overrides["skills"]) {
        switch_skill(&mut skills, &name, on == false);
    }
    skills
}

/// The settings the chat's project reads them with.
pub(super) fn resolve(mcp: &Mcp, project_id: &str, thread_overrides: &Value) -> Access {
    let saved = mcp.settings.snapshot().settings;
    let saved = settings_secrets::materialize(&mcp.state_dir, &saved);
    let root = object(&saved);
    let setting = |key: &str| settings_write::effective(&root, key);
    let projects = object(&setting("projectSettingsOverrides"));
    let project = projects.get(project_id).map(object).unwrap_or_default();
    let flag = |key: &str| {
        project
            .get(key)
            .and_then(Value::as_bool)
            .unwrap_or_else(|| setting(key) == true)
    };

    let environment_servers = object(&setting("mcpServers"));
    let project_value = Value::Object(project.clone());
    let mut servers = project_servers(&setting("mcpServers"), &project_value);
    switch_servers(&mut servers, thread_overrides);
    let mut enabled: Vec<(String, Value)> = servers
        .into_iter()
        .filter(|(_, server)| server["enabled"] == true)
        .map(|(name, server)| {
            let resolved = json!({ "name": name, "transport": server["transport"] });
            (name.to_lowercase(), resolved)
        })
        .collect();
    enabled.sort_by(|left, right| left.0.cmp(&right.0));
    let enabled: Vec<Value> = enabled.into_iter().map(|(_, server)| server).collect();

    let skills = project_skills(&setting("disabledSkills"), &project_value);
    let skills: BTreeSet<String> = switched_skills(skills, thread_overrides)
        .into_iter()
        .collect();

    // A server Ocean itself gives the agent has its own switch.
    let oceans = |name: &str| {
        environment_servers.contains_key(name)
            || projects
                .values()
                .any(|project| project["mcpServers"][name].get("transport").is_some())
    };
    let off: BTreeSet<String> = names(&setting("disabledAgentMcpServers"))
        .filter(|name| !oceans(name))
        .map(String::from)
        .collect();

    let servers = expand_references(enabled);
    let fingerprint = if servers.is_empty() && skills.is_empty() && off.is_empty() {
        String::new()
    } else {
        json!({ "servers": servers, "disabledSkills": skills, "disabledAgentMcpServers": off })
            .to_string()
    };
    let mut tools = json!({
        "servers": servers,
        "disabledSkills": skills,
        "fingerprint": fingerprint,
    });
    if !off.is_empty() {
        tools["disabledAgentMcpServers"] = json!(off);
    }
    Access {
        browser: flag("enableAgentBrowserAccess"),
        device: setting("enableDeviceSupport") == true && flag("enableAgentDeviceAccess"),
        tools,
    }
}

/// `text` with each `${env:NAME}` or `${NAME:-default}` replaced; `None` when a
/// variable it needs is not set.
fn expand(text: &str, lookup: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let mut result = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        let (before, after) = rest.split_at(start);
        result.push_str(before);
        let body = &after[2..];
        let body = body.strip_prefix("env:").unwrap_or(body);
        let name_length = body
            .char_indices()
            .find(|(index, c)| {
                !(c.is_ascii_alphabetic() || *c == '_' || (*index > 0 && c.is_ascii_digit()))
            })
            .map_or(body.len(), |(index, _)| index);
        let (name, tail) = body.split_at(name_length);
        let parsed = if name.is_empty() {
            None
        } else if let Some(tail) = tail.strip_prefix('}') {
            Some((None, tail))
        } else {
            tail.strip_prefix(":-").and_then(|tail| {
                tail.find('}')
                    .map(|end| (Some(&tail[..end]), &tail[end + 1..]))
            })
        };
        let Some((fallback, tail)) = parsed else {
            result.push_str("${");
            rest = &after[2..];
            continue;
        };
        match (lookup(name), fallback) {
            (Some(value), Some(fallback)) if value.is_empty() => result.push_str(fallback),
            (Some(value), _) => result.push_str(&value),
            (None, Some(fallback)) => result.push_str(fallback),
            (None, None) => return None,
        }
        rest = tail;
    }
    result.push_str(rest);
    Some(result)
}

/// The servers with their variable references filled in. A server naming a
/// variable that is not set, with no default, is left out: it would start
/// without its credential.
fn expand_references(servers: Vec<Value>) -> Vec<Value> {
    let lookup = |name: &str| std::env::var(name).ok();
    servers
        .into_iter()
        .filter_map(|mut server| {
            let transport = server.get_mut("transport")?;
            let mut complete = true;
            let mut fill = |value: &mut Value| {
                if let Some(text) = value.as_str() {
                    match expand(text, &lookup) {
                        Some(expanded) => *value = Value::from(expanded),
                        None => complete = false,
                    }
                }
            };
            let stdio = transport["type"] == "stdio";
            for key in if stdio { ["command", ""] } else { ["url", ""] } {
                if let Some(value) = transport.get_mut(key) {
                    fill(value);
                }
            }
            if let Some(args) = transport.get_mut("args").and_then(Value::as_array_mut) {
                args.iter_mut().for_each(&mut fill);
            }
            let list = if stdio { "env" } else { "headers" };
            if let Some(entries) = transport.get_mut(list).and_then(Value::as_array_mut) {
                for entry in entries {
                    if let Some(value) = entry.get_mut("value") {
                        fill(value);
                    }
                }
            }
            if let Some(secret) = transport.pointer_mut("/oauth/clientSecret") {
                fill(secret);
            }
            complete.then_some(server)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fills_references_as_a_shell_would() {
        let lookup = |name: &str| (name == "SET").then(|| "v".to_string());
        assert_eq!(
            expand("a ${SET} ${env:SET}", &lookup).as_deref(),
            Some("a v v")
        );
        assert_eq!(expand("${NO:-d}-${NO:-}", &lookup).as_deref(), Some("d-"));
        assert_eq!(expand("${NO}", &lookup), None);
        assert_eq!(
            expand("$SET ${1x} ${", &lookup).as_deref(),
            Some("$SET ${1x} ${")
        );
    }
}
