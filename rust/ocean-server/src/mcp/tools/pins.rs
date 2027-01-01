//! Where a new pin goes (`pinOrderKey.ts`), and closing after a turn.

use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
};

use serde_json::Value;
use tokio::task::AbortHandle;

use super::{Call, context::chat};
use crate::mcp::reply::Failure;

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

/// Settles or archives the thread once this run ends. Only the newest request
/// for an action waits: whatever cancels it cancels an older one too.
pub(super) fn close_after_turn(
    call: &Call<'_>,
    action: &str,
    thread: &Value,
    run_id: &str,
) -> Result<(), Failure> {
    static WAITING: LazyLock<Mutex<HashMap<String, AbortHandle>>> = LazyLock::new(Default::default);
    let chat = chat(call)?.clone();
    let field = |name: &str| thread[name].as_str().unwrap_or_default().to_string();
    let (action, project_id, thread_id) = (action.to_string(), field("projectId"), field("id"));
    let run_id = run_id.to_string();
    let key = format!("{action}:{thread_id}");
    let task = tokio::spawn(async move {
        if let Err(error) = chat
            .engine
            .close_after_run(&action, &project_id, &thread_id, &run_id)
            .await
        {
            eprintln!("closing a thread after its turn failed: {error}");
        }
    });
    let older = WAITING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(key, task.abort_handle());
    if let Some(older) = older {
        older.abort();
    }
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
