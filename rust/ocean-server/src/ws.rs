use std::{
    collections::HashMap,
    io::Read,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use axum::{
    Json,
    extract::{
        Query, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use futures_util::StreamExt;
use ocean_terminal::{EVENT_OVERHEAD, OutputWindow};
use serde_json::{Map, Value, json};
use tokio::{
    sync::{Notify, Semaphore, broadcast::error::RecvError, mpsc, oneshot},
    task::JoinHandle,
};

use crate::{
    asset_links, attachment_writes,
    auth::{self, AuthChange},
    browser, chat, client_activity, desktop_update, device, diff_rpc,
    dynamic_scopes::required_scopes_for_rpc_call,
    editors,
    errors::typed_error_for_method,
    git::{self, GitRefusal},
    host_files, keybindings, launch_worktree, local_servers, managed_folders, path_safety, peer,
    preview, project_clones, project_files,
    protocol::{Incoming, Outgoing, RequestId, parse_ack_window},
    provider_auth, provider_install, provider_rpc, review_rpc, secret_requests,
    server_config::{
        self, ORCHESTRATION_PROTOCOL_VERSION, build_config_event, build_config_object,
    },
    settings::ConfigFileChange,
    settings::{SettingsClient, SettingsStore},
    settings_write::{self, PatchError},
    socket_output::{Output, encode, write_messages},
    source_control_discovery, source_rpc, stacked_action,
    state::AppState,
    storage::Store,
    telemetry,
    terminal::{self, Refusal},
    thread_reads,
    thread_wire::{
        ThreadStreamOptions, build_thread_snapshot_stream_item_paged, event_row_to_stream_item,
    },
    thread_workspace, time, work, workflow_script, workspace_rpc, worktree_setup,
};

const MAX_SOCKETS: usize = 128;
const MAX_STREAMS_PER_SOCKET: usize = 64;
/// Unary requests in progress on one socket; the client keeps far fewer.
const MAX_PENDING_REQUESTS: usize = 256;
/// Each holds at most one 64 KiB write, so this also bounds their memory.
const MAX_WAITING_TERMINAL_JOBS: usize = 256;
const TOO_MANY_WAITING: &str = "Too many terminal actions are waiting.";
/// A live stream retries a failed read a few times before it reports it.
const READ_ATTEMPTS: u32 = 5;
const READ_RETRY_DELAY: Duration = Duration::from_millis(250);
static SOCKET_PERMITS: Semaphore = Semaphore::const_new(MAX_SOCKETS);

pub async fn ws_handler(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let proto_ok = query.get("orchestrationProtocol").is_some_and(|v| v == "2");
    if !proto_ok {
        return (
            StatusCode::UPGRADE_REQUIRED,
            Json(json!({
                "code": "orchestration_protocol_incompatible",
                "message": format!("Update this client to one that supports orchestration protocol {ORCHESTRATION_PROTOCOL_VERSION}."),
                "orchestrationProtocolVersion": ORCHESTRATION_PROTOCOL_VERSION
            })),
        )
            .into_response();
    }

    let ticket = query.get("wsTicket").cloned();
    let dpop_proof = headers
        .get("dpop")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .or_else(|| query.get("dpop").cloned());
    let store = state.auth.clone();
    let peer_headers = headers.clone();
    // Ticket use and proof replay markers are written to disk here.
    let authenticated = work::auth(move || {
        store.authenticate_ws_upgrade(&headers, ticket.as_deref(), dpop_proof.as_deref(), "/ws")
    })
    .await;
    let session = match authenticated {
        Some(Ok(session)) => session,
        Some(Err(failure)) => return auth::auth_error_response(failure),
        None => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };

    let split_frames = query.contains_key("frameParts");
    let ack_window = parse_ack_window(query.get("ackWindow").map(String::as_str));

    let mut client =
        SettingsClient::from_capabilities(query.get("clientCapabilities").map(String::as_str));
    client.direct_route = peer::is_direct_route(&peer_headers);
    client.tailscale_peer = peer::is_tailscale_peer(&peer_headers);

    let permit = match SOCKET_PERMITS.try_acquire() {
        Ok(permit) => permit,
        Err(_) => return StatusCode::TOO_MANY_REQUESTS.into_response(),
    };
    ws.on_upgrade(move |socket| async move {
        let _permit = permit;
        handle_socket(socket, state, session, split_frames, ack_window, client).await;
    })
}

struct StreamHandle {
    task: JoinHandle<()>,
    ack_notify: Arc<Notify>,
    unacked: Arc<AtomicU64>,
    fiber_id: u64,
    /// Terminal output is windowed by bytes; each acknowledgement frees one
    /// chunk.
    window: Option<Arc<Mutex<OutputWindow>>>,
}

type Job = Box<dyn FnOnce() + Send>;

/// What one socket keeps between messages.
struct SocketContext {
    /// Requests and streams in progress, by request id.
    streams: HashMap<RequestId, StreamHandle>,
    next_fiber: AtomicU64,
    /// Names this connection as a viewer of shared terminals.
    viewer: String,
    ordered: Option<mpsc::Sender<Job>>,
    /// Set the moment the connection or its permission ends. Work still waiting
    /// then never starts.
    closed: Arc<AtomicBool>,
    /// What this client said it can decode.
    client: SettingsClient,
}

impl Drop for SocketContext {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
        client_activity::forget(&self.viewer);
        // Its browser profiles stop counting.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(browser::profiles(self.viewer.clone(), None));
        }
    }
}

impl SocketContext {
    fn new(client: SettingsClient) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            streams: HashMap::new(),
            next_fiber: AtomicU64::new(1),
            viewer: format!("socket:{}", NEXT.fetch_add(1, Ordering::Relaxed)),
            ordered: None,
            closed: Arc::default(),
            client,
        }
    }

    /// Runs terminal operations one at a time in the order they arrived, off
    /// the runtime thread: keystrokes must not overtake each other. One whose
    /// caller is gone by its turn is skipped; the job can ask again while it
    /// waits. `None` when too many are waiting.
    fn in_order<T: Send + 'static>(
        &mut self,
        job: impl FnOnce(&dyn Fn() -> bool) -> T + Send + 'static,
    ) -> Option<oneshot::Receiver<T>> {
        let sender = self.ordered.get_or_insert_with(|| {
            let (sender, mut jobs) = mpsc::channel::<Job>(MAX_WAITING_TERMINAL_JOBS);
            tokio::spawn(async move {
                while let Some(job) = jobs.recv().await {
                    let _ = tokio::task::spawn_blocking(job).await;
                }
            });
            sender
        });
        let closed = self.closed.clone();
        let (answer, answered) = oneshot::channel();
        sender
            .try_send(Box::new(move || {
                let wanted = || !closed.load(Ordering::Acquire) && !answer.is_closed();
                if wanted() {
                    let result = job(&wanted);
                    let _ = answer.send(result);
                }
            }))
            .ok()?;
        Some(answered)
    }
}

pub(crate) fn subscribe_session_changes(
    auth: &auth::AuthStore,
    db_watch: &crate::db_watch::DbWatcher,
    session_id: &str,
) -> Option<(
    tokio::sync::broadcast::Receiver<AuthChange>,
    tokio::sync::watch::Receiver<u64>,
)> {
    let auth_rx = auth.subscribe_changes();
    let mut db_rx = db_watch.subscribe();
    let _ = db_rx.borrow_and_update();
    auth.is_session_active(session_id)
        .then_some((auth_rx, db_rx))
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |value| value.as_millis() as i64)
}

/// The sessions a socket depends on: the one it opened with and each successor
/// it has moved to. Returns how long the newest one still has, or `None` once
/// the socket must close. Anything that cannot be read closes it.
fn session_time_left(
    auth: &auth::AuthStore,
    session: &auth::VerifiedSession,
    chain: &mut Vec<String>,
) -> Option<Duration> {
    loop {
        let mut newest = None;
        for id in chain.iter() {
            let state = auth.session_state(id)?;
            if state.revoked {
                return None;
            }
            newest = Some(state);
        }
        let newest = newest?;
        // A renewal moves the row's expiry in place. A credential that cannot
        // be renewed also keeps its own deadline until a successor replaces it.
        let deadline = if session.deadline_follows_row || chain.len() > 1 {
            newest.expires_at_ms
        } else {
            newest.expires_at_ms.min(session.expires_at_ms)
        };
        let left = deadline.saturating_sub(now_ms());
        if left > 0 {
            return Some(Duration::from_millis(left as u64));
        }
        let thumbprint = session.proof_key_thumbprint.as_deref()?;
        let successor = auth.latest_session_for_proof_key(thumbprint)?;
        if chain.contains(&successor) {
            return None;
        }
        let replacement = auth.session_state(&successor)?;
        // The socket keeps its first permissions, so the successor must hold them all.
        if replacement.subject != session.subject
            || !session
                .permissions
                .iter()
                .all(|permission| replacement.scopes.contains(permission))
        {
            return None;
        }
        chain.push(successor);
    }
}

pub(crate) async fn monitor_session(
    state: Arc<AppState>,
    session: auth::VerifiedSession,
    mut auth_rx: tokio::sync::broadcast::Receiver<AuthChange>,
    mut db_rx: tokio::sync::watch::Receiver<u64>,
) {
    let mut interval =
        tokio::time::interval(Duration::from_millis(state.poll_ms.clamp(1_000, 5_000)));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut db_active = state.db_watch.is_active();
    let mut chain = vec![session.session_id.clone()];
    loop {
        let auth = state.auth.clone();
        let checked = session.clone();
        let mut sessions = chain.clone();
        // Not limited with the other jobs: a busy server must not delay revocation.
        let read = tokio::task::spawn_blocking(move || {
            session_time_left(&auth, &checked, &mut sessions).map(|left| (left, sessions))
        })
        .await;
        let Ok(Some((left, sessions))) = read else {
            return;
        };
        chain = sessions;
        tokio::select! {
            // The row is read again at the deadline: it may have moved.
            () = tokio::time::sleep(left) => {}
            event = auth_rx.recv() => {
                match event {
                    Ok(AuthChange::ClientRemoved(id)) if chain.contains(&id) => return,
                    Err(RecvError::Closed) => return,
                    _ => {}
                }
            }
            result = db_rx.changed(), if db_active => { if result.is_err() { db_active = false; } }
            _ = interval.tick() => {}
        }
    }
}

async fn handle_socket(
    mut socket: WebSocket,
    state: Arc<AppState>,
    session: auth::VerifiedSession,
    split_frames: bool,
    ack_window: usize,
    client: SettingsClient,
) {
    let subscriptions = {
        let store = state.auth.clone();
        let db_watch = state.db_watch.clone();
        let session_id = session.session_id.clone();
        work::auth(move || {
            let found = subscribe_session_changes(&store, &db_watch, &session_id);
            if found.is_some() {
                store.mark_connected(&session_id);
            }
            found
        })
        .await
        .flatten()
    };
    let Some((auth_rx, db_rx)) = subscriptions else {
        let _ = tokio::time::timeout(
            Duration::from_millis(200),
            socket.send(Message::Close(None)),
        )
        .await;
        return;
    };
    let (writer, mut reader) = socket.split();
    let (output, frames) = Output::new();
    let close = Arc::new(Notify::new());
    let mut writer_task = tokio::spawn(write_messages(writer, frames, close.clone(), split_frames));
    // Ends when the session does, and also if it fails: either closes the socket.
    let mut monitor = tokio::spawn(monitor_session(
        state.clone(),
        session.clone(),
        auth_rx,
        db_rx,
    ));
    let mut socket = SocketContext::new(client);
    loop {
        tokio::select! {
            _ = &mut monitor => break,
            _ = &mut writer_task => break,
            maybe_in = reader.next() => {
                let Some(Ok(frame)) = maybe_in else { break; };
                match frame {
                    Message::Text(text) => {
                        let Ok(incoming) = serde_json::from_str::<Incoming>(&text) else { continue; };
                        if !handle_incoming(incoming, &state, &session, &output, &mut socket, ack_window) {
                            break;
                        }
                    }
                    // Pings are answered by the protocol layer, between frames.
                    // Only closing may cut a message that is being written.
                    Message::Close(_) => break,
                    _ => {}
                }
            }
        }
    }
    // Before anything that waits: a job may be about to start.
    socket.closed.store(true, Ordering::Release);
    for (_, handle) in socket.streams.drain() {
        handle.task.abort();
    }
    monitor.abort();
    if !writer_task.is_finished() {
        close.notify_one();
        if tokio::time::timeout(Duration::from_millis(250), &mut writer_task)
            .await
            .is_err()
        {
            writer_task.abort();
        }
    }
    let store = state.auth.clone();
    let session_id = session.session_id;
    let _ = work::auth(move || store.mark_disconnected(&session_id)).await;
}

pub(crate) fn is_stream(tag: &str) -> bool {
    matches!(
        tag,
        "subscribeServerConfig"
            | "subscribeAuthAccess"
            | "orchestration.subscribeShell"
            | "orchestration.subscribePromptSuggestion"
            | "orchestration.subscribeCommandOutput"
            | "orchestration.subscribeThread"
            | "terminal.attach"
            | "terminal.observe"
            | "subscribeTerminalMetadata"
            | "subscribeVcsBranch"
            | "subscribeVcsStatus"
            | "git.runStackedAction"
            | "server.updateServerWithProgress"
            | "subscribeWorktreeSetup"
            | "subscribeProjectClones"
            | "pullRequests.subscribeRefreshes"
            | "pullRequests.subscribeLinkedThreadRefreshes"
            | "subscribeServerLifecycle"
            | "scheduledTasks.subscribe"
            | "server.getStorageCleanupReport"
            | crate::database_storage::STREAM
            | provider_auth::STREAM
            | provider_install::STREAM
            | telemetry::STREAM
    ) || preview::is_stream(tag)
        || tag == device::STATE_STREAM
        || tag == local_servers::STREAM
}

/// Acts on one client message without waiting for anything. `false` closes the
/// socket.
fn handle_incoming(
    incoming: Incoming,
    state: &Arc<AppState>,
    session: &auth::VerifiedSession,
    output: &Output,
    socket: &mut SocketContext,
    ack_window: usize,
) -> bool {
    macro_rules! reply {
        ($value:expr) => {
            if !output.try_send(&$value) {
                return false;
            }
        };
    }
    match incoming {
        Incoming::Ping => {
            reply!(Outgoing::Pong);
        }
        Incoming::Eof => {}
        Incoming::Ack { request_id } => {
            if let Some(handle) = socket.streams.get(&request_id) {
                if let Some(window) = &handle.window {
                    lock(window).record_ack(monotonic_ms(), 1);
                    handle.ack_notify.notify_one();
                    return true;
                }
                let _ = handle
                    .unacked
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                        Some(value.saturating_sub(ack_window as u64))
                    });
                handle.ack_notify.notify_one();
            }
        }
        Incoming::Interrupt { request_id } => {
            if let Some(handle) = socket.streams.remove(&request_id) {
                handle.task.abort();
                reply!(Outgoing::interrupted(request_id, handle.fiber_id));
            }
        }
        Incoming::Request {
            id,
            tag,
            payload,
            is_notification,
            discard,
            ..
        } => {
            if is_notification || discard {
                return true;
            }
            let Some(required_scopes) = required_scopes_for_rpc_call(&tag, &payload) else {
                reply!(Outgoing::failure(
                    id,
                    json!({
                        "_tag": "EnvironmentAuthorizationError",
                        "message": "RPC method has no declared authorization scope."
                    }),
                ));
                return true;
            };
            if !chat::decodes(&tag, &payload) {
                reply!(Outgoing::defect(id, json!("Invalid request payload.")));
                return true;
            }
            for required in required_scopes {
                if !session.has_permission(required) {
                    reply!(Outgoing::failure(id, auth::scope_required_error(required)));
                    return true;
                }
            }
            // Removing a worktree may run the project's own teardown, which
            // only a session that could run commands anyway may start.
            let mut payload = payload;
            if tag == "vcs.removeWorktree" && payload.is_object() {
                payload["projectCommands"] = json!(
                    session.has_permission("orchestration:operate")
                        || session.has_permission("terminal:operate")
                );
            }
            // What a queued edit may become depends on the stored message.
            let mut payload = match &state.chat {
                Some(chat)
                    if tag == "orchestration.dispatchCommand"
                        && !session.has_permission("providers:manage") =>
                {
                    match chat.queued_edit_with_files(payload) {
                        Ok(payload) => payload,
                        Err(()) => {
                            reply!(Outgoing::failure(
                                id,
                                auth::scope_required_error("providers:manage")
                            ));
                            return true;
                        }
                    }
                }
                _ => payload,
            };
            // Said by the server from the session, over anything the client sent.
            if tag == "orchestration.dispatchCommand"
                && let Some(command) = payload.as_object_mut()
            {
                command.insert(
                    "canRememberProjectApproval".to_string(),
                    json!(session.has_permission("settings:write")),
                );
            }
            socket
                .streams
                .retain(|_, handle| !handle.task.is_finished());
            let limit = if is_stream(&tag) {
                MAX_STREAMS_PER_SOCKET
            } else {
                MAX_PENDING_REQUESTS
            };
            if socket.streams.len() >= limit || socket.streams.contains_key(&id) {
                reply!(Outgoing::failure(
                    id,
                    json!({"_tag": "EnvironmentAuthorizationError", "message": "Stream limit reached or request ID already active."})
                ));
                return true;
            }
            match tag.as_str() {
                "subscribeServerConfig" => {
                    spawn_server_config_stream(
                        id,
                        payload,
                        state.clone(),
                        output.clone(),
                        &mut socket.streams,
                        &socket.next_fiber,
                        socket.client,
                    );
                }
                "subscribeAuthAccess" => {
                    spawn_auth_access_stream(
                        id,
                        session.session_id.clone(),
                        state.clone(),
                        output.clone(),
                        &mut socket.streams,
                        &socket.next_fiber,
                        ack_window,
                    );
                }
                "orchestration.subscribePromptSuggestion" => {
                    spawn_prompt_suggestion_stream(
                        id,
                        &payload,
                        state.clone(),
                        output.clone(),
                        socket,
                        ack_window,
                    );
                }
                "orchestration.subscribeCommandOutput" => {
                    spawn_command_output_stream(
                        id,
                        &payload,
                        state.clone(),
                        output.clone(),
                        socket,
                        ack_window,
                    );
                }
                "orchestration.subscribeShell" => {
                    spawn_shell_stream(
                        id,
                        payload,
                        state.clone(),
                        output.clone(),
                        &mut socket.streams,
                        &socket.next_fiber,
                        ack_window,
                    );
                }
                "orchestration.subscribeThread" => {
                    spawn_thread_stream(
                        id,
                        payload,
                        state.clone(),
                        output.clone(),
                        &mut socket.streams,
                        &socket.next_fiber,
                        ack_window,
                    );
                }
                "scheduledTasks.subscribe" => {
                    spawn_scheduled_tasks_stream(
                        id,
                        state.clone(),
                        output.clone(),
                        socket,
                        ack_window,
                    );
                }
                "subscribeServerLifecycle" => {
                    spawn_lifecycle_stream(id, state.clone(), output.clone(), socket);
                }
                tag if preview::is_stream(tag) => {
                    spawn_preview_stream(id, tag, &payload, output.clone(), socket, ack_window);
                }
                "subscribeWorktreeSetup" => {
                    spawn_setup_stream(id, payload, output.clone(), socket, ack_window);
                }
                "subscribeProjectClones" => {
                    let mut changes = project_clones::subscribe();
                    changes.mark_changed();
                    spawn_watch_stream(id, changes, output.clone(), socket, ack_window);
                }
                "server.getStorageCleanupReport" => {
                    let mut changes = crate::storage_cleanup::reports();
                    changes.mark_changed();
                    spawn_watch_stream(id, changes, output.clone(), socket, ack_window);
                }
                crate::database_storage::STREAM => {
                    let watch = crate::database_storage::Watch::new(state.db_path.as_deref());
                    spawn_watch_stream(id, watch, output.clone(), socket, ack_window);
                }
                crate::database_storage::RECLAIM => {
                    reply!(Outgoing::failure(id, crate::database_storage::refusal()));
                }
                provider_auth::STREAM => {
                    let watch = state.providers.clone().and_then(|registry| {
                        provider_auth::Watch::new(registry, session.session_id.clone(), &payload)
                    });
                    let Some(watch) = watch else {
                        reply!(Outgoing::defect(id, json!("Invalid request payload.")));
                        return true;
                    };
                    spawn_sign_in_stream(id, watch, output.clone(), socket, ack_window);
                }
                provider_install::STREAM => {
                    let registry = state.providers.clone();
                    let Some(watch) = provider_install::Watch::new(registry, &payload) else {
                        reply!(Outgoing::defect(id, json!("Invalid request payload.")));
                        return true;
                    };
                    spawn_watch_stream(id, watch, output.clone(), socket, ack_window);
                }
                telemetry::STREAM => {
                    let watch = telemetry::Watch::new();
                    spawn_watch_stream(id, watch, output.clone(), socket, ack_window);
                }
                tag if telemetry::handles(tag) => {
                    let logs = state.settings.state_dir().map(|dir| dir.join("logs"));
                    spawn_telemetry_request(
                        id,
                        tag.to_string(),
                        payload,
                        logs,
                        output.clone(),
                        socket,
                    );
                }
                "server.getUsageSummary" | "server.refreshUsageRates" => {
                    let Some(usage) = state.usage.clone() else {
                        reply!(Outgoing::defect(id, json!("Usage is unavailable.")));
                        return true;
                    };
                    spawn_usage_request(
                        id,
                        tag == "server.getUsageSummary",
                        payload,
                        usage,
                        output.clone(),
                        socket,
                    );
                }
                tag if provider_install::is_method(tag) => {
                    let registry = state.providers.clone();
                    reply!(match provider_install::answer(registry, tag, &payload) {
                        Some(Ok(value)) => Outgoing::success(id, value),
                        Some(Err(error)) => Outgoing::failure(id, error),
                        None => Outgoing::defect(id, json!("Invalid request payload.")),
                    });
                }
                tag if provider_auth::is_method(tag) => spawn_sign_in_request(
                    id,
                    tag.to_string(),
                    session.session_id.clone(),
                    payload,
                    (
                        state.providers.clone(),
                        state.chat.as_ref().map(|chat| chat.engine.clone()),
                    ),
                    output.clone(),
                    socket,
                ),
                "server.reportClientActivity" => {
                    if client_activity::report(&socket.viewer, &payload) {
                        reply!(Outgoing::success(id, Value::Null));
                    } else {
                        reply!(Outgoing::defect(id, json!("Invalid request payload.")));
                    }
                }
                device::STATE_STREAM => {
                    spawn_device_stream(id, state.clone(), output.clone(), socket, ack_window);
                }
                local_servers::STREAM => {
                    let Some(configured) = local_servers::configured(&payload) else {
                        reply!(Outgoing::defect(id, json!("Invalid request payload.")));
                        return true;
                    };
                    spawn_local_servers_stream(
                        id,
                        configured,
                        state.clone(),
                        output.clone(),
                        socket,
                        ack_window,
                    );
                }
                tag if browser::takes(tag) => {
                    spawn_browser_request(id, tag.to_string(), payload, output.clone(), socket);
                }
                "preview.reportProfiles" => match preview::answer(&tag, &payload) {
                    Ok(value) => {
                        tokio::spawn(browser::profiles(socket.viewer.clone(), Some(payload)));
                        reply!(Outgoing::success(id, value));
                    }
                    Err(preview::Refusal::Failed(error)) => reply!(Outgoing::failure(id, error)),
                    Err(preview::Refusal::Invalid) => {
                        reply!(Outgoing::defect(id, json!("Invalid request payload.")));
                    }
                },
                tag if device::is_method(tag) || local_servers::is_method(tag) => {
                    if let Some(scope) = device::extra_scope(tag, &payload)
                        && !session.has_permission(scope)
                    {
                        reply!(Outgoing::failure(id, auth::scope_required_error(scope)));
                        return true;
                    }
                    spawn_device_request(
                        id,
                        tag.to_string(),
                        payload,
                        state.clone(),
                        output.clone(),
                        socket,
                    );
                }
                "subscribeVcsBranch" => {
                    spawn_branch_stream(id, payload, output.clone(), socket, ack_window);
                }
                "git.runStackedAction" => spawn_stacked_action(
                    id,
                    payload,
                    state.clone(),
                    output.clone(),
                    socket,
                    ack_window,
                ),
                "server.updateServerWithProgress" => spawn_update_stream(
                    id,
                    payload,
                    state.database_migration,
                    output.clone(),
                    socket,
                    ack_window,
                ),
                "subscribeVcsStatus" => {
                    spawn_status_stream(
                        id,
                        payload,
                        state.clone(),
                        output.clone(),
                        socket,
                        ack_window,
                    );
                }
                "pullRequests.subscribeRefreshes" => {
                    spawn_pr_refresh_stream(id, payload, output.clone(), socket, ack_window);
                }
                "pullRequests.subscribeLinkedThreadRefreshes" => {
                    spawn_pr_linked_refresh_stream(id, output.clone(), socket, ack_window);
                }
                tag if terminal::is_terminal_method(tag) => spawn_terminal(
                    id,
                    tag.to_string(),
                    payload,
                    state,
                    output.clone(),
                    ack_window,
                    socket,
                ),
                _ => spawn_request(id, tag, payload, state.clone(), output.clone(), socket),
            }
        }
    }
    true
}

fn lock<T>(value: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    value
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn monotonic_ms() -> f64 {
    static START: std::sync::LazyLock<std::time::Instant> =
        std::sync::LazyLock::new(std::time::Instant::now);
    START.elapsed().as_secs_f64() * 1_000.0
}

fn spawn_terminal(
    id: RequestId,
    tag: String,
    payload: Value,
    state: &Arc<AppState>,
    output: Output,
    ack_window: usize,
    socket: &mut SocketContext,
) {
    let fiber_id = socket.next_fiber.fetch_add(1, Ordering::Relaxed);
    let ack_notify = Arc::new(Notify::new());
    let unacked = Arc::new(AtomicU64::new(0));
    let mut window = None;
    let task_id = id.clone();
    let task = match terminal::parse(&tag, &payload) {
        Err(refusal) => {
            let reply = match refusal {
                Refusal::Invalid(reason) => Outgoing::defect(task_id, json!(reason)),
                Refusal::Unsupported(error) => Outgoing::failure(task_id, error),
            };
            tokio::spawn(async move {
                output.send(encode(&reply)).await;
            })
        }
        Ok(request) => {
            let manager = state.terminals.get(state.settings.state_dir());
            let viewer = socket.viewer.clone();
            match request {
                request @ (terminal::Request::Attach(_) | terminal::Request::Observe(_)) => {
                    // A closed socket drops the subscription at once.
                    let subscribed = socket.in_order(move |_| match request {
                        terminal::Request::Attach(input) => {
                            Some(crate::worktree_restore::recovering(
                                &input.observe.thread_id,
                                input.cwd.as_deref(),
                                || manager.attach(input.clone(), &viewer),
                            ))
                        }
                        terminal::Request::Observe(input) => Some(manager.observe(input)),
                        _ => None,
                    });
                    let bytes = Arc::new(Mutex::new(OutputWindow::new(true)));
                    window = Some(bytes.clone());
                    let notify = ack_notify.clone();
                    tokio::spawn(async move {
                        let Some(subscribed) = subscribed else {
                            let reply = Outgoing::defect(task_id, json!(TOO_MANY_WAITING));
                            output.send(encode(&reply)).await;
                            return;
                        };
                        let mut subscription = match subscribed.await {
                            Ok(Some(Ok(subscription))) => subscription,
                            Ok(Some(Err(error))) => {
                                let error = terminal::error_value(&error);
                                output
                                    .send(encode(&Outgoing::failure(task_id, error)))
                                    .await;
                                return;
                            }
                            Ok(None) | Err(_) => return,
                        };
                        loop {
                            while lock(&bytes).is_full() {
                                notify.notified().await;
                            }
                            let Some(events) = subscription.next().await else {
                                return;
                            };
                            let size = events
                                .iter()
                                .fold(EVENT_OVERHEAD, |total, event| total + event.queued_size());
                            let values = events
                                .iter()
                                .filter_map(|event| serde_json::to_value(event).ok())
                                .collect();
                            let chunk = encode(&Outgoing::chunk(task_id.clone(), values));
                            lock(&bytes).record_send(size, monotonic_ms());
                            if !output.send(chunk).await {
                                return;
                            }
                        }
                    })
                }
                terminal::Request::Metadata => {
                    let notify = ack_notify.clone();
                    let unacked = unacked.clone();
                    let limit = if ack_window > 1 { 8 } else { 1 };
                    tokio::spawn(async move {
                        let mut changes = manager.subscribe_metadata();
                        loop {
                            wait_for_window(&unacked, &notify, limit).await;
                            let Some(change) = changes.next().await else {
                                return;
                            };
                            let value = serde_json::to_value(change).unwrap_or(Value::Null);
                            let chunk = encode(&Outgoing::chunk(task_id.clone(), vec![value]));
                            if !send_windowed(&output, chunk, &unacked, &notify, limit).await {
                                return;
                            }
                        }
                    })
                }
                request => {
                    let answered = socket.in_order(move |still_wanted| {
                        terminal::answer(&manager, &request, &viewer, still_wanted)
                    });
                    tokio::spawn(async move {
                        let Some(answered) = answered else {
                            let reply = Outgoing::defect(task_id, json!(TOO_MANY_WAITING));
                            output.send(encode(&reply)).await;
                            return;
                        };
                        let reply = match answered.await {
                            Ok(Ok(value)) => Outgoing::success(task_id, value),
                            Ok(Err(error)) => Outgoing::failure(task_id, error),
                            Err(_) => return,
                        };
                        output.send(encode(&reply)).await;
                    })
                }
            }
        }
    };
    socket.streams.insert(
        id,
        StreamHandle {
            task,
            ack_notify,
            unacked,
            fiber_id,
            window,
        },
    );
}

/// `subscribeWorktreeSetup`: the thread's setup now, then each newer snapshot.
/// A slow reader gets the newest one only.
fn spawn_setup_stream(
    id: RequestId,
    payload: Value,
    output: Output,
    socket: &mut SocketContext,
    ack_window: usize,
) {
    let fiber_id = socket.next_fiber.fetch_add(1, Ordering::Relaxed);
    let ack_notify = Arc::new(Notify::new());
    let unacked = Arc::new(AtomicU64::new(0));
    let notify = ack_notify.clone();
    let window = unacked.clone();
    let task_id = id.clone();
    let task = tokio::spawn(async move {
        let limit = if ack_window > 1 { 8 } else { 1 };
        let thread = payload["threadId"].as_str().unwrap_or_default().to_string();
        let with_check = payload["includeProjectCheck"] == true;
        let (mut latest, mut changes) = worktree_setup::subscribe(&thread);
        let mut sent = None;
        let mut first = true;
        loop {
            wait_for_window(&window, &notify, limit).await;
            // Everything queued meanwhile is replaced by the newest.
            while let Ok((changed, snapshot)) = changes.try_recv() {
                if changed == thread {
                    latest = snapshot;
                }
            }
            let sequence = latest["sequence"].as_u64();
            if first || sequence.is_none() && sent.is_some() || sequence > sent {
                first = false;
                sent = sequence;
                let mut shown = latest.clone();
                if !with_check
                    && shown["stages"][0]["id"] == "check-project"
                    && let Some(stages) = shown["stages"].as_array_mut()
                {
                    stages.remove(0);
                }
                let chunk = encode(&Outgoing::chunk(task_id.clone(), vec![shown]));
                if !send_windowed(&output, chunk, &window, &notify, limit).await {
                    return;
                }
            }
            loop {
                match changes.recv().await {
                    Ok((changed, snapshot)) if changed == thread => {
                        latest = snapshot;
                        break;
                    }
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        latest = worktree_setup::subscribe(&thread).0;
                        break;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                }
            }
        }
    });
    socket.streams.insert(
        id,
        StreamHandle {
            task,
            ack_notify,
            unacked,
            fiber_id,
            window: None,
        },
    );
}

/// `git.runStackedAction`: each step as it happens, then the end of the stream.
fn spawn_stacked_action(
    id: RequestId,
    payload: Value,
    state: Arc<AppState>,
    output: Output,
    socket: &mut SocketContext,
    ack_window: usize,
) {
    let fiber_id = socket.next_fiber.fetch_add(1, Ordering::Relaxed);
    let ack_notify = Arc::new(Notify::new());
    let unacked = Arc::new(AtomicU64::new(0));
    let notify = ack_notify.clone();
    let window = unacked.clone();
    let task_id = id.clone();
    let task = tokio::spawn(async move {
        if !stacked_action::accepts(&payload) {
            let reply = Outgoing::defect(task_id, json!("Invalid request payload."));
            let _ = output.send(encode(&reply)).await;
            return;
        }
        let limit = if ack_window > 1 { 8 } else { 1 };
        let (events, mut heard) = tokio::sync::mpsc::unbounded_channel();
        // Dropping this task ends the action's Git and model processes.
        let cancel = stacked_action::CancelOnDrop::default();
        let flag = cancel.flag();
        let runtime = tokio::runtime::Handle::current();
        let action = tokio::task::spawn_blocking(move || {
            stacked_action::run(&state, &runtime, &payload, &flag, &move |event| {
                let _ = events.send(event);
            })
        });
        while let Some(event) = heard.recv().await {
            wait_for_window(&window, &notify, limit).await;
            let chunk = encode(&Outgoing::chunk(task_id.clone(), vec![event]));
            if !send_windowed(&output, chunk, &window, &notify, limit).await {
                return;
            }
        }
        let reply = match action.await {
            Ok(Ok(())) => Outgoing::success(task_id, Value::Null),
            Ok(Err(error)) => Outgoing::failure(task_id, error),
            Err(_) => Outgoing::defect(task_id, json!("The action stopped unexpectedly.")),
        };
        let _ = output.send(encode(&reply)).await;
    });
    socket.streams.insert(
        id,
        StreamHandle {
            task,
            ack_notify,
            unacked,
            fiber_id,
            window: None,
        },
    );
}

/// An update another device asked of the desktop app, stage by stage. It goes
/// on when the socket goes: the app restarts this server at the end of it.
fn spawn_update_stream(
    id: RequestId,
    payload: Value,
    database: Option<i64>,
    output: Output,
    socket: &mut SocketContext,
    ack_window: usize,
) {
    let fiber_id = socket.next_fiber.fetch_add(1, Ordering::Relaxed);
    let ack_notify = Arc::new(Notify::new());
    let unacked = Arc::new(AtomicU64::new(0));
    let notify = ack_notify.clone();
    let window = unacked.clone();
    let task_id = id.clone();
    let task = tokio::spawn(async move {
        if !desktop_update::accepts("server.updateServerWithProgress", &payload) {
            let reply = Outgoing::defect(task_id, json!("Invalid request payload."));
            let _ = output.send(encode(&reply)).await;
            return;
        }
        let limit = if ack_window > 1 { 8 } else { 1 };
        let (events, mut heard) = tokio::sync::mpsc::unbounded_channel();
        let update = tokio::spawn(async move {
            let stages = events.clone();
            let result = desktop_update::update(&payload, database, move |stage| {
                let _ = stages.send(json!({ "type": "progress", "stage": stage }));
            })
            .await;
            result.map(|result| {
                let _ = events.send(json!({ "type": "complete", "result": result }));
            })
        });
        while let Some(event) = heard.recv().await {
            wait_for_window(&window, &notify, limit).await;
            let chunk = encode(&Outgoing::chunk(task_id.clone(), vec![event]));
            if !send_windowed(&output, chunk, &window, &notify, limit).await {
                return;
            }
        }
        let reply = match update.await {
            Ok(Ok(())) => Outgoing::success(task_id, Value::Null),
            Ok(Err(error)) => Outgoing::failure(task_id, error),
            Err(_) => Outgoing::defect(task_id, json!("The update stopped unexpectedly.")),
        };
        let _ = output.send(encode(&reply)).await;
    });
    socket.streams.insert(
        id,
        StreamHandle {
            task,
            ack_notify,
            unacked,
            fiber_id,
            window: None,
        },
    );
}

/// The branch checked out in a folder, again each time it changes.
fn spawn_branch_stream(
    id: RequestId,
    payload: Value,
    output: Output,
    socket: &mut SocketContext,
    ack_window: usize,
) {
    let fiber_id = socket.next_fiber.fetch_add(1, Ordering::Relaxed);
    let ack_notify = Arc::new(Notify::new());
    let unacked = Arc::new(AtomicU64::new(0));
    let notify = ack_notify.clone();
    let window = unacked.clone();
    let task_id = id.clone();
    let task = tokio::spawn(async move {
        let limit = if ack_window > 1 { 8 } else { 1 };
        let mut watch = match work::heavy(move || git::BranchWatch::start(&payload)).await {
            Some(Ok(watch)) => watch,
            Some(Err(refusal)) => {
                let reply = match refusal {
                    GitRefusal::Failed(error) => Outgoing::failure(task_id, error),
                    GitRefusal::Invalid(reason) => Outgoing::defect(task_id, json!(reason)),
                };
                let _ = output.send(encode(&reply)).await;
                return;
            }
            None => return,
        };
        let mut last = None;
        loop {
            wait_for_window(&window, &notify, limit).await;
            let folder = watch.folder();
            match work::heavy(move || git::branch_value(&folder)).await {
                Some(Ok(value)) if last.as_ref() != Some(&value) => {
                    let chunk = encode(&Outgoing::chunk(task_id.clone(), vec![value.clone()]));
                    last = Some(value);
                    if !send_windowed(&output, chunk, &window, &notify, limit).await {
                        return;
                    }
                }
                Some(Ok(_)) => {}
                Some(Err(error)) => {
                    let _ = output
                        .send(encode(&Outgoing::failure(task_id, error)))
                        .await;
                    return;
                }
                None => return,
            }
            if !watch.changed().await {
                return;
            }
        }
    });
    socket.streams.insert(
        id,
        StreamHandle {
            task,
            ack_notify,
            unacked,
            fiber_id,
            window: None,
        },
    );
}

/// How long an idle stream waits at most between remote reads.
const REMOTE_IDLE_MAX: Duration = Duration::from_secs(5 * 60);

/// `subscribeVcsStatus`: a snapshot, then each part as it changes. A stream
/// that asks for the remote also reads it now and then.
fn spawn_status_stream(
    id: RequestId,
    payload: Value,
    state: Arc<AppState>,
    output: Output,
    socket: &mut SocketContext,
    ack_window: usize,
) {
    let fiber_id = socket.next_fiber.fetch_add(1, Ordering::Relaxed);
    let ack_notify = Arc::new(Notify::new());
    let unacked = Arc::new(AtomicU64::new(0));
    let notify = ack_notify.clone();
    let window = unacked.clone();
    let task_id = id.clone();
    let omit_files = payload.get("omitWorkingTreeFiles") == Some(&json!(true));
    let task = tokio::spawn(async move {
        let limit = if ack_window > 1 { 8 } else { 1 };
        let mut watch = match work::heavy(move || git::StatusWatch::start(&payload)).await {
            Some(Ok(watch)) => watch,
            Some(Err(refusal)) => {
                let reply = match refusal {
                    GitRefusal::Failed(error) => Outgoing::failure(task_id, error),
                    GitRefusal::Invalid(reason) => Outgoing::defect(task_id, json!(reason)),
                };
                let _ = output.send(encode(&reply)).await;
                return;
            }
            None => return,
        };
        let strip = |mut local: Value| {
            if omit_files && let Some(tree) = local.get_mut("workingTree") {
                tree["files"] = json!([]);
            }
            local
        };
        macro_rules! emit {
            ($event:expr) => {
                wait_for_window(&window, &notify, limit).await;
                let chunk = encode(&Outgoing::chunk(task_id.clone(), vec![$event]));
                if !send_windowed(&output, chunk, &window, &notify, limit).await {
                    return;
                }
            };
        }
        macro_rules! read_local {
            () => {{
                let folder = watch.folder();
                // A subscriber of the remote is also shown the branch's totals.
                let totals = watch.include_remote;
                match work::heavy(move || git::local_status_value(&folder, totals)).await {
                    Some(Ok(local)) => strip(local),
                    Some(Err(error)) => {
                        let _ = output
                            .send(encode(&Outgoing::failure(task_id, error)))
                            .await;
                        return;
                    }
                    None => return,
                }
            }};
        }
        let mut local = read_local!();
        let branch = local.get("refName").and_then(Value::as_str);
        let cached = crate::git_remote::cached(&watch.folder(), branch);
        let mut remote = cached.clone().flatten().unwrap_or(Value::Null);
        emit!(json!({"_tag": "snapshot", "local": local, "remote": remote}));
        let interval = git::fetch_interval(&state);
        let poll_every = interval.unwrap_or(Duration::from_secs(30));
        let mut wait = poll_every;
        // Without a remembered answer the remote is read at once.
        let mut poll_now = watch.include_remote && cached.is_none();
        loop {
            let polls = watch.include_remote && (poll_now || interval.is_some());
            let update = tokio::select! {
                update = watch.changed() => match update {
                    Ok(update) => update,
                    Err(git::Ended) => return,
                },
                () = tokio::time::sleep(if poll_now { Duration::ZERO } else { wait }), if polls => {
                    poll_now = false;
                    let folder = watch.folder();
                    let fetch = interval.is_some();
                    // A failed read keeps the last answer and is tried later.
                    match work::heavy(move || git::remote_status_value(&folder, fetch, false)).await {
                        Some(Ok(read)) if read != remote => {
                            wait = poll_every;
                            Some(git::StatusUpdate::Remote(read))
                        }
                        _ => {
                            wait = wait.saturating_mul(2).min(REMOTE_IDLE_MAX.max(poll_every));
                            continue;
                        }
                    }
                }
            };
            match update {
                Some(git::StatusUpdate::Remote(read)) => {
                    if read != remote {
                        remote = read;
                        emit!(json!({"_tag": "remoteUpdated", "remote": remote}));
                    }
                }
                other => {
                    let read = match other {
                        Some(git::StatusUpdate::Local(read)) => strip(read),
                        _ => read_local!(),
                    };
                    if read != local {
                        local = read;
                        wait = poll_every;
                        emit!(json!({"_tag": "localUpdated", "local": local}));
                    }
                }
            }
        }
    });
    socket.streams.insert(
        id,
        StreamHandle {
            task,
            ack_notify,
            unacked,
            fiber_id,
            window: None,
        },
    );
}

/// `scheduledTasks.subscribe`: the list, then the list after each change.
fn spawn_scheduled_tasks_stream(
    id: RequestId,
    state: Arc<AppState>,
    output: Output,
    socket: &mut SocketContext,
    ack_window: usize,
) {
    let fiber_id = socket.next_fiber.fetch_add(1, Ordering::Relaxed);
    let ack_notify = Arc::new(Notify::new());
    let unacked = Arc::new(AtomicU64::new(0));
    let task_id = id.clone();
    let waiting = unacked.clone();
    let notify = ack_notify.clone();
    let task = tokio::spawn(async move {
        if let Some(tasks) = crate::scheduled::tasks(&state).cloned() {
            // Watched before reading, so no change falls between.
            let mut changes = tasks.changes();
            loop {
                changes.borrow_and_update();
                let tasks = tasks.clone();
                let Some(listed) = work::heavy(move || tasks.list()).await else {
                    return;
                };
                let (chunk, failed) = match listed {
                    Ok(list) => (Outgoing::chunk(task_id.clone(), vec![list]), false),
                    Err(error) => (Outgoing::failure(task_id.clone(), error.value()), true),
                };
                if !send_windowed(&output, encode(&chunk), &waiting, &notify, ack_window).await
                    || failed
                    || changes.changed().await.is_err()
                {
                    return;
                }
            }
        }
        // A server that cannot make changes runs no tasks; one that has some
        // says so instead of listing them as due.
        let stored = work::heavy(move || {
            let path = state.db_path.as_deref()?;
            Store::open(path).ok()?.has_scheduled_tasks().ok()
        })
        .await
        .flatten();
        let reply = match stored {
            Some(false) => Outgoing::chunk(task_id, vec![json!({ "tasks": [] })]),
            _ => Outgoing::failure(
                task_id,
                json!({
                    "_tag": "ScheduledTaskError",
                    "message": match stored {
                        Some(_) => "Ocean cannot run scheduled tasks yet, so the saved ones are not shown.",
                        None => "Could not list schedule tasks.",
                    },
                }),
            ),
        };
        if output.send(encode(&reply)).await {
            std::future::pending::<()>().await;
        }
    });
    socket.streams.insert(
        id,
        StreamHandle {
            task,
            ack_notify,
            unacked,
            fiber_id,
            window: None,
        },
    );
}

/// The welcome and ready events of this run. Nothing more happens to report,
/// so the stream then stays open.
fn spawn_lifecycle_stream(
    id: RequestId,
    state: Arc<AppState>,
    output: Output,
    socket: &mut SocketContext,
) {
    let fiber_id = socket.next_fiber.fetch_add(1, Ordering::Relaxed);
    let ack_notify = Arc::new(Notify::new());
    let unacked = Arc::new(AtomicU64::new(0));
    let task_id = id.clone();
    let task = tokio::spawn(async move {
        let events = work::auth(move || {
            server_config::lifecycle_events(
                &state.auth,
                &state.label,
                state.database_migration,
                state.chat.as_ref().map(|chat| chat.welcome.as_ref()),
                &state.settings,
            )
        })
        .await;
        let Some(events) = events else {
            return;
        };
        if output.send(encode(&Outgoing::chunk(task_id, events))).await {
            std::future::pending::<()>().await;
        }
    });
    socket.streams.insert(
        id,
        StreamHandle {
            task,
            ack_notify,
            unacked,
            fiber_id,
            window: None,
        },
    );
}

/// The device state and each change, without starting the device helper.
fn spawn_device_stream(
    id: RequestId,
    state: Arc<AppState>,
    output: Output,
    socket: &mut SocketContext,
    ack_window: usize,
) {
    let fiber_id = socket.next_fiber.fetch_add(1, Ordering::Relaxed);
    let ack_notify = Arc::new(Notify::new());
    let notify = ack_notify.clone();
    let unacked = Arc::new(AtomicU64::new(0));
    let waiting = unacked.clone();
    let task_id = id.clone();
    let task = tokio::spawn(async move {
        let read = work::heavy(move || device::subscribe(&state)).await;
        let Some((first, mut changes)) = read else {
            return;
        };
        let mut next = Some(first);
        while let Some(value) = next {
            let chunk = encode(&Outgoing::chunk(task_id.clone(), vec![value]));
            if !send_windowed(&output, chunk, &waiting, &notify, ack_window).await {
                return;
            }
            next = changes.recv().await.ok();
        }
    });
    socket.streams.insert(
        id,
        StreamHandle {
            task,
            ack_notify,
            unacked,
            fiber_id,
            window: None,
        },
    );
}

/// The local servers a viewer watches, scanned only while they do.
fn spawn_local_servers_stream(
    id: RequestId,
    configured: Vec<String>,
    state: Arc<AppState>,
    output: Output,
    socket: &mut SocketContext,
    ack_window: usize,
) {
    let fiber_id = socket.next_fiber.fetch_add(1, Ordering::Relaxed);
    let ack_notify = Arc::new(Notify::new());
    let notify = ack_notify.clone();
    let unacked = Arc::new(AtomicU64::new(0));
    let waiting = unacked.clone();
    let task_id = id.clone();
    let task = tokio::spawn(async move {
        let mut changes = local_servers::watch(state, configured);
        while let Some(value) = changes.recv().await {
            let chunk = encode(&Outgoing::chunk(task_id.clone(), vec![value]));
            if !send_windowed(&output, chunk, &waiting, &notify, ack_window).await {
                return;
            }
        }
    });
    socket.streams.insert(
        id,
        StreamHandle {
            task,
            ack_notify,
            unacked,
            fiber_id,
            window: None,
        },
    );
}

/// Live output of a single command row: initial tail or persisted output,
/// throttled appends while running, then one final replace frame before close.
fn spawn_command_output_stream(
    id: RequestId,
    payload: &Value,
    state: Arc<AppState>,
    output: Output,
    socket: &mut SocketContext,
    ack_window: usize,
) {
    let fiber_id = socket.next_fiber.fetch_add(1, Ordering::Relaxed);
    let ack_notify = Arc::new(Notify::new());
    let notify = ack_notify.clone();
    let unacked = Arc::new(AtomicU64::new(0));
    let waiting = unacked.clone();
    let task_id = id.clone();
    let thread_id = payload["threadId"].as_str().unwrap_or_default().to_string();
    let item_id = payload["itemId"].as_str().unwrap_or_default().to_string();
    let task = tokio::spawn(async move {
        let Some(chat) = state.chat.clone() else {
            output
                .send(encode(&Outgoing::failure(
                    task_id,
                    json!({
                        "_tag": "OrchestrationV2CommandOutputError",
                        "threadId": thread_id,
                        "message": "Failed to read command output."
                    }),
                )))
                .await;
            return;
        };
        // Subscribe before reading the row so intervening chunks and settlement are not missed.
        let subscription = chat
            .engine
            .command_outputs()
            .subscribe(&thread_id, &item_id);
        let sub_wake = subscription.wake();
        let mut commits = chat.writer.subscribe_commits();

        let Some(db_path) = state.db_path.clone() else {
            output
                .send(encode(&Outgoing::failure(
                    task_id,
                    json!({
                        "_tag": "OrchestrationV2CommandOutputError",
                        "threadId": thread_id,
                        "message": "Failed to read command output."
                    }),
                )))
                .await;
            return;
        };
        let initial = {
            let db_path = db_path.clone();
            let tid = thread_id.clone();
            let iid = item_id.clone();
            tokio::task::spawn_blocking(move || {
                let store = Store::open(&db_path)?;
                store.read_turn_item(&tid, &iid)
            })
            .await
        };
        let Ok(Ok(Some(item))) = initial else {
            output
                .send(encode(&Outgoing::failure(
                    task_id,
                    json!({
                        "_tag": "OrchestrationV2CommandOutputError",
                        "threadId": thread_id,
                        "message": "No such command."
                    }),
                )))
                .await;
            return;
        };
        if item["type"].as_str() != Some("command_execution") {
            output
                .send(encode(&Outgoing::failure(
                    task_id,
                    json!({
                        "_tag": "OrchestrationV2CommandOutputError",
                        "threadId": thread_id,
                        "message": "No such command."
                    }),
                )))
                .await;
            return;
        }
        let mut settled: Option<Value> = None;
        let mut snapshot_output: Option<String> = None;
        fn observe(
            candidate: &Value,
            settled: &mut Option<Value>,
            snapshot_output: &mut Option<String>,
        ) -> bool {
            if candidate["type"].as_str() != Some("command_execution") {
                return false;
            }
            if !crate::command_output::is_active_status(candidate["status"].as_str()) {
                *settled = Some(candidate.clone());
                true
            } else if let Some(out) = candidate["output"].as_str()
                && snapshot_output.as_deref() != Some(out)
            {
                *snapshot_output = Some(out.to_string());
                true
            } else {
                false
            }
        }
        observe(&item, &mut settled, &mut snapshot_output);

        let mut last_sent: Option<tokio::time::Instant> = None;
        let mut throttle = crate::command_output::COMMAND_OUTPUT_FRAME_INTERVAL;
        let mut pending_wake = true;
        loop {
            if !pending_wake {
                tokio::select! {
                    () = sub_wake.notified() => {}
                    recv = commits.recv() => {
                        match recv {
                            Ok(notice) => {
                                let mut changed = false;
                                for stored in &notice.events {
                                    if stored.event.event_type == "turn-item.updated"
                                        && stored.event.thread_id == thread_id
                                        && stored.event.payload["id"].as_str() == Some(item_id.as_str())
                                    {
                                        changed |= observe(
                                            &stored.event.payload,
                                            &mut settled,
                                            &mut snapshot_output,
                                        );
                                    }
                                }
                                if changed {
                                    subscription.mark_needs_replace();
                                } else {
                                    continue;
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                let db_path = db_path.clone();
                                let tid = thread_id.clone();
                                let iid = item_id.clone();
                                if let Ok(Ok(Some(latest))) = tokio::task::spawn_blocking(move || {
                                    let store = Store::open(&db_path)?;
                                    store.read_turn_item(&tid, &iid)
                                })
                                .await
                                    && observe(&latest, &mut settled, &mut snapshot_output)
                                {
                                    subscription.mark_needs_replace();
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                                output
                                    .send(encode(&Outgoing::failure(
                                        task_id,
                                        json!({
                                            "_tag": "OrchestrationV2CommandOutputError",
                                            "threadId": thread_id,
                                            "message": "Lost the thread's event stream."
                                        }),
                                    )))
                                    .await;
                                return;
                            }
                        }
                    }
                }
            }
            pending_wake = false;
            if let Some(prev) = last_sent {
                let elapsed = prev.elapsed();
                if elapsed < throttle {
                    tokio::time::sleep(throttle - elapsed).await;
                }
            }
            let (frame, next_throttle) =
                subscription.next_frame(settled.as_ref(), snapshot_output.as_deref());
            if let Some(frame) = frame {
                last_sent = Some(tokio::time::Instant::now());
                throttle = next_throttle;
                let ended = frame["running"] == false;
                let chunk = encode(&Outgoing::chunk(task_id.clone(), vec![frame]));
                if !send_windowed(&output, chunk, &waiting, &notify, ack_window).await {
                    return;
                }
                if ended {
                    output
                        .send(encode(&Outgoing::success(task_id, Value::Null)))
                        .await;
                    return;
                }
            }
        }
    });
    socket.streams.insert(
        id,
        StreamHandle {
            task,
            ack_notify,
            unacked,
            fiber_id,
            window: None,
        },
    );
}

/// The thread's predicted next prompt: its value now, then each change.
fn spawn_prompt_suggestion_stream(
    id: RequestId,
    payload: &Value,
    state: Arc<AppState>,
    output: Output,
    socket: &mut SocketContext,
    ack_window: usize,
) {
    let fiber_id = socket.next_fiber.fetch_add(1, Ordering::Relaxed);
    let ack_notify = Arc::new(Notify::new());
    let notify = ack_notify.clone();
    let unacked = Arc::new(AtomicU64::new(0));
    let waiting = unacked.clone();
    let task_id = id.clone();
    let thread_id = payload["threadId"].as_str().unwrap_or_default().to_string();
    let task = tokio::spawn(async move {
        let Some(chat) = &state.chat else {
            return;
        };
        let mut changes = chat.engine.suggestion_changes();
        let mut sent: Option<Value> = None;
        loop {
            changes.mark_unchanged();
            let value = chat.engine.prompt_suggestion(&thread_id);
            if sent.as_ref() != Some(&value) {
                sent = Some(value.clone());
                let chunk = encode(&Outgoing::chunk(task_id.clone(), vec![value]));
                if !send_windowed(&output, chunk, &waiting, &notify, ack_window).await {
                    return;
                }
            }
            if changes.changed().await.is_err() {
                return;
            }
        }
    });
    socket.streams.insert(
        id,
        StreamHandle {
            task,
            ack_notify,
            unacked,
            fiber_id,
            window: None,
        },
    );
}

/// A device or local-machine request. A device one can take as long as a tool
/// install or a boot.
fn spawn_device_request(
    id: RequestId,
    tag: String,
    payload: Value,
    state: Arc<AppState>,
    output: Output,
    socket: &mut SocketContext,
) {
    let fiber_id = socket.next_fiber.fetch_add(1, Ordering::Relaxed);
    let task_id = id.clone();
    let task = tokio::spawn(async move {
        let reply = if local_servers::is_method(&tag) {
            local_servers::answer(&state, &tag, &payload).await
        } else {
            device::answer(&state, &tag, &payload).await
        };
        let message = match reply {
            device::Reply::Success(value) => Outgoing::success(task_id, value),
            device::Reply::Failure(error) => Outgoing::failure(task_id, error),
            device::Reply::Defect(defect) => Outgoing::defect(task_id, defect),
        };
        output.send(encode(&message)).await;
    });
    socket.streams.insert(
        id,
        StreamHandle {
            task,
            ack_notify: Arc::new(Notify::new()),
            unacked: Arc::new(AtomicU64::new(0)),
            fiber_id,
            window: None,
        },
    );
}

/// A preview request while the browser helper runs, or one that starts it. A
/// first one can download the browser.
fn spawn_browser_request(
    id: RequestId,
    tag: String,
    payload: Value,
    output: Output,
    socket: &mut SocketContext,
) {
    let fiber_id = socket.next_fiber.fetch_add(1, Ordering::Relaxed);
    let task_id = id.clone();
    let task = tokio::spawn(async move {
        let message = match browser::answer(&tag, &payload).await {
            browser::Reply::Success(value) => Outgoing::success(task_id, value),
            browser::Reply::Failure(error) => Outgoing::failure(task_id, error),
            browser::Reply::Defect(defect) => Outgoing::defect(task_id, defect),
        };
        output.send(encode(&message)).await;
    });
    socket.streams.insert(
        id,
        StreamHandle {
            task,
            ack_notify: Arc::new(Notify::new()),
            unacked: Arc::new(AtomicU64::new(0)),
            fiber_id,
            window: None,
        },
    );
}

/// What signing in changes: the providers, and the chats running on them.
type SignInServices = (
    Option<Arc<crate::provider_registry::ProviderRegistry>>,
    Option<Arc<crate::orchestrator::engine::Engine>>,
);

fn spawn_sign_in_request(
    id: RequestId,
    tag: String,
    session_id: String,
    payload: Value,
    (registry, engine): SignInServices,
    output: Output,
    socket: &mut SocketContext,
) {
    let fiber_id = socket.next_fiber.fetch_add(1, Ordering::Relaxed);
    let task_id = id.clone();
    let task = tokio::spawn(async move {
        let message =
            match provider_auth::answer(registry, engine, &tag, &session_id, &payload).await {
                Some(Ok(value)) => Outgoing::success(task_id, value),
                Some(Err(error)) => Outgoing::failure(task_id, error),
                None => Outgoing::defect(task_id, json!("Invalid request payload.")),
            };
        output.send(encode(&message)).await;
    });
    socket.streams.insert(
        id,
        StreamHandle {
            task,
            ack_notify: Arc::new(Notify::new()),
            unacked: Arc::new(AtomicU64::new(0)),
            fiber_id,
            window: None,
        },
    );
}

/// An instance's sign-in as this client may see it, again at each change.
fn spawn_sign_in_stream(
    id: RequestId,
    mut watch: provider_auth::Watch,
    output: Output,
    socket: &mut SocketContext,
    ack_window: usize,
) {
    let fiber_id = socket.next_fiber.fetch_add(1, Ordering::Relaxed);
    let ack_notify = Arc::new(Notify::new());
    let unacked = Arc::new(AtomicU64::new(0));
    let notify = ack_notify.clone();
    let window = unacked.clone();
    let task_id = id.clone();
    let task = tokio::spawn(async move {
        let limit = if ack_window > 1 { 8 } else { 1 };
        loop {
            wait_for_window(&window, &notify, limit).await;
            let state = match watch.next().await {
                Ok(state) => state,
                Err(error) => {
                    let reply = Outgoing::failure(task_id, error);
                    let _ = output.send(encode(&reply)).await;
                    return;
                }
            };
            let chunk = encode(&Outgoing::chunk(task_id.clone(), vec![state]));
            if !send_windowed(&output, chunk, &window, &notify, limit).await {
                return;
            }
        }
    });
    socket.streams.insert(
        id,
        StreamHandle {
            task,
            ack_notify,
            unacked,
            fiber_id,
            window: None,
        },
    );
}

/// What a stream that only sends states reads them from.
trait StateWatch: Send + 'static {
    fn next(&mut self) -> impl std::future::Future<Output = Result<Value, Value>> + Send;
}

impl StateWatch for provider_install::Watch {
    fn next(&mut self) -> impl std::future::Future<Output = Result<Value, Value>> + Send {
        provider_install::Watch::next(self)
    }
}

impl StateWatch for telemetry::Watch {
    fn next(&mut self) -> impl std::future::Future<Output = Result<Value, Value>> + Send {
        telemetry::Watch::next(self)
    }
}

impl StateWatch for crate::database_storage::Watch {
    fn next(&mut self) -> impl std::future::Future<Output = Result<Value, Value>> + Send {
        crate::database_storage::Watch::next(self)
    }
}

/// Project clones and cleanup reports: the value now, then each new one.
impl StateWatch for tokio::sync::watch::Receiver<Value> {
    async fn next(&mut self) -> Result<Value, Value> {
        if self.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
        Ok(self.borrow_and_update().clone())
    }
}

/// A Diagnostics request; it asks the resource monitor or reads files.
fn spawn_telemetry_request(
    id: RequestId,
    tag: String,
    payload: Value,
    logs: Option<std::path::PathBuf>,
    output: Output,
    socket: &mut SocketContext,
) {
    let fiber_id = socket.next_fiber.fetch_add(1, Ordering::Relaxed);
    let task_id = id.clone();
    let task = tokio::spawn(async move {
        let message = match telemetry::answer(&tag, &payload, logs).await {
            Some(value) => Outgoing::success(task_id, value),
            None => Outgoing::defect(task_id, json!("Invalid request payload.")),
        };
        output.send(encode(&message)).await;
    });
    socket.streams.insert(
        id,
        StreamHandle {
            task,
            ack_notify: Arc::new(Notify::new()),
            unacked: Arc::new(AtomicU64::new(0)),
            fiber_id,
            window: None,
        },
    );
}

/// A Usage page request; it reads history files or fetches prices.
fn spawn_usage_request(
    id: RequestId,
    summary: bool,
    payload: Value,
    usage: Arc<crate::usage::UsageService>,
    output: Output,
    socket: &mut SocketContext,
) {
    let fiber_id = socket.next_fiber.fetch_add(1, Ordering::Relaxed);
    let task_id = id.clone();
    let task = tokio::spawn(async move {
        // The read carries on when the caller leaves, and warms the cache.
        let answer = tokio::task::spawn_blocking(move || {
            if summary {
                usage.read_summary(&payload).map_err(|failure| {
                    json!({"_tag": "UsageReadError", "reason": failure.reason, "detail": failure.detail})
                })
            } else {
                Ok(usage.refresh_rates())
            }
        })
        .await;
        let message = match answer {
            Ok(Ok(value)) => Outgoing::success(task_id, value),
            Ok(Err(error)) => Outgoing::failure(task_id, error),
            Err(_) => Outgoing::defect(task_id, json!("Usage could not be read.")),
        };
        output.send(encode(&message)).await;
    });
    socket.streams.insert(
        id,
        StreamHandle {
            task,
            ack_notify: Arc::new(Notify::new()),
            unacked: Arc::new(AtomicU64::new(0)),
            fiber_id,
            window: None,
        },
    );
}

/// An installation or the server's processes, again at each change.
fn spawn_watch_stream(
    id: RequestId,
    mut watch: impl StateWatch,
    output: Output,
    socket: &mut SocketContext,
    ack_window: usize,
) {
    let fiber_id = socket.next_fiber.fetch_add(1, Ordering::Relaxed);
    let ack_notify = Arc::new(Notify::new());
    let unacked = Arc::new(AtomicU64::new(0));
    let notify = ack_notify.clone();
    let window = unacked.clone();
    let task_id = id.clone();
    let task = tokio::spawn(async move {
        let limit = if ack_window > 1 { 8 } else { 1 };
        loop {
            wait_for_window(&window, &notify, limit).await;
            let state = match watch.next().await {
                Ok(state) => state,
                Err(error) => {
                    let reply = Outgoing::failure(task_id, error);
                    let _ = output.send(encode(&reply)).await;
                    return;
                }
            };
            let chunk = encode(&Outgoing::chunk(task_id.clone(), vec![state]));
            if !send_windowed(&output, chunk, &window, &notify, limit).await {
                return;
            }
        }
    });
    socket.streams.insert(
        id,
        StreamHandle {
            task,
            ack_notify,
            unacked,
            fiber_id,
            window: None,
        },
    );
}

/// `server.updateSettings`. The engine has the change before the reply.
fn update_settings(
    state: &AppState,
    payload: &Value,
    client: SettingsClient,
) -> Result<Value, Value> {
    let state_dir = state.settings.state_dir().unwrap_or_default();
    let path = state_dir
        .join("settings.json")
        .to_string_lossy()
        .into_owned();
    let failed = |operation: &str, cause: Option<String>| {
        let mut error = json!({
            "_tag": "ServerSettingsError",
            "settingsPath": path,
            "operation": operation,
        });
        if let Some(cause) = cause {
            error["cause"] = json!(cause);
        }
        error
    };
    let empty = Map::new();
    let patch = payload["patch"].as_object().unwrap_or(&empty);
    let mutation = payload.get("providerInstanceMutation");
    let saved = match state.settings.apply_patch(patch, mutation) {
        Ok(Ok(saved)) => saved,
        Ok(Err(PatchError::Refused(operation))) => {
            let mut error = failed(operation, None);
            if let Some(mutation) = mutation {
                error["providerInstanceId"] = mutation["instanceId"].clone();
            }
            return Err(error);
        }
        Ok(Err(PatchError::Invalid(operation, why))) => {
            let mut error = failed(operation, None);
            error["cause"] = json!({"name": "Error", "message": why});
            return Err(error);
        }
        Err(error) => {
            eprintln!("saving settings failed: {error}");
            return Err(failed("write-file", None));
        }
    };
    if let Some(chat) = &state.chat {
        let settings = state.settings.snapshot().settings;
        tokio::runtime::Handle::current().block_on(chat.apply_settings(&state_dir, &settings));
    }
    Ok(SettingsStore::full_of(&saved, client))
}

/// A preview subscription. It is taken before anything else can change a tab.
fn spawn_preview_stream(
    id: RequestId,
    tag: &str,
    payload: &Value,
    output: Output,
    socket: &mut SocketContext,
    ack_window: usize,
) {
    let fiber_id = socket.next_fiber.fetch_add(1, Ordering::Relaxed);
    let ack_notify = Arc::new(Notify::new());
    let notify = ack_notify.clone();
    let unacked = Arc::new(AtomicU64::new(0));
    let waiting = unacked.clone();
    let task_id = id.clone();
    let subscription = preview::subscribe(tag, payload);
    let task = tokio::spawn(async move {
        match subscription {
            Ok(preview::Subscription::Events(mut events)) => {
                while let Ok(event) = events.recv().await {
                    let chunk = encode(&Outgoing::chunk(task_id.clone(), vec![event]));
                    if !send_windowed(&output, chunk, &waiting, &notify, ack_window).await {
                        break;
                    }
                }
            }
            Ok(preview::Subscription::Theme(_viewed)) => {
                let chunk = encode(&Outgoing::chunk(task_id, vec![Value::Bool(true)]));
                if output.send(chunk).await {
                    std::future::pending::<()>().await;
                }
            }
            Err(_) => {
                let reason = json!("Invalid request payload.");
                output
                    .send(encode(&Outgoing::defect(task_id, reason)))
                    .await;
            }
        }
    });
    socket.streams.insert(
        id,
        StreamHandle {
            task,
            ack_notify,
            unacked,
            fiber_id,
            window: None,
        },
    );
}

/// Saves or removes a keyboard shortcut.
fn change_keybindings(state: &AppState, tag: &str, payload: &Value) -> Result<Value, Value> {
    let path = state.settings.keybindings().1;
    let failed = |refused: keybindings::Refused| {
        let mut error = json!({
            "_tag": "KeybindingsConfigParseError",
            "configPath": path,
            "detail": refused.detail,
        });
        if let Some(message) = refused.schema {
            error["cause"] = json!({"name": "SchemaError", "message": message});
        }
        error
    };
    // The request was checked before this was reached.
    let Some((rule, replace)) = keybindings::input(tag, payload) else {
        return Err(failed(keybindings::Refused::unreadable()));
    };
    let changed = state
        .settings
        .change_keybindings(|file| {
            if tag == "server.upsertKeybinding" {
                keybindings::upsert(file, rule, replace)
            } else {
                keybindings::remove(file, &rule)
            }
        })
        .map_err(failed)?;
    let compact = payload["overridesOnly"] == true
        && keybindings::holds_defaults(payload.get("keybindingsDefaultsDigest"));
    let (bindings, compacted) = changed.bindings(compact);
    let mut result = json!({"keybindings": bindings, "issues": changed.issues});
    if compacted {
        result["overridesOnly"] = json!(true);
    }
    Ok(result)
}

/// Puts each provider's last status into a config, keeping the instances only
/// threads know of.
fn with_providers(state: &AppState, mut config: Value) -> Value {
    let Some(registry) = &state.providers else {
        return config;
    };
    let mut providers = registry.list();
    for listed in config["providers"].as_array().into_iter().flatten() {
        let checked = matches!(
            listed["driver"].as_str(),
            Some("codex" | "claudeAgent" | "opencode")
        );
        if !checked
            && !providers
                .iter()
                .any(|known| known["instanceId"] == listed["instanceId"])
        {
            providers.push(listed.clone());
        }
    }
    config["providers"] = Value::Array(providers);
    config
}

/// Providers as a config subscriber that asked for `payload` is sent them.
fn pushed_providers(
    registry: &crate::provider_registry::ProviderRegistry,
    payload: &Value,
    providers: Vec<Value>,
) -> Vec<Value> {
    let providers = if payload["usageLimitsCommand"] == true {
        crate::provider_rpc::with_usage_limits_commands(providers)
    } else {
        providers
    };
    if payload["workspaceSnapshotsOnDemand"] != true {
        return providers;
    }
    let catalogs = if payload["providerCatalogsOnDemand"] == true {
        registry
            .instance_ids()
            .into_iter()
            .filter(|id| registry.scans_folders(id))
            .collect()
    } else {
        std::collections::HashSet::new()
    };
    let digests = payload["providerCatalogDigests"] == true;
    crate::provider_folders::stripped(providers, &catalogs, digests)
}

/// The reply to a request that answers once. Runs on a blocking worker.
fn answer(
    state: &Arc<AppState>,
    tag: &str,
    payload: &Value,
    client: SettingsClient,
) -> Result<Value, Value> {
    match tag {
        // Node answers every client the same here, whatever it asks to leave out.
        "server.getConfig" => Ok(with_providers(
            state,
            build_config_object(
                &state.auth,
                &state.settings,
                &state.label,
                state.database_migration,
                &state.provider_hints,
                &json!({}),
                client,
            )
            .0,
        )),
        "server.getSettings" => Ok(state.settings.full_settings(client)),
        "server.discoverSourceControl" => Ok(source_control_discovery::discover(state)),
        "server.updateSettings" => update_settings(state, payload, client),
        "server.upsertKeybinding" | "server.removeKeybinding" => {
            change_keybindings(state, tag, payload)
        }
        crate::triage::METHOD => crate::triage::answer(),
        tag if crate::scheduled::rpc::is_method(tag) => {
            crate::scheduled::rpc::answer(state, tag, payload)
        }
        "orchestration.dispatchCommand" if let Some(chat) = &state.chat => {
            let result = chat.dispatch_command(payload);
            // A retried run waits for its checkout, which only this makes.
            if result.is_ok()
                && payload["type"] == "prepared-run.retry"
                && let Some(preparation) = chat.retry_preparation(payload)
            {
                launch_worktree::schedule(
                    state.clone(),
                    tokio::runtime::Handle::current(),
                    preparation,
                );
            }
            result
        }
        "orchestration.launchThread"
            if project_clones::blocks(payload["projectId"].as_str().unwrap_or_default()) =>
        {
            Err(json!({
                "_tag": "OrchestrationV2ThreadLaunchError",
                "commandId": payload["commandId"],
                "projectId": payload["projectId"],
                "message": "Failed to launch thread",
            }))
        }
        "orchestration.launchThread" if let Some(chat) = &state.chat => {
            let mut launched = chat.launch_thread(&state.settings, payload)?;
            if let Some(preparation) = launched.preparation.take() {
                launch_worktree::schedule(
                    state.clone(),
                    tokio::runtime::Handle::current(),
                    preparation,
                );
            }
            let projection =
                handle_get_thread_projection(state, &json!({"threadId": launched.thread_id}))?;
            let mut result = json!({
                "threadId": launched.thread_id,
                "projection": projection,
                "resumed": launched.resumed,
            });
            if let Some(sequence) = launched.sequence {
                result["sequence"] = json!(sequence);
            }
            Ok(result)
        }
        "projects.mutate" if let Some(chat) = &state.chat => {
            let mutated = chat.mutate_project(&state.settings, payload);
            if mutated.is_ok() && payload["type"] == "project.delete" {
                project_clones::discard(payload["projectId"].as_str().unwrap_or_default());
            }
            mutated
        }
        "filesystem.browse" => host_files::browse(payload),
        "filesystem.getMetadata" => {
            let state_dir = state.settings.state_dir().unwrap_or_default();
            Ok(host_files::metadata(&state_dir, payload))
        }
        "attachments.createUploadUrl" => {
            let state_dir = state.settings.state_dir().unwrap_or_default();
            attachment_writes::create_upload_url(&state_dir, payload)
        }
        "attachments.delete" => {
            let state_dir = state.settings.state_dir().unwrap_or_default();
            Ok(attachment_writes::delete_pending(&state_dir, payload))
        }
        "assets.persistChatAttachments" => {
            let state_dir = state.settings.state_dir().unwrap_or_default();
            attachment_writes::persist(&state_dir, payload)
        }
        "worktreeSetup.cancel" => Ok(json!({
            "cancelled": worktree_setup::cancel(payload["threadId"].as_str().unwrap_or_default())
        })),
        "server.probe" => Ok(json!({"serverTime": time::now_iso_utc()})),
        "tools.list" => crate::mcp::tool_list::answer(state, payload),
        "guestShare.create" => crate::guest::create(state),
        "orchestration.getArchivedShellSnapshot" => handle_get_archived_shell_snapshot(state),
        "orchestration.getThreadFamily" => handle_get_thread_family(state, payload),
        "orchestration.getThreadProjection" => handle_get_thread_projection(state, payload),
        "orchestration.getTurnItem" => handle_get_turn_item(state, payload),
        tag if thread_reads::is_method(tag) => {
            thread_reads::answer(state.db_path.as_deref(), tag, payload)
        }
        "orchestration.forceStopThread" if let Some(chat) = &state.chat => {
            tokio::runtime::Handle::current().block_on(chat.engine.force_stop_thread(payload))
        }
        "orchestration.getWorkflowScript" => workflow_script::read(payload),
        "orchestration.stopWorkflow" if let Some(chat) = &state.chat => {
            tokio::runtime::Handle::current()
                .block_on(chat.engine.stop_workflow(payload))
                .map(|()| Value::Null)
        }
        // Only Antigravity's own records hold this, which are not read yet.
        "orchestration.getNativeChildWork" => Ok(json!({ "children": [] })),
        "orchestration.getOlderSettledThreads" => handle_get_older_settled_threads(state, payload),
        "orchestration.searchThreads" => handle_search_threads(state, payload),
        "orchestration.searchThread" | "orchestration.searchThreadStream" => {
            handle_search_thread(state, payload)
        }
        "assets.createUrl" => handle_assets_create_url(state, payload),
        tag if project_files::is_method(tag) => project_files::answer(state, tag, payload),
        tag if secret_requests::is_method(tag) => secret_requests::answer(state, tag, payload),
        tag if editors::is_method(tag) => editors::answer(payload),
        tag if workspace_rpc::is_method(tag) => workspace_rpc::answer(state, tag, payload),
        tag if managed_folders::is_method(tag) => managed_folders::answer(state, tag, payload),
        tag if thread_workspace::is_method(tag) => thread_workspace::answer(state, tag, payload),
        tag if project_clones::is_method(tag) => project_clones::answer(state, tag, payload),
        tag if diff_rpc::is_method(tag) => diff_rpc::answer(state, tag, payload),
        tag if review_rpc::is_method(tag) => review_rpc::answer(state, tag, payload),
        other => {
            state.unimplemented.record_once(other);
            Err(typed_error_for_method(other, payload))
        }
    }
}

async fn check_otlp_endpoint(state: &AppState, payload: &Value) -> Result<Value, Value> {
    let Some(signal) = payload["signal"].as_str() else {
        return Err(json!("Invalid request payload."));
    };
    let (saved_key, body) = match signal {
        "traces" => ("otlpTracesUrl", json!({ "resourceSpans": [] })),
        "metrics" => ("otlpMetricsUrl", json!({ "resourceMetrics": [] })),
        "logs" => ("otlpLogsUrl", json!({ "resourceLogs": [] })),
        _ => return Err(json!("Invalid request payload.")),
    };
    let Some(url) = payload["url"].as_str().map(str::trim).filter(|url| {
        let lower = url.to_ascii_lowercase();
        (lower.starts_with("http://") && url.len() > "http://".len())
            || (lower.starts_with("https://") && url.len() > "https://".len())
    }) else {
        return Err(json!("Invalid request payload."));
    };
    let saved = state.settings.snapshot().settings["observability"][saved_key]
        .as_str()
        .map(str::to_string);
    let target = match saved.as_deref() {
        Some(saved) if !saved.is_empty() && crate::settings::redact_url(saved) == url => saved,
        _ => url,
    };
    let Ok(parsed) = reqwest::Url::parse(target) else {
        return Ok(json!({ "_tag": "Unreachable", "timedOut": false }));
    };
    let Ok(client) = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()
    else {
        return Ok(json!({ "_tag": "Unreachable", "timedOut": false }));
    };
    let started = std::time::Instant::now();
    // Drop the response after reading its status so open bodies cannot hang.
    match client.post(parsed).json(&body).send().await {
        Ok(response) => {
            let status = response.status().as_u16();
            if (200..300).contains(&status) {
                let latency_ms = started.elapsed().as_millis() as u64;
                Ok(json!({ "_tag": "Accepted", "latencyMs": latency_ms }))
            } else {
                Ok(json!({ "_tag": "Rejected", "status": status }))
            }
        }
        Err(err) => Ok(json!({ "_tag": "Unreachable", "timedOut": err.is_timeout() })),
    }
}

fn spawn_request(
    id: RequestId,
    tag: String,
    payload: Value,
    state: Arc<AppState>,
    output: Output,
    socket: &mut SocketContext,
) {
    let client = socket.client;
    let fiber_id = socket.next_fiber.fetch_add(1, Ordering::Relaxed);
    let task_id = id.clone();
    let task = tokio::spawn(async move {
        if tag.starts_with("mcpApps.")
            && let Some(chat) = &state.chat
        {
            let reply = match chat.engine.mcp_app_request(&tag, &payload).await {
                Some(Ok(value)) => Outgoing::success(task_id, value),
                Some(Err(error)) => Outgoing::failure(task_id, error),
                None => Outgoing::defect(task_id, json!("Invalid request payload.")),
            };
            output.send(encode(&reply)).await;
            return;
        }
        if tag == "server.checkOtlpEndpoint" {
            let reply = match check_otlp_endpoint(&state, &payload).await {
                Ok(value) => Outgoing::success(task_id, value),
                Err(reason) => Outgoing::defect(task_id, reason),
            };
            output.send(encode(&reply)).await;
            return;
        }
        if provider_rpc::handles(&tag) {
            let reply = match provider_rpc::answer(state, &tag, payload).await {
                provider_rpc::Reply::Done(Ok(value)) => Outgoing::success(task_id, value),
                provider_rpc::Reply::Done(Err(error)) => Outgoing::failure(task_id, error),
                provider_rpc::Reply::Invalid => {
                    Outgoing::defect(task_id, json!("Invalid request payload."))
                }
            };
            output.send(encode(&reply)).await;
            return;
        }
        if source_rpc::handles(&tag) {
            let reply = match source_rpc::answer(state, tag, payload).await {
                source_rpc::Reply::Done(Ok(value)) => Outgoing::success(task_id, value),
                source_rpc::Reply::Done(Err(error)) => Outgoing::failure(task_id, error),
                source_rpc::Reply::Invalid => {
                    Outgoing::defect(task_id, json!("Invalid request payload."))
                }
            };
            output.send(encode(&reply)).await;
            return;
        }
        if tag == "server.updateServer" || tag == "server.commitDesktopUpdate" {
            let reply = if !desktop_update::accepts(&tag, &payload) {
                Outgoing::defect(task_id, json!("Invalid request payload."))
            } else if tag == "server.commitDesktopUpdate" {
                Outgoing::failure(task_id, desktop_update::commit(&payload).await)
            } else {
                // Giving the request up cancels it in the app.
                match desktop_update::update(&payload, state.database_migration, |_| {}).await {
                    Ok(result) => Outgoing::success(task_id, result),
                    Err(error) => Outgoing::failure(task_id, error),
                }
            };
            output.send(encode(&reply)).await;
            return;
        }
        let Some(_slot) = output.build_slot().await else {
            return;
        };
        let request_id = task_id.clone();
        let encoded = work::heavy(move || {
            if tag == "server.runStorageCleanup" {
                let report = crate::storage_cleanup::run_now(&state);
                return vec![encode(&Outgoing::success(request_id, report))];
            }
            if preview::is_method(&tag) {
                let reply = match preview::answer(&tag, &payload) {
                    Ok(value) => Outgoing::success(request_id, value),
                    Err(preview::Refusal::Failed(error)) => Outgoing::failure(request_id, error),
                    Err(preview::Refusal::Invalid) => {
                        Outgoing::defect(request_id, json!("Invalid request payload."))
                    }
                };
                return vec![encode(&reply)];
            }
            if git::is_git_method(&tag) {
                let reply = match git::answer(&state, &tag, &payload) {
                    Ok(value) => Outgoing::success(request_id, value),
                    Err(GitRefusal::Failed(error)) => Outgoing::failure(request_id, error),
                    Err(GitRefusal::Invalid(reason)) => Outgoing::defect(request_id, json!(reason)),
                };
                return vec![encode(&reply)];
            }
            // A request the contract refuses is a defect in Node, not a typed error.
            if tag == "assets.createUrl"
                && payload
                    .get("resource")
                    .and_then(asset_links::decode)
                    .is_none()
            {
                let reason = json!("Invalid request payload.");
                return vec![encode(&Outgoing::defect(request_id, reason))];
            }
            if tag == "tools.list" && crate::mcp::tool_list::invalid(&payload) {
                let reason = json!("Invalid request payload.");
                return vec![encode(&Outgoing::defect(request_id, reason))];
            }
            if diff_rpc::is_method(&tag) && diff_rpc::invalid(&payload) {
                let reason = json!("Invalid request payload.");
                return vec![encode(&Outgoing::defect(request_id, reason))];
            }
            if review_rpc::is_method(&tag) && !review_rpc::accepts(&tag, &payload) {
                let reason = json!("Invalid request payload.");
                return vec![encode(&Outgoing::defect(request_id, reason))];
            }
            if matches!(tag.as_str(), "filesystem.browse" | "filesystem.getMetadata")
                && !host_files::accepts(&tag, &payload)
            {
                let reason = json!("Invalid request payload.");
                return vec![encode(&Outgoing::defect(request_id, reason))];
            }
            if matches!(
                tag.as_str(),
                "attachments.createUploadUrl"
                    | "attachments.delete"
                    | "assets.persistChatAttachments"
            ) && !attachment_writes::accepts(&tag, &payload)
            {
                let reason = json!("Invalid request payload.");
                return vec![encode(&Outgoing::defect(request_id, reason))];
            }
            if matches!(
                tag.as_str(),
                "orchestration.dispatchCommand" | "orchestration.launchThread" | "projects.mutate"
            ) && !chat::accepts(&tag, &payload)
            {
                let reason = json!("Invalid request payload.");
                return vec![encode(&Outgoing::defect(request_id, reason))];
            }
            if tag == "server.updateSettings" && !settings_write::accepts(&payload["patch"]) {
                let reason = json!("Invalid request payload.");
                return vec![encode(&Outgoing::defect(request_id, reason))];
            }
            if matches!(
                tag.as_str(),
                "server.upsertKeybinding" | "server.removeKeybinding"
            ) && keybindings::input(&tag, &payload).is_none()
            {
                let reason = json!("Invalid request payload.");
                return vec![encode(&Outgoing::defect(request_id, reason))];
            }
            if (crate::scheduled::rpc::is_method(&tag)
                && !crate::scheduled::rpc::accepts(&tag, &payload))
                || (tag == crate::triage::METHOD && !crate::triage::accepts(&payload))
            {
                let reason = json!("Invalid request payload.");
                return vec![encode(&Outgoing::defect(request_id, reason))];
            }
            if (project_files::is_method(&tag) && !project_files::accepts(&tag, &payload))
                || (managed_folders::is_method(&tag) && !managed_folders::accepts(&tag, &payload))
                || (editors::is_method(&tag) && !editors::accepts(&payload))
                || (thread_workspace::is_method(&tag) && !thread_workspace::accepts(&tag, &payload))
                || (workspace_rpc::is_method(&tag) && !workspace_rpc::accepts(&tag, &payload))
            {
                let reason = json!("Invalid request payload.");
                return vec![encode(&Outgoing::defect(request_id, reason))];
            }
            let result = answer(&state, &tag, &payload, client);
            match result {
                Ok(value) if tag == "orchestration.searchThreadStream" => vec![
                    encode(&Outgoing::chunk(request_id.clone(), vec![value])),
                    encode(&Outgoing::success(request_id, Value::Null)),
                ],
                Ok(value) => vec![encode(&Outgoing::success(request_id, value))],
                Err(error) => vec![encode(&Outgoing::failure(request_id, error))],
            }
        })
        .await;
        let encoded = encoded.unwrap_or_else(|| {
            vec![encode(&Outgoing::failure(
                task_id,
                json!({"_tag": "EnvironmentInternalError", "message": "The request failed."}),
            ))]
        });
        for message in encoded {
            if !output.send(message).await {
                return;
            }
        }
    });
    socket.streams.insert(
        id,
        StreamHandle {
            task,
            ack_notify: Arc::new(Notify::new()),
            unacked: Arc::new(AtomicU64::new(0)),
            fiber_id,
            window: None,
        },
    );
}

/// Waits for a provider's status to change; for ever without a registry.
async fn providers_changed(changes: &mut Option<tokio::sync::broadcast::Receiver<()>>) {
    // Changes that were missed are covered by the list read next.
    if let Some(changes) = changes
        && !matches!(changes.recv().await, Err(RecvError::Closed))
    {
        return;
    }
    std::future::pending().await
}

fn spawn_server_config_stream(
    id: RequestId,
    payload: Value,
    state: Arc<AppState>,
    output: Output,
    streams: &mut HashMap<RequestId, StreamHandle>,
    next_fiber: &AtomicU64,
    client: SettingsClient,
) {
    let fiber_id = next_fiber.fetch_add(1, Ordering::Relaxed);
    let ack_notify = Arc::new(Notify::new());
    let ack_notify_task = ack_notify.clone();
    let unacked = Arc::new(AtomicU64::new(0));
    let unacked_task = unacked.clone();
    let task_id = id.clone();

    let task = tokio::spawn(async move {
        // Subscribe before reading the initial snapshot so concurrent file edits are not missed.
        let mut config_rx = state.settings.subscribe_changes();
        let omit_keybindings = payload
            .get("omitKeybindings")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let compact_keybindings = payload["keybindingsOverridesOnly"] == true
            && keybindings::holds_defaults(payload.get("keybindingsDefaultsDigest"));
        // Watched before the snapshot, so no change falls between the two.
        let mut provider_rx = state
            .providers
            .as_ref()
            .map(|registry| registry.subscribe());
        // Folder scans reach on-demand clients only in the reply that asked.
        let mut sent = state
            .providers
            .as_ref()
            .map(|registry| pushed_providers(registry, &payload, registry.list()));
        let Some(initial) = config_snapshot_chunk(&state, &payload, &task_id, client).await else {
            return;
        };
        if !send_windowed(&output, initial, &unacked_task, &ack_notify_task, 8).await {
            return;
        }
        // Provider rows that change together are sent once, as Node debounces.
        let mut rows_due = None;
        loop {
            let change = tokio::select! {
                change = config_rx.recv() => change,
                () = providers_changed(&mut provider_rx) => {
                    let quiet = std::time::Duration::from_millis(200);
                    rows_due = Some(tokio::time::Instant::now() + quiet);
                    continue;
                }
                () = tokio::time::sleep_until(
                    rows_due.unwrap_or_else(tokio::time::Instant::now),
                ), if rows_due.is_some() => {
                    rows_due = None;
                    let Some(registry) = &state.providers else {
                        continue;
                    };
                    let providers = pushed_providers(registry, &payload, registry.list());
                    if sent.as_ref() == Some(&providers) {
                        continue;
                    }
                    sent = Some(providers.clone());
                    let update = json!({
                        "version": 1,
                        "type": "providerStatuses",
                        "payload": { "providers": providers },
                    });
                    let update = encode(&Outgoing::chunk(task_id.clone(), vec![update]));
                    if !send_windowed(&output, update, &unacked_task, &ack_notify_task, 8).await {
                        return;
                    }
                    continue;
                }
            };
            let update = match change {
                Ok(ConfigFileChange::SettingsUpdated) => json!({
                    "version": 1,
                    "type": "settingsUpdated",
                    "payload": {
                        "settings": state.settings.full_settings(client)
                    }
                }),
                Ok(ConfigFileChange::KeybindingsUpdated) => {
                    if omit_keybindings {
                        continue;
                    }
                    let (bound, _path) = state.settings.keybindings();
                    let (bindings, compacted) = bound.bindings(compact_keybindings);
                    let mut payload = json!({"keybindings": bindings, "issues": bound.issues});
                    if compacted {
                        payload["overridesOnly"] = json!(true);
                    }
                    json!({"version": 1, "type": "keybindingsUpdated", "payload": payload})
                }
                // Changes were dropped: start again from what is true now.
                Err(RecvError::Lagged(_)) => {
                    config_rx = config_rx.resubscribe();
                    let Some(snapshot) =
                        config_snapshot_chunk(&state, &payload, &task_id, client).await
                    else {
                        return;
                    };
                    if !send_windowed(&output, snapshot, &unacked_task, &ack_notify_task, 8).await {
                        return;
                    }
                    continue;
                }
                Err(RecvError::Closed) => return,
            };
            let update = encode(&Outgoing::chunk(task_id.clone(), vec![update]));
            if !send_windowed(&output, update, &unacked_task, &ack_notify_task, 8).await {
                return;
            }
        }
    });

    streams.insert(
        id,
        StreamHandle {
            task,
            ack_notify,
            unacked,
            fiber_id,
            window: None,
        },
    );
}

fn spawn_auth_access_stream(
    id: RequestId,
    current_session_id: String,
    state: Arc<AppState>,
    output: Output,
    streams: &mut HashMap<RequestId, StreamHandle>,
    next_fiber: &AtomicU64,
    ack_window: usize,
) {
    let fiber_id = next_fiber.fetch_add(1, Ordering::Relaxed);
    let ack_notify = Arc::new(Notify::new());
    let ack_notify_task = ack_notify.clone();
    let unacked = Arc::new(AtomicU64::new(0));
    let unacked_task = unacked.clone();
    let task_id = id.clone();

    let task = tokio::spawn(async move {
        // Subscribe before reading the initial snapshot so concurrent auth writes are not missed.
        let mut rx = state.auth.subscribe_changes();
        let mut revision: u64 = 1;
        let limit = if ack_window > 1 { 8 } else { 1 };
        let Some(initial) =
            auth_snapshot_chunk(&state, &current_session_id, &task_id, revision, &output).await
        else {
            return;
        };
        if !send_windowed(&output, initial, &unacked_task, &ack_notify_task, limit).await {
            return;
        }
        loop {
            let change = rx.recv().await;
            revision += 1;
            let change = match change {
                Ok(change) => change,
                // Changes were dropped: start again from what is true now.
                Err(RecvError::Lagged(_)) => {
                    rx = rx.resubscribe();
                    let Some(snapshot) = auth_snapshot_chunk(
                        &state,
                        &current_session_id,
                        &task_id,
                        revision,
                        &output,
                    )
                    .await
                    else {
                        return;
                    };
                    if !send_windowed(&output, snapshot, &unacked_task, &ack_notify_task, limit)
                        .await
                    {
                        return;
                    }
                    continue;
                }
                Err(RecvError::Closed) => return,
            };
            let event = match change {
                AuthChange::PairingLinkUpserted(link) => json!({
                    "version": 1,
                    "revision": revision,
                    "type": "pairingLinkUpserted",
                    "payload": link
                }),
                AuthChange::PairingLinkRemoved(link_id) => json!({
                    "version": 1,
                    "revision": revision,
                    "type": "pairingLinkRemoved",
                    "payload": { "id": link_id }
                }),
                AuthChange::ClientUpserted(mut client) => {
                    let is_current = client
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .is_some_and(|sid| sid == current_session_id);
                    if let Some(obj) = client.as_object_mut() {
                        obj.insert("current".to_string(), json!(is_current));
                    }
                    json!({
                        "version": 1,
                        "revision": revision,
                        "type": "clientUpserted",
                        "payload": client
                    })
                }
                AuthChange::ClientRemoved(session_id) => json!({
                    "version": 1,
                    "revision": revision,
                    "type": "clientRemoved",
                    "payload": { "sessionId": session_id }
                }),
                AuthChange::ConnectDevicesChanged => {
                    let Some(snapshot) = auth_snapshot_chunk(
                        &state,
                        &current_session_id,
                        &task_id,
                        revision,
                        &output,
                    )
                    .await
                    else {
                        return;
                    };
                    if !send_windowed(&output, snapshot, &unacked_task, &ack_notify_task, limit)
                        .await
                    {
                        return;
                    }
                    continue;
                }
            };
            let event = encode(&Outgoing::chunk(task_id.clone(), vec![event]));
            if !send_windowed(&output, event, &unacked_task, &ack_notify_task, limit).await {
                return;
            }
        }
    });

    streams.insert(
        id,
        StreamHandle {
            task,
            ack_notify,
            unacked,
            fiber_id,
            window: None,
        },
    );
}

const THREAD_RESUME_MAX_REPLAY_EVENTS: u32 = 128;

fn handle_get_archived_shell_snapshot(state: &AppState) -> Result<Value, Value> {
    let Some(db_path) = state.db_path.as_deref() else {
        return Err(json!({
            "_tag": "OrchestrationV2GetShellSnapshotError",
            "message": "No database path configured."
        }));
    };
    let store = Store::open(db_path).map_err(|err| {
        json!({
            "_tag": "OrchestrationV2GetShellSnapshotError",
            "message": withheld("Failed to open database.", &err)
        })
    })?;
    store.read_archived_shell_snapshot().map_err(|err| {
        json!({
            "_tag": "OrchestrationV2GetShellSnapshotError",
            "message": withheld("Failed to read archived shell snapshot.", &err)
        })
    })
}

fn handle_get_thread_family(state: &AppState, payload: &Value) -> Result<Value, Value> {
    let thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(db_path) = state.db_path.as_deref() else {
        return Err(json!({
            "_tag": "OrchestrationV2GetShellSnapshotError",
            "message": "No database path configured."
        }));
    };
    let store = Store::open(db_path).map_err(|err| {
        json!({
            "_tag": "OrchestrationV2GetShellSnapshotError",
            "message": withheld("Failed to open database.", &err)
        })
    })?;
    let threads = store.read_thread_family(thread_id).map_err(|err| {
        json!({
            "_tag": "OrchestrationV2GetShellSnapshotError",
            "message": withheld("Failed to read thread family.", &err)
        })
    })?;
    Ok(json!({
        "threadId": thread_id,
        "threads": threads
    }))
}

fn handle_get_thread_projection(state: &AppState, payload: &Value) -> Result<Value, Value> {
    let thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(db_path) = state.db_path.as_deref() else {
        return Err(json!({
            "_tag": "OrchestrationV2GetThreadProjectionError",
            "threadId": thread_id,
            "message": "No database path configured."
        }));
    };
    let store = Store::open(db_path).map_err(|err| {
        json!({
            "_tag": "OrchestrationV2GetThreadProjectionError",
            "threadId": thread_id,
            "message": withheld("Failed to open database.", &err)
        })
    })?;
    let Some((_seq, mut projection)) = store.read_thread_snapshot(thread_id).map_err(|err| {
        json!({
            "_tag": "OrchestrationV2GetThreadProjectionError",
            "threadId": thread_id,
            "message": withheld("Failed to read thread projection.", &err)
        })
    })?
    else {
        return Err(json!({
            "_tag": "OrchestrationV2GetThreadProjectionError",
            "threadId": thread_id,
            "message": format!("Thread {thread_id} was not found.")
        }));
    };
    // Command output stays on the server until a client opens the item.
    if let Some(items) = projection["turnItems"].as_array_mut() {
        items
            .iter_mut()
            .for_each(crate::thread_wire::omit_command_output);
    }
    if let Some(handoffs) = projection["contextHandoffs"].as_array_mut() {
        handoffs
            .iter_mut()
            .for_each(crate::thread_wire::trim_context_handoff);
    }
    // A read of records alone is sent as stored.
    let reads_records = payload["fields"].as_array().is_some_and(|fields| {
        !fields
            .iter()
            .any(|field| field == "turnItems" || field == "messages")
    });
    if !reads_records {
        crate::thread_bounded::trim_closed_plans(&mut projection);
    }
    crate::thread_bounded::drop_rewound_runs(&mut projection);
    if !reads_records {
        crate::thread_bounded::retain_shown_runs(&mut projection);
    }
    crate::thread_bounded::retain_shown_messages(&mut projection);
    if payload["acceptPrunedOffWindowMessages"] == true {
        crate::thread_bounded::prune_off_window_messages(&mut projection);
    }
    let fields: Vec<&str> = payload
        .get("fields")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if fields.is_empty() {
        return Ok(projection);
    }
    let subagent_filter = payload.get("subagentId").and_then(Value::as_str);
    let pick = |key: &str| {
        if fields.contains(&key) {
            let val = projection.get(key).cloned().unwrap_or_else(|| json!([]));
            if key == "subagents"
                && let Some(target_id) = subagent_filter
                && let Some(arr) = val.as_array()
            {
                let filtered: Vec<Value> = arr
                    .iter()
                    .filter(|s| s.get("id").and_then(Value::as_str) == Some(target_id))
                    .cloned()
                    .collect();
                return Value::Array(filtered);
            }
            val
        } else {
            json!([])
        }
    };
    Ok(json!({
        "thread": projection.get("thread").cloned().unwrap_or(Value::Null),
        "runs": pick("runs"),
        "attempts": pick("attempts"),
        "nodes": pick("nodes"),
        "subagents": pick("subagents"),
        "providerSessions": pick("providerSessions"),
        "providerThreads": pick("providerThreads"),
        "providerTurns": pick("providerTurns"),
        "runtimeRequests": pick("runtimeRequests"),
        "messages": pick("messages"),
        "plans": pick("plans"),
        "turnItems": pick("turnItems"),
        "checkpointScopes": pick("checkpointScopes"),
        "checkpoints": pick("checkpoints"),
        "contextHandoffs": pick("contextHandoffs"),
        "contextTransfers": pick("contextTransfers"),
        "visibleTurnItems": [],
        "updatedAt": projection.get("updatedAt").cloned().unwrap_or(Value::Null)
    }))
}

fn handle_get_turn_item(state: &AppState, payload: &Value) -> Result<Value, Value> {
    let thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let item_id = payload.get("itemId").and_then(Value::as_str).unwrap_or("");
    let Some(db_path) = state.db_path.as_deref() else {
        return Err(json!({
            "_tag": "OrchestrationV2GetThreadProjectionError",
            "threadId": thread_id,
            "message": "No database path configured."
        }));
    };
    let store = Store::open(db_path).map_err(|err| {
        json!({
            "_tag": "OrchestrationV2GetThreadProjectionError",
            "threadId": thread_id,
            "message": withheld("Failed to open database.", &err)
        })
    })?;
    let item = store.read_turn_item(thread_id, item_id).map_err(|err| {
        json!({
            "_tag": "OrchestrationV2GetThreadProjectionError",
            "threadId": thread_id,
            "message": withheld("Failed to read turn item.", &err)
        })
    })?;
    let item = match (item, state.chat.as_ref()) {
        (Some(item), Some(chat)) => Some(chat.engine.command_outputs().with_live_output(item)),
        (item, _) => item,
    };
    // Node's wire form of a tool row without a result says `output: null`.
    let item = item.map(|mut item| {
        if item["type"] == "dynamic_tool" {
            match item.get_mut("output") {
                Some(output) => omit_image_bytes(output),
                None => item["output"] = Value::Null,
            }
        }
        item
    });
    Ok(json!({ "item": item }))
}

/// Node's `omitToolOutputImageData`: the bytes are fetched as an asset, so a
/// picture in a result is only named.
fn omit_image_bytes(output: &mut Value) {
    let omit = |block: &mut Value| {
        if block["type"] != "image" {
            return;
        }
        let source = &block["source"];
        let mime = match source.as_object() {
            Some(_) if source["type"] == "base64" => source["media_type"].as_str(),
            Some(_) => None,
            None => block["mimeType"].as_str(),
        };
        if let Some(mime) = mime.map(str::to_ascii_lowercase)
            && matches!(
                mime.as_str(),
                "image/gif" | "image/jpeg" | "image/png" | "image/webp"
            )
            && (block.get("data").is_some() || source.get("data").is_some())
        {
            *block = json!({ "type": "image", "mimeType": mime });
        }
    };
    if let Some(blocks) = output.as_array_mut() {
        blocks.iter_mut().for_each(omit);
    } else if let Some(blocks) = output.get_mut("content").and_then(Value::as_array_mut) {
        blocks.iter_mut().for_each(omit);
    } else {
        omit(output);
    }
}

fn handle_get_older_settled_threads(state: &AppState, payload: &Value) -> Result<Value, Value> {
    let Some(db_path) = state.db_path.as_deref() else {
        return Err(json!({
            "_tag": "OrchestrationV2GetShellSnapshotError",
            "message": "No database path configured."
        }));
    };
    let before_settled = payload
        .pointer("/before/settledAt")
        .and_then(Value::as_str)
        .unwrap_or("9999-12-31T23:59:59.999Z");
    let before_thread = payload.pointer("/before/threadId").and_then(Value::as_str);
    let project_ids: Option<Vec<String>> =
        payload
            .get("projectIds")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(ToOwned::to_owned)
                    .collect()
            });
    let limit = payload.get("limit").and_then(Value::as_u64).unwrap_or(20) as u32;
    let store = Store::open(db_path).map_err(|err| {
        json!({
            "_tag": "OrchestrationV2GetShellSnapshotError",
            "message": withheld("Failed to open database.", &err)
        })
    })?;
    store
        .read_older_settled_threads(before_settled, before_thread, project_ids.as_deref(), limit)
        .map_err(|err| {
            json!({
                "_tag": "OrchestrationV2GetShellSnapshotError",
                "message": withheld("Failed to read older settled threads.", &err)
            })
        })
}

fn handle_search_threads(state: &AppState, payload: &Value) -> Result<Value, Value> {
    let Some(db_path) = state.db_path.as_deref() else {
        return Err(json!({
            "_tag": "OrchestrationSearchThreadsError",
            "message": "No database path configured."
        }));
    };
    let query = payload.get("query").and_then(Value::as_str).unwrap_or("");
    let limit = payload.get("limit").and_then(Value::as_u64).unwrap_or(50) as u32;
    let project_ids: Option<Vec<String>> =
        payload
            .get("projectIds")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            });
    let titles_only = payload
        .get("titlesOnly")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let older_settled_before = payload.get("olderSettledBefore").and_then(Value::as_str);
    let store = Store::open(db_path).map_err(|err| {
        json!({
            "_tag": "OrchestrationSearchThreadsError",
            "message": withheld("Failed to open database.", &err)
        })
    })?;
    let params = crate::thread_search::SearchParams {
        query,
        limit,
        project_ids: project_ids.as_deref(),
        titles_only,
        older_settled_before,
    };
    store.search_threads_with_options(&params).map_err(|err| {
        json!({
            "_tag": "OrchestrationSearchThreadsError",
            "message": withheld("Failed to search threads.", &err)
        })
    })
}

fn handle_search_thread(state: &AppState, payload: &Value) -> Result<Value, Value> {
    let Some(db_path) = state.db_path.as_deref() else {
        return Err(json!({
            "_tag": "OrchestrationV2SearchThreadError",
            "cause": "No database path configured."
        }));
    };
    let thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let query = payload.get("query").and_then(Value::as_str).unwrap_or("");
    let index = payload
        .get("index")
        .and_then(Value::as_u64)
        .map(|n| n as usize);
    let store = Store::open(db_path).map_err(|err| {
        json!({
            "_tag": "OrchestrationV2SearchThreadError",
            "cause": withheld("Failed to open database.", &err)
        })
    })?;
    store.search_thread(thread_id, query, index).map_err(|err| {
        json!({
            "_tag": "OrchestrationV2SearchThreadError",
            "cause": withheld("Failed to search thread.", &err)
        })
    })
}

/// The message for the client. What failed inside, which can name files,
/// tables or data, stays on the server's own output.
fn withheld(message: &'static str, detail: &dyn std::fmt::Display) -> String {
    eprintln!("warning: {message} {detail}");
    message.to_string()
}

pub(crate) const PROJECT_READ_FILE_MAX_BYTES: usize = 1_048_576;

pub(crate) fn read_project_bytes(
    reader: impl std::io::Read,
    size: u64,
) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .take(size.min(PROJECT_READ_FILE_MAX_BYTES as u64))
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn open_project_file(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    crate::assets::open_checked_asset(path, None).map(|(file, _)| file)
}

#[cfg(windows)]
pub(crate) fn open_project_file(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    let open = || {
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(0x0020_0000)
            .open(path)
    };
    let file = open()?;
    let info = winapi_util::file::information(&file)?;
    if !winapi_util::file::typ(&file)?.is_disk()
        || !file.metadata()?.is_file()
        || info.file_attributes() & 0x400 != 0
        || info.file_index() == 0
        || path_safety::canonicalize_strip_verbatim(path)? != path
    {
        return Err(std::io::Error::other("invalid file identity"));
    }
    let after = open()?;
    let checked = winapi_util::file::information(&after)?;
    if checked.file_attributes() & 0x400 != 0
        || checked.volume_serial_number() != info.volume_serial_number()
        || checked.file_index() != info.file_index()
    {
        return Err(std::io::Error::other("invalid file identity"));
    }
    Ok(file)
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub(crate) fn open_project_file(_path: &std::path::Path) -> std::io::Result<std::fs::File> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "file identity is unsupported",
    ))
}

fn handle_assets_create_url(state: &AppState, payload: &Value) -> Result<Value, Value> {
    let resource = payload.get("resource").and_then(asset_links::decode);
    let (Some(resource), Some(state_dir)) = (resource, state.settings.state_dir()) else {
        return Err(json!({"_tag": "EnvironmentInternalError", "message": "The request failed."}));
    };
    let context = asset_links::Context {
        state_dir: &state_dir,
        db_path: state.db_path.as_deref(),
    };
    asset_links::create(&context, &resource)
}

/// Waits until the client has acknowledged enough of this stream.
async fn wait_for_window(unacked: &AtomicU64, ack_notify: &Notify, limit: usize) {
    let limit = limit as u64;
    while unacked.load(Ordering::Relaxed) >= limit {
        ack_notify.notified().await;
    }
}

async fn send_windowed(
    output: &Output,
    encoded: String,
    unacked: &AtomicU64,
    ack_notify: &Notify,
    limit: usize,
) -> bool {
    wait_for_window(unacked, ack_notify, limit).await;
    unacked.fetch_add(1, Ordering::Relaxed);
    output.send(encoded).await
}

async fn config_snapshot_chunk(
    state: &Arc<AppState>,
    payload: &Value,
    id: &RequestId,
    client: SettingsClient,
) -> Option<String> {
    let state = state.clone();
    let payload = payload.clone();
    let id = id.clone();
    work::heavy(move || {
        let mut event = build_config_event(
            &state.auth,
            &state.settings,
            &state.label,
            state.database_migration,
            &state.provider_hints,
            &payload,
            client,
        );
        event["config"] = with_providers(&state, event["config"].take());
        if let Some(registry) = &state.providers {
            let listed = match event["config"]["providers"].take() {
                Value::Array(listed) => listed,
                _ => Vec::new(),
            };
            event["config"]["providers"] =
                Value::Array(pushed_providers(registry, &payload, listed));
        }
        encode(&Outgoing::chunk(id, vec![event]))
    })
    .await
}

/// The next access snapshot, or `None` when the stream is over: a list that
/// cannot be read ends it with an error.
async fn auth_snapshot_chunk(
    state: &Arc<AppState>,
    current_session_id: &str,
    id: &RequestId,
    revision: u64,
    output: &Output,
) -> Option<String> {
    let state = state.clone();
    let session_id = current_session_id.to_string();
    let id = id.clone();
    let built = work::heavy(move || match state.auth.auth_access_snapshot(&session_id) {
        Ok(payload) => Ok(encode(&Outgoing::chunk(
            id,
            vec![json!({
                "version": 1, "revision": revision, "type": "snapshot", "payload": payload
            })],
        ))),
        Err(_) => Err(encode(&Outgoing::failure(
            id,
            json!({"_tag": "AuthAccessStreamError", "message": "Failed to list clients."}),
        ))),
    })
    .await?;
    match built {
        Ok(chunk) => Some(chunk),
        Err(failure) => {
            let _ = output.send(failure).await;
            None
        }
    }
}

async fn wait_for_db_change(
    state: &AppState,
    watch_rx: &mut tokio::sync::watch::Receiver<u64>,
) -> bool {
    if state.db_watch.is_active() {
        watch_rx.changed().await.is_ok()
    } else {
        tokio::time::sleep(Duration::from_millis(state.poll_ms)).await;
        true
    }
}

fn spawn_thread_stream(
    id: RequestId,
    payload: Value,
    state: Arc<AppState>,
    output: Output,
    streams: &mut HashMap<RequestId, StreamHandle>,
    next_fiber: &AtomicU64,
    _ack_window: usize,
) {
    let fiber_id = next_fiber.fetch_add(1, Ordering::Relaxed);
    let ack_notify = Arc::new(Notify::new());
    let ack_notify_task = ack_notify.clone();
    let unacked = Arc::new(AtomicU64::new(0));
    let unacked_task = unacked.clone();
    let task_id = id.clone();

    let thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let after_sequence = payload.get("afterSequence").and_then(Value::as_i64);
    let request_marker = payload
        .get("requestCompletionMarker")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let options = ThreadStreamOptions {
        accept_bounded_snapshot: payload
            .get("acceptBoundedSnapshot")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        accept_compact_turn_items: payload
            .get("acceptCompactTurnItems")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        accept_deduped_bodies: payload
            .get("acceptDedupedBodies")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        accept_compact_ids: payload
            .get("acceptCompactIds")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        accept_compact_item_bodies: payload
            .get("acceptCompactItemBodies")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    };

    let task = tokio::spawn(async move {
        // Subscribe before reading the initial snapshot so concurrent commits are not missed.
        let mut watch_rx = state.db_watch.subscribe();
        let _ = watch_rx.borrow_and_update();

        let Some(slot) = output.build_slot().await else {
            return;
        };
        let started = {
            let state = state.clone();
            let thread_id = thread_id.clone();
            let task_id = task_id.clone();
            work::heavy(move || {
                let store = open_thread_store(&state, &thread_id)?;
                let (mut values, cursor) =
                    load_initial_thread_items(&store, &thread_id, after_sequence, &options)?;
                if request_marker {
                    values.push(json!({ "kind": "synchronized" }));
                }
                Ok::<_, Value>((store, encode(&Outgoing::chunk(task_id, values)), cursor))
            })
            .await
        };
        let (mut store, initial, mut cursor) = match started {
            Some(Ok(started)) => started,
            Some(Err(error)) => {
                let _ = output
                    .send(encode(&Outgoing::failure(task_id, error)))
                    .await;
                return;
            }
            None => return,
        };
        if !send_windowed(&output, initial, &unacked_task, &ack_notify_task, 8).await {
            return;
        }
        drop(slot);

        // `behind`: more is already known to be waiting, or a read must be retried.
        let mut behind = false;
        let mut failures = 0;
        loop {
            if !behind && !wait_for_db_change(&state, &mut watch_rx).await {
                return;
            }
            wait_for_window(&unacked_task, &ack_notify_task, 8).await;
            let Some(_slot) = output.build_slot().await else {
                return;
            };
            let thread = thread_id.clone();
            let id = task_id.clone();
            let compact = options.accept_compact_item_bodies;
            let read = work::heavy(move || {
                let next = read_thread_updates(&store, &thread, cursor, compact).map(
                    |(items, cursor, more)| {
                        let encoded =
                            (!items.is_empty()).then(|| encode(&Outgoing::chunk(id, items)));
                        (encoded, cursor, more)
                    },
                );
                (store, next)
            })
            .await;
            let Some((returned, next)) = read else {
                return;
            };
            store = returned;
            let (encoded, next_cursor, more) = match next {
                Ok(next) => next,
                Err(_) => {
                    failures += 1;
                    if failures < READ_ATTEMPTS {
                        tokio::time::sleep(READ_RETRY_DELAY).await;
                        behind = true;
                        continue;
                    }
                    // As Node does: end the stream so the client resubscribes
                    // from what it has, instead of going on with a gap.
                    let error = json!({
                        "_tag": "OrchestrationV2GetThreadProjectionError",
                        "threadId": thread_id,
                        "message": format!("Failed while streaming orchestration V2 thread {thread_id}")
                    });
                    let _ = output
                        .send(encode(&Outgoing::failure(task_id, error)))
                        .await;
                    return;
                }
            };
            failures = 0;
            behind = more;
            cursor = next_cursor;
            if let Some(encoded) = encoded
                && !send_windowed(&output, encoded, &unacked_task, &ack_notify_task, 8).await
            {
                return;
            }
        }
    });

    streams.insert(
        id,
        StreamHandle {
            task,
            ack_notify,
            unacked,
            fiber_id,
            window: None,
        },
    );
}

fn open_thread_store(state: &AppState, thread_id: &str) -> Result<Store, Value> {
    let failure = |message: String| {
        json!({
            "_tag": "OrchestrationV2GetThreadProjectionError",
            "threadId": thread_id,
            "message": message
        })
    };
    let Some(db_path) = state.db_path.as_deref() else {
        return Err(failure("No database path configured.".to_string()));
    };
    Store::open(db_path).map_err(|err| failure(withheld("Failed to open database.", &err)))
}

/// One page of a thread's events after `cursor`, where to continue from, and
/// whether another page is already waiting.
fn read_thread_updates(
    store: &Store,
    thread_id: &str,
    cursor: i64,
    compact: bool,
) -> rusqlite::Result<(Vec<Value>, i64, bool)> {
    let latest = store.read_latest_sequence()?;
    if latest <= cursor {
        return Ok((Vec::new(), cursor, false));
    }
    let rows = store.read_thread_events(thread_id, cursor, THREAD_RESUME_MAX_REPLAY_EVENTS)?;
    let more = rows.len() == THREAD_RESUME_MAX_REPLAY_EVENTS as usize;
    let next = rows.last().map_or(latest, |row| row.sequence);
    let items = rows
        .iter()
        .filter_map(|row| event_row_to_stream_item(row, compact))
        .collect();
    Ok((items, next, more))
}

fn load_initial_thread_items(
    store: &Store,
    thread_id: &str,
    after_sequence: Option<i64>,
    options: &ThreadStreamOptions,
) -> Result<(Vec<Value>, i64), Value> {
    if let Some(cursor) = after_sequence {
        let high_water = store.read_latest_sequence().map_err(|err| {
            json!({
                "_tag": "OrchestrationV2GetThreadProjectionError",
                "threadId": thread_id,
                "message": withheld("Failed to read latest sequence.", &err)
            })
        })?;
        // Unknown: some changes may be gone, so only a client that has them all resumes.
        let pruned = store.read_pruned_through_sequence().unwrap_or(i64::MAX);
        if cursor <= high_water && (cursor == high_water || cursor >= pruned) {
            let rows = store
                .read_thread_events(thread_id, cursor, THREAD_RESUME_MAX_REPLAY_EVENTS + 1)
                .map_err(|err| {
                    json!({
                        "_tag": "OrchestrationV2GetThreadProjectionError",
                        "threadId": thread_id,
                        "message": withheld("Failed to replay thread events.", &err)
                    })
                })?;
            let has_create = rows.iter().any(|row| row.event_type == "thread.created");
            if rows.len() <= THREAD_RESUME_MAX_REPLAY_EVENTS as usize && !has_create {
                let items: Vec<Value> = rows
                    .iter()
                    .filter_map(|row| {
                        event_row_to_stream_item(row, options.accept_compact_item_bodies)
                    })
                    .collect();
                let next_cursor = rows.last().map_or(high_water, |r| r.sequence);
                return Ok((items, next_cursor));
            }
        }
    }

    let snapshot = if options.accept_bounded_snapshot {
        store
            .read_thread_snapshot_bounded(thread_id, 500, 1_048_576)
            .map_err(|err| {
                json!({
                    "_tag": "OrchestrationV2GetThreadProjectionError",
                    "threadId": thread_id,
                    "message": withheld("Failed to load bounded thread snapshot.", &err)
                })
            })?
    } else {
        store
            .read_thread_snapshot(thread_id)
            .map_err(|err| {
                json!({
                    "_tag": "OrchestrationV2GetThreadProjectionError",
                    "threadId": thread_id,
                    "message": withheld("Failed to load thread snapshot.", &err)
                })
            })?
            .map(|(seq, proj)| crate::storage::BoundedThreadSnapshot {
                snapshot_sequence: seq,
                projection: proj,
                has_more_history: false,
                history_cursor: None,
                latest_local_turn_ordinal: None,
            })
    };
    let Some(snap) = snapshot else {
        return Err(json!({
            "_tag": "OrchestrationV2GetThreadProjectionError",
            "threadId": thread_id,
            "message": format!("Thread {thread_id} was not found.")
        }));
    };
    let next_cursor = snap.snapshot_sequence;
    Ok((
        vec![build_thread_snapshot_stream_item_paged(
            snap.snapshot_sequence,
            snap.projection,
            options,
            snap.has_more_history,
            snap.history_cursor,
            snap.latest_local_turn_ordinal,
        )],
        next_cursor,
    ))
}

fn spawn_shell_stream(
    id: RequestId,
    payload: Value,
    state: Arc<AppState>,
    output: Output,
    streams: &mut HashMap<RequestId, StreamHandle>,
    next_fiber: &AtomicU64,
    _ack_window: usize,
) {
    let fiber_id = next_fiber.fetch_add(1, Ordering::Relaxed);
    let ack_notify = Arc::new(Notify::new());
    let ack_notify_task = ack_notify.clone();
    let unacked = Arc::new(AtomicU64::new(0));
    let unacked_task = unacked.clone();
    let task_id = id.clone();

    let omit_idle_subagents = payload
        .get("omitIdleSubagents")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let omit_older_settled = payload["omitOlderSettled"] == true;
    let request_marker = payload
        .get("requestCompletionMarker")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let task = tokio::spawn(async move {
        // Subscribe before reading the initial snapshot so concurrent commits are not missed.
        let mut watch_rx = state.db_watch.subscribe();
        let _ = watch_rx.borrow_and_update();

        let Some(slot) = output.build_slot().await else {
            return;
        };
        let started = {
            let state = state.clone();
            let task_id = task_id.clone();
            work::heavy(move || {
                let failure = |message: String| {
                    json!({"_tag": "OrchestrationV2GetShellSnapshotError", "message": message})
                };
                let Some(db_path) = state.db_path.as_deref() else {
                    return Err(failure("No database path configured.".to_string()));
                };
                let store = Store::open(db_path)
                    .map_err(|err| failure(withheld("Failed to open database.", &err)))?;
                let snapshot = store
                    .read_trimmed_shell_snapshot(omit_idle_subagents, omit_older_settled)
                    .map_err(|err| failure(withheld("Failed to read shell snapshot.", &err)))?;
                let cursor = snapshot
                    .get("snapshotSequence")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let mut values = vec![json!({
                    "kind": "snapshot",
                    "snapshot": snapshot
                })];
                if request_marker {
                    values.push(json!({ "kind": "synchronized" }));
                }
                Ok((store, encode(&Outgoing::chunk(task_id, values)), cursor))
            })
            .await
        };
        let (mut store, initial, mut cursor) = match started {
            Some(Ok(started)) => started,
            Some(Err(error)) => {
                let _ = output
                    .send(encode(&Outgoing::failure(task_id, error)))
                    .await;
                return;
            }
            None => return,
        };
        if !send_windowed(&output, initial, &unacked_task, &ack_notify_task, 8).await {
            return;
        }
        drop(slot);

        let mut retry = false;
        let mut failures = 0;
        loop {
            if !retry && !wait_for_db_change(&state, &mut watch_rx).await {
                return;
            }
            wait_for_window(&unacked_task, &ack_notify_task, 8).await;
            let Some(_slot) = output.build_slot().await else {
                return;
            };
            let id = task_id.clone();
            let read = work::heavy(move || {
                let next = read_shell_updates(&store, cursor).map(|(updates, cursor)| {
                    let encoded =
                        (!updates.is_empty()).then(|| encode(&Outgoing::chunk(id, updates)));
                    (encoded, cursor)
                });
                (store, next)
            })
            .await;
            let Some((returned, next)) = read else {
                return;
            };
            store = returned;
            let (encoded, next_cursor) = match next {
                Ok(next) => next,
                Err(_) => {
                    failures += 1;
                    if failures < READ_ATTEMPTS {
                        tokio::time::sleep(READ_RETRY_DELAY).await;
                        retry = true;
                        continue;
                    }
                    let error = json!({
                        "_tag": "OrchestrationV2GetShellSnapshotError",
                        "message": "Failed while streaming the orchestration V2 shell"
                    });
                    let _ = output
                        .send(encode(&Outgoing::failure(task_id, error)))
                        .await;
                    return;
                }
            };
            failures = 0;
            retry = false;
            cursor = next_cursor;
            if let Some(encoded) = encoded
                && !send_windowed(&output, encoded, &unacked_task, &ack_notify_task, 8).await
            {
                return;
            }
        }
    });

    streams.insert(
        id,
        StreamHandle {
            task,
            ack_notify,
            unacked,
            fiber_id,
            window: None,
        },
    );
}

/// What changed in the shell after `cursor`, and where to continue from. Any
/// read that fails fails the whole step, so nothing is passed over.
fn read_shell_updates(store: &Store, cursor: i64) -> rusqlite::Result<(Vec<Value>, i64)> {
    let latest = store.read_latest_sequence()?;
    if latest <= cursor {
        return Ok((Vec::new(), cursor));
    }
    let changed = store.read_changed_shell_aggregates_after(cursor)?;
    let thread_ids: Vec<String> = changed
        .iter()
        .filter(|(_, is_project, _)| !is_project)
        .map(|(_, _, id)| id.clone())
        .collect();
    let threads: HashMap<String, Value> = if thread_ids.is_empty() {
        HashMap::new()
    } else {
        // Only threads still on the active list come back.
        store
            .read_thread_shells(Some(&thread_ids), false)?
            .into_iter()
            .filter_map(|thread| Some((thread.get("id")?.as_str()?.to_string(), thread)))
            .collect()
    };
    let projects: HashMap<String, Value> = if changed.iter().any(|(_, is_project, _)| *is_project) {
        store
            .read_projects()?
            .into_iter()
            .filter_map(|project| Some((project.get("id")?.as_str()?.to_string(), project)))
            .collect()
    } else {
        HashMap::new()
    };
    let updates = changed
        .into_iter()
        .map(|(sequence, is_project, id)| match is_project {
            true => match projects.get(&id) {
                Some(project) => json!({
                    "kind": "project.updated",
                    "sequence": sequence,
                    "project": project
                }),
                None => json!({
                    "kind": "project.removed",
                    "sequence": sequence,
                    "projectId": id
                }),
            },
            // Deleted and archived threads leave the active list.
            false => match threads.get(&id) {
                Some(thread) => json!({
                    "kind": "thread.updated",
                    "sequence": sequence,
                    "location": "active",
                    "thread": thread
                }),
                None => json!({
                    "kind": "thread.removed",
                    "sequence": sequence,
                    "location": "active",
                    "threadId": id
                }),
            },
        })
        .collect();
    Ok((updates, latest))
}

fn spawn_pr_refresh_stream(
    id: RequestId,
    payload: Value,
    output: Output,
    socket: &mut SocketContext,
    ack_window: usize,
) {
    let fiber_id = socket.next_fiber.fetch_add(1, Ordering::Relaxed);
    let ack_notify = Arc::new(Notify::new());
    let unacked = Arc::new(AtomicU64::new(0));
    let notify = ack_notify.clone();
    let window = unacked.clone();
    let task_id = id.clone();
    let scoped = payload.get("scoped") == Some(&json!(true));
    let task = tokio::spawn(async move {
        let limit = if ack_window > 1 { 8 } else { 1 };
        let (initial, mut rx) = crate::linked_threads::subscribe_refreshes();
        let mut last_rev = 0u64;
        if let Some(event) = initial {
            let rev = event.get("revision").and_then(Value::as_u64).unwrap_or(0);
            last_rev = rev;
            wait_for_window(&window, &notify, limit).await;
            let value = if scoped { event } else { json!(rev) };
            let chunk = encode(&Outgoing::chunk(task_id.clone(), vec![value]));
            window.fetch_add(1, Ordering::Relaxed);
            if !output.send(chunk).await {
                return;
            }
        }
        loop {
            let event = match rx.recv().await {
                Ok(event) => event,
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => return,
            };
            let rev = event.get("revision").and_then(Value::as_u64).unwrap_or(0);
            if rev <= last_rev {
                continue;
            }
            let missed = rev > last_rev + 1;
            last_rev = rev;
            wait_for_window(&window, &notify, limit).await;
            let value = if !scoped {
                json!(rev)
            } else if missed {
                json!({
                    "revision": rev,
                    "streamId": crate::linked_threads::stream_id(),
                })
            } else {
                event
            };
            let chunk = encode(&Outgoing::chunk(task_id.clone(), vec![value]));
            window.fetch_add(1, Ordering::Relaxed);
            if !output.send(chunk).await {
                return;
            }
        }
    });
    socket.streams.insert(
        id,
        StreamHandle {
            task,
            ack_notify,
            unacked,
            fiber_id,
            window: None,
        },
    );
}

fn spawn_pr_linked_refresh_stream(
    id: RequestId,
    output: Output,
    socket: &mut SocketContext,
    ack_window: usize,
) {
    let fiber_id = socket.next_fiber.fetch_add(1, Ordering::Relaxed);
    let ack_notify = Arc::new(Notify::new());
    let unacked = Arc::new(AtomicU64::new(0));
    let notify = ack_notify.clone();
    let window = unacked.clone();
    let task_id = id.clone();
    let task = tokio::spawn(async move {
        let limit = if ack_window > 1 { 8 } else { 1 };
        let (initial, mut rx) = crate::linked_threads::subscribe_linked_thread_refreshes();
        if initial > 0 {
            wait_for_window(&window, &notify, limit).await;
            let chunk = encode(&Outgoing::chunk(task_id.clone(), vec![json!(initial)]));
            window.fetch_add(1, Ordering::Relaxed);
            if !output.send(chunk).await {
                return;
            }
        }
        loop {
            if rx.changed().await.is_err() {
                return;
            }
            let value = *rx.borrow_and_update();
            wait_for_window(&window, &notify, limit).await;
            let chunk = encode(&Outgoing::chunk(task_id.clone(), vec![json!(value)]));
            window.fetch_add(1, Ordering::Relaxed);
            if !output.send(chunk).await {
                return;
            }
        }
    });
    socket.streams.insert(
        id,
        StreamHandle {
            task,
            ack_notify,
            unacked,
            fiber_id,
            window: None,
        },
    );
}

#[cfg(test)]
mod revocation_tests {
    use super::*;
    use axum::http::{HeaderValue, header};

    #[tokio::test]
    async fn full_reply_queue_does_not_block_socket_control()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let dir =
            std::env::temp_dir().join(format!("ocean-queue-test-{}", auth::random_uuid_v4()?));
        let (auth, _, _) =
            auth::AuthStore::open_sqlite(None, dir.clone(), 4800, None, Some("PAIR-QUEUE".into()))?;
        let (token, _) = auth.issue_scoped_session(&["orchestration:read"])?;
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}"))?,
        );
        let session = auth.authenticate_headers(&headers, "GET", "/ws")?;
        let state = Arc::new(AppState {
            auth,
            settings: crate::settings::SettingsStore::load(dir.clone()),
            label: "test".into(),
            db_path: None,
            database_migration: None,
            provider_hints: Vec::new(),
            poll_ms: 25,
            db_watch: crate::db_watch::DbWatcher::disabled(),
            unimplemented: crate::errors::UnimplementedLog::new(),
            terminals: Arc::default(),
            chat: None,
            providers: None,
            usage: None,
        });
        let (output, mut rx) = Output::new();
        while output.try_send(&Outgoing::Pong) {}
        let mut socket = SocketContext::new(Default::default());
        // Answering never waits: a full queue closes the socket instead.
        assert!(!handle_incoming(
            Incoming::Ping,
            &state,
            &session,
            &output,
            &mut socket,
            1,
        ));
        while rx.try_recv().is_ok() {}
        for number in 0..MAX_STREAMS_PER_SOCKET {
            socket.streams.insert(
                RequestId::Number(number as i64),
                StreamHandle {
                    task: tokio::spawn(std::future::pending()),
                    ack_notify: Arc::new(Notify::new()),
                    unacked: Arc::new(AtomicU64::new(0)),
                    fiber_id: number as u64,
                    window: None,
                },
            );
        }
        let request = Incoming::Request {
            id: RequestId::Number(999),
            tag: "subscribeServerConfig".into(),
            payload: json!({}),
            headers: Vec::new(),
            is_notification: false,
            discard: false,
        };
        assert!(handle_incoming(
            request,
            &state,
            &session,
            &output,
            &mut socket,
            1
        ));
        let reply: Value = serde_json::from_str(&rx.try_recv()?.text)?;
        assert_eq!(reply["exit"]["_tag"], "Failure");
        assert_eq!(socket.streams.len(), MAX_STREAMS_PER_SOCKET);
        for (_, stream) in socket.streams.drain() {
            stream.task.abort();
        }
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }

    #[tokio::test]
    async fn waiting_terminal_actions_do_not_outlive_their_connection()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let ran = Arc::new(Mutex::new(Vec::new()));
        let record = |name: &'static str| {
            let ran = ran.clone();
            move |_: &dyn Fn() -> bool| lock(&ran).push(name)
        };
        let mut socket = SocketContext::new(Default::default());
        let (started, running) = oneshot::channel();
        let (release, blocked) = std::sync::mpsc::channel::<()>();
        let first = socket.in_order(move |wanted| {
            let _ = started.send(());
            let _ = blocked.recv();
            wanted()
        });
        running.await?;
        // Interrupted: only this one is skipped.
        drop(socket.in_order(record("interrupted")));
        let kept = socket.in_order(record("kept"));
        release.send(())?;
        assert!(first.ok_or("refused")?.await?);
        kept.ok_or("refused")?.await?;
        assert_eq!(*lock(&ran), ["kept"]);

        let (started, running) = oneshot::channel();
        let (release, blocked) = std::sync::mpsc::channel::<()>();
        let first = socket.in_order(move |wanted| {
            let _ = started.send(());
            let _ = blocked.recv();
            wanted()
        });
        running.await?;
        let mut waiting: Vec<_> = (0..MAX_WAITING_TERMINAL_JOBS)
            .filter_map(|_| socket.in_order(record("after closing")))
            .collect();
        assert_eq!(waiting.len(), MAX_WAITING_TERMINAL_JOBS);
        assert!(socket.in_order(record("too many")).is_none());
        drop(socket);
        release.send(())?;
        // The running job learns that nobody waits for it.
        assert!(!first.ok_or("refused")?.await?);
        let last = waiting.pop().ok_or("none waiting")?;
        assert!(last.await.is_err());
        assert_eq!(*lock(&ran), ["kept"]);
        Ok(())
    }

    #[tokio::test]
    async fn batched_acknowledgements_release_the_negotiated_window()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let dir = std::env::temp_dir().join(format!("ocean-ack-test-{}", auth::random_uuid_v4()?));
        let (auth, _, _) =
            auth::AuthStore::open_sqlite(None, dir.clone(), 4800, None, Some("PAIR-ACK".into()))?;
        let (token, _) = auth.issue_scoped_session(&["orchestration:read"])?;
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}"))?,
        );
        let session = auth.authenticate_headers(&headers, "GET", "/ws")?;
        let state = Arc::new(AppState {
            auth,
            settings: crate::settings::SettingsStore::load(dir.clone()),
            label: "test".into(),
            db_path: None,
            database_migration: None,
            provider_hints: Vec::new(),
            poll_ms: 25,
            db_watch: crate::db_watch::DbWatcher::disabled(),
            unimplemented: crate::errors::UnimplementedLog::new(),
            terminals: Arc::default(),
            chat: None,
            providers: None,
            usage: None,
        });
        let (output, _rx) = Output::new();
        let mut socket = SocketContext::new(Default::default());
        let outstanding = Arc::new(AtomicU64::new(8));
        socket.streams.insert(
            RequestId::Number(1),
            StreamHandle {
                task: tokio::spawn(std::future::pending()),
                ack_notify: Arc::new(Notify::new()),
                unacked: outstanding.clone(),
                fiber_id: 1,
                window: None,
            },
        );
        assert!(handle_incoming(
            Incoming::Ack {
                request_id: RequestId::Number(1)
            },
            &state,
            &session,
            &output,
            &mut socket,
            4
        ));
        assert_eq!(outstanding.load(Ordering::Relaxed), 4);
        assert!(handle_incoming(
            Incoming::Ack {
                request_id: RequestId::Number(1)
            },
            &state,
            &session,
            &output,
            &mut socket,
            4
        ));
        assert_eq!(outstanding.load(Ordering::Relaxed), 0);
        for (_, stream) in socket.streams.drain() {
            stream.task.abort();
        }
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    fn project_favicon_uses_only_active_project_settings()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let dir = std::env::temp_dir().join(format!(
            "ocean-favicon-settings-{}",
            auth::random_uuid_v4()?
        ));
        let workspace = dir.join("workspace");
        let state_dir = dir.join("state");
        std::fs::create_dir_all(&workspace)?;
        std::fs::create_dir_all(&state_dir)?;
        std::fs::write(workspace.join("icon.png"), b"configured image")?;
        std::fs::write(workspace.join("private.txt"), b"private")?;
        let db = dir.join("projects.sqlite");
        let conn = rusqlite::Connection::open(&db)?;
        conn.execute_batch("CREATE TABLE projection_projects (workspace_root TEXT, favicon_path TEXT, deleted_at TEXT)")?;
        conn.execute(
            "INSERT INTO projection_projects VALUES (?1, 'icon.png', NULL)",
            [workspace.to_string_lossy().as_ref()],
        )?;
        let (auth, _, _) = auth::AuthStore::open_sqlite(
            None,
            state_dir.clone(),
            4800,
            None,
            Some("PAIR-FAVICON".into()),
        )?;
        let state = AppState {
            auth,
            settings: crate::settings::SettingsStore::load(state_dir.clone()),
            label: "test".into(),
            db_path: Some(db),
            database_migration: None,
            provider_hints: Vec::new(),
            poll_ms: 25,
            db_watch: crate::db_watch::DbWatcher::disabled(),
            unimplemented: crate::errors::UnimplementedLog::new(),
            terminals: Arc::default(),
            chat: None,
            providers: None,
            usage: None,
        };
        // The hint is another image: the project's own choice decides.
        std::fs::write(workspace.join("hint.png"), b"hinted image")?;
        let payload =
            json!({"resource": {"_tag": "project-favicon", "cwd": workspace, "path": "hint.png"}});
        let value = handle_assets_create_url(&state, &payload)
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        assert_eq!(value["sourcePath"], "icon.png");
        let url = value["relativeUrl"].as_str().ok_or("missing URL")?;
        assert_eq!(
            crate::asset_serve::linked_bytes(&state_dir, url).as_deref(),
            Some(b"configured image".as_slice())
        );
        // With no icon chosen or found, the client's choice is still not used.
        conn.execute("UPDATE projection_projects SET favicon_path = NULL", [])?;
        std::fs::remove_file(workspace.join("icon.png"))?;
        std::fs::remove_file(workspace.join("hint.png"))?;
        let missing = handle_assets_create_url(&state, &payload)
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        assert!(
            missing["relativeUrl"]
                .as_str()
                .is_some_and(|url| url.ends_with("/project-favicon-missing"))
        );
        std::fs::write(workspace.join("icon.png"), b"configured image")?;
        conn.execute(
            "UPDATE projection_projects SET favicon_path = 'private.txt'",
            [],
        )?;
        assert!(handle_assets_create_url(&state, &payload).is_err());
        conn.execute(
            "UPDATE projection_projects SET favicon_path = 'icon.png'",
            [],
        )?;
        conn.execute("UPDATE projection_projects SET deleted_at = 'deleted'", [])?;
        assert!(handle_assets_create_url(&state, &payload).is_err());
        drop(conn);
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }

    #[tokio::test]
    async fn socket_monitor_stops_at_verified_credential_expiry()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let dir =
            std::env::temp_dir().join(format!("ocean-expiry-check-{}", auth::random_uuid_v4()?));
        let (auth, _, _) = auth::AuthStore::open_sqlite(
            None,
            dir.clone(),
            4800,
            None,
            Some("PAIR-EXPIRY".into()),
        )?;
        let (token, _) = auth.issue_scoped_session(&["orchestration:read"])?;
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}"))?,
        );
        let mut session = auth.authenticate_headers(&headers, "GET", "/ws")?;
        assert!(auth.is_session_active(&session.session_id));
        session.expires_at_ms = 0;
        let state = Arc::new(AppState {
            auth,
            settings: crate::settings::SettingsStore::load(dir.clone()),
            label: "test".into(),
            db_path: None,
            database_migration: None,
            provider_hints: Vec::new(),
            poll_ms: 5_000,
            db_watch: crate::db_watch::DbWatcher::disabled(),
            unimplemented: crate::errors::UnimplementedLog::new(),
            terminals: Arc::default(),
            chat: None,
            providers: None,
            usage: None,
        });
        let (auth_rx, db_rx) =
            subscribe_session_changes(&state.auth, &state.db_watch, &session.session_id)
                .ok_or("active session was refused")?;
        assert!(
            tokio::time::timeout(
                Duration::from_millis(100),
                monitor_session(state, session, auth_rx, db_rx)
            )
            .await
            .is_ok(),
            "expired credential remained connected"
        );
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    fn a_socket_moves_to_a_successor_only_when_it_holds_the_same_access()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let dir = std::env::temp_dir().join(format!("ocean-successor-{}", auth::random_uuid_v4()?));
        std::fs::create_dir_all(&dir)?;
        let database = dir.join("auth.sqlite");
        std::fs::File::create(&database)?;
        let (auth, _, _) =
            auth::AuthStore::open_sqlite(Some(&database), dir.clone(), 4800, None, None)?;
        let (token, _) = auth.issue_scoped_session(&["orchestration:read"])?;
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}"))?,
        );
        let mut session = auth.authenticate_headers(&headers, "GET", "/ws")?;
        session.proof_key_thumbprint = Some("key".into());
        let rows = rusqlite::Connection::open(&database)?;
        rows.execute(
            "UPDATE auth_sessions SET proof_key_thumbprint = 'key',
               issued_at = '2026-01-01T00:00:00.000Z', expires_at = '2026-01-01T01:00:00.000Z'
             WHERE session_id = ?1",
            [&session.session_id],
        )?;
        let successor = |id: &str, scopes: &str, issued: &str| {
            rows.execute(
                "INSERT INTO auth_sessions (session_id, subject, scopes, method,
                   proof_key_thumbprint, issued_at, expires_at)
                 VALUES (?1, ?2, ?3, 'dpop-access-token', 'key', ?4, '2999-01-01T00:00:00.000Z')",
                rusqlite::params![id, session.subject, scopes, issued],
            )
        };
        let mut chain = vec![session.session_id.clone()];
        assert!(session_time_left(&auth, &session, &mut chain).is_none());

        successor("narrower", "[]", "2026-01-02T00:00:00.000Z")?;
        assert!(session_time_left(&auth, &session, &mut chain).is_none());

        successor(
            "equal",
            r#"["orchestration:read","access:read"]"#,
            "2026-01-03T00:00:00.000Z",
        )?;
        assert!(session_time_left(&auth, &session, &mut chain).is_some());
        assert_eq!(chain.last().map(String::as_str), Some("equal"));

        // Revoking any session the socket has used closes it.
        rows.execute(
            "UPDATE auth_sessions SET revoked_at = '2026-01-04T00:00:00.000Z'
             WHERE session_id = ?1",
            [&session.session_id],
        )?;
        assert!(session_time_left(&auth, &session, &mut chain).is_none());
        drop(rows);
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    fn project_file_reads_are_bounded() -> std::io::Result<()> {
        let bytes =
            read_project_bytes(std::io::repeat(b'x').take(8 * 1024 * 1024), 8 * 1024 * 1024)?;
        assert_eq!(bytes.len(), PROJECT_READ_FILE_MAX_BYTES);
        Ok(())
    }

    #[test]
    fn subscription_rechecks_session_revoked_during_upgrade()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let dir =
            std::env::temp_dir().join(format!("ocean-upgrade-race-{}", auth::random_uuid_v4()?));
        let (auth, _, _) = auth::AuthStore::open_sqlite(
            None,
            dir.clone(),
            4800,
            Some("env-race".into()),
            Some("PAIR-RACE".into()),
        )?;
        let make_session = |permissions: &[&str]| -> Result<
            auth::VerifiedSession,
            Box<dyn std::error::Error + Send + Sync>,
        > {
            let (token, _) = auth.issue_scoped_session(permissions)?;
            let mut headers = HeaderMap::new();
            headers.insert(
                header::AUTHORIZATION,
                HeaderValue::from_str(&format!("Bearer {token}"))?,
            );
            Ok(auth.authenticate_headers(&headers, "GET", "/ws")?)
        };
        let admin = make_session(&["access:write"])?;
        let session = make_session(&["orchestration:read"])?;
        let watch = crate::db_watch::DbWatcher::disabled();
        assert!(subscribe_session_changes(&auth, &watch, &session.session_id).is_some());
        assert!(auth.revoke_client_session(&admin, &session.session_id)?);
        assert!(subscribe_session_changes(&auth, &watch, &session.session_id).is_none());
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }
}
