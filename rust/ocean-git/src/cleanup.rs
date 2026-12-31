//! What storage cleanup asks Git before it removes a worktree
//! (`storageCleanup.ts`). Every answer is read-only, and a command that fails,
//! is cut short or says something unexpected keeps the folder: the caller gets
//! an error or a reason, never a permission.

use std::{
    collections::HashSet,
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use crate::{
    runner::{GitOutput, RunGitOptions, Runner, run_git_with_options},
    win_path,
};

const USUAL_TIMEOUT: Duration = Duration::from_secs(30);
const LIMIT: usize = 64 * 1024;
/// Listings Node reads line by line; one cut short keeps the folder.
const LISTING: usize = 64 * 1024 * 1024;
const FLAGGED_LIMIT: usize = 10_000;

fn run(
    cwd: &str,
    args: &[&str],
    max_bytes: usize,
    stdin: Option<&[u8]>,
    english: bool,
) -> Result<GitOutput, String> {
    let env: &[(&str, &OsStr)] = if english {
        &[("LC_ALL", OsStr::new("C")), ("LANGUAGE", OsStr::new("C"))]
    } else {
        &[]
    };
    let options = RunGitOptions {
        timeout: Some(USUAL_TIMEOUT),
        max_output_bytes: max_bytes,
        cut_at_limit: true,
        ..RunGitOptions::new(Runner::Driver, true)
    };
    run_git_with_options("cleanup", Path::new(cwd), args, env, stdin, options)
        .map_err(|error| format!("git: {error}"))
}

/// Node's wording for a command that failed: what Git printed stays out.
const FAILED: &str = "git: Git command exited with a non-zero status.";

/// A command that must succeed and be read whole.
fn read(
    cwd: &str,
    args: &[&str],
    max_bytes: usize,
    stdin: Option<&[u8]>,
) -> Result<String, String> {
    let output = run(cwd, args, max_bytes, stdin, false)?;
    if output.code != 0 {
        return Err(FAILED.into());
    }
    if output.truncated {
        return Err("git: output exceeded the inspection limit".into());
    }
    Ok(output.stdout_lossy())
}

/// How a checkout differs from the branch its chat records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Branch {
    Same,
    /// Not a repository, another branch, or a paused operation.
    Changed,
    /// A detached commit held by no branch, remote or merged pull request.
    Detached,
    /// The branch ref is gone, so nothing resolves its commit.
    Unborn,
}

/// `branchChanged`. `branch` of `None` accepts any.
pub fn branch_changed(
    cwd: &str,
    branch: Option<&str>,
    merged_head: Option<&str>,
) -> Result<Branch, String> {
    let locked = "git: Git index is locked. Status will resume when the index lock is removed.";
    // `None` for a folder that is missing or holds no repository.
    let ask = |args: &[&str], allowed: Option<i32>| -> Result<Option<GitOutput>, String> {
        let output = match run(cwd, args, LIMIT, None, true) {
            Ok(output) => output,
            Err(_) if !Path::new(cwd).exists() => return Ok(None),
            Err(error) => return Err(error),
        };
        if output.code == 0 || Some(output.code) == allowed {
            return Ok(Some(output));
        }
        let stderr = output.stderr_lossy().to_lowercase();
        if stderr.contains("not a git repository")
            || stderr.contains("gitfile does not point to a valid repository")
        {
            return Ok(None);
        }
        Err(FAILED.into())
    };
    let operations = [
        "rebase-merge",
        "rebase-apply",
        "MERGE_HEAD",
        "MERGE_AUTOSTASH",
        "BISECT_LOG",
    ];
    let mut args = vec!["rev-parse", "--git-path", "index"];
    for name in operations {
        args.extend(["--git-path", name]);
    }
    let Some(paths) = ask(&args, None)? else {
        return Ok(Branch::Changed);
    };
    let paths = paths.stdout_lossy();
    let lines: Vec<&str> = paths.trim_end().lines().collect();
    if lines.len() != operations.len() + 1 || lines[0].is_empty() {
        return Ok(Branch::Changed);
    }
    let found = |line: &str| win_path::resolve(cwd, line);
    if Path::new(&format!("{}.lock", found(lines[0]))).exists() {
        return Err(locked.into());
    }
    // A paused merge can have clean status and hold edits only in its autostash.
    if lines[1..]
        .iter()
        .any(|state| Path::new(&found(state)).exists())
    {
        return Ok(Branch::Changed);
    }
    let Some(head) = ask(&["symbolic-ref", "--quiet", "HEAD"], Some(1))? else {
        return Ok(Branch::Changed);
    };
    // Removal keeps branches but drops a detached HEAD.
    if head.code != 0 {
        let args = [
            "rev-list",
            "--max-count=1",
            "HEAD",
            "--not",
            "--branches",
            "--remotes",
        ];
        let Some(unreachable) = ask(&args, None)? else {
            return Ok(Branch::Changed);
        };
        let commit = unreachable.stdout_lossy();
        let commit = commit.trim();
        return Ok(if commit.is_empty() || Some(commit) == merged_head {
            Branch::Same
        } else {
            Branch::Detached
        });
    }
    let name = head.stdout_lossy();
    let name = name.trim_matches(|c: char| c.is_ascii_whitespace());
    let Some(born) = ask(&["rev-parse", "--verify", "--quiet", name], Some(1))? else {
        return Ok(Branch::Changed);
    };
    if born.code != 0 {
        return Ok(Branch::Unborn);
    }
    let short = name.strip_prefix("refs/heads/");
    Ok(match branch {
        Some(branch) if short != Some(branch) => Branch::Changed,
        _ => Branch::Same,
    })
}

/// A file name Git wrote in C quotes.
fn unquote(name: &str) -> String {
    let Some(inner) = name
        .strip_prefix('"')
        .and_then(|name| name.strip_suffix('"'))
    else {
        return name.to_string();
    };
    let mut bytes = Vec::new();
    let mut chars = inner.bytes().peekable();
    while let Some(byte) = chars.next() {
        if byte != b'\\' {
            bytes.push(byte);
            continue;
        }
        match chars.next() {
            Some(b'n') => bytes.push(b'\n'),
            Some(b't') => bytes.push(b'\t'),
            Some(b'r') => bytes.push(b'\r'),
            Some(digit @ b'0'..=b'7') => {
                let mut value = u32::from(digit - b'0');
                for _ in 0..2 {
                    if let Some(next @ b'0'..=b'7') = chars.peek().copied() {
                        chars.next();
                        value = value * 8 + u32::from(next - b'0');
                    }
                }
                bytes.push(value as u8);
            }
            Some(other) => bytes.push(other),
            None => bytes.push(b'\\'),
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// A submodule entry of an index.
#[derive(Debug, Clone)]
pub struct Gitlink {
    pub repository: String,
    pub file: String,
}

/// Status and a plain removal both skip assume-unchanged and skip-worktree
/// files.
fn hidden_change(
    cwd: &str,
    mut gitlinks: Option<&mut Vec<Gitlink>>,
) -> Result<Option<String>, String> {
    let sparse = read(
        cwd,
        &[
            "config",
            "--type=bool",
            "--default=false",
            "core.sparseCheckout",
        ],
        LIMIT,
        None,
    )?;
    // A sparse checkout flags every file outside its cone.
    let sparse = sparse.trim() == "true";
    let listing = run(
        cwd,
        &["-c", "core.quotePath=false", "ls-files", "-s", "-v"],
        LISTING,
        None,
        false,
    )?;
    if listing.code != 0 {
        return Err(FAILED.into());
    }
    let overflow = "hidden tracked files exceed the inspection limit";
    if listing.truncated {
        return Ok(Some(overflow.into()));
    }
    let listing = listing.stdout_lossy();
    let mut flagged: Vec<(&str, &str, &str)> = Vec::new();
    for line in listing.lines() {
        let Some((meta, file)) = line.split_once('\t') else {
            continue;
        };
        let mut fields = meta.split(' ');
        let (Some(tag), Some(mode), Some(id)) = (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if mode == "160000" {
            if let Some(gitlinks) = gitlinks.as_deref_mut() {
                if gitlinks.len() >= FLAGGED_LIMIT {
                    return Ok(Some("submodule inspection exceeded the limit".into()));
                }
                gitlinks.push(Gitlink {
                    repository: cwd.to_string(),
                    file: unquote(file),
                });
            }
            continue;
        }
        let lower = tag.len() == 1 && tag.bytes().all(|b| b.is_ascii_lowercase());
        if !lower && (sparse || tag != "S") {
            continue;
        }
        if flagged.len() >= FLAGGED_LIMIT {
            return Ok(Some(overflow.into()));
        }
        flagged.push((mode, id, file));
    }
    let reason = |file: &str| format!("has uncommitted changes hidden from git status ({file})");
    // A quoted or undecodable name is not the path on disk.
    if let Some((_, _, file)) = flagged
        .iter()
        .find(|(_, _, file)| file.starts_with('"') || file.contains('\u{fffd}'))
    {
        return Ok(Some(reason(file)));
    }
    let mut files = Vec::new();
    // Without core.symlinks a tracked link is a regular file holding its target.
    let mut link_files = Vec::new();
    for (mode, id, file) in flagged {
        let path = Path::new(cwd).join(file);
        let found = match fs::symlink_metadata(&path) {
            Ok(found) => found,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                continue;
            }
            Err(error) => return Err(format!("could not inspect {file}: {error}")),
        };
        if found.is_symlink() {
            let target = fs::read_link(&path)
                .map_err(|error| format!("could not inspect {file}: {error}"))?;
            if mode != "120000" {
                return Ok(Some(reason(file)));
            }
            // Hashing the path would hash what it points to.
            let target = target.to_string_lossy();
            let hashed = read(
                cwd,
                &["hash-object", "--stdin"],
                LIMIT,
                Some(target.as_bytes()),
            )?;
            if hashed.trim() != id {
                return Ok(Some(reason(file)));
            }
        } else if found.is_file() {
            if mode == "120000" {
                link_files.push((id, file));
            } else {
                files.push((id, file));
            }
        } else {
            return Ok(Some(reason(file)));
        }
    }
    for (entries, plain) in [(files, false), (link_files, true)] {
        if entries.is_empty() {
            continue;
        }
        let mut args = vec!["hash-object"];
        if plain {
            args.push("--no-filters");
        }
        args.push("--stdin-paths");
        let input: String = entries
            .iter()
            .map(|(_, file)| format!("{file}\n"))
            .collect();
        let hashed = read(cwd, &args, 1024 * 1024, Some(input.as_bytes()))?;
        let mut ids = hashed.lines();
        for (id, file) in entries {
            if ids.next() != Some(id) {
                return Ok(Some(reason(file)));
            }
        }
    }
    Ok(None)
}

/// `localChangesReason`: why the files of a checkout keep it, under
/// `keep_when`. `gitlinks` collects the submodule entries seen.
pub fn local_changes(
    cwd: &str,
    keep_when: &str,
    gitlinks: Option<&mut Vec<Gitlink>>,
) -> Result<Option<String>, String> {
    let tracked_only = keep_when == "tracked-changes";
    let status = run(
        cwd,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--ignore-submodules=none",
            if tracked_only {
                "--untracked-files=no"
            } else {
                "--untracked-files=normal"
            },
        ],
        LIMIT,
        None,
        false,
    )?;
    if status.code != 0 {
        return Err(FAILED.into());
    }
    if status.truncated {
        return Ok(Some("local changes exceed the inspection limit".into()));
    }
    let status = status.stdout_lossy();
    let mut records = status.split('\0').filter(|record| !record.is_empty());
    let mut count = 0;
    while let Some(record) = records.next() {
        count += 1;
        // A rename or copy names the old path as the next record.
        if record.bytes().take(2).any(|b| b == b'R' || b == b'C') {
            records.next();
        }
    }
    if count > 0 {
        let files = if count == 1 { "file" } else { "files" };
        return Ok(Some(format!("has uncommitted changes ({count} {files})")));
    }
    if let Some(hidden) = hidden_change(cwd, if tracked_only { None } else { gitlinks })? {
        return Ok(Some(hidden));
    }
    if keep_when != "any-local-files" {
        return Ok(None);
    }
    let ignored = run(
        cwd,
        &[
            "-c",
            "core.quotePath=false",
            "ls-files",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
        ],
        LISTING,
        None,
        false,
    )?;
    if ignored.code != 0 {
        return Err(FAILED.into());
    }
    let listing = ignored.stdout_lossy();
    let first = listing.lines().map(unquote).find(|entry| {
        !entry.is_empty() && entry != "node_modules/" && !entry.ends_with("/node_modules/")
    });
    Ok(match first {
        Some(entry) => Some(format!("has ignored files ({entry})")),
        None if ignored.truncated => Some("has ignored files (too many to list)".into()),
        None => None,
    })
}

/// Every populated submodule's folder, or `None` when the list was cut short.
pub fn submodule_folders(cwd: &str) -> Result<Option<Vec<String>>, String> {
    let listed = run(
        cwd,
        &[
            "submodule",
            "foreach",
            "--recursive",
            "--quiet",
            "printf \"%s\\0\" \"$toplevel/$sm_path\"",
        ],
        LIMIT,
        None,
        false,
    )?;
    if listed.code != 0 {
        return Err(FAILED.into());
    }
    if listed.truncated {
        return Ok(None);
    }
    Ok(Some(
        listed
            .stdout_lossy()
            .split('\0')
            .filter(|folder| !folder.is_empty())
            .map(String::from)
            .collect(),
    ))
}

/// Whether removing a checkout needs `--force` for its submodules, or why they
/// keep it.
pub struct Submodules {
    pub force: bool,
    pub keep: Option<String>,
}

fn real(path: &str) -> Option<String> {
    win_path::real_path(path)
}

fn key(path: &str) -> String {
    let path = win_path::resolve(path, "");
    if cfg!(windows) {
        path.to_lowercase()
    } else {
        path
    }
}

fn inside(root: &str, target: &str) -> bool {
    let (root, target) = (key(root), key(target));
    let separator = if cfg!(windows) { '\\' } else { '/' };
    target.len() > root.len()
        && target.starts_with(&root)
        && (root.ends_with(separator) || target[root.len()..].starts_with(separator))
}

fn walk_submodules(
    cwd: &str,
    keep_when: &str,
    gitlinks: &mut Vec<Gitlink>,
) -> Result<Submodules, String> {
    let kept = |keep: &str| {
        Ok(Submodules {
            force: false,
            keep: Some(keep.to_string()),
        })
    };
    let exceeded = "submodule inspection exceeded the limit";
    let git_dir = |folder: &str| -> Result<String, String> {
        let found = read(
            cwd,
            &["-C", folder, "rev-parse", "--absolute-git-dir"],
            LIMIT,
            None,
        )?;
        Ok(found.trim_end_matches('\n').to_string())
    };
    let modules = Path::new(&git_dir(".")?).join("modules");
    let stored = modules.try_exists().map_err(|e| e.to_string())?;
    let mut paths = Vec::new();
    let declared = Path::new(cwd)
        .join(".gitmodules")
        .try_exists()
        .map_err(|e| e.to_string())?;
    if stored || declared {
        match submodule_folders(cwd)? {
            Some(folders) => paths = folders,
            None => return kept(exceeded),
        }
    } else if gitlinks.is_empty() {
        return Ok(Submodules {
            force: false,
            keep: None,
        });
    }
    // Each submodule's stored history must be on a remote.
    let mut pending: Vec<PathBuf> = vec![modules];
    for submodule in &paths {
        pending.push(PathBuf::from(git_dir(submodule)?));
    }
    let mut visited = HashSet::new();
    while let Some(folder) = pending.pop() {
        if !folder.try_exists().map_err(|e| e.to_string())? {
            continue;
        }
        let shown = folder.to_string_lossy().into_owned();
        let Some(canonical) = real(&shown) else {
            return kept("submodules could not be inspected");
        };
        if !visited.insert(canonical) {
            continue;
        }
        if visited.len() > FLAGGED_LIMIT {
            return kept(exceeded);
        }
        if !folder.is_dir() {
            return kept("submodule repository could not be inspected");
        }
        if folder
            .join("HEAD")
            .try_exists()
            .map_err(|e| e.to_string())?
        {
            let unpushed = run(
                cwd,
                &[
                    "--git-dir",
                    &shown,
                    "--work-tree",
                    cwd,
                    "rev-list",
                    "--max-count=1",
                    "HEAD",
                    // Checkpoint refs hold snapshots, not commits a person could lose.
                    "--exclude=refs/ocean/*",
                    "--all",
                    "--reflog",
                    "--not",
                    "--remotes",
                ],
                LIMIT,
                None,
                false,
            )?;
            if unpushed.code != 0 {
                return Err(FAILED.into());
            }
            if unpushed.truncated {
                return kept(exceeded);
            }
            if !unpushed.stdout_lossy().trim().is_empty() {
                return kept("submodule has commits not on a remote-tracking ref");
            }
            pending.push(folder.join("modules"));
        } else {
            for entry in fs::read_dir(&folder).map_err(|e| e.to_string())? {
                pending.push(entry.map_err(|e| e.to_string())?.path());
            }
        }
    }
    // Files last, to shorten the gap before a forced removal.
    for submodule in &paths {
        if let Some(changes) = local_changes(submodule, keep_when, Some(gitlinks))? {
            return kept(&format!("submodule {changes}"));
        }
    }
    let force = stored || !paths.is_empty();
    if !gitlinks.is_empty() {
        let Some(root) = real(cwd) else {
            return kept("submodules could not be inspected");
        };
        // Status omits files in gitlinks never initialized or deinitialized.
        let populated: HashSet<String> = paths.iter().map(|path| key(path)).collect();
        let mut unchecked = Vec::new();
        for link in gitlinks.iter() {
            let repository = if link.repository == cwd {
                &root
            } else {
                &link.repository
            };
            let submodule = win_path::resolve(repository, &link.file);
            if link.file.contains('\u{fffd}') || !inside(&root, &submodule) {
                return kept("submodules could not be inspected");
            }
            if !populated.contains(&key(&submodule))
                && Path::new(&submodule)
                    .try_exists()
                    .map_err(|e| e.to_string())?
            {
                unchecked.push(submodule);
            }
        }
        let mut inspected = unchecked.len();
        while let Some(target) = unchecked.pop() {
            if inspected > FLAGGED_LIMIT {
                return kept(exceeded);
            }
            let direct = real(&target).is_some_and(|real| key(&real) == key(&target));
            let found = fs::symlink_metadata(&target).map_err(|e| e.to_string())?;
            if !direct || !found.is_dir() {
                return kept("submodule has local files");
            }
            if win_path::basename(&target) == "node_modules" {
                continue;
            }
            for entry in fs::read_dir(&target).map_err(|e| e.to_string())? {
                let name = entry.map_err(|e| e.to_string())?.file_name();
                unchecked.push(win_path::resolve(&target, &name.to_string_lossy()));
                inspected += 1;
            }
        }
    }
    Ok(Submodules { force, keep: None })
}

/// `submoduleRemoval`. Anything that cannot be read keeps the checkout.
pub fn submodule_removal(cwd: &str, keep_when: &str, gitlinks: &mut Vec<Gitlink>) -> Submodules {
    walk_submodules(cwd, keep_when, gitlinks).unwrap_or(Submodules {
        force: false,
        keep: Some("submodules could not be inspected".into()),
    })
}

/// Whether the files under `marker` paths of a bare-repository layout are all
/// tracked by the checkout, as a test fixture's are.
pub fn tracked_bare_fixture(parent: &str, folder: &str, markers: &[String]) -> bool {
    let paths: Vec<String> = markers
        .iter()
        .map(|marker| format!("{folder}/{marker}"))
        .collect();
    let mut args = vec!["--literal-pathspecs", "ls-files", "-z", "--"];
    args.extend(paths.iter().map(String::as_str));
    let Ok(tracked) = read(parent, &args, LIMIT, None) else {
        return false;
    };
    // Without exclude rules this lists ignored files too.
    let others = [
        "--literal-pathspecs",
        "ls-files",
        "-z",
        "--others",
        "--",
        folder,
    ];
    let Ok(untracked) = read(parent, &others, 1024, None) else {
        return false;
    };
    if !untracked.is_empty() {
        return false;
    }
    let tracked: Vec<&str> = tracked
        .split('\0')
        .filter(|file| !file.is_empty())
        .collect();
    paths.iter().all(|path| {
        tracked
            .iter()
            .any(|file| file == path || file.starts_with(&format!("{path}/")))
    })
}

/// The repository that registered a worktree, which may not be the project's.
pub fn repository(worktree: &str) -> Result<String, String> {
    let common = read(worktree, &["rev-parse", "--git-common-dir"], LIMIT, None)?;
    let resolved = win_path::resolve(worktree, common.trim());
    Ok(if win_path::basename(&resolved) == ".git" {
        win_path::dirname(&resolved)
    } else {
        resolved
    })
}

/// The worktree's metadata folder under its repository.
pub fn admin_dir(worktree: &str) -> Result<String, String> {
    let found = read(worktree, &["rev-parse", "--absolute-git-dir"], LIMIT, None)?;
    Ok(found.trim().to_string())
}

pub fn remotes(repository: &str) -> Result<Vec<String>, String> {
    let listed = read(repository, &["remote"], LIMIT, None)?;
    Ok(listed
        .lines()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(String::from)
        .collect())
}

/// The ref the repository's own checkout is on.
pub fn head_ref(repository: &str) -> Result<Option<String>, String> {
    let head = run(
        repository,
        &["symbolic-ref", "--quiet", "HEAD"],
        LIMIT,
        None,
        false,
    )?;
    Ok((head.code == 0).then(|| head.stdout_lossy().trim().to_string()))
}

/// What a remote says its default branch is, when the repository records none.
pub fn remote_head_branch(repository: &str, remote: &str) -> Option<String> {
    let listed = read(
        repository,
        &["ls-remote", "--symref", "--", remote, "HEAD"],
        LIMIT,
        None,
    )
    .ok()?;
    listed.lines().find_map(|line| {
        line.strip_prefix("ref: refs/heads/")?
            .strip_suffix("\tHEAD")
            .map(String::from)
    })
}

pub fn is_ancestor(cwd: &str, commit: &str, of: &str) -> Result<bool, String> {
    let ran = run(
        cwd,
        &["merge-base", "--is-ancestor", commit, of],
        LIMIT,
        None,
        false,
    )?;
    Ok(ran.code == 0)
}

/// Whether `head` adds nothing to `base`: an ancestor of it, or only patches a
/// rebase or cherry-pick already landed there.
pub fn integrated(cwd: &str, base: &str, head: &str) -> Result<bool, String> {
    if is_ancestor(cwd, head, base)? {
        return Ok(true);
    }
    let range = format!("{base}...{head}");
    let ran = run(
        cwd,
        &["rev-list", "--cherry-pick", "--right-only", &range],
        LIMIT,
        None,
        false,
    )?;
    Ok(ran.code == 0 && !ran.truncated && ran.stdout_lossy().trim().is_empty())
}
