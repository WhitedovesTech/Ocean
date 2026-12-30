//! Claude sign-in, as Node's `ClaudeAuth.ts`: it runs the unmodified `claude
//! auth login` and only passes the code from claude.ai to its input. Ocean never
//! reads or stores Claude's credentials: success is the CLI's exit code plus
//! `claude auth status`.

use std::{path::PathBuf, sync::Arc, time::Duration};

use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::{Backend, BoxFuture, Changed, Complete, FlowContext, SetupError};
use crate::live::{
    ProviderConfig, claude_launch, env,
    process::{Program, ProgramSpec},
    random_uuid,
};

const STATUS: Duration = Duration::from_secs(30);
const STOP: Duration = Duration::from_secs(3);
const MAX_URL: usize = 16_384;
const MAX_CODE: usize = 4_096;
const MAX_OUTPUT: usize = 64 * 1024;

pub(super) struct ClaudeAuth {
    pub config: ProviderConfig,
    pub changed: Changed,
}

/// Without the terminal escapes a CLI colours its links with.
fn plain(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        match chars.next() {
            // An operating system command ends with BEL or ESC \.
            Some(']') => {
                while let Some(c) = chars.next() {
                    if c == '\u{7}' || (c == '\u{1b}' && chars.next_if_eq(&'\\').is_some()) {
                        break;
                    }
                }
            }
            // A control sequence ends with a letter or one of the signs around them.
            Some('[') => {
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// A sign-in page of Claude's own; anything else is ignored.
fn sign_in_url(value: &str) -> Option<&str> {
    let text = value.trim();
    if text.len() > MAX_URL || text.chars().any(char::is_whitespace) {
        return None;
    }
    let url = url::Url::parse(text).ok()?;
    let host = url.host_str()?;
    let claude = ["claude.ai", "claude.com", "anthropic.com"]
        .iter()
        .any(|domain| {
            host == *domain
                || host
                    .strip_suffix(domain)
                    .is_some_and(|rest| rest.ends_with('.'))
        });
    (url.scheme() == "https" && url.username().is_empty() && url.password().is_none() && claude)
        .then_some(text)
}

/// The first Claude sign-in link in a line the CLI printed.
fn printed_url(line: &str) -> Option<String> {
    let line = plain(line);
    line.split_whitespace().find_map(|token| {
        let token = &token[token.find("https://")?..];
        let token =
            token.trim_end_matches(['.', ',', ';', ':', '!', '?', ')', '>', ']', '"', '\'']);
        sign_in_url(token).map(String::from)
    })
}

impl ClaudeAuth {
    fn spec(&self, args: &[&str], browser: bool, cwd: PathBuf) -> ProgramSpec {
        let mut environment = claude_launch::instance_environment(&self.config);
        if browser {
            // The CLI reads this as "no browser" and only prints its link.
            environment.insert("BROWSER".into(), "true".into());
        }
        let binary = match self.config.binary_path.trim() {
            "" => "claude".to_string(),
            path => env::expand_home(path, &env::home_directory(&self.config.host_environment)),
        };
        ProgramSpec {
            max_line: MAX_OUTPUT,
            write_timeout: STATUS,
            program: binary,
            args: args.iter().map(|arg| (*arg).to_string()).collect(),
            environment,
            cwd: Some(cwd),
        }
    }

    fn home(&self) -> PathBuf {
        PathBuf::from(env::home_directory(&self.config.host_environment))
    }

    /// Runs a short `claude auth` command: its exit code and output, or
    /// nothing when it could not be run in time.
    async fn run(&self, args: &[&str]) -> Option<(Option<i32>, String)> {
        let (program, mut lines) =
            Program::start(self.spec(args, false, self.home()), None).ok()?;
        let read = async {
            let mut output = String::new();
            while let Ok(Some(line)) = lines.next().await {
                if output.len() + line.len() > MAX_OUTPUT {
                    break;
                }
                output.push_str(&line);
                output.push('\n');
            }
            (program.exit_code().await, output)
        };
        let done = tokio::time::timeout(STATUS, read).await.ok();
        program.stop(STOP).await;
        done
    }

    async fn signed_in(&self) -> bool {
        let Some((Some(0), output)) = self.run(&["auth", "status", "--json"]).await else {
            return false;
        };
        serde_json::from_str::<Value>(&output).is_ok_and(|status| status["loggedIn"] == true)
    }

    async fn login(
        &self,
        method: &str,
        context: &mut FlowContext,
        folder: PathBuf,
    ) -> Result<(), SetupError> {
        let flag = format!("--{method}");
        let spec = self.spec(&["auth", "login", &flag], true, folder);
        let (program, mut lines) = Program::start(spec, None)
            .map_err(|_| SetupError::new("start", "Could not start Claude Code sign-in."))?;
        let result = self.converse(&program, &mut lines, context).await;
        program.stop(STOP).await;
        // The CLI may have changed the sign-in even when what follows fails.
        (self.changed)().await;
        let code = result?;
        if code != Some(0) {
            return Err(SetupError::new(
                "start",
                "Claude Code could not finish sign-in. Start sign-in again.",
            ));
        }
        if !self.signed_in().await {
            return Err(SetupError::new(
                "start",
                "Claude Code did not report a signed-in account. Start sign-in again.",
            ));
        }
        Ok(())
    }

    /// Shows the link, passes the pasted code on and waits for the CLI's exit.
    async fn converse(
        &self,
        program: &Program,
        lines: &mut crate::live::process::Lines,
        context: &mut FlowContext,
    ) -> Result<Option<i32>, SetupError> {
        let stopped_early = || {
            SetupError::new(
                "start",
                "Claude Code stopped before it showed a sign-in link.",
            )
        };
        let url = loop {
            tokio::select! {
                line = lines.next() => match line {
                    Ok(Some(line)) => {
                        if let Some(url) = printed_url(&line) {
                            break url;
                        }
                    }
                    _ => return Err(stopped_early()),
                },
                () = context.stopped() => return Err(stopped_early()),
            }
        };
        let (send, mut codes) = mpsc::unbounded_channel::<String>();
        let flow = context.clone();
        let sent = std::sync::atomic::AtomicBool::new(false);
        let complete: Complete = Arc::new(move |pasted: &str| {
            let code = pasted.trim();
            if sent.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(SetupError::new(
                    "complete",
                    "A code was already sent. Start sign-in again to retry.",
                ));
            }
            if code.is_empty() || code.len() > MAX_CODE || code.chars().any(char::is_whitespace) {
                return Err(SetupError::new(
                    "complete",
                    "Paste the code that claude.ai shows, then try again.",
                ));
            }
            sent.store(true, std::sync::atomic::Ordering::Relaxed);
            let _ = send.send(code.to_string());
            flow.verifying();
            Ok(())
        });
        context.interact(
            json!({
                "type": "browser",
                "id": context.flow_id,
                "url": url,
                "requiresConsent": false,
                "acceptsCallback": true,
                "callbackKind": "code",
            }),
            None,
            Some(complete),
        );
        let mut open = true;
        loop {
            tokio::select! {
                code = codes.recv(), if open => match code {
                    Some(code) => {
                        let _ = program.send(code).await;
                    }
                    None => open = false,
                },
                line = lines.next() => if !matches!(line, Ok(Some(_))) {
                    break;
                },
                () = context.stopped() => return Err(stopped_early()),
            }
        }
        let code = program.exit_code().await;
        context.verifying();
        Ok(code)
    }
}

impl Backend for ClaudeAuth {
    fn methods(&self) -> Value {
        json!([
            {
                "id": "claudeai",
                "name": "Claude subscription",
                "description": "Use a Claude Pro, Max, Team, or Enterprise plan.",
                "type": "agent",
            },
            {
                "id": "console",
                "name": "Anthropic Console",
                "description": "Use API usage billing from an Anthropic Console account.",
                "type": "agent",
            },
            {
                "id": "sso",
                "name": "Single sign-on",
                "description": "Use your organization's SSO.",
                "type": "agent",
            },
        ])
    }

    fn authenticate(
        self: Arc<Self>,
        method: String,
        mut context: FlowContext,
    ) -> BoxFuture<Result<(), SetupError>> {
        Box::pin(async move {
            let folder = std::env::temp_dir().join(format!("ocean-claude-login-{}", random_uuid()));
            std::fs::create_dir_all(&folder)
                .map_err(|_| SetupError::new("start", "Could not prepare Claude Code sign-in."))?;
            let result = self.login(&method, &mut context, folder.clone()).await;
            let _ = std::fs::remove_dir_all(&folder);
            result
        })
    }

    fn logout(self: Arc<Self>) -> BoxFuture<Result<String, SetupError>> {
        Box::pin(async move {
            let failed = || SetupError::new("logout", "Could not sign out of Claude Code.");
            let result = self.run(&["auth", "logout"]).await;
            (self.changed)().await;
            match result {
                Some((Some(0), _)) => Ok("Signed out of Claude Code.".to_string()),
                _ => Err(failed()),
            }
        })
    }
}
