use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::{Value, json};
use thiserror::Error;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::watch;

const OPENCODE_USERNAME: &str = "opencode";
pub const DEFAULT_SUBSCRIPTION_TIMEOUT: Duration = Duration::from_secs(10);
pub const DEFAULT_SILENT_STREAM_TIMEOUT: Duration = Duration::from_secs(45);
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

const EXECUTION_ENDS: &[&str] = &[
    "session.execution.succeeded",
    "session.execution.failed",
    "session.execution.interrupted",
];

#[derive(Debug, Error)]
pub enum OpenCodeHttpError {
    #[error("invalid OpenCode server URL: {0}")]
    InvalidUrl(String),
    #[error("request timed out after {0:?}")]
    Timeout(Duration),
    #[error("OpenCode server stopped sending events")]
    SilentStream,
    #[error("OpenCode HTTP {status}: {body}")]
    Status { status: u16, body: String },
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid HTTP response: {0}")]
    Protocol(String),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn text(&self) -> Result<&str, OpenCodeHttpError> {
        std::str::from_utf8(&self.body)
            .map_err(|e| OpenCodeHttpError::Protocol(format!("invalid UTF-8 body: {e}")))
    }

    pub fn json(&self) -> Result<Value, OpenCodeHttpError> {
        Ok(serde_json::from_slice(&self.body)?)
    }
}

#[derive(Debug, Clone)]
pub struct OpenCodeHttpClient {
    host: String,
    port: u16,
    host_header: String,
    base_path: String,
    auth_header: String,
    pub request_timeout: Duration,
    pub subscription_timeout: Duration,
    pub silent_stream_timeout: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SseStreamEvent {
    Event(Value),
    UnreadableExecutionEnded {
        execution_type: String,
        session_id: String,
    },
    UnreadableExecutionStarted {
        session_id: String,
    },
}

/// RFC 4648 standard base64 encoder for UTF-8 HTTP Basic auth.
pub fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = chunk.get(1).copied().map(u32::from).unwrap_or(0);
        let b2 = chunk.get(2).copied().map(u32::from).unwrap_or(0);
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

pub fn basic_authorization(password: &str) -> String {
    let raw = format!("{OPENCODE_USERNAME}:{password}");
    format!("Basic {}", base64_encode(raw.as_bytes()))
}

fn parse_http_url(base_url: &str) -> Result<(String, u16, String, String), OpenCodeHttpError> {
    let rest = base_url.strip_prefix("http://").ok_or_else(|| {
        OpenCodeHttpError::InvalidUrl(format!("only http:// supported: {base_url}"))
    })?;
    let (authority, path_part) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    let (host, port) = if let Some(after_open) = authority.strip_prefix('[') {
        let close = after_open
            .find(']')
            .ok_or_else(|| OpenCodeHttpError::InvalidUrl(base_url.to_string()))?;
        let ipv6 = &after_open[..close];
        let rem = &after_open[close + 1..];
        let port = if let Some(p) = rem.strip_prefix(':') {
            p.parse::<u16>()
                .map_err(|_| OpenCodeHttpError::InvalidUrl(base_url.to_string()))?
        } else if rem.is_empty() {
            80
        } else {
            return Err(OpenCodeHttpError::InvalidUrl(base_url.to_string()));
        };
        (format!("[{ipv6}]"), port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        let port = p
            .parse::<u16>()
            .map_err(|_| OpenCodeHttpError::InvalidUrl(base_url.to_string()))?;
        (h.to_string(), port)
    } else {
        (authority.to_string(), 80)
    };
    if host.is_empty() {
        return Err(OpenCodeHttpError::InvalidUrl(base_url.to_string()));
    }
    let connect_host = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(&host)
        .to_string();
    let host_header = if port == 80 {
        host
    } else {
        format!("{host}:{port}")
    };
    let base_path = path_part.trim_end_matches('/').to_string();
    Ok((connect_host, port, host_header, base_path))
}

impl OpenCodeHttpClient {
    pub fn new(base_url: &str, password: &str) -> Result<Self, OpenCodeHttpError> {
        let (host, port, host_header, base_path) = parse_http_url(base_url)?;
        Ok(Self {
            host,
            port,
            host_header,
            base_path,
            auth_header: basic_authorization(password),
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            subscription_timeout: DEFAULT_SUBSCRIPTION_TIMEOUT,
            silent_stream_timeout: DEFAULT_SILENT_STREAM_TIMEOUT,
        })
    }

    pub fn with_timeouts(
        mut self,
        request_timeout: Duration,
        subscription_timeout: Duration,
        silent_stream_timeout: Duration,
    ) -> Self {
        self.request_timeout = request_timeout;
        self.subscription_timeout = subscription_timeout;
        self.silent_stream_timeout = silent_stream_timeout;
        self
    }

    fn full_target(&self, path: &str, query: &[(&str, &str)]) -> String {
        let mut target = format!("{}{}", self.base_path, path);
        if !query.is_empty() {
            target.push('?');
            for (idx, (k, v)) in query.iter().enumerate() {
                if idx > 0 {
                    target.push('&');
                }
                target.push_str(&crate::ids::encode(k));
                target.push('=');
                target.push_str(&crate::ids::encode(v));
            }
        }
        target
    }

    async fn connect(&self, timeout: Duration) -> Result<TcpStream, OpenCodeHttpError> {
        let addr = format!("{}:{}", self.host, self.port);
        tokio::time::timeout(timeout, TcpStream::connect(addr))
            .await
            .map_err(|_| OpenCodeHttpError::Timeout(timeout))?
            .map_err(OpenCodeHttpError::Io)
    }

    async fn write_request(
        stream: &mut TcpStream,
        method: &str,
        target: &str,
        host_header: &str,
        auth_header: &str,
        accept: &str,
        body: Option<&[u8]>,
    ) -> Result<(), OpenCodeHttpError> {
        let mut req = format!(
            "{method} {target} HTTP/1.1\r\nHost: {host_header}\r\nAuthorization: {auth_header}\r\nAccept: {accept}\r\nConnection: close\r\n"
        );
        if let Some(bytes) = body {
            req.push_str("Content-Type: application/json\r\n");
            req.push_str(&format!("Content-Length: {}\r\n", bytes.len()));
        }
        req.push_str("\r\n");
        stream.write_all(req.as_bytes()).await?;
        if let Some(bytes) = body {
            stream.write_all(bytes).await?;
        }
        stream.flush().await?;
        Ok(())
    }

    pub async fn request(
        &self,
        method: &str,
        path: &str,
        query: &[(&str, &str)],
        body: Option<&Value>,
    ) -> Result<HttpResponse, OpenCodeHttpError> {
        let timeout = self.request_timeout;
        let encoded_body = match body {
            Some(v) => Some(serde_json::to_vec(v)?),
            None => None,
        };
        let target = self.full_target(path, query);
        tokio::time::timeout(timeout, async {
            let mut stream = self.connect(timeout).await?;
            Self::write_request(
                &mut stream,
                method,
                &target,
                &self.host_header,
                &self.auth_header,
                "application/json",
                encoded_body.as_deref(),
            )
            .await?;
            let mut reader = BufReader::new(stream);
            let (status, headers) = read_response_head(&mut reader).await?;
            let mut body_bytes = if status == 204 || status == 304 || method == "HEAD" {
                Vec::new()
            } else {
                read_response_body(&mut reader, &headers).await?
            };
            if method == "GET" && (200..300).contains(&status) {
                let is_list = is_message_list_path(path);
                let is_get = !is_list && is_message_get_path(path);
                if (is_list || is_get)
                    && let Ok(text) = std::str::from_utf8(&body_bytes)
                    && let Some(filled) = fill_compaction_body(text, is_list)
                {
                    body_bytes = filled.into_bytes();
                }
            }
            Ok(HttpResponse {
                status,
                headers,
                body: body_bytes,
            })
        })
        .await
        .map_err(|_| OpenCodeHttpError::Timeout(timeout))?
    }

    pub async fn request_json(
        &self,
        method: &str,
        path: &str,
        query: &[(&str, &str)],
        body: Option<&Value>,
    ) -> Result<Option<Value>, OpenCodeHttpError> {
        let resp = self.request(method, path, query, body).await?;
        if !(200..300).contains(&resp.status) {
            return Err(OpenCodeHttpError::Status {
                status: resp.status,
                body: String::from_utf8_lossy(&resp.body).into_owned(),
            });
        }
        if resp.status == 204 || resp.body.is_empty() {
            return Ok(None);
        }
        Ok(Some(resp.json()?))
    }

    pub async fn open_event_stream(&self) -> Result<OpenCodeEventStream, OpenCodeHttpError> {
        let sub_timeout = self.subscription_timeout;
        let target = self.full_target("/api/event", &[]);
        let (status, headers, reader) = tokio::time::timeout(sub_timeout, async {
            let mut stream = self.connect(sub_timeout).await?;
            Self::write_request(
                &mut stream,
                "GET",
                &target,
                &self.host_header,
                &self.auth_header,
                "text/event-stream",
                None,
            )
            .await?;
            let mut reader = BufReader::new(stream);
            let (status, headers) = read_response_head(&mut reader).await?;
            Ok::<_, OpenCodeHttpError>((status, headers, reader))
        })
        .await
        .map_err(|_| OpenCodeHttpError::Timeout(sub_timeout))??;

        if !(200..300).contains(&status) {
            let mut reader = reader;
            let body = read_response_body(&mut reader, &headers)
                .await
                .unwrap_or_default();
            return Err(OpenCodeHttpError::Status {
                status,
                body: String::from_utf8_lossy(&body).into_owned(),
            });
        }

        let chunked = headers
            .get("transfer-encoding")
            .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
        Ok(OpenCodeEventStream {
            reader,
            chunked,
            chunk_remaining: 0,
            chunk_eof: false,
            line_buf: Vec::new(),
            data_lines: Vec::new(),
            silent_timeout: self.silent_stream_timeout,
        })
    }

    /// Subscribes to `/api/event`, forwarding events until `stop` becomes `true`,
    /// reconnecting with bounded exponential backoff after disconnects or silent streams.
    pub async fn stream_events_with_reconnect<F>(
        &self,
        stop: watch::Receiver<bool>,
        initial_backoff: Duration,
        max_backoff: Duration,
        max_reconnects: Option<usize>,
        on_event: F,
    ) -> Result<usize, OpenCodeHttpError>
    where
        F: FnMut(SseStreamEvent) -> bool,
    {
        self.stream_events_with_disconnect(
            stop,
            initial_backoff,
            max_backoff,
            max_reconnects,
            on_event,
            || {},
        )
        .await
    }

    /// Same as `stream_events_with_reconnect`, invoking `on_disconnect` whenever an
    /// active SSE connection drops before `stop` is signalled.
    pub async fn stream_events_with_disconnect<F, D>(
        &self,
        mut stop: watch::Receiver<bool>,
        initial_backoff: Duration,
        max_backoff: Duration,
        max_reconnects: Option<usize>,
        mut on_event: F,
        mut on_disconnect: D,
    ) -> Result<usize, OpenCodeHttpError>
    where
        F: FnMut(SseStreamEvent) -> bool,
        D: FnMut(),
    {
        let mut backoff = initial_backoff;
        let mut reconnects = 0usize;
        let mut connected_once = false;
        loop {
            if *stop.borrow() {
                return Ok(reconnects);
            }
            let stream_res = tokio::select! {
                res = self.open_event_stream() => res,
                _ = wait_stop(&mut stop) => return Ok(reconnects),
            };
            let mut stream = match stream_res {
                Ok(s) => {
                    if connected_once {
                        reconnects += 1;
                    }
                    connected_once = true;
                    backoff = initial_backoff;
                    s
                }
                Err(err) => {
                    if let Some(limit) = max_reconnects
                        && reconnects >= limit
                    {
                        return Err(err);
                    }
                    reconnects += 1;
                    tokio::select! {
                        () = tokio::time::sleep(backoff) => {}
                        _ = wait_stop(&mut stop) => return Ok(reconnects),
                    }
                    backoff = (backoff * 2).min(max_backoff);
                    continue;
                }
            };
            loop {
                let next = tokio::select! {
                    ev = stream.next_event() => ev,
                    _ = wait_stop(&mut stop) => return Ok(reconnects),
                };
                match next {
                    Ok(Some(ev)) => {
                        if !on_event(ev) {
                            return Ok(reconnects);
                        }
                    }
                    Ok(None)
                    | Err(OpenCodeHttpError::SilentStream)
                    | Err(OpenCodeHttpError::Io(_))
                    | Err(OpenCodeHttpError::Protocol(_)) => {
                        on_disconnect();
                        if let Some(limit) = max_reconnects
                            && reconnects >= limit
                        {
                            return Ok(reconnects);
                        }
                        tokio::select! {
                            () = tokio::time::sleep(backoff) => {}
                            _ = wait_stop(&mut stop) => return Ok(reconnects),
                        }
                        backoff = (backoff * 2).min(max_backoff);
                        break;
                    }
                    Err(other) => return Err(other),
                }
            }
        }
    }
}

async fn wait_stop(stop: &mut watch::Receiver<bool>) {
    while !*stop.borrow() {
        if stop.changed().await.is_err() {
            return;
        }
    }
}

pub struct OpenCodeEventStream {
    reader: BufReader<TcpStream>,
    chunked: bool,
    chunk_remaining: usize,
    chunk_eof: bool,
    line_buf: Vec<u8>,
    data_lines: Vec<String>,
    silent_timeout: Duration,
}

impl OpenCodeEventStream {
    async fn read_sse_line(&mut self) -> Result<Option<String>, OpenCodeHttpError> {
        loop {
            if let Some(pos) = self.line_buf.iter().position(|&b| b == b'\n') {
                let mut line = self.line_buf.drain(..=pos).collect::<Vec<u8>>();
                if line.last() == Some(&b'\n') {
                    line.pop();
                }
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                return String::from_utf8(line)
                    .map(Some)
                    .map_err(|e| OpenCodeHttpError::Protocol(format!("invalid SSE UTF-8: {e}")));
            }
            let chunk = self.read_body_chunk().await?;
            if chunk.is_empty() {
                if self.line_buf.is_empty() {
                    return Ok(None);
                }
                let mut line = std::mem::take(&mut self.line_buf);
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                return String::from_utf8(line)
                    .map(Some)
                    .map_err(|e| OpenCodeHttpError::Protocol(format!("invalid SSE UTF-8: {e}")));
            }
            self.line_buf.extend_from_slice(&chunk);
        }
    }

    async fn read_body_chunk(&mut self) -> Result<Vec<u8>, OpenCodeHttpError> {
        if !self.chunked {
            let mut buf = vec![0u8; 4096];
            let n = tokio::time::timeout(self.silent_timeout, self.reader.read(&mut buf))
                .await
                .map_err(|_| OpenCodeHttpError::SilentStream)??;
            buf.truncate(n);
            return Ok(buf);
        }
        if self.chunk_eof {
            return Ok(Vec::new());
        }
        if self.chunk_remaining == 0 {
            let size_line =
                tokio::time::timeout(self.silent_timeout, read_crlf_line(&mut self.reader))
                    .await
                    .map_err(|_| OpenCodeHttpError::SilentStream)??
                    .ok_or_else(|| {
                        OpenCodeHttpError::Protocol("unexpected EOF in chunk size".into())
                    })?;
            let size_hex = size_line.split(';').next().unwrap_or("").trim();
            let size = usize::from_str_radix(size_hex, 16)
                .map_err(|_| OpenCodeHttpError::Protocol(format!("bad chunk size: {size_hex}")))?;
            if size == 0 {
                self.chunk_eof = true;
                return Ok(Vec::new());
            }
            self.chunk_remaining = size;
        }
        let want = self.chunk_remaining.min(4096);
        let mut buf = vec![0u8; want];
        let n = tokio::time::timeout(self.silent_timeout, self.reader.read(&mut buf))
            .await
            .map_err(|_| OpenCodeHttpError::SilentStream)??;
        if n == 0 {
            return Err(OpenCodeHttpError::Protocol(
                "unexpected EOF in chunk body".into(),
            ));
        }
        buf.truncate(n);
        self.chunk_remaining -= n;
        if self.chunk_remaining == 0 {
            let mut crlf = [0u8; 2];
            tokio::time::timeout(self.silent_timeout, self.reader.read_exact(&mut crlf))
                .await
                .map_err(|_| OpenCodeHttpError::SilentStream)??;
        }
        Ok(buf)
    }

    pub async fn next_event(&mut self) -> Result<Option<SseStreamEvent>, OpenCodeHttpError> {
        loop {
            let Some(line) = self.read_sse_line().await? else {
                if !self.data_lines.is_empty() {
                    let payload = std::mem::take(&mut self.data_lines).join("\n");
                    if let Some(ev) = decode_sse_payload(&payload) {
                        return Ok(Some(ev));
                    }
                }
                return Ok(None);
            };
            if line.is_empty() {
                if !self.data_lines.is_empty() {
                    let payload = std::mem::take(&mut self.data_lines).join("\n");
                    if let Some(ev) = decode_sse_payload(&payload) {
                        return Ok(Some(ev));
                    }
                }
                continue;
            }
            if line.starts_with(':') {
                continue;
            }
            if let Some(rest) = line.strip_prefix("data:") {
                let data = rest.strip_prefix(' ').unwrap_or(rest);
                self.data_lines.push(data.to_string());
            }
        }
    }
}

/// Decodes one SSE `data` payload, preserving unreadable execution boundaries
/// as Node's `OpenCode2Client.ts` does.
pub fn decode_sse_payload(data: &str) -> Option<SseStreamEvent> {
    let value = match serde_json::from_str::<Value>(data) {
        Ok(v) if v.is_object() && v.get("type").and_then(Value::as_str).is_some() => v,
        Ok(v) => {
            return classify_unreadable_envelope(&v);
        }
        Err(_) => return None,
    };
    Some(SseStreamEvent::Event(value))
}

fn classify_unreadable_envelope(v: &Value) -> Option<SseStreamEvent> {
    let event_type = v.get("type").and_then(Value::as_str)?;
    let session_id = v
        .get("data")
        .and_then(|d| d.get("sessionID"))
        .and_then(Value::as_str)?;
    if EXECUTION_ENDS.contains(&event_type) {
        return Some(SseStreamEvent::UnreadableExecutionEnded {
            execution_type: event_type.to_string(),
            session_id: session_id.to_string(),
        });
    }
    if event_type == "session.execution.started" {
        return Some(SseStreamEvent::UnreadableExecutionStarted {
            session_id: session_id.to_string(),
        });
    }
    None
}

async fn read_crlf_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
) -> Result<Option<String>, OpenCodeHttpError> {
    let mut line = String::new();
    let n = reader.read_line(&mut line).await?;
    if n == 0 {
        return Ok(None);
    }
    if line.ends_with('\n') {
        line.pop();
    }
    if line.ends_with('\r') {
        line.pop();
    }
    Ok(Some(line))
}

async fn read_response_head<R: AsyncBufRead + Unpin>(
    reader: &mut R,
) -> Result<(u16, BTreeMap<String, String>), OpenCodeHttpError> {
    let status_line = read_crlf_line(reader)
        .await?
        .ok_or_else(|| OpenCodeHttpError::Protocol("empty HTTP response".into()))?;
    let mut parts = status_line.split_whitespace();
    let _version = parts
        .next()
        .ok_or_else(|| OpenCodeHttpError::Protocol(format!("bad status line: {status_line}")))?;
    let status_str = parts
        .next()
        .ok_or_else(|| OpenCodeHttpError::Protocol(format!("bad status line: {status_line}")))?;
    let status = status_str
        .parse::<u16>()
        .map_err(|_| OpenCodeHttpError::Protocol(format!("bad status code: {status_str}")))?;
    let mut headers = BTreeMap::new();
    while let Some(line) = read_crlf_line(reader).await? {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    Ok((status, headers))
}

async fn read_response_body<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    headers: &BTreeMap<String, String>,
) -> Result<Vec<u8>, OpenCodeHttpError> {
    if headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"))
    {
        let mut out = Vec::new();
        loop {
            let line = read_crlf_line(reader)
                .await?
                .ok_or_else(|| OpenCodeHttpError::Protocol("truncated chunk size".into()))?;
            let hex = line.split(';').next().unwrap_or("").trim();
            let size = usize::from_str_radix(hex, 16)
                .map_err(|_| OpenCodeHttpError::Protocol(format!("bad chunk size: {hex}")))?;
            if size == 0 {
                break;
            }
            let start = out.len();
            out.resize(start + size, 0);
            reader.read_exact(&mut out[start..]).await?;
            let mut crlf = [0u8; 2];
            reader.read_exact(&mut crlf).await?;
        }
        return Ok(out);
    }
    if let Some(len) = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
    {
        let mut buf = vec![0u8; len];
        reader.read_exact(&mut buf).await?;
        return Ok(buf);
    }
    let mut buf = Vec::new();
    reader.read_to_end(&mut buf).await?;
    Ok(buf)
}

fn is_message_list_path(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/api/session/") else {
        return false;
    };
    let Some((session_id, tail)) = rest.split_once('/') else {
        return false;
    };
    !session_id.is_empty() && tail == "message"
}

fn is_message_get_path(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/api/session/") else {
        return false;
    };
    let mut segs = rest.split('/');
    matches!(
        (segs.next(), segs.next(), segs.next(), segs.next()),
        (Some(sid), Some("message"), Some(mid), None) if !sid.is_empty() && !mid.is_empty()
    )
}

fn fill_compaction_recent(message: &mut Value) -> bool {
    let Some(obj) = message.as_object_mut() else {
        return false;
    };
    if obj.get("type").and_then(Value::as_str) != Some("compaction") {
        return false;
    }
    let status = obj.get("status").and_then(Value::as_str);
    if !matches!(status, Some("running" | "completed")) || obj.contains_key("recent") {
        return false;
    }
    let recent = obj
        .get("metadata")
        .and_then(|m| m.get("recent"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    obj.insert("recent".to_string(), json!(recent));
    true
}

/// OpenCode 2.1 dropped compaction `recent`, which older schemas require.
pub fn fill_compaction_body(text: &str, list: bool) -> Option<String> {
    if !text.contains("\"compaction\"") && !text.contains("\\u") {
        return None;
    }
    let mut value: Value = serde_json::from_str(text).ok()?;
    let mut changed = false;
    if list {
        if let Some(arr) = value.get_mut("data").and_then(Value::as_array_mut) {
            for item in arr {
                if fill_compaction_recent(item) {
                    changed = true;
                }
            }
        }
    } else if let Some(data) = value.get_mut("data") {
        changed = fill_compaction_recent(data);
    }
    changed
        .then(|| serde_json::to_string(&value).ok())
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_utf8_basic_auth() {
        assert_eq!(basic_authorization("secret"), "Basic b3BlbmNvZGU6c2VjcmV0");
        assert_eq!(basic_authorization("päss"), "Basic b3BlbmNvZGU6cMOkc3M=");
    }

    #[test]
    fn fills_missing_compaction_recent() {
        let input = r#"{"data":[{"type":"compaction","status":"completed","metadata":{"recent":"hi"}},{"type":"compaction","status":"running"}]}"#;
        let out = fill_compaction_body(input, true);
        let parsed: Value =
            serde_json::from_str(out.as_deref().unwrap_or("")).unwrap_or(Value::Null);
        assert_eq!(parsed["data"][0]["recent"], "hi");
        assert_eq!(parsed["data"][1]["recent"], "");
    }

    #[test]
    fn matches_message_paths() {
        assert!(is_message_list_path("/api/session/ses_1/message"));
        assert!(!is_message_list_path("/api/session/ses_1/message/m1"));
        assert!(is_message_get_path("/api/session/ses_1/message/m1"));
    }
}
