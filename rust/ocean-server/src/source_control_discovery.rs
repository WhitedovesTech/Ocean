//! `server.discoverSourceControl`: Node's `SourceControlDiscovery.ts` for Git,
//! Jujutsu and GitHub (`GitHubSourceControlProvider.ts`, `gitHubAuthStatus.ts`).
//!
//! GitHub is the only code host this server reads. The others are listed as
//! Node lists them when their tool is not installed or not signed in.

use std::{
    io::Read,
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use ocean_providers::live::process::resolve_program;
use serde_json::{Map, Value, json};

use crate::{github_auth, github_client, github_sign_in, state::AppState};

const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_OUTPUT: usize = 8_000;

fn some(text: impl Into<String>) -> Value {
    let text = text.into();
    let text = text.trim();
    if text.is_empty() {
        none()
    } else {
        json!({"_tag": "Some", "value": text})
    }
}

fn none() -> Value {
    json!({"_tag": "None"})
}

fn auth(status: &str, account: Option<&str>, host: Option<&str>, detail: Option<&str>) -> Value {
    json!({
        "status": status,
        "account": account.map_or_else(none, some),
        "host": host.map_or_else(none, some),
        "detail": detail.map_or_else(none, some),
    })
}

struct Output {
    code: i32,
    stdout: String,
    stderr: String,
}

enum Failure {
    Missing,
    Spawn,
    Timeout,
}

/// The first `MAX_OUTPUT` bytes, marked when there were more.
fn read_capped(source: impl Read) -> String {
    let mut source = source.take(MAX_OUTPUT as u64 + 1);
    let mut bytes = Vec::new();
    let _ = source.read_to_end(&mut bytes);
    let truncated = bytes.len() > MAX_OUTPUT;
    bytes.truncate(MAX_OUTPUT);
    // The rest is drained so the program is not left blocked on a full pipe.
    let _ = std::io::copy(&mut source.into_inner(), &mut std::io::sink());
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if truncated {
        text.push_str("\n\n[truncated]");
    }
    text
}

fn installed(program: &str) -> bool {
    resolve_program(program, &std::env::vars().collect()).is_file()
}

fn run(program: &str, args: &[&str], cwd: &Path) -> Result<Output, Failure> {
    let mut command = Command::new(resolve_program(program, &std::env::vars().collect()));
    command
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0800_0000);
    let mut child = command.spawn().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            Failure::Missing
        } else {
            Failure::Spawn
        }
    })?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let stdout = thread::spawn(move || stdout.map(read_capped).unwrap_or_default());
    let stderr = thread::spawn(move || stderr.map(read_capped).unwrap_or_default());
    let deadline = Instant::now() + PROBE_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(Failure::Timeout);
            }
        }
    };
    Ok(Output {
        code: status.code().unwrap_or(1),
        stdout: stdout.join().unwrap_or_default(),
        stderr: stderr.join().unwrap_or_default(),
    })
}

/// `stripVTControlCharacters`, for the escape sequences a version or sign-in
/// line can carry.
fn without_escapes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        match chars.next() {
            // A control sequence ends at its first letter or `~`.
            Some('[') => {
                for next in chars.by_ref() {
                    if next.is_ascii_alphabetic() || next == '~' {
                        break;
                    }
                }
            }
            // An operating system command ends at a bell or a terminator.
            Some(']') => {
                while let Some(next) = chars.next() {
                    if next == '\u{7}' || (next == '\u{1b}' && chars.next_if_eq(&'\\').is_some()) {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn first_line(text: &str) -> Option<String> {
    without_escapes(text)
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_string)
}

/// A probe of a program's version: the line it printed, or what went wrong and
/// what to do about it.
fn version(
    program: &str,
    args: &[&str],
    cwd: &Path,
    install_hint: &str,
) -> Result<Value, (String, Value)> {
    let operation = "source-control.discovery.probe";
    let folder = cwd.display();
    let command = format!("`{program} {}`", args.join(" "));
    let repair = |outcome: String| {
        format!("{command} {outcome}. Check the `{program}` that the server's PATH resolves.")
    };
    let spawn = format!("VCS process failed to spawn in {operation}: {program} ({folder})");
    match run(program, args, cwd) {
        Ok(output) if output.code == 0 => Ok(first_line(&output.stdout)
            .or_else(|| first_line(&output.stderr))
            .map_or_else(none, some)),
        Ok(output) => Err((
            repair(format!("exited with status {}", output.code)),
            some(format!(
                "VCS process failed in {operation}: {program} ({folder}) exited with {} - {}",
                output.code,
                exit_detail(&output.stderr)
            )),
        )),
        Err(Failure::Timeout) => Err((
            repair(format!("timed out after {}ms", PROBE_TIMEOUT.as_millis())),
            some(format!(
                "VCS process timed out in {operation}: {program} ({folder}) after {}ms",
                PROBE_TIMEOUT.as_millis()
            )),
        )),
        Err(Failure::Missing) => Err((install_hint.to_string(), some(spawn))),
        Err(Failure::Spawn) => Err((repair("failed".into()), some(spawn))),
    }
}

/// What Node's `VcsProcess` says of a failed exit, by what stderr names.
fn exit_detail(stderr: &str) -> &'static str {
    let text = stderr.to_lowercase();
    let has = |all: &[&str]| all.iter().any(|one| text.contains(one));
    if has(&[
        "authentication failed",
        "not logged in",
        "gh auth login",
        "no oauth token",
    ]) {
        "Authentication failed."
    } else if has(&["rate limit exceeded", "secondary rate limit"]) {
        "API rate limit exceeded."
    } else {
        "Process exited with a non-zero status."
    }
}

struct Tool {
    kind: &'static str,
    label: &'static str,
    executable: &'static str,
    implemented: bool,
    install_hint: &'static str,
}

fn version_control(tool: &Tool, cwd: &Path) -> Value {
    let item = |status: &str, version: Value, hint: &str, detail: Value| {
        json!({
            "kind": tool.kind,
            "label": tool.label,
            "executable": tool.executable,
            "implemented": tool.implemented,
            "status": status,
            "version": version,
            "installHint": hint,
            "detail": detail,
        })
    };
    if !installed(tool.executable) {
        return item("missing", none(), tool.install_hint, none());
    }
    match version(tool.executable, &["--version"], cwd, tool.install_hint) {
        Ok(found) => item("available", found, tool.install_hint, none()),
        Err((hint, detail)) => item("missing", none(), &hint, detail),
    }
}

struct Account {
    host: String,
    account: String,
    authenticated: bool,
    active: bool,
    error: Option<String>,
    environment_variable: Option<String>,
}

impl Account {
    fn view(&self) -> Value {
        let mut view = json!({
            "host": self.host,
            "account": self.account,
            "active": self.active,
            "authenticated": self.authenticated,
        });
        if let Some(error) = &self.error {
            view["error"] = json!(error);
        }
        if let Some(variable) = &self.environment_variable {
            view["environmentVariable"] = json!(variable);
        }
        view
    }
}

/// `gh auth status --json hosts`; `None` when the output is not that.
fn accounts(text: &str) -> Option<Vec<Account>> {
    let status: Value = serde_json::from_str(text).ok()?;
    let mut found = Vec::new();
    for entries in status.get("hosts")?.as_object()?.values() {
        for entry in entries.as_array()? {
            let text = |name: &str| entry.get(name).and_then(Value::as_str);
            let optional = |name: &str| match entry.get(name) {
                None => Some(None),
                Some(value) => value.as_str().map(Some),
            };
            let state = text("state")?;
            let host = text("host")?.trim();
            let login = text("login")?.trim();
            let active = entry.get("active")?.as_bool()?;
            let error = optional("error")?;
            let source = optional("tokenSource")?.unwrap_or_default();
            if host.is_empty() || login.is_empty() {
                continue;
            }
            found.push(Account {
                host: host.to_lowercase(),
                account: login.to_string(),
                authenticated: state == "success",
                active,
                error: error
                    .map(str::trim)
                    .filter(|error| !error.is_empty())
                    .map(str::to_string),
                environment_variable: matches!(
                    source,
                    "GH_TOKEN" | "GITHUB_TOKEN" | "GH_ENTERPRISE_TOKEN" | "GITHUB_ENTERPRISE_TOKEN"
                )
                .then(|| source.to_string()),
            });
        }
    }
    Some(found)
}

fn signed_in<'a>(accounts: &[&'a Account]) -> Option<&'a Account> {
    accounts
        .iter()
        .find(|entry| entry.authenticated && entry.active)
        .or_else(|| accounts.iter().find(|entry| entry.authenticated))
        .copied()
}

/// The account a request to `host` would use, unless the host is turned off.
fn effective<'a>(host: &str, accounts: &'a [Account], settings: &Value) -> Option<&'a Account> {
    let choice = host_choice(settings, host);
    if choice["enabled"] == false {
        return None;
    }
    let usable: Vec<&Account> = accounts
        .iter()
        .filter(|entry| entry.host == host && entry.authenticated)
        .collect();
    usable
        .iter()
        .find(|entry| entry.environment_variable.is_some())
        .copied()
        .or_else(|| {
            let chosen = choice["account"].as_str()?;
            usable.iter().find(|entry| entry.account == chosen).copied()
        })
        .or_else(|| signed_in(&usable))
}

fn host_choice(settings: &Value, host: &str) -> Value {
    settings["hosts"]
        .as_object()
        .into_iter()
        .flatten()
        .find(|(name, _)| github_auth::normalize_host(name) == host)
        .map(|(_, choice)| choice.clone())
        .unwrap_or_default()
}

/// Lines a sign-in report can be quoted from: none naming a token.
fn safe_line(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .find(|line| {
            let named = line
                .trim_start_matches(|c: char| c == '-' || c.is_whitespace())
                .to_lowercase();
            let Some(rest) = named.strip_prefix("token") else {
                return true;
            };
            let after_scopes = rest
                .trim_start()
                .strip_prefix("scope")
                .map(|rest| rest.strip_prefix('s').unwrap_or(rest));
            !(rest.starts_with(':')
                || (rest.starts_with(char::is_whitespace)
                    && after_scopes.is_some_and(|rest| rest.starts_with(':'))))
        })
        .map(str::to_string)
}

/// `parseGitHubAuth`.
fn parse_auth(output: &Output, settings: &Value) -> Value {
    let combined = [&output.stdout, &output.stderr]
        .iter()
        .filter(|text| !text.trim().is_empty())
        .map(|text| text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let parsed = accounts(&output.stdout);
    let all = parsed.as_deref().unwrap_or_default();
    let listed = |mut auth: Value| {
        if parsed.is_some() {
            auth["accounts"] = all.iter().map(Account::view).collect();
        }
        auth
    };
    let everyone: Vec<&Account> = all.iter().collect();
    let fallback = signed_in(&everyone);
    let mut hosts: Vec<&str> = Vec::new();
    for host in fallback
        .into_iter()
        .chain(all.iter())
        .map(|entry| entry.host.as_str())
    {
        if !hosts.contains(&host) {
            hosts.push(host);
        }
    }
    if let Some(chosen) = hosts.iter().find_map(|host| effective(host, all, settings)) {
        let detail = chosen.environment_variable.as_ref().map(|variable| {
            format!(
                "Using {variable} from the server environment; it overrides the account chosen in Settings."
            )
        });
        return listed(auth(
            "authenticated",
            Some(&chosen.account),
            Some(&chosen.host),
            detail.as_deref(),
        ));
    }
    if let Some(fallback) = fallback {
        return listed(auth(
            "unauthenticated",
            None,
            Some(&fallback.host),
            Some(
                "Every GitHub host gh is signed in to is turned off in Settings → Source control & issues.",
            ),
        ));
    }
    if parsed.is_some() {
        let failed = all
            .iter()
            .find(|entry| entry.active)
            .or_else(|| all.first());
        return listed(auth(
            "unauthenticated",
            None,
            failed.map(|entry| entry.host.as_str()),
            Some(failed.and_then(|entry| entry.error.as_deref()).unwrap_or(
                "Run `gh auth login` to authenticate GitHub CLI with an active account.",
            )),
        ));
    }
    // gh before 2.81.0 rejects --json with a nonzero exit that resembles a signed-out CLI.
    if output.code != 0 && combined.contains("unknown flag: --json") {
        return auth(
            "unknown",
            None,
            None,
            Some(
                "GitHub CLI is too old to report sign-in status. Update `gh` to 2.81.0 or newer (for example `brew upgrade gh`) and rescan.",
            ),
        );
    }
    let line = safe_line(&combined);
    if output.code != 0 {
        return auth(
            "unauthenticated",
            None,
            None,
            Some(
                line.as_deref()
                    .unwrap_or("Run `gh auth login` to authenticate GitHub CLI."),
            ),
        );
    }
    auth(
        "unknown",
        None,
        None,
        Some(
            line.as_deref()
                .unwrap_or("GitHub CLI auth status could not be parsed."),
        ),
    )
}

const GITHUB_HINT: &str = "Install the GitHub command-line tool (`gh`) via https://cli.github.com/ or your package manager (for example `brew install gh`).";

fn host_item(
    (kind, label): (&str, &str),
    executable: Option<&str>,
    status: &str,
    version: Value,
    install_hint: &str,
    detail: Value,
    auth: Value,
) -> Value {
    let mut item = Map::new();
    item.insert("kind".into(), json!(kind));
    item.insert("label".into(), json!(label));
    if let Some(executable) = executable {
        item.insert("executable".into(), json!(executable));
    }
    item.insert("status".into(), json!(status));
    item.insert("version".into(), version);
    item.insert("installHint".into(), json!(install_hint));
    item.insert("detail".into(), detail);
    item.insert("auth".into(), auth);
    Value::Object(item)
}

/// A host whose tool is not there.
fn absent(kind: &str, label: &str, executable: &str, install_hint: &str) -> Value {
    host_item(
        (kind, label),
        Some(executable),
        "missing",
        none(),
        install_hint,
        none(),
        auth("unknown", None, None, Some(install_hint)),
    )
}

/// What `gh` itself says.
fn github_cli(cwd: &Path, settings: &Value) -> Value {
    let item = |status: &str, version: Value, hint: &str, detail: Value, auth: Value| {
        host_item(
            ("github", "GitHub"),
            Some("gh"),
            status,
            version,
            hint,
            detail,
            auth,
        )
    };
    let missing = |hint: &str, detail: Value| {
        item(
            "missing",
            none(),
            hint,
            detail,
            auth("unknown", None, None, Some(hint)),
        )
    };
    if !installed("gh") {
        return missing(GITHUB_HINT, none());
    }
    thread::scope(|scope| {
        let found = scope.spawn(|| version("gh", &["--version"], cwd, GITHUB_HINT));
        let signed = match run("gh", &["auth", "status", "--json", "hosts"], cwd) {
            Ok(output) => parse_auth(&output, settings),
            Err(failure) => {
                let folder = cwd.display();
                let detail = if matches!(failure, Failure::Timeout) {
                    format!(
                        "VCS process timed out in source-control.discovery.auth: gh ({folder}) after {}ms",
                        PROBE_TIMEOUT.as_millis()
                    )
                } else {
                    format!(
                        "VCS process failed to spawn in source-control.discovery.auth: gh ({folder})"
                    )
                };
                auth("unknown", None, None, Some(&detail))
            }
        };
        match found.join() {
            Ok(Ok(version)) => item("available", version, GITHUB_HINT, none(), signed),
            Ok(Err((hint, detail))) => missing(&hint, detail),
            Err(_) => missing(GITHUB_HINT, none()),
        }
    })
}

/// GitHub's row, including a token saved in Settings, the app's sign-in and
/// `GH_TOKEN`, which `gh auth status` may not know of.
fn github(state: &AppState, cwd: &Path) -> Value {
    let mut settings = state.settings.snapshot().settings;
    let settings = settings
        .pointer_mut("/sourceControlHosts/github")
        .map(Value::take)
        .unwrap_or_default();
    let cli = github_cli(cwd, &settings);
    let enabled = host_choice(&settings, "github.com")["enabled"] != false;
    let app = github_sign_in::enabled();
    let offered = |mut item: Value| {
        if app {
            item["appSignIn"] = json!(true);
        }
        item
    };
    let with_auth = |auth: Value| {
        let mut item = cli.clone();
        item["status"] = json!("available");
        item["auth"] = auth;
        item
    };
    let saved = github_auth::saved_secret(state, "tokens", "github.com");
    if let Err(github_auth::CredentialError::Unresolved(provider)) = &saved
        && enabled
    {
        let why = format!(
            "Could not read the credential from the secret provider \"{provider}\". Unlock or fix it in Settings, then try again."
        );
        return offered(with_auth(auth(
            "unauthenticated",
            None,
            Some("github.com"),
            Some(&why),
        )));
    }
    let saved_token = matches!(saved, Ok(Some(_)));
    let signed_in = app
        && !saved_token
        && settings["signIns"]
            .as_object()
            .into_iter()
            .flatten()
            .any(|(host, session)| {
                github_auth::normalize_host(host) == "github.com"
                    && session.as_str().is_some_and(|text| !text.trim().is_empty())
            });
    let variable = ["GH_TOKEN", "GITHUB_TOKEN"]
        .into_iter()
        .find(|name| std::env::var(name).is_ok_and(|value| !value.trim().is_empty()));
    let app_name = github_sign_in::APP_NAME;
    let source = if saved_token {
        Some("the token saved in Settings".to_string())
    } else if signed_in {
        Some(format!("the {app_name} sign-in"))
    } else {
        variable.map(str::to_string)
    };
    let Some(source) = source.filter(|_| enabled) else {
        return offered(cli);
    };
    let viewer = github_client::rest(state, "github.com", None, "GET", "user", None);
    let answered = viewer.and_then(|answer| {
        if (200..300).contains(&answer.status) {
            Ok(answer)
        } else {
            Err(github_client::ApiError::Unreadable)
        }
    });
    let mut auth = match answered {
        Ok(answer) => match answer
            .json()
            .as_ref()
            .and_then(|body| body["login"].as_str())
        {
            Some(login) => {
                let detail = if saved_token {
                    "Using the token saved in Settings; it overrides GH_TOKEN and the gh login."
                        .to_string()
                } else if signed_in {
                    format!("Signed in with {app_name}.")
                } else {
                    format!(
                        "Using {} from the server environment; it overrides the account chosen in Settings.",
                        variable.unwrap_or_default()
                    )
                };
                auth(
                    "authenticated",
                    Some(login),
                    Some("github.com"),
                    Some(&detail),
                )
            }
            None => refused(saved_token, signed_in, &source),
        },
        Err(github_client::ApiError::Unauthorized) => refused(saved_token, signed_in, &source),
        Err(error) => {
            let what = if saved_token || signed_in {
                source.clone()
            } else {
                format!("the token in {source}")
            };
            let detail = format!("Could not check {what}: {}", said(&error));
            auth("unknown", None, Some("github.com"), Some(&detail))
        }
    };
    if let Some(accounts) = cli["auth"].get("accounts") {
        auth["accounts"] = accounts.clone();
    }
    offered(with_auth(auth))
}

fn refused(saved_token: bool, signed_in: bool, source: &str) -> Value {
    let app_name = github_sign_in::APP_NAME;
    let detail = if saved_token {
        "GitHub refused the token saved in Settings. Replace or remove it in Settings → Source control & issues."
            .to_string()
    } else if signed_in {
        format!(
            "GitHub refused the {app_name} sign-in. Sign in again in Settings → Source control & issues."
        )
    } else {
        format!(
            "GitHub refused the token in {source}. Replace it, or unset it to use `gh auth login`."
        )
    };
    auth("unauthenticated", None, Some("github.com"), Some(&detail))
}

/// What Node's GitHub error says.
fn said(error: &github_client::ApiError) -> String {
    match error {
        github_client::ApiError::RateLimited(_) | github_client::ApiError::Paused(_) => {
            "GitHub API rate limit exceeded.".into()
        }
        github_client::ApiError::Failed { messages, .. } if !messages.is_empty() => {
            format!("GitHub returned an error: {}", messages.join("; "))
        }
        github_client::ApiError::Failed { .. } => "GitHub returned an error.".into(),
        github_client::ApiError::NotFound => "GitHub could not find the requested resource.".into(),
        _ => "Could not reach GitHub at github.com.".into(),
    }
}

/// The hosts this server does not read, in the order Node lists them.
fn other_hosts() -> [Value; 7] {
    [
        absent(
            "cursor-origin",
            "Cursor Origin",
            "origin",
            "Install the Origin CLI with `curl -fsSL https://downloads.cursor.com/origin/install.sh | sh`, then run `origin auth login`.",
        ),
        absent(
            "gitlab",
            "GitLab",
            "glab",
            "Install the GitLab command-line tool (`glab`) from https://gitlab.com/gitlab-org/cli or your package manager (for example `brew install glab`).",
        ),
        absent(
            "gitcafe",
            "GitCafe",
            "cafe",
            "Install the GitCafe CLI with `bun install -g @gitcafe/cli`, then run `cafe auth login --host https://git.cafe/api`, save a token in Settings, or set CAFE_TOKEN on the server.",
        ),
        absent(
            "tanstack-source",
            "TanStack Source",
            "src",
            "Install the TanStack Source CLI with `curl -fsSL https://source.tanstack.com/install | sh`, then run `src auth login --web --hostname source.tanstack.com`, save a token in Settings, or set SRC_TOKEN on the server.",
        ),
        absent(
            "forgejo",
            "Forgejo / Gitea",
            "gt",
            "Install `fj` 0.6 or later from https://codeberg.org/forgejo-contrib/forgejo-cli and run `fj --host <server-url> auth add-token`, or install `gt` 2.0 or later from https://gitea.com/gitea/cli and run `gt auth login --host <server-url>` for each Forgejo or Gitea server.",
        ),
        // Bitbucket has no tool; with no token it is offered signed out.
        host_item(
            ("bitbucket", "Bitbucket"),
            None,
            "available",
            none(),
            "Add a Bitbucket token in Settings → Source control & issues.",
            none(),
            auth(
                "unauthenticated",
                None,
                Some("bitbucket.org"),
                Some(
                    "Add a Bitbucket token in Settings → Source control & issues, or set the OCEAN_BITBUCKET_* environment variables on the server.",
                ),
            ),
        ),
        absent(
            "azure-devops",
            "Azure DevOps",
            "az",
            "Install the Azure command-line tools (`az`), then enable Azure DevOps support with `az extension add --name azure-devops`.",
        ),
    ]
}

/// What the machine has to work with. Blocking.
pub(crate) fn discover(state: &AppState) -> Value {
    let cwd = std::env::current_dir().unwrap_or_default();
    let git = Tool {
        kind: "git",
        label: "Git",
        executable: "git",
        implemented: true,
        install_hint: "Install Git from https://git-scm.com/downloads or with your package manager.",
    };
    let jj = Tool {
        kind: "jj",
        label: "Jujutsu",
        executable: "jj",
        implemented: false,
        install_hint: "Install Jujutsu with `brew install jj` or from https://github.com/jj-vcs/jj.",
    };
    thread::scope(|scope| {
        let git = scope.spawn(|| version_control(&git, &cwd));
        let jj = scope.spawn(|| version_control(&jj, &cwd));
        let github = github(state, &cwd);
        let systems: Vec<Value> = [git, jj]
            .into_iter()
            .filter_map(|probe| probe.join().ok())
            .collect();
        let hosts: Vec<Value> = std::iter::once(github).chain(other_hosts()).collect();
        json!({"versionControlSystems": systems, "sourceControlProviders": hosts})
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_naming_a_token_is_never_quoted() {
        let text = "  - Token: gho_x\n- token scopes: repo\nTokens are read from disk";
        assert_eq!(
            safe_line(text).as_deref(),
            Some("Tokens are read from disk")
        );
    }
}
