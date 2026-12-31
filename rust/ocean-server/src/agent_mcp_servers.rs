//! `tools.agentMcpServers`: the MCP servers agents load from their own config
//! files, so Settings can offer to add them, as Node's `AgentMcpServers.ts`
//! reads them. Read only: a provider's config is never written.
//!
//! An icon comes from the server's own address alone. Node also tries the
//! registrable domain's, which needs the public suffix list.

use std::{
    collections::HashMap,
    fmt,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex, PoisonError},
    time::{Duration, Instant},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value, json};

use crate::settings::{SettingsStore, strip_jsonc_comments_and_trailing_commas};

const MAX_ICON_BYTES: usize = 24 * 1024;
const MAX_REDIRECTS: usize = 2;
const LOOKUP: Duration = Duration::from_secs(4);
const FOUND_FOR: Duration = Duration::from_secs(6 * 60 * 60);
const MISSING_FOR: Duration = Duration::from_secs(10 * 60);

/// A value of a config file, its keys in the file's order: the order servers,
/// variables and left-out settings are listed in.
#[derive(Debug, Clone)]
enum Node {
    Table(Vec<(String, Node)>),
    List(Vec<Node>),
    Text(String),
    Flag(bool),
    Other,
}

impl Node {
    fn entries(&self) -> Option<&[(String, Node)]> {
        match self {
            Self::Table(entries) => Some(entries),
            _ => None,
        }
    }

    fn get(&self, key: &str) -> Option<&Node> {
        self.entries()?
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value)
    }

    fn text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            _ => None,
        }
    }

    fn items(&self) -> &[Node] {
        match self {
            Self::List(items) => items,
            _ => &[],
        }
    }
}

struct NodeVisitor;

impl<'de> Visitor<'de> for NodeVisitor {
    type Value = Node;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a config value")
    }

    fn visit_bool<E>(self, value: bool) -> Result<Node, E> {
        Ok(Node::Flag(value))
    }

    fn visit_str<E>(self, value: &str) -> Result<Node, E> {
        Ok(Node::Text(value.to_string()))
    }

    fn visit_i64<E>(self, _: i64) -> Result<Node, E> {
        Ok(Node::Other)
    }

    fn visit_u64<E>(self, _: u64) -> Result<Node, E> {
        Ok(Node::Other)
    }

    fn visit_f64<E>(self, _: f64) -> Result<Node, E> {
        Ok(Node::Other)
    }

    fn visit_unit<E>(self) -> Result<Node, E> {
        Ok(Node::Other)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Node, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element()? {
            items.push(item);
        }
        Ok(Node::List(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Node, A::Error> {
        let mut entries: Vec<(String, Node)> = Vec::new();
        let mut places: HashMap<String, usize> = HashMap::new();
        while let Some((key, value)) = map.next_entry::<String, Node>()? {
            // A key written twice keeps its place and takes the last value.
            match places.get(&key) {
                Some(place) => entries[*place].1 = value,
                None => {
                    places.insert(key.clone(), entries.len());
                    entries.push((key, value));
                }
            }
        }
        // TOML hands a date over as a table with one private key.
        Ok(Node::Table(entries))
    }
}

impl<'de> Deserialize<'de> for Node {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(NodeVisitor)
    }
}

fn json_file(text: &str) -> Option<Node> {
    serde_json::from_str(&strip_jsonc_comments_and_trailing_commas(text)).ok()
}

/// One server as one config file states it.
#[derive(Debug, Clone)]
struct Found {
    name: String,
    transport: Option<Value>,
    sse: bool,
    values_to_enter: Vec<String>,
    dropped: Vec<String>,
    disabled: bool,
    project: Option<String>,
}

/// Whether a value is only a reference, alone or after a scheme: a fallback or
/// other text beside it can hold the secret itself.
fn is_reference(value: &str) -> bool {
    let value = ["Bearer ", "Basic ", "Token "]
        .iter()
        .find_map(|scheme| value.strip_prefix(scheme))
        .unwrap_or(value);
    let Some(name) = value
        .strip_prefix("${")
        .and_then(|rest| rest.strip_suffix('}'))
    else {
        return false;
    };
    let name = name.strip_prefix("env:").unwrap_or(name);
    name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

struct Variable {
    name: String,
    value: String,
    sensitive: bool,
}

impl Variable {
    fn json(&self) -> Value {
        json!({ "name": self.name, "value": self.value, "sensitive": self.sensitive })
    }
}

/// Written values stay behind for the person to enter again; a plain reference
/// or an empty one comes along.
fn variables(table: Option<&Node>, to_enter: &mut Vec<String>, header: bool) -> Vec<Variable> {
    let mut seen = Vec::new();
    let mut found = Vec::new();
    for (name, value) in table.and_then(Node::entries).unwrap_or_default() {
        let name = name.trim();
        let Some(value) = value.text() else { continue };
        let key = if header {
            name.to_lowercase()
        } else {
            name.to_string()
        };
        if name.is_empty() || seen.contains(&key) {
            continue;
        }
        seen.push(key);
        let keep = value.is_empty() || is_reference(value);
        if !keep {
            to_enter.push(if header {
                format!("{name} header")
            } else {
                name.to_string()
            });
        }
        found.push(Variable {
            name: name.to_string(),
            value: if keep {
                value.to_string()
            } else {
                String::new()
            },
            sensitive: !keep,
        });
    }
    found
}

fn arguments(entry: &Node) -> Vec<&str> {
    entry
        .get("args")
        .map(Node::items)
        .unwrap_or_default()
        .iter()
        .filter_map(Node::text)
        .collect()
}

/// `McpServerTransport` needs a command or an address that is not blank.
fn stdio(command: &str, args: Vec<&str>, env: &[Variable]) -> Option<Value> {
    let command = command.trim();
    (!command.is_empty()).then(|| {
        json!({
            "type": "stdio",
            "command": command,
            "args": args,
            "env": env.iter().map(Variable::json).collect::<Vec<_>>(),
        })
    })
}

fn http(url: &str, headers: &[Variable]) -> Option<Value> {
    let url = url.trim();
    (!url.is_empty()).then(|| {
        json!({
            "type": "http",
            "url": url,
            "headers": headers.iter().map(Variable::json).collect::<Vec<_>>(),
        })
    })
}

/// The `mcpServers` shape Claude, Cursor, Kiro, Antigravity and fx share.
const JSON_KEYS: [&str; 10] = [
    "type",
    "command",
    "args",
    "env",
    "url",
    "serverUrl",
    "httpUrl",
    "headers",
    "disabled",
    "enabled",
];

fn left_out(entry: &Node, known: &[&str]) -> Vec<String> {
    entry
        .entries()
        .unwrap_or_default()
        .iter()
        .filter(|(key, _)| !known.contains(&key.as_str()))
        .map(|(key, _)| key.clone())
        .collect()
}

fn json_entry(name: &str, entry: &Node, project: Option<&str>) -> Option<Found> {
    entry.entries()?;
    // As in a pasted entry: `enabled` wins over `disabled` when both are set.
    let disabled = match entry.get("enabled") {
        Some(enabled) => matches!(enabled, Node::Flag(false)),
        None => matches!(entry.get("disabled"), Some(Node::Flag(true))),
    };
    let mut found = Found {
        name: name.to_string(),
        transport: None,
        sse: false,
        values_to_enter: Vec::new(),
        dropped: left_out(entry, &JSON_KEYS),
        disabled,
        project: project.map(String::from),
    };
    if let Some(command) = entry.get("command").and_then(Node::text) {
        let env = variables(entry.get("env"), &mut found.values_to_enter, false);
        found.transport = Some(stdio(command, arguments(entry), &env)?);
        return Some(found);
    }
    let url = ["url", "serverUrl", "httpUrl"]
        .iter()
        .find_map(|key| entry.get(key).and_then(Node::text))?;
    match entry.get("type").and_then(Node::text) {
        Some("sse") => {
            found.sse = true;
            return Some(found);
        }
        // Claude's WebSocket servers are not HTTP ones.
        Some("ws") => return None,
        _ => {}
    }
    let headers = variables(entry.get("headers"), &mut found.values_to_enter, true);
    found.transport = Some(http(url, &headers)?);
    Some(found)
}

fn json_servers(servers: Option<&Node>, project: Option<&str>) -> Vec<Found> {
    servers
        .and_then(Node::entries)
        .unwrap_or_default()
        .iter()
        .filter_map(|(name, entry)| json_entry(name, entry, project))
        .collect()
}

fn mcp_servers_json(text: &str) -> Vec<Found> {
    json_servers(
        json_file(text)
            .as_ref()
            .and_then(|file| file.get("mcpServers")),
        None,
    )
}

/// Claude's `.claude.json`: the person's servers, then each project's.
fn claude_json(text: &str) -> Vec<Found> {
    let Some(file) = json_file(text) else {
        return Vec::new();
    };
    let mut found = json_servers(file.get("mcpServers"), None);
    for (folder, project) in file
        .get("projects")
        .and_then(Node::entries)
        .unwrap_or_default()
    {
        found.extend(json_servers(project.get("mcpServers"), Some(folder)));
    }
    found
}

const CODEX_KEYS: [&str; 9] = [
    "command",
    "args",
    "env",
    "env_vars",
    "url",
    "bearer_token_env_var",
    "http_headers",
    "env_http_headers",
    "enabled",
];

fn referenced(name: &str, value: String) -> Variable {
    Variable {
        name: name.to_string(),
        value,
        sensitive: false,
    }
}

/// The first entry of each name: a value written out beats one passed through.
fn first_named(variables: Vec<Variable>, fold_case: bool) -> Vec<Variable> {
    let mut seen = Vec::new();
    variables
        .into_iter()
        .filter(|variable| {
            let key = if fold_case {
                variable.name.to_lowercase()
            } else {
                variable.name.clone()
            };
            let new = !seen.contains(&key);
            seen.push(key);
            new
        })
        .collect()
}

fn codex_entry(name: &str, entry: &Node) -> Option<Found> {
    entry.entries()?;
    let mut found = Found {
        name: name.to_string(),
        transport: None,
        sse: false,
        values_to_enter: Vec::new(),
        dropped: left_out(entry, &CODEX_KEYS),
        disabled: matches!(entry.get("enabled"), Some(Node::Flag(false))),
        project: None,
    };
    if let Some(command) = entry.get("command").and_then(Node::text) {
        let mut env = variables(entry.get("env"), &mut found.values_to_enter, false);
        // Names Codex passes on from its own environment; an empty default keeps
        // Ocean from leaving the server out over one that is unset.
        for item in entry.get("env_vars").map(Node::items).unwrap_or_default() {
            let variable = item
                .text()
                .or_else(|| item.get("name").and_then(Node::text))
                .map(str::trim);
            if let Some(variable) = variable.filter(|variable| !variable.is_empty()) {
                env.push(referenced(variable, format!("${{{variable}:-}}")));
            }
        }
        let env = first_named(env, false);
        found.transport = Some(stdio(command, arguments(entry), &env)?);
        return Some(found);
    }
    let url = entry.get("url").and_then(Node::text)?;
    let mut headers = variables(entry.get("http_headers"), &mut found.values_to_enter, true);
    let bearer = entry
        .get("bearer_token_env_var")
        .and_then(Node::text)
        .map(str::trim)
        .filter(|name| !name.is_empty());
    if let Some(bearer) = bearer {
        headers.push(referenced("Authorization", format!("Bearer ${{{bearer}}}")));
    }
    let from_environment = entry.get("env_http_headers").and_then(Node::entries);
    for (header, variable) in from_environment.unwrap_or_default() {
        let header = header.trim();
        let reference = variable
            .text()
            .map(str::trim)
            .filter(|name| !name.is_empty());
        if let Some(reference) = reference.filter(|_| !header.is_empty()) {
            headers.push(referenced(header, format!("${{{reference}:-}}")));
        }
    }
    let headers = first_named(headers, true);
    found.transport = Some(http(url, &headers)?);
    Some(found)
}

/// Codex's `config.toml` `[mcp_servers.<name>]` tables.
fn codex_toml(text: &str) -> Vec<Found> {
    let Ok(file) = toml::from_str::<Node>(text) else {
        return Vec::new();
    };
    file.get("mcp_servers")
        .and_then(Node::entries)
        .unwrap_or_default()
        .iter()
        .filter_map(|(name, entry)| codex_entry(name, entry))
        .collect()
}

struct ConfigFile {
    agent: &'static str,
    driver: &'static str,
    path: PathBuf,
    parse: fn(&str) -> Vec<Found>,
}

/// `path.join`, which also writes a path's separators one way.
fn joined(base: &str, parts: &[&str]) -> PathBuf {
    let mut path = PathBuf::from(base);
    for part in parts {
        path.push(part);
    }
    path.components().collect()
}

fn expanded(path: &str, home: &str) -> String {
    ocean_providers::live::env::expand_home(path, home)
}

fn absolute(path: &str) -> PathBuf {
    std::path::absolute(path)
        .map(|path| path.components().collect())
        .unwrap_or_else(|_| PathBuf::from(path))
}

/// The instances Node's registry runs: Settings' own, the two that exist
/// without being written, and those a project switches on. `order` is the
/// file's, which the settings held in memory do not keep.
fn instances(settings: &Value, order: &[String]) -> Vec<Value> {
    let mut all: Map<String, Value> = settings["providerInstances"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    for driver in ["codex", "claudeAgent"] {
        all.entry(driver)
            .or_insert_with(|| json!({ "driver": driver }));
    }
    let overrides = settings["projectSettingsOverrides"].as_object();
    for project in overrides.into_iter().flatten().map(|(_, project)| project) {
        let switched = project["providerInstances"].as_object();
        for (id, choice) in switched.into_iter().flatten() {
            if choice["enabled"] == true
                && let Some(instance) = all.get_mut(id)
                && !enabled(instance)
            {
                instance["enabled"] = json!(true);
                if instance["config"]["enabled"] == false {
                    instance["config"]["enabled"] = json!(true);
                }
            }
        }
    }
    let mut all: Vec<(String, Value)> = all.into_iter().collect();
    // Written ones as written, then the two defaults, Codex first.
    all.sort_by_key(|(id, _)| {
        let written = order.iter().position(|written| written == id);
        written.unwrap_or(order.len() + usize::from(id != "codex"))
    });
    all.into_iter().map(|(_, instance)| instance).collect()
}

/// The instance ids as `settings.json` lists them.
fn written_order(file: &Path) -> Vec<String> {
    std::fs::read_to_string(file)
        .ok()
        .and_then(|text| json_file(&text))
        .as_ref()
        .and_then(|file| file.get("providerInstances"))
        .and_then(Node::entries)
        .unwrap_or_default()
        .iter()
        .map(|(id, _)| id.clone())
        .collect()
}

fn enabled(instance: &Value) -> bool {
    instance["enabled"] != false && instance["config"]["enabled"] != false
}

fn config_files(settings: &Value, order: &[String]) -> Vec<ConfigFile> {
    let environment: HashMap<String, String> = std::env::vars().collect();
    let variable = |name: &str| {
        environment
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.trim().to_string())
            .unwrap_or_default()
    };
    let home = variable(if cfg!(windows) { "USERPROFILE" } else { "HOME" });
    let instances = instances(settings, order);
    // An instance's own environment can move its home.
    let own = |instance: &Value, name: &str| {
        let set = instance["environment"]
            .as_array()
            .into_iter()
            .flatten()
            .rfind(|entry| entry["name"] == name)
            .and_then(|entry| entry["value"].as_str());
        set.map_or_else(
            || variable(name),
            |value| expanded(value, &home).trim().to_string(),
        )
    };
    let of = |driver: &'static str| {
        instances
            .iter()
            .filter(move |instance| instance["driver"] == driver && enabled(instance))
    };
    let text = |instance: &Value, name: &str| {
        instance["config"][name]
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_string()
    };
    let mut claude = Vec::new();
    for instance in of("claudeAgent") {
        let set_home = text(instance, "homePath");
        let folder = own(instance, "CLAUDE_CONFIG_DIR");
        // Without CLAUDE_CONFIG_DIR, `.claude.json` sits in the home folder.
        let folder = if !set_home.is_empty() {
            absolute(&expanded(&set_home, &home))
        } else if !folder.is_empty() {
            absolute(&folder)
        } else {
            PathBuf::from(&home)
        };
        claude.push(joined(&folder.to_string_lossy(), &[".claude.json"]));
    }
    let mut codex = Vec::new();
    for instance in of("codex") {
        let mut shared = text(instance, "homePath");
        let moved = own(instance, "CODEX_HOME");
        // Managed Codex keeps its shared home and sets CODEX_HOME itself.
        if instance["config"]["setupMode"] != "managed" && shared.is_empty() && !moved.is_empty() {
            shared = moved;
        }
        let shared = if shared.is_empty() {
            joined(&home, &[".codex"])
        } else {
            absolute(&expanded(&shared, &home))
        };
        codex.push(joined(&shared.to_string_lossy(), &["config.toml"]));
    }
    let unique = |files: Vec<PathBuf>| {
        let mut seen = Vec::new();
        for file in files {
            if !seen.contains(&file) {
                seen.push(file);
            }
        }
        seen
    };
    let fx = variable("FX_HOME");
    let fx = if fx.is_empty() {
        joined(&home, &[".fx"])
    } else {
        PathBuf::from(fx)
    };
    let file = |agent, driver, path, parse| ConfigFile {
        agent,
        driver,
        path,
        parse,
    };
    let mut files: Vec<ConfigFile> = unique(claude)
        .into_iter()
        .map(|path| file("Claude", "claudeAgent", path, claude_json as fn(&str) -> _))
        .collect();
    files.extend(
        unique(codex)
            .into_iter()
            .map(|path| file("Codex", "codex", path, codex_toml)),
    );
    files.extend([
        file(
            "Grok Build",
            "cursor",
            joined(&home, &[".cursor", "mcp.json"]),
            mcp_servers_json,
        ),
        file(
            "Kiro",
            "kiro",
            joined(&home, &[".kiro", "settings", "mcp.json"]),
            mcp_servers_json,
        ),
        file(
            "Antigravity",
            "antigravity",
            joined(&home, &[".gemini", "antigravity", "mcp_config.json"]),
            mcp_servers_json,
        ),
        file(
            "fx",
            "fx",
            joined(&fx.to_string_lossy(), &["mcp.json"]),
            mcp_servers_json,
        ),
    ]);
    files
}

/// Two files name the same server when everything Ocean would save matches.
fn same_server(found: &Found) -> String {
    match &found.transport {
        Some(transport) => format!("{}\n{transport}", json!(found.name)),
        None => format!("{}\n{}", json!(found.name), found.sse),
    }
}

/// Every server the files name, one found in several listed once.
fn read(files: &[ConfigFile], home: &str) -> Vec<Value> {
    // Node's own test, which with Windows separators shortens the home alone.
    let tilde = |file: &str| {
        if file == home || file.starts_with(&format!("{home}/")) {
            format!("~{}", &file[home.len()..])
        } else {
            file.to_string()
        }
    };
    let mut merged: Vec<(String, Found, Vec<Value>)> = Vec::new();
    for config in files {
        let Ok(bytes) = std::fs::read(&config.path) else {
            continue;
        };
        let text = String::from_utf8_lossy(&bytes);
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
        for found in (config.parse)(text) {
            let mut source = json!({
                "agent": config.agent,
                "driver": config.driver,
                "file": tilde(&config.path.to_string_lossy()),
            });
            if let Some(project) = &found.project {
                source["project"] = json!(tilde(project));
            }
            if found.disabled {
                source["disabled"] = json!(true);
            }
            let key = same_server(&found);
            match merged.iter_mut().find(|(other, _, _)| *other == key) {
                Some((_, first, sources)) => {
                    sources.push(source);
                    // Every file's left-out settings are named.
                    for setting in found.dropped {
                        if !first.dropped.contains(&setting) {
                            first.dropped.push(setting);
                        }
                    }
                }
                None => merged.push((key, found, vec![source])),
            }
        }
    }
    merged
        .into_iter()
        .map(|(_, found, sources)| {
            let mut server = json!({
                "name": found.name,
                "valuesToEnter": found.values_to_enter,
                "dropped": found.dropped,
                "sources": sources,
            });
            if let Some(transport) = found.transport {
                server["transport"] = transport;
            }
            if found.sse {
                server["unsupported"] = json!("sse");
            }
            server
        })
        .collect()
}

/// An image at the address as a data URL; anything else, or too large, is none.
async fn image(client: &reqwest::Client, address: &url::Url) -> Option<String> {
    let mut url = address.clone();
    for _ in 0..=MAX_REDIRECTS {
        let mut response = client.get(url.clone()).send().await.ok()?;
        let status = response.status().as_u16();
        let header = |name: &str| {
            response
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
        };
        if (300..400).contains(&status)
            && let Some(location) = header("location")
        {
            let next = url.join(location).ok()?;
            // Another site's name can resolve to a private address.
            if next.origin() != url.origin() {
                return None;
            }
            url = next;
            continue;
        }
        let kind = header("content-type")
            .and_then(|value| value.split(';').next())
            .unwrap_or_default()
            .trim()
            .to_lowercase();
        let untyped_icon =
            url.path().ends_with(".ico") && (kind.is_empty() || kind == "application/octet-stream");
        if status != 200 || !(kind.starts_with("image/") || untyped_icon) {
            return None;
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.ok()? {
            if bytes.len() + chunk.len() > MAX_ICON_BYTES {
                return None;
            }
            bytes.extend_from_slice(&chunk);
        }
        let kind = if kind.starts_with("image/") {
            kind
        } else {
            "image/x-icon".to_string()
        };
        return (!bytes.is_empty())
            .then(|| format!("data:{kind};base64,{}", STANDARD.encode(bytes)));
    }
    None
}

/// Each favicon address's last answer, and when it came.
type Icons = HashMap<String, (Instant, Option<String>)>;

/// The server's favicon, remembered for a while either way.
async fn icon(address: &str) -> Option<String> {
    static FOUND: LazyLock<Mutex<Icons>> = LazyLock::new(Mutex::default);
    let mut url = url::Url::parse(address).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    url.set_path("/favicon.ico");
    url.set_query(None);
    url.set_fragment(None);
    let _ = url.set_username("");
    let _ = url.set_password(None);
    let key = url.to_string();
    let held = FOUND
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&key)
        .cloned();
    if let Some((at, icon)) = held
        && at.elapsed()
            < if icon.is_some() {
                FOUND_FOR
            } else {
                MISSING_FOR
            }
    {
        return icon;
    }
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .ok()?;
    let icon = tokio::time::timeout(LOOKUP, image(&client, &url))
        .await
        .ok()
        .flatten();
    FOUND
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(key, (Instant::now(), icon.clone()));
    icon
}

/// The reply to `tools.agentMcpServers`.
pub(crate) async fn list(settings: SettingsStore) -> Value {
    let state_dir = settings.state_dir().unwrap_or_default();
    let mut servers = tokio::task::spawn_blocking(move || {
        let settings =
            crate::settings_secrets::materialize(&state_dir, &settings.snapshot().settings);
        let home =
            std::env::var(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).unwrap_or_default();
        let order = written_order(&state_dir.join("settings.json"));
        read(&config_files(&settings, &order), &home)
    })
    .await
    .unwrap_or_default();
    for server in &mut servers {
        if server["transport"]["type"] != "http" {
            continue;
        }
        let address = server["transport"]["url"].as_str().unwrap_or_default();
        if let Some(found) = icon(address).await {
            server["icon"] = json!(found);
        }
    }
    json!({ "servers": servers })
}
