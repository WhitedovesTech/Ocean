//! The local speech engine. It is a native Node add-on, so as in Node it runs in
//! its own process: the Node server's `__speech-worker` entry, driven over stdio.

use std::{process::Stdio, time::Duration};

use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdin, ChildStdout, Command},
};

const BRIDGE: &str = include_str!("worker-bridge.mjs");
const PREFIX: &str = "\u{1}ocean:";
const DISCOVERY_DEADLINE: Duration = Duration::from_secs(10);
const LOAD_DEADLINE: Duration = Duration::from_secs(300);
const REQUEST_DEADLINE: Duration = Duration::from_secs(1_800);

/// Where the engine lives, named by whoever starts this server.
#[derive(Debug, Clone)]
pub struct Runtime {
    pub node: String,
    /// The Node server's entry file.
    pub server: String,
}

impl Runtime {
    pub fn from_env() -> Option<Self> {
        let server = std::env::var("OCEAN_SPEECH_WORKER")
            .ok()
            .filter(|path| !path.is_empty())?;
        let node = std::env::var("OCEAN_SPEECH_NODE")
            .ok()
            .filter(|path| !path.is_empty())
            .unwrap_or_else(|| "node".to_string());
        Some(Self { node, server })
    }

    fn command(&self, mode: &str) -> Command {
        let mut command = Command::new(&self.node);
        command
            .arg("--import")
            .arg(format!(
                "data:text/javascript;base64,{}",
                STANDARD.encode(BRIDGE)
            ))
            .args([&self.server, "__speech-worker", mode])
            // The desktop app's own executable acts as Node with this set.
            .env("ELECTRON_RUN_AS_NODE", "1")
            .stdout(Stdio::piped())
            // A native library reports on stderr; none of it belongs in our output.
            .stderr(Stdio::null())
            .kill_on_drop(true);
        command
    }
}

#[derive(Debug)]
pub struct Failed;

async fn reply(lines: &mut Lines<BufReader<ChildStdout>>) -> Result<Value, Failed> {
    loop {
        let line = lines.next_line().await.map_err(|_| Failed)?.ok_or(Failed)?;
        // The native library may print too; only marked lines are messages.
        if let Some(body) = line.split(PREFIX).nth(1) {
            return serde_json::from_str(body).map_err(|_| Failed);
        }
    }
}

/// The GPUs the engine can use.
pub async fn discover(runtime: &Runtime) -> Result<Vec<Value>, Failed> {
    let mut command = runtime.command("discover");
    command.stdin(Stdio::piped());
    let (mut child, _fence) = spawn(&mut command)?;
    let mut lines = BufReader::new(child.stdout.take().ok_or(Failed)?).lines();
    let devices = tokio::time::timeout(DISCOVERY_DEADLINE, reply(&mut lines))
        .await
        .map_err(|_| Failed)??;
    let _ = child.kill().await;
    let devices = devices.as_array().ok_or(Failed)?;
    devices
        .iter()
        .map(|device| {
            Some(
                json!({ "id": device.get("id")?.as_str()?, "name": device.get("name")?.as_str()? }),
            )
        })
        .collect::<Option<_>>()
        .ok_or(Failed)
}

/// A job object on Windows: whatever is in it ends with this server.
#[cfg(windows)]
pub(super) type Fence = ocean_windows::Job;
#[cfg(not(windows))]
pub(super) type Fence = ();

/// Starts the engine where it, and anything it starts, cannot outlive us.
pub(super) fn spawn(command: &mut Command) -> Result<(Child, Fence), Failed> {
    #[cfg(windows)]
    {
        let fence = ocean_windows::Job::new().map_err(|_| Failed)?;
        // Suspended until it is in the job.
        command.creation_flags(ocean_windows::CREATE_SUSPENDED | ocean_windows::CREATE_NO_WINDOW);
        let child = command.spawn().map_err(|_| Failed)?;
        let pid = child.id().ok_or(Failed)?;
        fence
            .assign(pid)
            .and_then(|()| ocean_windows::resume_process(pid))
            .map_err(|_| Failed)?;
        Ok((child, fence))
    }
    #[cfg(not(windows))]
    Ok((command.spawn().map_err(|_| Failed)?, ()))
}

pub struct Worker {
    // Held so dropping the worker kills the process.
    _child: Child,
    _fence: Fence,
    stdin: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
    /// A request was sent and its answer not read, because its caller went away.
    pub broken: bool,
    pub backend: String,
    pub languages: Vec<String>,
    pub streaming: bool,
    pub long_form: bool,
    pub translation: bool,
    pub vocabulary: bool,
}

impl Worker {
    pub async fn load(
        runtime: &Runtime,
        path: &str,
        acceleration: &str,
        vad: Option<&str>,
    ) -> Result<Self, Failed> {
        let mut command = runtime.command("model");
        // Backend registration can initialize drivers even when placement is CPU.
        if acceleration == "cpu" {
            command.env("TRANSCRIBE_BACKENDS", "cpu");
        }
        command.stdin(Stdio::piped());
        let (mut child, fence) = spawn(&mut command)?;
        let stdin = child.stdin.take().ok_or(Failed)?;
        let lines = BufReader::new(child.stdout.take().ok_or(Failed)?).lines();
        let mut worker = Self {
            _child: child,
            _fence: fence,
            stdin,
            lines,
            broken: false,
            backend: String::new(),
            languages: Vec::new(),
            streaming: false,
            long_form: false,
            translation: false,
            vocabulary: false,
        };
        // Half the cores: the library's thread per core spins on a busy machine.
        let cores = std::thread::available_parallelism().map_or(2, usize::from);
        let mut load = json!({
            "kind": "load",
            "path": path,
            "acceleration": acceleration,
            "nThreads": cores.min((cores / 2).max(2)),
        });
        if let Some(vad) = vad {
            load["vadPath"] = json!(vad);
        }
        let loaded = tokio::time::timeout(LOAD_DEADLINE, worker.send(load))
            .await
            .map_err(|_| Failed)??;
        let flag = |name: &str| loaded[name] == true;
        worker.backend = loaded["backend"].as_str().unwrap_or("unknown").to_string();
        worker.languages = loaded["languages"].as_array().map_or_else(Vec::new, |all| {
            all.iter()
                .filter_map(|one| one.as_str().map(str::to_string))
                .collect()
        });
        worker.streaming = flag("supportsStreaming");
        worker.long_form = flag("supportsLongForm");
        worker.translation = flag("supportsTranslation");
        worker.vocabulary = flag("supportsVocabulary");
        Ok(worker)
    }

    async fn send(&mut self, message: Value) -> Result<Value, Failed> {
        if self.broken {
            return Err(Failed);
        }
        self.broken = true;
        let mut line = message.to_string();
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|_| Failed)?;
        let answer = reply(&mut self.lines).await?;
        self.broken = false;
        if answer["ok"] == true {
            Ok(answer)
        } else {
            Err(Failed)
        }
    }

    pub async fn request(&mut self, message: Value) -> Result<Value, Failed> {
        tokio::time::timeout(REQUEST_DEADLINE, self.send(message))
            .await
            .unwrap_or(Err(Failed))
    }
}

/// Samples as the bridge reads them.
pub fn pcm(samples: &[f32]) -> Value {
    let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
    json!(STANDARD.encode(bytes))
}
