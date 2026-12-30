//! A file rewind on a real repository: the files come back and every snapshot
//! it touches stays readable.

use std::{error::Error, fs, path::Path, process::Command};

use ocean_git::{CaptureOptions, capture_checkpoint, resolve_checkpoint_commit};
use ocean_server::orchestrator::restore::{keep_stale_refs, restore_files};

type TestResult = Result<(), Box<dyn Error>>;

fn git(cwd: &Path, args: &[&str]) -> Result<String, Box<dyn Error>> {
    let output = Command::new("git").current_dir(cwd).args(args).output()?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).into());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[test]
fn a_rewind_restores_the_files_and_keeps_what_it_replaced() -> TestResult {
    let repo = std::env::temp_dir().join(format!("ocean-restore-{}", std::process::id()));
    let _ = fs::remove_dir_all(&repo);
    fs::create_dir_all(&repo)?;
    git(&repo, &["init", "-q"])?;
    git(&repo, &["config", "core.autocrlf", "false"])?;
    fs::write(repo.join("kept.txt"), "one\n")?;
    let first = "refs/ocean/scope/ordinal/1";
    capture_checkpoint(&repo, first, &CaptureOptions::default())?;
    fs::write(repo.join("kept.txt"), "two\n")?;
    fs::write(repo.join("added.txt"), "new\n")?;
    let second = "refs/ocean/scope/ordinal/2";
    capture_checkpoint(&repo, second, &CaptureOptions::default())?;
    fs::write(repo.join("kept.txt"), "unsaved\n")?;

    let kept = restore_files(&repo, first, "rewind:1")?;

    assert_eq!(fs::read_to_string(repo.join("kept.txt"))?, "one\n");
    assert!(!repo.join("added.txt").exists());
    let shown = |name: &str| git(&repo, &["show", &format!("{kept}:{name}")]);
    assert_eq!(shown("kept.txt")?, "unsaved\n");
    assert_eq!(shown("added.txt")?, "new\n");

    // A retry of the same rewind still names the state from before it.
    assert_eq!(restore_files(&repo, first, "rewind:1")?, kept);
    assert_eq!(shown("kept.txt")?, "unsaved\n");

    let commit = resolve_checkpoint_commit(&repo, second)?;
    let moved = keep_stale_refs(&repo, &[second], "rewind:1")?;
    assert_eq!(resolve_checkpoint_commit(&repo, second)?, None);
    let target = moved.first().ok_or("the snapshot was not kept")?;
    assert_eq!(resolve_checkpoint_commit(&repo, target)?, commit);

    assert!(restore_files(&repo, second, "rewind:2").is_err());
    let _ = fs::remove_dir_all(&repo);
    Ok(())
}
