//! OpenCode's usage limits: what the server says about its Console workspace
//! (`v2/usageLimits.ts`), and what OpenCode Go says about a key stored on this
//! machine (`usageLimits.ts`).

use std::{fmt::Write as _, path::PathBuf, time::Duration};

use ocean_git::refs::compare_names;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::HttpsGet;
use crate::{
    codex_exact::format_ms_iso,
    live::{ProviderConfig, env::merge_instance},
    opencode::http::{HttpResponse, OpenCodeHttpClient},
};

const TIMEOUT: Duration = Duration::from_secs(5);
const WORKSPACE_FAILED: &str = "OpenCode could not read workspace usage.";
const GO_URL: &str = "https://opencode.ai/zen/go/v1/usage";
/// The latest instant a JavaScript date holds.
const LAST_INSTANT: f64 = 8.64e15;

fn unavailable(checked_at: &str, reason: &str, message: Option<&str>) -> Value {
    let mut why = json!({"reason": reason});
    if let Some(message) = message {
        why["message"] = json!(message);
    }
    json!({"checkedAt": checked_at, "windows": [], "unavailable": why})
}

pub(super) fn workspace_failed(checked_at: &str) -> Value {
    unavailable(checked_at, "probeFailed", Some(WORKSPACE_FAILED))
}

fn percent(value: f64) -> Value {
    let clamped = if value.is_finite() {
        value.clamp(0.0, 100.0)
    } else {
        0.0
    };
    if clamped.fract() == 0.0 {
        json!(clamped as i64)
    } else {
        json!(clamped)
    }
}

fn limits(checked_at: &str, mut windows: Vec<Value>) -> Value {
    let rank = |window: &Value| match window["kind"].as_str() {
        Some("session") => 0,
        Some("weekly") => 1,
        Some("monthly") => 2,
        _ => 3,
    };
    windows.sort_by(|left, right| {
        rank(left).cmp(&rank(right)).then_with(|| {
            compare_names(
                left["id"].as_str().unwrap_or_default(),
                right["id"].as_str().unwrap_or_default(),
            )
        })
    });
    json!({"checkedAt": checked_at, "windows": windows})
}

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key)?.as_str()
}

fn number(value: &Value, key: &str) -> Option<f64> {
    value.get(key)?.as_f64().filter(|number| number.is_finite())
}

fn instant(value: &Value, key: &str) -> Option<String> {
    number(value, key)
        .filter(|ms| ms.abs() <= LAST_INSTANT)
        .map(|ms| format_ms_iso(ms as i64))
}

fn one_of<'a>(value: &'a Value, key: &str, allowed: [&str; 2]) -> Option<&'a str> {
    text(value, key).filter(|found| allowed.contains(found))
}

fn header<'a>(answer: &'a HttpResponse, name: &str) -> Option<&'a str> {
    answer
        .headers
        .iter()
        .find(|(found, _)| found.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

/// The providers whose spend a budget for everything counts.
async fn console_providers(client: &OpenCodeHttpClient, query: &[(&str, &str)]) -> Vec<String> {
    let read = async {
        let answer = client
            .request("GET", "/api/provider", query, None)
            .await
            .ok()
            .filter(|answer| (200..300).contains(&answer.status))?;
        let body: Value = serde_json::from_slice(&answer.body).ok()?;
        let mut ids = Vec::new();
        for provider in body.get("data")?.as_array()? {
            let id = text(provider, "id")?;
            let integration = match provider.get("integrationID") {
                Some(value) => Some(value.as_str()?),
                None => None,
            };
            if integration == Some("opencode") && id != "opencode-go" {
                ids.push(id.to_string());
            }
        }
        Some(ids)
    };
    read.await.unwrap_or_default()
}

struct BudgetModel<'a> {
    reference: String,
    provider: &'a str,
    id: &'a str,
    name: &'a str,
    spent: Option<f64>,
}

fn budget_windows(budget: &Value, providers: &[String]) -> Option<Vec<Value>> {
    let id = text(budget, "id")?;
    let limit = number(budget, "limit")?;
    let spent = number(budget, "spent")?;
    let scope = one_of(budget, "scope", ["each", "combined"])?;
    let per = one_of(budget, "per", ["set", "model"])?;
    let coverage = one_of(budget, "coverage", ["all", "models"])?;
    let shared = budget.get("shared")?.as_bool()?;
    let resets_at = instant(budget, "resetsAt")?;
    let models = budget
        .get("models")?
        .as_array()?
        .iter()
        .map(|model| {
            let provider = text(model, "providerID")?;
            let id = text(model, "modelID")?;
            Some(BudgetModel {
                reference: format!("{provider}/{id}"),
                provider,
                id,
                name: text(model, "name")?,
                spent: match model.get("spent") {
                    Some(_) => Some(number(model, "spent")?),
                    None => None,
                },
            })
        })
        .collect::<Option<Vec<_>>>()?;
    let used = |spent: f64| {
        if limit <= 0.0 {
            json!(100)
        } else {
            percent(spent / limit * 100.0)
        }
    };
    let scope = if shared || scope == "combined" {
        "Shared"
    } else {
        "Individual"
    };
    let suffix = format!("on the {} Console budget", scope.to_lowercase());
    if per == "model"
        && coverage == "models"
        && !models.is_empty()
        && models.iter().all(|model| model.spent.is_some())
    {
        return Some(
            models
                .iter()
                .map(|model| {
                    json!({
                        "id": format!("budget_{id}_{}_{}", model.provider, model.id),
                        "kind": "other",
                        "label": format!("{} {suffix}", model.name),
                        "modelIds": [model.reference],
                        "usedPercent": used(model.spent.unwrap_or(spent)),
                        "resetsAt": resets_at,
                    })
                })
                .collect(),
        );
    }
    let covered = if coverage == "all" {
        "all spend".to_string()
    } else {
        let names = models.iter().map(|model| model.name).collect::<Vec<_>>();
        match names.join(", ") {
            joined if joined.is_empty() => "selected models".to_string(),
            joined => joined,
        }
    };
    let label = if per == "model" {
        format!("Most used model across {covered} {suffix}")
    } else if coverage == "all" {
        format!("{scope} Console budget for all spend")
    } else {
        format!("{covered} {suffix}")
    };
    let mut window = json!({"id": format!("budget_{id}"), "kind": "other", "label": label});
    // Spend per model cannot say which model ran out.
    if per == "model" {
        window["modelIds"] = json!([]);
    } else if coverage == "models" {
        let references: Vec<&str> = models
            .iter()
            .map(|model| model.reference.as_str())
            .collect();
        window["modelIds"] = json!(references);
    } else {
        window["providerIds"] = json!(providers);
    }
    window["usedPercent"] = used(spent);
    window["resetsAt"] = json!(resets_at);
    Some(vec![window])
}

/// The workspace's answer as limits, `None` when it is not in the shape asked for.
async fn workspace_limits(
    client: &OpenCodeHttpClient,
    query: &[(&str, &str)],
    body: &[u8],
    checked_at: &str,
) -> Option<Value> {
    let body: Value = serde_json::from_slice(body).ok()?;
    text(body.get("location")?, "directory")?;
    let data = body.get("data")?;
    // OpenCode needs no Console workspace, so its absence is not worth a notice.
    if data.is_null() {
        return Some(unavailable(checked_at, "unsupported", None));
    }
    let workspace = data.get("workspace")?;
    let id = text(workspace, "id")?;
    let name = match workspace.get("name") {
        Some(name) => Some(name.as_str()?),
        None => None,
    };
    let usage_url = text(workspace, "usageURL")?;
    let go = match data.get("go") {
        Some(go) => {
            let mut windows = Vec::new();
            for (key, kind, duration) in [
                ("rolling", "session", Some(300)),
                ("weekly", "weekly", Some(10_080)),
                ("monthly", "monthly", None),
            ] {
                let meter = go.get(key)?;
                let used = number(meter, "percent")?;
                let limited = meter.get("limited")?.as_bool()?;
                let mut window = json!({
                    "id": format!("go_{key}"),
                    "kind": kind,
                    "label": format!("Go {kind}"),
                    "usedPercent": if limited { json!(100) } else { percent(used) },
                    "resetsAt": instant(meter, "resetsAt")?,
                });
                if let Some(minutes) = duration {
                    window["windowDurationMins"] = json!(minutes);
                }
                windows.push(window);
            }
            Some(windows)
        }
        None => None,
    };
    let budgets = data.get("budgets")?.as_array()?;
    // Read in full before asking anything else, as Node decodes the whole answer.
    for budget in budgets {
        budget_windows(budget, &[])?;
    }

    let mut external = Map::new();
    if let Ok(url) = url::Url::parse(usage_url)
        && matches!(url.scheme(), "http" | "https")
    {
        let label = name.map(str::trim).filter(|name| !name.is_empty());
        external.insert(
            "externalUsage".into(),
            json!({"label": label.unwrap_or(id), "url": url.as_str()}),
        );
    }
    // A workspace with no budgets still identifies a Console read that worked.
    let fingerprint = json!(format!("workspace:{id}"));
    let mut found = if go.is_none() && budgets.is_empty() {
        // A Zen-only workspace has neither a Go subscription nor spend limits.
        unavailable(checked_at, "unsupported", None)
    } else {
        let everything = budgets
            .iter()
            .any(|budget| budget["coverage"] == "all" && budget["per"] == "set");
        let providers = match everything {
            true => console_providers(client, query).await,
            false => Vec::new(),
        };
        let mut windows = go.unwrap_or_default();
        for budget in budgets {
            windows.extend(budget_windows(budget, &providers)?);
        }
        limits(checked_at, windows)
    };
    found["credentialFingerprint"] = fingerprint;
    if let Some(found) = found.as_object_mut() {
        found.extend(external);
    }
    Some(found)
}

/// The server's own answer. `None` alone lets the key on this machine be read:
/// a server too old to be asked.
pub(super) async fn server_usage(
    client: &OpenCodeHttpClient,
    directory: Option<&str>,
    checked_at: &str,
) -> Option<Value> {
    let query: Vec<(&str, &str)> = directory
        .map(|directory| ("location[directory]", directory))
        .into_iter()
        .collect();
    let read = async {
        let answer = client
            .request("GET", "/api/experimental/usage/limits", &query, None)
            .await
            .ok()?;
        let kind = header(&answer, "content-type")
            .and_then(|kind| kind.split(';').next())
            .map(str::trim);
        if matches!(answer.status, 404 | 405) || (answer.status == 200 && kind == Some("text/html"))
        {
            return Some(None);
        }
        if !(200..300).contains(&answer.status) {
            // OpenCode names the cause, such as an expired Console sign-in.
            let said = serde_json::from_slice::<Value>(&answer.body)
                .ok()
                .and_then(|body| Some(text(&body, "message")?.trim().to_string()))
                .filter(|message| !message.is_empty());
            return Some(Some(unavailable(
                checked_at,
                "probeFailed",
                Some(said.as_deref().unwrap_or(WORKSPACE_FAILED)),
            )));
        }
        workspace_limits(client, &query, &answer.body, checked_at)
            .await
            .map(Some)
    };
    match tokio::time::timeout(TIMEOUT, read).await {
        Ok(Some(found)) => found,
        _ => Some(workspace_failed(checked_at)),
    }
}

/// What to read for a Go key, taken from the instance's environment.
struct GoSources {
    data_home: PathBuf,
    inline_auth: Option<String>,
    env_key: Option<String>,
    database: String,
}

fn sources(config: &ProviderConfig) -> GoSources {
    let environment = merge_instance(&config.host_environment, &config.instance_environment);
    let set = |name: &str| environment.get(name).filter(|value| !value.is_empty());
    let data_home = set("XDG_DATA_HOME").map(PathBuf::from).unwrap_or_else(|| {
        set("HOME")
            .or_else(|| set("USERPROFILE"))
            .map(PathBuf::from)
            .or_else(std::env::home_dir)
            .unwrap_or_default()
            .join(".local")
            .join("share")
    });
    GoSources {
        data_home,
        inline_auth: set("OPENCODE_AUTH_CONTENT").cloned(),
        env_key: environment.get("OPENCODE_API_KEY").cloned(),
        database: environment
            .get("OPENCODE_DB")
            .cloned()
            .unwrap_or_else(|| "opencode.db".into()),
    }
}

/// The key OpenCode 2 keeps for one integration. Anything that cannot be read,
/// an account on another server included, is no key.
fn stored_key(database: &PathBuf, integration: &str) -> Option<String> {
    let connection =
        Connection::open_with_flags(database, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    connection.busy_timeout(Duration::from_millis(100)).ok()?;
    let value: String = connection
        .query_row(
            "SELECT value FROM credential
             WHERE integration_id = ?1 AND active IS NOT 0
             ORDER BY active DESC, time_created DESC, id DESC LIMIT 1",
            [integration],
            |row| row.get(0),
        )
        .ok()?;
    let stored: Value = serde_json::from_str(&value).ok()?;
    if text(&stored, "type")? != "key" {
        return None;
    }
    let key = text(&stored, "key")?;
    let server = match stored.get("metadata") {
        None | Some(Value::Null) => None,
        Some(metadata) => metadata.as_object()?.get("server"),
    };
    if let Some(server) = server.and_then(Value::as_str) {
        let url = url::Url::parse(server).ok()?;
        let origin = url.origin().ascii_serialization();
        let path = url.path().trim_end_matches('/');
        if format!("{origin}{path}") != "https://opencode.ai/console" {
            return None;
        }
    }
    Some(key.trim().to_string())
}

/// Every key that could be the Go one, the first to be tried first.
fn go_keys(sources: &GoSources) -> Result<Vec<String>, ()> {
    let folder = sources.data_home.join("opencode");
    let contents = match &sources.inline_auth {
        Some(contents) => contents.clone(),
        None => match std::fs::read(folder.join("auth.json")) {
            Ok(bytes) => String::from_utf8_lossy(&bytes)
                .trim_start_matches('\u{feff}')
                .to_string(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => "{}".into(),
            Err(_) => return Err(()),
        },
    };
    let auth: Value = serde_json::from_str(&contents).map_err(drop)?;
    let auth = auth.as_object().ok_or(())?;
    let filed = auth
        .get("opencode-go")
        .filter(|entry| text(entry, "type") == Some("api"))
        .and_then(|entry| text(entry, "key"));
    // OpenCode lays a filed key over the one in the environment.
    let go_key = filed
        .or(sources.env_key.as_deref())
        .map(|key| key.trim().to_string());
    // Sign-in given inline replaces what is stored, the Console's included.
    let mut found = Vec::new();
    if sources.inline_auth.is_none() && sources.database != ":memory:" {
        let database = folder.join(&sources.database);
        found.push(stored_key(&database, "opencode"));
        // OpenCode 2 imports auth.json once, so a replaced Go key is only here.
        found.push(stored_key(&database, "opencode-go"));
    }
    found.push(go_key);
    let mut keys: Vec<String> = Vec::new();
    for key in found.into_iter().flatten() {
        if !key.is_empty() && !keys.contains(&key) {
            keys.push(key);
        }
    }
    Ok(keys)
}

/// What OpenCode Go answered for a key.
fn go_answer(status: u16, body: &[u8], key: &str, checked_at: &str) -> Value {
    // A working Zen key can have no Go subscription.
    if status == 403 {
        return unavailable(checked_at, "unsupported", None);
    }
    if !(200..300).contains(&status) {
        let advice = if status == 401 {
            " Check the OpenCode Go API key."
        } else {
            ""
        };
        return unavailable(
            checked_at,
            "probeFailed",
            Some(&format!(
                "OpenCode Go usage request failed (HTTP {status}).{advice}"
            )),
        );
    }
    let windows = || {
        let body: Value = serde_json::from_slice(body).ok()?;
        let usage = body.get("usage")?;
        [
            ("rolling", "session", Some(300)),
            ("weekly", "weekly", Some(10_080)),
            ("monthly", "monthly", None),
        ]
        .into_iter()
        .map(|(key, kind, duration)| {
            let meter = usage.get(key)?;
            let resets = chrono::DateTime::parse_from_rfc3339(text(meter, "resetsAt")?).ok()?;
            let mut window = json!({
                "id": format!("go_{key}"),
                "kind": kind,
                "label": format!("Go {kind}"),
                "usedPercent": percent(number(meter, "percent")?),
                "resetsAt": format_ms_iso(resets.timestamp_millis()),
            });
            if let Some(minutes) = duration {
                window["windowDurationMins"] = json!(minutes);
            }
            Some(window)
        })
        .collect::<Option<Vec<_>>>()
    };
    let Some(windows) = windows() else {
        return unavailable(
            checked_at,
            "probeFailed",
            Some("Ocean could not read the OpenCode Go usage response."),
        );
    };
    // Unkeyed, so environments agree; a random key resists guessing.
    let mut fingerprint = String::new();
    for byte in Sha256::digest(format!("opencode-go\0{key}")) {
        let _ = write!(fingerprint, "{byte:02x}");
    }
    let mut found = limits(checked_at, windows);
    found["credentialFingerprint"] = json!(fingerprint);
    found
}

/// The Go plan's limits for a key on this machine. A configured server keeps
/// its own credentials, so the host's are never read for it.
pub(super) async fn go_usage(
    config: &ProviderConfig,
    enabled: bool,
    checked_at: &str,
    get: HttpsGet,
) -> Value {
    let configured = config.settings["serverUrl"]
        .as_str()
        .is_some_and(|url| !url.trim().is_empty());
    if !enabled || configured {
        return unavailable(checked_at, "unsupported", None);
    }
    let sources = sources(config);
    let source = if sources.inline_auth.is_some() {
        "OPENCODE_AUTH_CONTENT"
    } else {
        "auth.json"
    };
    let at = checked_at.to_string();
    let read = tokio::task::spawn_blocking(move || {
        let failed = |message: &str| unavailable(&at, "probeFailed", Some(message));
        let Ok(keys) = go_keys(&sources) else {
            return failed(&format!("Could not read OpenCode credentials ({source})."));
        };
        let Some(mut key) = keys.first() else {
            return unavailable(&at, "unsupported", None);
        };
        let unreachable = || failed("Could not reach OpenCode Go to read usage.");
        let Ok(mut answer) = get(GO_URL, key) else {
            return unreachable();
        };
        for next in &keys[1..] {
            if !matches!(answer.0, 401 | 403) {
                break;
            }
            key = next;
            answer = match get(GO_URL, key) {
                Ok(answer) => answer,
                Err(()) => return unreachable(),
            };
        }
        go_answer(answer.0, &answer.1, key, &at)
    });
    match tokio::time::timeout(TIMEOUT, read).await {
        Ok(Ok(found)) => found,
        _ => unavailable(
            checked_at,
            "probeFailed",
            Some("The OpenCode Go usage check timed out after 5 seconds."),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AT: &str = "2026-01-01T00:00:00.000Z";

    #[test]
    fn an_answer_from_go_is_read_as_node_reads_it() {
        let window = |percent: f64| json!({"percent": percent, "resetsAt": "2026-01-02T03:04:05Z"});
        let body = json!({"usage": {
            "rolling": window(12.5), "weekly": window(140.0), "monthly": window(0.0),
        }});
        let found = go_answer(200, body.to_string().as_bytes(), "made-up", AT);
        assert_eq!(
            found["windows"],
            json!([
                {"id": "go_rolling", "kind": "session", "label": "Go session", "usedPercent": 12.5,
                 "resetsAt": "2026-01-02T03:04:05.000Z", "windowDurationMins": 300},
                {"id": "go_weekly", "kind": "weekly", "label": "Go weekly", "usedPercent": 100,
                 "resetsAt": "2026-01-02T03:04:05.000Z", "windowDurationMins": 10_080},
                {"id": "go_monthly", "kind": "monthly", "label": "Go monthly", "usedPercent": 0,
                 "resetsAt": "2026-01-02T03:04:05.000Z"},
            ])
        );
        // sha256 of "opencode-go", a zero byte and the key.
        assert_eq!(
            found["credentialFingerprint"].as_str().map(str::len),
            Some(64)
        );
        assert_eq!(
            go_answer(403, b"", "made-up", AT)["unavailable"],
            json!({"reason": "unsupported"})
        );
        assert_eq!(
            go_answer(401, b"", "made-up", AT)["unavailable"]["message"],
            "OpenCode Go usage request failed (HTTP 401). Check the OpenCode Go API key."
        );
        assert_eq!(
            go_answer(200, b"{}", "made-up", AT)["unavailable"]["message"],
            "Ocean could not read the OpenCode Go usage response."
        );
    }
}
