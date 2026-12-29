//! A stand-in for the `codex` and `claude` programs that plays a recording in
//! both directions. Node's adapters and the Rust ones are pointed at it, so
//! both can be checked without a real provider or account.
//!
//! Set by environment: `OCEAN_FAKE_SCRIPT` (the recording), `OCEAN_FAKE_LOG`
//! (what it was started with and every line in and out), `OCEAN_FAKE_STATE`
//! (where the recording was left, for a second process), `OCEAN_FAKE_MARK`
//! (say when it waits for the client), `OCEAN_FAKE_GATED` (labels of frames held
//! until a file `<state>.release.<label>` appears, as Node's replay gate holds
//! them) and `OCEAN_FAKE_FAULT`.

#![forbid(unsafe_code)]

use std::{
    collections::{HashMap, VecDeque},
    env,
    fs::{File, OpenOptions},
    io::{BufRead, Write},
    path::PathBuf,
    process::ExitCode,
    sync::{
        Arc, Mutex,
        mpsc::{Receiver, RecvTimeoutError, channel},
    },
    time::Duration,
};

use serde_json::{Map, Value, json};

const WAIT: Duration = Duration::from_secs(60);

struct Fake {
    entries: Vec<Value>,
    cursor: usize,
    state: Option<PathBuf>,
    log: Option<Arc<Mutex<File>>>,
    input: Receiver<String>,
    /// Lines read while a frame was held.
    held: VecDeque<String>,
    gated: Vec<String>,
    /// Answers for control requests, by subtype, from `OCEAN_FAKE_CONTROL`.
    control_replies: Value,
    mark: bool,
    fault: String,
    /// Recorded prompt ids and the ids the client really sent.
    renamed: Vec<(String, String)>,
    ignored_config: Vec<String>,
    /// Permission requests this process asked, by request id.
    asked: u64,
}

fn sorted(value: &Value) -> String {
    match value {
        Value::Array(items) => {
            let items: Vec<String> = items.iter().map(sorted).collect();
            format!("[{}]", items.join(","))
        }
        Value::Object(object) => {
            let mut keys: Vec<&String> = object.keys().collect();
            keys.sort();
            let fields: Vec<String> = keys
                .into_iter()
                .map(|key| format!("{}:{}", json!(key), sorted(&object[key.as_str()])))
                .collect();
            format!("{{{}}}", fields.join(","))
        }
        other => other.to_string(),
    }
}

/// `normalizeContextHandoffText` of Node's replay.
fn normalize_handoff(value: &mut Value) {
    match value {
        Value::String(text) if text.starts_with("Context handoff (") => {
            let user = text.find("\n\nUser message:\n");
            let header = text.find(":\n");
            if let (Some(user), Some(header)) = (user, header)
                && header < user
            {
                *text = format!("{}<dynamic-summary>{}", &text[..header + 2], &text[user..]);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(normalize_handoff),
        Value::Object(object) => object.values_mut().for_each(normalize_handoff),
        _ => {}
    }
}

/// What Node's Codex replay ignores when it compares a sent frame.
fn normalize_codex(frame: &Value, ignored_config: &[String]) -> Value {
    let mut frame = frame.clone();
    normalize_handoff(&mut frame);
    let method = frame["method"].as_str().unwrap_or_default().to_string();
    let Some(params) = frame.get_mut("params").and_then(Value::as_object_mut) else {
        return frame;
    };
    match method.as_str() {
        "initialize" => {
            if let Some(info) = params.get_mut("clientInfo").and_then(Value::as_object_mut) {
                info.insert("version".into(), json!("<ignored>"));
            }
        }
        "turn/start" => {
            let granular = json!({ "granular": {
                "mcp_elicitations": true, "request_permissions": false, "rules": false,
                "sandbox_approval": false, "skill_approval": false,
            }});
            if params
                .get("approvalPolicy")
                .is_some_and(|policy| policy == "never" || sorted(policy) == sorted(&granular))
            {
                params.remove("approvalPolicy");
            }
            if params
                .get("sandboxPolicy")
                .is_some_and(|policy| policy["type"] == "dangerFullAccess")
            {
                params.remove("sandboxPolicy");
            }
            if let Some(settings) = params
                .get_mut("collaborationMode")
                .and_then(|mode| mode.get_mut("settings"))
                .and_then(Value::as_object_mut)
            {
                settings.insert("developer_instructions".into(), json!("<ignored>"));
            }
        }
        "config/read" => {
            params.remove("cwd");
        }
        "thread/start" | "thread/resume" | "thread/fork" => {
            params.remove("cwd");
            params.remove("model");
            if method == "thread/start"
                && params
                    .get("threadSource")
                    .is_some_and(|source| source == "user")
            {
                params.remove("threadSource");
            }
            if let Some(config) = params.get_mut("config").and_then(Value::as_object_mut) {
                config.retain(|key, _| {
                    key != "mcp_servers"
                        && !key.starts_with("mcp_servers.")
                        && key != "shell_environment_policy.set.OCEAN_THREAD_ID"
                        && !ignored_config.contains(key)
                });
            }
        }
        _ => {}
    }
    frame
}

/// The fields older recordings leave out and Node's replay adds back.
fn complete_inbound(value: &mut Value) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(complete_inbound),
        Value::Object(object) => {
            object.values_mut().for_each(complete_inbound);
            complete_object(object);
        }
        _ => {}
    }
}

fn complete_object(object: &mut Map<String, Value>) {
    if object.get("id").is_some_and(Value::is_string)
        && object.contains_key("modelProvider")
        && object.contains_key("status")
    {
        let id = object["id"].clone();
        object.entry("sessionId").or_insert(id);
        object.entry("projectId").or_insert(Value::Null);
    }
    let Some(method) = object
        .get("method")
        .and_then(Value::as_str)
        .map(String::from)
    else {
        return;
    };
    let Some(params) = object.get_mut("params").and_then(Value::as_object_mut) else {
        return;
    };
    match method.as_str() {
        "item/started" => {
            params.entry("startedAtMs").or_insert(json!(0));
        }
        "item/completed" => {
            params.entry("completedAtMs").or_insert(json!(0));
        }
        "item/tool/requestUserInput" => {
            params.entry("isBlocking").or_insert(json!(true));
        }
        other if other.ends_with("/requestApproval") => {
            params.entry("startedAtMs").or_insert(json!(0));
        }
        _ => {}
    }
}

fn child_threads(entries: &[Value]) -> Vec<String> {
    let mut out = Vec::new();
    for entry in entries {
        let item = &entry["frame"]["params"]["item"];
        if item["type"] == "subAgentActivity" {
            out.extend(item["agentThreadId"].as_str().map(String::from));
        } else if item["type"] == "collabAgentToolCall" {
            for id in item["receiverThreadIds"].as_array().into_iter().flatten() {
                out.extend(id.as_str().map(String::from));
            }
        }
    }
    out
}

impl Fake {
    fn log(&mut self, entry: Value) {
        record(self.log.as_deref(), &entry);
    }

    fn save(&self) {
        if let Some(path) = &self.state {
            let _ = std::fs::write(path, self.cursor.to_string());
        }
    }

    fn emit(&mut self, frame: &Value) {
        let mut line = frame.to_string();
        for (recorded, actual) in &self.renamed {
            line = line.replace(recorded.as_str(), actual);
        }
        // When each frame left, so a comparison can tell how late it was shown.
        let at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_millis() as u64);
        self.log(json!({ "at": at, "emitted": frame }));
        self.emit_line(&line);
    }

    fn emit_line(&mut self, line: &str) {
        let stdout = std::io::stdout();
        let mut out = stdout.lock();
        if writeln!(out, "{line}").and_then(|()| out.flush()).is_err() {
            self.log(json!({ "stdout": "closed" }));
            std::process::exit(3);
        }
    }

    /// Keeps a gated frame back until its release file is there.
    fn hold(&mut self, codex: bool, label: &str) {
        let Some(state) = self.state.clone() else {
            return;
        };
        if !self.gated.iter().any(|gated| gated == label) {
            return;
        }
        let name: String = label
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        let mut release = state.into_os_string();
        release.push(format!(".release.{name}"));
        let release = PathBuf::from(release);
        self.log(json!({ "gate": label }));
        self.waiting(codex, label, &json!(format!("gate:{label}")));
        while !release.exists() {
            let Ok(line) = self.input.recv_timeout(Duration::from_millis(10)) else {
                continue;
            };
            let answered = !codex
                && serde_json::from_str::<Value>(&line)
                    .is_ok_and(|actual| self.claude_incidental(&actual));
            if !answered {
                self.held.push_back(line);
            }
        }
    }

    /// The next line from the client; `None` when it closed our input.
    fn read(&mut self) -> Option<Value> {
        let next = match self.held.pop_front() {
            Some(line) => Ok(line),
            None => self.input.recv_timeout(WAIT),
        };
        match next {
            Ok(line) => Some(serde_json::from_str(&line).unwrap_or(Value::String(line))),
            Err(RecvTimeoutError::Timeout) => {
                self.log(json!({ "mismatch": "nothing was sent", "cursor": self.cursor }));
                None
            }
            Err(RecvTimeoutError::Disconnected) => None,
        }
    }

    /// Passes over an exchange the client did not make, so the requests after
    /// it keep the numbers the client will give them.
    fn leave_out(&mut self, request: &Value) {
        self.cursor += 2;
        let Some(skipped) = request.as_u64() else {
            return;
        };
        for entry in self.entries.iter_mut().skip(self.cursor) {
            // The client numbers its own requests; the program's have a method.
            let asked = entry["type"] == "expect_outbound";
            if asked != entry["frame"]["method"].is_string() {
                continue;
            }
            if let Some(id) = entry["frame"]["id"].as_u64().filter(|id| *id > skipped) {
                entry["frame"]["id"] = json!(id - 1);
            }
        }
    }

    fn mismatch(&mut self, expected: &Value, actual: &Value) {
        let cursor = self.cursor;
        self.log(json!({ "mismatch": "frame", "cursor": cursor,
                         "expected": expected, "actual": actual }));
    }

    /// Acts on a fault, if this message is the one it names.
    fn fault_on(&mut self, name: &str, thread: &str) {
        let fault = self.fault.clone();
        let mut parts = fault.splitn(3, ':');
        let (kind, at) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
        if at != name {
            return;
        }
        match kind {
            "hang" => loop {
                std::thread::sleep(Duration::from_secs(60));
            },
            "exit" => {
                let code = parts.next().and_then(|code| code.parse().ok()).unwrap_or(1);
                eprintln!("fake provider exits with {code}");
                std::process::exit(code);
            }
            "garbage" => self.emit_line("{\"broken\": "),
            "flood" => {
                let count: u64 = parts.next().and_then(|n| n.parse().ok()).unwrap_or(10_000);
                let filler = "x".repeat(4096);
                for n in 0..count {
                    // Each line becomes events, so a host that does not read them
                    // holds the writer back. Not logged: that would pace it.
                    let frame = json!({ "method": "item/started", "params": {
                        "threadId": thread, "turnId": "flood",
                        "item": { "type": "commandExecution", "id": format!("flood-{n}"),
                                  "command": filler, "cwd": ".", "status": "inProgress" } } });
                    self.emit_line(&frame.to_string());
                }
                self.log(json!({ "flooded": count }));
            }
            "stderr" => {
                for n in 0..20_000 {
                    eprintln!("fake provider diagnostic line {n}");
                }
            }
            "huge" => {
                let count: usize = parts.next().and_then(|n| n.parse().ok()).unwrap_or(1 << 27);
                self.emit_line(&"y".repeat(count));
            }
            _ => {}
        }
    }

    fn start_grandchild(&mut self) {
        let Ok(exe) = env::current_exe() else { return };
        let child = std::process::Command::new(exe)
            .arg("sleep")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        if let Ok(child) = child {
            self.log(json!({ "grandchild": child.id() }));
        }
    }

    fn waiting(&mut self, codex: bool, label: &str, method: &Value) {
        if !self.mark {
            return;
        }
        if codex {
            let params = json!({ "label": label, "method": method });
            self.emit(&json!({ "method": "$/fake/waiting", "params": params }));
        } else {
            self.emit(&json!({ "type": "$fake_waiting", "label": label, "method": method }));
        }
    }

    // ---- Codex app-server: JSON-RPC lines -------------------------------

    fn codex(&mut self) -> u8 {
        loop {
            let Some(entry) = self.entries.get(self.cursor).cloned() else {
                return self.codex_drain();
            };
            let frame = entry["frame"].clone();
            match entry["type"].as_str().unwrap_or_default() {
                "emit_inbound" => {
                    if let Some(after) = entry["afterMs"].as_u64() {
                        std::thread::sleep(Duration::from_millis(after));
                    }
                    self.hold(true, entry["label"].as_str().unwrap_or(""));
                    let mut frame = frame;
                    complete_inbound(&mut frame);
                    self.emit(&frame);
                    self.cursor += 1;
                    // A killed server takes this program with it.
                    self.save();
                }
                "runtime_exit" => {
                    if let Some(after) = entry["afterMs"].as_u64() {
                        std::thread::sleep(Duration::from_millis(after));
                    }
                    self.cursor += 1;
                    self.save();
                    if entry["status"] != "success" {
                        return 1;
                    }
                    // The client ends this process; a later one reads on.
                    self.waiting(true, "end", &json!("$end"));
                    while self.read().is_some() {}
                    return 0;
                }
                _ => {
                    let method = frame["method"].as_str().map(String::from);
                    let label = entry["label"].as_str().unwrap_or("").to_string();
                    self.waiting(true, &label, &frame["method"]);
                    let Some(actual) = self.read() else {
                        self.save();
                        return 0;
                    };
                    let sent = actual["method"].as_str().map(String::from);
                    // An exchange the client may leave out: its answer goes too.
                    if entry["optional"] == true && sent != method {
                        self.held.push_front(actual.to_string());
                        self.leave_out(&frame["id"]);
                        continue;
                    }
                    if let Some(sent) = &sent {
                        self.fault_on(
                            sent,
                            actual["params"]["threadId"].as_str().unwrap_or_default(),
                        );
                    }
                    let expected = normalize_codex(&frame, &self.ignored_config);
                    let mut got = normalize_codex(&actual, &self.ignored_config);
                    // Older recordings predate turn triggers.
                    if expected["method"] == "turn/start"
                        && expected["params"].get("turnTrigger").is_none()
                        && let Some(params) = got["params"].as_object_mut()
                    {
                        params.remove("turnTrigger");
                    }
                    if sorted(&expected) != sorted(&got) {
                        self.mismatch(&frame, &actual);
                        if method != sent {
                            // An extra message: refuse it and keep the place.
                            if actual.get("id").is_some() && sent.is_some() {
                                self.emit(&json!({ "id": actual["id"], "error":
                                    { "code": -32601, "message": "not in the recording" } }));
                            }
                            continue;
                        }
                    }
                    self.cursor += 1;
                    self.save();
                }
            }
        }
    }

    fn codex_drain(&mut self) -> u8 {
        self.save();
        self.waiting(true, "end", &json!("$end"));
        while let Some(actual) = self.read() {
            if let Some(method) = actual["method"].as_str() {
                self.fault_on(
                    method,
                    actual["params"]["threadId"].as_str().unwrap_or_default(),
                );
            }
            if actual.get("method").is_some() {
                let cursor = self.cursor;
                self.log(json!({ "mismatch": "after the recording", "cursor": cursor,
                                 "actual": actual }));
                if actual.get("id").is_some() {
                    self.emit(&json!({ "id": actual["id"], "result": {} }));
                }
            }
        }
        0
    }

    // ---- Claude Code: stream-json with control requests -----------------

    fn control_reply(&mut self, request: &Value, response: Value) {
        self.emit(&json!({ "type": "control_response", "response": {
            "subtype": "success", "request_id": request["request_id"], "response": response } }));
    }

    /// Answers every control request the recordings do not hold.
    fn claude_control(&mut self, request: &Value) {
        let subtype = request["request"]["subtype"].as_str().unwrap_or("");
        self.fault_on(subtype, "");
        let response = match subtype {
            subtype if !self.control_replies[subtype].is_null() => {
                self.control_replies[subtype].clone()
            }
            "initialize" => json!({
                "commands": [], "agents": [], "output_style": "default",
                "available_output_styles": ["default"], "models": [], "account": {},
                "pid": std::process::id(),
            }),
            "mcp_set_servers" => json!({ "added": [], "removed": [], "errors": {} }),
            "mcp_status" => json!({ "mcpServers": [] }),
            "interrupt" => json!({ "still_queued": [] }),
            _ => json!({}),
        };
        self.control_reply(request, response);
    }

    /// Lines that need an answer whatever the recording expects next.
    fn claude_incidental(&mut self, actual: &Value) -> bool {
        match actual["type"].as_str() {
            // The requests a recording holds are answered at their place.
            Some("control_request")
                if actual["request"]["subtype"] != "interrupt"
                    && actual["request"]["subtype"] != "stop_task" =>
            {
                self.claude_control(actual);
                true
            }
            Some("control_cancel_request" | "keep_alive" | "update_environment_variables") => true,
            _ => false,
        }
    }

    /// A pause in which the program still answers what it is asked.
    fn claude_pause(&mut self, length: Duration) {
        let until = std::time::Instant::now() + length;
        while let Some(left) = until.checked_duration_since(std::time::Instant::now()) {
            let Ok(line) = self.input.recv_timeout(left) else {
                break;
            };
            let answered = serde_json::from_str::<Value>(&line)
                .is_ok_and(|actual| self.claude_incidental(&actual));
            if !answered {
                self.held.push_back(line);
            }
        }
    }

    fn claude_read(&mut self) -> Option<Value> {
        loop {
            let actual = self.read()?;
            if !self.claude_incidental(&actual) {
                return Some(actual);
            }
        }
    }

    fn claude_expect(&mut self, frame: &Value) -> Option<()> {
        match frame["type"].as_str().unwrap_or_default() {
            // Seen as the arguments and the initialize request.
            "query.open" => loop {
                let actual = self.read()?;
                let initialize = actual["request"]["subtype"] == "initialize";
                if !self.claude_incidental(&actual) {
                    self.mismatch(frame, &actual);
                }
                if initialize {
                    break;
                }
            },
            "prompt.offer" => {
                let actual = self.claude_read()?;
                self.fault_on("prompt", "");
                save_conversation();
                let mut expected = frame["message"].clone();
                let mut got = actual.clone();
                let recorded = expected["uuid"].as_str().map(String::from);
                let sent = got["uuid"].as_str().map(String::from);
                for message in [&mut expected, &mut got] {
                    if let Some(object) = message.as_object_mut() {
                        object.remove("uuid");
                        // The SDK sets an empty session id on every message.
                        if object.get("session_id").is_some_and(|id| id == "") {
                            object.remove("session_id");
                        }
                    }
                }
                normalize_handoff(&mut expected);
                normalize_handoff(&mut got);
                if sorted(&expected) != sorted(&got) || (recorded.is_some() && sent.is_none()) {
                    self.mismatch(frame, &actual);
                }
                if let (Some(recorded), Some(sent)) = (recorded, sent) {
                    self.renamed.push((recorded, sent));
                }
            }
            "query.interrupt" => {
                let actual = self.claude_read()?;
                if actual["request"]["subtype"] == "interrupt" {
                    self.claude_control(&actual);
                } else {
                    self.mismatch(frame, &actual);
                }
            }
            "query.stop_task" => {
                let actual = self.claude_read()?;
                if actual["request"]["subtype"] == "stop_task"
                    && actual["request"]["task_id"] == frame["taskId"]
                {
                    self.claude_control(&actual);
                } else {
                    self.mismatch(frame, &actual);
                }
            }
            "permission.response" => {
                let actual = self.claude_read()?;
                let response = &actual["response"]["response"];
                if sorted(response) != sorted(&frame["result"]) {
                    self.mismatch(frame, &actual);
                }
            }
            _ => {
                let actual = self.claude_read()?;
                self.mismatch(frame, &actual);
            }
        }
        Some(())
    }

    fn claude_emit(&mut self, frame: &Value) {
        if frame["type"] != "permission.request" {
            self.emit(frame);
            return;
        }
        self.asked += 1;
        let options = &frame["options"];
        let mut request = Map::new();
        request.insert("subtype".into(), json!("can_use_tool"));
        request.insert("tool_name".into(), frame["toolName"].clone());
        request.insert("input".into(), frame["input"].clone());
        for (from, to) in [
            ("suggestions", "permission_suggestions"),
            ("toolUseID", "tool_use_id"),
            ("agentID", "agent_id"),
            ("displayName", "display_name"),
            ("description", "description"),
            ("title", "title"),
            ("blockedPath", "blocked_path"),
            ("decisionReason", "decision_reason"),
            ("matchedAskRule", "matched_ask_rule"),
            ("suppressAlwaysAllowRule", "suppress_always_allow_rule"),
        ] {
            if let Some(value) = options.get(from) {
                request.insert(to.into(), value.clone());
            }
        }
        let id = format!("fake-request-{}", self.asked);
        self.emit(&json!({ "type": "control_request", "request_id": id, "request": request }));
    }

    /// The CLI uses the session id it is given, so the recording's is
    /// replaced by the one on the command line.
    fn adopt_session_id(&mut self) {
        let args: Vec<String> = env::args().collect();
        let given = |flag: &str| args.iter().find_map(|arg| arg.strip_prefix(flag));
        let Some(open) = self.entries[self.cursor.min(self.entries.len())..]
            .iter()
            .find(|entry| entry["frame"]["type"] == "query.open")
        else {
            return;
        };
        let options = &open["frame"]["options"];
        let recorded = options["sessionId"].as_str().or(options["resume"].as_str());
        let actual = given("--session-id=").or_else(|| given("--resume="));
        if let (Some(recorded), Some(actual)) = (recorded, actual)
            && recorded != actual
        {
            self.renamed
                .push((recorded.to_string(), actual.to_string()));
        }
    }

    fn claude(&mut self) -> u8 {
        self.adopt_session_id();
        loop {
            let Some(entry) = self.entries.get(self.cursor).cloned() else {
                return self.claude_drain();
            };
            let frame = entry["frame"].clone();
            match entry["type"].as_str().unwrap_or_default() {
                "emit_inbound" => {
                    if let Some(after) = entry["afterMs"].as_u64() {
                        self.claude_pause(Duration::from_millis(after));
                    }
                    self.hold(false, entry["label"].as_str().unwrap_or(""));
                    self.claude_emit(&frame);
                    self.cursor += 1;
                }
                "runtime_exit" => {
                    if let Some(after) = entry["afterMs"].as_u64() {
                        std::thread::sleep(Duration::from_millis(after));
                    }
                    self.cursor += 1;
                    self.save();
                    // As in Node's replay, the program's output ends here.
                    return u8::from(entry["status"] != "success");
                }
                _ => {
                    let label = entry["label"].as_str().unwrap_or("").to_string();
                    if frame["type"] != "query.open" {
                        self.waiting(false, &label, &frame["type"]);
                    }
                    if self.claude_expect(&frame).is_none() {
                        self.save();
                        return 0;
                    }
                    self.cursor += 1;
                }
            }
        }
    }

    fn claude_drain(&mut self) -> u8 {
        self.save();
        self.waiting(false, "end", &json!("$end"));
        while let Some(actual) = self.read() {
            if !self.claude_incidental(&actual) {
                let cursor = self.cursor;
                self.log(json!({ "mismatch": "after the recording", "cursor": cursor,
                                 "actual": actual }));
                if actual["type"] == "control_request" {
                    self.claude_control(&actual);
                }
            }
        }
        0
    }
}

fn record(log: Option<&Mutex<File>>, entry: &Value) {
    if let Some(Ok(mut log)) = log.map(Mutex::lock) {
        let _ = writeln!(log, "{entry}");
    }
}

/// Node's replay answers these for subagent threads without a recording.
fn answer_child_metadata(line: &str, children: &[String]) -> bool {
    let Ok(actual) = serde_json::from_str::<Value>(line) else {
        return false;
    };
    let params = &actual["params"];
    let metadata = (actual["method"] == "thread/read" && params["includeTurns"] == false)
        || (actual["method"] == "thread/resume" && params["excludeTurns"] == true);
    let Some(id) = params["threadId"].as_str() else {
        return false;
    };
    if !metadata || !children.iter().any(|child| child == id) {
        return false;
    }
    let reply = json!({ "id": actual["id"],
                        "result": { "thread": { "id": id }, "model": null } });
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{reply}").and_then(|()| out.flush());
    true
}

/// As the CLI does, leaves a conversation behind that the session can resume.
fn save_conversation() {
    let Some(home) = env::var_os("CLAUDE_CONFIG_DIR") else {
        return;
    };
    let session = env::args().find_map(|arg| {
        arg.strip_prefix("--session-id=")
            .or_else(|| arg.strip_prefix("--resume="))
            .map(String::from)
    });
    let Some(session) = session else {
        return;
    };
    let folder = PathBuf::from(home).join("projects").join("replay-project");
    let _ = std::fs::create_dir_all(&folder);
    let file = folder.join(format!("{session}.jsonl"));
    if !file.exists() {
        let line = json!({ "type": "user", "sessionId": session,
                           "message": { "role": "user", "content": "replay" } });
        let _ = std::fs::write(file, format!("{line}\n"));
    }
}

fn load(path: &str) -> std::io::Result<(Value, Vec<Value>)> {
    let raw = std::fs::read_to_string(path)?;
    let mut lines = raw
        .lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str::<Value>(line).ok());
    let header = lines.next().unwrap_or_default();
    Ok((header, lines.collect()))
}

/// Records one request a title writer made of a command line program.
fn write_request(args: &[String], input: &str) {
    let log = env::var_os("OCEAN_FAKE_LOG")
        .and_then(|path| OpenOptions::new().create(true).append(true).open(path).ok());
    let schema = args
        .iter()
        .position(|arg| arg == "--output-schema")
        .and_then(|at| args.get(at + 1))
        .and_then(|path| std::fs::read_to_string(path).ok());
    if let Some(mut log) = log {
        let entry = json!({
            "args": args,
            "input": input,
            "schema": schema,
            "cwd": env::current_dir().ok(),
        });
        let _ = writeln!(log, "{entry}");
    }
}

/// `codex exec` or `claude -p`: reads the prompt and answers with
/// `OCEAN_FAKE_REPLY`.
fn write_once(args: &[String]) -> ExitCode {
    let mut input = String::new();
    if std::io::Read::read_to_string(&mut std::io::stdin(), &mut input).is_err() {
        return ExitCode::from(2);
    }
    write_request(args, &input);
    let reply = env::var("OCEAN_FAKE_REPLY").unwrap_or_default();
    if let Ok(code) = env::var("OCEAN_FAKE_EXIT") {
        eprintln!("{reply}");
        return ExitCode::from(code.parse::<u8>().unwrap_or(1));
    }
    let output = args
        .iter()
        .position(|arg| arg == "--output-last-message")
        .and_then(|at| args.get(at + 1));
    match output {
        Some(path) => {
            if std::fs::write(path, reply).is_err() {
                return ExitCode::from(2);
            }
        }
        None => {
            let structured: Value = serde_json::from_str(&reply).unwrap_or_default();
            println!(
                "{}",
                json!({ "type": "result", "is_error": false, "structured_output": structured })
            );
        }
    }
    ExitCode::SUCCESS
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("sleep") => {
            std::thread::sleep(Duration::from_secs(120));
            return ExitCode::SUCCESS;
        }
        Some("--version" | "-v") => {
            let version = env::var("OCEAN_FAKE_VERSION").unwrap_or_else(|_| "0.156.1".into());
            println!("codex-cli {version}");
            return ExitCode::SUCCESS;
        }
        Some("serve") => return serve(&args),
        _ if args.iter().any(|arg| arg == "mcp") && args.iter().any(|arg| arg == "list") => {
            write_request(&args, "");
            println!(r#"[{{"name":"docs","enabled":true}},{{"name":"a.b","enabled":true}}]"#);
            return ExitCode::SUCCESS;
        }
        Some("exec" | "-p") if env::var_os("OCEAN_FAKE_REPLY").is_some() => {
            return write_once(&args);
        }
        Some("acp") => return acp(&args),
        _ => {}
    }
    let script = env::var("OCEAN_FAKE_SCRIPT").unwrap_or_default();
    let (header, entries) = match load(&script) {
        Ok(loaded) => loaded,
        Err(error) => {
            eprintln!("fake provider cannot read its script: {error}");
            return ExitCode::from(2);
        }
    };
    let state = env::var_os("OCEAN_FAKE_STATE").map(PathBuf::from);
    let cursor = state
        .as_ref()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(0);
    let log = env::var_os("OCEAN_FAKE_LOG")
        .and_then(|path| OpenOptions::new().create(true).append(true).open(path).ok());
    let (send, input) = channel();
    let log = log.map(|log| Arc::new(Mutex::new(log)));
    let fault = env::var("OCEAN_FAKE_FAULT").unwrap_or_default();
    let children = child_threads(&entries);
    if fault != "no_read" {
        let (log, children) = (log.clone(), children.clone());
        std::thread::spawn(move || {
            for line in std::io::stdin().lock().lines() {
                let Ok(line) = line else { break };
                record(log.as_deref(), &json!({ "in": line }));
                // Node's replay answers subagent lookups at once, whatever it expects.
                if answer_child_metadata(&line, &children) {
                    continue;
                }
                if send.send(line).is_err() {
                    break;
                }
            }
        });
    }
    let mut fake = Fake {
        ignored_config: header["metadata"]["recorderThreadConfigKeys"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|key| key.as_str().map(String::from))
            .collect(),
        entries,
        cursor,
        state,
        log,
        input,
        held: VecDeque::new(),
        gated: env::var("OCEAN_FAKE_GATED")
            .unwrap_or_default()
            .split('|')
            .filter(|label| !label.is_empty())
            .map(String::from)
            .collect(),
        control_replies: env::var("OCEAN_FAKE_CONTROL")
            .ok()
            .and_then(|replies| serde_json::from_str(&replies).ok())
            .unwrap_or_default(),
        mark: env::var("OCEAN_FAKE_MARK").is_ok_and(|mark| mark == "1"),
        fault,
        renamed: Vec::new(),
        asked: 0,
    };
    let environment: HashMap<String, String> = env::vars_os()
        .map(|(name, value)| {
            (
                name.to_string_lossy().into_owned(),
                value.to_string_lossy().into_owned(),
            )
        })
        .collect();
    let cwd = env::current_dir().unwrap_or_default();
    fake.log(json!({ "start": {
        "pid": std::process::id(), "args": args, "env": environment,
        "cwd": cwd.to_string_lossy(), "cursor": cursor,
    } }));
    if fake.fault == "grandchild" {
        fake.start_grandchild();
    }
    if fake.fault == "no_read" {
        // The client's writes fill the pipe and stall.
        loop {
            std::thread::sleep(Duration::from_secs(60));
        }
    }
    let code = if header["provider"] == "codex" {
        fake.codex()
    } else {
        fake.claude()
    };
    fake.save();
    fake.log(json!({ "exit": code }));
    ExitCode::from(code)
}

/// Notes that a program started, for tests that count them.
fn started(args: &[String]) {
    let log = env::var_os("OCEAN_FAKE_LOG")
        .and_then(|path| OpenOptions::new().create(true).append(true).open(path).ok());
    let log = log.map(|log| Arc::new(Mutex::new(log)));
    record(
        log.as_deref(),
        &json!({ "start": { "pid": std::process::id(), "args": args } }),
    );
}

/// Just enough of an ACP agent to open a session with.
fn acp(args: &[String]) -> ExitCode {
    started(args);
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let Ok(frame) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if frame["id"].is_null() {
            continue;
        }
        let result = match frame["method"].as_str() {
            Some("initialize") => json!({
                "protocolVersion": 2,
                "agentCapabilities": { "loadSession": true },
                "authMethods": [{ "id": "oauth-personal", "name": "Sign in" }],
            }),
            _ => json!({}),
        };
        println!(
            "{}",
            json!({ "jsonrpc": "2.0", "id": frame["id"], "result": result })
        );
    }
    ExitCode::SUCCESS
}

/// Just enough of an OpenCode 2 server to open a session with.
fn serve(args: &[String]) -> ExitCode {
    started(args);
    let Ok(listener) = std::net::TcpListener::bind("127.0.0.1:0") else {
        return ExitCode::from(2);
    };
    let Ok(address) = listener.local_addr() else {
        return ExitCode::from(2);
    };
    println!("server listening on http://{address}");
    for stream in listener.incoming().flatten() {
        std::thread::spawn(move || answer(stream));
    }
    ExitCode::SUCCESS
}

fn answer(stream: std::net::TcpStream) -> std::io::Result<()> {
    let mut reader = std::io::BufReader::new(stream.try_clone()?);
    let mut head = String::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 || line == "\r\n" {
            break;
        }
        head.push_str(&line);
    }
    let length = head
        .lines()
        .find_map(|line| line.strip_prefix("Content-Length: "))
        .and_then(|length| length.trim().parse().ok())
        .unwrap_or(0);
    std::io::Read::read_exact(&mut reader, &mut vec![0; length])?;
    let mut stream = stream;
    if head.contains("text/event-stream") {
        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n")?;
        stream.flush()?;
        // Held open until the client leaves.
        std::io::Read::read_to_end(&mut reader, &mut Vec::new())?;
        return Ok(());
    }
    let body = if head.starts_with("GET /api/server/info") {
        json!({ "version": "2.3.1" })
    } else {
        json!({ "data": [] })
    }
    .to_string();
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}
