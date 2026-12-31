//! Antigravity prompt failure classification matching
//! `apps/server/src/provider/acp/AntigravityTurnOutcome.ts` and `AntigravityPromptFailure.ts`.

use regex_lite::Regex;
use serde_json::{Value, json};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AntigravityTurnFailure {
    pub failure: Value,
    pub thread_reusable: bool,
    pub resume_with: Option<&'static str>,
}

fn balanced_json_object(text: &str, start: usize) -> Option<&str> {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    let mut i = start;
    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return text.get(start..=i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn error_json_bodies(text: &str) -> Vec<&str> {
    let Ok(re) = Regex::new(r#"\{\s*"error"\s*:"#) else {
        return Vec::new();
    };
    re.find_iter(text)
        .filter_map(|m| balanced_json_object(text, m.start()))
        .collect()
}

fn verification_url(text: &str) -> Option<String> {
    for body in error_json_bodies(text) {
        let Ok(v) = serde_json::from_str::<Value>(body) else {
            continue;
        };
        let err = v.get("error")?;
        if err.get("code").and_then(Value::as_i64) != Some(403)
            || err.get("status").and_then(Value::as_str) != Some("PERMISSION_DENIED")
        {
            continue;
        }
        let Some(details) = err.get("details").and_then(Value::as_array) else {
            continue;
        };
        for detail in details {
            if detail.get("@type").and_then(Value::as_str)
                == Some("type.googleapis.com/google.rpc.ErrorInfo")
                && detail.get("domain").and_then(Value::as_str)
                    == Some("cloudcode-pa.googleapis.com")
                && detail.get("reason").and_then(Value::as_str) == Some("VALIDATION_REQUIRED")
            {
                let url = detail
                    .get("metadata")
                    .and_then(|m| m.get("validation_url"))
                    .and_then(Value::as_str)
                    .map(String::from);
                return Some(url.unwrap_or_default());
            }
        }
    }
    None
}

fn parse_api_error(text: &str) -> Option<(String, String, String)> {
    if let Ok(re) = Regex::new(r"(?s)Error (\d{3}), Message: (.+?), Status: ([A-Z_]+|\d{3}[^,\n]*)")
        && let Some(caps) = re.captures(text)
    {
        return Some((
            caps.get(1)?.as_str().to_string(),
            caps.get(2)?.as_str().to_string(),
            caps.get(3)?.as_str().to_string(),
        ));
    }
    // Rust's regex crate lacks lookbehind; match a leading boundary for word statuses
    // or a bare 3-digit HTTP code (which a protobuf length-byte letter may precede).
    if let Ok(re) = Regex::new(r"(?:^|[^A-Z_])([A-Z_]+) \(code (\d{3})\): ([^\r\n]+)")
        && let Some(caps) = re.captures(text)
    {
        return Some((
            caps.get(2)?.as_str().to_string(),
            caps.get(3)?.as_str().to_string(),
            caps.get(1)?.as_str().to_string(),
        ));
    }
    if let Ok(re) = Regex::new(r"(\d{3}) \(code (\d{3})\): ([^\r\n]+)")
        && let Some(caps) = re.captures(text)
    {
        return Some((
            caps.get(2)?.as_str().to_string(),
            caps.get(3)?.as_str().to_string(),
            caps.get(1)?.as_str().to_string(),
        ));
    }
    None
}

fn is_invalid_media(text: &str, http_status: &str, message: &str, status: &str) -> bool {
    if http_status != "400" || status != "INVALID_ARGUMENT" {
        return false;
    }
    if message.trim().starts_with(
        "Unable to process input: the file or media data is empty, corrupted, or malformed.",
    ) || text.contains("reason:INVALID_MEDIA")
    {
        return true;
    }
    for body in error_json_bodies(text) {
        if let Ok(v) = serde_json::from_str::<Value>(body)
            && v["error"]["code"].as_i64() == Some(400)
            && v["error"]["status"].as_str() == Some("INVALID_ARGUMENT")
            && let Some(details) = v["error"]["details"].as_array()
            && details.iter().any(|d| {
                d["@type"].as_str() == Some("type.googleapis.com/google.rpc.ErrorInfo")
                    && d["reason"].as_str() == Some("INVALID_MEDIA")
            })
        {
            return true;
        }
    }
    false
}

/// Extracts an ISO reset timestamp if present directly in error text.
pub fn extract_reset_timestamp(text: &str) -> Option<String> {
    let re = Regex::new(r#"quotaResetTimeStamp"?\s*:\s*"?([^\s\]",}]+)"#).ok()?;
    let caps = re.captures(text)?;
    let ts = caps.get(1)?.as_str();
    if ts.len() >= 19 && ts.contains('T') {
        Some(ts.to_string())
    } else {
        None
    }
}

/// Classifies an Antigravity turn error (`stopReason` plus optional error step text).
pub fn classify_turn_failure(
    stop_reason: &str,
    error_text: Option<&str>,
    reached_model: bool,
) -> Option<AntigravityTurnFailure> {
    if error_text.is_none() && stop_reason != "refusal" {
        return None;
    }
    let text = error_text.unwrap_or("");
    let api_error = parse_api_error(text);

    if stop_reason == "refusal"
        || text.contains("reason:QUOTA_EXHAUSTED")
        || text.contains("\"reason\": \"QUOTA_EXHAUSTED\"")
        || text.contains("\"reason\":\"QUOTA_EXHAUSTED\"")
    {
        let code = api_error
            .as_ref()
            .map(|(_, _, s)| s.as_str())
            .unwrap_or("QUOTA_EXHAUSTED");
        return Some(AntigravityTurnFailure {
            failure: json!({
                "class": "usage_limit",
                "message": "You have reached your Antigravity quota for this period.",
                "code": code,
                "retryable": true,
                "resetAt": extract_reset_timestamp(text),
            }),
            thread_reusable: true,
            resume_with: None,
        });
    }

    if text.contains("thinking.signature: Field required")
        || text.contains("Invalid `signature` in `thinking` block")
    {
        return Some(AntigravityTurnFailure {
            failure: json!({
                "class": "provider_error",
                "message": "Antigravity's saved conversation can no longer be sent to the model. The next message starts a fresh Antigravity session with this thread's context.",
                "code": "INVALID_THINKING_SIGNATURE",
                "retryable": true,
            }),
            thread_reusable: false,
            resume_with: None,
        });
    }

    if text.contains("mediaresolve: request inline media budget exceeded") {
        return Some(AntigravityTurnFailure {
            failure: json!({
                "class": "provider_error",
                "message": "Antigravity's saved conversation holds more images, audio or video than it can send to the model. The next message starts a fresh Antigravity session with this thread's context.",
                "code": "INLINE_MEDIA_BUDGET_EXCEEDED",
                "retryable": true,
            }),
            thread_reusable: false,
            resume_with: None,
        });
    }

    if let Some(url) = verification_url(text) {
        let mut failure = json!({
            "class": "permission_error",
            "message": "Verify your Google account, then retry this turn.",
            "code": "VALIDATION_REQUIRED",
            "retryable": false,
        });
        if !url.is_empty() {
            failure["verificationUrl"] = json!(url);
        }
        return Some(AntigravityTurnFailure {
            failure,
            thread_reusable: true,
            resume_with: None,
        });
    }

    let Some((http_status, message, status)) = api_error else {
        let idle_timeout = text.contains("request failed: stream idle timeout");
        let network_issue = text
            .contains("There was a network issue connecting to the server, please try again.")
            || text.contains("unexpected EOF")
            || text.contains("connection reset by peer")
            || text.contains("broken pipe")
            || text.contains("no such host")
            || text.contains("TLS handshake timeout")
            || text.contains("i/o timeout")
            || text.contains("context deadline exceeded")
            || text.contains("connection refused");
        if idle_timeout || network_issue {
            return Some(AntigravityTurnFailure {
                failure: json!({
                    "class": "transport_error",
                    "message": if idle_timeout {
                        "Antigravity timed out waiting for a response from the server. Retry this turn."
                    } else {
                        "There was a network issue connecting to Antigravity. Retry this turn."
                    },
                    "code": if idle_timeout { "STREAM_IDLE_TIMEOUT" } else { "NETWORK_ERROR" },
                    "retryable": true,
                }),
                thread_reusable: true,
                resume_with: reached_model.then_some("continue"),
            });
        }
        return Some(AntigravityTurnFailure {
            failure: json!({
                "class": "provider_error",
                "message": "Antigravity stopped this turn because of an error.",
            }),
            thread_reusable: true,
            resume_with: None,
        });
    };

    if is_invalid_media(text, &http_status, &message, &status) {
        return Some(AntigravityTurnFailure {
            failure: json!({
                "class": "provider_error",
                "message": "Antigravity's saved conversation contains empty or corrupted media and can no longer be sent to the model. The next message starts a fresh Antigravity session with this thread's context.",
                "code": "INVALID_MEDIA",
                "retryable": true,
            }),
            thread_reusable: false,
            resume_with: None,
        });
    }

    let http_num = http_status.parse::<u16>().unwrap_or(0);
    let rate_limited = http_status == "429" || status == "RESOURCE_EXHAUSTED";
    let transient_not_found = http_status == "404" && reached_model;
    Some(AntigravityTurnFailure {
        failure: json!({
            "class": if rate_limited { "usage_limit" } else { "provider_error" },
            "message": message.trim(),
            "code": status,
            "retryable": rate_limited || transient_not_found || http_num >= 500,
            "resetAt": extract_reset_timestamp(text),
        }),
        thread_reusable: true,
        resume_with: transient_not_found.then_some("continue"),
    })
}

/// Whether `agy`'s log says it aborted on a full disk. A Go stack dump can
/// follow the abort, and a log on the full disk stops before it.
pub fn log_shows_disk_full(log: &str) -> bool {
    let end = log.rfind("\nSIGABRT: abort").unwrap_or(log.len());
    let mut start = end.saturating_sub(8_192);
    while !log.is_char_boundary(start) {
        start += 1;
    }
    log[start..end].lines().any(|line| {
        let bytes = line.as_bytes();
        bytes.len() > 6
            && matches!(bytes[0], b'E' | b'W')
            && bytes[1..5].iter().all(u8::is_ascii_digit)
            && bytes[5] == b' '
            && line.contains(".go:")
            && [": no space left on device", ": database or disk is full"]
                .iter()
                .any(|reason| line.ends_with(reason))
    })
}

/// Detects disk-full aborts in Antigravity diagnostic logs.
pub fn is_storage_full_log(log_tail: &str) -> bool {
    log_tail.contains("no space left on device") || log_tail.contains("database or disk is full")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_quota_exhausted_and_rate_limits() {
        let quota = classify_turn_failure("refusal", None, false);
        assert_eq!(
            quota.as_ref().map(|f| f.failure["class"].as_str()),
            Some(Some("usage_limit"))
        );
        let rate = classify_turn_failure(
            "end_turn",
            Some("Error 429, Message: Too many requests, Status: RESOURCE_EXHAUSTED"),
            false,
        );
        assert_eq!(
            rate.as_ref().map(|f| f.failure["class"].as_str()),
            Some(Some("usage_limit"))
        );
        assert_eq!(
            rate.as_ref().map(|f| f.failure["retryable"].as_bool()),
            Some(Some(true))
        );
    }

    #[test]
    fn classifies_broken_thread_errors() {
        let sig = classify_turn_failure(
            "end_turn",
            Some("messages.2.content.0.thinking.signature: Field required"),
            false,
        );
        assert_eq!(sig.as_ref().map(|f| f.thread_reusable), Some(false));
        assert_eq!(
            sig.as_ref().map(|f| f.failure["code"].as_str()),
            Some(Some("INVALID_THINKING_SIGNATURE"))
        );
    }

    #[test]
    fn classifies_numeric_status_code_errors() {
        let err = classify_turn_failure(
            "end_turn",
            Some("\u{0012}D402 (code 402): insufficient credit balance, add credits to continue"),
            true,
        );
        assert_eq!(
            err.as_ref().map(|f| f.failure["code"].as_str()),
            Some(Some("402"))
        );
        assert_eq!(
            err.as_ref().map(|f| f.failure["message"].as_str()),
            Some(Some("insufficient credit balance, add credits to continue"))
        );
        assert_eq!(err.as_ref().map(|f| f.thread_reusable), Some(true));
        assert_eq!(
            err.as_ref().map(|f| f.failure["retryable"].as_bool()),
            Some(Some(false))
        );
    }
}
