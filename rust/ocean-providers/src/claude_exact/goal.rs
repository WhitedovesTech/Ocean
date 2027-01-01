//! Claude Code's `/goal`: the CLI keeps it and reports it in synthetic replies
//! and in what its Stop hook tells the model. Node's `nextClaudeGoal`.

use serde_json::{Value, json};

const SET: &str = "Goal set: ";
const FEEDBACK: &str = "Stop hook feedback:\n";

/// The goal of the session's chat.
#[derive(Default)]
pub(super) struct Goal {
    /// `null` while there is none.
    pub value: Value,
    seeded: bool,
    /// The model replied this turn, so a completed turn judged the goal met.
    checked: bool,
}

/// The text of a reply the CLI wrote itself, to the root chat.
fn synthetic(frame: &Value) -> Option<String> {
    let ours = frame["type"] == "assistant"
        && frame["parent_tool_use_id"].is_null()
        && frame["message"]["model"] == "<synthetic>";
    ours.then(|| text_of(&frame["message"]["content"]).trim().to_string())
}

fn text_of(content: &Value) -> String {
    match content.as_str() {
        Some(text) => text.to_string(),
        None => content
            .as_array()
            .into_iter()
            .flatten()
            .filter(|part| part["type"] == "text")
            .filter_map(|part| part["text"].as_str())
            .collect(),
    }
}

/// What a blocking Stop hook told Claude when it continued the root turn.
pub(super) fn stop_hook_feedback(frame: &Value) -> Option<String> {
    let ours = frame["type"] == "user"
        && frame["parent_tool_use_id"].is_null()
        && frame["isSynthetic"] == true;
    let text = ours.then(|| text_of(&frame["message"]["content"]))?;
    text.strip_prefix(FEEDBACK).map(String::from)
}

/// The goal row shows the change, so the CLI's confirmation is not shown.
pub(super) fn is_acknowledgement(frame: &Value) -> bool {
    synthetic(frame).is_some_and(|text| text.starts_with(SET) || text.starts_with("Goal cleared: "))
}

/// `Goal active: <objective> (not yet evaluated)` or `(<n> turns)`.
fn active(text: &str) -> Option<(&str, u64)> {
    let rest = text.strip_prefix("Goal active: ")?;
    rest.match_indices(" (").find_map(|(at, _)| {
        let tail = &rest[at + 2..];
        let (objective, checks) = if tail.starts_with("not yet evaluated)") {
            (&rest[..at], 0)
        } else {
            let (count, unit) = tail.split_once(" turn")?;
            if !(unit.starts_with(')') || unit.starts_with("s)")) {
                return None;
            }
            (&rest[..at], count.parse().ok()?)
        };
        (!objective.is_empty()).then_some((objective, checks))
    })
}

impl Goal {
    /// Takes the goal the host stored, once for the session.
    pub fn turn_started(&mut self, stored: &Value) {
        if !self.seeded {
            self.value = stored.clone();
            self.seeded = true;
        }
        self.checked = false;
    }

    /// `trackClaudeGoal`: true when the goal changed.
    pub fn observe(&mut self, frame: &Value) -> bool {
        if self.value["status"] == "active"
            && frame["type"] == "assistant"
            && frame["parent_tool_use_id"].is_null()
            && frame["message"]["model"] != "<synthetic>"
        {
            self.checked = true;
        }
        // The CLI overrode a blocking Stop hook; the goal was not judged met.
        if frame["type"] == "system"
            && frame["subtype"] == "notification"
            && frame["key"] == "stop-hook-block-cap"
        {
            self.checked = false;
        }
        match self.next(frame) {
            Some(next) if next != self.value => {
                self.value = next;
                true
            }
            _ => false,
        }
    }

    fn next(&self, frame: &Value) -> Option<Value> {
        // The CLI drops a goal on a context, auth or billing failure and says so only here.
        if frame["type"] == "system"
            && frame["subtype"] == "informational"
            && frame["content"].as_str().is_some_and(|content| {
                content.starts_with("Goal cleared after an unrecoverable error (")
            })
        {
            return Some(Value::Null);
        }
        if frame["type"] == "assistant" {
            let text = synthetic(frame)?;
            if let Some(objective) = text.strip_prefix(SET) {
                let objective = objective.trim();
                return (!objective.is_empty())
                    .then(|| json!({ "objective": objective, "status": "active", "checks": 0 }));
            }
            if text.starts_with("Goal cleared: ") || text.starts_with("No goal set") {
                return Some(Value::Null);
            }
            let (objective, checks) = active(&text)?;
            let mut goal = if self.value["objective"] == objective {
                self.value.clone()
            } else {
                json!({})
            };
            goal["objective"] = json!(objective);
            goal["status"] = json!("active");
            goal["checks"] = json!(checks);
            return Some(goal);
        }
        let objective = self.value["objective"].as_str()?;
        let feedback = stop_hook_feedback(frame)?;
        let said = feedback.strip_prefix(&format!("[{objective}]: "))?;
        let mut goal = self.value.clone();
        goal["status"] = json!("active");
        goal["checks"] = json!(goal["checks"].as_u64().unwrap_or(0) + 1);
        goal["lastCheck"] = json!(said.trim());
        Some(goal)
    }

    /// Whether this feedback is about the goal, which its own row shows.
    pub fn owns_feedback(&self, feedback: &str) -> bool {
        self.value["objective"]
            .as_str()
            .is_some_and(|objective| feedback.starts_with(&format!("[{objective}]: ")))
    }

    /// A turn that ended well after a reply met the goal, unless work that may
    /// still change things is left.
    pub fn turn_ended(&mut self, completed: bool, work_left: bool) {
        let checked = std::mem::take(&mut self.checked);
        if checked && completed && !work_left && self.value["status"] == "active" {
            let mut goal = json!({ "objective": self.value["objective"], "status": "complete" });
            if !self.value["checks"].is_null() {
                goal["checks"] = self.value["checks"].clone();
            }
            self.value = goal;
        }
    }
}
