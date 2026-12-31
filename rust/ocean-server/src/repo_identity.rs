//! Which repository a folder belongs to, as
//! `apps/server/src/project/RepositoryIdentityResolver.ts` answers it. A fork's
//! `upstream` remote outranks `origin`.

use std::{
    collections::HashMap,
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Condvar, LazyLock, Mutex, OnceLock, PoisonError},
    time::{Duration, Instant, UNIX_EPOCH},
};

use crate::{github_client, state::AppState};

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use regex_lite::Regex;
use serde_json::{Value, json};
use url::Url;

const REMOTE_CONFIG_PATTERN: &str = r"^(remote\..*\.(url|gh-resolved)|include(if\..*)?\.path)$";
const SSH_TIMEOUT: Duration = Duration::from_secs(5);
const GIT_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_OUTPUT: u64 = 8 * 1024 * 1024;
const FOUND_FOR: Duration = Duration::from_secs(15 * 60);
const MISSING_FOR: Duration = Duration::from_secs(60);
const FAILURE_BASE_TTL: Duration = Duration::from_secs(5);
const FAILURE_MAX_TTL: Duration = Duration::from_secs(15 * 60);
const GIT_CHECKS_PER_FOLDER: usize = 5;
const CACHE_CAPACITY: usize = 512;
/// Pull request reads resolve every project at once, and what they fill
/// together expires together; uncapped that starts hundreds of processes.
const PROCESSES: usize = 4;
static RUNNING: (Mutex<usize>, Condvar) = (Mutex::new(0), Condvar::new());
/// A check stuck on a dead drive must not start beside its own stuck process.
static FOLDER_LOCKS: LazyLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> =
    LazyLock::new(Default::default);
static FAILURE_STREAKS: LazyLock<Mutex<HashMap<String, u32>>> = LazyLock::new(Default::default);

fn folder_lock(key: &str) -> Arc<Mutex<()>> {
    let mut map = FOLDER_LOCKS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(lock) = map.get(key) {
        return Arc::clone(lock);
    }
    if map.len() >= CACHE_CAPACITY * GIT_CHECKS_PER_FOLDER {
        map.clear();
    }
    let lock = Arc::new(Mutex::new(()));
    map.insert(key.to_string(), Arc::clone(&lock));
    lock
}

fn failure_ttl(streak: u32) -> Duration {
    let factor = 1_u32.checked_shl(streak.min(31)).unwrap_or(u32::MAX);
    FAILURE_BASE_TTL.saturating_mul(factor).min(FAILURE_MAX_TTL)
}

fn record_failure(key: &str) -> Duration {
    let mut streaks = FAILURE_STREAKS
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if streaks.len() >= CACHE_CAPACITY * 2 && !streaks.contains_key(key) {
        streaks.clear();
    }
    let streak = streaks.entry(key.to_string()).or_insert(0);
    let ttl = failure_ttl(*streak);
    *streak = streak.saturating_add(1);
    ttl
}

fn reset_failure(key: &str) {
    FAILURE_STREAKS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(key);
}

/// What was last found under each key, and when. Whoever finds a key stale
/// holds it while looking again, so others wait for the one answer.
struct Cache<K, V>(Mutex<(u64, Slots<K, V>)>);
type Slot<V> = Arc<Mutex<Option<(Instant, V)>>>;
type Slots<K, V> = HashMap<K, (u64, Slot<V>)>;

impl<K: Clone + Eq + std::hash::Hash, V> Cache<K, V> {
    fn new() -> Self {
        Self(Mutex::new((0, HashMap::new())))
    }

    fn slot(&self, key: &K) -> Slot<V> {
        let mut held = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let (made, slots) = &mut *held;
        if let Some((_, slot)) = slots.get(key) {
            return slot.clone();
        }
        if slots.len() >= CACHE_CAPACITY
            && let Some(oldest) = slots
                .iter()
                .min_by_key(|(_, (at, _))| *at)
                .map(|(key, _)| key.clone())
        {
            slots.remove(&oldest);
        }
        *made += 1;
        let slot = Slot::<V>::default();
        slots.insert(key.clone(), (*made, slot.clone()));
        slot
    }

    fn remove(&self, key: &K) -> Option<Slot<V>> {
        let mut held = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        held.1.remove(key).map(|(_, slot)| slot)
    }
}

/// The repository holding a folder.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Root {
    path: String,
    bare: bool,
}

enum Known {
    Repository {
        identity: Box<Identity>,
        /// Whether a sign-in claims its host, once someone has asked.
        claimed: Option<bool>,
    },
    /// No usable remote. With a stamp of the config files that said so, the
    /// answer lasts until one of them changes.
    Unresolved(Option<String>),
}

static ROOTS: LazyLock<Cache<String, Option<Root>>> = LazyLock::new(Cache::new);
static IDENTITIES: LazyLock<Cache<Root, Known>> = LazyLock::new(Cache::new);
/// A project's identity as clients were last told it.
static WIRE: LazyLock<Cache<String, Option<Value>>> = LazyLock::new(Cache::new);
/// What `encodeURIComponent` leaves alone.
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    /// `host/path`, lower case.
    pub canonical_key: String,
    pub remote_name: String,
    pub remote_url: String,
    pub display_name: Option<String>,
    pub github: bool,
    origin_url: Option<String>,
    /// What `origin` is keyed as, when there is one.
    origin_key: Option<String>,
    root: String,
}

impl Identity {
    pub fn host(&self) -> &str {
        self.canonical_key.split('/').next().unwrap_or_default()
    }

    /// The repository `origin` names when it is another one on the same
    /// server, as for a fork whose parent is `upstream`.
    pub fn fork_origin(&self) -> Option<String> {
        let origin = self.origin_url.as_deref()?;
        let key = self.origin_key.as_deref()?;
        let (host, _) = key.split_once('/')?;
        if key == self.canonical_key || host != self.host() {
            return None;
        }
        // A web address on another scheme or port is another server.
        let web = |url: &str| {
            Url::parse(url)
                .ok()
                .filter(|url| matches!(url.scheme(), "http" | "https"))
        };
        if let Some(origin) = web(origin) {
            let same = match web(&self.remote_url) {
                Some(primary) => origin.origin() == primary.origin(),
                None => origin.host_str() == Some(self.host()),
            };
            if !same {
                return None;
            }
        }
        Some(repository_path(key, origin)).filter(|path| !path.is_empty())
    }
}

/// The identity of the repository holding `cwd`, if it has a usable remote.
pub fn resolve(state: &AppState, cwd: &str) -> Option<Identity> {
    resolve_with(cwd, Some(&|host| github_client::signed_in(state, host)))
}

/// Looks again the next time `cwd` is asked about, as after its remotes changed.
pub fn refresh(cwd: &str) {
    let forget = |root: Option<Root>| {
        if let Some(root) = root {
            IDENTITIES.remove(&root);
        }
    };
    forget(ROOTS.remove(&cwd.to_string()).and_then(|slot| {
        let held = slot.lock().unwrap_or_else(PoisonError::into_inner);
        held.as_ref().and_then(|(_, root)| root.clone())
    }));
    forget(root_of(cwd));
    forget_wire(cwd);
}

/// Tells clients about `cwd` anew, as after its project changed.
pub fn forget_wire(cwd: &str) {
    WIRE.remove(&cwd.to_string());
}

/// `resolve`, told which unfamiliar hosts have a GitHub sign-in.
fn resolve_with(cwd: &str, signed_in: Option<&dyn Fn(&str) -> bool>) -> Option<Identity> {
    let root = root_of(cwd)?;
    let slot = IDENTITIES.slot(&root);
    let mut held = slot.lock().unwrap_or_else(PoisonError::into_inner);
    let current = match held.as_ref() {
        Some((at, Known::Repository { .. })) => at.elapsed() < FOUND_FOR,
        Some((at, Known::Unresolved(None))) => at.elapsed() < MISSING_FOR,
        Some((at, Known::Unresolved(Some(stamp)))) => {
            at.elapsed() < FOUND_FOR && config_stamp(&root).as_deref() == Some(stamp.as_str())
        }
        None => false,
    };
    if !current {
        // Stamped before Git reads the files, so a write in between is seen.
        let stamp = config_stamp(&root);
        *held = read_identity(&root, stamp)
            .ok()
            .map(|known| (Instant::now(), known));
    }
    match held.as_mut() {
        Some((_, Known::Repository { identity, claimed })) => {
            let mut identity = identity.as_ref().clone();
            // An unfamiliar host is GitHub Enterprise when there is a sign-in.
            if !identity.github
                && other_forge(&identity.remote_url).is_none()
                && let Some(signed_in) = signed_in
            {
                identity.github = *claimed.get_or_insert_with(|| signed_in(identity.host()));
            }
            Some(identity)
        }
        _ => None,
    }
}

/// The repository holding `cwd`, remembered. Git not answering is not.
fn root_of(cwd: &str) -> Option<Root> {
    if cwd.is_empty() {
        return None;
    }
    let slot = ROOTS.slot(&cwd.to_string());
    let mut held = slot.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((at, root)) = held.as_ref() {
        let lasts = if root.is_some() {
            FOUND_FOR
        } else {
            let streak = FAILURE_STREAKS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(cwd)
                .copied()
                .unwrap_or(0);
            if streak > 0 {
                failure_ttl(streak - 1)
            } else {
                MISSING_FOR
            }
        };
        if at.elapsed() < lasts {
            return root.clone();
        }
    }
    let found = find_root(Path::new(cwd));
    match &found {
        Ok(Some(_)) => reset_failure(cwd),
        Ok(None) | Err(_) => {
            let _ = record_failure(cwd);
        }
    }
    *held = found
        .as_ref()
        .ok()
        .map(|root| (Instant::now(), root.clone()));
    found.ok().flatten()
}

fn find_root(folder: &Path) -> Result<Option<Root>, Unanswered> {
    // `git -C` cannot enter a missing folder or a file.
    let missing = match fs::metadata(folder) {
        Ok(found) => !found.is_dir(),
        Err(error) => error.kind() == io::ErrorKind::NotFound,
    };
    if missing {
        return Ok(None);
    }
    if let Some(output) = git(folder, &["rev-parse", "--show-toplevel"])? {
        let path = output.strip_suffix('\n').unwrap_or(&output);
        return Ok((!path.is_empty()).then(|| Root {
            path: path.to_string(),
            bare: false,
        }));
    }
    // A bare repository has no working tree to name it by.
    bare_directory(folder)
}

/// Reads the remotes of a repository; `stamp` is what its config files were.
fn read_identity(root: &Root, stamp: Option<String>) -> Result<Known, Unanswered> {
    let folder = Path::new(&root.path);
    let in_root = |args: &[&str]| {
        let selector: &[&str] = if root.bare { &["--git-dir=."] } else { &[] };
        answered(folder, &[selector, args].concat())
    };
    let (success, listing) = in_root(&["remote", "-v"])?;
    if success != Some(0) {
        return Ok(Known::Unresolved(None));
    }
    // Exits 1 when no key matches.
    let (matched, config) = in_root(&["config", "--get-regexp", REMOTE_CONFIG_PATTERN])
        .unwrap_or((None, String::new()));
    let config = if matched == Some(0) {
        config
    } else {
        String::new()
    };
    let remotes = fetch_urls(&listing, &configured_urls(&config));
    let Some((remote_name, remote_url)) = primary_remote(&remotes, &config) else {
        // A stamp cannot see a file an include pulls in.
        let covered = matches!(matched, Some(0 | 1))
            && !config.lines().any(|line| {
                regex!(r"^include(?:if\..*)?\.path(?: |$)").is_some_and(|r| r.is_match(line))
            });
        return Ok(Known::Unresolved(stamp.filter(|_| covered)));
    };
    let key_url = ssh_resolved(&remote_url);
    let canonical_key = normalize_url(&key_url);
    let display_name = Some(repository_path(&canonical_key, &remote_url)).filter(|p| !p.is_empty());
    let github = remote_host(&remote_url).is_some_and(|(_, name)| is_github_name(&name));
    let origin_url = remotes
        .iter()
        .find(|(name, _)| name == "origin")
        .map(|(_, url)| url.clone());
    let origin_key = origin_url.as_ref().map(|origin| {
        if *origin == remote_url {
            canonical_key.clone()
        } else {
            normalize_url(&ssh_resolved(origin))
        }
    });
    Ok(Known::Repository {
        identity: Box::new(Identity {
            canonical_key,
            remote_name,
            remote_url,
            display_name,
            github,
            origin_url,
            origin_key,
            root: root.path.clone(),
        }),
        claimed: None,
    })
}

/// A file's kind, time, size and identity: Git replaces a config file on every
/// write, sometimes within one tick of the filesystem's clock.
fn file_stamp(path: &Path) -> Option<String> {
    let found = match fs::metadata(path) {
        Ok(found) => found,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Some("missing".to_string());
        }
        Err(_) => return None,
    };
    let kind = if found.is_dir() { "Directory" } else { "File" };
    let written = found.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    Some(format!(
        "{kind}:{}:{}:{}",
        written.as_nanos(),
        found.len(),
        file_identity(path)
    ))
}

#[cfg(windows)]
fn file_identity(path: &Path) -> u64 {
    winapi_util::Handle::from_path_any(path)
        .and_then(winapi_util::file::information)
        .map_or(0, |information| information.file_index())
}

#[cfg(unix)]
fn file_identity(path: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(path).map_or(0, |found| found.ino())
}

/// The global and system config files, which can give every repository a
/// remote. Git names them whether or not they exist.
fn shared_config_files() -> Option<&'static [PathBuf]> {
    static FILES: OnceLock<Option<Vec<PathBuf>>> = OnceLock::new();
    let files = FILES.get_or_init(|| {
        let mut files = Vec::new();
        for name in ["GIT_CONFIG_GLOBAL", "GIT_CONFIG_SYSTEM"] {
            let (code, output) = answered(Path::new("."), &["var", name]).ok()?;
            // Exits 1 when the source is turned off.
            if !matches!(code, Some(0 | 1)) {
                return None;
            }
            files.extend(
                output
                    .lines()
                    .filter(|line| !line.is_empty())
                    .map(PathBuf::from),
            );
        }
        // Git reads a relative path from each repository it runs in.
        files.iter().all(|file| file.is_absolute()).then_some(files)
    });
    files.as_deref()
}

/// What the config files of a repository were; none when that cannot be told.
fn config_stamp(root: &Root) -> Option<String> {
    let directory = if root.bare {
        PathBuf::from(&root.path)
    } else {
        Path::new(&root.path).join(".git")
    };
    let config = file_stamp(&directory.join("config")).filter(|s| s.starts_with("File:"))?;
    let mut stamps = vec![config, file_stamp(&directory.join("config.worktree"))?];
    for file in shared_config_files()? {
        stamps.push(file_stamp(file)?);
    }
    Some(stamps.join("|"))
}

/// A project's `repositoryIdentity` on the wire, remembered as Node remembers
/// it. A remote off the three public hosts is not keyed yet, so it gets none
/// rather than one Node might spell differently.
pub fn wire(cwd: &str) -> Option<Value> {
    let slot = WIRE.slot(&cwd.to_string());
    let mut held = slot.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((at, found)) = held.as_ref() {
        let lasts = if found.is_some() {
            FOUND_FOR
        } else {
            MISSING_FOR
        };
        if at.elapsed() < lasts {
            return found.clone();
        }
    }
    // Only the public hosts are named on the wire, so no sign-in is asked for.
    let found = resolve_with(cwd, None).and_then(|identity| identity.to_wire());
    *held = Some((Instant::now(), found.clone()));
    found
}

impl Identity {
    fn to_wire(&self) -> Option<Value> {
        let provider = match self.host() {
            "github.com" => "github",
            "gitlab.com" => "gitlab",
            "bitbucket.org" => "bitbucket",
            _ => return None,
        };
        let mut identity = json!({
            "canonicalKey": self.canonical_key,
            "locator": {
                "source": "git-remote",
                "remoteName": self.remote_name,
                "remoteUrl": self.remote_url,
            },
            "rootPath": self.root,
            "provider": provider,
        });
        if let Some(path) = &self.display_name {
            identity["displayName"] = json!(path);
            let mut segments = path.split('/').filter(|part| !part.is_empty());
            if let Some(owner) = segments.next() {
                identity["owner"] = json!(owner);
                identity["name"] = json!(segments.next_back().unwrap_or(owner));
            }
        }
        if let Some((origin, key)) = self.origin_url.as_ref().zip(self.origin_key.as_ref())
            && *key != self.canonical_key
        {
            let path = repository_path(key, origin);
            let mut value = json!({"canonicalKey": key, "remoteUrl": origin});
            if !path.is_empty() {
                value["displayName"] = json!(path);
            }
            identity["origin"] = value;
        }
        Some(identity)
    }
}

/// The kind of a recognized code host that is not GitHub.
pub fn other_forge(url: &str) -> Option<&'static str> {
    let (_, name) = remote_host(url)?;
    Some(match name.as_str() {
        "gitlab.com" => "gitlab",
        "bitbucket.org" => "bitbucket",
        "dev.azure.com" | "ssh.dev.azure.com" => "azure-devops",
        "codeberg.org" => "forgejo",
        name if name.ends_with(".visualstudio.com") => "azure-devops",
        name if name.split('.').any(|part| part == "gitlab") => "gitlab",
        _ => return None,
    })
}

/// The folder itself when it is a bare repository.
fn bare_directory(folder: &Path) -> Result<Option<Root>, Unanswered> {
    for (git_dir, entry) in [(".", "HEAD"), (".git", ".git")] {
        if fs::symlink_metadata(folder.join(entry)).is_err() {
            continue;
        }
        let selector = format!("--git-dir={git_dir}");
        let args = [
            selector.as_str(),
            "rev-parse",
            "--is-bare-repository",
            "--absolute-git-dir",
        ];
        let Some(output) = git(folder, &args)? else {
            continue;
        };
        // A checkout's `.git` holds remotes but is not a project root.
        return Ok(output.split_once('\n').and_then(|(bare, path)| {
            let path = path.strip_suffix('\n').unwrap_or(path);
            (bare == "true" && !path.is_empty()).then(|| Root {
                path: path.to_string(),
                bare: true,
            })
        }));
    }
    Ok(None)
}

/// Git did not answer, so the repository is unknown rather than missing.
struct Unanswered;

/// The exit code and output of `git -C <cwd>`.
fn answered(cwd: &Path, args: &[&str]) -> Result<(Option<i32>, String), Unanswered> {
    let cwd_text = cwd.to_string_lossy();
    let full_args = [&["-C", cwd_text.as_ref()], args].concat();
    let lock = folder_lock(&full_args.join("\0"));
    let _folder_guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
    let _place = Place::take();
    let output = ocean_git::run_process_git_with_options(
        "repository identity",
        cwd,
        &full_args,
        ocean_git::ProcessGitOptions {
            envs: &[],
            timeout: Some(GIT_TIMEOUT),
            max_output_bytes: MAX_OUTPUT as usize,
            cut_at_limit: true,
            discard_stderr: true,
            cancel: None,
            on_line: None,
        },
    )
    .map_err(|_| Unanswered)?;
    Ok((Some(output.code), output.stdout_lossy()))
}

/// What `git -C <cwd>` printed, or none where it refused.
fn git(cwd: &Path, args: &[&str]) -> Result<Option<String>, Unanswered> {
    let (code, output) = answered(cwd, args)?;
    Ok((code == Some(0)).then_some(output))
}

/// One of the few process places, given back when dropped.
struct Place;

impl Place {
    fn take() -> Self {
        let (running, freed) = &RUNNING;
        let mut running = running.lock().unwrap_or_else(PoisonError::into_inner);
        while *running >= PROCESSES {
            running = freed.wait(running).unwrap_or_else(PoisonError::into_inner);
        }
        *running += 1;
        Self
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let (running, freed) = &RUNNING;
        *running.lock().unwrap_or_else(PoisonError::into_inner) -= 1;
        freed.notify_one();
    }
}

/// Runs a probe with no input and bounded output; `None` when it cannot answer.
fn run(mut command: Command, timeout: Duration) -> Option<(Option<i32>, String)> {
    let _place = Place::take();
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0800_0000);
    let mut child = command.spawn().ok()?;
    let stdout = child.stdout.take()?;
    // Read while waiting: a full pipe would stall the child.
    let reader = std::thread::spawn(move || {
        let mut output = Vec::new();
        stdout
            .take(MAX_OUTPUT)
            .read_to_end(&mut output)
            .map(|_| output)
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait().ok()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let output = reader.join().ok()?.ok()?;
    Some((status.code(), String::from_utf8_lossy(&output).into_owned()))
}

/// The URL Git fetches each remote from: the first of those configured for it.
fn configured_urls(config: &str) -> HashMap<String, String> {
    let mut urls = HashMap::new();
    for line in config.lines() {
        if let Some(found) =
            regex!(r"^remote\.([^ ]+)\.url(?: (.*))?$").and_then(|r| r.captures(line))
            && let Some(url) = found.get(2).filter(|url| !url.is_empty())
        {
            urls.entry(found[1].to_string())
                .or_insert_with(|| url.as_str().to_string());
        }
    }
    urls
}

/// Remote names with the address that names their repository, in listed order.
fn fetch_urls(listing: &str, configured: &HashMap<String, String>) -> Vec<(String, String)> {
    let mut remotes: Vec<(String, String)> = Vec::new();
    for line in listing.lines() {
        let Some(found) = regex!(r"^([^\t]+)\t(.+) \((fetch|push)\)(?:\s+\[[^\]]+\])?$")
            .and_then(|r| r.captures(line))
        else {
            continue;
        };
        if &found[3] != "fetch" {
            continue;
        }
        let name = &found[1];
        let fetched = &found[2];
        // A recognized configured address wins over an `insteadOf` rewrite of it.
        let url = match configured.get(name) {
            Some(url) if recognized(url) && !(shorthand(url) && recognized(fetched)) => url,
            _ => fetched,
        };
        if is_local(url) {
            continue;
        }
        let url = without_credentials(url);
        match remotes.iter_mut().find(|(existing, _)| existing == name) {
            Some(entry) => entry.1 = url,
            None => remotes.push((name.to_string(), url)),
        }
    }
    remotes
}

/// `gh repo set-default`'s choice, then `upstream`, `origin`, and the first name.
fn primary_remote(remotes: &[(String, String)], config: &str) -> Option<(String, String)> {
    let named = |name: &str| remotes.iter().find(|(existing, _)| existing == name);
    let marks: Vec<(&(String, String), String)> = config
        .lines()
        .filter_map(|line| {
            let found = regex!(r"^remote\.(.+)\.gh-resolved\s+(\S+)$")?.captures(line.trim())?;
            Some((named(&found[1])?, found[2].to_string()))
        })
        .collect();
    if let [(remote, value)] = marks.as_slice() {
        if value == "base" {
            return Some((*remote).clone());
        }
        let host = remote_host(&remote.1).map(|(host, _)| host);
        let marked = value.to_lowercase();
        let found = remotes.iter().find(|(_, url)| {
            remote_host(url).map(|(host, _)| host) == host
                && normalize_url(url).split_once('/').map(|(_, path)| path) == Some(marked.as_str())
        });
        if let Some(found) = found {
            return Some(found.clone());
        }
    }
    named("upstream")
        .or_else(|| named("origin"))
        .cloned()
        .or_else(|| {
            remotes
                .iter()
                .min_by(|left, right| ocean_git::refs::compare_names(&left.0, &right.0))
                .cloned()
        })
}

fn is_local(url: &str) -> bool {
    let lower = url.to_lowercase();
    if lower.starts_with("file:") {
        return true;
    }
    if regex!(r"^[A-Za-z][A-Za-z0-9+.-]*://").is_some_and(|r| r.is_match(url)) {
        return false;
    }
    if regex!(r"^[A-Za-z]:[\\/]").is_some_and(|r| r.is_match(url)) {
        return true;
    }
    match (url.find(':'), url.find(['\\', '/'])) {
        (None, _) => true,
        (Some(colon), Some(slash)) => slash < colon,
        (Some(_), None) => false,
    }
}

fn shorthand(url: &str) -> bool {
    !regex!(r"^[A-Za-z][A-Za-z0-9+.-]*://").is_some_and(|r| r.is_match(url))
        && remote_host(url).is_some_and(|(_, name)| !name.contains('.'))
}

fn recognized(url: &str) -> bool {
    remote_host(url).is_some_and(|(_, name)| {
        is_github_name(&name)
            || matches!(
                name.as_str(),
                "gitlab.com"
                    | "bitbucket.org"
                    | "dev.azure.com"
                    | "ssh.dev.azure.com"
                    | "codeberg.org"
            )
            || name.ends_with(".visualstudio.com")
            || name.split('.').any(|part| part == "gitlab")
    })
}

pub fn is_github_name(hostname: &str) -> bool {
    hostname == "github.com"
        || hostname.ends_with(".ghe.com")
        || hostname.split('.').any(|part| part == "github")
}

/// `(host, hostname)` of a remote, or `None` for one that names no host.
pub fn remote_host(url: &str) -> Option<(String, String)> {
    let trimmed = url.trim();
    let host = match scp_host(trimmed) {
        Some(host) => host.to_lowercase(),
        None => {
            let parsed = Url::parse(trimmed).ok()?;
            let host = parsed.host_str()?.to_lowercase();
            match parsed.port() {
                Some(port) if parsed.scheme() != "ssh" => format!("{host}:{port}"),
                _ => host,
            }
        }
    };
    if host.is_empty() {
        return None;
    }
    let hostname = Url::parse(&format!("https://{host}"))
        .ok()
        .and_then(|parsed| parsed.host_str().map(str::to_lowercase))
        .unwrap_or_else(|| host.clone());
    Some((host, hostname))
}

fn scp_host(remote: &str) -> Option<&str> {
    if remote.contains("://") {
        return None;
    }
    let colon = remote.find(':')?;
    if remote.find('/').is_some_and(|slash| slash < colon) {
        return None;
    }
    let user_host = &remote[..colon];
    if user_host.contains('[') || user_host.starts_with('-') || remote[colon + 1..].starts_with('-')
    {
        return None;
    }
    match user_host.rsplit_once('@') {
        Some((user, host)) => Some(host).filter(|h| !user.is_empty() && !h.trim().is_empty()),
        // A one-letter prefix is a Windows drive.
        None => Some(user_host).filter(|h| h.len() > 1 && !h.contains(char::is_whitespace)),
    }
}

fn canonical_segment(segment: &str) -> String {
    match percent_decode_str(segment).decode_utf8() {
        Ok(decoded) => utf8_percent_encode(&decoded.to_lowercase(), COMPONENT)
            .to_string()
            .to_lowercase(),
        Err(_) => segment.to_lowercase(),
    }
}

pub fn canonical_path(path: &str) -> String {
    path.split('/')
        .map(canonical_segment)
        .collect::<Vec<_>>()
        .join("/")
}

fn without_git_suffix(path: &str) -> &str {
    match path.len().checked_sub(4) {
        Some(at) if path.is_char_boundary(at) && path[at..].eq_ignore_ascii_case(".git") => {
            &path[..at]
        }
        _ => path,
    }
}

/// `parseGitRemoteRepository`: the host without its port, and the repository path.
pub fn parse_repository(value: &str) -> Option<(String, String)> {
    if regex!(r"^\s*[A-Za-z][A-Za-z0-9+.-]*::").is_some_and(|r| r.is_match(value)) {
        return None;
    }
    let lower = value.trim().trim_end_matches('/').to_lowercase();
    if regex!(r"^(?:ssh|https?|git)://").is_some_and(|r| r.is_match(&lower)) {
        let parsed = Url::parse(&value.trim().to_lowercase()).ok()?;
        let path = canonical_path(parsed.path().trim_end_matches('/'));
        let segments: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
        if let Some(host) = parsed.host_str().filter(|_| segments.len() > 1) {
            let joined = segments.join("/");
            return Some((
                host.to_string(),
                without_git_suffix(&joined)
                    .trim_end_matches('/')
                    .to_string(),
            ));
        }
    }
    if regex!(r"^[a-z]:").is_some_and(|r| r.is_match(&lower)) {
        return None;
    }
    let found = regex!(
        r"^(?:[^-@/\\:\s][^/\\:\s]*@)?(\[[0-9a-f:.]+\]|[^@:/\\\s\[\]]+):/?((?:[^/\s]| )+(?:/+(?:[^/\s]| )+)+)$"
    )?
    .captures(&lower)?;
    let collapsed = found[2]
        .split('/')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("/");
    let path = canonical_path(&collapsed);
    Some((
        found[1].to_string(),
        without_git_suffix(&path).trim_end_matches('/').to_string(),
    ))
}

fn normalize_url(value: &str) -> String {
    match parse_repository(value) {
        Some((host, path)) => format!("{host}/{path}"),
        None => without_git_suffix(value.trim().trim_end_matches('/')).to_lowercase(),
    }
}

/// The repository path as the remote writes it, keeping its letter case.
fn repository_path(canonical_key: &str, url: &str) -> String {
    let canonical = canonical_key.split_once('/').map_or("", |(_, path)| path);
    let written = written_path(url);
    match written {
        Some(path) => [path.clone(), format!("{path}.git")]
            .into_iter()
            .find(|candidate| canonical_path(candidate) == canonical_path(canonical))
            .unwrap_or_else(|| canonical.to_string()),
        None => canonical.to_string(),
    }
}

/// `repositoryPathFromRemoteUrl`.
fn written_path(url: &str) -> Option<String> {
    let remote = url.trim();
    let trimmed = if regex!(r"^(?i:ssh|https?|git)://").is_some_and(|r| r.is_match(remote)) {
        remote.split(['?', '#']).next().unwrap_or_default()
    } else {
        remote
    };
    // `helper::address` names a remote helper, not a host.
    if regex!(r"^[^@:/\\\s]{2,}::")?.is_match(trimmed) {
        return None;
    }
    // One pattern, as Node's: `https:` is first tried as an scp host, and the
    // match has to back out of that.
    let found = regex!(
        r"^(?:[^@/:\s]+@[^:/\s]+:/?|[^@:/\\\s]{2,}:/?|(?i:ssh|https?|git)://[^/\s]+/)((?:[^/\s]+(?: +[^/\s]+)*/)+[^/\s]+?(?: +[^/\s]+?)*)(?i:\.git)?/?$"
    )?
    .captures(trimmed)?;
    Some(found[1].trim().to_string()).filter(|path| !path.is_empty())
}

pub(crate) fn without_credentials(url: &str) -> String {
    let trimmed = url.trim_start();
    if let Some(found) =
        regex!(r"^([A-Za-z][A-Za-z0-9+.-]*::)(.*)$").and_then(|r| r.captures(trimmed))
    {
        return format!("{}{}", &found[1], without_credentials(&found[2]));
    }
    let Some(found) =
        regex!(r"^([A-Za-z][A-Za-z0-9+.-]*://)([^/]*)(.*)$").and_then(|r| r.captures(trimmed))
    else {
        return trimmed.to_string();
    };
    let (scheme, authority, path) = (&found[1], &found[2], &found[3]);
    let (login, host) = match authority.rsplit_once('@') {
        Some((login, host)) => (Some(login), host),
        None => (None, authority),
    };
    let address = format!("{host}{path}");
    if !matches!(scheme, "ssh://" | "git+ssh://" | "ssh+git://") {
        let address = match address.split_once('?') {
            Some((before, after)) => {
                let fragment = after.find('#').map_or("", |at| &after[at..]);
                format!("{before}{fragment}")
            }
            None => address,
        };
        return format!("{scheme}{address}");
    }
    let user = login
        .and_then(|login| login.split(':').next())
        .unwrap_or_default();
    let at = if user.is_empty() { "" } else { "@" };
    format!("{scheme}{user}{at}{address}")
}

/// `isSshRemoteUrl`: `ssh://`, `user@host:path`, or `host:path`.
fn is_ssh(url: &str) -> bool {
    let trimmed = url.trim();
    trimmed.to_lowercase().starts_with("ssh://")
        || (!trimmed.contains("://") && scp_host(trimmed).is_some())
}

/// Keys an ssh config alias by the host it points at. `ssh -G` only prints.
fn ssh_resolved(url: &str) -> String {
    let resolved = || -> Option<String> {
        if !is_ssh(url) {
            return None;
        }
        let found =
            regex!(r"^((?:ssh://)?)((?:[^-@/:][^@/:]*@)?)([A-Za-z0-9][A-Za-z0-9._-]*)([:/].*)$")?
                .captures(url.trim())?;
        let (scheme, user, host, rest) = (&found[1], &found[2], &found[3], &found[4]);
        if public_forge(host) {
            return None;
        }
        let name = ssh_host_name(&format!("{user}{host}"))?;
        let valid = regex!(r"^[a-z0-9][a-z0-9.-]*$").is_some_and(|r| r.is_match(&name))
            && !name
                .bytes()
                .all(|byte| byte.is_ascii_digit() || byte == b'.')
            && name != host.to_lowercase()
            && (!host.contains('.') || public_forge(&name));
        valid.then(|| format!("{scheme}{user}{name}{rest}"))
    };
    resolved().unwrap_or_else(|| url.to_string())
}

fn public_forge(host: &str) -> bool {
    matches!(
        host.to_lowercase().as_str(),
        "github.com" | "gitlab.com" | "bitbucket.org" | "dev.azure.com" | "codeberg.org"
    )
}

fn ssh_host_name(destination: &str) -> Option<String> {
    let mut command = Command::new("ssh");
    command.args(["-G", destination]);
    let (code, output) = run(command, SSH_TIMEOUT)?;
    (code == Some(0)).then_some(())?;
    output
        .lines()
        .find_map(|line| line.strip_prefix("hostname "))
        .map(|name| name.trim().to_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failure_backoff_doubles_from_5s_and_caps_at_15m() {
        assert_eq!(failure_ttl(0), Duration::from_secs(5));
        assert_eq!(failure_ttl(1), Duration::from_secs(10));
        assert_eq!(failure_ttl(2), Duration::from_secs(20));
        assert_eq!(failure_ttl(8), Duration::from_secs(15 * 60));
        assert_eq!(failure_ttl(30), Duration::from_secs(15 * 60));
        let key = "test-backoff-key";
        reset_failure(key);
        assert_eq!(record_failure(key), Duration::from_secs(5));
        assert_eq!(record_failure(key), Duration::from_secs(10));
        reset_failure(key);
        assert_eq!(record_failure(key), Duration::from_secs(5));
    }

    #[test]
    fn folder_lock_shares_identical_commands_and_separates_others() {
        let a1 = folder_lock("-C\0/dead\0rev-parse");
        let a2 = folder_lock("-C\0/dead\0rev-parse");
        let b = folder_lock("-C\0/other\0rev-parse");
        assert!(Arc::ptr_eq(&a1, &a2));
        assert!(!Arc::ptr_eq(&a1, &b));
    }
}
