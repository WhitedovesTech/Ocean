//! What a prompt carries of a message's attachments: Node's `promptText` and
//! `promptFiles` of the OpenCode 2 adapter.

use std::path::Path;

use serde_json::{Value, json};

use crate::live::{ProviderConfig, attachments as saved};

fn is_native_image_mime(mime: &str) -> bool {
    matches!(
        mime.trim().to_ascii_lowercase().as_str(),
        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
    )
}

/// The message's text, naming where each attachment is saved.
pub(crate) fn prompt_text(config: Option<&ProviderConfig>, message: &Value) -> String {
    let text = message["text"].as_str().unwrap_or_default();
    let attachments = message["attachments"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    match config {
        Some(config) => saved::text_with_paths(config, text, attachments)
            .trim()
            .to_string(),
        None => text.trim().to_string(),
    }
}

/// The attached images the model reads itself. OpenCode refuses a whole prompt
/// that names a missing file.
pub(crate) fn images(config: Option<&ProviderConfig>, attachments: &Value) -> Vec<Value> {
    let Some(config) = config else {
        return Vec::new();
    };
    attachments
        .as_array()
        .into_iter()
        .flatten()
        .filter(|attachment| {
            attachment["type"] == "image"
                && is_native_image_mime(attachment["mimeType"].as_str().unwrap_or_default())
        })
        .filter_map(|attachment| {
            let path = saved::path(config, attachment)?;
            Path::new(&path)
                .is_file()
                .then(|| json!({ "uri": file_url(&path), "name": attachment["name"] }))
        })
        .collect()
}

fn file_url(path: &str) -> String {
    let raw = path.replace('\\', "/");
    let mut url = String::from("file://");
    if !raw.starts_with('/') {
        url.push('/');
    }
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b':' | b'-' | b'_' | b'.' | b'~') {
            url.push(byte as char);
        } else {
            url.push_str(&format!("%{byte:02X}"));
        }
    }
    url
}
