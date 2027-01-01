//! Storing chat attachments: the signed upload link, the upload itself, images
//! sent inline with a message, and dropping an upload that was never sent. As
//! Node's `AttachmentUpload.ts` and `assets.persistChatAttachments`.

use std::{
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError},
    time::{Duration, SystemTime},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{assets, attachments, file_types};

const UPLOAD_TTL_MS: i64 = 10 * 60_000;
const MAX_IMAGE_BYTES: u64 = 10 * 1024 * 1024;
pub(crate) const MAX_FILE_BYTES: u64 = 50 * 1024 * 1024;
pub(crate) const MAX_DIRECT_FILE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_DATA_URL_CHARS: usize = 14_000_000;
const UPLOAD_PREFIX: &str = "/api/attachments/upload";
const IMAGE_TYPES: [&str; 4] = ["image/gif", "image/jpeg", "image/png", "image/webp"];

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UploadClaims {
    version: u32,
    kind: String,
    #[serde(rename = "type")]
    attachment_type: String,
    attachment_id: String,
    name: String,
    mime_type: String,
    pub size_bytes: u64,
    expires_at: i64,
}

fn trimmed<'a>(value: &'a Value, key: &str, max: usize) -> Option<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty() && text.encode_utf16().count() <= max)
}

/// Whether the contract accepts the request; Node answers the rest with a defect.
pub(crate) fn accepts(tag: &str, payload: &Value) -> bool {
    match tag {
        "attachments.createUploadUrl" => {
            let size = payload.get("sizeBytes").and_then(Value::as_u64);
            let fits = |max| size.is_some_and(|size| (1..=max).contains(&size));
            trimmed(payload, "name", 255).is_some()
                && match payload.get("type").map(Value::as_str) {
                    None | Some(Some("image")) => {
                        payload
                            .get("mimeType")
                            .and_then(Value::as_str)
                            .is_some_and(|kind| IMAGE_TYPES.contains(&kind))
                            && fits(MAX_IMAGE_BYTES)
                    }
                    Some(Some("file")) => {
                        trimmed(payload, "mimeType", 100).is_some() && fits(MAX_DIRECT_FILE_BYTES)
                    }
                    _ => false,
                }
        }
        "attachments.delete" => trimmed(payload, "attachmentId", 256).is_some(),
        _ => {
            trimmed(payload, "threadId", usize::MAX).is_some()
                && trimmed(payload, "messageId", usize::MAX).is_some()
                && payload
                    .get("attachments")
                    .and_then(Value::as_array)
                    .is_some_and(|all| all.iter().all(is_image_upload))
        }
    }
}

fn is_image_upload(value: &Value) -> bool {
    value.get("type").and_then(Value::as_str) == Some("image")
        && trimmed(value, "name", 255).is_some()
        && trimmed(value, "mimeType", 100)
            .is_some_and(|kind| kind.to_ascii_lowercase().starts_with("image/"))
        && value
            .get("sizeBytes")
            .and_then(Value::as_u64)
            .is_some_and(|size| size <= MAX_IMAGE_BYTES)
        && trimmed(value, "dataUrl", MAX_DATA_URL_CHARS).is_some()
}

/// `.name` of a file, or `.bin` when the name gives none that is safe.
pub(crate) fn file_extension(name: &str) -> String {
    let extension = file_types::extension(name).to_ascii_lowercase();
    let safe = (2..=11).contains(&extension.len())
        && extension != ".part"
        && extension.bytes().skip(1).all(|b| b.is_ascii_alphanumeric());
    if safe { extension } else { ".bin".into() }
}

pub(crate) fn image_extension(mime_type: &str, name: &str) -> String {
    let by_type = match mime_type.to_ascii_lowercase().as_str() {
        "image/avif" => Some(".avif"),
        "image/bmp" => Some(".bmp"),
        "image/gif" => Some(".gif"),
        "image/heic" => Some(".heic"),
        "image/heif" => Some(".heif"),
        "image/jpeg" | "image/jpg" => Some(".jpg"),
        "image/png" => Some(".png"),
        "image/svg+xml" => Some(".svg"),
        "image/tiff" => Some(".tiff"),
        "image/webp" => Some(".webp"),
        _ => None,
    };
    if let Some(extension) = by_type {
        return extension.into();
    }
    let extension = file_types::extension(name.trim()).to_ascii_lowercase();
    let safe = [
        ".avif", ".bmp", ".gif", ".heic", ".heif", ".ico", ".jpeg", ".jpg", ".png", ".svg",
        ".tiff", ".webp",
    ];
    if safe.contains(&extension.as_str()) {
        extension
    } else {
        ".bin".into()
    }
}

/// Drops uploads that were never sent: after a day, half-written ones after an hour.
fn sweep(folder: &Path) {
    static LAST: Mutex<Option<SystemTime>> = Mutex::new(None);
    let now = SystemTime::now();
    {
        let mut last = LAST.lock().unwrap_or_else(PoisonError::into_inner);
        let recent = last.and_then(|at| now.duration_since(at).ok());
        if recent.is_some_and(|age| age < Duration::from_secs(15 * 60)) {
            return;
        }
        *last = Some(now);
    }
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let partial = name.ends_with(".part");
        if !partial && !name.starts_with("pending-") {
            continue;
        }
        let limit = Duration::from_secs(if partial { 3600 } else { 24 * 3600 });
        let old = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age > limit);
        if old {
            let _ = fs::remove_file(entry.path());
        }
    }
}

pub(crate) fn create_upload_url(state_dir: &Path, payload: &Value) -> Result<Value, Value> {
    sweep(&state_dir.join("attachments"));
    let attachment_type = payload
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("image");
    let written = trimmed(payload, "name", 255).unwrap_or("");
    let mime_type = trimmed(payload, "mimeType", 100).unwrap_or("");
    let file = attachment_type == "file";
    let svg = mime_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .eq_ignore_ascii_case("image/svg+xml");
    // The extension is how an SVG is recognised later.
    let name = if file && svg && !written.to_ascii_lowercase().ends_with(".svg") {
        format!("{written}.svg")
    } else {
        written.to_string()
    };
    let failed = |detail: String| {
        eprintln!("warning: attachment upload link: {detail}");
        json!({"_tag": "AttachmentUploadSigningKeyError", "cause": "The signing key failed."})
    };
    let uuid = crate::auth::random_uuid_v4().map_err(|error| failed(error.to_string()))?;
    let attachment_id = if file {
        let extension = file_extension(&name);
        format!("pending-{uuid}-{}", &extension[1..])
    } else {
        format!("pending-{uuid}")
    };
    let expires_at = assets::now_ms().saturating_add(UPLOAD_TTL_MS);
    let claims = UploadClaims {
        version: 1,
        kind: "attachment-upload".into(),
        attachment_type: attachment_type.into(),
        attachment_id: attachment_id.clone(),
        name,
        mime_type: mime_type.into(),
        size_bytes: payload
            .get("sizeBytes")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        expires_at,
    };
    let token = assets::sign_claims(state_dir, &claims).map_err(failed)?;
    Ok(json!({
        "attachmentId": attachment_id,
        "relativeUrl": format!("{UPLOAD_PREFIX}/{token}"),
        "expiresAt": expires_at,
    }))
}

pub(crate) fn upload_claims(state_dir: &Path, token: &str) -> Option<UploadClaims> {
    let claims: UploadClaims = assets::verify_claims(state_dir, token)?;
    (claims.version == 1
        && claims.kind == "attachment-upload"
        && claims.expires_at > assets::now_ms())
    .then_some(claims)
}

/// An upload being written: the parts go to a file of its own until all are there.
pub(crate) struct Upload {
    part: PathBuf,
    target: PathBuf,
    file: fs::File,
    expected: u64,
    received: u64,
}

impl Upload {
    pub(crate) fn start(state_dir: &Path, claims: &UploadClaims) -> io::Result<Self> {
        let extension = if claims.attachment_type == "file" {
            file_extension(&claims.name)
        } else {
            image_extension(&claims.mime_type, &claims.name)
        };
        let folder = state_dir.join("attachments");
        fs::create_dir_all(&folder)?;
        let name = format!("{}{extension}", claims.attachment_id);
        let unique = crate::auth::random_uuid_v4().map_err(io::Error::other)?;
        let part = folder.join(format!("{name}.{unique}.part"));
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&part)?;
        Ok(Self {
            part,
            target: folder.join(name),
            file,
            expected: claims.size_bytes,
            received: 0,
        })
    }

    /// Takes the next part; `false` once more than was announced has come.
    pub(crate) fn write(&mut self, chunk: &[u8]) -> io::Result<bool> {
        self.received += chunk.len() as u64;
        if self.received > self.expected {
            return Ok(false);
        }
        self.file.write_all(chunk)?;
        Ok(true)
    }

    /// Publishes without replacing: a stored attachment never changes.
    pub(crate) fn finish(mut self) -> Result<(), (u16, String)> {
        let failed = |_| (500, "Failed to persist upload.".to_string());
        if self.received != self.expected {
            return Err((
                400,
                format!(
                    "Body was {} bytes, expected {}.",
                    self.received, self.expected
                ),
            ));
        }
        self.file.flush().map_err(failed)?;
        match fs::hard_link(&self.part, &self.target) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                if same_contents(&self.part, &self.target).map_err(failed)? {
                    Ok(())
                } else {
                    Err((409, "Attachment already uploaded.".into()))
                }
            }
            // A volume without hard links.
            Err(_) => {
                let mut target = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&self.target)
                    .map_err(failed)?;
                let mut source = fs::File::open(&self.part).map_err(failed)?;
                io::copy(&mut source, &mut target).map_err(failed)?;
                Ok(())
            }
        }
    }
}

impl Drop for Upload {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.part);
    }
}

fn digest(path: &Path) -> io::Result<(u64, Vec<u8>)> {
    let mut file = fs::File::open(path)?;
    let mut hash = Sha256::new();
    let mut length = 0;
    let mut chunk = vec![0; 64 * 1024];
    loop {
        let read = file.read(&mut chunk)?;
        if read == 0 {
            return Ok((length, hash.finalize().to_vec()));
        }
        length += read as u64;
        hash.update(&chunk[..read]);
    }
}

fn same_contents(a: &Path, b: &Path) -> io::Result<bool> {
    Ok(digest(a)? == digest(b)?)
}

/// Removes an upload no message claimed; anything else is left alone.
pub(crate) fn delete_pending(state_dir: &Path, payload: &Value) -> Value {
    let id = trimmed(payload, "attachmentId", 256).unwrap_or("");
    if id.starts_with("pending-")
        && let Some(path) = attachments::path_by_id(state_dir, id)
    {
        let _ = fs::remove_file(&path);
        let mut text = path.into_os_string();
        text.push(".txt");
        let _ = fs::remove_file(text);
    }
    Value::Null
}

/// The thread's part of an attachment id.
pub(crate) fn thread_segment(thread_id: &str) -> Option<String> {
    let mut out = String::new();
    for c in thread_id.trim().to_lowercase().chars() {
        let c = if c.is_ascii_alphanumeric() || c == '_' {
            c
        } else {
            '-'
        };
        if c != '-' || !out.ends_with('-') {
            out.push(c);
        }
    }
    let edge = |c: char| c == '-' || c == '_';
    let cut: String = out.trim_matches(edge).chars().take(80).collect();
    let segment = cut.trim_end_matches(edge);
    match segment {
        "" => None,
        "pending" => Some("_pending".into()),
        other => Some(other.into()),
    }
}

/// The payload of `data:<type>;...;base64,<data>`.
fn data_url(url: &str) -> Option<(String, String)> {
    let url = url.trim();
    let rest = url
        .get(..5)
        .filter(|start| start.eq_ignore_ascii_case("data:"))
        .and_then(|_| url.get(5..))?;
    let (header, payload) = rest.split_once(',')?;
    if header.split(';').next()?.trim().is_empty() {
        return None;
    }
    let parts: Vec<&str> = header
        .split(';')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    let (first, last) = (parts.first()?, parts.last()?);
    if parts.len() < 2 || !last.eq_ignore_ascii_case("base64") || first.contains('=') {
        return None;
    }
    let payload: String = payload
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .collect();
    // Base64 characters in fours, with at most two `=` and only at the end.
    let body = payload.trim_end_matches('=');
    let shaped = !payload.is_empty()
        && payload.len().is_multiple_of(4)
        && payload.len() - body.len() <= 2
        && body
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/');
    shaped.then(|| (first.to_ascii_lowercase(), payload))
}

pub(crate) fn persist(state_dir: &Path, payload: &Value) -> Result<Value, Value> {
    let fail = |message: String| json!({"_tag": "PersistChatAttachmentsError", "message": message});
    let thread_id = trimmed(payload, "threadId", usize::MAX).unwrap_or("");
    let message_id = trimmed(payload, "messageId", usize::MAX).unwrap_or("");
    let empty = Vec::new();
    let uploads = payload
        .get("attachments")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    let mut stored = Vec::new();
    for (index, upload) in uploads.iter().enumerate() {
        let name = trimmed(upload, "name", 255).unwrap_or("");
        let mime_type = trimmed(upload, "mimeType", 100).unwrap_or("");
        let size = upload.get("sizeBytes").and_then(Value::as_u64).unwrap_or(0);
        let (_, data) = trimmed(upload, "dataUrl", MAX_DATA_URL_CHARS)
            .and_then(data_url)
            .filter(|(kind, _)| *kind == mime_type.to_lowercase())
            .ok_or_else(|| fail(format!("Attachment {name} has an invalid image payload.")))?;
        let bytes = STANDARD
            .decode(&data)
            .map_err(|_| fail(format!("Attachment {name} is not valid base64.")))?;
        if bytes.len() as u64 != size {
            return Err(fail(format!(
                "Attachment {name} size does not match its payload."
            )));
        }
        let segment = thread_segment(thread_id)
            .ok_or_else(|| fail("Could not allocate an attachment identifier.".into()))?;
        let digest = |bytes: &[u8]| -> String {
            Sha256::digest(bytes)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect()
        };
        // Retries keep their ids; changed bytes get new ones.
        let key = format!("{message_id}:{index}:{}", digest(&bytes));
        let hash = digest(json!([thread_id, key]).to_string().as_bytes());
        let id = format!(
            "{segment}-{}-{}-{}-{}-{}",
            &hash[..8],
            &hash[8..12],
            &hash[12..16],
            &hash[16..20],
            &hash[20..32]
        );
        let folder = state_dir.join("attachments");
        fs::create_dir_all(&folder)
            .and_then(|()| {
                fs::write(
                    folder.join(format!("{id}{}", image_extension(mime_type, name))),
                    &bytes,
                )
            })
            .map_err(|error| {
                eprintln!("warning: could not store an attachment: {error}");
                fail(format!("Could not persist attachment {name}."))
            })?;
        stored.push(json!({
            "type": "image", "id": id, "name": name, "mimeType": mime_type, "sizeBytes": size,
        }));
    }
    Ok(json!({"attachments": stored}))
}
