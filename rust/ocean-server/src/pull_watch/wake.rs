//! What a watch makes of a read of its pull request, and the message that wakes
//! its thread (`pullRequestWatch.ts`). Watches, reads and comments are the
//! contract's JSON.

use std::sync::LazyLock;

use serde_json::{Map, Value, json};
use unicode_segmentation::UnicodeSegmentation as _;

use crate::scheduled::json::{js_space, js_trim, pattern};
use ocean_orchestrator::WATCHING;
pub use ocean_orchestrator::{Wake, combine};

/// How many comment-only wakes in a row end a watch, so bots cannot loop.
pub const WAKE_LIMIT: i64 = 10;
/// How long a head may go without any check before that is reported.
pub const NO_CHECKS_MS: i64 = 15 * 60_000;
const LISTED_ITEMS: usize = 10;
const SNIPPET_UNITS: usize = 200;

/// One thing that happened since the last read.
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    ChecksFailed(Vec<Value>),
    ChecksPassed { count: usize, required: bool },
    ChecksFinished { passed: usize, failing: Vec<Value> },
    AwaitingApproval(Vec<Value>),
    Remarks(Vec<Value>),
    NoChecks { minutes: i64 },
    Conflicting,
    NeedsRebase,
    RemovedFromMergeQueue { reason: Option<String> },
}

impl Change {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::ChecksFailed(_) => "checks-failed",
            Self::ChecksPassed { .. } => "checks-passed",
            Self::ChecksFinished { .. } => "checks-finished",
            Self::AwaitingApproval(_) => "checks-awaiting-approval",
            Self::Remarks(_) => "remarks",
            Self::NoChecks { .. } => "no-checks",
            Self::Conflicting => "conflicting",
            Self::NeedsRebase => "needs-rebase",
            Self::RemovedFromMergeQueue { .. } => "merge-queue-removed",
        }
    }

    fn summary(&self) -> &'static str {
        match self {
            Self::ChecksFailed(_) => "checks failed",
            Self::ChecksPassed { .. } => "checks passed",
            Self::ChecksFinished { .. } => "checks finished",
            Self::AwaitingApproval(_) => "checks await approval",
            Self::Remarks(_) => "new comments",
            Self::NoChecks { .. } => "no checks reported",
            Self::Conflicting => "merge conflict",
            Self::NeedsRebase => "rebase required",
            Self::RemovedFromMergeQueue { .. } => "removed from merge queue",
        }
    }
}

pub struct Report {
    pub changes: Vec<Change>,
    /// The watch as this read leaves it.
    pub next: Value,
    /// Too many comment-only wakes: the watch ends.
    pub exhausted: bool,
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn units(value: &str) -> usize {
    value.encode_utf16().count()
}

/// The first `limit` UTF-16 units, without half a pair.
fn prefix_units(value: &str, limit: usize) -> &str {
    let mut taken = 0;
    for (at, c) in value.char_indices() {
        taken += c.len_utf16();
        if taken > limit {
            return &value[..at];
        }
    }
    value
}

fn instant(value: &Value) -> Option<i64> {
    value
        .as_str()?
        .parse::<jiff::Timestamp>()
        .ok()
        .map(|at| at.as_millisecond())
}

fn failed_check(check: &Value) -> bool {
    matches!(check["status"].as_str(), Some("failure" | "cancelled"))
}

/// A GitHub Actions job's address extends its workflow run's.
fn workflow_run(url: &Value) -> Option<String> {
    static RUN: LazyLock<regex::Regex> =
        LazyLock::new(|| pattern(r"^[^\n\r\x{2028}\x{2029}]*/actions/runs/[0-9]+"));
    Some(RUN.find(url.as_str()?)?.as_str().to_string())
}

fn approval_key(check: &Value) -> String {
    workflow_run(&check["url"]).unwrap_or_else(|| text(&check["name"]).to_string())
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item.as_str().map(String::from))
        .collect()
}

/// A review a bot said it has started, or is still running, is not news.
fn review_acknowledgement(remark: &Value) -> bool {
    static STATE: LazyLock<regex::Regex> = LazyLock::new(|| {
        pattern(
            "^<!-- codex-pull-request-review-summary -->[\\t\\n\\x0B\\x0C\\r \\x{a0}\\x{1680}\\x{2000}-\\x{200a}\\x{2028}\\x{2029}\\x{202f}\\x{205f}\\x{3000}\\x{feff}]*<!-- codex-review-state:v1 ([^\\r\\n]+) -->",
        )
    });
    static TRIGGERED: LazyLock<regex::Regex> = LazyLock::new(|| {
        let space = r"[\t\n\x0B\x0C\r \x{a0}\x{1680}\x{2000}-\x{200a}\x{2028}\x{2029}\x{202f}\x{205f}\x{3000}\x{feff}]";
        pattern(&format!(
            r"<!-- This is an auto-generated reply by CodeRabbit -->(?s:.)*?<summary>[^\p{{L}}<]*Actions? performed</summary>{space}*(?:<dl>{space}*<dd>{space}*<br>{space}*)?(?:Full review|Review) triggered\."
        ))
    });
    let login = text(&remark["author"]["login"]).to_lowercase();
    let login = login.strip_suffix("[bot]").unwrap_or(&login);
    let body = text(&remark["body"]);
    if login == "chatgpt-codex-connector" && remark["kind"] == "issue-comment" {
        let header = prefix_units(body, 2_000);
        let Some(state) = STATE.captures(header).and_then(|found| found.get(1)) else {
            return false;
        };
        return header.contains(
            "<summary><strong>Codex Review Summary</strong>: \u{1f504} Running</summary>",
        ) && serde_json::from_str::<Value>(state.as_str())
            .is_ok_and(|state| progress(&state));
    }
    login == "coderabbitai" && TRIGGERED.is_match(prefix_units(body, 1_000))
}

/// A Codex review state that says the review is running and has found nothing.
fn progress(state: &Value) -> bool {
    let nothing = |review: &Value, key: &str| {
        review
            .get(key)
            .is_some_and(|found| found.is_null() || *found == json!(false))
    };
    let running = |review: &Value| {
        review["status"] == "running"
            && nothing(review, "has_any_findings")
            && nothing(review, "has_unresolved_findings")
    };
    let inactive = |review: &Value| {
        [
            "commit_sha",
            "status",
            "has_any_findings",
            "has_unresolved_findings",
        ]
        .iter()
        .all(|key| review.get(*key).is_some_and(Value::is_null))
    };
    running(&state["code_review"])
        && state
            .get("security_review")
            .is_none_or(|review| review.is_null() || inactive(review) || running(review))
}

/// What a read of the pull request (`detail`) says is new since `watch`, and
/// the watch to store after it. `remarks` is absent when they were not read.
pub fn evaluate(watch: &Value, detail: &Value, remarks: Option<&[Value]>, now: i64) -> Report {
    let mut changes = Vec::new();
    // A read without a head says nothing about pushes, so it keeps the last.
    let head = match detail["headSha"].as_str() {
        Some(head) => json!(head),
        None => watch["headSha"].clone(),
    };
    let head_moved = !watch["headSha"].is_null() && head != watch["headSha"];
    let baseline = !watch["awaitingBaseline"].is_null() && !head_moved;
    let kept = |key: &str| {
        if head_moved {
            Vec::new()
        } else {
            strings(&watch[key])
        }
    };
    let mut failed_checks = kept("failedChecks");
    let mut passed = !head_moved && watch["passed"] == true;
    let mut passed_checks = kept("passedChecks");
    let mut owed = kept("owedChecks");
    let owed_before = owed.clone();
    let mut awaiting_approval = kept("awaitingApproval");
    let mut approval_announced = !head_moved && watch["approvalAnnounced"] == true;
    // A watch with no answer yet waits only while the clock below runs.
    let mut checks_pending = !head_moved
        && watch["checksPending"]
            .as_bool()
            .unwrap_or_else(|| !watch["checksAwaitedSince"].is_null());
    let all: Vec<&Value> = detail["checks"].as_array().into_iter().flatten().collect();
    // An approval read that failed cannot establish success or that there are
    // no checks.
    let unread = all.iter().any(|check| check["placeholder"] == true);
    let checks: Vec<&Value> = all
        .into_iter()
        .filter(|check| check["placeholder"] != true)
        .collect();
    let failed: Vec<&Value> = checks
        .iter()
        .copied()
        .filter(|check| failed_check(check))
        .collect();
    let awaiting: Vec<&Value> = checks
        .iter()
        .copied()
        .filter(|check| check["status"] == "action-required")
        .collect();
    let failed_before = failed_checks.clone();
    let newly_failed: Vec<Value> = failed
        .iter()
        .filter(|check| {
            !failed_before
                .iter()
                .any(|name| name == text(&check["name"]))
        })
        .map(|check| (*check).clone())
        .collect();
    let mut told_failed = false;
    if !checks.is_empty() {
        // A run awaiting approval waits on a person, so only running ones
        // count. An unfinished baseline read keeps the seed for the next.
        checks_pending = checks.iter().any(|check| check["status"] == "pending")
            || (baseline && unread && watch["checksPending"] == true);
        // The baseline hides earlier failures, but CI running at the start can
        // fail before the first read.
        told_failed = !newly_failed.is_empty() && (!baseline || watch["checksPending"] == true);
        if told_failed {
            changes.push(Change::ChecksFailed(newly_failed.clone()));
        }
        if !approval_announced && !awaiting.is_empty() {
            if !baseline {
                changes.push(Change::AwaitingApproval(
                    awaiting.iter().map(|check| (*check).clone()).collect(),
                ));
            }
            approval_announced = true;
        }
        failed_checks = failed
            .iter()
            .map(|check| text(&check["name"]).to_string())
            .collect();
        // Approval reads can omit gated runs; each hold lasts until its jobs
        // finish.
        let mut awaiting_now: Vec<String> = Vec::new();
        for key in awaiting.iter().map(|check| approval_key(check)) {
            if !awaiting_now.contains(&key) {
                awaiting_now.push(key);
            }
        }
        let unfinished = |name: &str| {
            let mut matching = checks
                .iter()
                .filter(|check| check["name"] == name)
                .peekable();
            matching.peek().is_none()
                || matching.any(|check| {
                    matches!(
                        check["status"].as_str(),
                        Some("pending" | "action-required")
                    )
                })
        };
        // A visible pending job may hide one of an awaited run.
        let jobs_pending = checks.iter().any(|check| {
            check["status"] == "pending"
                && (check["url"].is_null() || workflow_run(&check["url"]).is_some())
        });
        let finished: Vec<Option<String>> = if jobs_pending {
            Vec::new()
        } else {
            checks
                .iter()
                .filter(|check| {
                    !matches!(
                        check["status"].as_str(),
                        Some("action-required" | "pending")
                    )
                })
                .map(|check| workflow_run(&check["url"]))
                .collect()
        };
        let still: Vec<String> = awaiting_approval
            .iter()
            .filter(|key| !awaiting_now.contains(key))
            .filter(|key| {
                if workflow_run(&json!(key)).as_ref() == Some(*key) {
                    !finished.iter().any(|run| run.as_ref() == Some(*key))
                } else {
                    unfinished(key)
                }
            })
            .cloned()
            .collect();
        awaiting_approval = awaiting_now.into_iter().chain(still).collect();
    }
    let required: Vec<&Value> = checks
        .iter()
        .copied()
        .filter(|check| check["required"] == true)
        .collect();
    let gate = if required.is_empty() {
        &checks
    } else {
        &required
    };
    let passed_now = awaiting_approval.is_empty()
        && gate
            .iter()
            .all(|check| check["status"] != "pending" && !failed_check(check));
    if !checks.is_empty() && !(unread && passed_now) {
        let gate_names: Vec<String> = gate
            .iter()
            .map(|check| text(&check["name"]).to_string())
            .collect();
        // A pass told on this head stays told through reruns until a gate
        // check fails.
        let told = if passed && passed_checks.is_empty() {
            gate_names.clone()
        } else {
            passed_checks.clone()
        };
        let gate_failed = gate.iter().any(|check| failed_check(check));
        // A new name in the gate is news.
        let gate_grew = gate_names.iter().any(|name| !told.contains(name));
        // Checks pending when the required ones passed are owed one wake.
        let still_owed: Vec<String> = if !gate_failed && !told.is_empty() {
            checks
                .iter()
                .filter(|check| {
                    check["required"] != true
                        && owed.iter().any(|name| name == text(&check["name"]))
                })
                .map(|check| text(&check["name"]).to_string())
                .collect()
        } else {
            Vec::new()
        };
        let settled = failed.is_empty()
            && awaiting_approval.is_empty()
            && checks.iter().all(|check| check["status"] != "pending");
        owed = still_owed.clone();
        if passed_now && (told.is_empty() || gate_grew) {
            // CI running at the start that has since settled green is news.
            if !baseline || (watch["checksPending"] == true && settled) {
                changes.push(Change::ChecksPassed {
                    count: gate.len(),
                    required: !required.is_empty(),
                });
            }
            owed = if required.is_empty() {
                Vec::new()
            } else {
                checks
                    .iter()
                    .filter(|check| check["required"] != true && check["status"] == "pending")
                    .map(|check| text(&check["name"]).to_string())
                    .collect()
            };
        } else if settled && !still_owed.is_empty() {
            changes.push(Change::ChecksPassed {
                count: checks.len(),
                required: false,
            });
            owed = Vec::new();
        } else if gate_failed {
            // A failed gate never sends the passed wake; it owes one once all
            // have finished.
            let rerun = failed_before
                .iter()
                .any(|name| !failed_checks.contains(name));
            let running = unread
                || !awaiting_approval.is_empty()
                || checks.iter().any(|check| {
                    matches!(
                        check["status"].as_str(),
                        Some("pending" | "action-required")
                    )
                });
            if running {
                if !owed_before.is_empty() || rerun || !newly_failed.is_empty() {
                    owed = failed_checks.clone();
                }
            } else if !owed_before.is_empty()
                || rerun
                || (told_failed && failed.len() < checks.len())
            {
                changes.push(Change::ChecksFinished {
                    passed: checks
                        .iter()
                        .filter(|check| check["status"] == "success")
                        .count(),
                    failing: failed.iter().map(|check| (*check).clone()).collect(),
                });
            }
        }
        passed = passed_now;
        // Without required checks told names add up, so a varying list cannot
        // wake twice.
        passed_checks = if gate_failed {
            Vec::new()
        } else if !passed_now {
            told
        } else if !required.is_empty() {
            gate_names
        } else {
            let mut union: Vec<String> = Vec::new();
            for name in told.into_iter().chain(gate_names) {
                if !union.contains(&name) {
                    union.push(name);
                }
            }
            union
        };
    }
    // Only a head never read with checks waits for them. CI can register late
    // anywhere, but running out of time is news only where a host always
    // reports checks.
    let awaited_before = if head_moved || watch["awaitingBaseline"] == "all" {
        json!(crate::scheduled::iso(now))
    } else {
        watch["checksAwaitedSince"].clone()
    };
    let mut awaited_since = if checks.is_empty() {
        awaited_before
    } else {
        Value::Null
    };
    let awaited_ms = if awaited_since.is_null() {
        Some(0)
    } else {
        instant(&awaited_since).map(|since| now - since)
    };
    if !unread && let Some(awaited) = awaited_ms.filter(|ms| *ms >= NO_CHECKS_MS) {
        if detail["capabilities"]["checksAlwaysReport"] == true {
            changes.push(Change::NoChecks {
                minutes: (awaited + 30_000) / 60_000,
            });
        }
        awaited_since = Value::Null;
        checks_pending = false;
    } else if !awaited_since.is_null() {
        checks_pending = true;
    }

    let own = detail["viewer"]
        .as_str()
        .or_else(|| detail["author"]["login"].as_str())
        .map(str::to_lowercase);
    let through = instant(&watch["remarksThrough"]);
    let active_at = |remark: &Value| match remark["editedAt"].as_str() {
        Some(at) => json!(at),
        None => remark["createdAt"].clone(),
    };
    let known = strings(&watch["remarkIds"]);
    // Hosts stamp remarks to the second, so ones at the boundary go by id.
    let fresh: Vec<&Value> = remarks
        .unwrap_or_default()
        .iter()
        .filter(|remark| {
            let at = instant(&active_at(remark));
            let new = match (at, through) {
                (Some(at), Some(through)) => {
                    at > through
                        || (at == through && !known.iter().any(|id| id == text(&remark["id"])))
                }
                _ => false,
            };
            new && remark["author"]["login"].as_str().map(str::to_lowercase) != own
        })
        .collect();
    let actionable: Vec<Value> = fresh
        .iter()
        .filter(|remark| !review_acknowledgement(remark))
        .map(|remark| (*remark).clone())
        .collect();
    if !actionable.is_empty() {
        changes.push(Change::Remarks(actionable));
    }
    let latest = fresh
        .iter()
        .filter_map(|remark| instant(&active_at(remark)))
        .fold(through, |latest, at| {
            Some(latest.map_or(at, |latest| latest.max(at)))
        });
    let at_latest: Vec<&Value> = fresh
        .iter()
        .copied()
        .filter(|remark| instant(&active_at(remark)) == latest)
        .collect();
    let moved = latest != through;
    let remarks_through = match at_latest.first().filter(|_| moved) {
        Some(first) => active_at(first),
        None => watch["remarksThrough"].clone(),
    };
    let mut remark_ids = if moved { Vec::new() } else { known.clone() };
    remark_ids.extend(
        at_latest
            .iter()
            .map(|remark| text(&remark["id"]).to_string()),
    );

    // A conflict or rebase a push did not resolve is news for the new head.
    let told_conflict = !head_moved && watch["conflicting"] == true;
    let first_read = watch["awaitingBaseline"] == "all";
    if !first_read && detail["mergeability"] == "conflicting" && !told_conflict {
        changes.push(Change::Conflicting);
    }
    let told_rebase = !head_moved && watch["rebaseRequired"] == true;
    if !first_read && detail["rebaseRequired"] == true && !told_rebase {
        changes.push(Change::NeedsRebase);
    }
    let rebase_required = detail["rebaseRequired"]
        .as_bool()
        .or_else(|| watch["rebaseRequired"].as_bool().filter(|_| !head_moved));
    // "unknown" is a host still computing; only a clean answer clears.
    let conflicting = if detail["mergeability"] == "unknown" {
        told_conflict
    } else {
        detail["mergeability"] == "conflicting"
    };
    // The queue checks a commit of its own, so its head can stay green after
    // the queue drops it. After the first read, ids avoid comparing clocks.
    let removal = &detail["mergeQueueRemoval"];
    if removal.is_object()
        // Merging also records a removal.
        && removal["reason"] != "merged"
        && removal["id"] != watch["mergeQueueRemovalId"]
        && (watch.get("mergeQueueRemovalId").is_some()
            || instant(&removal["removedAt"]).is_some_and(|at| {
                instant(&watch["startedAt"])
                    .is_some_and(|started| at >= started.div_euclid(1000) * 1000)
            }))
    {
        changes.push(Change::RemovedFromMergeQueue {
            reason: removal["reason"].as_str().map(String::from),
        });
    }
    let removal_id = if removal["id"].is_string() {
        removal["id"].clone()
    } else {
        watch["mergeQueueRemovalId"].clone()
    };

    let comments_only = !changes.is_empty()
        && changes
            .iter()
            .all(|change| matches!(change, Change::Remarks(_)));
    let progressed = head_moved || (!changes.is_empty() && !comments_only);
    let wakes = if progressed {
        0
    } else {
        watch["wakes"].as_i64().unwrap_or(0)
    } + i64::from(comments_only);
    let mut next = Map::new();
    let mut put = |key: &str, value: Value| {
        next.insert(key.to_string(), value);
    };
    put("startedAt", watch["startedAt"].clone());
    put("headSha", head.clone());
    put("failedChecks", json!(failed_checks));
    put("passed", json!(passed));
    put("passedChecks", json!(passed_checks));
    put("owedChecks", json!(owed));
    put("awaitingApproval", json!(awaiting_approval));
    put("approvalAnnounced", json!(approval_announced));
    put("remarksThrough", remarks_through);
    put("remarkIds", json!(remark_ids));
    put("conflicting", json!(conflicting));
    if let Some(required) = rebase_required {
        put("rebaseRequired", json!(required));
    }
    put("mergeQueueRemovalId", removal_id);
    put("wakes", json!(wakes));
    // Only a read that cannot be trusted to show the checks leaves the
    // baseline to the next.
    if baseline && (unread || (detail["headSha"].is_null() && checks.is_empty())) {
        put("awaitingBaseline", json!("checks"));
    }
    put("checksAwaitedSince", awaited_since);
    put("checksPending", json!(checks_pending));
    if let Some(until) = watch.get("until") {
        put("until", until.clone());
    }
    Report {
        changes,
        next: Value::Object(next),
        exhausted: comments_only && wakes >= WAKE_LIMIT,
    }
}

/// The names GitHub renders, so in a comment's prose they are presentation.
const TAGS: &[&str] = &[
    "a",
    "abbr",
    "b",
    "blockquote",
    "br",
    "caption",
    "cite",
    "code",
    "dd",
    "del",
    "details",
    "div",
    "dl",
    "dt",
    "em",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "hr",
    "i",
    "img",
    "ins",
    "kbd",
    "li",
    "mark",
    "ol",
    "p",
    "picture",
    "pre",
    "q",
    "s",
    "samp",
    "small",
    "source",
    "span",
    "strike",
    "strong",
    "sub",
    "summary",
    "sup",
    "table",
    "tbody",
    "td",
    "tfoot",
    "th",
    "thead",
    "tr",
    "tt",
    "ul",
    "var",
];

/// Where a code span opened by `ticks` backticks at `open` ends. It cannot
/// cross a blank line.
fn code_span_end(prose: &[u8], open: usize, ticks: usize) -> Option<usize> {
    let blank_line = |at: usize| {
        prose[at] == b'\n' && {
            let mut next = at + 1;
            while matches!(prose.get(next), Some(b' ' | b'\t' | b'\r')) {
                next += 1;
            }
            prose.get(next) == Some(&b'\n')
        }
    };
    let mut at = open + ticks;
    while at < prose.len() {
        if prose[at] == b'`' {
            let run = prose[at..].iter().take_while(|b| **b == b'`').count();
            if run == ticks {
                return Some(at + run);
            }
            at += run;
            continue;
        }
        if blank_line(at) {
            return None;
        }
        at += 1;
    }
    None
}

/// A tag at `at`: where it ends, its name and whether it closes.
fn tag(prose: &str, at: usize) -> Option<(usize, &str, bool)> {
    let bytes = prose.as_bytes();
    let closing = bytes.get(at + 1) == Some(&b'/');
    let start = at + 1 + usize::from(closing);
    let length = prose[start..]
        .bytes()
        .take_while(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        .count();
    let name = &prose[start..start + length];
    let after = prose[start + length..].chars().next()?;
    if !TAGS.contains(&name) || !(js_space(after) || after == '/' || after == '>') {
        return None;
    }
    // Up to the closing `>`, quoted values whole; the next `<` ends the try.
    let mut next = start + length;
    loop {
        match bytes.get(next)? {
            b'>' => return Some((next + 1, name, closing)),
            b'<' => return None,
            quote @ (b'"' | b'\'') => {
                next += 1 + bytes[next + 1..].iter().position(|b| b == quote)? + 1;
            }
            _ => next += 1,
        }
    }
}

/// Drops tags from a stretch of prose. An opener glued to a word is a type
/// argument (`Vec<code>`), which stays with its closer.
fn without_tags(prose: &str) -> String {
    let bytes = prose.as_bytes();
    let mut kept: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    let mut out = String::new();
    let mut from = 0;
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'`' => {
                let ticks = bytes[at..].iter().take_while(|b| **b == b'`').count();
                at = code_span_end(bytes, at, ticks).unwrap_or(at + ticks);
                continue;
            }
            b'<' => {}
            _ => {
                at += 1;
                continue;
            }
        }
        let Some((end, name, closing)) = tag(prose, at) else {
            at += 1;
            continue;
        };
        let held = kept.get(name).copied().unwrap_or(0);
        if closing {
            if held > 0 {
                kept.insert(name, held - 1);
                at = end;
                continue;
            }
        } else if at > 0 && (bytes[at - 1].is_ascii_alphanumeric() || bytes[at - 1] == b'_') {
            kept.insert(name, held + 1);
            at = end;
            continue;
        }
        out.push_str(&prose[from..at]);
        out.push(' ');
        from = end;
        at = end;
    }
    out.push_str(&prose[from..]);
    out
}

/// The fence a line opens or closes: its character and length, and the rest.
fn fence_of(line: &str) -> Option<(u8, usize, &str)> {
    let indent = line.bytes().take_while(|b| *b == b' ').count();
    let rest = &line[indent..];
    let mark = *rest.as_bytes().first()?;
    let length = rest.bytes().take_while(|b| *b == mark).count();
    (indent <= 3 && matches!(mark, b'`' | b'~') && length >= 3)
        .then(|| (mark, length, &rest[length..]))
}

fn indented_code(line: &str) -> bool {
    let spaces = line.bytes().take_while(|b| *b == b' ').count();
    let rest = if spaces >= 4 {
        &line[4..]
    } else if line.as_bytes().get(spaces) == Some(&b'\t') {
        &line[spaces + 1..]
    } else {
        return false;
    };
    rest.chars().any(|c| !js_space(c))
}

/// Drops HTML tags from Markdown prose, leaving code blocks as they are.
fn without_markup(body: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut prose: Vec<&str> = Vec::new();
    let mut fence: Option<(u8, usize)> = None;
    let mut after_text = false;
    for line in body.split('\n') {
        let code = if let Some((mark, length)) = fence {
            let closes = fence_of(line).is_some_and(|(closer, run, rest)| {
                let rest = rest.strip_suffix('\r').unwrap_or(rest);
                closer == mark && run >= length && rest.bytes().all(|b| b == b' ' || b == b'\t')
            });
            if closes {
                fence = None;
            }
            true
        } else if let Some((mark, length, info)) = fence_of(line)
            && !(mark == b'`' && info.contains('`'))
        {
            fence = Some((mark, length));
            true
        } else {
            // Indented code needs a blank line before it.
            !after_text && indented_code(line)
        };
        if code {
            if !prose.is_empty() {
                parts.push(without_tags(&prose.join("\n")));
                prose.clear();
            }
            parts.push(line.to_string());
            after_text = false;
        } else {
            prose.push(line);
            after_text = !js_trim(line).is_empty();
        }
    }
    if !prose.is_empty() {
        parts.push(without_tags(&prose.join("\n")));
    }
    parts.join("\n")
}

/// A comment in one line of at most 200 units.
pub fn snippet(body: &str) -> String {
    static COMMENT: LazyLock<regex::Regex> = LazyLock::new(|| pattern(r"<!--(?s:.)*?-->"));
    let text = without_markup(&COMMENT.replace_all(body, " "));
    let text: String = text
        .split(js_space)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if units(&text) <= SNIPPET_UNITS {
        return text;
    }
    format!("{}...", grapheme_prefix(&text, SNIPPET_UNITS - 3))
}

/// Up to `limit` UTF-16 units without splitting a grapheme (`graphemePrefix`);
/// a first cluster longer than that is cut between code points.
fn grapheme_prefix(text: &str, limit: usize) -> &str {
    static MARK: LazyLock<regex::Regex> = LazyLock::new(|| pattern(r"^\p{M}"));
    if units(text) <= limit {
        return text;
    }
    let mut boundaries = Vec::new();
    let mut taken = 0;
    for (at, grapheme) in text.grapheme_indices(true) {
        boundaries.push(at);
        taken += units(grapheme);
        if taken > limit {
            break;
        }
    }
    // The last start within the limit, and never before a mark, which some
    // segmenters put in a cluster of its own.
    let mut end = boundaries.pop().unwrap_or(0);
    while end > 0 && MARK.is_match(&text[end..]) {
        end = boundaries.pop().unwrap_or(0);
    }
    if end > 0 {
        &text[..end]
    } else {
        prefix_units(text, limit)
    }
}

fn listed(items: &[Value], line: impl Fn(&Value) -> String) -> Vec<String> {
    let mut lines: Vec<String> = items.iter().take(LISTED_ITEMS).map(line).collect();
    if items.len() > LISTED_ITEMS {
        lines.push(format!("  - and {} more", items.len() - LISTED_ITEMS));
    }
    lines
}

fn link_after(url: &Value) -> String {
    match url.as_str().filter(|url| !url.is_empty()) {
        Some(url) => format!(" {url}"),
        None => String::new(),
    }
}

fn failed_line(check: &Value) -> String {
    let status = if check["status"] == "failure" {
        String::new()
    } else {
        format!(" ({})", text(&check["status"]))
    };
    format!(
        "  - {}{status}{}",
        text(&check["name"]),
        link_after(&check["url"])
    )
}

fn change_lines(change: &Change, base: &str, commit: &str) -> Vec<String> {
    let with_header =
        |header: String, lines: Vec<String>| std::iter::once(header).chain(lines).collect();
    match change {
        Change::ChecksFailed(failed) => with_header(
            format!("- Checks failed{commit}:"),
            listed(failed, failed_line),
        ),
        Change::ChecksFinished { passed, failing } => with_header(
            format!(
                "- Every check has finished{commit}: {passed} passed, {} still failing:",
                failing.len()
            ),
            listed(failing, failed_line),
        ),
        Change::AwaitingApproval(checks) => with_header(
            format!("- Checks are waiting for approval or action from a maintainer{commit}:"),
            listed(checks, |check| {
                format!("  - {}{}", text(&check["name"]), link_after(&check["url"]))
            }),
        ),
        Change::ChecksPassed { count, required } => {
            let required = if *required { "required " } else { "" };
            let noun = if *count == 1 { "check" } else { "checks" };
            vec![format!("- All {count} {required}{noun} passed{commit}.")]
        }
        Change::Remarks(remarks) => {
            let noun = if remarks.len() == 1 {
                "comment"
            } else {
                "comments"
            };
            with_header(
                format!("- {} new {noun}:", remarks.len()),
                listed(remarks, |remark| {
                    let place = match remark["path"].as_str() {
                        Some(path) => format!(" on {path}"),
                        None => String::new(),
                    };
                    let body = snippet(text(&remark["body"]));
                    let said = if body.is_empty() {
                        remark["reviewState"]
                            .as_str()
                            .unwrap_or("reviewed")
                            .to_string()
                    } else {
                        format!("\"{body}\"")
                    };
                    let author = remark["author"]["login"].as_str().unwrap_or("someone");
                    format!("  - {author}{place}: {said}{}", link_after(&remark["url"]))
                }),
            )
        }
        Change::NoChecks { minutes } => vec![format!(
            "- No checks have reported{commit} after {minutes} minutes. None may be configured to run on this change."
        )],
        Change::NeedsRebase => vec![format!("- The branch requires a rebase onto {base}.")],
        Change::Conflicting => vec![format!("- The branch now conflicts with {base}.")],
        Change::RemovedFromMergeQueue { reason } => {
            let why = reason
                .as_ref()
                .map_or(String::new(), |why| format!(": {why}"));
            vec![format!(
                "- It was removed from the merge queue without merging{why}."
            )]
        }
    }
}

/// One wake for news on several pull requests, with the closing said once.
/// The wake for a pull request that merged or closed.
pub fn end_message(number: u64, url: &str, detail: &Value) -> Wake {
    let merged = detail["state"] == "merged";
    let how = if merged {
        let by = detail["mergedBy"]["login"]
            .as_str()
            .map_or(String::new(), |login| format!(" by {login}"));
        let as_commit = detail["mergeCommitSha"]
            .as_str()
            .filter(|sha| !sha.is_empty())
            .map_or(String::new(), |sha| format!(" as {}", prefix_units(sha, 7)));
        format!(
            "was merged into {}{by}{as_commit}",
            text(&detail["baseBranch"])
        )
    } else {
        "was closed without merging".to_string()
    };
    let mut message =
        format!("Pull request #{number} ({url}) {how}, so Ocean stopped watching it.");
    if !merged {
        message.push_str(" If it is reopened, call watch_pull_request to watch it again.");
    }
    Wake {
        text: message,
        outcome: if merged { "completed" } else { "updated" },
        summary: format!(
            "#{number}: {}, stopped watching",
            if merged { "merged" } else { "closed" }
        ),
    }
}

/// The wake for what a read found.
pub fn message(
    number: u64,
    url: &str,
    base_branch: &str,
    head_sha: Option<&str>,
    report: &Report,
) -> Wake {
    let commit = head_sha.map_or(String::new(), |sha| format!(" on {}", prefix_units(sha, 7)));
    let mut lines = vec![format!(
        "Update on pull request #{number} ({url}), which Ocean is watching for you:"
    )];
    for change in &report.changes {
        lines.extend(change_lines(change, base_branch, &commit));
    }
    lines.push(String::new());
    lines.push(if report.exhausted {
        format!(
            "Ocean stopped watching after {WAKE_LIMIT} comment-only updates in a row. Call watch_pull_request to watch it again."
        )
    } else {
        WATCHING.to_string()
    });
    let failed = report.changes.iter().any(|change| {
        matches!(
            change,
            Change::ChecksFailed(_)
                | Change::ChecksFinished { .. }
                | Change::Conflicting
                | Change::NeedsRebase
                | Change::RemovedFromMergeQueue { .. }
        )
    });
    let mut summary: Vec<&str> = report.changes.iter().map(Change::summary).collect();
    if report.exhausted {
        summary.push("stopped watching");
    }
    let passed_only = report
        .changes
        .iter()
        .all(|change| matches!(change, Change::ChecksPassed { .. }));
    Wake {
        text: lines.join("\n"),
        outcome: if failed {
            "failed"
        } else if passed_only {
            "completed"
        } else {
            "updated"
        },
        summary: format!("#{number}: {}", summary.join(", ")),
    }
}
