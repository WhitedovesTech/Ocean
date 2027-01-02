//! Containment-checked `fs/read_text_file` handler for ACP agents.
//!
//! Fails closed on NUL bytes, uncheckable paths, `..` traversal escaping the
//! allowed roots, symlinks pointing outside the allowed roots, and unreadable
//! ancestors.

use std::path::{Component, Path, PathBuf};

use serde_json::{Value, json};

use super::policy::acp_checkable_path;

pub const MAX_CLIENT_READ_BYTES: u64 = 1024 * 1024;

/// Why a read is refused, answered as Node's `AntigravityClientFiles` does.
/// Each holds the path as the agent wrote it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadFileError {
    InvalidPath(String),
    OutsideWorkspace(String),
    NotFound(String),
    /// A folder, or too large.
    NotReadable(String),
    Unreadable(String),
    NotText(String),
    Binary(String),
}

impl ReadFileError {
    pub fn code(&self) -> i64 {
        match self {
            Self::NotFound(_) => -32002,
            Self::Unreadable(_) => -32603,
            _ => -32602,
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::InvalidPath(path) => format!("Invalid path: {path}"),
            Self::OutsideWorkspace(path) => {
                format!("Path '{path}' is outside the session workspace.")
            }
            Self::NotFound(path) => format!("File '{path}' not found."),
            Self::NotReadable(path) => format!(
                "File '{path}' is not a readable text file under {MAX_CLIENT_READ_BYTES} bytes."
            ),
            Self::Unreadable(path) => format!("Could not read '{path}'."),
            Self::NotText(path) => format!("File '{path}' is not a UTF-8 text file."),
            Self::Binary(path) => format!("File '{path}' contains binary data."),
        }
    }
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Resolves `raw_path` against `cwd` and proves its canonical real path stays within `roots`.
pub fn resolve_contained_file(
    raw_path: &str,
    cwd: &Path,
    extra_roots: &[PathBuf],
) -> Result<PathBuf, ReadFileError> {
    if acp_checkable_path(&json!(raw_path)).is_none() {
        return Err(ReadFileError::InvalidPath(raw_path.into()));
    }
    if cfg!(windows) && (raw_path.starts_with(r"\\") || raw_path.starts_with("//")) {
        return Err(ReadFileError::InvalidPath(raw_path.into()));
    }
    let candidate = if Path::new(raw_path).is_absolute() {
        PathBuf::from(raw_path)
    } else {
        cwd.join(raw_path)
    };
    // The deepest part that exists, so a link above a missing name cannot
    // escape, and a missing file outside is refused as outside.
    let mut missing = Vec::new();
    let mut existing = candidate.clone();
    let canon_file = loop {
        if let Ok(real) = std::fs::canonicalize(&existing) {
            break missing
                .iter()
                .rev()
                .fold(real, |path, name| path.join(name));
        }
        let (Some(parent), Some(name)) = (existing.parent(), existing.file_name()) else {
            return Err(ReadFileError::OutsideWorkspace(raw_path.into()));
        };
        // A dangling or unreadable link is not a missing name.
        if existing.symlink_metadata().is_ok() {
            return Err(ReadFileError::OutsideWorkspace(raw_path.into()));
        }
        missing.push(name.to_os_string());
        existing = parent.to_path_buf();
    };
    let mut allowed = vec![cwd.to_path_buf()];
    allowed.extend(extra_roots.iter().cloned());
    let inside = allowed.iter().any(|root| {
        std::fs::canonicalize(root).ok().is_some_and(|canon_root| {
            normalize_lexical(&canon_file).starts_with(normalize_lexical(&canon_root))
        })
    });
    if !inside {
        return Err(ReadFileError::OutsideWorkspace(raw_path.into()));
    }
    Ok(canon_file)
}

/// Serves an ACP `fs/read_text_file` request with strict containment and line/limit slicing.
pub fn handle_read_text_file(
    params: &Value,
    cwd: &Path,
    extra_roots: &[PathBuf],
) -> Result<Value, ReadFileError> {
    let raw_path = params
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| ReadFileError::InvalidPath("missing path".into()))?;
    let path = resolve_contained_file(raw_path, cwd, extra_roots)?;
    let meta = std::fs::metadata(&path).map_err(|_| ReadFileError::NotFound(raw_path.into()))?;
    if !meta.is_file() || meta.len() > MAX_CLIENT_READ_BYTES {
        return Err(ReadFileError::NotReadable(raw_path.into()));
    }
    let bytes = std::fs::read(&path).map_err(|_| ReadFileError::Unreadable(raw_path.into()))?;
    let text = String::from_utf8(bytes).map_err(|_| ReadFileError::NotText(raw_path.into()))?;
    // As Node's decoder, which drops a byte order mark.
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text).to_string();
    if text.contains('\0') {
        return Err(ReadFileError::Binary(raw_path.into()));
    }
    let line_opt = params.get("line").and_then(Value::as_u64);
    let limit_opt = params.get("limit").and_then(Value::as_u64);
    let sliced = if line_opt.is_some() || limit_opt.is_some() {
        let start = line_opt.unwrap_or(1).saturating_sub(1) as usize;
        let limit = limit_opt.map(|l| l as usize).unwrap_or(usize::MAX);
        // Node splits on the newline alone, so a CRLF file keeps its returns.
        text.split('\n')
            .skip(start)
            .take(limit)
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        text
    };
    Ok(json!({ "content": sliced }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_inside_workspace_and_blocks_traversal_and_invalid_paths() {
        let root = std::env::temp_dir().join(format!("ocean-fs-test-{}", std::process::id()));
        let outside = std::env::temp_dir().join(format!("ocean-fs-outside-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&root);
        let _ = std::fs::create_dir_all(&outside);
        let inside_file = root.join("ok.txt");
        let outside_file = outside.join("secret.txt");
        let _ = std::fs::write(&inside_file, "line1\nline2\nline3");
        let _ = std::fs::write(&outside_file, "top-secret");

        let ok = handle_read_text_file(
            &json!({ "path": "ok.txt", "line": 2, "limit": 1 }),
            &root,
            &[],
        );
        assert_eq!(ok, Ok(json!({ "content": "line2" })));

        let traversal = handle_read_text_file(
            &json!({ "path": format!("../ocean-fs-outside-{}/secret.txt", std::process::id()) }),
            &root,
            &[],
        );
        assert!(matches!(traversal, Err(ReadFileError::OutsideWorkspace(_))));

        let nul = handle_read_text_file(&json!({ "path": "ok.txt\0.png" }), &root, &[]);
        assert!(matches!(nul, Err(ReadFileError::InvalidPath(_))));

        let tilde = handle_read_text_file(&json!({ "path": "~/secret" }), &root, &[]);
        assert!(matches!(tilde, Err(ReadFileError::InvalidPath(_))));

        if cfg!(windows) {
            let unc =
                handle_read_text_file(&json!({ "path": r"\\127.0.0.1\share\secret" }), &root, &[]);
            assert!(matches!(unc, Err(ReadFileError::InvalidPath(_))));
        }

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
    }
}
