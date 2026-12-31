//! Streamed replies and thinking: what `ClaudeAdapter.ts` shows while they
//! arrive, when a block or its turn ends, and when a retry replaces them.

use serde_json::{Value, json};

use super::{ClaudeExactEmitter, DRIVER, TS};
use crate::{
    coalescer::{ProviderTextDeltaUpdate, TextStream},
    ids,
};

impl ClaudeExactEmitter {
    /// Flushes asked for since the last call; the host runs each after its
    /// interval. A replay has no time pass, so it never asks.
    pub(crate) fn take_flushes(&mut self) -> Vec<TextStream> {
        std::mem::take(&mut self.flushes)
    }

    /// Shows what has arrived of every unfinished text of one kind.
    pub(crate) fn flush_text(&mut self, stream: TextStream) -> Vec<Value> {
        let updates = match stream {
            TextStream::Message => self.replies.flush_dirty(),
            TextStream::Reasoning => self.thoughts.flush_dirty(),
            TextStream::Plan => Vec::new(),
        };
        updates
            .into_iter()
            .flat_map(|update| self.text_events(stream, &update, false))
            .collect()
    }

    fn text_events(
        &mut self,
        stream: TextStream,
        update: &ProviderTextDeltaUpdate,
        cut_off: bool,
    ) -> Vec<Value> {
        if update.text.is_empty() {
            return Vec::new();
        }
        let status = match (update.completed, cut_off) {
            (false, _) => "running",
            (true, true) => "interrupted",
            (true, false) => "completed",
        };
        match stream {
            TextStream::Message if self.streamed_replies.contains(&update.item_id) => {
                self.reply_events(&update.item_id, &update.text, status)
            }
            TextStream::Reasoning => {
                vec![self.thought_event(&update.item_id, &update.text, status)]
            }
            _ => Vec::new(),
        }
    }

    /// A text block opened in the stream.
    pub(super) fn reply_started(&mut self, item_id: &str, text: &str) {
        self.streamed_replies.push(item_id.to_string());
        self.reply_delta(item_id, text);
    }

    pub(super) fn reply_delta(&mut self, item_id: &str, delta: &str) {
        if self.replies.append(&self.turn_id, item_id, delta) {
            self.flushes.push(TextStream::Message);
        }
    }

    pub(super) fn thought_delta(&mut self, item_id: &str, delta: &str) {
        if self.thoughts.append(&self.turn_id, item_id, delta) {
            self.flushes.push(TextStream::Reasoning);
        }
    }

    /// The block's text as it streamed, which is then done with.
    pub(super) fn take_reply(&mut self, item_id: &str) -> String {
        self.replies.complete(&self.turn_id, item_id, None, false).0
    }

    /// Ends a thinking block with the text given, or else what streamed.
    pub(super) fn take_thought(&mut self, item_id: &str, ends_with: Option<&str>) -> String {
        self.thoughts
            .complete(&self.turn_id, item_id, ends_with, false)
            .0
    }

    /// A retry's first text replaces what an abandoned attempt streamed and
    /// never confirmed.
    pub(super) fn withdraw_abandoned(&mut self, next_message_id: &str) -> Vec<Value> {
        let abandoned = std::mem::take(&mut self.abandoned_messages);
        let mut out = Vec::new();
        for message in abandoned {
            if message == next_message_id {
                continue;
            }
            let prefix = format!("{message}:text:");
            let confirmed = self
                .snapshot_text_blocks
                .get(&message)
                .copied()
                .unwrap_or(0);
            let unconfirmed: Vec<String> = self
                .streamed_replies
                .iter()
                .filter(|item| {
                    item.strip_prefix(&prefix)
                        .and_then(|index| index.parse::<u64>().ok())
                        .is_some_and(|index| index >= confirmed)
                })
                .cloned()
                .collect();
            for item in unconfirmed {
                self.streamed_replies.retain(|known| *known != item);
                self.take_reply(&item);
                if self.shown_replies.remove(&item) {
                    out.extend(self.reply_events(&item, "", "cancelled"));
                }
            }
        }
        out
    }

    /// Ends every text still streaming when its turn does.
    pub(super) fn end_text(&mut self, cut_off: bool) -> Vec<Value> {
        let thoughts = self.thoughts.flush_turn(&self.turn_id, None);
        let replies = self.replies.flush_turn(&self.turn_id, None);
        let mut out = Vec::new();
        for update in thoughts {
            out.extend(self.text_events(TextStream::Reasoning, &update, cut_off));
        }
        for update in replies {
            out.extend(self.text_events(TextStream::Message, &update, cut_off));
        }
        out
    }

    pub(super) fn thought_event(&mut self, native_id: &str, text: &str, status: &str) -> Value {
        let ordinal = self.resolve_ordinal(native_id);
        let running = status == "running";
        json!({
            "type": "turn_item.updated",
            "driver": DRIVER,
            "turnItem": {
                "id": format!(
                    "turn-item:provider:{DRIVER}:native-item:{}",
                    ids::encode(native_id)
                ),
                "threadId": self.app_thread_id,
                "runId": self.run_id,
                "nodeId": self.root_node_id,
                "providerThreadId": self.provider_thread_id,
                "providerTurnId": self.turn_id,
                "nativeItemRef": {
                    "driver": DRIVER,
                    "nativeId": native_id,
                    "strength": "strong"
                },
                "parentItemId": null,
                "ordinal": ordinal,
                "type": "reasoning",
                "title": "Thinking",
                "text": text,
                "streaming": running,
                "status": status,
                "startedAt": TS,
                "completedAt": if running { Value::Null } else { json!(TS) },
                "updatedAt": TS
            }
        })
    }

    /// The node, message and item of a reply.
    pub(super) fn reply_events(&mut self, native_id: &str, text: &str, status: &str) -> Vec<Value> {
        let encoded_id = ids::encode(native_id);
        let node_id = format!("node:provider:{DRIVER}:native-item:{encoded_id}");
        let msg_id = format!("message:provider:{DRIVER}:native-item:{encoded_id}");
        let item_id = format!("turn-item:provider:{DRIVER}:native-item:{encoded_id}");
        let ordinal = self.resolve_ordinal(native_id);
        let running = status == "running";
        let completed_at = if running { Value::Null } else { json!(TS) };
        self.shown_replies.insert(native_id.to_string());
        vec![
            json!({
                "type": "node.updated",
                "driver": DRIVER,
                "node": {
                    "id": node_id,
                    "threadId": self.app_thread_id,
                    "runId": self.run_id,
                    "parentNodeId": self.root_node_id,
                    "rootNodeId": self.root_node_id,
                    "kind": "assistant_message",
                    "status": status,
                    "countsForRun": false,
                    "providerThreadId": self.provider_thread_id,
                    "providerTurnId": self.turn_id,
                    "nativeItemRef": {
                        "driver": DRIVER,
                        "nativeId": native_id,
                        "strength": "strong"
                    },
                    "runtimeRequestId": null,
                    "checkpointScopeId": null,
                    "startedAt": TS,
                    "completedAt": completed_at
                }
            }),
            json!({
                "type": "message.updated",
                "driver": DRIVER,
                "message": {
                    "createdBy": "agent",
                    "creationSource": "provider",
                    "id": msg_id,
                    "threadId": self.app_thread_id,
                    "runId": self.run_id,
                    "nodeId": node_id,
                    "role": "assistant",
                    "text": text,
                    "attachments": [],
                    "streaming": running,
                    "createdAt": TS,
                    "updatedAt": TS
                }
            }),
            json!({
                "type": "turn_item.updated",
                "driver": DRIVER,
                "turnItem": {
                    "id": item_id,
                    "threadId": self.app_thread_id,
                    "runId": self.run_id,
                    "nodeId": node_id,
                    "providerThreadId": self.provider_thread_id,
                    "providerTurnId": self.turn_id,
                    "nativeItemRef": {
                        "driver": DRIVER,
                        "nativeId": native_id,
                        "strength": "strong"
                    },
                    "parentItemId": null,
                    "ordinal": ordinal,
                    "status": status,
                    "title": null,
                    "startedAt": TS,
                    "completedAt": completed_at,
                    "updatedAt": TS,
                    "type": "assistant_message",
                    "messageId": msg_id,
                    "text": text,
                    "streaming": running
                }
            }),
        ]
    }
}
