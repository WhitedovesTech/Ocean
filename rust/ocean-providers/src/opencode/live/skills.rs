//! `$name` mentions of skills OpenCode lists, sent with the prompt that makes
//! them: Node's `skillsMentioned`.

use std::{collections::HashSet, time::Duration};

use serde_json::{Value, json};

use super::OpenCodeSession;
use crate::live::codex_params::mentioned_skill_names;

const INVENTORY_TIMEOUT: Duration = Duration::from_secs(5);

impl OpenCodeSession {
    pub(super) async fn skills_mentioned(&self, directory: &str, text: &str) -> Vec<Value> {
        let mut mentions = mentioned_skill_names(text);
        let mut seen = HashSet::new();
        mentions.retain(|name| seen.insert(name.clone()));
        if mentions.is_empty() {
            return Vec::new();
        }
        let mut known = self.list_skills(directory).await;
        // A folder OpenCode is still scanning lists none or some of its skills;
        // its model list answers once the scan has ended.
        if mentions.iter().any(|name| !known.contains(name)) {
            self.listed(directory, "/api/model").await;
            known.extend(self.list_skills(directory).await);
        }
        mentions
            .into_iter()
            .filter(|name| known.contains(name))
            .map(|id| json!({ "id": id }))
            .collect()
    }

    async fn list_skills(&self, directory: &str) -> HashSet<String> {
        self.listed(directory, "/api/skill")
            .await
            .iter()
            .filter_map(|skill| skill["id"].as_str().map(String::from))
            .collect()
    }

    /// The `data` of a list OpenCode keeps for a folder; nothing if it cannot say.
    async fn listed(&self, directory: &str, path: &str) -> Vec<Value> {
        let client = self.server().client.clone();
        let query = [("location[directory]", directory)];
        match tokio::time::timeout(
            INVENTORY_TIMEOUT,
            client.request_json("GET", path, &query, None),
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
