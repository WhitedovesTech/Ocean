//! Voice input: the environment's local model and providers with the user's own
//! key. Read-aloud is not served by this server.

mod cleanup;
mod cloud;
mod engine;
mod gemini;
mod http;
mod keys;
mod local;
mod m4a;
mod options;
mod secrets;
mod sign_in;
mod socket;
mod store;
mod tagger;
mod text;

use std::{path::PathBuf, sync::Arc};

use axum::{
    Extension, Router,
    extract::DefaultBodyLimit,
    routing::{get, post},
};

use crate::{settings::SettingsStore, state::AppState};

/// Whether a speech engine was named, so local dictation can be offered.
/// Whether an M4A recording is decoded here rather than passed on.
pub(crate) fn m4a_decodes() -> bool {
    m4a::find().is_some()
}

pub(crate) fn local_available() -> bool {
    engine::Runtime::from_env().is_some()
}

#[derive(Clone)]
pub struct Voice {
    settings: SettingsStore,
    speech: local::Speech,
    cloud: cloud::Cloud,
    sign_ins: sign_in::SignIns,
}

impl Voice {
    fn new(settings: SettingsStore) -> Self {
        let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
            .map(PathBuf::from)
            .unwrap_or_default();
        Self {
            speech: local::Speech::new(settings.clone(), home, engine::Runtime::from_env()),
            settings,
            cloud: cloud::Cloud::default(),
            sign_ins: sign_in::SignIns::default(),
        }
    }
}

pub fn routes(state: &AppState) -> Router<Arc<AppState>> {
    let uploads = Router::new()
        .route("/api/voice/transcribe", post(http::transcribe))
        .route(
            "/api/voice/cloud/{provider}/transcribe",
            post(http::transcribe_cloud),
        )
        .layer(DefaultBodyLimit::max(http::MAX_AUDIO_BYTES));
    Router::new()
        .route("/api/voice/cloud/keys", get(http::cloud_keys))
        .route("/api/voice/cloud/{provider}/key", post(http::set_cloud_key))
        .route(
            "/api/voice/cloud/openrouter/sign-in",
            post(http::start_sign_in),
        )
        .route(
            "/api/voice/cloud/openrouter/sign-in/code",
            post(http::finish_sign_in),
        )
        .route(
            "/api/voice/cloud/openrouter/sign-in/status",
            post(http::sign_in_status),
        )
        .route(
            "/api/voice/cloud/openrouter/callback",
            get(http::sign_in_callback),
        )
        .route(
            "/api/voice/cloud/openrouter/models",
            get(http::cloud_models),
        )
        .route("/api/voice/status", get(http::status))
        .route("/api/voice/models", get(http::models))
        .route("/api/voice/models/prepare", post(http::prepare))
        .route("/api/voice/models/unload", post(http::unload))
        .route("/api/voice/models/link", post(http::link))
        .route("/api/voice/models/{action}", post(http::model_action))
        .route("/api/voice/acceleration", post(http::acceleration))
        .route(
            "/api/voice/model-unload-timeout",
            post(http::unload_timeout),
        )
        .route("/api/voice/post-process", post(http::post_process))
        .route("/ws/voice", get(socket::upgrade))
        .merge(uploads)
        .layer(Extension(Voice::new(state.settings.clone())))
}
