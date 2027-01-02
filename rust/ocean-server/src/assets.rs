use std::{
    fs, io,
    path::{Path, PathBuf},
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;

use crate::{
    file_types::{self, encode_component},
    node_paths,
    path_safety::{self, ServerInternalDirs},
};

type HmacSha256 = Hmac<Sha256>;

pub(crate) const ASSET_SIGNING_SECRET_NAME: &str = "asset-access-signing-key.bin";
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileIdentity {
    device: u64,
    inode: u64,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn open_checked_asset(
    path: &Path,
    expected: Option<FileIdentity>,
) -> io::Result<(fs::File, FileIdentity)> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    #[cfg(target_os = "linux")]
    const FLAGS: i32 = 0x20000 | 0x800;
    #[cfg(target_os = "macos")]
    const FLAGS: i32 = 0x100 | 0x4;
    let identity = |metadata: &fs::Metadata| FileIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    };
    let before = fs::symlink_metadata(path)?;
    let before_identity = identity(&before);
    if !before.is_file()
        || before_identity.inode == 0
        || expected.is_some_and(|value| value != before_identity)
    {
        return Err(io::Error::other("invalid asset identity"));
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(FLAGS)
        .open(path)?;
    let opened = file.metadata()?;
    if !opened.is_file() || identity(&opened) != before_identity || fs::canonicalize(path)? != path
    {
        return Err(io::Error::other("invalid asset identity"));
    }
    let after = fs::symlink_metadata(path)?;
    if !after.is_file() || identity(&after) != before_identity {
        return Err(io::Error::other("invalid asset identity"));
    }
    Ok((file, before_identity))
}

/// A link or junction: following one can leave the folder or reach another machine.
pub(crate) fn is_link(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        std::os::windows::fs::MetadataExt::file_attributes(metadata) & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

/// Checks each part of a path as written, refusing links before anything
/// follows them, and returns where it really is.
#[cfg(windows)]
fn validate_windows_asset_path(path: &Path) -> io::Result<PathBuf> {
    use std::path::{Component, Prefix};
    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return Err(io::Error::other("asset path must be local"));
    };
    let Prefix::Disk(letter) = prefix.kind() else {
        return Err(io::Error::other("asset path must be local"));
    };
    if components.next() != Some(Component::RootDir) {
        return Err(io::Error::other("asset path must be absolute"));
    }
    let drive = format!("{}:\\", char::from(letter));
    if !ocean_windows::is_local_drive(Path::new(&drive)) {
        return Err(io::Error::other("asset volume is not local"));
    }
    let mut current = PathBuf::from(&drive);
    for component in components {
        let Component::Normal(part) = component else {
            return Err(io::Error::other("invalid asset path"));
        };
        let part = part
            .to_str()
            .ok_or_else(|| io::Error::other("invalid asset path"))?;
        if part.ends_with([' ', '.']) || part.contains(':') {
            return Err(io::Error::other("ambiguous asset path"));
        }
        current.push(part);
        if is_link(&fs::symlink_metadata(&current)?) {
            return Err(io::Error::other("asset reparse point refused"));
        }
    }
    path_safety::canonicalize_strip_verbatim(path)
}

#[cfg(not(windows))]
fn validate_windows_asset_path(path: &Path) -> io::Result<PathBuf> {
    path_safety::canonicalize_strip_verbatim(path)
}

#[cfg(windows)]
pub(crate) fn open_checked_asset(
    path: &Path,
    expected: Option<FileIdentity>,
) -> io::Result<(fs::File, FileIdentity)> {
    use std::os::windows::fs::OpenOptionsExt;
    // Another spelling (letter case, a short 8.3 name) names the same file.
    let long = validate_windows_asset_path(path)?;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(0x0020_0000)
        .open(path)?;
    let info = winapi_util::file::information(&file)?;
    let identity = FileIdentity {
        device: info.volume_serial_number(),
        inode: info.file_index(),
    };
    if !ocean_windows::is_ntfs(&file)?
        || !winapi_util::file::typ(&file)?.is_disk()
        || !file.metadata()?.is_file()
        || info.file_attributes() & 0x400 != 0
        || info.number_of_links() != 1
        || identity.inode == 0
        || expected.is_some_and(|v| v != identity)
    {
        return Err(io::Error::other("invalid asset identity"));
    }
    let final_path = ocean_windows::final_path(&file)?;
    let final_path = final_path.to_string_lossy();
    let Some(final_path) = final_path.strip_prefix(r"\\?\") else {
        return Err(io::Error::other("invalid asset location"));
    };
    if final_path.to_lowercase() != long.to_string_lossy().to_lowercase() {
        return Err(io::Error::other("invalid asset location"));
    }
    validate_windows_asset_path(path)?;
    Ok((file, identity))
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub(crate) fn open_checked_asset(
    _path: &Path,
    _expected: Option<FileIdentity>,
) -> io::Result<(fs::File, FileIdentity)> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "asset identity is not supported on this platform",
    ))
}

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn sign(key: &[u8], payload: &str) -> Result<String, String> {
    let mut mac = HmacSha256::new_from_slice(key).map_err(|e| e.to_string())?;
    mac.update(payload.as_bytes());
    Ok(URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes()))
}

fn verify(key: &[u8], payload: &str, signature: &str) -> bool {
    let (Ok(mut mac), Ok(signature)) = (
        HmacSha256::new_from_slice(key),
        URL_SAFE_NO_PAD.decode(signature),
    ) else {
        return false;
    };
    mac.update(payload.as_bytes());
    mac.verify_slice(&signature).is_ok()
}

/// What a link may serve. Node's claims, so both servers name things alike.
#[derive(Debug, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase"
)]
pub(crate) enum Claims {
    /// An HTML page and the files it loads from its folder.
    WorkspaceFile {
        workspace_root: String,
        base_relative_path: String,
        entry_file_name: String,
        expires_at: i64,
    },
    WorkspaceFileExact {
        workspace_root: String,
        relative_path: String,
        expires_at: i64,
    },
    /// One file, pinned to the file it was when the link was made.
    MediaFileExact {
        file_path: String,
        #[serde(default)]
        download: bool,
        device: String,
        inode: String,
        expires_at: i64,
    },
    Attachment {
        attachment_id: String,
        #[serde(default)]
        download: bool,
        file_name: Option<String>,
        mime_type: Option<String>,
        /// `mcp-app`: an app page, served with the bootstraps that host it.
        #[serde(skip_serializing_if = "Option::is_none")]
        render_intent: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        mcp_app_document_id: Option<String>,
        expires_at: i64,
    },
    ProjectFavicon {
        workspace_root: String,
        relative_path: Option<String>,
        expires_at: i64,
    },
    ProjectFaviconExternal {
        file_path: String,
        expires_at: i64,
    },
    ToolOutputImage {
        thread_id: String,
        item_id: String,
        index: u64,
        expires_at: i64,
    },
}

impl Claims {
    pub(crate) fn expires_at(&self) -> i64 {
        match self {
            Self::WorkspaceFile { expires_at, .. }
            | Self::WorkspaceFileExact { expires_at, .. }
            | Self::MediaFileExact { expires_at, .. }
            | Self::Attachment { expires_at, .. }
            | Self::ProjectFavicon { expires_at, .. }
            | Self::ProjectFaviconExternal { expires_at, .. }
            | Self::ToolOutputImage { expires_at, .. } => *expires_at,
        }
    }
}

pub(crate) fn signed_link(
    state_dir: &Path,
    claims: &Claims,
    file_name: &str,
) -> Result<String, String> {
    let token = sign_claims(state_dir, claims)?;
    Ok(format!(
        "/api/assets/{token}/{}",
        encode_component(file_name)
    ))
}

/// What a page that holds an app's proof shows it was served by this link:
/// the signature of `mcp-app-document:<the link's claims>`.
pub(crate) fn document_proof(state_dir: &Path, token: &str) -> Option<String> {
    let key =
        crate::auth::read_secret_key(&state_dir.join("secrets"), ASSET_SIGNING_SECRET_NAME).ok()?;
    let payload = token.split('.').next()?;
    sign(&key, &format!("mcp-app-document:{payload}")).ok()
}

/// Signs any claims with the asset key: `payload.signature`.
pub(crate) fn sign_claims<T: Serialize>(state_dir: &Path, claims: &T) -> Result<String, String> {
    let key = crate::auth::load_or_create_secret_key(
        &state_dir.join("secrets"),
        ASSET_SIGNING_SECRET_NAME,
    )
    .map_err(|e| e.to_string())?;
    let encoded = URL_SAFE_NO_PAD.encode(serde_json::to_vec(claims).map_err(|e| e.to_string())?);
    let signature = sign(&key, &encoded)?;
    Ok(format!("{encoded}.{signature}"))
}

/// The claims of a token this server signed. Serving only reads: without a key
/// no token can be valid.
pub(crate) fn verify_claims<T: serde::de::DeserializeOwned>(
    state_dir: &Path,
    token: &str,
) -> Option<T> {
    let key =
        crate::auth::read_secret_key(&state_dir.join("secrets"), ASSET_SIGNING_SECRET_NAME).ok()?;
    let mut parts = token.split('.');
    let (Some(encoded), Some(signature), None) = (parts.next(), parts.next(), parts.next()) else {
        return None;
    };
    if !verify(&key, encoded, signature) {
        return None;
    }
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(encoded).ok()?).ok()
}

/// The claims of a link that is signed and still in date.
pub(crate) fn read_claims(state_dir: &Path, token: &str) -> Option<Claims> {
    let claims: Claims = verify_claims(state_dir, token)?;
    (claims.expires_at() > now_ms()).then_some(claims)
}

/// Whether a file is one of the server's own, which no link may serve.
pub(crate) fn is_server_internal(state_dir: &Path, file: &Path) -> bool {
    // The long name of the file, so a short 8.3 spelling is not another file.
    let long = path_safety::canonicalize_strip_verbatim(file).unwrap_or_else(|_| file.into());
    let secrets = state_dir.join("secrets");
    path_safety::is_server_internal_path(
        &long,
        &ServerInternalDirs {
            state_dir: Some(state_dir),
            secrets_dir: Some(&secrets),
        },
    )
}

/// Node's `resolveCanonicalFile`: the file a path leads to, when it may be served.
pub(crate) fn canonical_file(state_dir: &Path, path: &Path) -> io::Result<Option<PathBuf>> {
    let Some(file) = node_paths::real_path(path)? else {
        return Ok(None);
    };
    if !fs::metadata(&file)?.is_file() || is_server_internal(state_dir, &file) {
        return Ok(None);
    }
    Ok(Some(file))
}

/// Node's `resolveCanonicalWorkspaceFile`: the file a path below a project
/// leads to, when it stays in the project. `preview` carries the folder an HTML
/// page was opened from and whether the request is for that page.
pub(crate) fn canonical_workspace_file(
    state_dir: &Path,
    root: &Path,
    relative_path: &str,
    preview: Option<(&str, bool)>,
) -> io::Result<Option<PathBuf>> {
    if node_paths::is_absolute(relative_path) {
        return Ok(None);
    }
    let requested = node_paths::resolve(root, relative_path);
    let asked = node_paths::relative(root, &requested);
    if asked.is_empty() || !node_paths::stays_inside(&asked) {
        return Ok(None);
    }
    let (Some(real_root), Some(file)) = (
        node_paths::real_path(root)?,
        node_paths::real_path(&requested)?,
    ) else {
        return Ok(None);
    };
    let inside = node_paths::relative(&real_root, &file);
    if inside.is_empty() || inside.starts_with("..") || node_paths::is_absolute(&inside) {
        return Ok(None);
    }
    if let Some((base, entry)) = preview {
        // The opened page's own folder may be hidden; nothing below it may.
        let below = node_paths::real_path(&node_paths::resolve(&real_root, base))?
            .map(|base| node_paths::relative(&base, &file));
        let outside = below
            .as_deref()
            .is_none_or(|below| below.starts_with("..") || node_paths::is_absolute(below));
        // Only the opened page may lead outside its folder; the files it loads may not.
        if outside && !entry {
            return Ok(None);
        }
        let checked = below.filter(|_| !outside).unwrap_or(inside);
        if !file_types::is_preview_dependency(&checked) {
            return Ok(None);
        }
    }
    if !fs::metadata(&file)?.is_file() || is_server_internal(state_dir, &file) {
        return Ok(None);
    }
    Ok(Some(file))
}

/// Node's `dev:ino:size:mtimeNs:ctimeNs`, which changes when the file does.
#[cfg(windows)]
pub(crate) fn file_revision(file: &fs::File) -> io::Result<String> {
    /// Windows counts from 1601 in steps of 100 nanoseconds.
    const EPOCH: i128 = 116_444_736_000_000_000;
    let info = winapi_util::file::information(file)?;
    let nanos = |time: i128| (time - EPOCH) * 100;
    Ok(format!(
        "{}:{}:{}:{}:{}",
        info.volume_serial_number(),
        info.file_index(),
        info.file_size(),
        nanos(i128::from(info.last_write_time().unwrap_or(0))),
        nanos(i128::from(ocean_windows::change_time(file)?)),
    ))
}

#[cfg(unix)]
pub(crate) fn file_revision(file: &fs::File) -> io::Result<String> {
    use std::os::unix::fs::MetadataExt;
    let info = file.metadata()?;
    Ok(format!(
        "{}:{}:{}:{}:{}",
        info.dev(),
        info.ino(),
        info.len(),
        i128::from(info.mtime()) * 1_000_000_000 + i128::from(info.mtime_nsec()),
        i128::from(info.ctime()) * 1_000_000_000 + i128::from(info.ctime_nsec()),
    ))
}

impl FileIdentity {
    pub(crate) fn parse(device: &str, inode: &str) -> Option<Self> {
        Some(Self {
            device: device.parse().ok()?,
            inode: inode.parse().ok()?,
        })
    }

    pub(crate) fn parts(self) -> (String, String) {
        (self.device.to_string(), self.inode.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

    fn scratch(name: &str) -> Result<PathBuf, Box<dyn std::error::Error + Send + Sync>> {
        Ok(std::env::temp_dir().join(format!("ocean-{name}-{}", crate::auth::random_uuid_v4()?)))
    }

    /// The link `assets.createUrl` gives a draft for a file of this folder.
    fn link(state: &Path, workspace: &Path, path: &str) -> Option<String> {
        let resource = crate::asset_links::decode(&serde_json::json!(
            {"_tag": "draft-workspace-file", "cwd": workspace, "path": path}
        ))?;
        let context = crate::asset_links::Context {
            state_dir: state,
            db_path: None,
        };
        let reply = crate::asset_links::create(&context, &resource).ok()?;
        Some(reply.get("relativeUrl")?.as_str()?.to_string())
    }

    fn read(state: &Path, url: &str) -> Option<Vec<u8>> {
        crate::asset_serve::linked_bytes(state, url)
    }

    #[test]
    #[cfg(windows)]
    fn windows_asset_links_use_file_identity_and_refuse_ambiguous_names() -> TestResult {
        let root = scratch("asset-windows")?;
        let workspace = root.join("workspace");
        let state = root.join("state");
        fs::create_dir_all(&workspace)?;
        fs::write(workspace.join("file.png"), b"original")?;
        assert!(validate_windows_asset_path(&workspace.join("file.png.")).is_err());
        assert!(validate_windows_asset_path(&workspace.join("file.png:stream")).is_err());
        assert!(validate_windows_asset_path(Path::new(r"\\?\C:\Windows\win.ini")).is_err());
        let url = link(&state, &workspace, "file.png").ok_or("no link")?;
        assert_eq!(read(&state, &url).as_deref(), Some(b"original".as_slice()));
        fs::hard_link(workspace.join("file.png"), workspace.join("hardlink.png"))?;
        assert!(
            link(&state, &workspace, "hardlink.png").is_none_or(|url| read(&state, &url).is_none())
        );
        let _ = fs::remove_dir_all(root);
        Ok(())
    }

    #[test]
    #[cfg(windows)]
    fn a_link_out_of_the_project_never_reaches_the_servers_own_files() -> TestResult {
        let root = scratch("asset-internal")?;
        let workspace = root.join("workspace");
        let state = root.join("state");
        fs::create_dir_all(&workspace)?;
        fs::create_dir_all(state.join("secrets"))?;
        fs::write(state.join("secrets/private.png"), b"secret")?;
        let junction = workspace.join("junction");
        let made = std::process::Command::new("cmd.exe")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(state.join("secrets"))
            .output()?;
        assert!(made.status.success(), "junction setup failed");
        assert_eq!(link(&state, &workspace, "junction/private.png"), None);
        fs::remove_dir(&junction)?;
        let _ = fs::remove_dir_all(root);
        Ok(())
    }

    #[test]
    #[cfg(windows)]
    fn asset_key_rejects_invalid_lengths() -> TestResult {
        let root = scratch("asset-key")?;
        ocean_windows::create_protected_directory(&root)?;
        std::io::Write::write_all(
            &mut ocean_windows::create_protected_file(&root.join(ASSET_SIGNING_SECRET_NAME))?,
            &[1u8],
        )?;
        let error = crate::auth::load_or_create_secret_key(&root, ASSET_SIGNING_SECRET_NAME)
            .err()
            .map(|error| error.kind());
        assert_eq!(error, Some(std::io::ErrorKind::InvalidData));
        let _ = fs::remove_dir_all(root);
        Ok(())
    }

    #[test]
    fn signed_asset_does_not_serve_a_replaced_file() -> TestResult {
        let root = scratch("asset-identity")?;
        let workspace = root.join("workspace");
        let state = root.join("state");
        fs::create_dir_all(&workspace)?;
        let file = workspace.join("file.png");
        fs::write(&file, b"original")?;
        let written = file.to_string_lossy();
        let url = link(&state, &workspace, &written).ok_or("no link")?;
        assert_eq!(read(&state, &url).as_deref(), Some(b"original".as_slice()));
        // A changed or cut signature, or changed claims, open nothing.
        let (token, name) = url
            .trim_start_matches("/api/assets/")
            .split_once('/')
            .ok_or("url")?;
        let (claims, signature) = token.split_once('.').ok_or("token")?;
        let flipped = if signature.starts_with('A') { "B" } else { "A" };
        for tampered in [
            format!("{claims}.{flipped}{}", &signature[1..]),
            format!("{claims}.{}", &signature[1..]),
            format!("{claims}x.{signature}"),
        ] {
            assert_eq!(
                read(&state, &format!("/api/assets/{tampered}/{name}")),
                None
            );
        }
        fs::rename(&file, workspace.join("previous.png"))?;
        fs::write(&file, b"replacement")?;
        assert_eq!(read(&state, &url), None);
        let _ = fs::remove_dir_all(root);
        Ok(())
    }
}
