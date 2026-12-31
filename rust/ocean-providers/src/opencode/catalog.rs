//! OpenCode 2 model & provider catalog matching
//! `packages/provider-opencode/src/server/openCode2Catalog.ts`.

use std::{collections::HashMap, time::Duration};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::http::{OpenCodeHttpClient, OpenCodeHttpError};

const PROVIDER_NAME_TIMEOUT: Duration = Duration::from_secs(3);
const DEFAULT_MODEL_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenCodeVariant {
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenCodePrice {
    pub input: f64,
    pub output: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenCode2Model {
    pub provider_id: String,
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variants: Vec<OpenCodeVariant>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub released: Option<i64>,
    #[serde(default)]
    pub deprecated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price: Option<OpenCodePrice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_limit: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_limit: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_limit: Option<u64>,
    #[serde(default)]
    pub is_default: bool,
}

fn location_query(directory: Option<&str>) -> Vec<(&'static str, &str)> {
    match directory.filter(|d| !d.is_empty()) {
        Some(dir) => vec![("location[directory]", dir)],
        None => Vec::new(),
    }
}

fn parse_price(cost_entries: &[Value]) -> Option<OpenCodePrice> {
    let base = cost_entries
        .iter()
        .find(|entry| entry.get("tier").is_none())?;
    let input = base.get("input").and_then(Value::as_f64)?;
    let output = base.get("output").and_then(Value::as_f64)?;
    let cache = base.get("cache");
    let cache_read = cache.and_then(|c| c.get("read")).and_then(Value::as_f64);
    let cache_write = cache.and_then(|c| c.get("write")).and_then(Value::as_f64);
    Some(OpenCodePrice {
        input,
        output,
        cache_read,
        cache_write,
    })
}

/// Parses OpenCode 2's `/api/model`, optional `/api/provider`, and optional `/api/model/default` bodies.
pub fn parse_catalog(
    models_body: &Value,
    providers_body: Option<&Value>,
    default_body: Option<&Value>,
) -> Vec<OpenCode2Model> {
    let mut provider_names: HashMap<String, String> = HashMap::new();
    if let Some(arr) = providers_body
        .and_then(|v| v.get("data"))
        .and_then(Value::as_array)
    {
        for p in arr {
            if let (Some(id), Some(name)) = (
                p.get("id").and_then(Value::as_str),
                p.get("name").and_then(Value::as_str),
            ) {
                provider_names.insert(id.to_string(), name.to_string());
            }
        }
    }

    let default_pair = default_body.and_then(|v| v.get("data")).and_then(|d| {
        Some((
            d.get("providerID").and_then(Value::as_str)?.to_string(),
            d.get("id").and_then(Value::as_str)?.to_string(),
        ))
    });

    let Some(models) = models_body.get("data").and_then(Value::as_array) else {
        return Vec::new();
    };
    models
        .iter()
        .filter_map(|m| {
            let provider_id = m.get("providerID").and_then(Value::as_str)?.to_string();
            let id = m.get("id").and_then(Value::as_str)?.to_string();
            let name = m
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(&id)
                .to_string();
            let provider_name = provider_names.get(&provider_id).cloned();
            let variants = m
                .get("variants")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| {
                            Some(OpenCodeVariant {
                                id: v.get("id").and_then(Value::as_str)?.to_string(),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            let family = m.get("family").and_then(Value::as_str).map(String::from);
            let released = m
                .get("time")
                .and_then(|t| t.get("released"))
                .and_then(Value::as_i64);
            let deprecated = m.get("status").and_then(Value::as_str) == Some("deprecated");
            let price = m
                .get("cost")
                .and_then(Value::as_array)
                .and_then(|arr| parse_price(arr));
            let limit = m.get("limit");
            let context_limit = limit.and_then(|l| l.get("context")).and_then(Value::as_u64);
            let input_limit = limit.and_then(|l| l.get("input")).and_then(Value::as_u64);
            let output_limit = limit.and_then(|l| l.get("output")).and_then(Value::as_u64);
            let is_default = default_pair
                .as_ref()
                .is_some_and(|(dp, di)| dp == &provider_id && di == &id);
            Some(OpenCode2Model {
                provider_id,
                id,
                name,
                provider_name,
                variants,
                family,
                released,
                deprecated,
                price,
                context_limit,
                input_limit,
                output_limit,
                is_default,
            })
        })
        .collect()
}

/// Fetches the model catalog from an OpenCode 2 server.
/// Provider names and default model are optional so slow reads cannot stall model listing.
pub async fn load_catalog(
    client: &OpenCodeHttpClient,
    directory: Option<&str>,
) -> Result<Vec<OpenCode2Model>, OpenCodeHttpError> {
    let query = location_query(directory);
    let models_fut = client.request_json("GET", "/api/model", &query, None);
    let providers_fut = tokio::time::timeout(
        PROVIDER_NAME_TIMEOUT,
        client.request_json("GET", "/api/provider", &query, None),
    );
    let default_fut = tokio::time::timeout(
        DEFAULT_MODEL_TIMEOUT,
        client.request_json("GET", "/api/model/default", &query, None),
    );
    let (models_res, providers_res, default_res) =
        tokio::join!(models_fut, providers_fut, default_fut);
    let models_body = models_res?.unwrap_or(Value::Null);
    let providers_body = providers_res.ok().and_then(Result::ok).flatten();
    let default_body = default_res.ok().and_then(Result::ok).flatten();
    Ok(parse_catalog(
        &models_body,
        providers_body.as_ref(),
        default_body.as_ref(),
    ))
}

/// Resolves a model selection string (`provider/model` or `provider/model@variant`) into OpenCode's ref.
pub fn parse_model_ref(model: &str, variant: Option<&str>) -> Option<Value> {
    let trimmed = model.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("default") {
        return None;
    }
    let (base, inline_variant) = match trimmed.split_once('@') {
        Some((b, v)) if !v.is_empty() => (b, Some(v)),
        _ => (trimmed, None),
    };
    let (provider_id, model_id) = base.split_once('/')?;
    if provider_id.is_empty() || model_id.is_empty() {
        return None;
    }
    let mut obj = serde_json::json!({
        "providerID": provider_id,
        "id": model_id,
    });
    let chosen_variant = variant
        .filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("default"))
        .or(inline_variant);
    if let Some(v) = chosen_variant {
        obj["variant"] = serde_json::json!(v);
    }
    Some(obj)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_catalog_and_default_model() {
        let models = json!({
            "data": [{
                "id": "space-bunny-free",
                "providerID": "opencode",
                "name": "Space Bunny Free",
                "variants": [{ "id": "low" }, { "id": "high" }],
                "time": { "released": 1790121600000i64 },
                "cost": [{ "input": 0, "output": 0, "cache": { "read": 0, "write": 0 } }],
                "status": "active",
                "limit": { "context": 1048576, "input": 524288, "output": 524288 }
            }]
        });
        let providers = json!({ "data": [{ "id": "opencode", "name": "OpenCode" }] });
        let default = json!({ "data": { "providerID": "opencode", "id": "space-bunny-free" } });
        let catalog = parse_catalog(&models, Some(&providers), Some(&default));
        assert_eq!(catalog.len(), 1);
        assert_eq!(catalog[0].provider_name.as_deref(), Some("OpenCode"));
        assert!(catalog[0].is_default);
        assert_eq!(catalog[0].input_limit, Some(524288));
        assert_eq!(catalog[0].variants.len(), 2);
    }

    #[test]
    fn parses_model_refs() {
        assert_eq!(
            parse_model_ref("opencode/space-bunny-free", Some("high")),
            Some(json!({ "providerID": "opencode", "id": "space-bunny-free", "variant": "high" }))
        );
        assert_eq!(parse_model_ref("Default", None), None);
    }
}
