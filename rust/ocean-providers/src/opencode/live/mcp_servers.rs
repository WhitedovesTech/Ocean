//! What a thread's chat registers with OpenCode, as `prepareTurn` and
//! `prepareUserMcp` of Node's OpenCode 2 adapter: Ocean's own tools and the
//! user's MCP servers, at each turn and removed when the session ends.

use std::{collections::HashMap, sync::Arc, time::Duration};

use serde_json::{Map, Value, json};
use tokio::task::JoinHandle;

use super::OpenCodeSession;
use crate::{
    ids,
    opencode::{http::OpenCodeHttpError, mcp},
};

/// How long a turn waits for a server to start.
const START_WAIT: Duration = Duration::from_secs(5);
const PENDING_WAIT: Duration = Duration::from_secs(2);
const STATUS_POLL: Duration = Duration::from_millis(100);
/// Longer than OpenCode tries: a connect cut short can leave a server pending.
const START_LIMIT: Duration = Duration::from_secs(60);
/// Before 2.2.6 a new server's tools load 100 ms after it connects.
const TOOL_RELOAD_SETTLE: Duration = Duration::from_millis(250);

/// What OpenCode may hold for each thread of the session.
pub(super) type Threads = tokio::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<Registered>>>>;

/// What OpenCode may hold for one thread, kept until it is removed.
#[derive(Default)]
pub(super) struct Registered {
    ocean: Option<Ocean>,
    pub(super) user: Vec<UserServer>,
}

#[derive(PartialEq, Eq)]
struct Ocean {
    name: String,
    directory: String,
    credential: String,
}

pub(super) struct UserServer {
    pub(super) name: String,
    directory: String,
    start: Option<JoinHandle<()>>,
}

/// The thread's user servers under the names they are registered with.
pub(super) fn user_servers(thread_id: &str, session: Option<&Value>) -> Vec<(String, Value)> {
    let prefix = mcp::user_mcp_server_prefix(thread_id);
    session
        .and_then(|session| session["tools"]["servers"].as_array())
        .into_iter()
        .flatten()
        .map(|server| {
            let name = server["name"].as_str().unwrap_or_default();
            (format!("{prefix}-{name}"), server["transport"].clone())
        })
        .collect()
}

/// Variables as OpenCode takes them; a redacted value that never materialized is dropped.
fn variables(list: &Value) -> Value {
    let record: Map<String, Value> = list
        .as_array()
        .into_iter()
        .flatten()
        .filter(|variable| {
            variable["valueRedacted"] != true || variable["value"].as_str() != Some("")
        })
        .filter_map(|variable| {
            let name = variable["name"].as_str()?;
            Some((name.to_string(), variable["value"].clone()))
        })
        .collect();
    Value::Object(record)
}

fn config(transport: &Value) -> Value {
    if transport["type"] == "stdio" {
        let command: Vec<&Value> = std::iter::once(&transport["command"])
            .chain(transport["args"].as_array().into_iter().flatten())
            .collect();
        json!({
            "type": "local",
            "command": command,
            "environment": variables(&transport["env"]),
            "disabled": true,
        })
    } else {
        json!({
            "type": "remote",
            "url": transport["url"],
            "headers": variables(&transport["headers"]),
            "disabled": true,
        })
    }
}

pub(super) fn older_than_2_2_6(version: &str) -> bool {
    let mut parts = version
        .split(['.', '-', '+'])
        .map(|part| part.parse::<u64>().unwrap_or(0));
    let mut next = || parts.next().unwrap_or(0);
    (next(), next(), next()) < (2, 2, 6)
}

impl OpenCodeSession {
    async fn registered(&self, thread_id: &str) -> Arc<tokio::sync::Mutex<Registered>> {
        let mut threads = self.mcp.lock().await;
        Arc::clone(threads.entry(thread_id.to_string()).or_default())
    }

    /// The thread's user servers OpenCode may hold.
    pub(super) async fn registered_users(&self, thread_id: &str) -> Vec<String> {
        let held = self.mcp.lock().await.get(thread_id).cloned();
        match held {
            Some(held) => held
                .lock()
                .await
                .user
                .iter()
                .map(|u| u.name.clone())
                .collect(),
            None => Vec::new(),
        }
    }

    /// Registers what the thread's turn may use. A server OpenCode refuses is
    /// logged and the turn still runs. True when it has Ocean's tools.
    pub(super) async fn prepare_mcp(&self, thread_id: &str, directory: &str) -> bool {
        let session = self.hooks.mcp.read(thread_id);
        let registered = self.registered(thread_id).await;
        let mut registered = registered.lock().await;
        // An external server may not reach Ocean's own endpoint.
        let wanted = session
            .as_ref()
            .filter(|_| !self.server().external)
            .map(|session| {
                let ocean = Ocean {
                    name: mcp::ocean_mcp_server_name(thread_id),
                    directory: directory.to_string(),
                    credential: session["authorizationHeader"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                };
                (ocean, session["endpoint"].clone())
            });
        if let Some(held) = &registered.ocean
            && wanted.as_ref().is_none_or(|(ocean, _)| ocean != held)
        {
            self.delete_mcp(&held.name, &held.directory).await;
            registered.ocean = None;
        }
        // Added every turn: idle eviction drops runtime servers, and an
        // unchanged config keeps its connection.
        let mut fresh = false;
        let mut available = false;
        if let Some((ocean, endpoint)) = wanted {
            let config = json!({
                "type": "remote",
                "url": endpoint,
                "headers": { "Authorization": ocean.credential },
                "oauth": false,
            });
            let added = tokio::time::timeout(
                START_WAIT,
                self.put_mcp(&ocean.name, &ocean.directory, &config),
            )
            .await;
            if matches!(added, Ok(true)) {
                fresh = registered.ocean.is_none();
                // Adding succeeds although OpenCode keeps a failed server failed.
                let connected = tokio::time::timeout(
                    START_WAIT,
                    self.connect_mcp(&ocean.name, &ocean.directory),
                )
                .await;
                match connected {
                    Ok(Some(reconnected)) => {
                        available = true;
                        fresh |= reconnected;
                    }
                    _ => eprintln!("could not connect Ocean's MCP server to OpenCode"),
                }
                registered.ocean = Some(ocean);
            }
        }
        // The user's servers do not depend on reaching Ocean.
        let servers = user_servers(thread_id, session.as_ref());
        let (kept, stale): (Vec<_>, Vec<_>) = std::mem::take(&mut registered.user)
            .into_iter()
            .partition(|held| {
                held.directory == directory && servers.iter().any(|(name, _)| *name == held.name)
            });
        registered.user = kept;
        for mut held in stale {
            if let Some(start) = held.start.take() {
                start.abort();
            }
            // One whose removal fails stays tracked, and denied.
            if !self.delete_mcp(&held.name, &held.directory).await {
                registered.user.push(held);
            }
        }
        let mut starting = Vec::new();
        for (name, transport) in servers {
            let found = registered
                .user
                .iter()
                .position(|held| held.name == name && held.directory == directory);
            let at = found.unwrap_or_else(|| {
                fresh = true;
                registered.user.push(UserServer {
                    name: name.clone(),
                    directory: directory.to_string(),
                    start: None,
                });
                registered.user.len() - 1
            });
            // One start at a time: a second one could connect the server twice.
            let held = &mut registered.user[at];
            if held.start.as_ref().is_none_or(JoinHandle::is_finished) {
                held.start = Some(self.start_mcp(name, directory.to_string(), config(&transport)));
            }
            starting.push(at);
        }
        let deadline = tokio::time::Instant::now() + START_WAIT;
        for at in starting {
            if let Some(start) = registered.user[at].start.as_mut()
                && !start.is_finished()
                && tokio::time::timeout_at(deadline, start).await.is_err()
            {
                eprintln!("an MCP server in OpenCode is still starting");
            }
        }
        if fresh && older_than_2_2_6(&self.server().version) {
            tokio::time::sleep(TOOL_RELOAD_SETTLE).await;
        }
        available
    }

    /// Removes what one thread registered; a user server that stays is kept
    /// to be removed when the session ends.
    pub(super) async fn remove_thread_mcp(&self, thread_id: &str) {
        let Some(registered) = self.mcp.lock().await.get(thread_id).cloned() else {
            return;
        };
        let mut registered = registered.lock().await;
        if let Some(ocean) = registered.ocean.take() {
            self.delete_mcp(&ocean.name, &ocean.directory).await;
        }
        for mut held in std::mem::take(&mut registered.user) {
            if let Some(start) = held.start.take() {
                start.abort();
            }
            if !self.delete_mcp(&held.name, &held.directory).await {
                registered.user.push(held);
            }
        }
    }

    /// A restarted server forgot Ocean's tools; the next turn adds them again.
    /// The user's stay tracked for removal: a server that only dropped its
    /// stream still holds them.
    pub(super) async fn forget_ocean_mcp(&self) {
        let threads: Vec<_> = self.mcp.lock().await.values().cloned().collect();
        for registered in threads {
            registered.lock().await.ocean = None;
        }
    }

    /// Removes everything the session registered.
    pub(super) async fn remove_mcp(&self) {
        let threads: Vec<String> = self.mcp.lock().await.keys().cloned().collect();
        for thread_id in threads {
            self.remove_thread_mcp(&thread_id).await;
        }
    }

    async fn put_mcp(&self, name: &str, directory: &str, config: &Value) -> bool {
        let added = self
            .server()
            .client
            .request_json(
                "PUT",
                &format!("/api/experimental/mcp/{}", ids::encode(name)),
                &[("location[directory]", directory)],
                Some(&json!({ "config": config })),
            )
            .await;
        if let Err(error) = &added {
            eprintln!("could not add an MCP server to OpenCode: {error}");
        }
        added.is_ok()
    }

    /// Connects a server OpenCode did not: `Some` once it lists it connected,
    /// true if it had to be asked.
    async fn connect_mcp(&self, name: &str, directory: &str) -> Option<bool> {
        let client = self.server().client.clone();
        let query = [("location[directory]", directory)];
        let status = async || loop {
            let listed = client
                .request_json("GET", "/api/mcp", &query, None)
                .await
                .ok()??;
            let status = listed["data"]
                .as_array()?
                .iter()
                .find(|server| server["name"] == name)
                .and_then(|server| server["status"]["status"].as_str())
                .unwrap_or_default()
                .to_string();
            if status != "pending" {
                return Some(status);
            }
            tokio::time::sleep(STATUS_POLL).await;
        };
        // An add cut short leaves the server pending for good on OpenCode 2.4.0.
        let first = tokio::time::timeout(PENDING_WAIT, status()).await;
        if matches!(&first, Ok(Some(status)) if status == "connected") {
            return Some(false);
        }
        first.map_or(Some(()), |status| status.map(drop))?;
        let route = format!("/api/experimental/mcp/{}/connect", ids::encode(name));
        let empty = json!({});
        client
            .request_json("POST", &route, &query, Some(&empty))
            .await
            .ok()?;
        (status().await? == "connected").then_some(true)
    }

    /// Adds a user server disabled and then connects it, so one that hangs
    /// holds up no other. Outlives the turn's wait.
    fn start_mcp(&self, name: String, directory: String, config: Value) -> JoinHandle<()> {
        let server = self.server().clone();
        tokio::spawn(async move {
            let path = format!("/api/experimental/mcp/{}", ids::encode(&name));
            let query = [("location[directory]", directory.as_str())];
            let start = async {
                // The answer can get lost, and asking again changes nothing.
                let mut tries = 0;
                loop {
                    let listed = match server
                        .client
                        .request_json("PUT", &path, &query, Some(&json!({ "config": config })))
                        .await
                    {
                        Ok(_) => {
                            server
                                .client
                                .request_json("GET", "/api/mcp", &query, None)
                                .await
                        }
                        Err(error) => Err(error),
                    };
                    match listed {
                        Ok(listed) => break Ok(listed.unwrap_or(Value::Null)),
                        Err(_) if tries < 2 => tries += 1,
                        Err(error) => break Err(error),
                    }
                }
            };
            let connected = tokio::time::timeout(START_LIMIT, async {
                let listed = start.await?;
                // Re-adding an unchanged config keeps its connection.
                let unconnected = listed["data"].as_array().is_some_and(|servers| {
                    servers.iter().any(|server| {
                        server["name"] == name.as_str()
                            && matches!(
                                server["status"]["status"].as_str(),
                                Some("disabled" | "failed")
                            )
                    })
                });
                if unconnected {
                    server
                        .client
                        .request_json("POST", &format!("{path}/connect"), &query, Some(&json!({})))
                        .await?;
                }
                Ok::<_, OpenCodeHttpError>(())
            })
            .await;
            if !matches!(connected, Ok(Ok(()))) {
                eprintln!("could not start an MCP server in OpenCode");
            }
        })
    }

    /// Gone counts as removed: OpenCode forgets runtime servers when it restarts.
    async fn delete_mcp(&self, name: &str, directory: &str) -> bool {
        let removed = tokio::time::timeout(
            START_WAIT,
            self.server().client.request_json(
                "DELETE",
                &format!("/api/experimental/mcp/{}", ids::encode(name)),
                &[("location[directory]", directory)],
                None,
            ),
        )
        .await;
        match removed {
            Ok(Ok(_)) | Ok(Err(OpenCodeHttpError::Status { status: 404, .. })) => true,
            _ => {
                eprintln!("could not remove an MCP server from OpenCode");
                false
            }
        }
    }
}
