//! What ends an image job or a Code Mode script: a report, a reconnect's
//! reading of OpenCode, or a Stop. Node's `imageReport`, `recoverImages` and
//! `recoverScripts`.

use std::{path::Path, time::Duration};

use base64::Engine as _;
use serde_json::{Value, json};

use super::{OpenCodeSession, now_iso};
use crate::{ids, opencode::http::SseStreamEvent};

const REPORT_SOURCE: &str = "experimental_image_generate";
const INVENTORY_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;

fn preview_mime(path: &str) -> Option<&'static str> {
    let extension = Path::new(path).extension()?.to_str()?.to_ascii_lowercase();
    match extension.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        _ => None,
    }
}

/// The file a completion notice names, when it is this job's.
fn saved_path<'a>(text: &'a str, stem: &str) -> Option<&'a str> {
    let line = text.split_once("Saved image: ")?.1.split('\n').next()?;
    let (path, note) = line.rsplit_once(" (")?;
    (note.contains(").") && path.starts_with(&format!("{stem}."))).then_some(path)
}

impl OpenCodeSession {
    /// Takes a report of an image job's end out of the events.
    pub(super) fn image_report(&self, event: &SseStreamEvent) {
        let SseStreamEvent::Event(payload) = event else {
            return;
        };
        if payload["type"] != "session.inbox.enqueued" {
            return;
        }
        let item = &payload["data"]["item"];
        if item["type"] != "synthetic" {
            return;
        }
        let report = item["payload"].clone();
        if report["metadata"]["source"] != REPORT_SOURCE {
            return;
        }
        if let Some(session) = self.me.upgrade() {
            tokio::spawn(async move { session.settle_image(&report).await });
        }
    }

    /// Ends the job `report` names, reading the picture it saved.
    async fn settle_image(&self, report: &Value) {
        let metadata = &report["metadata"];
        let (Some(job_id), Some(outcome @ ("completed" | "error" | "cancelled"))) =
            (metadata["jobID"].as_str(), metadata["state"].as_str())
        else {
            return;
        };
        let text = report["text"].as_str().unwrap_or_default();
        let Some((stem, directory)) = self.state.lock().ok().and_then(|st| {
            let job = st.tree.images.iter().find(|job| job.id == job_id)?;
            Some((job.path.clone(), st.directory.clone()))
        }) else {
            return;
        };
        let image = match saved_path(text, &stem).filter(|_| outcome == "completed") {
            Some(path) => tokio::time::timeout(INVENTORY_TIMEOUT, self.preview(path, &directory))
                .await
                .ok()
                .flatten(),
            None => None,
        };
        let now = now_iso(&self.hooks);
        let mut events = Vec::new();
        if let Ok(mut st) = self.state.lock() {
            st.tree
                .settle_image(job_id, outcome, text, image, &now, &mut events);
        }
        self.emit_all(events);
    }

    /// The picture at `path` as a tool's output shows it. OpenCode confines
    /// reads to the location asked for, so a file elsewhere names its own.
    async fn preview(&self, path: &str, directory: &str) -> Option<Value> {
        let mime = preview_mime(path)?;
        let server = self.server();
        let bytes = if server.external {
            let file = Path::new(path);
            let (location, name) = match file.strip_prefix(directory) {
                Ok(inside) => (directory.to_string(), inside.to_str()?.to_string()),
                Err(_) => (
                    file.parent()?.to_str()?.to_string(),
                    file.file_name()?.to_str()?.to_string(),
                ),
            };
            let route = format!("/api/fs/read/{}", ids::encode(&name));
            let query = [("location[directory]", location.as_str())];
            let reply = server
                .client
                .request("GET", &route, &query, None)
                .await
                .ok()?;
            (reply.status == 200).then_some(reply.body)?
        } else {
            let size = std::fs::metadata(path).ok()?.len();
            if size > MAX_IMAGE_BYTES as u64 {
                return None;
            }
            std::fs::read(path).ok()?
        };
        (bytes.len() <= MAX_IMAGE_BYTES).then(|| {
            let data = base64::engine::general_purpose::STANDARD.encode(bytes);
            json!({ "type": "image", "mimeType": mime, "data": data })
        })
    }

    /// After a reconnect: reports that arrived unheard, and scripts that ended.
    pub(super) async fn recover_jobs(&self) {
        let (images, scripts) = match self.state.lock() {
            Ok(st) => (
                st.tree
                    .images
                    .iter()
                    .filter(|job| job.status == "running")
                    .map(|job| job.session_id.clone())
                    .collect::<Vec<_>>(),
                st.tree
                    .scripts
                    .iter()
                    .map(|(id, session)| (id.clone(), session.clone()))
                    .collect::<Vec<_>>(),
            ),
            Err(_) => return,
        };
        let server = self.server();
        for session_id in unique(images) {
            let path = format!("/api/session/{}/message", ids::encode(&session_id));
            let query = [("type", "synthetic"), ("limit", "100")];
            for message in self.listed_data(&path, &query).await {
                if message["metadata"]["source"] == REPORT_SOURCE {
                    self.settle_image(&message).await;
                }
            }
            if !super::mcp_servers::older_than_2_2_6(&server.version) {
                let query = [("sessionID", session_id.as_str()), ("kind", "image")];
                for job in self.listed_data("/api/experimental/job", &query).await {
                    let (Some(id), Some(state)) = (job["id"].as_str(), job["status"].as_str())
                    else {
                        continue;
                    };
                    if state == "running" || job["sessionID"] != session_id.as_str() {
                        continue;
                    }
                    let text = format!(
                        "Image generation {state}. Output path: {} ({}).",
                        job["path"].as_str().unwrap_or_default(),
                        job["model"].as_str().unwrap_or_default(),
                    );
                    self.settle_image(&json!({
                        "text": text,
                        "metadata": { "source": REPORT_SOURCE, "jobID": id, "state": state },
                    }))
                    .await;
                }
            }
        }
        for session_id in unique(scripts.iter().map(|(_, session)| session.clone()).collect()) {
            let query = [
                ("sessionID", session_id.as_str()),
                ("kind", "codemode"),
                ("status", "running"),
            ];
            let running = self.listed_data("/api/experimental/job", &query).await;
            let now = now_iso(&self.hooks);
            let mut events = Vec::new();
            if let Ok(mut st) = self.state.lock() {
                for (id, _) in scripts.iter().filter(|(_, session)| *session == session_id) {
                    if !running.iter().any(|job| job["id"] == id.as_str()) {
                        st.tree.end_script(id, &now, &mut events);
                    }
                }
            }
            self.emit_all(events);
        }
    }

    async fn listed_data(&self, path: &str, query: &[(&str, &str)]) -> Vec<Value> {
        let client = self.server().client.clone();
        match tokio::time::timeout(
            INVENTORY_TIMEOUT,
            client.request_json("GET", path, query, None),
        )
        .await
        {
            Ok(Ok(Some(mut body))) => match body["data"].take() {
                Value::Array(entries) => entries,
                _ => Vec::new(),
            },
            _ => Vec::new(),
        }
    }
}

fn unique(mut ids: Vec<String>) -> Vec<String> {
    ids.sort();
    ids.dedup();
    ids
}
