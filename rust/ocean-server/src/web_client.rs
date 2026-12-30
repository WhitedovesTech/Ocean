//! The web client for browsers, served by Node's rules. It is read from a
//! folder, or from inside an Electron archive (`server.asar`), where a packaged
//! desktop app keeps it.

use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    body::Body,
    extract::{Request, State},
    http::{HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::Value;

use crate::time;

const MAX_ARCHIVE_HEADER: u64 = 64 * 1024 * 1024;

enum Source {
    Folder(PathBuf),
    Archive(Archive),
}

struct Archive {
    path: PathBuf,
    /// Where the files' bytes begin.
    data: u64,
    /// The files under the client's folder, by their path from it.
    files: HashMap<String, Entry>,
    /// Electron reports one made-up time for everything in an archive, taken
    /// when the process first looks.
    modified_ms: u128,
}

enum Entry {
    Packed { offset: u64, size: u64 },
    Unpacked(PathBuf),
}

pub struct WebClient {
    source: Source,
    /// Files the build named after their contents, which never change.
    immutable: HashSet<String>,
}

struct Found {
    size: u64,
    modified_ms: Option<u128>,
    body: Body,
}

/// The archive file a path leads into, and the rest of the path inside it.
fn split_archive(web_dir: &Path) -> Option<(PathBuf, String)> {
    let mut outer = PathBuf::new();
    let mut parts = web_dir.components();
    for part in parts.by_ref() {
        outer.push(part);
        let archive = outer
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("asar"));
        if archive && outer.is_file() {
            let inner: Vec<String> = parts
                .map(|part| part.as_os_str().to_string_lossy().into_owned())
                .collect();
            return Some((outer, inner.join("/")));
        }
    }
    None
}

/// What of `web_dir` exists on disk: the folder, or the archive holding it.
pub fn on_disk(web_dir: &Path) -> PathBuf {
    split_archive(web_dir).map_or_else(|| web_dir.to_path_buf(), |(archive, _)| archive)
}

fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.to_string())
}

fn since_epoch_secs(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |age| age.as_secs())
}

fn since_epoch(time: SystemTime) -> u128 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |age| age.as_millis())
}

/// Reads an archive's table of contents and keeps what is under `inner`.
fn open_archive(path: &Path, inner: &str) -> io::Result<Archive> {
    let mut file = File::open(path)?;
    let mut sizes = [0u8; 16];
    file.read_exact(&mut sizes)?;
    let word = |at: usize| {
        u64::from(u32::from_le_bytes([
            sizes[at],
            sizes[at + 1],
            sizes[at + 2],
            sizes[at + 3],
        ]))
    };
    let (header, text) = (word(4), word(12));
    if word(0) != 4 || text > MAX_ARCHIVE_HEADER || text + 8 > header {
        return Err(invalid("not an archive"));
    }
    let mut json = vec![0; usize::try_from(text).map_err(|_| invalid("header too large"))?];
    file.read_exact(&mut json)?;
    let mut node: &Value = &serde_json::from_slice(&json).map_err(io::Error::other)?;
    let root = node.clone();
    node = &root;
    for name in inner.split('/').filter(|name| !name.is_empty()) {
        node = &node["files"][name];
    }
    let mut unpacked = path.as_os_str().to_owned();
    unpacked.push(".unpacked");
    let mut files = HashMap::new();
    let mut pending = vec![(String::new(), node)];
    while let Some((at, folder)) = pending.pop() {
        for (name, entry) in folder["files"].as_object().into_iter().flatten() {
            let relative = if at.is_empty() {
                name.clone()
            } else {
                format!("{at}/{name}")
            };
            if entry["files"].is_object() {
                pending.push((relative, entry));
                continue;
            }
            // A link names another entry; the build writes none here.
            let Some(size) = entry["size"].as_u64() else {
                continue;
            };
            let found = if entry["unpacked"] == true {
                Entry::Unpacked(PathBuf::from(&unpacked).join(inner).join(&relative))
            } else {
                let offset = entry["offset"]
                    .as_str()
                    .and_then(|offset| offset.parse().ok())
                    .ok_or_else(|| invalid("an entry without a place"))?;
                Entry::Packed { offset, size }
            };
            files.insert(relative, found);
        }
    }
    Ok(Archive {
        path: path.to_path_buf(),
        data: 8 + header,
        files,
        modified_ms: since_epoch(SystemTime::now()),
    })
}

/// The files the build manifest lists.
fn immutable_files(manifest: &[u8]) -> HashSet<String> {
    let manifest: Value = serde_json::from_slice(manifest).unwrap_or_default();
    manifest
        .as_object()
        .into_iter()
        .flatten()
        .flat_map(|(_, entry)| {
            let list = |key: &str| entry[key].as_array().cloned().unwrap_or_default();
            std::iter::once(entry["file"].clone())
                .chain(list("css"))
                .chain(list("assets"))
        })
        .filter_map(|file| file.as_str().map(String::from))
        .collect()
}

impl WebClient {
    pub fn open(web_dir: &Path) -> Self {
        let source = match split_archive(web_dir) {
            Some((archive, inner)) => match open_archive(&archive, &inner) {
                Ok(archive) => Source::Archive(archive),
                Err(error) => {
                    eprintln!("warning: the web client could not be read: {error}");
                    Source::Folder(PathBuf::new())
                }
            },
            None => {
                let root = std::fs::canonicalize(web_dir).unwrap_or_else(|_| web_dir.to_path_buf());
                Source::Folder(root)
            }
        };
        let mut client = Self {
            source,
            immutable: HashSet::new(),
        };
        if let Some(manifest) = client.read_small(".vite/manifest.json") {
            client.immutable = immutable_files(&manifest);
        }
        client
    }

    fn read_small(&self, relative: &str) -> Option<Vec<u8>> {
        match &self.source {
            Source::Folder(root) if !root.as_os_str().is_empty() => {
                std::fs::read(root.join(relative)).ok()
            }
            Source::Folder(_) => None,
            Source::Archive(archive) => match archive.files.get(relative)? {
                Entry::Packed { offset, size } => {
                    let mut bytes = vec![0; usize::try_from(*size).ok()?];
                    let file = File::open(&archive.path).ok()?;
                    read_at(&file, &mut bytes, archive.data + offset).ok()?;
                    Some(bytes)
                }
                Entry::Unpacked(path) => std::fs::read(path).ok(),
            },
        }
    }

    async fn find(&self, relative: &str) -> Option<Found> {
        match &self.source {
            Source::Folder(root) => {
                if root.as_os_str().is_empty() {
                    return None;
                }
                let candidate = root.join(relative);
                let canonical = tokio::fs::canonicalize(&candidate).await.ok()?;
                if !canonical.starts_with(root) {
                    return None;
                }
                let file = tokio::fs::File::open(canonical).await.ok()?;
                let about = file.metadata().await.ok()?;
                about.is_file().then(|| Found {
                    size: about.len(),
                    modified_ms: about.modified().ok().map(since_epoch),
                    body: Body::from_stream(chunks(file, about.len())),
                })
            }
            Source::Archive(archive) => match archive.files.get(relative)? {
                Entry::Packed { offset, size } => {
                    use tokio::io::AsyncSeekExt as _;
                    let mut file = tokio::fs::File::open(&archive.path).await.ok()?;
                    file.seek(io::SeekFrom::Start(archive.data + offset))
                        .await
                        .ok()?;
                    Some(Found {
                        size: *size,
                        modified_ms: Some(archive.modified_ms),
                        body: Body::from_stream(chunks(file, *size)),
                    })
                }
                Entry::Unpacked(path) => {
                    let file = tokio::fs::File::open(path).await.ok()?;
                    let size = file.metadata().await.ok()?.len();
                    Some(Found {
                        size,
                        modified_ms: Some(archive.modified_ms),
                        body: Body::from_stream(chunks(file, size)),
                    })
                }
            },
        }
    }
}

#[cfg(windows)]
fn read_at(file: &File, bytes: &mut [u8], offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt as _;
    let mut done = 0;
    while done < bytes.len() {
        match file.seek_read(&mut bytes[done..], offset + done as u64)? {
            0 => return Err(io::ErrorKind::UnexpectedEof.into()),
            read => done += read,
        }
    }
    Ok(())
}

#[cfg(not(windows))]
fn read_at(file: &File, bytes: &mut [u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, bytes, offset)
}

/// The next `left` bytes of `file`, in pieces.
fn chunks(
    file: tokio::fs::File,
    left: u64,
) -> impl futures_util::Stream<Item = io::Result<Vec<u8>>> {
    use tokio::io::AsyncReadExt as _;
    futures_util::stream::try_unfold((file, left), |(mut file, left)| async move {
        if left == 0 {
            return Ok(None);
        }
        let mut bytes = vec![0; usize::try_from(left.min(65_536)).unwrap_or(65_536)];
        let read = file.read(&mut bytes).await?;
        if read == 0 {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
        }
        bytes.truncate(read);
        Ok(Some((bytes, (file, left - read as u64))))
    })
}

/// The path as a URL parser leaves it: dot segments resolved, `\` a separator.
/// `None` for a path Node refuses: one that leads out of the folder. A `:`
/// would reach another drive or a file's other streams.
fn relative_path(path: &str) -> Option<String> {
    let mut kept: Vec<&str> = Vec::new();
    let path = path.replace('\\', "/");
    for segment in path.split('/') {
        let dots = segment.to_ascii_lowercase().replace("%2e", ".");
        match dots.as_str() {
            "." => {}
            ".." => {
                kept.pop();
            }
            _ => kept.push(segment),
        }
    }
    let kept: Vec<&str> = kept.into_iter().filter(|part| !part.is_empty()).collect();
    if kept.first().is_some_and(|part| part.starts_with(".."))
        || kept.iter().any(|part| part.contains([':', '\0']))
    {
        return None;
    }
    Some(kept.join("/"))
}

/// Node's content types for what a web build holds.
fn content_type(path: &str) -> &'static str {
    let extension = path
        .rsplit('/')
        .next()
        .and_then(|name| name.rsplit_once('.'))
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .unwrap_or_default();
    match extension.as_str() {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript",
        "css" => "text/css",
        "json" | "map" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "wasm" => "application/wasm",
        "glb" => "model/gltf-binary",
        "mp3" => "audio/mpeg",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "wav" => "audio/wav",
        "webmanifest" => "application/manifest+json",
        "txt" => "text/plain",
        "xml" => "application/xml",
        _ => "application/octet-stream",
    }
}

/// `assets/name-XXXXXXXX.ext`, as the build names what never changes.
fn hashed_name(relative: &str) -> bool {
    let Some(name) = relative.strip_prefix("assets/") else {
        return false;
    };
    let Some((stem, extension)) = name.rsplit_once('.') else {
        return false;
    };
    let Some((before, hash)) = stem
        .len()
        .checked_sub(9)
        .and_then(|at| stem.split_at_checked(at))
    else {
        return false;
    };
    !before.is_empty()
        && !extension.is_empty()
        && !extension.contains('/')
        && hash.strip_prefix('-').is_some_and(|hash| {
            hash.bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
        })
}

/// Node's `matchesIfNoneMatch`: a weak comparison of quoted tags.
fn matches_if_none_match(sent: &str, tag: &str) -> bool {
    let tag = tag.strip_prefix("W/").unwrap_or(tag);
    sent.trim() == "*"
        || sent.split(',').any(|one| {
            let one = one.trim_matches([' ', '\t']);
            one.strip_prefix("W/")
                .or_else(|| one.strip_prefix("w/"))
                .unwrap_or(one)
                == tag
        })
}

fn refusal(status: StatusCode, message: &'static str) -> Response {
    (status, [(header::CONTENT_TYPE, "text/plain")], message).into_response()
}

pub async fn serve(State(client): State<Arc<WebClient>>, request: Request) -> Response {
    if !matches!(*request.method(), Method::GET | Method::HEAD) {
        return refusal(StatusCode::NOT_FOUND, "Not Found");
    }
    let Some(mut relative) = relative_path(request.uri().path()) else {
        return refusal(StatusCode::BAD_REQUEST, "Invalid static file path");
    };
    if relative.is_empty() {
        relative = "index.html".into();
    }
    if !relative
        .rsplit('/')
        .next()
        .is_some_and(|name| name.get(1..).is_some_and(|rest| rest.contains('.')))
    {
        relative.push_str("/index.html");
    }
    let found = match client.find(&relative).await {
        Some(found) => found,
        None => {
            relative = "index.html".into();
            match client.find(&relative).await {
                Some(found) => found,
                None => return refusal(StatusCode::NOT_FOUND, "Not Found"),
            }
        }
    };
    let content_type = content_type(&relative);
    let html = content_type.starts_with("text/html");
    let immutable = !html && hashed_name(&relative) && client.immutable.contains(&relative);
    let mut response = Response::builder().header(
        header::CACHE_CONTROL,
        if immutable {
            "public, max-age=31536000, immutable"
        } else {
            "no-cache"
        },
    );
    if html {
        // The app can approve agents in one click, so no other site may frame it.
        response = response
            .header(header::CONTENT_SECURITY_POLICY, "frame-ancestors 'none'")
            .header(header::X_FRAME_OPTIONS, "DENY");
    }
    // A deployment can keep a page's size and time while changing its scripts.
    let validators = found.modified_ms.filter(|_| !html).map(|modified| {
        let tag = format!("W/\"{:x}-{:x}\"", found.size, modified);
        (
            tag,
            time::format_http_date((modified / 1_000) as u64),
            modified,
        )
    });
    let mut unchanged = false;
    if let Some((tag, date, modified)) = &validators {
        response = response
            .header(header::ETAG, tag)
            .header(header::LAST_MODIFIED, date);
        let sent = |name| {
            request
                .headers()
                .get(name)
                .and_then(|value: &HeaderValue| value.to_str().ok())
        };
        unchanged = match sent(header::IF_NONE_MATCH) {
            Some(sent) => matches_if_none_match(sent, tag),
            None => sent(header::IF_MODIFIED_SINCE)
                .and_then(|since| httpdate::parse_http_date(since).ok())
                .is_some_and(|since| (*modified / 1_000) as u64 <= since_epoch_secs(since)),
        };
    }
    let built = if unchanged {
        response
            .status(StatusCode::NOT_MODIFIED)
            .header(header::VARY, "Accept-Encoding")
            .body(Body::empty())
    } else {
        response
            .header(header::CONTENT_TYPE, content_type)
            .header(header::CONTENT_LENGTH, found.size)
            .body(if request.method() == Method::HEAD {
                Body::empty()
            } else {
                found.body
            })
    };
    built.unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

#[cfg(test)]
mod tests {
    use super::{hashed_name, relative_path};

    #[test]
    fn a_path_never_leaves_the_folder() {
        assert_eq!(relative_path("/a/%2E%2e/../b\\c"), Some("b/c".into()));
        assert_eq!(relative_path("//"), Some(String::new()));
        for refused in ["/..hidden", "/C:/Windows/win.ini", "/index.html::$DATA"] {
            assert_eq!(relative_path(refused), None, "{refused}");
        }
        assert!(hashed_name("assets/index-Ab_-12xy.js"));
        assert!(!hashed_name("assets/index.js"));
        assert!(!hashed_name("other/index-Ab_-12xy.js"));
    }
}
