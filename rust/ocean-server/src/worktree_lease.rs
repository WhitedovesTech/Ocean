//! `withWorkspaceLease`: removing a worktree, recreating one and starting work
//! in one exclude each other.

use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, LazyLock, Mutex, PoisonError},
};

use tokio::sync::{Mutex as Lease, OwnedMutexGuard};

/// Folders are few, so their leases are kept.
static LEASES: LazyLock<Mutex<HashMap<String, Arc<Lease<()>>>>> = LazyLock::new(Mutex::default);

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

fn lease(path: &str) -> Arc<Lease<()>> {
    Arc::clone(
        LEASES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(canonical(path))
            .or_default(),
    )
}

pub(crate) async fn hold(path: &str) -> OwnedMutexGuard<()> {
    lease(path).lock_owned().await
}

/// For the sweep, which runs on a thread of its own.
pub(crate) fn hold_blocking(path: &str) -> OwnedMutexGuard<()> {
    lease(path).blocking_lock_owned()
}
