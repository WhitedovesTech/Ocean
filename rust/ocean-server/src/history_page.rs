//! One page of older history, before the cursor a snapshot or a page gave.
//! Node's `selectHistoryPageFromCursor` and `selectDeferredWorkPage`.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};

use crate::storage::{decode_thread_history_cursor, encode_thread_history_cursor};
use crate::thread_bounded::{fold_work, is_deferrable_work_item};

pub(crate) struct Query<'a> {
    pub cursor: &'a str,
    pub through_entry_id: Option<&'a str>,
    /// `work` opens a folded group, `conversation` leaves tool rows out.
    pub view: Option<&'a str>,
    pub defer_work: bool,
    pub defer_turns: bool,
}

pub(crate) struct InvalidCursor;

struct Policy {
    max_user_turns: usize,
    max_items: usize,
    max_turn_items: usize,
    max_raw_turns: usize,
    max_bytes: usize,
}

/// `OLDER_THREAD_HISTORY_PAGE_POLICY`.
const OLDER: Policy = Policy {
    max_user_turns: 40,
    max_items: 150,
    max_turn_items: 1_000,
    max_raw_turns: 300,
    max_bytes: 2 * 1_048_576,
};

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}

fn is_turn_start(item: &Value) -> bool {
    item["type"] == "user_message"
        && matches!(text(item, "inputIntent"), "turn_start" | "queued_turn")
}

fn is_user_turn(item: &Value) -> bool {
    is_turn_start(item) && item["createdBy"] == "user"
}

/// `findCursorEndIndex`: how many rows come before the cursor.
fn end_index(rows: &[Value], cursor: &Value) -> usize {
    let (thread, id) = (text(cursor, "st"), text(cursor, "si"));
    let inclusive = cursor["inclusive"] == true;
    if let Some(at) = rows
        .iter()
        .position(|row| text(row, "sourceThreadId") == thread && text(row, "sourceItemId") == id)
    {
        return at + usize::from(inclusive);
    }
    // A rewind can hide the anchor and shift every newer row's position.
    if let Some(ordinal) = cursor["o"].as_i64() {
        return rows
            .iter()
            .position(|row| {
                row["visibility"] == "local"
                    && text(row, "sourceThreadId") == thread
                    && row["item"]["ordinal"].as_i64().is_some_and(|at| {
                        at > ordinal || (at == ordinal && text(row, "sourceItemId") >= id)
                    })
            })
            .unwrap_or(rows.len());
    }
    let position = cursor["p"].as_i64().unwrap_or(0);
    rows.iter()
        .position(|row| {
            if inclusive {
                text(row, "sourceThreadId") == thread
                    && row["item"]["ordinal"]
                        .as_i64()
                        .or_else(|| row["position"].as_i64())
                        .is_some_and(|at| at > position)
            } else {
                row["position"].as_i64().is_some_and(|at| at >= position)
            }
        })
        .unwrap_or(rows.len())
}

/// Which rows start a turn: a turn's first input, or a message that says so.
fn turn_starts(rows: &[Value]) -> Vec<bool> {
    let mut started = HashSet::new();
    rows.iter()
        .map(|row| {
            let item = &row["item"];
            let notification = item["type"] == "notification";
            if item["type"] != "user_message" && !notification {
                return false;
            }
            let first = item["runId"]
                .as_str()
                .is_some_and(|run| started.insert(run.to_string()));
            if notification {
                first
            } else {
                is_turn_start(item)
            }
        })
        .collect()
}

struct Selected {
    rows: Vec<Value>,
    has_more: bool,
    next_cursor: Option<String>,
    earlier_user_message: bool,
}

/// `selectOlderTimelinePage`: the newest whole turns before `end` that fit.
fn select(
    rows: &[Value],
    end: usize,
    policy: &Policy,
    sequence: i64,
    deferred: Option<bool>,
) -> Selected {
    let end = end.min(rows.len());
    let candidates = &rows[..end];
    let starts = turn_starts(candidates);
    let turn_limit = candidates
        .iter()
        .any(|row| is_user_turn(&row["item"]))
        .then_some(policy.max_user_turns);
    let max_items = match turn_limit {
        Some(_) => policy.max_turn_items,
        None => policy.max_items,
    };
    let (mut bytes, mut user_turns, mut raw_turns) = (0, 0, 0);
    let mut first = end;
    for index in (0..end).rev() {
        let taken = end - 1 - index;
        if taken > 0
            && (taken >= max_items
                || turn_limit
                    .is_some_and(|limit| user_turns >= limit || raw_turns >= policy.max_raw_turns))
        {
            break;
        }
        let size = serde_json::to_vec(&rows[index]).map_or(0, |encoded| encoded.len());
        if taken > 0 && bytes + size > policy.max_bytes {
            break;
        }
        first = index;
        bytes += size;
        user_turns += usize::from(is_user_turn(&rows[index]["item"]));
        raw_turns += usize::from(starts[index]);
    }
    let selected = rows[first..end].to_vec();
    let has_more = first > 0 && !selected.is_empty();
    let human =
        |row: &Value| row["item"]["type"] == "user_message" && row["item"]["createdBy"] == "user";
    let earlier_user_message = has_more
        && user_turns == 0
        && if selected.iter().any(human) {
            rows[..first].iter().any(|row| is_user_turn(&row["item"]))
        } else {
            rows[..first].iter().any(human)
        };
    let next_cursor = selected.first().filter(|_| has_more).map(|oldest| {
        let local = oldest["visibility"] == "local";
        let cursor = encode_thread_history_cursor(
            sequence,
            text(oldest, "sourceThreadId"),
            text(oldest, "sourceItemId"),
            oldest["position"].as_u64().unwrap_or(0) as usize,
            local.then(|| oldest["item"]["ordinal"].as_i64()).flatten(),
        );
        match (deferred, decode_thread_history_cursor(&cursor)) {
            (Some(subagents), Some(mut payload)) => {
                payload["dt"] = json!(true);
                payload["ds"] = json!(subagents);
                crate::thread_bounded::encode_cursor(&payload)
            }
            _ => cursor,
        }
    });
    Selected {
        rows: selected,
        has_more,
        next_cursor,
        earlier_user_message,
    }
}

/// An interrupt's result is hidden by clients without its request.
fn with_interrupt_requests(all: &[Value], page: Vec<Value>) -> Vec<Value> {
    let run = |row: &Value| row["item"]["runId"].as_str().map(str::to_string);
    let of = |rows: &[Value], kind: &str| {
        rows.iter()
            .filter(|row| row["item"]["type"] == kind)
            .filter_map(run)
            .collect::<HashSet<_>>()
    };
    let asked = of(&page, "run_interrupt_request");
    let lacking: HashSet<String> = of(&page, "run_interrupt_result")
        .difference(&asked)
        .cloned()
        .collect();
    if lacking.is_empty() {
        return page;
    }
    let mut rows: Vec<Value> = all
        .iter()
        .filter(|row| {
            row["item"]["type"] == "run_interrupt_request"
                && run(row).is_some_and(|run| lacking.contains(&run))
        })
        .cloned()
        .collect();
    rows.extend(page);
    rows.sort_by_key(|row| row["position"].as_u64());
    rows.dedup_by_key(|row| row["position"].as_u64());
    rows
}

/// The page of `projection`'s whole timeline that ends at the query's cursor.
pub(crate) fn page(
    projection: &Value,
    sequence: i64,
    query: &Query<'_>,
) -> Result<Value, InvalidCursor> {
    let cursor = decode_thread_history_cursor(query.cursor)
        .filter(|cursor| cursor["v"] == 1 && cursor["si"].is_string())
        .ok_or(InvalidCursor)?;
    let mut all: Vec<Value> = projection["visibleTurnItems"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    for (position, row) in all.iter_mut().enumerate() {
        row["position"] = json!(position);
    }
    let end = end_index(&all, &cursor);
    let anchor = query.through_entry_id.and_then(|wanted| {
        all.iter().position(|row| {
            let item = &row["item"];
            item["messageId"]
                .as_str()
                .unwrap_or_else(|| text(item, "id"))
                == wanted
                || text(row, "sourceItemId") == wanted
        })
    });
    let folding = |rows: &[Value], turns: bool, limit: usize, retain: Option<&str>| {
        let mut folded = json!({
            "runs": projection["runs"],
            "attempts": projection["attempts"],
            "visibleTurnItems": rows,
        });
        let groups = fold_work(&mut folded, turns, limit, retain);
        (
            folded["visibleTurnItems"]
                .as_array()
                .cloned()
                .unwrap_or_default(),
            groups,
        )
    };
    let (selected, history) = if query.view == Some("work") {
        let at = anchor.filter(|at| *at < end).ok_or(InvalidCursor)?;
        let deferred = (cursor["dt"] == true).then(|| cursor["ds"] != false);
        let rows: Vec<Value> = if deferred.is_some() {
            let (_, groups) = folding(&all, true, 0, None);
            let group = groups
                .get(text(&all[at], "sourceItemId"))
                .ok_or(InvalidCursor)?;
            all[at..end]
                .iter()
                .filter(|row| group.contains(text(row, "sourceItemId")))
                .cloned()
                .collect()
        } else {
            let anchor = &all[at];
            all[at..end]
                .iter()
                .filter(|row| {
                    row["sourceThreadId"] == anchor["sourceThreadId"]
                        && row["item"]["runId"] == anchor["item"]["runId"]
                        && row["item"]["attemptId"] == anchor["item"]["attemptId"]
                        && is_deferrable_work_item(&row["item"])
                })
                .cloned()
                .collect()
        };
        let selected = select(&rows, rows.len(), &OLDER, sequence, deferred);
        (selected, all.clone())
    } else {
        let policy = match anchor.filter(|at| *at < end) {
            // A jump loads every row on the way, bounded by size alone.
            Some(at) => {
                let turns = all[at..end]
                    .iter()
                    .filter(|row| is_user_turn(&row["item"]))
                    .count();
                Policy {
                    max_user_turns: turns + usize::from(!is_user_turn(&all[at]["item"])),
                    max_items: 4_000,
                    max_turn_items: 4_000,
                    max_raw_turns: usize::MAX,
                    max_bytes: 8 * 1_048_576,
                }
            }
            None => OLDER,
        };
        let history = if query.defer_work {
            let limit = if query.through_entry_id.is_some() {
                1
            } else {
                crate::thread_bounded::INLINE_WORK_ITEM_LIMIT
            };
            let retain = anchor.map(|at| text(&all[at], "sourceItemId"));
            let (mut folded, _) = folding(&all, query.defer_turns, limit, retain);
            // Folding renumbers; positions stay those of the whole timeline.
            let places: HashMap<(String, String), u64> = all
                .iter()
                .map(|row| {
                    (
                        (
                            text(row, "sourceThreadId").to_string(),
                            text(row, "sourceItemId").to_string(),
                        ),
                        row["position"].as_u64().unwrap_or(0),
                    )
                })
                .collect();
            for row in &mut folded {
                let key = (
                    text(row, "sourceThreadId").to_string(),
                    text(row, "sourceItemId").to_string(),
                );
                if let Some(place) = places.get(&key) {
                    row["position"] = json!(place);
                }
            }
            folded
        } else {
            all.clone()
        };
        // Folding can hide the cursor's row: the page then ends at the next kept one.
        let boundary = all.get(end).and_then(|row| row["position"].as_u64());
        let history_end = boundary.map_or(history.len(), |boundary| {
            history
                .iter()
                .position(|row| row["position"].as_u64().is_some_and(|at| at >= boundary))
                .unwrap_or(history.len())
        });
        let mut selected = select(&history, history_end, &policy, sequence, None);
        if query.view == Some("conversation") {
            selected.rows.retain(|row| {
                !matches!(
                    text(&row["item"], "type"),
                    "command_execution" | "reasoning" | "file_change" | "dynamic_tool"
                )
            });
        }
        (selected, history)
    };
    let mut rows = with_interrupt_requests(&history, selected.rows);
    for row in &mut rows {
        if let Some(item) = row.get_mut("item") {
            crate::thread_wire::omit_command_output(item);
        }
    }
    let records = |list: &str, key: &str, kind: &[&str]| {
        let wanted: HashSet<&str> = rows
            .iter()
            .filter(|row| kind.contains(&text(&row["item"], "type")))
            .filter_map(|row| row["item"][key].as_str())
            .collect();
        projection[list]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|record| wanted.contains(text(record, "id")))
            .cloned()
            .collect::<Vec<_>>()
    };
    let mut page = Map::new();
    page.insert("snapshotSequence".into(), json!(sequence));
    page.insert("nextCursor".into(), json!(selected.next_cursor));
    page.insert("hasMoreHistory".into(), json!(selected.has_more));
    if selected.earlier_user_message {
        page.insert("hasEarlierUserMessage".into(), json!(true));
    }
    let subagents = records("subagents", "subagentId", &["subagent"]);
    if !subagents.is_empty() {
        page.insert("subagents".into(), json!(subagents));
    }
    let messages = records(
        "messages",
        "messageId",
        &["user_message", "assistant_message"],
    );
    if !messages.is_empty() {
        page.insert("messages".into(), json!(messages));
    }
    page.insert("items".into(), Value::Array(rows));
    Ok(Value::Object(page))
}
