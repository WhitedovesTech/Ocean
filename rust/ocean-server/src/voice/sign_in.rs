//! OpenRouter's OAuth PKCE sign-in, which creates a key on this environment.
//! The verifier and the key never leave the server.

use std::{
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{cloud, keys};
use crate::settings::SettingsStore;

/// OpenRouter's codes last ten minutes; a sign-in left open longer is abandoned.
const LIFETIME: Duration = Duration::from_secs(600);
const MAX_PENDING: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    Expired,
    Rejected,
    Unavailable,
}

impl Failure {
    pub fn wire(self) -> &'static str {
        match self {
            Self::Expired => "expired",
            Self::Rejected => "rejected",
            Self::Unavailable => "unavailable",
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::Expired => "This OpenRouter sign-in expired. Sign in again.",
            Self::Rejected => "OpenRouter didn’t accept this sign-in. Sign in again.",
            Self::Unavailable => "Couldn’t reach OpenRouter. Try again.",
        }
    }
}

#[derive(Default)]
struct Sessions {
    /// Oldest first.
    pending: Vec<(String, String, Instant)>,
    outcomes: Vec<(String, &'static str, Instant)>,
}

#[derive(Clone, Default)]
pub struct SignIns(Arc<Mutex<Sessions>>);

fn token(bytes: usize) -> Option<String> {
    let mut random = vec![0; bytes];
    getrandom::fill(&mut random).ok()?;
    Some(URL_SAFE_NO_PAD.encode(random))
}

impl SignIns {
    fn sessions(&self) -> std::sync::MutexGuard<'_, Sessions> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The address to open and the state that names this sign-in.
    pub fn start(&self, callback: Option<&str>, label: &str) -> Option<(String, String)> {
        let state = token(32)?;
        let verifier = token(64)?;
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let url = cloud::authorization_url(callback, &challenge, label, &state)?;
        let now = Instant::now();
        let mut sessions = self.sessions();
        sessions.pending.retain(|(_, _, expires)| *expires > now);
        sessions.outcomes.retain(|(_, _, expires)| *expires > now);
        // Each start is a click; a flood of them must not grow without bound.
        while sessions.pending.len() >= MAX_PENDING {
            sessions.pending.remove(0);
        }
        sessions
            .pending
            .push((state.clone(), verifier, now + LIFETIME));
        Some((url, state))
    }

    async fn exchange(
        &self,
        settings: &SettingsStore,
        entry: Option<(String, Instant)>,
        code: &str,
    ) -> Result<(), Failure> {
        let Some((verifier, expires)) = entry else {
            return Err(Failure::Expired);
        };
        if expires <= Instant::now() {
            return Err(Failure::Expired);
        }
        let response = cloud::http_client()
            .ok_or(Failure::Unavailable)?
            .post(cloud::endpoint(cloud::EXCHANGE_URL))
            .timeout(Duration::from_secs(30))
            .json(&json!({
                "code": code,
                "code_verifier": verifier,
                "code_challenge_method": "S256",
            }))
            .send()
            .await
            .map_err(|_| Failure::Unavailable)?;
        let status = response.status().as_u16();
        if status == 400 || status == 403 {
            return Err(Failure::Rejected);
        }
        if !response.status().is_success() {
            return Err(Failure::Unavailable);
        }
        let key = cloud::body_of(response, 64 * 1024)
            .await
            .and_then(|body| serde_json::from_slice::<Value>(&body).ok())
            .and_then(|body| Some(body.get("key")?.as_str()?.to_string()))
            .ok_or(Failure::Unavailable)?;
        keys::set_credential(settings, "openrouter", Some(&json!(key)))
            .map_err(|_| Failure::Unavailable)
    }

    /// Exchanges the code a started sign-in returned for a key, and saves it.
    pub async fn finish(
        &self,
        settings: &SettingsStore,
        state: &str,
        code: &str,
    ) -> Result<(), Failure> {
        let entry = {
            let mut sessions = self.sessions();
            sessions
                .pending
                .iter()
                .position(|(known, _, _)| known == state)
                .map(|at| {
                    let (_, verifier, expires) = sessions.pending.remove(at);
                    (verifier, expires)
                })
        };
        let known = entry.is_some();
        let result = self.exchange(settings, entry, code).await;
        // A replayed or unknown state must not overwrite how the real sign-in ended.
        if known {
            let status = result.err().map_or("signed-in", Failure::wire);
            let mut sessions = self.sessions();
            sessions.outcomes.retain(|(other, _, _)| other != state);
            sessions
                .outcomes
                .push((state.to_string(), status, Instant::now() + LIFETIME));
        }
        result
    }

    pub fn status(&self, state: &str) -> &'static str {
        let now = Instant::now();
        let sessions = self.sessions();
        if sessions
            .pending
            .iter()
            .any(|(known, _, expires)| known == state && *expires > now)
        {
            return "pending";
        }
        sessions
            .outcomes
            .iter()
            .find(|(known, _, expires)| known == state && *expires > now)
            .map_or("expired", |(_, status, _)| status)
    }
}
