//! The provider requests. They start programs, so they run apart from the
//! server's short reads.

use std::sync::Arc;

use ocean_contracts::generated_contracts::rpc;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::state::AppState;

pub(crate) use crate::provider_update::Reply;

pub(crate) fn handles(tag: &str) -> bool {
    matches!(
        tag,
        "server.refreshProviders"
            | "server.updateProvider"
            | "server.getProviderRuntimeModeLimits"
            | "tools.agentMcpServers"
            | "mcpGateway.servers"
            | "mcpGateway.serverIcons"
    )
}

fn fits<T: DeserializeOwned>(payload: &Value) -> bool {
    T::deserialize(payload).is_ok()
}

async fn refresh(state: &Arc<AppState>, payload: &Value) -> Reply {
    if !fits::<rpc::server_refreshProviders_Request>(payload) {
        return Reply::Invalid;
    }
    // The model catalog ships with the server, so there is nothing to fetch.
    if payload["modelCatalogOnly"] == true {
        return Reply::Done(Ok(json!({ "providers": [] })));
    }
    let Some(registry) = state.providers.clone() else {
        return Reply::Done(Ok(json!({ "providers": [] })));
    };
    let only = payload["instanceId"].as_str().map(str::to_string);
    registry.refresh(only.map(|id| vec![id])).await;
    let providers = if payload["limitsOnly"] == true {
        Vec::new()
    } else {
        registry.list()
    };
    Reply::Done(Ok(json!({ "providers": providers })))
}

/// The contract trims these two and refuses them empty.
fn filled<'a>(payload: &'a Value, name: &str) -> Option<&'a str> {
    payload[name]
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

async fn mode_limits(state: &Arc<AppState>, payload: &Value) -> Reply {
    let (Some(instance), Some(cwd)) = (filled(payload, "instanceId"), filled(payload, "cwd"))
    else {
        return Reply::Invalid;
    };
    let limits = match state.providers.clone() {
        Some(registry) => {
            let (instance, cwd) = (instance.to_string(), cwd.to_string());
            tokio::task::spawn_blocking(move || registry.mode_limits(&instance, &cwd))
                .await
                .unwrap_or_default()
        }
        None => Vec::new(),
    };
    Reply::Done(Ok(json!({ "limits": limits })))
}

/// Answers a request `handles` accepts.
pub(crate) async fn answer(state: Arc<AppState>, tag: &str, payload: Value) -> Reply {
    if tag == "tools.agentMcpServers" {
        return Reply::Done(Ok(
            crate::agent_mcp_servers::list(state.settings.clone()).await
        ));
    }
    if tag == "mcpGateway.servers" {
        let settings = state.settings.snapshot().settings;
        let project = filled(&payload, "projectId");
        return Reply::Done(Ok(crate::mcp_gateway::servers(&settings, project)));
    }
    // A server's icon is asked for with Ocean's sign-in to it, which is not ported.
    if tag == "mcpGateway.serverIcons" {
        return Reply::Done(Ok(json!({ "icons": {} })));
    }
    if tag == "server.updateProvider" {
        let engine = state.chat.as_ref().map(|chat| chat.engine.clone());
        return crate::provider_update::answer(state.providers.clone(), engine, payload).await;
    }
    if tag == "server.getProviderRuntimeModeLimits" {
        return mode_limits(&state, &payload).await;
    }
    refresh(&state, &payload).await
}
