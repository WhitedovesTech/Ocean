//! A tool that Node's own handler answers in a helper of this server: what the
//! helper is told of the caller, and how its answer is read.

use serde_json::{Value, json};

use super::{
    Call,
    context::{self, text},
};
use crate::{agent_access, mcp::reply::Failure};

pub(super) fn caller(call: &Call<'_>) -> Result<Value, String> {
    let shell =
        context::shell(call, &call.caller.thread_id).map_err(|failure: Failure| failure.message)?;
    let thread = match &shell {
        None => "gone",
        Some(shell) if context::assert_live(call, shell).is_ok() => "live",
        Some(_) => "idle",
    };
    let shell = shell.unwrap_or_default();
    let mode = |key: &str, default: &'static str| {
        let value = text(&shell, key);
        if value.is_empty() {
            default.to_string()
        } else {
            value.to_string()
        }
    };
    let runtime_mode = held(
        mode("runtimeMode", "approval-required"),
        agent_access::ceiling(call.state),
    );
    Ok(json!({
        "environmentId": call.mcp.environment_id,
        "threadId": call.caller.thread_id,
        "providerSessionId": call.caller.credential_id,
        "providerInstanceId": call.caller.instance_id,
        "requestNamespace": call.caller.credential_id,
        "thread": thread,
        "runtimeMode": runtime_mode,
        "interactionMode": mode("interactionMode", "default"),
    }))
}

/// A thread recorded above the administrator's limit reads files no more freely
/// than the limit allows.
fn held(mode: String, ceiling: Option<String>) -> String {
    match ceiling {
        Some(max) if !context::within(&mode, &max) => max,
        _ => mode,
    }
}

/// The fields of the result the helper wrote.
pub(super) fn fields(result: &str) -> Result<String, String> {
    result
        .strip_prefix('{')
        .and_then(|result| result.strip_suffix('}'))
        .map(str::to_string)
        .ok_or_else(|| "The helper's answer is not a result.".to_string())
}

#[cfg(test)]
mod tests {
    use super::held;

    #[test]
    fn a_mode_broader_than_the_limit_is_held_to_it() {
        let limited = |mode: &str, limit: &str| held(mode.to_string(), Some(limit.to_string()));
        assert_eq!(limited("auto", "approval-required"), "approval-required");
        assert_eq!(limited("auto", "auto-accept-edits"), "auto-accept-edits");
        assert_eq!(limited("full-access", "auto"), "auto");
        assert_eq!(limited("future-mode", "auto"), "auto");
        assert_eq!(limited("approval-required", "auto"), "approval-required");
        assert_eq!(held("auto".to_string(), None), "auto");
    }
}
