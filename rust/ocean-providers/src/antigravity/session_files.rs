//! Which workspace `agy` bound a session to, as Node's `AntigravitySessionFiles.ts`.
//! `agy` ignores the folder sent with `session/resume`.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};

const MAX_METADATA_BLOB_BYTES: i64 = 1024 * 1024;

fn varint(bytes: &[u8], at: &mut usize) -> Option<u64> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let byte = *bytes.get(*at)?;
        *at += 1;
        value |= u64::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return Some(value);
        }
    }
    None
}

/// The length-delimited fields of a protobuf message; `None` when it is damaged.
pub(super) fn fields(bytes: &[u8]) -> Option<Vec<(u64, &[u8])>> {
    let mut found = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let key = varint(bytes, &mut at)?;
        match key & 7 {
            0 => {
                varint(bytes, &mut at)?;
            }
            1 => at += 8,
            5 => at += 4,
            2 => {
                let length = usize::try_from(varint(bytes, &mut at)?).ok()?;
                let end = at.checked_add(length)?;
                found.push((key >> 3, bytes.get(at..end)?));
                at = end;
            }
            _ => return None,
        }
    }
    (at == bytes.len()).then_some(found)
}

fn trimmed(bytes: &[u8]) -> Option<&str> {
    Some(std::str::from_utf8(bytes).ok()?.trim()).filter(|text| !text.is_empty())
}

/// The workspaces of `TrajectoryMetadata`, when it is this session's.
fn workspaces(blob: &[u8], session_id: &str) -> Option<Vec<String>> {
    let mut owner = None;
    let mut uris = Vec::new();
    for (field, value) in fields(blob)? {
        match field {
            6 if owner.is_none() => owner = trimmed(value),
            1 => {
                for (nested, value) in fields(value)? {
                    if nested == 1 {
                        uris.extend(trimmed(value).map(String::from));
                    }
                }
            }
            7 => uris.extend(trimmed(value).map(String::from)),
            _ => {}
        }
    }
    (!uris.is_empty() && owner.is_none_or(|owner| owner == session_id)).then_some(uris)
}

fn path_key(path: &Path) -> String {
    let resolved = std::fs::canonicalize(path)
        .or_else(|_| std::path::absolute(path))
        .unwrap_or_else(|_| path.to_path_buf());
    let text = resolved.to_string_lossy().into_owned();
    if cfg!(windows) {
        text.to_lowercase()
    } else {
        text
    }
}

fn database_workspaces(profile: &Path, session_id: &str) -> Option<Vec<PathBuf>> {
    let database = super::session_log::conversation_db_path(profile, session_id)?;
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let connection = Connection::open_with_flags(database, flags).ok()?;
    let _ = connection.busy_timeout(std::time::Duration::from_millis(100));
    let blobs: Vec<Vec<u8>> = connection
        .prepare("SELECT data FROM trajectory_metadata_blob WHERE length(data) <= ?1 LIMIT 2")
        .ok()?
        .query_map([MAX_METADATA_BLOB_BYTES], |row| row.get(0))
        .ok()?
        .collect::<Result<_, _>>()
        .ok()?;
    let [blob] = blobs.as_slice() else {
        return None;
    };
    workspaces(blob, session_id)?
        .iter()
        .map(|uri| url::Url::parse(uri).ok()?.to_file_path().ok())
        .collect()
}

/// A native session id is a version 4 UUID; anything else is not looked up.
pub(super) fn is_native_session_id(id: &str) -> bool {
    uuid_shape(id) && id.as_bytes()[14] == b'4'
}

fn uuid_shape(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(at, byte)| match at {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

/// Removes what `agy` kept of a temporary session. The folder, made for it
/// alone, proves the session is ours.
pub fn remove(profile: &Path, session_id: &str, cwd: &Path) {
    if !is_native_session_id(session_id) {
        return;
    }
    let root = profile.join("antigravity-acp");
    let conversations = root.join("conversations");
    let metadata = conversations.join(format!("{session_id}.meta"));
    let ours = if metadata.exists() {
        std::fs::read_to_string(metadata)
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .is_some_and(|value| value["cwd"].as_str() == cwd.to_str())
    } else {
        let cwd = path_key(cwd);
        database_workspaces(profile, session_id).is_some_and(|recorded| {
            !recorded.is_empty() && recorded.iter().all(|path| path_key(path) == cwd)
        })
    };
    if !ours {
        return;
    }
    let files = [".db", ".db-wal", ".db-shm", ".db-journal", ".meta"]
        .map(|suffix| conversations.join(format!("{session_id}{suffix}")));
    let notes = root.join("annotations").join(format!("{session_id}.pbtxt"));
    for file in files.into_iter().chain([notes]) {
        let _ = std::fs::remove_file(file);
    }
    let _ = std::fs::remove_dir_all(root.join("brain").join(session_id));
}

/// Whether the workspaces recorded for the session are all somewhere else.
/// False when none can be read.
pub fn belongs_to_other_workspace(profile: &Path, session_id: &str, cwd: &str) -> bool {
    if !is_native_session_id(session_id) {
        return false;
    }
    let metadata = profile
        .join("antigravity-acp")
        .join("conversations")
        .join(format!("{session_id}.meta"));
    if metadata.exists() {
        return std::fs::read_to_string(metadata)
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .and_then(|value| value["cwd"].as_str().map(|recorded| recorded != cwd))
            .unwrap_or(false);
    }
    // `agy` 1.5 and later writes no sidecar; the session's database says.
    let Some(recorded) = database_workspaces(profile, session_id) else {
        return false;
    };
    let cwd = path_key(Path::new(cwd));
    !recorded.is_empty() && recorded.iter().all(|path| path_key(path) != cwd)
}
