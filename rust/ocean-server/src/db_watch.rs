use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime},
};

use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::watch;

#[cfg(windows)]
const WAL_STAT_INTERVAL: Duration = Duration::from_millis(200);

type FileStamp = Option<(u64, Option<SystemTime>)>;
type DbStamp = (FileStamp, FileStamp);

struct StatThreadGuard {
    stop: Arc<(Mutex<bool>, Condvar)>,
}

impl Drop for StatThreadGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.stop;
        if let Ok(mut stopped) = lock.lock() {
            *stopped = true;
            cvar.notify_all();
        }
    }
}

/// Watches the SQLite database file and its `-wal` sibling through OS notifications
/// so idle shell and thread streams execute zero SQLite queries.
#[derive(Clone)]
pub struct DbWatcher {
    tx: Arc<watch::Sender<u64>>,
    _watcher: Option<Arc<RecommendedWatcher>>,
    _stat_guard: Option<Arc<StatThreadGuard>>,
}

impl DbWatcher {
    pub fn start(db_path: &Path) -> Result<Self, notify::Error> {
        let (tx, _rx) = watch::channel(0u64);
        let tx = Arc::new(tx);
        let version = Arc::new(AtomicU64::new(0));

        let parent = db_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let Some(base_name) = db_path.file_name() else {
            return Ok(Self {
                tx,
                _watcher: None,
                _stat_guard: None,
            });
        };
        let db_name: OsString = base_name.to_os_string();
        let mut wal_name = db_name.clone();
        wal_name.push("-wal");
        let db_file = db_path.to_path_buf();
        let wal_file = parent.join(&wal_name);
        let last_stamp = Arc::new(Mutex::new(read_db_stamp(&db_file, &wal_file)));

        let tx_cb = tx.clone();
        let version_cb = version.clone();
        let stamp_cb = last_stamp.clone();
        let db_cb = db_file.clone();
        let wal_cb = wal_file.clone();
        let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
            let should_notify = match res {
                Ok(event) => is_relevant_event(&event, &db_name, &wal_name),
                Err(_) => true,
            };
            if should_notify {
                if let Ok(mut guard) = stamp_cb.lock() {
                    *guard = read_db_stamp(&db_cb, &wal_cb);
                }
                emit_version(&tx_cb, &version_cb);
            }
        })?;
        watcher.watch(parent, RecursiveMode::NonRecursive)?;

        let stat_guard =
            start_windows_wal_stat_watcher(db_file, wal_file, last_stamp, tx.clone(), version);

        Ok(Self {
            tx,
            _watcher: Some(Arc::new(watcher)),
            _stat_guard: stat_guard.map(Arc::new),
        })
    }

    pub fn disabled() -> Self {
        let (tx, _rx) = watch::channel(0u64);
        Self {
            tx: Arc::new(tx),
            _watcher: None,
            _stat_guard: None,
        }
    }

    pub fn is_active(&self) -> bool {
        self._watcher.is_some()
    }

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.tx.subscribe()
    }
}

fn emit_version(tx: &watch::Sender<u64>, version: &AtomicU64) {
    let next = version.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
    let _ = tx.send(next);
}

fn read_file_stamp(path: &Path) -> FileStamp {
    // On Windows, opening the file queries the live FCB via GetFileInformationByHandle;
    // GetFileAttributesEx (std::fs::metadata) can return stale cached -wal sizes.
    #[cfg(windows)]
    let meta = std::fs::File::open(path).and_then(|f| f.metadata()).ok()?;
    #[cfg(not(windows))]
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.len(), meta.modified().ok()))
}

fn read_db_stamp(db_path: &Path, wal_path: &Path) -> DbStamp {
    (read_file_stamp(db_path), read_file_stamp(wal_path))
}

#[cfg(windows)]
fn start_windows_wal_stat_watcher(
    db_path: PathBuf,
    wal_path: PathBuf,
    last_stamp: Arc<Mutex<DbStamp>>,
    tx: Arc<watch::Sender<u64>>,
    version: Arc<AtomicU64>,
) -> Option<StatThreadGuard> {
    // NTFS can defer ReadDirectoryChangesW events for writes to an existing -wal file
    // while readers keep handles open; stat metadata updates immediately with no SQL queries.
    let stop = Arc::new((Mutex::new(false), Condvar::new()));
    let stop_thread = stop.clone();
    std::thread::Builder::new()
        .name("ocean-db-wal-stat".to_string())
        .spawn(move || {
            let (lock, cvar) = &*stop_thread;
            let Ok(mut stopped) = lock.lock() else {
                return;
            };
            while !*stopped {
                let wait = cvar.wait_timeout(stopped, WAL_STAT_INTERVAL);
                let Ok((guard, _)) = wait else {
                    return;
                };
                stopped = guard;
                if *stopped {
                    return;
                }
                if tx.receiver_count() == 0 {
                    continue;
                }
                let next_stamp = read_db_stamp(&db_path, &wal_path);
                let changed = match last_stamp.lock() {
                    Ok(mut current) => {
                        if *current != next_stamp {
                            *current = next_stamp;
                            true
                        } else {
                            false
                        }
                    }
                    Err(_) => false,
                };
                if changed {
                    emit_version(&tx, &version);
                }
            }
        })
        .ok()?;
    Some(StatThreadGuard { stop })
}

#[cfg(not(windows))]
fn start_windows_wal_stat_watcher(
    _db_path: PathBuf,
    _wal_path: PathBuf,
    _last_stamp: Arc<Mutex<DbStamp>>,
    _tx: Arc<watch::Sender<u64>>,
    _version: Arc<AtomicU64>,
) -> Option<StatThreadGuard> {
    None
}

fn is_relevant_event(event: &Event, db_name: &OsString, wal_name: &OsString) -> bool {
    if event.need_rescan() {
        return true;
    }
    if matches!(event.kind, EventKind::Access(_)) {
        return false;
    }
    event.paths.iter().any(|path| {
        let Some(name) = path.file_name() else {
            return false;
        };
        name == db_name.as_os_str() || name == wal_name.as_os_str()
    })
}

#[cfg(test)]
mod tests {
    use std::{fs::OpenOptions, io::Write, time::Duration};

    use super::DbWatcher;

    #[tokio::test]
    async fn detects_append_to_existing_wal_file_while_reader_holds_handle()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!(
            "ocean-db-watch-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir)?;
        let db_path = dir.join("statev2.sqlite");
        let wal_path = dir.join("statev2.sqlite-wal");
        std::fs::write(&db_path, b"db")?;
        std::fs::write(&wal_path, b"wal0")?;

        let _reader = OpenOptions::new().read(true).open(&wal_path)?;
        let watcher = DbWatcher::start(&db_path)?;
        let mut rx = watcher.subscribe();
        let _ = rx.borrow_and_update();

        let mut writer = OpenOptions::new().append(true).open(&wal_path)?;
        writer.write_all(b"-append")?;
        writer.flush()?;
        drop(writer);

        let notified = tokio::time::timeout(Duration::from_secs(2), rx.changed()).await;
        drop(_reader);
        drop(watcher);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            notified.is_ok(),
            "expected watcher notification for WAL append"
        );
        Ok(())
    }
}
