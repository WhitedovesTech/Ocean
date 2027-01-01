//! Holds new work on a provider back while its program is replaced.

use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex, PoisonError},
};

use tokio::sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock};

/// Instances are few and configured, so their gates are kept.
static GATES: LazyLock<Mutex<HashMap<String, Arc<RwLock<()>>>>> = LazyLock::new(Mutex::default);

fn gate(instance_id: &str) -> Arc<RwLock<()>> {
    Arc::clone(
        GATES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(instance_id.to_string())
            .or_default(),
    )
}

/// Held while a session opens or a one-off job runs. Waits for an update of the
/// instance that is running or waiting.
pub(crate) async fn enter(instance_id: &str) -> OwnedRwLockReadGuard<()> {
    // The lock is fair: a waiting update goes ahead of later work.
    gate(instance_id).read_owned().await
}

/// Held by an update once the instances' work in flight has ended.
pub(super) async fn hold(instance_ids: &[String]) -> Vec<OwnedRwLockWriteGuard<()>> {
    let mut sorted = instance_ids.to_vec();
    // A stable order keeps two updates that share instances apart.
    sorted.sort();
    sorted.dedup();
    let mut held = Vec::new();
    for id in sorted {
        held.push(gate(&id).write_owned().await);
    }
    held
}

/// Acquires all instance gates without waiting, for automatic updates that drop
/// immediately when a session starts.
pub(super) fn try_hold(instance_ids: &[String]) -> Option<Vec<OwnedRwLockWriteGuard<()>>> {
    let mut sorted = instance_ids.to_vec();
    sorted.sort();
    sorted.dedup();
    let mut held = Vec::with_capacity(sorted.len());
    for id in sorted {
        held.push(gate(&id).try_write_owned().ok()?);
    }
    Some(held)
}
