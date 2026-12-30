//! What Linear and Jira share (`IssueTracker.ts`, `IssueTrackerHostLive.ts`):
//! their stored credentials, their refusals and how Settings describes them.

use std::sync::LazyLock;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};

use crate::{
    github_client::{self, Answer},
    secret_store,
    state::AppState,
};

/// Why a tracker did not answer, in the words Node uses.
pub(crate) struct Failure {
    pub reason: &'static str,
    pub detail: String,
    pub retry_at: Option<i64>,
}

impl Failure {
    pub fn new(reason: &'static str, detail: impl Into<String>) -> Self {
        Self {
            reason,
            detail: detail.into(),
            retry_at: None,
        }
    }

    pub fn failed(detail: impl Into<String>) -> Self {
        Self::new("failed", detail)
    }

    pub fn unauthenticated(detail: impl Into<String>) -> Self {
        Self::new("unauthenticated", detail)
    }
}

pub(crate) type Read<T> = Result<T, Failure>;

/// What a tracker says about a credential it accepts.
pub(crate) struct Probe {
    pub account: String,
    pub workspace: Option<String>,
    pub scopes: Vec<Value>,
}

/// A token and the fields saved beside it, in the order the tracker asks them.
pub(crate) struct Credential {
    pub token: String,
    pub fields: Vec<(String, String)>,
}

impl Credential {
    pub fn field(&self, key: &str) -> &str {
        self.fields
            .iter()
            .find(|(name, _)| name == key)
            .map_or("", |(_, value)| value)
    }

    /// A key alone is stored as itself; one with fields as JSON, written as
    /// Node writes it so either server can tell the same credential.
    pub fn encode(&self) -> Vec<u8> {
        if self.fields.is_empty() {
            return self.token.clone().into_bytes();
        }
        let text = |value: &str| Value::String(value.to_string()).to_string();
        let fields: Vec<String> = self
            .fields
            .iter()
            .map(|(name, value)| format!("{}:{}", text(name), text(value)))
            .collect();
        format!(
            "{{\"token\":{},\"fields\":{{{}}}}}",
            text(&self.token),
            fields.join(",")
        )
        .into_bytes()
    }

    pub fn decode(bytes: &[u8]) -> Self {
        let stored = serde_json::from_slice::<Value>(bytes)
            .ok()
            .and_then(|stored| {
                let fields = stored["fields"].as_object()?;
                Some(Self {
                    token: stored["token"].as_str()?.to_string(),
                    fields: fields
                        .iter()
                        .map(|(name, value)| Some((name.clone(), value.as_str()?.to_string())))
                        .collect::<Option<_>>()?,
                })
            });
        stored.unwrap_or_else(|| Self {
            token: String::from_utf8_lossy(bytes).into_owned(),
            fields: Vec::new(),
        })
    }

    pub fn fields_value(&self) -> Value {
        Value::Object(
            self.fields
                .iter()
                .map(|(name, value)| (name.clone(), json!(value)))
                .collect(),
        )
    }
}

pub(crate) fn secret_name(tracker: &str, account: Option<&str>) -> String {
    let kind = URL_SAFE_NO_PAD.encode(tracker);
    match account {
        Some(id) => format!("issue-tracker-{kind}-account-{id}-token"),
        None => format!("issue-tracker-{kind}-token"),
    }
}

/// The saved credential of one of a tracker's accounts.
pub(crate) fn stored(
    state: &AppState,
    tracker: &str,
    account: Option<&str>,
) -> Read<Option<Credential>> {
    secret_store::get(state, &secret_name(tracker, account))
        .map(|bytes| bytes.map(|bytes| Credential::decode(&bytes)))
        .map_err(|_| Failure::failed("The stored credential could not be read."))
}

/// Where a standalone tracker's issues are listed under.
pub(crate) fn host(tracker: &str) -> Option<&'static str> {
    match tracker {
        "linear" => Some("linear.app"),
        "jira" => Some("atlassian.net"),
        _ => None,
    }
}

pub(crate) fn capabilities(tracker: &str) -> Value {
    let jira = tracker == "jira";
    let mut capabilities = json!({"create": true, "edit": true, "comment": true, "labels": true,
        "assignees": true, "reactions": !jira, "templates": !jira, "linkedPullRequests": !jira,
        "events": true, "search": true});
    if jira {
        capabilities["internalComments"] = json!(true);
    }
    capabilities
}

static HTTPS_AGENT: LazyLock<ureq::Agent> = LazyLock::new(|| github_client::agent(true));
static HTTP_AGENT: LazyLock<ureq::Agent> = LazyLock::new(|| github_client::agent(false));

/// One HTTPS request to a tracker.
pub(crate) fn send(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
) -> Option<Answer> {
    github_client::over_http(&HTTPS_AGENT, method, url, headers, body, 8 * 1024 * 1024)
        .filter(|answer| !answer.truncated)
}

/// One request to Linear. Plain HTTP is allowed only when `OCEAN_LINEAR_API_URL`
/// explicitly names an `http://` endpoint.
pub(crate) fn send_linear(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
) -> Option<Answer> {
    let allow_http = std::env::var("OCEAN_LINEAR_API_URL")
        .ok()
        .is_some_and(|configured| configured.starts_with("http://"));
    let agent = if allow_http {
        &HTTP_AGENT
    } else {
        &HTTPS_AGENT
    };
    github_client::over_http(agent, method, url, headers, body, 8 * 1024 * 1024)
        .filter(|answer| !answer.truncated)
}
