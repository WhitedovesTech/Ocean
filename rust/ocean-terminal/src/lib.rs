#![forbid(unsafe_code)]

pub mod history;
pub mod manager;
mod persist;
pub mod protocol;
pub mod sanitize;

pub use history::{BoundedTerminalHistory, OutputDeltaBuffer, OutputDeltaEntry};
pub use manager::{
    AttachInput, Config, LaunchInput, MetadataSubscription, ObserveInput, Subscription,
    TERMINAL_ENV_BLOCKLIST, TerminalError, TerminalManager, WriteInput, WritePhase,
};
pub use protocol::{
    DEFAULT_HISTORY_BYTE_LIMIT, DEFAULT_HISTORY_LINE_LIMIT, DEFAULT_MAX_TERMINAL_BUFFER_BYTES,
    DEFAULT_OPEN_COLS, DEFAULT_OPEN_ROWS, DEFAULT_TERMINAL_ID, EVENT_OVERHEAD, MAX_LINK_QUEUE_MS,
    MAX_PENDING_BYTES, MAX_PENDING_CHUNKS, MAX_QUEUED_OUTPUT, MAX_TERMINAL_LABEL_LENGTH,
    MAX_WINDOW_BYTES, MAX_WINDOW_CHUNKS, OUTPUT_WINDOW_NANOS, OutputWindow,
    RetainedSnapshotHistory, TERMINAL_SEQUENCE_GROUND, TerminalAttachStreamEvent,
    TerminalMetadataStreamEvent, TerminalSessionSnapshot, TerminalSessionStatus, TerminalSummary,
    WindowsInitialClearRewriter, coalesce_batch, retain_terminal_snapshot_history,
    retained_terminal_history, skip_terminal_snapshot_continuation, terminal_sequence_end,
    terminal_sequence_state_after,
};
