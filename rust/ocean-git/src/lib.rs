#![forbid(unsafe_code)]

pub mod checkpoint;
pub mod cleanup;
pub mod hooks;
mod kept_ignored;
pub mod launch;
pub mod ops;
pub mod parse;
pub mod refs;
mod runner;
pub mod status;
mod status_fetch;
pub mod turn_diff;
mod win_path;
pub mod worktrees;

pub use checkpoint::{
    CaptureOptions, CaptureOutcome, RestoreOutcome, SavedIndex, capture_checkpoint,
    diff_checkpoints, index_locked, list_checkpoint_refs, populated_submodules,
    resolve_checkpoint_commit, restore_checkpoint, restore_checkpoint_with_excludes, save_index,
    validate_checkpoint_ref,
};
pub use ops::{
    add_worktree, branches, commit, diff, diff_numstat, git_common_dir, list_worktrees,
    remove_worktree, repo_toplevel, resolve_head_oid, stage, status, unstage,
};
pub use parse::{
    BranchInfo, CHECKPOINT_NEW_OBJECTS_MAX_BYTES, CHECKPOINT_REF_PREFIX, NumstatEntry, RepoStatus,
    StatusEntry, StatusEntryKind, WorktreeEntry, branch_name_from_head_ref,
    checkpoint_ref_for_scope,
};
pub use runner::{
    GitError, GitOutput, ProcessGitOptions, run_driver_command, run_git, run_process_git,
    run_process_git_with_options, set_ocean_home,
};
pub use status::{
    BranchChanges, GitStatusDetails, LocalStatusOptions, RemoteStatusDetails, StatusFileStat,
    WorkingTreeStatus, branch_list_state, github_address, github_repository, hosting_provider,
    non_repository_status, status_details_local, status_details_remote,
};
