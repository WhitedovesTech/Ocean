use std::{
    fmt,
    fs::OpenOptions,
    path::{Path, PathBuf},
    time::Duration,
};

use rusqlite::{Connection, ErrorCode};

pub const OWNER_LOCK_FILE_NAME: &str = "server-owner.sqlite";
const BUSY_TIMEOUT_MS: u64 = 250;

#[derive(Debug)]
pub enum OwnershipError {
    AlreadyOwned { state_dir: PathBuf },
    Io { path: PathBuf, message: String },
    Sqlite { path: PathBuf, message: String },
}

impl fmt::Display for OwnershipError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyOwned { state_dir } => write!(
                f,
                "Another server already owns {}. Stop that server or use a separate home directory. {} is the ownership lock; do not delete it while a server is running.",
                state_dir.display(),
                OWNER_LOCK_FILE_NAME
            ),
            Self::Io { path, message } => {
                write!(
                    f,
                    "Could not prepare ownership lock {}: {message}",
                    path.display()
                )
            }
            Self::Sqlite { path, message } => {
                write!(
                    f,
                    "Could not acquire ownership lock {}: {message}",
                    path.display()
                )
            }
        }
    }
}

impl std::error::Error for OwnershipError {}

/// Holds an exclusive SQLite transaction on `<state_dir>/server-owner.sqlite`
/// matching Node's `serverOwnership.ts`. The file is never unlinked; the OS
/// releases the lock automatically on drop or process termination.
pub struct OwnerLock {
    lock_path: PathBuf,
    _conn: Connection,
}

impl OwnerLock {
    pub fn acquire(state_dir: &Path) -> Result<Self, OwnershipError> {
        std::fs::create_dir_all(state_dir).map_err(|err| OwnershipError::Io {
            path: state_dir.to_path_buf(),
            message: err.to_string(),
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(state_dir, std::fs::Permissions::from_mode(0o700));
        }
        let lock_path = state_dir.join(OWNER_LOCK_FILE_NAME);
        if !lock_path.exists() {
            let mut options = OpenOptions::new();
            options.create(true).append(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            options
                .open(&lock_path)
                .map_err(|err| OwnershipError::Io {
                    path: lock_path.clone(),
                    message: err.to_string(),
                })?;
        }
        let conn = Connection::open(&lock_path)
            .map_err(|err| map_sqlite_err(&lock_path, state_dir, err))?;
        conn.busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS))
            .map_err(|err| map_sqlite_err(&lock_path, state_dir, err))?;
        conn.execute_batch("BEGIN EXCLUSIVE;")
            .map_err(|err| map_sqlite_err(&lock_path, state_dir, err))?;
        Ok(Self {
            lock_path,
            _conn: conn,
        })
    }

    pub fn path(&self) -> &Path {
        &self.lock_path
    }
}

pub fn is_busy_error(err: &rusqlite::Error) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(ffi, _)
            if ffi.code == ErrorCode::DatabaseBusy || ffi.code == ErrorCode::DatabaseLocked
    )
}

fn map_sqlite_err(path: &Path, state_dir: &Path, err: rusqlite::Error) -> OwnershipError {
    if is_busy_error(&err) {
        OwnershipError::AlreadyOwned {
            state_dir: state_dir.to_path_buf(),
        }
    } else {
        OwnershipError::Sqlite {
            path: path.to_path_buf(),
            message: err.to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{OWNER_LOCK_FILE_NAME, OwnerLock, OwnershipError};

    #[test]
    fn exclusive_lock_blocks_second_owner_and_releases_on_drop()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!(
            "ocean-owner-lock-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        let first = OwnerLock::acquire(&dir)?;
        assert_eq!(
            first.path().file_name().and_then(|s| s.to_str()),
            Some(OWNER_LOCK_FILE_NAME)
        );
        let second = OwnerLock::acquire(&dir);
        assert!(matches!(second, Err(OwnershipError::AlreadyOwned { .. })));

        // Releasing the first lock lets the next owner acquire it immediately.
        drop(first);
        let third = OwnerLock::acquire(&dir)?;
        drop(third);
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
