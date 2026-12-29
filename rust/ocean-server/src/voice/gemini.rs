//! Live transcription with the user's Gemini key, over the Live API WebSocket:
//! <https://ai.google.dev/gemini-api/docs/live-api/live-transcribe>.
//!
//! The documented way to authenticate is the `key` query value, so nothing here
//! logs or returns an address, a close reason or a library error.

use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{FutureExt, SinkExt, StreamExt};
use reqwest::Url;
use serde_json::{Value, json};
use tokio::{net::TcpStream, time::Instant};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{Error, Message, protocol::CloseFrame},
};

use super::{
    cloud::{self, Reason},
    options::Options,
    text,
};

pub const MODEL: &str = "gemini-transcribe-live-1";
const ADDRESS: &str = "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent";
const CONNECT_DEADLINE: Duration = Duration::from_secs(10);
/// After the audio ends, how long silence means the transcript is complete.
const SETTLED: Duration = Duration::from_millis(1_500);
/// The same while a partial phrase still waits for its final text.
const UNSETTLED: Duration = Duration::from_secs(5);
const FINISH_DEADLINE: Duration = Duration::from_secs(15);
/// 100 ms of 16 kHz PCM16, the documented chunk size.
const CHUNK_BYTES: usize = 3_200;

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// What has been heard: finished segments, and the phrase still being spoken.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Words {
    pub committed: String,
    pub tentative: String,
}

fn unspaced(c: char) -> bool {
    matches!(u32::from(c), 0x3000..=0x9FFF | 0xF900..=0xFAFF | 0xFF00..=0xFFEF)
}

const MAX_TRANSCRIPT_BYTES: usize = 8 * 1024 * 1024;

fn needs_space(left: &str, right: &str) -> bool {
    match (left.chars().next_back(), right.chars().next()) {
        (Some(a), Some(b)) => {
            !a.is_whitespace()
                && !b.is_whitespace()
                && !".,!?;:%)]}".contains(b)
                && !unspaced(a)
                && !unspaced(b)
        }
        _ => false,
    }
}

fn push_joined(target: &mut String, right: &str, limit: usize) {
    let space = needs_space(target, right);
    let extra = usize::from(space);
    let room = limit.saturating_sub(target.len());
    if room <= extra {
        return;
    }
    let mut end = right.len().min(room - extra);
    while !right.is_char_boundary(end) {
        end -= 1;
    }
    if end == 0 {
        return;
    }
    if space {
        target.push(' ');
    }
    target.push_str(&right[..end]);
}

fn joined(left: &str, right: &str) -> String {
    let mut out = left.to_string();
    push_joined(&mut out, right, MAX_TRANSCRIPT_BYTES);
    out
}

impl Words {
    /// Takes one server message; `true` when it closed a turn.
    fn read(&mut self, message: &Value) -> bool {
        let content = &message["serverContent"];
        if let Some(segment) = content["inputTranscription"]["text"].as_str() {
            push_joined(&mut self.committed, segment, MAX_TRANSCRIPT_BYTES);
            self.tentative.clear();
        }
        if let Some(partial) = content["interimInputTranscription"]["text"].as_str() {
            let mut end = partial.len().min(MAX_TRANSCRIPT_BYTES);
            while !partial.is_char_boundary(end) {
                end -= 1;
            }
            self.tentative.clear();
            self.tentative.push_str(&partial[..end]);
        }
        content["turnComplete"] == true || content["generationComplete"] == true
    }

    /// Everything received, for a session that ended early.
    pub fn all(&self) -> String {
        joined(&self.committed, &self.tentative).trim().to_string()
    }
}

/// The reason behind a close, without keeping Google's text.
fn close_reason(frame: Option<&CloseFrame>, going_away: bool) -> Reason {
    let (code, reason) = frame.map_or((0, String::new()), |frame| {
        (u16::from(frame.code), frame.reason.to_lowercase())
    });
    let says = |words: &[&str]| words.iter().any(|word| reason.contains(word));
    if says(&["quota", "exhausted", "rate limit", "429"]) {
        Reason::RateLimit
    } else if says(&[
        "api key",
        "api_key",
        "credential",
        "permission",
        "authenticat",
    ]) {
        Reason::RejectedKey
    } else if code == 1008 && says(&["model"]) {
        Reason::ModelUnavailable
    } else if going_away || says(&["duration", "deadline", "inactivity"]) {
        Reason::SessionEnded
    } else {
        Reason::Unavailable
    }
}

fn connect_reason(error: &Error) -> Reason {
    match error {
        Error::Http(response) => match response.status().as_u16() {
            400 | 401 | 403 => Reason::RejectedKey,
            404 => Reason::ModelUnavailable,
            429 => Reason::RateLimit,
            _ => Reason::Unavailable,
        },
        _ => Reason::Unavailable,
    }
}

fn setup(options: &Options) -> Value {
    let language = text::cloud_language(&options.language);
    let languages: Vec<&str> = [language.as_str()]
        .into_iter()
        .filter(|language| *language != "auto")
        .collect();
    let mut transcription = json!({ "languageCodes": languages });
    let vocabulary = text::recognition_words(
        &options.hints,
        options.words.iter().map(|word| word.term.as_str()),
        |_| true,
    );
    if !vocabulary.is_empty() {
        transcription["customVocabulary"] = json!(vocabulary);
    }
    json!({ "setup": {
        "model": format!("models/{MODEL}"),
        "generationConfig": { "responseModalities": ["TEXT"] },
        "inputAudioTranscription": transcription,
    } })
}

pub struct Live {
    socket: Socket,
    pub words: Words,
    going_away: bool,
}

impl Live {
    pub async fn connect(key: &str, options: &Options) -> Result<Self, Reason> {
        let mut address = Url::parse(&cloud::endpoint(ADDRESS)).map_err(|_| Reason::Unavailable)?;
        address.query_pairs_mut().append_pair("key", key);
        let open = async {
            let (socket, _) = connect_async(address.as_str())
                .await
                .map_err(|error| connect_reason(&error))?;
            let mut live = Self {
                socket,
                words: Words::default(),
                going_away: false,
            };
            live.send(setup(options)).await?;
            // No audio is sent until the session says it is ready.
            while live.next().await?.0.get("setupComplete").is_none() {}
            Ok(live)
        };
        tokio::time::timeout(CONNECT_DEADLINE, open)
            .await
            .unwrap_or(Err(Reason::Unavailable))
    }

    async fn send(&mut self, message: Value) -> Result<(), Reason> {
        self.socket
            .send(Message::text(message.to_string()))
            .await
            .map_err(|_| Reason::Unavailable)
    }

    /// The next message, and whether it closed a turn. Safe to cancel.
    async fn next(&mut self) -> Result<(Value, bool), Reason> {
        loop {
            let frame = self
                .socket
                .next()
                .await
                .ok_or_else(|| close_reason(None, self.going_away))?
                .map_err(|_| Reason::Unavailable)?;
            // The service sends its JSON in text and in binary frames.
            let body = match &frame {
                Message::Text(text) => text.as_bytes(),
                Message::Binary(bytes) => bytes,
                Message::Close(frame) => {
                    return Err(close_reason(frame.as_ref(), self.going_away));
                }
                _ => continue,
            };
            let message: Value = serde_json::from_slice(body).map_err(|_| Reason::Unavailable)?;
            if let Some(error) = message.get("error") {
                return Err(match error["code"].as_u64() {
                    Some(401 | 403) => Reason::RejectedKey,
                    Some(429) => Reason::RateLimit,
                    _ => Reason::Unavailable,
                });
            }
            self.going_away |= message.get("goAway").is_some();
            let turn = self.words.read(&message);
            return Ok((message, turn));
        }
    }

    /// Waits for the next change to [`Self::words`]. Safe to cancel.
    pub async fn listen(&mut self) -> Result<(), Reason> {
        self.next().await.map(|_| ())
    }

    pub async fn audio(&mut self, pcm16: &[u8]) -> Result<(), Reason> {
        for chunk in pcm16.chunks(CHUNK_BYTES) {
            self.send(json!({ "realtimeInput": { "audio": {
                "data": STANDARD.encode(chunk),
                "mimeType": "audio/pcm;rate=16000",
            } } }))
            .await?;
            // Read what is waiting, so neither side fills the other's buffer.
            while let Some(received) = self.next().now_or_never() {
                received?;
            }
        }
        Ok(())
    }

    /// Ends the audio and waits for the last words.
    pub async fn finish(&mut self) -> Result<(), Reason> {
        self.send(json!({ "realtimeInput": { "audioStreamEnd": true } }))
            .await?;
        let deadline = Instant::now() + FINISH_DEADLINE;
        loop {
            let quiet = if self.words.tentative.is_empty() {
                SETTLED
            } else {
                UNSETTLED
            };
            let until = deadline.min(Instant::now() + quiet);
            match tokio::time::timeout_at(until, self.next()).await {
                Err(_) => break,
                Ok(Ok((_, turn))) if turn && self.words.tentative.is_empty() => break,
                Ok(Ok(_)) => {}
                Ok(Err(reason)) => return Err(reason),
            }
        }
        let _ = tokio::time::timeout(Duration::from_millis(500), self.socket.close(None)).await;
        Ok(())
    }
}

/// A whole recording through one live session.
pub async fn transcribe(key: &str, pcm16: &[u8], options: &Options) -> Result<String, Reason> {
    let mut live = Live::connect(key, options).await?;
    live.audio(pcm16).await?;
    live.finish().await?;
    Ok(text::finish_cloud_text(
        &live.words.all(),
        options,
        &text::cloud_language(&options.language),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segments_append_and_interim_text_is_replaced() {
        let mut words = Words::default();
        for message in [
            json!({"serverContent": {"interimInputTranscription": {"text": "hel"}}}),
            json!({"serverContent": {"interimInputTranscription": {"text": "hello"}}}),
            json!({"serverContent": {"inputTranscription": {"text": "Hello there."}}}),
            json!({"serverContent": {"inputTranscription": {"text": "Again"}}}),
            json!({"serverContent": {"interimInputTranscription": {"text": "and"}}}),
        ] {
            words.read(&message);
        }
        assert_eq!(words.committed, "Hello there. Again");
        assert_eq!(words.all(), "Hello there. Again and");
    }

    #[test]
    fn push_joined_caps_growth_on_char_boundary() {
        let mut out = String::new();
        push_joined(&mut out, "héllo", 4);
        assert_eq!(out, "h\u{00e9}l");
        push_joined(&mut out, "world", 4);
        assert_eq!(out, "h\u{00e9}l");
    }
}
