use ocean_contracts::generated_contracts::required_scope_for_rpc_method;
use serde_json::Value;

/// Exact port of `requiredScopesForRpcCall` in `apps/server/src/auth/RpcAuthorization.ts`
/// plus `clientRpcRequiredScopes` in `packages/contracts/src/clientRpcPermissions.ts`.
pub fn required_scopes_for_rpc_call(method: &str, payload: &Value) -> Option<Vec<&'static str>> {
    required_scope_for_rpc_method(method)?;
    Some(required_scopes_for_known_rpc_call(method, payload))
}

fn required_scopes_for_known_rpc_call(method: &str, payload: &Value) -> Vec<&'static str> {
    if method == "server.retryResourceTelemetry" {
        return vec!["environment:maintain", "diagnostics:read"];
    }
    if method == "assets.createUrl" {
        let tag = payload.pointer("/resource/_tag").and_then(Value::as_str);
        let app_tag = payload
            .pointer("/resource/app/_tag")
            .and_then(Value::as_str);
        let needs_fs = matches!(
            tag,
            Some("workspace-file" | "media-file" | "draft-workspace-file")
        ) || (tag == Some("native-app-icon") && app_tag == Some("app-path"));
        return vec![if needs_fs {
            "filesystem:read"
        } else {
            "orchestration:read"
        }];
    }
    if method == "server.updateSettings" {
        return required_scopes_for_settings_update(payload);
    }
    if matches!(
        method,
        "device.simlockIdentity" | "device.easAccount" | "server.listTextGeneratorModels"
    ) && contains_secret_reference(payload)
    {
        return vec!["settings:write", "providers:manage"];
    }
    if method == "secrets.answerRequest"
        && payload.pointer("/answer/type").and_then(Value::as_str) == Some("reference")
    {
        return vec!["orchestration:operate", "providers:manage"];
    }
    if method == "secrets.storePasted" && payload.get("reference").is_some_and(|v| !v.is_null()) {
        return vec!["orchestration:operate", "providers:manage"];
    }
    if method == "projects.mutate" {
        return required_scopes_for_project_mutation(payload);
    }
    if method == "git.preparePullRequestThread"
        && payload.get("mode").and_then(Value::as_str) == Some("worktree")
        && payload.get("threadId").is_some_and(|v| !v.is_null())
    {
        return vec!["source-control:write", "orchestration:operate"];
    }
    if method == "git.runStackedAction" {
        let action = payload.get("action").and_then(Value::as_str);
        if payload.get("threadId").is_some_and(|v| !v.is_null())
            && matches!(action, Some("create_pr" | "commit_push_pr"))
        {
            return vec!["source-control:write", "orchestration:read"];
        }
    }
    if method == "peerLinks.pairLink" {
        let mut scopes = vec!["access:write"];
        let access = payload.get("access").and_then(Value::as_str).unwrap_or("");
        for scope in mcp_client_scopes(access) {
            push_unique(&mut scopes, scope);
        }
        return scopes;
    }
    if method == "guestShare.create" {
        return vec!["access:write", "orchestration:read"];
    }
    if method == "server.checkSecretSource" {
        return vec!["settings:write", "providers:manage"];
    }

    let mut scopes = match required_scope_for_rpc_method(method) {
        Some(scope) => vec![scope],
        None => Vec::new(),
    };
    if sends_provider_sign_out_prompt(method, payload) {
        push_unique(&mut scopes, "providers:manage");
    }
    scopes
}

fn push_unique(scopes: &mut Vec<&'static str>, scope: &'static str) {
    if !scopes.contains(&scope) {
        scopes.push(scope);
    }
}

fn mcp_client_scopes(access: &str) -> &'static [&'static str] {
    match access {
        "read-only" => &["orchestration:read"],
        "full-access" => &[
            "orchestration:read",
            "orchestration:operate",
            "settings:write",
            "source-control:write",
        ],
        "approval-required" | "auto-accept-edits" | "auto" => {
            &["orchestration:read", "orchestration:operate"]
        }
        _ => &[],
    }
}

pub fn contains_secret_reference(value: &Value) -> bool {
    match value {
        Value::Object(map) => {
            let is_ref = map
                .get("provider")
                .and_then(Value::as_str)
                .is_some_and(is_valid_secret_provider_slug)
                && map
                    .get("reference")
                    .and_then(Value::as_str)
                    .is_some_and(|r| !r.trim().is_empty() && !r.contains(['\r', '\n']));
            if is_ref {
                return true;
            }
            map.values().any(contains_secret_reference)
        }
        Value::Array(items) => items.iter().any(contains_secret_reference),
        _ => false,
    }
}

fn is_valid_secret_provider_slug(slug: &str) -> bool {
    let trimmed = slug.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return false;
    }
    let mut chars = trimmed.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_alphanumeric()
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn carries_project_scripts(patch: &serde_json::Map<String, Value>) -> bool {
    if patch.contains_key("defaultProjectScripts") {
        return true;
    }
    if patch
        .get("projectScriptOverrides")
        .and_then(Value::as_object)
        .is_some_and(|overrides| overrides.values().any(|value| !value.is_null()))
    {
        return true;
    }
    patch
        .get("projectSettingsOverrides")
        .and_then(Value::as_object)
        .is_some_and(|overrides| {
            overrides.values().any(|entry| {
                entry
                    .as_object()
                    .is_some_and(|obj| obj.contains_key("defaultProjectScripts"))
            })
        })
}

fn required_scopes_for_settings_patch(patch: &Value) -> Vec<&'static str> {
    let Some(map) = patch.as_object() else {
        return vec!["settings:write"];
    };
    let mut changes_providers = map.contains_key("removeProjectMcpServer");
    let mut changes_settings = false;
    let mut changes_access = false;
    for (key, value) in map {
        if value.is_null() && key == "removeProjectMcpServer" {
            continue;
        }
        match key.as_str() {
            "requireConnectDeviceApproval" | "enablePreviewTunnel" => changes_access = true,
            "providers"
            | "providerInstances"
            | "usageLimitSources"
            | "textGenerators"
            | "secretProviders"
            | "autoUpdateProviders"
            | "mcpServers" => changes_providers = true,
            _ => changes_settings = true,
        }
    }
    if contains_secret_reference(patch) {
        changes_providers = true;
    }
    if map
        .get("secretProviders")
        .and_then(Value::as_object)
        .is_some_and(|sp| sp.values().any(Value::is_null))
    {
        changes_settings = true;
    }
    if map
        .get("projectSettingsOverrides")
        .and_then(Value::as_object)
        .is_some_and(|overrides| {
            overrides.values().any(|entry| {
                entry
                    .get("mcpServers")
                    .and_then(Value::as_object)
                    .is_some_and(|servers| servers.values().any(|s| s.get("transport").is_some()))
            })
        })
    {
        changes_providers = true;
    }

    let mut out = Vec::new();
    if changes_settings || (!changes_providers && !changes_access) {
        out.push("settings:write");
    }
    if changes_providers {
        out.push("providers:manage");
    }
    if changes_access {
        out.push("access:write");
    }
    if carries_project_scripts(map) {
        out.push("orchestration:operate");
    }
    out
}

fn required_scopes_for_settings_update(payload: &Value) -> Vec<&'static str> {
    let patch = payload.get("patch").unwrap_or(&Value::Null);
    let mut scopes = required_scopes_for_settings_patch(patch);
    let has_provider_mutation = payload
        .get("providerInstanceMutation")
        .is_some_and(|v| !v.is_null());
    if has_provider_mutation {
        let patch_empty = patch.as_object().is_none_or(serde_json::Map::is_empty);
        if patch_empty {
            return vec!["providers:manage"];
        }
        push_unique(&mut scopes, "providers:manage");
    }
    scopes
}

pub(crate) fn required_scopes_for_project_mutation(payload: &Value) -> Vec<&'static str> {
    let mutation_type = payload.get("type").and_then(Value::as_str);
    if mutation_type == Some("project.delete") || payload.get("scripts").is_none() {
        return vec!["orchestration:operate"];
    }
    let mut scopes = vec!["orchestration:operate"];
    for scope in required_scopes_for_settings_patch(&serde_json::json!({
        "defaultProjectScripts": payload.get("scripts")
    })) {
        push_unique(&mut scopes, scope);
    }
    scopes
}

fn is_sign_out_prompt(text: &str, attachments_len: usize) -> bool {
    attachments_len == 0 && text.trim().eq_ignore_ascii_case("/logout")
}

fn sends_provider_sign_out_prompt(method: &str, payload: &Value) -> bool {
    if method == "orchestration.launchThread" {
        if let Some(msg) = payload.get("initialMessage") {
            let text = msg.get("text").and_then(Value::as_str).unwrap_or("");
            let att = msg
                .get("attachments")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            return is_sign_out_prompt(text, att);
        }
        return false;
    }
    if method != "orchestration.dispatchCommand" {
        return false;
    }
    match payload.get("type").and_then(Value::as_str) {
        Some("message.dispatch") => {
            let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
            let att = payload
                .get("attachments")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            is_sign_out_prompt(text, att)
        }
        Some("queued-run.edit") => {
            let Some(atts) = payload.get("attachments").and_then(Value::as_array) else {
                return false;
            };
            let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
            is_sign_out_prompt(text, atts.len())
        }
        Some("delegated_task.request") => {
            let task = payload.get("task").and_then(Value::as_str).unwrap_or("");
            is_sign_out_prompt(task, 0)
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    fn required_scopes_for_rpc_call(
        method: &str,
        payload: &serde_json::Value,
    ) -> Vec<&'static str> {
        super::required_scopes_for_rpc_call(method, payload).unwrap_or_default()
    }

    #[test]
    fn script_overrides_and_unknown_methods_cannot_bypass_scope_checks() {
        assert!(super::required_scopes_for_rpc_call("unknown.example", &json!({})).is_none());
        for patch in [
            json!({"projectScriptOverrides": {"p": []}}),
            json!({"projectSettingsOverrides": {"p": {"defaultProjectScripts": []}}}),
        ] {
            assert!(
                required_scopes_for_rpc_call("server.updateSettings", &json!({"patch": patch}))
                    .contains(&"orchestration:operate")
            );
        }
        assert!(
            !required_scopes_for_rpc_call(
                "server.updateSettings",
                &json!({"patch": {"projectScriptOverrides": {"p": null}}})
            )
            .contains(&"orchestration:operate")
        );
    }

    #[test]
    fn covers_all_16_dynamic_scope_checks() {
        assert_eq!(
            required_scopes_for_rpc_call("server.retryResourceTelemetry", &json!({})),
            vec!["environment:maintain", "diagnostics:read"]
        );
        assert_eq!(
            required_scopes_for_rpc_call(
                "assets.createUrl",
                &json!({ "resource": { "_tag": "workspace-file" } })
            ),
            vec!["filesystem:read"]
        );
        assert_eq!(
            required_scopes_for_rpc_call(
                "assets.createUrl",
                &json!({ "resource": { "_tag": "native-app-icon", "app": { "_tag": "app-path" } } })
            ),
            vec!["filesystem:read"]
        );
        assert_eq!(
            required_scopes_for_rpc_call(
                "assets.createUrl",
                &json!({ "resource": { "_tag": "project-favicon" } })
            ),
            vec!["orchestration:read"]
        );
        assert_eq!(
            required_scopes_for_rpc_call(
                "server.updateSettings",
                &json!({ "patch": { "defaultProjectScripts": [] } })
            ),
            vec!["settings:write", "orchestration:operate"]
        );
        assert_eq!(
            required_scopes_for_rpc_call(
                "server.updateSettings",
                &json!({ "patch": {}, "providerInstanceMutation": { "op": "upsert" } })
            ),
            vec!["providers:manage"]
        );
        assert_eq!(
            required_scopes_for_rpc_call(
                "server.updateSettings",
                &json!({ "patch": { "requireConnectDeviceApproval": true } })
            ),
            vec!["access:write"]
        );
        assert_eq!(
            required_scopes_for_rpc_call(
                "server.updateSettings",
                &json!({ "patch": { "apiKey": { "provider": "1password", "reference": "op://v/k" } } })
            ),
            vec!["settings:write", "providers:manage"]
        );
        assert_eq!(
            required_scopes_for_rpc_call(
                "device.easAccount",
                &json!({ "token": { "provider": "vault", "reference": "a/b" } })
            ),
            vec!["settings:write", "providers:manage"]
        );
        assert_eq!(
            required_scopes_for_rpc_call("device.simlockIdentity", &json!({ "token": "literal" })),
            vec!["settings:write"]
        );
        assert_eq!(
            required_scopes_for_rpc_call(
                "server.listTextGeneratorModels",
                &json!({ "apiKey": { "provider": "op", "reference": "x" } })
            ),
            vec!["settings:write", "providers:manage"]
        );
        assert_eq!(
            required_scopes_for_rpc_call(
                "secrets.answerRequest",
                &json!({ "answer": { "type": "reference" } })
            ),
            vec!["orchestration:operate", "providers:manage"]
        );
        assert_eq!(
            required_scopes_for_rpc_call(
                "secrets.storePasted",
                &json!({ "reference": { "provider": "op", "reference": "x" } })
            ),
            vec!["orchestration:operate", "providers:manage"]
        );
        assert_eq!(
            required_scopes_for_rpc_call(
                "projects.mutate",
                &json!({ "type": "project.update", "scripts": [] })
            ),
            vec!["orchestration:operate", "settings:write"]
        );
        assert_eq!(
            required_scopes_for_rpc_call(
                "projects.mutate",
                &json!({ "type": "project.delete", "scripts": [] })
            ),
            vec!["orchestration:operate"]
        );
        assert_eq!(
            required_scopes_for_rpc_call(
                "git.preparePullRequestThread",
                &json!({ "mode": "worktree", "threadId": "t1" })
            ),
            vec!["source-control:write", "orchestration:operate"]
        );
        assert_eq!(
            required_scopes_for_rpc_call(
                "git.runStackedAction",
                &json!({ "action": "create_pr", "threadId": "t1" })
            ),
            vec!["source-control:write", "orchestration:read"]
        );
        assert_eq!(
            required_scopes_for_rpc_call("peerLinks.pairLink", &json!({ "access": "full-access" })),
            vec![
                "access:write",
                "orchestration:read",
                "orchestration:operate",
                "settings:write",
                "source-control:write"
            ]
        );
        assert_eq!(
            required_scopes_for_rpc_call("guestShare.create", &json!({})),
            vec!["access:write", "orchestration:read"]
        );
        assert_eq!(
            required_scopes_for_rpc_call("server.checkSecretSource", &json!({})),
            vec!["settings:write", "providers:manage"]
        );
        assert_eq!(
            required_scopes_for_rpc_call(
                "orchestration.dispatchCommand",
                &json!({ "type": "message.dispatch", "text": " /LOGOUT ", "attachments": [] })
            ),
            vec!["orchestration:operate", "providers:manage"]
        );
        assert_eq!(
            required_scopes_for_rpc_call(
                "orchestration.launchThread",
                &json!({ "initialMessage": { "text": "/logout", "attachments": [] } })
            ),
            vec!["orchestration:operate", "providers:manage"]
        );
    }
}
