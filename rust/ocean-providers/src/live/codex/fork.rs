//! Node's `forkThread` for Codex: a native copy of a thread, cut after one of
//! its turns.

use std::collections::HashSet;

use serde_json::{Value, json};

use super::{Inner, LiveError, native_thread_of, provider_thread, text};

/// Where the copy stops: the last native turn it keeps, or how many turns to
/// take back off it where Codex has no id for that turn.
fn boundary(input: &Value) -> Result<(Option<String>, usize), LiveError> {
    let source = &input["sourceProviderThread"];
    let (Some(wanted), Some(turns)) = (
        input["providerTurnId"].as_str(),
        input["sourceProviderTurns"].as_array(),
    ) else {
        return Ok((None, 0));
    };
    let turns = turns
        .iter()
        .filter(|turn| turn["providerThreadId"] == source["id"]);
    let Some(at) = turns.clone().find(|turn| turn["id"] == wanted) else {
        return Err(LiveError::Invalid(format!(
            "Cannot fork Codex thread from provider turn {wanted}: source turn was not found in provider thread {}.",
            text(source, &["id"])
        )));
    };
    if let Some(native) = at["nativeTurnRef"]["nativeId"].as_str() {
        return Ok((Some(native.to_string()), 0));
    }
    let later = turns
        .filter(|turn| {
            turn["ordinal"].as_u64() > at["ordinal"].as_u64()
                && !turn["nativeTurnRef"].is_null()
                && ["completed", "interrupted", "failed", "cancelled"]
                    .contains(&text(turn, &["status"]))
        })
        .count();
    Ok((None, later))
}

impl Inner {
    pub(super) async fn fork(&self, input: &Value) -> Result<Value, LiveError> {
        let source = &input["sourceProviderThread"];
        let native = native_thread_of(source)?;
        let (last_turn, extra) = boundary(input)?;
        let policy = &input["runtimePolicy"];
        let target = text(input, &["targetThreadId"]);
        let slot = self.slot_for(&mut self.lock(), target, policy);
        self.ensure_initialized(slot).await?;
        let config = self.read_config(slot, &policy["cwd"]).await;
        let mut params = self.thread_params(Some(target), input, &config);
        params.insert("threadId".into(), json!(native));
        params.insert("excludeTurns".into(), json!(true));
        if let Some(turn) = last_turn {
            params.insert("lastTurnId".into(), json!(turn));
        }
        let params = Value::Object(params);
        let answer = match self.request(slot, "thread/fork", params.clone()).await {
            Err(LiveError::Refused { message, .. })
                if message.contains("is archived") || message.contains("codex unarchive") =>
            {
                self.request(slot, "thread/unarchive", json!({ "threadId": native }))
                    .await?;
                self.lock().archived.remove(&native);
                self.request(slot, "thread/fork", params.clone()).await?
            }
            answer => answer?,
        };
        super::named(&answer, "thread", "thread/fork")?;
        let mut thread = answer["thread"].clone();
        let forked = text(&thread, &["id"]).to_string();
        self.record_load(&forked, &config, &params);
        {
            let mut state = self.lock();
            state.threads.insert(forked.clone(), slot);
            state.slots[slot].translator.model_unreported(&forked);
        }
        if extra > 0 {
            let params = json!({ "threadId": forked, "includeTurns": false });
            let metadata = self.request(slot, "thread/read", params).await?;
            if metadata["thread"]["historyMode"] != "paginated" {
                return Err(LiveError::Invalid(format!(
                    "Cannot fork Codex thread {native} at provider turn {}: the source turn has no native Codex turn reference, and the forked thread uses legacy history which Codex 0.156 cannot revert.",
                    text(input, &["providerTurnId"])
                )));
            }
            thread = self.revert_newest(slot, &forked, extra).await?["thread"].clone();
        }
        let mut record = provider_thread(
            &self.config,
            &self.session.provider_session_id,
            target,
            &thread,
        );
        record["ownerNodeId"] = input["ownerNodeId"].clone();
        let mut from = json!({ "providerThreadId": source["id"] });
        if let Some(turn) = input["providerTurnId"].as_str() {
            from["providerTurnId"] = json!(turn);
        }
        record["forkedFrom"] = from;
        Ok(record)
    }

    /// `revertCodexThread`: takes the newest `count` turns back off a thread.
    async fn revert_newest(
        &self,
        slot: usize,
        native: &str,
        count: usize,
    ) -> Result<Value, LiveError> {
        let mut remaining = count;
        let mut before = None;
        let mut cursor = Value::Null;
        let mut seen = HashSet::new();
        while remaining > 0 {
            if !seen.insert(cursor.to_string()) {
                return Err(LiveError::Invalid(
                    "Thread history pagination repeated a cursor.".into(),
                ));
            }
            let limit = remaining.min(100);
            let (turns, next) = self.turn_page(slot, native, &cursor, limit).await?;
            for turn in turns.into_iter().take(remaining) {
                before = Some(turn);
                remaining -= 1;
            }
            cursor = next;
            if cursor.is_null() {
                break;
            }
        }
        match before {
            None => {
                let params = json!({ "threadId": native, "includeTurns": false });
                self.request(slot, "thread/read", params).await
            }
            Some(before) => {
                let params = json!({ "threadId": native, "beforeTurnId": before });
                self.request(slot, "thread/revert", params).await
            }
        }
    }
}
