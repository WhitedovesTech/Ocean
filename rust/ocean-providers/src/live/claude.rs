//! A live Claude Code session: the program the Claude Agent SDK would start,
//! spoken to as the SDK speaks to it, with every SDK-level frame also given to
//! the recording translator, which produces the events.

use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    future::Future,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use base64::Engine as _;
use serde_json::{Map, Value, json};
use tokio::{
    sync::{Notify, mpsc, oneshot},
    task::JoinHandle,
};

use super::oauth;
use super::{
    Activity, ClaudeCatalog, CompiledModel, Direction, Hooks, LiveError, LiveFuture, LiveSession,
    McpApps, ProviderConfig, SessionEvent, attachments, claude_chrome, claude_history,
    claude_launch::{self, QueryPolicy},
    claude_memory,
    claude_settings::Snapshot,
    claude_tasks, env,
    process::{Lines, Program, ProgramSpec},
    stamps::Stamps,
    text,
};
use crate::claude_catalog::with_effort_prefix;
use crate::claude_skills::{self, Dispatch, Search, Skill};
use crate::prompt_suggestion;
use crate::{
    claude_exact::ClaudeExactEmitter,
    claude_exact::Stall,
    coalescer::TextStream,
    codex_exact::format_ms_iso,
    host::{HostScript, HostSession, HostSteer, turn_from},
    ids, mcp_elicitation,
};

mod mcp_apps;

/// Claude Code's own resume prompt. An empty one leaves the request ending on
/// the cut reply, which models without prefill reject.
const RESUME_PROMPT: &str = "Continue from where you left off.";

const DRIVER: &str = "claudeAgent";
/// The SDK closes stdin, waits two seconds, then five more on Windows.
const STOP_GRACE: Duration = Duration::from_secs(7);
const INTERRUPT_TIMEOUT: Duration = Duration::from_secs(10);

/// What the instance remembers across its sessions.
#[derive(Default)]
pub(super) struct Memory {
    /// Native sessions a process has held, which a new one must resume.
    opened: HashSet<String>,
    /// Forked sessions no process has held: the session and message each
    /// branches from.
    forks: HashMap<String, (String, Option<String>)>,
    /// Context windows Claude has reported, so only a new one is published.
    context_windows: BTreeMap<String, i64>,
}

/// Node's `STEER_TOOL_GRACE_MS` and `STEER_MOVE_RETRY_WINDOW`.
const STEER_TOOL_GRACE: Duration = Duration::from_secs(3);
const STEER_MOVE_RETRY: Duration = Duration::from_secs(15);

/// A request waiting for the person's answer.
enum Permission {
    Tool {
        control_id: String,
        tool_name: String,
        tool_use_id: String,
        input: Value,
        suggestions: Value,
    },
    Question {
        control_id: String,
        tool_use_id: Value,
        /// As Claude sent them; the answer carries them back.
        questions: Value,
    },
    Elicitation {
        control_id: String,
        /// What accepting answers the server with.
        acceptance: Value,
        /// Remembers an answer given for the session.
        grant: Option<String>,
        /// The thread and message of one of Ocean's own requests.
        own: Option<(String, String)>,
    },
}

impl Permission {
    fn control_id(&self) -> &str {
        match self {
            Self::Tool { control_id, .. }
            | Self::Question { control_id, .. }
            | Self::Elicitation { control_id, .. } => control_id,
        }
    }
}

/// `claudeMcpElicitationAcceptance`: the card collects consent only, so a
/// form's defaults never grant what the person did not see.
fn acceptance(request: &Value) -> Option<Value> {
    if request["mode"] == "url" || request["requestedSchema"].is_null() {
        return None;
    }
    let mut request = request.clone();
    request["mode"] = json!("form");
    for (_, field) in request["requestedSchema"]["properties"]
        .as_object_mut()
        .into_iter()
        .flatten()
    {
        if let Some(field) = field.as_object_mut() {
            field.remove("default");
        }
    }
    let answer = mcp_elicitation::response(&request, "accept");
    (answer["action"] == "accept" && answer["content"].is_object())
        .then(|| json!({ "action": "accept", "content": answer["content"] }))
}

/// What a later Stop needs to know of a native subagent.
struct Subagent {
    thread_id: String,
    started_at: String,
    /// The process that runs it; an earlier one cannot be asked to stop it.
    process: u64,
    /// `{status, completedAt, result}` once it has ended.
    outcome: Option<Value>,
    /// Claude itself said how it ended, or its process is gone.
    confirmed: bool,
}

struct Live {
    program: Arc<Program>,
    reader: JoinHandle<()>,
    native_thread_id: String,
    /// What a new process would be needed to change.
    key: String,
    /// Leaves out what may change without ending background work: folders and renewed tokens.
    background_work_key: String,
    /// What a native subagent is told when it starts.
    subagent_context: Option<String>,
    model: CompiledModel,
    permission_mode: String,
    opened_permission_mode: String,
    /// Whether the process was asked for suggestions, fixed at start.
    suggests: bool,
    /// Set once the reader loop finishes, so late steers are declined cleanly.
    stream_ended: bool,
    /// Binary path and identity captured at spawn to detect in-place CLI updates on Windows.
    binary: String,
    started_program: Option<String>,
    /// A model to switch to once the running turn ends, so its run keeps one.
    pending: Option<CompiledModel>,
    /// A live change failed, so what the process runs is not known.
    stale: bool,
}

/// `canApplyClaudeSelectionLive`: thinking needs a new process, and so does
/// clearing the effort, to read the person's settings instead of defaults.
fn can_apply_live(live: &CompiledModel, next: &CompiledModel) -> bool {
    live.settings.get("alwaysThinkingEnabled") == next.settings.get("alwaysThinkingEnabled")
        && (next.effort.is_some() || live.effort.is_none())
        && live.pinned_alias == next.pinned_alias
}

type Skills = HashMap<String, Skill>;

const SUBAGENT_STOP_CONFIRM: Duration = Duration::from_secs(2);

impl State {
    /// Notes what a published subagent row says.
    fn track(&mut self, row: &Value) {
        let Some(task) = row["nativeTaskRef"]["nativeId"].as_str() else {
            return;
        };
        let status = row["status"].as_str().unwrap_or_default();
        let ended = matches!(status, "completed" | "failed" | "cancelled");
        let outcome = (ended && !row["completedAt"].is_null()).then(|| {
            json!({
                "status": status,
                "completedAt": row["completedAt"],
                "result": row["result"],
            })
        });
        let processes = self.processes;
        let agent = self
            .subagents
            .entry(task.to_string())
            .or_insert_with(|| Subagent {
                thread_id: String::new(),
                started_at: String::new(),
                process: processes,
                outcome: None,
                confirmed: false,
            });
        agent.thread_id = text(row, &["threadId"]).to_string();
        // Running again is a new run of the task.
        if !ended && (agent.outcome.is_some() || agent.started_at.is_empty()) {
            agent.confirmed = false;
            agent.process = processes;
        }
        if !ended {
            agent.started_at = text(row, &["startedAt"]).to_string();
        }
        agent.outcome = outcome;
    }
}

struct State {
    translator: ClaudeExactEmitter,
    stamps: Stamps,
    live: Option<Live>,
    requests: HashMap<String, Permission>,
    /// Whether a person's steer waits, which moves tools aside at once.
    direct_steer: bool,
    /// Tools with a move scheduled, and when each was first seen running.
    moves: HashMap<String, (std::time::Instant, bool)>,
    /// The latest silence a timer was set for, by kind.
    watched: [Option<u64>; 2],
    /// The events that showed each request, to close them if it is withdrawn.
    cards: HashMap<String, Vec<Value>>,
    /// Server questions already answered for the session.
    grants: HashSet<String>,
    pending_control: HashMap<String, oneshot::Sender<Result<Value, LiveError>>>,
    next_control: u64,
    policy: Option<QueryPolicy>,
    plan_never: bool,
    wake_reported: bool,
    /// The folder the running turn works in, and the skills it can name.
    turn_cwd: String,
    turn_skills: Arc<Skills>,
    /// How many processes have been started.
    processes: u64,
    subagents: HashMap<String, Subagent>,
    /// The input of the latest turn, which a suggestion follows.
    last_turn: Value,
    /// What the running process says it can do.
    capabilities: HashSet<String>,
    /// Frames waiting behind a result whose MCP app is being read.
    held: Option<VecDeque<Value>>,
}

struct Inner {
    /// For the delayed flushes of streamed text.
    me: Weak<Inner>,
    config: ProviderConfig,
    hooks: Hooks,
    events: mpsc::Sender<SessionEvent>,
    session: HostSession,
    record: Value,
    state: Mutex<State>,
    /// Keeps events in the order the translator made them.
    order: tokio::sync::Mutex<()>,
    /// Rung when a subagent's outcome is confirmed.
    outcomes: Notify,
    memory: Arc<Mutex<Memory>>,
    closing: AtomicBool,
    activity: Activity,
}

pub struct ClaudeSession {
    inner: Arc<Inner>,
}

impl Drop for ClaudeSession {
    fn drop(&mut self) {
        self.inner.closing.store(true, Ordering::Release);
        let program = self
            .inner
            .lock()
            .live
            .as_ref()
            .map(|live| Arc::clone(&live.program));
        if let Some(program) = program
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(async move { program.stop(STOP_GRACE).await });
        }
    }
}

/// What handling one line asks for, done outside the lock.
#[derive(Default)]
struct Effects {
    events: Vec<Value>,
    wake: bool,
    /// What the wake is about: its last notice and notification.
    wake_about: (Option<String>, Option<Value>),
}

fn native_thread_of(provider_thread: &Value) -> Result<String, LiveError> {
    provider_thread["nativeThreadRef"]["nativeId"]
        .as_str()
        .map(String::from)
        .ok_or_else(|| LiveError::Invalid("the provider thread has no native thread".into()))
}

fn control_reply(id: &Value, response: Value) -> Value {
    json!({ "type": "control_response", "response": {
        "subtype": "success", "request_id": id, "response": response } })
}

fn control_error(id: &Value, error: &str) -> Value {
    json!({ "type": "control_response", "response": {
        "subtype": "error", "request_id": id, "error": error } })
}

/// The `permission.request` frame Node logs for a `can_use_tool` request.
fn permission_frame(request: &Value) -> Value {
    let mut options = Map::new();
    for (from, to) in [
        ("permission_suggestions", "suggestions"),
        ("blocked_path", "blockedPath"),
        ("decision_reason", "decisionReason"),
        ("title", "title"),
        ("display_name", "displayName"),
        ("description", "description"),
        ("tool_use_id", "toolUseID"),
        ("matched_ask_rule", "matchedAskRule"),
        ("suppress_always_allow_rule", "suppressAlwaysAllowRule"),
        ("agent_id", "agentID"),
    ] {
        if let Some(value) = request.get(from) {
            options.insert(to.into(), value.clone());
        }
    }
    json!({
        "type": "permission.request",
        "toolName": request["tool_name"],
        "input": request["input"],
        "options": options,
    })
}

/// `claudeSdkUserInputAnswers`: every answer as one line of text.
fn answers(given: &Value) -> Value {
    let answers: Map<String, Value> = given
        .as_object()
        .into_iter()
        .flatten()
        .map(|(question, answer)| {
            let text = match answer {
                Value::Array(values) => values
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", "),
                Value::String(text) => text.clone(),
                Value::Null => String::new(),
                Value::Object(_) => "[object Object]".to_string(),
                other => other.to_string(),
            };
            (question.clone(), Value::String(text))
        })
        .collect();
    Value::Object(answers)
}

struct ToolAsk<'a> {
    tool_name: &'a str,
    tool_use_id: &'a str,
    input: &'a Value,
    suggestions: &'a Value,
}

/// A shown request as it looks once withdrawn.
fn close_card(event: &mut Value) {
    let now = json!(crate::codex_exact::TS);
    for (record, ended) in [
        ("runtimeRequest", "resolvedAt"),
        ("node", "completedAt"),
        ("turnItem", "completedAt"),
    ] {
        if let Some(record) = event.get_mut(record).and_then(Value::as_object_mut) {
            record.insert("status".into(), json!("cancelled"));
            record.insert(ended.into(), now.clone());
            if record.contains_key("updatedAt") {
                record.insert("updatedAt".into(), now.clone());
            }
        }
    }
}

/// `permissionResultFromDecision`.
fn permission_result(permission: &ToolAsk<'_>, decision: &str, feedback: Option<&str>) -> Value {
    if decision == "accept" || decision == "acceptForSession" {
        let session = decision == "acceptForSession";
        let mut result = json!({
            "behavior": "allow",
            "updatedInput": permission.input,
            "toolUseID": permission.tool_use_id,
            "decisionClassification": if session { "user_permanent" } else { "user_temporary" },
        });
        if session {
            result["updatedPermissions"] =
                session_updates(permission.tool_name, permission.suggestions);
        }
        return result;
    }
    let feedback = feedback.map(str::trim).filter(|text| !text.is_empty());
    let message = match feedback {
        Some(feedback) => format!("The user declined this tool call and said:\n{feedback}"),
        None if decision == "cancel" => "User cancelled tool execution.".to_string(),
        None => "User declined tool execution.".to_string(),
    };
    let mut result = json!({
        "behavior": "deny",
        "message": message,
        "toolUseID": permission.tool_use_id,
        "decisionClassification": "user_reject",
    });
    if decision == "cancel" {
        result["interrupt"] = json!(true);
    }
    result
}

/// `toSessionPermissionUpdates`: Claude's suggestions, kept for the session.
fn session_updates(tool_name: &str, suggestions: &Value) -> Value {
    let mut updates: Vec<Value> = suggestions
        .as_array()
        .into_iter()
        .flatten()
        .map(|suggestion| {
            let mut suggestion = suggestion.clone();
            suggestion["destination"] = json!("session");
            suggestion
        })
        .collect();
    if updates.is_empty() {
        updates.push(json!({
            "type": "addRules",
            "rules": [{ "toolName": tool_name }],
            "behavior": "allow",
            "destination": "session",
        }));
    }
    Value::Array(updates)
}

/// The prompt's content: the text, or blocks when it carries images.
async fn prompt_content(
    config: &ProviderConfig,
    message: &Value,
    effort: Option<&str>,
    skills: &Skills,
    // How much of the message, in UTF-16 units, is inline handoff history.
    history: Option<u64>,
    // What attachments may still add, in bytes and pages.
    room: (u64, u64),
) -> Result<(Value, Option<(u64, u64)>), LiveError> {
    let typed = text(message, &["text"]);
    let body = with_effort_prefix(typed, effort);
    // Mentions in that history are history, not this turn's skill.
    let from = history.map_or(0, |units| {
        let mut left = units;
        let at = typed
            .char_indices()
            .find(|(_, c)| {
                let here = left == 0;
                left = left.saturating_sub(c.len_utf16() as u64);
                here
            })
            .map_or(typed.len(), |(at, _)| at);
        body.len().saturating_sub(typed[at..].trim_end().len())
    });
    let files = message["attachments"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if files.is_empty() {
        let dispatch = claude_skills::plan_dispatch(&body, skills, from);
        // Claude runs `/goal` only when it opens the prompt, so it stays whole.
        let goal = body
            .trim()
            .strip_prefix("/goal")
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace));
        let content = match dispatch {
            Some(dispatch) if goal => json!(dispatch.leading.unwrap_or(body)),
            Some(dispatch) => Value::Array(
                dispatch
                    .leading
                    .into_iter()
                    .chain([dispatch.command])
                    .map(|text| text_block(&text))
                    .collect(),
            ),
            None => json!(body),
        };
        return Ok((content, None));
    }
    let full = attachments::text_with_paths(config, &body, &files);
    let dispatch = claude_skills::plan_dispatch(&full, skills, from);
    with_files(config, &files, full, dispatch, room).await
}

fn text_block(text: &str) -> Value {
    json!({ "type": "text", "text": text })
}

/// `makeClaudeUserMessageWithAttachments`: the text, then images and the PDFs
/// that still fit this conversation, and what they cost.
async fn with_files(
    config: &ProviderConfig,
    files: &[Value],
    full: String,
    dispatch: Option<Dispatch>,
    (mut bytes_left, mut pages_left): (u64, u64),
) -> Result<(Value, Option<(u64, u64)>), LiveError> {
    let leading = match &dispatch {
        Some(dispatch) => dispatch.leading.as_deref().map(text_block),
        None => None,
    };
    let last = match &dispatch {
        Some(dispatch) => Some(text_block(&dispatch.command)),
        None => (!full.is_empty()).then(|| text_block(&full)),
    };
    let texts: Vec<Value> = match &dispatch {
        Some(_) => leading.iter().chain(&last).cloned().collect(),
        None => vec![text_block(&full)],
    };
    let mut cost = (Value::Array(texts).to_string().len() as u64, 0);
    bytes_left = bytes_left.saturating_sub(cost.0);

    // Images are counted before any document, wherever they are.
    let mut images = HashMap::new();
    for (index, file) in files.iter().enumerate() {
        if file["type"] != "image" {
            continue;
        }
        let mime = text(file, &["mimeType"]);
        let id = text(file, &["id"]);
        if !attachments::SENT_IMAGES.contains(&mime) {
            return Err(LiveError::Invalid(format!(
                "Unsupported Claude image attachment type '{mime}'"
            )));
        }
        let path = attachments::path(config, file)
            .ok_or_else(|| LiveError::Invalid(format!("Invalid attachment id '{id}'")))?;
        let data = tokio::fs::read(&path)
            .await
            .map_err(|_| LiveError::Invalid(format!("Failed to read attachment '{id}'")))?;
        let retained = attachments::encoded_cost(data.len());
        if retained > bytes_left {
            continue;
        }
        bytes_left -= retained;
        cost.0 += retained;
        let kind = attachments::sniffed_image(&data).unwrap_or(mime);
        let data = base64::engine::general_purpose::STANDARD.encode(&data);
        images.insert(
            index,
            json!({ "type": "image", "source": {
                "type": "base64", "media_type": kind, "data": data } }),
        );
    }

    let mut content: Vec<Value> = leading.into_iter().collect();
    for (index, file) in files.iter().enumerate() {
        if file["type"] != "file" {
            content.extend(images.remove(&index));
            continue;
        }
        let mime = text(file, &["mimeType"]).to_lowercase();
        if pages_left == 0
            || mime.split(';').next().map(str::trim) != Some("application/pdf")
            || file["source"]["_tag"] == "pasted-text"
        {
            continue;
        }
        let Some(path) = attachments::path(config, file) else {
            continue;
        };
        let room = attachments::pdf_room(bytes_left);
        let size = tokio::fs::metadata(&path)
            .await
            .ok()
            .filter(|info| info.is_file() && info.len() <= room && room > 0);
        if size.is_none() {
            continue;
        }
        let Ok(data) = tokio::fs::read(&path).await else {
            continue;
        };
        if data.len() as u64 > room {
            continue;
        }
        // An unknown page count leaves the file as a path only.
        let Some(pages) = attachments::pdf_pages(&data) else {
            continue;
        };
        let retained = attachments::encoded_cost(data.len());
        if pages > pages_left || retained > bytes_left {
            continue;
        }
        pages_left -= pages;
        bytes_left -= retained;
        cost = (cost.0 + retained, cost.1 + pages);
        let data = base64::engine::general_purpose::STANDARD.encode(&data);
        content.push(json!({ "type": "document", "source": {
            "type": "base64", "media_type": "application/pdf", "data": data } }));
    }
    // Images come before the command block, so the skill expands.
    content.extend(last);
    Ok((Value::Array(content), Some(cost)))
}

fn can_offer_steer(in_turn: bool, same_live_process: bool, stream_ended: bool) -> bool {
    in_turn && same_live_process && !stream_ended
}

fn background_work_policy_key(
    tools: &Option<Value>,
    policy: &QueryPolicy,
    runtime: &Value,
) -> String {
    let env_account_key = if runtime["environmentLabels"].is_object() {
        &runtime["environmentLabels"]
    } else {
        &runtime["environment"]
    };
    json!([
        tools,
        policy.permission_mode,
        policy.tools,
        policy.allowed_tools,
        policy.allow_dangerously_skip_permissions,
        runtime["cwd"],
        env_account_key,
    ])
    .to_string()
}

#[allow(clippy::too_many_arguments)]
fn can_reuse_live_process(
    same_thread: bool,
    stream_ended: bool,
    program_replaced: bool,
    same_policy: bool,
    resume: bool,
    has_head_ref: bool,
    live_suggests: bool,
    suggests: bool,
    suggests_setting: bool,
    has_background_work: bool,
) -> bool {
    same_thread
        && !stream_ended
        && (!program_replaced || has_background_work)
        && same_policy
        && !resume
        && !has_head_ref
        // Suggestions are fixed at launch, so keep a warm query enabled across
        // automated wakes while the setting is on, or while work would be lost.
        && (live_suggests == suggests
            || (!suggests && suggests_setting)
            || has_background_work)
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn suggests(&self, input: &Value) -> bool {
        prompt_suggestion::can_suggest(input) && (self.hooks.prompt_suggestions)()
    }

    /// Offers the suggestion Claude sends after a turn's result, while that
    /// turn is still the latest.
    async fn suggest(&self, suggestion: &str) {
        let turn = {
            let state = self.lock();
            let suggests = state.live.as_ref().is_some_and(|live| live.suggests);
            let idle = !state.translator.in_turn();
            (suggests && idle).then(|| state.last_turn.clone())
        };
        let Some(turn) = turn.filter(|turn| self.suggests(turn)) else {
            return;
        };
        let Some(text) = prompt_suggestion::offerable(&turn, suggestion) else {
            return;
        };
        let event = json!({
            "type": "prompt_suggestion.updated",
            "driver": DRIVER,
            "threadId": turn["threadId"],
            "runId": turn["runId"],
            "text": text,
        });
        let _order = self.order.lock().await;
        let _ = self.events.send(SessionEvent::Provider(event)).await;
    }

    /// The live process of `thread`; a sign-in goes through it.
    fn process_of(&self, thread: &Value) -> Result<Arc<Program>, LiveError> {
        let native = native_thread_of(thread)?;
        let ours = self
            .lock()
            .live
            .as_ref()
            .is_some_and(|live| live.native_thread_id == native);
        if !ours {
            return Err(LiveError::Ended("Claude has no live process".into()));
        }
        self.program()
    }

    async fn mcp_control(
        &self,
        program: &Program,
        request: Value,
        failed: String,
    ) -> Result<Value, LiveError> {
        self.control(program, request, self.hooks.limits.request)
            .await
            .map_err(|_| LiveError::Invalid(failed))
    }

    async fn start_sign_in(&self, input: &Value) -> Result<Value, LiveError> {
        let program = self.process_of(&input["providerThread"])?;
        let server = text(input, &["server"]);
        let request = json!({ "subtype": "mcp_authenticate", "serverName": server });
        let failed = format!("Claude couldn't start the sign-in to {server}.");
        let reply = self.mcp_control(&program, request, failed).await?;
        let url = if reply["requiresUserAction"] == true {
            reply["authUrl"].clone()
        } else {
            Value::Null
        };
        Ok(json!({ "authorizationUrl": url }))
    }

    async fn reconnect_server(&self, input: &Value) -> Result<(), LiveError> {
        let program = self.process_of(&input["providerThread"])?;
        let server = text(input, &["server"]);
        let request = json!({ "subtype": "mcp_reconnect", "serverName": server });
        let failed = format!(
            "Signed in, but {server} didn't reconnect. Restart the agent session to use it."
        );
        self.mcp_control(&program, request, failed).await.map(drop)
    }

    async fn finish_sign_in(&self, input: &Value) -> Result<(), LiveError> {
        let program = self.process_of(&input["providerThread"])?;
        let server = text(input, &["server"]);
        let failed = format!("Claude couldn't finish the sign-in to {server}.");
        let request = json!({ "subtype": "mcp_status" });
        let status = self.mcp_control(&program, request, failed).await?;
        // A browser on this machine may already have finished it on Claude's page.
        let connected = status["mcpServers"].as_array().is_some_and(|servers| {
            servers
                .iter()
                .any(|entry| entry["name"] == server && entry["status"] == "connected")
        });
        if connected {
            return Ok(());
        }
        let Some(pasted) = oauth::pasted(text(input, &["callbackUrl"]), "http") else {
            return Err(LiveError::Invalid(
                "That isn't an address. Paste the whole address from your browser.".into(),
            ));
        };
        let request = json!({
            "subtype": "mcp_oauth_callback_url",
            "serverName": server,
            "callbackUrl": pasted.text(),
        });
        let failed = "Claude didn't accept that address. Paste the address your browser went to after you approved, or start again.";
        self.mcp_control(&program, request, failed.into()).await?;
        // Claude reconnects after its own page, but not after a pasted address.
        self.reconnect_server(input).await
    }

    /// Node's `forkThread`. The copy itself is Claude's: the new thread's
    /// first process is started to branch from the source.
    async fn fork(&self, input: &Value) -> Result<Value, LiveError> {
        let source = &input["sourceProviderThread"];
        if self.lock().translator.in_turn() {
            return Err(LiveError::Invalid(format!(
                "Cannot fork Claude provider thread {} while a provider turn is active.",
                text(source, &["id"])
            )));
        }
        let native = native_thread_of(source)?;
        let mine = self
            .lock()
            .live
            .as_ref()
            .is_some_and(|live| live.native_thread_id == native);
        if mine {
            self.stop_live().await;
        }
        let at = match fork_point(input)? {
            Some(at) => Some(at),
            // The whole thread, pinned so later turns of the source stay out.
            None => {
                let environment = claude_launch::instance_environment(&self.config);
                let history = claude_history::read(&environment, &native).await;
                claude_history::resume_session_at(&history)
            }
        };
        let forked = (self.hooks.session_id)();
        self.memory()
            .forks
            .insert(forked.clone(), (native.clone(), at.clone()));
        let now = format_ms_iso((self.hooks.clock)());
        let mut from = json!({ "providerThreadId": source["id"] });
        if let Some(turn) = input["providerTurnId"].as_str() {
            from["providerTurnId"] = json!(turn);
        }
        let mut metadata = json!({ "pendingFork": { "source": native, "at": at } });
        if let Some(at) = &at {
            metadata["forkHeadMessageId"] = json!(at);
        }
        // The copy keeps the images and documents, so it starts as full.
        let budget = &source["nativeMetadata"]["claudeAttachmentBudget"];
        if !budget.is_null() {
            metadata["claudeAttachmentBudget"] = budget.clone();
        }
        Ok(json!({
            "id": ids::provider_thread(DRIVER, &forked),
            "driver": DRIVER,
            "providerInstanceId": self.config.instance_id,
            "providerSessionId": self.session.provider_session_id,
            "appThreadId": input["targetThreadId"],
            "ownerNodeId": input["ownerNodeId"],
            "nativeThreadRef": { "driver": DRIVER, "nativeId": forked, "strength": "strong" },
            "nativeConversationHeadRef": null,
            "status": "idle",
            "firstRunOrdinal": null,
            "lastRunOrdinal": null,
            "handoffIds": [],
            "forkedFrom": from,
            "nativeMetadata": metadata,
            "createdAt": now,
            "updatedAt": now,
        }))
    }

    /// Node's `stopTask`: stops a workflow; its end arrives as a notification.
    async fn stop_workflow(&self, input: &Value) -> Result<(), LiveError> {
        let task = text(input, &["taskId"]).to_string();
        let thread = text(input, &["providerThread", "appThreadId"]).to_string();
        let program = self.process_of(&input["providerThread"]).ok();
        let program =
            program.filter(|_| self.lock().translator.request_workflow_stop(&task, &thread));
        let Some(program) = program else {
            return Err(LiveError::Invalid(
                "No running workflow task belongs to this provider thread".into(),
            ));
        };
        let request = json!({ "subtype": "stop_task", "task_id": task });
        let asked = self
            .control(&program, request, self.hooks.limits.control)
            .await;
        self.lock()
            .translator
            .answer_workflow_stop(&task, asked.is_ok());
        asked
            .map(drop)
            .map_err(|_| LiveError::Invalid("Workflow stop request failed".into()))
    }

    /// Node's `stopSubagent`: asks Claude to stop the task and waits for it
    /// to say how it ended.
    async fn stop_subagent(&self, input: &Value) -> Result<Option<Value>, LiveError> {
        let task = text(input, &["nativeTaskId"]).to_string();
        let thread = &input["providerThread"];
        let owner = text(thread, &["appThreadId"]);
        let native = text(thread, &["nativeThreadRef", "nativeId"]);
        let (started_at, program) = {
            let state = self.lock();
            let agent = state
                .subagents
                .get(&task)
                .filter(|agent| agent.thread_id == owner)
                .ok_or_else(|| {
                    LiveError::Invalid(
                        "Claude subagent has no known owning task to confirm its outcome.".into(),
                    )
                })?;
            // A delayed Stop must not end a task resumed since it was asked.
            let requested = input["requestedAt"].as_str();
            if requested.is_some_and(|requested| agent.started_at.as_str() > requested) {
                return Ok(None);
            }
            if agent.confirmed
                && let Some(outcome) = &agent.outcome
            {
                return Ok(Some(outcome.clone()));
            }
            let program = state
                .live
                .as_ref()
                .filter(|live| live.native_thread_id == native && agent.process == state.processes)
                .map(|live| Arc::clone(&live.program))
                .ok_or_else(|| {
                    LiveError::Invalid(
                        "Claude subagent has no live owning query with task stopping support."
                            .into(),
                    )
                })?;
            (agent.started_at.clone(), program)
        };
        let unconfirmed = || {
            LiveError::Invalid("Claude subagent Stop was not confirmed by a native outcome.".into())
        };
        let confirm = async {
            let request = json!({ "subtype": "stop_task", "task_id": task });
            self.control(&program, request, self.hooks.limits.control)
                .await?;
            loop {
                let rung = self.outcomes.notified();
                tokio::pin!(rung);
                rung.as_mut().enable();
                {
                    let state = self.lock();
                    let agent = state.subagents.get(&task).ok_or_else(unconfirmed)?;
                    if agent.started_at != started_at {
                        return Ok(None);
                    }
                    if agent.confirmed && agent.outcome.is_some() {
                        return Ok(agent.outcome.clone());
                    }
                }
                rung.await;
            }
        };
        tokio::time::timeout(SUBAGENT_STOP_CONFIRM, confirm)
            .await
            .map_err(|_| unconfirmed())?
            .map_err(|_: LiveError| unconfirmed())
    }

    /// The server's catalog with this instance's models and routes.
    fn catalog(&self) -> ClaudeCatalog {
        (self.hooks.claude_catalog)()
            .with_custom_models(&self.config.settings["customModels"])
            .with_routes(&self.config.settings["reportedModels"])
    }

    fn memory(&self) -> MutexGuard<'_, Memory> {
        self.memory.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs one translator call and publishes what it gives, in order.
    async fn translate(&self, run: impl FnOnce(&mut State) -> Effects) -> Effects {
        let _order = self.order.lock().await;
        let mut effects = {
            let mut state = self.lock();
            state
                .translator
                .set_context_windows(&self.memory().context_windows);
            let before = state.translator.conversation().to_string();
            let mut effects = run(&mut state);
            state
                .translator
                .remember_context_windows(&mut self.memory().context_windows);
            // The process now holds another conversation, so turns name that one.
            let held = state.translator.conversation().to_string();
            if let Some(live) = state.live.as_mut()
                && live.native_thread_id == before
            {
                live.native_thread_id = held;
            }
            if state.translator.take_model_switch()
                && let Some(live) = state.live.as_mut()
            {
                live.stale = true;
            }
            let now = (self.hooks.clock)();
            for event in &mut effects.events {
                state.stamps.apply(event, now);
            }
            for event in &effects.events {
                if event["type"] == "subagent.updated" {
                    state.track(&event["subagent"]);
                }
            }
            effects.wake = !state.wake_reported && state.translator.wake_requested();
            if effects.wake {
                effects.wake_about = state.translator.take_wake();
            }
            state.wake_reported = state.translator.wake_requested();
            effects
        };
        self.keep_cards(&effects.events);
        self.schedule_moves();
        self.schedule_watches();
        if effects
            .events
            .iter()
            .any(|event| event["type"] == "turn.terminal")
        {
            let waiting = self
                .lock()
                .live
                .as_mut()
                .and_then(|live| live.pending.take());
            if let (Some(model), Some(inner)) = (waiting, self.me.upgrade()) {
                tokio::spawn(inner.switch_later(model));
            }
        }
        for event in std::mem::take(&mut effects.events) {
            let request = (event["type"] == "runtime_request.updated")
                .then(|| event["runtimeRequest"]["id"].as_str())
                .flatten();
            if let Some(request) = request {
                let mut state = self.lock();
                if let Some(permission) = state.requests.remove("") {
                    state.requests.insert(request.to_string(), permission);
                }
            }
            let _ = self.events.send(SessionEvent::Provider(event)).await;
        }
        let flushes = self.lock().translator.take_flushes();
        for stream in flushes.into_iter().filter(|_| self.hooks.text_timers) {
            if let Some(inner) = self.me.upgrade() {
                tokio::spawn(inner.flush_later(stream));
            }
        }
        if effects.wake {
            let _ = self
                .events
                .send(SessionEvent::ContinuationRequested {
                    thread_id: self.session.thread_id.clone(),
                    detail: effects.wake_about.0.take(),
                    notification: effects.wake_about.1.take(),
                })
                .await;
        }
        effects
    }

    /// Shows streamed text after its interval, as Node's coalescer does.
    // `translate` spawns this and this calls `translate`: the future's `Send`
    // has to be written out for the compiler to see it.
    #[allow(clippy::manual_async_fn)]
    fn flush_later(
        self: Arc<Self>,
        stream: TextStream,
    ) -> impl Future<Output = ()> + Send + 'static {
        async move {
            tokio::time::sleep(Duration::from_millis(stream.interval_ms())).await;
            self.translate(|state| Effects {
                events: state.translator.flush_text(stream),
                ..Effects::default()
            })
            .await;
        }
    }

    /// `translate` spawns this and `control` needs its reader: the future's
    /// `Send` has to be written out, as for [`Self::flush_later`].
    #[allow(clippy::manual_async_fn)]
    fn switch_later(
        self: Arc<Self>,
        model: CompiledModel,
    ) -> impl Future<Output = ()> + Send + 'static {
        async move { self.switch_live(model).await }
    }

    async fn frame_sent(&self, frame: Value) {
        self.translate(|state| Effects {
            events: state.translator.sent(&frame),
            ..Effects::default()
        })
        .await;
    }

    async fn write(&self, program: &Program, line: &Value) -> Result<(), LiveError> {
        self.activity.touch();
        self.hooks.observe(Direction::Sent, line);
        program.send(line.to_string()).await?;
        Ok(())
    }

    fn program(&self) -> Result<Arc<Program>, LiveError> {
        self.lock()
            .live
            .as_ref()
            .map(|live| Arc::clone(&live.program))
            .ok_or_else(|| LiveError::Ended("Claude has no live process".into()))
    }

    /// A control request of ours and the program's answer.
    async fn control(
        &self,
        program: &Program,
        request: Value,
        deadline: Duration,
    ) -> Result<Value, LiveError> {
        let subtype = request["subtype"].as_str().unwrap_or_default().to_string();
        let (id, answer) = {
            let mut state = self.lock();
            state.next_control += 1;
            let random = super::random_uuid();
            let id = format!("{}{}", &random[..random.len().min(8)], state.next_control);
            let (send, answer) = oneshot::channel();
            state.pending_control.insert(id.clone(), send);
            (id, answer)
        };
        let line = json!({ "request_id": id, "type": "control_request", "request": request });
        self.write(program, &line).await?;
        match tokio::time::timeout(deadline, answer).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(LiveError::Ended("the Claude process ended".into())),
            Err(_) => {
                self.lock().pending_control.remove(&id);
                Err(LiveError::Unresponsive(subtype))
            }
        }
    }

    /// What `canUseTool` decides before it asks the person; `None` asks.
    fn automatic_permission(state: &State, request: &Value) -> Option<Value> {
        let tool_use_id = &request["tool_use_id"];
        let deny = |message: &str| json!({ "behavior": "deny", "message": message, "toolUseID": tool_use_id });
        if !state.translator.in_turn() {
            return Some(deny(
                "Claude V2 adapter has no active turn for this tool request.",
            ));
        }
        match request["tool_name"].as_str().unwrap_or_default() {
            // Asked of the person whatever the thread's mode.
            "AskUserQuestion" => return None,
            "ExitPlanMode" => {
                return Some(deny(
                    "The client captured your proposed plan. Stop here and wait for the user's feedback or implementation request in a later turn.",
                ));
            }
            _ => {}
        }
        if state.plan_never {
            return Some(deny(
                "This tool requires approval in Plan mode, but approvals are disabled for this thread.",
            ));
        }
        if state.policy.as_ref().is_some_and(|policy| !policy.ask) {
            return Some(json!({
                "behavior": "allow",
                "updatedInput": request["input"],
                "toolUseID": tool_use_id,
            }));
        }
        None
    }

    /// Handles one line from the program.
    async fn received(self: &Arc<Self>, program: &Arc<Program>, message: Value) {
        match message["type"].as_str().unwrap_or_default() {
            "control_response" => {
                let response = &message["response"];
                let id = response["request_id"].as_str().unwrap_or_default();
                let answer = self.lock().pending_control.remove(id);
                if let Some(answer) = answer {
                    let result = if response["subtype"] == "success" {
                        Ok(response["response"].clone())
                    } else {
                        Err(LiveError::Refused {
                            method: "control_request".into(),
                            code: 0,
                            message: response["error"].as_str().unwrap_or_default().to_string(),
                        })
                    };
                    let _ = answer.send(result);
                }
            }
            "control_request" => {
                let id = message["request_id"].clone();
                let request = message["request"].clone();
                let reply = match request["subtype"].as_str().unwrap_or_default() {
                    "can_use_tool" => return self.permission_requested(program, id, request).await,
                    "hook_callback" => control_reply(&id, self.hook_result(&request)),
                    "elicitation" => return self.elicitation(program, id, request).await,
                    "request_user_dialog" => control_reply(&id, json!({ "behavior": "cancelled" })),
                    other => control_error(&id, &format!("Ocean does not handle {other}.")),
                };
                self.reply(program, reply);
            }
            "control_cancel_request" => {
                let id = message["request_id"].as_str().unwrap_or_default();
                self.withdraw(Some(id)).await;
            }
            "keep_alive" | "transcript_mirror" => {}
            // Test markers and other optional frames.
            kind if kind.starts_with('$') => {}
            _ => {
                if message["type"] == "system" && message["subtype"] == "init" {
                    let native =
                        (self.lock().live.as_ref()).map(|live| live.native_thread_id.clone());
                    if let Some(native) = native {
                        self.memory().opened.insert(native);
                    }
                }
                self.translate(|state| Effects {
                    events: state.translator.received(&message),
                    ..Effects::default()
                })
                .await;
            }
        }
    }

    /// Writes an answer without holding up the reader.
    fn reply(self: &Arc<Self>, program: &Arc<Program>, line: Value) {
        let inner = Arc::clone(self);
        let program = Arc::clone(program);
        tokio::spawn(async move {
            let _ = inner.write(&program, &line).await;
        });
    }

    /// Sets a timer for each new silence: an API retry, or a request.
    fn schedule_watches(&self) {
        let mut due = Vec::new();
        {
            let mut state = self.lock();
            for (slot, stall) in [Stall::Retry, Stall::Unanswered].into_iter().enumerate() {
                let wait = state.translator.waiting_on(stall);
                if wait != state.watched[slot] {
                    state.watched[slot] = wait;
                    due.extend(wait.map(|wait| (stall, wait)));
                }
            }
        }
        for (stall, wait) in due {
            if let Some(inner) = self.me.upgrade() {
                tokio::spawn(inner.watch(stall, wait));
            }
        }
    }

    /// Stops and fails a turn still silent when its budget is spent.
    // Spawned from `translate`, which it calls: its `Send` has to be written out.
    #[allow(clippy::manual_async_fn)]
    fn watch(
        self: Arc<Self>,
        stall: Stall,
        wait: u64,
    ) -> impl Future<Output = ()> + Send + 'static {
        async move {
            tokio::time::sleep(self.hooks.limits.retry_budget).await;
            if !self.lock().translator.stalled(stall, wait) {
                return;
            }
            let Ok(program) = self.program() else {
                return;
            };
            self.frame_sent(json!({ "type": "query.interrupt" })).await;
            let request = json!({ "subtype": "interrupt" });
            let _ = self.control(&program, request, INTERRUPT_TIMEOUT).await;
            program.stop(STOP_GRACE).await;
        }
    }

    /// Times each running tool from when it appears, and while a steer waits
    /// schedules the ones that could step aside.
    fn schedule_moves(&self) {
        let mut due = Vec::new();
        {
            let mut state = self.lock();
            let movable = state.translator.movable_tools();
            state.moves.retain(|tool, _| movable.contains(tool));
            let steering = state.translator.has_pending_steers();
            if !steering {
                state.direct_steer = false;
            }
            for tool in movable {
                let (seen, scheduled) = state
                    .moves
                    .entry(tool.clone())
                    .or_insert((std::time::Instant::now(), false));
                if steering && !*scheduled {
                    *scheduled = true;
                    due.push((tool, *seen));
                }
            }
        }
        for (tool, seen) in due {
            if let Some(inner) = self.me.upgrade() {
                tokio::spawn(inner.move_aside(tool, seen));
            }
        }
    }

    /// Moves a long-running call to the background once it has had its grace.
    // Spawned from `translate`, which it calls: its `Send` has to be written out.
    #[allow(clippy::manual_async_fn)]
    fn move_aside(
        self: Arc<Self>,
        tool: String,
        seen: std::time::Instant,
    ) -> impl Future<Output = ()> + Send + 'static {
        async move {
            // A person waiting on a steer does not wait out the grace.
            if !self.lock().direct_steer {
                tokio::time::sleep(STEER_TOOL_GRACE.saturating_sub(seen.elapsed())).await;
            }
            let asked = std::time::Instant::now();
            while asked.elapsed() < STEER_MOVE_RETRY {
                let waiting = {
                    let state = self.lock();
                    state.translator.has_pending_steers()
                        && state.translator.movable_tools().contains(&tool)
                };
                let Ok(program) = self.program() else {
                    return;
                };
                if !waiting {
                    return;
                }
                let request = json!({ "subtype": "background_tasks", "tool_use_id": tool });
                let Ok(response) = self
                    .control(&program, request, self.hooks.limits.control)
                    .await
                else {
                    return;
                };
                // Refused while Claude has not registered the task yet.
                if response["backgrounded"] != false {
                    self.lock().translator.tool_moved(&tool);
                    return;
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }

    /// Remembers the events each pending request was shown with.
    fn keep_cards(&self, events: &[Value]) {
        let mut state = self.lock();
        for event in events {
            let Some(request) = event["runtimeRequest"]["id"]
                .as_str()
                .filter(|_| event["runtimeRequest"]["status"] == "pending")
            else {
                continue;
            };
            let shown = events.iter().filter(|other| {
                other["node"]["runtimeRequestId"] == request
                    || other["turnItem"]["requestId"] == request
                    || other["runtimeRequest"]["id"] == request
            });
            let card = shown.cloned().collect();
            state.cards.insert(request.to_string(), card);
        }
    }

    /// Closes the cards of requests Claude no longer waits on: one, or all of
    /// them when its process ends.
    async fn withdraw(&self, control_id: Option<&str>) {
        self.translate(|state| {
            let withdrawn: Vec<String> = state
                .requests
                .iter()
                .filter(|(_, permission)| control_id.is_none_or(|id| permission.control_id() == id))
                .map(|(request, _)| request.clone())
                .collect();
            let mut events = Vec::new();
            for request in withdrawn {
                let elicitation = matches!(
                    state.requests.remove(&request),
                    Some(Permission::Elicitation { .. })
                );
                let mut card = state.cards.remove(&request).unwrap_or_default();
                // Node closes an approval request first, an elicitation's last.
                card.sort_by_key(|event| {
                    (event["type"] == "runtime_request.updated") == elicitation
                });
                for mut event in card {
                    close_card(&mut event);
                    events.push(event);
                }
            }
            Effects {
                events,
                ..Effects::default()
            }
        })
        .await;
    }

    /// SubagentStart adds instructions; Stop lets Claude stop.
    fn hook_result(&self, request: &Value) -> Value {
        let context = self
            .lock()
            .live
            .as_ref()
            .and_then(|live| live.subagent_context.clone());
        match context {
            Some(context) if request["input"]["hook_event_name"] == "SubagentStart" => json!({
                "hookSpecificOutput": {
                    "hookEventName": "SubagentStart",
                    "additionalContext": context,
                },
            }),
            _ => json!({}),
        }
    }

    /// An MCP server asking the person something.
    async fn elicitation(
        self: &Arc<Self>,
        program: &Arc<Program>,
        control_id: Value,
        request: Value,
    ) {
        let cancel = control_reply(&control_id, json!({ "action": "cancel" }));
        let asked = json!({
            "mode": request["mode"].as_str().unwrap_or("form"),
            "requestedSchema": request["requested_schema"],
        });
        let (thread, in_turn) = {
            let state = self.lock();
            (self.session.thread_id.clone(), state.translator.in_turn())
        };
        let Some(acceptance) = acceptance(&asked).filter(|_| in_turn) else {
            self.reply(program, cancel);
            return;
        };
        let server = request["mcp_server_name"].as_str().unwrap_or_default();
        let message = request["message"].as_str().unwrap_or_default();
        let own = (server == "ocean")
            .then(|| self.hooks.mcp.find_approval_request(&thread, message))
            .flatten();
        let grant = format!("{server}\0{message}");
        let grants = own.is_none() && mcp_elicitation::offers_session_approval(&asked);
        if grants && self.lock().grants.contains(&grant) {
            self.reply(program, control_reply(&control_id, acceptance));
            return;
        }
        let app = [&request["display_name"], &request["title"]]
            .into_iter()
            .find_map(Value::as_str)
            .unwrap_or(server);
        let frame = json!({
            "type": "elicitation.request",
            "requestId": control_id,
            "message": message,
            "appName": own.is_none().then_some(app),
            "pushHooks": own.as_ref().and_then(|own| own.get("pushHooks")),
            "sessionGrant": grants,
        });
        let permission = Permission::Elicitation {
            control_id: control_id.as_str().unwrap_or_default().to_string(),
            acceptance,
            grant: grants.then_some(grant),
            own: own.map(|_| (thread, message.to_string())),
        };
        // Held under an empty key until the translator names the request.
        self.lock().requests.insert(String::new(), permission);
        self.translate(|state| Effects {
            events: state.translator.received(&frame),
            ..Effects::default()
        })
        .await;
    }

    async fn permission_requested(
        self: &Arc<Self>,
        program: &Arc<Program>,
        control_id: Value,
        request: Value,
    ) {
        let automatic = Self::automatic_permission(&self.lock(), &request);
        let frame = permission_frame(&request);
        if let Some(result) = automatic {
            // A plan is shown from its request, which is then denied.
            if request["tool_name"] == "ExitPlanMode" && result["behavior"] == "deny" {
                self.translate(|state| Effects {
                    events: state.translator.received(&frame),
                    ..Effects::default()
                })
                .await;
            }
            self.reply(program, control_reply(&control_id, result));
            return;
        }
        {
            // Held under an empty key until the translator names the request.
            let question = request["tool_name"] == "AskUserQuestion";
            let permission = if question {
                Permission::Question {
                    control_id: control_id.as_str().unwrap_or_default().to_string(),
                    tool_use_id: request["tool_use_id"].clone(),
                    questions: request["input"]["questions"].clone(),
                }
            } else {
                Permission::Tool {
                    control_id: control_id.as_str().unwrap_or_default().to_string(),
                    tool_name: request["tool_name"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                    tool_use_id: request["tool_use_id"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                    input: request["input"].clone(),
                    suggestions: request["permission_suggestions"].clone(),
                }
            };
            self.lock().requests.insert(String::new(), permission);
        }
        self.translate(|state| Effects {
            events: state.translator.received(&frame),
            ..Effects::default()
        })
        .await;
    }

    async fn process(self: &Arc<Self>, program: &Arc<Program>, message: Value) {
        let ended = (message["subtype"] == "task_notification")
            .then(|| message["task_id"].as_str().map(String::from))
            .flatten();
        if message["type"] == "prompt_suggestion" {
            self.suggest(message["suggestion"].as_str().unwrap_or_default())
                .await;
            return;
        }
        self.received(program, message).await;
        if let Some(task) = ended {
            if let Some(agent) = self.lock().subagents.get_mut(&task) {
                agent.confirmed = true;
            }
            self.outcomes.notify_waiters();
        }
    }

    async fn read(self: Arc<Self>, program: Arc<Program>, mut lines: Lines) {
        let mut releasing = None;
        loop {
            // Unreadable output ends the process like any exit.
            let Ok(Some(line)) = lines.next().await else {
                break;
            };
            // The SDK skips what is not a JSON object.
            let Ok(message) = serde_json::from_str::<Value>(line.trim()) else {
                continue;
            };
            self.activity.touch();
            self.hooks.observe(Direction::Received, &message);
            if !self.hold(&program, &message, &mut releasing) {
                self.process(&program, message).await;
            }
        }
        // Held frames go before the exit is reported; a read of theirs still
        // waiting has no answer to come.
        if let Some(releasing) = releasing {
            for (_, answer) in std::mem::take(&mut self.lock().pending_control) {
                let _ = answer.send(Err(LiveError::Ended("the Claude process ended".into())));
            }
            let _ = releasing.await;
        }
        program.stop(STOP_GRACE).await;
        let code = program.exit_code().await;
        let (waiting, mine) = {
            let mut state = self.lock();
            let mine = state
                .live
                .as_ref()
                .is_some_and(|live| Arc::ptr_eq(&live.program, &program));
            if mine {
                if let Some(live) = state.live.as_mut() {
                    live.stream_ended = true;
                }
                state.live = None;
                state.capabilities.clear();
            }
            (std::mem::take(&mut state.pending_control), mine)
        };
        let tail = program.stderr_tail();
        for (_, answer) in waiting {
            let _ = answer.send(Err(LiveError::Ended(format!(
                "the Claude process ended\n{tail}"
            ))));
        }
        if mine {
            self.withdraw(None).await;
        }
        if mine && !self.closing.load(Ordering::Acquire) {
            self.translate(|state| {
                let mut events = state.translator.lose_turn(code.filter(|code| *code != 0));
                events.extend(state.translator.process_ended());
                Effects {
                    events,
                    ..Effects::default()
                }
            })
            .await;
            for agent in self.lock().subagents.values_mut() {
                agent.confirmed = true;
            }
            self.outcomes.notify_waiters();
        }
    }

    /// Ends the current process and waits until its output is dealt with.
    async fn stop_live(&self) {
        let live = {
            let state = self.lock();
            state.live.as_ref().map(|live| Arc::clone(&live.program))
        };
        let Some(program) = live else {
            return;
        };
        program.stop(STOP_GRACE).await;
        loop {
            let reader = {
                let mut state = self.lock();
                match &mut state.live {
                    Some(live) if Arc::ptr_eq(&live.program, &program) => {
                        if live.reader.is_finished() {
                            None
                        } else {
                            Some(std::mem::replace(&mut live.reader, tokio::spawn(async {})))
                        }
                    }
                    _ => None,
                }
            };
            match reader {
                Some(reader) => {
                    let _ = reader.await;
                }
                None => break,
            }
        }
    }

    async fn spawn(
        self: &Arc<Self>,
        input: &Value,
        native: &str,
        model: &CompiledModel,
        policy: &QueryPolicy,
        key: String,
        background_work_key: String,
    ) -> Result<(), LiveError> {
        let provider_thread = &input["providerThread"];
        let head = &provider_thread["nativeConversationHeadRef"];
        let mut resume_at = head["nativeId"].as_str().map(String::from);
        let environment = claude_launch::instance_environment(&self.config);
        let fork = self
            .pending_fork(provider_thread, native, &environment)
            .await;
        if let Some((_, at)) = &fork {
            resume_at.clone_from(at);
        }
        let resume = fork.is_some()
            || resume_at.is_some()
            || self.memory().opened.contains(native)
            || input["nativeThreadHasTurns"]
                .as_bool()
                .unwrap_or(input["providerTurnOrdinal"].as_u64().unwrap_or(1) > 1);
        let launch_args = claude_launch::launch_args(&self.config.launch_args)?;
        let mut ends_on_failed = false;
        if input["resume"] == true && resume {
            let history = claude_history::read(&environment, native).await;
            let boundary = match &resume_at {
                Some(at) => history
                    .iter()
                    .position(|message| message["uuid"] == at.as_str())
                    .map_or(0, |index| index + 1),
                None => history.len(),
            };
            ends_on_failed = claude_history::ends_on_failed_request(&history[..boundary]);
            resume_at = claude_history::resume_session_at(&history[..boundary]).or(resume_at);
        }
        let session = self.hooks.mcp.read(text(input, &["threadId"]));
        let files = launch_args.files(
            input["runtimePolicy"]["cwd"].as_str().unwrap_or("."),
            &env::home_directory(&self.config.host_environment),
        )?;
        let query = claude_launch::Query {
            files: &files,
            session: session.as_ref(),
            config: &self.config,
            input,
            model,
            policy,
            native_thread_id: native,
            resume,
            fork_from: fork.as_ref().map(|(source, _)| source.as_str()),
            prompt_suggestions: self.suggests(input),
            resume_session_at: resume_at.as_deref(),
            launch: &launch_args,
        };
        let launch = query.launch();
        let thread = text(input, &["threadId"]);
        let cwd = input["runtimePolicy"]["cwd"]
            .as_str()
            .map_or_else(|| self.config.server_cwd.clone(), PathBuf::from);
        if resume {
            claude_tasks::adopt(&environment, &cwd, thread, native);
        }
        let saved = claude_tasks::directory(
            &environment,
            &cwd,
            &claude_tasks::list_id(&environment, thread),
        );
        self.lock()
            .translator
            .set_task_store(Arc::new(move || claude_tasks::read(&saved)));
        let servers = query.mcp_servers();
        let subagent_context = query.subagent_context();
        let binary = match self.config.binary_path.trim() {
            "" => "claude".to_string(),
            path => env::expand_home(path, &env::home_directory(&self.config.host_environment)),
        };
        let mut process =
            claude_launch::process_environment(&self.config, input, resume, ends_on_failed);
        let browser = session
            .as_ref()
            .is_some_and(|session| session["browserToolsAvailable"] == true);
        let cwd = input["runtimePolicy"]["cwd"].as_str();
        if browser && claude_chrome::offered(&self.config, &process, cwd) {
            process.insert("CLAUDE_CODE_ENABLE_CFC".into(), "1".into());
        }
        let started_program =
            claude_launch::program_identity(&super::process::resolve_program(&binary, &process));
        let spec = ProgramSpec {
            max_line: self.hooks.limits.line,
            write_timeout: self.hooks.limits.write,
            program: binary.clone(),
            args: launch.args,
            environment: process,
            cwd: input["runtimePolicy"]["cwd"]
                .as_str()
                .map(|cwd| Path::new(cwd).to_path_buf())
                .or_else(|| Some(self.config.server_cwd.clone())),
        };
        let (program, lines) = Program::start(spec, self.hooks.stderr.clone())?;
        let program = Arc::new(program);
        self.lock().processes += 1;
        let reader = tokio::spawn(Arc::clone(self).read(Arc::clone(&program), lines));
        self.lock().live = Some(Live {
            program: Arc::clone(&program),
            reader,
            native_thread_id: native.to_string(),
            key,
            background_work_key,
            subagent_context,
            model: model.clone(),
            permission_mode: launch.permission_mode.clone(),
            opened_permission_mode: launch.permission_mode,
            suggests: self.suggests(input),
            stream_ended: false,
            binary,
            started_program,
            pending: None,
            stale: false,
        });
        let initialized = self
            .control(&program, launch.initialize, self.hooks.limits.boot)
            .await;
        if let Err(error) = initialized {
            let tail = program.stderr_tail();
            self.stop_live().await;
            return Err(LiveError::Ended(format!(
                "Claude Code did not start: {error}\n{tail}"
            )));
        }
        if let Some(servers) = servers {
            self.translate(|state| Effects {
                events: state.translator.registering_servers(resume),
                ..Effects::default()
            })
            .await;
            let request = json!({ "subtype": "mcp_set_servers", "servers": servers });
            // A server that fails to connect is Claude's to report.
            if let Err(error @ LiveError::Unresponsive(_)) = self
                .control(&program, request, self.hooks.limits.control)
                .await
            {
                self.stop_live().await;
                return Err(error);
            }
        }
        // A new conversation exists only once Claude names it.
        if resume {
            self.memory().opened.insert(native.to_string());
        }
        self.frame_sent(launch.open_frame).await;
        Ok(())
    }

    /// What a forked session still has to branch from: none once a process
    /// has held it, or Claude has saved it.
    async fn pending_fork(
        &self,
        thread: &Value,
        native: &str,
        environment: &env::Environment,
    ) -> Option<(String, Option<String>)> {
        if self.memory().opened.contains(native) {
            return None;
        }
        let known = self.memory().forks.get(native).cloned();
        let fork = known.or_else(|| {
            let stored = &thread["nativeMetadata"]["pendingFork"];
            let source = stored["source"].as_str()?;
            Some((source.to_string(), stored["at"].as_str().map(String::from)))
        })?;
        claude_history::read(environment, native)
            .await
            .is_empty()
            .then_some(fork)
    }

    /// Moves a running process to `model`.
    async fn switch_model(
        &self,
        program: &Program,
        renamed: bool,
        model: &CompiledModel,
    ) -> Result<(), LiveError> {
        if renamed {
            let request = json!({ "subtype": "set_model", "model": model.api_model_id });
            self.control(program, request, self.hooks.limits.control)
                .await?;
        }
        let mut settings = Map::new();
        if let Some(effort) = &model.effort {
            settings.insert("effortLevel".into(), json!(effort));
        }
        for name in ["fastMode", "ultracode"] {
            settings.insert(name.into(), json!(model.settings.get(name)));
        }
        let request = json!({ "subtype": "apply_flag_settings", "settings": settings });
        self.control(program, request, self.hooks.limits.control)
            .await?;
        Ok(())
    }

    /// Switches the live process now; a failure leaves the next turn to retry.
    async fn switch_live(&self, model: CompiledModel) {
        let live = self.lock().live.as_ref().map(|live| {
            let renamed = live.stale || live.model.api_model_id != model.api_model_id;
            (Arc::clone(&live.program), renamed)
        });
        let Some((program, renamed)) = live else {
            return;
        };
        let applied = self.switch_model(&program, renamed, &model).await;
        if let Some(live) = self.lock().live.as_mut() {
            live.pending = None;
            match applied {
                Ok(()) => {
                    live.model = model;
                    live.stale = false;
                }
                Err(error) => {
                    eprintln!("a live model change failed: {error}");
                    live.stale = true;
                }
            }
        }
    }

    /// `applyModelSelection`, for a change made while a turn runs.
    async fn apply_selection(&self, selection: &Value) {
        let next = self.catalog().compile(selection);
        let now = {
            let mut state = self.lock();
            let policy = state.policy.as_ref().map(|policy| policy.permission_mode);
            let Some(live) = state.live.as_mut() else {
                return;
            };
            let same = !live.stale && live.model.identity() == next.identity();
            if same || !can_apply_live(&live.model, &next) {
                live.pending = None;
                false
            } else if live.model.api_model_id != next.api_model_id {
                let holds = policy == Some(live.opened_permission_mode.as_str());
                live.pending = holds.then(|| next.clone());
                false
            } else {
                true
            }
        };
        if now {
            self.switch_live(next).await;
        }
    }

    /// Makes the live process fit a turn, replacing it when it cannot.
    async fn ensure_process(
        self: &Arc<Self>,
        input: &Value,
        native: &str,
        model: &CompiledModel,
        policy: &QueryPolicy,
    ) -> Result<(), LiveError> {
        let runtime = &input["runtimePolicy"];
        // Servers, skill switches and tool approvals are fixed at start.
        let session = self.hooks.mcp.read(text(input, &["threadId"]));
        let tools = session.map(|session| {
            json!([
                session["endpoint"],
                session["authorizationHeader"],
                session["capabilities"],
                session["tools"],
            ])
        });
        let key = json!([
            tools,
            policy.permission_mode,
            policy.tools,
            policy.allowed_tools,
            policy.allow_dangerously_skip_permissions,
            runtime["cwd"],
            runtime["workspace"],
            runtime["environment"],
        ])
        .to_string();
        let background_work_key = background_work_policy_key(&tools, policy, runtime);
        let suggests_setting = (self.hooks.prompt_suggestions)();
        let suggests = prompt_suggestion::can_suggest(input) && suggests_setting;
        let instance_env = claude_launch::instance_environment(&self.config);
        let reuse = {
            let state = self.lock();
            state.live.as_ref().and_then(|live| {
                let current_program = claude_launch::program_identity(
                    &super::process::resolve_program(&live.binary, &instance_env),
                );
                let program_replaced = claude_launch::program_was_replaced(
                    live.started_program.as_deref(),
                    current_program.as_deref(),
                );
                let same_policy = live.key == key
                    || (live.background_work_key == background_work_key
                        && state.translator.has_background_work());
                let same = can_reuse_live_process(
                    live.native_thread_id == native,
                    live.stream_ended,
                    program_replaced,
                    same_policy,
                    input["resume"] == true,
                    !input["providerThread"]["nativeConversationHeadRef"].is_null(),
                    live.suggests,
                    suggests,
                    suggests_setting,
                    state.translator.has_background_work(),
                )
                    // Thinking, clearing the effort and pinning an alias need a
                    // new process, as does another model when the permission
                    // mode it opened with no longer holds.
                    && (live.model.identity() == model.identity()
                        || (can_apply_live(&live.model, model)
                            && (live.model.api_model_id == model.api_model_id
                                || live.opened_permission_mode == policy.permission_mode)));
                same.then(|| {
                    (
                        Arc::clone(&live.program),
                        live.model.clone(),
                        live.permission_mode.clone(),
                        live.opened_permission_mode.clone(),
                        live.stale,
                    )
                })
            })
        };
        let Some((program, current, mode, opened, stale)) = reuse else {
            // Replacing the process would end the work it is running.
            let busy = {
                let state = self.lock();
                state
                    .live
                    .as_ref()
                    .is_some_and(|live| live.native_thread_id == native && !live.stream_ended)
                    && state.translator.has_background_work()
            };
            if busy {
                return Err(LiveError::Blocked(
                    "Claude has background or scheduled work that this model or setting change would cancel. Wait for it to finish, or press Stop, then send the message again."
                        .into(),
                ));
            }
            self.stop_live().await;
            return self
                .spawn(input, native, model, policy, key, background_work_key)
                .await;
        };
        if stale || current.identity() != model.identity() {
            let renamed = stale || current.api_model_id != model.api_model_id;
            self.switch_model(&program, renamed, model).await?;
        }
        if mode == "plan" && opened != "plan" {
            let request = json!({ "subtype": "set_permission_mode", "mode": opened });
            self.control(&program, request, self.hooks.limits.control)
                .await?;
        }
        if let Some(live) = self.lock().live.as_mut() {
            live.model = model.clone();
            live.permission_mode = opened;
            live.pending = None;
            live.stale = false;
        }
        Ok(())
    }

    /// The skills a message in `cwd` may name, read off the disk.
    async fn load_skills(&self, cwd: String) -> Arc<Skills> {
        let config = self.config.clone();
        let found = tokio::task::spawn_blocking(move || {
            let environment = claude_launch::instance_environment(&config);
            let home = env::home_directory(&config.host_environment);
            claude_skills::invocable(Search {
                home_path: &config.home_path,
                launch_args: &config.launch_args,
                cwd: Some(cwd.as_str()).filter(|cwd| !cwd.is_empty()),
                environment: &environment,
                home: &home,
            })
        })
        .await;
        Arc::new(found.unwrap_or_default())
    }

    async fn start(self: &Arc<Self>, input: &Value) -> Result<(), LiveError> {
        let native = native_thread_of(&input["providerThread"])?;
        let message = &input["message"];
        let selection = &input["modelSelection"];
        let catalog = self.catalog();
        let model = catalog.compile(selection);
        let window = {
            let environment = claude_launch::instance_environment(&self.config);
            let setting = self.config.settings["autoCompactWindow"].as_str();
            let cwd = input["runtimePolicy"]["cwd"].as_str();
            let launch = claude_launch::launch_args(&self.config.launch_args)?.files(
                cwd.unwrap_or("."),
                &env::home_directory(&self.config.host_environment),
            )?;
            Snapshot::read(&environment, cwd)
                .under_launch(launch.settings())
                .auto_compact_window(setting.unwrap_or_default(), &model.api_model_id)
        };
        let context_window = catalog.context_window(selection);
        let policy = claude_launch::query_policy(&input["runtimePolicy"]);
        {
            let mut state = self.lock();
            let title = input["providerThread"]["nativeMetadata"]["title"]
                .as_str()
                .or_else(|| input["appThread"]["title"].as_str())
                .unwrap_or_default()
                .to_string();
            state.translator.set_thread(&native, &title);
            state.translator.set_model(&model.api_model_id);
            state.translator.set_window(context_window, window);
            state.translator.set_catalog(catalog);
            state.translator.host_mut().push_turn(turn_from(input));
            state.plan_never = input["runtimePolicy"]["interactionMode"] == "plan"
                && input["runtimePolicy"]["approvalPolicy"] == "never";
            state.policy = Some(policy.clone());
            state.last_turn = input.clone();
        }
        // A turn the provider asked for takes up what arrived since the last one.
        if message["createdBy"] == "agent" && message["creationSource"] == "provider" {
            self.translate(|state| {
                state.wake_reported = false;
                Effects {
                    events: state.translator.settle(),
                    ..Effects::default()
                }
            })
            .await;
            let waiting = self.lock().translator.unanswered_wake().map(String::from);
            if let Some(turn) = waiting {
                let inner = Arc::clone(self);
                tokio::spawn(async move {
                    tokio::time::sleep(inner.hooks.limits.wake_turn).await;
                    inner
                        .translate(|state| Effects {
                            events: state.translator.close_unanswered_wake(&turn),
                            ..Effects::default()
                        })
                        .await;
                });
            }
            return Ok(());
        }
        // A plain prompt need not wait for the skills; a later steer may.
        let cwd = text(input, &["runtimePolicy", "cwd"]).to_string();
        let named = claude_skills::has_mention(text(message, &["text"]))
            || message["attachments"]
                .as_array()
                .is_some_and(|attachments| !attachments.is_empty());
        {
            let mut state = self.lock();
            state.turn_cwd = cwd.clone();
            state.turn_skills = Arc::default();
        }
        let skills = if named {
            let skills = self.load_skills(cwd).await;
            self.lock().turn_skills = Arc::clone(&skills);
            skills
        } else {
            let inner = Arc::clone(self);
            tokio::spawn(async move {
                let skills = inner.load_skills(cwd.clone()).await;
                let mut state = inner.lock();
                if state.turn_cwd == cwd {
                    state.turn_skills = skills;
                }
            });
            Arc::default()
        };
        let room = self.lock().translator.attachment_room();
        let resumes = input["resume"] == true;
        let (mut content, mut cost) = if resumes {
            (json!([{ "type": "text", "text": RESUME_PROMPT }]), None)
        } else {
            prompt_content(
                &self.config,
                message,
                model.prompt_effort.as_deref(),
                &skills,
                input["inlineContextLength"].as_u64(),
                room,
            )
            .await?
        };
        let seen = self
            .lock()
            .translator
            .delivered_notes(&input["providerThread"]);
        // A restart continuation sends only its own text.
        let entries = if resumes {
            &Value::Null
        } else {
            &input["appContext"]
        };
        let notes = mcp_apps::add_notes(&mut content, false, entries, &seen);
        if let (Some((_, added)), Some((bytes, _))) = (&notes, cost.as_mut()) {
            *bytes += added;
        }
        // Minted where Node mints it: a running turn is named after its prompt.
        let uuid = (self.hooks.uuid)();
        self.ensure_process(input, &native, &model, &policy).await?;
        let program = self.program()?;
        let prompt = json!({
            "type": "user",
            "message": { "role": "user", "content": content },
            "parent_tool_use_id": null,
            "uuid": uuid,
        });
        if let Some((bytes, pages)) = cost {
            self.lock().translator.reserve(bytes, pages);
        }
        let mut offer = json!({ "type": "prompt.offer", "message": prompt });
        if let Some((digests, _)) = notes {
            offer["appContext"] = digests;
        }
        self.frame_sent(offer).await;
        self.write(&program, &prompt).await
    }
}

impl ClaudeSession {
    pub(super) async fn open(
        config: ProviderConfig,
        hooks: Hooks,
        memory: Arc<Mutex<Memory>>,
        input: &Value,
        events: mpsc::Sender<SessionEvent>,
    ) -> Result<Arc<dyn LiveSession>, LiveError> {
        let session = HostSession {
            thread_id: text(input, &["threadId"]).to_string(),
            provider_session_id: text(input, &["providerSessionId"]).to_string(),
            cwd: text(input, &["runtimePolicy", "cwd"]).to_string(),
            model: text(input, &["modelSelection", "model"]).to_string(),
        };
        let now = format_ms_iso((hooks.clock)());
        let record = json!({
            "id": session.provider_session_id,
            "driver": DRIVER,
            "providerInstanceId": config.instance_id,
            "status": "ready",
            "cwd": session.cwd,
            "model": session.model,
            "capabilities": crate::capabilities::claude_provider_capabilities(),
            "createdAt": now,
            "updatedAt": now,
            "lastError": null,
        });
        // Subagents name their models as the user or Claude does.
        let catalog = (hooks.claude_catalog)().with_custom_models(&config.settings["customModels"]);
        let mut aliases = config.model_aliases.clone();
        for name in catalog.names() {
            let slug = catalog.slug(&name);
            aliases.entry(name).or_insert(slug);
        }
        let host = HostScript::live(hooks.uuid_source(), aliases);
        let translator = ClaudeExactEmitter::live(session.clone(), host, &config.instance_id);
        let inner = Arc::new_cyclic(|me| Inner {
            me: me.clone(),
            state: Mutex::new(State {
                translator,
                stamps: Stamps::new(DRIVER, &config.instance_id),
                live: None,
                requests: HashMap::new(),
                cards: HashMap::new(),
                direct_steer: false,
                moves: HashMap::new(),
                watched: [None; 2],
                grants: HashSet::new(),
                pending_control: HashMap::new(),
                next_control: 0,
                policy: None,
                plan_never: false,
                wake_reported: false,
                turn_cwd: String::new(),
                turn_skills: Arc::default(),
                processes: 0,
                subagents: HashMap::new(),
                last_turn: Value::Null,
                capabilities: HashSet::new(),
                held: None,
            }),
            outcomes: Notify::new(),
            order: tokio::sync::Mutex::new(()),
            memory,
            closing: AtomicBool::new(false),
            activity: Activity::new(),
            record,
            events,
            session,
            hooks,
            config,
        });
        Ok(Arc::new(ClaudeSession { inner }))
    }
}

impl LiveSession for ClaudeSession {
    fn provider_session(&self) -> Value {
        let mut record = self.inner.record.clone();
        // With no process running, the next turn launches one.
        if self.inner.lock().live.is_none() {
            record["startupPhase"] = json!("launch");
        }
        record
    }

    fn ensure_thread<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, Value> {
        Box::pin(async move {
            let inner = &self.inner;
            let native = (inner.hooks.session_id)();
            let now = format_ms_iso((inner.hooks.clock)());
            let mut record = json!({
                "id": ids::provider_thread(DRIVER, &native),
                "driver": DRIVER,
                "providerInstanceId": inner.config.instance_id,
                "providerSessionId": inner.session.provider_session_id,
                "appThreadId": input["threadId"],
                "ownerNodeId": null,
                "nativeThreadRef": { "driver": DRIVER, "nativeId": native, "strength": "strong" },
                "nativeConversationHeadRef": null,
                "status": "idle",
                "firstRunOrdinal": null,
                "lastRunOrdinal": null,
                "handoffIds": [],
                "forkedFrom": null,
                "createdAt": now,
                "updatedAt": now,
            });
            if let Some(title) = input["title"].as_str() {
                record["nativeMetadata"] = json!({ "title": title.trim() });
            }
            Ok(record)
        })
    }

    fn resume_thread<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, Value> {
        Box::pin(async move {
            let inner = &self.inner;
            let stored = &input["providerThread"];
            if let Some(native) = stored["nativeThreadRef"]["nativeId"].as_str() {
                let live = inner
                    .lock()
                    .live
                    .as_ref()
                    .is_some_and(|live| live.native_thread_id == native);
                let environment = claude_launch::instance_environment(&inner.config);
                let forked = inner
                    .pending_fork(stored, native, &environment)
                    .await
                    .is_some();
                if !live && !forked {
                    let history = claude_history::read(&environment, native).await;
                    if history.is_empty() {
                        return Err(LiveError::Invalid(format!(
                            "Claude session {native} has no conversation to resume."
                        )));
                    }
                    inner.memory().opened.insert(native.to_string());
                }
            }
            let mut record = stored.clone();
            record["providerSessionId"] = json!(inner.session.provider_session_id);
            record["status"] = json!("idle");
            record["updatedAt"] = json!(format_ms_iso((inner.hooks.clock)()));
            Ok(record)
        })
    }

    fn mcp_apps(&self) -> Option<&dyn McpApps> {
        Some(self)
    }

    fn start_mcp_sign_in<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, Value> {
        Box::pin(async move { self.inner.start_sign_in(input).await })
    }

    fn complete_mcp_sign_in<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, ()> {
        Box::pin(async move { self.inner.finish_sign_in(input).await })
    }

    fn reconnect_mcp<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, ()> {
        Box::pin(async move { self.inner.reconnect_server(input).await })
    }

    fn fork_thread<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, Value> {
        Box::pin(async move { self.inner.fork(input).await })
    }

    fn set_thread_title<'a>(&'a self, _input: &'a Value) -> LiveFuture<'a, ()> {
        // Claude is told the title when a process starts.
        Box::pin(async { Ok(()) })
    }

    fn start_turn<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, ()> {
        Box::pin(async move { self.inner.start(input).await })
    }

    fn compact_thread<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, ()> {
        Box::pin(async move {
            let mut input = input.clone();
            input["message"]["text"] = json!("/compact");
            self.inner.start(&input).await
        })
    }

    fn applies_model_selection(&self) -> bool {
        true
    }

    fn apply_model_selection<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, ()> {
        Box::pin(async move {
            self.inner.apply_selection(&input["modelSelection"]).await;
            Ok(())
        })
    }

    fn steer_turn<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, ()> {
        Box::pin(async move {
            let inner = &self.inner;
            let program = inner.program()?;
            if !inner.lock().translator.in_turn() {
                return Err(LiveError::Invalid(format!(
                    "Claude provider turn {} is not the active turn.",
                    text(input, &["providerTurnId"])
                )));
            }
            // A skill expands only from a `/name` block, which Claude holds
            // for a turn of its own.
            let typed = text(input, &["message", "text"]);
            if claude_skills::has_mention(typed) {
                let cwd = inner.lock().turn_cwd.clone();
                let skills = inner.load_skills(cwd).await;
                if claude_skills::plan_dispatch(typed, &skills, 0).is_some() {
                    return Err(LiveError::SteerDeclined);
                }
            }
            let effort = inner
                .catalog()
                .compile(&input["modelSelection"])
                .prompt_effort;
            let room = inner.lock().translator.attachment_room();
            let (mut content, mut cost) = prompt_content(
                &inner.config,
                &input["message"],
                effort.as_deref(),
                &Skills::new(),
                None,
                room,
            )
            .await?;
            // Claude holds a slash prompt for its own turn; a path is sent literally.
            let body = text(input, &["message", "text"]).trim();
            let path_like = body.strip_prefix('/').is_some_and(|rest| {
                rest.split(char::is_whitespace)
                    .next()
                    .is_some_and(|word| word.contains('/'))
            });
            // Notes this turn's prompt or an earlier steer carried are not sent again.
            let seen = inner.lock().translator.offered_notes();
            let notes = mcp_apps::add_notes(&mut content, path_like, &input["appContext"], &seen);
            if let (Some((_, added)), Some((bytes, _))) = (&notes, cost.as_mut()) {
                *bytes += added;
            }
            if let Some((bytes, pages)) = cost {
                inner.lock().translator.reserve(bytes, pages);
            }
            let mut prompt = json!({
                "type": "user",
                "message": { "role": "user", "content": content },
                "parent_tool_use_id": null,
                "priority": "next",
                "uuid": super::random_uuid(),
            });
            if path_like {
                prompt["client_composed"] = json!(true);
            }
            // Re-check after awaiting skills and attachments so a steer never runs as an
            // unrequested turn after the active turn or process stream ended.
            let steer_prompt = {
                let mut state = inner.lock();
                let (same_live, stream_ended) = state.live.as_ref().map_or((false, true), |live| {
                    (Arc::ptr_eq(&live.program, &program), live.stream_ended)
                });
                if !can_offer_steer(state.translator.in_turn(), same_live, stream_ended) {
                    return Err(LiveError::SteerDeclined);
                }
                state.translator.host_mut().push_steer(HostSteer {
                    run_id: text(input, &["runId"]).to_string(),
                    provider_turn_id: text(input, &["providerTurnId"]).to_string(),
                    message_id: text(input, &["message", "messageId"]).to_string(),
                    text: text(input, &["message", "text"]).to_string(),
                });
                let message = &input["message"];
                let direct = message["scheduledTaskId"].is_null()
                    && message["createdBy"] == "user"
                    && matches!(message["creationSource"].as_str(), Some("web" | "mobile"));
                state.direct_steer |= direct;
                prompt.clone()
            };
            let mut offer = json!({ "type": "prompt.offer", "message": steer_prompt });
            if let Some((digests, _)) = notes {
                offer["appContext"] = digests;
            }
            inner.frame_sent(offer).await;
            inner.write(&program, &steer_prompt).await?;
            inner.schedule_moves();
            Ok(())
        })
    }

    fn stop_task<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, ()> {
        Box::pin(async move { self.inner.stop_workflow(input).await })
    }

    fn stop_subagent<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, Option<Value>> {
        Box::pin(async move { self.inner.stop_subagent(input).await })
    }

    fn needs_own_turn(&self, text: &str) -> bool {
        let skills = Arc::clone(&self.inner.lock().turn_skills);
        claude_skills::plan_dispatch(text, &skills, 0).is_some()
    }

    fn owes_background_wake(&self) -> bool {
        self.inner.lock().translator.owes_background_wake()
    }

    fn interrupt_turn<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, ()> {
        Box::pin(async move {
            let inner = &self.inner;
            // Stopping what was left running after a turn ends the process.
            if input["requestRuntimeRestart"] == true && !inner.lock().translator.in_turn() {
                let native = text(input, &["providerThread", "nativeThreadRef", "nativeId"]);
                let mine = inner
                    .lock()
                    .live
                    .as_ref()
                    .is_some_and(|live| live.native_thread_id == native);
                if mine {
                    inner.stop_live().await;
                }
                return Ok(());
            }
            let program = inner.program().map_err(|_| {
                LiveError::Invalid(format!(
                    "Claude provider thread {} has no live query.",
                    text(input, &["providerThread", "id"])
                ))
            })?;
            let turn = text(input, &["providerTurnId"]);
            if !turn.is_empty() && !inner.lock().translator.runs_turn(turn) {
                return Err(LiveError::Invalid(format!(
                    "Claude provider turn {turn} is not the active turn."
                )));
            }
            inner.frame_sent(json!({ "type": "query.interrupt" })).await;
            let request = json!({ "subtype": "interrupt" });
            let interrupted = inner.control(&program, request, INTERRUPT_TIMEOUT).await;
            // Node closes the query after an interrupt; ending it settles the turn.
            program.stop(STOP_GRACE).await;
            match interrupted {
                Ok(_) | Err(LiveError::Ended(_)) => Ok(()),
                Err(error) => Err(error),
            }
        })
    }

    fn respond_to_request<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, ()> {
        Box::pin(async move {
            let inner = &self.inner;
            let request = text(input, &["requestId"]).to_string();
            let program = inner.program()?;
            let (control_id, result) = {
                let mut state = inner.lock();
                let Some(permission) = state.requests.get(&request) else {
                    return Err(LiveError::Invalid(format!(
                        "No pending Claude runtime request {request}."
                    )));
                };
                let decision = match permission {
                    Permission::Question { .. } => "",
                    _ => input["decision"].as_str().ok_or_else(|| {
                        LiveError::Invalid(format!(
                            "Claude request {request} requires an approval decision."
                        ))
                    })?,
                };
                let control_id = permission.control_id().to_string();
                let mut grant = None;
                let mut own = None;
                let result = match permission {
                    Permission::Tool {
                        tool_name,
                        tool_use_id,
                        input: asked,
                        suggestions,
                        ..
                    } => permission_result(
                        &ToolAsk {
                            tool_name,
                            tool_use_id,
                            input: asked,
                            suggestions,
                        },
                        decision,
                        input["feedback"].as_str(),
                    ),
                    Permission::Question {
                        tool_use_id,
                        questions,
                        ..
                    } => json!({
                        "behavior": "allow",
                        "updatedInput": {
                            "questions": questions,
                            "answers": answers(&input["answers"]),
                        },
                        "toolUseID": tool_use_id,
                    }),
                    Permission::Elicitation {
                        acceptance,
                        grant: offered,
                        own: ours,
                        ..
                    } => {
                        own = ours.clone();
                        if decision == "acceptForSession" {
                            grant = offered.clone();
                        }
                        if decision == "accept" || decision == "acceptForSession" {
                            acceptance.clone()
                        } else if decision == "cancel" {
                            json!({ "action": "cancel" })
                        } else {
                            json!({ "action": "decline" })
                        }
                    }
                };
                state.requests.remove(&request);
                state.grants.extend(grant);
                if let Some((thread, message)) = own {
                    inner.hooks.mcp.answer_approval_requests(
                        &thread,
                        &message,
                        result["action"] == "accept",
                    );
                }
                (control_id, result)
            };
            inner
                .frame_sent(json!({ "type": "permission.response", "result": result }))
                .await;
            inner
                .write(&program, &control_reply(&json!(control_id), result))
                .await
        })
    }

    fn rollback_thread<'a>(&'a self, input: &'a Value) -> LiveFuture<'a, Value> {
        Box::pin(async move {
            let inner = &self.inner;
            let stored = &input["providerThread"];
            if inner.lock().translator.in_turn() {
                return Err(LiveError::Invalid(format!(
                    "Cannot roll back Claude provider thread {} while a turn is active.",
                    text(stored, &["id"])
                )));
            }
            inner.stop_live().await;
            let cursor = rollback_cursor(input)?;
            let target = &input["target"];
            let now = format_ms_iso((inner.hooks.clock)());
            // A turn rollback without a cursor has nothing native to remove.
            if target["type"] == "thread_start" || cursor.is_some() {
                let environment = claude_launch::instance_environment(&inner.config);
                claude_memory::undo_removed(
                    &environment,
                    text(stored, &["nativeThreadRef", "nativeId"]),
                    stored["nativeConversationHeadRef"]["nativeId"].as_str(),
                    cursor.as_deref(),
                )
                .await;
            }
            if target["type"] == "thread_start" && cursor.is_none() {
                let native = (inner.hooks.session_id)();
                let mut record = stored.clone();
                record["id"] = json!(ids::provider_thread(DRIVER, &native));
                record["nativeThreadRef"] =
                    json!({ "driver": DRIVER, "nativeId": native, "strength": "strong" });
                record["nativeConversationHeadRef"] = Value::Null;
                record["providerSessionId"] = json!(inner.session.provider_session_id);
                record["status"] = json!("idle");
                record["firstRunOrdinal"] = Value::Null;
                record["lastRunOrdinal"] = Value::Null;
                record["createdAt"] = json!(now);
                record["updatedAt"] = json!(now);
                if let Some(record) = record.as_object_mut() {
                    record.remove("nativeMetadata");
                }
                return Ok(json!({
                    "providerThread": record, "messages": [], "runtimeRequests": [],
                }));
            }
            inner.lock().translator.forget_notes();
            let mut record = stored.clone();
            if let Some(metadata) = record["nativeMetadata"].as_object_mut() {
                metadata.remove("claudeDeliveredAppContext");
            }
            record["providerSessionId"] = json!(inner.session.provider_session_id);
            record["nativeConversationHeadRef"] = cursor.map_or(
                Value::Null,
                |id| json!({ "driver": DRIVER, "nativeId": id, "strength": "weak" }),
            );
            record["status"] = json!("idle");
            record["lastRunOrdinal"] = target["appRunOrdinal"].clone();
            record["updatedAt"] = json!(now);
            Ok(json!({ "providerThread": record, "messages": [], "runtimeRequests": [] }))
        })
    }

    fn model_context_window(&self, selection: &Value) -> Option<i64> {
        let catalog = self.inner.catalog();
        catalog.context_window(selection).or_else(|| {
            let model = catalog.compile(selection).api_model_id;
            self.inner.memory().context_windows.get(&model).copied()
        })
    }

    fn has_pending_background_work(&self) -> bool {
        self.inner.lock().translator.has_background_work()
    }

    fn idle_for(&self) -> Option<Duration> {
        let state = self.inner.lock();
        let busy = state.translator.in_turn()
            || !state.requests.is_empty()
            || !state.pending_control.is_empty();
        (!busy).then(|| self.inner.activity.quiet())
    }

    /// A Claude session outlives its processes; the next turn starts one.
    fn ended(&self) -> bool {
        self.inner.closing.load(Ordering::Acquire)
    }

    fn running_processes(&self) -> u32 {
        self.inner
            .lock()
            .live
            .as_ref()
            .map_or(0, |live| live.program.running())
    }

    fn process_id(&self) -> u32 {
        self.inner
            .lock()
            .live
            .as_ref()
            .map_or(0, |live| live.program.pid)
    }

    fn close(&self) -> LiveFuture<'_, ()> {
        Box::pin(async move {
            self.inner.closing.store(true, Ordering::Release);
            self.inner.stop_live().await;
            Ok(())
        })
    }
}

/// `resolveClaudeRollbackResumeSessionAt`: the message the next process resumes at.
/// `resolveClaudeForkUpToMessageId`: the last message a fork at a provider
/// turn keeps; `None` takes the whole thread.
fn fork_point(input: &Value) -> Result<Option<String>, LiveError> {
    let source = &input["sourceProviderThread"];
    let (Some(wanted), Some(turns)) = (
        input["providerTurnId"].as_str(),
        input["sourceProviderTurns"].as_array(),
    ) else {
        return Ok(None);
    };
    let mut turns: Vec<&Value> = turns
        .iter()
        .filter(|turn| turn["providerThreadId"] == source["id"])
        .collect();
    turns.sort_by_key(|turn| turn["ordinal"].as_u64());
    let at = turns
        .iter()
        .position(|turn| turn["id"] == wanted)
        .ok_or_else(|| {
            LiveError::Invalid(format!(
                "Cannot fork Claude thread from provider turn {wanted}: source turn was not found in provider thread {}.",
                text(source, &["id"])
            ))
        })?;
    // Ids Ocean made up name no message of Claude's.
    if let Some(id) = turns[at]["nativeTurnRef"]["nativeId"]
        .as_str()
        .filter(|id| !id.starts_with("turn:"))
    {
        return Ok(Some(id.to_string()));
    }
    // The head marks this turn only when none wrote after it.
    if at + 1 == turns.len() {
        return Ok(source["nativeConversationHeadRef"]["nativeId"]
            .as_str()
            .map(String::from));
    }
    Err(LiveError::Invalid(format!(
        "Cannot fork Claude thread from prior provider turn {wanted}: no SDK assistant message cursor was recorded for that turn."
    )))
}

fn rollback_cursor(input: &Value) -> Result<Option<String>, LiveError> {
    let stored = &input["providerThread"];
    let target = &input["target"];
    if target["type"] != "provider_turn" {
        return Ok(stored["nativeMetadata"]["forkHeadMessageId"]
            .as_str()
            .map(String::from));
    }
    let turn = &target["providerTurn"];
    let native = &turn["nativeTurnRef"];
    // Ids Ocean made up name no message of Claude's.
    let cursor = native["nativeId"]
        .as_str()
        .filter(|id| native["driver"] == DRIVER && !id.starts_with("turn:"));
    if let Some(cursor) = cursor {
        return Ok(Some(cursor.to_string()));
    }
    let ordinal = turn["ordinal"].as_u64().unwrap_or(0);
    let later = input["providerThreadTurns"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|turn| {
            turn["ordinal"].as_u64().unwrap_or(0) > ordinal
                && ["completed", "interrupted", "failed", "cancelled"]
                    .contains(&text(turn, &["status"]))
        });
    if later {
        return Err(LiveError::Invalid(format!(
            "Cannot roll back to provider turn {}: no message cursor was recorded for it.",
            text(turn, &["id"])
        )));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declines_late_steer_after_turn_or_stream_ends() {
        assert!(can_offer_steer(true, true, false));
        assert!(!can_offer_steer(false, true, false));
        assert!(!can_offer_steer(true, false, false));
        assert!(!can_offer_steer(true, true, true));
    }

    #[test]
    fn background_work_key_prefers_environment_labels_and_omits_workspace() {
        let policy = QueryPolicy {
            permission_mode: "default",
            tools: None,
            allowed_tools: Vec::new(),
            allow_dangerously_skip_permissions: false,
            ask: false,
        };
        let a = json!({
            "cwd": "/repo",
            "workspace": { "name": "a" },
            "environmentLabels": { "account": "acct-1" },
            "environment": { "TOKEN": "tok-old" }
        });
        let b = json!({
            "cwd": "/repo",
            "workspace": { "name": "b" },
            "environmentLabels": { "account": "acct-1" },
            "environment": { "TOKEN": "tok-new" }
        });
        let c = json!({
            "cwd": "/repo",
            "environmentLabels": { "account": "acct-2" },
            "environment": { "TOKEN": "tok-new" }
        });
        assert_eq!(
            background_work_policy_key(&None, &policy, &a),
            background_work_policy_key(&None, &policy, &b)
        );
        assert_ne!(
            background_work_policy_key(&None, &policy, &a),
            background_work_policy_key(&None, &policy, &c)
        );
    }

    #[test]
    fn keeps_warm_query_across_automated_wakes_with_suggestions_enabled() {
        assert!(can_reuse_live_process(
            true, false, false, true, false, false, true, false, true, false
        ));
        assert!(!can_reuse_live_process(
            true, false, false, true, false, false, true, false, false, false
        ));
        assert!(can_reuse_live_process(
            true, false, false, true, false, false, true, false, false, true
        ));
        assert!(!can_reuse_live_process(
            true, true, false, true, false, false, true, true, true, true
        ));
        assert!(!can_reuse_live_process(
            true, false, true, true, false, false, true, true, true, false
        ));
        assert!(can_reuse_live_process(
            true, false, true, true, false, false, true, true, true, true
        ));
    }
}
