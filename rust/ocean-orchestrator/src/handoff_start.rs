//! `ProviderTurnStartService`'s history part: which handoffs a starting turn
//! still owes the provider, how much room they have, and what a retry adds.

use std::collections::HashSet;

use serde_json::{Value, json};

use crate::{
    Env, State, StateError,
    handoff::{self, Budget, HistoryItem, HistoryMode, ProviderHandoff},
    rewind::handoff_at_boundary,
    rules::*,
    state::Table,
};

/// What the open session knows about the models involved.
pub struct SessionFacts<'a> {
    /// `getModelContextWindow` for the run's selection.
    pub known_window: Option<i64>,
    /// `canReuseContextUsage`: whether what one selection reported still holds
    /// for another.
    pub can_reuse: &'a dyn Fn(&Value, &Value) -> bool,
}

pub struct StartingTurn<'a> {
    pub thread_id: &'a str,
    pub run_id: &'a str,
    /// The provider thread as the session loaded it.
    pub loaded: &'a Value,
    /// The user's text, with whatever context this turn adds ahead of it.
    pub budget_text: &'a str,
    pub attachments: &'a Value,
    /// The turn moved to a fresh session, whose summary covers every earlier
    /// run; a retry copy after it would rank older requests as the newest.
    pub resume_fell_back: bool,
}

/// What a starting turn has to hand to the provider.
pub struct TurnHistory {
    /// Handoffs still to deliver, oldest first; the retry's own come last.
    pub handoffs: Vec<Value>,
    /// Handoffs that are not stored yet.
    pub unstored: HashSet<String>,
    pub budget: i64,
    pub delivered: HashSet<String>,
    /// Images of requests the provider never got, which ride on this prompt.
    pub attachments: Vec<Value>,
    /// The side chat context this session has not taken yet.
    pub side_chat: Option<Value>,
}

impl TurnHistory {
    /// Whether anything rides on the next prompt.
    pub fn has_context(&self) -> bool {
        !self.handoffs.is_empty() || !self.attachments.is_empty() || self.side_chat.is_some()
    }
}

/// `isDeliveredProviderTurn`.
fn delivered_turn(turn: &Value) -> bool {
    turn["promptDropped"] != json!(true)
}

fn slash_message(messages: &[Value], id: &str) -> bool {
    messages.iter().any(|message| {
        text(message, "id") == id
            && handoff::opens_with_command(text(message, "role"), text(message, "text"))
    })
}

struct Records {
    thread: Value,
    runs: Vec<Value>,
    attempts: Vec<Value>,
    turns: Vec<Value>,
    messages: Vec<Value>,
    provider_threads: Vec<Value>,
    handoffs: Vec<Value>,
    transfers: Vec<Value>,
    turn_items: Vec<Value>,
}

impl Records {
    fn delivered_attempts(&self) -> HashSet<&str> {
        self.turns
            .iter()
            .filter(|turn| delivered_turn(turn))
            .map(|turn| text(turn, "runAttemptId"))
            .collect()
    }

    /// The handoffs this run still has to carry.
    fn pending(&self, run: &Value) -> Vec<Value> {
        let side_chat = flag(&self.thread["lineage"], "sideChat");
        // A slash command puts the rewound history off without using it.
        let rewound = self.rewound(run).filter(|(handoff, kept)| {
            kept.is_empty()
                || (handoff["delivery"].is_null()
                    && kept
                        .iter()
                        .all(|source| slash_message(&self.messages, text(source, "userMessageId"))))
        });
        self.handoffs
            .iter()
            .filter(|handoff| !(side_chat && is_side_chat(handoff)))
            .filter(|handoff| {
                rewound
                    .as_ref()
                    .is_some_and(|(rewound, _)| rewound["id"] == handoff["id"] && self.own(handoff))
                    || self.pending_for(run, handoff, false)
            })
            .cloned()
            .collect()
    }

    /// Whether the handoff is this run's to carry at all.
    fn own(&self, handoff: &Value) -> bool {
        let subagent_result = opt_text(handoff, "transferId").is_some_and(|id| {
            self.transfers.iter().any(|transfer| {
                text(transfer, "id") == id && text(transfer, "type") == "subagent_result"
            })
        });
        !subagent_result && text(handoff, "status") == "ready"
    }

    fn rewound_kept_none(&self, run: &Value) -> bool {
        self.rewound(run).is_some_and(|(_, kept)| kept.is_empty())
    }

    /// The history an agent took over with, when the turn that carried it was
    /// rewound, and the runs kept since that reached the agent.
    fn rewound(&self, run: &Value) -> Option<(&Value, Vec<&Value>)> {
        if flag(run, "freshContext") {
            return None;
        }
        let provider_thread = self
            .provider_threads
            .iter()
            .find(|candidate| candidate["id"] == run["providerThreadId"])?;
        let first = provider_thread["firstRunOrdinal"].as_i64()?;
        if first <= context_boundary_ordinal(&self.runs, &self.turn_items).max(1) {
            return None;
        }
        let predecessor = self
            .runs
            .iter()
            .find(|source| int(source, "ordinal") == first - 1);
        let handoff = handoff_at_boundary(provider_thread, predecessor, &self.handoffs)?;
        let undelivered =
            handoff["delivery"].is_null() || handoff["delivery"]["status"] == "pending";
        let rewound = self.runs.iter().any(|source| {
            source["id"] == handoff["targetRunId"] && text(source, "status") == "rolled_back"
        });
        if !undelivered || !rewound {
            return None;
        }
        let covered = int(&handoff["coveredRunOrdinals"], "to");
        let delivered = self.delivered_attempts();
        let reached: HashSet<&str> = self
            .attempts
            .iter()
            .filter(|attempt| delivered.contains(text(attempt, "id")))
            .map(|attempt| text(attempt, "runId"))
            .collect();
        let kept = self
            .runs
            .iter()
            .filter(|source| {
                source["providerThreadId"] == run["providerThreadId"]
                    && int(source, "ordinal") > covered
                    && int(source, "ordinal") < int(run, "ordinal")
                    && text(source, "status") != "rolled_back"
                    && (text(source, "status") == "completed"
                        || reached.contains(text(source, "id")))
            })
            .collect();
        Some((handoff, kept))
    }

    /// The side chat context for this turn, on the thread it runs on.
    fn side_chat(
        &self,
        run: &Value,
        provider_thread_id: &str,
        loaded_native: Option<&str>,
        carried_history: bool,
    ) -> Option<Value> {
        if flag(run, "freshContext") || !flag(&self.thread["lineage"], "sideChat") {
            return None;
        }
        let active = || {
            self.handoffs
                .iter()
                .filter(|handoff| is_side_chat(handoff) && text(handoff, "status") == "ready")
        };
        // Carried until a provider turn accepts it.
        if let Some(carried) = active()
            .find(|handoff| handoff["delivery"].is_null() && self.pending_for(run, handoff, true))
        {
            return Some(carried.clone());
        }
        if context_boundary_ordinal(&self.runs, &self.turn_items) > 0 {
            return None;
        }
        // A session that rebuilds the whole history gets it again.
        active()
            .find(|handoff| {
                let delivered = text(handoff, "toProviderThreadId") == provider_thread_id
                    && !handoff["delivery"].is_null()
                    && handoff["delivery"]["nativeThreadId"].as_str() == loaded_native;
                (carried_history || self.fork_history(run, handoff)) && !delivered
            })
            .cloned()
    }

    /// Whether this is the history of a fork whose turn has been rewound.
    fn fork_history(&self, run: &Value, handoff: &Value) -> bool {
        let boundary = context_boundary_ordinal(&self.runs, &self.turn_items);
        let fork = opt_text(handoff, "transferId").is_some_and(|id| {
            self.transfers.iter().any(|transfer| {
                text(transfer, "id") == id
                    && text(transfer, "type") == "fork"
                    && transfer["targetThreadId"] == self.thread["id"]
            })
        });
        !flag(run, "freshContext")
            && fork
            && self.runs.iter().any(|source| {
                source["id"] == handoff["targetRunId"]
                    && text(source, "status") == "rolled_back"
                    && int(source, "ordinal") >= boundary
            })
    }

    fn pending_for(&self, run: &Value, handoff: &Value, any_thread: bool) -> bool {
        if !self.own(handoff) {
            return false;
        }
        if text(handoff, "targetRunId") == text(run, "id") || self.fork_history(run, handoff) {
            return true;
        }
        if !any_thread && handoff["toProviderThreadId"] != run["providerThreadId"] {
            return false;
        }
        let target = self
            .runs
            .iter()
            .find(|source| source["id"] == handoff["targetRunId"]);
        target.is_some_and(|source| match text(source, "status") {
            // A settled delivery retires history of this thread.
            "failed" | "interrupted" | "cancelled" => {
                let from = handoff["fromProviderThreadIds"].as_array();
                !(matches!(text(&handoff["delivery"], "status"), "injected" | "inline")
                    && from.is_some_and(|from| {
                        !from.is_empty()
                            && from.iter().all(|id| {
                                self.provider_threads
                                    .iter()
                                    .any(|candidate| &candidate["id"] == id)
                            })
                    }))
            }
            // Slash command turns defer history to the next turn.
            "completed" => {
                handoff["delivery"].is_null()
                    && slash_message(&self.messages, text(source, "userMessageId"))
            }
            _ => false,
        })
    }
}

/// `isSideChatContextHandoff`.
pub fn is_side_chat(handoff: &Value) -> bool {
    text(handoff, "strategy") == "manual_context" && set(handoff, "transferId")
}

fn omitted(value: &Value) -> impl Iterator<Item = &str> {
    value["omittedItemIds"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

fn records_of(state: &dyn State, thread: Value, thread_id: &str) -> Result<Records, StateError> {
    let rows = |table: Table| state.rows(thread_id, table);
    Ok(Records {
        thread,
        runs: rows(Table::Runs)?,
        attempts: rows(Table::Attempts)?,
        turns: rows(Table::ProviderTurns)?,
        messages: rows(Table::Messages)?,
        provider_threads: rows(Table::ProviderThreads)?,
        handoffs: rows(Table::ContextHandoffs)?,
        transfers: rows(Table::ContextTransfers)?,
        turn_items: rows(Table::TurnItems)?,
    })
}

/// The handoff this run takes over from a rewound turn, which stands in for a
/// new summary.
pub fn rewound_handoff(
    state: &dyn State,
    thread_id: &str,
    run_id: &str,
) -> Result<Option<Value>, StateError> {
    // Only a thread that has taken over from another has one.
    if state.rows(thread_id, Table::ContextHandoffs)?.is_empty() {
        return Ok(None);
    }
    let Some(thread) = state.thread(thread_id)? else {
        return Ok(None);
    };
    let records = records_of(state, thread, thread_id)?;
    Ok(records
        .runs
        .iter()
        .find(|run| text(run, "id") == run_id)
        .and_then(|run| records.rewound(run))
        .filter(|(_, kept)| kept.is_empty())
        .map(|(handoff, _)| handoff.clone()))
}

/// The history of the run that is about to start. `None` when the run or its
/// provider thread is not stored.
pub fn turn_history(
    state: &dyn State,
    env: &mut Env<'_>,
    turn: &StartingTurn<'_>,
    session: &SessionFacts<'_>,
) -> Result<Option<TurnHistory>, StateError> {
    let thread_id = turn.thread_id;
    let Some(thread) = state.thread(thread_id)? else {
        return Ok(None);
    };
    let records = records_of(state, thread, thread_id)?;
    let Some(run) = records
        .runs
        .iter()
        .find(|run| text(run, "id") == turn.run_id)
    else {
        return Ok(None);
    };
    let Some(provider_thread) = records
        .provider_threads
        .iter()
        .find(|candidate| candidate["id"] == run["providerThreadId"])
    else {
        return Ok(None);
    };
    let provider_thread_id = text(provider_thread, "id");
    let loaded = turn.loaded;
    let loaded_native = loaded["nativeThreadRef"]["nativeId"].as_str();
    let delivered_attempts = records.delivered_attempts();

    // `handoffContextForThread`.
    let measured = handoff::latest_native_context_usage(
        &records.turns,
        &records.attempts,
        &records.runs,
        provider_thread,
    );
    let previous_selection = measured
        .as_ref()
        .map(|measured| measured.model_selection.clone())
        .or_else(|| {
            records
                .runs
                .iter()
                .rfind(|source| {
                    int(source, "ordinal") < int(run, "ordinal")
                        && set(source, "startedAt")
                        && source["providerThreadId"] == run["providerThreadId"]
                })
                .map(|source| source["modelSelection"].clone())
        });
    let selection = &run["modelSelection"];
    let same_selection = previous_selection
        .as_ref()
        .is_none_or(|previous| model_selections_equal(previous, selection));
    let same_native = loaded_native == provider_thread["nativeThreadRef"]["nativeId"].as_str();
    let thread_usage = if loaded["contextUsage"].is_null() {
        &provider_thread["contextUsage"]
    } else {
        &loaded["contextUsage"]
    };
    let previous_usage = match measured {
        Some(measured) => {
            let mut usage = thread_usage.as_object().cloned().unwrap_or_default();
            usage.extend(measured.usage);
            Value::Object(usage)
        }
        None => thread_usage.clone(),
    };
    let reuse = same_selection
        || previous_selection
            .as_ref()
            .is_some_and(|previous| (session.can_reuse)(previous, selection));
    let usage = handoff::context_usage_for_handoff(
        same_native,
        same_selection,
        reuse,
        &previous_usage,
        session.known_window,
    );
    let settled: Vec<&Value> = records
        .handoffs
        .iter()
        .filter(|handoff| {
            text(handoff, "toProviderThreadId") == provider_thread_id
                && handoff["delivery"]["nativeThreadId"].as_str() == loaded_native
                && text(&handoff["delivery"], "status") != "pending"
        })
        .collect();
    let delivered: HashSet<String> = settled
        .iter()
        .flat_map(|handoff| {
            handoff["delivery"]["itemIds"]
                .as_array()
                .into_iter()
                .flatten()
        })
        .filter_map(|id| id.as_str().map(str::to_string))
        .collect();
    let mut covered: HashSet<&str> = delivered.iter().map(String::as_str).collect();
    for handoff in &settled {
        covered.extend(omitted(&handoff["history"]));
        covered.extend(omitted(&handoff["delivery"]));
    }
    let covered_runs: Vec<&Value> = settled
        .iter()
        .flat_map(|handoff| {
            handoff["history"]["omittedRuns"]
                .as_array()
                .into_iter()
                .flatten()
        })
        .collect();
    let is_covered = |id: &str, run_id: Option<&str>, ordinal: i64| {
        covered.contains(id)
            || covered_runs.iter().any(|entry| {
                entry["runId"].as_str() == run_id && ordinal <= int(entry, "throughOrdinal")
            })
    };
    let item_covered = |item: &Value| {
        is_covered(
            text(item, "id"),
            item["runId"].as_str(),
            int(item, "ordinal"),
        )
    };
    let dropped_attempts: HashSet<&str> = records
        .turns
        .iter()
        .filter(|turn| !delivered_turn(turn))
        .map(|turn| text(turn, "runAttemptId"))
        .collect();
    let accepted: Vec<&Value> = records
        .attempts
        .iter()
        .filter(|attempt| {
            text(attempt, "providerThreadId") == provider_thread_id
                && delivered_attempts.contains(text(attempt, "id"))
        })
        .collect();
    let missed: Vec<&Value> = records
        .runs
        .iter()
        .filter(|source| {
            let attempt = text(source, "activeAttemptId");
            int(source, "ordinal") < int(run, "ordinal")
                && source["providerThreadId"] == run["providerThreadId"]
                && match text(source, "status") {
                    "failed" | "interrupted" => true,
                    "cancelled" => dropped_attempts.contains(attempt),
                    _ => false,
                }
                && !delivered_attempts.contains(attempt)
        })
        .collect();
    let missed_ids: Vec<&str> = missed.iter().map(|run| text(run, "id")).collect();

    // `prepareRetryHandoff`.
    let mut handoffs = records.pending(run);
    let mut unstored = HashSet::new();
    let mut retry_attachments: Vec<Value> = Vec::new();
    if !missed.is_empty() {
        let run_ids: Vec<Option<&str>> = missed_ids.iter().copied().map(Some).collect();
        let history: Vec<HistoryItem> = state
            .handoff_items(thread_id, Some(&run_ids), HistoryMode::Switch)?
            .into_iter()
            .filter(|item| !matches!(item, HistoryItem::Skipped { .. }))
            .collect();
        let items: Vec<HistoryItem> = history
            .iter()
            .filter(|item| match item {
                HistoryItem::Item(item) => {
                    !item_covered(item) && handoff::historical_message(item).is_some()
                }
                HistoryItem::Unread {
                    id,
                    run_id,
                    ordinal,
                } => !is_covered(id, run_id.as_deref(), *ordinal),
                HistoryItem::Skipped { .. } => false,
            })
            .cloned()
            .collect();
        // The summary of a lost session covers these; a rewound handoff ends before them.
        if !items.is_empty() && (!turn.resume_fell_back || records.rewound_kept_none(run)) {
            let instance = text(run, "providerInstanceId");
            let now = env.now_iso();
            let id = handoff::handoff_id(&env.ids.uuid_v4(), thread_id, instance, instance);
            unstored.insert(id.clone());
            handoffs.push(handoff::provider_handoff(ProviderHandoff {
                id,
                thread_id,
                source_thread_id: None,
                target_run_id: turn.run_id,
                transfer_id: Value::Null,
                from_provider_thread_ids: vec![provider_thread["id"].clone()],
                to_provider_thread_id: provider_thread_id,
                covered: (
                    int(missed[0], "ordinal"),
                    int(missed[missed.len() - 1], "ordinal"),
                ),
                runs: &records.runs,
                strategy: "delta_since_target_last_seen",
                items: &items,
                created_at: &now,
                token_cap: env
                    .settings
                    .handoff_token_cap
                    .unwrap_or(handoff::DEFAULT_TOKEN_CAP),
            }));
        }
        // History is text only, so missed images ride on prompts until a
        // later run's prompt is accepted.
        let mut last_prompt = 0;
        for attempt in &accepted {
            if missed_ids.contains(&text(attempt, "runId")) {
                continue;
            }
            let Some(source) = records
                .runs
                .iter()
                .find(|run| run["id"] == attempt["runId"])
            else {
                continue;
            };
            if !slash_message(&records.messages, text(source, "userMessageId")) {
                last_prompt = last_prompt.max(int(source, "ordinal"));
            }
        }
        for item in history.iter().filter_map(HistoryItem::item) {
            let ordinal = records
                .runs
                .iter()
                .find(|run| run["id"] == item["runId"])
                .map_or(0, |run| int(run, "ordinal"));
            if text(item, "type") == "user_message"
                && !item["runId"].is_null()
                && ordinal > last_prompt
            {
                retry_attachments.extend(
                    item["attachments"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .cloned(),
                );
            }
        }
    }

    // Files of a request another provider thread never answered.
    let mut unanswered: Vec<&str> = Vec::new();
    for handoff in handoffs
        .iter()
        .filter(|handoff| !unstored.contains(text(handoff, "id")))
    {
        if text(handoff, "threadId") != thread_id
            || text(handoff, "toProviderThreadId") != provider_thread_id
        {
            continue;
        }
        let range = &handoff["coveredRunOrdinals"];
        let from_threads = handoff["fromProviderThreadIds"].as_array();
        let covered_by: Vec<&Value> = records
            .runs
            .iter()
            .filter(|source| {
                let ordinal = int(source, "ordinal");
                ordinal >= int(range, "from")
                    && ordinal <= int(range, "to")
                    && ordinal < int(run, "ordinal")
                    && set(source, "providerThreadId")
                    && (text(source, "providerThreadId") == provider_thread_id
                        || from_threads
                            .is_some_and(|from| from.contains(&source["providerThreadId"])))
            })
            .collect();
        let answered = covered_by
            .iter()
            .filter(|source| {
                text(source, "status") == "completed"
                    && !slash_message(&records.messages, text(source, "userMessageId"))
            })
            .map(|source| int(source, "ordinal"))
            .max()
            .unwrap_or(0);
        for source in covered_by {
            let id = records
                .runs
                .iter()
                .find(|run| run["id"] == source["id"])
                .map_or("", |run| text(run, "id"));
            if text(source, "providerThreadId") != provider_thread_id
                && matches!(text(source, "status"), "failed" | "interrupted")
                && int(source, "ordinal") > answered
                && !unanswered.contains(&id)
            {
                unanswered.push(id);
            }
        }
    }
    let mut attachments = retry_attachments;
    if !unanswered.is_empty() {
        let run_ids: Vec<Option<&str>> = unanswered.iter().copied().map(Some).collect();
        let history = state.handoff_items(thread_id, Some(&run_ids), HistoryMode::TurnStart)?;
        for item in history.iter().filter_map(HistoryItem::item) {
            if text(item, "type") == "user_message"
                && item["runId"]
                    .as_str()
                    .is_some_and(|id| unanswered.contains(&id))
            {
                attachments.extend(
                    item["attachments"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .cloned(),
                );
            }
        }
    }
    let mut seen = HashSet::new();
    attachments.retain(|attachment| seen.insert(text(attachment, "id").to_string()));

    // The room this leaves. Without telemetry it counts every accepted input.
    let window = session.known_window.or_else(|| {
        (!usage.is_null() || reuse)
            .then(|| previous_usage["maxTokens"].as_i64())
            .flatten()
    });
    let mut estimate = 0;
    if !handoffs.is_empty() && usage.get("usedTokens").is_none() && same_native {
        let native_runs: HashSet<&str> = accepted
            .iter()
            .filter(|attempt| {
                opt_text(attempt, "nativeThreadId").is_some_and(|id| Some(id) == loaded_native)
            })
            .map(|attempt| text(attempt, "runId"))
            .collect();
        let legacy_runs: HashSet<&str> = accepted
            .iter()
            .filter(|attempt| !set(attempt, "nativeThreadId"))
            .map(|attempt| text(attempt, "runId"))
            .collect();
        let recovered: HashSet<&str> = records
            .runs
            .iter()
            .filter(|source| {
                source["providerThreadId"] == run["providerThreadId"]
                    && settled.iter().any(|handoff| {
                        let range = &handoff["coveredRunOrdinals"];
                        text(handoff, "strategy") == "full_thread_summary"
                            && handoff["fromProviderThreadIds"]
                                .as_array()
                                .is_some_and(|from| from.contains(&provider_thread["id"]))
                            && int(source, "ordinal") >= int(range, "from")
                            && int(source, "ordinal") <= int(range, "to")
                    })
            })
            .map(|source| text(source, "id"))
            .collect();
        let rolled_back: HashSet<&str> = records
            .runs
            .iter()
            .filter(|source| text(source, "status") == "rolled_back")
            .map(|source| text(source, "id"))
            .collect();
        for item in state
            .handoff_items(thread_id, None, HistoryMode::TurnStart)?
            .iter()
            .filter_map(HistoryItem::item)
        {
            let run_id = item["runId"].as_str();
            let natively = text(item, "providerThreadId") == provider_thread_id
                && run_id.is_some_and(|run_id| {
                    native_runs.contains(run_id)
                        || (legacy_runs.contains(run_id)
                            && !item_covered(item)
                            && !recovered.contains(run_id)
                            && !rolled_back.contains(run_id))
                });
            if run_id == Some(turn.run_id) || (!natively && !delivered.contains(text(item, "id"))) {
                continue;
            }
            if let Some(message) = handoff::historical_message(item) {
                estimate += handoff::estimate_text_tokens(&message.text);
            }
            if text(item, "type") == "user_message" && natively {
                estimate += handoff::attachment_token_allowance(&item["attachments"]);
            }
        }
    }
    let budget = handoff::handoff_budget(&Budget {
        token_cap: env
            .settings
            .handoff_token_cap
            .unwrap_or(handoff::DEFAULT_TOKEN_CAP),
        user_text: turn.budget_text,
        attachments: turn.attachments,
        context_usage: &usage,
        native_context_estimate: estimate,
        model_context_window: window,
    });
    let carried_history = handoffs
        .iter()
        .any(|handoff| text(handoff, "strategy") == "full_thread_summary");
    let side_chat = records.side_chat(run, provider_thread_id, loaded_native, carried_history);
    Ok(Some(TurnHistory {
        handoffs,
        unstored,
        budget,
        delivered,
        attachments,
        side_chat,
    }))
}
