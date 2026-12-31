use std::{
    env,
    net::{IpAddr, Ipv4Addr},
    path::PathBuf,
};

#[derive(Debug, Clone)]
pub struct Config {
    /// The web client served to browsers. A desktop start may leave it out:
    /// the app serves its window itself.
    pub web_dir: Option<PathBuf>,
    pub db_path: Option<PathBuf>,
    pub state_dir: Option<PathBuf>,
    pub auth_file: PathBuf,
    pub environment_id: Option<String>,
    pub label: String,
    pub host: IpAddr,
    pub port: u16,
    pub poll_ms: u64,
    pub pairing_token: Option<String>,
    /// Set by the desktop app: its start settings are read from this file number.
    pub bootstrap_fd: Option<u64>,
}

impl Config {
    pub fn from_args() -> Result<Self, String> {
        let args: Vec<String> = env::args().skip(1).collect();
        Self::parse(&args)
    }

    pub fn parse(args: &[String]) -> Result<Self, String> {
        let mut web_dir: Option<PathBuf> = None;
        let mut db_path: Option<PathBuf> = None;
        let mut state_dir: Option<PathBuf> = None;
        let mut auth_file: Option<PathBuf> = None;
        let mut environment_id: Option<String> = None;
        let mut label = String::new();
        let mut host = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let mut port: u16 = 0;
        let mut poll_ms: u64 = 150;
        let mut pairing_token: Option<String> = None;
        let mut bootstrap_fd: Option<u64> = None;

        let mut index = 0;
        while index < args.len() {
            let arg = &args[index];
            match arg.as_str() {
                "--web-dir" => {
                    index += 1;
                    web_dir = Some(PathBuf::from(require_value(args, index, "--web-dir")?));
                }
                "--db" => {
                    index += 1;
                    db_path = Some(PathBuf::from(require_value(args, index, "--db")?));
                }
                "--state-dir" => {
                    index += 1;
                    state_dir = Some(PathBuf::from(require_value(args, index, "--state-dir")?));
                }
                "--auth-file" => {
                    index += 1;
                    auth_file = Some(PathBuf::from(require_value(args, index, "--auth-file")?));
                }
                "--environment-id" => {
                    index += 1;
                    environment_id =
                        Some(require_value(args, index, "--environment-id")?.to_string());
                }
                "--label" => {
                    index += 1;
                    label = require_value(args, index, "--label")?.to_string();
                }
                "--host" => {
                    index += 1;
                    host = require_value(args, index, "--host")?
                        .parse()
                        .map_err(|err| format!("invalid --host value: {err}"))?;
                }
                "--port" => {
                    index += 1;
                    port = require_value(args, index, "--port")?
                        .parse()
                        .map_err(|err| format!("invalid --port value: {err}"))?;
                }
                "--poll-ms" => {
                    index += 1;
                    poll_ms = require_value(args, index, "--poll-ms")?
                        .parse()
                        .map_err(|err| format!("invalid --poll-ms value: {err}"))?;
                }
                "--pairing-token" => {
                    index += 1;
                    let value = require_value(args, index, "--pairing-token")?
                        .trim()
                        .to_string();
                    if value.is_empty() {
                        return Err("--pairing-token must not be empty".to_string());
                    }
                    pairing_token = Some(value);
                }
                "--bootstrap-fd" => {
                    index += 1;
                    bootstrap_fd = Some(
                        require_value(args, index, "--bootstrap-fd")?
                            .parse()
                            .map_err(|err| format!("invalid --bootstrap-fd value: {err}"))?,
                    );
                }
                "--help" | "-h" => {
                    return Err(usage());
                }
                positional if !positional.starts_with('-') => {
                    if web_dir.is_none() {
                        web_dir = Some(PathBuf::from(positional));
                    } else if port == 0 {
                        port = positional
                            .parse()
                            .map_err(|err| format!("invalid positional port: {err}"))?;
                    } else {
                        return Err(format!("unexpected argument: {positional}\n{}", usage()));
                    }
                }
                other => {
                    return Err(format!("unknown flag: {other}\n{}", usage()));
                }
            }
            index += 1;
        }

        if web_dir.is_none() && bootstrap_fd.is_none() {
            return Err(usage());
        }
        let auth_file = auth_file.unwrap_or_else(|| PathBuf::from("ocean-auth.json"));

        Ok(Self {
            web_dir,
            db_path,
            state_dir,
            auth_file,
            environment_id,
            label,
            host,
            port,
            poll_ms: poll_ms.max(20),
            pairing_token,
            bootstrap_fd,
        })
    }
}

fn require_value<'a>(args: &'a [String], index: usize, flag: &str) -> Result<&'a str, String> {
    args.get(index)
        .map(String::as_str)
        .ok_or_else(|| format!("missing value for {flag}"))
}

fn usage() -> String {
    "Usage: ocean-server --web-dir <dir> [--db <statev2.sqlite>] [--state-dir <dir>] [--auth-file <path>] [--environment-id <id>] [--label <name>] [--host <ip>] [--port <n>] [--poll-ms <n>] [--pairing-token <token>] [--bootstrap-fd <n>]".to_string()
}
