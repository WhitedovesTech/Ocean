//! Starting and stopping a thread's watch on a pull request
//! (`PullRequestWatchService.ts`, with `pullRequestTarget.ts` for GitHub).

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use rusqlite::OptionalExtension;
use serde_json::{Value, json};
use url::Url;

use super::{Failed, PullRequests, link_key, lock, normalized, visible};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchError {
    /// The name Node's error has.
    pub tag: &'static str,
    pub message: String,
}

impl WatchError {
    fn new(tag: &'static str, message: impl Into<String>) -> Self {
        Self {
            tag,
            message: message.into(),
        }
    }

    fn failed() -> Self {
        Self::new(
            "PullRequestWatchFailedError",
            "Could not change whether the pull request is watched.",
        )
    }

    pub fn value(&self) -> Value {
        json!({ "_tag": self.tag, "message": self.message })
    }
}

/// Calls are ordered as they arrive. A start must not register its watch after
/// a later stop for the same thread and pull request, or it would undo a stop
/// that already returned.
#[derive(Default)]
pub(crate) struct Calls {
    order: Mutex<Order>,
}

#[derive(Default)]
struct Order {
    last: u64,
    in_flight: BTreeSet<u64>,
    stopped_by: HashMap<String, u64>,
    /// Only a stop that ended the exact watch a concurrent start saw lets it
    /// start again.
    last_stop: HashMap<String, Stop>,
    locks: HashMap<String, Arc<Mutex<()>>>,
}

struct Stop {
    call: u64,
    through: u64,
    ended_started_at: String,
}

struct Call<'a> {
    calls: &'a Calls,
    number: u64,
}

impl Drop for Call<'_> {
    fn drop(&mut self) {
        let mut order = lock(&self.calls.order);
        order.in_flight.remove(&self.number);
        let oldest = order.in_flight.first().copied().unwrap_or(u64::MAX);
        order.stopped_by.retain(|_, stop| *stop >= oldest);
        order.last_stop.retain(|_, stop| stop.through >= oldest);
        order.locks.retain(|_, held| Arc::strong_count(held) > 1);
    }
}

struct Resolved {
    host: String,
    repository: String,
    number: u64,
    url: String,
}

fn invalid_url() -> WatchError {
    WatchError::new(
        "PullRequestUrlInvalidError",
        "This is not a recognised pull request URL. For other HTTP(S) URLs, also pass repository and number.",
    )
}

/// The key a GitHub pull request address names.
pub(crate) fn parse_url(url: &str) -> Option<(String, String, u64)> {
    let url = Url::parse(url).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let mut parts = url.path().strip_prefix('/')?.split('/');
    let owner = parts.next().filter(|part| !part.is_empty())?;
    let name = parts.next().filter(|part| !part.is_empty())?;
    if parts.next() != Some("pull") {
        return None;
    }
    let number = parts
        .next()
        .filter(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))?
        .parse::<u64>()
        .ok()
        .filter(|number| *number > 0)?;
    let (host, repository) = normalized(url.host_str()?, &format!("{owner}/{name}"));
    Some((host, repository, number))
}

fn repository_path(repository: &str) -> bool {
    let segments: Vec<&str> = repository.split('/').collect();
    segments.len() == 2
        && segments.iter().all(|segment| {
            !matches!(*segment, "" | "." | "..")
                && segment
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
        })
}

impl PullRequests {
    fn resolve_target(&self, target: &Value, project_id: &str) -> Result<Resolved, WatchError> {
        if let Some(url) = target["url"].as_str() {
            let (host, repository, number) = parse_url(url).ok_or_else(invalid_url)?;
            return Ok(Resolved {
                host,
                repository,
                number,
                url: url.to_string(),
            });
        }
        // A bare number names a PR in the project's own repository.
        let project = self.inner.host.project_repository(project_id);
        let given_host = target["host"].as_str();
        let hostname = |host: &str| {
            Url::parse(&format!("https://{host}"))
                .ok()
                .and_then(|url| url.host_str().map(String::from))
        };
        let on_project_host = given_host.is_none_or(|given| {
            project
                .as_ref()
                .is_none_or(|(host, _)| hostname(given) == hostname(host))
        });
        let repository = target["repository"].as_str().map(String::from).or_else(|| {
            project
                .as_ref()
                .filter(|_| on_project_host)
                .map(|(_, repository)| repository.clone())
        });
        let (Some(repository), Some(number)) = (repository, target["number"].as_u64()) else {
            return Err(WatchError::new(
                "PullRequestTargetIncompleteError",
                "Pass either url, or both repository and number.",
            ));
        };
        let Some(host) = given_host
            .map(String::from)
            .or_else(|| project.as_ref().map(|(host, _)| host.clone()))
        else {
            return Err(WatchError::new(
                "PullRequestHostRequiredError",
                "This thread's project has no recognised remote. Pass host or url.",
            ));
        };
        let (host, repository) = (host.to_lowercase(), repository.to_lowercase());
        if !crate::repo_identity::is_github_name(&host) {
            return Err(WatchError::new(
                "PullRequestUrlUnavailableError",
                "This thread's project is on a host with no known pull request URL shape. Pass url.",
            ));
        }
        if !repository_path(&repository) || number == 0 {
            return Err(WatchError::new(
                "PullRequestRepositoryInvalidError",
                "Pass repository as owner/repo, without the host.",
            ));
        }
        let url = format!("https://{host}/{repository}/pull/{number}");
        let (host, repository) = normalized(&host, &repository);
        Ok(Resolved {
            host,
            repository,
            number,
            url,
        })
    }

    fn thread(&self, thread_id: &str) -> Result<Value, WatchError> {
        let id = thread_id.to_string();
        let found = self.inner.writer.run(move |conn| {
            conn.query_row(
                "SELECT payload_json FROM orchestration_v2_projection_threads
                 WHERE thread_id = ?1 AND deleted_at IS NULL",
                [id],
                |row| row.get::<_, String>(0),
            )
            .optional()
        });
        match found {
            Ok(Ok(Some(text))) => serde_json::from_str(&text).map_err(|_| WatchError::failed()),
            Ok(Ok(None)) => Err(WatchError::new(
                "PullRequestWatchThreadNotFoundError",
                format!("Thread {thread_id} was not found."),
            )),
            _ => Err(WatchError::failed()),
        }
    }

    /// Starts or stops the thread's watch on `target`, `{url?, repository?,
    /// number?, host?}`. `until` is `checks` or `merged`. The answer is Node's
    /// `{host, repository, number, url, watching, wasWatching, state?,
    /// checksState?, snoozedUntil?}`.
    pub fn set_watching(
        &self,
        thread_id: &str,
        target: &Value,
        watching: bool,
        until: Option<&str>,
    ) -> Result<Value, WatchError> {
        let calls = &self.inner.calls;
        let call = {
            let mut order = lock(&calls.order);
            order.last += 1;
            let number = order.last;
            order.in_flight.insert(number);
            Call { calls, number }
        };
        let thread = self.thread(thread_id)?;
        let project_id = thread["projectId"].as_str().unwrap_or_default();
        let target = self.resolve_target(target, project_id)?;
        let wanted = json!({
            "host": target.host,
            "repository": target.repository,
            "number": target.number,
        });
        let wanted_key = link_key(&wanted);
        // A link made before a repository rename keeps the old name, while its
        // URL names the new one.
        let before = visible(&thread)
            .find(|link| link_key(link) == wanted_key)
            .or_else(|| {
                visible(&thread).find(|link| {
                    link["url"].as_str().and_then(parse_url).is_some_and(
                        |(host, repository, number)| {
                            host == target.host
                                && repository == target.repository
                                && number == target.number
                        },
                    )
                })
            })
            .cloned();
        let key = before.clone().unwrap_or(wanted);
        let pull = link_key(&key);
        let call_key = format!("{thread_id}\0{pull}");
        if !watching {
            let mut order = lock(&calls.order);
            let latest = order.stopped_by.entry(call_key.clone()).or_insert(0);
            *latest = (*latest).max(call.number);
        } else if thread["lineage"]["relationshipToParent"] == "subagent" {
            return Err(WatchError::new(
                "PullRequestWatchFromSubagentError",
                "This thread is a subagent, so it cannot watch pull requests. Its parent thread owns the pull request: finish your task and report back instead.",
            ));
        }
        let was_watching = before.as_ref().is_some_and(|link| !link["watch"].is_null());
        let answer = |watching: bool| {
            json!({
                "host": target.host,
                "repository": target.repository,
                "number": target.number,
                "url": target.url,
                "watching": watching,
                "wasWatching": was_watching,
            })
        };
        // A watch on an ended PR could only report that it ended, so report it
        // now instead.
        let already_ended = |state: &str| {
            let mut ended = answer(false);
            ended["state"] = json!(state);
            ended
        };
        // A closed snapshot still gets a read below, since it may have
        // reopened.
        if watching
            && before
                .as_ref()
                .is_some_and(|link| link["snapshot"]["state"] == "merged")
        {
            return Ok(already_ended("merged"));
        }
        // A pending rollup has no failure yet, so any failure the first read
        // finds is news.
        let mut checks_pending = None;
        let mut checks_state = None;
        if watching && !was_watching {
            let mut reference = json!({
                "projectId": project_id,
                "host": target.host,
                "repository": target.repository,
                "number": target.number,
            });
            reference["allowStale"] = json!(false);
            match self.inner.host.summary(&reference) {
                Ok(read) => {
                    if let Some(state @ ("merged" | "closed")) = read["state"].as_str() {
                        return Ok(already_ended(state));
                    }
                    checks_pending = Some(read["checksState"] == "pending");
                    checks_state = read.get("checksState").filter(|s| !s.is_null()).cloned();
                }
                Err(Failed::Unavailable(message)) => {
                    return Err(WatchError::new("PullRequestUnavailableError", message));
                }
                // A failed read leaves the seed to the link's last sync.
                Err(_) => {}
            }
        }
        let one_at_a_time = Arc::clone(
            lock(&calls.order)
                .locks
                .entry(call_key.clone())
                .or_default(),
        );
        let after = {
            let _held = lock(&one_at_a_time);
            let expected = {
                let order = lock(&calls.order);
                if watching
                    && order
                        .stopped_by
                        .get(&call_key)
                        .is_some_and(|stop| *stop > call.number)
                {
                    None
                } else {
                    let started = before
                        .as_ref()
                        .and_then(|link| link["watch"]["startedAt"].as_str());
                    let restarts = order.last_stop.get(&call_key).is_some_and(|stop| {
                        stop.call < call.number
                            && stop.through >= call.number
                            && started == Some(stop.ended_started_at.as_str())
                    });
                    Some(match &before {
                        Some(link) if restarts => link["watch"]["startedAt"].clone(),
                        Some(link) => link["endedWatch"]["startedAt"].clone(),
                        None => Value::Null,
                    })
                }
            };
            match expected {
                None => checks_state = None,
                Some(expected) => {
                    let watched = !watching
                        && visible(&self.thread(thread_id)?)
                            .any(|link| link_key(link) == pull && !link["watch"].is_null());
                    let id = uuid::Uuid::new_v4();
                    let mut command = json!({
                        "type": "thread.pull-request.watch",
                        "commandId": format!("server:mcp-pr-watch:{thread_id}:{id}"),
                        "threadId": thread_id,
                        "host": key["host"],
                        "repository": key["repository"],
                        "number": key["number"],
                        "watching": watching,
                    });
                    if watching {
                        command["link"] = json!({ "url": target.url, "source": "agent" });
                        if let Some(until) = until {
                            command["until"] = json!(until);
                        }
                        command["expectedEndedWatch"] = expected;
                        if let Some(pending) = checks_pending {
                            command["checksPending"] = json!(pending);
                        }
                    }
                    self.inner.host.dispatch(command).map_err(|error| {
                        eprintln!("pull request watch change failed: {error}");
                        WatchError::failed()
                    })?;
                    if watched {
                        let now = self.thread(thread_id)?;
                        let ended = visible(&now)
                            .find(|link| link_key(link) == pull && link["watch"].is_null())
                            .and_then(|link| link["endedWatch"]["startedAt"].as_str());
                        if let Some(ended) = ended {
                            let mut order = lock(&calls.order);
                            let through = order.last;
                            order.last_stop.insert(
                                call_key.clone(),
                                Stop {
                                    call: call.number,
                                    through,
                                    ended_started_at: ended.to_string(),
                                },
                            );
                        }
                    }
                }
            }
            self.thread(thread_id)?
        };
        let still = visible(&after).any(|link| link_key(link) == pull && !link["watch"].is_null());
        let mut result = answer(still);
        if let Some(state) = checks_state {
            result["checksState"] = state;
        }
        let now = self.now();
        if !watching
            && let Some(until) = after["snoozedUntil"].as_str()
            && until
                .parse::<jiff::Timestamp>()
                .is_ok_and(|at| at.as_millisecond() > now)
        {
            result["snoozedUntil"] = json!(until);
        }
        Ok(result)
    }
}
