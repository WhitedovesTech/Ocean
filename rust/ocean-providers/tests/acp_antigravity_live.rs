//! End-to-end tests for reusable `AcpInstance` (generic ACP) and `AntigravityFlavor`
//! against a fake NDJSON stdio agent script, plus replay of `acp_*` fixture transcripts.

use std::{path::PathBuf, sync::Arc, time::Duration};

use ocean_providers::{
    acp::{AcpInstance, GenericAcpFlavor},
    antigravity::{AntigravityFlavor, antigravity_instance},
    live::{
        Hooks, LiveError, LiveSession, ProviderConfig, ProviderKind, SessionEvent, env::Environment,
    },
};
use serde_json::{Value, json};
use tokio::sync::mpsc;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const FAKE_ACP_JS: &str = r#"
const readline = require("readline");
const rl = readline.createInterface({ input: process.stdin, terminal: false });
const send = (obj) => process.stdout.write(JSON.stringify(obj) + "\n");
const mode = process.env.FAKE_ACP_MODE || "generic";
let nextReq = 100;
const pending = new Map();
let activePromptId = null;

rl.on("line", (line) => {
  if (!line.trim()) return;
  const msg = JSON.parse(line);
  if (msg.id !== undefined && msg.method === undefined) {
    const fn = pending.get(msg.id);
    if (fn) { pending.delete(msg.id); fn(msg.result); }
    return;
  }
  const { id, method, params } = msg;
  if (method === "initialize") {
    send({
      jsonrpc: "2.0",
      id,
      result: {
        protocolVersion: 1,
        agentInfo: { name: mode === "antigravity" ? "agy" : "generic-acp", version: "1.5.26" },
        agentCapabilities: {
          loadSession: true,
          _meta: mode === "antigravity" ? { antigravity: { systemPrompt: { append: true } } } : {}
        },
        authMethods: [{ id: "oauth-personal", name: "Google" }]
      }
    });
  } else if (method === "authenticate") {
    send({ jsonrpc: "2.0", id, result: {} });
  } else if (method === "session/load" && params.sessionId === "long-history") {
    // A history that takes longer to replay than a silent load is waited for.
    let sent = 0;
    const replay = setInterval(() => {
      send({
        jsonrpc: "2.0",
        method: "session/update",
        params: {
          sessionId: params.sessionId,
          _meta: { isReplay: true },
          update: { sessionUpdate: "agent_message_chunk", content: { type: "text", text: "replayed" } }
        }
      });
      if ((sent += 1) === 12) {
        clearInterval(replay);
        send({ jsonrpc: "2.0", id, result: {} });
      }
    }, 300);
  } else if (method === "session/new" || method === "session/load" || method === "session/resume") {
    send({
      jsonrpc: "2.0",
      id,
      result: {
        sessionId: params.sessionId || "acp-ses-1",
        configOptions: [{
          id: "model",
          category: "model",
          type: "select",
          currentValue: "model-a",
          options: [
            { value: "model-a", name: "Model A" },
            { value: "model-b", name: "Model B" }
          ]
        }]
      }
    });
  } else if (method === "session/set_config_option") {
    send({ jsonrpc: "2.0", id, result: { configOptions: [{ id: "model", category: "model", type: "select", currentValue: params.value, options: [{ value: "model-a", name: "Model A" }, { value: "model-b", name: "Model B" }] }] } });
  } else if (method === "session/cancel") {
    if (activePromptId !== null) {
      const pid = activePromptId;
      activePromptId = null;
      send({ jsonrpc: "2.0", id: pid, result: { stopReason: "cancelled" } });
    }
  } else if (method === "session/close") {
    send({ jsonrpc: "2.0", id, result: {} });
  } else if (method === "session/prompt") {
    const sent = params.prompt?.[0]?.text || "";
    const text = sent.match(/<user_request>\n([\s\S]*?)\n<\/user_request>/)?.[1] ?? sent;
    if (text === "wait") {
      activePromptId = id;
      return;
    }
    if (text === "refuse") {
      send({ jsonrpc: "2.0", id, result: { stopReason: "refusal" } });
      return;
    }
    send({
      jsonrpc: "2.0",
      method: "session/update",
      params: {
        sessionId: params.sessionId,
        update: { sessionUpdate: "agent_thought_chunk", content: { type: "text", text: "hmm" } }
      }
    });
    send({
      jsonrpc: "2.0",
      method: "session/update",
      params: {
        sessionId: params.sessionId,
        update: {
          sessionUpdate: "tool_call",
          toolCallId: "tc-1",
          kind: "execute",
          title: "Run echo",
          status: "in_progress",
          rawInput: { command: "echo ok" },
          content: mode === "antigravity" ? [{ type: "session", sessionId: "child" }] : []
        }
      }
    });
    const permId = nextReq++;
    pending.set(permId, (res) => {
      const qId = nextReq++;
      if (mode === "antigravity") {
        pending.set(qId, (qres) => {
          send({
            jsonrpc: "2.0",
            method: "session/update",
            params: {
              sessionId: params.sessionId,
              update: { sessionUpdate: "tool_call_update", toolCallId: "tc-1", status: "completed", rawOutput: "ok" }
            }
          });
          send({
            jsonrpc: "2.0",
            method: "session/update",
            params: {
              sessionId: params.sessionId,
              update: { sessionUpdate: "agent_message_chunk", content: { type: "text", text: "done:" + qres.outcome.optionId } }
            }
          });
          send({ jsonrpc: "2.0", id, result: { stopReason: "end_turn" } });
        });
        send({
          jsonrpc: "2.0",
          id: qId,
          method: "session/request_permission",
          params: {
            toolCall: { toolCallId: "interaction_1", title: "Pick color" },
            options: [
              { optionId: "red", name: "Red", kind: "allow_once" },
              { optionId: "blue", name: "Blue", kind: "allow_once" }
            ]
          }
        });
      } else {
        pending.set(qId, (qres) => {
          send({
            jsonrpc: "2.0",
            method: "session/update",
            params: {
              sessionId: params.sessionId,
              update: { sessionUpdate: "agent_message_chunk", content: { type: "text", text: "areas:" + (qres.content?.fixture_areas || []).join(",") } }
            }
          });
          send({ jsonrpc: "2.0", id, result: { stopReason: "end_turn" } });
        });
        send({
          jsonrpc: "2.0",
          id: qId,
          method: "elicitation/create",
          params: {
            sessionId: params.sessionId,
            mode: "form",
            message: "Choose areas",
            requestedSchema: {
              type: "object",
              properties: {
                fixture_areas: {
                  type: "array",
                  title: "Areas",
                  minItems: 1,
                  items: { anyOf: [{ const: "schemas", title: "Strict schemas" }, { const: "ui", title: "UI" }] }
                }
              },
              required: ["fixture_areas"]
            }
          }
        });
      }
    });
    send({
      jsonrpc: "2.0",
      id: permId,
      method: "session/request_permission",
      params: {
        toolCall: { toolCallId: "tc-1", kind: "execute", title: "Run echo" },
        options: [
          { optionId: "once", name: "Allow once", kind: "allow_once" },
          { optionId: "always", name: "Always", kind: "allow_always", _meta: { "agy.security.warning": { message: "Runs shell" } } },
          { optionId: "deny", name: "Deny", kind: "reject_once" }
        ]
      }
    });
  }
});
"#;

fn write_fake_acp_script(name: &str) -> Result<PathBuf, std::io::Error> {
    let dir = std::env::temp_dir().join("ocean-rust-oc-tests");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{name}.cjs"));
    std::fs::write(&path, FAKE_ACP_JS)?;
    Ok(path)
}

fn make_config(mode: &str, script_path: &std::path::Path) -> ProviderConfig {
    let mut host_env = Environment::new();
    for key in [
        "PATH",
        "SystemRoot",
        "SYSTEMROOT",
        "TEMP",
        "TMP",
        "HOME",
        "USERPROFILE",
    ] {
        if let Ok(val) = std::env::var(key) {
            host_env.insert(key.into(), val);
        }
    }
    ProviderConfig {
        kind: ProviderKind::Codex,
        instance_id: mode.into(),
        binary_path: "node".into(),
        launch_args: format!("\"{}\"", script_path.to_string_lossy().replace('\\', "/")),
        home_path: String::new(),
        host_environment: host_env,
        instance_environment: vec![("FAKE_ACP_MODE".into(), Some(mode.into()))],
        attachments_dir: PathBuf::from("."),
        server_cwd: PathBuf::from("."),
        client_version: "1.0.0".into(),
        model_aliases: Default::default(),
        settings: Default::default(),
    }
}

fn test_hooks() -> Hooks {
    Hooks {
        clock: Arc::new(|| 1_700_000_000_000),
        uuid: Arc::new(|| "00000000-0000-4000-8000-000000000002".into()),
        stderr: Some(Arc::new(|text| eprint!("[fake-acp stderr] {text}"))),
        ..Hooks::default()
    }
}

async fn recv_until(
    rx: &mut mpsc::Receiver<SessionEvent>,
    pred: impl Fn(&Value) -> bool,
) -> Option<Value> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(250), rx.recv()).await {
            Ok(Some(SessionEvent::Provider(ev))) => {
                if pred(&ev) {
                    return Some(ev);
                }
            }
            Ok(Some(_)) => {}
            Ok(None) => return None,
            Err(_) => {}
        }
    }
    None
}

#[tokio::test]
async fn generic_acp_lifecycle_elicitation_and_interrupt() -> TestResult {
    let script = write_fake_acp_script("fake_acp_generic")?;
    let inst = AcpInstance::new(
        make_config("generic", &script),
        test_hooks(),
        Arc::new(GenericAcpFlavor),
    );
    let (session, mut rx) = inst
        .open(&json!({ "runtimePolicy": { "cwd": "." } }))
        .await?;
    let pt = session
        .ensure_thread(&json!({ "threadId": "t1", "runtimePolicy": { "cwd": "." } }))
        .await?;
    assert_eq!(pt["nativeThreadRef"]["nativeId"], "acp-ses-1");
    assert_eq!(session.models().len(), 2);

    let s = Arc::clone(&session);
    let pt_clone = pt.clone();
    let turn_task = tokio::spawn(async move {
        s.start_turn(&json!({
            "threadId": "t1",
            "runId": "r1",
            "rootNodeId": "root1",
            "providerThread": pt_clone,
            "modelSelection": { "model": "model-b" },
            "message": { "text": "go" }
        }))
        .await
    });

    let perm = recv_until(&mut rx, |e| {
        e["type"] == "runtime_request.updated"
            && e["runtimeRequest"]["kind"] == "command"
            && e["runtimeRequest"]["status"] == "pending"
    })
    .await
    .ok_or("missing generic permission")?;
    let perm_id = perm["runtimeRequest"]["id"]
        .as_str()
        .ok_or("no id")?
        .to_string();
    session
        .respond_to_request(&json!({ "requestId": perm_id, "decision": "accept" }))
        .await?;

    let elicit = recv_until(&mut rx, |e| {
        e["type"] == "runtime_request.updated"
            && e["runtimeRequest"]["kind"] == "user_input"
            && e["runtimeRequest"]["status"] == "pending"
    })
    .await
    .ok_or("missing elicitation")?;
    let el_id = elicit["runtimeRequest"]["id"]
        .as_str()
        .ok_or("no id")?
        .to_string();
    session
        .respond_to_request(
            &json!({ "requestId": el_id, "answers": { "fixture_areas": ["ui", "schemas"] } }),
        )
        .await?;

    let done = recv_until(&mut rx, |e| {
        e["type"] == "provider_turn.updated" && e["providerTurn"]["status"] == "completed"
    })
    .await
    .ok_or("missing completion")?;
    assert_eq!(done["providerTurn"]["status"], "completed");
    let _ = turn_task.await?;

    // Interrupt test.
    let s2 = Arc::clone(&session);
    let pt2 = pt.clone();
    let wait_task = tokio::spawn(async move {
        s2.start_turn(&json!({
            "threadId": "t1",
            "runId": "r2",
            "rootNodeId": "root2",
            "providerThread": pt2,
            "message": { "text": "wait" }
        }))
        .await
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    session.interrupt_turn(&json!({})).await?;
    let cancelled = recv_until(&mut rx, |e| {
        e["type"] == "provider_turn.updated" && e["providerTurn"]["status"] == "interrupted"
    })
    .await
    .ok_or("missing interrupted")?;
    assert_eq!(cancelled["providerTurn"]["status"], "interrupted");
    let _ = wait_task.await?;

    session.close().await?;
    Ok(())
}

#[tokio::test]
async fn antigravity_acp_auth_interaction_warning_and_refusal() -> TestResult {
    let script = write_fake_acp_script("fake_acp_antigravity")?;
    let mut flavor = AntigravityFlavor::default();
    flavor.auth_method = "oauth-business".into();
    flavor.system_prompt_append = Some("ocean-rules".into());
    flavor.eager_mcp_servers = vec!["ocean".into()];
    let inst = antigravity_instance(make_config("antigravity", &script), test_hooks(), flavor);
    let (session, mut rx) = inst
        .open(&json!({ "runtimePolicy": { "cwd": "." } }))
        .await?;
    let pt = session
        .ensure_thread(&json!({ "threadId": "t1", "runtimePolicy": { "cwd": "." } }))
        .await?;
    assert_eq!(pt["driver"], "antigravity");

    let s = Arc::clone(&session);
    let pt_clone = pt.clone();
    let turn_task = tokio::spawn(async move {
        s.start_turn(&json!({
            "threadId": "t1",
            "runId": "r1",
            "rootNodeId": "root1",
            "providerThread": pt_clone,
            "message": { "text": "go" }
        }))
        .await
    });

    let perm_item = recv_until(&mut rx, |e| {
        e["type"] == "turn_item.updated" && e["turnItem"]["type"] == "approval_request"
    })
    .await
    .ok_or("missing antigravity approval")?;
    assert_eq!(perm_item["turnItem"]["options"][1]["warning"], "Runs shell");
    let perm_id = perm_item["turnItem"]["requestId"]
        .as_str()
        .ok_or("no id")?
        .to_string();
    session
        .respond_to_request(&json!({ "requestId": perm_id, "decision": "accept" }))
        .await?;

    let q_ev = recv_until(&mut rx, |e| {
        e["type"] == "turn_item.updated" && e["turnItem"]["type"] == "user_input_request"
    })
    .await
    .ok_or("missing antigravity interaction question")?;
    let q_id = q_ev["turnItem"]["requestId"]
        .as_str()
        .ok_or("no id")?
        .to_string();
    session
        .respond_to_request(&json!({ "requestId": q_id, "answers": { "interaction_1": "blue" } }))
        .await?;

    let msg = recv_until(&mut rx, |e| {
        e["type"] == "turn_item.updated"
            && e["turnItem"]["type"] == "assistant_message"
            && e["turnItem"]["streaming"] == false
    })
    .await
    .ok_or("missing final message")?;
    assert_eq!(msg["turnItem"]["text"], "done:blue");
    let _ = turn_task.await?;

    // Refusal maps to refusal failure on turn.terminal (matching exact Node parity).
    session
        .start_turn(&json!({
            "threadId": "t1",
            "runId": "r2",
            "rootNodeId": "root2",
            "providerThread": pt,
            "message": { "text": "refuse" }
        }))
        .await?;
    let failed = recv_until(&mut rx, |e| {
        e["type"] == "turn.terminal" && e["status"] == "failed"
    })
    .await
    .ok_or("missing refusal failure")?;
    assert_eq!(failed["failure"]["class"], "provider_error");
    assert_eq!(failed["failure"]["code"], "refusal");

    // A message sent as the turn ended is declined, so the host queues it.
    let late = session
        .steer_turn(&json!({
            "providerTurnId": failed["providerTurnId"],
            "message": { "messageId": "late", "text": "and this" }
        }))
        .await;
    assert!(matches!(late, Err(LiveError::SteerDeclined)), "{late:?}");

    session.close().await?;
    Ok(())
}

#[tokio::test]
async fn a_silent_antigravity_prompt_fails_and_the_next_turn_restarts_the_agent() -> TestResult {
    let script = write_fake_acp_script("fake_acp_silent")?;
    let mut hooks = test_hooks();
    hooks.limits.prompt_inactivity = Duration::from_millis(300);
    let inst = antigravity_instance(
        make_config("antigravity", &script),
        hooks,
        AntigravityFlavor::default(),
    );
    let (session, mut rx) = inst
        .open(&json!({ "runtimePolicy": { "cwd": "." } }))
        .await?;
    let pt = session
        .ensure_thread(&json!({ "threadId": "t1", "runtimePolicy": { "cwd": "." } }))
        .await?;
    let turn = |run: &str, text: &str| {
        json!({
            "threadId": "t1",
            "runId": run,
            "rootNodeId": run,
            "providerThread": pt,
            "message": { "text": text }
        })
    };
    let first_process = session.process_id();
    session.start_turn(&turn("r1", "wait")).await?;
    let failed = recv_until(&mut rx, |e| e["type"] == "turn.terminal")
        .await
        .ok_or("the silent turn did not end")?;
    assert_eq!(failed["status"], "failed");
    assert_eq!(
        failed["failure"]["message"],
        "Antigravity sent nothing for 1 minute, so Ocean stopped the turn and restarted the agent. Send a message to continue."
    );
    session.start_turn(&turn("r2", "refuse")).await?;
    let next = recv_until(&mut rx, |e| e["type"] == "turn.terminal")
        .await
        .ok_or("the next turn did not end")?;
    assert_eq!(next["failure"]["code"], "refusal");
    assert_ne!(session.process_id(), first_process);
    session.close().await?;
    Ok(())
}

#[tokio::test]
async fn a_load_replaying_a_long_history_is_not_timed_out() -> TestResult {
    let script = write_fake_acp_script("fake_acp_replay")?;
    let mut hooks = test_hooks();
    hooks.limits.acp_load = Duration::from_secs(2);
    let inst = AcpInstance::generic(make_config("generic", &script), hooks);
    let (session, mut rx) = inst
        .open(&json!({ "runtimePolicy": { "cwd": "." } }))
        .await?;
    session
        .resume_thread(&json!({
            "threadId": "t1",
            "runtimePolicy": { "cwd": "." },
            "providerThread": { "nativeThreadRef": { "nativeId": "long-history" } }
        }))
        .await?;
    // The replayed history is not shown as new.
    assert!(rx.try_recv().is_err());
    session.close().await?;
    Ok(())
}

#[tokio::test]
async fn a_silent_prompt_whose_records_show_a_finished_reply_completes() -> TestResult {
    let script = write_fake_acp_script("fake_acp_recorded")?;
    let profile = std::env::temp_dir().join(format!("ocean-ag-recorded-{}", std::process::id()));
    let conversations = profile.join("antigravity-acp").join("conversations");
    let _ = std::fs::remove_dir_all(&profile);
    std::fs::create_dir_all(&conversations)?;
    let mut hooks = test_hooks();
    hooks.limits.prompt_inactivity = Duration::from_secs(2);
    let mut flavor = AntigravityFlavor::default();
    flavor.profile_dir = Some(profile.clone());
    let inst = antigravity_instance(make_config("antigravity", &script), hooks, flavor);
    let (session, mut rx) = inst
        .open(&json!({ "runtimePolicy": { "cwd": "." } }))
        .await?;
    let pt = session
        .ensure_thread(&json!({ "threadId": "t1", "runtimePolicy": { "cwd": "." } }))
        .await?;
    session
        .start_turn(&json!({
            "threadId": "t1",
            "runId": "r1",
            "rootNodeId": "root1",
            "providerThread": pt,
            "message": { "text": "wait" }
        }))
        .await?;
    // `agy` records the finished reply, and never answers the prompt.
    let database = rusqlite::Connection::open(conversations.join("acp-ses-1.db"))?;
    database.execute(
        "CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER, status INTEGER, step_format INTEGER, step_payload BLOB)",
        [],
    )?;
    // A planner step (field 20) holding text and no tool call.
    database.execute(
        "INSERT INTO steps VALUES (0, 15, 3, 0, X'A201060A04646F6E65')",
        [],
    )?;
    drop(database);
    let ended = recv_until(&mut rx, |e| e["type"] == "turn.terminal")
        .await
        .ok_or("the silent turn did not end")?;
    assert_eq!(ended["status"], "completed");
    session.close().await?;
    let _ = std::fs::remove_dir_all(&profile);
    Ok(())
}
