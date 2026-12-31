//! Dictation through a provider with the user's own key, as `CloudSpeech.ts`.

use std::{
    sync::{Arc, LazyLock},
    time::{Duration, Instant},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::{
    Client, StatusCode, Url,
    multipart::{Form, Part},
    redirect::Policy,
};
use serde_json::{Value, json};
use tokio::sync::Mutex;

use super::{
    keys::{self, Credential},
    options::{self, Encoding, Options},
    secrets, text,
};
use crate::settings::SettingsStore;

pub const PROVIDERS: [&str; 5] = ["openai", "xai", "openrouter", "elevenlabs", "gemini"];
const TRANSCRIBE_DEADLINE: Duration = Duration::from_secs(120);
const CATALOG_DEADLINE: Duration = Duration::from_secs(10);
const CATALOG_LIFETIME: Duration = Duration::from_secs(600);
/// A provider's answer is a transcript or a model list, never this large.
const MAX_REPLY_BYTES: usize = 8 * 1024 * 1024;

/// Why a cloud request failed, in the words the contract knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    MissingKey,
    KeyChanged,
    UnreadableKey,
    RejectedKey,
    RateLimit,
    ModelUnavailable,
    Unavailable,
    SessionEnded,
}

impl Reason {
    pub fn wire(self) -> &'static str {
        match self {
            Self::MissingKey => "missing-key",
            Self::KeyChanged => "key-changed",
            Self::UnreadableKey => "unreadable-key",
            Self::RejectedKey => "rejected-key",
            Self::RateLimit => "rate-limit",
            Self::ModelUnavailable => "model-unavailable",
            Self::Unavailable => "unavailable",
            Self::SessionEnded => "session-ended",
        }
    }

    /// The sentence `CloudSpeechError` shows for Gemini, sent over the live socket.
    pub fn gemini_message(self) -> &'static str {
        match self {
            Self::MissingKey => "Add your Gemini API key in Settings → Voice.",
            Self::KeyChanged => "The Gemini key changed before your recording was sent. Try again.",
            Self::UnreadableKey => {
                "Couldn’t read the Gemini API key. Unlock the vault on the selected environment or update the key in Settings → Voice. No audio was sent to Gemini."
            }
            Self::RejectedKey => {
                "Gemini rejected this API key. Check its permissions and billing in Settings → Voice."
            }
            Self::RateLimit => {
                "Gemini reached a usage limit. Check the account's quota or try again later."
            }
            Self::ModelUnavailable => {
                "The chosen model isn’t available on Gemini. Choose another model in Settings → Voice."
            }
            Self::Unavailable => "Gemini couldn’t transcribe this recording. Try again later.",
            Self::SessionEnded => {
                "Gemini ended the live session. It lasts up to 10 minutes; record again to continue."
            }
        }
    }
}

pub enum TranscribeError {
    InvalidAudio,
    Cloud(Reason),
    Internal,
}

impl From<Reason> for TranscribeError {
    fn from(reason: Reason) -> Self {
        Self::Cloud(reason)
    }
}

/// Debug builds only: every provider address moves under a loopback server, so
/// comparisons never reach a real provider.
pub fn endpoint(url: &str) -> String {
    #[cfg(debug_assertions)]
    if let Ok(base) = std::env::var("OCEAN_DEV_SPEECH_ENDPOINT")
        && base.starts_with("http://127.0.0.1:")
        && let Some((scheme, rest)) = url.split_once("://")
    {
        let base = base.trim_end_matches('/');
        let base = match scheme {
            "wss" => base.replacen("http://", "ws://", 1),
            _ => base.to_string(),
        };
        return format!("{base}/{rest}");
    }
    url.to_string()
}

/// No redirects and no system proxy: a key goes only where this code sends it.
pub fn http_client() -> Option<Client> {
    static CLIENT: LazyLock<Option<Client>> = LazyLock::new(|| {
        Client::builder()
            .redirect(Policy::none())
            .no_proxy()
            .build()
            .ok()
    });
    CLIENT.clone()
}

pub async fn body_of(mut response: reqwest::Response, limit: usize) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if body.len() + chunk.len() > limit {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    Some(body)
}

async fn json_of(response: reqwest::Response) -> Option<Value> {
    serde_json::from_slice(&body_of(response, MAX_REPLY_BYTES).await?).ok()
}

/// An exact `author/model` slug, as `CloudSpeechModelId`.
pub fn is_model_id(id: &str) -> bool {
    static PATTERN: std::sync::LazyLock<Option<regex::Regex>> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)^[a-z\d][a-z\d.-]*/[a-z\d][a-z\d._-]*$").ok()
    });
    let Some(pattern) = PATTERN.as_ref() else {
        return false;
    };
    (3..=160).contains(&options::length(id))
        && !id.to_ascii_lowercase().starts_with("openrouter/")
        && pattern.is_match(id)
}

/// `CloudSpeechApiKey`: printable ASCII, and not an address pasted by mistake.
pub fn is_api_key(key: &str) -> bool {
    let has_scheme = key.split_once("://").is_some_and(|(scheme, _)| {
        let mut chars = scheme.chars();
        chars.next().is_some_and(|c| c.is_ascii_alphabetic())
            && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
    });
    !key.is_empty() && key.len() <= 4096 && !has_scheme && key.bytes().all(|b| b.is_ascii_graphic())
}

#[derive(Debug, Clone)]
pub struct Model {
    pub id: String,
    pub name: String,
}

type Catalog = Arc<Mutex<Option<(Instant, Vec<Model>)>>>;

#[derive(Clone, Default)]
pub struct Cloud {
    catalog: Catalog,
}

impl Cloud {
    /// OpenRouter's public transcription models, kept for ten minutes. The lock
    /// is held while fetching so requests share one fetch.
    pub async fn models(&self) -> Result<Vec<Model>, Reason> {
        let mut kept = self.catalog.lock().await;
        if let Some((fetched, models)) = kept.as_ref()
            && fetched.elapsed() < CATALOG_LIFETIME
        {
            return Ok(models.clone());
        }
        let url = endpoint(
            "https://openrouter.ai/api/v1/models?output_modalities=transcription&zdr=true",
        );
        let fetch = async {
            let response = http_client()?.get(url).send().await.ok()?;
            if !response.status().is_success() {
                return None;
            }
            let body = json_of(response).await?;
            body.get("data")?
                .as_array()?
                .iter()
                .map(|entry| {
                    let id = entry.get("id")?.as_str()?;
                    let name = match entry.get("name") {
                        None => None,
                        Some(name) => Some(name.as_str()?),
                    };
                    Some(is_model_id(id).then(|| {
                        Model {
                            id: id.to_string(),
                            name: name
                                .map(str::trim)
                                .filter(|name| !name.is_empty())
                                .unwrap_or(id)
                                .to_string(),
                        }
                    }))
                })
                .collect::<Option<Vec<_>>>()
                .map(|models| models.into_iter().flatten().collect::<Vec<_>>())
        };
        let models = tokio::time::timeout(CATALOG_DEADLINE, fetch)
            .await
            .ok()
            .flatten()
            .ok_or(Reason::Unavailable)?;
        *kept = Some((Instant::now(), models.clone()));
        Ok(models)
    }

    pub async fn transcribe(
        &self,
        settings: &SettingsStore,
        provider: &str,
        audio: &[u8],
        options: &Options,
        model: Option<&str>,
        encoding: Encoding,
    ) -> Result<String, TranscribeError> {
        tokio::time::timeout(
            TRANSCRIBE_DEADLINE,
            self.send_recording(settings, provider, audio, options, model, encoding),
        )
        .await
        .unwrap_or(Err(Reason::Unavailable.into()))
    }

    async fn send_recording(
        &self,
        settings: &SettingsStore,
        provider: &str,
        audio: &[u8],
        options: &Options,
        model: Option<&str>,
        encoding: Encoding,
    ) -> Result<String, TranscribeError> {
        let stored = || keys::credential(settings, provider).map_err(|_| TranscribeError::Internal);
        let source = stored()?.ok_or(Reason::MissingKey)?;
        let model = match (provider, model) {
            ("openrouter", Some(model)) if is_model_id(model) => model,
            ("openrouter", _) => return Err(Reason::ModelUnavailable.into()),
            _ => "",
        };
        let pcm = match encoding {
            Encoding::M4a => None,
            Encoding::Pcm16 => {
                if audio.is_empty() {
                    return Err(TranscribeError::InvalidAudio);
                }
                Some(audio.to_vec())
            }
            Encoding::Float32 => Some(options::encode_pcm16(
                &options::decode_pcm(audio, Encoding::Float32)
                    .ok_or(TranscribeError::InvalidAudio)?,
            )),
        };
        let language = text::cloud_language(&options.language);
        if provider == "openrouter" && !self.models().await?.iter().any(|entry| entry.id == model) {
            return Err(Reason::ModelUnavailable.into());
        }
        let key = match &source {
            Credential::Literal(key) => Some(key.clone()),
            Credential::Reference(stored) => secrets::read(settings, stored).await,
        }
        .filter(|key| is_api_key(key))
        .ok_or(Reason::UnreadableKey)?;
        // A catalog fetch may have outlived the key it started with.
        match stored()? {
            Some(current) if current == source => {}
            Some(_) => return Err(Reason::KeyChanged.into()),
            None => return Err(Reason::MissingKey.into()),
        }
        if provider == "gemini" {
            // Gemini only transcribes live, so a finished recording is played into a session.
            let pcm = pcm.ok_or(TranscribeError::InvalidAudio)?;
            return Ok(super::gemini::transcribe(&key, &pcm, options).await?);
        }
        let format = if pcm.is_none() { "m4a" } else { "wav" };
        let file = match pcm {
            Some(pcm) => options::encode_wav(&pcm),
            None => audio.to_vec(),
        };
        let request = request(provider, model, file, format, &language, options)
            .ok_or(TranscribeError::Internal)?;
        let request = if provider == "elevenlabs" {
            request.header("xi-api-key", &key)
        } else {
            request.bearer_auth(&key)
        };
        let response = request.send().await.map_err(|_| Reason::Unavailable)?;
        let status = response.status();
        if !status.is_success() {
            return Err(match status {
                StatusCode::TOO_MANY_REQUESTS => Reason::RateLimit,
                StatusCode::UNAUTHORIZED | StatusCode::PAYMENT_REQUIRED | StatusCode::FORBIDDEN => {
                    Reason::RejectedKey
                }
                StatusCode::NOT_FOUND if provider == "openrouter" => Reason::ModelUnavailable,
                _ => Reason::Unavailable,
            }
            .into());
        }
        let body = json_of(response).await.ok_or(Reason::Unavailable)?;
        let transcript = body
            .get("text")
            .and_then(Value::as_str)
            .ok_or(Reason::Unavailable)?;
        Ok(text::finish_cloud_text(transcript, options, &language))
    }
}

fn wav_part(file: Vec<u8>, format: &str) -> Option<Part> {
    Part::bytes(file)
        .file_name(format!("dictation.{format}"))
        .mime_str(if format == "m4a" {
            "audio/mp4"
        } else {
            "audio/wav"
        })
        .ok()
}

/// The request each provider takes, without its credential.
fn request(
    provider: &str,
    model: &str,
    file: Vec<u8>,
    format: &str,
    language: &str,
    options: &Options,
) -> Option<reqwest::RequestBuilder> {
    let client = http_client()?;
    let terms = || options.words.iter().map(|word| word.term.as_str());
    let hinted = language != "auto";
    Some(match provider {
        "openai" => {
            let mut form = Form::new().text("model", "gpt-transcribe");
            if hinted {
                form = form.text("languages[]", language.to_string());
            }
            for term in text::recognition_words(&options.hints, terms(), |term| {
                !term.contains(['<', '>', '\r', '\n'])
            }) {
                form = form.text("keywords[]", term);
            }
            client
                .post(endpoint("https://api.openai.com/v1/audio/transcriptions"))
                .multipart(form.part("file", wav_part(file, format)?))
        }
        "xai" => {
            let mut form = Form::new().text("model", "grok-voice-transcribe-2.0");
            if hinted {
                form = form.text("language", language.to_string());
            }
            for term in text::recognition_words(&options.hints, terms(), |_| true) {
                form = form.text("keyterm", term);
            }
            if hinted {
                form = form.text("format", "true");
            }
            let fillers = !options.remove_filler_words
                || options
                    .correction_word
                    .as_deref()
                    .is_some_and(|word| !word.is_empty());
            form = form.text("filler_words", fillers.to_string());
            if !options.silence_filtering {
                form = form.text("vad_threshold", "0");
            }
            // xAI ignores options that follow the file part.
            client
                .post(endpoint("https://api.x.ai/v1/stt"))
                .multipart(form.part("file", wav_part(file, format)?))
        }
        "openrouter" => {
            let mut body = json!({
                "model": model,
                "input_audio": { "data": STANDARD.encode(&file), "format": format },
                "provider": { "zdr": true },
            });
            if hinted {
                body["language"] = json!(language);
            }
            client
                .post(endpoint(
                    "https://openrouter.ai/api/v1/audio/transcriptions",
                ))
                .json(&body)
        }
        "elevenlabs" => {
            let mut form = Form::new().text("model_id", "scribe_v3");
            if hinted {
                form = form.text("language_code", language.to_string());
            }
            // Scribe takes key terms of up to 50 characters and five words.
            for term in text::recognition_words(&options.hints, terms(), |term| {
                options::length(term) <= 50 && term.split_whitespace().count() <= 5
            }) {
                form = form.text("keyterms", term);
            }
            form = form.text("tag_audio_events", "false");
            client
                .post(endpoint("https://api.elevenlabs.io/v1/speech-to-text"))
                .multipart(form.part("file", wav_part(file, format)?))
        }
        _ => return None,
    })
}

/// The address a sign-in opens, and where its code is exchanged.
pub const AUTHORIZE_URL: &str = "https://openrouter.ai/auth";
pub const EXCHANGE_URL: &str = "https://openrouter.ai/api/v1/auth/keys";

pub fn authorization_url(
    callback: Option<&str>,
    challenge: &str,
    label: &str,
    state: &str,
) -> Option<String> {
    let mut url = Url::parse(AUTHORIZE_URL).ok()?;
    {
        let mut query = url.query_pairs_mut();
        if let Some(callback) = callback {
            query.append_pair("callback_url", callback);
        }
        query
            .append_pair("code_challenge", challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("key_label", label)
            .append_pair("state", state);
    }
    Some(url.to_string())
}
