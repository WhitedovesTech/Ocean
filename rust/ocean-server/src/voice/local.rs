//! The environment's own speech models, as `SpeechService.ts`.
//!
//! The English cleanup tagger runs in a helper (see `tagger`).

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use serde_json::{Map, Value, json};
use tokio::sync::{OwnedMutexGuard, watch};

use super::{
    engine::{self, Failed, Runtime, Worker},
    keys::{self, DEFAULT_SPEECH_MODEL},
    m4a,
    options::{self, Encoding, MAX_CHUNK_BYTES, Options},
    store::{DownloadError, MODELS, Model, Progress, SILERO_VAD, Store},
    tagger::Tagger,
    text::{self, Corrector},
};
use crate::settings::SettingsStore;

const PREPARED_MODEL_IDLE: Duration = Duration::from_secs(300);
pub const UNLOAD_TIMEOUTS: [(&str, u64); 6] = [
    ("immediately", 0),
    ("min_2", 120),
    ("min_5", 300),
    ("min_10", 600),
    ("min_15", 900),
    ("hour_1", 3600),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpeechError {
    InvalidAudio,
    Unsupported,
    Busy,
    ModelNotFound,
    Cancelled,
    Operation(Option<String>),
}

impl From<Failed> for SpeechError {
    fn from(_: Failed) -> Self {
        Self::Operation(None)
    }
}

impl From<std::io::Error> for SpeechError {
    fn from(_: std::io::Error) -> Self {
        Self::Operation(None)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Loaded {
    worker: Worker,
    model_id: String,
    acceleration: String,
}

/// What status reports about the loaded model, readable while it is in use.
#[derive(Clone)]
struct Info {
    model_id: String,
    acceleration: String,
    backend: String,
}

type Outcome = Result<(), SpeechError>;

struct Download {
    model_id: String,
    progress: Arc<Progress>,
    task: tokio::task::AbortHandle,
    done: watch::Receiver<Option<Outcome>>,
}

type Gpus = Option<(Instant, Option<Vec<Value>>)>;

struct Inner {
    settings: SettingsStore,
    store: Store,
    runtime: Option<Runtime>,
    engine: Arc<tokio::sync::Mutex<Option<Loaded>>>,
    info: Mutex<Option<Info>>,
    busy: AtomicBool,
    loading: AtomicUsize,
    transcribing: AtomicUsize,
    idle: AtomicU64,
    gpus: tokio::sync::Mutex<Gpus>,
    download: Mutex<Option<Download>>,
    auto_cpu: Mutex<Option<String>>,
    tagger: Tagger,
}

#[derive(Clone)]
pub struct Speech(Arc<Inner>);

/// The one operation allowed at a time.
struct Slot(Speech);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.0.busy.store(false, Ordering::Release);
        self.0.schedule_unload(Duration::ZERO);
    }
}

struct Counted(Speech);

impl Drop for Counted {
    fn drop(&mut self) {
        self.0.0.transcribing.fetch_sub(1, Ordering::AcqRel);
    }
}

async fn blocking<T: Send + 'static>(
    job: impl FnOnce() -> T + Send + 'static,
) -> Result<T, SpeechError> {
    tokio::task::spawn_blocking(job)
        .await
        .map_err(|_| SpeechError::Operation(None))
}

fn selected_of(id: &str) -> Option<&'static Model> {
    MODELS
        .iter()
        .find(|model| model.id == id)
        .or_else(|| MODELS.iter().find(|model| model.id == DEFAULT_SPEECH_MODEL))
}

fn can_retry_on_cpu(acceleration: &str, backend: &str) -> bool {
    acceleration == "auto" && !backend.eq_ignore_ascii_case("cpu")
}

/// The options one native request takes.
fn native_options(
    worker: &Worker,
    language: &str,
    translate: bool,
    vocabulary: &[String],
) -> Value {
    let mut options = json!({ "timestamps": "none" });
    if let Some(hint) = text::native_language(&worker.languages, language) {
        options["language"] = json!(hint);
    }
    if translate {
        options["task"] = json!("translate");
        options["targetLanguage"] = json!("en");
    }
    if !vocabulary.is_empty() {
        options["vocabulary"] = json!(vocabulary);
    }
    options
}

fn request(kind: &str, options: &Value, filter: bool, vad: Option<&PathBuf>) -> Value {
    let mut request = json!({ "kind": kind, "options": options, "filterSilence": filter });
    if let Some(vad) = vad {
        request["vadPath"] = json!(vad.to_string_lossy());
    }
    request
}

impl Speech {
    pub fn new(settings: SettingsStore, home: PathBuf, runtime: Option<Runtime>) -> Self {
        let state_dir = settings.state_dir().unwrap_or_default();
        Self(Arc::new(Inner {
            store: Store::open(&state_dir, home),
            settings,
            runtime,
            engine: Arc::default(),
            info: Mutex::default(),
            busy: AtomicBool::new(false),
            loading: AtomicUsize::new(0),
            transcribing: AtomicUsize::new(0),
            idle: AtomicU64::new(0),
            gpus: tokio::sync::Mutex::default(),
            download: Mutex::default(),
            auto_cpu: Mutex::default(),
            tagger: Tagger::new(state_dir.clone()),
        }))
    }

    fn setting(&self, key: &str, default: &str) -> String {
        keys::setting(&self.0.settings, key, default)
    }

    fn model_id(&self) -> String {
        self.setting("speechModelId", DEFAULT_SPEECH_MODEL)
    }

    fn acceleration(&self) -> String {
        self.setting("speechAcceleration", "auto")
    }

    fn unload_timeout(&self) -> String {
        self.setting("speechModelUnloadTimeout", "min_15")
    }

    /// The chosen model; a different choice clears the CPU fallback.
    fn selected(&self) -> Result<&'static Model, SpeechError> {
        let id = self.model_id();
        let mut auto_cpu = lock(&self.0.auto_cpu);
        if auto_cpu.as_deref() != Some(&id) || self.acceleration() != "auto" {
            *auto_cpu = None;
        }
        selected_of(&id).ok_or(SpeechError::Operation(None))
    }

    fn runtime(&self) -> Result<&Runtime, SpeechError> {
        self.0.runtime.as_ref().ok_or(SpeechError::Unsupported)
    }

    fn downloading(&self) -> Option<String> {
        lock(&self.0.download)
            .as_ref()
            .map(|download| download.model_id.clone())
    }

    fn exclusive(&self, blocked: bool) -> Result<Slot, SpeechError> {
        if blocked || self.0.busy.swap(true, Ordering::AcqRel) {
            return Err(SpeechError::Busy);
        }
        Ok(Slot(self.clone()))
    }

    fn forget(&self, engine: &mut Option<Loaded>) {
        *engine = None;
        *lock(&self.0.info) = None;
        self.0.tagger.release();
    }

    /// `finalizeTranscript`: English goes through the cleanup tagger when it
    /// answers in time; anything else keeps the word-list removal.
    async fn finalize(
        &self,
        transcript: &str,
        options: &Options,
        language: Option<&str>,
        model_id: &str,
        words: &[String],
    ) -> String {
        if !options.remove_filler_words {
            return transcript.trim().to_string();
        }
        let cue = options.correction_word.as_deref().unwrap_or("").trim();
        let english = language
            .and_then(|language| language.split(['-', '_']).next())
            .is_some_and(|primary| primary.eq_ignore_ascii_case("en"));
        if english {
            let asr = if model_id.to_ascii_lowercase().contains("parakeet") {
                "parakeet"
            } else {
                "qwen3"
            };
            let terms: Vec<&str> = options
                .hints
                .iter()
                .chain(words)
                .map(String::as_str)
                .chain([cue])
                .collect();
            // The cue is kept for the separately agreed cleanup afterwards.
            if let Some(cleaned) = self.0.tagger.clean(transcript, asr, &terms).await
                && text::count_cue(&cleaned, cue) == text::count_cue(transcript, cue)
            {
                return cleaned.trim().to_string();
            }
        }
        text::remove_filler_words(transcript, language, options.correction_word.as_deref())
    }

    /// Frees the model after the chosen idle time.
    fn schedule_unload(&self, at_least: Duration) {
        let generation = self.0.idle.fetch_add(1, Ordering::AcqRel) + 1;
        let timeout = self.unload_timeout();
        let Some((_, seconds)) = UNLOAD_TIMEOUTS.iter().find(|(name, _)| *name == timeout) else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let delay = at_least.max(Duration::from_secs(*seconds));
        let speech = self.clone();
        runtime.spawn(async move {
            tokio::time::sleep(delay).await;
            if speech.0.idle.load(Ordering::Acquire) != generation {
                return;
            }
            if speech.0.busy.load(Ordering::Acquire) {
                speech.schedule_unload(Duration::from_secs(1));
                return;
            }
            let mut engine = speech.0.engine.lock().await;
            speech.forget(&mut engine);
        });
    }

    async fn gpu_devices(&self) -> Vec<Value> {
        let Ok(runtime) = self.runtime() else {
            return Vec::new();
        };
        let mut kept = self.0.gpus.lock().await;
        match kept.as_ref() {
            Some((_, Some(devices))) => return devices.clone(),
            Some((failed, None)) if failed.elapsed() < Duration::from_secs(60) => {
                return Vec::new();
            }
            _ => {}
        }
        let found = engine::discover(runtime).await.ok();
        *kept = Some((Instant::now(), found.clone()));
        found.unwrap_or_default()
    }

    pub async fn status(&self) -> Result<Value, SpeechError> {
        if self.runtime().is_err() {
            return Ok(json!({
                "supported": false,
                "reason": "voice transcription is not available on this environment",
            }));
        }
        let model = self.selected()?;
        let ready = self.0.store.is_ready(model);
        let gpus = self.gpu_devices().await;
        let acceleration = self.acceleration();
        let info = lock(&self.0.info).clone();
        let auto_uses_cpu = gpus.is_empty()
            || lock(&self.0.auto_cpu).as_deref() == Some(&model.id)
            || info.as_ref().is_some_and(|info| {
                info.model_id == model.id
                    && info.acceleration == "auto"
                    && info.backend.eq_ignore_ascii_case("cpu")
            });
        let state = if self.0.transcribing.load(Ordering::Acquire) > 0 {
            "transcribing"
        } else if ready {
            "ready"
        } else {
            "missing-model"
        };
        let tier = if acceleration == "cpu" || (acceleration == "auto" && auto_uses_cpu) {
            "cpu"
        } else {
            "accelerated"
        };
        let load_state =
            if self.0.busy.load(Ordering::Acquire) || self.0.loading.load(Ordering::Acquire) > 0 {
                "busy"
            } else if info.is_some() {
                "loaded"
            } else {
                "unloaded"
            };
        Ok(json!({
            "supported": true,
            "state": state,
            "modelId": model.id,
            "model": model.name,
            "size": model.size,
            "supportsStreaming": model.supports_streaming,
            "supportsBufferedStreaming": true,
            "supportsModelLinking": true,
            "supportsStreamPcm16": true,
            "supportsConcurrentPreparation": true,
            "supportsTranslation": model.supports_translation,
            "languages": model.languages,
            "supportsLanguageDetection": model.supports_language_detection,
            "acceleration": acceleration,
            "benchmarkTier": tier,
            "modelUnloadTimeout": self.unload_timeout(),
            "modelLoadState": load_state,
            "gpuDevices": gpus,
        }))
    }

    pub fn models(&self, benchmarks: bool) -> Result<Value, SpeechError> {
        let selected = self.selected()?;
        let download = lock(&self.0.download).as_ref().map(|download| {
            (
                download.model_id.clone(),
                download.progress.verifying.load(Ordering::Relaxed),
                download.progress.downloaded.load(Ordering::Relaxed),
            )
        });
        let models: Vec<Value> = MODELS
            .iter()
            .map(|model| {
                let ready = self.0.store.is_ready(model);
                let active = download.as_ref().filter(|(id, _, _)| *id == model.id);
                let mut entry = Map::new();
                let fields = json!({
                    "id": model.id,
                    "name": model.name,
                    "description": model.description,
                    "size": model.size,
                    "languages": model.languages,
                    "accuracy": 0,
                    "speed": 0,
                    "recommended": model.recommended,
                    "supportsStreaming": model.supports_streaming,
                    "supportsLanguageDetection": model.supports_language_detection,
                    "supportsTranslation": model.supports_translation,
                    "active": ready && selected.id == model.id,
                    "state": match active {
                        Some((_, true, _)) => "verifying",
                        Some(_) => "downloading",
                        None if ready => "installed",
                        None => "downloadable",
                    },
                });
                if let Value::Object(fields) = fields {
                    entry = fields;
                }
                if benchmarks {
                    entry.insert("benchmark".into(), wire_benchmark(&model.benchmark));
                }
                if let Some((_, _, downloaded)) = active {
                    entry.insert("downloaded".into(), json!(downloaded));
                }
                if ready && let Some(source) = self.0.store.linked_from(model) {
                    entry.insert("linkedFrom".into(), json!(source));
                }
                Value::Object(entry)
            })
            .collect();
        Ok(json!({ "models": models }))
    }

    fn model_of(&self, id: &str) -> Result<&'static Model, SpeechError> {
        MODELS
            .iter()
            .find(|model| model.id == id)
            .ok_or(SpeechError::ModelNotFound)
    }

    /// The running download for `id`, starting one when none is.
    fn start_download(&self, id: &str) -> Result<watch::Receiver<Option<Outcome>>, SpeechError> {
        let model = self.model_of(id)?;
        let mut current = lock(&self.0.download);
        if let Some(download) = current.as_ref() {
            return if download.model_id == model.id {
                Ok(download.done.clone())
            } else {
                Err(SpeechError::Busy)
            };
        }
        if self.0.busy.load(Ordering::Acquire) {
            return Err(SpeechError::Busy);
        }
        let progress = Arc::new(Progress::default());
        let (done, receiver) = watch::channel(None);
        let store = self.0.store.clone();
        let task = tokio::spawn({
            let progress = progress.clone();
            async move {
                // Silero is fetched alongside; a model still works without it,
                // and a failed model download stops it.
                let silero = async {
                    let _ = tokio::time::timeout(
                        Duration::from_secs(120),
                        store.download(&SILERO_VAD, Arc::default()),
                    )
                    .await;
                    Ok(())
                };
                tokio::try_join!(store.download(model, progress), silero)
                    .map(|_| ())
                    .map_err(|error: DownloadError| SpeechError::Operation(error.detail()))
            }
        });
        *current = Some(Download {
            model_id: model.id.clone(),
            progress,
            task: task.abort_handle(),
            done: receiver.clone(),
        });
        drop(current);
        let speech = self.clone();
        tokio::spawn(async move {
            let outcome = match task.await {
                Ok(outcome) => outcome,
                Err(error) if error.is_cancelled() => Err(SpeechError::Cancelled),
                Err(_) => Err(SpeechError::Operation(None)),
            };
            *lock(&speech.0.download) = None;
            speech.schedule_unload(Duration::ZERO);
            let _ = done.send(Some(outcome));
        });
        Ok(receiver)
    }

    pub async fn download(&self, id: &str) -> Result<Value, SpeechError> {
        self.runtime()?;
        let mut done = self.start_download(id)?;
        let outcome = done
            .wait_for(Option::is_some)
            .await
            .map_err(|_| SpeechError::Operation(None))?
            .clone();
        let cancelled = match outcome {
            Some(Err(SpeechError::Cancelled)) => true,
            Some(Err(error)) => return Err(error),
            _ => false,
        };
        let mut models = self.models(false)?;
        models["cancelled"] = json!(cancelled);
        Ok(models)
    }

    pub async fn cancel_download(&self, id: &str) -> Result<Value, SpeechError> {
        let running = lock(&self.0.download)
            .as_ref()
            .filter(|download| download.model_id == id)
            .map(|download| {
                download.task.abort();
                download.done.clone()
            });
        if let Some(mut done) = running {
            let _ = done.wait_for(Option::is_some).await;
        }
        self.models(false)
    }

    pub async fn select(&self, id: &str) -> Result<Value, SpeechError> {
        {
            let _slot = self.exclusive(self.downloading().as_deref() == Some(id))?;
            let model = self
                .model_of(id)
                .ok()
                .filter(|model| self.0.store.is_ready(model))
                .ok_or(SpeechError::ModelNotFound)?;
            let mut engine = self.0.engine.lock().await;
            self.forget(&mut engine);
            keys::set_setting(
                &self.0.settings,
                "speechModelId",
                &model.id,
                DEFAULT_SPEECH_MODEL,
            )?;
        }
        self.models(false)
    }

    pub async fn remove(&self, id: &str) -> Result<Value, SpeechError> {
        {
            let _slot = self.exclusive(self.downloading().is_some())?;
            let model = self.model_of(id)?;
            let was_selected = self.selected()?.id == model.id;
            {
                let mut engine = self.0.engine.lock().await;
                if engine.as_ref().is_some_and(|l| l.model_id == model.id) {
                    self.forget(&mut engine);
                }
            }
            self.0.store.remove(model)?;
            if was_selected
                && let Some(other) = MODELS
                    .iter()
                    .find(|other| other.id != model.id && self.0.store.is_ready(other))
            {
                keys::set_setting(
                    &self.0.settings,
                    "speechModelId",
                    &other.id,
                    DEFAULT_SPEECH_MODEL,
                )?;
            }
        }
        self.models(false)
    }

    pub async fn link(&self, source: &str) -> Result<Value, SpeechError> {
        self.runtime()?;
        let selected = self.selected()?;
        let linked = {
            let _slot = self.exclusive(self.downloading().is_some())?;
            let store = self.0.store.clone();
            let source = source.to_string();
            blocking(move || store.link(&MODELS.iter().collect::<Vec<_>>(), &source)).await??
        };
        let first = linked.first().ok_or(SpeechError::ModelNotFound)?;
        if !self.0.store.is_ready(selected) {
            keys::set_setting(
                &self.0.settings,
                "speechModelId",
                first,
                DEFAULT_SPEECH_MODEL,
            )?;
        }
        self.models(false)
    }

    pub async fn unload(&self) -> Result<(), SpeechError> {
        let _slot = self.exclusive(false)?;
        self.runtime()?;
        let mut engine = self.0.engine.lock().await;
        self.forget(&mut engine);
        Ok(())
    }

    pub async fn set_acceleration(&self, value: &str) -> Result<Value, SpeechError> {
        keys::set_setting(&self.0.settings, "speechAcceleration", value, "auto")?;
        self.status().await
    }

    pub async fn set_unload_timeout(&self, value: &str) -> Result<Value, SpeechError> {
        keys::set_setting(
            &self.0.settings,
            "speechModelUnloadTimeout",
            value,
            "min_15",
        )?;
        self.schedule_unload(Duration::ZERO);
        self.status().await
    }

    async fn installed(&self, model: &'static Model) -> Result<Option<PathBuf>, SpeechError> {
        let store = self.0.store.clone();
        blocking(move || store.installed(model)).await
    }

    async fn installed_model(&self, model: &'static Model) -> Result<PathBuf, SpeechError> {
        self.installed(model)
            .await?
            .ok_or(SpeechError::ModelNotFound)
    }

    /// Silero for this recording, fetching it when it is missing.
    async fn silence_model(&self) -> Option<PathBuf> {
        if self.downloading().is_some() {
            return self.installed(&SILERO_VAD).await.ok().flatten();
        }
        let download = self.0.store.download(&SILERO_VAD, Arc::default());
        tokio::time::timeout(Duration::from_secs(15), download)
            .await
            .ok()
            .and_then(Result::ok)
    }

    /// The worker for `model`, loaded if it is not already.
    async fn ensure<'a>(
        &self,
        engine: &'a mut Option<Loaded>,
        model: &Model,
        path: &Path,
        requested: &str,
        vad: Option<&PathBuf>,
    ) -> Result<&'a mut Worker, SpeechError> {
        let acceleration =
            if requested == "auto" && lock(&self.0.auto_cpu).as_deref() == Some(&model.id) {
                "cpu"
            } else {
                requested
            };
        let reusable = engine.as_ref().is_some_and(|loaded| {
            loaded.model_id == model.id
                && loaded.acceleration == acceleration
                && !loaded.worker.broken
        });
        if !reusable {
            self.forget(engine);
            let runtime = self.runtime()?;
            let path = path.to_string_lossy().into_owned();
            let vad = vad.map(|vad| vad.to_string_lossy().into_owned());
            self.0.loading.fetch_add(1, Ordering::AcqRel);
            let mut loaded = Worker::load(runtime, &path, acceleration, vad.as_deref()).await;
            // Auto placement may land on a GPU the engine cannot run.
            let mut used = acceleration;
            if loaded.is_err() && acceleration == "auto" {
                loaded = Worker::load(runtime, &path, "cpu", vad.as_deref()).await;
                used = "auto";
            }
            self.0.loading.fetch_sub(1, Ordering::AcqRel);
            let worker = loaded?;
            *lock(&self.0.info) = Some(Info {
                model_id: model.id.clone(),
                acceleration: used.to_string(),
                backend: worker.backend.clone(),
            });
            *engine = Some(Loaded {
                worker,
                model_id: model.id.clone(),
                acceleration: used.to_string(),
            });
        }
        engine
            .as_mut()
            .map(|loaded| &mut loaded.worker)
            .ok_or(SpeechError::Operation(None))
    }

    /// Loads the selected model ahead of a recording. It takes no slot, so a
    /// recording that starts meanwhile waits for this load instead of failing.
    pub async fn prepare(&self) -> Result<(), SpeechError> {
        if self.0.busy.load(Ordering::Acquire) {
            return Err(SpeechError::Busy);
        }
        self.runtime()?;
        let model = self.selected()?;
        if self.downloading().as_deref() == Some(&model.id) {
            return Ok(());
        }
        let path = self.installed_model(model).await?;
        let vad = self.installed(&SILERO_VAD).await?;
        let speech = self.clone();
        // A client that leaves must not abort a load a recording may be waiting on.
        let load = tokio::spawn(async move {
            let mut engine = speech.0.engine.lock().await;
            let acceleration = speech.acceleration();
            let load = speech.ensure(&mut engine, model, &path, &acceleration, vad.as_ref());
            let result = tokio::time::timeout(Duration::from_secs(120), load)
                .await
                .unwrap_or(Err(SpeechError::Operation(None)))
                .map(|_| ());
            let prepared = speech.unload_timeout() == "immediately";
            speech.schedule_unload(if prepared {
                PREPARED_MODEL_IDLE
            } else {
                Duration::ZERO
            });
            result
        });
        load.await.map_err(|_| SpeechError::Operation(None))?
    }

    pub async fn transcribe(
        &self,
        audio: &[u8],
        options: &Options,
        encoding: Encoding,
    ) -> Result<String, SpeechError> {
        let _slot = self.exclusive(self.downloading() == Some(self.model_id()))?;
        self.runtime()?;
        let model = self.selected()?;
        let path = self.installed_model(model).await?;
        let installed_vad = self.installed(&SILERO_VAD).await?;
        // Decoded M4A is bounded to the length of a 1 GiB Float32 upload.
        let pcm = if encoding == Encoding::M4a {
            m4a::decode(audio, 512 * 1024 * 1024)
                .await
                .and_then(|samples| options::decode_pcm(&samples, Encoding::Pcm16))
        } else {
            options::decode_pcm(audio, encoding)
        }
        .ok_or(SpeechError::InvalidAudio)?;
        self.0.transcribing.fetch_add(1, Ordering::AcqRel);
        let _counted = Counted(self.clone());
        let acceleration = self.acceleration();
        let plan = Plan::new(model, options);
        let mut engine = self.0.engine.lock().await;
        let worker = self
            .ensure(
                &mut engine,
                model,
                &path,
                &acceleration,
                installed_vad.as_ref(),
            )
            .await?;
        let vad = if !options.silence_filtering && worker.long_form {
            None
        } else {
            self.silence_model().await
        };
        let samples = engine::pcm(&pcm);
        let mut retried = false;
        let (result, vocabulary) = loop {
            let worker = self
                .ensure(
                    &mut engine,
                    model,
                    &path,
                    &acceleration,
                    installed_vad.as_ref(),
                )
                .await?;
            let translate = plan.translate(model, options);
            let vocabulary = plan.vocabulary(worker, translate);
            let native = native_options(worker, &plan.language, translate, &vocabulary);
            let mut message = request(
                "transcribe",
                &native,
                options.silence_filtering,
                vad.as_ref(),
            );
            message["pcm"] = samples.clone();
            let backend = worker.backend.clone();
            match worker.request(message).await {
                Ok(reply) => break (reply, vocabulary),
                Err(Failed) => {
                    self.forget(&mut engine);
                    if retried || !can_retry_on_cpu(&acceleration, &backend) {
                        return Err(SpeechError::Operation(None));
                    }
                    retried = true;
                    *lock(&self.0.auto_cpu) = Some(model.id.clone());
                }
            }
        };
        let transcript = result["text"]
            .as_str()
            .ok_or(SpeechError::Operation(None))?;
        let corrector = plan.corrector(vocabulary.is_empty());
        Ok(self
            .finalize(
                &corrector.correct(transcript),
                options,
                plan.result_language(plan.translate(model, options)),
                &model.id,
                &plan.words,
            )
            .await)
    }

    /// Starts a live recording on the local model.
    pub async fn stream(
        &self,
        options: Options,
        encoding: Encoding,
        partial_text: bool,
    ) -> Result<Stream, SpeechError> {
        self.runtime()?;
        let slot = self.exclusive(false)?;
        self.0.transcribing.fetch_add(1, Ordering::AcqRel);
        let counted = Counted(self.clone());
        let model = self.selected()?;
        if self.downloading().as_deref() == Some(&model.id) {
            return Err(SpeechError::Busy);
        }
        let path = self.installed_model(model).await?;
        let installed_vad = self.installed(&SILERO_VAD).await?;
        let acceleration = self.acceleration();
        let plan = Plan::new(model, &options);
        let mut engine = self.0.engine.clone().lock_owned().await;
        let worker = self
            .ensure(
                &mut engine,
                model,
                &path,
                &acceleration,
                installed_vad.as_ref(),
            )
            .await?;
        let (streaming, long_form, vocabulary) =
            (worker.streaming, worker.long_form, worker.vocabulary);
        let vad = if !options.silence_filtering && (streaming || long_form) {
            None
        } else {
            self.silence_model().await
        };
        // Streaming decoders ignore vocabulary, so dictionary terms decode the
        // finished recording once more.
        let final_pass = streaming && vocabulary && !plan.words.is_empty();
        let final_vad = if final_pass && (options.silence_filtering || !long_form) {
            self.silence_model().await
        } else {
            None
        };
        let corrector = Corrector::new(&[], &[]);
        let mut stream = Stream {
            speech: self.clone(),
            engine,
            model,
            path,
            installed_vad,
            vad,
            final_vad,
            acceleration,
            plan,
            options,
            encoding,
            partial_text,
            native: Value::Null,
            translate: false,
            corrector,
            received: Vec::new(),
            retried: false,
            revision_base: 0,
            last_revision: 0,
            raw_committed: String::new(),
            corrected_committed: String::new(),
            finished: false,
            _counted: counted,
            _slot: slot,
        };
        if stream.begin().await.is_err() {
            stream.recover().await?;
        }
        Ok(stream)
    }
}

/// What one recording asks of the model.
struct Plan {
    language: String,
    words: Vec<String>,
    dictionary: Vec<options::Word>,
    recognition: Vec<String>,
}

impl Plan {
    fn new(model: &Model, options: &Options) -> Self {
        let languages: Vec<&str> = model.languages.iter().map(String::as_str).collect();
        let dictionary = text::normalize_words(&options.words);
        let words: Vec<String> = dictionary.iter().map(|word| word.term.clone()).collect();
        Self {
            language: text::effective_language(
                &languages,
                model.supports_language_detection,
                &options.language,
            ),
            recognition: text::recognition_words(
                &options.hints,
                words.iter().map(String::as_str),
                |_| true,
            ),
            words,
            dictionary,
        }
    }

    fn translate(&self, model: &Model, options: &Options) -> bool {
        options.translate_to_english && model.supports_translation && self.language != "en"
    }

    /// The vocabulary capability guarantees plain transcription, not translation.
    fn vocabulary(&self, worker: &Worker, translate: bool) -> Vec<String> {
        if worker.vocabulary && !translate {
            self.recognition.clone()
        } else {
            Vec::new()
        }
    }

    fn corrector(&self, fuzzy: bool) -> Corrector {
        let words: &[String] = if fuzzy { &self.words } else { &[] };
        Corrector::new(words, &self.dictionary)
    }

    fn result_language(&self, translate: bool) -> Option<&str> {
        if translate {
            Some("en")
        } else {
            (self.language != "auto").then_some(self.language.as_str())
        }
    }
}

/// One live recording. It holds the model until it is dropped.
pub struct Stream {
    speech: Speech,
    engine: OwnedMutexGuard<Option<Loaded>>,
    model: &'static Model,
    path: PathBuf,
    installed_vad: Option<PathBuf>,
    vad: Option<PathBuf>,
    final_vad: Option<PathBuf>,
    acceleration: String,
    plan: Plan,
    options: Options,
    encoding: Encoding,
    partial_text: bool,
    native: Value,
    translate: bool,
    corrector: Corrector,
    /// Kept only for the final pass or while a CPU restart is still possible.
    received: Vec<f32>,
    retried: bool,
    revision_base: i64,
    last_revision: i64,
    raw_committed: String,
    corrected_committed: String,
    finished: bool,
    _counted: Counted,
    _slot: Slot,
}

impl Stream {
    fn worker(&mut self) -> Result<&mut Worker, SpeechError> {
        self.engine
            .as_mut()
            .map(|loaded| &mut loaded.worker)
            .ok_or(SpeechError::Operation(None))
    }

    fn final_pass(&self) -> bool {
        self.engine.as_ref().is_some_and(|loaded| {
            loaded.worker.streaming && loaded.worker.vocabulary && !self.plan.words.is_empty()
        })
    }

    async fn begin(&mut self) -> Result<(), SpeechError> {
        let model = self.model;
        let worker = self
            .engine
            .as_mut()
            .map(|loaded| &mut loaded.worker)
            .ok_or(SpeechError::Operation(None))?;
        self.translate = !worker.streaming && self.plan.translate(model, &self.options);
        let vocabulary = if self.plan.recognition.is_empty() {
            Vec::new()
        } else {
            self.plan.vocabulary(worker, self.translate)
        };
        self.native = native_options(worker, &self.plan.language, self.translate, &vocabulary);
        let message = request(
            "begin",
            &self.native,
            self.options.silence_filtering,
            self.vad.as_ref(),
        );
        worker.request(message).await?;
        self.corrector = self.plan.corrector(vocabulary.is_empty());
        Ok(())
    }

    /// Restarts on the CPU after the first failure of an accelerated model, and
    /// replays what was heard. Returns the last replayed update.
    async fn recover(&mut self) -> Result<Option<Value>, SpeechError> {
        let backend = self
            .engine
            .as_ref()
            .map(|loaded| loaded.worker.backend.clone());
        // A model that never loaded has nothing to retry with.
        let retry = backend
            .is_some_and(|backend| !self.retried && can_retry_on_cpu(&self.acceleration, &backend));
        if !retry {
            self.speech.forget(&mut self.engine);
            return Err(SpeechError::Operation(None));
        }
        self.retried = true;
        self.speech.forget(&mut self.engine);
        *lock(&self.speech.0.auto_cpu) = Some(self.model.id.clone());
        self.speech
            .ensure(
                &mut self.engine,
                self.model,
                &self.path,
                "cpu",
                self.installed_vad.as_ref(),
            )
            .await?;
        self.begin().await?;
        if self.received.is_empty() {
            return Ok(None);
        }
        let samples = engine::pcm(&self.received);
        if !self.final_pass() {
            self.received.clear();
        }
        let message = json!({ "kind": "feed", "pcm": samples });
        Ok(Some(self.worker()?.request(message).await?))
    }

    /// Takes one chunk; the revision and, unless turned off, the text so far.
    pub async fn feed(&mut self, bytes: &[u8]) -> Result<(i64, Value), SpeechError> {
        if bytes.len() > MAX_CHUNK_BYTES {
            return Err(SpeechError::InvalidAudio);
        }
        if self.finished {
            return Err(SpeechError::Operation(None));
        }
        let pcm = options::decode_pcm(bytes, self.encoding).ok_or(SpeechError::InvalidAudio)?;
        let retain = self.final_pass()
            || (!self.retried
                && self.engine.as_ref().is_some_and(|loaded| {
                    can_retry_on_cpu(&self.acceleration, &loaded.worker.backend)
                }));
        if retain {
            self.received.extend_from_slice(&pcm);
        }
        let message = json!({ "kind": "feed", "pcm": engine::pcm(&pcm) });
        let update = match self.worker()?.request(message).await {
            Ok(update) => Some(update),
            Err(Failed) => {
                let replayed = self.recover().await?;
                self.revision_base += self.last_revision;
                self.last_revision = 0;
                self.raw_committed.clear();
                self.corrected_committed.clear();
                replayed
            }
        };
        let mut shown = Value::Null;
        if let Some(update) = &update {
            self.last_revision = update["revision"].as_i64().unwrap_or(self.last_revision);
            let preview = &update["preview"];
            if self.partial_text
                && let (Some(committed), Some(tentative)) =
                    (preview["committed"].as_str(), preview["tentative"].as_str())
            {
                if committed != self.raw_committed {
                    self.raw_committed = committed.to_string();
                    self.corrected_committed = self.corrector.correct(committed);
                }
                shown = json!({
                    "committed": self.corrected_committed,
                    "tentative": self.corrector.correct(tentative),
                });
            }
        }
        Ok((self.revision_base + self.last_revision, shown))
    }

    pub async fn finish(&mut self) -> Result<String, SpeechError> {
        if self.finished {
            return Err(SpeechError::Operation(None));
        }
        let finish = json!({ "kind": "finish" });
        let reply = match self.worker()?.request(finish.clone()).await {
            Ok(reply) => reply,
            Err(Failed) => {
                self.recover().await?;
                self.worker()?.request(finish).await?
            }
        };
        let mut transcript = reply["text"]
            .as_str()
            .ok_or(SpeechError::Operation(None))?
            .to_string();
        if !transcript.is_empty() && self.final_pass() {
            let mut message = request(
                "transcribe",
                &self.native,
                self.options.silence_filtering,
                self.final_vad.as_ref(),
            );
            message["pcm"] = engine::pcm(&std::mem::take(&mut self.received));
            match self.worker()?.request(message).await {
                Ok(reply) => {
                    if let Some(better) = reply["text"].as_str().filter(|text| !text.is_empty()) {
                        transcript = better.to_string();
                    }
                }
                // The streamed text stands; a model that failed is not reused.
                Err(Failed) => self.speech.forget(&mut self.engine),
            }
        }
        self.finished = true;
        Ok(self
            .speech
            .finalize(
                &self.corrector.correct(&transcript),
                &self.options,
                self.plan.result_language(self.translate),
                &self.model.id,
                &self.plan.words,
            )
            .await)
    }

    /// Leaves the model ready for the next recording after a dropped one.
    pub async fn abandon(mut self) {
        if self.finished {
            return;
        }
        let reset = match self.worker() {
            Ok(worker) => tokio::time::timeout(
                Duration::from_millis(2_500),
                worker.request(json!({ "kind": "reset" })),
            )
            .await
            .is_ok_and(|reply| reply.is_ok()),
            Err(_) => true,
        };
        if !reset {
            self.speech.forget(&mut self.engine);
        }
    }
}

/// The benchmark as the wire carries it: older clients read the scalar time.
fn wire_benchmark(benchmark: &Value) -> Value {
    let mut wire = json!({
        "accuracy": benchmark["accuracy"],
        "secondsPer30s": benchmark["secondsPer30s"]["accelerated"],
    });
    if let Some(cpu) = benchmark["secondsPer30s"].get("cpu") {
        wire["cpuSecondsPer30s"] = cpu.clone();
    }
    wire
}
