//! What a Codex hook said: Node's `hook/completed` handling.

use serde_json::Value;

use super::CodexExactEmitter;
use crate::terminal_text::plain;

impl CodexExactEmitter {
    pub(super) fn hook_completed(&mut self, params: &Value) -> Vec<Value> {
        let turn = params["turnId"].as_str().unwrap_or_default();
        // A turn id names one thread's turn, so a helper's hooks do not match.
        if turn != self.native_turn_id {
            return Vec::new();
        }
        let run = &params["run"];
        let said = |kind: &str| {
            run["entries"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|entry| entry["kind"] == kind)
                .filter_map(|entry| entry["text"].as_str())
                .map(|text| plain(text).trim().to_string())
                .filter(|text| !text.is_empty())
                .collect::<Vec<_>>()
                .join("\n")
        };
        let event = run["eventName"].as_str().unwrap_or_default();
        let source = run["source"]
            .as_str()
            .map_or_else(String::new, |source| format!(" ({source})"));
        let label = format!("{event} hook{source}");
        let mut out = Vec::new();
        let warning = said("warning");
        if !warning.is_empty() {
            // The run id names the handler, so a hook firing twice needs its own row.
            let id = format!(
                "hook-warning:{}:{}:{}",
                self.turn_id,
                run["id"].as_str().unwrap_or_default(),
                // Node counts the prompt among the turn's items.
                self.next_item_ordinal - self.turn.provider_turn_ordinal * 100
            );
            out.push(self.notice(&id, &label, &warning));
        }
        let reason = said("stop");
        if run["status"] == "stopped" && !reason.is_empty() {
            self.hook_stop = Some((turn.to_string(), format!("{label}: {reason}")));
        }
        out
    }
}
