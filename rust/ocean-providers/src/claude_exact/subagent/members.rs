//! Each workflow member's own thread, as Node's
//! `projectClaudeWorkflowMembers` builds it from the progress snapshot. Node
//! also follows the member's transcript file into that thread; this does not
//! yet, so a member shows its prompt, state and the answer excerpt.

use serde_json::{Value, json};

use super::{ClaudeExactEmitter, DRIVER, TS};
use super::{Conversation, conversation, thread_under};
use crate::{codex_exact::format_ms_iso, ids};

/// A member as last projected.
#[derive(Clone)]
pub(in crate::claude_exact) struct Member {
    status: String,
    attempt: u64,
    started_at: Value,
    completed_at: Value,
    result: Value,
    label: String,
    prompt: String,
    model: String,
    next_ordinal: u64,
    answered: bool,
}

impl ClaudeExactEmitter {
    pub(super) fn workflow_members(&mut self, task_id: &str) -> Vec<Value> {
        let Some(coordinator) = self.subagents.get(task_id) else {
            return Vec::new();
        };
        let Some(workflow) = &coordinator.workflow else {
            return Vec::new();
        };
        let parent = coordinator.child_thread.clone();
        let parent_root = coordinator.child_root_node_id.clone();
        let outcome = coordinator.status.clone();
        let members = workflow["agents"].as_array().cloned().unwrap_or_default();
        let mut out = Vec::new();
        for member in &members {
            let key = format!("{}:agent:{}", coordinator_thread(&parent), member["index"]);
            let previous = self.members.get(&key);
            let state = member["state"].as_str().unwrap_or_default();
            let live = state == "queued" || state == "running";
            let status = if live && outcome != "running" {
                outcome.clone()
            } else if state == "queued" {
                "pending".to_string()
            } else if member["stopped"] == true {
                "cancelled".to_string()
            } else {
                state.to_string()
            };
            let settled = status != "pending" && status != "running";
            let label = member["label"].as_str().unwrap_or_default().to_string();
            let prompt = member["prompt"].as_str().unwrap_or(&label).to_string();
            let model = member["model"]
                .as_str()
                .or_else(|| parent["modelSelection"]["model"].as_str())
                .unwrap_or_default()
                .to_string();
            let attempt = member["attempt"]
                .as_u64()
                .or_else(|| previous.map(|previous| previous.attempt))
                .unwrap_or(1);
            let restarted = previous.is_some_and(|previous| attempt > previous.attempt);
            let kept = previous.filter(|_| !restarted);
            let instant = |value: &Value| {
                value
                    .as_i64()
                    .map(|milliseconds| json!(format_ms_iso(milliseconds)))
            };
            let started_at = if status == "pending" {
                Value::Null
            } else {
                instant(&member["startedAt"])
                    .or_else(|| {
                        kept.map(|previous| previous.started_at.clone())
                            .filter(|at| !at.is_null())
                    })
                    .unwrap_or_else(|| {
                        if status == "running" {
                            json!(TS)
                        } else {
                            Value::Null
                        }
                    })
            };
            let completed_at = if settled {
                instant(&member["completedAt"])
                    .or_else(|| {
                        kept.map(|previous| previous.completed_at.clone())
                            .filter(|at| !at.is_null())
                    })
                    .unwrap_or_else(|| json!(TS))
            } else {
                Value::Null
            };
            let result = member["result"].clone();
            let changed = restarted
                || previous.is_none_or(|previous| {
                    previous.status != status
                        || previous.started_at != started_at
                        || previous.completed_at != completed_at
                        || previous.result != result
                        || previous.label != label
                        || previous.prompt != prompt
                        || previous.model != model
                });
            if !changed {
                continue;
            }
            let node_id = ids::node_from_item(DRIVER, &key);
            let root_id = ids::node_from_item(DRIVER, &format!("{key}:thread-root"));
            let Some(thread) = member["childThreadId"].as_str() else {
                continue;
            };
            if previous.is_none_or(|previous| previous.label != label || previous.model != model) {
                let made = thread_under(
                    &parent,
                    json!({
                        "id": thread,
                        "title": label,
                        "providerInstanceId": parent["providerInstanceId"],
                        "modelSelection": {
                            "instanceId": parent["providerInstanceId"], "model": model,
                        },
                        "forkedFrom": { "type": "node", "nodeId": node_id },
                    }),
                );
                out.push(json!({
                    "type": "app_thread.created", "driver": DRIVER, "appThread": made,
                }));
            }
            if previous.is_none_or(|previous| previous.prompt != prompt) {
                out.extend(conversation(Conversation {
                    thread,
                    root_node: &root_id,
                    sender: None,
                    script: None,
                    native_id: &format!("{key}:prompt"),
                    role: "user",
                    text: &prompt,
                    ordinal: 100,
                }));
            }
            let native = json!({ "driver": DRIVER, "nativeId": key, "strength": "strong" });
            for (id, owner, parent_node, root_node, kind) in [
                (
                    &node_id,
                    &parent["id"],
                    json!(parent_root),
                    &parent_root,
                    "subagent",
                ),
                (&root_id, &json!(thread), Value::Null, &root_id, "root_turn"),
            ] {
                out.push(json!({ "type": "node.updated", "driver": DRIVER, "node": {
                    "runId": null,
                    "status": status,
                    "countsForRun": false,
                    "providerThreadId": null,
                    "providerTurnId": null,
                    "nativeItemRef": native,
                    "runtimeRequestId": null,
                    "checkpointScopeId": null,
                    "startedAt": started_at,
                    "completedAt": completed_at,
                    "id": id,
                    "threadId": owner,
                    "parentNodeId": parent_node,
                    "rootNodeId": root_node,
                    "kind": kind,
                } }));
            }
            out.push(
                json!({ "type": "subagent.updated", "driver": DRIVER, "subagent": {
                "id": node_id,
                "threadId": parent["id"],
                "runId": null,
                "parentNodeId": parent_root,
                "origin": "provider_native",
                "createdBy": "agent",
                "driver": DRIVER,
                "providerInstanceId": parent["providerInstanceId"],
                "providerThreadId": null,
                "childThreadId": thread,
                "nativeTaskRef": native,
                "prompt": prompt,
                "title": label,
                "model": model,
                "status": status,
                "result": result,
                "startedAt": started_at,
                "completedAt": completed_at,
                "updatedAt": TS,
            } }),
            );
            let mut next_ordinal = previous.map_or(100, |previous| previous.next_ordinal);
            let mut answered = kept.is_some_and(|previous| previous.answered);
            if settled
                && !answered
                && let Some(excerpt) = result.as_str()
            {
                next_ordinal += 1;
                answered = true;
                out.extend(conversation(Conversation {
                    thread,
                    root_node: &root_id,
                    sender: None,
                    script: None,
                    native_id: &format!("{key}:result:{attempt}"),
                    role: "assistant",
                    text: &format!("Partial answer from workflow progress:\n\n{excerpt}"),
                    ordinal: next_ordinal,
                }));
            }
            self.members.insert(
                key,
                Member {
                    status,
                    attempt,
                    started_at,
                    completed_at,
                    result,
                    label,
                    prompt,
                    model,
                    next_ordinal,
                    answered,
                },
            );
        }
        out
    }
}

fn coordinator_thread(thread: &Value) -> &str {
    thread["id"].as_str().unwrap_or_default()
}
