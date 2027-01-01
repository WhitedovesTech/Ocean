//! The plan limits a turn ran into, and when the run can be resumed, as
//! `ClaudeAdapter.ts` keeps them.

use std::collections::{BTreeSet, HashSet};

use serde_json::{Value, json};

/// A window further off than this is not counted down.
const MAX_WAIT_MS: i64 = 30 * 24 * 60 * 60 * 1000;

#[derive(Default)]
pub(super) struct Limits {
    /// Blocked windows and when each resets, in the order they were reported.
    blocked: Vec<(String, Option<String>)>,
    /// Whether the latest reply was refused for a limit, and which if it said.
    refused: Option<Option<(String, Option<String>)>>,
    rejected: BTreeSet<String>,
    announced: HashSet<String>,
}

pub(super) struct Notice {
    pub key: String,
    pub said: String,
}

fn overage_allowed(info: &Value) -> bool {
    matches!(
        info["overageStatus"].as_str(),
        Some("allowed" | "allowed_warning")
    ) || info["isUsingOverage"] == true
        || info["overageInUse"] == true
}

fn reset_time(resets_at: &Value) -> Option<String> {
    let seconds = resets_at.as_i64().filter(|seconds| *seconds > 0)?;
    let at = chrono::DateTime::from_timestamp(seconds, 0)?;
    Some(at.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
}

fn wait(wait_ms: i64) -> String {
    let minutes = (wait_ms + 59_999) / 60_000;
    match (minutes / 60, minutes % 60) {
        (0, minutes) => format!("{minutes}m"),
        (hours, 0) => format!("{hours}h"),
        (hours, minutes) => format!("{hours}h {minutes}m"),
    }
}

fn describe(info: &Value) -> String {
    let window = match info["rateLimitType"].as_str() {
        Some("five_hour") => "5-hour ",
        Some("seven_day") => "7-day ",
        Some("seven_day_opus") => "7-day Opus ",
        Some("seven_day_sonnet") => "7-day Sonnet ",
        Some("seven_day_overage_included") => "7-day model ",
        Some("overage") => "overage ",
        _ => "",
    };
    let now = chrono::Utc::now().timestamp_millis();
    let left = info["resetsAt"]
        .as_i64()
        .map(|seconds| seconds * 1000 - now)
        .filter(|left| *left > 0 && *left <= MAX_WAIT_MS);
    format!(
        "Claude usage limit reached. This turn is paused until the {window}limit resets{}.",
        left.map_or_else(String::new, |left| format!(" in {}", wait(left)))
    )
}

impl Limits {
    /// Takes a `rate_limit_info`; a window that newly blocks is announced.
    pub(super) fn report(&mut self, info: &Value) -> Option<Notice> {
        let kind = info["rateLimitType"].as_str().unwrap_or("unknown");
        let overage = overage_allowed(info);
        if info["status"] == "rejected" && !overage {
            self.rejected.insert(kind.to_string());
            let reset = reset_time(&info["resetsAt"]);
            match self.blocked.iter_mut().find(|(known, _)| known == kind) {
                Some(known) => known.1 = reset,
                None => self.blocked.push((kind.to_string(), reset)),
            }
            let resets_at = info["resetsAt"]
                .as_i64()
                .map_or_else(|| "unknown".to_string(), |at| at.to_string());
            let key = format!("{kind}:{resets_at}");
            return self.announced.insert(key.clone()).then(|| Notice {
                key,
                said: describe(info),
            });
        }
        if overage || matches!(info["status"].as_str(), Some("allowed" | "allowed_warning")) {
            self.rejected.remove(kind);
            self.blocked.retain(|(known, _)| known != kind);
        }
        None
    }

    /// A reply of the main conversation, which may say a limit refused it.
    pub(super) fn replied(&mut self, frame: &Value) {
        if !frame["parent_tool_use_id"].is_null() {
            return;
        }
        if frame["error"] != "rate_limit" {
            self.refused = None;
            return;
        }
        let info = &frame["api_error_params"]["rate_limit_info"];
        let named = (info.is_object() && !overage_allowed(info)).then(|| {
            let kind = info["rateLimitType"].as_str().unwrap_or("unknown");
            (kind.to_string(), reset_time(&info["resetsAt"]))
        });
        self.refused = Some(named);
    }

    /// Whether a limit is why the turn ended as `result` says.
    pub(super) fn stopped(&self, result: &Value) -> bool {
        (!self.rejected.is_empty() || self.refused.is_some())
            && (result["subtype"] != "success"
                || result["api_error_status"].is_null()
                || result["api_error_status"] == 429)
            && (result["terminal_reason"].is_null()
                || result["terminal_reason"] == "api_error"
                || result["terminal_reason"] == "blocking_limit")
    }

    /// Every window that holds the turn, with the one the reply named.
    fn holding(&self) -> Vec<(String, Option<String>)> {
        let mut limits = self.blocked.clone();
        if let Some(Some((kind, reset))) = &self.refused
            && !limits.iter().any(|(known, _)| known == kind)
        {
            limits.push((kind.clone(), reset.clone()));
        }
        limits
    }

    /// When the turn can be resumed: the latest of the windows that hold it,
    /// none when one of them does not say.
    pub(super) fn reset_at(&self) -> Value {
        let limits = self.holding();
        if limits.iter().any(|(_, reset)| reset.is_none()) {
            return Value::Null;
        }
        json!(limits.into_iter().filter_map(|(_, reset)| reset).max())
    }

    /// Node's `modelCooldown`: a window of one model, or an account window
    /// with no time to resume at, keeps that model from new work.
    pub(super) fn cooldown(&self) -> Option<Value> {
        let mut model: Option<String> = None;
        let mut window = None;
        let mut account: Option<Option<String>> = None;
        for (kind, reset) in self.holding() {
            if kind == "model" || kind.starts_with("seven_day_") {
                if reset.is_some() && reset > model {
                    window = matches!(kind.as_str(), "seven_day_opus" | "seven_day_sonnet")
                        .then_some(kind);
                    model = reset;
                }
            } else if account.as_ref().is_none_or(Option::is_none)
                || (reset.is_some() && Some(&reset) > account.as_ref())
            {
                account = Some(reset);
            }
        }
        let resumable = !self.reset_at().is_null();
        let account_holds = account.as_ref().is_some_and(Option::is_some) && !resumable;
        if model.is_none() && !account_holds {
            return None;
        }
        let mut cooldown = json!({ "resetAt": model });
        if let Some(window) = window {
            cooldown["windowId"] = json!(window);
        }
        if let Some(account) = account {
            cooldown["accountResetAt"] = json!(account);
        }
        Some(cooldown)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_model_window_cools_that_model_and_an_account_one_only_without_a_time() {
        let limit = |kind: &str, resets_at: Value| json!({ "status": "rejected", "rateLimitType": kind, "resetsAt": resets_at });
        let mut limits = Limits::default();
        limits.report(&limit("five_hour", json!(4_000_000_000_u64)));
        assert_eq!(limits.cooldown(), None);
        limits.report(&limit("seven_day_opus", json!(4_100_000_000_u64)));
        assert_eq!(
            limits.cooldown(),
            Some(json!({
                "resetAt": "2099-12-03T16:53:20.000Z",
                "windowId": "seven_day_opus",
                "accountResetAt": "2096-10-02T07:06:40.000Z",
            }))
        );
    }
}
