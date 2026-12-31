#![forbid(unsafe_code)]

use std::{error::Error, path::PathBuf};

use ocean_terminal::{
    Config, LaunchInput, ObserveInput, OutputWindow, TerminalAttachStreamEvent, TerminalManager,
    WriteInput, coalesce_batch, retain_terminal_snapshot_history, sanitize::sanitize_chunk,
    skip_terminal_snapshot_continuation, terminal_sequence_end, terminal_sequence_state_after,
};
use serde_json::{Value, json};

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first().map(String::as_str) else {
        return Err("Usage: terminal_probe <protocol-check|pty-smoke> ...".into());
    };
    match cmd {
        "protocol-check" => run_protocol_check(),
        "sanitize-check" => run_sanitize_check(),
        "pty-smoke" => run_pty_smoke(&args[1..]),
        "idle-cpu" => run_idle_cpu(&args[1..]),
        other => Err(format!("Unknown subcommand: {other}").into()),
    }
}

/// Reads JSON test cases on stdin and outputs Rust's protocol answers for Node comparison.
fn run_protocol_check() -> Result<(), Box<dyn Error>> {
    let mut raw = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin(), &mut raw)?;
    let input: Value = serde_json::from_str(&raw)?;
    let cases = input
        .get("historyCases")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut history_out = Vec::new();
    for c in cases {
        let history = c.get("history").and_then(Value::as_str).unwrap_or("");
        let max_bytes = c.get("maxBytes").and_then(Value::as_u64).unwrap_or(0) as usize;
        let snap = retain_terminal_snapshot_history(history, max_bytes);
        history_out.push(json!({
            "history": snap.history,
            "historySequenceState": snap.history_sequence_state,
        }));
    }

    let seq_cases = input
        .get("sequenceCases")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut seq_out = Vec::new();
    for c in seq_cases {
        let state = c.get("state").and_then(Value::as_u64).unwrap_or(0) as u32;
        let text = c.get("text").and_then(Value::as_str).unwrap_or("");
        let next_state = terminal_sequence_state_after(state, text);
        let end = terminal_sequence_end(state, text);
        let (skip_state, skip_data) = skip_terminal_snapshot_continuation(state, text);
        seq_out.push(json!({
            "stateAfter": next_state,
            "end": end,
            "skipState": skip_state,
            "skipData": skip_data,
        }));
    }

    let batch = coalesce_batch(vec![
        TerminalAttachStreamEvent::Output {
            thread_id: "t1".into(),
            terminal_id: "term-1".into(),
            sequence: Some(1),
            data: "a".into(),
        },
        TerminalAttachStreamEvent::Output {
            thread_id: "t1".into(),
            terminal_id: "term-1".into(),
            sequence: Some(2),
            data: "b".into(),
        },
    ]);
    let mut win = OutputWindow::new(true);
    win.record_send(65_536, 0.0);
    let full_after_send = win.is_full();
    win.record_ack(2.0, 1);

    println!(
        "{}",
        json!({
            "history": history_out,
            "sequence": seq_out,
            "coalesced": batch,
            "windowFullAfterSend": full_after_send,
            "windowLimitAfterFastAck": win.limit(),
        })
    );
    Ok(())
}

/// Sanitizes chunk sequences on stdin for comparison with Node.
fn run_sanitize_check() -> Result<(), Box<dyn Error>> {
    let mut raw = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin(), &mut raw)?;
    let cases: Vec<Vec<String>> = serde_json::from_str(&raw)?;
    let out: Vec<Value> = cases
        .iter()
        .map(|chunks| {
            let mut pending = String::new();
            let steps: Vec<Value> = chunks
                .iter()
                .map(|chunk| {
                    let mut omitted = Vec::new();
                    let result = sanitize_chunk(&pending, chunk, Some(&mut omitted));
                    pending = result.pending;
                    json!({
                        "visible": result.visible,
                        "pending": pending,
                        "omitted": omitted,
                    })
                })
                .collect();
            Value::Array(steps)
        })
        .collect();
    println!("{}", Value::Array(out));
    Ok(())
}

fn run_pty_smoke(args: &[String]) -> Result<(), Box<dyn Error>> {
    let cwd = args
        .first()
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let mgr = TerminalManager::new(Config::default());
    let open = mgr.open(launch("t-smoke", &cwd))?;
    let observe = ObserveInput {
        thread_id: "t-smoke".into(),
        terminal_id: "term-1".into(),
        ..ObserveInput::default()
    };
    mgr.write(
        &WriteInput {
            thread_id: "t-smoke".into(),
            terminal_id: "term-1".into(),
            data: "echo OCEAN_OK && exit 0\r".into(),
            expected_pid: open.pid,
            ..WriteInput::default()
        },
        None,
        &|| true,
    )?;
    std::thread::sleep(std::time::Duration::from_millis(800));
    let after = mgr.snapshot(&ObserveInput {
        after_sequence: open.sequence,
        session_generation: open.session_generation.clone(),
        ..observe
    })?;
    println!(
        "{}",
        json!({
            "pid": open.pid,
            "cols": open.cols,
            "rows": open.rows,
            "incremental": after.incremental,
            "historyLen": after.history.len(),
            "exitCode": after.exit_code,
        })
    );
    mgr.close("t-smoke", Some("term-1"), false);
    Ok(())
}

fn launch(thread_id: &str, cwd: &std::path::Path) -> LaunchInput {
    LaunchInput {
        thread_id: thread_id.into(),
        terminal_id: "term-1".into(),
        cwd: cwd.to_string_lossy().into_owned(),
        env: [("OCEAN_TERMINAL_SHELL".to_string(), "cmd.exe".to_string())].into(),
        ..LaunchInput::default()
    }
}

fn run_idle_cpu(args: &[String]) -> Result<(), Box<dyn Error>> {
    let count: usize = args.first().and_then(|s| s.parse().ok()).unwrap_or(5);
    let mgr = TerminalManager::new(Config::default());
    let cwd = std::env::temp_dir();
    for i in 0..count {
        let _ = mgr.open(launch(&format!("t-idle-{i}"), &cwd))?;
    }
    println!("READY pid={} count={count}", std::process::id());
    std::io::Write::flush(&mut std::io::stdout())?;
    let mut line = String::new();
    let _ = std::io::BufRead::read_line(&mut std::io::stdin().lock(), &mut line);
    mgr.shutdown();
    Ok(())
}
