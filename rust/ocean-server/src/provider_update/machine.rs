//! Locks between the servers on this machine, in the folder and format Node's
//! `proper-lockfile` uses: a lock of `file` is the folder `file.lock`, held
//! while its write time stays fresh.

use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use sha2::{Digest as _, Sha256};
use tokio::task::AbortHandle;

/// Node's staleness of an update lock and of an install marker.
pub(super) const UPDATE_STALE: Duration = Duration::from_secs(60);
const INSTALLING_STALE: Duration = Duration::from_secs(20);

pub(super) fn directory() -> PathBuf {
    std::env::temp_dir().join("ocean-provider-updates")
}

fn hash(value: &str) -> String {
    Sha256::digest(value.as_bytes())
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn folder(file: &Path) -> PathBuf {
    let mut name = file.as_os_str().to_os_string();
    name.push(".lock");
    PathBuf::from(name)
}

fn fresh(folder: &Path, stale: Duration) -> Option<bool> {
    let written = fs::metadata(folder).and_then(|info| info.modified()).ok()?;
    Some(
        SystemTime::now()
            .duration_since(written)
            .is_ok_and(|age| age < stale),
    )
}

fn touch(folder: &Path) {
    let mut open = fs::OpenOptions::new();
    open.write(true);
    // Windows opens a folder only with backup semantics.
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::custom_flags(&mut open, 0x0200_0000);
    if let Ok(handle) = open.open(folder) {
        let _ = handle.set_modified(SystemTime::now());
    }
}

/// A held lock; dropped, it is given up.
pub(super) struct Held {
    folder: PathBuf,
    keeper: AbortHandle,
}

impl Drop for Held {
    fn drop(&mut self) {
        self.keeper.abort();
        let _ = fs::remove_dir(&self.folder);
    }
}

enum Refused {
    Taken,
    Failed(String),
}

fn take(file: &Path, stale: Duration) -> Result<Held, Refused> {
    let failed = |error: std::io::Error| Refused::Failed(error.to_string());
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent).map_err(failed)?;
    }
    let folder = folder(file);
    if let Err(error) = fs::create_dir(&folder) {
        if error.kind() != ErrorKind::AlreadyExists {
            return Err(failed(error));
        }
        // Left by a server that died.
        if fresh(&folder, stale) == Some(true) {
            return Err(Refused::Taken);
        }
        let _ = fs::remove_dir(&folder);
        fs::create_dir(&folder).map_err(|_| Refused::Taken)?;
    }
    let kept = folder.clone();
    let keeper = tokio::spawn(async move {
        loop {
            tokio::time::sleep(stale / 4).await;
            touch(&kept);
        }
    })
    .abort_handle();
    Ok(Held { folder, keeper })
}

/// Waits while another server updates the installation. Without a usable lock
/// folder the update runs anyway.
pub(super) async fn update_lock(lock_key: &str) -> Option<Held> {
    let file = directory().join(hash(lock_key));
    loop {
        match take(&file, UPDATE_STALE) {
            Ok(held) => return Some(held),
            Err(Refused::Taken) => tokio::time::sleep(Duration::from_secs(1)).await,
            Err(Refused::Failed(error)) => {
                eprintln!("could not lock the provider update across servers: {error}");
                return None;
            }
        }
    }
}

fn marker(driver: &str, location: &str) -> PathBuf {
    directory().join(format!("installing-{}-{}", hash(driver), hash(location)))
}

/// Tells other servers this installation is being replaced. This server does
/// not yet wait for their markers before a launch.
pub(super) fn mark_installing(driver: &str, location: &str) -> Option<Held> {
    take(&marker(driver, location), INSTALLING_STALE).ok()
}
