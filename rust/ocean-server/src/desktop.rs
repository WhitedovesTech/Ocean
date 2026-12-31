//! Being started by the desktop app, on the contract it has with the Node
//! server: a `DesktopBackendBootstrap` line on an inherited pipe, more pipes
//! beside it, a ready line back, and the normal data folder.

use std::{
    fs::File,
    io::{self, BufRead as _, BufReader, Write as _},
    net::IpAddr,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use serde_json::{Value, json};

use crate::{client_activity, node_helper, storage, telemetry, time};

/// Node's exit codes, which tell the desktop app not to try again.
pub const EXIT_INCOMPATIBLE_DATABASE: i32 = 76;
pub const EXIT_MANAGED_POLICY: i32 = 77;
pub const EXIT_STATE_DIR_OWNED: i32 = 78;

const BOOTSTRAP_DEADLINE: Duration = Duration::from_secs(30);
const RUNTIME_STATE: &str = "server-runtime.json";

/// How the desktop app asked this server to run.
pub struct Desktop {
    pub host: IpAddr,
    pub port: u16,
    /// Credential for the app's own window, unless it rotates one from `secret`.
    pub token: String,
    pub secret: Option<String>,
    /// The app already gave this process the PATH of the user's shell.
    pub shell_environment_prepared: bool,
    ocean_home: Option<String>,
    /// Where "ready" is said, once.
    control: Option<File>,
}

fn pipe(number: &Value) -> io::Result<Option<File>> {
    match number.as_u64().and_then(|n| usize::try_from(n).ok()) {
        #[cfg(windows)]
        Some(number) => ocean_windows::inherited_file(number),
        _ => Ok(None),
    }
}

/// Passes on what the app reports: its resource samples, the computer's power
/// state and its update reports.
fn follow_telemetry(file: Option<File>) {
    if let Some(file) = file {
        std::thread::spawn(move || {
            let mut lines = BufReader::new(file);
            let mut line = Vec::new();
            while lines
                .read_until(b'\n', &mut line)
                .is_ok_and(|read| read > 0)
            {
                if let Ok(mut message) = serde_json::from_slice::<Value>(&line) {
                    match message["type"].as_str() {
                        Some("desktopTelemetryHello") => telemetry::desktop_hello(),
                        Some("desktopTelemetry") => {
                            telemetry::desktop_sample(&message);
                            client_activity::set_host_power(message["power"].take());
                        }
                        Some("desktopUpdateStatus") => {
                            crate::desktop_update::report(message);
                        }
                        _ => {}
                    }
                }
                line.clear();
            }
        });
    }
}

fn first_line(file: File) -> Result<String, String> {
    let (sent, received) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let _ = sent.send(BufReader::new(file).read_line(&mut line).map(|_| line));
    });
    received
        .recv_timeout(BOOTSTRAP_DEADLINE)
        .map_err(|_| "the desktop app sent no start settings".to_string())?
        .map_err(|error| format!("the start settings could not be read: {error}"))
}

impl Desktop {
    /// Reads the start settings from file number `number` and takes the other
    /// pipes they name.
    pub fn read(number: u64) -> Result<Self, String> {
        let failed = |error: io::Error| format!("a pipe from the desktop app failed: {error}");
        let bootstrap = pipe(&json!(number))
            .map_err(failed)?
            .ok_or_else(|| format!("file number {number} was not passed to this server"))?;
        let settings: Value = serde_json::from_str(first_line(bootstrap)?.trim())
            .map_err(|_| "the start settings are not valid JSON".to_string())?;
        let port = settings["port"]
            .as_u64()
            .and_then(|port| u16::try_from(port).ok())
            .filter(|port| *port > 0);
        let host = settings["host"].as_str().and_then(|h| h.parse().ok());
        let token = settings["desktopBootstrapToken"].as_str();
        let (Some(port), Some(host), Some(token), Some("desktop")) =
            (port, host, token, settings["mode"].as_str())
        else {
            return Err("the start settings are incomplete".to_string());
        };
        follow_telemetry(pipe(&settings["desktopTelemetryFd"]).map_err(failed)?);
        crate::browser::desktop_pipes(
            pipe(&settings["desktopBrowserFd"]).map_err(failed)?,
            pipe(&settings["desktopBrowserControlFd"]).map_err(failed)?,
        );
        let control = pipe(&settings["desktopTelemetryControlFd"]).map_err(failed)?;
        // Update requests share the pipe "ready" is said on.
        let updates = control
            .as_ref()
            .and_then(|control| control.try_clone().ok());
        crate::desktop_update::started_by_app(updates, settings["desktopAppUpdate"] == true);
        if !settings["desktopTelemetryFd"].is_null() {
            let demand = control.as_ref().and_then(|file| file.try_clone().ok());
            telemetry::desktop_connected(demand);
        }
        if let Some(path) = settings["resourceMonitorPath"].as_str() {
            telemetry::name_monitor(path);
        }
        Ok(Self {
            host,
            port,
            token: token.to_string(),
            secret: settings["desktopBootstrapSecret"]
                .as_str()
                .map(String::from),
            shell_environment_prepared: settings["shellEnvironmentPrepared"] == true,
            ocean_home: settings["oceanHome"].as_str().map(String::from),
            control,
        })
    }

    /// The Ocean home and the data folder in it, chosen as Node chooses them:
    /// `OCEAN_HOME`, else what the app named, else `~/.ocean`.
    pub fn folders(&self) -> Result<(PathBuf, PathBuf), String> {
        let set = |value: Option<String>| value.filter(|value| !value.trim().is_empty());
        let explicit = set(std::env::var("OCEAN_HOME").ok());
        let is_explicit = explicit.is_some();
        let home = std::env::home_dir().ok_or("there is no home folder")?;
        let base = match explicit.or_else(|| set(self.ocean_home.clone())) {
            Some(raw) => {
                let raw = raw.trim();
                let expanded = match raw.strip_prefix('~') {
                    Some("") => home,
                    Some(rest) if rest.starts_with(['/', '\\']) => home.join(&rest[1..]),
                    _ => PathBuf::from(raw),
                };
                std::path::absolute(&expanded)
                    .map_err(|error| format!("invalid Ocean home: {error}"))?
            }
            None => home.join(".ocean"),
        };
        let dev = dev_url().is_some() && !is_explicit;
        let state = base.join(if dev { "dev" } else { "userdata" });
        Ok((base, state))
    }

    /// Tells the app the server answers.
    pub fn announce_ready(&mut self) {
        if let Some(control) = &mut self.control {
            let line = format!("{}\n", json!({"version": 1, "type": "serverReady"}));
            if let Err(error) = control
                .write_all(line.as_bytes())
                .and_then(|()| control.flush())
            {
                eprintln!("warning: could not report readiness: {error}");
            }
        }
    }
}

fn dev_url() -> Option<String> {
    std::env::var("VITE_DEV_SERVER_URL")
        .ok()
        .filter(|url| !url.is_empty())
}

/// What Node records about a running server for the `ocean` command to find.
pub fn record_running(state_dir: &Path, host: IpAddr, port: u16) -> io::Result<()> {
    let origin = if host.is_unspecified() {
        format!("http://127.0.0.1:{port}")
    } else {
        format!("http://{}", std::net::SocketAddr::new(host, port))
    };
    let mut state = json!({
        "version": 1,
        "pid": std::process::id(),
        "host": host.to_string(),
        "port": port,
        "origin": origin,
        "startedAt": time::now_iso_utc(),
    });
    if let Some(url) = dev_url() {
        state["devUrl"] = json!(url);
    }
    let path = state_dir.join(RUNTIME_STATE);
    let temporary = state_dir.join(format!("{RUNTIME_STATE}.{}.tmp", std::process::id()));
    crate::settings::write_private(&temporary, format!("{state}\n").as_bytes())?;
    std::fs::rename(temporary, path)
}

pub fn forget_running(state_dir: &Path) {
    let _ = std::fs::remove_file(state_dir.join(RUNTIME_STATE));
}

/// Where a database stands against the schema this server was built for.
#[derive(Debug, PartialEq)]
pub enum Database {
    /// Ready, or not made yet.
    Current,
    /// From an older Ocean: only Node's migrations can bring it up.
    Older,
    /// From a newer Ocean, which this one must not write to.
    Newer,
}

pub fn database_age(state_dir: &Path) -> Result<Database, String> {
    let database = state_dir.join("statev2.sqlite");
    if !database.exists() {
        // Node starts `statev2.sqlite` as a copy of the older file.
        return Ok(if state_dir.join("state.sqlite").exists() {
            Database::Older
        } else {
            Database::Current
        });
    }
    let found = storage::Store::open(&database)
        .and_then(|store| store.read_database_migration())
        .map_err(|error| format!("the database could not be read: {error}"))?;
    Ok(match found.unwrap_or(0).cmp(&storage::SCHEMA_HEAD) {
        std::cmp::Ordering::Less => Database::Older,
        std::cmp::Ordering::Equal => Database::Current,
        std::cmp::Ordering::Greater => Database::Newer,
    })
}

/// Has the Node server bring the database up to date, as its own command line
/// does before it reads one. What it prints goes where this server's does, so
/// the app can show the progress.
pub fn migrate_with_node(home: &Path, state_dir: &Path) -> Result<(), String> {
    let runtime = node_helper::Runtime::from_env()
        .ok_or("the database needs the Node server to upgrade it, and none was named")?;
    let mut command = runtime.command();
    command
        .arg(&runtime.server)
        .args(["auth", "pairing", "list"]);
    match dev_url().filter(|_| state_dir.ends_with("dev")) {
        Some(url) => command.arg("--dev-url").arg(url),
        None => command.arg("--base-dir").arg(home),
    };
    let status = command
        .stdin(Stdio::null())
        .status()
        .map_err(|error| format!("the database upgrade could not start: {error}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("the database upgrade failed ({status})"))
    }
}
