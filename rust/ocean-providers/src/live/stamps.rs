//! The translators put a fixed time where Node reads its clock, and the
//! driver's default instance id where Node has the instance's. A live session
//! replaces both, keeping the first time each record was given.

use std::collections::HashMap;

use serde_json::Value;

use crate::codex_exact::{TS, format_ms_iso};

/// The translators' "an hour from now".
const IN_AN_HOUR: &str = "1970-01-01T01:00:00.002Z";
/// Records whose start time is remembered before the oldest are forgotten.
const REMEMBERED: usize = 4096;

pub struct Stamps {
    started: HashMap<(String, &'static str), String>,
    driver: &'static str,
    instance_id: String,
}

impl Stamps {
    pub fn new(driver: &'static str, instance_id: &str) -> Self {
        Self {
            started: HashMap::new(),
            driver,
            instance_id: instance_id.to_string(),
        }
    }

    pub fn apply(&mut self, value: &mut Value, now: i64) {
        match value {
            Value::Array(items) => items.iter_mut().for_each(|item| self.apply(item, now)),
            Value::Object(record) => {
                let id = record
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                for field in ["createdAt", "startedAt"] {
                    if record.get(field).is_some_and(|value| value == TS) {
                        if self.started.len() >= REMEMBERED {
                            self.started.clear();
                        }
                        let first = self
                            .started
                            .entry((id.clone(), field))
                            .or_insert_with(|| format_ms_iso(now))
                            .clone();
                        record.insert(field.into(), Value::String(first));
                    }
                }
                for field in ["providerInstanceId", "instanceId"] {
                    if self.instance_id != self.driver
                        && record.get(field).is_some_and(|value| value == self.driver)
                    {
                        record.insert(field.into(), Value::String(self.instance_id.clone()));
                    }
                }
                record.values_mut().for_each(|item| self.apply(item, now));
            }
            Value::String(text) if text == TS => *text = format_ms_iso(now),
            Value::String(text) if text == IN_AN_HOUR => *text = format_ms_iso(now + 3_600_000),
            _ => {}
        }
    }
}
