//! Secrets that Settings name in a secret provider (`SecretResolver.ts` and
//! 1Password's driver). Each answer, a failed one too, is held for the server's
//! life, so nothing asks to unlock again until the reference or account changes.

use std::{
    collections::HashMap,
    fs,
    sync::{LazyLock, Mutex, PoisonError},
    time::{Duration, Instant},
};

use regex_lite::Regex;
use serde_json::Value;

use crate::{github_auth, state::AppState};

/// Long enough to reach for a fingerprint reader, for the batch and any
/// fallback together.
const READ_TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct Reference {
    pub provider: String,
    pub reference: String,
}

impl Reference {
    pub fn of(value: &Value) -> Option<Self> {
        Some(Self {
            provider: value["provider"].as_str()?.to_string(),
            reference: value["reference"].as_str()?.trim().to_string(),
        })
    }
}

/// An answer, with the account it was read for.
type Held = HashMap<Reference, (String, Option<String>)>;

static CACHE: LazyLock<Mutex<Held>> = LazyLock::new(Default::default);
/// One read at a time: each may prompt the person.
static READING: Mutex<()> = Mutex::new(());

fn pattern(source: &str) -> Regex {
    Regex::new(source).unwrap_or_else(|error| unreachable!("{error}"))
}

/// Names outside this set must be written as item ids, which also keeps `{{`,
/// `}}` and line breaks out of the `op inject` template.
static ITEM: LazyLock<Regex> = LazyLock::new(|| {
    let name = r"[A-Za-z0-9._-](?:[A-Za-z0-9 ._-]*[A-Za-z0-9._-])?";
    pattern(&format!(
        r"^op://{name}(?:/{name}){{2,3}}(?:\?[a-z-]+=[A-Za-z0-9_-]+)?$"
    ))
});
/// It is passed to the CLI as an argument, so it never starts with `-`.
static ACCOUNT: LazyLock<Regex> = LazyLock::new(|| pattern(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,252}$"));

fn providers(state: &AppState) -> Value {
    let mut settings = state.settings.snapshot().settings;
    settings["secretProviders"].take()
}

/// The 1Password account a reference is read with, when this server can read it.
fn account(providers: &Value, wanted: &Reference) -> Option<String> {
    let provider = &providers[&wanted.provider];
    let account = provider["config"]["account"].as_str()?;
    (provider["kind"] == "one_password"
        && wanted.reference.len() <= 1024
        && ITEM.is_match(&wanted.reference)
        && ACCOUNT.is_match(account))
    .then(|| account.to_string())
}

/// The name a person gave a provider, or its id.
pub(crate) fn label(state: &AppState, provider: &str) -> String {
    match providers(state)[provider]["label"].as_str().map(str::trim) {
        Some(label) if !label.is_empty() => label.to_string(),
        _ => provider.to_string(),
    }
}

fn op(args: &[&str], deadline: Instant) -> Option<String> {
    let left = deadline.checked_duration_since(Instant::now())?;
    // `--cache=false` skips `op`'s daemon, which hangs on prompts a background
    // server cannot show.
    let args = [&["--cache=false"][..], args].concat();
    github_auth::run_cli("op", &args, None, &[], left).ok()
}

/// One `op inject` costs one unlock for every reference. A separator made up
/// each time keeps one secret from shifting the others.
fn read_together(account: &str, wanted: &[Reference], deadline: Instant) -> Option<Vec<String>> {
    let id = uuid::Uuid::new_v4();
    let separator = format!("__ocean-secret-{id}__");
    let path = std::env::temp_dir().join(format!("ocean-op-inject-{id}"));
    let template: String = wanted
        .iter()
        .map(|item| format!("{{{{ {} }}}}{separator}", item.reference))
        .collect();
    crate::settings::write_private(&path, template.as_bytes()).ok()?;
    let account = format!("--account={account}");
    let output = path
        .to_str()
        .and_then(|path| op(&["inject", &account, "-i", path], deadline));
    let _ = fs::remove_file(&path);
    let mut values: Vec<String> = output?.split(&separator).map(str::to_string).collect();
    let trailing = values.pop()?;
    (values.len() == wanted.len() && trailing.trim().is_empty()).then_some(values)
}

fn read_accounts(account: &str, wanted: &[Reference], deadline: Instant) -> Vec<Option<String>> {
    let filled = |value: String| Some(value).filter(|value| !value.trim().is_empty());
    if wanted.len() > 1
        && let Some(values) = read_together(account, wanted, deadline)
    {
        return values.into_iter().map(filled).collect();
    }
    let option = format!("--account={account}");
    wanted
        .iter()
        .map(|item| {
            let args = ["read", &option, "--no-newline", &item.reference];
            op(&args, deadline).and_then(filled)
        })
        .collect()
}

/// Reads the reference again next time: a person may have unlocked since a
/// read failed.
pub(crate) fn forget(reference: &Reference) {
    CACHE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(reference);
}

/// The secrets `wanted` name, in order; `None` for one that cannot be read.
pub(crate) fn read(state: &AppState, wanted: &[Reference]) -> Vec<Option<String>> {
    let providers = providers(state);
    let readable: Vec<Option<String>> = wanted
        .iter()
        .map(|item| account(&providers, item))
        .collect();
    let answers = || -> Option<Vec<Option<String>>> {
        let cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
        wanted
            .iter()
            .zip(&readable)
            .map(|(item, account)| match account {
                None => Some(None),
                Some(account) => cache
                    .get(item)
                    .filter(|(held, _)| held == account)
                    .map(|(_, value)| value.clone()),
            })
            .collect()
    };
    // A held answer is given without waiting on a read that is prompting.
    if let Some(found) = answers() {
        return found;
    }
    let _reading = READING.lock().unwrap_or_else(PoisonError::into_inner);
    let mut missing: Vec<(String, Vec<Reference>)> = Vec::new();
    {
        let cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
        for (item, account) in wanted.iter().zip(&readable) {
            let Some(account) = account else { continue };
            if cache.get(item).is_some_and(|(held, _)| held == account) {
                continue;
            }
            // One provider is one account.
            let at = missing
                .iter()
                .position(|(_, items)| items[0].provider == item.provider)
                .unwrap_or_else(|| {
                    missing.push((account.clone(), Vec::new()));
                    missing.len() - 1
                });
            if !missing[at].1.contains(item) {
                missing[at].1.push(item.clone());
            }
        }
    }
    let deadline = Instant::now() + READ_TIMEOUT;
    for (account, items) in missing {
        let values = read_accounts(&account, &items, deadline);
        let mut cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
        for (item, value) in items.into_iter().zip(values) {
            cache.insert(item, (account.clone(), value));
        }
    }
    answers().unwrap_or_else(|| vec![None; wanted.len()])
}
