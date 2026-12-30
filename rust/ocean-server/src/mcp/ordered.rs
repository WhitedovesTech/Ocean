//! JSON with its objects' keys in the order written. Node's replies and argument
//! messages follow its schemas' field order, which `serde_json::Value` drops.

use std::fmt;

use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::Value;

#[derive(Debug, Clone)]
pub(super) enum Ordered {
    Object(Vec<(String, Ordered)>),
    Array(Vec<Ordered>),
    Scalar(Value),
}

impl Ordered {
    pub(super) fn get(&self, key: &str) -> Option<&Ordered> {
        match self {
            Self::Object(fields) => fields
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value),
            _ => None,
        }
    }

    /// The keys of an object, in order.
    pub(super) fn keys(&self) -> impl Iterator<Item = &str> {
        let fields: &[(String, Ordered)] = match self {
            Self::Object(fields) => fields,
            _ => &[],
        };
        fields.iter().map(|(name, _)| name.as_str())
    }

    pub(super) fn text(&self) -> Option<&str> {
        match self {
            Self::Scalar(value) => value.as_str(),
            _ => None,
        }
    }
}

struct OrderedVisitor;

impl<'de> Visitor<'de> for OrderedVisitor {
    type Value = Ordered;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_bool<E>(self, value: bool) -> Result<Ordered, E> {
        Ok(Ordered::Scalar(Value::from(value)))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Ordered, E> {
        Ok(Ordered::Scalar(Value::from(value)))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Ordered, E> {
        Ok(Ordered::Scalar(Value::from(value)))
    }

    fn visit_f64<E>(self, value: f64) -> Result<Ordered, E> {
        Ok(Ordered::Scalar(Value::from(value)))
    }

    fn visit_str<E>(self, value: &str) -> Result<Ordered, E> {
        Ok(Ordered::Scalar(Value::from(value)))
    }

    fn visit_string<E>(self, value: String) -> Result<Ordered, E> {
        Ok(Ordered::Scalar(Value::from(value)))
    }

    fn visit_unit<E>(self) -> Result<Ordered, E> {
        Ok(Ordered::Scalar(Value::Null))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<Ordered, A::Error> {
        let mut array = Vec::new();
        while let Some(item) = items.next_element()? {
            array.push(item);
        }
        Ok(Ordered::Array(array))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut entries: A) -> Result<Ordered, A::Error> {
        let mut object = Vec::new();
        while let Some(entry) = entries.next_entry()? {
            object.push(entry);
        }
        Ok(Ordered::Object(object))
    }
}

impl<'de> Deserialize<'de> for Ordered {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(OrderedVisitor)
    }
}

impl Ordered {
    /// The JSON text, keys as read.
    pub(super) fn to_text(&self) -> String {
        let members = |texts: Vec<String>| texts.join(",");
        match self {
            Self::Object(fields) => format!(
                "{{{}}}",
                members(
                    fields
                        .iter()
                        .map(|(key, value)| format!(
                            "{}:{}",
                            Value::from(key.as_str()),
                            value.to_text()
                        ))
                        .collect()
                )
            ),
            Self::Array(items) => {
                format!("[{}]", members(items.iter().map(Self::to_text).collect()))
            }
            Self::Scalar(value) => value.to_string(),
        }
    }
}

/// `value` as JSON text, its keys in the order `schema` (a JSON Schema) lists
/// them; keys the schema does not name follow, sorted.
pub(super) fn write_as(value: &Value, schema: Option<&Ordered>, out: &mut String) {
    match value {
        Value::Object(fields) => {
            let shape = schema.and_then(|schema| object_shape(schema, value));
            let properties = shape.and_then(|shape| shape.get("properties"));
            let extra = shape.and_then(|shape| shape.get("additionalProperties"));
            out.push('{');
            let mut first = true;
            let mut entry = |key: &str, value: &Value, schema: Option<&Ordered>| {
                if !std::mem::replace(&mut first, false) {
                    out.push(',');
                }
                out.push_str(&Value::from(key).to_string());
                out.push(':');
                write_as(value, schema, out);
            };
            let named: Vec<(&str, &Ordered)> = match properties {
                Some(Ordered::Object(properties)) => properties
                    .iter()
                    .map(|(key, schema)| (key.as_str(), schema))
                    .collect(),
                _ => Vec::new(),
            };
            for (key, schema) in &named {
                if let Some(value) = fields.get(*key) {
                    entry(key, value, Some(schema));
                }
            }
            for (key, value) in fields {
                if !named.iter().any(|(name, _)| name == key) {
                    entry(key, value, extra);
                }
            }
            out.push('}');
        }
        Value::Array(items) => {
            let shape = schema.and_then(|schema| array_shape(schema));
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_as(item, shape, out);
            }
            out.push(']');
        }
        _ => out.push_str(&value.to_string()),
    }
}

fn branches(schema: &Ordered) -> impl Iterator<Item = &Ordered> {
    match schema.get("anyOf") {
        Some(Ordered::Array(branches)) => branches.iter(),
        _ => std::slice::from_ref(schema).iter(),
    }
}

/// The object branch of a schema that names the most of the value's keys.
fn object_shape<'a>(schema: &'a Ordered, value: &Value) -> Option<&'a Ordered> {
    let score = |branch: &Ordered| {
        branch
            .get("properties")
            .map(|properties| {
                properties
                    .keys()
                    .filter(|key| value.get(*key).is_some())
                    .count()
            })
            .unwrap_or(0)
    };
    branches(schema)
        .filter(|branch| {
            branch.get("properties").is_some() || branch.get("additionalProperties").is_some()
        })
        .max_by_key(|branch| score(branch))
}

fn array_shape(schema: &Ordered) -> Option<&Ordered> {
    branches(schema).find_map(|branch| branch.get("items"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_keys_in_the_schemas_order() -> Result<(), serde_json::Error> {
        let schema: Ordered = serde_json::from_str(
            r#"{"type":"object","properties":{"zeta":{"type":"string"},"list":{"anyOf":[{"type":"array","items":{"type":"object","properties":{"b":{},"a":{}}}},{"type":"null"}]}}}"#,
        )?;
        let value = serde_json::json!({"list": [{"a": 1, "b": 2}], "extra": true, "zeta": "z"});
        let mut out = String::new();
        write_as(&value, Some(&schema), &mut out);
        assert_eq!(out, r#"{"zeta":"z","list":[{"b":2,"a":1}],"extra":true}"#);
        Ok(())
    }
}
