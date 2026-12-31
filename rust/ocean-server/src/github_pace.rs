//! When a request may go out (`GitHubQuota.ts`, `SourceControlRateLimit.ts`):
//! one behind the page leaves the last tenth of a quota alone and sits out a
//! pause; one someone waits for stops only at an empty quota.

use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex, MutexGuard, PoisonError},
    time::{SystemTime, UNIX_EPOCH},
};

/// A host and the token used on it: one account's pause never holds another.
pub(crate) type Account = (String, String);

/// A quota window that is running low.
struct Window {
    remaining: f64,
    reset: i64,
}

#[derive(Default, Clone, Copy)]
struct Pause {
    attempt: u32,
    /// Grows with each pause, so an answer to an older request cannot lift it.
    generation: u64,
    until: i64,
}

#[derive(Default)]
struct Pacing {
    low: HashMap<(Account, String), Vec<Window>>,
    pauses: HashMap<Account, Pause>,
}

static PACING: LazyLock<Mutex<Pacing>> = LazyLock::new(Default::default);

fn pacing() -> MutexGuard<'static, Pacing> {
    PACING.lock().unwrap_or_else(PoisonError::into_inner)
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|since| i64::try_from(since.as_millis()).ok())
        .unwrap_or_default()
}

/// The lease to settle the answer with, or when requests resume.
pub(crate) fn admit(account: &Account, resource: &str, urgent: bool) -> Result<u64, i64> {
    let now = now();
    let pacing = pacing();
    let spent = pacing
        .low
        .get(&(account.clone(), resource.to_string()))
        .into_iter()
        .flatten()
        .filter(|window| !(urgent && window.remaining > 0.0))
        .map(|window| window.reset)
        .max();
    if let Some(reset) = spent.filter(|reset| *reset > now) {
        return Err(reset);
    }
    let pause = pacing.pauses.get(account).copied().unwrap_or_default();
    if pause.until > now && !urgent {
        return Err(pause.until);
    }
    Ok(pause.generation)
}

/// Until when a pause, quota reserves aside, holds reads behind the page.
pub(crate) fn paused(account: &Account) -> Option<i64> {
    let until = pacing().pauses.get(account)?.until;
    (until > now()).then_some(until)
}

/// Reads an answer's quota headers and names the quota when it is spent.
pub(crate) fn observe<'a>(
    account: &Account,
    header: impl Fn(&str) -> Option<&'a str>,
) -> Option<String> {
    let number = |name: &str| {
        let value = header(name)?.trim().parse::<f64>().ok()?;
        value.is_finite().then_some(value)
    };
    let resource = header("x-ratelimit-resource")?.trim();
    let limit = number("x-ratelimit-limit").filter(|limit| *limit > 0.0)?;
    let remaining = number("x-ratelimit-remaining").filter(|left| *left >= 0.0)?;
    let reset = (number("x-ratelimit-reset")? * 1000.0) as i64;
    let now = now();
    if resource.is_empty() || reset <= now {
        return None;
    }
    let key = (account.clone(), resource.to_string());
    let low = remaining < limit * 0.1;
    let mut pacing = pacing();
    let windows = pacing.low.get(&key);
    if !low && windows.is_none() {
        return None;
    }
    let same = windows.and_then(|windows| windows.iter().find(|w| w.reset == reset));
    // A higher balance can be a late answer; only a reset lifts a pause.
    if same.is_none_or(|same| low && same.remaining != 0.0) {
        let windows = pacing.low.entry(key.clone()).or_default();
        windows.retain(|w| w.reset > now && w.reset != reset);
        if low {
            windows.push(Window { remaining, reset });
        }
        if windows.is_empty() {
            pacing.low.remove(&key);
        }
    }
    (remaining == 0.0).then_some(key.1)
}

/// Pauses the account after a refusal that no quota window covers.
pub(crate) fn limited(account: &Account, lease: u64, retry_at: Option<i64>) {
    let now = now();
    let mut pacing = pacing();
    let previous = pacing.pauses.get(account).copied();
    let mut pause = previous.unwrap_or_default();
    let named = retry_at.filter(|at| *at > now);
    if pause.generation > lease {
        // Another request of the same burst already paused it.
        if let Some(at) = named {
            pause.until = pause.until.max(at);
        }
    } else {
        pause.attempt += 1;
        // Without a time of GitHub's own, 30 seconds, doubling up to 15 minutes.
        let fallback = now + (30_000i64 << (pause.attempt - 1).min(5)).min(900_000);
        pause.until = pause.until.max(named.unwrap_or(fallback));
        pause.generation = pause.generation.max(lease) + 1;
    }
    pacing.pauses.insert(account.clone(), pause);
}

/// Forgets how many refusals came in a row once a request gets through.
pub(crate) fn succeeded(account: &Account, lease: u64) {
    let now = now();
    if let Some(pause) = pacing().pauses.get_mut(account)
        && pause.generation == lease
        && pause.until <= now
    {
        pause.attempt = 0;
        pause.until = 0;
    }
}

/// When GitHub says to come back: `retry-after`, in seconds or as a date, else
/// the quota's reset.
pub(crate) fn retry_at<'a>(header: impl Fn(&str) -> Option<&'a str>) -> Option<i64> {
    let now = now();
    let after = header("retry-after").map(str::trim).and_then(|value| {
        if value.bytes().all(|byte| byte.is_ascii_digit()) {
            let seconds: i64 = value.parse().ok()?;
            seconds.checked_mul(1000)?.checked_add(now)
        } else {
            let date = httpdate::parse_http_date(value).ok()?;
            i64::try_from(date.duration_since(UNIX_EPOCH).ok()?.as_millis()).ok()
        }
    });
    after.filter(|at| *at > now).or_else(|| {
        let reset = header("x-ratelimit-reset")?.trim().parse::<i64>().ok()?;
        reset.checked_mul(1000).filter(|at| *at > now)
    })
}
