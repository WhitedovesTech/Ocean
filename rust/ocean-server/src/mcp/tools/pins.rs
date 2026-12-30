//! Where a new pin goes (`pinOrderKey.ts`), and settling after a turn.

use std::{
    collections::HashSet,
    sync::{LazyLock, Mutex},
    time::Duration,
};

use serde_json::json;

use super::{Call, context::chat};
use crate::{mcp::reply::Failure, storage::Store};

const DIGITS: &[u8] = b"abcdefghijklmnopqrstuvwxyz";
/// Keys with this prefix sort before every plain key.
const LEADING_TIER: &str = "0";

fn valid(key: &str) -> bool {
    let key = key.strip_prefix(LEADING_TIER).unwrap_or(key);
    !key.is_empty() && key.bytes().all(|byte| DIGITS.contains(&byte)) && !key.ends_with('a')
}

/// The midpoint of two digit strings read as fractions; `""` is an open bound.
fn midpoint(low: &[u8], high: &[u8]) -> String {
    if !high.is_empty() {
        let mut shared = 0;
        while high.get(shared) == Some(low.get(shared).unwrap_or(&DIGITS[0])) {
            shared += 1;
        }
        if shared > 0 {
            let rest = midpoint(low.get(shared..).unwrap_or_default(), &high[shared..]);
            return format!("{}{rest}", String::from_utf8_lossy(&high[..shared]));
        }
    }
    let index = |byte: u8| DIGITS.iter().position(|digit| *digit == byte).unwrap_or(0);
    let low_digit = low.first().map_or(0, |byte| index(*byte));
    let high_digit = high.first().map_or(DIGITS.len(), |byte| index(*byte));
    if high_digit - low_digit > 1 {
        let middle = (low_digit + high_digit).div_ceil(2);
        return char::from(DIGITS[middle]).to_string();
    }
    if high.len() > 1 {
        return char::from(high[0]).to_string();
    }
    let rest = midpoint(low.get(1..).unwrap_or_default(), &[]);
    format!("{}{rest}", char::from(DIGITS[low_digit]))
}

/// A key above `first`, the topmost pin's; none when that one is corrupt.
pub(super) fn before(first: Option<&str>) -> Option<String> {
    let after = first.unwrap_or_default();
    if !after.is_empty() && !valid(after) {
        return None;
    }
    match after.strip_prefix(LEADING_TIER) {
        Some(rest) => Some(format!("{LEADING_TIER}{}", midpoint(b"", rest.as_bytes()))),
        None => Some(midpoint(b"", after.as_bytes())),
    }
}

/// Settles the thread once this run ends, unless another run follows it.
pub(super) fn settle_after(call: &Call<'_>, thread_id: &str, run_id: &str) -> Result<(), Failure> {
    static WATCHING: LazyLock<Mutex<HashSet<(String, String)>>> = LazyLock::new(Default::default);
    struct Guard((String, String));
    impl Drop for Guard {
        fn drop(&mut self) {
            WATCHING
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&self.0);
        }
    }
    let chat = chat(call)?.clone();
    let Some(database) = call.state.db_path.clone() else {
        return Err(super::context::unavailable());
    };
    let key = (thread_id.to_string(), run_id.to_string());
    if !WATCHING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(key.clone())
    {
        return Ok(());
    }
    let (thread_id, run_id) = key.clone();
    tokio::spawn(async move {
        let _guard = Guard(key);
        // A turn that runs longer than a day is left unsettled.
        for _ in 0..86_400 {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let shell = Store::open(&database)
                .ok()
                .and_then(|store| {
                    store
                        .read_thread_shells(Some(std::slice::from_ref(&thread_id)), false)
                        .ok()
                })
                .and_then(|mut shells| shells.pop());
            let Some(shell) = shell else { return };
            if shell["activeRunId"].as_str() == Some(run_id.as_str()) {
                continue;
            }
            let command = json!({
                "type": "thread.settle",
                "commandId": format!("server:settle-after-run:{run_id}"),
                "threadId": thread_id,
                "expectedLatestRunId": run_id,
            });
            // Refused when the thread has moved on, which leaves it open.
            let _ = chat.engine.dispatch(command);
            return;
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places_a_pin_above_the_first() {
        // `pinOrderKeyBetween(null, key)` of Node.
        assert_eq!(before(None).as_deref(), Some("n"));
        assert_eq!(before(Some("n")).as_deref(), Some("h"));
        assert_eq!(before(Some("b")).as_deref(), Some("an"));
        assert_eq!(before(Some("0n")).as_deref(), Some("0h"));
        assert_eq!(before(Some("na")), None);
    }
}
