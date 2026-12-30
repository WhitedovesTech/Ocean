//! Antigravity `update_steps` plan projection matching `antigravityUpdateSteps`
//! in `apps/server/src/provider/acp/AntigravityProtocol.ts`.

use serde_json::{Value, json};

pub fn antigravity_update_steps(raw_input: &Value) -> Option<Vec<Value>> {
    let steps = raw_input.get("steps")?.as_array()?;
    let entries: Vec<Value> = steps
        .iter()
        .filter_map(|step| {
            let title = step.get("title")?.as_str()?;
            let status = match step.get("status").and_then(Value::as_str) {
                Some("done") => "completed",
                Some(other) => other,
                None => "pending",
            };
            Some(json!({
                "content": title,
                "priority": "medium",
                "status": status,
            }))
        })
        .collect();
    Some(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_done_step_status_to_completed() {
        let input = json!({
            "steps": [
                { "title": "Read code", "status": "done" },
                { "title": "Edit file", "status": "in_progress" },
                { "title": "Verify" }
            ]
        });
        let mapped = antigravity_update_steps(&input).unwrap_or_default();
        assert_eq!(mapped.len(), 3);
        assert_eq!(mapped[0]["status"], "completed");
        assert_eq!(mapped[1]["status"], "in_progress");
        assert_eq!(mapped[2]["status"], "pending");
    }
}
