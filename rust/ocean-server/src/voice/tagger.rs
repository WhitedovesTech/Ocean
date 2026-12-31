//! The English filler-cleanup model, run by the Node server's own tagger in a
//! helper until it is ported. It starts with the first English transcript that
//! asks for filler removal and ends after a quiet time. A transcript it cannot
//! clean in time keeps the word-list removal, as in Node.

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{ChildStdin, ChildStdout},
    sync::{mpsc, oneshot},
};

use crate::node_helper::{self, Fence, Runtime};

const IDLE_LIMIT: Duration = Duration::from_secs(600);
/// The helper gives up after a second; this also covers passing it the text.
const ANSWER_DEADLINE: Duration = Duration::from_millis(1_500);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn idle_limit() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(millis) = std::env::var("OCEAN_DEV_CLEANUP_IDLE_MS")
        .ok()
        .and_then(|value| value.parse().ok())
    {
        return Duration::from_millis(millis);
    }
    IDLE_LIMIT
}

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Option<String>>>>>;

struct Running {
    lines: mpsc::UnboundedSender<String>,
    pending: Pending,
    used: Instant,
    /// Dropping it ends the helper.
    _fence: Fence,
}

#[derive(Default)]
struct Inner {
    state_dir: PathBuf,
    running: Mutex<Option<Running>>,
    next_id: AtomicU64,
}

#[derive(Clone, Default)]
pub struct Tagger(Arc<Inner>);

impl Tagger {
    pub fn new(state_dir: PathBuf) -> Self {
        Self(Arc::new(Inner {
            state_dir,
            ..Inner::default()
        }))
    }

    /// The cleaned text, or `None` when the model is not there to do it in time.
    pub async fn clean(&self, text: &str, asr: &str, terms: &[&str]) -> Option<String> {
        let id = self.0.next_id.fetch_add(1, Ordering::Relaxed);
        let (answered, answer) = oneshot::channel();
        {
            let mut running = lock(&self.0.running);
            if running
                .as_ref()
                .is_none_or(|running| running.lines.is_closed())
            {
                *running = self.start();
            }
            let running = running.as_mut()?;
            running.used = Instant::now();
            lock(&running.pending).insert(id, answered);
            let request = json!({ "id": id, "text": text, "asr": asr, "terms": terms });
            running.lines.send(format!("{request}\n")).ok()?;
        }
        tokio::time::timeout(ANSWER_DEADLINE, answer)
            .await
            .ok()?
            .ok()?
    }

    /// Frees the loaded model, as when the speech model is unloaded.
    pub fn release(&self) {
        if let Some(running) = lock(&self.0.running).as_ref() {
            let _ = running.lines.send("{\"release\":true}\n".to_string());
        }
    }

    fn start(&self) -> Option<Running> {
        let runtime = Runtime::from_env()?;
        let mut command = runtime.command();
        command
            .arg(&runtime.server)
            .arg("__cleanup-worker")
            .arg(&self.0.state_dir);
        let started = node_helper::start(command, true).and_then(|helper| {
            let stdin = ChildStdin::from_std(helper.stdin)?;
            let stdout = ChildStdout::from_std(helper.stdout)?;
            Ok((helper.child, stdin, stdout, helper.stderr, helper.fence))
        });
        // Only the handle used outside Windows has to be mutable to be waited for.
        #[cfg_attr(windows, allow(unused_mut))]
        let (mut child, mut stdin, stdout, stderr, fence) = match started {
            Ok(started) => started,
            Err(error) => {
                eprintln!(
                    "The speech cleanup helper could not start ({error}). Check that Node runs on this machine; filler words are removed by the word list meanwhile."
                );
                return None;
            }
        };
        let logs = self.0.state_dir.join("logs");
        if let Some(mut stderr) = stderr
            && std::fs::create_dir_all(&logs).is_ok()
            && let Ok(mut log) = std::fs::File::create(logs.join("cleanup-helper.log"))
        {
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut stderr, &mut log);
            });
        }
        tokio::task::spawn_blocking(move || {
            let _ = child.wait();
        });
        let (lines, mut outgoing) = mpsc::unbounded_channel::<String>();
        tokio::spawn(async move {
            while let Some(line) = outgoing.recv().await {
                if stdin.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
            }
        });
        let pending: Pending = Arc::default();
        let waiting = pending.clone();
        tokio::spawn(async move {
            let mut output = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = output.next_line().await {
                let Ok(reply) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if let Some(answered) = reply["id"]
                    .as_u64()
                    .and_then(|id| lock(&waiting).remove(&id))
                {
                    let _ = answered.send(reply["cleaned"].as_str().map(str::to_string));
                }
            }
            lock(&waiting).clear();
        });
        self.watch_idle();
        Some(Running {
            lines,
            pending,
            used: Instant::now(),
            _fence: fence,
        })
    }

    fn watch_idle(&self) {
        let tagger = self.clone();
        let limit = idle_limit();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep((limit / 4).min(Duration::from_secs(30))).await;
                let mut running = lock(&tagger.0.running);
                let Some(current) = running.as_ref() else {
                    return;
                };
                if current.used.elapsed() >= limit {
                    *running = None;
                    return;
                }
            }
        });
    }
}
