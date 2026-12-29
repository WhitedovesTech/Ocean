//! Local repository status with the same JSON and error fields as Node's
//! `GitVcsDriver.statusDetailsLocal`.

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    sync::{
        LazyLock, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::Serialize;
use serde_json::{Value, json};

pub mod checkout;
pub mod commit;
pub mod push;
pub mod review;
mod review_parse;
mod review_prints;

use crate::status_fetch;
use crate::{
    refs::{Failed, GitFailure, compare_names, driver_failure},
    runner::{GitOutput, RunGitOptions, Runner, run_git_with_options},
    win_path,
};

const WORKSPACE_GIT_HARDENED_CONFIG_ARGS: &[&str] = &[
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.untrackedCache=false",
];

const REVIEW_UNTRACKED_MAX_FILES: usize = 5_000;
const REVIEW_UNTRACKED_MAX_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct StatusFileStat {
    pub path: String,
    pub insertions: u64,
    pub deletions: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct WorkingTreeStatus {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root_path: Option<String>,
    pub files: Vec<StatusFileStat>,
    pub insertions: u64,
    pub deletions: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct BranchChanges {
    pub base_ref: Option<String>,
    pub insertions: u64,
    pub deletions: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GitStatusDetails {
    pub is_repo: bool,
    pub has_origin_remote: bool,
    pub is_default_branch: bool,
    pub branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    pub upstream_ref: Option<String>,
    pub has_working_tree_changes: bool,
    pub working_tree: WorkingTreeStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch_changes: Option<BranchChanges>,
    pub has_upstream: bool,
    pub ahead_count: u64,
    pub behind_count: u64,
    pub ahead_of_default_count: u64,
}

#[derive(Debug, Clone, Default)]
pub struct LocalStatusOptions {
    pub include_divergence: Option<bool>,
    pub include_numstat: Option<bool>,
    pub include_branch_changes: bool,
    pub full_stat_check: bool,
}

pub fn non_repository_status() -> GitStatusDetails {
    GitStatusDetails {
        is_repo: false,
        has_origin_remote: false,
        is_default_branch: false,
        branch: None,
        head_sha: None,
        upstream_ref: None,
        has_working_tree_changes: false,
        working_tree: WorkingTreeStatus::default(),
        branch_changes: None,
        has_upstream: false,
        ahead_count: 0,
        behind_count: 0,
        ahead_of_default_count: 0,
    }
}

struct Ran {
    output: GitOutput,
}

impl Ran {
    fn code(&self) -> i32 {
        self.output.code
    }

    fn stdout(&self) -> String {
        self.output.stdout_lossy()
    }

    fn stderr(&self) -> String {
        self.output.stderr_lossy()
    }
}

fn spawn_failure(operation: &str, cwd: &str, args: &[String]) -> Failed {
    Box::new(GitFailure {
        operation: operation.to_string(),
        command: "git".to_string(),
        cwd: cwd.to_string(),
        argument_count: Some(args.len()),
        exit_code: None,
        stdout_length: None,
        stderr_length: None,
        reason: None,
        detail: "Failed to spawn Git process.".to_string(),
    })
}

#[allow(clippy::too_many_arguments)]
fn git(
    operation: &str,
    cwd: &str,
    args: &[String],
    envs: &[(&str, &str)],
    stdin: Option<&[u8]>,
    allow_nonzero: bool,
) -> Result<Ran, Failed> {
    git_with(
        operation,
        cwd,
        args,
        envs,
        stdin,
        RunGitOptions::new(Runner::Driver, allow_nonzero),
    )
}

/// Node asks for English diagnostics on these, and on these only.
const ENGLISH_DIAGNOSTICS: &[&str] = &[
    "GitVcsDriver.resolveRepositoryPaths.commonDir",
    "GitVcsDriver.resolveRepositoryPaths.layout",
    "GitVcsDriver.statusDetails.indexPath",
    "GitVcsDriver.statusDetails.status",
    "GitVcsDriver.statusDetails.numstat",
    "GitVcsDriver.statusDetailsRemote.branch",
];

thread_local! {
    /// The private git-lfs folder of the status being read on this thread.
    static LFS_STORAGE: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// git-lfs's clean filter copies each file into `<lfs.storage>/tmp` while
/// hashing it and strands that copy when killed, so a status read gets storage
/// that is removed with it.
struct PrivateLfs(PathBuf);

impl PrivateLfs {
    fn create(git_common_dir: &str) -> Option<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let folder = Path::new(git_common_dir).join("objects").join(format!(
            "tmp_objdir-ocean-status-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&folder).ok()?;
        LFS_STORAGE.set(Some(folder.to_string_lossy().into_owned()));
        Some(Self(folder))
    }
}

impl Drop for PrivateLfs {
    fn drop(&mut self) {
        LFS_STORAGE.set(None);
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The commands Node gives that folder to.
fn takes_private_lfs(operation: &str) -> bool {
    matches!(
        operation,
        "GitVcsDriver.statusDetails.status"
            | "GitVcsDriver.statusDetails.numstat"
            | "GitVcsDriver.readBranchChangeTotals"
    ) || operation.starts_with("GitVcsDriver.statusDetails.refreshIndex")
}

fn git_with(
    operation: &str,
    cwd: &str,
    args: &[String],
    envs: &[(&str, &str)],
    stdin: Option<&[u8]>,
    options: RunGitOptions<'_>,
) -> Result<Ran, Failed> {
    let mut env_os: Vec<(&str, &OsStr)> = envs
        .iter()
        .map(|(key, value)| (*key, OsStr::new(*value)))
        .collect();
    if ENGLISH_DIAGNOSTICS.contains(&operation) {
        env_os.push(("LANGUAGE", OsStr::new("C")));
    }
    let storage = LFS_STORAGE
        .with_borrow(Clone::clone)
        .filter(|_| takes_private_lfs(operation));
    let options = RunGitOptions {
        lfs_storage: storage.as_deref(),
        ..options
    };
    let output = run_git_with_options(
        operation,
        Path::new(cwd),
        args.iter().map(String::as_str),
        &env_os,
        stdin,
        options,
    )
    .map_err(|error| driver_failure(operation, cwd, args.len(), &error))?;
    Ok(Ran { output })
}

fn args_of(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_string()).collect()
}

fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

fn non_repository_stderr(stderr: &str) -> bool {
    let lower = stderr.to_lowercase();
    lower.contains("not a git repository")
        || lower.contains("gitfile does not point to a valid repository")
}

fn is_unborn_head_stderr(stderr: &str) -> bool {
    let lower = stderr.to_lowercase();
    lower.contains("bad revision 'head'")
        || (lower.contains("unknown revision") && lower.contains("path not in the working tree"))
}

fn is_oid(value: &str) -> bool {
    (value.len() == 40 || value.len() == 64)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn trim_ascii(value: &str) -> &str {
    win_path::trim_ascii(value)
}

fn js_trim(value: &str) -> &str {
    win_path::js_trim(value)
}

fn parse_branch_ab(value: &str) -> (u64, u64) {
    let Some(rest) = value.strip_prefix('+') else {
        return (0, 0);
    };
    let digits_end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    if digits_end == 0 {
        return (0, 0);
    }
    let ahead = rest[..digits_end].parse::<u64>().unwrap_or(0);
    let after_ahead = &rest[digits_end..];
    let trimmed = after_ahead.trim_start_matches(is_js_space);
    if trimmed.len() == after_ahead.len() || trimmed.is_empty() {
        return (0, 0);
    }
    let Some(behind_digits) = trimmed.strip_prefix('-') else {
        return (0, 0);
    };
    if behind_digits.is_empty() || !behind_digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return (0, 0);
    }
    let behind = behind_digits.parse::<u64>().unwrap_or(0);
    (ahead, behind)
}

fn is_js_space(c: char) -> bool {
    matches!(
        c,
        '\u{0009}'..='\u{000D}'
            | '\u{0020}'
            | '\u{00A0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200A}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202F}'
            | '\u{205F}'
            | '\u{3000}'
            | '\u{FEFF}'
    )
}

fn parse_porcelain_path(record: &str) -> Option<String> {
    let count = match record.chars().next()? {
        '1' => 8,
        '2' => 9,
        'u' => 10,
        '?' | '!' => 1,
        _ => return None,
    };
    let path = record
        .split(' ')
        .skip(count)
        .collect::<Vec<&str>>()
        .join(" ");
    if path.is_empty() { None } else { Some(path) }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PreviewKind {
    Pdf,
    Image,
    Video,
    Audio,
    Font,
    Archive,
    Sqlite,
    Docx,
    Xlsx,
    Pptx,
    Odt,
    Ods,
    Odp,
    Rtf,
    Epub,
    Ipynb,
    Other,
}

fn preview_kind(name: &str) -> PreviewKind {
    let lower = name.to_lowercase();
    const OFFICE: [(&str, PreviewKind); 9] = [
        (".docx", PreviewKind::Docx),
        (".xlsx", PreviewKind::Xlsx),
        (".pptx", PreviewKind::Pptx),
        (".odt", PreviewKind::Odt),
        (".ods", PreviewKind::Ods),
        (".odp", PreviewKind::Odp),
        (".rtf", PreviewKind::Rtf),
        (".epub", PreviewKind::Epub),
        (".ipynb", PreviewKind::Ipynb),
    ];
    for (suffix, kind) in OFFICE {
        if lower.ends_with(suffix) {
            return kind;
        }
    }
    let extension = match lower.rfind('.') {
        Some(index) => lower[index..].to_string(),
        None => lower
            .chars()
            .last()
            .map_or_else(String::new, |c| c.to_string()),
    };
    match extension.as_str() {
        ".zip" | ".jar" | ".tar" | ".gz" | ".tgz" | ".dmg" => return PreviewKind::Archive,
        ".sqlite" | ".sqlite3" | ".db" => return PreviewKind::Sqlite,
        ".pdf" => return PreviewKind::Pdf,
        _ => {}
    }
    if lower.ends_with(".ttf")
        || lower.ends_with(".otf")
        || lower.ends_with(".woff")
        || lower.ends_with(".woff2")
    {
        return PreviewKind::Font;
    }
    let simple_extension = extension
        .strip_prefix('.')
        .filter(|rest| !rest.is_empty())
        .filter(|rest| rest.chars().all(|c| c.is_ascii_alphanumeric()));
    if let Some(rest) = simple_extension {
        if matches!(
            rest,
            "apng"
                | "avif"
                | "bmp"
                | "gif"
                | "ico"
                | "heic"
                | "heif"
                | "jfif"
                | "jpeg"
                | "jpg"
                | "png"
                | "svg"
                | "tif"
                | "tiff"
                | "webp"
        ) {
            return PreviewKind::Image;
        }
        if matches!(
            rest,
            "avi" | "m2t" | "m2ts" | "m4v" | "mkv" | "mov" | "mp4" | "ogv" | "webm"
        ) {
            return PreviewKind::Video;
        }
    }
    let audio_extension = extension
        .strip_prefix('.')
        .filter(|rest| !rest.is_empty())
        .filter(|rest| rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'));
    if audio_extension.is_some_and(|rest| {
        matches!(
            rest,
            "mp3"
                | "wav"
                | "ogg"
                | "oga"
                | "flac"
                | "aac"
                | "m4a"
                | "opus"
                | "aiff"
                | "webm-audio"
                | "weba"
        )
    }) {
        return PreviewKind::Audio;
    }
    PreviewKind::Other
}

fn is_binary_format(path: &str) -> bool {
    let binary = matches!(
        preview_kind(path),
        PreviewKind::Pdf
            | PreviewKind::Image
            | PreviewKind::Video
            | PreviewKind::Audio
            | PreviewKind::Font
            | PreviewKind::Archive
            | PreviewKind::Sqlite
            | PreviewKind::Docx
            | PreviewKind::Xlsx
            | PreviewKind::Pptx
            | PreviewKind::Odt
            | PreviewKind::Ods
            | PreviewKind::Odp
            | PreviewKind::Epub
    );
    let lower = path.to_lowercase();
    binary && !lower.ends_with(".svg") && !lower.ends_with(".db")
}

struct NumstatEntry {
    path: String,
    additions: u64,
    deletions: u64,
}

fn parse_review_numstat(stdout: &str) -> Vec<NumstatEntry> {
    let fields: Vec<&str> = stdout.split('\0').collect();
    let mut files = Vec::new();
    let mut index = 0usize;
    while index < fields.len() {
        let field = fields[index];
        if let Some(stripped) = field.strip_prefix(':') {
            let parts: Vec<&str> = stripped.split(' ').collect();
            let status = parts.last().copied().unwrap_or("");
            if status.starts_with('R') || status.starts_with('C') {
                index += 1;
            }
            index += 1;
            index += 1;
            continue;
        }
        let Some((first, rest)) = split_numstat_field(field) else {
            index += 1;
            continue;
        };
        let Some((second, path_part)) = split_numstat_counts(rest) else {
            index += 1;
            continue;
        };
        let binary_count = first == "-";
        let path = if path_part.is_empty() {
            index += 1;
            let _previous = fields.get(index).copied().unwrap_or("");
            index += 1;
            fields.get(index).copied().unwrap_or("").to_string()
        } else {
            path_part.to_string()
        };
        let binary = binary_count || is_binary_format(&path);
        let additions = if binary {
            0
        } else {
            first.parse::<u64>().unwrap_or(0)
        };
        let deletions = if binary {
            0
        } else {
            second.parse::<u64>().unwrap_or(0)
        };
        files.push(NumstatEntry {
            path,
            additions,
            deletions,
        });
        index += 1;
    }
    files
}

fn split_numstat_field(field: &str) -> Option<(&str, &str)> {
    let (first, rest) = field.split_once('\t')?;
    if !is_numstat_count(first) {
        return None;
    }
    Some((first, rest))
}

fn split_numstat_counts(rest: &str) -> Option<(&str, &str)> {
    let (second, path_part) = rest.split_once('\t')?;
    if !is_numstat_count(second) {
        return None;
    }
    Some((second, path_part))
}

fn is_numstat_count(value: &str) -> bool {
    value == "-" || (!value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()))
}

struct RepositoryPaths {
    git_common_dir: String,
    #[allow(dead_code)]
    git_dir: Option<String>,
    worktree_root: Option<String>,
}

fn strip_one_lf(value: &str) -> &str {
    value.strip_suffix('\n').unwrap_or(value)
}

fn git_common_failure(
    operation: &str,
    cwd: &str,
    arguments: usize,
    code: i32,
    stdout: &str,
    stderr: &str,
    detail: &str,
) -> Failed {
    Box::new(GitFailure {
        operation: operation.to_string(),
        command: "git".to_string(),
        cwd: cwd.to_string(),
        argument_count: Some(arguments),
        exit_code: Some(code),
        stdout_length: Some(utf16_len(stdout)),
        stderr_length: Some(utf16_len(stderr)),
        reason: None,
        detail: detail.to_string(),
    })
}

fn resolve_git_common_dir_output(cwd: &str, common_dir_output: &str) -> String {
    let physical_cwd = win_path::real_path(cwd).unwrap_or_else(|| cwd.to_string());
    let resolved = if win_path::is_absolute(common_dir_output) {
        win_path::normalize(common_dir_output)
    } else {
        win_path::resolve(&physical_cwd, common_dir_output)
    };
    win_path::real_path(&resolved).unwrap_or(resolved)
}

fn read_git_common_dir(cwd: &str) -> Result<Option<String>, Failed> {
    let args = args_of(&["rev-parse", "--git-common-dir"]);
    let result = git(
        "GitVcsDriver.resolveRepositoryPaths.commonDir",
        cwd,
        &args,
        &[],
        None,
        true,
    )?;
    if result.code() != 0 {
        let stderr = result.stderr();
        let trimmed = js_trim(&stderr);
        if non_repository_stderr(trimmed) {
            return Ok(None);
        }
        let stdout = result.stdout();
        return Err(git_common_failure(
            "GitVcsDriver.resolveRepositoryPaths.commonDir",
            cwd,
            args.len(),
            result.code(),
            &stdout,
            &stderr,
            "Failed to resolve the Git common directory.",
        ));
    }
    let stdout = result.stdout();
    Ok(Some(resolve_git_common_dir_output(
        cwd,
        strip_one_lf(&stdout),
    )))
}

fn normalize_worktree_root_output(cwd: &str, output: &str) -> Option<String> {
    if output.is_empty() {
        return None;
    }
    if win_path::is_absolute(output) {
        Some(win_path::normalize(output))
    } else {
        Some(win_path::normalize(&win_path::resolve(cwd, output)))
    }
}

fn read_worktree_root(cwd: &str) -> Result<Option<String>, Failed> {
    let args = args_of(&["rev-parse", "--show-toplevel"]);
    let result = git(
        "GitVcsDriver.resolveRepositoryPaths.worktreeRoot",
        cwd,
        &args,
        &[],
        None,
        true,
    )?;
    if result.code() != 0 {
        return Ok(None);
    }
    let stdout = result.stdout();
    Ok(normalize_worktree_root_output(cwd, strip_one_lf(&stdout)))
}

fn resolve_repository_paths(cwd: &str) -> Result<Option<RepositoryPaths>, Failed> {
    let layout_args = args_of(&[
        "rev-parse",
        "--git-common-dir",
        "--show-toplevel",
        "--absolute-git-dir",
    ]);
    let layout = git(
        "GitVcsDriver.resolveRepositoryPaths.layout",
        cwd,
        &layout_args,
        &[],
        None,
        true,
    )?;
    let layout_stdout = layout.stdout();
    let layout_fields: Vec<&str> = strip_one_lf(&layout_stdout).split('\n').collect();
    let parsed_fields: Option<(String, String, String)> = if layout.code() == 0
        && layout_fields.len() == 3
        && layout_fields.iter().all(|f| !f.is_empty())
    {
        Some((
            layout_fields[0].to_string(),
            layout_fields[1].to_string(),
            layout_fields[2].to_string(),
        ))
    } else {
        None
    };
    let git_common_dir = match parsed_fields.as_ref() {
        Some((common_dir_output, _, _)) => {
            Some(resolve_git_common_dir_output(cwd, common_dir_output))
        }
        None => read_git_common_dir(cwd)?,
    };
    let Some(git_common_dir) = git_common_dir else {
        return Ok(None);
    };
    let worktree_root = match parsed_fields.as_ref() {
        Some((_, root_output, _)) => normalize_worktree_root_output(cwd, root_output),
        None => {
            if layout.code() == 0 {
                read_worktree_root(cwd)?
            } else {
                None
            }
        }
    };
    let git_dir = parsed_fields
        .as_ref()
        .map(|(_, _, git_dir_output)| git_dir_output)
        .filter(|git_dir_output| win_path::is_absolute(git_dir_output))
        .map(|git_dir_output| win_path::normalize(git_dir_output));
    Ok(Some(RepositoryPaths {
        git_common_dir,
        git_dir,
        worktree_root,
    }))
}

type ConfigValues = HashMap<String, Option<String>>;

struct StatusConfigLookup {
    values: ConfigValues,
    lookup_ok: bool,
}

fn read_status_config_lookup(cwd: &str) -> StatusConfigLookup {
    let args = args_of(&[
        "config",
        "--null",
        "--get-regexp",
        "^(status\\.showuntrackedfiles|core\\.(trustctime|checkstat|fsmonitor|untrackedcache))$",
    ]);
    // Only `git config` honours GIT_CONFIG; status reads the full config stack.
    let options = RunGitOptions {
        remove_env_names: &["GIT_CONFIG"],
        ..RunGitOptions::new(Runner::Driver, true)
    };
    let result = git_with(
        "GitVcsDriver.statusDetails.config",
        cwd,
        &args,
        &[],
        None,
        options,
    );
    let Ok(result) = result else {
        return StatusConfigLookup {
            values: HashMap::new(),
            lookup_ok: false,
        };
    };
    let lookup_ok = result.code() == 0 || result.code() == 1;
    let stdout = if result.code() == 0 {
        result.stdout()
    } else {
        String::new()
    };
    let mut values = HashMap::new();
    for entry in stdout.split('\0').filter(|entry| !entry.is_empty()) {
        match entry.split_once('\n') {
            Some((key, value)) => {
                values.insert(key.to_string(), Some(value.to_string()));
            }
            None => {
                values.insert(entry.to_string(), None);
            }
        }
    }
    StatusConfigLookup { values, lookup_ok }
}

fn config_text(values: &ConfigValues, key: &str) -> Option<String> {
    match values.get(key) {
        Some(Some(value)) => Some(value.clone()),
        _ => None,
    }
}

fn untracked_files_hidden_by_config(values: &ConfigValues) -> bool {
    let trimmed = config_text(values, "status.showuntrackedfiles")
        .map(|value| js_trim(&value).to_string())
        .filter(|value| !value.is_empty());
    match trimmed {
        None => false,
        Some(value) => !matches!(
            value.to_lowercase().as_str(),
            "normal" | "all" | "true" | "yes" | "on" | "1"
        ),
    }
}

fn index_refresh_reusable(lookup: &StatusConfigLookup) -> bool {
    if !lookup.lookup_ok {
        return false;
    }
    let trustctime = match lookup.values.get("core.trustctime") {
        Some(Some(value)) => js_trim(value).eq_ignore_ascii_case("true"),
        None | Some(None) => true,
    };
    let checkstat = match lookup.values.get("core.checkstat") {
        Some(Some(value)) => js_trim(value).eq_ignore_ascii_case("default"),
        None | Some(None) => true,
    };
    trustctime && checkstat
}

fn config_flag_true(values: &ConfigValues, key: &str) -> bool {
    match values.get(key) {
        Some(Some(value)) => value.eq_ignore_ascii_case("true"),
        None | Some(None) => false,
    }
}

#[derive(Clone)]
struct BaseBranch {
    base_ref: String,
    comparison_ref: String,
}

fn read_config_value(cwd: &str, key: &str) -> Result<Option<String>, Failed> {
    let args = args_of(&["config", "--get", key]);
    let result = git("GitVcsDriver.readConfigValue", cwd, &args, &[], None, true)?;
    let stdout = result.stdout();
    let trimmed = trim_ascii(&stdout);
    Ok(if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    })
}

fn branch_exists(cwd: &str, ref_name: &str) -> Result<bool, Failed> {
    let args = args_of(&[
        "show-ref",
        "--verify",
        "--quiet",
        &format!("refs/heads/{ref_name}"),
    ]);
    let result = git("GitVcsDriver.branchExists", cwd, &args, &[], None, true)?;
    Ok(result.code() == 0)
}

pub(crate) fn remote_branch_exists(
    cwd: &str,
    remote_name: &str,
    ref_name: &str,
) -> Result<bool, Failed> {
    let args = args_of(&[
        "show-ref",
        "--verify",
        "--quiet",
        &format!("refs/remotes/{remote_name}/{ref_name}"),
    ]);
    let result = git(
        "GitVcsDriver.remoteBranchExists",
        cwd,
        &args,
        &[],
        None,
        true,
    )?;
    Ok(result.code() == 0)
}

fn remote_exists(cwd: &str, remote_name: &str) -> Result<bool, Failed> {
    let args = args_of(&["remote", "get-url", "--", remote_name]);
    let result = git("GitVcsDriver.remoteExists", cwd, &args, &[], None, true)?;
    Ok(result.code() == 0)
}

pub(crate) fn list_remote_names(cwd: &str, git_dir_args: &[String]) -> Result<Vec<String>, Failed> {
    let mut args = git_dir_args.to_vec();
    args.push("remote".to_string());
    let result = git("GitVcsDriver.listRemoteNames", cwd, &args, &[], None, false)?;
    let stdout = result.stdout();
    Ok(stdout
        .split('\n')
        .map(trim_ascii)
        .filter(|name| !name.is_empty())
        .map(ToOwned::to_owned)
        .collect())
}

fn parse_default_branch_from_remote_head_ref(value: &str, remote_name: &str) -> Option<String> {
    let trimmed = trim_ascii(value);
    let prefix = format!("refs/remotes/{remote_name}/");
    let rest = trimmed.strip_prefix(&prefix)?;
    if rest.is_empty() || rest == "HEAD" {
        None
    } else {
        Some(rest.to_string())
    }
}

fn resolve_default_branch_name(
    cwd: &str,
    remote_name: &str,
    git_dir_args: &[String],
) -> Result<Option<String>, Failed> {
    let mut args = git_dir_args.to_vec();
    args.extend(args_of(&[
        "rev-parse",
        "--verify",
        "--quiet",
        "--symbolic-full-name",
        &format!("refs/remotes/{remote_name}/HEAD"),
    ]));
    let result = git(
        "GitVcsDriver.resolveDefaultBranchName",
        cwd,
        &args,
        &[],
        None,
        true,
    )?;
    if result.code() != 0 {
        return Ok(None);
    }
    Ok(parse_default_branch_from_remote_head_ref(
        &result.stdout(),
        remote_name,
    ))
}

fn primary_remote_exists(git_common_dir: &str) -> Result<bool, Failed> {
    let fetch_cwd = if win_path::basename(git_common_dir) == ".git" {
        win_path::dirname(git_common_dir)
    } else {
        git_common_dir.to_string()
    };
    let args = args_of(&["--git-dir", git_common_dir, "remote"]);
    let result = git(
        "GitVcsDriver.statusDetails.primaryRemoteExists",
        &fetch_cwd,
        &args,
        &[],
        None,
        true,
    )?;
    Ok(result.code() == 0 && !result.stdout().is_empty())
}

fn has_any_remote(cwd: &str) -> Result<bool, Failed> {
    let paths = resolve_repository_paths(cwd).unwrap_or_default();
    match paths {
        None => Ok(!list_remote_names(cwd, &[])?.is_empty()),
        Some(paths) => primary_remote_exists(&paths.git_common_dir),
    }
}

pub(crate) fn find_primary_remote_name(cwd: &str) -> Result<Option<String>, Failed> {
    if !has_any_remote(cwd)? {
        return Ok(None);
    }
    if remote_exists(cwd, "origin")? {
        return Ok(Some("origin".to_string()));
    }
    let names = list_remote_names(cwd, &[])?;
    Ok(names.into_iter().next())
}

fn resolve_primary_default_branch_name(
    cwd: &str,
    git_dir_args: &[String],
) -> Result<Option<String>, Failed> {
    if let Some(origin_default) = resolve_default_branch_name(cwd, "origin", git_dir_args)? {
        return Ok(Some(origin_default));
    }
    let remote_names = list_remote_names(cwd, git_dir_args)?;
    let Some(first_remote) = remote_names.first() else {
        return Ok(None);
    };
    if remote_names.iter().any(|name| name == "origin") {
        return Ok(None);
    }
    resolve_default_branch_name(cwd, first_remote, git_dir_args)
}

fn resolve_comparison_base_ref(cwd: &str, base_ref: &str) -> Result<Option<BaseBranch>, Failed> {
    let comparison_ref =
        if base_ref.starts_with("refs/heads/") || base_ref.starts_with("refs/remotes/") {
            Some(base_ref.to_string())
        } else if base_ref.contains('/') && !base_ref.starts_with("refs/") {
            Some(format!("refs/remotes/{base_ref}"))
        } else {
            None
        };
    let Some(comparison_ref) = comparison_ref else {
        return Ok(None);
    };
    let args = args_of(&["show-ref", "--verify", "--quiet", &comparison_ref]);
    let result = git(
        "GitVcsDriver.resolveComparisonBaseRef",
        cwd,
        &args,
        &[],
        None,
        true,
    )?;
    if result.code() == 0 {
        Ok(Some(BaseBranch {
            base_ref: base_ref.to_string(),
            comparison_ref,
        }))
    } else {
        Ok(None)
    }
}

fn resolve_tracked_remote_base_ref(
    cwd: &str,
    ref_name: &str,
) -> Result<Option<BaseBranch>, Failed> {
    let args = args_of(&[
        "rev-parse",
        "--symbolic-full-name",
        &format!("{ref_name}@{{upstream}}"),
    ]);
    let result = git(
        "GitVcsDriver.resolveTrackedRemoteBaseRef",
        cwd,
        &args,
        &[],
        None,
        true,
    )?;
    let stdout = result.stdout();
    let comparison_ref = trim_ascii(&stdout).to_string();
    if result.code() != 0 || !comparison_ref.starts_with("refs/remotes/") {
        return Ok(None);
    }
    let base_ref = comparison_ref
        .strip_prefix("refs/remotes/")
        .unwrap_or(&comparison_ref)
        .to_string();
    Ok(Some(BaseBranch {
        base_ref,
        comparison_ref,
    }))
}

fn read_branch_base(cwd: &str, branch: &str) -> Result<Option<String>, Failed> {
    if let Some(base) = read_config_value(cwd, &format!("branch.{branch}.ocean-merge-base"))? {
        return Ok(Some(base));
    }
    read_config_value(cwd, &format!("branch.{branch}.gh-merge-base"))
}

fn find_base_branch_for_no_upstream(
    cwd: &str,
    ref_name: &str,
    allow_remote_of_current: bool,
) -> Result<Option<BaseBranch>, Failed> {
    if let Some(configured_base_ref) =
        read_config_value(cwd, &format!("branch.{ref_name}.ocean-merge-base-ref"))?
        && (configured_base_ref.starts_with("refs/heads/")
            || configured_base_ref.starts_with("refs/remotes/"))
        && let Some(base) = resolve_comparison_base_ref(cwd, &configured_base_ref)?
    {
        let short_ref = configured_base_ref
            .strip_prefix("refs/remotes/")
            .unwrap_or(&configured_base_ref);
        let base_ref = if branch_exists(cwd, short_ref)? {
            configured_base_ref
        } else {
            short_ref.to_string()
        };
        return Ok(Some(BaseBranch {
            base_ref,
            comparison_ref: base.comparison_ref,
        }));
    }

    let configured_base_branch = read_branch_base(cwd, ref_name)?.unwrap_or_default();
    let configured_base = resolve_comparison_base_ref(cwd, &configured_base_branch)?;
    if let Some(configured_base) = configured_base {
        if configured_base_branch.contains('/')
            && !configured_base_branch.starts_with("refs/")
            && branch_exists(cwd, &configured_base_branch)?
        {
            let comparison_ref = format!("refs/heads/{configured_base_branch}");
            return Ok(Some(BaseBranch {
                base_ref: comparison_ref.clone(),
                comparison_ref,
            }));
        }
        return Ok(Some(configured_base));
    }
    if !configured_base_branch.is_empty()
        && configured_base_branch != ref_name
        && let Some(tracked_base) = resolve_tracked_remote_base_ref(cwd, &configured_base_branch)?
    {
        return Ok(Some(tracked_base));
    }

    let primary_remote_name = find_primary_remote_name(cwd).unwrap_or(None);
    for candidate_index in 0..4 {
        let candidate: Option<String> = match candidate_index {
            0 => Some(configured_base_branch.clone()),
            1 => match &primary_remote_name {
                Some(remote) => resolve_default_branch_name(cwd, remote, &[])?,
                None => None,
            },
            2 => Some("main".to_string()),
            _ => Some("master".to_string()),
        };
        let Some(candidate) = candidate else {
            continue;
        };
        if candidate.is_empty() {
            continue;
        }
        let remote_prefix = primary_remote_name
            .as_ref()
            .filter(|primary| primary.as_str() != "origin")
            .map(|primary| format!("{primary}/"));
        let normalized_candidate = if let Some(rest) = candidate.strip_prefix("origin/") {
            rest.to_string()
        } else if let Some(prefix) = &remote_prefix
            && let Some(rest) = candidate.strip_prefix(prefix)
        {
            rest.to_string()
        } else {
            candidate
        };
        if normalized_candidate.is_empty() {
            continue;
        }
        if normalized_candidate == ref_name {
            if allow_remote_of_current {
                if let Some(tracked_remote_base) = resolve_tracked_remote_base_ref(cwd, ref_name)? {
                    return Ok(Some(tracked_remote_base));
                }
                if let Some(primary) = &primary_remote_name
                    && remote_branch_exists(cwd, primary, &normalized_candidate)?
                {
                    return Ok(Some(BaseBranch {
                        base_ref: format!("{primary}/{normalized_candidate}"),
                        comparison_ref: format!("refs/remotes/{primary}/{normalized_candidate}"),
                    }));
                }
            }
            continue;
        }
        if let Some(primary) = &primary_remote_name
            && remote_branch_exists(cwd, primary, &normalized_candidate)?
        {
            return Ok(Some(BaseBranch {
                base_ref: format!("{primary}/{normalized_candidate}"),
                comparison_ref: format!("refs/remotes/{primary}/{normalized_candidate}"),
            }));
        }
        if branch_exists(cwd, &normalized_candidate)? {
            return Ok(Some(BaseBranch {
                base_ref: normalized_candidate.clone(),
                comparison_ref: format!("refs/heads/{normalized_candidate}"),
            }));
        }
    }
    Ok(None)
}

fn parse_js_int(value: &str) -> Option<f64> {
    let trimmed = js_trim(value);
    let mut chars = trimmed.chars().peekable();
    let mut negative = false;
    match chars.peek() {
        Some('+') => {
            chars.next();
        }
        Some('-') => {
            negative = true;
            chars.next();
        }
        _ => {}
    }
    let mut digits = String::new();
    while let Some(c) = chars.peek() {
        if c.is_ascii_digit() {
            digits.push(*c);
            chars.next();
        } else {
            break;
        }
    }
    if digits.is_empty() {
        return None;
    }
    let number = digits.parse::<f64>().ok()?;
    if !number.is_finite() {
        return None;
    }
    Some(if negative { -number } else { number })
}

fn compute_ahead_count_against_base(cwd: &str, ref_name: &str, head: &str) -> u64 {
    let base = match find_base_branch_for_no_upstream(cwd, ref_name, false) {
        Ok(Some(base)) => base,
        _ => return 0,
    };
    let args = args_of(&[
        "rev-list",
        "--count",
        "--end-of-options",
        &format!("{}..{head}", base.comparison_ref),
    ]);
    let Ok(result) = git(
        "GitVcsDriver.computeAheadCountAgainstBase",
        cwd,
        &args,
        &[],
        None,
        true,
    ) else {
        return 0;
    };
    if result.code() != 0 {
        return 0;
    }
    parse_js_int(&result.stdout())
        .map(|value| if value > 0.0 { value as u64 } else { 0 })
        .unwrap_or(0)
}

fn git_version_at_least(version_output: &str, minor: u32) -> bool {
    let Some(rest) = version_output.strip_prefix("git version ") else {
        return false;
    };
    let Some((major_text, after_major)) = rest.split_once('.') else {
        return false;
    };
    let major_digits: String = major_text
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if major_digits.is_empty() || major_digits.len() != major_text.len() {
        return false;
    }
    let minor_digits: String = after_major
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if minor_digits.is_empty() {
        return false;
    }
    let Ok(major) = major_digits.parse::<u32>() else {
        return false;
    };
    let Ok(minor_number) = minor_digits.parse::<u32>() else {
        return false;
    };
    major > 2 || (major == 2 && minor_number >= minor)
}

fn git_at_least(cwd: &str, minor: u32) -> bool {
    let args = args_of(&["version"]);
    let Ok(result) = git("GitVcsDriver.version", cwd, &args, &[], None, false) else {
        return false;
    };
    git_version_at_least(&result.stdout(), minor)
}

fn read_empty_tree_hash(cwd: &str) -> Result<String, Failed> {
    let null_device = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let args = args_of(&["hash-object", "-t", "tree", null_device]);
    let result = git(
        "GitVcsDriver.review.emptyTree",
        cwd,
        &args,
        &[],
        None,
        false,
    )?;
    Ok(js_trim(&result.stdout()).to_string())
}

#[derive(PartialEq, Eq)]
struct IndexStamp {
    len: u64,
    modified: Option<Duration>,
    created: Option<Duration>,
}

fn index_stamp(path: &str) -> Option<IndexStamp> {
    let metadata = fs::metadata(Path::new(path)).ok()?;
    let time = |value: std::io::Result<SystemTime>| {
        value
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
    };
    Some(IndexStamp {
        len: metadata.len(),
        modified: time(metadata.modified()),
        created: time(metadata.created()),
    })
}

fn contains_gitlink(output: &str) -> bool {
    let bytes = output.as_bytes();
    let mut start = 0usize;
    while let Some(found) = output[start..].find("160000") {
        let pos = start + found;
        let after = pos + 6;
        let before_ok = pos == 0 || bytes[pos - 1] == 0;
        let after_ok = after < bytes.len() && (bytes[after] == b' ' || bytes[after] == 0);
        if before_ok && after_ok {
            return true;
        }
        start = pos + 1;
        if start >= output.len() {
            break;
        }
    }
    false
}

fn workspace_config_args() -> Vec<String> {
    WORKSPACE_GIT_HARDENED_CONFIG_ARGS
        .iter()
        .map(|value| (*value).to_string())
        .collect()
}

fn read_status_config_args(
    cwd: &str,
    lookup: &StatusConfigLookup,
    include_divergence: bool,
    index: Option<&str>,
    root: Option<&str>,
) -> Vec<String> {
    let monitor = config_flag_true(&lookup.values, "core.fsmonitor");
    let untracked = config_flag_true(&lookup.values, "core.untrackedcache");
    if include_divergence
        || !index_refresh_reusable(lookup)
        || (!monitor && !untracked)
        || index.is_none()
        || root.is_none()
    {
        return workspace_config_args();
    }
    let (Some(index), Some(root)) = (index, root) else {
        return workspace_config_args();
    };
    let version_args = args_of(&["version"]);
    let Ok(version) = git("GitVcsDriver.version", cwd, &version_args, &[], None, false) else {
        return workspace_config_args();
    };
    let version_stdout = version.stdout();
    if !git_version_at_least(&version_stdout, 37) {
        return workspace_config_args();
    }
    let modes_only = git_version_at_least(&version_stdout, 38);
    let Some(stamp) = index_stamp(index) else {
        return workspace_config_args();
    };
    let mut ls_args = workspace_config_args();
    ls_args.push("ls-files".to_string());
    ls_args.push(if modes_only {
        "--format=%(objectmode)".to_string()
    } else {
        "--stage".to_string()
    });
    ls_args.push("-z".to_string());
    let Ok(listing) = git(
        "GitVcsDriver.statusDetails.gitlinks",
        root,
        &ls_args,
        &[],
        None,
        true,
    ) else {
        return workspace_config_args();
    };
    if listing.code() != 0 || contains_gitlink(&listing.stdout()) {
        return workspace_config_args();
    }
    if index_stamp(index).as_ref() != Some(&stamp) {
        return workspace_config_args();
    }
    vec![
        "-c".to_string(),
        format!("core.fsmonitor={monitor}"),
        "-c".to_string(),
        format!("core.untrackedCache={untracked}"),
    ]
}

fn read_numstat_result(
    cwd: &str,
    ref_name: &str,
    env_index_file: Option<&str>,
    status_config: &[String],
) -> Result<Ran, Failed> {
    let mut args = status_config.to_vec();
    args.extend(args_of(&[
        "diff-index",
        "-M",
        "--numstat",
        "-z",
        ref_name,
        "--",
    ]));
    let envs: Vec<(&str, &str)> = match env_index_file {
        Some(value) => vec![("GIT_INDEX_FILE", value)],
        None => Vec::new(),
    };
    git(
        "GitVcsDriver.statusDetails.numstat",
        cwd,
        &args,
        &envs,
        None,
        true,
    )
}

fn read_working_tree(
    cwd: &str,
    ref_name: &str,
    env_index_file: Option<&str>,
    status_config: Option<&[String]>,
) -> Result<Vec<NumstatEntry>, Failed> {
    let config = status_config
        .map(ToOwned::to_owned)
        .unwrap_or_else(workspace_config_args);
    let mut result = read_numstat_result(cwd, ref_name, env_index_file, &config)?;
    if result.code() != 0 && is_unborn_head_stderr(&result.stderr()) {
        let empty = read_empty_tree_hash(cwd)?;
        result = read_numstat_result(cwd, &empty, env_index_file, &workspace_config_args())?;
    }
    if result.code() == 0 {
        return Ok(parse_review_numstat(&result.stdout()));
    }
    let stdout = result.stdout();
    let stderr = result.stderr();
    Err(Box::new(GitFailure {
        operation: "GitVcsDriver.statusDetails.numstat".to_string(),
        command: "git".to_string(),
        cwd: cwd.to_string(),
        argument_count: Some(6),
        exit_code: Some(result.code()),
        stdout_length: Some(utf16_len(&stdout)),
        stderr_length: Some(utf16_len(&stderr)),
        reason: None,
        detail: "git diff-index HEAD --numstat failed.".to_string(),
    }))
}

struct MergeBaseResult {
    base_ref: Option<String>,
    merge_base: String,
}

fn resolve_review_merge_base(
    cwd: &str,
    branch: Option<&str>,
    explicit: Option<&str>,
) -> Result<MergeBaseResult, Failed> {
    let base = match (explicit, branch) {
        (Some(explicit), _) => Some(match resolve_comparison_base_ref(cwd, explicit)? {
            Some(base) => base,
            None => BaseBranch {
                base_ref: explicit.to_string(),
                comparison_ref: if !explicit.starts_with("refs/") && branch_exists(cwd, explicit)? {
                    format!("refs/heads/{explicit}")
                } else {
                    explicit.to_string()
                },
            },
        }),
        (None, Some(name)) => find_base_branch_for_no_upstream(cwd, name, true).unwrap_or_default(),
        (None, None) => None,
    };
    let Some(base) = base else {
        return Ok(MergeBaseResult {
            base_ref: None,
            merge_base: "HEAD".to_string(),
        });
    };
    let args = args_of(&[
        "merge-base",
        "--end-of-options",
        &base.comparison_ref,
        "HEAD",
    ]);
    let result = git(
        "GitVcsDriver.resolveReviewMergeBase",
        cwd,
        &args,
        &[],
        None,
        true,
    )?;
    let stdout = result.stdout();
    let merge_base = js_trim(&stdout).to_string();
    if result.code() != 0 || merge_base.is_empty() {
        let head_args = args_of(&["rev-parse", "--verify", "--quiet", "HEAD"]);
        let head = git(
            "GitVcsDriver.resolveReviewMergeBase.head",
            cwd,
            &head_args,
            &[],
            None,
            true,
        )?;
        if explicit.is_none() && head.code() != 0 {
            return Ok(MergeBaseResult {
                base_ref: None,
                merge_base: "HEAD".to_string(),
            });
        }
        return Err(Box::new(GitFailure {
            operation: "GitVcsDriver.resolveReviewMergeBase".to_string(),
            command: "git".to_string(),
            cwd: cwd.to_string(),
            argument_count: Some(4),
            exit_code: Some(result.code()),
            stdout_length: None,
            stderr_length: None,
            reason: None,
            detail: format!(
                "Could not find a common commit between '{}' and HEAD.",
                base.base_ref
            ),
        }));
    }
    Ok(MergeBaseResult {
        base_ref: Some(base.base_ref),
        merge_base,
    })
}

struct TempIndexFile {
    path: String,
}

impl Drop for TempIndexFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

static TEMP_INDEX_COUNTER: AtomicU64 = AtomicU64::new(0);

fn create_temp_index() -> Result<TempIndexFile, Failed> {
    let base = std::env::temp_dir();
    let pid = std::process::id();
    for _ in 0..100 {
        let counter = TEMP_INDEX_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let path = base.join(format!("ocean-review-index-{pid}-{counter}-{nanos}"));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(_) => {
                return Ok(TempIndexFile {
                    path: path.to_string_lossy().into_owned(),
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return Err(spawn_failure("GitVcsDriver.prepareReviewIndex", "", &[])),
        }
    }
    Err(spawn_failure("GitVcsDriver.prepareReviewIndex", "", &[]))
}

fn copy_index_file(from: &str, to: &str) -> Result<(), Failed> {
    let metadata = fs::metadata(Path::new(from))
        .map_err(|_| spawn_failure("GitVcsDriver.prepareReviewIndex", from, &[]))?;
    fs::copy(Path::new(from), Path::new(to))
        .map_err(|_| spawn_failure("GitVcsDriver.prepareReviewIndex", from, &[]))?;
    let secs = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    let time = UNIX_EPOCH + Duration::from_secs(secs);
    let file = fs::OpenOptions::new()
        .write(true)
        .open(Path::new(to))
        .map_err(|_| spawn_failure("GitVcsDriver.prepareReviewIndex", from, &[]))?;
    let times = fs::FileTimes::new().set_accessed(time).set_modified(time);
    file.set_times(times)
        .map_err(|_| spawn_failure("GitVcsDriver.prepareReviewIndex", from, &[]))?;
    Ok(())
}

struct PreparedUntracked {
    env: Option<TempIndexFile>,
    omitted: bool,
}

struct Untracked<'a> {
    /// Counted only when all of them fit.
    allow_partial: bool,
    only_path: Option<&'a str>,
    /// What the pathspecs name, when all of it is already listed as untracked.
    listed: Option<&'a [String]>,
    known_index_path: Option<&'a str>,
    config_args: &'a [String],
}

/// Untracked files Git tracks none of, as `ls-files` lists them.
fn list_untracked(
    cwd: &str,
    path_args: &[String],
    with_tree: bool,
    config_args: &[String],
) -> Result<Ran, Failed> {
    let mut args = config_args.to_vec();
    args.extend(args_of(&["ls-files", "--others", "--exclude-standard"]));
    if with_tree {
        args.push("--with-tree=HEAD".to_string());
    }
    args.extend(args_of(&["-z", "--"]));
    args.extend(path_args.iter().cloned());
    let options = RunGitOptions {
        max_output_bytes: review::METADATA_MAX_BYTES,
        ..RunGitOptions::new(Runner::Driver, true)
    };
    let ran = git_with(
        "GitVcsDriver.review.listUntracked",
        cwd,
        &args,
        &[],
        None,
        options,
    )?;
    if !with_tree && ran.code() != 0 {
        return Err(spawn_failure(
            "GitVcsDriver.review.listUntracked",
            cwd,
            &args,
        ));
    }
    Ok(ran)
}

fn untracked_paths(ran: &Ran) -> Vec<String> {
    ran.stdout()
        .split('\0')
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

/// A temporary index that counts untracked files as added, or nothing when
/// they cannot be counted.
fn prepare_untracked_review_index(
    cwd: &str,
    path_args: &[String],
    what: &Untracked<'_>,
) -> Result<Option<PreparedUntracked>, Failed> {
    let config = what.config_args;
    // Only the untracked path itself in the pathspec: a rename's tracked
    // previous path needs its real index entry.
    let isolated = what.listed.is_some() || (what.only_path.is_some() && path_args.len() == 1);
    let listed = match what.listed {
        Some(listed) => listed.to_vec(),
        None => {
            // An isolated index reads no staged deletions, so `--with-tree`
            // drops them. It fails only without a HEAD, where there are none.
            let found = match isolated {
                true => list_untracked(cwd, path_args, true, config).and_then(|ran| {
                    if ran.code() == 0 {
                        Ok(ran)
                    } else {
                        list_untracked(cwd, path_args, false, config)
                    }
                }),
                false => list_untracked(cwd, path_args, false, config),
            };
            match found {
                Ok(ran) if !ran.output.truncated => untracked_paths(&ran),
                _ => return Ok(None),
            }
        }
    };
    // ls-files lists a nested repository with a trailing slash; its diff path
    // has none.
    let untracked: Vec<String> = listed
        .into_iter()
        .filter(|candidate| {
            what.only_path.is_none_or(|only| {
                candidate.as_str() == only || candidate.strip_suffix('/') == Some(only)
            })
        })
        .collect();
    if untracked.is_empty() {
        return Ok(Some(PreparedUntracked {
            env: None,
            omitted: false,
        }));
    }
    if untracked.len() > REVIEW_UNTRACKED_MAX_FILES {
        return Ok(None);
    }

    let mut deletion_args = config.to_vec();
    deletion_args.extend(args_of(&[
        "diff",
        "--cached",
        "--no-renames",
        "--name-only",
        "--diff-filter=D",
        "-z",
        "HEAD",
        "--",
    ]));
    let mut staged_deletions: HashSet<String> = HashSet::new();
    if !isolated {
        let deletions = git(
            "GitVcsDriver.readUnifiedWorkingTreeReviewDiff.stagedDeletions",
            cwd,
            &deletion_args,
            &[],
            None,
            true,
        )?;
        staged_deletions = untracked_paths(&deletions).into_iter().collect();
    }
    let index_value = match what.known_index_path {
        _ if isolated => String::new(),
        Some(path) => path.to_string(),
        None => {
            let index_args = args_of(&["rev-parse", "--git-path", "index"]);
            let result = git(
                "GitVcsDriver.readUnifiedWorkingTreeReviewDiff.indexPath",
                cwd,
                &index_args,
                &[],
                None,
                false,
            )?;
            result.stdout()
        }
    };

    let mut candidates: Vec<String> = Vec::new();
    for relative_path in untracked {
        if staged_deletions.contains(&relative_path) {
            continue;
        }
        if relative_path.ends_with('/') {
            let nested_cwd = win_path::resolve(cwd, &relative_path);
            let head_args = args_of(&["rev-parse", "--verify", "--quiet", "HEAD"]);
            let result = git(
                "GitVcsDriver.readUnifiedWorkingTreeReviewDiff.nestedRepositoryHead",
                &nested_cwd,
                &head_args,
                &[],
                None,
                true,
            )?;
            if result.code() == 1 {
                continue;
            }
        }
        candidates.push(relative_path);
    }

    let mut stats: Vec<(String, u64)> = Vec::new();
    for relative_path in candidates {
        let resolved = win_path::resolve(cwd, &relative_path);
        match fs::symlink_metadata(Path::new(&resolved)) {
            Ok(info) => {
                let size = if info.is_file() { info.len() } else { 0 };
                stats.push((relative_path, size));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => stats.push((relative_path, 0)),
        }
    }
    stats.sort_by_key(|(_, size)| *size);
    let mut paths_to_add: Vec<String> = Vec::new();
    let mut bytes = 0u64;
    for (relative_path, size) in &stats {
        bytes += *size;
        if bytes > REVIEW_UNTRACKED_MAX_BYTES {
            break;
        }
        paths_to_add.push(relative_path.clone());
    }
    let omitted = paths_to_add.len() < stats.len();
    if omitted && !what.allow_partial {
        return Ok(None);
    }
    if paths_to_add.is_empty() {
        return Ok(Some(PreparedUntracked { env: None, omitted }));
    }

    let temp_index = create_temp_index()?;
    let temp_path = temp_index.path.clone();
    let mut temp_config = config.to_vec();
    temp_config.extend(args_of(&[
        "-c",
        "core.splitIndex=false",
        "-c",
        "splitIndex.sharedIndexExpire=never",
    ]));
    if isolated {
        // An index holding only the added paths diffs as a copy of the real one
        // would. Git reads the missing file as an empty index.
        let _ = fs::remove_file(&temp_path);
    } else {
        let index_path = match what.known_index_path {
            Some(path) => path.to_string(),
            None => win_path::resolve(cwd, strip_one_lf(&index_value)),
        };
        let exists = Path::new(&index_path).exists();
        if exists {
            copy_index_file(&index_path, &temp_path)?;
        } else {
            let mut read_tree_args = config.to_vec();
            read_tree_args.extend(args_of(&["read-tree", "--empty"]));
            let read_tree = git(
                "GitVcsDriver.review.emptyIndex",
                cwd,
                &read_tree_args,
                &[("GIT_INDEX_FILE", temp_path.as_str())],
                None,
                false,
            )?;
            let _ = read_tree.code();
        }
        let mut expand_args = temp_config.clone();
        expand_args.push("update-index".to_string());
        expand_args.push("--no-split-index".to_string());
        git(
            "GitVcsDriver.readUnifiedWorkingTreeReviewDiff.expandSplitIndex",
            cwd,
            &expand_args,
            &[("GIT_INDEX_FILE", temp_path.as_str())],
            None,
            false,
        )?;
    }

    let add_sparse = git_at_least(cwd, 34);
    let mut add_args = temp_config;
    add_args.extend(args_of(&["-c", "core.preloadIndex=false"]));
    if !add_sparse {
        add_args.extend(args_of(&["-c", "core.sparseCheckout=false"]));
    }
    add_args.push("--literal-pathspecs".to_string());
    add_args.push("add".to_string());
    if add_sparse {
        add_args.push("--sparse".to_string());
    }
    add_args.extend(args_of(&[
        "--intent-to-add",
        "--pathspec-from-file=-",
        "--pathspec-file-nul",
    ]));
    let mut stdin = paths_to_add.join("\0");
    stdin.push('\0');
    let added = git(
        "GitVcsDriver.readUnifiedWorkingTreeReviewDiff.addUntracked",
        cwd,
        &add_args,
        &[("GIT_INDEX_FILE", temp_path.as_str())],
        Some(stdin.as_bytes()),
        true,
    )?;
    // A listed path that vanished or became ignored fails the whole add.
    if added.code() != 0 {
        return Ok(None);
    }
    Ok(Some(PreparedUntracked {
        env: Some(temp_index),
        omitted,
    }))
}

fn read_branch_change_totals(
    cwd: &str,
    branch: Option<&str>,
    untracked_roots: &[String],
    head_oid: Option<&str>,
    working_tree_totals: Option<(u64, u64)>,
    index_path: Option<&str>,
) -> Result<Option<BranchChanges>, Failed> {
    let resolved = resolve_review_merge_base(cwd, branch, None)?;
    let selected = if branch.is_none() || branch_exists(cwd, branch.unwrap_or(""))? {
        resolved
    } else {
        MergeBaseResult {
            base_ref: None,
            merge_base: "HEAD".to_string(),
        }
    };
    if let Some((insertions, deletions)) = working_tree_totals
        && untracked_roots.is_empty()
        && (selected.merge_base == "HEAD" || head_oid == Some(selected.merge_base.as_str()))
    {
        return Ok(Some(BranchChanges {
            base_ref: selected.base_ref,
            insertions,
            deletions,
        }));
    }
    let pathspecs: Vec<String> = if untracked_roots.len() <= 128
        && untracked_roots
            .iter()
            .map(|root| root.encode_utf16().count() + 16)
            .sum::<usize>()
            < 8_000
    {
        untracked_roots
            .iter()
            .map(|root| format!(":(top,literal){root}"))
            .collect()
    } else {
        Vec::new()
    };
    let mut temp_guard: Option<TempIndexFile> = None;
    if !untracked_roots.is_empty() {
        let prepared = prepare_untracked_review_index(
            cwd,
            &pathspecs,
            &Untracked {
                allow_partial: false,
                only_path: None,
                listed: None,
                known_index_path: index_path,
                config_args: &workspace_config_args(),
            },
        )?;
        match prepared {
            Some(prepared) => {
                temp_guard = prepared.env;
            }
            None => {
                return Err(spawn_failure(
                    "GitVcsDriver.readBranchChangeTotals",
                    cwd,
                    &[],
                ));
            }
        }
    }
    let env_path = temp_guard.as_ref().map(|file| file.path.clone());
    let read_numstat = |ref_name: &str| -> Result<Ran, Failed> {
        let mut args = workspace_config_args();
        args.extend(args_of(&[
            "diff-index",
            "-M",
            "--numstat",
            "-z",
            ref_name,
            "--",
        ]));
        let envs: Vec<(&str, &str)> = match env_path.as_deref() {
            Some(path) => vec![("GIT_INDEX_FILE", path)],
            None => Vec::new(),
        };
        git(
            "GitVcsDriver.readBranchChangeTotals",
            cwd,
            &args,
            &envs,
            None,
            true,
        )
    };
    let mut result = read_numstat(&selected.merge_base)?;
    if result.code() != 0
        && selected.merge_base == "HEAD"
        && is_unborn_head_stderr(&result.stderr())
    {
        let empty = read_empty_tree_hash(cwd)?;
        result = read_numstat(&empty)?;
    }
    if result.code() != 0 {
        return Err(Box::new(GitFailure {
            operation: "GitVcsDriver.readBranchChangeTotals".to_string(),
            command: "git diff --numstat".to_string(),
            cwd: cwd.to_string(),
            argument_count: None,
            exit_code: Some(result.code()),
            stdout_length: None,
            stderr_length: None,
            reason: None,
            detail: "Could not read Changes totals.".to_string(),
        }));
    }
    let mut insertions = 0u64;
    let mut deletions = 0u64;
    for file in parse_review_numstat(&result.stdout()) {
        insertions += file.additions;
        deletions += file.deletions;
    }
    drop(temp_guard);
    Ok(Some(BranchChanges {
        base_ref: selected.base_ref,
        insertions,
        deletions,
    }))
}

fn read_current_branch(cwd: &str) -> Option<String> {
    let args = args_of(&["symbolic-ref", "--quiet", "HEAD"]);
    let result = git(
        "GitVcsDriver.statusDetails.markerBranch",
        cwd,
        &args,
        &[],
        None,
        true,
    )
    .ok()?;
    if result.code() != 0 {
        return None;
    }
    let stdout = result.stdout();
    let trimmed = trim_ascii(&stdout);
    let name = trimmed.strip_prefix("refs/heads/")?;
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

/// Node's `statusDetailsRemote`: how the branch stands against its upstream
/// and the default branch.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemoteStatusDetails {
    pub is_repo: bool,
    pub has_primary_remote: bool,
    pub default_branch: Option<String>,
    pub is_default_branch: bool,
    pub branch: Option<String>,
    pub upstream_ref: Option<String>,
    pub ahead_count: u64,
    pub behind_count: u64,
    pub ahead_of_default_count: u64,
}

/// A fetch is not repeated within this long of one that worked.
const FETCH_INTERVAL: Duration = Duration::from_secs(15);
const FETCH_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// Node's `STATUS_UPSTREAM_REFRESH_TIMEOUT`.
const FETCH_WAIT: Duration = Duration::from_secs(5);
const FETCH_COOLDOWN: Duration = Duration::from_secs(30);
const FETCH_COOLDOWN_MAX: Duration = Duration::from_secs(15 * 60);

/// Per repository and remote: when the next fetch may run, and failures so far.
static FETCHES: LazyLock<Mutex<Fetches>> = LazyLock::new(Mutex::default);

type Fetches = HashMap<(String, String), (Instant, u32)>;

/// Downloads from the branch's remote unless that was just done. A failure is
/// kept quiet, the old refs still answer, and it is not retried at once.
fn refresh_upstream(cwd: &str, head_ref: &str) -> Option<String> {
    let args = args_of(&["for-each-ref", "--format=%(upstream:remotename)", head_ref]);
    let found = git(
        "GitVcsDriver.refreshStatusUpstreamIfStale.upstreamRemote",
        cwd,
        &args,
        &[],
        None,
        true,
    )
    .ok()?;
    if found.code() != 0 {
        return None;
    }
    let remote = found
        .stdout()
        .trim_matches(|c: char| c.is_ascii_whitespace())
        .to_string();
    // Empty means no upstream; `.` means the upstream is a local branch.
    if remote.is_empty() || remote == "." {
        return Some(remote);
    }
    let common = resolve_repository_paths(cwd).ok().flatten()?.git_common_dir;
    let key = (common.clone(), remote.clone());
    {
        let mut fetches = FETCHES.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        if fetches.get(&key).is_some_and(|(until, _)| now < *until) {
            return Some(remote);
        }
        // Held for the whole fetch, so polls of other folders do not repeat it.
        let failures = fetches.get(&key).map_or(0, |(_, failures)| *failures);
        fetches.insert(key.clone(), (now + FETCH_TIMEOUT, failures));
    }
    let fetch_cwd = if win_path::basename(&common) == ".git" {
        win_path::dirname(&common)
    } else {
        common.clone()
    };
    // As Node, a reply waits a short while for the fetch and then answers from
    // the refs already here; the fetch goes on.
    let (done, wait) = mpsc::channel();
    let repository = common.clone();
    std::thread::spawn(move || {
        let at_least_28 = git_at_least(&fetch_cwd, 28);
        let fetched = status_fetch::refresh(&fetch_cwd, &repository, &key.1, at_least_28);
        let mut fetches = FETCHES.lock().unwrap_or_else(PoisonError::into_inner);
        let next = match fetched {
            true => (Instant::now() + FETCH_INTERVAL, 0),
            false => {
                let failures = fetches.get(&key).map_or(0, |(_, failures)| *failures) + 1;
                let wait = FETCH_COOLDOWN
                    .saturating_mul(2u32.saturating_pow(failures.saturating_sub(1).min(10)))
                    .min(FETCH_COOLDOWN_MAX);
                (Instant::now() + wait, failures)
            }
        };
        fetches.insert(key, next);
        let _ = done.send(());
    });
    if wait.recv_timeout(FETCH_WAIT).is_ok() {
        status_fetch::schedule_repack(&common, git_at_least);
    }
    Some(remote)
}

pub fn status_details_remote(
    cwd: &str,
    fetch_upstream: bool,
) -> Result<RemoteStatusDetails, Failed> {
    if matches!(fs::metadata(Path::new(cwd)), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
    {
        return Ok(RemoteStatusDetails::default());
    }
    let args = args_of(&["rev-parse", "--symbolic-full-name", "HEAD"]);
    let head = git(
        "GitVcsDriver.statusDetailsRemote.branch",
        cwd,
        &args,
        &[],
        None,
        true,
    )?;
    let short = |value: &str| {
        let value = value.trim_matches(|c: char| c.is_ascii_whitespace());
        value
            .strip_prefix("refs/heads/")
            .filter(|name| !name.is_empty())
            .map(str::to_string)
    };
    let (branch, head_ref) = if head.code() == 0 {
        let stdout = head.stdout();
        (
            short(&stdout),
            stdout
                .trim_matches(|c: char| c.is_ascii_whitespace())
                .to_string(),
        )
    } else {
        let stderr = head.stderr();
        if non_repository_stderr(&stderr) {
            return Ok(RemoteStatusDetails::default());
        }
        if !is_unborn_head_stderr(&stderr) {
            return Err(Box::new(GitFailure {
                operation: "GitVcsDriver.statusDetailsRemote.branch".to_string(),
                command: "git".to_string(),
                cwd: cwd.to_string(),
                argument_count: Some(args.len()),
                exit_code: Some(head.code()),
                stdout_length: Some(utf16_len(&head.stdout())),
                stderr_length: Some(utf16_len(&stderr)),
                reason: None,
                detail: "Git branch lookup failed.".to_string(),
            }));
        }
        let args = args_of(&["symbolic-ref", "--quiet", "HEAD"]);
        let unborn = git(
            "GitVcsDriver.statusDetailsRemote.unbornBranch",
            cwd,
            &args,
            &[],
            None,
            false,
        )?;
        (short(&unborn.stdout()), String::new())
    };

    let remote_name = fetch_upstream
        .then(|| {
            let known = if head_ref.starts_with("refs/") {
                head_ref.as_str()
            } else {
                ""
            };
            (!known.is_empty())
                .then(|| refresh_upstream(cwd, known))
                .flatten()
        })
        .flatten();
    // The branch read above, so a checkout that moves meanwhile changes nothing.
    let status_branch = branch
        .as_deref()
        .filter(|_| head_ref.starts_with("refs/heads/"));

    let mut upstream_ref = None;
    if remote_name.as_deref() != Some("") {
        let spec = format!("{}@{{upstream}}", status_branch.unwrap_or(""));
        let args = args_of(&[
            "rev-parse",
            "--symbolic-full-name",
            &spec,
            "refs/remotes/origin/HEAD",
        ]);
        let found = git(
            "GitVcsDriver.resolveCurrentUpstream",
            cwd,
            &args,
            &[],
            None,
            true,
        )?;
        let stdout = found.stdout();
        let line = stdout
            .split('\n')
            .next()
            .unwrap_or("")
            .trim_matches(|c: char| c.is_ascii_whitespace());
        let line = line
            .strip_prefix("refs/remotes/")
            .or_else(|| line.strip_prefix("refs/heads/"))
            .unwrap_or(line);
        upstream_ref = (!line.is_empty() && line != spec).then(|| line.to_string());
    }

    let (mut ahead_count, mut behind_count) = (0, 0);
    if upstream_ref.is_some() {
        let range = match status_branch {
            Some(branch) => format!("{head_ref}...{branch}@{{upstream}}"),
            None => "HEAD...@{upstream}".to_string(),
        };
        let args = args_of(&["rev-list", "--left-right", "--count", &range]);
        let found = git(
            "GitVcsDriver.statusDetailsRemote.divergence",
            cwd,
            &args,
            &[],
            None,
            true,
        )?;
        if found.code() == 0 {
            let stdout = found.stdout();
            let mut counts = stdout
                .split_whitespace()
                .map(|count| count.parse::<u64>().unwrap_or(0));
            ahead_count = counts.next().unwrap_or(0);
            behind_count = counts.next().unwrap_or(0);
        }
    } else if let Some(branch) = branch.as_deref() {
        // Pushing without an upstream still needs this count.
        let head = status_branch.map_or("HEAD", |_| head_ref.as_str());
        ahead_count = compute_ahead_count_against_base(cwd, branch, head);
    }

    let has_primary_remote = has_any_remote(cwd)?;
    let default_branch = if has_primary_remote {
        resolve_primary_default_branch_name(cwd, &[])?
    } else {
        None
    };
    let is_default_branch = branch.as_deref().is_some_and(|branch| {
        Some(branch) == default_branch.as_deref()
            || (default_branch.is_none() && (branch == "main" || branch == "master"))
    });
    let ahead_of_default_count = match branch.as_deref() {
        Some(_) if is_default_branch => 0,
        Some(_) if upstream_ref.is_none() => ahead_count,
        Some(branch) => compute_ahead_count_against_base(cwd, branch, "HEAD"),
        None => 0,
    };
    Ok(RemoteStatusDetails {
        is_repo: true,
        has_primary_remote,
        default_branch,
        is_default_branch,
        branch,
        upstream_ref,
        ahead_count,
        behind_count,
        ahead_of_default_count,
    })
}

/// What a branch list shows: the refs and the worktrees. A client reloads its
/// list when this changes. `None` when it cannot be read.
pub fn branch_list_state(cwd: &str) -> Option<String> {
    let args = args_of(&[
        "for-each-ref",
        "--include-root-refs",
        "--format=%(objectname) %(refname)",
        "--exclude=refs/ocean/orchestration-v2/checkpoints/**",
        "HEAD",
        "refs/",
    ]);
    let env = [
        ("GIT_TRACE_BARE", "0"),
        ("GIT_TRACE2_BRIEF", "0"),
        ("GIT_TRACE2_PERF_BRIEF", "0"),
    ];
    let refs = git(
        "GitVcsDriver.readBranchPickerRefs",
        cwd,
        &args,
        &env,
        None,
        true,
    )
    .ok()?;
    // Without refs there is no list to keep.
    if refs.code() != 0 || refs.stdout().is_empty() {
        return None;
    }
    let common = resolve_repository_paths(cwd).ok().flatten()?.git_common_dir;
    let folder = if win_path::basename(&common) == ".git" {
        win_path::dirname(&common)
    } else {
        common.clone()
    };
    let args = args_of(&[
        "--git-dir",
        &common,
        "worktree",
        "list",
        "--porcelain",
        "-z",
    ]);
    let worktrees = git(
        "GitVcsDriver.readWorktreeBranchPaths",
        &folder,
        &args,
        &[],
        None,
        true,
    )
    .ok()?;
    (worktrees.code() == 0).then(|| format!("{}\0{}", refs.stdout(), worktrees.stdout()))
}

/// The code host of the branch's remote, as `GitManager` reads it for local
/// status. `None` when no remote names a host. Hosts other than GitHub are
/// named only by their address.
pub fn hosting_provider(cwd: &str, branch: Option<&str>) -> Option<Value> {
    let (_, url) = branch_remote(cwd, branch)?;
    let (host, hostname) = remote_host(&url)?;
    let github = is_github(&hostname);
    Some(if github {
        let name = if hostname == "github.com" {
            "GitHub"
        } else {
            "GitHub Self-Hosted"
        };
        json!({"kind": "github", "name": name, "baseUrl": format!("https://{host}")})
    } else {
        json!({"kind": "unknown", "name": host, "baseUrl": format!("https://{host}")})
    })
}

pub(crate) fn hosting_is_github(cwd: &str) -> bool {
    hosting_provider(cwd, None).is_some_and(|provider| provider["kind"] == "github")
}

fn is_github(hostname: &str) -> bool {
    hostname == "github.com"
        || hostname.ends_with(".ghe.com")
        || hostname.split('.').any(|label| label == "github")
}

/// `host/owner/name` of the branch's GitHub repository, as `gh --repo` takes it.
pub fn github_repository(cwd: &str, branch: Option<&str>) -> Option<(String, String)> {
    // With neither the branch's remote nor `origin`, the lookup still asks
    // through the other remotes, as Node's provider choice does.
    let (remote, url) = branch_remote(cwd, branch).or_else(|| other_github_remote(cwd))?;
    let (_, hostname) = remote_host(&url)?;
    if !is_github(&hostname) {
        return None;
    }
    let path = match url.trim().split_once("://") {
        Some((_, rest)) => rest.split_once('/')?.1,
        None => url.trim().split_once(':')?.1,
    };
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let (owner, name) = path.split_once('/')?;
    (!owner.is_empty() && !name.is_empty() && !name.contains('/'))
        .then(|| (remote, format!("{hostname}/{owner}/{name}")))
}

/// The first remote by name that is on GitHub.
fn other_github_remote(cwd: &str) -> Option<(String, String)> {
    let args = args_of(&["config", "--get-regexp", "^remote\\..*\\.url$"]);
    let found = git("GitManager.readHostingConfig", cwd, &args, &[], None, true).ok()?;
    let listed = found.stdout();
    let mut remotes: Vec<(&str, &str)> = listed
        .lines()
        .filter_map(|line| {
            let (key, url) = line.split_once(' ')?;
            let name = key.strip_prefix("remote.")?.strip_suffix(".url")?;
            Some((name, url.trim()))
        })
        .collect();
    remotes.sort_by_key(|(name, _)| *name);
    remotes
        .into_iter()
        .find(|(_, url)| remote_host(url).is_some_and(|(_, host)| is_github(&host)))
        .map(|(name, url)| (name.to_string(), url.to_string()))
}

/// The branch's remote, or `origin`, with its first URL.
fn branch_remote(cwd: &str, branch: Option<&str>) -> Option<(String, String)> {
    let args = args_of(&[
        "config",
        "-z",
        "--get-regexp",
        "^(branch\\..*\\.remote|remote\\..*\\.url)$",
    ]);
    let found = git("GitManager.readHostingConfig", cwd, &args, &[], None, true).ok()?;
    if found.code() > 1 {
        return None;
    }
    let stdout = found.stdout();
    let entries: Vec<(&str, &str)> = stdout
        .split('\0')
        .filter_map(|entry| entry.split_once('\n'))
        .collect();
    let remote = branch
        .and_then(|branch| {
            let key = format!("branch.{branch}.remote");
            entries
                .iter()
                .rev()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| value.trim_matches(|c: char| c.is_ascii_whitespace()))
        })
        .filter(|name| !name.is_empty())
        .unwrap_or("origin");
    let url = |name: &str| {
        let key = format!("remote.{name}.url");
        let urls: Vec<&str> = entries
            .iter()
            .filter(|(entry, _)| *entry == key)
            .map(|(_, value)| *value)
            .collect();
        // Since Git 2.46 an empty value drops the ones before it.
        let start = urls
            .iter()
            .rposition(|url| url.is_empty())
            .map_or(0, |at| at + 1);
        urls.get(start)
            .and_then(|url| url.split('\n').next())
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .map(str::to_string)
    };
    url(remote)
        .map(|found| (remote.to_string(), found))
        .or_else(|| url("origin").map(|found| ("origin".to_string(), found)))
}

/// `parseGitRemoteHost`: the host with its port, and the name alone. `None`
/// for a remote that names no host, such as a local path.
fn remote_host(url: &str) -> Option<(String, String)> {
    let url = url.trim();
    let host = if let Some((scheme, rest)) = url.split_once("://") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        let host = authority
            .rsplit_once('@')
            .map_or(authority, |(_, host)| host);
        let scheme = scheme.to_ascii_lowercase();
        let default_port = match scheme.as_str() {
            "https" => ":443",
            "http" => ":80",
            _ => "",
        };
        if scheme == "file" {
            return None;
        }
        if scheme == "ssh" {
            host.rsplit_once(':')
                .filter(|(_, port)| port.bytes().all(|b| b.is_ascii_digit()))
                .map_or(host, |(name, _)| name)
        } else {
            host.strip_suffix(default_port).unwrap_or(host)
        }
    } else {
        let (user_host, _) = url.split_once(':')?;
        // A slash first makes it a path; a single letter is a Windows drive.
        if user_host.contains(['/', '\\', '[', ']']) || user_host.starts_with('-') {
            return None;
        }
        match user_host.rsplit_once('@') {
            Some((user, host)) if !user.is_empty() => host,
            Some(_) => return None,
            None if user_host.len() > 1 && !user_host.contains(char::is_whitespace) => user_host,
            None => return None,
        }
    };
    if host.trim().is_empty() {
        return None;
    }
    let host = host.to_lowercase();
    let hostname = host
        .rsplit_once(':')
        .filter(|(_, port)| port.bytes().all(|b| b.is_ascii_digit()))
        .map_or(host.as_str(), |(name, _)| name)
        .to_string();
    Some((host, hostname))
}

pub fn status_details_local(
    cwd: &str,
    options: &LocalStatusOptions,
) -> Result<GitStatusDetails, Failed> {
    let include_divergence = options.include_divergence != Some(false);
    let pin_head = options.include_branch_changes;
    let include_numstat = pin_head || options.include_numstat != Some(false);

    // Only a missing folder is "not a repository"; a file in its place is Git's
    // own failure to start, as in Node.
    if matches!(fs::metadata(Path::new(cwd)), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
    {
        return Ok(non_repository_status());
    }

    let config_lookup = read_status_config_lookup(cwd);
    let untracked_hidden = untracked_files_hidden_by_config(&config_lookup.values);

    let mut paths_args = args_of(&[
        "rev-parse",
        "--path-format=absolute",
        "--git-path",
        "index",
        "--git-common-dir",
        "--show-toplevel",
        "--absolute-git-dir",
    ]);
    if pin_head {
        paths_args.extend(args_of(&["--verify", "--quiet", "HEAD"]));
    }
    let paths = git(
        "GitVcsDriver.statusDetails.indexPath",
        cwd,
        &paths_args,
        &[],
        None,
        true,
    )?;
    if paths.code() != 0 && non_repository_stderr(&paths.stderr()) {
        return Ok(non_repository_status());
    }
    let paths_stdout = paths.stdout();
    let mut fields: Vec<String> = strip_one_lf(&paths_stdout)
        .split('\n')
        .map(ToOwned::to_owned)
        .collect();
    let pinned_head: Option<String> =
        if pin_head && paths.code() == 0 && fields.last().is_some_and(|last| is_oid(last)) {
            fields.pop()
        } else {
            None
        };
    let combined = if (paths.code() == 0 || (pin_head && paths.code() == 1))
        && fields.len() == 4
        && fields.iter().all(|field| win_path::is_absolute(field))
    {
        Some((
            fields[0].clone(),
            fields[1].clone(),
            fields[2].clone(),
            fields[3].clone(),
        ))
    } else {
        None
    };
    let (index_field, common_dir, root, git_dir_field) = match combined {
        Some((index, common_dir, root, git_dir)) => {
            (Some(index), Some(common_dir), Some(root), Some(git_dir))
        }
        None => (None, None, None, None),
    };
    let index_result = if index_field.is_none() {
        let index_args = args_of(&["rev-parse", "--git-path", "index"]);
        Some(git(
            "GitVcsDriver.statusDetails.indexPath",
            cwd,
            &index_args,
            &[],
            None,
            true,
        )?)
    } else {
        None
    };
    let index_path: Option<String> = match &index_field {
        Some(index) => Some(index.clone()),
        None => match &index_result {
            Some(result) if result.code() == 0 => Some(strip_one_lf(&result.stdout()).to_string()),
            _ => None,
        },
    };
    if let Some(index_path_value) = &index_path
        && !index_path_value.is_empty()
    {
        let lock_path = format!("{}.lock", win_path::resolve(cwd, index_path_value));
        if Path::new(&lock_path).exists() {
            return Err(Box::new(GitFailure {
                operation: "GitVcsDriver.statusDetails.indexPath".to_string(),
                command: "git".to_string(),
                cwd: cwd.to_string(),
                argument_count: None,
                exit_code: None,
                stdout_length: None,
                stderr_length: None,
                reason: None,
                detail: "Git index is locked. Status will resume when the index lock is removed."
                    .to_string(),
            }));
        }
    }

    let status_config = read_status_config_args(
        cwd,
        &config_lookup,
        include_divergence,
        index_field.as_deref(),
        root.as_deref(),
    );
    let repository_paths: Option<RepositoryPaths> = match (
        common_dir.as_ref().filter(|value| !value.is_empty()),
        root.as_ref().filter(|value| !value.is_empty()),
    ) {
        (Some(common), Some(root_value)) => Some(RepositoryPaths {
            git_common_dir: win_path::real_path(common)
                .unwrap_or_else(|| win_path::normalize(common)),
            git_dir: git_dir_field
                .as_ref()
                .map(|value| win_path::normalize(value)),
            worktree_root: Some(win_path::normalize(root_value)),
        }),
        _ => resolve_repository_paths(cwd).unwrap_or(None),
    };

    // Held until the status, its totals and the branch totals are read.
    let _private_lfs = repository_paths
        .as_ref()
        .and_then(|paths| PrivateLfs::create(&paths.git_common_dir));

    let mut status_args = status_config.clone();
    status_args.extend(args_of(&["status", "--porcelain=2", "--branch", "-z"]));
    if untracked_hidden {
        status_args.push("--untracked-files=normal".to_string());
    }
    if !include_divergence {
        status_args.push("--no-ahead-behind".to_string());
    }
    let status_result = git(
        "GitVcsDriver.statusDetails.status",
        cwd,
        &status_args,
        &[],
        None,
        true,
    )?;
    let numstat_result = if include_numstat {
        let ref_name = pinned_head.clone().unwrap_or_else(|| "HEAD".to_string());
        read_working_tree(cwd, &ref_name, None, Some(&status_config))
    } else {
        Ok(Vec::new())
    };

    if status_result.code() != 0 {
        if non_repository_stderr(&status_result.stderr()) {
            return Ok(non_repository_status());
        }
        let stdout = status_result.stdout();
        let stderr = status_result.stderr();
        return Err(Box::new(GitFailure {
            operation: "GitVcsDriver.statusDetails.status".to_string(),
            command: "git".to_string(),
            cwd: cwd.to_string(),
            argument_count: Some(status_args.len()),
            exit_code: Some(status_result.code()),
            stdout_length: Some(utf16_len(&stdout)),
            stderr_length: Some(utf16_len(&stderr)),
            reason: None,
            detail: "Git status failed.".to_string(),
        }));
    }

    let status_cache_key = repository_paths
        .as_ref()
        .map(|paths| paths.git_common_dir.clone());
    let has_primary_remote = match &status_cache_key {
        Some(key) => primary_remote_exists(key).unwrap_or(false),
        None => list_remote_names(cwd, &[])
            .map(|names| !names.is_empty())
            .unwrap_or(false),
    };
    let default_branch = if has_primary_remote {
        let result = match &status_cache_key {
            Some(key) => {
                let fetch_cwd = if win_path::basename(key) == ".git" {
                    win_path::dirname(key)
                } else {
                    key.clone()
                };
                resolve_primary_default_branch_name(&fetch_cwd, &args_of(&["--git-dir", key]))
            }
            None => resolve_primary_default_branch_name(cwd, &[]),
        };
        result.unwrap_or(None)
    } else {
        None
    };

    let status_stdout = status_result.stdout();
    let records: Vec<&str> = status_stdout.split('\0').collect();
    let mut ref_name: Option<String> = None;
    let mut upstream_ref: Option<String> = None;
    let mut upstream_ref_exists = false;
    let mut is_unborn_head = false;
    let mut head_oid: Option<String> = None;
    let mut ahead_count = 0u64;
    let mut behind_count = 0u64;
    let mut has_working_tree_changes = false;
    let mut changed_files: Vec<String> = Vec::new();
    let mut changed_set: HashSet<String> = HashSet::new();
    let mut untracked_roots: Vec<String> = Vec::new();
    let mut index = 0usize;
    while index < records.len() {
        let line = records[index];
        if line == "# branch.oid (initial)" {
            is_unborn_head = true;
            index += 1;
            continue;
        }
        if let Some(rest) = line.strip_prefix("# branch.oid ") {
            head_oid = Some(js_trim(rest).to_string());
            index += 1;
            continue;
        }
        if let Some(rest) = line.strip_prefix("# branch.head ") {
            let value = trim_ascii(rest);
            if value == "(detached)" || value == "(unknown)" {
                let branch = read_current_branch(cwd);
                ref_name = if branch.as_deref() == Some(value) {
                    Some(value.to_string())
                } else {
                    None
                };
            } else {
                ref_name = Some(value.to_string());
            }
            index += 1;
            continue;
        }
        if let Some(rest) = line.strip_prefix("# branch.upstream ") {
            let value = trim_ascii(rest);
            upstream_ref = if value.is_empty() {
                None
            } else {
                Some(value.to_string())
            };
            index += 1;
            continue;
        }
        if let Some(rest) = line.strip_prefix("# branch.ab ") {
            upstream_ref_exists = true;
            if include_divergence {
                let (ahead, behind) = parse_branch_ab(js_trim(rest));
                ahead_count = ahead;
                behind_count = behind;
            }
            index += 1;
            continue;
        }
        if !line.is_empty() && !line.starts_with('#') {
            has_working_tree_changes = true;
            if let Some(path_value) = parse_porcelain_path(line) {
                if changed_set.insert(path_value.clone()) {
                    changed_files.push(path_value.clone());
                }
                if line.starts_with("? ") {
                    untracked_roots.push(path_value);
                }
            }
            if line.starts_with("2 ") {
                index += 1;
                if let Some(original) = records.get(index)
                    && !original.is_empty()
                    && changed_set.insert((*original).to_string())
                {
                    changed_files.push((*original).to_string());
                }
            }
            index += 1;
            continue;
        }
        index += 1;
    }
    if !upstream_ref_exists && !is_unborn_head {
        upstream_ref = None;
    }

    let numstat_entries = if pinned_head.is_some() && pinned_head != head_oid {
        read_working_tree(cwd, "HEAD", None, None)?
    } else {
        numstat_result?
    };
    let mut file_map: Vec<(String, u64, u64)> = Vec::new();
    let mut file_indices: HashMap<String, usize> = HashMap::new();
    for entry in numstat_entries {
        if let Some(&existing) = file_indices.get(&entry.path) {
            file_map[existing].1 += entry.additions;
            file_map[existing].2 += entry.deletions;
        } else {
            file_indices.insert(entry.path.clone(), file_map.len());
            file_map.push((entry.path, entry.additions, entry.deletions));
        }
    }
    let mut insertions = 0u64;
    let mut deletions = 0u64;
    let mut files: Vec<StatusFileStat> = Vec::new();
    for (path, additions, removals) in file_map {
        insertions += additions;
        deletions += removals;
        files.push(StatusFileStat {
            path,
            insertions: additions,
            deletions: removals,
        });
    }

    let is_default_branch = match &ref_name {
        None => false,
        Some(name) => match &default_branch {
            Some(base) => name == base,
            None => name == "main" || name == "master",
        },
    };
    let needs_fallback_ahead = include_divergence && upstream_ref.is_none() && ref_name.is_some();
    let needs_ahead_of_default = include_divergence && ref_name.is_some() && !is_default_branch;
    let base_ahead_count = if ref_name.is_some() && (needs_fallback_ahead || needs_ahead_of_default)
    {
        compute_ahead_count_against_base(cwd, ref_name.as_deref().unwrap_or(""), "HEAD")
    } else {
        0
    };
    let working_tree_totals = if repository_paths
        .as_ref()
        .and_then(|paths| paths.worktree_root.as_deref())
        == Some(cwd)
        && pinned_head.is_some()
        && pinned_head == head_oid
    {
        Some((insertions, deletions))
    } else {
        None
    };
    let branch_changes = if options.include_branch_changes {
        let totals_cwd = repository_paths
            .as_ref()
            .and_then(|paths| paths.worktree_root.clone())
            .unwrap_or_else(|| cwd.to_string());
        read_branch_change_totals(
            &totals_cwd,
            ref_name.as_deref(),
            &untracked_roots,
            head_oid.as_deref(),
            working_tree_totals,
            index_field.as_deref().filter(|value| !value.is_empty()),
        )
        .ok()
        .flatten()
    } else {
        None
    };

    for file_path in changed_files {
        if file_indices.contains_key(&file_path) {
            continue;
        }
        files.push(StatusFileStat {
            path: file_path,
            insertions: 0,
            deletions: 0,
        });
    }
    files.sort_by(|left, right| compare_names(&left.path, &right.path));

    let has_upstream = upstream_ref.is_some();
    let head_sha = head_oid.filter(|value| !value.is_empty());
    let root_path = repository_paths
        .and_then(|paths| paths.worktree_root)
        .filter(|value| !value.is_empty());
    Ok(GitStatusDetails {
        is_repo: true,
        has_origin_remote: has_primary_remote,
        is_default_branch,
        branch: ref_name,
        head_sha,
        upstream_ref,
        has_working_tree_changes,
        working_tree: WorkingTreeStatus {
            root_path,
            files,
            insertions,
            deletions,
        },
        branch_changes,
        has_upstream,
        ahead_count: if needs_fallback_ahead {
            base_ahead_count
        } else {
            ahead_count
        },
        behind_count: if needs_fallback_ahead {
            0
        } else {
            behind_count
        },
        ahead_of_default_count: if needs_ahead_of_default {
            base_ahead_count
        } else {
            0
        },
    })
}

#[cfg(test)]
mod host_tests {
    use super::remote_host;

    #[test]
    fn remotes_name_hosts_as_node_reads_them() {
        let host = |url| remote_host(url).map(|(host, _)| host);
        assert_eq!(
            host("git@github.com:owner/repo.git").as_deref(),
            Some("github.com")
        );
        assert_eq!(
            host("ssh://git@GitHub.com:22/owner/repo").as_deref(),
            Some("github.com")
        );
        assert_eq!(
            host("https://github.example.com:8443/o/r.git").as_deref(),
            Some("github.example.com:8443")
        );
        assert_eq!(host("work:owner/repo").as_deref(), Some("work"));
        assert_eq!(host(r"C:\repos\bare.git"), None);
        assert_eq!(host("F:/repos/bare.git"), None);
        assert_eq!(host("../bare.git"), None);
    }
}
