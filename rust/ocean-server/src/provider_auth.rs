//! `provider.auth.*`, as Node's `ProviderAuthService` serves it: one sign-in
//! flow for each instance, shared by the clients, owned by the one that began it.
//!
//! Node also stops a provider's running sessions when its sign-in changes. The
//! engine offers no call for that yet, so sessions here keep the old sign-in
//! until they end.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use crate::orchestrator::engine::Engine;
use ocean_contracts::generated_contracts::rpc;
use ocean_providers::live::auth::{self, BoxFuture, Changed, Flow, Published, SetupError};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::sync::broadcast::{self, error::RecvError};

use crate::provider_registry::ProviderRegistry;

pub(crate) const STREAM: &str = "provider.auth.subscribe";

pub(crate) fn is_method(tag: &str) -> bool {
    matches!(
        tag,
        "provider.auth.start"
            | "provider.auth.respond"
            | "provider.auth.complete"
            | "provider.auth.cancel"
            | "provider.auth.logout"
            | "provider.auth.removeMethod"
    )
}

/// The instances' flows, and how each flow's last attempt began.
#[derive(Default)]
pub(crate) struct SignIns {
    flows: Mutex<HashMap<String, (String, Arc<Flow>)>>,
    /// Instance to the last flow and whether it began signed out.
    attempts: Mutex<HashMap<String, (String, bool)>>,
    /// Starting and signing out take turns, so shared sign-ins cannot race.
    changing: tokio::sync::Mutex<()>,
}

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}

fn refused(instance_id: &str, error: &SetupError) -> Value {
    json!({
        "_tag": "ProviderSetupError",
        "instanceId": instance_id,
        "operation": error.operation,
        "detail": error.detail,
    })
}

/// The instance's flow, built anew when Settings changed what it runs.
fn flow(
    registry: &Arc<ProviderRegistry>,
    instance_id: &str,
    operation: &'static str,
) -> Result<Arc<Flow>, SetupError> {
    let unsupported = || {
        SetupError::new(
            operation,
            "This provider does not support sign-in in Ocean.",
        )
    };
    let Some((config, fingerprint)) = registry.sign_in_target(instance_id) else {
        if let Some((_, old)) = lock(&registry.sign_ins.flows).remove(instance_id) {
            old.close();
        }
        return Err(SetupError::new(
            operation,
            "This provider instance is no longer available.",
        ));
    };
    let mut flows = lock(&registry.sign_ins.flows);
    if let Some((built, flow)) = flows.get(instance_id)
        && *built == fingerprint
    {
        return Ok(Arc::clone(flow));
    }
    let checked = Arc::downgrade(registry);
    let id = instance_id.to_string();
    let changed: Changed = Arc::new(move || {
        let registry = checked.upgrade();
        let id = id.clone();
        Box::pin(async move {
            if let Some(registry) = registry {
                registry.refresh(Some(vec![id])).await;
            }
        })
    });
    let published = Arc::downgrade(registry);
    let id = instance_id.to_string();
    let publish: auth::Publish = Arc::new(move |change| {
        let registry = published.upgrade();
        let id = id.clone();
        Box::pin(async move {
            if let Some(registry) = registry {
                registry.change_row(&id, change);
            }
        })
    });
    let built = auth::flow(instance_id, config, changed, publish).ok_or_else(unsupported)?;
    if let Some((_, old)) = flows.insert(instance_id.to_string(), (fingerprint, Arc::clone(&built)))
    {
        old.close();
    }
    Ok(built)
}

/// The other instances that keep their sign-in where this one does. Node
/// builds every instance's flow at startup, so each one here gets its own too.
fn sharing(registry: &Arc<ProviderRegistry>, instance_id: &str, key: &str) -> Vec<Arc<Flow>> {
    for id in registry.instance_ids() {
        // One that cannot be signed in shares nothing.
        let _ = flow(registry, &id, "start");
    }
    lock(&registry.sign_ins.flows)
        .iter()
        .filter(|(id, (_, flow))| *id != instance_id && flow.credential_key == key)
        .map(|(_, (_, flow))| Arc::clone(flow))
        .collect()
}

/// Node's `stopSessions`, before a sign-in or sign-out: the running sessions of
/// this instance and of those sharing its sign-in end, and the others show
/// that it changed.
fn before_change(
    engine: Option<Arc<Engine>>,
    instance_id: &str,
    others: Vec<Arc<Flow>>,
) -> BoxFuture<Result<(), SetupError>> {
    let affected: Vec<String> = std::iter::once(instance_id)
        .chain(others.iter().map(|other| other.instance_id()))
        .map(String::from)
        .collect();
    Box::pin(async move {
        if let Some(engine) = engine {
            let affected: Vec<&str> = affected.iter().map(String::as_str).collect();
            engine
                .end_provider_sessions(&affected, "Provider sign-in changed.")
                .await;
        }
        for other in others {
            other.invalidate();
        }
        Ok(())
    })
}

fn check_shared(
    registry: &Arc<ProviderRegistry>,
    instance_id: &str,
    flow: &Flow,
    operation: &'static str,
) -> Result<(), SetupError> {
    if sharing(registry, instance_id, &flow.credential_key)
        .iter()
        .any(|other| other.changing())
    {
        return Err(SetupError::new(
            operation,
            "Another provider instance is changing this shared sign-in. Finish or cancel it first.",
        ));
    }
    Ok(())
}

fn fits<T: DeserializeOwned>(payload: &Value) -> bool {
    T::deserialize(payload).is_ok()
}

fn accepts(tag: &str, payload: &Value) -> bool {
    match tag {
        "provider.auth.start" => fits::<rpc::provider_auth_start_Request>(payload),
        "provider.auth.respond" => fits::<rpc::provider_auth_respond_Request>(payload),
        "provider.auth.complete" => fits::<rpc::provider_auth_complete_Request>(payload),
        "provider.auth.cancel" => fits::<rpc::provider_auth_cancel_Request>(payload),
        "provider.auth.logout" => fits::<rpc::provider_auth_logout_Request>(payload),
        "provider.auth.removeMethod" => fits::<rpc::provider_auth_removeMethod_Request>(payload),
        STREAM => fits::<rpc::provider_auth_subscribe_Request>(payload),
        _ => false,
    }
}

async fn run(
    registry: &Arc<ProviderRegistry>,
    engine: Option<Arc<Engine>>,
    tag: &str,
    owner: &str,
    instance_id: &str,
    payload: &Value,
) -> Result<Value, SetupError> {
    let text = |name: &str| {
        payload[name]
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_string()
    };
    let optional = |name: &str| payload[name].as_str().map(|value| value.trim().to_string());
    match tag {
        "provider.auth.start" => {
            let _turn = registry.sign_ins.changing.lock().await;
            let flow = flow(registry, instance_id, "start")?;
            check_shared(registry, instance_id, &flow, "start")?;
            // Unknown is no proof: until the first check, the account may well be signed in.
            let signed_out =
                registry.auth_status(instance_id).as_deref() == Some("unauthenticated");
            let others = sharing(registry, instance_id, &flow.credential_key);
            let state = flow.start(
                owner,
                optional("methodId"),
                optional("callbackMode"),
                before_change(engine, instance_id, others),
            )?;
            let id = state["flowId"].as_str().unwrap_or_default().to_string();
            let mut attempts = lock(&registry.sign_ins.attempts);
            // Starting again while a sign-in runs rejoins the same flow.
            if attempts
                .get(instance_id)
                .is_none_or(|(last, _)| *last != id)
            {
                attempts.insert(instance_id.to_string(), (id, signed_out));
            }
            Ok(state)
        }
        "provider.auth.respond" => flow(registry, instance_id, "respond")?.respond(
            owner,
            &text("flowId"),
            &text("interactionId"),
            &payload["response"],
        ),
        "provider.auth.complete" => flow(registry, instance_id, "complete")?.complete(
            owner,
            &text("flowId"),
            payload["callbackUrl"].as_str().unwrap_or_default(),
        ),
        "provider.auth.cancel" => {
            flow(registry, instance_id, "cancel")?.cancel(owner, &text("flowId"))
        }
        "provider.auth.logout" => {
            let _turn = registry.sign_ins.changing.lock().await;
            let flow = flow(registry, instance_id, "logout")?;
            check_shared(registry, instance_id, &flow, "logout")?;
            lock(&registry.sign_ins.attempts).remove(instance_id);
            let others = sharing(registry, instance_id, &flow.credential_key);
            flow.logout(before_change(engine, instance_id, others))
                .await
        }
        _ => {
            flow(registry, instance_id, "removeMethod")?;
            Err(SetupError::new(
                "removeMethod",
                "This provider does not support removing saved sign-in methods.",
            ))
        }
    }
}

/// `/logout` typed in a chat signs out as Settings does.
pub(crate) fn sign_out_from_chats(registry: Arc<ProviderRegistry>, engine: &Arc<Engine>) {
    let sessions = Arc::downgrade(engine);
    engine.set_sign_out(Arc::new(move |instance_id| {
        let (registry, engine) = (registry.clone(), sessions.upgrade());
        Box::pin(async move {
            let payload = json!({ "instanceId": instance_id });
            run(
                &registry,
                engine,
                "provider.auth.logout",
                "",
                &instance_id,
                &payload,
            )
            .await
            .map(drop)
            .map_err(|error| error.detail)
        })
    }));
}

/// Answers a request `is_method` accepts; `None` for a payload the contract refuses.
pub(crate) async fn answer(
    registry: Option<Arc<ProviderRegistry>>,
    engine: Option<Arc<Engine>>,
    tag: &str,
    owner: &str,
    payload: &Value,
) -> Option<Result<Value, Value>> {
    if !accepts(tag, payload) {
        return None;
    }
    let instance_id = payload["instanceId"].as_str().unwrap_or_default().trim();
    let result = match registry {
        Some(registry) => run(&registry, engine, tag, owner, instance_id, payload).await,
        None => Err(SetupError::new(
            "start",
            "This provider instance is no longer available.",
        )),
    };
    Some(result.map_err(|error| refused(instance_id, &error)))
}

/// One client's view of an instance's sign-in.
pub(crate) struct Watch {
    registry: Arc<ProviderRegistry>,
    instance_id: String,
    owner: String,
    providers: broadcast::Receiver<()>,
    flow: Option<(Arc<Flow>, broadcast::Receiver<Published>)>,
    last: Option<Value>,
}

impl Watch {
    /// `None` for a payload the contract refuses.
    pub(crate) fn new(
        registry: Arc<ProviderRegistry>,
        owner: String,
        payload: &Value,
    ) -> Option<Self> {
        if !accepts(STREAM, payload) {
            return None;
        }
        let instance_id = payload["instanceId"].as_str()?.trim().to_string();
        Some(Self {
            providers: registry.subscribe(),
            registry,
            instance_id,
            owner,
            flow: None,
            last: None,
        })
    }

    /// A failure is outdated when an account that was signed out at the start
    /// is signed in now: the login came some other way.
    fn current(&self, mut state: Value) -> Value {
        let ended = matches!(state["phase"].as_str(), Some("failed" | "cancelled"));
        let began_signed_out = lock(&self.registry.sign_ins.attempts)
            .get(&self.instance_id)
            .is_some_and(|(_, signed_out)| *signed_out);
        if ended
            && began_signed_out
            && self.registry.auth_status(&self.instance_id).as_deref() == Some("authenticated")
        {
            state["phase"] = json!("idle");
            state["flowId"] = Value::Null;
            state["message"] = Value::Null;
        }
        state
    }

    /// Follows the instance's flow, giving its state when Settings replaced it.
    fn follow(&mut self) -> Result<Option<Published>, Value> {
        let found = flow(&self.registry, &self.instance_id, "subscribe")
            .map_err(|error| refused(&self.instance_id, &error))?;
        if self
            .flow
            .as_ref()
            .is_some_and(|(held, _)| Arc::ptr_eq(held, &found))
        {
            return Ok(None);
        }
        let (now, changes) = found.subscribe();
        self.flow = Some((found, changes));
        Ok(Some(now))
    }

    /// The next state to send. Each one the flow publishes is sent, repeats
    /// included, as Node does; a state read again is sent only if it changed.
    pub(crate) async fn next(&mut self) -> Result<Value, Value> {
        let mut read = self.follow()?;
        loop {
            if let Some(published) = read.take() {
                let state = self.current(published.view(&self.owner));
                if self.last.as_ref() != Some(&state) {
                    return Ok(self.sent(state));
                }
                continue;
            }
            let Some((flow, changes)) = &mut self.flow else {
                read = self.follow()?;
                continue;
            };
            let flow = Arc::clone(flow);
            // Settings can replace the instance, and a check can sign it in.
            tokio::select! {
                changed = changes.recv() => match changed {
                    Ok(published) => {
                        let state = self.current(published.view(&self.owner));
                        return Ok(self.sent(state));
                    }
                    // States were missed or the flow ended: read it afresh.
                    Err(RecvError::Lagged(_) | RecvError::Closed) => self.flow = None,
                },
                _ = self.providers.recv() => {
                    read = self.follow()?;
                    if read.is_none() {
                        // A status check may have outdated the last failure.
                        let state = self.current(flow.state(&self.owner));
                        // States are queued as they are made, so one this
                        // read saw may still be waiting to be sent in turn.
                        let queued = self.flow.as_ref().is_some_and(|(_, one)| !one.is_empty());
                        if !queued && self.last.as_ref() != Some(&state) {
                            return Ok(self.sent(state));
                        }
                    }
                }
            }
        }
    }

    fn sent(&mut self, state: Value) -> Value {
        self.last = Some(state.clone());
        state
    }
}
