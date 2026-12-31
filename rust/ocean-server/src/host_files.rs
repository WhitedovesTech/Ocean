//! `filesystem.browse` and `filesystem.getMetadata`: what a folder holds and
//! what a path is, as Node's `WorkspaceEntries` and `WorkspaceFileSystem`.

use std::{cmp::Ordering, fs, io, io::Read, path::Path};

use serde_json::{Value, json};

use crate::{
    asset_links::{expand_home, host_drive_path},
    assets, file_types,
    node_paths::{self, is_network},
};

const PATH_MAX: usize = 4096;
const BATCH_MAX: usize = 64;

/// A request outside the contract, which Node answers with a defect.
pub(crate) fn accepts(tag: &str, payload: &Value) -> bool {
    let text = |value: Option<&Value>| {
        value.and_then(Value::as_str).is_some_and(|text| {
            !text.trim().is_empty() && text.trim().encode_utf16().count() <= PATH_MAX
        })
    };
    match tag {
        "filesystem.browse" => {
            text(payload.get("partialPath")) && payload.get("cwd").is_none_or(|cwd| text(Some(cwd)))
        }
        _ => payload
            .get("paths")
            .and_then(Value::as_array)
            .is_some_and(|paths| {
                (1..=BATCH_MAX).contains(&paths.len()) && paths.iter().all(|path| text(Some(path)))
            }),
    }
}

pub(crate) fn browse(payload: &Value) -> Result<Value, Value> {
    let written = payload
        .get("partialPath")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let cwd = payload.get("cwd").and_then(Value::as_str);
    let refused = |failure: &str| {
        let mut error = json!({
            "_tag": "FilesystemBrowseError", "partialPath": written,
            "failure": failure, "cause": "The folder could not be listed.",
            "message": format!("Failed to browse filesystem path '{written}'."),
        });
        if let Some(cwd) = cwd {
            error["cwd"] = cwd.into();
        }
        error
    };
    let current = std::env::current_dir().unwrap_or_default();
    let relative = matches!(written, "." | "..")
        || ["./", "../", ".\\", "..\\"]
            .iter()
            .any(|prefix| written.starts_with(prefix));
    let resolved = if relative {
        let cwd = cwd.ok_or_else(|| refused("current_project_required"))?;
        let base = node_paths::resolve(&current, &expand_home(cwd));
        node_paths::resolve(&base, written)
    } else {
        node_paths::resolve(&current, &expand_home(written))
    };
    let whole = written.ends_with(['/', '\\']) || written == "~";
    let (parent, prefix) = if whole {
        (resolved.clone(), String::new())
    } else {
        (
            resolved.parent().unwrap_or(&resolved).to_path_buf(),
            resolved
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
        )
    };
    if node_paths::require_local_disk(&parent).is_err() {
        let mut failure = refused("read_directory_failed");
        failure["parentPath"] = parent.to_string_lossy().into_owned().into();
        return Err(failure);
    }
    let listing = match fs::read_dir(&parent) {
        Ok(listing) => Some(listing),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => None,
        Err(error) => {
            let mut failure = refused("read_directory_failed");
            failure["parentPath"] = parent.to_string_lossy().into_owned().into();
            if error.kind() == io::ErrorKind::NotFound {
                failure["pathMissing"] = true.into();
            }
            return Err(failure);
        }
    };
    let show_hidden = whole || prefix.starts_with('.');
    let wanted = prefix.to_lowercase();
    let mut entries: Vec<(String, String)> = listing
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().to_str()?.to_string();
            let kind = entry.file_type().ok()?;
            // A trimmed project root would name a different folder.
            if !name.to_lowercase().starts_with(&wanted)
                || (!show_hidden && name.starts_with('.'))
                || name.trim_end() != name
            {
                return None;
            }
            let full = parent.join(&name);
            // A link to another machine is not asked where it leads.
            let folder = kind.is_dir()
                || (kind.is_symlink()
                    && node_paths::real_path(&full)
                        .ok()
                        .flatten()
                        .is_some_and(|real| real.is_dir()));
            folder.then(|| (name, full.to_string_lossy().into_owned()))
        })
        .collect();
    entries.sort_by(|a, b| natural(&a.0, &b.0));
    Ok(json!({
        "parentPath": parent.to_string_lossy(),
        "entries": entries
            .into_iter()
            .map(|(name, full)| json!({"name": name, "fullPath": full}))
            .collect::<Vec<_>>(),
    }))
}

/// `Intl.Collator` with `numeric`: runs of digits compare by their value.
fn natural(left: &str, right: &str) -> Ordering {
    let chunks = |text: &str| {
        let mut out: Vec<(bool, String)> = Vec::new();
        for c in text.chars() {
            let digit = c.is_ascii_digit();
            match out.last_mut() {
                Some((kind, chunk)) if *kind == digit => chunk.push(c),
                _ => out.push((digit, c.to_string())),
            }
        }
        out
    };
    for (a, b) in chunks(left).iter().zip(chunks(right).iter()) {
        let found = if a.0 && b.0 {
            let (a, b) = (a.1.trim_start_matches('0'), b.1.trim_start_matches('0'));
            a.len().cmp(&b.len()).then_with(|| a.cmp(b))
        } else {
            ocean_git::refs::compare_names(&unaccented(&a.1), &unaccented(&b.1))
        };
        if found != Ordering::Equal {
            return found;
        }
    }
    ocean_git::refs::compare_names(left, right)
}

/// Lower case without accents: an accent only breaks a tie. Latin letters; the
/// rest keep their code point order.
fn unaccented(text: &str) -> String {
    text.chars()
        .flat_map(char::to_lowercase)
        .map(|c| match c {
            'à'..='å' | 'ā' | 'ă' | 'ą' => 'a',
            'ç' | 'ć' | 'č' => 'c',
            'è'..='ë' | 'ē' | 'ė' | 'ę' | 'ě' => 'e',
            'ì'..='ï' | 'ī' | 'į' => 'i',
            'ñ' | 'ń' | 'ň' => 'n',
            'ò'..='ö' | 'ø' | 'ō' | 'ő' => 'o',
            'ù'..='ü' | 'ū' | 'ů' | 'ű' => 'u',
            'ý' | 'ÿ' => 'y',
            'ś' | 'š' | 'ş' => 's',
            'ź' | 'ż' | 'ž' => 'z',
            other => other,
        })
        .collect()
}

pub(crate) fn metadata(state_dir: &Path, payload: &Value) -> Value {
    let paths = payload
        .get("paths")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let entries: Vec<Value> = paths
        .iter()
        .map(|path| one(state_dir, path.as_str().unwrap_or("")).unwrap_or(Value::Null))
        .collect();
    json!({"entries": entries})
}

fn one(state_dir: &Path, requested: &str) -> Option<Value> {
    let path = expand_home(&host_drive_path(requested));
    // Touching a network path signs in to its host with the user's credentials.
    if !node_paths::is_absolute(&path) || is_network(&path) {
        return None;
    }
    let real = node_paths::real_path(Path::new(&path)).ok()??;
    if assets::is_server_internal(state_dir, &real) {
        return None;
    }
    let found = fs::metadata(&real).ok()?;
    if found.is_dir() {
        return Some(json!({"kind": "directory"}));
    }
    if !found.is_file() {
        return Some(json!({"kind": "other"}));
    }
    let mut entry = json!({"kind": "file", "byteLength": found.len()});
    if file_types::extension(&path).is_empty() && found.len() > 0 {
        let mut head = Vec::new();
        if fs::File::open(&real)
            .and_then(|file| file.take(512).read_to_end(&mut head))
            .is_ok()
            && let Some(kind) = file_types::header_type(&head)
        {
            entry["mimeType"] = kind.into();
        }
    }
    Some(entry)
}
