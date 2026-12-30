//! `mcpGateway.servers`: the MCP servers Settings configure and why agents do
//! not reach them through Ocean. Ocean's own sign-in to a server (the gateway)
//! is not ported, so no server offers one.

use ocean_git::refs::compare_names;
use serde_json::{Map, Value, json};

/// `isLoopbackHost` over a URL Ocean may send credentials to.
fn safe_destination(text: &str) -> bool {
    let Ok(url) = url::Url::parse(text) else {
        return false;
    };
    if !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    let loopback = match url.host() {
        Some(url::Host::Domain(name)) => name == "localhost" || name.ends_with(".localhost"),
        Some(url::Host::Ipv4(address)) => address.is_loopback(),
        Some(url::Host::Ipv6(address)) => address.is_loopback(),
        None => false,
    };
    url.scheme() == "https" || url.scheme() == "http" && loopback
}

fn summary(transport: &Value) -> String {
    if transport["type"] == "stdio" {
        std::iter::once(&transport["command"])
            .chain(transport["args"].as_array().into_iter().flatten())
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        transport["url"].as_str().unwrap_or_default().to_string()
    }
}

/// The environment's servers, or with a project that project's own, with OAuth
/// sign-in status from Ocean's secret store and discovery.
pub(crate) async fn servers_with_status(
    state: &crate::state::AppState,
    project_id: Option<&str>,
) -> Value {
    let settings = state.settings.snapshot().settings;
    let mut reply = servers(&settings, project_id);
    let oauth = crate::mcp_oauth::global();
    let empty = Map::new();
    let own = match project_id {
        Some(id) => settings["projectSettingsOverrides"][id]["mcpServers"]
            .as_object()
            .unwrap_or(&empty),
        None => settings["mcpServers"].as_object().unwrap_or(&empty),
    };
    if let Some(listed) = reply["servers"].as_array_mut() {
        for item in listed {
            let Some(name) = item["name"].as_str().map(str::to_string) else {
                continue;
            };
            let Some(transport) = own.get(&name).and_then(|e| e.get("transport")) else {
                continue;
            };
            let unavailable = item["unavailable"].as_str();
            let resolved = crate::mcp_oauth::ResolvedServer {
                name,
                transport: transport.clone(),
            };
            let holds = transport["type"] == "http" && oauth.holds_token(state, &resolved);
            let sign_in = if holds {
                "signed-in"
            } else if matches!(unavailable, Some("runs-locally" | "insecure-address")) {
                "no-sign-in"
            } else {
                match oauth.status_bounded(state, &resolved).await {
                    Some(crate::mcp_oauth::ServerStatus::SignedIn) => "signed-in",
                    Some(crate::mcp_oauth::ServerStatus::SignedOut) => "signed-out",
                    Some(crate::mcp_oauth::ServerStatus::Unreachable) => "unreachable",
                    Some(crate::mcp_oauth::ServerStatus::NoSignIn) | None => "no-sign-in",
                }
            };
            item["signIn"] = json!(sign_in);
        }
    }
    reply
}

/// The environment's servers, or with a project that project's own.
pub(crate) fn servers(settings: &Value, project_id: Option<&str>) -> Value {
    let enabled = settings["mcpGatewayEnabled"] == true;
    let empty = Map::new();
    let environment = settings["mcpServers"].as_object().unwrap_or(&empty);
    let project = project_id
        .and_then(|id| settings["projectSettingsOverrides"][id]["mcpServers"].as_object())
        .unwrap_or(&empty);
    let own = if project_id.is_some() {
        project
    } else {
        environment
    };
    // The project's switch wins over the environment's.
    let switched_on = |name: &str| {
        project
            .get(name)
            .or_else(|| environment.get(name))
            .is_some_and(|entry| entry["enabled"] == true)
    };
    let mut names: Vec<&String> = own
        .iter()
        .filter(|(_, entry)| !entry["transport"].is_null())
        .map(|(name, _)| name)
        .collect();
    names.sort_by(|left, right| compare_names(left, right));
    let listed: Vec<Value> = names
        .into_iter()
        .map(|name| {
            let transport = &own[name]["transport"];
            let unavailable = if transport["type"] != "http" {
                Some("runs-locally")
            } else if !switched_on(name) {
                Some("turned-off")
            } else if !safe_destination(transport["url"].as_str().unwrap_or_default()) {
                Some("insecure-address")
            } else {
                (!enabled).then_some("labs-off")
            };
            let mut server = json!({
                "name": name,
                "summary": summary(transport),
                "signIn": "no-sign-in",
            });
            if let Some(unavailable) = unavailable {
                server["unavailable"] = json!(unavailable);
            }
            server
        })
        .collect();
    let mut reply = json!({ "enabled": enabled, "servers": listed });
    if let Some(project_id) = project_id {
        reply["projectId"] = json!(project_id);
    }
    reply
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sends_credentials_only_over_tls_or_to_this_computer() {
        assert!(safe_destination("https://example.com/mcp"));
        assert!(safe_destination("http://127.0.0.1:3000/mcp"));
        assert!(!safe_destination("http://example.com/mcp"));
        assert!(!safe_destination("https://user@example.com/mcp"));
    }
}
