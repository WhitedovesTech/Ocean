//! Who is calling and which thread a call names, as Node's `threadAccess` reads
//! them.

use ocean_orchestrator::time;
use serde_json::{Value, json};

use super::Call;
use crate::{
    agent_access,
    chat::Chat,
    mcp::reply::Failure,
    storage::{Store, ThreadLocation},
};

pub(super) fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}

/// A string argument, trimmed as Node's decoding trims it.
pub(super) fn argument<'a>(arguments: &'a Value, key: &str) -> Option<&'a str> {
    arguments[key].as_str().map(str::trim)
}

pub(super) fn store(call: &Call<'_>) -> Result<Store, Failure> {
    call.state
        .db_path
        .as_deref()
        .and_then(|path| Store::open(path).ok())
        .ok_or_else(unavailable)
}

pub(super) fn chat<'a>(call: &Call<'a>) -> Result<&'a Chat, Failure> {
    call.state.chat.as_ref().ok_or_else(unavailable)
}

pub(super) fn unavailable() -> Failure {
    Failure::failed("Unable to read the thread.")
}

/// The shells of these threads, or of every thread, that are not deleted.
pub(super) fn shells(
    call: &Call<'_>,
    ids: Option<&[String]>,
    location: ThreadLocation,
) -> Result<Vec<Value>, Failure> {
    store(call)?
        .read_thread_shells_in_location(ids, false, location)
        .map_err(|_| unavailable())
}

pub(super) fn shell(call: &Call<'_>, thread_id: &str) -> Result<Option<Value>, Failure> {
    Ok(shells(call, Some(&[thread_id.to_string()]), ThreadLocation::Any)?.pop())
}

pub(super) fn now_ms(call: &Call<'_>) -> i64 {
    let _ = call;
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| i64::try_from(since.as_millis()).unwrap_or(0))
}

pub(super) fn epoch_ms(value: &Value) -> Option<i64> {
    value.as_str().and_then(time::parse_iso_utc_ms)
}

/// The calling thread's own shell.
pub(super) fn caller(call: &Call<'_>) -> Result<Value, Failure> {
    shell(call, &call.caller.thread_id)?.ok_or_else(|| {
        Failure::orchestrator("thread_not_found", "The calling thread was not found.")
    })
}

/// Node's `isLiveCallerShell`: a write needs the caller's own run under way.
pub(super) fn assert_live(call: &Call<'_>, caller: &Value) -> Result<(), Failure> {
    let instance = call.caller.instance_id.as_str();
    let background = caller["pendingBackgroundTasks"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|task| task["kind"] == "subagent" && task["providerInstanceId"] == instance);
    let live = caller["archivedAt"].is_null()
        && caller["providerInstanceId"] == instance
        && (caller["activeRunId"].is_string() || background);
    live.then_some(()).ok_or_else(|| {
        Failure::orchestrator(
            "parent_not_active",
            "The calling provider no longer owns an active thread run.",
        )
    })
}

/// How broad a runtime mode is; `None` for one this server does not know.
pub(super) fn rank(mode: &str) -> Option<u8> {
    match mode {
        "approval-required" => Some(0),
        "auto-accept-edits" => Some(1),
        "auto" => Some(2),
        "full-access" => Some(3),
        _ => None,
    }
}

/// Whether `mode` is no broader than `limit`. An unknown mode is within none,
/// and nothing is within it.
pub(super) fn within(mode: &str, limit: &str) -> bool {
    matches!((rank(mode), rank(limit)), (Some(mode), Some(limit)) if mode <= limit)
}

/// A caller may not change a thread that runs with more than it has itself.
pub(super) fn assert_within(caller: &Value, target: &Value) -> Result<(), Failure> {
    let runtime = match (
        rank(text(caller, "runtimeMode")),
        rank(text(target, "runtimeMode")),
    ) {
        (Some(caller_rank), Some(target_rank)) => target_rank > caller_rank,
        _ => true,
    };
    let interaction =
        text(target, "interactionMode") == "default" && text(caller, "interactionMode") == "plan";
    if !runtime && !interaction {
        return Ok(());
    }
    let code = if runtime {
        "runtime_mode_escalation_denied"
    } else {
        "interaction_mode_escalation_denied"
    };
    Err(Failure::orchestrator(
        code,
        format!(
            "Thread \"{}\" runs in {}/{}, above this caller's {}/{} limit. For linked calls, this limit is also capped by the link's approved access. This call does not create an approval request. Have the user act directly in the target thread through an authorized client.",
            text(target, "id"),
            text(target, "runtimeMode"),
            text(target, "interactionMode"),
            text(caller, "runtimeMode"),
            text(caller, "interactionMode"),
        ),
    ))
}

/// Node's `writesEnvironment`: a live caller that may do anything.
pub(super) fn writes_environment(call: &Call<'_>) -> Result<Value, Failure> {
    let caller = caller(call)?;
    assert_live(call, &caller)?;
    if !agent_access::full_access(call.state, &caller) {
        return Err(Failure::orchestrator(
            "capability_denied",
            "Changing projects or environment settings needs a live full-access/default calling thread or a full-access client.",
        ));
    }
    Ok(caller)
}

/// The thread a call names, else the caller's own, which must exist.
pub(super) fn target(call: &Call<'_>, arguments: &Value) -> Result<Value, Failure> {
    let id = argument(arguments, "threadId").unwrap_or(&call.caller.thread_id);
    shell(call, id)?
        .filter(|shell| shell["deletedAt"].is_null())
        .map_or_else(|| Err(not_found(call, id, "The thread was not found.")), Ok)
}

/// Node's `threadNotFound`. It leaves out the hint about linked environments,
/// as Node does where a policy has them off: none can be reached here yet.
pub(super) fn not_found(call: &Call<'_>, id: &str, message: &str) -> Failure {
    let environment = call.mcp.environment_id.as_str();
    if id == environment {
        return Failure::orchestrator(
            "thread_not_found",
            format!(
                "`{id}` is this environment's id, not a thread id. In `ocean-thread://v2/<environmentId>/<threadId>`, pass the final segment as `threadId`."
            ),
        );
    }
    let linked = id
        .contains(&format!("ocean-thread://v2/{environment}/"))
        .then(|| id.rsplit('/').next().unwrap_or_default())
        .map(|last| last.trim_end_matches([')', '>']))
        .filter(|last| matches!(shell(call, last), Ok(Some(_))));
    Failure::orchestrator(
        "thread_not_found",
        match linked {
            Some(thread) => {
                format!("`{id}` is a thread link, not a thread id. Pass `{thread}` instead.")
            }
            None => message.to_string(),
        },
    )
}

/// Node's `writesThreads`: a live caller, and no named thread that runs with
/// more than the caller has.
pub(super) fn guard_threads(call: &Call<'_>, ids: &[Option<&str>]) -> Result<(), Failure> {
    let caller = caller(call)?;
    assert_live(call, &caller)?;
    for id in ids.iter().flatten() {
        if *id != call.caller.thread_id
            && let Some(other) = shell(call, id)?.filter(|shell| shell["deletedAt"].is_null())
        {
            assert_within(&caller, &other)?;
        }
    }
    Ok(())
}

/// The thread a write acts on, once the caller may.
pub(super) fn writable_thread(call: &Call<'_>, arguments: &Value) -> Result<Value, Failure> {
    guard_threads(call, &[argument(arguments, "threadId")])?;
    target(call, arguments)
}

/// A field the chosen action needs; `null` counts as given.
pub(super) fn required<'a>(arguments: &'a Value, name: &str) -> Result<&'a Value, Failure> {
    arguments
        .get(name)
        .ok_or_else(|| Failure::invalid(format!("This action needs `{name}`.")))
}

/// Runs a command as Node's tools do, under an id of this server's own.
pub(super) fn dispatch(call: &Call<'_>, mut command: Value) -> Result<Value, Failure> {
    if command["commandId"].is_null() {
        command["commandId"] = json!(format!("mcp:{}", uuid::Uuid::new_v4()));
    }
    let chat = chat(call)?;
    let outcome = chat.engine.dispatch(command).map_err(|error| {
        let message = error.to_string();
        let cut: String = message.chars().take(1_000).collect();
        Failure::failed(cut)
    })?;
    Ok(json!({ "sequence": outcome.receipt.result_sequence }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn within_refuses_unknown_modes() {
        assert!(within("auto", "full-access"));
        assert!(!within("full-access", "future-mode"));
        assert!(!within("future-mode", "full-access"));
        assert!(!within("", ""));
    }

    #[test]
    fn assert_within_fails_closed_for_unknown_runtime_mode() {
        let full = json!({ "runtimeMode": "full-access", "interactionMode": "default" });
        let unknown = json!({ "runtimeMode": "future-mode", "interactionMode": "default" });
        let missing = json!({ "interactionMode": "default" });
        assert!(assert_within(&unknown, &full).is_err());
        assert!(assert_within(&missing, &full).is_err());
        assert!(assert_within(&full, &unknown).is_err());
        assert!(assert_within(&full, &full).is_ok());
    }
}
