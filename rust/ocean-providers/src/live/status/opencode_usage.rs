//! OpenCode's usage limits, as its own server reports them for a Console
//! workspace (`v2/usageLimits.ts`). OpenCode's stored keys are never read.

use std::time::Duration;

use ocean_git::refs::compare_names;
use serde_json::{Map, Value, json};

use crate::{
    codex_exact::format_ms_iso,
    opencode::http::{HttpResponse, OpenCodeHttpClient},
};

const TIMEOUT: Duration = Duration::from_secs(5);
const WORKSPACE_FAILED: &str = "OpenCode could not read workspace usage.";
/// The latest instant a JavaScript date holds.
const LAST_INSTANT: f64 = 8.64e15;

fn unavailable(checked_at: &str, reason: &str, message: Option<&str>) -> Value {
    let mut why = json!({"reason": reason});
    if let Some(message) = message {
        why["message"] = json!(message);
    }
    json!({"checkedAt": checked_at, "windows": [], "unavailable": why})
}

/// Nothing to show: no OpenCode server that can be asked.
pub(super) fn not_available(checked_at: &str) -> Value {
    unavailable(checked_at, "unsupported", None)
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

/// The server's own answer. `None` for a server too old to be asked.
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
