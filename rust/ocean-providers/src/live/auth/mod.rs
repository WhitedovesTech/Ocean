//! Signing a provider instance in and out, with the provider's own programs.

pub(crate) mod antigravity;
mod claude;
mod codex;
mod flow;

use std::{future::Future, pin::Pin, sync::Arc};

pub use antigravity::Publish;
pub use flow::{Backend, Complete, Flow, FlowContext, Published, Respond, SetupError, Words};

use super::ProviderConfig;

/// A future a flow runs: boxed, so that providers can be held as one kind.
pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// Runs after a program confirms a sign-in or sign-out: the instance's status
/// has to be checked again.
pub type Changed = Arc<dyn Fn() -> BoxFuture<()> + Send + Sync>;

/// The sign-in of an instance, `None` for a driver Ocean cannot sign in.
pub fn flow(
    instance_id: &str,
    config: ProviderConfig,
    changed: Changed,
    publish: Publish,
) -> Option<Arc<Flow>> {
    match config.kind.driver() {
        "antigravity" => {
            let key = format!("antigravity:instance:{instance_id}");
            let backend = Arc::new(antigravity::AntigravityAuth {
                config,
                changed,
                publish,
                initialized: Arc::default(),
            });
            Some(Flow::new(instance_id, key, backend))
        }
        "codex" => {
            let home = super::status::codex_home(&config);
            let key = format!("codex:{}", home.effective.unwrap_or(home.shared));
            let backend = Arc::new(codex::CodexAuth { config, changed });
            Some(Flow::new(instance_id, key, backend))
        }
        "claudeAgent" => {
            let key = super::status::claude_continuation_key(&config);
            let backend = Arc::new(claude::ClaudeAuth { config, changed });
            Some(Flow::new(instance_id, key, backend))
        }
        _ => None,
    }
}
