//! `ReviewService` over `GitVcsDriverCore.ts`: what the diff and right panels
//! read. Node's refresh of a private index copy is Linux only and not ported.

use std::{
    ffi::OsStr,
    path::Path,
    sync::Mutex,
    thread,
    time::{Duration, Instant},
};

use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};

use super::review_parse::{
    Numstat, appended, grapheme_prefix, numstat, section_names, split_patch,
};
use super::review_prints::{Comparison, FileRead, Printed, Prints};
use super::{
    Untracked, list_untracked, prepare_untracked_review_index, read_empty_tree_hash,
    resolve_repository_paths, resolve_review_merge_base, untracked_paths,
};
use crate::{
    refs::{GitFailure, classify_failure, current_branch, reason_detail},
    runner::{GitOutput, RunGitOptions, Runner, run_git_with_options},
    win_path,
};

pub use super::review_parse::{FileStat, collapse_binary_patches};
pub use crate::refs::Failed;

/// Whether `cwd` is inside a checkout.
pub fn in_repository(cwd: &str) -> Result<bool, Failed> {
    Ok(repository(cwd, false)?.is_some())
}

const PATCH_MAX_BYTES: usize = 120_000;
pub(super) const METADATA_MAX_BYTES: usize = 16 * 1024 * 1024;
const FILE_MAX_OUTPUT_BYTES: usize = 1024 * 1024;
const COMMIT_LIMIT: usize = 100;
const SUBJECT_LIMIT: usize = 300;
const COMMITS_MAX_BYTES: usize = 128 * 1024;
const TRACKED_PREVIEW_CAPACITY: usize = 16;
const TRACKED_PREVIEW_TTL: Duration = Duration::from_secs(30);

/// Client patch parsers need `a/` and `b/`, blank context lines and summaries,
/// whatever the user's settings say.
const DIFF_ARGS: &[&str] = &[
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.untrackedCache=false",
    "-c",
    "diff.suppressBlankEmpty=false",
    "diff",
    "--find-renames",
    "--no-color",
    "--no-ext-diff",
    "--no-textconv",
    "--submodule=short",
    "--src-prefix=a/",
    "--dst-prefix=b/",
];

#[derive(Default)]
pub(super) struct Options<'a> {
    pub allow_nonzero: bool,
    /// Zero stands for the usual megabyte.
    pub max_bytes: usize,
    pub cut: bool,
    pub stop: bool,
    pub env: &'a [(&'a str, &'a str)],
    pub remove_env: &'a [&'a str],
    pub stdin: Option<&'a [u8]>,
}

/// One Git command with the failure Node reports for it.
pub(super) fn review_git(
    operation: &str,
    cwd: &str,
    args: &[&str],
    options: Options<'_>,
) -> Result<GitOutput, Failed> {
    let env: Vec<(&str, &OsStr)> = options
        .env
        .iter()
        .map(|(key, value)| (*key, OsStr::new(*value)))
        .collect();
    let mut run = RunGitOptions {
        remove_env_names: options.remove_env,
        cut_at_limit: options.cut,
        stop_at_limit: options.stop,
        ..RunGitOptions::new(Runner::Driver, true)
    };
    if options.max_bytes > 0 {
        run.max_output_bytes = options.max_bytes;
    }
    let output = run_git_with_options(operation, Path::new(cwd), args, &env, options.stdin, run)
        .map_err(|error| crate::refs::driver_failure(operation, cwd, args.len(), &error))?;
    if !options.allow_nonzero && output.code != 0 {
        let stderr = output.stderr_lossy();
        let reason = classify_failure(&stderr);
        return Err(Box::new(GitFailure {
            operation: operation.to_string(),
            command: "git".to_string(),
            cwd: cwd.to_string(),
            argument_count: Some(args.len()),
            exit_code: Some(output.code),
            stdout_length: Some(output.stdout_lossy().encode_utf16().count()),
            stderr_length: Some(stderr.encode_utf16().count()),
            reason,
            detail: reason_detail(reason).to_string(),
        }));
    }
    Ok(output)
}

fn failure(operation: &str, command: &str, cwd: &str, detail: impl Into<String>) -> Failed {
    GitFailure::plain(operation, command, cwd, detail)
}

fn hash_diff(diff: &str, files: &[FileStat]) -> String {
    let text = serde_json::to_string(&(diff, files)).unwrap_or_default();
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileInput {
    pub path: String,
    pub previous_path: Option<String>,
    pub source_kind: String,
    pub change_type: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct PreviewInput {
    pub cwd: String,
    pub base_ref: Option<String>,
    pub merge_base: Option<String>,
    pub commit_sha: Option<String>,
    #[serde(default)]
    pub ignore_whitespace: bool,
    pub source_kind: Option<String>,
    #[serde(default)]
    pub tracked_only: bool,
    pub completion_token: Option<String>,
    #[serde(default)]
    pub completion_delta: bool,
    #[serde(default)]
    pub include_file_fingerprints: bool,
    #[serde(default)]
    pub metadata_only: bool,
    pub file: Option<FileInput>,
    pub files: Option<Vec<FileInput>>,
}

#[derive(Debug, Clone)]
struct Repository {
    root: String,
    branch: Option<String>,
}

/// The checkout `cwd` is in. A folder that is gone reads as none.
fn repository(cwd: &str, needs_branch: bool) -> Result<Option<Repository>, Failed> {
    if !Path::new(cwd).is_dir() {
        return Ok(None);
    }
    let Some(root) = resolve_repository_paths(cwd)?.and_then(|paths| paths.worktree_root) else {
        return Ok(None);
    };
    let branch = if needs_branch {
        current_branch(cwd)?
    } else {
        None
    };
    Ok(Some(Repository { root, branch }))
}

fn commit_error(cwd: &str, detail: &str) -> Failed {
    failure("GitVcsDriver.reviewCommit", "git cat-file", cwd, detail)
}

/// A commit id and the parent it is compared with.
fn resolve_commit(cwd: &str, sha: &str) -> Result<(String, String), Failed> {
    let unavailable = "Selected commit is invalid or no longer available.";
    if !matches!(sha.len(), 40 | 64) || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(commit_error(cwd, unavailable));
    }
    let local = Options {
        allow_nonzero: true,
        env: &[("GIT_NO_LAZY_FETCH", "1")],
        ..Options::default()
    };
    let object = review_git(
        "GitVcsDriver.reviewCommit.parents",
        cwd,
        &["cat-file", "commit", sha],
        local,
    )?;
    if object.code != 0 {
        return Err(commit_error(cwd, unavailable));
    }
    // The raw object keeps the parents a shallow clone grafts away.
    let text = object.stdout_lossy();
    let parent = text
        .split('\n')
        .nth(1)
        .and_then(|line| line.strip_prefix("parent "))
        .map(str::to_string);
    if let Some(parent) = &parent {
        let found = review_git(
            "GitVcsDriver.reviewCommit.parent",
            cwd,
            &["cat-file", "-e", &format!("{parent}^{{commit}}")],
            Options {
                allow_nonzero: true,
                env: &[("GIT_NO_LAZY_FETCH", "1")],
                ..Options::default()
            },
        )?;
        if found.code != 0 {
            return Err(commit_error(
                cwd,
                "Selected commit's parent is not available locally.",
            ));
        }
    }
    let parent = match parent {
        Some(parent) => parent,
        None => read_empty_tree_hash(cwd)?,
    };
    Ok((sha.to_lowercase(), parent))
}

/// The commits of the current branch past its merge base.
pub fn branch_commits(cwd: &str, base_ref: Option<&str>) -> Result<Value, Failed> {
    let none = || json!({"commits": [], "truncated": false});
    let Some(Repository { root, branch }) = repository(cwd, true)? else {
        return Ok(none());
    };
    let head = review_git(
        "GitVcsDriver.getReviewBranchCommits.head",
        &root,
        &["rev-parse", "--verify", "--quiet", "HEAD"],
        Options {
            allow_nonzero: true,
            ..Options::default()
        },
    )?;
    if head.code != 0 {
        if head.code == 1 && head.stderr_lossy().trim().is_empty() {
            return Ok(none());
        }
        return Err(commit_error(
            &root,
            "Could not resolve the current branch commit.",
        ));
    }
    let base = resolve_review_merge_base(&root, branch.as_deref(), base_ref)?;
    let max_count = format!("--max-count={}", COMMIT_LIMIT + 1);
    let range = format!("{}..HEAD", base.merge_base);
    let result = review_git(
        "GitVcsDriver.getReviewBranchCommits",
        &root,
        &[
            "log",
            "-z",
            "--no-notes",
            "--no-show-signature",
            "--encoding=UTF-8",
            "--format=%H%x00%s%x00%cI",
            &max_count,
            &range,
        ],
        Options {
            max_bytes: COMMITS_MAX_BYTES,
            cut: true,
            ..Options::default()
        },
    )?;
    let stdout = result.stdout_lossy();
    let unreadable = || commit_error(&root, "Could not read branch commit metadata.");
    if !result.truncated && !stdout.is_empty() && !stdout.ends_with('\0') {
        return Err(unreadable());
    }
    let mut fields: Vec<&str> = stdout.split('\0').collect();
    fields.pop();
    let mut commits = Vec::new();
    for record in fields.as_chunks::<3>().0 {
        if commits.len() > COMMIT_LIMIT {
            break;
        }
        let (sha, subject, committed_at) = (record[0], record[1], record[2]);
        if !matches!(sha.len(), 40 | 64)
            || !sha.bytes().all(|b| b.is_ascii_hexdigit())
            || committed_at.is_empty()
        {
            return Err(unreadable());
        }
        commits.push(json!({
            "sha": sha,
            "subject": grapheme_prefix(subject, SUBJECT_LIMIT),
            "committedAt": committed_at,
        }));
    }
    if result.truncated && commits.is_empty() {
        return Err(commit_error(
            &root,
            "Branch commit metadata exceeds the response limit.",
        ));
    }
    let truncated = result.truncated || commits.len() > COMMIT_LIMIT;
    commits.truncate(COMMIT_LIMIT);
    Ok(json!({"commits": commits, "truncated": truncated}))
}

// ---- preview ----

#[derive(Debug, Clone, Default)]
struct Diff {
    stdout: String,
    truncated: bool,
    /// Nothing when the list would be partial.
    files: Option<Vec<FileStat>>,
}

impl Diff {
    fn empty() -> Self {
        Self {
            files: Some(Vec::new()),
            ..Self::default()
        }
    }
}

#[derive(Clone)]
struct Base {
    base_ref: Option<String>,
    merge_base: Option<String>,
}

/// A `trackedOnly` read, so the complete read after it adds only the untracked
/// files. Taken once.
struct Tracked {
    token: String,
    key: String,
    expires: Instant,
    repository: Repository,
    base: Base,
    dirty: Diff,
    branch: Diff,
}

static TRACKED: Mutex<Vec<Tracked>> = Mutex::new(Vec::new());

fn tracked_key(input: &PreviewInput) -> String {
    serde_json::to_string(&(
        &input.cwd,
        &input.base_ref,
        &input.source_kind,
        input.ignore_whitespace,
        input.metadata_only,
        input.include_file_fingerprints,
    ))
    .unwrap_or_default()
}

fn take_tracked(input: &PreviewInput) -> Option<Tracked> {
    if input.tracked_only {
        return None;
    }
    let token = input.completion_token.as_deref()?;
    let mut kept = TRACKED.lock().ok()?;
    let at = kept.iter().position(|entry| entry.token == token)?;
    let entry = kept.remove(at);
    (entry.key == tracked_key(input) && Instant::now() <= entry.expires).then_some(entry)
}

fn new_token() -> String {
    let mut bytes = [0u8; 16];
    // Without randomness the token is only less hard to guess.
    let _ = getrandom::fill(&mut bytes);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

fn pathspecs(files: &[FileInput]) -> Vec<String> {
    files
        .iter()
        .flat_map(|file| std::iter::once(&file.path).chain(file.previous_path.as_ref()))
        .map(|path| format!(":(top,literal){path}"))
        .collect()
}

fn answer(cwd: &str, sources: Vec<Map<String, Value>>) -> Map<String, Value> {
    let mut reply = Map::new();
    reply.insert("cwd".into(), json!(cwd));
    reply.insert("sources".into(), json!(sources));
    reply
}

struct Read<'a> {
    input: &'a PreviewInput,
    cwd: &'a str,
    paths: Vec<String>,
    group: &'a [FileInput],
    prints: Mutex<Prints>,
}

impl Read<'_> {
    fn attach(&self, prints: &mut Prints, parsed: Numstat, of: &Comparison<'_>) -> Printed {
        // File reads attach the same fingerprint, so a client can match a patch
        // to its preview.
        if !self.input.include_file_fingerprints {
            return Prints::unprinted(parsed);
        }
        let read = FileRead {
            one_file: self.input.file.is_some(),
            group: self.group.len(),
        };
        prints.attach(parsed, of, read)
    }

    fn diff_args<'a>(&'a self, submodules: bool, extra: &[&'a str]) -> Vec<&'a str> {
        let mut args: Vec<&str> = DIFF_ARGS.to_vec();
        if submodules {
            args.push("--ignore-submodules=none");
        }
        if self.input.ignore_whitespace {
            args.push("--ignore-all-space");
        }
        args.extend_from_slice(extra);
        args
    }

    fn with_paths<'a>(&'a self, mut args: Vec<&'a str>) -> Vec<&'a str> {
        args.push("--");
        args.extend(self.paths.iter().map(String::as_str));
        args
    }

    fn patch_flags(&self) -> &'static [&'static str] {
        if self.input.file.is_some() && self.input.include_file_fingerprints {
            &["--patch", "--full-index"]
        } else {
            &["--patch"]
        }
    }

    fn patch_limit(&self) -> usize {
        if self.input.file.is_some() {
            FILE_MAX_OUTPUT_BYTES
        } else {
            PATCH_MAX_BYTES
        }
    }

    /// The output limit can cut the last file. A group leaves that one out,
    /// unless it is the first, which a read of it alone cuts the same way.
    fn finish_patch(&self, output: &GitOutput) -> (String, bool) {
        let raw = output.stdout_lossy();
        let stdout = collapse_binary_patches(&raw);
        if !output.truncated || self.group.len() < 2 {
            return (stdout, output.truncated);
        }
        let sections = split_patch(&stdout);
        let cut_line = &raw[raw.rfind('\n').map_or(0, |at| at + 1)..];
        if sections.len() < 2 && !"diff --git ".starts_with(cut_line) {
            return (stdout, output.truncated);
        }
        // A cut header can be the second one of the file above, as in a type change.
        let drop = if cut_line.starts_with("diff --git ") {
            2
        } else {
            1
        };
        let whole = sections.len().saturating_sub(drop);
        (sections[..whole].concat(), false)
    }

    fn read_patch(
        &self,
        reference: &str,
        index_file: Option<&str>,
        allow_nonzero: bool,
    ) -> Result<GitOutput, Failed> {
        let args =
            self.with_paths(self.diff_args(false, &[self.patch_flags(), &[reference]].concat()));
        let env: Vec<(&str, &str)> = index_file
            .map(|path| ("GIT_INDEX_FILE", path))
            .into_iter()
            .collect();
        review_git(
            "GitVcsDriver.getReviewDiffPreview.patch",
            self.cwd,
            &args,
            Options {
                allow_nonzero,
                max_bytes: self.patch_limit(),
                cut: true,
                stop: true,
                env: &env,
                ..Options::default()
            },
        )
    }

    /// Statistics against `reference`, which is the empty tree before a first
    /// commit.
    fn read_stats(
        &self,
        prints: &mut Prints,
        reference: &str,
        index_file: Option<&str>,
        probe_eol: bool,
    ) -> Result<(String, Printed), Failed> {
        let env: Vec<(&str, &str)> = index_file
            .map(|path| ("GIT_INDEX_FILE", path))
            .into_iter()
            .collect();
        let run = |operation: &str, reference: &str, allow_nonzero: bool| {
            let args = self.with_paths(self.diff_args(
                false,
                &["--raw", "--no-abbrev", "--numstat", "-z", reference],
            ));
            review_git(
                operation,
                self.cwd,
                &args,
                Options {
                    allow_nonzero,
                    max_bytes: METADATA_MAX_BYTES,
                    env: &env,
                    ..Options::default()
                },
            )
        };
        let result = run("GitVcsDriver.getReviewDiffPreview.stat", reference, true)?;
        let (reference, stdout) = if result.code == 0 {
            (reference.to_string(), result.stdout_lossy())
        } else if reference == "HEAD" && super::is_unborn_head_stderr(&result.stderr_lossy()) {
            let empty = read_empty_tree_hash(self.cwd)?;
            let stdout = run(
                "GitVcsDriver.getReviewDiffPreview.unbornStat",
                &empty,
                false,
            )?
            .stdout_lossy();
            (empty, stdout)
        } else {
            let mut error = failure(
                "GitVcsDriver.getReviewDiffPreview.stat",
                "git diff --numstat",
                self.cwd,
                "Could not read complete diff statistics.",
            );
            error.exit_code = Some(result.code);
            return Err(error);
        };
        let of = Comparison {
            compares_worktree: true,
            probe_eol,
            index_file,
        };
        Ok((reference, self.attach(prints, numstat(&stdout), &of)))
    }

    fn read_tracked(
        &self,
        reference: Option<&str>,
        index_file: Option<&str>,
        mode: Mode,
        indexed: Option<&(String, Printed)>,
    ) -> Result<Diff, Failed> {
        let Some(reference) = reference else {
            return Ok(Diff::empty());
        };
        // A partial preview sends the bounded patch without statistics, which
        // cost seconds in a large working tree.
        if mode == Mode::Partial {
            let mut patch = self.read_patch(reference, index_file, true)?;
            if patch.code != 0
                && reference == "HEAD"
                && super::is_unborn_head_stderr(&patch.stderr_lossy())
            {
                let empty = read_empty_tree_hash(self.cwd)?;
                patch = self.read_patch(&empty, index_file, true)?;
            }
            if patch.code != 0 {
                let mut error = failure(
                    "GitVcsDriver.getReviewDiffPreview.patch",
                    "git diff --patch",
                    self.cwd,
                    "Could not read the diff.",
                );
                error.exit_code = Some(patch.code);
                return Err(error);
            }
            let (stdout, truncated) = self.finish_patch(&patch);
            return Ok(Diff {
                stdout,
                truncated,
                files: Some(Vec::new()),
            });
        }
        let read;
        let (stat_ref, printed) = match indexed {
            Some((asked, printed)) if index_file.is_none() && *asked == reference => {
                (asked, printed)
            }
            _ => {
                let mut prints = self.prints.lock().map_err(|_| self.poisoned())?;
                read = self.read_stats(&mut prints, reference, index_file, true)?;
                (&read.0, &read.1)
            }
        };
        if mode == Mode::Metadata || printed.files.is_empty() {
            return Ok(Diff {
                files: Some(printed.files.clone()),
                ..Diff::default()
            });
        }
        let (stdout, truncated) = self.finish_patch(&self.read_patch(stat_ref, index_file, false)?);
        let files = if self.input.file.is_none() {
            printed.files.clone()
        } else {
            let mut prints = self.prints.lock().map_err(|_| self.poisoned())?;
            prints.confirm(printed, &stdout, index_file, |prints| {
                self.read_stats(prints, stat_ref, index_file, false)
                    .map(|(_, next)| next.files)
            })?
        };
        Ok(Diff {
            stdout,
            truncated,
            files: Some(files),
        })
    }

    fn poisoned(&self) -> Failed {
        failure(
            "GitVcsDriver.getReviewDiffPreview",
            "git diff",
            self.cwd,
            "Failed to read the diff.",
        )
    }

    fn commit(&self) -> Result<Map<String, Value>, Failed> {
        let input = self.input;
        let invalid = input
            .file
            .as_ref()
            .is_some_and(|file| file.source_kind != "commit");
        let Some(sha) = input.commit_sha.as_deref().filter(|_| !invalid) else {
            return Err(commit_error(
                self.cwd,
                "Selected commit request is invalid.",
            ));
        };
        let (sha, parent) = resolve_commit(self.cwd, sha)?;
        let message = review_git(
            "GitVcsDriver.readReviewCommitMessage",
            self.cwd,
            &[
                "show",
                "-s",
                "--no-notes",
                "--no-show-signature",
                "--encoding=UTF-8",
                "--format=%s",
                &sha,
            ],
            Options {
                max_bytes: 8_192,
                cut: true,
                ..Options::default()
            },
        )?;
        let message = message.stdout_lossy();
        let subject = grapheme_prefix(message.split('\n').next().unwrap_or(""), SUBJECT_LIMIT);
        let stats = |prints: &mut Prints| -> Result<Printed, Failed> {
            let args = self.with_paths(self.diff_args(
                true,
                &["--raw", "--no-abbrev", "--numstat", "-z", &parent, &sha],
            ));
            let stat = review_git(
                "GitVcsDriver.getReviewDiffPreview.commitStat",
                self.cwd,
                &args,
                Options {
                    max_bytes: METADATA_MAX_BYTES,
                    ..Options::default()
                },
            )?;
            let of = Comparison {
                compares_worktree: false,
                probe_eol: false,
                index_file: None,
            };
            Ok(self.attach(prints, numstat(&stat.stdout_lossy()), &of))
        };
        let mut prints = self.prints.lock().map_err(|_| self.poisoned())?;
        let printed = stats(&mut prints)?;
        let deferred = input.metadata_only && input.file.is_none();
        let (diff, truncated) = if deferred {
            (String::new(), false)
        } else {
            let args = self
                .with_paths(self.diff_args(true, &[self.patch_flags(), &[&parent, &sha]].concat()));
            let patch = review_git(
                "GitVcsDriver.getReviewDiffPreview.commitPatch",
                self.cwd,
                &args,
                Options {
                    max_bytes: self.patch_limit(),
                    cut: true,
                    ..Options::default()
                },
            )?;
            self.finish_patch(&patch)
        };
        // Attributes and config can still change what Git diffs between two commits.
        let files = if input.file.is_none() {
            printed.files.clone()
        } else {
            prints.confirm(&printed, &diff, None, |prints| {
                stats(prints).map(|next| next.files)
            })?
        };
        let mut source = Map::new();
        source.insert("id".into(), json!(sha));
        source.insert("kind".into(), json!("commit"));
        source.insert(
            "title".into(),
            json!(format!("Commit {}", sha.get(..7).unwrap_or(&sha))),
        );
        if !subject.trim().is_empty() {
            source.insert("commitSubject".into(), json!(subject.trim()));
        }
        source.insert("baseRef".into(), json!(parent));
        source.insert("headRef".into(), json!(sha));
        source.insert("diffHash".into(), json!(hash_diff(&diff, &files)));
        source.insert("diff".into(), json!(diff));
        source.insert("files".into(), json!(files));
        source.insert("truncated".into(), json!(truncated));
        if deferred {
            source.insert("patchesDeferred".into(), json!(true));
        }
        Ok(answer(&input.cwd, vec![source]))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Patch,
    Metadata,
    Partial,
}

/// `group` holds `input.file` and any files read with it, which then share its
/// Git processes. `untracked` lists those Git tracks none of.
fn read_preview(
    input: &PreviewInput,
    group: &[FileInput],
    untracked: Option<&[String]>,
) -> Result<Map<String, Value>, Failed> {
    if let (Some(kind), Some(file)) = (&input.source_kind, &input.file)
        && file.source_kind != *kind
    {
        return Err(failure(
            "GitVcsDriver.getReviewDiffPreview",
            "git diff",
            &input.cwd,
            "Review source selectors must agree.",
        ));
    }
    let file_kind = input.file.as_ref().map(|file| file.source_kind.as_str());
    let source_kind = file_kind.or(input.source_kind.as_deref());
    let preview_base = (file_kind == Some("branch-range"))
        .then(|| input.merge_base.clone())
        .flatten();
    let needs_branch = input.commit_sha.is_none()
        && file_kind != Some("commit")
        && source_kind != Some("working-tree")
        && preview_base.is_none();
    let reuses = input.file.is_none() && input.commit_sha.is_none();
    let tracked = if reuses { take_tracked(input) } else { None };
    let found = match &tracked {
        Some(entry) => Some(entry.repository.clone()),
        None => repository(&input.cwd, needs_branch)?,
    };
    let Some(repository) = found else {
        return Ok(answer(&input.cwd, Vec::new()));
    };
    let read = Read {
        input,
        cwd: &repository.root,
        paths: pathspecs(group),
        group,
        prints: Mutex::new(Prints::new(&repository.root, group.len())),
    };
    if input.commit_sha.is_some() || file_kind == Some("commit") {
        return read.commit();
    }

    let dirty_ref = (source_kind != Some("branch-range")).then_some("HEAD");
    let base = match &tracked {
        Some(entry) => entry.base.clone(),
        None if source_kind == Some("working-tree") => Base {
            base_ref: input.base_ref.clone(),
            merge_base: None,
        },
        None => match preview_base {
            Some(merge_base) => Base {
                base_ref: input.base_ref.clone(),
                merge_base: Some(merge_base),
            },
            None => {
                let found = resolve_review_merge_base(
                    read.cwd,
                    repository.branch.as_deref(),
                    input.base_ref.as_deref(),
                )?;
                Base {
                    base_ref: found.base_ref,
                    merge_base: Some(found.merge_base),
                }
            }
        },
    };
    // A file the preview did not list as new is stat-ed against the real index
    // first: an indexed path is never untracked.
    let indexed_ref = (input.file.is_some()
        && !input.tracked_only
        && untracked.is_none()
        && group.iter().all(|file| {
            file.change_type
                .as_deref()
                .is_some_and(|kind| kind != "new")
        }))
    .then(|| dirty_ref.map(str::to_string).or(base.merge_base.clone()))
    .flatten();
    let indexed_stat = match &indexed_ref {
        Some(reference) => {
            let mut prints = read.prints.lock().map_err(|_| read.poisoned())?;
            Some(read.read_stats(&mut prints, reference, None, true)?)
        }
        None => None,
    };
    let indexed = indexed_stat.as_ref().is_some_and(|(_, printed)| {
        group.iter().all(|asked| {
            printed.files.iter().any(|file| {
                file.path == asked.path && file.change_type.is_some_and(|kind| kind != "deleted")
            })
        })
    });
    // The statistics are kept only under the name they were asked for.
    let indexed_stat = indexed_stat
        .zip(indexed_ref)
        .filter(|((reference, _), asked)| reference == asked)
        .map(|(stat, _)| stat);

    // Nothing to add, an index that adds, or no way to count the untracked files.
    let index = if input.tracked_only || indexed {
        Some(None)
    } else {
        let only_path = match group {
            [only] => Some(only.path.as_str()),
            _ => None,
        };
        prepare_untracked_review_index(
            read.cwd,
            &read.paths,
            &Untracked {
                allow_partial: true,
                only_path,
                listed: untracked,
                known_index_path: None,
                config_args: &[],
            },
        )?
        .and_then(|prepared| (!prepared.omitted).then_some(prepared.env))
    };
    let complete = index.is_some();
    let index = index.flatten();
    let index_file = index.as_ref().map(|file| file.path.as_str());

    let (dirty, branch, unchanged) = match &tracked {
        // With no untracked files to add, the tracked read is the complete diff.
        Some(entry) if complete && index.is_none() => {
            (entry.dirty.clone(), entry.branch.clone(), true)
        }
        _ => {
            let mode = if !complete {
                Mode::Partial
            } else if input.metadata_only && input.file.is_none() {
                Mode::Metadata
            } else {
                Mode::Patch
            };
            let one = |reference: Option<&str>| {
                read.read_tracked(reference, index_file, mode, indexed_stat.as_ref())
            };
            let merge_base = base.merge_base.as_deref();
            let (mut dirty, mut branch) = if merge_base == dirty_ref {
                let result = one(dirty_ref)?;
                (result.clone(), result)
            } else {
                thread::scope(|scope| {
                    let branch = scope.spawn(|| one(merge_base));
                    let dirty = one(dirty_ref);
                    let branch = branch.join().unwrap_or_else(|_| Err(read.poisoned()));
                    Ok::<_, Failed>((dirty?, branch?))
                })?
            };
            if !complete {
                for (result, reference) in [(&mut dirty, dirty_ref), (&mut branch, merge_base)] {
                    if reference.is_some() {
                        result.files = None;
                        result.truncated = true;
                    }
                }
            }
            (dirty, branch, false)
        }
    };
    let mut reply = answer(&input.cwd, Vec::new());
    if unchanged && input.completion_delta {
        reply.insert("completionMode".into(), json!("unchanged"));
        return Ok(reply);
    }
    let mut token = None;
    if input.tracked_only
        && reuses
        && dirty.files.is_some()
        && branch.files.is_some()
        && let Ok(mut kept) = TRACKED.lock()
    {
        let made = new_token();
        kept.push(Tracked {
            token: made.clone(),
            key: tracked_key(input),
            expires: Instant::now() + TRACKED_PREVIEW_TTL,
            repository: repository.clone(),
            base: base.clone(),
            dirty: dirty.clone(),
            branch: branch.clone(),
        });
        if kept.len() > TRACKED_PREVIEW_CAPACITY {
            kept.remove(0);
        }
        token = Some(made);
    }

    let source = |kind: &str, diff: &Diff| {
        let mut source = Map::new();
        source.insert("id".into(), json!(kind));
        source.insert("kind".into(), json!(kind));
        if kind == "working-tree" {
            source.insert("title".into(), json!("Uncommitted"));
            source.insert("baseRef".into(), json!("HEAD"));
            source.insert("headRef".into(), Value::Null);
        } else {
            let title = base.base_ref.as_ref().map_or_else(
                || "Changes".to_string(),
                |name| format!("Changes vs {name}"),
            );
            source.insert("title".into(), json!(title));
            source.insert("baseRef".into(), json!(base.base_ref));
            source.insert(
                "headRef".into(),
                json!(repository.branch.as_deref().unwrap_or("HEAD")),
            );
            if let Some(merge_base) = &base.merge_base {
                source.insert("mergeBase".into(), json!(merge_base));
            }
        }
        source.insert("diff".into(), json!(diff.stdout));
        if let Some(files) = &diff.files {
            source.insert("files".into(), json!(files));
        }
        source.insert(
            "diffHash".into(),
            json!(hash_diff(
                &diff.stdout,
                diff.files.as_deref().unwrap_or(&[])
            )),
        );
        source.insert("truncated".into(), json!(diff.truncated));
        if input.metadata_only && input.file.is_none() && diff.files.is_some() {
            source.insert("patchesDeferred".into(), json!(true));
        }
        source
    };
    let sources: Vec<(&str, &Diff)> = [("working-tree", &dirty), ("branch-range", &branch)]
        .into_iter()
        .filter(|(kind, _)| {
            input
                .source_kind
                .as_deref()
                .is_none_or(|only| only == *kind)
        })
        .collect();

    if let Some(entry) = &tracked
        && input.completion_delta
        && input.metadata_only
        && input.file.is_none()
        && dirty.files.is_some()
        && branch.files.is_some()
    {
        let added: Option<Vec<(&str, &Diff, Vec<FileStat>)>> = sources
            .iter()
            .map(|(kind, diff)| {
                let before = if *kind == "working-tree" {
                    &entry.dirty
                } else {
                    &entry.branch
                };
                let added = appended(before.files.as_deref()?, diff.files.as_deref()?)?;
                Some((*kind, *diff, added))
            })
            .collect();
        if let Some(added) = added {
            if added.iter().all(|(_, _, files)| files.is_empty()) {
                reply.insert("completionMode".into(), json!("unchanged"));
                return Ok(reply);
            }
            let sources: Vec<Map<String, Value>> = added
                .into_iter()
                .map(|(kind, diff, files)| {
                    let mut entry = source(kind, diff);
                    entry.insert("files".into(), json!(files));
                    entry
                })
                .collect();
            reply.insert("sources".into(), json!(sources));
            reply.insert("completionMode".into(), json!("append-files"));
            return Ok(reply);
        }
    }
    let sources: Vec<Map<String, Value>> = sources
        .into_iter()
        .map(|(kind, diff)| source(kind, diff))
        .collect();
    reply.insert("sources".into(), json!(sources));
    if input.tracked_only {
        reply.insert("incomplete".into(), json!(true));
    }
    if let Some(token) = token {
        reply.insert("completionToken".into(), json!(token));
    }
    Ok(reply)
}

/// Answers each file of a group as a read of that file alone would. A file it
/// leaves out needs a read of its own.
fn read_group(input: &PreviewInput, files: &[FileInput]) -> Result<Map<String, Value>, Failed> {
    let Some(first) = files.first() else {
        return Ok(answer(&input.cwd, Vec::new()));
    };
    let kind = first.source_kind.as_str();
    if files.iter().any(|file| file.source_kind != kind) {
        return Err(failure(
            "GitVcsDriver.getReviewDiffPreview",
            "git diff",
            &input.cwd,
            "Review source selectors must agree.",
        ));
    }
    let read_part = |part: &[FileInput], tracked_only: bool, untracked: Option<&[String]>| {
        let mut asked = input.clone();
        asked.files = None;
        asked.file = part.first().cloned();
        asked.tracked_only = tracked_only;
        let preview = read_preview(&asked, part, untracked)?;
        let shared = preview
            .get("sources")
            .and_then(Value::as_array)
            .and_then(|sources| sources.iter().find(|source| source["kind"] == kind))
            .and_then(Value::as_object);
        let Some(shared) = shared else {
            return Ok(Vec::new());
        };
        let sections = split_patch(shared.get("diff").and_then(Value::as_str).unwrap_or(""));
        let stats = shared.get("files").and_then(Value::as_array);
        let mut sources = Vec::new();
        for file in part {
            let Some(stat) = stats.and_then(|stats| {
                stats.iter().find(|stat| {
                    stat["path"] == file.path.as_str()
                        && stat["previousPath"] == json!(file.previous_path)
                })
            }) else {
                continue;
            };
            // Without its index entry a changed file looks deleted here, and is
            // untracked.
            if file.change_type.as_deref() == Some("change") && stat["changeType"] == "deleted" {
                continue;
            }
            let stat = file_stat(stat);
            let Some(diff) = sections
                .iter()
                .find(|section| section_names(section, &stat))
            else {
                continue;
            };
            let mut source = shared.clone();
            source.insert("diff".into(), json!(diff));
            source.insert(
                "diffHash".into(),
                json!(hash_diff(diff, std::slice::from_ref(&stat))),
            );
            source.insert("files".into(), json!([stat]));
            sources.push(source);
        }
        Ok::<_, Failed>(sources)
    };
    let found = repository(&input.cwd, false)?;
    // Stay well below Windows' command-line limit.
    let too_long = pathspecs(files).join(" ").encode_utf16().count() > 8_000;
    let Some(found) = found.filter(|_| !too_long) else {
        return Ok(answer(&input.cwd, Vec::new()));
    };
    if kind == "commit" {
        return Ok(answer(&input.cwd, read_part(files, false, None)?));
    }
    let plain: Vec<FileInput> = files
        .iter()
        .filter(|file| file.previous_path.is_none())
        .cloned()
        .collect();
    let maybe_untracked: Vec<FileInput> = plain
        .iter()
        .filter(|file| file.change_type.as_deref() != Some("change"))
        .cloned()
        .collect();
    let listed = if maybe_untracked.is_empty() {
        Vec::new()
    } else {
        let paths = pathspecs(&maybe_untracked);
        let mut ran = list_untracked(&found.root, &paths, true, &[])?;
        if ran.code() != 0 {
            ran = list_untracked(&found.root, &paths, false, &[])?;
        }
        untracked_paths(&ran)
    };
    // ls-files lists a nested repository with a trailing slash; its diff path has none.
    let listed_as = |path: &str| {
        listed
            .iter()
            .find(|name| name.strip_suffix('/').unwrap_or(name) == path)
    };
    let (new, known): (Vec<FileInput>, Vec<FileInput>) = plain
        .into_iter()
        .partition(|file| listed_as(&file.path).is_some());
    let new_listed: Vec<String> = new
        .iter()
        .filter_map(|file| listed_as(&file.path).cloned())
        .collect();
    let renamed: Vec<FileInput> = files
        .iter()
        .filter(|file| file.previous_path.is_some())
        .cloned()
        .collect();
    let mut sources = Vec::new();
    if !known.is_empty() {
        sources.extend(read_part(&known, true, None)?);
    }
    if !new.is_empty() {
        sources.extend(read_part(&new, false, Some(&new_listed))?);
    }
    if !renamed.is_empty() {
        sources.extend(read_part(&renamed, false, None)?);
    }
    Ok(answer(&input.cwd, sources))
}

fn file_stat(value: &Value) -> FileStat {
    let text = |name: &str| value[name].as_str().map(str::to_string);
    FileStat {
        path: text("path").unwrap_or_default(),
        previous_path: text("previousPath"),
        change_type: ["change", "rename-pure", "rename-changed", "new", "deleted"]
            .into_iter()
            .find(|kind| value["changeType"] == *kind),
        additions: value["additions"].as_u64().unwrap_or(0),
        deletions: value["deletions"].as_u64().unwrap_or(0),
        fingerprint: text("fingerprint"),
    }
}

/// `review.getDiffPreview`, without its `generatedAt`.
pub fn diff_preview(input: &PreviewInput) -> Result<Map<String, Value>, Failed> {
    match &input.files {
        Some(files) => read_group(input, files),
        None => read_preview(input, input.file.as_slice_ref(), None),
    }
}

trait AsSliceRef {
    fn as_slice_ref(&self) -> &[FileInput];
}

impl AsSliceRef for Option<FileInput> {
    fn as_slice_ref(&self) -> &[FileInput] {
        self.as_ref().map_or(&[], std::slice::from_ref)
    }
}

// ---- file contents ----

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContentsInput {
    pub cwd: String,
    pub source_kind: String,
    pub change_type: String,
    pub base_ref: Option<String>,
    pub head_ref: Option<String>,
    pub old_path: String,
    pub new_path: String,
}

fn contents_error(input: &ContentsInput, detail: impl Into<String>) -> Failed {
    failure(
        "GitVcsDriver.getReviewDiffFileContents",
        "git",
        &input.cwd,
        detail,
    )
}

fn read_revision(input: &ContentsInput, revision: &str, path: &str) -> Result<String, Failed> {
    let object = format!("{revision}:{path}");
    let result = review_git(
        "GitVcsDriver.getReviewDiffFileContents.revision",
        &input.cwd,
        &["show", "--end-of-options", &object],
        Options {
            max_bytes: FILE_MAX_OUTPUT_BYTES,
            ..Options::default()
        },
    )?;
    if result.stdout.contains(&0) {
        return Err(contents_error(
            input,
            format!("Cannot expand binary file '{path}'."),
        ));
    }
    Ok(result.stdout_lossy())
}

/// `$Id: … $` within one line, collapsed as Git's clean step does.
fn collapse_ident(contents: &str) -> String {
    let mut out = String::with_capacity(contents.len());
    let mut rest = contents;
    while let Some(at) = rest.find("$Id:") {
        out.push_str(&rest[..at]);
        let after = &rest[at + 4..];
        match after.find(['$', '\n']) {
            Some(end) if after.as_bytes()[end] == b'$' => {
                out.push_str("$Id$");
                rest = &after[end + 1..];
            }
            _ => {
                out.push_str("$Id:");
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Whether a path is this server's own data, which no review reads.
pub type Internal<'a> = &'a dyn Fn(&Path) -> bool;

fn read_worktree_file(
    input: &ContentsInput,
    root: &str,
    internal: Internal<'_>,
) -> Result<String, Failed> {
    let error = |stage: &str, detail: String| {
        failure(
            &format!("GitVcsDriver.getReviewDiffFileContents.workingTree.{stage}"),
            stage,
            &input.cwd,
            detail,
        )
    };
    let requested = win_path::resolve(root, &input.new_path);
    let outside = || {
        format!(
            "Diff file '{}' resolves outside the review workspace.",
            input.new_path
        )
    };
    if !Path::new(&requested).starts_with(win_path::resolve(root, ".")) {
        return Err(error("path.resolve", outside()));
    }
    let real = |path: &str| {
        std::fs::canonicalize(path).map_err(|_| {
            error(
                "fs.realPath",
                format!("Could not resolve diff file '{}'.", input.new_path),
            )
        })
    };
    let real_root = real(root)?;
    let target = real(&requested)?;
    if !target.starts_with(&real_root) {
        return Err(error("fs.realPath", outside()));
    }
    if internal(&target) {
        return Err(error(
            "fs.realPath",
            format!("Diff file '{}' is not available.", input.new_path),
        ));
    }
    let info = std::fs::metadata(&target).map_err(|_| {
        error(
            "fs.stat",
            format!("Could not inspect diff file '{}'.", input.new_path),
        )
    })?;
    if !info.is_file() {
        return Err(error(
            "fs.stat",
            format!("Diff path '{}' is not a file.", input.new_path),
        ));
    }
    if info.len() > FILE_MAX_OUTPUT_BYTES as u64 {
        return Err(error(
            "fs.stat",
            format!(
                "Diff file '{}' exceeds the 1 MB expansion limit.",
                input.new_path
            ),
        ));
    }
    let bytes = std::fs::read(&target).map_err(|_| {
        error(
            "fs.readFile",
            format!("Could not read diff file '{}'.", input.new_path),
        )
    })?;
    if bytes.contains(&0) {
        return Err(error(
            "fs.readFile",
            format!("Cannot expand binary file '{}'.", input.new_path),
        ));
    }
    let contents = String::from_utf8_lossy(&bytes).into_owned();
    let collapsed = collapse_ident(&contents);
    if collapsed == contents {
        return Ok(contents);
    }
    let attribute = review_git(
        "GitVcsDriver.getReviewDiffFileContents.workingTree.ident",
        root,
        &["check-attr", "-z", "ident", "filter", "--", &input.new_path],
        Options::default(),
    )?
    .stdout_lossy();
    let fields: Vec<&str> = attribute.split('\0').collect();
    if fields.get(2) != Some(&"set") || fields.get(5) != Some(&"unspecified") {
        return Ok(contents);
    }
    // A filter literally named "unspecified" reads like no filter.
    let filters = review_git(
        "GitVcsDriver.getReviewDiffFileContents.workingTree.filters",
        root,
        &[
            "config",
            "--name-only",
            "--get-regexp",
            "^filter\\.unspecified\\.",
        ],
        Options {
            allow_nonzero: true,
            ..Options::default()
        },
    )?;
    if filters.code != 1 || !filters.stdout.is_empty() {
        return Ok(contents);
    }
    // A keyword probe runs the ident conversion once on the real path.
    let path_arg = format!("--path={}", input.new_path);
    let hash = |operation: &str, probe: &str| {
        review_git(
            operation,
            root,
            &["hash-object", "--stdin", &path_arg],
            Options {
                stdin: Some(probe.as_bytes()),
                ..Options::default()
            },
        )
    };
    let canonical = hash(
        "GitVcsDriver.getReviewDiffFileContents.workingTree.canonicalHash",
        "$Id: probe $",
    )?;
    let plain = hash(
        "GitVcsDriver.getReviewDiffFileContents.workingTree.collapsedHash",
        "$Id$",
    )?;
    Ok(if canonical.stdout == plain.stdout {
        collapsed
    } else {
        contents
    })
}

/// `review.getDiffFileContents`: both sides of a file, to expand its diff.
pub fn file_contents(input: &ContentsInput, internal: Internal<'_>) -> Result<Value, Failed> {
    let root = review_git(
        "GitVcsDriver.getReviewDiffFileContents.repositoryRoot",
        &input.cwd,
        &["rev-parse", "--show-toplevel"],
        Options::default(),
    )?
    .stdout_lossy();
    let root = root.strip_suffix('\n').unwrap_or(&root);
    if root.is_empty() {
        return Err(contents_error(
            input,
            "Could not resolve the Git repository root.",
        ));
    }
    let new = input.change_type == "new";
    let deleted = input.change_type == "deleted";
    let side = |absent: bool, revision: &str, path: &str| {
        if absent {
            Ok(String::new())
        } else {
            read_revision(input, revision, path)
        }
    };
    if input.source_kind == "commit" {
        let Some(head) = input.head_ref.as_deref() else {
            return Err(contents_error(
                input,
                "Selected commit is no longer available.",
            ));
        };
        let (sha, parent) = resolve_commit(&input.cwd, head)?;
        if input.base_ref.as_deref() != Some(parent.as_str()) {
            return Err(contents_error(
                input,
                "Selected commit changed. Refresh the comparison.",
            ));
        }
        return Ok(json!({
            "oldContents": side(new, &parent, &input.old_path)?,
            "newContents": side(deleted, &sha, &input.new_path)?,
        }));
    }
    let old_revision = if input.source_kind == "working-tree" {
        input.base_ref.clone().unwrap_or_else(|| "HEAD".to_string())
    } else {
        resolve_review_merge_base(&input.cwd, None, input.base_ref.as_deref())?.merge_base
    };
    // Node reads both at once, so the file system's refusal, which comes first,
    // is the one it reports.
    let current = if deleted {
        String::new()
    } else {
        read_worktree_file(input, root, internal)?
    };
    let old = side(new, &old_revision, &input.old_path)?;
    Ok(json!({"oldContents": old, "newContents": current}))
}
