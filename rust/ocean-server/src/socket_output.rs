//! Everything written to one socket. Messages arrive already encoded, so the
//! runtime thread only moves bytes.

use std::{
    sync::{Arc, LazyLock},
    time::Duration,
};

use axum::extract::ws::{Message, WebSocket};
use futures_util::{SinkExt, stream::SplitSink};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc};

use crate::protocol::{Outgoing, SOCKET_FRAME_PART_BYTES, split_socket_frame};

/// Messages that may wait for the client before it counts as not reading.
const QUEUED_MESSAGES: usize = 1024;
/// Encoded bytes waiting to be written, in KiB, for one socket and for all of
/// them. A message larger than a limit takes the whole of it.
const SOCKET_BUDGET_KIB: u32 = 16 * 1024;
const SERVER_BUDGET_KIB: u32 = 64 * 1024;
/// Replies of one socket that may be read and encoded but not yet queued.
const BUILDING_PER_SOCKET: usize = 2;
const SOCKET_WRITE_DEADLINE: Duration = Duration::from_secs(10);
const CLOSE_DEADLINE: Duration = Duration::from_millis(200);

pub fn encode(message: &Outgoing) -> String {
    // Outgoing holds only strings, numbers and JSON values, which always encode.
    serde_json::to_string(message).unwrap_or_default()
}

static SERVER_BUDGET: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(SERVER_BUDGET_KIB as usize)));

/// Whether nothing is queued for any client, for tests of memory release.
pub fn server_budget_is_free() -> bool {
    SERVER_BUDGET.available_permits() == SERVER_BUDGET_KIB as usize
}

/// One encoded message and the budget it holds until it has been written.
pub struct Frame {
    pub text: String,
    _held: Vec<OwnedSemaphorePermit>,
}

/// The sending side of a socket's queue.
#[derive(Clone)]
pub struct Output {
    queue: mpsc::Sender<Frame>,
    budget: Arc<Semaphore>,
    building: Arc<Semaphore>,
}

impl Output {
    pub fn new() -> (Self, mpsc::Receiver<Frame>) {
        let (queue, frames) = mpsc::channel(QUEUED_MESSAGES);
        let output = Self {
            queue,
            budget: Arc::new(Semaphore::new(SOCKET_BUDGET_KIB as usize)),
            building: Arc::new(Semaphore::new(BUILDING_PER_SOCKET)),
        };
        (output, frames)
    }

    /// For small replies made by the reader, which must never wait. `false`
    /// means the client has stopped reading.
    pub fn try_send(&self, message: &Outgoing) -> bool {
        let frame = Frame {
            text: encode(message),
            _held: Vec::new(),
        };
        self.queue.try_send(frame).is_ok()
    }

    /// Held from before a large value is read until it is queued, so values do
    /// not pile up faster than the client takes them.
    pub async fn build_slot(&self) -> Option<OwnedSemaphorePermit> {
        self.building.clone().acquire_owned().await.ok()
    }

    /// Waits for room in both byte budgets. `false` means the socket is gone.
    pub async fn send(&self, encoded: String) -> bool {
        let kib = u32::try_from(encoded.len() / 1024 + 1).unwrap_or(u32::MAX);
        let Ok(socket) = self
            .budget
            .clone()
            .acquire_many_owned(kib.min(SOCKET_BUDGET_KIB))
            .await
        else {
            return false;
        };
        let Ok(server) = SERVER_BUDGET
            .clone()
            .acquire_many_owned(kib.min(SERVER_BUDGET_KIB))
            .await
        else {
            return false;
        };
        let frame = Frame {
            text: encoded,
            _held: vec![socket, server],
        };
        self.queue.send(frame).await.is_ok()
    }
}

/// Writes queued messages until the queue ends, a write fails, or `close` is
/// signalled. Closing is the only thing that may cut a message short.
pub async fn write_messages(
    mut socket: SplitSink<WebSocket, Message>,
    mut frames: mpsc::Receiver<Frame>,
    close: Arc<Notify>,
    split_frames: bool,
) {
    let closing = tokio::select! {
        biased;
        () = close.notified() => true,
        () = async {
            while let Some(Frame { text, _held }) = frames.recv().await {
                // A large message gets more time: about 1 MiB a second.
                let deadline = SOCKET_WRITE_DEADLINE
                    + Duration::from_secs((text.len() / (1024 * 1024)) as u64);
                let sent = tokio::time::timeout(
                    deadline,
                    write_message(&mut socket, text, split_frames),
                )
                .await;
                if !matches!(sent, Ok(Ok(()))) {
                    break;
                }
            }
        } => false,
    };
    if closing {
        let _ = tokio::time::timeout(CLOSE_DEADLINE, socket.send(Message::Close(None))).await;
    }
}

async fn write_message(
    socket: &mut SplitSink<WebSocket, Message>,
    encoded: String,
    split_frames: bool,
) -> Result<(), axum::Error> {
    if split_frames && encoded.len() > SOCKET_FRAME_PART_BYTES {
        for part in split_socket_frame(&encoded, SOCKET_FRAME_PART_BYTES) {
            socket.send(Message::Text(part.into())).await?;
        }
        Ok(())
    } else {
        socket.send(Message::Text(encoded.into())).await
    }
}
