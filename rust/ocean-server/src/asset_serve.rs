//! `GET /api/assets/...`: what a signed link serves and with which headers, as
//! Node's asset route and `assetFileResponse`.

use std::{
    fs,
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    body::{Body, Bytes},
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use futures_util::stream;
use sha2::{Digest, Sha256};

use crate::{
    assets::{self, Claims, FileIdentity},
    file_types::{self, basename, decode_component, encode_component, extension},
    page_scripts::{FILE_PREVIEW_SCROLL, HTML_ESCAPE},
    preview_revisions,
    storage::Store,
    tool_images,
};

/// The most a page or a hashed file is held in memory for.
const BUFFER_MAX: u64 = 5 * 1024 * 1024;
const PAGE_MAX: u64 = BUFFER_MAX + 128 * 1024;
const ICNS_MAX: u64 = 64 * 1024 * 1024;
const ICNS_MIN_WIDTH: u32 = 96;
const CHUNK_BYTES: u64 = 64 * 1024;
const FULLSCREEN_PARAM: &str = "ocean-fullscreen";

const SVG_POLICY: &str = "default-src 'none'; style-src 'unsafe-inline'; sandbox";
const FETCH_MODE: HeaderName = HeaderName::from_static("sec-fetch-mode");
const FETCH_DEST: HeaderName = HeaderName::from_static("sec-fetch-dest");
const HTML_POLICY: &str = "sandbox allow-scripts allow-forms allow-popups allow-downloads";
const DOWNLOAD_POLICY: &str = "default-src 'none'; sandbox";

pub(crate) struct Request {
    pub method: Method,
    /// The path as sent, still percent-encoded, after `/api/assets/`.
    pub path: String,
    pub query: Option<String>,
    pub headers: HeaderMap,
}

impl Request {
    fn head(&self) -> bool {
        self.method == Method::HEAD
    }

    fn header(&self, name: HeaderName) -> Option<&str> {
        self.headers.get(name).and_then(|value| value.to_str().ok())
    }

    fn matches(&self, etag: &str) -> bool {
        self.header(header::IF_NONE_MATCH)
            .is_some_and(|sent| matches_none_match(sent, etag))
    }
}

struct FileAsset {
    file: fs::File,
    path: PathBuf,
    download: bool,
    file_name: Option<String>,
    mime_type: Option<String>,
    preview: bool,
    /// Set for an MCP app's page, with the proof its link carries.
    app_page: Option<Option<String>>,
}

enum Asset {
    File(FileAsset),
    Bytes { bytes: Vec<u8>, mime_type: String },
}

/// The file a link names, opened after the checks that made the link are made again.
fn open(path: PathBuf) -> Option<FileAsset> {
    let (file, _) = assets::open_checked_asset(&path, None).ok()?;
    Some(FileAsset {
        file,
        path,
        download: false,
        file_name: None,
        mime_type: None,
        preview: false,
        app_page: None,
    })
}

/// Browsers cannot draw `.icns`; serve its embedded PNG.
fn project_icon(path: PathBuf) -> Option<Asset> {
    let written = path.to_string_lossy().into_owned();
    if !file_types::is_project_icon(&written) {
        return None;
    }
    let mut asset = open(path)?;
    if !extension(&written).eq_ignore_ascii_case(".icns") {
        return Some(Asset::File(asset));
    }
    let mut bytes = Vec::new();
    (&mut asset.file)
        .take(ICNS_MAX)
        .read_to_end(&mut bytes)
        .ok()?;
    let (start, length) = icns_png(&bytes)?;
    Some(Asset::Bytes {
        bytes: bytes.get(start..start + length)?.to_vec(),
        mime_type: "image/png".into(),
    })
}

/// Where the PNG a browser can draw sits inside an `.icns`: the smallest one
/// that is wide enough, else the widest.
fn icns_png(bytes: &[u8]) -> Option<(usize, usize)> {
    let word = |at: usize| {
        bytes
            .get(at..at + 4)
            .and_then(|word| word.try_into().ok())
            .map(u32::from_be_bytes)
    };
    if bytes.get(..4) != Some(b"icns") {
        return None;
    }
    let end = (word(4)? as usize).min(bytes.len());
    let mut best: Option<(u32, usize, usize)> = None;
    let mut offset = 8;
    while offset + 8 <= end {
        let length = word(offset + 4)? as usize;
        if length < 8 || offset + length > end {
            break;
        }
        let start = offset + 8;
        let entry = &bytes[start..offset + length];
        offset += length;
        if !entry.starts_with(b"\x89PNG\r\n\x1a\n") || entry.get(12..16) != Some(b"IHDR") {
            continue;
        }
        let Some(width) = word(start + 16) else {
            continue;
        };
        let better = best.is_none_or(|(chosen, ..)| {
            if chosen < ICNS_MIN_WIDTH {
                width > chosen
            } else {
                width >= ICNS_MIN_WIDTH && width < chosen
            }
        });
        if width > 0 && better {
            best = Some((width, start, entry.len()));
        }
    }
    best.map(|(_, start, length)| (start, length))
}

fn resolve(state_dir: &Path, db_path: Option<&Path>, token: &str, rest: &str) -> Option<Asset> {
    match assets::read_claims(state_dir, token)? {
        Claims::Attachment {
            attachment_id,
            download,
            file_name,
            mime_type,
            render_intent,
            mcp_app_document_id,
            ..
        } => {
            let mut asset = open(crate::attachments::path_by_id(state_dir, &attachment_id)?)?;
            if render_intent.as_deref() == Some("mcp-app") {
                let proof =
                    mcp_app_document_id.and_then(|_| assets::document_proof(state_dir, token));
                asset.app_page = Some(proof);
            }
            asset.download = download;
            asset.file_name = file_name;
            asset.mime_type = mime_type;
            Some(Asset::File(asset))
        }
        Claims::ProjectFavicon {
            workspace_root,
            relative_path,
            ..
        } => project_icon(
            assets::canonical_workspace_file(
                state_dir,
                Path::new(&workspace_root),
                &relative_path?,
                None,
            )
            .ok()??,
        ),
        Claims::ProjectFaviconExternal { file_path, .. } => {
            let file = assets::canonical_file(state_dir, Path::new(&file_path)).ok()??;
            (file.to_string_lossy() == file_path.as_str())
                .then_some(file)
                .and_then(project_icon)
        }
        Claims::ToolOutputImage {
            thread_id,
            item_id,
            index,
            ..
        } => {
            let item = Store::open(db_path?)
                .and_then(|store| store.read_turn_item(&thread_id, &item_id))
                .ok()??;
            let image = tool_images::read(&item, index)?;
            Some(Asset::Bytes {
                bytes: image.bytes,
                mime_type: image.mime_type,
            })
        }
        Claims::MediaFileExact {
            file_path,
            download,
            device,
            inode,
            ..
        } => {
            if decode_component(rest)? != basename(&file_path) {
                return None;
            }
            let file = assets::canonical_file(state_dir, Path::new(&file_path)).ok()??;
            if file.to_string_lossy() != file_path.as_str() {
                return None;
            }
            let mime_type = if download {
                "application/octet-stream"
            } else {
                file_types::host_preview_type(extension(&file_path))?
            };
            let identity = FileIdentity::parse(&device, &inode)?;
            let (opened, _) = assets::open_checked_asset(&file, Some(identity)).ok()?;
            Some(Asset::File(FileAsset {
                file: opened,
                path: file,
                download,
                file_name: download.then(|| basename(&file_path).to_string()),
                mime_type: Some(mime_type.to_string()),
                preview: false,
                app_page: None,
            }))
        }
        Claims::WorkspaceFileExact {
            workspace_root,
            relative_path,
            ..
        } => {
            if decode_component(rest)? != basename(&relative_path) {
                return None;
            }
            let file = assets::canonical_workspace_file(
                state_dir,
                Path::new(&workspace_root),
                &relative_path,
                None,
            )
            .ok()??;
            // Checked again here: a link can be repointed after its URL was issued.
            if !file_types::is_preview_entry(&file.to_string_lossy()) {
                return None;
            }
            open(file).map(Asset::File)
        }
        Claims::WorkspaceFile {
            workspace_root,
            base_relative_path,
            entry_file_name,
            ..
        } => {
            let asked = decode_component(rest)?;
            if !file_types::is_preview_dependency(&asked) {
                return None;
            }
            // `path.join`: the asked path stays below the root's spelling of it.
            let joined = join(&base_relative_path, &asked);
            let entry = join(&base_relative_path, &entry_file_name);
            // Before the file is read, so the recorded state is never newer than the reply.
            preview_revisions::observe(&workspace_root, &entry, &joined);
            let file = assets::canonical_workspace_file(
                state_dir,
                Path::new(&workspace_root),
                &joined,
                Some((&base_relative_path, asked == entry_file_name)),
            )
            .ok()??;
            let mut asset = open(file)?;
            asset.preview = true;
            Some(Asset::File(asset))
        }
    }
}

/// `path.join` of two relative paths, with `/` separators.
fn join(base: &str, path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in base.split(['/', '\\']).chain(path.split(['/', '\\'])) {
        match part {
            "" | "." => {}
            ".." if parts.last().is_some_and(|last| *last != "..") => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    parts.join("/")
}

pub(crate) fn serve(state_dir: &Path, db_path: Option<&Path>, request: &Request) -> Response {
    let not_found = || text(StatusCode::NOT_FOUND, "Not Found");
    // Node's router refuses a path that is not valid percent-encoding.
    if decode_component(&request.path).is_none() {
        return (StatusCode::NOT_FOUND, empty()).into_response();
    }
    let Some((token, rest)) = request.path.split_once('/').filter(|(t, _)| !t.is_empty()) else {
        return not_found();
    };
    match resolve(state_dir, db_path, token, rest) {
        None => not_found(),
        Some(Asset::Bytes { bytes, mime_type }) => bytes_response(request, bytes, &mime_type),
        Some(Asset::File(asset)) => file_response(request, asset)
            .unwrap_or_else(|_| text(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error")),
    }
}

fn text(status: StatusCode, body: &'static str) -> Response {
    (status, [(header::CONTENT_TYPE, "text/plain")], body).into_response()
}

type Headers = Vec<(HeaderName, String)>;

/// No body and no length, as Node answers with nothing.
fn empty() -> Body {
    Body::from_stream(stream::empty::<Result<Bytes, io::Error>>())
}

fn set(headers: &mut Headers, name: HeaderName, value: impl Into<String>) {
    headers.retain(|(known, _)| *known != name);
    headers.push((name, value.into()));
}

fn get<'a>(headers: &'a Headers, name: &HeaderName) -> &'a str {
    headers
        .iter()
        .find(|(known, _)| known == name)
        .map_or("", |(_, value)| value)
}

fn reply(status: StatusCode, headers: &Headers, body: Body) -> Response {
    let mut response = (status, body).into_response();
    let map = response.headers_mut();
    map.remove(header::CONTENT_TYPE);
    for (name, value) in headers {
        if let Ok(value) = HeaderValue::from_str(value) {
            map.insert(name.clone(), value);
        }
    }
    response
}

/// A body held in memory; a HEAD says how long it is and sends none.
fn bytes_body(request: &Request, mut headers: Headers, bytes: Vec<u8>) -> Response {
    set(
        &mut headers,
        header::CONTENT_LENGTH,
        bytes.len().to_string(),
    );
    let body = if request.head() {
        Body::empty()
    } else {
        Body::from(bytes)
    };
    reply(StatusCode::OK, &headers, body)
}

fn hex_prefix(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn bytes_response(request: &Request, bytes: Vec<u8>, mime_type: &str) -> Response {
    let etag = format!("W/\"b-{}\"", hex_prefix(&bytes));
    let mut headers: Headers = vec![
        (header::CACHE_CONTROL, "private, max-age=3600".into()),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff".into()),
        (header::ETAG, etag.clone()),
    ];
    if request.matches(&etag) {
        set(&mut headers, header::VARY, "Accept-Encoding");
        return reply(StatusCode::NOT_MODIFIED, &headers, Body::empty());
    }
    set(&mut headers, header::CONTENT_TYPE, mime_type);
    bytes_body(request, headers, bytes)
}

/// `^[\w!#$&^.+-]+/[\w!#$&^.+-]+$`.
fn is_plain_type(value: &str) -> bool {
    let token = |part: &str| {
        !part.is_empty()
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "_!#$&^.+-".contains(c))
    };
    value
        .split_once('/')
        .is_some_and(|(main, sub)| token(main) && token(sub))
}

fn is_xml_type(value: &str) -> bool {
    let value = value.to_ascii_lowercase();
    value.ends_with("/xml") || value.contains("/xml-") || value.ends_with("+xml")
}

fn disposition(file_name: Option<&str>) -> String {
    let Some(name) = file_name else {
        return "attachment".into();
    };
    let clean: String = name
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '"' | '\\') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let chars: Vec<char> = clean.chars().collect();
    let fallback: String = chars
        .iter()
        .enumerate()
        .map(|(index, &c)| {
            let escape = c == '%'
                && chars.get(index + 1).is_some_and(char::is_ascii_hexdigit)
                && chars.get(index + 2).is_some_and(char::is_ascii_hexdigit);
            if !(' '..='~').contains(&c) || escape {
                // JavaScript counts a character outside the basic plane twice.
                "_".repeat(c.len_utf16())
            } else {
                c.to_string()
            }
        })
        .collect();
    if fallback == clean {
        return format!("attachment; filename=\"{fallback}\"");
    }
    let extended = encode_component(&clean)
        .replace('\'', "%27")
        .replace('(', "%28")
        .replace(')', "%29")
        .replace('*', "%2A");
    format!("attachment; filename=\"{fallback}\"; filename*=UTF-8''{extended}")
}

/// `assetResponseHeaders`.
fn response_headers(
    path: &Path,
    download: bool,
    file_name: Option<&str>,
    mime_type: Option<&str>,
) -> Headers {
    let mut headers: Headers = vec![
        (header::CACHE_CONTROL, "private, max-age=3600".into()),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff".into()),
    ];
    if download {
        let claimed = mime_type.filter(|kind| {
            is_plain_type(kind)
                && !kind.trim().eq_ignore_ascii_case("text/html")
                && !is_xml_type(kind.trim())
        });
        set(
            &mut headers,
            header::CONTENT_DISPOSITION,
            disposition(file_name),
        );
        set(
            &mut headers,
            header::CONTENT_SECURITY_POLICY,
            DOWNLOAD_POLICY,
        );
        set(
            &mut headers,
            header::CONTENT_TYPE,
            claimed.unwrap_or("application/octet-stream"),
        );
        return headers;
    }
    let claimed = mime_type
        .map(|kind| {
            kind.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        })
        .filter(|kind| is_plain_type(kind));
    let kind =
        claimed.unwrap_or_else(|| file_types::served_type(&path.to_string_lossy()).to_string());
    if kind == "text/html" {
        set(
            &mut headers,
            header::CONTENT_TYPE,
            "text/html; charset=utf-8",
        );
        set(&mut headers, header::CONTENT_SECURITY_POLICY, HTML_POLICY);
        return headers;
    }
    if is_xml_type(&kind) {
        set(&mut headers, header::CONTENT_SECURITY_POLICY, SVG_POLICY);
    }
    set(&mut headers, header::CONTENT_TYPE, kind);
    headers
}

/// `matchesIfNoneMatch`: a weak comparison against a list of quoted tags.
fn matches_none_match(sent: &str, etag: &str) -> bool {
    let weak = |tag: &str| {
        tag.get(..2)
            .filter(|prefix| prefix.eq_ignore_ascii_case("W/"))
            .map_or(tag, |_| tag.get(2..).unwrap_or(""))
            .to_string()
    };
    let target = weak(etag.trim());
    if target.is_empty() {
        return false;
    }
    if sent.trim() == "*" {
        return true;
    }
    sent.split(',').any(|tag| {
        let tag = weak(tag.trim_matches([' ', '\t']));
        tag.starts_with('"') && tag.ends_with('"') && tag == target
    })
}

enum Range {
    Whole,
    Unsatisfiable,
    Part(u64, u64),
}

/// `assetByteRange`: only one `bytes=` range is read.
fn byte_range(sent: &str, size: u64) -> Range {
    let sent = sent.trim();
    let Some(spec) = sent
        .get(..6)
        .filter(|unit| unit.eq_ignore_ascii_case("bytes="))
        .and_then(|_| sent.get(6..))
    else {
        return Range::Whole;
    };
    let Some((first, last)) = spec.split_once('-') else {
        return Range::Whole;
    };
    let digits = |part: &str| part.bytes().all(|b| b.is_ascii_digit());
    if !digits(first) || !digits(last) || (first.is_empty() && last.is_empty()) {
        return Range::Whole;
    }
    // A number too large to hold is past the end of any file.
    let number = |part: &str| (!part.is_empty()).then(|| part.parse().unwrap_or(u64::MAX));
    let (first, last) = (number(first), number(last));
    if first.zip(last).is_some_and(|(first, last)| last < first) {
        return Range::Whole;
    }
    if size == 0 || first.is_some_and(|first| first >= size) || (first.is_none() && last == Some(0))
    {
        return Range::Unsatisfiable;
    }
    let start = first.unwrap_or_else(|| size.saturating_sub(last.unwrap_or(size)));
    let end = match (first, last) {
        (Some(_), Some(last)) if last < size => last,
        _ => size - 1,
    };
    Range::Part(start, end - start + 1)
}

/// The range a GET asks for, when nothing says it must not be used.
fn asked_range(request: &Request) -> Option<&str> {
    request
        .header(header::RANGE)
        .filter(|sent| !sent.is_empty())
        .filter(|_| !request.head() && request.header(header::IF_RANGE).is_none())
}

fn read_bounded(file: &mut fs::File, limit: u64) -> io::Result<Option<Vec<u8>>> {
    if file.metadata()?.len() > limit {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    (&mut *file).take(limit + 1).read_to_end(&mut bytes)?;
    file.rewind()?;
    Ok((bytes.len() as u64 <= limit).then_some(bytes))
}

/// An MCP app's page with what hosts it.
fn app_page(
    request: &Request,
    mut headers: Headers,
    mut file: fs::File,
    proof: Option<&str>,
) -> io::Result<Response> {
    // Room for the stored policy tag, and a bound if the file grew since.
    let limit = crate::mcp_apps::MAX_HTML_BYTES as u64 + 128 * 1024;
    let Some(bytes) = read_bounded(&mut file, limit)? else {
        return Ok(text(
            StatusCode::PAYLOAD_TOO_LARGE,
            "MCP app is too large to preview.",
        ));
    };
    let html = String::from_utf8_lossy(&bytes);
    let html = html.strip_prefix('\u{feff}').unwrap_or(&html);
    // A page that reads its own proof must be one the browser put in a frame:
    // a readable cross-origin fetch never gets it, nor does a cache keep it.
    let frame_navigation = request.header(header::ORIGIN).is_none()
        && [(FETCH_MODE, "navigate"), (FETCH_DEST, "iframe")]
            .into_iter()
            .all(|(name, wanted)| request.header(name).is_none_or(|sent| sent == wanted));
    if proof.is_some() {
        set(&mut headers, header::CACHE_CONTROL, "private, no-store");
    }
    set(&mut headers, header::REFERRER_POLICY, "no-referrer");
    let page = crate::mcp_apps::served_page(html, proof, frame_navigation);
    Ok(bytes_body(request, headers, page.into_bytes()))
}

/// A workspace page and its files share a link across edits, so their bytes are
/// hashed rather than trusting size and time.
fn hashed_response(
    request: &Request,
    mut headers: Headers,
    bytes: Vec<u8>,
    ranges: bool,
) -> Response {
    let etag = format!("W/\"fp-{}\"", hex_prefix(&bytes));
    if request.matches(&etag) {
        set(&mut headers, header::ETAG, etag);
        set(&mut headers, header::VARY, "Accept-Encoding");
        return reply(StatusCode::NOT_MODIFIED, &headers, Body::empty());
    }
    if ranges {
        set(&mut headers, header::ACCEPT_RANGES, "bytes");
        if let Some(sent) = asked_range(request) {
            let size = bytes.len() as u64;
            match byte_range(sent, size) {
                Range::Unsatisfiable => {
                    set(
                        &mut headers,
                        header::CONTENT_RANGE,
                        format!("bytes */{size}"),
                    );
                    return reply(StatusCode::RANGE_NOT_SATISFIABLE, &headers, empty());
                }
                Range::Part(start, length) => {
                    set(
                        &mut headers,
                        header::CONTENT_RANGE,
                        format!("bytes {start}-{}/{size}", start + length - 1),
                    );
                    let part = bytes
                        .get(start as usize..(start + length) as usize)
                        .unwrap_or_default()
                        .to_vec();
                    return reply(StatusCode::PARTIAL_CONTENT, &headers, Body::from(part));
                }
                Range::Whole => {}
            }
        }
    }
    set(&mut headers, header::ETAG, etag);
    bytes_body(request, headers, bytes)
}

fn file_response(request: &Request, mut asset: FileAsset) -> io::Result<Response> {
    let mut headers = response_headers(
        &asset.path,
        asset.download,
        asset.file_name.as_deref(),
        asset.mime_type.as_deref(),
    );
    if asset.preview {
        // The link stays the same while the file changes, so a reload must ask again.
        set(&mut headers, header::CACHE_CONTROL, "private, no-cache");
    }
    let html =
        !asset.download && get(&headers, &header::CONTENT_TYPE) == "text/html; charset=utf-8";
    if html && let Some(proof) = asset.app_page.take() {
        return app_page(request, headers, asset.file, proof.as_deref());
    }
    if asset.preview
        && html
        && let Some(mut bytes) = read_bounded(&mut asset.file, PAGE_MAX)?
    {
        bytes.extend_from_slice(FILE_PREVIEW_SCROLL.as_bytes());
        return Ok(hashed_response(request, headers, bytes, false));
    }
    let fullscreen = request.query.as_deref().is_some_and(|query| {
        query
            .split('&')
            .any(|pair| pair.split('=').next() == Some(FULLSCREEN_PARAM))
    });
    if fullscreen && html {
        if request.head() {
            return Ok(reply(StatusCode::OK, &headers, Body::empty()));
        }
        let length = asset.file.metadata()?.len();
        let body = stream_file(asset.file, length, HTML_ESCAPE.as_bytes());
        return Ok(reply(StatusCode::OK, &headers, body));
    }
    let claimed_media = is_av(asset.mime_type.as_deref().unwrap_or(""));
    if claimed_media {
        set(&mut headers, header::CACHE_CONTROL, "private, no-store");
    }
    let audio_or_video = claimed_media || is_av(get(&headers, &header::CONTENT_TYPE));
    if asset.preview
        && !html
        && !audio_or_video
        && (asked_range(request).is_none() || request.header(header::IF_NONE_MATCH).is_some())
        && let Some(bytes) = read_bounded(&mut asset.file, BUFFER_MAX)?
    {
        return Ok(hashed_response(request, headers, bytes, true));
    }
    let metadata = asset.file.metadata()?;
    let size = metadata.len();
    if !claimed_media && !asset.preview {
        let modified = metadata.modified()?;
        let millis = modified
            .duration_since(UNIX_EPOCH)
            .map_or(0, |time| time.as_millis());
        let etag = format!("W/\"{size:x}-{millis:x}\"");
        set(&mut headers, header::LAST_MODIFIED, http_date(modified));
        set(&mut headers, header::ETAG, etag.clone());
        // Two writes within a second share a date, so only the tag is compared.
        if request.matches(&etag) {
            set(&mut headers, header::VARY, "Accept-Encoding");
            return Ok(reply(StatusCode::NOT_MODIFIED, &headers, Body::empty()));
        }
    }
    set(&mut headers, header::ACCEPT_RANGES, "bytes");
    let mut status = StatusCode::OK;
    let mut length = size;
    if let Some(sent) = asked_range(request) {
        match byte_range(sent, size) {
            Range::Unsatisfiable => {
                set(
                    &mut headers,
                    header::CONTENT_RANGE,
                    format!("bytes */{size}"),
                );
                return Ok(reply(StatusCode::RANGE_NOT_SATISFIABLE, &headers, empty()));
            }
            Range::Part(start, part) => {
                status = StatusCode::PARTIAL_CONTENT;
                length = part;
                asset.file.seek(SeekFrom::Start(start))?;
                set(
                    &mut headers,
                    header::CONTENT_RANGE,
                    format!("bytes {start}-{}/{size}", start + part - 1),
                );
            }
            Range::Whole => {}
        }
    }
    set(&mut headers, header::CONTENT_LENGTH, length.to_string());
    let body = if request.head() {
        Body::empty()
    } else {
        stream_file(asset.file, length, b"")
    };
    Ok(reply(status, &headers, body))
}

fn is_av(mime_type: &str) -> bool {
    let kind = mime_type.to_ascii_lowercase();
    kind.starts_with("audio/") || kind.starts_with("video/")
}

/// Reads the checked file a piece at a time, as fast as the client takes it, so
/// a slow download holds one piece and not the whole file.
fn stream_file(file: fs::File, length: u64, tail: &'static [u8]) -> Body {
    Body::from_stream(stream::try_unfold(
        (file, length, tail),
        |(mut file, remaining, tail)| async move {
            if remaining == 0 {
                return Ok::<_, io::Error>(
                    (!tail.is_empty()).then(|| (Bytes::from_static(tail), (file, 0, &b""[..]))),
                );
            }
            tokio::task::spawn_blocking(move || {
                let size = remaining.min(CHUNK_BYTES);
                let mut chunk = vec![0; size as usize];
                // A file that shrank since it was checked ends the response short.
                file.read_exact(&mut chunk)?;
                Ok(Some((Bytes::from(chunk), (file, remaining - size, tail))))
            })
            .await
            .map_err(io::Error::other)?
        },
    ))
}

/// `Date.prototype.toUTCString`.
fn http_date(time: SystemTime) -> String {
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let seconds = time.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()) as i64;
    let days = seconds.div_euclid(86_400);
    let of_day = seconds.rem_euclid(86_400);
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!(
        "{}, {day:02} {} {year} {:02}:{:02}:{:02} GMT",
        DAYS[days.rem_euclid(7) as usize],
        MONTHS[(month - 1) as usize],
        of_day / 3600,
        of_day / 60 % 60,
        of_day % 60
    )
}

/// The bytes a link's GET would serve, for tests that need no HTTP.
#[cfg(test)]
pub(crate) fn linked_bytes(state_dir: &Path, relative_url: &str) -> Option<Vec<u8>> {
    let (token, rest) = relative_url.strip_prefix("/api/assets/")?.split_once('/')?;
    match resolve(state_dir, None, token, rest)? {
        Asset::Bytes { bytes, .. } => Some(bytes),
        Asset::File(mut asset) => {
            let mut bytes = Vec::new();
            asset.file.read_to_end(&mut bytes).ok()?;
            Some(bytes)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asset_responses_sandbox_document_mime_types() {
        let policy = |name: &str| {
            let headers = response_headers(Path::new(name), false, None, None);
            get(&headers, &header::CONTENT_SECURITY_POLICY).to_string()
        };
        assert_eq!(policy("a.svg"), SVG_POLICY);
        assert_eq!(policy("a.html"), HTML_POLICY);
        assert_eq!(policy("a.png"), "");
        let download = response_headers(Path::new("a.html"), true, None, Some("text/html"));
        assert_eq!(
            get(&download, &header::CONTENT_SECURITY_POLICY),
            DOWNLOAD_POLICY
        );
        assert_eq!(
            get(&download, &header::CONTENT_TYPE),
            "application/octet-stream"
        );
    }

    #[test]
    fn dates_read_as_javascript_writes_them() {
        let at = |seconds| http_date(UNIX_EPOCH + std::time::Duration::from_secs(seconds));
        assert_eq!(at(0), "Thu, 01 Jan 1970 00:00:00 GMT");
        assert_eq!(at(951_827_696), "Tue, 29 Feb 2000 12:34:56 GMT");
    }
}
