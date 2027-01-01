//! An MCP server's question to the person, as Node's `CodexMcpElicitation.ts`
//! reads it for both providers.

use serde_json::{Map, Value, json};

/// The names Codex knows Ocean's own server under.
pub fn is_ocean_server(name: &str) -> bool {
    name == "ocean" || name == "ocean-direct"
}

/// The tool a request asks to run, where its approval can be kept for the
/// project: `persistableCodexMcpTool`.
pub fn persistable_tool(request: &Value) -> Option<&str> {
    let meta = &request["_meta"];
    let tool = meta["tool_name"].as_str()?;
    let named = (1..=128).contains(&tool.len())
        && tool
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'));
    let form = form(request)?;
    let asks_nothing =
        fields(form).next().is_none() && form["required"].as_array().is_none_or(Vec::is_empty);
    let persists = meta["persist"]
        .as_array()
        .is_some_and(|persist| persist.iter().any(|value| value == "always"));
    (meta["codex_approval_kind"] == "mcp_tool_call" && named && persists && asks_nothing)
        .then_some(tool)
}

/// How long a persisting answer would last.
fn persistence(value: &str) -> Option<&'static str> {
    let value = value.to_lowercase();
    if value.contains("session") {
        return Some("acceptForSession");
    }
    ["always", "permanent", "forever", "persistent"]
        .iter()
        .any(|word| value.contains(word))
        .then_some("acceptAlways")
}

/// The fields of a form request.
fn form(request: &Value) -> Option<&Value> {
    let schema = &request["requestedSchema"];
    (request["mode"] != "url" && schema.is_object()).then_some(schema)
}

fn fields(form: &Value) -> impl Iterator<Item = (&String, &Value)> {
    form["properties"].as_object().into_iter().flatten()
}

/// The choices of a field: value and title.
fn choices(field: &Value) -> Vec<(&str, Option<&str>)> {
    if let Some(one_of) = field["oneOf"].as_array() {
        return one_of
            .iter()
            .filter_map(|option| Some((option["const"].as_str()?, option["title"].as_str())))
            .collect();
    }
    let names = field["enumNames"].as_array();
    field["enum"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .filter_map(|(index, value)| {
            let name = names.and_then(|names| names.get(index)?.as_str());
            Some((value.as_str()?, name))
        })
        .collect()
}

fn persistence_field(key: &str, field: &Value) -> bool {
    persistence(key).is_some()
        || key.to_lowercase() == "persist"
        || ["title", "description"]
            .iter()
            .any(|name| field[*name].as_str().and_then(persistence).is_some())
}

/// `once`, `accept`, `approve` or `allow`, optionally followed by `once`,
/// `once only` or `this time`.
fn approves_once(value: &str) -> bool {
    let value = value.trim().to_lowercase();
    let separated = |rest: &str| {
        rest.trim_start_matches(|c: char| c == '_' || c == '-' || c.is_whitespace())
            .to_string()
    };
    ["once", "accept", "approve", "allow"]
        .iter()
        .filter_map(|word| value.strip_prefix(word))
        .any(|rest| {
            if rest.is_empty() {
                return true;
            }
            let rest = separated(rest);
            if let Some(after) = rest.strip_prefix("once") {
                return after.is_empty() || separated(after) == "only";
            }
            rest.strip_prefix("this")
                .is_some_and(|after| separated(after) == "time")
        })
}

/// `toMcpElicitationResponse`.
pub fn response(request: &Value, decision: &str) -> Value {
    if decision == "decline" || decision == "cancel" {
        return json!({ "action": decision });
    }
    // Ocean cannot open a link itself; `cancel` leaves no saved decision.
    if request["mode"] == "url" {
        return json!({ "action": "cancel" });
    }
    let persist = match decision {
        "acceptForSession" => Some("session"),
        "acceptAlways" => Some("always"),
        _ => None,
    };
    let form = form(request);
    let mut content = Map::new();
    for (key, field) in form.iter().flat_map(|form| fields(form)) {
        let chosen = choices(field).into_iter().find(|(value, _)| match persist {
            Some(_) => persistence(value) == Some(decision),
            None => approves_once(value) && persistence(value).is_none(),
        });
        if let Some((value, _)) = chosen {
            content.insert(key.clone(), json!(value));
        } else if field["type"] == "boolean" && persistence_field(key, field) {
            content.insert(key.clone(), json!(decision == "acceptAlways"));
        } else if !field["default"].is_null() {
            content.insert(key.clone(), field["default"].clone());
        }
    }
    let missing = form
        .and_then(|form| form["required"].as_array())
        .is_some_and(|required| {
            required
                .iter()
                .filter_map(Value::as_str)
                .any(|key| !content.contains_key(key))
        });
    if missing {
        return json!({ "action": "cancel" });
    }
    let mut answer = json!({ "action": "accept" });
    if let Some(persist) = persist {
        answer["_meta"] = json!({ "persist": persist });
    }
    if form.is_some() {
        answer["content"] = Value::Object(content);
    }
    answer
}

/// The app a Codex request is about.
pub fn codex_app_name(request: &Value) -> String {
    let meta = &request["_meta"];
    let named = [
        &meta["app_name"],
        &meta["appName"],
        &meta["app"],
        &meta["target"]["app"],
        &meta["target"]["name"],
        &meta["tool_params"]["app_name"],
        &meta["tool_params"]["app"],
    ]
    .into_iter()
    .find_map(Value::as_str);
    if let Some(name) = named {
        return name.to_string();
    }
    let message = request["message"].as_str().unwrap_or_default();
    let prefix = "allow chatgpt to use ";
    let asked = message
        .get(..prefix.len())
        .filter(|start| start.eq_ignore_ascii_case(prefix))
        .and_then(|_| message[prefix.len()..].strip_suffix('?'))
        .filter(|name| !name.is_empty() && !name.contains('\n'));
    asked
        .or_else(|| meta["connector_name"].as_str())
        .or_else(|| meta["connectorName"].as_str())
        .or_else(|| request["serverName"].as_str())
        .unwrap_or_default()
        .to_string()
}

/// The answers a Codex approval card offers.
pub fn codex_options(request: &Value) -> Vec<Value> {
    let meta = &request["_meta"];
    let mut session = None;
    let mut always = None;
    let mut offer = |decision: &str, label: &str| {
        let slot = if decision == "acceptForSession" {
            &mut session
        } else {
            &mut always
        };
        *slot = Some(label.to_string());
    };
    let persist = match &meta["persist"] {
        Value::Array(values) => values.iter().filter_map(Value::as_str).collect(),
        other => other.as_str().into_iter().collect::<Vec<_>>(),
    };
    for value in persist {
        if let Some(decision) = persistence(value) {
            offer(decision, "");
        }
    }
    if meta["allowPersistentApproval"] == true {
        offer("acceptAlways", "");
    }
    for (key, field) in form(request).iter().flat_map(|form| fields(form)) {
        for (value, name) in choices(field) {
            if let Some(decision) = persistence(value) {
                offer(decision, name.unwrap_or_default());
            }
        }
        if field["type"] == "boolean" && persistence_field(key, field) {
            offer("acceptAlways", field["title"].as_str().unwrap_or_default());
        }
    }
    let mut options = vec![
        json!({ "decision": "cancel", "label": "Cancel" }),
        json!({ "decision": "decline", "label": "Decline" }),
    ];
    for (decision, offered, fallback) in [
        ("acceptForSession", session, "Always allow this session"),
        ("acceptAlways", always, "Always allow"),
    ] {
        let Some(label) = offered else {
            continue;
        };
        if response(request, decision)["action"] != "accept" {
            continue;
        }
        let label = if label.is_empty() {
            fallback.to_string()
        } else {
            label
        };
        options.push(json!({ "decision": decision, "label": label }));
    }
    options.push(json!({ "decision": "accept", "label": "Approve" }));
    options
}

const SESSION_WORDS: [&str; 10] = [
    "current", "during", "entire", "for", "in", "only", "session", "the", "this", "whole",
];
const APPROVING_WORDS: [&str; 20] = [
    "accept",
    "accepted",
    "allow",
    "allowed",
    "approve",
    "approved",
    "enable",
    "enabled",
    "grant",
    "granted",
    "ok",
    "permit",
    "permitted",
    "persist",
    "remember",
    "trust",
    "trusted",
    "unblock",
    "unblocked",
    "yes",
];
const NEGATED_WORDS: [&str; 39] = [
    "ban",
    "banned",
    "block",
    "blocked",
    "cancel",
    "canceled",
    "cancelled",
    "cannot",
    "cant",
    "decline",
    "declined",
    "deny",
    "denied",
    "disable",
    "disabled",
    "disallow",
    "disallowed",
    "dismiss",
    "dismissed",
    "dont",
    "forbid",
    "forbidden",
    "never",
    "no",
    "not",
    "prevent",
    "prevented",
    "prohibit",
    "prohibited",
    "refuse",
    "refused",
    "reject",
    "rejected",
    "revoke",
    "revoked",
    "skip",
    "skipped",
    "stop",
    "wont",
];

/// A choice that clearly approves for the session. Claude drops the server's
/// `_meta.persist`, so the form is all there is to go by.
fn approves_session(value: &str) -> bool {
    if persistence(value) != Some("acceptForSession") {
        return false;
    }
    let mut split = String::new();
    let mut lower = false;
    for c in value.chars().filter(|c| !matches!(c, '\'' | '’')) {
        if lower && c.is_ascii_uppercase() {
            split.push(' ');
        }
        lower = c.is_ascii_lowercase();
        split.push(c.to_ascii_lowercase());
    }
    let words: Vec<&str> = split
        .split(|c: char| !c.is_ascii_lowercase())
        .filter(|word| !word.is_empty())
        .collect();
    if words.is_empty() || words.iter().any(|word| NEGATED_WORDS.contains(word)) {
        return false;
    }
    words.iter().all(|word| SESSION_WORDS.contains(word))
        || words.iter().any(|word| APPROVING_WORDS.contains(word))
}

/// `mcpElicitationOffersSessionApproval`.
pub fn offers_session_approval(request: &Value) -> bool {
    form(request)
        .iter()
        .flat_map(|form| fields(form))
        .any(|(_, field)| {
            choices(field)
                .into_iter()
                .any(|(value, _)| approves_session(value))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form_of(properties: Value, required: Value) -> Value {
        json!({ "mode": "form", "requestedSchema": {
            "type": "object", "properties": properties, "required": required,
        } })
    }

    #[test]
    fn answers_a_form_as_node_does() {
        let choice = form_of(
            json!({ "scope": { "enum": ["allow_once", "allow_session", "deny"] } }),
            json!(["scope"]),
        );
        assert_eq!(
            response(&choice, "accept"),
            json!({ "action": "accept", "content": { "scope": "allow_once" } })
        );
        assert_eq!(
            response(&choice, "acceptForSession"),
            json!({ "action": "accept", "_meta": { "persist": "session" },
                    "content": { "scope": "allow_session" } })
        );
        assert_eq!(
            response(&choice, "acceptAlways"),
            json!({ "action": "cancel" })
        );
        assert_eq!(response(&choice, "decline"), json!({ "action": "decline" }));
        assert!(offers_session_approval(&choice));
        let refusal = form_of(json!({ "scope": { "enum": ["deny_session"] } }), json!([]));
        assert!(!offers_session_approval(&refusal));
    }
}
