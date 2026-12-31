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

/// Node's staleness of an update lock, work lease, and install marker.
pub(super) const UPDATE_STALE: Duration = Duration::from_secs(60);
const INSTALLING_STALE: Duration = Duration::from_secs(20);
const WORK_LEASE_PREFIX: &str = "work-";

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
    // Windows opens a folder only with backup semantics; Unix rejects write(true) with EISDIR.
    #[cfg(windows)]
    {
        open.write(true);
        std::os::windows::fs::OpenOptionsExt::custom_flags(&mut open, 0x0200_0000);
    }
    #[cfg(not(windows))]
    open.read(true);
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

fn fresh_or_busy(folder: &Path, stale: Duration) -> bool {
    match fs::metadata(folder).and_then(|info| info.modified()) {
        Ok(written) => SystemTime::now()
            .duration_since(written)
            .is_ok_and(|age| age < stale),
        Err(error) if error.kind() == ErrorKind::NotFound => false,
        Err(_) => true,
    }
}

/// Non-blocking cross-server update lock for automatic updates. Returns
/// `Err(())` when another server currently holds the lock, `Ok(None)` when the
/// lock directory cannot be used.
pub(super) fn try_update_lock(lock_key: &str) -> Result<Option<Held>, ()> {
    let file = directory().join(hash(lock_key));
    match take(&file, UPDATE_STALE) {
        Ok(held) => Ok(Some(held)),
        Err(Refused::Taken) => Err(()),
        Err(Refused::Failed(error)) => {
            eprintln!("could not lock the provider update across servers: {error}");
            Ok(None)
        }
    }
}

/// Whether any server on this machine holds a live `work-*` lease inside
/// `directory`. A missing directory means idle; unreadable state fails closed.
pub(super) fn machine_has_work_in(directory: &Path) -> bool {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return false,
        Err(_) => return true,
    };
    for entry in entries {
        let Ok(entry) = entry else {
            return true;
        };
        let Some(name) = entry.file_name().to_str().map(String::from) else {
            continue;
        };
        if !name.starts_with(WORK_LEASE_PREFIX) {
            continue;
        }
        let stem = name.strip_suffix(".lock").unwrap_or(&name);
        if fresh_or_busy(&folder(&directory.join(stem)), UPDATE_STALE) {
            return true;
        }
    }
    false
}

pub(super) fn machine_has_work() -> bool {
    machine_has_work_in(&directory())
}

/// Publishes active provider work inside `directory` so other Ocean servers on
/// this machine defer automatic updates.
pub(super) fn work_lease_in(directory: &Path) -> Option<Held> {
    let name = format!(
        "{WORK_LEASE_PREFIX}{}",
        ocean_providers::live::random_uuid()
    );
    take(&directory.join(name), UPDATE_STALE).ok()
}

pub(super) fn work_lease() -> Option<Held> {
    work_lease_in(&directory())
}

fn marker_in(directory: &Path, driver: &str, location: &str) -> PathBuf {
    directory.join(format!("installing-{}-{}", hash(driver), hash(location)))
}

fn marker(driver: &str, location: &str) -> PathBuf {
    marker_in(&directory(), driver, location)
}

/// Tells other servers this installation is being replaced.
pub(super) fn mark_installing(driver: &str, location: &str) -> Option<Held> {
    take(&marker(driver, location), INSTALLING_STALE).ok()
}

fn any_installing_in(directory: &Path, driver: &str, location: Option<&str>) -> bool {
    if let Some(location) = location {
        return fresh(
            &folder(&marker_in(directory, driver, location)),
            INSTALLING_STALE,
        ) == Some(true);
    }
    let prefix = format!("installing-{}-", hash(driver));
    let Ok(entries) = fs::read_dir(directory) else {
        return false;
    };
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(String::from) else {
            continue;
        };
        if !name.starts_with(&prefix) {
            continue;
        }
        let stem = name.strip_suffix(".lock").unwrap_or(&name);
        if fresh(&folder(&directory.join(stem)), INSTALLING_STALE) == Some(true) {
            return true;
        }
    }
    false
}

/// Waits while another server holds an active `installing-*` marker for `driver`.
pub(crate) async fn wait_while_installing(driver: &str, location: Option<&str>) {
    let dir = directory();
    while any_installing_in(&dir, driver, location) {
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ocean-auto-update-machine-{label}-{}",
            ocean_providers::live::random_uuid()
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn set_folder_modified(folder: &Path, time: SystemTime) {
        let mut open = fs::OpenOptions::new();
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            open.access_mode(0x0100).custom_flags(0x0200_0000);
        }
        #[cfg(not(windows))]
        open.read(true);
        open.open(folder).unwrap().set_modified(time).unwrap();
    }

    #[tokio::test]
    async fn work_lease_tracks_live_and_stale_entries() {
        let dir = temp_dir("lease");
        assert!(!machine_has_work_in(&dir));

        let lease = work_lease_in(&dir).expect("lease should be created");
        assert!(machine_has_work_in(&dir));
        drop(lease);
        assert!(!machine_has_work_in(&dir));

        let stale_dir = dir.join("work-stale.lock");
        fs::create_dir_all(&stale_dir).unwrap();
        set_folder_modified(&stale_dir, SystemTime::now() - Duration::from_secs(120));
        assert!(!machine_has_work_in(&dir));

        let fresh_dir = dir.join("work-fresh.lock");
        fs::create_dir_all(&fresh_dir).unwrap();
        assert!(machine_has_work_in(&dir));

        // A non-.lock stray file with no matching .lock folder is ignored.
        fs::remove_dir(&fresh_dir).unwrap();
        fs::write(dir.join("work-stray"), b"").unwrap();
        assert!(!machine_has_work_in(&dir));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn touch_refreshes_lock_folder_mtime() {
        let dir = temp_dir("touch");
        fs::create_dir_all(&dir).unwrap();
        set_folder_modified(&dir, SystemTime::now() - Duration::from_secs(120));
        assert_eq!(fresh(&dir, UPDATE_STALE), Some(false));
        touch(&dir);
        let refreshed = fresh(&dir, UPDATE_STALE);
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(refreshed, Some(true), "touch() must refresh folder mtime");
    }

    #[tokio::test]
    async fn installing_marker_detects_live_and_stale_entries() {
        let dir = temp_dir("installing");
        assert!(!any_installing_in(&dir, "codex", None));

        let held = take(&marker_in(&dir, "codex", "/bin/codex"), INSTALLING_STALE)
            .ok()
            .expect("marker should be acquired");
        assert!(any_installing_in(&dir, "codex", None));
        assert!(any_installing_in(&dir, "codex", Some("/bin/codex")));
        assert!(!any_installing_in(&dir, "codex", Some("/other/codex")));
        assert!(!any_installing_in(&dir, "claudeAgent", None));
        drop(held);
        assert!(!any_installing_in(&dir, "codex", None));

        let stale = folder(&marker_in(&dir, "codex", "/bin/codex"));
        fs::create_dir_all(&stale).unwrap();
        set_folder_modified(&stale, SystemTime::now() - Duration::from_secs(60));
        assert!(!any_installing_in(&dir, "codex", None));

        let _ = fs::remove_dir_all(&dir);
    }
}
