#![forbid(unsafe_code)]

mod terminal_text;
pub mod acp;
pub mod adapter;
pub mod antigravity;
pub mod capabilities;
pub mod claude;
pub mod claude_catalog;
mod claude_echo;
pub mod claude_exact;
pub mod claude_skills;
pub mod claude_wake;
pub mod coalescer;
pub mod codex;
pub mod codex_exact;
mod failure;
pub mod host;
pub mod ids;
pub mod live;
pub mod mcp_app;
mod mcp_elicitation;
pub mod notification;
pub mod opencode;
mod prompt_suggestion;
pub use prompt_suggestion::can_suggest;
pub mod replay;
pub mod scm_prompt;
mod title_prompt;
pub use title_prompt::title_context;

pub use adapter::{
    InteractionMode, ModelSelection, ProviderAdapter, ProviderAdapterError, ProviderAdapterEvent,
    ProviderAdapterSession, ProviderCapabilities, ProviderDriverKind, RuntimeMode, RuntimePolicy,
    TurnMessage, TurnTerminalStatus, UnknownMessageRecord, WarningLog,
};
pub use claude::ClaudeNormalizer;
pub use claude_exact::ClaudeExactEmitter;
pub use coalescer::{ProviderTextDeltaCoalescer, ProviderTextDeltaUpdate};
pub use codex::CodexNormalizer;
pub use codex_exact::CodexExactEmitter;
pub use host::{HostCall, HostScript};
pub use replay::{ReplayAdapter, ReplayFrame, ReplayTranscript, ReplayTranscriptEntry};
