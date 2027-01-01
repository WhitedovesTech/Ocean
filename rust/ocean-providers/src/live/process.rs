//! One provider program: started with an exact environment inside a job object,
//! read line by line with a size limit, and always ended with everything it
//! started.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    sync::{mpsc, oneshot, watch},
};

use super::{
    child::{Child, Output, Started, start},
    env::{Environment, lookup},
};

/// The longest line taken from a program. A longer one ends the session.
pub const MAX_LINE: usize = 64 * 1024 * 1024;
/// How long a write may wait for a program that does not read.
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(120);
const STDERR_TAIL: usize = 4096;
/// How long an exit waits for the last of the diagnostic output. A program it
/// started can hold that open for longer.
const STDERR_DRAIN: Duration = Duration::from_millis(500);

pub type StderrObserver = Arc<dyn Fn(&str) + Send + Sync>;

pub struct ProgramSpec {
    /// A longer line ends the session.
    pub max_line: usize,
    pub write_timeout: Duration,
    pub program: String,
    pub args: Vec<String>,
    pub environment: Environment,
    pub cwd: Option<PathBuf>,
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum ProcessError {
    #[error("could not start {program}: {detail}")]
    Spawn { program: String, detail: String },
    #[error("the provider program closed its input")]
    Closed,
    #[error("the provider program did not read its input")]
    Stuck,
}

/// The write side and the lifetime of a running program.
pub struct Program {
    pub pid: u32,
    write_timeout: Duration,
    input: mpsc::Sender<(Vec<u8>, oneshot::Sender<bool>)>,
    close_input: Mutex<Option<oneshot::Sender<()>>>,
    child: Child,
    stderr: Arc<Mutex<String>>,
    stderr_read: watch::Receiver<bool>,
}

/// The read side.
pub struct Lines {
    max_line: usize,
    reader: BufReader<Output>,
    partial: Vec<u8>,
}

#[derive(Debug, thiserror::Error)]
pub enum ReadError {
    #[error("a line was too long")]
    TooLong,
    #[error("{0}")]
    Io(#[from] std::io::Error),
}

impl Lines {
    /// The next line; `None` when the program closed its output.
    pub async fn next(&mut self) -> Result<Option<String>, ReadError> {
        loop {
            let buffer = self.reader.fill_buf().await?;
            if buffer.is_empty() {
                if self.partial.is_empty() {
                    return Ok(None);
                }
                return Ok(Some(take_line(&mut self.partial)));
            }
            let end = buffer.iter().position(|byte| *byte == b'\n');
            let used = end.map_or(buffer.len(), |end| end + 1);
            if self.partial.len() + used > self.max_line {
                return Err(ReadError::TooLong);
            }
            self.partial.extend_from_slice(&buffer[..used]);
            self.reader.consume(used);
            if end.is_some() {
                return Ok(Some(take_line(&mut self.partial)));
            }
        }
    }
}

fn take_line(partial: &mut Vec<u8>) -> String {
    // A large line must not leave its buffer behind.
    let mut bytes = std::mem::take(partial);
    while matches!(bytes.last(), Some(b'\n' | b'\r')) {
        bytes.pop();
    }
    String::from_utf8(bytes)
        .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned())
}

/// Finds a program named without a folder on the child's PATH, trying the
/// Windows extensions, as Node's `resolveSpawnCommand` does.
pub fn resolve_program(program: &str, environment: &Environment) -> PathBuf {
    let path = Path::new(program);
    if !cfg!(windows) || path.components().count() > 1 {
        return path.to_path_buf();
    }
    let extensions: Vec<String> = lookup(environment, "PATHEXT")
        .unwrap_or(".COM;.EXE;.BAT;.CMD")
        .split(';')
        .filter(|extension| !extension.is_empty())
        .map(str::to_string)
        .collect();
    let has_extension = path.extension().is_some();
    for directory in lookup(environment, "PATH").unwrap_or_default().split(';') {
        let directory = directory.trim_matches('"');
        if directory.is_empty() {
            continue;
        }
        if has_extension {
            let candidate = Path::new(directory).join(program);
            if candidate.is_file() {
                return candidate;
            }
        }
        for extension in &extensions {
            let candidate = Path::new(directory).join(format!("{program}{extension}"));
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    path.to_path_buf()
}

impl Program {
    pub fn start(
        spec: ProgramSpec,
        observer: Option<StderrObserver>,
    ) -> Result<(Program, Lines), ProcessError> {
        let failed = |detail: String| ProcessError::Spawn {
            program: spec.program.clone(),
            detail,
        };
        let Started {
            child,
            input: mut stdin,
            output: stdout,
            errors: mut stderr_pipe,
        } = start(
            &resolve_program(&spec.program, &spec.environment),
            &spec.args,
            &spec.environment,
            spec.cwd.as_deref(),
        )
        .map_err(|error| failed(error.to_string()))?;
        let (input, mut queued) = mpsc::channel::<(Vec<u8>, oneshot::Sender<bool>)>(64);
        let (close_input, mut closed) = oneshot::channel::<()>();
        tokio::spawn(async move {
            loop {
                let (bytes, written) = tokio::select! {
                    biased;
                    _ = &mut closed => break,
                    next = queued.recv() => match next {
                        Some(next) => next,
                        None => break,
                    },
                };
                let ok = tokio::select! {
                    biased;
                    _ = &mut closed => break,
                    result = async {
                        stdin.write_all(&bytes).await?;
                        stdin.flush().await
                    } => result.is_ok(),
                };
                let _ = written.send(ok);
                if !ok {
                    break;
                }
            }
            // Dropping the pipe tells the program to finish.
        });
        let stderr = Arc::new(Mutex::new(String::new()));
        let tail = Arc::clone(&stderr);
        let (finished, stderr_read) = watch::channel(false);
        tokio::spawn(async move {
            let mut chunk = [0u8; 4096];
            while let Ok(read) = stderr_pipe.read(&mut chunk).await {
                if read == 0 {
                    break;
                }
                let text = String::from_utf8_lossy(&chunk[..read]);
                if let Some(observer) = &observer {
                    observer(&text);
                }
                if let Ok(mut tail) = tail.lock() {
                    tail.push_str(&text);
                    if tail.len() > STDERR_TAIL {
                        let mut cut = tail.len() - STDERR_TAIL;
                        while !tail.is_char_boundary(cut) {
                            cut += 1;
                        }
                        tail.drain(..cut);
                    }
                }
            }
            finished.send_replace(true);
        });
        let program = Program {
            write_timeout: spec.write_timeout,
            pid: child.id(),
            input,
            close_input: Mutex::new(Some(close_input)),
            child,
            stderr,
            stderr_read,
        };
        let lines = Lines {
            max_line: spec.max_line,
            reader: BufReader::with_capacity(64 * 1024, stdout),
            partial: Vec::new(),
        };
        Ok((program, lines))
    }

    /// Writes one line. Lines are written in the order of the calls.
    pub async fn send(&self, mut line: String) -> Result<(), ProcessError> {
        line.push('\n');
        let (written, done) = oneshot::channel();
        let delivery = async {
            self.input
                .send((line.into_bytes(), written))
                .await
                .map_err(|_| ProcessError::Closed)?;
            match done.await {
                Ok(true) => Ok(()),
                _ => Err(ProcessError::Closed),
            }
        };
        tokio::time::timeout(self.write_timeout, delivery)
            .await
            .map_err(|_| ProcessError::Stuck)?
    }

    pub fn stderr_tail(&self) -> String {
        self.stderr
            .lock()
            .map(|tail| tail.clone())
            .unwrap_or_default()
    }

    /// Processes of this program still running.
    pub fn running(&self) -> u32 {
        self.child.running()
    }

    /// Whether the program itself has already exited.
    pub fn exited(&self) -> bool {
        self.child.exited()
    }

    /// Waits for the program to exit and gives its exit code. What it said last
    /// is in [`Self::stderr_tail`] by then.
    pub async fn exit_code(&self) -> Option<i32> {
        let code = self.child.wait().await;
        let mut read = self.stderr_read.clone();
        let _ = tokio::time::timeout(STDERR_DRAIN, read.wait_for(|read| *read)).await;
        code
    }

    /// Ends the program's input, as for one started with nothing to read.
    pub fn close_input(&self) {
        if let Ok(mut close) = self.close_input.lock()
            && let Some(close) = close.take()
        {
            let _ = close.send(());
        }
    }

    /// Closes the program's input, gives it `grace` to finish, then ends it and
    /// everything it started. Safe to call more than once.
    pub async fn stop(&self, grace: Duration) {
        self.close_input();
        let _ = tokio::time::timeout(grace, self.exit_code()).await;
        self.child.kill();
        let _ = self.child.wait().await;
    }
}
