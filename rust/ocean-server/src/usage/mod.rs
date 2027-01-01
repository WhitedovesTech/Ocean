//! The Usage page (`usage/UsageService.ts`): what each provider's own history
//! files say was used, and what it cost.

mod aggregate;
mod antigravity;
mod cache;
mod codex;
mod history;
mod opencode;
mod pricing;
mod rates;
mod reader;
mod records;
mod scan;
mod sources;

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use indexmap::IndexMap;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::{settings::SettingsStore, settings_secrets, time};

const CONTRACT_VERSION: u64 = 6;
const SUMMARY_FILE: &str = "usage-summary-cache-v1.json";
const PERSIST_DEBOUNCE: Duration = Duration::from_secs(2);
const SUMMARY_CACHE_CAPACITY: usize = 16;
const PERSISTED_SUMMARY_LIMIT: usize = 6;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Replaces a file through a temporary one beside it.
fn write_atomic(path: &Path, contents: &[u8]) -> io::Result<()> {
    let temporary = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    crate::settings::write_private(&temporary, contents)?;
    fs::rename(&temporary, path).inspect_err(|_| {
        let _ = fs::remove_file(&temporary);
    })
}

#[derive(Debug)]
pub(crate) struct Failure {
    pub reason: &'static str,
    pub detail: String,
}

fn invalid(detail: impl Into<String>) -> Failure {
    Failure {
        reason: "invalidWindow",
        detail: detail.into(),
    }
}

struct Persisted {
    summary: Value,
    rates_version: u64,
    cache_version: u64,
    from_disk: bool,
}

#[derive(Default)]
struct Summaries {
    /// Answers of this run, for `maxStaleMs`: the summary and when it was read.
    recent: IndexMap<String, (Value, i64)>,
    /// What a restarted server answers with while it reads.
    saved: IndexMap<String, Persisted>,
    saved_dirty: bool,
    saved_loaded: bool,
    saved_fingerprint: Option<String>,
}

/// The Usage page's reader for a server's state folder.
pub fn usage_service(
    state_dir: &Path,
    database: &Path,
    settings: &SettingsStore,
) -> Arc<UsageService> {
    // The data folder is the state folder's parent, as Node lays them out.
    let base = state_dir.parent().unwrap_or(state_dir);
    UsageService::new(
        state_dir.to_path_buf(),
        base,
        Some(database.to_path_buf()),
        settings.clone(),
    )
}

pub struct UsageService {
    state_dir: PathBuf,
    settings: SettingsStore,
    host_id: String,
    host_scope: Option<String>,
    rates: Arc<rates::Rates>,
    history: history::History,
    /// The scan cache and what was learned reading it. One scan at a time.
    scan: Mutex<scan::Scan>,
    scan_loaded: AtomicBool,
    summaries: Mutex<Summaries>,
    persisting: Mutex<()>,
    persist_due: AtomicBool,
    /// Models a fresh table has been asked for.
    unlisted: Mutex<std::collections::HashSet<String>>,
}

/// `OCEAN_HOST_ID`, or the machine's name kept from the first run.
fn host_id(base_dir: &Path) -> String {
    if let Ok(id) = std::env::var("OCEAN_HOST_ID")
        && !id.trim().is_empty()
    {
        return id.trim().to_string();
    }
    #[cfg(windows)]
    let hostname = ocean_windows::host_name().unwrap_or_default();
    #[cfg(not(windows))]
    let hostname = fs::read_to_string("/etc/hostname")
        .unwrap_or_default()
        .trim()
        .to_string();
    let path = base_dir.join("usage-host-id");
    let read = match fs::read_to_string(&path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // Never replace what another server wrote first.
            let _ = fs::create_dir_all(base_dir).and_then(|()| {
                use std::io::Write as _;
                fs::File::create_new(&path)?.write_all(format!("{hostname}\n").as_bytes())
            });
            fs::read_to_string(&path)
        }
        read => read,
    };
    read.ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or(hostname)
}

impl UsageService {
    fn new(
        state_dir: PathBuf,
        base_dir: &Path,
        database: Option<PathBuf>,
        settings: SettingsStore,
    ) -> Arc<UsageService> {
        Arc::new(UsageService {
            host_id: host_id(base_dir),
            host_scope: std::env::var("OCEAN_DESKTOP_HOST_SCOPE")
                .ok()
                .map(|scope| scope.trim().to_string())
                .filter(|scope| !scope.is_empty()),
            rates: Arc::new(rates::Rates::new(&state_dir)),
            history: history::History::new(database),
            scan: Mutex::new(scan::Scan::default()),
            scan_loaded: AtomicBool::new(false),
            summaries: Mutex::default(),
            persisting: Mutex::default(),
            persist_due: AtomicBool::new(false),
            unlisted: Mutex::default(),
            state_dir,
            settings,
        })
    }

    /// The settings with their secrets, and the usage defaults filled in.
    fn current_settings(&self) -> Value {
        let saved = self.settings.snapshot().settings;
        let mut settings = settings_secrets::materialize(&self.state_dir, &saved);
        if let Some(object) = settings.as_object_mut() {
            for (name, fallback) in [
                ("usageHistoryRetentionDays", json!(92)),
                ("usagePriceOverrides", json!({})),
                ("usageModelAliases", json!({})),
                ("providerInstances", json!({})),
            ] {
                object.entry(name).or_insert(fallback);
            }
        }
        settings
    }

    /// `server.refreshUsageRates`. Blocks while it fetches.
    pub(crate) fn refresh_rates(&self) -> Value {
        self.rates.ensure(true);
        self.rates.take().pricing
    }

    /// `server.getUsageSummary`. Blocks while it reads.
    pub(crate) fn read_summary(self: &Arc<Self>, requested: &Value) -> Result<Value, Failure> {
        let mut input = requested.clone();
        let (filter, if_revision) = match input.as_object_mut() {
            Some(object) => (object.remove("modelFilter"), object.remove("ifRevision")),
            None => (None, None),
        };
        let filter = filter.and_then(|filter| aggregate::Filter::read(&filter));
        if let Some(filter) = &filter {
            input["modelFilter"] = filter.to_json();
        }
        let settings = self.current_settings();
        let provisional = input["provisional"] == true && input["awaitRefresh"] != true;
        let request = scan::Request::read(&input, filter)?;
        let (mut summary, from_memory) = self.scan_summary(&request, &settings, provisional)?;
        // With nothing marked refreshing the client would keep a saved answer.
        if from_memory
            && !summary["sources"]
                .as_array()
                .is_some_and(|sources| sources.iter().any(|s| s["refreshing"] == true))
        {
            summary = self.scan_summary(&request, &settings, false)?.0;
        }
        self.schedule_persist();
        if let Some(revision) = if_revision.as_ref().and_then(Value::as_str)
            && summary["revision"] == revision
        {
            summary["buckets"] = json!([]);
            summary["notModified"] = json!(true);
        }
        Ok(summary)
    }

    fn summary_fingerprint(&self) -> Option<String> {
        let scan = self.state_dir.join(cache::FILE_NAME);
        let changes = self.state_dir.join(format!("{}.changes", cache::FILE_NAME));
        let stat = |path: &Path| {
            fs::metadata(path).map_or((0, 0), |found| {
                (found.len(), reader::mtime_ms(&found) as i64)
            })
        };
        let parts = [stat(&scan), stat(&changes), stat(self.rates.path())];
        (parts[0].0 > 0).then(|| {
            parts
                .iter()
                .map(|(size, mtime)| format!("{size}:{mtime}"))
                .collect::<Vec<_>>()
                .join("/")
        })
    }

    fn load_saved_summaries(&self, summaries: &mut Summaries) {
        if summaries.saved_loaded {
            return;
        }
        summaries.saved_loaded = true;
        let Some(saved) = fs::read(self.state_dir.join(SUMMARY_FILE))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        else {
            return;
        };
        let fingerprint = saved["fingerprint"].as_str();
        if saved["version"] != 1
            || saved["contractVersion"] != CONTRACT_VERSION
            || fingerprint.is_none()
            || fingerprint != self.summary_fingerprint().as_deref()
        {
            return;
        }
        summaries.saved_fingerprint = fingerprint.map(str::to_string);
        for entry in saved["entries"].as_array().into_iter().flatten() {
            if let Some(key) = entry["key"].as_str() {
                summaries
                    .saved
                    .entry(key.to_string())
                    .or_insert_with(|| Persisted {
                        summary: entry["summary"].clone(),
                        rates_version: 0,
                        cache_version: 0,
                        from_disk: true,
                    });
            }
        }
    }

    fn schedule_persist(self: &Arc<Self>) {
        if self.persist_due.swap(true, Ordering::SeqCst) {
            return;
        }
        let service = Arc::clone(self);
        std::thread::spawn(move || {
            std::thread::sleep(PERSIST_DEBOUNCE);
            service.persist_due.store(false, Ordering::SeqCst);
            service.persist();
        });
    }

    /// Saves the scan cache, then the summaries that match it.
    fn persist(&self) {
        let _one = lock(&self.persisting);
        let (cache_version, saved, changed) = {
            let mut scan = lock(&self.scan);
            scan.persist(&self.state_dir);
            (scan.version(), scan.saved(), scan.changed_since_start())
        };
        let mut summaries = lock(&self.summaries);
        if !summaries.saved_dirty || summaries.saved.is_empty() || !saved || !self.rates.saved() {
            return;
        }
        let Some(fingerprint) = self.summary_fingerprint() else {
            return;
        };
        summaries.saved_dirty = false;
        let rates_version = self.rates.version();
        let fetched = self.rates.fetched_since_start();
        summaries.saved.retain(|_, entry| {
            if entry.from_disk {
                !fetched && !changed
            } else {
                entry.rates_version == rates_version && entry.cache_version == cache_version
            }
        });
        if summaries.saved.is_empty() {
            return;
        }
        let entries: Vec<Value> = summaries
            .saved
            .iter()
            .map(|(key, entry)| json!({"key": key, "summary": entry.summary}))
            .collect();
        let payload = json!({
            "version": 1,
            "contractVersion": CONTRACT_VERSION,
            "fingerprint": fingerprint,
            "entries": entries,
        });
        if write_atomic(
            &self.state_dir.join(SUMMARY_FILE),
            payload.to_string().as_bytes(),
        )
        .is_err()
        {
            summaries.saved_dirty = true;
        }
    }
}

/// The key a saved summary is found by after a restart: the request and the
/// settings that change what is read, without secrets.
fn persisted_key(input: &Value, settings: &Value) -> String {
    const SAFE: [&str; 6] = [
        "CLAUDE_CONFIG_DIR",
        "CODEX_HOME",
        "HOME",
        "USERPROFILE",
        "OPENCODE_DATA_DIR",
        "XDG_DATA_HOME",
    ];
    let mut instances: Vec<(String, Value)> = settings["providerInstances"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(id, instance)| {
            let config = &instance["config"];
            let mut environment: Vec<(String, Value)> = instance["environment"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|variable| {
                    let name = variable["name"].as_str()?;
                    let name = if cfg!(windows) {
                        name.to_uppercase()
                    } else {
                        name.to_string()
                    };
                    if !SAFE.contains(&name.as_str()) {
                        return None;
                    }
                    let value = match variable["value"].as_str() {
                        Some(value) if variable["sensitive"] == true => {
                            json!(format!("sha256:{}", hex(&Sha256::digest(value))))
                        }
                        Some(value) => json!(value),
                        None => Value::Null,
                    };
                    Some((name, value))
                })
                .collect();
            environment.sort_by(|a, b| a.0.cmp(&b.0));
            let driver = instance["driver"].as_str().unwrap_or_default();
            let entry = json!([
                id,
                driver,
                sources::enabled(driver, instance),
                instance["usageAccess"],
                config["setupMode"],
                config["homePath"],
                config["binaryPath"],
                environment,
            ]);
            (id.clone(), entry)
        })
        .collect();
    instances.sort_by(|a, b| a.0.cmp(&b.0));
    json!([
        input["timeZone"],
        input["sinceDay"],
        input["untilDay"],
        input["resolution"].as_str().unwrap_or("day"),
        input["modelFilter"],
        {
            "usageHistoryRetentionDays": settings["usageHistoryRetentionDays"],
            "usagePriceOverrides": settings["usagePriceOverrides"],
            "usageModelAliases": settings["usageModelAliases"],
            "providerInstances": instances.into_iter().map(|(_, entry)| entry).collect::<Vec<_>>(),
        },
    ])
    .to_string()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn remember<V>(map: &mut IndexMap<String, V>, key: String, value: V, limit: usize) {
    map.shift_remove(&key);
    map.insert(key, value);
    if map.len() > limit {
        map.shift_remove_index(0);
    }
}

/// `computeUsageSummaryRevision`: what a conditional re-read compares.
fn revision(input: &Value, buckets: &[Value]) -> String {
    use base64::Engine as _;
    let payload = json!([
        CONTRACT_VERSION,
        input["timeZone"],
        input["sinceDay"],
        input["untilDay"],
        input["resolution"].as_str().unwrap_or("day"),
        input["sinceTime"],
        input["untilTime"],
        input["modelFilter"],
        buckets,
    ])
    .to_string();
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(payload))
}

/// Keeps a map's fields in Node's order without its absent ones.
fn object(fields: impl IntoIterator<Item = (&'static str, Option<Value>)>) -> Value {
    let mut out = Map::new();
    for (name, value) in fields {
        if let Some(value) = value {
            out.insert(name.into(), value);
        }
    }
    Value::Object(out)
}

fn iso(ms: i64) -> String {
    time::iso_from_millis(ms)
}
