//! The price table: LiteLLM's, kept in the state folder and fetched again once
//! a day.

use std::{
    path::PathBuf,
    sync::{Arc, LazyLock, Mutex, MutexGuard},
    time::Duration,
};

use serde_json::{Value, json};

use super::pricing::{self, RateTable};
use crate::time;

const SOURCE_URL: &str =
    "https://raw.githubusercontent.com/BerriAI/litellm/main/model_prices_and_context_window.json";
const API_URL: &str = "https://api.github.com/repos/BerriAI/litellm/contents/model_prices_and_context_window.json?ref=main";
const TTL_MS: i64 = 24 * 60 * 60 * 1000;
const FLOOR_MS: i64 = 60 * 1000;

#[derive(Default)]
struct State {
    loaded: bool,
    table: Arc<RateTable>,
    /// Moves with every table taken in.
    version: u64,
    /// Moves only when a price changed.
    price_version: u64,
    saved_version: u64,
    fetched_since_start: bool,
    fetched_at: Option<i64>,
    failed_at: Option<i64>,
    status: Option<&'static str>,
    refreshing: bool,
}

/// One table as a scan uses it.
pub(super) struct Taken {
    pub table: Arc<RateTable>,
    pub version: u64,
    pub price_version: u64,
    pub pricing: Value,
}

pub(super) struct Rates {
    path: PathBuf,
    state: Mutex<State>,
    /// Held across a fetch, so only one runs.
    fetching: Mutex<()>,
}

pub(super) fn now_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn download(url: &str, accept: &str) -> Option<(Value, RateTable)> {
    static AGENT: LazyLock<ureq::Agent> = LazyLock::new(|| crate::github_client::agent(true));
    let mut answer = AGENT
        .get(url)
        .header("accept", accept)
        .header("user-agent", "ocean")
        .config()
        .timeout_global(Some(Duration::from_secs(10)))
        .build()
        .call()
        .ok()?;
    if !answer.status().is_success() {
        return None;
    }
    let bytes = answer
        .body_mut()
        .with_config()
        .limit(64 << 20)
        .read_to_vec()
        .ok()?;
    let document: Value = serde_json::from_slice(&bytes).ok()?;
    let table = pricing::parse_table(&document);
    (!table.is_empty()).then_some((document, table))
}

impl Rates {
    pub(super) fn new(state_dir: &std::path::Path) -> Rates {
        Rates {
            path: state_dir.join("usage-model-rates.json"),
            state: Mutex::default(),
            fetching: Mutex::default(),
        }
    }

    pub(super) fn path(&self) -> &std::path::Path {
        &self.path
    }

    pub(super) fn load_saved(&self) {
        let mut state = lock(&self.state);
        if state.loaded {
            return;
        }
        state.loaded = true;
        let Some(saved) = std::fs::read(&self.path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        else {
            return;
        };
        let Some(fetched_at) = saved["fetchedAtMs"].as_f64() else {
            return;
        };
        let table = pricing::parse_table(&saved["document"]);
        if table.is_empty() {
            return;
        }
        if !pricing::same_table(&state.table, &table) {
            state.price_version += 1;
        }
        state.table = Arc::new(table);
        state.version += 1;
        state.saved_version = state.version;
        state.fetched_at = Some(fetched_at as i64);
        state.status = Some("cached");
    }

    fn fetch_and_save(&self) {
        let now = now_ms();
        let fetched = download(SOURCE_URL, "application/json")
            .or_else(|| download(API_URL, "application/vnd.github.raw+json"));
        let Some((document, table)) = fetched else {
            let mut state = lock(&self.state);
            state.failed_at = Some(now_ms());
            if !state.table.is_empty() {
                state.status = Some("cached");
            }
            return;
        };
        let version = {
            let mut state = lock(&self.state);
            if !pricing::same_table(&state.table, &table) {
                state.price_version += 1;
            }
            state.table = Arc::new(table);
            state.version += 1;
            state.fetched_since_start = true;
            state.fetched_at = Some(now);
            state.failed_at = None;
            state.status = Some("fresh");
            state.version
        };
        let contents = json!({"fetchedAtMs": now, "document": document}).to_string();
        if super::write_atomic(&self.path, contents.as_bytes()).is_ok() {
            lock(&self.state).saved_version = version;
        }
    }

    /// Whether a fetch is wanted for a table no older than `max_age`.
    fn due(&self, max_age: i64) -> bool {
        let state = lock(&self.state);
        let now = now_ms();
        !state.fetched_at.is_some_and(|at| now - at < max_age)
            && !state.failed_at.is_some_and(|at| now - at < FLOOR_MS)
    }

    /// `ensureRates`. A stale table is used while a new one is fetched behind,
    /// so a slow download never holds up the page.
    pub(super) fn ensure(self: &Arc<Self>, force: bool) {
        self.load_saved();
        let max_age = if force { FLOOR_MS } else { TTL_MS };
        if !self.due(max_age) {
            return;
        }
        if !force {
            let mut state = lock(&self.state);
            if !state.table.is_empty() {
                state.status = Some("cached");
                if !state.refreshing {
                    state.refreshing = true;
                    drop(state);
                    let rates = Arc::clone(self);
                    std::thread::spawn(move || {
                        let held = lock(&rates.fetching);
                        if rates.due(TTL_MS) {
                            rates.fetch_and_save();
                        }
                        drop(held);
                        lock(&rates.state).refreshing = false;
                    });
                }
                return;
            }
        }
        let _held = lock(&self.fetching);
        if self.due(max_age) {
            self.fetch_and_save();
        }
    }

    pub(super) fn take(&self) -> Taken {
        let state = lock(&self.state);
        Taken {
            table: Arc::clone(&state.table),
            version: state.version,
            price_version: state.price_version,
            pricing: json!({
                "status": state.status.unwrap_or("unavailable"),
                "source": SOURCE_URL,
                "fetchedAt": state.fetched_at.map(time::iso_from_millis),
                "knownModels": state.table.len(),
            }),
        }
    }

    pub(super) fn version(&self) -> u64 {
        lock(&self.state).version
    }

    pub(super) fn empty(&self) -> bool {
        lock(&self.state).table.is_empty()
    }

    /// The table in memory is the one on disk.
    pub(super) fn saved(&self) -> bool {
        let state = lock(&self.state);
        state.saved_version == state.version
    }

    pub(super) fn fetched_since_start(&self) -> bool {
        lock(&self.state).fetched_since_start
    }

    /// Whether the table was fetched in the last minute.
    pub(super) fn just_fetched(&self) -> bool {
        lock(&self.state)
            .fetched_at
            .is_some_and(|at| now_ms() - at < FLOOR_MS)
    }
}
