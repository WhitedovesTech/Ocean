//! Attachment preparation for OpenCode 2 prompts matching
//! `packages/provider-opencode/src/server/OpenCodeRuntime.ts` (`toOpenCodeFileParts`).

use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const OPENCODE_NATIVE_FILE_PART_MAX_BYTES: u64 = 20 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentDescriptor {
    pub r#type: String,
    pub name: String,
    pub mime_type: String,
    pub size_bytes: u64,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub is_pasted_text: bool,
}

pub fn is_native_image_mime(mime: &str) -> bool {
    matches!(
        mime.trim().to_ascii_lowercase().as_str(),
        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
    )
}

pub fn is_native_file_part(mime: &str, size_bytes: u64) -> bool {
    if size_bytes > OPENCODE_NATIVE_FILE_PART_MAX_BYTES {
        return false;
    }
    let normalized = mime.trim().to_ascii_lowercase();
    is_native_image_mime(&normalized)
        || normalized == "text/plain"
        || normalized == "application/pdf"
}

/// Sniffs image MIME type from leading magic bytes so Anthropic/OpenAI APIs do not reject mismatches.
pub fn sniff_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && bytes[..8] == [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a] {
        return Some("image/png");
    }
    if bytes.len() >= 3 && bytes[..3] == [0xff, 0xd8, 0xff] {
        return Some("image/jpeg");
    }
    if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    None
}

/// Encodes a local path as a `file://` URL.
pub fn path_to_file_url(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    let mut out = String::from("file://");
    if !raw.starts_with('/') {
        out.push('/');
    }
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b':' | b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Converts attachments into OpenCode native `file` prompt parts.
pub fn to_opencode_file_parts(attachments: &[AttachmentDescriptor]) -> Vec<Value> {
    let mut parts = Vec::new();
    for att in attachments {
        if att.r#type == "file" && att.is_pasted_text {
            continue;
        }
        if !is_native_file_part(&att.mime_type, att.size_bytes) {
            continue;
        }
        let Some(path_str) = att.path.as_deref().filter(|p| !p.trim().is_empty()) else {
            continue;
        };
        let path = Path::new(path_str);
        let mime = if is_native_image_mime(&att.mime_type)
            && let Ok(bytes) = std::fs::read(path)
            && let Some(sniffed) = sniff_image_mime(&bytes)
        {
            sniffed.to_string()
        } else {
            att.mime_type.clone()
        };
        parts.push(json!({
            "type": "file",
            "mime": mime,
            "filename": att.name,
            "url": path_to_file_url(path),
        }));
    }
    parts
}

/// Appends non-inline attachment paths to prompt text when they cannot be sent natively.
pub fn append_attachment_paths(text: &str, attachments: &[AttachmentDescriptor]) -> String {
    let extras: Vec<String> = attachments
        .iter()
        .filter(|att| !is_native_file_part(&att.mime_type, att.size_bytes) || att.is_pasted_text)
        .filter_map(|att| {
            att.path
                .as_deref()
                .filter(|p| !p.trim().is_empty())
                .map(|p| format!("- {} ({p})", att.name))
        })
        .collect();
    if extras.is_empty() {
        return text.to_string();
    }
    if text.trim().is_empty() {
        format!("Attached files:\n{}", extras.join("\n"))
    } else {
        format!("{text}\n\nAttached files:\n{}", extras.join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniffs_images_and_filters_oversized_or_pasted_attachments() {
        assert_eq!(
            sniff_image_mime(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]),
            Some("image/png")
        );
        assert_eq!(
            sniff_image_mime(&[0xff, 0xd8, 0xff, 0xe0]),
            Some("image/jpeg")
        );
        assert_eq!(sniff_image_mime(b"GIF89a"), Some("image/gif"));
        assert_eq!(sniff_image_mime(b"RIFF\0\0\0\0WEBP"), Some("image/webp"));
        assert!(!is_native_file_part(
            "image/png",
            OPENCODE_NATIVE_FILE_PART_MAX_BYTES + 1
        ));

        let atts = vec![
            AttachmentDescriptor {
                r#type: "file".into(),
                name: "pasted.txt".into(),
                mime_type: "text/plain".into(),
                size_bytes: 10,
                path: Some("/tmp/pasted.txt".into()),
                is_pasted_text: true,
            },
            AttachmentDescriptor {
                r#type: "file".into(),
                name: "doc.pdf".into(),
                mime_type: "application/pdf".into(),
                size_bytes: 100,
                path: Some("/tmp/doc one.pdf".into()),
                is_pasted_text: false,
            },
        ];
        let parts = to_opencode_file_parts(&atts);
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0]["url"], "file:///tmp/doc%20one.pdf");
        let text = append_attachment_paths("hello", &atts);
        assert!(text.contains("pasted.txt (/tmp/pasted.txt)"));
    }
}
