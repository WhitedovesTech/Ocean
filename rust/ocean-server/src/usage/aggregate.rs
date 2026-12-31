//! Records into the buckets the Usage page shows (`usageAggregation.ts`).
//! Sums are taken in Node's order, so the same files give the same numbers.

use std::collections::HashSet;

use indexmap::{IndexMap, IndexSet};
use jiff::{Timestamp, tz::TimeZone};
use ocean_git::refs::compare_names;
use serde_json::{Map, Value, json};

use super::{
    antigravity,
    pricing::{self, Categories, RateTable, Source},
    records::{Record, Speed, Totals},
};
use crate::time;

const HOUR_MS: i64 = 60 * 60 * 1000;
const MAX_DATE_MS: i64 = 8_640_000_000_000_000;

/// The day an instant falls on in the zone asked for, UTC when unknown.
pub(super) struct Days(TimeZone);

impl Days {
    pub(super) fn new(zone: &str) -> Days {
        Days(TimeZone::get(zone).unwrap_or_else(|_| offset_zone(zone).unwrap_or(TimeZone::UTC)))
    }

    pub(super) fn day(&self, ms: i64) -> Option<String> {
        if ms.abs() > MAX_DATE_MS {
            return None;
        }
        let instant = Timestamp::from_millisecond(ms).ok()?;
        Some(self.0.to_datetime(instant).date().to_string())
    }
}

/// A zone written as an offset, such as `+05:30`.
fn offset_zone(zone: &str) -> Option<TimeZone> {
    let sign = match zone.chars().next()? {
        '+' => 1,
        '-' => -1,
        _ => return None,
    };
    let rest = zone[1..].replace(':', "");
    if !matches!(rest.len(), 2 | 4) || !rest.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let hours: i32 = rest[..2].parse().ok()?;
    let minutes: i32 = rest.get(2..4).map_or(Ok(0), str::parse).ok()?;
    let offset = jiff::tz::Offset::from_seconds(sign * (hours * 3600 + minutes * 60)).ok()?;
    Some(TimeZone::fixed(offset))
}

/// What keeps a record: the days asked for, or the exact hours.
#[derive(Debug, Clone, Copy)]
pub(super) struct Window<'a> {
    pub since_day: &'a str,
    pub until_day: &'a str,
    /// The instants of an hourly request.
    pub hours: Option<(i64, i64)>,
}

impl Window<'_> {
    pub(super) fn holds(&self, days: &Days, ms: i64) -> bool {
        if let Some((since, until)) = self.hours {
            return ms >= since && ms < until;
        }
        days.day(ms)
            .is_some_and(|day| day.as_str() >= self.since_day && day.as_str() <= self.until_day)
    }
}

/// `resolveModelAliases`: follows chains, and drops names that go in a circle.
pub(super) fn aliases(written: &Value) -> IndexMap<String, String> {
    let empty = Map::new();
    let written = written.as_object().unwrap_or(&empty);
    let next = |model: &str| written.get(model).and_then(Value::as_str);
    let mut memo: IndexMap<String, Option<String>> = IndexMap::new();
    for model in written.keys() {
        if memo.contains_key(model) {
            continue;
        }
        let mut path = Vec::new();
        let mut target = model.clone();
        while let Some(further) = next(&target)
            && !memo.contains_key(&target)
        {
            path.push(target.clone());
            // Nothing marks both the walk in progress and paths ending in a circle.
            memo.insert(target, None);
            target = further.to_string();
        }
        let terminal = if next(&target).is_some() {
            memo.get(&target).cloned().flatten()
        } else {
            Some(target)
        };
        for alias in path {
            memo.insert(alias, terminal.clone());
        }
    }
    written
        .keys()
        .filter_map(|model| Some((model.clone(), memo.get(model)?.clone()?)))
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Selector {
    provider: Option<String>,
    model: String,
}

/// `UsageModelFilter`, in the one form equal filters share.
#[derive(Debug, Clone, Default)]
pub(super) struct Filter {
    include: Option<Vec<Selector>>,
    exclude: Option<Vec<Selector>>,
}

fn selectors(written: &[Value]) -> Vec<Selector> {
    let mut by_key: IndexMap<String, Selector> = IndexMap::new();
    for selector in written {
        let provider = selector["provider"].as_str().map(|p| p.trim().to_string());
        let model = selector["model"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_string();
        by_key.insert(
            json!([provider, model]).to_string(),
            Selector { provider, model },
        );
    }
    by_key.sort_by(|a, _, b, _| a.encode_utf16().cmp(b.encode_utf16()));
    by_key.into_values().collect()
}

fn selectors_json(selectors: &[Selector]) -> Value {
    selectors
        .iter()
        .map(|selector| match &selector.provider {
            Some(provider) => json!({"provider": provider, "model": selector.model}),
            None => json!({"model": selector.model}),
        })
        .collect()
}

impl Filter {
    pub(super) fn read(written: &Value) -> Option<Filter> {
        if !written.is_object() {
            return None;
        }
        let include = written["include"].as_array().map(|list| selectors(list));
        let exclude = written["exclude"]
            .as_array()
            .filter(|list| !list.is_empty())
            .map(|list| selectors(list));
        (include.is_some() || exclude.is_some()).then_some(Filter { include, exclude })
    }

    pub(super) fn to_json(&self) -> Value {
        let mut out = Map::new();
        if let Some(include) = &self.include {
            out.insert("include".into(), selectors_json(include));
        }
        if let Some(exclude) = &self.exclude {
            out.insert("exclude".into(), selectors_json(exclude));
        }
        Value::Object(out)
    }

    /// Matches original names, so an alias cannot pull excluded usage in.
    fn keeps(&self, record: &Record) -> bool {
        let model = record.model.trim();
        let matches = |selector: &Selector| {
            selector.model == model
                && selector
                    .provider
                    .as_deref()
                    .is_none_or(|provider| provider == record.provider)
        };
        self.include
            .as_ref()
            .is_none_or(|list| list.iter().any(matches))
            && !self
                .exclude
                .as_ref()
                .is_some_and(|list| list.iter().any(matches))
    }
}

#[derive(Debug, Clone, Default)]
struct Bucket {
    totals: Totals,
    cost: f64,
    savings: f64,
    priced_cached: u64,
    categories: Option<Categories>,
    fast: f64,
    ultrafast: f64,
    premium: f64,
    records: u64,
    unpriced_records: u64,
    unpriced_tokens: u64,
    reported_records: u64,
    sessions: IndexSet<String>,
}

impl Bucket {
    fn add_categories(&mut self, add: Option<Categories>) {
        if let Some(add) = add {
            self.categories = Some(match self.categories {
                None => add,
                Some(sum) => sum.plus(&add),
            });
        }
    }

    fn record(&mut self, record: &Record, rates: &RateTable, overrides: &RateTable) {
        let priced = pricing::price(rates, record, overrides);
        self.totals.add(&record.totals);
        self.cost += priced.cost;
        self.add_categories(priced.categories);
        if record.speed == Speed::Fast {
            self.fast += priced.cost;
        }
        if record.speed == Speed::Ultrafast {
            self.ultrafast += priced.cost;
        }
        self.premium += priced.speed_premium;
        if let Some(savings) = priced.cache_savings {
            self.savings += savings;
            self.priced_cached += record.totals.cached_input;
        }
        self.records += 1;
        if priced.source == Source::Unpriced {
            let totals = &record.totals;
            self.unpriced_records += 1;
            self.unpriced_tokens +=
                totals.uncached_input + totals.cached_input + totals.cache_creation + totals.output;
        }
        if priced.source == Source::ProviderReported {
            self.reported_records += 1;
        }
    }

    fn merge(&mut self, other: &Bucket) {
        self.totals.add(&other.totals);
        self.cost += other.cost;
        self.add_categories(other.categories);
        self.fast += other.fast;
        self.ultrafast += other.ultrafast;
        self.premium += other.premium;
        self.savings += other.savings;
        self.priced_cached += other.priced_cached;
        self.records += other.records;
        self.unpriced_records += other.unpriced_records;
        self.unpriced_tokens += other.unpriced_tokens;
        self.reported_records += other.reported_records;
        for session in &other.sessions {
            self.sessions.insert(session.clone());
        }
    }
}

/// How records are read and priced.
pub(super) struct Pricing<'a> {
    pub rates: &'a RateTable,
    pub overrides: &'a RateTable,
    pub aliases: &'a IndexMap<String, String>,
    pub filter: Option<&'a Filter>,
}

impl Pricing<'_> {
    fn keeps(&self, record: &Record) -> bool {
        self.filter.is_none_or(|filter| filter.keeps(record))
    }

    /// Aliases use the target's rate; only an unpriced target goes through the
    /// provider's own rate naming.
    fn mapped(&self, record: &Record) -> Option<Record> {
        let model = self.aliases.get(&record.model)?;
        let rate_model = pricing::lookup(self.rates, model)
            .is_none()
            .then(|| rate_name(record.provider, model))
            .flatten();
        Some(Record {
            model: model.clone(),
            rate_model,
            ..record.clone()
        })
    }
}

/// The rate table's name for a model a provider records under another.
pub(super) fn rate_name(provider: &str, model: &str) -> Option<String> {
    (provider == "antigravity").then(|| antigravity::rate_model(model))
}

/// One file's records, summed per day and model, whatever window is asked for.
#[derive(Debug)]
pub(super) struct Rollup {
    buckets: Vec<(String, &'static str, String, Bucket)>,
    /// Days of all records, before the filter.
    pub raw_days: Vec<String>,
}

pub(super) fn rollup(records: &[Record], pricing: &Pricing<'_>, days: &Days) -> Rollup {
    let mut buckets: IndexMap<(String, &'static str, String), Bucket> = IndexMap::new();
    let mut raw_days = IndexSet::new();
    for input in records {
        let Some(day) = days.day(input.timestamp_ms) else {
            continue;
        };
        raw_days.insert(day.clone());
        if !pricing.keeps(input) {
            continue;
        }
        let mapped = pricing.mapped(input);
        let record = mapped.as_ref().unwrap_or(input);
        let bucket = buckets
            .entry((day, record.provider, record.model.clone()))
            .or_default();
        bucket.record(record, pricing.rates, pricing.overrides);
        if !record.session_id.is_empty() {
            bucket.sessions.insert(record.session_id.clone());
        }
    }
    Rollup {
        buckets: buckets
            .into_iter()
            .map(|((day, provider, model), bucket)| (day, provider, model, bucket))
            .collect(),
        raw_days: raw_days.into_iter().collect(),
    }
}

/// `mergeUsageCopies`: partial copies of one billed message keep the most of
/// each count, and the first copy's time, model, session and speed.
pub(super) fn merge_copies(held: &mut Record, copy: &Record) {
    let a = held.totals;
    let b = copy.totals;
    let cost = match (held.reported_cost, copy.reported_cost) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    };
    let held_calls = held.model_calls.unwrap_or(0);
    let copy_calls = copy.model_calls.unwrap_or(0);
    let held_1h = held.cache_creation_1h.unwrap_or(0);
    let copy_1h = copy.cache_creation_1h.unwrap_or(0);
    if b.uncached_input <= a.uncached_input
        && b.cached_input <= a.cached_input
        && b.cache_creation <= a.cache_creation
        && b.output <= a.output
        && b.reasoning <= a.reasoning
        && copy_1h <= held_1h
        && copy_calls <= held_calls
        && cost == held.reported_cost
    {
        return;
    }
    if held_1h.max(copy_1h) > 0 {
        held.cache_creation_1h = Some(held_1h.max(copy_1h));
    }
    if held_calls.max(copy_calls) > 1 {
        held.model_calls = Some(held_calls.max(copy_calls));
    }
    held.totals = Totals {
        uncached_input: a.uncached_input.max(b.uncached_input),
        cached_input: a.cached_input.max(b.cached_input),
        cache_creation: a.cache_creation.max(b.cache_creation),
        output: a.output.max(b.output),
        reasoning: a.reasoning.max(b.reasoning),
    };
    held.reported_cost = cost;
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Key {
    day: String,
    hour: Option<i64>,
    provider: &'static str,
    model: String,
    source: String,
}

/// Sums a whole scan. Claude copies records into resumed and forked chats, so
/// keyed ones are counted once.
pub(super) struct Aggregator<'a> {
    pricing: Pricing<'a>,
    window: Window<'a>,
    days: &'a Days,
    buckets: IndexMap<Key, Bucket>,
    seen: IndexMap<String, (Record, Option<usize>)>,
}

impl<'a> Aggregator<'a> {
    pub(super) fn new(pricing: Pricing<'a>, window: Window<'a>, days: &'a Days) -> Self {
        Aggregator {
            pricing,
            window,
            days,
            buckets: IndexMap::new(),
            seen: IndexMap::new(),
        }
    }

    /// Whether the record counts for the window.
    pub(super) fn add(&mut self, input: &Record, source: &str) -> bool {
        if !self.pricing.keeps(input) {
            return false;
        }
        let mapped = self.pricing.mapped(input);
        let record = mapped.as_ref().unwrap_or(input);
        if let Some(key) = &record.dedupe_key
            && let Some((held, bucket)) = self.seen.get_mut(key)
        {
            if bucket.is_some() {
                merge_copies(held, record);
            }
            return false;
        }
        let bucket = self.place(record, source);
        if let Some(key) = &record.dedupe_key {
            self.seen.insert(key.clone(), (record.clone(), bucket));
        }
        let Some(bucket) = bucket else {
            return false;
        };
        let Some((_, held)) = self.buckets.get_index_mut(bucket) else {
            return false;
        };
        // Keyed usage is counted at the end, once its copies are merged.
        if record.dedupe_key.is_none() {
            held.record(record, self.pricing.rates, self.pricing.overrides);
        }
        if !record.session_id.is_empty() {
            held.sessions.insert(record.session_id.clone());
        }
        true
    }

    /// Adds the days of a file's rollup that the window holds. Returns the
    /// sessions of those that counted.
    pub(super) fn add_rollup(
        &mut self,
        rollup: &Rollup,
        source: &str,
        sessions: &mut HashSet<String>,
    ) -> bool {
        let mut counted = false;
        if self.window.hours.is_some() {
            return false;
        }
        for (day, provider, model, bucket) in &rollup.buckets {
            if day.as_str() < self.window.since_day || day.as_str() > self.window.until_day {
                continue;
            }
            let at = self.bucket(day.clone(), None, provider, model, source);
            if let Some((_, held)) = self.buckets.get_index_mut(at) {
                held.merge(bucket);
                counted = true;
                sessions.extend(bucket.sessions.iter().cloned());
            }
        }
        counted
    }

    fn place(&mut self, record: &Record, source: &str) -> Option<usize> {
        if let Some((since, until)) = self.window.hours
            && (record.timestamp_ms < since || record.timestamp_ms >= until)
        {
            return None;
        }
        let day = self.days.day(record.timestamp_ms)?;
        if self.window.hours.is_none()
            && (day.as_str() < self.window.since_day || day.as_str() > self.window.until_day)
        {
            return None;
        }
        let hour = self
            .window
            .hours
            .map(|(since, _)| since + (record.timestamp_ms - since).div_euclid(HOUR_MS) * HOUR_MS);
        Some(self.bucket(day, hour, record.provider, &record.model, source))
    }

    fn bucket(
        &mut self,
        day: String,
        hour: Option<i64>,
        provider: &'static str,
        model: &str,
        source: &str,
    ) -> usize {
        let entry = self.buckets.entry(Key {
            day,
            hour,
            provider,
            model: model.to_string(),
            source: source.to_string(),
        });
        let at = entry.index();
        entry.or_default();
        at
    }

    pub(super) fn finish(mut self) -> Vec<Value> {
        for (record, bucket) in self.seen.values() {
            if let Some((_, held)) = bucket.and_then(|at| self.buckets.get_index_mut(at)) {
                held.record(record, self.pricing.rates, self.pricing.overrides);
            }
        }
        let mut buckets: Vec<(Key, Bucket)> = self.buckets.into_iter().collect();
        buckets.sort_by(|(a, _), (b, _)| {
            compare_names(&a.day, &b.day)
                .then_with(|| a.hour.cmp(&b.hour))
                .then_with(|| compare_names(a.provider, b.provider))
                .then_with(|| compare_names(&a.model, &b.model))
        });
        buckets.into_iter().map(written).collect()
    }
}

fn round_usd(value: f64) -> f64 {
    (value * 1e6 + 0.5).floor() / 1e6
}

/// A number as `JSON.stringify` writes it: no fraction on whole ones.
pub(super) fn number(value: f64) -> Value {
    if value.fract() == 0.0 && value.abs() < 9e15 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

fn written((key, bucket): (Key, Bucket)) -> Value {
    let mut out = Map::new();
    out.insert("day".into(), json!(key.day));
    if let Some(hour) = key.hour {
        out.insert("hourStart".into(), json!(time::iso_from_millis(hour)));
    }
    out.insert("provider".into(), json!(key.provider));
    out.insert("model".into(), json!(key.model));
    if !key.source.is_empty() {
        out.insert("sourcePath".into(), json!(key.source));
    }
    let totals = bucket.totals;
    out.insert(
        "totals".into(),
        json!({
            "uncachedInputTokens": totals.uncached_input,
            "cachedInputTokens": totals.cached_input,
            "cacheCreationTokens": totals.cache_creation,
            "outputTokens": totals.output,
            "reasoningTokens": totals.reasoning,
        }),
    );
    out.insert("costUsd".into(), number(bucket.cost));
    out.insert("cacheSavingsUsd".into(), number(bucket.savings));
    if totals.cached_input != 0 {
        out.insert(
            "pricedCachedInputTokens".into(),
            json!(bucket.priced_cached),
        );
    }
    if let Some(categories) = bucket.categories {
        out.insert(
            "categoryCostUsd".into(),
            json!({
                "input": number(round_usd(categories.input)),
                "cacheRead": number(round_usd(categories.cache_read)),
                "cacheWrite": number(round_usd(categories.cache_write)),
                "output": number(round_usd(categories.output)),
            }),
        );
    }
    for (name, value) in [
        ("fastCostUsd", bucket.fast),
        ("ultrafastCostUsd", bucket.ultrafast),
        ("speedPremiumUsd", bucket.premium),
    ] {
        let rounded = round_usd(value);
        if rounded != 0.0 {
            out.insert(name.into(), number(rounded));
        }
    }
    let source = if bucket.unpriced_records == bucket.records {
        "unpriced"
    } else if bucket.reported_records == bucket.records {
        "providerReported"
    } else {
        "modelPriced"
    };
    out.insert("costSource".into(), json!(source));
    out.insert("records".into(), json!(bucket.records));
    out.insert("unpricedRecords".into(), json!(bucket.unpriced_records));
    out.insert("unpricedTokens".into(), json!(bucket.unpriced_tokens));
    out.insert("sessions".into(), json!(bucket.sessions.len()));
    Value::Object(out)
}
