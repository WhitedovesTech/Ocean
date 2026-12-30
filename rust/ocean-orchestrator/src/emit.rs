//! Collects one command's events and effects.

use serde_json::{Value, json};

use crate::{CancelUnsettledEffects, Env, PendingEffect, PendingEvent, Plan};

/// The routing fields beside an event's payload.
#[derive(Debug, Default, Clone)]
pub(crate) struct Meta<'a> {
    pub run_id: Option<&'a str>,
    pub node_id: Option<&'a str>,
    pub provider_instance_id: Option<&'a str>,
    pub driver: Option<&'a str>,
}

impl<'a> Meta<'a> {
    pub fn provider(provider_instance_id: &'a str) -> Self {
        Self {
            provider_instance_id: Some(provider_instance_id),
            ..Self::default()
        }
    }

    pub fn run(run_id: &'a str, provider_instance_id: &'a str) -> Self {
        Self {
            run_id: Some(run_id),
            provider_instance_id: Some(provider_instance_id),
            ..Self::default()
        }
    }

    pub fn node(mut self, node_id: &'a str) -> Self {
        self.node_id = Some(node_id);
        self
    }

    pub fn driver(mut self, driver: &'a str) -> Self {
        self.driver = Some(driver);
        self
    }
}

pub struct Emitter {
    command_id: String,
    plan: Plan,
}

impl Emitter {
    pub fn new(command_id: &str) -> Self {
        Self {
            command_id: command_id.to_string(),
            plan: Plan::default(),
        }
    }

    pub fn command_id(&self) -> &str {
        &self.command_id
    }

    /// What the command has written so far.
    pub(crate) fn events(&self) -> &[PendingEvent] {
        &self.plan.events
    }

    pub(crate) fn event(
        &mut self,
        env: &mut Env<'_>,
        event_type: &str,
        thread_id: &str,
        meta: Meta<'_>,
        payload: Value,
    ) {
        let now = env.now_iso();
        self.event_at(env, &now, event_type, thread_id, meta, payload);
    }

    /// An event the command dates itself.
    pub(crate) fn event_at(
        &mut self,
        env: &mut Env<'_>,
        occurred_at: &str,
        event_type: &str,
        thread_id: &str,
        meta: Meta<'_>,
        payload: Value,
    ) {
        let owned = |value: Option<&str>| value.map(str::to_string);
        self.plan.events.push(PendingEvent {
            event_id: format!("event:{}", env.ids.uuid_v7()),
            thread_id: thread_id.to_string(),
            event_type: event_type.to_string(),
            occurred_at: occurred_at.to_string(),
            payload,
            run_id: owned(meta.run_id),
            node_id: owned(meta.node_id),
            driver: owned(meta.driver),
            provider_instance_id: owned(meta.provider_instance_id),
            raw_event_id: None,
            cleanup: None,
        });
    }

    /// Queues an effect. `key` completes `effect:<command>:<type>` in its id.
    pub(crate) fn effect(&mut self, thread_id: &str, key: &str, request: Value) {
        let effect_type = request
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let effect_id = if key.is_empty() {
            format!("effect:{}:{effect_type}", self.command_id)
        } else {
            format!("effect:{}:{effect_type}:{key}", self.command_id)
        };
        self.plan.effects.push(PendingEffect {
            effect_id,
            command_id: self.command_id.clone(),
            thread_id: thread_id.to_string(),
            effect_type,
            payload: json!(request),
            available_at: None,
        });
    }

    /// Takes over what another decision of the same command wrote.
    pub(crate) fn append(&mut self, other: Emitter) {
        let plan = other.finish();
        self.plan.events.extend(plan.events);
        self.plan.effects.extend(plan.effects);
        if plan.cancel_unsettled_effects.is_some() {
            self.plan.cancel_unsettled_effects = plan.cancel_unsettled_effects;
        }
    }

    /// The last event records cleanup, so the thread's activity time stays.
    pub(crate) fn mark_cleanup(&mut self) {
        if let Some(event) = self.plan.events.last_mut() {
            event.cleanup = Some(true);
        }
    }

    /// An event built elsewhere.
    pub(crate) fn push(&mut self, event: PendingEvent) {
        self.plan.events.push(event);
    }

    /// The checkpoint capture that follows a settled run.
    pub(crate) fn capture_effect(&mut self, thread_id: &str, run_id: &str, scope_id: &str) {
        self.plan.effects.push(PendingEffect {
            effect_id: format!("effect:checkpoint.capture:{run_id}"),
            command_id: format!("command:effect:checkpoint.capture:{run_id}"),
            thread_id: thread_id.to_string(),
            effect_type: "checkpoint.capture".to_string(),
            payload: json!({
                "type": "checkpoint.capture",
                "runId": run_id,
                "scopeId": scope_id,
            }),
            available_at: None,
        });
    }

    pub(crate) fn cancel_effects(
        &mut self,
        thread_ids: Vec<String>,
        effect_types: &[&str],
        reason: String,
    ) {
        self.plan.cancel_unsettled_effects = Some(CancelUnsettledEffects {
            thread_ids,
            effect_types: effect_types.iter().map(ToString::to_string).collect(),
            reason,
        });
    }

    /// Stop also stops every delegated task under the thread.
    pub(crate) fn stop_delegated_tasks(&mut self, command: &Value) {
        let mut request = json!({ "type": "delegated-tasks.stop" });
        if let Some(reason) = command.get("reason") {
            request["reason"] = reason.clone();
        }
        let thread_id = command["threadId"].as_str().unwrap_or_default().to_string();
        self.effect(&thread_id, "", request);
    }

    pub(crate) fn push_effect(&mut self, effect: PendingEffect) {
        self.plan.effects.push(effect);
    }

    pub fn finish(self) -> Plan {
        self.plan
    }
}
