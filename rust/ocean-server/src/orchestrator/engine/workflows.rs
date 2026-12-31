//! `stopWorkflow` of `ThreadManagementService.ts`: asks a running Claude
//! workflow to stop.

use super::{Engine, SqlState, text};
use ocean_orchestrator::{State, state::Table};
use serde_json::{Value, json};
use std::time::Duration;

/// A provider that never answers must not hold the request.
const STOP_WAIT: Duration = Duration::from_secs(15);

impl Engine {
    /// `input` is `{threadId, subagentId}`.
    pub async fn stop_workflow(&self, input: &Value) -> Result<(), Value> {
        let thread_id = text(input, "threadId");
        let refused = |reason: &str| {
            json!({
                "_tag": "OrchestrationV2StopWorkflowError",
                "threadId": thread_id,
                "subagentId": input["subagentId"],
                "reason": reason,
            })
        };
        let (task, runs, provider_threads) = {
            let reader = self.inner.reader();
            let state = SqlState(&reader);
            let alive = state
                .thread(thread_id)
                .ok()
                .flatten()
                .is_some_and(|thread| thread["deletedAt"].is_null());
            if !alive {
                return Err(refused("unavailable"));
            }
            let rows = |table: Table| {
                state
                    .rows(thread_id, table)
                    .map_err(|_| refused("unavailable"))
            };
            let task = rows(Table::Subagents)?
                .into_iter()
                .find(|task| task["id"] == input["subagentId"]);
            (task, rows(Table::Runs)?, rows(Table::ProviderThreads)?)
        };
        let Some(task) = task.filter(|task| {
            task["threadId"] == thread_id
                && !task["workflow"].is_null()
                && text(task, "status") == "running"
        }) else {
            return Err(refused("not-running"));
        };
        if text(&task, "origin") != "provider_native" || text(&task, "driver") != "claudeAgent" {
            return Err(refused("unsupported"));
        }
        let of_run = || {
            runs.iter()
                .find(|run| run["id"] == task["runId"])
                .map(|run| run["providerThreadId"].clone())
        };
        let provider_thread_id = match &task["providerThreadId"] {
            Value::Null => of_run().unwrap_or(Value::Null),
            id => id.clone(),
        };
        let provider_thread = provider_threads.iter().find(|thread| {
            thread["id"] == provider_thread_id
                && thread["appThreadId"] == thread_id
                && thread["providerInstanceId"] == task["providerInstanceId"]
                && thread["driver"] == task["driver"]
        });
        let task_id = task["nativeTaskRef"]["nativeId"]
            .as_str()
            .filter(|id| !id.is_empty());
        let (Some(provider_thread), Some(task_id)) = (provider_thread, task_id) else {
            return Err(refused("unavailable"));
        };
        let session = provider_thread["providerSessionId"]
            .as_str()
            .and_then(|id| self.inner.sessions.get(id))
            .ok_or_else(|| refused("unavailable"))?;
        let asked = json!({ "providerThread": provider_thread, "taskId": task_id });
        match tokio::time::timeout(STOP_WAIT, session.stop_task(&asked)).await {
            Ok(Ok(())) => Ok(()),
            _ => Err(refused("stop-failed")),
        }
    }
}
