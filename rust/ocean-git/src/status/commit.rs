//! Staging and committing as Node's `GitVcsDriver`: the message is written from
//! a scratch index, a refused commit puts the staged files back, and Git's trace
//! file tells which hook is running.

use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use serde_json::Value;

use super::{
    copy_index_file, git_at_least, read_empty_tree_hash, review::collapse_binary_patches, utf16_len,
};
use crate::{
    refs::{self, Failed, GitFailure, classify_failure, driver_failure, reason_detail},
    runner::{GitOutput, RunGitOptions, Runner, run_git_with_options},
    win_path,
};

const PREPARED_PATCH_MAX_BYTES: usize = 49_000;
const METADATA_MAX_BYTES: usize = 16 * 1024 * 1024;
const COMMIT_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const UNBOUNDED: usize = usize::MAX;
const TRUNCATED: &str = "\n\n[truncated]";

/// Told what a commit's hooks do, in the order it happens.
pub trait CommitProgress: Sync {
    /// `stream` is `stdout` or `stderr`.
    fn output(&self, stream: &str, text: &str);
    fn hook_started(&self, name: &str);
    fn hook_finished(&self, name: &str, exit_code: Option<i64>, duration_ms: u64, nested: bool);
}

/// One command of a commit or a push.
#[derive(Clone, Copy)]
pub struct Call<'a> {
    pub operation: &'a str,
    pub cwd: &'a str,
    pub args: &'a [&'a str],
    pub env: &'a [(&'a str, &'a str)],
    pub stdin: Option<&'a [u8]>,
    pub max_bytes: usize,
    pub cut: bool,
    pub timeout: Option<Duration>,
    pub english: bool,
    pub cancel: Option<&'a AtomicBool>,
    pub on_out: Option<&'a (dyn Fn(&str) + Sync)>,
    pub on_err: Option<&'a (dyn Fn(&str) + Sync)>,
}

impl<'a> Call<'a> {
    pub fn new(operation: &'a str, cwd: &'a str, args: &'a [&'a str]) -> Self {
        Self {
            operation,
            cwd,
            args,
            env: &[],
            stdin: None,
            max_bytes: 1_000_000,
            cut: false,
            timeout: Some(Duration::from_secs(30)),
            english: false,
            cancel: None,
            on_out: None,
            on_err: None,
        }
    }

    pub fn env(mut self, env: &'a [(&'a str, &'a str)]) -> Self {
        self.env = env;
        self
    }

    pub fn stdin(mut self, stdin: Option<&'a [u8]>) -> Self {
        self.stdin = stdin;
        self
    }

    pub fn limit(mut self, max_bytes: usize) -> Self {
        self.max_bytes = max_bytes;
        self
    }

    /// Whatever the exit code, for the caller to read.
    pub fn answer(&self) -> Result<GitOutput, Failed> {
        let mut env: Vec<(&str, &std::ffi::OsStr)> = self
            .env
            .iter()
            .map(|(key, value)| (*key, std::ffi::OsStr::new(*value)))
            .collect();
        if self.english {
            env.push(("LANGUAGE", std::ffi::OsStr::new("C")));
        }
        let options = RunGitOptions {
            max_output_bytes: self.max_bytes,
            cut_at_limit: self.cut,
            timeout: self.timeout,
            cancel: self.cancel,
            on_line: self.on_err,
            on_out_line: self.on_out,
            ..RunGitOptions::new(Runner::Driver, true)
        };
        run_git_with_options(
            self.operation,
            Path::new(self.cwd),
            self.args.iter().copied(),
            &env,
            self.stdin,
            options,
        )
        .map_err(|error| driver_failure(self.operation, self.cwd, self.args.len(), &error))
    }

    /// What Node reports for a command that exited as `output` did.
    pub fn failure(
        &self,
        output: &GitOutput,
        reason: Option<&'static str>,
        detail: &str,
    ) -> Failed {
        Box::new(GitFailure {
            operation: self.operation.to_string(),
            command: "git".to_string(),
            cwd: self.cwd.to_string(),
            argument_count: Some(self.args.len()),
            exit_code: Some(output.code),
            stdout_length: Some(utf16_len(&output.stdout_lossy())),
            stderr_length: Some(utf16_len(&output.stderr_lossy())),
            reason,
            detail: detail.to_string(),
        })
    }

    pub fn classified(&self, output: &GitOutput) -> Failed {
        let reason = classify_failure(&output.stderr_lossy());
        self.failure(output, reason, reason_detail(reason))
    }

    pub fn run(&self) -> Result<GitOutput, Failed> {
        let output = self.answer()?;
        if output.code != 0 {
            return Err(self.classified(&output));
        }
        Ok(output)
    }

    pub fn stdout(&self) -> Result<String, Failed> {
        let output = self.run()?;
        let mut text = output.stdout_lossy();
        if output.truncated {
            text.push_str(TRUNCATED);
        }
        Ok(text)
    }
}

fn plain(operation: &str, command: &str, cwd: &str, detail: impl Into<String>) -> Failed {
    GitFailure::plain(operation, command, cwd, detail)
}

/// A folder of this process, removed with it.
pub(super) struct Scratch(pub PathBuf);

impl Scratch {
    pub fn within(base: &Path, prefix: &str) -> std::io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let path = base.join(format!(
                "{prefix}{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
    }

    pub fn file(&self, name: &str) -> String {
        self.0.join(name).to_string_lossy().into_owned()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn physical(cwd: &str) -> String {
    win_path::real_path(cwd).unwrap_or_else(|| cwd.to_string())
}

fn exists(base: &str, value: &str) -> bool {
    Path::new(&win_path::resolve(base, value)).exists()
}

fn without_final_newline(mut text: String) -> String {
    if text.ends_with('\n') {
        text.pop();
    }
    text
}

fn git_path(operation: &str, cwd: &str, name: &str) -> Result<String, Failed> {
    Ok(without_final_newline(
        Call::new(operation, cwd, &["rev-parse", "--git-path", name]).stdout()?,
    ))
}

/// Status paths are repository-relative, while `cwd` can be a subdirectory.
struct Pathspecs {
    args: Vec<String>,
    stdin: Option<Vec<u8>>,
}

fn pathspecs(files: &[String], from_stdin: bool) -> Pathspecs {
    let specs = files.iter().map(|file| format!(":(top,literal){file}"));
    if from_stdin {
        let mut stdin = Vec::new();
        for spec in specs {
            stdin.extend_from_slice(spec.as_bytes());
            stdin.push(0);
        }
        Pathspecs {
            args: vec![
                "--pathspec-from-file=-".into(),
                "--pathspec-file-nul".into(),
            ],
            stdin: Some(stdin),
        }
    } else {
        Pathspecs {
            args: std::iter::once("--".to_string()).chain(specs).collect(),
            stdin: None,
        }
    }
}

fn joined<'a>(before: &[&'a str], after: &'a [String]) -> Vec<&'a str> {
    before
        .iter()
        .copied()
        .chain(after.iter().map(String::as_str))
        .collect()
}

/// The paths of `ls-files --stage -z`, each with all its records, in order.
fn index_entries(stdout: &str) -> Vec<(String, String)> {
    let mut entries: Vec<(String, String)> = Vec::new();
    let mut at: HashMap<String, usize> = HashMap::new();
    for record in stdout.split('\0') {
        let Some((_, file)) = record.split_once('\t') else {
            continue;
        };
        let index = *at.entry(file.to_string()).or_insert_with(|| {
            entries.push((file.to_string(), String::new()));
            entries.len() - 1
        });
        entries[index].1.push_str(record);
        entries[index].1.push('\0');
    }
    entries
}

/// `conflict-marker-size`, or Git's 7.
fn marker_size(attribute: Option<&str>) -> usize {
    let value = attribute.unwrap_or_default();
    let digits: String = value
        .chars()
        .enumerate()
        .take_while(|(at, c)| c.is_ascii_digit() || (*at == 0 && matches!(c, '+' | '-')))
        .map(|(_, c)| c)
        .collect();
    match digits.parse::<i64>() {
        #[allow(clippy::cast_possible_truncation)]
        Ok(long) if (long as i32) > 0 => (long as i32) as usize,
        _ => 7,
    }
}

/// Whether the lines `ours` gained hold both ends of a conflict.
fn has_conflict(added: &str, size: usize) -> bool {
    let (mut open, mut close) = (false, false);
    for line in added.split('\n') {
        let Some(rest) = line.strip_prefix('~') else {
            continue;
        };
        let Some(first) = rest.chars().next().filter(|c| matches!(c, '<' | '>')) else {
            continue;
        };
        let run = rest.chars().take_while(|c| *c == first).count();
        // The line must go on after the run; at the very end nothing follows.
        let followed = match rest[run..].chars().next() {
            Some(next) => matches!(next, ' ' | '\t' | '\r'),
            None => added.ends_with('\n') || !added.ends_with(line),
        };
        if run != size || !followed {
            continue;
        }
        if first == '<' {
            open = true;
        } else {
            close = true;
        }
    }
    open && close
}

/// What a commit of some files was limited to.
struct Selection {
    paths: Pathspecs,
    files: Vec<String>,
    from_stdin: bool,
}

const SCRATCH_INDEX_CONFIG: [&str; 4] = [
    "-c",
    "core.splitIndex=false",
    "-c",
    "splitIndex.sharedIndexExpire=never",
];

fn staged_ignored(
    cwd: &str,
    files: &[String],
    env: &[(&str, &str)],
) -> Result<Vec<(String, String)>, Failed> {
    // ls-files takes no pathspecs on stdin; stay well below Windows' command-line limit.
    let mut chunks: Vec<Vec<String>> = Vec::new();
    let mut length = 0;
    for file in files {
        let spec = format!(":(top,literal){file}");
        let units = utf16_len(&spec);
        match chunks.last_mut() {
            Some(chunk) if length + units <= 8_000 => {
                length += units + 1;
                chunk.push(spec);
            }
            _ => {
                length = units;
                chunks.push(vec![spec]);
            }
        }
    }
    let mut outputs = String::new();
    for chunk in chunks {
        let args = joined(
            &[
                "ls-files",
                "--cached",
                "--ignored",
                "--exclude-standard",
                "--stage",
                "--full-name",
                "-z",
                "--",
            ],
            &chunk,
        );
        outputs.push_str(
            &Call::new("GitVcsDriver.commit.stagedIgnored", cwd, &args)
                .env(env)
                .limit(UNBOUNDED)
                .stdout()?,
        );
    }
    Ok(index_entries(&outputs)
        .into_iter()
        .filter(|(_, record)| {
            // Unmerged paths carry stages 1 to 3, not one force-added entry.
            record.find('\0') == Some(record.len() - 1)
                && record
                    .split('\t')
                    .next()
                    .is_some_and(|meta| meta.ends_with(" 0"))
        })
        .collect())
}

fn in_progress_operation(cwd: &str) -> Result<Option<&'static str>, Failed> {
    const HEADS: [(&str, &str); 4] = [
        ("MERGE_HEAD", "merge"),
        ("CHERRY_PICK_HEAD", "cherry-pick"),
        ("REVERT_HEAD", "revert"),
        // A conflicted multi-commit `cherry-pick --no-commit` writes only this.
        ("sequencer", "cherry-pick or revert"),
    ];
    let read = |names: &[&str]| -> Result<String, Failed> {
        let mut args = vec!["rev-parse"];
        for name in names {
            args.extend(["--git-path", name]);
        }
        Ok(without_final_newline(
            Call::new("GitVcsDriver.commit.mergeHead", cwd, &args).stdout()?,
        ))
    };
    let names = HEADS.map(|(head, _)| head);
    let together = read(&names)?;
    let mut paths: Vec<String> = together.split('\n').map(str::to_string).collect();
    if paths.len() != HEADS.len() || paths.iter().any(String::is_empty) {
        paths = names
            .iter()
            .map(|name| read(&[name]))
            .collect::<Result<_, _>>()?;
    }
    let base = physical(cwd);
    for (index, (head, operation)) in HEADS.into_iter().enumerate() {
        if exists(&base, &paths[index]) {
            return Ok(Some(operation));
        }
        // Reftable keeps these two as refs with no file under .git.
        if !matches!(head, "CHERRY_PICK_HEAD" | "REVERT_HEAD") {
            continue;
        }
        let answer = Call::new(
            "GitVcsDriver.commit.operationRef",
            cwd,
            &[
                "-c",
                "core.warnAmbiguousRefs=false",
                "rev-parse",
                "--verify",
                "--quiet",
                "--symbolic-full-name",
                head,
            ],
        )
        .answer()?;
        if answer.stdout_lossy().trim() == head {
            return Ok(Some(operation));
        }
    }
    Ok(None)
}

/// Stages the chosen files, or everything.
fn stage(
    cwd: &str,
    files: Option<&[String]>,
    env: &[(&str, &str)],
) -> Result<Option<Selection>, Failed> {
    let config: &[&str] = if env.is_empty() {
        &[]
    } else {
        &SCRATCH_INDEX_CONFIG
    };
    let with_config = |args: &[&'static str]| -> Vec<&str> {
        config.iter().copied().chain(args.iter().copied()).collect()
    };
    let Some(files) = files.filter(|files| !files.is_empty()) else {
        refuse_conflict_markers(cwd, env)?;
        let args = with_config(&["add", "-A"]);
        Call::new("GitVcsDriver.commit.addAll", cwd, &args)
            .env(env)
            .run()?;
        return Ok(None);
    };
    let from_stdin = git_at_least(cwd, 25);
    let selection = pathspecs(files, from_stdin);
    let ignored;
    if env.is_empty() {
        let in_progress = in_progress_operation(cwd)?;
        // Like git commit --only, refuse before reset can discard their state.
        if let Some(operation) = in_progress {
            return Err(plain(
                "GitVcsDriver.commit",
                "git commit",
                cwd,
                format!(
                    "Cannot commit selected files during a {operation}. Commit all files to finish the {operation}."
                ),
            ));
        }
        ignored = staged_ignored(cwd, files, env)?;
        // A deletion already staged no longer matches git add unless its entry is back.
        let args = joined(&["reset", "--quiet"], &selection.args);
        Call::new("GitVcsDriver.commit.reset", cwd, &args)
            .stdin(selection.stdin.as_deref())
            .run()?;
    } else {
        ignored = staged_ignored(cwd, files, env)?;
        let head = Call::new(
            "GitVcsDriver.prepareCommitContext.head",
            cwd,
            &["rev-parse", "--verify", "--quiet", "HEAD"],
        )
        .answer()?;
        let mut args = with_config(&["read-tree"]);
        args.push(if head.code == 0 { "HEAD" } else { "--empty" });
        Call::new("GitVcsDriver.prepareCommitContext.readTree", cwd, &args)
            .env(env)
            .run()?;
    }
    if !ignored.is_empty() {
        let records: String = ignored.iter().map(|(_, record)| record.as_str()).collect();
        let args = with_config(&["update-index", "-z", "--index-info"]);
        Call::new("GitVcsDriver.commit.restoreStagedIgnored", cwd, &args)
            .env(env)
            .stdin(Some(records.as_bytes()))
            .run()?;
        let paths: Vec<String> = ignored.iter().map(|(path, _)| path.clone()).collect();
        let specs = pathspecs(&paths, from_stdin);
        let args = joined(&with_config(&["add", "-u"]), &specs.args);
        Call::new("GitVcsDriver.commit.addSelectedIgnored", cwd, &args)
            .env(env)
            .stdin(specs.stdin.as_deref())
            .run()?;
    }
    let remaining: Vec<String> = files
        .iter()
        .filter(|file| !ignored.iter().any(|(path, _)| path == *file))
        .cloned()
        .collect();
    if !remaining.is_empty() {
        let specs = pathspecs(&remaining, from_stdin);
        let args = joined(&with_config(&["add", "-A"]), &specs.args);
        Call::new("GitVcsDriver.commit.addSelected", cwd, &args)
            .env(env)
            .stdin(specs.stdin.as_deref())
            .run()?;
    }
    Ok(Some(Selection {
        paths: selection,
        files: files.to_vec(),
        from_stdin,
    }))
}

/// `add -A` marks unmerged paths resolved, so one that still has markers stops it.
fn refuse_conflict_markers(cwd: &str, env: &[(&str, &str)]) -> Result<(), Failed> {
    let unmerged = Call::new(
        "GitVcsDriver.commit.unmergedPaths",
        cwd,
        &[
            "-c",
            "diff.relative=false",
            "diff",
            "--name-only",
            "--diff-filter=U",
            "-z",
        ],
    )
    .env(env)
    .stdout()?;
    let unmerged: Vec<&str> = unmerged
        .split('\0')
        .filter(|file| !file.is_empty())
        .collect();
    if unmerged.is_empty() {
        return Ok(());
    }
    const OPERATION: &str = "GitVcsDriver.commit.conflictMarkers";
    let root = without_final_newline(
        Call::new(OPERATION, cwd, &["rev-parse", "--show-toplevel"]).stdout()?,
    );
    let stdin = format!("{}\0", unmerged.join("\0"));
    let attributes = Call::new(
        OPERATION,
        &root,
        &["check-attr", "-z", "--stdin", "conflict-marker-size"],
    )
    .env(env)
    .stdin(Some(stdin.as_bytes()))
    .limit(UNBOUNDED)
    .stdout()?;
    let attributes: Vec<&str> = attributes.split('\0').collect();
    let mut conflicted = Vec::new();
    for (index, file) in unmerged.iter().enumerate() {
        let spec = format!(":(top,literal){file}");
        let added = Call::new(
            OPERATION,
            cwd,
            &[
                "-c",
                "diff.relative=false",
                "diff",
                "--ours",
                "--text",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "--submodule=short",
                "--unified=0",
                "--output-indicator-new=~",
                "--",
                &spec,
            ],
        )
        .env(env)
        .limit(UNBOUNDED)
        .stdout()
        .map_err(|_| {
            plain(
                OPERATION,
                "git commit",
                cwd,
                format!("Could not check {file} for conflict markers."),
            )
        })?;
        if has_conflict(&added, marker_size(attributes.get(index * 3 + 2).copied())) {
            conflicted.push(*file);
        }
    }
    if conflicted.is_empty() {
        return Ok(());
    }
    Err(plain(
        "GitVcsDriver.commit",
        "git commit",
        cwd,
        format!(
            "Cannot commit with unresolved merge conflicts in {}. Resolve them, then commit.",
            conflicted.join(", ")
        ),
    ))
}

const COMMIT_DIFF: [&str; 7] = [
    "-c",
    "diff.relative=false",
    "diff",
    "--no-ext-diff",
    "--no-textconv",
    "--ignore-submodules=none",
    "--cached",
];

fn commit_diff(after: &[&'static str]) -> Vec<&'static str> {
    COMMIT_DIFF.iter().chain(after).copied().collect()
}

/// What a commit message is written from.
pub struct CommitContext {
    pub staged_summary: String,
    pub staged_patch: String,
}

/// The changes a commit of `files` would record, read through a scratch index
/// and object folder so nothing is left behind. `None` when there are none.
pub fn prepare_commit_context(
    cwd: &str,
    files: Option<&[String]>,
    include_patch: bool,
) -> Result<Option<CommitContext>, Failed> {
    const OPERATION: &str = "GitVcsDriver.prepareCommitContext";
    let failed = || {
        plain(
            OPERATION,
            "git",
            cwd,
            "Failed to prepare the temporary commit index.",
        )
    };
    let read = |names: &[&str]| -> Result<String, Failed> {
        let mut args = vec!["rev-parse"];
        for name in names {
            args.extend(["--git-path", name]);
        }
        Ok(without_final_newline(
            Call::new("GitVcsDriver.prepareCommitContext.gitPaths", cwd, &args).stdout()?,
        ))
    };
    let together = read(&["index", "objects"])?;
    let paths: Vec<&str> = together.split('\n').collect();
    let (index, objects) = match paths[..] {
        [index, objects] if !index.is_empty() && !objects.is_empty() => {
            (index.to_string(), objects.to_string())
        }
        _ => (read(&["index"])?, read(&["objects"])?),
    };
    let base = physical(cwd);
    let index_path = win_path::resolve(&base, &index);
    let scratch =
        Scratch::within(&std::env::temp_dir(), "ocean-commit-index-").map_err(|_| failed())?;
    let temp_index = scratch.file("index");
    let counted = Call::new(
        "GitVcsDriver.prepareCommitContext.alternates",
        cwd,
        &["count-objects", "-v"],
    )
    .stdout()?;
    let temp_objects = scratch.file("objects");
    fs::create_dir(&temp_objects).map_err(|_| failed())?;
    let quoted = |entry: &str| {
        if entry.starts_with('"') {
            entry.to_string()
        } else {
            format!("\"{}\"", entry.replace('\\', "\\\\").replace('"', "\\\""))
        }
    };
    let alternates = std::iter::once(win_path::resolve(&base, &objects))
        .chain(
            counted
                .split('\n')
                .filter_map(|line| line.strip_prefix("alternate: ").map(str::to_string)),
        )
        .map(|entry| quoted(&entry))
        .collect::<Vec<_>>()
        .join(if cfg!(windows) { ";" } else { ":" });
    let env = [
        ("GIT_INDEX_FILE", temp_index.as_str()),
        ("GIT_OBJECT_DIRECTORY", temp_objects.as_str()),
        ("GIT_ALTERNATE_OBJECT_DIRECTORIES", alternates.as_str()),
    ];
    let config_args = |after: &[&'static str]| -> Vec<&'static str> {
        SCRATCH_INDEX_CONFIG.iter().chain(after).copied().collect()
    };
    if Path::new(&index_path).exists() {
        copy_index_file(&index_path, &temp_index)?;
        let args = config_args(&["update-index", "--no-split-index"]);
        Call::new(
            "GitVcsDriver.prepareCommitContext.expandSplitIndex",
            cwd,
            &args,
        )
        .env(&env)
        .run()?;
    } else {
        let args = config_args(&["read-tree", "--empty"]);
        Call::new("GitVcsDriver.prepareCommitContext.emptyIndex", cwd, &args)
            .env(&env)
            .run()?;
    }
    stage(cwd, files, &env)?;

    let args = commit_diff(&["--name-status"]);
    let summary = Call::new(
        "GitVcsDriver.prepareCommitContext.stagedSummary",
        cwd,
        &args,
    )
    .env(&env)
    .limit(METADATA_MAX_BYTES)
    .stdout()?
    .trim()
    .to_string();
    if summary.is_empty() {
        // Like git commit, a merge resolved to HEAD's tree still records its merge commit.
        let merge_head = git_path(
            "GitVcsDriver.prepareCommitContext.mergeHead",
            cwd,
            "MERGE_HEAD",
        )?;
        if !exists(&base, merge_head.trim()) {
            return Ok(None);
        }
    }
    if !include_patch {
        return Ok(Some(CommitContext {
            staged_summary: summary,
            staged_patch: String::new(),
        }));
    }
    let args = commit_diff(&["--no-color", "--patch", "--minimal"]);
    let mut call = Call::new("GitVcsDriver.prepareCommitContext.stagedPatch", cwd, &args)
        .env(&env)
        .limit(PREPARED_PATCH_MAX_BYTES);
    call.cut = true;
    Ok(Some(CommitContext {
        staged_summary: summary,
        staged_patch: collapse_binary_patches(&call.stdout()?),
    }))
}

fn read_head(operation: &str, cwd: &str) -> Result<String, Failed> {
    Ok(Call::new(
        operation,
        cwd,
        &["rev-parse", "--verify", "--quiet", "HEAD"],
    )
    .answer()?
    .stdout_lossy()
    .trim()
    .to_string())
}

/// The index as it was before a commit staged into it.
struct IndexSnapshot {
    scratch: Scratch,
    index: String,
    head: String,
    root: String,
    staged: Option<Vec<(String, String)>>,
}

impl IndexSnapshot {
    const OPERATION: &'static str = "GitVcsDriver.commit.snapshotIndex";

    fn take(cwd: &str) -> Result<Self, Failed> {
        let failed = || {
            plain(
                Self::OPERATION,
                "git commit",
                cwd,
                "Could not save the Git index before staging the commit.",
            )
        };
        let location = git_path(Self::OPERATION, cwd, "index")?;
        let link = win_path::resolve(&physical(cwd), &location);
        let has_index = Path::new(&link).exists();
        let index = if has_index {
            win_path::real_path(&link).ok_or_else(failed)?
        } else {
            let folder = win_path::real_path(&win_path::dirname(&link)).ok_or_else(failed)?;
            win_path::resolve(&folder, &win_path::basename(&link))
        };
        let scratch = Scratch::within(Path::new(&win_path::dirname(&index)), "ocean-commit-index-")
            .map_err(|_| failed())?;
        let backup = scratch.file("index");
        let env = [("GIT_INDEX_FILE", backup.as_str())];
        if has_index {
            copy_index_file(&index, &backup)?;
        } else {
            Call::new(Self::OPERATION, cwd, &["read-tree", "--empty"])
                .env(&env)
                .run()?;
        }
        // A split index only points at its shared base, which staging may expire.
        Call::new(
            Self::OPERATION,
            cwd,
            &[
                "-c",
                "core.splitIndex=false",
                "update-index",
                "--no-split-index",
            ],
        )
        .env(&env)
        .run()?;
        let head = read_head(Self::OPERATION, cwd)?;
        let root = without_final_newline(
            Call::new(Self::OPERATION, cwd, &["rev-parse", "--show-toplevel"]).stdout()?,
        );
        Ok(Self {
            scratch,
            index,
            head,
            root,
            staged: None,
        })
    }

    fn entries(&self) -> Result<Vec<(String, String)>, Failed> {
        Ok(index_entries(
            &Call::new(Self::OPERATION, &self.root, &["ls-files", "--stage", "-z"])
                .limit(UNBOUNDED)
                .stdout()?,
        ))
    }

    /// Puts the index back. A failure here leaves the commit's own to report.
    fn restore(&self, cwd: &str) {
        let lock = format!("{}.lock", self.index);
        if fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock)
            .is_err()
        {
            return;
        }
        let _ = self.restore_locked(cwd);
        let _ = fs::remove_file(lock);
    }

    fn restore_locked(&self, cwd: &str) -> Result<(), Failed> {
        // The index belongs to whatever is checked out now; an old one would undo a switch.
        if read_head(Self::OPERATION, cwd)? != self.head {
            return Ok(());
        }
        let backup = self.scratch.file("index");
        if let Some(staged) = &self.staged {
            // Git unlocks the index while pre-commit runs. Keep what others staged meanwhile.
            let current = self.entries()?;
            let now: HashMap<&str, &str> = current
                .iter()
                .map(|(file, records)| (file.as_str(), records.as_str()))
                .collect();
            let then: HashMap<&str, &str> = staged
                .iter()
                .map(|(file, records)| (file.as_str(), records.as_str()))
                .collect();
            let mut records = String::new();
            let mut seen = HashSet::new();
            for (file, _) in staged.iter().chain(&current) {
                if !seen.insert(file.as_str()) {
                    continue;
                }
                let entry = now.get(file.as_str());
                let before = then.get(file.as_str());
                if entry == before {
                    continue;
                }
                // Mode 0 removes the path; any full-length object id is accepted with it.
                let object = entry
                    .or(before)
                    .and_then(|record| record.split(' ').nth(1))
                    .unwrap_or_default();
                records.push_str(&format!("0 {object}\t{file}\0"));
                records.push_str(entry.copied().unwrap_or_default());
            }
            if !records.is_empty() {
                Call::new(
                    Self::OPERATION,
                    &self.root,
                    &[
                        "-c",
                        "core.splitIndex=false",
                        "update-index",
                        "-z",
                        "--index-info",
                    ],
                )
                .env(&[("GIT_INDEX_FILE", backup.as_str())])
                .stdin(Some(records.as_bytes()))
                .run()?;
            }
        }
        fs::rename(&backup, &self.index).map_err(|_| {
            plain(
                Self::OPERATION,
                "git commit",
                cwd,
                "Could not restore the Git index.",
            )
        })
    }
}

/// Runs `update` on a copy of the index while holding its lock, then installs it.
fn with_locked_index(
    cwd: &str,
    update: impl FnOnce(&[(&str, &str)]) -> Result<bool, Failed>,
) -> Result<bool, Failed> {
    const OPERATION: &str = "GitVcsDriver.commit.syncSelectedIndex";
    let failed = || {
        plain(
            OPERATION,
            "git reset",
            cwd,
            "Could not lock or update the Git index after the partial commit.",
        )
    };
    let location = git_path(OPERATION, cwd, "index")?;
    let index =
        win_path::real_path(&win_path::resolve(&physical(cwd), &location)).ok_or_else(failed)?;
    let scratch = Scratch::within(Path::new(&win_path::dirname(&index)), "ocean-commit-index-")
        .map_err(|_| failed())?;
    let copy = scratch.file("index");
    let lock = format!("{index}.lock");
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock)
        .map_err(|_| failed())?;
    let done = (|| {
        copy_index_file(&index, &copy)?;
        let sync_failed = update(&[("GIT_INDEX_FILE", copy.as_str())])?;
        fs::rename(&copy, &index).map_err(|_| failed())?;
        Ok(sync_failed)
    })();
    let _ = fs::remove_file(lock);
    done
}

fn null_paths(output: &GitOutput) -> Vec<String> {
    let text = output.stdout_lossy();
    let mut parts: Vec<&str> = text.split('\0').collect();
    if output.truncated && parts.last().is_some_and(|last| !last.is_empty()) {
        parts.pop();
    }
    parts
        .into_iter()
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect()
}

fn parents(file: &str) -> impl Iterator<Item = &str> {
    file.rmatch_indices('/')
        .filter(|(at, _)| *at > 0)
        .map(move |(at, _)| &file[..at])
}

/// Brings the real index up to a commit of some files. `true` when it could
/// only partly do so.
fn sync_selected_index(
    cwd: &str,
    selection: &Selection,
    created: Option<&str>,
    commit: &str,
    parent: Option<&str>,
) -> Result<bool, Failed> {
    const OPERATION: &str = "GitVcsDriver.commit.syncSelectedIndex";
    let reset = |paths: &Pathspecs, env: &[(&str, &str)]| -> Result<(), Failed> {
        // The real index still references its shared base until the copy is published.
        let before: &[&str] = if env.is_empty() {
            &["reset", "--quiet", "HEAD"]
        } else {
            &[
                "-c",
                "splitIndex.sharedIndexExpire=never",
                "reset",
                "--quiet",
                "HEAD",
            ]
        };
        let args = joined(before, &paths.args);
        Call::new(OPERATION, cwd, &args)
            .env(env)
            .stdin(paths.stdin.as_deref())
            .run()?;
        Ok(())
    };
    let Some(_) = created else {
        reset(&selection.paths, &[])?;
        return Ok(false);
    };
    let base = match parent {
        Some(parent) => parent.to_string(),
        None => read_empty_tree_hash(cwd)?,
    };
    // `--only` commits from the hook's temporary index. Entries left out that
    // already differed from the parent in the real index are kept.
    let names = |operation: &str, args: &[&str], env: &[(&str, &str)]| {
        let mut call = Call::new(operation, cwd, args)
            .env(env)
            .limit(METADATA_MAX_BYTES);
        call.cut = true;
        call.run()
    };
    let between = |from: &str, to: Option<&str>, cached: bool| -> Vec<String> {
        let diff: &[&str] = if cached {
            &COMMIT_DIFF
        } else {
            &COMMIT_DIFF[..6]
        };
        diff.iter()
            .copied()
            .chain(["--name-only", "--no-renames", "-z", from])
            .chain(to)
            .chain(["--"])
            .map(str::to_string)
            .collect()
    };
    let args = between(&base, Some(commit), false);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let committed = names("GitVcsDriver.commit.committedPaths", &args, &[])?;
    let selected: HashSet<&str> = selection.files.iter().map(String::as_str).collect();
    let is_selected = |file: &str| {
        selected.contains(file) || parents(file).any(|parent| selected.contains(parent))
    };
    let extra: Vec<String> = null_paths(&committed)
        .into_iter()
        .filter(|file| !is_selected(file))
        .collect();
    if extra.is_empty() {
        reset(&selection.paths, &[])?;
        return Ok(committed.truncated);
    }
    let partly = with_locked_index(cwd, |env| {
        let current = Call::new(
            "GitVcsDriver.commit.checkHead",
            cwd,
            &["rev-parse", "--verify", "HEAD"],
        )
        .stdout()?
        .trim()
        .to_string();
        let mut advanced = Vec::new();
        if current != commit {
            let ancestry = Call::new(
                "GitVcsDriver.commit.checkAncestry",
                cwd,
                &["merge-base", "--is-ancestor", commit, &current],
            )
            .answer()?;
            if ancestry.code != 0 {
                reset(&selection.paths, env)?;
                return Ok(false);
            }
            let args = between(commit, Some(&current), false);
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let found = names("GitVcsDriver.commit.advancedPaths", &args, &[])?;
            if found.truncated {
                reset(&selection.paths, env)?;
                return Ok(true);
            }
            advanced = null_paths(&found);
        }
        let args = between(&base, None, true);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let staged = names("GitVcsDriver.commit.stagedPaths", &args, env)?;
        if staged.truncated {
            reset(&selection.paths, env)?;
            return Ok(true);
        }
        let excluded: HashSet<String> = null_paths(&staged)
            .into_iter()
            .filter(|file| !is_selected(file))
            .chain(advanced)
            .collect();
        let excluded_folders: HashSet<&str> =
            excluded.iter().flat_map(|file| parents(file)).collect();
        // A hook can replace a folder with a file, or the other way round.
        let safe = extra.iter().filter(|file| {
            !excluded.contains(*file)
                && !excluded_folders.contains(file.as_str())
                && !parents(file).any(|parent| excluded.contains(parent))
        });
        let all: Vec<String> = selection.files.iter().chain(safe).cloned().collect();
        reset(&pathspecs(&all, selection.from_stdin), env)?;
        Ok(false)
    })?;
    Ok(committed.truncated || partly)
}

/// Which hook runs, from Git's Trace2 events.
pub(super) struct HookTrace {
    path: String,
    scratch: Scratch,
    state: Mutex<TraceState>,
}

#[derive(Default)]
struct TraceState {
    read: u64,
    remainder: Vec<u8>,
    running: HashMap<String, (String, Instant, Option<String>, bool)>,
    seen: HashSet<String>,
}

impl HookTrace {
    pub fn new() -> std::io::Result<Self> {
        let scratch = Scratch::within(&std::env::temp_dir(), "ocean-git-trace2-")?;
        let path = scratch.file("events.json");
        fs::write(&path, b"")?;
        Ok(Self {
            path,
            scratch,
            state: Mutex::default(),
        })
    }

    /// The file Git is to write its events to.
    pub fn target(&self) -> &str {
        debug_assert!(self.scratch.0.exists());
        &self.path
    }

    /// Reports the hooks that started or ended since the last look.
    pub fn drain(&self, progress: &dyn CommitProgress) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let Ok(mut file) = fs::File::open(&self.path) else {
            return;
        };
        if file.seek(SeekFrom::Start(state.read)).is_err() {
            return;
        }
        let mut appended = Vec::new();
        let Ok(count) = file.read_to_end(&mut appended) else {
            return;
        };
        state.read += count as u64;
        let mut combined = std::mem::take(&mut state.remainder);
        combined.extend(appended);
        let mut lines: Vec<&[u8]> = combined.split(|byte| *byte == b'\n').collect();
        state.remainder = lines.pop().unwrap_or_default().to_vec();
        for line in lines {
            handle(&mut state, line, progress);
        }
    }
}

fn handle(state: &mut TraceState, line: &[u8], progress: &dyn CommitProgress) {
    let Ok(record) = serde_json::from_slice::<Value>(line) else {
        return;
    };
    let sid = record["sid"].as_str().map(str::to_string);
    if let Some(sid) = &sid {
        state.seen.insert(sid.clone());
    }
    let named = record["hook_name"]
        .as_str()
        .map(str::trim)
        .filter(|name| !name.is_empty());
    // Nested Git processes share the file but reuse child ids in their own sessions.
    let key = match &record["child_id"] {
        Value::Number(id) => Some(id.to_string()),
        Value::String(id) => Some(id.clone()),
        _ => None,
    }
    .map(|id| match &sid {
        Some(sid) => format!("{sid}\n{id}"),
        None => id,
    })
    .or_else(|| named.map(str::to_string));
    let Some(key) = key else { return };
    let name = named
        .map(str::to_string)
        .or_else(|| state.running.get(&key).map(|started| started.0.clone()));
    let Some(name) = name else { return };
    match record["event"].as_str() {
        Some("child_start") if record["child_class"] == "hook" => {
            // Nested when its session descends from one seen, or another
            // session's hook is still running.
            let nested = sid.as_deref().is_some_and(|sid| {
                state.seen.iter().any(|seen| {
                    sid.strip_prefix(seen.as_str())
                        .is_some_and(|rest| rest.starts_with('/'))
                })
            }) || state.running.values().any(|running| running.2 != sid);
            state
                .running
                .insert(key, (name.clone(), Instant::now(), sid, nested));
            progress.hook_started(&name);
        }
        Some("child_exit") => {
            if let Some((name, started, _, nested)) = state.running.remove(&key) {
                let code = record["code"].as_i64();
                let duration = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                progress.hook_finished(&name, code, duration, nested);
            }
        }
        _ => {}
    }
}

/// Runs `call` with its hooks reported to `progress` as they happen.
pub(super) fn watched(call: Call<'_>, progress: &dyn CommitProgress) -> Result<GitOutput, Failed> {
    let trace = HookTrace::new().map_err(|_| {
        plain(
            call.operation,
            "git",
            call.cwd,
            "Failed to create Git trace monitor.",
        )
    })?;
    let env: Vec<(&str, &str)> = call
        .env
        .iter()
        .copied()
        .chain([("GIT_TRACE2_EVENT", trace.target())])
        .collect();
    // Node's watch of the trace file hears nothing on Windows until Git is
    // done, so hooks are named after their output there.
    let live = !cfg!(windows);
    let line = |stream: &str, text: &str| {
        if live {
            // A hook's start is written before the hook can print.
            trace.drain(progress);
        }
        progress.output(stream, text);
    };
    let out = |text: &str| line("stdout", text);
    let err = |text: &str| line("stderr", text);
    let done = AtomicBool::new(false);
    let answer = thread::scope(|scope| {
        let watcher = scope.spawn(|| {
            // A hook that prints nothing is still reported while it runs.
            while live && !done.load(Ordering::Acquire) {
                thread::park_timeout(Duration::from_millis(50));
                trace.drain(progress);
            }
        });
        let mut call = Call { env: &env, ..call };
        call.on_out = Some(&out);
        call.on_err = Some(&err);
        let answer = call.answer();
        done.store(true, Ordering::Release);
        watcher.thread().unpark();
        answer
    });
    trace.drain(progress);
    answer
}

/// The commit a commit run made.
pub struct Committed {
    pub sha: String,
    /// The commit is recorded but the index could not be brought up to it.
    pub index_sync_failed: bool,
}

pub struct CommitInput<'a> {
    pub cwd: &'a str,
    pub subject: &'a str,
    pub body: &'a str,
    pub expected_branch: Option<&'a str>,
    pub files: Option<&'a [String]>,
    /// The message was given, so nothing has checked that there is anything to commit.
    pub unverified: bool,
    pub cancel: &'a AtomicBool,
}

fn require_branch(input: &CommitInput<'_>) -> Result<(), Failed> {
    let Some(expected) = input.expected_branch else {
        return Ok(());
    };
    if refs::current_branch(input.cwd)?.as_deref() == Some(expected) {
        return Ok(());
    }
    let mut failure = plain(
        "GitVcsDriver.commit",
        "git",
        input.cwd,
        format!(
            "{expected} is no longer checked out at {}. Nothing was committed.",
            input.cwd
        ),
    );
    failure.argument_count = Some(1);
    Err(failure)
}

/// The commit ids `git commit` printed in its summary lines.
fn printed_commits(stdout: &str) -> Vec<&str> {
    stdout
        .split('\n')
        .filter_map(|line| {
            let line = line.trim_end_matches('\r').strip_prefix('[')?;
            line.match_indices(']').find_map(|(at, _)| {
                let rest = &line[at + 1..];
                if !(rest.is_empty() || rest.starts_with(' ')) {
                    return None;
                }
                let id = line[..at].rsplit(' ').next()?;
                (line[..at].contains(' ')
                    && matches!(id.len(), 40 | 64)
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
                .then_some(id)
            })
        })
        .collect()
}

/// Blank lines before the body and space after it are not part of it.
fn trimmed_body(body: &str) -> &str {
    let mut rest = body;
    while let Some((line, after)) = rest.split_once('\n') {
        if !line.chars().all(|c| matches!(c, ' ' | '\t')) {
            break;
        }
        rest = after;
    }
    rest.trim_end()
}

/// Stages and commits. `None` when there is nothing to commit.
pub fn commit(
    input: &CommitInput<'_>,
    progress: &dyn CommitProgress,
) -> Result<Option<Committed>, Failed> {
    let cwd = input.cwd;
    require_branch(input)?;
    if input.unverified {
        let args = commit_diff(&["--quiet"]);
        let matches_head = Call::new("GitVcsDriver.commit.indexChanges", cwd, &args)
            .answer()?
            .code
            == 0;
        // Staging an empty result would overwrite what is staged, so check a scratch index.
        if !matches_head && prepare_commit_context(cwd, input.files, false)?.is_none() {
            return Ok(None);
        }
    }
    let mut snapshot = IndexSnapshot::take(cwd)?;
    let recorded = stage_and_commit(input, &mut snapshot, progress);
    let (selection, output) = match recorded {
        Ok(Some(done)) => done,
        other => {
            snapshot.restore(cwd);
            return other.map(|_| None);
        }
    };
    drop(snapshot);
    // Git prints the commit it created even when a post-commit hook has moved HEAD.
    let stdout = output.stdout_lossy();
    let printed = printed_commits(&stdout);
    let created = match printed[..] {
        [only] if selection.is_some() => Some(only),
        _ => None,
    };
    let args: Vec<&str> = match created {
        Some(created) => vec!["rev-list", "--parents", "-1", created, "--"],
        None => vec!["rev-parse", "--verify", "HEAD"],
    };
    let head = Call::new("GitVcsDriver.commit.revParseHead", cwd, &args).stdout()?;
    let mut ids = head.trim().split(' ');
    let sha = ids.next().unwrap_or_default().to_string();
    let parent = ids.next();
    let index_sync_failed = selection.as_ref().is_some_and(|selection| {
        // The commit is recorded, so a failed sync is reported, not raised.
        sync_selected_index(cwd, selection, created, &sha, parent).unwrap_or(true)
    });
    Ok(Some(Committed {
        sha,
        index_sync_failed,
    }))
}

type Recorded = Option<(Option<Selection>, GitOutput)>;

fn stage_and_commit(
    input: &CommitInput<'_>,
    snapshot: &mut IndexSnapshot,
    progress: &dyn CommitProgress,
) -> Result<Recorded, Failed> {
    let cwd = input.cwd;
    let selection = stage(cwd, input.files, &[])?;
    snapshot.staged = Some(snapshot.entries()?);
    let has_changes = match &selection {
        Some(selection) => {
            let args = joined(
                &[
                    "commit",
                    "--dry-run",
                    "--short",
                    "--untracked-files=no",
                    "--only",
                ],
                &selection.paths.args,
            );
            let mut call = Call::new("GitVcsDriver.commit.stagedChanges", cwd, &args)
                .stdin(selection.paths.stdin.as_deref());
            call.cut = true;
            let answer = call.answer()?;
            match answer.code {
                0 => true,
                1 => false,
                _ => return Err(call.classified(&answer)),
            }
        }
        None => {
            let args = commit_diff(&["--quiet"]);
            Call::new("GitVcsDriver.commit.stagedChanges", cwd, &args)
                .answer()?
                .code
                != 0
        }
    };
    if !has_changes {
        let merge_head = git_path("GitVcsDriver.commit.mergeHead", cwd, "MERGE_HEAD")?;
        if !exists(&physical(cwd), merge_head.trim()) {
            return Ok(None);
        }
    }
    // Staging can take a while, and another client may switch the checkout meanwhile.
    require_branch(input)?;
    // Git labels the bytes passed to -m with i18n.commitEncoding without converting them.
    let mut args: Vec<&str> = Vec::new();
    if selection.is_some() {
        args.extend(["-c", "core.abbrev=no"]);
    }
    args.extend([
        "-c",
        "i18n.commitEncoding=UTF-8",
        "commit",
        "-m",
        input.subject,
    ]);
    let body = trimmed_body(input.body);
    if !body.is_empty() {
        args.extend(["-m", body]);
    }
    if let Some(selection) = &selection {
        args.push("--only");
        args.extend(selection.paths.args.iter().map(String::as_str));
    }
    let mut call = Call::new("GitVcsDriver.commit.commit", cwd, &args)
        .stdin(
            selection
                .as_ref()
                .and_then(|selection| selection.paths.stdin.as_deref()),
        )
        .limit(METADATA_MAX_BYTES);
    call.timeout = Some(COMMIT_TIMEOUT);
    call.cancel = Some(input.cancel);
    let output = watched(call, progress)?;
    if output.code != 0 {
        return Err(call.classified(&output));
    }
    Ok(Some((selection, output)))
}
