//! What an undo must leave alone: files that were ignored when it started.
//! The safety snapshot does not hold them, so neither `git restore` nor
//! `git clean` may touch them, even once the restored rules no longer ignore
//! them. Nor files the undone snapshot's own rules ignored, nor anything behind
//! a junction made since it.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::runner::{GitError, GitOutput, run_git_large, run_process_git};

const CHANGED: [&str; 5] = ["diff", "--name-only", "-z", "--relative", "--no-renames"];
const UNTRACKED: [&str; 4] = ["ls-files", "--others", "--exclude-standard", "-z"];

/// Command lines are short on Windows, so paths are passed some at a time.
const BATCH_CHARS: usize = 20_000;

/// Paths of one NUL-separated listing, relative to `cwd`; folders end in `/`.
fn listed(cwd: &Path, args: &[&str], specs: &[String]) -> Result<Vec<String>, GitError> {
    let mut all: Vec<&str> = args.to_vec();
    all.push("--");
    all.extend(specs.iter().map(String::as_str));
    let output = run_git_large("checkpoint list", cwd, &all, &[], false)?;
    Ok(output
        .stdout_lossy()
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(str::to_string)
        .collect())
}

fn folded(path: &str) -> String {
    if cfg!(any(windows, target_os = "macos")) {
        path.to_lowercase()
    } else {
        path.to_string()
    }
}

/// Which of `entries` (relative to `cwd`) the `.gitignore` files of the
/// snapshot `oid` ignore.
fn ignored_by(cwd: &Path, oid: &str, entries: &[String]) -> Result<Vec<String>, GitError> {
    if entries.is_empty() {
        return Ok(Vec::new());
    }
    let read = |args: &[&str]| {
        run_git_large("checkpoint ignore rules", cwd, args, &[], false)
            .map(|output| output.stdout_lossy().trim_end_matches('\n').to_string())
    };
    let git_dir = read(&["rev-parse", "--absolute-git-dir"])?;
    let prefix = read(&["rev-parse", "--show-prefix"])?;
    let rules = Scratch::new()?;
    let tree = read(&["ls-tree", "-r", "--full-tree", "--name-only", "-z", oid])?;
    for file in tree.split('\0') {
        let name = file.rsplit('/').next().unwrap_or_default();
        if !name.eq_ignore_ascii_case(".gitignore") {
            continue;
        }
        let blob = run_git_large(
            "checkpoint ignore rules",
            cwd,
            &["cat-file", "blob", &format!("{oid}:{file}")],
            &[],
            false,
        )?;
        let copy = rules.0.join(file);
        if let Some(parent) = copy.parent() {
            fs::create_dir_all(parent).map_err(|error| failed(error.to_string()))?;
        }
        fs::write(&copy, &blob.stdout).map_err(|error| failed(error.to_string()))?;
    }
    let stdin: String = entries
        .iter()
        .map(|entry| format!("{prefix}{entry}\0"))
        .collect();
    // Exits 1 when none of them is ignored.
    let output = run_process_git(
        &rules.0,
        &[
            &format!("--git-dir={git_dir}"),
            &format!("--work-tree={}", rules.0.display()),
            "check-ignore",
            "--no-index",
            "--stdin",
            "-z",
        ],
        Some(stdin.as_bytes()),
        256 * 1024 * 1024,
        Duration::from_secs(60),
    )?;
    if !matches!(output.code, 0 | 1) {
        return Err(failed(output.stderr_lossy().trim().to_string()));
    }
    Ok(output
        .stdout_lossy()
        .split('\0')
        .filter_map(|path| path.strip_prefix(&prefix))
        .filter(|path| !path.is_empty())
        .map(str::to_string)
        .collect())
}

/// When the snapshot's commit was made, to tell what was written since.
fn made_at(cwd: &Path, oid: &str) -> Result<SystemTime, GitError> {
    let output = run_git_large(
        "checkpoint captured at",
        cwd,
        &[
            "-c",
            "log.showSignature=false",
            "log",
            "--no-walk",
            "--format=%ct",
            oid,
        ],
        &[],
        false,
    )?;
    let seconds = output
        .stdout_lossy()
        .trim()
        .parse()
        .map_err(|_| failed("checkpoint without a time".to_string()))?;
    Ok(UNIX_EPOCH + Duration::from_secs(seconds))
}

/// Which of `entries` were not written since the snapshot `oid` and read to
/// Git as it holds them. A restore would still rewrite their line endings,
/// though no turn touched them.
fn untouched(cwd: &Path, oid: &str, entries: Vec<String>) -> Result<Vec<String>, GitError> {
    if entries.is_empty() {
        return Ok(Vec::new());
    }
    let since = made_at(cwd, oid)?;
    let older: BTreeSet<String> = entries
        .into_iter()
        // `--stdin-paths` reads a line as a quoted or a plain path.
        .filter(|entry| !entry.starts_with('"') && !entry.contains('\n'))
        .filter(|entry| {
            fs::metadata(cwd.join(entry)).is_ok_and(|meta| {
                meta.is_file() && meta.modified().is_ok_and(|written| written < since)
            })
        })
        .collect();
    if older.is_empty() {
        return Ok(Vec::new());
    }
    let tree = run_git_large(
        "checkpoint tree",
        cwd,
        &["ls-tree", "-r", "-z", oid],
        &[],
        false,
    )?
    .stdout_lossy()
    .to_string();
    let held: HashMap<&str, &str> = tree
        .split('\0')
        .filter_map(|line| line.split_once('\t'))
        .filter_map(|(entry, path)| Some((path, entry.split(' ').nth(2)?)))
        .collect();
    let snapshotted: Vec<String> = older
        .into_iter()
        .filter(|entry| held.contains_key(entry.as_str()))
        .collect();
    if snapshotted.is_empty() {
        return Ok(Vec::new());
    }
    // `hash-object` applies the path's line-ending rules and filters, as
    // capture did. It reads `--stdin-paths` from the repository's root,
    // whatever folder it runs in.
    let prefix = run_git_large(
        "checkpoint folder",
        cwd,
        &["rev-parse", "--show-prefix"],
        &[],
        false,
    )?
    .stdout_lossy()
    .trim_end_matches(['\r', '\n'])
    .to_string();
    let stdin: String = snapshotted
        .iter()
        .map(|entry| format!("{prefix}{entry}\n"))
        .collect();
    let hashed = run_process_git(
        cwd,
        &["-c", "core.safecrlf=false", "hash-object", "--stdin-paths"],
        Some(stdin.as_bytes()),
        256 * 1024 * 1024,
        Duration::from_secs(120),
    )?;
    if hashed.code != 0 {
        return Err(failed(hashed.stderr_lossy().trim().to_string()));
    }
    Ok(snapshotted
        .iter()
        .zip(hashed.stdout_lossy().lines())
        .filter(|(entry, oid)| held.get(entry.as_str()) == Some(oid))
        .map(|(entry, _)| entry.clone())
        .collect())
}

/// A temporary folder that goes when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Result<Self, GitError> {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos());
        let path =
            std::env::temp_dir().join(format!("ocean-ignore-{}-{unique}", std::process::id()));
        fs::create_dir(&path).map_err(|error| failed(error.to_string()))?;
        Ok(Self(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Git for Windows goes through a junction: restore writes, and clean deletes,
/// the files it points at. Removes the links made since the snapshot `oid`
/// among the folders either would touch.
pub(crate) fn remove_new_links(cwd: &Path, oid: &str, scope: &[String]) -> Result<(), GitError> {
    if !cfg!(windows) {
        return Ok(());
    }
    let mut changed = CHANGED.to_vec();
    changed.extend(["--ignore-submodules=all", oid]);
    let mut folders = BTreeSet::new();
    for entry in listed(cwd, &changed, scope)?
        .into_iter()
        .chain(listed(cwd, &UNTRACKED, scope)?)
    {
        for (end, _) in entry.match_indices('/') {
            folders.insert(entry[..end].to_string());
        }
    }
    let mut since = None;
    // A folder sorts before what it holds, which is then no longer behind a link.
    for folder in folders {
        let path = cwd.join(&folder);
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_symlink() {
            continue;
        }
        let since = match since {
            Some(since) => since,
            None => *since.insert(made_at(cwd, oid)?),
        };
        if meta.created().is_ok_and(|made| made >= since) {
            fs::remove_dir(&path)
                .or_else(|_| fs::remove_file(&path))
                .map_err(|error| failed(format!("could not remove the link {folder}: {error}")))?;
        }
    }
    Ok(())
}

/// The ignored files and folders, as they were before anything changed.
pub(crate) struct Kept {
    ignored: HashSet<String>,
    /// Every folder that holds one of them.
    holders: HashSet<String>,
    /// Files the restore must pass over: staged since a snapshot whose rules
    /// ignored them, or not written since it.
    left_alone: Vec<String>,
}

impl Kept {
    pub(crate) fn read(cwd: &Path, scope: &[String], target_oid: &str) -> Result<Self, GitError> {
        let ignored = listed(
            cwd,
            &[
                "ls-files",
                "--others",
                "--ignored",
                "--exclude-standard",
                "--directory",
                "-z",
            ],
            scope,
        )?;
        let mut ignored: HashSet<String> = ignored.iter().map(|path| folded(path)).collect();
        // A file the snapshot's rules ignored is not in it: staged since, the
        // restore would delete it as one the snapshot lacks.
        let mut added = CHANGED.to_vec();
        added.extend([
            "--cached",
            "--ita-visible-in-index",
            "--diff-filter=A",
            target_oid,
        ]);
        let mut left_alone = ignored_by(cwd, target_oid, &listed(cwd, &added, scope)?)?;
        let mut cached = CHANGED.to_vec();
        cached.push("--cached");
        let mut dirty = listed(cwd, &UNTRACKED, scope)?;
        dirty.extend(listed(cwd, &["ls-files", "--modified", "-z"], scope)?);
        dirty.extend(listed(cwd, &cached, scope)?);
        left_alone.extend(untouched(cwd, target_oid, dirty)?);
        ignored.extend(left_alone.iter().map(|path| folded(path)));
        let holders = ignored
            .iter()
            .flat_map(|path| {
                path.match_indices('/')
                    .map(|(end, _)| path[..end].to_string())
            })
            .collect();
        Ok(Self {
            ignored,
            holders,
            left_alone,
        })
    }

    /// Whether `path` is one of them, or lies inside one.
    fn covers(&self, path: &str) -> bool {
        let path = folded(path);
        self.ignored.contains(&path)
            || path
                .match_indices('/')
                .any(|(end, _)| self.ignored.contains(&path[..=end]))
    }

    fn holds(&self, folder: &str) -> bool {
        self.holders.contains(folded(folder).trim_end_matches('/'))
    }

    /// Pathspecs that keep the restore off the files left alone.
    pub(crate) fn left_alone_exclusions(&self) -> impl Iterator<Item = String> {
        self.left_alone
            .iter()
            .map(|path| format!(":(exclude,literal){path}"))
    }

    /// The paths of the snapshot that would be written over or replace one.
    pub(crate) fn clashes(&self, cwd: &Path, target_oid: &str) -> Result<Vec<String>, GitError> {
        if self.ignored.is_empty() {
            return Ok(Vec::new());
        }
        let tree = listed(
            cwd,
            &["ls-tree", "-r", "--name-only", "-z", target_oid],
            &[],
        )?;
        Ok(tree
            .into_iter()
            .filter(|path| {
                let found = folded(path);
                self.ignored.contains(&found)
                    || self.holders.contains(&found)
                    // Inside an ignored folder, a file the folder does not have is free.
                    || (self.covers(path) && cwd.join(path).symlink_metadata().is_ok())
            })
            .collect())
    }

    /// The untracked paths a cleanup may remove.
    pub(crate) fn removable(&self, cwd: &Path, scope: &[String]) -> Result<Vec<String>, GitError> {
        // With nothing to protect, Git cleans the whole scope as it always did.
        if self.ignored.is_empty() {
            return Ok(Vec::new());
        }
        let mut folders = UNTRACKED.to_vec();
        folders.push("--directory");
        let mut removable = Vec::new();
        for entry in listed(cwd, &folders, scope)? {
            if self.covers(&entry) {
                continue;
            }
            // "./" is the workspace itself, which Git cannot be asked to remove.
            let own = entry == "./";
            if own || (entry.ends_with('/') && self.holds(&entry)) {
                let mut inside = vec![if own {
                    ".".to_string()
                } else {
                    format!(":(literal){entry}")
                }];
                inside.extend(scope.iter().skip(1).cloned());
                removable.extend(
                    listed(cwd, &UNTRACKED, &inside)?
                        .into_iter()
                        .filter(|path| !self.covers(path)),
                );
            } else {
                removable.push(entry);
            }
        }
        Ok(removable)
    }
}

fn clean(cwd: &Path, flags: &str, specs: &[String]) -> Result<GitOutput, GitError> {
    let mut args = vec!["clean", flags];
    // `> NUL` in a POSIX shell makes a real file on Windows, which Git can
    // neither read nor remove: a clean that meets one fails, and the undo with it.
    if cfg!(windows) {
        args.extend(["-e", "[nN][uU][lL]"]);
    }
    args.push("--");
    args.extend(specs.iter().map(String::as_str));
    run_git_large(
        "checkpoint clean",
        cwd,
        &args,
        &[("LC_ALL", OsStr::new("C"))],
        true,
    )
}

/// `paths` as literal pathspecs, with the scope's exclusions on each batch.
fn batches(paths: &[String], scope: &[String]) -> Vec<Vec<String>> {
    let mut batches: Vec<Vec<String>> = Vec::new();
    let mut length = BATCH_CHARS;
    for path in paths {
        if length + path.len() > BATCH_CHARS {
            batches.push(scope.iter().skip(1).cloned().collect());
            length = 0;
        }
        length += path.len() + 12;
        if let Some(batch) = batches.last_mut() {
            batch.push(format!(":(literal){path}"));
        }
    }
    batches
}

fn failed(detail: String) -> GitError {
    GitError::Io {
        operation: "checkpoint.clean".to_string(),
        detail,
    }
}

/// Removes what the snapshot does not have, as Node does: again while rules
/// that went away expose more, and an error when something could not be removed.
pub(crate) fn remove_untracked(cwd: &Path, kept: &Kept, scope: &[String]) -> Result<(), GitError> {
    for pass in 0..5 {
        let all = if kept.ignored.is_empty() {
            vec![scope.to_vec()]
        } else {
            batches(&kept.removable(cwd, scope)?, scope)
        };
        let mut removed = false;
        for specs in all {
            if pass == 4 {
                if clean(cwd, "-dn", &specs)?
                    .stdout_lossy()
                    .contains("Would remove ")
                {
                    return Err(failed(
                        "Could not clean the checkpoint workspace: untracked files remain."
                            .to_string(),
                    ));
                }
                continue;
            }
            let cleaned = clean(cwd, "-fd", &specs)?;
            if cleaned.code != 0 {
                let detail = cleaned.stderr_lossy().trim().to_string();
                return Err(failed(if detail.is_empty() {
                    "Could not clean the checkpoint workspace.".to_string()
                } else {
                    detail
                }));
            }
            // Removing the workspace itself is not progress, and it comes back.
            removed |= cleaned
                .stdout_lossy()
                .lines()
                .any(|line| line.starts_with("Removing ") && line != "Removing ./");
            std::fs::create_dir_all(cwd).map_err(|error| failed(error.to_string()))?;
        }
        if !removed {
            break;
        }
    }
    Ok(())
}
