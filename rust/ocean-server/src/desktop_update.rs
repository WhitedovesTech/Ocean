//! Another device asking this desktop app to update (`selfUpdate.ts` and
//! `DesktopAppUpdate.ts`). The app checks, downloads and installs: this server
//! passes the request on the control pipe and reads the reports that come back
//! on the telemetry pipe. The app's own window updates itself without it.

use std::{
    fs::File,
    io::Write as _,
    sync::{
        LazyLock, Mutex, OnceLock, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::server_config::SERVER_VERSION;

const UPDATE_DEADLINE: Duration = Duration::from_secs(20 * 60);
const INSTALL_DEADLINE: Duration = Duration::from_secs(2 * 60);

/// What the desktop app started this server with.
struct App {
    /// Where the app is asked for an update.
    control: Option<Mutex<File>>,
    /// The app said it installs updates, which clients are told.
    installs: bool,
}

static APP: OnceLock<App> = OnceLock::new();
/// The app's last report, for a commit that comes after it.
static LATEST: Mutex<Option<Value>> = Mutex::new(None);
static REPORTS: LazyLock<broadcast::Sender<Value>> = LazyLock::new(|| broadcast::channel(64).0);
static UPDATING: AtomicBool = AtomicBool::new(false);

/// Says this server was started by the desktop app.
pub(crate) fn started_by_app(control: Option<File>, installs: bool) {
    let _ = APP.set(App {
        control: control.map(Mutex::new),
        installs,
    });
}

/// A `desktopUpdateStatus` line from the app.
pub(crate) fn report(message: Value) {
    *LATEST.lock().unwrap_or_else(PoisonError::into_inner) = Some(message.clone());
    let _ = REPORTS.send(message);
}

/// What the environment advertises, as Node's `ServerEnvironment`.
pub(crate) fn advertise(capabilities: &mut Value) {
    let Some(app) = APP.get() else {
        return;
    };
    capabilities["serverSelfUpdate"] = json!("desktop-managed");
    if app.installs && app.control.is_some() {
        capabilities["serverSelfUpdateProgress"] = json!(true);
        capabilities["desktopAppUpdate"] = json!(true);
        capabilities["desktopAppChannelSwitch"] = json!(true);
    }
}

fn refused(reason: impl AsRef<str>) -> Value {
    json!({ "_tag": "ServerSelfUpdateError", "reason": reason.as_ref() })
}

/// Whether the request is one Node's decoder accepts.
pub(crate) fn accepts(tag: &str, payload: &Value) -> bool {
    let named = |key: &str| {
        payload[key]
            .as_str()
            .is_some_and(|text| !text.trim().is_empty())
    };
    if tag == "server.commitDesktopUpdate" {
        return named("requestId");
    }
    let optional = |key: &str, fits: fn(&Value) -> bool| payload.get(key).is_none_or(fits);
    named("targetVersion")
        && optional("channel", |channel| {
            matches!(channel.as_str(), Some("latest" | "nightly"))
        })
        && optional("targetDatabaseMigration", |migration| {
            migration.as_i64().is_some()
        })
        && optional("stageOnly", Value::is_boolean)
}

/// Stable and Nightly each build their own commits; Preview crosses nothing.
fn track(version: &str) -> &str {
    let numbered = |rest: &str| {
        rest.split_once('.').is_some_and(|(date, build)| {
            date.len() == 8
                && date.bytes().all(|byte| byte.is_ascii_digit())
                && !build.is_empty()
                && build.bytes().all(|byte| byte.is_ascii_digit())
        })
    };
    let pre = version
        .split_once('-')
        .filter(|(release, _)| !release.is_empty() && !release.contains('+'))
        .map(|(_, pre)| pre);
    for channel in ["nightly", "preview"] {
        if pre
            .and_then(|pre| pre.strip_prefix(channel))
            .and_then(|rest| rest.strip_prefix('.'))
            .is_some_and(numbered)
        {
            return channel;
        }
    }
    "stable"
}

/// The database may have moved on since the client planned the switch.
fn unsafe_crossing(input: &Value, database: Option<i64>) -> Option<String> {
    input.get("channel")?;
    let version = input["targetVersion"].as_str().unwrap_or_default().trim();
    let (from, to) = (track(SERVER_VERSION), track(version));
    if from == to || from == "preview" || to == "preview" {
        return None;
    }
    match (input["targetDatabaseMigration"].as_i64(), database) {
        (Some(known), Some(held)) => (known < held).then(|| {
            format!(
                "This database has changes Ocean {version} does not support yet; it stays on this release."
            )
        }),
        _ => Some(format!(
            "Cannot confirm this database works with Ocean {version}. Switch tracks from Settings → About → Update track, which checks it first."
        )),
    }
}

fn send(control: &Mutex<File>, message: &Value) -> std::io::Result<()> {
    let mut control = control.lock().unwrap_or_else(PoisonError::into_inner);
    control.write_all(format!("{message}\n").as_bytes())?;
    control.flush()
}

/// Ends the update when its caller gives up, and frees the next one.
struct Asked {
    control: &'static Mutex<File>,
    id: String,
    settled: bool,
}

impl Drop for Asked {
    fn drop(&mut self) {
        if !self.settled {
            let cancel =
                json!({ "version": 1, "type": "cancelDesktopUpdate", "requestId": self.id });
            let _ = send(self.control, &cancel);
        }
        UPDATING.store(false, Ordering::Release);
    }
}

fn control() -> Option<&'static Mutex<File>> {
    APP.get()?.control.as_ref()
}

/// `update`: asks the app and follows its reports. `progress` is told each new
/// stage.
pub(crate) async fn update(
    input: &Value,
    database: Option<i64>,
    mut progress: impl FnMut(&'static str),
) -> Result<Value, Value> {
    if APP.get().is_none() {
        return Err(refused(
            "Remote updates require the Ocean background service. Run `ocean service install` on the server machine.",
        ));
    }
    if let Some(reason) = unsafe_crossing(input, database) {
        return Err(refused(reason));
    }
    let Some(control) = control() else {
        return Err(refused(
            "This server is managed by the Ocean desktop app on its machine; update the desktop app to update it.",
        ));
    };
    if UPDATING.swap(true, Ordering::AcqRel) {
        return Err(refused("A desktop app update is already in progress."));
    }
    let id = uuid::Uuid::new_v4().to_string();
    let mut asked = Asked {
        control,
        id: id.clone(),
        settled: true,
    };
    // Listening before asking, so a quick report is not missed.
    let mut reports = REPORTS.subscribe();
    let mut request = json!({
        "version": 1,
        "type": "requestDesktopUpdate",
        "requestId": id,
        "targetVersion": input["targetVersion"].as_str().unwrap_or_default().trim(),
    });
    if let Some(channel) = input.get("channel") {
        request["channel"] = channel.clone();
    }
    send(control, &request)
        .map_err(|_| refused("Could not reach the Ocean desktop app on this machine."))?;
    asked.settled = false;

    let mut stage = None;
    let followed = tokio::time::timeout(UPDATE_DEADLINE, async {
        loop {
            let report = match reports.recv().await {
                Ok(report) => report,
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return None,
            };
            if report["requestId"] != id.as_str() {
                continue;
            }
            if report.get("outcome").is_some() {
                return Some(report);
            }
            let now = match report["state"]["status"].as_str() {
                Some("checking" | "available" | "downloading") => "downloading",
                Some("downloaded") => "installing",
                _ => continue,
            };
            if stage.replace(now) != Some(now) {
                progress(now);
            }
        }
    })
    .await;
    let report = match followed {
        Ok(Some(report)) => report,
        Ok(None) => return Err(refused("The desktop app stopped reporting its update.")),
        Err(_) => {
            return Err(refused(
                "The desktop app did not finish the update in time.",
            ));
        }
    };
    asked.settled = true;
    let state = &report["state"];
    let version = |key: &str| state[key].as_str();
    match report["outcome"].as_str() {
        Some("ready-to-install") => {
            if stage != Some("installing") {
                progress("installing");
            }
            let target = version("downloadedVersion")
                .or_else(|| version("availableVersion"))
                .or_else(|| version("currentVersion"));
            let token = report["preparedRequestId"].as_str().unwrap_or(&id);
            Ok(json!({
                "targetVersion": target,
                "method": "desktop-app",
                "desktopUpdateToken": token,
            }))
        }
        // A switch's host already on the newest build of its track only saved
        // the track.
        Some("up-to-date") if input.get("channel").is_some() => Ok(json!({
            "targetVersion": version("currentVersion"),
            "method": "desktop-app",
        })),
        Some("up-to-date") => Err(refused(format!(
            "The Ocean desktop app on this machine is already up to date on {}.",
            version("currentVersion").unwrap_or_default()
        ))),
        _ => {
            let reason = report["reason"]
                .as_str()
                .or_else(|| version("message"))
                .unwrap_or("The desktop app update failed.");
            let mut error = refused(reason);
            if let Some(build) = state["trackMismatch"]["buildChannel"].as_str()
                && version("message") == Some(reason)
            {
                error["trackMismatch"] =
                    json!({ "buildChannel": build, "savedChannel": state["channel"] });
            }
            Err(error)
        }
    }
}

/// `commit`: the app stops this server and installs. An answer means it did not.
pub(crate) async fn commit(input: &Value) -> Value {
    let id = input["requestId"].as_str().unwrap_or_default().trim();
    let Some(control) = control() else {
        return refused("This server cannot commit a desktop app update.");
    };
    let mut reports = REPORTS.subscribe();
    let latest = LATEST
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let commit = json!({ "version": 1, "type": "commitDesktopUpdate", "requestId": id });
    if send(control, &commit).is_err() {
        return refused("Could not reach the Ocean desktop app.");
    }
    let failed = |report: &Value| report["requestId"] == id && report["outcome"] == "failed";
    let waited = tokio::time::timeout(INSTALL_DEADLINE, async {
        if let Some(report) = latest.filter(failed) {
            return Some(report);
        }
        loop {
            match reports.recv().await {
                Ok(report) if failed(&report) => return Some(report),
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    })
    .await;
    match waited {
        Ok(Some(report)) => refused(
            report["reason"]
                .as_str()
                .or_else(|| report["state"]["message"].as_str())
                .unwrap_or("The desktop app failed to install the update."),
        ),
        Ok(None) => refused("The desktop app stopped reporting the install."),
        Err(_) => refused("The desktop app did not report an install result in time."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_version_names_its_track() {
        assert_eq!(track("0.2.0"), "stable");
        assert_eq!(track("0.2.0-nightly.20261230.4"), "nightly");
        assert_eq!(track("0.2.0-preview.20261230.4"), "preview");
        assert_eq!(track("0.2.0-nightly.2026.4"), "stable");
        assert_eq!(track("0.2.0-rc.1"), "stable");
    }
}
