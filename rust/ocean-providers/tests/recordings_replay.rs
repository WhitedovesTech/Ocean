#![forbid(unsafe_code)]

use std::{error::Error, path::PathBuf};

use ocean_providers::{
    InteractionMode, ModelSelection, ProviderAdapter, ProviderAdapterEvent, ReplayAdapter,
    ReplayTranscript, RuntimeMode, RuntimePolicy, WarningLog,
    adapter::{OpenSessionInput, TurnMessage},
};
use serde_json::{Value, json};

fn fixtures_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../apps/server/testkit/fixtures")
}

fn collect_transcripts(file_name: &str) -> Result<Vec<(String, PathBuf)>, Box<dyn Error>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(fixtures_root())? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            let p = entry.path().join(file_name);
            if p.exists() {
                out.push((entry.file_name().to_string_lossy().into_owned(), p));
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

#[test]
fn replays_all_26_codex_recordings_without_panics_or_dropped_unknowns() -> Result<(), Box<dyn Error>>
{
    let recordings = collect_transcripts("codex_transcript.ndjson")?;
    assert_eq!(recordings.len(), 26, "expected 26 Codex recordings");

    for (name, path) in &recordings {
        let warnings = WarningLog::new();
        let transcript = ReplayTranscript::from_file(path)?;
        let events = transcript.replay_normalized(&warnings)?;
        assert!(
            !events.is_empty(),
            "Codex recording {name} produced zero normalized events"
        );
        // Every warning recorded must also appear as an UnknownMessage event (never dropped silently).
        let unknown_events = events
            .iter()
            .filter(|e| matches!(e, ProviderAdapterEvent::UnknownMessage { .. }))
            .count();
        assert_eq!(
            warnings.snapshot().len(),
            unknown_events,
            "Codex recording {name}: warnings vs UnknownMessage mismatch"
        );
        // `simple` must emit turn completion and assistant text.
        if name == "simple" {
            assert!(events.iter().any(|e| matches!(
                e,
                ProviderAdapterEvent::MessageUpdated { role, text, .. }
                    if role == "assistant" && text.contains("fixture simple ok")
            )));
            assert!(
                events
                    .iter()
                    .any(|e| matches!(e, ProviderAdapterEvent::TurnTerminal { .. }))
            );
        }
        // Approval/question scenarios must surface RuntimeRequestUpdated.
        if name == "plan_questions"
            || name == "tool_call_read_only_on_request"
            || name == "tool_call_restricted_granular"
        {
            assert!(
                events.iter().any(|e| matches!(
                    e,
                    ProviderAdapterEvent::RuntimeRequestUpdated { status, .. } if status == "pending"
                )),
                "Codex recording {name} did not emit pending RuntimeRequestUpdated"
            );
        }
        if name == "codex_model_reroute" {
            assert!(
                events
                    .iter()
                    .any(|e| matches!(e, ProviderAdapterEvent::ThreadModelSelectionUpdated { .. }))
            );
        }
        if name == "thread_rollback" {
            assert!(
                events
                    .iter()
                    .any(|e| matches!(e, ProviderAdapterEvent::ThreadReverted { .. }))
            );
        }
    }
    Ok(())
}

#[test]
fn replays_all_38_claude_recordings_without_panics_or_dropped_unknowns()
-> Result<(), Box<dyn Error>> {
    let recordings = collect_transcripts("claude_transcript.ndjson")?;
    assert_eq!(recordings.len(), 40, "expected 40 Claude recordings");

    for (name, path) in &recordings {
        let warnings = WarningLog::new();
        let transcript = ReplayTranscript::from_file(path)?;
        let events = transcript.replay_normalized(&warnings)?;
        if name == "turn_interrupt" {
            assert!(
                transcript
                    .outbound_frames()
                    .iter()
                    .any(|f| f.label.starts_with("query.interrupt")),
                "Claude turn_interrupt should contain outbound query.interrupt"
            );
        } else {
            assert!(
                !events.is_empty(),
                "Claude recording {name} produced zero normalized events"
            );
        }
        let unknown_events = events
            .iter()
            .filter(|e| matches!(e, ProviderAdapterEvent::UnknownMessage { .. }))
            .count();
        assert_eq!(
            warnings.snapshot().len(),
            unknown_events,
            "Claude recording {name}: warnings vs UnknownMessage mismatch"
        );
        if name == "simple" {
            assert!(events.iter().any(|e| matches!(
                e,
                ProviderAdapterEvent::MessageUpdated { role, text, .. }
                    if role == "assistant" && text.contains("fixture simple ok")
            )));
            assert!(
                events
                    .iter()
                    .any(|e| matches!(e, ProviderAdapterEvent::TurnTerminal { .. }))
            );
        }
        if name == "claude_result_is_error" {
            assert!(events.iter().any(|e| matches!(
                e,
                ProviderAdapterEvent::TurnTerminal {
                    status: ocean_providers::TurnTerminalStatus::Failed,
                    ..
                }
            )));
        }
    }
    Ok(())
}

#[test]
fn unknown_messages_are_logged_and_survive_for_both_codex_and_claude() {
    let warnings = WarningLog::new();
    let mut cx = ocean_providers::CodexNormalizer::new(warnings.clone());
    let cx_events = cx.handle_frame(&json!({
        "method": "future/unknownNotification",
        "params": { "hello": "world" }
    }));
    assert_eq!(cx_events.len(), 1);
    assert!(matches!(
        &cx_events[0],
        ProviderAdapterEvent::UnknownMessage { kind, .. } if kind == "future/unknownNotification"
    ));

    let mut cl = ocean_providers::ClaudeNormalizer::new(warnings.clone());
    let cl_events = cl.handle_frame(&json!({
        "type": "system",
        "subtype": "future_subtype",
        "data": 42
    }));
    assert_eq!(cl_events.len(), 1);
    assert!(matches!(
        &cl_events[0],
        ProviderAdapterEvent::UnknownMessage { kind, .. } if kind == "system:future_subtype"
    ));
    assert_eq!(warnings.snapshot().len(), 2);
}

#[tokio::test]
async fn replay_provider_runs_full_turn_without_any_agent_cli() -> Result<(), Box<dyn Error>> {
    let adapter = ReplayAdapter::new("replay-1", None, WarningLog::new());
    let policy = RuntimePolicy {
        runtime_mode: RuntimeMode::FullAccess,
        interaction_mode: InteractionMode::Default,
        cwd: Some(".".into()),
        approval_policy: None,
        sandbox_policy: None,
    };
    let model = ModelSelection {
        instance_id: "replay-1".into(),
        model: "showcase".into(),
        options: Vec::new(),
    };
    let session = adapter
        .open_session(OpenSessionInput {
            thread_id: "t-1".into(),
            provider_session_id: "ps-1".into(),
            model_selection: model.clone(),
            runtime_policy: policy.clone(),
            resume_native_thread_id: None,
        })
        .await?;
    let ptid = session
        .ensure_thread(ocean_providers::adapter::EnsureThreadInput {
            thread_id: "t-1".into(),
            title: Some("Demo".into()),
            model_selection: model.clone(),
            runtime_policy: policy.clone(),
        })
        .await?;
    let events = session
        .start_turn(ocean_providers::adapter::StartTurnInput {
            thread_id: "t-1".into(),
            run_id: "r-1".into(),
            run_ordinal: 1,
            provider_thread_id: ptid,
            message: TurnMessage {
                message_id: "m-1".into(),
                text: "ping".into(),
                created_by: "user".into(),
                creation_source: "web".into(),
                carried_steer_message_ids: Vec::new(),
            },
            model_selection: model,
            runtime_policy: policy,
        })
        .await?;
    assert!(events.iter().any(|e| matches!(
        e,
        ProviderAdapterEvent::MessageUpdated { role, text, .. }
            if role == "assistant" && text == "replay: ping"
    )));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ProviderAdapterEvent::TurnTerminal { .. }))
    );
    session.close().await?;
    Ok(())
}

#[test]
fn handles_malformed_json_unknown_entry_types_cleanly() -> Result<(), Box<dyn Error>> {
    let raw = r#"{"type":"transcript_start","provider":"codex","protocol":"codex.app-server","version":"1","scenario":"x","metadata":{}}
{"type":"future_entry","foo":1}
{"type":"emit_inbound","label":"u","frame":{"method":"vendor/custom","params":{"k":1}}}
{"type":"runtime_exit","status":"crashed","exit_code":137}"#;
    let transcript = ReplayTranscript::from_ndjson(raw)?;
    let warnings = WarningLog::new();
    let events = transcript.replay_normalized(&warnings)?;
    assert_eq!(events.len(), 2);
    assert!(matches!(
        events[0],
        ProviderAdapterEvent::UnknownMessage { .. }
    ));
    assert!(matches!(
        events[1],
        ProviderAdapterEvent::ProcessExited {
            exit_code: Some(137),
            unexpected: true,
            ..
        }
    ));
    let _check_json: Value = serde_json::to_value(&events)?;
    Ok(())
}
