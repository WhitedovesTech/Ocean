//! Node's secret files (`secrets/<name>.bin`, `auth/ServerSecretStore.ts`),
//! for the credentials it saves outside `settings.json`.

use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

use crate::state::AppState;

fn path(state_dir: &Path, name: &str) -> io::Result<PathBuf> {
    // Some names carry text from outside; a separator would leave the folder.
    if name.is_empty() || name.contains(['/', '\\', '\0', ':']) {
        return Err(io::Error::other("refused secret name"));
    }
    Ok(state_dir.join("secrets").join(format!("{name}.bin")))
}

fn folder(state: &AppState) -> io::Result<PathBuf> {
    state
        .settings
        .state_dir()
        .ok_or_else(|| io::Error::other("no state folder"))
}

pub(crate) fn get(state: &AppState, name: &str) -> io::Result<Option<Vec<u8>>> {
    read(&folder(state)?, name)
}

pub(crate) fn remove(state: &AppState, name: &str) -> io::Result<()> {
    delete(&folder(state)?, name)
}

pub(crate) fn set(state: &AppState, name: &str, value: &[u8]) -> io::Result<()> {
    write(&folder(state)?, name, value)
}

/// `None` when nothing is stored under `name`. A link is never followed.
pub(crate) fn read(state_dir: &Path, name: &str) -> io::Result<Option<Vec<u8>>> {
    let path = path(state_dir, name)?;
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_file() => fs::read(path).map(Some),
        Ok(_) => Err(io::Error::other("secret is not a file")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub(crate) fn delete(state_dir: &Path, name: &str) -> io::Result<()> {
    match fs::remove_file(path(state_dir, name)?) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Replaces a secret in one step, so it is never partly written.
pub(crate) fn write(state_dir: &Path, name: &str, value: &[u8]) -> io::Result<()> {
    let path = path(state_dir, name)?;
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder)?;
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(folder, fs::Permissions::from_mode(0o700))?;
        }
    }
    let temporary = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    #[cfg(windows)]
    let mut file = ocean_windows::create_protected_file(&temporary)?;
    #[cfg(not(windows))]
    let mut file = {
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)?
    };
    let written = file.write_all(value).and_then(|()| file.sync_all());
    drop(file);
    let moved = written.and_then(|()| fs::rename(&temporary, &path));
    if moved.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    moved
}
