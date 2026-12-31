//! The patches between two checkpoints, and which of their paths the turn made
//! itself, as Node's `GitVcsDriver.checkpoints.diffCheckpoints` and
//! `listAuthoredPaths`.

use std::{
    collections::{HashMap, HashSet},
    path::Path,
    time::Duration,
};

use crate::checkpoint::validate_checkpoint_ref;
use crate::runner::{GitError, GitOutput, run_process_git};

/// Node's `CHECKPOINT_DIFF_MAX_OUTPUT_BYTES`.
pub const DIFF_MAX_BYTES: usize = 10_000_000;
/// What is read before the patch is cut to its limit.
const READ_MAX_BYTES: usize = 64 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(30);
const HEAD_MOVES_SCAN_LIMIT: usize = 512;

fn run(
    cwd: &str,
    args: &[&str],
    stdin: Option<&str>,
    timeout: Duration,
) -> Result<GitOutput, GitError> {
    run_process_git(
        Path::new(cwd),
        args,
        stdin.map(str::as_bytes),
        READ_MAX_BYTES,
        timeout,
    )
}

fn checked(cwd: &str, args: &[&str], stdin: Option<&str>) -> Result<String, GitError> {
    let output = run(cwd, args, stdin, TIMEOUT)?;
    if output.code != 0 {
        return Err(GitError::Exit {
            operation: "checkpoint diff".to_string(),
            code: output.code,
            stderr: output.stderr_lossy(),
        });
    }
    if output.stdout.len() > DIFF_MAX_BYTES {
        return Err(GitError::OutputLimit {
            operation: "checkpoint diff".to_string(),
            limit: DIFF_MAX_BYTES,
            observed: output.stdout.len(),
        });
    }
    Ok(output.stdout_lossy())
}

pub struct Comparison<'a> {
    pub cwd: &'a str,
    pub from: &'a str,
    pub to: &'a str,
    pub ignore_whitespace: bool,
    /// Nested checkouts, which have checkpoints of their own.
    pub exclude: &'a [String],
}

/// Where the turn started: a checkpoint keeps HEAD as its second parent, which
/// stands for the turn's start when it was taken from the baseline given.
fn turn_start(comparison: &Comparison<'_>) -> Result<String, GitError> {
    let from = format!("{}^{{commit}}", comparison.from);
    let started = format!("{}^2", comparison.to);
    let output = run(
        comparison.cwd,
        &[
            "-c",
            "log.showSignature=false",
            "log",
            "--no-walk=unsorted",
            "--format=%H %P",
            &from,
            &started,
        ],
        None,
        TIMEOUT,
    )?;
    let text = output.stdout_lossy();
    let mut lines = text.trim_end().split('\n');
    let from_line = lines.next().unwrap_or_default();
    let mut start_line = lines.next().unwrap_or_default().split(' ');
    let start = start_line.next().unwrap_or_default();
    let started_from = start_line.nth(1);
    Ok(
        if output.code == 0 && started_from == from_line.split(' ').next() {
            start.to_string()
        } else {
            comparison.from.to_string()
        },
    )
}

fn exclusions(exclude: &[String]) -> Vec<String> {
    exclude
        .iter()
        .map(|path| format!(":(exclude,literal){path}"))
        .collect()
}

/// The patch, or with `numstat` the changed paths and their counts. A patch is
/// cut at `max_bytes`; a longer list is an error. `paths` narrows it, and an
/// empty list of them means nothing.
pub fn diff(
    comparison: &Comparison<'_>,
    numstat: bool,
    paths: Option<&[String]>,
    max_bytes: usize,
) -> Result<Vec<u8>, GitError> {
    validate_checkpoint_ref(comparison.from)?;
    validate_checkpoint_ref(comparison.to)?;
    if paths.is_some_and(<[String]>::is_empty) {
        return Ok(Vec::new());
    }
    let from = format!("{}^{{commit}}", turn_start(comparison)?);
    let to = format!("{}^{{commit}}", comparison.to);
    let mut args = vec![
        "-c",
        "diff.relative=false",
        "-c",
        "diff.suppressBlankEmpty=false",
        "diff",
    ];
    if numstat {
        args.extend(["--numstat", "-z"]);
    } else {
        args.push("--patch");
    }
    args.extend([
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--ignore-submodules=none",
        "--submodule=short",
        "--src-prefix=a/",
        "--dst-prefix=b/",
    ]);
    if comparison.ignore_whitespace {
        args.push("--ignore-all-space");
    }
    args.extend([from.as_str(), to.as_str()]);
    // Paths are relative to the repository, while the folder can be inside it.
    let narrowed: Vec<String> = paths
        .unwrap_or_default()
        .iter()
        .map(|path| format!(":(top,literal){path}"))
        .collect();
    let excluded = exclusions(comparison.exclude);
    if paths.is_some() {
        args.push("--");
        args.extend(narrowed.iter().chain(&excluded).map(String::as_str));
    } else if !excluded.is_empty() {
        args.extend(["--", ":(top)"]);
        args.extend(excluded.iter().map(String::as_str));
    }
    let output = run(comparison.cwd, &args, None, TIMEOUT)?;
    if output.code != 0 {
        return Err(GitError::Exit {
            operation: "checkpoint diff".to_string(),
            code: output.code,
            stderr: output.stderr_lossy(),
        });
    }
    let mut bytes = output.stdout;
    if bytes.len() > max_bytes {
        if numstat {
            return Err(GitError::OutputLimit {
                operation: "checkpoint diff".to_string(),
                limit: max_bytes,
                observed: bytes.len(),
            });
        }
        bytes.truncate(max_bytes);
    }
    Ok(bytes)
}

fn lines(cwd: &str, args: &[&str], stdin: Option<&str>) -> Result<Vec<String>, GitError> {
    let mut all = vec!["-c", "log.showSignature=false"];
    all.extend(args);
    Ok(checked(cwd, &all, stdin)?
        .split('\n')
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect())
}

fn paths_of(cwd: &str, args: &[&str], stdin: Option<&str>) -> Result<Vec<String>, GitError> {
    let mut all = vec!["-c", "diff.relative=false", "-c", "log.showSignature=false"];
    all.extend(args);
    all.extend([
        "--name-only",
        "-z",
        "--no-renames",
        "--ignore-submodules=none",
        "--no-ext-diff",
    ]);
    Ok(checked(cwd, &all, stdin)?
        .split('\0')
        .map(str::to_string)
        .collect())
}

struct Entry {
    commit: String,
    fetched: bool,
    subject: String,
}

fn reflog_entry(line: &str) -> Entry {
    let mut parts = line.splitn(3, ' ');
    let commit = parts.next().unwrap_or_default().to_string();
    let selector = parts.next().unwrap_or_default();
    Entry {
        commit,
        fetched: selector.starts_with("refs/remotes/"),
        subject: parts.next().unwrap_or_default().to_string(),
    }
}

/// A reflog entry that made its commit here, and did not only move a ref.
fn creates_here(entry: &Entry) -> bool {
    if entry.fetched {
        return false;
    }
    let subject = entry.subject.to_lowercase();
    if subject.is_empty() {
        return false;
    }
    let word_is = |word: &str| {
        subject
            .strip_prefix(word)
            .is_some_and(|rest| !rest.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_'))
    };
    if ["checkout", "reset", "branch", "clone", "fetch"]
        .iter()
        .any(|word| word_is(word))
    {
        return false;
    }
    let moved = ["(start): ", "(finish): ", "(abort): ", "(reset): "]
        .iter()
        .any(|marker| {
            subject
                .find(marker)
                .is_some_and(|at| !subject[..at].contains(':'))
        });
    let forwarded = ["merge", "pull", "rebase", "cherry-pick"]
        .iter()
        .any(|word| word_is(word))
        && subject
            .strip_suffix(": fast-forward")
            .is_some_and(|rest| !rest.contains(['(', ')']));
    !(moved || forwarded)
}

/// Refs under `namespace` that hold any of `commits`. Only the oldest of the set
/// are asked about, since a ref holding a child holds its ancestors.
fn refs_holding(
    cwd: &str,
    commits: &HashSet<String>,
    namespace: &str,
) -> Result<(Vec<String>, Vec<String>), GitError> {
    let listed: String = commits.iter().map(|commit| format!("{commit}\n")).collect();
    let roots: Vec<String> = lines(
        cwd,
        &["rev-list", "--no-walk=unsorted", "--parents", "--stdin"],
        Some(&listed),
    )?
    .iter()
    .filter_map(|line| {
        let mut parts = line.split(' ');
        let commit = parts.next()?;
        (!parts.any(|parent| commits.contains(parent))).then(|| commit.to_string())
    })
    .collect();
    let mut refs = Vec::new();
    let mut seen = HashSet::new();
    for chunk in roots.chunks(256) {
        let mut args = vec!["for-each-ref", "--format=%(refname)"];
        for commit in chunk {
            args.extend(["--contains", commit]);
        }
        args.push(namespace);
        let output = run(cwd, &args, None, TIMEOUT)?;
        if output.code != 0 {
            return Err(GitError::Exit {
                operation: "checkpoint diff".to_string(),
                code: output.code,
                stderr: output.stderr_lossy(),
            });
        }
        // A name that is not UTF-8 would not survive the round trip.
        let Ok(text) = std::str::from_utf8(&output.stdout) else {
            let all = if namespace == "refs/heads" {
                "--branches"
            } else {
                "--remotes"
            };
            return Ok((vec![all.to_string()], Vec::new()));
        };
        for name in text.split('\n').filter(|name| !name.is_empty()) {
            if seen.insert(name.to_string()) {
                refs.push(name.to_string());
            }
        }
    }
    Ok((Vec::new(), refs))
}

/// The reflog entries of `refs` since the turn began.
fn walk_reflogs(
    cwd: &str,
    since: &str,
    revisions: &[&str],
    refs: &[String],
) -> Result<Vec<Entry>, GitError> {
    let age = format!("--max-age={since}");
    let mut args = vec!["log", "--walk-reflogs"];
    args.extend(revisions);
    // A listed ref may be pruned before this walk reads it.
    args.extend([
        age.as_str(),
        "--format=%H %gD %gs",
        "--ignore-missing",
        "--stdin",
    ]);
    Ok(lines(cwd, &args, Some(&format!("{}\n", refs.join("\n"))))?
        .iter()
        .map(|line| reflog_entry(line))
        .collect())
}

/// Commits a fetch delivered during the turn that no reflog shows being made
/// here.
fn imported(
    cwd: &str,
    since: &str,
    start_head: &str,
    candidates: &HashSet<String>,
) -> Result<HashSet<String>, GitError> {
    let (revisions, refs) = refs_holding(cwd, candidates, "refs/remotes")?;
    if revisions.is_empty() && refs.is_empty() {
        return Ok(HashSet::new());
    }
    let revisions: Vec<&str> = revisions.iter().map(String::as_str).collect();
    // A push records commits this repository already had.
    let tips: HashSet<String> = walk_reflogs(cwd, since, &revisions, &refs)?
        .into_iter()
        .filter(|entry| entry.fetched && entry.subject != "update by push")
        .map(|entry| entry.commit)
        .collect();
    if tips.is_empty() {
        return Ok(tips);
    }
    let mut asked: Vec<&str> = tips.iter().map(String::as_str).collect();
    let but = format!("^{start_head}");
    asked.push(&but);
    let age = format!("--max-age={since}");
    let fetched: HashSet<String> = lines(
        cwd,
        &["rev-list", &age, "--stdin"],
        Some(&format!("{}\n", asked.join("\n"))),
    )?
    .into_iter()
    .filter(|commit| candidates.contains(commit))
    .collect();
    if fetched.is_empty() {
        return Ok(fetched);
    }
    // Every worktree's HEAD reflog is read: a detached one may have moved on.
    let (revisions, refs) = refs_holding(cwd, &fetched, "refs/heads")?;
    let mut every = vec!["--exclude=refs/*", "--all"];
    every.extend(revisions.iter().map(String::as_str));
    let made: HashSet<String> = walk_reflogs(cwd, since, &every, &refs)?
        .into_iter()
        .filter(creates_here)
        .map(|entry| entry.commit)
        .collect();
    Ok(fetched
        .into_iter()
        .filter(|commit| !made.contains(commit))
        .collect())
}

/// Paths more than one parent of a merge changed, for Git too old to remerge.
fn merge_shared(cwd: &str, args: &[&str], stdin: Option<&str>) -> Result<Vec<String>, GitError> {
    let mut all = vec!["rev-list", "--merges", "--parents"];
    all.extend(args);
    let mut shared = Vec::new();
    for merge in lines(cwd, &all, stdin)? {
        let parents: Vec<&str> = merge.split(' ').skip(1).collect();
        let mut octopus = vec!["merge-base", "--octopus"];
        octopus.extend(&parents);
        // Unrelated histories have no base; the combined diff still applies.
        let Some(base) = lines(cwd, &octopus, None)
            .ok()
            .and_then(|found| found.into_iter().next())
        else {
            continue;
        };
        let mut counts: HashMap<String, usize> = HashMap::new();
        for parent in parents {
            let changed: HashSet<String> = paths_of(cwd, &["diff", &base, parent], None)?
                .into_iter()
                .collect();
            for path in changed.into_iter().filter(|path| !path.is_empty()) {
                *counts.entry(path).or_default() += 1;
            }
        }
        shared.extend(
            counts
                .into_iter()
                .filter(|(_, count)| *count > 1)
                .map(|(path, _)| path),
        );
    }
    Ok(shared)
}

fn supports_remerge(cwd: &str) -> bool {
    checked(cwd, &["version"], None)
        .ok()
        .and_then(|text| {
            let mut numbers = text.strip_prefix("git version ")?.split('.');
            let major: u32 = numbers.next()?.parse().ok()?;
            let minor: u32 = numbers.next()?.parse().ok()?;
            Some(major > 2 || (major == 2 && minor >= 36))
        })
        .unwrap_or(false)
}

fn commit_paths(
    cwd: &str,
    remerge: bool,
    args: &[&str],
    stdin: Option<&str>,
) -> Result<Vec<String>, GitError> {
    let mut log = vec!["log"];
    log.extend(args);
    log.push("--format=");
    log.push(if remerge {
        "--diff-merges=remerge"
    } else {
        "--cc"
    });
    let mut found = paths_of(cwd, &log, stdin)?;
    if !remerge {
        found.extend(merge_shared(cwd, args, stdin)?);
    }
    Ok(found)
}

/// The paths the turn changed itself, when HEAD moved during it: what a pull or
/// rebase brought in is not its work. `None` keeps every changed path.
pub fn authored_paths(comparison: &Comparison<'_>) -> Result<Option<HashSet<String>>, GitError> {
    let cwd = comparison.cwd;
    let start = turn_start(comparison)?;
    let from = format!("{start}^{{commit}}");
    let to = format!("{}^{{commit}}", comparison.to);
    let heads = checked(
        cwd,
        &["log", "--no-walk=unsorted", "--format=%ct %P", &from, &to],
        None,
    )?;
    let mut rows = heads.trim_end().split('\n').map(|line| {
        let mut parts = line.split(' ');
        (
            parts.next().unwrap_or_default().to_string(),
            parts.next().unwrap_or_default().to_string(),
        )
    });
    let (captured_at, start_head) = rows.next().unwrap_or_default();
    let (_, end_head) = rows.next().unwrap_or_default();
    if start_head.is_empty() || end_head.is_empty() || start_head == end_head {
        return Ok(None);
    }
    let remerge = supports_remerge(cwd);
    let age = format!("--max-age={captured_at}");
    let range = format!("{start_head}..{end_head}");
    let recent = lines(cwd, &["rev-list", &age, &range], None)?;
    let mut authored: HashSet<String> = HashSet::new();
    authored.extend(paths_of(cwd, &["diff", &start_head, &from], None)?);
    authored.extend(paths_of(cwd, &["diff", &end_head, &to], None)?);
    let back = format!("{end_head}..{start_head}");
    authored.extend(commit_paths(cwd, remerge, &[&back], None)?);

    // Commits HEAD's own reflog shows being made here are not asked about further.
    let mut unproven: HashSet<String> = recent.iter().cloned().collect();
    if !recent.is_empty() && recent.len() <= HEAD_MOVES_SCAN_LIMIT {
        let count = format!("--max-count={HEAD_MOVES_SCAN_LIMIT}");
        let since = format!("--since=@{captured_at}");
        let probe = run(
            cwd,
            &[
                "-c",
                "log.showSignature=false",
                "log",
                "--walk-reflogs",
                &count,
                "HEAD",
                &since,
                "--format=%H %gD %gs",
            ],
            None,
            Duration::from_secs(1),
        );
        if let Ok(output) = probe
            && output.code == 0
        {
            for line in output.stdout_lossy().split('\n') {
                let entry = reflog_entry(line);
                if creates_here(&entry) {
                    unproven.remove(&entry.commit);
                }
            }
        }
    }
    // Without readable reflogs every recent commit stays the turn's.
    let brought = if unproven.is_empty() {
        HashSet::new()
    } else {
        imported(cwd, &captured_at, &start_head, &unproven).unwrap_or_default()
    };
    let own: String = recent
        .iter()
        .filter(|commit| !brought.contains(*commit))
        .map(|commit| format!("{commit}\n"))
        .collect();
    if !own.is_empty() {
        authored.extend(commit_paths(
            cwd,
            remerge,
            &["--no-walk=unsorted", "--stdin"],
            Some(&own),
        )?);
    }
    authored.remove("");
    Ok(Some(authored))
}
