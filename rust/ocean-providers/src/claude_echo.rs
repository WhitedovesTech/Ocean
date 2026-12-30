//! Whose turn a frame belongs to: the prompt-echo gating of Node's
//! `ClaudeAdapter.handleSdkMessage`. Claude Code names the prompt a reply
//! answers, on some versions only on the result, so after another turn (a
//! peer's, a background task's) a frame can arrive that is not ours.

use serde_json::Value;

/// When the running program echoes a prompt.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum EchoMode {
    #[default]
    Unknown,
    /// It acknowledged a prompt's lifecycle.
    Acknowledged,
    /// Before the reply, so a reply without it is another turn's.
    Early,
    /// Only on the result.
    ResultOnly,
}

/// What to do with a frame of a running turn.
#[derive(Debug)]
pub enum Routed {
    /// Handle these, in order.
    Now(Vec<Value>),
    /// Another turn's frames: keep them for its continuation.
    Wake(Vec<Value>),
    /// Nothing yet.
    Nothing,
    /// Claude took the prompt and ended it without ever starting a turn.
    NeverStarted,
}

#[derive(Debug, Default)]
pub struct PromptGate {
    mode: EchoMode,
    /// The running turn's prompt, until Claude is seen to answer it.
    waiting_for: Option<String>,
    steers: Vec<String>,
    started: bool,
    frames_before_echo: usize,
    held: Vec<Value>,
}

fn echoed(frame: &Value) -> Vec<&str> {
    match frame["user_message_uuids"].as_array() {
        Some(uuids) => uuids.iter().filter_map(Value::as_str).collect(),
        None => frame["user_message_uuid"].as_str().into_iter().collect(),
    }
}

/// The frames a turn's reply is made of.
fn gated(frame: &Value) -> bool {
    match frame["type"].as_str() {
        Some("assistant" | "stream_event" | "user") => frame["parent_tool_use_id"].is_null(),
        Some("result") => true,
        _ => false,
    }
}

fn tool_use_ids(frame: &Value) -> impl Iterator<Item = &str> {
    let system = frame["type"] == "system";
    [
        frame["parent_tool_use_id"].as_str(),
        frame["tool_use_id"].as_str().filter(|_| system),
    ]
    .into_iter()
    .flatten()
}

impl PromptGate {
    /// A turn offers its prompt. A resumed turn needs no echo.
    pub fn offered(&mut self, uuid: Option<&str>, resumed: bool) {
        self.waiting_for = uuid.filter(|_| !resumed).map(String::from);
        self.steers.clear();
        self.started = false;
        self.frames_before_echo = 0;
        self.held.clear();
    }

    pub fn steered(&mut self, uuid: Option<&str>) {
        self.steers.extend(uuid.map(String::from));
    }

    /// A new process has shown nothing about how it echoes.
    pub fn process_ended(&mut self) -> Vec<Value> {
        self.mode = EchoMode::Unknown;
        self.release()
    }

    pub fn is_holding(&self) -> bool {
        !self.held.is_empty()
    }

    /// The turn is answered (or a permission request needs what was held).
    pub fn release(&mut self) -> Vec<Value> {
        self.waiting_for = None;
        std::mem::take(&mut self.held)
    }

    fn holds_tool(&self, id: &str) -> bool {
        self.held.iter().any(|frame| {
            frame["message"]["content"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|block| block["type"] == "tool_use" && block["id"] == id)
        })
    }

    fn for_another_turn(&self, result: &Value, prompt: &str) -> bool {
        let echoed = echoed(result);
        if !echoed.is_empty() {
            return !echoed
                .iter()
                .any(|uuid| *uuid == prompt || self.steers.iter().any(|steer| steer == uuid));
        }
        self.mode != EchoMode::Unknown
            && result["origin"]["kind"]
                .as_str()
                .is_some_and(|kind| kind != "human")
    }

    pub fn route(&mut self, frame: &Value) -> Routed {
        let Some(prompt) = self.waiting_for.clone() else {
            return Routed::Now(vec![frame.clone()]);
        };
        if echoed(frame).contains(&prompt.as_str()) {
            if matches!(self.mode, EchoMode::Unknown | EchoMode::Acknowledged) {
                self.mode = if frame["type"] != "result" && self.frames_before_echo == 0 {
                    EchoMode::Early
                } else {
                    EchoMode::ResultOnly
                };
            }
            let mut frames = self.release();
            frames.push(frame.clone());
            return Routed::Now(frames);
        }
        if frame["type"] == "command_lifecycle" && frame["command_uuid"] == prompt.as_str() {
            if self.mode == EchoMode::Unknown {
                self.mode = EchoMode::Acknowledged;
            }
            if frame["state"] == "started" {
                self.started = true;
            }
            // Prompts already recorded complete without starting a turn.
            if frame["state"] == "completed" && !self.started {
                self.waiting_for = None;
                return Routed::NeverStarted;
            }
        }
        if !gated(frame) {
            if !self.held.is_empty() && tool_use_ids(frame).any(|id| self.holds_tool(id)) {
                self.held.push(frame.clone());
                return Routed::Nothing;
            }
            return Routed::Now(vec![frame.clone()]);
        }
        self.frames_before_echo += 1;
        if frame["type"] == "result" && self.for_another_turn(frame, &prompt) {
            let held = std::mem::take(&mut self.held);
            self.frames_before_echo = 0;
            if frame["num_turns"] == 0 {
                self.held = held;
                return Routed::Nothing;
            }
            if self.mode == EchoMode::Early {
                let mut frames = held;
                frames.push(frame.clone());
                return Routed::Wake(frames);
            }
            // Its output already streamed; only its result is left out.
            return Routed::Nothing;
        }
        if self.mode != EchoMode::Early {
            return Routed::Now(vec![frame.clone()]);
        }
        if frame["type"] != "result" {
            self.held.push(frame.clone());
            return Routed::Nothing;
        }
        let mut frames = self.release();
        frames.push(frame.clone());
        Routed::Now(frames)
    }
}
