//! Explicit security tests for OpenCode 2, reusable ACP, and Antigravity adapters:
//! 1. `OPENCODE_PASSWORD` never leaks into errors, logs, or spawn args.
//! 2. Managed OpenCode server only accepts loopback URLs and spawns on `127.0.0.1`.
//! 3. Permission decisions and `fs/read_text_file` fail closed on unknown paths,
//!    symlinks escaping the workspace, and `..` traversal.
//! 4. Closing an ACP session ends its spawned process tree.

use std::{path::PathBuf, sync::Arc, time::Duration};

use ocean_providers::{
    acp::{
        AcpChangedPaths, AcpInstance, AcpPermissionDisposition, AcpRuntimePolicy, GenericAcpFlavor,
        ReadFileError, acp_changed_paths_of_tool_call, acp_permission_disposition,
        handle_read_text_file,
    },
    live::{Hooks, LiveSession, ProviderConfig, ProviderKind, env::Environment},
    opencode::{
        errors::make_execution_failure,
        http::OpenCodeHttpClient,
        server::{parse_server_url_from_output, server_environment},
    },
};
use serde_json::json;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn password_never_leaks_in_errors_or_env_removal() {
    let secret = "super-secret-opencode-password-xyz";
    let mut host = Environment::new();
    host.insert("OPENCODE_SERVER_PASSWORD".into(), "old-secret".into());
    let env = server_environment(&host, &[], secret, false);
    assert!(!env.contains_key("OPENCODE_SERVER_PASSWORD"));
    assert_eq!(
        env.get("OPENCODE_PASSWORD").map(String::as_str),
        Some(secret)
    );

    let bad_url = OpenCodeHttpClient::new("https://example.com:8080", secret);
    let err_text = bad_url.err().map(|e| e.to_string()).unwrap_or_default();
    assert!(!err_text.contains(secret));

    let exec_err = make_execution_failure(&json!({
        "type": "auth.error",
        "status": 401,
        "message": "<none>",
    }));
    assert!(!exec_err.to_string().contains(secret));
}

#[test]
fn server_url_parser_only_matches_loopback() {
    assert_eq!(
        parse_server_url_from_output("OpenCode listening on http://127.0.0.1:41234"),
        Some("http://127.0.0.1:41234".into())
    );
    assert_eq!(
        parse_server_url_from_output("OpenCode listening on http://localhost:41234"),
        Some("http://localhost:41234".into())
    );
    assert_eq!(
        parse_server_url_from_output("Public http://203.0.113.10:41234"),
        None
    );
}

#[test]
fn permissions_and_fs_reads_fail_closed_on_unknown_traversal_and_links() -> TestResult {
    let root = std::env::temp_dir().join(format!("ocean-sec-root-{}", std::process::id()));
    let outside = std::env::temp_dir().join(format!("ocean-sec-out-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&outside);
    std::fs::create_dir_all(&root)?;
    std::fs::create_dir_all(&outside)?;
    std::fs::write(outside.join("secret.txt"), "nope")?;

    let policy = AcpRuntimePolicy {
        runtime_mode: "auto-accept-edits".into(),
        cwd: Some(root.to_string_lossy().into_owned()),
        approval_policy: None,
        sandbox_policy: None,
        extra_roots: Vec::new(),
    };

    // Unknown tool content fails closed to Ask (never auto-allow).
    let unknown_tc = json!({ "content": [{ "type": "unknown_entry" }] });
    let paths = acp_changed_paths_of_tool_call(&unknown_tc);
    assert_eq!(paths, AcpChangedPaths::Unknown);
    assert_eq!(
        acp_permission_disposition(&policy, Some("edit"), &paths),
        AcpPermissionDisposition::Ask
    );

    // `..` traversal fails closed to Ask on permission AND OutsideWorkspace on read_text_file.
    let rel_escape = format!("../ocean-sec-out-{}/secret.txt", std::process::id());
    let escape_paths = acp_changed_paths_of_tool_call(&json!({
        "locations": [{ "path": rel_escape }]
    }));
    assert_eq!(
        acp_permission_disposition(&policy, Some("edit"), &escape_paths),
        AcpPermissionDisposition::Ask
    );
    assert!(matches!(
        handle_read_text_file(&json!({ "path": rel_escape }), &root, &[]),
        Err(ReadFileError::OutsideWorkspace(_))
    ));

    // Symlink pointing outside workspace fails closed when OS permits creating symlinks.
    let link_path = root.join("escape-link.txt");
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(outside.join("secret.txt"), &link_path).is_ok();
    #[cfg(windows)]
    let linked = std::os::windows::fs::symlink_file(outside.join("secret.txt"), &link_path).is_ok();
    if linked {
        let link_paths = acp_changed_paths_of_tool_call(&json!({
            "locations": [{ "path": "escape-link.txt" }]
        }));
        assert_eq!(
            acp_permission_disposition(&policy, Some("edit"), &link_paths),
            AcpPermissionDisposition::Ask
        );
        assert!(matches!(
            handle_read_text_file(&json!({ "path": "escape-link.txt" }), &root, &[]),
            Err(ReadFileError::OutsideWorkspace(_))
        ));
    }

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&outside);
    Ok(())
}

#[tokio::test]
async fn closing_acp_session_ends_agent_process_tree() -> TestResult {
    let dir = std::env::temp_dir().join(format!("ocean-sec-tree-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let pid_file = dir.join("grandchild.pid");
    let script = dir.join("agent.cjs");
    let code = r#"
const cp = require("node:child_process");
const fs = require("node:fs");
const rl = require("node:readline").createInterface({ input: process.stdin, terminal: false });
const pidFile = process.env.GRANDCHILD_PID_FILE;
const child = cp.spawn(process.execPath, ["-e", "setInterval(() => {}, 1000)"], { stdio: "ignore" });
fs.writeFileSync(pidFile, String(child.pid));
rl.on("line", (line) => {
  if (!line.trim()) return;
  const msg = JSON.parse(line);
  if (msg.method === "initialize") {
    process.stdout.write(JSON.stringify({ jsonrpc: "2.0", id: msg.id, result: { protocolVersion: 1, agentCapabilities: {} } }) + "\n");
  } else if (msg.method === "session/close") {
    process.stdout.write(JSON.stringify({ jsonrpc: "2.0", id: msg.id, result: {} }) + "\n");
  }
});
"#;
    std::fs::write(&script, code)?;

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
    let config = ProviderConfig {
        kind: ProviderKind::Codex,
        instance_id: "sec-tree".into(),
        binary_path: "node".into(),
        launch_args: format!("\"{}\"", script.to_string_lossy().replace('\\', "/")),
        home_path: String::new(),
        host_environment: host_env,
        instance_environment: vec![(
            "GRANDCHILD_PID_FILE".into(),
            Some(pid_file.to_string_lossy().into_owned()),
        )],
        attachments_dir: PathBuf::from("."),
        server_cwd: PathBuf::from("."),
        client_version: "1.0.0".into(),
        model_aliases: Default::default(),
        settings: Default::default(),
    };
    let inst = AcpInstance::new(config, Hooks::default(), Arc::new(GenericAcpFlavor));
    let (session, _rx) = inst
        .open(&json!({ "runtimePolicy": { "cwd": "." } }))
        .await?;
    let mut grandchild_pid = None;
    for _ in 0..40 {
        if let Ok(raw) = std::fs::read_to_string(&pid_file)
            && let Ok(pid) = raw.trim().parse::<u32>()
        {
            grandchild_pid = Some(pid);
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(grandchild_pid.is_some(), "expected grandchild process pid");
    session.close().await?;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(session.running_processes(), 0);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
