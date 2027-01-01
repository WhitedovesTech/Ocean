//! `projects.writeFile`, `projects.listEntries` (one folder) and
//! `projects.listIgnoredFiles`: Node's `WorkspaceFileSystem`, `WorkspaceEntries`
//! and `KnownWorkspaces`. Nothing is written outside a known workspace, links
//! included.

use std::{
    collections::{HashMap, HashSet},
    fs, io,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::{
    asset_links::expand_home,
    node_paths,
    path_safety::{self, ServerInternalDirs},
    search, search_content,
    state::AppState,
    ws::{PROJECT_READ_FILE_MAX_BYTES, open_project_file, read_project_bytes},
};

const PATH_MAX: usize = 4096;
const SAVE_COMPARE_MAX: u64 = 8 * 1024 * 1024;
const BOM: &str = "\u{feff}";
/// Ignored files offered for copying; more than this is a build folder.
const IGNORED_FILES_LIMIT: usize = 200;
const IGNORE_CHECK_CHUNK: usize = 1000;
/// Below this many files another Git process costs more than it saves.
const MIN_FILES_FOR_TRACKED_LOOKUP: usize = 100;

pub(crate) fn is_method(tag: &str) -> bool {
    matches!(
        tag,
        "projects.readFile"
            | "projects.writeFile"
            | "projects.listEntries"
            | "projects.listIgnoredFiles"
            | "projects.searchEntries"
            | "projects.searchContents"
    )
}

fn filled(value: &Value) -> bool {
    value.as_str().is_some_and(|text| !text.trim().is_empty())
}

/// A request outside the contract, which Node answers with a defect.
pub(crate) fn accepts(tag: &str, payload: &Value) -> bool {
    if !filled(&payload["cwd"]) {
        return false;
    }
    match tag {
        "projects.readFile" => {
            payload["relativePath"]
                .as_str()
                .is_some_and(|path| !path.is_empty())
                && payload.get("allowMissing").is_none_or(Value::is_boolean)
        }
        "projects.writeFile" => {
            payload["relativePath"]
                .as_str()
                .is_some_and(|path| !path.is_empty() && path.encode_utf16().count() <= PATH_MAX)
                && payload["contents"].is_string()
                && payload.get("ifRevisions").is_none_or(|revisions| {
                    revisions
                        .as_array()
                        .is_some_and(|all| all.iter().all(Value::is_string))
                })
        }
        "projects.listEntries" => payload.get("directoryPath").is_none_or(Value::is_string),
        "projects.searchEntries" => {
            payload["query"]
                .as_str()
                .is_some_and(|text| text.trim().encode_utf16().count() <= 256)
                && whole_number(&payload["limit"], 200)
                && payload
                    .get("kind")
                    .is_none_or(|kind| matches!(kind.as_str(), Some("file" | "directory")))
                && payload.get("imageOnly").is_none_or(Value::is_boolean)
        }
        "projects.searchContents" => {
            payload["query"]
                .as_str()
                .is_some_and(|text| !text.is_empty() && text.encode_utf16().count() <= 256)
                && whole_number(&payload["limit"], 500)
                && ["caseSensitive", "wholeWord", "useRegex"]
                    .iter()
                    .all(|key| payload[*key].is_boolean())
        }
        _ => payload.get("query").is_none_or(|query| {
            query
                .as_str()
                .is_some_and(|text| text.trim().encode_utf16().count() <= 256)
        }),
    }
}

fn whole_number(value: &Value, most: u64) -> bool {
    value
        .as_u64()
        .is_some_and(|number| (1..=most).contains(&number))
}

pub(crate) fn answer(state: &AppState, tag: &str, payload: &Value) -> Result<Value, Value> {
    match tag {
        "projects.readFile" => read_file(state, payload),
        "projects.writeFile" => write_file(state, payload),
        "projects.listEntries" => list_entries(state, payload),
        "projects.searchEntries" => search_entries(state, payload),
        "projects.searchContents" => search_contents(state, payload),
        _ => list_ignored_files(state, payload),
    }
}

fn absolute(path: &str) -> PathBuf {
    let current = std::env::current_dir().unwrap_or_default();
    node_paths::resolve(&current, &expand_home(path))
}

/// Why a folder cannot be a project's, as Node's `normalizeWorkspaceRoot` says.
fn workspace_root(cwd: &str) -> Result<PathBuf, (&'static str, PathBuf, Option<&'static str>)> {
    let root = absolute(cwd);
    match fs::metadata(&root) {
        Ok(found) if found.is_dir() => Ok(root),
        Ok(_) => Err(("workspace_root_not_directory", root, None)),
        Err(error) if missing(&error) => Err(("workspace_root_not_found", root, None)),
        Err(_) => Err((
            "workspace_root_stat_failed",
            root,
            Some("validate-existing"),
        )),
    }
}

/// The root of a project that is listed or searched. A share is touched only
/// when it is registered, since Windows signs in to whatever host it names, and
/// the server's own state folder is never indexed.
fn search_root(
    state: &AppState,
    cwd: &str,
) -> Result<PathBuf, (&'static str, PathBuf, Option<&'static str>)> {
    let refused = || ("workspace_root_not_found", absolute(cwd), None);
    if node_paths::is_network(&expand_home(cwd.trim())) {
        if !registered_by_name(state, &absolute(cwd)) {
            return Err(refused());
        }
        return workspace_root(cwd);
    }
    let root = workspace_root(cwd)?;
    let own = own_folder(state).and_then(|folder| {
        let real = node_paths::real_path(&root).ok()??;
        inside(&folder, &real)
    });
    if own.is_some() {
        return Err(refused());
    }
    Ok(root)
}

/// The server's state folder where it really is.
fn own_folder(state: &AppState) -> Option<PathBuf> {
    node_paths::real_path(&state.settings.state_dir()?).ok()?
}

/// Whether a folder is inside a registered root as written, without touching it.
fn registered_by_name(state: &AppState, folder: &Path) -> bool {
    let Some(found) = state
        .db_path
        .as_deref()
        .and_then(|path| registered(path).ok())
    else {
        return false;
    };
    found
        .projects
        .iter()
        .map(|(root, _)| root)
        .chain(&found.tracked)
        .chain(found.threads.iter().map(|(worktree, _)| worktree))
        .any(|root| inside(&absolute(root), folder).is_some())
}

fn missing(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

fn entries_error(cwd: &str, failure: &str, normalized: &Path, detail: Option<String>) -> Value {
    let mut error = json!({
        "_tag": "ProjectListEntriesError",
        "cwd": cwd,
        "failure": failure,
        "normalizedCwd": normalized.to_string_lossy(),
        "message": format!("Failed to list workspace entries in '{cwd}'."),
    });
    if let Some(detail) = detail {
        error["detail"] = detail.into();
    }
    error
}

/// `path.relative` of `child` under `parent` when it is the same or inside.
pub(crate) fn inside(parent: &Path, child: &Path) -> Option<String> {
    let relative = node_paths::relative(parent, child);
    node_paths::stays_inside(&relative).then_some(relative)
}

pub(crate) fn git(
    cwd: &Path,
    args: &[&str],
    stdin: Option<&[u8]>,
    limit: usize,
) -> Option<(i32, Vec<u8>)> {
    ocean_git::run_process_git(cwd, args, stdin, limit, Duration::from_secs(10))
        .map(|output| (output.code, output.stdout))
        .ok()
}

// ---- search ----

fn found_json(found: &search::Found) -> Value {
    json!({
        "entries": found.entries.iter().map(search::Entry::json).collect::<Vec<_>>(),
        "truncated": found.truncated,
    })
}

fn failed_error(tag: &str, action: &str, cwd: &str, root: &Path, error: search::Failed) -> Value {
    let mut value = json!({
        "_tag": tag,
        "cwd": cwd,
        "failure": error.failure,
        "normalizedCwd": root.to_string_lossy(),
        "message": format!("Failed to {action} '{cwd}'."),
    });
    if let Some(detail) = error.detail {
        let key = if error.timeout { "timeout" } else { "detail" };
        value[key] = detail.into();
    }
    value
}

fn search_error(
    tag: &'static str,
    action: &'static str,
    payload: &Value,
    query: &str,
) -> impl Fn(&Path, search::Failed) -> Value {
    let cwd = payload["cwd"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_string();
    let units = query.encode_utf16().count();
    let limit = payload["limit"].clone();
    move |root, error| {
        let mut value = failed_error(tag, action, &cwd, root, error);
        value["queryLength"] = units.into();
        value["limit"] = limit.clone();
        value
    }
}

fn search_entries(state: &AppState, payload: &Value) -> Result<Value, Value> {
    let cwd = payload["cwd"].as_str().unwrap_or_default().trim();
    let query = payload["query"].as_str().unwrap_or_default().trim();
    let limit = payload["limit"].as_u64().unwrap_or(1) as usize;
    let kind = payload["kind"].as_str();
    let image_only = payload["imageOnly"] == true;
    let refused = search_error(
        "ProjectSearchEntriesError",
        "search workspace entries in",
        payload,
        query,
    );
    let root = search_root(state, cwd).map_err(|(failure, at, detail)| {
        let error = search::Failed {
            failure,
            detail: detail.map(String::from),
            timeout: false,
        };
        refused(&at, error)
    })?;
    // `@src`, `./src` and `/src` all mean `src`.
    let mut normalized = query;
    loop {
        let next = normalized.strip_prefix(['@', '/']).or_else(|| {
            ["..", "."].iter().find_map(|dots| {
                normalized
                    .strip_prefix(dots)
                    .filter(|rest| rest.is_empty() || rest.starts_with('/'))
            })
        });
        match next {
            Some(next) => normalized = next,
            None => break,
        }
    }
    let index = search::index(&root, false, own_folder(state).as_deref())
        .map_err(|error| refused(&root, error))?;
    let mut found = index
        .search(normalized, limit, kind, image_only)
        .map_err(|error| refused(&root, error))?;
    if kind != Some("directory") && !image_only {
        let mut nested = worktree_files(&root, query, &found.entries);
        nested.retain(|entry| !index.kept_out(&entry.path));
        if !nested.is_empty() {
            let total = nested.len() + found.entries.len();
            found.entries.splice(0..0, nested);
            found.entries.truncate(limit);
            found.truncated |= total > limit;
        }
    }
    Ok(found_json(&found))
}

/// The index skips ignored folders, where worktrees often sit. A path relative
/// to such a worktree is found when it names an existing file exactly.
fn worktree_files(root: &Path, query: &str, indexed: &[search::Entry]) -> Vec<search::Entry> {
    let written = query.trim().replace('\\', "/");
    let mut relative = written.as_str();
    while let Some(rest) = relative.strip_prefix("./") {
        relative = rest;
    }
    if !relative.contains('/')
        || relative.ends_with('/')
        || node_paths::is_absolute(relative)
        || relative.split('/').any(|part| part == "..")
        || indexed.iter().any(|entry| {
            !entry.folder
                && (entry.path == relative || entry.path.ends_with(&format!("/{relative}")))
        })
    {
        return Vec::new();
    }
    let real = node_paths::real_path(root)
        .ok()
        .flatten()
        .unwrap_or_else(|| root.to_path_buf());
    let roots: Vec<String> = worktree_paths(root)
        .iter()
        .filter_map(|path| {
            let below = node_paths::relative(&real, Path::new(path));
            (!below.is_empty() && node_paths::stays_inside(&below)).then_some(below)
        })
        .collect();
    let file =
        |candidate: &str| fs::metadata(real.join(candidate)).is_ok_and(|found| found.is_file());
    let entry = |path: String| search::Entry {
        path,
        folder: false,
    };
    // A pasted path may already name the worktree.
    if roots
        .iter()
        .any(|below| relative.starts_with(&format!("{below}/")))
        && file(relative)
    {
        return vec![entry(relative.to_string())];
    }
    roots
        .iter()
        .map(|below| format!("{below}/{relative}"))
        .filter(|candidate| file(candidate))
        .map(entry)
        .collect()
}

fn search_contents(state: &AppState, payload: &Value) -> Result<Value, Value> {
    let cwd = payload["cwd"].as_str().unwrap_or_default().trim();
    let query = payload["query"].as_str().unwrap_or_default();
    let refused = search_error(
        "ProjectSearchContentsError",
        "search workspace contents in",
        payload,
        query,
    );
    let root = search_root(state, cwd).map_err(|(failure, at, detail)| {
        let error = search::Failed {
            failure,
            detail: detail.map(String::from),
            timeout: false,
        };
        refused(&at, error)
    })?;
    let input = search_content::Query {
        query,
        limit: payload["limit"].as_u64().unwrap_or(1) as usize,
        case_sensitive: payload["caseSensitive"] == true,
        whole_word: payload["wholeWord"] == true,
        use_regex: payload["useRegex"] == true,
    };
    search::index(&root, true, own_folder(state).as_deref())
        .and_then(|index| search_content::search(&index, &input))
        .map_err(|error| refused(&root, error))
}

// ---- listing one folder ----

struct Listed {
    path: String,
    folder: bool,
}

fn list_entries(state: &AppState, payload: &Value) -> Result<Value, Value> {
    let cwd = payload["cwd"].as_str().unwrap_or_default();
    let root = search_root(state, cwd).map_err(|(failure, at, detail)| {
        entries_error(cwd, failure, &at, detail.map(String::from))
    })?;
    let Some(directory_path) = payload["directoryPath"].as_str() else {
        let found = search::index(&root, false, own_folder(state).as_deref())
            .and_then(|index| index.list())
            .map_err(|error| {
                failed_error(
                    "ProjectListEntriesError",
                    "list workspace entries in",
                    cwd,
                    &root,
                    error,
                )
            })?;
        return Ok(found_json(&found));
    };
    let listing = list_folder(&root, directory_path, own_folder(state).as_deref()).ok_or_else(|| {
        let parent = node_paths::resolve(&root, directory_path);
        let detail = format!(
            "Failed to read workspace directory '{}' while browsing '{directory_path}' from '{}'.",
            parent.display(),
            root.display()
        );
        entries_error(cwd, "directory_list_failed", &root, Some(detail))
    })?;
    Ok(json!({"entries": listing, "truncated": false}))
}

/// `None` when the folder cannot be listed.
fn list_folder(root: &Path, directory_path: &str, own: Option<&Path>) -> Option<Vec<Value>> {
    let (target, relative) = if directory_path.is_empty() {
        (root.to_path_buf(), String::new())
    } else {
        relative_within(root, directory_path)?
    };
    let real_root = node_paths::real_path(root).ok()??;
    // A link may lead out of the root, but never onto a share or into `.git`.
    let listable = |resolved: &Path| match inside(&real_root, resolved) {
        Some(relative) => !relative.split('/').any(|part| part == ".git"),
        None => {
            !node_paths::is_network(&resolved.to_string_lossy())
                && !resolved.iter().any(|part| part == ".git")
        }
    };
    let directory = node_paths::real_path(&target).ok()??;
    let through_link = inside(&real_root, &directory).as_deref() != Some(relative.as_str());
    let own_part = |path: &Path| own.is_some_and(|own| inside(own, path).is_some());
    if !listable(&directory)
        || own_part(&directory)
        || relative.split('/').any(|part| part == ".git")
    {
        return None;
    }
    let children: Vec<fs::DirEntry> = fs::read_dir(&directory)
        .ok()?
        .collect::<io::Result<_>>()
        .ok()?;
    let mut visited: Option<Vec<PathBuf>> = None;
    let mut entries = Vec::new();
    for child in children {
        let name = child.file_name().to_string_lossy().into_owned();
        if name == ".git" || own_part(&directory.join(&name)) {
            continue;
        }
        let Ok(kind) = child.file_type() else {
            continue;
        };
        let folder = if kind.is_dir() {
            true
        } else if kind.is_file() {
            false
        } else if kind.is_symlink() {
            let Some(resolved) = node_paths::real_path(&directory.join(&name)).ok().flatten()
            else {
                continue;
            };
            if !listable(&resolved) || own_part(&resolved) {
                continue;
            }
            match fs::metadata(&resolved) {
                Ok(found) if found.is_file() => false,
                Ok(found) if found.is_dir() => {
                    // A link back to a folder above would expand for ever.
                    let above = visited.get_or_insert_with(|| {
                        let mut folders = vec![real_root.clone()];
                        let mut current = root.to_path_buf();
                        for segment in relative.split('/').filter(|part| !part.is_empty()) {
                            current.push(segment);
                            if let Ok(Some(real)) = node_paths::real_path(&current) {
                                folders.push(real);
                            }
                        }
                        folders
                    });
                    if above
                        .iter()
                        .any(|folder| inside(&resolved, folder).is_some())
                    {
                        continue;
                    }
                    true
                }
                _ => continue,
            }
        } else {
            continue;
        };
        let path = if relative.is_empty() {
            name
        } else {
            format!("{relative}/{name}")
        };
        entries.push(Listed { path, folder });
    }
    let ignored = ignored_entries(root, &relative, through_link, &entries);
    Some(
        entries
            .into_iter()
            .map(|entry| {
                let mut value = json!({
                    "path": entry.path,
                    "kind": if entry.folder { "directory" } else { "file" },
                });
                if ignored
                    .as_ref()
                    .is_none_or(|ignored| ignored.contains(value["path"].as_str().unwrap_or("")))
                {
                    value["ignored"] = true.into();
                }
                value
            })
            .collect(),
    )
}

/// Node's `resolveRelativePathWithinRoot`: the folder or file and its name
/// below the root, with `/` separators.
fn relative_within(root: &Path, written: &str) -> Option<(PathBuf, String)> {
    if node_paths::is_absolute(written) {
        return None;
    }
    let target = node_paths::resolve(root, written);
    let relative = node_paths::relative(root, &target);
    (!relative.is_empty() && relative != "." && node_paths::stays_inside(&relative))
        .then_some((target, relative))
}

fn is_glob(path: &str) -> bool {
    path.contains(['*', '?', '[', '\\'])
}

/// Which entries Git ignores. `None` means all of them.
fn ignored_entries(
    root: &Path,
    relative: &str,
    through_link: bool,
    entries: &[Listed],
) -> Option<HashSet<String>> {
    let mut nested: Vec<String> = Vec::new();
    let segments: Vec<&str> = relative
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    for count in 1..=segments.len() {
        let candidate = segments[..count].join("/");
        if fs::symlink_metadata(root.join(&candidate).join(".git")).is_ok() {
            nested.push(candidate);
        }
    }
    let mut git_root = String::new();
    let mut prefix = String::new();
    let check = |git_root: &str, prefix: &str, paths: &[&str]| {
        let input = paths
            .iter()
            .map(|path| format!("./{}", path.get(prefix.len()..).unwrap_or("")))
            .collect::<Vec<_>>()
            .join("\0")
            + "\0";
        git(
            &root.join(git_root),
            &[
                "-c",
                "core.fsmonitor=false",
                "check-ignore",
                "-z",
                "--stdin",
            ],
            Some(input.as_bytes()),
            16 * 1024 * 1024,
        )
    };
    // Git refuses paths inside a submodule but answers for nested clones.
    for candidate in &nested {
        let dot_git = format!("{candidate}/.git");
        if check(&git_root, &prefix, &[&dot_git]).is_some_and(|(code, _)| code == 128) {
            git_root = candidate.clone();
            prefix = format!("{git_root}/");
        }
    }
    let directory_git = relative.get(prefix.len()..).unwrap_or("");
    // An ignored folder is asked about once; exit 0 means nothing tracked in it.
    if entries.len() > IGNORE_CHECK_CHUNK
        && !directory_git.is_empty()
        && !through_link
        && !is_glob(directory_git)
        && check(&git_root, &prefix, &[relative]).is_some_and(|(code, _)| code == 0)
    {
        return None;
    }
    let mut ignored = HashSet::new();
    let mut plain: Vec<&str> = Vec::new();
    let mut plain_files = 0;
    for entry in entries.iter().filter(|entry| !is_glob(&entry.path)) {
        plain.push(&entry.path);
        plain_files += usize::from(!entry.folder);
    }
    // check-ignore scans the index for each path, so tracked files leave first.
    if !through_link && plain_files >= MIN_FILES_FOR_TRACKED_LOOKUP {
        let pathspec = if directory_git.is_empty() {
            ":(glob)*".to_string()
        } else {
            format!(":(glob){directory_git}/*")
        };
        let tracked = git(
            &root.join(&git_root),
            &[
                "-c",
                "core.fsmonitor=false",
                "ls-files",
                "-z",
                "--cached",
                "--",
                &pathspec,
            ],
            None,
            1024 * 1024,
        );
        if let Some((0, stdout)) = tracked
            && let Ok(text) = std::str::from_utf8(&stdout)
        {
            let tracked: HashSet<&str> = text.split('\0').collect();
            plain.retain(|path| !tracked.contains(path.get(prefix.len()..).unwrap_or("")));
        }
    }
    for chunk in plain.chunks(IGNORE_CHECK_CHUNK) {
        match check(&git_root, &prefix, chunk) {
            Some((0 | 1, stdout)) => {
                for path in String::from_utf8_lossy(&stdout).split('\0') {
                    ignored.insert(format!(
                        "{prefix}{}",
                        path.strip_prefix("./").unwrap_or(path)
                    ));
                }
            }
            _ => break,
        }
    }
    // Names with glob characters are asked about with literal pathspecs.
    let mut batches: Vec<Vec<&str>> = Vec::new();
    let mut length = usize::MAX / 2;
    for entry in entries.iter().filter(|entry| is_glob(&entry.path)) {
        let path = entry.path.get(prefix.len()..).unwrap_or("");
        let units = path.encode_utf16().count();
        if length + units > 16_000 {
            batches.push(Vec::new());
            length = 0;
        }
        if let Some(batch) = batches.last_mut() {
            batch.push(path);
        }
        length += units + 1;
    }
    if batches.is_empty() {
        return Some(ignored);
    }
    let status_prefix = git(
        &root.join(&git_root),
        &["rev-parse", "--show-prefix"],
        None,
        1_000_000,
    )
    .filter(|(code, _)| *code == 0)
    .map(|(_, stdout)| {
        let text = String::from_utf8_lossy(&stdout).into_owned();
        text.strip_suffix('\n').map(String::from).unwrap_or(text)
    });
    let Some(status_prefix) = status_prefix else {
        return Some(ignored);
    };
    for batch in batches {
        let mut args = vec![
            "--no-optional-locks",
            "--literal-pathspecs",
            "-c",
            "core.fsmonitor=false",
            "status",
            "--porcelain=v1",
            "-z",
            "--no-renames",
            "--ignored=matching",
            "--untracked-files=normal",
            "--",
        ];
        args.extend(batch.iter().copied());
        let Some((0, stdout)) = git(&root.join(&git_root), &args, None, 16 * 1024 * 1024) else {
            continue;
        };
        let start = format!("!! {status_prefix}");
        let text = String::from_utf8_lossy(&stdout);
        let listed: HashSet<&str> = text
            .split('\0')
            .filter(|record| record.starts_with(&start))
            .filter_map(|record| record.get(3 + status_prefix.len()..))
            .collect();
        for path in batch {
            let named = listed.contains(path)
                || listed.contains(format!("{path}/").as_str())
                || path
                    .match_indices('/')
                    .any(|(at, _)| listed.contains(&path[..=at]));
            if named {
                ignored.insert(format!("{prefix}{path}"));
            }
        }
    }
    Some(ignored)
}

// ---- ignored files ----

fn list_ignored_files(state: &AppState, payload: &Value) -> Result<Value, Value> {
    let cwd = payload["cwd"].as_str().unwrap_or_default().trim();
    let root = search_root(state, cwd).map_err(|(failure, at, detail)| {
        entries_error(cwd, failure, &at, detail.map(String::from))
    })?;
    let query = payload["query"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_lowercase();
    // `--directory` reports a wholly ignored folder as one `name/`, which drops
    // `node_modules` and build output.
    let found = git(
        &root,
        &[
            "-c",
            "core.fsmonitor=false",
            "ls-files",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
            "--no-empty-directory",
            "-z",
        ],
        None,
        256 * 1024 * 1024,
    );
    let Some((0, stdout)) = found else {
        return Ok(json!({"files": [], "truncated": false}));
    };
    // A last record without its terminator was cut short.
    let mut records: Vec<&[u8]> = stdout.split(|byte| *byte == 0).collect();
    records.pop();
    let mut paths: Vec<String> = records
        .into_iter()
        .map(|record| String::from_utf8_lossy(record).into_owned())
        .filter(|path| {
            !path.is_empty() && !path.ends_with('/') && path.to_lowercase().contains(&query)
        })
        .collect();
    paths.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    let own = own_folder(state);
    paths.retain(|path| !search::kept_out(own.as_deref(), &root, path));
    let truncated = paths.len() > IGNORED_FILES_LIMIT;
    paths.truncate(IGNORED_FILES_LIMIT);
    let files: Vec<Value> = paths
        .into_iter()
        .filter_map(|path| {
            // Not followed: a link could stall on a slow or remote target.
            let stat = fs::symlink_metadata(root.join(&path)).ok()?;
            stat.is_file()
                .then(|| json!({"path": path, "byteLength": stat.len()}))
        })
        .collect();
    Ok(json!({"files": files, "truncated": truncated}))
}

// ---- writing ----

/// Node's `isNetworkPath`, device paths included.
fn starts_with_two_slashes(path: &str) -> bool {
    let mut first = path.chars().take(2);
    first.all(|c| matches!(c, '\\' | '/')) && path.chars().count() >= 2
}

/// Whether Windows reads a name as another one, such as `NUL` or `a.txt.`.
fn rewritten_name(path: &Path) -> bool {
    path.components().any(|part| {
        matches!(part, std::path::Component::Normal(name)
            if name.to_str().is_none_or(node_paths::is_ambiguous))
    })
}

/// A path's real location, or whether it failed only for not being there.
fn locate(path: &Path) -> Result<PathBuf, bool> {
    let absent = |error: &io::Error| {
        matches!(
            error.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
        )
    };
    match node_paths::real_path(path) {
        Ok(Some(real)) => Ok(real),
        // Node finds no file under a name Windows would rewrite.
        Ok(None) => {
            Err(rewritten_name(path)
                || fs::symlink_metadata(path).is_err_and(|error| absent(&error)))
        }
        Err(error) => Err(absent(&error)),
    }
}

/// Node's `readFile`: a file in the folder, or any file on this machine named
/// by an absolute path. One reached outside the folder is read only.
fn read_file(state: &AppState, payload: &Value) -> Result<Value, Value> {
    let cwd = payload["cwd"].as_str().unwrap_or_default().trim();
    let written = payload["relativePath"].as_str().unwrap_or_default();
    let allow_missing = payload["allowMissing"] == true;
    let failed = |failure: &str, extra: Value| {
        let mut error = Map::from_iter([
            ("_tag".to_string(), "ProjectReadFileError".into()),
            ("cwd".to_string(), cwd.into()),
            ("relativePath".to_string(), written.into()),
            ("failure".to_string(), failure.into()),
            (
                "message".to_string(),
                format!("Failed to read workspace file '{written}' in '{cwd}'.").into(),
            ),
        ]);
        if let Value::Object(extra) = extra {
            error.extend(extra);
        }
        Value::Object(error)
    };
    let operation = |operation: &str, resolved: &Path, at: &str| {
        failed(
            "operation_failed",
            json!({
                "operation": operation,
                "resolvedPath": resolved.to_string_lossy(),
                "operationPath": at,
            }),
        )
    };
    let outside = || failed("workspace_path_outside_root", json!({}));
    let absent = |relative: &str| {
        json!({
            "relativePath": relative,
            "contents": "",
            "byteLength": 0,
            "truncated": false,
            "exists": false,
        })
    };
    let missing = |error: &io::Error| allow_missing && error.kind() == io::ErrorKind::NotFound;

    let current = std::env::current_dir().unwrap_or_default();
    let host = if written.starts_with("~/") || written.starts_with("~\\") {
        expand_home(written)
    } else {
        written.to_string()
    };
    let resolved_cwd = node_paths::resolve(&current, cwd);
    if starts_with_two_slashes(&host)
        && inside(&resolved_cwd, &node_paths::resolve(&current, &host)).is_none()
    {
        return Err(outside());
    }
    let (relative, real_target, read_only) = if node_paths::is_absolute(&host) {
        let real = match locate(Path::new(&host)) {
            Ok(real) => real,
            Err(true) if allow_missing => return Ok(absent(written)),
            Err(_) => return Err(operation("realpath-target", Path::new(&host), &host)),
        };
        (written.to_string(), real, false)
    } else {
        let (target, relative) = relative_within(&resolved_cwd, &host).ok_or_else(outside)?;
        let real_root = match locate(&resolved_cwd) {
            Ok(real) => real,
            Err(true) if allow_missing => return Ok(absent(&relative)),
            Err(_) => return Err(operation("realpath-workspace-root", &target, cwd)),
        };
        let unresolved = || operation("realpath-target", &target, &target.to_string_lossy());
        // A missing file is checked through its nearest existing folder.
        let mut candidate = target.clone();
        let (real, exists) = loop {
            match locate(&candidate) {
                Ok(real) => {
                    let rest = node_paths::relative(&candidate, &target);
                    let exists = candidate == target;
                    let real = if exists {
                        real
                    } else {
                        rest.split('/').fold(real, |path, part| path.join(part))
                    };
                    break (real, exists);
                }
                Err(true) if allow_missing => {
                    // An entry that is there but cannot resolve is a dangling link.
                    let there =
                        !rewritten_name(&candidate) && fs::symlink_metadata(&candidate).is_ok();
                    if there || !candidate.pop() {
                        return Err(unresolved());
                    }
                }
                Err(_) => return Err(unresolved()),
            }
        };
        let read_only = inside(&real_root, &real).is_none();
        if read_only && starts_with_two_slashes(&real.to_string_lossy()) {
            return Err(failed(
                "resolved_path_outside_root",
                json!({
                    "resolvedPath": real.to_string_lossy(),
                    "resolvedWorkspaceRoot": real_root.to_string_lossy(),
                }),
            ));
        }
        if !exists {
            return Ok(absent(&relative));
        }
        (relative, real, read_only)
    };

    // Stricter than Node: the server's own secrets and state are never served.
    let state_dir = state.settings.state_dir();
    let secrets_dir = state_dir.as_deref().map(|dir| dir.join("secrets"));
    let internal = ServerInternalDirs {
        state_dir: state_dir.as_deref(),
        secrets_dir: secrets_dir.as_deref(),
    };
    if path_safety::is_server_internal_path(&real_target, &internal) {
        return Err(outside());
    }
    let resolved = json!({"resolvedPath": real_target.to_string_lossy()});
    let at = |name: &str| operation(name, &real_target, &real_target.to_string_lossy());
    let canonical = path_safety::canonicalize_strip_verbatim(&real_target);
    let metadata = canonical.and_then(|path| fs::metadata(&path).map(|found| (path, found)));
    let (canonical, found) = match metadata {
        Ok(found) => found,
        Err(error) if missing(&error) => return Ok(absent(&relative)),
        Err(_) => return Err(at("open")),
    };
    if !found.is_file() {
        return Err(failed("path_not_file", resolved));
    }
    let file = open_project_file(&canonical).map_err(|_| at("open"))?;
    // Asked of the open file: a hard link, or a link swapped after the check
    // above, can lead here under another name.
    if state_dir
        .as_deref()
        .is_some_and(|folder| path_safety::is_server_internal_file(&file, folder))
    {
        return Err(outside());
    }
    let size = file.metadata().map_err(|_| at("stat"))?.len();
    let bytes = read_project_bytes(file, size).map_err(|_| at("read"))?;
    let truncated = size > PROJECT_READ_FILE_MAX_BYTES as u64;
    let binary = || failed("binary_file", resolved.clone());
    if bytes.contains(&0) {
        return Err(binary());
    }
    let text = match std::str::from_utf8(&bytes) {
        Ok(text) => text,
        // The limit split a character, which is dropped.
        Err(error) if truncated && error.error_len().is_none() => {
            std::str::from_utf8(&bytes[..error.valid_up_to()]).map_err(|_| binary())?
        }
        Err(_) => return Err(binary()),
    };
    let mut result = json!({
        "relativePath": relative,
        // The mark is not part of the text; saving puts it back.
        "contents": text.strip_prefix(BOM).unwrap_or(text),
        "byteLength": if truncated { size } else { bytes.len() as u64 },
        "truncated": truncated,
    });
    if read_only {
        result["readOnly"] = true.into();
    }
    Ok(result)
}

struct Save<'a> {
    cwd: &'a str,
    relative_path: &'a str,
}

impl Save<'_> {
    fn error(&self, failure: &str, extra: Value) -> Value {
        let mut error = Map::from_iter([
            ("_tag".to_string(), "ProjectWriteFileError".into()),
            ("cwd".to_string(), self.cwd.into()),
            ("relativePath".to_string(), self.relative_path.into()),
            ("failure".to_string(), failure.into()),
            (
                "message".to_string(),
                format!(
                    "Failed to write workspace file '{}' in '{}'.",
                    self.relative_path, self.cwd
                )
                .into(),
            ),
        ]);
        if let Value::Object(extra) = extra {
            error.extend(extra);
        }
        Value::Object(error)
    }

    fn operation(&self, operation: &str, resolved: &Path, at: &Path) -> Value {
        self.error(
            "operation_failed",
            json!({
                "operation": operation,
                "resolvedPath": resolved.to_string_lossy(),
                "operationPath": at.to_string_lossy(),
            }),
        )
    }
}

/// One writer at a time for each file, so two saves of the same text cannot
/// both replace it.
static WRITE_LOCKS: LazyLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> =
    LazyLock::new(Mutex::default);

fn write_file(state: &AppState, payload: &Value) -> Result<Value, Value> {
    let cwd = payload["cwd"].as_str().unwrap_or_default().trim();
    let relative_path = payload["relativePath"].as_str().unwrap_or_default();
    let contents = payload["contents"].as_str().unwrap_or_default();
    let write = Save { cwd, relative_path };
    let resolved_cwd = node_paths::resolve(&std::env::current_dir().unwrap_or_default(), cwd);
    let real_cwd = node_paths::real_path(&resolved_cwd)
        .ok()
        .flatten()
        .filter(|real| known_workspace(state, real));
    if real_cwd.is_none() {
        return Err(write.error("workspace_path_outside_root", json!({})));
    }
    let (target, normalized) = relative_within(&resolved_cwd, relative_path)
        .ok_or_else(|| write.error("workspace_path_outside_root", json!({})))?;
    let real_root = node_paths::real_path(&resolved_cwd)
        .ok()
        .flatten()
        .ok_or_else(|| write.operation("realpath-workspace-root", &target, Path::new(cwd)))?;
    let segments: Vec<&str> = normalized.split('/').collect();
    let real_target = resolve_missing(&real_root, &segments)
        .ok_or_else(|| write.operation("realpath-target", &target, &target))?;
    // The path as named is checked too: a `.git/config` link resolves away the `.git`.
    let named = segments
        .iter()
        .fold(real_root.clone(), |path, segment| path.join(segment));
    let mut in_git = false;
    for checked in [&real_target, &named] {
        in_git = in_git
            || in_git_folder(checked)
                .map_err(|()| write.operation("stat", &real_target, checked))?;
    }
    if inside(&real_root, &real_target).is_none() || in_git {
        return Err(write.error(
            "resolved_path_outside_root",
            json!({
                "resolvedPath": real_target.to_string_lossy(),
                "resolvedWorkspaceRoot": real_root.to_string_lossy(),
            }),
        ));
    }
    let lock = WRITE_LOCKS
        .lock()
        .map(|mut locks| locks.entry(real_target.clone()).or_default().clone())
        .unwrap_or_default();
    let _held = lock.lock();

    let replaces = real_target.exists();
    let keeps_bom = replaces && !contents.starts_with(BOM) && starts_with_bom(&real_target);
    if let Some(revisions) = payload["ifRevisions"].as_array() {
        // The text to write is fine too: another client, or a lost answer, wrote it.
        let accepted: Vec<String> = revisions
            .iter()
            .filter_map(Value::as_str)
            .map(String::from)
            .chain([revision(contents)])
            .collect();
        let unchanged = disk_text(&real_target)
            .map_err(|()| write.operation("read", &real_target, &real_target))?
            .is_some_and(|disk| accepted.contains(&revision(&disk)));
        if !unchanged {
            return Err(write.error(
                "changed_on_disk",
                json!({"resolvedPath": real_target.to_string_lossy()}),
            ));
        }
    }
    if let Some(parent) = real_target.parent() {
        fs::create_dir_all(parent)
            .map_err(|_| write.operation("make-directory", &real_target, parent))?;
        let Some(real_parent) = node_paths::real_path(parent).ok().flatten() else {
            return Err(write.operation("realpath-parent", &real_target, parent));
        };
        if inside(&real_root, &real_parent).is_none()
            || in_git_folder(&real_parent)
                .map_err(|()| write.operation("stat", &real_target, &real_parent))?
        {
            return Err(write.error(
                "resolved_path_outside_root",
                json!({
                    "resolvedPath": real_parent.to_string_lossy(),
                    "resolvedWorkspaceRoot": real_root.to_string_lossy(),
                }),
            ));
        }
    }
    let failed = |_| write.operation("write-file", &real_target, &real_target);
    let mut file = open_for_write(&real_root, &real_target).map_err(|error| {
        if error.kind() == io::ErrorKind::PermissionDenied && error.to_string() == "outside root" {
            write.error(
                "resolved_path_outside_root",
                json!({
                    "resolvedPath": real_target.to_string_lossy(),
                    "resolvedWorkspaceRoot": real_root.to_string_lossy(),
                }),
            )
        } else {
            failed(error)
        }
    })?;
    file.set_len(0).map_err(failed)?;
    if keeps_bom {
        file.write_all(BOM.as_bytes()).map_err(failed)?;
    }
    file.write_all(contents.as_bytes()).map_err(failed)?;
    drop(file);
    drop(_held);
    if let Ok(mut locks) = WRITE_LOCKS.lock()
        && Arc::strong_count(&lock) == 2
    {
        locks.remove(&real_target);
    }
    if !replaces {
        search::refresh(&resolved_cwd);
    }
    Ok(json!({"relativePath": normalized}))
}

fn open_for_write(real_root: &Path, real_target: &Path) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        options.custom_flags(0x0020_0000);
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(0x20000);
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(0x100);
    }
    let file = options.open(real_target)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || crate::assets::is_link(&metadata) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "outside root",
        ));
    }
    #[cfg(windows)]
    {
        let final_path = ocean_windows::final_path(&file)?;
        let final_path = final_path.to_string_lossy();
        let actual = Path::new(final_path.strip_prefix(r"\\?\").unwrap_or(&final_path));
        if inside(real_root, actual).is_none() || in_git_folder(actual).unwrap_or(true) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "outside root",
            ));
        }
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::MetadataExt as _;
        let link = fs::symlink_metadata(real_target)?;
        if !link.is_file()
            || crate::assets::is_link(&link)
            || link.dev() != metadata.dev()
            || link.ino() != metadata.ino()
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "outside root",
            ));
        }
        let actual = fs::canonicalize(real_target)?;
        if inside(real_root, &actual).is_none() || in_git_folder(&actual).unwrap_or(true) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "outside root",
            ));
        }
    }
    Ok(file)
}

/// The real path of the deepest part that exists, with the rest appended. A part
/// that exists but cannot be resolved is a dangling link: `None`.
fn resolve_missing(real_root: &Path, segments: &[&str]) -> Option<PathBuf> {
    for depth in (1..=segments.len()).rev() {
        let candidate = segments[..depth]
            .iter()
            .fold(real_root.to_path_buf(), |path, segment| path.join(segment));
        match node_paths::real_path(&candidate) {
            Ok(Some(real)) => {
                if segments[depth..]
                    .iter()
                    .any(|segment| node_paths::is_ambiguous(segment))
                {
                    return None;
                }
                return Some(
                    segments[depth..]
                        .iter()
                        .fold(real, |path, segment| path.join(segment)),
                );
            }
            Ok(None) if fs::symlink_metadata(&candidate).is_err() => {}
            // Windows reads `.git::$INDEX_ALLOCATION` as `.git`; the write is refused anyway.
            Ok(None)
                if segments[..depth]
                    .iter()
                    .any(|name| is_git_metadata_name(name)) =>
            {
                return Some(
                    segments
                        .iter()
                        .fold(real_root.to_path_buf(), |path, segment| {
                            path.join(if is_git_metadata_name(segment) {
                                segment.split(':').next().unwrap_or("")
                            } else {
                                segment
                            })
                        }),
                );
            }
            _ => return None,
        }
    }
    if segments
        .iter()
        .any(|segment| node_paths::is_ambiguous(segment))
    {
        return None;
    }
    Some(
        segments
            .iter()
            .fold(real_root.to_path_buf(), |path, segment| path.join(segment)),
    )
}

fn is_git_metadata_name(name: &str) -> bool {
    let name = name.split(':').next().unwrap_or("");
    let name = name.trim_end_matches(['.', ' ']).to_uppercase();
    name == ".GIT" || name == "GIT~1"
}

/// Whether a write would change a repository's own files, a renamed bare one
/// included. A folder that cannot be asked about refuses the write.
fn in_git_folder(path: &Path) -> Result<bool, ()> {
    if path
        .iter()
        .any(|part| is_git_metadata_name(&part.to_string_lossy()))
    {
        return Ok(true);
    }
    let found = |path: PathBuf| match fs::symlink_metadata(path) {
        Ok(found) => Ok(Some(found)),
        Err(error) if missing(&error) => Ok(None),
        Err(_) => Err(()),
    };
    for folder in path.ancestors().skip(1) {
        let head = found(folder.join("HEAD"))?;
        let commondir = found(folder.join("commondir"))?;
        let objects = found(folder.join("objects"))?;
        let refs = found(folder.join("refs"))?;
        let dot_git = found(folder.join(".git"))?;
        if head.is_some() && (commondir.is_some() || (objects.is_some() && refs.is_some())) {
            return Ok(true);
        }
        if dot_git.is_some_and(|found| found.is_file()) {
            return Ok(false);
        }
    }
    Ok(false)
}

fn starts_with_bom(path: &Path) -> bool {
    let mut head = [0; 3];
    fs::File::open(path)
        .and_then(|mut file| file.read_exact(&mut head))
        .is_ok()
        && head == *BOM.as_bytes()
}

/// The text a save compares with: `None` for a file that is gone, too long or
/// not text.
fn disk_text(path: &Path) -> Result<Option<String>, ()> {
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if missing(&error) => return Ok(None),
        Err(_) => return Err(()),
    };
    let mut bytes = Vec::new();
    file.take(SAVE_COMPARE_MAX + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| ())?;
    if bytes.len() as u64 > SAVE_COMPARE_MAX || bytes.contains(&0) {
        return Ok(None);
    }
    Ok(String::from_utf8(bytes)
        .ok()
        .map(|text| text.strip_prefix(BOM).map(String::from).unwrap_or(text)))
}

/// `fileContentRevision`: the length in JavaScript's units and the hash.
fn revision(contents: &str) -> String {
    let hash: String = Sha256::digest(contents.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("{}:{hash}", contents.encode_utf16().count())
}

// ---- known workspaces ----

/// Node's `workspaceScanDirectory`: what a deleted managed worktree offered is
/// read from its project's folder.
pub(crate) fn workspace_scan_directory(state: &AppState, cwd: &str) -> String {
    if fs::exists(cwd).unwrap_or(true) {
        return cwd.to_string();
    }
    let path = node_paths::resolve(&std::env::current_dir().unwrap_or_default(), cwd);
    let managed = managed_worktree_folders(state)
        .iter()
        .any(|folder| path != *folder && path.starts_with(folder));
    let project = state
        .db_path
        .as_deref()
        .filter(|_| managed)
        .and_then(|database| {
            let connection = rusqlite::Connection::open_with_flags(
                database,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .ok()?;
            connection.busy_timeout(Duration::from_secs(5)).ok()?;
            connection
                .query_row(
                    "SELECT p.workspace_root
                 FROM orchestration_v2_projection_threads t
                 JOIN projection_projects p ON p.project_id = t.project_id
                 WHERE t.deleted_at IS NULL
                   AND json_extract(t.payload_json, '$.worktreePath') = ?1
                   AND json_extract(t.payload_json, '$.branch') IS NOT NULL
                 LIMIT 1",
                    [cwd],
                    |row| row.get::<_, String>(0),
                )
                .ok()
        });
    project.unwrap_or_else(|| cwd.to_string())
}

/// Whether a real path is inside a project, a tracked folder, the managed
/// worktrees or a thread's worktree.
pub(crate) fn known_workspace(state: &AppState, real: &Path) -> bool {
    let within = |root: &Path| inside(root, real).is_some();
    // A filesystem root would hold everything.
    let resolve = |written: &str, allow_missing: bool| -> Option<PathBuf> {
        let resolved = node_paths::resolve(&std::env::current_dir().unwrap_or_default(), written);
        let root = match node_paths::real_path(&resolved) {
            Ok(Some(real)) => real,
            Ok(None) if allow_missing && fs::symlink_metadata(&resolved).is_err() => resolved,
            _ => return None,
        };
        root.parent().is_some().then_some(root)
    };
    let managed = managed_worktree_folders(state);
    if managed
        .iter()
        .filter_map(|folder| resolve(&folder.to_string_lossy(), true))
        .any(|root| within(&root))
    {
        return true;
    }
    let Some(found) = state.db_path.as_deref().and_then(|path| {
        registered(path)
            .inspect_err(|error| eprintln!("reading workspaces failed: {error}"))
            .ok()
    }) else {
        return false;
    };
    for (root, _) in &found.projects {
        if resolve(root, true).is_some_and(|root| within(&root)) {
            return true;
        }
    }
    if found
        .tracked
        .iter()
        .any(|folder| resolve(folder, true).is_some_and(|root| within(&root)))
    {
        return true;
    }
    let mut listed: HashMap<&str, Vec<PathBuf>> = HashMap::new();
    for (worktree, project) in &found.threads {
        if !node_paths::is_absolute(worktree) {
            continue;
        }
        let Some(real_worktree) = resolve(worktree, false) else {
            continue;
        };
        if !within(&real_worktree) {
            continue;
        }
        let lexical = node_paths::resolve(&std::env::current_dir().unwrap_or_default(), worktree);
        if managed
            .iter()
            .any(|folder| inside(folder, &lexical).is_some())
        {
            return true;
        }
        let Some((root, _)) = found.projects.iter().find(|(_, id)| id == project) else {
            continue;
        };
        let paths = listed.entry(project.as_str()).or_insert_with(|| {
            worktree_paths(Path::new(root))
                .iter()
                .filter_map(|path| resolve(path, false))
                .collect()
        });
        if paths.contains(&real_worktree) {
            return true;
        }
    }
    false
}

fn worktree_paths(root: &Path) -> Vec<String> {
    match git(
        root,
        &["worktree", "list", "--porcelain", "-z"],
        None,
        1_000_000,
    ) {
        Some((0, stdout)) => String::from_utf8_lossy(&stdout)
            .split('\0')
            .filter_map(|field| field.strip_prefix("worktree "))
            .map(String::from)
            .collect(),
        _ => Vec::new(),
    }
}

/// The folder new worktrees go in by default, beside the state folder.
pub(crate) fn default_worktrees_folder(state_dir: &Path) -> PathBuf {
    state_dir.parent().unwrap_or(state_dir).join("worktrees")
}

pub(crate) fn managed_worktree_folders(state: &AppState) -> Vec<PathBuf> {
    let Some(state_dir) = state.settings.state_dir() else {
        return Vec::new();
    };
    let default = default_worktrees_folder(&state_dir);
    let settings = state.settings.snapshot().settings;
    let mut folders = vec![default.clone()];
    let written = std::iter::once(&settings["worktreesDirectory"]).chain(
        settings["previousWorktreesDirectories"]
            .as_array()
            .into_iter()
            .flatten(),
    );
    for setting in written.filter_map(Value::as_str) {
        let folder = if setting.is_empty() {
            Some(default.clone())
        } else {
            let expanded = expand_home(setting);
            node_paths::is_absolute(&expanded)
                .then(|| {
                    node_paths::resolve(&std::env::current_dir().unwrap_or_default(), &expanded)
                })
                .filter(|folder| folder.parent().is_some())
        };
        if let Some(folder) = folder
            && !folders.contains(&folder)
        {
            folders.push(folder);
        }
    }
    folders
}

struct Registered {
    /// Root and id of each live project.
    projects: Vec<(String, String)>,
    tracked: Vec<String>,
    /// Worktree and project of each live thread that has one.
    threads: Vec<(String, String)>,
}

fn registered(database: &Path) -> rusqlite::Result<Registered> {
    let connection = rusqlite::Connection::open_with_flags(
        database,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    connection.busy_timeout(Duration::from_secs(5))?;
    let mut projects = Vec::new();
    let mut tracked = Vec::new();
    let mut statement = connection.prepare(
        "SELECT workspace_root, project_id, tracked_folders_json FROM projection_projects
         WHERE deleted_at IS NULL",
    )?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        projects.push((row.get(0)?, row.get(1)?));
        let folders: Option<String> = row.get(2)?;
        let folders: Value = folders
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or(Value::Null);
        tracked.extend(
            folders
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|folder| folder["path"].as_str().map(String::from)),
        );
    }
    let threads = connection
        .prepare(
            "SELECT DISTINCT
               CASE WHEN json_valid(payload_json)
                    THEN json_extract(payload_json, '$.worktreePath') END,
               project_id
             FROM orchestration_v2_projection_threads
             WHERE deleted_at IS NULL",
        )?
        .query_map([], |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, Option<String>>(1)?,
            ))
        })?
        .filter_map(|row| match row {
            Ok((Some(worktree), Some(project))) => Some((worktree, project)),
            _ => None,
        })
        .collect();
    Ok(Registered {
        projects,
        tracked,
        threads,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn resolve_missing_rejects_windows_ads_tails() {
        let dir = std::env::temp_dir().join(format!("ocean-ads-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let real_root = node_paths::real_path(&dir).unwrap().unwrap();
        assert!(resolve_missing(&real_root, &["file.txt:stream"]).is_none());
        assert!(resolve_missing(&real_root, &["sub", "file.txt:hidden"]).is_none());
        assert!(resolve_missing(&real_root, &["sub", "ok.txt"]).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_for_write_refuses_link_escaping_root() {
        let base = std::env::temp_dir().join(format!("ocean-write-test-{}", uuid::Uuid::new_v4()));
        let root = base.join("root");
        let outside = base.join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let secret = outside.join("secret.txt");
        std::fs::write(&secret, b"keep").unwrap();
        let link = root.join("escape.txt");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&secret, &link).unwrap();
        #[cfg(windows)]
        {
            let _ = std::os::windows::fs::symlink_file(&secret, &link);
        }
        if std::fs::symlink_metadata(&link).is_ok() {
            let real_root = node_paths::real_path(&root).unwrap().unwrap();
            assert!(open_for_write(&real_root, &link).is_err());
            assert_eq!(std::fs::read(&secret).unwrap(), b"keep");
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A project that is the folder holding the server's state folder, with a
    /// link into that folder's secrets.
    struct Home {
        state: AppState,
        root: PathBuf,
    }

    /// The search library belongs beside the running program, which for a test
    /// is wherever Cargo put it.
    fn place_search_library() {
        static PLACED: std::sync::Once = std::sync::Once::new();
        PLACED.call_once(|| {
            let library = Path::new(env!("CARGO_MANIFEST_DIR")).join(
                "../../node_modules/.pnpm/@ff-labs+fff-bin-win32-x64@0.11.0/node_modules/@ff-labs/fff-bin-win32-x64/fff_c.dll",
            );
            let program = std::env::current_exe().unwrap();
            let beside = program.parent().unwrap().join("fff_c.dll");
            if !beside.exists() {
                std::fs::copy(library, beside).unwrap();
            }
        });
    }

    impl Home {
        fn new() -> Self {
            place_search_library();
            let root = std::env::temp_dir().join(format!("ocean-home-{}", uuid::Uuid::new_v4()));
            let own = root.join("userdata");
            std::fs::create_dir_all(own.join("secrets")).unwrap();
            std::fs::write(own.join("secrets/needle.key"), "needle secret\n").unwrap();
            // Not ignored, so only the server's own rule can leave it out.
            std::fs::write(own.join("secrets/needle.md"), "needle secret\n").unwrap();
            std::fs::write(root.join("needle.txt"), "needle shown\n").unwrap();
            std::fs::write(root.join(".gitignore"), "*.key\n*.log\n").unwrap();
            std::fs::write(own.join("own.log"), "needle\n").unwrap();
            std::fs::write(root.join("shown.log"), "needle\n").unwrap();
            assert!(git(&root, &["init", "-q"], None, 1_000_000).is_some_and(|done| done.0 == 0));
            let link = root.join("shortcut");
            #[cfg(unix)]
            std::os::unix::fs::symlink(own.join("secrets"), &link).unwrap();
            #[cfg(windows)]
            assert!(
                std::process::Command::new("cmd")
                    .args(["/c", "mklink", "/J"])
                    .arg(&link)
                    .arg(own.join("secrets"))
                    .output()
                    .unwrap()
                    .status
                    .success()
            );
            // The sign-in store is not looked at, so it lives elsewhere.
            let sign_ins = root.with_extension("auth");
            std::fs::create_dir_all(&sign_ins).unwrap();
            let (auth, _, _) = crate::auth::AuthStore::open_sqlite(
                None,
                sign_ins,
                4800,
                None,
                Some("PAIR-HOME".into()),
            )
            .unwrap();
            let state = AppState {
                auth,
                settings: crate::settings::SettingsStore::load(own),
                label: "test".into(),
                db_path: None,
                database_migration: None,
                provider_hints: Vec::new(),
                poll_ms: 25,
                db_watch: crate::db_watch::DbWatcher::disabled(),
                unimplemented: crate::errors::UnimplementedLog::new(),
                terminals: Default::default(),
                chat: None,
                providers: None,
                usage: None,
            };
            Self { state, root }
        }

        fn ask(&self, tag: &str, mut payload: Value) -> String {
            payload["cwd"] = self.root.to_string_lossy().into_owned().into();
            answer(&self.state, tag, &payload).unwrap().to_string()
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            // The link first, so nothing is removed through it.
            let _ = std::fs::remove_dir(self.root.join("shortcut"));
            let _ = std::fs::remove_dir_all(&self.root);
            let _ = std::fs::remove_dir_all(self.root.with_extension("auth"));
        }
    }

    #[test]
    fn listing_leaves_the_state_folder_out() {
        let home = Home::new();
        let listed = home.ask("projects.listEntries", json!({}));
        assert!(listed.contains("needle.txt"), "{listed}");
        assert!(
            !listed.contains("userdata") && !listed.contains("needle.md"),
            "{listed}"
        );
        let top = home.ask("projects.listEntries", json!({"directoryPath": ""}));
        assert!(!top.contains("userdata"), "{top}");
        for folder in ["userdata", "userdata/secrets", "shortcut"] {
            let payload = json!({
                "cwd": home.root.to_string_lossy(),
                "directoryPath": folder,
            });
            let found = answer(&home.state, "projects.listEntries", &payload);
            assert!(found.is_err(), "{folder}: {found:?}");
        }
    }

    #[test]
    fn name_search_leaves_the_state_folder_out() {
        let home = Home::new();
        let search = || {
            home.ask(
                "projects.searchEntries",
                json!({"query": "needle", "limit": 50}),
            )
        };
        let found = search();
        assert!(found.contains("needle.txt"), "{found}");
        assert!(!found.contains("needle.md"), "{found}");
        // The index's watcher picks up both; only the outer one may show.
        std::fs::write(home.root.join("userdata/secrets/needle-later.md"), "x").unwrap();
        std::fs::write(home.root.join("needle-later.txt"), "x").unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        let later = loop {
            let found = search();
            if found.contains("needle-later.txt") {
                break found;
            }
            assert!(std::time::Instant::now() < deadline, "{found}");
            std::thread::yield_now();
        };
        assert!(!later.contains(".md"), "{later}");
    }

    #[test]
    fn hidden_files_take_no_room_and_are_not_counted() {
        let home = Home::new();
        for number in 0..40 {
            let name = format!("userdata/secrets/needle{number}.md");
            std::fs::write(home.root.join(name), "needle secret\n").unwrap();
        }
        let names = home.ask(
            "projects.searchEntries",
            json!({"query": "needle", "limit": 1}),
        );
        assert!(
            names.contains("needle.txt") && names.contains("\"truncated\":false"),
            "{names}"
        );
        let lines = home.ask(
            "projects.searchContents",
            json!({"query": "needle", "limit": 1, "caseSensitive": false,
                   "wholeWord": false, "useRegex": false}),
        );
        assert!(
            lines.contains("needle.txt") && lines.contains("\"truncated\":false"),
            "{lines}"
        );
    }

    #[test]
    fn content_search_leaves_the_state_folder_out() {
        let home = Home::new();
        let found = home.ask(
            "projects.searchContents",
            json!({"query": "needle", "limit": 50, "caseSensitive": false,
                   "wholeWord": false, "useRegex": false}),
        );
        assert!(found.contains("needle.txt"), "{found}");
        assert!(
            !found.contains("userdata") && !found.contains("shortcut"),
            "{found}"
        );
        // `git grep` answers instead while the index reads the files.
        let own = own_folder(&home.state);
        let index = search::index(&home.root, true, own.as_deref())
            .ok()
            .unwrap();
        let query = search_content::Query {
            query: "needle",
            limit: 50,
            case_sensitive: false,
            whole_word: false,
            use_regex: false,
        };
        let found = crate::search_git::search(&index, &query, &query)
            .unwrap()
            .to_string();
        assert!(found.contains("needle.txt"), "{found}");
        assert!(!found.contains("userdata"), "{found}");
    }

    #[test]
    fn ignored_files_leave_the_state_folder_out() {
        let home = Home::new();
        // Git names ignored files one by one only in a folder it tracks.
        let tracked = git(
            &home.root,
            &["add", "userdata/secrets/needle.md"],
            None,
            1_000_000,
        );
        assert!(tracked.is_some_and(|done| done.0 == 0));
        let found = home.ask("projects.listIgnoredFiles", json!({}));
        assert!(found.contains("shown.log"), "{found}");
        assert!(!found.contains("userdata"), "{found}");
    }
}
