//! Listing, creating and switching branches as Node does
//! (`apps/server/src/vcs/GitVcsDriverCore.ts`), with its error fields.

use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet},
    ffi::OsStr,
    fs,
    path::{Component, Path, PathBuf},
    thread,
    time::Duration,
};

use serde::Serialize;

use crate::runner::{GitError, GitOutput, RunGitOptions, Runner, run_git_with_options};
use crate::win_path;

const DEFAULT_LIMIT: usize = 100;

/// The fields of Node's `GitCommandError`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitFailure {
    pub operation: String,
    pub command: String,
    pub cwd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub argument_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stdout_length: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stderr_length: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
    pub detail: String,
}

impl GitFailure {
    /// What Node says when a repository has no remote to use.
    pub fn no_remote(cwd: &str) -> Failed {
        let operation = "GitVcsDriver.resolvePrimaryRemoteName";
        let detail = "No git remote is configured for this repository.";
        let mut failure = Self::plain(operation, "git", cwd, detail);
        failure.argument_count = Some(1);
        failure
    }

    pub(crate) fn plain(
        operation: &str,
        command: &str,
        cwd: &str,
        detail: impl Into<String>,
    ) -> Failed {
        Box::new(Self {
            operation: operation.to_string(),
            command: command.to_string(),
            cwd: cwd.to_string(),
            argument_count: None,
            exit_code: None,
            stdout_length: None,
            stderr_length: None,
            reason: None,
            detail: detail.into(),
        })
    }
}

/// Boxed: the fields are far larger than a successful reply's handle.
pub type Failed = Box<GitFailure>;

pub(crate) struct Ran {
    output: GitOutput,
    operation: &'static str,
    cwd: String,
    arguments: usize,
}

impl Ran {
    pub(crate) fn ok(&self) -> bool {
        self.output.code == 0
    }

    pub(crate) fn text(&self) -> String {
        self.output.stdout_lossy()
    }

    /// The error Node raises for this exit, with a fixed message if given.
    fn failure(&self, detail: Option<&str>) -> Failed {
        let stderr = self.output.stderr_lossy();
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

/// What Node reports when Git gave no usable result.
pub(crate) fn driver_failure(
    operation: &str,
    cwd: &str,
    arguments: usize,
    error: &GitError,
) -> Failed {
    let detail = match error {
        GitError::TimedOut { .. } => "Git command timed out.".to_string(),
        GitError::Cancelled { .. } => "Git command was cancelled.".to_string(),
        GitError::OutputLimit { limit, .. } => {
            format!("Git output exceeded {limit} bytes and was truncated.")
        }
        GitError::Io { .. } => "Failed to read Git process output.".to_string(),
        _ => "Failed to spawn Git process.".to_string(),
    };
    let mut failure = GitFailure::plain(operation, "git", cwd, detail);
    failure.argument_count = Some(arguments);
    failure
}

const SHORT: Duration = Duration::from_secs(5);
const CHANGE: Duration = Duration::from_secs(10);
const LIST_MAX_BYTES: usize = 16 * 1024 * 1024;

/// How one command departs from the usual 30 seconds and one megabyte.
#[derive(Clone, Copy)]
pub(crate) struct Limits {
    timeout: Option<Duration>,
    max_bytes: usize,
    /// For the commands whose failures are read by their English text.
    english: bool,
}

const USUAL: Limits = Limits {
    timeout: Some(Duration::from_secs(30)),
    max_bytes: 1_000_000,
    english: false,
};
pub(crate) const QUICK: Limits = Limits {
    timeout: Some(SHORT),
    ..USUAL
};
const ENGLISH: Limits = Limits {
    english: true,
    ..USUAL
};

/// Runs Git and returns whatever it exits with.
pub(crate) fn git(
    operation: &'static str,
    cwd: &str,
    args: &[&str],
    limits: Limits,
) -> Result<Ran, Failed> {
    let env: &[(&str, &OsStr)] = if limits.english {
        &[("LANGUAGE", "C".as_ref())]
    } else {
        &[]
    };
    let options = RunGitOptions {
        timeout: limits.timeout,
        max_output_bytes: limits.max_bytes,
        ..RunGitOptions::new(Runner::Driver, true)
    };
    let output = run_git_with_options(operation, Path::new(cwd), args, env, None, options)
        .map_err(|error| driver_failure(operation, cwd, args.len(), &error))?;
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
    limits: Limits,
    detail: Option<&str>,
) -> Result<Ran, Failed> {
    let ran = git(operation, cwd, args, limits)?;
    if ran.ok() {
        Ok(ran)
    } else {
        Err(ran.failure(detail))
    }
}

fn non_repository(text: &str) -> bool {
    let text = text.to_lowercase();
    text.contains("not a git repository")
        || text.contains("gitfile does not point to a valid repository")
}

/// A line that starts with one of Git's diagnostic prefixes, or an SSH refusal.
fn is_diagnostic(line: &str) -> bool {
    let lower = line.to_lowercase();
    let diagnostic = line.starts_with("fatal:")
        || line.starts_with("error:")
        || lower.starts_with("fatal:")
        || lower.starts_with("error:")
        || (line.starts_with('!') && line[1..].starts_with(char::is_whitespace))
        || (line.starts_with(char::is_whitespace)
            && line.trim_start().starts_with('!')
            && line.trim_start()[1..].starts_with(char::is_whitespace));
    let ssh = !line.starts_with("remote:")
        && (lower.contains("permission denied (publickey")
            || lower.contains("permission denied (password")
            || lower.contains("permission denied (keyboard-interactive")
            || lower.contains("permission denied, please try again")
            || lower.contains("host key verification failed"));
    diagnostic || ssh
}

fn without_colors(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('\u{1b}') {
        out.push_str(&rest[..at]);
        let after = &rest[at + 1..];
        let escape = after.strip_prefix('[').and_then(|body| {
            let end = body.find(|c: char| !(c.is_ascii_digit() || c == ';'))?;
            body[end..].strip_prefix('m')
        });
        match escape {
            Some(next) => rest = next,
            None => {
                out.push('\u{1b}');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// The reasons the branch operations can meet, in Node's order.
pub(crate) fn classify_failure(stderr: &str) -> Option<&'static str> {
    let cleaned = without_colors(stderr);
    let diagnostics: Vec<String> = cleaned
        .lines()
        .filter(|line| is_diagnostic(line))
        .map(str::to_lowercase)
        .collect();
    if diagnostics.is_empty() {
        return None;
    }
    let all = diagnostics.join("\n");
    if non_repository(&all) {
        return Some("not_a_repository");
    }
    let has = |needle: &str| all.contains(needle);
    let line = |test: &dyn Fn(&str) -> bool| diagnostics.iter().any(|line| test(line));
    if has("would clobber existing tag") {
        return Some("tag_would_be_clobbered");
    }
    if has("is already used by worktree at") || has("is already checked out at") {
        return Some("branch_checked_out_in_worktree");
    }
    if line(&|l| l.contains("a branch named ") && l.contains(" already exists")) {
        return Some("branch_already_exists");
    }
    if line(&|l| l.contains("'refs/") && l.contains("' exists; cannot create 'refs/")) {
        return Some("ref_name_conflict");
    }
    if line(&|l| l.contains("could not lock config file ") && l.contains(": file exists")) {
        return Some("config_locked");
    }
    if has("authentication failed")
        || has("could not read username")
        || has("could not read password")
        || has("permission denied, please try again")
        || has("permission denied (publickey")
    {
        return Some("authentication_failed");
    }
    if has("host key verification failed") {
        return Some("host_key_unverified");
    }
    if has("could not read from remote repository")
        || has("does not appear to be a git repository")
        || line(&|l| l.contains("repository ") && l.contains(" not found"))
    {
        return Some("remote_unreachable");
    }
    if line(&|l| {
        (l.contains("fatal: '") && l.contains("' already exists"))
            || (l.contains("destination path ") && l.contains(" already exists"))
    }) {
        return Some("path_already_exists");
    }
    let missing_ref = line(&|l| {
        l.strip_prefix("fatal: ").is_some_and(|rest| {
            rest.starts_with("invalid reference: ")
                || rest.starts_with("not a valid object name")
                || rest.starts_with("needed a single revision")
                || rest.starts_with("bad revision ")
                || (rest.contains("' is not a commit and a branch '")
                    && rest.contains("' cannot be created from it"))
        })
    });
    let not_a_commit = line(&|l| {
        l.strip_prefix("error: ").is_some_and(|rest| {
            rest.contains(", not a commit") || rest.contains("expected commit type")
        })
    });
    if missing_ref && !not_a_commit {
        return Some("ref_not_found");
    }
    let refused = |l: &str, kind: &str| {
        l.trim_start_matches([' ', '\t'])
            .strip_prefix('!')
            .is_some_and(|rest| rest.trim_start_matches([' ', '\t']).starts_with(kind))
    };
    if line(&|l| refused(l, "[remote rejected]")) {
        return Some("push_rejected_by_remote");
    }
    // A fetch into a diverged branch prints the same line; only a push reports more.
    let behind = diagnostics.iter().position(|l| {
        refused(l, "[rejected]")
            && (l.contains("(non-fast-forward)") || l.contains("(fetch first)"))
    });
    behind
        .filter(|&at| {
            diagnostics[at..]
                .iter()
                .any(|l| l.starts_with("error: failed to push some refs"))
        })
        .map(|_| "push_rejected_non_fast_forward")
}

pub(crate) fn reason_detail(reason: Option<&str>) -> &'static str {
    match reason {
        Some("push_rejected_by_remote") => {
            "The remote rejected the push. Push this branch from a terminal to see the server's message."
        }
        Some("push_rejected_non_fast_forward") => {
            "The remote has commits this branch doesn't have. Pull or rebase, then push again."
        }
        Some("config_locked") => {
            "Another Git process kept the repository's config locked. Wait for it to finish, then retry."
        }
        _ => "Git command exited with a non-zero status.",
    }
}

/// Order of the printable ASCII characters in the root collation Node uses,
/// with the two cases of a letter side by side.
const COLLATION: &str = " _-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$0123456789aAbBcCdDeEfFgGhHiIjJkKlLmMnNoOpPqQrRsStTuUvVwWxXyYzZ";

fn weight(c: char) -> (u32, u8) {
    if c.is_ascii_alphabetic() {
        let base = COLLATION
            .find(c.to_ascii_lowercase())
            .map_or(u32::MAX, |at| at as u32);
        return (base, u8::from(c.is_ascii_uppercase()));
    }
    let at = COLLATION.find(c).map(|at| at as u32);
    // Characters outside ASCII sort after it, by code point.
    (at.unwrap_or(1_000 + u32::from(c)), 0)
}

/// `left.localeCompare(right)` for the names Git allows in practice.
pub fn compare_names(left: &str, right: &str) -> Ordering {
    left.chars()
        .map(|c| weight(c).0)
        .cmp(right.chars().map(|c| weight(c).0))
        .then_with(|| {
            left.chars()
                .map(|c| weight(c).1)
                .cmp(right.chars().map(|c| weight(c).1))
        })
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Ref {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_remote: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream_ref: Option<String>,
    pub current: bool,
    pub is_default: bool,
    pub worktree_path: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RefList {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_at_repository_root: Option<bool>,
    pub refs: Vec<Ref>,
    pub is_repo: bool,
    pub has_primary_remote: bool,
    pub next_cursor: Option<usize>,
    pub total_count: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RefKind {
    #[default]
    All,
    Local,
    Remote,
}

#[derive(Debug, Clone, Default)]
pub struct ListRefsInput {
    pub query: Option<String>,
    pub cursor: Option<usize>,
    pub include_matching_remote_refs: bool,
    pub ref_kind: Option<RefKind>,
    pub limit: Option<usize>,
}

struct Repository {
    common_dir: PathBuf,
    worktree_root: String,
    at_root: bool,
}

/// The path with `.` and `..` folded and native separators, as `path.resolve`.
fn resolve(base: &Path, value: &str) -> PathBuf {
    let value = Path::new(value);
    let joined = if value.is_absolute() {
        value.to_path_buf()
    } else {
        base.join(value)
    };
    let mut out = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn same_directory(left: &str, right: &str) -> bool {
    match (fs::canonicalize(left), fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

fn without_newline(output: &str) -> &str {
    output.strip_suffix('\n').unwrap_or(output)
}

fn common_dir_of(cwd: &str, output: &str) -> PathBuf {
    // Git reports relative paths from the physical folder, not from a link to it.
    let physical = win_path::real_path(cwd).unwrap_or_else(|| cwd.to_string());
    let found = resolve(Path::new(&physical), output);
    win_path::real_path(&text(&found)).map_or(found, PathBuf::from)
}

const OUTSIDE_WORK_TREE: &str = "Git reports that this directory is outside its work tree. Check core.worktree and the GIT_WORK_TREE environment variable.";

/// Asks a plain Git process, which stops at the Ocean home. `None` when it fails.
fn probe(cwd: &str, args: &[&str]) -> Result<Option<String>, GitError> {
    let options = RunGitOptions {
        max_output_bytes: 16_384,
        ..RunGitOptions::new(Runner::Process, true)
    };
    let output = run_git_with_options(
        "GitVcsDriver.detectRepository",
        Path::new("."),
        [&["-C", cwd][..], args].concat(),
        &[("LC_ALL", "C".as_ref())],
        None,
        options,
    )?;
    Ok((output.code == 0).then(|| output.stdout_lossy()))
}

/// The checkout `cwd` is in. A folder without one is `None`, and so is a bare
/// repository or one Git cannot read; the error is a detail to show.
fn detect(cwd: &str) -> Result<Option<Repository>, Option<&'static str>> {
    let ask = |args: &[&str]| probe(cwd, args).map_err(|_| None);
    let Some(out) = ask(&[
        "rev-parse",
        "--is-inside-work-tree",
        "--show-toplevel",
        "--git-common-dir",
    ])?
    else {
        return Ok(None);
    };
    let lines: Vec<&str> = without_newline(&out).split('\n').collect();
    if lines.first().map(|line| line.trim()) != Some("true") {
        let git_dir = ask(&["rev-parse", "--absolute-git-dir"])?.ok_or(None)?;
        let real = |path: &str| win_path::real_path(path).unwrap_or_else(|| path.to_string());
        let inside = Path::new(&real(cwd)).starts_with(real(without_newline(&git_dir)));
        return if inside {
            Ok(None)
        } else {
            Err(Some(OUTSIDE_WORK_TREE))
        };
    }
    let (root, common) = match lines[..] {
        [_, root, common] => (root.to_string(), common.to_string()),
        // A newline inside a path splits the lines further.
        _ => {
            let line = |out: String| without_newline(&out).to_string();
            (
                ask(&["rev-parse", "--show-toplevel"])?
                    .map(line)
                    .ok_or(None)?,
                ask(&["rev-parse", "--git-common-dir"])?
                    .map(line)
                    .ok_or(None)?,
            )
        }
    };
    let worktree_root = text(&resolve(Path::new(cwd), &root));
    Ok(Some(Repository {
        common_dir: common_dir_of(cwd, &common),
        at_root: same_directory(&worktree_root, cwd),
        worktree_root,
    }))
}

fn detected(operation: &str, cwd: &str) -> Result<Option<Repository>, Failed> {
    detect(cwd).map_err(|_| {
        GitFailure::plain(
            operation,
            "vcs-route",
            cwd,
            "Failed to detect a VCS repository for this Git command.",
        )
    })
}

/// The branch a detached checkout is rebasing or bisecting.
fn operation_branch(worktree: &str) -> Option<String> {
    let read = |path: PathBuf| {
        fs::read_to_string(path)
            .map(|content| content.trim().to_string())
            .unwrap_or_default()
    };
    let dot_git = Path::new(worktree).join(".git");
    let file = read(dot_git.clone());
    let git_dir = match file.strip_prefix("gitdir: ") {
        Some(target) => resolve(Path::new(worktree), target),
        None => dot_git,
    };
    for state in ["rebase-merge", "rebase-apply"] {
        let head = read(git_dir.join(state).join("head-name"));
        if let Some(branch) = head.strip_prefix("refs/heads/") {
            return Some(branch.to_string());
        }
    }
    Some(read(git_dir.join("BISECT_START"))).filter(|branch| !branch.is_empty())
}

/// Which worktree holds each branch.
fn worktree_branches(common_dir: &Path) -> Result<HashMap<String, String>, Failed> {
    let directory = if common_dir.file_name().is_some_and(|name| name == ".git") {
        common_dir.parent().unwrap_or(common_dir)
    } else {
        common_dir
    };
    let git_dir = text(common_dir);
    let args = ["--git-dir", &git_dir, "worktree", "list", "--porcelain"];
    let lists = Limits {
        max_bytes: LIST_MAX_BYTES,
        ..USUAL
    };
    let operation = "GitVcsDriver.readWorktreeBranchPaths";
    let records = git(
        operation,
        &text(directory),
        &[&args[..], &["-z"]].concat(),
        lists,
    )?;
    let mut held = HashMap::new();
    let listed = if records.ok() {
        records.text()
    } else {
        // Git before 2.36 refuses `-z` here.
        let lines = git(operation, &text(directory), &args, lists)?;
        if !lines.ok() {
            return Ok(held);
        }
        lines.text().replace('\n', "\0")
    };
    let mut detached = Vec::new();
    let (mut path, mut branch, mut is_detached, mut prunable) = (None, None, false, false);
    for field in listed.split('\0') {
        if field.is_empty() {
            if let Some(path) = path.take().filter(|_| !prunable) {
                match branch.take() {
                    Some(branch) => {
                        held.insert(branch, path);
                    }
                    None if is_detached => detached.push(path),
                    None => {}
                }
            }
            (branch, is_detached, prunable) = (None, false, false);
        } else if let Some(value) = field.strip_prefix("worktree ") {
            path = Some(value.to_string());
        } else if let Some(value) = field.strip_prefix("branch refs/heads/") {
            branch = Some(value.to_string());
        } else if field == "detached" {
            is_detached = true;
        } else if field == "prunable" || field.starts_with("prunable ") {
            prunable = true;
        }
    }
    for path in detached {
        if let Some(branch) = operation_branch(&path) {
            held.insert(branch, path);
        }
    }
    let common = resolve(Path::new("."), &text(common_dir));
    Ok(held
        .into_iter()
        .map(|(branch, path)| (branch, resolve(directory, &path)))
        // Without core.worktree a separate git dir is reported as a checkout.
        .filter(|(_, path)| *path != common && path.exists())
        .map(|(branch, path)| (branch, text(&path)))
        .collect())
}

pub fn current_branch(cwd: &str) -> Result<Option<String>, Failed> {
    let head = git(
        "GitVcsDriver.listRefs.currentBranch",
        cwd,
        &["symbolic-ref", "--quiet", "HEAD"],
        QUICK,
    )?;
    Ok(head
        .ok()
        .then(|| {
            head.text()
                .trim()
                .strip_prefix("refs/heads/")
                .map(str::to_string)
        })
        .flatten()
        .filter(|name| !name.is_empty()))
}

fn ref_exists(cwd: &str, full_name: &str) -> Result<bool, Failed> {
    Ok(git(
        "GitVcsDriver.switchRef.refExists",
        cwd,
        &["show-ref", "--verify", "--quiet", full_name],
        QUICK,
    )?
    .ok())
}

struct Snapshot {
    default_branch: Option<String>,
    local: Vec<Ref>,
    remote: Vec<Ref>,
    has_primary_remote: bool,
}

fn remote_default(value: &str, remote: &str) -> Option<String> {
    value
        .trim()
        .strip_prefix(&format!("refs/remotes/{remote}/"))
        .filter(|name| !name.is_empty() && *name != "HEAD")
        .map(str::to_string)
}

fn snapshot(common_dir: &Path) -> Result<Snapshot, Failed> {
    let directory = if common_dir.file_name().is_some_and(|name| name == ".git") {
        common_dir.parent().unwrap_or(common_dir)
    } else {
        common_dir
    };
    let cwd = text(directory);
    let git_dir = text(common_dir);
    let worktrees = worktree_branches(common_dir)?;
    let listed = checked(
        "GitVcsDriver.listRefs.snapshotRefs",
        &cwd,
        &[
            "--git-dir",
            &git_dir,
            "for-each-ref",
            "--format=%(refname)%09%(committerdate:unix)%09%(symref)%09%(upstream)",
            "refs/heads",
            "refs/remotes",
        ],
        Limits {
            max_bytes: LIST_MAX_BYTES,
            ..ENGLISH
        },
        Some("Git ref snapshot enumeration failed."),
    )?
    .text();
    let remotes = git(
        "GitVcsDriver.listRefs.remoteNames",
        &cwd,
        &["--git-dir", &git_dir, "remote"],
        QUICK,
    )?;
    let in_order: Vec<String> = if remotes.ok() {
        remotes
            .text()
            .lines()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .collect()
    } else {
        Vec::new()
    };
    let mut longest_first = in_order.clone();
    longest_first.sort_by_key(|name| std::cmp::Reverse(name.len()));

    let origin_default = listed.lines().find_map(|line| {
        let mut fields = line.split('\t');
        (fields.next() == Some("refs/remotes/origin/HEAD"))
            .then(|| {
                fields
                    .nth(1)
                    .and_then(|target| remote_default(target, "origin"))
            })
            .flatten()
    });
    // Without an origin, the first remote is the primary one.
    let fallback = in_order
        .first()
        .filter(|_| origin_default.is_none() && !in_order.iter().any(|name| name == "origin"));
    let default_branch = match fallback {
        None => origin_default,
        Some(remote) => {
            let head = format!("refs/remotes/{remote}/HEAD");
            let resolved = git(
                "GitVcsDriver.resolveDefaultBranchName",
                &cwd,
                &[
                    "--git-dir",
                    &git_dir,
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    "--symbolic-full-name",
                    &head,
                ],
                USUAL,
            )?;
            resolved
                .ok()
                .then(|| remote_default(&resolved.text(), remote))
                .flatten()
        }
    };
    let default_remote = fallback.map_or("origin", String::as_str);

    let mut local = Vec::new();
    let mut remote = Vec::new();
    for line in listed.split('\n').filter(|line| !line.is_empty()) {
        let mut fields = line.split('\t');
        let full = fields.next().unwrap_or("");
        let committed: i64 = fields.next().unwrap_or("0").trim().parse().unwrap_or(0);
        let symbolic = fields.next().unwrap_or("");
        let upstream = fields.next().unwrap_or("");
        if full.is_empty() || !symbolic.is_empty() {
            continue;
        }
        if let Some(name) = full.strip_prefix("refs/heads/") {
            local.push((
                Ref {
                    name: name.to_string(),
                    is_remote: Some(false),
                    remote_name: None,
                    upstream_ref: (!upstream.is_empty()).then(|| upstream.to_string()),
                    current: false,
                    is_default: default_branch.as_deref() == Some(name),
                    worktree_path: worktrees.get(name).cloned(),
                },
                committed,
            ));
        } else if let Some(name) = full.strip_prefix("refs/remotes/") {
            let parsed = longest_first.iter().find_map(|remote| {
                name.strip_prefix(&format!("{remote}/"))
                    .filter(|branch| !branch.is_empty())
                    .map(|branch| (remote.clone(), branch.to_string()))
            });
            let is_default = parsed.as_ref().is_some_and(|(remote, branch)| {
                remote == default_remote && default_branch.as_deref() == Some(branch.as_str())
            });
            remote.push((
                Ref {
                    name: name.to_string(),
                    is_remote: Some(true),
                    remote_name: parsed.map(|(remote, _)| remote),
                    upstream_ref: None,
                    current: false,
                    is_default,
                    worktree_path: None,
                },
                committed,
            ));
        }
    }
    let ordered = |mut refs: Vec<(Ref, i64)>| {
        refs.sort_by(|(left, at), (right, other)| {
            other
                .cmp(at)
                .then_with(|| compare_names(&left.name, &right.name))
        });
        refs.into_iter().map(|(found, _)| found).collect()
    };
    Ok(Snapshot {
        default_branch,
        local: ordered(local),
        remote: ordered(remote),
        has_primary_remote: !in_order.is_empty(),
    })
}

/// A checkout of origin's short name resolves to the local branch.
fn shadowed_by_local(found: &Ref, local: &HashSet<String>) -> bool {
    found.remote_name.as_deref() == Some("origin")
        && found
            .name
            .split_once('/')
            .is_some_and(|(_, branch)| local.contains(branch))
}

/// The case fold ref search uses.
fn fold(value: &str) -> String {
    value.to_lowercase().replace('ς', "σ")
}

pub fn list_refs(cwd: &str, input: &ListRefsInput) -> Result<RefList, Failed> {
    let Some(repository) = detected("GitWorkflowService.listRefs", cwd)? else {
        return Ok(RefList {
            is_at_repository_root: None,
            refs: Vec::new(),
            is_repo: false,
            has_primary_remote: false,
            next_cursor: None,
            total_count: 0,
        });
    };
    let found = snapshot(&repository.common_dir)?;
    let current = current_branch(cwd).unwrap_or(None);
    let root = repository.worktree_root.as_str();
    let local_names: HashSet<String> = found.local.iter().map(|r| r.name.clone()).collect();
    // A detached checkout still holds the branch it is rebasing or bisecting.
    let operation = match &current {
        None => operation_branch(root),
        _ => None,
    };
    let (mut current_locals, mut default_locals, mut other_locals) =
        (Vec::new(), Vec::new(), Vec::new());
    for mut entry in found.local {
        let is_current = current.as_deref() == Some(entry.name.as_str());
        if is_current || operation.as_deref() == Some(entry.name.as_str()) {
            entry.worktree_path = Some(root.to_string());
        } else if entry.worktree_path.as_deref() == Some(root) {
            entry.worktree_path = None;
        }
        entry.current = is_current;
        if is_current {
            current_locals.push(entry);
        } else if entry.is_default {
            default_locals.push(entry);
        } else {
            other_locals.push(entry);
        }
    }
    let kind = input.ref_kind.unwrap_or_default();
    let (mut remote_defaults, mut remote_rest) = (Vec::new(), Vec::new());
    if kind != RefKind::Local {
        for entry in found.remote {
            let hidden = !input.include_matching_remote_refs
                && ((kind != RefKind::Remote && local_names.contains(&entry.name))
                    || shadowed_by_local(&entry, &local_names));
            if hidden {
                continue;
            }
            if entry.is_default {
                remote_defaults.push(entry);
            } else {
                remote_rest.push(entry);
            }
        }
    }
    // Current first, then defaults, then the rest, locals ahead of remotes.
    let segments = match kind {
        RefKind::Local => vec![current_locals, default_locals, other_locals],
        RefKind::Remote => vec![remote_defaults, remote_rest],
        RefKind::All => vec![
            current_locals,
            default_locals,
            remote_defaults,
            other_locals,
            remote_rest,
        ],
    };
    let cursor = input.cursor.unwrap_or(0);
    let end = cursor.saturating_add(input.limit.unwrap_or(DEFAULT_LIMIT));
    let query = input.query.as_deref().filter(|q| !q.is_empty()).map(fold);
    let mut refs = Vec::new();
    let mut total = 0;
    for entry in segments.into_iter().flatten() {
        if let Some(query) = &query
            && !fold(&entry.name).contains(query)
        {
            continue;
        }
        if total >= cursor && total < end {
            refs.push(entry);
        }
        total += 1;
    }
    let _ = found.default_branch;
    let next = cursor + refs.len();
    Ok(RefList {
        is_at_repository_root: Some(repository.at_root),
        refs,
        is_repo: true,
        has_primary_remote: found.has_primary_remote,
        next_cursor: (next < total).then_some(next),
        total_count: total,
    })
}

/// Whether `cwd` is inside a repository, and the branch checked out there.
pub fn branch_status(cwd: &str) -> Result<(Option<String>, bool), Failed> {
    if detected("GitWorkflowService.currentBranch", cwd)?.is_none() {
        return Ok((None, false));
    }
    Ok((current_branch(cwd)?, true))
}

/// The folder Git's `HEAD` for this checkout lives in.
pub fn head_directory(cwd: &str) -> Option<PathBuf> {
    let found = git(
        "GitVcsDriver.resolveRepositoryPaths.layout",
        cwd,
        &["rev-parse", "--path-format=absolute", "--git-path", "HEAD"],
        USUAL,
    )
    .ok()?;
    let head = PathBuf::from(without_newline(&found.text()));
    found.ok().then(|| head.parent().map(Path::to_path_buf))?
}

/// The top of the checkout containing `cwd`.
pub fn checkout_root(cwd: &str) -> Option<String> {
    Some(detect(cwd).ok().flatten()?.worktree_root)
}

/// Whether `cwd` is in a repository Git can read; an error when it cannot be told.
pub fn is_repository(cwd: &str) -> Option<bool> {
    detect(cwd).ok().map(|found| found.is_some())
}

pub fn require_repository(operation: &str, cwd: &str) -> Result<(), Failed> {
    let detail = match detect(cwd) {
        Ok(Some(_)) => return Ok(()),
        Err(Some(detail)) => detail,
        _ => "Failed to resolve the VCS driver for this Git command.",
    };
    Err(GitFailure::plain(operation, "vcs-route", cwd, detail))
}

fn refuse_option_like(cwd: &str, name: &str) -> Result<(), Failed> {
    if name != "-" && name.starts_with('-') {
        return Err(GitFailure::plain(
            "GitVcsDriver.switchRef",
            "git",
            cwd,
            "Ref names cannot start with '-'.",
        ));
    }
    Ok(())
}

fn is_checkout_lock_error(line: &str) -> bool {
    let Some(rest) = line
        .strip_prefix("error: ")
        .or_else(|| line.strip_prefix("fatal: "))
    else {
        return false;
    };
    let rest = if let Some(after_ref) = rest.strip_prefix("cannot lock ref '") {
        let Some((ref_name, after_close)) = after_ref.split_once("': ") else {
            return false;
        };
        if ref_name.is_empty() {
            return false;
        }
        after_close
    } else {
        rest
    };
    let Some(after_open) = rest.strip_prefix("Unable to create '") else {
        return false;
    };
    after_open
        .split_once(".lock': File exists")
        .is_some_and(|(path, _)| !path.is_empty())
}

fn checkout_detail(stderr: &str) -> &'static str {
    let reason = classify_failure(stderr);
    if reason == Some("branch_checked_out_in_worktree") {
        return "This branch is already checked out in another worktree. Use that worktree, switch its branch, or remove it first.";
    }
    for line in stderr.lines() {
        if line.starts_with(
            "error: Your local changes to the following files would be overwritten by checkout:",
        ) {
            return "Your local changes would be overwritten by switching branches. Commit, stash, or discard them, then switch again.";
        }
        if line.starts_with(
            "error: The following untracked working tree files would be overwritten by checkout:",
        ) || line.starts_with(
            "error: The following untracked working tree files would be removed by checkout:",
        ) || line.starts_with(
            "error: Updating the following directories would lose untracked files in them:",
        ) {
            return "Untracked files would be overwritten by switching branches. Commit, move, or delete them, then switch again.";
        }
        if line.starts_with("error: you need to resolve your current index first") {
            return "There are unresolved conflicts. Resolve them and finish any merge, rebase, or similar operation in progress, or abort it, then switch again.";
        }
        if is_checkout_lock_error(line) {
            return "Another Git operation or a stale lock is blocking the switch. Wait for Git to finish, or check the repository on the server, then switch again.";
        }
    }
    match reason {
        Some("push_rejected_by_remote") => {
            "The remote rejected the push. Push this branch from a terminal to see the server's message."
        }
        Some("push_rejected_non_fast_forward") => {
            "The remote has commits this branch doesn't have. Pull or rebase, then push again."
        }
        Some("config_locked") => {
            "Another Git process kept the repository's config locked. Wait for it to finish, then retry."
        }
        _ => "git checkout failed",
    }
}

/// What `git pull --ff-only` did.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Pulled {
    pub status: &'static str,
    pub ref_name: String,
    pub upstream_ref: Option<String>,
}

/// A line of `stderr` that says a local ref could not be locked.
pub(crate) fn is_ref_lock_failure(stderr: &str) -> bool {
    stderr
        .lines()
        .map(|line| line.trim().to_lowercase())
        .any(|line| {
            line.starts_with("error: cannot lock ref")
                || line.starts_with("fatal: cannot lock ref")
                || (line.starts_with("fatal: unable to create ") && line.contains(".lock"))
                || (line.starts_with("error: fetching ref ")
                    && (line.ends_with("failed: incorrect old value provided")
                        || line.ends_with("failed: reference already exists")))
        })
}

/// Node's `fetchFailureDetail`: fixed words for the failures worth naming.
/// Git's own text can echo credentials.
pub(crate) fn fetch_failure_detail(stderr: &str) -> Option<&'static str> {
    let lines: Vec<String> = stderr
        .lines()
        .map(|line| line.trim().to_lowercase())
        .collect();
    let any = |test: &dyn Fn(&str) -> bool| lines.iter().any(|line| test(line));
    if any(&|l| {
        l.starts_with("fatal: authentication failed")
            || l.starts_with("fatal: could not read username")
            || l.starts_with("fatal: could not read password")
            || l.contains(": permission denied (publickey")
    }) {
        return Some(
            "Git could not authenticate with the remote. Check Git credentials or SSH access on the server, then retry.",
        );
    }
    if any(&|l| {
        l.starts_with("could not resolve host")
            || l.starts_with("fatal: could not resolve host")
            || l.starts_with("ssh: could not resolve host")
            || (l.starts_with("fatal: unable to access ")
                && (l.contains(": could not resolve host") || l.contains(": failed to connect")))
            || (l.starts_with("ssh: connect to host ")
                && (l.contains("connection timed out")
                    || l.contains("connection refused")
                    || l.contains("network is unreachable")))
    }) {
        return Some(
            "Git could not reach the remote. Check the server's network connection and remote host, then retry.",
        );
    }
    if any(&|l| {
        l == "remote: repository not found"
            || l == "remote: repository not found."
            || (l.starts_with("fatal: repository ") && l.ends_with(" not found"))
            || (l.starts_with("fatal: ") && l.ends_with(" does not appear to be a git repository"))
    }) {
        return Some(
            "Git could not access the remote repository. Check the remote URL and repository permissions on the server.",
        );
    }
    if is_ref_lock_failure(stderr) {
        return Some(
            "Git could not update a local reference. Another Git operation or a stale lock may be blocking the fetch; check the repository on the server, then retry.",
        );
    }
    any(&|l| l.starts_with("fatal: bad object refs/")).then_some(
        "Git found a broken local ref. Check the local repository on the server for a damaged or stray ref, then retry.",
    )
}

/// Fast-forwards the current branch to its upstream.
pub fn pull_current_branch(cwd: &str) -> Result<Pulled, Failed> {
    require_repository("GitWorkflowService.pullCurrentBranch", cwd)?;
    let branch = current_branch(cwd)?;
    let spec = "@{upstream}";
    let read = git(
        "GitVcsDriver.resolveCurrentUpstream",
        cwd,
        &["rev-parse", "--symbolic-full-name", spec],
        USUAL,
    )?;
    let line = read.text().trim().to_string();
    let line = line
        .strip_prefix("refs/remotes/")
        .or_else(|| line.strip_prefix("refs/heads/"))
        .unwrap_or(&line);
    let mut upstream_ref = (!line.is_empty() && line != spec).then(|| line.to_string());
    let config = |key: &str| -> Result<Option<String>, Failed> {
        let read = git(
            "GitVcsDriver.readConfigValue",
            cwd,
            &["config", "--get", key],
            USUAL,
        )?;
        Ok(Some(read.text().trim().to_string()).filter(|value| !value.is_empty()))
    };
    // `git pull` fetches a missing tracking ref itself.
    if upstream_ref.is_none()
        && let Some(branch) = &branch
    {
        let remote = config(&format!("branch.{branch}.remote"))?;
        let merge = config(&format!("branch.{branch}.merge"))?;
        if let (Some(remote), Some(merge)) = (remote, merge) {
            let merge = merge.strip_prefix("refs/heads/").unwrap_or(&merge);
            upstream_ref = Some(if remote == "." {
                merge.to_string()
            } else {
                format!("{remote}/{merge}")
            });
        }
    }
    let refused = |detail: &str| {
        let mut failure = GitFailure::plain("GitVcsDriver.pullCurrentBranch", "git", cwd, detail);
        failure.argument_count = Some(2);
        failure
    };
    let Some(branch) = branch else {
        return Err(refused("Cannot pull from detached HEAD."));
    };
    if upstream_ref.is_none() {
        return Err(refused(
            "Current branch has no upstream configured. Push with upstream first.",
        ));
    }
    let remote = config(&format!("branch.{branch}.remote"))?;
    let head = |operation: &'static str| -> Result<String, Failed> {
        Ok(git(operation, cwd, &["rev-parse", "HEAD"], USUAL)?
            .text()
            .trim()
            .to_string())
    };
    let before = head("GitVcsDriver.pullCurrentBranch.beforeSha")?;
    // A deadline would stop Git in the middle of a checkout.
    let unlimited = Limits {
        timeout: None,
        max_bytes: 16 * 1024 * 1024,
        english: true,
    };
    let pull = |args: &[&str]| git("GitVcsDriver.pullCurrentBranch.pull", cwd, args, unlimited);
    let mut result = pull(&["pull", "--ff-only"])?;
    if !result.ok() && is_ref_lock_failure(&result.output.stderr_lossy()) {
        // Another branch's lock can fail a full fetch; retry the upstream alone.
        let merges = git(
            "GitVcsDriver.pullCurrentBranch.mergeRefs",
            cwd,
            &["config", "--get-all", &format!("branch.{branch}.merge")],
            USUAL,
        )?
        .text();
        let merges: Vec<&str> = merges
            .trim()
            .split('\n')
            .filter(|l| !l.is_empty())
            .collect();
        if let (Some(remote), [merge]) = (&remote, merges.as_slice())
            && current_branch(cwd)?.as_deref() == Some(branch.as_str())
            && head("GitVcsDriver.pullCurrentBranch.currentSha")? == before
        {
            result = pull(&["pull", "--ff-only", "--", remote, merge])?;
        }
    }
    if !result.ok() {
        let stderr = result.output.stderr_lossy();
        return Err(result.failure(Some(
            fetch_failure_detail(&stderr).unwrap_or("git pull failed"),
        )));
    }
    let after = head("GitVcsDriver.pullCurrentBranch.afterSha")?;
    Ok(Pulled {
        status: if !before.is_empty() && before == after {
            "skipped_up_to_date"
        } else {
            "pulled"
        },
        ref_name: branch,
        upstream_ref,
    })
}

/// Switches the checkout, creating a tracking branch for a remote one.
pub fn switch_ref(cwd: &str, name: &str) -> Result<Option<String>, Failed> {
    require_repository("GitWorkflowService.switchRef", cwd)?;
    checkout(cwd, name)
}

fn checkout(cwd: &str, name: &str) -> Result<Option<String>, Failed> {
    let local = ref_exists(cwd, &format!("refs/heads/{name}"))?;
    let remote = ref_exists(cwd, &format!("refs/remotes/{name}"))?;
    let remote_ref = format!("refs/remotes/{name}");
    let tracking = if remote && !local {
        let listed = git(
            "GitVcsDriver.switchRef.localTrackingBranch",
            cwd,
            &[
                "for-each-ref",
                "--format=%(refname:lstrip=2)\t%(upstream)",
                "refs/heads",
            ],
            QUICK,
        )?;
        listed.ok().then(|| listed.text()).and_then(|out| {
            out.lines().find_map(|line| {
                let (branch, upstream) = line.trim().split_once('\t')?;
                (upstream == remote_ref && !branch.is_empty()).then(|| branch.to_string())
            })
        })
    } else {
        None
    };
    let candidate = if remote && !local && tracking.is_none() {
        let listed = git(
            "GitVcsDriver.switchRef.remoteNames",
            cwd,
            &["remote"],
            QUICK,
        )?;
        let names = if listed.ok() {
            listed.text()
        } else {
            String::new()
        };
        let mut remotes: Vec<String> = names
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect();
        remotes.sort_by_key(|remote| std::cmp::Reverse(remote.len()));
        remotes
            .iter()
            .find_map(|remote| name.strip_prefix(&format!("{remote}/")))
            .or_else(|| name.split_once('/').map(|(_, branch)| branch))
            .filter(|branch| !branch.is_empty())
            .map(str::to_string)
    } else {
        None
    };
    let taken = match &candidate {
        Some(candidate) => ref_exists(cwd, &format!("refs/heads/{candidate}"))?,
        None => false,
    };
    let created = candidate.clone().filter(|_| !taken);

    let mut args: Vec<&str> = vec!["checkout"];
    if local {
        args.push(name);
    } else if let Some(created) = &created {
        args.push(created);
    } else if remote {
        match (&tracking, &candidate) {
            (Some(tracking), _) => args.push(tracking),
            (None, Some(candidate)) => {
                args.extend(["--track", "-b", candidate, &remote_ref]);
            }
            (None, None) => args.extend(["--track", name]),
        }
    } else {
        args.push(name);
    }
    refuse_option_like(cwd, args.last().copied().unwrap_or(name))?;
    // Made before the checkout; not undone if the checkout then fails.
    if let Some(created) = &created {
        checked(
            "GitVcsDriver.switchRef.createTrackingBranch",
            cwd,
            &["branch", "--no-track", "--", created, &remote_ref],
            ENGLISH,
            Some("git branch create failed"),
        )?;
        let upstream = format!("--set-upstream-to={remote_ref}");
        let track = || {
            checked(
                "GitVcsDriver.switchRef.trackRemote",
                cwd,
                &["branch", &upstream, "--", created],
                ENGLISH,
                None,
            )
        };
        let mut tracked = track();
        for _ in 0..10 {
            match &tracked {
                Err(error) if error.reason == Some("config_locked") => {
                    thread::sleep(Duration::from_millis(50));
                    tracked = track();
                }
                _ => break,
            }
        }
        if let Err(error) = tracked {
            // An untracked branch of this name would detach every later switch.
            let full = format!("refs/heads/{created}");
            let _ = git(
                "GitVcsDriver.switchRef.removeUntrackedBranch",
                cwd,
                &["update-ref", "-d", &full, &remote_ref],
                USUAL,
            );
            return Err(error);
        }
    }
    // The trailing `--` stops a stale name from turning into a path checkout.
    args.push("--");
    let waits = Limits {
        timeout: None,
        ..ENGLISH
    };
    let ran = git("GitVcsDriver.switchRef.checkout", cwd, &args, waits)?;
    if !ran.ok() {
        return Err(ran.failure(Some(checkout_detail(&ran.output.stderr_lossy()))));
    }
    let shown = checked(
        "GitVcsDriver.switchRef.currentBranch",
        cwd,
        &["branch", "--show-current"],
        USUAL,
        None,
    )?;
    Ok(Some(shown.text().trim().to_string()).filter(|name| !name.is_empty()))
}

pub fn create_ref(cwd: &str, name: &str, switch: bool) -> Result<(), Failed> {
    require_repository("GitWorkflowService.createRef", cwd)?;
    checked(
        "GitVcsDriver.createRef",
        cwd,
        &["branch", "--", name],
        Limits {
            timeout: Some(CHANGE),
            ..USUAL
        },
        Some("git branch create failed"),
    )?;
    if switch {
        checkout(cwd, name)?;
    }
    Ok(())
}

/// The fields of Node's `VcsProcess…Error` types.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessFailure {
    #[serde(rename = "_tag")]
    tag: &'static str,
    operation: &'static str,
    command: &'static str,
    cwd: String,
    argument_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    failure_kind: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stderr_length: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stderr_truncated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timeout_ms: Option<u128>,
}

pub fn init_repository(cwd: &str) -> Result<(), Box<ProcessFailure>> {
    let operation = "GitVcsDriver.initRepository";
    // From the server's own folder with `-C`, as Node starts its plain processes.
    let args = ["-C", cwd, "init"];
    let options = RunGitOptions {
        timeout: Some(CHANGE),
        max_output_bytes: 64 * 1024,
        ..RunGitOptions::new(Runner::Process, true)
    };
    let failure = |tag| ProcessFailure {
        tag,
        operation,
        command: "git",
        cwd: cwd.to_string(),
        argument_count: args.len(),
        exit_code: None,
        detail: None,
        failure_kind: None,
        stderr_length: None,
        stderr_truncated: None,
        timeout_ms: None,
    };
    match run_git_with_options(operation, Path::new("."), args, &[], None, options) {
        Ok(output) if output.code == 0 => Ok(()),
        Ok(output) => Err(Box::new(ProcessFailure {
            exit_code: Some(output.code),
            detail: Some("Process exited with a non-zero status."),
            failure_kind: Some("command-failed"),
            stderr_length: Some(output.stderr_lossy().encode_utf16().count()),
            stderr_truncated: Some(false),
            ..failure("VcsProcessExitError")
        })),
        Err(GitError::TimedOut { .. }) => Err(Box::new(ProcessFailure {
            timeout_ms: Some(CHANGE.as_millis()),
            ..failure("VcsProcessTimeoutError")
        })),
        Err(_) => Err(Box::new(failure("VcsProcessSpawnError"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_sort_as_the_root_collation_does() {
        let mut names = [
            "b", "A", "a", "B", "a-b", "a_b", "a.b", "a/b", "ab", "a1", "10", "9", "Ab", "aB",
        ];
        names.sort_by(|a, b| compare_names(a, b));
        assert_eq!(
            names,
            [
                "10", "9", "a", "A", "a_b", "a-b", "a.b", "a/b", "a1", "ab", "aB", "Ab", "b", "B"
            ]
        );
    }

    #[test]
    fn checkout_detail_explains_blocked_switches() {
        assert!(checkout_detail(
            "error: Your local changes to the following files would be overwritten by checkout:\n\ta.txt"
        )
        .contains("Commit, stash, or discard"));
        assert!(checkout_detail(
            "error: The following untracked working tree files would be overwritten by checkout:\n\tb.txt"
        )
        .contains("Untracked files"));
        assert!(
            checkout_detail("error: you need to resolve your current index first")
                .contains("unresolved conflicts")
        );
        assert!(
            checkout_detail("fatal: Unable to create '/repo/.git/index.lock': File exists.")
                .contains("stale lock")
        );
        assert!(checkout_detail(
            "error: cannot lock ref 'refs/heads/main': Unable to create '/repo/.git/refs/heads/main.lock': File exists."
        )
        .contains("stale lock"));
        assert!(
            checkout_detail("fatal: 'feature' is already used by worktree at '/other'")
                .contains("another worktree")
        );
        assert_eq!(
            checkout_detail("fatal: something else"),
            "git checkout failed"
        );
    }
}
