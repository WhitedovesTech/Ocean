//! Sign-in for a Codex instance that uses the person's own Codex CLI login, as
//! Node's `CodexCliAuth.ts`. Each flow starts its own short-lived `codex
//! app-server` and drives `account/login/*`, so the CLI keeps owning auth.json.

use std::{
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use serde_json::{Value, json};
use tokio::{sync::oneshot, time::Instant};

use super::{Backend, BoxFuture, Changed, FlowContext, Respond, SetupError};
use crate::live::{
    ProviderConfig, codex, env,
    process::{Program, ProgramSpec},
    status::{Failed, Server, codex_home},
};

const MAX_LINE: usize = 8 * 1024 * 1024;
const CALL: Duration = Duration::from_secs(30);
const LOGOUT: Duration = Duration::from_secs(30);
/// Node's `CODEX_APP_SERVER_PROBE_FORCE_KILL_AFTER`.
const STOP: Duration = Duration::from_secs(2);

const DEVICE_CODE_DISABLED_DETAIL: &str = "ChatGPT refused device code sign-in. Turn on device code sign-in for Codex in ChatGPT security settings, or use an API key.";

pub(super) struct CodexAuth {
    pub config: ProviderConfig,
    pub changed: Changed,
}

/// Codex's text when the sign-in server refuses a device code.
fn device_code_disabled(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    message.contains("device code login is not enabled")
        || ["403", "404"].iter().any(|status| {
            message.contains(&format!("device code request failed with status {status}"))
        })
}

fn login_failure(message: Option<&str>) -> SetupError {
    if message.is_some_and(device_code_disabled) {
        SetupError::new("start", DEVICE_CODE_DISABLED_DETAIL)
    } else {
        SetupError::new(
            "start",
            "Codex could not finish ChatGPT sign-in. Start again.",
        )
    }
}

fn link(value: &Value) -> Option<&str> {
    value.as_str().filter(|url| {
        let lower = url.to_ascii_lowercase();
        lower.starts_with("http://") || lower.starts_with("https://")
    })
}

impl CodexAuth {
    /// A new `codex app-server`, initialized.
    async fn open(&self, operation: &'static str) -> Result<Server, SetupError> {
        let mut launch = self.config.clone();
        let home = codex_home(&self.config);
        launch.binary_path = match self.config.binary_path.trim() {
            "" => "codex".to_string(),
            path => env::expand_home(path, &env::home_directory(&self.config.host_environment)),
        };
        launch.home_path = home.effective.unwrap_or_default();
        let environment = codex::environment(&launch);
        let spec = |args: Vec<String>| ProgramSpec {
            max_line: MAX_LINE,
            write_timeout: CALL,
            program: launch.binary_path.clone(),
            args,
            environment: environment.clone(),
            cwd: Some(self.config.server_cwd.clone()),
        };
        let args = codex::arguments(&launch, spec(Vec::new()), CALL).await;
        let (program, lines) = Program::start(spec(args), None).map_err(|_| {
            SetupError::new(
                operation,
                "Codex is not installed. Install Codex, then sign in.",
            )
        })?;
        let mut server = Server::new(program, lines);
        let refused = || SetupError::new(operation, "Could not start Codex. Try again.");
        let initialize = server
            .send(
                "initialize",
                Some(json!({
                    "capabilities": { "experimentalApi": true },
                    "clientInfo": {
                        "name": "Ocean",
                        "title": "Ocean",
                        "version": self.config.client_version,
                    },
                })),
            )
            .await;
        server
            .reply(initialize, Instant::now() + CALL)
            .await
            .and_then(Result::ok)
            .ok_or_else(refused)?;
        server.notify("initialized").await;
        Ok(server)
    }

    /// One request, bounded by the flow's own deadline.
    async fn call(
        server: &mut Server,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, Failed> {
        let id = server.send(method, params).await;
        // The flow's deadline, or the caller's, ends a call that never answers.
        let far = Instant::now() + Duration::from_secs(3600);
        server.reply(id, far).await.unwrap_or_else(|| {
            Err(Failed {
                code: None,
                message: String::new(),
            })
        })
    }

    async fn confirm(&self, server: &mut Server, context: &FlowContext) -> Result<(), SetupError> {
        context.verifying();
        let read = Self::call(
            server,
            "account/read",
            Some(json!({ "refreshToken": false })),
        )
        .await
        .map_err(|_| {
            SetupError::new("verify", "Codex could not confirm the sign-in. Try again.")
        })?;
        if read["account"].is_null() {
            return Err(SetupError::new(
                "verify",
                "Codex did not report a signed-in account. Start again.",
            ));
        }
        (self.changed)().await;
        Ok(())
    }

    async fn api_key(
        &self,
        server: &mut Server,
        context: &mut FlowContext,
    ) -> Result<(), SetupError> {
        let (submit, submitted) = oneshot::channel::<String>();
        let submit = Mutex::new(Some(submit));
        let respond: Respond = Arc::new(move |response: &Value| {
            let key = response["values"]["apiKey"]
                .as_str()
                .map(str::trim)
                .filter(|key| !key.is_empty())
                .ok_or_else(|| SetupError::new("respond", "Enter an OpenAI API key."))?;
            if let Some(submit) = submit.lock().unwrap_or_else(PoisonError::into_inner).take() {
                let _ = submit.send(key.to_string());
            }
            Ok(())
        });
        context.interact(
            json!({
                "type": "credentials",
                "id": "apiKey",
                "fields": [{ "name": "apiKey", "label": "OpenAI API key", "secret": true }],
            }),
            Some(respond),
            None,
        );
        let stopped_early = || {
            SetupError::new(
                "start",
                "Codex stopped before sign-in finished. Start again.",
            )
        };
        let key = tokio::select! {
            key = submitted => key.map_err(|_| stopped_early())?,
            _ = server.ended() => return Err(stopped_early()),
            () = context.stopped() => return Err(stopped_early()),
        };
        // The key is in the request, so nothing Codex says about it is passed on.
        Self::call(
            server,
            "account/login/start",
            Some(json!({ "type": "apiKey", "apiKey": key })),
        )
        .await
        .map_err(|_| SetupError::new("start", "Codex did not accept the API key."))?;
        self.confirm(server, context).await
    }

    async fn chatgpt(
        &self,
        server: &mut Server,
        context: &mut FlowContext,
    ) -> Result<(), SetupError> {
        // Only a client on this machine can reach the CLI's localhost callback.
        let kind = if context.callback_mode.as_deref() == Some("server") {
            "chatgpt"
        } else {
            "chatgptDeviceCode"
        };
        let started = Self::call(server, "account/login/start", Some(json!({ "type": kind })))
            .await
            .map_err(|failed| login_failure(Some(&failed.message)))?;
        let browser = match started["type"].as_str() {
            Some("chatgpt") => true,
            Some("chatgptDeviceCode") => false,
            _ => {
                return Err(SetupError::new(
                    "start",
                    "Codex returned an unexpected sign-in response.",
                ));
            }
        };
        let login = started["loginId"].clone();
        let outcome = self.await_login(server, context, &started, browser).await;
        let completed = match outcome {
            Ok(completed) => completed,
            Err(error) => {
                // Codex keeps waiting for a sign-in nobody will finish.
                let id = server
                    .send("account/login/cancel", Some(json!({ "loginId": login })))
                    .await;
                let _ = server
                    .reply(id, Instant::now() + Duration::from_secs(5))
                    .await;
                return Err(error);
            }
        };
        if completed["success"] != true {
            return Err(login_failure(completed["error"].as_str()));
        }
        self.confirm(server, context).await
    }

    /// Shows the link and waits for Codex to say how the sign-in went.
    async fn await_login(
        &self,
        server: &mut Server,
        context: &mut FlowContext,
        started: &Value,
        browser: bool,
    ) -> Result<Value, SetupError> {
        let url = link(
            &started[if browser {
                "authUrl"
            } else {
                "verificationUrl"
            }],
        )
        .ok_or_else(|| SetupError::new("start", "Codex returned an invalid sign-in link."))?;
        if browser {
            context.interact(
                json!({
                    "type": "browser",
                    "id": "browser",
                    "url": url,
                    "requiresConsent": false,
                    "acceptsCallback": false,
                }),
                None,
                None,
            );
        } else {
            let code = started["userCode"]
                .as_str()
                .map(str::trim)
                .filter(|code| !code.is_empty() && code.len() <= 256)
                .ok_or_else(|| {
                    SetupError::new("start", "Codex returned an invalid device code.")
                })?;
            context.interact(
                json!({ "type": "deviceCode", "id": "deviceCode", "url": url, "userCode": code }),
                None,
                None,
            );
        }
        let stopped_early = || {
            SetupError::new(
                "start",
                "Codex stopped before sign-in finished. Start again.",
            )
        };
        loop {
            tokio::select! {
                completed = server.sign_in_completed() => {
                    let completed = completed.map_err(|_| stopped_early())?;
                    if completed["loginId"] == started["loginId"] {
                        return Ok(completed);
                    }
                }
                () = context.stopped() => return Err(stopped_early()),
            }
        }
    }
}

impl Backend for CodexAuth {
    fn methods(&self) -> Value {
        json!([
            { "id": "chatgpt", "name": "ChatGPT account", "description": null, "type": "agent" },
            { "id": "apiKey", "name": "API key", "description": null, "type": "credentials" },
        ])
    }

    fn authenticate(
        self: Arc<Self>,
        method: String,
        mut context: FlowContext,
    ) -> BoxFuture<Result<(), SetupError>> {
        Box::pin(async move {
            let mut server = self.open("start").await?;
            let result = if method == "apiKey" {
                self.api_key(&mut server, &mut context).await
            } else {
                self.chatgpt(&mut server, &mut context).await
            };
            server.stop(STOP).await;
            result
        })
    }

    fn logout(self: Arc<Self>) -> BoxFuture<Result<String, SetupError>> {
        Box::pin(async move {
            let sign_out = async {
                let mut server = self.open("logout").await?;
                let result = Self::call(&mut server, "account/logout", None).await;
                server.stop(STOP).await;
                result
                    .map_err(|_| SetupError::new("logout", "Codex could not sign out. Try again."))
            };
            tokio::time::timeout(LOGOUT, sign_out).await.map_err(|_| {
                SetupError::new("logout", "Codex did not finish signing out in time.")
            })??;
            (self.changed)().await;
            Ok("Signed out of Codex.".to_string())
        })
    }
}
