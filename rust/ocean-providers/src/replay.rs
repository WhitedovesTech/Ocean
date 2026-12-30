use std::{fs, path::Path, sync::Arc};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    adapter::{
        BoxFuture, EnsureThreadInput, InterruptInput, OpenSessionInput, ProviderAdapter,
        ProviderAdapterError, ProviderAdapterEvent, ProviderAdapterSession, ProviderCapabilities,
        ProviderDriverKind, RuntimeRequestResponseInput, StartTurnInput, SteerInput,
        TurnTerminalStatus, WarningLog,
    },
    claude::ClaudeNormalizer,
    codex::CodexNormalizer,
};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReplayTranscriptStart {
    pub provider: String,
    pub protocol: String,
    pub version: String,
    pub scenario: String,
    #[serde(default)]
    pub metadata: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ReplayTranscriptEntry {
    TranscriptStart(ReplayTranscriptStart),
    ExpectOutbound {
        label: String,
        frame: Value,
    },
    EmitInbound {
        label: String,
        frame: Value,
    },
    RuntimeExit {
        status: String,
        #[serde(default)]
        exit_code: Option<i32>,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone)]
pub struct ReplayFrame {
    pub label: String,
    pub frame: Value,
}

#[derive(Debug, Clone)]
pub struct ReplayTranscript {
    pub header: ReplayTranscriptStart,
    pub entries: Vec<ReplayTranscriptEntry>,
}

impl ReplayTranscript {
    pub fn from_ndjson(raw: &str) -> Result<Self, ProviderAdapterError> {
        let mut header: Option<ReplayTranscriptStart> = None;
        let mut entries = Vec::new();
        for (idx, line) in raw.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let entry: ReplayTranscriptEntry =
                serde_json::from_str(trimmed).map_err(|err| ProviderAdapterError::Protocol {
                    driver: "replay".to_string(),
                    detail: format!("line {}: {err}", idx + 1),
                })?;
            if let ReplayTranscriptEntry::TranscriptStart(ref h) = entry {
                header = Some(h.clone());
            }
            entries.push(entry);
        }
        let header = header.ok_or_else(|| ProviderAdapterError::Protocol {
            driver: "replay".to_string(),
            detail: "missing transcript_start header".to_string(),
        })?;
        Ok(Self { header, entries })
    }

    pub fn from_file(path: &Path) -> Result<Self, ProviderAdapterError> {
        let raw = fs::read_to_string(path).map_err(|err| ProviderAdapterError::Protocol {
            driver: "replay".to_string(),
            detail: format!("failed to read {}: {err}", path.display()),
        })?;
        Self::from_ndjson(&raw)
    }

    pub fn inbound_frames(&self) -> Vec<ReplayFrame> {
        self.entries
            .iter()
            .filter_map(|e| match e {
                ReplayTranscriptEntry::EmitInbound { label, frame } => Some(ReplayFrame {
                    label: label.clone(),
                    frame: frame.clone(),
                }),
                _ => None,
            })
            .collect()
    }

    pub fn outbound_frames(&self) -> Vec<ReplayFrame> {
        self.entries
            .iter()
            .filter_map(|e| match e {
                ReplayTranscriptEntry::ExpectOutbound { label, frame } => Some(ReplayFrame {
                    label: label.clone(),
                    frame: frame.clone(),
                }),
                _ => None,
            })
            .collect()
    }

    pub fn exit_status(&self) -> Option<(String, Option<i32>)> {
        self.entries.iter().rev().find_map(|e| match e {
            ReplayTranscriptEntry::RuntimeExit { status, exit_code } => {
                Some((status.clone(), *exit_code))
            }
            _ => None,
        })
    }

    /// Replays all inbound frames through the matching protocol normalizer without
    /// launching any real provider CLI.
    pub fn replay_normalized(
        &self,
        warnings: &WarningLog,
    ) -> Result<Vec<ProviderAdapterEvent>, ProviderAdapterError> {
        let mut events = Vec::new();
        match self.header.protocol.as_str() {
            "codex.app-server" => {
                let mut normalizer = CodexNormalizer::new(warnings.clone());
                for frame in self.inbound_frames() {
                    events.extend(normalizer.handle_frame(&frame.frame));
                }
            }
            "claude-agent-sdk.query" => {
                let mut normalizer = ClaudeNormalizer::new(warnings.clone());
                for frame in self.inbound_frames() {
                    events.extend(normalizer.handle_frame(&frame.frame));
                }
            }
            other => {
                return Err(ProviderAdapterError::Unsupported {
                    driver: "replay".to_string(),
                    operation: format!("protocol {other}"),
                });
            }
        }
        if let Some((status, exit_code)) = self.exit_status()
            && status != "success"
            && status != "ok"
            && !events
                .iter()
                .any(|e| matches!(e, ProviderAdapterEvent::ProcessExited { .. }))
        {
            events.push(ProviderAdapterEvent::ProcessExited {
                driver: self.header.provider.clone(),
                pid: None,
                exit_code,
                unexpected: true,
                stderr_tail: Some(format!("runtime_exit status={status}")),
            });
        }
        Ok(events)
    }
}

/// Self-contained replay provider adapter that executes full turns from a recording
/// or from a deterministic echoed text response, spending zero provider quota.
pub struct ReplayAdapter {
    instance_id: String,
    driver: ProviderDriverKind,
    transcript: Option<Arc<ReplayTranscript>>,
    warnings: WarningLog,
}

impl ReplayAdapter {
    pub fn new(
        instance_id: impl Into<String>,
        transcript: Option<ReplayTranscript>,
        warnings: WarningLog,
    ) -> Self {
        Self {
            instance_id: instance_id.into(),
            driver: ProviderDriverKind::Replay,
            transcript: transcript.map(Arc::new),
            warnings,
        }
    }
}

impl ProviderAdapter for ReplayAdapter {
    fn instance_id(&self) -> &str {
        &self.instance_id
    }

    fn driver(&self) -> &ProviderDriverKind {
        &self.driver
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            supports_streaming: true,
            supports_tool_calls: true,
            supports_approvals: true,
            supports_questions: true,
            supports_active_steering: true,
            supports_interrupt: true,
            supports_background_work: true,
            supports_subagents: true,
            supports_rollback: true,
            supports_fork: true,
            supports_native_resume: true,
            supports_compaction: false,
            idle_timeout_ms: Some(30_000),
        }
    }

    fn open_session(
        &self,
        input: OpenSessionInput,
    ) -> BoxFuture<'_, Result<Box<dyn ProviderAdapterSession>, ProviderAdapterError>> {
        let driver = self.driver.clone();
        let transcript = self.transcript.clone();
        let warnings = self.warnings.clone();
        Box::pin(async move {
            Ok(Box::new(ReplaySession {
                driver,
                provider_session_id: input.provider_session_id,
                transcript,
                warnings,
            }) as Box<dyn ProviderAdapterSession>)
        })
    }
}

struct ReplaySession {
    driver: ProviderDriverKind,
    provider_session_id: String,
    transcript: Option<Arc<ReplayTranscript>>,
    warnings: WarningLog,
}

impl ProviderAdapterSession for ReplaySession {
    fn driver(&self) -> &ProviderDriverKind {
        &self.driver
    }

    fn provider_session_id(&self) -> &str {
        &self.provider_session_id
    }

    fn ensure_thread(
        &self,
        input: EnsureThreadInput,
    ) -> BoxFuture<'_, Result<String, ProviderAdapterError>> {
        let ptid = format!("replay-thread-{}", input.thread_id);
        Box::pin(async move { Ok(ptid) })
    }

    fn resume_thread(
        &self,
        _provider_thread_id: String,
    ) -> BoxFuture<'_, Result<(), ProviderAdapterError>> {
        Box::pin(async { Ok(()) })
    }

    fn start_turn(
        &self,
        input: StartTurnInput,
    ) -> BoxFuture<'_, Result<Vec<ProviderAdapterEvent>, ProviderAdapterError>> {
        let transcript = self.transcript.clone();
        let warnings = self.warnings.clone();
        let driver = self.driver.as_str().to_string();
        let session_id = self.provider_session_id.clone();
        Box::pin(async move {
            if let Some(t) = transcript {
                return t.replay_normalized(&warnings);
            }
            let turn_id = format!("replay-turn-{}-{}", input.run_id, input.run_ordinal);
            let user_msg_id = input.message.message_id;
            let reply_msg_id = format!("{turn_id}-assistant");
            let reply_text = format!("replay: {}", input.message.text);
            Ok(vec![
                ProviderAdapterEvent::ProviderSessionUpdated {
                    driver: driver.clone(),
                    provider_session_id: session_id,
                    status: "running".to_string(),
                    detail: None,
                },
                ProviderAdapterEvent::ProviderTurnUpdated {
                    driver: driver.clone(),
                    provider_thread_id: input.provider_thread_id.clone(),
                    provider_turn_id: turn_id.clone(),
                    status: "running".to_string(),
                    token_usage: None,
                },
                ProviderAdapterEvent::MessageUpdated {
                    driver: driver.clone(),
                    message_id: user_msg_id,
                    role: "user".to_string(),
                    text: input.message.text,
                    streaming: false,
                    provider_turn_id: Some(turn_id.clone()),
                },
                ProviderAdapterEvent::MessageUpdated {
                    driver: driver.clone(),
                    message_id: reply_msg_id,
                    role: "assistant".to_string(),
                    text: reply_text,
                    streaming: false,
                    provider_turn_id: Some(turn_id.clone()),
                },
                ProviderAdapterEvent::TurnTerminal {
                    driver,
                    provider_thread_id: input.provider_thread_id,
                    provider_turn_id: turn_id,
                    status: TurnTerminalStatus::Completed,
                    error: None,
                    token_usage: Some(json!({ "inputTokens": 0, "outputTokens": 0 })),
                    thread_reusable: true,
                },
            ])
        })
    }

    fn steer_turn(&self, _input: SteerInput) -> BoxFuture<'_, Result<(), ProviderAdapterError>> {
        Box::pin(async { Ok(()) })
    }

    fn interrupt_turn(
        &self,
        _input: InterruptInput,
    ) -> BoxFuture<'_, Result<(), ProviderAdapterError>> {
        Box::pin(async { Ok(()) })
    }

    fn respond_to_request(
        &self,
        _input: RuntimeRequestResponseInput,
    ) -> BoxFuture<'_, Result<(), ProviderAdapterError>> {
        Box::pin(async { Ok(()) })
    }

    fn has_pending_background_work(&self) -> bool {
        false
    }

    fn unload_thread(
        &self,
        _provider_thread_id: &str,
    ) -> BoxFuture<'_, Result<(), ProviderAdapterError>> {
        Box::pin(async { Ok(()) })
    }

    fn close(&self) -> BoxFuture<'_, Result<(), ProviderAdapterError>> {
        Box::pin(async { Ok(()) })
    }
}
