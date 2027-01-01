use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{
        LazyLock, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use crate::{
    kept_ignored::{Kept, remove_new_links, remove_untracked},
    ops::{git_common_dir, resolve_head_oid},
    parse::{CHECKPOINT_NEW_OBJECTS_MAX_BYTES, CHECKPOINT_REF_PREFIX},
    runner::{GitError, run_git},
};

static COUNTER: AtomicU64 = AtomicU64::new(1);

const STALE_SCRATCH_MAX_AGE: Duration = Duration::from_secs(60 * 60);
const CHECKPOINT_OBJDIR_PREFIX: &str = "tmp_objdir-ocean-checkpoint-";
const CHECKPOINT_INDEX_PREFIX: &str = "ocean-checkpoint-index-";

#[derive(Default)]
struct ScratchState {
    active: HashSet<PathBuf>,
    abandoned: HashSet<PathBuf>,
    last_sweep: HashMap<PathBuf, Instant>,
}

static SCRATCH: LazyLock<Mutex<ScratchState>> = LazyLock::new(Default::default);

fn scratch_state() -> std::sync::MutexGuard<'static, ScratchState> {
    SCRATCH.lock().unwrap_or_else(PoisonError::into_inner)
}

fn is_transient_removal_error(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        ErrorKind::PermissionDenied | ErrorKind::DirectoryNotEmpty
    ) || matches!(err.raw_os_error(), Some(16 | 32 | 33 | 145))
}

fn remove_path(target: &Path, recursive: bool) -> std::io::Result<()> {
    let result = if recursive {
        fs::remove_dir_all(target)
    } else {
        fs::remove_file(target)
    };
    match result {
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

fn remove_scratch(target: &Path, recursive: bool, defer: bool) {
    let mut delay = Duration::from_millis(50);
    for attempt in 0..=5 {
        match remove_path(target, recursive) {
            Ok(()) => {
                scratch_state().abandoned.remove(target);
                return;
            }
            Err(err) if is_transient_removal_error(&err) && attempt < 5 => {
                std::thread::sleep(delay);
                delay *= 2;
            }
            Err(err) => {
                let mut state = scratch_state();
                if is_transient_removal_error(&err) {
                    if defer && state.abandoned.len() < 64 {
                        state.abandoned.insert(target.to_path_buf());
                    }
                } else {
                    state.abandoned.remove(target);
                }
                return;
            }
        }
    }
}

fn is_older_than(path: &Path, now: SystemTime, max_age: Duration) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    let Ok(modified) = meta.modified() else {
        return false;
    };
    now.duration_since(modified).is_ok_and(|age| age > max_age)
}

fn dir_all_older_than(dir: &Path, now: SystemTime, max_age: Duration) -> bool {
    if !is_older_than(dir, now, max_age) {
        return false;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            return false;
        };
        if meta.is_dir() {
            if !dir_all_older_than(&path, now, max_age) {
                return false;
            }
        } else if !is_older_than(&path, now, max_age) {
            return false;
        }
    }
    true
}

fn reclaim_checkpoint_scratch(common_dir: &Path, shared_objects: &Path) {
    let candidates: Vec<PathBuf> = {
        let state = scratch_state();
        state
            .abandoned
            .iter()
            .filter(|path| !state.active.contains(*path))
            .cloned()
            .collect()
    };
    for target in candidates {
        let recursive = target.is_dir();
        match remove_path(&target, recursive) {
            Ok(()) => {
                scratch_state().abandoned.remove(&target);
            }
            Err(err) if !is_transient_removal_error(&err) => {
                scratch_state().abandoned.remove(&target);
            }
            Err(_) => {}
        }
    }
    let should_sweep = {
        let mut state = scratch_state();
        let now = Instant::now();
        if state
            .last_sweep
            .get(common_dir)
            .is_some_and(|last| now.duration_since(*last) < STALE_SCRATCH_MAX_AGE)
        {
            false
        } else {
            if state.last_sweep.len() >= 128 {
                state.last_sweep.clear();
            }
            state.last_sweep.insert(common_dir.to_path_buf(), now);
            true
        }
    };
    if !should_sweep {
        return;
    }
    let now = SystemTime::now();
    for (dir, prefix, recursive) in [
        (shared_objects, CHECKPOINT_OBJDIR_PREFIX, true),
        (common_dir, CHECKPOINT_INDEX_PREFIX, false),
    ] {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if !name_str.starts_with(prefix) {
                continue;
            }
            let target = entry.path();
            if scratch_state().active.contains(&target) {
                continue;
            }
            let old = if recursive {
                target.is_dir() && dir_all_older_than(&target, now, STALE_SCRATCH_MAX_AGE)
            } else {
                target.is_file() && is_older_than(&target, now, STALE_SCRATCH_MAX_AGE)
            };
            if old {
                let _ = remove_path(&target, recursive);
            }
        }
    }
}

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
    reclaim_checkpoint_scratch(&common_dir, &shared_objects);
    let id = format!(
        "{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    let private_objects = shared_objects.join(format!("{CHECKPOINT_OBJDIR_PREFIX}{id}"));
    let private_lfs = private_objects.join("lfs");
    let temp_index = common_dir.join(format!("{CHECKPOINT_INDEX_PREFIX}{id}"));
    let temp_index_lock = PathBuf::from(format!("{}.lock", temp_index.display()));
    let temp_index_keep = PathBuf::from(format!("{}.keep", temp_index.display()));
    {
        let mut state = scratch_state();
        for path in [
            &private_objects,
            &temp_index,
            &temp_index_lock,
            &temp_index_keep,
        ] {
            state.abandoned.remove(path);
            state.active.insert(path.clone());
        }
    }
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
        "--ignore-errors".to_string(),
        "--".to_string(),
    ];
    add_args.extend(scoped_pathspecs(&options.exclude_paths));
    let mut added = run_git("checkpoint add", cwd, &add_args, &env_list, None, true)?;
    // `> NUL` in a POSIX shell makes a real file on Windows that Git cannot
    // stage, and --ignore-errors does not help without core.fscache.
    if cfg!(windows)
        && added.code == 128
        && added.stderr_lossy().to_ascii_lowercase().contains("/nul'")
    {
        add_args.push(":(exclude,icase,glob)**/nul".to_string());
        added = run_git("checkpoint add", cwd, &add_args, &env_list, None, true)?;
    }
    // 1 says some files could not be read and were left out.
    if !matches!(added.code, 0 | 1) {
        return Err(GitError::Io {
            operation: "checkpoint.add".to_string(),
            detail: added.stderr_lossy().trim().to_string(),
        });
    }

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
fn restore_worktree(
    cwd: &Path,
    target_oid: &str,
    exclude_paths: &[String],
) -> Result<(), GitError> {
    let scope = scoped_pathspecs(exclude_paths);
    // Before anything is listed or written: what is behind a link is not the
    // workspace's.
    remove_new_links(cwd, target_oid, &scope)?;
    // Read first: the restore rewrites the rules that say what is ignored.
    let kept = Kept::read(cwd, &scope, target_oid)?;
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
        restore_args.extend(kept.left_alone_exclusions());
        restore_args.extend(
            kept.clashes(cwd, target_oid)?
                .iter()
                .map(|path| format!(":(exclude,literal){path}")),
        );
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

    // The index is reset whether or not everything could be removed.
    let cleaned = remove_untracked(cwd, &kept, &scope);

    let mut reset_args = vec!["reset".to_string(), "--quiet".to_string(), "--".to_string()];
    reset_args.extend(scope);
    let _ = run_git("checkpoint reset index", cwd, &reset_args, &[], None, false)?;
    cleaned
}

/// Whether another Git operation holds the index lock, which a restore needs.
pub fn index_locked(cwd: &Path) -> Result<bool, GitError> {
    let mut lock = resolve_index_path(cwd)?.into_os_string();
    lock.push(".lock");
    Ok(Path::new(&lock).exists())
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
        let lock = PathBuf::from(format!("{}.lock", self.temp_index.display()));
        let keep = PathBuf::from(format!("{}.keep", self.temp_index.display()));
        remove_scratch(&self.private_objects, true, true);
        remove_scratch(&self.temp_index, false, true);
        remove_scratch(&lock, false, true);
        remove_scratch(&keep, false, true);
        let mut state = scratch_state();
        state.active.remove(&self.private_objects);
        state.active.remove(&self.temp_index);
        state.active.remove(&lock);
        state.active.remove(&keep);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod scratch_tests {
    use super::*;
    use std::process::Command;

    fn run_git_test(cwd: &Path, args: &[&str]) {
        let out = Command::new("git")
            .current_dir(cwd)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn capture_reclaims_stale_checkpoint_scratch_and_spares_fresh() {
        let root = std::env::temp_dir().join(format!(
            "ocean-cp-scratch-{}",
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        run_git_test(&root, &["init", "--quiet", "--initial-branch=main"]);
        fs::write(root.join("a.txt"), "hello\n").unwrap();
        run_git_test(&root, &["add", "a.txt"]);
        run_git_test(&root, &["commit", "--quiet", "-m", "init"]);

        let git_dir = root.join(".git");
        let objects_dir = git_dir.join("objects");
        let old_objdir = objects_dir.join("tmp_objdir-ocean-checkpoint-old");
        let fresh_objdir = objects_dir.join("tmp_objdir-ocean-checkpoint-fresh");
        let old_index = git_dir.join("ocean-checkpoint-index-t1000-old");
        let fresh_index = git_dir.join("ocean-checkpoint-index-t9999999999999-fresh");
        fs::create_dir_all(&old_objdir).unwrap();
        fs::create_dir_all(&fresh_objdir).unwrap();
        fs::write(old_objdir.join("pack"), "old").unwrap();
        fs::write(fresh_objdir.join("pack"), "fresh").unwrap();
        fs::write(&old_index, "old").unwrap();
        fs::write(&fresh_index, "fresh").unwrap();

        // Backdate the old scratch entries by 2 hours.
        let two_hours_ago = std::time::SystemTime::now() - Duration::from_secs(2 * 3600);
        for target in [old_objdir.join("pack"), old_index.clone()] {
            let file = fs::File::options().write(true).open(&target).unwrap();
            file.set_modified(two_hours_ago).unwrap();
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
            const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
            let dir = fs::OpenOptions::new()
                .access_mode(FILE_WRITE_ATTRIBUTES)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                .open(&old_objdir)
                .unwrap();
            dir.set_modified(two_hours_ago).unwrap();
        }
        #[cfg(not(windows))]
        {
            fs::File::open(&old_objdir)
                .unwrap()
                .set_modified(two_hours_ago)
                .unwrap();
        }

        let outcome = capture_checkpoint(
            &root,
            "refs/ocean/checkpoints/test/1",
            &CaptureOptions::default(),
        )
        .unwrap();
        assert!(matches!(outcome, CaptureOutcome::Captured { .. }));

        let old_objdir_exists = old_objdir.exists();
        let old_index_exists = old_index.exists();
        let fresh_objdir_exists = fresh_objdir.exists();
        let fresh_index_exists = fresh_index.exists();
        let _ = fs::remove_dir_all(&root);

        assert!(
            !old_objdir_exists,
            "stale checkpoint objdir should be reclaimed"
        );
        assert!(
            !old_index_exists,
            "stale checkpoint index should be reclaimed"
        );
        assert!(
            fresh_objdir_exists,
            "fresh checkpoint objdir must be spared"
        );
        assert!(fresh_index_exists, "fresh checkpoint index must be spared");
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod undo_tests {
    use super::*;
    use std::process::Command;

    struct Repo(PathBuf);

    impl Repo {
        fn new() -> Self {
            let name = format!(
                "ocean-undo-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            );
            let path = std::env::temp_dir().join(name);
            fs::create_dir_all(&path).unwrap();
            let repo = Self(path);
            repo.git(&["init", "-b", "main"]);
            repo.git(&["config", "core.autocrlf", "false"]);
            repo.git(&["config", "user.name", "Test"]);
            repo.git(&["config", "user.email", "test@example.invalid"]);
            repo.write("app.txt", "v0\n");
            repo.git(&["add", "-A"]);
            repo.git(&["commit", "-m", "first"]);
            repo
        }

        fn git(&self, args: &[&str]) {
            let out = Command::new("git")
                .current_dir(&self.0)
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}");
        }

        fn write(&self, path: &str, contents: &str) {
            let path = self.0.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        }

        fn read(&self, path: &str) -> Option<String> {
            fs::read_to_string(self.0.join(path)).ok()
        }

        fn checkpoint(&self) -> String {
            let name = format!("{CHECKPOINT_REF_PREFIX}/undo/ordinal/0");
            capture_checkpoint(&self.0, &name, &CaptureOptions::default()).unwrap();
            name
        }

        fn undo(&self, checkpoint: &str) -> Result<RestoreOutcome, GitError> {
            let safety = format!("{CHECKPOINT_REF_PREFIX}/undo/pre-rewind-1");
            restore_checkpoint_with_excludes(&self.0, checkpoint, &safety, &[])
        }
    }

    impl Drop for Repo {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn what_was_ignored_when_an_undo_started_stays() {
        let repo = Repo::new();
        // The checkpoint's rules ignore none of what is ignored later, and one
        // of them takes `negated.env` back from the lists outside the tree.
        repo.write(".gitignore", "!negated.env\n!global.env\n");
        repo.write("kept-folder/.gitignore", "!nothing\n");
        let checkpoint = repo.checkpoint();
        repo.write(".gitignore", "local.env\nbuild/\n*.key\n");
        repo.write("kept-folder/.gitignore", "nested.tmp\n");
        repo.write(".git/info/exclude", "negated.env\n");
        repo.write(".git/global-excludes", "global.env\n");
        let global = repo.0.join(".git/global-excludes");
        repo.git(&["config", "core.excludesFile", &global.to_string_lossy()]);
        let ignored = [
            "local.env",
            "build/deep/out.bin",
            "negated.env",
            "global.env",
            "kept-folder/nested.tmp",
            "new/mixed/secret.key",
            "new/own/own.cache",
        ];
        // A .gitignore added with the turn, in a folder added with it.
        repo.write("new/own/.gitignore", "own.cache\n");
        for path in ignored {
            repo.write(path, path);
        }
        repo.write("new/mixed/doc.md", "new\n");

        repo.undo(&checkpoint).unwrap();

        for path in ignored {
            assert_eq!(repo.read(path).as_deref(), Some(path), "{path}");
        }
        assert_eq!(repo.read("new/mixed/doc.md"), None);
        assert_eq!(repo.read("new/own/.gitignore"), None);
    }

    #[test]
    fn an_ignored_file_is_not_written_over() {
        let repo = Repo::new();
        repo.write("config.local", "committed\n");
        repo.write("out/listed.txt", "committed\n");
        repo.git(&["add", "-A"]);
        repo.git(&["commit", "-m", "tracked"]);
        repo.write("out/absent.txt", "old\n");
        let checkpoint = repo.checkpoint();
        repo.git(&["rm", "-r", "-q", "--cached", "config.local", "out"]);
        repo.write(".gitignore", "config.local\nout/\n");
        repo.write("config.local", "mine\n");
        repo.write("out/listed.txt", "mine\n");
        fs::remove_file(repo.0.join("out/absent.txt")).unwrap();
        repo.write("app.txt", "changed\n");

        repo.undo(&checkpoint).unwrap();

        assert_eq!(repo.read("config.local").as_deref(), Some("mine\n"));
        assert_eq!(repo.read("out/listed.txt").as_deref(), Some("mine\n"));
        // Nothing was in its place, so it comes back.
        assert_eq!(repo.read("out/absent.txt").as_deref(), Some("old\n"));
        assert_eq!(repo.read("app.txt").as_deref(), Some("v0\n"));
    }

    #[cfg(windows)]
    #[test]
    fn a_file_that_cannot_be_removed_fails_the_undo() {
        use std::os::windows::fs::OpenOptionsExt as _;
        let repo = Repo::new();
        let checkpoint = repo.checkpoint();
        repo.write("held.txt", "held\n");
        repo.write("other.txt", "other\n");
        // Shared with nobody, so it cannot be read into the snapshot or removed.
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(repo.0.join("held.txt"))
            .unwrap();
        let outcome = repo.undo(&checkpoint);
        drop(held);
        assert!(outcome.is_err(), "{outcome:?}");
        assert_eq!(repo.read("held.txt").as_deref(), Some("held\n"));
    }
}
