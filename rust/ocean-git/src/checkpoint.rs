use std::{
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use crate::{
    ops::{git_common_dir, resolve_head_oid},
    parse::{CHECKPOINT_NEW_OBJECTS_MAX_BYTES, CHECKPOINT_REF_PREFIX},
    runner::{GitError, run_git},
};

static COUNTER: AtomicU64 = AtomicU64::new(1);

const SNAPSHOT_AUTHOR_NAME: &str = "Ocean";
const SNAPSHOT_AUTHOR_EMAIL: &str = "ocean@users.noreply.github.com";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum CaptureOutcome {
    Captured {
        #[serde(rename = "checkpointRef")]
        checkpoint_ref: String,
        #[serde(rename = "commitOid")]
        commit_oid: String,
        #[serde(rename = "newObjectBytes")]
        new_object_bytes: u64,
    },
    SkippedTooLarge {
        #[serde(rename = "checkpointRef")]
        checkpoint_ref: String,
        #[serde(rename = "observedBytes")]
        observed_bytes: u64,
        #[serde(rename = "limitBytes")]
        limit_bytes: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreOutcome {
    pub safety_ref: String,
    pub safety_commit_oid: String,
    pub safety_new_object_bytes: u64,
    pub restored_ref: String,
    pub restored_commit_oid: String,
}

#[derive(Debug, Clone)]
pub struct CaptureOptions {
    pub max_new_bytes: u64,
    pub allow_over_limit: bool,
    pub exclude_paths: Vec<String>,
}

impl Default for CaptureOptions {
    fn default() -> Self {
        Self {
            max_new_bytes: CHECKPOINT_NEW_OBJECTS_MAX_BYTES,
            allow_over_limit: false,
            exclude_paths: Vec::new(),
        }
    }
}

fn exclude_pathspecs(exclude_paths: &[String]) -> Vec<String> {
    exclude_paths
        .iter()
        .map(|path| format!(":(exclude,literal){path}"))
        .collect()
}

fn scoped_pathspecs(exclude_paths: &[String]) -> Vec<String> {
    let mut specs = vec![".".to_string()];
    specs.extend(exclude_pathspecs(exclude_paths));
    specs
}

pub fn validate_checkpoint_ref(checkpoint_ref: &str) -> Result<(), GitError> {
    let required = format!("{CHECKPOINT_REF_PREFIX}/");
    if !checkpoint_ref.starts_with(&required) || checkpoint_ref.len() <= required.len() {
        return Err(GitError::InvalidCheckpointRef {
            prefix: CHECKPOINT_REF_PREFIX.to_string(),
            ref_name: checkpoint_ref.to_string(),
        });
    }
    if checkpoint_ref.starts_with('-') {
        return Err(GitError::InvalidRefName(checkpoint_ref.to_string()));
    }
    Ok(())
}

pub fn resolve_checkpoint_commit(
    cwd: &Path,
    checkpoint_ref: &str,
) -> Result<Option<String>, GitError> {
    validate_checkpoint_ref(checkpoint_ref)?;
    let out = run_git(
        "rev-parse checkpoint",
        cwd,
        [
            "rev-parse",
            "--verify",
            "-q",
            &format!("{checkpoint_ref}^{{commit}}"),
        ],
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

pub fn list_checkpoint_refs(
    cwd: &Path,
    scope_prefix: Option<&str>,
) -> Result<Vec<String>, GitError> {
    let prefix = match scope_prefix {
        Some(scope) => {
            let trimmed = scope.trim_matches('/');
            format!("{CHECKPOINT_REF_PREFIX}/{trimmed}")
        }
        None => CHECKPOINT_REF_PREFIX.to_string(),
    };
    let out = run_git(
        "for-each-ref checkpoints",
        cwd,
        ["for-each-ref", "--format=%(refname)", &prefix],
        &[],
        None,
        false,
    )?;
    Ok(out
        .stdout_lossy()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(ToOwned::to_owned)
        .collect())
}

/// Captures the entire working tree (tracked, staged, and untracked non-ignored files)
/// into `checkpoint_ref` without modifying the user's real index or working tree.
///
/// Owner rules:
/// - A non-initial capture adding more than `options.max_new_bytes` (default 256 MiB)
///   is skipped without publishing objects or updating the ref.
/// - A safety copy before restore sets `allow_over_limit = true` and is never skipped.
/// - Checkpoint refs are never deleted automatically.
pub fn capture_checkpoint(
    cwd: &Path,
    checkpoint_ref: &str,
    options: &CaptureOptions,
) -> Result<CaptureOutcome, GitError> {
    let outcome = capture_repository(cwd, checkpoint_ref, options)?;
    // A tree records only each submodule's commit, so a submodule keeps its
    // files under the same ref of its own. One that cannot be captured drops
    // the ref, so that a restore leaves it alone.
    if matches!(outcome, CaptureOutcome::Captured { .. }) && declares_submodules(cwd) {
        for submodule in populated_submodules(cwd) {
            let kept = capture_checkpoint(&submodule, checkpoint_ref, options);
            if matches!(kept, Ok(CaptureOutcome::Captured { .. })) {
                continue;
            }
            eprintln!(
                "submodule snapshot failed in {}: {kept:?}",
                submodule.display()
            );
            let _ = run_git(
                "checkpoint drop submodule ref",
                &submodule,
                ["update-ref", "-d", checkpoint_ref],
                &[],
                None,
                true,
            );
        }
    }
    Ok(outcome)
}

/// Whether the repository around `cwd` names any submodule, which spares a
/// capture without one the Git calls that list them.
fn declares_submodules(cwd: &Path) -> bool {
    cwd.ancestors()
        .find(|folder| folder.join(".git").exists())
        .is_none_or(|top| top.join(".gitmodules").exists())
}

/// The submodules checked out below `cwd`; each lists its own.
#[must_use]
pub fn populated_submodules(cwd: &Path) -> Vec<PathBuf> {
    let has_gitlinks = run_git(
        "checkpoint gitlinks",
        cwd,
        ["ls-files", "--format=%(objectmode)", "-z"],
        &[],
        None,
        false,
    )
    .map_or(true, |out| {
        out.stdout
            .split(|byte| *byte == 0)
            .any(|mode| mode == b"160000")
    });
    if !has_gitlinks {
        return Vec::new();
    }
    let listed = run_git(
        "checkpoint submodules",
        cwd,
        [
            "submodule",
            "foreach",
            "--quiet",
            r#"printf "%s\0" "$displaypath""#,
        ],
        &[],
        None,
        false,
    );
    let Ok(listed) = listed else {
        return Vec::new();
    };
    // Only paths that stay below: "../" marks submodules outside a nested workspace.
    listed
        .stdout_lossy()
        .split('\0')
        .filter(|path| {
            !path.is_empty()
                && std::path::Path::new(path)
                    .components()
                    .all(|part| matches!(part, std::path::Component::Normal(_)))
        })
        .map(|path| cwd.join(path))
        .collect()
}

fn capture_repository(
    cwd: &Path,
    checkpoint_ref: &str,
    options: &CaptureOptions,
) -> Result<CaptureOutcome, GitError> {
    validate_checkpoint_ref(checkpoint_ref)?;
    let common_dir = git_common_dir(cwd)?;
    let shared_objects = common_dir.join("objects");
    let id = format!(
        "{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    let private_objects = shared_objects.join(format!("tmp_objdir-ocean-checkpoint-{id}"));
    let private_lfs = private_objects.join("lfs");
    let temp_index = common_dir.join(format!("ocean-checkpoint-index-{id}"));
    let guard = TempArtifactsGuard {
        private_objects: private_objects.clone(),
        temp_index: temp_index.clone(),
    };

    fs::create_dir_all(&private_objects).map_err(|err| GitError::Io {
        operation: "checkpoint.mkdir".to_string(),
        detail: err.to_string(),
    })?;
    let real_index = resolve_index_path(cwd)?;
    if real_index.exists() {
        fs::copy(&real_index, &temp_index).map_err(|err| GitError::Io {
            operation: "checkpoint.copyIndex".to_string(),
            detail: err.to_string(),
        })?;
    }

    let head_oid = resolve_head_oid(cwd)?;
    let alt_objects = quote_git_path(&shared_objects);
    let lfs_storage_cfg = private_lfs.to_string_lossy().into_owned();
    let idx_os = temp_index.as_os_str().to_os_string();
    let obj_os = private_objects.as_os_str().to_os_string();
    let alt_os = OsString::from(alt_objects);
    let lfs_os = OsString::from(lfs_storage_cfg);
    let author_name = OsString::from(SNAPSHOT_AUTHOR_NAME);
    let author_email = OsString::from(SNAPSHOT_AUTHOR_EMAIL);
    let env_list: Vec<(&str, &std::ffi::OsStr)> = vec![
        ("GIT_INDEX_FILE", &idx_os),
        ("GIT_OBJECT_DIRECTORY", &obj_os),
        ("GIT_QUARANTINE_PATH", &obj_os),
        ("GIT_ALTERNATE_OBJECT_DIRECTORIES", &alt_os),
        ("GIT_AUTHOR_NAME", &author_name),
        ("GIT_AUTHOR_EMAIL", &author_email),
        ("GIT_COMMITTER_NAME", &author_name),
        ("GIT_COMMITTER_EMAIL", &author_email),
        ("GIT_CONFIG_COUNT", std::ffi::OsStr::new("1")),
        ("GIT_CONFIG_KEY_0", std::ffi::OsStr::new("lfs.storage")),
        ("GIT_CONFIG_VALUE_0", &lfs_os),
    ];

    // Stage worktree into scratch index only. Ignore-errors avoids aborting on unreadable temp files.
    let mut add_args = vec![
        "-c".to_string(),
        "core.safecrlf=false".to_string(),
        "add".to_string(),
        "-A".to_string(),
        "--".to_string(),
    ];
    add_args.extend(scoped_pathspecs(&options.exclude_paths));
    let _ = run_git("checkpoint add", cwd, &add_args, &env_list, None, false)?;

    let new_lfs = collect_new_lfs_objects(cwd, &common_dir, &private_lfs)?;
    let new_object_bytes = compute_new_objects_bytes(&private_objects, &new_lfs);

    if !options.allow_over_limit && new_object_bytes > options.max_new_bytes {
        let scope = checkpoint_ref
            .rfind('/')
            .map_or(CHECKPOINT_REF_PREFIX, |idx| &checkpoint_ref[..idx]);
        let existing = list_checkpoint_refs(
            cwd,
            scope.strip_prefix(&format!("{CHECKPOINT_REF_PREFIX}/")),
        )?;
        if !existing.is_empty() {
            drop(guard);
            return Ok(CaptureOutcome::SkippedTooLarge {
                checkpoint_ref: checkpoint_ref.to_string(),
                observed_bytes: new_object_bytes,
                limit_bytes: options.max_new_bytes,
            });
        }
    }

    let tree_out = run_git(
        "checkpoint write-tree",
        cwd,
        ["write-tree"],
        &env_list,
        None,
        false,
    )?;
    let tree_oid = tree_out.stdout_lossy().trim().to_string();
    let mut commit_args = vec!["commit-tree".to_string(), tree_oid];
    if let Some(parent) = head_oid {
        commit_args.push("-p".to_string());
        commit_args.push(parent);
    }
    commit_args.push("-m".to_string());
    commit_args.push(format!("Ocean checkpoint {checkpoint_ref}"));
    let commit_out = run_git(
        "checkpoint commit-tree",
        cwd,
        &commit_args,
        &env_list,
        None,
        false,
    )?;
    let commit_oid = commit_out.stdout_lossy().trim().to_string();

    // Publish isolated git and LFS objects before updating the ref.
    publish_lfs_objects(&new_lfs, &id)?;
    publish_git_objects(&private_objects, &shared_objects, &id)?;

    let _ = run_git(
        "checkpoint update-ref",
        cwd,
        ["update-ref", checkpoint_ref, &commit_oid],
        &[],
        None,
        false,
    )?;
    drop(guard);
    Ok(CaptureOutcome::Captured {
        checkpoint_ref: checkpoint_ref.to_string(),
        commit_oid,
        new_object_bytes,
    })
}

pub fn diff_checkpoints(cwd: &Path, from_ref: &str, to_ref: &str) -> Result<String, GitError> {
    validate_checkpoint_ref(from_ref)?;
    validate_checkpoint_ref(to_ref)?;
    let out = run_git(
        "checkpoint diff",
        cwd,
        ["diff", "--no-color", "--no-ext-diff", from_ref, to_ref],
        &[],
        None,
        false,
    )?;
    Ok(out.stdout_lossy())
}

/// Copies of the indexes of a repository and its populated submodules, to put
/// staging back after a restore that failed: a restore sets the index to a
/// commit. The files keep what a tree cannot, as conflicts and intent-to-add.
/// A copy that is neither put back nor discarded stays for a retry of `key`.
#[must_use]
pub struct SavedIndex {
    index: PathBuf,
    directory: PathBuf,
    submodules: Vec<SavedIndex>,
}

/// None for a repository whose index cannot be copied: it is then left alone.
pub fn save_index(cwd: &Path, key: &str) -> Option<SavedIndex> {
    match copy_index(cwd, key) {
        Ok(saved) => saved,
        Err(error) => {
            eprintln!(
                "could not save staging of {} before a rewind: {error}",
                cwd.display()
            );
            None
        }
    }
}

fn copy_index(cwd: &Path, key: &str) -> Result<Option<SavedIndex>, GitError> {
    let index = resolve_index_path(cwd)?;
    let Some(parent) = index.parent().filter(|_| index.is_file()) else {
        return Ok(None);
    };
    let submodules = populated_submodules(cwd)
        .iter()
        .filter_map(|folder| save_index(folder, key))
        .collect();
    let saved = SavedIndex {
        directory: parent.join(format!("ocean-index-{key}")),
        index: index.clone(),
        submodules,
    };
    // An earlier attempt that could not put the folder back left the copy that
    // still holds the person's staging.
    if saved.copy().is_file() {
        return Ok(Some(saved));
    }
    let io = |error: std::io::Error| GitError::Io {
        operation: "checkpoint.saveIndex".to_string(),
        detail: error.to_string(),
    };
    let partial = saved.directory.join("index.partial");
    fs::create_dir_all(&saved.directory).map_err(io)?;
    let modified = fs::metadata(&index)
        .and_then(|meta| meta.modified())
        .map_err(io)?;
    fs::copy(&index, &partial).map_err(io)?;
    // Git's racy-entry check needs a copy no newer than the original.
    let seconds = modified
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    fs::File::options()
        .write(true)
        .open(&partial)
        .and_then(|file| file.set_modified(UNIX_EPOCH + Duration::from_secs(seconds)))
        .map_err(io)?;
    // The shared half of a split index can expire while the copy still needs it.
    run_git(
        "checkpoint save index",
        cwd,
        [
            "-c",
            "core.longpaths=true",
            "-c",
            "core.splitIndex=false",
            "update-index",
            "--no-split-index",
        ],
        &[("GIT_INDEX_FILE", partial.as_os_str())],
        None,
        false,
    )?;
    fs::rename(&partial, saved.copy()).map_err(io)?;
    Ok(Some(saved))
}

impl SavedIndex {
    fn copy(&self) -> PathBuf {
        self.directory.join("index")
    }

    /// Puts the indexes back. One that cannot be written keeps its copy.
    pub fn put_back(self) {
        let lock = self.index.with_extension("lock");
        // Git's own lock, so a Git command running now is not overwritten.
        let written = fs::File::create_new(&lock).and_then(|held| {
            drop(held);
            let renamed = fs::rename(self.copy(), &self.index);
            let _ = fs::remove_file(&lock);
            renamed
        });
        match written {
            Ok(()) => {
                let _ = fs::remove_dir_all(&self.directory);
            }
            Err(error) => eprintln!(
                "could not put staging back; a copy is in {}: {error}",
                self.directory.display()
            ),
        }
        for submodule in self.submodules {
            submodule.put_back();
        }
    }

    /// Drops the copies once nothing needs them.
    pub fn discard(self) {
        let _ = fs::remove_dir_all(&self.directory);
        for submodule in self.submodules {
            submodule.discard();
        }
    }
}

/// Captures an unconditional safety snapshot (`allow_over_limit = true`) first,
/// then restores `target_ref` into the working tree and cleans untracked files.
pub fn restore_checkpoint(
    cwd: &Path,
    target_ref: &str,
    safety_ref: &str,
) -> Result<RestoreOutcome, GitError> {
    restore_checkpoint_with_excludes(cwd, target_ref, safety_ref, &[])
}

/// Same as `restore_checkpoint`, leaving paths in `exclude_paths` untouched so
/// nested repository checkouts keep their own files and snapshots.
pub fn restore_checkpoint_with_excludes(
    cwd: &Path,
    target_ref: &str,
    safety_ref: &str,
    exclude_paths: &[String],
) -> Result<RestoreOutcome, GitError> {
    let Some(target_oid) = resolve_checkpoint_commit(cwd, target_ref)? else {
        return Err(GitError::CheckpointNotFound(target_ref.to_string()));
    };
    validate_checkpoint_ref(safety_ref)?;

    // Owner rule: the safety copy before a restore is never skipped.
    let safety = capture_checkpoint(
        cwd,
        safety_ref,
        &CaptureOptions {
            max_new_bytes: CHECKPOINT_NEW_OBJECTS_MAX_BYTES,
            allow_over_limit: true,
            exclude_paths: exclude_paths.to_vec(),
        },
    )?;
    let (safety_commit_oid, safety_new_object_bytes) = match safety {
        CaptureOutcome::Captured {
            commit_oid,
            new_object_bytes,
            ..
        } => (commit_oid, new_object_bytes),
        CaptureOutcome::SkippedTooLarge { .. } => {
            return Err(GitError::Io {
                operation: "checkpoint.safety".to_string(),
                detail: "Safety snapshot was unexpectedly skipped".to_string(),
            });
        }
    };

    restore_worktree(cwd, &target_oid, exclude_paths)?;
    restore_submodules(cwd, target_ref, safety_ref);

    Ok(RestoreOutcome {
        safety_ref: safety_ref.to_string(),
        safety_commit_oid,
        safety_new_object_bytes,
        restored_ref: target_ref.to_string(),
        restored_commit_oid: target_oid,
    })
}

/// Restores each submodule that holds the snapshot, and only one whose present
/// files the safety snapshot just kept: a submodule without either is left as it
/// is. The repository above is restored by then, so a submodule that fails is
/// reported and does not hide that.
fn restore_submodules(cwd: &Path, target_ref: &str, safety_ref: &str) {
    for submodule in populated_submodules(cwd) {
        let held = |name: &str| resolve_checkpoint_commit(&submodule, name).ok().flatten();
        let (Some(target), Some(_)) = (held(target_ref), held(safety_ref)) else {
            continue;
        };
        match restore_worktree(&submodule, &target, &[]) {
            Ok(()) => restore_submodules(&submodule, target_ref, safety_ref),
            Err(error) => eprintln!(
                "submodule restore failed in {}: {error}",
                submodule.display()
            ),
        }
    }
}

/// Puts the files and the index of one repository where `target_oid` has them.
fn restore_worktree(cwd: &Path, target_oid: &str, exclude_paths: &[String]) -> Result<(), GitError> {
    let scope = scoped_pathspecs(exclude_paths);
    let mut ls_args = vec![
        "ls-files".to_string(),
        "--cached".to_string(),
        format!("--with-tree={target_oid}"),
        "-z".to_string(),
        "--".to_string(),
    ];
    ls_args.extend(scope.iter().cloned());
    let tracked = run_git("checkpoint ls-files", cwd, &ls_args, &[], None, false)?;
    if !tracked.stdout.is_empty() {
        let mut restore_args = vec![
            "restore".to_string(),
            "--source".to_string(),
            target_oid.to_string(),
            "--worktree".to_string(),
            "--staged".to_string(),
            // A snapshot holds a submodule's commit and none of its files:
            // those are restored from the submodule's own, never by Git
            // recursing, which would overwrite work no snapshot kept.
            "--no-recurse-submodules".to_string(),
            "--ignore-skip-worktree-bits".to_string(),
            "--".to_string(),
        ];
        restore_args.extend(scope.iter().cloned());
        let _ = run_git("checkpoint restore", cwd, &restore_args, &[], None, false)?;
        // Case-insensitive Windows check: second pass restores files removed by case renames.
        let mut missing_args = vec![
            "ls-files".to_string(),
            "--deleted".to_string(),
            "-z".to_string(),
            "--".to_string(),
        ];
        missing_args.extend(scope.iter().cloned());
        let missing = run_git(
            "checkpoint ls-files deleted",
            cwd,
            &missing_args,
            &[],
            None,
            false,
        )?;
        if !missing.stdout.is_empty() {
            let _ = run_git(
                "checkpoint restore retry",
                cwd,
                &restore_args,
                &[],
                None,
                false,
            )?;
        }
    }

    // Removing a newly-absent .gitignore can reveal previously ignored untracked files.
    let mut clean_args = vec![
        "clean".to_string(),
        "-fd".to_string(),
        "--".to_string(),
    ];
    clean_args.extend(scope.iter().cloned());
    for _pass in 0..4 {
        let cleaned = run_git("checkpoint clean", cwd, &clean_args, &[], None, true)?;
        if cleaned.code != 0 || !cleaned.stdout_lossy().contains("Removing ") {
            break;
        }
    }

    let mut reset_args = vec!["reset".to_string(), "--quiet".to_string(), "--".to_string()];
    reset_args.extend(scope);
    let _ = run_git(
        "checkpoint reset index",
        cwd,
        &reset_args,
        &[],
        None,
        false,
    )?;
    Ok(())
}

fn resolve_index_path(cwd: &Path) -> Result<PathBuf, GitError> {
    let out = run_git(
        "rev-parse --git-path index",
        cwd,
        ["rev-parse", "--path-format=absolute", "--git-path", "index"],
        &[],
        None,
        false,
    )?;
    Ok(PathBuf::from(out.stdout_lossy().trim().to_string()))
}

fn quote_git_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('"');
    for ch in raw.chars() {
        if ch == '\\' || ch == '"' {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('"');
    out
}

fn collect_new_lfs_objects(
    cwd: &Path,
    common_dir: &Path,
    private_lfs: &Path,
) -> Result<Vec<(PathBuf, PathBuf)>, GitError> {
    let source_root = private_lfs.join("objects");
    if !source_root.exists() {
        return Ok(Vec::new());
    }
    let configured = run_git(
        "config lfs.storage",
        cwd,
        ["config", "--null", "--get", "lfs.storage"],
        &[],
        None,
        true,
    )?;
    let cfg_val = if configured.code == 0 {
        configured
            .stdout
            .split(|&b| b == 0)
            .next()
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .unwrap_or_default()
    } else {
        String::new()
    };
    let target_root = if cfg_val.is_empty() {
        common_dir.join("lfs").join("objects")
    } else {
        common_dir.join(cfg_val).join("objects")
    };
    let mut out = Vec::new();
    collect_files_recursive(&source_root, &source_root, &mut |rel, full| {
        let dest = target_root.join(rel);
        if !dest.exists() {
            out.push((full, dest));
        }
    })?;
    Ok(out)
}

fn collect_files_recursive(
    root: &Path,
    dir: &Path,
    visit: &mut dyn FnMut(&Path, PathBuf),
) -> Result<(), GitError> {
    let entries = fs::read_dir(dir).map_err(|err| GitError::Io {
        operation: "checkpoint.readDir".to_string(),
        detail: err.to_string(),
    })?;
    for entry in entries {
        let entry = entry.map_err(|err| GitError::Io {
            operation: "checkpoint.readDirEntry".to_string(),
            detail: err.to_string(),
        })?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).map_err(|err| GitError::Io {
            operation: "checkpoint.stat".to_string(),
            detail: err.to_string(),
        })?;
        if meta.is_dir() {
            collect_files_recursive(root, &path, visit)?;
        } else if meta.is_file()
            && let Ok(rel) = path.strip_prefix(root)
        {
            let rel = rel.to_path_buf();
            visit(&rel, path);
        }
    }
    Ok(())
}

fn compute_new_objects_bytes(private_objects: &Path, new_lfs: &[(PathBuf, PathBuf)]) -> u64 {
    let mut total: u64 = 0;
    for (from, _) in new_lfs {
        if let Ok(meta) = fs::symlink_metadata(from)
            && meta.is_file()
        {
            total = total.saturating_add(meta.len());
        }
    }
    let Ok(entries) = fs::read_dir(private_objects) else {
        return total;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name != "pack" && !(name.len() == 2 && name.bytes().all(|b| b.is_ascii_hexdigit())) {
            continue;
        }
        let Ok(children) = fs::read_dir(entry.path()) else {
            continue;
        };
        for child in children.flatten() {
            if let Ok(meta) = fs::symlink_metadata(child.path())
                && meta.is_file()
            {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

fn publish_lfs_objects(objects: &[(PathBuf, PathBuf)], id: &str) -> Result<(), GitError> {
    for (from, to) in objects {
        if to.exists() {
            continue;
        }
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent).map_err(|err| GitError::Io {
                operation: "checkpoint.publishLfs.mkdir".to_string(),
                detail: err.to_string(),
            })?;
        }
        publish_single_file(from, to, id, "checkpoint.publishLfs")?;
    }
    Ok(())
}

fn publish_git_objects(
    private_objects: &Path,
    shared_objects: &Path,
    id: &str,
) -> Result<(), GitError> {
    let entries = fs::read_dir(private_objects).map_err(|err| GitError::Io {
        operation: "checkpoint.publishObjects.readDir".to_string(),
        detail: err.to_string(),
    })?;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name != "pack" && !(name.len() == 2 && name.bytes().all(|b| b.is_ascii_hexdigit())) {
            continue;
        }
        let dest_dir = shared_objects.join(&name);
        fs::create_dir_all(&dest_dir).map_err(|err| GitError::Io {
            operation: "checkpoint.publishObjects.mkdir".to_string(),
            detail: err.to_string(),
        })?;
        let children = fs::read_dir(entry.path()).map_err(|err| GitError::Io {
            operation: "checkpoint.publishObjects.readSubdir".to_string(),
            detail: err.to_string(),
        })?;
        for child in children.flatten() {
            let from = child.path();
            let to = dest_dir.join(child.file_name());
            if !to.exists() {
                publish_single_file(&from, &to, id, "checkpoint.publishObjects")?;
            }
        }
    }
    Ok(())
}

fn publish_single_file(from: &Path, to: &Path, id: &str, op: &str) -> Result<(), GitError> {
    if fs::rename(from, to).is_ok() {
        return Ok(());
    }
    if to.exists() {
        return Ok(());
    }
    let partial = to.with_extension(format!("partial-{id}"));
    let copy_res = fs::copy(from, &partial);
    if let Err(err) = copy_res {
        let _ = fs::remove_file(&partial);
        return Err(GitError::Io {
            operation: op.to_string(),
            detail: err.to_string(),
        });
    }
    let rename_res = fs::rename(&partial, to);
    if let Err(err) = rename_res {
        let _ = fs::remove_file(&partial);
        if to.exists() {
            return Ok(());
        }
        return Err(GitError::Io {
            operation: op.to_string(),
            detail: err.to_string(),
        });
    }
    Ok(())
}

struct TempArtifactsGuard {
    private_objects: PathBuf,
    temp_index: PathBuf,
}

impl Drop for TempArtifactsGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.private_objects);
        let _ = fs::remove_file(&self.temp_index);
        let lock = PathBuf::from(format!("{}.lock", self.temp_index.display()));
        let _ = fs::remove_file(lock);
    }
}
