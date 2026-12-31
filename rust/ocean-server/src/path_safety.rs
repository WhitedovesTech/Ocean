use std::{
    fs,
    path::{Component, Path, PathBuf},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathRejectReason {
    Empty,
    NullByte,
    AlternateDataStream,
    DevicePath,
    ReservedDeviceName,
    NetworkPath,
    AbsolutePath,
    TraversalEscape,
    SymlinkOrJunctionEscape,
    ServerInternalPath,
    NotFound,
    Io,
}

impl PathRejectReason {
    pub fn as_message(self) -> &'static str {
        match self {
            Self::Empty => "Path must not be empty.",
            Self::NullByte => "Path must not contain NUL bytes.",
            Self::AlternateDataStream => "Alternate data stream paths are not allowed.",
            Self::DevicePath => "Device paths are not allowed.",
            Self::ReservedDeviceName => "Reserved device names are not allowed.",
            Self::NetworkPath => "Network paths outside the workspace root are not allowed.",
            Self::AbsolutePath => "Workspace file path must be relative to the project root.",
            Self::TraversalEscape => "Path escapes the workspace root.",
            Self::SymlinkOrJunctionEscape => "Link or junction escapes the workspace root.",
            Self::ServerInternalPath => "Server internal state files cannot be read.",
            Self::NotFound => "Path does not exist.",
            Self::Io => "Failed to resolve path.",
        }
    }
}

impl std::fmt::Display for PathRejectReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_message())
    }
}

impl std::error::Error for PathRejectReason {}

pub struct ServerInternalDirs<'a> {
    pub state_dir: Option<&'a Path>,
    pub secrets_dir: Option<&'a Path>,
}

/// Strictly resolves a workspace-relative path, rejecting escapes across:
/// `..`, absolute paths, symlinks/NTFS junctions, UNC/device paths, ADS,
/// reserved device names, server internal files, and letter-case bypasses.
pub fn resolve_confined_read_path(
    workspace_root: &Path,
    requested: &str,
    internal: &ServerInternalDirs<'_>,
) -> Result<(PathBuf, String), PathRejectReason> {
    validate_raw_relative_syntax(requested)?;

    let root_canon =
        canonicalize_strip_verbatim(workspace_root).map_err(|_| PathRejectReason::NotFound)?;

    let mut joined = root_canon.clone();
    let mut normalized_rel_parts: Vec<String> = Vec::new();
    for part in requested.split(['/', '\\']) {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            return Err(PathRejectReason::TraversalEscape);
        }
        if is_reserved_windows_device_name(part) {
            return Err(PathRejectReason::ReservedDeviceName);
        }
        if part.contains(':') {
            return Err(PathRejectReason::AlternateDataStream);
        }
        joined.push(part);
        normalized_rel_parts.push(part.to_string());
    }
    if normalized_rel_parts.is_empty() {
        return Err(PathRejectReason::Empty);
    }

    let target_canon = resolve_existing_or_dangling(&joined)?;
    if !is_within_root(&root_canon, &target_canon) {
        return Err(PathRejectReason::SymlinkOrJunctionEscape);
    }
    if is_server_internal_path(&target_canon, internal)
        || is_server_internal_path(&joined, internal)
    {
        return Err(PathRejectReason::ServerInternalPath);
    }

    Ok((target_canon, normalized_rel_parts.join("/")))
}

/// Checks raw syntax before any filesystem touch (avoids Windows NTLM probes on UNC paths).
pub fn validate_raw_relative_syntax(requested: &str) -> Result<(), PathRejectReason> {
    if requested.trim().is_empty() {
        return Err(PathRejectReason::Empty);
    }
    if requested.contains('\0') {
        return Err(PathRejectReason::NullByte);
    }
    if is_device_path(requested) {
        return Err(PathRejectReason::DevicePath);
    }
    if is_network_path(requested) {
        return Err(PathRejectReason::NetworkPath);
    }
    if is_absolute_syntax(requested) {
        return Err(PathRejectReason::AbsolutePath);
    }
    if requested.contains(':') {
        return Err(PathRejectReason::AlternateDataStream);
    }
    for part in requested.split(['/', '\\']) {
        if part == ".." {
            return Err(PathRejectReason::TraversalEscape);
        }
        if is_reserved_windows_device_name(part) {
            return Err(PathRejectReason::ReservedDeviceName);
        }
    }
    Ok(())
}

/// The syntax checks on an absolute path, made before any filesystem touch.
pub fn validate_absolute_syntax(requested: &str) -> Result<(), PathRejectReason> {
    if requested.trim().is_empty() {
        return Err(PathRejectReason::Empty);
    }
    if requested.contains('\0') {
        return Err(PathRejectReason::NullByte);
    }
    if is_device_path(requested) {
        return Err(PathRejectReason::DevicePath);
    }
    if is_network_path(requested) {
        return Err(PathRejectReason::NetworkPath);
    }
    if has_ads_colon(requested) {
        return Err(PathRejectReason::AlternateDataStream);
    }
    for part in requested.split(['/', '\\']) {
        if is_reserved_windows_device_name(part) {
            return Err(PathRejectReason::ReservedDeviceName);
        }
    }
    Ok(())
}

/// Validates an absolute path for read-only asset access (no NTLM UNC, no device paths,
/// no ADS, no server internal state files).
pub fn validate_absolute_read_path(
    requested: &str,
    workspace_root: Option<&Path>,
    internal: &ServerInternalDirs<'_>,
) -> Result<PathBuf, PathRejectReason> {
    validate_absolute_syntax(requested)?;
    let path = Path::new(requested);
    let canon = canonicalize_strip_verbatim(path).map_err(|_| PathRejectReason::NotFound)?;
    if is_server_internal_path(&canon, internal) {
        return Err(PathRejectReason::ServerInternalPath);
    }
    if let Some(root) = workspace_root {
        let root_canon =
            canonicalize_strip_verbatim(root).map_err(|_| PathRejectReason::NotFound)?;
        if !is_within_root(&root_canon, &canon) {
            return Err(PathRejectReason::SymlinkOrJunctionEscape);
        }
    }
    Ok(canon)
}

pub fn is_device_path(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    [
        b"\\\\.\\", b"\\\\?\\", b"//./", b"//?/", b"\\\\./", b"\\\\?/", b"\\??\\",
    ]
    .iter()
    .any(|prefix| bytes.starts_with(*prefix))
}

pub fn is_network_path(raw: &str) -> bool {
    if is_device_path(raw) {
        return false;
    }
    raw.starts_with(r"\\") || raw.starts_with("//")
}

pub fn is_absolute_syntax(raw: &str) -> bool {
    if raw.starts_with('/') || raw.starts_with('\\') {
        return true;
    }
    let bytes = raw.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn has_ads_colon(raw: &str) -> bool {
    let rest = {
        let bytes = raw.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            &raw[2..]
        } else {
            raw
        }
    };
    rest.contains(':')
}

pub(crate) fn is_reserved_windows_device_name(segment: &str) -> bool {
    let trimmed = segment.trim_end_matches([' ', '.']);
    if trimmed.is_empty() {
        return false;
    }
    let stem = trimmed.split('.').next().unwrap_or(trimmed);
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

pub fn canonicalize_strip_verbatim(path: &Path) -> std::io::Result<PathBuf> {
    let canon = fs::canonicalize(path)?;
    Ok(strip_verbatim_prefix(&canon))
}

fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    path.to_path_buf()
}

fn resolve_existing_or_dangling(path: &Path) -> Result<PathBuf, PathRejectReason> {
    match canonicalize_strip_verbatim(path) {
        Ok(canon) => Ok(canon),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            // Check symlink_metadata so a dangling symlink or junction is rejected rather than skipped.
            if fs::symlink_metadata(path).is_ok() {
                return Err(PathRejectReason::SymlinkOrJunctionEscape);
            }
            let mut missing_tail: Vec<std::ffi::OsString> = Vec::new();
            let mut current = path.to_path_buf();
            while !current.exists() {
                if fs::symlink_metadata(&current).is_ok() {
                    return Err(PathRejectReason::SymlinkOrJunctionEscape);
                }
                let Some(name) = current.file_name() else {
                    return Err(PathRejectReason::NotFound);
                };
                missing_tail.push(name.to_os_string());
                if !current.pop() {
                    return Err(PathRejectReason::NotFound);
                }
            }
            let mut resolved =
                canonicalize_strip_verbatim(&current).map_err(|_| PathRejectReason::Io)?;
            for seg in missing_tail.into_iter().rev() {
                resolved.push(seg);
            }
            Ok(resolved)
        }
        Err(_) => Err(PathRejectReason::Io),
    }
}

pub fn is_within_root(root: &Path, candidate: &Path) -> bool {
    let root_parts = normalized_components(root);
    let cand_parts = normalized_components(candidate);
    if cand_parts.len() < root_parts.len() {
        return false;
    }
    root_parts
        .iter()
        .zip(cand_parts.iter())
        .all(|(r, c)| component_eq(r, c))
}

fn normalized_components(path: &Path) -> Vec<String> {
    path.components()
        .filter_map(|c| match c {
            Component::Prefix(p) => Some(p.as_os_str().to_string_lossy().into_owned()),
            Component::RootDir => Some("/".to_string()),
            Component::Normal(n) => Some(n.to_string_lossy().into_owned()),
            Component::CurDir => None,
            Component::ParentDir => Some("..".to_string()),
        })
        .collect()
}

fn component_eq(left: &str, right: &str) -> bool {
    if cfg!(windows) {
        left.to_lowercase() == right.to_lowercase()
    } else {
        left == right
    }
}

pub fn is_server_internal_path(candidate: &Path, internal: &ServerInternalDirs<'_>) -> bool {
    if let Some(secrets) = internal.secrets_dir {
        let secrets_canon =
            canonicalize_strip_verbatim(secrets).unwrap_or_else(|_| secrets.to_path_buf());
        if is_within_root(&secrets_canon, candidate) {
            return true;
        }
    }
    if let Some(state_dir) = internal.state_dir {
        let state_canon =
            canonicalize_strip_verbatim(state_dir).unwrap_or_else(|_| state_dir.to_path_buf());
        if let Some(parent) = candidate.parent()
            && is_within_root(&state_canon, parent)
            && is_within_root(parent, &state_canon)
            && let Some(name) = candidate.file_name().and_then(|n| n.to_str())
        {
            let lower = name.to_ascii_lowercase();
            if lower.contains(".sqlite") {
                return true;
            }
        }
    }
    let raw = candidate.to_string_lossy();
    raw == "/dev/fd" || raw.starts_with("/dev/fd/")
}

/// Which file a handle holds, whatever name opened it.
#[cfg(windows)]
fn identity(file: &fs::File) -> Option<(u64, u64)> {
    let found = winapi_util::file::information(file).ok()?;
    Some((found.volume_serial_number(), found.file_index()))
}

#[cfg(unix)]
fn identity(file: &fs::File) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt as _;
    let found = file.metadata().ok()?;
    Some((found.dev(), found.ino()))
}

/// Whether an open file is one of the server's own: anything under `secrets`,
/// or a database beside it. Other hard links stay readable.
pub fn is_server_internal_file(file: &fs::File, state_dir: &Path) -> bool {
    let Some(wanted) = identity(file) else {
        return true;
    };
    let same =
        |path: &Path| fs::File::open(path).ok().and_then(|own| identity(&own)) == Some(wanted);
    let database = |path: &Path| {
        path.file_name()
            .is_some_and(|name| name.to_string_lossy().contains(".sqlite"))
    };
    if fs::read_dir(state_dir).is_ok_and(|entries| {
        entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .any(|path| database(&path) && same(&path))
    }) {
        return true;
    }
    let mut folders = vec![state_dir.join("secrets")];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                folders.push(entry.path());
            } else if same(&entry.path()) {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        std::env::temp_dir().join(format!("ocean-path-safety-{name}-{nanos}"))
    }

    #[test]
    fn multibyte_path_prefix_does_not_panic() {
        assert!(!is_device_path("abcé"));
        assert_eq!(validate_raw_relative_syntax("abcé.txt"), Ok(()));
    }

    #[test]
    fn rejects_traversal_absolute_unc_device_ads_reserved_and_case_escapes()
    -> Result<(), Box<dyn std::error::Error>> {
        let base = temp_root("matrix");
        let root = base.join("Workspace");
        let outside = base.join("Outside");
        let state = base.join("State");
        let secrets = state.join("secrets");
        fs::create_dir_all(&root)?;
        fs::create_dir_all(&outside)?;
        fs::create_dir_all(&secrets)?;
        fs::write(root.join("ok.txt"), "hello")?;
        fs::write(outside.join("secret.txt"), "nope")?;
        fs::write(secrets.join("server-signing-key.bin"), b"key")?;
        fs::write(state.join("statev2.sqlite"), b"db")?;
        let internal = ServerInternalDirs {
            state_dir: Some(&state),
            secrets_dir: Some(&secrets),
        };

        // Valid relative file (including mixed case on Windows).
        let (resolved, rel) = resolve_confined_read_path(&root, "ok.txt", &internal)?;
        assert_eq!(rel, "ok.txt");
        assert!(resolved.ends_with("ok.txt"));
        if cfg!(windows) {
            let (case_ok, _) = resolve_confined_read_path(&root, "OK.TXT", &internal)?;
            assert!(is_within_root(
                &canonicalize_strip_verbatim(&root)?,
                &case_ok
            ));
        }

        // Prefix-collision sibling folder check (Workspace vs Workspace2).
        let sibling = base.join("Workspace2");
        fs::create_dir_all(&sibling)?;
        assert!(!is_within_root(&root, &sibling.join("a.txt")));

        // Traversal escapes.
        for bad in [
            "../Outside/secret.txt",
            r"..\Outside\secret.txt",
            "sub/../../Outside/secret.txt",
            r"sub\..\..\Outside\secret.txt",
            "..",
        ] {
            assert_eq!(
                resolve_confined_read_path(&root, bad, &internal),
                Err(PathRejectReason::TraversalEscape),
                "expected traversal rejection for {bad}"
            );
        }

        // Absolute paths.
        let abs_str = outside.join("secret.txt").to_string_lossy().into_owned();
        for bad in [
            abs_str.as_str(),
            r"C:\Windows\System32\drivers\etc\hosts",
            "/etc/passwd",
            r"\Windows",
        ] {
            assert_eq!(
                resolve_confined_read_path(&root, bad, &internal),
                Err(PathRejectReason::AbsolutePath),
                "expected absolute rejection for {bad}"
            );
        }

        // UNC / network paths.
        for bad in [r"\\attacker\share\file.txt", "//attacker/share/file.txt"] {
            assert_eq!(
                resolve_confined_read_path(&root, bad, &internal),
                Err(PathRejectReason::NetworkPath),
                "expected network rejection for {bad}"
            );
        }

        // Device paths.
        for bad in [
            r"\\.\pipe\something",
            r"\\?\C:\Windows\win.ini",
            "//./PhysicalDrive0",
            r"\??\C:\x",
        ] {
            assert_eq!(
                resolve_confined_read_path(&root, bad, &internal),
                Err(PathRejectReason::DevicePath),
                "expected device rejection for {bad}"
            );
        }

        // Alternate data streams.
        for bad in [
            "ok.txt:Zone.Identifier",
            "ok.txt:$DATA",
            r"sub\a.txt:hidden",
        ] {
            assert_eq!(
                resolve_confined_read_path(&root, bad, &internal),
                Err(PathRejectReason::AlternateDataStream),
                "expected ADS rejection for {bad}"
            );
        }

        // Reserved Windows device names.
        for bad in ["CON", "nul.txt", "aux", "COM1.log", "LPT9"] {
            assert_eq!(
                resolve_confined_read_path(&root, bad, &internal),
                Err(PathRejectReason::ReservedDeviceName),
                "expected reserved device rejection for {bad}"
            );
        }

        // Server internal paths refused even via absolute validation.
        assert_eq!(
            validate_absolute_read_path(
                &secrets.join("server-signing-key.bin").to_string_lossy(),
                None,
                &internal
            ),
            Err(PathRejectReason::ServerInternalPath)
        );
        assert_eq!(
            validate_absolute_read_path(
                &state.join("statev2.sqlite").to_string_lossy(),
                None,
                &internal
            ),
            Err(PathRejectReason::ServerInternalPath)
        );

        // Windows NTFS junction escape test (requires no admin privilege).
        #[cfg(windows)]
        {
            let junction = root.join("junc_out");
            let status = std::process::Command::new("cmd")
                .args([
                    "/C",
                    "mklink",
                    "/J",
                    &junction.to_string_lossy(),
                    &outside.to_string_lossy(),
                ])
                .output()?;
            if status.status.success() {
                assert_eq!(
                    resolve_confined_read_path(&root, "junc_out/secret.txt", &internal),
                    Err(PathRejectReason::SymlinkOrJunctionEscape)
                );
                assert_eq!(
                    resolve_confined_read_path(&root, r"JUNC_OUT\SECRET.TXT", &internal),
                    Err(PathRejectReason::SymlinkOrJunctionEscape)
                );
                let _ = fs::remove_dir(&junction);
            }
        }

        // Symlink escape test (works on Unix and Windows with Developer Mode).
        #[cfg(windows)]
        {
            let sym = root.join("sym_out.txt");
            if std::os::windows::fs::symlink_file(outside.join("secret.txt"), &sym).is_ok() {
                assert_eq!(
                    resolve_confined_read_path(&root, "sym_out.txt", &internal),
                    Err(PathRejectReason::SymlinkOrJunctionEscape)
                );
                let _ = fs::remove_file(&sym);
            }
        }

        let _ = fs::remove_dir_all(&base);
        Ok(())
    }
}
