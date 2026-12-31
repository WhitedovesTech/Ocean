//! The newest version of an installed program: its installer's own answer, or
//! the npm registry, remembered as `ProviderLatestVersions.ts` does.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use serde_json::Value;

use super::{
    super::{
        env::Environment,
        process::resolve_program,
        status::{Ran, run},
    },
    Capabilities,
};

/// A blocking HTTPS GET: the status and the body.
pub type Get = fn(&str) -> Result<(u16, Vec<u8>), ()>;

const FOUND_TTL: Duration = Duration::from_secs(60 * 60);
const MISSING_TTL: Duration = Duration::from_secs(60);
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// A killed npm leaves its partial download behind, so its own fetch timeout
/// bounds registry probes; this only stops one that never ends.
const REGISTRY_PROBE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const PROBE_MAX_BYTES: usize = 256 * 1024;
const HTTP_TIMEOUT: Duration = Duration::from_secs(4);
const MANIFEST_TIMEOUT: Duration = Duration::from_secs(10);

pub const CODEX_CHANNEL: &str = "https://releases.openai.com/codex/channels/latest";
pub const CLAUDE_RELEASES: &str = "https://downloads.claude.ai/claude-code-releases";
const ANTIGRAVITY_MANIFESTS: &str =
    "https://antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests";

/// How one installer is asked what it would install.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lookup {
    /// `npm outdated`, which respects the person's release-age settings.
    NpmGlobal {
        package: String,
        prefix: String,
        env: Environment,
    },
    /// `npm view`, with the person's registry and proxy; `installer` goes first.
    NpmView {
        npm: String,
        package: String,
        env: Environment,
        cache: Option<PathBuf>,
        installer: Option<Box<Lookup>>,
    },
    Pnpm {
        package: String,
        env: Environment,
    },
    Bun {
        package: String,
        env: Environment,
    },
    VitePlus {
        package: String,
        env: Environment,
    },
    Mise {
        mise: String,
        tool: String,
        env: Environment,
    },
    Chocolatey {
        env: Environment,
    },
    ClaudeChannel {
        channel: String,
    },
    CodexChannel,
    AntigravityManifest,
}

/// A program on the environment's PATH, never one of the server's own folder.
pub(super) fn find_command(name: &str, env: &Environment) -> Option<String> {
    let found = resolve_program(name, env);
    let bare = !name.contains(['/', '\\']);
    let searched = found
        .parent()
        .is_some_and(|parent| !parent.as_os_str().is_empty());
    (found.is_file() && (!bare || searched)).then(|| found.to_string_lossy().into_owned())
}

/// What a program prints, when it ends with one of `ok`.
pub(super) async fn probe(
    program: &str,
    args: &[&str],
    env: &Environment,
    ok: &[i32],
    timeout: Duration,
) -> Option<String> {
    match run(program, args, env, None, timeout).await {
        Ran::Done {
            code: Some(code),
            output,
            ..
        } if ok.contains(&code) && output.len() <= PROBE_MAX_BYTES => Some(output),
        _ => None,
    }
}

pub(super) async fn short_probe(program: &str, args: &[&str], env: &Environment) -> Option<String> {
    probe(program, args, env, &[0], PROBE_TIMEOUT).await
}

fn json_of(output: Option<String>) -> Option<Value> {
    serde_json::from_str(output?.trim()).ok()
}

fn filled(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(String::from)
}

fn plain(version: &str) -> bool {
    let parts: Vec<&str> = version.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

/// The `latest` of one row of `outdated`; npm lists nested copies as an array.
fn outdated_latest(listing: &Value, package: &str) -> Option<String> {
    let entry = &listing[package];
    let entry = entry.as_array().map_or(Some(entry), |rows| rows.first())?;
    filled(&entry["latest"])
}

/// `npm outdated` and `pnpm outdated` print an object of packages.
fn outdated(output: Option<String>) -> Option<Value> {
    json_of(output).filter(|listing| listing.is_object() && listing.get("error").is_none())
}

async fn npm_global(package: &str, prefix: &str, env: &Environment) -> Option<String> {
    let npm = find_command("npm", env)?;
    // npm exits 1 when updates are available.
    let listing = outdated(
        probe(
            &npm,
            &["outdated", "-g", "--prefix", prefix, "--json", package],
            env,
            &[0, 1],
            REGISTRY_PROBE_TIMEOUT,
        )
        .await,
    )?;
    if let Some(latest) = outdated_latest(&listing, package) {
        return Some(latest);
    }
    // An empty result means the installed version is still the eligible release.
    let listed = json_of(
        probe(
            &npm,
            &[
                "ls", "-g", "--prefix", prefix, "--depth", "0", "--json", package,
            ],
            env,
            &[0, 1],
            PROBE_TIMEOUT,
        )
        .await,
    )?;
    filled(&listed["dependencies"][package]["version"])
}

async fn pnpm(package: &str, env: &Environment) -> Option<String> {
    let pnpm = find_command("pnpm", env)?;
    let listing = outdated(
        probe(
            &pnpm,
            &[
                "outdated",
                "-g",
                "--reporter=silent",
                "--format",
                "json",
                package,
            ],
            env,
            &[0, 1],
            PROBE_TIMEOUT,
        )
        .await,
    )?;
    if let Some(latest) = outdated_latest(&listing, package) {
        return Some(latest);
    }
    let listed = json_of(
        short_probe(
            &pnpm,
            &[
                "ls",
                "-g",
                "--reporter=silent",
                "--depth",
                "0",
                "--json",
                package,
            ],
            env,
        )
        .await,
    )?;
    filled(&listed[0]["dependencies"][package]["version"])
}

async fn bun(package: &str, env: &Environment) -> Option<String> {
    let bun = find_command("bun", env)?;
    // Forced color draws the table with box characters and splits versions.
    let mut env = env.clone();
    env.insert("FORCE_COLOR".into(), "0".into());
    let output = short_probe(&bun, &["outdated", "-g", package], &env).await?;
    output.lines().find_map(|line| {
        let cells: Vec<&str> = line.split('|').map(str::trim).collect();
        if cells.len() != 6 || cells[1] != package {
            return None;
        }
        let latest = cells[4].strip_suffix(" *").unwrap_or(cells[4]).trim();
        (!latest.is_empty()).then(|| latest.to_string())
    })
}

/// `vp i -g` installs through the npm beside Vite+'s own Node.
async fn vite_plus(package: &str, env: &Environment) -> Option<String> {
    let current = json_of(short_probe("vp", &["env", "current", "--json"], env).await)?;
    let node = &current["node"];
    let bin = node["bin_path"].as_str()?;
    if node["installed"] != true || node["source"] == "system PATH" || !Path::new(bin).is_absolute()
    {
        return None;
    }
    let npm = Path::new(bin)
        .parent()?
        .join(if cfg!(windows) { "npm.cmd" } else { "npm" });
    let latest = format!("{package}@latest");
    let packed = short_probe(
        &npm.to_string_lossy(),
        &["pack", "--dry-run", "--json=false", "--global", &latest],
        env,
    )
    .await?;
    let prefix = format!(
        "{}-",
        package
            .strip_prefix('@')
            .unwrap_or(package)
            .replacen('/', "-", 1)
    );
    let version = packed.trim().strip_prefix(&prefix)?.strip_suffix(".tgz")?;
    (!version.is_empty() && !version.contains(char::is_whitespace)).then(|| version.to_string())
}

async fn npm_view(
    npm: &str,
    package: &str,
    env: &Environment,
    cache: Option<&Path>,
) -> Option<String> {
    let mut env = env.clone();
    // A cache only Ocean writes to, apart from the person's.
    if let Some(cache) = cache {
        env.insert(
            "npm_config_cache".into(),
            cache.to_string_lossy().into_owned(),
        );
    }
    let latest = format!("{package}@latest");
    let value = json_of(
        probe(
            npm,
            &["view", "--global", "--json", &latest, "version"],
            &env,
            &[0],
            REGISTRY_PROBE_TIMEOUT,
        )
        .await,
    )?;
    match value.as_array() {
        Some(versions) if versions.len() == 1 => filled(&versions[0]),
        Some(_) => None,
        None => filled(&value),
    }
}

async fn fetch(get: Get, url: String, timeout: Duration) -> Option<Vec<u8>> {
    let request = tokio::task::spawn_blocking(move || get(&url));
    let (status, body) = tokio::time::timeout(timeout, request)
        .await
        .ok()?
        .ok()?
        .ok()?;
    (200..300).contains(&status).then_some(body)
}

async fn fetch_json(get: Get, url: String, timeout: Duration) -> Option<Value> {
    serde_json::from_slice(&fetch(get, url, timeout).await?).ok()
}

async fn registry(get: Get, package: &str) -> Option<String> {
    let name: String = form_urlencoded::byte_serialize(package.as_bytes()).collect();
    let url = format!("https://registry.npmjs.org/{name}/latest");
    filled(&fetch_json(get, url, HTTP_TIMEOUT).await?["version"])
}

/// `parseAntigravityCliRelease` for this platform's manifest.
async fn antigravity(get: Get) -> Option<String> {
    let (target, folder, file) = if cfg!(target_arch = "aarch64") {
        ("windows_arm64", "windows-arm", "cli_windows_arm64.exe")
    } else {
        ("windows_amd64", "windows-x64", "cli_windows_x64.exe")
    };
    let url = format!("{ANTIGRAVITY_MANIFESTS}/{target}.json");
    let manifest = fetch_json(get, url, MANIFEST_TIMEOUT).await?;
    let version = manifest["version"].as_str().filter(|v| plain(v))?;
    let digest = manifest["sha512"].as_str()?;
    if digest.len() != 128 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let prefix =
        format!("https://storage.googleapis.com/antigravity-public/antigravity-cli/{version}-");
    let (build, rest) = manifest["url"]
        .as_str()?
        .strip_prefix(&prefix)?
        .split_once('/')?;
    let numbered = !build.is_empty() && build.bytes().all(|b| b.is_ascii_digit());
    (numbered && rest == format!("{folder}/{file}")).then(|| version.to_string())
}

impl Lookup {
    async fn ask(&self, get: Get) -> Option<String> {
        match self {
            Self::NpmGlobal {
                package,
                prefix,
                env,
            } => npm_global(package, prefix, env).await,
            Self::NpmView {
                npm,
                package,
                env,
                cache,
                installer,
            } => {
                if let Some(installer) = installer
                    && let Some(version) = Box::pin(installer.ask(get)).await
                {
                    return Some(version);
                }
                npm_view(npm, package, env, cache.as_deref()).await
            }
            Self::Pnpm { package, env } => pnpm(package, env).await,
            Self::Bun { package, env } => bun(package, env).await,
            Self::VitePlus { package, env } => vite_plus(package, env).await,
            Self::Mise { mise, tool, env } => short_probe(mise, &["latest", tool], env)
                .await
                .map(|output| output.trim().to_string())
                .filter(|version| !version.is_empty() && !version.contains(char::is_whitespace)),
            Self::Chocolatey { env } => {
                let args = ["search", "claude-code", "--exact", "--limit-output"];
                let output = short_probe("choco", &args, env).await?;
                output.lines().find_map(|line| {
                    let (id, version) = line.trim().split_once('|')?;
                    let version = version.split('|').next()?.trim();
                    (id.eq_ignore_ascii_case("claude-code") && !version.is_empty())
                        .then(|| version.to_string())
                })
            }
            Self::ClaudeChannel { channel } => {
                let url = format!("{CLAUDE_RELEASES}/{channel}");
                let body = fetch(get, url, HTTP_TIMEOUT).await?;
                let version = String::from_utf8(body).ok()?.trim().to_string();
                plain(&version).then_some(version)
            }
            Self::CodexChannel => {
                let release = fetch_json(get, CODEX_CHANNEL.into(), HTTP_TIMEOUT).await?;
                release["tag_name"]
                    .as_str()?
                    .strip_prefix("rust-v")
                    .filter(|version| plain(version))
                    .map(String::from)
            }
            Self::AntigravityManifest => antigravity(get).await,
        }
    }
}

type Slot = Arc<tokio::sync::Mutex<Option<(Instant, Option<String>)>>>;

pub struct LatestVersions {
    get: Get,
    entries: Mutex<HashMap<String, Slot>>,
    /// Kept across invalidations, so a timeout does not hide a known update.
    last_known: Arc<Mutex<HashMap<String, String>>>,
}

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}

impl LatestVersions {
    pub fn new(get: Get) -> Self {
        Self {
            get,
            entries: Mutex::default(),
            last_known: Arc::default(),
        }
    }

    /// One lookup per key at a time; `None` asks the npm registry.
    async fn cached(&self, key: &str, lookup: Option<&Lookup>) -> Option<String> {
        let slot = Arc::clone(lock(&self.entries).entry(key.to_string()).or_default());
        let mut held = slot.lock_owned().await;
        if let Some((expires, version)) = held.as_ref()
            && Instant::now() < *expires
        {
            return version.clone();
        }
        let get = self.get;
        let lookup = lookup.cloned();
        let key = key.to_string();
        let known = Arc::clone(&self.last_known);
        // A caller that gives up does not kill the lookup.
        tokio::spawn(async move {
            let version = match &lookup {
                Some(lookup) => lookup.ask(get).await,
                None => registry(get, &key).await,
            };
            let ttl = if version.is_some() {
                FOUND_TTL
            } else {
                MISSING_TTL
            };
            if let Some(version) = &version {
                lock(&known).insert(key, version.clone());
            }
            *held = Some((Instant::now() + ttl, version.clone()));
            version
        })
        .await
        .unwrap_or_default()
    }

    fn last_known(&self, key: &str) -> Option<String> {
        lock(&self.last_known).get(key).cloned()
    }

    pub fn invalidate(&self, capabilities: &Capabilities) {
        let mut entries = lock(&self.entries);
        for key in capabilities.cache_keys() {
            entries.remove(&key);
        }
    }

    pub fn invalidate_all(&self) {
        lock(&self.entries).clear();
    }
}

/// `resolveLatestProviderVersion`.
pub async fn latest_version(
    versions: &LatestVersions,
    capabilities: &Capabilities,
    fall_back_to_stale: bool,
) -> Option<String> {
    let installer = capabilities.installer_key();
    let npm_behind = capabilities.latest_version.is_none() && capabilities.package_name.is_some();
    if let Some(key) = &installer
        && let Some(lookup) = &capabilities.lookup
    {
        let mut found = versions.cached(key, Some(lookup)).await;
        // With npm behind it, nothing means "ask npm", not "reuse an old answer".
        if found.is_none() && fall_back_to_stale && !npm_behind {
            found = versions.last_known(key);
        }
        if found.is_some() {
            return found;
        }
    }
    if let Some(version) = &capabilities.latest_version {
        return version.clone();
    }
    let package = capabilities.package_name?;
    let found = versions.cached(package, None).await;
    if found.is_some() || !fall_back_to_stale {
        return found;
    }
    installer
        .and_then(|key| versions.last_known(&key))
        .or_else(|| versions.last_known(package))
}
