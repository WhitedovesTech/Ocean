//! `ProviderSwitchService` and `ProviderSessionTransitionPolicy`: what a new
//! model or provider means for a thread's sessions, and the two commands that
//! change it.

use serde_json::{Value, json};

use crate::{
    Emitter, Env, Refusal, State, StateError, emit::Meta, not_supported, rejected, rules::*,
    state::Table,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Transition {
    Reuse,
    SwitchModelInSession,
    RestartAndResume,
    CreateWithHandoff,
}

pub(crate) struct SwitchPlan {
    pub instance_changed: bool,
    /// Live sessions the thread must let go of.
    pub release: Vec<String>,
    /// Another account of the same provider, which resumes the native thread.
    pub restarts_and_resumes: bool,
}

fn live(session: &Value) -> bool {
    !matches!(text(session, "status"), "stopped" | "error")
}

/// The thread lets go of `session`, and the effect ends it.
pub(crate) fn detach(
    env: &mut Env<'_>,
    emit: &mut Emitter,
    thread_id: &str,
    session: &Value,
    reason: &str,
    now: &str,
) {
    let session_id = text(session, "id");
    emit.event(
        env,
        "provider-session.detached",
        thread_id,
        Meta::provider(text(session, "providerInstanceId")).driver(text(session, "driver")),
        json!({ "providerSessionId": session_id, "detachedAt": now, "reason": reason }),
    );
    emit.effect(
        thread_id,
        session_id,
        json!({
            "type": "provider-session.detach",
            "providerSessionId": session_id,
            "detail": reason,
        }),
    );
}

/// `ProviderSwitchService.plan` for the thread's move to `target`.
pub(crate) fn plan(
    state: &dyn State,
    env: &Env<'_>,
    thread: &Value,
    target: &Value,
) -> Result<SwitchPlan, Refusal> {
    let thread_id = text(thread, "id");
    let current = &thread["modelSelection"];
    let current_id = text(current, "instanceId");
    let target_id = text(target, "instanceId");
    let instance_changed = current_id != target_id;
    let current_instance = env.providers.get(current_id);
    let sessions = state.rows(thread_id, Table::ProviderSessions)?;
    let mut own: Vec<&Value> = sessions
        .iter()
        .filter(|session| text(session, "providerInstanceId") == current_id)
        .collect();
    own.sort_by_key(|session| std::cmp::Reverse(time_ms(session, "updatedAt")));
    let current_session = own.iter().copied().find(|session| live(session));
    let has_native_thread = state
        .rows(thread_id, Table::ProviderThreads)?
        .iter()
        .any(|provider| {
            text(provider, "id") == text(thread, "activeProviderThreadId")
                && text(provider, "providerInstanceId") == current_id
                && set(provider, "nativeThreadRef")
        });
    let Some(target_instance) = env.providers.get(target_id).filter(|info| info.enabled) else {
        return Err(rejected("The target provider instance is unavailable."));
    };
    let selection_changed = !model_selections_equal(current, target);
    let started = current_session.is_some() || has_native_thread;
    let transition = match current_instance.filter(|_| started) {
        None => Transition::CreateWithHandoff,
        Some(current_instance)
            if current_instance.driver != target_instance.driver
                || current_instance.continuation_key != target_instance.continuation_key =>
        {
            Transition::CreateWithHandoff
        }
        Some(current_instance) => {
            // These adapters change their selection with the next turn.
            if selection_changed
                && !instance_changed
                && !matches!(
                    current_instance.driver.as_str(),
                    "codex" | "claudeAgent" | "opencode" | "antigravity"
                )
            {
                return Err(not_supported(format!(
                    "a model change for the {} provider",
                    current_instance.driver
                )));
            }
            // Runtime mode, interaction mode and workspace are the thread's on
            // both sides, so only the instance and the selection can differ.
            if instance_changed {
                Transition::RestartAndResume
            } else if selection_changed {
                Transition::SwitchModelInSession
            } else {
                Transition::Reuse
            }
        }
    };
    let release = sessions
        .iter()
        .filter(|session| live(session))
        .filter(|session| match transition {
            // Only the replaced session; peers can serve other bindings.
            Transition::RestartAndResume => {
                current_session.is_some_and(|current| current["id"] == session["id"])
            }
            Transition::CreateWithHandoff => text(session, "providerInstanceId") != target_id,
            Transition::Reuse | Transition::SwitchModelInSession => false,
        })
        .map(|session| text(session, "id").to_string())
        .collect();
    Ok(SwitchPlan {
        instance_changed,
        release,
        restarts_and_resumes: transition == Transition::RestartAndResume,
    })
}

/// `thread.model-selection.set` and `provider.switch`.
pub(crate) fn select(
    state: &dyn State,
    command: &Value,
    command_type: &str,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    let thread_id = text(command, "threadId");
    let selection = &command["modelSelection"];
    let target_id = text(selection, "instanceId");
    let Some(thread) = state.thread(thread_id)? else {
        return Err(rejected(format!(
            "No orchestration projection exists for thread {thread_id}."
        )));
    };
    if set(&thread, "deletedAt") {
        return Err(rejected(format!("Thread {thread_id} is deleted.")));
    }
    if env.providers.get(target_id).is_none() {
        return Err(rejected(if target_id == "grok" {
            "The legacy Grok Build ACP integration was retired. Choose another provider to continue."
                .to_string()
        } else {
            format!("No orchestration provider adapter is registered for {target_id}.")
        }));
    }
    let plan = plan(state, env, &thread, selection)?;
    let moves = plan.instance_changed || !plan.release.is_empty();
    if moves {
        if let Some(request) = opt_text(&thread, "rollbackRequestId")
            && state.command_has_unsettled_effect(request)?
        {
            return Err(rejected(
                "Wait for the thread to finish rewinding before changing providers.",
            ));
        }
        let runs = hold_run_awaiting_capture(state, state.rows(thread_id, Table::Runs)?)?;
        if runs.iter().any(is_active_run) {
            return Err(rejected(format!(
                "Thread {thread_id} has an active turn. Wait for it to finish, then retry the provider selection change."
            )));
        }
    }
    let sessions = state.rows(thread_id, Table::ProviderSessions)?;
    let detached: Vec<&Value> = sessions
        .iter()
        .filter(|session| live(session) && plan.release.iter().any(|id| id == text(session, "id")))
        .collect();
    // Releasing a process ends the background work it still runs.
    if detached
        .iter()
        .any(|session| session_is_busy(env, session, thread_id))
    {
        return Err(rejected(
            "The current session is still running background agents or commands, and this change would end them. Wait for them to finish, or press Stop, then try again.",
        ));
    }
    // A running turn's session hears of the change now, if it can take it.
    let applies = if command_type == "thread.model-selection.set" && !moves {
        running_turn(state, thread_id)?.filter(|provider_thread| {
            env.live_sessions.iter().any(|session| {
                session.applies_model_selection
                    && session.id == text(provider_thread, "providerSessionId")
            })
        })
    } else {
        None
    };

    let now = env.now_iso();
    let mut updated = thread.clone();
    updated["providerInstanceId"] = json!(target_id);
    updated["modelSelection"] = selection.clone();
    updated["updatedAt"] = json!(now);
    let switched =
        command_type == "provider.switch" || text(&thread, "providerInstanceId") != target_id;
    emit.event(
        env,
        if switched {
            "thread.provider-switched"
        } else {
            "thread.model-selection-updated"
        },
        thread_id,
        Meta::provider(target_id),
        updated,
    );
    for session in detached {
        detach(
            env,
            emit,
            thread_id,
            session,
            "Provider or model selection changed.",
            &now,
        );
    }
    if let Some(provider_thread) = applies {
        let session_id = text(&provider_thread, "providerSessionId");
        emit.effect(
            thread_id,
            "",
            json!({
                "type": "provider-session.apply-model-selection",
                "providerSessionId": session_id,
                "providerThreadId": provider_thread["id"],
                "modelSelection": selection,
            }),
        );
    }
    Ok(())
}

/// `getRunningTurnContext`: the provider thread of the running run, when its
/// provider turn runs too.
pub fn running_turn(state: &dyn State, thread_id: &str) -> Result<Option<Value>, StateError> {
    let runs = state.rows(thread_id, Table::Runs)?;
    let Some(run) = runs
        .iter()
        .filter(|run| text(run, "status") == "running")
        .min_by_key(|run| run["ordinal"].as_i64())
    else {
        return Ok(None);
    };
    let turns = state.rows(thread_id, Table::ProviderTurns)?;
    let running = turns.iter().any(|turn| {
        text(turn, "status") == "running"
            && turn["providerThreadId"] == run["providerThreadId"]
            && turn["runAttemptId"] == run["activeAttemptId"]
            && turn["nodeId"] == run["rootNodeId"]
    });
    if !running {
        return Ok(None);
    }
    Ok(state
        .rows(thread_id, Table::ProviderThreads)?
        .into_iter()
        .find(|provider_thread| provider_thread["id"] == run["providerThreadId"]))
}
