//! Managed OpenCode 2 server process lifecycle matching
//! `packages/provider-opencode/src/server/v2/OpenCode2Server.ts` and `OpenCodeRuntime.ts`.

use std::{
    path::PathBuf,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use regex_lite::Regex;
use tokio::sync::oneshot;

use super::http::{OpenCodeHttpClient, OpenCodeHttpError};
use crate::live::{
    env::{Environment, merge_instance, with_vendor_cli_path},
    process::{MAX_LINE, Program, ProgramSpec, WRITE_TIMEOUT},
};

const INFO_TIMEOUT: Duration = Duration::from_secs(5);
const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_HOSTNAME: &str = "127.0.0.1";

#[derive(Debug, Clone)]
pub struct OpenCodeServerConfig {
    pub binary_path: String,
    pub server_url: String,
    pub server_password: String,
    pub directory: String,
    pub host_environment: Environment,
    pub instance_environment: Vec<(String, Option<String>)>,
    pub disable_background_compaction: bool,
}

/// Verified connection to either an external or Ocean-owned OpenCode 2 server.
pub struct OpenCodeServer {
    pub url: String,
    pub version: String,
    pub external: bool,
    pub client: OpenCodeHttpClient,
    owned: Option<Program>,
}

/// Generates a random 32-byte URL-safe base64 password (matching Node's `generatePassword`).
pub fn generate_password() -> String {
    let mut bytes = [0u8; 32];
    if getrandom::fill(&mut bytes).is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0u128, |d| d.as_nanos());
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = (nanos.wrapping_shr(((i % 16) * 8) as u32) & 0xff) as u8;
        }
    }
    base64_url_encode(&bytes)
}

fn base64_url_encode(input: &[u8]) -> String {
    super::http::base64_encode(input)
        .replace('+', "-")
        .replace('/', "_")
        .trim_end_matches('=')
        .to_string()
}

/// Builds the child environment for OpenCode 2: drops inherited `OPENCODE_SERVER_PASSWORD`,
/// sets `OPENCODE_PASSWORD`, and optionally disables background compaction.
pub fn server_environment(
    host: &Environment,
    instance: &[(String, Option<String>)],
    password: &str,
    disable_background_compaction: bool,
) -> Environment {
    let mut env = with_vendor_cli_path(merge_instance(host, instance));
    env.remove("OPENCODE_SERVER_PASSWORD");
    env.insert("OPENCODE_PASSWORD".into(), password.to_string());
    if disable_background_compaction {
        let raw = env
            .get("OPENCODE_CONFIG_CONTENT")
            .cloned()
            .unwrap_or_else(|| "{}".into());
        if let Ok(mut parsed) = serde_json::from_str::<serde_json::Value>(&raw)
            && let Some(obj) = parsed.as_object_mut()
        {
            let compaction_ok = obj
                .get("compaction")
                .is_none_or(serde_json::Value::is_object);
            if compaction_ok {
                let compaction = obj
                    .entry("compaction".to_string())
                    .or_insert_with(|| serde_json::json!({}));
                if let Some(comp_obj) = compaction.as_object_mut() {
                    comp_obj.insert("background".into(), serde_json::json!(false));
                }
                if let Ok(encoded) = serde_json::to_string(&parsed) {
                    env.insert("OPENCODE_CONFIG_CONTENT".into(), encoded);
                }
            }
        }
    }
    env
}

pub fn parse_server_url_from_output(output: &str) -> Option<String> {
    let re = Regex::new(r"https?://(?:127\.0\.0\.1|localhost|\[::1\]):\d+").ok()?;
    re.find(output).map(|m| m.as_str().to_string())
}

async fn verify_server(client: &OpenCodeHttpClient) -> Result<String, OpenCodeHttpError> {
    let resp = tokio::time::timeout(
        INFO_TIMEOUT,
        client.request_json("GET", "/api/info", &[], None),
    )
    .await
    .map_err(|_| OpenCodeHttpError::Timeout(INFO_TIMEOUT))??;
    let body =
        resp.ok_or_else(|| OpenCodeHttpError::Protocol("empty server.info response".into()))?;
    let version = body
        .get("version")
        .or_else(|| body.get("data").and_then(|d| d.get("version")))
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| OpenCodeHttpError::Protocol("server.info missing version".into()))?;
    Ok(version.to_string())
}

impl OpenCodeServer {
    /// Connects to an external OpenCode server if `server_url` is set, otherwise spawns one.
    pub async fn connect_or_spawn(
        config: &OpenCodeServerConfig,
    ) -> Result<Self, OpenCodeHttpError> {
        let external_url = config.server_url.trim();
        if !external_url.is_empty() {
            let client = OpenCodeHttpClient::new(external_url, &config.server_password)?;
            let version = verify_server(&client).await?;
            return Ok(Self {
                url: external_url.to_string(),
                version,
                external: true,
                client,
                owned: None,
            });
        }

        let password = generate_password();
        let env = server_environment(
            &config.host_environment,
            &config.instance_environment,
            &password,
            config.disable_background_compaction,
        );
        let binary = if config.binary_path.trim().is_empty() {
            "opencode"
        } else {
            config.binary_path.trim()
        };
        let (program, mut lines) = Program::start(
            ProgramSpec {
                program: binary.to_string(),
                args: vec![
                    "serve".into(),
                    format!("--hostname={DEFAULT_HOSTNAME}"),
                    "--port=0".into(),
                ],
                environment: env,
                cwd: Some(PathBuf::from(config.directory.trim())).filter(|path| path.is_dir()),
                max_line: MAX_LINE,
                write_timeout: WRITE_TIMEOUT,
            },
            None,
        )
        .map_err(|e| OpenCodeHttpError::Protocol(e.to_string()))?;

        let (url_tx, url_rx) = oneshot::channel::<String>();
        tokio::spawn(async move {
            let mut sender = Some(url_tx);
            // Read to the end, so a chatty server never blocks on its pipe.
            while let Ok(Some(line)) = lines.next().await {
                if let Some(url) = parse_server_url_from_output(&line)
                    && let Some(sender) = sender.take()
                {
                    let _ = sender.send(url);
                }
            }
        });

        let url = tokio::time::timeout(STARTUP_TIMEOUT, url_rx)
            .await
            .map_err(|_| OpenCodeHttpError::Timeout(STARTUP_TIMEOUT))?
            .map_err(|_| {
                OpenCodeHttpError::Protocol("OpenCode exited before printing server URL".into())
            })?;
        let client = OpenCodeHttpClient::new(&url, &password)?;
        let version = verify_server(&client).await?;
        Ok(Self {
            url,
            version,
            external: false,
            client,
            owned: Some(program),
        })
    }

    pub fn pid(&self) -> u32 {
        self.owned.as_ref().map_or(0, |program| program.pid)
    }

    /// Processes of an owned server still running.
    pub fn running_processes(&self) -> u32 {
        self.owned.as_ref().map_or(0, Program::running)
    }

    pub(super) fn exited(&self) -> bool {
        self.owned.as_ref().is_some_and(Program::exited)
    }

    pub async fn close(&self) {
        if let Some(program) = &self.owned {
            program.stop(Duration::ZERO).await;
        }
    }
}

/// Node's `OpenCodeServerOwner`: one server for all of an instance's sessions,
/// started when one first needs it and stopped a while after the last lets go.
pub struct SharedServer {
    config: OpenCodeServerConfig,
    idle: Duration,
    state: tokio::sync::Mutex<Borrowed>,
}

#[derive(Default)]
struct Borrowed {
    server: Option<Arc<OpenCodeServer>>,
    borrowers: usize,
    /// Counts borrows, so an idle close knows it was overtaken.
    borrows: u64,
}

/// A session's hold on the shared server. Dropping it lets go.
pub struct ServerLease {
    pub server: Arc<OpenCodeServer>,
    owner: Mutex<Option<Arc<SharedServer>>>,
}

impl SharedServer {
    pub fn new(config: OpenCodeServerConfig, idle: Duration) -> Arc<Self> {
        Arc::new(Self {
            config,
            idle,
            state: tokio::sync::Mutex::default(),
        })
    }

    /// The `directory` setting the server was configured with.
    pub fn directory(&self) -> &str {
        &self.config.directory
    }

    pub async fn borrow(self: &Arc<Self>) -> Result<ServerLease, OpenCodeHttpError> {
        let mut state = self.state.lock().await;
        if state.server.as_ref().is_some_and(|server| server.exited()) {
            state.server = None;
            state.borrowers = 0;
        }
        let server = match &state.server {
            Some(server) => Arc::clone(server),
            None => {
                let server = Arc::new(OpenCodeServer::connect_or_spawn(&self.config).await?);
                state.server = Some(Arc::clone(&server));
                server
            }
        };
        state.borrowers += 1;
        state.borrows += 1;
        Ok(ServerLease {
            server,
            owner: Mutex::new(Some(Arc::clone(self))),
        })
    }

    async fn release(self: Arc<Self>, server: Arc<OpenCodeServer>) {
        let borrows = {
            let mut state = self.state.lock().await;
            let current = state
                .server
                .as_ref()
                .is_some_and(|held| Arc::ptr_eq(held, &server));
            if !current {
                return;
            }
            state.borrowers = state.borrowers.saturating_sub(1);
            if state.borrowers > 0 || server.external {
                return;
            }
            state.borrows
        };
        tokio::spawn(async move {
            tokio::time::sleep(self.idle).await;
            let mut state = self.state.lock().await;
            if state.borrowers == 0 && state.borrows == borrows {
                state.server = None;
                server.close().await;
            }
        });
    }

    /// Stops the server now, whoever holds it.
    pub async fn close(&self) {
        let mut state = self.state.lock().await;
        state.borrowers = 0;
        if let Some(server) = state.server.take() {
            server.close().await;
        }
    }

    pub async fn running_processes(&self) -> u32 {
        let state = self.state.lock().await;
        state
            .server
            .as_ref()
            .map_or(0, |server| server.running_processes())
    }
}

impl ServerLease {
    fn take(&self) -> Option<Arc<SharedServer>> {
        self.owner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    /// Lets the server go; safe to call more than once.
    pub async fn release(&self) {
        if let Some(owner) = self.take() {
            owner.release(Arc::clone(&self.server)).await;
        }
    }
}

impl Drop for ServerLease {
    fn drop(&mut self) {
        if let Some(owner) = self.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(owner.release(Arc::clone(&self.server)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_env_and_parses_url() {
        let mut host = Environment::new();
        host.insert("OPENCODE_SERVER_PASSWORD".into(), "old".into());
        let env = server_environment(&host, &[], "new-secret", true);
        assert!(!env.contains_key("OPENCODE_SERVER_PASSWORD"));
        assert_eq!(
            env.get("OPENCODE_PASSWORD").map(String::as_str),
            Some("new-secret")
        );
        let cfg: serde_json::Value = serde_json::from_str(
            env.get("OPENCODE_CONFIG_CONTENT")
                .map_or("", String::as_str),
        )
        .unwrap_or(serde_json::Value::Null);
        assert_eq!(cfg["compaction"]["background"], false);
        assert_eq!(
            parse_server_url_from_output("listening on http://127.0.0.1:43210\n"),
            Some("http://127.0.0.1:43210".into())
        );
    }
}
