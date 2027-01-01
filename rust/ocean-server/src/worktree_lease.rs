//! `withWorkspaceLease` and `withWorkspaceLock`: removing a worktree,
//! recreating one, adding a repository, rewinding files and capturing
//! checkpoints exclude each other.
//!
//! A lease is taken before a folder lock, never after, and several folders are
//! locked in one sorted order. Neither is re-entrant.

use std::{
    collections::{BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, PoisonError},
};

use tokio::sync::{Mutex as Lease, OwnedMutexGuard};

/// Folders are few, so their leases are kept.
static LEASES: LazyLock<Table> = LazyLock::new(Table::default);
/// Node's `withWorkspaceLock`, held around each change to a folder's files or
/// snapshots.
static FOLDER_LOCKS: LazyLock<Table> = LazyLock::new(Table::default);
/// Held while a settle script runs in a folder. Only a rewind waits for it: a
/// turn must not.
static SCRIPTS: LazyLock<Table> = LazyLock::new(Table::default);

type Table = Mutex<HashMap<String, Arc<Lease<()>>>>;

/// The same folder under any spelling, also while it is removed.
fn canonical(path: &str) -> String {
    let mut existing = Path::new(path);
    let mut missing = Vec::new();
    let mut found = loop {
        if let Ok(real) = crate::path_safety::canonicalize_strip_verbatim(existing) {
            break real;
        }
        let (Some(parent), Some(name)) = (existing.parent(), existing.file_name()) else {
            break existing.to_path_buf();
        };
        missing.push(name);
        existing = parent;
    };
    found.extend(missing.into_iter().rev());
    let found = found.to_string_lossy().into_owned();
    if cfg!(windows) {
        found.to_lowercase()
    } else {
        found
    }
}

fn entry(table: &Table, key: String) -> Arc<Lease<()>> {
    Arc::clone(
        table
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(key)
            .or_default(),
    )
}

fn lease(path: &str) -> Arc<Lease<()>> {
    entry(&LEASES, canonical(path))
}

pub(crate) async fn hold(path: &str) -> OwnedMutexGuard<()> {
    lease(path).lock_owned().await
}

/// For the sweep, which runs on a thread of its own.
pub(crate) fn hold_blocking(path: &str) -> OwnedMutexGuard<()> {
    lease(path).blocking_lock_owned()
}

/// Taken before the folder's lease, never after.
pub(crate) async fn hold_script(path: &str) -> OwnedMutexGuard<()> {
    entry(&SCRIPTS, canonical(path)).lock_owned().await
}

/// For synchronous work on a thread of its own.
pub(crate) fn lock_cwd(path: &Path) -> OwnedMutexGuard<()> {
    entry(&FOLDER_LOCKS, canonical(&path.to_string_lossy())).blocking_lock_owned()
}

/// Several folders, each once, in sorted order so that two callers naming them
/// differently cannot wait for each other.
pub(crate) fn lock_cwds(paths: &[PathBuf]) -> Vec<OwnedMutexGuard<()>> {
    let keys: BTreeSet<String> = paths
        .iter()
        .map(|path| canonical(&path.to_string_lossy()))
        .collect();
    keys.into_iter()
        .map(|key| entry(&FOLDER_LOCKS, key).blocking_lock_owned())
        .collect()
}

/// How many hold or wait for a folder's lease and lock, for race tests.
#[cfg(test)]
pub(crate) fn users(path: &Path) -> (usize, usize) {
    let key = canonical(&path.to_string_lossy());
    // The table and this call each keep one reference.
    let count = |table: &Table| Arc::strong_count(&entry(table, key.clone())) - 2;
    (count(&LEASES), count(&FOLDER_LOCKS))
}

#[cfg(test)]
pub(crate) fn script_users(path: &Path) -> usize {
    Arc::strong_count(&entry(&SCRIPTS, canonical(&path.to_string_lossy()))) - 2
}
