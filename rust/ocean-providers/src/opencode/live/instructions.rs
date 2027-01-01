//! The session instructions a turn leaves with OpenCode, as `prepareTurn` of
//! Node's OpenCode 2 adapter builds them.

use serde_json::{Value, json};

use super::OpenCodeSession;
use crate::{
    acp::build_runtime_instructions,
    ids,
    live::{codex_params::workspace_instructions, instructions as text},
};

const BACKGROUND_WAIT: &str = "To wait for a background shell you started (tests, a build), call `ocean_background_wait` with `taskIds: [\"<shellId>\"]` before you end your turn. If it ends only after the user acts, such as approving a sign-in link you sent, also pass `needsUserAction: true`. Do not mark work you leave running, or PRs.";

/// `orchestrationInstructions`: Ocean's own tools, with those of the browser
/// and devices when the thread has them.
fn orchestration(session: Option<&Value>) -> String {
    let has = |capability: &str| {
        session
            .and_then(|session| session["capabilities"].as_array())
            .is_some_and(|list| list.iter().any(|item| item == capability))
    };
    let mut prompt = format!("\n\n{}\n", text::ORCHESTRATION_SECTIONS.join("\n\n"));
    if has("preview") {
        prompt.push_str(&format!("\n{}\n", text::BROWSER_TOOL_INSTRUCTIONS.trim()));
    }
    if has("device") {
        prompt.push_str(&format!("\n{}\n", text::DEVICE_TOOL_INSTRUCTIONS));
    }
    prompt
}

impl OpenCodeSession {
    /// Writes the turn's instructions, when they differ from what the session
    /// holds. `ocean` is whether OpenCode has Ocean's tools for the turn.
    pub(super) async fn put_instructions(&self, session_id: &str, input: &Value, ocean: bool) {
        let effort = input["modelSelection"]["options"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|option| option["id"] == "variant" || option["id"] == "effort")
            .and_then(|option| option["value"].as_str());
        let feedback = input["agentFeedback"].as_str().filter(|_| ocean);
        let mut parts = vec![build_runtime_instructions(
            "OpenCode",
            input["modelSelection"]["model"].as_str(),
            effort,
            feedback.unwrap_or("off"),
            true,
        )];
        parts.push(workspace_instructions(&input["runtimePolicy"]));
        if ocean {
            let session = self
                .hooks
                .mcp
                .read(input["threadId"].as_str().unwrap_or_default());
            parts.push(orchestration(session.as_ref()));
            parts.push(BACKGROUND_WAIT.to_string());
        }
        parts.retain(|part| !part.is_empty());
        let value = parts.join("\n\n");
        let held = self
            .state
            .lock()
            .ok()
            .and_then(|state| state.instructions.get(session_id).cloned());
        if held.as_deref() == Some(value.as_str()) {
            return;
        }
        let written = self
            .server()
            .client
            .request_json(
                "PUT",
                &format!(
                    "/api/experimental/session/{}/instructions/entries/ocean",
                    ids::encode(session_id)
                ),
                &[],
                Some(&json!({ "value": value })),
            )
            .await;
        match written {
            Ok(_) => {
                if let Ok(mut state) = self.state.lock() {
                    state.instructions.insert(session_id.to_string(), value);
                }
            }
            Err(error) => eprintln!("could not write OpenCode's instructions: {error}"),
        }
    }
}
