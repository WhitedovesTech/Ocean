//! Pure auto-settlement decision rules, matching Node's
//! `orchestration-v2/ThreadSettlementService.ts` (including
//! `sidebarAutoSettleKeepPullRequests`).

use serde_json::{Value, json};

const DAY_MS: i64 = 24 * 60 * 60 * 1_000;
const QUEUED_TURN_START_GRACE_MS: i64 = 2 * 60 * 1_000;
const PULL_REQUEST_WATCH_TASK_ID: &str = "pull-request-watch:";

/// GitHub writes its dates without milliseconds, which the parser needs.
fn parse_ms(value: &Value) -> Option<i64> {
    let value = value.as_str()?;
    match value.strip_suffix('Z') {
        Some(seconds) if seconds.len() == 19 => {
            crate::time::parse_iso_utc_ms(&format!("{seconds}.000Z"))
        }
        _ => crate::time::parse_iso_utc_ms(value),
    }
}

fn latest_millis(values: impl IntoIterator<Item = Option<i64>>) -> Option<i64> {
    values.into_iter().flatten().max()
}

/// `isSnoozed`: a waiting question or an error after the snooze wakes it.
pub(crate) fn is_snoozed(thread: &Value, now_ms: i64) -> bool {
    if parse_ms(&thread["snoozedUntil"]).is_none_or(|until| until <= now_ms)
        || thread["pendingGuestMessageCount"].as_i64().unwrap_or(0) > 0
    {
        return false;
    }
    let snoozed_at = parse_ms(&thread["snoozedAt"]);
    let request = &thread["pendingRuntimeRequest"];
    if !request.is_null()
        && (request["kind"] != "user_input"
            || snoozed_at.is_none_or(|snoozed| {
                parse_ms(&request["createdAt"]).is_some_and(|asked| asked > snoozed)
            }))
    {
        return false;
    }
    let completed = parse_ms(&thread["latestRunCompletedAt"]);
    !(thread["status"] == "failed"
        && snoozed_at.is_none_or(|snoozed| completed.is_some_and(|done| done > snoozed)))
}

fn is_pull_request_watch_task(task: &Value) -> bool {
    task["taskId"]
        .as_str()
        .is_some_and(|id| id.starts_with(PULL_REQUEST_WATCH_TASK_ID))
}

fn background_work_holds_completion(tasks: &[Value]) -> bool {
    tasks.iter().any(|task| {
        task["awaited"] == true
            || matches!(task["kind"].as_str(), Some("subagent" | "background_task"))
    })
}

fn thread_has_queued_turn_start(thread: &Value, now_ms: i64) -> bool {
    let Some(message_at_ms) = parse_ms(&thread["latestUserMessageAt"]) else {
        return false;
    };
    if thread["status"] == "failed" {
        return false;
    }
    let age = now_ms - message_at_ms;
    if age.abs() > QUEUED_TURN_START_GRACE_MS {
        return false;
    }
    if thread["latestRunId"].is_null() {
        return true;
    }
    [
        parse_ms(&thread["latestRunRequestedAt"]),
        parse_ms(&thread["latestRunStartedAt"]),
        parse_ms(&thread["latestRunCompletedAt"]),
    ]
    .into_iter()
    .all(|value| value.is_none_or(|ms| ms < message_at_ms))
}

fn visible_thread_pull_requests(links: &[Value]) -> Vec<&Value> {
    links
        .iter()
        .filter(|link| link["source"] != "stack-dismissed")
        .collect()
}

fn link_terminal_at_ms(link: &Value) -> Option<i64> {
    let snapshot = link.get("snapshot").filter(|s| s.is_object())?;
    if snapshot["state"] == "merged" {
        parse_ms(&snapshot["mergedAt"])
    } else {
        parse_ms(&snapshot["closedAt"])
    }
}

/// Exclude links added after merge or close; they record completed work rather
/// than outcomes this thread awaits.
fn settlement_pull_request_links(links: &[Value]) -> Vec<&Value> {
    visible_thread_pull_requests(links)
        .into_iter()
        .filter(|link| {
            let snapshot = &link["snapshot"];
            if snapshot.is_null() || snapshot["state"] == "open" {
                return true;
            }
            match parse_ms(&link["linkedAt"]) {
                None => true,
                Some(linked_at_ms) => {
                    link_terminal_at_ms(link).is_some_and(|at| at >= linked_at_ms)
                }
            }
        })
        .collect()
}

fn thread_owns_pull_request(thread: &Value, link: &Value) -> bool {
    if matches!(link["source"].as_str(), Some("created" | "manual")) || link["reviewTarget"] == true
    {
        return true;
    }
    let branch = &thread["branchPullRequest"];
    if branch.is_object() {
        return branch["repository"]
            .as_str()
            .zip(link["repository"].as_str())
            .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b))
            && branch["number"] == link["number"];
    }
    false
}

fn latest_owned_pull_request<'a>(thread: &Value, links: &[&'a Value]) -> Option<&'a Value> {
    if !links
        .iter()
        .any(|link| thread_owns_pull_request(thread, link))
    {
        return None;
    }
    links
        .iter()
        .filter(|link| thread_owns_pull_request(thread, link))
        .max_by_key(|link| link_terminal_at_ms(link).unwrap_or(i64::MIN))
        .and_then(|link| link.get("snapshot").filter(|s| s.is_object()))
}

fn pull_request_settles(thread: &Value, pull_request: &Value, auto_settle_on_merge: bool) -> bool {
    let state = pull_request["state"].as_str();
    if state != Some("closed") && (state != Some("merged") || !auto_settle_on_merge) {
        return false;
    }
    let terminal_at = if state == Some("merged") {
        parse_ms(&pull_request["mergedAt"])
    } else {
        parse_ms(&pull_request["closedAt"])
    };
    let Some(pr_ms) = terminal_at else {
        return false;
    };
    let user_anchor_ms = latest_millis([
        parse_ms(&thread["createdAt"]),
        parse_ms(&thread["latestResumingMessageAt"]),
        if thread["settledOverride"] == "active" {
            parse_ms(&thread["snoozedAt"])
        } else {
            None
        },
    ]);
    user_anchor_ms.is_some_and(|anchor| pr_ms >= anchor)
}

fn thread_activity_at_ms(thread: &Value) -> i64 {
    latest_millis([
        parse_ms(&thread["latestUserMessageAt"]),
        parse_ms(&thread["latestRunRequestedAt"]),
        parse_ms(&thread["latestRunStartedAt"]),
        parse_ms(&thread["latestRunCompletedAt"]),
    ])
    .or_else(|| parse_ms(&thread["createdAt"]))
    .unwrap_or(0)
}

/// Whether `thread` is eligible for automatic settlement at `now_ms`.
pub fn is_auto_settlement_candidate(thread: &Value, now_ms: i64) -> bool {
    if !thread["archivedAt"].is_null() || thread["settledOverride"] == "settled" {
        return false;
    }
    if thread["settledOverride"] == "active"
        && (thread["snoozedAt"].is_null() || !is_snoozed(thread, now_ms))
    {
        return false;
    }
    if !thread["pinnedAt"].is_null() || !thread["autoSettleDisabledAt"].is_null() {
        return false;
    }
    if !thread["pendingRuntimeRequest"].is_null() {
        return false;
    }
    if thread["pendingGuestMessageCount"].as_i64().unwrap_or(0) > 0 {
        return false;
    }
    if !thread["activityRunStatus"].is_null() {
        return false;
    }
    let pending_tasks = thread["pendingBackgroundTasks"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    if background_work_holds_completion(pending_tasks)
        || pending_tasks.iter().any(is_pull_request_watch_task)
    {
        return false;
    }
    !thread_has_queued_turn_start(thread, now_ms)
}

/// Returns the `settledAt` epoch millis when `thread` should settle automatically,
/// or `None` when it should stay open (including when
/// `auto_settle_keep_pull_requests` protects a thread with a PR).
pub fn resolve_auto_settlement_at(
    thread: &Value,
    pull_request: Option<&Value>,
    now_ms: i64,
    auto_settle_after_days: Option<f64>,
    auto_settle_on_merge: bool,
    auto_settle_keep_pull_requests: bool,
) -> Option<i64> {
    let links = settlement_pull_request_links(
        thread["pullRequests"]
            .as_array()
            .map_or(&[][..], Vec::as_slice),
    );
    let has_unfinished_link = links
        .iter()
        .any(|link| link["snapshot"].is_null() || link["snapshot"]["state"] == "open");
    let effective_pr = if has_unfinished_link {
        None
    } else if !links.is_empty() {
        latest_owned_pull_request(thread, &links).or(pull_request)
    } else {
        pull_request
    };
    if !is_auto_settlement_candidate(thread, now_ms) {
        return None;
    }
    let activity_at_ms = thread_activity_at_ms(thread);
    if effective_pr.is_some_and(|pr| pull_request_settles(thread, pr, auto_settle_on_merge)) {
        return Some(activity_at_ms);
    }
    // Snooze defers inactivity settlement only; a finished PR still settles the thread.
    if is_snoozed(thread, now_ms) {
        return None;
    }
    let has_pull_request = !links.is_empty()
        || pull_request.is_some()
        || !thread["linkedPullRequest"].is_null()
        || !thread["branchPullRequest"].is_null();
    if auto_settle_keep_pull_requests && has_pull_request {
        return None;
    }
    let days = auto_settle_after_days?;
    let timer_wake_at_ms = parse_ms(&thread["snoozedUntil"]).filter(|at| *at <= now_ms);
    let inactivity_at_ms = latest_millis([
        Some(activity_at_ms),
        parse_ms(&thread["lastSnoozeWakeAt"]),
        timer_wake_at_ms,
    ])
    .unwrap_or(activity_at_ms);
    let threshold = now_ms - (days * DAY_MS as f64) as i64;
    (inactivity_at_ms < threshold).then_some(inactivity_at_ms)
}

/// Whether automatic settlement is enabled globally or by any project override.
pub fn auto_settlement_configured(settings: &Value) -> bool {
    if settings["sidebarAutoSettleOnMerge"] == true
        || !settings["sidebarAutoSettleAfterDays"].is_null()
    {
        return true;
    }
    settings["projectSettingsOverrides"]
        .as_object()
        .is_some_and(|overrides| {
            overrides.values().any(|entry| {
                entry["sidebarAutoSettleOnMerge"] == true
                    || entry
                        .get("sidebarAutoSettleAfterDays")
                        .is_some_and(|value| !value.is_null())
            })
        })
}

/// Cache key covering global and per-project auto-settlement settings,
/// including `sidebarAutoSettleKeepPullRequests`.
#[allow(dead_code)]
pub fn auto_settlement_settings_key(settings: &Value) -> String {
    let mut entries: Vec<(&String, &Value)> = settings["projectSettingsOverrides"]
        .as_object()
        .map(|overrides| {
            overrides
                .iter()
                .filter(|(_, entry)| {
                    entry.get("sidebarAutoSettleOnMerge").is_some()
                        || entry.get("sidebarAutoSettleAfterDays").is_some()
                        || entry.get("sidebarAutoSettleKeepPullRequests").is_some()
                })
                .collect()
        })
        .unwrap_or_default();
    entries.sort_by_key(|(left, _)| *left);
    let mapped: Vec<Value> = entries
        .into_iter()
        .map(|(project_id, entry)| {
            json!([
                project_id,
                entry
                    .get("sidebarAutoSettleOnMerge")
                    .cloned()
                    .unwrap_or_else(|| json!("inherit")),
                entry
                    .get("sidebarAutoSettleAfterDays")
                    .cloned()
                    .unwrap_or_else(|| json!("inherit")),
                entry
                    .get("sidebarAutoSettleKeepPullRequests")
                    .cloned()
                    .unwrap_or_else(|| json!("inherit")),
            ])
        })
        .collect();
    json!([
        settings["sidebarAutoSettleOnMerge"],
        settings["sidebarAutoSettleAfterDays"],
        settings["sidebarAutoSettleKeepPullRequests"],
        mapped,
    ])
    .to_string()
}

/// Whether `sidebarAutoSettleKeepPullRequests` requires a branch lookup before
/// settling `thread` by inactivity.
pub fn should_defer_for_keep_pull_requests(thread: &Value, keep_pull_requests: bool) -> bool {
    keep_pull_requests
        && thread["branch"].is_string()
        && visible_thread_pull_requests(
            thread["pullRequests"]
                .as_array()
                .map_or(&[][..], Vec::as_slice),
        )
        .is_empty()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    fn old_thread() -> Value {
        json!({
            "createdAt": "2026-01-01T00:00:00.000Z",
            "latestUserMessageAt": null,
            "latestRunRequestedAt": null,
            "latestRunStartedAt": null,
            "latestRunCompletedAt": null,
            "latestRunId": null,
            "latestResumingMessageAt": null,
            "status": "idle",
            "archivedAt": null,
            "settledOverride": null,
            "snoozedAt": null,
            "snoozedUntil": null,
            "lastSnoozeWakeAt": null,
            "pinnedAt": null,
            "autoSettleDisabledAt": null,
            "pendingRuntimeRequest": null,
            "pendingGuestMessageCount": 0,
            "activityRunStatus": null,
            "pendingBackgroundTasks": [],
            "pullRequests": [],
            "linkedPullRequest": null,
            "branchPullRequest": null,
            "branch": "feat/x"
        })
    }

    #[test]
    fn keep_pull_requests_prevents_inactivity_settlement_but_allows_merged_pr() {
        let now_ms = crate::time::parse_iso_utc_ms("2026-02-01T00:00:00.000Z").unwrap();
        let mut thread = old_thread();
        assert!(resolve_auto_settlement_at(&thread, None, now_ms, Some(7.0), true, true).is_some());

        // Open PR link keeps thread open when keep flag is true.
        thread["pullRequests"] = json!([
            {
                "source": "created",
                "linkedAt": "2026-01-02T00:00:00.000Z",
                "snapshot": { "state": "open" }
            }
        ]);
        assert_eq!(
            resolve_auto_settlement_at(&thread, None, now_ms, Some(7.0), true, true),
            None
        );
        assert!(
            resolve_auto_settlement_at(&thread, None, now_ms, Some(7.0), true, false).is_some()
        );

        // Merged owned PR settles even when keep flag is true.
        thread["pullRequests"] = json!([
            {
                "source": "created",
                "linkedAt": "2026-01-02T00:00:00.000Z",
                "snapshot": { "state": "merged", "mergedAt": "2026-01-10T00:00:00.000Z" }
            }
        ]);
        assert!(resolve_auto_settlement_at(&thread, None, now_ms, Some(7.0), true, true).is_some());

        // Merged owned PR with autoSettleOnMerge=false is still kept by keep flag.
        assert_eq!(
            resolve_auto_settlement_at(&thread, None, now_ms, Some(7.0), false, true),
            None
        );

        let k1 = auto_settlement_settings_key(&json!({
            "sidebarAutoSettleOnMerge": true,
            "sidebarAutoSettleAfterDays": 7,
            "sidebarAutoSettleKeepPullRequests": false,
            "projectSettingsOverrides": {}
        }));
        let k2 = auto_settlement_settings_key(&json!({
            "sidebarAutoSettleOnMerge": true,
            "sidebarAutoSettleAfterDays": 7,
            "sidebarAutoSettleKeepPullRequests": true,
            "projectSettingsOverrides": {}
        }));
        assert_ne!(k1, k2);
    }
}
