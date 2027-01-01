//! Paths as Node's `path` and `realpath` read them, which the file links are
//! built on, with one rule Node does not have: a link is looked at before it is
//! followed, so no link can make this server reach another machine.

use std::{
    collections::VecDeque,
    fs, io,
    path::{Component, Path, PathBuf},
};

/// Node's `path.isAbsolute` on Windows: a root, with or without a drive.
pub(crate) fn is_absolute(path: &str) -> bool {
    let bytes = path.as_bytes();
    path.starts_with(['/', '\\'])
        || (bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'/' | b'\\'))
}

/// `isNetworkPath`: a share or device path, which Windows signs in to.
pub(crate) fn is_network(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 2 && matches!(bytes[0], b'/' | b'\\') && matches!(bytes[1], b'/' | b'\\')
}

/// `path.normalize` for an absolute path: `.` and `..` go, nothing is read.
pub(crate) fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// `path.resolve(base, path)`, with `base` already absolute.
pub(crate) fn resolve(base: &Path, path: &str) -> PathBuf {
    if is_absolute(path) {
        let written = Path::new(path);
        // A rooted path without a drive is on the drive the server runs from.
        if written.is_absolute() {
            return normalize(written);
        }
        let current = std::env::current_dir().unwrap_or_else(|_| base.to_path_buf());
        return normalize(&current.join(written));
    }
    normalize(Path::new(&format!(
        "{}{}{path}",
        base.display(),
        std::path::MAIN_SEPARATOR
    )))
}

fn same_part(a: &Component<'_>, b: &Component<'_>) -> bool {
    let (a, b) = (a.as_os_str(), b.as_os_str());
    if cfg!(windows) {
        a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
    } else {
        a == b
    }
}

/// `path.relative` with `/` separators. A path on another drive stays whole.
pub(crate) fn relative(from: &Path, to: &Path) -> String {
    let from: Vec<_> = from.components().collect();
    let to_parts: Vec<_> = to.components().collect();
    let shared = from
        .iter()
        .zip(&to_parts)
        .take_while(|(a, b)| same_part(a, b))
        .count();
    if shared == 0 {
        return to.to_string_lossy().replace('\\', "/");
    }
    let mut parts: Vec<String> = from[shared..].iter().map(|_| "..".to_string()).collect();
    parts.extend(
        to_parts[shared..]
            .iter()
            .map(|part| part.as_os_str().to_string_lossy().into_owned()),
    );
    parts.join("/")
}

/// Whether a relative path stays below the folder it started from.
pub(crate) fn stays_inside(relative: &str) -> bool {
    relative != ".." && !relative.starts_with("../") && !is_absolute(relative)
}

/// Refuses network, device and non-local drive paths without touching them.
#[cfg(windows)]
pub(crate) fn require_local_disk(path: &Path) -> io::Result<()> {
    use std::path::Prefix;
    let mut components = path.components();
    let (Some(Component::Prefix(prefix)), Some(Component::RootDir)) =
        (components.next(), components.next())
    else {
        return Err(io::Error::other("path must be local and absolute"));
    };
    let (Prefix::Disk(letter) | Prefix::VerbatimDisk(letter)) = prefix.kind() else {
        return Err(io::Error::other("path must be local"));
    };
    let drive = format!("{}:\\", char::from(letter));
    if !ocean_windows::is_local_drive(Path::new(&drive)) {
        return Err(io::Error::other("volume is not local"));
    }
    Ok(())
}

#[cfg(not(windows))]
pub(crate) fn require_local_disk(path: &Path) -> io::Result<()> {
    if path.is_absolute() {
        Ok(())
    } else {
        Err(io::Error::other("path must be absolute"))
    }
}

/// A name Windows would read as another file, a stream or a device.
pub(crate) fn is_ambiguous(part: &str) -> bool {
    cfg!(windows)
        && (part.ends_with([' ', '.'])
            || part.contains(':')
            || crate::path_safety::is_reserved_windows_device_name(part))
}

/// A link's target without the `\\?\` form Windows stores some of them in.
fn plain(target: PathBuf) -> PathBuf {
    match target.to_str().and_then(|raw| raw.strip_prefix(r"\\?\")) {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => PathBuf::from(rest),
        _ => target,
    }
}

/// Where a path leads, as Node's `realpath.native` names it on Windows: long
/// names in the case the disk has. `None` when nothing is there, or when a part
/// is a link to somewhere this server does not go: another machine or a volume
/// with no drive letter. Such a target is never opened.
pub(crate) fn real_path(path: &Path) -> io::Result<Option<PathBuf>> {
    let path = normalize(path);
    if require_local_disk(&path).is_err() {
        return Ok(None);
    }
    let split = |path: &Path| {
        let mut root = PathBuf::new();
        let mut parts = VecDeque::new();
        for component in path.components() {
            match component {
                Component::Normal(part) => parts.push_back(part.to_os_string()),
                other => root.push(other.as_os_str()),
            }
        }
        (root, parts)
    };
    let (mut current, mut parts) = split(&path);
    let mut links = 0;
    while let Some(part) = parts.pop_front() {
        if part.to_str().is_none_or(is_ambiguous) {
            return Ok(None);
        }
        current.push(&part);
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
            Err(error) => return Err(error),
        };
        if !metadata.file_type().is_symlink() {
            continue;
        }
        links += 1;
        if links > 32 {
            return Ok(None);
        }
        let target = plain(fs::read_link(&current)?);
        current.pop();
        let target = if target.has_root() {
            target
        } else {
            current.join(target)
        };
        let target = normalize(&target);
        if require_local_disk(&target).is_err() {
            return Ok(None);
        }
        let (root, mut next) = split(&target);
        next.append(&mut parts);
        current = root;
        parts = next;
    }
    Ok(Some(crate::path_safety::canonicalize_strip_verbatim(
        &current,
    )?))
}

#[cfg(all(test, windows))]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn windows_is_symlink_matches_junctions() {
        let base =
            std::env::temp_dir().join(format!("ocean-junction-test-{}", uuid::Uuid::new_v4()));
        let target = base.join("target");
        let junction = base.join("link");
        fs::create_dir_all(&target).unwrap();
        let status = std::process::Command::new("cmd.exe")
            .args([
                "/C",
                "mklink",
                "/J",
                &junction.to_string_lossy(),
                &target.to_string_lossy(),
            ])
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J failed");
        let meta = fs::symlink_metadata(&junction).unwrap();
        assert!(
            meta.file_type().is_symlink(),
            "symlink_metadata().file_type().is_symlink() should be true for a Windows junction"
        );
        let entry = fs::read_dir(&base)
            .unwrap()
            .filter_map(Result::ok)
            .find(|entry| entry.file_name() == "link")
            .unwrap();
        assert!(
            entry.file_type().unwrap().is_symlink(),
            "DirEntry::file_type().is_symlink() should be true for a Windows junction"
        );
        let _ = fs::remove_dir(&junction);
        let _ = fs::remove_dir_all(&base);
    }
}
