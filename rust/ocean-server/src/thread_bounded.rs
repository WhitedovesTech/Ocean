//! Bounded HTTP snapshot query flags: `deferWork`, `deferTurns`,
//! `pruneOffWindowMessages`, and `historyGap` (mirrors
//! `apps/server/src/orchestration-v2/threadHistoryPaging.ts`).

use std::{
    collections::{HashMap, HashSet},
    sync::LazyLock,
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ocean_orchestrator::thread_calls::latest_unheld_run;
use regex_lite::Regex;
use serde_json::{Value, json};

pub const INLINE_WORK_ITEM_LIMIT: usize = 150;
pub const DETACHED_PROMPT_MAX_BYTES: usize = 1_048_576 / 4;

const DEFERRED_WORK_ITEM_TYPES: &[&str] = &[
    "command_execution",
    "reasoning",
    "file_change",
    "file_search",
    "web_search",
    "dynamic_tool",
];
const TURN_FOLD_CLASSIFICATION_TEXT_MAX_CHARS: usize = 400;
const MIN_ANSWER_LENGTH: usize = 180;
const MAX_HOUSEKEEPING_TOOLS: usize = 4;
const MAX_WORK_AFTER_LONG_ANSWER: usize = 1;

static INTERIM_NARRATION_START_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:now )?(?:let me|i(?:['’]ll| will| am|['’]m) (?:now |going to )?(?:check|read|look|inspect|run|search|edit|update|fix|test|verify|start|open|create|write|build|investigate|fetch|pull|push|commit|wait|watch|review|compare|trace|find|grep|scan|query|continue|proceed|try|clean|kill|stop)|i(?:['’]m| am) (?:now |still |currently )?(?:checking|reading|looking|inspecting|running|searching|editing|updating|fixing|testing|verifying|starting|opening|creating|writing|building|investigating|fetching|pulling|pushing|committing|waiting|watching|reviewing|comparing|tracing|finding|grepping|scanning|querying|continuing|proceeding|trying|cleaning|killing|stopping))\b",
    )
    .ok()
});
static ANSWER_OPENER_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:now )?let me\s+(?:just |briefly )?(?:take a (?:moment|second) to )?(?:know|be (?:clear|honest|direct|upfront|explicit)|summari[sz]e|explain|clarify|recap|answer|restate|reiterate)\b",
    )
    .ok()
});
static RICH_STRUCTURE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?m)(?:^#{1,6}\s+\S|^```|^\|.+\|\s*$)").ok());
static LIST_ITEM_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?m)^\s*(?:[-*+]|\d+\.)\s+\S").ok());
static QUESTION_TOOL_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)(?:^|[\s._:/-])(?:askuserquestion|ask_question)$").ok());
static INTERACTIVE_PAUSE_TOOL_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[\s._:/-])(?:askuserquestion|ask_question|request_secret)$").ok()
});
static HOUSEKEEPING_TOOL_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:^|[._:/-])(?:watch_pull_request|unwatch_pull_request|link_pull_requests?|link_issue|ocean_background_wait|taskstop|manage_task|ocean_preview_close|preview_close|device_close|ocean_thread_organize)$",
    )
    .ok()
});

fn re_match(re: &LazyLock<Option<Regex>>, text: &str) -> bool {
    re.as_ref().is_some_and(|pattern| pattern.is_match(text))
}

fn looks_like_interim_narration(text: &str) -> bool {
    let trimmed = text.trim();
    re_match(&INTERIM_NARRATION_START_RE, trimmed) && !re_match(&ANSWER_OPENER_RE, trimmed)
}

fn is_short_interim_narration(text: &str) -> bool {
    text.chars().count() < 320
        && !text.contains("\n\n")
        && !re_match(&RICH_STRUCTURE_RE, text)
        && !re_match(&LIST_ITEM_RE, text)
        && looks_like_interim_narration(text)
}

fn is_thin_reply(text: &str) -> bool {
    let list_count = LIST_ITEM_RE
        .as_ref()
        .map_or(0, |pattern| pattern.find_iter(text).count());
    text.chars().count() <= 260 && !re_match(&RICH_STRUCTURE_RE, text) && list_count < 2
}

pub(crate) fn is_substantive_reply(text: &str) -> bool {
    let trimmed = text.trim();
    trimmed.chars().count() >= 120 && !is_short_interim_narration(trimmed)
}

fn is_user_turn(item: &Value) -> bool {
    item["type"] == "user_message"
        && matches!(
            item["inputIntent"].as_str(),
            Some("turn_start" | "queued_turn")
        )
}

pub(crate) fn is_deferrable_work_item(item: &Value) -> bool {
    let kind = item["type"].as_str().unwrap_or_default();
    item["status"] == "completed"
        && item["persistentOutput"] != true
        && DEFERRED_WORK_ITEM_TYPES.contains(&kind)
}

fn is_foldable_work_item(
    item: &Value,
    run_status: Option<&str>,
    attempt_status: Option<&str>,
) -> bool {
    !item["runId"].is_null()
        && (run_status == Some("completed") || attempt_status == Some("superseded"))
        && is_deferrable_work_item(item)
}

fn is_terminal_subagent_status(status: Option<&str>) -> bool {
    matches!(
        status,
        Some("completed" | "failed" | "cancelled" | "interrupted")
    )
}

fn item_has_attachments(item: &Value) -> bool {
    item["hasAttachments"] == true
        || item["attachments"]
            .as_array()
            .is_some_and(|items| !items.is_empty())
}

fn is_blank_settled_assistant(item: &Value) -> bool {
    item["type"] == "assistant_message"
        && item["streaming"] != true
        && !item_has_attachments(item)
        && item["text"]
            .as_str()
            .is_none_or(|text| text.trim().is_empty())
}

fn is_withdrawn_assistant(item: &Value) -> bool {
    item["type"] == "assistant_message"
        && item["status"] == "cancelled"
        && item["text"].as_str().is_none_or(str::is_empty)
        && !item_has_attachments(item)
}

fn is_workspace_preparation(item: &Value) -> bool {
    item["isWorkspacePreparation"] == true
        || (item["type"] == "command_execution" && item["input"] == "Preparing workspace")
}

#[derive(Clone)]
enum FoldEntry {
    Assistant {
        id: String,
        text: String,
        phase: Option<String>,
        is_async: bool,
    },
    Steer,
    QuestionAnswer,
    InteractivePause,
    Reasoning,
    Work {
        tool_name: Option<String>,
    },
}

impl FoldEntry {
    fn is_async_assistant(&self) -> bool {
        matches!(self, Self::Assistant { is_async: true, .. })
    }
}

fn row_to_fold_entry(row: &Value) -> Option<FoldEntry> {
    let item = &row["item"];
    let kind = item["type"].as_str().unwrap_or_default();
    match kind {
        "user_message" => matches!(
            item["inputIntent"].as_str(),
            Some("steer" | "promoted_queued_to_steer")
        )
        .then_some(FoldEntry::Steer),
        "assistant_message" => {
            if is_withdrawn_assistant(item) || is_blank_settled_assistant(item) {
                return None;
            }
            Some(FoldEntry::Assistant {
                id: row["sourceItemId"].as_str().unwrap_or_default().to_string(),
                text: item["text"].as_str().unwrap_or_default().to_string(),
                phase: item["phase"].as_str().map(str::to_string),
                is_async: item["delivery"] == "async",
            })
        }
        "checkpoint" | "system_notice" | "todo_list" => None,
        _ if is_workspace_preparation(item) => None,
        "user_input_request" => {
            if item["hasQuestionAnswer"] == true
                || (item.get("questionAnswer").is_some() && !item["questionAnswer"].is_null())
            {
                Some(FoldEntry::QuestionAnswer)
            } else {
                Some(FoldEntry::InteractivePause)
            }
        }
        "reasoning" => Some(FoldEntry::Reasoning),
        "approval_request" | "secret_request" | "link_request" | "feedback_request"
        | "handoff_request" => Some(FoldEntry::InteractivePause),
        _ => Some(FoldEntry::Work {
            tool_name: (kind == "dynamic_tool")
                .then(|| item["toolName"].as_str().map(str::to_string))
                .flatten(),
        }),
    }
}

fn tool_matches(entry: &FoldEntry, pattern: &LazyLock<Option<Regex>>) -> bool {
    matches!(entry, FoldEntry::Work { tool_name: Some(name) } if re_match(pattern, name))
}

fn reply_before(
    entries: &[FoldEntry],
    index: usize,
    mut skip: impl FnMut(&FoldEntry) -> bool,
) -> Option<&FoldEntry> {
    for cursor in (0..index).rev() {
        let entry = &entries[cursor];
        if matches!(entry, FoldEntry::Reasoning) || skip(entry) {
            continue;
        }
        return matches!(entry, FoldEntry::Assistant { .. }).then_some(entry);
    }
    None
}

fn retained_turn_fold_assistant_ids(entries: &[FoldEntry]) -> HashSet<String> {
    let mut retained = HashSet::new();
    for (index, entry) in entries.iter().enumerate() {
        if let FoldEntry::Assistant {
            id, is_async: true, ..
        } = entry
        {
            retained.insert(id.clone());
            continue;
        }
        match entry {
            FoldEntry::QuestionAnswer => {
                if let Some(FoldEntry::Assistant { id, phase, .. }) =
                    reply_before(entries, index, |skipped| {
                        skipped.is_async_assistant() || tool_matches(skipped, &QUESTION_TOOL_RE)
                    })
                    && phase.as_deref() != Some("commentary")
                {
                    retained.insert(id.clone());
                }
            }
            FoldEntry::Steer => {
                let mut crossed_pause = false;
                if let Some(FoldEntry::Assistant {
                    id, text, phase, ..
                }) = reply_before(entries, index, |skipped| {
                    if skipped.is_async_assistant() {
                        return true;
                    }
                    let pause = matches!(
                        skipped,
                        FoldEntry::InteractivePause | FoldEntry::QuestionAnswer
                    ) || tool_matches(skipped, &INTERACTIVE_PAUSE_TOOL_RE);
                    crossed_pause |= pause;
                    pause
                }) && phase.as_deref() != Some("commentary")
                    && (crossed_pause || is_substantive_reply(text))
                {
                    retained.insert(id.clone());
                }
            }
            _ => {}
        }
    }

    // Steer-answer retention (with confirming reply).
    let mut awaiting_reply = false;
    let mut candidate: Option<String> = None;
    for entry in entries {
        if matches!(entry, FoldEntry::Reasoning) || entry.is_async_assistant() {
            continue;
        }
        if let (Some(cand), FoldEntry::Assistant { id, .. }) = (&candidate, entry) {
            retained.insert(cand.clone());
            retained.insert(id.clone());
        }
        candidate = None;
        if matches!(entry, FoldEntry::Steer) {
            awaiting_reply = true;
        } else if let FoldEntry::Assistant { id, .. } = entry
            && awaiting_reply
        {
            candidate = Some(id.clone());
            awaiting_reply = false;
        }
    }

    let terminal_index = entries.iter().rposition(|entry| {
        matches!(
            entry,
            FoldEntry::Assistant {
                is_async: false,
                ..
            }
        )
    });
    if let Some(terminal_index) = terminal_index
        && let FoldEntry::Assistant {
            text: terminal_text,
            ..
        } = &entries[terminal_index]
    {
        let terminal_trimmed = terminal_text.trim();
        if is_thin_reply(terminal_trimmed) {
            let mut housekeeping = 0usize;
            let mut work_items = 0usize;
            if let Some(FoldEntry::Assistant {
                id,
                text,
                phase: None,
                ..
            }) = reply_before(entries, terminal_index, |skipped| match skipped {
                FoldEntry::Assistant { text, is_async, .. } => {
                    *is_async || text.trim().chars().count() < MIN_ANSWER_LENGTH
                }
                FoldEntry::Work { .. } if tool_matches(skipped, &HOUSEKEEPING_TOOL_RE) => {
                    housekeeping += 1;
                    housekeeping <= MAX_HOUSEKEEPING_TOOLS
                }
                FoldEntry::Work { .. } => {
                    work_items += 1;
                    work_items <= MAX_WORK_AFTER_LONG_ANSWER
                }
                _ => false,
            }) {
                let trimmed = text.trim();
                let chars = trimmed.chars().count();
                let terminal_chars = terminal_trimmed.chars().count();
                if (work_items == 0 || chars >= TURN_FOLD_CLASSIFICATION_TEXT_MAX_CHARS)
                    && (chars as f64) >= (terminal_chars as f64) * 1.5
                    && !is_short_interim_narration(trimmed)
                {
                    retained.insert(id.clone());
                }
            }
        }
    }

    retained
}

struct CompletedRunInfo {
    index_by_row: HashMap<usize, usize>,
    has_streaming_assistant: bool,
    has_live_subagent: bool,
    has_terminal_assistant: bool,
    terminal_assistant_index: usize,
    retained_assistant_ids: HashSet<String>,
}

pub(crate) fn encode_cursor(payload: &Value) -> String {
    URL_SAFE_NO_PAD.encode(serde_json::to_vec(payload).unwrap_or_default())
}

pub fn encode_gap_cursor(
    snapshot_sequence: i64,
    thread_id: &str,
    source_item_id: &str,
    ordinal: i64,
) -> String {
    encode_cursor(&json!({
        "v": 1,
        "seq": snapshot_sequence,
        "st": thread_id,
        "si": source_item_id,
        "p": 0,
        "o": ordinal,
    }))
}

/// Applies `deferWork=1` (and optionally `deferTurns=1`) to `projection.visibleTurnItems`
/// and removes omitted local items from `projection.turnItems`.
pub fn apply_defer_work(projection: &mut Value, defer_turns: bool) {
    fold_work(projection, defer_turns, INLINE_WORK_ITEM_LIMIT, None);
}

/// Folds each turn's work beyond `limit` rows into its first row, and returns
/// the rows of each fold by that first row. A fold holding `retain` stays open.
pub(crate) fn fold_work(
    projection: &mut Value,
    defer_turns: bool,
    limit: usize,
    retain: Option<&str>,
) -> HashMap<String, HashSet<String>> {
    let mut folds = HashMap::new();
    let run_statuses: HashMap<String, String> = projection["runs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|run| {
            Some((
                run["id"].as_str()?.to_string(),
                run["status"].as_str()?.to_string(),
            ))
        })
        .collect();
    let attempt_statuses: HashMap<String, String> = projection["attempts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|attempt| {
            Some((
                attempt["id"].as_str()?.to_string(),
                attempt["status"].as_str()?.to_string(),
            ))
        })
        .collect();
    let latest_started_run_id: Option<String> = projection["runs"]
        .as_array()
        .into_iter()
        .flatten()
        .max_by_key(|run| run["ordinal"].as_i64().unwrap_or(-1))
        .and_then(|run| run["id"].as_str().map(str::to_string));

    let Some(items) = projection["visibleTurnItems"].as_array().cloned() else {
        return folds;
    };
    let run_status_of = |item: &Value| {
        item["runId"]
            .as_str()
            .and_then(|id| run_statuses.get(id))
            .map(String::as_str)
    };
    let attempt_status_of = |item: &Value| {
        item["attemptId"]
            .as_str()
            .and_then(|id| attempt_statuses.get(id))
            .map(String::as_str)
    };

    let blocked: HashSet<String> = items
        .iter()
        .filter_map(|row| {
            let item = &row["item"];
            let run_id = item["runId"].as_str()?;
            let kind = item["type"].as_str().unwrap_or_default();
            let is_interrupt = matches!(kind, "run_interrupt_request" | "run_interrupt_result")
                && item["status"] != "cancelled";
            let is_root_error =
                kind == "error" && item["status"] == "failed" && item["parentItemId"].is_null();
            (is_interrupt || is_root_error).then(|| run_id.to_string())
        })
        .collect();

    let mut run_info: HashMap<String, CompletedRunInfo> = HashMap::new();
    if defer_turns {
        let mut by_run: HashMap<String, Vec<usize>> = HashMap::new();
        for (idx, row) in items.iter().enumerate() {
            let item = &row["item"];
            let Some(run_id) = item["runId"].as_str() else {
                continue;
            };
            if run_status_of(item) != Some("completed") || blocked.contains(run_id) {
                continue;
            }
            let key = format!(
                "{}:{run_id}",
                row["sourceThreadId"].as_str().unwrap_or_default()
            );
            by_run.entry(key).or_default().push(idx);
        }
        for (key, indices) in by_run {
            let mut index_by_row = HashMap::new();
            let mut has_streaming_assistant = false;
            let mut has_live_subagent = false;
            let mut has_non_blank_async = false;
            let mut terminal_blank_fallback: Option<usize> = None;
            let mut entries = Vec::new();
            let mut entry_row_indices = Vec::new();
            let mut final_answer_ids = Vec::new();
            for (local_idx, &global_idx) in indices.iter().enumerate() {
                let row = &items[global_idx];
                let item = &row["item"];
                index_by_row.insert(global_idx, local_idx);
                if item["type"] == "assistant_message" {
                    if item["streaming"] == true {
                        has_streaming_assistant = true;
                    }
                    if item["phase"] == "final_answer"
                        && let Some(id) = row["sourceItemId"].as_str()
                    {
                        final_answer_ids.push(id.to_string());
                    }
                    if !is_withdrawn_assistant(item) {
                        if item["delivery"] == "async" {
                            if !is_blank_settled_assistant(item) {
                                has_non_blank_async = true;
                            }
                        } else {
                            terminal_blank_fallback = Some(local_idx);
                        }
                    }
                } else if item["type"] == "subagent"
                    && !is_terminal_subagent_status(item["status"].as_str())
                {
                    has_live_subagent = true;
                }
                if let Some(entry) = row_to_fold_entry(row) {
                    entries.push(entry);
                    entry_row_indices.push(local_idx);
                }
            }
            let terminal_entry_idx = entries.iter().rposition(|entry| {
                matches!(
                    entry,
                    FoldEntry::Assistant {
                        is_async: false,
                        ..
                    }
                )
            });
            let terminal_non_blank = terminal_entry_idx.map(|i| entry_row_indices[i]);
            let (has_terminal_assistant, terminal_assistant_index) = match terminal_non_blank {
                Some(idx) => (true, idx),
                None if !has_non_blank_async => match terminal_blank_fallback {
                    Some(idx) => (true, idx),
                    None => (false, indices.len()),
                },
                None => (false, indices.len()),
            };
            let mut retained = retained_turn_fold_assistant_ids(&entries);
            if has_terminal_assistant
                && let Some(id) = items[indices[terminal_assistant_index]]["sourceItemId"].as_str()
            {
                retained.insert(id.to_string());
            }
            for id in final_answer_ids {
                retained.insert(id);
            }
            run_info.insert(
                key,
                CompletedRunInfo {
                    index_by_row,
                    has_streaming_assistant,
                    has_live_subagent,
                    has_terminal_assistant,
                    terminal_assistant_index,
                    retained_assistant_ids: retained,
                },
            );
        }
    }

    let mut segments: HashMap<String, usize> = HashMap::new();
    let mut group_order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, row) in items.iter().enumerate() {
        let item = &row["item"];
        let Some(run_id) = item["runId"].as_str() else {
            continue;
        };
        let run_key = format!(
            "{}:{run_id}",
            row["sourceThreadId"].as_str().unwrap_or_default()
        );
        if item["type"] == "user_message" {
            *segments.entry(run_key.clone()).or_insert(0) += 1;
        }
        if blocked.contains(run_id) {
            continue;
        }
        let rs = run_status_of(item);
        let ats = attempt_status_of(item);
        let mut eligible = is_foldable_work_item(item, rs, ats);
        if !eligible
            && defer_turns
            && ats != Some("superseded")
            && let Some(info) = run_info.get(&run_key)
            && let Some(&local_idx) = info.index_by_row.get(&idx)
            && !info.has_streaming_assistant
            && local_idx < info.terminal_assistant_index
        {
            eligible = match item["type"].as_str().unwrap_or_default() {
                "assistant_message" => {
                    let source_id = row["sourceItemId"].as_str().unwrap_or_default();
                    item["status"] == "completed"
                        && item["streaming"] != true
                        && item["delivery"] != "async"
                        && !item_has_attachments(item)
                        && !info.retained_assistant_ids.contains(source_id)
                }
                "subagent" => {
                    !info.has_live_subagent
                        && is_terminal_subagent_status(item["status"].as_str())
                        && item["isWorkflowSubagent"] != true
                        && latest_started_run_id.as_deref() != Some(run_id)
                }
                "checkpoint" => info.has_terminal_assistant,
                _ => false,
            };
        }
        if !eligible {
            continue;
        }
        let seg = segments.get(&run_key).copied().unwrap_or(0);
        let attempt = item["attemptId"].as_str().unwrap_or_default();
        let key = format!("{run_key}:{seg}:{attempt}");
        if !groups.contains_key(&key) {
            group_order.push(key.clone());
        }
        groups.entry(key).or_default().push(idx);
    }

    let mut omitted: HashSet<usize> = HashSet::new();
    let mut deferred_markers: HashMap<usize, Value> = HashMap::new();
    for key in group_order {
        let indices = &groups[&key];
        let Some(anchor_offset) = indices.iter().position(|&idx| {
            let item = &items[idx]["item"];
            is_foldable_work_item(item, run_status_of(item), attempt_status_of(item))
        }) else {
            continue;
        };
        let slice = &indices[anchor_offset..];
        if slice.len() <= limit {
            continue;
        }
        let ids: HashSet<String> = slice
            .iter()
            .filter_map(|&idx| items[idx]["sourceItemId"].as_str().map(str::to_string))
            .collect();
        if retain.is_some_and(|id| ids.contains(id)) {
            continue;
        }
        if let Some(anchor) = items[slice[0]]["sourceItemId"].as_str() {
            folds.insert(anchor.to_string(), ids);
        }
        let first = slice[0];
        let last = &items[*slice.last().unwrap_or(&first)];
        for &row_idx in &slice[1..] {
            omitted.insert(row_idx);
        }
        let deferred_turn = defer_turns
            && slice
                .iter()
                .any(|&idx| !is_deferrable_work_item(&items[idx]["item"]));
        let deferred_subagents = defer_turns
            && slice
                .iter()
                .any(|&idx| items[idx]["item"]["type"] == "subagent");
        let has_deferred_turn_content = defer_turns
            && slice[1..].iter().any(|&idx| {
                matches!(
                    items[idx]["item"]["type"].as_str(),
                    Some("assistant_message" | "subagent")
                )
            });
        let last_ordinal = last["item"]["ordinal"]
            .as_i64()
            .or_else(|| last["position"].as_i64())
            .unwrap_or(0);
        let mut cursor_payload = json!({
            "v": 1,
            "seq": 0,
            "st": last["sourceThreadId"],
            "si": last["sourceItemId"],
            "p": last_ordinal,
            "inclusive": true,
        });
        if deferred_turn {
            cursor_payload["dt"] = json!(true);
            cursor_payload["ds"] = json!(deferred_subagents);
        }
        let mut marker = json!({
            "cursor": encode_cursor(&cursor_payload),
            "itemCount": slice.len(),
            "lastOrdinal": last_ordinal,
        });
        if has_deferred_turn_content {
            marker["deferredTurn"] = json!(true);
        }
        deferred_markers.insert(first, marker);
    }

    if omitted.is_empty() {
        return folds;
    }

    let mut omitted_local_ids: HashSet<String> = HashSet::new();
    for &idx in &omitted {
        if items[idx]["visibility"] == "local"
            && let Some(id) = items[idx]["sourceItemId"].as_str()
        {
            omitted_local_ids.insert(id.to_string());
        }
    }

    let mut new_visible: Vec<Value> = Vec::with_capacity(items.len() - omitted.len());
    let mut updated_markers: HashMap<String, Value> = HashMap::new();
    for (idx, mut row) in items.into_iter().enumerate() {
        if omitted.contains(&idx) {
            continue;
        }
        if let Some(marker) = deferred_markers.remove(&idx) {
            if let Some(id) = row["sourceItemId"].as_str() {
                updated_markers.insert(id.to_string(), marker.clone());
            }
            if let Some(item_obj) = row["item"].as_object_mut() {
                item_obj.insert("deferredWork".to_string(), marker);
            }
        }
        row["position"] = json!(new_visible.len());
        new_visible.push(row);
    }
    projection["visibleTurnItems"] = Value::Array(new_visible);

    if let Some(turn_items) = projection["turnItems"].as_array_mut() {
        turn_items.retain(|item| {
            item["id"]
                .as_str()
                .is_none_or(|id| !omitted_local_ids.contains(id))
        });
        for item in turn_items {
            if let Some(id) = item["id"].as_str()
                && let Some(marker) = updated_markers.get(id)
                && let Some(obj) = item.as_object_mut()
            {
                obj.insert("deferredWork".to_string(), marker.clone());
            }
        }
    }
    folds
}

fn is_provider_native_subagent_thread(thread: &Value) -> bool {
    thread["lineage"]["providerNativeSubagent"] == true
        || thread["lineage"]["relationshipToParent"] == "subagent"
            && thread["lineage"]["executionMode"] == "provider_native"
}

fn cmp_time_and_id(a_time: &str, a_id: &str, b_time: &str, b_id: &str) -> std::cmp::Ordering {
    a_time.cmp(b_time).then_with(|| a_id.cmp(b_id))
}

/// Empties the body of a plan that is no longer open, which its turn item
/// still holds. The newest todo list stays whole.
pub fn trim_closed_plans(projection: &mut Value) {
    let ordinals: HashMap<String, i64> = projection["runs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|run| Some((run["id"].as_str()?.to_string(), run["ordinal"].as_i64()?)))
        .collect();
    let Some(plans) = projection["plans"].as_array_mut() else {
        return;
    };
    let mut latest: Option<(i64, String)> = None;
    for plan in plans.iter() {
        if plan["kind"] == "todo_list"
            && plan["status"] != "superseded"
            && let Some(&ordinal) = plan["runId"].as_str().and_then(|id| ordinals.get(id))
            && latest.as_ref().is_none_or(|(known, _)| ordinal >= *known)
        {
            latest = Some((ordinal, plan["id"].as_str().unwrap_or_default().to_string()));
        }
    }
    for plan in plans {
        if plan["status"] == "active"
            || latest
                .as_ref()
                .is_some_and(|(_, id)| plan["id"] == id.as_str())
        {
            continue;
        }
        let proposed = plan["kind"] == "proposed_plan";
        if let Some(plan) = plan.as_object_mut() {
            if proposed {
                plan.insert("markdown".into(), json!(""));
            } else {
                plan.remove("explanation");
            }
            plan.insert("detailInTurnItem".into(), json!(true));
        }
    }
}

/// Drops what rewound runs left, as Node's history window does. The thread's
/// latest run stays listed even when rewound, but not what it did.
pub fn drop_rewound_runs(projection: &mut Value) {
    let ids = |rows: &Value, keep: &dyn Fn(&Value) -> bool| -> HashSet<String> {
        rows.as_array()
            .into_iter()
            .flatten()
            .filter(|row| keep(row))
            .filter_map(|row| row["id"].as_str().map(str::to_string))
            .collect()
    };
    let rewound = ids(&projection["runs"], &|run| run["status"] == "rolled_back");
    if rewound.is_empty() {
        return;
    }
    let listed = projection["runs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|run| !(run["status"] == "queued" && run["queueHeld"] == true))
        .filter(|run| !(run["status"] == "cancelled" && run["startedAt"].is_null()))
        .max_by_key(|run| run["ordinal"].as_i64())
        .and_then(|run| run["id"].as_str().map(str::to_string));
    let of_rewound = |row: &Value| row["runId"].as_str().is_some_and(|id| rewound.contains(id));
    let attempts = ids(&projection["attempts"], &of_rewound);
    if let Some(runs) = projection["runs"].as_array_mut() {
        runs.retain(|run| {
            let id = run["id"].as_str().unwrap_or_default();
            !rewound.contains(id) || listed.as_deref() == Some(id)
        });
    }
    for field in ["attempts", "nodes", "turnItems", "plans"] {
        if let Some(rows) = projection[field].as_array_mut() {
            rows.retain(|row| !of_rewound(row));
        }
    }
    if let Some(turns) = projection["providerTurns"].as_array_mut() {
        turns.retain(|turn| {
            turn["runAttemptId"]
                .as_str()
                .is_none_or(|id| !attempts.contains(id))
        });
    }
}

/// Leaves the runs Node's history window loads: those under way, those a turn
/// item shows, the one the thread presents as latest and the task list's. A
/// queued run emptied by a steer is none of these.
pub fn retain_shown_runs(projection: &mut Value) {
    let mut shown: HashSet<String> = projection["turnItems"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item["runId"].as_str().map(str::to_string))
        .collect();
    let runs = projection["runs"].as_array();
    if let Some(latest) = runs.and_then(|runs| latest_unheld_run(runs)) {
        shown.extend(latest["id"].as_str().map(str::to_string));
    }
    let listed = projection["plans"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|plan| plan["kind"] == "todo_list" && plan["status"] != "superseded");
    shown.extend(listed.filter_map(|plan| plan["runId"].as_str().map(str::to_string)));
    if let Some(runs) = projection["runs"].as_array_mut() {
        runs.retain(|run| {
            matches!(
                run["status"].as_str(),
                Some("queued" | "preparing" | "starting" | "running" | "waiting")
            ) || run["id"].as_str().is_some_and(|id| shown.contains(id))
        });
    }
}

/// Leaves the messages Node's history window loads: those a turn item shows, and
/// those of runs still under way.
pub fn retain_shown_messages(projection: &mut Value) {
    let shown: HashSet<String> = projection["turnItems"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item["messageId"].as_str().map(str::to_string))
        .collect();
    let live: HashSet<String> = projection["runs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|run| {
            matches!(
                run["status"].as_str(),
                Some("queued" | "preparing" | "starting" | "running" | "waiting")
            )
        })
        .filter_map(|run| run["id"].as_str().map(str::to_string))
        .collect();
    if let Some(messages) = projection["messages"].as_array_mut() {
        messages.retain(|message| {
            message["id"].as_str().is_some_and(|id| shown.contains(id))
                || message["runId"]
                    .as_str()
                    .is_some_and(|run| live.contains(run))
        });
    }
}

/// Applies `pruneOffWindowMessages=1` to `projection.messages`.
pub fn prune_off_window_messages(projection: &mut Value) {
    let mut retained_message_ids: HashSet<String> = HashSet::new();
    let mut turn_item_run_ids: HashSet<String> = HashSet::new();
    if let Some(items) = projection["turnItems"].as_array() {
        for item in items {
            if let Some(id) = item["messageId"].as_str() {
                retained_message_ids.insert(id.to_string());
            }
            if let Some(run_id) = item["runId"].as_str() {
                turn_item_run_ids.insert(run_id.to_string());
            }
        }
    }
    let runs = projection["runs"].as_array();
    let latest_run_id = runs
        .into_iter()
        .flatten()
        .max_by_key(|run| run["ordinal"].as_i64().unwrap_or(-1))
        .and_then(|run| run["id"].as_str())
        .map(str::to_string);
    let mut retained_run_ids: HashSet<String> = HashSet::new();
    for run in runs.into_iter().flatten() {
        let id = run["id"].as_str().unwrap_or_default();
        let status = run["status"].as_str().unwrap_or_default();
        let active_or_queued = matches!(
            status,
            "preparing" | "starting" | "running" | "waiting" | "queued"
        );
        if latest_run_id.as_deref() == Some(id) || active_or_queued {
            retained_run_ids.insert(id.to_string());
            if let Some(uid) = run["userMessageId"].as_str() {
                retained_message_ids.insert(uid.to_string());
            }
        }
    }
    let mut latest_assistant_run_ids = retained_run_ids;
    for pt in projection["providerThreads"]
        .as_array()
        .into_iter()
        .flatten()
    {
        for task in pt["pendingBackgroundTasks"]
            .as_array()
            .into_iter()
            .flatten()
        {
            if let Some(run_id) = task["runId"].as_str() {
                latest_assistant_run_ids.insert(run_id.to_string());
            }
        }
    }
    for cp in projection["checkpoints"].as_array().into_iter().flatten() {
        if let Some(run_id) = cp["runId"].as_str() {
            latest_assistant_run_ids.insert(run_id.to_string());
        }
    }
    for handoff in projection["contextHandoffs"]
        .as_array()
        .into_iter()
        .flatten()
    {
        if let Some(mid) = handoff["summaryMessageId"].as_str() {
            retained_message_ids.insert(mid.to_string());
        }
    }
    for run in runs.into_iter().flatten() {
        if let Some(mid) = run
            .pointer("/delegatedCompletion/delivery/messageId")
            .and_then(Value::as_str)
        {
            retained_message_ids.insert(mid.to_string());
        }
        if let Some(run_id) = run["id"].as_str()
            && (latest_assistant_run_ids.contains(run_id) || turn_item_run_ids.contains(run_id))
            && let Some(uid) = run["userMessageId"].as_str()
        {
            retained_message_ids.insert(uid.to_string());
        }
    }

    let keep_first_user = is_provider_native_subagent_thread(&projection["thread"]);
    let mut latest_user: Option<(String, String)> = None;
    let mut first_user: Option<(String, String)> = None;
    let mut latest_assistant_by_run: HashMap<String, (String, String)> = HashMap::new();
    for msg in projection["messages"].as_array().into_iter().flatten() {
        let id = msg["id"].as_str().unwrap_or_default();
        let role = msg["role"].as_str().unwrap_or_default();
        if role == "user" {
            let updated = msg["updatedAt"].as_str().unwrap_or_default();
            if latest_user
                .as_ref()
                .is_none_or(|(t, i)| cmp_time_and_id(updated, id, t, i).is_gt())
            {
                latest_user = Some((updated.to_string(), id.to_string()));
            }
            if keep_first_user {
                let created = msg["createdAt"].as_str().unwrap_or_default();
                if first_user
                    .as_ref()
                    .is_none_or(|(t, i)| cmp_time_and_id(created, id, t, i).is_lt())
                {
                    first_user = Some((created.to_string(), id.to_string()));
                }
            }
        }
        if role == "assistant"
            && msg["streaming"] != true
            && let Some(run_id) = msg["runId"].as_str()
            && latest_assistant_run_ids.contains(run_id)
        {
            let created = msg["createdAt"].as_str().unwrap_or_default();
            if latest_assistant_by_run
                .get(run_id)
                .is_none_or(|(t, i)| cmp_time_and_id(created, id, t, i).is_gt())
            {
                latest_assistant_by_run
                    .insert(run_id.to_string(), (created.to_string(), id.to_string()));
            }
        }
    }
    if let Some((_, id)) = latest_user {
        retained_message_ids.insert(id);
    }
    if let Some((_, id)) = first_user {
        retained_message_ids.insert(id);
    }
    for (_, id) in latest_assistant_by_run.into_values() {
        retained_message_ids.insert(id);
    }
    if let Some(messages) = projection["messages"].as_array_mut() {
        messages.retain(|msg| {
            let id = msg["id"].as_str().unwrap_or_default();
            retained_message_ids.contains(id)
                || msg["streaming"] == true
                || (msg["role"] == "user"
                    && msg["runId"]
                        .as_str()
                        .is_some_and(|rid| latest_assistant_run_ids.contains(rid)))
                || msg["workflowScript"] == true
        });
    }
}

/// Matches Node's `cohortMessageIds` SQL filter after `deferWork` folds items
/// out of `turnItems` when `pruneOffWindowMessages` is false.
pub fn prune_folded_messages(projection: &mut Value) {
    let mut retained: HashSet<String> = HashSet::new();
    for item in projection["turnItems"].as_array().into_iter().flatten() {
        if let Some(mid) = item["messageId"].as_str() {
            retained.insert(mid.to_string());
        }
    }
    let mut active_runs: HashSet<String> = HashSet::new();
    for run in projection["runs"].as_array().into_iter().flatten() {
        let active = matches!(
            run["status"].as_str(),
            Some("preparing" | "starting" | "running" | "waiting" | "queued")
        );
        if active {
            if let Some(rid) = run["id"].as_str() {
                active_runs.insert(rid.to_string());
            }
            if let Some(uid) = run["userMessageId"].as_str() {
                retained.insert(uid.to_string());
            }
        }
    }
    if let Some(messages) = projection["messages"].as_array_mut() {
        messages.retain(|msg| {
            let id = msg["id"].as_str().unwrap_or_default();
            retained.contains(id)
                || msg["runId"]
                    .as_str()
                    .is_some_and(|rid| active_runs.contains(rid))
                || msg.get("delegatedCompletion").is_some_and(|v| !v.is_null())
                || msg["workflowScript"] == true
        });
    }
}

/// Applies `historyGap=1`: if `prompt` leads the current window without any user
/// turn inside it, prepends the prompt row and returns the updated `(has_more, history_cursor, gap_cursor)`.
pub fn apply_detached_prompt(
    projection: &mut Value,
    thread_id: &str,
    snapshot_sequence: i64,
    prompt_item: Value,
    has_earlier: bool,
    current_cursor: Option<String>,
) -> Option<(bool, Option<String>, String)> {
    let items = projection["visibleTurnItems"].as_array()?;
    let oldest = items.first()?;
    if oldest["visibility"] != "local" {
        return None;
    }
    let prompt_ordinal = prompt_item["ordinal"].as_i64()?;
    let oldest_ordinal = oldest["item"]["ordinal"].as_i64()?;
    if prompt_ordinal >= oldest_ordinal {
        return None;
    }
    let window_run_id = items.iter().find_map(|row| row["item"]["runId"].as_str());
    if window_run_id != prompt_item["runId"].as_str() {
        return None;
    }
    if items.iter().any(|row| is_user_turn(&row["item"])) {
        return None;
    }
    let prompt_id = prompt_item["id"].as_str()?.to_string();
    let oldest_id = oldest["sourceItemId"].as_str()?.to_string();
    let prompt_row = json!({
        "position": 0,
        "visibility": "local",
        "sourceThreadId": thread_id,
        "sourceItemId": prompt_id,
        "item": prompt_item,
    });
    let mut new_visible = Vec::with_capacity(items.len() + 1);
    new_visible.push(prompt_row);
    for (offset, mut row) in items.clone().into_iter().enumerate() {
        row["position"] = json!(offset + 1);
        new_visible.push(row);
    }
    projection["visibleTurnItems"] = Value::Array(new_visible);
    if let Some(turn_items) = projection["turnItems"].as_array_mut() {
        let present = turn_items
            .iter()
            .any(|item| item["id"].as_str() == Some(prompt_id.as_str()));
        if !present {
            turn_items.insert(0, prompt_item);
        }
    }
    let next_cursor = has_earlier
        .then(|| encode_gap_cursor(snapshot_sequence, thread_id, &prompt_id, prompt_ordinal));
    let gap_cursor = current_cursor.unwrap_or_else(|| {
        encode_gap_cursor(snapshot_sequence, thread_id, &oldest_id, oldest_ordinal)
    });
    Some((has_earlier, next_cursor, gap_cursor))
}
