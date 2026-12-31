//! Finds a stored chat attachment by its id, as Node's `attachmentStore.ts`.

use std::{
    io,
    path::{Path, PathBuf},
};

const IMAGE_EXTENSIONS: &[&str] = &[
    ".avif", ".bmp", ".gif", ".heic", ".heif", ".ico", ".jpeg", ".jpg", ".png", ".svg", ".tiff",
    ".webp", ".bin",
];
const SEGMENT_MAX: usize = 80;

/// The id without the separators a path would read.
fn plain_id(id: &str) -> Option<&str> {
    let trimmed = id.trim_start_matches(['/', '\\']);
    (!trimmed.is_empty() && !trimmed.contains(['/', '\\', '.', ':', '\0'])).then_some(trimmed)
}

fn is_thread_segment(segment: &str) -> bool {
    segment.len() <= SEGMENT_MAX
        && segment.split('-').all(|part| {
            !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
}

/// `<thread>-<uuid>`.
fn is_stored_id(id: &str) -> bool {
    let Some(at) = id.len().checked_sub(37) else {
        return false;
    };
    let (Some(segment), Some(rest)) = (id.get(..at), id.get(at..)) else {
        return false;
    };
    let uuid_shape = rest.bytes().enumerate().all(|(index, byte)| match index {
        0 | 9 | 14 | 19 | 24 => byte == b'-',
        _ => byte.is_ascii_hexdigit(),
    });
    uuid_shape && is_thread_segment(segment)
}

/// The file type an id names; a picture's id names none.
pub(crate) fn file_extension(id: &str) -> Option<String> {
    let id = plain_id(id)?;
    if is_stored_id(id) {
        return None;
    }
    let (head, extension) = id.rsplit_once('-')?;
    (is_stored_id(head)
        && (1..=10).contains(&extension.len())
        && extension.bytes().all(|b| b.is_ascii_alphanumeric()))
    .then(|| extension.to_ascii_lowercase())
}

pub(crate) fn path_by_id(state_dir: &Path, id: &str) -> Option<PathBuf> {
    path_in(&state_dir.join("attachments"), id)
}

fn path_in(folder: &Path, id: &str) -> Option<PathBuf> {
    let stored = plain_id(id)?;
    if let Some(extension) = file_extension(stored) {
        let path = folder.join(format!("{stored}.{extension}"));
        return path.is_file().then_some(path);
    }
    IMAGE_EXTENSIONS
        .iter()
        .map(|extension| folder.join(format!("{stored}{extension}")))
        .find(|path| path.is_file())
}

// Bumped only for the formats whose extracted text changed; agents read the
// later ones themselves, and their old extracts still go with the attachment.
const TEXT_VERSIONS: &[(&str, u32)] = &[
    ("docx", 37),
    ("pptx", 30),
    ("xlsx", 9),
    ("epub", 27),
    ("ipynb", 12),
    ("odp", 13),
    ("ods", 8),
    ("odt", 25),
    ("rtf", 21),
];

/// `attachmentStoragePaths`: a stored file and the text read out of it.
fn storage_paths(path: &Path) -> Vec<PathBuf> {
    let with = |base: &Path, suffix: &str| {
        let mut name = base.as_os_str().to_os_string();
        name.push(suffix);
        PathBuf::from(name)
    };
    let mut paths = vec![path.to_path_buf()];
    let cache = path
        .extension()
        .and_then(|extension| extension.to_str())
        .and_then(|extension| {
            TEXT_VERSIONS
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(extension))
        });
    if let Some((extension, version)) = cache {
        // Node writes the extension in lower case, whatever the file has.
        let base = path.with_extension(extension);
        for version in (2..=*version).rev() {
            paths.push(with(&base, &format!("-v{version}.txt")));
        }
    }
    paths.push(with(path, ".txt"));
    paths
}

/// `ResourceCleanupService.cleanupAttachments` for one id: removes the stored
/// file and its extracts, nothing outside `folder`. A missing file is fine.
pub(crate) fn remove_stored(folder: &Path, id: &str) -> io::Result<()> {
    // A file's id names its type, so its extracts go even if it is gone; a
    // picture's names none and is found by trying each.
    let named = plain_id(id).and_then(|stored| {
        file_extension(stored).map(|extension| folder.join(format!("{stored}.{extension}")))
    });
    let Some(path) = named.or_else(|| path_in(folder, id)) else {
        return Ok(());
    };
    for stored in storage_paths(&path) {
        match std::fs::remove_file(stored) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
    }
    Ok(())
}
