//! Which `agy` runs, as Node's `AntigravityInstallation.resolve` finds it: the
//! settings' own path, a compatible one on PATH, else the runtime installed
//! under `<base>/tools/antigravity-acp`.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use serde_json::Value;

use super::config::antigravity_serves_ocean;
use crate::live::{
    env::{self, Environment},
    process::resolve_program,
    status,
};

const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const RELEASE_RECORD: &str = ".install-complete.json";
const RECORD_MAX_BYTES: u64 = 8 * 1024;
const NOT_INSTALLED: &str = "Antigravity ACP runtime is not installed. Install it in this environment's provider settings or set a custom ACP executable path. The Antigravity app, IDE, and CLI are separate installations.";
const INCOMPLETE: &str = "The managed Antigravity runtime is incomplete. Reinstall it.";
const BAD_RECORD: &str = "The managed runtime record is invalid. Reinstall Antigravity.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Override,
    Managed,
    Path,
}

#[derive(Debug, Clone)]
pub struct Executable {
    pub path: String,
    pub source: Source,
    /// `None` where the program was not asked, or did not say.
    pub version: Option<String>,
}

/// Where the runtime Ocean installs lives, under its base folder.
pub fn managed_directory(base_dir: &Path) -> PathBuf {
    let platform = match std::env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    };
    base_dir
        .join("tools")
        .join("antigravity-acp")
        .join(format!("{platform}-{arch}"))
}

/// The environment Node looks for and runs `agy` with.
pub fn environment(host: &Environment, instance: &[(String, Option<String>)]) -> Environment {
    env::with_vendor_cli_path(env::merge_instance(host, instance))
}

fn is_cli_name(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let name = name.to_ascii_lowercase();
    let stem = [".exe", ".cmd", ".bat"]
        .iter()
        .find_map(|extension| name.strip_suffix(extension))
        .unwrap_or(&name);
    matches!(stem, "agy" | "antigravity")
}

/// A release the manifest says no longer works.
fn withdrawn(version: &str, ocean_version: &str) -> bool {
    status::compatibility("antigravity", Some(version), ocean_version).is_some_and(|advisory| {
        matches!(advisory["status"].as_str(), Some("broken" | "unsupported"))
    })
}

/// The name as the folder spells it, which `PATHEXT` need not.
pub(crate) fn as_listed(path: PathBuf) -> PathBuf {
    let Some((folder, name)) = path.parent().zip(path.file_name()) else {
        return path;
    };
    if !cfg!(windows) {
        return path;
    }
    std::fs::read_dir(folder)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.file_name())
        .find(|listed| listed.eq_ignore_ascii_case(name))
        .map_or(path.clone(), |listed| folder.join(listed))
}

/// Every program the command names, in PATH order.
fn candidates(command: &str, environment: &Environment) -> Vec<PathBuf> {
    let named = |environment: &Environment| {
        let found = resolve_program(command, environment);
        std::path::absolute(&found)
            .ok()
            .filter(|path| path.is_file())
            .map(as_listed)
    };
    if command.contains(['/', '\\']) {
        let direct = PathBuf::from(command);
        if direct.extension().is_some() || !cfg!(windows) {
            return std::path::absolute(direct)
                .ok()
                .filter(|path| path.is_file())
                .into_iter()
                .collect();
        }
        let extensions = env::lookup(environment, "PATHEXT").unwrap_or(".COM;.EXE;.BAT;.CMD");
        return extensions
            .split(';')
            .filter(|extension| !extension.is_empty())
            .map(|extension| PathBuf::from(format!("{command}{extension}")))
            .find(|path| path.is_file())
            .and_then(|path| std::path::absolute(path).ok())
            .map(as_listed)
            .into_iter()
            .collect();
    }
    let delimiter = if cfg!(windows) { ';' } else { ':' };
    env::lookup(environment, "PATH")
        .unwrap_or_default()
        .split(delimiter)
        .filter(|entry| !entry.is_empty())
        .filter_map(|entry| {
            let mut only = environment.clone();
            only.retain(|key, _| !key.eq_ignore_ascii_case("PATH"));
            only.insert("PATH".into(), entry.to_string());
            named(&only)
        })
        .collect()
}

/// The folder of the release a path inside `versions/` belongs to.
fn managed_release(managed: &Path, real: &Path) -> Option<String> {
    let versions = std::fs::canonicalize(managed.join("versions")).ok()?;
    let directory = real.parent()?;
    let name = directory.file_name()?.to_str()?;
    (directory.parent()? == versions
        && name.len() == 64
        && name
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')))
    .then(|| name.to_string())
}

fn read_record(path: &Path) -> Result<Value, String> {
    let info = std::fs::metadata(path).map_err(|_| INCOMPLETE.to_string())?;
    if !info.is_file() || info.len() > RECORD_MAX_BYTES {
        return Err(BAD_RECORD.into());
    }
    let text = std::fs::read_to_string(path).map_err(|_| BAD_RECORD.to_string())?;
    serde_json::from_str(&text).map_err(|_| BAD_RECORD.into())
}

fn is_link(path: &Path) -> bool {
    std::fs::read_link(path).is_ok()
}

/// A release that finished installing and is unchanged since.
fn completed_release(managed: &Path, release: &str) -> Result<Executable, String> {
    let versions = managed.join("versions");
    let directory = versions.join(release);
    if [managed, &versions, &directory].into_iter().any(is_link) || !directory.is_dir() {
        return Err(INCOMPLETE.into());
    }
    let record = read_record(&directory.join(RELEASE_RECORD))?;
    let version = record["version"].as_str().unwrap_or_default();
    let name = record["executable"]["name"].as_str().unwrap_or_default();
    let expected = if cfg!(windows) {
        "agy.exe"
    } else {
        "antigravity"
    };
    if record["releaseId"] == release && !name.is_empty() && name != expected {
        return Err(format!(
            "Antigravity {version} predates the Antigravity CLI and no longer works with this Ocean release. Update it in Antigravity setup."
        ));
    }
    let bytes = record["executable"]["bytes"].as_u64().unwrap_or(0);
    if record["releaseId"] != release || bytes == 0 || version.trim().is_empty() || name != expected
    {
        return Err(INCOMPLETE.into());
    }
    let path = directory.join(name);
    let info = std::fs::metadata(&path).map_err(|_| INCOMPLETE.to_string())?;
    if is_link(&path) || !info.is_file() {
        return Err(INCOMPLETE.into());
    }
    if info.len() != bytes {
        return Err(
            "The managed Antigravity runtime changed on disk. Reinstall it in Antigravity setup."
                .into(),
        );
    }
    Ok(Executable {
        path: path.to_string_lossy().into_owned(),
        source: Source::Managed,
        version: Some(version.to_string()),
    })
}

/// The release `active.json` names; `None` when nothing is installed.
pub fn managed(base_dir: &Path, ocean_version: &str) -> Result<Option<Executable>, String> {
    let managed = managed_directory(base_dir);
    let active = managed.join("active.json");
    if !active.exists() {
        return Ok(None);
    }
    if is_link(&managed) || is_link(&managed.join("versions")) {
        return Err(
            "The managed Antigravity directory is a symbolic link. Remove it and reinstall.".into(),
        );
    }
    let release = read_record(&active)?["releaseId"]
        .as_str()
        .filter(|release| {
            release.len() == 64 && release.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
        .ok_or(BAD_RECORD)?
        .to_string();
    let installed = completed_release(&managed, &release)?;
    if let Some(version) = installed.version.as_deref()
        && withdrawn(version, ocean_version)
    {
        return Err(format!(
            "Antigravity {version} no longer works with this Ocean release. Update it in Antigravity setup."
        ));
    }
    Ok(Some(installed))
}

/// The program's answer, when it exits well in time.
async fn ask(program: &Path, args: &[&str], environment: &Environment) -> Option<String> {
    let mut environment = environment.clone();
    environment.insert("AGY_CLI_DISABLE_AUTO_UPDATE".into(), "true".into());
    match status::run(
        &program.to_string_lossy(),
        args,
        &environment,
        None,
        PROBE_TIMEOUT,
    )
    .await
    {
        status::Ran::Done {
            code: Some(0),
            output,
            ..
        } => Some(output),
        _ => None,
    }
}

/// `agy --version`'s only line.
fn version_of(output: &str) -> Option<String> {
    let text = output.trim();
    let text = text
        .strip_prefix("agy_acp_server_")
        .or_else(|| text.strip_prefix('v'))
        .unwrap_or(text);
    let (core, extra) = text
        .split_once('-')
        .map_or((text, None), |(core, extra)| (core, Some(extra)));
    let numbers = core.split('.').collect::<Vec<_>>();
    let digits = |part: &&str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    let suffix = extra.is_none_or(|extra| {
        !extra.is_empty()
            && extra
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'.' || byte == b'-')
    });
    (numbers.len() == 3 && numbers.iter().all(digits) && suffix).then(|| text.to_string())
}

/// The first `agy` on PATH this release can run, else the best of the rest.
async fn on_path(
    base_dir: &Path,
    environment: &Environment,
    ocean_version: &str,
) -> (Option<Executable>, bool) {
    let managed = std::fs::canonicalize(managed_directory(base_dir)).ok();
    let (mut incompatible, mut unversioned) = (None, None);
    for candidate in candidates("agy", environment) {
        let Ok(real) = std::fs::canonicalize(&candidate) else {
            continue;
        };
        if managed
            .as_ref()
            .is_some_and(|managed| real.starts_with(managed))
        {
            continue;
        }
        if !is_cli_name(&candidate) && !is_cli_name(&real) {
            continue;
        }
        let executable = |version| Executable {
            path: candidate.to_string_lossy().into_owned(),
            source: Source::Path,
            version,
        };
        let Some(version) = ask(&candidate, &["--version"], environment)
            .await
            .as_deref()
            .and_then(version_of)
        else {
            unversioned.get_or_insert_with(|| executable(None));
            continue;
        };
        let acp = ask(&candidate, &["acp", "--help"], environment)
            .await
            .is_some();
        let compatible = !withdrawn(&version, ocean_version) && antigravity_serves_ocean(&version);
        if acp && compatible {
            return (Some(executable(Some(version))), true);
        }
        if acp || !compatible {
            incompatible.get_or_insert_with(|| executable(Some(version)));
        } else {
            // `acp --help` failed on a supported version: usable, but unverified.
            unversioned.get_or_insert_with(|| executable(None));
        }
    }
    (incompatible.or(unversioned), false)
}

/// The `agy` on PATH this release can run, never the managed runtime.
pub async fn compatible_on_path(
    base_dir: &Path,
    environment: &Environment,
    ocean_version: &str,
) -> Option<Executable> {
    let (found, compatible) = on_path(base_dir, environment, ocean_version).await;
    found.filter(|_| compatible)
}

/// The runtime to run, or what the settings page says is wrong.
pub async fn resolve(
    base_dir: &Path,
    binary_path: &str,
    environment: &Environment,
    ocean_version: &str,
) -> Result<Executable, String> {
    let wanted = env::expand_home(binary_path.trim(), &env::home_directory(environment));
    if !wanted.is_empty() {
        let managed_folder = managed_directory(base_dir);
        for candidate in candidates(&wanted, environment) {
            let Ok(real) = std::fs::canonicalize(&candidate) else {
                continue;
            };
            if let Some(release) = managed_release(&managed_folder, &real) {
                return completed_release(&managed_folder, &release).map(|installed| Executable {
                    source: Source::Override,
                    ..installed
                });
            }
            if is_cli_name(&candidate) || is_cli_name(&real) {
                return Ok(Executable {
                    path: candidate.to_string_lossy().into_owned(),
                    source: Source::Override,
                    version: None,
                });
            }
        }
        return Err(
            "The custom Antigravity executable is missing or not executable, or it is not the agy CLI."
                .into(),
        );
    }
    let (found, compatible) = on_path(base_dir, environment, ocean_version).await;
    if compatible && let Some(found) = found {
        return Ok(found);
    }
    if let Some(installed) = managed(base_dir, ocean_version)? {
        return Ok(installed);
    }
    found.ok_or_else(|| NOT_INSTALLED.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_only_a_version_line() {
        assert_eq!(version_of("1.5.30\n").as_deref(), Some("1.5.30"));
        assert_eq!(
            version_of("agy_acp_server_1.5.1-rc1").as_deref(),
            Some("1.5.1-rc1")
        );
        assert_eq!(version_of("agy 1.5.1"), None);
    }
}
