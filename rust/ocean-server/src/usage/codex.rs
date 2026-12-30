//! Codex rollouts (`codexUsage.ts`). Counters carry no model or tier, so both
//! are kept from earlier lines; the state is saved in Node's shape.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::records::{Record, Speed, Totals, parse_json, timestamp_of};

/// The largest integer a JavaScript number holds exactly.
const SAFE: f64 = 9_007_199_254_740_991.0;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Usage {
    input_tokens: u64,
    cached_input_tokens: u64,
    cache_write_input_tokens: u64,
    output_tokens: u64,
    reasoning_output_tokens: u64,
    total_tokens: u64,
}

impl Usage {
    fn fields(&self) -> [u64; 6] {
        [
            self.input_tokens,
            self.cached_input_tokens,
            self.cache_write_input_tokens,
            self.output_tokens,
            self.reasoning_output_tokens,
            self.total_tokens,
        ]
    }

    /// The counts, when they agree with each other.
    fn checked(fields: [i128; 6]) -> Option<Usage> {
        if fields
            .iter()
            .any(|field| *field < 0 || *field > SAFE as i128)
        {
            return None;
        }
        let [input, cached, written, output, reasoning, total] = fields.map(|field| field as u64);
        (cached + written <= input && reasoning <= output && total >= input + output).then_some(
            Usage {
                input_tokens: input,
                cached_input_tokens: cached,
                cache_write_input_tokens: written,
                output_tokens: output,
                reasoning_output_tokens: reasoning,
                total_tokens: total,
            },
        )
    }

    fn read(value: &Value) -> Option<Usage> {
        let raw = value.as_object()?;
        let input = raw.get("input_tokens")?.as_f64()?;
        let output = raw.get("output_tokens")?.as_f64()?;
        let whole =
            |count: f64| (count.fract() == 0.0 && count.abs() <= SAFE).then_some(count as i128);
        let field = |name: &str, or: f64| match raw.get(name) {
            None => whole(or),
            Some(value) => whole(value.as_f64()?),
        };
        Usage::checked([
            whole(input)?,
            field("cached_input_tokens", 0.0)?,
            field("cache_write_input_tokens", 0.0)?,
            whole(output)?,
            field("reasoning_output_tokens", 0.0)?,
            field("total_tokens", input + output)?,
        ])
    }

    /// The first counts plus the second, or minus them.
    fn combine(first: Option<&Usage>, second: &Usage, sign: i128) -> Option<Usage> {
        let first = first.map_or([0; 6], Usage::fields);
        let second = second.fields();
        let mut out = [0i128; 6];
        for (at, field) in out.iter_mut().enumerate() {
            *field = i128::from(first[at]) + sign * i128::from(second[at]);
        }
        Usage::checked(out)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Tier {
    Standard,
    Fast,
    Ultrafast,
}

impl Tier {
    fn speed(self) -> Speed {
        match self {
            Tier::Standard => Speed::Standard,
            Tier::Fast => Speed::Fast,
            Tier::Ultrafast => Speed::Ultrafast,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Request {
    timestamp_ms: i64,
    model: String,
    turn_id: String,
    speed: Tier,
    saw_thread_settings: bool,
    usage: Usage,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct State {
    model: String,
    speed: Tier,
    session_id: String,
    #[serde(deserialize_with = "required")]
    last_usage_signature: Option<String>,
    #[serde(deserialize_with = "required")]
    last_cumulative_usage: Option<Usage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sequence_start_signature: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    latest_cumulative_at_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    unreported_requests: Option<Vec<Request>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    request_ledger_active: Option<bool>,
    malformed_records: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    malformed_record_timestamps: Option<Vec<i64>>,
    saw_session_meta: bool,
    model_provider: String,
    turn_id: String,
    saw_thread_settings: bool,
    suppressing_fork_copies: bool,
    fork_copy_anchor_ms: i64,
}

/// A field that must be there, though it may be null.
fn required<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)
}

/// Lines closer together than this after a fork are copies of the parent's.
const FORK_COPY_MAX_GAP_MS: i64 = 1000;

impl Default for State {
    fn default() -> Self {
        State {
            model: String::new(),
            speed: Tier::Standard,
            session_id: String::new(),
            last_usage_signature: None,
            last_cumulative_usage: None,
            sequence_start_signature: None,
            latest_cumulative_at_ms: None,
            unreported_requests: None,
            request_ledger_active: None,
            malformed_records: 0,
            malformed_record_timestamps: None,
            saw_session_meta: false,
            model_provider: String::new(),
            turn_id: String::new(),
            saw_thread_settings: false,
            suppressing_fork_copies: false,
            fork_copy_anchor_ms: 0,
        }
    }
}

fn signature(usage: &Usage) -> String {
    serde_json::to_string(usage).unwrap_or_default()
}

fn forked(payload: &Value) -> bool {
    payload["forked_from_id"].is_string()
        || payload["source"]["subagent"]["thread_spawn"]["parent_thread_id"].is_string()
}

impl State {
    pub(super) fn malformed(&self) -> Vec<i64> {
        self.malformed_record_timestamps.clone().unwrap_or_default()
    }

    fn date_baseline(&mut self, at: i64) {
        self.latest_cumulative_at_ms =
            Some(self.latest_cumulative_at_ms.map_or(at, |held| held.max(at)));
    }

    /// Zeroed counters forget where the sequence started.
    fn rebase(&mut self, cumulative: Usage, at: i64) {
        self.last_cumulative_usage = Some(cumulative);
        self.date_baseline(at);
        self.unreported_requests = None;
        if cumulative.input_tokens + cumulative.output_tokens == 0 {
            self.sequence_start_signature = None;
        }
    }

    fn advance(&mut self, last: &Usage) {
        self.last_cumulative_usage = Usage::combine(self.last_cumulative_usage.as_ref(), last, 1);
    }

    fn fork_copy(&mut self, at: i64) -> bool {
        if !self.suppressing_fork_copies {
            return false;
        }
        if at - self.fork_copy_anchor_ms < FORK_COPY_MAX_GAP_MS {
            self.fork_copy_anchor_ms = at;
            return true;
        }
        self.suppressing_fork_copies = false;
        self.last_usage_signature = None;
        false
    }

    fn note_malformed(&mut self, at: i64, count: usize) {
        self.malformed_records += count as u64;
        self.malformed_record_timestamps
            .get_or_insert_default()
            .extend(std::iter::repeat_n(at, count));
    }

    fn attribution(&self, at: i64, usage: Usage) -> Request {
        Request {
            timestamp_ms: at,
            model: self.model.clone(),
            turn_id: self.turn_id.clone(),
            speed: self.speed,
            saw_thread_settings: self.saw_thread_settings,
            usage,
        }
    }

    fn record(&self, request: &Request) -> Record {
        let usage = &request.usage;
        let unresolved = (!request.saw_thread_settings
            && self.model_provider == "openai"
            && !self.session_id.is_empty()
            && !request.turn_id.is_empty())
        .then(|| request.turn_id.clone());
        Record {
            provider: "codex",
            timestamp_ms: request.timestamp_ms,
            model: request.model.clone(),
            rate_model: None,
            session_id: self.session_id.clone(),
            totals: Totals {
                // Codex counts the cached part inside the input.
                uncached_input: usage.input_tokens
                    - usage.cached_input_tokens
                    - usage.cache_write_input_tokens,
                cached_input: usage.cached_input_tokens,
                cache_creation: usage.cache_write_input_tokens,
                output: usage.output_tokens,
                reasoning: usage.reasoning_output_tokens,
            },
            cache_creation_1h: None,
            reported_cost: None,
            speed: request.speed.speed(),
            model_calls: None,
            unresolved_turn: unresolved,
            dedupe_key: None,
        }
    }
}

/// Requests an interrupted turn made that no counter reported: only when the
/// pending records account for the whole gap.
fn unreported(
    previous: Option<&Usage>,
    cumulative: &Usage,
    last: &Usage,
    pending: Option<&Vec<Request>>,
) -> Option<Vec<Request>> {
    let previous = previous?;
    let pending = pending?;
    for (at, field) in cumulative.fields().iter().enumerate() {
        let gap = i128::from(*field) - i128::from(previous.fields()[at]);
        let sum: i128 = pending
            .iter()
            .map(|request| i128::from(request.usage.fields()[at]))
            .sum();
        if gap != sum {
            return None;
        }
    }
    let last_pending = pending.last()?;
    let remainder = Usage::combine(Some(&last_pending.usage), last, -1)?;
    let mut bridged = pending[..pending.len() - 1].to_vec();
    bridged.push(Request {
        usage: remainder,
        ..last_pending.clone()
    });
    bridged.retain(|request| request.usage.input_tokens + request.usage.output_tokens > 0);
    Some(bridged)
}

/// How many pending requests a rewound counter can neither bill nor rule out.
fn discarded(pending: Option<&Vec<Request>>, last: &Usage) -> usize {
    let Some(pending) = pending else {
        return 0;
    };
    match pending.last() {
        Some(final_request) => pending.len() - usize::from(final_request.usage == *last),
        None => 0,
    }
}

pub(super) fn line(line: &str, state: &mut State, out: &mut Vec<Record>) {
    let Some(record) = parse_json(line) else {
        return;
    };
    let payload = &record["payload"];
    if !payload.is_object() && !payload.is_array() {
        return;
    }
    let kind = payload["type"].as_str();

    if record["type"] == "session_meta" {
        // Only the first names this session; copied ancestors' do not.
        if state.saw_session_meta {
            return;
        }
        state.saw_session_meta = true;
        let id = match &payload["id"] {
            Value::Null => &payload["session_id"],
            id => id,
        };
        if let Some(id) = id.as_str() {
            state.session_id = id.into();
        }
        if let Some(provider) = payload["model_provider"].as_str() {
            state.model_provider = provider.into();
        }
        if let Some(at) = timestamp_of(&record["timestamp"])
            && forked(payload)
        {
            state.suppressing_fork_copies = true;
            state.fork_copy_anchor_ms = at;
        }
        return;
    }

    if record["type"] == "turn_context" {
        state.request_ledger_active = Some(false);
        if let Some(model) = payload["model"].as_str() {
            state.model = model.into();
        }
        // Recovering history needs this context's own turn and model.
        state.turn_id = match (payload["turn_id"].as_str(), payload["model"].as_str()) {
            (Some(turn), Some(model)) if !model.is_empty() => turn.into(),
            _ => String::new(),
        };
        return;
    }

    if record["type"] == "token_usage_record" {
        let (Some(at), Some(usage)) = (
            timestamp_of(&record["timestamp"]),
            Usage::read(&payload["usage"]),
        ) else {
            return;
        };
        if state.model.is_empty() || state.fork_copy(at) {
            return;
        }
        if let Some(response) = payload["response_id"].as_str().filter(|id| !id.is_empty()) {
            let pending = state.unreported_requests.take().unwrap_or_default();
            state.request_ledger_active = Some(true);
            for request in &pending {
                state.advance(&request.usage);
            }
            state.advance(&usage);
            state.date_baseline(at);
            out.extend(pending.iter().map(|request| state.record(request)));
            let mut entry = state.record(&state.attribution(at, usage));
            entry.dedupe_key = Some(json!(["codex", state.session_id, response]).to_string());
            out.push(entry);
            return;
        }
        state.request_ledger_active = Some(false);
        let request = state.attribution(at, usage);
        state
            .unreported_requests
            .get_or_insert_default()
            .push(request);
        return;
    }

    if kind == Some("thread_settings_applied") {
        state.saw_thread_settings = true;
        let settings = &payload["thread_settings"];
        if settings.is_object() || settings.is_array() {
            state.speed = match settings["service_tier"].as_str() {
                Some("priority" | "fast") => Tier::Fast,
                Some("ultrafast") => Tier::Ultrafast,
                _ => Tier::Standard,
            };
        }
        return;
    }

    if kind != Some("token_count") {
        return;
    }
    let info = &payload["info"];
    if !info.is_object() && !info.is_array() {
        return;
    }
    let Some(at) = timestamp_of(&record["timestamp"]) else {
        return;
    };
    if state.model.is_empty() {
        return;
    }
    let last = Usage::read(&info["last_token_usage"]);
    let has_cumulative = !info["total_token_usage"].is_null();
    let cumulative = has_cumulative
        .then(|| Usage::read(&info["total_token_usage"]))
        .flatten();

    if state.fork_copy(at) {
        // Copied history is billed in the parent but sets the child's baseline.
        let signed = last.as_ref().map(signature);
        if let Some(cumulative) = cumulative {
            state.rebase(cumulative, at);
        } else if let Some(last) = &last
            && !has_cumulative
            && signed != state.last_usage_signature
        {
            state.advance(last);
            state.date_baseline(at);
        }
        state.last_usage_signature = signed;
        return;
    }

    // Identified requests are what counts while a ledger is in use.
    if state.request_ledger_active == Some(true) {
        if let Some(cumulative) = cumulative {
            state.rebase(cumulative, at);
        }
        return;
    }

    let previous = state.last_cumulative_usage;
    let latest = state.latest_cumulative_at_ms;
    let pending = state.unreported_requests.clone();
    // A valid counter is the next baseline even beside a broken request.
    if let Some(cumulative) = cumulative {
        state.rebase(cumulative, at);
    }
    let Some(last) = last.filter(|_| !has_cumulative || cumulative.is_some()) else {
        state.note_malformed(at, 1);
        return;
    };
    // Counters of nothing report a context size, not a request.
    if last.input_tokens + last.output_tokens == 0 {
        state.last_usage_signature = None;
        return;
    }
    if cumulative.is_some() && cumulative == previous {
        return;
    }
    if last.total_tokens != last.input_tokens + last.output_tokens {
        state.note_malformed(at, 1);
        return;
    }

    let signed = signature(&last);
    let mut bridged = Vec::new();
    if let Some(cumulative) = cumulative {
        // A session resumed in a new process restarts its counters here.
        let restarted = cumulative == last;
        let start = format!("[{at},{signed}]");
        // Only the same event is a replay.
        if restarted && state.sequence_start_signature.as_deref() == Some(start.as_str()) {
            state.last_cumulative_usage = previous;
            if latest.is_none() {
                state.latest_cumulative_at_ms = None;
            }
            return;
        }
        let lowered = previous.is_some_and(|previous| {
            cumulative
                .fields()
                .iter()
                .zip(previous.fields())
                .any(|(now, before)| *now < before)
        });
        let rewound = lowered && latest.is_some_and(|latest| at > latest);
        let reconciled = match previous {
            Some(previous) if !rewound => cumulative
                .fields()
                .iter()
                .zip(previous.fields())
                .zip(last.fields())
                .all(|((now, before), last)| {
                    i128::from(*now) - i128::from(before) == i128::from(last)
                }),
            _ => Usage::combine(Some(&cumulative), &last, -1).is_some(),
        };
        if !restarted && !reconciled {
            match unreported(previous.as_ref(), &cumulative, &last, pending.as_ref()) {
                Some(found) => bridged = found,
                None => {
                    // A rejected counter older than the baseline is a replay.
                    let replayed = latest.is_some_and(|latest| {
                        at < latest
                            || (at == latest
                                && lowered
                                && cumulative.input_tokens + cumulative.output_tokens > 0)
                    });
                    if replayed {
                        state.last_cumulative_usage = previous;
                        if pending.is_some() {
                            state.unreported_requests = pending;
                        }
                    }
                    state.note_malformed(at, 1);
                    return;
                }
            }
        } else if !restarted && rewound {
            state.note_malformed(at, discarded(pending.as_ref(), &last));
        }
        if restarted {
            state.sequence_start_signature = Some(start);
        }
    } else {
        if state.last_usage_signature.as_deref() == Some(signed.as_str()) {
            return;
        }
        // Expected totals move on, so a repeat as a counter is stale.
        let Some(advanced) = Usage::combine(previous.as_ref(), &last, 1) else {
            state.note_malformed(at, 1);
            return;
        };
        state.last_cumulative_usage = Some(advanced);
        state.date_baseline(at);
    }
    state.last_usage_signature = Some(signed);
    out.extend(bridged.iter().map(|request| state.record(request)));
    out.push(state.record(&state.attribution(at, last)));
}
