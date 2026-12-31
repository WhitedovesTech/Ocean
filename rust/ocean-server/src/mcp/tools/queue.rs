//! `ocean_thread_transfer`, `ocean_pending_request` and `ocean_queue`: a
//! thread's forks, the questions it is waiting on and the messages it holds.

use serde_json::{Map, Value, json};
use unicode_segmentation::UnicodeSegmentation;

use super::{
    Call,
    context::{
        argument, dispatch, guard_threads, required, store, target, text, unavailable,
        writable_thread,
    },
};
use crate::mcp::reply::{Failure, Outcome};

const DEFAULT_PAGE: usize = 20;
const LISTED_TEXT: usize = 1_000;
const READ_TEXT: usize = 16_000;

/// The records of the thread a call names.
fn records(call: &Call<'_>, arguments: &Value) -> Result<Value, Failure> {
    let thread = target(call, arguments)?;
    store(call)?
        .read_thread_snapshot(text(&thread, "id"))
        .map_err(|_| unavailable())?
        .map(|(_, projection)| projection)
        .ok_or_else(unavailable)
}

fn list<'a>(records: &'a Value, key: &str) -> &'a [Value] {
    records[key].as_array().map_or(&[], Vec::as_slice)
}

pub(super) fn transfer(call: &Call<'_>, arguments: &Value) -> Outcome {
    let action = text(arguments, "action");
    if action == "status" {
        let records = records(call, arguments)?;
        let transfers: Vec<Value> = list(&records, "contextTransfers")
            .iter()
            .map(|one| {
                json!({
                    "id": one["id"],
                    "sourceThreadId": one["sourceThreadId"],
                    "targetThreadId": one["targetThreadId"],
                    "status": one["status"],
                })
            })
            .collect();
        return Ok(json!({ "transfers": transfers }));
    }
    let into = argument(arguments, "targetThreadId");
    guard_threads(call, &[argument(arguments, "threadId"), into])?;
    let source_point = arguments
        .get("sourcePoint")
        .filter(|point| !point.is_null())
        .cloned()
        .unwrap_or_else(|| json!({ "type": "latest_stable" }));
    let source = target(call, arguments)?;
    let command_id = format!("mcp:{}", uuid::Uuid::new_v4());
    let mut command = json!({
        "commandId": command_id,
        "sourceThreadId": source["id"],
        "sourcePoint": source_point,
        "createdBy": "agent",
        "creationSource": "mcp",
    });
    let target_id = if action == "merge_back" {
        required(arguments, "targetThreadId")?;
        let into = json!({ "threadId": into });
        let target = target(call, &into)?;
        command["type"] = json!("thread.merge_back");
        text(&target, "id").to_string()
    } else {
        command["type"] = json!("thread.fork");
        if let Some(title) = arguments["title"].as_str().and_then(first_line) {
            command["title"] = json!(title);
        }
        format!("{command_id}:fork")
    };
    command["targetThreadId"] = json!(target_id);
    let mut result = dispatch(call, command)?;
    result["targetThreadId"] = json!(target_id);
    Ok(result)
}

/// The first line that says something, as a title is one line.
pub(super) fn first_line(title: &str) -> Option<&str> {
    title
        .split(['\r', '\n', '\u{2028}', '\u{2029}'])
        .map(str::trim)
        .find(|line| !line.is_empty())
}

/// The question a thread asked, while it waits.
fn question(records: &Value, request_id: &str) -> Result<Value, Failure> {
    let request = list(records, "runtimeRequests")
        .iter()
        .find(|request| request["id"] == request_id && request["kind"] == "user_input");
    let item = list(records, "turnItems")
        .iter()
        .find(|item| item["type"] == "user_input_request" && item["requestId"] == request_id);
    let (Some(request), Some(item)) = (request, item) else {
        return Err(Failure::invalid(
            "The pending user-input request was not found.",
        ));
    };
    match text(request, "status") {
        "pending" => Ok(item.clone()),
        "resolved" => Err(Failure::invalid(
            "The user-input request was already answered.",
        )),
        status => Err(Failure::invalid(format!(
            "The user-input request is no longer pending ({status})."
        ))),
    }
}

/// Some agents send a question's id wrapped in quotes of its own; one pair is
/// taken off when that names a question no other answer does.
fn answer_keys(answers: &Map<String, Value>, questions: &[&str]) -> Map<String, Value> {
    let unwrapped = |key: &str| -> Option<String> {
        let inner = key.strip_prefix('"')?.strip_suffix('"')?;
        serde_json::from_str::<String>(key)
            .ok()
            .filter(|parsed| questions.contains(&parsed.as_str()))
            .or_else(|| questions.contains(&inner).then(|| inner.to_string()))
    };
    let targets: Vec<(&String, String)> = answers
        .keys()
        .filter(|key| !questions.contains(&key.as_str()))
        .filter_map(|key| Some((key, unwrapped(key)?)))
        .filter(|(_, target)| !answers.contains_key(target))
        .collect();
    answers
        .iter()
        .map(|(key, value)| {
            let renamed = targets
                .iter()
                .find(|(from, _)| *from == key)
                .filter(|(_, to)| targets.iter().filter(|(_, other)| other == to).count() == 1)
                .map(|(_, to)| to.clone());
            (renamed.unwrap_or_else(|| key.clone()), value.clone())
        })
        .collect()
}

pub(super) fn pending_request(call: &Call<'_>, arguments: &Value) -> Outcome {
    let request = argument(arguments, "requestId");
    match text(arguments, "action") {
        "list" => {
            let records = records(call, arguments)?;
            let ids: Vec<&Value> = list(&records, "runtimeRequests")
                .iter()
                .filter(|one| one["kind"] == "user_input" && one["status"] == "pending")
                .map(|one| &one["id"])
                .collect();
            Ok(json!({ "requestIds": ids }))
        }
        "read" => {
            required(arguments, "requestId")?;
            let request = request.unwrap_or_default();
            let item = question(&records(call, arguments)?, request)?;
            Ok(json!({ "requestId": request, "questions": item["questions"] }))
        }
        _ => {
            guard_threads(call, &[argument(arguments, "threadId")])?;
            required(arguments, "requestId")?;
            let answers = required(arguments, "answers")?;
            let request = request.unwrap_or_default();
            let records = records(call, arguments)?;
            let item = question(&records, request)?;
            let questions: Vec<&str> = list(&item, "questions")
                .iter()
                .filter_map(|question| question["id"].as_str())
                .collect();
            let answers = answers.as_object().cloned().unwrap_or_default();
            dispatch(
                call,
                json!({
                    "type": "runtime-request.respond",
                    "threadId": records["thread"]["id"],
                    "requestId": request,
                    "answers": answer_keys(&answers, &questions),
                    "createdBy": "agent",
                    "creationSource": "mcp",
                    "answeredBy": { "threadId": call.caller.thread_id },
                }),
            )
        }
    }
}

/// Node's `queuedRunsInDeliveryOrder`: wakes keep their own lanes, which
/// interleave by when each was asked for.
fn delivery_order(records: &Value) -> Vec<&Value> {
    let lane = |run: &Value| -> usize {
        list(records, "messages")
            .iter()
            .find(|message| message["id"] == run["userMessageId"])
            .map_or(2, |message| {
                if !message["delegatedCompletion"].is_null() {
                    0
                } else if !message["notification"].is_null() {
                    1
                } else {
                    2
                }
            })
    };
    let ordinal = |run: &Value| run["ordinal"].as_i64().unwrap_or(0);
    let mut queued: Vec<&Value> = list(records, "runs")
        .iter()
        .filter(|run| run["status"] == "queued")
        .collect();
    queued.sort_by_key(|run| {
        (
            run["queuePosition"]
                .as_i64()
                .unwrap_or_else(|| ordinal(run)),
            ordinal(run),
        )
    });
    let mut lanes: [std::collections::VecDeque<&Value>; 3] = Default::default();
    for run in &queued {
        lanes[lane(run)].push_back(run);
    }
    if lanes[2].len() == queued.len() {
        return queued;
    }
    let mut ordered = Vec::with_capacity(queued.len());
    loop {
        let next = lanes
            .iter()
            .enumerate()
            .filter_map(|(index, lane)| Some((lane.front()?, index)))
            .min_by_key(|(run, index)| (super::context::epoch_ms(&run["requestedAt"]), *index))
            .map(|(_, index)| index);
        let Some(run) = next.and_then(|index| lanes[index].pop_front()) else {
            return ordered;
        };
        ordered.push(run);
    }
}

/// The first `limit` characters, without splitting what reads as one.
fn cut(message: &str, limit: usize) -> &str {
    let units: usize = message.chars().take(limit).map(char::len_utf16).sum();
    if message.chars().nth(limit).is_none() {
        return message;
    }
    let mut kept = 0;
    let mut used = 0;
    for grapheme in message.graphemes(true) {
        used += grapheme.encode_utf16().count();
        if used > units {
            break;
        }
        kept += grapheme.len();
    }
    &message[..kept]
}

fn entry(records: &Value, run_id: &Value, limit: usize) -> Option<Value> {
    let run = list(records, "runs")
        .iter()
        .find(|run| run["id"] == *run_id && run["status"] == "queued")?;
    let message = list(records, "messages")
        .iter()
        .find(|message| message["id"] == run["userMessageId"])?;
    let whole = text(message, "text");
    let kept = cut(whole, limit);
    Some(json!({
        "queuedRunId": run["id"],
        "text": kept,
        "truncated": kept.len() < whole.len(),
    }))
}

pub(super) fn queue(call: &Call<'_>, arguments: &Value) -> Outcome {
    let action = text(arguments, "action");
    let run = argument(arguments, "queuedRunId");
    match action {
        "list" => {
            let records = records(call, arguments)?;
            let runs = delivery_order(&records);
            let cursor = arguments["cursor"].as_u64().unwrap_or(0) as usize;
            let limit = arguments["limit"]
                .as_u64()
                .map_or(DEFAULT_PAGE, |limit| limit as usize);
            let end = cursor.saturating_add(limit);
            let items: Vec<Value> = runs
                .iter()
                .skip(cursor)
                .take(limit)
                .filter_map(|run| entry(&records, &run["id"], LISTED_TEXT))
                .collect();
            Ok(json!({ "items": items, "nextCursor": (end < runs.len()).then_some(end) }))
        }
        "read" => {
            let records = records(call, arguments)?;
            required(arguments, "queuedRunId")?;
            entry(&records, &json!(run), READ_TEXT)
                .ok_or_else(|| Failure::invalid("The queued message was not found."))
        }
        _ => {
            guard_threads(call, &[argument(arguments, "threadId")])?;
            required(arguments, "queuedRunId")?;
            let command = match action {
                "edit" => return edit(call, arguments, run.unwrap_or_default()),
                "reorder" => json!({
                    "type": "queued-run.reorder",
                    "runId": run,
                    "beforeRunId": required(arguments, "beforeRunId")?,
                }),
                "promote_to_steer" => json!({
                    "type": "queued-message.promote-to-steer",
                    "queuedRunId": run,
                    "targetRunId": required(arguments, "targetRunId")?,
                }),
                _ => json!({ "type": "queued-run.cancel", "runId": run }),
            };
            let thread = target(call, arguments)?;
            let mut command = command;
            command["threadId"] = thread["id"].clone();
            dispatch(call, command)
        }
    }
}

fn edit(call: &Call<'_>, arguments: &Value, run_id: &str) -> Outcome {
    required(arguments, "text")?;
    let thread = writable_thread(call, arguments)?;
    let new_text = text(arguments, "text");
    let mut command = json!({
        "type": "queued-run.edit",
        "threadId": thread["id"],
        "runId": run_id,
        "text": new_text,
    });
    // An agent must not turn a person's queued message into a provider sign-out:
    // one that carries attachments stays a message and keeps them.
    if new_text.trim().eq_ignore_ascii_case("/logout") {
        let records = records(call, arguments)?;
        let attachments = list(&records, "runs")
            .iter()
            .find(|run| run["id"] == run_id && run["status"] == "queued")
            .and_then(|run| {
                list(&records, "messages")
                    .iter()
                    .find(|message| message["id"] == run["userMessageId"])
            })
            .and_then(|message| message["attachments"].as_array())
            .filter(|attachments| !attachments.is_empty())
            .ok_or_else(|| {
                Failure::invalid("A queued message cannot be edited into a provider sign-out.")
            })?;
        command["attachments"] = json!(attachments);
    }
    dispatch(call, command)
}
