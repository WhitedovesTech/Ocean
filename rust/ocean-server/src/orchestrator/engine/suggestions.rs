//! The predicted next prompt of each thread, which only its live providers
//! know: Node's `promptSuggestionStore`, never stored.

use super::{Engine, Inner, SqlState, text};
use ocean_orchestrator::State;
use serde_json::{Value, json};
use tokio::sync::watch;

/// The most threads whose suggestion is kept, newest last.
const KEPT: usize = 256;

pub(super) type Suggestions = watch::Sender<Vec<(String, Value)>>;

impl Inner {
    /// Takes a `prompt_suggestion.updated` event; an empty text clears it.
    pub(super) fn suggested(&self, event: &Value) {
        let thread = text(event, "threadId");
        self.suggestions.send_modify(|kept| {
            kept.retain(|(id, _)| id != thread);
            if !text(event, "text").is_empty() {
                let suggestion = json!({ "runId": event["runId"], "text": event["text"] });
                kept.push((thread.to_string(), suggestion));
                kept.drain(..kept.len().saturating_sub(KEPT));
            }
        });
    }
}

impl Engine {
    /// Changes as any thread's suggestion does.
    pub fn suggestion_changes(&self) -> watch::Receiver<Vec<(String, Value)>> {
        self.inner.suggestions.subscribe()
    }

    /// `subscribePromptSuggestion`'s value for a thread: null when there is
    /// none or the thread is deleted.
    pub fn prompt_suggestion(&self, thread_id: &str) -> Value {
        let found = self
            .inner
            .suggestions
            .borrow()
            .iter()
            .find(|(id, _)| id == thread_id)
            .map(|(_, suggestion)| suggestion.clone());
        let Some(suggestion) = found else {
            return Value::Null;
        };
        let reader = self.inner.reader();
        match SqlState(&reader).thread(thread_id) {
            Ok(Some(thread)) if thread["deletedAt"].is_null() => suggestion,
            _ => Value::Null,
        }
    }
}
