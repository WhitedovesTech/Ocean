//! A send that moves the thread to another provider or first speaks on a fork:
//! the provider thread it uses, what that is told of the conversation, and the
//! sessions it leaves behind.

use std::collections::HashSet;

use serde_json::{Map, Value, json};

use super::{
    Delivery, NewRun, RunRecords, Thread, checkpoint_cwd, copy, legacy_import, model_switch_since,
    object, provider_predates_boundary, started_by_scheduled_fresh_run, work_started_at,
};
use crate::{
    Emitter, Env, Refusal, State,
    emit::Meta,
    fork_history,
    handoff::{self, ForkDelta, HistoryItem, HistoryMode, ProviderHandoff, SideChat},
    ids, not_supported, rejected,
    rules::*,
    state::Table,
    switch,
};

pub(super) fn live(session: &Value) -> bool {
    !matches!(text(session, "status"), "stopped" | "error")
}

/// The thread's own root provider threads of one instance, latest first.
pub(super) fn root_threads<'a>(
    records: &'a Thread,
    instance_id: &str,
    retired: &HashSet<String>,
) -> Vec<&'a Value> {
    let boundary = context_boundary_ordinal(&records.runs, &records.turn_items);
    let mut roots: Vec<&Value> = records
        .provider_threads
        .iter()
        .filter(|candidate| {
            text(candidate, "providerInstanceId") == instance_id
                && text(candidate, "appThreadId") == records.field("id")
                && !set(candidate, "ownerNodeId")
                && !provider_predates_boundary(candidate, boundary)
                && !retired.contains(text(candidate, "id"))
                && !started_by_scheduled_fresh_run(records, candidate)
        })
        .collect();
    roots.sort_by_key(|candidate| {
        std::cmp::Reverse((
            int(candidate, "lastRunOrdinal"),
            time_ms(candidate, "updatedAt"),
        ))
    });
    roots
}

/// `providerThreadsRetiredByCompaction`: threads another one compacted past,
/// which would bring back the history the compaction dropped.
pub(super) fn retired_by_compaction(records: &Thread) -> HashSet<String> {
    let roots: Vec<&Value> = records
        .provider_threads
        .iter()
        .filter(|candidate| {
            text(candidate, "appThreadId") == records.field("id") && !set(candidate, "ownerNodeId")
        })
        .collect();
    let mut retired = HashSet::new();
    let instances: HashSet<&str> = roots
        .iter()
        .map(|root| text(root, "providerInstanceId"))
        .collect();
    if instances.len() < 2 {
        return retired;
    }
    let ordinal_of = |run_id: &str| {
        records
            .runs
            .iter()
            .find(|run| text(run, "id") == run_id)
            .filter(|run| {
                text(run, "status") != "rolled_back"
                    && !is_scheduled_fresh_run(run, &records.turn_items)
            })
            .map(|run| int(run, "ordinal"))
    };
    let mut compacted: Vec<(&str, i64)> = Vec::new();
    for item in &records.turn_items {
        if text(item, "type") != "compaction" || text(item, "status") != "completed" {
            continue;
        }
        let provider_thread = text(item, "providerThreadId");
        if !roots.iter().any(|root| text(root, "id") == provider_thread) {
            continue;
        }
        let Some(ordinal) = ordinal_of(text(item, "runId")) else {
            continue;
        };
        match compacted.iter_mut().find(|(id, _)| *id == provider_thread) {
            Some(entry) => entry.1 = entry.1.max(ordinal),
            None => compacted.push((provider_thread, ordinal)),
        }
    }
    for root in &roots {
        let last = root
            .get("lastRunOrdinal")
            .and_then(Value::as_i64)
            .or_else(|| set(root, "nativeThreadRef").then_some(0));
        let Some(last) = last else { continue };
        if compacted
            .iter()
            .any(|(id, ordinal)| *id != text(root, "id") && *ordinal > last)
        {
            retired.insert(text(root, "id").to_string());
        }
    }
    retired
}

/// Whether a run is part of the conversation a handoff carries.
pub(super) fn is_handoff_source(run: &Value) -> bool {
    match text(run, "status") {
        "completed" | "failed" | "interrupted" => true,
        // A queued request cancelled before it started reached no provider.
        "cancelled" => set(run, "startedAt"),
        _ => false,
    }
}

/// `isDeliveredProviderTurn`.
pub(super) fn delivered(turn: &Value) -> bool {
    turn["promptDropped"] != json!(true)
}

pub(super) fn source_point(
    records: &Thread,
    state: &dyn State,
    run: &Value,
) -> Result<Value, Refusal> {
    let provider_thread = records
        .provider_threads
        .iter()
        .find(|candidate| text(candidate, "id") == text(run, "providerThreadId"));
    let attempt_id = text(run, "activeAttemptId");
    let mut turn: Option<&Value> = None;
    for candidate in &records.provider_turns {
        if text(candidate, "runAttemptId") == attempt_id
            && turn.is_none_or(|latest| int(candidate, "ordinal") > int(latest, "ordinal"))
        {
            turn = Some(candidate);
        }
    }
    if turn.is_none() {
        let attempts = state.rows(records.field("id"), Table::Attempts)?;
        let named = attempts
            .iter()
            .find(|attempt| text(attempt, "id") == attempt_id)
            .map(|attempt| text(attempt, "providerTurnId").to_string());
        turn = named.and_then(|id| {
            records
                .provider_turns
                .iter()
                .find(|candidate| text(candidate, "id") == id)
        });
    }
    let mut point = json!({ "threadId": records.thread["id"], "runId": run["id"] });
    if set(run, "checkpointId") {
        point["checkpointId"] = run["checkpointId"].clone();
    }
    if let Some(native) = provider_thread.filter(|p| set(p, "nativeThreadRef")) {
        point["providerThreadRef"] = native["nativeThreadRef"].clone();
    }
    if let Some(native) = turn.filter(|turn| set(turn, "nativeTurnRef")) {
        point["providerTurnRef"] = native["nativeTurnRef"].clone();
    }
    Ok(point)
}

/// `CommandPolicy.ensureContextHandoff`.
pub(super) fn ensure_context_handoff(
    emit: &Emitter,
    capabilities: &Value,
    instance_id: &str,
    delta: bool,
) -> Result<(), Refusal> {
    let context = &capabilities["context"];
    let detail = if !flag(context, "canConsumeHandoffSummaries") {
        "providerInstanceId cannot consume handoff summaries"
    } else if !flag(context, "acceptsSyntheticUserContext") {
        "providerInstanceId cannot receive synthetic user context"
    } else if delta && !flag(context, "supportsDeltaHandoff") {
        "providerInstanceId does not support delta handoff"
    } else if !delta && !flag(context, "supportsFullThreadHandoff") {
        "providerInstanceId does not support full-thread handoff"
    } else {
        return Ok(());
    };
    Err(rejected(format!(
        "{instance_id} cannot satisfy context_handoff for command {}: {detail}",
        emit.command_id()
    )))
}

/// The thread this one was forked from, as far as the fork needs it.
struct ForkSource {
    transfer: Value,
    thread: Value,
    runs: Vec<Value>,
    attempts: Vec<Value>,
    turns: Vec<Value>,
    sessions: Vec<Value>,
    /// Missing for a side chat opened during the parent's first turn, and
    /// then so are the provider thread and turn.
    run: Option<Value>,
    provider_thread: Option<Value>,
    turn: Option<Value>,
}

/// The thread's fork that no run has taken up yet.
pub(super) fn pending_fork(state: &dyn State, thread_id: &str) -> Result<Option<Value>, Refusal> {
    Ok(state
        .rows(thread_id, Table::ContextTransfers)?
        .into_iter()
        .find(|transfer| {
            text(transfer, "type") == "fork"
                && text(transfer, "targetThreadId") == thread_id
                && text(transfer, "status") == "pending"
        }))
}

/// A run's latest provider turn, or the one its attempt names.
fn turn_of<'a>(turns: &'a [Value], attempts: &[Value], run: &Value) -> Option<&'a Value> {
    let attempt_id = opt_text(run, "activeAttemptId")?;
    let latest = turns
        .iter()
        .filter(|turn| text(turn, "runAttemptId") == attempt_id)
        .max_by_key(|turn| int(turn, "ordinal"));
    latest.or_else(|| {
        let named = attempts
            .iter()
            .find(|attempt| text(attempt, "id") == attempt_id)?;
        let id = opt_text(named, "providerTurnId")?;
        turns.iter().find(|turn| text(turn, "id") == id)
    })
}

fn fork_source(state: &dyn State, transfer: Value, side_chat: bool) -> Result<ForkSource, Refusal> {
    let source_id = text(&transfer, "sourceThreadId").to_string();
    let unresolved = || {
        rejected(format!(
            "Pending fork transfer {} has no resolvable source provider thread.",
            text(&transfer, "id")
        ))
    };
    let thread = state.thread(&source_id)?.ok_or_else(unresolved)?;
    let rows = |table| state.rows(&source_id, table);
    let runs = rows(Table::Runs)?;
    let attempts = rows(Table::Attempts)?;
    let turns = rows(Table::ProviderTurns)?;
    let sessions = rows(Table::ProviderSessions)?;
    let run_id = opt_text(&transfer["sourcePoint"], "runId");
    let run = runs
        .iter()
        .find(|run| Some(text(run, "id")) == run_id)
        .cloned();
    let provider_thread = match &run {
        Some(run) => rows(Table::ProviderThreads)?
            .into_iter()
            .find(|candidate| candidate["id"] == run["providerThreadId"]),
        None => None,
    };
    // Opened during the parent's first turn, the digest is the whole context.
    let without_source = side_chat && run_id.is_none();
    if !without_source && (run.is_none() || provider_thread.is_none()) {
        return Err(unresolved());
    }
    if !set(&transfer, "sourceProviderInstanceId") {
        return Err(rejected(format!(
            "Pending fork transfer {} has no source provider.",
            text(&transfer, "id")
        )));
    }
    let turn = run
        .as_ref()
        .and_then(|run| turn_of(&turns, &attempts, run))
        .cloned();
    Ok(ForkSource {
        transfer,
        thread,
        runs,
        attempts,
        turns,
        sessions,
        run,
        provider_thread,
        turn,
    })
}

/// The source's runs after the fork point, or all of them without one.
fn runs_after(source: &ForkSource) -> Vec<&Value> {
    let through = source
        .run
        .as_ref()
        .map_or(i64::MIN, |run| int(run, "ordinal"));
    source
        .runs
        .iter()
        .filter(|run| int(run, "ordinal") > through)
        .collect()
}

/// `CommandPolicy.decideForkExecution`: whether the provider forks its own
/// conversation, or the new one is told what was said.
fn forks_natively(
    emit: &Emitter,
    source: &ForkSource,
    info_capabilities: &Value,
    instance_id: &str,
) -> Result<bool, Refusal> {
    let (Some(source_run), Some(source_thread)) = (&source.run, &source.provider_thread) else {
        return Ok(false);
    };
    let after = runs_after(source);
    let rolled_back: Vec<&str> = after
        .iter()
        .filter(|run| text(run, "status") == "rolled_back")
        .map(|run| text(run, "id"))
        .collect();
    // A fork from the newest turn forks the session head, which every native
    // fork supports.
    let from_specific_turn = match &source.turn {
        None => !after.is_empty(),
        Some(turn) => source.turns.iter().any(|later| {
            later["providerThreadId"] == turn["providerThreadId"]
                && int(later, "ordinal") > int(turn, "ordinal")
                && !source.attempts.iter().any(|attempt| {
                    text(attempt, "id") == text(later, "runAttemptId")
                        && rolled_back.contains(&text(attempt, "runId"))
                })
        }),
    };
    // Providers can advertise native forks only once a session negotiated them.
    let capabilities = source
        .sessions
        .iter()
        .find(|session| {
            session["id"] == source_thread["providerSessionId"]
                && text(session, "providerInstanceId") == instance_id
        })
        .map_or(info_capabilities, |session| &session["capabilities"]);
    // Without truncation, rolling back a later run swaps in an empty session.
    let lost = !flag(
        &capabilities["checkpointing"],
        "providerCanRollbackConversation",
    ) && !rolled_back.is_empty();
    let boundary = source
        .turn
        .as_ref()
        .is_some_and(|turn| set(turn, "nativeTurnRef"));
    let busy = after.iter().any(|run| is_active_run(run));
    let threads = &capabilities["threads"];
    let busy_allowed = flag(threads, "canForkWhileSourceRunning")
        && (boundary || !flag(&capabilities["turns"], "exposesNativeTurnId"));
    let native = matches!(text(source_run, "status"), "completed" | "waiting")
        && text(&source.transfer, "sourceProviderInstanceId") == instance_id
        && text(&source_thread["nativeThreadRef"], "strength") == "strong"
        && !lost
        && (!busy || busy_allowed)
        && flag(threads, "canForkThread")
        && (!from_specific_turn || flag(threads, "canForkFromTurn"))
        && text(&capabilities["identity"], "nativeThreadIds") == "strong";
    if !native {
        ensure_context_handoff(emit, info_capabilities, instance_id, false)?;
    }
    Ok(native)
}

/// The merge-backs waiting for this thread's next message.
pub(super) fn pending_merge_backs(
    state: &dyn State,
    thread_id: &str,
) -> Result<Vec<Value>, Refusal> {
    Ok(state
        .rows(thread_id, Table::ContextTransfers)?
        .into_iter()
        .filter(|transfer| {
            text(transfer, "type") == "merge_back"
                && text(transfer, "targetThreadId") == thread_id
                && text(transfer, "status") == "pending"
        })
        .collect())
}

/// What the badge of a handoff is made of.
pub(super) struct HandoffItem<'a> {
    pub thread_id: &'a str,
    pub run_id: &'a str,
    pub root_node_id: &'a str,
    pub ordinal: i64,
    pub provider_thread_id: &'a str,
    pub shown: &'a Value,
    pub title: &'a str,
    /// The runs whose history it carries.
    pub covered: &'a [&'a Value],
    /// Who it comes from when no run does.
    pub from_instance: Option<&'a str>,
    pub instance_id: &'a str,
    pub to_model: &'a Value,
    pub now: &'a str,
}

/// The turn item that shows a handoff in the timeline.
pub(super) fn handoff_item(item: HandoffItem<'_>) -> Value {
    // Each instance and selection it covers, once.
    let mut instances: Vec<Value> = Vec::new();
    let mut selections: Vec<(String, Value)> = Vec::new();
    for run in item.covered {
        if !instances.contains(&run["providerInstanceId"]) {
            instances.push(run["providerInstanceId"].clone());
        }
        let selection = &run["modelSelection"];
        let key = format!(
            "{}\0{}",
            text(selection, "instanceId"),
            text(selection, "model")
        );
        match selections.iter_mut().find(|(seen, _)| *seen == key) {
            Some(entry) => entry.1 = selection.clone(),
            None => selections.push((key, selection.clone())),
        }
    }
    if instances.is_empty() {
        instances.extend(item.from_instance.map(Value::from));
    }
    let shown = item.shown;
    json!({
        "id": ids::run_signal_turn_item(
            item.run_id,
            &format!("context-handoff:{}", text(shown, "id")),
        ),
        "threadId": item.thread_id,
        "runId": item.run_id,
        "nodeId": item.root_node_id,
        "providerThreadId": item.provider_thread_id,
        "providerTurnId": null,
        "nativeItemRef": null,
        "parentItemId": null,
        "ordinal": item.ordinal * 100 - 1,
        "status": "completed",
        "title": item.title,
        "startedAt": item.now,
        "completedAt": item.now,
        "updatedAt": item.now,
        "type": "handoff",
        "contextHandoffId": shown["id"],
        "fromProviderThreadIds": shown["fromProviderThreadIds"],
        "toProviderThreadId": shown["toProviderThreadId"],
        "fromProviderInstanceIds": instances,
        "toProviderInstanceId": item.instance_id,
        "fromModelSelections": selections.into_iter().map(|(_, s)| s).collect::<Vec<_>>(),
        "toModel": item.to_model,
        "strategy": shown["strategy"],
        "summary": shown["summaryText"],
    })
}

struct MergeBack<'a> {
    transfer: &'a Value,
    thread_id: &'a str,
    run_id: &'a str,
    provider_thread_id: &'a str,
    instance_id: &'a str,
    capabilities: &'a Value,
    now: &'a str,
    token_cap: i64,
}

struct Merged {
    handoff: Value,
    transfer: Value,
    transfer_id: Value,
    /// The source run merged back.
    run: Value,
}

/// What the fork being merged back tells its parent.
fn merge_back(
    state: &dyn State,
    env: &mut Env<'_>,
    emit: &Emitter,
    merge: MergeBack<'_>,
) -> Result<Merged, Refusal> {
    let source_id = text(merge.transfer, "sourceThreadId");
    let runs = state.rows(source_id, Table::Runs)?;
    let attempts = state.rows(source_id, Table::Attempts)?;
    let run_id = opt_text(&merge.transfer["sourcePoint"], "runId");
    let Some(run) = runs.iter().find(|run| Some(text(run, "id")) == run_id) else {
        return Err(rejected(format!(
            "Pending merge-back transfer {} has no resolvable source run.",
            text(merge.transfer, "id")
        )));
    };
    let provider_thread = state
        .rows(source_id, Table::ProviderThreads)?
        .into_iter()
        .find(|candidate| candidate["id"] == run["providerThreadId"]);
    let Some(provider_thread) = provider_thread else {
        return Err(rejected(format!(
            "Pending merge-back transfer {} has no resolvable source provider thread.",
            text(merge.transfer, "id")
        )));
    };
    ensure_context_handoff(emit, merge.capabilities, merge.instance_id, true)?;
    let items = fork_history::delta(state, source_id, &runs, &attempts, int(run, "ordinal"))?;
    let from = text(run, "providerInstanceId");
    let handoff = handoff::fork_delta(ForkDelta {
        id: handoff::handoff_id(&env.ids.uuid_v4(), merge.thread_id, from, merge.instance_id),
        source_thread_id: source_id,
        target_thread_id: merge.thread_id,
        target_run_id: merge.run_id,
        transfer_id: merge.transfer["id"].clone(),
        from_provider_thread_ids: vec![provider_thread["id"].clone()],
        to_provider_thread_id: merge.provider_thread_id,
        covered: fork_history::covered_ordinals(&runs, items.iter()),
        items: &items,
        created_at: merge.now,
        token_cap: merge.token_cap,
    });
    Ok(Merged {
        handoff,
        transfer_id: merge.transfer["id"].clone(),
        transfer: merge.transfer.clone(),
        run: run.clone(),
    })
}

struct SideChatTarget<'a> {
    thread_id: &'a str,
    run_id: &'a str,
    provider_thread_id: &'a str,
    instance_id: &'a str,
    now: &'a str,
}

/// The note a side chat's first turn carries: what the parent did since.
fn side_chat_handoff(
    state: &dyn State,
    env: &mut Env<'_>,
    source: &ForkSource,
    target: SideChatTarget<'_>,
) -> Result<Value, Refusal> {
    let parent = text(&source.thread, "id");
    // Queued messages have not reached the main thread yet.
    let mut run_ids: Vec<Option<&str>> = runs_after(source)
        .iter()
        .filter(|run| !matches!(text(run, "status"), "queued" | "rolled_back"))
        .map(|run| Some(text(run, "id")))
        .collect();
    let without_source = source.run.is_none();
    if without_source && text(&source.thread, "historyOrigin") == "v1_import" {
        run_ids.push(None);
    }
    let inherited = if without_source {
        fork_history::inherited(state, &source.thread, HistoryMode::All)?
    } else {
        Vec::new()
    };
    let digest = fork_history::digest(state, parent, &source.runs, &source.attempts, &run_ids)?;
    let mut lines: Vec<String> = inherited
        .iter()
        .filter_map(HistoryItem::item)
        .filter_map(handoff::summarize_item)
        .collect();
    lines.extend(digest.iter().map(|(_, line)| line.clone()));
    let digest_items: Vec<HistoryItem> = digest
        .iter()
        .map(|(run_id, _)| HistoryItem::Unread {
            id: String::new(),
            run_id: run_id.clone(),
            ordinal: 0,
        })
        .collect();
    let covered =
        fork_history::covered_ordinals(&source.runs, inherited.iter().chain(&digest_items));
    let from = opt_text(&source.transfer, "sourceProviderInstanceId").unwrap_or(target.instance_id);
    Ok(handoff::side_chat_context(SideChat {
        id: handoff::handoff_id(
            &env.ids.uuid_v4(),
            target.thread_id,
            from,
            target.instance_id,
        ),
        thread_id: target.thread_id,
        parent_thread_id: parent,
        target_run_id: target.run_id,
        transfer_id: source.transfer["id"].clone(),
        to_provider_thread_id: target.provider_thread_id,
        covered,
        lines: &lines,
        created_at: target.now,
    }))
}

pub(super) fn start(
    state: &dyn State,
    env: &mut Env<'_>,
    emit: &mut Emitter,
    records: &Thread,
    new: NewRun<'_>,
    active: Option<&Value>,
) -> Result<(), Refusal> {
    let thread_id = new.thread_id;
    let instance_id = text(new.selection, "instanceId").to_string();
    let now = new.now;
    let is_side_chat = flag(&records.thread["lineage"], "sideChat");
    let fork = pending_fork(state, thread_id)?
        .map(|transfer| fork_source(state, transfer, is_side_chat))
        .transpose()?;
    let side_chat = fork.is_some() && is_side_chat;
    let switching = active.filter(|active| text(active, "providerInstanceId") != instance_id);
    let merges = pending_merge_backs(state, thread_id)?;
    if merges
        .iter()
        .any(|transfer| transfer["sourceThreadId"] != merges[0]["sourceThreadId"])
    {
        return Err(rejected(format!(
            "Thread {thread_id} has pending merge-back transfers from multiple forks."
        )));
    }
    // The newest is the one applied.
    let merge = merges
        .iter()
        .enumerate()
        .max_by_key(|(at, transfer)| (time_ms(transfer, "updatedAt"), *at))
        .map(|(_, transfer)| transfer);
    let run = RunRecords::new(thread_id, &records.runs);
    let boundary = context_boundary_ordinal(&records.runs, &records.turn_items);
    let latest_completed = records
        .runs
        .iter()
        .rfind(|run| text(run, "status") == "completed");
    let latest_source = records.runs.iter().rfind(|run| is_handoff_source(run));

    // Account overlays share native history, so the move is classified from
    // the instance that owns the native thread.
    let plan = switching
        .map(|active| {
            let mut owned = records.thread.clone();
            owned["modelSelection"]["instanceId"] = active["providerInstanceId"].clone();
            switch::plan(state, env, &owned, new.selection)
        })
        .transpose()?;
    let resumes_across = plan.as_ref().is_some_and(|plan| plan.restarts_and_resumes)
        && switching.is_some_and(|active| set(active, "nativeThreadRef"));

    let shared = |session: &Value| {
        flag(
            &session["capabilities"]["sessions"],
            "supportsMultipleProviderThreadsPerSession",
        )
    };
    let mut detached: Vec<&Value> = Vec::new();
    for session in &records.provider_sessions {
        let Some(plan) = plan.as_ref() else { break };
        if !live(session) || !plan.release.iter().any(|id| id == text(session, "id")) {
            continue;
        }
        let busy = env
            .live_sessions
            .iter()
            .find(|open| open.id == text(session, "id"))
            .is_some_and(|open| {
                if shared(session) {
                    open.busy_threads.iter().any(|id| id == thread_id)
                } else {
                    open.busy
                }
            });
        if busy {
            // A handoff starts its own session, so the busy one stays up.
            if !plan.restarts_and_resumes {
                continue;
            }
            return Err(rejected(
                "The previous provider is still running background agents or commands, and switching would end them. Wait for them to finish, or press Stop, then send the message again.",
            ));
        }
        detached.push(session);
    }

    let info = env
        .providers
        .get(&instance_id)
        .ok_or_else(|| not_supported("a provider instance that is not registered"))?;
    let retired = retired_by_compaction(records);
    let target = if switching.is_some() && !resumes_across {
        root_threads(records, &instance_id, &retired)
            .first()
            .copied()
    } else {
        active
    };
    let session_id = match target
        .filter(|_| !resumes_across)
        .and_then(|target| opt_text(target, "providerSessionId"))
    {
        Some(id) => id.to_string(),
        None if flag(
            &info.capabilities["sessions"],
            "supportsMultipleProviderThreadsPerSession",
        ) =>
        {
            ids::shared_provider_session(&instance_id)
        }
        None => ids::thread_provider_session(&instance_id, thread_id, &env.ids.uuid_v4()),
    };
    let existing_session = records
        .provider_sessions
        .iter()
        .find(|session| text(session, "id") == session_id);
    let cwd = checkpoint_cwd(state, env, &records.thread)?
        .or_else(|| {
            existing_session
                .and_then(|session| opt_text(session, "cwd"))
                .map(str::to_string)
        })
        .ok_or_else(|| not_supported("a thread whose workspace folder is unknown"))?;

    let native_fork = match &fork {
        Some(source) => forks_natively(emit, source, &info.capabilities, &instance_id)?,
        None => false,
    };
    let mut provider_thread = match target {
        Some(target) => {
            let mut thread = target.clone();
            thread["providerInstanceId"] = json!(instance_id);
            thread["providerSessionId"] = json!(session_id);
            thread["updatedAt"] = json!(now);
            thread
        }
        None => json!({
            "id": ids::pending_provider_thread(&info.driver, &run.attempt_id),
            "driver": info.driver,
            "providerInstanceId": instance_id,
            "providerSessionId": session_id,
            "appThreadId": thread_id,
            "ownerNodeId": null,
            "nativeThreadRef": null,
            "nativeConversationHeadRef": null,
            "status": "not_loaded",
            "firstRunOrdinal": run.ordinal,
            "lastRunOrdinal": run.ordinal,
            "handoffIds": [],
            "forkedFrom": fork
                .as_ref()
                .filter(|_| native_fork)
                .and_then(|source| Some((source, source.provider_thread.as_ref()?)))
                .map(|(source, thread)| {
                let mut from = json!({ "providerThreadId": thread["id"] });
                if let Some(turn) = &source.turn {
                    from["providerTurnId"] = turn["id"].clone();
                }
                from
            }),
            "createdAt": now,
            "updatedAt": now,
        }),
    };
    let provider_thread_id = text(&provider_thread, "id").to_string();
    let changes_provider_thread = provider_thread_id != records.field("activeProviderThreadId")
        || instance_id != text(&records.thread["modelSelection"], "instanceId");
    if changes_provider_thread
        && let Some(rewind) = opt_text(&records.thread, "rollbackRequestId")
        && state.command_has_unsettled_effect(rewind)?
    {
        return Err(rejected(
            "Wait for the thread to finish rewinding before changing providers.",
        ));
    }

    let token_cap = env
        .settings
        .handoff_token_cap
        .unwrap_or(handoff::DEFAULT_TOKEN_CAP);
    let portable = match fork.as_ref().filter(|_| !native_fork) {
        Some(ForkSource {
            run: Some(source_run),
            provider_thread: Some(source_thread),
            transfer,
            thread,
            runs,
            attempts,
            ..
        }) => {
            let items = fork_history::forked(
                state,
                thread,
                runs,
                attempts,
                int(source_run, "ordinal"),
                &records.thread,
            )?;
            let from = text(source_run, "providerInstanceId").to_string();
            Some(handoff::provider_handoff(ProviderHandoff {
                id: handoff::handoff_id(&env.ids.uuid_v4(), thread_id, &from, &instance_id),
                thread_id,
                // Side chats never show the parent's history, deleted or not.
                source_thread_id: side_chat.then(|| text(thread, "id")),
                target_run_id: &run.run_id,
                transfer_id: transfer["id"].clone(),
                from_provider_thread_ids: vec![source_thread["id"].clone()],
                to_provider_thread_id: &provider_thread_id,
                covered: fork_history::covered_ordinals(runs, items.iter()),
                runs,
                strategy: "full_thread_summary",
                items: &items,
                created_at: now,
                token_cap,
            }))
        }
        _ => None,
    };
    let side = match fork.as_ref().filter(|_| side_chat) {
        None => None,
        Some(source) => Some(side_chat_handoff(
            state,
            env,
            source,
            SideChatTarget {
                thread_id,
                run_id: &run.run_id,
                provider_thread_id: &provider_thread_id,
                instance_id: &instance_id,
                now,
            },
        )?),
    };

    // Account overlays resume the native thread, which needs no handoff.
    let last_delivered = target.and_then(|target| {
        records.runs.iter().rfind(|run| {
            is_handoff_source(run)
                && run["providerThreadId"] == target["id"]
                && (text(run, "status") == "completed"
                    || records.provider_turns.iter().any(|turn| {
                        turn["runAttemptId"] == run["activeAttemptId"] && delivered(turn)
                    }))
        })
    });
    // A switch that also merges needs the whole conversation again.
    let rebuilt = switching.is_some() && merge.is_some();
    let after = last_delivered
        .filter(|_| !rebuilt)
        .map_or(0, |run| int(run, "ordinal"));
    let covered: Vec<&Value> = match latest_source {
        Some(latest) if switching.is_some() && !resumes_across => records
            .runs
            .iter()
            .filter(|run| {
                is_handoff_source(run)
                    && int(run, "ordinal") >= boundary
                    && int(run, "ordinal") > after
                    && int(run, "ordinal") <= int(latest, "ordinal")
            })
            .collect(),
        _ => Vec::new(),
    };
    let full = rebuilt || target.is_none_or(|target| !set(target, "nativeThreadRef"));
    let from_instance = covered.first().and(latest_source).map_or_else(
        || {
            switching
                .map_or("", |active| text(active, "providerInstanceId"))
                .to_string()
        },
        |run| text(run, "providerInstanceId").to_string(),
    );
    // A forked thread also passes on what it took over from its sources.
    let carries = switching.is_some()
        && !resumes_across
        && full
        && boundary == 0
        && (!covered.is_empty() || fork.is_none());
    let inherited = if carries {
        fork_history::inherited(state, &records.thread, HistoryMode::Bounded)?
    } else {
        Vec::new()
    };
    let mut transfer = None;
    let mut handoff = None;
    if !covered.is_empty() || !inherited.is_empty() {
        let run_ids: Vec<Option<&str>> = covered.iter().map(|run| Some(text(run, "id"))).collect();
        let mut items: Vec<HistoryItem> = inherited;
        // Imported messages precede every run here.
        if full
            && latest_completed.is_some()
            && records.field("historyOrigin") == "v1_import"
            && boundary == 0
        {
            items.extend(state.handoff_items(thread_id, Some(&[None]), HistoryMode::All)?);
        }
        items.extend(state.handoff_items(thread_id, Some(&run_ids), HistoryMode::Switch)?);
        let transfer_id = ids::join_id(
            "context-transfer",
            &[
                "type",
                "provider_handoff",
                "source-thread",
                thread_id,
                "target-thread",
                thread_id,
                &env.ids.uuid_v4(),
            ],
        );
        ensure_context_handoff(emit, &info.capabilities, &instance_id, !full)?;
        let mut from_threads: Vec<Value> = Vec::new();
        for run in &covered {
            if set(run, "providerThreadId") && !from_threads.contains(&run["providerThreadId"]) {
                from_threads.push(run["providerThreadId"].clone());
            }
        }
        if covered.is_empty() {
            from_threads.extend(switching.map(|active| active["id"].clone()));
        }
        let prepared = handoff::provider_handoff(ProviderHandoff {
            id: handoff::handoff_id(&env.ids.uuid_v4(), thread_id, &from_instance, &instance_id),
            thread_id,
            source_thread_id: None,
            target_run_id: &run.run_id,
            transfer_id: json!(transfer_id),
            from_provider_thread_ids: from_threads,
            to_provider_thread_id: &provider_thread_id,
            covered: match (covered.first(), covered.last()) {
                (Some(first), Some(last)) => (int(first, "ordinal"), int(last, "ordinal")),
                _ => (1, 1),
            },
            runs: &records.runs,
            strategy: if full {
                "full_thread_summary"
            } else {
                "delta_since_target_last_seen"
            },
            items: &items,
            created_at: now,
            token_cap,
        });
        let base = match last_delivered.filter(|_| !rebuilt) {
            Some(run) => source_point(records, state, run)?,
            None => Value::Null,
        };
        let source = match latest_source {
            Some(latest) => source_point(records, state, latest)?,
            None => json!({ "threadId": records.thread["id"] }),
        };
        transfer = Some(json!({
            "id": transfer_id,
            "type": "provider_handoff",
            "sourceThreadId": thread_id,
            "targetThreadId": thread_id,
            "sourcePoint": source,
            "basePoint": base,
            "sourceProviderInstanceId": from_instance,
            "targetProviderInstanceId": instance_id,
            "targetRunId": run.run_id,
            "status": "consumed",
            "resolution": {
                "strategy": if full { "portable_context" } else { "delta_context" },
                "contextHandoffId": prepared["id"],
            },
            "createdBy": new.command["createdBy"],
            "error": null,
            "createdAt": now,
            "updatedAt": now,
            "consumedAt": now,
        }));
        handoff = Some(prepared);
    }
    // Nothing delivered yet: a new session is told the imported messages.
    let recovered = if switching.is_some()
        && !resumes_across
        && !set(&provider_thread, "nativeThreadRef")
        && latest_completed.is_none()
    {
        legacy_import(state, env, records, &run.run_id, &provider_thread_id, now)?
    } else {
        None
    };

    if provider_thread["status"] != "error" {
        provider_thread["status"] = json!("active");
    }
    if provider_thread["firstRunOrdinal"].is_null() {
        provider_thread["firstRunOrdinal"] = json!(run.ordinal);
    }
    provider_thread["lastRunOrdinal"] = json!(run.ordinal);
    let merged = match merge {
        None => None,
        Some(transfer) => Some(merge_back(
            state,
            env,
            emit,
            MergeBack {
                transfer,
                thread_id,
                run_id: &run.run_id,
                provider_thread_id: &provider_thread_id,
                instance_id: &instance_id,
                capabilities: &info.capabilities,
                now,
                token_cap,
            },
        )?),
    };

    if let Some(held) = provider_thread["handoffIds"].as_array_mut() {
        // Node does not record a merge-back's handoff here.
        held.extend(
            portable
                .iter()
                .chain(&side)
                .chain(&handoff)
                .chain(&recovered)
                .map(|handoff| handoff["id"].clone()),
        );
    }

    let scope = run.checkpoint_scope(thread_id, &provider_thread_id, &cwd, now);
    let mut payload = run.run(&new, &provider_thread_id, "starting");
    // A side chat's "Context from" divider already marks its copied context.
    let shown = portable
        .as_ref()
        .filter(|_| !side_chat)
        .or(handoff.as_ref())
        .or(merged.as_ref().map(|merged| &merged.handoff))
        .or(recovered.as_ref());
    let recorded = portable
        .as_ref()
        .or(handoff.as_ref())
        .or(merged.as_ref().map(|merged| &merged.handoff))
        .or(recovered.as_ref());
    if let Some(recorded) = recorded {
        payload.insert("contextHandoffId".into(), recorded["id"].clone());
    }
    if let Some(started) = work_started_at(
        &records.runs,
        &records.subagents,
        new.command,
        Delivery::Immediate,
    ) {
        payload.insert("workStartedAt".into(), started);
    }

    let mut turn_item = Map::new();
    copy(
        new.command,
        &mut turn_item,
        &[
            "createdBy",
            "creationSource",
            "scheduledTaskId",
            "senderThreadId",
            "linkedSender",
            "context",
        ],
    );
    turn_item.extend(object(json!({
        "id": ids::user_turn_item(text(new.command, "messageId")),
        "threadId": thread_id,
        "runId": run.run_id,
        "nodeId": run.root_node_id,
        "providerThreadId": provider_thread_id,
        "providerTurnId": null,
        "nativeItemRef": null,
        "parentItemId": null,
        "ordinal": run.ordinal * 100,
        "status": "completed",
        "title": null,
        "startedAt": now,
        "completedAt": now,
        "updatedAt": now,
        "type": "user_message",
        "messageId": new.command["messageId"],
        "inputIntent": "turn_start",
        "text": new.command["text"],
        "attachments": new.command["attachments"],
    })));
    if recorded.is_none()
        && let Some(switch) = model_switch_since(
            &records.runs,
            &records.turn_items,
            new.selection,
            fork.as_ref()
                .filter(|_| !side_chat)
                .and_then(|source| source.run.as_ref())
                .map(|run| &run["modelSelection"]),
        )
    {
        turn_item.insert("modelSwitch".into(), switch);
    }

    // The transfer records how the fork is carried out.
    let fork_transfer = |status: &str, resolution: Value| {
        fork.as_ref().map(|source| {
            let mut transfer = source.transfer.clone();
            transfer["targetProviderInstanceId"] = json!(instance_id);
            transfer["targetRunId"] = json!(run.run_id);
            transfer["status"] = json!(status);
            transfer["resolution"] = resolution;
            transfer["error"] = Value::Null;
            transfer["updatedAt"] = json!(now);
            if status == "consumed" {
                transfer["consumedAt"] = json!(now);
            }
            transfer
        })
    };
    // Without a source run the side chat's own context is what resolved it.
    let context = portable.as_ref().or(side
        .as_ref()
        .filter(|_| fork.as_ref().is_some_and(|source| source.run.is_none())));
    let resolution = context.map(
        |handoff| json!({ "strategy": "portable_context", "contextHandoffId": handoff["id"] }),
    );
    let native_ref = &provider_thread["nativeThreadRef"];
    let done = if native_fork && !native_ref.is_null() {
        Some(json!({ "strategy": "native_fork", "providerThreadRef": native_ref }))
    } else {
        resolution.clone()
    };
    let planned = if native_fork {
        fork_transfer("pending", Value::Null)
    } else {
        resolution.and_then(|resolution| fork_transfer("resolved_portable", resolution))
    };
    let consumed = done.and_then(|done| fork_transfer("consumed", done));
    if let Some(transfer) = planned {
        emit.event(
            env,
            "context-transfer.updated",
            thread_id,
            Meta::run(&run.run_id, &instance_id),
            transfer,
        );
    }
    emit.event(
        env,
        "provider-thread.updated",
        thread_id,
        Meta::provider(&instance_id),
        provider_thread,
    );
    let meta = Meta::run(&run.run_id, &instance_id).node(&run.root_node_id);
    let source_runs: Vec<&Value> = match &fork {
        Some(source) if portable.is_some() => source.run.iter().collect(),
        _ => match &merged {
            Some(merged) if handoff.is_none() => vec![&merged.run],
            _ => covered,
        },
    };
    let title = if portable.is_some() && !side_chat {
        "Fork context"
    } else if handoff.is_some() {
        "Provider handoff"
    } else if merged.is_some() {
        "Merge-back context"
    } else {
        "Imported context"
    };
    let handoff_item = shown.map(|shown| {
        handoff_item(HandoffItem {
            thread_id,
            run_id: &run.run_id,
            root_node_id: &run.root_node_id,
            ordinal: run.ordinal,
            provider_thread_id: &provider_thread_id,
            shown,
            title,
            covered: &source_runs,
            from_instance: handoff
                .as_ref()
                .map(|_| from_instance.as_str())
                .filter(|from| !from.is_empty()),
            instance_id: &instance_id,
            to_model: &new.selection["model"],
            now,
        })
    });
    for handoff in portable.into_iter().chain(side).chain(recovered) {
        emit.event(
            env,
            "context-handoff.updated",
            thread_id,
            Meta::run(&run.run_id, &instance_id),
            handoff,
        );
    }
    if let (Some(transfer), Some(handoff)) = (transfer, handoff) {
        let meta = Meta::run(&run.run_id, &instance_id);
        emit.event(
            env,
            "context-transfer.created",
            thread_id,
            meta.clone(),
            transfer,
        );
        emit.event(env, "context-handoff.updated", thread_id, meta, handoff);
    }
    if let Some(merged) = &merged {
        let meta = Meta::run(&run.run_id, &instance_id);
        emit.event(
            env,
            "context-handoff.updated",
            thread_id,
            meta.clone(),
            merged.handoff.clone(),
        );
        for superseded in merges
            .iter()
            .filter(|other| other["id"] != merged.transfer_id)
        {
            let mut superseded = superseded.clone();
            superseded["status"] = json!("superseded");
            superseded["error"] = json!(format!(
                "Superseded by merge-back transfer {}.",
                text(&merged.transfer, "id")
            ));
            superseded["updatedAt"] = json!(now);
            emit.event(
                env,
                "context-transfer.updated",
                thread_id,
                meta.clone(),
                superseded,
            );
        }
        let mut consumed = merged.transfer.clone();
        consumed["targetProviderInstanceId"] = json!(instance_id);
        consumed["targetRunId"] = json!(run.run_id);
        consumed["status"] = json!("consumed");
        consumed["resolution"] = json!({
            "strategy": "fork_delta_context",
            "contextHandoffId": merged.handoff["id"],
        });
        consumed["error"] = Value::Null;
        consumed["updatedAt"] = json!(now);
        consumed["consumedAt"] = json!(now);
        emit.event(env, "context-transfer.updated", thread_id, meta, consumed);
    }
    emit.event(
        env,
        "run.created",
        thread_id,
        meta.clone(),
        Value::Object(payload),
    );
    emit.event(
        env,
        "run-attempt.created",
        thread_id,
        meta.clone(),
        run.attempt(&instance_id, &provider_thread_id),
    );
    emit.event(
        env,
        "node.updated",
        thread_id,
        meta.clone(),
        run.root_node(thread_id, &provider_thread_id, Some(&scope)),
    );
    emit.event(
        env,
        "checkpoint-scope.created",
        thread_id,
        meta.clone(),
        scope,
    );
    if let Some(item) = handoff_item {
        emit.event(env, "turn-item.updated", thread_id, meta.clone(), item);
    }
    emit.event(
        env,
        "message.updated",
        thread_id,
        meta.clone(),
        run.message(&new),
    );
    emit.event(
        env,
        "turn-item.updated",
        thread_id,
        meta,
        super::notification_turn_item(Value::Object(turn_item), new.command),
    );
    if let Some(transfer) = consumed {
        emit.event(
            env,
            "context-transfer.updated",
            thread_id,
            Meta::run(&run.run_id, &instance_id),
            transfer,
        );
    }
    let detail = if resumes_across {
        "Provider account changed; continuing the native thread."
    } else {
        "Provider or model selection changed."
    };
    for session in detached {
        let detached_id = text(session, "id");
        emit.event(
            env,
            "provider-session.detached",
            thread_id,
            Meta::provider(text(session, "providerInstanceId")).driver(text(session, "driver")),
            json!({ "providerSessionId": detached_id, "detachedAt": now, "reason": detail }),
        );
        let mut request = json!({
            "type": "provider-session.detach",
            "providerSessionId": detached_id,
            "detail": detail,
        });
        if let Some(active) = switching.filter(|_| resumes_across)
            && opt_text(active, "providerSessionId") == Some(detached_id)
        {
            request["handoffProviderThread"] = active.clone();
            request["handoffRunId"] = json!(run.run_id);
        }
        emit.effect(thread_id, detached_id, request);
    }
    emit.effect(
        thread_id,
        &run.run_id,
        json!({ "type": "provider-turn.start", "runId": run.run_id }),
    );
    Ok(())
}
