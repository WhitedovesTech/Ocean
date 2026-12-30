//! The pictures a tool call returned, read as `packages/shared/src/toolOutput.ts`
//! reads them.

use base64::{Engine, engine::general_purpose::STANDARD_NO_PAD};
use serde_json::Value;

const MAX_IMAGES: usize = 8;
/// `ceil(10 MiB / 3) * 4`.
const MAX_BASE64: usize = (10 * 1024 * 1024usize).div_ceil(3) * 4;
const TYPES: &[&str] = &["image/gif", "image/jpeg", "image/png", "image/webp"];

pub(crate) struct ToolImage {
    pub mime_type: String,
    pub bytes: Vec<u8>,
}

/// Raster types only, so agent SVG or HTML cannot be served inline.
fn block(value: &Value) -> Option<(String, Option<&str>)> {
    if value.get("type").and_then(Value::as_str) != Some("image") {
        return None;
    }
    let source = value.get("source").filter(|source| source.is_object());
    if source.is_some_and(|source| source.get("type").and_then(Value::as_str) != Some("base64")) {
        return None;
    }
    let (kind, data) = match source {
        Some(source) => (source.get("media_type"), source.get("data")),
        None => (value.get("mimeType"), value.get("data")),
    };
    let kind = kind?.as_str()?.to_ascii_lowercase();
    TYPES
        .contains(&kind.as_str())
        .then(|| (kind, data.and_then(Value::as_str)))
}

/// Node's `Buffer.from(data, "base64")`: what is not base64 is skipped.
fn decode(data: &str) -> Vec<u8> {
    let mut clean: Vec<u8> = data
        .bytes()
        .take_while(|&byte| byte != b'=')
        .filter_map(|byte| match byte {
            b'-' => Some(b'+'),
            b'_' => Some(b'/'),
            byte if byte.is_ascii_alphanumeric() || byte == b'+' || byte == b'/' => Some(byte),
            _ => None,
        })
        .collect();
    if clean.len() % 4 == 1 {
        clean.pop();
    }
    STANDARD_NO_PAD.decode(clean).unwrap_or_default()
}

/// The picture at `index` of a dynamic tool's output.
pub(crate) fn read(item: &Value, index: u64) -> Option<ToolImage> {
    if item.get("type").and_then(Value::as_str) != Some("dynamic_tool") {
        return None;
    }
    let output = item.get("output")?;
    let blocks = output
        .as_array()
        .or_else(|| output.get("content").and_then(Value::as_array))
        .map_or_else(|| std::slice::from_ref(output), Vec::as_slice);
    let (mime_type, data) = blocks
        .iter()
        .filter_map(block)
        .take(MAX_IMAGES)
        .nth(usize::try_from(index).ok()?)?;
    let data = data.filter(|data| data.encode_utf16().count() <= MAX_BASE64)?;
    Some(ToolImage {
        mime_type,
        bytes: decode(data),
    })
}
