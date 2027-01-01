//! The Git side of a turn's checkpoints (`CheckpointService`): the snapshot
//! taken before a turn, the one after it, and the files between them. Nothing
//! here removes a snapshot.

use std::{path::Path, time::Duration};

use ocean_git::{
    CaptureOptions, CaptureOutcome, capture_checkpoint, populated_submodules,
    resolve_checkpoint_commit, run_process_git,
};
use ocean_orchestrator::join_id;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::workspace_folders::{self, ThreadFolder};

const REFS: &str = "refs/ocean/orchestration-v2/checkpoints";
const MAX_FILE_SUMMARIES_BYTES: usize = 8 * 1024 * 1024;

/// Extensions Git may read as text although their lines mean nothing.
const BINARY_EXTENSIONS: &[&str] = &[
    "pdf", "png", "jpg", "jpeg", "gif", "webp", "bmp", "ico", "avif", "heic", "heif", "tif",
    "tiff", "mp4", "webm", "mov", "mkv", "avi", "m4v", "mp3", "wav", "ogg", "flac", "m4a", "aac",
    "opus", "ttf", "otf", "woff", "woff2", "zip", "tar", "gz", "tgz", "bz2", "xz", "7z", "rar",
    "sqlite", "sqlite3", "docx", "xlsx", "pptx", "odt", "ods", "odp", "epub",
];

/// Base prefix for all refs belonging to `scope_id`: `ordinal/*`,
/// `pre-rewind-*`, and `discarded-*`.
pub fn scope_ref_base(scope_id: &str) -> String {
    let digest = Sha256::digest(scope_id.as_bytes());
    let hex: String = digest.iter().take(16).map(|b| format!("{b:02x}")).collect();
    let key = base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, hex);
    format!("{REFS}/{key}/")
}

/// `checkpointRefForScopeOrdinal`.
pub fn checkpoint_ref(scope_id: &str, ordinal: i64) -> String {
    format!("{}ordinal/{ordinal}", scope_ref_base(scope_id))
}

fn is_ordinal(text: &str) -> bool {
    !text.is_empty()
        && text.bytes().all(|b| b.is_ascii_digit())
        && (text == "0" || !text.starts_with('0'))
}

fn is_positive_ordinal(text: &str) -> bool {
    is_ordinal(text) && text != "0"
}

fn is_lower_hex(text: &str, min: usize, max: usize) -> bool {
    (min..=max).contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Whether `name` is a snapshot ref owned by `scope_base` (`scope_ref_base`),
/// including `ordinal/*`, `pre-rewind-*`, and `discarded-*`.
#[allow(dead_code)]
pub fn is_scope_snapshot_ref(name: &str, scope_base: &str) -> bool {
    let Some(rest) = name.strip_prefix(scope_base) else {
        return false;
    };
    if let Some(ordinal) = rest.strip_prefix("ordinal/") {
        return is_ordinal(ordinal)
            || ordinal
                .strip_suffix("-start")
                .is_some_and(is_positive_ordinal);
    }
    if let Some(tail) = rest.strip_prefix("pre-rewind-") {
        let Some((digest, seq)) = tail.split_once('-') else {
            return false;
        };
        return is_lower_hex(digest, 16, 16) && is_positive_ordinal(seq);
    }
    if let Some(tail) = rest.strip_prefix("discarded-") {
        let mut parts = tail.split('-');
        let (Some(digest), Some(ordinal), Some(commit), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return false;
        };
        return is_lower_hex(digest, 16, 16) && is_ordinal(ordinal) && is_lower_hex(commit, 1, 12);
    }
    false
}

pub fn checkpoint_id(scope_id: &str, ordinal: i64) -> String {
    join_id(
        "checkpoint",
        &["scope", scope_id, "name", &ordinal.to_string()],
    )
}

pub fn repository_scope_id(thread_id: &str, repository_path: &str) -> String {
    let name = format!("repository:{repository_path}");
    join_id("checkpoint-scope", &["thread", thread_id, "name", &name])
}

/// Builds a repository checkpoint scope under `root_scope`, matching
/// `CheckpointService.repositoryScopes`.
pub(crate) fn make_repository_scope(root_scope: &Value, folder: &ThreadFolder) -> Value {
    let thread_id = root_scope["threadId"].as_str().unwrap_or_default();
    let repository_path = folder.repository_path.as_deref().unwrap_or(&folder.path);
    json!({
        "id": repository_scope_id(thread_id, repository_path),
        "threadId": thread_id,
        "runId": root_scope["runId"],
        "nodeId": root_scope["nodeId"],
        "parentScopeId": root_scope["id"],
        "providerThreadId": root_scope["providerThreadId"],
        "kind": "manual",
        "ordinalWithinParent": 1,
        "advancesAppRunCount": false,
        "cwd": folder.path,
        "label": folder.name,
        "repositoryPath": repository_path,
        "createdAt": root_scope["createdAt"],
    })
}

/// Per scope `(id, cwd)`, the other scopes' folders inside its own: relative,
/// `/`-separated, excluding declared submodules.
pub fn nested_scope_paths(scopes: &[(&str, &str)]) -> Vec<(String, Vec<String>)> {
    let resolved: Vec<(&str, String)> = scopes
        .iter()
        .map(|(id, cwd)| {
            let real = crate::path_safety::canonicalize_strip_verbatim(Path::new(cwd))
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_else(|_| ocean_git::worktrees::resolve_path(cwd, ""));
            (*id, real)
        })
        .collect();
    let mut nested = Vec::new();
    for (id, outer) in &resolved {
        let outer_path = Path::new(outer);
        let inside: Vec<String> = resolved
            .iter()
            .filter_map(|(_, inner)| {
                let inner_path = Path::new(inner);
                if !workspace_folders::within(inner_path, outer_path) {
                    return None;
                }
                // By count: the two may spell a folder's case differently.
                let relative: std::path::PathBuf = inner_path
                    .components()
                    .skip(outer_path.components().count())
                    .collect();
                let relative = relative.to_string_lossy().replace('\\', "/");
                (!relative.is_empty()).then_some(relative)
            })
            .collect();
        if inside.is_empty() {
            continue;
        }
        let modules =
            std::fs::read_to_string(Path::new(outer).join(".gitmodules")).unwrap_or_default();
        let submodules = workspace_folders::gitmodules_paths(&modules);
        let mut excluded: Vec<String> = Vec::new();
        for relative in &inside {
            let under = inside
                .iter()
                .chain(&submodules)
                .any(|other| relative.starts_with(&format!("{other}/")));
            if !submodules.contains(relative) && !under && !excluded.contains(relative) {
                excluded.push(relative.clone());
            }
        }
        if !excluded.is_empty() {
            nested.push(((*id).to_string(), excluded));
        }
    }
    nested
}

/// Whether the folder can hold snapshots: `repository`, `missing` or `error`.
fn probe(cwd: &Path) -> &'static str {
    match run_process_git(
        cwd,
        &["rev-parse", "--is-inside-work-tree"],
        None,
        64 * 1024,
        Duration::from_secs(30),
    ) {
        Ok(output) if output.code == 0 => "repository",
        Ok(_) => "missing",
        Err(_) => "error",
    }
}

fn capture(cwd: &Path, name: &str, exclude_paths: &[String]) -> Result<bool, String> {
    let options = CaptureOptions {
        exclude_paths: exclude_paths.to_vec(),
        ..CaptureOptions::default()
    };
    let outcome = capture_checkpoint(cwd, name, &options).map_err(|error| error.to_string())?;
    Ok(matches!(outcome, CaptureOutcome::Captured { .. }))
}

fn exists(cwd: &Path, name: &str) -> Result<bool, String> {
    Ok(resolve_checkpoint_commit(cwd, name)
        .map_err(|error| error.to_string())?
        .is_some())
}

/// The snapshot of the folder as the turn finds it. A source is the earlier
/// ordinal that already holds the same state.
pub fn baseline(
    cwd: &Path,
    scope_id: &str,
    ordinal: i64,
    source_ordinal: Option<i64>,
) -> Result<(), String> {
    baseline_with_excludes(cwd, scope_id, ordinal, source_ordinal, &[])
}

pub fn baseline_with_excludes(
    cwd: &Path,
    scope_id: &str,
    ordinal: i64,
    source_ordinal: Option<i64>,
    exclude_paths: &[String],
) -> Result<(), String> {
    let _folder_guard = crate::worktree_lease::lock_cwd(cwd);
    if probe(cwd) != "repository" {
        return Ok(());
    }
    let name = checkpoint_ref(scope_id, ordinal);
    if exists(cwd, &name)? {
        return Ok(());
    }
    // A submodule keeps the ref too, so a copy of this one alone would not do.
    if let Some(source) = source_ordinal
        && populated_submodules(cwd).is_empty()
    {
        let source = checkpoint_ref(scope_id, source);
        if let Some(commit) =
            resolve_checkpoint_commit(cwd, &source).map_err(|error| error.to_string())?
        {
            git(cwd, &["update-ref", &name, &commit, ""])?;
            return Ok(());
        }
    }
    capture(cwd, &name, exclude_paths).map(drop)
}

fn git(cwd: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let output = run_process_git(
        cwd,
        args,
        None,
        MAX_FILE_SUMMARIES_BYTES,
        Duration::from_secs(30),
    )
    .map_err(|error| error.to_string())?;
    if output.code == 0 {
        Ok(output.stdout)
    } else {
        Err(output.stderr_lossy().trim().to_string())
    }
}

fn binary_name(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            BINARY_EXTENSIONS.contains(&extension.to_ascii_lowercase().as_str())
        })
}

/// `parseTurnDiffFilesFromNumstat`, as the checkpoint stores it.
fn files_between(
    cwd: &Path,
    from: &str,
    to: &str,
    exclude_paths: &[String],
) -> Result<Vec<Value>, String> {
    let from = format!("{from}^{{commit}}");
    let to = format!("{to}^{{commit}}");
    let mut args = vec![
        "-c".to_string(),
        "diff.relative=false".to_string(),
        "-c".to_string(),
        "diff.suppressBlankEmpty=false".to_string(),
        "diff".to_string(),
        "--numstat".to_string(),
        "-z".to_string(),
        "--no-color".to_string(),
        "--no-ext-diff".to_string(),
        "--no-textconv".to_string(),
        "--submodule=short".to_string(),
        "--src-prefix=a/".to_string(),
        "--dst-prefix=b/".to_string(),
        from,
        to,
    ];
    if !exclude_paths.is_empty() {
        args.push("--".to_string());
        args.push(".".to_string());
        for path in exclude_paths {
            args.push(format!(":(exclude,literal){path}"));
        }
    }
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let output = git(cwd, &arg_refs)?;
    if output.len() > MAX_FILE_SUMMARIES_BYTES {
        return Err("the file summary is too large".to_string());
    }
    let text = String::from_utf8_lossy(&output);
    let records: Vec<&str> = text.split('\0').collect();
    let mut files: Vec<(String, u64, u64)> = Vec::new();
    let mut index = 0;
    while index < records.len() {
        let mut parts = records[index].splitn(3, '\t');
        let (Some(added), Some(removed), Some(mut path)) =
            (parts.next(), parts.next(), parts.next())
        else {
            index += 1;
            continue;
        };
        // A rename puts both names in the records that follow.
        if path.is_empty() {
            path = records.get(index + 2).copied().unwrap_or_default();
            index += 2;
        }
        index += 1;
        if path.is_empty() {
            continue;
        }
        let binary = added == "-" || binary_name(path);
        let count = |value: &str| {
            if binary {
                0
            } else {
                value.parse().unwrap_or(0)
            }
        };
        files.push((path.to_string(), count(added), count(removed)));
    }
    files.sort_by_key(|(path, _, _)| (path.to_lowercase(), path.clone()));
    Ok(files
        .into_iter()
        .map(|(path, additions, deletions)| {
            json!({
                "path": path,
                "kind": "modified",
                "additions": additions,
                "deletions": deletions,
            })
        })
        .collect())
}

/// One checkpoint of a scope, before it is stored.
pub struct Snapshot<'a> {
    pub scope: &'a Value,
    pub node_id: &'a str,
    pub captured_at: &'a str,
    /// A side chat shares its parent's folder, so it keeps no snapshots.
    pub force_missing: bool,
}

impl Snapshot<'_> {
    fn scope_id(&self) -> &str {
        self.scope["id"].as_str().unwrap_or_default()
    }

    fn cwd(&self) -> &Path {
        Path::new(self.scope["cwd"].as_str().unwrap_or_default())
    }

    fn repository(&self) -> &'static str {
        if self.force_missing {
            "missing"
        } else {
            probe(self.cwd())
        }
    }

    fn record(
        &self,
        ordinal: i64,
        run: Option<(&str, i64)>,
        parent: Option<String>,
        status: &str,
        files: Vec<Value>,
    ) -> Value {
        let app_run_ordinal = if self.scope["repositoryPath"].is_string() {
            None
        } else {
            run.map(|(_, ordinal)| ordinal)
        };
        json!({
            "id": checkpoint_id(self.scope_id(), ordinal),
            "threadId": self.scope["threadId"],
            "scopeId": self.scope_id(),
            "runId": run.map(|(run_id, _)| run_id),
            "nodeId": self.node_id,
            "parentCheckpointId": parent,
            "ordinalWithinScope": ordinal,
            "appRunOrdinal": app_run_ordinal,
            "ref": checkpoint_ref(self.scope_id(), ordinal),
            "status": status,
            "files": files,
            "capturedAt": self.captured_at,
        })
    }

    /// The record of a snapshot taken before a turn.
    pub fn materialize(&self, ordinal: i64) -> Value {
        let status = match self.repository() {
            "repository" => match exists(self.cwd(), &checkpoint_ref(self.scope_id(), ordinal)) {
                Ok(true) => "ready",
                Ok(false) => "missing",
                Err(_) => "error",
            },
            other => other,
        };
        self.record(ordinal, None, None, status, Vec::new())
    }

    /// Takes the snapshot after run `run_id` and lists what it changed.
    pub fn after_run(&self, run_id: &str, ordinal: i64) -> Value {
        self.after_run_with_excludes(run_id, ordinal, &[])
    }

    pub fn after_run_with_excludes(
        &self,
        run_id: &str,
        ordinal: i64,
        exclude_paths: &[String],
    ) -> Value {
        let _folder_guard = crate::worktree_lease::lock_cwd(self.cwd());
        let parent = (ordinal > 0).then(|| checkpoint_id(self.scope_id(), ordinal - 1));
        let run = Some((run_id, ordinal));
        let found = self.repository();
        if found != "repository" {
            return self.record(ordinal, run, parent, found, Vec::new());
        }
        let name = checkpoint_ref(self.scope_id(), ordinal);
        if !capture(self.cwd(), &name, exclude_paths).unwrap_or(false) {
            return self.record(ordinal, run, parent, "error", Vec::new());
        }
        let previous = checkpoint_ref(self.scope_id(), (ordinal - 1).max(0));
        let files = if exists(self.cwd(), &previous).unwrap_or(false) {
            files_between(self.cwd(), &previous, &name, exclude_paths).unwrap_or_default()
        } else {
            Vec::new()
        };
        self.record(ordinal, run, parent, "ready", files)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_snapshot_ref_matches_ordinal_pre_rewind_and_discarded_only() {
        let base = scope_ref_base("scope-a");
        let other = scope_ref_base("scope-b");
        assert!(is_scope_snapshot_ref(&format!("{base}ordinal/0"), &base));
        assert!(is_scope_snapshot_ref(&format!("{base}ordinal/12"), &base));
        assert!(is_scope_snapshot_ref(
            &format!("{base}ordinal/1-start"),
            &base
        ));
        assert!(is_scope_snapshot_ref(
            &format!("{base}pre-rewind-0123456789abcdef-1"),
            &base
        ));
        assert!(is_scope_snapshot_ref(
            &format!("{base}pre-rewind-0123456789abcdef-25"),
            &base
        ));
        assert!(is_scope_snapshot_ref(
            &format!("{base}discarded-0123456789abcdef-3-deadbeef0123"),
            &base
        ));

        // Reject foreign scopes, malformed suffixes, leading zeros, and arbitrary refs.
        assert!(!is_scope_snapshot_ref(&format!("{other}ordinal/0"), &base));
        assert!(!is_scope_snapshot_ref(
            &format!("{base}ordinal/0-start"),
            &base
        ));
        assert!(!is_scope_snapshot_ref(&format!("{base}ordinal/01"), &base));
        assert!(!is_scope_snapshot_ref(
            &format!("{base}pre-rewind-0123456789abcdef-0"),
            &base
        ));
        assert!(!is_scope_snapshot_ref(
            &format!("{base}pre-rewind-0123456789ABCDEF-1"),
            &base
        ));
        assert!(!is_scope_snapshot_ref(
            &format!("{base}discarded-short-1-deadbeef"),
            &base
        ));
        assert!(!is_scope_snapshot_ref(&format!("{base}keep-me"), &base));
        assert!(!is_scope_snapshot_ref("refs/heads/main", &base));
    }

    #[cfg(windows)]
    #[test]
    fn nested_scope_paths_handles_windows_case_mismatch_on_fallback() {
        let scopes = [
            ("outer", r"c:\Ocean-Nonexistent-M3"),
            ("inner", r"C:\ocean-nonexistent-m3\Sub"),
        ];
        let nested = nested_scope_paths(&scopes);
        assert_eq!(nested, vec![("outer".to_string(), vec!["Sub".to_string()])]);
    }
}
