//! The provider requests. They start programs, so they run apart from the
//! server's short reads.

use std::{collections::HashSet, sync::Arc};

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
            | "provider.consumeResetCredit"
            | "provider.uploadFeedback"
            | "agentSessions.scan"
            | "agentSessions.import"
            | "tools.agentMcpServers"
            | "mcpGateway.servers"
            | "mcpGateway.serverIcons"
            | "mcpGateway.signIn.start"
            | "mcpGateway.signIn.complete"
            | "mcpGateway.signOut"
            | "provider.mcpSignIn.start"
            | "provider.mcpSignIn.complete"
    )
}

fn fits<T: DeserializeOwned>(payload: &Value) -> bool {
    T::deserialize(payload).is_ok()
}

/// Appends `/usage-limits` to providers whose driver reports usage limits.
pub(crate) fn with_usage_limits_commands(providers: Vec<Value>) -> Vec<Value> {
    let supported: HashSet<String> = providers
        .iter()
        .filter(|provider| {
            provider["enabled"] == true
                && provider["installed"] == true
                && provider["availability"] != "unavailable"
                && provider.get("usageLimits").is_some_and(|v| !v.is_null())
        })
        .filter_map(|provider| provider["driver"].as_str().map(str::to_string))
        .collect();
    if supported.is_empty() {
        return providers;
    }
    let command = json!({
        "name": "usage-limits",
        "description": "Show this provider's usage limits",
    });
    let append = |items: &mut Value| {
        if let Some(list) = items.as_array_mut() {
            list.retain(|item| item["name"] != "usage-limits");
            list.push(command.clone());
        }
    };
    providers
        .into_iter()
        .map(|mut provider| {
            let driver = provider["driver"].as_str().unwrap_or_default();
            if supported.contains(driver) {
                append(&mut provider["slashCommands"]);
                if let Some(snapshots) = provider["workspaceSnapshots"].as_array_mut() {
                    for snapshot in snapshots {
                        append(&mut snapshot["slashCommands"]);
                    }
                }
            }
            provider
        })
        .collect()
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
    if payload["limitsOnly"] == true {
        registry.refresh(only.map(|id| vec![id])).await;
        return Reply::Done(Ok(json!({ "providers": [] })));
    }
    let folder = filled(payload, "instanceId").zip(filled(payload, "cwd"));
    if let Some((instance, cwd)) = folder {
        let scan_cwd = {
            let (state, cwd) = (Arc::clone(state), cwd.to_string());
            let found = tokio::task::spawn_blocking(move || {
                crate::project_files::workspace_scan_directory(&state, &cwd)
            });
            found.await.ok()
        };
        let scan_cwd = scan_cwd.unwrap_or_else(|| cwd.to_string());
        let (registry, instance, cwd) =
            (Arc::clone(&registry), instance.to_string(), cwd.to_string());
        let fresh = payload["fresh"] == true;
        // A caller that hangs up does not cancel a scan others may be waiting on.
        let scanned = tokio::spawn(async move {
            registry
                .scan_folder(&instance, &cwd, &scan_cwd, fresh)
                .await;
        });
        let _ = scanned.await;
    } else {
        registry.refresh(only.map(|id| vec![id])).await;
    }
    let providers = registry.list();
    if payload["workspaceSnapshotsOnDemand"] != true {
        return Reply::Done(Ok(json!({ "providers": providers })));
    }
    let providers = if payload["usageLimitsCommand"] == true {
        with_usage_limits_commands(providers)
    } else {
        providers
    };
    let providers = match folder {
        None => crate::provider_folders::stripped(providers, &HashSet::new(), false),
        Some((instance, cwd)) => {
            let catalogs =
                payload["providerCatalogsOnDemand"] == true && registry.scans_folders(instance);
            crate::provider_folders::reply(
                providers,
                instance,
                cwd,
                catalogs,
                catalogs && payload["machineCatalog"] == true,
            )
        }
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

async fn upload_feedback(state: &Arc<AppState>, payload: &Value) -> Reply {
    let Some(thread_id) = filled(payload, "threadId") else {
        return Reply::Invalid;
    };
    if payload
        .get("reason")
        .is_some_and(|v| !v.is_null() && v.as_str().is_none_or(|s| s.trim().is_empty()))
    {
        return Reply::Invalid;
    }
    let reason = filled(payload, "reason");
    let fail = |cause: String| {
        Reply::Done(Err(json!({
            "_tag": "ProviderUploadFeedbackError",
            "threadId": thread_id,
            "cause": cause,
        })))
    };
    let (Some(db_path), Some(chat)) = (state.db_path.as_deref(), state.chat.as_ref()) else {
        return fail("No provider session has run in this thread yet.".into());
    };
    let snapshot = {
        let db_path = db_path.to_path_buf();
        let thread_id = thread_id.to_string();
        tokio::task::spawn_blocking(move || {
            crate::storage::Store::open(&db_path)
                .and_then(|store| store.read_thread_snapshot(&thread_id))
        })
        .await
    };
    let projection = match snapshot {
        Ok(Ok(Some((_, projection)))) => projection,
        Ok(Ok(None)) => {
            return Reply::Done(Err(json!({
                "_tag": "ProviderUploadFeedbackError",
                "threadId": thread_id,
                "cause": {
                    "name": "OrchestratorProjectionError",
                    "message": format!("Failed to load orchestration projection for thread {thread_id}."),
                    "cause": {
                        "name": "ProjectionStoreThreadNotFoundError",
                        "message": format!("No orchestration projection exists for thread {thread_id}."),
                    },
                },
            })));
        }
        _ => return fail("No provider session has run in this thread yet.".into()),
    };
    let provider_threads = projection["providerThreads"].as_array();
    let active_id = projection["thread"]["activeProviderThreadId"].as_str();
    let provider_thread = provider_threads.and_then(|list| {
        active_id
            .and_then(|id| list.iter().find(|entry| entry["id"].as_str() == Some(id)))
            .or_else(|| list.last())
    });
    let Some(provider_thread) = provider_thread else {
        return fail("No provider session has run in this thread yet.".into());
    };
    let Some(provider_session_id) = provider_thread["providerSessionId"]
        .as_str()
        .filter(|id| !id.is_empty())
    else {
        return fail("No provider session has run in this thread yet.".into());
    };
    let Some(session) = chat.engine.session(provider_session_id) else {
        return fail("The provider session is no longer running. Send a message first.".into());
    };
    let driver = session.provider_session()["driver"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    if driver != "codex" {
        return fail(format!(
            "Provider '{driver}' does not support feedback uploads."
        ));
    }
    let mut input = json!({ "providerThread": provider_thread });
    if let Some(reason) = reason {
        input["reason"] = json!(reason);
    }
    match session.upload_feedback(&input).await {
        Ok(result) => Reply::Done(Ok(result)),
        Err(_) => fail("Failed to upload Codex thread feedback.".into()),
    }
}

/// Answers a request `handles` accepts.
pub(crate) async fn answer(state: Arc<AppState>, tag: &str, payload: Value) -> Reply {
    if tag == "agentSessions.scan" {
        let result = tokio::task::spawn_blocking(move || crate::agent_sessions::scan(&state))
            .await
            .unwrap_or_else(|_| {
                Err(json!({
                    "_tag": "AgentSessionScanError",
                    "operation": "read-projects",
                    "cause": "scan task failed",
                }))
            });
        return Reply::Done(result);
    }
    if tag == "agentSessions.import" {
        let Some(project_id) = filled(&payload, "projectId").map(str::to_string) else {
            return Reply::Invalid;
        };
        let expected_root = match payload.get("expectedWorkspaceRoot") {
            None => None,
            Some(Value::String(s)) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    return Reply::Invalid;
                }
                Some(trimmed.to_string())
            }
            Some(_) => return Reply::Invalid,
        };
        let result = tokio::task::spawn_blocking(move || {
            crate::agent_sessions::import_recent(&state, &project_id, expected_root.as_deref())
        })
        .await
        .unwrap_or_else(|_| {
            Err(json!({
                "_tag": "AgentSessionScanError",
                "operation": "read-projects",
                "cause": "import task failed",
            }))
        });
        return Reply::Done(result);
    }
    if tag == "tools.agentMcpServers" {
        return Reply::Done(Ok(
            crate::agent_mcp_servers::list(state.settings.clone()).await
        ));
    }
    if tag == "mcpGateway.servers" {
        let project = filled(&payload, "projectId");
        return Reply::Done(Ok(
            crate::mcp_gateway::servers_with_status(&state, project).await
        ));
    }
    if tag == "mcpGateway.signIn.start" {
        let Some(server) = filled(&payload, "server") else {
            return Reply::Invalid;
        };
        let project = filled(&payload, "projectId");
        return Reply::Done(crate::mcp_oauth::gateway_sign_in_start(&state, server, project).await);
    }
    if tag == "mcpGateway.signIn.complete" {
        let (Some(server), Some(callback_url)) =
            (filled(&payload, "server"), filled(&payload, "callbackUrl"))
        else {
            return Reply::Invalid;
        };
        if callback_url.chars().count() > 16_384 {
            return Reply::Invalid;
        }
        let project = filled(&payload, "projectId");
        return Reply::Done(
            crate::mcp_oauth::gateway_sign_in_complete(&state, server, project, callback_url).await,
        );
    }
    if tag == "mcpGateway.signOut" {
        let Some(server) = filled(&payload, "server") else {
            return Reply::Invalid;
        };
        let project = filled(&payload, "projectId");
        let removing_from = match payload.get("removingFrom") {
            None => None,
            Some(Value::Null) => Some(None),
            Some(Value::String(text)) => {
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    return Reply::Invalid;
                }
                Some(Some(trimmed))
            }
            Some(_) => return Reply::Invalid,
        };
        return Reply::Done(
            crate::mcp_oauth::gateway_sign_out(&state, server, project, removing_from).await,
        );
    }
    if tag == "provider.mcpSignIn.start" {
        let (Some(thread_id), Some(provider_thread_id), Some(server)) = (
            filled(&payload, "threadId"),
            filled(&payload, "providerThreadId"),
            filled(&payload, "server"),
        ) else {
            return Reply::Invalid;
        };
        return Reply::Done(
            crate::mcp_oauth::provider_sign_in_start(&state, thread_id, provider_thread_id, server)
                .await,
        );
    }
    if tag == "provider.mcpSignIn.complete" {
        let (Some(thread_id), Some(provider_thread_id), Some(server), Some(callback_url)) = (
            filled(&payload, "threadId"),
            filled(&payload, "providerThreadId"),
            filled(&payload, "server"),
            filled(&payload, "callbackUrl"),
        ) else {
            return Reply::Invalid;
        };
        if callback_url.chars().count() > 16_384 {
            return Reply::Invalid;
        }
        return Reply::Done(
            crate::mcp_oauth::provider_sign_in_complete(
                &state,
                thread_id,
                provider_thread_id,
                server,
                callback_url,
            )
            .await,
        );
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
    if tag == "provider.consumeResetCredit" {
        let Some(instance_id) = filled(&payload, "instanceId") else {
            return Reply::Invalid;
        };
        if payload
            .get("creditId")
            .is_some_and(|v| !v.is_null() && v.as_str().is_none_or(|s| s.trim().is_empty()))
        {
            return Reply::Invalid;
        }
        return Reply::Done(
            crate::reset_credits::consume(state.providers.as_ref(), instance_id).await,
        );
    }
    if tag == "provider.uploadFeedback" {
        return upload_feedback(&state, &payload).await;
    }
    refresh(&state, &payload).await
}
