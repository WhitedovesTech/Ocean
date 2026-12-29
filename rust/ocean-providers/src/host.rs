//! What the host passes into a provider adapter. The server's run lifecycle
//! allocates every id; an adapter only reads them. The parity tools record these
//! calls from Node's orchestrator and hand the same ones to Rust.

use std::{
    collections::{HashMap, VecDeque},
    fmt,
    sync::Arc,
};

use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Clone, Deserialize)]
pub struct HostCall {
    pub method: String,
    #[serde(default)]
    pub input: Value,
    #[serde(default)]
    pub result: Value,
}

/// One `startTurn`, `resumeTurn` or `compactThread` call.
#[derive(Debug, Clone, Default)]
pub struct HostTurn {
    pub thread_id: String,
    pub project_id: String,
    pub run_id: String,
    pub run_ordinal: u64,
    pub provider_turn_ordinal: u64,
    pub attempt_id: String,
    pub root_node_id: String,
    pub provider_thread_id: String,
    pub message_id: String,
    pub message_text: String,
    pub created_by: String,
    pub creation_source: String,
    pub model: String,
    pub runtime_mode: String,
    pub interaction_mode: String,
    pub cwd: String,
    /// A turn that continues one a restart cut off.
    pub resume: bool,
    /// The provider thread as the host stores it when the turn starts.
    pub provider_thread: Value,
    pub app_thread: Value,
}

#[derive(Debug, Clone, Default)]
pub struct HostSteer {
    pub run_id: String,
    pub provider_turn_id: String,
    pub message_id: String,
    pub text: String,
}

/// The `openSession` call of one native process.
#[derive(Debug, Clone, Default)]
pub struct HostSession {
    pub thread_id: String,
    pub provider_session_id: String,
    pub cwd: String,
    pub model: String,
}

/// Where the random part of new ids comes from in a live session.
#[derive(Clone)]
pub struct UuidSource(pub Arc<dyn Fn() -> String + Send + Sync>);

impl fmt::Debug for UuidSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("UuidSource")
    }
}

#[derive(Debug, Clone, Default)]
pub struct HostScript {
    source: Option<UuidSource>,
    calls: Vec<HostCall>,
    sessions: VecDeque<HostSession>,
    turns: VecDeque<HostTurn>,
    steers: VecDeque<HostSteer>,
    uuids: VecDeque<String>,
    model_aliases: HashMap<String, String>,
    /// Frames the scenario holds back until the host has acted.
    gated: Vec<String>,
}

fn text(value: &Value, path: &[&str]) -> String {
    let mut current = value;
    for key in path {
        current = &current[*key];
    }
    current.as_str().unwrap_or_default().to_string()
}

pub(crate) fn turn_from(input: &Value) -> HostTurn {
    HostTurn {
        thread_id: text(input, &["threadId"]),
        project_id: text(input, &["appThread", "projectId"]),
        run_id: text(input, &["runId"]),
        run_ordinal: input["runOrdinal"].as_u64().unwrap_or(1),
        provider_turn_ordinal: input["providerTurnOrdinal"].as_u64().unwrap_or(1),
        attempt_id: text(input, &["attemptId"]),
        root_node_id: text(input, &["rootNodeId"]),
        provider_thread_id: text(input, &["providerThread", "id"]),
        message_id: text(input, &["message", "messageId"]),
        message_text: text(input, &["message", "text"]),
        created_by: text(input, &["message", "createdBy"]),
        creation_source: text(input, &["message", "creationSource"]),
        model: text(input, &["modelSelection", "model"]),
        runtime_mode: text(input, &["runtimePolicy", "runtimeMode"]),
        interaction_mode: text(input, &["runtimePolicy", "interactionMode"]),
        cwd: text(input, &["runtimePolicy", "cwd"]),
        resume: input["resume"] == true,
        provider_thread: input["providerThread"].clone(),
        app_thread: input["appThread"].clone(),
    }
}

impl HostScript {
    pub fn new(calls: Vec<HostCall>) -> Self {
        let mut script = Self::default();
        for call in &calls {
            match call.method.as_str() {
                "openSession" => script.sessions.push_back(HostSession {
                    thread_id: text(&call.input, &["threadId"]),
                    provider_session_id: text(&call.input, &["providerSessionId"]),
                    cwd: text(&call.input, &["runtimePolicy", "cwd"]),
                    model: text(&call.input, &["modelSelection", "model"]),
                }),
                "startTurn" | "resumeTurn" | "compactThread" => {
                    script.turns.push_back(turn_from(&call.input));
                }
                "steerTurn" => script.steers.push_back(HostSteer {
                    run_id: text(&call.input, &["runId"]),
                    provider_turn_id: text(&call.input, &["providerTurnId"]),
                    message_id: text(&call.input, &["message", "messageId"]),
                    text: text(&call.input, &["message", "text"]),
                }),
                "allocatedUuids" => {
                    for uuid in call.input.as_array().into_iter().flatten() {
                        if let Some(uuid) = uuid.as_str() {
                            script.uuids.push_back(uuid.to_string());
                        }
                    }
                }
                "gatedLabels" => {
                    let labels = call.input.as_array().into_iter().flatten();
                    script
                        .gated
                        .extend(labels.filter_map(|label| label.as_str().map(String::from)));
                }
                "modelAliases" => {
                    for (name, slug) in call.input.as_object().into_iter().flatten() {
                        if let Some(slug) = slug.as_str() {
                            script.model_aliases.insert(name.clone(), slug.to_string());
                        }
                    }
                }
                _ => {}
            }
        }
        script.calls = calls;
        script
    }

    /// A live session's script: the host's calls arrive one at a time.
    pub(crate) fn live(source: UuidSource, model_aliases: HashMap<String, String>) -> Self {
        Self {
            source: Some(source),
            model_aliases,
            ..Self::default()
        }
    }

    pub(crate) fn push_steer(&mut self, steer: HostSteer) {
        self.steers.push_back(steer);
    }

    pub(crate) fn push_turn(&mut self, turn: HostTurn) {
        self.turns.push_back(turn);
    }

    pub fn from_json(raw: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(raw).map(Self::new)
    }

    pub fn calls(&self) -> &[HostCall] {
        &self.calls
    }

    /// The session for the next native process. The last one is reused when the
    /// host did not open another (a process restarted inside one session).
    pub fn next_session(&mut self) -> Option<HostSession> {
        if self.sessions.len() > 1 {
            self.sessions.pop_front()
        } else {
            self.sessions.front().cloned()
        }
    }

    pub(crate) fn is_gated(&self, label: &str) -> bool {
        self.gated.iter().any(|gated| gated == label)
    }

    pub fn next_turn(&mut self) -> Option<HostTurn> {
        self.turns.pop_front()
    }

    pub fn peek_turn(&self) -> Option<&HostTurn> {
        self.turns.front()
    }

    pub fn next_steer(&mut self) -> Option<HostSteer> {
        self.steers.pop_front()
    }

    /// The catalog's slug for a model name, or the name when the catalog has none.
    pub fn model_slug(&self, name: &str) -> String {
        self.model_aliases
            .get(name)
            .map_or_else(|| name.to_string(), Clone::clone)
    }

    /// The random part of an allocated id. The last one repeats, as a replay's
    /// fixed random source does.
    pub fn next_uuid(&mut self) -> String {
        if let Some(source) = &self.source {
            return (source.0)();
        }
        if self.uuids.len() > 1 {
            self.uuids.pop_front().unwrap_or_default()
        } else {
            self.uuids.front().cloned().unwrap_or_default()
        }
    }
}
