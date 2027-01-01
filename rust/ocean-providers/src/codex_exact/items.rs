//! The chat rows of Codex's tool calls, image work and compaction, as
//! `CodexAdapter.ts` builds them for a root turn and for a subagent's alike.

use std::collections::HashMap;

use serde_json::{Map, Value, json};
use sha2::Digest as _;

use super::{CodexExactEmitter, DRIVER, TS, stream::Scope};
use crate::ids;

/// Turn, item, and the context size and report count when it began.
type Compacting = (String, String, Option<(u64, u64)>);

/// Work of turns that are still under way.
#[derive(Default)]
pub(super) struct ItemWork {
    /// Tool rows still running, by turn.
    running: Vec<(String, Value)>,
    /// Compactions still running: turn, item, and the context size when it began.
    compacting: Vec<Compacting>,
    /// The latest context size of each native thread, and how many were reported.
    used: HashMap<String, (u64, u64)>,
    images: HashMap<String, ImageTurn>,
}

#[derive(Default)]
struct ImageTurn {
    running: Vec<Value>,
    saved: Vec<String>,
    /// The final answer shown so far: its item id and text.
    answer: Option<(String, String)>,
    pending: bool,
}

/// The item types that get a row or a place here.
pub(super) fn handles(item_type: &str) -> bool {
    is_tool(item_type) || matches!(item_type, "contextCompaction" | "sleep")
}

/// A subagent's rows that a root turn builds elsewhere.
pub(super) fn child_handles(item_type: &str) -> bool {
    matches!(item_type, "fileChange" | "webSearch")
}

impl CodexExactEmitter {
    pub(super) fn context_reported(&mut self, thread_id: &str, used: u64) {
        let latest = self.items.used.entry(thread_id.to_string()).or_default();
        *latest = (used, latest.1 + 1);
    }

    /// `item/started` or `item/completed` of an item `handles` accepts.
    pub(super) fn tool_item(&mut self, params: &Value, completed: bool) -> Vec<Value> {
        let item = &params["item"];
        let item_type = item["type"].as_str().unwrap_or_default();
        let item_id = item["id"].as_str().unwrap_or_default();
        let thread_id = params["threadId"].as_str().unwrap_or_default();
        let turn_id = params["turnId"].as_str().unwrap_or_default().to_string();
        if !completed {
            self.note_started(&turn_id, item_id, params["startedAtMs"].as_i64());
        }
        let Some(scope) = self.scope(&turn_id) else {
            return Vec::new();
        };
        let ordinal = self.ordinal_in(&turn_id, item_id);
        let started_at = self.started_at(&turn_id, item_id);
        if item_type == "contextCompaction" {
            return vec![self.compaction(&scope, thread_id, &turn_id, item_id, ordinal, completed)];
        }
        self.items
            .running
            .retain(|(turn, known)| *turn != turn_id || known["id"] != item_id);
        if !completed && item_type != "imageGeneration" && item["status"] == "inProgress" {
            self.items.running.push((turn_id.clone(), item.clone()));
        }
        if child_handles(item_type) {
            return plain_rows(&scope, item, ordinal, &started_at, completed);
        }
        let mut out = tool_rows(&scope, item, ordinal, &started_at, completed);
        if item_type == "imageGeneration" {
            let images = self.items.images.entry(turn_id.clone()).or_default();
            images.running.retain(|known| known["id"] != item_id);
            if !completed {
                images.running.push(item.clone());
            } else if let Some(path) = item["savedPath"].as_str()
                && !path.trim().is_empty()
                && item["status"] == "completed"
                && item["failure"].is_null()
            {
                images.saved.push(path.to_string());
            }
            out.extend(self.image_work(&turn_id, &scope));
        }
        // A subagent's tool call, as it starts, is what its parent shows it doing.
        let doing = out
            .last()
            .filter(|_| !completed)
            .filter(|row| row["turnItem"]["type"] == "dynamic_tool")
            .and_then(|row| {
                row["turnItem"]["title"]
                    .as_str()
                    .or_else(|| row["turnItem"]["toolName"].as_str())
                    .map(str::to_string)
            });
        if let Some(doing) = doing {
            out.extend(self.child_progress(thread_id, doing));
        }
        out
    }

    fn child_progress(&mut self, thread_id: &str, doing: String) -> Vec<Value> {
        let Some(child) = self.subagents.get_mut(thread_id) else {
            return Vec::new();
        };
        child.subagent_progress = Some(doing);
        let child = child.clone();
        vec![
            self.subagent_event(&child),
            self.subagent_turn_item_event(&child),
        ]
    }

    fn compaction(
        &mut self,
        scope: &Scope,
        thread_id: &str,
        turn_id: &str,
        item_id: &str,
        ordinal: u64,
        completed: bool,
    ) -> Value {
        let latest = self.items.used.get(thread_id).copied();
        let started_at = self.started_at(turn_id, item_id);
        let known = self
            .items
            .compacting
            .iter()
            .position(|(turn, item, _)| turn == turn_id && item == item_id);
        let before = known.and_then(|at| self.items.compacting.remove(at).2);
        if !completed {
            self.items
                .compacting
                .push((turn_id.to_string(), item_id.to_string(), latest));
        }
        // The size is only known when Codex reported a new one meanwhile.
        let sizes = before
            .zip(latest)
            .filter(|(before, latest)| completed && before.1 != latest.1)
            .map(|(before, latest)| (before.0, latest.0));
        let status = if completed { "completed" } else { "running" };
        compaction_row(scope, item_id, ordinal, &started_at, status, sizes)
    }

    pub(super) fn answer_completed(&mut self, turn_id: &str, item_id: &str, text: &str) {
        self.items
            .images
            .entry(turn_id.to_string())
            .or_default()
            .answer = Some((item_id.to_string(), text.to_string()));
    }

    fn image_work(&mut self, turn_id: &str, scope: &Scope) -> Option<Value> {
        let images = self.items.images.get_mut(turn_id)?;
        let pending = !images.running.is_empty() || !images.saved.is_empty();
        if images.pending == pending {
            return None;
        }
        images.pending = pending;
        Some(json!({
            "type": "background_work.updated",
            "driver": DRIVER,
            "providerTurnId": scope.provider_turn_id,
            "pending": pending,
        }))
    }

    /// What a turn that ends with `status` still has to show.
    pub(super) fn finish_items(&mut self, turn_id: &str, status: &str) -> Vec<Value> {
        let Some(scope) = self.scope(turn_id) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        while let Some(at) = self
            .items
            .compacting
            .iter()
            .position(|(turn, _, _)| turn == turn_id)
        {
            let (_, item_id, _) = self.items.compacting.remove(at);
            let ordinal = self.ordinal_in(turn_id, &item_id);
            let started_at = self.started_at(turn_id, &item_id);
            out.push(compaction_row(
                &scope,
                &item_id,
                ordinal,
                &started_at,
                status,
                None,
            ));
        }
        // A picture Codex saved is shown under the final answer.
        let saved = self
            .items
            .images
            .get_mut(turn_id)
            .map(|images| std::mem::take(&mut images.saved))
            .unwrap_or_default();
        if let Some(first) = saved.first() {
            let answer = self
                .items
                .images
                .get(turn_id)
                .and_then(|images| images.answer.clone());
            let (id, text) = answer
                .unwrap_or_else(|| (format!("generated-image-message:{first}"), String::new()));
            let shown = with_images(&text, &saved);
            if shown != text {
                out.extend(self.message_events(turn_id, &id, &shown, true, false));
            }
        }
        if status != "completed" {
            let running: Vec<Value> = self
                .items
                .images
                .get_mut(turn_id)
                .map(|images| std::mem::take(&mut images.running))
                .unwrap_or_default();
            for mut item in running {
                item["status"] = json!("cancelled");
                let item_id = item["id"].as_str().unwrap_or_default().to_string();
                let ordinal = self.ordinal_in(turn_id, &item_id);
                let started_at = self.started_at(turn_id, &item_id);
                out.extend(tool_rows(&scope, &item, ordinal, &started_at, true));
            }
            while let Some(at) = self
                .items
                .running
                .iter()
                .position(|(turn, _)| turn == turn_id)
            {
                let (_, item) = self.items.running.remove(at);
                let item_id = item["id"].as_str().unwrap_or_default().to_string();
                let ordinal = self.ordinal_in(turn_id, &item_id);
                let started_at = self.started_at(turn_id, &item_id);
                let mut rows = tool_rows(&scope, &item, ordinal, &started_at, false);
                for row in &mut rows {
                    let key = if row["type"] == "node.updated" {
                        "node"
                    } else {
                        "turnItem"
                    };
                    row[key]["status"] = json!(status);
                    row[key]["completedAt"] = json!(TS);
                }
                out.extend(rows);
            }
        }
        out.extend(self.image_work(turn_id, &scope));
        out
    }
}

/// Node's `appendGeneratedImageEmbeds`: the pictures the text does not show yet.
fn with_images(text: &str, saved: &[String]) -> String {
    let mut missing: Vec<String> = Vec::new();
    for path in saved {
        let embed = image_embed(path);
        if !text.contains(&embed) && !missing.contains(&embed) {
            missing.push(embed);
        }
    }
    if missing.is_empty() {
        return text.to_string();
    }
    let mut result = text.to_string();
    if let Some(end) = unclosed_fence(text) {
        if !result.ends_with(['\r', '\n']) {
            result.push('\n');
        }
        result.push_str(&end);
    }
    for embed in missing {
        if !result.is_empty() {
            result.push_str("\n\n");
        }
        result.push_str(&embed);
    }
    result
}

fn image_embed(path: &str) -> String {
    let drive = path.as_bytes().get(1) == Some(&b':');
    let destination = if drive {
        path.replace('\\', "/")
    } else if path.starts_with("\\\\") {
        format!("file:{}", path.replace('\\', "/"))
    } else {
        path.to_string()
    };
    let mut escaped = String::new();
    for c in destination.chars() {
        match c {
            '%' | '?' | '#' | '&' | '\\' | '\r' | '\n' => {
                escaped.push_str(&format!("%{:02X}", c as u32));
            }
            '<' | '>' => {
                escaped.push('\\');
                escaped.push(c);
            }
            _ => escaped.push(c),
        }
    }
    format!("![](<{escaped}>)")
}

/// The fence that would swallow what follows `text`, left open at its end.
fn unclosed_fence(text: &str) -> Option<String> {
    let mut open: Option<String> = None;
    for line in text.lines() {
        let trimmed = line.trim_start_matches(' ');
        if line.len() - trimmed.len() > 3 {
            continue;
        }
        let Some(mark) = trimmed.chars().next().filter(|c| *c == '`' || *c == '~') else {
            continue;
        };
        let run: String = trimmed.chars().take_while(|c| *c == mark).collect();
        if run.len() < 3 {
            continue;
        }
        match &open {
            None => open = Some(run),
            Some(fence)
                if run.starts_with(fence.as_str()) && trimmed[run.len()..].trim().is_empty() =>
            {
                open = None;
            }
            Some(_) => {}
        }
    }
    open
}

/// The item types that become a `dynamic_tool` row.
pub(super) fn is_tool(item_type: &str) -> bool {
    matches!(
        item_type,
        "mcpToolCall" | "dynamicToolCall" | "imageView" | "imageGeneration"
    )
}

fn native_ref(item_id: &str) -> Value {
    json!({ "driver": DRIVER, "nativeId": item_id, "strength": "strong" })
}

fn status_of(status: &str) -> (&'static str, &'static str, bool) {
    match status {
        "inProgress" => ("running", "running", false),
        "failed" => ("failed", "failed", true),
        "declined" => ("cancelled", "cancelled", true),
        _ => ("completed", "completed", true),
    }
}

/// The node and row of an `mcpToolCall` or `dynamicToolCall`; `extra` overrides
/// fields of the row.
fn dynamic_tool(
    place: &Scope,
    item: &Value,
    ordinal: u64,
    started_at: &str,
    node_status: Option<&str>,
    extra: Value,
) -> Vec<Value> {
    let item_id = item["id"].as_str().unwrap_or_default();
    let (node, turn_item, done) = status_of(item["status"].as_str().unwrap_or("completed"));
    let completed_at = if done { json!(TS) } else { Value::Null };
    let node_id = ids::node_from_item(DRIVER, item_id);
    let projection = project(item);
    let mut row = json!({
        "id": ids::turn_item_from_item(DRIVER, item_id),
        "threadId": place.app_thread_id,
        "runId": place.run_id,
        "nodeId": node_id,
        "providerThreadId": place.provider_thread_id,
        "providerTurnId": place.provider_turn_id,
        "nativeItemRef": native_ref(item_id),
        "parentItemId": null,
        "ordinal": ordinal,
        "title": projection.get("title").cloned().unwrap_or(Value::Null),
        "startedAt": started_at,
        "completedAt": completed_at,
        "updatedAt": TS,
        "type": "dynamic_tool",
        "status": turn_item,
    });
    if let Some(row) = row.as_object_mut() {
        row.extend(projection);
        row.extend(extra.as_object().cloned().unwrap_or_default());
    }
    vec![
        json!({
            "type": "node.updated",
            "driver": DRIVER,
            "node": {
                "id": node_id,
                "threadId": place.app_thread_id,
                "runId": place.run_id,
                "parentNodeId": place.root_node_id,
                "rootNodeId": place.root_node_id,
                "kind": "tool_call",
                "status": node_status.unwrap_or(node),
                "countsForRun": false,
                "providerThreadId": place.provider_thread_id,
                "providerTurnId": place.provider_turn_id,
                "nativeItemRef": native_ref(item_id),
                "runtimeRequestId": null,
                "checkpointScopeId": null,
                "startedAt": started_at,
                "completedAt": completed_at,
            },
        }),
        json!({ "type": "turn_item.updated", "driver": DRIVER, "turnItem": row }),
    ]
}

/// The rows of one tool item as it starts or completes.
pub(super) fn tool_rows(
    place: &Scope,
    item: &Value,
    ordinal: u64,
    started_at: &str,
    completed: bool,
) -> Vec<Value> {
    match item["type"].as_str().unwrap_or_default() {
        "mcpToolCall" | "dynamicToolCall" => {
            dynamic_tool(place, item, ordinal, started_at, None, json!({}))
        }
        // Only a finished look at an image is a row.
        "imageView" if completed => {
            let call = json!({
                "type": "dynamicToolCall",
                "id": item["id"],
                "tool": "view_image",
                "arguments": { "path": item["path"] },
                "status": "completed",
            });
            let extra = json!({ "viewedImagePath": item["path"] });
            dynamic_tool(place, &call, ordinal, started_at, None, extra)
        }
        "imageGeneration" => {
            let failed = item["status"] == "failed" || !item["failure"].is_null();
            let cancelled = completed && item["status"] == "cancelled";
            let status = match (completed, failed) {
                (false, _) => "inProgress",
                (true, true) => "failed",
                (true, false) => "completed",
            };
            let mut arguments = Map::new();
            if !item["revisedPrompt"].is_null() {
                arguments.insert("prompt".into(), item["revisedPrompt"].clone());
            }
            if !item["transparentBackground"].is_null() {
                arguments.insert(
                    "transparent_background".into(),
                    item["transparentBackground"].clone(),
                );
            }
            let call = json!({
                "type": "dynamicToolCall",
                "id": item["id"],
                "namespace": "image_gen",
                "tool": "imagegen",
                "status": status,
                "arguments": arguments,
            });
            let mut extra = json!({ "title": "Generate image" });
            if cancelled {
                extra["status"] = json!("cancelled");
            }
            if completed {
                let mut output = Map::new();
                output.insert("status".into(), item["status"].clone());
                for name in ["savedPath", "failure"] {
                    if !item[name].is_null() {
                        output.insert(name.into(), item[name].clone());
                    }
                }
                extra["output"] = Value::Object(output);
            }
            let node_status = cancelled.then_some("cancelled");
            dynamic_tool(place, &call, ordinal, started_at, node_status, extra)
        }
        _ => Vec::new(),
    }
}

/// A file change or web search, built as the root turn builds them.
fn plain_rows(
    place: &Scope,
    item: &Value,
    ordinal: u64,
    started_at: &str,
    completed: bool,
) -> Vec<Value> {
    let item_id = item["id"].as_str().unwrap_or_default();
    let status = match (completed, item["status"].as_str()) {
        (false, _) => "running",
        (true, Some("failed")) => "failed",
        (true, Some("declined" | "interrupted")) => "cancelled",
        _ => "completed",
    };
    let completed_at = if completed { json!(TS) } else { Value::Null };
    let node_id = ids::node_from_item(DRIVER, item_id);
    let mut row = json!({
        "id": ids::turn_item_from_item(DRIVER, item_id),
        "threadId": place.app_thread_id,
        "runId": place.run_id,
        "nodeId": node_id,
        "providerThreadId": place.provider_thread_id,
        "providerTurnId": place.provider_turn_id,
        "nativeItemRef": native_ref(item_id),
        "parentItemId": null,
        "ordinal": ordinal,
        "status": status,
        "title": null,
        "startedAt": started_at,
        "completedAt": completed_at,
        "updatedAt": TS,
    });
    if item["type"] == "fileChange" {
        let (file_name, diff, changes) = super::build_file_change_payload(item);
        row["type"] = json!("file_change");
        row["fileName"] = json!(file_name);
        row["diffStr"] = json!(diff);
        row["changes"] = json!(changes);
    } else {
        row["type"] = json!("web_search");
        if completed {
            let query = item["query"].as_str().filter(|query| !query.is_empty());
            row["patterns"] = json!(query.into_iter().collect::<Vec<_>>());
        }
    }
    vec![
        json!({
            "type": "node.updated",
            "driver": DRIVER,
            "node": {
                "id": node_id,
                "threadId": place.app_thread_id,
                "runId": place.run_id,
                "parentNodeId": place.root_node_id,
                "rootNodeId": place.root_node_id,
                "kind": "tool_call",
                "status": status,
                "countsForRun": false,
                "providerThreadId": place.provider_thread_id,
                "providerTurnId": place.provider_turn_id,
                "nativeItemRef": native_ref(item_id),
                "runtimeRequestId": null,
                "checkpointScopeId": null,
                "startedAt": started_at,
                "completedAt": completed_at,
            },
        }),
        json!({ "type": "turn_item.updated", "driver": DRIVER, "turnItem": row }),
    ]
}

/// The row of a context compaction, with the sizes before and after when known.
pub(super) fn compaction_row(
    place: &Scope,
    item_id: &str,
    ordinal: u64,
    started_at: &str,
    status: &str,
    sizes: Option<(u64, u64)>,
) -> Value {
    let running = status == "running";
    let title = match status {
        "running" => "Compacting context",
        "completed" => "Context compacted",
        "failed" => "Context compaction failed",
        _ => "Context compaction interrupted",
    };
    let mut row = json!({
        "id": ids::turn_item_from_item(DRIVER, item_id),
        "threadId": place.app_thread_id,
        "runId": place.run_id,
        "nodeId": place.root_node_id,
        "providerThreadId": place.provider_thread_id,
        "providerTurnId": place.provider_turn_id,
        "nativeItemRef": native_ref(item_id),
        "parentItemId": null,
        "ordinal": ordinal,
        "type": "compaction",
        "driver": DRIVER,
        "status": status,
        "title": title,
        "startedAt": started_at,
        "completedAt": if running { Value::Null } else { json!(TS) },
        "updatedAt": TS,
    });
    if let Some((before, after)) = sizes {
        row["beforeTokenCount"] = json!(before);
        row["afterTokenCount"] = json!(after);
    }
    json!({ "type": "turn_item.updated", "driver": DRIVER, "turnItem": row })
}

/// Node's `projectCodexDynamicToolItem`.
fn project(item: &Value) -> Map<String, Value> {
    let mcp = item["type"] == "mcpToolCall";
    let tool = item["tool"].as_str().unwrap_or_default();
    let tool_name = if mcp {
        format!("{}.{tool}", item["server"].as_str().unwrap_or_default())
    } else {
        match item["namespace"].as_str().map(str::trim) {
            Some(namespace) if !namespace.is_empty() => format!("{namespace}.{tool}"),
            _ => tool.to_string(),
        }
    };
    let mut row = if mcp {
        mcp_presentation(item)
    } else {
        Map::new()
    };
    let arguments = &item["arguments"];
    let presented = row.get("title").and_then(Value::as_str).map(str::to_string);
    if let Some(title) = tool_title(&tool_name, arguments, presented.as_deref()).or(presented) {
        row.insert("title".into(), json!(title));
    }
    let computer = row.get("toolSurface").is_some_and(|s| s == "computer")
        || (!row.contains_key("toolSurface") && is_computer_tool(&tool_name, arguments));
    if computer {
        row.insert("toolSurface".into(), json!("computer"));
        if !row
            .get("toolSource")
            .is_some_and(|s| s["kind"] == "computer")
        {
            row.insert(
                "toolSource".into(),
                json!({ "key": "computer-use", "name": "Computer Use", "kind": "computer" }),
            );
        }
    }
    row.insert("toolName".into(), json!(tool_name));
    row.insert("input".into(), arguments.clone());
    let app = item.get("oceanMcpApp").filter(|app| mcp && app.is_object());
    let output = if let Some(app) = app {
        // The app is given the call's result as the server sent it.
        let mut result = item["result"].clone();
        if item["status"] == "failed" {
            result["isError"] = json!(true);
        }
        Some(json!({ "oceanMcpApp": app, "result": result }))
    } else if mcp {
        mcp_output(item)
    } else {
        dynamic_output(item)
    };
    if let Some(output) = output {
        row.insert("output".into(), output);
    }
    row
}

fn is_repl(tool_name: &str) -> bool {
    matches!(tool_name, "js" | "cua_repl.js" | "node_repl.js")
}

fn is_computer_tool(tool_name: &str, input: &Value) -> bool {
    tool_name == "cua_repl.js"
        || (is_repl(tool_name)
            && input["code"].as_str().is_some_and(|code| {
                calls_sky(code) || code.contains("\"@oai/sky") || code.contains("'@oai/sky")
            }))
}

/// Node's `\bsky\s*\.`.
fn calls_sky(code: &str) -> bool {
    code.match_indices("sky").any(|(at, _)| {
        !code[..at]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
            && code[at + 3..].trim_start().starts_with('.')
    })
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn tool_title(tool_name: &str, input: &Value, retained: Option<&str>) -> Option<String> {
    if is_repl(tool_name) {
        let meaningful = non_empty(retained).filter(|title| {
            !title.eq_ignore_ascii_case("js") && !title.eq_ignore_ascii_case(tool_name)
        });
        return Some(match non_empty(input["title"].as_str()).or(meaningful) {
            Some(title) => title.to_string(),
            None if is_computer_tool(tool_name, input) => "Computer use".to_string(),
            None => "Run JavaScript".to_string(),
        });
    }
    let skill = (tool_name == "Skill")
        .then(|| non_empty(input["skill"].as_str()))
        .flatten()?;
    Some(format!("Skill: {skill}"))
}

fn mcp_output(item: &Value) -> Option<Value> {
    let result = (!item["result"].is_null()).then(|| {
        let content = &item["result"]["content"];
        let structured = &item["result"]["structuredContent"];
        let empty = structured.as_object().is_some_and(Map::is_empty)
            || structured.as_array().is_some_and(Vec::is_empty);
        let structured = (!structured.is_null() && !empty).then_some(structured);
        let pictures = content
            .as_array()
            .is_some_and(|blocks| blocks.iter().any(is_image_block));
        match structured {
            Some(structured) if pictures => {
                json!({ "content": content, "structuredContent": structured })
            }
            Some(structured) => structured.clone(),
            None => content.clone(),
        }
    });
    let result = result.filter(|result| !result.is_null());
    match item["error"]["message"].as_str() {
        None => result,
        Some(message) => Some(match result {
            Some(result) => json!({ "error": message, "result": result }),
            None => json!({ "error": message }),
        }),
    }
}

fn is_image_block(block: &Value) -> bool {
    let source = &block["source"];
    let mime = if source.is_object() {
        &source["media_type"]
    } else {
        &block["mimeType"]
    };
    block["type"] == "image"
        && (!source.is_object() || source["type"] == "base64")
        && mime.as_str().is_some_and(|mime| {
            matches!(
                mime.to_ascii_lowercase().as_str(),
                "image/gif" | "image/jpeg" | "image/png" | "image/webp"
            )
        })
}

fn dynamic_output(item: &Value) -> Option<Value> {
    if let Some(content) = item["contentItems"].as_array() {
        return Some(Value::Array(content.iter().map(inline_image).collect()));
    }
    (item["success"] == false).then(|| json!({ "success": false }))
}

/// A `data:` image becomes the image block the chat shows.
fn inline_image(content: &Value) -> Value {
    let url = (content["type"] == "inputImage")
        .then(|| content["imageUrl"].as_str())
        .flatten();
    let parsed = url.and_then(|url| {
        let (head, data) = url.split_once(";base64,")?;
        let mime = head
            .get(..5)
            .filter(|p| p.eq_ignore_ascii_case("data:"))
            .map(|_| head[5..].to_ascii_lowercase())?;
        let kind = mime.strip_prefix("image/")?;
        let named = !kind.is_empty()
            && kind
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || ".+-".contains(c));
        let encoded = !data.is_empty()
            && data
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "+/=".contains(c));
        (named && encoded).then(|| json!({ "type": "image", "mimeType": mime, "data": data }))
    });
    parsed.unwrap_or_else(|| content.clone())
}

// --- MCP presentation: Node's `CodexToolPresentation.ts` --------------------

/// Trimmed, single-spaced text of at most 160 characters.
fn label(value: &Value) -> Option<String> {
    let text = value.as_str()?;
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    (!text.is_empty() && text.encode_utf16().count() <= 160).then_some(text)
}

fn web_url(value: &Value, schemes: &[&str]) -> Option<String> {
    let text = value.as_str().filter(|text| text.len() <= 4096)?;
    let url = url::Url::parse(text).ok()?;
    let href = url.to_string();
    schemes
        .contains(&url.scheme())
        .then_some(href)
        .filter(|href| href.len() <= 4096)
}

fn logo_url(value: &Value) -> Option<String> {
    web_url(value, &["http", "https", "data"])
}

fn themed_logo(records: &[&Value]) -> Option<Value> {
    records.iter().find_map(|record| {
        let logo = logo_url(&record["logoUrl"])?;
        let dark = if record["logoUrlDark"].is_null() {
            &record["logoDarkUrl"]
        } else {
            &record["logoUrlDark"]
        };
        let mut icon = json!({ "_tag": "themed-logo", "logoUrl": logo });
        if let Some(dark) = logo_url(dark) {
            icon["logoUrlDark"] = json!(dark);
        }
        Some(icon)
    })
}

fn browser_name(value: &Value) -> Option<String> {
    let name = label(value)?;
    let lower = name.to_lowercase();
    let known = if lower.contains("chrome") || lower == "chromium" {
        "Chrome"
    } else if lower.contains("edge") {
        "Microsoft Edge"
    } else if lower.contains("firefox") {
        "Firefox"
    } else if lower.contains("safari") {
        "Safari"
    } else if lower.contains("arc") {
        "Arc"
    } else if lower == "iab" || lower.contains("in-app") {
        "Browser"
    } else {
        return Some(name);
    };
    Some(known.to_string())
}

fn browser_app(name: &str) -> Option<Value> {
    let display = match name {
        "Chrome" => "Google Chrome",
        "Microsoft Edge" | "Firefox" | "Safari" | "Arc" => name,
        _ => return None,
    };
    Some(json!({ "_tag": "display-name", "displayName": display }))
}

fn app_name(app_id: &str) -> Option<&'static str> {
    Some(match app_id.to_lowercase().as_str() {
        "com.apple.finder" => "Finder",
        "com.apple.safari" => "Safari",
        "com.google.chrome" => "Chrome",
        "com.microsoft.edgemac" => "Microsoft Edge",
        "org.mozilla.firefox" => "Firefox",
        "company.thebrowser.browser" => "Arc",
        _ => return None,
    })
}

fn native_app(app: &Value) -> Option<Value> {
    match app["kind"].as_str()? {
        "appId" => {
            let id = app["appId"].as_str()?.trim();
            let valid = !id.is_empty()
                && id.len() <= 512
                && id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
            valid.then(|| json!({ "_tag": "app-id", "appId": id }))
        }
        "displayName" => {
            let name = label(&app["displayName"])?;
            Some(json!({ "_tag": "display-name", "displayName": name }))
        }
        _ => None,
    }
}

fn app_source_key(app_id: &str) -> String {
    let key = format!("native-app:{}", app_id.to_lowercase());
    if key.len() <= 512 {
        return key;
    }
    let digest: String = sha2::Sha256::digest(key.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("{}:{digest}", &key[..512 - digest.len() - 1])
}

fn mcp_presentation(item: &Value) -> Map<String, Value> {
    let meta = &item["result"]["_meta"];
    let surface = &meta["codex/toolSurface"];
    let source = &meta["source"];
    let context = &item["appContext"];
    let logo = themed_logo(&[surface, source, context]);
    let row = if surface["kind"] == "browserUse" {
        browser_presentation(surface, &meta["browser_use"], context, logo)
    } else if surface["kind"] == "computerUse" {
        computer_presentation(surface, item, context, logo)
    } else {
        integration_presentation(item, source, context, logo)
    };
    row.as_object().cloned().unwrap_or_default()
}

fn browser_presentation(
    surface: &Value,
    browser_use: &Value,
    context: &Value,
    logo: Option<Value>,
) -> Value {
    let screenshot = &surface["screenshot"];
    let tab = surface["openTabs"]
        .as_array()
        .and_then(|tabs| {
            tabs.iter()
                .rev()
                .find(|tab| web_url(&tab["url"], &["http", "https"]).is_some())
        })
        .unwrap_or(&Value::Null);
    let page = [
        (screenshot, &screenshot["pageUrl"]),
        (browser_use, &browser_use["url"]),
        (tab, &tab["url"]),
    ]
    .into_iter()
    .find_map(|(record, url)| Some((record, web_url(url, &["http", "https"])?)));
    let name = browser_name(&context["appName"])
        .or_else(|| browser_name(&surface["browserFamily"]))
        .or_else(|| browser_name(&surface["backend"]))
        .unwrap_or_else(|| "Browser".to_string());
    let icon =
        logo.or_else(|| browser_app(&name).map(|app| json!({ "_tag": "native-app", "app": app })));
    let key = name.trim().to_lowercase();
    let mut source = json!({
        "key": format!("browser-use:{}", if key.is_empty() { "browser" } else { &key }),
        "name": name,
        "kind": if name == "Browser" { "browser" } else { "integration" },
    });
    if let Some(icon) = icon {
        source["icon"] = icon;
    }
    let mut row = json!({ "toolSurface": "browser", "toolSource": source });
    if let Some((record, url)) = page {
        let mut website = json!({ "_tag": "website", "pageUrl": url });
        let either = |first: &str, second: &str| {
            let value = if record[first].is_null() {
                &record[second]
            } else {
                &record[first]
            };
            logo_url(value)
        };
        if let Some(icon) = either("faviconUrl", "favIconUrl") {
            website["faviconUrl"] = json!(icon);
        }
        if let Some(icon) = either("faviconUrlDark", "favIconUrlDark") {
            website["faviconUrlDark"] = json!(icon);
        }
        row["toolIcon"] = website;
    }
    row
}

fn computer_presentation(
    surface: &Value,
    item: &Value,
    context: &Value,
    logo: Option<Value>,
) -> Value {
    let app = native_app(&surface["app"]);
    let arguments = &item["arguments"];
    let name = label(&context["appName"])
        .or_else(|| label(&arguments["appName"]))
        .or_else(|| label(&arguments["application"]))
        .or_else(|| label(&arguments["app"]))
        .or_else(|| label(&app.as_ref()?["displayName"]))
        .or_else(|| app_name(app.as_ref()?["appId"].as_str()?).map(str::to_string))
        .unwrap_or_else(|| "Computer Use".to_string());
    let key = match &app {
        Some(app) => match app["appId"].as_str() {
            Some(id) => app_source_key(id),
            None => format!(
                "native-app-name:{}",
                app["displayName"]
                    .as_str()
                    .unwrap_or_default()
                    .trim()
                    .to_lowercase()
            ),
        },
        None => "computer-use".to_string(),
    };
    let mut source = json!({ "key": key, "name": name, "kind": "computer" });
    if let Some(icon) = logo.or_else(|| {
        app.as_ref()
            .map(|app| json!({ "_tag": "native-app", "app": app }))
    }) {
        source["icon"] = icon;
    }
    let mut row = json!({ "toolSurface": "computer", "toolSource": source });
    if let Some(app) = app {
        row["toolIcon"] = json!({ "_tag": "native-app", "app": app });
    }
    row
}

/// Node's shared `mcpToolPresentation`, for a server that is an integration.
fn integration_presentation(
    item: &Value,
    source: &Value,
    context: &Value,
    logo: Option<Value>,
) -> Value {
    let display = &context["appName"];
    let server_value = if !context["connectorId"].is_null() {
        &context["connectorId"]
    } else if !item["server"].is_null() {
        &item["server"]
    } else {
        display
    };
    let server = label(server_value);
    let tool = label(&item["tool"]);
    let ocean = server.as_deref().is_some_and(|server| {
        matches!(
            server.to_lowercase().as_str(),
            "ocean" | "ocean-direct" | "ocean_direct"
        )
    });
    // Ocean's own tools are summarised by the clients, never titled here.
    if ocean {
        return json!({});
    }
    let spaced = |text: &str| label(&json!(text.replace(['_', '-'], " ")));
    let title = label(&context["actionName"]).or_else(|| {
        server.as_ref()?;
        spaced(tool.as_deref()?)
    });
    let mut row = Map::new();
    if let Some(title) = title {
        row.insert("title".into(), json!(title));
    }
    let Some(server) = server else {
        return Value::Object(row);
    };
    let name = label(display)
        .or_else(|| label(&source["name"]))
        .or_else(|| spaced(&server))
        .unwrap_or_else(|| server.clone());
    let themed = logo.filter(|logo| logo["_tag"] == "themed-logo");
    let pick = |key: &str| {
        themed
            .as_ref()
            .and_then(|logo| web_url(&logo[key], &["http", "https"]))
            .or_else(|| web_url(&source[key], &["http", "https"]))
    };
    let mut source_row = json!({
        "key": format!("mcp:{}", server.to_lowercase()),
        "name": name,
        "kind": "integration",
    });
    if let Some(url) = pick("logoUrl") {
        let mut icon = json!({ "_tag": "themed-logo", "logoUrl": url });
        if let Some(dark) = pick("logoUrlDark") {
            icon["logoUrlDark"] = json!(dark);
        }
        source_row["icon"] = icon.clone();
        row.insert("toolIcon".into(), icon);
    }
    row.insert("toolSource".into(), source_row);
    Value::Object(row)
}
