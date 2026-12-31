//! What an undo must leave alone: files that were ignored when it started.
//! The safety snapshot does not hold them, so neither `git restore` nor
//! `git clean` may touch them, even once the restored rules no longer ignore
//! them.

use std::{collections::HashSet, ffi::OsStr, path::Path};

use crate::runner::{GitError, GitOutput, run_git_large};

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

/// The ignored files and folders, as they were before anything changed.
pub(crate) struct Kept {
    ignored: HashSet<String>,
    /// Every folder that holds one of them.
    holders: HashSet<String>,
}

impl Kept {
    pub(crate) fn read(cwd: &Path, scope: &[String]) -> Result<Self, GitError> {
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
        let ignored: HashSet<String> = ignored.iter().map(|path| folded(path)).collect();
        let holders = ignored
            .iter()
            .flat_map(|path| {
                path.match_indices('/')
                    .map(|(end, _)| path[..end].to_string())
            })
            .collect();
        Ok(Self { ignored, holders })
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
        const OTHERS: [&str; 4] = ["ls-files", "--others", "--exclude-standard", "-z"];
        let mut folders = OTHERS.to_vec();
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
                    listed(cwd, &OTHERS, &inside)?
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
    let mut args = vec!["clean", flags, "--"];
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
