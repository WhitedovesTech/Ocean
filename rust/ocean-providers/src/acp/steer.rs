//! How a driver splits the replies of a turn that takes a message while it
//! runs: Node's `AcpPromptSteerBoundary`.

/// What to do when a message is sent during a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Queued {
    /// The reply so far is done: close it before the message goes out.
    FinalizePriorReply,
    /// The agent is mid-reply; the message counts once it starts answering it.
    Defer,
    Now,
}

/// What a session update means for the reply being written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Update {
    MarkReplyComplete,
    /// The waiting messages are being answered from here on.
    ReleaseDeferred,
    FinalizeReply,
    FinalizeSubstantiveReply,
    None,
}

pub trait SteerBoundary: std::fmt::Debug + Send {
    fn steer_queued(&mut self, settled: bool, has_pending: bool, has_reply: bool) -> Queued;
    /// `pending`: messages wait to be answered. `completed`: the reply before
    /// them is done.
    fn update(&mut self, kind: &str, known_tool: bool, pending: bool, completed: bool) -> Update;
    /// A permission or question arrived; true releases the waiting messages.
    fn asked(&mut self, known_tool: bool, pending: bool, completed: bool) -> bool;
}
