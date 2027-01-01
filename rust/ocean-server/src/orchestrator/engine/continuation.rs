//! Work a provider has of its own, as `ProviderContinuationService`: the thread
//! gets a message from the agent, and the run it starts is the provider's turn.

use ocean_orchestrator::{State, join_id};
use serde_json::{Value, json};

use super::{Inner, lock};
use crate::orchestrator::SqlState;

impl Inner {
    /// `detail` and `notification` say what the work was; Node's words when the
    /// provider gives none.
    pub(super) fn continue_thread(
        &self,
        thread_id: &str,
        detail: Option<String>,
        notification: Option<Value>,
    ) -> Result<(), String> {
        let thread = SqlState(&self.reader())
            .thread(thread_id)
            .map_err(|error| error.to_string())?;
        if thread
            .is_none_or(|thread| !thread["archivedAt"].is_null() || !thread["deletedAt"].is_null())
        {
            return Ok(());
        }
        let message_id = format!(
            "{}:{}",
            join_id("message", &["thread", thread_id, "ordinal", "1"]),
            lock(&self.host).env().ids.uuid_v4()
        );
        let command = json!({
            "type": "message.dispatch",
            "commandId": format!("provider-continuation:{message_id}"),
            "threadId": thread_id,
            "messageId": message_id,
            "text": detail.as_deref().unwrap_or("Background task completed."),
            "notification": notification.unwrap_or_else(|| json!({
                "source": { "kind": "background_task" },
                "outcome": "updated",
                "summary": "Background activity updated",
            })),
            "attachments": [],
            "dispatchMode": { "type": "queue_after_active" },
            "createdBy": "agent",
            "creationSource": "provider",
        });
        self.dispatch(command)
            .map(drop)
            .map_err(|error| error.to_string())
    }
}
