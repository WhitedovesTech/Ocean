//! What tokens cost (`usagePricing.ts`): LiteLLM's table, or the prices the
//! user wrote.

use std::collections::HashSet;

use indexmap::{IndexMap, IndexSet};
use serde_json::Value;

use super::records::{Record, Speed, Totals};

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct TokenRates {
    input: f64,
    output: f64,
    /// Unpublished: priced as input, and what it saves stays unknown.
    cache_read: Option<f64>,
    cache_write: f64,
    cache_write_1h: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct SpeedRates {
    standard: TokenRates,
    fast: Option<TokenRates>,
    ultrafast: Option<TokenRates>,
}

/// A prompt above the threshold pays this tier for every token.
#[derive(Debug, Clone, PartialEq)]
struct Tier {
    threshold: f64,
    rate: SpeedRates,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct ModelRate {
    rates: SpeedRates,
    /// The highest threshold first.
    tiers: Vec<Tier>,
}

pub(super) type RateTable = IndexMap<String, ModelRate>;

/// The user's prices, per million tokens.
pub(super) fn overrides(settings: &Value) -> RateTable {
    let mut table = RateTable::new();
    for (model, prices) in settings.as_object().into_iter().flatten() {
        let price = |name: &str| prices[name].as_f64();
        let (Some(input), Some(output)) = (
            price("inputCostPerMillionTokens"),
            price("outputCostPerMillionTokens"),
        ) else {
            continue;
        };
        let write = price("cacheWriteCostPerMillionTokens").unwrap_or(input) / 1_000_000.0;
        let standard = TokenRates {
            input: input / 1_000_000.0,
            output: output / 1_000_000.0,
            cache_read: Some(price("cacheReadCostPerMillionTokens").unwrap_or(input) / 1_000_000.0),
            cache_write: write,
            cache_write_1h: write,
        };
        table.insert(
            model.trim().to_string(),
            ModelRate {
                rates: SpeedRates {
                    standard,
                    fast: None,
                    ultrafast: None,
                },
                tiers: Vec::new(),
            },
        );
    }
    table
}

type Entry = serde_json::Map<String, Value>;

fn finite(entry: &Entry, name: &str) -> Option<f64> {
    entry.get(name)?.as_f64().filter(|value| value.is_finite())
}

/// Missing cache write prices fall back to the input price; a missing cache
/// read price stays unknown.
fn token_rates(
    entry: &Entry,
    suffix: &str,
    standard: Option<&TokenRates>,
    output_fallback: Option<f64>,
) -> Option<TokenRates> {
    let input = finite(entry, &format!("input_cost_per_token{suffix}"))?;
    let output = finite(entry, &format!("output_cost_per_token{suffix}")).or(output_fallback)?;
    let write = |name: &str, of: fn(&TokenRates) -> f64, fallback: f64| {
        finite(entry, &format!("{name}{suffix}")).unwrap_or_else(|| match standard {
            Some(standard) if standard.input > 0.0 => of(standard) / standard.input * input,
            _ => fallback,
        })
    };
    let cache_read = finite(entry, &format!("cache_read_input_token_cost{suffix}")).or_else(|| {
        let standard = standard?;
        let read = standard.cache_read?;
        (standard.input > 0.0).then(|| read / standard.input * input)
    });
    let cache_write = write(
        "cache_creation_input_token_cost",
        |rates| rates.cache_write,
        input,
    );
    Some(TokenRates {
        input,
        output,
        cache_read,
        cache_write,
        cache_write_1h: write(
            "cache_creation_input_token_cost_above_1hr",
            |rates| rates.cache_write_1h,
            cache_write,
        ),
    })
}

fn scaled(rates: &TokenRates, multiple: f64) -> TokenRates {
    TokenRates {
        input: rates.input * multiple,
        output: rates.output * multiple,
        cache_read: rates.cache_read.map(|read| read * multiple),
        cache_write: rates.cache_write * multiple,
        cache_write_1h: rates.cache_write_1h * multiple,
    }
}

fn speed_rates(entry: &Entry, standard: TokenRates, suffix: &str) -> SpeedRates {
    let multiple = entry
        .get("provider_specific_entry")
        .and_then(Value::as_object)
        .and_then(|specific| finite(specific, "fast"))
        .filter(|fast| *fast > 0.0);
    SpeedRates {
        standard,
        fast: match multiple {
            Some(multiple) => Some(scaled(&standard, multiple)),
            None => token_rates(entry, &format!("{suffix}_priority"), Some(&standard), None),
        },
        ultrafast: token_rates(entry, &format!("{suffix}_ultrafast"), Some(&standard), None),
    }
}

/// The thousands in `input_cost_per_token_above_200k_tokens` and its variants.
fn threshold(key: &str) -> Option<&str> {
    let rest = key.strip_prefix("input_cost_per_token_above_")?;
    let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let (number, rest) = rest.split_at(digits);
    let tail = rest.strip_prefix("k_tokens")?;
    ((1..=7).contains(&digits) && matches!(tail, "" | "_priority" | "_ultrafast")).then_some(number)
}

fn context_tiers(entry: &Entry, base: TokenRates) -> Vec<Tier> {
    let thresholds: IndexSet<&str> = entry.keys().filter_map(|key| threshold(key)).collect();
    let mut tiers: Vec<Tier> = thresholds
        .into_iter()
        .filter_map(|number| {
            let suffix = format!("_above_{number}k_tokens");
            let standard =
                token_rates(entry, &suffix, Some(&base), Some(base.output)).unwrap_or(base);
            Some(Tier {
                threshold: number.parse::<f64>().ok()? * 1000.0,
                rate: speed_rates(entry, standard, &suffix),
            })
        })
        .collect();
    tiers.sort_by(|a, b| b.threshold.total_cmp(&a.threshold));
    tiers
}

/// The model makers' own prefixes: their price beats a reseller's for a bare
/// name.
const FIRST_PARTY: [&str; 10] = [
    "anthropic",
    "deepseek",
    "gemini",
    "meta",
    "minimax",
    "mistral",
    "moonshot",
    "openai",
    "xai",
    "zai",
];

fn normalized(model: &str) -> String {
    model.trim().to_lowercase()
}

fn bare(key: &str) -> &str {
    key.rsplit('/').next().unwrap_or(key)
}

fn first_party(key: &str) -> bool {
    key.split_once('/')
        .is_some_and(|(prefix, _)| FIRST_PARTY.contains(&prefix))
}

/// `parseRateTable`. Models without both an input and an output price are
/// left out rather than priced too low.
pub(super) fn parse_table(document: &Value) -> RateTable {
    let mut table = RateTable::new();
    let mut aliases: IndexMap<String, String> = IndexMap::new();
    for (name, raw) in document.as_object().into_iter().flatten() {
        let Some(entry) = raw.as_object() else {
            continue;
        };
        let key = normalized(name);
        if key.is_empty() {
            continue;
        }
        let Some(standard) = token_rates(entry, "", None, None) else {
            if let Some(target) = entry.get("alias_of").and_then(Value::as_str) {
                aliases.insert(key, normalized(target));
            }
            continue;
        };
        table.insert(
            key,
            ModelRate {
                rates: speed_rates(entry, standard, ""),
                tiers: context_tiers(entry, standard),
            },
        );
    }
    let resellers = add_bare_names(&mut table);
    for (name, rate) in corrections(&table, &aliases, &resellers) {
        table.insert(name, rate);
    }
    // Aliases come last, so they never replace what a priced entry supplies.
    let ends: Vec<(String, ModelRate)> = aliases
        .keys()
        .filter(|key| !table.contains_key(*key))
        .filter_map(|key| {
            let end = chain_end(&table, &aliases, key)?;
            Some((key.clone(), table[end].clone()))
        })
        .collect();
    table.extend(ends);
    add_bare_names(&mut table);
    table
}

fn chain_end<'a>(
    table: &RateTable,
    aliases: &'a IndexMap<String, String>,
    key: &str,
) -> Option<&'a str> {
    let mut next = aliases.get(key);
    // Bounded so a circle of aliases cannot loop.
    for _ in 0..=aliases.len() {
        let name = next?;
        if table.contains_key(name) {
            return Some(name);
        }
        next = aliases.get(name);
    }
    None
}

/// A maker's alias beats the bare name a reseller's price supplied, unless the
/// corrections go in a circle or the makers disagree.
fn corrections(
    table: &RateTable,
    aliases: &IndexMap<String, String>,
    resellers: &HashSet<String>,
) -> IndexMap<String, ModelRate> {
    let mut targets: IndexMap<String, IndexSet<String>> = IndexMap::new();
    for key in aliases.keys() {
        let name = bare(key);
        if table.contains_key(key) || !first_party(key) || !resellers.contains(name) {
            continue;
        }
        if let Some(end) = chain_end(table, aliases, key) {
            targets
                .entry(name.to_string())
                .or_default()
                .insert(end.to_string());
        }
    }

    fn reaches(
        targets: &IndexMap<String, IndexSet<String>>,
        from: &str,
        to: &str,
        seen: &mut HashSet<String>,
    ) -> bool {
        for target in targets.get(from).into_iter().flatten() {
            if target == to {
                return true;
            }
            if seen.insert(target.clone()) && reaches(targets, target, to, seen) {
                return true;
            }
        }
        false
    }

    fn correct(
        table: &RateTable,
        targets: &IndexMap<String, IndexSet<String>>,
        done: &mut IndexMap<String, ModelRate>,
        name: &str,
    ) -> ModelRate {
        let Some(of) = targets.get(name) else {
            return table[name].clone();
        };
        if let Some(settled) = done.get(name) {
            return settled.clone();
        }
        let mut merged: Option<Option<ModelRate>> = None;
        for target in of {
            let rate = correct(table, targets, done, target);
            merged = Some(match merged {
                None => Some(rate),
                Some(held) => held.and_then(|held| merge_alias(&held, &rate)),
            });
        }
        let rate = merged.flatten().unwrap_or_else(|| table[name].clone());
        done.insert(name.to_string(), rate.clone());
        rate
    }

    let mut done = IndexMap::new();
    for name in targets.keys() {
        if reaches(&targets, name, name, &mut HashSet::new()) {
            done.insert(name.clone(), table[name.as_str()].clone());
        }
    }
    for name in targets.keys() {
        correct(table, &targets, &mut done, name);
    }
    done
}

/// Gives bare names their price, and returns those taken from a reseller's.
fn add_bare_names(table: &mut RateTable) -> HashSet<String> {
    let mut candidates: IndexMap<String, (Option<ModelRate>, bool)> = IndexMap::new();
    for (key, rate) in table.iter() {
        // Only Bedrock's base id gives a bare name; its regional ones cost more.
        let name = if key.contains('/') {
            bare(key)
        } else {
            key.strip_prefix("anthropic.").unwrap_or(key)
        };
        if name.is_empty() || name == key || table.contains_key(name) {
            continue;
        }
        let own = first_party(key);
        match candidates.get_mut(name) {
            None => {
                candidates.insert(name.to_string(), (Some(rate.clone()), own));
            }
            Some(held) if own && !held.1 => *held = (Some(rate.clone()), own),
            Some(held) if own == held.1 => {
                if let Some(before) = &held.0 {
                    held.0 = merge_alias(before, rate);
                }
            }
            Some(_) => {}
        }
    }
    let mut resellers = HashSet::new();
    for (name, (rate, own)) in candidates {
        let Some(rate) = rate else {
            continue;
        };
        if !own {
            resellers.insert(name.clone());
        }
        table.insert(name, rate);
    }
    resellers
}

/// Cache read prices are compared as they would be charged.
fn merge_tokens(a: &TokenRates, b: &TokenRates) -> Option<TokenRates> {
    if a.input != b.input
        || a.output != b.output
        || a.cache_read.unwrap_or(a.input) != b.cache_read.unwrap_or(b.input)
        || a.cache_write != b.cache_write
        || a.cache_write_1h != b.cache_write_1h
    {
        return None;
    }
    Some(TokenRates {
        cache_read: a.cache_read.and(b.cache_read).and(a.cache_read),
        ..*a
    })
}

/// A speed one side does not list is filled from the other.
fn merge_speeds(a: &SpeedRates, b: &SpeedRates) -> Option<SpeedRates> {
    let standard = merge_tokens(&a.standard, &b.standard)?;
    let either = |a: Option<TokenRates>, b: Option<TokenRates>| match (a, b) {
        (None, other) | (other, None) => Some(other),
        (Some(a), Some(b)) => merge_tokens(&a, &b).map(Some),
    };
    Some(SpeedRates {
        standard,
        fast: either(a.fast, b.fast)?,
        ultrafast: either(a.ultrafast, b.ultrafast)?,
    })
}

fn merge_tiers(a: &[Tier], b: &[Tier]) -> Option<Vec<Tier>> {
    if a.is_empty() {
        return Some(b.to_vec());
    }
    if b.is_empty() {
        return Some(a.to_vec());
    }
    if a.len() != b.len() {
        return None;
    }
    a.iter()
        .zip(b)
        .map(|(tier, other)| {
            let rate = merge_speeds(&tier.rate, &other.rate)?;
            (tier.threshold == other.threshold).then_some(Tier {
                threshold: tier.threshold,
                rate,
            })
        })
        .collect()
}

fn merge_alias(a: &ModelRate, b: &ModelRate) -> Option<ModelRate> {
    Some(ModelRate {
        rates: merge_speeds(&a.rates, &b.rates)?,
        tiers: merge_tiers(&a.tiers, &b.tiers)?,
    })
}

/// Whether two tables price everything alike.
pub(super) fn same_table(a: &RateTable, b: &RateTable) -> bool {
    a.len() == b.len() && a.iter().all(|(key, rate)| b.get(key) == Some(rate))
}

/// Never billed, or a family name that does not say which model.
const UNPRICEABLE: [&str; 6] = [
    "<synthetic>",
    "synthetic",
    "opus",
    "sonnet",
    "haiku",
    "fable",
];

/// The name the table is asked for, without a bracketed context variant.
fn lookup_key(model: &str) -> String {
    let mut key = normalized(model);
    if let Some(bracket) = key.find('[') {
        key.truncate(bracket);
    }
    key
}

pub(super) fn lookup<'a>(table: &'a RateTable, model: &str) -> Option<&'a ModelRate> {
    let key = lookup_key(model);
    let name = bare(&key);
    if name.is_empty() || UNPRICEABLE.contains(&name) {
        return None;
    }
    table.get(&key)
}

/// A model a newer table may list.
pub(super) fn unlisted(table: &RateTable, model: &str) -> bool {
    let key = lookup_key(model);
    let name = bare(&key);
    !name.is_empty() && !UNPRICEABLE.contains(&name) && lookup(table, model).is_none()
}

fn rates_at<'a>(
    rate: &'a ModelRate,
    speed: Speed,
    totals: &Totals,
    model_calls: Option<u64>,
) -> &'a TokenRates {
    // Tiers are per request; a turn of several compares the average.
    let prompt = (totals.uncached_input + totals.cached_input + totals.cache_creation) as f64
        / model_calls.unwrap_or(1).max(1) as f64;
    let tier = rate
        .tiers
        .iter()
        .find(|tier| prompt > tier.threshold)
        .map(|tier| &tier.rate);
    let of = |rates: &'a SpeedRates| match speed {
        Speed::Standard => Some(&rates.standard),
        Speed::Fast => rates.fast.as_ref(),
        Speed::Ultrafast => rates.ultrafast.as_ref(),
    };
    match speed {
        Speed::Standard => tier.map_or(&rate.rates.standard, |tier| &tier.standard),
        _ => tier
            .and_then(of)
            .or_else(|| of(&rate.rates))
            .or_else(|| tier.map(|tier| &tier.standard))
            .unwrap_or(&rate.rates.standard),
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(super) struct Categories {
    pub input: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    pub output: f64,
}

impl Categories {
    pub(super) fn plus(&self, other: &Categories) -> Categories {
        Categories {
            input: self.input + other.input,
            cache_read: self.cache_read + other.cache_read,
            cache_write: self.cache_write + other.cache_write,
            output: self.output + other.output,
        }
    }

    fn sum(&self) -> f64 {
        self.input + self.cache_read + self.cache_write + self.output
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Source {
    ProviderReported,
    ModelPriced,
    Unpriced,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Priced {
    pub cost: f64,
    pub source: Source,
    pub categories: Option<Categories>,
    pub speed_premium: f64,
    pub cache_savings: Option<f64>,
}

fn categories(record: &Record, rates: &TokenRates) -> Categories {
    let totals = &record.totals;
    let one_hour = record
        .cache_creation_1h
        .unwrap_or(0)
        .min(totals.cache_creation);
    Categories {
        input: totals.uncached_input as f64 * rates.input,
        cache_read: totals.cached_input as f64 * rates.cache_read.unwrap_or(rates.input),
        cache_write: (totals.cache_creation - one_hour) as f64 * rates.cache_write
            + one_hour as f64 * rates.cache_write_1h,
        output: totals.output as f64 * rates.output,
    }
}

/// `priceUsageWithCacheSavings`. Reasoning is already inside the output.
pub(super) fn price(table: &RateTable, record: &Record, overrides: &RateTable) -> Priced {
    let own = overrides.get(record.model.trim());
    let reported = record
        .reported_cost
        .filter(|cost| own.is_none() && *cost >= 0.0 && cost.is_finite());
    let unsplit = |cost: f64, source: Source, cache_savings: Option<f64>| Priced {
        cost,
        source,
        categories: None,
        speed_premium: 0.0,
        cache_savings,
    };
    let rate = own.or_else(|| {
        record
            .rate_model
            .as_deref()
            .and_then(|model| lookup(table, model))
            .or_else(|| lookup(table, &record.model))
    });
    let Some(rate) = rate else {
        return match reported {
            None => unsplit(0.0, Source::Unpriced, None),
            Some(cost) => unsplit(cost, Source::ProviderReported, None),
        };
    };
    let effective = rates_at(rate, record.speed, &record.totals, record.model_calls);
    let savings = effective
        .cache_read
        .map(|read| record.totals.cached_input as f64 * (effective.input - read));
    let list = categories(record, effective);
    let list_cost = list.sum();
    if let Some(cost) = reported
        && list_cost <= 0.0
    {
        return unsplit(cost, Source::ProviderReported, savings);
    }
    let premium = if record.speed == Speed::Standard {
        0.0
    } else {
        let standard = rates_at(rate, Speed::Standard, &record.totals, record.model_calls);
        list_cost - categories(record, standard).sum()
    };
    let scale = reported.map_or(1.0, |cost| cost / list_cost);
    Priced {
        cost: reported.unwrap_or(list_cost),
        source: if reported.is_none() {
            Source::ModelPriced
        } else {
            Source::ProviderReported
        },
        categories: Some(Categories {
            input: list.input * scale,
            cache_read: list.cache_read * scale,
            cache_write: list.cache_write * scale,
            output: list.output * scale,
        }),
        speed_premium: premium * scale,
        cache_savings: savings,
    }
}
