//! `/ws/voice`: one socket is one live recording, answered chunk by chunk.

use std::{sync::Arc, time::Duration};

use axum::{
    extract::{
        Query, State,
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use std::collections::HashMap;

use super::{
    Voice,
    cloud::{self, Reason},
    gemini::Live,
    keys::{self, Credential},
    local::Stream,
    options::{self, Encoding, MAX_CHUNK_BYTES, MAX_OPTIONS_BYTES, Options},
    secrets,
    text::{self, Corrector},
};
use crate::{state::AppState, work, ws};

const MAX_VOICE_SOCKETS: usize = 32;
static VOICE_SOCKETS: tokio::sync::Semaphore =
    tokio::sync::Semaphore::const_new(MAX_VOICE_SOCKETS);

// A recording client streams continuously; silence is the only sign it is gone.
const IDLE: Duration = Duration::from_secs(15);
/// The client gives up on a frame after the same time.
const STALLED: Duration = Duration::from_secs(120);
const FAILED: &str = "Live transcription failed. Please try recording again.";

pub async fn upgrade(
    State(state): State<Arc<AppState>>,
    axum::Extension(voice): axum::Extension<Voice>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    socket: WebSocketUpgrade,
) -> Response {
    let ticket = query.get("wsTicket").cloned();
    let proof = headers
        .get("dpop")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
        .or_else(|| query.get("dpop").cloned());
    let store = state.auth.clone();
    let session = work::auth(move || {
        store.authenticate_media_upgrade(&headers, ticket.as_deref(), proof.as_deref(), "/ws/voice")
    })
    .await;
    let Some(Ok(session)) = session else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if !session.has_permission("orchestration:operate") {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Ok(permit) = VOICE_SOCKETS.try_acquire() else {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    };
    let Some((auth_changes, db_changes)) =
        ws::subscribe_session_changes(&state.auth, &state.db_watch, &session.session_id)
    else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let ended = ws::monitor_session(state.clone(), session, auth_changes, db_changes);
    socket
        .max_message_size(MAX_OPTIONS_BYTES + 1024)
        .on_upgrade(move |socket| async move {
            let _permit = permit;
            tokio::select! {
                () = run(socket, voice) => {}
                () = ended => {}
            }
        })
}

enum Command {
    Start {
        options: Options,
        encoding: Encoding,
        partial_text: bool,
        gemini: bool,
    },
    Finish,
}

fn command(text: &str) -> Option<Command> {
    let value: Value = serde_json::from_str(text).ok()?;
    match value.get("type")?.as_str()? {
        "finish" => Some(Command::Finish),
        "start" => Some(Command::Start {
            options: options::decode_options(value.get("options")?)?,
            encoding: match value.get("audioEncoding") {
                None => Encoding::Float32,
                Some(encoding) => match encoding.as_str()? {
                    "float32" => Encoding::Float32,
                    "pcm16" => Encoding::Pcm16,
                    _ => return None,
                },
            },
            partial_text: match value.get("partialText") {
                None => true,
                Some(partial) => partial.as_bool()?,
            },
            gemini: match value.get("provider") {
                None => false,
                Some(provider) if provider == "gemini" => true,
                Some(_) => return None,
            },
        }),
        _ => None,
    }
}

struct Gemini {
    live: Box<Live>,
    options: Options,
    encoding: Encoding,
    partial_text: bool,
    corrector: Corrector,
    revision: i64,
}

impl Gemini {
    /// The transcript as it is added to the draft.
    fn transcript(&self) -> String {
        text::finish_cloud_text(
            &self.live.words.all(),
            &self.options,
            &text::cloud_language(&self.options.language),
        )
    }

    fn failure(&self, reason: Reason) -> Value {
        json!({ "type": "error", "message": reason.gemini_message(), "text": self.transcript() })
    }

    async fn feed(&mut self, bytes: &[u8]) -> Result<Value, Value> {
        let pcm = match self.encoding {
            Encoding::Pcm16 if !bytes.is_empty() && bytes.len().is_multiple_of(2) => bytes.to_vec(),
            Encoding::Float32 => match options::decode_pcm(bytes, Encoding::Float32) {
                Some(samples) => options::encode_pcm16(&samples),
                None => return Err(error(FAILED)),
            },
            _ => return Err(error(FAILED)),
        };
        if let Err(reason) = self.live.audio(&pcm).await {
            return Err(self.failure(reason));
        }
        self.revision += 1;
        let words = &self.live.words;
        let shown = if self.partial_text {
            json!({
                "committed": self.corrector.correct(&words.committed),
                "tentative": words.tentative,
            })
        } else {
            Value::Null
        };
        Ok(json!({ "type": "update", "revision": self.revision, "text": shown }))
    }
}

enum Engine {
    None,
    Local(Box<Stream>),
    Gemini(Box<Gemini>),
}

fn error(message: &str) -> Value {
    json!({ "type": "error", "message": message })
}

async fn start(
    voice: &Voice,
    options: Options,
    encoding: Encoding,
    partial_text: bool,
    gemini: bool,
) -> Result<Engine, Value> {
    if !gemini {
        return voice
            .speech
            .stream(options, encoding, partial_text)
            .await
            .map(|stream| Engine::Local(Box::new(stream)))
            .map_err(|_| error(FAILED));
    }
    let refuse = |reason: Reason| error(reason.gemini_message());
    let key = match keys::credential(&voice.settings, "gemini") {
        Ok(Some(Credential::Literal(key))) => Some(key),
        Ok(Some(Credential::Reference(stored))) => secrets::read(&voice.settings, &stored).await,
        Ok(None) => return Err(refuse(Reason::MissingKey)),
        Err(_) => return Err(error(FAILED)),
    }
    .filter(|key| cloud::is_api_key(key))
    .ok_or_else(|| refuse(Reason::UnreadableKey))?;
    let live = Live::connect(&key, &options).await.map_err(refuse)?;
    Ok(Engine::Gemini(Box::new(Gemini {
        live: Box::new(live),
        corrector: Corrector::new(&[], &options.words),
        options,
        encoding,
        partial_text,
        revision: 0,
    })))
}

/// What to send for one frame, and whether it ends the recording.
async fn receive(voice: &Voice, engine: &mut Engine, frame: Message) -> (Value, Option<u16>) {
    let fail = |event: Value| (event, Some(1008));
    match frame {
        Message::Text(text) => match command(&text) {
            None if text.len() > MAX_OPTIONS_BYTES => fail(error("Invalid speech stream command.")),
            None => fail(error(FAILED)),
            Some(Command::Start {
                options,
                encoding,
                partial_text,
                gemini,
            }) => {
                if !matches!(engine, Engine::None) {
                    return fail(error("Speech stream already started."));
                }
                match start(voice, options, encoding, partial_text, gemini).await {
                    Ok(started) => {
                        *engine = started;
                        (json!({ "type": "ready" }), None)
                    }
                    Err(event) => fail(event),
                }
            }
            Some(Command::Finish) => {
                let finished =
                    |text: String| (json!({ "type": "finished", "text": text }), Some(1000));
                match engine {
                    Engine::None => fail(error("Start speech transcription before finishing.")),
                    Engine::Local(stream) => match stream.finish().await {
                        Ok(text) => finished(text),
                        Err(_) => fail(error(FAILED)),
                    },
                    Engine::Gemini(gemini) => match gemini.live.finish().await {
                        Ok(()) => finished(gemini.transcript()),
                        Err(reason) => fail(gemini.failure(reason)),
                    },
                }
            }
        },
        Message::Binary(bytes) => {
            if bytes.len() > MAX_CHUNK_BYTES {
                return fail(error("Speech audio chunk is too large."));
            }
            match engine {
                Engine::None => fail(error("Start speech transcription before sending audio.")),
                Engine::Local(stream) => match stream.feed(&bytes).await {
                    Ok((revision, text)) => (
                        json!({ "type": "update", "revision": revision, "text": text }),
                        None,
                    ),
                    Err(_) => fail(error(FAILED)),
                },
                Engine::Gemini(gemini) => match gemini.feed(&bytes).await {
                    Ok(update) => (update, None),
                    Err(event) => fail(event),
                },
            }
        }
        _ => fail(error(FAILED)),
    }
}

async fn send(socket: &mut WebSocket, event: &Value, close: Option<u16>) -> bool {
    let sent = socket.send(Message::text(event.to_string())).await.is_ok();
    if let Some(code) = close {
        let reason = if code == 1008 {
            "Speech stream ended"
        } else {
            ""
        };
        let _ = socket
            .send(Message::Close(Some(CloseFrame {
                code,
                reason: reason.into(),
            })))
            .await;
        // Let the client answer the close before the connection goes.
        let _ = tokio::time::timeout(Duration::from_secs(1), async {
            while let Some(Ok(_)) = socket.recv().await {}
        })
        .await;
    }
    sent && close.is_none()
}

async fn run(mut socket: WebSocket, voice: Voice) {
    let mut engine = Engine::None;
    loop {
        let frame = match &mut engine {
            // Gemini can end the session at any moment; say so as soon as it does.
            Engine::Gemini(gemini) => tokio::select! {
                frame = tokio::time::timeout(IDLE, socket.recv()) => frame,
                heard = gemini.live.listen() => match heard {
                    Ok(()) => continue,
                    Err(reason) => {
                        let event = gemini.failure(reason);
                        send(&mut socket, &event, Some(1008)).await;
                        break;
                    }
                },
            },
            _ => tokio::time::timeout(IDLE, socket.recv()).await,
        };
        let Ok(Some(Ok(frame))) = frame else { break };
        if matches!(frame, Message::Ping(_) | Message::Pong(_)) {
            continue;
        }
        if matches!(frame, Message::Close(_)) {
            break;
        }
        let Ok((event, close)) =
            tokio::time::timeout(STALLED, receive(&voice, &mut engine, frame)).await
        else {
            break;
        };
        if !send(&mut socket, &event, close).await {
            break;
        }
    }
    if let Engine::Local(stream) = engine {
        stream.abandon().await;
    }
}
