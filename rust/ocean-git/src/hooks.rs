//! The hooks a repository's owner set up: the files in its hooks directory, and
//! the ones Git's configuration defines, which Git 2.54 and later run whatever
//! `core.hooksPath` says. Read and switched off as `GitVcsDriver` does.

use std::{fs, io, path::Path, time::Duration};

use crate::{
    refs::{Failed, GitFailure, driver_failure},
    runner::{self, RunGitOptions, Runner},
    status::commit::Call,
};

/// Git runs these around a push: `pre-push`, and `reference-transaction` as it
/// records the pushed ref.
const PUSH_HOOKS: [&str; 2] = ["pre-push", "reference-transaction"];

/// A `hook.<name>` section of Git's configuration.
struct Configured {
    name: String,
    /// Read so that a doubt counts as one.
    on_push: bool,
}

/// Every hook Git's configuration defines, from all of its files and whatever
/// they include.
fn configured(cwd: &str) -> Result<Vec<Configured>, Failed> {
    let args = [
        "config",
        "--null",
        "--get-regexp",
        r"^hook\..+\.(command|event|enabled)$",
    ];
    let operation = "GitVcsDriver.configuredHooks";
    let options = RunGitOptions {
        timeout: Some(Duration::from_secs(30)),
        // `git config` alone reads only the file `GIT_CONFIG` names, and a push
        // reads all of them.
        remove_env_names: &["GIT_CONFIG"],
        ..RunGitOptions::new(Runner::Driver, true)
    };
    let output = runner::run_git_with_options(operation, Path::new(cwd), args, &[], None, options)
        .map_err(|error| driver_failure(operation, cwd, args.len(), &error))?;
    let unreadable = || {
        GitFailure::plain(
            operation,
            "git",
            cwd,
            "Could not read the hooks in Git's configuration.",
        )
    };
    // Git exits 1 when no key matches.
    if output.code == 1 && output.stdout.is_empty() {
        return Ok(Vec::new());
    }
    if output.code != 0 {
        return Err(unreadable());
    }
    let mut sections: Vec<(String, String, Vec<String>, bool)> = Vec::new();
    // One `key\nvalue` per record, or the key alone for a valueless one.
    for record in output.stdout_lossy().split('\0').filter(|r| !r.is_empty()) {
        let (key, value) = match record.split_once('\n') {
            Some((key, value)) => (key, Some(value)),
            None => (record, None),
        };
        let Some((name, variable)) = key
            .strip_prefix("hook.")
            .and_then(|key| key.rsplit_once('.'))
        else {
            return Err(unreadable());
        };
        let at = sections
            .iter()
            .position(|section| section.0 == name)
            .unwrap_or_else(|| {
                sections.push((name.to_string(), String::new(), Vec::new(), false));
                sections.len() - 1
            });
        let section = &mut sections[at];
        match (variable, value) {
            ("command", value) => section.1 = value.unwrap_or_default().to_string(),
            // Only the values Git surely reads as false turn a hook off here.
            ("enabled", value) => {
                section.3 = ["false", "no", "off", "0", ""]
                    .iter()
                    .any(|no| value.unwrap_or("true").eq_ignore_ascii_case(no));
            }
            // An empty value clears the events before it; one without a value is
            // taken as any event.
            (_, Some("")) => section.2.clear(),
            (_, value) => section.2.push(value.unwrap_or(PUSH_HOOKS[0]).to_string()),
        }
    }
    Ok(sections
        .into_iter()
        // `hook.<event>.enabled` alone is Git 2.55's switch for an event, not a
        // hook.
        .filter(|(_, command, events, _)| !command.is_empty() || !events.is_empty())
        .map(|(name, _, events, off)| Configured {
            on_push: !off
                && PUSH_HOOKS
                    .iter()
                    .any(|hook| events.iter().any(|e| e == hook)),
            name,
        })
        .collect())
}

/// Runs `run` with the repository's hooks off for every Git command it starts
/// on this thread.
pub fn without_hooks<T>(cwd: &str, run: impl FnOnce() -> T) -> Result<T, Failed> {
    let names = configured(cwd)?.into_iter().map(|hook| hook.name).collect();
    Ok(runner::with_hooks_off(names, run))
}

/// Whether a push from `cwd` would start a hook. One that cannot be read is an
/// error: unknown never counts as no hook.
pub fn has_push_hook(cwd: &str) -> Result<bool, Failed> {
    if configured(cwd)?.iter().any(|hook| hook.on_push) {
        return Ok(true);
    }
    // Without `--path-format`, which Git before 2.31 echoes: the path is
    // absolute or from `cwd`.
    let args = ["rev-parse", "--git-path", "hooks"];
    let call = Call::new("GitVcsDriver.pushHooks", cwd, &args);
    let answer = call.stdout()?;
    let answer = answer.trim_end_matches(['\r', '\n']);
    let unfound = || {
        GitFailure::plain(
            call.operation,
            "git",
            cwd,
            "Could not find the repository's hooks directory.",
        )
    };
    if answer.is_empty() {
        return Err(unfound());
    }
    let hooks = Path::new(cwd).join(answer);
    for name in PUSH_HOOKS {
        match fs::metadata(hooks.join(name)) {
            // Git skips a hook it may not execute; Windows has no such bit.
            Ok(found) if found.is_file() && executable(&found) => return Ok(true),
            Ok(_) => {}
            // No such file, or a hooks path that is not a directory.
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) => {}
            Err(_) => return Err(unfound()),
        }
    }
    Ok(false)
}

#[cfg(unix)]
fn executable(found: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    found.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn executable(_: &fs::Metadata) -> bool {
    true
}
