//! Failing checks' logs and re-runs, behind the agent tools
//! (`checkLogs` and `rerunChecks` of `PullRequestService.ts`, with the GitHub
//! calls of `GitHubPullRequestApi.ts`).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};

use serde_json::{Value, json};

use crate::{
    linked_threads,
    pr_github::{Failure, Gh, rest_messages},
    pr_projects::{self, Project},
    pr_service,
    state::AppState,
};

const DEFAULT_CHECK_LOGS: usize = 5;
const CHECK_LOG_MAX_BYTES: usize = 16 * 1024 * 1024;
const ANSWER_LIMIT: usize = 4 * 1024 * 1024;
/// Keeps one minified or progress-bar line from filling the agent's context.
const LOG_TAIL_MAX_CHARS: usize = 32_000;
const NOT_A_JOB: &str = "This check is not a GitHub Actions job, so GitHub cannot re-run it.";
const NO_LOG: &str = "This check is not a GitHub Actions job, so GitHub holds no log for it.";
const ONE_JOB_AT_A_TIME: &str =
    "GitHub re-runs one job of a run at a time. Re-run this one after the other finishes.";

#[derive(Clone)]
struct Check {
    name: String,
    url: Value,
}

/// What GitHub said to one request, apart from a failure of the whole call.
enum Said {
    Body(Vec<u8>, bool),
    /// Not found, or refused, in the words Node uses for each.
    No(String),
}

fn gh<'a>(state: &'a AppState, project: &'a Project) -> Gh<'a> {
    Gh {
        state,
        host: &project.host,
        repository: &project.repository,
        urgent: true,
    }
}

fn ask(gh: &Gh, method: &str, path: &str, limit: usize) -> Result<Said, Failure> {
    let answer = gh.answer(method, path, limit)?;
    if (200..300).contains(&answer.status) {
        return Ok(Said::Body(answer.body, answer.truncated));
    }
    let words = rest_messages(&answer);
    let said = words.join("; ");
    Ok(Said::No(match answer.status {
        404 if said.is_empty() => "GitHub could not find the requested resource.".to_string(),
        404 => format!("GitHub could not find the requested resource. GitHub said: {said}"),
        status if said.is_empty() => format!("GitHub returned HTTP {status}."),
        _ => format!("GitHub returned an error: {said}"),
    }))
}

/// `work` over `items`, `width` at a time, answered in their order.
fn in_parallel<T: Sync, R: Send>(
    items: &[T],
    width: usize,
    work: impl Fn(&T) -> R + Sync,
) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let done = Mutex::new(Vec::with_capacity(items.len()));
    std::thread::scope(|scope| {
        for _ in 0..width.min(items.len()) {
            scope.spawn(|| {
                loop {
                    let at = next.fetch_add(1, Ordering::SeqCst);
                    let Some(item) = items.get(at) else { return };
                    let result = work(item);
                    done.lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push((at, result));
                }
            });
        }
    });
    let mut done = done.into_inner().unwrap_or_else(PoisonError::into_inner);
    done.sort_by_key(|(at, _)| *at);
    done.into_iter().map(|(_, result)| result).collect()
}

/// The number in an Actions job's address, as `gitHubActionsJobId` reads it.
#[doc(hidden)]
pub fn job_id(url: &str) -> Option<String> {
    let digits = |text: &str| {
        let length = text.bytes().take_while(u8::is_ascii_digit).count();
        let (number, rest) = text.split_at(length);
        (!number.is_empty()).then_some((number.to_string(), rest.to_string()))
    };
    let ends = |rest: &str| rest.is_empty() || rest.starts_with(['/', '?', '#']);
    for (at, _) in url.match_indices("/runs/") {
        let Some((_, rest)) = digits(&url[at + 6..]) else {
            continue;
        };
        let Some(rest) = rest
            .strip_prefix("/jobs/")
            .or_else(|| rest.strip_prefix("/job/"))
        else {
            continue;
        };
        if let Some((job, rest)) = digits(rest)
            && ends(&rest)
        {
            return Some(job);
        }
    }
    let mut parts = url.strip_prefix("https://")?.splitn(4, '/');
    let named = (0..3).all(|_| parts.next().is_some_and(|part| !part.is_empty()));
    let (run, rest) = digits(parts.next()?.strip_prefix("runs/")?)?;
    (named && ends(&rest)).then_some(run)
}

/// The last `lines` lines of a log, where a failure usually is, and whether
/// any of it was left out.
#[doc(hidden)]
pub fn tail(text: &str, lines: usize) -> (String, bool) {
    let body = text.strip_suffix('\n').unwrap_or(text);
    let mut units: Vec<u16> = body.encode_utf16().collect();
    if lines > 0 && units.len() > LOG_TAIL_MAX_CHARS + 1 {
        units.drain(..units.len() - LOG_TAIL_MAX_CHARS - 1);
    }
    let breaks: Vec<usize> = units
        .iter()
        .enumerate()
        .filter(|(_, unit)| **unit == u16::from(b'\n'))
        .map(|(at, _)| at)
        .collect();
    let count = breaks.len() + 1;
    let from = if lines == 0 || count <= lines {
        0
    } else {
        breaks.get(count - lines - 1).map_or(0, |at| at + 1)
    };
    let log = &units[from..];
    if log.len() <= LOG_TAIL_MAX_CHARS {
        return (String::from_utf16_lossy(log), count > lines);
    }
    let mut start = log.len() - LOG_TAIL_MAX_CHARS;
    if (0xD800..0xDC00).contains(&log[start - 1]) && (0xDC00..0xE000).contains(&log[start]) {
        start += 1;
    }
    (String::from_utf16_lossy(&log[start..]), true)
}

/// The checks asked for: the named one, else those that failed or were
/// cancelled.
fn select(gh: &Gh, number: u64, named: Option<&str>, operation: &str) -> Result<Vec<Check>, Value> {
    let read = gh
        .checked(number)
        .map_err(|failure| pr_service::wire(operation, &failure))?;
    let all: Vec<&Value> = read["checks"].as_array().into_iter().flatten().collect();
    let wanted = named.map(|name| name.trim().to_lowercase());
    let matches: Vec<Check> = all
        .iter()
        .filter(|check| match &wanted {
            None => matches!(check["status"].as_str(), Some("failure" | "cancelled")),
            Some(name) => check["name"].as_str().unwrap_or_default().to_lowercase() == *name,
        })
        .map(|check| Check {
            name: check["name"].as_str().unwrap_or_default().to_string(),
            url: check["url"].clone(),
        })
        .collect();
    if let Some(given) = named
        && matches.is_empty()
    {
        let names = all
            .iter()
            .filter_map(|check| check["name"].as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let names = if names.is_empty() { "none" } else { &names };
        return Err(pr_service::operation_error(
            operation,
            &format!("No check is named {given}. Checks: {names}."),
        ));
    }
    Ok(matches)
}

fn log_entry(check: &Check, log: Value, truncated: bool, detail: Value) -> Value {
    json!({"name": check.name, "url": check.url, "log": log,
           "truncated": truncated, "detail": detail})
}

/// Why a job has no log, as its check run says: a job that never started or
/// whose log expired has none. An Actions job id is its check run id.
fn missing_log(gh: &Gh, root: &str, job: &str, fallback: String) -> Result<String, Failure> {
    let paths = [
        format!("{root}/check-runs/{job}"),
        format!("{root}/check-runs/{job}/annotations?per_page=50"),
    ];
    let mut read = in_parallel(&paths, 2, |path| ask(gh, "GET", path, ANSWER_LIMIT)).into_iter();
    let (Some(run), Some(annotations)) = (read.next(), read.next()) else {
        return Ok(fallback);
    };
    let body = |said: Said| match said {
        Said::Body(body, _) => serde_json::from_slice::<Value>(&body).ok(),
        Said::No(_) => None,
    };
    let (run, annotations) = (body(run?), body(annotations?));
    let (Some(run), Some(Value::Array(annotations))) = (run, annotations) else {
        return Ok(fallback);
    };
    let concluded = run["conclusion"]
        .as_str()
        .filter(|conclusion| !conclusion.is_empty())
        .map(|conclusion| format!("; it concluded {conclusion}"))
        .unwrap_or_default();
    let mut lines = vec![format!("GitHub returned no log for this job{concluded}.")];
    for key in ["title", "summary"] {
        if let Some(text) = run["output"][key].as_str() {
            lines.push(text.to_string());
        }
    }
    for annotation in &annotations {
        let Some(message) = annotation["message"].as_str() else {
            return Ok(fallback);
        };
        lines.push(match annotation["annotation_level"].as_str() {
            Some(level) if !level.is_empty() => format!("{level}: {message}"),
            _ => message.to_string(),
        });
    }
    lines.retain(|line| !line.trim().is_empty());
    Ok(lines.join("\n"))
}

/// The tails of the failing checks' logs, or only the named one's. `input` is
/// `{projectId, host, repository, number, check?, tailLines}`; the answer is
/// Node's list of `{name, url, log, truncated, detail}`.
pub fn check_logs(state: &AppState, input: &Value) -> Result<Value, Value> {
    let project = pr_projects::require(state, input)?;
    let gh = gh(state, &project);
    let number = input["number"].as_u64().unwrap_or_default();
    let named = input["check"].as_str();
    let lines = usize::try_from(input["tailLines"].as_u64().unwrap_or(200)).unwrap_or(usize::MAX);
    let mut shown = select(&gh, number, named, "checkLogs")?;
    // Many failing checks would flood the agent's context; the rest stay a
    // name away.
    let rest = if named.is_none() && shown.len() > DEFAULT_CHECK_LOGS {
        shown.split_off(DEFAULT_CHECK_LOGS)
    } else {
        Vec::new()
    };
    let root = format!("repos/{}", project.repository);
    let logs = in_parallel(&shown, 4, |check| -> Result<Value, Failure> {
        let Some(job) = check.url.as_str().and_then(job_id) else {
            return Ok(log_entry(check, Value::Null, false, json!(NO_LOG)));
        };
        let path = format!("{root}/actions/jobs/{job}/logs");
        Ok(match ask(&gh, "GET", &path, CHECK_LOG_MAX_BYTES)? {
            Said::Body(body, truncated) => {
                let (log, clipped) = tail(&String::from_utf8_lossy(&body), lines);
                let detail = truncated.then_some("The log is too large; this is from its start.");
                log_entry(check, json!(log), clipped || truncated, json!(detail))
            }
            Said::No(words) => {
                let detail = missing_log(&gh, &root, &job, words)?;
                log_entry(check, Value::Null, false, json!(detail))
            }
        })
    });
    let mut answer = Vec::new();
    for log in logs {
        answer.push(log.map_err(|failure| pr_service::wire("checkLogs", &failure))?);
    }
    answer.extend(rest.iter().map(|check| {
        log_entry(
            check,
            Value::Null,
            false,
            json!("Not read, to keep the reply short. Ask for this check by name."),
        )
    }));
    Ok(Value::Array(answer))
}

struct Located {
    check: Check,
    job: Option<String>,
    run: Option<u64>,
    detail: Option<String>,
}

fn locate(gh: &Gh, root: &str, check: &Check) -> Result<Located, Failure> {
    let located = |job: Option<String>, run: Option<u64>, detail: Option<String>| Located {
        check: check.clone(),
        job,
        run,
        detail,
    };
    let Some(job) = check.url.as_str().and_then(job_id) else {
        return Ok(located(None, None, Some(NOT_A_JOB.to_string())));
    };
    Ok(
        match ask(gh, "GET", &format!("{root}/jobs/{job}"), ANSWER_LIMIT)? {
            Said::No(words) => located(Some(job), None, Some(words)),
            Said::Body(body, _) => match serde_json::from_slice::<Value>(&body)
                .ok()
                .and_then(|found| found["run_id"].as_u64())
            {
                Some(run) => located(Some(job), Some(run), None),
                None => located(Some(job), None, Some(NOT_A_JOB.to_string())),
            },
        },
    )
}

/// A run's failed jobs, or none when they cannot all be seen.
fn failed_jobs(gh: &Gh, root: &str, run: u64) -> Result<HashSet<String>, Failure> {
    let path = format!("{root}/runs/{run}/jobs?filter=latest&per_page=100");
    let Said::Body(body, _) = ask(gh, "GET", &path, ANSWER_LIMIT)? else {
        return Ok(HashSet::new());
    };
    let found: Value = serde_json::from_slice(&body).unwrap_or_default();
    let (Some(total), Some(jobs)) = (found["total_count"].as_u64(), found["jobs"].as_array())
    else {
        return Ok(HashSet::new());
    };
    if total > jobs.len() as u64 {
        return Ok(HashSet::new());
    }
    Ok(jobs
        .iter()
        .filter(|job| {
            matches!(
                job["conclusion"].as_str(),
                Some("failure" | "cancelled" | "timed_out" | "startup_failure")
            )
        })
        .filter_map(|job| job["id"].as_u64())
        .map(|id| id.to_string())
        .collect())
}

fn post(gh: &Gh, path: &str) -> Result<Option<String>, Failure> {
    Ok(match ask(gh, "POST", path, ANSWER_LIMIT)? {
        Said::Body(..) => None,
        Said::No(words) => Some(words),
    })
}

fn rerun(gh: &Gh, repository: &str, checks: &[Check]) -> Result<Vec<Value>, Failure> {
    let root = format!("repos/{repository}/actions");
    let mut located = Vec::new();
    for found in in_parallel(checks, 4, |check| locate(gh, &root, check)) {
        located.push(found?);
    }
    // GitHub refuses a second job re-run while the run re-runs, so a run's
    // jobs go together.
    let mut runs: Vec<(u64, Vec<String>)> = Vec::new();
    for entry in &located {
        let (Some(run), Some(job)) = (entry.run, &entry.job) else {
            continue;
        };
        match runs.iter_mut().find(|(found, _)| *found == run) {
            Some((_, jobs)) => jobs.push(job.clone()),
            None => runs.push((run, vec![job.clone()])),
        }
    }
    let asked = in_parallel(&runs, 2, |(run, jobs)| {
        let mut outcomes: Vec<(String, Option<String>)> = Vec::new();
        let Some((first, rest)) = jobs.split_first() else {
            return Ok(outcomes);
        };
        if !rest.is_empty() {
            // Re-running a run's failed jobs fits only when they are exactly
            // the selection.
            let failed = failed_jobs(gh, &root, *run)?;
            if failed.len() == jobs.len() && jobs.iter().all(|job| failed.contains(job)) {
                let detail = post(gh, &format!("{root}/runs/{run}/rerun-failed-jobs"))?;
                return Ok(jobs
                    .iter()
                    .map(|job| (job.clone(), detail.clone()))
                    .collect());
            }
        }
        outcomes.push((
            first.clone(),
            post(gh, &format!("{root}/jobs/{first}/rerun"))?,
        ));
        outcomes.extend(
            rest.iter()
                .map(|job| (job.clone(), Some(ONE_JOB_AT_A_TIME.to_string()))),
        );
        Ok::<_, Failure>(outcomes)
    });
    let mut outcomes: HashMap<String, Option<String>> = HashMap::new();
    for run in asked {
        outcomes.extend(run?);
    }
    Ok(located
        .into_iter()
        .map(|entry| {
            let outcome = match (entry.run, &entry.job) {
                (Some(_), Some(job)) => outcomes.get(job).cloned().flatten(),
                _ => entry.detail,
            };
            json!({"name": entry.check.name, "rerun": entry.run.is_some() && outcome.is_none(),
                   "detail": outcome})
        })
        .collect())
}

/// Re-runs the failing checks, or only the named one, for the thread asking.
/// `input` is `{projectId, host, repository, number, check?}`; the answer is
/// Node's list of `{name, rerun, detail}`.
pub fn rerun_checks(
    state: &AppState,
    thread_id: Option<&str>,
    input: &Value,
) -> Result<Value, Value> {
    let project = pr_projects::require(state, input)?;
    let gh = gh(state, &project);
    let number = input["number"].as_u64().unwrap_or_default();
    let reference = json!({
        "projectId": project.id,
        "host": project.host,
        "repository": project.repository,
        "number": number,
    });
    // A cached failed job may have been retried or superseded since it was
    // shown.
    pr_service::forget(Some(&reference));
    let checks = select(&gh, number, input["check"].as_str(), "rerunChecks")?;
    if checks.is_empty() {
        return Ok(json!([]));
    }
    let answered = rerun(&gh, &project.repository, &checks);
    // A failure can follow a run that already restarted, so readers refresh
    // either way.
    pr_service::forget(Some(&reference));
    let scope = linked_threads::refresh_scope(&project, &json!(number));
    linked_threads::emit_refresh(Some(scope), Some("checks-rerun"));
    let answered = answered.map_err(|failure| pr_service::wire("rerunChecks", &failure))?;
    if answered.iter().any(|check| check["rerun"] == true)
        && let Some(thread_id) = thread_id
        && let Some(pulls) = state.chat.as_ref().and_then(|chat| chat.pulls.get())
    {
        pulls.checks_reran(thread_id);
    }
    Ok(Value::Array(answered))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_job_ids_and_log_tails_as_node_does() {
        let ids = [
            ("https://github.com/o/r/actions/runs/5/job/42", Some("42")),
            (
                "https://github.com/o/r/actions/runs/5/jobs/42?pr=1",
                Some("42"),
            ),
            ("https://github.com/o/r/runs/77", Some("77")),
            ("https://github.com/o/r/actions/runs/5", None),
            ("https://ci.invalid/build", None),
        ];
        for (url, id) in ids {
            assert_eq!(job_id(url).as_deref(), id, "{url}");
        }
        assert_eq!(tail("a\nb\nc\n", 2), ("b\nc".to_string(), true));
        assert_eq!(tail("a\nb\n", 2), ("a\nb".to_string(), false));
        let long = format!("x\u{1F600}{}", "y".repeat(LOG_TAIL_MAX_CHARS - 1));
        assert_eq!(tail(&long, 5), ("y".repeat(LOG_TAIL_MAX_CHARS - 1), true));
    }
}
