//! What a decision reads. Rows are the stored projection payloads.

use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("reading orchestration state failed: {0}")]
pub struct StateError(pub String);

/// The projection tables of one thread that commands read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Table {
    /// Ordered by ordinal.
    Runs,
    /// Ordered by run id and attempt ordinal.
    Attempts,
    Nodes,
    Subagents,
    /// Ordered as Node reads them: first run ordinal, then id.
    ProviderThreads,
    ProviderTurns,
    ProviderSessions,
    RuntimeRequests,
    Messages,
    /// Ordered by ordinal and id.
    TurnItems,
    ContextTransfers,
    Plans,
    CheckpointScopes,
    /// Ordered by ordinal within their scope.
    Checkpoints,
    ContextHandoffs,
}

/// Node reads rows through its schema, which fills in fields a stored row may
/// lack. An implementation of [`State`] applies this to what it returns.
pub fn decoding_defaults(table: Option<Table>, row: &mut Value) {
    let Some(row) = row.as_object_mut() else {
        return;
    };
    let mut default = |key: &str, value: Value| {
        row.entry(key).or_insert(value);
    };
    match table {
        // The thread itself.
        None => {
            default("settledOverride", Value::Null);
            default("settledAt", Value::Null);
            default("lastVisitedAt", Value::Null);
        }
        Some(Table::ProviderSessions) => {
            default("extensionStatuses", Value::Array(Vec::new()));
        }
        Some(Table::ProviderThreads) => {
            default("pendingBackgroundTasks", Value::Array(Vec::new()));
            default("contextUsage", Value::Null);
            default("nativeMetadata", Value::Null);
            default("goal", Value::Null);
        }
        _ => {}
    }
}

pub trait State {
    fn thread(&self, thread_id: &str) -> Result<Option<Value>, StateError>;
    fn rows(&self, thread_id: &str, table: Table) -> Result<Vec<Value>, StateError>;
    /// The highest turn item ordinal stored for the thread, plus one.
    fn next_turn_item_ordinal(&self, thread_id: &str) -> Result<i64, StateError>;
    fn message_count(&self, thread_id: &str) -> Result<i64, StateError>;
    /// The workspace root of a project.
    fn project_root(&self, project_id: &str) -> Result<Option<String>, StateError>;
    /// Whether an effect with this id is still pending or running.
    fn effect_unsettled(&self, effect_id: &str) -> Result<bool, StateError>;
    /// Live side chats forked from a thread, oldest fork first.
    fn side_chats(&self, parent_thread_id: &str) -> Result<Vec<String>, StateError>;
    /// The live subagent and side chat threads of the thread's family, each
    /// with its parent.
    fn nested_threads(&self, thread_id: &str) -> Result<Vec<(String, String)>, StateError>;
    /// Whether a live fork of the thread still shows this run.
    fn run_shown_by_live_fork(&self, thread_id: &str, run_id: &str) -> Result<bool, StateError>;
    /// The workspace root of a project that is not deleted.
    fn live_project_root(&self, project_id: &str) -> Result<Option<String>, StateError>;
    /// The workspace root of a project that is neither deleted nor archived.
    fn open_project_root(&self, project_id: &str) -> Result<Option<String>, StateError>;
    /// Whether a launch still holds the thread's workspace for its worktree.
    fn workspace_held(&self, thread_id: &str) -> Result<bool, StateError>;
    /// Whether a checkpoint of the thread is still being captured.
    fn unsettled_checkpoint_capture(&self, thread_id: &str) -> Result<bool, StateError>;
    fn is_directory(&self, path: &str) -> Result<bool, StateError>;
    /// The sequence of the thread's latest event, zero before the first.
    fn latest_sequence(&self, thread_id: &str) -> Result<i64, StateError>;
    /// Whether the folder is inside a task folder.
    fn in_task_folder(&self, path: &str) -> Result<bool, StateError>;
    /// `isCheckpointRestoreIsolated`: whether restoring the thread's worktree
    /// would reach another thread's work.
    fn restore_isolation(
        &self,
        thread_id: &str,
        scope_cwd: &str,
    ) -> Result<crate::RestoreIsolation, StateError>;
    /// The stored files a deletion of this thread frees. `None` when the thread
    /// stored rendered pages, whose ids are not read yet.
    fn attachment_ids(&self, thread_id: &str) -> Result<Option<Vec<String>>, StateError>;
    /// Whether any effect of this command is still pending or running.
    /// The payload of the first `provider-turn.steer` effect sent for a message.
    fn first_steer(&self, thread_id: &str, message_id: &str) -> Result<Option<Value>, StateError>;

    /// The outbox rows of a command: `type`, `status`, `attemptCount` and
    /// `createdAt`.
    fn effects_of_command(&self, command_id: &str) -> Result<Vec<Value>, StateError>;
    /// The request of one effect.
    fn effect_request(&self, effect_id: &str) -> Result<Option<Value>, StateError>;

    fn command_has_unsettled_effect(&self, command_id: &str) -> Result<bool, StateError>;
    /// The newest rows of these runs a side chat's digest reads, newest
    /// first, older than `before` (an ordinal and id). `None` among the run
    /// ids stands for imported rows.
    fn turn_item_tail(
        &self,
        thread_id: &str,
        run_ids: &[Option<&str>],
        before: Option<(i64, &str)>,
        limit: usize,
    ) -> Result<Vec<Value>, StateError>;
    /// The source runs a fork shows, fixed when it was made.
    fn fork_source_run_ids(&self, thread_id: &str) -> Result<Vec<String>, StateError>;
    /// The turn items of these runs, compacted, ordered by ordinal and id.
    /// `None` among the ids stands for imported rows, and no ids at all for
    /// the whole thread.
    fn handoff_items(
        &self,
        thread_id: &str,
        run_ids: Option<&[Option<&str>]>,
        mode: crate::handoff::HistoryMode,
    ) -> Result<Vec<crate::handoff::HistoryItem>, StateError>;
}
