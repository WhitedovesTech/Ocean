//! Making and removing linked worktrees as Node does
//! (`apps/server/src/vcs/GitVcsDriverCore.ts`, `vcs/worktreeRemoval.ts` and
//! `vcs/worktreeContentsWorker.ts`). Removing deletes files, so every check
//! Node makes first is made here, and nothing is followed out of the folder.

use std::{
    collections::HashMap,
    ffi::OsStr,
    fs, io,
    path::Path,
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use sha2::{Digest, Sha256};

use crate::refs::{Failed, GitFailure, classify_failure, reason_detail};
use crate::runner::{GitOutput, RunGitOptions, Runner, run_git_with_options};
use crate::status::{find_primary_remote_name, list_remote_names, remote_branch_exists};
use crate::win_path;

const CREATE: &str = "GitVcsDriver.createWorktree";
const REMOVE: &str = "GitVcsDriver.removeWorktree";
const USUAL_TIMEOUT: Duration = Duration::from_secs(30);
const REFRESH_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const REMOVE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const INDEX_LIST_MAX_BYTES: usize = 64 * 1024 * 1024;
const BIG: usize = 64 * 1024 * 1024;

/// The fields of a project's `ocean.json` that decide how a worktree is made.
#[derive(Debug, Clone, Default)]
pub struct ProjectFile {
    pub sparse_patterns_path: Option<String>,
    pub submodules: Option<String>,
}

/// What a caller following a creation is told.
pub trait Progress: Sync {
    fn branch_created(&self) {}
    fn claimed(&self, _path: &str) {}
    fn checkout_percent(&self, _percent: u32) {}
    fn submodules_started(&self) {}
    /// `from_project_file` is false when a setting turned them off.
    fn submodules_disabled(&self, _from_project_file: bool) {}
    fn submodule_line(&self, _line: &str) {}
    fn submodules_finished(&self, _error: Option<&str>) {}
    /// Set to stop before the next step and undo what was made.
    fn cancelled(&self) -> bool {
        false
    }
}

pub struct Silent;
impl Progress for Silent {}

pub struct CreateWorktree<'a> {
    pub cwd: &'a str,
    pub ref_name: &'a str,
    pub new_ref_name: Option<&'a str>,
    pub base_ref_name: Option<&'a str>,
    pub path: Option<&'a str>,
    /// The `worktreesDirectory` setting, empty for the usual folder.
    pub worktrees_directory: &'a str,
    pub default_worktrees_directory: &'a str,
    /// The `worktreeSubmodules` setting, if one is chosen.
    pub submodules: Option<&'a str>,
    /// Reads an `ocean.json`; `None` when it does not parse.
    pub project_file: &'a dyn Fn(&str) -> Option<ProjectFile>,
}

#[derive(Debug, Clone)]
pub struct Created {
    pub path: String,
    pub ref_name: String,
}

#[derive(Clone, Copy)]
struct Options<'a> {
    timeout: Option<Duration>,
    max_bytes: usize,
    /// English diagnostics, for failures read by their text.
    english: bool,
    env: &'a [(&'a str, &'a OsStr)],
    stdin: Option<&'a [u8]>,
    on_line: Option<&'a (dyn Fn(&str) + Sync)>,
}

const PLAIN: Options<'static> = Options {
    timeout: Some(USUAL_TIMEOUT),
    max_bytes: 1_000_000,
    english: false,
    env: &[],
    stdin: None,
    on_line: None,
};
const ENGLISH: Options<'static> = Options {
    english: true,
    ..PLAIN
};

struct Ran {
    output: GitOutput,
    operation: &'static str,
    cwd: String,
    arguments: usize,
}

impl Ran {
    fn ok(&self) -> bool {
        self.output.code == 0
    }

    fn text(&self) -> String {
        self.output.stdout_lossy()
    }

    fn stderr(&self) -> String {
        self.output.stderr_lossy()
    }

    fn failure(&self, detail: Option<&str>) -> Failed {
        let stderr = self.stderr();
        let reason = classify_failure(&stderr);
        Box::new(GitFailure {
            operation: self.operation.to_string(),
            command: "git".to_string(),
            cwd: self.cwd.clone(),
            argument_count: Some(self.arguments),
            exit_code: Some(self.output.code),
            stdout_length: Some(self.text().encode_utf16().count()),
            stderr_length: Some(stderr.encode_utf16().count()),
            reason,
            detail: detail.map_or_else(|| reason_detail(reason).to_string(), str::to_string),
        })
    }
}

fn run(
    operation: &'static str,
    cwd: &str,
    args: &[&str],
    options: Options<'_>,
) -> Result<Ran, Failed> {
    let mut env: Vec<(&str, &OsStr)> = options.env.to_vec();
    if options.english {
        env.push(("LANGUAGE", "C".as_ref()));
    }
    let run = RunGitOptions {
        timeout: options.timeout,
        max_output_bytes: options.max_bytes,
        on_line: options.on_line,
        ..RunGitOptions::new(Runner::Driver, true)
    };
    let output = run_git_with_options(operation, Path::new(cwd), args, &env, options.stdin, run)
        .map_err(|error| crate::refs::driver_failure(operation, cwd, args.len(), &error))?;
    Ok(Ran {
        output,
        operation,
        cwd: cwd.to_string(),
        arguments: args.len(),
    })
}

fn checked(
    operation: &'static str,
    cwd: &str,
    args: &[&str],
    options: Options<'_>,
    detail: Option<&str>,
) -> Result<Ran, Failed> {
    let ran = run(operation, cwd, args, options)?;
    if ran.ok() {
        Ok(ran)
    } else {
        Err(ran.failure(detail))
    }
}

fn plain(operation: &str, command: &str, cwd: &str, detail: impl Into<String>) -> Failed {
    GitFailure::plain(operation, command, cwd, detail)
}

/// Held while a repository's shared configuration is written.
static CONFIG: Mutex<()> = Mutex::new(());
/// Two creations for one branch would pick the same folder.
static CREATING: LazyLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> = LazyLock::new(Default::default);

fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A write to `.git/config`, tried again while another Git holds its lock.
fn config_write(
    operation: &'static str,
    cwd: &str,
    args: &[&str],
    detail: Option<&str>,
) -> Result<(), Failed> {
    let _held = locked(&CONFIG);
    for attempt in 0.. {
        let ran = run(operation, cwd, args, ENGLISH)?;
        if ran.ok() {
            return Ok(());
        }
        if attempt == 10 || classify_failure(&ran.stderr()) != Some("config_locked") {
            return Err(ran.failure(detail));
        }
        thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

fn trimmed(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_ascii_whitespace())
}

fn common_dir(cwd: &str) -> Result<Option<String>, Failed> {
    const OPERATION: &str = "GitVcsDriver.resolveRepositoryPaths.commonDir";
    let ran = run(OPERATION, cwd, &["rev-parse", "--git-common-dir"], ENGLISH)?;
    if !ran.ok() {
        let stderr = ran.stderr().to_lowercase();
        if stderr.contains("not a git repository")
            || stderr.contains("gitfile does not point to a valid repository")
        {
            return Ok(None);
        }
        return Err(ran.failure(Some("Failed to resolve the Git common directory.")));
    }
    let text = ran.text();
    Ok(Some(physical_from(
        cwd,
        text.strip_suffix('\n').unwrap_or(&text),
    )))
}

/// Git reports relative paths from the physical folder.
fn physical_from(cwd: &str, output: &str) -> String {
    let physical = win_path::real_path(cwd).unwrap_or_else(|| cwd.to_string());
    let resolved = if win_path::is_absolute(output) {
        win_path::normalize(output)
    } else {
        win_path::resolve(&physical, output)
    };
    win_path::real_path(&resolved).unwrap_or(resolved)
}

fn branch_exists(cwd: &str, name: &str) -> Result<bool, Failed> {
    let full = format!("refs/heads/{name}");
    Ok(run(
        "GitVcsDriver.branchExists",
        cwd,
        &["show-ref", "--verify", "--quiet", &full],
        PLAIN,
    )?
    .ok())
}

/// Git refuses, or resolves to nothing, a name a branch and a tag share.
fn qualified(cwd: &str, name: &str) -> Result<String, Failed> {
    Ok(if !name.starts_with("refs/") && branch_exists(cwd, name)? {
        format!("refs/heads/{name}")
    } else {
        name.to_string()
    })
}

fn config_value(cwd: &str, key: &str) -> Result<Option<String>, Failed> {
    let ran = run(
        "GitVcsDriver.readConfigValue",
        cwd,
        &["config", "--get", key],
        PLAIN,
    )?;
    let text = ran.text();
    let value = trimmed(&text);
    Ok((!value.is_empty()).then(|| value.to_string()))
}

fn create_branch(cwd: &str, branch: &str, start: &str) -> Result<(), Failed> {
    const OPERATION: &str = "GitVcsDriver.createWorktree.createBranch";
    // `git branch` does not read a lone - as the previous checkout.
    let start = if start == "-" {
        "@{-1}".to_string()
    } else {
        qualified(cwd, start)?
    };
    checked(
        OPERATION,
        cwd,
        &["branch", "--no-track", "--", branch, &start],
        ENGLISH,
        Some("git branch failed"),
    )?;
    let full = run(
        "GitVcsDriver.createWorktree.createBranch.resolveStartPoint",
        cwd,
        &["rev-parse", "--symbolic-full-name", &start],
        PLAIN,
    )?;
    let full = if full.ok() {
        trimmed(&full.text()).to_string()
    } else {
        String::new()
    };
    if full.starts_with("refs/remotes/") {
        let upstream = format!("--set-upstream-to={full}");
        // The branch is kept without tracking when this cannot be recorded.
        let _ = config_write(
            "GitVcsDriver.createWorktree.createBranch.track",
            cwd,
            &["branch", &upstream, "--", branch],
            None,
        );
    }
    Ok(())
}

struct Base {
    base_ref: String,
    branch_name: String,
}

fn branch_base(cwd: &str, name: &str) -> Result<Option<Base>, Failed> {
    let qualified = qualified(cwd, name)?;
    let ran = run(
        "GitVcsDriver.resolveBranchName.resolveRef",
        cwd,
        &[
            "rev-parse",
            "--symbolic-full-name",
            "--verify",
            "--end-of-options",
            &qualified,
        ],
        ENGLISH,
    )?;
    if !ran.ok() {
        let stderr = ran.stderr().to_lowercase();
        if stderr.contains("not a git repository")
            || name == "HEAD"
            || name == "@"
            || name.starts_with("refs/")
        {
            return Ok(None);
        }
        let Some(remote) = find_primary_remote_name(cwd).unwrap_or(None) else {
            return Ok(None);
        };
        return Ok(remote_branch_exists(cwd, &remote, name)?.then(|| Base {
            base_ref: format!("refs/remotes/{remote}/{name}"),
            branch_name: name.to_string(),
        }));
    }
    let full = trimmed(&ran.text()).to_string();
    if let Some(branch) = full.strip_prefix("refs/heads/") {
        let branch_name = branch.to_string();
        return Ok(Some(Base {
            base_ref: full,
            branch_name,
        }));
    }
    let Some(remote_ref) = full.strip_prefix("refs/remotes/") else {
        return Ok(None);
    };
    let mut remotes = list_remote_names(cwd, &[])?;
    remotes.sort_by_key(|name| std::cmp::Reverse(name.len()));
    let branch = remotes.iter().find_map(|remote| {
        remote_ref
            .strip_prefix(remote.as_str())?
            .strip_prefix('/')
            .filter(|branch| !branch.is_empty())
    });
    Ok(branch.map(|branch| Base {
        base_ref: full.clone(),
        branch_name: branch.to_string(),
    }))
}

/// `resolveWorktreesDirectory`: `None` for a root or a folder that is not
/// absolute on this computer.
pub fn resolve_worktrees_directory(setting: &str, default: &str) -> Option<String> {
    if setting.is_empty() {
        return Some(default.to_string());
    }
    let home =
        std::env::var(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).unwrap_or_default();
    let expanded = if setting == "~" {
        home.clone()
    } else if let Some(rest) = setting
        .strip_prefix("~/")
        .or_else(|| setting.strip_prefix("~\\"))
    {
        win_path::resolve(&home, rest)
    } else {
        setting.to_string()
    };
    if !win_path::is_absolute(&expanded) {
        return None;
    }
    let resolved = win_path::resolve(&expanded, "");
    (win_path::dirname(&resolved) != resolved).then_some(resolved)
}

fn refuse_option_like(cwd: &str, name: Option<&str>) -> Result<(), Failed> {
    match name {
        Some(name) if name != "-" && name.starts_with('-') => Err(plain(
            CREATE,
            "git",
            cwd,
            "Ref names cannot start with '-'.",
        )),
        _ => Ok(()),
    }
}

fn worktree_root(cwd: &str) -> Option<String> {
    crate::refs::checkout_root(cwd)
}

fn sparse_patterns(input: &CreateWorktree<'_>) -> Result<Option<Vec<u8>>, Failed> {
    let cwd = input.cwd;
    // `git show` does not read a lone - as the previous checkout either.
    let reference = if input.ref_name == "-" {
        "@{-1}"
    } else {
        input.ref_name
    };
    let spec = format!("{reference}:ocean.json");
    let ran = run(
        "GitVcsDriver.createWorktree.readProjectFile",
        cwd,
        &["show", &spec],
        PLAIN,
    )?;
    if !ran.ok() {
        return Ok(None);
    }
    let Some(named) = (input.project_file)(&ran.text()).and_then(|file| file.sparse_patterns_path)
    else {
        return Ok(None);
    };
    let mut relative = named.as_str();
    while let Some(rest) = relative.strip_prefix("./") {
        relative = rest;
    }
    if !relative.split('/').any(|part| part == "..") {
        let spec = format!("{reference}:{relative}");
        let patterns = run(
            "GitVcsDriver.createWorktree.readSparsePatterns",
            cwd,
            &["cat-file", "blob", &spec],
            PLAIN,
        )?;
        if patterns.ok() {
            return Ok(Some(patterns.output.stdout));
        }
    }
    Err(plain(
        CREATE,
        "git worktree add",
        cwd,
        format!(
            "ocean.json names the sparse-checkout pattern file \"{named}\", which is not a file in {}.",
            input.ref_name
        ),
    ))
}

/// The lock reason only needs to be unlike any other creation's.
fn creation_reason() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    let count = NEXT.fetch_add(1, Ordering::Relaxed);
    let digest = Sha256::digest(format!("{now}-{}-{count}", std::process::id()).as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!(
        "ocean-create-{}-{}-4{}-a{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[13..16],
        &hex[17..20],
        &hex[20..32]
    )
}

fn folder_for(input: &CreateWorktree<'_>, common: &str, branch: &str) -> Result<String, Failed> {
    if let Some(path) = input.path {
        return Ok(path.to_string());
    }
    let repository = win_path::basename(&win_path::resolve(input.cwd, ""));
    let Some(parent) =
        resolve_worktrees_directory(input.worktrees_directory, input.default_worktrees_directory)
    else {
        return Err(plain(
            CREATE,
            "git worktree add",
            input.cwd,
            format!(
                "The worktree location \"{}\" must be an absolute folder on this machine, not a drive root. Change it in Settings \u{2192} Worktrees.",
                input.worktrees_directory
            ),
        ));
    };
    let digest = Sha256::digest(format!("{common}\0{branch}").as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    // UTF-8 bytes bound UTF-16 length too, leaving room for files on Windows.
    let mut prefix = String::new();
    for character in branch.replace('/', "-").chars() {
        if prefix.len() + character.len_utf8() > 23 {
            break;
        }
        prefix.push(character);
    }
    Ok(win_path::resolve(
        &win_path::resolve(&parent, &repository),
        &format!("{prefix}-{}", &hex[..16]),
    ))
}

/// Unlocks, and with `remove` deletes, the registration this creation made.
fn release_registration(cwd: &str, common: &str, reason: &str, remove: bool) -> Result<(), Failed> {
    let registrations = Path::new(common).join("worktrees");
    let entries = match fs::read_dir(&registrations) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(plain(CREATE, "git", cwd, error.to_string())),
    };
    for entry in entries.flatten() {
        let admin = entry.path();
        let text = fs::read_to_string(admin.join("locked")).unwrap_or_default();
        if text.strip_suffix('\n').map_or(text.as_str(), |text| {
            text.strip_suffix('\r').unwrap_or(text)
        }) != reason
        {
            continue;
        }
        let gitdir = fs::read_to_string(admin.join("gitdir"))
            .map_err(|error| plain(CREATE, "git", cwd, error.to_string()))?;
        let registered = win_path::dirname(&win_path::resolve(
            &admin.to_string_lossy(),
            gitdir.trim_end_matches(['\r', '\n']),
        ));
        checked(
            "GitVcsDriver.createWorktree.unlock",
            cwd,
            &["worktree", "unlock", "--", &registered],
            PLAIN,
            None,
        )?;
        if remove {
            remove_worktree(cwd, &registered, true, false)?;
        }
    }
    Ok(())
}

fn checkout_percent(line: &str) -> Option<u32> {
    // `Updating files:  42% (420/1000)`
    let rest = line.strip_prefix("Updating files:")?.trim_start();
    let (percent, rest) = rest.split_once('%')?;
    let (done, rest) = rest.trim_start().strip_prefix('(')?.split_once('/')?;
    let total = rest.split(')').next()?;
    done.parse::<u64>().ok()?;
    total.parse::<u64>().ok()?;
    percent.parse::<u32>().ok().map(|percent| percent.min(100))
}

pub fn create_worktree(
    input: &CreateWorktree<'_>,
    progress: Option<&dyn Progress>,
) -> Result<Created, Failed> {
    let cwd = input.cwd;
    refuse_option_like(cwd, Some(input.ref_name))?;
    refuse_option_like(cwd, input.new_ref_name)?;
    // Git reports the prefix from its physical folder.
    let prefix = checked(
        "GitVcsDriver.createWorktree.checkRoot",
        cwd,
        &["rev-parse", "--show-prefix"],
        PLAIN,
        None,
    )?;
    // A tracked subfolder is a package of the repository; an untracked one only sits inside it.
    if !trimmed(&prefix.text()).is_empty()
        && !run(
            "GitVcsDriver.createWorktree.checkTracked",
            cwd,
            &["rev-parse", "--verify", "--quiet", "HEAD:./"],
            PLAIN,
        )?
        .ok()
    {
        let root = worktree_root(cwd);
        return Err(plain(
            CREATE,
            "git worktree add",
            cwd,
            format!(
                "Cannot create a worktree from \"{cwd}\" because it is not tracked by the Git repository at \"{}\" that contains it. Add the repository root as a project to create a worktree of that repository, or run git init in the project folder to give it its own repository.",
                root.as_deref().unwrap_or("an ancestor folder")
            ),
        ));
    }
    let branch = input.new_ref_name.unwrap_or(input.ref_name);
    let common = common_dir(cwd)?.unwrap_or_else(|| "null".to_string());
    let raw_path = folder_for(input, &common, branch)?;
    // Read before the branch exists, so a missing pattern file leaves nothing behind.
    let patterns = sparse_patterns(input)?;
    let lock_reason = match input.new_ref_name {
        Some(_) => {
            let help = run(
                "GitVcsDriver.createWorktree.capabilities",
                cwd,
                &["worktree", "add", "-h"],
                PLAIN,
            )?;
            format!("{}\n{}", help.text(), help.stderr())
                .contains("--reason")
                .then(creation_reason)
        }
        None => None,
    };
    let checkout_ref = input.new_ref_name.unwrap_or(input.ref_name);
    // Git reads no more workers than this computer has for 0, so 0 is the default.
    let workers = config_value(cwd, "checkout.workers")?.unwrap_or_else(|| "0".to_string());
    let base = match (input.new_ref_name, input.base_ref_name) {
        (Some(_), Some(base)) => branch_base(cwd, base)?,
        _ => None,
    };

    let gate = locked(&CREATING)
        .entry(format!("{common}\0{branch}"))
        .or_default()
        .clone();
    let held = locked(&gate);
    let mut created_branch = false;
    let mut claimed = false;
    let made = (|| {
        if let Some(new) = input.new_ref_name {
            create_branch(cwd, new, input.ref_name)?;
            created_branch = true;
            if let Some(progress) = progress {
                progress.branch_created();
            }
        }
        let mut worktree = win_path::resolve(cwd, &raw_path);
        if input.path.is_none() {
            // The name is stable per branch, so an earlier worktree's folder must not block it.
            let base = worktree.clone();
            let mut suffix = 2;
            while Path::new(&worktree).exists() {
                worktree = format!("{base}-{suffix}");
                suffix += 1;
            }
        }
        let cancelled = |progress: Option<&dyn Progress>| {
            progress
                .is_some_and(Progress::cancelled)
                .then(|| plain(CREATE, "git worktree add", cwd, "Cancelled."))
        };
        if let Some(error) = cancelled(progress) {
            return Err(error);
        }
        let workers_setting = format!("checkout.workers={workers}");
        let mut args = vec!["-c", workers_setting.as_str(), "worktree", "add"];
        if patterns.is_some() {
            args.push("--no-checkout");
        }
        if let Some(reason) = &lock_reason {
            args.extend(["--lock", "--reason", reason.as_str()]);
        }
        args.extend(["--", worktree.as_str(), checkout_ref]);
        let on_line = |line: &str| {
            if let (Some(progress), Some(percent)) = (progress, checkout_percent(line)) {
                progress.checkout_percent(percent);
            }
        };
        // Git prints checkout progress to a pipe only once the delay is zero.
        let delay: [(&str, &OsStr); 1] = [("GIT_PROGRESS_DELAY", "0".as_ref())];
        let checkout = Options {
            timeout: None,
            max_bytes: BIG,
            english: true,
            env: if progress.is_some() { &delay } else { &[] },
            stdin: None,
            on_line: progress
                .is_some()
                .then_some(&on_line as &(dyn Fn(&str) + Sync)),
        };
        let add = |detail| {
            let options = if patterns.is_none() {
                checkout
            } else {
                Options {
                    env: &[],
                    on_line: None,
                    ..checkout
                }
            };
            let ran = run(CREATE, cwd, &args, options)?;
            if !ran.ok() && stopped_at_unfinished(&format!("{}{}", ran.text(), ran.stderr())) {
                thread::sleep(Duration::from_millis(50));
                return checked(CREATE, cwd, &args, options, detail).map(|_| ());
            }
            if ran.ok() {
                Ok(())
            } else {
                Err(ran.failure(detail))
            }
        };
        add(Some("git worktree add failed"))?;
        if let Some(patterns) = &patterns {
            let sparse = (|| {
                let _config = locked(&CONFIG);
                checked(
                    "GitVcsDriver.createWorktree.sparseCheckout",
                    &worktree,
                    &["sparse-checkout", "set", "--no-cone", "--stdin"],
                    Options {
                        stdin: Some(patterns),
                        ..PLAIN
                    },
                    None,
                )?;
                drop(_config);
                checked(
                    "GitVcsDriver.createWorktree.checkout",
                    &worktree,
                    &["-c", &workers_setting, "checkout"],
                    checkout,
                    Some("git checkout failed"),
                )
                .map(|_| ())
            })();
            if let Err(error) = sparse {
                // A worktree without its files is no use.
                match &lock_reason {
                    Some(reason) => {
                        let _ = release_registration(cwd, &common, reason, true);
                    }
                    None => {
                        let _ = remove_worktree(cwd, &worktree, true, false);
                    }
                }
                return Err(error);
            }
        }
        if let Some(progress) = progress {
            if progress.cancelled() {
                match &lock_reason {
                    Some(reason) => {
                        let _ = release_registration(cwd, &common, reason, true);
                    }
                    None => {
                        let _ = remove_worktree(cwd, &worktree, true, false);
                    }
                }
                return Err(plain(CREATE, "git worktree add", cwd, "Cancelled."));
            }
            progress.claimed(&worktree);
            claimed = true;
        }
        Ok(worktree)
    })();
    if made.is_err()
        && let Some(new) = input.new_ref_name
        && created_branch
        && !claimed
    {
        // A failed hook keeps its worktree, as Git does; its branch is then in use and stays.
        let _ = delete_branch(cwd, new);
    }
    if let Some(reason) = &lock_reason {
        let _ = release_registration(cwd, &common, reason, false);
    }
    drop(held);
    let worktree = made?;

    update_submodules(&worktree, input.submodules, input.project_file, progress);
    refresh_index(&worktree);

    if let (Some(new), Some(base)) = (input.new_ref_name, &base) {
        let key = format!("branch.{new}.ocean-merge-base");
        let written = config_write(
            "GitVcsDriver.writeConfigValue",
            cwd,
            &["config", &key, &base.branch_name],
            None,
        );
        if written.is_ok() && base.base_ref.starts_with("refs/remotes/") {
            let key = format!("branch.{new}.ocean-merge-base-ref");
            let _ = config_write(
                "GitVcsDriver.writeConfigValue",
                cwd,
                &["config", &key, &base.base_ref],
                None,
            );
        }
    }
    Ok(Created {
        path: worktree,
        ref_name: branch.to_string(),
    })
}

/// `git worktree add` reads another one's half-written files and gives up
/// before it makes anything.
fn stopped_at_unfinished(output: &str) -> bool {
    let line = output
        .strip_suffix('\n')
        .unwrap_or(output)
        .lines()
        .filter(|line| !line.starts_with("Preparing worktree "))
        .collect::<Vec<_>>();
    matches!(line.as_slice(), [line] if line.starts_with("fatal: failed to read ")
        && line.contains("worktrees/")
        && line.contains("/commondir: "))
}

/// Node's `deleteLocalBranch` with force.
pub fn delete_branch(cwd: &str, name: &str) -> Result<(), Failed> {
    let _held = locked(&CONFIG);
    checked(
        "GitVcsDriver.deleteLocalBranch",
        cwd,
        &["branch", "-D", "--", name],
        Options {
            timeout: Some(Duration::from_secs(10)),
            ..PLAIN
        },
        Some("git branch delete failed"),
    )
    .map(|_| ())
}

fn has_submodules(repository: &str) -> Result<bool, Failed> {
    // HEAD, not the working tree: sparse patterns can leave `.gitmodules` out.
    let ran = checked(
        "GitVcsDriver.findSubmodules",
        repository,
        &["ls-tree", "-z", "HEAD", "--", ":/.gitmodules"],
        PLAIN,
        None,
    )?;
    Ok(!ran.output.stdout.is_empty())
}

struct Submodules<'a> {
    worktree: &'a str,
    recursive: bool,
    progress: Option<&'a dyn Progress>,
}

impl Submodules<'_> {
    fn update(&self, paths: &[String], cwd: &str) -> Result<(), Failed> {
        let literal: Vec<String> = paths
            .iter()
            .map(|path| format!(":(literal){path}"))
            .collect();
        let mut args = vec!["submodule", "update", "--init"];
        if self.recursive {
            args.push("--recursive");
        }
        if self.progress.is_some() {
            args.push("--progress");
        }
        if !literal.is_empty() {
            args.extend(["--force", "--checkout", "--"]);
            args.extend(literal.iter().map(String::as_str));
        }
        let on_line = |line: &str| {
            if let Some(progress) = self.progress {
                progress.submodule_line(line);
            }
        };
        checked(
            "GitVcsDriver.createWorktree.updateSubmodules",
            cwd,
            &args,
            Options {
                timeout: None,
                max_bytes: BIG,
                english: self.progress.is_some(),
                on_line: self
                    .progress
                    .is_some()
                    .then_some(&on_line as &(dyn Fn(&str) + Sync)),
                ..PLAIN
            },
            None,
        )
        .map(|_| ())
    }

    /// A clone left without a checkout already has HEAD at its commit, so Git
    /// skips it unless forced.
    fn check_out_unchecked(&self, repository: &str) -> Result<(), Failed> {
        if !has_submodules(repository)? {
            return Ok(());
        }
        let listed = run(
            "GitVcsDriver.createWorktree.listSubmodules",
            repository,
            &[
                "config",
                "-z",
                "--blob",
                "HEAD:.gitmodules",
                "--get-regexp",
                "^submodule\\..*\\.path$",
            ],
            PLAIN,
        )?;
        if listed.output.code != 0 && listed.output.code != 1 {
            return Err(listed.failure(None));
        }
        let text = if listed.ok() {
            listed.text()
        } else {
            String::new()
        };
        let declared: Vec<String> = text
            .split('\0')
            .filter_map(|record| record.split_once('\n'))
            .filter_map(|(_, declared)| {
                let mut segments: Vec<&str> = Vec::new();
                for segment in declared.split('/') {
                    match segment {
                        "" | "." => {}
                        ".." => {
                            segments.pop()?;
                        }
                        other => segments.push(other),
                    }
                }
                (!declared.starts_with('/') && !segments.is_empty()).then(|| segments.join("/"))
            })
            .collect();
        let mut links: Vec<String> = Vec::new();
        if !declared.is_empty() {
            let mut args = vec!["--literal-pathspecs", "ls-tree", "-z", "HEAD", "--"];
            args.extend(declared.iter().map(String::as_str));
            let tree = checked(
                "GitVcsDriver.createWorktree.listGitlinks",
                repository,
                &args,
                PLAIN,
                None,
            )?;
            for entry in tree.text().split('\0') {
                if let Some((meta, path)) = entry.split_once('\t')
                    && meta.starts_with("160000 ")
                    && declared.iter().any(|declared| declared == path)
                {
                    links.push(path.to_string());
                }
            }
        }
        let mut unchecked = Vec::new();
        let mut checked_out = Vec::new();
        for link in links {
            let folder = win_path::resolve(repository, &link);
            if !Path::new(&folder).join(".git").exists() {
                continue;
            }
            let index = checked(
                "GitVcsDriver.createWorktree.findSubmoduleIndex",
                &folder,
                &["rev-parse", "--git-path", "index"],
                PLAIN,
                None,
            )?;
            if Path::new(&win_path::resolve(&folder, trimmed(&index.text()))).exists() {
                checked_out.push(folder);
            } else {
                unchecked.push(link);
            }
        }
        if !unchecked.is_empty() {
            self.update(&unchecked, repository)?;
        }
        if self.recursive {
            for folder in checked_out {
                self.check_out_unchecked(&folder)?;
            }
        }
        Ok(())
    }

    fn run(&self) -> Result<(), Failed> {
        {
            let _held = locked(&CONFIG);
            checked(
                "GitVcsDriver.createWorktree.initSubmodules",
                self.worktree,
                &["submodule", "init"],
                PLAIN,
                None,
            )?;
        }
        self.check_out_unchecked(self.worktree)?;
        self.update(&[], self.worktree)
    }
}

/// `updateWorktreeSubmodules`: a failure leaves them incomplete, not the
/// worktree unmade.
pub fn update_submodules(
    worktree: &str,
    setting: Option<&str>,
    project_file: &dyn Fn(&str) -> Option<ProjectFile>,
    progress: Option<&dyn Progress>,
) {
    let Ok(present) = has_submodules(worktree) else {
        return;
    };
    if !present {
        return;
    }
    let from_setting = setting.is_some();
    let chosen = setting.map(str::to_string).or_else(|| {
        let ran = run(
            "GitVcsDriver.createWorktree.readProjectFile",
            worktree,
            &["show", "HEAD:ocean.json"],
            PLAIN,
        )
        .ok()?;
        ran.ok()
            .then(|| project_file(&ran.text()))
            .flatten()?
            .submodules
    });
    let mode = chosen.as_deref().unwrap_or("recursive");
    if mode == "none" {
        if let Some(progress) = progress {
            progress.submodules_disabled(!from_setting);
        }
        return;
    }
    if let Some(progress) = progress {
        progress.submodules_started();
    }
    let submodules = Submodules {
        worktree,
        recursive: mode == "recursive",
        progress,
    };
    let outcome = submodules.run();
    if outcome.is_err() {
        // Check out those that did clone.
        let _ = submodules.check_out_unchecked(worktree);
    }
    if let Some(progress) = progress {
        progress.submodules_finished(outcome.err().as_ref().map(|error| error.detail.as_str()));
    }
}

fn seconds(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// A checkout stamps most files in the second it writes the index, and Git
/// reads each such file again on every status until the index is newer.
fn refresh_index(worktree: &str) {
    let worktree = worktree.to_string();
    let Ok(found) = checked(
        "GitVcsDriver.createWorktree.indexPath",
        &worktree,
        &["rev-parse", "--git-path", "index"],
        PLAIN,
        None,
    ) else {
        return;
    };
    let index = win_path::resolve(&worktree, trimmed(&found.text()));
    let second = {
        let index = index.clone();
        move || {
            fs::metadata(&index)
                .and_then(|meta| meta.modified())
                .ok()
                .map(seconds)
        }
    };
    let refresh = |worktree: &str, env: &[(&str, &OsStr)]| {
        run(
            "GitVcsDriver.createWorktree.refreshIndex",
            worktree,
            &["update-index", "-q", "--refresh", "--force-write-index"],
            Options {
                timeout: Some(REFRESH_TIMEOUT),
                env,
                ..PLAIN
            },
        )
        .is_ok_and(|ran| ran.ok())
    };
    let checkout = second();
    if !refresh(&worktree, &[]) {
        return;
    }
    let (Some(checkout), Some(refreshed)) = (checkout, second()) else {
        return;
    };
    if refreshed > checkout {
        return;
    }
    // Wait that second out, without holding the index while the agent runs Git.
    let until = UNIX_EPOCH + Duration::from_millis((checkout + 1) * 1000 + 50);
    let delay = until.duration_since(SystemTime::now()).unwrap_or_default();
    if delay >= Duration::from_secs(2) {
        return;
    }
    thread::spawn(move || {
        thread::sleep(delay);
        let copy = format!("{index}.ocean-refresh");
        let lock = format!("{index}.lock");
        let stamp = || {
            fs::metadata(&index)
                .ok()
                .map(|meta| (meta.len(), meta.modified().ok()))
        };
        let swap = || -> Option<()> {
            let copied = stamp()?;
            fs::copy(&index, &copy).ok()?;
            // Keep the checkout's time so this refresh still reads the files stamped in it.
            fs::File::options()
                .write(true)
                .open(&copy)
                .ok()?
                .set_modified(UNIX_EPOCH + Duration::from_secs(checkout))
                .ok()?;
            let env: [(&str, &OsStr); 1] = [("GIT_INDEX_FILE", copy.as_ref())];
            refresh(&worktree, &env).then_some(())?;
            fs::hard_link(&copy, &lock).ok()?;
            if stamp()? == copied && fs::rename(&lock, &index).is_ok() {
                return Some(());
            }
            let _ = fs::remove_file(&lock);
            None
        };
        swap();
        let _ = fs::remove_file(&copy);
    });
}

/// `refuse` words Git's own refusals the way Git prints them.
fn refuse(cwd: &str, message: impl std::fmt::Display) -> Failed {
    plain(
        REMOVE,
        "git worktree remove",
        cwd,
        format!("fatal: {message}"),
    )
}

fn real_or_given(path: &str) -> String {
    win_path::real_path(path).unwrap_or_else(|| path.to_string())
}

/// Whether two names reach one folder.
fn same_path(left: &str, right: &str) -> bool {
    match (win_path::real_path(left), win_path::real_path(right)) {
        (Some(left), Some(right)) => {
            if cfg!(windows) {
                left.to_lowercase() == right.to_lowercase()
            } else {
                left == right
            }
        }
        _ => false,
    }
}

/// A junction, a symbolic link or any other reparse point: never looked into.
fn is_link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    meta.file_type().is_symlink()
}

/// Removes the link itself, whatever it points at.
fn unlink(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
        if meta.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0 {
            return fs::remove_dir(path);
        }
    }
    let _ = meta;
    fs::remove_file(path)
}

/// Deleting in place cannot be undone when it stops partway, so every file is
/// first moved into a folder beside the worktree and each emptied directory
/// removed. A file that cannot move, or a directory a running process keeps
/// writing into, stops that, and everything moves back. Only a folder that is
/// gone is deleted. Links move as links, so nothing outside is touched.
fn remove_contents(worktree: &str) -> Result<(), String> {
    fn move_tree(from: &Path, to: &Path, links: &mut Vec<std::path::PathBuf>) -> io::Result<()> {
        if fs::symlink_metadata(from).map(|meta| is_link(&meta))? {
            return Err(io::Error::other(format!("'{}' is a link", from.display())));
        }
        // Moving back, a directory that was never removed is already there.
        fs::create_dir_all(to)?;
        let mut entries = fs::read_dir(from)?.collect::<io::Result<Vec<_>>>()?;
        // `.git` moves last, so a worktree whose move was killed is still one.
        entries.sort_by_key(|entry| (entry.file_name() == ".git", entry.file_name()));
        for entry in entries {
            let source = entry.path();
            let target = to.join(entry.file_name());
            let meta = fs::symlink_metadata(&source)?;
            if meta.is_dir() && !is_link(&meta) {
                move_tree(&source, &target, links)?;
            } else {
                fs::rename(&source, &target)?;
                if is_link(&meta) {
                    links.push(target);
                }
            }
        }
        fs::remove_dir(from)
    }
    // Beside the worktree, so the moves stay on its filesystem.
    let stamp = creation_reason();
    let aside = format!("{worktree}.removing-{}", &stamp[stamp.len() - 6..]);
    fs::create_dir(&aside).map_err(|error| error.to_string())?;
    let (from, aside_path) = (Path::new(worktree), Path::new(&aside));
    let mut links = Vec::new();
    if let Err(cause) = move_tree(from, aside_path, &mut links) {
        if let Err(restore) = move_tree(aside_path, from, &mut Vec::new()) {
            return Err(format!(
                "could not put back the files moved to '{aside}': {cause}; {restore}"
            ));
        }
        return Err(cause.to_string());
    }
    for link in links {
        unlink(&link).map_err(|error| error.to_string())?;
    }
    for attempt in 0..4 {
        // `remove_dir_all` removes a link inside, never what it points at.
        match fs::remove_dir_all(aside_path) {
            Ok(()) => break,
            Err(error) if attempt == 3 => return Err(error.to_string()),
            Err(_) => thread::sleep(Duration::from_millis(100)),
        }
    }
    if aside_path.exists() {
        return Err(format!("'{aside}' is still there after deleting it"));
    }
    Ok(())
}

/// git-annex replaces a linked worktree's `.git` file with a symlink to its
/// admin directory, which Git then refuses to remove.
fn annexed_admin_dir(worktree: &str) -> Option<String> {
    let git_file = Path::new(worktree).join(".git");
    let target = fs::read_link(&git_file).ok()?;
    let admin = win_path::resolve(worktree, &target.to_string_lossy());
    let gitdir = fs::read_to_string(Path::new(&admin).join("gitdir")).ok()?;
    let back = win_path::dirname(&win_path::resolve(&admin, gitdir.trim()));
    (win_path::real_path(&back)? == win_path::real_path(worktree)?).then_some(admin)
}

/// Git drops a worktree's metadata even when it fails to delete the folder
/// partway, and may follow junctions. So mirror Git's removal checks, remove the
/// folder whole or not at all, and only then let Git remove the metadata.
fn remove_linked(
    cwd: &str,
    target: &str,
    force: bool,
    allow_untracked: bool,
) -> Result<Ran, Failed> {
    // Deleting through a link would only unlink the alias and leave the checkout.
    let worktree = real_or_given(target);
    let git_file = Path::new(&worktree).join(".git");
    let annexed = annexed_admin_dir(&worktree);
    if let Some(admin) = &annexed {
        fs::remove_file(&git_file)
            .and_then(|()| fs::write(&git_file, format!("gitdir: {admin}\n")))
            .map_err(|_| refuse(cwd, format!("failed to replace '{}'", git_file.display())))?;
    }
    let outcome = remove_registered(cwd, &worktree, &git_file, force, allow_untracked);
    // A kept worktree's annexed files resolve only through the symlink.
    if let Some(admin) = annexed
        && Path::new(&worktree).exists()
    {
        let _ = fs::remove_file(&git_file);
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_dir(&admin, &git_file);
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&admin, &git_file);
        if linked.is_err() {
            let _ = fs::write(&git_file, format!("gitdir: {admin}\n"));
        }
    }
    outcome
}

fn remove_registered(
    cwd: &str,
    worktree: &str,
    git_file: &Path,
    force: bool,
    allow_untracked: bool,
) -> Result<Ran, Failed> {
    let finish = Options {
        timeout: Some(REMOVE_TIMEOUT),
        max_bytes: BIG,
        english: true,
        ..PLAIN
    };
    let mut removal = vec!["worktree", "remove"];
    if force {
        removal.push("--force");
    }
    removal.extend(["--", worktree]);
    if !fs::metadata(git_file).is_ok_and(|meta| meta.is_file()) {
        // Git's own check honors status.showUntrackedFiles=no and would delete
        // untracked files.
        let mut args = vec!["-c", "status.showUntrackedFiles=normal"];
        args.extend(&removal);
        return run(REMOVE, cwd, &args, finish);
    }
    let output = |folder: &str, args: &[&str], env: &[(&str, &OsStr)]| {
        checked(
            REMOVE,
            folder,
            args,
            Options {
                timeout: Some(REMOVE_TIMEOUT),
                max_bytes: INDEX_LIST_MAX_BYTES,
                env,
                ..PLAIN
            },
            None,
        )
        .map(|ran| ran.text())
    };
    let first_line = |text: String| text.strip_suffix('\n').unwrap_or(&text).to_string();
    // A registered worktree of this repository: its `.git` file names an admin
    // directory under the common `worktrees/`, whose `gitdir` points back.
    let not_a_worktree = || refuse(cwd, format!("'{worktree}' is not a working tree"));
    let admin = win_path::resolve(
        worktree,
        &first_line(
            output(worktree, &["rev-parse", "--absolute-git-dir"], &[])
                .map_err(|_| not_a_worktree())?,
        ),
    );
    let common = win_path::resolve(
        worktree,
        &first_line(output(worktree, &["rev-parse", "--git-common-dir"], &[])?),
    );
    if !same_path(cwd, &common) {
        let own = win_path::resolve(
            cwd,
            &first_line(output(cwd, &["rev-parse", "--git-common-dir"], &[])?),
        );
        if !same_path(&own, &common) {
            return Err(not_a_worktree());
        }
    }
    let points_back = fs::read_to_string(Path::new(&admin).join("gitdir")).is_ok_and(|gitdir| {
        let back = win_path::resolve(&admin, gitdir.trim());
        // Folders, not `.git` files: a hard-linked copy of the checkout shares its `.git` file.
        win_path::basename(&back) == ".git" && same_path(&win_path::dirname(&back), worktree)
    });
    if !points_back
        || !same_path(
            &win_path::dirname(&admin),
            &win_path::resolve(&common, "worktrees"),
        )
    {
        return Err(not_a_worktree());
    }
    // Git counts the file's existence as a lock. Anything but a confirmed
    // absence refuses.
    let lock_file = Path::new(&admin).join("locked");
    match fs::metadata(&lock_file) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(_) => {
            return Err(refuse(
                cwd,
                format!("cannot inspect the lock of '{worktree}'"),
            ));
        }
        Ok(_) => {
            let text = fs::read_to_string(&lock_file).unwrap_or_default();
            let reason = text.trim();
            if is_creation_reason(reason) {
                return Err(refuse(
                    cwd,
                    format!(
                        "cannot remove a locked working tree ({reason}). If Ocean worktree creation was interrupted, confirm this is still your lock and that Git and all hooks have stopped. Save any local work, run 'git worktree unlock -- .' from the worktree root, then retry cleanup."
                    ),
                ));
            }
            return Err(refuse(
                cwd,
                if reason.is_empty() {
                    "cannot remove a locked working tree;\nuse 'remove -f -f' to override or unlock first".to_string()
                } else {
                    format!(
                        "cannot remove a locked working tree, lock reason: {reason}\nuse 'remove -f -f' to override or unlock first"
                    )
                },
            ));
        }
    }
    if !force {
        // Bound like Git's own check, so `core.worktree` can't point it elsewhere.
        let folder = OsStr::new(worktree);
        let bound: [(&str, &OsStr); 2] =
            [("GIT_DIR", git_file.as_os_str()), ("GIT_WORK_TREE", folder)];
        let submodules = || {
            refuse(
                cwd,
                "working trees containing submodules cannot be moved or removed",
            )
        };
        // An unreadable path counts as present, so a doubt refuses.
        let present = |path: &Path| path.try_exists().unwrap_or(true);
        if present(&Path::new(&admin).join("modules")) {
            return Err(submodules());
        }
        let index = output(worktree, &["ls-files", "--stage", "-z"], &bound)?;
        for entry in index.split('\0') {
            if let Some((meta, path)) = entry.split_once('\t')
                && meta.starts_with("160000 ")
                && present(&Path::new(worktree).join(path).join(".git"))
            {
                return Err(submodules());
            }
        }
        let status = run(
            REMOVE,
            worktree,
            &[
                "status",
                "--porcelain",
                // Untracked files are left for the removal, so a refusal keeps them.
                if allow_untracked {
                    "--untracked-files=no"
                } else {
                    "--untracked-files=normal"
                },
                "--ignore-submodules=none",
            ],
            Options {
                timeout: Some(REMOVE_TIMEOUT),
                max_bytes: INDEX_LIST_MAX_BYTES,
                env: &bound,
                ..PLAIN
            },
        )?;
        if !status.ok() {
            return Err(status.failure(None));
        }
        if !status.output.stdout.is_empty() {
            return Err(refuse(
                cwd,
                format!(
                    "'{worktree}' contains modified or untracked files, use --force to delete it"
                ),
            ));
        }
    }
    remove_contents(worktree).map_err(|_| refuse(cwd, format!("failed to delete '{worktree}'")))?;
    // The folder is gone, so Git only drops the worktree's metadata. The
    // caller's folder may have been inside it, so the repository is named.
    let git_dir = format!("--git-dir={common}");
    let mut args = vec![git_dir.as_str()];
    args.extend(&removal);
    run(REMOVE, &common, &args, finish)
}

fn is_creation_reason(reason: &str) -> bool {
    let Some(id) = reason.strip_prefix("ocean-create-") else {
        return false;
    };
    let parts: Vec<&str> = id.split('-').collect();
    let hex = |part: &str, length: usize| {
        part.len() == length
            && part
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    };
    matches!(parts.as_slice(), [a, b, c, d, e]
        if hex(a, 8) && hex(b, 4) && hex(c, 4) && hex(d, 4) && hex(e, 12)
            && c.starts_with('4') && d.starts_with(['8', '9', 'a', 'b']))
}

/// Unlinks links under `target` without following them and removes the
/// directories that leaves empty. False when anything else remains.
fn remove_leftover_links(target: &Path) -> io::Result<bool> {
    let meta = fs::symlink_metadata(target)?;
    if is_link(&meta) {
        unlink(target)?;
        return Ok(true);
    }
    if !meta.is_dir() {
        return Ok(false);
    }
    let mut empty = true;
    for entry in fs::read_dir(target)? {
        let entry = entry?;
        if entry.file_type()?.is_file() || !remove_leftover_links(&entry.path())? {
            empty = false;
        }
    }
    // Only an empty directory goes, so files written since the listing stay.
    Ok(empty && fs::remove_dir(target).is_ok())
}

pub fn remove_worktree(
    cwd: &str,
    path: &str,
    force: bool,
    allow_untracked: bool,
) -> Result<(), Failed> {
    // Git also matches a worktree by its short name, which can name a different folder.
    let target = win_path::resolve(cwd, path);
    let result = remove_linked(cwd, &target, force, allow_untracked)?;
    if result.ok() {
        // Git for Windows reports success without removing junctions.
        if Path::new(&target).exists() {
            let _ = remove_leftover_links(Path::new(&target));
        }
        return Ok(());
    }
    let stderr = result.stderr().to_lowercase();
    if (stderr.contains("is not a working tree") || stderr.contains("cannot remove working tree"))
        && !Path::new(&target).exists()
    {
        // Already gone. `git worktree prune` here would also forget the
        // worktrees on a drive that is away.
        return Ok(());
    }
    Err(result.failure(Some("git worktree remove failed")))
}

/// Removes stale worktree registrations from `cwd`'s repository. When `path`
/// is given, only that registration is pruned if missing (matching Node's
/// `pruneWorktrees`).
pub fn prune_worktrees(cwd: &str, path: Option<&str>) -> Result<(), Failed> {
    if let Some(target) = path {
        let target = win_path::resolve(cwd, target);
        if Path::new(&target).exists() {
            return Ok(());
        }
    }
    let ran = run(
        "GitVcsDriver.pruneWorktrees",
        cwd,
        &["worktree", "prune"],
        ENGLISH,
    )?;
    if ran.ok() {
        Ok(())
    } else {
        Err(ran.failure(Some("git worktree prune failed")))
    }
}

/// `path.resolve` as the server computes it.
pub fn resolve_path(base: &str, value: &str) -> String {
    win_path::resolve(base, value)
}

/// GitHub's own tools read a new branch's base from this key.
pub fn share_branch_base(cwd: &str, branch: &str) {
    let key = format!("branch.{branch}.ocean-merge-base");
    let Ok(Some(base)) = config_value(cwd, &key) else {
        return;
    };
    if crate::status::hosting_is_github(cwd) {
        let key = format!("branch.{branch}.gh-merge-base");
        let _ = config_write(
            "GitVcsDriver.writeConfigValue",
            cwd,
            &["config", &key, &base],
            None,
        );
    }
}

/// The repository's main remote.
pub fn primary_remote(cwd: &str) -> Option<String> {
    find_primary_remote_name(cwd).unwrap_or(None)
}
