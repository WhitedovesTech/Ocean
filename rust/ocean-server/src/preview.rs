//! Browser preview tabs, as `preview/Manager.ts`: the shared record of which
//! tabs a thread has open and what they show. The pages themselves are rendered
//! by the client. This server has no headless browser.

use std::sync::{
    LazyLock, Mutex, MutexGuard, PoisonError,
    atomic::{AtomicU64, Ordering},
};

use reqwest::Url;
use serde_json::{Map, Value, json};
use tokio::sync::broadcast;

use crate::{auth, time};

/// Enough for a burst of navigations; a client further behind is disconnected.
const BACKLOG: usize = 1024;
const ZOOM_LEVELS: [f64; 17] = [
    0.25, 0.33, 0.5, 0.67, 0.75, 0.8, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0, 4.0, 5.0,
];
const VIEWPORT_PRESETS: &str = "iphone-se iphone-xr iphone-12-pro iphone-14-pro-max pixel-7 samsung-galaxy-s8-plus samsung-galaxy-s20-ultra ipad-mini ipad-air ipad-pro surface-pro-7 surface-duo galaxy-z-fold-5 asus-zenbook-fold samsung-galaxy-a51-71 nest-hub nest-hub-max desktop-1920x1080 desktop-1440x900 laptop-1366x768 laptop-1280x800 ipad-pro-11 iphone-15-pro pixel-8 galaxy-s24";

pub enum Refusal {
    /// The payload does not fit the contract.
    Invalid,
    /// A typed error the client reads.
    Failed(Value),
}

struct State {
    /// In the order the tabs were opened.
    sessions: Vec<Value>,
    revision: u64,
}

struct Manager {
    /// Tells this run apart, so revision numbers that restart are safe.
    epoch: String,
    state: Mutex<State>,
    events: broadcast::Sender<Value>,
}

static MANAGER: LazyLock<Manager> = LazyLock::new(|| Manager {
    epoch: auth::random_uuid_v4().unwrap_or_else(|_| "unavailable".to_string()),
    state: Mutex::new(State {
        sessions: Vec::new(),
        revision: 0,
    }),
    events: broadcast::channel(BACKLOG).0,
});

fn state() -> MutexGuard<'static, State> {
    MANAGER.state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The length the contracts check, which counts UTF-16 units.
fn length(text: &str) -> usize {
    text.encode_utf16().count()
}

/// A string that must not be empty once trimmed, which is what is kept.
fn trimmed(value: Option<&Value>, max: usize) -> Option<String> {
    let text = value?.as_str()?.trim();
    (!text.is_empty() && length(text) <= max).then(|| text.to_string())
}

fn thread_id(payload: &Value) -> Result<String, Refusal> {
    trimmed(payload.get("threadId"), usize::MAX).ok_or(Refusal::Invalid)
}

fn tab_id(payload: &Value) -> Result<String, Refusal> {
    trimmed(payload.get("tabId"), 128).ok_or(Refusal::Invalid)
}

/// An optional field: absent or null is fine, anything else must be valid.
fn optional<T>(
    payload: &Value,
    field: &str,
    read: impl FnOnce(&Value) -> Option<T>,
) -> Result<Option<T>, Refusal> {
    match payload.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => read(value).map(Some).ok_or(Refusal::Invalid),
    }
}

fn one_of(values: &'static [&'static str]) -> impl FnOnce(&Value) -> Option<String> {
    move |value| {
        value
            .as_str()
            .filter(|text| values.contains(text))
            .map(str::to_string)
    }
}

fn zoom(value: &Value) -> Option<Value> {
    let level = value.as_f64()?;
    ZOOM_LEVELS.contains(&level).then(|| value.clone())
}

fn viewport(value: &Value) -> Option<Value> {
    let tag = value.get("_tag")?.as_str()?;
    if tag == "fill" {
        return Some(json!({ "_tag": "fill" }));
    }
    let side = |field: &str| {
        value
            .get(field)?
            .as_u64()
            .filter(|side| (240..=3840).contains(side))
    };
    let (width, height) = (side("width")?, side("height")?);
    if width * height > 3840 * 2160 {
        return None;
    }
    match tag {
        "freeform" => Some(json!({ "_tag": "freeform", "width": width, "height": height })),
        "preset" => {
            let preset = value.get("presetId")?.as_str()?;
            VIEWPORT_PRESETS
                .split(' ')
                .any(|known| known == preset)
                .then(|| {
                    json!({ "_tag": "preset", "width": width, "height": height, "presetId": preset })
                })
        }
        _ => None,
    }
}

fn profile_id(value: &Value) -> Option<String> {
    trimmed(Some(value), 64).filter(|id| !id.chars().any(char::is_control))
}

fn nav_status(value: &Value) -> Option<Value> {
    let tag = value.get("_tag")?.as_str()?;
    if tag == "Idle" {
        return Some(json!({ "_tag": "Idle" }));
    }
    let url = trimmed(value.get("url"), 2048)?;
    let title = value.get("title")?.as_str()?;
    if length(title) > 512 {
        return None;
    }
    let mut status = json!({ "_tag": tag, "url": url, "title": title });
    match tag {
        "Loading" | "Success" => Some(status),
        "LoadFailed" => {
            let code = value.get("code")?;
            code.as_i64()?;
            status["code"] = code.clone();
            status["description"] = json!(value.get("description")?.as_str()?);
            if let Some(download) = value.get("download") {
                status["download"] = json!({
                    "id": download.get("id")?.as_str()?,
                    "fileName": download.get("fileName")?.as_str()?,
                });
            }
            Some(status)
        }
        _ => None,
    }
}

struct BadUrl {
    reason: &'static str,
    protocol: Option<String>,
}

fn scheme_of(text: &str) -> Option<String> {
    let (scheme, _) = text.split_once(':')?;
    let mut chars = scheme.chars();
    let valid = chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'));
    valid.then(|| format!("{}:", scheme.to_ascii_lowercase()))
}

fn matches(pattern: &str, text: &str) -> bool {
    regex::Regex::new(pattern).is_ok_and(|pattern| pattern.is_match(text))
}

/// `*.localhost`, loopback and wildcard names all stay on this machine.
fn is_loopback(hostname: &str) -> bool {
    let name = hostname.to_lowercase();
    let name = name.strip_prefix('[').unwrap_or(&name);
    let name = name.strip_suffix(']').unwrap_or(name).trim_end_matches('.');
    let loopback_v4 = name
        .parse::<std::net::Ipv4Addr>()
        .is_ok_and(|address| address.octets()[0] == 127);
    name == "localhost"
        || name == "::1"
        || loopback_v4
        || matches!(hostname, "0.0.0.0" | "::" | "[::]")
        || name.ends_with(".localhost")
}

/// `normalizePreviewUrl`: a typed address as an http(s) URL.
fn normalize_url(raw: &str) -> Result<String, BadUrl> {
    const NOT_WEB: &str = "about: blob: chrome: data: file: ftp: javascript: mailto: sms: ssh: tel: view-source: ws: wss:";
    let text = raw.trim();
    let bad = |reason, protocol| BadUrl { reason, protocol };
    if text.is_empty() {
        return Err(bad("empty", None));
    }
    let explicit = scheme_of(text);
    if let Some(scheme) = &explicit
        && NOT_WEB.split(' ').any(|known| known == scheme)
    {
        return Err(bad("unsupported-protocol", explicit.clone()));
    }
    let use_http = matches(
        r"(?i)^(?:localhost|127\.0\.0\.1|0\.0\.0\.0|\[::1?\])(?::|/|$)",
        text,
    );
    let has_scheme = matches(r"(?i)^(?:[a-z][a-z\d+.-]*://|https?:/)", text)
        || (matches!(explicit.as_deref(), Some("http:" | "https:"))
            && !matches(r"^[^/?#:@]+:\d+(?:[/?#]|$)", text));
    let candidate = if has_scheme {
        text.to_string()
    } else {
        format!("{}://{text}", if use_http { "http" } else { "https" })
    };
    let parsed = Url::parse(&candidate).map_err(|_| bad("parse", scheme_of(&candidate)))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(bad(
            "unsupported-protocol",
            Some(format!("{}:", parsed.scheme())),
        ));
    }
    if !has_scheme && !use_http && parsed.host_str().is_some_and(is_loopback) {
        // Parsed again, so an explicit :443 survives as a non-default port.
        return Url::parse(&format!("http://{text}"))
            .map(String::from)
            .map_err(|_| bad("parse", Some("http:".to_string())));
    }
    Ok(parsed.into())
}

fn invalid_url(raw: &str, error: BadUrl) -> Refusal {
    let protocol = error
        .protocol
        .as_ref()
        .map_or_else(String::new, |protocol| format!(": {protocol}"));
    let message = format!(
        "Invalid preview URL ({}{protocol}; input length {}). Use an http(s) URL or a schemeless host such as localhost:5173. With preview_open, omit url when creating a new tab to open a blank tab.",
        error.reason,
        length(raw)
    );
    let mut failure = json!({
        "_tag": "PreviewInvalidUrlError",
        "inputLength": length(raw),
        "reason": error.reason,
        "cause": { "name": "PreviewUrlNormalizationError", "message": message },
    });
    if error.reason == "parse" {
        failure["cause"]["cause"] = json!({ "name": "TypeError", "message": "Invalid URL" });
    }
    if let Some(protocol) = error.protocol {
        failure["protocol"] = json!(protocol);
    }
    Refusal::Failed(failure)
}

fn unknown_tab(thread: &str, tab: &str) -> Refusal {
    Refusal::Failed(json!({
        "_tag": "PreviewSessionLookupError",
        "threadId": thread,
        "tabId": tab,
    }))
}

/// Passes on an event of the browser helper, which keeps the tabs while it runs.
pub(crate) fn relay(event: Value) {
    let _ = MANAGER.events.send(event);
}

/// Publishes while the state is locked, so events keep the order of changes.
fn publish(state: &mut State, mut event: Value) {
    state.revision += 1;
    event["revision"] = json!(state.revision);
    event["serverEpoch"] = json!(MANAGER.epoch);
    let _ = MANAGER.events.send(event);
}

fn event(kind: &str, session: &Value) -> Value {
    json!({
        "type": kind,
        "threadId": session["threadId"],
        "tabId": session["tabId"],
        "createdAt": session["updatedAt"],
    })
}

fn is_tab(session: &Value, thread: &str, tab: &str) -> bool {
    session["threadId"] == thread && session["tabId"] == tab
}

/// Changes one open tab and publishes what `change` returns for it.
fn mutate(
    thread: &str,
    tab: &str,
    change: impl FnOnce(&mut Value) -> Result<Value, Refusal>,
) -> Result<Value, Refusal> {
    let mut state = state();
    let at = state
        .sessions
        .iter()
        .position(|session| is_tab(session, thread, tab))
        .ok_or_else(|| unknown_tab(thread, tab))?;
    let mut session = state.sessions[at].clone();
    session["updatedAt"] = json!(time::now_iso_utc());
    let event = change(&mut session)?;
    publish(&mut state, event);
    state.sessions[at] = session.clone();
    Ok(session)
}

fn open(payload: &Value) -> Result<Value, Refusal> {
    let thread = thread_id(payload)?;
    let url = optional(payload, "url", |value| trimmed(Some(value), 2048))?;
    let view = optional(payload, "viewport", viewport)?;
    let profile = optional(payload, "profileId", profile_id)?;
    let runtime = optional(payload, "runtime", one_of(&["desktop", "server"]))?;
    let scheme = optional(payload, "colorScheme", one_of(&["system", "light", "dark"]))?;
    let factor = optional(payload, "zoomFactor", zoom)?;
    let reveal = optional(payload, "reveal", Value::as_bool)?;
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let mut number = SEQUENCE.fetch_add(1, Ordering::Relaxed) + 1;
    let mut digits = Vec::new();
    while number > 0 {
        digits.push(char::from_digit((number % 36) as u32, 36).unwrap_or('0'));
        number /= 36;
    }
    let mut tab = format!("tab_{}", digits.iter().rev().collect::<String>());
    // A saved client tab must not bind to a different one after a restart.
    if runtime.as_deref() == Some("server") {
        tab = format!("{tab}_{}", MANAGER.epoch);
    }
    let navigation = match url {
        None => json!({ "_tag": "Idle" }),
        Some(url) => {
            let normal = normalize_url(&url).map_err(|error| invalid_url(&url, error))?;
            json!({ "_tag": "Loading", "url": normal, "title": "" })
        }
    };
    let mut session = json!({
        "threadId": thread,
        "tabId": tab,
        "navStatus": navigation,
        "canGoBack": false,
        "canGoForward": false,
        "viewport": view.unwrap_or_else(|| json!({ "_tag": "fill" })),
        "updatedAt": time::now_iso_utc(),
    });
    let extra = [
        ("profileId", profile.map(Value::from)),
        ("runtime", runtime.map(Value::from)),
        ("colorScheme", scheme.map(Value::from)),
        ("zoomFactor", factor),
        ("reveal", reveal.map(Value::from)),
    ];
    for (name, value) in extra {
        if let Some(value) = value {
            session[name] = value;
        }
    }
    let mut opened = event("opened", &session);
    opened["snapshot"] = session.clone();
    let mut state = state();
    publish(&mut state, opened);
    state.sessions.push(session.clone());
    Ok(session)
}

fn report_status(payload: &Value) -> Result<Value, Refusal> {
    let (thread, tab) = (thread_id(payload)?, tab_id(payload)?);
    let status = payload
        .get("navStatus")
        .and_then(nav_status)
        .ok_or(Refusal::Invalid)?;
    let flag = |field: &str| {
        payload
            .get(field)
            .and_then(Value::as_bool)
            .ok_or(Refusal::Invalid)
    };
    let (back, forward) = (flag("canGoBack")?, flag("canGoForward")?);
    mutate(&thread, &tab, |session| {
        if session["runtime"] == "server" {
            return Err(Refusal::Failed(
                json!({ "_tag": "PreviewControlRequiredError", "tabId": tab }),
            ));
        }
        session["navStatus"] = status.clone();
        session["canGoBack"] = json!(back);
        session["canGoForward"] = json!(forward);
        Ok(if status["_tag"] == "LoadFailed" {
            let mut failed = event("failed", session);
            for field in ["url", "title", "code", "description", "download"] {
                if let Some(value) = status.get(field) {
                    failed[field] = value.clone();
                }
            }
            failed["canGoBack"] = json!(back);
            failed["canGoForward"] = json!(forward);
            failed
        } else {
            let mut navigated = event("navigated", session);
            navigated["snapshot"] = session.clone();
            navigated
        })
    })?;
    Ok(Value::Null)
}

fn resized(session: &Value) -> Value {
    let mut resized = event("resized", session);
    resized["snapshot"] = session.clone();
    resized
}

fn resize(payload: &Value) -> Result<Value, Refusal> {
    let (thread, tab) = (thread_id(payload)?, tab_id(payload)?);
    let view = payload
        .get("viewport")
        .and_then(viewport)
        .ok_or(Refusal::Invalid)?;
    mutate(&thread, &tab, |session| {
        session["viewport"] = view;
        Ok(resized(session))
    })
}

fn adjust(payload: &Value) -> Result<Value, Refusal> {
    let (thread, tab) = (thread_id(payload)?, tab_id(payload)?);
    let scheme = optional(payload, "colorScheme", one_of(&["system", "light", "dark"]))?;
    let factor = optional(payload, "zoomFactor", zoom)?;
    let reload = optional(payload, "hardReload", Value::as_bool)?;
    let clear = optional(payload, "clear", one_of(&["cookies", "cache"]))?;
    mutate(&thread, &tab, |session| {
        if let Some(scheme) = scheme {
            session["colorScheme"] = json!(scheme);
        }
        if let Some(factor) = factor {
            session["zoomFactor"] = factor;
        }
        let mut event = resized(session);
        let mut request = Map::new();
        if reload == Some(true) {
            request.insert("hardReload".into(), json!(true));
        }
        if let Some(clear) = clear {
            request.insert("clear".into(), json!(clear));
        }
        if !request.is_empty() {
            event["request"] = Value::Object(request);
        }
        Ok(event)
    })
}

/// `ResourceCleanupService.cleanupPreviews`.
pub(crate) fn close_thread(thread_id: &str) {
    // Only an empty id is refused, and an effect always names its thread.
    let _ = close(&json!({ "threadId": thread_id }));
}

/// Closes one tab, or every tab of the thread.
fn close(payload: &Value) -> Result<Value, Refusal> {
    let thread = thread_id(payload)?;
    let tab = optional(payload, "tabId", |value| trimmed(Some(value), 128))?;
    let created = time::now_iso_utc();
    let mut state = state();
    let mut kept = Vec::with_capacity(state.sessions.len());
    for session in std::mem::take(&mut state.sessions) {
        let target = session["threadId"] == thread.as_str()
            && tab.as_deref().is_none_or(|tab| session["tabId"] == tab);
        if target {
            let mut closed = event("closed", &session);
            closed["createdAt"] = json!(created);
            publish(&mut state, closed);
        } else {
            kept.push(session);
        }
    }
    state.sessions = kept;
    Ok(Value::Null)
}

fn list(payload: &Value) -> Result<Value, Refusal> {
    let thread = thread_id(payload)?;
    let state = state();
    let mut sessions: Vec<&Value> = state
        .sessions
        .iter()
        .filter(|session| session["threadId"] == thread.as_str())
        .collect();
    sessions.sort_by(|a, b| a["updatedAt"].as_str().cmp(&b["updatedAt"].as_str()));
    Ok(json!({
        "sessions": sessions,
        "serverEpoch": MANAGER.epoch,
        "revision": state.revision,
    }))
}

/// The browser profiles a client has. Node keeps them for its headless browser;
/// this server has none, so a valid report is only acknowledged.
fn report_profiles(payload: &Value) -> Result<Value, Refusal> {
    let profiles = payload
        .get("profiles")
        .and_then(Value::as_array)
        .filter(|profiles| profiles.len() <= 24)
        .ok_or(Refusal::Invalid)?;
    let valid = profiles.iter().all(|profile| {
        profile.get("id").and_then(profile_id).is_some()
            && trimmed(profile.get("name"), 48).is_some()
            && matches!(
                profile.get("kind").and_then(Value::as_str),
                Some("persistent" | "incognito")
            )
    });
    if !valid
        || payload
            .get("defaultProfileId")
            .and_then(profile_id)
            .is_none()
    {
        return Err(Refusal::Invalid);
    }
    optional(payload, "recordingFrameRate", |rate| {
        rate.as_u64().filter(|rate| matches!(rate, 30 | 60))
    })?;
    Ok(Value::Null)
}

pub fn is_method(tag: &str) -> bool {
    matches!(
        tag,
        "preview.open"
            | "preview.resize"
            | "preview.adjust"
            | "preview.close"
            | "preview.list"
            | "preview.reportStatus"
            | "preview.reportProfiles"
    )
}

pub fn answer(tag: &str, payload: &Value) -> Result<Value, Refusal> {
    match tag {
        "preview.open" => open(payload),
        "preview.resize" => resize(payload),
        "preview.adjust" => adjust(payload),
        "preview.close" => close(payload),
        "preview.list" => list(payload),
        "preview.reportStatus" => report_status(payload),
        "preview.reportProfiles" => report_profiles(payload),
        _ => Err(Refusal::Invalid),
    }
}

pub fn is_stream(tag: &str) -> bool {
    matches!(tag, "subscribePreviewEvents" | "subscribeHtmlPreviewTheme")
}

pub enum Subscription {
    Events(broadcast::Receiver<Value>),
    /// The theme of a viewer's page previews: acknowledged, then held open
    /// for as long as it counts.
    Theme(ViewedTheme),
}

/// The themes of the clients now viewing, oldest first: (thread, number, theme).
static THEMES: Mutex<Vec<(String, u64, Value)>> = Mutex::new(Vec::new());
static THEME_NUMBER: AtomicU64 = AtomicU64::new(0);

/// One viewer's theme, counted until this is dropped.
pub struct ViewedTheme(u64);

impl Drop for ViewedTheme {
    fn drop(&mut self) {
        let mut themes = THEMES.lock().unwrap_or_else(PoisonError::into_inner);
        themes.retain(|(_, number, _)| *number != self.0);
    }
}

/// What the agent's page preview matches: the latest viewer's theme.
pub(crate) fn viewer_theme(thread_id: &str) -> Option<Value> {
    let themes = THEMES.lock().unwrap_or_else(PoisonError::into_inner);
    themes
        .iter()
        .rev()
        .find(|(thread, _, _)| thread == thread_id)
        .map(|(_, _, theme)| theme.clone())
}

fn theme(payload: &Value) -> Option<()> {
    trimmed(payload.get("threadId"), usize::MAX)?;
    let theme = payload.get("theme")?;
    matches!(theme.get("appearance")?.as_str()?, "dark" | "light").then_some(())?;
    let colors = theme.get("colors")?.as_object()?;
    let color = r"(?i)^(?:#[\da-f]{3,8}|[a-z]+|(?:rgba?|hsla?|oklch|oklab|lch|lab|hwb|color)\([a-z\d.,%+ /-]+\))$";
    let valid = colors.len() <= 48
        && colors.iter().all(|(name, value)| {
            !matches(r"^--[a-z0-9-]{1,40}$", name)
                || value
                    .as_str()
                    .is_some_and(|value| length(value) <= 96 && matches(color, value))
        });
    valid.then_some(())
}

pub fn subscribe(tag: &str, payload: &Value) -> Result<Subscription, Refusal> {
    match tag {
        "subscribePreviewEvents" => Ok(Subscription::Events(MANAGER.events.subscribe())),
        _ => {
            theme(payload).ok_or(Refusal::Invalid)?;
            let number = THEME_NUMBER.fetch_add(1, Ordering::Relaxed);
            let entry = (thread_id(payload)?, number, payload["theme"].clone());
            THEMES
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(entry);
            Ok(Subscription::Theme(ViewedTheme(number)))
        }
    }
}
