//! One provider instance's sign-in, as Node's `providerAuthFlow.ts` runs it:
//! one flow at a time, owned by the client that started it, published as
//! `ProviderAuthState` values.

use std::{
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use serde_json::{Value, json};
use tokio::sync::{broadcast, watch};

use super::BoxFuture;
use crate::{codex_exact::format_ms_iso, live::random_uuid};

const TIMEOUT: Duration = Duration::from_secs(300);
/// How long a flow told to stop gets to say goodbye to its program.
const STOP_GRACE: Duration = Duration::from_secs(6);
/// States a slow client may fall behind by before it is sent the latest.
const KEPT_STATES: usize = 64;

/// The detail of a `ProviderSetupError`: text safe to show the person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupError {
    pub operation: &'static str,
    pub detail: String,
}

impl SetupError {
    pub fn new(operation: &'static str, detail: impl Into<String>) -> Self {
        Self {
            operation,
            detail: detail.into(),
        }
    }
}

/// Takes the person's answer to the interaction on screen.
pub type Respond = Arc<dyn Fn(&Value) -> Result<(), SetupError> + Send + Sync>;
/// Takes the redirect URL or code the person pasted back.
pub type Complete = Arc<dyn Fn(&str) -> Result<(), SetupError> + Send + Sync>;

/// What the flow says at each step; a provider with its own wording changes it.
#[derive(Debug, Clone)]
pub struct Words {
    pub starting: &'static str,
    pub succeeded: &'static str,
    pub cancelled: &'static str,
    pub logout_failed: &'static str,
    /// Said of a sign-in under way that signing out ends.
    pub cancelled_by_sign_out: Option<&'static str>,
    pub respond_early: &'static str,
    pub respond_sent: &'static str,
    /// Whether the states list the methods to choose from.
    pub lists_methods: bool,
    /// Whether only the watched states carry the interaction and the owner of
    /// the credentials, not the replies to calls.
    pub bare_replies: bool,
}

impl Default for Words {
    fn default() -> Self {
        Self {
            starting: "Starting sign-in.",
            succeeded: "Sign-in complete.",
            cancelled: "Sign-in cancelled.",
            logout_failed: "Could not sign out. Try again.",
            cancelled_by_sign_out: None,
            respond_early: "This sign-in interaction is no longer available.",
            respond_sent: "This sign-in interaction is no longer available.",
            lists_methods: true,
            bare_replies: false,
        }
    }
}

/// What a provider does to sign in and out.
pub trait Backend: Send + Sync + 'static {
    /// The methods offered, the first being the default.
    fn methods(&self) -> Value;
    fn words(&self) -> Words {
        Words::default()
    }
    /// Why a sign-in that ran out of time failed; `phase` is where it was.
    fn expired(&self, _phase: &str) -> &'static str {
        "Sign-in expired. Start again."
    }
    /// Signs in; ends when the program says how it went. It has to watch
    /// [`FlowContext::stopped`] and leave nothing running after it.
    fn authenticate(
        self: Arc<Self>,
        method: String,
        context: FlowContext,
    ) -> BoxFuture<Result<(), SetupError>>;
    /// Signs out and says so.
    fn logout(self: Arc<Self>) -> BoxFuture<Result<String, SetupError>>;
}

/// The running flow, as the provider sees it.
#[derive(Clone)]
pub struct FlowContext {
    flow: Arc<Flow>,
    pub flow_id: String,
    pub callback_mode: Option<String>,
    stopped: watch::Receiver<bool>,
}

impl FlowContext {
    /// Resolves when the person cancelled, signed out or ran out of time.
    pub async fn stopped(&mut self) {
        let _ = self.stopped.wait_for(|stopped| *stopped).await;
    }

    /// Asks the person for something.
    pub fn interact(
        &self,
        interaction: Value,
        respond: Option<Respond>,
        complete: Option<Complete>,
    ) {
        let mut inner = self.flow.lock();
        let Some(active) = inner.active_mut(&self.flow_id) else {
            return;
        };
        active.respond = respond;
        active.complete = complete;
        let url = match interaction["type"].as_str() {
            Some("browser" | "deviceCode") => interaction["url"].clone(),
            _ => Value::Null,
        };
        inner.state["phase"] = json!("waiting");
        inner.state["interaction"] = interaction;
        inner.state["authorizationUrl"] = url;
        inner.state["message"] = json!("Complete sign-in to continue.");
        self.flow.publish(inner);
    }

    /// The answer is in; the provider is now checking it.
    pub fn verifying(&self) {
        self.verifying_with("Checking provider sign-in.");
    }

    pub fn verifying_with(&self, message: &str) {
        let mut inner = self.flow.lock();
        if inner.active_mut(&self.flow_id).is_none() {
            return;
        }
        inner.verifying(message);
        self.flow.publish(inner);
    }

    /// Asks the person for something in the provider's own words, keeping the
    /// link on screen beside it.
    pub fn ask(
        &self,
        interaction: Value,
        respond: Option<Respond>,
        complete: Option<Complete>,
        url: &str,
        message: &str,
    ) {
        let mut inner = self.flow.lock();
        let Some(active) = inner.active_mut(&self.flow_id) else {
            return;
        };
        active.respond = respond;
        active.complete = complete;
        inner.state["phase"] = json!("waiting");
        inner.state["interaction"] = interaction;
        inner.state["authorizationUrl"] = json!(url);
        inner.state["message"] = json!(message);
        self.flow.publish(inner);
    }

    /// Sends the state again, as Node does when something else touches it.
    pub fn republish(&self) {
        let mut inner = self.flow.lock();
        if inner.active_mut(&self.flow_id).is_some() {
            self.flow.publish(inner);
        }
    }

    /// A note on a sign-in that is still starting.
    pub fn still_starting(&self, message: &str) {
        let mut inner = self.flow.lock();
        if inner.active_mut(&self.flow_id).is_none() || inner.state["phase"] != "starting" {
            return;
        }
        inner.state["message"] = json!(message);
        self.flow.publish(inner);
    }
}

struct Active {
    id: String,
    owner: String,
    expires_at: i64,
    respond: Option<Respond>,
    complete: Option<Complete>,
    stop: watch::Sender<bool>,
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Operation {
    Idle,
    Auth,
    Stopping,
}

struct Inner {
    /// Who the published state belongs to; `None` when anyone may see it.
    owner: Option<String>,
    state: Value,
    active: Option<Active>,
    operation: Operation,
}

impl Inner {
    fn published(&self) -> Published {
        Published {
            owner: self.owner.clone(),
            state: self.state.clone(),
            running: self.active.is_some(),
        }
    }

    fn active_mut(&mut self, id: &str) -> Option<&mut Active> {
        self.active.as_mut().filter(|active| active.id == id)
    }

    fn verifying(&mut self, message: &str) {
        if let Some(active) = &mut self.active {
            active.respond = None;
            active.complete = None;
        }
        self.state["phase"] = json!("verifying");
        self.state["interaction"] = Value::Null;
        self.state["authorizationUrl"] = Value::Null;
        self.state["message"] = json!(message);
    }
}

/// A published state, and who may see all of it.
#[derive(Debug, Clone)]
pub struct Published {
    owner: Option<String>,
    state: Value,
    running: bool,
}

impl Published {
    /// The state as `viewer` may see it.
    pub fn view(&self, viewer: &str) -> Value {
        let mut state = self.state.clone();
        if self.owner.as_deref().is_none_or(|owner| owner == viewer) {
            return state;
        }
        for hidden in ["flowId", "authorizationUrl", "interaction", "expiresAt"] {
            state[hidden] = Value::Null;
        }
        if self.running {
            state["message"] = json!("Sign-in is in progress in another client.");
        }
        state
    }
}

pub struct Flow {
    instance_id: String,
    /// Instances with the same key share one saved sign-in.
    pub credential_key: String,
    backend: Arc<dyn Backend>,
    inner: Mutex<Inner>,
    changes: broadcast::Sender<Published>,
}

impl Flow {
    pub fn new(instance_id: &str, credential_key: String, backend: Arc<dyn Backend>) -> Arc<Self> {
        let state = idle(instance_id, &*backend);
        Arc::new(Self {
            instance_id: instance_id.to_string(),
            credential_key,
            backend,
            inner: Mutex::new(Inner {
                owner: None,
                state,
                active: None,
                operation: Operation::Idle,
            }),
            changes: broadcast::Sender::new(KEPT_STATES),
        })
    }

    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn publish(&self, inner: MutexGuard<'_, Inner>) {
        // Sent while locked, so clients see the states in the order they happened.
        let _ = self.changes.send(inner.published());
    }

    /// The flow's last state: as in Node, other clients are still told it is
    /// theirs to wait for, since it is published before the flow is let go.
    fn publish_last(&self, mut inner: MutexGuard<'_, Inner>) {
        let published = inner.published();
        inner.active = None;
        let _ = self.changes.send(published);
    }

    /// The state now, and each one after it.
    pub fn subscribe(&self) -> (Published, broadcast::Receiver<Published>) {
        let inner = self.lock();
        (inner.published(), self.changes.subscribe())
    }

    /// The state as `viewer` may see it.
    pub fn state(&self, viewer: &str) -> Value {
        self.lock().published().view(viewer)
    }

    /// A state as a call's reply carries it.
    fn reply(&self, mut state: Value) -> Value {
        if self.backend.words().bare_replies
            && let Some(fields) = state.as_object_mut()
        {
            fields.remove("interaction");
            fields.remove("credentialOwner");
        }
        state
    }

    /// Whether a sign-in or sign-out is under way.
    pub fn changing(&self) -> bool {
        self.lock().operation != Operation::Idle
    }

    /// Starts a sign-in for `owner`, or rejoins the one it already has.
    /// `before` runs ahead of the provider: it stops the sessions that hold
    /// the old sign-in.
    pub fn start(
        self: &Arc<Self>,
        owner: &str,
        method: Option<String>,
        callback_mode: Option<String>,
        before: BoxFuture<Result<(), SetupError>>,
    ) -> Result<Value, SetupError> {
        let mut inner = self.lock();
        if inner.operation == Operation::Auth
            && inner
                .active
                .as_ref()
                .is_some_and(|active| active.owner == owner)
        {
            return Ok(self.reply(inner.state.clone()));
        }
        if inner.operation != Operation::Idle {
            return Err(SetupError::new(
                "start",
                "Provider setup is already in progress.",
            ));
        }
        let id = random_uuid();
        let expires_at = crate::live::now_ms() + TIMEOUT.as_millis() as i64;
        let (stop, stopped) = watch::channel(false);
        inner.active = Some(Active {
            id: id.clone(),
            owner: owner.to_string(),
            expires_at,
            respond: None,
            complete: None,
            stop,
        });
        inner.operation = Operation::Auth;
        let mut state = idle(&self.instance_id, &*self.backend);
        state["phase"] = json!("starting");
        state["flowId"] = json!(id);
        state["expiresAt"] = json!(format_ms_iso(expires_at));
        state["message"] = json!(self.backend.words().starting);
        inner.state = state.clone();
        inner.owner = Some(owner.to_string());
        let context = FlowContext {
            flow: Arc::clone(self),
            flow_id: id,
            callback_mode,
            stopped,
        };
        self.publish(inner);
        tokio::spawn(Arc::clone(self).run(method, context, before));
        Ok(self.reply(state))
    }

    async fn run(
        self: Arc<Self>,
        method: Option<String>,
        mut context: FlowContext,
        before: BoxFuture<Result<(), SetupError>>,
    ) {
        let id = context.flow_id.clone();
        let methods = self.backend.methods();
        let listed = methods.as_array().map(Vec::as_slice).unwrap_or_default();
        let chooses = self.backend.words().lists_methods;
        let method = method.or_else(|| listed.first()?["id"].as_str().map(String::from));
        let for_provider = context.clone();
        let attempt = async {
            let method = method
                .filter(|method| listed.iter().any(|one| one["id"] == method.as_str()))
                .or_else(|| (!chooses).then(String::new))
                .ok_or_else(|| {
                    SetupError::new(
                        "start",
                        "The provider did not advertise this sign-in method.",
                    )
                })?;
            before.await?;
            Arc::clone(&self.backend)
                .authenticate(method, for_provider)
                .await
        };
        tokio::pin!(attempt);
        let result = tokio::select! {
            result = &mut attempt => result,
            () = tokio::time::sleep(TIMEOUT) => {
                let phase = self.lock().state["phase"].as_str().unwrap_or_default().to_string();
                self.signal_stop(&id);
                let _ = tokio::time::timeout(STOP_GRACE, attempt).await;
                Err(SetupError::new("start", self.backend.expired(&phase)))
            }
            // Cancelled or signed out: that call publishes; only wait out the program.
            () = context.stopped() => {
                let _ = tokio::time::timeout(STOP_GRACE, attempt).await;
                return;
            }
        };
        let mut inner = self.lock();
        if inner.active_mut(&id).is_none() {
            return;
        }
        let (phase, message) = match result {
            Ok(()) => ("succeeded", self.backend.words().succeeded.to_string()),
            Err(error) => ("failed", error.detail),
        };
        inner.state["phase"] = json!(phase);
        inner.state["interaction"] = Value::Null;
        inner.state["authorizationUrl"] = Value::Null;
        inner.state["expiresAt"] = Value::Null;
        inner.state["message"] = json!(message);
        inner.operation = Operation::Idle;
        self.publish_last(inner);
    }

    fn signal_stop(&self, id: &str) {
        if let Some(active) = self.lock().active_mut(id) {
            let _ = active.stop.send(true);
        }
    }

    fn owned<'a>(
        inner: &'a mut Inner,
        owner: &str,
        id: &str,
    ) -> Result<&'a mut Active, SetupError> {
        let live = inner.operation == Operation::Auth;
        inner
            .active
            .as_mut()
            .filter(|active| {
                live && active.owner == owner
                    && active.id == id
                    && crate::live::now_ms() < active.expires_at
            })
            .ok_or_else(|| {
                SetupError::new(
                    "respond",
                    "This sign-in is no longer active in this client.",
                )
            })
    }

    pub fn respond(
        &self,
        owner: &str,
        flow_id: &str,
        interaction_id: &str,
        response: &Value,
    ) -> Result<Value, SetupError> {
        let respond = {
            let mut inner = self.lock();
            let interaction = inner.state["interaction"].clone();
            let words = self.backend.words();
            let early = if inner.state["phase"] == "verifying" {
                words.respond_sent
            } else {
                words.respond_early
            };
            let active = Self::owned(&mut inner, owner, flow_id)?;
            let fits =
                interaction["id"] == interaction_id && interaction["type"] == response["type"];
            active
                .respond
                .clone()
                .filter(|_| fits)
                .ok_or_else(|| SetupError::new("respond", early))?
        };
        respond(response)?;
        Ok(self.reply(self.state(owner)))
    }

    pub fn complete(&self, owner: &str, flow_id: &str, url: &str) -> Result<Value, SetupError> {
        let complete = {
            let mut inner = self.lock();
            let state = inner.state.clone();
            let active = Self::owned(&mut inner, owner, flow_id)?;
            let takes = state["phase"] == "waiting"
                && state["interaction"]["type"] == "browser"
                && state["interaction"]["acceptsCallback"] == true;
            active.complete.clone().filter(|_| takes).ok_or_else(|| {
                SetupError::new("complete", "This sign-in does not accept a redirect URL.")
            })?
        };
        complete(url)?;
        Ok(self.reply(self.state(owner)))
    }

    pub fn cancel(&self, owner: &str, flow_id: &str) -> Result<Value, SetupError> {
        let mut inner = self.lock();
        let _ = Self::owned(&mut inner, owner, flow_id)?.stop.send(true);
        inner.operation = Operation::Idle;
        inner.state["phase"] = json!("cancelled");
        inner.state["interaction"] = Value::Null;
        inner.state["authorizationUrl"] = Value::Null;
        inner.state["expiresAt"] = Value::Null;
        inner.state["message"] = json!(self.backend.words().cancelled);
        let state = inner.state.clone();
        self.publish_last(inner);
        Ok(self.reply(state))
    }

    /// Signs out, ending any sign-in under way first.
    pub async fn logout(
        &self,
        before: BoxFuture<Result<(), SetupError>>,
    ) -> Result<Value, SetupError> {
        {
            let mut inner = self.lock();
            if inner.operation == Operation::Stopping {
                return Err(SetupError::new(
                    "logout",
                    "Provider setup is already stopping.",
                ));
            }
            inner.operation = Operation::Stopping;
            if let Some(active) = inner.active.take() {
                let _ = active.stop.send(true);
                if let Some(message) = self.backend.words().cancelled_by_sign_out {
                    inner.state["phase"] = json!("cancelled");
                    inner.state["interaction"] = Value::Null;
                    inner.state["authorizationUrl"] = Value::Null;
                    inner.state["expiresAt"] = Value::Null;
                    inner.state["message"] = json!(message);
                    self.publish(inner);
                }
            }
        }
        let result = async {
            before.await?;
            Arc::clone(&self.backend).logout().await
        }
        .await;
        let mut inner = self.lock();
        let mut state = idle(&self.instance_id, &*self.backend);
        match &result {
            Ok(message) => state["message"] = json!(message),
            Err(_) => {
                state["phase"] = json!("failed");
                state["message"] = json!(self.backend.words().logout_failed);
            }
        }
        inner.owner = None;
        inner.state = state.clone();
        inner.operation = Operation::Idle;
        self.publish(inner);
        result.map(|_| self.reply(state))
    }

    /// Another instance changed the sign-in this one shares.
    pub fn invalidate(&self) {
        let mut inner = self.lock();
        if inner.operation != Operation::Idle {
            return;
        }
        let mut state = idle(&self.instance_id, &*self.backend);
        state["message"] = json!("This provider's shared sign-in changed.");
        inner.owner = None;
        inner.state = state;
        self.publish(inner);
    }

    /// Stops a flow under way, as when Settings replace the instance.
    pub fn close(&self) {
        let mut inner = self.lock();
        if let Some(active) = inner.active.take() {
            let _ = active.stop.send(true);
        }
        inner.operation = Operation::Stopping;
    }
}

fn idle(instance_id: &str, backend: &dyn Backend) -> Value {
    let mut state = json!({
        "instanceId": instance_id,
        "phase": "idle",
        "flowId": null,
        "authorizationUrl": null,
        "expiresAt": null,
        "message": null,
        "interaction": null,
        "credentialOwner": "provider",
    });
    if backend.words().lists_methods {
        state["methods"] = backend.methods();
    }
    state
}
