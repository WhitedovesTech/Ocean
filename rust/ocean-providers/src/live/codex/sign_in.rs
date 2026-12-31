//! Node's `mcpSignIn` for Codex: signs an MCP server in through the app server.

use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::watch;

use super::{Inner, LiveError, STOP_CONFIRM, native_thread_of, text};
use crate::live::oauth;

/// The sign-in a server's callback page belongs to.
pub(super) struct SignIn {
    serial: u64,
    redirect_uri: String,
    state: String,
    /// `mcpServer/oauthLogin/completed` said so.
    pub(super) succeeded: watch::Sender<Option<bool>>,
}

/// How long Codex's callback page has to take the pasted address.
const CALLBACK_DEADLINE: Duration = Duration::from_secs(10);
/// How long Codex has to report the sign-in it was handed.
const FINISH_DEADLINE: Duration = Duration::from_secs(30);
/// A refused request can still win: the listener closes once a browser got there.
const REFUSED_DEADLINE: Duration = Duration::from_secs(2);

fn not_loaded(error: &LiveError) -> bool {
    matches!(error, LiveError::Refused { code: -32600, message, .. }
        if message.starts_with("thread not found:"))
}

impl Inner {
    /// Loads the thread again when Codex let go of it, and asks once more.
    async fn on_loaded_thread(
        &self,
        input: &Value,
        native: &str,
        method: &str,
        params: Value,
    ) -> Result<Value, LiveError> {
        let slot = {
            let state = self.lock();
            state.threads.get(native).copied().unwrap_or(state.current)
        };
        self.ensure_initialized(slot).await?;
        match self.request(slot, method, params.clone()).await {
            Err(error) if not_loaded(&error) => {
                let read = json!({ "threadId": native, "includeTurns": false });
                let cwd = self
                    .request_within(slot, "thread/read", read, STOP_CONFIRM)
                    .await
                    .map_or(Value::Null, |answer| answer["thread"]["cwd"].clone());
                let config = self.read_config(slot, &cwd).await;
                let app_thread = input["providerThread"]["appThreadId"].as_str();
                let resume = self.thread_params(app_thread, &Value::Null, &config);
                self.resume_native(slot, native, &config, resume).await?;
                self.request(slot, method, params).await
            }
            answer => answer,
        }
    }

    pub(super) async fn start_sign_in(&self, input: &Value) -> Result<Value, LiveError> {
        let native = native_thread_of(&input["providerThread"])?;
        let server = text(input, &["server"]);
        // A notice can outlive its problem, as when another client signed in.
        let status = json!({
            "serverName": server, "threadId": native, "detail": "toolsAndAuthOnly",
        });
        let connected = self
            .on_loaded_thread(input, &native, "mcpServerStatus/list", status)
            .await
            .is_ok_and(|answer| {
                answer["data"].as_array().is_some_and(|data| {
                    data.iter()
                        .any(|entry| entry["runtimeStatus"] == "connected")
                })
            });
        if connected {
            return Ok(json!({ "authorizationUrl": null }));
        }
        // With the thread, Codex reconnects the server there once signed in.
        let params = json!({ "name": server, "threadId": native });
        let answer = self
            .on_loaded_thread(input, &native, "mcpServer/oauth/login", params)
            .await?;
        let url = text(&answer, &["authorizationUrl"]);
        let Some(page) = oauth::parse(url) else {
            return Err(LiveError::Invalid(format!(
                "Codex returned a sign-in page for {server} that Ocean can't open."
            )));
        };
        let first = |name: &str| oauth::query_value(&page, name).into_iter().next();
        if let (Some(redirect_uri), Some(state)) = (first("redirect_uri"), first("state")) {
            let mut shared = self.lock();
            shared.sign_in_serial += 1;
            let serial = shared.sign_in_serial;
            shared.sign_ins.insert(
                server.to_string(),
                SignIn {
                    serial,
                    redirect_uri,
                    state,
                    succeeded: watch::channel(None).0,
                },
            );
        }
        Ok(json!({ "authorizationUrl": url }))
    }

    pub(super) async fn finish_sign_in(&self, input: &Value) -> Result<(), LiveError> {
        let server = text(input, &["server"]);
        let fail = |detail: String| Err(LiveError::Invalid(detail));
        let found = self.lock().sign_ins.get(server).map(|sign_in| {
            (
                sign_in.serial,
                sign_in.redirect_uri.clone(),
                sign_in.state.clone(),
                sign_in.succeeded.subscribe(),
            )
        });
        let Some((serial, redirect_uri, state, mut succeeded)) = found else {
            return fail(format!("Start the sign-in to {server} again."));
        };
        // A browser on this machine may already have opened Codex's page.
        let mut delivered = true;
        if succeeded.borrow().is_none() {
            let pasted = text(input, &["callbackUrl"]);
            let Some(callback) = oauth::callback(pasted, &redirect_uri, &state) else {
                return fail(
                    "That address isn't from this sign-in. Paste the address your browser went to after you approved."
                        .into(),
                );
            };
            if !callback.loopback() {
                return fail(format!(
                    "Codex takes this sign-in at {}. Finish it in a browser that can reach that address.",
                    callback.host()
                ));
            }
            // Codex listens where it runs, which may not be where the browser is.
            delivered = oauth::visit(&callback, CALLBACK_DEADLINE).await;
        }
        let deadline = if delivered {
            FINISH_DEADLINE
        } else {
            REFUSED_DEADLINE
        };
        let said = tokio::time::timeout(deadline, succeeded.wait_for(Option::is_some))
            .await
            .ok()
            .and_then(|said| said.ok().and_then(|said| *said));
        let Some(said) = said else {
            return fail(if delivered {
                format!("Codex didn't finish the sign-in to {server}. Start again.")
            } else {
                format!("Codex didn't take the sign-in to {server}. Start again.")
            });
        };
        // A newer start may have replaced this one while it finished.
        {
            let mut shared = self.lock();
            if shared
                .sign_ins
                .get(server)
                .is_some_and(|sign_in| sign_in.serial == serial)
            {
                shared.sign_ins.remove(server);
            }
        }
        if said {
            Ok(())
        } else {
            fail(format!("{server} didn't accept the sign-in. Start again."))
        }
    }

    /// Codex reconnects every loaded thread's servers from their config.
    pub(super) async fn reconnect_servers(&self, input: &Value) -> Result<(), LiveError> {
        let server = text(input, &["server"]);
        let slot = self.lock().current;
        let reloaded = async {
            self.ensure_initialized(slot).await?;
            self.request(slot, "config/mcpServer/reload", Value::Null)
                .await
        }
        .await;
        reloaded.map(drop).map_err(|_| {
            LiveError::Invalid(format!(
                "Signed in, but {server} didn't reconnect. Restart the agent session to use it."
            ))
        })
    }
}
