//! A reply outside any chat, for titles, branch names and commit messages:
//! a session of its own, prompted once, read from the event stream and removed.
//! Node's `v2/textGeneration.ts`.

use std::{sync::Arc, time::Duration};

use serde_json::{Value, json};

use super::{
    attachments::{Image, post_prompt},
    catalog::parse_model_ref,
    http::{OpenCodeEventStream, OpenCodeHttpClient, SseStreamEvent},
    server::SharedServer,
};
use crate::ids;

const GENERATION_TIMEOUT: Duration = Duration::from_secs(180);
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);
const FAILED: &str = "OpenCode text generation failed.";
const STREAM_LOST: &str = "The OpenCode event stream was lost.";

/// The model's reply to `prompt`, as it wrote it, with `images` as file parts.
pub(crate) async fn generate(
    shared: &Arc<SharedServer>,
    request: &Value,
    operation: &str,
    prompt: &str,
    images: &[Image],
) -> Result<String, String> {
    let selection = &request["modelSelection"];
    let variant = selection["options"].as_array().and_then(|options| {
        options
            .iter()
            .find(|option| option["id"] == "variant")
            .and_then(|option| option["value"].as_str())
    });
    let model = parse_model_ref(selection["model"].as_str().unwrap_or_default(), variant)
        .ok_or("OpenCode model selection must use the 'provider/model' format.")?;
    let lease = shared.borrow().await.map_err(|_| FAILED)?;
    let client = lease.server.client.clone();
    // Subscribed first: the stream is volatile, and the reply arrives on it.
    let reply = match client.open_event_stream().await {
        Ok(stream) => {
            // A server that is not ours may not see Ocean's attachment folder,
            // and OpenCode refuses a whole prompt that names a missing file.
            let body = json!({ "text": prompt });
            let images = if lease.server.external {
                Vec::new()
            } else {
                images.to_vec()
            };
            let session = json!({
                "title": format!("Ocean {operation}"),
                "location": { "directory": request["cwd"] },
                "model": model,
                // Free models refuse denied read and shell permissions, so
                // they are asked for and refused as they come.
                "permissions": [{ "action": "*", "resource": "*", "effect": "ask" }],
            });
            ask(&client, stream, &session, &body, images).await
        }
        Err(_) => Err(STREAM_LOST.to_string()),
    };
    lease.release().await;
    match reply {
        Ok(text) if text.is_empty() => Err("OpenCode returned empty output.".to_string()),
        reply => reply,
    }
}

async fn ask(
    client: &OpenCodeHttpClient,
    mut stream: OpenCodeEventStream,
    session: &Value,
    body: &Value,
    images: Vec<Image>,
) -> Result<String, String> {
    let mut session_path = None;
    let reply = tokio::time::timeout(GENERATION_TIMEOUT, async {
        let created = client
            .request_json("POST", "/api/session", &[], Some(session))
            .await
            .map_err(|_| FAILED)?;
        let session_id = created
            .as_ref()
            .and_then(|created| created["data"]["id"].as_str())
            .ok_or(FAILED)?
            .to_string();
        let path = format!("/api/session/{}", ids::encode(&session_id));
        session_path = Some(path.clone());
        post_prompt(client, &format!("{path}/prompt"), body, images, || false)
            .await
            .map_err(|_| FAILED)?;
        read(client, &mut stream, &session_id, &path).await
    })
    .await;
    let reply = match reply {
        Ok(reply) => reply,
        Err(_) => {
            if let Some(path) = &session_path {
                let route = format!("{path}/interrupt");
                let empty = json!({});
                let interrupt = client.request_json("POST", &route, &[], Some(&empty));
                let _ = tokio::time::timeout(CLEANUP_TIMEOUT, interrupt).await;
            }
            Err("OpenCode did not finish generating in time.".to_string())
        }
    };
    if let Some(path) = &session_path {
        let removed = client.request_json("DELETE", path, &[], None);
        if !matches!(
            tokio::time::timeout(CLEANUP_TIMEOUT, removed).await,
            Ok(Ok(_))
        ) {
            eprintln!("could not remove OpenCode's text generation session");
        }
    }
    reply
}

async fn read(
    client: &OpenCodeHttpClient,
    stream: &mut OpenCodeEventStream,
    session_id: &str,
    session_path: &str,
) -> Result<String, String> {
    let mut texts: Vec<(String, String)> = Vec::new();
    let joined = |texts: &[(String, String)]| {
        let texts: Vec<&str> = texts.iter().map(|(_, text)| text.as_str()).collect();
        texts.join("\n").trim().to_string()
    };
    loop {
        let event = match stream.next_event().await {
            Ok(Some(SseStreamEvent::Event(event))) => event,
            Ok(Some(SseStreamEvent::UnreadableExecutionEnded {
                execution_type,
                session_id: ended,
            })) if ended == session_id => {
                return if execution_type == "session.execution.succeeded" {
                    Ok(joined(&texts))
                } else {
                    Err(
                        "OpenCode ended the generation in a way this version cannot read."
                            .to_string(),
                    )
                };
            }
            Ok(Some(_)) => continue,
            Ok(None) | Err(_) => return Err(STREAM_LOST.to_string()),
        };
        let data = &event["data"];
        if data["sessionID"] != session_id {
            continue;
        }
        match event["type"].as_str().unwrap_or_default() {
            "session.text.ended" => {
                let key = format!("{}:{}", data["assistantMessageID"], data["ordinal"]);
                let text = data["text"].as_str().unwrap_or_default().to_string();
                match texts.iter_mut().find(|(held, _)| *held == key) {
                    Some(held) => held.1 = text,
                    None => texts.push((key, text)),
                }
            }
            "permission.asked" => {
                let id = data["id"].as_str().unwrap_or_default();
                let refused = client
                    .request_json(
                        "POST",
                        &format!("{session_path}/permission/{}/reply", ids::encode(id)),
                        &[],
                        Some(&json!({
                            "decision": "reject",
                            "message": "Tools are not available while generating text.",
                        })),
                    )
                    .await;
                if let Err(error) = refused {
                    eprintln!("could not refuse a tool while generating text: {error}");
                }
            }
            "session.execution.succeeded" => return Ok(joined(&texts)),
            "session.execution.failed" => return Err(failure(&data["error"])),
            "session.execution.interrupted" => {
                return Err("OpenCode stopped the generation.".to_string());
            }
            _ => {}
        }
    }
}

/// Why the provider failed, without its own words.
fn failure(error: &Value) -> String {
    let kind = error["type"].as_str().unwrap_or_default();
    let status = error["status"].as_u64();
    let limit = matches!(
        kind,
        "provider.rate-limit"
            | "provider.go-limit"
            | "provider.chatgpt-limit"
            | "provider.chatgpt-workspace-limit"
            | "provider.budget-limit"
            | "provider.model-budget-limit"
    );
    let detail = if kind == "provider.free-limit" {
        "OpenCode's free usage limit was reached. Connect a provider in OpenCode or switch models."
    } else if matches!(kind, "provider.auth" | "provider.go-access")
        || matches!(status, Some(401 | 403))
    {
        "The model provider rejected the credentials. Check the provider's sign-in or API key in OpenCode."
    } else if limit || status == Some(429) {
        "The model provider's usage or rate limit was reached. Try again later."
    } else if kind == "provider.no-route" {
        "The selected model is not available. Choose another model."
    } else if kind == "aborted" {
        "OpenCode stopped the generation."
    } else if let Some(status) = status {
        return format!("The model provider failed the request (HTTP {status}).");
    } else {
        "OpenCode could not generate the text."
    };
    detail.to_string()
}

/// The JSON object in a reply that may wrap it in prose or a fence, decoded
/// and holding what `schema` requires.
pub(crate) fn structured(reply: &str, schema: &str) -> Option<Value> {
    let value: Value = serde_json::from_str(json_object(reply)).ok()?;
    let schema: Value = serde_json::from_str(schema).ok()?;
    let fits = schema["required"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .all(|key| {
            let field = &value[key];
            match schema["properties"][key]["type"].as_str() {
                Some("string") => field.is_string(),
                Some("boolean") => field.is_boolean(),
                Some("array") => field.is_array(),
                Some("object") => field.is_object(),
                _ => !field.is_null(),
            }
        });
    (fits && value.is_object()).then_some(value)
}

/// Node's `extractJsonObject`: the first balanced object that decodes with
/// something in it, trying each brace in turn.
fn json_object(reply: &str) -> &str {
    let text = reply.trim();
    let Some(first) = text.find('{') else {
        return text;
    };
    let (mut object, mut empty) = (None, None);
    for (start, _) in text.match_indices('{') {
        let Some(end) = balanced_end(&text[start..]) else {
            continue;
        };
        let candidate = &text[start..start + end];
        match serde_json::from_str::<Value>(candidate) {
            Ok(Value::Object(fields)) if !fields.is_empty() => return candidate,
            Ok(Value::Object(_)) => empty = empty.or(Some(candidate)),
            _ => {}
        }
        object = object.or(Some(candidate));
    }
    empty.or(object).unwrap_or(&text[first..])
}

/// The length of the object `text` opens with, if it closes.
fn balanced_end(text: &str) -> Option<usize> {
    let (mut depth, mut in_string, mut escaping) = (0_usize, false, false);
    for (index, character) in text.char_indices() {
        if in_string {
            if escaping {
                escaping = false;
            } else if character == '\\' {
                escaping = true;
            } else if character == '"' {
                in_string = false;
            }
        } else if character == '"' {
            in_string = true;
        } else if character == '{' {
            depth += 1;
        } else if character == '}' {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return Some(index + 1);
            }
        }
    }
    None
}
