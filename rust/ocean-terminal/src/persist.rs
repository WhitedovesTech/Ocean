//! Terminal history on disk, under Node's file names. Output is written a
//! quarter of a second after it arrives by a thread that exists only while
//! something is waiting to be written.

use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    thread,
    time::Duration,
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use sha2::{Digest, Sha256};

use crate::history::BoundedTerminalHistory;

const DEBOUNCE: Duration = Duration::from_millis(250);
const MAX_FILE_NAME_BYTES: usize = 143;
const DEFAULT_TERMINAL_ID: &str = "term-1";

type Key = (String, String);

enum Pending {
    Append(String),
    Rewrite(String),
}

#[derive(Default)]
struct Queue {
    pending: HashMap<Key, Pending>,
    /// Bytes this run knows a file holds.
    sizes: HashMap<Key, usize>,
    /// Keys whose file is stale or unknown, so the next write replaces it.
    stale: HashSet<Key>,
    writing: bool,
}

struct Shared {
    directory: PathBuf,
    byte_limit: usize,
    queue: Mutex<Queue>,
}

pub(crate) struct Persistence {
    shared: Option<Arc<Shared>>,
}

fn file_name(thread_id: &str, terminal_id: &str) -> String {
    let join = |thread: String, terminal: Option<String>| match terminal {
        Some(terminal) => format!("{thread}_{terminal}.log"),
        None => format!("{thread}.log"),
    };
    let encoded = join(
        format!("terminal_{}", URL_SAFE_NO_PAD.encode(thread_id)),
        (terminal_id != DEFAULT_TERMINAL_ID).then(|| URL_SAFE_NO_PAD.encode(terminal_id)),
    );
    if encoded.len() <= MAX_FILE_NAME_BYTES {
        return encoded;
    }
    let hash = |value: &str| URL_SAFE_NO_PAD.encode(Sha256::digest(value.as_bytes()));
    join(
        format!("terminal_sha256.{}", hash(thread_id)),
        (terminal_id != DEFAULT_TERMINAL_ID).then(|| hash(terminal_id)),
    )
}

/// The names every history file of a thread starts with.
fn thread_parts(thread_id: &str) -> [String; 2] {
    [
        format!("terminal_{}", URL_SAFE_NO_PAD.encode(thread_id)),
        format!(
            "terminal_sha256.{}",
            URL_SAFE_NO_PAD.encode(Sha256::digest(thread_id.as_bytes()))
        ),
    ]
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn path(&self, key: &Key) -> PathBuf {
        self.directory.join(file_name(&key.0, &key.1))
    }

    /// Writes one key's waiting output. Called with the queue locked, so two
    /// writers never touch one file at once.
    fn write(&self, queue: &mut Queue, key: &Key) {
        let Some(pending) = queue.pending.remove(key) else {
            return;
        };
        let path = self.path(key);
        let result = match &pending {
            Pending::Append(text) => {
                open_private_append(&path).and_then(|mut file| file.write_all(text.as_bytes()))
            }
            Pending::Rewrite(text) => replace(&path, text),
        };
        match (result, pending) {
            (Ok(()), Pending::Append(text)) => {
                *queue.sizes.entry(key.clone()).or_default() += text.len();
            }
            (Ok(()), Pending::Rewrite(text)) => {
                queue.sizes.insert(key.clone(), text.len());
                queue.stale.remove(key);
            }
            // The file is unknown now; the next output replaces it whole.
            (Err(error), _) => {
                eprintln!("warning: failed to save terminal history: {error}");
                queue.stale.insert(key.clone());
            }
        }
    }
}

fn open_private_append(path: &Path) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.append(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

fn replace(path: &Path, text: &str) -> io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let stem = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("terminal");
    let pid = std::process::id();
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let (temp, mut file) = loop {
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let candidate = parent.join(format!("{stem}.{pid}.{id}.tmp"));
        match options.open(&candidate) {
            Ok(file) => break (candidate, file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    };
    if let Err(error) = file.write_all(text.as_bytes()).and_then(|()| file.flush()) {
        drop(file);
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    drop(file);
    if let Err(error) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    Ok(())
}

impl Persistence {
    pub(crate) fn new(directory: Option<PathBuf>, byte_limit: usize) -> Self {
        let shared = directory.and_then(|directory| {
            if let Err(error) = fs::create_dir_all(&directory) {
                eprintln!("warning: terminal history is not saved: {error}");
                return None;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Err(error) =
                    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))
                {
                    eprintln!("warning: could not restrict terminal history directory: {error}");
                }
            }
            Some(Arc::new(Shared {
                directory,
                byte_limit,
                queue: Mutex::new(Queue::default()),
            }))
        });
        Self { shared }
    }

    pub(crate) fn append(
        &self,
        key: &(String, String),
        text: &str,
        history: &BoundedTerminalHistory,
    ) {
        let Some(shared) = &self.shared else {
            return;
        };
        let mut queue = shared.lock();
        let size = queue.sizes.get(key).copied();
        let waiting = match queue.pending.get(key) {
            Some(Pending::Append(waiting)) => waiting.len(),
            _ => 0,
        };
        // Appends until the file is twice the history it stands for.
        let rewrite = queue.stale.contains(key)
            || size.is_none()
            || size.unwrap_or(0) + waiting + text.len() > shared.byte_limit.saturating_mul(2);
        match queue.pending.get_mut(key) {
            Some(Pending::Rewrite(waiting)) => *waiting = history.text(),
            Some(Pending::Append(waiting)) if !rewrite => waiting.push_str(text),
            _ => {
                let next = if rewrite {
                    Pending::Rewrite(history.text())
                } else {
                    Pending::Append(text.to_string())
                };
                queue.pending.insert(key.clone(), next);
            }
        }
        start(shared, &mut queue);
    }

    pub(crate) fn rewrite(&self, key: &(String, String), text: String) {
        let Some(shared) = &self.shared else {
            return;
        };
        let mut queue = shared.lock();
        queue.pending.insert(key.clone(), Pending::Rewrite(text));
        shared.write(&mut queue, key);
    }

    /// Writes what is waiting for a key now.
    pub(crate) fn flush(&self, key: &(String, String), history: &BoundedTerminalHistory) {
        let Some(shared) = &self.shared else {
            return;
        };
        let mut queue = shared.lock();
        if queue.pending.contains_key(key) || queue.stale.contains(key) {
            queue
                .pending
                .insert(key.clone(), Pending::Rewrite(history.text()));
        }
        shared.write(&mut queue, key);
    }

    pub(crate) fn forget(&self, key: &(String, String)) {
        if let Some(shared) = &self.shared {
            let mut queue = shared.lock();
            queue.sizes.remove(key);
            queue.stale.remove(key);
        }
    }

    pub(crate) fn drain(&self) {
        if let Some(shared) = &self.shared {
            let mut queue = shared.lock();
            let keys: Vec<Key> = queue.pending.keys().cloned().collect();
            for key in keys {
                shared.write(&mut queue, &key);
            }
        }
    }

    /// The end of a key's saved history; empty when there is none.
    pub(crate) fn read(&self, key: &(String, String)) -> Result<String, ()> {
        let Some(shared) = &self.shared else {
            return Ok(String::new());
        };
        shared.write(&mut shared.lock(), key);
        let mut file = match fs::File::open(shared.path(key)) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(String::new()),
            Err(_) => return Err(()),
        };
        let length = file.metadata().map_err(|_| ())?.len();
        let keep = shared.byte_limit as u64;
        if length > keep {
            file.seek(SeekFrom::Start(length - keep)).map_err(|_| ())?;
        }
        let mut bytes = Vec::new();
        file.take(keep).read_to_end(&mut bytes).map_err(|_| ())?;
        // A cut can start inside a character.
        let start = bytes
            .iter()
            .position(|byte| byte & 0b1100_0000 != 0b1000_0000)
            .unwrap_or(bytes.len());
        Ok(String::from_utf8_lossy(&bytes[start..]).into_owned())
    }

    pub(crate) fn delete(&self, key: &(String, String)) {
        if let Some(shared) = &self.shared {
            let mut queue = shared.lock();
            queue.pending.remove(key);
            queue.sizes.remove(key);
            queue.stale.remove(key);
            remove(&shared.path(key));
        }
    }

    pub(crate) fn delete_thread(&self, thread_id: &str) {
        let Some(shared) = &self.shared else {
            return;
        };
        let mut queue = shared.lock();
        queue.pending.retain(|key, _| key.0 != thread_id);
        queue.sizes.retain(|key, _| key.0 != thread_id);
        queue.stale.retain(|key| key.0 != thread_id);
        let parts = thread_parts(thread_id);
        let Ok(entries) = fs::read_dir(&shared.directory) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if parts
                .iter()
                .any(|part| name == format!("{part}.log") || name.starts_with(&format!("{part}_")))
            {
                remove(&entry.path());
            }
        }
    }
}

fn remove(path: &Path) {
    if let Err(error) = fs::remove_file(path)
        && error.kind() != io::ErrorKind::NotFound
    {
        eprintln!("warning: failed to delete terminal history: {error}");
    }
}

fn start(shared: &Arc<Shared>, queue: &mut Queue) {
    if queue.writing {
        return;
    }
    let shared = shared.clone();
    queue.writing = thread::Builder::new()
        .name("ocean-pty-history".into())
        .spawn(move || {
            loop {
                thread::sleep(DEBOUNCE);
                let mut queue = shared.lock();
                let keys: Vec<Key> = queue.pending.keys().cloned().collect();
                if keys.is_empty() {
                    queue.writing = false;
                    return;
                }
                for key in keys {
                    shared.write(&mut queue, &key);
                }
            }
        })
        .is_ok();
}
