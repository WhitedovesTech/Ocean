#![forbid(unsafe_code)]

use std::{error::Error, io::Write, path::PathBuf};

use ocean_git::{
    CaptureOptions, LocalStatusOptions, add_worktree, branches, capture_checkpoint, commit, diff,
    diff_checkpoints, diff_numstat, list_checkpoint_refs, list_worktrees, remove_worktree,
    restore_checkpoint, stage, status, status_details_local, unstage,
};
use serde_json::json;

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first().map(String::as_str) else {
        return Err("Usage: git_probe <subcommand> ...".into());
    };
    let cwd = PathBuf::from(flag_value(&args, "--cwd").ok_or("Missing --cwd")?);
    if cmd == "status-local" {
        let options = LocalStatusOptions {
            include_divergence: if has_flag(&args, "--no-include-divergence") {
                Some(false)
            } else {
                None
            },
            include_numstat: if has_flag(&args, "--no-include-numstat") {
                Some(false)
            } else {
                None
            },
            include_branch_changes: has_flag(&args, "--include-branch-changes"),
            full_stat_check: has_flag(&args, "--full-stat-check"),
        };
        let cwd_string = cwd.to_string_lossy().into_owned();
        let mut stdout = std::io::stdout().lock();
        match status_details_local(&cwd_string, &options) {
            Ok(value) => {
                let raw = serde_json::to_string(&value)?;
                writeln!(stdout, "{raw}")?;
                stdout.flush()?;
                return Ok(());
            }
            Err(failed) => {
                let raw = serde_json::to_string(failed.as_ref())?;
                writeln!(stdout, "{raw}")?;
                stdout.flush()?;
                std::process::exit(2);
            }
        }
    }
    let out = match cmd {
        "status" => serde_json::to_value(status(&cwd)?)?,
        "branches" => serde_json::to_value(branches(&cwd)?)?,
        "diff" => json!({
            "patch": diff(&cwd, has_flag(&args, "--staged"))?,
            "numstat": diff_numstat(&cwd, has_flag(&args, "--staged"))?,
        }),
        "worktrees" => serde_json::to_value(list_worktrees(&cwd)?)?,
        "worktree-add" => {
            let wt = PathBuf::from(flag_value(&args, "--path").ok_or("Missing --path")?);
            let branch = flag_value(&args, "--branch").ok_or("Missing --branch")?;
            add_worktree(&cwd, &wt, branch, has_flag(&args, "--create-branch"))?;
            json!({ "ok": true })
        }
        "worktree-remove" => {
            let wt = PathBuf::from(flag_value(&args, "--path").ok_or("Missing --path")?);
            remove_worktree(&cwd, &wt, has_flag(&args, "--force"))?;
            json!({ "ok": true })
        }
        "stage" => {
            let paths = repeated_flag(&args, "--file");
            let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
            stage(&cwd, &refs)?;
            json!({ "ok": true })
        }
        "unstage" => {
            let paths = repeated_flag(&args, "--file");
            let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
            unstage(&cwd, &refs)?;
            json!({ "ok": true })
        }
        "commit" => {
            let message = flag_value(&args, "--message").ok_or("Missing --message")?;
            let oid = commit(
                &cwd,
                message,
                flag_value(&args, "--author-name"),
                flag_value(&args, "--author-email"),
            )?;
            json!({ "ok": true, "oid": oid })
        }
        "capture" => {
            let cp_ref = flag_value(&args, "--ref").ok_or("Missing --ref")?;
            let max_bytes = flag_value(&args, "--max-bytes")
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(ocean_git::CHECKPOINT_NEW_OBJECTS_MAX_BYTES);
            let opts = CaptureOptions {
                max_new_bytes: max_bytes,
                allow_over_limit: has_flag(&args, "--allow-over-limit"),
                ..CaptureOptions::default()
            };
            serde_json::to_value(capture_checkpoint(&cwd, cp_ref, &opts)?)?
        }
        "diff-checkpoints" => {
            let from = flag_value(&args, "--from").ok_or("Missing --from")?;
            let to = flag_value(&args, "--to").ok_or("Missing --to")?;
            json!({ "patch": diff_checkpoints(&cwd, from, to)? })
        }
        "restore" => {
            let target = flag_value(&args, "--ref").ok_or("Missing --ref")?;
            let safety = flag_value(&args, "--safety-ref").ok_or("Missing --safety-ref")?;
            serde_json::to_value(restore_checkpoint(&cwd, target, safety)?)?
        }
        "list-checkpoints" => {
            let scope = flag_value(&args, "--scope");
            json!({ "refs": list_checkpoint_refs(&cwd, scope)? })
        }
        other => return Err(format!("Unknown subcommand: {other}").into()),
    };
    println!("{out}");
    Ok(())
}

fn flag_value<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    let mut i = 0;
    while i + 1 < args.len() {
        if args[i] == name {
            return Some(args[i + 1].as_str());
        }
        i += 1;
    }
    None
}

fn repeated_flag(args: &[String], name: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 1 < args.len() {
        if args[i] == name {
            out.push(args[i + 1].clone());
            i += 2;
        } else {
            i += 1;
        }
    }
    out
}

fn has_flag(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}
