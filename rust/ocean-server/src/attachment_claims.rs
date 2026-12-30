//! Node's `AttachmentClaims`: an upload that is sent is copied to a name that
//! belongs to its thread. The pending upload stays for a retry.

use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
};

use serde_json::{Value, json};

use crate::{
    attachment_writes::{file_extension, image_extension, thread_segment},
    auth, file_types,
};

const MAX_ATTACHMENTS: usize = 100;
const MAX_TOTAL_IMAGE_BYTES: u64 = 80 * 1024 * 1024;
const SENT_IMAGE_TYPES: [&str; 4] = ["image/gif", "image/jpeg", "image/png", "image/webp"];

pub(crate) struct Claimed {
    pub attachments: Vec<Value>,
    pub paths: Vec<PathBuf>,
}

impl Claimed {
    /// Drops the copies whose attachment was not kept.
    pub(crate) fn release_all_but(&self, kept: &HashSet<String>) {
        for path in &self.paths {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let held = kept.iter().any(|id| name.starts_with(&format!("{id}.")));
            if !held {
                let _ = fs::remove_file(path);
            }
        }
    }
}

fn is_uuid(text: &str) -> bool {
    text.len() == 36
        && text.bytes().enumerate().all(|(at, byte)| match at {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

/// An attachment id is `<thread>-<uuid>` with an optional `-<extension>`.
fn parse_id(id: &str) -> Option<(&str, Option<&str>)> {
    if !id
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return None;
    }
    let segment_of = |head: &str| -> Option<usize> {
        let at = head.len().checked_sub(37)?;
        (at > 0 && head.as_bytes()[at] == b'-' && is_uuid(&head[at + 1..])).then_some(at)
    };
    if let Some(at) = segment_of(id) {
        return Some((&id[..at], None));
    }
    let (head, extension) = id.rsplit_once('-')?;
    if extension.is_empty() || extension.len() > 10 {
        return None;
    }
    segment_of(head).map(|at| (&head[..at], Some(extension)))
}

pub(crate) fn is_pending(attachment: &Value) -> bool {
    attachment["id"]
        .as_str()
        .and_then(parse_id)
        .is_some_and(|(segment, _)| segment.eq_ignore_ascii_case("pending"))
}

fn stored(folder: &Path, id: &str) -> Option<PathBuf> {
    let (_, extension) = parse_id(id)?;
    if let Some(extension) = extension {
        let path = folder.join(format!("{id}.{}", extension.to_ascii_lowercase()));
        return path.is_file().then_some(path);
    }
    [
        ".avif", ".bmp", ".gif", ".heic", ".heif", ".ico", ".jpeg", ".jpg", ".png", ".svg",
        ".tiff", ".webp", ".bin",
    ]
    .iter()
    .map(|extension| folder.join(format!("{id}{extension}")))
    .find(|path| path.is_file())
}

fn check_limits(attachments: &[Value]) -> Result<(), String> {
    if attachments.len() > MAX_ATTACHMENTS {
        return Err(format!(
            "You can attach up to {MAX_ATTACHMENTS} files per message or question response."
        ));
    }
    let images: u64 = attachments
        .iter()
        .filter(|attachment| {
            let mime = attachment["mimeType"]
                .as_str()
                .unwrap_or_default()
                .to_ascii_lowercase();
            attachment["type"] == "image" || SENT_IMAGE_TYPES.contains(&mime.as_str())
        })
        .filter_map(|attachment| attachment["sizeBytes"].as_u64())
        .sum();
    if images > MAX_TOTAL_IMAGE_BYTES {
        return Err(
            "Images can total up to 80 MiB per message or question response. Use smaller \
                    images or send fewer at once."
                .to_string(),
        );
    }
    let mut ids = HashSet::new();
    if !attachments
        .iter()
        .all(|attachment| ids.insert(attachment["id"].as_str()))
    {
        return Err("Duplicate attachment ids are not allowed.".to_string());
    }
    Ok(())
}

fn claim_one(
    folder: &Path,
    thread_id: &str,
    attachment: &Value,
    paths: &mut Vec<PathBuf>,
) -> Result<Value, String> {
    let name = attachment["name"].as_str().unwrap_or_default();
    let refused = |reason: &str| format!("Attachment '{name}' cannot be sent: {reason}.");
    let id = attachment["id"].as_str().unwrap_or_default();
    let extension = parse_id(id)
        .ok_or_else(|| refused("invalid attachment id"))?
        .1;
    let segment = thread_segment(thread_id).ok_or_else(|| refused("invalid thread id"))?;
    let current =
        stored(folder, id).ok_or_else(|| refused("attachment not found (removed or expired)"))?;
    let size = fs::metadata(&current)
        .map_err(|_| refused("attachment not found"))?
        .len();
    if Some(size) != attachment["sizeBytes"].as_u64() {
        return Err(refused("stored size does not match"));
    }
    let uuid = auth::random_uuid_v4().map_err(|_| refused("failed to create attachment id"))?;
    let final_id = match extension {
        Some(extension) => format!("{segment}-{uuid}-{}", extension.to_ascii_lowercase()),
        None => format!("{segment}-{uuid}"),
    };
    let mime = attachment["mimeType"]
        .as_str()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let svg = mime.split(';').next().unwrap_or_default().trim() == "image/svg+xml"
        || name.to_ascii_lowercase().ends_with(".svg");
    let name_out =
        if attachment["type"] == "file" && svg && !name.to_ascii_lowercase().ends_with(".svg") {
            format!("{name}.svg")
        } else {
            name.to_string()
        };
    let stored_as = current
        .extension()
        .map(|found| format!(".{}", found.to_string_lossy()))
        .unwrap_or_default();
    // A kind of attachment this server does not know has no place to be stored.
    let expected = match attachment["type"].as_str() {
        Some("image") => Some(image_extension(&mime, &name_out)),
        Some("file") => Some(file_extension(&name_out)),
        _ => None,
    };
    if expected.as_ref() != Some(&stored_as) {
        return Err(refused("attachment type does not match the upload"));
    }
    // Node also writes a text copy of these, which is not ported.
    if [".docx", ".pptx", ".xlsx"].contains(
        &file_types::extension(&name_out)
            .to_ascii_lowercase()
            .as_str(),
    ) {
        return Err(refused("Ocean cannot read Office documents yet"));
    }
    let target = folder.join(format!("{final_id}{stored_as}"));
    fs::copy(&current, &target)
        .map_err(|_| format!("Failed to claim attachment '{name}' for this thread."))?;
    paths.push(target);
    let mut out = attachment.clone();
    out["id"] = json!(final_id);
    out["name"] = json!(name_out);
    out["mimeType"] = json!(mime);
    Ok(out)
}

/// The attachments as the thread will hold them.
pub(crate) fn claim(
    state_dir: &Path,
    thread_id: &str,
    attachments: &[Value],
) -> Result<Claimed, String> {
    check_limits(attachments)?;
    let folder = state_dir.join("attachments");
    let mut claimed = Claimed {
        attachments: Vec::new(),
        paths: Vec::new(),
    };
    for attachment in attachments {
        if !is_pending(attachment) {
            claimed.attachments.push(attachment.clone());
            continue;
        }
        match claim_one(&folder, thread_id, attachment, &mut claimed.paths) {
            Ok(out) => claimed.attachments.push(out),
            Err(error) => {
                claimed.release_all_but(&HashSet::new());
                return Err(error);
            }
        }
    }
    Ok(claimed)
}

/// `remapComposerContextAttachments`.
pub(crate) fn remap_context(context: &mut Value, before: &[Value], after: &[Value]) {
    let Some(records) = context["records"].as_array_mut() else {
        return;
    };
    for record in records {
        if record["kind"] != "image" && record["kind"] != "file" {
            continue;
        }
        let renamed = before
            .iter()
            .position(|attachment| attachment["id"] == record["attachmentId"])
            .and_then(|at| after.get(at));
        if let Some(attachment) = renamed {
            record["attachmentId"] = attachment["id"].clone();
        }
    }
}
