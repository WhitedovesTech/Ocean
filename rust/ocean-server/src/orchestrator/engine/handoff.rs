//! Starting a turn with what the provider has to be told first: handoffs still
//! owed, delivered into its history or ahead of the prompt.

use std::{collections::HashSet, sync::Arc};

use ocean_orchestrator::{
    fork_start::{native_fork, portable_fallback},
    handoff::{self, DeliveryPlan, DeliveryRequest, history_response_items},
    handoff_start::{SessionFacts, StartingTurn, TurnHistory, rewound_handoff, turn_history},
    recover_start::{abandon, recovery},
};
use ocean_providers::live::{LiveError, LiveSession};
use serde_json::{Value, json};
use tokio::sync::oneshot;

use super::{Inner, Told, event, lock, text, time};
use crate::orchestrator::SqlState;

/// What a run shows when the provider does not take its turn.
const NOT_STARTED: &str = "The provider could not start this turn. Retry the turn; if it keeps failing, check the provider setup and server logs.";

fn not_started(session: &dyn LiveSession, error: LiveError) -> String {
    eprintln!("provider turn start refused: {error}");
    if let LiveError::Blocked(why) = error {
        return why;
    }
    let Some((status, output)) = session.process_exit() else {
        return NOT_STARTED.to_string();
    };
    // Node names the exit; the program's output only picks the advice.
    let advice = if output.contains("Operation not permitted") || output.contains("EPERM") {
        "It was denied access to a file or folder (EPERM). On macOS, allow Ocean under System Settings > Privacy & Security > Files and Folders, or move the project out of Desktop, Documents, or Downloads, then retry the turn."
    } else {
        "Check the server logs for the provider's output, then retry the turn."
    };
    format!("The provider could not start this turn: the provider process exited{status}. {advice}")
}

const UNCERTAIN: &str =
    "Historical context delivery is uncertain; replace the native thread before retrying.";

/// What the handoff records of one turn are written through.
struct Records<'a> {
    inner: &'a Inner,
    thread_id: &'a str,
    run_id: &'a str,
    instance_id: String,
    /// Handoffs this turn stores for the first time, with their body.
    unstored: HashSet<String>,
}

impl Records<'_> {
    /// `persistHandoff`: after the first write only the record around the body
    /// is stored again.
    fn persist(&mut self, handoffs: Vec<Value>) -> Result<(), String> {
        for mut handoff in handoffs {
            let now = time::format_iso_ms(lock(&self.inner.host).now_ms);
            let first = self.unstored.remove(text(&handoff, "id"));
            if let Some(record) = handoff.as_object_mut() {
                if !first {
                    record.remove("history");
                    record.insert("summaryText".into(), json!(""));
                    record.insert("bodyOmitted".into(), json!(true));
                }
                record.insert("updatedAt".into(), json!(now));
            }
            let mut written = event(self.thread_id, "context-handoff.updated", &now, handoff);
            written.run_id = Some(self.run_id.to_string());
            written.provider_instance_id = Some(self.instance_id.clone());
            let reader = self.inner.reader();
            self.inner.write_events(&reader, vec![written])?;
        }
        Ok(())
    }
}

/// What a turn start knows when its thread may be a fork still to be made.
pub(super) struct ForkStart<'a> {
    pub thread: &'a Value,
    pub run: &'a Value,
    pub provider_thread: &'a Value,
    pub session: &'a Arc<dyn LiveSession>,
    pub session_id: &'a str,
    pub policy: &'a Value,
}

/// The fresh session a turn moved to when its conversation would not resume.
pub(super) struct Recovered {
    pub loaded: Value,
    pub item: Option<Value>,
}

impl Inner {
    /// Sets the broken conversation aside, starts a new one and stores what it
    /// is told.
    pub(super) async fn recover_session(&self, start: &ForkStart<'_>) -> Result<Recovered, String> {
        let thread_id = text(start.thread, "id");
        let run_id = text(start.run, "id");
        let driver = start.session.provider_session()["driver"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        {
            let reader = self.reader();
            let abandoned = {
                let mut host = lock(&self.host);
                let mut env = host.env();
                abandon(&mut env, &driver, start.provider_thread)
            };
            self.write_events(&reader, abandoned.into_iter().collect())?;
        }
        let mut existing = start.provider_thread.clone();
        existing["nativeThreadRef"] = Value::Null;
        let loaded = start
            .session
            .ensure_thread(&json!({
                "threadId": thread_id,
                "title": start.thread["title"],
                "modelSelection": start.run["modelSelection"],
                "runtimePolicy": start.policy,
                "providerSessionId": start.session_id,
                "existingProviderThread": existing,
                "forceNewNativeThread": true,
            }))
            .await
            .map_err(|error| error.to_string())?;
        if loaded["nativeThreadRef"]["nativeId"]
            == start.provider_thread["nativeThreadRef"]["nativeId"]
            && !loaded["nativeThreadRef"].is_null()
        {
            return Err("the provider returned its existing session when asked for a fresh one, so the conversation context could not be moved to a new session".to_string());
        }
        let item = self.record_recovery(thread_id, run_id)?;
        Ok(Recovered { loaded, item })
    }

    /// Stores the summary a run's session is told, and gives the item showing
    /// it; nothing when there is no earlier conversation to carry over.
    pub(super) fn record_recovery(
        &self,
        thread_id: &str,
        run_id: &str,
    ) -> Result<Option<Value>, String> {
        let reader = self.reader();
        // A rewound handoff already says it.
        if rewound_handoff(&SqlState(&reader), thread_id, run_id)
            .map_err(|error| error.to_string())?
            .is_some()
        {
            return Ok(None);
        }
        let recovered = {
            let mut host = lock(&self.host);
            let mut env = host.env();
            recovery(&SqlState(&reader), &mut env, thread_id, run_id)
                .map_err(|error| error.to_string())?
        };
        let Some(recovered) = recovered else {
            return Ok(None);
        };
        self.writer
            .reserve_run_start(
                thread_id.to_string(),
                text(&recovered.turn_item, "id").to_string(),
                run_id.to_string(),
            )
            .map_err(|error| error.to_string())?;
        self.write_events(&reader, recovered.events)?;
        Ok(Some(recovered.turn_item))
    }
}

/// The conversation a forked thread's first turn runs in.
pub(super) struct ForkedLoad {
    pub loaded: Value,
    /// The transfer the running write marks as taken up.
    pub transfer: Option<Value>,
    pub fallback_handoff: Option<String>,
}

impl Inner {
    /// `nativeForkTransfer`: the provider forks its own conversation, or a new
    /// one is told what was said.
    pub(super) async fn load_fork(
        &self,
        start: &ForkStart<'_>,
        will_retry: bool,
    ) -> Result<Option<ForkedLoad>, String> {
        let thread_id = text(start.thread, "id");
        let run_id = text(start.run, "id");
        let capabilities = start.session.provider_session()["capabilities"].clone();
        let fork = {
            let reader = self.reader();
            native_fork(&SqlState(&reader), thread_id, run_id, &capabilities)
                .map_err(|error| error.to_string())?
        };
        let Some(fork) = fork else {
            return Ok(None);
        };
        let mut failure = None;
        if let Some(mut request) = fork.request.clone() {
            request["modelSelection"] = start.run["modelSelection"].clone();
            request["runtimePolicy"] = start.policy.clone();
            match start.session.fork_thread(&request).await {
                Ok(loaded) => {
                    return Ok(Some(ForkedLoad {
                        loaded,
                        transfer: Some(fork.transfer),
                        fallback_handoff: None,
                    }));
                }
                Err(error) if will_retry => return Err(error.to_string()),
                Err(error) => {
                    eprintln!("starting a native fork in a fresh session: {error}");
                    failure = Some(error.to_string());
                }
            }
        }
        let events = {
            let reader = self.reader();
            let mut host = lock(&self.host);
            let mut env = host.env();
            portable_fallback(
                &SqlState(&reader),
                &mut env,
                thread_id,
                run_id,
                &fork.transfer,
                failure.as_deref(),
            )
            .map_err(|error| error.to_string())?
        };
        let fallback = events
            .first()
            .map(|event| text(&event.payload, "id").to_string());
        let mut existing = start.provider_thread.clone();
        existing["forkedFrom"] = Value::Null;
        let mut input = json!({
            "threadId": thread_id,
            "title": start.thread["title"],
            "modelSelection": start.run["modelSelection"],
            "runtimePolicy": start.policy,
            "providerSessionId": start.session_id,
            "existingProviderThread": existing,
        });
        if failure.is_some() {
            // The failed fork may have left the session half-switched.
            input["existingProviderThread"]["nativeThreadRef"] = Value::Null;
            input["forceNewNativeThread"] = json!(true);
        }
        let loaded = start
            .session
            .ensure_thread(&input)
            .await
            .map_err(|error| error.to_string())?;
        let reader = self.reader();
        self.write_events(&reader, events)?;
        Ok(Some(ForkedLoad {
            loaded,
            transfer: None,
            fallback_handoff: fallback,
        }))
    }

    /// What the turn about to start owes the provider, read before the run is
    /// marked running.
    pub(super) fn history_of(
        &self,
        thread_id: &str,
        run_id: &str,
        loaded: &Value,
        session: &Arc<dyn LiveSession>,
        resume_fell_back: bool,
    ) -> Result<Option<TurnHistory>, String> {
        let reader = self.reader();
        let state = SqlState(&reader);
        let Some((message, note)) = super::prompt_of(&state, thread_id, run_id)? else {
            return Ok(None);
        };
        let user_text = text(&message, "text");
        let budget_text = match &note {
            Some(note) => format!("{note}\n\n{user_text}"),
            None => user_text.to_string(),
        };
        let selection = super::run_selection(&state, thread_id, run_id)?;
        let facts = SessionFacts {
            known_window: session.model_context_window(&selection),
            can_reuse: &|previous, next| session.can_reuse_context_usage(previous, next),
        };
        let turn = StartingTurn {
            thread_id,
            run_id,
            loaded,
            budget_text: &budget_text,
            attachments: &message["attachments"],
            resume_fell_back,
        };
        let mut host = lock(&self.host);
        let mut env = host.env();
        turn_history(&state, &mut env, &turn, &facts).map_err(|error| error.to_string())
    }

    /// Starts the turn with its history. `input` is the adapter's turn input
    /// with the user's own text; `note` is what the server adds to it.
    pub(super) async fn start_with_history(
        &self,
        session_id: &str,
        session: &Arc<dyn LiveSession>,
        mut input: Value,
        note: Option<String>,
        history: Option<TurnHistory>,
    ) -> Result<(), String> {
        let thread_id = text(&input, "threadId").to_string();
        let run_id = text(&input, "runId").to_string();
        let user_text = text(&input["message"], "text").to_string();
        let command = handoff::opens_with_command("user", &user_text);
        let (handoffs, unstored, budget, delivered, missed, side_chat) = match history {
            Some(history) => (
                history.handoffs,
                history.unstored,
                history.budget,
                history.delivered,
                history.attachments,
                history.side_chat,
            ),
            None => Default::default(),
        };
        let target = input["providerThread"].clone();
        let retries = unstored.clone();
        let mut records = Records {
            inner: self,
            thread_id: &thread_id,
            run_id: &run_id,
            instance_id: text(&input["modelSelection"], "instanceId").to_string(),
            unstored,
        };
        let plan = if handoffs.is_empty() {
            None
        } else {
            handoff::delivery(&DeliveryRequest {
                handoffs: &handoffs,
                provider_thread: &target,
                run_id: &run_id,
                budget,
                defer_inline: command,
                can_inject: session.injects_history(),
                already_delivered: &delivered,
            })
            .map_err(|error| error.to_string())?
        };
        let inline: Option<DeliveryPlan> = match plan {
            None => None,
            Some(plan) => {
                let mut injected = false;
                if session.injects_history() && plan.native_thread_id.is_some() {
                    if plan.uncertain() {
                        return Err(UNCERTAIN.to_string());
                    }
                    records.persist(plan.records("pending"))?;
                    injected = session
                        .inject_history(&json!({
                            "providerThread": target,
                            "items": history_response_items(&plan.messages, &plan.context),
                        }))
                        .await
                        .map_err(|error| not_started(session.as_ref(), error))?;
                    if injected {
                        records.persist(plan.records("injected"))?;
                    }
                } else {
                    records.persist(plan.records("pending"))?;
                }
                if injected {
                    None
                } else if command {
                    records.persist(plan.pending.clone())?;
                    None
                } else {
                    Some(plan)
                }
            }
        };
        // Like history, the side chat context waits for a turn that sends a
        // prompt. A command leaves a re-sent one pending.
        let side_context = side_chat
            .as_ref()
            .filter(|_| !command)
            .map(|handoff| text(handoff, "summaryText").to_string());
        let redelivered = side_chat
            .as_ref()
            .is_some_and(|handoff| !handoff["delivery"].is_null());
        // What goes back to pending if the provider drops the prompt.
        let mut restorable: Vec<Value> = inline
            .iter()
            .flat_map(|plan| plan.pending.clone())
            .map(|mut handoff| {
                if retries.contains(text(&handoff, "id")) {
                    handoff["status"] = json!("superseded");
                }
                handoff
            })
            .collect();
        restorable.extend(side_chat.clone().map(|mut handoff| {
            if let Some(record) = handoff.as_object_mut() {
                record.remove("delivery");
                record.insert("targetRunId".into(), json!(run_id));
                record.insert("toProviderThreadId".into(), target["id"].clone());
            }
            handoff
        }));
        let side_record = side_chat.map(|mut handoff| {
            if let Some(record) = handoff.as_object_mut() {
                record.remove("delivery");
                record.insert("toProviderThreadId".into(), target["id"].clone());
                if command {
                    record.insert("targetRunId".into(), json!(run_id));
                } else if let Some(native) = target["nativeThreadRef"]["nativeId"].as_str() {
                    record.insert(
                        "delivery".into(),
                        json!({
                            "nativeThreadId": native,
                            "status": "inline",
                            "runId": run_id,
                            "itemIds": [],
                        }),
                    );
                }
            }
            handoff
        });
        let side_record = side_record.filter(|record| {
            if command {
                redelivered
            } else {
                !record["delivery"].is_null()
            }
        });
        let mut context: Vec<String> = Vec::new();
        context.extend(inline.as_ref().map(DeliveryPlan::inline_context));
        context.extend(side_context);
        context.extend(note);
        context.retain(|part| !part.is_empty());
        let prompt = if command {
            user_text.clone()
        } else {
            handoff::with_inline_context(&context.join("\n\n"), &user_text)
        };
        if prompt != user_text {
            let added = prompt.encode_utf16().count() - user_text.encode_utf16().count();
            input["message"]["text"] = json!(prompt);
            input["inlineContextLength"] = json!(added);
        }
        // Images wait for a prompt; a command carries none.
        if !command {
            let own = input["message"]["attachments"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let mut attachments: Vec<Value> = missed
                .into_iter()
                .filter(|missed| !own.iter().any(|current| current["id"] == missed["id"]))
                .collect();
            if !attachments.is_empty() {
                attachments.extend(own);
                input["message"]["attachments"] = Value::Array(attachments);
            }
        }
        // A Stop accepted while the history was handed over leaves nothing to prompt.
        if !self.run_is_running(&thread_id, &run_id)? {
            return Ok(());
        }
        if !restorable.is_empty() {
            let _ = self.try_tell(session_id, Told::Restorable(run_id.clone(), restorable));
        }
        // The delivery is recorded before anything the turn reports.
        let hold = (inline.is_some() || side_record.is_some()).then(|| {
            let (release, held) = oneshot::channel();
            let _ = self.try_tell(session_id, Told::Hold(held));
            release
        });
        let feedback = lock(&self.host).settings.agent_feedback.clone();
        input["agentFeedback"] = json!(if feedback.is_empty() {
            "off"
        } else {
            &feedback
        });
        // `/compact` compacts the agent's history; it is never a prompt.
        let message = &input["message"];
        let compact = message["text"]
            .as_str()
            .is_some_and(|text| text.trim().eq_ignore_ascii_case("/compact"))
            && message["attachments"].as_array().is_none_or(Vec::is_empty);
        let started = if compact {
            session.compact_thread(&input)
        } else {
            session.start_turn(&input)
        };
        started
            .await
            .map_err(|error| not_started(session.as_ref(), error))?;
        // The provider has the prompt, so a failed record must not stop it.
        let delivered = inline.map_or_else(Vec::new, |plan| plan.records("inline"));
        // Node writes these one by one, and the turn's news lands between.
        for (index, record) in delivered.into_iter().chain(side_record).enumerate() {
            if index > 0 {
                let (done, stepped) = oneshot::channel();
                if self.try_tell(session_id, Told::Step(done)).is_ok() {
                    let _ = stepped.await;
                }
            }
            if let Err(error) = records.persist(vec![record]) {
                eprintln!("recording a delivered handoff failed: {error}");
            }
        }
        drop(hold);
        Ok(())
    }
}
