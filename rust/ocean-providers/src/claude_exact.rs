use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value, json};

use crate::notification::Work;
use crate::{
    capabilities::claude_provider_capabilities,
    claude_echo::{PromptGate, Routed},
    claude_wake::{BackgroundState, Launch, is_opaque_task, is_subtype},
    coalescer::{ProviderTextDeltaCoalescer, TextStream},
    host::{HostScript, HostSession, HostTurn},
    ids,
    replay::{ReplayTranscript, ReplayTranscriptEntry, ReplayTranscriptStart},
};

mod goal;
mod limits;
mod moves;
pub mod plans;
mod stall;
mod stream;

pub(crate) use stall::Stall;
mod subagent;
pub(crate) mod workflow;

use subagent::ClaudeSubagent;

const DRIVER: &str = "claudeAgent";
const TS: &str = "1970-01-01T00:00:00.002Z";
const TS_CACHE_EXPIRES_1H: &str = "1970-01-01T01:00:00.002Z";
const AUTO_MODE_UNAVAILABLE_NOTICE: &str = "Asking about each action: this project's Claude settings turn auto mode off. Switch this thread to Supervised or Auto-accept edits, or change the setting.";

fn non_neg_int(v: Option<&Value>) -> Option<i64> {
    v.and_then(|val| {
        val.as_i64()
            .or_else(|| val.as_f64().map(|f| f.round() as i64))
    })
    .filter(|n| *n >= 0)
}

fn normalize_tool_name(name: &str) -> String {
    name.chars()
        .filter(|c| !matches!(c, ' ' | '_' | '-'))
        .flat_map(char::to_lowercase)
        .collect()
}

/// `summarizeClaudeToolRequest`: what an approval shows when Claude says nothing.
fn summarize_tool_request(tool_name: &str, input: &Value) -> String {
    // 400 UTF-16 units, never half a character.
    let cut = |text: &str, limit: usize| {
        let mut units = 0;
        text.chars()
            .take_while(|c| {
                units += c.len_utf16();
                units <= limit
            })
            .collect::<String>()
    };
    let first = |keys: &[&str]| {
        keys.iter()
            .filter_map(|key| input.get(*key).and_then(Value::as_str))
            .map(str::trim)
            .find(|value| !value.is_empty())
    };
    let named = first(&["command", "cmd", "script"])
        .or_else(|| first(&["file_path", "path", "filename", "fileName"]));
    if let Some(named) = named {
        return format!("{tool_name}: {}", cut(named, 400));
    }
    let whole = input
        .as_str()
        .map_or_else(|| input.to_string(), String::from);
    if whole.encode_utf16().count() <= 400 {
        format!("{tool_name}: {whole}")
    } else {
        format!("{tool_name}: {}...", cut(&whole, 397))
    }
}

/// The reason can carry the escapes of Claude's own prompt renderer.
fn strip_terminal_escapes(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' && c != '\u{9b}' {
            out.push(c);
            continue;
        }
        let kind = if c == '\u{9b}' {
            Some('[')
        } else {
            chars.next()
        };
        match kind {
            // A control sequence ends at its first byte from @ to ~.
            Some('[') => while chars.next().is_some_and(|c| !('@'..='~').contains(&c)) {},
            // A command string ends at a bell or ESC backslash.
            Some(']') => {
                while let Some(c) = chars.next() {
                    if c == '\u{7}' || c == '\u{1b}' && chars.next_if_eq(&'\\').is_some() {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// The text of a result without a structured value.
fn tool_result_text(content: Option<&Value>) -> Value {
    match content {
        Some(Value::Array(blocks)) => Value::String(
            blocks
                .iter()
                .filter_map(|block| block["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        other => other.cloned().unwrap_or(Value::Null),
    }
}

fn classify_tool(name: &str) -> (&'static str, &'static str) {
    match normalize_tool_name(name).as_str() {
        "bash" | "powershell" => ("command_execution", "command"),
        "write" | "edit" | "multiedit" | "notebookedit" => ("file_change", "file-change"),
        "websearch" | "webfetch" => ("web_search", "command"),
        "read" | "glob" | "grep" | "ls" => ("dynamic_tool", "file-read"),
        _ => ("dynamic_tool", "command"),
    }
}

fn extract_streamed_tool_field(partial_json: &str) -> Option<Map<String, Value>> {
    let bytes = partial_json.as_bytes();
    for key in ["file_path", "path", "url", "command"] {
        let needle = format!("\"{key}\"");
        let Some(pos) = partial_json.find(&needle) else {
            continue;
        };
        let mut i = pos + needle.len();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b':' {
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'"' {
            continue;
        }
        i += 1;
        let start = i - 1;
        let mut escaped = false;
        while i < bytes.len() {
            let b = bytes[i];
            if escaped {
                escaped = false;
                i += 1;
                continue;
            }
            if b == b'\\' {
                escaped = true;
                i += 1;
                continue;
            }
            if b == b'"' {
                let raw = &partial_json[start..=i];
                if let Ok(Value::String(decoded)) = serde_json::from_str::<Value>(raw) {
                    let mut map = Map::new();
                    map.insert(key.to_string(), Value::String(decoded));
                    return Some(map);
                }
                break;
            }
            i += 1;
        }
    }
    None
}

#[derive(Clone, Default, PartialEq)]
struct ToolPresentation {
    title: Option<String>,
    tool_icon: Option<Value>,
    tool_source: Option<Value>,
}

fn mcp_presentation_from_meta_or_name(
    tool_name: &str,
    meta: Option<&Value>,
) -> Option<ToolPresentation> {
    if let Some(m) = meta.and_then(Value::as_object) {
        let title = m
            .get("display_name")
            .and_then(Value::as_str)
            .map(String::from);
        let server_name = m
            .get("server_display_name")
            .and_then(Value::as_str)
            .map(String::from);
        let icon_url = m.get("icon_url").and_then(Value::as_str).map(String::from);
        let tool_icon = icon_url.as_ref().map(|u| {
            json!({
                "_tag": "themed-logo",
                "logoUrl": u
            })
        });
        let tool_source = server_name.as_ref().map(|sn| {
            let key = format!("mcp:{}", sn.to_lowercase().replace(' ', "-"));
            let mut src = Map::new();
            src.insert("key".into(), json!(key));
            src.insert("name".into(), json!(sn));
            src.insert("kind".into(), json!("integration"));
            if let Some(ref ic) = tool_icon {
                src.insert("icon".into(), ic.clone());
            }
            Value::Object(src)
        });
        return Some(ToolPresentation {
            title,
            tool_icon,
            tool_source,
        });
    }
    let stripped = tool_name
        .strip_prefix("mcp__claude_ai_")
        .or_else(|| tool_name.strip_prefix("mcp__"))?;
    let (server, raw_tool) = stripped.split_once("__")?;
    if server.is_empty() || raw_tool.is_empty() {
        return None;
    }
    let title = raw_tool.replace('_', " ");
    let key = format!("mcp:{}", server.to_lowercase());
    Some(ToolPresentation {
        title: Some(title),
        tool_icon: None,
        tool_source: Some(json!({
            "key": key,
            "name": server,
            "kind": "integration"
        })),
    })
}

fn format_unified_create_diff(file_path: &str, content: &str) -> String {
    if content.is_empty() {
        return String::new();
    }
    let lines: Vec<&str> = content.split('\n').collect();
    let ends_with_nl = content.ends_with('\n');
    let count = if ends_with_nl {
        lines.len().saturating_sub(1)
    } else {
        lines.len()
    };
    let mut out = format!(
        "diff --git a/{file_path} b/{file_path}\nnew file mode 100644\n--- /dev/null\n+++ {file_path}\n@@ -0,0 +1,{count} @@\n"
    );
    for (idx, line) in lines.iter().enumerate() {
        if ends_with_nl && idx == lines.len() - 1 {
            break;
        }
        out.push('+');
        out.push_str(line);
        out.push('\n');
    }
    if !ends_with_nl {
        out.push_str("\\ No newline at end of file\n");
    }
    out
}

fn command_output_text(content_val: Option<&Value>, tool_use_result: Option<&Value>) -> String {
    // A refused or failed call reports a plain string.
    if let Some(text) = tool_use_result
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
    {
        return text.to_string();
    }
    if let Some(tur) = tool_use_result.and_then(Value::as_object) {
        let stdout = tur
            .get("stdout")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("");
        let stderr = tur
            .get("stderr")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("");
        let joined = if !stdout.is_empty() && !stderr.is_empty() && !stdout.ends_with('\n') {
            format!("{stdout}\n{stderr}")
        } else {
            format!("{stdout}{stderr}")
        };
        if !joined.is_empty() {
            return joined;
        }
    }
    if let Some(Value::String(s)) = content_val {
        return s.clone();
    }
    String::new()
}

fn parse_tool_usage_fields(usage: &Value) -> (i64, i64, i64, i64, bool) {
    let sample = usage
        .get("iterations")
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter()
                .rev()
                .find(|it| it.get("type").and_then(Value::as_str) == Some("message"))
        })
        .unwrap_or(usage);
    let input_raw = non_neg_int(sample.get("input_tokens")).unwrap_or(0);
    let cache_create = non_neg_int(sample.get("cache_creation_input_tokens")).unwrap_or(0);
    let cache_read = non_neg_int(sample.get("cache_read_input_tokens")).unwrap_or(0);
    let output_tok = non_neg_int(sample.get("output_tokens")).unwrap_or(0);
    let ttl_1h = usage
        .get("cache_creation")
        .and_then(|c| non_neg_int(c.get("ephemeral_1h_input_tokens")))
        .unwrap_or(0)
        > 0;
    (
        input_raw + cache_create + cache_read,
        cache_read,
        output_tok,
        cache_create,
        ttl_1h,
    )
}

#[derive(Clone)]
struct RetryState {
    item_ordinal: u64,
    attempt: i64,
    max_attempts: i64,
    retry_delay_ms: i64,
    failure: Value,
    /// Which wait this attempt started.
    notice: u64,
}

/// `fileNameFromClaudeTool` for a running call.
fn changed_file(tool_name: &str, input: &Value) -> String {
    let named = ["file_path", "notebook_path", "path", "filename", "fileName"]
        .iter()
        .find_map(|key| input.get(*key).and_then(Value::as_str))
        .filter(|name| !name.is_empty());
    match named {
        Some(name) => name.to_string(),
        None if input.as_object().is_some_and(|fields| fields.is_empty()) => "file".to_string(),
        None => format!("{tool_name} result"),
    }
}

#[derive(Clone)]
struct ActiveTool {
    tool_use_id: String,
    tool_name: String,
    ordinal: u64,
    item_type: &'static str,
    input: Value,
    presentation: Option<ToolPresentation>,
    emitted_status: &'static str,
    /// Shown from the stream, so the finished message shows it once more even
    /// when nothing changed, as Node does.
    streamed: bool,
    /// The subagent task whose child thread the call belongs to.
    owner: Option<String>,
}

#[derive(Clone)]
struct StreamToolBlock {
    native_item_id: String,
    tool_name: String,
    partial_json: String,
    scanning: bool,
}

#[derive(Clone)]
struct StreamTextBlock {
    native_item_id: String,
}

type ModelLedger = BTreeMap<String, (i64, i64)>;

fn parse_model_ledger(model_usage: Option<&Value>) -> Option<ModelLedger> {
    let obj = model_usage?.as_object()?;
    if obj.is_empty() {
        return None;
    }
    let mut map = ModelLedger::new();
    for (model, entry) in obj {
        let fields = entry.as_object()?;
        let input = non_neg_int(fields.get("inputTokens"))?;
        let output = non_neg_int(fields.get("outputTokens"))?;
        let cache_read = non_neg_int(fields.get("cacheReadInputTokens")).unwrap_or(0);
        let cache_write = non_neg_int(fields.get("cacheCreationInputTokens")).unwrap_or(0);
        map.insert(model.clone(), (input + cache_read + cache_write, output));
    }
    Some(map)
}

fn ledger_delta(prev: Option<&ModelLedger>, curr: Option<&ModelLedger>) -> Option<(i64, i64)> {
    let prev = prev?;
    let curr = curr?;
    for (model, (b_in, b_out)) in prev {
        let (a_in, a_out) = curr.get(model)?;
        if a_in < b_in || a_out < b_out {
            return None;
        }
    }
    let mut in_tok = 0i64;
    let mut out_tok = 0i64;
    for (model, (a_in, a_out)) in curr {
        let (b_in, b_out) = prev.get(model).copied().unwrap_or((0, 0));
        in_tok += a_in - b_in;
        out_tok += a_out - b_out;
    }
    Some((in_tok, out_tok))
}

/// Emits exact `ProviderAdapterEvent` wire JSON matching Node's `ClaudeAdapter.ts`
/// field-for-field.
/// A session no turn has run on yet, such as one just resumed, has no provider
/// thread or turn to name: what would publish one without an id says nothing.
fn named(mut events: Vec<Value>) -> Vec<Value> {
    events.retain(|event| {
        !["providerThread", "providerTurn", "providerSession"]
            .iter()
            .any(|record| event[*record]["id"] == "")
    });
    events
}

pub struct ClaudeExactEmitter {
    model: String,
    native_session_id: String,
    title: String,
    requested_permission_mode: String,
    announced_auto_fallback: bool,
    attachment_bytes: usize,
    /// Pages of documents the conversation carries.
    attachment_pages: u64,
    /// What the next prompt's files cost, when the host has counted them.
    reservation: Option<(u64, u64)>,
    /// Steers not yet read, by their uuid, and what their files cost.
    steer_costs: BTreeMap<String, (String, usize, u64)>,
    /// MCP app notes the conversation holds, as key to digest.
    delivered_notes: Option<Value>,
    /// What this turn's prompt and steers carried; delivered once it completes.
    offered_notes: Option<Value>,
    /// What each unread steer offered, and what was offered before it.
    steer_notes: BTreeMap<String, (Value, Option<Value>)>,
    host: HostScript,
    /// The `startTurn` the current turn runs for.
    turn: HostTurn,
    cwd: String,
    session_id: String,
    app_thread_id: String,
    provider_thread_id: String,
    root_node_id: String,
    run_id: String,
    run_attempt_id: String,
    run_ordinal: u64,
    turn_id: String,
    native_turn_id: String,
    next_item_ordinal: u64,
    /// The catalog's context window for the turn's selection.
    catalog_window: Option<i64>,
    /// Where Claude compacts, or empty when it is Claude's own default.
    auto_compact_window: String,
    emitted_open: bool,
    emitted_ready: bool,
    emitted_session_ready_this_process: bool,
    resuming_next_open: bool,
    in_turn: bool,
    last_assistant_uuid: Option<String>,
    limits: limits::Limits,
    /// Claude changed model by itself: the next turn applies the chat's.
    switched_model: bool,
    /// The id of the prompt being offered, then of the running turn's prompt.
    offered_prompt: Option<String>,
    sent_prompt: Option<String>,
    root_models: BTreeSet<String>,
    /// What the session opened with, which its record keeps.
    session_model: String,
    /// Node's `executedModel`: what the latest reply says ran the turn, which
    /// a change made while it runs can set apart from the one asked for.
    executed_model: Option<String>,
    /// Names a reported model as the catalog does.
    catalog: std::sync::Arc<crate::claude_catalog::ClaudeCatalog>,
    last_stream_message_id: Option<String>,
    stream_usage: Option<Value>,
    stream_message_id: Option<String>,
    stream_text_index: BTreeMap<String, usize>,
    stream_thinking_index: BTreeMap<String, usize>,
    stream_text_blocks: BTreeMap<usize, StreamTextBlock>,
    /// Text not yet complete, for replies and thinking.
    replies: ProviderTextDeltaCoalescer,
    thoughts: ProviderTextDeltaCoalescer,
    flushes: Vec<TextStream>,
    /// This turn's replies that opened in the stream, and those the person saw.
    streamed_replies: Vec<String>,
    shown_replies: BTreeSet<String>,
    thought_blocks: BTreeMap<usize, String>,
    /// Messages whose stream ended; a retry may replace their unconfirmed text.
    abandoned_messages: Vec<String>,
    stream_tool_blocks: BTreeMap<usize, StreamToolBlock>,
    streamed_snapshot_text_emitted: bool,
    /// Text blocks seen in snapshots, per message.
    snapshot_text_blocks: BTreeMap<String, u64>,
    last_stream_usage_ctx: Option<Value>,
    thread_context_usage: Option<Value>,
    native_head_ref: Option<Value>,
    model_ledger: Option<ModelLedger>,
    steered_segment_usage: Vec<Value>,
    steered_ledger_usage: Option<(i64, i64)>,
    pending_steers: Vec<String>,
    active_tools: BTreeMap<String, ActiveTool>,
    background: BackgroundState,
    /// The running turn replays a wake the host continued.
    in_bg_wake_turn: bool,
    /// Claude has begun a reply in the running turn.
    native_reply_started: bool,
    pending_compact: bool,
    saw_compact_lifecycle: bool,
    saw_compact_boundary: bool,
    /// The compaction item of this turn, from `compacting` until its boundary.
    compaction: Option<Value>,
    /// Attachment bytes already in the history the running compaction removes.
    compacting_bytes: Option<usize>,
    compacting_pages: u64,
    subagents: BTreeMap<String, ClaudeSubagent>,
    /// Launching tool call to subagent task.
    subagent_tool_uses: BTreeMap<String, String>,
    turn_has_subagents: bool,
    interrupting: bool,
    /// Child calls ended because their subagent stopped.
    ended_child_calls: BTreeSet<String>,
    /// Notifications already applied, so a replayed one changes nothing.
    applied_outcomes: BTreeSet<String>,
    workflow_stops: std::collections::BTreeMap<String, subagent::WorkflowStop>,
    /// Workflow members by their thread key, as last projected.
    members: std::collections::BTreeMap<String, subagent::Member>,
    /// Launching tool call to the subagent that made it.
    nested_owners: BTreeMap<String, String>,
    published_this_turn: bool,
    goal: goal::Goal,
    pending_agent_prompts: BTreeMap<String, (String, String, Option<String>)>,
    thinking_indices: BTreeMap<String, usize>,
    item_ordinals: BTreeMap<String, u64>,
    reported_context_windows: BTreeMap<String, i64>,
    last_stream_token_usage: Option<Value>,
    active_retry: Option<RetryState>,
    plans: plans::Plans,
    moves: moves::Moves,
    stalls: stall::Stalls,
    task_store: Option<plans::TaskStore>,
    process_lost: Option<Value>,
    auth_failure_msg: Option<String>,
    warnings: Vec<String>,
    instance_id: String,
    gate: PromptGate,
    /// Each unhandled result's share of the totals and whether it named a new window.
    counted: BTreeMap<String, (Option<(i64, i64)>, bool)>,
}

const CONTEXT_WINDOW_FULL: &str = "Claude stopped: the prompt exceeds the model's context window. Run /compact or start a new thread.";

/// Node's `terminalResultError`.
fn terminal_result_error(reason: &str, hint: Option<&str>) -> Option<String> {
    let message = match reason {
        "api_error" => hint.unwrap_or("Claude gave up after repeated API errors."),
        "malformed_tool_use_exhausted" => "Claude gave up after repeated malformed tool calls.",
        "budget_exhausted" => "Claude stopped: the turn's token budget was exhausted.",
        "structured_output_retry_exhausted" => {
            "Claude could not produce the requested structured output."
        }
        "tool_deferred_unavailable" => {
            "Claude could not resume a deferred tool call: the tool is no longer available."
        }
        "turn_setup_failed" => "Claude could not start the turn.",
        "blocking_limit" => hint.unwrap_or(CONTEXT_WINDOW_FULL),
        "rapid_refill_breaker" => {
            "Claude stopped: the context refilled too quickly after compaction."
        }
        "prompt_too_long" => CONTEXT_WINDOW_FULL,
        "image_error" => "Claude stopped: an image in the conversation could not be processed.",
        "model_error" => "Claude stopped: the model returned an error.",
        _ => return None,
    };
    Some(message.to_string())
}

/// The reason a result itself names for failing.
fn structured_result_error(frame: &Value, hint: Option<&str>) -> Option<String> {
    let succeeded = frame["subtype"] == "success";
    let status = frame["api_error_status"].as_i64().filter(|_| succeeded);
    if status == Some(529) {
        return Some("Claude API is overloaded (529). Try again shortly.".into());
    }
    if status == Some(429) {
        return Some("Claude API rate limit reached. Try again later.".into());
    }
    let reason = frame["terminal_reason"].as_str().unwrap_or_default();
    let api_message = frame["result"]
        .as_str()
        .filter(|result| {
            succeeded && reason == "api_error" && result.trim().starts_with("API Error:")
        })
        .map(|result| result.chars().take(500).collect::<String>());
    terminal_result_error(reason, hint.or(api_message.as_deref()))
}

/// Node's `providerFailureFromResult`.
fn result_failure(frame: &Value, structured: Option<&str>, hint: Option<&str>) -> Value {
    let succeeded = frame["subtype"] == "success";
    let status = frame["api_error_status"].as_i64().filter(|_| succeeded);
    let errors = frame["errors"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let listed = errors
        .iter()
        .filter_map(Value::as_str)
        .find(|error| !error.starts_with("[ede_diagnostic]"));
    let class = if status == Some(429) {
        "usage_limit"
    } else {
        "provider_error"
    };
    if !succeeded {
        let joined = errors
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("\n");
        let message = listed.or(structured).unwrap_or(&joined);
        let message = if message.is_empty() {
            "Claude turn failed."
        } else {
            message
        };
        return json!({
            "class": class,
            "message": message,
            "code": frame["subtype"],
            "retryable": null
        });
    }
    let message = listed
        .or(structured)
        .or(hint)
        .or_else(|| frame["result"].as_str().filter(|result| !result.is_empty()))
        .unwrap_or("Claude turn failed.");
    let code = frame["api_error_status"]
        .as_i64()
        .map(|status| format!("api_error_{status}"))
        .unwrap_or_else(|| {
            frame["terminal_reason"]
                .as_str()
                .unwrap_or("sdk_result_error")
                .to_string()
        });
    let retryable = matches!(status, Some(429 | 529)).then_some(true);
    let mut failure = json!({
        "class": class,
        "message": message,
        "code": code,
        "retryable": retryable
    });
    if status == Some(429) {
        failure["resetAt"] = Value::Null;
    }
    failure
}

impl ClaudeExactEmitter {
    /// A translator for a running session: the host pushes each turn as it starts it.
    pub(crate) fn live(session: HostSession, host: HostScript, instance_id: &str) -> Self {
        let header = ReplayTranscriptStart {
            provider: DRIVER.to_string(),
            protocol: "claude-agent-sdk.query".to_string(),
            version: String::new(),
            scenario: String::new(),
            metadata: json!({ "model": session.model }),
        };
        let transcript = ReplayTranscript {
            header,
            entries: Vec::new(),
        };
        let mut translator = Self::new(&transcript, host);
        translator.session_id = session.provider_session_id;
        translator.session_model = session.model;
        translator.app_thread_id = session.thread_id;
        translator.cwd = session.cwd;
        translator.instance_id = instance_id.to_string();
        translator
    }

    pub fn new(transcript: &ReplayTranscript, mut host: HostScript) -> Self {
        let session = host.next_session().unwrap_or_default();
        let turn = host.peek_turn().cloned().unwrap_or_default();
        let meta = &transcript.header.metadata;
        let model = meta
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("claude-sonnet-4-6")
            .to_string();
        let native_session_id = meta
            .get("nativeSessionId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        Self {
            session_model: model.clone(),
            model,
            native_session_id,
            title: format!("Replay fixture: {}", transcript.header.scenario),
            requested_permission_mode: meta
                .get("permissionMode")
                .and_then(Value::as_str)
                .unwrap_or("bypassPermissions")
                .to_string(),
            announced_auto_fallback: false,
            attachment_bytes: 0,
            attachment_pages: 0,
            reservation: None,
            steer_costs: BTreeMap::new(),
            delivered_notes: None,
            offered_notes: None,
            steer_notes: BTreeMap::new(),
            cwd: session.cwd,
            session_id: session.provider_session_id,
            app_thread_id: session.thread_id,
            provider_thread_id: turn.provider_thread_id.clone(),
            root_node_id: turn.root_node_id.clone(),
            run_id: turn.run_id.clone(),
            run_attempt_id: turn.attempt_id.clone(),
            turn,
            host,
            run_ordinal: 0,
            turn_id: String::new(),
            native_turn_id: String::new(),
            next_item_ordinal: 101,
            catalog_window: crate::claude_catalog::ClaudeCatalog::bundled()
                .context_window(&json!({ "model": session.model })),
            auto_compact_window: String::new(),
            emitted_open: false,
            emitted_ready: false,
            emitted_session_ready_this_process: false,
            resuming_next_open: false,
            in_turn: false,
            last_assistant_uuid: None,
            limits: limits::Limits::default(),
            switched_model: false,
            offered_prompt: None,
            sent_prompt: None,
            root_models: BTreeSet::new(),
            executed_model: None,
            catalog: crate::claude_catalog::ClaudeCatalog::bundled(),
            last_stream_message_id: None,
            stream_usage: None,
            stream_message_id: None,
            stream_text_index: BTreeMap::new(),
            stream_thinking_index: BTreeMap::new(),
            stream_text_blocks: BTreeMap::new(),
            replies: ProviderTextDeltaCoalescer::new(TextStream::Message.interval_ms()),
            thoughts: ProviderTextDeltaCoalescer::new(TextStream::Reasoning.interval_ms()),
            flushes: Vec::new(),
            streamed_replies: Vec::new(),
            shown_replies: BTreeSet::new(),
            thought_blocks: BTreeMap::new(),
            abandoned_messages: Vec::new(),
            stream_tool_blocks: BTreeMap::new(),
            streamed_snapshot_text_emitted: false,
            snapshot_text_blocks: BTreeMap::new(),
            last_stream_usage_ctx: None,
            thread_context_usage: None,
            native_head_ref: None,
            model_ledger: Some(ModelLedger::new()),
            steered_segment_usage: Vec::new(),
            steered_ledger_usage: None,
            pending_steers: Vec::new(),
            active_tools: BTreeMap::new(),
            background: BackgroundState::default(),
            in_bg_wake_turn: false,
            native_reply_started: false,
            pending_compact: false,
            saw_compact_lifecycle: false,
            saw_compact_boundary: false,
            compaction: None,
            compacting_bytes: None,
            compacting_pages: 0,
            subagents: BTreeMap::new(),
            subagent_tool_uses: BTreeMap::new(),
            turn_has_subagents: false,
            interrupting: false,
            ended_child_calls: BTreeSet::new(),
            applied_outcomes: BTreeSet::new(),
            workflow_stops: std::collections::BTreeMap::new(),
            members: std::collections::BTreeMap::new(),
            nested_owners: BTreeMap::new(),
            published_this_turn: false,
            goal: goal::Goal::default(),
            pending_agent_prompts: BTreeMap::new(),
            thinking_indices: BTreeMap::new(),
            item_ordinals: BTreeMap::new(),
            reported_context_windows: BTreeMap::new(),
            last_stream_token_usage: None,
            active_retry: None,
            plans: plans::Plans::default(),
            moves: moves::Moves::default(),
            stalls: stall::Stalls::default(),
            task_store: None,
            process_lost: None,
            auth_failure_msg: None,
            warnings: Vec::new(),
            instance_id: DRIVER.to_string(),
            gate: PromptGate::default(),
            counted: BTreeMap::new(),
        }
    }

    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    pub fn replay_exact(&mut self, transcript: &ReplayTranscript) -> Vec<Value> {
        let mut out = Vec::new();
        for entry in &transcript.entries {
            match entry {
                ReplayTranscriptEntry::ExpectOutbound { frame, .. } => {
                    out.extend(self.sent(frame));
                }
                ReplayTranscriptEntry::EmitInbound { label, frame } => {
                    // The host acted while the scenario held this frame back.
                    if self.host.is_gated(label) {
                        out.extend(self.settle());
                    }
                    out.extend(self.received(frame));
                }
                ReplayTranscriptEntry::RuntimeExit { .. } => {
                    out.extend(self.process_ended());
                }
                ReplayTranscriptEntry::TranscriptStart(_) | ReplayTranscriptEntry::Unknown => {}
            }
        }
        out.extend(self.settle());
        out
    }

    /// What the host is about to send: an SDK-level frame.
    pub(crate) fn sent(&mut self, frame: &Value) -> Vec<Value> {
        let mut out = self.settle();
        out.extend(self.handle_outbound(frame));
        out
    }

    /// A message from the program.
    pub(crate) fn received(&mut self, frame: &Value) -> Vec<Value> {
        self.count_result(frame);
        let mut out = Vec::new();
        if self.emitted_open && !self.emitted_session_ready_this_process {
            self.emitted_session_ready_this_process = true;
            out.push(self.session_event(None));
        }
        out.extend(self.adopt_conversation(frame));
        self.report_subagent(frame);
        if !self.in_turn {
            out.extend(self.handle_frame(frame));
            return out;
        }
        self.stalls.observe(frame);
        // The program waits on these answers, so output held for the prompt's
        // echo must show now.
        if matches!(
            frame["type"].as_str(),
            Some("permission.request" | "elicitation.request")
        ) && frame["toolName"] != "ExitPlanMode"
            && self.gate.is_holding()
        {
            for held in self.gate.release() {
                out.extend(self.handle_frame(&held));
            }
        }
        match self.gate.route(frame) {
            Routed::Now(frames) => {
                for frame in &frames {
                    out.extend(self.handle_frame(frame));
                }
            }
            Routed::Wake(frames) => {
                for frame in &frames {
                    self.background.buffer_wake(frame, false);
                }
            }
            Routed::Nothing => {}
            Routed::NeverStarted => {
                out.extend(self.abandon_turn(
                    "Claude acknowledged the message but never started a turn for it.",
                ));
            }
        }
        out
    }

    /// Totals are read from every result as it arrives, as Node's message loop
    /// does, whatever later becomes of the frame.
    fn count_result(&mut self, frame: &Value) {
        if frame["type"] != "result" {
            return;
        }
        let ledger = parse_model_ledger(frame.get("modelUsage"));
        let growth = ledger_delta(self.model_ledger.as_ref(), ledger.as_ref());
        self.model_ledger = if growth.is_none() && self.model_ledger.is_some() {
            None
        } else {
            ledger
        };
        let mut new_window = false;
        for (model, entry) in frame["modelUsage"].as_object().into_iter().flatten() {
            if let Some(window) = non_neg_int(entry.get("contextWindow")).filter(|w| *w > 0)
                && self.reported_context_windows.get(model) != Some(&window)
            {
                self.reported_context_windows.insert(model.clone(), window);
                new_window = true;
            }
        }
        if let Some(uuid) = frame["uuid"].as_str() {
            self.counted.insert(uuid.to_string(), (growth, new_window));
        }
    }

    /// What a turn still owes before the host does anything else.
    pub(crate) fn settle(&mut self) -> Vec<Value> {
        let mut out = self.settle_interrupt();
        out.extend(self.continue_requested_wake());
        out
    }

    /// The program's output ended.
    pub(crate) fn process_ended(&mut self) -> Vec<Value> {
        let mut out = Vec::new();
        // A turn cannot keep what its process never confirmed.
        for frame in self.gate.process_ended() {
            out.extend(self.handle_frame(&frame));
        }
        out.extend(self.settle());
        if self.emitted_open {
            out.push(self.session_event(Some("launch")));
        }
        self.emitted_ready = false;
        self.emitted_session_ready_this_process = false;
        self.in_turn = false;
        self.resuming_next_open = true;
        // Claude Code < 2.1.280 resets modelUsage per process.
        self.model_ledger = Some(ModelLedger::new());
        out
    }

    pub(crate) fn host_mut(&mut self) -> &mut HostScript {
        &mut self.host
    }

    /// The files of the next prompt, counted by the host.
    pub(crate) fn reserve(&mut self, bytes: u64, pages: u64) {
        self.reservation = Some((bytes, pages));
    }

    /// What attachments may still add to the conversation.
    pub(crate) fn attachment_room(&self) -> (u64, u64) {
        (
            crate::live::MAX_ATTACHMENT_BYTES.saturating_sub(self.attachment_bytes as u64),
            crate::live::MAX_ATTACHMENT_PAGES.saturating_sub(self.attachment_pages),
        )
    }

    fn count_prompt(&mut self, json_bytes: usize) -> (usize, u64) {
        let (bytes, pages) = self
            .reservation
            .take()
            .map_or((json_bytes, 0), |(bytes, pages)| (bytes as usize, pages));
        self.attachment_bytes += bytes;
        self.attachment_pages += pages;
        (bytes, pages)
    }

    /// Claude removed a steer before reading it: it stays pending, so the
    /// orchestrator sends it, files and all, as the next turn.
    fn drop_steer(&mut self, frame: &Value) -> Vec<Value> {
        let gone = matches!(
            frame["state"].as_str(),
            Some("cancelled" | "discarded" | "refused")
        );
        let uuid = frame["command_uuid"].as_str().filter(|_| gone);
        let Some((message, bytes, pages)) = uuid.and_then(|uuid| self.steer_costs.remove(uuid))
        else {
            return Vec::new();
        };
        // The follow-up turn sends the same notes again.
        if let Some((offered, before)) = uuid.and_then(|uuid| self.steer_notes.remove(uuid))
            && self.offered_notes.as_ref() == Some(&offered)
        {
            self.offered_notes = before;
        }
        self.pending_steers.retain(|pending| *pending != message);
        self.attachment_bytes = self.attachment_bytes.saturating_sub(bytes);
        self.attachment_pages = self.attachment_pages.saturating_sub(pages);
        vec![self.thread_event(None, "active", true)]
    }

    /// Notes a new turn's prompt need not carry again.
    pub(crate) fn delivered_notes(&self, stored_thread: &Value) -> Value {
        self.delivered_notes
            .clone()
            .unwrap_or_else(|| stored_thread["nativeMetadata"]["claudeDeliveredAppContext"].clone())
    }

    /// Notes a steer of the running turn need not carry again.
    pub(crate) fn offered_notes(&self) -> Value {
        let stored = &self.turn.provider_thread;
        self.offered_notes
            .clone()
            .unwrap_or_else(|| self.delivered_notes(stored))
    }

    /// The rewound history may no longer hold the turns that carried notes.
    pub(crate) fn forget_notes(&mut self) {
        self.delivered_notes = None;
        self.offered_notes = None;
        self.steer_notes.clear();
    }

    /// The root tool calls of this result frame that an MCP app may belong to,
    /// as `(tool use id, tool name)`, with the turn's app thread.
    pub(crate) fn app_calls(&self, frame: &Value) -> (String, Vec<(String, String)>) {
        let blocks =
            (frame["type"] == "user" && frame["parent_tool_use_id"].is_null() && self.in_turn)
                .then(|| frame["message"]["content"].as_array())
                .flatten();
        let calls = blocks
            .into_iter()
            .flatten()
            .filter(|block| block["type"] == "tool_result" && block["is_error"] != true)
            .filter_map(|block| block["tool_use_id"].as_str())
            .filter_map(|id| self.active_tools.get(id).map(|tool| (id, tool)))
            .filter(|(_, tool)| {
                tool.owner.is_none()
                    && tool.tool_name.starts_with("mcp__")
                    && !tool.tool_name.starts_with("mcp__ocean__")
            })
            .map(|(id, tool)| (id.to_string(), tool.tool_name.clone()))
            .collect();
        (self.app_thread_id.clone(), calls)
    }

    pub(crate) fn set_catalog(&mut self, catalog: crate::claude_catalog::ClaudeCatalog) {
        self.catalog = std::sync::Arc::new(catalog);
    }

    pub(crate) fn set_window(&mut self, catalog_window: Option<i64>, auto_compact_window: String) {
        self.catalog_window = catalog_window;
        self.auto_compact_window = auto_compact_window;
    }

    /// `claudeContextWindow`: the catalog's, else what Claude reported.
    fn max_tokens(&self) -> Value {
        json!(
            self.catalog_window
                .or_else(|| self.reported_context_windows.get(&self.model).copied())
        )
    }

    /// `claudeAutoCompactThreshold`.
    fn add_compact_threshold(&self, usage: &mut Map<String, Value>) {
        // Claude compacts this far short of a window below the model's.
        const RESERVE: i64 = 33_000;
        let window = self.auto_compact_window.parse::<i64>().unwrap_or(0);
        if window > 0 && usage["maxTokens"].as_i64().is_none_or(|max| window < max) {
            usage.insert("autoCompactThreshold".into(), json!(window - RESERVE));
        }
    }

    pub(crate) fn set_context_windows(&mut self, known: &BTreeMap<String, i64>) {
        self.reported_context_windows.clone_from(known);
    }

    pub(crate) fn remember_context_windows(&self, known: &mut BTreeMap<String, i64>) {
        known.extend(
            self.reported_context_windows
                .iter()
                .map(|(model, window)| (model.clone(), *window)),
        );
    }

    pub(crate) fn wake_requested(&self) -> bool {
        self.background.wake_requested
    }

    /// The program died with a turn open: the turn failed.
    pub(crate) fn abandon_turn(&mut self, message: &str) -> Vec<Value> {
        if !self.in_turn {
            return Vec::new();
        }
        self.handle_frame(&json!({
            "type": "result",
            "subtype": "error_during_execution",
            "is_error": true,
            "errors": [message],
            "session_id": self.native_session_id,
            "usage": {},
            "modelUsage": {},
        }))
    }

    /// The program ended under the turn, with the exit code if it failed.
    pub(crate) fn lose_turn(&mut self, exit_code: Option<i32>) -> Vec<Value> {
        self.process_lost = Some(match exit_code {
            Some(code) => json!({
                "class": "transport_error",
                "message": format!("Claude Code process exited with code {code}."),
                "code": "process_exited_nonzero",
                "retryable": null
            }),
            None => json!({
                "class": "transport_error",
                "message": "Provider turn failed.",
                "code": null,
                "retryable": null
            }),
        });
        let events = self.abandon_turn("the program ended");
        self.process_lost = None;
        events
    }

    pub(crate) fn in_turn(&self) -> bool {
        self.in_turn
    }

    pub(crate) fn has_background_work(&self) -> bool {
        !self.background.published.is_empty() || !self.background.buffer.is_empty()
    }

    /// True when native background work has ended and still owes a wake turn.
    pub fn owes_background_wake(&self) -> bool {
        self.background.owes_background_wake()
    }

    /// Whether this provider turn is the one running.
    pub(crate) fn runs_turn(&self, turn: &str) -> bool {
        self.in_turn && self.turn_id == turn
    }

    /// The turn that continued a wake and has had no reply from Claude.
    pub(crate) fn unanswered_wake(&self) -> Option<&str> {
        (self.in_bg_wake_turn && self.in_turn && !self.native_reply_started && !self.interrupting)
            .then_some(self.turn_id.as_str())
    }

    /// Completes such a turn: Claude can consume a subagent's result before
    /// the launching turn ends, leaving nothing to answer the continuation.
    pub(crate) fn close_unanswered_wake(&mut self, turn: &str) -> Vec<Value> {
        if self.unanswered_wake() != Some(turn) {
            return Vec::new();
        }
        self.handle_frame(&json!({ "type": "result", "subtype": "success", "is_error": false }))
    }

    pub(crate) fn set_thread(&mut self, native_session_id: &str, title: &str) {
        self.native_session_id = native_session_id.to_string();
        self.title = title.to_string();
    }

    pub(crate) fn set_model(&mut self, model: &str) {
        self.model = model.to_string();
    }

    /// A replay releases every frame up to the next thing the host sends, so this
    /// is where the host's continuation turn attaches.
    fn continue_requested_wake(&mut self) -> Vec<Value> {
        let continuation = self
            .host
            .peek_turn()
            .is_some_and(|turn| turn.created_by == "agent" && turn.creation_source == "provider");
        if self.in_turn || !self.background.wake_requested || !continuation {
            return Vec::new();
        }
        self.continue_turn()
    }

    /// A subagent's assistant frame: reply and thinking, then its tool calls.
    fn child_frame(&mut self, parent_tool_use_id: &str, frame: &Value) -> Vec<Value> {
        let Some(task_id) = self.subagent_tool_uses.get(parent_tool_use_id).cloned() else {
            return Vec::new();
        };
        let mut out = self.child_model(&task_id, frame);
        let meta = frame["tool_use_meta"].as_array();
        for block in frame["message"]["content"].as_array().into_iter().flatten() {
            if block["type"] != "tool_use" {
                continue;
            }
            let tool_id = block["id"].as_str().unwrap_or_default();
            let name = block["name"].as_str().unwrap_or_default();
            // A nested launch becomes a subagent row, never a tool call.
            if name == "Agent" {
                let field = |key: &str| block["input"][key].as_str().map(str::to_string);
                self.nested_owners
                    .insert(tool_id.to_string(), task_id.clone());
                // A nested launch with no model of its own runs on its owner's.
                let owner_model = self.subagents.get(&task_id).and_then(|a| a.model());
                self.pending_agent_prompts.insert(
                    tool_id.to_string(),
                    (
                        field("prompt").unwrap_or_default(),
                        field("description").unwrap_or_default(),
                        field("model").or(owner_model),
                    ),
                );
                continue;
            }
            let Some(agent) = self.subagents.get_mut(&task_id) else {
                continue;
            };
            agent.next_child_ordinal += 1;
            let tool = ActiveTool {
                tool_use_id: tool_id.to_string(),
                tool_name: name.to_string(),
                ordinal: agent.next_child_ordinal,
                item_type: classify_tool(name).0,
                input: block["input"].clone(),
                presentation: mcp_presentation_from_meta_or_name(
                    name,
                    meta.and_then(|list| list.iter().find(|m| m["id"] == tool_id)),
                ),
                emitted_status: "running",
                streamed: false,
                owner: Some(task_id.clone()),
            };
            let pair = self.build_tool_pair(&tool, "running", None, None, None, None, None);
            out.extend(pair);
            self.active_tools.insert(tool_id.to_string(), tool);
        }
        out.extend(self.child_assistant(&task_id, frame));
        out
    }

    fn compaction_item(&mut self, native_id: &str) -> Value {
        let ordinal = self.resolve_ordinal(native_id);
        json!({
            "id": ids::turn_item_from_item(DRIVER, native_id),
            "threadId": self.app_thread_id,
            "runId": self.run_id,
            "nodeId": self.root_node_id,
            "providerThreadId": self.provider_thread_id,
            "providerTurnId": self.turn_id,
            "nativeItemRef": { "driver": DRIVER, "nativeId": native_id, "strength": "strong" },
            "parentItemId": null,
            "ordinal": ordinal,
            "type": "compaction",
            "driver": DRIVER,
            "status": "running",
            "title": "Compacting context",
            "startedAt": TS,
            "completedAt": null,
            "updatedAt": TS,
        })
    }

    fn turn_item_event(item: &Value) -> Value {
        json!({ "type": "turn_item.updated", "driver": DRIVER, "turnItem": item })
    }

    /// A `status` frame: compaction starting, or reporting how it ended.
    fn compaction_status(&mut self, frame: &Value) -> Vec<Value> {
        let running = self
            .compaction
            .as_ref()
            .is_some_and(|item| item["status"] == "running");
        if frame["status"] == "compacting" {
            if running {
                return Vec::new();
            }
            let item = self.compaction_item(frame["uuid"].as_str().unwrap_or_default());
            let event = Self::turn_item_event(&item);
            self.compaction = Some(item);
            self.compacting_bytes = Some(self.attachment_bytes);
            self.compacting_pages = self.attachment_pages;
            return vec![event];
        }
        let reported = !frame["compact_result"].is_null()
            || (frame["status"].is_null() && frame["permissionMode"].is_null());
        if !reported || !running {
            return Vec::new();
        }
        let Some(mut item) = self.compaction.take() else {
            return Vec::new();
        };
        let (status, title) = match frame["compact_result"].as_str() {
            Some("success") => ("completed", "Context compacted"),
            Some("failed") => ("failed", "Context compaction failed"),
            _ => ("interrupted", "Context compaction stopped"),
        };
        item["status"] = json!(status);
        item["title"] = json!(title);
        item["completedAt"] = json!(TS);
        if status == "failed" && !frame["compact_error"].is_null() {
            item["summary"] = frame["compact_error"].clone();
        }
        let event = Self::turn_item_event(&item);
        if status == "completed" {
            self.compaction = Some(item);
        }
        vec![event]
    }

    fn compaction_boundary(&mut self, frame: &Value) -> Vec<Value> {
        self.saw_compact_boundary = true;
        let mut item = match self.compaction.take() {
            Some(item) => item,
            None => self.compaction_item(frame["uuid"].as_str().unwrap_or("compact-boundary")),
        };
        let metadata = &frame["compact_metadata"];
        // A preserved segment may still hold attachments, so keep counting them.
        let compacted = self
            .compacting_bytes
            .take()
            .unwrap_or(self.attachment_bytes);
        if metadata["preserved_segment"].is_null() && metadata["preserved_messages"].is_null() {
            self.attachment_bytes = self.attachment_bytes.saturating_sub(compacted);
            // Pages offered while compaction ran are not in what it removed.
            let pages = std::mem::take(&mut self.compacting_pages);
            self.attachment_pages = self.attachment_pages.saturating_sub(pages);
        }
        let mut out = vec![self.thread_event(None, "active", true)];
        let after = metadata["post_tokens"]
            .as_i64()
            .filter(|tokens| *tokens > 0);
        if let Some(after) = after {
            let mut usage = Map::new();
            usage.insert("usedTokens".into(), json!(after));
            usage.insert("maxTokens".into(), self.max_tokens());
            usage.insert("updatedAt".into(), json!(TS));
            self.add_compact_threshold(&mut usage);
            let usage = Value::Object(usage);
            let include_model = !self.root_models.is_empty();
            out.push(self.turn_event(
                "running",
                "strong",
                None,
                Some(usage),
                None,
                true,
                include_model,
                false,
            ));
        }
        item["status"] = json!("completed");
        item["title"] = json!("Context compacted");
        if item["completedAt"].is_null() {
            item["completedAt"] = json!(TS);
        }
        if !metadata["pre_tokens"].is_null() {
            item["beforeTokenCount"] = metadata["pre_tokens"].clone();
        }
        if let Some(after) = after {
            item["afterTokenCount"] = json!(after);
        }
        out.push(Self::turn_item_event(&item));
        out
    }

    fn settle_interrupt(&mut self) -> Vec<Value> {
        if !std::mem::take(&mut self.interrupting) || !self.in_turn {
            return Vec::new();
        }
        let mut out = Vec::new();
        if self.emitted_open && !self.emitted_session_ready_this_process {
            self.emitted_session_ready_this_process = true;
            out.push(self.session_event(None));
        }
        let stalled = self.stalls.failure.take();
        let status = if stalled.is_some() {
            "failed"
        } else {
            "interrupted"
        };
        out.extend(self.end_text(true));
        out.extend(self.retry_ended(status));
        let tools: Vec<ActiveTool> = self
            .active_tools
            .values()
            .filter(|tool| tool.owner.is_none())
            .cloned()
            .collect();
        self.active_tools.retain(|_, tool| tool.owner.is_some());
        for tool in tools {
            if tool.emitted_status == "running" {
                out.extend(self.build_tool_pair(
                    &tool,
                    "interrupted",
                    None,
                    None,
                    None,
                    None,
                    None,
                ));
            }
        }
        let prompt_dropped = !self.emitted_ready;
        let mut turn_usage = Map::new();
        turn_usage.insert("usageStatus".into(), json!("unavailable"));
        turn_usage.insert("usageScope".into(), json!("main_agent"));
        turn_usage.insert("hasSubagents".into(), json!(self.turn_has_subagents));
        if !self.root_models.is_empty() {
            let models: Vec<&str> = self.root_models.iter().map(String::as_str).collect();
            turn_usage.insert("models".into(), json!(models));
        }
        let native_override = self.last_assistant_uuid.clone();
        let include_model = !self.root_models.is_empty();
        out.push(self.turn_event(
            status,
            "weak",
            native_override.as_deref(),
            None,
            Some(Value::Object(turn_usage)),
            false,
            include_model,
            prompt_dropped,
        ));
        // Stopping a turn stops the background work it started.
        self.background.stop_all();
        out.push(self.publish_roster("idle"));
        let mut terminal = Map::new();
        terminal.insert("type".into(), json!("turn.terminal"));
        terminal.insert("driver".into(), json!(DRIVER));
        terminal.insert("providerThreadId".into(), json!(self.provider_thread_id));
        terminal.insert("providerTurnId".into(), json!(self.turn_id));
        terminal.insert("runOrdinal".into(), json!(self.run_ordinal));
        terminal.insert("status".into(), json!(status));
        if stalled.is_some() {
            let key = format!("terminal-failure:{}", self.turn_id);
            let retry = self.active_retry.take();
            let ordinal = retry
                .as_ref()
                .map(|retry| retry.item_ordinal)
                .unwrap_or_else(|| self.resolve_ordinal(&key));
            terminal.insert("failureItemOrdinal".into(), json!(ordinal));
            if let Some(retry) = retry {
                terminal.insert(
                    "retry".into(),
                    json!({
                        "attempt": retry.attempt,
                        "maxAttempts": retry.max_attempts,
                        "retryDelayMs": retry.retry_delay_ms
                    }),
                );
                terminal.insert("retryStartedAt".into(), json!(TS));
            }
        }
        terminal.insert("failure".into(), stalled.unwrap_or(Value::Null));
        terminal.insert("threadDisposition".into(), json!("reusable"));
        if prompt_dropped {
            terminal.insert("promptDropped".into(), json!(true));
        }
        out.push(Value::Object(terminal));
        self.in_turn = false;
        out
    }

    /// A child result for a call that is no longer open: Node opens it again,
    /// knowing only that it was a tool.
    fn start_unseen_child_call(&mut self, parent_tool_use_id: &str, tool_id: &str) -> Vec<Value> {
        let Some(task_id) = self.subagent_tool_uses.get(parent_tool_use_id).cloned() else {
            return Vec::new();
        };
        let Some(agent) = self.subagents.get_mut(&task_id) else {
            return Vec::new();
        };
        agent.next_child_ordinal += 1;
        let tool = ActiveTool {
            tool_use_id: tool_id.to_string(),
            tool_name: "tool".to_string(),
            ordinal: agent.next_child_ordinal,
            item_type: "dynamic_tool",
            input: json!({}),
            presentation: None,
            emitted_status: "running",
            streamed: false,
            owner: Some(task_id),
        };
        let pair = self.build_tool_pair(&tool, "running", None, None, None, None, None);
        self.active_tools.insert(tool_id.to_string(), tool);
        pair
    }

    /// The card and the request of one approval.
    fn approval_request(
        &mut self,
        native_id: &str,
        kind: &str,
        details: Map<String, Value>,
        supports_feedback: bool,
    ) -> Vec<Value> {
        let req_id = ids::runtime_request(DRIVER, &self.turn_id, native_id, &self.host.next_uuid());
        let req_node_id = ids::approval_node(&req_id);
        let req_item_id = ids::approval_turn_item(&req_id);
        let parent_node_id = format!("node:provider:{DRIVER}:native-item:{native_id}");
        let ord = self.resolve_ordinal(&req_id);
        let native_item = json!({ "driver": DRIVER, "nativeId": native_id, "strength": "strong" });
        let mut capability = json!({ "type": "live", "providerSessionId": self.session_id });
        if supports_feedback {
            capability["supportsFeedback"] = json!(true);
        }
        let mut item = json!({
            "id": req_item_id,
            "threadId": self.app_thread_id,
            "runId": self.run_id,
            "nodeId": req_node_id,
            "providerThreadId": self.provider_thread_id,
            "providerTurnId": self.turn_id,
            "nativeItemRef": native_item,
            "parentItemId": null,
            "ordinal": ord,
            "status": "waiting",
            "title": null,
            "startedAt": TS,
            "completedAt": null,
            "updatedAt": TS,
            "type": "approval_request",
            "requestId": req_id,
            "requestKind": kind,
        });
        if let Some(item) = item.as_object_mut() {
            item.extend(details);
        }
        vec![
            json!({
                "type": "node.updated",
                "driver": DRIVER,
                "node": {
                    "id": req_node_id,
                    "threadId": self.app_thread_id,
                    "runId": self.run_id,
                    "parentNodeId": parent_node_id,
                    "rootNodeId": self.root_node_id,
                    "kind": "approval_request",
                    "status": "waiting",
                    "countsForRun": false,
                    "providerThreadId": self.provider_thread_id,
                    "providerTurnId": self.turn_id,
                    "nativeItemRef": native_item,
                    "runtimeRequestId": req_id,
                    "checkpointScopeId": null,
                    "startedAt": TS,
                    "completedAt": null
                }
            }),
            json!({
                "type": "runtime_request.updated",
                "driver": DRIVER,
                "runtimeRequest": {
                    "id": req_id,
                    "nodeId": req_node_id,
                    "providerTurnId": self.turn_id,
                    "nativeRequestRef": native_item,
                    "kind": kind,
                    "status": "pending",
                    "responseCapability": capability,
                    "createdAt": TS,
                    "resolvedAt": null
                }
            }),
            json!({ "type": "turn_item.updated", "driver": DRIVER, "turnItem": item }),
        ]
    }

    /// The retry row of this turn, if an attempt is pending.
    fn retry_item(&mut self, status: &str) -> Option<Value> {
        let retry = self.active_retry.as_ref()?;
        let key = format!("terminal-failure:{}", self.turn_id);
        let title = match status {
            "running" => "Provider retry",
            "completed" => "Provider recovered",
            "failed" if retry.failure["class"] == "usage_limit" => "Usage limit reached",
            "failed" => "Provider error",
            _ => "Provider retry stopped",
        };
        let done = status != "running";
        Some(json!({
            "type": "turn_item.updated",
            "driver": DRIVER,
            "turnItem": {
                "id": format!(
                    "turn-item:provider:{DRIVER}:native-item:{}",
                    ids::encode(&key)
                ),
                "threadId": self.app_thread_id,
                "runId": self.run_id,
                "nodeId": self.root_node_id,
                "providerThreadId": self.provider_thread_id,
                "providerTurnId": self.turn_id,
                "nativeItemRef": null,
                "parentItemId": null,
                "ordinal": retry.item_ordinal,
                "status": status,
                "title": title,
                "startedAt": TS,
                "completedAt": if done { json!(TS) } else { Value::Null },
                "updatedAt": TS,
                "type": "error",
                "failure": retry.failure,
                "retry": {
                    "attempt": retry.attempt,
                    "maxAttempts": retry.max_attempts,
                    "retryDelayMs": retry.retry_delay_ms
                }
            }
        }))
    }

    /// Claude has no frame for a recovery; its next output proves it.
    fn retry_recovered(&mut self) -> Option<Value> {
        let row = self.retry_item("completed");
        self.active_retry = None;
        row
    }

    /// A turn that ends otherwise than failed closes its retry row with it.
    fn retry_ended(&mut self, status: &str) -> Option<Value> {
        if status == "failed" {
            return None;
        }
        let row = self.retry_item(status);
        self.active_retry = None;
        row
    }

    fn resolve_ordinal(&mut self, key: &str) -> u64 {
        if let Some(existing) = self.item_ordinals.get(key) {
            return *existing;
        }
        let ord = self.next_item_ordinal;
        self.next_item_ordinal += 1;
        self.item_ordinals.insert(key.to_string(), ord);
        ord
    }

    /// Takes the next turn the host started and adopts its ids. Returns its run ordinal.
    fn take_turn(&mut self) -> u64 {
        let turn = self.host.next_turn().unwrap_or_default();
        self.sent_prompt = self.offered_prompt.take();
        if !(turn.created_by == "agent" && turn.creation_source == "provider") {
            self.background.user_turn_started();
        }
        self.goal.turn_started(&turn.provider_thread["goal"]);
        self.run_ordinal = turn.run_ordinal;
        self.run_id = turn.run_id.clone();
        self.run_attempt_id = turn.attempt_id.clone();
        self.root_node_id = turn.root_node_id.clone();
        self.provider_thread_id = turn.provider_thread_id.clone();
        self.native_turn_id = format!("turn:{}", turn.attempt_id);
        self.turn_id = ids::provider_turn(DRIVER, &self.native_turn_id);
        // The host's stored thread is the base every publication starts from.
        if let Some(usage) = turn
            .provider_thread
            .get("contextUsage")
            .filter(|u| !u.is_null())
        {
            self.thread_context_usage = Some(usage.clone());
        }
        // The stored thread counts what earlier sessions attached.
        let attached = turn.provider_thread["nativeMetadata"]["claudeAttachmentBudget"]["bytesUsed"]
            .as_u64()
            .unwrap_or(0) as usize;
        self.attachment_bytes = self.attachment_bytes.max(attached);
        let pages = turn.provider_thread["nativeMetadata"]["claudeAttachmentBudget"]["pagesUsed"]
            .as_u64()
            .unwrap_or(0);
        self.attachment_pages = self.attachment_pages.max(pages);
        if let Some(tasks) = turn.provider_thread["pendingBackgroundTasks"].as_array() {
            self.background.adopt_stored(tasks);
        }
        if self.delivered_notes.is_none() {
            self.delivered_notes = turn.provider_thread["nativeMetadata"]
                .get("claudeDeliveredAppContext")
                .cloned();
        }
        self.offered_notes = None;
        self.turn = turn;
        self.run_ordinal
    }

    /// The host started the turn a wake asked for: replay what was buffered, the
    /// result last, as `startTurn` does.
    fn continue_turn(&mut self) -> Vec<Value> {
        self.background.wake_requested = false;
        let buffered = std::mem::take(&mut self.background.buffer);
        self.take_turn();
        self.reset_turn_state();
        self.in_bg_wake_turn = true;
        let mut out =
            vec![self.turn_event("running", "weak", None, None, None, false, false, false)];
        // The subagent wakes this continuation owed are now its run's work.
        let owed_subagent = self.background.published.iter().any(|task| {
            task["taskId"]
                .as_str()
                .is_some_and(|id| self.subagents.contains_key(id))
        });
        if owed_subagent {
            out.push(self.publish_roster("active"));
        }
        let result = |frame: &&Value| frame["type"].as_str() == Some("result");
        let last_result = buffered.iter().rev().find(result).cloned();
        for frame in buffered.iter().filter(|frame| !result(frame)) {
            out.extend(self.handle_frame(frame));
        }
        if let Some(frame) = last_result {
            out.extend(self.handle_frame(&frame));
        }
        // Node's `startTurn` publishes the thread as it returns, after whatever
        // it replayed, so a buffered result comes before this.
        out.push(self.thread_event(None, "active", true));
        out
    }

    fn reset_turn_state(&mut self) {
        self.next_item_ordinal = self.turn.provider_turn_ordinal * 100 + 1;
        self.plans.start_turn();
        self.in_turn = true;
        self.last_assistant_uuid = None;
        self.limits = limits::Limits::default();
        self.root_models.clear();
        self.executed_model = None;
        self.last_stream_message_id = None;
        self.stream_usage = None;
        self.stream_message_id = None;
        self.stream_text_index.clear();
        self.stream_thinking_index.clear();
        self.stream_text_blocks.clear();
        self.streamed_replies.clear();
        self.shown_replies.clear();
        self.thought_blocks.clear();
        self.abandoned_messages.clear();
        self.stream_tool_blocks.clear();
        self.streamed_snapshot_text_emitted = false;
        self.last_stream_token_usage = None;
        self.steered_segment_usage.clear();
        self.steered_ledger_usage = None;
        self.pending_steers.clear();
        self.native_reply_started = false;
        self.turn_has_subagents = false;
        self.published_this_turn = false;
        // A background subagent's calls outlive the turn that launched it.
        self.active_tools.retain(|_, tool| tool.owner.is_some());
        self.thinking_indices.clear();
        self.item_ordinals.clear();
        self.active_retry = None;
        self.auth_failure_msg = None;
    }

    fn publish_roster(&mut self, status: &str) -> Value {
        // A background subagent's notice reaches the agent only through the
        // continuation it asked for, so the thread still has work until then.
        let owed = if self.background.wake_requested {
            self.background
                .buffer
                .iter()
                .filter(|frame| is_subtype(frame, "task_notification"))
                .filter_map(|frame| {
                    let task_id = frame["task_id"].as_str()?;
                    let title = self.subagents.get(task_id)?.title();
                    let mut task = json!({ "taskId": task_id, "kind": "background_task" });
                    if !title.is_empty() {
                        task["description"] = json!(title);
                    }
                    Some(task)
                })
                .collect()
        } else {
            Vec::new()
        };
        let (_, owes) = self.background.publish(owed);
        self.published_this_turn = true;
        self.thread_event(Some(owes), status, true)
    }

    fn apply_roster(&mut self, frame: &Value, status: &str) -> Option<Value> {
        let tools = &self.active_tools;
        let thread_id = &self.app_thread_id;
        let subagents = &self.subagents;
        let turn = self.in_turn.then(|| self.run_attempt_id.clone());
        let changed = self
            .background
            .apply(frame, turn.as_deref(), |tool_use_id| {
                let tool = tools.get(tool_use_id)?;
                if tool.item_type != "command_execution" && tool.tool_name != "Monitor" {
                    return None;
                }
                Some(Launch {
                    command: tool.input["command"].as_str()?.to_string(),
                    item_id: ids::turn_item_from_item(DRIVER, tool_use_id),
                    // A subagent's call was made on its own thread.
                    source_thread_id: tool
                        .owner
                        .as_ref()
                        .and_then(|task_id| subagents.get(task_id))
                        .map_or_else(
                            || thread_id.clone(),
                            |agent| agent.child_thread().0.to_string(),
                        ),
                })
            });
        changed.then(|| self.publish_roster(status))
    }

    /// A background subagent's frames still belong to the turn that launched it.
    fn belongs_to_settled_turn(&self, frame: &Value) -> bool {
        if let Some(parent) = frame["parent_tool_use_id"].as_str() {
            // A subagent restarting with the next turn keeps its frames for it.
            return self.subagent_tool_uses.get(parent).is_some_and(|task_id| {
                !self.background.buffer.iter().any(|buffered| {
                    is_subtype(buffered, "task_started") && buffered["task_id"] == task_id.as_str()
                })
            });
        }
        let running = is_subtype(frame, "task_progress")
            && frame["task_id"]
                .as_str()
                .and_then(|task_id| self.subagents.get(task_id))
                .is_some_and(ClaudeSubagent::is_running);
        let own_results = frame["type"].as_str() == Some("user")
            && frame["message"]["content"]
                .as_array()
                .is_some_and(|blocks| {
                    !blocks.is_empty()
                        && blocks.iter().all(|block| {
                            block["tool_use_id"]
                                .as_str()
                                .is_some_and(|id| self.active_tools.contains_key(id))
                        })
                });
        running || own_results
    }

    /// A frame that arrives while no turn is running.
    /// Emits a `system_notice` when Claude holds or expires a cross-session message.
    fn peer_message_hold_notice(&mut self, frame: &Value, idle: bool) -> Vec<Value> {
        let state = frame["state"].as_str().unwrap_or("");
        let outcome = frame["outcome"].as_str();
        let cause = frame["cause"].as_str();
        let sender = frame["from_name"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                frame["from"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("an unnamed sender");
        let notice = if state == "dropped" && outcome == Some("expired") {
            format!("Cross-session message from {sender} expired before it was delivered.")
        } else if state == "held"
            && let Some(cause) = cause
        {
            let held =
                format!("Cross-session message from {sender} is held and has not been delivered");
            match cause {
                "mode-mismatch" => {
                    format!("{held}: the sender runs in a different permission mode.")
                }
                "no-mode-asserted" => {
                    format!("{held}: the sender did not report its permission mode.")
                }
                "explicit-setting" | "invalid-setting" => {
                    format!(
                        "{held}: Claude Code's crossSessionInbound setting holds these messages."
                    )
                }
                _ => format!("{held}."),
            }
        } else {
            return Vec::new();
        };
        let hold_id = frame["hold_id"].as_str().unwrap_or("");
        if hold_id.is_empty() || self.run_id.is_empty() {
            return Vec::new();
        }
        let native_id = format!("peer-message-hold:{hold_id}:{state}");
        let ord = self.resolve_ordinal(&native_id);
        let item_id = format!(
            "turn-item:provider:{DRIVER}:native-item:{}",
            ids::encode(&native_id)
        );
        let mut event = json!({
            "type": "turn_item.updated",
            "driver": DRIVER,
            "turnItem": {
                "id": item_id,
                "threadId": self.app_thread_id,
                "runId": self.run_id,
                "nodeId": self.root_node_id,
                "providerThreadId": self.provider_thread_id,
                "providerTurnId": self.turn_id,
                "nativeItemRef": {
                    "driver": DRIVER,
                    "nativeId": native_id,
                    "strength": "strong"
                },
                "parentItemId": null,
                "ordinal": ord,
                "type": "system_notice",
                "status": "completed",
                "title": notice,
                "message": notice,
                "startedAt": TS,
                "completedAt": TS,
                "updatedAt": TS
            }
        });
        if idle {
            event["sessionScoped"] = json!(true);
        }
        vec![event]
    }

    fn handle_idle_frame(&mut self, frame: &Value) -> Vec<Value> {
        if is_subtype(frame, "peer_message_hold") {
            return self.peer_message_hold_notice(frame, true);
        }
        if is_subtype(frame, "task_progress") && workflow::has_snapshot(frame) {
            let out = self.idle_workflow_progress(frame);
            if !out.is_empty() {
                return out;
            }
        }
        if is_subtype(frame, "task_notification") {
            let task_id = frame["task_id"].as_str().unwrap_or_default().to_string();
            // A subagent whose start is still buffered settles when it replays.
            let buffered_start = self.background.buffer.iter().find(|entry| {
                is_subtype(entry, "task_started") && entry["task_id"] == frame["task_id"]
            });
            let nested =
                buffered_start.is_some_and(|start| start["spawn_depth"].as_i64() > Some(1));
            let buffered = buffered_start.is_some();
            let subagent = !self.background.notification_owes_wake(frame)
                && !nested
                && (buffered
                    || self
                        .subagents
                        .get(&task_id)
                        .is_some_and(ClaudeSubagent::is_running));
            self.background.buffer_wake(frame, subagent || nested);
            let mut out = Vec::new();
            if subagent {
                out.push(self.publish_roster("idle"));
            }
            out.extend(self.apply_roster(frame, "idle"));
            if !buffered {
                out.extend(self.settle_notified_subagent(&task_id, frame));
            }
            return out;
        }
        let published = self.apply_roster(frame, "idle");
        self.background.buffer_wake(frame, false);
        published.into_iter().collect()
    }

    fn start_turn(&mut self, prompt_json_bytes: usize) -> Vec<Value> {
        let mut out = Vec::new();
        self.take_turn();
        self.reset_turn_state();
        self.count_prompt(prompt_json_bytes);

        if !self.emitted_open {
            out.push(self.session_event(Some("launch")));
            self.emitted_open = true;
        }
        out.push(self.turn_event("running", "weak", None, None, None, false, false, false));
        out.push(self.thread_event(None, "active", self.run_ordinal > 1));
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn build_tool_pair(
        &self,
        tool: &ActiveTool,
        status: &str,
        output_text: Option<&str>,
        output_val: Option<&Value>,
        web_results: Option<Value>,
        non_exec_kind: Option<&str>,
        file_op: Option<&str>,
    ) -> Vec<Value> {
        let node_id = format!("node:provider:{DRIVER}:native-item:{}", tool.tool_use_id);
        let item_id = format!(
            "turn-item:provider:{DRIVER}:native-item:{}",
            tool.tool_use_id
        );
        let completed_at = if status == "running" {
            Value::Null
        } else {
            json!(TS)
        };
        let child = tool
            .owner
            .as_deref()
            .and_then(|task_id| self.subagents.get(task_id))
            .map(ClaudeSubagent::child_thread);
        let thread_id = child.map_or(self.app_thread_id.as_str(), |(thread, _)| thread);
        let root_node_id = child.map_or(self.root_node_id.as_str(), |(_, root)| root);
        let in_root = |value: &str| match child {
            Some(_) => Value::Null,
            None => json!(value),
        };
        let run_id = in_root(&self.run_id);
        let provider_thread_id = in_root(&self.provider_thread_id);
        let provider_turn_id = in_root(&self.turn_id);
        let norm = normalize_tool_name(&tool.tool_name);
        let title = if matches!(norm.as_str(), "read" | "readfile") {
            tool.input
                .get("file_path")
                .or_else(|| tool.input.get("path"))
                .and_then(Value::as_str)
                .map(|p| format!("Read {p}"))
        } else {
            tool.presentation.as_ref().and_then(|p| p.title.clone())
        };
        let node = json!({
            "id": node_id,
            "threadId": thread_id,
            "runId": run_id,
            "parentNodeId": root_node_id,
            "rootNodeId": root_node_id,
            "kind": "tool_call",
            "status": status,
            "countsForRun": false,
            "providerThreadId": provider_thread_id,
            "providerTurnId": provider_turn_id,
            "nativeItemRef": {
                "driver": DRIVER,
                "nativeId": tool.tool_use_id,
                "strength": "strong"
            },
            "runtimeRequestId": null,
            "checkpointScopeId": null,
            "startedAt": TS,
            "completedAt": completed_at
        });
        let mut item = Map::new();
        if let Some(nek) = non_exec_kind {
            item.insert("toolNonExecutionKind".into(), json!(nek));
        }
        item.insert("id".into(), json!(item_id));
        item.insert("threadId".into(), json!(thread_id));
        item.insert("runId".into(), run_id.clone());
        item.insert("nodeId".into(), json!(node_id));
        item.insert("providerThreadId".into(), provider_thread_id.clone());
        item.insert("providerTurnId".into(), provider_turn_id.clone());
        item.insert(
            "nativeItemRef".into(),
            json!({
                "driver": DRIVER,
                "nativeId": tool.tool_use_id,
                "strength": "strong"
            }),
        );
        item.insert("parentItemId".into(), Value::Null);
        item.insert("ordinal".into(), json!(tool.ordinal));
        item.insert("status".into(), json!(status));
        item.insert(
            "title".into(),
            title.map(Value::String).unwrap_or(Value::Null),
        );
        item.insert("startedAt".into(), json!(TS));
        item.insert("completedAt".into(), completed_at);
        item.insert("updatedAt".into(), json!(TS));
        item.insert("type".into(), json!(tool.item_type));

        match tool.item_type {
            "command_execution" => {
                let cmd = tool
                    .input
                    .get("command")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                item.insert("input".into(), json!(cmd));
                if let Some(desc) = tool.input.get("description").and_then(Value::as_str) {
                    item.insert("description".into(), json!(desc));
                }
                if let Some(out) = output_text.filter(|s| !s.is_empty()) {
                    item.insert("output".into(), json!(out));
                }
            }
            "file_change" => {
                let fname = changed_file(&tool.tool_name, &tool.input);
                item.insert("fileName".into(), json!(fname));
                if let Some(op) = file_op {
                    item.insert("operation".into(), json!(op));
                }
                if let Some(diff) = output_text.filter(|s| !s.is_empty()) {
                    item.insert("diffStr".into(), json!(diff));
                }
            }
            "web_search" => {
                if let Some(q) = tool.input.get("query").and_then(Value::as_str) {
                    item.insert("patterns".into(), json!([q]));
                }
                if let Some(res) = web_results {
                    item.insert("results".into(), res);
                }
            }
            _ => {
                if let Some(ref pres) = tool.presentation {
                    if let Some(ref ic) = pres.tool_icon {
                        item.insert("toolIcon".into(), ic.clone());
                    }
                    if let Some(ref src) = pres.tool_source {
                        item.insert("toolSource".into(), src.clone());
                    }
                }
                item.insert("toolName".into(), json!(tool.tool_name));
                item.insert("input".into(), tool.input.clone());
                if let Some(val) = output_val {
                    item.insert("output".into(), val.clone());
                }
            }
        }
        vec![
            json!({
                "type": "node.updated",
                "driver": DRIVER,
                "node": node
            }),
            json!({
                "type": "turn_item.updated",
                "driver": DRIVER,
                "turnItem": Value::Object(item)
            }),
        ]
    }

    fn build_token_usage_obj(&self, usage: &Value, include_expires: bool) -> Map<String, Value> {
        let (total_in, cache_read, output_tok, _cc, ttl_1h) = parse_tool_usage_fields(usage);
        let mut tu = Map::new();
        tu.insert("usedTokens".into(), json!(total_in + output_tok));
        tu.insert("maxTokens".into(), self.max_tokens());
        self.add_compact_threshold(&mut tu);
        tu.insert("inputTokens".into(), json!(total_in));
        tu.insert("cachedInputTokens".into(), json!(cache_read));
        tu.insert("outputTokens".into(), json!(output_tok));
        tu.insert("reasoningOutputTokens".into(), json!(0));
        if ttl_1h {
            tu.insert("promptCacheTtlMs".into(), json!(3_600_000));
            if include_expires {
                tu.insert("promptCacheExpiresAt".into(), json!(TS_CACHE_EXPIRES_1H));
            }
        }
        tu.insert("updatedAt".into(), json!(TS));
        tu
    }

    fn handle_outbound(&mut self, frame: &Value) -> Vec<Value> {
        let ftype = frame.get("type").and_then(Value::as_str).unwrap_or("");
        match ftype {
            "query.open" => {
                if let Some(opts) = frame.get("options") {
                    if let Some(pm) = opts.get("permissionMode").and_then(Value::as_str) {
                        self.requested_permission_mode = pm.to_string();
                    }
                    if let Some(at) = opts.get("resumeSessionAt").and_then(Value::as_str) {
                        self.native_head_ref = Some(json!({
                            "driver": DRIVER,
                            "nativeId": at,
                            "strength": "weak"
                        }));
                    }
                }
                // A session that only now opens a resumed conversation is resuming too.
                let resumed = frame["options"]["resume"].is_string();
                if resumed && (self.resuming_next_open || !self.emitted_open) {
                    self.resuming_next_open = false;
                    self.emitted_open = true;
                    return vec![self.session_event(Some("resume"))];
                }
                Vec::new()
            }
            "prompt.offer" => {
                let msg = frame.get("message").unwrap_or(&Value::Null);
                let body = msg.get("message").and_then(|m| m.get("content"));
                let content = body.and_then(Value::as_str).unwrap_or("");
                let priority = msg.get("priority").and_then(Value::as_str);
                let prompt_json_bytes = body.filter(|body| body.is_array()).map_or_else(
                    || serde_json::to_string(content).map_or(content.len() + 2, |s| s.len()),
                    |blocks| blocks.to_string().len(),
                );
                if priority == Some("next") && self.in_turn {
                    self.gate.steered(msg["uuid"].as_str());
                    let (bytes, pages) = self.count_prompt(prompt_json_bytes);
                    let msg_id = self.host.next_steer().unwrap_or_default().message_id;
                    if let Some(uuid) = msg["uuid"].as_str() {
                        self.steer_costs
                            .insert(uuid.to_string(), (msg_id.clone(), bytes, pages));
                    }
                    if let Some(notes) = frame.get("appContext") {
                        let before = self.offered_notes.replace(notes.clone());
                        if let Some(uuid) = msg["uuid"].as_str() {
                            self.steer_notes
                                .insert(uuid.to_string(), (notes.clone(), before));
                        }
                    }
                    self.pending_steers.push(msg_id.clone());
                    return vec![
                        json!({
                            "type": "steer.updated",
                            "driver": DRIVER,
                            "threadId": self.app_thread_id,
                            "runId": self.run_id,
                            "messageId": msg_id,
                            "status": "pending",
                        }),
                        self.thread_event(None, "active", false),
                    ];
                }
                self.pending_compact = content.trim() == "/compact";
                self.saw_compact_lifecycle = false;
                self.saw_compact_boundary = false;
                self.compaction = None;
                self.in_bg_wake_turn = false;
                self.offered_prompt = msg["uuid"].as_str().map(str::to_string);
                let out = self.start_turn(prompt_json_bytes);
                self.offered_notes = frame.get("appContext").cloned();
                self.steer_notes.clear();
                let resumed = self.turn.resume;
                self.gate.offered(msg["uuid"].as_str(), resumed);
                out
            }
            "query.interrupt" => {
                // The turn settles once the process answers or ends; frames
                // already on their way still belong to it.
                self.interrupting = self.in_turn;
                Vec::new()
            }
            "permission.response" => Vec::new(),
            _ => Vec::new(),
        }
    }

    /// The startup steps Node shows while a new process registers its servers.
    pub(crate) fn registering_servers(&mut self, resume: bool) -> Vec<Value> {
        let phase = if resume { "resume" } else { "launch" };
        self.emitted_open = true;
        self.resuming_next_open = false;
        [phase, "mcp", phase]
            .map(|phase| self.session_event(Some(phase)))
            .to_vec()
    }

    fn session_event(&self, startup_phase: Option<&str>) -> Value {
        let mut session = Map::new();
        session.insert("id".into(), json!(self.session_id));
        session.insert("driver".into(), json!(DRIVER));
        session.insert("providerInstanceId".into(), json!(self.instance_id));
        session.insert("status".into(), json!("ready"));
        session.insert("cwd".into(), json!(self.cwd));
        session.insert("model".into(), json!(self.session_model));
        session.insert("capabilities".into(), claude_provider_capabilities());
        session.insert("createdAt".into(), json!(TS));
        session.insert("updatedAt".into(), json!(TS));
        session.insert("lastError".into(), Value::Null);
        if let Some(phase) = startup_phase {
            session.insert("startupPhase".into(), json!(phase));
        }
        json!({
            "type": "provider_session.updated",
            "driver": DRIVER,
            "providerSession": Value::Object(session),
        })
    }

    fn thread_event(
        &self,
        pending_bg: Option<bool>,
        status: &str,
        include_extra_fields: bool,
    ) -> Value {
        let mut thread = Map::new();
        thread.insert("id".into(), json!(self.provider_thread_id));
        thread.insert("driver".into(), json!(DRIVER));
        thread.insert("providerInstanceId".into(), json!(self.instance_id));
        thread.insert("providerSessionId".into(), json!(self.session_id));
        thread.insert("appThreadId".into(), json!(self.app_thread_id));
        thread.insert("ownerNodeId".into(), Value::Null);
        thread.insert(
            "nativeThreadRef".into(),
            json!({
                "driver": DRIVER,
                "nativeId": self.native_session_id,
                "strength": "strong"
            }),
        );
        thread.insert(
            "nativeConversationHeadRef".into(),
            self.native_head_ref.clone().unwrap_or(Value::Null),
        );
        thread.insert("status".into(), json!(status));
        // Node publishes the stored thread, so these stay as the host has them.
        let stored = &self.turn.provider_thread;
        let first = stored["firstRunOrdinal"]
            .as_u64()
            .unwrap_or(self.run_ordinal);
        thread.insert("firstRunOrdinal".into(), json!(first));
        thread.insert("lastRunOrdinal".into(), json!(self.run_ordinal));
        let handoffs = stored.get("handoffIds").cloned();
        thread.insert("handoffIds".into(), handoffs.unwrap_or_else(|| json!([])));
        thread.insert("forkedFrom".into(), stored["forkedFrom"].clone());
        let mut metadata = json!({
            "title": self.title,
            "claudeAttachmentBudget": {
                "bytesUsed": self.attachment_bytes,
                "pagesUsed": self.attachment_pages
            }
        });
        if let Some(notes) = &self.delivered_notes {
            metadata["claudeDeliveredAppContext"] = notes.clone();
        }
        thread.insert("nativeMetadata".into(), metadata);
        thread.insert("createdAt".into(), json!(TS));
        thread.insert("updatedAt".into(), json!(TS));
        thread.insert(
            "contextUsage".into(),
            self.thread_context_usage.clone().unwrap_or(Value::Null),
        );
        if !self.goal.value.is_null() {
            thread.insert("goal".into(), self.goal.value.clone());
        }
        if pending_bg.is_some() || include_extra_fields {
            thread.insert("goal".into(), self.goal.value.clone());
            // A roster publication carries the roster; any other one carries
            // the tasks of the host's stored thread the turn started with.
            let tasks = match pending_bg {
                Some(_) => json!(self.background.published),
                None if self.published_this_turn => json!(self.background.published),
                None => self
                    .turn
                    .provider_thread
                    .get("pendingBackgroundTasks")
                    .cloned()
                    .unwrap_or_else(|| json!([])),
            };
            thread.insert("pendingBackgroundTasks".into(), tasks);
        }
        let mut ev = Map::new();
        ev.insert("type".into(), json!("provider_thread.updated"));
        ev.insert("driver".into(), json!(DRIVER));
        ev.insert("providerThread".into(), Value::Object(thread));
        if let Some(bg) = pending_bg {
            ev.insert("pendingBackgroundWork".into(), json!(bg));
        }
        Value::Object(ev)
    }

    #[allow(clippy::too_many_arguments)]
    fn turn_event(
        &self,
        status: &str,
        strength: &str,
        native_id_override: Option<&str>,
        token_usage: Option<Value>,
        turn_token_usage: Option<Value>,
        include_thread_id: bool,
        include_model: bool,
        prompt_dropped: bool,
    ) -> Value {
        let mut turn = Map::new();
        turn.insert("id".into(), json!(self.turn_id));
        turn.insert("providerThreadId".into(), json!(self.provider_thread_id));
        turn.insert("nodeId".into(), json!(self.root_node_id));
        turn.insert("runAttemptId".into(), json!(self.run_attempt_id));
        // Before Claude replies, a running turn names its prompt, which a
        // restart looks for in the transcript. Usage updates never do.
        let native_id = match (native_id_override, &self.sent_prompt) {
            (Some(reply), _) => reply.to_string(),
            (None, Some(prompt))
                if status == "running"
                    && token_usage.is_none()
                    && self.last_assistant_uuid.is_none() =>
            {
                format!("{}:sent:{prompt}", self.native_turn_id)
            }
            _ => self.native_turn_id.clone(),
        };
        turn.insert(
            "nativeTurnRef".into(),
            json!({
                "driver": DRIVER,
                "nativeId": native_id,
                "strength": strength
            }),
        );
        turn.insert("ordinal".into(), json!(self.turn.provider_turn_ordinal));
        turn.insert("status".into(), json!(status));
        turn.insert("startedAt".into(), json!(TS));
        turn.insert(
            "completedAt".into(),
            if status == "running" {
                Value::Null
            } else {
                json!(TS)
            },
        );
        if prompt_dropped {
            turn.insert("promptDropped".into(), json!(true));
        }
        if let Some(u) = token_usage {
            turn.insert("tokenUsage".into(), u);
        }
        if include_model {
            let model = self.executed_model.as_ref().unwrap_or(&self.model);
            turn.insert("model".into(), json!(model));
        }
        if let Some(tu) = turn_token_usage {
            turn.insert("turnTokenUsage".into(), tu);
        }
        let mut ev = Map::new();
        ev.insert("type".into(), json!("provider_turn.updated"));
        ev.insert("driver".into(), json!(DRIVER));
        if include_thread_id {
            ev.insert("threadId".into(), json!(self.app_thread_id));
        }
        ev.insert("providerTurn".into(), Value::Object(turn));
        Value::Object(ev)
    }

    fn normalize_turn_usage(
        &self,
        result: &Value,
        terminal_status: &str,
        growth: Option<(i64, i64)>,
    ) -> Value {
        let subtype = result.get("subtype").and_then(Value::as_str).unwrap_or("");
        let final_usage = result.get("usage").and_then(Value::as_object);
        let sum_field = |field: &str| -> Option<i64> {
            let mut vals = Vec::new();
            if let Some(v) = final_usage.and_then(|u| non_neg_int(u.get(field))) {
                vals.push(v);
            }
            for seg in &self.steered_segment_usage {
                if let Some(v) = non_neg_int(seg.get(field)) {
                    vals.push(v);
                }
            }
            if vals.is_empty() {
                None
            } else {
                Some(vals.into_iter().sum())
            }
        };
        let uncached = sum_field("input_tokens");
        let cached = sum_field("cache_read_input_tokens");
        let cache_create = sum_field("cache_creation_input_tokens");
        let output = sum_field("output_tokens");
        let mut thinking_vals = Vec::new();
        if let Some(v) = final_usage
            .and_then(|u| u.get("output_tokens_details"))
            .and_then(|d| non_neg_int(d.get("thinking_tokens")))
        {
            thinking_vals.push(v);
        }
        for seg in &self.steered_segment_usage {
            if let Some(v) = seg
                .get("output_tokens_details")
                .and_then(|d| non_neg_int(d.get("thinking_tokens")))
            {
                thinking_vals.push(v);
            }
        }
        let thinking = (!thinking_vals.is_empty()).then(|| thinking_vals.into_iter().sum::<i64>());

        let input_tokens = uncached.map(|u| u + cached.unwrap_or(0) + cache_create.unwrap_or(0));
        let has_known =
            uncached.is_some() || cached.is_some() || cache_create.is_some() || output.is_some();
        let has_positive = uncached.unwrap_or(0)
            + cached.unwrap_or(0)
            + cache_create.unwrap_or(0)
            + output.unwrap_or(0)
            > 0;

        let mut map = Map::new();
        if !self.root_models.is_empty() {
            let models: Vec<&str> = self.root_models.iter().map(String::as_str).collect();
            map.insert("models".into(), json!(models));
        }
        map.insert("usageScope".into(), json!("main_agent"));
        map.insert("hasSubagents".into(), json!(self.turn_has_subagents));
        if result["local_command"]
            .as_str()
            .is_some_and(|command| !command.is_empty())
        {
            map.insert("localCommand".into(), json!(true));
        }

        if !has_known || (subtype != "success" && !has_positive) {
            map.insert("usageStatus".into(), json!("unavailable"));
            return Value::Object(map);
        }

        let ledger = match (self.steered_ledger_usage, growth) {
            (Some((a_in, a_out)), Some((b_in, b_out))) => Some((a_in + b_in, a_out + b_out)),
            (None, g) => g,
            (Some(_), None) => None,
        };
        if let (Some((l_in, l_out)), Some(in_tok), Some(out_tok)) = (ledger, input_tokens, output)
            && l_in >= in_tok
            && l_out >= out_tok
        {
            map.insert(
                "otherUsage".into(),
                json!({
                    "inputTokens": l_in - in_tok,
                    "outputTokens": l_out - out_tok
                }),
            );
        }
        if let Some(c) = cached {
            map.insert("cachedInputTokens".into(), json!(c));
        }
        if let Some(cc) = cache_create {
            map.insert("cacheCreationTokens".into(), json!(cc));
        }
        if let (Some(t), Some(o)) = (thinking, output) {
            map.insert("reasoningTokens".into(), json!(t.min(o)));
        }
        let is_complete = terminal_status == "completed"
            && subtype == "success"
            && final_usage
                .and_then(|u| non_neg_int(u.get("input_tokens")))
                .is_some()
            && final_usage
                .and_then(|u| non_neg_int(u.get("output_tokens")))
                .is_some()
            && input_tokens.is_some()
            && output.is_some();
        map.insert(
            "usageStatus".into(),
            json!(if is_complete { "complete" } else { "partial" }),
        );
        if let Some(i) = input_tokens {
            map.insert("inputTokens".into(), json!(i));
        }
        if let Some(o) = output {
            map.insert("outputTokens".into(), json!(o));
        }
        Value::Object(map)
    }

    fn handle_stream_event(&mut self, frame: &Value) -> Vec<Value> {
        if frame
            .get("parent_tool_use_id")
            .and_then(Value::as_str)
            .is_some()
        {
            return Vec::new();
        }
        let ev = frame.get("event").unwrap_or(&Value::Null);
        let etype = ev.get("type").and_then(Value::as_str).unwrap_or("");
        let mut out = Vec::new();
        match etype {
            "message_start" => {
                out.extend(self.retry_recovered());
                let msg = ev.get("message").unwrap_or(&Value::Null);
                let msg_id = msg.get("id").and_then(Value::as_str).unwrap_or("");
                self.stream_message_id = Some(msg_id.to_string());
                self.last_stream_message_id = Some(msg_id.to_string());
                self.stream_text_blocks.clear();
                self.stream_tool_blocks.clear();
                self.streamed_snapshot_text_emitted = false;
                let usage = msg.get("usage").cloned().unwrap_or_else(|| json!({}));
                self.stream_usage = Some(usage.clone());
                let (total_in, _, output_tok, _, _) = parse_tool_usage_fields(&usage);
                self.last_stream_usage_ctx = Some(json!({
                    "usedTokens": total_in + output_tok,
                    "maxTokens": self.max_tokens(),
                }));
                let tu = self.build_token_usage_obj(&usage, true);
                self.last_stream_token_usage = Some(Value::Object(tu.clone()));
                let include_model = !self.root_models.is_empty();
                out.push(self.turn_event(
                    "running",
                    "strong",
                    None,
                    Some(Value::Object(tu)),
                    None,
                    true,
                    include_model,
                    false,
                ));
            }
            "message_delta" => {
                if let Some(delta_usage) = ev.get("usage").and_then(Value::as_object)
                    && let Some(Value::Object(ref mut curr)) = self.stream_usage
                {
                    for (k, v) in delta_usage {
                        curr.insert(k.clone(), v.clone());
                    }
                    let merged = Value::Object(curr.clone());
                    let tu = self.build_token_usage_obj(&merged, true);
                    let (total_in, _, output_tok, _, _) = parse_tool_usage_fields(&merged);
                    self.last_stream_usage_ctx = Some(json!({
                        "usedTokens": total_in + output_tok,
                        "maxTokens": self.max_tokens(),
                    }));
                    self.last_stream_token_usage = Some(Value::Object(tu.clone()));
                    out.push(self.turn_event(
                        "running",
                        "strong",
                        None,
                        Some(Value::Object(tu)),
                        None,
                        true,
                        true,
                        false,
                    ));
                }
            }
            "content_block_start" => {
                let idx = ev.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let cb = ev.get("content_block").unwrap_or(&Value::Null);
                let cb_type = cb.get("type").and_then(Value::as_str).unwrap_or("");
                if cb_type == "thinking"
                    && let Some(msg_id) = self.stream_message_id.clone()
                {
                    let tidx = self
                        .stream_thinking_index
                        .get(&msg_id)
                        .copied()
                        .unwrap_or(0);
                    self.stream_thinking_index.insert(msg_id.clone(), tidx + 1);
                    let native_id = format!("{msg_id}:thinking:{tidx}");
                    self.resolve_ordinal(&native_id);
                    self.thought_blocks.insert(idx, native_id.clone());
                    let initial = cb.get("thinking").and_then(Value::as_str).unwrap_or("");
                    self.thought_delta(&native_id, initial);
                } else if cb_type == "text"
                    && let Some(msg_id) = self.stream_message_id.clone()
                {
                    let tidx = self.stream_text_index.get(&msg_id).copied().unwrap_or(0);
                    self.stream_text_index.insert(msg_id.clone(), tidx + 1);
                    let native_id = format!("{msg_id}:text:{tidx}");
                    self.resolve_ordinal(&native_id);
                    let initial = cb.get("text").and_then(Value::as_str).unwrap_or("");
                    self.reply_started(&native_id, initial);
                    self.stream_text_blocks.insert(
                        idx,
                        StreamTextBlock {
                            native_item_id: native_id,
                        },
                    );
                } else if matches!(cb_type, "tool_use" | "server_tool_use" | "mcp_tool_use") {
                    let tool_name = cb.get("name").and_then(Value::as_str).unwrap_or("");
                    if tool_name != "Agent" && tool_name != "TodoWrite" {
                        let tool_id = cb.get("id").and_then(Value::as_str).unwrap_or("");
                        let input = cb.get("input").cloned().unwrap_or_else(|| json!({}));
                        let (item_type, _) = classify_tool(tool_name);
                        let ord = self.resolve_ordinal(tool_id);
                        let tool = ActiveTool {
                            tool_use_id: tool_id.to_string(),
                            tool_name: tool_name.to_string(),
                            ordinal: ord,
                            item_type,
                            input,
                            presentation: mcp_presentation_from_meta_or_name(tool_name, None),
                            emitted_status: "running",
                            streamed: true,
                            owner: None,
                        };
                        out.extend(
                            self.build_tool_pair(&tool, "running", None, None, None, None, None),
                        );
                        self.active_tools.insert(tool_id.to_string(), tool);
                        self.stream_tool_blocks.insert(
                            idx,
                            StreamToolBlock {
                                native_item_id: tool_id.to_string(),
                                tool_name: tool_name.to_string(),
                                partial_json: String::new(),
                                scanning: true,
                            },
                        );
                    }
                }
            }
            "content_block_delta" => {
                let idx = ev.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let delta = ev.get("delta").unwrap_or(&Value::Null);
                let dtype = delta.get("type").and_then(Value::as_str).unwrap_or("");
                if dtype == "text_delta" {
                    let text = delta.get("text").and_then(Value::as_str).unwrap_or("");
                    if !text.trim().is_empty()
                        && let Some(message) = self.stream_message_id.clone()
                    {
                        out.extend(self.withdraw_abandoned(&message));
                    }
                    if let Some(block) = self.stream_text_blocks.get(&idx) {
                        let item = block.native_item_id.clone();
                        self.reply_delta(&item, text);
                    }
                } else if dtype == "thinking_delta" {
                    if let Some(item) = self.thought_blocks.get(&idx).cloned() {
                        let text = delta.get("thinking").and_then(Value::as_str).unwrap_or("");
                        self.thought_delta(&item, text);
                    }
                } else if dtype == "input_json_delta" {
                    let chunk = delta
                        .get("partial_json")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let mut emit_tool: Option<ActiveTool> = None;
                    if let Some(block) = self.stream_tool_blocks.get_mut(&idx)
                        && block.scanning
                    {
                        block.partial_json.push_str(chunk);
                        if chunk.contains('"')
                            && let Some(fields) = extract_streamed_tool_field(&block.partial_json)
                        {
                            block.scanning = false;
                            if let Some(tool) = self.active_tools.get_mut(&block.native_item_id)
                                && tool.streamed
                            {
                                tool.input = Value::Object(fields);
                                tool.tool_name = block.tool_name.clone();
                                emit_tool = Some(tool.clone());
                            }
                        }
                    }
                    if let Some(tool) = emit_tool {
                        out.extend(
                            self.build_tool_pair(&tool, "running", None, None, None, None, None),
                        );
                    }
                }
            }
            "content_block_stop" => {
                let idx = ev.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                self.stream_tool_blocks.remove(&idx);
                if let Some(item) = self.thought_blocks.remove(&idx) {
                    let text = self.take_thought(&item, None);
                    if !text.is_empty() {
                        out.push(self.thought_event(&item, &text, "completed"));
                    }
                }
                if let Some(block) = self.stream_text_blocks.remove(&idx) {
                    let text = self.take_reply(&block.native_item_id);
                    if !text.is_empty() {
                        out.extend(self.reply_events(&block.native_item_id, &text, "completed"));
                        self.streamed_snapshot_text_emitted = true;
                    }
                }
            }
            "message_stop" => {
                self.abandoned_messages
                    .extend(self.stream_message_id.take());
            }
            _ => {}
        }
        out
    }

    /// A backgrounded subagent that finished, for the wake that answers it.
    fn report_subagent(&mut self, frame: &Value) {
        let id = frame["task_id"].as_str().unwrap_or_default();
        if !is_subtype(frame, "task_notification") || self.in_bg_wake_turn {
            return;
        }
        let Some(subagent) = self.subagents.get(id) else {
            return;
        };
        if !self
            .background
            .published
            .iter()
            .any(|task| task["taskId"] == id)
        {
            return;
        }
        let work = Work::Subagent {
            child_thread_id: Some(subagent.child_thread().0.to_string()),
        };
        let label = Some(subagent.title().to_string());
        self.background.report(id, work, label, frame);
    }

    /// What the wake being asked for is about.
    pub(crate) fn take_wake(&mut self) -> (Option<String>, Option<Value>) {
        self.background.take_wake()
    }

    /// A limit of the plan began or stopped blocking requests.
    fn usage_limit(&mut self, frame: &Value) -> Vec<Value> {
        let info = &frame["rate_limit_info"];
        if !self.in_turn || !info.is_object() {
            return Vec::new();
        }
        let Some(notice) = self.limits.report(info) else {
            return Vec::new();
        };
        let id = format!("usage-limit:{}:{}", self.turn_id, notice.key);
        let ordinal = self.resolve_ordinal(&id);
        vec![Self::turn_item_event(&json!({
            "id": ids::turn_item_from_item(DRIVER, &id),
            "threadId": self.app_thread_id,
            "runId": self.run_id,
            "nodeId": self.root_node_id,
            "providerThreadId": self.provider_thread_id,
            "providerTurnId": self.turn_id,
            "nativeItemRef": { "driver": DRIVER, "nativeId": id, "strength": "weak" },
            "parentItemId": null,
            "ordinal": ordinal,
            "type": "system_notice",
            "status": "completed",
            "title": notice.said,
            "message": notice.said,
            "startedAt": TS,
            "completedAt": TS,
            "updatedAt": TS,
        }))]
    }

    /// Claude Code went on with another model: after a refusal, or because the
    /// organisation restricts the one asked for.
    fn model_switch(&mut self, frame: &Value) -> Option<Value> {
        let (from, to) = if frame["subtype"] == "model_refusal_fallback" {
            if frame["scope"] == "local" {
                return None;
            }
            (&frame["original_model"], &frame["fallback_model"])
        } else {
            let restriction = &frame["model_restriction"];
            (
                &restriction["requested_model"],
                &restriction["effective_model"],
            )
        };
        let slug = |id: &str| {
            let id = id.trim();
            let cut = id.len().saturating_sub(4);
            let id = match id.get(cut..) {
                Some(suffix) if suffix.eq_ignore_ascii_case("[1m]") => &id[..cut],
                _ => id,
            };
            self.catalog.slug(id)
        };
        let (from, to) = (slug(from.as_str()?), slug(to.as_str()?));
        if !self.in_turn || from.is_empty() || to.is_empty() || from == to {
            return None;
        }
        if from != slug(&self.model) {
            return None;
        }
        self.switched_model = true;
        Some(json!({
            "type": "thread_model_selection.updated",
            "driver": DRIVER,
            "threadId": self.app_thread_id,
            "instanceId": self.instance_id,
            "modelChange": { "from": from, "to": to },
            "changes": [],
        }))
    }

    /// Whether the program changed model since this was last asked.
    pub(crate) fn take_model_switch(&mut self) -> bool {
        std::mem::take(&mut self.switched_model)
    }

    /// A warning from Claude Code, such as why a hook stopped the turn.
    fn notice(&mut self, frame: &Value) -> Vec<Value> {
        let content = frame["content"].as_str().unwrap_or_default();
        // A Stop hook's own message arrives after every turn.
        let passive = frame["subtype"] == "informational"
            && frame["level"] == "notice"
            && content.starts_with("Stop says: ")
            && frame["prevent_continuation"] != true;
        let id = frame["uuid"].as_str().unwrap_or_default();
        if !self.in_turn || passive || id.is_empty() {
            return Vec::new();
        }
        let ordinal = self.resolve_ordinal(id);
        vec![Self::turn_item_event(&json!({
            "id": ids::turn_item_from_item(DRIVER, id),
            "threadId": self.app_thread_id,
            "runId": self.run_id,
            "nodeId": self.root_node_id,
            "providerThreadId": self.provider_thread_id,
            "providerTurnId": self.turn_id,
            "nativeItemRef": { "driver": DRIVER, "nativeId": id, "strength": "strong" },
            "parentItemId": null,
            "ordinal": ordinal,
            "type": "system_notice",
            "status": "completed",
            "title": content,
            "message": content,
            "startedAt": TS,
            "completedAt": TS,
            "updatedAt": TS,
        }))]
    }

    /// `/clear` gives the conversation a new id, which the next process must
    /// resume, and empties its context.
    fn adopt_conversation(&mut self, frame: &Value) -> Vec<Value> {
        if frame["type"] == "conversation_reset" && self.in_turn {
            // The discarded conversation held whatever notes were sent.
            self.delivered_notes = Some(json!({}));
            self.offered_notes = None;
            let mut usage = Map::new();
            usage.insert("usedTokens".into(), json!(0));
            usage.insert("maxTokens".into(), self.max_tokens());
            usage.insert("updatedAt".into(), json!(TS));
            self.add_compact_threshold(&mut usage);
            let usage = Value::Object(usage);
            self.thread_context_usage = Some(usage.clone());
            let include_model = !self.root_models.is_empty();
            return vec![
                self.thread_event(None, "active", true),
                self.turn_event(
                    "running",
                    "strong",
                    None,
                    Some(usage),
                    None,
                    true,
                    include_model,
                    false,
                ),
            ];
        }
        let id = frame["session_id"].as_str().unwrap_or_default();
        if !is_subtype(frame, "init") || !frame["parent_tool_use_id"].is_null() {
            return Vec::new();
        }
        if id.is_empty() || id == self.native_session_id || self.native_session_id.is_empty() {
            return Vec::new();
        }
        self.native_session_id = id.to_string();
        self.native_head_ref = None;
        vec![self.thread_event(None, "active", true)]
    }

    /// The conversation the program last said it holds.
    pub(crate) fn conversation(&self) -> &str {
        &self.native_session_id
    }

    fn handle_frame(&mut self, frame: &Value) -> Vec<Value> {
        if !self.in_turn {
            return named(self.handle_turn_frame(frame));
        }
        let row = self.stop_hook_row(frame);
        let mut out = Vec::new();
        if self.goal.observe(frame) {
            out.push(self.thread_event(None, "active", true));
        }
        if !goal::is_acknowledgement(frame) {
            out.extend(row);
            out.extend(self.handle_turn_frame(frame));
        }
        named(out)
    }

    /// The row for a Stop hook that sent Claude on, other than the goal's.
    fn stop_hook_row(&mut self, frame: &Value) -> Vec<Value> {
        let Some(feedback) = goal::stop_hook_feedback(frame) else {
            return Vec::new();
        };
        if self.goal.owns_feedback(&feedback) {
            return Vec::new();
        }
        let uuid = frame["uuid"].as_str();
        let id = uuid.map_or_else(
            || format!("stop-hook:{}:{}", self.turn_id, self.item_ordinals.len()),
            String::from,
        );
        let strength = if uuid.is_some() { "strong" } else { "weak" };
        let ordinal = self.resolve_ordinal(&id);
        vec![Self::turn_item_event(&json!({
            "id": ids::turn_item_from_item(DRIVER, &id),
            "threadId": self.app_thread_id,
            "runId": self.run_id,
            "nodeId": self.root_node_id,
            "providerThreadId": self.provider_thread_id,
            "providerTurnId": self.turn_id,
            "nativeItemRef": { "driver": DRIVER, "nativeId": id, "strength": strength },
            "parentItemId": null,
            "ordinal": ordinal,
            "type": "notification",
            "status": "completed",
            "title": "Stop hook asked Claude to continue",
            "source": { "kind": "system" },
            "outcome": "updated",
            "summary": "Stop hook asked Claude to continue",
            "detail": feedback.trim(),
            "startedAt": TS,
            "completedAt": TS,
            "updatedAt": TS,
        }))]
    }

    fn handle_turn_frame(&mut self, frame: &Value) -> Vec<Value> {
        let ftype = frame.get("type").and_then(Value::as_str).unwrap_or("");
        self.background.track_monitor_calls(frame);
        let root_reply = matches!(ftype, "user" | "assistant" | "stream_event")
            && frame["parent_tool_use_id"].is_null();
        if self.in_turn && (root_reply || is_subtype(frame, "init")) {
            self.native_reply_started = true;
        }
        if !self.in_turn && self.run_ordinal > 0 && !self.belongs_to_settled_turn(frame) {
            return self.handle_idle_frame(frame);
        }
        if is_subtype(frame, "background_tasks_changed")
            || is_subtype(frame, "task_notification")
            || (is_subtype(frame, "task_started") && is_opaque_task(frame))
        {
            let published = self.apply_roster(frame, "active");
            if is_subtype(frame, "task_notification") {
                let task_id = frame["task_id"].as_str().unwrap_or_default().to_string();
                self.background.wake_replayed(&task_id);
                if !self.subagents.contains_key(&task_id) {
                    return published.into_iter().collect();
                }
            } else {
                return published.into_iter().collect();
            }
        }
        match ftype {
            "stream_event" => self.handle_stream_event(frame),
            "system" => {
                let sub = frame.get("subtype").and_then(Value::as_str).unwrap_or("");
                if sub == "model_refusal_fallback"
                    || (sub == "informational" && frame["level"] != "info")
                {
                    let mut out: Vec<Value> = self.model_switch(frame).into_iter().collect();
                    out.extend(self.notice(frame));
                    return out;
                }
                if sub == "init" {
                    let mut out = Vec::new();
                    if !self.emitted_ready {
                        self.emitted_ready = true;
                        if let Some(m) = frame.get("model").and_then(Value::as_str) {
                            self.model = m.to_string();
                        }
                        if let Some(sid) = frame.get("session_id").and_then(Value::as_str) {
                            self.native_session_id = sid.to_string();
                        }
                        let reported_pm = frame
                            .get("permissionMode")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if self.requested_permission_mode == "auto"
                            && reported_pm != "auto"
                            && !self.announced_auto_fallback
                        {
                            self.announced_auto_fallback = true;
                            let native_id = format!("auto-mode-unavailable:{}", self.turn_id);
                            let ord = self.resolve_ordinal(&native_id);
                            let item_id = format!(
                                "turn-item:provider:{DRIVER}:native-item:{}",
                                ids::encode(&native_id)
                            );
                            out.push(json!({
                                "type": "turn_item.updated",
                                "driver": DRIVER,
                                "turnItem": {
                                    "id": item_id,
                                    "threadId": self.app_thread_id,
                                    "runId": self.run_id,
                                    "nodeId": self.root_node_id,
                                    "providerThreadId": self.provider_thread_id,
                                    "providerTurnId": self.turn_id,
                                    "nativeItemRef": {
                                        "driver": DRIVER,
                                        "nativeId": native_id,
                                        "strength": "weak"
                                    },
                                    "parentItemId": null,
                                    "ordinal": ord,
                                    "type": "system_notice",
                                    "status": "completed",
                                    "title": AUTO_MODE_UNAVAILABLE_NOTICE,
                                    "message": AUTO_MODE_UNAVAILABLE_NOTICE,
                                    "startedAt": TS,
                                    "completedAt": TS,
                                    "updatedAt": TS
                                }
                            }));
                        }
                    }
                    return out;
                }
                if sub == "task_started" {
                    let task_type = frame.get("task_type").and_then(Value::as_str).unwrap_or("");
                    if task_type == "local_agent" || task_type == workflow::TASK_TYPE {
                        return self.start_subagent(frame);
                    }
                    return Vec::new();
                }
                if sub == "task_progress" {
                    return self.subagent_progress(frame);
                }
                if sub == "status" {
                    return self.compaction_status(frame);
                }
                if sub == "peer_message_hold" {
                    return self.peer_message_hold_notice(frame, !self.in_turn);
                }
                if sub == "compact_boundary" {
                    return self.compaction_boundary(frame);
                }
                if sub == "task_notification" {
                    let task_id = frame["task_id"].as_str().unwrap_or_default();
                    return self.settle_notified_subagent(task_id, frame);
                }
                if sub == "api_retry" {
                    let attempt = frame
                        .get("attempt")
                        .and_then(Value::as_i64)
                        .unwrap_or(1)
                        .max(1);
                    let max_attempts = frame
                        .get("max_retries")
                        .and_then(Value::as_i64)
                        .unwrap_or(1)
                        .max(1);
                    let retry_delay_ms = frame
                        .get("retry_delay_ms")
                        .and_then(Value::as_i64)
                        .unwrap_or(0)
                        .max(0);
                    let err_status = frame.get("error_status").and_then(Value::as_i64);
                    let err_name = frame
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("error")
                        .replace('_', " ");
                    let key = format!("terminal-failure:{}", self.turn_id);
                    let item_ordinal = self
                        .active_retry
                        .as_ref()
                        .map(|r| r.item_ordinal)
                        .unwrap_or_else(|| self.resolve_ordinal(&key));
                    let failure_class = match err_status {
                        Some(429) => "usage_limit",
                        None => "transport_error",
                        Some(_) => "provider_error",
                    };
                    let code = match err_status {
                        Some(s) => format!("api_error_{s}"),
                        None => frame
                            .get("error")
                            .and_then(Value::as_str)
                            .unwrap_or("error")
                            .to_string(),
                    };
                    self.active_retry = Some(RetryState {
                        item_ordinal,
                        attempt,
                        max_attempts,
                        retry_delay_ms,
                        notice: self.stalls.start(),
                        failure: json!({
                            "class": failure_class,
                            "message": format!("Claude API {err_name}."),
                            "code": code,
                            "retryable": true
                        }),
                    });
                    return self.retry_item("running").into_iter().collect();
                }
                Vec::new()
            }
            "permission.request" => {
                let tool_name = frame.get("toolName").and_then(Value::as_str).unwrap_or("");
                let (_, req_kind) = classify_tool(tool_name);
                let input = frame.get("input").unwrap_or(&Value::Null);
                let opts = frame.get("options").unwrap_or(&Value::Null);
                let tool_use_id = opts.get("toolUseID").and_then(Value::as_str).unwrap_or("");
                if matches!(tool_name, "AskUserQuestion" | "ExitPlanMode") {
                    let mut out = self.ensure_tool(tool_use_id, tool_name, input);
                    out.extend(if tool_name == "AskUserQuestion" {
                        self.question_request(tool_use_id, input)
                    } else {
                        self.proposed_plan(tool_use_id, input)
                    });
                    return out;
                }
                let command = input
                    .get("command")
                    .and_then(Value::as_str)
                    .filter(|command| !command.trim().is_empty());
                let prompt = command
                    .or_else(|| opts["title"].as_str())
                    .or_else(|| opts["description"].as_str())
                    .or_else(|| opts["decisionReason"].as_str())
                    .map_or_else(|| summarize_tool_request(tool_name, input), String::from);
                let mut details = Map::new();
                details.insert("prompt".into(), json!(prompt));
                let reason = strip_terminal_escapes(opts["decisionReason"].as_str().unwrap_or(""));
                let reason = reason.trim();
                if !reason.is_empty() && reason != prompt {
                    details.insert("reason".into(), json!(reason));
                }
                // Bypass allows all it can, so whatever still asks was refused by it.
                if self.requested_permission_mode == "bypassPermissions" {
                    let why = if opts["matchedAskRule"].is_null() {
                        "provider_check"
                    } else {
                        "ask_rule"
                    };
                    details.insert("fullAccessOverride".into(), json!(why));
                }
                if opts["suppressAlwaysAllowRule"] == true {
                    details.insert(
                        "options".into(),
                        json!([
                            { "decision": "decline", "label": "Decline" },
                            { "decision": "accept", "label": "Approve" },
                        ]),
                    );
                }
                self.approval_request(tool_use_id, req_kind, details, true)
            }
            "elicitation.request" => {
                let request_id = frame["requestId"].as_str().unwrap_or_default();
                let mut details = Map::new();
                details.insert("prompt".into(), frame["message"].clone());
                for key in ["appName", "pushHooks"] {
                    if !frame[key].is_null() {
                        details.insert(key.into(), frame[key].clone());
                    }
                }
                let mut options = vec![
                    json!({ "decision": "cancel", "label": "Cancel" }),
                    json!({ "decision": "decline", "label": "Decline" }),
                ];
                if frame["sessionGrant"] == true {
                    options.push(json!({
                        "decision": "acceptForSession", "label": "Always allow this session",
                    }));
                }
                options.push(json!({ "decision": "accept", "label": "Approve" }));
                details.insert("options".into(), json!(options));
                let native_id = format!("mcp-elicitation:{request_id}");
                self.approval_request(&native_id, "mcp-elicitation", details, false)
            }
            "user" => {
                let mut out = Vec::new();
                let tool_round = frame["parent_tool_use_id"].is_null()
                    && frame["message"]["content"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .any(|block| block["type"] == "tool_result");
                if self.in_turn && tool_round {
                    self.background.drop_held(&self.run_attempt_id);
                }
                let tur = frame.get("tool_use_result");
                let meta_arr = frame.get("tool_result_meta").and_then(Value::as_array);
                // Task tools that succeeded, with what they answered.
                let mut answered: Vec<(String, Value, Value)> = Vec::new();
                if let Some(content) = frame
                    .get("message")
                    .and_then(|m| m.get("content"))
                    .and_then(Value::as_array)
                {
                    for block in content {
                        if block.get("type").and_then(Value::as_str) != Some("tool_result") {
                            continue;
                        }
                        let tool_id = block
                            .get("tool_use_id")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let is_error = block
                            .get("is_error")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let status = if is_error { "failed" } else { "completed" };
                        let non_exec_kind = meta_arr.and_then(|arr| {
                            arr.iter().find_map(|m| {
                                (m.get("id").and_then(Value::as_str) == Some(tool_id))
                                    .then(|| m.get("non_execution_kind").and_then(Value::as_str))
                                    .flatten()
                            })
                        });
                        let task = self.subagent_tool_uses.get(tool_id).cloned();
                        // A Workflow call is a tool item of its own too.
                        let launched = task
                            .as_deref()
                            .and_then(|task_id| self.workflow_launched(task_id, tur));
                        let launch = launched.is_some();
                        out.extend(launched.unwrap_or_default());
                        if !self.active_tools.contains_key(tool_id)
                            && let Some(task_id) = task
                        {
                            // Only `task_notification` settles a launched
                            // workflow, unless the launch itself failed.
                            if !launch || is_error {
                                out.extend(self.settle_subagent(&task_id, block, tur));
                            }
                            continue;
                        }
                        if self.ended_child_calls.remove(tool_id)
                            && let Some(parent) = frame["parent_tool_use_id"].as_str()
                        {
                            out.extend(self.start_unseen_child_call(parent, tool_id));
                        }
                        let Some(tool) = self.active_tools.get_mut(tool_id) else {
                            continue;
                        };
                        tool.emitted_status = status;
                        let tool_snap = tool.clone();
                        self.moves.answered(tool_id);
                        let content_val = block.get("content");
                        if !is_error && non_exec_kind.is_none() {
                            let result = tur
                                .filter(|value| !value.is_null())
                                .cloned()
                                .unwrap_or_else(|| tool_result_text(content_val));
                            answered.push((
                                tool_snap.tool_name.clone(),
                                tool_snap.input.clone(),
                                result,
                            ));
                        }
                        match tool_snap.item_type {
                            "command_execution" => {
                                let out_text = command_output_text(content_val, tur);
                                out.extend(self.build_tool_pair(
                                    &tool_snap,
                                    status,
                                    Some(&out_text),
                                    None,
                                    None,
                                    non_exec_kind,
                                    None,
                                ));
                            }
                            "file_change" => {
                                let (file_op, diff_str) = if let Some(obj) =
                                    tur.and_then(Value::as_object)
                                    && obj.get("type").and_then(Value::as_str) == Some("create")
                                {
                                    let fpath =
                                        obj.get("filePath").and_then(Value::as_str).unwrap_or("");
                                    let fcontent =
                                        obj.get("content").and_then(Value::as_str).unwrap_or("");
                                    (Some("create"), format_unified_create_diff(fpath, fcontent))
                                } else if let Some(Value::String(s)) = tur {
                                    (None, s.clone())
                                } else if let Some(Value::String(s)) = content_val {
                                    (None, s.clone())
                                } else {
                                    (None, String::new())
                                };
                                out.extend(self.build_tool_pair(
                                    &tool_snap,
                                    status,
                                    Some(&diff_str),
                                    None,
                                    None,
                                    non_exec_kind,
                                    file_op,
                                ));
                            }
                            "web_search" => {
                                let mut results_out: Option<Value> = None;
                                if let Some(res_arr) =
                                    tur.and_then(|t| t.get("results")).and_then(Value::as_array)
                                {
                                    let mut flat = Vec::new();
                                    for r in res_arr {
                                        if let Some(items) =
                                            r.get("content").and_then(Value::as_array)
                                        {
                                            for it in items {
                                                flat.push(it.clone());
                                            }
                                        }
                                    }
                                    if !flat.is_empty() {
                                        results_out = Some(Value::Array(flat));
                                    }
                                }
                                out.extend(self.build_tool_pair(
                                    &tool_snap,
                                    status,
                                    None,
                                    None,
                                    results_out,
                                    non_exec_kind,
                                    None,
                                ));
                            }
                            _ => {
                                let out_val = if let Some(v) = tur {
                                    if tool_snap.tool_name.starts_with("mcp__")
                                        && let Some(obj) = v.as_object()
                                    {
                                        let mut cleaned = obj.clone();
                                        cleaned.remove("_meta");
                                        Some(Value::Object(cleaned))
                                    } else {
                                        Some(v.clone())
                                    }
                                } else {
                                    content_val.cloned()
                                };
                                // Only this adapter writes app references.
                                let out_val = match frame["oceanMcpApps"].get(tool_id) {
                                    Some(app) => Some(json!({
                                        "oceanMcpApp": app,
                                        "result": crate::mcp_app::claude_result(
                                            tur,
                                            content_val,
                                        ),
                                    })),
                                    None if tool_snap.tool_name.starts_with("mcp__") => out_val
                                        .map(|value| {
                                            if crate::mcp_app::carries_app(&value) {
                                                json!({ "result": value })
                                            } else {
                                                value
                                            }
                                        }),
                                    None => out_val,
                                };
                                out.extend(self.build_tool_pair(
                                    &tool_snap,
                                    status,
                                    None,
                                    out_val.as_ref(),
                                    None,
                                    non_exec_kind,
                                    None,
                                ));
                                // Brief mode answers through this tool; the turn's closing text only refers to it.
                                if tool_snap.tool_name == "SendUserMessage"
                                    && frame["parent_tool_use_id"].is_null()
                                    && non_exec_kind.is_none()
                                    && !is_error
                                    && let Some(sent_message) = tool_snap
                                        .input
                                        .get("message")
                                        .and_then(Value::as_str)
                                        .filter(|text| !text.trim().is_empty())
                                {
                                    out.extend(self.reply_events(
                                        &format!("{tool_id}:message"),
                                        sent_message,
                                        "completed",
                                    ));
                                }
                            }
                        }
                    }
                }
                for (name, input, result) in answered {
                    out.extend(self.task_plan(&name, &input, &result));
                }
                out
            }
            "assistant" => {
                let uuid = frame.get("uuid").and_then(Value::as_str).unwrap_or("");
                let parent_tool = frame.get("parent_tool_use_id").and_then(Value::as_str);
                // A whole message is output: a pending retry has recovered.
                let recovered = (frame["message"]["model"] != "<synthetic>")
                    .then(|| self.retry_recovered())
                    .flatten();
                if let Some(parent) = parent_tool {
                    let mut events: Vec<Value> = recovered.into_iter().collect();
                    events.extend(self.child_frame(parent, frame));
                    return events;
                }
                let msg = frame.get("message").unwrap_or(&Value::Null);
                let msg_id_str = msg.get("id").and_then(Value::as_str).unwrap_or(uuid);
                let msg_model = msg.get("model").and_then(Value::as_str).unwrap_or("");
                let is_synthetic = msg_model == "<synthetic>";
                if parent_tool.is_none() {
                    self.last_assistant_uuid = Some(uuid.to_string());
                    self.limits.replied(frame);
                    if !is_synthetic && !msg_model.is_empty() {
                        self.root_models.insert(msg_model.to_string());
                        self.executed_model = Some(self.catalog.reported_slug(msg_model));
                    }
                    if frame.get("error").and_then(Value::as_str) == Some("authentication_failed") {
                        self.auth_failure_msg = Some(
                            "Claude could not authenticate. Sign in to Claude Code in this provider's settings, or run `claude auth login` on this environment's machine, then start a new thread. For API-key authentication, check this instance's configured credentials.".to_string(),
                        );
                    }
                }
                let meta_arr = frame.get("tool_use_meta").and_then(Value::as_array);
                let usage = msg.get("usage").unwrap_or(&Value::Null);
                let (total_in, _, output_tok, _, _) = parse_tool_usage_fields(usage);
                let tu = self.build_token_usage_obj(usage, false);

                let mut out: Vec<Value> = recovered.into_iter().collect();
                let content = msg.get("content").and_then(Value::as_array);
                if let Some(blocks) = content {
                    for block in blocks {
                        if block.get("type").and_then(Value::as_str) == Some("thinking") {
                            let idx = self.thinking_indices.get(msg_id_str).copied().unwrap_or(0);
                            self.thinking_indices
                                .insert(msg_id_str.to_string(), idx + 1);
                            let native_id = format!("{msg_id_str}:thinking:{idx}");
                            // An empty block keeps what streamed.
                            let written = block
                                .get("thinking")
                                .and_then(Value::as_str)
                                .filter(|text| !text.is_empty());
                            let thinking_text = self.take_thought(&native_id, written);
                            if !thinking_text.trim().is_empty() {
                                let event =
                                    self.thought_event(&native_id, &thinking_text, "completed");
                                out.push(event);
                            }
                        }
                    }
                }
                if !is_synthetic
                    && parent_tool.is_none()
                    && self.last_stream_message_id.as_deref() != Some(msg_id_str)
                {
                    self.last_stream_message_id = Some(msg_id_str.to_string());
                    self.last_stream_usage_ctx = Some(json!({
                        "usedTokens": total_in + output_tok,
                        "maxTokens": self.max_tokens(),
                    }));
                    self.last_stream_token_usage = Some(Value::Object(tu.clone()));
                    out.push(self.turn_event(
                        "running",
                        "strong",
                        None,
                        Some(Value::Object(tu)),
                        None,
                        true,
                        true,
                        false,
                    ));
                }
                if let Some(blocks) = content {
                    for block in blocks {
                        let btype = block.get("type").and_then(Value::as_str).unwrap_or("");
                        if btype == "tool_use" {
                            let tool_id = block.get("id").and_then(Value::as_str).unwrap_or("");
                            let name = block.get("name").and_then(Value::as_str).unwrap_or("");
                            let input_val =
                                block.get("input").cloned().unwrap_or_else(|| json!({}));
                            if parent_tool.is_none() {
                                self.moves.called(tool_id, msg_id_str);
                            }
                            if name == "TodoWrite" && parent_tool.is_none() {
                                out.extend(self.todo_plan(tool_id, &input_val));
                            }
                            if name == "Agent" {
                                let prompt = input_val
                                    .get("prompt")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string();
                                let desc = input_val
                                    .get("description")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string();
                                let model_opt = input_val
                                    .get("model")
                                    .and_then(Value::as_str)
                                    .map(String::from);
                                self.pending_agent_prompts
                                    .insert(tool_id.to_string(), (prompt, desc, model_opt));
                                continue;
                            }
                            let meta = meta_arr.and_then(|arr| {
                                arr.iter()
                                    .find(|m| m.get("id").and_then(Value::as_str) == Some(tool_id))
                            });
                            let presentation = mcp_presentation_from_meta_or_name(name, meta);
                            let (item_type, _) = classify_tool(name);
                            let shown = self.active_tools.get_mut(tool_id).map(|existing| {
                                let adds =
                                    presentation.is_some() && existing.presentation.is_none();
                                if !existing.streamed && !adds {
                                    return None;
                                }
                                let same_file = !adds
                                    && existing.item_type == "file_change"
                                    && changed_file(&existing.tool_name, &existing.input)
                                        == changed_file(name, &input_val);
                                existing.tool_name = name.to_string();
                                existing.input = input_val.clone();
                                if existing.presentation.is_none() {
                                    existing.presentation = presentation.clone();
                                }
                                existing.streamed = false;
                                (!same_file).then(|| existing.clone())
                            });
                            let tool = match shown {
                                Some(updated) => updated,
                                None => {
                                    let created = ActiveTool {
                                        tool_use_id: tool_id.to_string(),
                                        tool_name: name.to_string(),
                                        ordinal: self.resolve_ordinal(tool_id),
                                        item_type,
                                        input: input_val,
                                        presentation,
                                        emitted_status: "running",
                                        streamed: false,
                                        owner: None,
                                    };
                                    self.active_tools
                                        .insert(tool_id.to_string(), created.clone());
                                    Some(created)
                                }
                            };
                            if let Some(tool) = tool {
                                out.extend(self.build_tool_pair(
                                    &tool, "running", None, None, None, None, None,
                                ));
                            }
                        } else if btype == "text" {
                            // The snapshot's n-th text block is the stream's `text:n`.
                            let seen = self
                                .snapshot_text_blocks
                                .entry(msg_id_str.to_string())
                                .or_default();
                            let streamed_id = format!("{msg_id_str}:text:{seen}");
                            *seen += 1;
                            if self.streamed_snapshot_text_emitted {
                                self.streamed_snapshot_text_emitted = false;
                                continue;
                            }
                            let text = block.get("text").and_then(Value::as_str).unwrap_or("");
                            if !text.is_empty() {
                                let matched_idx = self
                                    .stream_text_blocks
                                    .iter()
                                    .find(|(_, b)| b.native_item_id == streamed_id)
                                    .map(|(k, _)| *k);
                                let native_id = if let Some(idx) = matched_idx {
                                    self.stream_text_blocks
                                        .remove(&idx)
                                        .map(|b| b.native_item_id)
                                        .unwrap_or_else(|| uuid.to_string())
                                } else {
                                    uuid.to_string()
                                };
                                self.take_reply(&native_id);
                                out.extend(self.reply_events(&native_id, text, "completed"));
                            }
                        }
                    }
                }
                out
            }
            "result" => {
                if self.interrupting {
                    return self.settle_interrupt();
                }
                let (growth, saw_new_context_window) = frame["uuid"]
                    .as_str()
                    .and_then(|uuid| self.counted.remove(uuid))
                    .unwrap_or_default();

                let terminal_reason = frame
                    .get("terminal_reason")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if !self.pending_steers.is_empty()
                    && (terminal_reason == "aborted_streaming"
                        || terminal_reason == "aborted_tools")
                {
                    if let Some(u) = frame.get("usage") {
                        self.steered_segment_usage.push(u.clone());
                    }
                    self.steered_ledger_usage = match (self.steered_ledger_usage, growth) {
                        (Some((a, b)), Some((c, d))) => Some((a + c, b + d)),
                        _ => None,
                    };
                    return if terminal_reason == "aborted_streaming" {
                        self.end_text(true)
                    } else {
                        Vec::new()
                    };
                }

                if self.pending_compact && self.saw_compact_lifecycle && !self.saw_compact_boundary
                {
                    return Vec::new();
                }
                let mut out = Vec::new();
                if saw_new_context_window && let Some(tu) = self.last_stream_token_usage.clone() {
                    out.push(self.turn_event(
                        "running",
                        "strong",
                        None,
                        Some(tu),
                        None,
                        true,
                        true,
                        false,
                    ));
                }
                for msg_id in self.pending_steers.drain(..) {
                    out.push(json!({
                        "type": "steer.updated",
                        "driver": DRIVER,
                        "threadId": self.app_thread_id,
                        "runId": self.run_id,
                        "messageId": msg_id,
                        "status": "completed",
                    }));
                }

                let succeeded = frame.get("subtype").and_then(Value::as_str) == Some("success");
                let said_error = frame["is_error"].as_bool().unwrap_or(false);
                let signed_out = self.auth_failure_msg.take();
                let limited = signed_out.is_none() && self.limits.stopped(frame);
                let hint = signed_out.or_else(|| {
                    limited.then(|| {
                        "Claude usage limit reached. Send the message again once the limit resets."
                            .to_string()
                    })
                });
                let structured = structured_result_error(frame, hint.as_deref());
                // A success that only says `is_error` is one, unless something names why.
                let is_err = !succeeded || structured.is_some() || (said_error && hint.is_some());
                let status = if is_err { "failed" } else { "completed" };
                out.extend(self.end_text(is_err));
                out.extend(self.retry_ended(status));
                let turn_usage = self.normalize_turn_usage(frame, status, growth);
                let native_override = self.last_assistant_uuid.clone();
                let include_model = !self.root_models.is_empty();
                out.push(self.turn_event(
                    status,
                    "weak",
                    native_override.as_deref(),
                    None,
                    Some(turn_usage),
                    false,
                    include_model,
                    false,
                ));
                if !is_err && self.offered_notes.is_some() {
                    self.delivered_notes = self.offered_notes.clone();
                }
                let thread_status = if is_err { "idle" } else { "active" };
                self.native_head_ref = None;
                self.background.release_held(&self.run_attempt_id);
                // `background_task`s, such as a dev server, do not hold a goal open.
                let work_left = self
                    .background
                    .published
                    .iter()
                    .any(|task| task["kind"] != "background_task");
                let completed =
                    status == "completed" && matches!(terminal_reason, "" | "completed");
                self.goal.turn_ended(completed, work_left);
                out.push(self.publish_roster(thread_status));
                let mut terminal = Map::new();
                terminal.insert("type".into(), json!("turn.terminal"));
                terminal.insert("driver".into(), json!(DRIVER));
                terminal.insert("providerThreadId".into(), json!(self.provider_thread_id));
                terminal.insert("providerTurnId".into(), json!(self.turn_id));
                terminal.insert("runOrdinal".into(), json!(self.run_ordinal));
                terminal.insert("status".into(), json!(status));
                if let Some(cooldown) = self.limits.cooldown() {
                    terminal.insert("modelCooldown".into(), cooldown);
                }
                if is_err {
                    let fail_key = format!("terminal-failure:{}", self.turn_id);
                    let fail_ord = self
                        .active_retry
                        .as_ref()
                        .map(|r| r.item_ordinal)
                        .unwrap_or_else(|| self.resolve_ordinal(&fail_key));
                    terminal.insert("failureItemOrdinal".into(), json!(fail_ord));
                    let mut failure = result_failure(frame, structured.as_deref(), hint.as_deref());
                    if limited {
                        failure["class"] = json!("usage_limit");
                    }
                    if failure["class"] == "usage_limit" {
                        failure["resetAt"] = self.limits.reset_at();
                    }
                    terminal.insert(
                        "failure".into(),
                        self.process_lost.take().unwrap_or(failure),
                    );
                    if let Some(retry) = self.active_retry.take() {
                        terminal.insert(
                            "retry".into(),
                            json!({
                                "attempt": retry.attempt,
                                "maxAttempts": retry.max_attempts,
                                "retryDelayMs": retry.retry_delay_ms
                            }),
                        );
                        terminal.insert("retryStartedAt".into(), json!(TS));
                    }
                    terminal.insert("threadDisposition".into(), json!("reusable"));
                } else {
                    terminal.insert("failure".into(), Value::Null);
                    terminal.insert("threadDisposition".into(), json!("reusable"));
                }
                out.push(Value::Object(terminal));
                self.in_turn = false;
                out
            }
            "command_lifecycle" => {
                if self.pending_compact {
                    self.saw_compact_lifecycle = true;
                }
                self.drop_steer(frame)
            }
            "rate_limit_event" => self.usage_limit(frame),
            other => {
                self.warnings
                    .push(format!("unmapped claude exact frame: {other}"));
                Vec::new()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn translator() -> ClaudeExactEmitter {
        let mut t = ClaudeExactEmitter::live(
            HostSession {
                provider_session_id: "provider-session-test".to_string(),
                thread_id: "thread-test".to_string(),
                model: "claude-sonnet-4-6".to_string(),
                ..HostSession::default()
            },
            HostScript::default(),
            "claude",
        );
        t.start_turn(10);
        t.run_id = "run-1".to_string();
        t
    }

    #[test]
    fn send_user_message_emits_reply_only_for_completed_top_level_call() {
        let mut t = translator();
        let _ = t.handle_frame(&json!({
            "type": "assistant",
            "parent_tool_use_id": null,
            "message": {
                "id": "msg_1",
                "model": "claude-sonnet-4-6",
                "content": [
                    { "type": "tool_use", "id": "ok-1", "name": "SendUserMessage", "input": { "message": "**Report:** passed." } },
                    { "type": "tool_use", "id": "err-1", "name": "SendUserMessage", "input": { "message": "Not delivered" } },
                    { "type": "tool_use", "id": "can-1", "name": "SendUserMessage", "input": { "message": "Never sent" } }
                ]
            }
        }));
        let out = t.handle_frame(&json!({
            "type": "user",
            "parent_tool_use_id": null,
            "message": {
                "content": [
                    { "type": "tool_result", "tool_use_id": "ok-1", "content": "ok" },
                    { "type": "tool_result", "tool_use_id": "err-1", "content": "fail", "is_error": true },
                    { "type": "tool_result", "tool_use_id": "can-1", "content": "cancelled" }
                ]
            },
            "tool_result_meta": [{ "id": "can-1", "non_execution_kind": "cancelled" }]
        }));
        let replies: Vec<&str> = out
            .iter()
            .filter(|e| {
                e["type"] == "turn_item.updated" && e["turnItem"]["type"] == "assistant_message"
            })
            .filter_map(|e| e["turnItem"]["text"].as_str())
            .collect();
        assert_eq!(replies, vec!["**Report:** passed."]);
    }

    #[test]
    fn peer_message_hold_emits_notice_in_turn_and_session_scoped_when_idle() {
        let mut t = translator();
        let in_turn = t.handle_frame(&json!({
            "type": "system",
            "subtype": "peer_message_hold",
            "hold_id": "hold-1",
            "state": "held",
            "cause": "mode-mismatch",
            "from_name": "Sender thread"
        }));
        assert_eq!(in_turn.len(), 1);
        assert_eq!(in_turn[0]["turnItem"]["type"], "system_notice");
        assert!(in_turn[0]["sessionScoped"].is_null());
        assert!(
            in_turn[0]["turnItem"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("Sender thread") && m.contains("permission mode"))
        );

        let _ =
            t.handle_frame(&json!({ "type": "result", "subtype": "success", "is_error": false }));
        let queued = t.handle_frame(&json!({
            "type": "system",
            "subtype": "peer_message_hold",
            "hold_id": "hold-q",
            "state": "held",
            "from": "uds:/tmp/sender.sock"
        }));
        assert!(queued.is_empty());

        let idle = t.handle_frame(&json!({
            "type": "system",
            "subtype": "peer_message_hold",
            "hold_id": "hold-1",
            "state": "dropped",
            "outcome": "expired",
            "from_name": "Sender thread"
        }));
        assert_eq!(idle.len(), 1);
        assert_eq!(idle[0]["sessionScoped"], true);
        assert!(
            idle[0]["turnItem"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("expired"))
        );
    }

    #[test]
    fn remote_launched_subagent_stays_open_until_notification() {
        let mut t = translator();
        let _ = t.handle_frame(&json!({
            "type": "assistant",
            "parent_tool_use_id": null,
            "message": {
                "id": "msg_a",
                "model": "claude-sonnet-4-6",
                "content": [{ "type": "tool_use", "id": "agent-1", "name": "Agent", "input": { "prompt": "work", "description": "Remote worker" } }]
            }
        }));
        let out = t.handle_frame(&json!({
            "type": "user",
            "parent_tool_use_id": null,
            "message": { "content": [{ "type": "tool_result", "tool_use_id": "agent-1", "content": "launched" }] },
            "tool_use_result": { "status": "remote_launched", "agentId": "remote-1" }
        }));
        assert!(!out.iter().any(|e| {
            e["type"] == "subagent.updated"
                && matches!(
                    e["subagent"]["status"].as_str(),
                    Some("completed" | "failed")
                )
        }));
    }

    #[test]
    fn computes_readable_mcp_title_while_tool_call_streams() {
        let mut t = translator();
        let out = t.handle_frame(&json!({
            "type": "stream_event",
            "parent_tool_use_id": null,
            "event": {
                "type": "content_block_start",
                "index": 0,
                "content_block": {
                    "type": "tool_use",
                    "id": "toolu_weather",
                    "name": "mcp__claude_ai_weather__get_weather",
                    "input": {}
                }
            }
        }));
        let item = out.iter().find(|e| e["type"] == "turn_item.updated");
        assert_eq!(
            item.and_then(|e| e["turnItem"]["title"].as_str()),
            Some("get weather")
        );
    }
}
