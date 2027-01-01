//! Phone simulators and devices. Until this server has its own device code, the
//! Node device service answers, run as a helper only once a device feature is
//! used. Permissions are all checked here, before anything is passed on.

mod frames;
mod helper;
mod idle;
mod proxy;

use std::{path::PathBuf, sync::Arc, sync::OnceLock};

use axum::{Router, routing::any};
use serde_json::{Value, json};
use tokio::sync::broadcast;

pub use helper::{Devices, Use};
pub(crate) use proxy::{allowed, pump};

use crate::{settings::SettingsStore, state::AppState, storage::Store};

/// The one helper of this server.
pub fn devices(state: &AppState) -> Devices {
    devices_for(&state.settings)
}

fn devices_for(settings: &SettingsStore) -> Devices {
    static DEVICES: OnceLock<Devices> = OnceLock::new();
    DEVICES
        .get_or_init(|| {
            let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
                .map(PathBuf::from)
                .unwrap_or_default();
            Devices::new(settings.clone(), home)
        })
        .clone()
}

pub const STATE_STREAM: &str = "subscribeDeviceState";

pub fn is_method(tag: &str) -> bool {
    matches!(
        tag,
        "device.configure"
            | "device.list"
            | "device.testHost"
            | "device.easAccount"
            | "device.simlockIdentity"
            | "device.open"
            | "device.close"
            | "device.shutdown"
            | "device.detail"
            | "device.action"
    )
}

pub fn routes() -> Router<Arc<AppState>> {
    [
        "/api/device-hub",
        "/api/device-hub/",
        "/api/device-hub/{*path}",
    ]
    .into_iter()
    .fold(Router::new(), |router, path| {
        router.route(path, any(proxy::handle))
    })
}

/// `ResourceCleanupService.cleanupDevices`: releases the thread's claims, one
/// close per session so a reconnecting host does not keep the other hosts'.
/// The devices stay booted.
pub async fn close_thread(settings: &SettingsStore, thread_id: &str) -> Result<(), String> {
    let devices = devices_for(settings);
    let mut failed = None;
    for session in devices.sessions_of(thread_id).await {
        let payload = json!({
            "threadId": thread_id,
            "hostId": session["hostId"],
            "deviceId": session["deviceId"],
        });
        let reason = match devices.call("device.close", &payload, &[]).await {
            Ok(exit) if proxy::succeeded(&exit) => continue,
            Ok(exit) => exit["cause"][0].to_string(),
            Err(reason) => reason.to_string(),
        };
        failed.get_or_insert(format!("Could not close a device: {reason}"));
    }
    failed.map_or(Ok(()), Err)
}

/// The device state now and every change after it. Asking starts nothing.
pub fn subscribe(state: &AppState) -> (Value, broadcast::Receiver<Value>) {
    devices(state).subscribe()
}

/// How a request ended.
pub enum Reply {
    Success(Value),
    Failure(Value),
    Defect(Value),
}

/// Listing with a retry or an update needs more than reading.
pub fn extra_scope(tag: &str, payload: &Value) -> Option<&'static str> {
    let set = |field: &str| payload[field].as_str().is_some_and(|text| !text.is_empty());
    let inspects = payload["inspectOnly"] == true && !set("updateTool");
    (tag == "device.list" && !inspects && (set("retryHostId") || set("updateTool")))
        .then_some("orchestration:operate")
}

/// The folder the thread works in, which some device hosts need.
pub(crate) fn workspace_root(state: &AppState, thread_id: &str) -> Option<String> {
    let snapshot = Store::open(state.db_path.as_deref()?)
        .ok()?
        .read_shell_snapshot(false)
        .ok()?;
    let find = |list: &str, id: &str| {
        snapshot[list]
            .as_array()?
            .iter()
            .find(|entry| entry["id"] == id)
            .cloned()
    };
    let thread = find("threads", thread_id)?;
    if let Some(path) = thread["worktreePath"].as_str().filter(|p| !p.is_empty()) {
        return Some(path.to_string());
    }
    find("projects", thread["projectId"].as_str()?)?["workspaceRoot"]
        .as_str()
        .map(str::to_string)
}

/// The error each method's contract has room for.
fn unavailable(tag: &str, reason: &str) -> Value {
    match tag {
        "device.easAccount" => json!({ "_tag": "DeviceEasAccountError", "reason": reason }),
        "device.simlockIdentity" => {
            json!({ "_tag": "DeviceSimlockIdentityError", "reason": reason })
        }
        _ => json!({
            "_tag": "DeviceHostUnavailableError",
            "hostId": "local",
            "hostLabel": "This machine",
            "reason": reason,
        }),
    }
}

pub async fn answer(state: &Arc<AppState>, tag: &str, payload: &Value) -> Reply {
    let mut headers = Vec::new();
    if tag == "device.open"
        && let Some(thread) = payload["threadId"].as_str()
    {
        let (state, thread) = (state.clone(), thread.trim().to_string());
        let root = crate::work::heavy(move || workspace_root(&state, &thread))
            .await
            .flatten();
        if let Some(root) = root {
            headers.push(("x-ocean-workspace-root", root));
        }
    }
    let exit = match devices(state).call(tag, payload, &headers).await {
        Ok(exit) => exit,
        Err(reason) => return Reply::Failure(unavailable(tag, reason)),
    };
    if proxy::succeeded(&exit) {
        return Reply::Success(exit["value"].clone());
    }
    let cause = &exit["cause"][0];
    match cause["_tag"].as_str() {
        Some("Fail") => Reply::Failure(cause["error"].clone()),
        _ => Reply::Defect(cause["defect"].clone()),
    }
}
