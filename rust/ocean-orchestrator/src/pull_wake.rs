//! Waking a thread about a watched pull request
//! (`thread.pull-request-watch.sync` of `Orchestrator.ts`), and what becomes of
//! a wake left waiting behind a run.

use serde_json::{Map, Value, json};

use crate::{
    Emitter, Env, Plan, Refusal, State, messages, pulls, queue, rejected, rules::*, state::Table,
    time::parse_iso_utc_ms,
};

const WATCHING_EACH: &str = "Look into each item and act on it as your task requires. Each PR Ocean still watches stays linked and watched, so do not link, watch, or list them again. End your turn when you are done, and Ocean wakes you on the next change. When you hand the work back to the user, call unwatch_pull_request for each first so the thread returns to their inbox.";
/// How one pull request's wake ends while its watch goes on.
pub const WATCHING: &str = "Look into each item and act on it as your task requires. This PR stays linked and watched, so do not link, watch, or list it again. End your turn when you are done, and Ocean wakes you on the next change. When you hand the work back to the user, call unwatch_pull_request first so the thread returns to their inbox.";

/// A wake: the message's text and the notification shown for it.
#[derive(Debug, Clone, PartialEq)]
pub struct Wake {
    pub text: String,
    pub outcome: &'static str,
    pub summary: String,
}

impl Wake {
    pub fn notification(&self) -> Value {
        json!({
            "source": { "kind": "monitor" },
            "outcome": self.outcome,
            "summary": self.summary,
        })
    }
}

/// One wake for several pull requests of one thread.
pub fn combine(wakes: &[Wake]) -> Option<Wake> {
    if wakes.len() <= 1 {
        return wakes.first().cloned();
    }
    let closing = format!("\n\n{WATCHING}");
    let watching = wakes.iter().any(|wake| wake.text.ends_with(&closing));
    let mut parts: Vec<&str> = wakes
        .iter()
        .map(|wake| wake.text.strip_suffix(&closing).unwrap_or(&wake.text))
        .collect();
    if watching {
        parts.push(WATCHING_EACH);
    }
    let outcome = if wakes.iter().any(|wake| wake.outcome == "failed") {
        "failed"
    } else if wakes.iter().all(|wake| wake.outcome == "completed") {
        "completed"
    } else {
        "updated"
    };
    Some(Wake {
        text: parts.join("\n\n"),
        outcome,
        summary: wakes
            .iter()
            .map(|wake| wake.summary.as_str())
            .collect::<Vec<_>>()
            .join("; "),
    })
}

fn visible_link<'a>(thread: &'a Value, of: &Value) -> Option<&'a Value> {
    thread["pullRequests"]
        .as_array()?
        .iter()
        .find(|link| pulls::visible(link) && same_pull_request(link, of))
}

fn same_pull_request(link: &Value, of: &Value) -> bool {
    let host = |value: &Value| {
        opt_text(value, "authority")
            .unwrap_or_else(|| text(value, "host"))
            .trim()
            .to_lowercase()
    };
    let repository = |value: &Value| text(value, "repository").trim().to_lowercase();
    link["number"] == of["number"] && repository(link) == repository(of) && host(link) == host(of)
}

/// Whether a link's last reading already ended the watch begun at
/// `started_at`. A restarted watch can see a closed reading from before the
/// pull request reopened.
fn snapshot_ends_watch(snapshot: &Value, started_at: &str) -> bool {
    let at = |value: &str| parse_iso_utc_ms(value);
    match snapshot["state"].as_str() {
        Some("merged") => true,
        Some("closed") => at(text(snapshot, "syncedAt")) >= at(started_at),
        _ => false,
    }
}

/// The message a read with news sends, once its changes to the links are
/// made. `None` when the news is outdated: the pull request has ended since.
/// `entries` are the command's own and the others beside it.
pub(crate) fn message(
    thread: &Value,
    command: &Value,
    entries: &[Value],
) -> Result<Option<Value>, Refusal> {
    let Some(wake) = command.get("wake") else {
        return Ok(None);
    };
    let inactive = set(thread, "archivedAt")
        || text(thread, "settledOverride") == "settled"
        || set(thread, "settledAt")
        || matches!(text(&thread["handoff"], "state"), "departing" | "departed")
        || text(&thread["lineage"], "relationshipToParent") == "subagent"
            && text(thread, "creationSource") == "provider";
    let monitor = text(&wake["notification"]["source"], "kind") == "monitor";
    let includes_remarks = |at: usize, entry: &Value| {
        if at == 0 {
            flag(wake, "includesRemarks")
        } else {
            flag(entry, "includesRemarks")
        }
    };
    // An idle thread starts at once, past the checks a queued wake gets.
    let outdated: Vec<bool> = entries
        .iter()
        .map(|entry| {
            monitor
                && !entry["watch"].is_null()
                && visible_link(thread, entry).is_some_and(|link| {
                    snapshot_ends_watch(&link["snapshot"], text(entry, "startedAt"))
                })
        })
        .collect();
    // A push or rerun during the read makes its news on checks the replaced
    // head's. The read after it reports instead.
    let raced = entries.iter().enumerate().any(|(at, entry)| {
        !entry["watch"].is_null()
            && !includes_remarks(at, entry)
            && entry.get("checksPendingBefore").is_some()
            && visible_link(thread, entry)
                .is_none_or(|link| link["watch"].get("checksPending").is_none())
    });
    // One wake cannot drop the news of just some of its pull requests; the
    // sender splits it.
    if inactive || raced || entries.len() > 1 && outdated.contains(&true) {
        return Err(rejected(pulls::WATCH_MOVED));
    }
    if outdated.first() == Some(&true) {
        return Ok(None);
    }
    let sections = wake["sections"].as_array();
    let stamps: Vec<Value> = entries
        .iter()
        .enumerate()
        .map(|(at, entry)| {
            let head = if includes_remarks(at, entry) {
                Value::Null
            } else {
                entry["watch"]["headSha"].clone()
            };
            let mut stamp = json!({
                "host": text(entry, "host").trim().to_lowercase(),
                "repository": text(entry, "repository").trim().to_lowercase(),
                "number": entry["number"],
                "watchStartedAt": entry["startedAt"],
                "headSha": head,
            });
            if entry["watch"].is_null() {
                stamp["watchEnded"] = json!(true);
            }
            if entries.len() > 1
                && let Some(section) = sections.and_then(|sections| sections.get(at))
            {
                stamp["section"] = section.clone();
            }
            stamp
        })
        .collect();
    let mut notification = wake["notification"].clone();
    if monitor {
        notification["source"] = monitor_source(&stamps);
    }
    Ok(Some(json!({
        "type": "message.dispatch",
        "commandId": command["commandId"],
        "threadId": command["threadId"],
        "messageId": wake["messageId"],
        "text": wake["text"],
        "notification": notification,
        "attachments": [],
        "dispatchMode": { "type": "queue_after_active" },
        "createdBy": "agent",
        "creationSource": "server",
    })))
}

fn monitor_source(stamps: &[Value]) -> Value {
    let mut source = json!({ "kind": "monitor" });
    if let Some((first, rest)) = stamps.split_first() {
        source["pullRequest"] = first.clone();
        if !rest.is_empty() {
            source["otherPullRequests"] = json!(rest);
        }
    }
    source
}

/// Sends the message `message` built, to the thread as the read left it.
pub(crate) fn send(
    state: &dyn State,
    message: &Value,
    thread: Value,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    messages::dispatch_to(state, message, thread, env, emit)
}

/// The pull requests a message wakes its thread about.
fn stamps(message: Option<&Value>) -> Vec<&Value> {
    let Some(source) = message
        .and_then(|message| message.get("notification"))
        .map(|notification| &notification["source"])
        .filter(|source| text(source, "kind") == "monitor" && set(source, "pullRequest"))
    else {
        return Vec::new();
    };
    std::iter::once(&source["pullRequest"])
        .chain(source["otherPullRequests"].as_array().into_iter().flatten())
        .collect()
}

fn stale_stamp(thread: &Value, messages: &[Value], stamp: &Value) -> bool {
    let Some(link) = visible_link(thread, stamp) else {
        return true;
    };
    let started = text(stamp, "watchStartedAt");
    let watch = link.get("watch");
    if flag(stamp, "watchEnded") {
        // The final notice outlives its watch, but a new watch replaces it.
        let latest = watch.or_else(|| link.get("endedWatch"));
        return latest.is_none_or(|latest| text(latest, "startedAt") != started);
    }
    let Some(watch) = watch else {
        // A watch the server ended with a final notice still owes the wakes it
        // queued before it.
        let noticed = messages.iter().any(|message| {
            stamps(Some(message)).into_iter().any(|ending| {
                flag(ending, "watchEnded")
                    && text(ending, "watchStartedAt") == started
                    && same_pull_request(ending, stamp)
            })
        });
        return !noticed
            || text(&link["endedWatch"], "startedAt") != started
            || snapshot_ends_watch(&link["snapshot"], started);
    };
    text(watch, "startedAt") != started
        || !stamp["headSha"].is_null() && watch["headSha"] != stamp["headSha"]
        || snapshot_ends_watch(&link["snapshot"], text(watch, "startedAt"))
}

fn run_message<'a>(messages: &'a [Value], run: &Value) -> Option<&'a Value> {
    by_id(messages, text(run, "userMessageId"))
}

/// A push cleared the answer of every watch this wake names, and none has read
/// its new head yet. The wake waits for those reads.
pub(crate) fn awaits_read(thread: &Value, messages: &[Value], run: &Value) -> bool {
    let current: Vec<&Value> = stamps(run_message(messages, run))
        .into_iter()
        .filter(|stamp| !stale_stamp(thread, messages, stamp))
        .collect();
    !current.is_empty()
        && current.iter().all(|stamp| {
            // A wake with remarks has no head, since a push does not make its
            // news stale.
            !stamp["headSha"].is_null()
                && !flag(stamp, "watchEnded")
                && visible_link(thread, stamp).is_some_and(|link| {
                    link.get("watch").is_some_and(|watch| {
                        watch["startedAt"] == stamp["watchStartedAt"]
                            && watch.get("checksPending").is_none()
                    })
                })
        })
}

fn stale(thread: &Value, messages: &[Value], run: &Value) -> bool {
    let named = stamps(run_message(messages, run));
    !named.is_empty()
        && named
            .iter()
            .all(|stamp| stale_stamp(thread, messages, stamp))
}

/// A waiting wake about several pull requests, rebuilt from the ones still
/// current; `None` when it needs no change.
fn current_wake(thread: &Value, messages: &[Value], run: &Value) -> Option<Value> {
    let message = run_message(messages, run)?;
    let named = stamps(Some(message));
    if named.len() < 2 {
        return None;
    }
    let current: Vec<&Value> = named
        .iter()
        .copied()
        .filter(|stamp| !stale_stamp(thread, messages, stamp))
        .collect();
    if current.is_empty() || current.len() == named.len() {
        return None;
    }
    let wakes: Vec<Wake> = current
        .iter()
        .filter_map(|stamp| {
            let section = stamp.get("section")?;
            Some(Wake {
                text: text(section, "text").to_string(),
                outcome: match text(section, "outcome") {
                    "failed" => "failed",
                    "completed" => "completed",
                    _ => "updated",
                },
                summary: text(section, "summary").to_string(),
            })
        })
        .collect();
    if wakes.len() != current.len() {
        return None;
    }
    let combined = combine(&wakes)?;
    let mut stamped: Vec<Value> = current.into_iter().cloned().collect();
    if let [only] = stamped.as_mut_slice()
        && let Some(fields) = only.as_object_mut()
    {
        fields.remove("section");
    }
    let mut rebuilt: Map<String, Value> = message.as_object()?.clone();
    let mut notification = combined.notification();
    notification["source"] = monitor_source(&stamped);
    rebuilt.insert("text".to_string(), json!(combined.text));
    rebuilt.insert("notification".to_string(), notification);
    Some(Value::Object(rebuilt))
}

/// What to write before the queue starts: wakes that no longer hold are
/// cancelled, and one that partly holds is rebuilt.
pub fn tidy_queued_wakes(
    state: &dyn State,
    thread_id: &str,
    queued_run_id: Option<&str>,
    env: &mut Env<'_>,
) -> Result<Plan, Refusal> {
    let Some(thread) = state.thread(thread_id)? else {
        return Ok(Plan::default());
    };
    let mut runs = state.rows(thread_id, Table::Runs)?;
    if set(&thread, "archivedAt") || set(&thread, "deletedAt") || runs.iter().any(is_active_run) {
        return Ok(Plan::default());
    }
    let messages = state.rows(thread_id, Table::Messages)?;
    let mut emit = Emitter::new(&format!("command:system:pull-request-wakes:{thread_id}"));
    let next = loop {
        let next = match queued_run_id {
            Some(id) => by_id(&runs, id).filter(|run| text(run, "status") == "queued"),
            None => queued_runs_in_delivery_order(&runs, &messages)
                .into_iter()
                .find(|run| !flag(run, "queueHeld") && !awaits_read(&thread, &messages, run)),
        };
        let Some(run) = next.filter(|run| stale(&thread, &messages, run)).cloned() else {
            break next.cloned();
        };
        queue::cancel_run(state, thread_id, &run, env, &mut emit)?;
        for held in &mut runs {
            if held["id"] == run["id"] {
                held["status"] = json!("cancelled");
            }
        }
    };
    if let Some(run) = next
        && let Some(mut rebuilt) = current_wake(&thread, &messages, &run)
    {
        rebuilt["updatedAt"] = json!(env.now_iso());
        let provider = text(&run, "providerInstanceId").to_string();
        let run_id = text(&run, "id").to_string();
        let node_id = opt_text(&run, "rootNodeId").map(str::to_string);
        let mut meta = crate::emit::Meta::run(&run_id, &provider);
        if let Some(node_id) = &node_id {
            meta = meta.node(node_id);
        }
        emit.event(env, "message.updated", thread_id, meta, rebuilt);
    }
    Ok(emit.finish())
}
