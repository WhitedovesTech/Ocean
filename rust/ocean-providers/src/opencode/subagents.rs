//! OpenCode 2 subagent call and background shell job tracking.

use std::collections::HashMap;
use std::fmt::Write as _;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::ids;

const DRIVER: &str = "opencode";

/// Deterministic child app-thread id matching Node's `idAllocator.derive.subagentThread`.
pub fn subagent_child_thread_id(instance_id: &str, child_session_id: &str) -> String {
    let key = format!(
        "thread:provider:{DRIVER}:provider-instance:{}:native-thread:{}",
        ids::encode(instance_id),
        ids::encode(child_session_id)
    );
    let digest = Sha256::digest(key.as_bytes());
    let mut out = String::from("thread:subagent:");
    for byte in digest.iter().take(8) {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Deterministic child provider-thread id matching Node's `idAllocator.derive.providerThread`.
pub fn subagent_provider_thread_id(instance_id: &str, child_session_id: &str) -> String {
    ids::join(
        "provider-thread",
        &[
            "provider",
            DRIVER,
            "provider-instance",
            instance_id,
            "native-thread",
            child_session_id,
        ],
    )
}

/// Strips an outer `<subagent ...>...</subagent>` wrapper emitted by OpenCode 2.
pub fn subagent_output(text: &str) -> &str {
    let trimmed = text.trim();
    if let Some(rest) = trimmed.strip_prefix("<subagent")
        && let Some(gt) = rest.find('>')
        && let Some(body) = rest[gt + 1..].strip_suffix("</subagent>")
    {
        let body = body.strip_prefix('\n').unwrap_or(body);
        return body.strip_suffix('\n').unwrap_or(body);
    }
    text
}

/// Builds the `app_thread.created` payload for a provider-native subagent child thread.
#[allow(clippy::too_many_arguments)]
pub fn build_subagent_app_thread(
    parent_app_thread: &Value,
    child_thread_id: &str,
    parent_node_id: &str,
    active_provider_thread_id: &str,
    instance_id: &str,
    model: &str,
    title: &str,
    now: &str,
) -> Value {
    let parent_id = parent_app_thread["id"].as_str().unwrap_or("");
    let root_id = parent_app_thread
        .get("lineage")
        .and_then(|l| l.get("rootThreadId"))
        .and_then(Value::as_str)
        .unwrap_or(parent_id);
    json!({
        "createdBy": "agent",
        "creationSource": "provider",
        "id": child_thread_id,
        "projectId": parent_app_thread["projectId"],
        "title": title,
        "providerInstanceId": instance_id,
        "modelSelection": {
            "instanceId": instance_id,
            "model": model,
        },
        "runtimeMode": parent_app_thread.get("runtimeMode").cloned().unwrap_or_else(|| json!("full-access")),
        "interactionMode": parent_app_thread.get("interactionMode").cloned().unwrap_or_else(|| json!("default")),
        "branch": parent_app_thread.get("branch").cloned().unwrap_or(Value::Null),
        "worktreePath": parent_app_thread.get("worktreePath").cloned().unwrap_or(Value::Null),
        "pullRequests": [],
        "activeProviderThreadId": active_provider_thread_id,
        "lineage": {
            "parentThreadId": parent_id,
            "relationshipToParent": "subagent",
            "rootThreadId": root_id,
        },
        "forkedFrom": {
            "type": "node",
            "nodeId": parent_node_id,
        },
        "createdAt": now,
        "updatedAt": now,
        "archivedAt": Value::Null,
        "settledOverride": Value::Null,
        "settledAt": Value::Null,
        "snoozedUntil": Value::Null,
        "snoozedAt": Value::Null,
        "lastVisitedAt": Value::Null,
        "deletedAt": Value::Null,
        "titleRegeneration": Value::Null,
        "titleRenamed": false,
        "linkedPullRequest": Value::Null,
        "issues": [],
        "pinnedAt": Value::Null,
        "pinOrderKey": Value::Null,
        "autoSettleDisabledAt": Value::Null,
        "guestShare": Value::Null,
    })
}

/// Builds the initial `provider_thread` record for a subagent child session.
#[allow(clippy::too_many_arguments)]
pub fn build_child_provider_thread(
    provider_thread_id: &str,
    provider_session_id: &str,
    instance_id: &str,
    child_thread_id: &str,
    owner_node_id: &str,
    child_session_id: &str,
    model_selection: Value,
    now: &str,
) -> Value {
    json!({
        "id": provider_thread_id,
        "driver": DRIVER,
        "providerInstanceId": instance_id,
        "providerSessionId": provider_session_id,
        "appThreadId": child_thread_id,
        "ownerNodeId": owner_node_id,
        "nativeThreadRef": {
            "driver": DRIVER,
            "nativeId": child_session_id,
            "strength": "strong",
        },
        "nativeConversationHeadRef": Value::Null,
        "status": "active",
        "firstRunOrdinal": Value::Null,
        "lastRunOrdinal": Value::Null,
        "handoffIds": [],
        "forkedFrom": Value::Null,
        "createdAt": now,
        "updatedAt": now,
        "nativeMetadata": {
            "modelSelection": model_selection,
        },
    })
}

/// Builds a `pendingBackgroundTasks` entry for a running background subagent call.
pub fn build_pending_subagent_task(
    native_task_id: &str,
    description: Option<&str>,
    child_thread_id: Option<&str>,
) -> Value {
    let mut entry = json!({
        "taskId": native_task_id,
        "kind": "subagent",
    });
    if let Some(desc) = description.map(str::trim).filter(|s| !s.is_empty()) {
        entry["description"] = json!(desc);
    }
    if let Some(cid) = child_thread_id {
        entry["childThreadId"] = json!(cid);
    }
    entry
}

#[derive(Debug, Clone)]
pub struct SubagentCallState {
    pub tool_id: String,
    pub native_id: String,
    pub child_session_id: Option<String>,
    pub prompt: String,
    pub title: Option<String>,
    pub model: Option<String>,
    pub background: bool,
    pub status: String,
    pub started_at: String,
    pub ordinal: u64,
}

#[derive(Debug, Clone)]
pub struct ShellJobState {
    pub shell_id: String,
    pub command: String,
    pub status: String,
    pub exit_code: Option<i64>,
    pub output: String,
}

#[derive(Debug, Clone, Default)]
pub struct BackgroundTracker {
    pub subagents: HashMap<String, SubagentCallState>,
    pub shells: HashMap<String, ShellJobState>,
}

impl BackgroundTracker {
    pub fn has_pending(&self) -> bool {
        self.subagents
            .values()
            .any(|s| matches!(s.status.as_str(), "pending" | "running"))
            || self
                .shells
                .values()
                .any(|s| matches!(s.status.as_str(), "running"))
    }

    pub fn on_shell_created(&mut self, data: &Value) {
        let info = data.get("info").unwrap_or(data);
        let Some(id) = info.get("id").and_then(Value::as_str) else {
            return;
        };
        let command = info
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or("Shell command")
            .to_string();
        let status = info
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("running")
            .to_string();
        self.shells.insert(
            id.to_string(),
            ShellJobState {
                shell_id: id.to_string(),
                command,
                status,
                exit_code: None,
                output: String::new(),
            },
        );
    }

    pub fn on_shell_exited(&mut self, data: &Value) -> Option<ShellJobState> {
        let id = data.get("id").and_then(Value::as_str)?;
        let entry = self.shells.get_mut(id)?;
        let exit = data.get("exit").and_then(Value::as_i64);
        entry.exit_code = exit;
        entry.status = match data.get("status").and_then(Value::as_str) {
            Some("killed") => "interrupted".into(),
            _ if exit == Some(0) => "completed".into(),
            _ => "failed".into(),
        };
        Some(entry.clone())
    }

    pub fn subagent_event(
        call: &SubagentCallState,
        provider_thread_id: &str,
        result: Option<&str>,
    ) -> Value {
        let mut payload = json!({
            "type": "subagent.updated",
            "driver": DRIVER,
            "subagent": {
                "id": ids::subagent_thread(DRIVER, call.child_session_id.as_deref().unwrap_or(&call.native_id)),
                "providerThreadId": provider_thread_id,
                "nativeThreadRef": call.child_session_id.as_deref().map(|id| json!({
                    "driver": DRIVER,
                    "nativeId": id,
                    "strength": "strong"
                })),
                "toolCallId": call.tool_id,
                "title": call.title,
                "prompt": call.prompt,
                "model": call.model,
                "background": call.background,
                "status": call.status,
                "startedAt": call.started_at,
                "ordinal": call.ordinal,
            }
        });
        if let Some(res) = result {
            payload["subagent"]["result"] = json!(res);
        }
        payload
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracks_shell_lifecycle_and_pending_state() {
        let mut tracker = BackgroundTracker::default();
        assert!(!tracker.has_pending());
        tracker.on_shell_created(&json!({
            "info": { "id": "sh_1", "command": "sleep 10", "status": "running" }
        }));
        assert!(tracker.has_pending());
        let exited =
            tracker.on_shell_exited(&json!({ "id": "sh_1", "exit": 0, "status": "exited" }));
        assert_eq!(
            exited.as_ref().map(|s| s.status.as_str()),
            Some("completed")
        );
        assert!(!tracker.has_pending());
    }

    #[test]
    fn derives_node_matching_subagent_thread_ids_and_strips_wrapper() {
        assert_eq!(
            subagent_child_thread_id("opencode", "ses_f14861bfdffea1l0D7wDj5no7d"),
            "thread:subagent:7f7ef92626ce336d"
        );
        assert_eq!(
            subagent_child_thread_id("opencode", "ses_f1485c529ffea4URrYruwEg0Ja"),
            "thread:subagent:cee8bdd3b99bf128"
        );
        assert_eq!(
            subagent_child_thread_id("opencode", "ses_f08c06e25ffeF0asx24ydmo3oy"),
            "thread:subagent:f9df22edb86b0c46"
        );
        assert_eq!(
            subagent_child_thread_id("opencode", "ses_f08c0655dffeXJa3hcJz6wum9I"),
            "thread:subagent:f6e29af477dcfd13"
        );
        assert_eq!(
            subagent_output(
                "<subagent sessionID=\"ses_1\" state=\"completed\">\nCHILD_OK\n</subagent>"
            ),
            "CHILD_OK"
        );
        assert_eq!(subagent_output("plain text"), "plain text");
    }
}
