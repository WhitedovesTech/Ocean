//! Image generations and background Code Mode scripts: work a tool call
//! starts and a later report ends. Node's `imageJobs` and `scriptJobs`.

use serde_json::{Value, json};

use super::{
    sessions::OpenCodeSessionTree,
    translator::{ActiveTurnState, OpenTool, emit_tool},
};

pub(crate) struct ImageJob {
    pub id: String,
    pub session_id: String,
    pub model: String,
    /// The file OpenCode names, without its extension.
    pub path: String,
    /// `running`, `completed`, `error` or `cancelled`.
    pub status: String,
    pub previewed: bool,
    tool: OpenTool,
    /// The turn that started it, whose row it is.
    turn: ActiveTurnState,
}

/// The job, saved path and model an image tool's call started.
pub(crate) fn started_image<'a>(
    tool: &OpenTool,
    metadata: Option<&'a Value>,
) -> Option<(&'a str, &'a str, &'a str)> {
    let metadata = metadata.filter(|_| tool.name == "experimental_image_generate")?;
    Some((
        metadata["jobID"].as_str()?,
        metadata["path"].as_str()?,
        metadata["model"].as_str()?,
    ))
}

impl OpenCodeSessionTree {
    /// Keeps the jobs a session's turn started.
    pub(crate) fn keep_jobs(&mut self, session_id: &str, now: &str, events: &mut Vec<Value>) {
        let Some(node) = self.nodes.get_mut(session_id) else {
            return;
        };
        if node.turn.started_images.is_empty() && node.turn.started_scripts.is_empty() {
            return;
        }
        for (id, path, model, tool) in std::mem::take(&mut node.turn.started_images) {
            // A job that already ended keeps its row as it ended.
            if self.images.iter().any(|job| job.id == id) {
                continue;
            }
            self.images.push(ImageJob {
                id,
                session_id: session_id.to_string(),
                model,
                path,
                status: "running".into(),
                previewed: false,
                tool,
                turn: node.turn.clone(),
            });
        }
        for id in std::mem::take(&mut node.turn.started_scripts) {
            // A fast script can report before its call returns.
            if !self.reported_scripts.remove(&id)
                && !self.scripts.iter().any(|(known, _)| *known == id)
            {
                self.scripts.push((id, session_id.to_string()));
            }
        }
        self.sync_roster_ancestors(session_id, now, events);
    }

    pub(crate) fn end_script(&mut self, job_id: &str, now: &str, events: &mut Vec<Value>) {
        match self.scripts.iter().position(|(id, _)| id == job_id) {
            Some(at) => {
                let (_, session_id) = self.scripts.remove(at);
                self.sync_roster_ancestors(&session_id, now, events);
            }
            None => {
                self.reported_scripts.insert(job_id.to_string());
            }
        }
    }

    /// The running scripts and image jobs listed with the sessions `ids` names.
    pub(crate) fn pending_jobs(&self, ids: &[String]) -> Vec<Value> {
        let scripts = self
            .scripts
            .iter()
            .filter(|(_, session)| ids.contains(session))
            .map(|(id, _)| {
                json!({ "taskId": id, "kind": "background_task", "description": "Code Mode script" })
            });
        let images = self
            .images
            .iter()
            .filter(|job| job.status == "running" && ids.contains(&job.session_id))
            .map(|job| {
                json!({
                    "taskId": job.id,
                    "kind": "background_task",
                    "description": format!("Image generation ({})", job.model),
                })
            });
        scripts.chain(images).collect()
    }

    pub(crate) fn script_ids(&self, native_id: &str) -> Vec<String> {
        let sessions = self.sessions_of(native_id);
        self.scripts
            .iter()
            .filter(|(_, session)| sessions.contains(session))
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Ends an image job's row, with its preview when there is one. A finished
    /// job takes only the preview it still lacks.
    pub(crate) fn settle_image(
        &mut self,
        job_id: &str,
        outcome: &str,
        text: &str,
        image: Option<Value>,
        now: &str,
        events: &mut Vec<Value>,
    ) {
        let Some(job) = self.images.iter_mut().find(|job| job.id == job_id) else {
            return;
        };
        let late_preview = job.status == "completed"
            && outcome == "completed"
            && !job.previewed
            && image.is_some();
        if job.status != "running" && !late_preview {
            return;
        }
        job.status = outcome.to_string();
        job.previewed |= image.is_some();
        let status = match outcome {
            "completed" => "completed",
            "error" => "failed",
            _ => "interrupted",
        };
        let mut row = emit_tool(&job.turn, &job.tool, status, Some(text), None, now);
        if let (Some(image), Some(item)) = (image, row.get_mut(1)) {
            let mut content = Vec::new();
            if !text.is_empty() {
                content.push(json!({ "type": "text", "text": text }));
            }
            content.push(image);
            item["turnItem"]["output"] = json!({ "content": content });
        }
        events.extend(row);
        let session_id = job.session_id.clone();
        self.sync_roster_ancestors(&session_id, now, events);
    }
}
