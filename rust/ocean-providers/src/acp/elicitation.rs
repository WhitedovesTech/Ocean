//! Elicitation form parsing and answer validation matching
//! `packages/provider-acp/src/server/elicitationForm.ts`.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::{Map, Value, json};

#[derive(Debug, Clone, PartialEq, Eq)]
struct ChoiceOption {
    label: String,
    description: String,
    value: String,
}

#[derive(Debug, Clone)]
enum Field {
    Text {
        allows_empty: bool,
    },
    Number {
        integer: bool,
    },
    Boolean,
    Choice {
        values: HashSet<String>,
    },
    MultiChoice {
        values: HashSet<String>,
        min_items: usize,
        max_items: usize,
    },
}

#[derive(Debug, Clone)]
pub struct ElicitationForm {
    pub questions: Vec<Value>,
    fields: Vec<(String, Field)>,
    companions: HashMap<String, String>,
    folded: HashSet<String>,
    required: HashSet<String>,
    allow_other: bool,
}

fn non_empty_trimmed(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn json_quoted(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| format!("\"{value}\""))
}

fn has_distinct_labels(options: &[ChoiceOption]) -> bool {
    let set: HashSet<&str> = options.iter().map(|o| o.label.as_str()).collect();
    set.len() == options.len()
}

fn quoted_label(opt: &ChoiceOption) -> ChoiceOption {
    let label = json_quoted(&opt.value);
    let description = if opt.description == opt.label {
        label.clone()
    } else {
        opt.description.clone()
    };
    ChoiceOption {
        label,
        description,
        value: opt.value.clone(),
    }
}

fn distinct_labels(options: Vec<ChoiceOption>) -> Vec<ChoiceOption> {
    if has_distinct_labels(&options) {
        return options;
    }
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for opt in &options {
        *counts.entry(opt.label.as_str()).or_insert(0) += 1;
    }
    let relabeled: Vec<ChoiceOption> = options
        .iter()
        .map(|opt| {
            if counts.get(opt.label.as_str()).copied().unwrap_or(0) == 1 {
                opt.clone()
            } else {
                quoted_label(opt)
            }
        })
        .collect();
    if has_distinct_labels(&relabeled) {
        relabeled
    } else {
        options.iter().map(quoted_label).collect()
    }
}

fn enum_options(entries: &[Value]) -> Option<Vec<ChoiceOption>> {
    if entries.is_empty() {
        return None;
    }
    let strs: Vec<&str> = entries
        .iter()
        .map(Value::as_str)
        .collect::<Option<Vec<_>>>()?;
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for s in &strs {
        *counts.entry(s.trim()).or_insert(0) += 1;
    }
    let options: Vec<ChoiceOption> = strs
        .iter()
        .map(|&s| {
            let plain = s.trim();
            let label = if !plain.is_empty() && counts.get(plain).copied().unwrap_or(0) == 1 {
                plain.to_string()
            } else {
                json_quoted(s)
            };
            ChoiceOption {
                description: label.clone(),
                label,
                value: s.to_string(),
            }
        })
        .collect();
    if has_distinct_labels(&options) {
        Some(options)
    } else {
        Some(
            options
                .into_iter()
                .map(|o| {
                    let label = json_quoted(&o.value);
                    ChoiceOption {
                        description: label.clone(),
                        label,
                        value: o.value,
                    }
                })
                .collect(),
        )
    }
}

fn titled_option(entry: &Value) -> Option<ChoiceOption> {
    let obj = entry.as_object()?;
    let raw_const = obj.get("const")?.as_str()?;
    let label = non_empty_trimmed(obj.get("title"))
        .or_else(|| non_empty_trimmed(obj.get("const")))
        .unwrap_or_else(|| json_quoted(raw_const));
    let description = non_empty_trimmed(obj.get("description")).unwrap_or_else(|| label.clone());
    Some(ChoiceOption {
        label,
        description,
        value: raw_const.to_string(),
    })
}

fn choice_options(entries: &[Value]) -> Option<Vec<ChoiceOption>> {
    if entries.is_empty() {
        return None;
    }
    let options: Vec<ChoiceOption> = entries
        .iter()
        .map(titled_option)
        .collect::<Option<Vec<_>>>()?;
    Some(distinct_labels(options))
}

fn parse_field(property: &Map<String, Value>) -> Option<(Field, Vec<ChoiceOption>)> {
    match property.get("type").and_then(Value::as_str)? {
        "string" => {
            let enum_val = property.get("enum").filter(|v| !v.is_null());
            let one_of_val = property.get("oneOf").filter(|v| !v.is_null());
            if enum_val.is_none() && one_of_val.is_none() {
                let allows_empty = property
                    .get("minLength")
                    .and_then(Value::as_f64)
                    .is_none_or(|n| n <= 0.0);
                return Some((Field::Text { allows_empty }, Vec::new()));
            }
            let options = if let Some(one_of) = one_of_val.and_then(Value::as_array) {
                choice_options(one_of)?
            } else {
                let en = enum_val.and_then(Value::as_array)?;
                enum_options(en)?
            };
            let values = options.iter().map(|o| o.value.clone()).collect();
            Some((Field::Choice { values }, options))
        }
        "array" => {
            let items = property.get("items")?.as_object()?;
            let options = if items.get("type").and_then(Value::as_str) == Some("string") {
                enum_options(items.get("enum")?.as_array()?)?
            } else if items.get("type").is_none() {
                choice_options(items.get("anyOf")?.as_array()?)?
            } else {
                return None;
            };
            let values: HashSet<String> = options.iter().map(|o| o.value.clone()).collect();
            let min_items = property
                .get("minItems")
                .and_then(Value::as_u64)
                .map(|v| v as usize)
                .unwrap_or(0);
            let max_items = property
                .get("maxItems")
                .and_then(Value::as_u64)
                .map(|v| v as usize)
                .unwrap_or(usize::MAX);
            if max_items == 0 || min_items > max_items || min_items > values.len() {
                return None;
            }
            Some((
                Field::MultiChoice {
                    values,
                    min_items,
                    max_items,
                },
                options,
            ))
        }
        "boolean" => Some((
            Field::Boolean,
            vec![
                ChoiceOption {
                    label: "true".into(),
                    description: "Yes".into(),
                    value: "true".into(),
                },
                ChoiceOption {
                    label: "false".into(),
                    description: "No".into(),
                    value: "false".into(),
                },
            ],
        )),
        "number" => Some((Field::Number { integer: false }, Vec::new())),
        "integer" => Some((Field::Number { integer: true }, Vec::new())),
        _ => None,
    }
}

fn exact_integer_roundtrips(literal: &str, parsed: f64) -> bool {
    if !parsed.is_finite() || parsed.fract() != 0.0 {
        return false;
    }
    if parsed.abs() <= (1u64 << 53) as f64 {
        return true;
    }
    let formatted = format!("{parsed:.0}");
    let trimmed = literal.trim().trim_start_matches('+');
    trimmed == formatted
}

fn typed_answer(field: &Field, answer: &Value) -> Option<Value> {
    match field {
        Field::Text { allows_empty } => {
            let s = answer.as_str()?;
            if !s.is_empty() || *allows_empty {
                Some(Value::String(s.to_string()))
            } else {
                None
            }
        }
        Field::Boolean => match answer {
            Value::Bool(b) => Some(Value::Bool(*b)),
            Value::String(s) if s == "true" => Some(Value::Bool(true)),
            Value::String(s) if s == "false" => Some(Value::Bool(false)),
            _ => None,
        },
        Field::Number { integer } => {
            let (parsed, literal) = match answer {
                Value::Number(n) => (n.as_f64()?, None),
                Value::String(s) => {
                    let trimmed = s.trim();
                    if trimmed.is_empty() {
                        return None;
                    }
                    (trimmed.parse::<f64>().ok()?, Some(trimmed))
                }
                _ => return None,
            };
            if !parsed.is_finite() {
                return None;
            }
            if !*integer {
                return serde_json::Number::from_f64(parsed).map(Value::Number);
            }
            if parsed.fract() != 0.0 {
                return None;
            }
            if let Some(lit) = literal
                && !exact_integer_roundtrips(lit, parsed)
            {
                return None;
            }
            if parsed >= i64::MIN as f64 && parsed <= i64::MAX as f64 {
                Some(Value::Number(serde_json::Number::from(parsed as i64)))
            } else {
                serde_json::Number::from_f64(parsed).map(Value::Number)
            }
        }
        Field::Choice { values } => {
            let s = answer.as_str()?;
            values.contains(s).then(|| Value::String(s.to_string()))
        }
        Field::MultiChoice {
            values,
            min_items,
            max_items,
        } => {
            let arr = answer.as_array()?;
            let mut seen = HashSet::new();
            let mut selected = Vec::new();
            for entry in arr {
                if let Some(s) = entry.as_str()
                    && values.contains(s)
                    && seen.insert(s.to_string())
                {
                    selected.push(Value::String(s.to_string()));
                }
            }
            if selected.is_empty() && !arr.is_empty() {
                return None;
            }
            if selected.len() >= *min_items && selected.len() <= *max_items {
                Some(Value::Array(selected))
            } else {
                None
            }
        }
    }
}

/// Parses an ACP `elicitation/create` `requestedSchema` into Ocean user-input questions.
pub fn parse_elicitation_form(
    requested_schema: &Value,
    message: &str,
    allow_other: bool,
) -> Option<ElicitationForm> {
    let schema = requested_schema.as_object()?;
    let required: HashSet<String> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();

    let props = schema.get("properties").and_then(Value::as_object);
    let mut fields: Vec<(String, Field)> = Vec::new();
    let mut field_map: BTreeMap<String, Field> = BTreeMap::new();
    let mut parsed_fields: Vec<(String, Map<String, Value>, Vec<ChoiceOption>)> = Vec::new();

    if let Some(props) = props {
        for (id, value) in props {
            let property = value.as_object()?;
            let (field, options) = parse_field(property)?;
            if non_empty_trimmed(Some(&Value::String(id.clone()))).as_deref() != Some(id.as_str()) {
                return None;
            }
            field_map.insert(id.clone(), field.clone());
            fields.push((id.clone(), field));
            parsed_fields.push((id.clone(), property.clone(), options));
        }
    }

    let mut companions: HashMap<String, String> = HashMap::new();
    for (id, field) in &fields {
        if !matches!(field, Field::Choice { .. }) || required.contains(id) {
            continue;
        }
        let candidates = [format!("{id}__other"), format!("{id}_other")];
        if let Some(companion_id) = candidates.into_iter().find(|cand| {
            matches!(field_map.get(cand), Some(Field::Text { .. })) && !required.contains(cand)
        }) {
            companions.insert(id.clone(), companion_id);
        }
    }
    let folded: HashSet<String> = companions.values().cloned().collect();

    let mut questions = Vec::new();
    for (id, property, options) in parsed_fields {
        if folded.contains(&id) {
            continue;
        }
        let Some(field) = field_map.get(&id) else {
            continue;
        };
        let header = non_empty_trimmed(property.get("title"))
            .unwrap_or_else(|| format!("Question {}", questions.len() + 1));
        let question_text =
            non_empty_trimmed(property.get("description")).unwrap_or_else(|| message.to_string());
        let opts: Vec<Value> = options
            .into_iter()
            .map(|o| {
                json!({
                    "label": o.label,
                    "description": o.description,
                    "value": o.value,
                })
            })
            .collect();
        let mut q = Map::new();
        q.insert("id".into(), json!(id));
        q.insert("header".into(), json!(header));
        q.insert("question".into(), json!(question_text));
        q.insert("options".into(), Value::Array(opts));
        let allows_custom = matches!(field, Field::Text { .. } | Field::Number { .. })
            || companions.contains_key(&id)
            || (allow_other && matches!(field, Field::Choice { .. }));
        if !allows_custom {
            q.insert("allowCustomAnswer".into(), json!(false));
        }
        if let Field::MultiChoice { min_items, .. } = field {
            q.insert("multiSelect".into(), json!(true));
            if *min_items > 1 {
                q.insert("minSelections".into(), json!(min_items));
            }
            if *min_items > 0 && required.contains(&id) {
                q.insert("required".into(), json!(true));
            }
        } else if !required.contains(&id) {
            q.insert("required".into(), json!(false));
        }
        questions.push(Value::Object(q));
    }

    Some(ElicitationForm {
        questions,
        fields,
        companions,
        folded,
        required,
        allow_other,
    })
}

impl ElicitationForm {
    /// Types user answers according to the schema; returns `None` if a required field is missing/invalid.
    pub fn content(&self, answers: &Map<String, Value>) -> Option<Map<String, Value>> {
        let field_map: BTreeMap<&str, &Field> =
            self.fields.iter().map(|(k, v)| (k.as_str(), v)).collect();
        let mut out = Map::new();
        for (id, field) in &self.fields {
            if self.folded.contains(id) {
                continue;
            }
            let answer = answers.get(id);
            let typed = answer.and_then(|a| typed_answer(field, a));
            let companion_id = self.companions.get(id);
            let companion = companion_id.and_then(|c| field_map.get(c.as_str()).copied());
            if let Some(val) = typed {
                out.insert(id.clone(), val);
            } else if let (Some(cid), Some(cfield), Some(ans)) = (companion_id, companion, answer)
                && let Some(val) = typed_answer(cfield, ans)
            {
                out.insert(cid.clone(), val);
            } else if self.allow_other
                && matches!(field, Field::Choice { .. })
                && let Some(s) = answer.and_then(Value::as_str)
                && !s.trim().is_empty()
            {
                out.insert(id.clone(), Value::String(s.to_string()));
            } else if self.required.contains(id) {
                return None;
            }
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_titled_multiselect_and_types_answers() {
        let schema = json!({
            "type": "object",
            "title": "Fixture areas",
            "properties": {
                "fixture_areas": {
                    "type": "array",
                    "title": "Areas",
                    "description": "Which areas should this fixture cover?",
                    "minItems": 1,
                    "items": {
                        "anyOf": [
                            { "const": "schemas", "title": "Strict schemas", "description": "Typed wire shapes" },
                            { "const": "ui", "title": "UI flexibility" },
                            { "const": "docs", "title": "Docs" }
                        ]
                    }
                }
            },
            "required": ["fixture_areas"]
        });
        let form = parse_elicitation_form(&schema, "Choose the fixture areas.", false);
        assert!(form.is_some());
        if let Some(form) = form {
            assert_eq!(form.questions.len(), 1);
            assert_eq!(form.questions[0]["header"], "Areas");
            assert_eq!(form.questions[0]["multiSelect"], true);
            assert_eq!(form.questions[0]["required"], true);
            assert_eq!(form.questions[0]["allowCustomAnswer"], false);
            assert_eq!(form.questions[0]["options"][0]["value"], "schemas");
            assert_eq!(form.questions[0]["options"][0]["label"], "Strict schemas");
            assert_eq!(
                form.questions[0]["options"][0]["description"],
                "Typed wire shapes"
            );

            let mut answers = Map::new();
            answers.insert("fixture_areas".into(), json!(["ui", "schemas"]));
            let content = form.content(&answers);
            assert_eq!(
                content.map(Value::Object),
                Some(json!({ "fixture_areas": ["ui", "schemas"] }))
            );
        }
    }

    #[test]
    fn folds_optional_companion_other_field() {
        let schema = json!({
            "type": "object",
            "properties": {
                "color": { "type": "string", "title": "Color", "enum": ["red", "blue"] },
                "color_other": { "type": "string", "title": "Other" }
            }
        });
        let form = parse_elicitation_form(&schema, "Pick a color", false);
        assert!(form.is_some());
        if let Some(form) = form {
            assert_eq!(form.questions.len(), 1);
            let mut answers = Map::new();
            answers.insert("color".into(), json!("green"));
            let content = form.content(&answers);
            assert_eq!(
                content.map(Value::Object),
                Some(json!({ "color_other": "green" }))
            );
        }
    }
}
