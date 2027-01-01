//! The vendors' own install scripts and the check that a CLI is there, as Node's
//! `VendorCliInstallation` and `vendorCliInstall.ts` have them.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use super::{
    ProviderConfig,
    env::{self, Environment},
    process::{Program, ProgramSpec, resolve_program},
};
use crate::antigravity::install as antigravity;

pub const SCRIPT_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const VERSION_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Vendor {
    Codex,
    Claude,
    Antigravity,
}

impl Vendor {
    pub fn driver(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claudeAgent",
            Self::Antigravity => "antigravity",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Codex => "Codex",
            Self::Claude => "Claude Code",
            Self::Antigravity => "Antigravity",
        }
    }

    pub fn binary(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::Antigravity => "agy",
        }
    }

    fn command(self) -> &'static str {
        match (self, cfg!(windows)) {
            (Self::Claude, true) => "irm https://claude.ai/install.ps1 | iex",
            (Self::Claude, false) => "curl -fsSL https://claude.ai/install.sh | bash",
            (Self::Codex, true) => {
                "$env:CODEX_NON_INTERACTIVE='1'; irm https://chatgpt.com/codex/install.ps1 | iex"
            }
            (Self::Codex, false) => {
                "curl -fsSL https://chatgpt.com/codex/install.sh | CODEX_NON_INTERACTIVE=1 sh"
            }
            (Self::Antigravity, true) => "irm https://antigravity.google/cli/install.ps1 | iex",
            (Self::Antigravity, false) => {
                "curl -fsSL https://antigravity.google/cli/install.sh | bash"
            }
        }
    }
}

/// The instance's variables with the vendors' install folders on PATH, which the
/// check after a script has to see.
pub fn environment(config: &ProviderConfig) -> Environment {
    env::with_vendor_cli_path(env::merge_instance(
        &config.host_environment,
        &config.instance_environment,
    ))
}

/// Text safe to show the person: never anything a script printed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallError(pub String);

#[derive(Debug, Clone)]
pub struct Installed {
    pub path: String,
    pub version: Option<String>,
}

/// Where Node runs the script and the check: the server's own home.
fn own_home() -> Option<PathBuf> {
    let home = env::home_directory(&std::env::vars().collect());
    (!home.is_empty()).then(|| home.into())
}

/// The first `X.Y.Z`, with whatever pre-release it names.
fn version_in(output: &str) -> Option<String> {
    let pattern = regex_lite::Regex::new(r"[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z.-]+)?").ok()?;
    pattern.find(output).map(|found| found.as_str().to_string())
}

/// The CLI a finished install has to have left.
pub async fn verify(
    vendor: Vendor,
    environment: &Environment,
    base_dir: &Path,
    ocean_version: &str,
) -> Result<Installed, InstallError> {
    if vendor == Vendor::Antigravity {
        let found = antigravity::compatible_on_path(base_dir, environment, ocean_version)
            .await
            .ok_or_else(|| InstallError("No compatible Antigravity CLI is on PATH.".into()))?;
        return Ok(Installed {
            path: found.path,
            version: found.version,
        });
    }
    let name = vendor.name();
    let program = antigravity::as_listed(resolve_program(vendor.binary(), environment));
    if !program.is_file() {
        return Err(InstallError(format!(
            "The {name} installer finished, but Ocean cannot find the CLI."
        )));
    }
    let path = program.to_string_lossy().into_owned();
    let home = own_home();
    match super::status::run(
        &path,
        &["--version"],
        environment,
        home.as_deref(),
        VERSION_TIMEOUT,
    )
    .await
    {
        super::status::Ran::Done {
            code: Some(0),
            output,
            errors,
        } => Ok(Installed {
            version: version_in(&output).or_else(|| version_in(&errors)),
            path,
        }),
        _ => Err(InstallError(format!(
            "The {name} CLI was installed but does not start."
        ))),
    }
}

/// Runs the vendor's script to its end. It gets no input, so a script that asks
/// a question stops; what it prints is dropped.
pub async fn run_script(vendor: Vendor, environment: &Environment) -> Result<(), InstallError> {
    let name = vendor.name();
    let failed = || InstallError(format!("Could not run the {name} installer."));
    let (program, args): (&str, Vec<String>) = if cfg!(windows) {
        (
            "powershell.exe",
            [
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                vendor.command(),
            ]
            .map(String::from)
            .to_vec(),
        )
    } else {
        ("/bin/sh", vec!["-c".into(), vendor.command().into()])
    };
    // Found on the script's own PATH, or not run at all: Windows would otherwise
    // search folders the environment does not name.
    let resolved = resolve_program(program, environment);
    if !resolved.is_file() {
        return Err(failed());
    }
    let (child, mut lines) = Program::start(
        ProgramSpec {
            max_line: 64 * 1024,
            write_timeout: VERSION_TIMEOUT,
            program: resolved.to_string_lossy().into_owned(),
            args,
            environment: environment.clone(),
            cwd: own_home(),
        },
        None,
    )
    .map_err(|_| failed())?;
    child.close_input();
    let ended = tokio::time::timeout(SCRIPT_TIMEOUT, async {
        while let Ok(Some(_)) = lines.next().await {}
        child.exit_code().await
    })
    .await;
    child.stop(Duration::from_secs(5)).await;
    match ended {
        Ok(Some(0)) => Ok(()),
        Ok(Some(code)) => Err(InstallError(format!(
            "The {name} installer failed (exit code {code})."
        ))),
        Ok(None) => Err(failed()),
        Err(_) => Err(InstallError(format!(
            "The {name} installer took too long and was stopped."
        ))),
    }
}
