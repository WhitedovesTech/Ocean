//! Tells an unchanged HTML preview from an edited one. A page's revision covers
//! the page and the files it has asked for, as Node's `WorkspacePreviewRevisions`.

use std::{
    collections::{BTreeMap, VecDeque},
    path::Path,
    sync::{LazyLock, Mutex, PoisonError},
};

const MAX_DOCUMENTS: usize = 64;
const MAX_FILES: usize = 256;

#[derive(Default)]
struct Document {
    version: u64,
    overflowed: bool,
    /// What each file looked like when last compared; `None` while it is missing.
    files: BTreeMap<String, Option<String>>,
}

#[derive(Default)]
struct Documents {
    /// Oldest first.
    open: VecDeque<((String, String), Document)>,
    versions: u64,
}

impl Documents {
    fn record(&mut self, at: usize, relative_path: &str, revision: Option<String>) {
        let Some((_, document)) = self.open.get_mut(at) else {
            return;
        };
        if document.overflowed {
            return;
        }
        match document.files.get(relative_path) {
            None if document.files.len() >= MAX_FILES => {
                document.overflowed = true;
                document.files.clear();
            }
            None => {
                document.files.insert(relative_path.to_string(), revision);
            }
            Some(known) if *known == revision => {}
            Some(_) => {
                document.files.insert(relative_path.to_string(), revision);
                self.versions += 1;
                document.version = self.versions;
            }
        }
    }

    fn position(&self, key: &(String, String)) -> Option<usize> {
        self.open.iter().position(|(known, _)| known == key)
    }
}

static DOCUMENTS: LazyLock<Mutex<Documents>> = LazyLock::new(Mutex::default);
/// Tracked files are forgotten on restart, so an earlier process's revisions
/// must not match.
static PROCESS: LazyLock<String> =
    LazyLock::new(|| crate::auth::random_uuid_v4().unwrap_or_default());

fn read(root: &str, relative_path: &str) -> Option<String> {
    let path =
        crate::node_paths::real_path(&crate::node_paths::resolve(Path::new(root), relative_path))
            .ok()??;
    let file = std::fs::File::open(path).ok()?;
    crate::assets::file_revision(&file).ok()
}

/// The page's revision now. `None` when it loads too many files to track.
pub(crate) fn revision(root: &str, entry: &str) -> Option<String> {
    let mut documents = DOCUMENTS.lock().unwrap_or_else(PoisonError::into_inner);
    let key = (root.to_string(), entry.to_string());
    let document = match documents.position(&key) {
        Some(at) => documents.open.remove(at)?.1,
        None => {
            documents.versions += 1;
            Document {
                version: documents.versions,
                ..Document::default()
            }
        }
    };
    let mut paths: Vec<String> = document.files.keys().cloned().collect();
    if !document.files.contains_key(entry) {
        paths.push(entry.to_string());
    }
    documents.open.push_back((key, document));
    if documents.open.len() > MAX_DOCUMENTS {
        documents.open.pop_front();
    }
    let at = documents.open.len() - 1;
    for path in paths {
        let found = read(root, &path);
        documents.record(at, &path, found);
    }
    let (_, document) = documents.open.get(at)?;
    (!document.overflowed).then(|| format!("{}:{}", *PROCESS, document.version))
}

/// Records a file the page asked for, found or not, as part of the page.
pub(crate) fn observe(root: &str, entry: &str, relative_path: &str) {
    let mut documents = DOCUMENTS.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(at) = documents.position(&(root.to_string(), entry.to_string())) else {
        return;
    };
    let found = read(root, relative_path);
    documents.record(at, relative_path, found);
}
