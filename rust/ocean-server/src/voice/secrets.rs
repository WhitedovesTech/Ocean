//! A speech key kept in a password manager, read when it is needed, as the
//! 1Password secret provider does. Nothing read is stored or logged.

use std::{path::PathBuf, process::Stdio, sync::LazyLock, time::Duration};

use serde_json::Value;
use tokio::{io::AsyncReadExt, process::Command};

use super::engine;
use crate::settings::SettingsStore;

const DEADLINE: Duration = Duration::from_secs(45);
/// 1Password's reference syntax, and the accounts `op --account` accepts.
static REFERENCE: LazyLock<Option<regex::Regex>> = LazyLock::new(|| {
    let name = r"[A-Za-z0-9._-](?:[A-Za-z0-9 ._-]*[A-Za-z0-9._-])?";
    regex::Regex::new(&format!(
        r"^op://{name}(?:/{name}){{2,3}}(?:\?[a-z-]+=[A-Za-z0-9_-]+)?$"
    ))
    .ok()
});
static ACCOUNT: LazyLock<Option<regex::Regex>> =
    LazyLock::new(|| regex::Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._-]*$").ok());

fn find() -> Option<PathBuf> {
    let name = if cfg!(windows) { "op.exe" } else { "op" };
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|folder| folder.join(name))
        .find(|path| path.is_file())
}

/// The secret `stored` names, or `None` when it cannot be read or is empty.
pub async fn read(settings: &SettingsStore, stored: &Value) -> Option<String> {
    let providers = settings.snapshot().settings;
    let provider = &providers["secretProviders"][stored["provider"].as_str()?];
    let account = provider["config"]["account"].as_str()?;
    let reference = stored["reference"].as_str()?;
    let known = provider["kind"] == "one_password"
        && account.len() <= 253
        && ACCOUNT.as_ref()?.is_match(account)
        && reference.len() <= 1024
        && REFERENCE.as_ref()?.is_match(reference);
    if !known {
        return None;
    }
    let mut command = Command::new(find()?);
    command
        // Without this `op` starts a daemon that waits on prompts nobody sees.
        .arg("--cache=false")
        .arg("read")
        .arg(format!("--account={account}"))
        .arg("--no-newline")
        .arg(reference)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let run = async {
        let (mut child, _fence) = engine::spawn(&mut command).ok()?;
        drop(child.stdin.take());
        let mut secret = String::new();
        child
            .stdout
            .take()?
            .take(64 * 1024)
            .read_to_string(&mut secret)
            .await
            .ok()?;
        child.wait().await.ok()?.success().then_some(secret)
    };
    let secret = tokio::time::timeout(DEADLINE, run).await.ok().flatten();
    if secret.is_none() {
        eprintln!("Could not read a secret from 1Password.");
    }
    secret.filter(|secret| !secret.trim().is_empty())
}
