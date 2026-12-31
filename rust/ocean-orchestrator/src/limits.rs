//! What a caller or an administrator's policy does not allow
//! (`DispatchModeLimit.ts`, and the disabled-provider rule). A mode refusal is
//! never recorded, so the same command works once the mode is lowered.

use serde_json::Value;

use crate::{Env, Plan, Refusal, State, rules::*};

/// The runtime and interaction modes a caller may at most use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchModes {
    pub runtime_mode: String,
    pub interaction_mode: String,
}

/// The administrator's `limits.maxRuntimeMode`, which applies to every caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ceiling {
    pub organization: String,
    pub max_runtime_mode: String,
}

fn runtime_rank(mode: &str) -> Option<u8> {
    match mode {
        "approval-required" => Some(0),
        "auto-accept-edits" => Some(1),
        "auto" => Some(2),
        "full-access" => Some(3),
        _ => None,
    }
}

pub(crate) fn above(mode: &str, ceiling: &str) -> bool {
    match (runtime_rank(mode), runtime_rank(ceiling)) {
        (Some(mode_rank), Some(ceiling_rank)) => mode_rank > ceiling_rank,
        _ => true,
    }
}

/// A caller's limit, lowered to the ceiling when it would otherwise go above it.
fn narrowed(env: &Env<'_>) -> Option<DispatchModes> {
    let mut limit = env.caller_limit.clone()?;
    if let Some(ceiling) = &env.settings.ceiling
        && above(&limit.runtime_mode, &ceiling.max_runtime_mode)
    {
        limit.runtime_mode.clone_from(&ceiling.max_runtime_mode);
    }
    Some(limit)
}

/// Which mode of `modes` is above the caller's limit.
fn exceeded(limit: &DispatchModes, runtime: &str, interaction: &str) -> bool {
    let rank = |mode: &str| u8::from(mode != "plan");
    above(runtime, &limit.runtime_mode) || rank(interaction) > rank(&limit.interaction_mode)
}

/// Refuses a caller that may not touch a thread in these modes.
pub(crate) fn refuse_above_caller_limit(
    env: &Env<'_>,
    thread_id: &str,
    runtime_mode: &str,
    interaction_mode: &str,
) -> Result<(), Refusal> {
    match narrowed(env) {
        Some(limit) if exceeded(&limit, runtime_mode, interaction_mode) => {
            Err(Refusal::Unrecorded(format!(
                "Thread {thread_id} now runs in {runtime_mode}/{interaction_mode} mode, above what this caller may change."
            )))
        }
        _ => Ok(()),
    }
}

/// A parked steer is delivered later without the caller's limit, so only a
/// caller allowed any turn may park or rewrite one.
pub(crate) fn forbids_parked_steer(env: &Env<'_>) -> bool {
    narrowed(env).is_some_and(|limit| exceeded(&limit, "full-access", "default"))
}

/// Run by every command before anything else is decided.
pub fn check_caller_limit(
    state: &dyn State,
    command: &Value,
    env: &Env<'_>,
) -> Result<(), Refusal> {
    if env.caller_limit.is_none() {
        return Ok(());
    }
    let Some(thread_id) = crate::command_thread_id(command) else {
        return Ok(());
    };
    match state.thread(thread_id)? {
        Some(thread) if !set(&thread, "deletedAt") => refuse_above_caller_limit(
            env,
            thread_id,
            text(&thread, "runtimeMode"),
            text(&thread, "interactionMode"),
        ),
        _ => Ok(()),
    }
}

fn label(mode: &str) -> &str {
    match mode {
        "approval-required" => "Supervised",
        "auto-accept-edits" => "Auto-accept edits",
        "auto" => "Auto",
        "full-access" => "Full access",
        other => other,
    }
}

fn ceiling_refusal(ceiling: &Ceiling, turn: bool) -> Refusal {
    let limit = format!(
        "{} limits threads to {}.",
        ceiling.organization,
        label(&ceiling.max_runtime_mode)
    );
    Refusal::Unrecorded(if turn {
        format!("{limit} Switch this thread's mode to continue.")
    } else {
        limit
    })
}

/// A turn cannot be resolved for a thread above the ceiling.
pub(crate) fn refuse_turn_above_ceiling(env: &Env<'_>, runtime_mode: &str) -> Result<(), Refusal> {
    match &env.settings.ceiling {
        Some(ceiling) if above(runtime_mode, &ceiling.max_runtime_mode) => {
            Err(ceiling_refusal(ceiling, true))
        }
        _ => Ok(()),
    }
}

/// Refuses a plan that would create a thread in, switch it to, or run a turn in
/// a mode above the ceiling. Lowering a mode stays open: it is how a user gets
/// back under.
pub(crate) fn refuse_above_ceiling(
    state: &dyn State,
    plan: &Plan,
    env: &Env<'_>,
) -> Result<(), Refusal> {
    let Some(ceiling) = &env.settings.ceiling else {
        return Ok(());
    };
    let mut planned: Vec<(&str, String)> = Vec::new();
    for event in &plan.events {
        let thread_id = event.thread_id.as_str();
        match event.event_type.as_str() {
            "thread.created" | "thread.runtime-mode-updated" => {
                let mode = text(&event.payload, "runtimeMode");
                if above(mode, &ceiling.max_runtime_mode) {
                    return Err(ceiling_refusal(ceiling, false));
                }
                planned.retain(|(id, _)| *id != thread_id);
                planned.push((thread_id, mode.to_string()));
            }
            "run.created" | "run-attempt.created" => {
                let mode = match planned.iter().find(|(id, _)| *id == thread_id) {
                    Some((_, mode)) => Some(mode.clone()),
                    None => state
                        .thread(thread_id)?
                        .map(|thread| text(&thread, "runtimeMode").to_string()),
                };
                if mode.is_some_and(|mode| above(&mode, &ceiling.max_runtime_mode)) {
                    return Err(ceiling_refusal(ceiling, true));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Whether the machine or the project turned this provider instance off.
pub(crate) fn provider_disabled(env: &Env<'_>, project_id: &str, instance_id: &str) -> bool {
    let settings = env.settings;
    let project = settings.project_overrides[project_id]["providerInstances"][instance_id]
        .get("enabled")
        .and_then(Value::as_bool);
    if let Some(enabled) = project {
        return !enabled;
    }
    let Some(instance) = settings.provider_instances.get(instance_id) else {
        return false;
    };
    let driver = text(instance, "driver");
    if driver == "grok" {
        return true;
    }
    let enabled = instance.get("enabled").and_then(Value::as_bool);
    let configured = instance["config"].get("enabled").and_then(Value::as_bool);
    if enabled == Some(false) || configured == Some(false) {
        return true;
    }
    let default = !matches!(
        driver,
        "cursor" | "fx" | "kiro" | "muse" | "pi" | "opencode" | "antigravity"
    );
    !enabled.or(configured).unwrap_or(default)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_modes_and_ceilings_fail_closed() {
        assert!(!above("auto", "full-access"));
        assert!(above("full-access", "auto"));
        assert!(above("future-mode", "full-access"));
        assert!(above("approval-required", "future-ceiling"));
        assert!(above("future-mode", "future-ceiling"));
    }
}
