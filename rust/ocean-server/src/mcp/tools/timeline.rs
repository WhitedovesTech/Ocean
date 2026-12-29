//! `ocean_thread_read`: a page of a thread's timeline, each item as text cut to
//! fit, as Node's `readThread` builds it.

use std::{collections::HashMap, sync::LazyLock};

use regex::Regex;
use serde_json::{Map, Value, json};

use super::{
    Call,
    context::{argument, now_ms, shell, store, text, unavailable},
    threads,
};
use crate::{
    mcp::{
        ordered::{Ordered, write_as},
        reply::{Failure, Outcome},
    },
    message_search,
    storage::Store,
};

const DEFAULT_LIMIT: usize = 10;
const DEFAULT_RUN_LIMIT: usize = 1;
const DEFAULT_ITEM_MAX_CHARS: usize = 500;
const RESULT_MAX_BYTES: usize = 30_000;
const TRUNCATED_NOTE: &str = "Some items are cut off (`textTruncated`). For the rest, raise `maxCharsPerItem`, or read again with that `itemId` and `textOffset=nextTextOffset`.";

/// A webhook URL shows with its last part withheld; Settings has the whole one.
pub(crate) fn without_webhook_token(text: &str) -> String {
    static TOKEN: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(
            r#"(/(?:v1\\*/hooks\\*/[0-9a-f]{16}|api\\*/hooks)\\*/[^/\s"'\\]+\\*/)(?:[A-Za-z0-9_-]|%[\da-fA-F]{2})+"#,
        )
        .ok()
    });
    match TOKEN.as_ref() {
        Some(token) => token.replace_all(text, "${1}[withheld]").into_owned(),
        None => text.to_string(),
    }
}

/// The field order of the structured items, which Node's `JSON.stringify`
/// follows and a stored record loses. A tool's own input and output are
/// whatever the provider sent, and keep the order stored.
const QUESTIONS: &str = r#"{"items":{"properties":{"id":{},"header":{},"question":{},"options":{"items":{"properties":{"label":{},"description":{},"value":{},"preview":{}}}},"multiSelect":{},"minSelections":{},"allowCustomAnswer":{},"initialAnswer":{},"required":{}}}}"#;

static SHAPES: LazyLock<Option<Ordered>> = LazyLock::new(|| {
    serde_json::from_str(&format!(
        r#"{{"questions":{QUESTIONS},
"answered":{{"properties":{{"answers":{{}},"attachmentsByQuestionId":{{"additionalProperties":{{"items":{{"properties":{{"type":{{}},"id":{{}},"name":{{}},"mimeType":{{}},"sizeBytes":{{}}}}}}}}}},"questions":{QUESTIONS}}}}},
"file_search":{{"properties":{{"pattern":{{}},"results":{{"items":{{"properties":{{"fileName":{{}},"line":{{}},"column":{{}},"preview":{{}}}}}}}}}}}},
"web_search":{{"properties":{{"patterns":{{}},"results":{{"items":{{"properties":{{"title":{{}},"url":{{}},"snippet":{{}}}}}}}}}}}},
"checkpoint":{{"items":{{"properties":{{"path":{{}},"kind":{{}},"additions":{{}},"deletions":{{}}}}}}}},
"dynamic_tool":{{"properties":{{"toolName":{{}},"input":{{}},"output":{{}}}}}}}}"#
    ))
    .ok()
});

/// `JSON.stringify` of a stored value of this shape.
fn json_text(shape: &str, value: &Value) -> String {
    let mut text = String::new();
    write_as(
        value,
        SHAPES.as_ref().and_then(|shapes| shapes.get(shape)),
        &mut text,
    );
    text
}

fn lines(parts: impl IntoIterator<Item = Option<String>>) -> String {
    parts.into_iter().flatten().collect::<Vec<_>>().join("\n")
}

fn string(value: &Value) -> Option<String> {
    value.as_str().map(String::from)
}

/// What an item says, by its type; `None` for one with nothing to say.
fn item_text(item: &Value) -> Option<String> {
    let text = |key: &str| item[key].as_str().unwrap_or_default().to_string();
    Some(match item["type"].as_str()? {
        "notification" => lines([string(&item["summary"]), string(&item["detail"])]),
        "user_message" => message_search::expand_assistant_citations(&text("text")),
        "assistant_message" | "reasoning" => text("text"),
        "proposed_plan" => text("markdown"),
        "todo_list" => lines(std::iter::once(string(&item["explanation"])).chain(
            item["steps"].as_array().into_iter().flatten().map(|step| {
                Some(format!(
                    "[{}] {}",
                    step["status"].as_str().unwrap_or_default(),
                    step["text"].as_str().unwrap_or_default()
                ))
            }),
        )),
        "user_input_request" => {
            let answer = &item["questionAnswer"];
            if answer.is_null() {
                return Some(json_text("questions", &item["questions"]));
            }
            let mut attachments = Map::new();
            for (question, list) in answer["attachmentsByQuestionId"]
                .as_object()
                .into_iter()
                .flatten()
            {
                let kept: Vec<Value> = list
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|one| {
                        let mut shown = Map::new();
                        for key in ["type", "id", "name", "mimeType", "sizeBytes"] {
                            if let Some(value) = one.get(key) {
                                shown.insert(key.to_string(), value.clone());
                            }
                        }
                        Value::Object(shown)
                    })
                    .collect();
                if !kept.is_empty() {
                    attachments.insert(question.clone(), Value::Array(kept));
                }
            }
            let mut shown = json!({ "answers": answer["answers"], "questions": item["questions"] });
            if !attachments.is_empty() {
                shown["attachmentsByQuestionId"] = Value::Object(attachments);
            }
            json_text("answered", &shown)
        }
        "file_change" => {
            let counted = item.get("additions").is_some() || item.get("deletions").is_some();
            lines([
                string(&item["fileName"]),
                counted.then(|| {
                    format!(
                        "+{} -{}",
                        item["additions"].as_i64().unwrap_or(0),
                        item["deletions"].as_i64().unwrap_or(0)
                    )
                }),
                string(&item["diffStr"]).or_else(|| string(&item["newStr"])),
            ])
        }
        "command_execution" => lines([
            Some(format!("$ {}", text("input"))),
            string(&item["output"]),
        ]),
        "file_search" => json_text(
            "file_search",
            &json!({ "pattern": item["pattern"], "results": item["results"] }),
        ),
        "web_search" => json_text(
            "web_search",
            &json!({ "patterns": item["patterns"], "results": item["results"] }),
        ),
        "approval_request" => lines([
            string(&item["prompt"]).or_else(|| string(&item["requestKind"])),
            string(&item["reason"]),
        ]),
        "checkpoint" => json_text("checkpoint", &item["files"]),
        "run_interrupt_request" | "run_interrupt_result" | "system_notice" => text("message"),
        "error" => item["failure"]["message"].as_str()?.to_string(),
        "compaction" => return string(&item["summary"]),
        "handoff" => string(&item["summary"]).unwrap_or_else(|| {
            format!(
                "{} handoff to {}",
                text("strategy"),
                text("toProviderInstanceId")
            )
        }),
        "fork" => format!("Forked to thread {}.", text("targetThreadId")),
        "thread_created" => format!(
            "Created thread {} with {} ({}).",
            text("targetThreadId"),
            text("targetProviderInstanceId"),
            text("targetModel")
        ),
        "secret_request" => format!(
            "Asked the user for {}: {}.",
            text("label"),
            text("secretStatus")
        ),
        "feedback_request" => format!(
            "Asked the user to approve a {} report about {} for the Ocean team: {}.",
            item["preview"]["kind"].as_str().unwrap_or_default(),
            item["preview"]["subject"].as_str().unwrap_or_default(),
            text("feedbackStatus")
        ),
        "handoff_request" => {
            let to =
                string(&item["label"]).map_or_else(String::new, |label| format!(" to {label}"));
            let outcome = match item["failure"].as_str() {
                None => format!("{}.", text("handoffStatus")),
                Some(failure) => {
                    format!("{}, but the move failed: {failure}", text("handoffStatus"))
                }
            };
            format!("Asked the user to move this thread{to}: {outcome}")
        }
        "link_request" => {
            if item["linkStatus"] == "linked" {
                format!(
                    "Linked {} ({}).",
                    string(&item["linkedLabel"])
                        .or_else(|| string(&item["url"]))
                        .unwrap_or_else(|| "an environment".to_string()),
                    text("linkedAccess")
                )
            } else {
                format!(
                    "Asked the user to link {}: {}.",
                    string(&item["url"]).unwrap_or_else(|| "an environment".to_string()),
                    text("linkStatus")
                )
            }
        }
        "subagent" => string(&item["result"])
            .or_else(|| string(&item["progress"]))
            .or_else(|| string(&item["prompt"]))?,
        "dynamic_tool" => {
            let mut input = item["input"].clone();
            if input["schedule"]["signature"]["secret"].is_string() {
                input["schedule"]["signature"]["secret"] = json!("[withheld]");
            }
            let mut shown = json!({ "toolName": item["toolName"], "input": input });
            if let Some(output) = item.get("output") {
                shown["output"] = output.clone();
            }
            json_text("dynamic_tool", &shown)
        }
        _ => return None,
    })
}

/// Text as JavaScript indexes it, so offsets mean what they do on Node.
struct Units(Vec<u16>);

impl Units {
    fn new(text: &str) -> Self {
        Self(text.encode_utf16().collect())
    }

    fn len(&self) -> usize {
        self.0.len()
    }

    fn slice(&self, start: usize, end: usize) -> String {
        let end = end.min(self.len());
        String::from_utf16_lossy(&self.0[start.min(end)..end])
    }

    fn high(&self, at: usize) -> bool {
        matches!(self.0.get(at), Some(0xd800..=0xdbff))
    }

    /// Where a page from `offset` ends, never inside a surrogate pair.
    fn page_end(&self, offset: usize, max: usize) -> usize {
        let end = offset.saturating_add(max);
        if end >= self.len() || end == 0 || !self.high(end - 1) {
            end
        } else if end - 1 > offset {
            end - 1
        } else {
            end + 1
        }
    }

    fn page_start(&self, offset: usize) -> usize {
        let split = offset > 0
            && offset < self.len()
            && matches!(self.0.get(offset), Some(0xdc00..=0xdfff))
            && self.high(offset - 1);
        if split { offset - 1 } else { offset }
    }
}

fn file_operation(item: &Value) -> Option<String> {
    let changes = item["changes"]
        .as_array()
        .filter(|changes| !changes.is_empty());
    let Some(changes) = changes else {
        return string(&item["operation"]);
    };
    let [change] = changes.as_slice() else {
        return None;
    };
    let moved = change["oldPath"]
        .as_str()
        .is_some_and(|old| !old.is_empty() && change["oldPath"] != change["path"]);
    let operation = match change["operation"].as_str()? {
        "add" | "added" | "create" => "create",
        "modify" | "modified" | "update" | "edit" if moved => "move",
        "modify" | "modified" | "update" | "edit" => "edit",
        "delete" | "deleted" => "delete",
        "move" => "move",
        _ => return None,
    };
    Some(operation.to_string())
}

/// Who wrote a message; a compaction Ocean asked for on its own is the system.
fn author(message: &Value) -> Value {
    let compaction = message["role"] == "user"
        && text(message, "text")
            .trim()
            .eq_ignore_ascii_case("/compact")
        && message["attachments"].as_array().is_none_or(Vec::is_empty);
    let own = compaction
        && (!message["idleCompaction"].is_null()
            || (message["createdBy"] == "agent" && message["creationSource"] == "server"));
    if own {
        json!("system")
    } else {
        message["createdBy"].clone()
    }
}

/// One row of the timeline, ready to be shown at any length.
struct Row<'a> {
    position: usize,
    row: &'a Value,
    message: Option<&'a Value>,
    text: Option<Units>,
    description: Option<Units>,
    offset: usize,
    command_input_end: usize,
}

impl<'a> Row<'a> {
    fn new(position: usize, row: &'a Value, message: Option<&'a Value>, offset: usize) -> Self {
        let item = &row["item"];
        let shown = item_text(item).map(|text| Units::new(&without_webhook_token(&text)));
        let offset = shown
            .as_ref()
            .map_or(offset, |text| text.page_start(offset));
        let command = item["type"] == "command_execution";
        let description = (offset == 0 && command)
            .then(|| item["description"].as_str())
            .flatten()
            .map(|description| Units::new(&without_webhook_token(description)));
        // `$ ` then the command, as the text is built.
        let command_input_end = if command {
            2 + Units::new(&without_webhook_token(text(item, "input"))).len()
        } else {
            0
        };
        Self {
            position,
            row,
            message,
            text: shown,
            description,
            offset,
            command_input_end,
        }
    }

    fn item(&self, max_chars: usize) -> Value {
        let item = &self.row["item"];
        let end = self.text.as_ref().map_or(self.offset + max_chars, |text| {
            text.page_end(self.offset, max_chars)
        });
        let truncated = self.text.as_ref().is_some_and(|text| text.len() > end);
        let message_id = matches!(
            item["type"].as_str(),
            Some("user_message" | "assistant_message")
        )
        .then(|| item["messageId"].clone())
        .unwrap_or(Value::Null);
        let mut shown = json!({
            "position": self.position,
            "visibility": self.row["visibility"],
            "sourceThreadId": self.row["sourceThreadId"],
            "itemId": self.row["sourceItemId"],
            "runId": item["runId"],
            "messageId": message_id,
            "createdBy": self.message.map_or(Value::Null, author),
            "creationSource": self.message.map_or(Value::Null, |message| message["creationSource"].clone()),
            "type": item["type"],
            "status": item["status"],
            "title": item["title"],
            "text": self.text.as_ref().map(|text| text.slice(self.offset, end)),
            "textTruncated": truncated,
            "updatedAt": item["updatedAt"],
        });
        if item["type"] == "subagent" {
            shown["subagentId"] = item["subagentId"].clone();
        }
        if let Some(sender) = self
            .message
            .and_then(|message| message.get("senderThreadId"))
        {
            shown["senderThreadId"] = sender.clone();
        }
        if item["type"] == "file_change"
            && let Some(operation) = file_operation(item)
        {
            shown["fileOperation"] = json!(operation);
        }
        if let Some(description) = &self.description {
            let cut = description.page_end(0, max_chars);
            shown["commandDescription"] = json!(description.slice(0, cut));
            if description.len() > cut {
                shown["commandDescriptionTruncated"] = json!(true);
            }
        }
        if let Some(text) = &self.text
            && item["type"] == "command_execution"
        {
            // The command and its output apart, over the same cursor.
            let input_end = self.command_input_end;
            shown["commandInput"] = json!(text.slice(self.offset.max(2), end.min(input_end)));
            if item.get("output").is_some() && end > input_end {
                shown["commandOutput"] = json!(text.slice(self.offset.max(input_end + 1), end));
            }
        }
        if truncated {
            shown["nextTextOffset"] = json!(end);
        }
        shown
    }

    /// The item with its text cut, and an oversized title too, until it fits.
    fn item_within(&self, max_chars: usize, max_bytes: usize) -> Value {
        let size = |item: &Value| item.to_string().len();
        let longest_text = |title: &Value| {
            let with = |chars: usize| {
                let mut item = self.item(chars);
                item["title"] = title.clone();
                item
            };
            let chars = longest_fitting(2, max_chars.saturating_sub(1), |chars| {
                size(&with(chars)) <= max_bytes
            });
            with(chars.max(1))
        };
        let title = self.row["item"]["title"].clone();
        let item = longest_text(&title);
        let Some(title) = title.as_str() else {
            return item;
        };
        if size(&item) <= max_bytes {
            return item;
        }
        // Half the budget for the title keeps the pages of the text useful.
        let title = Units::new(title);
        let cut = |chars: usize| {
            let end = if chars == 0 {
                0
            } else {
                title.page_end(0, chars)
            };
            json!(title.slice(0, end))
        };
        let chars = longest_fitting(1, title.len().saturating_sub(1), |chars| {
            let mut shorter = item.clone();
            shorter["title"] = cut(chars);
            size(&shorter) <= max_bytes / 2
        });
        longest_text(&cut(chars))
    }
}

/// The longest length in `low..=high` that fits, or `low - 1`.
fn longest_fitting(mut low: usize, mut high: usize, fits: impl Fn(usize) -> bool) -> usize {
    let mut best = low.saturating_sub(1);
    while low <= high {
        let middle = (low + high) / 2;
        if fits(middle) {
            best = middle;
            low = middle + 1;
        } else if middle == 0 {
            break;
        } else {
            high = middle - 1;
        }
    }
    best
}

fn projection(store: &Store, thread_id: &str) -> Result<Value, Failure> {
    store
        .read_thread_snapshot(thread_id)
        .map_err(|_| unavailable())?
        .map(|(_, projection)| projection)
        .ok_or_else(unavailable)
}

/// The thread itself, as `ocean_thread_read` heads every page.
fn detail(
    call: &Call<'_>,
    projection: &Value,
    shell: &Value,
    item_count: usize,
    first_page: bool,
) -> Value {
    let thread = &projection["thread"];
    let now = now_ms(call);
    let runs = projection["runs"].as_array().map_or(&[][..], Vec::as_slice);
    let requests = projection["runtimeRequests"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let active = if !shell["activeRunId"].is_null() {
        shell["activeRunId"].clone()
    } else if shell["activityRunStatus"] != "waiting" {
        Value::Null
    } else if shell["status"] == "waiting" {
        shell["latestRunId"].clone()
    } else {
        runs.iter()
            .filter(|run| run["status"] == "waiting")
            .max_by_key(|run| run["ordinal"].as_i64())
            .map_or(Value::Null, |run| run["id"].clone())
    };
    let retitle = &thread["titleRegeneration"];
    let settled = thread["settledOverride"] == "settled";
    let snoozed = threads::snoozed(shell, now);
    let tasks = threads::background_tasks(shell);
    let mut detail = json!({
        "threadId": thread["id"],
        "projectId": thread["projectId"],
        "title": thread["title"],
        "link": threads::thread_link(&call.mcp.environment_id, text(thread, "id"), text(thread, "title")),
        "createdBy": thread["createdBy"],
        "creationSource": thread["creationSource"],
        "status": threads::status(shell),
        "latestRunId": shell["latestRunId"],
        "activeRunId": active,
        "providerInstanceId": thread["modelSelection"]["instanceId"],
        "model": thread["modelSelection"]["model"],
        "runtimeMode": thread["runtimeMode"],
        "interactionMode": thread["interactionMode"],
        "linkedPullRequest": thread["linkedPullRequest"],
        "titleRegeneration": retitle.is_object().then(|| json!({
            "requestId": retitle["requestId"],
            "startedAt": retitle["startedAt"],
        })),
        "branch": thread["branch"],
        "worktreePath": thread["worktreePath"],
        "parentThreadId": thread["lineage"]["parentThreadId"],
        "relationshipToParent": thread["lineage"]["relationshipToParent"],
        "runCount": runs.len(),
        "itemCount": item_count,
        "pendingRequestCount": requests.iter().filter(|request| request["status"] == "pending").count(),
        "archived": !thread["archivedAt"].is_null(),
        "settled": settled,
        "settledAt": if settled { thread["settledAt"].clone() } else { Value::Null },
        "snoozed": snoozed,
        "snoozedUntil": if snoozed { shell["snoozedUntil"].clone() } else { Value::Null },
        "createdAt": thread["createdAt"],
        "updatedAt": thread["updatedAt"],
    });
    // The open pull requests once, on the first page; later pages only count.
    let (previews, count, open) = threads::pull_requests(&json!({
        "pullRequests": thread["pullRequests"],
    }));
    if count > 0 {
        detail["pullRequestCount"] = json!(count);
        if first_page && open > 0 {
            detail["pullRequests"] = json!(previews);
            detail["openPullRequestCount"] = json!(open);
        }
    }
    let running: Vec<&Value> = projection["providerTurns"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|turn| turn["status"] == "running")
        .map(|turn| &turn["id"])
        .collect();
    let questions: Vec<&Value> = requests
        .iter()
        .filter(|request| {
            request["status"] == "pending"
                && request["kind"] == "user_input"
                && request["responseCapability"]["type"] == "live"
                && !request["providerTurnId"].is_null()
                && running.contains(&&request["providerTurnId"])
        })
        .map(|request| &request["id"])
        .collect();
    if !questions.is_empty() {
        detail["pendingQuestionRequestIds"] = json!(questions);
    }
    let last = &thread["lastTitleRegeneration"];
    if !last.is_null() {
        detail["lastTitleRegeneration"] = last.clone();
    }
    if thread["lineage"]["relationshipToParent"] == "subagent"
        && thread["creationSource"] == "provider"
    {
        detail["readOnly"] = json!(true);
    }
    if thread["handoff"]["state"] == "departed" {
        detail["movedTo"] = json!({
            "environmentId": thread["handoff"]["environmentId"],
            "label": thread["handoff"]["label"],
            "threadId": thread["handoff"]["threadId"],
        });
    }
    if !thread["delegatedFrom"].is_null() {
        detail["delegatedFrom"] = thread["delegatedFrom"].clone();
    }
    if !shell["pinnedAt"].is_null() {
        detail["pinned"] = json!(true);
    }
    if call.mcp.setting("threadGroupsEnabled") == true && !shell["group"].is_null() {
        detail["group"] = shell["group"].clone();
    }
    if shell["blockedOnThreadWait"] == true {
        detail["blockedOnThreadWait"] = json!(true);
    }
    if !tasks.is_empty() {
        detail["pendingBackgroundTasks"] = json!(tasks);
    }
    detail
}

fn run(projection: &Value, run: &Value) -> Value {
    // The model the provider reports the latest turn of this attempt ran on.
    let executed = projection["providerTurns"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|turn| turn["runAttemptId"] == run["activeAttemptId"])
        .max_by_key(|turn| turn["ordinal"].as_i64())
        .and_then(|turn| turn["model"].as_str());
    let mut shown = json!({
        "runId": run["id"],
        "ordinal": run["ordinal"],
        "status": run["status"],
        "providerInstanceId": run["modelSelection"]["instanceId"],
        "model": run["modelSelection"]["model"],
        "requestedAt": run["requestedAt"],
        "startedAt": run["startedAt"],
        "completedAt": run["completedAt"],
    });
    if let Some(model) = executed {
        shown["executedModel"] = json!(model);
    }
    shown
}

pub(super) fn read(call: &Call<'_>, arguments: &Value) -> Outcome {
    let thread_id = argument(arguments, "threadId").unwrap_or_default();
    let shell = shell(call, thread_id)?
        .filter(|shell| shell["deletedAt"].is_null())
        .ok_or_else(|| {
            Failure::orchestrator(
                "thread_not_found",
                format!("Thread {thread_id} is no longer available."),
            )
        })?;
    let store = store(call)?;
    let projection = projection(&store, thread_id)?;

    let item_id = argument(arguments, "itemId");
    let after = arguments["afterPosition"].as_i64();
    let before = arguments["beforePosition"].as_u64();
    let view = arguments["view"].as_str().unwrap_or("messages");
    let limit = arguments["limit"]
        .as_u64()
        .map_or(DEFAULT_LIMIT, |limit| limit as usize);
    let max_chars = arguments["maxCharsPerItem"]
        .as_u64()
        .map_or(DEFAULT_ITEM_MAX_CHARS, |max| max as usize);
    let offset = arguments["textOffset"].as_u64().unwrap_or(0) as usize;
    let newest_first = before.is_some() || after.is_none();

    let visible = projection["visibleTurnItems"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let total = visible.len();
    let in_view: Vec<(usize, &Value)> = visible
        .iter()
        .enumerate()
        .filter(|(_, row)| match item_id {
            Some(wanted) => row["sourceItemId"] == wanted,
            None => {
                view == "activity"
                    || matches!(
                        row["item"]["type"].as_str(),
                        Some("user_message" | "assistant_message" | "proposed_plan")
                    )
            }
        })
        .collect();
    let limit_position = before.map_or(usize::MAX, |before| before as usize);
    let matching: Vec<(usize, &Value)> = in_view
        .iter()
        .copied()
        .filter(|(position, _)| {
            item_id.is_some()
                || (after.is_none_or(|after| (*position as i64) > after)
                    && *position < limit_position)
        })
        .collect();
    let page: &[(usize, &Value)] = if newest_first {
        &matching[matching.len().saturating_sub(limit)..]
    } else {
        &matching[..matching.len().min(limit)]
    };
    let page_start = page
        .first()
        .map_or_else(|| (after.unwrap_or(-1) + 1).max(0) as usize, |(at, _)| *at);
    let more = if newest_first {
        in_view.last().is_some_and(|(at, _)| *at >= limit_position)
    } else {
        matching.len() > page.len()
    };
    let earlier = in_view.first().is_some_and(|(at, _)| *at < page_start);

    // Each message's own record, from the thread the row came from.
    let mut messages: HashMap<(String, String), Value> = HashMap::new();
    let mut sources: HashMap<String, Value> = HashMap::new();
    for (_, row) in page {
        let source = text(row, "sourceThreadId").to_string();
        let wanted = text(&row["item"], "messageId");
        if wanted.is_empty() {
            continue;
        }
        let records = if source == thread_id {
            &projection
        } else {
            if !sources.contains_key(&source) {
                sources.insert(source.clone(), self::projection(&store, &source)?);
            }
            &sources[&source]
        };
        if let Some(message) = records["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|message| message["id"] == wanted)
        {
            messages.insert((source, wanted.to_string()), message.clone());
        }
    }
    let rows: Vec<Row<'_>> = page
        .iter()
        .map(|(position, row)| {
            let key = (
                text(row, "sourceThreadId").to_string(),
                text(&row["item"], "messageId").to_string(),
            );
            let asked = if item_id.is_some() { offset } else { 0 };
            Row::new(*position, row, messages.get(&key), asked)
        })
        .collect();

    let first_page = after.is_none()
        && item_id.is_none()
        && before.is_none_or(|before| before as usize >= total);
    let thread = detail(call, &projection, &shell, total, first_page);
    let run_limit = arguments["runLimit"]
        .as_u64()
        .map_or(if first_page { DEFAULT_RUN_LIMIT } else { 0 }, |limit| {
            limit as usize
        });
    let mut runs: Vec<&Value> = projection["runs"]
        .as_array()
        .into_iter()
        .flatten()
        .collect();
    runs.sort_by_key(|run| std::cmp::Reverse(run["ordinal"].as_i64()));
    let recent: Vec<Value> = runs
        .into_iter()
        .take(run_limit)
        .map(|one| run(&projection, one))
        .collect();

    // As many items as the result holds, from the end being paged toward.
    let mut envelope = json!({
        "thread": thread, "recentRuns": recent, "nextPosition": null,
        "hasMore": false, "note": TRUNCATED_NOTE, "items": [],
    });
    if earlier {
        envelope["earlierPosition"] = json!(0);
    }
    let budget = (RESULT_MAX_BYTES as i64 - envelope.to_string().len() as i64)
        .max(RESULT_MAX_BYTES as i64 / 2) as usize;
    let mut items = Vec::new();
    let mut bytes = 0;
    let order: Vec<&Row<'_>> = if newest_first {
        rows.iter().rev().collect()
    } else {
        rows.iter().collect()
    };
    for row in order {
        let item = row.item(max_chars);
        bytes += item.to_string().len() + usize::from(!items.is_empty());
        if bytes <= budget {
            items.push(item);
            continue;
        }
        if items.is_empty() {
            items.push(row.item_within(max_chars, budget));
        }
        break;
    }
    let mut start = 0;
    if newest_first {
        items.reverse();
        start = rows.len() - items.len();
    }

    let truncated = items.iter().any(|item| item["textTruncated"] == true);
    let first = items.first().map(|item| item["position"].clone());
    let next = items.last().map(|item| item["position"].clone());
    let has_more = more || (!newest_first && items.len() < rows.len());
    let mut result = json!({
        "thread": thread,
        "recentRuns": recent,
        "items": items,
        "nextPosition": next,
        "hasMore": has_more,
    });
    if (earlier || start > 0)
        && let Some(position) = first
    {
        result["earlierPosition"] = position;
    }
    if truncated {
        result["note"] = json!(TRUNCATED_NOTE);
    }
    Ok(result)
}
