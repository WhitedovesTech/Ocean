//! The background fetch behind a status, as Node's `fetchRemoteForStatus` in
//! `GitVcsDriverCore.ts`: it downloads into a folder only this fetch writes to,
//! and no ref moves before the repository holds what it points at. Then the
//! remote's default branch is followed and what was fetched is packed.

use std::{
    collections::HashMap,
    ffi::OsStr,
    fs, io,
    path::{Path, PathBuf},
    sync::{
        LazyLock, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use crate::runner::{GitError, GitOutput, RunGitOptions, Runner, run_git_with_options};
use crate::win_path;

const FETCH_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const REFRESH_TIMEOUT: Duration = Duration::from_secs(5);
/// Asking the remote for its HEAD is one more round trip.
const REMOTE_HEAD_INTERVAL: Duration = Duration::from_secs(5 * 60);
const REPACK_INTERVAL: Duration = Duration::from_secs(60 * 60);
/// As long as Git itself waits after a failed `gc --auto`.
const REPACK_FAILURE_COOLDOWN: Duration = Duration::from_secs(24 * 60 * 60);
const REPACK_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const PACK_LIMIT: usize = 50;
const LOOSE_LIMIT: usize = 6_700;
/// A background poll must not start the repository's hooks.
const NO_HOOKS: [&str; 2] = ["-c", "core.hooksPath=/dev/null"];
const QUIET: [(&str, &str); 5] = [
    ("GCM_INTERACTIVE", "never"),
    ("GIT_ASKPASS", ""),
    ("GIT_TERMINAL_PROMPT", "0"),
    ("SSH_ASKPASS", ""),
    ("SSH_ASKPASS_REQUIRE", "never"),
];

type Env = Vec<(String, String)>;

fn run(
    operation: &str,
    cwd: &str,
    args: &[&str],
    env: &Env,
    timeout: Duration,
) -> Result<GitOutput, GitError> {
    let env: Vec<(&str, &OsStr)> = env
        .iter()
        .map(|(name, value)| (name.as_str(), OsStr::new(value)))
        .collect();
    let options = RunGitOptions {
        timeout: Some(timeout),
        ..RunGitOptions::new(Runner::Driver, true)
    };
    run_git_with_options(operation, Path::new(cwd), args, &env, None, options)
}

fn succeeded(result: Result<GitOutput, GitError>) -> Option<GitOutput> {
    result.ok().filter(|output| output.code == 0)
}

fn quiet_env() -> Env {
    let mut env: Env = QUIET
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .to_vec();
    if std::env::var("OCEAN_GIT_PRESERVE_ASKPASS").as_deref() == Ok("1") {
        env[1].1 = std::env::var("GIT_ASKPASS").unwrap_or_default();
    }
    env
}

/// The SSH command and variant pinned in the environment, so a later read
/// cannot pick up the repository's own settings.
fn ssh_env(cwd: &str, common: &str) -> Option<Env> {
    let mut args = NO_HOOKS.to_vec();
    args.extend([
        "--git-dir",
        common,
        "config",
        "--includes",
        "--null",
        "--show-scope",
        "--get-regexp",
        "^(core\\.sshcommand|ssh\\.variant)$",
    ]);
    let listed = run(
        "GitVcsDriver.statusFetchSshEnv",
        cwd,
        &args,
        &Vec::new(),
        Duration::from_secs(30),
    )
    .ok()?;
    let text = String::from_utf8_lossy(&listed.stdout).into_owned();
    let mut settings: HashMap<&str, Option<&str>> = HashMap::new();
    // Git exits 1 when neither key matches.
    if listed.code != 1 || !text.is_empty() {
        if listed.code != 0 {
            return None;
        }
        let records: Vec<&str> = text.strip_suffix('\0')?.split('\0').collect();
        if !records.len().is_multiple_of(2) {
            return None;
        }
        for pair in records.chunks(2) {
            if !matches!(pair[0], "system" | "global" | "command") {
                continue;
            }
            match pair[1].split_once('\n') {
                Some((key, value)) => settings.insert(key, Some(value)),
                None => settings.insert(pair[1], None),
            };
        }
    }
    let inherited = |name: &str| std::env::var(name).ok();
    let chosen = |name: &str, key: &str| match inherited(name) {
        Some(value) => Some(Some(value)),
        // A key written without a value cannot be used.
        None => match settings.get(key) {
            Some(None) => None,
            Some(Some(value)) => Some(Some((*value).to_string())),
            None => Some(None),
        },
    };
    let command = chosen("GIT_SSH_COMMAND", "core.sshcommand")?;
    let variant = chosen("GIT_SSH_VARIANT", "ssh.variant")?;
    // `GIT_SSH` is a program's path; `GIT_SSH_COMMAND` is shell syntax.
    let program = inherited("GIT_SSH")
        .map(|path| {
            if cfg!(windows) {
                path.replace('\\', "/")
            } else {
                path
            }
        })
        .unwrap_or_else(|| "ssh".to_string());
    let plain = !program.is_empty()
        && program
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_./:+-".contains(c));
    let fallback = if plain {
        program
    } else {
        format!("'{}'", program.replace('\'', "'\\''"))
    };
    Some(vec![
        ("GIT_SSH_COMMAND".to_string(), command.unwrap_or(fallback)),
        (
            "GIT_SSH_VARIANT".to_string(),
            variant.unwrap_or_else(|| "auto".to_string()),
        ),
    ])
}

/// Makes Git write new objects to `private` and read the repository's, listed
/// flat: nesting them a level deeper can pass Git's depth limit.
fn object_env(private: &str, repository: &str, counted: &str) -> Env {
    let quoted = |entry: &str| {
        if entry.starts_with('"') {
            entry.to_string()
        } else {
            format!("\"{}\"", entry.replace('\\', "\\\\").replace('"', "\\\""))
        }
    };
    let alternates: Vec<String> = std::iter::once(repository)
        .chain(
            counted
                .split('\n')
                .filter_map(|line| line.strip_prefix("alternate: ")),
        )
        .map(quoted)
        .collect();
    vec![
        ("GIT_OBJECT_DIRECTORY".to_string(), private.to_string()),
        (
            "GIT_ALTERNATE_OBJECT_DIRECTORIES".to_string(),
            alternates.join(if cfg!(windows) { ";" } else { ":" }),
        ),
    ]
}

/// Moves finished packs and loose objects into the repository. A pack's index
/// goes last: Git reads a pack as soon as it sees the index.
fn adopt(private: &Path, repository: &Path) -> io::Result<()> {
    for entry in fs::read_dir(private)? {
        let directory = entry?.file_name().to_string_lossy().into_owned();
        let loose = directory.len() == 2
            && directory
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
        if directory != "pack" && !loose {
            continue;
        }
        let mut names = fs::read_dir(private.join(&directory))?
            .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
            .collect::<io::Result<Vec<_>>>()?;
        names.retain(|name| !name.starts_with("tmp_"));
        names.sort_by_key(|name| (name.ends_with(".idx"), name.clone()));
        if names.is_empty() {
            continue;
        }
        fs::create_dir_all(repository.join(&directory))?;
        for name in names {
            let target = repository.join(&directory).join(&name);
            if !target.exists() {
                fs::rename(private.join(&directory).join(&name), target)?;
            }
        }
    }
    Ok(())
}

/// A folder of this fetch's own, named like Git's quarantine so `git gc`
/// prunes one a crash left. Removed when dropped.
struct PrivateObjects(PathBuf);

impl PrivateObjects {
    fn make(objects: &Path) -> io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |since| since.subsec_nanos());
            let path = objects.join(format!(
                "tmp_objdir-ocean-{}{now}{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
    }
}

impl Drop for PrivateObjects {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.0) {
            eprintln!("could not remove a background Git fetch's object directory: {error}");
        }
    }
}

/// Git for Windows starts hooks with its own shell, which reads forward slashes.
fn shell_quoted(path: &Path) -> String {
    let mut text = path.to_string_lossy().into_owned();
    if cfg!(windows) {
        text = text.replace('\\', "/");
    }
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// The hook adopts the download once Git has locked the refs and before it
/// moves them.
fn write_hook(private: &Path, objects: &Path) -> io::Result<PathBuf> {
    let hooks = private.join("hooks");
    fs::create_dir(&hooks)?;
    let target = shell_quoted(objects);
    let script = [
        "#!/bin/sh".to_string(),
        "test \"$1\" = prepared || exit 0".to_string(),
        "read -r _ || exit 0".to_string(),
        "cat >/dev/null".to_string(),
        format!(": > {} || exit 1", shell_quoted(&hooks.join("refs-moved"))),
        format!("cd {} || exit 1", shell_quoted(private)),
        "for f in pack/pack-*.pack pack/pack-*.rev pack/pack-*.promisor [0-9a-f][0-9a-f]/* pack/pack-*.idx; do".to_string(),
        "  test -f \"$f\" || continue".to_string(),
        format!("  test -e {target}/\"$f\" && continue"),
        format!("  t={target}/\"${{f%/*}}/tmp_ocean_${{f##*/}}\""),
        format!("  mkdir -p {target}/\"${{f%/*}}\" || exit 1"),
        format!(
            "  ln \"$f\" {target}/\"$f\" 2>/dev/null || {{ cp \"$f\" \"$t\" && mv \"$t\" {target}/\"$f\"; }} || exit 1"
        ),
        "done".to_string(),
        String::new(),
    ]
    .join("\n");
    let hook = hooks.join("reference-transaction");
    fs::write(&hook, script)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755))?;
    }
    Ok(hooks)
}

/// Git skips a hook it may not execute and moves the refs all the same, so the
/// hook has to be seen to start first. Windows has no such permission.
fn hook_starts(hooks: &Path, private: &Path) -> bool {
    if cfg!(windows) {
        return true;
    }
    std::process::Command::new(hooks.join("reference-transaction"))
        .current_dir(private)
        .env_clear()
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// One fetch of `remote`, and the SSH settings it used.
fn isolated_fetch(cwd: &str, common: &str, remote: &str, at_least_28: bool) -> Option<Env> {
    let objects = Path::new(common).join("objects");
    let private = PrivateObjects::make(&objects).ok()?;
    let ssh = ssh_env(cwd, common)?;
    let mut base = quiet_env();
    base.extend(ssh.clone());
    let objects_text = objects.to_string_lossy().into_owned();
    // Only this file starts a chain of alternates, which Git resolves again.
    let counted = if objects
        .join("info")
        .join("alternates")
        .try_exists()
        .unwrap_or(true)
    {
        let mut args = NO_HOOKS.to_vec();
        args.extend(["--git-dir", common, "count-objects", "-v"]);
        let counted = succeeded(run(
            "GitVcsDriver.fetchRemoteForStatus.alternates",
            cwd,
            &args,
            &Vec::new(),
            Duration::from_secs(30),
        ))?;
        String::from_utf8_lossy(&counted.stdout).into_owned()
    } else {
        String::new()
    };
    let env = |writable: &Path| {
        let mut env = base.clone();
        env.extend(object_env(
            &writable.to_string_lossy(),
            &objects_text,
            &counted,
        ));
        env
    };
    // FETCH_HEAD is written without a lock, so a user's `git pull` must not meet it.
    let fetch = |first: &[&str], mode: &str, writable: &Path, operation: &str| {
        let mut args = NO_HOOKS.to_vec();
        args.extend(first);
        args.extend([
            "--git-dir",
            common,
            "fetch",
            mode,
            "--no-tags",
            "--no-write-fetch-head",
            "--",
            remote,
        ]);
        succeeded(run(operation, cwd, &args, &env(writable), FETCH_TIMEOUT))
    };
    let hooks = at_least_28
        .then(|| write_hook(&private.0, &objects).ok())
        .flatten()
        .filter(|hooks| hook_starts(hooks, &private.0));
    if let Some(hooks) = hooks {
        let setting = format!("core.hooksPath={}", hooks.to_string_lossy());
        let fetched = fetch(
            &["-c", &setting],
            "--quiet",
            &private.0,
            "GitVcsDriver.fetchRemoteForStatus",
        );
        // Keeps what a failed fetch finished downloading.
        if let Err(error) = adopt(&private.0, &objects) {
            eprintln!("could not adopt a background Git fetch's objects: {error}");
        }
        fetched?;
        return Some(ssh);
    }
    let listed = fetch(
        &[],
        "--dry-run",
        &private.0,
        "GitVcsDriver.fetchRemoteForStatus.download",
    )?;
    adopt(&private.0, &objects).ok()?;
    // A dry run names each ref it would move and is silent when none would.
    if String::from_utf8_lossy(&listed.stderr).trim().is_empty() {
        return Some(ssh);
    }
    // This fetch may only move refs to objects already here: with `pack` a
    // file, a transfer fails and moves nothing.
    let sealed = private.0.join("sealed");
    fs::create_dir(&sealed).ok()?;
    fs::write(sealed.join("pack"), "").ok()?;
    fetch(
        &["-c", "fetch.unpackLimit=1"],
        "--quiet",
        &sealed,
        "GitVcsDriver.fetchRemoteForStatus",
    )?;
    Some(ssh)
}

static HEADS_ASKED: LazyLock<Mutex<HashMap<String, Instant>>> = LazyLock::new(Default::default);
static REPACK_AFTER: LazyLock<Mutex<HashMap<String, Instant>>> = LazyLock::new(Default::default);
static REPACKING: Mutex<()> = Mutex::new(());

fn held<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Fetch never moves an existing `<remote>/HEAD`, so a remote that changed its
/// default branch keeps the old one here until it is asked.
fn follow_remote_head(cwd: &str, common: &str, remote: &str, ssh: &Env) {
    const OPERATION: &str = "GitVcsDriver.refreshRemoteHead";
    {
        let mut asked = held(&HEADS_ASKED);
        let key = format!("{common}\0{remote}");
        if asked
            .get(&key)
            .is_some_and(|at| at.elapsed() < REMOTE_HEAD_INTERVAL)
        {
            return;
        }
        asked.insert(key, Instant::now());
    }
    let text = |output: &GitOutput| String::from_utf8_lossy(&output.stdout).into_owned();
    let plain = Vec::new();
    let git = |args: &[&str], env: &Env| {
        let mut all = vec!["--git-dir", common];
        all.extend(args);
        run(OPERATION, cwd, &all, env, REFRESH_TIMEOUT)
    };
    let key = format!("remote.{remote}.followRemoteHEAD");
    // Git's own opt-outs from moving `<remote>/HEAD` on fetch.
    let follow = git(&["config", "--get", &key], &plain)
        .map(|output| text(&output).trim().to_string())
        .unwrap_or_default();
    if follow == "never" || follow == "warn" || follow.starts_with("warn-if-not-") {
        return;
    }
    let head = format!("refs/remotes/{remote}/HEAD");
    let prefix = format!("refs/remotes/{remote}/");
    let current = || {
        let mut all = vec!["--git-dir", common];
        all.extend([
            "rev-parse",
            "--verify",
            "--quiet",
            "--symbolic-full-name",
            &head,
        ]);
        succeeded(run(
            "GitVcsDriver.resolveDefaultBranchName",
            cwd,
            &all,
            &plain,
            Duration::from_secs(30),
        ))
        .and_then(|output| {
            text(&output)
                .trim()
                .strip_prefix(&prefix)
                .map(str::to_string)
        })
        .filter(|name| !name.is_empty())
    };
    let before = current();
    let mut remote_env = quiet_env();
    remote_env.extend(ssh.clone());
    let Some(answer) = succeeded(git(
        &["ls-remote", "--symref", "--", remote, "HEAD"],
        &remote_env,
    )) else {
        return;
    };
    let answer = text(&answer);
    let named = answer.lines().find_map(|line| {
        line.strip_prefix("ref: refs/heads/")?
            .strip_suffix("\tHEAD")
    });
    if named == before.as_deref() {
        return;
    }
    match named {
        // Fails without writing when the new default has not been fetched.
        Some(branch) => {
            let _ = git(&["remote", "set-head", "--", remote, branch], &plain);
        }
        // Without a symref, `set-head --auto` guesses from object ids.
        None => {
            let Some(id) = answer
                .lines()
                .find_map(|line| line.strip_suffix("\tHEAD"))
                .filter(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
            else {
                return;
            };
            if before.is_some()
                && succeeded(git(&["rev-parse", "--verify", "--quiet", &head], &plain))
                    .is_some_and(|output| text(&output).trim() == id)
            {
                return;
            }
            let _ = git(&["remote", "set-head", "--auto", "--", remote], &remote_env);
        }
    }
}

fn counted(text: &str, name: &str) -> usize {
    text.lines()
        .find_map(|line| line.strip_prefix(name)?.strip_prefix(": "))
        .and_then(|value| value.parse().ok())
        .unwrap_or(0)
}

/// A multi-pack index restores one lookup over a partial clone's many packs
/// without touching a pack.
fn index_packs(cwd: &str, common: &str, config: &str) -> Option<()> {
    let off = config
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix("core.multipackindex "));
    if off == Some("false") {
        return Some(());
    }
    let folder = Path::new(common).join("objects").join("pack");
    let names: Vec<String> = fs::read_dir(&folder)
        .ok()?
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    let packs = names
        .iter()
        .filter(|name| name.starts_with("pack-") && name.ends_with(".pack"))
        .count();
    if packs <= PACK_LIMIT
        || names
            .iter()
            .any(|name| name.starts_with("multi-pack-index-") && name.ends_with(".bitmap"))
    {
        return Some(());
    }
    // "MIDX", four one-byte fields, then the big-endian count of packs.
    let indexed = fs::File::open(folder.join("multi-pack-index"))
        .and_then(|mut file| {
            let mut header = [0u8; 12];
            io::Read::read_exact(&mut file, &mut header)?;
            Ok(header)
        })
        .ok()
        .filter(|header| &header[..4] == b"MIDX")
        .map_or(0, |header| {
            u32::from_be_bytes([header[8], header[9], header[10], header[11]]) as usize
        });
    if packs.saturating_sub(indexed) <= PACK_LIMIT
        || folder
            .join("multi-pack-index.d")
            .join("multi-pack-index-chain")
            .exists()
    {
        return Some(());
    }
    // A running repack names its packs ".tmp-*" and renames or deletes them when
    // it ends. Git would index them too, then report objects the index places
    // in them as missing.
    let indexes: String = names
        .iter()
        .filter(|name| name.ends_with(".idx") && !name.starts_with(".tmp-"))
        .map(|name| format!("{name}\n"))
        .collect();
    let options = RunGitOptions {
        timeout: Some(REPACK_TIMEOUT),
        ..RunGitOptions::new(Runner::Driver, true)
    };
    succeeded(run_git_with_options(
        "GitVcsDriver.indexFetchedPacks",
        Path::new(cwd),
        [
            "--git-dir",
            common,
            "multi-pack-index",
            "write",
            "--stdin-packs",
        ],
        &[],
        Some(indexes.as_bytes()),
        options,
    ))
    .map(|_| ())
}

/// Nothing else packs what background fetches add, since this server's Git
/// never starts maintenance. Old Git corrupted repositories doing this.
fn repack(common: &str, at_least: &dyn Fn(u32) -> bool) -> Option<()> {
    let cwd = if win_path::basename(common) == ".git" {
        win_path::dirname(common)
    } else {
        common.to_string()
    };
    if !at_least(41) {
        return Some(());
    }
    let plain = Vec::new();
    if !at_least(53) {
        let read = run(
            "GitVcsDriver.repackFetchedObjects.config",
            &cwd,
            &[
                "--git-dir",
                common,
                "config",
                "--type=bool-or-str",
                "--get-regexp",
                "^(extensions\\.partialclone|remote\\..+\\.(promisor|partialclonefilter)|core\\.multipackindex)$",
            ],
            &plain,
            Duration::from_secs(30),
        )
        .ok()?;
        let config = String::from_utf8_lossy(&read.stdout).into_owned();
        let partial = config.lines().any(|line| {
            let Some((key, value)) = line.split_once(' ') else {
                return false;
            };
            (key == "extensions.partialclone" && !value.is_empty())
                || (key.starts_with("remote.")
                    && (key.ends_with(".partialclonefilter")
                        || (key.ends_with(".promisor") && value == "true")))
        });
        if partial {
            return index_packs(&cwd, common, &config);
        }
    }
    let counts = succeeded(run(
        "GitVcsDriver.repackFetchedObjects.count",
        &cwd,
        &["--git-dir", common, "count-objects", "-v"],
        &plain,
        Duration::from_secs(30),
    ))?;
    let counts = String::from_utf8_lossy(&counts.stdout).into_owned();
    if counted(&counts, "packs") <= PACK_LIMIT && counted(&counts, "count") <= LOOSE_LIMIT {
        return Some(());
    }
    succeeded(run(
        "GitVcsDriver.repackFetchedObjects",
        &cwd,
        &[
            "--git-dir",
            common,
            "repack",
            "-d",
            "-l",
            "-q",
            "--geometric=2",
        ],
        &plain,
        REPACK_TIMEOUT,
    ))
    .map(|_| ())
}

/// Packs a repository's fetched objects, at most hourly and apart from the
/// status that asked. A failure would recur on every poll, so it waits a day.
pub(crate) fn schedule_repack(common: &str, at_least: fn(&str, u32) -> bool) {
    {
        let mut after = held(&REPACK_AFTER);
        if after.get(common).is_some_and(|at| Instant::now() < *at) {
            return;
        }
        after.insert(common.to_string(), Instant::now() + REPACK_INTERVAL);
    }
    let common = common.to_string();
    thread::spawn(move || {
        let _one = held(&REPACKING);
        if repack(&common, &|minor| at_least(&common, minor)).is_none() {
            eprintln!("could not repack a background Git fetch's objects");
            held(&REPACK_AFTER).insert(common, Instant::now() + REPACK_FAILURE_COOLDOWN);
        }
    });
}

/// Fetches, then follows the remote's default branch. False when the fetch
/// failed.
pub(crate) fn refresh(cwd: &str, common: &str, remote: &str, at_least_28: bool) -> bool {
    match isolated_fetch(cwd, common, remote, at_least_28) {
        Some(ssh) => {
            follow_remote_head(cwd, common, remote, &ssh);
            true
        }
        None => false,
    }
}
