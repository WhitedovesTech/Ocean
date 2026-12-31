//! Which GitHub token a request carries (`GitHubCredentials.ts`): the one saved
//! in Settings, else `GH_TOKEN`, else the `gh` login Settings choose. Tokens go
//! to `gh` and GitHub only through its environment and request headers.

use std::{
    collections::HashMap,
    io::Read,
    path::Path,
    process::{Command, Stdio},
    sync::{Condvar, LazyLock, Mutex, PoisonError},
    time::{Duration, Instant},
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Map, Value};

use crate::{
    secret_refs::{self, Reference},
    secret_store,
    state::AppState,
};

pub(crate) const REDACTED: &str = "\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}";
const TOKEN_TTL: Duration = Duration::from_secs(5 * 60);
const MISSING_TTL: Duration = Duration::from_secs(10);
const MAX_OUTPUT: u64 = 1_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Source {
    Settings,
    App,
    Env,
    Gh,
}

/// Carries a token, so it has no `Debug`.
#[derive(Clone)]
pub(crate) struct Credential {
    pub token: String,
    pub source: Source,
    /// An owner or repository rule in Settings picked this login.
    pub ruled: bool,
    /// The login, when `gh` named one.
    pub account: Option<String>,
}

/// Why there is no token. Every method answers these alike.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CredentialError {
    CliMissing,
    CliOutdated,
    NotSignedIn,
    HostDisabled,
    /// `gh` broke, so the next request asks it again.
    CliFailed,
    /// `gh` was too slow.
    Unavailable,
    /// Settings name a secret that could not be read, from the provider called
    /// this.
    Unresolved(String),
}

pub(crate) fn normalize_host(host: &str) -> String {
    host.trim().to_lowercase()
}

/// API addresses are built from the host text, so anything but a bare hostname
/// could send a token elsewhere.
pub(crate) fn is_host(host: &str) -> bool {
    let (name, port) = match host.split_once(':') {
        Some((name, port)) => (name, Some(port)),
        None => (host, None),
    };
    port.is_none_or(|port| {
        !port.is_empty() && port.len() <= 5 && port.bytes().all(|b| b.is_ascii_digit())
    }) && name.split('.').all(|label| {
        !label.is_empty()
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    })
}

/// Hosts `gh` treats as GitHub.com for `GH_TOKEN`.
pub(crate) fn is_dot_com(host: &str) -> bool {
    host == "github.com" || host.ends_with(".ghe.com")
}

/// `GH_ENTERPRISE_TOKEN` only goes to `GH_HOST`, so a remote cannot collect it.
fn environment_token(host: &str) -> Option<String> {
    let names: &[&str] = if is_dot_com(host) {
        &["GH_TOKEN", "GITHUB_TOKEN"]
    } else if std::env::var("GH_HOST").is_ok_and(|value| normalize_host(&value) == host) {
        &["GH_ENTERPRISE_TOKEN", "GITHUB_ENTERPRISE_TOKEN"]
    } else {
        &[]
    };
    names
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .map(|value| value.trim().to_string())
        .find(|value| !value.is_empty())
}

/// The value kept for `host`, whose key may be written in any letter case.
fn for_host<'a>(entries: &'a Value, host: &str) -> Option<&'a Value> {
    entries
        .as_object()?
        .iter()
        .find(|(name, _)| normalize_host(name) == host)
        .map(|(_, value)| value)
}

fn github_settings(state: &AppState) -> Value {
    let mut settings = state.settings.snapshot().settings;
    settings
        .pointer_mut("/sourceControlHosts/github")
        .map(Value::take)
        .unwrap_or_default()
}

pub(crate) fn secret_name(field: &str, host: &str) -> String {
    format!(
        "source-control-{}-{}-{}",
        URL_SAFE_NO_PAD.encode("github"),
        URL_SAFE_NO_PAD.encode(field),
        URL_SAFE_NO_PAD.encode(host)
    )
}

/// The secret a setting names. Every token Settings name is read with it, so
/// several cost one unlock.
fn resolved(state: &AppState, tokens: &Value, named: &Value) -> Result<String, CredentialError> {
    let Some(wanted) = Reference::of(named) else {
        return Err(CredentialError::Unresolved("secret provider".into()));
    };
    let mut all: Vec<Reference> = tokens
        .as_object()
        .into_iter()
        .flat_map(|tokens| tokens.values())
        .filter_map(Reference::of)
        .collect();
    let at = all
        .iter()
        .position(|item| *item == wanted)
        .unwrap_or_else(|| {
            all.push(wanted.clone());
            all.len() - 1
        });
    // A secret that reads empty fails too: falling back to another credential
    // would switch accounts unasked.
    secret_refs::read(state, &all)
        .swap_remove(at)
        .ok_or_else(|| CredentialError::Unresolved(secret_refs::label(state, &wanted.provider)))
}

/// The secret Settings hold for one host: as written, or in the secret store.
pub(crate) fn saved_secret(
    state: &AppState,
    field: &str,
    host: &str,
) -> Result<Option<String>, CredentialError> {
    let github = github_settings(state);
    let text = match for_host(&github[field], host) {
        Some(Value::String(text)) if text == REDACTED => {
            secret_store::get(state, &secret_name(field, host))
                .ok()
                .flatten()
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        }
        Some(Value::String(text)) => Some(text.clone()),
        Some(named @ Value::Object(_)) => Some(resolved(state, &github["tokens"], named)?),
        _ => None,
    };
    Ok(text
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty()))
}

fn host_choice(state: &AppState, host: &str) -> Map<String, Value> {
    let github = github_settings(state);
    for_host(&github["hosts"], host)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

/// `hostAccountsFor`: the repository's rule, its owner's, then the host's.
fn accounts_for(choice: &Map<String, Value>, repository: Option<&str>) -> Vec<String> {
    let key = repository
        .map(|r| r.trim().to_lowercase())
        .unwrap_or_default();
    let owner = key.split('/').next().unwrap_or_default();
    let ruled = |rules: &str, wanted: &str| {
        choice
            .get(rules)?
            .as_object()?
            .iter()
            .find(|(name, _)| name.trim().to_lowercase() == wanted)?
            .1
            .as_str()
    };
    let mut accounts: Vec<String> = Vec::new();
    for account in [
        key.contains('/')
            .then(|| ruled("repositories", &key))
            .flatten(),
        (!owner.is_empty())
            .then(|| ruled("owners", owner))
            .flatten(),
        choice.get("account").and_then(Value::as_str),
    ]
    .into_iter()
    .flatten()
    {
        let account = account.trim().to_string();
        if !account.is_empty() && !accounts.contains(&account) {
            accounts.push(account);
        }
    }
    accounts
}

pub(crate) enum GhFailure {
    Missing,
    Outdated,
    Exit,
    Timeout,
    Failed,
}

/// Node runs no more than four `gh` at once.
static RUNNING: LazyLock<(Mutex<usize>, Condvar)> = LazyLock::new(Default::default);

struct Slot;

impl Slot {
    fn take() -> Self {
        let (count, freed) = &*RUNNING;
        let mut count = count.lock().unwrap_or_else(PoisonError::into_inner);
        while *count >= 4 {
            count = freed.wait(count).unwrap_or_else(PoisonError::into_inner);
        }
        *count += 1;
        Self
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let (count, freed) = &*RUNNING;
        *count.lock().unwrap_or_else(PoisonError::into_inner) -= 1;
        freed.notify_one();
    }
}

/// Runs `gh` itself, never through a shell, and returns what it printed.
/// Stderr is discarded unless `check_outdated` inspects it only for
/// `unknown flag: --` without keeping or logging any text.
pub(crate) fn run_gh(
    args: &[&str],
    cwd: Option<&Path>,
    env: &[(&str, &str)],
    timeout: Duration,
) -> Result<String, GhFailure> {
    run_gh_program("gh", args, cwd, env, timeout, false)
}

fn run_gh_program(
    program: &str,
    args: &[&str],
    cwd: Option<&Path>,
    env: &[(&str, &str)],
    timeout: Duration,
    check_outdated: bool,
) -> Result<String, GhFailure> {
    let _slot = Slot::take();
    let env = [&[("GH_PROMPT_DISABLED", "1")][..], env].concat();
    run_cli_with_outdated(program, args, cwd, &env, timeout, check_outdated)
}

/// Runs a command line tool the same way.
pub(crate) fn run_cli(
    program: &str,
    args: &[&str],
    cwd: Option<&Path>,
    env: &[(&str, &str)],
    timeout: Duration,
) -> Result<String, GhFailure> {
    run_cli_with_outdated(program, args, cwd, env, timeout, false)
}

fn run_cli_with_outdated(
    program: &str,
    args: &[&str],
    cwd: Option<&Path>,
    env: &[(&str, &str)],
    timeout: Duration,
    check_outdated: bool,
) -> Result<String, GhFailure> {
    let mut command = Command::new(program);
    command
        .args(args)
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(if check_outdated {
            Stdio::piped()
        } else {
            Stdio::null()
        });
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0800_0000);
    let mut child = command.spawn().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            GhFailure::Missing
        } else {
            GhFailure::Failed
        }
    })?;
    let stdout = child.stdout.take().ok_or(GhFailure::Failed)?;
    let reader = std::thread::spawn(move || {
        let mut output = Vec::new();
        stdout
            .take(MAX_OUTPUT)
            .read_to_end(&mut output)
            .map(|_| output)
    });
    let stderr_reader = check_outdated
        .then(|| {
            child.stderr.take().map(|stderr| {
                std::thread::spawn(move || {
                    let mut err = Vec::new();
                    let _ = stderr.take(16 * 1024).read_to_end(&mut err);
                    String::from_utf8_lossy(&err).contains("unknown flag: --")
                })
            })
        })
        .flatten();
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|_| GhFailure::Failed)? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(GhFailure::Timeout);
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let output = reader
        .join()
        .ok()
        .and_then(Result::ok)
        .ok_or(GhFailure::Failed)?;
    let outdated = stderr_reader
        .and_then(|handle| handle.join().ok())
        .unwrap_or(false);
    if !status.success() {
        return Err(if outdated {
            GhFailure::Outdated
        } else {
            GhFailure::Exit
        });
    }
    Ok(String::from_utf8_lossy(&output).trim().to_string())
}

fn token_from_gh(host: &str, account: Option<&str>) -> Result<String, CredentialError> {
    token_from_gh_program("gh", host, account)
}

fn token_from_gh_program(
    program: &str,
    host: &str,
    account: Option<&str>,
) -> Result<String, CredentialError> {
    let mut args = vec!["auth", "token", "--hostname", host];
    if let Some(account) = account {
        args.extend(["--user", account]);
    }
    // gh answers other hosts with the enterprise variables, which would undo
    // the GH_HOST restriction above.
    let env = [
        ("GH_DEBUG", ""),
        ("GH_ENTERPRISE_TOKEN", ""),
        ("GITHUB_ENTERPRISE_TOKEN", ""),
    ];
    match run_gh_program(program, &args, None, &env, Duration::from_secs(10), true) {
        Ok(token) if !token.is_empty() => Ok(token),
        Ok(_) | Err(GhFailure::Exit) => Err(CredentialError::NotSignedIn),
        Err(GhFailure::Outdated) => Err(CredentialError::CliOutdated),
        Err(GhFailure::Failed) => Err(CredentialError::CliFailed),
        Err(GhFailure::Missing) => Err(CredentialError::CliMissing),
        Err(GhFailure::Timeout) => Err(CredentialError::Unavailable),
    }
}

fn active_account(host: &str) -> String {
    run_gh(
        &["config", "get", "user", "--host", host],
        None,
        &[("GH_DEBUG", "")],
        Duration::from_secs(3),
    )
    .unwrap_or_default()
}

fn is_login(login: &str) -> bool {
    login.len() <= 39
        && login
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric())
        && login
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

type Found = Result<(String, Option<String>, Source), CredentialError>;

fn look_up(host: &str, accounts: &[String]) -> Found {
    if let Some(token) = environment_token(host) {
        return Ok((token, None, Source::Env));
    }
    for account in accounts {
        match token_from_gh(host, Some(account)) {
            Ok(token) => return Ok((token, Some(account.clone()), Source::Gh)),
            // A login gh no longer holds gives way to the next; an older gh
            // without --user falls back to the active login.
            Err(CredentialError::NotSignedIn) => {}
            Err(CredentialError::CliOutdated) => break,
            Err(error) => return Err(error),
        }
    }
    // Named only when the active login did not change during the lookup.
    let login = active_account(host);
    let token = token_from_gh(host, None)?;
    let account =
        (is_login(&login) && login != token && active_account(host) == login).then_some(login);
    Ok((token, account, Source::Gh))
}

static CACHE: LazyLock<Mutex<HashMap<String, (Instant, Found)>>> = LazyLock::new(Default::default);

pub(crate) fn forget(host: &str) {
    let prefix = format!("{host}\0");
    CACHE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .retain(|key, _| key != host && !key.starts_with(&prefix));
}

/// The token saved in Settings for `host`, which outranks every other source.
pub(crate) fn saved(state: &AppState, host: &str) -> Result<Option<Credential>, CredentialError> {
    if !is_host(host) {
        return Err(CredentialError::NotSignedIn);
    }
    if host_choice(state, host).get("enabled") == Some(&Value::Bool(false)) {
        return Err(CredentialError::HostDisabled);
    }
    Ok(
        saved_secret(state, "tokens", host)?.map(|token| Credential {
            token,
            source: Source::Settings,
            ruled: false,
            account: None,
        }),
    )
}

/// The credential for `repository` (`owner/name` or an owner) on `host`.
pub(crate) fn get(
    state: &AppState,
    host: &str,
    repository: Option<&str>,
) -> Result<Credential, CredentialError> {
    if let Some(saved) = saved(state, host)? {
        return Ok(saved);
    }
    let mut choice = host_choice(state, host);
    let accounts = accounts_for(&choice, repository);
    let key = [&[host.to_string()][..], &accounts[..]].concat().join("\0");
    let cached = CACHE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&key)
        .filter(|(until, _)| *until > Instant::now())
        .map(|(_, found)| found.clone());
    let found = cached.unwrap_or_else(|| {
        let found = look_up(host, &accounts);
        let ttl = match &found {
            Ok(_) => Some(TOKEN_TTL),
            Err(CredentialError::CliFailed) => None,
            Err(_) => Some(MISSING_TTL),
        };
        if let Some(ttl) = ttl {
            let mut cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
            if cache.len() >= 32 {
                cache.clear();
            }
            cache.insert(key, (Instant::now() + ttl, found.clone()));
        }
        found
    });
    let (token, account, source) = found?;
    choice.remove("account");
    let ruled = source == Source::Gh
        && account
            .as_ref()
            .is_some_and(|login| accounts_for(&choice, repository).contains(login));
    Ok(Credential {
        token,
        source,
        ruled,
        account,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn account_rules_follow_repository_then_owner_then_host() {
        let choice = json!({
            "account": "host-user",
            "owners": { "acme": "owner-user" },
            "repositories": { "acme/widgets": "repo-user" }
        });
        let choice = choice.as_object().cloned().unwrap_or_default();
        assert_eq!(
            accounts_for(&choice, Some("Acme/Widgets")),
            ["repo-user", "owner-user", "host-user"]
        );
        assert_eq!(
            accounts_for(&choice, Some("acme")),
            ["owner-user", "host-user"]
        );
        assert_eq!(accounts_for(&choice, Some("other/one")), ["host-user"]);
    }

    #[test]
    fn only_bare_hostnames_reach_an_address() {
        assert!(is_host("github.com") && is_host("localhost:8443"));
        for host in ["github.com/x", "a@github.com", "github.com:x", "-a.com", ""] {
            assert!(!is_host(host), "{host}");
        }
    }

    #[test]
    #[allow(clippy::unwrap_used, clippy::expect_used)]
    fn outdated_gh_is_reported_without_echoing_stderr() {
        let dir = std::env::temp_dir().join(format!(
            "ocean-gh-outdated-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        #[cfg(windows)]
        let script = {
            let path = dir.join("fake-gh.cmd");
            std::fs::write(
                &path,
                "@echo off\r\n>&2 echo unknown flag: --hostname secret-leak\r\nexit /b 1\r\n",
            )
            .unwrap();
            path
        };
        #[cfg(not(windows))]
        let script = {
            use std::os::unix::fs::PermissionsExt;
            let path = dir.join("fake-gh");
            std::fs::write(
                &path,
                "#!/bin/sh\necho 'unknown flag: --hostname secret-leak' >&2\nexit 1\n",
            )
            .unwrap();
            let mut perms = std::fs::metadata(&path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&path, perms).unwrap();
            path
        };
        let err = token_from_gh_program(script.to_str().unwrap(), "github.com", None).unwrap_err();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(err, CredentialError::CliOutdated);
    }
}
