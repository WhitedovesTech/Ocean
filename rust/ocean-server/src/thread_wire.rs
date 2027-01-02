use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};

use crate::{protocol::intern_record_ids, storage::EventRow};

#[derive(Clone, Copy)]
pub struct ThreadStreamOptions {
    pub accept_bounded_snapshot: bool,
    pub accept_compact_turn_items: bool,
    pub accept_deduped_bodies: bool,
    pub accept_compact_ids: bool,
    pub accept_compact_item_bodies: bool,
}

pub fn build_thread_snapshot_stream_item(
    snapshot_sequence: i64,
    projection: Value,
    options: &ThreadStreamOptions,
) -> Value {
    build_thread_snapshot_stream_item_paged(
        snapshot_sequence,
        projection,
        options,
        false,
        None,
        None,
    )
}

pub fn build_thread_snapshot_stream_item_paged(
    snapshot_sequence: i64,
    mut projection: Value,
    options: &ThreadStreamOptions,
    has_more_history: bool,
    history_cursor: Option<String>,
    latest_local_turn_ordinal_override: Option<i64>,
) -> Value {
    let latest_local_ordinal = latest_local_turn_ordinal_override.or_else(|| {
        projection
            .get("visibleTurnItems")
            .and_then(Value::as_array)
            .and_then(|items| {
                items
                    .iter()
                    .filter_map(|row| {
                        if row.get("visibility").and_then(Value::as_str) == Some("local") {
                            row.pointer("/item/ordinal").and_then(Value::as_i64)
                        } else {
                            None
                        }
                    })
                    .max()
            })
    });

    if let Some(proj_obj) = projection.as_object_mut() {
        if options.accept_bounded_snapshot {
            filter_bounded_runs(proj_obj);
        }
        if options.accept_compact_item_bodies {
            compact_projection_item_bodies(proj_obj);
        }
        if options.accept_deduped_bodies {
            dedupe_projection_bodies(proj_obj);
        }
        if options.accept_compact_turn_items {
            proj_obj.insert("turnItems".to_string(), json!([]));
        }
    }

    let ids = if options.accept_compact_ids {
        projection.as_object_mut().map(intern_record_ids)
    } else {
        None
    };

    let mut item = Map::new();
    item.insert("kind".to_string(), json!("snapshot"));
    item.insert("snapshotSequence".to_string(), json!(snapshot_sequence));
    item.insert("projection".to_string(), projection);
    if options.accept_bounded_snapshot {
        item.insert(
            "historyCursor".to_string(),
            history_cursor.map_or(Value::Null, Value::String),
        );
        item.insert("hasMoreHistory".to_string(), json!(has_more_history));
        item.insert(
            "latestLocalTurnOrdinal".to_string(),
            latest_local_ordinal.map_or(Value::Null, |ord| json!(ord)),
        );
    }
    if options.accept_compact_turn_items {
        item.insert("turnItemsOmitLocalVisible".to_string(), json!(true));
    }
    if let Some(table) = ids {
        item.insert("ids".to_string(), Value::Array(table));
    }

    Value::Object(item)
}

pub fn event_row_to_stream_item(row: &EventRow, compact_item_bodies: bool) -> Option<Value> {
    let mut payload: Value = serde_json::from_str(&row.payload_json).ok()?;
    if compact_item_bodies {
        match row.event_type.as_str() {
            "turn-item.updated" => compact_turn_item_body(&mut payload),
            "subagent.updated" => compact_subagent_body(&mut payload),
            _ => {}
        }
    }
    if row.event_type == "turn-item.updated" {
        omit_command_output(&mut payload);
    }

    let mut event = Map::new();
    event.insert("id".to_string(), json!(row.id));
    event.insert("threadId".to_string(), json!(row.stream_id));
    event.insert("type".to_string(), json!(row.event_type));
    event.insert("occurredAt".to_string(), json!(row.occurred_at));
    event.insert("payload".to_string(), payload);

    if let Ok(Value::Object(meta)) = serde_json::from_str::<Value>(&row.metadata_json) {
        for key in [
            "runId",
            "nodeId",
            "driver",
            "providerInstanceId",
            "rawEventId",
            "cleanup",
        ] {
            if let Some(val) = meta.get(key) {
                event.insert(key.to_string(), val.clone());
            }
        }
    }

    Some(json!({
        "kind": "event",
        "sequence": row.sequence,
        "event": Value::Object(event)
    }))
}

fn filter_bounded_runs(proj: &mut Map<String, Value>) {
    let referenced: HashSet<String> = proj
        .get("visibleTurnItems")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|row| row.pointer("/item/runId").and_then(Value::as_str))
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let Some(Value::Array(runs)) = proj.get_mut("runs") else {
        return;
    };
    let latest_id = runs
        .iter()
        .max_by_key(|r| r.get("ordinal").and_then(Value::as_i64).unwrap_or(-1))
        .and_then(|r| r.get("id").and_then(Value::as_str))
        .map(ToOwned::to_owned);
    runs.retain(|run| {
        let id = run.get("id").and_then(Value::as_str).unwrap_or("");
        let status = run.get("status").and_then(Value::as_str).unwrap_or("");
        referenced.contains(id)
            || latest_id.as_deref() == Some(id)
            || matches!(
                status,
                "preparing" | "starting" | "running" | "waiting" | "queued"
            )
    });
}

fn compact_projection_item_bodies(proj: &mut Map<String, Value>) {
    if let Some(Value::Array(checkpoints)) = proj.get_mut("checkpoints") {
        for checkpoint in checkpoints {
            omit_checkpoint_files(checkpoint, false);
        }
    }
    if let Some(Value::Array(subagents)) = proj.get_mut("subagents") {
        for subagent in subagents {
            compact_subagent_body(subagent);
        }
    }
    if let Some(Value::Array(visible)) = proj.get_mut("visibleTurnItems") {
        for row in visible {
            if let Some(item) = row.get_mut("item") {
                compact_turn_item_body(item);
            }
        }
    }
    if let Some(Value::Array(items)) = proj.get_mut("turnItems") {
        for item in items {
            compact_turn_item_body(item);
        }
    }
}

fn dedupe_projection_bodies(proj: &mut Map<String, Value>) {
    let message_texts: HashMap<String, String> = proj
        .get("messages")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|m| {
                    let id = m.get("id").and_then(Value::as_str)?;
                    let text = m.get("text").and_then(Value::as_str)?;
                    Some((id.to_owned(), text.to_owned()))
                })
                .collect()
        })
        .unwrap_or_default();
    let subagent_ids: HashSet<String> = proj
        .get("subagents")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|s| s.get("id").and_then(Value::as_str).map(ToOwned::to_owned))
                .collect()
        })
        .unwrap_or_default();

    if let Some(Value::Array(visible)) = proj.get_mut("visibleTurnItems") {
        for row in visible {
            if let Some(item) = row.get_mut("item") {
                dedupe_turn_item(item, &message_texts, &subagent_ids);
            }
        }
    }
    if let Some(Value::Array(items)) = proj.get_mut("turnItems") {
        for item in items {
            dedupe_turn_item(item, &message_texts, &subagent_ids);
        }
    }
}

fn dedupe_turn_item(
    item: &mut Value,
    message_texts: &HashMap<String, String>,
    subagent_ids: &HashSet<String>,
) {
    omit_command_output(item);
    let Some(obj) = item.as_object_mut() else {
        return;
    };
    let item_type = obj.get("type").and_then(Value::as_str).unwrap_or("");
    match item_type {
        "user_message" | "assistant_message" => {
            if let Some(msg_id) = obj.get("messageId").and_then(Value::as_str)
                && let Some(item_text) = obj.get("text").and_then(Value::as_str)
                && !item_text.is_empty()
                && message_texts.get(msg_id).map(String::as_str) == Some(item_text)
            {
                obj.insert("text".to_string(), json!(""));
                obj.insert("textOmitted".to_string(), json!(true));
            }
        }
        "subagent" => {
            if let Some(sub_id) = obj.get("subagentId").and_then(Value::as_str)
                && subagent_ids.contains(sub_id)
            {
                obj.insert("prompt".to_string(), json!(""));
                obj.insert("result".to_string(), Value::Null);
                obj.insert("progress".to_string(), Value::Null);
                obj.insert("promptOmitted".to_string(), json!(true));
                obj.insert("resultOmitted".to_string(), json!(true));
            }
        }
        _ => {}
    }
}

pub(crate) fn omit_command_output(item: &mut Value) {
    let Some(obj) = item.as_object_mut() else {
        return;
    };
    // A diff is fetched when its row is opened; a failed change keeps it to say why.
    if obj.get("type").and_then(Value::as_str) == Some("file_change") {
        let failed = obj.get("status").is_some_and(|status| status == "failed");
        obj.remove("oldStr");
        obj.remove("newStr");
        if !failed {
            obj.remove("diffStr");
        }
    }
    // A handoff's summary is the agent's to read.
    if obj.get("type").and_then(Value::as_str) == Some("handoff") {
        obj.remove("summary");
    }
    // Node's wire projection always names a subagent row's progress.
    if obj.get("type").and_then(Value::as_str) == Some("subagent") {
        obj.entry("progress").or_insert(Value::Null);
    }
    if obj.get("type").and_then(Value::as_str) == Some("command_execution") {
        let failed = crate::tool_output::command_failed(&Value::Object(obj.clone()));
        if failed {
            obj.insert("outputIndicatesFailure".to_string(), json!(true));
        }
        let output = obj.remove("output");
        if output
            .as_ref()
            .and_then(Value::as_str)
            .is_some_and(|text| !text.trim().is_empty())
        {
            obj.insert("outputOmitted".to_string(), json!(true));
        }
    }
    if obj.get("type").and_then(Value::as_str) == Some("dynamic_tool") {
        if let Some(input) = obj.get("input").and_then(crate::tool_output::summarize) {
            obj.insert("input".to_string(), input);
        }
        if let Some(output) = obj.remove("output") {
            let name = obj.get("toolName").and_then(Value::as_str);
            if let Some(compact) = crate::tool_output::compact(&output, name) {
                obj.insert("output".to_string(), compact);
            }
            if crate::tool_output::has_value(&output) {
                obj.insert("outputOmitted".to_string(), json!(true));
            }
        }
    }
}

/// A handoff as clients see it: the delivery status offers a rewind, the item
/// ids and the text stay here (`projectContextHandoffForWire`).
pub(crate) fn trim_context_handoff(handoff: &mut Value) {
    let Some(obj) = handoff.as_object_mut() else {
        return;
    };
    obj.remove("history");
    obj.remove("bodyOmitted");
    obj.insert("summaryText".to_string(), json!(""));
    if let Some(delivery) = obj.get_mut("delivery").filter(|value| value.is_object()) {
        *delivery = json!({
            "nativeThreadId": delivery["nativeThreadId"],
            "status": delivery["status"],
            "itemIds": [],
        });
    }
}

fn omit_checkpoint_files(value: &mut Value, mark_omitted: bool) {
    let Some(obj) = value.as_object_mut() else {
        return;
    };
    let Some(Value::Array(files)) = obj.get("files") else {
        return;
    };
    if files.is_empty() {
        return;
    }
    let count = files.len();
    let mut additions = 0i64;
    let mut deletions = 0i64;
    for file in files {
        additions += file.get("additions").and_then(Value::as_i64).unwrap_or(0);
        deletions += file.get("deletions").and_then(Value::as_i64).unwrap_or(0);
    }
    obj.insert("files".to_string(), json!([]));
    if !obj.contains_key("filesTotal") {
        obj.insert(
            "filesTotal".to_string(),
            json!({
                "count": count,
                "additions": additions,
                "deletions": deletions
            }),
        );
    }
    if mark_omitted {
        obj.insert("filesOmitted".to_string(), json!(true));
    }
}

fn compact_turn_item_body(item: &mut Value) {
    let Some(obj) = item.as_object_mut() else {
        return;
    };
    let item_type = obj.get("type").and_then(Value::as_str).unwrap_or("");
    match item_type {
        "checkpoint" => omit_checkpoint_files(item, true),
        "subagent" => compact_subagent_body(item),
        "reasoning" => {
            let streaming = obj
                .get("streaming")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let status = obj.get("status").and_then(Value::as_str).unwrap_or("");
            if !streaming
                && is_settled_status(status)
                && let Some(text) = obj.get("text").and_then(Value::as_str)
                && text.len() > 240
            {
                let preview: String = text.chars().take(199).collect();
                obj.insert("text".to_string(), json!(format!("{preview}…")));
                obj.insert("textOmitted".to_string(), json!(true));
            }
        }
        _ => {}
    }
}

fn compact_subagent_body(value: &mut Value) {
    let Some(obj) = value.as_object_mut() else {
        return;
    };
    let status = obj.get("status").and_then(Value::as_str).unwrap_or("");
    if !is_settled_status(status) {
        return;
    }
    let has_title = obj
        .get("title")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    let has_fallback = obj
        .get("result")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
        || obj
            .get("progress")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
    if has_title && has_fallback {
        let prompt_len = obj
            .get("prompt")
            .and_then(Value::as_str)
            .map_or(0, str::len);
        if prompt_len > 0 {
            obj.insert("prompt".to_string(), json!(""));
            obj.insert("promptOmitted".to_string(), json!(true));
        }
    }
}

fn is_settled_status(status: &str) -> bool {
    matches!(status, "completed" | "failed" | "cancelled" | "interrupted")
}

#[cfg(test)]
mod tests {
    use super::{ThreadStreamOptions, build_thread_snapshot_stream_item, event_row_to_stream_item};
    use crate::storage::EventRow;
    use serde_json::json;

    #[test]
    fn dedupes_and_compacts_thread_snapshot_with_id_table() {
        let projection = json!({
            "thread": { "id": "thr-1", "projectId": "proj-1", "updatedAt": "2026-01-01T00:00:00.000Z" },
            "runs": [],
            "attempts": [],
            "nodes": [],
            "subagents": [],
            "providerSessions": [],
            "providerThreads": [],
            "providerTurns": [],
            "runtimeRequests": [],
            "messages": [{ "id": "msg-1", "text": "Hello world" }],
            "plans": [],
            "turnItems": [{ "id": "ti-1", "threadId": "thr-1", "type": "user_message", "messageId": "msg-1", "ordinal": 1, "text": "Hello world" }],
            "checkpointScopes": [],
            "checkpoints": [],
            "contextHandoffs": [],
            "contextTransfers": [],
            "visibleTurnItems": [{
                "position": 0,
                "visibility": "local",
                "sourceThreadId": "thr-1",
                "sourceItemId": "ti-1",
                "item": { "id": "ti-1", "threadId": "thr-1", "type": "user_message", "messageId": "msg-1", "ordinal": 1, "text": "Hello world" }
            }],
            "updatedAt": "2026-01-01T00:00:00.000Z"
        });
        let options = ThreadStreamOptions {
            accept_bounded_snapshot: true,
            accept_compact_turn_items: true,
            accept_deduped_bodies: true,
            accept_compact_ids: true,
            accept_compact_item_bodies: true,
        };
        let item = build_thread_snapshot_stream_item(42, projection, &options);
        assert_eq!(item["kind"], "snapshot");
        assert_eq!(item["snapshotSequence"], 42);
        assert_eq!(item["turnItemsOmitLocalVisible"], true);
        assert_eq!(item["latestLocalTurnOrdinal"], 1);
        assert_eq!(item["projection"]["turnItems"], json!([]));
        assert_eq!(
            item["projection"]["visibleTurnItems"][0]["item"]["text"],
            ""
        );
        assert_eq!(
            item["projection"]["visibleTurnItems"][0]["item"]["textOmitted"],
            true
        );
        assert!(item["ids"].is_array());
    }

    #[test]
    fn converts_event_row_to_v2_wire_shape() {
        let row = EventRow {
            sequence: 10,
            id: "ev-10".into(),
            aggregate_kind: "thread".into(),
            stream_id: "thr-1".into(),
            event_type: "message.updated".into(),
            occurred_at: "2026-01-01T00:00:00.000Z".into(),
            command_id: Some("cmd-1".into()),
            causation_event_id: None,
            correlation_id: None,
            payload_json: r#"{"id":"msg-1","text":"hi"}"#.into(),
            metadata_json: r#"{"runId":"run-1","nodeId":"node-1"}"#.into(),
        };
        let item = event_row_to_stream_item(&row, true);
        assert_eq!(
            item,
            Some(json!({
                "kind": "event",
                "sequence": 10,
                "event": {
                    "id": "ev-10",
                    "threadId": "thr-1",
                    "type": "message.updated",
                    "occurredAt": "2026-01-01T00:00:00.000Z",
                    "payload": { "id": "msg-1", "text": "hi" },
                    "runId": "run-1",
                    "nodeId": "node-1"
                }
            }))
        );
    }
}
