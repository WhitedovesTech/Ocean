//! What signing in or out of a provider does to its running sessions.

use super::{Engine, Inner, Told, by_id, lock, text};
use crate::orchestrator::{SqlState, react};
use ocean_orchestrator::{
    Plan, State,
    recover_start::{BeforeStart, empty_compaction, end_before_start},
    state::Table,
};
use serde_json::{Value, json};
use std::{future::Future, pin::Pin, sync::Arc};
use tokio::sync::oneshot;

impl Engine {
    /// `stopSessions` of `ProviderAuthService.ts`: ends every running session of
    /// these provider instances, cancels what they were asking and fails the
    /// runs they serve. `detail` is why; as in Node the chat does not show it.
    /// The caller passes the instance signed in or out and those that share its
    /// credentials.
    pub async fn end_provider_sessions(&self, instance_ids: &[&str], detail: &str) {
        let running: Vec<String> = lock(&self.inner.pumps).keys().cloned().collect();
        let mut ending = Vec::new();
        for session_id in running {
            let affected = self.inner.sessions.get(&session_id).is_some_and(|session| {
                session.provider_session()["providerInstanceId"]
                    .as_str()
                    .is_some_and(|id| instance_ids.contains(&id))
            });
            if !affected {
                continue;
            }
            let (done, ended) = oneshot::channel();
            let told = Told::Retire(done, Some(detail.to_string()));
            if self.inner.try_tell(&session_id, told).is_ok() {
                ending.push(ended);
            }
        }
        for ended in ending {
            let _ = ended.await;
        }
    }
}

/// Signs a provider instance out, as `tryHandlePromptCommand` does, and says
/// why it could not.
pub type SignOut =
    Arc<dyn Fn(String) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> + Send + Sync>;

const ONLY_A_PERSON: &str =
    "Only a person can sign out of a provider from chat. Sign out in Settings.";

impl Engine {
    /// How `/logout` typed in a chat signs out. Without it the command fails.
    pub fn set_sign_out(&self, sign_out: SignOut) {
        let _ = self.inner.sign_out.set(sign_out);
    }
}

impl Inner {
    /// The commands the server answers itself before a session opens: `/compact`
    /// with nothing to compact, and `/logout` for a provider that takes it.
    pub(super) async fn answered_command(
        &self,
        thread_id: &str,
        run_id: &str,
        provider_thread: &Value,
    ) -> Result<bool, String> {
        let (message, run, sign_out_thread) = {
            let reader = self.reader();
            let state = SqlState(&reader);
            let rows = |table: Table| state.rows(thread_id, table).map_err(|e| e.to_string());
            let runs = rows(Table::Runs)?;
            let Some(run) = runs.iter().find(|run| text(run, "id") == run_id) else {
                return Ok(false);
            };
            let Some(message) = by_id(rows(Table::Messages)?, &run["userMessageId"]) else {
                return Ok(false);
            };
            // Preparation may pick a new provider; account commands still
            // reach the last native session.
            let native: Vec<Value> = rows(Table::ProviderThreads)?
                .into_iter()
                .filter(|thread| {
                    thread["ownerNodeId"].is_null() && !thread["nativeThreadRef"].is_null()
                })
                .collect();
            let last = runs
                .iter()
                .filter(|other| {
                    other["ordinal"].as_i64() < run["ordinal"].as_i64()
                        && native
                            .iter()
                            .any(|thread| thread["id"] == other["providerThreadId"])
                })
                .max_by_key(|other| other["ordinal"].as_i64())
                .map(|other| other["providerThreadId"].clone());
            let active = state
                .thread(thread_id)
                .map_err(|e| e.to_string())?
                .map(|thread| thread["activeProviderThreadId"].clone())
                .filter(|id| !id.is_null());
            let wanted = last
                .or(active)
                .unwrap_or_else(|| provider_thread["id"].clone());
            let sign_out_thread = native.into_iter().find(|thread| thread["id"] == wanted);
            (message, run.clone(), sign_out_thread)
        };
        let written = text(&message, "text");
        let no_files = message["attachments"]
            .as_array()
            .is_none_or(|files| files.is_empty());
        if !no_files || !written.trim_start().starts_with('/') {
            return Ok(false);
        }
        let reached = sign_out_thread
            .clone()
            .unwrap_or_else(|| provider_thread.clone());
        let compaction = {
            let reader = self.reader();
            let mut host = lock(&self.host);
            let mut env = host.env();
            empty_compaction(&SqlState(&reader), thread_id, run_id, &reached, &mut env)
                .map_err(|refusal| refusal.to_string())?
        };
        if let Some(plan) = compaction {
            self.store_ending(plan)?;
            return Ok(true);
        }
        let instance = sign_out_thread.as_ref().unwrap_or(&run)["providerInstanceId"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let signs_out = written.trim() == "/logout"
            && self
                .provider(&instance)
                .is_ok_and(|provider| provider.adapter.driver() == "antigravity");
        if !signs_out {
            return Ok(false);
        }
        let by_person = message["createdBy"] == "user" && message["scheduledTaskId"].is_null();
        let outcome = match self.sign_out.get() {
            _ if !by_person => Err(ONLY_A_PERSON.to_string()),
            Some(sign_out) => sign_out(instance.clone()).await,
            None => Err("Ocean cannot sign out from chat yet. Sign out in Settings.".to_string()),
        };
        let item = match &outcome {
            Ok(()) => json!({
                "type": "command_execution",
                "title": "Provider signed out",
                "input": written.trim(),
                "output": "Provider signed out",
                "exitCode": 0,
            }),
            Err(message) => json!({
                "type": "error",
                "title": "Provider sign-out failed",
                "failure": {
                    "class": "permission_error",
                    "message": message,
                    "code": null,
                    "retryable": null,
                },
            }),
        };
        let plan = {
            let reader = self.reader();
            let mut host = lock(&self.host);
            let mut env = host.env();
            let ended = BeforeStart {
                signal: "provider-sign-out",
                item,
                failed: outcome.is_err(),
                started: true,
                instance: Some(&instance),
                provider_thread: Some(reached),
            };
            end_before_start(&SqlState(&reader), thread_id, run_id, ended, &mut env)
                .map_err(|refusal| refusal.to_string())?
        };
        self.store_ending(plan)?;
        Ok(true)
    }

    fn store_ending(&self, plan: Plan) -> Result<(), String> {
        if plan.events.is_empty() {
            return Ok(());
        }
        let events = plan.events.clone();
        let reader = self.reader();
        let now = lock(&self.host).env().now_iso();
        self.writer
            .write(plan, now)
            .map_err(|error| error.to_string())?;
        react(&self.writer, &reader, &events, &self.host).map_err(|error| error.to_string())
    }
}
