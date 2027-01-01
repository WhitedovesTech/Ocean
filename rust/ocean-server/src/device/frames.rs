//! Browsers paint a `multipart/x-mixed-replace` part only once the next begins,
//! and the hub writes a part only when the screen changes. So the last complete
//! part is sent once more after a short quiet, as `mjpegStillFrame.ts` does.

use std::{fmt::Display, time::Duration};

use axum::body::Bytes;
use futures_util::{Stream, StreamExt};

const QUIET: Duration = Duration::from_millis(100);
const MAX_HEADER_BYTES: usize = 16 * 1024;
// Simulator frames are far smaller; a larger claim is unknown framing.
const MAX_PART_BYTES: usize = 16 * 1024 * 1024;

/// Follows the hub's framing (`--frame`, `Content-Length`, a blank line, body,
/// CRLF) and keeps the last complete part as views into the chunks. Any other
/// framing turns tracking off.
#[derive(Default)]
struct Parts {
    pieces: Vec<Bytes>,
    size: usize,
    end: Option<usize>,
    off: bool,
    /// The last complete part, while the stream sits at a part boundary.
    still: Option<Vec<Bytes>>,
}

fn blank_line(bytes: &[u8]) -> Option<usize> {
    bytes.windows(4).position(|window| window == b"\r\n\r\n")
}

fn part_length(header: &[u8]) -> Option<usize> {
    let text: String = header.iter().map(|byte| char::from(*byte)).collect();
    if !text.starts_with("--") {
        return None;
    }
    let length = text.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("content-length")
            .then(|| value.trim().parse::<usize>().ok())?
    })?;
    (length <= MAX_PART_BYTES).then_some(length)
}

impl Parts {
    fn feed(&mut self, chunk: &Bytes) {
        if self.off {
            return;
        }
        let mut rest = chunk.clone();
        let mut last = None;
        while !rest.is_empty() {
            let end = match self.end {
                Some(end) => end,
                None => {
                    // Only a header's worth of the new chunk joins the scan.
                    let mut head: Vec<u8> = self.pieces.concat();
                    head.extend_from_slice(&rest[..rest.len().min(MAX_HEADER_BYTES + 4)]);
                    let found = blank_line(&head);
                    if found.is_none() && head.len() <= MAX_HEADER_BYTES {
                        self.size += rest.len();
                        self.pieces.push(rest);
                        break;
                    }
                    let Some(end) = found
                        .filter(|at| *at <= MAX_HEADER_BYTES)
                        .and_then(|at| Some(at + 4 + part_length(&head[..at])? + 2))
                    else {
                        self.off = true;
                        break;
                    };
                    self.end = Some(end);
                    end
                }
            };
            let taken = rest.split_to(rest.len().min(end - self.size));
            self.size += taken.len();
            self.pieces.push(taken);
            if self.size < end {
                break;
            }
            let complete = std::mem::take(&mut self.pieces);
            let tail: Vec<u8> = complete
                .iter()
                .rev()
                .flat_map(|piece| piece.iter().rev())
                .take(2)
                .copied()
                .collect();
            if tail != b"\n\r" {
                self.off = true;
                break;
            }
            last = Some(complete);
            self.size = 0;
            self.end = None;
        }
        if self.off {
            self.pieces.clear();
        }
        self.still = if !self.off && self.size == 0 {
            last.or_else(|| self.still.take())
        } else {
            None
        };
    }
}

pub fn repeat_still_frame<E: Display + Send + 'static>(
    body: impl Stream<Item = Result<Bytes, E>> + Send + Unpin + 'static,
) -> impl Stream<Item = Result<Bytes, E>> + Send + 'static {
    futures_util::stream::unfold(
        (body, Parts::default()),
        |(mut body, mut parts)| async move {
            let next = if parts.still.is_none() {
                body.next().await
            } else {
                // Reading again after the pause keeps a frame that was arriving.
                match tokio::time::timeout(QUIET, body.next()).await {
                    Ok(next) => next,
                    Err(_) => {
                        let again = parts.still.take().unwrap_or_default().concat();
                        return Some((Ok(Bytes::from(again)), (body, parts)));
                    }
                }
            };
            let next = next?;
            if let Ok(chunk) = &next {
                parts.feed(chunk);
            }
            Some((next, (body, parts)))
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_whole_part_is_kept_for_repeating() {
        let part = b"--frame\r\nContent-Type: image/jpeg\r\nContent-Length: 3\r\n\r\nabc\r\n";
        let mut parts = Parts::default();
        parts.feed(&Bytes::from_static(&part[..20]));
        assert!(parts.still.is_none());
        parts.feed(&Bytes::from_static(&part[20..]));
        assert_eq!(parts.still.clone().map(|p| p.concat()), Some(part.to_vec()));
        parts.feed(&Bytes::from_static(
            b"--frame\r\nContent-Length: 3\r\n\r\nx",
        ));
        assert!(parts.still.is_none());
    }
}
