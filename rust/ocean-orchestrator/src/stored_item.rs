//! What of a turn item is stored: `boundFileChangeForStorage` of
//! `WireProjection.ts` and `toolOutputImageBytes.ts`.

use serde_json::{Map, Value, json};

/// The longest diff field kept, the client's wire limit.
const MAX_DETAIL: usize = 32_768;
const TRUNCATED: &str = "\n… output truncated for transport";
const MAX_IMAGES: usize = 8;
/// `ceil(10 MiB / 3) * 4`.
const MAX_IMAGE_BASE64: usize = (10 * 1024 * 1024usize).div_ceil(3) * 4;
const IMAGE_TYPES: [&str; 4] = ["image/gif", "image/jpeg", "image/png", "image/webp"];
const PREVIEWED: [&str; 15] = [
    ".apng", ".avif", ".bmp", ".gif", ".ico", ".heic", ".heif", ".jfif", ".jpeg", ".jpg", ".png",
    ".svg", ".tif", ".tiff", ".webp",
];
/// Shorter text is no image's bytes.
const MIN_BODY: usize = 64;
const MAX_DEPTH: usize = 32;

/// The item as it is stored: long diffs cut short, and of the image bytes in a
/// tool's output only those a client is served.
pub fn stored_item(mut item: Value) -> Value {
    match item["type"].as_str() {
        Some("file_change") => {
            for key in ["diffStr", "oldStr", "newStr"] {
                if let Some(text) = item[key].as_str()
                    && text.len() > MAX_DETAIL
                {
                    let kept = text.floor_char_boundary(MAX_DETAIL - TRUNCATED.len());
                    item[key] = json!(format!("{}{TRUNCATED}", &text[..kept]));
                }
            }
        }
        Some("dynamic_tool") if item["output"].is_object() || item["output"].is_array() => {
            if let Some(output) = without_unserved_bytes(&item) {
                item["output"] = output;
            }
        }
        _ => {}
    }
    item
}

/// The output without the bytes nothing serves; None when it keeps them all.
/// A previewed file shows itself, so its item serves none.
fn without_unserved_bytes(item: &Value) -> Option<Value> {
    let output = &item["output"];
    let previews = previews_file(&item["viewedImagePath"]);
    // An MCP app is handed `result`, so its images are served too.
    let source = if output.get("result").is_some() && is_mcp_app(&output["oceanMcpApp"]) {
        &output["result"]
    } else {
        output
    };
    let served = if previews {
        Vec::new()
    } else {
        image_blocks(source)
    };
    let how = Strip {
        data_urls: previews,
        served,
    };
    how.strip(output, None, 0)
}

struct Strip<'a> {
    data_urls: bool,
    served: Vec<&'a Value>,
}

impl Strip<'_> {
    fn strip(&self, value: &Value, key: Option<&str>, depth: usize) -> Option<Value> {
        if depth > MAX_DEPTH {
            return None;
        }
        match value {
            Value::Array(entries) => {
                let mut next: Option<Vec<Value>> = None;
                for (at, entry) in entries.iter().enumerate() {
                    if let Some(stripped) = self.strip(entry, None, depth + 1) {
                        next.get_or_insert_with(|| entries.clone())[at] = stripped;
                    }
                }
                next.map(Value::Array)
            }
            Value::Object(record) => self.strip_record(value, record, key, depth),
            _ => None,
        }
    }

    fn strip_record(
        &self,
        value: &Value,
        record: &Map<String, Value>,
        key: Option<&str>,
        depth: usize,
    ) -> Option<Value> {
        let kept = self.served.iter().any(|block| std::ptr::eq(*block, value))
            && image_of(value).is_some_and(|data| {
                data.is_none_or(|data| data.encode_utf16().count() <= MAX_IMAGE_BASE64)
            });
        if kept {
            return None;
        }
        let image = is_image_body(record, key);
        let mut next: Option<Map<String, Value>> = None;
        let mut removed = None;
        for (name, entry) in record {
            let body = match entry.as_str() {
                Some(text)
                    if image
                        && matches!(name.as_str(), "data" | "blob" | "base64")
                        && is_base64(text) =>
                {
                    Some(text)
                }
                Some(text) if self.data_urls => data_url_body(text),
                _ => None,
            };
            if let Some(body) = body {
                next.get_or_insert_with(|| record.clone()).remove(name);
                removed = Some(decoded_length(body));
            } else if let Some(stripped) = self.strip(entry, Some(name), depth + 1) {
                next.get_or_insert_with(|| record.clone())
                    .insert(name.clone(), stripped);
            }
        }
        if let (Some(next), Some(bytes)) = (next.as_mut(), removed) {
            next.insert("sizeBytes".into(), json!(bytes));
        }
        next.map(Value::Object)
    }
}

/// A raster image block and its bytes, as `readToolOutputImage`.
fn image_of(block: &Value) -> Option<Option<&str>> {
    if block["type"] != "image" {
        return None;
    }
    let source = block.get("source").filter(|source| source.is_object());
    if source.is_some_and(|source| source["type"] != "base64") {
        return None;
    }
    let (kind, data) = match source {
        Some(source) => (&source["media_type"], &source["data"]),
        None => (&block["mimeType"], &block["data"]),
    };
    let kind = kind.as_str()?.to_ascii_lowercase();
    IMAGE_TYPES.contains(&kind.as_str()).then(|| data.as_str())
}

/// The blocks the asset index serves.
fn image_blocks(output: &Value) -> Vec<&Value> {
    let blocks = output
        .as_array()
        .or_else(|| output["content"].as_array())
        .map_or_else(|| std::slice::from_ref(output), Vec::as_slice);
    blocks
        .iter()
        .filter(|block| image_of(block).is_some())
        .take(MAX_IMAGES)
        .collect()
}

fn is_image_body(record: &Map<String, Value>, key: Option<&str>) -> bool {
    let kind = record.get("type");
    if kind.is_some_and(|kind| kind == "image") || key == Some("image") {
        return true;
    }
    let is_image_type = |value: &Value| {
        value
            .as_str()
            .is_some_and(|text| text.to_lowercase().starts_with("image/"))
    };
    ["mimeType", "mime_type", "media_type", "type"]
        .iter()
        .any(|name| record.get(*name).is_some_and(is_image_type))
        && kind.is_none_or(|kind| kind == "base64" || is_image_type(kind))
}

fn is_base64(text: &str) -> bool {
    let body = text.strip_suffix("==").or_else(|| text.strip_suffix('='));
    let body = body.unwrap_or(text);
    text.len() >= MIN_BODY
        && !body.is_empty()
        && body
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"+/_-".contains(&byte))
}

fn data_url_body(text: &str) -> Option<&str> {
    let head = text.get(..11)?;
    if !head.eq_ignore_ascii_case("data:image/") {
        return None;
    }
    let (kind, rest) = text[11..].split_once(';')?;
    let named = (1..=64).contains(&kind.len())
        && kind
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.+-".contains(&byte));
    let body = rest
        .get(..7)
        .filter(|marker| marker.eq_ignore_ascii_case("base64,"))
        .map(|_| &rest[7..])?;
    (named && is_base64(body)).then_some(body)
}

fn decoded_length(encoded: &str) -> usize {
    encoded.trim_end_matches('=').len() * 3 / 4
}

/// `viewedImagePreviewPath`: a path, not a URL, with an image's extension.
fn previews_file(path: &Value) -> bool {
    let trimmed = path.as_str().map(str::trim).unwrap_or_default();
    let url = trimmed.split_once("://").is_some_and(|(scheme, _)| {
        scheme.len() >= 2
            && scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"+.-".contains(&byte))
            && !scheme.eq_ignore_ascii_case("file")
    });
    let lower = trimmed.to_lowercase();
    trimmed.encode_utf16().count() <= 4096
        && !trimmed.contains(['\r', '\n'])
        && !url
        && PREVIEWED.iter().any(|extension| lower.ends_with(extension))
}

/// Whether `readMcpAppReference` reads an app from the value.
pub fn is_mcp_app(value: &Value) -> bool {
    let named = |name: &str| {
        value[name]
            .as_str()
            .is_some_and(|text| !text.trim().is_empty() && text.encode_utf16().count() <= 256)
    };
    named("attachmentId")
        && named("server")
        && named("tool")
        && value["resourceUri"]
            .as_str()
            .is_some_and(|uri| uri.encode_utf16().count() <= 4096 && uri.starts_with("ui://"))
}
