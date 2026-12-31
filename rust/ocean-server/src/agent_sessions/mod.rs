//! `agentSessions.scan` and `agentSessions.import` (Claude Code and Codex only).
//! Reads session history only, never sign-in files, and never modifies agents'
//! own folders. Importing the same session twice produces no duplicates.

mod parse;

use std::{
    collections::{HashMap, HashSet},
    fs,
    io::Read as _,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use ocean_orchestrator::{PendingEvent, Plan};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use rusqlite::{Connection, OpenFlags, params};
use serde_json::{Map, Value, json};

use crate::{state::AppState, storage::Store, time};

const MAX_TRANSCRIPTS_PER_SOURCE: usize = 5_000;
const MAX_DISCOVERY_OPERATIONS_PER_SOURCE: usize = MAX_TRANSCRIPTS_PER_SOURCE * 4;
const MAX_METADATA_BYTES_PER_SOURCE: u64 = 64 * 1024 * 1024;
const MAX_METADATA_RECORDS_PER_SOURCE: usize = 100_000;
const MAX_CODEX_PROJECT_ROOT_ROWS: i64 = 100_000;
const RECENT_THREAD_WINDOW_MS: i64 = 30 * 24 * 60 * 60 * 1_000;
const MAX_IMPORT_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_IMPORT_TRANSCRIPTS: usize = 100;
const MAX_GIT_FILE_BYTES: u64 = 1024 * 1024;
const MAX_CODEX_HISTORY_BASE_DEPTH: usize = 64;
const IMPORT_EVENT_PREFIX: &str = "agent-session-import:v2";
const DEFAULT_MODEL_CODEX: &str = "gpt-6.3-astra";
const DEFAULT_MODEL_CLAUDE: &str = "claude-opus-5-6";

/// What JS `encodeURIComponent` leaves unencoded.
const COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'!')
    .remove(b'~')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')');

#[derive(Debug, Clone)]
struct HomeEntry {
    source: &'static str,
    provider_instance_id: String,
    home_path: PathBuf,
}

#[derive(Debug, Clone)]
struct FileIdentity {
    file_path: String,
    size: u64,
    mtime_ms: Option<i64>,
    device: i64,
    inode: Option<String>,
    birthtime_ms: Option<i64>,
}

impl FileIdentity {
    fn from_metadata(file_path: &Path, meta: &fs::Metadata) -> Self {
        let mtime_ms = meta.modified().ok().and_then(system_time_ms);
        let birthtime_ms = meta.created().ok().and_then(system_time_ms);
        let (device, inode) = file_dev_inode(file_path, meta);
        Self {
            file_path: file_path.to_string_lossy().into_owned(),
            size: meta.len(),
            mtime_ms,
            device,
            inode,
            birthtime_ms,
        }
    }

    fn matches_source(&self, source: &Value) -> bool {
        let s_size = source["size"].as_u64();
        let s_mtime = source["mtimeMs"].as_f64().map(|v| v.round() as i64);
        let s_birth = source["birthtimeMs"].as_f64().map(|v| v.round() as i64);
        let s_dev = source["device"].as_i64().unwrap_or(0);
        let s_inode = match source.get("inode") {
            Some(Value::String(s)) => Some(s.clone()),
            Some(Value::Number(n)) => n.as_i64().map(|v| v.to_string()),
            _ => None,
        };
        s_size == Some(self.size)
            && s_mtime == self.mtime_ms
            && s_dev == self.device
            && s_inode == self.inode
            && (self.birthtime_ms.is_none() || s_birth.is_none() || s_birth == self.birthtime_ms)
    }

    fn to_json(
        &self,
        provider: &str,
        provider_instance_id: &str,
        provider_session_id: &str,
    ) -> Value {
        json!({
            "provider": provider,
            "providerInstanceId": provider_instance_id,
            "providerSessionId": provider_session_id,
            "filePath": self.file_path,
            "size": self.size,
            "mtimeMs": self.mtime_ms,
            "device": self.device,
            "inode": self.inode,
            "birthtimeMs": self.birthtime_ms,
        })
    }
}

#[cfg(unix)]
fn file_dev_inode(_path: &Path, meta: &fs::Metadata) -> (i64, Option<String>) {
    use std::os::unix::fs::MetadataExt;
    (meta.dev() as i64, Some(meta.ino().to_string()))
}

#[cfg(windows)]
fn file_dev_inode(_path: &Path, _meta: &fs::Metadata) -> (i64, Option<String>) {
    // Stable fallback identity when inode/dev are unavailable without unsafe Win32 calls.
    (0, None)
}

#[cfg(not(any(unix, windows)))]
fn file_dev_inode(_path: &Path, _meta: &fs::Metadata) -> (i64, Option<String>) {
    (0, None)
}

fn system_time_ms(t: std::time::SystemTime) -> Option<i64> {
    t.duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_millis() as i64)
}

fn now_ms() -> i64 {
    system_time_ms(std::time::SystemTime::now()).unwrap_or(0)
}

fn home_dir() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn expand_home(raw: &str, home: &Path) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
    {
        return home.join(rest);
    }
    PathBuf::from(trimmed)
}

fn normalize_path_for_compare(raw: &str) -> String {
    let mut s = raw.trim().replace('\\', "/");
    while s.len() > 1 && s.ends_with('/') {
        s.pop();
    }
    if cfg!(windows) {
        s = s.to_ascii_lowercase();
    }
    s
}

fn directory_identity(path: &Path) -> String {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    normalize_path_for_compare(&resolved.to_string_lossy())
}

fn is_ocean_owned_path(path: &Path) -> bool {
    let norm = normalize_path_for_compare(&path.to_string_lossy());
    norm.contains("/.ocean/worktrees/")
        || norm.contains("/.ocean/scratch/")
        || norm.contains("/.t3/worktrees/")
}

fn is_scratch_path(path: &Path) -> bool {
    let norm = normalize_path_for_compare(&path.to_string_lossy());
    norm.contains("/scratch/") || norm.ends_with("/scratch")
}

fn resolve_homes(settings: &Value) -> Vec<HomeEntry> {
    let home = home_dir();
    let mut out = Vec::new();
    let empty_map = Map::new();
    let configured = settings["providerInstances"]
        .as_object()
        .unwrap_or(&empty_map);

    for source in ["claudeAgent", "codex"] {
        let mut instances: Vec<(String, &Value)> = Vec::new();
        for (id, cfg) in configured {
            if cfg["driver"].as_str() != Some(source) {
                continue;
            }
            if cfg.get("enabled").and_then(Value::as_bool) == Some(false) {
                continue;
            }
            instances.push((id.clone(), cfg));
        }
        if !configured.contains_key(source) {
            instances.push((source.to_string(), &Value::Null));
        }
        instances.sort_by_key(|(id, _)| if id == source { 0 } else { 1 });

        let mut seen = HashSet::new();
        for (instance_id, cfg) in instances {
            let env_home = |var_name: &str| -> Option<String> {
                if let Some(arr) = cfg.get("environment").and_then(Value::as_array) {
                    for entry in arr.iter().rev() {
                        if entry["name"].as_str() == Some(var_name)
                            && let Some(val) = entry["value"].as_str()
                            && !val.trim().is_empty()
                        {
                            return Some(val.to_string());
                        }
                    }
                }
                std::env::var(var_name)
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            };

            let configured_home = cfg
                .get("config")
                .and_then(|c| c.get("homePath"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());

            let home_path = if source == "claudeAgent" {
                configured_home
                    .map(|p| expand_home(p, &home))
                    .or_else(|| env_home("CLAUDE_CONFIG_DIR").map(|p| expand_home(&p, &home)))
                    .unwrap_or_else(|| home.join(".claude"))
            } else {
                configured_home
                    .map(|p| expand_home(p, &home))
                    .or_else(|| env_home("CODEX_HOME").map(|p| expand_home(&p, &home)))
                    .unwrap_or_else(|| home.join(".codex"))
            };
            let key = format!("{source}\0{}", directory_identity(&home_path));
            if seen.insert(key) {
                out.push(HomeEntry {
                    source,
                    provider_instance_id: instance_id,
                    home_path,
                });
            }
        }
    }
    out
}

#[derive(Debug, Clone)]
struct TranscriptCandidate {
    path: PathBuf,
    mtime_ms: i64,
    source: &'static str,
    provider_instance_id: String,
    home_path: PathBuf,
    identity: FileIdentity,
    project_roots: Vec<String>,
}

fn list_entries(dir: &Path, dirs_only: bool) -> Vec<String> {
    let Ok(read) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for entry in read.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if dirs_only && !file_type.is_dir() {
            continue;
        }
        if !dirs_only && !file_type.is_file() {
            continue;
        }
        if let Some(name) = entry.file_name().to_str() {
            names.push(name.to_string());
        }
    }
    names
}

fn discover_claude(home: &HomeEntry, truncated: &mut bool) -> Vec<TranscriptCandidate> {
    let projects_dir = home.home_path.join("projects");
    let mut ops = 0usize;
    let mut dated: Vec<(String, i64)> = Vec::new();
    for name in list_entries(&projects_dir, true) {
        if ops >= MAX_DISCOVERY_OPERATIONS_PER_SOURCE {
            *truncated = true;
            break;
        }
        ops += 1;
        let mtime = fs::metadata(projects_dir.join(&name))
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(system_time_ms)
            .unwrap_or(0);
        dated.push((name, mtime));
    }
    dated.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let mut out = Vec::new();
    for (dir_name, _) in dated {
        if ops >= MAX_DISCOVERY_OPERATIONS_PER_SOURCE {
            *truncated = true;
            break;
        }
        let dir = projects_dir.join(dir_name);
        ops += 1;
        for name in list_entries(&dir, false) {
            if !name.ends_with(".jsonl") {
                continue;
            }
            if ops >= MAX_DISCOVERY_OPERATIONS_PER_SOURCE {
                *truncated = true;
                break;
            }
            ops += 1;
            let file_path = dir.join(name);
            let Ok(meta) = fs::symlink_metadata(&file_path) else {
                continue;
            };
            if !meta.file_type().is_file() {
                continue;
            }
            let identity = FileIdentity::from_metadata(&file_path, &meta);
            let Some(mtime_ms) = identity.mtime_ms else {
                continue;
            };
            out.push(TranscriptCandidate {
                path: file_path,
                mtime_ms,
                source: "claudeAgent",
                provider_instance_id: home.provider_instance_id.clone(),
                home_path: home.home_path.clone(),
                identity,
                project_roots: Vec::new(),
            });
        }
    }
    out
}

fn read_codex_project_roots(home_path: &Path) -> HashMap<String, Vec<String>> {
    let db_path = home_path.join("state_5.sqlite");
    let Ok(conn) = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return HashMap::new();
    };
    let _ = conn.busy_timeout(std::time::Duration::from_millis(100));
    let Ok(mut stmt) = conn.prepare(
        "SELECT threads.id AS id, project_roots.path AS path
         FROM threads JOIN project_roots ON project_roots.project_id = threads.project_id
         ORDER BY threads.rowid DESC, project_roots.position LIMIT ?1",
    ) else {
        return HashMap::new();
    };
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    if let Ok(rows) = stmt.query_map(params![MAX_CODEX_PROJECT_ROOT_ROWS], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    }) {
        for (id, root) in rows.flatten() {
            if !root.trim().is_empty() {
                map.entry(id).or_default().push(root);
            }
        }
    }
    map
}

fn discover_codex(home: &HomeEntry, truncated: &mut bool) -> Vec<TranscriptCandidate> {
    let sessions_dir = home.home_path.join("sessions");
    let mut ops = 0usize;
    let mut out = Vec::new();
    let mut years = list_entries(&sessions_dir, true);
    years.sort();
    years.reverse();
    'outer: for year in years {
        let y_dir = sessions_dir.join(&year);
        let mut months = list_entries(&y_dir, true);
        months.sort();
        months.reverse();
        for month in months {
            let m_dir = y_dir.join(&month);
            let mut days = list_entries(&m_dir, true);
            days.sort();
            days.reverse();
            for day in days {
                let d_dir = m_dir.join(&day);
                let mut files = list_entries(&d_dir, false);
                files.sort();
                files.reverse();
                for name in files {
                    if !name.starts_with("rollout-")
                        || !(name.ends_with(".jsonl") || name.ends_with(".jsonl.zst"))
                    {
                        continue;
                    }
                    if ops >= MAX_DISCOVERY_OPERATIONS_PER_SOURCE {
                        *truncated = true;
                        break 'outer;
                    }
                    ops += 1;
                    let file_path = d_dir.join(name);
                    let Ok(meta) = fs::symlink_metadata(&file_path) else {
                        continue;
                    };
                    if !meta.file_type().is_file() {
                        continue;
                    }
                    let identity = FileIdentity::from_metadata(&file_path, &meta);
                    let Some(mtime_ms) = identity.mtime_ms else {
                        continue;
                    };
                    out.push(TranscriptCandidate {
                        path: file_path,
                        mtime_ms,
                        source: "codex",
                        provider_instance_id: home.provider_instance_id.clone(),
                        home_path: home.home_path.clone(),
                        identity,
                        project_roots: Vec::new(),
                    });
                }
            }
        }
    }
    let project_roots = read_codex_project_roots(&home.home_path);
    if !project_roots.is_empty() {
        for cand in &mut out {
            if let Some(tid) = parse::codex_thread_id_from_path(&cand.identity.file_path)
                && let Some(roots) = project_roots.get(&tid)
            {
                cand.project_roots = roots.clone();
            }
        }
    }
    out
}

fn parse_gitfile_target(content: &str) -> Option<String> {
    let line = content.lines().find(|l| !l.trim().is_empty())?.trim();
    line.strip_prefix("gitdir:")
        .map(|rest| rest.trim().to_string())
}

fn parse_origin_url(config_text: &str) -> Option<String> {
    let mut in_origin = false;
    for line in config_text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            let header = trimmed[1..trimmed.len() - 1].trim();
            in_origin =
                header == "remote \"origin\"" || header.eq_ignore_ascii_case("remote \"origin\"");
            continue;
        }
        if in_origin
            && let Some((k, v)) = trimmed.split_once('=')
            && k.trim().eq_ignore_ascii_case("url")
        {
            let url = v.trim();
            if !url.is_empty() {
                return Some(url.to_string());
            }
        }
    }
    None
}

fn is_bare_git_config(config_text: &str) -> bool {
    let mut in_core = false;
    for line in config_text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_core = trimmed[1..trimmed.len() - 1]
                .trim()
                .eq_ignore_ascii_case("core");
            continue;
        }
        if in_core
            && let Some((k, v)) = trimmed.split_once('=')
            && k.trim().eq_ignore_ascii_case("bare")
        {
            return v.trim().eq_ignore_ascii_case("true");
        }
    }
    false
}

fn parse_repository_from_remote(remote: &str) -> Option<(String, String)> {
    let trimmed = remote.trim();
    let (host, raw_path) = if let Some(rest) = trimmed.strip_prefix("git@") {
        let (h, p) = rest.split_once(':')?;
        (h.to_ascii_lowercase(), p)
    } else if let Ok(url) = url::Url::parse(trimmed) {
        let host = url.host_str()?.to_ascii_lowercase();
        let path = url.path().trim_start_matches('/');
        if path.is_empty() {
            return None;
        }
        return Some((
            format!("{host}/{}", path.trim_end_matches(".git")),
            path.trim_end_matches(".git").to_string(),
        ));
    } else {
        return None;
    };
    let clean = raw_path.trim_start_matches('/').trim_end_matches(".git");
    if clean.is_empty() {
        return None;
    }
    Some((format!("{host}/{clean}"), clean.to_string()))
}

struct ProjectResolution {
    key: String,
    path: String,
    git: Option<Value>,
    worktree_git_dir: Option<PathBuf>,
}

fn read_git_file(path: &Path) -> Option<String> {
    let file = parse::open_regular_file_nofollow(path).ok()?;
    let meta = file.metadata().ok()?;
    if meta.len() > MAX_GIT_FILE_BYTES {
        return None;
    }
    let mut buf = Vec::new();
    file.take(MAX_GIT_FILE_BYTES + 1)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() as u64 > MAX_GIT_FILE_BYTES {
        return None;
    }
    String::from_utf8(buf).ok()
}

fn resolve_directory_project(dir: &Path) -> Option<ProjectResolution> {
    if is_ocean_owned_path(dir) {
        return None;
    }
    let meta = fs::metadata(dir).ok()?;
    if !meta.is_dir() {
        return None;
    }
    let real = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    if is_ocean_owned_path(&real) {
        return None;
    }
    let dot_git = dir.join(".git");
    if let Ok(git_meta) = fs::symlink_metadata(&dot_git) {
        if git_meta.is_dir() {
            let config = read_git_file(&dot_git.join("config")).unwrap_or_default();
            let git = git_info_from_config(&config);
            return Some(ProjectResolution {
                key: directory_identity(dir),
                path: dir.to_string_lossy().into_owned(),
                git,
                worktree_git_dir: None,
            });
        }
        if git_meta.is_file() {
            let ptr = read_git_file(&dot_git).unwrap_or_default();
            if let Some(target) = parse_gitfile_target(&ptr) {
                let git_dir = dir.join(target);
                let git_dir_str = normalize_path_for_compare(&git_dir.to_string_lossy());
                if git_dir_str.contains("/worktrees/") {
                    let common = read_git_file(&git_dir.join("commondir"))
                        .unwrap_or_default()
                        .trim()
                        .to_string();
                    if !common.is_empty() {
                        let common_dir = git_dir.join(&common);
                        let config = read_git_file(&common_dir.join("config")).unwrap_or_default();
                        let git = git_info_from_config(&config);
                        let main_checkout = if !config.is_empty()
                            && !is_bare_git_config(&config)
                            && common_dir.file_name().and_then(|n| n.to_str()) == Some(".git")
                        {
                            common_dir.parent().map(Path::to_path_buf)
                        } else {
                            None
                        };
                        if let Some(main) = main_checkout
                            && !is_ocean_owned_path(&main)
                            && fs::metadata(&main).is_ok_and(|m| m.is_dir())
                        {
                            return Some(ProjectResolution {
                                key: directory_identity(&main),
                                path: main.to_string_lossy().into_owned(),
                                git,
                                worktree_git_dir: Some(git_dir),
                            });
                        }
                    }
                    return None;
                }
                let config = read_git_file(&git_dir.join("config")).unwrap_or_default();
                let git = git_info_from_config(&config);
                return Some(ProjectResolution {
                    key: directory_identity(dir),
                    path: dir.to_string_lossy().into_owned(),
                    git,
                    worktree_git_dir: None,
                });
            }
        }
    }
    Some(ProjectResolution {
        key: directory_identity(dir),
        path: dir.to_string_lossy().into_owned(),
        git: None,
        worktree_git_dir: None,
    })
}

fn git_info_from_config(config: &str) -> Option<Value> {
    let origin = parse_origin_url(config);
    let parsed = origin.as_deref().and_then(parse_repository_from_remote);
    match parsed {
        Some((remote_key, repo)) => Some(json!({
            "remoteKey": remote_key,
            "repository": repo,
        })),
        None => Some(json!({
            "remoteKey": Value::Null,
            "repository": Value::Null,
        })),
    }
}

fn read_runtime_rows(db_path: &Path) -> Vec<(String, Value)> {
    let Ok(conn) = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return Vec::new();
    };
    let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
    let Ok(mut stmt) = conn.prepare(
        "SELECT thread_id, runtime_payload_json FROM provider_session_runtime ORDER BY last_seen_at ASC, thread_id ASC",
    ) else {
        return Vec::new();
    };
    stmt.query_map([], |row| {
        let tid: String = row.get(0)?;
        let raw: Option<String> = row.get(1)?;
        let payload = raw
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .unwrap_or(Value::Null);
        Ok((tid, payload))
    })
    .ok()
    .map(|rows| rows.flatten().collect())
    .unwrap_or_default()
}

fn read_thread_project_map(db_path: &Path) -> HashMap<String, String> {
    let Ok(conn) = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return HashMap::new();
    };
    let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
    let Ok(mut stmt) = conn.prepare(
        "SELECT thread_id, project_id FROM orchestration_v2_projection_threads WHERE deleted_at IS NULL",
    ) else {
        return HashMap::new();
    };
    stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })
    .ok()
    .map(|rows| rows.flatten().collect())
    .unwrap_or_default()
}

struct TranscriptGroup {
    cwd: String,
    source: &'static str,
    provider_instance_id: String,
    transcripts: Vec<TranscriptCandidate>,
}

fn collect_groups(settings: &Value, db_path: Option<&Path>) -> (Vec<TranscriptGroup>, bool) {
    let homes = resolve_homes(settings);
    let runtime_rows = db_path.map(read_runtime_rows).unwrap_or_default();
    let mut imported_by_file: HashMap<String, Vec<(String, Value)>> = HashMap::new();
    for (_, payload) in runtime_rows {
        let Some(cwd) = payload.get("cwd").and_then(Value::as_str) else {
            continue;
        };
        if let Some(sources) = payload.get("importedTranscripts").and_then(Value::as_array) {
            for src in sources {
                let (Some(inst), Some(fp)) =
                    (src["providerInstanceId"].as_str(), src["filePath"].as_str())
                else {
                    continue;
                };
                imported_by_file
                    .entry(format!("{inst}\0{fp}"))
                    .or_default()
                    .push((cwd.to_string(), src.clone()));
            }
        }
    }

    let mut truncated = false;
    let mut groups: Vec<TranscriptGroup> = Vec::new();
    let home = home_dir();

    for source in ["claudeAgent", "codex"] {
        let mut candidates = Vec::new();
        for entry in homes.iter().filter(|h| h.source == source) {
            if source == "claudeAgent" {
                candidates.extend(discover_claude(entry, &mut truncated));
            } else {
                candidates.extend(discover_codex(entry, &mut truncated));
            }
        }
        candidates.sort_by(|a, b| {
            b.mtime_ms
                .cmp(&a.mtime_ms)
                .then_with(|| b.identity.file_path.cmp(&a.identity.file_path))
        });
        if candidates.len() > MAX_TRANSCRIPTS_PER_SOURCE {
            truncated = true;
            candidates.truncate(MAX_TRANSCRIPTS_PER_SOURCE);
        }

        let mut bytes_remaining = MAX_METADATA_BYTES_PER_SOURCE;
        let mut records_remaining = MAX_METADATA_RECORDS_PER_SOURCE;
        let mut by_key: HashMap<String, usize> = HashMap::new();

        for cand in candidates {
            let cached_cwd = if source == "codex" {
                None
            } else {
                imported_by_file
                    .get(&format!(
                        "{}\0{}",
                        cand.provider_instance_id, cand.identity.file_path
                    ))
                    .and_then(|list| {
                        list.iter().find(|(_, src)| {
                            src["provider"].as_str() == Some(source)
                                && cand.identity.matches_source(src)
                        })
                    })
                    .map(|(cwd, _)| cwd.clone())
            };
            let raw_cwd = match cached_cwd {
                Some(cwd) => cwd,
                None => match parse::read_cwd(
                    source,
                    &cand.path,
                    &mut bytes_remaining,
                    &mut records_remaining,
                    &mut truncated,
                ) {
                    parse::ReadCwdResult::Found(cwd) => cwd,
                    parse::ReadCwdResult::ExcludedSubagent | parse::ReadCwdResult::None => continue,
                },
            };
            let cwd = if let Some(first_root) = cand.project_roots.first() {
                let expanded = expand_home(&raw_cwd, &home);
                if is_scratch_path(&expanded) && !is_ocean_owned_path(&expanded) {
                    first_root.clone()
                } else {
                    raw_cwd
                }
            } else {
                raw_cwd
            };
            let key = format!("{}\0{cwd}", cand.provider_instance_id);
            if let Some(&idx) = by_key.get(&key) {
                groups[idx].transcripts.push(cand);
            } else {
                let idx = groups.len();
                by_key.insert(key, idx);
                groups.push(TranscriptGroup {
                    cwd,
                    source,
                    provider_instance_id: cand.provider_instance_id.clone(),
                    transcripts: vec![cand],
                });
            }
        }
    }

    (groups, truncated)
}

pub(crate) fn scan(state: &AppState) -> Result<Value, Value> {
    let settings = state.settings.snapshot().settings;
    let db_path = state.db_path.as_deref();
    let (groups, truncated) = collect_groups(&settings, db_path);
    let home = home_dir();

    struct Merged {
        path: String,
        sources: Vec<&'static str>,
        thread_count: usize,
        last_active_at_ms: Option<i64>,
        git: Option<Value>,
    }
    let mut merged: HashMap<String, Merged> = HashMap::new();
    for group in groups {
        let TranscriptGroup {
            cwd,
            source,
            transcripts,
            ..
        } = group;
        let expanded = expand_home(&cwd, &home);
        if !expanded.is_absolute() {
            continue;
        }
        let Some(project) = resolve_directory_project(&expanded) else {
            continue;
        };
        let count = if source == "codex" {
            let ids: HashSet<String> = transcripts
                .iter()
                .map(|t| {
                    parse::codex_thread_id_from_path(&t.identity.file_path)
                        .unwrap_or_else(|| t.identity.file_path.clone())
                })
                .collect();
            ids.len()
        } else {
            transcripts.len()
        };
        let newest = transcripts.iter().map(|t| t.mtime_ms).max();
        if let Some(existing) = merged.get_mut(&project.key) {
            if existing.path != existing.path.trim() {
                existing.path = project.path;
            }
            if !existing.sources.contains(&source) {
                existing.sources.push(source);
            }
            existing.thread_count += count;
            existing.last_active_at_ms = match (existing.last_active_at_ms, newest) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            };
        } else {
            merged.insert(
                project.key,
                Merged {
                    path: project.path,
                    sources: vec![source],
                    thread_count: count,
                    last_active_at_ms: newest,
                    git: project.git,
                },
            );
        }
    }

    let mut imported_by_root: HashMap<String, (String, String)> = HashMap::new();
    if let Some(path) = db_path
        && let Ok(store) = Store::open(path)
        && let Ok(projects) = store.read_projects()
    {
        for p in projects {
            let (Some(id), Some(root)) = (p["id"].as_str(), p["workspaceRoot"].as_str()) else {
                continue;
            };
            let expanded = expand_home(root, &home);
            imported_by_root.insert(
                normalize_path_for_compare(&expanded.to_string_lossy()),
                (id.to_string(), root.to_string()),
            );
            imported_by_root.insert(
                directory_identity(&expanded),
                (id.to_string(), root.to_string()),
            );
        }
    }

    let mut candidates: Vec<Value> = Vec::new();
    for (key, entry) in merged {
        let trimmed_ok = entry.path == entry.path.trim();
        let imported = (trimmed_ok
            .then(|| imported_by_root.get(&normalize_path_for_compare(&entry.path)))
            .flatten())
        .or_else(|| imported_by_root.get(&key));
        if !trimmed_ok && imported.is_none() {
            continue;
        }
        let candidate_path = imported.map(|(_, root)| root.clone()).unwrap_or(entry.path);
        let title = Path::new(&candidate_path)
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(&candidate_path)
            .to_string();
        let last_active_at = entry
            .last_active_at_ms
            .map(time::iso_from_millis)
            .map(Value::String)
            .unwrap_or(Value::Null);
        let mut obj = json!({
            "path": candidate_path,
            "title": title,
            "sources": entry.sources,
            "threadCount": entry.thread_count,
            "lastActiveAt": last_active_at,
            "alreadyImported": imported.is_some(),
            "git": entry.git.unwrap_or(Value::Null),
        });
        if let Some((pid, _)) = imported {
            obj["projectId"] = json!(pid);
        }
        candidates.push(obj);
    }

    candidates.sort_by(
        |a, b| match (a["lastActiveAt"].as_str(), b["lastActiveAt"].as_str()) {
            (Some(la), Some(lb)) if la != lb => lb.cmp(la),
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (Some(_), None) => std::cmp::Ordering::Less,
            _ => a["path"]
                .as_str()
                .unwrap_or_default()
                .cmp(b["path"].as_str().unwrap_or_default()),
        },
    );

    let mut result = json!({
        "candidates": candidates,
        "scannedAt": time::now_iso_utc(),
    });
    if truncated {
        result["truncated"] = json!(true);
    }
    Ok(result)
}

fn derive_provider_thread_id(driver: &str, instance_id: &str, native_id: &str) -> String {
    let enc = |s: &str| utf8_percent_encode(s, COMPONENT).to_string();
    format!(
        "provider-thread:provider:{}:provider-instance:{}:native-thread:{}",
        enc(driver),
        enc(instance_id),
        enc(native_id)
    )
}

struct RuntimeRow<'a> {
    thread_id: &'a str,
    driver: &'a str,
    instance_id: &'a str,
    runtime_mode: &'a str,
    last_seen_at: &'a str,
    resume_cursor: &'a Value,
    cwd: &'a str,
}

fn upsert_runtime(conn: &Connection, row: &RuntimeRow<'_>) -> rusqlite::Result<()> {
    let cursor_json = serde_json::to_string(row.resume_cursor).unwrap_or_else(|_| "{}".into());
    let payload_json =
        serde_json::to_string(&json!({ "cwd": row.cwd })).unwrap_or_else(|_| "{}".into());
    conn.execute(
        "INSERT INTO provider_session_runtime (
            thread_id, provider_name, provider_instance_id, adapter_key,
            runtime_mode, status, last_seen_at, resume_cursor_json, runtime_payload_json
         ) VALUES (?1, ?2, ?3, ?4, ?5, 'stopped', ?6, ?7, ?8)
         ON CONFLICT(thread_id) DO NOTHING",
        params![
            row.thread_id,
            row.driver,
            row.instance_id,
            row.driver,
            row.runtime_mode,
            row.last_seen_at,
            cursor_json,
            payload_json,
        ],
    )?;
    Ok(())
}

fn record_imported_transcript(
    conn: &Connection,
    thread_id: &str,
    source: &Value,
) -> rusqlite::Result<()> {
    let src_json = serde_json::to_string(source).unwrap_or_else(|_| "{}".into());
    conn.execute(
        "UPDATE provider_session_runtime
         SET runtime_payload_json = (
           SELECT json_set(
             CASE WHEN json_valid(runtime_payload_json) AND json_type(runtime_payload_json) = 'object'
                  THEN runtime_payload_json ELSE '{}' END,
             '$.importedTranscripts',
             json((
               SELECT json_group_array(json(value))
               FROM (
                 SELECT value FROM json_each(
                   CASE WHEN json_valid(runtime_payload_json)
                             AND json_type(runtime_payload_json, '$.importedTranscripts') = 'array'
                        THEN json_extract(runtime_payload_json, '$.importedTranscripts')
                        ELSE '[]' END
                 )
                 WHERE CASE WHEN type = 'object' THEN
                   json_extract(value, '$.providerInstanceId') IS NOT json_extract(?2, '$.providerInstanceId')
                   OR json_extract(value, '$.filePath') IS NOT json_extract(?2, '$.filePath')
                 ELSE 0 END
                 UNION ALL
                 SELECT ?2 AS value
               )
             ))
           )
         )
         WHERE thread_id = ?1",
        params![thread_id, src_json],
    )?;
    Ok(())
}

fn worktree_branch(git_dir: &Path) -> Option<String> {
    let head = read_git_file(&git_dir.join("HEAD"))?;
    let trimmed = head.trim();
    let branch = trimmed.strip_prefix("ref: refs/heads/")?;
    (branch != ".invalid" && !branch.is_empty()).then(|| branch.to_string())
}

fn index_codex_rollouts(paths: &[PathBuf]) -> HashMap<String, PathBuf> {
    let mut map = HashMap::new();
    for p in paths {
        if let Some(id) = parse::codex_rollout_id_from_path(&p.to_string_lossy()) {
            map.insert(id, p.clone());
        }
    }
    map
}

fn read_codex_history_base(
    records: &[Value],
    rollouts: &HashMap<String, PathBuf>,
    home_path: &Path,
    history_bytes: usize,
    bytes_remaining: &mut u64,
    decompression_bytes_remaining: &mut u64,
) -> Option<Vec<Value>> {
    let mut prefixes: Vec<Vec<Value>> = Vec::new();
    let mut visited: HashSet<String> = HashSet::new();
    let mut cur_bytes = history_bytes;
    let mut archived_cache: Option<HashMap<String, PathBuf>> = None;
    let mut next = parse::codex_history_base(records);

    while let Some((base_id, end_offset)) = next {
        if prefixes.len() >= MAX_CODEX_HISTORY_BASE_DEPTH || !visited.insert(base_id.clone()) {
            return None;
        }
        let path = rollouts.get(&base_id).cloned().or_else(|| {
            let archived = archived_cache.get_or_insert_with(|| {
                let dir = home_path.join("archived_sessions");
                let paths: Vec<PathBuf> = list_entries(&dir, false)
                    .into_iter()
                    .filter(|n| n.starts_with("rollout-"))
                    .map(|n| dir.join(n))
                    .collect();
                index_codex_rollouts(&paths)
            });
            archived.get(&base_id).cloned()
        })?;
        let compressed = parse::is_compressed_transcript(&path);
        let budget = if compressed {
            *decompression_bytes_remaining
        } else {
            *bytes_remaining
        };
        if end_offset > budget {
            return None;
        }
        let meta = fs::symlink_metadata(&path).ok()?;
        if !meta.file_type().is_file() {
            return None;
        }
        if !compressed {
            *bytes_remaining = bytes_remaining.saturating_sub(end_offset);
        }
        let inherited = parse::read_transcript(
            &path,
            "codex",
            meta.len(),
            decompression_bytes_remaining,
            Some((end_offset, cur_bytes)),
        )?;
        cur_bytes = inherited.history_bytes;
        next = parse::codex_history_base(&inherited.records);
        let filtered: Vec<Value> = inherited
            .records
            .into_iter()
            .filter(|r| r["type"] != "session_meta")
            .collect();
        prefixes.push(filtered);
    }
    prefixes.reverse();
    Some(prefixes.into_iter().flatten().collect())
}

fn charge_transcript_slot(
    transcripts_remaining: &mut usize,
    bytes_remaining: &mut u64,
    decompression_bytes_remaining: u64,
    size: u64,
    compressed: bool,
) -> bool {
    if *transcripts_remaining == 0
        || size > parse::MAX_IMPORTED_TRANSCRIPT_BYTES
        || size > *bytes_remaining
        || (compressed && decompression_bytes_remaining == 0)
    {
        return false;
    }
    *transcripts_remaining = transcripts_remaining.saturating_sub(1);
    *bytes_remaining = bytes_remaining.saturating_sub(size);
    true
}

pub(crate) fn import_recent(
    state: &AppState,
    project_id: &str,
    expected_workspace_root: Option<&str>,
) -> Result<Value, Value> {
    let Some(db_path) = state.db_path.as_deref() else {
        return Err(json!({
            "_tag": "AgentSessionScanError",
            "operation": "read-projects",
            "cause": "database unavailable",
        }));
    };
    let store = Store::open(db_path).map_err(|_| {
        json!({
            "_tag": "AgentSessionScanError",
            "operation": "read-projects",
            "cause": "database open failed",
        })
    })?;
    let project_root = store.read_project_workspace_root(project_id).map_err(|_| {
        json!({
            "_tag": "AgentSessionScanError",
            "operation": "read-projects",
            "cause": "project lookup failed",
        })
    })?;
    let Some(workspace_root) = project_root else {
        return Err(json!({
            "_tag": "AgentSessionImportProjectNotFoundError",
            "projectId": project_id,
        }));
    };
    if let Some(expected) = expected_workspace_root
        && normalize_path_for_compare(&workspace_root) != normalize_path_for_compare(expected)
    {
        return Err(json!({
            "_tag": "AgentSessionImportProjectChangedError",
            "projectId": project_id,
        }));
    }

    let settings = state.settings.snapshot().settings;
    let home = home_dir();
    let root_path = expand_home(&workspace_root, &home);
    let real_root = fs::canonicalize(&root_path).unwrap_or_else(|_| root_path.clone());
    if is_ocean_owned_path(&root_path) || is_ocean_owned_path(&real_root) {
        return Ok(json!({ "importedCount": 0, "skippedCount": 0 }));
    }
    let root_id = directory_identity(&root_path);
    let now = now_ms();
    let cutoff = now - RECENT_THREAD_WINDOW_MS;

    // Gather already-imported transcript identities belonging to this project.
    let thread_projects = read_thread_project_map(db_path);
    let mut completed_by_file: HashMap<String, Vec<Value>> = HashMap::new();
    for (tid, payload) in read_runtime_rows(db_path) {
        if thread_projects.get(&tid).map(String::as_str) != Some(project_id) {
            continue;
        }
        if let Some(sources) = payload.get("importedTranscripts").and_then(Value::as_array) {
            for src in sources {
                if let (Some(inst), Some(fp)) =
                    (src["providerInstanceId"].as_str(), src["filePath"].as_str())
                {
                    completed_by_file
                        .entry(format!("{inst}\0{fp}"))
                        .or_default()
                        .push(src.clone());
                }
            }
        }
    }

    let (groups, _) = collect_groups(&settings, Some(db_path));
    let mut codex_rollouts_by_inst: HashMap<String, HashMap<String, PathBuf>> = HashMap::new();
    struct EligibleTranscript {
        cand: TranscriptCandidate,
        worktree: Option<(String, Option<String>)>,
    }
    let mut eligible: Vec<EligibleTranscript> = Vec::new();
    for group in groups {
        let TranscriptGroup {
            cwd,
            source,
            provider_instance_id: inst,
            transcripts,
            ..
        } = group;
        if source == "codex" {
            let entry = codex_rollouts_by_inst.entry(inst.clone()).or_default();
            for t in &transcripts {
                if let Some(rid) = parse::codex_rollout_id_from_path(&t.identity.file_path) {
                    entry.insert(rid, t.path.clone());
                }
            }
        }
        let expanded = expand_home(&cwd, &home);
        if !expanded.is_absolute() {
            continue;
        }
        let same_root = directory_identity(&expanded) == root_id;
        let worktree = if same_root {
            None
        } else {
            let Some(res) = resolve_directory_project(&expanded) else {
                continue;
            };
            if res.key != root_id {
                continue;
            }
            Some((
                expanded.to_string_lossy().into_owned(),
                res.worktree_git_dir.as_deref().and_then(worktree_branch),
            ))
        };
        for t in transcripts {
            if t.mtime_ms < cutoff || t.mtime_ms > now {
                continue;
            }
            eligible.push(EligibleTranscript {
                cand: t,
                worktree: worktree.clone(),
            });
        }
    }
    eligible.sort_by(|a, b| {
        b.cand
            .mtime_ms
            .cmp(&a.cand.mtime_ms)
            .then_with(|| b.cand.identity.file_path.cmp(&a.cand.identity.file_path))
    });

    let mut imported_sessions: HashSet<String> = HashSet::new();
    let mut imported_thread_ids: HashSet<String> = HashSet::new();
    let mut codex_names_cache: HashMap<PathBuf, HashMap<String, String>> = HashMap::new();
    let mut bytes_remaining = MAX_IMPORT_BYTES;
    let mut decompression_bytes_remaining = MAX_IMPORT_BYTES;
    let mut transcripts_remaining = MAX_IMPORT_TRANSCRIPTS;
    let mut imported_count = 0usize;
    let mut skipped_count = 0usize;
    let runtime_mode = "full-access";

    for EligibleTranscript { cand, worktree } in eligible {
        if cand.source == "codex"
            && let Some(tid) = parse::codex_thread_id_from_path(&cand.identity.file_path)
            && imported_sessions.contains(&format!("{}\0{tid}", cand.provider_instance_id))
        {
            continue;
        }
        let file_key = format!("{}\0{}", cand.provider_instance_id, cand.identity.file_path);
        if let Some(done_src) = completed_by_file.get(&file_key).and_then(|list| {
            list.iter().find(|s| {
                s["provider"].as_str() == Some(cand.source) && cand.identity.matches_source(s)
            })
        }) {
            let sid = done_src["providerSessionId"].as_str().unwrap_or_default();
            let skey = format!("{}\0{sid}", cand.provider_instance_id);
            if imported_sessions.insert(skey) {
                let thread_id = format!("import:{}:{sid}", cand.provider_instance_id);
                imported_thread_ids.insert(thread_id);
            }
            continue;
        }
        if !charge_transcript_slot(
            &mut transcripts_remaining,
            &mut bytes_remaining,
            decompression_bytes_remaining,
            cand.identity.size,
            parse::is_compressed_transcript(&cand.path),
        ) {
            skipped_count += 1;
            continue;
        }
        let Some(snapshot) = parse::read_transcript(
            &cand.path,
            cand.source,
            cand.identity.size,
            &mut decompression_bytes_remaining,
            None,
        ) else {
            skipped_count += 1;
            continue;
        };
        if snapshot.cwd.is_none() {
            skipped_count += 1;
            continue;
        }
        let inherited = if cand.source == "codex" {
            let rollouts = codex_rollouts_by_inst
                .get(&cand.provider_instance_id)
                .cloned()
                .unwrap_or_default();
            read_codex_history_base(
                &snapshot.records,
                &rollouts,
                &cand.home_path,
                snapshot.history_bytes,
                &mut bytes_remaining,
                &mut decompression_bytes_remaining,
            )
        } else {
            None
        };
        let combined_records = match &inherited {
            Some(prefix) => {
                let mut v = prefix.clone();
                v.extend(snapshot.records.iter().cloned());
                v
            }
            None => snapshot.records.clone(),
        };
        let fallback_name = cand
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        let fallback_session_id = fallback_name
            .strip_suffix(".jsonl.zst")
            .or_else(|| fallback_name.strip_suffix(".jsonl"))
            .unwrap_or(fallback_name);

        let mut parsed = match parse::parse_records(
            cand.source,
            &cand.provider_instance_id,
            fallback_session_id,
            cand.mtime_ms,
            &combined_records,
            &snapshot.claude_fields,
            snapshot.dropped_message_count,
        ) {
            parse::ParseOutcome::Thread(t) => t,
            parse::ParseOutcome::Empty => {
                if cand.source == "codex" && inherited.is_none() {
                    skipped_count += 1;
                }
                continue;
            }
            parse::ParseOutcome::Skip => {
                skipped_count += 1;
                continue;
            }
        };
        if cand.source == "codex" {
            let names = codex_names_cache
                .entry(cand.home_path.clone())
                .or_insert_with(|| parse::read_codex_thread_names(&cand.home_path));
            if let Some(saved) = names.get(&parsed.provider_session_id) {
                parsed.title = saved.clone();
            }
        }
        if cand.source == "claudeAgent"
            && !parse::is_valid_claude_session_id(&parsed.provider_session_id)
        {
            skipped_count += 1;
            continue;
        }
        let thread_id = format!(
            "import:{}:{}",
            parsed.provider_instance_id, parsed.provider_session_id
        );
        let source_json = cand.identity.to_json(
            parsed.source,
            &parsed.provider_instance_id,
            &parsed.provider_session_id,
        );
        let session_key = format!(
            "{}\0{}",
            parsed.provider_instance_id, parsed.provider_session_id
        );
        if !imported_sessions.insert(session_key) {
            if imported_thread_ids.contains(&thread_id) {
                let _ = run_db_write(state, db_path, {
                    let thread_id = thread_id.clone();
                    let source_json = source_json.clone();
                    move |conn| {
                        let _ = record_imported_transcript(conn, &thread_id, &source_json);
                    }
                });
            }
            continue;
        }

        // Check existing thread row (idempotency & conflict checks).
        let existing = store.read_thread_snapshot(&thread_id).ok().flatten();
        if let Some((_, ref proj)) = existing {
            if proj["thread"]["projectId"].as_str() != Some(project_id) {
                skipped_count += 1;
                continue;
            }
            if proj["thread"]["historyOrigin"].as_str() != Some("v1_import") {
                skipped_count += 1;
                continue;
            }
            if proj["thread"]["deletedAt"].is_null() {
                let stored_msgs = proj["messages"].as_array().cloned().unwrap_or_default();
                let mut same = stored_msgs.len() == parsed.messages.len();
                if same {
                    for (s, m) in stored_msgs.iter().zip(parsed.messages.iter()) {
                        if s["role"].as_str() != Some(m.role)
                            || s["text"].as_str() != Some(m.text.as_str())
                        {
                            same = false;
                            break;
                        }
                    }
                }
                if same {
                    let cwd_val = worktree
                        .as_ref()
                        .map(|(p, _)| p.clone())
                        .unwrap_or_else(|| workspace_root.clone());
                    let resume_cursor = if parsed.source == "claudeAgent" {
                        json!({ "threadId": thread_id, "resume": parsed.provider_session_id })
                    } else {
                        json!({ "threadId": parsed.provider_session_id })
                    };
                    let _ = run_db_write(state, db_path, {
                        let thread_id = thread_id.clone();
                        let driver = parsed.source.to_string();
                        let inst = parsed.provider_instance_id.clone();
                        let updated_at = parsed.updated_at.clone();
                        let source_json = source_json.clone();
                        move |conn| {
                            let _ = upsert_runtime(
                                conn,
                                &RuntimeRow {
                                    thread_id: &thread_id,
                                    driver: &driver,
                                    instance_id: &inst,
                                    runtime_mode,
                                    last_seen_at: &updated_at,
                                    resume_cursor: &resume_cursor,
                                    cwd: &cwd_val,
                                },
                            );
                            let _ = record_imported_transcript(conn, &thread_id, &source_json);
                        }
                    });
                    imported_thread_ids.insert(thread_id);
                    continue;
                }
                skipped_count += 1;
                continue;
            }
        }

        let model = parsed.model.unwrap_or_else(|| {
            if parsed.source == "claudeAgent" {
                DEFAULT_MODEL_CLAUDE.to_string()
            } else {
                DEFAULT_MODEL_CODEX.to_string()
            }
        });
        let provider_thread_id = derive_provider_thread_id(
            parsed.source,
            &parsed.provider_instance_id,
            &parsed.provider_session_id,
        );
        let title = if parsed.title.trim().is_empty() {
            "Untitled thread".to_string()
        } else {
            parsed.title
        };
        let app_thread = json!({
            "createdBy": "system",
            "creationSource": "server",
            "id": thread_id,
            "projectId": project_id,
            "title": title,
            "providerInstanceId": parsed.provider_instance_id,
            "modelSelection": { "instanceId": parsed.provider_instance_id, "model": model },
            "runtimeMode": runtime_mode,
            "interactionMode": "default",
            "branch": worktree.as_ref().and_then(|(_, b)| b.clone()),
            "worktreePath": worktree.as_ref().map(|(p, _)| p.clone()),
            "linkedPullRequest": Value::Null,
            "branchPullRequest": Value::Null,
            "activeProviderThreadId": provider_thread_id,
            "historyOrigin": "v1_import",
            "lineage": {
                "parentThreadId": Value::Null,
                "relationshipToParent": Value::Null,
                "rootThreadId": thread_id,
            },
            "forkedFrom": Value::Null,
            "createdAt": parsed.created_at,
            "updatedAt": parsed.updated_at,
            "archivedAt": Value::Null,
            "settledOverride": "settled",
            "settledAt": parsed.updated_at,
            "unsettledAt": Value::Null,
            "snoozedUntil": Value::Null,
            "snoozedAt": Value::Null,
            "pinnedAt": Value::Null,
            "pinOrderKey": Value::Null,
            "activeOrderKey": Value::Null,
            "lastVisitedAt": Value::Null,
            "deletedAt": Value::Null,
        });
        let provider_thread = json!({
            "id": provider_thread_id,
            "driver": parsed.source,
            "providerInstanceId": parsed.provider_instance_id,
            "providerSessionId": Value::Null,
            "appThreadId": thread_id,
            "ownerNodeId": Value::Null,
            "nativeThreadRef": {
                "driver": parsed.source,
                "nativeId": parsed.provider_session_id,
                "strength": "strong",
            },
            "nativeConversationHeadRef": Value::Null,
            "status": "idle",
            "firstRunOrdinal": Value::Null,
            "lastRunOrdinal": Value::Null,
            "handoffIds": [],
            "forkedFrom": Value::Null,
            "pendingBackgroundTasks": [],
            "createdAt": parsed.created_at,
            "updatedAt": parsed.updated_at,
        });
        let mut events: Vec<PendingEvent> = Vec::new();
        events.push(PendingEvent {
            event_id: format!("{IMPORT_EVENT_PREFIX}:thread:{thread_id}:created"),
            thread_id: thread_id.clone(),
            event_type: "thread.created".to_string(),
            occurred_at: parsed.created_at.clone(),
            payload: app_thread,
            run_id: None,
            node_id: None,
            driver: None,
            provider_instance_id: Some(parsed.provider_instance_id.clone()),
            raw_event_id: None,
            cleanup: None,
        });
        if parsed.omitted_message_count > 0 {
            let word = if parsed.omitted_message_count == 1 {
                "message was"
            } else {
                "messages were"
            };
            let id = format!("{IMPORT_EVENT_PREFIX}:history-truncated:{thread_id}");
            events.push(PendingEvent {
                event_id: id.clone(),
                thread_id: thread_id.clone(),
                event_type: "turn-item.updated".to_string(),
                occurred_at: parsed.created_at.clone(),
                payload: json!({
                    "id": id,
                    "threadId": thread_id,
                    "runId": Value::Null,
                    "nodeId": Value::Null,
                    "providerThreadId": Value::Null,
                    "providerTurnId": Value::Null,
                    "nativeItemRef": Value::Null,
                    "parentItemId": Value::Null,
                    "ordinal": 0,
                    "status": "completed",
                    "title": Value::Null,
                    "startedAt": parsed.created_at,
                    "completedAt": parsed.created_at,
                    "updatedAt": parsed.created_at,
                    "type": "system_notice",
                    "message": format!(
                        "{} earlier {word} not imported. This thread keeps the first user message and the most recent history. The original session transcript is unchanged.",
                        parsed.omitted_message_count
                    ),
                }),
                run_id: None,
                node_id: None,
                driver: None,
                provider_instance_id: None,
                raw_event_id: None,
                cleanup: None,
            });
        }
        for (index, msg) in parsed.messages.iter().enumerate() {
            let suffix = format!("{index:06}");
            let msg_id = format!("{thread_id}:{suffix}");
            let item_id = format!("{IMPORT_EVENT_PREFIX}:turn-item:{thread_id}:{suffix}");
            let created_by = if msg.role == "user" { "user" } else { "agent" };
            events.push(PendingEvent {
                event_id: format!("{IMPORT_EVENT_PREFIX}:message:{thread_id}:{suffix}"),
                thread_id: thread_id.clone(),
                event_type: "message.updated".to_string(),
                occurred_at: msg.created_at.clone(),
                payload: json!({
                    "createdBy": created_by,
                    "creationSource": "server",
                    "id": msg_id,
                    "threadId": thread_id,
                    "runId": Value::Null,
                    "nodeId": Value::Null,
                    "role": msg.role,
                    "text": msg.text,
                    "attachments": [],
                    "streaming": false,
                    "createdAt": msg.created_at,
                    "updatedAt": msg.created_at,
                }),
                run_id: None,
                node_id: None,
                driver: None,
                provider_instance_id: None,
                raw_event_id: None,
                cleanup: None,
            });
            let mut item_payload = json!({
                "id": item_id,
                "threadId": thread_id,
                "runId": Value::Null,
                "nodeId": Value::Null,
                "providerThreadId": Value::Null,
                "providerTurnId": Value::Null,
                "nativeItemRef": Value::Null,
                "parentItemId": Value::Null,
                "ordinal": index + 1,
                "status": "completed",
                "title": Value::Null,
                "startedAt": msg.created_at,
                "completedAt": msg.created_at,
                "updatedAt": msg.created_at,
                "messageId": msg_id,
                "text": msg.text,
            });
            if msg.role == "user" {
                item_payload["createdBy"] = json!("user");
                item_payload["creationSource"] = json!("server");
                item_payload["type"] = json!("user_message");
                item_payload["inputIntent"] = json!("turn_start");
                item_payload["attachments"] = json!([]);
            } else {
                item_payload["type"] = json!("assistant_message");
                item_payload["streaming"] = json!(false);
            }
            events.push(PendingEvent {
                event_id: item_id,
                thread_id: thread_id.clone(),
                event_type: "turn-item.updated".to_string(),
                occurred_at: msg.created_at.clone(),
                payload: item_payload,
                run_id: None,
                node_id: None,
                driver: None,
                provider_instance_id: None,
                raw_event_id: None,
                cleanup: None,
            });
        }
        events.push(PendingEvent {
            event_id: format!("{IMPORT_EVENT_PREFIX}:provider-thread:{provider_thread_id}"),
            thread_id: thread_id.clone(),
            event_type: "provider-thread.updated".to_string(),
            occurred_at: parsed.updated_at.clone(),
            payload: provider_thread,
            run_id: None,
            node_id: None,
            driver: Some(parsed.source.to_string()),
            provider_instance_id: Some(parsed.provider_instance_id.clone()),
            raw_event_id: None,
            cleanup: None,
        });

        let Some(chat) = state.chat.as_ref() else {
            skipped_count += 1;
            continue;
        };
        let plan = Plan {
            events,
            effects: Vec::new(),
            cancel_unsettled_effects: None,
            keep_stored_context_usage: false,
            move_turn_item_to_end: None,
        };
        if chat.writer.write(plan, time::now_iso_utc()).is_err() {
            skipped_count += 1;
            continue;
        }
        let cwd_val = worktree
            .as_ref()
            .map(|(p, _)| p.clone())
            .unwrap_or_else(|| workspace_root.clone());
        let resume_cursor = if parsed.source == "claudeAgent" {
            json!({ "threadId": thread_id, "resume": parsed.provider_session_id })
        } else {
            json!({ "threadId": parsed.provider_session_id })
        };
        let _ = run_db_write(state, db_path, {
            let thread_id = thread_id.clone();
            let driver = parsed.source.to_string();
            let inst = parsed.provider_instance_id.clone();
            let updated_at = parsed.updated_at.clone();
            let source_json = source_json.clone();
            move |conn| {
                let _ = upsert_runtime(
                    conn,
                    &RuntimeRow {
                        thread_id: &thread_id,
                        driver: &driver,
                        instance_id: &inst,
                        runtime_mode,
                        last_seen_at: &updated_at,
                        resume_cursor: &resume_cursor,
                        cwd: &cwd_val,
                    },
                );
                let _ = record_imported_transcript(conn, &thread_id, &source_json);
            }
        });
        imported_thread_ids.insert(thread_id);
        imported_count += 1;
    }

    Ok(json!({
        "importedCount": imported_count,
        "skippedCount": skipped_count,
    }))
}

fn run_db_write<F: FnOnce(&Connection) + Send + 'static>(
    state: &AppState,
    db_path: &Path,
    f: F,
) -> Result<(), ()> {
    if let Some(chat) = state.chat.as_ref() {
        return chat.writer.run(f).map_err(|_| ());
    }
    let conn = Connection::open(db_path).map_err(|_| ())?;
    let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
    f(&conn);
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn rejects_long_codex_history_base_chain() {
        let dir = std::env::temp_dir().join(format!("ocean-chain-test-{}", uuid::Uuid::new_v4()));
        let sessions = dir.join("sessions/2026/12/30");
        fs::create_dir_all(&sessions).unwrap();
        let mut rollouts = HashMap::new();
        let depth = 70usize;
        let ids: Vec<String> = (0..depth)
            .map(|_| uuid::Uuid::new_v4().to_string())
            .collect();
        for (i, id) in ids.iter().enumerate() {
            let path = sessions.join(format!("rollout-2026-12-30T10-00-00-{id}.jsonl"));
            let mut body = String::new();
            if i > 0 {
                let prev = &ids[i - 1];
                let prev_path = sessions.join(format!("rollout-2026-12-30T10-00-00-{prev}.jsonl"));
                let prev_len = fs::metadata(&prev_path).unwrap().len();
                body.push_str(&format!(
                    r#"{{"type":"session_meta","payload":{{"id":"{id}","cwd":"/tmp/p","history_base":{{"thread_id":"{prev}","end_byte_offset":{prev_len}}}}}}}"#
                ));
                body.push('\n');
            } else {
                body.push_str(&format!(
                    r#"{{"type":"session_meta","payload":{{"id":"{id}","cwd":"/tmp/p"}}}}"#
                ));
                body.push('\n');
            }
            body.push_str(&format!(
                r#"{{"type":"event_msg","payload":{{"type":"user_message","message":"msg-{i}"}}}}"#
            ));
            body.push('\n');
            fs::write(&path, body).unwrap();
            rollouts.insert(id.clone(), path);
        }
        let leaf_id = ids.last().unwrap();
        let leaf_path = rollouts.get(leaf_id).unwrap();
        let mut decomp = parse::MAX_IMPORTED_TRANSCRIPT_BYTES;
        let snap = parse::read_transcript(
            leaf_path,
            "codex",
            fs::metadata(leaf_path).unwrap().len(),
            &mut decomp,
            None,
        )
        .unwrap();
        let mut bytes = MAX_IMPORT_BYTES;
        let mut decomp = MAX_IMPORT_BYTES;
        let result = read_codex_history_base(
            &snap.records,
            &rollouts,
            &dir,
            snap.history_bytes,
            &mut bytes,
            &mut decomp,
        );
        let _ = fs::remove_dir_all(&dir);
        assert!(
            result.is_none(),
            "excessively long history_base chain must be rejected"
        );
    }

    #[test]
    fn skipped_files_consume_import_slot_and_budget() {
        let mut slots = 2usize;
        let mut bytes = 100u64;
        assert!(charge_transcript_slot(
            &mut slots, &mut bytes, 50, 20, false
        ));
        assert_eq!(slots, 1);
        assert_eq!(bytes, 80);
        // Compressed files are rejected when decompression budget is exhausted.
        assert!(!charge_transcript_slot(&mut slots, &mut bytes, 0, 10, true));
        assert_eq!(slots, 1);
        assert!(charge_transcript_slot(&mut slots, &mut bytes, 50, 20, true));
        assert_eq!(slots, 0);
        assert!(!charge_transcript_slot(
            &mut slots, &mut bytes, 50, 1, false
        ));
    }

    #[test]
    fn refuses_oversized_dot_git_file() {
        let dir = std::env::temp_dir().join(format!("ocean-gitfile-test-{}", uuid::Uuid::new_v4()));
        let fake_git = dir.join("real-git");
        fs::create_dir_all(&fake_git).unwrap();
        fs::write(
            fake_git.join("config"),
            "[remote \"origin\"]\n\turl = https://github.com/example/repo.git\n",
        )
        .unwrap();
        let repo = dir.join("repo");
        fs::create_dir_all(&repo).unwrap();
        let mut dot_git = fs::File::create(repo.join(".git")).unwrap();
        writeln!(dot_git, "gitdir: {}", fake_git.display()).unwrap();
        let padding = vec![b'#'; 1024 * 1024 + 64];
        dot_git.write_all(&padding).unwrap();
        drop(dot_git);

        let res = resolve_directory_project(&repo);
        let _ = fs::remove_dir_all(&dir);
        let git = res.and_then(|r| r.git);
        assert!(
            git.is_none(),
            "oversized .git file (>1 MiB) must not be read or resolved: {git:?}"
        );
    }
}
