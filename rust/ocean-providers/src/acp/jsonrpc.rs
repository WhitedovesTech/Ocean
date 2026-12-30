//! Reusable NDJSON JSON-RPC 2.0 transport over a stdio child process.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::live::{
    Direction, LiveError, TrafficObserver,
    process::{Lines, Program, ProgramSpec, StderrObserver},
};

#[derive(Debug, Clone)]
pub struct IncomingRequest {
    pub id: Value,
    pub method: String,
    pub params: Value,
}

#[derive(Debug, Clone)]
pub enum JsonRpcInbound {
    Request(IncomingRequest),
    Notification { method: String, params: Value },
    Closed(Option<String>),
}

type PendingRequests = HashMap<String, oneshot::Sender<Result<Value, LiveError>>>;

/// Thread-safe handle to a running NDJSON JSON-RPC 2.0 connection.
pub struct JsonRpcConnection {
    program: Arc<Program>,
    next_id: AtomicU64,
    pending: Arc<Mutex<PendingRequests>>,
    closed: Arc<AtomicBool>,
    traffic: Option<TrafficObserver>,
}

fn id_key(id: &Value) -> String {
    match id {
        Value::Number(n) => format!("n:{n}"),
        Value::String(s) => format!("s:{s}"),
        other => other.to_string(),
    }
}

impl JsonRpcConnection {
    /// Spawns a child process and starts its NDJSON reader loop.
    pub fn spawn(
        spec: ProgramSpec,
        stderr_observer: Option<StderrObserver>,
        traffic: Option<TrafficObserver>,
    ) -> Result<(Arc<Self>, mpsc::Receiver<JsonRpcInbound>), LiveError> {
        let (program, lines) = Program::start(spec, stderr_observer)?;
        let (tx, rx) = mpsc::channel(256);
        let conn = Arc::new(Self {
            program: Arc::new(program),
            next_id: AtomicU64::new(1),
            pending: Arc::new(Mutex::new(HashMap::new())),
            closed: Arc::new(AtomicBool::new(false)),
            traffic,
        });
        let reader_conn = Arc::clone(&conn);
        tokio::spawn(async move {
            reader_conn.read_loop(lines, tx).await;
        });
        Ok((conn, rx))
    }

    pub fn pid(&self) -> u32 {
        self.program.pid
    }

    pub fn running_processes(&self) -> u32 {
        self.program.running()
    }

    pub fn stderr_tail(&self) -> String {
        self.program.stderr_tail()
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    fn observe(&self, direction: Direction, frame: &Value) {
        if let Some(observer) = &self.traffic {
            observer(direction, frame);
        }
    }

    async fn send_frame(&self, frame: &Value) -> Result<(), LiveError> {
        let line = serde_json::to_string(frame)
            .map_err(|err| LiveError::Invalid(format!("failed to encode JSON-RPC frame: {err}")))?;
        self.observe(Direction::Sent, frame);
        self.program.send(line).await.map_err(LiveError::Process)
    }

    /// Sends a JSON-RPC request and waits up to `timeout` for the matching response.
    pub async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, LiveError> {
        if self.is_closed() {
            return Err(LiveError::Ended("JSON-RPC connection is closed".into()));
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let id_val = json!(id);
        let key = id_key(&id_val);
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self
                .pending
                .lock()
                .map_err(|_| LiveError::Ended("pending request lock poisoned".into()))?;
            guard.insert(key.clone(), tx);
        }
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id_val,
            "method": method,
            "params": params,
        });
        if let Err(err) = self.send_frame(&frame).await {
            if let Ok(mut guard) = self.pending.lock() {
                guard.remove(&key);
            }
            return Err(err);
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(LiveError::Ended(format!(
                "connection closed while awaiting {method}"
            ))),
            Err(_) => {
                if let Ok(mut guard) = self.pending.lock() {
                    guard.remove(&key);
                }
                Err(LiveError::Unresponsive(method.to_string()))
            }
        }
    }

    /// Sends a JSON-RPC notification (no response expected).
    pub async fn notify(&self, method: &str, params: Value) -> Result<(), LiveError> {
        let frame = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        self.send_frame(&frame).await
    }

    /// Sends a successful JSON-RPC response to a server-initiated request.
    pub async fn respond(&self, id: Value, result: Value) -> Result<(), LiveError> {
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        });
        self.send_frame(&frame).await
    }

    /// Sends a JSON-RPC error response to a server-initiated request.
    pub async fn respond_error(
        &self,
        id: Value,
        code: i64,
        message: &str,
        data: Option<Value>,
    ) -> Result<(), LiveError> {
        let mut err_obj = json!({
            "code": code,
            "message": message,
        });
        if let Some(d) = data {
            err_obj["data"] = d;
        }
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": err_obj,
        });
        self.send_frame(&frame).await
    }

    fn fail_all_pending(&self, reason: &str) {
        self.closed.store(true, Ordering::Relaxed);
        if let Ok(mut guard) = self.pending.lock() {
            for (_, tx) in guard.drain() {
                let _ = tx.send(Err(LiveError::Ended(reason.to_string())));
            }
        }
    }

    async fn read_loop(&self, mut lines: Lines, tx: mpsc::Sender<JsonRpcInbound>) {
        let mut close_reason: Option<String> = None;
        loop {
            match lines.next().await {
                Ok(Some(line)) => {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let Ok(frame) = serde_json::from_str::<Value>(trimmed) else {
                        continue;
                    };
                    self.observe(Direction::Received, &frame);
                    let has_method = frame.get("method").and_then(Value::as_str).is_some();
                    let has_id = frame.get("id").is_some() && !frame["id"].is_null();
                    let is_response = !has_method
                        && has_id
                        && (frame.get("result").is_some() || frame.get("error").is_some());
                    if is_response {
                        let key = id_key(&frame["id"]);
                        let waiter = self
                            .pending
                            .lock()
                            .ok()
                            .and_then(|mut guard| guard.remove(&key));
                        if let Some(waiter) = waiter {
                            if let Some(err) = frame.get("error") {
                                let code = err.get("code").and_then(Value::as_i64).unwrap_or(-1);
                                let message = err
                                    .get("message")
                                    .and_then(Value::as_str)
                                    .unwrap_or("JSON-RPC error")
                                    .to_string();
                                let _ = waiter.send(Err(LiveError::Refused {
                                    method: key,
                                    code,
                                    message,
                                }));
                            } else {
                                let result = frame.get("result").cloned().unwrap_or(Value::Null);
                                let _ = waiter.send(Ok(result));
                            }
                        }
                        continue;
                    }
                    if has_method {
                        let method = frame["method"].as_str().unwrap_or_default().to_string();
                        let params = frame.get("params").cloned().unwrap_or(json!({}));
                        let msg = if has_id {
                            JsonRpcInbound::Request(IncomingRequest {
                                id: frame["id"].clone(),
                                method,
                                params,
                            })
                        } else {
                            JsonRpcInbound::Notification { method, params }
                        };
                        if tx.send(msg).await.is_err() {
                            break;
                        }
                    }
                }
                Ok(None) => {
                    break;
                }
                Err(err) => {
                    close_reason = Some(err.to_string());
                    break;
                }
            }
        }
        let reason = close_reason
            .clone()
            .unwrap_or_else(|| "the ACP agent closed its output".into());
        self.fail_all_pending(&reason);
        let _ = tx.send(JsonRpcInbound::Closed(close_reason)).await;
    }

    pub async fn close(&self) {
        self.fail_all_pending("session closed");
        self.program.stop(Duration::from_secs(2)).await;
    }
}
