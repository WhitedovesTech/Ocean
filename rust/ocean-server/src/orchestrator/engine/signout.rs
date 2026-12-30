//! What signing in or out of a provider does to its running sessions.

use super::{Engine, Told, lock};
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
