//! Cutting a conversation for a rewind or a fork: Node's `boundaryAfter`,
//! `rollBackTo` and `rolledBack`.

use std::time::Duration;

use serde_json::{Value, json};

use super::{OpenCodeSession, map_http_err, now_iso};
use crate::{
    ids,
    live::LiveError,
    opencode::http::{OpenCodeHttpClient, OpenCodeHttpError},
};

const REPLY_TIMEOUT: Duration = Duration::from_secs(10);
pub(super) const COMMAND_CURSOR: &str = "command-cursor:";
const NO_BOUNDARY: &str =
    "Ocean could not locate the exact turn boundary in this OpenCode conversation.";

async fn call(
    client: &OpenCodeHttpClient,
    method: &str,
    path: &str,
    query: &[(&str, &str)],
    body: Option<&Value>,
) -> Result<Option<Value>, LiveError> {
    tokio::time::timeout(
        REPLY_TIMEOUT,
        client.request_json(method, path, query, body),
    )
    .await
    .map_err(|_| LiveError::Invalid("OpenCode did not answer in time".into()))?
    .map_err(map_http_err)
}

fn native_turn(turn: &Value) -> &str {
    turn["nativeTurnRef"]["nativeId"]
        .as_str()
        .unwrap_or_default()
}

impl OpenCodeSession {
    /// The first message OpenCode holds after the turn `kept`, among those of
    /// `turns` on the thread; `None` when nothing came after it.
    pub(super) async fn boundary_after(
        &self,
        session_id: &str,
        turns: &Value,
        provider_thread_id: &str,
        kept: Option<&Value>,
        fork: bool,
    ) -> Result<Option<String>, LiveError> {
        let client = self.server().client.clone();
        let after = kept.and_then(|turn| turn["ordinal"].as_i64()).unwrap_or(0);
        let mut later: Vec<&Value> = turns
            .as_array()
            .into_iter()
            .flatten()
            .filter(|turn| {
                turn["providerThreadId"] == provider_thread_id
                    && turn["ordinal"].as_i64().unwrap_or(0) > after
                    // A dropped prompt left nothing, unless its turn had
                    // already joined a report or a steer.
                    && !(turn["promptDropped"] == true
                        && (!native_turn(turn).starts_with("msg_")
                            || native_turn(turn).starts_with("msg_ocean_turn_")))
                    && !native_turn(turn).contains(":wake:")
            })
            .collect();
        later.sort_by_key(|turn| turn["ordinal"].as_i64());
        let session = format!("/api/session/{}", ids::encode(session_id));
        for turn in later {
            let id = native_turn(turn);
            if let Some(cursor) = id.strip_prefix(COMMAND_CURSOR) {
                let mut query = vec![("limit", "1")];
                if cursor.is_empty() {
                    query.push(("order", "asc"));
                } else {
                    query.push(("cursor", cursor));
                }
                let page =
                    call(&client, "GET", &format!("{session}/message"), &query, None).await?;
                return Ok(page.and_then(|page| page["data"][0]["id"].as_str().map(String::from)));
            }
            let prompt = id.starts_with("msg_").then_some(id);
            if let Some(prompt) = prompt
                && self.is_prompt(&client, &session, prompt).await?
            {
                return Ok(Some(prompt.to_string()));
            }
            // A dropped turn's messages can also have been cut since.
            if turn["promptDropped"] == true {
                continue;
            }
            if fork || prompt.is_none() {
                return Err(LiveError::Invalid(NO_BOUNDARY.into()));
            }
        }
        Ok(None)
    }

    async fn is_prompt(
        &self,
        client: &OpenCodeHttpClient,
        session: &str,
        message_id: &str,
    ) -> Result<bool, LiveError> {
        let path = format!("{session}/message/{}", ids::encode(message_id));
        let found =
            tokio::time::timeout(REPLY_TIMEOUT, client.request_json("GET", &path, &[], None))
                .await
                .map_err(|_| LiveError::Invalid("OpenCode did not answer in time".into()))?;
        match found {
            Ok(found) => Ok(found.is_some_and(|found| {
                matches!(found["data"]["type"].as_str(), Some("user" | "synthetic"))
            })),
            Err(OpenCodeHttpError::Status { status: 404, .. }) => Ok(false),
            Err(error) => Err(map_http_err(error)),
        }
    }

    /// Cuts the conversation after the turn the target keeps. Files are left to
    /// Ocean's checkpoints.
    pub(super) async fn roll_back(&self, input: &Value) -> Result<Value, LiveError> {
        let provider_thread = &input["providerThread"];
        let session_id = provider_thread["nativeThreadRef"]["nativeId"]
            .as_str()
            .ok_or_else(|| LiveError::Invalid("no active OpenCode session".into()))?
            .to_string();
        let working = self
            .state
            .lock()
            .is_ok_and(|st| st.tree.is_working(&session_id));
        if working {
            return Err(LiveError::Invalid(format!(
                "Cannot roll back OpenCode session {session_id} while it is still working"
            )));
        }
        let target = &input["target"];
        let kept = (target["type"] == "provider_turn").then(|| &target["providerTurn"]);
        let boundary = self
            .boundary_after(
                &session_id,
                &input["providerThreadTurns"],
                provider_thread["id"].as_str().unwrap_or_default(),
                kept,
                false,
            )
            .await?;
        let client = self.server().client.clone();
        let session = format!("/api/session/{}", ids::encode(&session_id));
        if let Some(boundary) = &boundary {
            let stage = json!({ "messageID": boundary, "files": false });
            let empty = json!({});
            let cut = async {
                let path = format!("{session}/revert/stage");
                call(&client, "POST", &path, &[], Some(&stage)).await?;
                let path = format!("{session}/revert/commit");
                call(&client, "POST", &path, &[], Some(&empty)).await
            };
            if let Err(error) = cut.await {
                // A staged revert the next prompt would commit must go.
                let path = format!("{session}/revert");
                if let Err(clearing) = call(&client, "DELETE", &path, &[], None).await {
                    eprintln!("could not clear OpenCode's staged revert: {clearing}");
                }
                return Err(error);
            }
        }
        let head = call(
            &client,
            "GET",
            &format!("{session}/message"),
            &[("type", "user"), ("order", "desc"), ("limit", "1")],
            None,
        )
        .await;
        let head = match head {
            Ok(page) => page.and_then(|page| page["data"][0]["id"].as_str().map(String::from)),
            // After a cut, a failed read must not fail the rewind.
            Err(error) if boundary.is_some() => {
                eprintln!("could not read the conversation's new head: {error}");
                None
            }
            Err(error) => return Err(error),
        };
        let mut thread = provider_thread.clone();
        thread["providerSessionId"] = self
            .state
            .lock()
            .ok()
            .map_or(Value::Null, |st| json!(st.tree.provider_session_id));
        thread["nativeConversationHeadRef"] = head.map_or(
            Value::Null,
            |id| json!({ "driver": super::DRIVER, "nativeId": id, "strength": "weak" }),
        );
        thread["status"] = json!("idle");
        thread["updatedAt"] = json!(now_iso(&self.hooks));
        Ok(json!({ "providerThread": thread, "messages": [], "runtimeRequests": [] }))
    }
}
