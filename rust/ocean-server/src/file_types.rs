//! What Node's shared file rules say about a name: its type, whether it can be
//! previewed, and the size of a picture.

/// `path.extname`: the last dot of the file's name, unless it starts the name.
pub(crate) fn extension(path: &str) -> &str {
    let name = basename(path);
    match name.rfind('.') {
        Some(at) if at > 0 => &name[at..],
        _ => "",
    }
}

pub(crate) fn basename(path: &str) -> &str {
    path.trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
}

fn lower_end(path: &str, extensions: &[&str]) -> bool {
    let path = path.to_lowercase();
    extensions.iter().any(|known| path.ends_with(known))
}

const IMAGE_TYPES: &[(&str, &str)] = &[
    (".apng", "image/apng"),
    (".avif", "image/avif"),
    (".bmp", "image/bmp"),
    (".heic", "image/heic"),
    (".heif", "image/heif"),
    (".gif", "image/gif"),
    (".ico", "image/x-icon"),
    (".jfif", "image/jpeg"),
    (".jpeg", "image/jpeg"),
    (".jpg", "image/jpeg"),
    (".png", "image/png"),
    (".svg", "image/svg+xml"),
    (".tif", "image/tiff"),
    (".tiff", "image/tiff"),
    (".webp", "image/webp"),
];
const VIDEO_TYPES: &[(&str, &str)] = &[
    (".avi", "video/x-msvideo"),
    (".m2t", "video/mp2t"),
    (".m2ts", "video/mp2t"),
    (".m4v", "video/mp4"),
    (".mkv", "video/x-matroska"),
    (".mov", "video/quicktime"),
    (".mp4", "video/mp4"),
    (".ogv", "video/ogg"),
    (".webm", "video/webm"),
];
const AUDIO_TYPES: &[(&str, &str)] = &[
    (".mp3", "audio/mpeg"),
    (".wav", "audio/wav"),
    (".ogg", "audio/ogg"),
    (".oga", "audio/ogg"),
    (".flac", "audio/flac"),
    (".aac", "audio/aac"),
    (".m4a", "audio/mp4"),
    (".opus", "audio/ogg"),
    (".aiff", "audio/aiff"),
    (".webm-audio", "audio/webm"),
    (".weba", "audio/webm"),
];
const BROWSER_TYPES: &[(&str, &str)] = &[
    (".htm", "text/html"),
    (".html", "text/html"),
    (".pdf", "application/pdf"),
];
const FONT_TYPES: &[(&str, &str)] = &[
    (".ttf", "font/ttf"),
    (".otf", "font/otf"),
    (".woff", "font/woff"),
    (".woff2", "font/woff2"),
];
const BINARY_TYPES: &[(&str, &str)] = &[
    (".zip", "application/zip"),
    (".jar", "application/java-archive"),
    (".tar", "application/x-tar"),
    (".gz", "application/gzip"),
    (".tgz", "application/gzip"),
    (".dmg", "application/x-apple-diskimage"),
    (".sqlite", "application/vnd.sqlite3"),
    (".sqlite3", "application/vnd.sqlite3"),
    (".db", "application/vnd.sqlite3"),
];
const OFFICE_TYPES: &[(&str, &str)] = &[
    (
        ".docx",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    ),
    (
        ".xlsx",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    ),
    (
        ".pptx",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation",
    ),
    (".odt", "application/vnd.oasis.opendocument.text"),
    (".ods", "application/vnd.oasis.opendocument.spreadsheet"),
    (".odp", "application/vnd.oasis.opendocument.presentation"),
    (".rtf", "application/rtf"),
    (".epub", "application/epub+zip"),
    (".ipynb", "application/x-ipynb+json"),
];

fn lookup(table: &[(&str, &'static str)], extension: &str) -> Option<&'static str> {
    table
        .iter()
        .find(|(known, _)| known.eq_ignore_ascii_case(extension))
        .map(|(_, kind)| *kind)
}

/// `hostPreviewMimeTypeFromExtension`: the types a host file may be shown as.
pub(crate) fn host_preview_type(extension: &str) -> Option<&'static str> {
    [
        IMAGE_TYPES,
        VIDEO_TYPES,
        AUDIO_TYPES,
        BROWSER_TYPES,
        FONT_TYPES,
        BINARY_TYPES,
        OFFICE_TYPES,
    ]
    .iter()
    .find_map(|table| lookup(table, extension))
}

/// The type of a file whose name no preview rule covers, for the web files a
/// page loads.
pub(crate) fn served_type(path: &str) -> &'static str {
    let ext = extension(path);
    host_preview_type(ext).unwrap_or_else(|| {
        lookup(
            &[
                (".css", "text/css"),
                (".js", "text/javascript"),
                (".mjs", "text/javascript"),
            ],
            ext,
        )
        .unwrap_or("application/octet-stream")
    })
}

pub(crate) fn is_audio_path(path: &str) -> bool {
    path.rfind('.')
        .is_some_and(|at| lookup(AUDIO_TYPES, &path[at..]).is_some())
}

pub(crate) fn is_video_path(path: &str) -> bool {
    path.rfind('.')
        .is_some_and(|at| lookup(VIDEO_TYPES, &path[at..]).is_some())
}

/// `isWorkspacePreviewEntryPath`: what a project file link may open.
pub(crate) fn is_preview_entry(path: &str) -> bool {
    lower_end(path, &[".htm", ".html", ".pdf"])
        || IMAGE_TYPES
            .iter()
            .any(|(known, _)| *known != ".weba" && lower_end(path, &[known]))
        || lower_end(path, &[".ttf", ".otf", ".woff", ".woff2"])
        || OFFICE_TYPES
            .iter()
            .any(|(known, _)| lower_end(path, &[known]))
        || path
            .rfind('.')
            .is_some_and(|at| lookup(BINARY_TYPES, &path[at..]).is_some())
}

const PREVIEW_DEPENDENCIES: &[&str] = &[
    ".htm", ".html", ".pdf", ".avif", ".gif", ".ico", ".jpeg", ".jpg", ".png", ".svg", ".webp",
    ".m4v", ".mp4", ".ogv", ".webm", ".aac", ".flac", ".m4a", ".mp3", ".oga", ".ogg", ".opus",
    ".wav", ".css", ".js", ".mjs", ".otf", ".ttf", ".woff", ".woff2",
];

/// Whether a page may load this file from its own folder.
pub(crate) fn is_preview_dependency(path: &str) -> bool {
    !path.is_empty()
        && !path.contains('\0')
        && !path.split(['/', '\\']).any(|part| part.starts_with('.'))
        && PREVIEW_DEPENDENCIES
            .iter()
            .any(|known| known.eq_ignore_ascii_case(extension(path)))
}

const PROJECT_ICONS: &[&str] = &[
    ".apng", ".avif", ".bmp", ".gif", ".ico", ".heic", ".heif", ".jfif", ".jpeg", ".jpg", ".png",
    ".svg", ".tif", ".tiff", ".webp", ".icns",
];

pub(crate) fn is_project_icon(path: &str) -> bool {
    lower_end(path, PROJECT_ICONS)
}

/// `encodeURIComponent`.
pub(crate) fn encode_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// `decodeURIComponent`: `None` where JavaScript would throw.
pub(crate) fn decode_component(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'%' {
            out.push(bytes[index]);
            index += 1;
            continue;
        }
        let digit = |at: usize| bytes.get(at).and_then(|&b| char::from(b).to_digit(16));
        out.push((digit(index + 1)? * 16 + digit(index + 2)?) as u8);
        index += 3;
    }
    String::from_utf8(out).ok()
}

/// How much of a picture's start is read for its size.
pub(crate) const IMAGE_HEADER_BYTES: u64 = 256 * 1024;

pub(crate) fn has_header_size(path: &str) -> bool {
    [".png", ".jpg", ".jpeg", ".gif", ".webp"]
        .iter()
        .any(|known| known.eq_ignore_ascii_case(extension(path)))
}

/// `readImageDimensions`: the width and height a browser shows.
pub(crate) fn image_size(bytes: &[u8]) -> Option<(u32, u32)> {
    png(bytes)
        .or_else(|| gif(bytes))
        .or_else(|| webp(bytes))
        .or_else(|| jpeg(bytes))
        .filter(|(width, height)| *width > 0 && *height > 0)
}

fn number(bytes: &[u8], at: usize, size: usize, little: bool) -> Option<u32> {
    let part = bytes.get(at..at.checked_add(size)?)?;
    let fold = |value: u32, byte: &u8| (value << 8) | u32::from(*byte);
    Some(if little {
        part.iter().rev().fold(0, fold)
    } else {
        part.iter().fold(0, fold)
    })
}

fn png(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || bytes.get(..4) != Some(b"\x89PNG") || bytes.get(12..16) != Some(b"IHDR")
    {
        return None;
    }
    let size = (number(bytes, 16, 4, false)?, number(bytes, 20, 4, false)?);
    let mut offset = 8usize;
    while offset + 8 <= bytes.len() {
        let end = offset + 12 + number(bytes, offset, 4, false)? as usize;
        let kind = bytes.get(offset + 4..offset + 8)?;
        if end > bytes.len() || kind == b"IDAT" {
            break;
        }
        if kind == b"eXIf" {
            if !turned(bytes, offset + 8, end - 4) {
                break;
            }
            return Some((size.1, size.0));
        }
        offset = end;
    }
    Some(size)
}

fn gif(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 10 || bytes.get(..4) != Some(b"GIF8") {
        return None;
    }
    Some((number(bytes, 6, 2, true)?, number(bytes, 8, 2, true)?))
}

fn webp(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 16 || bytes.get(..4) != Some(b"RIFF") || bytes.get(8..12) != Some(b"WEBP") {
        return None;
    }
    match bytes.get(12..16)? {
        b"VP8 " if bytes.len() >= 30 => Some((
            number(bytes, 26, 2, true)? & 0x3fff,
            number(bytes, 28, 2, true)? & 0x3fff,
        )),
        b"VP8L" if bytes.len() >= 25 => {
            let packed = number(bytes, 21, 4, true)?;
            Some(((packed & 0x3fff) + 1, ((packed >> 14) & 0x3fff) + 1))
        }
        b"VP8X" if bytes.len() >= 30 => Some((
            number(bytes, 24, 3, true)? + 1,
            number(bytes, 27, 3, true)? + 1,
        )),
        _ => None,
    }
}

fn jpeg(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 4 || bytes.get(..2) != Some(&[0xff, 0xd8]) {
        return None;
    }
    let mut offset = 2usize;
    let mut rotated = false;
    let mut frame = None;
    while offset + 9 <= bytes.len() {
        if bytes[offset] != 0xff {
            break;
        }
        let marker = bytes[offset + 1];
        if marker == 0xff {
            offset += 1;
            continue;
        }
        if (0xc0..=0xcf).contains(&marker) && ![0xc4, 0xc8, 0xcc].contains(&marker) {
            let height = number(bytes, offset + 5, 2, false)?;
            let width = number(bytes, offset + 7, 2, false)?;
            frame.get_or_insert((width, height));
        }
        if marker == 0xd9 || marker == 0xda {
            break;
        }
        if marker == 0x01 || (0xd0..=0xd7).contains(&marker) {
            offset += 2;
            continue;
        }
        let length = number(bytes, offset + 2, 2, false)? as usize;
        // EXIF rotation swaps the displayed axes.
        if marker == 0xe1 && !rotated {
            let start = offset + 4;
            let end = (offset + 2 + length).min(bytes.len());
            rotated = end >= start + 14
                && bytes.get(start..start + 4) == Some(b"Exif")
                && turned(bytes, start + 6, end);
        }
        if rotated && let Some((width, height)) = frame {
            return Some((height, width));
        }
        if length < 2 {
            break;
        }
        offset += 2 + length;
    }
    frame
}

/// Whether a TIFF block's orientation turns the picture on its side.
fn turned(bytes: &[u8], tiff: usize, end: usize) -> bool {
    if end < tiff + 8 {
        return false;
    }
    let little = match bytes.get(tiff..tiff + 2) {
        Some(b"II") => true,
        Some(b"MM") => false,
        _ => return false,
    };
    let Some(first) = number(bytes, tiff + 4, 4, little) else {
        return false;
    };
    let ifd = tiff + first as usize;
    if ifd + 2 > end {
        return false;
    }
    let Some(entries) = number(bytes, ifd, 2, little) else {
        return false;
    };
    for index in 0..entries as usize {
        let entry = ifd + 2 + index * 12;
        if entry + 12 > end {
            return false;
        }
        if number(bytes, entry, 2, little) == Some(0x0112) {
            return number(bytes, entry + 8, 2, little).is_some_and(|v| (5..=8).contains(&v));
        }
    }
    false
}

/// Node's `fileHeaderMimeType`: what a file without an extension starts like.
pub(crate) fn header_type(bytes: &[u8]) -> Option<&'static str> {
    let starts = |signature: &[u8]| bytes.starts_with(signature);
    if starts(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    if starts(&[0xff, 0xd8, 0xff]) {
        return Some("image/jpeg");
    }
    if starts(b"GIF87a") || starts(b"GIF89a") {
        return Some("image/gif");
    }
    if starts(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        return Some("image/webp");
    }
    if starts(b"PK\x03\x04") || starts(b"PK\x05\x06") {
        return Some("application/zip");
    }
    if starts(b"%PDF-") {
        return Some("application/pdf");
    }
    if starts(b"SQLite format 3\0") {
        return Some("application/vnd.sqlite3");
    }
    shebang_type(bytes)
}

/// The interpreter a `#!` line names.
fn shebang_type(bytes: &[u8]) -> Option<&'static str> {
    let text = String::from_utf8_lossy(bytes);
    let first = text.lines().next().unwrap_or("").strip_prefix("#!")?;
    let mut words = first.split_whitespace();
    let command = words.next()?;
    let mut interpreter = basename(command).to_string();
    if interpreter == "env" {
        // Options, some with a separate value, and NAME=value come before the program.
        let words: Vec<String> = words.map(|word| word.replace(['"', '\''], "")).collect();
        let mut index = 0;
        let mut program = String::new();
        while let Some(word) = words.get(index) {
            if let Some(split) = word
                .strip_prefix("--split-string=")
                .or_else(|| word.strip_prefix("-S"))
                .filter(|rest| !rest.is_empty())
            {
                program = split.to_string();
                break;
            }
            if word.starts_with('-') || word.contains('=') {
                let separate = ["--argv0", "--unset", "--chdir"].contains(&word.as_str())
                    || (word.starts_with('-')
                        && word.len() > 1
                        && !word.starts_with("--")
                        && word.ends_with(['u', 'a', 'C', 'P'])
                        && word[1..word.len() - 1].chars().all(|c| "iv0".contains(c)));
                index += if separate { 2 } else { 1 };
            } else {
                program = word.clone();
                break;
            }
        }
        interpreter = basename(&program).to_string();
    }
    let named = |name: &str| {
        interpreter
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .any(|word| {
                word.strip_prefix(name)
                    .is_some_and(|rest| rest.chars().all(|c| c.is_ascii_digit()))
            })
    };
    if named("python") {
        Some("text/x-python")
    } else if named("node") || named("nodejs") {
        Some("text/javascript")
    } else if named("ruby") {
        Some("text/x-ruby")
    } else if ["sh", "bash", "zsh", "fish"]
        .iter()
        .any(|shell| named(shell))
        || ["ash", "dash", "ksh", "ksh88", "ksh93", "mksh"].contains(&interpreter.as_str())
    {
        Some("text/x-shellscript")
    } else {
        None
    }
}
