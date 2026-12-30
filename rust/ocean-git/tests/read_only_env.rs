use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

use serde_json::Value;

const PROBE: &str = env!("CARGO_BIN_EXE_git_probe");

fn git(cwd: &Path, args: &[&str]) -> Result<String, Box<dyn Error>> {
    let output = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .env_remove("GIT_CEILING_DIRECTORIES")
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn init_repo(path: &Path) -> Result<(), Box<dyn Error>> {
    fs::create_dir_all(path)?;
    git(path, &["init", "-b", "main"])?;
    Ok(())
}

fn temp_root(label: &str) -> Result<PathBuf, Box<dyn Error>> {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    Ok(std::env::temp_dir().join(format!(
        "ocean-git-env-{label}-{}-{nanos}",
        std::process::id()
    )))
}

struct Cleanup(PathBuf);

impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn status(cwd: &Path, envs: &[(&str, &Path)]) -> Result<Value, Box<dyn Error>> {
    let mut command = Command::new(PROBE);
    command.args(["status", "--cwd"]).arg(cwd);
    for (key, value) in envs {
        command.env(key, value);
    }
    let output = command.output()?;
    if !output.status.success() {
        return Err(format!("probe failed: {}", String::from_utf8_lossy(&output.stderr)).into());
    }
    Ok(serde_json::from_slice(&output.stdout)?)
}

fn entry_paths(status: &Value) -> Vec<&str> {
    status
        .get("entries")
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| entry.get("path").and_then(Value::as_str))
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn ignores_inherited_repository_selectors() -> Result<(), Box<dyn Error>> {
    let root = temp_root("selectors")?;
    let _cleanup = Cleanup(root.clone());
    let right = root.join("right");
    let wrong = root.join("wrong");
    init_repo(&right)?;
    init_repo(&wrong)?;
    fs::write(right.join("from-right.txt"), "right\n")?;
    fs::write(wrong.join("from-wrong.txt"), "wrong\n")?;

    let wrong_git = wrong.join(".git");
    let st = status(
        &right,
        &[
            ("GIT_DIR", &wrong_git),
            ("GIT_WORK_TREE", &wrong),
            ("GIT_COMMON_DIR", &wrong_git),
            ("GIT_INDEX_FILE", &wrong_git.join("index")),
            ("GIT_OBJECT_DIRECTORY", &wrong_git.join("objects")),
            (
                "GIT_ALTERNATE_OBJECT_DIRECTORIES",
                &wrong_git.join("objects"),
            ),
        ],
    )?;

    let paths = entry_paths(&st);
    assert_eq!(st.get("branch").and_then(Value::as_str), Some("main"));
    assert!(paths.contains(&"from-right.txt"), "paths={paths:?}");
    assert!(!paths.contains(&"from-wrong.txt"), "paths={paths:?}");
    Ok(())
}
