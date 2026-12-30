//! Refuses the arguments Node would refuse, in its words: unknown top-level
//! names first, then each argument's own message from the generated rules.
//! Values nested inside an argument are checked against the schema only.

use serde_json::Value;

use super::{
    catalog::{ArgumentRule, Tool, argument_rule},
    ordered::Ordered,
};

const MAX_NAMED_ARGUMENTS: usize = 5;
const MAX_ARGUMENT_NAME_CHARS: usize = 64;

fn cut(name: &str) -> String {
    let mut chars = name.chars();
    let kept: String = chars.by_ref().take(MAX_ARGUMENT_NAME_CHARS).collect();
    if chars.next().is_some() {
        format!("{kept}…")
    } else {
        kept
    }
}

/// Node's words for arguments a tool does not take.
pub(super) fn unknown_arguments(unknown: &[&str], accepted: &[&str]) -> String {
    let named: Vec<String> = unknown
        .iter()
        .take(MAX_NAMED_ARGUMENTS)
        .map(|name| Value::from(cut(name)).to_string())
        .collect();
    let more = match unknown.len() - named.len() {
        0 => String::new(),
        count => format!(" and {count} more"),
    };
    let accepted = if accepted.is_empty() {
        "none".to_string()
    } else {
        accepted.join(", ")
    };
    format!(
        "Unknown argument{} {}{more}. Accepted arguments: {accepted}.",
        if unknown.len() == 1 { "" } else { "s" },
        named.join(", "),
    )
}

/// Node also reads `delegate_task.target` written as JSON text. Both forms of
/// the arguments get the object it says.
pub(super) fn read_written_target(tool: &Tool, arguments: &mut Value, sent: &mut Ordered) {
    if tool.name != "delegate_task" {
        return;
    }
    let Some(text) = arguments["target"].as_str() else {
        return;
    };
    let (Ok(value), Ok(ordered @ Ordered::Object(_))) = (
        serde_json::from_str::<Value>(text),
        serde_json::from_str::<Ordered>(text),
    ) else {
        return;
    };
    arguments["target"] = value;
    if let Ordered::Object(fields) = sent {
        for (_, field) in fields.iter_mut().filter(|(name, _)| name == "target") {
            *field = ordered.clone();
        }
    }
}

/// A dropped key in a delegated task's target would run it on another model,
/// so those are refused too.
fn unknown_target(tool: &Tool, arguments: &Ordered) -> Option<String> {
    if tool.name != "delegate_task" {
        return None;
    }
    let known = tool
        .input
        .get("properties")?
        .get("target")?
        .get("properties")?;
    let known: Vec<String> = known.keys().map(|key| format!("target.{key}")).collect();
    let Ordered::Object(fields) = arguments.get("target")? else {
        return None;
    };
    let unknown: Vec<String> = fields
        .iter()
        .map(|(key, _)| format!("target.{key}"))
        .filter(|key| !known.contains(key))
        .collect();
    (!unknown.is_empty()).then(|| {
        unknown_arguments(
            &unknown.iter().map(String::as_str).collect::<Vec<_>>(),
            &known.iter().map(String::as_str).collect::<Vec<_>>(),
        )
    })
}

/// `arguments` as sent, in their order, so unknown names are listed as sent.
pub(super) fn check(tool: &Tool, arguments: &Ordered) -> Result<(), String> {
    let refuse = |problem: String| {
        Err(format!(
            "Invalid parameters for tool '{}': {problem}",
            tool.name
        ))
    };
    let Ordered::Object(sent) = arguments else {
        return refuse("Expected object".to_string());
    };
    let accepted: Vec<&str> = tool
        .input
        .get("properties")
        .map(|properties| properties.keys().collect())
        .unwrap_or_default();
    let unknown: Vec<&str> = sent
        .iter()
        .map(|(name, _)| name.as_str())
        .filter(|name| !accepted.contains(name))
        .collect();
    if !unknown.is_empty() {
        return refuse(unknown_arguments(&unknown, &accepted));
    }
    if let Some(problem) = unknown_target(tool, arguments) {
        return refuse(problem);
    }

    let mut problems = Vec::new();
    let empty = ArgumentRule::default();
    for name in &accepted {
        let rule = argument_rule(&tool.name, name).unwrap_or(&empty);
        if tool.name == "ocean_attachment_prepare_upload"
            && *name == "upload"
            && let Some(upload @ Ordered::Object(_)) = arguments.get(name)
        {
            problems.extend(upload_problems(upload));
            continue;
        }
        let Some(value) = arguments.get(name) else {
            if rule.required {
                problems.push(format!("Missing key\n  at [{}]", Value::from(*name)));
            }
            continue;
        };
        let schema = tool
            .input
            .get("properties")
            .and_then(|properties| properties.get(name));
        let Some(schema) = schema else { continue };
        // Node decodes a model selection, which takes more than it advertises.
        if name.ends_with("odelSelection") && is_model_selection(value) {
            continue;
        }
        // Node also decodes a target's options given as a list.
        let listed = (name == &"target")
            .then(|| without_listed_options(value))
            .flatten();
        let value = listed.as_ref().unwrap_or(value);
        if let Some(message) = problem(value, schema, rule) {
            problems.push(format!("{message}\n  at [{}]", Value::from(*name)));
        }
    }
    if problems.is_empty() {
        match between(tool, arguments) {
            Some(problem) => refuse(problem.to_string()),
            None => Ok(()),
        }
    } else {
        refuse(problems.join("\n"))
    }
}

/// Node's `ModelSelection`: an instance, which older callers name `provider`,
/// a model, and options as a list or a map.
fn is_model_selection(value: &Ordered) -> bool {
    let named = |key: &str| {
        value
            .get(key)
            .and_then(Ordered::text)
            .is_some_and(|text| !text.trim().is_empty())
    };
    let options = match value.get("options") {
        None | Some(Ordered::Scalar(Value::Null)) | Some(Ordered::Object(_)) => true,
        Some(Ordered::Array(options)) => options.iter().all(|option| {
            option.get("id").and_then(Ordered::text).is_some()
                && matches!(
                    option.get("value"),
                    Some(Ordered::Scalar(Value::String(_) | Value::Bool(_)))
                )
        }),
        Some(_) => false,
    };
    matches!(value, Ordered::Object(_))
        && (named("instanceId") || named("provider"))
        && named("model")
        && options
}

/// The object without its `options`, when those are a list.
fn without_listed_options(value: &Ordered) -> Option<Ordered> {
    let Ordered::Object(fields) = value else {
        return None;
    };
    matches!(value.get("options"), Some(Ordered::Array(_))).then(|| {
        Ordered::Object(
            fields
                .iter()
                .filter(|(name, _)| name != "options")
                .cloned()
                .collect(),
        )
    })
}

/// What Node checks between two arguments, once each alone is right.
fn between(tool: &Tool, arguments: &Ordered) -> Option<&'static str> {
    let given = |name: &str| {
        arguments
            .get(name)
            .is_some_and(|value| !matches!(value, Ordered::Scalar(Value::Null)))
    };
    match tool.name.as_str() {
        "ocean_thread_update"
            if (arguments.get("action").and_then(Ordered::text) == Some("rename"))
                != given("title") =>
        {
            Some("rename requires title; regenerate_title does not accept one.")
        }
        _ => None,
    }
}

fn problem(value: &Ordered, schema: &Ordered, rule: &ArgumentRule) -> Option<String> {
    let null = matches!(value, Ordered::Scalar(Value::Null));
    if null && !rule.required {
        return None;
    }
    if let Ordered::Scalar(Value::Number(number)) = value {
        let number = number.as_f64().unwrap_or(f64::NAN);
        if let Some(low) = &rule.low
            && below(schema, number)
        {
            return Some(low.clone());
        }
        if let Some(high) = &rule.high
            && above(schema, number)
        {
            return Some(high.clone());
        }
    }
    if let Some(text) = value.text() {
        let length = text.encode_utf16().count() as f64;
        // Node's message names a limit the advertised schema does not always.
        if let Some(short) = &rule.short
            && bound(schema, "minLength")
                .or_else(|| stated(short, "length of at least "))
                .is_some_and(|least| length < least)
        {
            return Some(short.clone());
        }
        if let Some(long) = &rule.long
            && bound(schema, "maxLength")
                .or_else(|| stated(long, "length of at most "))
                .is_some_and(|most| length > most)
        {
            return Some(long.clone());
        }
    }
    if let Ordered::Array(items) = value {
        let count = items.len() as f64;
        if let Some(short) = &rule.short
            && bound(schema, "minItems")
                .or_else(|| stated(short, "length of at least "))
                .is_some_and(|least| count < least)
        {
            return Some(short.clone());
        }
        if let Some(long) = &rule.long
            && bound(schema, "maxItems")
                .or_else(|| stated(long, "length of at most "))
                .is_some_and(|most| count > most)
        {
            return Some(long.clone());
        }
    }
    let blank = value.text().is_some_and(|text| text.trim().is_empty())
        && rule
            .blank
            .as_deref()
            .is_some_and(|message| message.starts_with("Expected a non-blank"));
    if !blank && matches(value, schema) {
        return None;
    }
    let message = match value.text() {
        Some(_) => rule.blank.as_ref().or(rule.wrong.as_ref()),
        None => rule.wrong.as_ref(),
    };
    Some(
        message
            .cloned()
            .unwrap_or_else(|| "Expected a valid value".to_string()),
    )
}

/// Node's words for a file to upload: the union of an image and another file.
/// The image shape is always tried, the file shape only for `type: "file"`.
fn upload_problems(upload: &Ordered) -> Vec<String> {
    const IMAGE_TYPES: [&str; 4] = ["image/gif", "image/jpeg", "image/png", "image/webp"];
    let kind = upload.get("type").map(Ordered::text);
    let text = |field: &str, longest: usize| match upload.get(field) {
        None => Some("Missing key".to_string()),
        Some(value) => match value.text() {
            None => Some("Expected string".to_string()),
            Some(text) if text.trim().is_empty() => Some("Expected a non-blank string".to_string()),
            Some(text) if text.trim().encode_utf16().count() > longest => Some(format!(
                "Expected a value with a length of at most {longest}"
            )),
            Some(_) => None,
        },
    };
    // Every check of a number is reported, not only the first it fails.
    let size = |most: u64| match upload.get("sizeBytes") {
        None => vec!["Missing key".to_string()],
        Some(Ordered::Scalar(Value::Number(number))) => {
            let number = number.as_f64().unwrap_or_default();
            [
                (number.fract() != 0.0).then(|| "Expected an integer".to_string()),
                (number < 1.0).then(|| "Expected a value greater than or equal to 1".to_string()),
                (number > most as f64)
                    .then(|| format!("Expected a value less than or equal to {most}")),
            ]
            .into_iter()
            .flatten()
            .collect()
        }
        Some(_) => vec!["Expected number".to_string()],
    };
    let at = |field: &str, problem: Option<String>| {
        problem.map(|problem| format!("{problem}\n  at [\"upload\"][\"{field}\"]"))
    };
    let image_type = match upload.get("mimeType") {
        None => Some("Missing key".to_string()),
        Some(value) if value.text().is_some_and(|kind| IMAGE_TYPES.contains(&kind)) => None,
        Some(_) => Some(format!(
            "Expected {}",
            IMAGE_TYPES.map(|kind| format!("\"{kind}\"")).join(" | ")
        )),
    };
    let image = [
        at(
            "type",
            kind.filter(|kind| *kind != Some("image"))
                .map(|_| "Expected \"image\"".to_string()),
        ),
        at("name", text("name", 255)),
        at("mimeType", image_type),
    ];
    let sized = |most: u64| {
        size(most)
            .into_iter()
            .filter_map(|problem| at("sizeBytes", Some(problem)))
    };
    let mut problems: Vec<String> = image
        .into_iter()
        .flatten()
        .chain(sized(10 * 1024 * 1024))
        .collect();
    if problems.is_empty() {
        return Vec::new();
    }
    if kind == Some(Some("file")) {
        let file: Vec<String> = [
            at("name", text("name", 255)),
            at("mimeType", text("mimeType", 100)),
        ]
        .into_iter()
        .flatten()
        .chain(sized(50 * 1024 * 1024))
        .collect();
        if file.is_empty() {
            return Vec::new();
        }
        problems.extend(file);
    }
    problems
}

fn stated(message: &str, before: &str) -> Option<f64> {
    message.split_once(before)?.1.trim().parse().ok()
}

fn bound(schema: &Ordered, key: &str) -> Option<f64> {
    match schema.get(key) {
        Some(Ordered::Scalar(value)) => value.as_f64(),
        _ => None,
    }
}

fn below(schema: &Ordered, number: f64) -> bool {
    bound(schema, "minimum").is_some_and(|least| number < least)
        || bound(schema, "exclusiveMinimum").is_some_and(|least| number <= least)
}

fn above(schema: &Ordered, number: f64) -> bool {
    bound(schema, "maximum").is_some_and(|most| number > most)
        || bound(schema, "exclusiveMaximum").is_some_and(|most| number >= most)
}

/// Whether the value fits the advertised schema.
fn matches(value: &Ordered, schema: &Ordered) -> bool {
    if let Some(Ordered::Array(branches)) = schema.get("anyOf") {
        return branches.iter().any(|branch| matches(value, branch));
    }
    if let Some(Ordered::Array(members)) = schema.get("enum") {
        return matches!(value, Ordered::Scalar(value)
            if members.iter().any(|member| matches!(member, Ordered::Scalar(member) if member == value)));
    }
    match schema.get("type").and_then(Ordered::text) {
        Some("string") => value.text().is_some_and(|text| {
            let length = text.encode_utf16().count() as f64;
            bound(schema, "minLength").is_none_or(|least| length >= least)
                && bound(schema, "maxLength").is_none_or(|most| length <= most)
        }),
        Some("boolean") => matches!(value, Ordered::Scalar(Value::Bool(_))),
        Some("null") => matches!(value, Ordered::Scalar(Value::Null)),
        Some("number") => {
            matches!(value, Ordered::Scalar(Value::Number(number))
                if number.as_f64().is_some_and(|number| !below(schema, number) && !above(schema, number)))
        }
        Some("integer") => {
            matches!(value, Ordered::Scalar(Value::Number(number))
                if number.as_f64().is_some_and(|number| number.fract() == 0.0 && !below(schema, number) && !above(schema, number)))
        }
        Some("array") => match value {
            Ordered::Array(items) => {
                let count = items.len() as f64;
                bound(schema, "minItems").is_none_or(|least| count >= least)
                    && bound(schema, "maxItems").is_none_or(|most| count <= most)
                    && schema
                        .get("items")
                        .is_none_or(|item| items.iter().all(|value| matches(value, item)))
            }
            _ => false,
        },
        Some("object") => match value {
            Ordered::Object(fields) => {
                let required = match schema.get("required") {
                    Some(Ordered::Array(names)) => names
                        .iter()
                        .filter_map(Ordered::text)
                        .all(|name| value.get(name).is_some()),
                    _ => true,
                };
                required
                    && fields.iter().all(|(name, value)| {
                        if let Some(property) = schema
                            .get("properties")
                            .and_then(|properties| properties.get(name))
                        {
                            return matches!(value, Ordered::Scalar(Value::Null))
                                || matches(value, property);
                        }
                        match schema.get("additionalProperties") {
                            Some(Ordered::Scalar(Value::Bool(false))) => false,
                            Some(Ordered::Scalar(Value::Bool(true))) | None => true,
                            Some(property) => {
                                matches!(value, Ordered::Scalar(Value::Null))
                                    || matches(value, property)
                            }
                        }
                    })
            }
            _ => false,
        },
        _ => true,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::mcp::catalog::find;

    #[test]
    fn says_what_node_says_about_arguments() -> Result<(), String> {
        let tool = find("ocean_thread_read").ok_or("no tool")?;
        let checked = |json: &str| {
            check(
                tool,
                &serde_json::from_str(json).unwrap_or(Ordered::Array(Vec::new())),
            )
            .err()
            .unwrap_or_default()
        };
        let prefix = "Invalid parameters for tool 'ocean_thread_read': ";
        assert_eq!(
            checked(r#"{}"#),
            format!("{prefix}Missing key\n  at [\"threadId\"]")
        );
        assert_eq!(
            checked(r#"{"threadId":5}"#),
            format!("{prefix}Expected string\n  at [\"threadId\"]")
        );
        assert_eq!(
            checked(r#"{"threadId":" "}"#),
            format!("{prefix}Expected a non-blank string\n  at [\"threadId\"]")
        );
        assert_eq!(checked(r#"{"threadId":"a","limit":null}"#), "");
        assert!(checked(r#"{"threadId":"a","z":1,"b":2}"#)
            .starts_with(&format!("{prefix}Unknown arguments \"z\", \"b\". Accepted arguments: environmentId, threadId,")));
        Ok(())
    }

    #[test]
    fn nested_objects_respect_additional_properties_false_and_string_bounds() {
        let obj_schema: Ordered =
            serde_json::from_str(r#"{"type":"object","properties":{"name":{"type":"string","minLength":2,"maxLength":4}},"additionalProperties":false}"#)
                .unwrap();
        let ok: Ordered = serde_json::from_str(r#"{"name":"ab"}"#).unwrap();
        let extra: Ordered = serde_json::from_str(r#"{"name":"ab","extra":1}"#).unwrap();
        let short: Ordered = serde_json::from_str(r#"{"name":"a"}"#).unwrap();
        let long: Ordered = serde_json::from_str(r#"{"name":"abcde"}"#).unwrap();
        assert!(matches(&ok, &obj_schema));
        assert!(!matches(&extra, &obj_schema));
        assert!(!matches(&short, &obj_schema));
        assert!(!matches(&long, &obj_schema));
    }
}
