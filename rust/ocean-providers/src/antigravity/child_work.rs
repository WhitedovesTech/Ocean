//! Antigravity's native subagents, as `AntigravityChildWork.ts`: what a launch
//! says, which child conversations it started, and their transcripts. Also the
//! forwarded child tool calls and edit diffs of `AntigravityProtocol.ts`.

use std::{
    collections::HashMap,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

use rusqlite::{Connection, OpenFlags};
use serde_json::{Map, Value, json};

use super::{
    protocol::{TOOL_TEXT_LIMIT, bound_tool_tail},
    session_files::fields,
};
use crate::acp::subagents::{
    ChildTool, EntryKind, SubagentReport, Transcript, TranscriptEntry, TranscriptRequest,
};

/// The title of a batch whose launch text was never seen.
pub const SUBAGENT_BATCH_TITLE: &str = "Antigravity subagent batch";

const MAX_SWARM_ADD_LAUNCHES: usize = 64;
const MAX_STEP_BYTES: usize = 1024 * 1024;
const MAX_INVOKE_ROWS: usize = 200;
const MAX_SCAN_BYTES: usize = 8 * 1024 * 1024;
const MAX_CHILDREN: usize = 16;
const TRANSCRIPT_BYTE_CAP: u64 = 256 * 1024;
const BATCH_TRANSCRIPT_BYTES: u64 = 512 * 1024;
const STEP_TEXT_CAP: usize = 4_000;
const REASONING_TEXT_CAP: usize = 16_000;
const ASSISTANT_TEXT_CAP: usize = 32_000;

const STEP_METADATA: u64 = 5;
const METADATA_TOOL_CALL: u64 = 4;
const STEP_PLANNER_RESPONSE: u64 = 20;
const PLANNER_TOOL_CALLS: u64 = 7;
const STEP_INVOKE_SUBAGENT: u64 = 143;
const INVOKE_SPECS: u64 = 9;
const INVOKE_RESULTS: u64 = 10;
const INVOKE_SUBAGENT_STEP_TYPE: i64 = 127;
const MAX_MESSAGE_FILES: usize = 8_192;
const MAX_INBOX_DIRECTORY_FILES: usize = 16_384;
const MAX_DETACHED_CHILDREN: usize = 1_024;
const PENDING_REPLY_TAIL_BYTES: u64 = 64 * 1024;
const MAX_DESCENDANT_DEPTH: usize = 4;

fn is_uuid(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (i, &b) in bytes.iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if b != b'-' {
                return false;
            }
        } else if !b.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

/// A conversation or session id that is safe as a folder name.
fn is_native_id(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// `agy acp` forwards concurrent child subagent tool calls onto the root session with
/// `toolCallId = "<childConversationId>:<toolCallId>"`.
pub fn antigravity_child_tool_session_id<'a>(
    tool_call_id: &'a str,
    parent_session_id: &str,
) -> Option<&'a str> {
    let (prefix, suffix) = tool_call_id.split_once(':')?;
    if suffix.trim().is_empty()
        || prefix.eq_ignore_ascii_case(parent_session_id.trim())
        || !is_uuid(prefix)
    {
        return None;
    }
    Some(prefix)
}

pub fn antigravity_swarm_add_child_session_id(tool_call: &Value) -> Option<String> {
    tool_call["rawOutput"]["conversation_id"]
        .as_str()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(String::from)
}

pub fn antigravity_swarm_add_model(tool_call: &Value) -> Option<String> {
    ["rawOutput", "rawInput"].iter().find_map(|side| {
        tool_call[*side]["model"]
            .as_str()
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .map(String::from)
    })
}

/// Extracts an edit diff patch when present on an Antigravity tool call.
pub fn antigravity_edit_patch(raw_input: &Value) -> Option<String> {
    raw_input
        .get("diff")
        .or_else(|| raw_input.get("patch"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

const SUBAGENT_TITLES: [&str; 5] = [
    "Running start_subagent",
    "Run start_subagent?",
    "Running invoke_subagent",
    "Run invoke_subagent?",
    // agy 1.5 auto-approved calls.
    "Run invoke_subagent",
];

/// Whether the call launches a native subagent or a `swarm` worker.
fn launches_subagents(tool_call: &Value) -> bool {
    if !matches!(tool_call["kind"].as_str(), None | Some("other")) {
        return false;
    }
    let meta = &tool_call["_meta"];
    let mcp = meta["is_mcp_tool_call"] == true;
    let title = tool_call["title"].as_str().unwrap_or_default();
    let swarm = meta["antigravity"]["swarm"]["tool"]
        .as_str()
        .filter(|tool| {
            matches!(
                *tool,
                "swarm" | "post_message" | "read_board" | "swarm_wait"
            )
        })
        .or_else(|| {
            let name = title.trim();
            let name = name
                .strip_prefix("Running ")
                .or_else(|| name.strip_prefix("Run "))?;
            let name = name.strip_suffix('?').unwrap_or(name);
            ["swarm", "post_message", "read_board", "swarm_wait"]
                .into_iter()
                .find(|tool| *tool == name)
        });
    match swarm {
        Some(tool) => {
            let action = meta["antigravity"]["swarm"]["action"]
                .as_str()
                .or_else(|| tool_call["rawInput"]["action"].as_str())
                .unwrap_or_default();
            tool == "swarm" && !mcp && action.trim().eq_ignore_ascii_case("add")
        }
        None => !mcp && SUBAGENT_TITLES.contains(&title),
    }
}

struct Launch {
    role: String,
    prompt: String,
}

/// `invoke_subagent` or native `swarm` (`action: "add"`) arguments.
fn launches(input: &Value) -> Option<Vec<Launch>> {
    let one = |entry: &Value| {
        Some(Launch {
            role: entry["Role"].as_str()?.into(),
            prompt: entry["Prompt"].as_str()?.into(),
        })
    };
    // agy 1.5 launches one child per call with a flat input; earlier releases send a batch.
    if let Some(batch) = input["Subagents"]
        .as_array()
        .filter(|list| !list.is_empty())
        .and_then(|list| list.iter().map(one).collect::<Option<Vec<_>>>())
    {
        return Some(batch);
    }
    if let Some(single) = one(input) {
        return Some(vec![single]);
    }
    swarm_launches(input)
}

fn swarm_launches(input: &Value) -> Option<Vec<Launch>> {
    if !input["action"].as_str()?.trim().eq_ignore_ascii_case("add") {
        return None;
    }
    let field = |name: &str| input[name].as_str().unwrap_or_default().trim();
    let name = field("name");
    let name = name.strip_prefix('@').unwrap_or(name);
    let brief = field("brief");
    let tasks: Vec<&str> = input["tasks"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|task| task.as_str().unwrap_or_default().trim())
        .collect();
    let requested = input["n"].as_f64().map_or(0, |n| n.max(0.0) as usize);
    let count = tasks.len().max(requested).clamp(1, MAX_SWARM_ADD_LAUNCHES);
    let role = field("role");
    let suffix = if role.is_empty() || input["role"] == "worker" {
        String::new()
    } else {
        format!(" ({role})")
    };
    Some(
        (0..count)
            .map(|index| {
                let task = tasks.get(index).copied().unwrap_or_default();
                let prompt = if !brief.is_empty() && !task.is_empty() {
                    format!("{brief}\n\n{task}")
                } else if task.is_empty() {
                    brief.into()
                } else {
                    task.into()
                };
                let number = if count == 1 {
                    String::new()
                } else {
                    format!("{}", index + 1)
                };
                let role = match (name.is_empty(), count) {
                    (false, 1) => format!("@{name}{suffix}"),
                    (false, _) => format!("@{name}-{number}{suffix}"),
                    (true, 1) => format!("Swarm worker{suffix}"),
                    (true, _) => format!("Swarm worker {number}{suffix}"),
                };
                Launch { role, prompt }
            })
            .collect(),
    )
}

/// The batch's title and prompt. A record is matched against this exact text.
fn describe(launches: &[Launch]) -> (String, String) {
    if let [only] = launches {
        return (only.role.clone(), only.prompt.clone());
    }
    let join = |part: &dyn Fn(&Launch) -> String, with: &str| {
        launches.iter().map(part).collect::<Vec<_>>().join(with)
    };
    (
        join(&|launch| launch.role.clone(), ", "),
        join(
            &|launch| format!("{}\n{}", launch.role, launch.prompt),
            "\n\n",
        ),
    )
}

fn bounded(launches: Vec<Launch>) -> Vec<Launch> {
    launches
        .into_iter()
        .map(|launch| Launch {
            role: bound_tool_tail(&launch.role, TOOL_TEXT_LIMIT),
            prompt: bound_tool_tail(&launch.prompt, TOOL_TEXT_LIMIT),
        })
        .collect()
}

/// What a tool call says about the subagents it launches. Native subagent tools
/// report no child session ids, so the children stay read-only.
pub fn antigravity_subagent_report(tool_call: &Value) -> Option<SubagentReport> {
    if !launches_subagents(tool_call) {
        return None;
    }
    let status = match tool_call["status"].as_str() {
        Some("failed") => "failed",
        Some("pending") => "pending",
        _ => "running",
    };
    let described = launches(&tool_call["rawInput"]).map(|found| describe(&bounded(found)));
    let output = tool_call["rawOutput"]
        .as_str()
        .map(str::trim)
        .filter(|output| !output.is_empty())
        .map(|output| bound_tool_tail(output, TOOL_TEXT_LIMIT));
    let (title, prompt) = match described {
        Some((title, prompt)) => (title, prompt),
        None => (
            SUBAGENT_BATCH_TITLE.into(),
            output
                .clone()
                .or_else(|| tool_call["title"].as_str().map(String::from))
                .unwrap_or_else(|| SUBAGENT_BATCH_TITLE.into()),
        ),
    };
    Some(SubagentReport {
        task_id: tool_call["toolCallId"].as_str()?.into(),
        prompt,
        title,
        model: antigravity_swarm_add_model(tool_call),
        status,
        child_session_id: antigravity_swarm_add_child_session_id(tool_call),
        result: output.filter(|_| status == "failed"),
    })
}

struct Child {
    conversation_id: String,
    /// Where the record says the transcript is.
    log_uri: Option<String>,
}

struct InvokeRecord {
    tool_call_id: Option<String>,
    launches: Vec<Launch>,
    children: Vec<Child>,
}

fn field(message: &[u8], number: u64) -> Option<&[u8]> {
    fields(message)?
        .into_iter()
        .find_map(|(found, value)| (found == number).then_some(value))
}

fn repeated(message: &[u8], number: u64) -> Vec<&[u8]> {
    fields(message)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(found, value)| (found == number).then_some(value))
        .collect()
}

fn string(message: &[u8], number: u64) -> Option<String> {
    String::from_utf8(field(message, number)?.to_vec()).ok()
}

/// `None` for a step that cannot be read, so it never counts as proof.
fn invoke_record(payload: &[u8]) -> Option<InvokeRecord> {
    let invoke = field(payload, STEP_INVOKE_SUBAGENT)?;
    let children: Vec<Child> = repeated(invoke, INVOKE_RESULTS)
        .into_iter()
        .map(|result| Child {
            conversation_id: string(result, 1).unwrap_or_default(),
            log_uri: Some(string(result, 2).unwrap_or_default()),
        })
        .collect();
    if !children
        .iter()
        .all(|child| is_native_id(&child.conversation_id))
    {
        return None;
    }
    Some(InvokeRecord {
        tool_call_id: field(payload, STEP_METADATA)
            .and_then(|metadata| field(metadata, METADATA_TOOL_CALL))
            .and_then(|call| string(call, 1)),
        launches: repeated(invoke, INVOKE_SPECS)
            .into_iter()
            .map(|spec| Launch {
                role: string(spec, 2).unwrap_or_default(),
                prompt: string(spec, 3).unwrap_or_default(),
            })
            .collect(),
        children,
    })
}

/// The ids of the `invoke_subagent` calls of the planner step at `idx`.
fn planner_call_ids(database: &Connection, idx: i64) -> Option<Vec<String>> {
    let payload: Vec<u8> = database
        .query_row(
            "SELECT step_payload FROM steps WHERE idx = ?1 AND step_format = 0 AND length(step_payload) <= ?2",
            rusqlite::params![idx, MAX_STEP_BYTES as i64],
            |row| row.get(0),
        )
        .ok()?;
    let Some(planner) = field(&payload, STEP_PLANNER_RESPONSE) else {
        return fields(&payload).map(|_| Vec::new());
    };
    Some(
        repeated(planner, PLANNER_TOOL_CALLS)
            .into_iter()
            .filter(|call| string(call, 2).as_deref() == Some("invoke_subagent"))
            .filter_map(|call| string(call, 1))
            .collect(),
    )
}

fn complete(record: InvokeRecord) -> Option<InvokeRecord> {
    (record.launches.len() == record.children.len() && record.children.len() <= MAX_CHILDREN)
        .then_some(record)
}

/// Auto-approved calls carry `<sessionId>:<plannerStep>`; the record with that planner call's id
/// is the proof. Permission prompts carry a random id, so the launch text must match one record
/// no auto-approved sibling claims, and no sibling may share the text.
fn find_invoke_record(database: &Connection, request: &TranscriptRequest) -> Option<InvokeRecord> {
    let planner_index = |task_id: &str| -> Option<i64> {
        let (session, step) = task_id.rsplit_once(':')?;
        if session.is_empty() || step.is_empty() || !step.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        Some(if session == request.root_session_id {
            step.parse().unwrap_or(-1)
        } else {
            -1
        })
    };
    if let Some(index) = planner_index(&request.task_id) {
        if index < 0 {
            return None;
        }
        let ids = planner_call_ids(database, index)?;
        let [call_id] = ids.as_slice() else {
            return None;
        };
        // The record follows the planner step that issued the call.
        let mut statement = database
            .prepare("SELECT length(step_payload), CASE WHEN length(step_payload) <= ?1 THEN step_payload END FROM steps WHERE step_type = ?2 AND step_format = 0 AND idx > ?3 ORDER BY idx")
            .ok()?;
        let mut rows = statement
            .query(rusqlite::params![
                MAX_STEP_BYTES as i64,
                INVOKE_SUBAGENT_STEP_TYPE,
                index
            ])
            .ok()?;
        let (mut count, mut total) = (0, 0usize);
        while let Ok(Some(row)) = rows.next() {
            let size = row.get::<_, Option<i64>>(0).ok()?.unwrap_or(0) as usize;
            count += 1;
            total += size;
            if count > MAX_INVOKE_ROWS || size > MAX_STEP_BYTES || total > MAX_SCAN_BYTES {
                return None;
            }
            let payload = row.get::<_, Option<Vec<u8>>>(1).ok()?;
            if let Some(record) = payload.as_deref().and_then(invoke_record)
                && record.tool_call_id.as_ref() == Some(call_id)
            {
                return complete(record);
            }
        }
        return None;
    }
    let (rows, bytes, largest, other): (i64, i64, i64, i64) = database
        .query_row(
            "SELECT count(*), coalesce(sum(length(step_payload)), 0), coalesce(max(length(step_payload)), 0), coalesce(sum(step_format != 0), 0) FROM steps WHERE step_type = ?1",
            [INVOKE_SUBAGENT_STEP_TYPE],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .ok()?;
    if request
        .siblings
        .iter()
        .any(|sibling| sibling.title == request.title && sibling.prompt == request.prompt)
        || rows as usize > MAX_INVOKE_ROWS
        || bytes as usize > MAX_SCAN_BYTES
        || largest as usize > MAX_STEP_BYTES
        || other > 0
    {
        return None;
    }
    let cut = |text: &str| text.contains("[Earlier output truncated]");
    let mut claimed = Vec::new();
    for sibling in &request.siblings {
        match planner_index(&sibling.task_id) {
            // A sibling whose launch text is missing, or cut under the same roles, or
            // whose planner step is unreadable, cannot be ruled out.
            None => {
                if sibling.title == SUBAGENT_BATCH_TITLE
                    || cut(&sibling.title)
                    || (cut(&sibling.prompt) && sibling.title == request.title)
                {
                    return None;
                }
            }
            Some(index) if index < 0 => {}
            Some(index) => {
                let ids = planner_call_ids(database, index).filter(|ids| !ids.is_empty())?;
                claimed.extend(ids);
            }
        }
    }
    let mut statement = database
        .prepare("SELECT step_payload FROM steps WHERE step_type = ?1 ORDER BY idx")
        .ok()?;
    let mut found = statement.query([INVOKE_SUBAGENT_STEP_TYPE]).ok()?;
    let mut matches = Vec::new();
    while let Ok(Some(row)) = found.next() {
        // An unreadable record could be an identical launch, so uniqueness is unproven.
        let record = invoke_record(&row.get::<_, Vec<u8>>(0).ok()?)?;
        if record
            .tool_call_id
            .as_ref()
            .is_some_and(|id| claimed.contains(id))
        {
            continue;
        }
        // The launch was stored from the bounded tool payload, so bound the record alike.
        let (title, prompt) = describe(&bounded(
            record
                .launches
                .iter()
                .map(|launch| Launch {
                    role: launch.role.clone(),
                    prompt: launch.prompt.clone(),
                })
                .collect(),
        ));
        if title == request.title && prompt == request.prompt {
            matches.push(record);
        }
    }
    let record = matches.pop().filter(|_| matches.is_empty())?;
    complete(record)
}

/// An entry under the canonical profile at its literal path: every component
/// exists with the expected type and none is a link, which could point at
/// another child's transcript.
fn managed_path(root: &Path, segments: &[&str], file: bool) -> Option<PathBuf> {
    let mut current = root.to_path_buf();
    for (index, segment) in segments.iter().enumerate() {
        current.push(segment);
        let found = std::fs::symlink_metadata(&current).ok()?;
        let wants_file = file && index + 1 == segments.len();
        if found.file_type().is_symlink()
            || (wants_file && !found.is_file())
            || (!wants_file && !found.is_dir())
        {
            return None;
        }
    }
    (std::fs::canonicalize(&current).ok()? == current).then_some(current)
}

// agy 1.5 children outlive their launch call. Their records, under the
// parent's and their own `brain/<id>/.system_generated`, say which still work.

/// A file of a managed folder, read without following a link.
fn small_file(path: &Path) -> Option<String> {
    let found = std::fs::symlink_metadata(path).ok()?;
    if found.file_type().is_symlink() || !found.is_file() || found.len() > MAX_STEP_BYTES as u64 {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

fn generated<'a>(conversation: &'a str, rest: &[&'a str]) -> Vec<&'a str> {
    let mut segments = vec![
        "antigravity-acp",
        "brain",
        conversation,
        ".system_generated",
    ];
    segments.extend_from_slice(rest);
    segments
}

fn file_names(folder: &Path) -> Option<Vec<String>> {
    std::fs::read_dir(folder)
        .ok()?
        .map(|entry| entry.ok().map(|entry| entry.file_name().into_string().ok()))
        .collect::<Option<Vec<_>>>()
        .map(|names| names.into_iter().flatten().collect())
}

fn inbox_message(text: &str) -> Option<Value> {
    serde_json::from_str::<Value>(text)
        .ok()
        .filter(|message| message["sender"].is_string())
}

/// A conversation's inbox. `None` past a bound or on a file that cannot be
/// read, so nothing is proven.
fn read_inbox(root: &Path, conversation: &str) -> Option<Vec<Value>> {
    let Some(folder) = managed_path(root, &generated(conversation, &["messages"]), false) else {
        return Some(Vec::new());
    };
    // `read.json` is the runtime's read receipts, not a message.
    let names: Vec<String> = file_names(&folder)?
        .into_iter()
        .filter(|name| name.ends_with(".json") && name != "read.json")
        .collect();
    if names.len() > MAX_MESSAGE_FILES {
        return None;
    }
    names
        .iter()
        .map(|name| inbox_message(&small_file(&folder.join(name))?))
        .collect()
}

fn detached_child_ids(root: &Path, session: &str) -> Option<Vec<String>> {
    let folder = managed_path(root, &generated(session, &["subagents"]), false)?;
    let ids: Vec<String> = file_names(&folder)?
        .into_iter()
        .filter_map(|name| name.strip_suffix(".json").map(String::from))
        .filter(|id| is_native_id(id))
        .collect();
    (ids.len() <= MAX_DETACHED_CHILDREN).then_some(ids)
}

fn detached_record(root: &Path, session: &str, child: &str) -> Option<Value> {
    let file = format!("{child}.json");
    let path = managed_path(root, &generated(session, &["subagents", &file]), true)?;
    let record: Value = serde_json::from_str(&small_file(&path)?).ok()?;
    let owner = record["conversationId"].as_str();
    (record.is_object() && owner.is_none_or(|owner| owner == child)).then_some(record)
}

/// The parent's launching call a child's inbox message carries.
fn launch_call<'a>(message: &'a Value, session: &str) -> Option<&'a Value> {
    let tool = &message["sourceMetadata"]["tool"];
    let call = &tool["toolCall"];
    (message["sender"] == session
        && tool["conversationId"]
            .as_str()
            .is_none_or(|from| from == session)
        && matches!(call["name"].as_str(), Some("invoke_subagent" | "swarm"))
        && call["id"].is_string())
    .then_some(call)
}

fn message_time(message: &Value) -> Option<i64> {
    let at = message["timestamp"].as_str()?;
    chrono::DateTime::parse_from_rfc3339(at)
        .ok()
        .map(|at| at.timestamp_millis())
}

/// The latest report per child in the parent's inbox (an undated one counts as
/// the latest), and when `agy` last said it stopped all subagents.
struct ParentInbox {
    reported: HashMap<String, i64>,
    stopped_at: Option<i64>,
}

fn parent_inbox(root: &Path, session: &str) -> Option<ParentInbox> {
    let mut inbox = ParentInbox {
        reported: HashMap::new(),
        stopped_at: None,
    };
    for message in read_inbox(root, session)? {
        // A child that ends its turn without `send_message` is reported by the
        // runtime's "has gone idle" notice, which names it in its metadata.
        let system = message["sender"] == "system";
        let child = if system {
            message["sourceMetadata"]["conversationId"].as_str()
        } else {
            message["sender"].as_str()
        };
        let time = message_time(&message);
        if let Some(child) = child {
            let latest = inbox.reported.entry(child.into()).or_insert(i64::MIN);
            *latest = (*latest).max(time.unwrap_or(i64::MAX));
        }
        let content = message["content"].as_str().unwrap_or_default();
        // A child's idle report quotes its reply, so only a notice naming no child counts.
        let stop = system
            && child.is_none()
            && content.starts_with("[Notice]")
            && [
                "stopped due to server restart",
                "stopped due to user force cancellation",
            ]
            .iter()
            .any(|reason| content.contains(reason));
        if stop && let Some(time) = time {
            inbox.stopped_at = inbox.stopped_at.max(Some(time));
        }
    }
    Some(inbox)
}

/// A reported child is at work again once an agent above it writes to it.
fn instructed_since_report(
    inbox: &ParentInbox,
    child: &str,
    messages: &[Value],
    ancestors: &[&str],
) -> bool {
    let Some(last) = inbox.reported.get(child) else {
        return true;
    };
    messages.iter().any(|message| {
        message["sender"]
            .as_str()
            .is_some_and(|sender| ancestors.contains(&sender))
            && message_time(message).unwrap_or(i64::MIN) > *last
    })
}

/// A reported child may only have sent an interim update while its own
/// subagents still work.
fn has_descendant_at_work(root: &Path, ancestors: &[&str]) -> bool {
    let Some(parent) = ancestors.last() else {
        return false;
    };
    if ancestors.len() > MAX_DESCENDANT_DEPTH {
        return false;
    }
    let Some(children) = detached_child_ids(root, parent).filter(|found| !found.is_empty()) else {
        return false;
    };
    let mut inbox = None;
    for child in &children {
        let Some(record) = detached_record(root, parent, child) else {
            continue;
        };
        if record["state"] == "SUBAGENT_STATE_KILLED" {
            continue;
        }
        if inbox.is_none() {
            inbox = parent_inbox(root, parent);
        }
        let Some(inbox) = &inbox else {
            return false;
        };
        let Some(messages) = read_inbox(root, child) else {
            continue;
        };
        let mut chain = ancestors.to_vec();
        chain.push(child);
        let working = instructed_since_report(inbox, child, &messages, ancestors)
            || has_descendant_at_work(root, &chain);
        if working && !stopped_by_notice(root, child, &messages, inbox.stopped_at) {
            return true;
        }
    }
    false
}

/// The newest step of a conversation's transcript.
fn last_step(root: &Path, conversation: &str) -> Option<Value> {
    let path = managed_path(
        root,
        &generated(conversation, &["logs", "transcript.jsonl"]),
        true,
    )?;
    let mut file = std::fs::File::open(path).ok()?;
    let size = file.metadata().ok()?.len();
    for cap in [PENDING_REPLY_TAIL_BYTES, TRANSCRIPT_BYTE_CAP] {
        let start = size.saturating_sub(cap);
        file.seek(SeekFrom::Start(start)).ok()?;
        let mut bytes = Vec::new();
        (&mut file)
            .take(size - start)
            .read_to_end(&mut bytes)
            .ok()?;
        while matches!(bytes.last(), Some(b'\n' | b'\r')) {
            bytes.pop();
        }
        if bytes.is_empty() {
            if start == 0 {
                return None;
            }
            continue;
        }
        let newline = bytes.iter().rposition(|b| *b == b'\n');
        if newline.is_none() && start > 0 {
            continue;
        }
        let line = &bytes[newline.map_or(0, |at| at + 1)..];
        return serde_json::from_slice::<Value>(line)
            .ok()
            .filter(|step| step["step_index"].as_u64().is_some() && step["type"].is_string());
    }
    None
}

/// Whether a high-priority message waits unread; `None` when the inbox cannot
/// be read in full.
fn unread_waking_message(root: &Path, conversation: &str) -> Option<bool> {
    let Some(folder) = managed_path(root, &generated(conversation, &["messages"]), false) else {
        return Some(false);
    };
    let entries = file_names(&folder)?;
    let names: Vec<&String> = entries
        .iter()
        .filter(|name| name.ends_with(".json") && *name != "read.json")
        .collect();
    if names.is_empty() {
        return Some(false);
    }
    if names.len() > MAX_INBOX_DIRECTORY_FILES {
        return None;
    }
    let receipts: HashMap<String, bool> = if entries.iter().any(|name| name == "read.json") {
        serde_json::from_str(&small_file(&folder.join("read.json"))?).ok()?
    } else {
        HashMap::new()
    };
    let read = |id: &str| receipts.get(id) == Some(&true);
    let unread: Vec<&String> = names
        .into_iter()
        .filter(|name| !read(name.trim_end_matches(".json")))
        .collect();
    if unread.is_empty() {
        return Some(false);
    }
    if unread.len() > MAX_MESSAGE_FILES {
        return None;
    }
    let mut unreadable = false;
    for name in unread {
        let message = small_file(&folder.join(name))
            .and_then(|text| serde_json::from_str::<Value>(&text).ok());
        let Some(message) = message else {
            unreadable = true;
            continue;
        };
        if message["id"].as_str().is_some_and(read) {
            continue;
        }
        if message["priority"] == "MESSAGE_PRIORITY_HIGH" {
            return Some(true);
        }
    }
    (!unreadable).then_some(false)
}

/// `agy` keeps a stopped child alive and resumes it only on a waking message.
/// So it is stopped when its newest step predates the stop notice and nothing
/// woke it since.
fn stopped_by_notice(
    root: &Path,
    child: &str,
    messages: &[Value],
    stopped_at: Option<i64>,
) -> bool {
    let Some(stopped_at) = stopped_at else {
        return false;
    };
    // `created_at` has whole seconds: a step in the notice's second stays at work.
    let second = stopped_at.div_euclid(1_000) * 1_000;
    let woken = messages.iter().any(|message| {
        message["priority"] != "MESSAGE_PRIORITY_LOW"
            && message_time(message).unwrap_or(i64::MAX) >= second
    });
    if woken {
        return false;
    }
    let Some(step) = last_step(root, child) else {
        return false;
    };
    let at = step["created_at"]
        .as_str()
        .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok());
    if at.is_none_or(|at| at.timestamp_millis() >= second) {
        return false;
    }
    if unread_waking_message(root, child) != Some(false) {
        return false;
    }
    // A wake taken between the two reads leaves no unread message but adds a step.
    last_step(root, child).is_some_and(|after| {
        ["step_index", "type", "status"]
            .iter()
            .all(|key| after[*key] == step[*key])
    })
}

/// Whether `agy` has a waking message queued, or already read one it has not
/// answered. False when the records cannot say.
pub fn antigravity_has_pending_reply(profile: &Path, session: &str) -> bool {
    let read = || -> Option<bool> {
        if !is_native_id(session) {
            return None;
        }
        let root = std::fs::canonicalize(profile).ok()?;
        if unread_waking_message(&root, session) == Some(true) {
            return Some(true);
        }
        let step = last_step(&root, session)?;
        Some(
            step["type"] == "SYSTEM_MESSAGE"
                && step["content"].as_str().is_none_or(|content| {
                    content.contains("priority=MESSAGE_PRIORITY_HIGH")
                        || !content.contains("priority=MESSAGE_PRIORITY_LOW")
                }),
        )
    };
    read().unwrap_or(false)
}

/// The session's detached children still at work, each with its inbox; `None`
/// when the records cannot say.
fn detached_at_work(root: &Path, session: &str) -> Option<Vec<Vec<Value>>> {
    let children = detached_child_ids(root, session)?;
    let inbox = parent_inbox(root, session)?;
    let mut at_work = Vec::new();
    for child in &children {
        // A killed child never reports.
        if detached_record(root, session, child)
            .is_some_and(|record| record["state"] == "SUBAGENT_STATE_KILLED")
        {
            continue;
        }
        let Some(messages) = read_inbox(root, child) else {
            continue;
        };
        if inbox.reported.contains_key(child)
            && !instructed_since_report(&inbox, child, &messages, &[session])
            && !has_descendant_at_work(root, &[session, child])
        {
            continue;
        }
        if stopped_by_notice(root, child, &messages, inbox.stopped_at) {
            continue;
        }
        at_work.push(messages);
    }
    Some(at_work)
}

/// Whether any detached child of the session is still at work.
pub fn antigravity_has_child_at_work(profile: &Path, session: &str) -> bool {
    is_native_id(session)
        && std::fs::canonicalize(profile)
            .ok()
            .and_then(|root| detached_at_work(&root, session))
            .is_some_and(|at_work| !at_work.is_empty())
}

/// Which of these launching calls still have a detached child at work. Empty
/// when the records prove nothing.
// ponytail: swarm rosters (`swarm/members.json`), parked workers and adopting
// an earlier run's children are not read yet.
pub fn antigravity_children_at_work(
    profile: &Path,
    session: &str,
    calls: &[String],
) -> Vec<String> {
    let read = || -> Option<Vec<String>> {
        if !is_native_id(session) || calls.is_empty() {
            return None;
        }
        let root = std::fs::canonicalize(profile).ok()?;
        let mut at_work = Vec::new();
        for messages in detached_at_work(&root, session)? {
            for message in &messages {
                let Some(call) = launch_call(message, session) else {
                    continue;
                };
                if call["name"] == "swarm" {
                    continue;
                }
                if let Some(id) = call["id"].as_str()
                    && calls.iter().any(|known| known == id)
                    && !at_work.iter().any(|known| known == id)
                {
                    at_work.push(id.to_string());
                }
            }
        }
        Some(at_work)
    };
    read().unwrap_or_default()
}

/// The record of a detached launch: the child's own inbox carries the parent's
/// launching call.
fn detached_invoke_record(root: &Path, session: &str, task_id: &str) -> Option<InvokeRecord> {
    let mut found: Vec<(bool, Launch, String)> = Vec::new();
    for child in detached_child_ids(root, session)? {
        // An unreadable sibling inbox could also claim the call, so nothing is proven.
        let messages = read_inbox(root, &child)?;
        let Some((message, call)) = messages.iter().find_map(|message| {
            launch_call(message, session)
                .filter(|call| call["id"] == task_id)
                .map(|call| (message, call))
        }) else {
            continue;
        };
        let record = detached_record(root, session, &child)?;
        let swarm = call["name"] == "swarm";
        let parsed = call["argumentsJson"]
            .as_str()
            .and_then(|text| serde_json::from_str::<Value>(text).ok());
        let mut asked = parsed
            .as_ref()
            .and_then(launches)
            .unwrap_or_default()
            .into_iter();
        let role = record["subagentDescriptor"]["role"]
            .as_str()
            .unwrap_or_default();
        let label = role
            .trim()
            .strip_prefix("Swarm Worker (")
            .and_then(|rest| rest.strip_suffix(')'))
            .filter(|name| !name.is_empty())
            .map(|name| format!("@{}", name.trim()));
        let content = message["content"].as_str();
        let launch = match &label {
            Some(label) if swarm => Some(
                asked
                    .find(|launch| launch.role.starts_with(label.as_str()))
                    .unwrap_or_else(|| Launch {
                        role: label.clone(),
                        prompt: content.map(String::from).unwrap_or_else(|| {
                            parsed
                                .as_ref()
                                .and_then(launches)
                                .and_then(|all| all.into_iter().next())
                                .map(|first| first.prompt)
                                .unwrap_or_default()
                        }),
                    }),
            ),
            _ => asked.next(),
        };
        let launch = launch.unwrap_or_else(|| Launch {
            role: label.unwrap_or_else(|| role.into()),
            prompt: content.unwrap_or_default().into(),
        });
        found.push((swarm, launch, child));
    }
    // One swarm call can add several workers; anything else must be one match.
    if found.is_empty() || (found.len() > 1 && !found.iter().all(|(swarm, ..)| *swarm)) {
        return None;
    }
    found.sort_by_key(|(_, launch, _)| {
        let number = launch
            .role
            .rsplit(|c: char| !c.is_ascii_digit())
            .next()
            .and_then(|digits| digits.parse::<u64>().ok());
        (number, launch.role.clone())
    });
    let mut record = InvokeRecord {
        tool_call_id: Some(task_id.into()),
        launches: Vec::new(),
        children: Vec::new(),
    };
    for (_, launch, child) in found {
        record.launches.push(launch);
        record.children.push(Child {
            conversation_id: child,
            log_uri: None,
        });
    }
    Some(record)
}

fn invoke_record_of(root: &Path, request: &TranscriptRequest) -> Option<InvokeRecord> {
    if let Some(record) = detached_invoke_record(root, &request.root_session_id, &request.task_id) {
        return Some(record);
    }
    if let Some(child) = request
        .child_session_id
        .as_deref()
        .filter(|id| is_native_id(id))
    {
        return Some(InvokeRecord {
            tool_call_id: Some(request.task_id.clone()),
            launches: vec![Launch {
                role: request.title.clone(),
                prompt: request.prompt.clone(),
            }],
            children: vec![Child {
                conversation_id: child.into(),
                log_uri: None,
            }],
        });
    }
    let file = format!("{}.db", request.root_session_id);
    let database = managed_path(root, &["antigravity-acp", "conversations", &file], true)?;
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let database = Connection::open_with_flags(database, flags).ok()?;
    let _ = database.busy_timeout(std::time::Duration::from_millis(100));
    find_invoke_record(&database, request)
}

/// The tail of the transcript at the child's own path, and whether its start was cut.
fn transcript_tail(root: &Path, child: &Child, cap: u64) -> Option<(String, bool)> {
    let path = managed_path(
        root,
        &[
            "antigravity-acp",
            "brain",
            &child.conversation_id,
            ".system_generated",
            "logs",
            "transcript.jsonl",
        ],
        true,
    )?;
    if let Some(uri) = &child.log_uri {
        let named = url::Url::parse(uri).ok()?.to_file_path().ok()?;
        if std::fs::canonicalize(named).ok()? != path {
            return None;
        }
    }
    let mut file = std::fs::File::open(&path).ok()?;
    let size = file.metadata().ok()?.len();
    let start = size.saturating_sub(cap);
    // One extra byte tells whether the kept tail starts on a line boundary.
    let from = start.saturating_sub(1);
    file.seek(SeekFrom::Start(from)).ok()?;
    let mut bytes = Vec::new();
    file.take(size - from).read_to_end(&mut bytes).ok()?;
    let line = if start > 0 {
        match bytes.iter().position(|b| *b == b'\n') {
            Some(newline) => newline + 1,
            None => return Some((String::new(), true)),
        }
    } else {
        0
    };
    Some((
        String::from_utf8_lossy(&bytes[line..]).into_owned(),
        start > 0,
    ))
}

fn capped(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.into(),
    }
}

fn step_type(step: &Value) -> &str {
    step["type"].as_str().unwrap_or_default()
}

fn step_status(step: &Value) -> String {
    step["status"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_uppercase()
}

fn content(step: &Value) -> &str {
    step["content"].as_str().unwrap_or_default().trim()
}

fn is_tool_result(step: &Value) -> bool {
    !matches!(
        step_type(step),
        "PLANNER_RESPONSE" | "SYSTEM_MESSAGE" | "USER_INPUT" | "CHECKPOINT" | "ERROR_MESSAGE"
    )
}

/// Whether a step the runtime cut in the middle is the envelope around the launch prompt.
fn is_cut_launch_envelope(step: &Value, prompt: &str) -> bool {
    let cut = step["truncated_fields"]
        .as_array()
        .is_some_and(|fields| fields.iter().any(|field| field == "content"));
    let Some(text) = step["content"].as_str().filter(|_| cut) else {
        return false;
    };
    let Some((head, tail)) = text.split_once("<truncated ") else {
        return false;
    };
    let Some((size, tail)) = tail.split_once(" bytes>") else {
        return false;
    };
    if size.is_empty() || !size.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    // The probes stay clear of the cut edge, where a character may be split.
    let head: Vec<char> = head.trim_end().chars().collect();
    let head = &head[..head.len().saturating_sub(4)];
    let head: String = head[head.len().saturating_sub(64)..].iter().collect();
    let tail: String = tail.trim_start().chars().skip(4).take(64).collect();
    head.chars().count() == 64
        && tail.chars().count() == 64
        && prompt.contains(&head)
        && prompt.contains(&tail)
}

/// The first step after the runtime's opening messages that end with the launch
/// prompt the view already shows.
fn after_opening(steps: &[Value], prompt: &str) -> usize {
    if steps.first().is_none_or(|step| step["step_index"] != 0) {
        return 0;
    }
    if prompt.is_empty() {
        return usize::from(step_type(&steps[0]) == "SYSTEM_MESSAGE");
    }
    // A swarm worker's task and brief come in another order than the launch text.
    let parts: Vec<&str> = prompt
        .split("\n\n")
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    for (index, step) in steps.iter().enumerate() {
        match step_type(step) {
            "CHECKPOINT" => continue,
            "SYSTEM_MESSAGE" => {}
            _ => return 0,
        }
        let text = step["content"].as_str().unwrap_or_default();
        if parts.iter().all(|part| text.contains(part)) || is_cut_launch_envelope(step, prompt) {
            return index + 1;
        }
    }
    0
}

/// The body another agent sent, from a `<SYSTEM_MESSAGE>[Message] ... content=` step.
fn delivered_message(text: &str) -> Option<String> {
    let inner = text
        .match_indices("<SYSTEM_MESSAGE>")
        .find_map(|(open, tag)| {
            let rest = &text[open + tag.len()..];
            let body = rest.trim_start();
            let space = &rest[..rest.len() - body.len()];
            (space.contains('\n') && body.starts_with("[Message]")).then(|| {
                body.split_once("</SYSTEM_MESSAGE>")
                    .map_or(body, |(before, _)| before)
                    .trim()
            })
        })
        .or_else(|| {
            text.trim_start()
                .starts_with("[Message]")
                .then(|| text.trim())
        })?;
    let (_, body) = inner.split_once(" content=")?;
    Some(body.trim().to_string()).filter(|body| !body.is_empty())
}

/// A tool's output without the runtime's `Created At:` header lines.
fn result_text(step: &Value) -> Option<String> {
    let text = step["content"].as_str()?;
    let kept: Vec<&str> = text
        .lines()
        .skip_while(|line| {
            line.strip_prefix("Created At:")
                .or_else(|| line.strip_prefix("Completed At:"))
                .is_some_and(|rest| rest.starts_with(char::is_whitespace))
        })
        .collect();
    Some(kept.join("\n").trim().to_string()).filter(|kept| !kept.is_empty())
}

/// The runtime records each tool argument as JSON text.
fn arguments(args: &Value) -> Value {
    match args.as_object() {
        Some(entries) => Value::Object(
            entries
                .iter()
                .map(|(key, value)| {
                    let decoded = value
                        .as_str()
                        .and_then(|text| serde_json::from_str::<Value>(text).ok())
                        .unwrap_or_else(|| value.clone());
                    (key.clone(), decoded)
                })
                .collect(),
        ),
        None if args.is_null() => json!({}),
        None => args.clone(),
    }
}

/// Bounds the strings of a tool payload and drops image data.
fn sanitized(value: &Value, depth: usize) -> Value {
    if depth > 12 {
        return Value::Null;
    }
    match value {
        Value::String(text) if text.starts_with("data:image/") => Value::Null,
        Value::String(text) => json!(bound_tool_tail(text, TOOL_TEXT_LIMIT)),
        Value::Array(items) => items
            .iter()
            .take(512)
            .map(|item| sanitized(item, depth + 1))
            .collect(),
        Value::Object(entries) => Value::Object(
            entries
                .iter()
                .take(512)
                .map(|(key, value)| (key.clone(), sanitized(value, depth + 1)))
                .collect::<Map<_, _>>(),
        ),
        other => other.clone(),
    }
}

fn named<'a>(input: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .filter_map(|key| input[*key].as_str().map(str::trim))
        .find(|found| !found.is_empty())
}

fn child_tool(call: &Value, result: Option<&Value>, finalize: bool) -> ChildTool {
    let raw = arguments(&call["args"]);
    let status = match result.map(step_status).as_deref() {
        None => {
            if finalize {
                "interrupted"
            } else {
                "running"
            }
        }
        Some("ERROR" | "FAILED" | "CANCELED" | "CANCELLED") => "failed",
        Some("RUNNING" | "PENDING" | "IN_PROGRESS") => {
            if finalize {
                "interrupted"
            } else {
                "running"
            }
        }
        Some(_) => "completed",
    };
    let error = result
        .and_then(|step| step["error"].as_str())
        .map(str::trim)
        .filter(|error| !error.is_empty())
        .map(String::from);
    let text = result.and_then(result_text);
    // An interrupted call failed, so its error leads.
    let output = if matches!(status, "failed" | "interrupted") {
        error.or(text)
    } else {
        text.or(error)
    }
    .map(|output| bound_tool_tail(&output, TOOL_TEXT_LIMIT));
    let summary = named(&raw, &["toolSummary"]).map(String::from);
    let name = call["name"].as_str().unwrap_or_default().trim();
    let lower = name.to_lowercase();
    let input = sanitized(&raw, 0);
    let fallback = || Some(summary.clone().unwrap_or_else(|| name.into()));
    let mut tool = ChildTool {
        kind: "other",
        status,
        title: None,
        data_title: None,
        command: None,
        input: input.clone(),
        output,
        location: None,
        diff: None,
    };
    match lower.as_str() {
        "read_file" | "view_file" | "view_file_outline" | "view_code_item" | "list_dir" => {
            tool.kind = "read";
            tool.location = named(
                &raw,
                &[
                    "Path",
                    "AbsolutePath",
                    "File",
                    "DirectoryPath",
                    "path",
                    "file_path",
                    "filePath",
                ],
            )
            .map(String::from);
            if tool.location.is_none() {
                tool.title = fallback();
            }
        }
        "edit_file"
        | "write_file"
        | "write_to_file"
        | "replace_file_content"
        | "multi_replace_file_content" => {
            tool.kind = "edit";
            tool.location = named(
                &raw,
                &[
                    "Path",
                    "TargetFile",
                    "AbsolutePath",
                    "path",
                    "file_path",
                    "filePath",
                ],
            )
            .map(String::from);
            if tool.location.is_none() {
                tool.title = fallback();
            }
            let first = |keys: &[&str]| keys.iter().find_map(|key| raw[*key].as_str());
            let old = first(&["Target", "TargetContent", "old_str", "oldText"]);
            let new = first(&[
                "Replacement",
                "ReplacementContent",
                "Content",
                "CodeContent",
                "new_str",
                "newText",
            ]);
            if let (Some(path), Some(new)) = (&tool.location, new) {
                tool.diff = Some((
                    path.clone(),
                    old.map(|old| bound_tool_tail(old, TOOL_TEXT_LIMIT)),
                    bound_tool_tail(new, TOOL_TEXT_LIMIT),
                ));
            }
        }
        "run_command" | "bash" | "shell" => {
            tool.kind = "execute";
            tool.command = named(
                &raw,
                &["CommandLine", "command_line", "commandLine", "command"],
            )
            .map(String::from);
            tool.title = summary
                .clone()
                .or_else(|| tool.command.clone())
                .or_else(|| Some(name.into()));
        }
        "grep_search" | "find_by_name" | "glob" | "ripgrep" => {
            tool.kind = "search";
            let query = named(&raw, &["Query", "Pattern", "query", "pattern"]).map(String::from);
            let folder = named(
                &raw,
                &[
                    "SearchPath",
                    "SearchDirectory",
                    "DirectoryPath",
                    "path",
                    "Path",
                ],
            )
            .map(String::from);
            if !tool.input.is_object() {
                tool.input = json!({});
            }
            if let Some(query) = query {
                tool.input["query"] = json!(query);
                tool.input["pattern"] = json!(query);
            }
            if let Some(folder) = &folder {
                tool.input["path"] = json!(folder);
            }
            tool.location = folder;
            tool.title = summary.clone();
        }
        "search_web" | "web_search" => {
            tool.kind = "search";
            tool.title = Some("Web search".into());
            tool.data_title = Some("Web search".into());
            if !tool.input.is_object() {
                tool.input = json!({});
            }
            if let Some(query) = named(&raw, &["query", "Query", "search_query", "q"]) {
                tool.input["query"] = json!(query);
            }
        }
        "read_url_content" | "fetch_url" => {
            tool.kind = "fetch";
            tool.title = fallback();
            tool.location = named(&raw, &["Url", "url", "URL"]).map(String::from);
        }
        _ => {
            tool.title = if name.starts_with("mcp_") {
                Some(format!("Run {name}"))
            } else {
                fallback()
            };
        }
    }
    tool
}

/// A child conversation's `transcript.jsonl` as timeline entries.
fn transcript_entries(
    contents: &str,
    prompt: &str,
    child: &str,
    label: Option<&str>,
    finalize: bool,
    truncated: bool,
) -> Vec<TranscriptEntry> {
    let steps: Vec<Value> = contents
        .split('\n')
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|step| step["step_index"].as_u64().is_some() && step["type"].is_string())
        .collect();
    let mut entries = Vec::new();
    let mut head_cut = truncated;
    let mut index = after_opening(&steps, prompt.trim());
    while index < steps.len() {
        let step = &steps[index];
        index += 1;
        let at = step["created_at"]
            .as_str()
            .filter(|at| chrono::DateTime::parse_from_rfc3339(at).is_ok())
            .map(String::from);
        let number = step["step_index"].as_u64().unwrap_or_default();
        let entry = |suffix: &str, created_at: Option<String>, kind: EntryKind| TranscriptEntry {
            item_id: format!("{child}:step:{number}:{suffix}"),
            child_key: child.into(),
            created_at,
            kind,
        };
        let kind = step_type(step);
        if kind == "CHECKPOINT" {
            continue;
        }
        // Results at the head of a tail belong to a planner step that was cut off.
        if head_cut && is_tool_result(step) {
            continue;
        }
        head_cut = false;
        match kind {
            "SYSTEM_MESSAGE" => {
                if let Some(text) = step["content"].as_str().and_then(delivered_message) {
                    let text = capped(&text, ASSISTANT_TEXT_CAP);
                    entries.push(entry("user", at, EntryKind::User { text }));
                }
            }
            "USER_INPUT" => {
                if !content(step).is_empty() {
                    let text = capped(content(step), ASSISTANT_TEXT_CAP);
                    entries.push(entry("user", at, EntryKind::User { text }));
                }
            }
            "ERROR_MESSAGE" => {
                let message = step["error"].as_str().map_or(content(step), str::trim);
                if !message.is_empty() {
                    let message = capped(message, STEP_TEXT_CAP);
                    entries.push(entry("error", at, EntryKind::Error { message }));
                }
            }
            "PLANNER_RESPONSE" => {
                let thinking = step["thinking"].as_str().unwrap_or_default().trim();
                if !thinking.is_empty() {
                    let running = !finalize
                        && matches!(
                            step_status(step).as_str(),
                            "RUNNING" | "PENDING" | "IN_PROGRESS"
                        );
                    let title =
                        label.map_or("Thinking".into(), |label| format!("{label} · Thinking"));
                    let text = capped(thinking, REASONING_TEXT_CAP);
                    entries.push(entry(
                        "thinking",
                        at.clone(),
                        EntryKind::Reasoning {
                            title,
                            text,
                            running,
                        },
                    ));
                }
                if !content(step).is_empty() {
                    let text = capped(content(step), ASSISTANT_TEXT_CAP);
                    let text = match label {
                        Some(label) => format!("**{label}**\n\n{text}"),
                        None => text,
                    };
                    entries.push(entry(
                        "assistant",
                        at.clone(),
                        EntryKind::Assistant { text },
                    ));
                }
                let calls = step["tool_calls"].as_array().map_or(&[][..], Vec::as_slice);
                if calls.is_empty() {
                    continue;
                }
                // Each call pairs with the next result step, until the next turn boundary.
                let mut results = Vec::new();
                while index < steps.len() && results.len() < calls.len() {
                    let candidate = &steps[index];
                    if step_type(candidate) != "CHECKPOINT" {
                        if !is_tool_result(candidate) {
                            break;
                        }
                        results.push(candidate);
                    }
                    index += 1;
                }
                for (position, call) in calls.iter().enumerate() {
                    let result = results.get(position).copied();
                    let finished = result
                        .and_then(|step| step["created_at"].as_str())
                        .filter(|at| chrono::DateTime::parse_from_rfc3339(at).is_ok())
                        .map(String::from)
                        .or_else(|| at.clone());
                    entries.push(entry(
                        &format!("tool:{position}"),
                        finished,
                        EntryKind::Tool(Box::new(child_tool(call, result, finalize))),
                    ));
                }
            }
            _ => {
                if step_status(step) == "ERROR" {
                    let message = step["error"]
                        .as_str()
                        .map(|error| error.trim().to_string())
                        .or_else(|| result_text(step))
                        .unwrap_or_default();
                    if !message.is_empty() {
                        let message = capped(&message, STEP_TEXT_CAP);
                        entries.push(entry("error", at, EntryKind::Error { message }));
                    }
                }
            }
        }
    }
    entries
}

/// `agy` names the model a session ran only on its planner steps.
fn planner_model(contents: &str) -> Option<String> {
    contents.lines().rev().find_map(|line| {
        let step = serde_json::from_str::<Value>(line).ok()?;
        (step["type"] == "PLANNER_RESPONSE")
            .then(|| step["model"].as_str().map(str::trim).map(String::from))?
            .filter(|model| !model.is_empty())
    })
}

/// The timeline of the children a subagent call launched; empty when nothing proves them.
pub fn read_antigravity_subagent_transcript(
    profile: &Path,
    request: &TranscriptRequest,
) -> Transcript {
    let read = || -> Option<Transcript> {
        if !is_native_id(&request.root_session_id) {
            return None;
        }
        let root = std::fs::canonicalize(profile).ok()?;
        let record = invoke_record_of(&root, request)?;
        let many = record.children.len() > 1;
        let cap =
            TRANSCRIPT_BYTE_CAP.min(BATCH_TRANSCRIPT_BYTES / (record.children.len().max(1) as u64));
        let mut entries = Vec::new();
        let mut models = Vec::new();
        for (index, child) in record.children.iter().enumerate() {
            let Some((contents, truncated)) =
                transcript_tail(&root, child, cap).filter(|(contents, _)| !contents.is_empty())
            else {
                continue;
            };
            let launch = record.launches.get(index);
            let label = many.then(|| {
                launch
                    .map(|launch| launch.role.trim())
                    .filter(|role| !role.is_empty())
                    .unwrap_or(&child.conversation_id)
            });
            // Undated entries take their child's previous time, so the order stays total.
            let mut last = 0i64;
            entries.extend(
                transcript_entries(
                    &contents,
                    launch.map_or(request.prompt.as_str(), |launch| &launch.prompt),
                    &child.conversation_id,
                    label,
                    request.finalize,
                    truncated,
                )
                .into_iter()
                .map(|entry| {
                    if let Some(at) = entry
                        .created_at
                        .as_deref()
                        .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
                    {
                        last = at.timestamp_millis();
                    }
                    (last, entry)
                }),
            );
            if let Some(model) = planner_model(&contents)
                && !models.contains(&model)
            {
                models.push(model);
            }
        }
        if many {
            entries.sort_by_key(|(at, _)| *at);
        }
        Some(Transcript {
            entries: entries.into_iter().map(|(_, entry)| entry).collect(),
            // A batch shares one record, so it names a model only when its children agree.
            model: models.pop().filter(|_| models.is_empty()),
        })
    };
    read().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_forwarded_child_tool_calls_and_swarm_metadata() {
        let child = "12345678-1234-4234-8234-123456789abc";
        let parent = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        assert_eq!(
            antigravity_child_tool_session_id(&format!("{child}:call_1"), parent),
            Some(child)
        );
        assert_eq!(
            antigravity_child_tool_session_id(&format!("{parent}:call_1"), parent),
            None
        );
        assert_eq!(
            antigravity_child_tool_session_id("not-a-uuid:call_1", parent),
            None
        );
        assert_eq!(
            antigravity_swarm_add_child_session_id(
                &json!({ "rawOutput": { "conversation_id": child } })
            ),
            Some(child.into())
        );
        assert_eq!(
            antigravity_swarm_add_model(&json!({ "rawInput": { "model": "gemini-fast" } })),
            Some("gemini-fast".into())
        );
    }
}
