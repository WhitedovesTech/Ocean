//! `requeueUnreadSteers`: a steer the provider never said it read is placed
//! again once its run has ended, as a queued follow-up. After Stop it is
//! cancelled with a notice instead.

use serde_json::{Value, json};

use crate::{
    Emitter, Env, Plan, Refusal, State, emit::Meta, ids, not_supported, rules::*, state::Table,
};

/// What placing a thread's unread steers takes.
#[derive(Debug, Default)]
pub struct UnreadSteers {
    /// Notices for steers Stop dropped, each a commit of its own.
    pub notices: Vec<Plan>,
    /// The follow-up sends, earlier places first.
    pub follow_ups: Vec<Value>,
}

struct Placed {
    after_run_ordinal: i64,
    ordinal: i64,
    command: Value,
}

/// `run_ids` narrows the search to the runs that just ended.
pub fn unread_steers(
    state: &dyn State,
    thread_id: &str,
    run_ids: Option<&[&str]>,
    env: &mut Env<'_>,
) -> Result<UnreadSteers, Refusal> {
    let items = state.rows(thread_id, Table::TurnItems)?;
    let unread: Vec<&Value> = items
        .iter()
        .filter(|item| {
            text(item, "status") == "pending"
                && run_ids.is_none_or(|ids| ids.contains(&text(item, "runId")))
                && match text(item, "type") {
                    "user_message" => matches!(
                        text(item, "inputIntent"),
                        "steer" | "promoted_queued_to_steer"
                    ),
                    "notification" => item.get("source").is_some_and(|source| {
                        text(source, "kind") == "system" && set(source, "launchedThreadId")
                    }),
                    _ => false,
                }
        })
        .collect();
    let mut result = UnreadSteers::default();
    if unread.is_empty() {
        return Ok(result);
    }
    if unread
        .iter()
        .any(|item| text(item, "type") == "notification")
    {
        return Err(not_supported("an unread launch notice"));
    }
    let runs = state.rows(thread_id, Table::Runs)?;
    let messages = state.rows(thread_id, Table::Messages)?;
    let mut placed = Vec::new();
    for item in unread {
        let item_id = text(item, "id");
        let (Some(run), Some(message)) = (
            by_id(&runs, text(item, "runId")),
            messages
                .iter()
                .find(|message| ids::user_turn_item(text(message, "id")) == item_id),
        ) else {
            continue;
        };
        let run_id = text(run, "id");
        let message_id = text(message, "id");
        let awaits_capture = hold_run_awaiting_capture(state, runs.clone())?
            .iter()
            .any(|held| text(held, "id") == run_id && is_active_run(held));
        if text(message, "runId") != run_id || is_active_run(run) || awaits_capture {
            continue;
        }
        if stop_reached_run(state, thread_id, run_id)? {
            result
                .notices
                .push(notice(env, thread_id, run, item, message));
            continue;
        }
        let steer = state.first_steer(thread_id, message_id)?;
        let steer = steer.as_ref();
        let sent_after = steer
            .and_then(|steer| steer.get("steerFollowUpAfterRunOrdinal"))
            .and_then(Value::as_i64)
            .unwrap_or_else(|| {
                runs.iter()
                    .map(|run| int(run, "ordinal"))
                    .max()
                    .unwrap_or(0)
            });
        let after_run_ordinal = runs
            .iter()
            .filter(|run| text(run, "userMessageId") == message_id)
            .map(|run| int(run, "ordinal") - 1)
            .fold(sent_after, i64::min)
            .max(0);
        let mut command = json!({
            "type": "message.dispatch",
            "commandId": format!("command:unread-steer:{run_id}:{message_id}"),
            "threadId": thread_id,
            "messageId": message_id,
            "steerFollowUpOfRunId": run_id,
            "steerFollowUpAfterRunOrdinal": after_run_ordinal,
            "text": message["text"],
            "attachments": message["attachments"],
            "dispatchMode": { "type": "queue_after_active" },
        });
        if !flag(message, "followsThreadSelection") {
            command["modelSelection"] = steer
                .and_then(|steer| steer.get("modelSelection"))
                .unwrap_or(&run["modelSelection"])
                .clone();
        }
        for key in [
            "context",
            "delegatedCompletion",
            "notification",
            "createdBy",
            "creationSource",
            "scheduledTaskId",
            "senderThreadId",
            "linkedSender",
        ] {
            if let Some(value) = message.get(key) {
                command[key] = value.clone();
            }
        }
        placed.push(Placed {
            after_run_ordinal,
            ordinal: int(item, "ordinal"),
            command,
        });
    }
    placed.sort_by_key(|placed| (placed.after_run_ordinal, placed.ordinal));
    result.follow_ups = placed.into_iter().map(|placed| placed.command).collect();
    Ok(result)
}

fn notice(env: &mut Env<'_>, thread_id: &str, run: &Value, item: &Value, message: &Value) -> Plan {
    let now = env.now_iso();
    let run_id = text(run, "id");
    let meta = Meta {
        run_id: Some(run_id),
        node_id: opt_text(item, "nodeId"),
        provider_instance_id: opt_text(run, "providerInstanceId"),
        driver: None,
    };
    let mut emit = Emitter::new("");
    let mut cancelled = item.clone();
    cancelled["status"] = json!("cancelled");
    cancelled["completedAt"] = json!(now);
    cancelled["updatedAt"] = json!(now);
    emit.event(env, "turn-item.updated", thread_id, meta.clone(), cancelled);
    let body = format!(
        "The agent did not confirm reading your steer before Stop. It may not have been delivered. Resend it if needed: \"{}\"",
        text(message, "text")
    );
    emit.event(
        env,
        "turn-item.updated",
        thread_id,
        meta,
        json!({
            "id": ids::run_signal_turn_item(
                run_id,
                &format!("unread-steer:{}", text(message, "id")),
            ),
            "threadId": thread_id,
            "runId": run_id,
            "nodeId": item["nodeId"],
            "providerThreadId": item.get("providerThreadId").cloned().unwrap_or(Value::Null),
            "providerTurnId": item.get("providerTurnId").cloned().unwrap_or(Value::Null),
            "nativeItemRef": null,
            "parentItemId": null,
            "ordinal": item["ordinal"],
            "type": "system_notice",
            "status": "completed",
            "title": "Steer delivery not confirmed",
            "message": body,
            "startedAt": now,
            "completedAt": now,
            "updatedAt": now,
        }),
    );
    emit.finish()
}
