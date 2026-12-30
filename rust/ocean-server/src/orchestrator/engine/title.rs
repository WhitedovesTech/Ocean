//! `ThreadTitleRegenerationService`: has a provider write a thread's title and
//! records what came of it. Links in the message are not looked up, and a
//! fork's inherited history is not read.

use std::{path::Path, sync::Arc, time::Duration};

use ocean_orchestrator::{State, state::Table};
use ocean_providers::title_context;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use unicode_segmentation::UnicodeSegmentation;

use super::{DispatchError, Effect, Inner, Provider, by_id, lock, set, text};
use crate::orchestrator::SqlState;

/// All attempts at a first title together.
const INITIAL_TIMEOUT: Duration = Duration::from_secs(45);
const RETRIES: [Duration; 2] = [Duration::from_secs(2), Duration::from_secs(4)];
const MAX_FAILURE: usize = 300;
/// What Ocean sends for a message that was only files.
const ATTACHMENTS_ONLY: &str = "[User attached one or more files without additional text. Respond using the conversation context and the attached files.]";

enum Outcome {
    Renamed(String),
    Unchanged,
    Failed(String),
}

/// Who writes a title and from what, or why it cannot be written.
type TitleRequest = Result<(Arc<Provider>, Value), String>;

/// An auth, permission or quota refusal fails the same way every time.
fn refused(detail: &str) -> bool {
    let words: Vec<String> = detail
        .to_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .map(String::from)
        .collect();
    words.iter().any(|word| {
        matches!(
            word.as_str(),
            "401" | "403" | "forbidden" | "unauthorized" | "unauthorised" | "quota"
        )
    }) || words.windows(2).any(|pair| pair == ["usage", "limit"])
}

/// The last line of what went wrong, short enough to show.
fn failure_message(detail: &str) -> String {
    let detail = detail.trim_end();
    let line = detail.rsplit('\n').next().unwrap_or_default().trim_start();
    if line.is_empty() {
        return "Title generation failed.".to_string();
    }
    if line.encode_utf16().count() <= MAX_FAILURE {
        return line.to_string();
    }
    let mut used = 0;
    let kept: String = line
        .graphemes(true)
        .take_while(|grapheme| {
            used += grapheme.encode_utf16().count();
            used < MAX_FAILURE
        })
        .collect();
    format!("{kept}…")
}

/// The project's title and folder.
fn project(reader: &Connection, project_id: &str) -> Result<Option<(String, String)>, String> {
    reader
        .query_row(
            "SELECT title, workspace_root FROM projection_projects WHERE project_id = ?1",
            params![project_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|error| error.to_string())
}

impl Inner {
    /// The provider input for this request, or why there is none. `None` when a
    /// newer request has replaced it.
    fn title_request(&self, effect: &Effect) -> Result<Option<TitleRequest>, String> {
        let reader = self.reader();
        let state = SqlState(&reader);
        let thread_id = effect.thread_id.as_str();
        let kind = &effect.payload["kind"];
        let initial = kind["type"] == "initial";
        let Some(thread) = state.thread(thread_id).map_err(|e| e.to_string())? else {
            return Ok(None);
        };
        if thread["titleRegeneration"]["requestId"] != effect.command_id.as_str() {
            return Ok(None);
        }
        let project_id = text(&thread, "projectId");
        let Some((project_title, root)) = project(&reader, project_id)? else {
            return Ok(Some(Err(
                "This thread's project no longer exists.".to_string()
            )));
        };
        let messages = state
            .rows(thread_id, Table::Messages)
            .map_err(|e| e.to_string())?;
        let finished = |message: &Value| message["streaming"] != true;
        let (said, attachments) = if initial {
            match by_id(messages, &kind["messageId"]).filter(finished) {
                Some(message) => {
                    let said = text(&message, "text");
                    let bare = said
                        .get(..11)
                        .filter(|start| start.eq_ignore_ascii_case("ultrathink:"))
                        .map_or(said, |_| said[11..].trim_start());
                    let said = if bare == ATTACHMENTS_ONLY { "" } else { said };
                    (said.to_string(), message["attachments"].clone())
                }
                None => (String::new(), json!([])),
            }
        } else {
            let mut readable: Vec<Value> = messages
                .into_iter()
                .filter(|message| {
                    finished(message) && matches!(text(message, "role"), "user" | "assistant")
                })
                .collect();
            readable.sort_by(|a, b| text(a, "createdAt").cmp(text(b, "createdAt")));
            let (said, attachments) = title_context(&readable);
            (said, Value::Array(attachments))
        };
        if said.is_empty() && attachments.as_array().is_none_or(Vec::is_empty) {
            return Ok(Some(Err(
                "This thread has no messages to title yet.".to_string()
            )));
        }
        let (mut selection, mut instructions) = {
            let settings = lock(&self.text_generation);
            (
                settings["textGenerationModelSelection"].clone(),
                settings["threadTitleInstructions"].clone(),
            )
        };
        {
            let host = lock(&self.host);
            let own = &host.settings.project_overrides[project_id];
            if set(own, "textGenerationModelSelection") {
                selection = own["textGenerationModelSelection"].clone();
            }
            if set(own, "threadTitleInstructions") {
                instructions = own["threadTitleInstructions"].clone();
            }
        }
        // With no such instance, the thread's own provider writes it.
        if self.provider(text(&selection, "instanceId")).is_err() {
            selection = thread["modelSelection"].clone();
        }
        let provider = match self.provider(text(&selection, "instanceId")) {
            Ok(provider) => provider,
            Err(error) => return Ok(Some(Err(error))),
        };
        let cwd = thread["worktreePath"]
            .as_str()
            .filter(|path| Path::new(path).exists())
            .map_or(root, String::from);
        let mut request = json!({
            "cwd": cwd,
            "message": said,
            "projectTitle": project_title,
            "attachments": attachments,
            "modelSelection": selection,
            "titleDirectory": self.title_directory,
        });
        if !initial {
            request["previousTitle"] = thread["title"].clone();
        }
        if instructions.is_string() {
            request["instructions"] = instructions;
        }
        Ok(Some(Ok((provider, request))))
    }

    async fn written(
        provider: &Provider,
        request: &Value,
        initial: bool,
    ) -> Result<String, String> {
        let attempts = async {
            let mut waits = RETRIES.iter();
            loop {
                match provider.adapter.generate_title(request).await {
                    Ok(title) => return Ok(title),
                    Err(error) => {
                        let detail = error.to_string();
                        match waits.next() {
                            Some(wait) if initial && !refused(&detail) => {
                                tokio::time::sleep(*wait).await;
                            }
                            _ => return Err(detail),
                        }
                    }
                }
            }
        };
        if !initial {
            return attempts.await;
        }
        tokio::time::timeout(INITIAL_TIMEOUT, attempts)
            .await
            .unwrap_or_else(|_| Err("Title generation timed out.".to_string()))
    }

    pub(super) async fn title(self: &Arc<Self>, effect: &Effect) -> Result<(), String> {
        let kind = &effect.payload["kind"];
        let initial = kind["type"] == "initial";
        let outcome = match self.title_request(effect)? {
            None => return Ok(()),
            Some(Err(message)) => Outcome::Failed(message),
            Some(Ok((provider, request))) => {
                match Self::written(&provider, &request, initial).await {
                    Ok(title) => {
                        let said = title.trim();
                        let same = !initial
                            && request["previousTitle"]
                                .as_str()
                                .is_some_and(|previous| previous.trim() == said);
                        if said == "New thread" || same {
                            Outcome::Unchanged
                        } else {
                            Outcome::Renamed(title)
                        }
                    }
                    Err(detail) => {
                        eprintln!("title generation failed: {detail}");
                        Outcome::Failed(failure_message(&detail))
                    }
                }
            }
        };
        let mut command = json!({
            "type": "thread.title.regeneration.complete",
            "commandId": format!("{}:title-complete", effect.command_id),
            "threadId": effect.thread_id,
            "requestId": effect.command_id,
        });
        if let Outcome::Renamed(title) = &outcome {
            command["title"] = json!(title);
        }
        if !initial {
            command["outcome"] = match outcome {
                Outcome::Renamed(_) => json!({ "status": "renamed" }),
                Outcome::Unchanged => json!({ "status": "unchanged" }),
                Outcome::Failed(message) => json!({ "status": "failed", "message": message }),
            };
        }
        match self.dispatch(command) {
            Ok(_) | Err(DispatchError::Rejected(_)) => Ok(()),
            Err(error) => Err(error.to_string()),
        }
    }
}
