//! Whether an answer has the shape asked for. The Node server decodes each one
//! against that and refuses it as a whole when it does not.

use std::{collections::BTreeMap, sync::LazyLock};

use serde_json::{Map, Value};

/// The item and root field of a batched key, `_<item>_<root>`.
fn alias(key: &str) -> Option<(&str, &str)> {
    key.strip_prefix('_')?
        .split_once('_')
        .filter(|(item, _)| !item.is_empty() && item.bytes().all(|b| b.is_ascii_digit()))
}

/// Whether `data` answers a batch, which is checked item by item.
pub(crate) fn batched(data: &Value) -> bool {
    data.as_object()
        .is_some_and(|data| data.keys().any(|key| alias(key).is_some()))
}

/// By operation name, written by `scripts/rust-contracts/export-github-queries.ts`.
static SHAPES: LazyLock<Value> =
    LazyLock::new(|| serde_json::from_str(include_str!("answer_shapes.json")).unwrap_or_default());

/// Whether `data` answers `operation`. A batch asks for each item's root fields
/// under `_<item>_`, and every item has to answer.
pub(crate) fn fits(operation: &str, data: &Value) -> bool {
    let Some(shape) = SHAPES.get(operation) else {
        return false;
    };
    let mut items: BTreeMap<&str, Map<String, Value>> = BTreeMap::new();
    for (key, value) in data.as_object().into_iter().flatten() {
        if let Some((item, root)) = alias(key) {
            items
                .entry(item)
                .or_default()
                .insert(root.to_string(), value.clone());
        }
    }
    if items.is_empty() {
        return matches(shape, data);
    }
    items
        .into_values()
        .all(|item| matches(shape, &Value::Object(item)))
}

fn integer(value: &Value, most: f64) -> bool {
    value
        .as_f64()
        .is_some_and(|number| number.fract() == 0.0 && number.abs() <= most)
}

/// Whether `value` has `shape`: a scalar's letter, `[tag, ...]` for a list,
/// union, literal, other type name or map, or an object of named shapes.
pub(crate) fn matches(shape: &Value, value: &Value) -> bool {
    match shape {
        Value::Null => value.is_null(),
        Value::String(scalar) => match scalar.as_str() {
            "*" => true,
            "s" => value.is_string(),
            "b" => value.is_boolean(),
            "i" => integer(value, i32::MAX.into()),
            "n" => value.is_number(),
            "j" => integer(value, 9_007_199_254_740_991.0),
            _ => false,
        },
        Value::Array(tagged) => match (tagged.first().and_then(Value::as_str), &tagged[1..]) {
            (Some("a"), [item]) => value
                .as_array()
                .is_some_and(|items| items.iter().all(|value| matches(item, value))),
            (Some("u"), options) => options.iter().any(|option| matches(option, value)),
            (Some("l"), [literal]) => value == literal,
            (Some("n"), others) => value.is_string() && !others.contains(value),
            (Some("m"), [item]) => value
                .as_object()
                .is_some_and(|map| map.values().all(|value| matches(item, value))),
            _ => false,
        },
        Value::Object(fields) => value.as_object().is_some_and(|object| {
            fields.iter().all(|(name, shape)| {
                let (name, optional) = match name.strip_suffix('?') {
                    Some(name) => (name, true),
                    None => (name.as_str(), false),
                };
                object
                    .get(name)
                    .map_or(optional, |value| matches(shape, value))
            })
        }),
        _ => false,
    }
}
