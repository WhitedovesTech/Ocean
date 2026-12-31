//! What a decision hands to the writer.

use serde_json::{Map, Value, json};

#[derive(Debug, Clone)]
pub struct PendingEvent {
    pub event_id: String,
    pub thread_id: String,
    pub event_type: String,
    pub occurred_at: String,
    pub payload: Value,
    pub run_id: Option<String>,
    pub node_id: Option<String>,
    pub driver: Option<String>,
    pub provider_instance_id: Option<String>,
    pub raw_event_id: Option<String>,
    pub cleanup: Option<bool>,
}

impl PendingEvent {
    pub fn metadata_json(&self) -> Value {
        let mut map = Map::new();
        if let Some(v) = &self.run_id {
            map.insert("runId".to_string(), json!(v));
        }
        if let Some(v) = &self.node_id {
            map.insert("nodeId".to_string(), json!(v));
        }
        if let Some(v) = &self.driver {
            map.insert("driver".to_string(), json!(v));
        }
        if let Some(v) = &self.provider_instance_id {
            map.insert("providerInstanceId".to_string(), json!(v));
        }
        if let Some(v) = &self.raw_event_id {
            map.insert("rawEventId".to_string(), json!(v));
        }
        if let Some(v) = self.cleanup {
            map.insert("cleanup".to_string(), json!(v));
        }
        Value::Object(map)
    }

    pub fn actor_kind(&self) -> &'static str {
        if self.raw_event_id.is_some() {
            "provider"
        } else {
            "server"
        }
    }
}

#[derive(Debug, Clone)]
pub struct PendingEffect {
    pub effect_id: String,
    pub command_id: String,
    pub thread_id: String,
    pub effect_type: String,
    pub payload: Value,
    pub available_at: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CancelUnsettledEffects {
    pub thread_ids: Vec<String>,
    pub effect_types: Vec<String>,
    pub reason: String,
}

#[derive(Debug, Clone, Default)]
pub struct Plan {
    pub events: Vec<PendingEvent>,
    pub effects: Vec<PendingEffect>,
    pub cancel_unsettled_effects: Option<CancelUnsettledEffects>,
    /// Stored context usage wins over the provider threads these events carry.
    pub keep_stored_context_usage: bool,
    /// A steered message the provider read when its next prompt began takes
    /// the last position of its run.
    pub move_turn_item_to_end: Option<String>,
}
