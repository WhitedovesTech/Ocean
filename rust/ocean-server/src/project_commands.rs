//! `projects.mutate`: Node's `ProjectService` and `planProjectCommand`, on the
//! writer's connection. Each command is planned and committed with its receipt
//! in one transaction.

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex, PoisonError},
};

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};

use crate::{
    favicon::{self, Found},
    node_paths,
    settings::SettingsStore,
    time, workspace_folders,
    writer::WriterHandle,
};

/// Why a project command failed. Only the first two reach the client as text,
/// as in Node; an unported case says so too.
pub(crate) enum ProjectError {
    Refused(String),
    Unsupported(String),
    Failed,
}

impl ProjectError {
    pub(crate) fn message(&self) -> String {
        match self {
            Self::Refused(text) => text.clone(),
            Self::Unsupported(what) => format!("Ocean cannot do this yet: {what}."),
            Self::Failed => "Failed to mutate project.".to_string(),
        }
    }
}

impl From<rusqlite::Error> for ProjectError {
    fn from(error: rusqlite::Error) -> Self {
        eprintln!("project command failed: {error}");
        Self::Failed
    }
}

/// Deletes one thread of a project, with the command id Node gives it.
pub(crate) type DeleteThread<'a> = dyn Fn(Value) -> Result<(), ProjectError> + 'a;

struct Row {
    id: String,
    title: String,
    workspace_root: String,
    model: Value,
    env_mode: Value,
    auto_pull: bool,
    favicon: Value,
    icon: Value,
    scripts: Value,
    folders: Value,
    pinned_at: Value,
    archived_at: Value,
    created_at: String,
    updated_at: String,
    deleted_at: Value,
    custom_title: bool,
}

const COLUMNS: &str = "project_id, title, workspace_root, default_model_selection_json,
    default_thread_env_mode, auto_pull, favicon_path, project_icon_json, scripts_json,
    tracked_folders_json, pinned_at, archived_at, created_at, updated_at, deleted_at,
    has_custom_title";

fn optional(value: Option<String>) -> Value {
    value.map_or(Value::Null, Value::String)
}

fn parsed(value: Option<String>) -> Value {
    value
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(Value::Null)
}

fn read_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
    Ok(Row {
        id: row.get(0)?,
        title: row.get(1)?,
        workspace_root: row.get(2)?,
        model: parsed(row.get(3)?),
        env_mode: optional(row.get(4)?),
        auto_pull: row.get::<_, i64>(5)? != 0,
        favicon: optional(row.get(6)?),
        icon: parsed(row.get(7)?),
        scripts: parsed(row.get(8)?),
        folders: parsed(row.get(9)?),
        pinned_at: optional(row.get(10)?),
        archived_at: optional(row.get(11)?),
        created_at: row.get(12)?,
        updated_at: row.get(13)?,
        deleted_at: optional(row.get(14)?),
        custom_title: row.get::<_, i64>(15)? != 0,
    })
}

fn find(conn: &Connection, id: &str) -> rusqlite::Result<Option<Row>> {
    conn.query_row(
        &format!("SELECT {COLUMNS} FROM projection_projects WHERE project_id = ?1"),
        params![id],
        read_row,
    )
    .optional()
}

fn active(conn: &Connection) -> rusqlite::Result<Vec<Row>> {
    let mut statement = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM projection_projects WHERE deleted_at IS NULL
         ORDER BY created_at, project_id"
    ))?;
    statement.query_map([], read_row)?.collect()
}

/// `normalizeProjectPathForComparison` on the paths this server stores.
fn comparable(path: &str) -> String {
    let trimmed = path.trim();
    let windows = trimmed.starts_with("\\\\")
        || trimmed.starts_with("//")
        || trimmed.as_bytes().get(1) == Some(&b':');
    if !windows {
        let kept = trimmed.trim_end_matches('/');
        return if kept.is_empty() { trimmed } else { kept }.to_string();
    }
    let mut out = trimmed.replace('/', "\\").to_lowercase();
    while out.ends_with('\\') && out.len() > 3 {
        out.pop();
    }
    out
}

pub(crate) fn owner(conn: &Connection, root: &str) -> rusqlite::Result<Option<String>> {
    let rows = active(conn)?;
    let wanted = comparable(root);
    Ok(rows
        .iter()
        .find(|row| row.workspace_root == root)
        .or_else(|| {
            rows.iter()
                .find(|row| comparable(&row.workspace_root) == wanted)
        })
        .map(|row| row.id.clone()))
}

fn is_wsl_share(path: &str) -> bool {
    let lower = path.trim().replace('/', "\\").to_lowercase();
    let Some(rest) = lower.strip_prefix("\\\\") else {
        return false;
    };
    let rest = rest
        .strip_prefix("?\\unc\\")
        .or_else(|| rest.strip_prefix(".\\unc\\"))
        .unwrap_or(rest);
    rest.starts_with("wsl.localhost\\") || rest.starts_with("wsl$\\")
}

/// Whether a folder only holds a repository's metadata and worktrees, which
/// Node refuses as a project (`project/worktreeContainer.ts`). Anything that
/// cannot be established answers false.
fn is_worktree_container(root: &Path) -> bool {
    let Some(target) = fs::read_to_string(root.join(".git")).ok().and_then(|text| {
        let target = text
            .strip_prefix("gitdir: ")?
            .trim_end_matches(['\r', '\n']);
        (!target.is_empty()).then(|| target.to_string())
    }) else {
        return false;
    };
    let real = |path: &Path| crate::path_safety::canonicalize_strip_verbatim(path).ok();
    let (Some(folder), Some(git_dir)) = (real(root), real(&node_paths::resolve(root, &target)))
    else {
        return false;
    };
    let inside = |path: &Path| path != folder && path.starts_with(&folder);
    if !inside(&git_dir) {
        return false;
    }
    let git = |args: &[&str]| {
        ocean_git::run_process_git(
            root,
            args,
            None,
            1_000_000,
            std::time::Duration::from_secs(30),
        )
        .ok()
        .filter(|output| output.code == 0)
        .map(|output| output.stdout_lossy())
    };
    // Initializing Git in a bare container clears core.bare, so it is refused
    // while still bare.
    let Some(bare) = git(&["rev-parse", "--is-bare-repository"]) else {
        return false;
    };
    if bare.trim() != "true"
        && (git(&["rev-parse", "--quiet", "--verify", "HEAD^{commit}"]).is_none()
            || git_dir.join("index").try_exists().unwrap_or(true))
    {
        return false;
    }
    let listed = git(&["worktree", "list", "--porcelain", "-z"]).unwrap_or_default();
    // The first entry is the main worktree.
    listed
        .split('\0')
        .filter_map(|field| field.strip_prefix("worktree "))
        .skip(1)
        .any(|path| real(Path::new(path)).is_some_and(|path| inside(&path)))
}

fn check_plain_folder(root: &Path) -> Result<(), ProjectError> {
    if is_worktree_container(root) {
        return Err(ProjectError::Refused(format!(
            "{} holds a repository's worktrees but is not a checkout itself. Add one of its worktrees as the project instead.",
            root.display()
        )));
    }
    Ok(())
}

fn normalize_root(written: &str, create: bool) -> Result<String, ProjectError> {
    if is_wsl_share(written) && cfg!(windows) {
        return Err(ProjectError::Refused(format!(
            "{written} is inside WSL. Add it to the WSL backend instead of the Windows one."
        )));
    }
    if node_paths::is_network(written) {
        return Err(ProjectError::Unsupported(
            "a project on a network share".to_string(),
        ));
    }
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from)
        .unwrap_or_default();
    let expanded = match written {
        "~" => home.clone(),
        _ => written
            .strip_prefix("~/")
            .or_else(|| written.strip_prefix("~\\"))
            .map_or_else(|| PathBuf::from(written), |rest| home.join(rest)),
    };
    let cwd = std::env::current_dir().map_err(|_| ProjectError::Failed)?;
    let resolved = node_paths::resolve(&cwd, &expanded.to_string_lossy());
    if !resolved.exists() && create {
        fs::create_dir_all(&resolved).map_err(|_| ProjectError::Failed)?;
    }
    if !resolved.is_dir() {
        return Err(ProjectError::Failed);
    }
    check_plain_folder(&resolved)?;
    Ok(resolved.to_string_lossy().into_owned())
}

fn trimmed<'a>(mutation: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    mutation.get(key).and_then(Value::as_str).map(str::trim)
}

/// The folders a project works in after this command, or `None` to leave them.
/// The server finds the repositories inside the project folder itself.
fn planned_folders(
    mutation: &Map<String, Value>,
    root: &str,
    root_changed: bool,
    current: &[Value],
    create: bool,
) -> Result<Option<Value>, ProjectError> {
    let listed = |key: &str| mutation.get(key).and_then(Value::as_array);
    let root = Path::new(root);
    let untracked: Vec<PathBuf> = listed("untrackFolders")
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|path| node_paths::resolve(root, path))
        .collect();
    let tracking = listed("trackFolders").cloned().unwrap_or_default();
    if !create
        && !root_changed
        && mutation.get("trackedFolders").is_none()
        && untracked.is_empty()
        && tracking.is_empty()
    {
        return Ok(None);
    }
    let resolved =
        |folder: &Value| node_paths::resolve(root, folder["path"].as_str().unwrap_or_default());
    // A caller cannot say which folders the server found.
    let given = |folder: &Value| json!({"path": folder["path"], "name": folder["name"]});
    let mut wanted: Vec<Value> = listed("trackedFolders").map_or_else(
        || {
            current
                .iter()
                .filter(|folder| folder["discovered"] != true)
                .cloned()
                .collect()
        },
        |listed| listed.iter().map(given).collect(),
    );
    wanted.retain(|folder| !untracked.contains(&resolved(folder)));
    let added: Vec<Value> = tracking
        .into_iter()
        .filter(|folder| !wanted.iter().any(|kept| resolved(kept) == resolved(folder)))
        .collect();
    wanted.extend(added.iter().map(given));
    let added = workspace_folders::normalize_added(root, &wanted, current)
        .map_err(ProjectError::Refused)?;
    let found = workspace_folders::discover(root);
    Ok(Some(Value::Array(workspace_folders::merge(found, &added))))
}

/// Node keeps a project's found repositories in step with the disk when the
/// project is read, at most this often.
const FOLDER_SYNC_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

pub(crate) fn sync_folders(writer: &WriterHandle, project: &str) {
    static SYNCED: LazyLock<Mutex<HashMap<String, std::time::Instant>>> =
        LazyLock::new(Default::default);
    {
        let mut synced = SYNCED.lock().unwrap_or_else(PoisonError::into_inner);
        if synced
            .get(project)
            .is_some_and(|at| at.elapsed() < FOLDER_SYNC_INTERVAL)
        {
            return;
        }
        synced.insert(project.to_string(), std::time::Instant::now());
    }
    let Ok(Some(row)) = read(writer, project) else {
        return;
    };
    if !row.deleted_at.is_null() {
        return;
    }
    let current = row.folders.as_array().cloned().unwrap_or_default();
    let found = workspace_folders::discover(Path::new(&row.workspace_root));
    let folders = Value::Array(workspace_folders::merge(found, &current));
    if folders == Value::Array(current) {
        return;
    }
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis());
    let saved = commit(
        writer,
        Commit {
            command_id: format!("project-folders:{}:{millis}", row.id),
            command: "project.meta.update",
            id: row.id.clone(),
            mutation: Map::new(),
            root: None,
            folders: Some(folders),
        },
    );
    if saved.is_err() {
        eprintln!("keeping a project's folders in step failed");
    }
}

fn valid_script_id(id: &str) -> bool {
    (1..=24).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        && !id.starts_with('-')
}

/// Why a script id that is new to the project is refused.
fn invalid_script(scripts: &Value, known: &Value) -> Option<String> {
    let ids = |value: &Value| -> Vec<String> {
        value
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|script| script["id"].as_str().map(|id| id.trim().to_string()))
            .collect()
    };
    let known = ids(known);
    ids(scripts)
        .iter()
        .find(|id| !known.contains(id) && !valid_script_id(id))
        .map(|id| {
            format!(
                "Script IDs must be 1-24 lowercase letters, digits or hyphens, starting with a \
                 letter or digit (got {} characters).",
                id.encode_utf16().count()
            )
        })
}

/// An event's type and payload, or the rejection Node would record.
type Planned = Result<(&'static str, Value), Value>;

fn plan(
    conn: &Connection,
    command: &str,
    id: &str,
    mutation: &Map<String, Value>,
    root: Option<&str>,
    now: &str,
) -> Result<Planned, ProjectError> {
    let existing = find(conn, id)?;
    let invariant = |detail: String| {
        Ok(Err(json!({
            "_tag": "ProjectCommandInvariantError",
            "commandType": command,
            "detail": detail,
        })))
    };
    let missing = || {
        Ok(Err(json!({
            "_tag": "ProjectCommandMissingProjectError",
            "commandType": command,
            "projectId": id,
        })))
    };
    let conflict = |conn: &Connection, root: &str| -> rusqlite::Result<Option<Value>> {
        Ok(owner(conn, root)?.filter(|other| other != id).map(|other| {
            json!({
                "_tag": "ProjectWorkspaceConflictError",
                "workspaceRoot": root,
                "conflictingProjectId": other,
            })
        }))
    };
    let live = existing.as_ref().filter(|row| row.deleted_at.is_null());
    match command {
        "project.create" => {
            if existing.is_some() {
                return invariant(format!(
                    "Project '{id}' already exists and cannot be created twice."
                ));
            }
            let scripts = mutation.get("scripts").cloned().unwrap_or(json!([]));
            if let Some(detail) = invalid_script(&scripts, &json!([])) {
                return invariant(detail);
            }
            let root = root.ok_or(ProjectError::Failed)?;
            if let Some(refusal) = conflict(conn, root)? {
                return Ok(Err(refusal));
            }
            Ok(Ok((
                "project.created",
                json!({
                    "projectId": id,
                    "title": trimmed(mutation, "title"),
                    "workspaceRoot": root,
                    "defaultModelSelection": mutation.get("defaultModelSelection"),
                    "faviconPath": null,
                    "projectIcon": null,
                    "scripts": scripts,
                    "createdAt": now,
                    "updatedAt": now,
                }),
            )))
        }
        "project.meta.update" => {
            let Some(row) = live else { return missing() };
            if let Some(icon) = mutation.get("projectIcon")
                && icon["kind"] == "monogram"
                && let Some(text) = icon["text"].as_str()
                && text.chars().count() > 2
            {
                if text.is_ascii() {
                    return invariant(
                        "Project monograms must contain at most two characters.".to_string(),
                    );
                }
                return Err(ProjectError::Unsupported(
                    "a monogram of more than two code points".to_string(),
                ));
            }
            if let Some(scripts) = mutation.get("scripts")
                && let Some(detail) = invalid_script(scripts, &row.scripts)
            {
                return invariant(detail);
            }
            let mut payload = Map::new();
            payload.insert("projectId".into(), json!(id));
            if let Some(title) = trimmed(mutation, "title") {
                payload.insert("title".into(), json!(title));
            }
            if let Some(root) = root.filter(|root| *root != row.workspace_root) {
                if let Some(refusal) = conflict(conn, root)? {
                    return Ok(Err(refusal));
                }
                payload.insert("workspaceRoot".into(), json!(root));
            }
            for key in [
                "defaultModelSelection",
                "defaultThreadEnvMode",
                "autoPull",
                "faviconPath",
                "projectIcon",
                "scripts",
            ] {
                if let Some(value) = mutation.get(key) {
                    payload.insert(key.into(), value.clone());
                }
            }
            // Repeating a pin or archive keeps the original time.
            for (key, stored, field) in [
                ("pinned", &row.pinned_at, "pinnedAt"),
                ("archived", &row.archived_at, "archivedAt"),
            ] {
                if let Some(on) = mutation.get(key).and_then(Value::as_bool) {
                    let at = match (on, stored.is_null()) {
                        (false, _) => Value::Null,
                        (true, true) => json!(now),
                        (true, false) => stored.clone(),
                    };
                    payload.insert(field.into(), at);
                }
            }
            payload.insert("updatedAt".into(), json!(now));
            Ok(Ok(("project.meta-updated", Value::Object(payload))))
        }
        _ => {
            if live.is_none() {
                return missing();
            }
            Ok(Ok((
                "project.deleted",
                json!({ "projectId": id, "deletedAt": now }),
            )))
        }
    }
}

fn json_text(value: &Value) -> Option<String> {
    (!value.is_null()).then(|| value.to_string())
}

/// `ProjectStore.apply`.
fn apply(conn: &Connection, kind: &str, payload: &Value) -> rusqlite::Result<()> {
    let id = payload["projectId"].as_str().unwrap_or_default();
    let text = |value: &Value| value.as_str().map(String::from);
    let mut row = if kind == "project.created" {
        Row {
            id: id.to_string(),
            title: text(&payload["title"]).unwrap_or_default(),
            workspace_root: text(&payload["workspaceRoot"]).unwrap_or_default(),
            model: payload["defaultModelSelection"].clone(),
            env_mode: Value::Null,
            auto_pull: false,
            favicon: Value::Null,
            icon: Value::Null,
            scripts: payload["scripts"].clone(),
            folders: payload
                .get("trackedFolders")
                .cloned()
                .unwrap_or_else(|| json!([])),
            pinned_at: Value::Null,
            archived_at: Value::Null,
            created_at: text(&payload["createdAt"]).unwrap_or_default(),
            updated_at: String::new(),
            deleted_at: Value::Null,
            custom_title: false,
        }
    } else {
        match find(conn, id)? {
            Some(row) => row,
            None => return Ok(()),
        }
    };
    if kind == "project.deleted" {
        row.deleted_at = payload["deletedAt"].clone();
        row.updated_at = text(&payload["deletedAt"]).unwrap_or_default();
    } else {
        row.updated_at = text(&payload["updatedAt"]).unwrap_or_default();
    }
    if kind == "project.meta-updated" {
        if let Some(title) = text(&payload["title"]) {
            row.title = title;
            row.custom_title = true;
        }
        if let Some(root) = text(&payload["workspaceRoot"]) {
            row.workspace_root = root;
        }
        if let Some(on) = payload["autoPull"].as_bool() {
            row.auto_pull = on;
        }
        if let Some(folders) = payload.get("trackedFolders") {
            row.folders = folders.clone();
        }
        for (key, field) in [
            ("defaultModelSelection", &mut row.model),
            ("defaultThreadEnvMode", &mut row.env_mode),
            ("faviconPath", &mut row.favicon),
            ("projectIcon", &mut row.icon),
            ("scripts", &mut row.scripts),
            ("pinnedAt", &mut row.pinned_at),
            ("archivedAt", &mut row.archived_at),
        ] {
            if let Some(value) = payload.get(key) {
                *field = value.clone();
            }
        }
    }
    conn.execute(
        &format!(
            "INSERT OR REPLACE INTO projection_projects ({COLUMNS})
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)"
        ),
        params![
            row.id,
            row.title,
            row.workspace_root,
            json_text(&row.model),
            row.env_mode.as_str(),
            i64::from(row.auto_pull),
            row.favicon.as_str(),
            json_text(&row.icon),
            row.scripts.to_string(),
            row.folders.to_string(),
            row.pinned_at.as_str(),
            row.archived_at.as_str(),
            row.created_at,
            row.updated_at,
            row.deleted_at.as_str(),
            i64::from(row.custom_title),
        ],
    )?;
    Ok(())
}

struct Receipt {
    kind: String,
    project: String,
    command: String,
    status: String,
    error: Option<String>,
}

fn receipt(conn: &Connection, command_id: &str) -> rusqlite::Result<Option<Receipt>> {
    conn.query_row(
        "SELECT aggregate_kind, aggregate_id, command_type, status, error
         FROM orchestration_command_receipts WHERE command_id = ?1",
        params![command_id],
        |row| {
            Ok(Receipt {
                kind: row.get(0)?,
                project: row.get(1)?,
                command: row.get(2)?,
                status: row.get(3)?,
                error: row.get(4)?,
            })
        },
    )
    .optional()
}

fn outcome(receipt: &Receipt, id: &str, command: &str) -> Result<(), ProjectError> {
    if receipt.kind != "project" || receipt.project != id || receipt.command != command {
        return Err(ProjectError::Failed);
    }
    if receipt.status == "accepted" {
        return Ok(());
    }
    let rejection: Value = receipt
        .error
        .as_deref()
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or_default();
    if rejection["_tag"] == "ProjectCommandInvariantError" {
        return Err(ProjectError::Refused(
            rejection["detail"].as_str().unwrap_or_default().to_string(),
        ));
    }
    Err(ProjectError::Failed)
}

fn receipted(writer: &WriterHandle, command_id: &str) -> Result<bool, ProjectError> {
    let command_id = command_id.to_string();
    Ok(writer
        .run(move |conn| receipt(conn, &command_id))
        .map_err(|_| ProjectError::Failed)??
        .is_some())
}

struct Commit {
    command_id: String,
    command: &'static str,
    id: String,
    mutation: Map<String, Value>,
    root: Option<String>,
    folders: Option<Value>,
}

fn commit_in(conn: &Connection, commit: &Commit) -> Result<(), ProjectError> {
    if let Some(found) = receipt(conn, &commit.command_id)? {
        return outcome(&found, &commit.id, commit.command);
    }
    let now = time::now_iso_utc();
    let mut planned = plan(
        conn,
        commit.command,
        &commit.id,
        &commit.mutation,
        commit.root.as_deref(),
        &now,
    )?;
    if let (Ok((_, payload)), Some(folders)) = (&mut planned, &commit.folders) {
        payload["trackedFolders"] = folders.clone();
    }
    let (status, error, sequence) = match &planned {
        Ok((kind, payload)) => {
            let event_id = format!(
                "event:{}",
                crate::auth::random_uuid_v4().map_err(|_| ProjectError::Failed)?
            );
            let sequence: i64 = conn.query_row(
                "INSERT INTO orchestration_events (
                    event_id, aggregate_kind, stream_id, stream_version, event_type, occurred_at,
                    command_id, causation_event_id, correlation_id, actor_kind, payload_json,
                    metadata_json, application_event_version
                 ) VALUES (
                    ?1, 'project', ?2,
                    COALESCE((SELECT MAX(stream_version) + 1 FROM orchestration_events
                              WHERE aggregate_kind = 'project' AND stream_id = ?2), 0),
                    ?3, ?4, ?5, NULL, ?5, ?6, ?7, '{}', 2
                 ) RETURNING sequence",
                params![
                    event_id,
                    commit.id,
                    kind,
                    now,
                    commit.command_id,
                    if commit.command_id.starts_with("server:") {
                        "server"
                    } else {
                        "client"
                    },
                    payload.to_string(),
                ],
                |row| row.get(0),
            )?;
            apply(conn, kind, payload)?;
            ("accepted", None, sequence)
        }
        Err(rejection) => {
            let sequence: i64 = conn.query_row(
                "SELECT COALESCE(MAX(sequence), 0) FROM orchestration_events
                 WHERE aggregate_kind = 'project'
                    OR (application_event_version = 2 AND aggregate_kind = 'thread')",
                [],
                |row| row.get(0),
            )?;
            ("rejected", Some(rejection.to_string()), sequence)
        }
    };
    conn.execute(
        "INSERT INTO orchestration_command_receipts (
            command_id, aggregate_kind, aggregate_id, accepted_at, result_sequence, status, error,
            command_type
         ) VALUES (?1, 'project', ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            commit.command_id,
            commit.id,
            now,
            sequence,
            status,
            error,
            commit.command
        ],
    )?;
    outcome(
        &Receipt {
            kind: "project".to_string(),
            project: commit.id.clone(),
            command: commit.command.to_string(),
            status: status.to_string(),
            error,
        },
        &commit.id,
        commit.command,
    )
}

fn commit(writer: &WriterHandle, commit: Commit) -> Result<(), ProjectError> {
    writer
        .run(move |conn| {
            conn.execute_batch("BEGIN IMMEDIATE;")?;
            let result = commit_in(conn, &commit);
            // A rejection is recorded, so it commits like an acceptance.
            let recorded = matches!(result, Ok(()))
                || receipt(conn, &commit.command_id).is_ok_and(|found| found.is_some());
            if recorded {
                conn.execute_batch("COMMIT;")?;
            } else {
                conn.execute_batch("ROLLBACK;")?;
            }
            result
        })
        .map_err(|_| ProjectError::Failed)?
}

fn threads_of(conn: &Connection, project: &str) -> rusqlite::Result<Vec<Value>> {
    let mut statement = conn.prepare(
        "SELECT payload_json FROM orchestration_v2_projection_threads
         WHERE project_id = ?1 AND deleted_at IS NULL
         ORDER BY created_at DESC",
    )?;
    let rows = statement.query_map(params![project], |row| row.get::<_, String>(0))?;
    rows.map(|row| Ok(parsed(Some(row?)))).collect()
}

/// Deletes the project's threads before the project, so a failure can be tried
/// again.
fn delete_threads(
    writer: &WriterHandle,
    mutation: &Map<String, Value>,
    command_id: &str,
    id: &str,
    delete_thread: &DeleteThread<'_>,
) -> Result<(), ProjectError> {
    let project = id.to_string();
    let threads = writer
        .run(move |conn| threads_of(conn, &project))
        .map_err(|_| ProjectError::Failed)??;
    if !threads.is_empty() && mutation.get("force") != Some(&Value::Bool(true)) {
        return Err(ProjectError::Refused(format!("Project {id} is not empty.")));
    }
    if let (Some(expected), Some(since)) = (
        mutation.get("expectedThreadIds").and_then(Value::as_array),
        mutation.get("snapshotSequence").and_then(Value::as_i64),
    ) {
        for thread in &threads {
            let lineage = &thread["lineage"];
            let listed = lineage["relationshipToParent"] != "subagent"
                && lineage["sideChat"] != true
                && lineage["workflowStep"] != true;
            if !listed || expected.contains(&thread["id"]) {
                continue;
            }
            let thread_id = thread["id"].as_str().unwrap_or_default().to_string();
            let latest = writer
                .run(move |conn| {
                    conn.query_row(
                        "SELECT COALESCE(MAX(sequence), 0) FROM orchestration_events
                         WHERE aggregate_kind = 'thread' AND stream_id = ?1",
                        params![thread_id],
                        |row| row.get::<_, i64>(0),
                    )
                })
                .map_err(|_| ProjectError::Failed)??;
            if latest > since {
                return Err(ProjectError::Refused(
                    "The project has new threads since removal was confirmed. Review them and try \
                     again."
                        .to_string(),
                ));
            }
        }
    }
    for thread in &threads {
        let Some(thread_id) = thread["id"].as_str() else {
            return Err(ProjectError::Failed);
        };
        delete_thread(json!({
            "type": "thread.delete",
            "commandId": format!("{command_id}:delete-thread:{thread_id}"),
            "threadId": thread_id,
        }))?;
    }
    Ok(())
}

/// Once project settings are folded, project defaults resolve from Settings.
fn save_settings(
    settings: &SettingsStore,
    id: &str,
    mutation: &Map<String, Value>,
) -> Result<(), ProjectError> {
    let fields = [
        ("scripts", "defaultProjectScripts"),
        ("defaultModelSelection", "defaultModelSelection"),
        ("defaultThreadEnvMode", "defaultThreadEnvMode"),
        ("autoPull", "defaultAutoPull"),
    ];
    let mut changes = Vec::new();
    for (given, stored) in fields {
        if let Some(value) = mutation.get(given) {
            changes.push((stored, value.clone()));
        }
    }
    if changes.is_empty() {
        return Ok(());
    }
    settings
        .update_project_overrides(id, |entry| {
            for (name, value) in changes {
                // A cleared project default inherits the machine's setting again.
                if value.is_null() {
                    entry.remove(name);
                } else {
                    entry.insert(name.to_string(), value);
                }
            }
        })
        .map_err(|error| {
            eprintln!("saving project settings failed: {error}");
            ProjectError::Failed
        })
}

/// The chosen icon, else the one found in a live project's folder.
fn favicon_of(row: &Row) -> Value {
    if !row.favicon.is_null() || !row.deleted_at.is_null() {
        return row.favicon.clone();
    }
    let root = Path::new(&row.workspace_root);
    let Ok(Some(real)) = node_paths::real_path(root) else {
        return Value::Null;
    };
    match favicon::find(&real, None) {
        Ok(Found::InProject { relative }) => {
            Value::String(root.join(relative).to_string_lossy().into_owned())
        }
        _ => Value::Null,
    }
}

fn view(row: &Row) -> Value {
    json!({
        "id": row.id,
        "title": row.title,
        "workspaceRoot": row.workspace_root,
        "repositoryIdentity": null,
        "faviconPath": favicon_of(row),
        "defaultModelSelection": row.model,
        "defaultThreadEnvMode": row.env_mode,
        "autoPull": row.auto_pull,
        "projectIcon": row.icon,
        "scripts": row.scripts,
        "trackedFolders": row.folders,
        "pinnedAt": row.pinned_at,
        "archivedAt": row.archived_at,
        "createdAt": row.created_at,
        "updatedAt": row.updated_at,
        "deletedAt": row.deleted_at,
    })
}

/// One that is not deleted, as `projects.mutate` answers it.
pub(crate) fn one(writer: &WriterHandle, id: &str) -> Result<Option<Value>, ProjectError> {
    Ok(read(writer, id)?
        .filter(|row| row.deleted_at.is_null())
        .map(|row| view(&row)))
}

/// Every project that is not deleted, oldest first.
pub(crate) fn listed(writer: &WriterHandle) -> Result<Vec<Value>, ProjectError> {
    Ok(writer
        .run(active)
        .map_err(|_| ProjectError::Failed)??
        .iter()
        .map(view)
        .collect())
}

fn read(writer: &WriterHandle, id: &str) -> Result<Option<Row>, ProjectError> {
    let project = id.to_string();
    Ok(writer
        .run(move |conn| find(conn, &project))
        .map_err(|_| ProjectError::Failed)??)
}

fn named(value: &Value) -> bool {
    value.as_str().is_some_and(|text| !text.trim().is_empty())
}

fn color(value: &Value) -> bool {
    value.as_str().is_some_and(|color| {
        "gray red orange amber yellow lime green emerald teal cyan sky blue indigo violet purple \
         fuchsia pink rose"
            .split(' ')
            .any(|known| known == color)
    })
}

fn is_icon(icon: &Value) -> bool {
    icon.is_null()
        || match icon["kind"].as_str() {
            Some("lucide") => named(&icon["name"]) && color(&icon["color"]),
            Some("emoji") => named(&icon["emoji"]),
            Some("monogram") => named(&icon["text"]) && color(&icon["color"]),
            _ => false,
        }
}

fn is_script(script: &Value) -> bool {
    ["id", "name", "command"]
        .iter()
        .all(|key| named(&script[*key]))
        && matches!(
            script["icon"].as_str(),
            Some("play" | "test" | "lint" | "configure" | "build" | "debug")
        )
        && script["runOnWorktreeCreate"].is_boolean()
}

fn is_field(key: &str, value: &Value) -> bool {
    match key {
        "commandId" | "projectId" | "title" | "workspaceRoot" => named(value),
        "scripts" => value
            .as_array()
            .is_some_and(|scripts| scripts.iter().all(is_script)),
        "projectIcon" => is_icon(value),
        "trackedFolders" | "trackFolders" => value.as_array().is_some_and(|folders| {
            folders.len() <= workspace_folders::MAX_TRACKED
                && folders.iter().all(|folder| {
                    named(&folder["path"])
                        && named(&folder["name"])
                        && folder["name"]
                            .as_str()
                            .is_some_and(|name| name.trim().encode_utf16().count() <= 128)
                })
        }),
        "untrackFolders" => value
            .as_array()
            .is_some_and(|paths| paths.iter().all(named)),
        "faviconPath" => value.is_null() || named(value),
        "defaultModelSelection" => {
            value.is_null() || (named(&value["instanceId"]) && named(&value["model"]))
        }
        "defaultThreadEnvMode" => {
            value.is_null() || matches!(value.as_str(), Some("local" | "worktree"))
        }
        "pinned" | "archived" | "autoPull" | "force" | "createWorkspaceRootIfMissing" => {
            value.is_boolean()
        }
        _ => true,
    }
}

/// Whether a payload is a `ProjectMutation` at all; one that is not is a defect.
pub(crate) fn is_mutation(payload: &Value) -> bool {
    let Some(fields) = payload.as_object() else {
        return false;
    };
    let required: &[&str] = match payload["type"].as_str() {
        Some("project.create") => &["commandId", "projectId", "title", "workspaceRoot"],
        Some("project.update" | "project.delete") => &["commandId", "projectId"],
        _ => return false,
    };
    required.iter().all(|key| fields.contains_key(*key))
        && fields.iter().all(|(key, value)| is_field(key, value))
}

pub(crate) fn mutate(
    writer: &WriterHandle,
    settings: &SettingsStore,
    mutation: &Value,
    delete_thread: &DeleteThread<'_>,
) -> Result<Value, ProjectError> {
    let Some(mutation) = mutation.as_object() else {
        return Err(ProjectError::Failed);
    };
    let command_id = trimmed(mutation, "commandId")
        .unwrap_or_default()
        .to_string();
    let id = trimmed(mutation, "projectId")
        .unwrap_or_default()
        .to_string();
    let existing = read(writer, &id)?;
    let mut planned = mutation.clone();
    let (command, root) = match trimmed(mutation, "type") {
        Some("project.create") => {
            let create = mutation.get("createWorkspaceRootIfMissing") == Some(&Value::Bool(true));
            let written = trimmed(mutation, "workspaceRoot").unwrap_or_default();
            // A repeat answers from its receipt, whatever the folder is now.
            ("project.create", Some(normalize_root(written, create)?))
        }
        Some("project.update") => {
            let Some(row) = existing.as_ref().filter(|row| row.deleted_at.is_null()) else {
                return Err(ProjectError::Failed);
            };
            let root = match trimmed(mutation, "workspaceRoot") {
                Some(written) if written != row.workspace_root => {
                    Some(normalize_root(written, false)?)
                }
                _ => None,
            };
            ("project.meta.update", root)
        }
        _ => {
            let Some(row) = existing.as_ref() else {
                return Err(ProjectError::Failed);
            };
            if row.deleted_at.is_null() {
                delete_threads(writer, mutation, &command_id, &id, delete_thread)?;
            }
            planned = Map::new();
            ("project.delete", None)
        }
    };
    let current = existing
        .as_ref()
        .and_then(|row| row.folders.as_array().cloned())
        .unwrap_or_default();
    // A repeat answers from its receipt, so the disk is not read for it.
    let folders = if command == "project.delete" || receipted(writer, &command_id)? {
        None
    } else {
        let folder = root
            .clone()
            .or_else(|| existing.as_ref().map(|row| row.workspace_root.clone()))
            .unwrap_or_default();
        planned_folders(
            mutation,
            &folder,
            root.is_some(),
            &current,
            command == "project.create",
        )?
    };
    let first_delete = command == "project.delete"
        && existing
            .as_ref()
            .is_some_and(|row| row.deleted_at.is_null());
    let seen = receipted(writer, &command_id)?;
    // Clients are told about both folders anew.
    for folder in [
        existing.as_ref().map(|row| &row.workspace_root),
        root.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        crate::repo_identity::forget_wire(folder);
    }
    commit(
        writer,
        Commit {
            command_id,
            command,
            id: id.clone(),
            mutation: planned,
            root,
            folders,
        },
    )?;
    if first_delete {
        // As Node, a failure here does not undo the deletion.
        if let Err(error) = settings.remove_project_overrides(&id) {
            eprintln!("clearing settings of a deleted project failed: {error}");
        }
    } else if !seen && command != "project.delete" {
        save_settings(settings, &id, mutation)?;
    }
    let reply = read(writer, &id)?
        .map(|row| view(&row))
        .ok_or(ProjectError::Failed);
    // As Node, the reply holds what was stored; the disk is read after it.
    if command == "project.meta.update" {
        sync_folders(writer, &id);
    }
    reply
}
