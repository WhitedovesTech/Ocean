//! The MCP servers the `agy` profile has of its own: which they are, and the
//! wait for them to load before the first prompt, as `AntigravityAcpSupport.ts`.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use serde_json::Value;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::Instant,
};

const PLUGIN_MANIFESTS: [&[&str]; 3] = [
    &[".antigravity-plugin", "plugin.json"],
    &[".gemini-plugin", "plugin.json"],
    &["plugin.json"],
];
const LOAD_LIMIT: Duration = Duration::from_secs(10);
/// Quick looks first, so fast servers do not wait out a steady tick.
const EARLY_POLLS_MS: [u64; 4] = [25, 50, 100, 125];
const STEADY_POLL_MS: u64 = 250;
const MAX_ANSWER: u64 = 1024 * 1024;

fn json_file(path: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()
}

fn enabled_names(config: &Path) -> Vec<String> {
    let Some(config) = json_file(config) else {
        return Vec::new();
    };
    config["mcpServers"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, server)| server.is_object() && server["disabled"] != true)
        .map(|(name, _)| name.clone())
        .collect()
}

/// `agy` skips a plugin without a manifest that parses, or a disabled one
/// unless `config.json` enables it.
fn plugin_loads(plugin: &Path, enabled: Option<bool>) -> bool {
    if enabled == Some(false) {
        return false;
    }
    PLUGIN_MANIFESTS
        .iter()
        .map(|segments| segments.iter().collect::<PathBuf>())
        .map(|manifest| plugin.join(manifest))
        .find(|manifest| manifest.is_file())
        .and_then(|manifest| json_file(&manifest))
        .is_some_and(|manifest| manifest["disabled"] != true || enabled == Some(true))
}

/// The names `agy` reports the profile's servers by; a plugin's carry its name.
pub fn profile_mcp_names(profile: &Path) -> Vec<String> {
    let config = profile.join("config");
    let mut names = enabled_names(&config.join("mcp_config.json"));
    let plugins = config.join("plugins");
    let mut found: Vec<String> = std::fs::read_dir(&plugins)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    found.sort();
    let preferences = json_file(&config.join("config.json")).unwrap_or_default();
    for plugin in found {
        let folder = plugins.join(&plugin);
        if plugin_loads(
            &folder,
            preferences["plugins"][&plugin]["enabled"].as_bool(),
        ) {
            names.extend(
                enabled_names(&folder.join("mcp_config.json"))
                    .into_iter()
                    .map(|name| format!("{plugin}_{name}")),
            );
        }
    }
    names
}

/// The port of the language server in this process, from its log.
fn language_server_port(log: &str) -> Option<u16> {
    log.lines().find_map(|line| {
        let (head, port) = line.split_once("] Language server listening on random port at ")?;
        let (_, source) = head.split_once(" server.go:")?;
        if !head.starts_with('I') || !source.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        port.strip_suffix(" for HTTP")?
            .parse()
            .ok()
            .filter(|port| *port > 0)
    })
}

/// The names of the servers the language server says have finished loading.
async fn settled_servers(port: u16) -> Option<Vec<String>> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.ok()?;
    // HTTP/1.0, so the answer is not sent in chunks.
    let request = format!(
        "POST /exa.language_server_pb.LanguageServerService/GetMcpServerStates HTTP/1.0\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nConnect-Protocol-Version: 1\r\nContent-Length: 2\r\n\r\n{{}}"
    );
    stream.write_all(request.as_bytes()).await.ok()?;
    let mut answer = Vec::new();
    stream
        .take(MAX_ANSWER)
        .read_to_end(&mut answer)
        .await
        .ok()?;
    let answer = String::from_utf8(answer).ok()?;
    let (head, body) = answer.split_once("\r\n\r\n")?;
    if !head.split_whitespace().nth(1)?.starts_with('2') {
        return None;
    }
    let states: Value = serde_json::from_str(body).ok()?;
    Some(
        states["states"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|state| {
                matches!(
                    state["status"].as_str(),
                    Some(
                        "MCP_SERVER_STATUS_READY"
                            | "MCP_SERVER_STATUS_ERROR"
                            | "MCP_SERVER_STATUS_DISABLED_BY_ADMIN"
                    )
                )
            })
            .filter_map(|state| state["spec"]["serverName"].as_str().map(String::from))
            .collect(),
    )
}

/// `agy` registers the profile's tools after the session is set up, so the first
/// prompt waits for them, at most ten seconds.
pub async fn wait_for_profile_mcp(profile: PathBuf, log: PathBuf) {
    let names = profile_mcp_names(&profile);
    if names.is_empty() {
        return;
    }
    let Some(port) = std::fs::read_to_string(log)
        .ok()
        .and_then(|log| language_server_port(&log))
    else {
        return;
    };
    let deadline = Instant::now() + LOAD_LIMIT;
    let mut polls = EARLY_POLLS_MS.into_iter();
    loop {
        // A language server that cannot be asked is not waited for.
        let Ok(Some(settled)) = tokio::time::timeout_at(deadline, settled_servers(port)).await
        else {
            return;
        };
        if names.iter().all(|name| settled.contains(name)) {
            return;
        }
        let pause = Duration::from_millis(polls.next().unwrap_or(STEADY_POLL_MS));
        if Instant::now() + pause >= deadline {
            return;
        }
        tokio::time::sleep(pause).await;
    }
}
