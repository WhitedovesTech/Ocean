//! `assets.createUrl`: who may be given a link to which file, in the order of
//! Node's `ws.ts` and `AssetAccess.issueAssetUrl`.

use std::{
    io::{self, Read, Seek},
    path::{Path, PathBuf},
    time::Duration,
};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::{
    assets::{self, Claims},
    favicon::{self, Found, Refusal},
    file_types::{self, basename, extension},
    node_paths, preview_revisions,
    storage::Store,
    tool_images,
};

const TOKEN_TTL_MS: i64 = 60 * 60 * 1_000;
const BUCKET_MS: i64 = 30 * 60 * 1_000;
/// Node's name for the link it gives a project that has no icon.
const FAVICON_MISSING: &str = "project-favicon-missing";
const MAX_ICON_BYTES: u64 = 64 * 1024 * 1024;

pub(crate) struct Context<'a> {
    pub state_dir: &'a Path,
    pub db_path: Option<&'a Path>,
}

/// A request the contract accepts: its fields, trimmed, and nothing else.
pub(crate) struct Resource(Map<String, Value>);

impl Resource {
    fn text(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(Value::as_str)
    }

    fn required(&self, key: &str) -> &str {
        self.text(key).unwrap_or("")
    }

    fn tag(&self) -> &str {
        self.required("_tag")
    }

    fn download(&self) -> bool {
        self.text("disposition") == Some("attachment")
    }

    fn error(&self, tag: &str) -> Value {
        json!({"_tag": tag, "resource": self.0})
    }

    /// Why the failure happened, in words that name no server file.
    fn caused(&self, tag: &str, cause: &str) -> Value {
        json!({"_tag": tag, "resource": self.0, "cause": cause})
    }

    /// The same, keeping what the system said on the server's own output.
    fn failed(&self, tag: &str, detail: &dyn std::fmt::Display) -> Value {
        eprintln!("warning: {tag} {detail}");
        self.caused(tag, "The file system request failed.")
    }

    fn not_found(&self, checked_path: Option<&str>) -> Value {
        let mut error = self.error("AssetWorkspaceAssetNotFoundError");
        if let Some(path) = checked_path {
            error["checkedPath"] = path.into();
        }
        error
    }

    fn inspection(&self, error: &io::Error) -> Value {
        self.failed("AssetWorkspaceAssetInspectionError", error)
    }

    fn not_served(&self, what: &str) -> Value {
        self.caused(
            "AssetWorkspaceContextResolutionError",
            &format!("{what} cannot be opened yet."),
        )
    }
}

/// The contract's decoding of a request, or `None` when it does not fit.
pub(crate) fn decode(value: &Value) -> Option<Resource> {
    let source = value.as_object()?;
    let tag = source.get("_tag")?.as_str()?;
    let mut fields = Map::new();
    fields.insert("_tag".into(), tag.into());
    let mut text = |key: &str, max: usize, needed: bool| -> Option<()> {
        match source.get(key) {
            None => (!needed).then_some(()),
            Some(Value::String(written)) => {
                let trimmed = written.trim();
                if trimmed.is_empty() || trimmed.encode_utf16().count() > max {
                    return None;
                }
                fields.insert(key.into(), trimmed.into());
                Some(())
            }
            Some(_) => None,
        }
    };
    match tag {
        "media-file" | "workspace-file" => {
            text("threadId", usize::MAX, true)?;
            text("path", 4096, true)?;
        }
        "draft-workspace-file" => {
            text("cwd", 4096, true)?;
            text("path", 4096, true)?;
        }
        "attachment" => {
            text("attachmentId", 256, true)?;
            text("fileName", 255, false)?;
            text("mimeType", 100, false)?;
        }
        "tool-output-image" => {
            text("threadId", usize::MAX, true)?;
            text("itemId", usize::MAX, true)?;
            fields.insert("index".into(), source.get("index")?.as_u64()?.into());
        }
        "project-favicon" => {
            text("cwd", 4096, true)?;
            text("path", 1024, false)?;
            let hint = fields.get("path").and_then(Value::as_str);
            if hint.is_some_and(|path| !file_types::is_project_icon(path)) {
                return None;
            }
        }
        "native-app-icon" | "environment-theme-background" | "github-media" => {
            return Some(Resource(source.clone()));
        }
        _ => return None,
    }
    let choices: &[(&str, &[&str])] = match tag {
        "media-file" => &[("disposition", &["attachment"])],
        "draft-workspace-file" => &[("disposition", &["attachment"])],
        "attachment" => &[
            ("disposition", &["inline", "attachment"]),
            ("renderIntent", &["mcp-app"]),
        ],
        _ => &[],
    };
    for (key, allowed) in choices {
        if let Some(value) = source.get(*key) {
            if !value.as_str().is_some_and(|v| allowed.contains(&v)) {
                return None;
            }
            fields.insert((*key).into(), value.clone());
        }
    }
    if tag == "attachment"
        && let Some(value) = source.get("mcpAppDocumentId")
    {
        if !value.as_str().is_some_and(is_document_id) {
            return None;
        }
        fields.insert("mcpAppDocumentId".into(), value.clone());
    }
    if tag == "media-file"
        && let Some(value) = source.get("hostOnly")
    {
        if value != &Value::Bool(true) {
            return None;
        }
        fields.insert("hostOnly".into(), value.clone());
    }
    Some(Resource(fields))
}

/// The contract's UUID check, versions 1 to 8.
fn is_document_id(text: &str) -> bool {
    let shaped = text.len() == 36
        && text.bytes().enumerate().all(|(at, byte)| match at {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        });
    let only = |digit: u8| {
        text.bytes()
            .all(|byte| byte == b'-' || byte.eq_ignore_ascii_case(&digit))
    };
    shaped
        && (matches!(text.as_bytes()[14], b'1'..=b'8')
            && matches!(text.as_bytes()[19], b'8' | b'9' | b'a' | b'b' | b'A' | b'B')
            || only(b'0')
            || only(b'f'))
}

fn home() -> PathBuf {
    std::env::home_dir().unwrap_or_default()
}

pub(crate) fn expand_home(path: &str) -> String {
    let rest = match path {
        "~" => return home().to_string_lossy().into_owned(),
        _ => path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")),
    };
    match rest {
        Some(rest) => node_paths::resolve(&home(), rest)
            .to_string_lossy()
            .into_owned(),
        None => path.to_string(),
    }
}

/// `toHostDrivePath` on Windows: Git Bash writes `C:\x` as `/c/x`.
pub(crate) fn host_drive_path(path: &str) -> String {
    let bytes = path.as_bytes();
    if cfg!(windows)
        && bytes.len() >= 2
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && matches!(bytes.get(2), None | Some(b'/'))
    {
        return format!(
            "{}:/{}",
            char::from(bytes[1]).to_ascii_uppercase(),
            path.get(3..).unwrap_or("")
        );
    }
    path.to_string()
}

/// `normalizeWorkspaceRoot`: the folder as written, made absolute, when it is one.
fn workspace_root(resource: &Resource, written: &str) -> Result<PathBuf, Value> {
    let fail = |cause: &str| resource.caused("AssetWorkspaceRootNormalizationError", cause);
    let expanded = expand_home(written);
    // Node would sign in to the share to look; this server does not yet.
    if node_paths::is_network(&expanded) {
        return Err(fail("Projects on a network share cannot be opened yet."));
    }
    let current = std::env::current_dir().unwrap_or_default();
    let root = node_paths::resolve(&current, &expanded);
    match node_paths::real_path(&root) {
        Ok(Some(real)) if real.is_dir() => Ok(root),
        _ => Err(fail("The workspace folder does not exist.")),
    }
}

struct Finalized {
    claims: Claims,
    file_name: String,
    image_size: Option<(u32, u32)>,
    file_revision: Option<String>,
}

fn size_of_image(file: &mut std::fs::File) -> Option<(u32, u32)> {
    let mut head = Vec::new();
    file.take(file_types::IMAGE_HEADER_BYTES)
        .read_to_end(&mut head)
        .ok()?;
    file.rewind().ok()?;
    file_types::image_size(&head)
}

/// Node's `finalizeAbsoluteMediaFileAsset`: a link to one file, anywhere the
/// server may read.
fn media_link(
    context: &Context<'_>,
    resource: &Resource,
    requested: &str,
    expected: Option<&Path>,
    root: Option<&Path>,
    expires_at: i64,
) -> Result<Finalized, Value> {
    let current = std::env::current_dir().unwrap_or_default();
    let resolved = node_paths::resolve(&current, requested);
    // Resolving a network path signs in to its host with the user's
    // credentials, so only the thread's own project may be on a share.
    if node_paths::is_network(requested) {
        let inside = root.is_some_and(|root| {
            node_paths::stays_inside(&node_paths::relative(
                &node_paths::resolve(&current, &root.to_string_lossy()),
                &resolved,
            ))
        });
        return Err(if inside {
            resource.not_served("Files on a network share")
        } else {
            resource.not_found(Some(requested))
        });
    }
    let found = assets::canonical_file(context.state_dir, &resolved)
        .map_err(|error| resource.inspection(&error))?;
    // The caller pins the file it checked; a link swapped since is another file.
    let Some(file) = found.filter(|file| expected.is_none_or(|expected| expected == file)) else {
        return Err(resource.not_found(Some(requested)));
    };
    let written = file.to_string_lossy().into_owned();
    let download =
        matches!(resource.tag(), "media-file" | "draft-workspace-file") && resource.download();
    if !download && file_types::host_preview_type(extension(&written)).is_none() {
        return Err(resource.error("AssetPreviewTypeValidationError"));
    }
    let (mut opened, identity) = assets::open_checked_asset(&file, None).map_err(|error| {
        if error.kind() == io::ErrorKind::PermissionDenied {
            resource.inspection(&error)
        } else {
            resource.not_found(Some(requested))
        }
    })?;
    let revision = assets::file_revision(&opened).map_err(|error| resource.inspection(&error))?;
    let image_size = file_types::has_header_size(&written)
        .then(|| size_of_image(&mut opened))
        .flatten();
    let (device, inode) = identity.parts();
    Ok(Finalized {
        file_name: basename(&written).to_string(),
        claims: Claims::MediaFileExact {
            file_path: written,
            download,
            device,
            inode,
            expires_at,
        },
        image_size,
        file_revision: Some(revision),
    })
}

/// Node's `finalizeWorkspaceFileAsset`: a file named within the project.
fn project_file_link(
    context: &Context<'_>,
    resource: &Resource,
    root: &Path,
    expires_at: i64,
) -> Result<Finalized, Value> {
    let requested = resource.required("path");
    let relative = if node_paths::is_absolute(requested) {
        let current = std::env::current_dir().unwrap_or_default();
        node_paths::relative(root, &node_paths::resolve(&current, requested))
    } else {
        requested.to_string()
    };
    let outside = || {
        resource.caused(
            "AssetWorkspacePathValidationError",
            "Workspace file path must be relative to the project root.",
        )
    };
    if node_paths::is_absolute(&relative) {
        return Err(outside());
    }
    let absolute = node_paths::resolve(root, &relative);
    let relative = node_paths::relative(root, &absolute);
    if relative.is_empty() || !node_paths::stays_inside(&relative) {
        return Err(outside());
    }
    let draft_media = resource.tag() == "draft-workspace-file"
        && (resource.download()
            || file_types::is_audio_path(&relative)
            || file_types::is_video_path(&relative));
    if !draft_media && !file_types::is_preview_entry(&relative) {
        return Err(resource.error("AssetPreviewTypeValidationError"));
    }
    let inspect = |error: io::Error| resource.inspection(&error);
    let Some(file) = assets::canonical_workspace_file(context.state_dir, root, &relative, None)
        .map_err(inspect)?
    else {
        // A link out of the project gets the single-file grant an absolute path would.
        return match assets::canonical_file(context.state_dir, &absolute).map_err(inspect)? {
            Some(linked) => media_link(
                context,
                resource,
                &linked.to_string_lossy(),
                Some(&linked),
                Some(root),
                expires_at,
            ),
            None => Err(resource.not_found(None)),
        };
    };
    if draft_media {
        return media_link(
            context,
            resource,
            &file.to_string_lossy(),
            Some(&file),
            Some(root),
            expires_at,
        );
    }
    // The type served follows the file a link leads to, so that must be shown too.
    if !file_types::is_preview_entry(&file.to_string_lossy()) {
        return Err(resource.error("AssetPreviewTypeValidationError"));
    }
    let real_root = node_paths::real_path(root)
        .map_err(inspect)?
        .ok_or_else(|| {
            resource.caused(
                "AssetWorkspaceResolutionError",
                "The workspace folder does not exist.",
            )
        })?
        .to_string_lossy()
        .into_owned();
    let image_size = file_types::has_header_size(&relative)
        .then(|| assets::open_checked_asset(&file, None).ok())
        .flatten()
        .and_then(|(mut file, _)| size_of_image(&mut file));
    let file_name = basename(&relative).to_string();
    let lower = relative.to_lowercase();
    if !lower.ends_with(".html") && !lower.ends_with(".htm") {
        return Ok(Finalized {
            claims: Claims::WorkspaceFileExact {
                workspace_root: real_root,
                relative_path: relative,
                expires_at,
            },
            file_name,
            image_size,
            file_revision: None,
        });
    }
    let folder = relative
        .rsplit_once('/')
        .map_or(".", |(folder, _)| folder)
        .to_string();
    let revision = preview_revisions::revision(&real_root, &relative);
    Ok(Finalized {
        claims: Claims::WorkspaceFile {
            workspace_root: real_root,
            base_relative_path: folder,
            entry_file_name: file_name.clone(),
            expires_at,
        },
        file_name,
        image_size,
        file_revision: revision,
    })
}

struct Project {
    workspace_root: String,
    favicon_path: Option<String>,
}

fn database(context: &Context<'_>) -> rusqlite::Result<rusqlite::Connection> {
    let path = context.db_path.ok_or(rusqlite::Error::InvalidQuery)?;
    let connection =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    connection.busy_timeout(Duration::from_millis(250))?;
    Ok(connection)
}

/// The live project at a folder. Windows paths are case-insensitive, so another
/// spelling of the folder is the same project, as in Node's `ProjectStore`.
fn project_at(context: &Context<'_>, cwd: &str) -> rusqlite::Result<Option<Project>> {
    let connection = database(context)?;
    let mut statement = connection.prepare(
        "SELECT workspace_root, favicon_path FROM projection_projects WHERE deleted_at IS NULL",
    )?;
    let mut rows = statement
        .query_map([], |row| {
            Ok(Project {
                workspace_root: row.get(0)?,
                favicon_path: row.get(1)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let wanted = comparable_path(cwd);
    let found = rows
        .iter()
        .position(|project| project.workspace_root == cwd)
        .or_else(|| {
            rows.iter()
                .position(|project| comparable_path(&project.workspace_root) == wanted)
        });
    Ok(found.map(|at| rows.swap_remove(at)))
}

/// Node's `normalizeProjectPathForComparison`.
fn comparable_path(value: &str) -> String {
    let trimmed = value.trim();
    let bytes = trimmed.as_bytes();
    let drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    if drive || trimmed.starts_with(r"\\") {
        let path = trimmed.replace('/', "\\");
        path.trim_end_matches('\\').to_lowercase()
    } else if trimmed.len() > 1 {
        trimmed.trim_end_matches('/').to_string()
    } else {
        trimmed.to_string()
    }
}

/// The folder a thread's files are in: its worktree, else its project's folder.
fn thread_folder(context: &Context<'_>, resource: &Resource) -> Result<String, Value> {
    let unreadable = |error: &dyn std::fmt::Display| {
        resource.failed("AssetWorkspaceContextResolutionError", error)
    };
    let connection = database(context).map_err(|error| unreadable(&error))?;
    let (worktree, project): (Option<String>, String) = connection
        .query_row(
            "SELECT json_extract(payload_json, '$.worktreePath'), project_id
             FROM orchestration_v2_projection_threads WHERE thread_id = ?1",
            [resource.required("threadId")],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|error| unreadable(&error))?;
    match connection.query_row(
        "SELECT workspace_root FROM projection_projects
         WHERE project_id = ?1 AND deleted_at IS NULL",
        [project],
        |row| row.get::<_, String>(0),
    ) {
        Ok(root) => Ok(worktree.unwrap_or(root)),
        Err(rusqlite::Error::QueryReturnedNoRows) => {
            Err(resource.error("AssetWorkspaceContextNotFoundError"))
        }
        Err(error) => Err(unreadable(&error)),
    }
}

struct Icon {
    finalized: Finalized,
    source_path: Option<String>,
}

/// The link for a project's icon: the chosen one, or the one Node would find.
fn icon_link(context: &Context<'_>, resource: &Resource) -> Result<Icon, Value> {
    let cwd = resource.required("cwd");
    let project = project_at(context, cwd)
        .map_err(|error| resource.failed("AssetWorkspaceContextResolutionError", &error))?
        .ok_or_else(|| resource.error("AssetWorkspaceContextNotFoundError"))?;
    let configured = project.favicon_path.filter(|path| !path.trim().is_empty());
    let root = workspace_root(resource, cwd)?;
    let real_root = node_paths::real_path(&root).ok().flatten().ok_or_else(|| {
        resource.caused(
            "AssetWorkspaceResolutionError",
            "The project folder does not exist.",
        )
    })?;
    let not_found = || resource.error("AssetProjectFaviconNotFoundError");
    let unsupported = || resource.error("AssetPreviewTypeValidationError");
    let inspection =
        |error: &io::Error| resource.failed("AssetProjectFaviconInspectionError", error);
    let found =
        favicon::find(&real_root, configured.as_deref()).map_err(|refusal| match refusal {
            Refusal::NotServed => not_found(),
            Refusal::Unreadable => resource.caused(
                "AssetProjectFaviconResolutionError",
                "The project folder could not be searched.",
            ),
        })?;
    // Links of one half hour are alike, so clients can keep the image.
    let expires_at_bucket = (assets::now_ms() / BUCKET_MS + 2) * BUCKET_MS;
    let workspace_root = real_root.to_string_lossy().into_owned();
    let (source, external) = match found {
        Found::Nothing => {
            return Ok(Icon {
                finalized: Finalized {
                    claims: Claims::ProjectFavicon {
                        workspace_root,
                        relative_path: None,
                        expires_at: expires_at_bucket,
                    },
                    file_name: FAVICON_MISSING.into(),
                    image_size: None,
                    file_revision: None,
                },
                source_path: None,
            });
        }
        Found::InProject { relative } => (relative.to_string_lossy().into_owned(), false),
        Found::Chosen { written } => (written, true),
    };
    if !file_types::is_project_icon(&source) {
        return Err(unsupported());
    }
    let file = if external {
        assets::canonical_file(context.state_dir, Path::new(&source))
    } else {
        assets::canonical_workspace_file(context.state_dir, &root, &source, None)
    }
    .map_err(|error| inspection(&error))?
    .ok_or_else(not_found)?;
    // A link to an icon must lead to an image.
    if !file_types::is_project_icon(&file.to_string_lossy()) {
        return Err(unsupported());
    }
    let (opened, _) =
        assets::open_checked_asset(&file, None).map_err(|error| inspection(&error))?;
    let mut bytes = Vec::new();
    opened
        .take(MAX_ICON_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| inspection(&error))?;
    if bytes.len() as u64 > MAX_ICON_BYTES {
        return Err(resource.caused(
            "AssetProjectFaviconInspectionError",
            "The project icon is too large.",
        ));
    }
    let revision: String = Sha256::digest(&bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let file_name = format!("v{revision}-{}", basename(&source));
    Ok(Icon {
        finalized: Finalized {
            claims: if external {
                Claims::ProjectFaviconExternal {
                    file_path: file.to_string_lossy().into_owned(),
                    expires_at: expires_at_bucket,
                }
            } else {
                Claims::ProjectFavicon {
                    workspace_root,
                    relative_path: Some(source.clone()),
                    expires_at: expires_at_bucket,
                }
            },
            file_name,
            image_size: None,
            file_revision: None,
        },
        source_path: Some(source),
    })
}

fn attachment_link(
    context: &Context<'_>,
    resource: &Resource,
    expires_at: i64,
) -> Result<Finalized, Value> {
    let id = resource.required("attachmentId");
    let path = crate::attachments::path_by_id(context.state_dir, id)
        .ok_or_else(|| resource.error("AssetAttachmentNotFoundError"))?;
    let extension = crate::attachments::file_extension(id);
    let claimed = resource.text("mimeType");
    let video_type = claimed
        .map(|kind| kind.split(';').next().unwrap_or("").trim())
        .unwrap_or("");
    let video = video_type
        .to_ascii_lowercase()
        .strip_prefix("video/")
        .is_some_and(|rest| {
            !rest.is_empty()
                && rest
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "_!#$&^.+-".contains(c))
        });
    let inline = extension
        .as_deref()
        .filter(|_| resource.text("disposition") == Some("inline"))
        .and_then(|extension| file_types::host_preview_type(&format!(".{extension}")));
    let image_size = if extension.is_none() {
        node_paths::real_path(&path)
            .ok()
            .flatten()
            .and_then(|real| assets::open_checked_asset(&real, None).ok())
            .and_then(|(mut file, _)| size_of_image(&mut file))
    } else {
        None
    };
    let download = extension.is_some() && !video && inline.is_none();
    // A client-named type is kept only where it cannot make the bytes a document.
    let mime_type = inline.map(str::to_string).or_else(|| {
        if video {
            Some(video_type.to_string())
        } else {
            claimed.filter(|_| download).map(str::to_string)
        }
    });
    let app_page = resource.text("renderIntent") == Some("mcp-app") && inline == Some("text/html");
    // Stable links let reloads of an unchanged page reuse the cache.
    let expires_at = if mime_type.as_deref() == Some("text/html") {
        (expires_at + BUCKET_MS - 1) / BUCKET_MS * BUCKET_MS
    } else {
        expires_at
    };
    let file_name = resource.text("fileName").map_or_else(
        || basename(&path.to_string_lossy()).to_string(),
        str::to_string,
    );
    Ok(Finalized {
        claims: Claims::Attachment {
            attachment_id: id.to_string(),
            download,
            file_name: resource.text("fileName").map(str::to_string),
            mime_type,
            render_intent: app_page.then(|| "mcp-app".to_string()),
            mcp_app_document_id: app_page
                .then(|| resource.text("mcpAppDocumentId").map(str::to_string))
                .flatten(),
            expires_at,
        },
        file_name,
        image_size,
        file_revision: None,
    })
}

fn tool_image_link(
    context: &Context<'_>,
    resource: &Resource,
    expires_at: i64,
) -> Result<Finalized, Value> {
    let thread_id = resource.required("threadId");
    let item_id = resource.required("itemId");
    let index = resource.0.get("index").and_then(Value::as_u64).unwrap_or(0);
    let path = context.db_path.ok_or_else(|| resource.not_found(None))?;
    let item = Store::open(path)
        .and_then(|store| store.read_turn_item(thread_id, item_id))
        .map_err(|error| resource.failed("AssetWorkspaceAssetInspectionError", &error))?;
    let image = item
        .and_then(|item| tool_images::read(&item, index))
        .ok_or_else(|| resource.not_found(None))?;
    Ok(Finalized {
        file_name: format!(
            "image-{}.{}",
            index + 1,
            image.mime_type.trim_start_matches("image/")
        ),
        image_size: file_types::image_size(&image.bytes),
        claims: Claims::ToolOutputImage {
            thread_id: thread_id.to_string(),
            item_id: item_id.to_string(),
            index,
            expires_at,
        },
        file_revision: None,
    })
}

pub(crate) fn create(context: &Context<'_>, resource: &Resource) -> Result<Value, Value> {
    let expires_at = assets::now_ms().saturating_add(TOKEN_TTL_MS);
    let mut source_path = None;
    let finalized = match resource.tag() {
        "media-file" => {
            let written = resource.required("path");
            // An absolute local file needs no project; every other path is
            // read against the thread's own folder.
            let root = if node_paths::is_absolute(written) && !node_paths::is_network(written) {
                None
            } else {
                Some(thread_folder(context, resource)?)
            };
            let mut requested = expand_home(&host_drive_path(written));
            if !node_paths::is_absolute(&requested) {
                let root = root
                    .as_deref()
                    .ok_or_else(|| resource.error("AssetWorkspaceContextNotFoundError"))?;
                let root = workspace_root(resource, root)?;
                requested = node_paths::resolve(&root, &requested)
                    .to_string_lossy()
                    .into_owned();
            }
            media_link(
                context,
                resource,
                &requested,
                None,
                root.as_deref().map(Path::new),
                expires_at,
            )?
        }
        "workspace-file" => {
            let root = workspace_root(resource, &thread_folder(context, resource)?)?;
            project_file_link(context, resource, &root, expires_at)?
        }
        "draft-workspace-file" => {
            let cwd = resource.required("cwd");
            let written = resource.required("path");
            let host = if written.starts_with("~/") || written.starts_with("~\\") {
                expand_home(written)
            } else {
                host_drive_path(written)
            };
            if node_paths::is_absolute(&host) {
                media_link(
                    context,
                    resource,
                    &host,
                    None,
                    Some(Path::new(cwd)),
                    expires_at,
                )?
            } else {
                let root = workspace_root(resource, cwd)?;
                project_file_link(context, resource, &root, expires_at)?
            }
        }
        "attachment" => attachment_link(context, resource, expires_at)?,
        "tool-output-image" => tool_image_link(context, resource, expires_at)?,
        "project-favicon" => {
            let icon = icon_link(context, resource)?;
            source_path = icon.source_path;
            icon.finalized
        }
        _ => return Err(resource.not_served("These files")),
    };
    let url = assets::signed_link(context.state_dir, &finalized.claims, &finalized.file_name)
        .map_err(|error| resource.failed("AssetSigningKeyLoadError", &error))?;
    let proof = match &finalized.claims {
        Claims::Attachment {
            mcp_app_document_id: Some(_),
            ..
        } => url
            .strip_prefix("/api/assets/")
            .and_then(|link| link.split('/').next())
            .and_then(|token| assets::document_proof(context.state_dir, token)),
        _ => None,
    };
    let mut reply = json!({"relativeUrl": url, "expiresAt": finalized.claims.expires_at()});
    if let Some(proof) = proof {
        reply["mcpAppDocumentProof"] = proof.into();
    }
    if let Some(source) = source_path {
        reply["sourcePath"] = source.into();
    }
    if let Some((width, height)) = finalized.image_size {
        reply["imageDimensions"] = json!({"width": width, "height": height});
    }
    if let Some(revision) = finalized.file_revision {
        reply["fileRevision"] = revision.into();
    }
    Ok(reply)
}
