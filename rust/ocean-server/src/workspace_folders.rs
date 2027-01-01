//! The repositories inside a project folder, read from disk as Node's
//! `workspace/WorkspaceFolders.ts` finds them, and the folders someone added.

use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
};

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use crate::{
    node_paths, project_file, settings::strip_jsonc_comments_and_trailing_commas, task_folder_store,
};

pub(crate) const MAX_TRACKED: usize = 128;
const NAME_MAX: usize = 128;
const THREAD_SUBMODULES_MAX: usize = 32;

/// A tracked folder or submodule a thread works in besides its own cwd.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ThreadFolder {
    pub name: String,
    pub path: String,
    pub repository_path: Option<String>,
}

fn real(path: &Path) -> PathBuf {
    crate::path_safety::canonicalize_strip_verbatim(path).unwrap_or_else(|_| path.to_path_buf())
}

/// `root` or a path inside it.
pub(crate) fn within(path: &Path, root: &Path) -> bool {
    let key = |path: &Path| {
        let text = path.to_string_lossy().replace('\\', "/");
        let text = text.trim_end_matches('/').to_string();
        if cfg!(windows) {
            text.to_lowercase()
        } else {
            text
        }
    };
    let (path, root) = (key(path), key(root));
    path == root || path.starts_with(&format!("{root}/"))
}

fn bounded(name: &str) -> String {
    name.trim()
        .chars()
        .take(NAME_MAX)
        .collect::<String>()
        .trim_end()
        .to_string()
}

fn base_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The submodule paths a `.gitmodules` file declares, with `/` separators.
pub(crate) fn gitmodules_paths(text: &str) -> Vec<String> {
    let lines: Vec<&str> = text
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect();
    let mut paths: Vec<(String, String)> = Vec::new();
    let mut section: Option<String> = None;
    let mut index = 0;
    while index < lines.len() {
        let mut rest = lines[index];
        // Git allows a key, or another section, after a header on one line.
        while let Some(inner) = rest.trim_start().strip_prefix('[') {
            let mut quoted = false;
            let mut escaped = false;
            let Some(end) = inner.char_indices().find_map(|(at, c)| {
                if escaped {
                    escaped = false;
                } else if c == '\\' && quoted {
                    escaped = true;
                } else if c == '"' {
                    quoted = !quoted;
                } else if c == ']' && !quoted {
                    return Some(at);
                }
                None
            }) else {
                break;
            };
            section = submodule_name(&inner[..end]);
            rest = &inner[end + 1..];
        }
        let entry = rest.trim_start().split_once('=').filter(|(key, _)| {
            let key = key.trim_end();
            key.starts_with(|c: char| c.is_ascii_alphabetic())
                && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        });
        if let Some((key, raw)) = entry {
            // Git drops unquoted blanks at either end, ends at an unquoted
            // comment and joins a line that ends in a backslash.
            let mut raw: Vec<char> = raw.chars().collect();
            let mut value = String::new();
            let mut blank = String::new();
            let mut quoted = false;
            let mut at = 0;
            while at < raw.len() {
                let c = raw[at];
                at += 1;
                if !quoted && matches!(c, ' ' | '\t' | '\r') {
                    if !value.is_empty() {
                        blank.push(c);
                    }
                    continue;
                }
                if !quoted && (c == '#' || c == ';') {
                    break;
                }
                value.push_str(&blank);
                blank.clear();
                if c == '"' {
                    quoted = !quoted;
                } else if c != '\\' {
                    value.push(c);
                } else if at == raw.len() {
                    index += 1;
                    raw.extend(lines.get(index).copied().unwrap_or_default().chars());
                } else {
                    let next = raw[at];
                    at += 1;
                    value.push(match next {
                        'n' => '\n',
                        't' => '\t',
                        'b' => '\u{8}',
                        other => other,
                    });
                }
            }
            if let Some(name) = &section
                && key.trim_end().eq_ignore_ascii_case("path")
            {
                let value = value.trim_end_matches('/').to_string();
                match paths.iter_mut().find(|(known, _)| known == name) {
                    Some(found) => found.1 = value,
                    None => paths.push((name.clone(), value)),
                }
            }
        }
        index += 1;
    }
    paths
        .into_iter()
        .map(|(_, path)| path)
        .filter(|path| !path.is_empty())
        .collect()
}

/// `submodule.name`, `submodule "name"` or both.
fn submodule_name(header: &str) -> Option<String> {
    let rest = header
        .get(..9)
        .filter(|start| start.eq_ignore_ascii_case("submodule"))
        .map(|_| &header[9..])?;
    let (dotted, rest) = match rest.strip_prefix('.') {
        Some(rest) => {
            let end = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '-'))
                .unwrap_or(rest.len());
            (Some(rest[..end].to_lowercase()), &rest[end..])
        }
        None => (None, rest),
    };
    let quoted = if rest.is_empty() {
        None
    } else {
        let inner = rest.trim_start().strip_prefix('"')?.strip_suffix('"')?;
        if inner.len() + 2 > rest.len() || !rest.starts_with(char::is_whitespace) {
            return None;
        }
        let mut name = String::new();
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            match c {
                '\\' => name.push(chars.next()?),
                '"' => return None,
                other => name.push(other),
            }
        }
        Some(name)
    };
    match (dotted, quoted) {
        (Some(dotted), Some(quoted)) => Some(format!("{dotted}.{quoted}")),
        (dotted, quoted) => dotted.or(quoted),
    }
}

/// Only a regular file is read.
fn read_file(path: &Path) -> Option<String> {
    fs::metadata(path)
        .ok()
        .filter(fs::Metadata::is_file)
        .and_then(|_| fs::read_to_string(path).ok())
}

fn declared(folder: &Path) -> Vec<String> {
    read_file(&folder.join(".gitmodules"))
        .map(|text| gitmodules_paths(&text))
        .unwrap_or_default()
}

/// Whether a folder above declares this one as its submodule.
fn declared_submodule(folder: &Path) -> bool {
    let Some(parent) = folder
        .ancestors()
        .skip(1)
        .find(|parent| parent.join(".git").exists())
    else {
        return false;
    };
    let Ok(relative) = folder.strip_prefix(parent) else {
        return false;
    };
    declared(parent).contains(&relative.to_string_lossy().replace('\\', "/"))
}

/// Whether the folder has a history of its own: not a linked worktree or a
/// submodule of another repository.
fn owns_history(folder: &Path) -> bool {
    let git = folder.join(".git");
    let Ok(meta) = fs::metadata(&git) else {
        return false;
    };
    if meta.is_dir() {
        return true;
    }
    // Git itself only reads gitfiles up to 1 MiB.
    if !meta.is_file() || meta.len() > 1024 * 1024 {
        return false;
    }
    let Some(target) = fs::read_to_string(&git).ok().and_then(|text| {
        let target = text
            .strip_prefix("gitdir: ")?
            .trim_end_matches(['\r', '\n']);
        (!target.is_empty()).then(|| target.to_string())
    }) else {
        return false;
    };
    let checkout = real(folder);
    let git_dir = node_paths::resolve(&checkout, &target);
    // A linked worktree's metadata names the repository that owns its history.
    if git_dir.join("commondir").exists() {
        return false;
    }
    git_dir.join("HEAD").is_file()
        && git_dir.join("objects").is_dir()
        && git_dir.join("refs").is_dir()
        && !declared_submodule(&checkout)
}

/// Folders to look into, links included, in name order.
fn folder_names(folder: &Path, hidden: bool) -> Option<Vec<String>> {
    let mut names: Vec<String> = fs::read_dir(folder)
        .ok()?
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| !kind.is_file()))
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| {
            name != ".git" && name != "node_modules" && (hidden || !name.starts_with('.'))
        })
        .collect();
    names.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    Some(names)
}

/// The first `.code-workspace` file that reads, and the folders it lists.
fn listed(root: &Path) -> Option<(String, Vec<(PathBuf, String)>)> {
    let mut files: Vec<String> = fs::read_dir(root)
        .map(|found| {
            found
                .filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| name.ends_with(".code-workspace"))
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    for name in files {
        let Some(text) = read_file(&root.join(&name)) else {
            continue;
        };
        let Ok(document) =
            serde_json::from_str::<Value>(&strip_jsonc_comments_and_trailing_commas(&text))
        else {
            continue;
        };
        let Some(folders) = document["folders"].as_array() else {
            continue;
        };
        let folders = folders
            .iter()
            .filter_map(|folder| {
                let path = folder["path"].as_str().filter(|path| !path.is_empty())?;
                let resolved = node_paths::resolve(root, path);
                if resolved.to_string_lossy() != resolved.to_string_lossy().trim() {
                    return None;
                }
                let given = bounded(folder["name"].as_str().unwrap_or_default());
                let name = if given.is_empty() {
                    bounded(&base_name(&resolved))
                } else {
                    given
                };
                Some((resolved, name))
            })
            .collect();
        return Some((name, folders));
    }
    None
}

/// A folder the server found, as the project stores it.
fn discovered(path: &Path, name: &str) -> Value {
    json!({"path": path.to_string_lossy(), "name": name, "discovered": true})
}

/// The repositories one level under a folder, or two under a plain one.
fn child_repositories(root: &Path, names: &[String]) -> Vec<(PathBuf, String)> {
    // Mix clones its git dependencies into `deps`.
    let mix = root.join("mix.exs").exists();
    let mut children = Vec::new();
    for name in names.iter().filter(|name| !mix || *name != "deps") {
        let folder = root.join(name);
        let has_git = folder.join(".git").exists();
        if has_git && owns_history(&folder) {
            children.push((folder, bounded(name)));
            continue;
        }
        if has_git || name.starts_with('.') {
            continue;
        }
        // Wrappers keep repositories under folders such as `src` or `packages`.
        for nested in folder_names(&folder, false).unwrap_or_default() {
            let nested = folder.join(nested);
            if owns_history(&nested) {
                let name = bounded(&base_name(&nested));
                children.push((nested, name));
            }
        }
    }
    children
}

/// `workspace.scanFolders`: what could be tracked under a folder. `None` when
/// the folder cannot be read.
pub(crate) fn scan(root: &Path) -> Option<Value> {
    let names = folder_names(root, true)?;
    let file = listed(root);
    let submodules = declared(root);
    let real_root = real(root);
    let mut seen = HashSet::new();
    let (file, listed) = file.map_or((None, Vec::new()), |(name, folders)| {
        (Some(root.join(name)), folders)
    });
    let candidates = listed
        .into_iter()
        .map(|folder| (folder, "code-workspace"))
        .chain(
            child_repositories(root, &names)
                .into_iter()
                .map(|folder| (folder, "child")),
        );
    let mut found = Vec::new();
    for ((folder, name), source) in candidates {
        let actual = real(&folder);
        if within(&real_root, &actual) || !seen.insert(actual.to_string_lossy().to_lowercase()) {
            continue;
        }
        let relative = folder
            .strip_prefix(root)
            .map(|path| path.to_string_lossy().replace('\\', "/"));
        if relative.is_ok_and(|relative| submodules.contains(&relative)) || !folder.exists() {
            continue;
        }
        found.push(json!({
            "path": folder.to_string_lossy(),
            "name": name,
            "source": source,
            "isGitRepository": folder.join(".git").exists(),
        }));
    }
    found.truncate(MAX_TRACKED);
    Some(json!({
        "workspaceRoot": root.to_string_lossy(),
        "isGitRepository": root.join(".git").exists(),
        "codeWorkspaceFile": file.map(|file| file.to_string_lossy().into_owned()),
        "folders": found,
    }))
}

/// The repositories inside the project folder, less those its `ocean.json`
/// leaves out. A folder outside it is never found this way, since tracking one
/// grants agents a place they could not reach before.
pub(crate) fn discover(root: &Path) -> Vec<Value> {
    let ignored: Vec<PathBuf> = read_file(&root.join("ocean.json"))
        .map(|text| project_file::ignored_repositories(&text))
        .unwrap_or_default()
        .iter()
        .map(|entry| node_paths::resolve(root, entry))
        .collect();
    let dropped = |folder: &Path| ignored.iter().any(|entry| within(folder, entry));
    if ignored.iter().any(|entry| within(root, entry)) {
        return Vec::new();
    }
    let Some(names) = folder_names(root, true) else {
        return Vec::new();
    };
    let children = child_repositories(root, &names);
    let submodules = declared(root);
    let real_root = real(root);
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    let listed = listed(root).map(|(_, folders)| folders).unwrap_or_default();
    for (folder, name) in listed.into_iter().chain(children) {
        let actual = real(&folder);
        // The folder itself and its parents are never tracked, however a link
        // names them.
        if within(&real_root, &actual) || !seen.insert(actual.to_string_lossy().to_lowercase()) {
            continue;
        }
        let relative = folder
            .strip_prefix(root)
            .map(|path| path.to_string_lossy().replace('\\', "/"));
        if relative.is_ok_and(|relative| submodules.contains(&relative)) {
            continue;
        }
        // A link to a repository elsewhere is not inside the project, and a
        // worktree a workspace file lists follows another repository.
        if folder.join(".git").exists()
            && !dropped(&folder)
            && owns_history(&folder)
            && within(&actual, &real_root)
        {
            found.push(discovered(&folder, &name));
        }
    }
    found
}

/// The found repositories, then the folders someone added, which keep their
/// place when both do not fit.
pub(crate) fn merge(found: Vec<Value>, tracked: &[Value]) -> Vec<Value> {
    let paths: HashSet<&str> = found.iter().filter_map(|f| f["path"].as_str()).collect();
    let added: Vec<Value> = tracked
        .iter()
        .filter(|folder| {
            folder["discovered"] != true
                && folder["path"]
                    .as_str()
                    .is_some_and(|path| !paths.contains(path))
        })
        .take(MAX_TRACKED)
        .cloned()
        .collect();
    let room = MAX_TRACKED - added.len();
    found.into_iter().take(room).chain(added).collect()
}

/// `normalizeTrackedFolders`: the added folders checked. `known` are those
/// already tracked, which may have gone missing since.
pub(crate) fn normalize_added(
    root: &Path,
    folders: &[Value],
    known: &[Value],
) -> Result<Vec<Value>, String> {
    let real_root = real(root);
    let mut normalized: Vec<Value> = Vec::new();
    let mut seen = HashSet::new();
    for folder in folders.iter().filter(|folder| folder["discovered"] != true) {
        let written = folder["path"].as_str().unwrap_or_default();
        if !Path::new(written).is_absolute() {
            return Err(format!(
                "Tracked folder '{written}' must be an absolute path."
            ));
        }
        let path = node_paths::resolve(root, written);
        let actual = real(&path);
        if within(root, &path) || within(&real_root, &actual) {
            let own = path == root || actual == real_root;
            return Err(if own {
                "The project's own folder is always part of it; track other folders.".to_string()
            } else {
                format!(
                    "Tracked folder '{}' contains the project's own folder.",
                    path.display()
                )
            });
        }
        if !seen.insert(actual) {
            return Err(format!(
                "Tracked folder '{}' is listed twice.",
                path.display()
            ));
        }
        normalized.push(json!({
            "path": path.to_string_lossy(),
            "name": folder["name"].as_str().unwrap_or_default().trim(),
        }));
    }
    if normalized.len() > MAX_TRACKED {
        return Err(format!(
            "A project tracks at most {MAX_TRACKED} added folders; {} were given.",
            normalized.len()
        ));
    }
    for folder in &normalized {
        let path = folder["path"].as_str().unwrap_or_default();
        if !known.iter().any(|known| known["path"] == path) && !Path::new(path).is_dir() {
            return Err(format!("'{path}' is not a folder on this machine."));
        }
    }
    Ok(normalized)
}

/// Whether a project works in repositories besides its own folder.
pub(crate) fn has_repositories(tracked: &Value) -> bool {
    tracked.as_array().is_some_and(|folders| {
        folders.iter().any(|folder| {
            folder["path"]
                .as_str()
                .is_some_and(|path| Path::new(path).join(".git").exists())
        })
    })
}

fn read_project_folders_conn(conn: &Connection, project_id: &str) -> Option<(PathBuf, Vec<Value>)> {
    let (workspace_root, tracked_json): (String, String) = conn
        .query_row(
            "SELECT workspace_root, tracked_folders_json
             FROM projection_projects
             WHERE project_id = ?1 AND deleted_at IS NULL",
            params![project_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .ok()??;
    let tracked: Vec<Value> = serde_json::from_str(&tracked_json).unwrap_or_default();
    Some((PathBuf::from(workspace_root), tracked))
}

fn checked_out_since(
    conn: &Connection,
    cwd: &Path,
    task_folder: &task_folder_store::TaskFolder,
) -> Vec<ThreadFolder> {
    let Some((project_root, tracked_raw)) =
        read_project_folders_conn(conn, &task_folder.project_id)
    else {
        return Vec::new();
    };
    let mut recorded: HashSet<String> = HashSet::new();
    for repository in &task_folder.repositories {
        recorded.insert(repository.repository_path.clone());
        recorded.insert(repository.worktree_path.clone());
    }
    let anchor = Path::new(&task_folder.anchor);
    let root = Path::new(&task_folder.root);
    let mut found = Vec::new();
    for folder in merge(discover(&project_root), &tracked_raw) {
        let Some(folder_path) = folder["path"].as_str() else {
            continue;
        };
        if recorded.contains(folder_path) || !within(Path::new(folder_path), anchor) {
            continue;
        }
        let rel = node_paths::relative(anchor, Path::new(folder_path));
        let checkout = node_paths::resolve(root, &rel);
        let checkout_str = checkout.to_string_lossy().into_owned();
        if recorded.contains(&checkout_str) || !checkout.join(".git").exists() {
            continue;
        }
        let actual = real(&checkout);
        if actual == cwd || !within(&actual, cwd) {
            continue;
        }
        found.push(ThreadFolder {
            name: folder["name"].as_str().unwrap_or_default().to_string(),
            path: checkout_str,
            repository_path: Some(folder_path.to_string()),
        });
    }
    found
}

/// The tracked Git folders a thread inside a task folder reaches now.
/// Single-worktree threads return empty because project checkouts are shared.
pub(crate) fn for_thread_conn(conn: &Connection, worktree_path: Option<&str>) -> Vec<ThreadFolder> {
    let Some(worktree_path) = worktree_path else {
        return Vec::new();
    };
    let Ok(Some(task_folder)) = task_folder_store::find_containing_conn(conn, worktree_path) else {
        return Vec::new();
    };
    let cwd = real(Path::new(worktree_path));
    let mut folders: Vec<ThreadFolder> = task_folder
        .repositories
        .iter()
        .map(|repository| ThreadFolder {
            name: repository.name.clone(),
            path: repository.worktree_path.clone(),
            repository_path: Some(repository.repository_path.clone()),
        })
        .collect();
    folders.extend(checked_out_since(conn, &cwd, &task_folder));
    folders
}

/// The `workspace` of a turn's runtime policy, as `forThread` answers it: the
/// tracked folders the thread reaches, and the paths of those outside its cwd,
/// which an agent needs granted. None when it reaches none.
pub(crate) fn policy_workspace_conn(
    conn: &Connection,
    project_id: &str,
    worktree_path: Option<&str>,
) -> Option<Value> {
    let (cwd, folders) = match worktree_path {
        Some(worktree) => {
            let folders = for_thread_conn(conn, Some(worktree))
                .into_iter()
                .map(|folder| {
                    let mut entry = json!({
                        "name": folder.name,
                        "path": folder.path,
                        "isGitRepository": true,
                    });
                    if let Some(repository) = folder.repository_path {
                        entry["repositoryPath"] = json!(repository);
                    }
                    entry
                })
                .collect::<Vec<_>>();
            (real(Path::new(worktree)), folders)
        }
        None => {
            let (root, tracked) = read_project_folders_conn(conn, project_id)?;
            let folders = merge(discover(&root), &tracked)
                .into_iter()
                .filter_map(|folder| {
                    let path = Path::new(folder["path"].as_str()?);
                    let is_git = path.join(".git").exists();
                    (is_git || path.exists()).then(|| {
                        json!({
                            "name": folder["name"],
                            "path": folder["path"],
                            "isGitRepository": is_git,
                        })
                    })
                })
                .collect::<Vec<_>>();
            (real(&root), folders)
        }
    };
    if folders.is_empty() {
        return None;
    }
    let mut extra: Vec<String> = Vec::new();
    for path in folders.iter().filter_map(|folder| folder["path"].as_str()) {
        let actual = real(Path::new(path));
        if within(&actual, &cwd) {
            continue;
        }
        // Both spellings are granted: agents are told the stored path, sandboxes check the real one.
        for root in [path.to_string(), actual.to_string_lossy().into_owned()] {
            if !extra.contains(&root) {
                extra.push(root);
            }
        }
    }
    Some(json!({ "folders": folders, "extraRoots": extra }))
}

fn submodules_below(
    root: &Path,
    identity: &Path,
    left: &mut usize,
    visited: &mut HashSet<PathBuf>,
    out: &mut Vec<ThreadFolder>,
) {
    let Some(text) = read_file(&root.join(".gitmodules")) else {
        return;
    };
    let real_root = real(root);
    let mut seen = HashSet::new();
    for relative in gitmodules_paths(&text) {
        if !seen.insert(relative.clone()) {
            continue;
        }
        if *left == 0 {
            return;
        }
        let folder = node_paths::resolve(root, &relative);
        let folder_identity = node_paths::resolve(identity, &relative);
        if folder == root || !within(&folder, root) || !folder.join(".git").exists() {
            continue;
        }
        let actual = real(&folder);
        if !within(&actual, &real_root) || !visited.insert(actual) {
            continue;
        }
        *left -= 1;
        out.push(ThreadFolder {
            name: base_name(&folder),
            path: folder.to_string_lossy().into_owned(),
            repository_path: (folder_identity != folder)
                .then(|| folder_identity.to_string_lossy().into_owned()),
        });
        submodules_below(&folder, &folder_identity, left, visited, out);
    }
}

/// Submodules checked out inside the thread's cwd or its task-folder repos.
pub(crate) fn submodules_conn(
    conn: &Connection,
    project_id: &str,
    worktree_path: Option<&str>,
    folders: &[ThreadFolder],
) -> Vec<ThreadFolder> {
    let project_root = read_project_folders_conn(conn, project_id).map(|(root, _)| {
        node_paths::resolve(
            &std::env::current_dir().unwrap_or_default(),
            &root.to_string_lossy(),
        )
    });
    let own = worktree_path
        .map(|wt| node_paths::resolve(&std::env::current_dir().unwrap_or_default(), wt));
    let Some(root) = own.or_else(|| project_root.clone()) else {
        return Vec::new();
    };
    let identity = project_root.unwrap_or_else(|| root.clone());
    let mut roots: Vec<(PathBuf, PathBuf)> = vec![(root, identity)];
    for folder in folders {
        let folder_path = PathBuf::from(&folder.path);
        let folder_identity = folder
            .repository_path
            .as_deref()
            .map_or_else(|| folder_path.clone(), PathBuf::from);
        roots.push((folder_path, folder_identity));
    }
    let taken: HashSet<PathBuf> = roots.iter().map(|(path, _)| path.clone()).collect();
    let mut visited: HashSet<PathBuf> = roots.iter().map(|(path, _)| real(path)).collect();
    let mut left = THREAD_SUBMODULES_MAX;
    let mut found = Vec::new();
    for (root, identity) in &roots {
        submodules_below(root, identity, &mut left, &mut visited, &mut found);
    }
    found
        .into_iter()
        .filter(|folder| !taken.contains(Path::new(&folder.path)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::gitmodules_paths;

    #[test]
    fn reads_submodule_paths_as_git_does() {
        let text = "[submodule \"a b\"] path = one # note\n[submodule.Two]\n\tPath = \"t ; w\" \n[other]\npath = no\n";
        assert_eq!(gitmodules_paths(text), ["one", "t ; w"]);
    }
}
