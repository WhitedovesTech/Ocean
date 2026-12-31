//! Permission and changed-path containment policy matching
//! `packages/provider-acp/src/server/clientPolicy.ts`.

use std::{
    collections::HashSet,
    path::{Component, Path, PathBuf},
};

use serde_json::Value;

pub const ACP_RAW_INPUT_PATH_KEYS: [&str; 3] = ["path", "filePath", "file_path"];
const MAX_ACP_CHANGED_PATHS: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcpChangedPaths {
    Known(Vec<String>),
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcpPermissionDisposition {
    Allow,
    Ask,
    Deny,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpRuntimePolicy {
    pub runtime_mode: String,
    pub cwd: Option<String>,
    pub approval_policy: Option<Value>,
    pub sandbox_policy: Option<Value>,
    pub extra_roots: Vec<String>,
}

fn has_scheme_prefix(value: &str) -> bool {
    let Some((prefix, _)) = value.split_once(':') else {
        return false;
    };
    let mut chars = prefix.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_alphabetic()
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
}

pub fn acp_checkable_path(value: &Value) -> Option<String> {
    let s = value.as_str()?;
    if s.trim().is_empty() || s.contains('\0') {
        return None;
    }
    if Path::new(s).is_absolute() {
        return Some(s.to_string());
    }
    if s.starts_with('~') || has_scheme_prefix(s) {
        return None;
    }
    if std::path::MAIN_SEPARATOR == '/' && s.contains('\\') {
        return None;
    }
    Some(s.to_string())
}

pub fn merge_acp_changed_paths(
    left: Option<&AcpChangedPaths>,
    right: Option<&AcpChangedPaths>,
) -> AcpChangedPaths {
    match (left, right) {
        (Some(AcpChangedPaths::Unknown), _) | (_, Some(AcpChangedPaths::Unknown)) => {
            AcpChangedPaths::Unknown
        }
        (left, right) => {
            let mut seen = HashSet::new();
            let mut out = Vec::new();
            for list in [left, right].into_iter().flatten() {
                if let AcpChangedPaths::Known(paths) = list {
                    for p in paths {
                        if seen.insert(p.clone()) {
                            out.push(p.clone());
                            if out.len() > MAX_ACP_CHANGED_PATHS {
                                return AcpChangedPaths::Unknown;
                            }
                        }
                    }
                }
            }
            AcpChangedPaths::Known(out)
        }
    }
}

fn add_path(
    paths: &mut Vec<String>,
    seen: &mut HashSet<String>,
    complete: &mut bool,
    value: Option<&Value>,
) {
    match value.and_then(acp_checkable_path) {
        Some(p) => {
            if seen.insert(p.clone()) {
                paths.push(p);
            }
        }
        None => *complete = false,
    }
}

pub fn acp_changed_paths_of_tool_call(tool_call: &Value) -> AcpChangedPaths {
    let mut paths = Vec::new();
    let mut seen = HashSet::new();
    let mut complete = true;

    if let Some(locations) = tool_call.get("locations") {
        if let Some(arr) = locations.as_array() {
            for loc in arr {
                add_path(&mut paths, &mut seen, &mut complete, loc.get("path"));
            }
        } else if !locations.is_null() {
            complete = false;
        }
    }

    if let Some(content) = tool_call.get("content") {
        if let Some(arr) = content.as_array() {
            for entry in arr {
                let kind = entry.get("type").and_then(Value::as_str);
                if matches!(kind, Some("content" | "terminal")) {
                    continue;
                }
                if kind != Some("diff") {
                    complete = false;
                    continue;
                }
                let changes = entry.get("changes");
                match changes {
                    None | Some(Value::Null) => {
                        add_path(&mut paths, &mut seen, &mut complete, entry.get("path"));
                    }
                    Some(Value::Array(list)) => {
                        if let Some(path) = entry.get("path")
                            && !path.is_null()
                        {
                            add_path(&mut paths, &mut seen, &mut complete, Some(path));
                        }
                        for change in list {
                            match change.get("operation").and_then(Value::as_str) {
                                Some("move") => {
                                    add_path(
                                        &mut paths,
                                        &mut seen,
                                        &mut complete,
                                        change.get("oldPath"),
                                    );
                                    add_path(
                                        &mut paths,
                                        &mut seen,
                                        &mut complete,
                                        change.get("path"),
                                    );
                                }
                                Some("add" | "delete" | "modify" | "copy") => {
                                    add_path(
                                        &mut paths,
                                        &mut seen,
                                        &mut complete,
                                        change.get("path"),
                                    );
                                }
                                _ => complete = false,
                            }
                        }
                    }
                    Some(_) => complete = false,
                }
            }
        } else if !content.is_null() {
            complete = false;
        }
    }

    if let Some(raw_input) = tool_call.get("rawInput").and_then(Value::as_object) {
        for key in ACP_RAW_INPUT_PATH_KEYS {
            if let Some(val) = raw_input.get(key)
                && !val.is_null()
            {
                add_path(&mut paths, &mut seen, &mut complete, Some(val));
            }
        }
    }

    if complete && paths.len() <= MAX_ACP_CHANGED_PATHS {
        AcpChangedPaths::Known(paths)
    } else {
        AcpChangedPaths::Unknown
    }
}

fn canonical_for_containment(path: &Path) -> Option<PathBuf> {
    let mut candidate = path.to_path_buf();
    let mut missing = Vec::new();
    loop {
        match std::fs::canonicalize(&candidate) {
            Ok(mut base) => {
                for segment in missing.into_iter().rev() {
                    base.push(segment);
                }
                return Some(base);
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
        match std::fs::symlink_metadata(&candidate) {
            Ok(_) => return None,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
        let name = candidate.file_name()?.to_os_string();
        missing.push(name);
        if !candidate.pop() {
            return None;
        }
    }
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn path_within_root(path: &Path, root: &Path) -> bool {
    let canon_path = canonical_for_containment(path);
    let canon_root = canonical_for_containment(root);
    let (Some(p), Some(r)) = (canon_path, canon_root) else {
        return false;
    };
    normalize_lexical(&p).starts_with(normalize_lexical(&r))
}

fn is_read_kind(kind: &str) -> bool {
    matches!(kind, "read" | "search" | "think")
}

/// Evaluates whether an ACP permission request should be auto-allowed, asked, or denied.
pub fn acp_permission_disposition(
    policy: &AcpRuntimePolicy,
    tool_kind: Option<&str>,
    changed_paths: &AcpChangedPaths,
) -> AcpPermissionDisposition {
    if policy.runtime_mode == "full-access"
        && !matches!(
            policy.approval_policy.as_ref().and_then(Value::as_str),
            Some("on-request" | "untrusted")
        )
    {
        return AcpPermissionDisposition::Allow;
    }
    if let Some(kind) = tool_kind
        && is_read_kind(kind)
    {
        return AcpPermissionDisposition::Allow;
    }
    let requires_approval = match &policy.approval_policy {
        Some(Value::String(s)) => s != "never",
        Some(_) => true,
        None => policy.runtime_mode == "approval-required",
    };
    if policy.runtime_mode == "read-only" {
        return if requires_approval {
            AcpPermissionDisposition::Ask
        } else {
            AcpPermissionDisposition::Deny
        };
    }
    if policy.runtime_mode == "auto-accept-edits"
        && matches!(tool_kind, Some("edit" | "delete" | "move"))
        && let AcpChangedPaths::Known(paths) = changed_paths
        && !paths.is_empty()
    {
        let mut roots: Vec<PathBuf> = Vec::new();
        if let Some(cwd) = &policy.cwd
            && !cwd.trim().is_empty()
        {
            roots.push(PathBuf::from(cwd));
        }
        for root in &policy.extra_roots {
            if !root.trim().is_empty() {
                roots.push(PathBuf::from(root));
            }
        }
        let all_inside = !roots.is_empty()
            && paths.iter().all(|raw| {
                let candidate = if Path::new(raw).is_absolute() {
                    PathBuf::from(raw)
                } else if let Some(cwd) = &policy.cwd {
                    Path::new(cwd).join(raw)
                } else {
                    return false;
                };
                roots.iter().any(|root| path_within_root(&candidate, root))
            });
        if all_inside {
            return AcpPermissionDisposition::Allow;
        }
    }
    AcpPermissionDisposition::Ask
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn collects_paths_and_fails_closed_on_unknown_content() {
        let tc = json!({
            "locations": [{ "path": "src/main.rs" }],
            "content": [{ "type": "diff", "path": "src/lib.rs" }],
            "rawInput": { "filePath": "Cargo.toml" }
        });
        assert_eq!(
            acp_changed_paths_of_tool_call(&tc),
            AcpChangedPaths::Known(vec![
                "src/main.rs".into(),
                "src/lib.rs".into(),
                "Cargo.toml".into()
            ])
        );
        let bad = json!({
            "content": [{ "type": "mystery" }]
        });
        assert_eq!(
            acp_changed_paths_of_tool_call(&bad),
            AcpChangedPaths::Unknown
        );
    }

    #[test]
    fn auto_allows_reads_and_full_access() {
        let policy = AcpRuntimePolicy {
            runtime_mode: "approval-required".into(),
            cwd: None,
            approval_policy: None,
            sandbox_policy: None,
            extra_roots: Vec::new(),
        };
        assert_eq!(
            acp_permission_disposition(&policy, Some("read"), &AcpChangedPaths::Known(vec![])),
            AcpPermissionDisposition::Allow
        );
        assert_eq!(
            acp_permission_disposition(&policy, Some("execute"), &AcpChangedPaths::Unknown),
            AcpPermissionDisposition::Ask
        );
    }
}
