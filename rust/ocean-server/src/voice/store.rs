//! Local speech model files, as `SpeechModelStore.ts`: pinned downloads that
//! resume, verification by SHA-256, and copies already on the machine linked in.

use std::{
    collections::HashMap,
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::UNIX_EPOCH,
};

use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::cloud;

const DOWNLOAD_ATTEMPTS: u32 = 3;
const LINK_SEARCH_DEPTH: usize = 5;
const LINK_SEARCH_ENTRIES: usize = 5_000;

#[derive(Debug, Clone, Deserialize)]
pub struct Version {
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Model {
    pub id: String,
    pub revision: String,
    pub name: String,
    pub description: String,
    pub filename: String,
    pub size: u64,
    pub sha256: String,
    pub languages: Vec<String>,
    pub benchmark: Value,
    pub recommended: bool,
    pub supports_streaming: bool,
    pub supports_language_detection: bool,
    pub supports_translation: bool,
    /// Files earlier catalogs installed under this id; they stay usable.
    #[serde(default)]
    pub superseded: Vec<Version>,
}

#[derive(Deserialize)]
struct Catalog {
    models: Vec<Model>,
}

/// The catalog the Node server ships.
pub static MODELS: LazyLock<Vec<Model>> = LazyLock::new(|| {
    let raw = include_str!("../../../../apps/server/src/speech/catalog.json");
    let mut models = serde_json::from_str::<Catalog>(raw)
        .map(|catalog| catalog.models)
        .unwrap_or_default();
    for model in &mut models {
        if model.id == "handy-computer/whisper-large-v3-turbo-gguf" {
            model.superseded = vec![Version {
                size: 886_381_760,
                sha256: "b2e30cc286bc9f3aba4db9099fc7403543497c05ce7100d0d83091ddfd25a183".into(),
            }];
        }
    }
    models
});

/// The voice-activity model that drops silence, fetched with the first model.
pub static SILERO_VAD: LazyLock<Model> = LazyLock::new(|| Model {
    id: "handy-computer/silero-vad-v6.2-gguf".into(),
    revision: "97bbd75179f535e4708bccdf61e9278b8b60dfc7".into(),
    name: String::new(),
    description: String::new(),
    filename: "silero-vad-v6.2-F32.gguf".into(),
    size: 1_241_056,
    sha256: "0d871a800c420fdd5d1b17a3aea4296d1c39608f0ff4a9295eb76457eb1c88e6".into(),
    languages: Vec::new(),
    benchmark: Value::Null,
    recommended: false,
    supports_streaming: false,
    supports_language_detection: false,
    supports_translation: false,
    superseded: Vec::new(),
});

impl Model {
    /// The file version with this size: the current one or a superseded one.
    fn version_sha(&self, size: u64) -> Option<&str> {
        if size == self.size {
            return Some(&self.sha256);
        }
        self.superseded
            .iter()
            .find(|version| version.size == size)
            .map(|version| version.sha256.as_str())
    }

    fn file_name(&self) -> &str {
        self.filename.rsplit('/').next().unwrap_or(&self.filename)
    }
}

/// Why a download failed, kept to what may be told to a user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadError {
    Status(u16),
    Range,
    Size,
    Verification,
    Unreachable,
    Interrupted,
    DiskFull,
    ReadOnly,
    Denied,
    Other,
}

impl DownloadError {
    pub fn detail(self) -> Option<String> {
        Some(match self {
            Self::Status(status) => {
                format!("The model download server answered with HTTP {status}.")
            }
            Self::Verification => {
                "The downloaded model failed integrity verification. Try downloading it again."
                    .into()
            }
            Self::Range | Self::Size => {
                "The model download returned unexpected data. Try downloading it again.".into()
            }
            Self::Unreachable => {
                "Could not reach the model download server. Check this environment's connection and try again.".into()
            }
            Self::Interrupted => {
                "The model download connection was interrupted. Try downloading it again.".into()
            }
            Self::DiskFull => "Not enough disk space on this environment to save the model.".into(),
            Self::ReadOnly => "The model directory on this environment is read-only.".into(),
            Self::Denied => "This environment does not have permission to write the model file.".into(),
            Self::Other => return None,
        })
    }

    /// Whether the partial file holds bytes that cannot be trusted.
    fn discards(self) -> bool {
        matches!(self, Self::Range | Self::Size | Self::Verification)
    }
}

impl From<io::Error> for DownloadError {
    fn from(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::StorageFull => Self::DiskFull,
            io::ErrorKind::ReadOnlyFilesystem => Self::ReadOnly,
            io::ErrorKind::PermissionDenied => Self::Denied,
            _ => Self::Other,
        }
    }
}

#[derive(Default)]
pub struct Progress {
    pub downloaded: AtomicU64,
    pub verifying: AtomicBool,
}

#[derive(Clone)]
pub struct Store {
    pub directory: PathBuf,
    home: PathBuf,
    /// Files whose digest failed, by identity, so status stops calling them ready.
    corrupt: Arc<Mutex<HashMap<PathBuf, String>>>,
}

fn digest_matches(sha256: &str, file: &Path) -> bool {
    let Ok(mut file) = fs::File::open(file) else {
        return false;
    };
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 1 << 20];
    loop {
        match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => hash.update(&buffer[..read]),
            Err(_) => return false,
        }
    }
    let digest: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    digest == sha256
}

/// What has to change before a verified file is hashed again.
fn identity(model: &Model, info: &fs::Metadata) -> String {
    let modified = info
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |since| since.as_millis());
    format!(
        "{}:{}:{modified}",
        model.version_sha(info.len()).unwrap_or(""),
        info.len()
    )
}

fn expected_file(model: &Model, file: &Path) -> Option<fs::Metadata> {
    let info = fs::metadata(file).ok()?;
    (info.is_file() && model.version_sha(info.len()).is_some()).then_some(info)
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

impl Store {
    pub fn open(state_dir: &Path, home: PathBuf) -> Self {
        let directory = state_dir.join("speech").join("models");
        // The server owns this folder; no link can be in progress yet.
        if let Ok(entries) = fs::read_dir(&directory) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                // `<model>.gguf.<uuid>.part` is a staged link; a plain `.part` resumes.
                let id = name
                    .strip_suffix(".part")
                    .and_then(|rest| rest.rsplit_once('.'));
                if id.is_some_and(|(_, id)| id.len() == 36) {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        Self {
            directory,
            home,
            corrupt: Arc::default(),
        }
    }

    fn path(&self, model: &Model) -> PathBuf {
        self.directory.join(model.file_name())
    }

    fn corrupt_marker(&self, file: &Path) -> Option<String> {
        self.corrupt
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(file)
            .cloned()
    }

    /// A size check only, for status polls.
    pub fn is_ready(&self, model: &Model) -> bool {
        let file = self.path(model);
        expected_file(model, &file)
            .is_some_and(|info| self.corrupt_marker(&file) != Some(identity(model, &info)))
    }

    fn verified(&self, model: &Model, file: &Path, verifying: impl FnOnce()) -> Option<PathBuf> {
        let info = expected_file(model, file)?;
        let marker = identity(model, &info);
        if self.corrupt_marker(file) == Some(marker.clone()) {
            return None;
        }
        let record = with_suffix(file, ".verified");
        if fs::read_to_string(&record).is_ok_and(|recorded| recorded == marker) {
            return Some(file.to_path_buf());
        }
        verifying();
        let valid = digest_matches(model.version_sha(info.len())?, file);
        if !valid {
            self.corrupt
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(file.to_path_buf(), marker.clone());
        }
        let current = expected_file(model, file)?;
        if !valid || identity(model, &current) != marker {
            return None;
        }
        let _ = fs::write(record, marker);
        Some(file.to_path_buf())
    }

    /// The installed file once its digest has been checked. Blocks while hashing.
    pub fn installed(&self, model: &Model) -> Option<PathBuf> {
        self.verified(model, &self.path(model), || {})
    }

    /// The outside file a linked model points at.
    pub fn linked_from(&self, model: &Model) -> Option<String> {
        let file = self.path(model);
        fs::read_link(&file)
            .ok()
            .map(|target| target.to_string_lossy().into_owned())
            .or_else(|| fs::read_to_string(with_suffix(&file, ".source")).ok())
    }

    pub fn remove(&self, model: &Model) -> io::Result<()> {
        let file = self.path(model);
        for suffix in ["", ".verified", ".source", ".part"] {
            remove_if_present(&with_suffix(&file, suffix))?;
        }
        Ok(())
    }

    /// Installs catalog files found under `source` as links, never copies.
    pub fn link(&self, models: &[&Model], source: &str) -> io::Result<Vec<String>> {
        let literal = self.resolve(source);
        // A pasted path often carries stray edge space; a name that really has it wins.
        let root = if fs::metadata(&literal).is_ok() || source.trim() == source {
            literal
        } else {
            self.resolve(source.trim())
        };
        fs::create_dir_all(&self.directory)?;
        let mut linked: Vec<String> = Vec::new();
        let mut files = Vec::new();
        let mut pending = vec![(root, LINK_SEARCH_DEPTH)];
        let mut visited = 0;
        while let Some((entry, depth)) = pending.pop() {
            visited += 1;
            if visited > LINK_SEARCH_ENTRIES {
                break;
            }
            let Ok(info) = fs::metadata(&entry) else {
                continue;
            };
            if info.is_file() {
                files.push((entry, info.len()));
            } else if info.is_dir()
                && depth > 0
                && let Ok(entries) = fs::read_dir(&entry)
            {
                pending.extend(entries.flatten().map(|child| (child.path(), depth - 1)));
            }
        }
        let mut taken = Vec::new();
        for (file, size) in files {
            for model in models {
                let key = (&model.id, &model.filename);
                if model.size != size || taken.contains(&key) {
                    continue;
                }
                let target = self.path(model);
                // Ocean's own folder must not replace a file with a link to itself.
                if fs::canonicalize(&file).ok() == fs::canonicalize(&target).ok()
                    || self.installed(model).is_some()
                {
                    continue;
                }
                let Some(hashed) = expected_file(model, &file) else {
                    continue;
                };
                if !digest_matches(&model.sha256, &file) {
                    continue;
                }
                // Staged then renamed, so a failed link never removes what is installed.
                let id =
                    crate::auth::random_uuid_v4().map_err(|_| io::Error::other("no randomness"))?;
                let staged = with_suffix(&target, &format!(".{id}.part"));
                let hard = link_file(&file, &staged)?;
                let marker = identity(model, &hashed);
                if expected_file(model, &staged)
                    .is_none_or(|current| identity(model, &current) != marker)
                {
                    remove_if_present(&staged)?;
                    continue;
                }
                fs::rename(&staged, &target)?;
                // A hard link cannot be read back, so its origin is recorded beside it.
                let record = with_suffix(&target, ".source");
                let _ = if hard {
                    fs::write(record, file.to_string_lossy().as_bytes())
                } else {
                    remove_if_present(&record)
                };
                let _ = fs::write(with_suffix(&target, ".verified"), marker);
                taken.push(key);
                linked.push(model.id.clone());
            }
        }
        Ok(linked)
    }

    fn resolve(&self, input: &str) -> PathBuf {
        let expanded = match input.strip_prefix('~') {
            Some(rest) if rest.is_empty() || rest.starts_with(['/', '\\']) => {
                self.home.join(rest.trim_start_matches(['/', '\\']))
            }
            _ => PathBuf::from(input),
        };
        std::path::absolute(&expanded).unwrap_or(expanded)
    }

    /// Where the Hugging Face cache and Handy keep these same pinned files.
    fn known_copies(&self, model: &Model) -> Vec<PathBuf> {
        let app_data: Vec<PathBuf> = if cfg!(target_os = "macos") {
            vec![self.home.join("Library").join("Application Support")]
        } else if cfg!(windows) {
            vec![self.home.join("AppData").join("Roaming")]
        } else {
            vec![
                self.home.join(".local").join("share"),
                self.home.join(".config"),
            ]
        };
        let cache = self
            .home
            .join(".cache")
            .join("huggingface")
            .join("hub")
            .join(format!("models--{}", model.id.replacen('/', "--", 1)))
            .join("snapshots")
            .join(&model.revision)
            .join(&model.filename);
        std::iter::once(cache)
            .chain(app_data.into_iter().map(|data| {
                data.join("com.pais.handy")
                    .join("models")
                    .join(model.file_name())
            }))
            .collect()
    }

    async fn blocking<T: Send + 'static>(
        &self,
        job: impl FnOnce(Store) -> T + Send + 'static,
    ) -> Result<T, DownloadError> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || job(store))
            .await
            .map_err(|_| DownloadError::Other)
    }

    /// One request, appending to the partial file. The total now on disk.
    async fn fetch(
        &self,
        model: &Model,
        partial: &Path,
        offset: u64,
        progress: &Progress,
    ) -> Result<u64, DownloadError> {
        let url = cloud::endpoint(&format!(
            "https://huggingface.co/{}/resolve/{}/{}",
            model.id, model.revision, model.filename
        ));
        // Hugging Face answers with a redirect to its file host.
        let client = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(30))
            .read_timeout(std::time::Duration::from_secs(120))
            .build()
            .map_err(|_| DownloadError::Other)?;
        let mut request = client.get(url);
        if offset > 0 {
            request = request.header("range", format!("bytes={offset}-"));
        }
        let mut response = request
            .send()
            .await
            .map_err(|_| DownloadError::Unreachable)?;
        let status = response.status().as_u16();
        let resumed = offset > 0 && status == 206;
        if !resumed && status != 200 {
            return Err(DownloadError::Status(status));
        }
        let header = |name: &str| {
            response
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
        };
        if resumed {
            let expected = format!("bytes {offset}-{}/{}", model.size - 1, model.size);
            if header("content-range") != Some(expected.as_str()) {
                return Err(DownloadError::Range);
            }
        }
        let start = if resumed { offset } else { 0 };
        if header("content-length")
            .and_then(|length| length.parse::<u64>().ok())
            .is_some_and(|length| length != model.size - start)
        {
            return Err(DownloadError::Size);
        }
        let mut downloaded = start;
        progress.downloaded.store(downloaded, Ordering::Relaxed);
        progress.verifying.store(false, Ordering::Relaxed);
        let mut file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .append(resumed)
            .truncate(!resumed)
            .open(partial)?;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| DownloadError::Interrupted)?
        {
            downloaded += chunk.len() as u64;
            if downloaded > model.size {
                return Err(DownloadError::Size);
            }
            // Small writes of a network chunk; the page cache takes them.
            file.write_all(&chunk)?;
            progress.downloaded.store(downloaded, Ordering::Relaxed);
        }
        Ok(downloaded)
    }

    /// Links a copy this machine already holds, and fetches only without one.
    pub async fn download(
        &self,
        model: &'static Model,
        progress: Arc<Progress>,
    ) -> Result<PathBuf, DownloadError> {
        let found = self
            .blocking({
                let progress = progress.clone();
                move |store| {
                    fs::create_dir_all(&store.directory)?;
                    let target = store.path(model);
                    let verifying = || progress.verifying.store(true, Ordering::Relaxed);
                    if store.verified(model, &target, verifying).is_some() {
                        return Ok(Some(target));
                    }
                    for copy in store.known_copies(model) {
                        if store
                            .link(&[model], &copy.to_string_lossy())
                            .is_ok_and(|linked| !linked.is_empty())
                        {
                            return Ok(Some(target));
                        }
                    }
                    Ok::<_, io::Error>(None)
                }
            })
            .await??;
        if let Some(path) = found {
            return Ok(path);
        }
        let target = self.path(model);
        // A fixed name lets a later download resume the bytes received.
        let partial = with_suffix(&target, ".part");
        let result = self.receive(model, &target, &partial, &progress).await;
        if result.as_ref().is_err_and(|error| error.discards()) {
            let _ = remove_if_present(&partial);
        }
        result.map(|()| target)
    }

    async fn receive(
        &self,
        model: &'static Model,
        target: &Path,
        partial: &Path,
        progress: &Arc<Progress>,
    ) -> Result<(), DownloadError> {
        let on_disk = || fs::metadata(partial).map_or(0, |info| info.len());
        // Only attempts that receive nothing count against the budget.
        let mut failures = 0;
        loop {
            let offset = on_disk();
            if offset == model.size {
                break;
            }
            if offset > model.size {
                remove_if_present(partial)?;
                continue;
            }
            let result = self.fetch(model, partial, offset, progress).await;
            match result {
                Ok(downloaded) if downloaded == model.size => break,
                Err(
                    error @ (DownloadError::Status(_) | DownloadError::Range | DownloadError::Size),
                ) => return Err(error),
                _ => {}
            }
            failures = if on_disk() > offset { 0 } else { failures + 1 };
            if failures >= DOWNLOAD_ATTEMPTS {
                match result {
                    Ok(_) => break,
                    Err(error) => return Err(error),
                }
            }
        }
        progress.verifying.store(true, Ordering::Relaxed);
        let (target, partial) = (target.to_path_buf(), partial.to_path_buf());
        self.blocking(move |_| {
            if expected_file(model, &partial).is_none() || !digest_matches(&model.sha256, &partial)
            {
                return Err(DownloadError::Verification);
            }
            fs::rename(&partial, &target)?;
            let _ = remove_if_present(&with_suffix(&target, ".source"));
            // Renaming changes the file's metadata, so record its final identity.
            let info = fs::metadata(&target)?;
            let _ = fs::write(with_suffix(&target, ".verified"), identity(model, &info));
            Ok(())
        })
        .await?
    }
}

/// A symlink where allowed, else a hard link. `true` for a hard link.
fn link_file(source: &Path, staged: &Path) -> io::Result<bool> {
    #[cfg(windows)]
    let symlinked = std::os::windows::fs::symlink_file(source, staged);
    #[cfg(unix)]
    let symlinked = std::os::unix::fs::symlink(source, staged);
    match symlinked {
        Ok(()) => Ok(false),
        Err(_) => fs::hard_link(source, staged).map(|()| true),
    }
}
