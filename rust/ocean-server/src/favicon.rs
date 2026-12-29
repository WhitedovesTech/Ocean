//! Finds a project's icon in the order Node's `ProjectFaviconResolver` does,
//! without following any link below the project folder.

use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

use serde_json::Value;

use crate::{icon_links::icon_hrefs, node_paths, path_safety};

const SOURCE_SCAN_BYTES: u64 = 128 * 1024;
const PROJECT_FILE_PATH_MAX_LENGTH: usize = 512;

const CANDIDATES: &[&str] = &[
    "favicon.svg",
    "favicon.ico",
    "favicon.png",
    "public/favicon.svg",
    "public/favicon.ico",
    "public/favicon.png",
    "web/public/favicon.svg",
    "web/public/favicon.ico",
    "web/public/favicon.png",
    "app/favicon.ico",
    "app/favicon.png",
    "app/icon.svg",
    "app/icon.png",
    "app/icon.ico",
    "src/favicon.ico",
    "src/favicon.svg",
    "src/app/favicon.ico",
    "src/app/icon.svg",
    "src/app/icon.png",
    "assets/icon.svg",
    "assets/icon.png",
    "assets/logo.svg",
    "assets/logo.png",
    ".idea/icon.svg",
    "Resources/AppIcon.icns",
    "AppIcon.icns",
];

// Below the icons a project declares in its source.
const FALLBACK_CANDIDATES: &[&str] = &[
    "web/favicon.png",
    "static/favicon.svg",
    "static/favicon.ico",
    "static/favicon.png",
    "src/lib/assets/favicon.svg",
];

const SOURCE_FILES: &[&str] = &[
    "index.html",
    "public/index.html",
    "app/routes/__root.tsx",
    "src/routes/__root.tsx",
    "app/root.tsx",
    "src/root.tsx",
    "src/index.html",
    "web/index.html",
];

pub(crate) enum Found {
    /// In the project, by its path from the folder.
    InProject {
        relative: PathBuf,
    },
    /// An absolute path the user chose.
    Chosen {
        written: String,
    },
    Nothing,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Refusal {
    /// The icon is somewhere this server does not serve from.
    NotServed,
    /// The folder could not be read.
    Unreadable,
}

impl From<io::Error> for Refusal {
    fn from(_: io::Error) -> Self {
        Self::Unreadable
    }
}

/// Looks for the icon of the project whose folder really is `root`.
pub(crate) fn find(root: &Path, configured: Option<&str>) -> Result<Found, Refusal> {
    if let Some(configured) = configured {
        if path_safety::is_absolute_syntax(configured) {
            let written = Path::new(configured);
            if node_paths::require_local_disk(written).is_err() {
                return Err(Refusal::NotServed);
            }
            if let Some(file) = node_paths::real_path(written)?
                && file.is_file()
            {
                return Ok(Found::Chosen {
                    written: configured.to_string(),
                });
            }
        } else if let Some(found) = first(root, [configured])? {
            return Ok(found);
        }
    }
    if let Some(declared) = project_file_icon(root)?
        && let Some(found) = first(root, [declared.as_str()])?
    {
        return Ok(found);
    }
    if let Some(found) = first(root, CANDIDATES.iter().copied())? {
        return Ok(found);
    }
    for source in SOURCE_FILES {
        let Some(text) = read_source(root, source)? else {
            continue;
        };
        let candidates: Vec<String> = icon_hrefs(&text, source.ends_with(".html"))
            .iter()
            .flat_map(|href| href_candidates(href, source))
            .collect();
        if let Some(found) = first(root, candidates.iter().map(String::as_str))? {
            return Ok(found);
        }
    }
    Ok(first(root, FALLBACK_CANDIDATES.iter().copied())?.unwrap_or(Found::Nothing))
}

fn first<'a>(
    root: &Path,
    candidates: impl IntoIterator<Item = &'a str>,
) -> Result<Option<Found>, Refusal> {
    for candidate in candidates {
        let Some(relative) = inside(candidate) else {
            continue;
        };
        if file_at(root, &relative)?.is_some() {
            return Ok(Some(Found::InProject { relative }));
        }
    }
    Ok(None)
}

/// `path.resolve` within the folder: `None` for a path that names nothing there.
fn inside(written: &str) -> Option<PathBuf> {
    if path_safety::is_absolute_syntax(written) {
        return None;
    }
    let mut parts = Vec::new();
    for part in written.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            _ if part.contains([':', '\0'])
                || part.ends_with([' ', '.'])
                || path_safety::is_reserved_windows_device_name(part) =>
            {
                return None;
            }
            _ => parts.push(part),
        }
    }
    (!parts.is_empty()).then(|| parts.iter().collect())
}

/// The file at a path below the folder. A link on the way is refused rather
/// than followed, since following one can reach another machine.
fn file_at(root: &Path, relative: &Path) -> Result<Option<PathBuf>, Refusal> {
    let mut current = root.to_path_buf();
    let mut is_file = false;
    for part in relative.components() {
        current.push(part);
        let metadata = match fs::symlink_metadata(&current) {
            Ok(metadata) => metadata,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound
                        | io::ErrorKind::NotADirectory
                        | io::ErrorKind::InvalidFilename
                ) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        };
        if crate::assets::is_link(&metadata) {
            return Err(Refusal::NotServed);
        }
        is_file = metadata.is_file();
    }
    Ok(is_file.then_some(current))
}

/// The `iconPath` a project's `ocean.json` declares. A file that does not parse
/// declares nothing.
fn project_file_icon(root: &Path) -> Result<Option<String>, Refusal> {
    let Some(file) = file_at(root, Path::new("ocean.json"))? else {
        return Ok(None);
    };
    let Ok(Some(value)) = crate::settings::read_lenient_json_file(&file) else {
        return Ok(None);
    };
    Ok(value
        .get("iconPath")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|path| !path.is_empty() && path.len() <= PROJECT_FILE_PATH_MAX_LENGTH)
        .map(str::to_string))
}

fn read_source(root: &Path, source: &str) -> Result<Option<String>, Refusal> {
    let Some(relative) = inside(source) else {
        return Ok(None);
    };
    let Some(file) = file_at(root, &relative)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    fs::File::open(file)?
        .take(SOURCE_SCAN_BYTES)
        .read_to_end(&mut bytes)?;
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

/// Where a declared icon may be, relative to the project folder.
fn href_candidates(href: &str, source: &str) -> Vec<String> {
    let trimmed = href.trim();
    // `data:`, `https:` and `//host` icons name no project file.
    if trimmed.starts_with("//") || has_scheme(trimmed) {
        return Vec::new();
    }
    let clean = percent_decode(trimmed.strip_prefix('/').unwrap_or(trimmed));
    if clean.contains('\0') {
        return Vec::new();
    }
    let public = format!("public/{clean}");
    let mut candidates = vec![public.clone(), clean.clone()];
    // HTML in a subfolder is that folder's site: relative links resolve against
    // it, and absolute ones are served from its own `public/`.
    if source.ends_with(".html")
        && let Some((folder, _)) = source.rsplit_once('/')
    {
        let below = if trimmed.starts_with('/') {
            public
        } else {
            clean
        };
        candidates.push(format!("{folder}/{below}"));
    }
    candidates
}

fn has_scheme(href: &str) -> bool {
    href.split_once(':').is_some_and(|(scheme, _)| {
        scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
    })
}

/// `decodeURIComponent`, keeping the text as written when it is not encoded text.
fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'%' {
            out.push(bytes[index]);
            index += 1;
            continue;
        }
        let hex = |at: usize| bytes.get(at).and_then(|&b| char::from(b).to_digit(16));
        let (Some(high), Some(low)) = (hex(index + 1), hex(index + 2)) else {
            return value.to_string();
        };
        out.push((high * 16 + low) as u8);
        index += 3;
    }
    String::from_utf8(out).unwrap_or_else(|_| value.to_string())
}
