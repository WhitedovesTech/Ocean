//! Secrets named by settings: `settingsSecrets.ts`, `mcpServerSecrets.ts` and
//! the persisting part of `serverSettings.ts`. A secret never stays in
//! `settings.json`; it moves to the secret store and leaves a marker.

use std::{collections::HashMap, io, path::Path};

use serde_json::{Map, Value, json};
use url::Url;

use crate::{
    secret_store,
    settings::{SECRET_REDACTED, redact_url},
    settings_write::PatchError,
};

type Object = Map<String, Value>;

/// The secret fields of each provider's configuration.
const PROVIDER_FIELDS: &[(&str, &[&str])] = &[
    ("antigravity", &["apiKey"]),
    ("opencode", &["serverPassword"]),
];
const HOST_FIELDS: &[(&str, &[&str])] = &[
    ("github", &["tokens", "signIns"]),
    ("gitcafe", &["token"]),
    ("tanstack-source", &["tokens", "signIns"]),
    ("bitbucket", &["accessToken", "apiToken"]),
];
const VOICE_FIELDS: &[&str] = &["openai", "xai", "openrouter", "elevenlabs", "gemini"];

/// `Buffer.toString("base64url")`.
fn encode(value: &str) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut text = String::new();
    for chunk in value.as_bytes().chunks(3) {
        let bits = chunk.iter().enumerate().fold(0u32, |bits, (at, byte)| {
            bits | u32::from(*byte) << (16 - 8 * at)
        });
        for at in 0..=chunk.len() {
            text.push(char::from(ALPHABET[(bits >> (18 - 6 * at)) as usize & 63]));
        }
    }
    text
}

fn is_reference(value: &Value) -> bool {
    value["provider"].is_string() && value["reference"].is_string()
}

/// Node writes a map by host back with its references first and each host
/// trimmed and lowercased.
fn normalize_hosts(by_host: &mut Object) {
    let (references, values): (Vec<_>, Vec<_>) = std::mem::take(by_host)
        .into_iter()
        .filter(|(_, value)| value.is_string() || is_reference(value))
        .partition(|(_, value)| is_reference(value));
    by_host.extend(
        references
            .into_iter()
            .chain(values)
            .map(|(host, value)| (host.trim().to_lowercase(), value)),
    );
}

/// Visits every value a secret field holds, literal or reference, with the
/// name of its slot.
fn field_values(settings: &mut Object, visit: &mut dyn FnMut(&str, &mut Value)) {
    fn fields(
        holder: Option<&mut Value>,
        names: &[&str],
        name: &dyn Fn(&str, Option<&str>) -> String,
        visit: &mut dyn FnMut(&str, &mut Value),
    ) {
        let Some(Value::Object(holder)) = holder else {
            return;
        };
        for field in names {
            match holder.get_mut(*field) {
                Some(Value::Object(by_host)) if !by_host.contains_key("provider") => {
                    for (host, value) in by_host.iter_mut() {
                        visit(&name(field, Some(&host.trim().to_lowercase())), value);
                    }
                    normalize_hosts(by_host);
                }
                Some(value) if value.is_string() || is_reference(value) => {
                    visit(&name(field, None), value);
                }
                _ => {}
            }
        }
    }
    let suffix = |host: Option<&str>| host.map_or(String::new(), |h| format!("-{}", encode(h)));

    fields(
        settings.get_mut("cloudSpeechCredentials"),
        VOICE_FIELDS,
        &|field, _| format!("voice-cloud-{field}"),
        visit,
    );
    if let Some(Value::Object(instances)) = settings.get_mut("providerInstances") {
        for (id, instance) in instances {
            let driver = instance["driver"].as_str().unwrap_or_default().to_string();
            let Some((_, names)) = PROVIDER_FIELDS.iter().find(|(d, _)| *d == driver) else {
                continue;
            };
            fields(
                instance.get_mut("config"),
                names,
                &|field, host| {
                    format!(
                        "provider-config-{}-{}-{}{}",
                        encode(id),
                        encode(&driver),
                        encode(field),
                        suffix(host)
                    )
                },
                visit,
            );
        }
    }
    if let Some(Value::Object(hosts)) = settings.get_mut("sourceControlHosts") {
        for (kind, holder) in hosts {
            let Some((_, names)) = HOST_FIELDS.iter().find(|(k, _)| k == kind) else {
                continue;
            };
            fields(
                Some(holder),
                names,
                &|field, host| {
                    format!(
                        "source-control-{}-{}{}",
                        encode(kind),
                        encode(field),
                        suffix(host)
                    )
                },
                visit,
            );
        }
    }
    if let Some(Value::Object(sources)) = settings.get_mut("usageLimitSources") {
        for (id, source) in sources {
            fields(
                Some(source),
                &["managementKey"],
                &|field, host| {
                    let rest = if host.is_none() {
                        String::new()
                    } else {
                        format!("-{}{}", encode(field), suffix(host))
                    };
                    format!("usage-limit-source-{}{rest}", encode(id))
                },
                visit,
            );
        }
    }
    if let Some(Value::Object(generators)) = settings.get_mut("textGenerators") {
        for (id, generator) in generators {
            fields(
                Some(generator),
                &["apiKey"],
                &|field, host| {
                    format!(
                        "text-generator-{}-{}{}",
                        encode(id),
                        encode(field),
                        suffix(host)
                    )
                },
                visit,
            );
        }
    }
    for (key, field, prefix) in [
        ("easDeviceHosts", "accessToken", "device-host"),
        ("simlockDeviceHosts", "agentToken", "simlock-device-host"),
    ] {
        if let Some(Value::Array(hosts)) = settings.get_mut(key) {
            for host in hosts {
                let id = host["id"].as_str().unwrap_or_default().to_string();
                fields(
                    Some(host),
                    &[field],
                    &|field, host| {
                        format!("{prefix}-{}-{}{}", encode(&id), encode(field), suffix(host))
                    },
                    visit,
                );
            }
        }
    }
}

/// Visits every provider environment variable, with its secret name.
fn variables(settings: &mut Object, visit: &mut dyn FnMut(&str, &mut Object)) {
    let Some(Value::Object(instances)) = settings.get_mut("providerInstances") else {
        return;
    };
    for (id, instance) in instances {
        let Some(Value::Array(environment)) = instance.get_mut("environment") else {
            continue;
        };
        for variable in environment.iter_mut().filter_map(Value::as_object_mut) {
            let name = variable
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let secret = format!("provider-env-{}-{}", encode(id), encode(name));
            visit(&secret, variable);
        }
    }
}

/// Where an MCP server variable lives.
struct Site {
    owner: String,
    server: String,
    kind: &'static str,
}

impl Site {
    fn secret(&self, server: &str, variable: &str) -> String {
        format!(
            "mcp-{}-{}-{}-{}",
            self.owner,
            encode(server),
            self.kind,
            encode(variable)
        )
    }
}

/// Visits every variable of every MCP server. An OAuth client secret is
/// handled as a variable named `clientSecret`.
fn mcp_variables(settings: &mut Object, visit: &mut dyn FnMut(&Site, &str, &mut Object)) {
    fn servers(
        owner: &str,
        servers: Option<&mut Value>,
        visit: &mut dyn FnMut(&Site, &str, &mut Object),
    ) {
        let Some(Value::Object(servers)) = servers else {
            return;
        };
        for (server, entry) in servers {
            let Some(transport) = entry.get_mut("transport") else {
                continue;
            };
            let mut list = |transport: &mut Value, key: &str, kind: &'static str| {
                let site = Site {
                    owner: owner.to_string(),
                    server: server.clone(),
                    kind,
                };
                if let Some(Value::Array(all)) = transport.get_mut(key) {
                    for variable in all.iter_mut().filter_map(Value::as_object_mut) {
                        let name = variable
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        visit(&site, &name, variable);
                    }
                }
            };
            if transport["type"] == "stdio" {
                list(transport, "env", "env");
                continue;
            }
            list(transport, "headers", "header");
            if let Some(Value::Object(secret)) = transport
                .get_mut("oauth")
                .and_then(|oauth| oauth.get_mut("clientSecret"))
            {
                let site = Site {
                    owner: owner.to_string(),
                    server: server.clone(),
                    kind: "oauth",
                };
                visit(&site, "clientSecret", secret);
            }
        }
    }
    servers("env", settings.get_mut("mcpServers"), visit);
    if let Some(Value::Object(projects)) = settings.get_mut("projectSettingsOverrides") {
        for (id, entry) in projects {
            let owner = format!("project-{}", encode(id));
            servers(&owner, entry.get_mut("mcpServers"), visit);
        }
    }
}

fn flag(variable: &Object, name: &str) -> bool {
    variable.get(name) == Some(&Value::Bool(true))
}

fn text<'a>(variable: &'a Object, name: &str) -> &'a str {
    variable
        .get(name)
        .and_then(Value::as_str)
        .unwrap_or_default()
}

enum Change {
    Write(Vec<u8>),
    Copy(String),
    Remove(&'static str),
}

/// A saved secret goes only to the address it was saved for.
fn clear_redirected(current: &Object, next: &mut Object) {
    let destination = |url: &Value| match url.as_str().and_then(|u| Url::parse(u).ok()) {
        Some(mut parsed) => {
            let path = parsed.path().trim_end_matches('/').to_string();
            parsed.set_path(&path);
            json!(parsed.as_str())
        }
        None => url.clone(),
    };
    let rebound = |entry: &mut Value, saved: &Value, secret: &str, url: &str| {
        let kept = entry[secret] == SECRET_REDACTED
            || (is_reference(&entry[secret]) && entry[secret] == saved[secret]);
        if !saved.is_null() && kept && destination(&saved[url]) != destination(&entry[url]) {
            entry[secret] = json!("");
        }
    };
    let saved = |key: &str, id: &str| {
        current
            .get(key)
            .and_then(|all| all.get(id))
            .cloned()
            .unwrap_or_default()
    };
    if let Some(Value::Object(instances)) = next.get_mut("providerInstances") {
        for (id, instance) in instances {
            let before = saved("providerInstances", id);
            if instance["driver"] == "opencode"
                && before["driver"] == "opencode"
                && before["config"].is_object()
                && instance["config"].is_object()
            {
                rebound(
                    &mut instance["config"],
                    &before["config"],
                    "serverPassword",
                    "serverUrl",
                );
            }
        }
    }
    for (key, secret, url) in [
        ("usageLimitSources", "managementKey", "url"),
        ("textGenerators", "apiKey", "baseUrl"),
    ] {
        if let Some(Value::Object(entries)) = next.get_mut(key) {
            for (id, entry) in entries {
                rebound(entry, &saved(key, id), secret, url);
            }
        }
    }
    if let Some(Value::Array(hosts)) = next.get_mut("simlockDeviceHosts") {
        for host in hosts {
            let before = current
                .get("simlockDeviceHosts")
                .and_then(Value::as_array)
                .and_then(|all| all.iter().find(|old| old["id"] == host["id"]))
                .cloned()
                .unwrap_or_default();
            rebound(host, &before, "agentToken", "gatewayUrl");
        }
    }
}

/// Unsets every reference to a secret provider the change removed.
fn drop_removed_providers(current: &Object, next: &mut Object) {
    let held = next.get("secretProviders").cloned().unwrap_or_default();
    let removed: Vec<String> = current
        .get("secretProviders")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter(|(id, _)| held.get(id.as_str()).is_none())
        .map(|(id, _)| id.clone())
        .collect();
    if removed.is_empty() {
        return;
    }
    let is_removed = |value: &Value| {
        is_reference(value)
            && removed
                .iter()
                .any(|id| value["provider"].as_str() == Some(id))
    };
    field_values(next, &mut |_, value| {
        if is_removed(value) {
            *value = json!("");
        }
    });
    if let Some(Value::Object(instances)) = next.get_mut("providerInstances") {
        for instance in instances.values_mut() {
            if let Some(Value::Array(environment)) = instance.get_mut("environment") {
                environment.retain(|variable| {
                    !is_removed(&variable["value"]) && !is_removed(&variable["secret"])
                });
            }
        }
    }
}

/// The values the current settings hold that the next ones must keep as they
/// are: a client was shown a marker and sent it back.
fn restore_echoes(current: &Object, next: &mut Object) {
    let mut references: HashMap<String, Value> = HashMap::new();
    field_values(&mut current.clone(), &mut |name, value| {
        if is_reference(value) {
            references.insert(name.to_string(), value.clone());
        }
    });
    field_values(next, &mut |name, value| {
        if *value == SECRET_REDACTED
            && let Some(reference) = references.get(name)
        {
            *value = reference.clone();
        }
    });
    for key in ["otlpTracesUrl", "otlpMetricsUrl", "otlpLogsUrl"] {
        let saved = current
            .get("observability")
            .and_then(|all| all[key].as_str())
            .unwrap_or_default();
        if let Some(Value::String(url)) = next
            .get_mut("observability")
            .and_then(|all| all.get_mut(key))
            && url != saved
            && *url == redact_url(saved)
        {
            *url = saved.to_string();
        }
    }
}

struct Stored {
    value: String,
    redacted: bool,
    reference: bool,
}

/// `persistSettingsSecrets`: moves each new secret out of `next` and lists
/// what the store has to do.
fn plan(current: &Object, next: &mut Object) -> Vec<(String, Change)> {
    // What the sensitive slots hold now.
    let mut previous: Vec<String> = Vec::new();
    let mut inline: HashMap<String, String> = HashMap::new();
    let mut before = current.clone();
    let mut note = |name: &str, stored: Stored| {
        previous.push(name.to_string());
        if !stored.redacted && !stored.reference && !stored.value.is_empty() {
            inline.insert(name.to_string(), stored.value);
        }
    };
    field_values(&mut before, &mut |name, value| {
        if let Some(value) = value.as_str() {
            note(
                name,
                Stored {
                    value: value.to_string(),
                    redacted: value == SECRET_REDACTED,
                    reference: false,
                },
            );
        }
    });
    variables(&mut before, &mut |name, variable| {
        if flag(variable, "sensitive") {
            let reference = variable.get("value").is_some_and(Value::is_object);
            note(
                name,
                Stored {
                    value: text(variable, "value").to_string(),
                    redacted: !reference && flag(variable, "valueRedacted"),
                    reference,
                },
            );
        }
    });

    let mut changes: Vec<(String, Change)> = Vec::new();
    let mut named: Vec<String> = Vec::new();
    let mut kept: Vec<String> = Vec::new();
    let mut written: Vec<String> = Vec::new();
    let mut moved: Vec<(String, Vec<u8>)> = Vec::new();
    // What one sensitive slot needs, giving whether it now holds a marker.
    let mut slot = |name: &str, value: &str, redacted: bool| -> Option<bool> {
        if redacted {
            kept.push(name.to_string());
            named.push(name.to_string());
            if let Some(value) = inline.get(name) {
                moved.push((name.to_string(), value.clone().into_bytes()));
            }
            Some(true)
        } else if value.is_empty() {
            changes.push((name.to_string(), Change::Remove("remove-secret")));
            Some(false)
        } else {
            named.push(name.to_string());
            written.push(name.to_string());
            changes.push((name.to_string(), Change::Write(value.as_bytes().to_vec())));
            Some(true)
        }
    };
    field_values(next, &mut |name, value| {
        let Some(literal) = value.as_str().map(str::to_string) else {
            return;
        };
        if let Some(hidden) = slot(name, &literal, literal == SECRET_REDACTED) {
            *value = json!(if hidden { SECRET_REDACTED } else { "" });
        }
    });
    let mut plain: Vec<String> = Vec::new();
    variables(next, &mut |name, variable| {
        let reference = variable.get("value").is_some_and(Value::is_object);
        let redacted = !reference && flag(variable, "valueRedacted");
        let value = text(variable, "value").to_string();
        variable.remove("valueRedacted");
        if !flag(variable, "sensitive") {
            plain.push(name.to_string());
            if !reference {
                variable.insert("value".into(), json!(value));
            }
            return;
        }
        let hidden = slot(name, &value, redacted);
        if !reference {
            variable.insert("value".into(), json!(""));
            if hidden == Some(true) {
                variable.insert("valueRedacted".into(), json!(true));
            }
        }
    });
    for name in plain {
        changes.push((name, Change::Remove("remove-secret")));
    }
    for (name, value) in moved {
        if !written.contains(&name) {
            changes.push((name, Change::Write(value)));
        }
    }
    for name in previous {
        if !named.contains(&name) && !changes.iter().any(|(changed, _)| *changed == name) {
            changes.push((name, Change::Remove("remove-stale-secret")));
        }
    }
    changes.retain(|(name, change)| matches!(change, Change::Write(_)) || !kept.contains(name));
    plan_mcp(current, next, &mut changes);
    changes
}

/// `planMcpServerSecrets`: these names follow a renamed server.
fn plan_mcp(current: &Object, next: &mut Object, changes: &mut Vec<(String, Change)>) {
    let mut stored: Vec<(String, Object)> = Vec::new();
    mcp_variables(&mut current.clone(), &mut |site, name, variable| {
        if flag(variable, "sensitive") {
            stored.push((site.secret(&site.server, name), variable.clone()));
        }
    });
    let mut kept: Vec<String> = Vec::new();
    mcp_variables(next, &mut |site, name, variable| {
        let secret = site.secret(&site.server, name);
        let redacted = flag(variable, "valueRedacted");
        let renamed = variable.remove("storedAs");
        variable.remove("valueRedacted");
        if !flag(variable, "sensitive") {
            return;
        }
        let value = text(variable, "value").to_string();
        let hide = |variable: &mut Object| {
            variable.insert("value".into(), json!(""));
            variable.insert("valueRedacted".into(), json!(true));
        };
        if !value.is_empty() {
            kept.push(secret.clone());
            changes.push((secret, Change::Write(value.into_bytes())));
            hide(variable);
            return;
        }
        if !redacted {
            return;
        }
        let from = renamed.map_or_else(
            || secret.clone(),
            |old| {
                let server = old["server"].as_str().unwrap_or_default();
                // An OAuth secret has no variable name of its own.
                let named = old["variable"].as_str().unwrap_or("clientSecret");
                site.secret(server, named)
            },
        );
        let Some((_, previous)) = stored.iter().find(|(name, _)| *name == from) else {
            return;
        };
        kept.push(secret.clone());
        let inline = text(previous, "value");
        if !flag(previous, "valueRedacted") && !inline.is_empty() {
            changes.push((secret, Change::Write(inline.as_bytes().to_vec())));
        } else if from != secret {
            changes.push((secret, Change::Copy(from)));
        }
        hide(variable);
    });
    for (name, _) in stored {
        if !kept.contains(&name) {
            changes.push((name, Change::Remove("remove-secret")));
        }
    }
}

/// What the store held before a change, so it can be put back.
pub(crate) struct Undo {
    state_dir: std::path::PathBuf,
    previous: Vec<(String, Option<Vec<u8>>)>,
}

impl Undo {
    pub(crate) fn run(self) {
        for (name, value) in self.previous.into_iter().rev() {
            let restored = match value {
                Some(value) => secret_store::write(&self.state_dir, &name, &value),
                None => secret_store::delete(&self.state_dir, &name),
            };
            if let Err(error) = restored {
                eprintln!("failed to roll back a settings secret: {error}");
            }
        }
    }
}

fn run(state_dir: &Path, changes: Vec<(String, Change)>) -> Result<Undo, PatchError> {
    let mut undo = Undo {
        state_dir: state_dir.to_path_buf(),
        previous: Vec::new(),
    };
    let apply = |undo: &mut Undo| -> Result<(), &'static str> {
        // Every copy reads its source before anything is written, so a rename
        // that swaps two names still moves both values.
        let mut copies = HashMap::new();
        for (name, change) in &changes {
            if let Change::Copy(from) = change {
                let value = secret_store::read(state_dir, from).map_err(|_| "read-secret")?;
                copies.insert(name.clone(), value);
            }
        }
        for (name, change) in &changes {
            let (value, operation): (Option<&[u8]>, _) = match change {
                Change::Write(value) => (Some(value), "write-secret"),
                Change::Copy(_) => match copies.get(name).and_then(Option::as_deref) {
                    Some(value) => (Some(value), "write-secret"),
                    None => (None, "remove-secret"),
                },
                Change::Remove(operation) => (None, *operation),
            };
            let previous = secret_store::read(state_dir, name).map_err(|_| "read-secret")?;
            undo.previous.push((name.clone(), previous));
            let done: io::Result<()> = match value {
                Some(value) => secret_store::write(state_dir, name, value),
                None => secret_store::delete(state_dir, name),
            };
            done.map_err(|_| operation)?;
        }
        Ok(())
    };
    match apply(&mut undo) {
        Ok(()) => Ok(undo),
        Err(operation) => {
            undo.run();
            Err(PatchError::Refused(operation))
        }
    }
}

/// Moves the secrets of `next` into the store. The caller undoes it when the
/// settings file cannot be written.
pub(crate) fn persist(
    state_dir: &Path,
    current: &Object,
    next: &mut Object,
) -> Result<Undo, PatchError> {
    restore_echoes(current, next);
    clear_redirected(current, next);
    drop_removed_providers(current, next);
    let changes = plan(current, next);
    run(state_dir, changes)
}

/// Node's `moveInlineSettingsSecrets`: a secret written into the file moves to
/// the store. One the store refuses stays where it is.
pub(crate) fn move_inline(state_dir: &Path, settings: &mut Object) -> bool {
    let mut moved = false;
    let mut next = settings.clone();
    field_values(&mut next, &mut |name, value| {
        let Some(literal) = value.as_str() else {
            return;
        };
        if literal.is_empty() || literal == SECRET_REDACTED {
            return;
        }
        if secret_store::write(state_dir, name, literal.as_bytes()).is_ok() {
            *value = json!(SECRET_REDACTED);
            moved = true;
        } else {
            eprintln!("warning: a settings secret could not be moved into the secret store");
        }
    });
    if moved {
        *settings = next;
    }
    moved
}

/// `forgetMissingMcpServerSecrets`: a server renamed by hand left its secrets
/// under the old name, so the file stops claiming one is stored.
pub(crate) fn forget_missing(state_dir: &Path, settings: &mut Object) -> bool {
    let mut forgot = false;
    mcp_variables(settings, &mut |site, name, variable| {
        if flag(variable, "sensitive")
            && flag(variable, "valueRedacted")
            && text(variable, "value").is_empty()
            // A failed read counts as stored.
            && matches!(
                secret_store::read(state_dir, &site.secret(&site.server, name)),
                Ok(None)
            )
        {
            variable.shift_remove("valueRedacted");
            variable.insert("value".into(), json!(""));
            forgot = true;
        }
    });
    forgot
}

/// Node's `migrateLegacySourceControlSettings`: the old top-level `bitbucket`
/// and `github` settings and their secrets. Gives the old secret names, to be
/// removed once the file no longer names them.
pub(crate) fn move_source_control(
    state_dir: &Path,
    settings: &mut Object,
    bitbucket: Option<Value>,
    github: Option<Value>,
) -> io::Result<Vec<String>> {
    let mut hosts = match settings.get("sourceControlHosts") {
        Some(Value::Object(hosts)) => hosts.clone(),
        _ => Object::new(),
    };
    let slot = |kind: &str, field: &str, host: Option<&str>| {
        let suffix = host.map_or(String::new(), |host| format!("-{}", encode(host)));
        format!("source-control-{}-{}{suffix}", encode(kind), encode(field))
    };
    let mut moves: Vec<(String, String)> = Vec::new();
    if let Some(bitbucket) = bitbucket
        && !hosts.contains_key("bitbucket")
    {
        for (field, old) in [
            ("accessToken", "bitbucket-access-token"),
            ("apiToken", "bitbucket-api-token"),
        ] {
            if bitbucket[field] == SECRET_REDACTED {
                moves.push((old.to_string(), slot("bitbucket", field, None)));
            }
        }
        hosts.insert("bitbucket".into(), bitbucket);
    }
    if let Some(github) = github
        && !hosts.contains_key("github")
    {
        for (host, value) in github["tokens"].as_object().into_iter().flatten() {
            if value == SECRET_REDACTED {
                let host = host.trim().to_lowercase();
                moves.push((
                    format!("github-token-{}", encode(&host)),
                    slot("github", "tokens", Some(&host)),
                ));
            }
        }
        hosts.insert("github".into(), github);
    }
    if !hosts.is_empty() {
        settings.insert("sourceControlHosts".into(), Value::Object(hosts));
    }
    for (old, new) in &moves {
        if let Some(value) = secret_store::read(state_dir, old)? {
            secret_store::write(state_dir, new, &value)?;
        }
    }
    Ok(moves.into_iter().map(|(old, _)| old).collect())
}

/// The settings with stored secrets filled back in, for the server's own use.
pub(crate) fn materialize(state_dir: &Path, settings: &Value) -> Value {
    let Some(mut all) = settings.as_object().cloned() else {
        return settings.clone();
    };
    let stored = |name: &str| {
        secret_store::read(state_dir, name)
            .ok()
            .flatten()
            .map(|value| String::from_utf8_lossy(&value).into_owned())
    };
    field_values(&mut all, &mut |name, value| {
        if *value == SECRET_REDACTED {
            *value = json!(stored(name).unwrap_or_default());
        }
    });
    variables(&mut all, &mut |name, variable| {
        if flag(variable, "sensitive") && flag(variable, "valueRedacted") {
            variable.insert("value".into(), json!(stored(name).unwrap_or_default()));
        }
    });
    mcp_variables(&mut all, &mut |site, name, variable| {
        if flag(variable, "sensitive")
            && flag(variable, "valueRedacted")
            && text(variable, "value").is_empty()
            && let Some(value) = stored(&site.secret(&site.server, name))
        {
            variable.insert("value".into(), json!(value));
        }
    });
    Value::Object(all)
}
