//! Running a project's setup script in a terminal and following it to its end,
//! as Node's `project/ProjectSetupScriptRunner.ts`.

use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use ocean_terminal::{
    LaunchInput, ObserveInput, Subscription, TerminalAttachStreamEvent as Event, TerminalManager,
    WriteInput,
};
use serde_json::Value;
use tokio::{runtime::Handle, time::Instant};

const SENTINEL: &str = "__OCEAN_SETUP_DONE__";
const LINE_MAX: usize = 400;
const PARTIAL_MAX: usize = 4_096;
/// Longer than one activity poll, so a startup prompt is seen as busy first.
const QUIET: Duration = Duration::from_secs(3);
/// Canonical terminal input caps a line below 1 KiB on Linux.
const POSIX_MAX_LINE: usize = 1_023;
const POSIX_APPEND: &str = r#"__ocean_command="$__ocean_command""#;
const PASTE_ON: &str = "\x1b[?2004h";
const PASTE_OFF: &str = "\x1b[?2004l";

/// The script that runs when a worktree is made: `setupProjectScript` of
/// `packages/shared/src/projectScripts.ts`.
pub(crate) fn setup_of(settings: &Value, project_id: &str, own: &Value) -> Option<Value> {
    scripts_of(settings, project_id, own)
        .into_iter()
        .find(|script| script["runOnWorktreeCreate"] == true)
}

/// `resolveProjectScripts`.
pub(crate) fn scripts_of(settings: &Value, project_id: &str, own: &Value) -> Vec<Value> {
    let empty = Vec::new();
    let list = |value: &Value| value.as_array().cloned();
    let defaults = || list(&settings["defaultProjectScripts"]).unwrap_or_else(|| empty.clone());
    if let Some(chosen) =
        list(&settings["projectSettingsOverrides"][project_id]["defaultProjectScripts"])
    {
        chosen
    } else if settings["projectSettingsFolded"] == true {
        defaults()
    } else {
        match settings["projectScriptOverrides"].get(project_id) {
            Some(Value::Null) => defaults(),
            Some(legacy) => list(legacy).unwrap_or_default(),
            None => list(own)
                .filter(|own| !own.is_empty())
                .unwrap_or_else(defaults),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Shell {
    Posix,
    Fish,
    Nushell,
    Pwsh,
    Cmd,
}

fn shell_of(program: &str) -> Shell {
    let name = program
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(program)
        .to_lowercase();
    match name.strip_suffix(".exe").unwrap_or(&name) {
        "cmd" => Shell::Cmd,
        "fish" => Shell::Fish,
        "nu" => Shell::Nushell,
        "pwsh" | "pwsh-preview" | "powershell" => Shell::Pwsh,
        _ => Shell::Posix,
    }
}

fn encode_posix(character: char) -> String {
    match character {
        '\'' => "'\\''".to_string(),
        '\\' => "\\0134".to_string(),
        c if (c as u32) <= 0x1f || c as u32 == 0x7f => format!("\\0{:03o}", c as u32),
        c => c.to_string(),
    }
}

/// Line editors run each submitted line on its own, so every line is complete.
fn wrap_posix(command: &str, sentinel: &str) -> String {
    let normalized = command.replace("\r\n", "\n");
    let encoded: String = normalized.chars().map(encode_posix).collect();
    // The `_` keeps trailing newlines; the subshell contains exits and syntax errors.
    let evaluate = |payload: &str| {
        format!(
            "( __ocean_command=$(printf '%b_' {payload}); eval \"${{__ocean_command%_}}\" ); printf '\\n{sentinel}%s\\n' \"$?\""
        )
    };
    let inline = evaluate(&format!("'{encoded}'"));
    if inline.len() + 2 <= POSIX_MAX_LINE {
        return inline;
    }
    let max_chunk = POSIX_MAX_LINE - (POSIX_APPEND.len() + 4);
    let mut lines = Vec::new();
    let mut prefix = "__ocean_command=";
    let mut chunk = String::new();
    for character in normalized.chars() {
        let encoded = encode_posix(character);
        if chunk.len() + encoded.len() > max_chunk {
            lines.push(format!("{prefix}'{chunk}'"));
            prefix = POSIX_APPEND;
            chunk.clear();
        }
        chunk.push_str(&encoded);
    }
    lines.push(format!("{prefix}'{chunk}'"));
    lines.push(format!(
        "{}; unset __ocean_command",
        evaluate("\"$__ocean_command\"")
    ));
    // The leading space keeps every line out of history, as a short command is.
    lines.join("\r ")
}

fn wrap(command: &str, shell: Shell, sentinel: &str) -> String {
    let body = command.replace("\r\n", "\r").replace('\n', "\r");
    match shell {
        Shell::Pwsh => {
            // PowerShell also reads typographic apostrophes as single quotes.
            let mut script = String::new();
            for c in format!("\r{body}\r").chars() {
                script.push(c);
                if matches!(c, '\'' | '\u{2018}'..='\u{201b}') {
                    script.push(c);
                }
            }
            [
                format!("$global:LASTEXITCODE = $null; $global:__oceanok = $null; $__oceans = '{script}'"),
                // Parsed at run time: a syntax error or a throw would otherwise drop the sentinel.
                // `exit` ends this shell, so a script with one that fits a Windows command line runs in a child.
                // Keep lines under 1,023 bytes so macOS PTYs don't hold the line waiting for a cursor reply.
                "try { $__oceana = [scriptblock]::Create($__oceans).Ast; $__oceane = @($__oceana.EndBlock, $__oceana.ProcessBlock, $__oceana.BeginBlock) | Where-Object { $_ } | Select-Object -First 1; if ($__oceane) { $__oceans = $__oceans.Insert($__oceane.Extent.EndOffset - [int](-not $__oceane.Unnamed), [char]13 + '$global:__oceanok = $?' + [char]13) };\r$__oceanq = $__oceans -replace '[''\\u2018-\\u201b]', '$0$0'; if ($__oceanq.Length -lt 10000 -and $__oceana.Find({ $args[0] -is [System.Management.Automation.Language.ExitStatementAst] }, $true)) { & (Get-Process -Id $PID).Path -EncodedCommand ([Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes('$global:LASTEXITCODE = $null; try { & ([scriptblock]::Create(''' + $__oceanq + ''')) } catch { $_ | Out-Host; exit 1 }; exit $(if ($LASTEXITCODE) { $LASTEXITCODE } elseif ($false -eq $global:__oceanok) { 1 } else { 0 })'))) } else { & ([scriptblock]::Create($__oceans)) }; $__oceanc = if ($LASTEXITCODE) { $LASTEXITCODE } elseif ($false -eq $__oceanok) { 1 } else { 0 } } catch { $_ | Out-Host; $__oceanc = 1 }".to_string(),
                format!("Write-Host \"{sentinel}$__oceanc\""),
            ]
            .join("; ")
        }
        Shell::Fish => format!("begin\r{body}\rend; printf '\\n{sentinel}%s\\n' $status"),
        Shell::Nushell => {
            let mut escaped = String::new();
            for c in command.chars() {
                match c {
                    '"' | '\\' => {
                        escaped.push('\\');
                        escaped.push(c);
                    }
                    c if (c as u32) <= 0x1f => {
                        escaped.push_str(&format!("\\u{{{:x}}}", c as u32));
                    }
                    c => escaped.push(c),
                }
            }
            [
                "$env.LAST_EXIT_CODE = 0".to_string(),
                "let __oceanf = try { mktemp --tmpdir-path $env.OCEAN_WORKTREE_PATH --suffix .nu .ocean-setup-XXXXXXXX } catch {|e| print -e $e.msg; null }".to_string(),
                format!("if $__oceanf == null {{ $env.LAST_EXIT_CODE = 1 }} else {{ try {{ [$\"rm --permanent ($__oceanf | to nuon)\" \"{escaped}\"] | str join (char newline) | save --force --raw $__oceanf; ^$nu.current-exe --login --commands $\"cd ($env.OCEAN_WORKTREE_PATH | to nuon); source ($__oceanf | to nuon)\" }} catch {{|e| if $e != null and $e.exit_code? == null {{ print -e $e.msg }}; if $env.LAST_EXIT_CODE == 0 {{ $env.LAST_EXIT_CODE = 1 }} }} }}"),
                "let __oceanc = $env.LAST_EXIT_CODE".to_string(),
                "try { if $__oceanf != null and ($__oceanf | path exists) { rm --permanent $__oceanf } } catch {|e| print -e $e.msg }".to_string(),
                format!("print $\"\\n{sentinel}($__oceanc)\""),
            ]
            .join("; ")
        }
        Shell::Posix | Shell::Cmd => wrap_posix(command, sentinel),
    }
}

/// ECMA-48 sequences and control characters, taken out of a line of output.
fn plain_text(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.next() {
                Some('[') => while chars.next().is_some_and(|c| !('@'..='~').contains(&c)) {},
                Some(']') => {
                    while let Some(c) = chars.next() {
                        if c == '\x07' || (c == '\x1b' && chars.next() == Some('\\')) {
                            break;
                        }
                    }
                }
                Some(c) if (' '..='/').contains(&c) => {
                    while chars.next().is_some_and(|c| (' '..='/').contains(&c)) {}
                }
                _ => {}
            }
        } else if !matches!(c, '\x00'..='\x08' | '\x0b' | '\x0c' | '\x0e'..='\x1f' | '\x7f') {
            out.push(c);
        }
    }
    out
}

/// A setup script typed into its terminal.
pub(crate) struct Running {
    pub terminal_id: String,
    subscription: Subscription,
    manager: Arc<TerminalManager>,
    thread_id: String,
    pid: u32,
    sentinel: String,
    echoed: Vec<String>,
    line: String,
}

pub(crate) struct Script<'a> {
    pub thread_id: &'a str,
    pub id: &'a str,
    pub command: &'a str,
    pub project_root: &'a str,
    pub worktree: &'a str,
    /// A settle script's own terminal; a setup script reuses the one of its id.
    pub settle_terminal: Option<&'a str>,
    /// Asked as the command is typed: the shell takes a while to start, and
    /// who may run the project's code can change meanwhile.
    pub may_type: &'a dyn Fn() -> bool,
}

/// Opens the terminal and types the script. `None` when no shell started.
pub(crate) fn start(
    manager: &Arc<TerminalManager>,
    runtime: &Handle,
    script: &Script<'_>,
) -> Result<Option<Running>, String> {
    let thread_id = script.thread_id;
    let terminal_id = match script.settle_terminal {
        Some(terminal) => terminal.to_string(),
        None => {
            let terminal = format!("setup-{}", script.id);
            // A surviving setup shell may still hold a deleted folder.
            manager.close(thread_id, Some(&terminal), false);
            terminal
        }
    };
    let env: BTreeMap<String, String> = [
        ("OCEAN_PROJECT_ROOT", script.project_root),
        ("OCEAN_WORKTREE_PATH", script.worktree),
        // Before a client attaches, colour probes wait for replies nobody can send.
        ("COLORTERM", ""),
        // Project scripts keep the default shell.
        ("OCEAN_TERMINAL_SHELL", ""),
        ("NO_COLOR", "1"),
        ("FORCE_COLOR", "0"),
    ]
    .map(|(name, value)| (name.to_string(), value.to_string()))
    .into();
    manager
        .open(LaunchInput {
            thread_id: thread_id.to_string(),
            terminal_id: terminal_id.clone(),
            cwd: script.worktree.to_string(),
            worktree_path: Some(Some(script.worktree.to_string())),
            cols: None,
            rows: None,
            env,
        })
        .map_err(|error| error.to_string())?;
    let subscription = manager
        .observe(ObserveInput {
            thread_id: thread_id.to_string(),
            terminal_id: terminal_id.clone(),
            ..ObserveInput::default()
        })
        .map_err(|error| error.to_string())?;
    let Some((program, pid)) = manager.shell(thread_id, &terminal_id) else {
        return Ok(None);
    };
    let shell = shell_of(&program);
    let token = ocean_providers::live::random_uuid().replace('-', "");
    let sentinel = format!("{SENTINEL}_{token}:");
    if shell == Shell::Cmd {
        manager.close_idle(thread_id, &terminal_id, pid);
        return Err(format!(
            "Setup scripts cannot run in {program}: it cannot report when they end."
        ));
    }
    let command = wrap(script.command, shell, &sentinel);
    let mut running = Running {
        terminal_id: terminal_id.clone(),
        subscription,
        manager: manager.clone(),
        thread_id: thread_id.to_string(),
        pid,
        sentinel,
        echoed: command
            .split('\r')
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect(),
        line: String::new(),
    };
    // PowerShell has no sign that it reads a line; the others turn pasting on.
    let reading = shell != Shell::Pwsh && runtime.block_on(running.wait_ready());
    let data = if reading && shell == Shell::Posix {
        format!("\x1b[200~ {}\x1b[201~\r", command.replace('\r', "\n"))
    } else {
        format!(" {command}\r")
    };
    // Last thing before typing: the shell took a while to get here.
    if !(script.may_type)() {
        return Ok(None);
    }
    let written = manager.write(
        &WriteInput {
            thread_id: thread_id.to_string(),
            terminal_id,
            data,
            phase: None,
            binary: false,
            reply: false,
            expected_pid: Some(pid),
        },
        None,
        script.may_type,
    );
    if let Err(error) = written {
        eprintln!("the setup script was not typed: {error}");
        return Ok(None);
    }
    Ok(Some(running))
}

impl Running {
    /// Waits for the shell to read a line, or to stay quiet.
    async fn wait_ready(&mut self) -> bool {
        loop {
            match tokio::time::timeout(QUIET, self.subscription.next()).await {
                Ok(Some(events)) => {
                    for event in events {
                        match event {
                            Event::Output { data, .. } => {
                                if data.rfind(PASTE_ON) > data.rfind(PASTE_OFF) {
                                    return true;
                                }
                            }
                            Event::Exited { .. } | Event::Closed { .. } => return false,
                            _ => {}
                        }
                    }
                }
                _ => return false,
            }
        }
    }

    /// One line of output: the exit code if it is the sentinel's.
    fn read_line(&self, raw: &str, on_line: &dyn Fn(&str)) -> Option<Option<i32>> {
        // Anywhere on the line: the echo of the typed marker can share it.
        for (at, found) in raw.match_indices(&self.sentinel) {
            let after = &raw[at + found.len()..];
            let digits: String = after
                .chars()
                .enumerate()
                .take_while(|(index, c)| c.is_ascii_digit() || (*index == 0 && *c == '-'))
                .map(|(_, c)| c)
                .collect();
            if let Ok(code) = digits.parse() {
                return Some(Some(code));
            }
        }
        let cleaned = plain_text(raw);
        let cleaned = cleaned.trim_end();
        // The shell echoes what was typed after its prompt.
        let echo = self.echoed.iter().any(|echoed| {
            cleaned
                .strip_suffix(echoed.as_str())
                .is_some_and(|before| before.is_empty() || before.ends_with(char::is_whitespace))
        });
        if !cleaned.is_empty() && !cleaned.contains(&self.sentinel) && !echo {
            on_line(&cleaned.chars().take(LINE_MAX).collect::<String>());
        }
        None
    }

    fn feed(&mut self, data: &str, on_line: &dyn Fn(&str)) -> Option<Option<i32>> {
        for c in data.chars() {
            if c != '\r' && c != '\n' {
                self.line.push(c);
                continue;
            }
            let line = std::mem::take(&mut self.line);
            if let Some(code) = self.read_line(&line, on_line) {
                return Some(code);
            }
        }
        // Output without newlines is bounded; the sentinel has its own line.
        if self.line.len() > PARTIAL_MAX {
            let mut start = self.line.len() - PARTIAL_MAX;
            while !self.line.is_char_boundary(start) {
                start += 1;
            }
            self.line.drain(..start);
        }
        None
    }

    async fn follow(&mut self, on_line: &dyn Fn(&str), stop: &AtomicBool) -> Option<Option<i32>> {
        let mut checked = Instant::now();
        loop {
            if stop.load(Ordering::SeqCst) {
                return None;
            }
            let next = tokio::time::timeout(Duration::from_millis(100), self.subscription.next());
            let events = match next.await {
                Ok(Some(events)) => events,
                Ok(None) => return Some(None),
                Err(_) if checked.elapsed() < QUIET => continue,
                Err(_) => {
                    // A startup prompt waits on a line that has no newline yet.
                    checked = Instant::now();
                    let line = std::mem::take(&mut self.line);
                    if let Some(code) = self.read_line(&line, on_line) {
                        return Some(code);
                    }
                    continue;
                }
            };
            for event in events {
                match event {
                    Event::Snapshot { snapshot } => {
                        if let Some(code) = self.feed(&snapshot.history, &|_| {}) {
                            return Some(code);
                        }
                    }
                    Event::Output { data, .. } => {
                        if let Some(code) = self.feed(&data, on_line) {
                            return Some(code);
                        }
                    }
                    Event::Exited { .. } | Event::Closed { .. } => return Some(None),
                    _ => {}
                }
            }
        }
    }

    /// Follows the script to its end. The exit code is `None` when the terminal
    /// ended first; the whole result is `None` when `stop` was set, and the
    /// terminal is then closed.
    pub(crate) fn wait(
        mut self,
        runtime: &Handle,
        on_line: &dyn Fn(&str),
        stop: &AtomicBool,
    ) -> Option<Option<i32>> {
        let Some(code) = runtime.block_on(self.follow(on_line, stop)) else {
            self.manager
                .close(&self.thread_id, Some(&self.terminal_id), true);
            return None;
        };
        if code == Some(0) {
            // Gives the prompt a moment to be drawn, so the shell looks idle.
            std::thread::sleep(Duration::from_secs(1));
            self.manager
                .close_idle(&self.thread_id, &self.terminal_id, self.pid);
        }
        Some(code)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    #[allow(clippy::expect_used)]
    fn a_script_no_longer_permitted_is_not_typed() {
        let folder = std::env::temp_dir().join(format!("ocean-setup-{}", std::process::id()));
        std::fs::create_dir_all(&folder).expect("folder");
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime");
        let _entered = runtime.enter();
        let manager = ocean_terminal::TerminalManager::new(ocean_terminal::Config::default());
        let root = folder.to_string_lossy().into_owned();
        let run = |name: &str, permitted: bool| {
            super::start(
                &manager,
                runtime.handle(),
                &super::Script {
                    thread_id: "thread",
                    id: name,
                    command: &format!("echo ran > {name}.txt"),
                    project_root: &root,
                    worktree: &root,
                    settle_terminal: None,
                    may_type: &|| permitted,
                },
            )
            .expect("start")
            .is_some()
        };
        assert!(!run("refused", false));
        assert!(run("allowed", true));
        // The shell runs what was typed in its own time: minutes on a busy CI runner.
        for _ in 0..1_200 {
            if folder.join("allowed.txt").exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert!(folder.join("allowed.txt").exists());
        assert!(!folder.join("refused.txt").exists());
        manager.shutdown();
        let _ = std::fs::remove_dir_all(&folder);
    }

    // Temporary: does a shell lose a command typed before its first prompt?
    #[test]
    #[allow(clippy::expect_used)]
    fn zz_typed_before_the_prompt_arrives() {
        let folder = std::env::temp_dir().join(format!("ocean-early-{}", std::process::id()));
        std::fs::create_dir_all(&folder).expect("folder");
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime");
        let _entered = runtime.enter();
        let manager = ocean_terminal::TerminalManager::new(ocean_terminal::Config::default());
        let root = folder.to_string_lossy().into_owned();
        let mut report = Vec::new();
        for round in 0..12 {
            let name = format!("early{round}");
            let began = std::time::Instant::now();
            let started = super::start(
                &manager,
                runtime.handle(),
                &super::Script {
                    thread_id: "thread",
                    id: &name,
                    command: &format!("\"$($PSVersionTable.PSVersion)\" > {name}.txt"),
                    project_root: &root,
                    worktree: &root,
                    settle_terminal: None,
                    may_type: &|| true,
                },
            );
            let typed = began.elapsed().as_millis();
            let file = folder.join(format!("{name}.txt"));
            while !file.exists() && began.elapsed().as_secs() < 150 {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
            let version = std::fs::read(&file).map_or_else(
                |_| "MISSING".to_string(),
                |bytes| String::from_utf8_lossy(&bytes).chars().filter(char::is_ascii_graphic).collect(),
            );
            report.push(format!(
                "{round}:started={} typed={typed}ms done={}ms ps={version}",
                started.is_ok_and(|run| run.is_some()),
                began.elapsed().as_millis()
            ));
        }
        manager.shutdown();
        panic!("REPORT {}", report.join(" | "));
    }

    use super::*;

    #[test]
    fn nushell_wrapper_quotes_worktree_path_with_nuon() {
        let wrapped = wrap("echo hi", Shell::Nushell, "__OCEAN_SETUP_DONE___tok:");
        assert!(
            wrapped.contains("cd ($env.OCEAN_WORKTREE_PATH | to nuon);"),
            "expected nuon-quoted worktree path in: {wrapped}"
        );
        assert!(
            !wrapped.contains("cd $env.OCEAN_WORKTREE_PATH;"),
            "unquoted worktree path must not appear in: {wrapped}"
        );
    }

    #[test]
    fn pwsh_wrapper_runs_scripts_with_exit_in_child_process() {
        let wrapped = wrap("exit 5", Shell::Pwsh, "__OCEAN_SETUP_DONE___tok:");
        assert!(
            wrapped.contains("ExitStatementAst"),
            "missing AST check: {wrapped}"
        );
        assert!(
            wrapped.contains("-EncodedCommand"),
            "missing child call: {wrapped}"
        );
        assert!(
            wrapped.contains("$__oceanq"),
            "missing escaped script: {wrapped}"
        );
        assert!(
            wrapped.contains("$global:__oceanok"),
            "missing $__oceanok: {wrapped}"
        );
    }
}
