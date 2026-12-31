//! Node's id rules (`packages/provider-core/src/server/IdAllocator.ts`). Stored
//! rows are keyed by these strings, so both servers must build the same ones.

use std::fmt::Write as _;

use sha2::{Digest, Sha256};

/// JavaScript's `encodeURIComponent`.
pub fn encode(part: &str) -> String {
    let mut out = String::with_capacity(part.len());
    for byte in part.bytes() {
        if byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
            )
        {
            out.push(byte as char);
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

pub fn join(prefix: &str, parts: &[&str]) -> String {
    let mut out = prefix.to_string();
    for part in parts {
        out.push(':');
        out.push_str(&encode(part));
    }
    out
}

fn from_provider_item(prefix: &str, driver: &str, native_item_id: &str) -> String {
    join(prefix, &["provider", driver, "native-item", native_item_id])
}

pub fn node_from_item(driver: &str, native_item_id: &str) -> String {
    from_provider_item("node", driver, native_item_id)
}

pub fn message_from_item(driver: &str, native_item_id: &str) -> String {
    from_provider_item("message", driver, native_item_id)
}

pub fn turn_item_from_item(driver: &str, native_item_id: &str) -> String {
    from_provider_item("turn-item", driver, native_item_id)
}

pub fn provider_turn(driver: &str, native_turn_id: &str) -> String {
    join(
        "provider-turn",
        &["provider", driver, "native-turn", native_turn_id],
    )
}

pub fn provider_thread(driver: &str, native_thread_id: &str) -> String {
    join(
        "provider-thread",
        &["provider", driver, "native-thread", native_thread_id],
    )
}

pub fn thread_from_provider_thread(driver: &str, native_thread_id: &str) -> String {
    join(
        "thread",
        &["provider", driver, "native-thread", native_thread_id],
    )
}

/// Subagent thread ids are a short hash, because agents quote them back.
pub fn subagent_thread(driver: &str, native_thread_id: &str) -> String {
    let digest = Sha256::digest(thread_from_provider_thread(driver, native_thread_id).as_bytes());
    let mut out = String::from("thread:subagent:");
    for byte in digest.iter().take(8) {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

pub fn approval_node(request_id: &str) -> String {
    join("node", &["runtime-request", request_id])
}

pub fn approval_turn_item(request_id: &str) -> String {
    join("turn-item", &["runtime-request", request_id])
}

/// `allocate.runtimeRequest`; `uuid` comes from the host's random source.
pub fn runtime_request(
    driver: &str,
    provider_turn_id: &str,
    native_request_id: &str,
    uuid: &str,
) -> String {
    join(
        "runtime-request",
        &[
            "provider",
            driver,
            "provider-turn",
            provider_turn_id,
            "native-request",
            native_request_id,
            uuid,
        ],
    )
}

/// `allocate.plan`; `uuid` comes from the host's random source.
pub fn plan(thread_id: &str, driver: &str, run_id: &str, uuid: &str) -> String {
    join(
        "plan",
        &["thread", thread_id, "provider", driver, "run", run_id, uuid],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_node_ids() {
        assert_eq!(encode("a:b c!*'()~%"), "a%3Ab%20c!*'()~%25");
        assert_eq!(
            turn_item_from_item("codex", "call_1:thread"),
            "turn-item:provider:codex:native-item:call_1%3Athread"
        );
    }
}
