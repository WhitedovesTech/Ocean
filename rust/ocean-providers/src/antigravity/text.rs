//! A JSON reply from `agy` outside any chat, as Node's
//! `AntigravityTextGeneration.ts`: a session of its own in an empty folder,
//! with every tool and question refused.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};

use super::AntigravityFlavor;
use crate::{
    acp::{
        AcpFlavor, JsonRpcConnection, JsonRpcInbound,
        runtime::{Launch, connect},
        session_config::is_acp_thought_level_option,
    },
    live::{Hooks, ProviderConfig, antigravity_launch, env::with_vendor_cli_path},
};

const TIMEOUT: Duration = Duration::from_secs(180);
const SETUP_TIMEOUT: Duration = Duration::from_secs(90);
const MAX_OUTPUT_CHARS: usize = 128_000;
const MAX_CONFIGURATION_BYTES: u64 = 64_000;
const REFUSED: &str = "Tools and user input are disabled for text generation.";

/// Profiles with global hooks or MCP servers cannot be kept from acting.
fn available(profile: &Path) -> bool {
    ["hooks.json", "mcp_config.json"].into_iter().all(|name| {
        let path = profile.join("config").join(name);
        let Ok(info) = std::fs::metadata(&path) else {
            return true;
        };
        if !info.is_file() || info.len() > MAX_CONFIGURATION_BYTES {
            return false;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            return false;
        };
        // CLI 1.5.8 writes an empty mcp_config.json before any server exists.
        if text.trim().is_empty() {
            return true;
        }
        let key = if name == "hooks.json" {
            "hooks"
        } else {
            "mcpServers"
        };
        serde_json::from_str::<Value>(&text).is_ok_and(|configuration| {
            let listed = configuration.get(key).unwrap_or(&configuration);
            listed.as_object().is_some_and(serde_json::Map::is_empty)
        })
    })
}

/// Whether the folder holds only the empty skill folders ACP creates.
fn only_runtime_folders(root: &Path) -> bool {
    let allowed = [".agents", ".agents/skills", ".gemini", ".gemini/skills"].map(|p| root.join(p));
    let mut folders = vec![root.to_path_buf()];
    while let Some(folder) = folders.pop() {
        let Ok(entries) = std::fs::read_dir(folder) else {
            return false;
        };
        for entry in entries {
            let Ok(entry) = entry else { return false };
            let path = entry.path();
            let plain = entry.file_type().is_ok_and(|kind| kind.is_dir());
            if !plain || !allowed.contains(&path) {
                return false;
            }
            folders.push(path);
        }
    }
    true
}

#[derive(Default)]
struct Received {
    session_id: Option<String>,
    output: String,
}

struct Listener {
    conn: Arc<JsonRpcConnection>,
    received: Arc<Mutex<Received>>,
    refused: watch::Sender<Option<&'static str>>,
}

impl Listener {
    fn refuse(&self, reason: &'static str) {
        self.refused
            .send_if_modified(|current| current.replace(reason).is_none());
    }

    async fn run(self, mut inbound: mpsc::Receiver<JsonRpcInbound>) {
        while let Some(message) = inbound.recv().await {
            match message {
                JsonRpcInbound::Reply(reply) => reply.pass_on(),
                JsonRpcInbound::Notification { method, params } if method == "session/update" => {
                    self.update(&params);
                }
                JsonRpcInbound::Request(request) => {
                    let answer = match request.method.as_str() {
                        "session/request_permission" => {
                            self.refuse(
                                "Antigravity text generation requested a tool permission or user input.",
                            );
                            Some(json!({ "outcome": { "outcome": "cancelled" } }))
                        }
                        "elicitation/create" => {
                            self.refuse("Antigravity text generation requested user input.");
                            Some(json!({ "action": "decline" }))
                        }
                        _ => {
                            self.refuse(
                                "Antigravity text generation requested a tool or user input.",
                            );
                            None
                        }
                    };
                    let _ = match answer {
                        Some(answer) => self.conn.respond(request.id, answer).await,
                        None => {
                            self.conn
                                .respond_error(request.id, -32601, REFUSED, None)
                                .await
                        }
                    };
                }
                _ => {}
            }
        }
    }

    fn update(&self, params: &Value) {
        let update = &params["update"];
        let kind = update["sessionUpdate"].as_str().unwrap_or_default();
        if kind == "tool_call" || kind == "tool_call_update" {
            return self.refuse("Antigravity attempted tool work during text generation.");
        }
        if kind != "agent_message_chunk" || update["content"]["type"] != "text" {
            return;
        }
        let Ok(mut received) = self.received.lock() else {
            return;
        };
        if received.session_id.as_deref() != params["sessionId"].as_str() {
            return;
        }
        let text = update["content"]["text"].as_str().unwrap_or_default();
        if received.output.len() + text.len() > MAX_OUTPUT_CHARS {
            drop(received);
            return self.refuse("Antigravity text generation exceeded the output limit.");
        }
        received.output.push_str(text);
    }
}

/// The first JSON object in a reply that may wrap it in prose or a fence.
fn json_object(reply: &str) -> Option<Value> {
    let mut empty = None;
    for (start, _) in reply.match_indices('{') {
        let mut values = serde_json::Deserializer::from_str(&reply[start..]).into_iter::<Value>();
        if let Some(Ok(value)) = values.next()
            && let Some(object) = value.as_object()
        {
            if !object.is_empty() {
                return Some(value);
            }
            empty.get_or_insert(value);
        }
    }
    empty
}

fn values(option: &Value) -> Vec<&str> {
    option["options"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|entry| match entry["options"].as_array() {
            Some(group) => group.iter().filter_map(|c| c["value"].as_str()).collect(),
            None => entry["value"].as_str().into_iter().collect::<Vec<_>>(),
        })
        .collect()
}

/// The reply to `prompt` from the model `request.modelSelection` names.
pub async fn reply(
    config: &ProviderConfig,
    request: &Value,
    prompt: &str,
) -> Result<Value, String> {
    let (launched, profile) = antigravity_launch(config.clone())
        .await
        .map_err(|error| error.to_string())?;
    if !available(&profile) {
        return Err("Antigravity text generation is unavailable for profiles with global hooks or MCP configuration. Select another system model.".into());
    }
    let folder = std::env::temp_dir().join(format!(
        "ocean-antigravity-text-{}",
        crate::live::random_uuid()
    ));
    std::fs::create_dir_all(&folder).map_err(|error| error.to_string())?;
    let session = Mutex::new(None);
    let outcome = tokio::time::timeout(
        TIMEOUT,
        ask(&launched, &profile, &folder, request, prompt, &session),
    )
    .await
    .unwrap_or_else(|_| Err("Antigravity text generation timed out.".into()));
    let session = session.into_inner().ok().flatten();
    let wrote = !only_runtime_folders(&folder);
    if let Some(session) = session {
        super::session_files::remove(&profile, &session, &folder);
    }
    if let Err(error) = std::fs::remove_dir_all(&folder) {
        eprintln!("removing generated text's temporary files failed: {error}");
    }
    let reply = outcome?;
    if wrote {
        return Err("Antigravity wrote files during text generation.".into());
    }
    if reply.is_empty() {
        return Err("Antigravity returned empty text generation output.".into());
    }
    json_object(&reply).ok_or_else(|| "Antigravity returned invalid structured output.".into())
}

async fn ask(
    config: &ProviderConfig,
    profile: &Path,
    folder: &Path,
    request: &Value,
    prompt: &str,
    opened: &Mutex<Option<String>>,
) -> Result<String, String> {
    let mut flavor = AntigravityFlavor::default();
    flavor.auth_method = super::profile::Auth::of(config).method;
    flavor.profile_dir = Some(profile.to_path_buf());
    let flavor: Arc<dyn AcpFlavor> = Arc::new(flavor);
    let environment = with_vendor_cli_path(config.host_environment.clone());
    let launch = Launch {
        program: config.binary_path.clone(),
        args: flavor.launch_args(&environment),
        environment,
        cwd: Some(PathBuf::from(folder)),
        client_version: config.client_version.clone(),
    };
    let failed = |error: crate::live::LiveError| error.to_string();
    let (conn, inbound, initialize) = connect(&launch, &Hooks::default(), &flavor)
        .await
        .map_err(failed)?;
    let received = Arc::new(Mutex::new(Received::default()));
    let (refused, mut refusal) = watch::channel(None);
    let listener = Listener {
        conn: Arc::clone(&conn),
        received: Arc::clone(&received),
        refused,
    };
    let listening = tokio::spawn(listener.run(inbound));
    let exchange = async {
        let mut params = json!({ "cwd": folder.to_string_lossy(), "mcpServers": [] });
        if let Some(meta) = flavor.session_meta(&initialize) {
            params["_meta"] = meta;
        }
        let setup = conn
            .request("session/new", params, SETUP_TIMEOUT)
            .await
            .map_err(failed)?;
        let session_id = setup["sessionId"]
            .as_str()
            .filter(|id| super::session_files::is_native_session_id(id))
            .ok_or("Antigravity returned an invalid text helper session ID.")?
            .to_string();
        if let Ok(mut slot) = opened.lock() {
            *slot = Some(session_id.clone());
        }
        if let Ok(mut received) = received.lock() {
            received.session_id = Some(session_id.clone());
        }
        let mut options = setup["configOptions"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let choose = async |options: &mut Vec<Value>, id: &str, value: &str| {
            let response = conn
                .request(
                    "session/set_config_option",
                    json!({ "sessionId": session_id, "configId": id, "value": value }),
                    SETUP_TIMEOUT,
                )
                .await?;
            if let Some(updated) = response["configOptions"].as_array() {
                *options = updated.clone();
            }
            Ok::<_, crate::live::LiveError>(())
        };
        let find =
            |options: &[Value], id: &str| options.iter().find(|option| option["id"] == id).cloned();
        // Plain `default` mode: Ocean refuses whatever it asks about.
        let mode = options
            .iter()
            .find(|option| option["category"] == "mode" && option["type"] == "select")
            .cloned();
        if let Some(mode) = mode {
            if mode["currentValue"] != "default" && values(&mode).contains(&"default") {
                let id = mode["id"].as_str().unwrap_or("mode").to_string();
                choose(&mut options, &id, "default").await.map_err(failed)?;
            }
        } else if setup["modes"]["currentModeId"]
            .as_str()
            .is_some_and(|current| current != "default")
        {
            conn.request(
                "session/set_mode",
                json!({ "sessionId": session_id, "modeId": "default" }),
                SETUP_TIMEOUT,
            )
            .await
            .map_err(failed)?;
        }
        let wanted = request["modelSelection"]["model"]
            .as_str()
            .unwrap_or_default();
        if !wanted.is_empty()
            && wanted != "default"
            && let Some(option) = find(&options, "model")
        {
            if !values(&option).contains(&wanted) {
                return Err(format!(
                    "Antigravity model '{wanted}' is unavailable for this Google account. Select an available model."
                ));
            }
            choose(&mut options, "model", wanted)
                .await
                .map_err(|_| "Could not select the Antigravity model for text generation.")?;
        }
        // A saved thinking level the model no longer takes is left alone.
        let saved = request["modelSelection"]["options"].as_array();
        let thinking = options
            .iter()
            .find(|o| is_acp_thought_level_option(o))
            .cloned();
        if let (Some(saved), Some(thinking)) = (saved, thinking)
            && let Some(id) = thinking["id"].as_str()
            && let Some(value) = saved
                .iter()
                .find(|option| option["id"] == id)
                .and_then(|option| option["value"].as_str())
            && thinking["currentValue"] != value
            && values(&thinking).contains(&value)
            && let Err(error) = choose(&mut options, id, value).await
            && !matches!(error, crate::live::LiveError::Refused { code: -32602, .. })
        {
            return Err(error.to_string());
        }
        let text = [
            "Use only the input below. Do not use tools, read or write files, run commands, or ask questions.",
            "Return only the requested JSON object.",
            "",
            prompt,
        ]
        .join("\n");
        let answer = conn
            .send(
                "session/prompt",
                json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": text }] }),
            )
            .await
            .map_err(failed)?;
        let result = answer
            .await
            .map_err(|_| "Antigravity text generation failed.")?
            .map_err(failed)?;
        if result["stopReason"] == "cancelled" {
            return Err("Antigravity text generation was cancelled.".to_string());
        }
        Ok(received
            .lock()
            .map(|received| received.output.trim().to_string())
            .unwrap_or_default())
    };
    let outcome = tokio::select! {
        biased;
        reason = refusal.wait_for(Option::is_some) => Err(reason
            .ok()
            .and_then(|reason| *reason)
            .unwrap_or("Antigravity text generation failed.")
            .to_string()),
        outcome = exchange => outcome,
    };
    conn.close().await;
    listening.abort();
    // A tool asked for in the last messages still counts.
    match *refusal.borrow() {
        Some(reason) => Err(reason.to_string()),
        None => outcome,
    }
}
