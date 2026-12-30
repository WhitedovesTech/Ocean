//! Installing a provider's CLI with its vendor's own script, as Node's
//! `VendorCliInstallation` does: one install per driver, published as
//! `ProviderInstallState` values. Ocean's own managed downloads (a second Codex
//! account, Antigravity without `agy`) are not ported.

use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use ocean_contracts::generated_contracts::rpc;
use ocean_providers::live::{
    Environment, ProviderConfig, ProviderKind,
    install::{self, InstallError, Vendor},
    random_uuid,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::{
    sync::broadcast::{self, error::RecvError},
    task::AbortHandle,
};

use crate::{provider_registry::ProviderRegistry, server_config::SERVER_VERSION};

pub(crate) const STREAM: &str = "provider.install.subscribe";

pub(crate) fn is_method(tag: &str) -> bool {
    matches!(
        tag,
        "provider.install.start" | "provider.install.cancel" | "provider.install.remove"
    )
}

/// States a slow client may fall behind by before it is sent the latest.
const KEPT_STATES: usize = 32;

struct Driver {
    state: Value,
    changes: broadcast::Sender<Value>,
    running: Option<Running>,
}

struct Running {
    operation: String,
    environment: Environment,
    task: AbortHandle,
}

/// Each driver's install, running or last finished.
#[derive(Default)]
pub(crate) struct Installs {
    drivers: Mutex<HashMap<&'static str, Driver>>,
}

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}

fn idle(driver: &str) -> Value {
    json!({
        "driver": driver,
        "operationId": null,
        "phase": "idle",
        "downloadedBytes": 0,
        "totalBytes": null,
        "version": null,
        "installedVersion": null,
        "canRemove": false,
        "message": null,
    })
}

impl Driver {
    fn publish(&mut self, state: Value) {
        self.state = state.clone();
        // Sent while locked, so clients see the states in order.
        let _ = self.changes.send(state);
    }
}

impl Installs {
    fn driver<R>(&self, vendor: Vendor, use_it: impl FnOnce(&mut Driver) -> R) -> R {
        let mut drivers = lock(&self.drivers);
        let entry = drivers.entry(vendor.driver()).or_insert_with(|| Driver {
            state: idle(vendor.driver()),
            changes: broadcast::Sender::new(KEPT_STATES),
            running: None,
        });
        use_it(entry)
    }
}

/// Changes the state of `operation`, if it is still the driver's.
fn update(installs: &Installs, vendor: Vendor, operation: &str, change: Value) {
    installs.driver(vendor, |driver| {
        if driver.state["operationId"] != operation {
            return;
        }
        let mut state = driver.state.clone();
        if let (Some(state), Value::Object(change)) = (state.as_object_mut(), change) {
            state.extend(change);
        }
        driver.publish(state);
    });
}

struct Refused {
    operation: &'static str,
    detail: String,
}

fn refused(operation: &'static str, detail: impl Into<String>) -> Refused {
    Refused {
        operation,
        detail: detail.into(),
    }
}

/// What installing this instance's program means.
struct Route {
    vendor: Vendor,
    config: ProviderConfig,
}

fn route(
    registry: &ProviderRegistry,
    instance_id: &str,
    operation: &'static str,
    refuse_custom: bool,
) -> Result<Route, Refused> {
    let unavailable = || {
        refused(
            operation,
            "Installation is not available for this provider instance.",
        )
    };
    let (config, _) = registry
        .sign_in_target(instance_id)
        .ok_or_else(unavailable)?;
    let vendor = match config.kind {
        ProviderKind::Codex => Vendor::Codex,
        ProviderKind::Claude => Vendor::Claude,
        ProviderKind::Antigravity => Vendor::Antigravity,
        ProviderKind::OpenCode => return Err(unavailable()),
    };
    let custom = config.binary_path.trim();
    if refuse_custom && !custom.is_empty() && custom != vendor.binary() {
        return Err(refused(
            operation,
            "This instance uses a custom executable. Clear its binary path to manage installation in Ocean.",
        ));
    }
    Ok(Route { vendor, config })
}

fn managed(route: &Route) -> bool {
    route.vendor == Vendor::Codex && route.config.settings["setupMode"] == "managed"
}

const NO_MANAGED: &str = "Ocean's own download of this program is not in this server yet. Install it on this computer and use it instead.";

async fn run(
    registry: Arc<ProviderRegistry>,
    vendor: Vendor,
    operation: String,
    environment: Environment,
    base_dir: std::path::PathBuf,
) {
    let installs = &registry.installs;
    let name = vendor.name();
    let verify = || install::verify(vendor, &environment, &base_dir, SERVER_VERSION);
    let outcome: Result<install::Installed, InstallError> = async {
        if let Ok(found) = verify().await {
            return Ok(found);
        }
        update(
            installs,
            vendor,
            &operation,
            json!({"phase": "downloading", "message": format!("Running the {name} installer.")}),
        );
        install::run_script(vendor, &environment).await?;
        update(
            installs,
            vendor,
            &operation,
            json!({"phase": "verifying", "message": format!("Checking the new {name} CLI.")}),
        );
        verify().await
    }
    .await;
    let succeeded = outcome.is_ok();
    let end = match outcome {
        Ok(found) => json!({
            "phase": "succeeded",
            "source": "local",
            "executablePath": found.path,
            "installedVersion": found.version,
            "version": found.version,
            "message": null,
        }),
        Err(error) => json!({"phase": "failed", "message": error.0}),
    };
    update(installs, vendor, &operation, end);
    installs.driver(vendor, |driver| {
        if driver
            .running
            .as_ref()
            .is_some_and(|running| running.operation == operation)
        {
            driver.running = None;
        }
    });
    // Instances report the new program without a restart.
    if succeeded {
        let ids = registry.instances_of(vendor.driver());
        registry.refresh(Some(ids)).await;
    }
}

fn start(registry: &Arc<ProviderRegistry>, instance_id: &str) -> Result<Value, Refused> {
    let route = route(registry, instance_id, "install", true)?;
    if managed(&route) {
        return Err(refused("install", NO_MANAGED));
    }
    let vendor = route.vendor;
    let environment = install::environment(&route.config);
    let base_dir = registry.base_dir();
    registry.installs.driver(vendor, |driver| {
        let current = driver.state.clone();
        let finished = matches!(
            current["phase"].as_str(),
            Some("succeeded" | "failed" | "cancelled")
        );
        if let Some(running) = &driver.running
            && !finished
        {
            // Each environment verifies on its own PATH.
            if running.environment != environment {
                return Err(refused(
                    "install",
                    format!(
                        "Another {} install is running on this computer. Try again when it finishes.",
                        vendor.name()
                    ),
                ));
            }
            return Ok(current);
        }
        let operation = random_uuid();
        let mut next = idle(vendor.driver());
        next["operationId"] = json!(operation);
        next["phase"] = json!("verifying");
        next["message"] = json!(format!("Checking for {}.", vendor.name()));
        driver.publish(next.clone());
        let task = tokio::spawn(run(
            Arc::clone(registry),
            vendor,
            operation.clone(),
            environment.clone(),
            base_dir,
        ));
        driver.running = Some(Running {
            operation,
            environment,
            task: task.abort_handle(),
        });
        Ok(next)
    })
}

fn cancel(
    registry: &ProviderRegistry,
    instance_id: &str,
    operation: &str,
) -> Result<Value, Refused> {
    let route = route(registry, instance_id, "cancel-install", false)?;
    let installs = &registry.installs;
    let running = installs.driver(route.vendor, |driver| {
        let found = driver
            .running
            .take_if(|running| running.operation == operation);
        if let Some(running) = &found {
            // Dropping the task ends the script and everything it started.
            running.task.abort();
        }
        found.is_some()
    });
    if running {
        update(
            installs,
            route.vendor,
            operation,
            json!({"phase": "cancelled", "message": "Installation cancelled."}),
        );
    }
    let state = installs.driver(route.vendor, |driver| driver.state.clone());
    if !running && state["operationId"] != operation {
        return Err(refused(
            "cancel",
            "This installation is no longer current. Refresh its status before cancelling.",
        ));
    }
    Ok(state)
}

fn fits<T: DeserializeOwned>(payload: &Value) -> bool {
    T::deserialize(payload).is_ok()
}

fn accepts(tag: &str, payload: &Value) -> bool {
    match tag {
        "provider.install.start" => fits::<rpc::provider_install_start_Request>(payload),
        "provider.install.cancel" => fits::<rpc::provider_install_cancel_Request>(payload),
        "provider.install.remove" => fits::<rpc::provider_install_remove_Request>(payload),
        STREAM => fits::<rpc::provider_install_subscribe_Request>(payload),
        _ => false,
    }
}

fn failure(instance_id: &str, error: Refused) -> Value {
    json!({
        "_tag": "ProviderSetupError",
        "instanceId": instance_id,
        "operation": error.operation,
        "detail": error.detail,
    })
}

/// Answers a request `is_method` accepts; `None` for a payload the contract refuses.
pub(crate) fn answer(
    registry: Option<Arc<ProviderRegistry>>,
    tag: &str,
    payload: &Value,
) -> Option<Result<Value, Value>> {
    if !accepts(tag, payload) {
        return None;
    }
    let instance_id = payload["instanceId"].as_str().unwrap_or_default().trim();
    let Some(registry) = registry else {
        let error = refused(
            "install",
            "Installation is not available for this provider instance.",
        );
        return Some(Err(failure(instance_id, error)));
    };
    let result = match tag {
        "provider.install.start" => start(&registry, instance_id),
        "provider.install.cancel" => cancel(
            &registry,
            instance_id,
            payload["operationId"].as_str().unwrap_or_default().trim(),
        ),
        _ => route(&registry, instance_id, "remove-install", true).and_then(|route| {
            Err(refused(
                "remove-install",
                if managed(&route) {
                    NO_MANAGED
                } else {
                    "Ocean did not install this CLI, so it cannot remove it. Use the vendor's uninstall steps."
                },
            ))
        }),
    };
    Some(result.map_err(|error| failure(instance_id, error)))
}

/// One client's view of an instance's installation.
pub(crate) enum Watch {
    Refused(Option<Value>),
    Following {
        registry: Arc<ProviderRegistry>,
        vendor: Vendor,
        first: Option<Value>,
        changes: broadcast::Receiver<Value>,
    },
}

impl Watch {
    /// `None` for a payload the contract refuses.
    pub(crate) fn new(registry: Option<Arc<ProviderRegistry>>, payload: &Value) -> Option<Self> {
        if !accepts(STREAM, payload) {
            return None;
        }
        let instance_id = payload["instanceId"].as_str()?.trim();
        let found = registry
            .ok_or_else(|| {
                refused(
                    "observe-install",
                    "Installation is not available for this provider instance.",
                )
            })
            .and_then(|registry| {
                let vendor = route(&registry, instance_id, "observe-install", false)?.vendor;
                Ok((registry, vendor))
            });
        Some(match found {
            Ok((registry, vendor)) => {
                let (first, changes) = registry.installs.driver(vendor, |driver| {
                    (driver.state.clone(), driver.changes.subscribe())
                });
                Self::Following {
                    registry,
                    vendor,
                    first: Some(first),
                    changes,
                }
            }
            Err(error) => Self::Refused(Some(failure(instance_id, error))),
        })
    }

    pub(crate) async fn next(&mut self) -> Result<Value, Value> {
        match self {
            Self::Refused(error) => match error.take() {
                Some(error) => Err(error),
                None => std::future::pending().await,
            },
            Self::Following {
                registry,
                vendor,
                first,
                changes,
            } => {
                if let Some(first) = first.take() {
                    return Ok(first);
                }
                match changes.recv().await {
                    Ok(state) => Ok(state),
                    Err(RecvError::Lagged(_)) => Ok(registry
                        .installs
                        .driver(*vendor, |driver| driver.state.clone())),
                    Err(RecvError::Closed) => std::future::pending().await,
                }
            }
        }
    }
}

impl ProviderRegistry {
    /// The folder Ocean keeps its own things in.
    pub(crate) fn base_dir(&self) -> std::path::PathBuf {
        let state = self.state_dir();
        state
            .parent()
            .map_or_else(|| state.to_path_buf(), Path::to_path_buf)
    }
}
