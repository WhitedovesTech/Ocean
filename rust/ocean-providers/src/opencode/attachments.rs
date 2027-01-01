//! What a prompt carries of a message's attachments: Node's `promptText` and
//! `promptFiles` of the OpenCode 2 adapter.

use std::path::Path;

use serde_json::{Value, json};

use super::http::{OpenCodeHttpClient, OpenCodeHttpError};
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

/// An attached image the model reads itself.
#[derive(Debug, Clone)]
pub(crate) struct Image {
    path: String,
    name: String,
}

/// OpenCode refuses a whole prompt that names a missing file.
pub(crate) fn images(config: Option<&ProviderConfig>, attachments: &Value) -> Vec<Image> {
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
            Path::new(&path).is_file().then(|| Image {
                path,
                name: attachment["name"].as_str().unwrap_or_default().to_string(),
            })
        })
        .collect()
}

// OpenCode names the refused image only in this message.
const UNDECODABLE: &str = "Image could not be decoded: ";

/// Posts a prompt with its images. OpenCode refuses the whole of it, before
/// admitting it, over the first image it cannot decode, so it is sent again
/// without each one refused. Gives false, unsent, if `stopped` said to after a
/// refusal.
pub(crate) async fn post_prompt(
    client: &OpenCodeHttpClient,
    route: &str,
    body: &Value,
    mut images: Vec<Image>,
    stopped: impl Fn() -> bool,
) -> Result<bool, OpenCodeHttpError> {
    let mut left_out: Vec<String> = Vec::new();
    loop {
        let mut sent = body.clone();
        if !left_out.is_empty() {
            let notes = left_out.iter().map(|path| {
                format!("[The image saved at {path} was left out of this message because it could not be decoded.]")
            });
            let text = body["text"].as_str().unwrap_or_default();
            let parts: Vec<String> = std::iter::once(text.to_string())
                .chain(notes)
                .filter(|part| !part.is_empty())
                .collect();
            sent["text"] = json!(parts.join("\n\n"));
        }
        if !images.is_empty() {
            sent["files"] = images
                .iter()
                .map(|image| json!({ "uri": file_url(&image.path), "name": image.name }))
                .collect();
        }
        let Err(error) = client.request_json("POST", route, &[], Some(&sent)).await else {
            return Ok(true);
        };
        let OpenCodeHttpError::Status {
            status: 400,
            body: reply,
        } = &error
        else {
            return Err(error);
        };
        let reply: Value = serde_json::from_str(reply).unwrap_or_default();
        let named = reply["message"]
            .as_str()
            .and_then(|message| message.strip_prefix(UNDECODABLE));
        let refused = |image: &Image| named == Some(image.name.as_str());
        let count = images.iter().filter(|image| refused(image)).count();
        if reply["_tag"] != "InvalidRequestError" || count == 0 {
            return Err(error);
        }
        if stopped() {
            return Ok(false);
        }
        // Pasted images share a name; saved paths are unique, so the next
        // refusal is exact.
        if count > 1 && images.iter().any(|i| refused(i) && i.path != i.name) {
            for image in images.iter_mut().filter(|image| refused(image)) {
                image.name.clone_from(&image.path);
            }
            continue;
        }
        let (gone, kept): (Vec<_>, Vec<_>) = images.into_iter().partition(|image| refused(image));
        left_out.extend(gone.into_iter().map(|image| image.path));
        images = kept;
    }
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
