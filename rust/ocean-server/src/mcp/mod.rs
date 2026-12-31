//! Ocean's own MCP server: the tools agents reach at `/mcp`, each chat with a
//! credential of its own, as Node's `McpHttpServer` and `McpSessionRegistry`
//! serve them.

mod access;
mod approvals;
mod arguments;
mod catalog;
pub(crate) mod client_input;
mod credentials;
mod http;
mod listing;
mod ordered;
mod reply;
pub(crate) mod tool_list;
pub(crate) mod tools;

use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError},
};

use axum::{Router, routing::any};
use ocean_providers::live::{Hooks, McpSessions, ProviderKind};
use serde_json::Value;

use crate::{settings::SettingsStore, settings_write, state::AppState};

/// The one MCP server of this process: provider sessions are built where no
/// request's state reaches, as with Node's active registry.
static INSTALLED: OnceLock<Arc<Mcp>> = OnceLock::new();

pub struct Mcp {
    endpoint: String,
    database: PathBuf,
    state_dir: PathBuf,
    settings: SettingsStore,
    environment_id: String,
    credentials: Mutex<credentials::Credentials>,
    sessions: Mutex<http::Sessions>,
    asked: client_input::Requests,
    /// Tools a deferring client found, by credential, listed to it from then on.
    loaded: Mutex<HashMap<String, HashSet<String>>>,
    /// What `send_to_user` and `html_render` gave each thread, for an agent
    /// that reports such a call from a script without its result.
    kept: Mutex<HashMap<String, Vec<Kept>>>,
}

struct Kept {
    tool: String,
    input: Value,
    result: Value,
}

const MAX_KEPT: usize = 32;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Where an agent on this computer reaches the server.
fn endpoint(address: SocketAddr) -> String {
    let host = match address.ip() {
        ip if ip.is_unspecified() => "127.0.0.1".to_string(),
        IpAddr::V6(ip) => format!("[{ip}]"),
        ip => ip.to_string(),
    };
    format!("http://{host}:{}/mcp", address.port())
}

/// Sets up the server's MCP, before any provider session is prepared.
pub fn install(
    address: SocketAddr,
    database: PathBuf,
    state_dir: PathBuf,
    settings: SettingsStore,
    environment_id: String,
) {
    let _ = INSTALLED.set(Arc::new(Mcp {
        endpoint: endpoint(address),
        database,
        state_dir,
        settings,
        environment_id,
        credentials: Mutex::default(),
        sessions: Mutex::default(),
        asked: client_input::Requests::default(),
        loaded: Mutex::default(),
        kept: Mutex::default(),
    }));
}

impl Mcp {
    fn keep(&self, thread_id: &str, tool: &str, input: Value, result: Value) {
        let mut kept = lock(&self.kept);
        let thread = kept.entry(thread_id.to_string()).or_default();
        if thread.len() == MAX_KEPT {
            thread.remove(0);
        }
        thread.push(Kept {
            tool: tool.to_string(),
            input,
            result,
        });
    }

    fn take(&self, thread_id: &str, tool: &str, input: &Value) -> Option<Value> {
        let mut kept = lock(&self.kept);
        let thread = kept.get_mut(thread_id)?;
        let at = thread
            .iter()
            .position(|k| k.tool == tool && k.input == *input)?;
        Some(thread.remove(at).result)
    }
}

fn installed() -> Option<Arc<Mcp>> {
    INSTALLED.get().cloned()
}

impl Mcp {
    /// A setting's value, or its default.
    fn setting(&self, key: &str) -> Value {
        let settings = self.settings.snapshot().settings;
        let root = settings.as_object().cloned().unwrap_or_default();
        settings_write::effective(&root, key)
    }

    fn credentials(&self) -> MutexGuard<'_, credentials::Credentials> {
        lock(&self.credentials)
    }

    fn sessions(&self) -> MutexGuard<'_, http::Sessions> {
        lock(&self.sessions)
    }

    /// Lists these tools to the credential from now on, keeping the newest.
    fn load(&self, credential_id: &str, tools: impl Iterator<Item = String>) {
        const MAX_CREDENTIALS: usize = 256;
        let mut loaded = lock(&self.loaded);
        if loaded.len() >= MAX_CREDENTIALS
            && !loaded.contains_key(credential_id)
            && let Some(oldest) = loaded.keys().next().cloned()
        {
            loaded.remove(&oldest);
        }
        loaded
            .entry(credential_id.to_string())
            .or_default()
            .extend(tools);
    }

    fn loaded(&self, credential_id: &str, tool: &str) -> bool {
        lock(&self.loaded)
            .get(credential_id)
            .is_some_and(|tools| tools.contains(tool))
    }
}

pub(crate) fn routes() -> Router<Arc<AppState>> {
    Router::new().route("/mcp", any(http::handle))
}

/// What a provider instance's sessions are given of this server.
pub(crate) fn hooks(instance_id: &str, kind: ProviderKind) -> Hooks {
    // These adapters put Ocean's own requests on an approval card.
    if let (Some(mcp), ProviderKind::Codex | ProviderKind::Claude) = (installed(), kind) {
        mcp.asked.shows(instance_id);
    }
    match installed() {
        Some(mcp) => Hooks {
            approvals: Arc::new(approvals::Saved(Arc::clone(&mcp))),
            mcp: Arc::new(SessionHook {
                mcp,
                instance_id: instance_id.to_string(),
                kind,
            }),
            ..Hooks::default()
        },
        None => Hooks::default(),
    }
}

struct SessionHook {
    mcp: Arc<Mcp>,
    instance_id: String,
    kind: ProviderKind,
}

impl McpSessions for SessionHook {
    fn read(&self, thread_id: &str) -> Option<Value> {
        self.mcp.session(thread_id, &self.instance_id, self.kind)
    }

    fn is_ocean_tool(&self, name: &str) -> bool {
        catalog::find(name).is_some()
    }

    fn attached(&self, thread_id: &str, provider_session_id: &str) {
        self.mcp.attached(thread_id, provider_session_id);
    }

    fn released(&self, provider_session_id: &str) {
        self.mcp.released(provider_session_id);
    }

    fn take_tool_result(&self, thread_id: &str, tool: &str, input: &Value) -> Option<Value> {
        self.mcp.take(thread_id, tool, input)
    }

    fn find_approval_request(&self, thread_id: &str, message: &str) -> Option<Value> {
        self.mcp.asked.find(thread_id, message)
    }

    fn answer_approval_requests(&self, thread_id: &str, message: &str, approved: bool) {
        self.mcp.asked.answer(thread_id, message, approved);
    }
}
