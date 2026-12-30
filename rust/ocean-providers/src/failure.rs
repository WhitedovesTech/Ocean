//! `makeProviderFailure`: how every provider error is worded, bounded and
//! cleared of secrets before it is stored or shown.

use std::sync::LazyLock;

use regex_lite::{Captures, Regex};
use serde_json::{Value, json};
use unicode_segmentation::UnicodeSegmentation;

const MESSAGE_LIMIT: usize = 4_096;
const CODE_LIMIT: usize = 128;
const DEFAULT_MESSAGE: &str = "Provider turn failed.";
const TOO_LARGE: &str = "This thread's request is too large for the provider (HTTP 413), so retrying fails the same way. Start a fresh session with /clear, or continue in a new thread.";

/// Names whose values are secrets wherever they appear.
const SECRET_NAME: &str =
    "(?:access[_-]?token|api[_-]?key|authorization|credential|password|secret|token)";

fn pattern(expression: &str) -> Option<Regex> {
    Regex::new(expression).ok()
}

static TOO_LARGE_STATUS: LazyLock<Option<Regex>> =
    LazyLock::new(|| pattern(r"(?i)^\s*(?:(?:API Error|Error|HTTP|status)(?:\s*:)?\s*)?413\b"));
static TOO_LARGE_REASON: LazyLock<Option<Regex>> =
    LazyLock::new(|| pattern(r"\b(?:Request Entity|Payload|Content) Too Large\b"));
static REDACTIONS: LazyLock<[Option<Regex>; 4]> = LazyLock::new(|| {
    [
        pattern(r"(?i)\b(Bearer|Basic)\s+[^\s,;]+"),
        pattern(&format!(
            r#"(?i)(["'][\w-]*{SECRET_NAME}["']\s*:\s*["'])[^"']*(["'])"#
        )),
        pattern(&format!(
            r#"(?i)(^|[^\w-])([\w-]*{SECRET_NAME}\b\s*[:=]\s*)(?:"[^"]*"|'[^']*'|[^\s,;]+)"#
        )),
        pattern(r"\bsk-[A-Za-z0-9_-]{16,}\b"),
    ]
});
static URL: LazyLock<Option<Regex>> = LazyLock::new(|| pattern(r#"(?i)\bhttps?://[^\s<>"']+"#));

/// A URL without its credentials, query and fragment.
fn redact_url(found: &str) -> String {
    let url = found.trim_end_matches([')', ',', '.', ';', '!', '?']);
    let trailing = &found[url.len()..];
    let Some((scheme, rest)) = url.split_once("://") else {
        return "[REDACTED_URL]".into();
    };
    let scheme = scheme.to_ascii_lowercase();
    let end = rest.find(['/', '?', '#', '\\']).unwrap_or(rest.len());
    let (authority, after) = rest.split_at(end);
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host)
        .to_ascii_lowercase();
    let default_port = if scheme == "https" { ":443" } else { ":80" };
    let host = host.strip_suffix(default_port).unwrap_or(&host);
    if host.is_empty() {
        return "[REDACTED_URL]".into();
    }
    let path = after.split(['?', '#']).next().unwrap_or_default();
    let path = if path.is_empty() { "/" } else { path };
    format!("{scheme}://{host}{path}{trailing}")
}

fn redact(value: &str) -> String {
    let mut text: String = value
        .chars()
        .map(|c| match c {
            '\0'..='\u{8}' | '\u{b}' | '\u{c}' | '\u{e}'..='\u{1f}' | '\u{7f}' => ' ',
            other => other,
        })
        .collect();
    if let Some(url) = URL.as_ref() {
        text = url
            .replace_all(&text, |found: &Captures<'_>| redact_url(&found[0]))
            .into_owned();
    }
    let replacements = [
        "$1 [REDACTED]",
        "$1[REDACTED]$2",
        "$1$2[REDACTED]",
        "[REDACTED]",
    ];
    for (expression, replacement) in REDACTIONS.iter().zip(replacements) {
        if let Some(expression) = expression {
            text = expression.replace_all(&text, replacement).into_owned();
        }
    }
    text.trim().to_string()
}

/// Redacted and no longer than `limit` UTF-16 units, cut between characters.
fn bounded(value: &str, limit: usize) -> String {
    let text = redact(value);
    if text.encode_utf16().count() <= limit {
        return text;
    }
    let mut units = 0;
    let mut kept: String = text
        .graphemes(true)
        .take_while(|grapheme| {
            units += grapheme.encode_utf16().count();
            units < limit
        })
        .collect();
    kept.push('…');
    kept
}

/// An `OrchestrationV2ProviderFailure`.
pub(crate) fn provider_failure(
    message: Option<&str>,
    code: Option<&str>,
    class: &str,
    retryable: Option<bool>,
) -> Value {
    let too_large = message.is_some_and(|message| {
        [&TOO_LARGE_STATUS, &TOO_LARGE_REASON]
            .iter()
            .any(|expression| expression.as_ref().is_some_and(|e| e.is_match(message)))
    });
    let raw = match message {
        _ if too_large => TOO_LARGE,
        Some(message) => message,
        None => DEFAULT_MESSAGE,
    };
    let message = Some(bounded(raw, MESSAGE_LIMIT))
        .filter(|message| !message.is_empty())
        .unwrap_or_else(|| DEFAULT_MESSAGE.to_string());
    let code = code
        .map(|code| bounded(code, CODE_LIMIT))
        .filter(|code| !code.is_empty());
    json!({
        "class": class,
        "message": message,
        "code": code,
        "retryable": if too_large { Some(false) } else { retryable },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_secrets_out_of_messages() {
        let message = |text: &str| {
            provider_failure(Some(text), None, "provider_error", None)["message"].clone()
        };
        for (input, expected) in [
            (
                "failed: https://me:pw@Example.com:443?key=1#x.",
                "failed: https://example.com/.",
            ),
            (
                "Authorization: Bearer abc.def",
                "Authorization: [REDACTED] [REDACTED]",
            ),
            (r#"{"api_key": "xyz"}"#, r#"{"api_key": "[REDACTED]"}"#),
            (
                "OPENAI_API_KEY=abc123, next",
                "OPENAI_API_KEY=[REDACTED], next",
            ),
            ("key sk-ABCDEFGHIJKLMNOPQRS used", "key [REDACTED] used"),
            ("Error: 413", TOO_LARGE),
        ] {
            assert_eq!(message(input), expected, "{input}");
        }
    }
}
