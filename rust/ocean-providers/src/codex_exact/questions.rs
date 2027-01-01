//! Question cards: what Codex asks with its tool, or in a message it sends
//! while it goes on working.

use serde_json::{Value, json};

use super::{CodexExactEmitter, DRIVER, TS, ids};

fn or<'a>(value: &'a Value, fallback: &'a str) -> &'a str {
    value
        .as_str()
        .filter(|text| !text.trim().is_empty())
        .unwrap_or(fallback)
}

impl CodexExactEmitter {
    /// The card for a reply that only asks, answered with a message.
    pub(super) fn asked_in_message(&mut self, turn_id: &str, item: &Value) -> Option<Vec<Value>> {
        let questions = item["questions"]
            .as_array()
            .filter(|questions| item["delivery"] == "async" && !questions.is_empty())?;
        let id = item["id"].as_str().unwrap_or_default();
        let questions: Vec<Value> = questions
            .iter()
            .enumerate()
            .map(|(index, question)| {
                let options: Vec<Value> = question["options"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|label| json!({ "label": label, "description": "" }))
                    .collect();
                json!({
                    "id": index.to_string(),
                    "question": question["title"],
                    "options": options,
                })
            })
            .collect();
        if let Some(finals) = self.final_messages.get_mut(turn_id) {
            finals.retain(|known| known != id);
        }
        let capability = json!({ "type": "message" });
        Some(self.question_card(id, &format!("async:{id}"), &questions, capability))
    }

    /// `buildUserInputRequestArtifacts`.
    pub(super) fn question_card(
        &mut self,
        item_id: &str,
        request_native_id: &str,
        questions: &[Value],
        capability: Value,
    ) -> Vec<Value> {
        let ordinal = self.allocate_ordinal(item_id);
        let node_id = ids::node_from_item(DRIVER, item_id);
        let uuid = self.host.next_uuid();
        let request_id = ids::runtime_request(DRIVER, &self.turn_id, request_native_id, &uuid);
        let run_id = self.current_run_id();
        let root_node_id = self.current_root_node_id();
        let item_ref = json!({ "driver": DRIVER, "nativeId": item_id, "strength": "strong" });
        let questions: Vec<Value> = questions
            .iter()
            .enumerate()
            .map(|(index, question)| {
                let options: Vec<Value> = question["options"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .enumerate()
                    .map(|(at, option)| {
                        let numbered = format!("Option {}", at + 1);
                        let label = or(&option["label"], &numbered);
                        let said = option["label"].as_str().unwrap_or_default();
                        json!({
                            "label": label,
                            "description": or(&option["description"], said),
                        })
                    })
                    .collect();
                let numbered = format!("question-{}", index + 1);
                json!({
                    "id": or(&question["id"], &numbered),
                    "header": or(&question["header"], "Question"),
                    "question": or(&question["question"], "Choose an answer."),
                    "options": options,
                })
            })
            .collect();
        let mut events = vec![
            json!({
                "type": "node.updated",
                "driver": DRIVER,
                "node": {
                    "id": node_id,
                    "threadId": self.app_thread_id,
                    "runId": run_id,
                    "parentNodeId": root_node_id,
                    "rootNodeId": root_node_id,
                    "kind": "user_input_request",
                    "status": "waiting",
                    "countsForRun": false,
                    "providerThreadId": self.provider_thread_id,
                    "providerTurnId": self.turn_id,
                    "nativeItemRef": item_ref,
                    "runtimeRequestId": request_id,
                    "checkpointScopeId": null,
                    "startedAt": TS,
                    "completedAt": null,
                }
            }),
            json!({
                "type": "turn_item.updated",
                "driver": DRIVER,
                "turnItem": {
                    "id": ids::turn_item_from_item(DRIVER, item_id),
                    "threadId": self.app_thread_id,
                    "runId": run_id,
                    "nodeId": node_id,
                    "providerThreadId": self.provider_thread_id,
                    "providerTurnId": self.turn_id,
                    "nativeItemRef": item_ref,
                    "parentItemId": null,
                    "ordinal": ordinal,
                    "status": "waiting",
                    "title": null,
                    "startedAt": TS,
                    "completedAt": null,
                    "updatedAt": TS,
                    "type": "user_input_request",
                    "requestId": request_id,
                    "questions": questions,
                }
            }),
            json!({
                "type": "runtime_request.updated",
                "driver": DRIVER,
                "threadId": self.app_thread_id,
                "runtimeRequest": {
                    "id": request_id,
                    "nodeId": node_id,
                    "providerTurnId": self.turn_id,
                    "nativeRequestRef": {
                        "driver": DRIVER,
                        "nativeId": request_native_id,
                        "strength": "strong",
                    },
                    "kind": "user_input",
                    "status": "pending",
                    "responseCapability": capability,
                    "createdAt": TS,
                    "resolvedAt": null,
                }
            }),
        ];
        if events[2]["runtimeRequest"]["responseCapability"]["type"] == "message" {
            events[1]["turnItem"]["responseMode"] = json!("message");
        }
        events
    }
}
