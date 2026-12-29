//! The "Ocean for GitHub" app sign-in kept inside Ocean (`GitHubAppSignIn.ts`,
//! `GitHubAppAccess.ts`): the device flow, the saved session and its refresh,
//! and what the app's installations reach. Off unless `OCEAN_FEATURE_FLAGS`
//! names the app's client id.

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Condvar, LazyLock, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde_json::{Map, Value, json};

use crate::{
    github_auth::{self, Credential, REDACTED, Source},
    github_client, secret_store,
    state::AppState,
};

const APP_HOST: &str = "github.com";
const REFRESH_MARGIN_MS: i64 = 5 * 60 * 1000;

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

fn client_id() -> Option<&'static str> {
    static ID: LazyLock<Option<String>> = LazyLock::new(|| {
        std::env::var("OCEAN_FEATURE_FLAGS")
            .ok()?
            .split(',')
            .find_map(|entry| {
                let (name, value) = entry.split_once('=').unwrap_or((entry, "true"));
                (name.trim() == "github_app_client_id").then(|| value.trim().to_string())
            })
            .filter(|id| !id.is_empty())
    });
    ID.as_deref()
}

static REFUSED: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);

/// GitHub refused `token`; if it is the session's, the next use refreshes.
pub(crate) fn refused(token: &str) {
    if client_id().is_some() {
        let mut tokens = lock(&REFUSED);
        if tokens.len() >= 64 {
            tokens.clear();
        }
        tokens.insert(token.to_string());
    }
}

/// An answer from GitHub's OAuth endpoints, which accept a form.
fn post_form(host: &str, path: &str, fields: &[(&str, &str)]) -> Option<Value> {
    let body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(fields)
        .finish();
    let answer = github_client::exchange(
        "POST",
        &format!("https://{host}{path}"),
        &[
            ("accept", "application/json"),
            ("user-agent", "ocean"),
            ("content-type", "application/x-www-form-urlencoded"),
        ],
        Some(body.as_bytes()),
    )?;
    (200..300)
        .contains(&answer.status)
        .then(|| answer.json())?
        .filter(Value::is_object)
}

fn session_from(now: i64, response: &Value) -> Value {
    let until = |name: &str| response[name].as_i64().map(|s| now + s * 1000);
    json!({
        "accessToken": response["access_token"],
        "accessTokenExpiresAt": until("expires_in"),
        "refreshToken": response["refresh_token"],
        "refreshTokenExpiresAt": until("refresh_token_expires_in"),
    })
}

fn read_session(state: &AppState, host: &str) -> Option<Value> {
    let text = github_auth::saved_secret(state, "signIns", host).ok()??;
    serde_json::from_str::<Value>(&text)
        .ok()
        .filter(|session| session["accessToken"].is_string())
}

/// Saves a session as Node does: the secret in the store, a mark in Settings.
fn write_session(state: &AppState, host: &str, session: Option<&Value>) -> std::io::Result<()> {
    static WRITING: Mutex<()> = Mutex::new(());
    let _writing = lock(&WRITING);
    let state_dir = state
        .settings
        .state_dir()
        .ok_or_else(|| std::io::Error::other("no state folder"))?;
    let path = state_dir.join("settings.json");
    let mut settings: Value = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(error) => return Err(error),
    };
    let name = github_auth::secret_name("signIns", host);
    if let Some(session) = session {
        secret_store::set(state, &name, session.to_string().as_bytes())?;
    }
    let mut node = &mut settings;
    for key in ["sourceControlHosts", "github", "signIns"] {
        let object = node
            .as_object_mut()
            .ok_or_else(|| std::io::Error::other("unreadable settings"))?;
        node = object
            .entry(key)
            .or_insert_with(|| Value::Object(Map::new()));
    }
    let sign_ins = node
        .as_object_mut()
        .ok_or_else(|| std::io::Error::other("unreadable settings"))?;
    sign_ins.retain(|key, _| github_auth::normalize_host(key) != host);
    if session.is_some() {
        sign_ins.insert(host.to_string(), json!(REDACTED));
    }
    let temporary = state_dir.join(format!("settings.json.{}.tmp", uuid::Uuid::new_v4()));
    let written =
        crate::settings::write_private(&temporary, format!("{settings:#}\n").as_bytes())
            .and_then(|()| std::fs::rename(&temporary, &path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written?;
    if session.is_none() {
        secret_store::remove(state, &name)?;
    }
    state.settings.reload_now();
    Ok(())
}

fn fresh(session: &Value) -> bool {
    session["accessTokenExpiresAt"]
        .as_i64()
        .is_none_or(|at| now_ms() < at - REFRESH_MARGIN_MS)
}

/// The session's token, refreshed when due. `Err` when a due refresh could not
/// be made and the old token is no longer usable.
pub(crate) fn token(state: &AppState, host: &str) -> Result<Option<String>, ()> {
    let Some(client) = client_id().filter(|_| host == APP_HOST) else {
        return Ok(None);
    };
    let Some(session) = read_session(state, host) else {
        return Ok(None);
    };
    let access = |session: &Value| session["accessToken"].as_str().map(str::to_string);
    let usable = |session: &Value| {
        fresh(session) && access(session).is_some_and(|t| !lock(&REFUSED).contains(&t))
    };
    if usable(&session) {
        return Ok(access(&session));
    }
    static REFRESHING: Mutex<()> = Mutex::new(());
    let _refreshing = lock(&REFRESHING);
    // Another request may have refreshed while this one waited.
    let Some(session) = read_session(state, host) else {
        return Ok(None);
    };
    if usable(&session) {
        return Ok(access(&session));
    }
    // A refresh ahead of expiry that fails leaves a still valid token in use.
    let still = access(&session).filter(|token| {
        !lock(&REFUSED).contains(token)
            && session["accessTokenExpiresAt"]
                .as_i64()
                .is_none_or(|at| now_ms() < at)
    });
    let now = now_ms();
    let refresh = session["refreshToken"].as_str().filter(|_| {
        session["refreshTokenExpiresAt"]
            .as_i64()
            .is_none_or(|at| at > now)
    });
    let Some(refresh) = refresh else {
        let _ = write_session(state, host, None);
        return Ok(None);
    };
    let response = post_form(
        host,
        "/login/oauth/access_token",
        &[
            ("client_id", client),
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh),
        ],
    );
    let kept = || still.clone().map(Some).ok_or(());
    let Some(response) = response else {
        return kept();
    };
    if matches!(
        response["error"].as_str(),
        Some("bad_refresh_token" | "incorrect_client_credentials")
    ) {
        let _ = write_session(state, host, None);
        return Ok(None);
    }
    if !response["access_token"].is_string() {
        return kept();
    }
    let next = session_from(now, &response);
    // GitHub retired the old pair, so an unsaved new one is still the only one.
    let _ = write_session(state, host, Some(&next));
    Ok(access(&next))
}

type Outcome = Result<(), (&'static str, String)>;

#[derive(Default)]
struct Pending {
    cancelled: AtomicBool,
    outcome: Mutex<Option<Outcome>>,
    done: Condvar,
}

impl Pending {
    /// The first outcome wins.
    fn finish(&self, outcome: Outcome) {
        lock(&self.outcome).get_or_insert(outcome);
        self.done.notify_all();
    }
}

static PENDING: LazyLock<Mutex<HashMap<String, Arc<Pending>>>> = LazyLock::new(Default::default);

fn error(host: &str, reason: &str, detail: &str) -> Value {
    json!({"_tag": "SourceControlSignInError", "provider": "github", "host": host,
           "reason": reason, "detail": detail})
}

pub(crate) fn start(state: &Arc<AppState>, raw_host: &str) -> Result<Value, Value> {
    let host = github_auth::normalize_host(raw_host);
    let Some(client) = client_id() else {
        let detail = "This server is not set up to sign in with Ocean for GitHub.";
        return Err(error(&host, "unsupported", detail));
    };
    if host != APP_HOST {
        let detail = format!(
            "Ocean for GitHub only signs in to {APP_HOST}. Use a token or the GitHub CLI for {host}."
        );
        return Err(error(&host, "unsupported", &detail));
    }
    let code =
        post_form(&host, "/login/device/code", &[("client_id", client)]).ok_or_else(|| {
            let detail = "The server could not reach GitHub to start the sign-in.";
            error(&host, "failed", detail)
        })?;
    let (Some(device), Some(user), Some(uri), Some(expires_in)) = (
        code["device_code"].as_str(),
        code["user_code"].as_str(),
        code["verification_uri"].as_str(),
        code["expires_in"].as_i64(),
    ) else {
        let detail = code["error_description"].as_str().map_or_else(
            || {
                let reason = code["error"].as_str().unwrap_or("no reason given");
                format!("GitHub would not start the sign-in ({reason}).")
            },
            str::to_string,
        );
        return Err(error(&host, "failed", &detail));
    };
    let expires_at = now_ms() + expires_in * 1000;
    let pending = Arc::new(Pending::default());
    if let Some(previous) = lock(&PENDING).insert(host.clone(), pending.clone()) {
        previous.cancelled.store(true, Ordering::SeqCst);
        previous.finish(Err(("failed", "A newer sign-in replaced this one.".into())));
    }
    let interval = code["interval"].as_u64().unwrap_or(5);
    let (state, device) = (state.clone(), device.to_string());
    std::thread::spawn(move || {
        poll(
            &state, &host, client, &device, expires_at, interval, &pending,
        );
    });
    Ok(json!({"userCode": user, "verificationUri": uri, "expiresAt": expires_at}))
}

fn poll(
    state: &AppState,
    host: &str,
    client: &str,
    device: &str,
    expires_at: i64,
    mut interval: u64,
    pending: &Pending,
) {
    let cancelled = || pending.cancelled.load(Ordering::SeqCst);
    let expired = || Err(("expired", "The sign-in code expired. Start again.".into()));
    loop {
        let wake = Instant::now() + Duration::from_secs(interval.min(900));
        while Instant::now() < wake {
            if cancelled() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        if now_ms() >= expires_at {
            return pending.finish(expired());
        }
        // A dropped poll is retried on the next tick.
        let Some(response) = post_form(
            host,
            "/login/oauth/access_token",
            &[
                ("client_id", client),
                ("device_code", device),
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ],
        ) else {
            continue;
        };
        if cancelled() {
            return;
        }
        if response["access_token"].is_string() {
            let saved = write_session(state, host, Some(&session_from(now_ms(), &response)));
            if saved.is_ok() {
                lock(&REFUSED).clear();
            }
            return pending.finish(
                saved.map_err(|_| ("failed", "The server could not save the sign-in.".into())),
            );
        }
        return pending.finish(match response["error"].as_str() {
            Some("authorization_pending") => continue,
            Some("slow_down") => {
                interval = response["interval"].as_u64().unwrap_or(interval + 5);
                continue;
            }
            Some("expired_token") => expired(),
            Some("access_denied") => Err(("denied", "The sign-in was cancelled on GitHub.".into())),
            other => Err((
                "failed",
                response["error_description"].as_str().map_or_else(
                    || {
                        let reason = other.unwrap_or("no reason given");
                        format!("GitHub refused the sign-in ({reason}).")
                    },
                    str::to_string,
                ),
            )),
        });
    }
}

/// The app's own credential, whatever else outranks it.
fn app_credential(state: &AppState, host: &str) -> Result<Option<Credential>, ()> {
    Ok(token(state, host)?.map(|token| Credential {
        token,
        source: Source::App,
        ruled: false,
        account: None,
    }))
}

fn read_as_app(state: &AppState, host: &str, path: &str) -> Result<Option<Value>, ()> {
    let Some(app) = app_credential(state, host)? else {
        return Ok(None);
    };
    github_client::send(host, &app, "GET", path)
        .ok()
        .and_then(|answer| answer.json())
        .map(Some)
        .ok_or(())
}

/// Resolves once the sign-in `start` began has saved a session, with the login
/// it acts as. Blocks until then.
pub(crate) fn wait(state: &AppState, raw_host: &str) -> Result<Value, Value> {
    let host = github_auth::normalize_host(raw_host);
    let Some(pending) = lock(&PENDING).get(&host).cloned() else {
        let detail = "No sign-in is in progress. Start again.";
        return Err(error(&host, "not-started", detail));
    };
    let outcome = {
        let guard = pending
            .done
            .wait_while(lock(&pending.outcome), |outcome| outcome.is_none())
            .unwrap_or_else(PoisonError::into_inner);
        guard.clone()
    };
    if let Some(Err((reason, detail))) = outcome {
        return Err(error(&host, reason, &detail));
    }
    lock(&COVERAGE).remove(&host);
    read_as_app(state, &host, "user")
        .ok()
        .flatten()
        .and_then(|viewer| {
            viewer["login"]
                .as_str()
                .map(|login| json!({"account": login}))
        })
        .ok_or_else(|| {
            let detail = "Signed in, but GitHub would not say which account it belongs to.";
            error(&host, "failed", detail)
        })
}

pub(crate) fn cancel(raw_host: &str) {
    let host = github_auth::normalize_host(raw_host);
    if let Some(pending) = lock(&PENDING).get(&host) {
        pending.cancelled.store(true, Ordering::SeqCst);
        pending.finish(Err(("cancelled", "The sign-in was cancelled.".into())));
    }
}

#[derive(Clone)]
struct Coverage {
    accounts: HashSet<String>,
    repositories: HashSet<String>,
}

type Cached = (Instant, Result<Option<Coverage>, ()>);

static COVERAGE: LazyLock<Mutex<HashMap<String, Cached>>> = LazyLock::new(Default::default);

fn coverage(state: &AppState, host: &str) -> Result<Option<Coverage>, ()> {
    let mut found = Coverage {
        accounts: HashSet::new(),
        repositories: HashSet::new(),
    };
    let mut installations = Vec::new();
    for page in 1..=10 {
        let path = format!("user/installations?per_page=100&page={page}");
        let Some(listed) = read_as_app(state, host, &path)? else {
            return Ok(None);
        };
        let listed = listed["installations"].as_array().ok_or(())?.clone();
        let full = listed.len() >= 100;
        installations.extend(listed);
        if !full {
            break;
        }
    }
    for installation in installations {
        let Some(login) = installation["account"]["login"].as_str() else {
            continue;
        };
        let login = login.to_lowercase();
        if installation["repository_selection"] == "all" {
            found.accounts.insert(login);
            continue;
        }
        let id = installation["id"].as_i64().ok_or(())?;
        for page in 1.. {
            // Past the cap, count the whole account as reached rather than nag.
            if page > 10 {
                found.accounts.insert(login.clone());
                break;
            }
            let path = format!("user/installations/{id}/repositories?per_page=100&page={page}");
            let Some(listed) = read_as_app(state, host, &path)? else {
                return Ok(None);
            };
            let listed = listed["repositories"].as_array().ok_or(())?;
            found.repositories.extend(
                listed
                    .iter()
                    .filter_map(|r| r["full_name"].as_str().map(str::to_lowercase)),
            );
            if listed.len() < 100 {
                break;
            }
        }
    }
    Ok(Some(found))
}

/// `covered`, `not-covered` or `signed-out`. A check that fails answers
/// `covered`, so a GitHub hiccup does not nag.
pub(crate) fn access(state: &AppState, raw_host: &str, repository: &str) -> &'static str {
    let host = github_auth::normalize_host(raw_host);
    if client_id().is_none() {
        return "signed-out";
    }
    let cached = lock(&COVERAGE)
        .get(&host)
        .filter(|(until, _)| *until > Instant::now())
        .map(|(_, found)| found.clone());
    let found = cached.unwrap_or_else(|| {
        let found = coverage(state, &host);
        let ttl = Duration::from_secs(if found.is_ok() { 120 } else { 30 });
        let mut cache = lock(&COVERAGE);
        if cache.len() >= 8 {
            cache.clear();
        }
        cache.insert(host, (Instant::now() + ttl, found.clone()));
        found
    });
    let Ok(found) = found else {
        return "covered";
    };
    let Some(found) = found else {
        return "signed-out";
    };
    let repository = repository.trim().to_lowercase();
    let repository = repository.strip_suffix('/').unwrap_or(&repository);
    let repository = repository.strip_suffix(".git").unwrap_or(repository);
    let mut parts: Vec<&str> = repository
        .split(['/', ':'])
        .filter(|part| !part.is_empty())
        .collect();
    let parts = parts.split_off(parts.len().saturating_sub(2));
    if parts
        .first()
        .is_some_and(|owner| found.accounts.contains(*owner))
        || found.repositories.contains(&parts.join("/"))
    {
        "covered"
    } else {
        "not-covered"
    }
}
