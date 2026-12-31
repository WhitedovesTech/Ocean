//! One credential per chat, as Node's `McpSessionRegistry` issues them: the
//! agent is handed it when its session starts, it reaches only that chat, and
//! it ends with the chat.

use std::{
    collections::{BTreeSet, HashMap},
    time::{Duration, Instant, SystemTime},
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ocean_providers::live::ProviderKind;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{Mcp, access};

/// An idle token stops authenticating after this long without a request or a
/// turn (Node's `DEFAULT_LIVENESS_WINDOW_MS`).
const LIVENESS: Duration = Duration::from_secs(24 * 60 * 60);

/// Who a request's credential speaks for.
#[derive(Debug, Clone)]
pub(crate) struct Caller {
    pub(crate) thread_id: String,
    /// The credential's own id, Node's `providerSessionId` in `/mcp`.
    pub(crate) credential_id: String,
    pub(crate) instance_id: String,
    pub(crate) capabilities: BTreeSet<&'static str>,
    /// A delegated child task; its parent owns the work it hands back.
    pub(crate) subagent: bool,
    /// False when the thread's project is on no forge this server reads; each
    /// request looks, as a remote can be added mid-thread.
    pub(crate) forge: bool,
}

/// The newer of the two clocks' readings wins: stepping the wall clock back
/// cannot extend a token, and time asleep still counts.
#[derive(Debug, Clone, Copy)]
struct Alive {
    wall: SystemTime,
    monotonic: Instant,
}

impl Alive {
    fn now() -> Self {
        Self {
            wall: SystemTime::now(),
            monotonic: Instant::now(),
        }
    }

    fn idle(&self) -> Duration {
        let wall = SystemTime::now()
            .duration_since(self.wall)
            .unwrap_or_default();
        wall.max(self.monotonic.elapsed())
    }
}

struct Credential {
    caller: Caller,
    hash: [u8; 32],
    /// What the agent is handed again when its session is prepared anew.
    authorization: String,
    last_alive: Alive,
    expired: bool,
}

#[derive(Default)]
pub(super) struct Credentials {
    by_thread: HashMap<String, Credential>,
    /// Which provider session each thread is attached to, so releasing that
    /// session ends its credentials.
    attached: HashMap<String, String>,
}

impl Credentials {
    fn revoke_thread(&mut self, thread_id: &str) {
        self.by_thread.remove(thread_id);
    }
}

fn digest(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

/// What a chat's stored record says about the agent running it; `None` once
/// the chat is deleted or archived.
struct ThreadFacts {
    project_id: String,
    subagent: bool,
    tool_overrides: Value,
}

fn thread_facts(mcp: &Mcp, thread_id: &str) -> Option<ThreadFacts> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let connection = Connection::open_with_flags(&mcp.database, flags).ok()?;
    let _ = connection.busy_timeout(Duration::from_secs(5));
    let payload: String = connection
        .query_row(
            "SELECT payload_json FROM orchestration_v2_projection_threads
             WHERE thread_id = ?1 AND deleted_at IS NULL AND archived_at IS NULL",
            [thread_id],
            |row| row.get(0),
        )
        .optional()
        .ok()??;
    let thread: Value = serde_json::from_str(&payload).ok()?;
    Some(ThreadFacts {
        project_id: thread["projectId"].as_str().unwrap_or_default().to_string(),
        subagent: thread["lineage"]["relationshipToParent"] == "subagent",
        tool_overrides: thread["toolOverrides"].clone(),
    })
}

impl Mcp {
    /// The caller a bearer token speaks for.
    pub(super) fn authenticate(&self, token: &str) -> Option<Caller> {
        if token.is_empty() {
            return None;
        }
        let hash = digest(token);
        let caller = {
            let mut credentials = self.credentials();
            let credential = credentials
                .by_thread
                .values_mut()
                .find(|credential| credential.hash == hash)?;
            if credential.expired {
                return None;
            }
            if credential.last_alive.idle() > LIVENESS {
                credential.expired = true;
                return None;
            }
            credential.last_alive = Alive::now();
            credential.caller.clone()
        };
        // A chat closed since the credential was issued answers nobody.
        if thread_facts(self, &caller.thread_id).is_none() {
            self.credentials().revoke_thread(&caller.thread_id);
            return None;
        }
        Some(caller)
    }

    /// The session a thread's tools run in, as Node's `McpProviderSessionConfig`,
    /// issuing its credential when it has none that still fits.
    pub(super) fn session(
        &self,
        thread_id: &str,
        instance_id: &str,
        kind: ProviderKind,
    ) -> Option<Value> {
        let thread = thread_facts(self, thread_id)?;
        let access = access::resolve(self, &thread.project_id, &thread.tool_overrides);
        let mut capabilities =
            BTreeSet::from(["orchestration", "worktree", "pull-requests", "issues"]);
        if access.browser {
            capabilities.insert("preview");
        }
        if access.device {
            capabilities.insert("device");
        }
        if access::background_wait(kind) {
            capabilities.insert("background-wait");
        }

        let mut credentials = self.credentials();
        let fits = credentials
            .by_thread
            .get(thread_id)
            .is_some_and(|credential| {
                !credential.expired
                    && credential.last_alive.idle() <= LIVENESS
                    && credential.caller.instance_id == instance_id
                    && credential.caller.capabilities == capabilities
                    && credential.caller.subagent == thread.subagent
            });
        if !fits {
            let mut bytes = [0u8; 32];
            getrandom::fill(&mut bytes).ok()?;
            let token = URL_SAFE_NO_PAD.encode(bytes);
            credentials.by_thread.insert(
                thread_id.to_string(),
                Credential {
                    caller: Caller {
                        thread_id: thread_id.to_string(),
                        credential_id: uuid::Uuid::new_v4().to_string(),
                        instance_id: instance_id.to_string(),
                        capabilities: capabilities.clone(),
                        subagent: thread.subagent,
                        forge: true,
                    },
                    hash: digest(&token),
                    authorization: format!("Bearer {token}"),
                    last_alive: Alive::now(),
                    expired: false,
                },
            );
        }
        let credential = credentials.by_thread.get_mut(thread_id)?;
        credential.last_alive = Alive::now();
        Some(json!({
            "environmentId": self.environment_id,
            "threadId": thread_id,
            "providerSessionId": credential.caller.credential_id,
            "providerInstanceId": instance_id,
            "endpoint": self.endpoint,
            "authorizationHeader": credential.authorization,
            "browserToolsAvailable": capabilities.contains("preview"),
            "capabilities": capabilities,
            "subagent": thread.subagent,
            "tools": access.tools,
        }))
    }

    /// Records which provider session serves a thread.
    pub(super) fn attached(&self, thread_id: &str, provider_session_id: &str) {
        self.credentials()
            .attached
            .insert(thread_id.to_string(), provider_session_id.to_string());
    }

    /// A provider session ended: the credentials of its threads end with it.
    pub(super) fn released(&self, provider_session_id: &str) {
        let mut credentials = self.credentials();
        let ended: Vec<String> = credentials
            .attached
            .iter()
            .filter(|(_, session)| *session == provider_session_id)
            .map(|(thread, _)| thread.clone())
            .collect();
        for thread in ended {
            credentials.attached.remove(&thread);
            credentials.revoke_thread(&thread);
        }
    }
}
