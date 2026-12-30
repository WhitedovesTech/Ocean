//! OpenCode error message formatting and classification matching
//! `packages/provider-opencode/src/server/providerErrorMessage.ts` and `v2/adapter.ts`.

use regex_lite::Regex;
use serde_json::{Value, json};

/// OpenCode stores `<none>` when it cannot read the provider body.
pub fn readable_provider_error_message(
    message: Option<&str>,
    status: Option<u16>,
    body: Option<&str>,
) -> Option<String> {
    let text = message.unwrap_or("").trim();
    if !text.is_empty() && !text.eq_ignore_ascii_case("<none>") {
        return Some(text.to_string());
    }
    if let Some(body) = body
        && let Ok(re) = Regex::new(r"(?i)<title[^>]*>([^<]*)</title>")
        && let Some(caps) = re.captures(body)
        && let Some(m) = caps.get(1)
    {
        let title = m.as_str().split_whitespace().collect::<Vec<_>>().join(" ");
        if !title.is_empty() {
            return Some(match status {
                Some(code) => format!("{title} (HTTP {code})."),
                None => title,
            });
        }
    }
    if let Some(code) = status {
        return Some(format!(
            "The model provider failed the request (HTTP {code})."
        ));
    }
    if !text.is_empty() {
        return Some(
            "The model provider failed the request and did not include an error message.".into(),
        );
    }
    None
}

pub fn is_usage_limit_error(error: &Value) -> bool {
    let status = error.get("status").and_then(Value::as_u64);
    if status == Some(429) {
        return true;
    }
    let err_type = error
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let msg = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let body = error
        .get("response")
        .and_then(|r| r.get("body"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    err_type.contains("rate_limit")
        || err_type.contains("usage_limit")
        || msg.contains("rate limit")
        || msg.contains("usage limit")
        || msg.contains("quota exceeded")
        || msg.contains("out of credits")
        || body.contains("rate_limit")
        || body.contains("insufficient_quota")
}

pub fn make_execution_failure(error: &Value) -> Value {
    let message = error.get("message").and_then(Value::as_str);
    let status = error
        .get("status")
        .and_then(Value::as_u64)
        .and_then(|s| u16::try_from(s).ok());
    let body = error
        .get("response")
        .and_then(|r| r.get("body"))
        .and_then(Value::as_str);
    let code = error
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("provider_error");
    let usage_limit = is_usage_limit_error(error);
    let readable = readable_provider_error_message(message, status, body)
        .unwrap_or_else(|| "OpenCode ended the turn with an error.".into());
    json!({
        "class": if usage_limit { "usage_limit" } else { "provider_error" },
        "code": code,
        "message": readable,
        "retryable": usage_limit || status.is_some_and(|s| s >= 500),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_none_placeholder_and_html_title() {
        assert_eq!(
            readable_provider_error_message(
                Some("<none>"),
                Some(502),
                Some("<html><title>Bad  Gateway</title></html>")
            ),
            Some("Bad Gateway (HTTP 502).".into())
        );
        assert_eq!(
            readable_provider_error_message(Some("Boom"), Some(500), None),
            Some("Boom".into())
        );
    }

    #[test]
    fn classifies_rate_limit_execution_failure() {
        let f = make_execution_failure(&json!({
            "type": "api.error",
            "status": 429,
            "message": "Rate limit reached",
        }));
        assert_eq!(f["class"], "usage_limit");
        assert_eq!(f["retryable"], true);
    }
}
