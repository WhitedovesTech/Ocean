//! Codex errors: what `CodexAdapter.ts` keeps from an `error` notification, the
//! retry row it shows while Codex tries again, and the failure a turn ends with.

use std::collections::{HashMap, HashSet};

use chrono::{Local, NaiveDate, TimeDelta, TimeZone, Utc};
use serde_json::{Map, Value, json};

use super::stream::Scope;
use super::{CodexExactEmitter, DRIVER, TS};
use crate::{failure::provider_failure, ids};

/// What an `error` notification that Codex will not retry said.
#[derive(Clone)]
struct Notified {
    message: String,
    code: Option<String>,
    info: Value,
    failure: Value,
}

/// A retry Codex is in the middle of.
#[derive(Clone)]
struct Retry {
    /// Which notice this is, so a timer set for an older one does nothing.
    notice: u64,
    said: Notified,
    details: String,
    retry: Value,
    ordinal: u64,
    id: String,
    /// The turn the row stays with when another continues it.
    scope: Option<Scope>,
}

impl Failures {
    /// What an `error` notification said of a turn: its message, code and
    /// shown text.
    pub(super) fn notified_of(&self, turn_id: &str) -> Option<(String, Option<String>, String)> {
        let said = self.notified.get(turn_id)?;
        let shown = said.failure["message"].as_str().unwrap_or_default();
        Some((said.message.clone(), said.code.clone(), shown.to_string()))
    }

    pub(super) fn move_retry(&mut self, from: &str, to: &str) {
        if let Some(retry) = self.retries.remove(from) {
            self.retries.insert(to.to_string(), retry);
        }
    }
}

#[derive(Default)]
pub(super) struct Failures {
    notified: HashMap<String, Notified>,
    retries: HashMap<String, Retry>,
    /// Retry rows of a turn that already closed, each with its own place.
    recovered: HashMap<String, u32>,
    notices: u64,
    /// The account's allowance, as last reported.
    rate_limits: Value,
    /// Usage limit rows by provider thread, waiting for a reset time.
    limited: HashMap<String, Value>,
    /// A failed end held until the reset time has been asked for.
    held_terminal: Option<Value>,
    reset_read_wanted: bool,
    /// Turns settled here that Codex has yet to end.
    pub(super) orphaned: HashSet<String>,
    /// When Codex says the turn now ending finished.
    pub(super) failed_at: Option<i64>,
    /// Codex was given `TZ=UTC`, so its times are not local ones.
    pub(super) utc: bool,
    /// Retry budgets to start, by turn and notice.
    budgets: Vec<(String, u64)>,
}

fn now_seconds() -> i64 {
    Utc::now().timestamp()
}

fn info_code(info: &Value) -> Option<String> {
    match info {
        Value::String(code) => Some(code.clone()),
        Value::Object(object) => object.keys().next().cloned(),
        _ => None,
    }
}

/// The HTTP status carried by whichever kind of error this is.
fn http_status(info: &Value) -> Option<i64> {
    info.as_object()?.values().next()?["httpStatusCode"].as_i64()
}

fn exhaustion_status(info: &Value) -> Option<i64> {
    info["responseTooManyFailedAttempts"]["httpStatusCode"].as_i64()
}

fn is_usage_limit(code: Option<&str>, info: &Value) -> bool {
    matches!(code, Some("usageLimitExceeded" | "rateLimitExceeded"))
        || exhaustion_status(info) == Some(429)
}

fn terminal_class(info: &Value, code: Option<&str>) -> &'static str {
    if is_usage_limit(code, info) {
        return "usage_limit";
    }
    let transport = [
        "responseStreamDisconnected",
        "responseStreamConnectionFailed",
        "httpConnectionFailed",
    ]
    .iter()
    .find_map(|kind| info.as_object()?.get(*kind));
    match transport {
        Some(detail) if detail["httpStatusCode"].is_null() => "transport_error",
        _ => "provider_error",
    }
}

fn needs_evidence(info: &Value, code: Option<&str>) -> bool {
    code == Some("other")
        || code == Some("responseTooManyFailedAttempts") && exhaustion_status(info).is_none()
}

/// The last `attempt / max` a retry message names.
fn progress(message: &str) -> Option<(u64, u64)> {
    let bytes = message.as_bytes();
    let boundary = |at: usize| {
        at == 0 || at >= bytes.len() || {
            let word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
            word(bytes[at - 1]) != word(bytes[at])
        }
    };
    for (slash, _) in message.match_indices('/') {
        let head = message[..slash].trim_end();
        let tail = message[slash + 1..].trim_start();
        let start = head.len() - head.chars().rev().take_while(char::is_ascii_digit).count();
        let digits = tail.chars().take_while(char::is_ascii_digit).count();
        let end = message.len() - tail.len() + digits;
        if start == head.len() || digits == 0 || !boundary(start) || !boundary(end) {
            continue;
        }
        let attempt = head[start..].parse().ok().filter(|value| *value >= 1)?;
        let max = tail[..digits].parse().ok().filter(|value| *value >= 1)?;
        return Some((attempt, max));
    }
    None
}

/// The reset of the allowance windows that are used up, the latest of them,
/// leaving out any that had passed by `after`. `None` when nothing is used up,
/// or one of them says no time.
fn reset_at(snapshot: &Value, after: Option<i64>) -> Option<String> {
    if snapshot["limitId"]
        .as_str()
        .is_some_and(|id| !id.is_empty() && id != "codex")
    {
        return None;
    }
    let positions: Vec<&Value> = ["primary", "secondary"]
        .iter()
        .map(|position| &snapshot[*position])
        .filter(|window| window["usedPercent"].is_number())
        .collect();
    let individual = &snapshot["individualLimit"];
    let mut windows: Vec<(f64, &Value)> = positions
        .iter()
        .map(|window| {
            (
                window["usedPercent"].as_f64().unwrap_or_default(),
                &window["resetsAt"],
            )
        })
        .collect();
    // The monthly credit limit counts only when there is no plan window.
    if windows.is_empty()
        && let Some(remaining) = individual["remainingPercent"].as_f64()
    {
        windows.push((100.0 - remaining, &individual["resetsAt"]));
    }
    let mut latest: Option<i64> = None;
    for (used, resets) in windows {
        if used < 100.0 {
            continue;
        }
        let seconds = resets.as_i64().filter(|seconds| *seconds > 0)?;
        if after.is_some_and(|after| seconds <= after) {
            continue;
        }
        latest = latest.max(Some(seconds));
    }
    latest.map(|seconds| super::format_ms_iso(seconds * 1000))
}

/// The reset Codex writes into its error text, in its own local time: "Try
/// again at 3:37 PM." for today, else "try again at Nov 11th, 2026 3:37 PM.".
/// It is the only one left when a proxy strips the allowance. `failed_at`
/// fixes the date of today's form.
fn message_reset<Zone: TimeZone>(message: &str, failed_at: i64, zone: &Zone) -> Option<String> {
    let pattern = regex_lite::Regex::new(
        r"[Tt]ry again at (?:([A-Z][a-z]{2}) (\d{1,2})(?:st|nd|rd|th), (\d{4}) )?(\d{1,2}):(\d{2}) ([AP]M)\.",
    )
    .ok()?;
    let found = pattern.captures(message)?;
    let number = |index: usize| found.get(index)?.as_str().parse::<u32>().ok();
    let today = zone.timestamp_opt(failed_at, 0).single()?.date_naive();
    let date = match found.get(1) {
        None => today,
        Some(month) => {
            const MONTHS: [&str; 12] = [
                "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
            ];
            let month = MONTHS.iter().position(|known| *known == month.as_str())?;
            NaiveDate::from_ymd_opt(
                i32::try_from(number(3)?).ok()?,
                u32::try_from(month).ok()? + 1,
                number(2)?,
            )?
        }
    };
    let hour = number(4)? % 12 + if &found[6] == "PM" { 12 } else { 0 };
    let wall = date.and_hms_opt(hour, number(5)?, 0)?;
    // The repeated hour takes its later instant, so nothing resumes early; a
    // skipped one moves forward.
    let reset = match zone.from_local_datetime(&wall).latest() {
        Some(reset) => reset,
        None => zone
            .from_local_datetime(&(wall + TimeDelta::hours(1)))
            .latest()?,
    };
    // Codex drops the seconds, so the next minute is the first past the reset.
    let reset = reset.timestamp() + 60;
    (reset > failed_at).then(|| super::format_ms_iso(reset * 1000))
}

/// Notifications are partial: what they leave out keeps its value.
fn merge_rate_limits(previous: &mut Value, update: &Value) {
    if update["limitId"]
        .as_str()
        .is_some_and(|id| !id.is_empty() && id != "codex")
    {
        return;
    }
    let Some(update) = update.as_object() else {
        return;
    };
    let mut merged = previous.as_object().cloned().unwrap_or_default();
    merged.extend(
        update
            .iter()
            .map(|(key, value)| (key.clone(), value.clone())),
    );
    *previous = Value::Object(merged);
}

/// Rewords Codex managed-service errors whose raw upstream message exposes
/// internal terms. Matches `classifyCodexManagedError` in Node.
fn classify_codex_managed_error(mut failure: Value) -> Value {
    let message = failure["message"].as_str().unwrap_or_default();
    if message.contains("subscription sharing supports text, image, and file input.") {
        failure["message"] = json!(
            "ChatGPT sharing supports text, images, and files. Remove unsupported content or use another provider."
        );
    }
    failure
}

impl CodexExactEmitter {
    pub(super) fn on_error(&mut self, params: &Value) -> Vec<Value> {
        let turn_id = params["turnId"].as_str().unwrap_or_default().to_string();
        let Some(scope) = self.scope(&turn_id) else {
            return Vec::new();
        };
        let error = &params["error"];
        let info = error["codexErrorInfo"].clone();
        let code = info_code(&info);
        let message = error["message"].as_str().unwrap_or_default().to_string();
        let details = error["additionalDetails"]
            .as_str()
            .map(str::trim)
            .filter(|details| !details.is_empty());
        let shown = details.unwrap_or(&message);
        if params["willRetry"] != true {
            let failure = classify_codex_managed_error(provider_failure(
                Some(shown),
                code.as_deref(),
                terminal_class(&info, code.as_deref()),
                None,
            ));
            self.failures.notified.insert(
                turn_id,
                Notified {
                    message,
                    code,
                    info,
                    failure,
                },
            );
            return Vec::new();
        }
        let previous = self.failures.retries.get(&turn_id).cloned();
        let named = progress(&message);
        let attempt = named.map_or_else(
            || {
                previous
                    .as_ref()
                    .map_or(0, |retry| retry.retry["attempt"].as_u64().unwrap_or(0))
                    + 1
            },
            |(attempt, _)| attempt,
        );
        let class = if is_usage_limit(code.as_deref(), &info) {
            "usage_limit"
        } else if code
            .as_deref()
            .is_some_and(|code| code.starts_with("http") || code.starts_with("responseStream"))
        {
            "transport_error"
        } else {
            "provider_error"
        };
        let failure = classify_codex_managed_error(provider_failure(
            Some(shown),
            code.as_deref(),
            class,
            Some(true),
        ));
        let key = self.failure_key(&turn_id);
        let ordinal = match &previous {
            Some(retry) => retry.ordinal,
            None => self.ordinal_in(&turn_id, &key),
        };
        let id = previous.map_or_else(
            || {
                let recovered = self.failures.recovered.contains_key(&turn_id);
                let item = if recovered {
                    key
                } else {
                    format!("terminal-failure:{}", scope.provider_turn_id)
                };
                ids::turn_item_from_item(DRIVER, &item)
            },
            |retry| retry.id,
        );
        self.failures.notices += 1;
        let retry = Retry {
            notice: self.failures.notices,
            details: details.map_or_else(
                || message.clone(),
                |_| {
                    error["additionalDetails"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string()
                },
            ),
            retry: json!({
                "attempt": attempt,
                "maxAttempts": named.map(|(_, max)| max),
                "retryDelayMs": null,
            }),
            said: Notified {
                message,
                code,
                info,
                failure,
            },
            ordinal,
            id,
            scope: None,
        };
        self.failures.budgets.push((turn_id.clone(), retry.notice));
        let rate_limited = http_status(&retry.said.info) == Some(429);
        self.failures.retries.insert(turn_id.clone(), retry);
        let mut row = self.retry_row(&turn_id, "running");
        if rate_limited && let Some(row) = row.as_mut() {
            row["rateLimited"] = json!(true);
        }
        row.into_iter().collect()
    }

    /// The retry row of a turn about to be continued. A replacement keeps the
    /// first one's place, turn and deadline.
    pub(super) fn begin_retry(
        &mut self,
        turn_id: &str,
        (message, code, info, failure): (String, Option<String>, Value, Value),
        retry: Value,
        (ordinal, id): (u64, String),
    ) {
        let previous = self.failures.retries.get(turn_id).cloned();
        let scope = previous
            .as_ref()
            .and_then(|previous| previous.scope.clone())
            .or_else(|| self.scope(turn_id));
        self.failures.notified.remove(turn_id);
        let notice = match &previous {
            Some(previous) => previous.notice,
            None => {
                self.failures.notices += 1;
                self.failures
                    .budgets
                    .push((turn_id.to_string(), self.failures.notices));
                self.failures.notices
            }
        };
        self.failures.retries.insert(
            turn_id.to_string(),
            Retry {
                notice,
                details: message.clone(),
                retry,
                ordinal: previous
                    .as_ref()
                    .map_or(ordinal, |previous| previous.ordinal),
                id: previous.map_or(id, |previous| previous.id),
                said: Notified {
                    message,
                    code,
                    info,
                    failure,
                },
                scope,
            },
        );
    }

    /// The key of the turn's failure row, a new one after each recovery.
    pub(super) fn failure_key(&self, turn_id: &str) -> String {
        let provider_turn = self
            .scope(turn_id)
            .map_or_else(String::new, |scope| scope.provider_turn_id);
        match self.failures.recovered.get(turn_id) {
            Some(count) => format!("terminal-failure:{provider_turn}:{count}"),
            None => format!("terminal-failure:{provider_turn}"),
        }
    }

    pub(super) fn retry_row(&self, turn_id: &str, status: &str) -> Option<Value> {
        let retry = self.failures.retries.get(turn_id)?;
        let scope = retry.scope.clone().or_else(|| self.scope(turn_id))?;
        let failure = &retry.said.failure;
        let title = match status {
            "running" => "Provider retry",
            "completed" => "Provider recovered",
            "failed" if failure["class"] == "usage_limit" => "Usage limit reached",
            "failed" => "Provider error",
            _ => "Provider retry stopped",
        };
        let done = status != "running";
        Some(json!({
            "type": "turn_item.updated",
            "driver": DRIVER,
            "turnItem": {
                "id": retry.id,
                "threadId": scope.app_thread_id,
                "runId": scope.run_id,
                "nodeId": scope.root_node_id,
                "providerThreadId": scope.provider_thread_id,
                "providerTurnId": scope.provider_turn_id,
                "nativeItemRef": null,
                "parentItemId": null,
                "ordinal": retry.ordinal,
                "status": status,
                "title": title,
                "startedAt": TS,
                "completedAt": if done { json!(TS) } else { Value::Null },
                "updatedAt": TS,
                "type": "error",
                "failure": failure,
                "retry": retry.retry,
            }
        }))
    }

    /// Output arriving proves a pending retry got through.
    pub(super) fn retry_recovered(&mut self, turn_id: &str) -> Option<Value> {
        let row = self.retry_row(turn_id, "completed")?;
        self.failures.retries.remove(turn_id);
        *self
            .failures
            .recovered
            .entry(turn_id.to_string())
            .or_default() += 1;
        Some(row)
    }

    /// The retry row of a turn ending otherwise than failed; a child's always.
    pub(super) fn retry_ended(
        &mut self,
        turn_id: &str,
        status: &str,
        child: bool,
    ) -> Option<Value> {
        let row = (status != "failed" || child)
            .then(|| self.retry_row(turn_id, status))
            .flatten();
        if row.is_some() {
            self.failures.retries.remove(turn_id);
        }
        row
    }

    /// `turn.terminal` of a root turn. `None` while the reset of a usage limit
    /// is still to be asked for.
    pub(super) fn terminal(&mut self, turn_id: &str, status: &str, error: &Value) -> Option<Value> {
        let notified = self.failures.notified.remove(turn_id);
        let retry = self.failures.retries.remove(turn_id);
        let recovered = self.failures.recovered.contains_key(turn_id);
        let key = self.failure_key(turn_id);
        self.failures.recovered.remove(turn_id);
        let mut terminal = Map::new();
        terminal.insert("type".into(), json!("turn.terminal"));
        terminal.insert("driver".into(), json!(DRIVER));
        terminal.insert("providerThreadId".into(), json!(self.provider_thread_id));
        terminal.insert("providerTurnId".into(), json!(self.turn_id));
        terminal.insert("runOrdinal".into(), json!(self.run_ordinal));
        terminal.insert("status".into(), json!(status));
        terminal.insert("threadDisposition".into(), json!("reusable"));
        if let Some((_, reason)) = self.hook_stop.take_if(|(turn, _)| turn == turn_id) {
            terminal.insert("reason".into(), json!(reason));
        }
        if status != "failed" {
            terminal.insert("failure".into(), Value::Null);
            return Some(Value::Object(terminal));
        }
        let turn_message = error["message"].as_str();
        let info = &error["codexErrorInfo"];
        let code = info_code(info);
        let class = terminal_class(info, code.as_deref());
        let decided = code.is_some() && !needs_evidence(info, code.as_deref());
        let previous = notified
            .as_ref()
            .or_else(|| retry.as_ref().map(|retry| &retry.said));
        let same = previous.filter(|previous| {
            turn_message.is_none_or(|message| message == previous.message)
                && (code.is_none() || code == previous.code)
                && (!decided || previous.failure["class"] == class)
        });
        let mut failure = same.map_or_else(
            || {
                classify_codex_managed_error(provider_failure(
                    turn_message,
                    code.as_deref(),
                    class,
                    None,
                ))
            },
            |previous| previous.failure.clone(),
        );
        // Codex can report an exhausted stream as `other` with the same details.
        let failure_code = failure["code"].as_str().map(String::from);
        let vague = |said: &Notified| {
            said.failure["class"] == "transport_error"
                || needs_evidence(&said.info, said.code.as_deref())
        };
        if needs_evidence(info, failure_code.as_deref())
            && failure["class"] == "provider_error"
            && notified.as_ref().is_none_or(vague)
            && (retry.as_ref().is_some_and(|retry| {
                turn_message == Some(retry.details.as_str())
                    && terminal_class(&retry.said.info, retry.said.code.as_deref())
                        == "transport_error"
            }) || notified.as_ref().is_some_and(|said| {
                said.failure["class"] == "transport_error"
                    && turn_message == Some(said.message.as_str())
            }))
        {
            failure["class"] = json!("transport_error");
        }
        let matches_notice = previous.filter(|previous| {
            same.is_some()
                || !decided
                    && (turn_message == Some(previous.message.as_str())
                        || turn_message == previous.failure["message"].as_str())
        });
        let http = http_status(info)
            .or_else(|| matches_notice.and_then(|previous| http_status(&previous.info)));
        if http == Some(429) {
            terminal.insert("rateLimited".into(), json!(true));
        }
        let ordinal = self.ordinal_in(turn_id, &key);
        terminal.insert("failureItemOrdinal".into(), json!(ordinal));
        if recovered {
            terminal.insert(
                "failureItemId".into(),
                json!(ids::turn_item_from_item(DRIVER, &key)),
            );
        }
        if let Some(retry) = &retry {
            terminal.insert("retry".into(), retry.retry.clone());
            terminal.insert("retryStartedAt".into(), json!(TS));
        }
        let usage_limit = failure["class"] == "usage_limit";
        let reset = usage_limit
            .then(|| {
                let failed_at = self.failures.failed_at.unwrap_or_else(now_seconds);
                let message = failure["message"].as_str().unwrap_or_default();
                reset_at(&self.failures.rate_limits, Some(failed_at)).or_else(|| {
                    match self.failures.utc {
                        true => message_reset(message, failed_at, &Utc),
                        false => message_reset(message, failed_at, &Local),
                    }
                })
            })
            .flatten();
        if usage_limit {
            failure["resetAt"] = json!(reset);
        }
        terminal.insert("failure".into(), failure);
        let terminal = Value::Object(terminal);
        if usage_limit && reset.is_none() {
            self.failures.held_terminal = Some(terminal);
            self.failures.reset_read_wanted = true;
            return None;
        }
        self.remember_limit(&terminal);
        Some(terminal)
    }

    /// Keeps the row of a usage limit so a later reset time can be added.
    fn remember_limit(&mut self, terminal: &Value) {
        if terminal["failure"]["class"] != "usage_limit" {
            return;
        }
        let failure = &terminal["failure"];
        let item = json!({
            "id": terminal["failureItemId"].as_str().map_or_else(
                || {
                    let provider_turn = terminal["providerTurnId"].as_str().unwrap_or_default();
                    ids::turn_item_from_item(
                        DRIVER,
                        &format!("terminal-failure:{provider_turn}"),
                    )
                },
                String::from,
            ),
            "threadId": self.app_thread_id,
            "runId": self.current_run_id(),
            "nodeId": self.current_root_node_id(),
            "providerThreadId": terminal["providerThreadId"],
            "providerTurnId": terminal["providerTurnId"],
            "nativeItemRef": null,
            "parentItemId": null,
            "ordinal": terminal["failureItemOrdinal"],
            "status": "failed",
            "title": "Usage limit reached",
            "startedAt": TS,
            "completedAt": TS,
            "updatedAt": TS,
            "type": "error",
            "failure": failure,
        });
        let thread = terminal["providerThreadId"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        self.failures.limited.insert(thread, item);
    }

    /// Whether the host must now ask for the allowance.
    pub(crate) fn take_reset_read(&mut self) -> bool {
        std::mem::take(&mut self.failures.reset_read_wanted)
    }

    /// The held end, once `account/rateLimits/read` answered or failed.
    pub(crate) fn reset_read(&mut self, response: &Value) -> Vec<Value> {
        let read = &response["rateLimitsByLimitId"]["codex"];
        let read = if read.is_null() {
            &response["rateLimits"]
        } else {
            read
        };
        merge_rate_limits(&mut self.failures.rate_limits, read);
        let Some(mut terminal) = self.failures.held_terminal.take() else {
            return Vec::new();
        };
        if terminal["failure"]["resetAt"].is_null() {
            terminal["failure"]["resetAt"] = json!(reset_at(&self.failures.rate_limits, None));
        }
        self.remember_limit(&terminal);
        vec![terminal]
    }

    pub(super) fn rate_limits_updated(&mut self, params: &Value) -> Vec<Value> {
        merge_rate_limits(&mut self.failures.rate_limits, &params["rateLimits"]);
        let Some(reset) = reset_at(&self.failures.rate_limits, None) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for item in self.failures.limited.values_mut() {
            if item["failure"]["resetAt"].is_null() {
                item["failure"]["resetAt"] = json!(reset);
                out.push(json!({
                    "type": "turn_item.updated", "driver": DRIVER, "turnItem": item,
                }));
            }
        }
        out
    }

    /// Retry budgets to start since the last call.
    pub(crate) fn take_retry_budgets(&mut self) -> Vec<(String, u64)> {
        std::mem::take(&mut self.failures.budgets)
    }

    /// Fails a turn whose retry ran out of time, unless a later notice or
    /// output replaced it. The host then interrupts the native turn.
    pub(crate) fn retry_expired(&mut self, turn_id: &str, notice: u64) -> Option<Vec<Value>> {
        // A continued turn carries its retry, and its deadline, along.
        let (turn_id, retry) = self
            .failures
            .retries
            .iter()
            .find(|(_, retry)| retry.notice == notice)
            .map(|(id, retry)| (id.clone(), retry))
            .filter(|(id, _)| id == turn_id || self.native_turn_id == *id)?;
        let turn_id = turn_id.as_str();
        let mut said = retry.said.clone();
        said.failure["retryable"] = json!(false);
        self.failures
            .notified
            .entry(turn_id.to_string())
            .or_insert(said);
        let events = self.handle_frame(&json!({
            "method": "turn/completed",
            "params": {
                "threadId": self.root_native_thread_id,
                "turn": { "id": turn_id, "status": "failed" },
            },
        }));
        self.failures.orphaned.insert(turn_id.to_string());
        Some(events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_progress_and_resets() {
        assert_eq!(progress("Reconnecting... 2/5"), Some((2, 5)));
        assert_eq!(progress("retry 12 / 30 now"), Some((12, 30)));
        assert_eq!(progress("see v1/2x"), None);
        assert_eq!(progress("0/5"), None);
        let used = |primary: Value| reset_at(&json!({ "primary": primary }), None);
        assert_eq!(used(json!({ "usedPercent": 99, "resetsAt": 10 })), None);
        assert_eq!(used(json!({ "usedPercent": 100 })), None);
        assert_eq!(
            used(json!({ "usedPercent": 100, "resetsAt": 60 })).as_deref(),
            Some("1970-01-01T00:01:00.000Z")
        );
        // 1_767_225_600 is 2026-01-01T00:00:00Z.
        let said = |message: &str| message_reset(message, 1_767_225_600, &Utc);
        assert_eq!(
            said("Try again at 3:37 PM.").as_deref(),
            Some("2026-01-01T15:38:00.000Z")
        );
        assert_eq!(
            said("or try again at Nov 11th, 2026 12:05 AM.").as_deref(),
            Some("2026-11-11T00:06:00.000Z")
        );
        assert_eq!(said("Try again at Nov 11th, 2025 3:37 PM."), None);
        assert_eq!(said("Try again later."), None);
    }

    #[test]
    fn rewords_subscription_sharing_input_error() {
        let raw = provider_failure(
            Some("subscription sharing supports text, image, and file input."),
            Some("other"),
            "provider_error",
            Some(false),
        );
        let classified = classify_codex_managed_error(raw);
        assert_eq!(
            classified["message"],
            "ChatGPT sharing supports text, images, and files. Remove unsupported content or use another provider."
        );
        let unrelated = classify_codex_managed_error(provider_failure(
            Some("network timeout"),
            None,
            "transport_error",
            None,
        ));
        assert_eq!(unrelated["message"], "network timeout");
    }
}
