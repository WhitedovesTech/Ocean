//! Naming a new worktree's branch with the text generation provider, and the
//! note a thread gets when the rename fails.

use std::time::Duration;

use ocean_orchestrator::{State, ids};
use serde_json::{Value, json};

use super::{Engine, event, lock, set, text};
use crate::orchestrator::SqlState;

const RESPONSE_TIMEOUT: Duration = Duration::from_secs(20);

impl Engine {
    /// `generateBranchName`: the raw name a model gave. `request` holds `cwd`,
    /// `message`, `attachments`, `mode`, `instructions` and `titleDirectory`.
    pub async fn branch_name(
        &self,
        project_id: &str,
        mut request: Value,
    ) -> Result<String, String> {
        let failed =
            |detail: String| format!("Text generation failed in generateBranchName: {detail}");
        let (writer, general) = {
            let settings = lock(&self.inner.text_generation);
            (
                settings["sourceControlWriterModelSelection"].clone(),
                settings["textGenerationModelSelection"].clone(),
            )
        };
        let (writer, general) = {
            let host = lock(&self.inner.host);
            let own = &host.settings.project_overrides[project_id];
            let own_or = |key: &str, value: Value| {
                if set(own, key) {
                    own[key].clone()
                } else {
                    value
                }
            };
            (
                own_or("sourceControlWriterModelSelection", writer),
                own_or("textGenerationModelSelection", general),
            )
        };
        let usable = !writer.is_null() && self.inner.provider(text(&writer, "instanceId")).is_ok();
        let selection = if usable { writer } else { general };
        let provider = self
            .inner
            .provider(text(&selection, "instanceId"))
            .map_err(failed)?;
        request["modelSelection"] = selection;
        request["titleDirectory"] = json!(self.inner.title_directory);
        tokio::time::timeout(
            RESPONSE_TIMEOUT,
            provider.adapter.generate_branch_name(&request),
        )
        .await
        .map_err(|_| failed("The model took too long to answer.".to_string()))?
        .map_err(|error| failed(error.to_string()))
    }

    /// Records on the run that the worktree branch keeps its temporary name.
    pub fn branch_not_renamed(
        &self,
        thread_id: &str,
        run_id: &str,
        branch: &str,
        detail: &str,
    ) -> Result<(), String> {
        let reader = self.inner.reader();
        let state = SqlState(&reader);
        let ordinal = state
            .next_turn_item_ordinal(thread_id)
            .map_err(|error| error.to_string())?;
        let at = crate::time::now_iso_utc();
        let item = json!({
            "id": ids::run_signal_turn_item(run_id, "branch-rename"),
            "threadId": thread_id,
            "runId": run_id,
            "nodeId": null,
            "providerThreadId": null,
            "providerTurnId": null,
            "nativeItemRef": null,
            "parentItemId": null,
            "ordinal": ordinal,
            "status": "completed",
            "title": "Branch not renamed",
            "startedAt": at,
            "completedAt": at,
            "updatedAt": at,
            "type": "system_notice",
            "message": format!(
                "Could not rename the worktree branch, so it stays {branch}. {detail}"
            ),
        });
        let mut written = event(thread_id, "turn-item.updated", &at, item);
        written.run_id = Some(run_id.to_string());
        self.inner.write_events(&reader, vec![written])
    }
}
