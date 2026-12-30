//! What the contract's schemas accept (`scheduledTask.ts`): text trimmed,
//! unknown keys dropped, and nothing for a value they would refuse.

use std::sync::LazyLock;

use serde_json::{Map, Value, json};

use super::json::{js_trim, pattern};

const INTERVAL_MINIMUM_MS: i64 = 60_000;
const MAX_FILTERS: usize = 16;

pub(crate) type Fields = Map<String, Value>;

pub(crate) fn text(value: &Value) -> Option<String> {
    let trimmed = js_trim(value.as_str()?);
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// A branch or ref name, which keeps any white space outside ASCII.
fn git_name(value: &Value) -> Option<String> {
    let trimmed = value
        .as_str()?
        .trim_matches(|c| matches!(c, ' ' | '\t'..='\r'));
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

pub(crate) fn literal(value: &Value, allowed: &[&str]) -> Option<String> {
    let value = value.as_str()?;
    allowed.contains(&value).then(|| value.to_string())
}

pub(crate) fn whole(value: &Value) -> Option<i64> {
    let number = value.as_f64()?;
    (number.fract() == 0.0 && number.abs() <= 9_007_199_254_740_991.0).then_some(number as i64)
}

/// A key that may be absent, but must be good when present.
fn optional<T>(
    fields: &Value,
    key: &str,
    read: impl FnOnce(&Value) -> Option<T>,
) -> Option<Option<T>> {
    match fields.get(key) {
        None => Some(None),
        Some(value) => read(value).map(Some),
    }
}

/// A key that may be absent or null.
fn nullable<T>(
    fields: &Value,
    key: &str,
    read: impl FnOnce(&Value) -> Option<T>,
) -> Option<Option<Option<T>>> {
    match fields.get(key) {
        None => Some(None),
        Some(Value::Null) => Some(Some(None)),
        Some(value) => read(value).map(|value| Some(Some(value))),
    }
}

fn put(into: &mut Fields, key: &str, value: Option<impl Into<Value>>) {
    if let Some(value) = value {
        into.insert(key.to_string(), value.into());
    }
}

static TIME_OF_DAY: LazyLock<regex::Regex> =
    LazyLock::new(|| pattern(r"^([01]?[0-9]|2[0-3]):([0-5][0-9])$"));
static ISO_WITH_OFFSET: LazyLock<regex::Regex> = LazyLock::new(|| {
    pattern(
        r"^([0-9]{4})-([0-9]{2})-([0-9]{2})T([01][0-9]|2[0-3]):[0-5][0-9](:[0-5][0-9](\.[0-9]+)?)?(Z|[+-][0-9]{2}:[0-9]{2})$",
    )
});
static FILTER_PATH: LazyLock<regex::Regex> =
    LazyLock::new(|| pattern(r"^(body|headers|query)(\.\s*[^.\s][^.]*)*$"));
static STORED_FILTER_PATH: LazyLock<regex::Regex> =
    LazyLock::new(|| pattern(r"^(body|headers|query)(\.|$)"));
static LIST_VALUE: LazyLock<regex::Regex> = LazyLock::new(|| pattern(r"^[^,\s](?:[^,]*[^,\s])?$"));
static PLACEHOLDER: LazyLock<regex::Regex> = LazyLock::new(|| pattern(r"\{\{([^{}]*)\}\}"));
static KEY_PART: LazyLock<regex::Regex> =
    LazyLock::new(|| pattern(r"^(?:(?:body|headers|query)(?:\.\s*[^.\s][^.]*)*|request)$"));

/// An instant with an offset, of a day the calendar has.
fn iso_with_offset(value: &str) -> Option<String> {
    let found = ISO_WITH_OFFSET.captures(value)?;
    let part = |at: usize| found.get(at)?.as_str().parse::<i64>().ok();
    let (year, month, day) = (part(1)?, part(2)?, part(3)?);
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    let days = *days.get(usize::try_from(month - 1).ok()?)?;
    let at = value.parse::<jiff::Timestamp>().ok()?.as_millisecond();
    // The stored form must stay a four-digit year to read back.
    let in_range = (-62_167_219_200_000..253_402_300_800_000).contains(&at);
    (day >= 1 && day <= days && in_range).then(|| value.to_string())
}

fn dedupe_template(value: &Value) -> Option<String> {
    let template = value.as_str()?;
    let matches: Vec<_> = PLACEHOLDER.captures_iter(template).collect();
    let rest = PLACEHOLDER.replace_all(template, "");
    (!matches.is_empty()
        && matches.iter().all(|found| {
            found
                .get(1)
                .is_some_and(|inner| KEY_PART.is_match(js_trim(inner.as_str())))
        })
        && !rest.contains("{{")
        && !rest.contains("}}"))
    .then(|| template.to_string())
}

/// `strict` is what a save must pass; a stored filter may use a looser path.
fn filter(value: &Value, strict: bool) -> Option<Value> {
    let path = text(&value["path"])?;
    let pattern = if strict {
        &FILTER_PATH
    } else {
        &STORED_FILTER_PATH
    };
    if !pattern.is_match(&path) {
        return None;
    }
    let op = value["op"].as_str()?;
    let wanted = match op {
        "equals" | "notEquals" | "startsWith" => Some(json!(value["value"].as_str()?)),
        "in" => {
            let values = value["value"].as_array()?;
            let good = !values.is_empty()
                && values
                    .iter()
                    .all(|v| v.as_str().is_some_and(|v| LIST_VALUE.is_match(v)));
            good.then(|| value["value"].clone()).map(Some)?
        }
        "exists" => None,
        _ => return None,
    };
    let mut read = Fields::new();
    put(&mut read, "path", Some(path));
    put(&mut read, "op", Some(op));
    put(&mut read, "value", wanted);
    Some(Value::Object(read))
}

/// The signature as stored: never the secret.
fn signature(value: &Value, save: bool) -> Option<Value> {
    value.as_object()?;
    let mut read = Fields::new();
    put(&mut read, "header", Some(text(&value["header"])?));
    put(
        &mut read,
        "encoding",
        Some(literal(&value["encoding"], &["hex", "base64"])?),
    );
    put(&mut read, "prefix", Some(value["prefix"].as_str()?));
    if save {
        put(&mut read, "secret", optional(value, "secret", text)?);
        put(&mut read, "secretRef", optional(value, "secretRef", text)?);
    }
    Some(Value::Object(read))
}

fn webhook(value: &Value, save: bool) -> Option<Value> {
    let mut read = Fields::new();
    put(&mut read, "type", Some("webhook"));
    let signed = nullable(value, "signature", |v| signature(v, save))?;
    match signed {
        Some(signed) => put(&mut read, "signature", Some(signed.unwrap_or(Value::Null))),
        // A save may leave it out; a stored schedule always says.
        None if !save => return None,
        None => {}
    }
    let age = nullable(value, "maxDeliveryAgeMinutes", |v| {
        whole(v).filter(|n| (1..=24 * 60).contains(n))
    })?;
    put(
        &mut read,
        "maxDeliveryAgeMinutes",
        age.map(|age| age.map_or(Value::Null, Value::from)),
    );
    let dedupe = optional(value, "dedupe", |dedupe| {
        dedupe.as_object()?;
        let mut read = Fields::new();
        put(
            &mut read,
            "replayKey",
            optional(dedupe, "replayKey", dedupe_template)?,
        );
        put(
            &mut read,
            "coalesceKey",
            optional(dedupe, "coalesceKey", dedupe_template)?,
        );
        put(
            &mut read,
            "coalesceWindowSeconds",
            optional(dedupe, "coalesceWindowSeconds", |v| {
                whole(v).filter(|n| (10..=3600).contains(n))
            })?,
        );
        Some(Value::Object(read))
    })?;
    put(&mut read, "dedupe", dedupe);
    let filters = optional(value, "filters", |filters| {
        let filters = filters.as_array()?;
        if filters.len() > MAX_FILTERS {
            return None;
        }
        filters
            .iter()
            .map(|one| filter(one, save))
            .collect::<Option<Vec<_>>>()
    })?;
    put(&mut read, "filters", filters);
    Some(Value::Object(read))
}

/// A schedule as a save sends it, or (`save` false) as a task holds it.
pub(crate) fn schedule(value: &Value, save: bool) -> Option<Value> {
    value.as_object()?;
    let mut read = Fields::new();
    match value["type"].as_str()? {
        "interval" => {
            let every = whole(&value["everyMs"]).filter(|every| *every > 0)?;
            if save && every < INTERVAL_MINIMUM_MS {
                return None;
            }
            put(&mut read, "type", Some("interval"));
            put(&mut read, "everyMs", Some(every));
        }
        "fixed_time" => {
            let time = text(&value["timeOfDay"]).filter(|t| TIME_OF_DAY.is_match(t))?;
            let weekdays = optional(value, "weekdays", |days| {
                days.as_array()?
                    .iter()
                    .map(|day| whole(day).filter(|day| (0..=6).contains(day)))
                    .collect::<Option<Vec<_>>>()
            })?;
            put(&mut read, "type", Some("fixed_time"));
            put(&mut read, "timeOfDay", Some(time));
            put(&mut read, "weekdays", weekdays.map(|days| json!(days)));
        }
        "once" => {
            let at = text(&value["runAt"]).and_then(|at| iso_with_offset(&at))?;
            put(&mut read, "type", Some("once"));
            put(&mut read, "runAt", Some(at));
        }
        "webhook" => return webhook(value, save),
        _ => return None,
    }
    Some(Value::Object(read))
}

/// The schedule as Node writes it to the database: fields in the schema's
/// order, which is what a later save compares text against.
pub(crate) fn schedule_text(schedule: &Value) -> String {
    fn object(value: &Value, order: &[&str]) -> String {
        let fields: Vec<String> = order
            .iter()
            .filter_map(|key| {
                let found = value.get(*key)?;
                let written = match *key {
                    "signature" if found.is_object() => {
                        object(found, &["header", "encoding", "prefix"])
                    }
                    "dedupe" => object(
                        found,
                        &["replayKey", "coalesceKey", "coalesceWindowSeconds"],
                    ),
                    "filters" => {
                        let filters: Vec<String> = found
                            .as_array()
                            .into_iter()
                            .flatten()
                            .map(|filter| object(filter, &["path", "op", "value"]))
                            .collect();
                        format!("[{}]", filters.join(","))
                    }
                    _ => found.to_string(),
                };
                Some(format!("\"{key}\":{written}"))
            })
            .collect();
        format!("{{{}}}", fields.join(","))
    }
    let order: &[&str] = match schedule["type"].as_str() {
        Some("interval") => &["type", "everyMs"],
        Some("fixed_time") => &["type", "timeOfDay", "weekdays"],
        Some("once") => &["type", "runAt"],
        _ => &[
            "type",
            "signature",
            "maxDeliveryAgeMinutes",
            "dedupe",
            "filters",
        ],
    };
    object(schedule, order)
}

pub(crate) fn strategy(value: &Value) -> Option<Value> {
    value.as_object()?;
    let kind = value["type"].as_str()?;
    let mut read = Fields::new();
    put(&mut read, "type", Some(kind));
    match kind {
        "root" => {}
        "existing_worktree" => put(
            &mut read,
            "worktreePath",
            Some(text(&value["worktreePath"])?),
        ),
        "worktree" => {
            put(&mut read, "baseRef", Some(git_name(&value["baseRef"])?));
            put(
                &mut read,
                "startFromOrigin",
                optional(value, "startFromOrigin", Value::as_bool)?,
            );
            let repositories = optional(value, "repositories", |list| {
                let list = list.as_array()?;
                (list.len() <= 32).then_some(())?;
                list.iter()
                    .map(|one| Some(json!({ "path": text(&one["path"])? })))
                    .collect::<Option<Vec<_>>>()
            })?;
            put(&mut read, "repositories", repositories.map(|r| json!(r)));
            put(
                &mut read,
                "discoveredOptional",
                optional(value, "discoveredOptional", Value::as_bool)?,
            );
        }
        _ => return None,
    }
    put(&mut read, "branch", optional(value, "branch", git_name)?);
    Some(Value::Object(read))
}

fn option_selections(value: &Value) -> Option<Value> {
    if let Some(list) = value.as_array() {
        return list
            .iter()
            .map(|one| {
                let id = text(&one["id"])?;
                let chosen = match &one["value"] {
                    Value::Bool(chosen) => json!(chosen),
                    chosen => json!(text(chosen)?),
                };
                Some(json!({ "id": id, "value": chosen }))
            })
            .collect::<Option<Vec<_>>>()
            .map(Value::Array);
    }
    // The older form maps each option to its value.
    let selections = value.as_object()?.iter().filter_map(|(key, value)| {
        let id = js_trim(key);
        let chosen = match value {
            Value::Bool(chosen) => json!(chosen),
            value => json!(text(value)?),
        };
        (!id.is_empty()).then(|| json!({ "id": id, "value": chosen }))
    });
    Some(Value::Array(selections.collect()))
}

pub(crate) fn model_selection(value: &Value) -> Option<Value> {
    value.as_object()?;
    let instance = match value.get("instanceId") {
        Some(instance) => text(instance),
        None => text(&value["provider"]),
    }?;
    let mut read = Fields::new();
    put(&mut read, "instanceId", Some(instance));
    put(&mut read, "model", Some(text(&value["model"])?));
    let options = nullable(value, "options", option_selections)?.flatten();
    put(&mut read, "options", options);
    Some(Value::Object(read))
}

pub(crate) fn thread_reference(value: &Value) -> Option<Value> {
    value.as_object()?;
    let mut read = Fields::new();
    put(&mut read, "threadId", Some(text(&value["threadId"])?));
    put(
        &mut read,
        "environmentId",
        optional(value, "environmentId", text)?,
    );
    put(
        &mut read,
        "title",
        optional(value, "title", |v| v.as_str().map(String::from))?,
    );
    Some(Value::Object(read))
}

pub(crate) const RUNTIME_MODES: &[&str] = &[
    "approval-required",
    "auto-accept-edits",
    "auto",
    "full-access",
];
pub(crate) const INTERACTION_MODES: &[&str] = &["default", "plan"];
pub(crate) const THREAD_MODES: &[&str] = &["new_thread", "continue", "fresh_session"];
pub(crate) const SEND_MODES: &[&str] = &["queue", "auto"];
pub(crate) const ACTORS: &[&str] = &["user", "agent", "system"];
pub(crate) const SOURCES: &[&str] = &["web", "mobile", "mcp", "provider", "server"];

/// `ScheduledTaskUpsertInput`, or nothing where the contract refuses it.
pub(crate) fn upsert(value: &Value) -> Option<Value> {
    value.as_object()?;
    let mut read = Fields::new();
    put(&mut read, "id", optional(value, "id", text)?);
    put(
        &mut read,
        "requireExisting",
        optional(value, "requireExisting", Value::as_bool)?,
    );
    put(&mut read, "commandId", optional(value, "commandId", text)?);
    put(&mut read, "title", Some(text(&value["title"])?));
    put(&mut read, "prompt", Some(text(&value["prompt"])?));
    put(&mut read, "enabled", Some(value["enabled"].as_bool()?));
    put(
        &mut read,
        "schedule",
        Some(schedule(&value["schedule"], true)?),
    );
    put(&mut read, "projectId", Some(text(&value["projectId"])?));
    let thread = nullable(value, "threadId", text)?;
    put(
        &mut read,
        "threadId",
        thread.map(|thread| thread.map_or(Value::Null, Value::from)),
    );
    put(
        &mut read,
        "unbindThread",
        optional(value, "unbindThread", Value::as_bool)?,
    );
    put(
        &mut read,
        "threadMode",
        optional(value, "threadMode", |v| literal(v, THREAD_MODES))?,
    );
    put(
        &mut read,
        "sendMode",
        optional(value, "sendMode", |v| literal(v, SEND_MODES))?,
    );
    put(
        &mut read,
        "workspaceStrategy",
        Some(strategy(&value["workspaceStrategy"])?),
    );
    put(
        &mut read,
        "modelSelection",
        Some(model_selection(&value["modelSelection"])?),
    );
    put(
        &mut read,
        "runtimeMode",
        Some(literal(&value["runtimeMode"], RUNTIME_MODES)?),
    );
    put(
        &mut read,
        "interactionMode",
        Some(literal(&value["interactionMode"], INTERACTION_MODES)?),
    );
    let gate = nullable(value, "gateScript", text)?;
    put(
        &mut read,
        "gateScript",
        gate.map(|gate| gate.map_or(Value::Null, Value::from)),
    );
    put(
        &mut read,
        "createdBy",
        optional(value, "createdBy", |v| literal(v, ACTORS))?,
    );
    put(
        &mut read,
        "creationSource",
        optional(value, "creationSource", |v| literal(v, SOURCES))?,
    );
    put(
        &mut read,
        "createdFrom",
        optional(value, "createdFrom", thread_reference)?,
    );
    Some(Value::Object(read))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, reason = "a test stops where it fails")]

    use super::*;

    #[test]
    fn stored_schedules_keep_the_schema_field_order() {
        let read = schedule(
            &json!({"filters":[{"op":"in","value":["a","b"],"path":"body.action"}],
                "dedupe":{"coalesceWindowSeconds":30,"replayKey":"{{body.id}}"},
                "signature":{"prefix":"sha256=","encoding":"hex","header":"x-sign","secret":"s"},
                "type":"webhook"}),
            true,
        )
        .expect("schedule");
        let mut stored = read.clone();
        stored["signature"]
            .as_object_mut()
            .expect("signature")
            .remove("secret");
        assert_eq!(
            schedule_text(&stored),
            r#"{"type":"webhook","signature":{"header":"x-sign","encoding":"hex","prefix":"sha256="},"dedupe":{"replayKey":"{{body.id}}","coalesceWindowSeconds":30},"filters":[{"path":"body.action","op":"in","value":["a","b"]}]}"#
        );
    }
}
