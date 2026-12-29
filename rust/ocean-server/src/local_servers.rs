//! Local web servers and browser profiles, as `preview/PortScanner.ts` and
//! `clearProfile`. A server is listed when a terminal started it, or when one
//! of the caller's own addresses answers with a page.

use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::{Arc, LazyLock},
    time::{Duration, Instant},
};

use futures_util::{StreamExt, stream};
use reqwest::{Url, header};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc};

use crate::{client_activity, device::Reply, state::AppState, time, work};

pub const STREAM: &str = "subscribeDiscoveredLocalServers";

const POLL: Duration = Duration::from_secs(3);
const PROBE_TIMEOUT: Duration = Duration::from_secs(1);
const PROBE_LIFE: Duration = Duration::from_secs(15);
const PROBES_AT_ONCE: usize = 16;
const MAX_URLS: usize = 32;
const MAX_URL_LENGTH: usize = 2_048;

pub fn is_method(tag: &str) -> bool {
    matches!(tag, "preview.stopLocalServer" | "preview.clearProfile")
}

fn invalid() -> Reply {
    Reply::Defect(json!("Invalid request payload."))
}

pub async fn answer(state: &AppState, tag: &str, payload: &Value) -> Reply {
    if tag == "preview.clearProfile" {
        return clear_profile(state, payload).await;
    }
    let positive = |field: &str| payload[field].as_u64().filter(|value| *value > 0);
    if positive("pid").is_none() || positive("port").is_none_or(|port| port > 65_535) {
        return invalid();
    }
    // Node refuses on Windows. Elsewhere it needs the terminals' process
    // groups, which this server does not track there.
    Reply::Failure(json!({ "_tag": "PreviewStopLocalServerError", "reason": "unsupported" }))
}

/// `encodeURIComponent`, with `.` and `..` kept from naming another folder.
fn folder_name(profile_id: &str) -> String {
    let dots_only = matches!(profile_id, "." | "..");
    let mut name = String::new();
    for byte in profile_id.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_!~*'()".contains(&byte) {
            name.push(char::from(byte));
        } else if byte == b'.' && !dots_only {
            name.push('.');
        } else {
            name.push_str(&format!("%{byte:02X}"));
        }
    }
    name
}

/// Removes what the preview browser saved for one profile.
fn remove_profile(profiles: &Path, profile_id: &str) -> std::io::Result<()> {
    // The resolved form is used as written, so a name such as `...` is not
    // read by Windows as the folder above it.
    let target = match profiles.canonicalize() {
        Ok(profiles) => profiles.join(folder_name(profile_id)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let removed = match std::fs::symlink_metadata(&target) {
        Ok(entry) if entry.is_dir() => std::fs::remove_dir_all(&target),
        Ok(_) => std::fs::remove_file(&target),
        Err(error) => Err(error),
    };
    match removed {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

async fn clear_profile(state: &AppState, payload: &Value) -> Reply {
    let Some(profile_id) = payload["profileId"]
        .as_str()
        .map(str::trim)
        .filter(|id| !id.is_empty() && id.encode_utf16().count() <= 64)
        .filter(|id| !id.chars().any(char::is_control))
        .map(str::to_string)
    else {
        return invalid();
    };
    if profile_id == "incognito" {
        return Reply::Success(Value::Null);
    }
    let Some(state_dir) = state.settings.state_dir() else {
        return Reply::Success(Value::Null);
    };
    let profiles = state_dir.join("server-browser").join("profiles");
    let id = profile_id.clone();
    let removed = work::heavy(move || remove_profile(&profiles, &id)).await;
    match removed {
        Some(Ok(())) => Reply::Success(Value::Null),
        other => {
            let cause = other
                .and_then(Result::err)
                .map_or_else(|| "interrupted".to_string(), |error| error.to_string());
            Reply::Failure(json!({
                "_tag": "PreviewClearProfileError",
                "profileId": profile_id,
                "cause": { "name": "Error", "message": cause },
            }))
        }
    }
}

fn is_loopback(host: &str) -> bool {
    matches!(
        host,
        "localhost" | "127.0.0.1" | "0.0.0.0" | "::1" | "[::1]"
    )
}

fn server_key(host: &str, port: u16) -> String {
    let host = if is_loopback(host) {
        "loopback".to_string()
    } else {
        host.to_lowercase()
    };
    format!("{host}:{port}")
}

/// The caller's addresses that are kept: web addresses on this machine.
pub fn normalize(urls: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    urls.iter()
        .take(MAX_URLS)
        .filter(|raw| raw.encode_utf16().count() <= MAX_URL_LENGTH)
        .filter_map(|raw| {
            let mut url = Url::parse(raw).ok()?;
            if !matches!(url.scheme(), "http" | "https") || !is_loopback(url.host_str()?) {
                return None;
            }
            if url.host_str() == Some("0.0.0.0") {
                url.set_host(Some("localhost")).ok()?;
            }
            let href = url.to_string();
            (href.len() <= MAX_URL_LENGTH).then_some(href)
        })
        .filter(|href| seen.insert(href.clone()))
        .collect()
}

/// An address without its fragment, which names the same page.
fn page_key(url: &str) -> String {
    url.split('#').next().unwrap_or(url).to_string()
}

#[derive(Clone)]
struct Server {
    host: String,
    port: u16,
    url: String,
    process_name: Option<String>,
    pid: Option<u32>,
    terminal: Option<(String, String)>,
    /// Set for a server read from the listener table, which also says that no
    /// agent owns it.
    listening: bool,
}

impl Server {
    fn value(&self) -> Value {
        let mut value = json!({
            "host": self.host,
            "port": self.port,
            "url": self.url,
            "processName": self.process_name,
            "pid": self.pid,
            "terminal": self.terminal.as_ref().map(|(thread_id, terminal_id)| {
                json!({ "threadId": thread_id, "terminalId": terminal_id })
            }),
        });
        if self.listening {
            value["agent"] = Value::Null;
        }
        value
    }
}

/// Which terminal each process below a running shell belongs to.
type Owners = HashMap<u32, (String, String)>;

#[cfg(windows)]
fn terminal_owners(terminals: &[(String, String, u32)]) -> (Owners, HashMap<u32, String>) {
    let processes = ocean_windows::processes().unwrap_or_default();
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut names = HashMap::new();
    for process in &processes {
        children
            .entry(process.parent_id)
            .or_default()
            .push(process.id);
        let name = process.name.strip_suffix(".exe").map_or_else(
            || match process.name.len().checked_sub(4) {
                Some(at)
                    if process.name.is_char_boundary(at)
                        && process.name[at..].eq_ignore_ascii_case(".exe") =>
                {
                    &process.name[..at]
                }
                _ => &process.name,
            },
            |stem| stem,
        );
        if !name.is_empty() {
            names.insert(process.id, name.to_string());
        }
    }
    let mut owners = Owners::new();
    for (thread_id, terminal_id, shell) in terminals {
        // A shell on its own runs nothing.
        if children.get(shell).is_none_or(Vec::is_empty) {
            continue;
        }
        let mut pending = vec![*shell];
        let mut seen = HashSet::new();
        while let Some(pid) = pending.pop() {
            if seen.insert(pid) {
                owners.insert(pid, (thread_id.clone(), terminal_id.clone()));
                pending.extend(children.get(&pid).into_iter().flatten());
            }
        }
    }
    (owners, names)
}

#[cfg(not(windows))]
fn terminal_owners(_: &[(String, String, u32)]) -> (Owners, HashMap<u32, String>) {
    (Owners::new(), HashMap::new())
}

fn read_machine() -> Vec<(u16, Option<u32>)> {
    #[cfg(windows)]
    {
        ocean_windows::local_listeners()
            .unwrap_or_default()
            .into_iter()
            .map(|listener| (listener.port, listener.pid))
            .collect()
    }
    #[cfg(not(windows))]
    Vec::new()
}

/// One server per port. A port that something unowned also holds is unowned.
fn listening(listeners: &[(u16, Option<u32>)], owners: &Owners) -> Vec<Server> {
    let mut found: Vec<Server> = Vec::new();
    for &(port, pid) in listeners {
        let owner = pid.and_then(|pid| owners.get(&pid)).cloned();
        match found.iter_mut().find(|server| server.port == port) {
            Some(existing) => {
                if owner.is_none() {
                    existing.terminal = None;
                }
            }
            None => found.push(Server {
                host: "localhost".to_string(),
                port,
                url: format!("http://localhost:{port}"),
                process_name: None,
                pid,
                terminal: owner,
                listening: true,
            }),
        }
    }
    found.sort_by_key(|server| server.port);
    found
}

struct Probe {
    pid: Option<u32>,
    web: bool,
    until: Instant,
}

/// Scans run one at a time and share what the probes last found.
static PROBES: LazyLock<Mutex<HashMap<String, Probe>>> = LazyLock::new(Mutex::default);

static CLIENT: LazyLock<Option<reqwest::Client>> = LazyLock::new(|| {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(PROBE_TIMEOUT)
        .build()
        .ok()
});

/// Whether opening the address shows a page.
async fn is_web(url: &str) -> bool {
    let Ok(parsed) = Url::parse(url) else {
        return false;
    };
    // A browser's fetch refuses an address that carries a name or password.
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    let Some(client) = CLIENT.as_ref() else {
        return false;
    };
    let Ok(response) = client.get(parsed).send().await else {
        return false;
    };
    let status = response.status().as_u16();
    let text = |name: header::HeaderName| {
        response
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .unwrap_or("")
    };
    if matches!(status, 301 | 302 | 303 | 307 | 308) && !text(header::LOCATION).is_empty() {
        return true;
    }
    if !(200..300).contains(&status) || matches!(status, 204 | 205) {
        return false;
    }
    let content = text(header::CONTENT_TYPE);
    let content = content.split(';').next().unwrap_or("").trim();
    content.eq_ignore_ascii_case("text/html")
        || content.eq_ignore_ascii_case("application/xhtml+xml")
}

/// The servers that terminals own or the caller's addresses may name, and the
/// name of each process.
async fn listeners(state: &AppState, wanted: bool) -> (Vec<Server>, HashMap<u32, String>) {
    if std::env::var("OCEAN_PORT_DISCOVERY").is_ok_and(|value| value == "0") {
        return Default::default();
    }
    let terminals = state
        .terminals
        .existing()
        .map(|manager| manager.running())
        .unwrap_or_default();
    if terminals.is_empty() && !wanted {
        return Default::default();
    }
    work::heavy(move || {
        let (owners, names) = terminal_owners(&terminals);
        // Nothing to attribute and nothing asked for: the table is not read.
        if owners.is_empty() && !wanted {
            return Default::default();
        }
        (listening(&read_machine(), &owners), names)
    })
    .await
    .unwrap_or_default()
}

/// The list one caller sees. `configured` has been through [`normalize`].
async fn scan(state: &AppState, configured: &[String]) -> Vec<Server> {
    let mut probes = PROBES.lock().await;
    let (servers, names) = listeners(state, !configured.is_empty()).await;
    // Each address, with the listener it names or a stand-in for one.
    let mut pages = HashSet::new();
    let asked: Vec<(String, String, Server)> = configured
        .iter()
        .filter(|raw| pages.insert(page_key(raw)))
        .filter_map(|raw| {
            let url = Url::parse(raw).ok()?;
            let (host, port) = (url.host_str()?.to_string(), url.port_or_known_default()?);
            let key = server_key(&host, port);
            let server = servers
                .iter()
                .find(|server| server_key(&server.host, server.port) == key)
                .cloned()
                .unwrap_or(Server {
                    host,
                    port,
                    url: raw.clone(),
                    process_name: None,
                    pid: None,
                    terminal: None,
                    listening: false,
                });
            Some((page_key(raw), raw.clone(), server))
        })
        .collect();
    let now = Instant::now();
    let checks: Vec<(String, Option<u32>, Option<bool>, String)> = asked
        .iter()
        .map(|(page, url, server)| {
            let known = probes
                .get(page)
                .filter(|probe| probe.pid == server.pid && probe.until > now)
                .map(|probe| probe.web);
            (page.clone(), server.pid, known, url.clone())
        })
        .collect();
    let answers: Vec<(String, Option<u32>, bool, bool)> = stream::iter(checks)
        .map(|(page, pid, known, url)| async move {
            match known {
                Some(web) => (page, pid, web, false),
                None => (page, pid, is_web(&url).await, true),
            }
        })
        .buffered(PROBES_AT_ONCE)
        .collect()
        .await;
    let done = Instant::now();
    probes.retain(|_, probe| probe.until > done);
    for (page, pid, web, fresh) in &answers {
        if *fresh {
            let until = done + PROBE_LIFE;
            probes.insert(
                page.clone(),
                Probe {
                    pid: *pid,
                    web: *web,
                    until,
                },
            );
        }
    }
    drop(probes);

    let answering: HashMap<String, Server> = asked
        .into_iter()
        .zip(answers)
        .filter(|(_, answer)| answer.2)
        .map(|((page, url, server), _)| (page, Server { url, ..server }))
        .collect();
    let mut shown: Vec<(String, Server)> = Vec::new();
    let mut first_asked: HashMap<String, &String> = HashMap::new();
    for raw in configured {
        let Some((host, port)) = Url::parse(raw)
            .ok()
            .and_then(|url| Some((url.host_str()?.to_string(), url.port_or_known_default()?)))
        else {
            continue;
        };
        let key = server_key(&host, port);
        first_asked.entry(key.clone()).or_insert(raw);
        if shown.iter().any(|(known, _)| *known == key) {
            continue;
        }
        if let Some(server) = answering.get(&page_key(raw)) {
            let url = raw.clone();
            shown.push((
                key,
                Server {
                    url,
                    ..server.clone()
                },
            ));
        }
    }
    // A terminal's server whose own check failed still opens at the caller's
    // address for it.
    for server in servers
        .into_iter()
        .filter(|server| server.terminal.is_some())
    {
        let key = server_key(&server.host, server.port);
        if shown.iter().any(|(known, _)| *known == key) {
            continue;
        }
        let url = first_asked
            .get(&key)
            .map_or_else(|| server.url.clone(), |url| (*url).clone());
        shown.push((key, Server { url, ..server }));
    }
    let mut shown: Vec<Server> = shown.into_iter().map(|(_, server)| server).collect();
    for server in &mut shown {
        if server.process_name.is_none() {
            server.process_name = server.pid.and_then(|pid| names.get(&pid).cloned());
        }
    }
    shown.sort_by_key(|server| server.port);
    shown
}

/// The addresses a subscription asked about, or `None` when they do not fit the
/// contract.
pub fn configured(payload: &Value) -> Option<Vec<String>> {
    let Some(urls) = payload.get("configuredUrls").filter(|urls| !urls.is_null()) else {
        return Some(Vec::new());
    };
    let urls = urls.as_array().filter(|urls| urls.len() <= MAX_URLS)?;
    let urls = urls
        .iter()
        .map(|url| {
            let url = url.as_str()?.trim();
            (!url.is_empty() && url.encode_utf16().count() <= MAX_URL_LENGTH)
                .then(|| url.to_string())
        })
        .collect::<Option<Vec<_>>>()?;
    Some(normalize(&urls))
}

/// The list now, then each change to it, for as long as it is read.
pub fn watch(state: Arc<AppState>, configured: Vec<String>) -> mpsc::Receiver<Value> {
    let (changes, receiver) = mpsc::channel(1);
    tokio::spawn(async move {
        let mut last = None;
        let mut first = true;
        while !changes.is_closed() {
            // As Node: the answer a viewer starts with, then rescans only while
            // some client is in front.
            if !std::mem::take(&mut first)
                && !client_activity::should_run_opportunistic_work(
                    &state.settings.snapshot().settings,
                )
            {
                tokio::select! {
                    () = tokio::time::sleep(POLL) => continue,
                    () = changes.closed() => return,
                }
            }
            let servers: Vec<Value> = scan(&state, &configured)
                .await
                .iter()
                .map(Server::value)
                .collect();
            if last.as_ref() != Some(&servers) {
                let message = json!({
                    "servers": servers,
                    "scannedAt": time::now_iso_utc(),
                    "configuredUrlProbing": true,
                });
                if changes.send(message).await.is_err() {
                    return;
                }
                last = Some(servers);
            }
            tokio::select! {
                () = tokio::time::sleep(POLL) => {}
                () = changes.closed() => return,
            }
        }
    });
    receiver
}
