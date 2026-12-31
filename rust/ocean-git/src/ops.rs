use std::path::{Path, PathBuf};

use crate::parse::{
    BranchInfo, NumstatEntry, RepoStatus, WorktreeEntry, parse_branches, parse_numstat_z,
    parse_status_porcelain_v2, parse_worktree_list,
};
use crate::runner::{GitError, run_driver_git as run_git};

pub fn git_common_dir(cwd: &Path) -> Result<PathBuf, GitError> {
    let out = run_git(
        "rev-parse --git-common-dir",
        cwd,
        ["rev-parse", "--path-format=absolute", "--git-common-dir"],
        &[],
        None,
        false,
    )?;
    let trimmed = out.stdout_lossy().trim().to_string();
    Ok(PathBuf::from(trimmed))
}

pub fn repo_toplevel(cwd: &Path) -> Result<PathBuf, GitError> {
    let out = run_git(
        "rev-parse --show-toplevel",
        cwd,
        ["rev-parse", "--path-format=absolute", "--show-toplevel"],
        &[],
        None,
        false,
    )?;
    Ok(PathBuf::from(out.stdout_lossy().trim().to_string()))
}

pub fn resolve_head_oid(cwd: &Path) -> Result<Option<String>, GitError> {
    let out = run_git(
        "rev-parse HEAD",
        cwd,
        ["rev-parse", "--verify", "-q", "HEAD"],
        &[],
        None,
        true,
    )?;
    if out.code != 0 {
        return Ok(None);
    }
    let oid = out.stdout_lossy().trim().to_string();
    Ok(if oid.is_empty() { None } else { Some(oid) })
}

pub fn status(cwd: &Path) -> Result<RepoStatus, GitError> {
    let out = run_git(
        "status",
        cwd,
        [
            "status",
            "--porcelain=v2",
            "--branch",
            "--ignored=matching",
            "-z",
        ],
        &[],
        None,
        false,
    )?;
    Ok(parse_status_porcelain_v2(&out.stdout))
}

pub fn branches(cwd: &Path) -> Result<Vec<BranchInfo>, GitError> {
    let out = run_git(
        "for-each-ref",
        cwd,
        [
            "for-each-ref",
            "--format=%(refname)%00%(objectname)%00%(upstream)%00%(HEAD)",
            "refs/heads/",
        ],
        &[],
        None,
        false,
    )?;
    Ok(parse_branches(&out.stdout))
}

pub fn diff(cwd: &Path, staged: bool) -> Result<String, GitError> {
    let mut args = vec!["diff", "--no-color", "--no-ext-diff"];
    if staged {
        args.push("--cached");
    }
    let out = run_git("diff", cwd, args, &[], None, false)?;
    Ok(out.stdout_lossy())
}

pub fn diff_numstat(cwd: &Path, staged: bool) -> Result<Vec<NumstatEntry>, GitError> {
    let mut args = vec!["diff", "--numstat", "-z"];
    if staged {
        args.push("--cached");
    }
    let out = run_git("diff --numstat", cwd, args, &[], None, false)?;
    Ok(parse_numstat_z(&out.stdout))
}

pub fn list_worktrees(cwd: &Path) -> Result<Vec<WorktreeEntry>, GitError> {
    let out = run_git(
        "worktree list",
        cwd,
        ["worktree", "list", "--porcelain", "-z"],
        &[],
        None,
        false,
    )?;
    Ok(parse_worktree_list(&out.stdout))
}

pub fn add_worktree(
    cwd: &Path,
    path: &Path,
    branch: &str,
    create_branch: bool,
) -> Result<(), GitError> {
    if branch.starts_with('-') {
        return Err(GitError::InvalidRefName(branch.to_string()));
    }
    let path_str = path.to_string_lossy();
    let mut args: Vec<&str> = vec!["worktree", "add"];
    if create_branch {
        args.push("-b");
        args.push(branch);
        args.push("--");
        args.push(path_str.as_ref());
    } else {
        args.push("--");
        args.push(path_str.as_ref());
        args.push(branch);
    }
    let _ = run_git("worktree add", cwd, args, &[], None, false)?;
    Ok(())
}

pub fn remove_worktree(cwd: &Path, path: &Path, force: bool) -> Result<(), GitError> {
    let path_str = path.to_string_lossy();
    let mut args: Vec<&str> = vec!["worktree", "remove"];
    if force {
        args.push("--force");
    }
    args.push("--");
    args.push(path_str.as_ref());
    let _ = run_git("worktree remove", cwd, args, &[], None, false)?;
    Ok(())
}

pub fn stage(cwd: &Path, paths: &[&str]) -> Result<(), GitError> {
    if paths.is_empty() {
        return Ok(());
    }
    let stdin = nul_join_pathspecs(paths);
    let _ = run_git(
        "add",
        cwd,
        ["add", "-A", "--pathspec-from-file=-", "--pathspec-file-nul"],
        &[],
        Some(&stdin),
        false,
    )?;
    Ok(())
}

pub fn unstage(cwd: &Path, paths: &[&str]) -> Result<(), GitError> {
    if paths.is_empty() {
        return Ok(());
    }
    let stdin = nul_join_pathspecs(paths);
    if resolve_head_oid(cwd)?.is_none() {
        let _ = run_git(
            "rm --cached",
            cwd,
            [
                "rm",
                "--cached",
                "-r",
                "--pathspec-from-file=-",
                "--pathspec-file-nul",
            ],
            &[],
            Some(&stdin),
            false,
        )?;
    } else {
        let _ = run_git(
            "reset",
            cwd,
            [
                "reset",
                "--quiet",
                "--pathspec-from-file=-",
                "--pathspec-file-nul",
            ],
            &[],
            Some(&stdin),
            false,
        )?;
    }
    Ok(())
}

pub fn commit(
    cwd: &Path,
    message: &str,
    author_name: Option<&str>,
    author_email: Option<&str>,
) -> Result<String, GitError> {
    let mut args: Vec<String> = Vec::new();
    if let Some(name) = author_name {
        args.push("-c".to_string());
        args.push(format!("user.name={name}"));
    }
    if let Some(email) = author_email {
        args.push("-c".to_string());
        args.push(format!("user.email={email}"));
    }
    args.push("commit".to_string());
    args.push("--file=-".to_string());
    let _ = run_git("commit", cwd, &args, &[], Some(message.as_bytes()), false)?;
    resolve_head_oid(cwd)?.ok_or_else(|| GitError::Exit {
        operation: "commit".to_string(),
        code: 0,
        stderr: "HEAD did not resolve after commit".to_string(),
    })
}

fn nul_join_pathspecs(paths: &[&str]) -> Vec<u8> {
    let mut out = Vec::new();
    for p in paths {
        out.extend_from_slice(b":(literal)");
        out.extend_from_slice(p.as_bytes());
        out.push(0);
    }
    out
}
