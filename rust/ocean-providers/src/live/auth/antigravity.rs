//! Antigravity's sign-in, as Node's `AntigravityAuth.ts` runs it: `agy acp
//! --login` for a Google account, else ACP `authenticate`; then a throwaway
//! session that reads the account's models.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use url::Url;

use super::{Backend, BoxFuture, Changed, FlowContext, SetupError, Words};
use crate::{
    acp::{AcpSession, session_config},
    antigravity::{AntigravityFlavor, config::antigravity_thinking_config, profile::Auth},
    codex_exact::format_ms_iso,
    live::{
        Hooks, LiveError, LiveSession, ProviderConfig, antigravity_launch, now_ms,
        process::{Program, ProgramSpec},
        random_uuid, status,
    },
};

/// The runtime unpacks on every launch, about a minute on Windows.
const STARTUP_HINT: Duration = Duration::from_secs(90);
const NO_RESPONSE_HINT: Duration = Duration::from_secs(30);
const LOGOUT_TIMEOUT: Duration = Duration::from_secs(90);
/// Where `agy acp --login` sends Google; its page shows a code to paste back.
const CODE_REDIRECT: &str = "https://antigravity.google/oauth-callback";
const MAX_URL: usize = 16_384;
const DEFAULT_ALIAS: &str = "antigravity-default";

const NOT_STARTED: &str = "Antigravity has not started after 90 seconds. Its runtime may be stuck starting on this machine.";
const NOT_RESPONDING: &str =
    "Antigravity did not respond. Its runtime may not run on this machine.";
const NO_RESPONSE: &str = "Antigravity has not reached Google after 30 seconds. Check this machine's network connection. Broken IPv6 is a common cause.";
const UNREACHABLE: &str = "Antigravity could not reach Google. Check this machine's network connection, then start sign-in again.";
const FORWARDING_FAILED: &str = "Could not deliver the sign-in response. Start sign-in again.";

/// Publishes what a sign-in or sign-out changed in the instance's row.
pub type Publish = Arc<dyn Fn(status::RowChange) -> BoxFuture<()> + Send + Sync>;

pub(super) struct AntigravityAuth {
    pub config: ProviderConfig,
    pub changed: Changed,
    pub publish: Publish,
    /// The agent of the sign-in under way has answered `initialize`.
    pub initialized: Arc<AtomicBool>,
}

/// A Google sign-in link and what its answer has to match.
#[derive(Clone)]
struct Pending {
    url: String,
    redirect: String,
    state: String,
}

/// `parseAntigravityAuthorizationUrl`; `code` is the paste-a-code flow.
fn authorization(url: &str, code: bool) -> Option<Pending> {
    if url.len() > MAX_URL || url.chars().any(char::is_whitespace) {
        return None;
    }
    let parsed = Url::parse(url).ok()?;
    let one = |name: &str| {
        let values: Vec<_> = parsed
            .query_pairs()
            .filter(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
            .collect();
        (values.len() == 1).then(|| values[0].clone())
    };
    let path = if code {
        "/o/oauth2/auth"
    } else {
        "/o/oauth2/v2/auth"
    };
    let (state, redirect) = (one("state")?, one("redirect_uri")?);
    let redirect_fits = if code {
        redirect == CODE_REDIRECT
    } else {
        redirect
            .strip_prefix("http://127.0.0.1:")
            .and_then(|rest| rest.strip_suffix('/'))
            .is_some_and(|port| {
                !port.starts_with('0') && port.parse::<u16>().is_ok_and(|port| port >= 1_024)
            })
    };
    (parsed.origin().ascii_serialization() == "https://accounts.google.com"
        && parsed.path() == path
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.fragment().is_none()
        && one("response_type").as_deref() == Some("code")
        && !state.is_empty()
        && state.len() <= 512
        && !state.chars().any(char::is_whitespace)
        && redirect_fits)
        .then(|| Pending {
            url: url.to_string(),
            redirect,
            state,
        })
}

/// What `agy acp --login` reads: the code its page shows, or that page's URL.
fn login_response(pending: &Pending, response: &str) -> Option<String> {
    let value = response.trim();
    let plain = !value.is_empty()
        && value.len() <= 2_048
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_./~-".contains(c));
    if plain {
        return Some(value.to_string());
    }
    if value.len() > MAX_URL || value.chars().any(char::is_whitespace) {
        return None;
    }
    let url = Url::parse(value).ok()?;
    let values = |name: &str| {
        url.query_pairs()
            .filter(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
            .collect::<Vec<_>>()
    };
    let same = format!("{}{}", url.origin().ascii_serialization(), url.path()) == pending.redirect;
    (same
        && url.username().is_empty()
        && url.password().is_none()
        && values("state") == [pending.state.clone()]
        && values("code").len() == 1
        && !values("code")[0].is_empty())
    .then(|| value.to_string())
}

/// `validateAntigravityCallbackUrl`.
fn callback(pending: &Pending, text: &str) -> Result<Url, &'static str> {
    const NOT_OURS: &str = "This redirect URL does not belong to the current sign-in.";
    if text.len() > MAX_URL {
        return Err("The sign-in response URL is too long.");
    }
    let url = Url::parse(text)
        .map_err(|_| "Paste the complete redirect URL from the Google sign-in page.")?;
    let expected = Url::parse(&pending.redirect).map_err(|_| NOT_OURS)?;
    let values = |name: &str| {
        url.query_pairs()
            .filter(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
            .collect::<Vec<_>>()
    };
    if url.scheme() != "http"
        || url.host_str() != Some("127.0.0.1")
        || url.origin() != expected.origin()
        || url.path() != expected.path()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || values("state") != [pending.state.clone()]
    {
        return Err(NOT_OURS);
    }
    let (codes, errors) = (values("code"), values("error"));
    let one = |list: &[String]| list.len() == 1 && !list[0].is_empty();
    if !(one(&codes) && errors.is_empty() || one(&errors) && codes.is_empty()) {
        return Err("The redirect URL must contain one Google sign-in response.");
    }
    let issuers = values("iss");
    if issuers.len() > 1
        || issuers
            .iter()
            .any(|one| one != "https://accounts.google.com")
    {
        return Err("The redirect URL is not a Google sign-in response.");
    }
    Ok(url)
}

/// Delivers the pasted redirect to the runtime's own loopback listener.
fn forward(url: &Url) -> std::io::Result<()> {
    use std::io::{Read as _, Write as _};
    let port = url.port().unwrap_or(80);
    let address = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let wait = Duration::from_secs(10);
    let mut stream = std::net::TcpStream::connect_timeout(&address, wait)?;
    stream.set_read_timeout(Some(wait))?;
    stream.set_write_timeout(Some(wait))?;
    let query = url
        .query()
        .map_or_else(String::new, |query| format!("?{query}"));
    write!(
        stream,
        "GET {}{query} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n",
        url.path()
    )?;
    let mut head = [0_u8; 12];
    stream.read_exact(&mut head)?;
    (head.starts_with(b"HTTP/1.") && head[9] == b'2')
        .then_some(())
        .ok_or_else(|| std::io::Error::other("refused"))
}

/// `safeAuthFailure`: only fixed text reaches the person.
fn failure(error: &LiveError, browser: bool) -> String {
    if let LiveError::Refused {
        method,
        code,
        message,
    } = error
    {
        let lower = message.to_lowercase();
        if message.contains("SUBSCRIPTION_REQUIRED") {
            return "Google requires an eligible Antigravity subscription for this account.".into();
        }
        if ["access_denied", "denied access", "cancelled"]
            .iter()
            .any(|words| lower.contains(words))
        {
            return "Google sign-in was not approved. Start sign-in again.".into();
        }
        if method == "session/new" && *code == -32603 {
            return "Antigravity authenticated, but could not initialize a session or load models."
                .into();
        }
        if !browser && *code == -32602 {
            return "Antigravity rejected the configured credentials. Check the provider settings."
                .into();
        }
    }
    if let LiveError::Ended(_) = error {
        return "Antigravity exited unexpectedly. Start sign-in again.".into();
    }
    if browser {
        "Google sign-in failed. Start sign-in again.".into()
    } else {
        "Antigravity could not authenticate with the configured credentials.".into()
    }
}

/// A folder for a session that is thrown away.
struct Scratch(PathBuf);

impl Scratch {
    fn new(kind: &str) -> Result<Self, SetupError> {
        let path = std::env::temp_dir().join(format!("ocean-antigravity-{kind}-{}", random_uuid()));
        crate::live::private_temporary_folder(&path).map_err(|_| {
            SetupError::new("start", "Could not create an Antigravity setup workspace.")
        })?;
        Ok(Self(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `agy acp --login`: it prints a Google link and reads the pasted code.
async fn code_login(
    launch: &ProviderConfig,
    profile: &Path,
    context: &FlowContext,
) -> Result<(), SetupError> {
    let failed = |detail: &str| SetupError::new("start", detail.to_string());
    let cwd = Scratch::new("login")?;
    let mut environment = launch.host_environment.clone();
    // Without a display it prints the link only.
    environment.retain(|key, _| !["DISPLAY", "WAYLAND_DISPLAY"].contains(&key.as_str()));
    let mut args: Vec<String> = ["acp", "--gemini-dir"].map(String::from).to_vec();
    args.push(profile.to_string_lossy().into_owned());
    args.extend(["--app-data-dir", "antigravity-acp", "--login"].map(String::from));
    let (program, mut lines) = Program::start(
        ProgramSpec {
            max_line: MAX_URL * 2,
            write_timeout: Duration::from_secs(10),
            program: launch.binary_path.clone(),
            args,
            environment,
            cwd: Some(cwd.0.clone()),
        },
        None,
    )
    .map_err(|_| failed("Could not start Antigravity sign-in."))?;
    let (submit, mut submitted) = mpsc::channel::<String>(1);
    let read = async {
        let mut waiting = None::<Pending>;
        loop {
            tokio::select! {
                response = submitted.recv() => {
                    if let Some(response) = response {
                        program
                            .send(response)
                            .await
                            .map_err(|_| failed("Antigravity sign-in stopped unexpectedly."))?;
                    }
                }
                line = lines.next() => {
                    let Ok(Some(line)) = line else { break };
                    let line = line.trim();
                    if !line.starts_with("https://accounts.google.com/") {
                        continue;
                    }
                    let pending = authorization(line, true)
                        .ok_or_else(|| failed("Antigravity returned an invalid Google sign-in link."))?;
                    if let Some(waiting) = &waiting {
                        if waiting.url == pending.url {
                            continue;
                        }
                        return Err(failed("Antigravity started more than one Google sign-in request."));
                    }
                    waiting = Some(pending.clone());
                    let flow_id = context.flow_id.clone();
                    let submit = submit.clone();
                    let sent = Arc::new(AtomicBool::new(false));
                    let answered = context.clone();
                    context.ask(
                        json!({
                            "type": "credentials",
                            "id": flow_id,
                            "fields": [{
                                "name": "code",
                                "label": "Code from the Antigravity page",
                                "secret": false,
                            }],
                        }),
                        Some(Arc::new(move |response: &Value| {
                            let pasted = response["values"]["code"].as_str().unwrap_or_default();
                            let response = login_response(&pending, pasted).ok_or_else(|| {
                                SetupError::new(
                                    "respond",
                                    "Paste the code from the Antigravity page, or that page's full URL.",
                                )
                            })?;
                            if sent.swap(true, Ordering::SeqCst) || submit.try_send(response).is_err() {
                                return Err(SetupError::new(
                                    "respond",
                                    "The sign-in response was already sent. Wait for Google to finish.",
                                ));
                            }
                            answered.verifying_with("Waiting for Google to finish sign-in.");
                            Ok(())
                        })),
                        None,
                        line,
                        "Open the Google sign-in link, then paste the code from the Antigravity page here.",
                    );
                }
            }
        }
        match program.exit_code().await {
            Some(0) => Ok(()),
            _ => Err(failed(
                "Antigravity could not finish Google sign-in. Start sign-in again.",
            )),
        }
    };
    let result = read.await;
    program.stop(Duration::from_secs(2)).await;
    result
}

/// What one throwaway session saw.
struct Offer {
    version: Option<String>,
    models: Vec<Value>,
    modes: Vec<String>,
}

fn select(option: &Value) -> Vec<&Value> {
    option["options"]
        .as_array()
        .map(|options| session_config::flatten_select_choices(options))
        .unwrap_or_default()
}

fn model_option(options: &[Value]) -> Option<&Value> {
    options
        .iter()
        .find(|option| option["id"] == "model" || option["category"] == "model")
        .filter(|option| option["type"] == "select")
}

/// `buildAntigravityModelsFromSession`, for a session this server opened.
pub(crate) fn models_of(
    options: &[Value],
    thinking: &HashMap<String, Option<Value>>,
    default: Option<&str>,
    audio: bool,
) -> Vec<Value> {
    let Some(option) = model_option(options) else {
        return Vec::new();
    };
    let current = option["currentValue"].as_str();
    let observed_now = antigravity_thinking_config(options).filter(|o| o["type"] == "select");
    let mut seen = HashSet::new();
    let mut names = HashSet::new();
    let mut models = Vec::new();
    for entry in select(option) {
        let Some(value) = entry["value"].as_str() else {
            continue;
        };
        if value.trim().is_empty() || !seen.insert(value.to_string()) {
            continue;
        }
        let base = entry["name"]
            .as_str()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or(value);
        let name = if names.insert(base.to_string()) {
            base.to_string()
        } else {
            format!("{base} ({value})")
        };
        let observed = if Some(value) == current {
            observed_now.cloned()
        } else {
            thinking.get(value).cloned().flatten()
        };
        let descriptors = observed.map_or_else(Vec::new, |option| {
            session_config::acp_provider_option_descriptors(&[option], None)
                .into_iter()
                .take(1)
                .filter(|descriptor| descriptor["type"] == "select")
                .collect()
        });
        let mut model = serde_json::Map::new();
        model.insert("slug".into(), json!(value));
        model.insert("name".into(), json!(name));
        model.insert("isCustom".into(), json!(false));
        if audio {
            model.insert("supportsAudioInput".into(), json!(true));
        }
        if Some(value) == default {
            model.insert("isDefault".into(), json!(true));
            model.insert("aliases".into(), json!([DEFAULT_ALIAS]));
        }
        model.insert(
            "capabilities".into(),
            json!({ "optionDescriptors": descriptors }),
        );
        models.push(Value::Object(model));
    }
    models
}

/// Ends the session's program however the sign-in ends, cancelling included.
struct Closing(Arc<AcpSession>);

impl Drop for Closing {
    fn drop(&mut self) {
        let session = Arc::clone(&self.0);
        tokio::spawn(async move { session.shut_down().await });
    }
}

/// Opens a session, selects each model in turn (each names its own thinking
/// levels only while selected) and reports what was offered.
async fn discover(session: &AcpSession, cwd: &Path) -> Result<Offer, LiveError> {
    let input = json!({
        "threadId": "antigravity-setup",
        "runtimePolicy": { "cwd": cwd.to_string_lossy() },
    });
    session.ensure_thread(&input).await?;
    let (initialized, options, modes) = session.setup();
    let current = model_option(&options)
        .and_then(|option| option["currentValue"].as_str())
        .map(String::from);
    let others: Vec<String> = model_option(&options)
        .map(|option| {
            select(option)
                .into_iter()
                .filter_map(|entry| entry["value"].as_str())
                .filter(|value| Some(*value) != current.as_deref())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    let mut thinking = HashMap::new();
    let mut observe = |options: &[Value]| {
        if let Some(model) = model_option(options).and_then(|o| o["currentValue"].as_str()) {
            thinking.insert(
                model.to_string(),
                antigravity_thinking_config(options).cloned(),
            );
        }
    };
    observe(&options);
    if let Some(current) = &current
        && !others.is_empty()
    {
        for model in &others {
            if session.set_model(model).await.is_ok() {
                observe(&session.setup().1);
            }
        }
        if session.set_model(current).await.is_ok() {
            observe(&session.setup().1);
        }
    }
    let (_, options, _) = session.setup();
    let audio = initialized["agentCapabilities"]["promptCapabilities"]["audio"] == true;
    Ok(Offer {
        version: initialized["agentInfo"]["version"]
            .as_str()
            .filter(|version| !version.is_empty())
            .map(String::from),
        models: models_of(&options, &thinking, current.as_deref(), audio),
        modes,
    })
}

async fn open(
    launch: ProviderConfig,
    flavor: AntigravityFlavor,
    cwd: &Path,
) -> Result<Arc<AcpSession>, LiveError> {
    // Nothing reads the events of a session that only asks.
    let (events, _receiver) = mpsc::channel(1);
    let input = json!({ "runtimePolicy": { "cwd": cwd.to_string_lossy() } });
    AcpSession::open(launch, Hooks::default(), Arc::new(flavor), &input, events).await
}

impl AntigravityAuth {
    fn browser(&self) -> bool {
        matches!(
            Auth::of(&self.config).method.as_str(),
            "oauth-personal" | "oauth-business"
        )
    }

    async fn sign_in(self: Arc<Self>, context: FlowContext) -> Result<(), SetupError> {
        let failed = |detail: String| SetupError::new("start", detail);
        self.initialized.store(false, Ordering::SeqCst);
        let (launch, profile) = antigravity_launch(self.config.clone())
            .await
            .map_err(|error| failed(error.to_string()))?;
        let method = Auth::of(&self.config).method;
        let signed_in = method == "oauth-personal";
        if signed_in {
            code_login(&launch, &profile, &context).await?;
        }
        let cwd = Scratch::new("setup")?;
        let mut flavor = AntigravityFlavor::default();
        flavor.auth_method = method;
        flavor.profile_dir = Some(profile.clone());
        let initialized = Arc::clone(&self.initialized);
        let (answered, mut heard) = oneshot::channel::<()>();
        let answered = Mutex::new(Some(answered));
        flavor.on_initialized = Some(Arc::new(move || {
            initialized.store(true, Ordering::SeqCst);
            if let Some(answered) = answered
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
            {
                let _ = answered.send(());
            }
        }));
        let (lost, mut undelivered) = mpsc::channel::<()>(1);
        if !signed_in {
            let context = context.clone();
            flavor.on_authorization_url = Some(Arc::new(move |url: &str| {
                let Some(pending) = authorization(url, false) else {
                    return;
                };
                let link = pending.url.clone();
                let flow_id = context.flow_id.clone();
                let sent = AtomicBool::new(false);
                let note = context.clone();
                let lost = lost.clone();
                context.ask(
                    json!({
                        "type": "browser",
                        "id": flow_id,
                        "url": pending.url,
                        "requiresConsent": false,
                        "acceptsCallback": true,
                    }),
                    None,
                    Some(Arc::new(move |text: &str| {
                        let url = callback(&pending, text)
                            .map_err(|detail| SetupError::new("complete", detail))?;
                        if sent.swap(true, Ordering::SeqCst) {
                            return Err(SetupError::new(
                                "complete",
                                "The sign-in response was already sent. Wait for Google to finish.",
                            ));
                        }
                        note.verifying_with("Waiting for Google to finish sign-in.");
                        tokio::task::block_in_place(|| forward(&url)).map_err(|_| {
                            let _ = lost.try_send(());
                            SetupError::new("complete", FORWARDING_FAILED)
                        })
                    })),
                    &link,
                    "Open the Google sign-in link. If you are remote, paste the redirect URL here.",
                );
            }));
        }
        let hints = async {
            tokio::select! {
                () = tokio::time::sleep(STARTUP_HINT) => context.still_starting(NOT_STARTED),
                _ = &mut heard => {}
            }
            tokio::time::sleep(NO_RESPONSE_HINT).await;
            context.still_starting(NO_RESPONSE);
            std::future::pending::<()>().await;
        };
        let browser = self.browser();
        let work = async {
            let session = Closing(
                open(launch, flavor, &cwd.0)
                    .await
                    .map_err(|error| failed(failure(&error, browser)))?,
            );
            context.verifying_with("Checking Antigravity access and models.");
            discover(&session.0, &cwd.0)
                .await
                .map_err(|error| failed(failure(&error, browser)))
        };
        let offer = tokio::select! {
            offer = work => offer?,
            () = hints => return Err(failed(NOT_RESPONDING.into())),
            Some(()) = undelivered.recv() => return Err(failed(FORWARDING_FAILED.into())),
        };
        (self.publish)(status::antigravity_signed_in(
            &self.config,
            &format_ms_iso(now_ms()),
            &profile,
            offer.version.as_deref(),
            offer.models,
            &offer.modes,
        ))
        .await;
        // Node republishes the sign-in once the catalog is out.
        context.republish();
        (self.changed)().await;
        Ok(())
    }

    async fn sign_out(&self) -> Result<(), SetupError> {
        let failed = || SetupError::new("logout", "Antigravity sign-out failed. Try again.");
        let (launch, profile) = antigravity_launch(self.config.clone())
            .await
            .map_err(|error| SetupError::new("logout", error.to_string()))?;
        let cwd = Scratch::new("setup")?;
        let mut flavor = AntigravityFlavor::default();
        flavor.profile_dir = Some(profile);
        flavor.authenticates = false;
        let session = open(launch, flavor, &cwd.0).await.map_err(|_| failed())?;
        let supported = !session.setup().0["agentCapabilities"]["auth"]["logout"].is_null();
        let result = if supported {
            session
                .request("logout", json!({}))
                .await
                .map(|_| ())
                .map_err(|_| failed())
        } else {
            Err(SetupError::new(
                "logout",
                "This Antigravity version does not support sign-out. Update the provider.",
            ))
        };
        session.shut_down().await;
        result
    }
}

impl Backend for AntigravityAuth {
    fn methods(&self) -> Value {
        json!([])
    }

    fn words(&self) -> Words {
        Words {
            starting: if self.browser() {
                "Starting Google sign-in."
            } else {
                "Checking credentials."
            },
            succeeded: if self.browser() {
                "Signed in with Google."
            } else {
                "Connected to Antigravity."
            },
            cancelled: "Google sign-in was cancelled.",
            logout_failed: "Antigravity sign-out failed. Try again.",
            cancelled_by_sign_out: Some("Google sign-in was cancelled by sign-out."),
            respond_early: "Wait for the Google sign-in link before you send a code.",
            respond_sent: "The sign-in response was already sent. Wait for Google to finish.",
            lists_methods: false,
            bare_replies: true,
        }
    }

    fn expired(&self, phase: &str) -> &'static str {
        if phase != "starting" {
            "Google sign-in expired. Start sign-in again."
        } else if self.initialized.load(Ordering::SeqCst) {
            UNREACHABLE
        } else {
            NOT_RESPONDING
        }
    }

    fn authenticate(
        self: Arc<Self>,
        _method: String,
        context: FlowContext,
    ) -> BoxFuture<Result<(), SetupError>> {
        Box::pin(async move {
            let mut stopped = context.clone();
            // Dropping the sign-in ends the programs it started.
            tokio::select! {
                result = self.sign_in(context) => result,
                () = stopped.stopped() => Ok(()),
            }
        })
    }

    fn logout(self: Arc<Self>) -> BoxFuture<Result<String, SetupError>> {
        Box::pin(async move {
            tokio::time::timeout(LOGOUT_TIMEOUT, self.sign_out())
                .await
                .map_err(|_| SetupError::new("logout", "Antigravity sign-out timed out."))??;
            let state_dir = self
                .config
                .attachments_dir
                .parent()
                .unwrap_or(&self.config.attachments_dir);
            let profile =
                status::antigravity_profile_directory(state_dir, &self.config.instance_id);
            (self.publish)(status::antigravity_signed_out(
                &self.config,
                &format_ms_iso(now_ms()),
                &profile,
            ))
            .await;
            (self.changed)().await;
            Ok("Signed out of Google.".to_string())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_only_this_sign_ins_answer() -> Result<(), &'static str> {
        let link = "https://accounts.google.com/o/oauth2/auth?response_type=code&state=s1&redirect_uri=https%3A%2F%2Fantigravity.google%2Foauth-callback";
        let pending = authorization(link, true).ok_or("a code link")?;
        assert!(authorization(link, false).is_none());
        assert_eq!(
            login_response(&pending, " 4/0Ab-c ").as_deref(),
            Some("4/0Ab-c")
        );
        assert!(login_response(&pending, "two words").is_none());
        let back = "https://antigravity.google/oauth-callback?state=s1&code=c";
        assert_eq!(login_response(&pending, back).as_deref(), Some(back));
        assert!(login_response(&pending, &back.replace("s1", "s2")).is_none());
        Ok(())
    }
}
