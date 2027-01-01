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

/// OpenCode's claude-agent reports a spent Claude plan as `provider.unknown`
/// with Claude's own text; its reset time, if it says one.
fn claude_usage_limit(message: &str) -> Option<Option<&str>> {
    let rest = message.strip_prefix("You've hit your ")?;
    let said = rest.split(['\n', '·']).next().unwrap_or_default();
    let limit = said.match_indices("limit").any(|(at, word)| {
        let is_word = |c: char| c.is_ascii_alphanumeric() || c == '_';
        !said[..at].chars().next_back().is_some_and(is_word)
            && !said[at + word.len()..].chars().next().is_some_and(is_word)
    });
    limit.then(|| {
        let text = message.trim_end();
        let text = text.strip_suffix('.').unwrap_or(text);
        let (_, at) = text.rsplit_once("Resets at ")?;
        at.ends_with('Z').then_some(at)
    })
}

/// OpenCode types an empty balance as `provider.quota` too, but answers that
/// with 402 and it never resets. Usage windows and budgets are 429.
pub fn is_usage_limit_error(error: &Value) -> bool {
    let kind = error["type"].as_str();
    (kind == Some("provider.quota") && error["status"] != 402)
        || kind == Some("provider.rate-limit")
        || claude_usage_limit(error["message"].as_str().unwrap_or_default()).is_some()
}

/// When a usage limit ends, from Claude's text or from the body of a
/// ChatGPT-backed model's refusal, in Unix seconds.
fn usage_limit_reset(error: &Value) -> Option<String> {
    let said = claude_usage_limit(error["message"].as_str().unwrap_or_default())
        .flatten()
        .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
        .map(|at| at.with_timezone(&chrono::Utc));
    let at = said.or_else(|| {
        let body: Value = serde_json::from_str(error["response"]["body"].as_str()?).ok()?;
        let seconds = body["error"]["resets_at"].as_f64()?;
        chrono::DateTime::from_timestamp_millis((seconds * 1000.0) as i64)
    })?;
    Some(at.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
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
    let mut failure = json!({
        "class": if usage_limit { "usage_limit" } else { "provider_error" },
        "code": code,
        "message": readable,
        "retryable": null,
    });
    if let Some(reset) = usage_limit_reset(error) {
        failure["resetAt"] = json!(reset);
    }
    failure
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
            "type": "provider.rate-limit",
            "status": 429,
            "message": "Rate limit reached",
        }));
        assert_eq!(f["class"], "usage_limit");
        assert!(f["retryable"].is_null());
    }
}
