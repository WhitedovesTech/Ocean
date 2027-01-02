//! The hooks a repository's owner set up: the files in its hooks directory, and
//! the ones Git's configuration defines, which Git 2.54 and later run whatever
//! `core.hooksPath` says. Read and switched off as `GitVcsDriver` does.

use std::{
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

use sha2::{Digest as _, Sha256};

use crate::{
    refs::{Failed, GitFailure, driver_failure},
    runner::{self, RunGitOptions, Runner},
    status::commit::Call,
};

/// Git runs these around a push: `pre-push`, and `reference-transaction` as it
/// records the pushed ref.
const PUSH_HOOKS: [&str; 2] = ["pre-push", "reference-transaction"];

/// What husky 9 and Vite+ install as every hook: it sources `h` beside it, and
/// that runner starts the script of the same name one directory up.
const SHIM_FOR_SCRIPT_ABOVE: &str = "#!/usr/bin/env sh\n. \"$(dirname \"$0\")/h\"";

/// A `hook.<name>` section of Git's configuration.
struct Configured {
    name: String,
    command: String,
    /// The points of a push that start it, read so that a doubt counts as one.
    on_push: Vec<&'static str>,
}

/// What a push would run.
#[derive(Clone, Debug)]
pub struct PushHooks {
    /// Everything the digest covers, files Git starts first.
    pub files: Vec<String>,
    /// The configured hooks, by name and command.
    pub commands: Vec<(String, String)>,
    pub digest: String,
    /// The files Git starts, by the hook's name.
    scripts: Vec<(&'static str, PathBuf)>,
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
        .map(|(name, command, events, off)| Configured {
            on_push: PUSH_HOOKS
                .into_iter()
                .filter(|hook| !off && events.iter().any(|event| event == hook))
                .collect(),
            name,
            command,
        })
        .collect())
}

/// Runs `run` with the repository's hooks off for every Git command it starts
/// on this thread.
pub fn without_hooks<T>(cwd: &str, run: impl FnOnce() -> T) -> Result<T, Failed> {
    let names = configured(cwd)?.into_iter().map(|hook| hook.name).collect();
    Ok(runner::with_hooks_off(names, run))
}

/// [`without_hooks`] for commands in any of several repositories, each with
/// hooks of its own.
pub fn without_hooks_in<T>(cwds: &[String], run: impl FnOnce() -> T) -> Result<T, Failed> {
    let mut names = Vec::new();
    for cwd in cwds {
        names.extend(configured(cwd)?.into_iter().map(|hook| hook.name));
    }
    Ok(runner::with_hooks_off(names, run))
}

/// Whether a push from `cwd` would start a hook. One that cannot be read is an
/// error: unknown never counts as no hook.
pub fn has_push_hook(cwd: &str) -> Result<bool, Failed> {
    if configured(cwd)?.iter().any(|hook| !hook.on_push.is_empty()) {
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

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The hooks directory of `cwd`, whatever `core.hooksPath` says it is.
fn hooks_directory(cwd: &str) -> Result<PathBuf, Failed> {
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
    std::path::absolute(Path::new(cwd).join(answer)).map_err(|_| unfound())
}

/// What a push from `cwd` would run, `None` for nothing. A file or setting that
/// cannot be read is an error rather than no hook. For the husky shim the digest
/// also covers the runner and script it names, and nothing those go on to run.
pub fn push_hooks(cwd: &str) -> Result<Option<PushHooks>, Failed> {
    // Asked while hooks are off, Git would name none.
    runner::with_hooks_on(|| read_push_hooks(cwd))
}

fn read_push_hooks(cwd: &str) -> Result<Option<PushHooks>, Failed> {
    let directory = hooks_directory(cwd)?;
    // Git skips a hook it may not execute; a file it merely names need not be.
    let read = |file: &Path, runnable: bool| -> Result<Option<Vec<u8>>, Failed> {
        let unreadable = || {
            GitFailure::plain(
                "GitVcsDriver.pushHooks",
                "git",
                cwd,
                format!("Could not read the hook {}.", file.display()),
            )
        };
        match fs::metadata(file) {
            Ok(found) if !found.is_file() || (runnable && !executable(&found)) => Ok(None),
            Ok(_) => fs::read(file).map(Some).map_err(|_| unreadable()),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                Ok(None)
            }
            Err(_) => Err(unreadable()),
        }
    };
    let mut scripts = Vec::new();
    let mut covered: Vec<(PathBuf, Vec<u8>)> = Vec::new();
    let cover = |covered: &mut Vec<(PathBuf, Vec<u8>)>, file: PathBuf, contents| match covered
        .iter_mut()
        .find(|(held, _)| *held == file)
    {
        Some(held) => held.1 = contents,
        None => covered.push((file, contents)),
    };
    for name in PUSH_HOOKS {
        let file = directory.join(name);
        let Some(contents) = read(&file, true)? else {
            continue;
        };
        scripts.push((name, file.clone()));
        let shim = String::from_utf8_lossy(&contents)
            .replace("\r\n", "\n")
            .trim()
            == SHIM_FOR_SCRIPT_ABOVE;
        cover(&mut covered, file, contents);
        if !shim {
            continue;
        }
        let above = directory.parent().unwrap_or(&directory);
        for named in [directory.join("h"), above.join(name)] {
            if let Some(more) = read(&named, false)? {
                cover(&mut covered, named, more);
            }
        }
    }
    let on_push: Vec<Configured> = configured(cwd)?
        .into_iter()
        .filter(|hook| !hook.on_push.is_empty())
        .collect();
    if scripts.is_empty() && on_push.is_empty() {
        return Ok(None);
    }
    let mut parts: Vec<String> = covered
        .iter()
        .map(|(file, contents)| format!("{}\0{}", file.display(), sha256_hex(contents)))
        .collect();
    // With the points of the push that start it: the same command moved to
    // another is a change.
    parts.extend(on_push.iter().map(|hook| {
        format!(
            "hook\0{}\0{}\0{}",
            hook.name,
            hook.command,
            hook.on_push.join(",")
        )
    }));
    Ok(Some(PushHooks {
        files: covered
            .iter()
            .map(|(file, _)| file.display().to_string())
            .collect(),
        commands: on_push
            .into_iter()
            .map(|hook| (hook.name, hook.command))
            .collect(),
        digest: sha256_hex(parts.join("\n").as_bytes()),
        scripts,
    }))
}

/// A hooks directory for one push: a launcher for each approved hook, which
/// starts the hook by its own path as husky's `$0` lookups need.
struct Approved(PathBuf);

impl Approved {
    fn write(state_dir: &Path, hooks: &PushHooks) -> io::Result<Approved> {
        let parent = state_dir.join("push-hooks");
        fs::create_dir_all(&parent)?;
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        let directory = parent.join(format!("push-{}-{unique:x}", std::process::id()));
        fs::create_dir(&directory)?;
        let approved = Approved(directory);
        for (name, file) in &hooks.scripts {
            // Git for Windows starts hooks with its own sh, which reads forward slashes.
            let target = file.display().to_string();
            let target = if cfg!(windows) {
                target.replace('\\', "/")
            } else {
                target
            };
            let script = format!(
                "#!/bin/sh\nexec '{}' \"$@\"\n",
                target.replace('\'', "'\\''")
            );
            write_script(&approved.0.join(name), &script)?;
        }
        // Git skips a hook it may not execute, so this fails unless a script
        // written here the same way runs. Windows has no such permission.
        #[cfg(unix)]
        {
            let probe = approved.0.join("started");
            write_script(&probe, "#!/bin/sh\nexit 0\n")?;
            let ran = std::process::Command::new(&probe)
                .env_clear()
                .current_dir(&approved.0)
                .status()?;
            fs::remove_file(&probe)?;
            if !ran.success() {
                return Err(io::Error::other("the hooks directory runs no script"));
            }
        }
        Ok(approved)
    }
}

impl Drop for Approved {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write_script(file: &Path, script: &str) -> io::Result<()> {
    fs::write(file, script)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(file, fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

/// Runs `run` with the repository's hooks off for every Git command but the
/// pushes, which run the hooks of `approved` and no others.
pub fn with_approved_hooks<T>(
    cwd: &str,
    state_dir: &Path,
    approved: &PushHooks,
    run: impl FnOnce() -> T,
) -> Result<T, Failed> {
    let configured = runner::with_hooks_on(|| configured(cwd))?;
    let held = |name: &str| approved.commands.iter().any(|(held, _)| held == name);
    let push_off = configured
        .iter()
        .filter(|hook| !held(&hook.name))
        .map(|hook| hook.name.clone())
        .collect();
    let all = configured.into_iter().map(|hook| hook.name).collect();
    let directory = Approved::write(state_dir, approved).map_err(|_| {
        GitFailure::plain(
            "GitVcsDriver.pushHooks",
            "git",
            cwd,
            "Could not prepare the approved push hooks. Nothing was pushed.",
        )
    })?;
    Ok(runner::with_push_hooks(
        all,
        (directory.0.clone(), push_off),
        run,
    ))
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
