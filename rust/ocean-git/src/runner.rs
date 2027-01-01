//! Starts Git with the environment and limits Node gives it. Node has two ways
//! to start Git and they differ: the driver (`vcs/GitVcsDriverCore.ts`) behind
//! branches and status, and the plain process (`vcs/VcsProcess.ts`) behind
//! checkpoints and repository setup.

use std::{
    cell::RefCell,
    ffi::{OsStr, OsString},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use thiserror::Error;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_MAX_OUTPUT_BYTES: usize = 1_000_000;

const REPOSITORY_SELECTORS: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
];

const SERVER_GIT_CONFIG: &[(&str, &str)] = &[
    ("safe.bareRepository", "explicit"),
    ("maintenance.auto", "false"),
    ("gc.auto", "0"),
    ("fetch.hideRefs", "worktrees"),
];

static OCEAN_HOME: OnceLock<PathBuf> = OnceLock::new();

thread_local! {
    /// The configured hooks to keep off, while hooks are off on this thread.
    static HOOKS_OFF: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
    /// The hooks directory of an approved push, and the configured hooks to
    /// keep off it.
    static PUSH_HOOKS: RefCell<Option<(PathBuf, Vec<String>)>> = const { RefCell::new(None) };
}

/// Runs `run` with the repository's own hook settings, whatever this thread
/// switched off.
pub(crate) fn with_hooks_on<T>(run: impl FnOnce() -> T) -> T {
    struct Restore(Option<Vec<String>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            HOOKS_OFF.set(self.0.take());
        }
    }
    let _restore = Restore(HOOKS_OFF.take());
    run()
}

/// As [`with_hooks_off`], except that `git push` uses the hooks directory given.
pub(crate) fn with_push_hooks<T>(
    configured: Vec<String>,
    push: (PathBuf, Vec<String>),
    run: impl FnOnce() -> T,
) -> T {
    struct Restore(Option<(PathBuf, Vec<String>)>);
    impl Drop for Restore {
        fn drop(&mut self) {
            PUSH_HOOKS.set(self.0.take());
        }
    }
    let _restore = Restore(PUSH_HOOKS.replace(Some(push)));
    with_hooks_off(configured, run)
}

/// Runs `run` with hooks off for every Git command it starts on this thread,
/// `configured` naming the ones Git's configuration defines.
pub(crate) fn with_hooks_off<T>(configured: Vec<String>, run: impl FnOnce() -> T) -> T {
    struct Restore(Option<Vec<String>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            HOOKS_OFF.set(self.0.take());
        }
    }
    let _restore = Restore(HOOKS_OFF.replace(Some(configured)));
    run()
}

/// Stops repository discovery at the Ocean home, so a project folder under it
/// never resolves to a repository around it. The first call wins.
pub fn set_ocean_home(home: PathBuf) {
    let _ = OCEAN_HOME.set(home);
}

#[derive(Debug, Error)]
pub enum GitError {
    #[error("Failed to run git {operation}: {detail}")]
    Spawn { operation: String, detail: String },
    #[error("git {operation} exited with status {code}: {stderr}")]
    Exit {
        operation: String,
        code: i32,
        stderr: String,
    },
    #[error("git {operation} did not finish in time")]
    TimedOut { operation: String },
    #[error("git {operation} was cancelled")]
    Cancelled { operation: String },
    #[error("git {operation} wrote more than {limit} bytes")]
    OutputLimit {
        operation: String,
        limit: usize,
        observed: usize,
    },
    #[error("IO error during {operation}: {detail}")]
    Io { operation: String, detail: String },
    #[error("Refusing option-like ref name: {0}")]
    InvalidRefName(String),
    #[error("Checkpoint ref must start with {prefix}/: {ref_name}")]
    InvalidCheckpointRef { prefix: String, ref_name: String },
    #[error("Checkpoint ref not found: {0}")]
    CheckpointNotFound(String),
}

#[derive(Debug, Clone)]
pub struct GitOutput {
    pub code: i32,
    /// Standard output was cut at the command's limit.
    pub truncated: bool,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl GitOutput {
    pub fn stdout_lossy(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    pub fn stderr_lossy(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }
}

/// Which of Node's two ways of starting Git a command uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Runner {
    Driver,
    Process,
}

#[derive(Clone, Copy)]
pub(crate) struct RunGitOptions<'a> {
    pub runner: Runner,
    pub remove_env_names: &'a [&'a str],
    pub allow_nonzero: bool,
    /// More than this fails the command: a result cut short is never used.
    pub max_output_bytes: usize,
    /// Keeps what fits instead of failing.
    pub cut_at_limit: bool,
    /// Ends Git once standard output is full, and counts that as success.
    pub stop_at_limit: bool,
    /// `None` waits: a checkout stopped midway leaves a half-updated folder.
    pub timeout: Option<Duration>,
    /// Where git-lfs keeps what its filter copies, for one status read.
    pub lfs_storage: Option<&'a str>,
    /// Told each line of standard error as it arrives.
    pub on_line: Option<&'a (dyn Fn(&str) + Sync)>,
    /// Told each line of standard output as it arrives.
    pub on_out_line: Option<&'a (dyn Fn(&str) + Sync)>,
    /// Set by the caller to end Git and fail the command.
    pub cancel: Option<&'a AtomicBool>,
    /// Drops standard error instead of capturing it.
    pub discard_stderr: bool,
}

impl RunGitOptions<'_> {
    pub fn new(runner: Runner, allow_nonzero: bool) -> Self {
        Self {
            lfs_storage: None,
            on_line: None,
            on_out_line: None,
            cancel: None,
            discard_stderr: false,
            cut_at_limit: false,
            stop_at_limit: false,
            runner,
            remove_env_names: &[],
            allow_nonzero,
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            timeout: Some(DEFAULT_TIMEOUT),
        }
    }
}

/// Options for callers outside this crate that use Node's `VcsProcess` runner.
#[derive(Clone, Copy)]
pub struct ProcessGitOptions<'a> {
    pub envs: &'a [(&'a str, &'a OsStr)],
    pub timeout: Option<Duration>,
    pub max_output_bytes: usize,
    pub cut_at_limit: bool,
    pub discard_stderr: bool,
    pub cancel: Option<&'a AtomicBool>,
    pub on_line: Option<&'a (dyn Fn(&str) + Sync)>,
}

impl Default for ProcessGitOptions<'_> {
    fn default() -> Self {
        Self {
            envs: &[],
            timeout: Some(DEFAULT_TIMEOUT),
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            cut_at_limit: false,
            discard_stderr: false,
            cancel: None,
            on_line: None,
        }
    }
}

type EnvEntry = (OsString, OsString);

fn same_name(left: &str, right: &str) -> bool {
    if cfg!(windows) {
        left.eq_ignore_ascii_case(right)
    } else {
        left == right
    }
}

fn set(entries: &mut Vec<EnvEntry>, key: &OsStr, value: &OsStr) {
    let name = key.to_string_lossy();
    match entries
        .iter_mut()
        .find(|(existing, _)| same_name(&existing.to_string_lossy(), &name))
    {
        Some(entry) => entry.1 = value.to_os_string(),
        None => entries.push((key.to_os_string(), value.to_os_string())),
    }
}

/// Git's own number syntax for the count: blanks, a sign, and `-0`.
pub(crate) fn parse_config_count(value: &str) -> Option<usize> {
    let trimmed = value.trim_start_matches([' ', '\t', '\r', '\n', '\u{b}', '\u{c}']);
    if let Some(zeros) = trimmed.strip_prefix('-') {
        return (!zeros.is_empty() && zeros.bytes().all(|b| b == b'0')).then_some(0);
    }
    let digits = trimmed.strip_prefix('+').unwrap_or(trimmed);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// Appends after inherited entries. An invalid count is left for Git to report.
fn append_config(env: &mut Vec<EnvEntry>, entries: &[(&str, &str)]) {
    let inherited = env
        .iter()
        .find(|(name, _)| same_name(&name.to_string_lossy(), "GIT_CONFIG_COUNT"))
        .map(|(_, value)| value.to_string_lossy().into_owned());
    let count = match inherited.as_deref() {
        None | Some("") => Some(0),
        Some(value) => parse_config_count(value),
    };
    let Some((count, next)) =
        count.and_then(|count| Some((count, count.checked_add(entries.len())?)))
    else {
        return;
    };
    let mut put = |name: String, value: &str| set(env, name.as_ref(), value.as_ref());
    put("GIT_CONFIG_COUNT".into(), &next.to_string());
    for (offset, (key, value)) in entries.iter().enumerate() {
        put(format!("GIT_CONFIG_KEY_{}", count + offset), key);
        put(format!("GIT_CONFIG_VALUE_{}", count + offset), value);
    }
}

/// The whole environment of one Git process.
fn child_env(
    inherited: impl Iterator<Item = EnvEntry>,
    envs: &[(&str, &OsStr)],
    options: &RunGitOptions<'_>,
    home: Option<&Path>,
) -> Vec<EnvEntry> {
    let mut env: Vec<EnvEntry> = inherited
        .filter(|(key, _)| {
            let name = key.to_string_lossy();
            !REPOSITORY_SELECTORS
                .iter()
                .chain(options.remove_env_names)
                .any(|removed| same_name(&name, removed))
        })
        .collect();
    match options.runner {
        // Concurrent status polls must not take index.lock to save refreshed indexes.
        Runner::Driver => set(&mut env, "GIT_OPTIONAL_LOCKS".as_ref(), "0".as_ref()),
        // Failures are read by English patterns.
        Runner::Process => set(&mut env, "LANGUAGE".as_ref(), "C".as_ref()),
    }
    for (key, value) in envs {
        set(&mut env, key.as_ref(), value);
    }
    if let Some(folder) = options.lfs_storage {
        append_config(&mut env, &[("lfs.storage", folder)]);
    }
    append_config(&mut env, SERVER_GIT_CONFIG);
    match options.runner {
        Runner::Driver if cfg!(windows) => append_config(&mut env, &[("core.longpaths", "true")]),
        Runner::Driver => {}
        Runner::Process => {
            if let Some(home) = home {
                let mut ceiling = home.as_os_str().to_os_string();
                let inherited = env
                    .iter()
                    .find(|(name, _)| same_name(&name.to_string_lossy(), "GIT_CEILING_DIRECTORIES"))
                    .map(|(_, value)| value.clone())
                    .filter(|value| !value.is_empty());
                if let Some(inherited) = inherited {
                    ceiling.push(if cfg!(windows) { ";" } else { ":" });
                    ceiling.push(inherited);
                }
                set(&mut env, "GIT_CEILING_DIRECTORIES".as_ref(), &ceiling);
            }
        }
    }
    env
}

/// Git for Windows starts through a small launcher, so ending the child alone
/// would leave the real Git running.
struct Tree {
    child: Child,
    #[cfg(windows)]
    group: io::Result<ocean_windows::ProcessGroup>,
}

impl Tree {
    fn new(child: Child) -> Self {
        Self {
            #[cfg(windows)]
            group: ocean_windows::ProcessGroup::containing(&child),
            child,
        }
    }

    fn end(&mut self) {
        #[cfg(windows)]
        if let Ok(group) = &self.group {
            let _ = group.terminate();
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn exit_code(
        &mut self,
        deadline: Option<Instant>,
        cancel: Option<&AtomicBool>,
    ) -> io::Result<Option<i32>> {
        let mut pause = Duration::from_micros(200);
        loop {
            if let Some(status) = self.child.try_wait()? {
                return Ok(Some(status.code().unwrap_or(-1)));
            }
            if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                return Ok(None);
            }
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Ok(None);
            }
            // Both pipes are closed by now, so the exit is moments away.
            thread::sleep(pause);
            pause = (pause * 2).min(Duration::from_millis(20));
        }
    }
}

enum Piped {
    Stdout(Vec<u8>, bool),
    Stderr(Vec<u8>),
    Stdin(io::Result<()>),
    TooMuch(usize),
    Failed(io::Error),
    Heard(Vec<u8>),
    HeardOut(Vec<u8>),
}

/// Passes on what is read, so lines can be told before the process ends.
struct Heard<R> {
    pipe: R,
    send: mpsc::Sender<Piped>,
    wrap: fn(Vec<u8>) -> Piped,
}

impl<R: Read> Read for Heard<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.pipe.read(buffer)?;
        if count > 0 {
            let _ = self.send.send((self.wrap)(buffer[..count].to_vec()));
        }
        Ok(count)
    }
}

/// What to do with output past the limit.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Over {
    Fail,
    Drop,
    Stop,
}

fn read_limited(
    mut pipe: impl Read,
    limit: usize,
    over: Over,
    done: fn(Vec<u8>, bool) -> Piped,
) -> Piped {
    let mut out = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    let mut cut = false;
    loop {
        match pipe.read(&mut chunk) {
            Ok(0) => return done(out, cut),
            Ok(_) if cut => {}
            Ok(count) if out.len() + count > limit && over != Over::Fail => {
                out.extend_from_slice(&chunk[..limit - out.len()]);
                cut = true;
                if over == Over::Stop {
                    return done(out, cut);
                }
            }
            Ok(count) if out.len() + count > limit => return Piped::TooMuch(out.len() + count),
            Ok(count) => out.extend_from_slice(&chunk[..count]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Piped::Failed(error),
        }
    }
}

/// For the commands that are not yet taken over from Node one by one.
const COMMON_CONFIG: [&str; 8] = [
    "-c",
    "core.quotepath=false",
    "-c",
    "core.longpaths=true",
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.untrackedCache=false",
];

fn with_fsmonitor_disabled(args: &[&str]) -> Vec<OsString> {
    ["-c", "core.fsmonitor=false"]
        .iter()
        .chain(args.iter())
        .map(OsString::from)
        .collect()
}

/// One command as Node's `VcsProcess` starts it: disables `core.fsmonitor`
/// unless the caller overrides it, and treats an exit code as an answer.
pub fn run_process_git(
    cwd: &Path,
    args: &[&str],
    stdin_bytes: Option<&[u8]>,
    max_output_bytes: usize,
    timeout: Duration,
) -> Result<GitOutput, GitError> {
    let options = RunGitOptions {
        max_output_bytes,
        timeout: Some(timeout),
        ..RunGitOptions::new(Runner::Process, true)
    };
    let args = with_fsmonitor_disabled(args);
    run_git_with_options("project", cwd, args, &[], stdin_bytes, options)
}

/// One command as Node's `VcsProcess` starts it, with caller environment,
/// cancellation, progress callback, or stderr suppression.
pub fn run_process_git_with_options(
    operation: &str,
    cwd: &Path,
    args: &[&str],
    options: ProcessGitOptions<'_>,
) -> Result<GitOutput, GitError> {
    let run_options = RunGitOptions {
        timeout: options.timeout,
        max_output_bytes: options.max_output_bytes,
        cut_at_limit: options.cut_at_limit,
        discard_stderr: options.discard_stderr,
        cancel: options.cancel,
        on_line: options.on_line,
        ..RunGitOptions::new(Runner::Process, true)
    };
    let args = with_fsmonitor_disabled(args);
    run_git_with_options(operation, cwd, args, options.envs, None, run_options)
}

/// One command as Node's `GitVcsDriver` starts it for folders Ocean makes: an
/// exit code is an answer.
pub fn run_driver_command(
    cwd: &Path,
    args: &[&str],
    timeout: Duration,
) -> Result<GitOutput, GitError> {
    let options = RunGitOptions {
        timeout: Some(timeout),
        ..RunGitOptions::new(Runner::Driver, true)
    };
    let args = with_fsmonitor_disabled(args);
    run_git_with_options("managed folders", cwd, args, &[], None, options)
}

/// Snapshots and setup.
pub fn run_git<I, S>(
    operation: &str,
    cwd: &Path,
    args: I,
    envs: &[(&str, &OsStr)],
    stdin_bytes: Option<&[u8]>,
    allow_nonzero: bool,
) -> Result<GitOutput, GitError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let options = RunGitOptions::new(Runner::Process, allow_nonzero);
    run_with_common_config(operation, cwd, args, envs, stdin_bytes, options)
}

/// `run_git` for a listing that may name every file of a checkout.
pub(crate) fn run_git_large(
    operation: &str,
    cwd: &Path,
    args: &[&str],
    envs: &[(&str, &OsStr)],
    allow_nonzero: bool,
) -> Result<GitOutput, GitError> {
    let mut options = RunGitOptions::new(Runner::Process, allow_nonzero);
    options.max_output_bytes = 256 * 1024 * 1024;
    run_with_common_config(operation, cwd, args, envs, None, options)
}

/// Everything a person does with a repository.
pub(crate) fn run_driver_git<I, S>(
    operation: &str,
    cwd: &Path,
    args: I,
    envs: &[(&str, &OsStr)],
    stdin_bytes: Option<&[u8]>,
    allow_nonzero: bool,
) -> Result<GitOutput, GitError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let options = RunGitOptions::new(Runner::Driver, allow_nonzero);
    run_with_common_config(operation, cwd, args, envs, stdin_bytes, options)
}

fn run_with_common_config<I, S>(
    operation: &str,
    cwd: &Path,
    args: I,
    envs: &[(&str, &OsStr)],
    stdin_bytes: Option<&[u8]>,
    options: RunGitOptions<'_>,
) -> Result<GitOutput, GitError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let args = COMMON_CONFIG
        .iter()
        .map(OsString::from)
        .chain(args.into_iter().map(|arg| arg.as_ref().to_os_string()));
    let options = RunGitOptions {
        max_output_bytes: 16 * 1024 * 1024,
        // A snapshot or commit of a large folder outlasts the usual 30 seconds.
        timeout: Some(Duration::from_secs(300)),
        ..options
    };
    run_git_with_options(operation, cwd, args, envs, stdin_bytes, options)
}

pub(crate) fn run_git_with_options<I, S>(
    operation: &str,
    cwd: &Path,
    args: I,
    envs: &[(&str, &OsStr)],
    stdin_bytes: Option<&[u8]>,
    options: RunGitOptions<'_>,
) -> Result<GitOutput, GitError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let io_error = |error: io::Error| GitError::Io {
        operation: operation.to_string(),
        detail: error.to_string(),
    };
    if options
        .cancel
        .is_some_and(|flag| flag.load(Ordering::Relaxed))
    {
        return Err(GitError::Cancelled {
            operation: operation.to_string(),
        });
    }
    let mut env = child_env(
        std::env::vars_os(),
        envs,
        &options,
        OCEAN_HOME.get().map(PathBuf::as_path),
    );
    let args: Vec<S> = args.into_iter().collect();
    // The subcommand, past any `-c name=value` in front of it.
    let pushes = {
        let mut words = args.iter().map(AsRef::<OsStr>::as_ref);
        loop {
            match words.next() {
                Some(word) if word == "-c" => {
                    words.next();
                }
                word => break word.is_some_and(|word| word == "push"),
            }
        }
    };
    let approved = pushes
        .then(|| PUSH_HOOKS.with_borrow(Clone::clone))
        .flatten();
    // Git reads these from the environment since 2.31, well before it had
    // configured hooks.
    let hooks_off = HOOKS_OFF.with_borrow(|configured| {
        configured.as_ref().map(|names| {
            let names = approved.as_ref().map_or(names, |(_, off)| off);
            let keys: Vec<String> = names.iter().map(|n| format!("hook.{n}.enabled")).collect();
            let entries: Vec<(&str, &str)> =
                keys.iter().map(|key| (key.as_str(), "false")).collect();
            if !entries.is_empty() {
                append_config(&mut env, &entries);
            }
        })
    });
    let mut cmd = Command::new("git");
    cmd.current_dir(cwd);
    // On the command line, which every Git reads and which wins over all other
    // configuration.
    if hooks_off.is_some() {
        match &approved {
            Some((directory, _)) => {
                let mut setting = OsString::from("core.hooksPath=");
                setting.push(directory);
                cmd.arg("-c").arg(setting);
            }
            None => {
                cmd.args(["-c", "core.hooksPath=/dev/null"]);
            }
        }
    }
    cmd.args(args)
        .env_clear()
        .envs(env)
        .stdin(if stdin_bytes.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(if options.discard_stderr {
            Stdio::null()
        } else {
            Stdio::piped()
        });
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let deadline = options.timeout.map(|timeout| Instant::now() + timeout);
    let mut child = cmd.spawn().map_err(|err| GitError::Spawn {
        operation: operation.to_string(),
        detail: err.to_string(),
    })?;
    let (stdin, stdout, stderr) = (child.stdin.take(), child.stdout.take(), child.stderr.take());
    let mut tree = Tree::new(child);

    // Threads of their own, never joined: a program Git left behind can hold a
    // pipe open, and must not hold this call past its deadline.
    let (send, receive) = mpsc::channel();
    let mut waiting = 0;
    let limit = options.max_output_bytes;
    let (on_stdout, on_stderr) = match (options.cut_at_limit, options.stop_at_limit) {
        (false, _) => (Over::Fail, Over::Fail),
        (true, false) => (Over::Drop, Over::Drop),
        (true, true) => (Over::Stop, Over::Drop),
    };
    if let Some(pipe) = stdout {
        let send = send.clone();
        waiting += 1;
        if options.on_out_line.is_some() {
            let heard = Heard {
                pipe,
                send: send.clone(),
                wrap: Piped::HeardOut,
            };
            thread::spawn(move || send.send(read_limited(heard, limit, on_stdout, Piped::Stdout)));
        } else {
            thread::spawn(move || send.send(read_limited(pipe, limit, on_stdout, Piped::Stdout)));
        }
    }
    if let Some(pipe) = stderr {
        let send = send.clone();
        waiting += 1;
        if options.on_line.is_some() {
            let heard = Heard {
                pipe,
                send: send.clone(),
                wrap: Piped::Heard,
            };
            thread::spawn(move || {
                send.send(read_limited(heard, limit, on_stderr, |bytes, _| {
                    Piped::Stderr(bytes)
                }))
            });
        } else {
            thread::spawn(move || {
                send.send(read_limited(pipe, limit, on_stderr, |bytes, _| {
                    Piped::Stderr(bytes)
                }))
            });
        }
    }
    if let (Some(mut pipe), Some(input)) = (stdin, stdin_bytes) {
        let send = send.clone();
        let input = input.to_vec();
        waiting += 1;
        thread::spawn(move || send.send(Piped::Stdin(pipe.write_all(&input))));
    }
    drop(send);

    let (mut out, mut err, mut written) = (Vec::new(), Vec::new(), Ok(()));
    let timed_out = || GitError::TimedOut {
        operation: operation.to_string(),
    };
    let mut lines = [Vec::new(), Vec::new()];
    let (mut truncated, mut stopped) = (false, false);
    let mut tell = |stream: usize, bytes: Vec<u8>, on_line: Option<&(dyn Fn(&str) + Sync)>| {
        for byte in bytes {
            if byte != b'\r' && byte != b'\n' {
                lines[stream].push(byte);
                continue;
            }
            if let Some(on_line) = on_line
                && !lines[stream].is_empty()
            {
                on_line(&String::from_utf8_lossy(&lines[stream]));
            }
            lines[stream].clear();
        }
    };
    let cancelled = || {
        options
            .cancel
            .is_some_and(|cancel| cancel.load(Ordering::Relaxed))
    };
    while waiting > 0 {
        waiting -= 1;
        let received = loop {
            let left = deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
            if options.cancel.is_none() {
                break match left {
                    Some(left) => receive.recv_timeout(left).ok(),
                    None => receive.recv().ok(),
                };
            }
            if cancelled() {
                tree.end();
                return Err(GitError::Cancelled {
                    operation: operation.to_string(),
                });
            }
            let slice = Duration::from_millis(25);
            match receive.recv_timeout(left.map_or(slice, |left| left.min(slice))) {
                Ok(piped) => break Some(piped),
                Err(mpsc::RecvTimeoutError::Timeout) if left.is_none_or(|left| !left.is_zero()) => {
                }
                Err(_) => break None,
            }
        };
        let failed = match received {
            Some(Piped::Heard(bytes)) => {
                waiting += 1;
                tell(1, bytes, options.on_line);
                continue;
            }
            Some(Piped::HeardOut(bytes)) => {
                waiting += 1;
                tell(0, bytes, options.on_out_line);
                continue;
            }
            Some(Piped::Stdout(bytes, cut)) => {
                out = bytes;
                truncated = cut;
                if cut && on_stdout == Over::Stop {
                    stopped = true;
                    break;
                }
                continue;
            }
            Some(Piped::Stderr(bytes)) => {
                err = bytes;
                continue;
            }
            Some(Piped::Stdin(result)) => {
                written = result;
                continue;
            }
            Some(Piped::TooMuch(observed)) => GitError::OutputLimit {
                operation: operation.to_string(),
                limit,
                observed,
            },
            Some(Piped::Failed(error)) => io_error(error),
            None => timed_out(),
        };
        tree.end();
        return Err(failed);
    }
    if stopped {
        tree.end();
    }
    let code = match tree.exit_code(deadline, options.cancel) {
        _ if stopped => 0,
        Ok(Some(code)) => code,
        Ok(None) => {
            tree.end();
            return Err(
                if options
                    .cancel
                    .is_some_and(|flag| flag.load(Ordering::Relaxed))
                {
                    GitError::Cancelled {
                        operation: operation.to_string(),
                    }
                } else {
                    timed_out()
                },
            );
        }
        Err(error) => {
            tree.end();
            return Err(io_error(error));
        }
    };
    if !options.allow_nonzero && code != 0 {
        return Err(GitError::Exit {
            operation: operation.to_string(),
            code,
            stderr: String::from_utf8_lossy(&err).trim().to_string(),
        });
    }
    // Git that refused early closes its input; its own exit says why.
    if code == 0 {
        written.map_err(io_error)?;
    }
    Ok(GitOutput {
        code,
        truncated,
        stdout: out,
        stderr: err,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    fn env_of(
        inherited: &[(&str, &str)],
        envs: &[(&str, &str)],
        runner: Runner,
        home: Option<&str>,
    ) -> Vec<(String, String)> {
        let envs: Vec<(&str, &OsStr)> = envs.iter().map(|(k, v)| (*k, OsStr::new(*v))).collect();
        child_env(
            inherited.iter().map(|(k, v)| (k.into(), v.into())),
            &envs,
            &RunGitOptions::new(runner, true),
            home.map(Path::new),
        )
        .into_iter()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.to_string_lossy().into_owned(),
            )
        })
        .collect()
    }

    fn value<'a>(env: &'a [(String, String)], name: &str) -> Option<&'a str> {
        env.iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    #[test]
    fn ceiling_keeps_the_inherited_one_and_is_only_for_plain_processes() {
        let separator = if cfg!(windows) { ";" } else { ":" };
        let inherited = [("GIT_CEILING_DIRECTORIES", "/work")];
        let env = env_of(&inherited, &[], Runner::Process, Some("/ocean"));
        assert_eq!(
            value(&env, "GIT_CEILING_DIRECTORIES"),
            Some(format!("/ocean{separator}/work").as_str())
        );
        let env = env_of(&[], &[], Runner::Process, Some("/ocean"));
        assert_eq!(value(&env, "GIT_CEILING_DIRECTORIES"), Some("/ocean"));
        let env = env_of(&inherited, &[], Runner::Driver, Some("/ocean"));
        assert_eq!(value(&env, "GIT_CEILING_DIRECTORIES"), Some("/work"));
    }

    #[test]
    fn config_follows_the_commands_own_entries() {
        let own = [
            ("GIT_CONFIG_COUNT", "1"),
            ("GIT_CONFIG_KEY_0", "lfs.storage"),
            ("GIT_CONFIG_VALUE_0", "x"),
        ];
        let env = env_of(&[], &own, Runner::Process, None);
        assert_eq!(value(&env, "GIT_CONFIG_COUNT"), Some("5"));
        assert_eq!(value(&env, "GIT_CONFIG_KEY_0"), Some("lfs.storage"));
        assert_eq!(value(&env, "GIT_CONFIG_KEY_1"), Some("safe.bareRepository"));
        assert_eq!(value(&env, "GIT_CONFIG_KEY_2"), Some("maintenance.auto"));
        let env = env_of(&[("GIT_CONFIG_COUNT", "many")], &[], Runner::Process, None);
        assert_eq!(value(&env, "GIT_CONFIG_COUNT"), Some("many"));
        assert_eq!(value(&env, "GIT_CONFIG_KEY_0"), None);
    }

    #[test]
    fn a_command_may_still_select_its_own_index() {
        let inherited = [("GIT_INDEX_FILE", "wrong"), ("GIT_DIR", "wrong")];
        let env = env_of(
            &inherited,
            &[("GIT_INDEX_FILE", "own")],
            Runner::Process,
            None,
        );
        assert_eq!(value(&env, "GIT_INDEX_FILE"), Some("own"));
        assert_eq!(value(&env, "GIT_DIR"), None);
    }

    #[test]
    fn ends_git_at_the_deadline_and_at_the_output_limit() {
        let slow = RunGitOptions {
            timeout: Some(Duration::from_millis(1_500)),
            ..RunGitOptions::new(Runner::Process, true)
        };
        let started = Instant::now();
        let alias = ["-c", "alias.wait=!sleep 60", "wait"];
        let result = run_git_with_options("wait", Path::new("."), alias, &[], None, slow);
        assert!(matches!(result, Err(GitError::TimedOut { .. })));
        assert!(started.elapsed() < Duration::from_secs(10));

        let small = RunGitOptions {
            max_output_bytes: 10,
            ..RunGitOptions::new(Runner::Process, true)
        };
        let result = run_git_with_options("help", Path::new("."), ["help", "-a"], &[], None, small);
        assert!(matches!(
            result,
            Err(GitError::OutputLimit { limit: 10, .. })
        ));
    }

    #[test]
    fn process_runner_disables_planted_fsmonitor_and_allows_explicit_override() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("ocean-fsmonitor-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let init =
            run_process_git(&dir, &["init", "--quiet"], None, 64 * 1024, DEFAULT_TIMEOUT).unwrap();
        assert_eq!(init.code, 0);
        let marker = dir.join("fsmonitor-ran");
        let cmd = if cfg!(windows) {
            format!(
                "cmd /c echo ran > \"{}\"",
                marker.to_string_lossy().replace('\\', "/")
            )
        } else {
            format!("sh -c 'echo ran > \"{}\"'", marker.to_string_lossy())
        };
        let set = run_process_git(
            &dir,
            &["config", "core.fsmonitor", &cmd],
            None,
            64 * 1024,
            DEFAULT_TIMEOUT,
        )
        .unwrap();
        assert_eq!(set.code, 0);
        let status = run_process_git(
            &dir,
            &["status", "--short"],
            None,
            64 * 1024,
            DEFAULT_TIMEOUT,
        )
        .unwrap();
        assert_eq!(status.code, 0);
        assert!(
            !marker.exists(),
            "planted core.fsmonitor must not run under run_process_git"
        );
        let override_arg = format!("core.fsmonitor={cmd}");
        let opted_in = run_process_git(
            &dir,
            &["-c", &override_arg, "status", "--short"],
            None,
            64 * 1024,
            DEFAULT_TIMEOUT,
        )
        .unwrap();
        assert_eq!(opted_in.code, 0);
        assert!(
            marker.exists(),
            "explicit -c core.fsmonitor=<cmd> should override SERVER_GIT_CONFIG"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn server_git_config_leaves_hooks_enabled() {
        assert!(
            !SERVER_GIT_CONFIG
                .iter()
                .any(|(key, _)| key.eq_ignore_ascii_case("core.hooksPath"))
        );
    }

    #[test]
    fn background_child_survives_normal_exit_and_dies_on_timeout() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("ocean-bg-child-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let survived = dir.join("survived");
        let survived_sh = survived.to_string_lossy().replace('\\', "/");
        // Spawn a detached child from a Git alias and exit immediately.
        let alias =
            format!("alias.bg=!sh -c '(sleep 1 && echo ok > \"{survived_sh}\") >/dev/null 2>&1 &'");
        let ok = run_process_git(
            &dir,
            &["-c", &alias, "bg"],
            None,
            64 * 1024,
            DEFAULT_TIMEOUT,
        )
        .unwrap();
        assert_eq!(ok.code, 0);
        let wait_until = Instant::now() + Duration::from_secs(5);
        while !survived.exists() && Instant::now() < wait_until {
            thread::sleep(Duration::from_millis(50));
        }
        assert!(
            survived.exists(),
            "background child started by a normal git command must survive ProcessGroup drop"
        );

        let killed = dir.join("killed");
        let killed_sh = killed.to_string_lossy().replace('\\', "/");
        let slow_alias = format!(
            "alias.slowbg=!sh -c '(sleep 2 && echo nope > \"{killed_sh}\") >/dev/null 2>&1 & sleep 60'"
        );
        let timed_out = run_process_git(
            &dir,
            &["-c", &slow_alias, "slowbg"],
            None,
            64 * 1024,
            Duration::from_millis(500),
        );
        assert!(matches!(timed_out, Err(GitError::TimedOut { .. })));
        thread::sleep(Duration::from_millis(2_500));
        assert!(
            !killed.exists(),
            "background child must be terminated when git times out"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
