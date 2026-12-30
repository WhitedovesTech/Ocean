//! Node's next-prompt suggestion for Codex: a `thread/sample` after a turn
//! someone typed.

use serde_json::json;

use super::{DRIVER, Inner, SessionEvent, codex_params, text};
use crate::prompt_suggestion;

impl Inner {
    pub(super) async fn suggest(&self, slot: usize, thread: String, turn: String) {
        let source = {
            let state = self.lock();
            let slot = &state.slots[slot];
            let mut source = slot.last_turn.clone();
            if let Some(steer) = &slot.last_steer {
                source = json!({
                    "appThread": source["appThread"], "threadId": source["threadId"],
                    "runId": source["runId"], "message": steer,
                });
            }
            source
        };
        if !prompt_suggestion::can_suggest(&source) || !(self.hooks.prompt_suggestions)() {
            return;
        }
        let params = json!({
            "threadId": thread,
            "expectedTurnId": turn,
            "turnTrigger": "automation",
            "prompt": prompt_suggestion::INSTRUCTION,
            "effort": "low",
        });
        // A suggestion is never worth an error.
        let Ok(response) = self
            .request_within(slot, "thread/sample", params, self.hooks.limits.request)
            .await
        else {
            return;
        };
        let selection = self.lock().slots[slot].last_turn["modelSelection"].clone();
        (self.hooks.sample_usage)(&json!({
            "instanceId": self.config.instance_id,
            "nativeThreadId": thread,
            "nativeTurnId": turn,
            "model": selection["model"],
            "serviceTier": codex_params::service_tier(&selection),
            "response": response,
        }));
        let Some(offered) = prompt_suggestion::offerable(&source, text(&response, &["text"]))
        else {
            return;
        };
        let event = json!({
            "type": "prompt_suggestion.updated",
            "driver": DRIVER,
            "threadId": source["threadId"],
            "runId": source["runId"],
            "text": offered,
        });
        let _order = self.order.lock().await;
        let _ = self.events.send(SessionEvent::Provider(event)).await;
    }
}
