//! What a usage record is (`provider-core/src/server/usage.ts`), and how
//! Claude's transcripts give them (`claudeUsage.ts`).

use serde_json::Value;

/// The kinds a record can name. Ones this server does not read are kept so
/// their saved history survives.
pub(super) const PROVIDERS: [&str; 8] = [
    "claude",
    "codex",
    "grok",
    "cursor",
    "opencode",
    "antigravity",
    "pi",
    "muse",
];

pub(super) fn provider_name(name: &str) -> Option<&'static str> {
    PROVIDERS.iter().find(|known| **known == name).copied()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Speed {
    Standard,
    Fast,
    Ultrafast,
}

impl Speed {
    pub(super) const ALL: [Speed; 3] = [Speed::Standard, Speed::Fast, Speed::Ultrafast];
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Totals {
    pub uncached_input: u64,
    pub cached_input: u64,
    pub cache_creation: u64,
    pub output: u64,
    pub reasoning: u64,
}

impl Totals {
    pub(super) fn add(&mut self, other: &Totals) {
        self.uncached_input += other.uncached_input;
        self.cached_input += other.cached_input;
        self.cache_creation += other.cache_creation;
        self.output += other.output;
        self.reasoning += other.reasoning;
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Record {
    pub provider: &'static str,
    pub timestamp_ms: i64,
    pub model: String,
    pub rate_model: Option<String>,
    pub session_id: String,
    pub totals: Totals,
    /// The part of the cache writes kept for an hour.
    pub cache_creation_1h: Option<u64>,
    pub reported_cost: Option<f64>,
    pub speed: Speed,
    /// Requests summed into one turn summary, when more than one.
    pub model_calls: Option<u64>,
    pub unresolved_turn: Option<String>,
    pub dedupe_key: Option<String>,
}

/// `tokenCount`.
pub(super) fn token_count(value: &Value) -> u64 {
    value
        .as_f64()
        .filter(|count| count.is_finite() && *count > 0.0)
        .map_or(0, |count| count as u64)
}

/// `Date.parse` of the instants transcripts write.
pub(super) fn parse_instant(value: &str) -> Option<i64> {
    if let Ok(instant) = value.parse::<jiff::Timestamp>() {
        return Some(instant.as_millisecond());
    }
    // A date alone is UTC; a time without an offset is this machine's.
    if value.len() == 10 {
        let midnight = value.parse::<jiff::civil::Date>().ok()?.at(0, 0, 0, 0);
        return jiff::tz::TimeZone::UTC
            .to_timestamp(midnight)
            .ok()
            .map(|instant| instant.as_millisecond());
    }
    jiff::tz::TimeZone::system()
        .to_timestamp(value.parse::<jiff::civil::DateTime>().ok()?)
        .ok()
        .map(|instant| instant.as_millisecond())
}

pub(super) fn timestamp_of(value: &Value) -> Option<i64> {
    parse_instant(value.as_str()?)
}

/// `JSON.parse`, which also accepts half of a surrogate pair written alone.
pub(super) fn parse_json(line: &str) -> Option<Value> {
    match serde_json::from_str(line) {
        Ok(value) => Some(value),
        Err(_) if line.contains("\\u") => serde_json::from_str(&without_lone_surrogates(line)).ok(),
        Err(_) => None,
    }
}

fn without_lone_surrogates(line: &str) -> String {
    let bytes = line.as_bytes();
    let unit = |at: usize| -> Option<u32> {
        if bytes.get(at) != Some(&b'\\') || bytes.get(at + 1) != Some(&b'u') {
            return None;
        }
        u32::from_str_radix(line.get(at + 2..at + 6)?, 16).ok()
    };
    let mut out = String::with_capacity(line.len());
    let mut copied = 0;
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] != b'\\' {
            at += 1;
            continue;
        }
        match unit(at) {
            Some(0xd800..=0xdbff) => {
                if matches!(unit(at + 6), Some(0xdc00..=0xdfff)) {
                    at += 12;
                    continue;
                }
                out.push_str(&line[copied..at]);
                out.push_str("\\ufffd");
                at += 6;
                copied = at;
            }
            Some(0xdc00..=0xdfff) => {
                out.push_str(&line[copied..at]);
                out.push_str("\\ufffd");
                at += 6;
                copied = at;
            }
            Some(_) => at += 6,
            // Another escape, such as an escaped backslash.
            None => at += 2,
        }
    }
    out.push_str(&line[copied..]);
    out
}

/// Claude Code's stand-in for replies that never reached the API.
pub(super) const CLAUDE_SYNTHETIC_MODEL: &str = "<synthetic>";

fn one_hour(usage: &Value) -> Option<u64> {
    Some(token_count(
        &usage.get("cache_creation")?["ephemeral_1h_input_tokens"],
    ))
    .filter(|tokens| *tokens > 0)
}

fn claude_totals(usage: &Value) -> Totals {
    let output = token_count(&usage["output_tokens"]);
    let thought = &usage["output_tokens_details"]["thinking_tokens"];
    let thinking = if thought.is_number() {
        token_count(thought)
    } else {
        0
    };
    Totals {
        uncached_input: token_count(&usage["input_tokens"]),
        cached_input: token_count(&usage["cache_read_input_tokens"]),
        cache_creation: token_count(&usage["cache_creation_input_tokens"]),
        output,
        reasoning: output.min(thinking),
    }
}

/// `parseClaudeRecord`. A message's key repeats for each of its blocks, so it
/// is counted once with the highest of each count.
pub(super) fn claude_line(line: &str, out: &mut Vec<Record>) {
    let Some(record) = parse_json(line) else {
        return;
    };
    if record["type"] != "assistant" {
        return;
    }
    let message = &record["message"];
    let usage = &message["usage"];
    if !usage.is_object() && !usage.is_array() {
        return;
    }
    let Some(timestamp_ms) = timestamp_of(&record["timestamp"]) else {
        return;
    };
    let model = message["model"].as_str().unwrap_or_default();
    if model.is_empty() || model == CLAUDE_SYNTHETIC_MODEL {
        return;
    }
    let message_id = message["id"].as_str();
    let request_id = record["requestId"].as_str();
    let dedupe_key = (message_id.is_some() || request_id.is_some()).then(|| {
        format!(
            "{}:{}",
            message_id.unwrap_or_default(),
            request_id.unwrap_or_default()
        )
    });
    let executor = Record {
        provider: "claude",
        timestamp_ms,
        model: model.into(),
        rate_model: None,
        session_id: record["sessionId"].as_str().unwrap_or_default().into(),
        totals: claude_totals(usage),
        cache_creation_1h: one_hour(usage),
        reported_cost: record["costUSD"].as_f64().filter(|cost| cost.is_finite()),
        speed: if usage["speed"] == "fast" {
            Speed::Fast
        } else {
            Speed::Standard
        },
        model_calls: None,
        unresolved_turn: None,
        dedupe_key,
    };
    let at = out.len();
    out.push(executor);
    // Advisor calls run on another model and are only listed in `iterations`.
    for (index, iteration) in usage["iterations"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        if iteration["type"] != "advisor_message" {
            continue;
        }
        let advisor = iteration["model"].as_str().unwrap_or_default();
        if advisor.is_empty() || advisor == CLAUDE_SYNTHETIC_MODEL {
            continue;
        }
        let executor = &out[at];
        out.push(Record {
            model: advisor.into(),
            totals: claude_totals(iteration),
            cache_creation_1h: one_hour(iteration),
            reported_cost: None,
            dedupe_key: executor
                .dedupe_key
                .as_ref()
                .map(|key| format!("{key}:advisor:{index}")),
            ..executor.clone()
        });
    }
}
