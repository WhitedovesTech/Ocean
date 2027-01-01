use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
};

use serde_json::{Value, json};

#[derive(Clone, Default)]
pub struct UnimplementedLog {
    seen: Arc<Mutex<BTreeSet<String>>>,
}

impl UnimplementedLog {
    pub fn new() -> Self {
        Self::default()
    }

    /// Logs each unimplemented method at most once and returns true if this was the first time.
    pub fn record_once(&self, method: &str) -> bool {
        let Ok(mut guard) = self.seen.lock() else {
            return false;
        };
        let inserted = guard.insert(method.to_string());
        if inserted {
            eprintln!("unimplemented rpc: {method}");
        }
        inserted
    }

    pub fn list(&self) -> Vec<String> {
        self.seen
            .lock()
            .map(|guard| guard.iter().cloned().collect())
            .unwrap_or_default()
    }
}

/// Maps each unimplemented RPC method tag to a schema-valid Effect TaggedError payload.
/// Methods whose error union only contains `EnvironmentAuthorizationError` return that
/// envelope so the client's decoder never rejects the failure or hangs waiting for a reply.
pub fn typed_error_for_method(tag: &str, payload: &Value) -> Value {
    let message = match tag.split_once('.').map(|(group, _)| group) {
        // Kept for after this release, so say so rather than name a method.
        Some("workflows") => "Workflows are not available on this server yet.".to_string(),
        Some("threadHandoff") => {
            "Moving threads between machines is not available on this server yet.".to_string()
        }
        Some("peerLinks") => {
            "Links to other machines are not available on this server yet.".to_string()
        }
        _ => format!("Ocean cannot do this yet ({tag})."),
    };
    match tag {
        "projects.readFile" => json!({
            "_tag": "ProjectReadFileError",
            "cwd": payload.get("cwd").and_then(Value::as_str).unwrap_or("."),
            "relativePath": payload.get("relativePath").and_then(Value::as_str).unwrap_or("unknown"),
            "message": message
        }),
        "assets.createUrl" => {
            let resource = payload
                .get("resource")
                .cloned()
                .unwrap_or_else(|| json!({ "_tag": "project-favicon", "cwd": "." }));
            json!({
                "_tag": "AssetWorkspaceContextNotFoundError",
                "resource": resource
            })
        }
        "peerLinks.names" => json!({
            "_tag": "PeerLinkError",
            "reason": "disabled",
            "message": message
        }),
        "subscribeVcsStatus" | "subscribeVcsBranch" => json!({
            "_tag": "GitCommandError",
            "operation": tag,
            "command": "git",
            "cwd": payload.get("cwd").and_then(Value::as_str).unwrap_or("."),
            "detail": message
        }),
        "scheduledTasks.subscribe" => json!({
            "_tag": "ScheduledTaskError",
            "message": message
        }),
        // Without an agent engine nothing serves an app's requests.
        "mcpApps.callTool"
        | "mcpApps.toolInfo"
        | "mcpApps.readResource"
        | "mcpApps.updateModelContext" => json!({
            "_tag": "McpAppRequestError",
            "threadId": payload.get("threadId").and_then(Value::as_str).unwrap_or(""),
            "reason": "provider-unsupported"
        }),
        // A card another server made: this one records no feedback.
        "agentFeedback.answerRequest" => json!({
            "_tag": "AgentFeedbackRequestError",
            "reason": "record_failed"
        }),
        "subscribeAuthAccess" => json!({
            "_tag": "AuthAccessStreamError",
            "message": message
        }),
        "preview.list" | "preview.reportProfiles" | "subscribePreviewEvents" => json!({
            "_tag": "PreviewSessionLookupError",
            "threadId": payload.get("threadId").and_then(Value::as_str).unwrap_or(""),
            "tabId": ""
        }),
        "orchestration.dispatchCommand" => json!({
            "_tag": "OrchestrationV2DispatchCommandError",
            "commandId": payload.get("commandId").and_then(Value::as_str).unwrap_or("unimplemented"),
            "commandType": payload.get("type").and_then(Value::as_str).unwrap_or("unknown"),
            "message": message
        }),
        "orchestration.getArchivedShellSnapshot" => json!({
            "_tag": "OrchestrationV2GetShellSnapshotError",
            "message": message
        }),
        "orchestration.getThreadProjection" => json!({
            "_tag": "OrchestrationV2GetThreadProjectionError",
            "threadId": payload.get("threadId").and_then(Value::as_str).unwrap_or(""),
            "message": message
        }),
        _ => json!({
            "_tag": "EnvironmentAuthorizationError",
            "requiredScope": "environment:maintain",
            "message": message
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::{UnimplementedLog, typed_error_for_method};
    use serde_json::json;

    #[test]
    fn logs_each_unimplemented_method_once() {
        let log = UnimplementedLog::new();
        assert!(log.record_once("preview.list"));
        assert!(!log.record_once("preview.list"));
        assert!(log.record_once("peerLinks.names"));
        assert_eq!(log.list(), vec!["peerLinks.names", "preview.list"]);
    }

    #[test]
    fn builds_typed_errors_matching_contract_tags() {
        let err = typed_error_for_method(
            "orchestration.dispatchCommand",
            &json!({"commandId": "cmd-1", "type": "thread.visit"}),
        );
        assert_eq!(err["_tag"], "OrchestrationV2DispatchCommandError");
        assert_eq!(err["commandId"], "cmd-1");
        assert_eq!(err["commandType"], "thread.visit");

        let fallback = typed_error_for_method("subscribeServerLifecycle", &json!({}));
        assert_eq!(fallback["_tag"], "EnvironmentAuthorizationError");
        assert_eq!(fallback["requiredScope"], "environment:maintain");
    }
}
