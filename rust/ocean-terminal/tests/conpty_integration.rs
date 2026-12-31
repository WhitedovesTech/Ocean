#![forbid(unsafe_code)]

use std::{
    path::PathBuf,
    process::{Command, Stdio},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use ocean_terminal::{
    AttachInput, Config, LaunchInput, ObserveInput, TerminalAttachStreamEvent, TerminalManager,
    TerminalMetadataStreamEvent, WriteInput,
};

fn make_temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "ocean-term-test-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn launch(thread_id: &str, cwd: &std::path::Path, shell: &str) -> LaunchInput {
    LaunchInput {
        thread_id: thread_id.into(),
        terminal_id: "term-1".into(),
        cwd: cwd.to_string_lossy().into_owned(),
        env: [("OCEAN_TERMINAL_SHELL".to_string(), shell.to_string())].into(),
        ..LaunchInput::default()
    }
}

fn observe(thread_id: &str) -> ObserveInput {
    ObserveInput {
        thread_id: thread_id.into(),
        terminal_id: "term-1".into(),
        supports_sequence_state: true,
        ..ObserveInput::default()
    }
}

fn type_text(
    manager: &Arc<TerminalManager>,
    thread_id: &str,
    data: &str,
    expected_pid: Option<u32>,
) -> Result<(), ocean_terminal::TerminalError> {
    manager.write(
        &WriteInput {
            thread_id: thread_id.into(),
            terminal_id: "term-1".into(),
            data: data.into(),
            expected_pid,
            ..WriteInput::default()
        },
        None,
        &|| true,
    )
}

/// Reads a session's events on its own thread, answering ConPTY's cursor
/// position query, which history leaves out.
fn answer_queries(
    manager: &Arc<TerminalManager>,
    thread_id: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut events = manager.observe(observe(thread_id))?;
    let manager = manager.clone();
    let thread_id = thread_id.to_string();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()?;
    thread::spawn(move || {
        runtime.block_on(async move {
            while let Some(batch) = events.next().await {
                for event in batch {
                    let data = match event {
                        TerminalAttachStreamEvent::Output { data, .. } => data,
                        TerminalAttachStreamEvent::Snapshot { snapshot } => snapshot.history,
                        TerminalAttachStreamEvent::Closed { .. } => return,
                        _ => continue,
                    };
                    if data.contains("\x1b[6n") {
                        let _ = type_text(&manager, &thread_id, "\x1b[1;1R", None);
                    }
                }
            }
        });
    });
    Ok(())
}

fn wait_for_history(
    manager: &TerminalManager,
    thread_id: &str,
    needle: &str,
    timeout: Duration,
) -> String {
    let deadline = Instant::now() + timeout;
    loop {
        let history = manager
            .snapshot(&observe(thread_id))
            .map(|snapshot| snapshot.history)
            .unwrap_or_default();
        if history.contains(needle) || Instant::now() >= deadline {
            return history;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(windows)]
fn pid_alive(pid: u32) -> bool {
    let out = Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output();
    match out {
        Ok(o) => String::from_utf8_lossy(&o.stdout).contains(&pid.to_string()),
        Err(_) => false,
    }
}

#[cfg(windows)]
#[test]
fn conpty_unicode_resize_ctrl_c_replay_and_exit_code() -> Result<(), Box<dyn std::error::Error>> {
    // As when the server is started in its own process group.
    ocean_windows::set_ctrl_c_ignored(true)?;
    let dir = make_temp_dir("basic");
    let manager = TerminalManager::new(Config::default());
    let mut input = launch("th-1", &dir, "powershell.exe");
    input.cols = Some(100);
    input.rows = Some(28);
    let opened = manager.open(input)?;
    let pid = opened.pid.ok_or("missing pid")?;
    answer_queries(&manager, "th-1")?;

    // Shared viewer resize: narrow viewer shrinks grid, detaching restores wider viewer.
    let viewer = |cols, rows| AttachInput {
        observe: observe("th-1"),
        cols: Some(cols),
        rows: Some(rows),
        ..AttachInput::default()
    };
    let _wide = manager.attach(viewer(120, 30), "wide")?;
    let attached = manager.snapshot(&observe("th-1"))?;
    let narrow = manager.attach(viewer(80, 20), "narrow")?;
    let grid = manager.snapshot(&observe("th-1"))?;
    assert_eq!((grid.cols, grid.rows), (Some(80), Some(20)));
    drop(narrow);
    let grid = manager.snapshot(&observe("th-1"))?;
    assert_eq!((grid.cols, grid.rows), (Some(120), Some(30)));

    // Unicode + wide CJK + emoji output round-trip (split literal so echo cannot match).
    type_text(
        &manager,
        "th-1",
        "[Console]::OutputEncoding=[System.Text.Encoding]::UTF8; Write-Output ('OCEAN_' + 'UNI_日本語_🌍_OK')\r",
        Some(pid),
    )?;
    let history = wait_for_history(
        &manager,
        "th-1",
        "OCEAN_UNI_日本語_🌍_OK",
        Duration::from_secs(20),
    );
    assert!(
        history.contains("OCEAN_UNI_日本語_🌍_OK"),
        "expected Unicode output, got: {history:?}"
    );

    // Reconnect incremental replay carries the new output without full snapshot resend.
    let replay = manager.snapshot(&ObserveInput {
        after_sequence: attached.sequence,
        session_generation: attached.session_generation.clone(),
        ..observe("th-1")
    })?;
    assert_eq!(replay.incremental, Some(true));
    assert!(replay.history.contains("OCEAN_UNI_日本語_🌍_OK"));

    // Ctrl+C interrupts a sleeping command cleanly.
    type_text(
        &manager,
        "th-1",
        "Write-Output ('BEFORE_' + 'SLEEP'); Start-Sleep -Seconds 30\r",
        Some(pid),
    )?;
    let _ = wait_for_history(&manager, "th-1", "BEFORE_SLEEP", Duration::from_secs(8));
    thread::sleep(Duration::from_millis(250));
    type_text(&manager, "th-1", "\x03", Some(pid))?;
    thread::sleep(Duration::from_millis(500));
    type_text(
        &manager,
        "th-1",
        "Write-Output ('AFTER_' + 'CTRL_C')\r",
        Some(pid),
    )?;
    let history = wait_for_history(&manager, "th-1", "AFTER_CTRL_C", Duration::from_secs(8));
    assert!(
        history.contains("AFTER_CTRL_C"),
        "Ctrl+C did not recover prompt: {history:?}"
    );

    // Exit code propagation.
    thread::sleep(Duration::from_millis(200));
    type_text(&manager, "th-1", "exit 7\r", Some(pid))?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let snapshot = manager.snapshot(&observe("th-1"))?;
        if snapshot.exit_code.is_some() || Instant::now() >= deadline {
            assert_eq!(snapshot.exit_code, Some(7), "{:?}", snapshot.status);
            break;
        }
        thread::sleep(Duration::from_millis(40));
    }

    manager.close("th-1", Some("term-1"), false);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[cfg(windows)]
#[test]
fn a_shell_shows_output_before_any_client_answers_it() -> Result<(), Box<dyn std::error::Error>> {
    let dir = make_temp_dir("unanswered");
    let manager = TerminalManager::new(Config::default());
    let pid = manager.open(launch("th-u", &dir, "cmd.exe"))?.pid;
    // No viewer exists, so nothing answers the console's startup question.
    type_text(&manager, "th-u", "echo SHOWN_^ANYWAY\r", pid)?;
    let history = wait_for_history(&manager, "th-u", "SHOWN_ANYWAY", Duration::from_secs(20));
    assert!(history.contains("SHOWN_ANYWAY"), "{history:?}");
    manager.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[cfg(windows)]
#[test]
fn attached_viewers_own_the_grid() -> Result<(), Box<dyn std::error::Error>> {
    let dir = make_temp_dir("grid");
    let manager = TerminalManager::new(Config::default());
    let mut input = launch("th-g", &dir, "cmd.exe");
    input.cols = Some(100);
    input.rows = Some(30);
    manager.open(input.clone())?;
    let viewer = || AttachInput {
        observe: observe("th-g"),
        cols: Some(100),
        rows: Some(30),
        ..AttachInput::default()
    };
    let grid = || {
        manager
            .snapshot(&observe("th-g"))
            .map(|snapshot| (snapshot.cols, snapshot.rows))
    };
    let _first = manager.attach(viewer(), "one")?;
    manager.resize("th-g", "term-1", 120, 40, Some("one"))?;
    // The same viewer attaching again resends its first size.
    let _again = manager.attach(viewer(), "one")?;
    assert_eq!(grid()?, (Some(120), Some(40)));
    // Opening with other sizes, or restarting, keeps the viewers' grid.
    input.env.insert("OCEAN_GRID".into(), "1".into());
    let restarted = manager.open(input)?;
    assert_eq!((restarted.cols, restarted.rows), (Some(120), Some(40)));
    manager.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[cfg(windows)]
#[test]
fn history_is_kept_on_disk_without_the_queries_and_activity_is_reported()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = make_temp_dir("history");
    let config = || Config {
        history_dir: Some(dir.join("history")),
        ..Config::default()
    };
    let manager = TerminalManager::new(config());
    let pid = manager.open(launch("th-h", &dir, "cmd.exe"))?.pid;
    answer_queries(&manager, "th-h")?;
    let mut metadata = manager.subscribe_metadata();
    type_text(
        &manager,
        "th-h",
        "echo KEPT_^LINE && ping -n 6 127.0.0.1 >nul\r",
        pid,
    )?;
    let history = wait_for_history(&manager, "th-h", "KEPT_LINE", Duration::from_secs(20));
    assert!(history.contains("KEPT_LINE"), "{history:?}");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()?;
    let running = runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(event) = metadata.next().await {
                if let TerminalMetadataStreamEvent::Upsert { terminal } = event
                    && terminal.has_running_subprocess
                {
                    return Some(terminal.label);
                }
            }
            None
        })
        .await
    })?;
    assert_eq!(running.as_deref(), Some("PING"), "the running command");
    drop(metadata);
    manager.close("th-h", Some("term-1"), false);

    let later = TerminalManager::new(config());
    let opened = later.open(launch("th-h", &dir, "cmd.exe"))?;
    assert!(opened.history.contains("KEPT_LINE"), "{:?}", opened.history);
    assert!(!opened.history.contains("\x1b[6n"), "{:?}", opened.history);
    later.close("th-h", Some("term-1"), true);
    let empty = later.open(launch("th-h", &dir, "cmd.exe"))?;
    assert!(!empty.history.contains("KEPT_LINE"));
    later.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn no_shell_starts_after_shutdown() -> Result<(), Box<dyn std::error::Error>> {
    let dir = make_temp_dir("shutdown");
    let manager = TerminalManager::new(Config::default());
    manager.shutdown();
    let opened = manager.open(launch("th-late", &dir, "powershell.exe"));
    assert!(matches!(
        opened,
        Err(ocean_terminal::TerminalError::Unavailable)
    ));
    assert!(manager.list().is_empty());
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[cfg(windows)]
#[test]
fn close_kills_only_terminal_process_tree_and_supports_many_idle_terminals()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = make_temp_dir("tree");
    let pid_file = dir.join("grandchild.pid");

    // Start an unrelated sibling process that MUST survive close().
    let mut sibling = Command::new("powershell.exe")
        .args([
            "-NoLogo",
            "-NoProfile",
            "-Command",
            "Start-Sleep -Seconds 60",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let sibling_pid = sibling.id();

    let manager = TerminalManager::new(Config::default());
    let open = manager.open(launch("th-tree", &dir, "powershell.exe"))?;
    let shell_pid = open.pid.ok_or("missing shell pid")?;
    answer_queries(&manager, "th-tree")?;

    // Spawn a grandchild process inside the terminal and record its PID (split literal so echo cannot match).
    let spawn_cmd = format!(
        "$p = Start-Process -FilePath 'powershell.exe' -ArgumentList '-NoLogo','-NoProfile','-Command','Start-Sleep -Seconds 60' -PassThru -WindowStyle Hidden; Set-Content -Path '{}' -Value $p.Id; Write-Output ('GC_' + 'READY')\r",
        pid_file.to_string_lossy().replace('\'', "''")
    );
    type_text(&manager, "th-tree", &spawn_cmd, Some(shell_pid))?;
    let hist = wait_for_history(&manager, "th-tree", "GC_READY", Duration::from_secs(20));
    assert!(
        hist.contains("GC_READY"),
        "grandchild spawn failed: {hist:?}"
    );
    let gc_pid: u32 = std::fs::read_to_string(&pid_file)?.trim().parse()?;
    assert!(pid_alive(gc_pid), "grandchild should be alive before close");

    // Close the terminal: shell and grandchild must die; sibling must survive.
    manager.close("th-tree", Some("term-1"), false);
    thread::sleep(Duration::from_millis(500));
    let shell_alive = pid_alive(shell_pid);
    let gc_alive = pid_alive(gc_pid);
    let sibling_alive = pid_alive(sibling_pid);
    if gc_alive {
        let _ = Command::new("taskkill")
            .args(["/F", "/PID", &gc_pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = sibling.kill();
    let _ = sibling.wait();
    assert!(!shell_alive, "shell PID {shell_pid} survived close");
    assert!(!gc_alive, "grandchild PID {gc_pid} survived close");
    assert!(
        sibling_alive,
        "unrelated sibling PID {sibling_pid} was killed!"
    );

    // Open 10 concurrent terminals cleanly and close them all.
    for i in 0..10 {
        let opened = manager.open(launch(&format!("th-many-{i}"), &dir, "cmd.exe"))?;
        assert!(opened.pid.is_some());
    }
    assert_eq!(manager.list().len(), 10);
    manager.shutdown();
    assert_eq!(manager.list().len(), 0);

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
