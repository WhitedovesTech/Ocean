//! Id rules of `packages/provider-core/src/server/IdAllocator.ts`.

use base64::Engine as _;
use sha2::{Digest as _, Sha256};

/// The random part of an allocated id.
pub trait Ids {
    fn uuid_v4(&mut self) -> String;
    /// Time ordered; used for event ids.
    fn uuid_v7(&mut self) -> String;
}

/// JavaScript's `encodeURIComponent`.
pub fn encode_part(part: &str) -> String {
    let mut out = String::with_capacity(part.len());
    for byte in part.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

pub fn join_id(prefix: &str, parts: &[&str]) -> String {
    parts.iter().fold(prefix.to_string(), |mut id, part| {
        id.push(':');
        id.push_str(&encode_part(part));
        id
    })
}

fn compact_digest(key: &str) -> String {
    let digest = Sha256::digest(key.as_bytes());
    let mut encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);
    encoded.truncate(22);
    encoded
}

pub fn shared_provider_session(instance_id: &str) -> String {
    join_id(
        "provider-session",
        &["provider-instance", instance_id, "shared"],
    )
}

pub fn thread_provider_session(instance_id: &str, thread_id: &str, uuid: &str) -> String {
    join_id(
        "provider-session",
        &["provider-instance", instance_id, "thread", thread_id, uuid],
    )
}

pub fn run(thread_id: &str, ordinal: i64) -> String {
    join_id(
        "run",
        &["thread", thread_id, "ordinal", &ordinal.to_string()],
    )
}

pub fn run_attempt(run_id: &str, attempt_ordinal: i64) -> String {
    join_id(
        "run-attempt",
        &[&compact_digest(run_id), &attempt_ordinal.to_string()],
    )
}

pub fn root_node(run_id: &str) -> String {
    join_id("node", &["run", &compact_digest(run_id)])
}

pub fn root_node_attempt(run_id: &str, attempt_ordinal: i64) -> String {
    join_id(
        "node",
        &["run", &compact_digest(run_id), &attempt_ordinal.to_string()],
    )
}

pub fn user_turn_item(message_id: &str) -> String {
    join_id("turn-item", &["message", message_id])
}

pub fn run_signal_turn_item(run_id: &str, signal: &str) -> String {
    join_id("turn-item", &["run", run_id, "signal", signal])
}

/// `derive.providerThread` for an id Ocean stands in for a native one.
pub fn provider_thread(driver: &str, native_thread_id: &str) -> String {
    join_id(
        "provider-thread",
        &["provider", driver, "native-thread", native_thread_id],
    )
}

pub fn pending_provider_thread(driver: &str, attempt_id: &str) -> String {
    let key = join_id("pending", &[driver, attempt_id]);
    format!("provider-thread:{}", compact_digest(&key))
}

pub fn turn_item_from_provider_item(driver: &str, native_item_id: &str) -> String {
    join_id(
        "turn-item",
        &["provider", driver, "native-item", native_item_id],
    )
}

pub fn checkpoint_scope(thread_id: &str, name: &str) -> String {
    join_id("checkpoint-scope", &["thread", thread_id, "name", name])
}
