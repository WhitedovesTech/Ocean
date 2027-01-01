//! The process rules of Node's `ProviderSessionManager`: a session is opened on
//! demand and shared, released when it has been idle, and released with every
//! other one when the server shuts down.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use serde_json::Value;
use tokio::sync::mpsc;

use super::{LiveAdapter, LiveError, LiveSession, McpSessions, SessionEvent, text};

#[derive(Debug, Clone, Copy)]
pub struct IdleRules {
    /// Node's `DEFAULT_IDLE_TIMEOUT_MS`.
    pub idle: Duration,
    /// `NO_RESUME_IDLE_TIMEOUT_MS`, for a session that cannot be taken up again.
    pub no_resume_idle: Duration,
    /// How long background work may keep an idle session, as
    /// `DEFAULT_MAX_IDLE_PIN_MS`.
    pub max_pin: Duration,
}

impl Default for IdleRules {
    fn default() -> Self {
        Self {
            idle: Duration::from_secs(2 * 60),
            no_resume_idle: Duration::from_secs(30 * 60),
            max_pin: Duration::from_secs(4 * 60 * 60),
        }
    }
}

/// Node's `RELEASE_SCOPE_CLOSE_TIMEOUT_MS`.
const RELEASE_TIMEOUT: Duration = Duration::from_secs(30);

/// The open sessions of the server, by provider session id.
pub struct SessionManager {
    sessions: Mutex<HashMap<String, Arc<dyn LiveSession>>>,
    /// Opening one session at a time keeps a second open from starting a twin.
    opening: tokio::sync::Mutex<()>,
    rules: IdleRules,
    /// Who to tell that a session ended, by provider session id.
    hosts: Mutex<HashMap<String, Arc<dyn McpSessions>>>,
}

/// A session and, the first time it is opened, its events.
pub struct Opened {
    pub session: Arc<dyn LiveSession>,
    pub events: Option<mpsc::Receiver<SessionEvent>>,
}

impl SessionManager {
    pub fn new(rules: IdleRules) -> Self {
        Self {
            sessions: Mutex::default(),
            opening: tokio::sync::Mutex::default(),
            rules,
            hosts: Mutex::default(),
        }
    }

    fn released(&self, provider_session_id: &str) {
        let host = self
            .hosts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(provider_session_id);
        if let Some(host) = host {
            host.released(provider_session_id);
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, Arc<dyn LiveSession>>> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The session of an `openSession` input, opened if it is not.
    pub async fn open(
        &self,
        adapter: &dyn LiveAdapter,
        input: &Value,
    ) -> Result<Opened, LiveError> {
        let id = text(input, &["providerSessionId"]).to_string();
        let _opening = self.opening.lock().await;
        if let Some(host) = adapter.mcp() {
            host.attached(text(input, &["threadId"]), &id);
            self.hosts
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(id.clone(), host);
        }
        if let Some(session) = self.lock().get(&id).filter(|session| !session.ended()) {
            return Ok(Opened {
                session: Arc::clone(session),
                events: None,
            });
        }
        let (session, events) = adapter.open_session(input).await?;
        self.lock().insert(id, Arc::clone(&session));
        Ok(Opened {
            session,
            events: Some(events),
        })
    }

    pub fn get(&self, provider_session_id: &str) -> Option<Arc<dyn LiveSession>> {
        self.lock().get(provider_session_id).cloned()
    }

    pub fn len(&self) -> usize {
        self.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    fn due(&self, session: &dyn LiveSession) -> bool {
        if session.ended() {
            return true;
        }
        let Some(quiet) = session.idle_for() else {
            return false;
        };
        let timeout = session
            .idle_timeout()
            .unwrap_or(if session.resumes_after_restart() {
                self.rules.idle
            } else {
                self.rules.no_resume_idle
            });
        // Work that would end with the process is never cut off.
        quiet >= timeout
            && (!session.has_pending_background_work()
                || (!session.background_work_ends_with_process() && quiet >= self.rules.max_pin))
    }

    /// The sessions Node's idle rules would release now, for a host that has
    /// bookkeeping of its own around [`SessionManager::release`].
    pub fn idle_sessions(&self) -> Vec<String> {
        self.lock()
            .iter()
            .filter(|(_, session)| self.due(session.as_ref()))
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Releases the sessions that have been idle long enough. The host calls
    /// this on a timer.
    pub async fn release_idle(&self) -> Vec<String> {
        let ids = self.idle_sessions();
        let due: Vec<(String, Arc<dyn LiveSession>)> = {
            let mut sessions = self.lock();
            ids.into_iter()
                .filter_map(|id| sessions.remove(&id).map(|session| (id, session)))
                .collect()
        };
        let mut released = Vec::new();
        for (id, session) in due {
            release(session).await;
            self.released(&id);
            released.push(id);
        }
        released
    }

    pub async fn release(&self, provider_session_id: &str) {
        let session = self.lock().remove(provider_session_id);
        if let Some(session) = session {
            release(session).await;
        }
        self.released(provider_session_id);
    }

    /// Ends every session, all at once.
    pub async fn shutdown(&self) {
        let sessions: Vec<Arc<dyn LiveSession>> =
            self.lock().drain().map(|(_, session)| session).collect();
        let closing: Vec<_> = sessions
            .into_iter()
            .map(|session| tokio::spawn(release(session)))
            .collect();
        for task in closing {
            let _ = task.await;
        }
        let hosts: Vec<(String, Arc<dyn McpSessions>)> = self
            .hosts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain()
            .collect();
        for (id, host) in hosts {
            host.released(&id);
        }
    }
}

async fn release(session: Arc<dyn LiveSession>) {
    // Dropping the session ends its processes even if closing it stalls.
    let _ = tokio::time::timeout(RELEASE_TIMEOUT, session.close()).await;
}
