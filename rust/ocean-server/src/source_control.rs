//! `sourceControl.*`: looking up, cloning and publishing repositories
//! (`SourceControlRepositoryService.ts`, the GitHub parts of
//! `GitHubSourceControlProvider.ts`) and the sign-in (`SourceControlSignIn.ts`).

use std::{
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use regex_lite::Regex;
use serde_json::{Value, json};
use url::Url;

use crate::{github_auth, github_client, github_sign_in, repo_identity, state::AppState};

const GIT_TIMEOUT: Duration = Duration::from_secs(30);
const CLONE_TIMEOUT: Duration = Duration::from_secs(120);
const GENERIC: &str = "The source control operation could not be completed.";
const CLONE_ENV: &[(&str, &str)] = &[
    ("GIT_PROGRESS_DELAY", "0"),
    ("GIT_TERMINAL_PROMPT", "0"),
    ("LANGUAGE", "C"),
];
const SSH_FALLBACK_ENV: &[(&str, &str)] = &[
    ("GIT_PROGRESS_DELAY", "0"),
    ("GIT_TERMINAL_PROMPT", "0"),
    ("LANGUAGE", "C"),
    ("SSH_ASKPASS", ""),
    ("SSH_ASKPASS_REQUIRE", "never"),
];
const COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'!')
    .remove(b'~')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')');

// Every pattern here is a constant, so one that does not compile never matches.
macro_rules! regex {
    ($text:expr) => {{
        static CELL: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new($text).ok());
        CELL.as_ref()
    }};
}

fn repo_error(provider: &str, operation: &str, detail: &str) -> Value {
    json!({"_tag": "SourceControlRepositoryError", "provider": provider,
           "operation": operation, "detail": detail})
}

fn text<'a>(payload: &'a Value, name: &str) -> &'a str {
    payload[name].as_str().unwrap_or_default()
}

pub(crate) fn answer(state: &Arc<AppState>, tag: &str, payload: &Value) -> Result<Value, Value> {
    let provider = text(payload, "provider");
    match tag {
        "sourceControl.lookupRepository" => {
            concrete(provider, "lookupRepository")?;
            lookup(state, payload, payload["cwd"].as_str())
                .map(|found| found.info())
                .map_err(|detail| {
                    let detail = detail.as_deref().unwrap_or(GENERIC);
                    repo_error(provider, "lookupRepository", detail)
                })
        }
        "sourceControl.publishRepository" => {
            let published = publish(state, payload);
            // A failed push still leaves the new remote added.
            repo_identity::refresh(text(payload, "cwd"));
            published
        }
        // No GitHub checkout restricts where a repository is published.
        "sourceControl.publishHost" => Ok(json!({ "host": null })),
        "sourceControl.signInStart" | "sourceControl.signInWait" | "sourceControl.signInCancel" => {
            let host = text(payload, "host");
            if provider != "github" {
                let detail = format!(
                    "This server cannot sign in to {provider}. Use a token or the host's CLI."
                );
                return Err(
                    json!({"_tag": "SourceControlSignInError", "provider": provider,
                    "host": host, "reason": "unsupported", "detail": detail}),
                );
            }
            match tag {
                "sourceControl.signInStart" => github_sign_in::start(state, host),
                "sourceControl.signInWait" => github_sign_in::wait(state, host),
                _ => {
                    github_sign_in::cancel(host);
                    Ok(Value::Null)
                }
            }
        }
        "sourceControl.appAccess" => {
            let status = if provider == "github" {
                github_sign_in::access(state, text(payload, "host"), text(payload, "repository"))
            } else {
                "signed-out"
            };
            Ok(json!({ "status": status }))
        }
        _ => {
            let method = if tag == "sourceControl.star" {
                "PUT"
            } else {
                "GET"
            };
            Ok(json!(
                provider == "github"
                    && star(
                        state,
                        text(payload, "host"),
                        text(payload, "repository"),
                        method
                    )
            ))
        }
    }
}

/// Only a 204 means starred; every refusal reads as not.
fn star(state: &AppState, host: &str, repository: &str, method: &str) -> bool {
    let segments: Vec<&str> = repository.split('/').collect();
    if segments.len() != 2 || segments.iter().any(|s| matches!(*s, "" | "." | "..")) {
        return false;
    }
    let path = format!("user/starred/{}", encoded(&segments));
    github_client::rest(state, host, None, method, &path, None)
        .is_ok_and(|answer| answer.status == 204)
}

fn encoded(segments: &[&str]) -> String {
    segments
        .iter()
        .map(|s| utf8_percent_encode(s, COMPONENT).to_string())
        .collect::<Vec<_>>()
        .join("/")
}

fn concrete(provider: &str, operation: &str) -> Result<(), Value> {
    if provider == "unknown" {
        let detail = "Choose a source control provider before continuing.";
        return Err(repo_error(provider, operation, detail));
    }
    Ok(())
}

struct Repository {
    name_with_owner: String,
    url: String,
    ssh_url: String,
}

impl Repository {
    fn read(value: &Value) -> Option<Self> {
        let field = |name: &str| {
            value[name]
                .as_str()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string)
        };
        Some(Self {
            name_with_owner: field("full_name")?,
            url: field("html_url")?,
            ssh_url: field("ssh_url")?,
        })
    }

    fn info(&self) -> Value {
        json!({"provider": "github", "nameWithOwner": self.name_with_owner,
               "url": self.url, "sshUrl": self.ssh_url})
    }

    fn remote_url(&self, protocol: Option<&str>) -> &str {
        if protocol == Some("https") {
            &self.url
        } else {
            &self.ssh_url
        }
    }
}

struct Selector {
    host: String,
    owner: String,
    name: String,
}

/// `parseGitHubRepositorySelector`.
fn selector(input: &str, default_host: &str) -> Option<Selector> {
    let without_suffix = |path: &str| {
        let trimmed = path.trim_end_matches('/');
        match trimmed.len().checked_sub(4) {
            Some(at)
                if trimmed.is_char_boundary(at) && trimmed[at..].eq_ignore_ascii_case(".git") =>
            {
                trimmed[..at].to_string()
            }
            _ => path.to_string(),
        }
    };
    let trimmed = input.trim();
    let lower = trimmed.to_lowercase();
    let selected = |host: String, owner: &str, name: &str| {
        Some(Selector {
            host,
            owner: owner.to_string(),
            name: name.to_string(),
        })
    };
    if lower.starts_with("http://") || lower.starts_with("https://") {
        let url = Url::parse(trimmed).ok()?;
        let path = without_suffix(url.path());
        let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
        let host = match url.port() {
            Some(port) => format!("{}:{port}", url.host_str()?),
            None => url.host_str()?.to_string(),
        };
        return match parts.as_slice() {
            [owner, name] => selected(host.to_lowercase(), owner, name),
            _ => None,
        };
    }
    let path = without_suffix(trimmed);
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    match parts.as_slice() {
        [owner, name] => selected(default_host.to_string(), owner, name),
        [host, owner, name] if github_auth::is_host(&host.to_lowercase()) => {
            selected(host.to_lowercase(), owner, name)
        }
        _ => None,
    }
}

fn environment(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn default_host() -> String {
    environment("GH_HOST").map_or_else(|| "github.com".to_string(), |h| h.to_lowercase())
}

/// The API host of a remote; a recognized SSH alias means github.com.
fn api_host(url: &str) -> Option<String> {
    let (host, hostname) = repo_identity::remote_host(url)?;
    let lower = url.trim().to_lowercase();
    let ssh = lower.starts_with("ssh://") || (!lower.contains("://") && lower.contains(':'));
    if ssh {
        if !host.contains('.') {
            return host.contains("github").then(|| "github.com".to_string());
        }
        if regex!(r"^github\.com-[a-z0-9_-]+$").is_some_and(|r| r.is_match(&host)) {
            return Some("github.com".to_string());
        }
    }
    repo_identity::is_github_name(&hostname).then_some(host)
}

/// The host of the checkout's GitHub repository, as `resolveRepository` picks it.
fn checkout_host(cwd: &Path) -> String {
    let fallback = default_host();
    if let Some(named) = environment("GH_REPO").and_then(|r| selector(&r, &fallback)) {
        return named.host;
    }
    let listing = git(cwd, &["remote", "-v"], &[], Some(GIT_TIMEOUT))
        .filter(|output| output.success)
        .map(|output| output.stdout)
        .unwrap_or_default();
    // Node reads gh's marks with the remotes, though the host does not depend on them.
    let _ = git(
        cwd,
        &["config", "--get-regexp", r"^remote\..*\.gh-resolved$"],
        &[],
        Some(GIT_TIMEOUT),
    );
    let remotes: Vec<(&str, &str)> = listing
        .lines()
        .filter_map(|line| {
            let found =
                regex!(r"^(\S+)\s+(\S+)\s+\(fetch\)(?:\s+\[[^\]]+\])?$")?.captures(line.trim())?;
            Some((found.get(1)?.as_str(), found.get(2)?.as_str()))
        })
        .collect();
    let host = remotes
        .iter()
        .filter(|(name, _)| *name == "origin")
        .chain(&remotes)
        .find_map(|(_, url)| api_host(url));
    let Some(host) = host else {
        return fallback;
    };
    // Without an `owner/name` remote on that host there is no repository to read.
    let has_repository = remotes.iter().any(|(_, url)| {
        repo_identity::parse_repository(url).is_some_and(|(written, path)| {
            path.split('/').count() == 2
                && api_host(url).map_or(written == host, |found| found == host)
        })
    });
    if has_repository { host } else { fallback }
}

/// Looks a repository up. `Err` carries the detail a person may read.
fn lookup(
    state: &AppState,
    payload: &Value,
    cwd: Option<&str>,
) -> Result<Repository, Option<String>> {
    if payload["provider"] != "github" {
        return Err(None);
    }
    let cwd = cwd.map_or_else(
        || std::env::current_dir().unwrap_or_default(),
        PathBuf::from,
    );
    let fallback = checkout_host(&cwd);
    let written = text(payload, "repository").trim();
    let bare = written
        .len()
        .checked_sub(4)
        .filter(|&at| written.is_char_boundary(at) && written[at..].eq_ignore_ascii_case(".git"))
        .map_or(written, |at| &written[..at]);
    let found = match selector(written, &fallback) {
        Some(found) => found,
        None if !bare.is_empty() && !bare.contains(|c: char| c == '/' || c.is_whitespace()) => {
            Selector {
                owner: viewer_login(state, &fallback).ok_or(None)?,
                host: fallback,
                name: bare.to_string(),
            }
        }
        None => return Err(Some("Repositories are named owner/name.".to_string())),
    };
    let named = format!("{}/{}", found.owner, found.name);
    let path = format!("repos/{}", encoded(&[&found.owner, &found.name]));
    match github_client::rest(state, &found.host, Some(&named), "GET", &path, None) {
        Ok(answer) => answer
            .json()
            .as_ref()
            .and_then(Repository::read)
            .ok_or(None),
        Err(github_client::ApiError::NotFound) => {
            let printable: String = named
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect();
            Err(Some(format!(
                "Repository {printable} was not found. Check the owner and name and try again."
            )))
        }
        Err(_) => Err(None),
    }
}

fn viewer_login(state: &AppState, host: &str) -> Option<String> {
    let answer = github_client::rest(state, host, None, "GET", "user", None).ok()?;
    answer.json()?["login"]
        .as_str()
        .map(str::trim)
        .filter(|login| !login.is_empty())
        .map(str::to_string)
}

fn create(state: &AppState, payload: &Value) -> Option<Repository> {
    let written = text(payload, "repository").trim();
    let found = selector(written, &default_host());
    // An organization's repository is created by the account chosen for it.
    let scope = found.as_ref().map(|found| found.owner.as_str());
    let viewer = match &found {
        Some(found) => {
            let answer =
                github_client::rest(state, &found.host, scope, "GET", "user", None).ok()?;
            Some(answer.json()?["login"].as_str()?.to_string())
        }
        None => None,
    };
    let owner = found.as_ref().map(|f| f.owner.clone()).or(viewer.clone());
    let name = found.as_ref().map_or(written, |f| f.name.as_str());
    let host = found.as_ref().map_or_else(default_host, |f| f.host.clone());
    let is_viewer = viewer
        .as_ref()
        .zip(owner.as_ref())
        .is_some_and(|(viewer, owner)| viewer.eq_ignore_ascii_case(owner));
    let path = match &owner {
        Some(owner) if !is_viewer => format!("orgs/{}/repos", encoded(&[owner])),
        _ => "user/repos".to_string(),
    };
    let body = json!({"name": name, "private": payload["visibility"] == "private"});
    let answer = github_client::rest(state, &host, scope, "POST", &path, Some(&body)).ok()?;
    Repository::read(&answer.json()?)
}

struct GitOutput {
    success: bool,
    stdout: String,
    stderr: String,
}

/// Git as the server's driver runs it: no prompt to hang on, output bounded.
/// Follows a long Git command and can stop it.
pub(crate) struct Watch<'a> {
    /// Told each line Git writes to standard error, bare-CR redraws included.
    /// Without it the command has a deadline.
    pub on_line: Option<&'a dyn Fn(&str)>,
    pub cancel: &'a AtomicBool,
}

fn git(
    cwd: &Path,
    args: &[&str],
    env: &[(&str, &str)],
    timeout: Option<Duration>,
) -> Option<GitOutput> {
    git_until(cwd, args, env, timeout, &AtomicBool::new(false))
}

/// Ends Git, and the helpers it started, once `stop` is set.
fn git_until(
    cwd: &Path,
    args: &[&str],
    env: &[(&str, &str)],
    timeout: Option<Duration>,
    stop: &AtomicBool,
) -> Option<GitOutput> {
    git_watched(cwd, args, env, timeout, stop, None)
}

fn git_watched(
    cwd: &Path,
    args: &[&str],
    env: &[(&str, &str)],
    timeout: Option<Duration>,
    stop: &AtomicBool,
    on_line: Option<&dyn Fn(&str)>,
) -> Option<GitOutput> {
    if stop.load(Ordering::Relaxed) {
        return None;
    }
    let mut command = Command::new("git");
    command
        .args(args)
        .current_dir(cwd)
        .env("LANGUAGE", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    ] {
        command.env_remove(name);
    }
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0800_0000);
    let mut child = command.spawn().ok()?;
    // Git for Windows starts through a launcher, so ending the child is not enough.
    #[cfg(windows)]
    let group = ocean_windows::ProcessGroup::containing(&child);
    let (lines_in, lines) = mpsc::channel::<Vec<u8>>();
    let tap = on_line.map(|_| lines_in.clone());
    drop(lines_in);
    // Read while waiting: a full pipe would stall Git. The end is what matters.
    let drain = |pipe: Option<Box<dyn Read + Send>>, tap: Option<mpsc::Sender<Vec<u8>>>| {
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let mut kept = Vec::new();
            let mut buffer = [0u8; 8192];
            if let Some(mut pipe) = pipe {
                while let Ok(read @ 1..) = pipe.read(&mut buffer) {
                    kept.extend_from_slice(&buffer[..read]);
                    if let Some(tap) = &tap {
                        let _ = tap.send(buffer[..read].to_vec());
                    }
                    if kept.len() > 512 * 1024 {
                        kept.drain(..kept.len() - 256 * 1024);
                    }
                }
            }
            let _ = sender.send(String::from_utf8_lossy(&kept).into_owned());
        });
        receiver
    };
    let stdout = drain(child.stdout.take().map(|p| Box::new(p) as _), None);
    let stderr = drain(child.stderr.take().map(|p| Box::new(p) as _), tap);
    let mut line = Vec::new();
    let mut tell = || {
        let Some(on_line) = on_line else {
            return;
        };
        for bytes in lines.try_iter() {
            for byte in bytes {
                if byte != b'\r' && byte != b'\n' {
                    line.push(byte);
                } else if !line.is_empty() {
                    on_line(&String::from_utf8_lossy(&line));
                    line.clear();
                }
            }
        }
    };
    let deadline = timeout.map(|timeout| Instant::now() + timeout);
    let status = loop {
        tell();
        if let Some(status) = child.try_wait().ok()? {
            break status;
        }
        if stop.load(Ordering::Relaxed) || deadline.is_some_and(|at| Instant::now() >= at) {
            #[cfg(windows)]
            if let Ok(group) = &group {
                let _ = group.terminate();
            }
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    // A helper Git left behind may hold the pipe; its output is not waited for.
    let wait = Duration::from_secs(5);
    Some(GitOutput {
        success: status.success(),
        stdout: stdout.recv_timeout(wait).unwrap_or_default(),
        stderr: stderr.recv_timeout(wait).unwrap_or_default(),
    })
}

#[derive(PartialEq, Eq)]
enum Refusal {
    Authentication,
    HostKey,
    Other,
}

/// Reads only Git's own diagnostic lines, never quoting them.
fn refusal(stderr: &str) -> Refusal {
    let diagnostics: Vec<String> = stderr
        .lines()
        .map(str::to_lowercase)
        .filter(|line| {
            line.starts_with("fatal:")
                || line.starts_with("error:")
                || line.trim_start().starts_with("! ")
                || (!line.starts_with("remote:")
                    && (line.contains("permission denied (publickey")
                        || line.contains("permission denied (password")
                        || line.contains("permission denied (keyboard-interactive")
                        || line.contains("permission denied, please try again")
                        || line.contains("host key verification failed")))
        })
        .collect();
    let says = |part: &str| diagnostics.iter().any(|line| line.contains(part));
    if says("authentication failed")
        || says("could not read username")
        || says("could not read password")
        || says("permission denied (")
        || says("permission denied, please try again")
    {
        Refusal::Authentication
    } else if says("host key verification failed") {
        Refusal::HostKey
    } else {
        Refusal::Other
    }
}

/// Removes logins and tokens a remote address can carry from text shown to people.
fn redact_text(line: &str) -> String {
    let mut line = line.to_string();
    for (pattern, replacement) in [
        (
            regex!(r#"(?i)'([a-z][a-z0-9+.-]*://[^\s?]*)\?.*'([\s:]|$)"#),
            "'$1'$2",
        ),
        (
            regex!(r#"(?i)"([a-z][a-z0-9+.-]*://[^\s?]*)\?.*"([\s:]|$)"#),
            "\"$1\"$2",
        ),
        (regex!(r"(?i)\b([a-z][a-z0-9+.-]*://[^\s?]*)\?[^\s]*"), "$1"),
        (regex!(r"(?i)\b([a-z][a-z0-9+.-]*://)[^\s/?#]+@"), "$1"),
    ] {
        if let Some(pattern) = pattern {
            line = pattern.replace_all(&line, replacement).into_owned();
        }
    }
    line
}

fn redact_url(raw: &str) -> String {
    match Url::parse(raw) {
        Ok(mut url)
            if !url.username().is_empty() || url.password().is_some() || url.query().is_some() =>
        {
            let _ = url.set_username("");
            let _ = url.set_password(None);
            url.set_query(None);
            url.to_string()
        }
        _ => raw.to_string(),
    }
}

struct CloneUrl {
    ssh: bool,
    host: String,
    path: String,
    custom_port: bool,
    scp: bool,
}

fn clone_url(url: &str) -> Option<CloneUrl> {
    let url = url.trim();
    if regex!(r"^[A-Za-z]:[\\/]").is_some_and(|r| r.is_match(url)) {
        return None;
    }
    let parts = |found: regex_lite::Captures<'_>, ssh: bool, scp: bool| CloneUrl {
        ssh,
        host: found[1].to_string(),
        custom_port: !scp && found.get(2).is_some(),
        path: found
            .get(if scp { 2 } else { 3 })
            .map_or_else(String::new, |p| p.as_str().to_string()),
        scp,
    };
    if let Some(found) = regex!(r"^ssh://(?:[^/\s]*@)?(\[[^\]@/\s]+\]|[^@:/\s]+)(:\d+)?/(.+)$")
        .and_then(|r| r.captures(url))
    {
        return Some(parts(found, true, false));
    }
    if let Some(found) = regex!(r"^https?://(?:[^/\s]*@)?(\[[^\]@/\s]+\]|[^@:/\s]+)(:\d+)?/(.+)$")
        .and_then(|r| r.captures(url))
    {
        return Some(parts(found, false, false));
    }
    let found = regex!(r"^(?:[^@/\s]+@)?(\[[^\]@/\s]+\]|[^:/\s\[\]]+):(.+)$")?.captures(url)?;
    (!found[2].starts_with("//")).then(|| parts(found, true, true))
}

/// The same repository over the other protocol, when that is safe to build.
fn other_protocol(url: &str, ssh: bool) -> Option<String> {
    let parsed = clone_url(url)?;
    if parsed.ssh == ssh {
        return Some(url.trim().to_string());
    }
    if parsed.custom_port || (parsed.scp && parsed.path.starts_with('/')) {
        return None;
    }
    if !parsed.ssh && url.contains(['?', '#']) {
        return None;
    }
    // Azure and Bitbucket serve each protocol from another host; only GitHub
    // is supported, so no address is guessed for them.
    let host = parsed.host.to_lowercase();
    if host.ends_with("azure.com")
        || host.ends_with("visualstudio.com")
        || host.ends_with("bitbucket.org")
    {
        return None;
    }
    let decoded = percent_encoding::percent_decode_str(&parsed.path)
        .decode_utf8()
        .ok()?;
    if ssh {
        return Some(format!("git@{}:{decoded}", parsed.host));
    }
    let path = if parsed.scp {
        parsed
            .path
            .split('/')
            .map(|s| utf8_percent_encode(s, COMPONENT).to_string())
            .collect::<Vec<_>>()
            .join("/")
    } else {
        parsed
            .path
            .replace('#', "%23")
            .replace('?', "%3F")
            .replace(' ', "%20")
    };
    Some(format!("https://{}/{path}", parsed.host))
}

fn home() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
}

/// The folder to clone into: empty, or not there yet.
fn destination(written: &str) -> Result<PathBuf, Value> {
    let fail = |detail| repo_error("unknown", "cloneRepository", detail);
    let written = written.trim();
    if written.is_empty() {
        return Err(fail("Choose a destination path before cloning."));
    }
    let expanded = match written.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with(['/', '\\']) => home().map_or_else(
            || PathBuf::from(written),
            |home| home.join(rest.trim_start_matches(['/', '\\'])),
        ),
        _ => PathBuf::from(written),
    };
    let path = std::path::absolute(&expanded).map_err(|_| fail(GENERIC))?;
    // `path.resolve` drops a trailing separator.
    let path: PathBuf = path.components().collect();
    if path.exists() {
        let mut entries = std::fs::read_dir(&path)
            .map_err(|_| fail("Destination path already exists and is not a directory."))?;
        if entries.next().is_some() {
            return Err(fail("Destination path already exists and is not empty."));
        }
    } else if let Some(parent) = path.parent()
        && !parent.exists()
    {
        std::fs::create_dir_all(parent).map_err(|_| fail(GENERIC))?;
    }
    Ok(path)
}

struct CloneFailure {
    detail: String,
    refusal: Refusal,
}

fn run_clone(
    path: &Path,
    url: &str,
    env: &[(&str, &str)],
    watch: &Watch<'_>,
) -> Result<(), CloneFailure> {
    let failure = |detail: String, refusal| CloneFailure { detail, refusal };
    let generic = || "The repository could not be cloned.".to_string();
    // Git reads an `@` in a pathless address's query as a login and echoes what follows.
    let url = match regex!(r"(?i)^([a-z][a-z0-9+.-]*://[^/?#]+)\?").and_then(|r| r.captures(url)) {
        Some(found) => format!("{}/?{}", &found[1], &url[found[0].len()..]),
        None => url.to_string(),
    };
    let (Some(parent), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str()))
    else {
        return Err(failure(generic(), Refusal::Other));
    };
    let started = Instant::now();
    // A followed clone shows progress and can be cancelled, so it has no deadline.
    let output = git_watched(
        parent,
        &["clone", "--progress", "--", &url, name],
        env,
        watch.on_line.is_none().then_some(CLONE_TIMEOUT),
        watch.cancel,
        watch.on_line,
    );
    let Some(output) = output else {
        let detail = if started.elapsed() >= CLONE_TIMEOUT {
            "The clone timed out after 2m.".to_string()
        } else {
            generic()
        };
        return Err(failure(detail, Refusal::Other));
    };
    if output.success {
        return Ok(());
    }
    let mut tail: Vec<String> = output
        .stderr
        .split(['\r', '\n'])
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("Cloning into"))
        .filter(|line| {
            !regex!(r"^(remote: (Enumerating|Counting|Compressing) objects|Receiving objects|Resolving deltas|Updating files|Checking out files|Filtering content)")
                .is_some_and(|r| r.is_match(line))
        })
        .map(redact_text)
        .collect();
    tail.drain(..tail.len().saturating_sub(4));
    let detail = if tail.is_empty() {
        generic()
    } else {
        tail.join(" ")
    };
    Err(failure(detail, refusal(&output.stderr)))
}

/// A clone whose folder and address are settled.
pub(crate) struct Prepared {
    pub path: PathBuf,
    /// What Git is given; may carry credentials and never leaves the server.
    clone_url: String,
    protocol: Option<String>,
    repository: Option<Repository>,
    kind: String,
}

impl Prepared {
    pub(crate) fn remote_url(&self) -> String {
        redact_url(&self.clone_url)
    }

    pub(crate) fn repository(&self) -> Value {
        self.repository
            .as_ref()
            .map_or(Value::Null, Repository::info)
    }
}

pub(crate) fn prepare_clone(state: &AppState, payload: &Value) -> Result<Prepared, Value> {
    let provider = payload["provider"].as_str();
    let kind = provider.unwrap_or("unknown");
    let error = |detail: &str| repo_error(kind, "cloneRepository", detail);
    let path = destination(text(payload, "destinationPath"))?;
    let protocol = payload["protocol"].as_str();
    let mut repository = None;
    let mut remote_url = payload["remoteUrl"].as_str().map(|u| u.trim().to_string());
    if provider.is_some() && !text(payload, "repository").is_empty() {
        concrete(kind, "lookupRepository")?;
        let parent = path.parent().and_then(Path::to_str);
        let found = lookup(state, payload, parent)
            .map_err(|detail| error(detail.as_deref().unwrap_or(GENERIC)))?;
        remote_url = Some(found.remote_url(protocol).to_string());
        repository = Some(found);
    }
    let Some(url) = remote_url.filter(|url| !url.is_empty()) else {
        return Err(error(
            "Enter a repository path or clone URL before cloning.",
        ));
    };
    Ok(Prepared {
        path,
        clone_url: url,
        protocol: protocol.map(str::to_string),
        repository,
        kind: kind.to_string(),
    })
}

/// Clones, trying the other protocol when the first is refused, and returns
/// the address that worked.
pub(crate) fn clone_prepared(prepared: &Prepared, watch: &Watch<'_>) -> Result<String, Value> {
    let Prepared {
        path,
        clone_url: url,
        repository,
        ..
    } = prepared;
    let protocol = prepared.protocol.as_deref();
    let error = |detail: &str| repo_error(&prepared.kind, "cloneRepository", detail);
    let parsed = clone_url(url);
    let fallback = match &parsed {
        Some(parsed) if parsed.ssh && protocol != Some("ssh") => match repository {
            Some(found) if found.ssh_url == *url => Some(found.url.clone()),
            _ => other_protocol(url, false),
        },
        Some(parsed)
            if !parsed.ssh
                && protocol != Some("https")
                && url.to_lowercase().starts_with("https://")
                && redact_url(url) == *url
                && repo_identity::remote_host(url)
                    .is_some_and(|(_, name)| repo_identity::is_github_name(&name)) =>
        {
            other_protocol(url, true)
        }
        _ => None,
    }
    .filter(|other| other != url);
    let used = match run_clone(path, url, CLONE_ENV, watch) {
        Ok(()) => redact_url(url),
        Err(first) => {
            let ssh_first = parsed.is_some_and(|p| p.ssh);
            let retry = if ssh_first {
                first.refusal != Refusal::Other
            } else {
                first.refusal == Refusal::Authentication
            };
            let Some(other) = fallback.filter(|_| retry) else {
                return Err(error(&first.detail));
            };
            let env = if ssh_first {
                CLONE_ENV
            } else {
                SSH_FALLBACK_ENV
            };
            run_clone(path, &other, env, watch).map_err(|second| {
                let detail = if ssh_first {
                    format!(
                        "{} Cloning over HTTPS instead also failed: {}",
                        first.detail, second.detail
                    )
                } else {
                    let sentence = |text: &str| {
                        if text.ends_with(['.', '!', '?']) {
                            text.to_string()
                        } else {
                            format!("{text}.")
                        }
                    };
                    format!(
                        "{} Cloning over SSH instead also failed: {} Run `gh auth setup-git` on the server or add an SSH key to your GitHub account, then retry.",
                        sentence(&first.detail),
                        sentence(&second.detail)
                    )
                };
                error(&detail)
            })?;
            redact_url(&other)
        }
    };
    Ok(used)
}

/// `stop` is set once nobody waits for the clone.
pub(crate) fn clone_repository(
    state: &AppState,
    payload: &Value,
    stop: &AtomicBool,
) -> Result<Value, Value> {
    let prepared = prepare_clone(state, payload)?;
    let watch = Watch {
        on_line: None,
        cancel: stop,
    };
    let used = clone_prepared(&prepared, &watch)?;
    Ok(json!({
        "cwd": prepared.path.to_string_lossy(),
        "remoteUrl": used,
        "repository": prepared.repository(),
    }))
}

/// Adds the remote, or returns the one that already names the repository.
fn ensure_remote(cwd: &Path, preferred: &str, url: &str) -> Option<String> {
    let preferred = regex!(r"[^A-Za-z0-9._-]+")?
        .replace_all(preferred.trim(), "-")
        .trim_matches('-')
        .to_string();
    let preferred = if preferred.is_empty() {
        "fork".to_string()
    } else {
        preferred
    };
    let key = |url: &str| {
        repo_identity::parse_repository(url)
            .map_or_else(|| url.to_lowercase(), |(h, p)| format!("{h}/{p}"))
    };
    let listing = git(cwd, &["remote", "-v"], &[], Some(GIT_TIMEOUT)).filter(|o| o.success)?;
    let remotes: Vec<(&str, &str)> = listing
        .stdout
        .lines()
        .filter_map(|line| {
            let found =
                regex!(r"^([^\t]+)\t(.+) \((fetch|push)\)(?:\s+\[[^\]]+\])?$")?.captures(line)?;
            (&found[3] == "fetch")
                .then(|| Some((found.get(1)?.as_str(), found.get(2)?.as_str())))?
        })
        .collect();
    if let Some((name, _)) = remotes.iter().find(|(_, found)| key(found) == key(url)) {
        return Some((*name).to_string());
    }
    let mut name = preferred.clone();
    let mut suffix = 1;
    while remotes.iter().any(|(existing, _)| *existing == name) {
        name = format!("{preferred}-{suffix}");
        suffix += 1;
    }
    git(
        cwd,
        &["remote", "add", "--", &name, url],
        &[],
        Some(GIT_TIMEOUT),
    )
    .filter(|o| o.success)?;
    Some(name)
}

fn current_branch(cwd: &Path) -> Option<String> {
    git(
        cwd,
        &["symbolic-ref", "--quiet", "--short", "HEAD"],
        &[],
        Some(GIT_TIMEOUT),
    )
    .filter(|o| o.success)
    .map(|o| o.stdout.trim().to_string())
    .filter(|branch| !branch.is_empty())
}

/// Pushes the checked out branch and records it as the branch's upstream.
fn push(cwd: &Path, branch: &str, remote: &str) -> Result<(), Refusal> {
    let publish = branch.strip_prefix(&format!("{remote}/")).unwrap_or(branch);
    let refspec = format!("refs/heads/{branch}:refs/heads/{publish}");
    let pushed = git(cwd, &["push", "--", remote, &refspec], &[], None).ok_or(Refusal::Other)?;
    if !pushed.success {
        return Err(refusal(&pushed.stderr));
    }
    // The push landed, so a failure to record it is not one to report.
    let set = |key: String, value: &str| {
        let _ = git(cwd, &["config", &key, value], &[], Some(GIT_TIMEOUT));
    };
    set(
        format!("branch.{branch}.merge"),
        &format!("refs/heads/{publish}"),
    );
    set(format!("branch.{branch}.remote"), remote);
    let rebase = git(
        cwd,
        &["config", "--get", "branch.autoSetupRebase"],
        &[],
        Some(GIT_TIMEOUT),
    );
    if rebase.is_some_and(|o| matches!(o.stdout.trim(), "always" | "remote")) {
        set(format!("branch.{branch}.rebase"), "true");
    }
    Ok(())
}

fn publish(state: &Arc<AppState>, payload: &Value) -> Result<Value, Value> {
    let provider = text(payload, "provider");
    concrete(provider, "publishRepository")?;
    let error = |detail: &str| repo_error(provider, "publishRepository", detail);
    if provider != "github" {
        return Err(error(GENERIC));
    }
    let cwd = PathBuf::from(text(payload, "cwd"));
    let repository = create(state, payload).ok_or_else(|| error(GENERIC))?;
    let protocol = payload["protocol"].as_str();
    let url = repository.remote_url(protocol).to_string();
    let preferred = payload["remoteName"]
        .as_str()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .unwrap_or("origin");
    let remote = ensure_remote(&cwd, preferred, &url).ok_or_else(|| error(GENERIC))?;
    let result = |branch: &str, url: &str, status: &str| {
        json!({"repository": repository.info(), "remoteName": remote, "remoteUrl": url,
               "branch": branch, "status": status})
    };
    // Status watchers see the new remote whether or not the push lands.
    let done = |value| {
        crate::git::refresh_after_checkout(state, text(payload, "cwd"));
        value
    };
    let has_commits = git(
        &cwd,
        &["rev-parse", "--verify", "HEAD"],
        &[],
        Some(GIT_TIMEOUT),
    )
    .is_some_and(|o| o.success);
    let branch = current_branch(&cwd);
    if !has_commits {
        let branch = branch.unwrap_or_else(|| "main".to_string());
        return done(Ok(result(&branch, &url, "remote_added")));
    }
    let failed = |url: &str, reason: &Refusal| {
        let created = format!(
            "Created {} and added it as remote \"{remote}\", but the push failed",
            repository.name_with_owner
        );
        let switch = format!("git remote set-url {remote} {}", repository.url);
        let detail = match reason {
            Refusal::Authentication if url == repository.ssh_url => format!(
                "{created} because SSH authentication was rejected. Add an SSH key to your account, or switch the remote to HTTPS with \"{switch}\", then push again."
            ),
            Refusal::Authentication => format!(
                "{created} because Git could not authenticate. Check your Git credentials, then push again."
            ),
            Refusal::HostKey => format!(
                "{created} because the host's SSH key is not trusted yet. Verify it by connecting once with ssh, or switch the remote to HTTPS with \"{switch}\", then push again."
            ),
            Refusal::Other => format!("{created}. Fix the problem, then push again."),
        };
        error(&detail)
    };
    let Some(branch) = branch else {
        return done(Err(failed(&url, &Refusal::Other)));
    };
    let pushed = match push(&cwd, &branch, &remote) {
        Ok(()) => Ok(url.clone()),
        Err(reason) => {
            // An SSH remote that is refused would fail every later push too.
            let switch = protocol != Some("ssh")
                && url == repository.ssh_url
                && reason != Refusal::Other
                && git(
                    &cwd,
                    &["remote", "set-url", &remote, &repository.url],
                    &[],
                    Some(GIT_TIMEOUT),
                )
                .is_some_and(|o| o.success);
            if switch {
                push(&cwd, &branch, &remote)
                    .map(|()| repository.url.clone())
                    .map_err(|reason| failed(&repository.url, &reason))
            } else {
                Err(failed(&url, &reason))
            }
        }
    };
    done(pushed.map(|url| result(&branch, &url, "pushed")))
}
