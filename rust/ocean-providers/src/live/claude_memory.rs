//! Claude Code's auto-memory lives outside the workspace and is read by every
//! later session, so a rewind undoes the notes the removed turns wrote and
//! nobody changed since. Node's `claudeAutoMemoryRollback.ts`.

use std::{
    collections::{HashMap, HashSet},
    path::{Component, Path, PathBuf},
    time::SystemTime,
};

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, BufReader};

use super::env;

/// One write of a memory note, as the transcript records it.
struct Write {
    path: String,
    /// `None` when the write created the file.
    before: Option<String>,
    after: String,
}

struct Restore {
    path: String,
    /// What the newest removed write left; anything else means someone wrote since.
    expected: String,
    restore: Option<String>,
}

/// Only each entry's parent and memory write, so a long transcript is not held.
type Entries = HashMap<String, (Option<String>, Option<Write>)>;

fn written(result: &Value) -> Option<Write> {
    let path = result["filePath"].as_str()?.to_string();
    let before = match result.get("originalFile")? {
        Value::Null => None,
        value => Some(value.as_str()?.to_string()),
    };
    if let Some(content) = result["content"].as_str() {
        return Some(Write {
            path,
            before,
            after: content.to_string(),
        });
    }
    let old = result["oldString"].as_str()?;
    let new = result["newString"].as_str()?;
    let after = if result["replaceAll"] == true {
        before.as_ref()?.replace(old, new)
    } else {
        before.as_ref()?.replacen(old, new, 1)
    };
    Some(Write {
        path,
        before,
        after,
    })
}

/// The path with `.` and `..` taken out, as Node's `path.resolve` does.
fn resolved(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// A file below some project's `memory` folder.
fn is_memory(projects: &Path, file: &str) -> bool {
    let folded = |path: &Path| {
        let path = resolved(path);
        path.components()
            .map(|part| {
                let part = part.as_os_str().to_string_lossy();
                if cfg!(windows) {
                    part.to_lowercase()
                } else {
                    part.into_owned()
                }
            })
            .collect::<Vec<_>>()
    };
    let (root, file) = (folded(projects), folded(Path::new(file)));
    file.strip_prefix(root.as_slice())
        .is_some_and(|rest| rest.len() > 2 && rest[1] == "memory")
}

/// Claude Code stamps a note's `modified:` frontmatter line after the content
/// the transcript records.
fn unstamped(content: &str) -> String {
    let Some(end) = content
        .starts_with("---\n")
        .then(|| content[3..].find("\n---"))
        .flatten()
        .map(|at| at + 3)
    else {
        return content.to_string();
    };
    let front: Vec<&str> = content[..end]
        .split('\n')
        .map(|line| {
            if line
                .trim_start_matches([' ', '\t'])
                .starts_with("modified:")
            {
                ""
            } else {
                line
            }
        })
        .collect();
    front.join("\n") + &content[end..]
}

/// How to undo the memory writes between `head` and `cursor`, newest first.
fn restores(mut entries: Entries, head: Option<String>, cursor: Option<&str>) -> Vec<Restore> {
    let mut removed = Vec::new();
    let mut visited = HashSet::new();
    let mut at = head;
    while let Some(uuid) = at.clone() {
        if Some(uuid.as_str()) == cursor || !visited.insert(uuid.clone()) {
            break;
        }
        let Some((parent, write)) = entries.remove(&uuid) else {
            break;
        };
        removed.extend(write);
        at = parent;
    }
    // Without reaching the cursor, removed turns cannot be told from kept ones.
    if cursor.is_some() && at.as_deref() != cursor {
        return Vec::new();
    }
    let mut out: Vec<Restore> = Vec::new();
    // Another session wrote between two removed writes; undo only the later ones.
    let mut interleaved = HashSet::new();
    for write in removed {
        if interleaved.contains(&write.path) {
            continue;
        }
        match out.iter_mut().find(|known| known.path == write.path) {
            None => out.push(Restore {
                path: write.path,
                expected: write.after,
                restore: write.before,
            }),
            Some(newer)
                if newer
                    .restore
                    .as_deref()
                    .is_some_and(|restore| unstamped(restore) == unstamped(&write.after)) =>
            {
                newer.restore = write.before;
            }
            Some(_) => {
                interleaved.insert(write.path);
            }
        }
    }
    out
}

/// The newest transcript of the session in any project folder.
async fn transcript(projects: &Path, session: &str) -> Option<PathBuf> {
    // A session id names a file, so it must not name a path.
    if session.is_empty()
        || !session
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-')
    {
        return None;
    }
    let file = format!("{session}.jsonl");
    let mut folders = tokio::fs::read_dir(projects).await.ok()?;
    let mut newest: Option<(PathBuf, SystemTime)> = None;
    while let Ok(Some(folder)) = folders.next_entry().await {
        let path = folder.path().join(&file);
        let Ok(metadata) = tokio::fs::metadata(&path).await else {
            continue;
        };
        let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        if newest.as_ref().is_none_or(|(_, at)| modified > *at) {
            newest = Some((path, modified));
        }
    }
    newest.map(|(path, _)| path)
}

/// Undoes what the turns after `cursor` wrote to memory; `None` removes the
/// whole conversation. A failure is only logged.
pub async fn undo_removed(
    environment: &env::Environment,
    session: &str,
    head: Option<&str>,
    cursor: Option<&str>,
) {
    let config = env::lookup(environment, "CLAUDE_CONFIG_DIR")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(&env::home_directory(environment)).join(".claude"));
    let projects = config.join("projects");
    let Some(path) = transcript(&projects, session).await else {
        return;
    };
    let Ok(file) = tokio::fs::File::open(&path).await else {
        return;
    };
    let mut lines = BufReader::new(file).lines();
    let mut entries = Entries::new();
    let mut last = None;
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(entry) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(uuid) = entry["uuid"].as_str() else {
            continue;
        };
        if entry["isSidechain"] == true {
            continue;
        }
        let parent = entry["parentUuid"]
            .as_str()
            .or_else(|| entry["logicalParentUuid"].as_str())
            .map(String::from);
        let result = &entry["toolUseResult"];
        let write = result["filePath"]
            .as_str()
            .filter(|file| is_memory(&projects, file))
            .and_then(|_| written(result));
        entries.insert(uuid.to_string(), (parent, write));
        last = Some(uuid.to_string());
    }
    let head = head.map(String::from).or(last);
    for note in restores(entries, head, cursor) {
        let current = tokio::fs::read_to_string(&note.path).await.ok();
        if current.is_none_or(|current| unstamped(&current) != unstamped(&note.expected)) {
            continue;
        }
        let done = match &note.restore {
            None => tokio::fs::remove_file(&note.path).await,
            Some(content) => tokio::fs::write(&note.path, content).await,
        };
        if let Err(error) = done {
            eprintln!("undoing a Claude memory note failed: {error}");
        }
    }
}
