//! What a message's attachments become for `agy`, as Node's
//! `buildAntigravityPrompt`. The message text already names every saved path,
//! so what `agy` cannot take stays a path.

use std::{io::Read, path::Path};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};

use crate::live::{ProviderConfig, attachments};

const MAX_IMAGE_BYTES: u64 = 10 * 1024 * 1024;
const MAX_AUDIO_BYTES: u64 = 20 * 1024 * 1024;
const MAX_TEXT_BYTES: u64 = 1024 * 1024;
const MAX_TOTAL_BYTES: u64 = 50 * 1024 * 1024;
/// `agy` rejects a prompt whose image and audio data exceeds 30 MiB.
const MAX_INLINE_MEDIA_BYTES: u64 = 30 * 1024 * 1024;

const IMAGE_TYPES: [&str; 4] = ["image/bmp", "image/jpeg", "image/png", "image/webp"];
const AUDIO_TYPES: [&str; 11] = [
    "audio/aac",
    "audio/flac",
    "audio/mp3",
    "audio/mpeg",
    "audio/mp4",
    "audio/m4a",
    "audio/x-m4a",
    "audio/ogg",
    "audio/wav",
    "audio/x-wav",
    "audio/webm",
];
const TEXT_TYPES: [&str; 8] = [
    "application/json",
    "application/ld+json",
    "application/javascript",
    "application/typescript",
    "application/xml",
    "application/yaml",
    "application/x-yaml",
    "application/x-sh",
];
const TEXT_EXTENSIONS: &str = "txt md mdx json jsonl yaml yml toml xml csv tsv js jsx mjs cjs \
    ts tsx html css scss less py rs go java kt swift c h cc cpp hpp cs rb php sh bash zsh sql \
    graphql svelte vue log diff patch ini conf";

fn is_text_name(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            let extension = extension.to_ascii_lowercase();
            TEXT_EXTENSIONS
                .split_ascii_whitespace()
                .any(|known| known == extension)
        })
}

/// The bytes' own image type, which wins over the one the upload named.
fn image_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]) {
        Some("image/png")
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else {
        None
    }
}

/// `None` for binary data and other encodings, which stay paths.
fn decode_text(bytes: &[u8]) -> Option<String> {
    let wide = |rest: &[u8], unit: fn([u8; 2]) -> u16| {
        let (pairs, odd) = rest.as_chunks::<2>();
        if !odd.is_empty() {
            return None;
        }
        String::from_utf16(&pairs.iter().map(|pair| unit(*pair)).collect::<Vec<_>>()).ok()
    };
    let text = match bytes {
        [0xff, 0xfe, rest @ ..] => wide(rest, u16::from_le_bytes)?,
        [0xfe, 0xff, rest @ ..] => wide(rest, u16::from_be_bytes)?,
        _ => {
            let rest = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes);
            std::str::from_utf8(rest).ok()?.to_string()
        }
    };
    (!text.contains('\0')).then_some(text)
}

fn read_at_most(path: &str, limit: u64) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(limit)
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// The content blocks sent after the message text. `capabilities` are the
/// agent's `promptCapabilities`.
pub fn attachment_blocks(
    config: &ProviderConfig,
    attached: &[Value],
    capabilities: &Value,
) -> Result<Vec<Value>, String> {
    let takes = |kind: &str| capabilities[kind] == true;
    let mut blocks = Vec::new();
    let (mut total, mut media) = (0u64, 0u64);
    for attachment in attached {
        let text = |key: &str| attachment[key].as_str().unwrap_or_default();
        let (kind, name) = (text("type"), text("name"));
        let mime = text("mimeType")
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let file = kind == "file";
        // The text already carries the path of a folded paste.
        let pasted = file && attachment["source"]["_tag"] == "pasted-text";
        let image = kind == "image" && IMAGE_TYPES.contains(&mime.as_str());
        let audio = file && AUDIO_TYPES.contains(&mime.as_str());
        let pdf = file && mime == "application/pdf";
        let text_file = file
            && (mime.starts_with("text/")
                || TEXT_TYPES.contains(&mime.as_str())
                || is_text_name(name));
        let path_only = (kind == "image" && (!image || !takes("image")))
            || (file
                && (pasted
                    || if audio {
                        !takes("audio")
                    } else {
                        !(pdf || text_file) || !takes("embeddedContext")
                    }));
        let unreadable = || format!("Could not read attachment '{name}'.");
        let invalid = || format!("Invalid attachment '{name}'.");
        let path = attachments::path(config, attachment).ok_or_else(invalid)?;
        let info = std::fs::metadata(&path).map_err(|_| unreadable())?;
        if !info.is_file() {
            return Err(unreadable());
        }
        if path_only {
            continue;
        }
        let size = info.len();
        let limit = if image {
            MAX_IMAGE_BYTES
        } else if audio {
            MAX_AUDIO_BYTES
        } else if pdf {
            MAX_TOTAL_BYTES
        } else {
            MAX_TEXT_BYTES
        };
        if file && (size > limit || total + size > MAX_TOTAL_BYTES) {
            continue;
        }
        if (image || audio) && size <= limit && media + size > MAX_INLINE_MEDIA_BYTES {
            continue;
        }
        total += size;
        if size > limit || total > MAX_TOTAL_BYTES {
            return Err(format!(
                "Image '{name}' is too large. Antigravity accepts images up to 10 MiB and 50 MiB of native attachments per message."
            ));
        }
        let uri = url::Url::from_file_path(&path)
            .map_err(|()| invalid())?
            .to_string();
        if pdf {
            blocks.push(json!({
                "type": "resource_link", "uri": uri, "name": name, "mimeType": mime, "size": size,
            }));
            continue;
        }
        let bytes = read_at_most(&path, limit + 1).map_err(|_| unreadable())?;
        let read = bytes.len() as u64;
        total = total - size + read;
        if image || audio {
            media += read;
        }
        if read > limit || total > MAX_TOTAL_BYTES || media > MAX_INLINE_MEDIA_BYTES {
            return Err(format!(
                "Attachment '{name}' changed while being read and is too large."
            ));
        }
        if image {
            let mime = image_type(&bytes).map_or(mime, String::from);
            blocks.push(
                json!({ "type": "image", "data": STANDARD.encode(&bytes), "mimeType": mime }),
            );
        } else if audio {
            blocks.push(
                json!({ "type": "audio", "data": STANDARD.encode(&bytes), "mimeType": mime }),
            );
        } else if let Some(decoded) = decode_text(&bytes) {
            blocks.push(json!({
                "type": "resource",
                "resource": { "uri": uri, "mimeType": mime, "text": decoded },
            }));
        } else {
            total -= read;
        }
    }
    Ok(blocks)
}
