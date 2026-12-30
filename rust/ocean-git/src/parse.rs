use serde::{Deserialize, Serialize};

/// Single constant owning the checkpoint ref namespace. Renaming this prefix
/// changes every checkpoint ref produced or matched by `ocean-git`.
pub const CHECKPOINT_REF_PREFIX: &str = "refs/ocean";

/// Maximum newly created object bytes allowed on a non-initial checkpoint
/// capture (256 MiB). Safety copies before restore bypass this cap.
pub const CHECKPOINT_NEW_OBJECTS_MAX_BYTES: u64 = 256 * 1024 * 1024;

/// Matches `apps/server/src/vcs/gitRefs.ts:branchNameFromHeadRef`.
pub fn branch_name_from_head_ref(value: &str) -> Option<String> {
    let trimmed = value.trim_matches(|c: char| c.is_ascii_whitespace());
    trimmed
        .strip_prefix("refs/heads/")
        .filter(|name| !name.is_empty())
        .map(ToOwned::to_owned)
}

pub fn checkpoint_ref_for_scope(scope: &str, name: &str) -> String {
    let clean_scope = scope.trim_matches('/');
    let clean_name = name.trim_matches('/');
    format!("{CHECKPOINT_REF_PREFIX}/{clean_scope}/{clean_name}")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StatusEntry {
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub orig_path: Option<String>,
    /// Index/worktree status pair (`"M."`, `".M"`, `"MM"`, `"??"`, `"!!"`, etc.).
    pub xy: String,
    pub kind: StatusEntryKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StatusEntryKind {
    Tracked,
    RenameCopy,
    Unmerged,
    Untracked,
    Ignored,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepoStatus {
    pub head_oid: Option<String>,
    pub branch: Option<String>,
    pub unborn: bool,
    pub upstream: Option<String>,
    pub ahead: u32,
    pub behind: u32,
    pub entries: Vec<StatusEntry>,
}

/// Parses `git status --porcelain=v2 --branch --ignored=matching -z`.
pub fn parse_status_porcelain_v2(stdout: &[u8]) -> RepoStatus {
    let mut head_oid = None;
    let mut branch = None;
    let mut unborn = false;
    let mut upstream = None;
    let mut ahead = 0u32;
    let mut behind = 0u32;
    let mut entries = Vec::new();

    let records: Vec<&[u8]> = stdout.split(|&b| b == 0).collect();
    let mut idx = 0usize;
    while idx < records.len() {
        let rec = records[idx];
        idx += 1;
        if rec.is_empty() {
            continue;
        }
        let line = String::from_utf8_lossy(rec);
        if let Some(rest) = line.strip_prefix("# branch.oid ") {
            if rest == "(initial)" {
                head_oid = None;
                unborn = true;
            } else {
                head_oid = Some(rest.to_string());
                unborn = false;
            }
        } else if let Some(rest) = line.strip_prefix("# branch.head ") {
            branch = if rest == "(detached)" {
                None
            } else {
                Some(rest.to_string())
            };
        } else if let Some(rest) = line.strip_prefix("# branch.upstream ") {
            upstream = Some(rest.to_string());
        } else if let Some(rest) = line.strip_prefix("# branch.ab ") {
            for token in rest.split_whitespace() {
                if let Some(n) = token.strip_prefix('+') {
                    ahead = n.parse().unwrap_or(0);
                } else if let Some(n) = token.strip_prefix('-') {
                    behind = n.parse().unwrap_or(0);
                }
            }
        } else if let Some(rest) = line.strip_prefix("1 ") {
            if let Some((xy, path)) = parse_ordinary_entry(rest) {
                entries.push(StatusEntry {
                    path,
                    orig_path: None,
                    xy,
                    kind: StatusEntryKind::Tracked,
                });
            }
        } else if let Some(rest) = line.strip_prefix("2 ") {
            let orig_path = records
                .get(idx)
                .map(|b| String::from_utf8_lossy(b).into_owned());
            if orig_path.is_some() {
                idx += 1;
            }
            if let Some((xy, path)) = parse_rename_entry(rest) {
                entries.push(StatusEntry {
                    path,
                    orig_path,
                    xy,
                    kind: StatusEntryKind::RenameCopy,
                });
            }
        } else if let Some(rest) = line.strip_prefix("u ") {
            if let Some((xy, path)) = parse_unmerged_entry(rest) {
                entries.push(StatusEntry {
                    path,
                    orig_path: None,
                    xy,
                    kind: StatusEntryKind::Unmerged,
                });
            }
        } else if let Some(path) = line.strip_prefix("? ") {
            entries.push(StatusEntry {
                path: path.to_string(),
                orig_path: None,
                xy: "??".to_string(),
                kind: StatusEntryKind::Untracked,
            });
        } else if let Some(path) = line.strip_prefix("! ") {
            entries.push(StatusEntry {
                path: path.to_string(),
                orig_path: None,
                xy: "!!".to_string(),
                kind: StatusEntryKind::Ignored,
            });
        }
    }

    RepoStatus {
        head_oid,
        branch,
        unborn,
        upstream,
        ahead,
        behind,
        entries,
    }
}

fn parse_ordinary_entry(rest: &str) -> Option<(String, String)> {
    // Format: `<XY> <sub> <mH> <mI> <mW> <hH> <hI> <path>` (7 spaces before path).
    let mut parts = rest.splitn(8, ' ');
    let xy = parts.next()?;
    for _ in 0..6 {
        parts.next()?;
    }
    let path = parts.next()?;
    Some((xy.to_string(), path.to_string()))
}

fn parse_rename_entry(rest: &str) -> Option<(String, String)> {
    // Format: `<XY> <sub> <mH> <mI> <mW> <hH> <hI> <Xscore> <path>` (8 spaces before path).
    let mut parts = rest.splitn(9, ' ');
    let xy = parts.next()?;
    for _ in 0..7 {
        parts.next()?;
    }
    let path = parts.next()?;
    Some((xy.to_string(), path.to_string()))
}

fn parse_unmerged_entry(rest: &str) -> Option<(String, String)> {
    // Format: `<XY> <sub> <m1> <m2> <m3> <mW> <h1> <h2> <h3> <path>` (9 spaces before path).
    let mut parts = rest.splitn(10, ' ');
    let xy = parts.next()?;
    for _ in 0..8 {
        parts.next()?;
    }
    let path = parts.next()?;
    Some((xy.to_string(), path.to_string()))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeEntry {
    pub path: String,
    pub head: Option<String>,
    pub branch: Option<String>,
    pub detached: bool,
    pub bare: bool,
    pub locked: bool,
    pub prunable: bool,
}

/// Parses `git worktree list --porcelain -z`.
pub fn parse_worktree_list(stdout: &[u8]) -> Vec<WorktreeEntry> {
    let mut entries = Vec::new();
    let mut current: Option<WorktreeEntry> = None;
    for rec in stdout.split(|&b| b == 0) {
        if rec.is_empty() {
            if let Some(entry) = current.take() {
                entries.push(entry);
            }
            continue;
        }
        let line = String::from_utf8_lossy(rec);
        if let Some(path) = line.strip_prefix("worktree ") {
            if let Some(entry) = current.take() {
                entries.push(entry);
            }
            current = Some(WorktreeEntry {
                path: path.to_string(),
                head: None,
                branch: None,
                detached: false,
                bare: false,
                locked: false,
                prunable: false,
            });
        } else if let Some(entry) = current.as_mut() {
            if let Some(oid) = line.strip_prefix("HEAD ") {
                entry.head = Some(oid.to_string());
            } else if let Some(bref) = line.strip_prefix("branch ") {
                entry.branch = branch_name_from_head_ref(bref).or_else(|| Some(bref.to_string()));
            } else if line == "detached" {
                entry.detached = true;
            } else if line == "bare" {
                entry.bare = true;
            } else if line == "locked" || line.starts_with("locked ") {
                entry.locked = true;
            } else if line == "prunable" || line.starts_with("prunable ") {
                entry.prunable = true;
            }
        }
    }
    if let Some(entry) = current {
        entries.push(entry);
    }
    entries
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NumstatEntry {
    pub path: String,
    pub previous_path: Option<String>,
    pub additions: u64,
    pub deletions: u64,
    pub binary: bool,
}

/// Parses `git diff --numstat -z`.
pub fn parse_numstat_z(stdout: &[u8]) -> Vec<NumstatEntry> {
    let fields: Vec<String> = stdout
        .split(|&b| b == 0)
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .collect();
    let mut out = Vec::new();
    let mut idx = 0usize;
    while idx < fields.len() {
        let field = &fields[idx];
        idx += 1;
        if field.is_empty() {
            continue;
        }
        let mut tab = field.splitn(3, '\t');
        let (Some(add_s), Some(del_s), Some(rest)) = (tab.next(), tab.next(), tab.next()) else {
            continue;
        };
        let (previous_path, path) = if rest.is_empty() {
            let prev = fields.get(idx).cloned();
            let next = fields.get(idx + 1).cloned().unwrap_or_default();
            idx += 2;
            (prev, next)
        } else {
            (None, rest.to_string())
        };
        let binary = add_s == "-" || del_s == "-";
        out.push(NumstatEntry {
            path,
            previous_path,
            additions: if binary {
                0
            } else {
                add_s.parse().unwrap_or(0)
            },
            deletions: if binary {
                0
            } else {
                del_s.parse().unwrap_or(0)
            },
            binary,
        });
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BranchInfo {
    pub name: String,
    pub oid: String,
    pub upstream: Option<String>,
    pub current: bool,
}

/// Parses `git for-each-ref --format=%(refname)%00%(objectname)%00%(upstream)%00%(HEAD)`.
pub fn parse_branches(stdout: &[u8]) -> Vec<BranchInfo> {
    let mut out = Vec::new();
    for line in stdout.split(|&b| b == b'\n') {
        if line.is_empty() {
            continue;
        }
        let parts: Vec<&[u8]> = line.split(|&b| b == 0).collect();
        if parts.len() < 4 {
            continue;
        }
        let refname = String::from_utf8_lossy(parts[0]);
        let Some(name) = branch_name_from_head_ref(&refname) else {
            continue;
        };
        let oid = String::from_utf8_lossy(parts[1]).trim().to_string();
        let up_raw = String::from_utf8_lossy(parts[2]).trim().to_string();
        let upstream = if up_raw.is_empty() {
            None
        } else {
            Some(up_raw)
        };
        let current = parts[3].trim_ascii() == b"*";
        out.push(BranchInfo {
            name,
            oid,
            upstream,
            current,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_unborn_unicode_and_space_status_entries() {
        let raw = b"# branch.oid (initial)\0# branch.head main\0? dir with spaces/caf\xc3\xa9.txt\0! ignored dir/file.log\0";
        let st = parse_status_porcelain_v2(raw);
        assert!(st.unborn);
        assert_eq!(st.branch.as_deref(), Some("main"));
        assert_eq!(st.entries.len(), 2);
        assert_eq!(st.entries[0].path, "dir with spaces/café.txt");
        assert_eq!(st.entries[0].kind, StatusEntryKind::Untracked);
        assert_eq!(st.entries[1].kind, StatusEntryKind::Ignored);
    }

    #[test]
    fn parses_worktree_and_branch_records() {
        let wt_raw = b"worktree C:/repo with spaces\0HEAD abcdef\0branch refs/heads/feat/x\0\0";
        let wts = parse_worktree_list(wt_raw);
        assert_eq!(wts.len(), 1);
        assert_eq!(wts[0].branch.as_deref(), Some("feat/x"));
        assert_eq!(
            checkpoint_ref_for_scope("scope-1", "turn-2"),
            format!("{CHECKPOINT_REF_PREFIX}/scope-1/turn-2")
        );
    }
}
