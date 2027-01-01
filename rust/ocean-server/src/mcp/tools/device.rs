//! The device tools. Node's own handlers answer them in the device helper, which
//! holds the devices; who may call is decided here.

use serde_json::{Value, json};

use super::{
    Call,
    context::{self, text},
    helper_call,
};
use crate::device;

pub(super) const NAMES: [&str; 4] = [
    "device_list",
    "device_open",
    "device_close",
    "device_screenshot",
];

/// The result's fields, or why the call is refused.
pub(super) async fn run(call: &Call<'_>, name: &str, arguments: &str) -> Result<String, String> {
    let devices = device::devices(call.state);
    let mut payload = json!({
        "name": name,
        "arguments": arguments,
        "caller": helper_call::caller(call)?,
        "deviceAccess": call.caller.capabilities.contains("device"),
        "holders": holders(call, devices.holders().await)?,
    });
    if let Some(root) = device::workspace_root(call.state, &call.caller.thread_id) {
        payload["workspaceRoot"] = json!(root);
    }
    let exit = devices.call("worker.tool", &payload, &[]).await?;
    let value = &exit["value"];
    if let Some(result) = value["result"].as_str() {
        return helper_call::fields(result);
    }
    Err(value["error"]["message"]
        .as_str()
        .unwrap_or("The device helper could not answer.")
        .to_string())
}

/// What `device_open` reads of the threads holding a device. Taken at the call;
/// Node reads them again under the device's lock.
fn holders(call: &Call<'_>, threads: Vec<String>) -> Result<Vec<Value>, String> {
    let mut holders = Vec::new();
    for thread_id in threads {
        let Some(shell) = context::shell(call, &thread_id).map_err(|failure| failure.message)?
        else {
            continue;
        };
        let run = text(&shell, "activeRunId");
        holders.push(json!({
            "id": thread_id,
            "title": text(&shell, "title"),
            "activeRunId": (!run.is_empty()).then_some(run),
            "pendingBackgroundTasks": shell["pendingBackgroundTasks"]
                .as_array()
                .cloned()
                .unwrap_or_default(),
        }));
    }
    Ok(holders)
}
