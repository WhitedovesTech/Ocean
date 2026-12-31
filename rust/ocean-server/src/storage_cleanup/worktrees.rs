//! `cleanWorktrees` of `storageCleanup.ts`: which chats' worktrees the rules let
//! go. Every check is Node's, in Node's order, and any error keeps the folder.
//!
//! Where this server keeps more than Node: task folders are not cleaned, a
//! detached review checkout stays, and a kept worktree's new branch is not
//! followed.

use std::{
    collections::{HashMap, HashSet},
    fs, io,
    path::Path,
    time::Duration,
};

use ocean_git::cleanup::{self, Branch, Gitlink};
use ocean_terminal::protocol::TerminalSessionStatus;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};

use super::{
    inside, key, leftovers,
    measure::{self, Inspect, Look, Measured},
    orphans, real,
    threads::{self, Recovery},
};
use crate::{state::AppState, storage::Store, storage::ThreadLocation, worktree_lease};

const DAY_MS: i64 = 86_400_000;
/// Settle scripts need time to open the terminals that protect the worktree.
const SETTLE_SCRIPT_GRACE_MS: i64 = 60_000;

/// What a pass learned for the events that start the next one.
#[derive(Default)]
pub(super) struct Swept {
    /// A deleted chat's worktree waits for something a session stop can clear.
    pub waiting: bool,
    /// Deleted chats' worktrees kept for any reason.
    pub kept: Vec<String>,
}

#[derive(Clone, PartialEq, Eq)]
struct Rules {
    keep_when: String,
    after_days: Option<i64>,
    settled_after_days: Option<i64>,
    on_merge: bool,
    on_delete: bool,
    unchanged: bool,
}

impl Rules {
    fn read(value: &Value) -> Self {
        Self {
            // The strictest rule when the setting cannot be read.
            keep_when: value["worktreeKeepWhen"]
                .as_str()
                .unwrap_or("any-local-files")
                .to_string(),
            after_days: value["worktreeAfterDays"].as_i64(),
            settled_after_days: value["worktreeSettledAfterDays"].as_i64(),
            on_merge: value["worktreeOnMerge"] == true,
            on_delete: value["worktreeOnDelete"] == true,
            unchanged: value["worktreeUnchanged"] == true,
        }
    }

    /// `resolveWorktreeCleanup`.
    fn of(settings: &Value, project: Option<&str>) -> Self {
        let own = project
            .map(|id| &settings["projectSettingsOverrides"][id])
            .and_then(|own| own.get("worktreeCleanup"));
        let policy = own.unwrap_or(&settings["worktreeCleanup"]);
        let shared = &settings["storageCleanup"];
        match policy["mode"].as_str() {
            Some("custom") => Self::read(&policy["rules"]),
            Some("off") => Self {
                after_days: None,
                settled_after_days: None,
                on_merge: false,
                on_delete: false,
                unchanged: false,
                ..Self::read(shared)
            },
            _ => Self::read(shared),
        }
    }

    fn enabled(&self) -> bool {
        self.after_days.is_some()
            || self.settled_after_days.is_some()
            || self.on_merge
            || self.on_delete
            || self.unchanged
    }
}

fn any_policy(settings: &Value, test: impl Fn(&Rules) -> bool) -> bool {
    test(&Rules::of(settings, None))
        || settings["projectSettingsOverrides"]
            .as_object()
            .into_iter()
            .flatten()
            .any(|(id, _)| test(&Rules::of(settings, Some(id))))
}

/// Whether deleted chats' worktrees are removed anywhere.
pub(super) fn removes_deleted(settings: &Value) -> bool {
    any_policy(settings, |rules| rules.on_delete)
}

fn recovery(settings: &Value) -> Recovery {
    Recovery {
        auto_resume: settings["autoResumeLimitedThreads"] == true,
        snooze: settings["snoozeLimitedThreads"] == true,
    }
}

fn days(count: i64) -> String {
    if count == 1 {
        "1 day".into()
    } else {
        format!("{count} days")
    }
}

fn sentence(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

fn resolve(path: &str) -> String {
    ocean_git::worktrees::resolve_path(path, "")
}

/// Touching a WSL share from Windows goes through WSL.
pub(super) fn is_wsl_share(path: &str) -> bool {
    let path = path.trim().replace('/', "\\").to_lowercase();
    let Some(mut host) = path.strip_prefix("\\\\") else {
        return false;
    };
    for prefix in ["?\\unc\\", ".\\unc\\"] {
        host = host.strip_prefix(prefix).unwrap_or(host);
    }
    host.starts_with("wsl.localhost\\") || host.starts_with("wsl$\\")
}

fn parent_of(path: &str) -> String {
    Path::new(path)
        .parent()
        .map(|parent| parent.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// A deleted chat that still names a worktree.
struct Deleted {
    thread: Value,
    workspace_root: String,
}

#[derive(Clone)]
struct Project {
    id: String,
    root: String,
}

struct Binding {
    thread: String,
    worktree: String,
}

pub(super) struct Database<'a>(pub &'a Path);

impl Database<'_> {
    fn open(&self) -> Result<Connection, String> {
        let connection = Connection::open_with_flags(self.0, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|error| error.to_string())?;
        connection
            .busy_timeout(Duration::from_secs(5))
            .map_err(|error| error.to_string())?;
        Ok(connection)
    }

    pub(super) fn rows<T>(
        &self,
        sql: &str,
        params: &[&str],
        read: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<Vec<T>, String> {
        let connection = self.open()?;
        let mut statement = connection.prepare(sql).map_err(|error| error.to_string())?;
        statement
            .query_map(rusqlite::params_from_iter(params), read)
            .and_then(Iterator::collect)
            .map_err(|error| error.to_string())
    }

    fn has_table(&self, name: &str) -> Result<bool, String> {
        let found = self.rows(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
            &[name],
            |_| Ok(()),
        )?;
        Ok(!found.is_empty())
    }

    fn shells(&self) -> Result<(Vec<Project>, Vec<Value>), String> {
        let store = Store::open(self.0).map_err(|error| error.to_string())?;
        let active = store
            .read_shell_snapshot(false)
            .map_err(|error| error.to_string())?;
        let archived = store
            .read_archived_shell_snapshot()
            .map_err(|error| error.to_string())?;
        let projects = active["projects"]
            .as_array()
            .ok_or("the projects could not be read")?
            .iter()
            .map(|project| Project {
                id: project["id"].as_str().unwrap_or_default().to_string(),
                root: project["workspaceRoot"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
            })
            .collect();
        let mut threads = Vec::new();
        for snapshot in [&active, &archived] {
            let listed = snapshot["threads"]
                .as_array()
                .ok_or("the threads could not be read")?;
            threads.extend(listed.iter().cloned());
        }
        Ok((projects, threads))
    }

    fn shells_of(&self, ids: &[String]) -> Result<Vec<Value>, String> {
        let store = Store::open(self.0).map_err(|error| error.to_string())?;
        store
            .read_thread_shells_in_location(Some(ids), false, ThreadLocation::Any)
            .map_err(|error| error.to_string())
    }

    fn bindings(&self) -> Result<Vec<Binding>, String> {
        self.rows(
            "SELECT thread_id, json_extract(payload_json, '$.worktreePath')
             FROM orchestration_v2_projection_threads
             WHERE deleted_at IS NULL
               AND json_extract(payload_json, '$.worktreePath') IS NOT NULL",
            &[],
            |row| {
                Ok(Binding {
                    thread: row.get(0)?,
                    worktree: row.get(1)?,
                })
            },
        )
    }

    fn deleted(&self) -> Result<Vec<Deleted>, String> {
        let rows = self.rows(
            "SELECT t.payload_json, p.workspace_root
             FROM orchestration_v2_projection_threads t
             JOIN projection_projects p ON p.project_id = t.project_id
             WHERE t.deleted_at IS NOT NULL
               AND CASE WHEN json_valid(t.payload_json)
                 THEN json_extract(t.payload_json, '$.worktreePath') END IS NOT NULL",
            &[],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )?;
        rows.into_iter()
            .map(|(payload, workspace_root)| {
                Ok(Deleted {
                    thread: serde_json::from_str(&payload).map_err(|error| error.to_string())?,
                    workspace_root,
                })
            })
            .collect()
    }

    fn column(&self, table: &str, sql: &str) -> Result<HashSet<String>, String> {
        if !self.has_table(table)? {
            return Ok(HashSet::new());
        }
        Ok(self.rows(sql, &[], |row| row.get(0))?.into_iter().collect())
    }

    /// Chats with a scheduled task that works in their folder.
    fn scheduled(&self) -> Result<HashSet<String>, String> {
        self.column(
            "scheduled_tasks",
            "SELECT thread_id FROM scheduled_tasks WHERE enabled = 1 AND thread_id IS NOT NULL",
        )
    }

    fn queued_settle_scripts(&self) -> Result<HashSet<String>, String> {
        self.column(
            "pending_settle_scripts",
            "SELECT thread_id FROM pending_settle_scripts",
        )
    }

    fn task_folders(&self) -> Result<Vec<String>, String> {
        if !self.has_table("task_folders")? {
            return Ok(Vec::new());
        }
        let rows = self.rows("SELECT root, real_root FROM task_folders", &[], |row| {
            Ok([row.get::<_, String>(0)?, row.get::<_, String>(1)?])
        })?;
        Ok(rows.into_iter().flatten().collect())
    }

    /// Cleanup the server still owes a deleted chat.
    fn owed_effects(&self, thread: &str) -> Result<Vec<String>, String> {
        self.rows(
            "SELECT status FROM orchestration_v2_effect_outbox
             WHERE thread_id = ?1 AND status NOT IN ('succeeded', 'cancelled')",
            &[thread],
            |row| row.get(0),
        )
    }

    /// The folder and id of each provider session not recorded as stopped.
    fn sessions(&self) -> Result<Vec<(String, String)>, String> {
        let rows = self.rows(
            "SELECT payload_json FROM orchestration_v2_projection_provider_sessions
             WHERE status <> 'stopped'",
            &[],
            |row| row.get::<_, String>(0),
        )?;
        rows.into_iter()
            .map(|payload| {
                let session: Value =
                    serde_json::from_str(&payload).map_err(|error| error.to_string())?;
                let cwd = session["cwd"].as_str();
                let id = session["id"].as_str();
                cwd.zip(id)
                    .map(|(cwd, id)| (cwd.to_string(), id.to_string()))
                    .ok_or_else(|| "a provider session could not be read".to_string())
            })
            .collect()
    }
}

/// Paths compared by where they really are.
#[derive(Default)]
struct Canonical(HashMap<String, String>);

impl Canonical {
    fn of(&mut self, target: &str) -> String {
        if is_wsl_share(target) {
            return key(target);
        }
        let resolved = resolve(target);
        if let Some(found) = self.0.get(&resolved) {
            return found.clone();
        }
        let found = key(&real(Path::new(&resolved)).unwrap_or_else(|| resolved.clone()));
        self.0.insert(resolved, found.clone());
        found
    }

    /// Whether `target` is one of the worktrees or below one. A folder that is
    /// gone cannot be resolved, so the stored spelling counts too.
    fn occupies(&mut self, worktrees: &[String], target: &str) -> bool {
        let spelled = key(target);
        let resolved = self.of(target);
        worktrees.iter().any(|worktree| {
            let worktree = key(worktree);
            spelled == worktree
                || resolved == worktree
                || inside(&worktree, &spelled)
                || inside(&worktree, &resolved)
        })
    }
}

/// The parts of one sweep.
struct Sweep<'a> {
    state: &'a AppState,
    database: Database<'a>,
    settings: Value,
    now: i64,
    trigger: &'a str,
    entries: &'a mut Vec<Value>,
    swept: Swept,
    roots: Vec<String>,
    scratch_root: Option<String>,
    projects: Vec<Project>,
    canonical: Canonical,
    project_reals: HashMap<String, String>,
    scheduled: Option<HashSet<String>>,
    sessions: Option<Vec<(String, String)>>,
    default_branches: HashMap<(String, String), Option<String>>,
    /// Failures are kept too: one broken repository costs one fetch a sweep.
    fetched: HashMap<(String, String), Result<(), String>>,
    /// Reuses only a reason to keep, never a permission.
    dirty: HashMap<String, String>,
}

/// One worktree under consideration.
struct Candidate<'v> {
    thread: &'v Value,
    /// Set for a deleted chat: its project's folder.
    workspace_root: Option<&'v str>,
    rules: Rules,
    /// As the chat spells it, resolved.
    path: String,
    /// Where it really is.
    key: String,
    /// The live chats in it.
    group: Vec<&'v Value>,
    /// The chat, up to the ancestor whose settlement settles it.
    chain: Vec<&'v Value>,
    /// Everyone who shares it.
    members: Vec<&'v Value>,
    project: Option<Project>,
    activity: i64,
}

impl Candidate<'_> {
    fn paths(&self) -> [String; 2] {
        [self.path.clone(), self.key.clone()]
    }

    fn id(&self) -> &str {
        threads::id(self.thread)
    }

    fn branch(&self) -> Option<&str> {
        self.thread["branch"].as_str()
    }

    fn deleted(&self) -> bool {
        self.workspace_root.is_some()
    }

    fn entry(&self, outcome: &str, reason: &str, path: &str, bytes: Option<u64>) -> Value {
        json!({
            "kind": "worktree",
            "outcome": outcome,
            "reason": reason,
            "path": path,
            "projectPath": self.project.as_ref().map(|project| &project.root),
            "threadId": self.id(),
            "threadTitle": self.thread["title"],
            "bytes": bytes,
            "files": null,
        })
    }
}

fn git_reason(error: &ocean_git::refs::GitFailure) -> String {
    let detail = error.detail.lines().next().unwrap_or_default();
    match error.reason {
        Some(reason) => format!("{}: {detail} ({reason})", error.command),
        None => format!("{}: {detail}", error.command),
    }
}

impl Sweep<'_> {
    fn keep(&mut self, candidate: &Candidate<'_>, reason: &str) {
        if candidate.deleted() && candidate.rules.on_delete {
            self.swept.kept.push(candidate.path.clone());
        }
        self.entries
            .push(candidate.entry("kept", &sentence(reason), &candidate.path, None));
    }

    /// A reason a session stop or the deletion's own work can clear.
    fn waiting(&mut self, candidate: &Candidate<'_>, reason: &str) -> String {
        if candidate.deleted() && candidate.rules.on_delete {
            self.swept.waiting = true;
        }
        reason.to_string()
    }

    fn current_settings(&self) -> Value {
        self.state.settings.snapshot().settings
    }

    fn settings_changed(&self, candidate: &Candidate<'_>) -> bool {
        let current = self.current_settings();
        let (then, now) = (recovery(&self.settings), recovery(&current));
        then.auto_resume != now.auto_resume
            || then.snooze != now.snooze
            || Rules::of(&current, candidate.thread["projectId"].as_str()) != candidate.rules
    }

    fn contains_project(&mut self, worktrees: &[String], roots: &[String], cached: bool) -> bool {
        let keys: Vec<String> = worktrees.iter().map(|path| key(path)).collect();
        let contains = |path: &str| {
            let path = key(path);
            keys.iter()
                .any(|worktree| *worktree == path || inside(worktree, &path))
        };
        for root in roots {
            let resolved = resolve(root);
            if contains(&resolved) {
                return true;
            }
            if is_wsl_share(root) {
                continue;
            }
            let found = cached
                .then(|| self.project_reals.get(&resolved).cloned())
                .flatten();
            let real_root = found.unwrap_or_else(|| {
                let real_root = real(Path::new(&resolved)).unwrap_or_else(|| resolved.clone());
                if cached {
                    self.project_reals
                        .insert(resolved.clone(), real_root.clone());
                }
                real_root
            });
            if contains(&real_root) {
                return true;
            }
        }
        false
    }

    fn has_terminal(&mut self, worktrees: &[String]) -> bool {
        let terminals = self.state.terminals.get(self.state.settings.state_dir());
        terminals.list().iter().any(|terminal| {
            matches!(
                terminal.status,
                TerminalSessionStatus::Starting | TerminalSessionStatus::Running
            ) && (terminal
                .worktree_path
                .as_deref()
                .is_some_and(|path| self.canonical.occupies(worktrees, path))
                || self.canonical.occupies(worktrees, &terminal.cwd))
        })
    }

    /// Whether any of these chats has a settle script still to run. This server
    /// runs none, so a queued row counts while its project has such a script.
    fn settle_script_queued(&self, threads: &[&str]) -> Result<bool, String> {
        let queued = self.database.queued_settle_scripts()?;
        for thread in threads.iter().filter(|thread| queued.contains(**thread)) {
            let owners = self.database.rows(
                "SELECT t.project_id, p.scripts_json
                 FROM orchestration_v2_projection_threads t
                 LEFT JOIN projection_projects p ON p.project_id = t.project_id
                 WHERE t.thread_id = ?1",
                &[thread],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
            )?;
            for (project, scripts) in owners {
                let own = serde_json::from_str(scripts.as_deref().unwrap_or("[]"))
                    .map_err(|error| error.to_string())?;
                let scripts =
                    crate::setup_script::scripts_of(&self.current_settings(), &project, &own);
                if scripts.iter().any(|script| script["runOnSettle"] == true) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn scratch_keep_reason(
        &mut self,
        candidate: &Candidate<'_>,
        fresh: bool,
    ) -> Result<Option<String>, String> {
        let folder = Path::new(&candidate.path);
        let lost = || "could not resolve the folder".to_string();
        let parent = folder.parent().and_then(real).ok_or_else(lost)?;
        let name = folder.file_name().ok_or_else(lost)?;
        let expected = Path::new(&parent).join(name);
        if real(folder).ok_or_else(lost)? != expected.to_string_lossy() {
            return Ok(Some("folder is a symbolic link".into()));
        }
        // Every file here is untracked, and only "tracked-changes" deletes those.
        if candidate.rules.keep_when != "tracked-changes" {
            for entry in fs::read_dir(folder).map_err(|error| error.to_string())? {
                let name = entry.map_err(|error| error.to_string())?.file_name();
                if name != "node_modules" {
                    let name = name.to_string_lossy();
                    return Ok(Some(format!("has local files ({name})")));
                }
            }
        }
        // Each run of a scheduled task works on what earlier runs left.
        if fresh || self.scheduled.is_none() {
            self.scheduled = Some(self.database.scheduled()?);
        }
        let scheduled = self.scheduled.as_ref().is_some_and(|scheduled| {
            candidate
                .group
                .iter()
                .any(|member| scheduled.contains(threads::id(member)))
        });
        Ok(scheduled.then(|| "thread has a scheduled task".to_string()))
    }

    fn path_reason(&self, worktree: &str) -> Result<Option<&'static str>, String> {
        let path = Path::new(worktree);
        let lost = || format!("could not resolve {worktree}");
        // A linked parent is fine; a linked worktree folder is not.
        let resolved = real(path).ok_or_else(lost)?;
        let parent = path.parent().and_then(real).ok_or_else(lost)?;
        let name = path.file_name().ok_or_else(lost)?;
        if resolved != Path::new(&parent).join(name).to_string_lossy() {
            return Ok(Some("worktree is a symbolic link"));
        }
        if !self.roots.iter().any(|root| inside(root, &resolved)) {
            return Ok(Some("outside the managed worktree folder"));
        }
        // A linked worktree has a `.git` file, not a folder.
        match fs::metadata(path.join(".git")) {
            Ok(meta) if meta.is_file() => Ok(None),
            Ok(_) => Ok(Some("not a linked worktree")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                Ok(Some("not a linked worktree"))
            }
            Err(error) => Err(error.to_string()),
        }
    }

    /// Why something that happened since the check keeps the folder. `fresh`
    /// reads everything again; otherwise the sweep's own reads are used.
    fn blocked(
        &mut self,
        candidate: &Candidate<'_>,
        fresh: bool,
    ) -> Result<Option<String>, String> {
        let paths = candidate.paths();
        let mut roots: Vec<String> = candidate
            .project
            .iter()
            .map(|project| project.root.clone())
            .collect();
        if fresh {
            roots.extend(self.database.shells()?.0.into_iter().map(|p| p.root));
        } else {
            roots.extend(self.projects.iter().map(|project| project.root.clone()));
        }
        if self.contains_project(&paths, &roots, !fresh) {
            return Ok(Some("contains a project checkout".into()));
        }
        let bindings = if fresh {
            self.database.bindings()?
        } else {
            Vec::new()
        };
        let mut latest = Vec::new();
        let mut elsewhere = 0;
        for binding in &bindings {
            let found = self.canonical.of(&binding.worktree);
            if found == candidate.key {
                latest.push(binding.thread.clone());
            } else if self.canonical.occupies(&paths, &found) {
                elsewhere += 1;
            }
        }
        if elsewhere > 0 {
            let count = candidate.members.len() + elsewhere;
            return Ok(Some(format!("shared by {count} threads")));
        }
        if self.has_terminal(&paths) {
            return Ok(Some(self.waiting(candidate, "open terminal")));
        }
        let ids: Vec<&str> = if fresh {
            latest.iter().map(String::as_str).collect()
        } else {
            candidate
                .group
                .iter()
                .map(|member| threads::id(member))
                .collect()
        };
        if self.settle_script_queued(&ids)? {
            return Ok(Some(self.waiting(candidate, "settle script is queued")));
        }
        if candidate.deleted() {
            let project = candidate.thread["projectId"].as_str();
            if !Rules::of(&self.current_settings(), project).on_delete {
                return Ok(Some(
                    "thread or cleanup settings changed since check".into(),
                ));
            }
            // The deletion's own work must be done or given up first.
            let owed = self.database.owed_effects(candidate.id())?;
            let still = "thread deletion is still pending";
            if owed.iter().any(|status| status != "failed") {
                return Ok(Some(self.waiting(candidate, still)));
            }
            if !owed.is_empty() {
                return Ok(Some(still.into()));
            }
        }
        if fresh && let Some(reason) = self.moved_on(candidate, &latest)? {
            return Ok(Some(reason));
        }
        // A session can outlive its run and serve several chats.
        if fresh || self.sessions.is_none() {
            self.sessions = Some(self.database.sessions()?);
        }
        let engine = self.state.chat.as_ref().map(|chat| &chat.engine);
        let sessions = self.sessions.clone().unwrap_or_default();
        for (cwd, session) in &sessions {
            if self.canonical.occupies(&paths, cwd)
                && engine.is_some_and(|engine| engine.session(session).is_some())
            {
                return Ok(Some(
                    self.waiting(candidate, "provider session is still open"),
                ));
            }
        }
        Ok(None)
    }

    /// Whether the chats sharing the folder are still what the sweep saw.
    fn moved_on(
        &mut self,
        candidate: &Candidate<'_>,
        latest: &[String],
    ) -> Result<Option<String>, String> {
        let now = self.now;
        let settings = recovery(&self.settings);
        let shells = self.database.shells_of(latest)?;
        let group: Vec<&Value> = shells.iter().collect();
        let mut owners = group.clone();
        if candidate.deleted() {
            owners.insert(0, candidate.thread);
        }
        let owner = threads::owner(&owners);
        let mut changed = group.len() != candidate.group.len()
            || owner.is_none_or(|owner| {
                threads::id(owner) != candidate.id()
                    || owner["branch"] != candidate.thread["branch"]
            });
        for shell in &group {
            let previous = candidate
                .group
                .iter()
                .find(|member| threads::id(member) == threads::id(shell));
            let here = shell["worktreePath"]
                .as_str()
                .map(|path| self.canonical.of(path));
            changed = changed
                || previous.is_none_or(|previous| {
                    shell["branch"] != candidate.thread["branch"]
                        || shell["settledAt"] != previous["settledAt"]
                        || (!shell["settledAt"].is_null()
                            && shell["updatedAt"] != previous["updatedAt"])
                        || !threads::idle(shell, now, settings)
                        || here.as_deref() != Some(candidate.key.as_str())
                        || threads::activity(shell) != threads::activity(previous)
                });
        }
        if changed {
            return Ok(Some(self.waiting(
                candidate,
                "thread activity or shared worktree changed since check",
            )));
        }
        if candidate.chain.len() < 2 {
            return Ok(None);
        }
        let ancestors: Vec<String> = candidate.chain[1..]
            .iter()
            .map(|ancestor| threads::id(ancestor).to_string())
            .collect();
        let ancestors = self.database.shells_of(&ancestors)?;
        let by_id: HashMap<&str, &Value> = group
            .iter()
            .copied()
            .chain(ancestors.iter())
            .map(|thread| (threads::id(thread), thread))
            .collect();
        let settled = by_id
            .get(candidate.id())
            .and_then(|thread| threads::settlement_chain(thread, &by_id, now, settings).pop());
        let then = candidate.chain.last();
        let same = settled.zip(then).is_some_and(|(settled, then)| {
            threads::id(settled) == threads::id(then)
                && settled["settledAt"] == then["settledAt"]
                && settled["updatedAt"] == then["updatedAt"]
        });
        Ok((!same).then(|| "parent settlement changed since check".to_string()))
    }

    fn consider(
        &mut self,
        candidate: &Candidate<'_>,
        live_keys: &[String],
        by_id: &HashMap<&str, &Value>,
    ) -> Result<(), String> {
        let now = self.now;
        let settings = recovery(&self.settings);
        let rules = &candidate.rules;
        let paths = candidate.paths();
        let folders = self.database.task_folders()?;
        let in_task_folder = folders.iter().any(|folder| {
            paths.iter().any(|path| {
                let (folder, path) = (key(folder), key(path));
                folder == path || inside(&folder, &path) || inside(&path, &folder)
            })
        });
        match Path::new(&candidate.path).try_exists() {
            Ok(true) => {}
            // Gone, on a drive that is away, or below a file.
            Ok(false) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotADirectory => return Ok(()),
            Err(error) => return Err(error.to_string()),
        }
        if candidate.deleted() && !rules.on_delete {
            self.keep(candidate, "no rules apply");
            return Ok(());
        }
        if in_task_folder {
            self.keep(
                candidate,
                "task folders are not cleaned up by this server yet",
            );
            return Ok(());
        }
        let elsewhere = live_keys
            .iter()
            .filter(|key| **key != candidate.key && self.canonical.occupies(&paths, key))
            .count();
        if elsewhere > 0
            || (candidate.members.len() > 1 && threads::owner(&candidate.members).is_none())
        {
            let count = candidate.members.len() + elsewhere;
            self.keep(candidate, &format!("shared by {count} threads"));
            return Ok(());
        }
        let Some(project) = candidate.project.clone() else {
            self.keep(candidate, "project is unavailable");
            return Ok(());
        };
        if !candidate
            .group
            .iter()
            .all(|member| threads::idle(member, now, settings))
        {
            let reason = self.waiting(candidate, "thread is running or has pending work");
            self.keep(candidate, &reason);
            return Ok(());
        }
        let scratch = candidate.branch().is_none()
            && self
                .scratch_root
                .as_ref()
                .is_some_and(|root| key(&parent_of(&candidate.key)) == key(root));
        if candidate.branch().is_none() && !scratch {
            self.keep(candidate, "thread has no branch");
            return Ok(());
        }
        if candidate
            .group
            .iter()
            .any(|member| member["branch"].as_str() != candidate.branch())
        {
            self.keep(
                candidate,
                "a subagent thread's branch differs from this worktree's branch",
            );
            return Ok(());
        }
        let members: Vec<&str> = candidate
            .members
            .iter()
            .map(|member| threads::id(member))
            .collect();
        let waits = if self.has_terminal(&paths) {
            Some("open terminal")
        } else if self.settle_script_queued(&members)? {
            Some("settle script is queued")
        } else if candidate
            .group
            .iter()
            .chain(candidate.chain.iter().skip(1))
            .any(|member| {
                !member["settledAt"].is_null()
                    && now
                        - threads::at(member, "updatedAt")
                            .unwrap_or(now)
                            .max(candidate.activity)
                        < SETTLE_SCRIPT_GRACE_MS
            })
        {
            Some("settled moments ago")
        } else {
            None
        };
        if let Some(reason) = waits {
            let reason = self.waiting(candidate, reason);
            self.keep(candidate, &reason);
            return Ok(());
        }

        // Whether any rule is due.
        let idle_for = now.saturating_sub(candidate.activity);
        let old = !candidate.deleted()
            && rules
                .after_days
                .is_some_and(|days| idle_for > days.saturating_mul(DAY_MS));
        let settled_thread = candidate.chain.last().copied();
        let settled_for = settled_thread
            .and_then(|thread| threads::at(thread, "settledAt"))
            .map(|settled| now - settled.max(candidate.activity));
        let settled_days = settled_for.map(|time| time.div_euclid(DAY_MS));
        let settled = settled_for
            .zip(rules.settled_after_days)
            .is_some_and(|(time, after)| time >= after.saturating_mul(DAY_MS));
        // A worktree is unchanged before its first commit, so only finished
        // chats qualify.
        let unchanged_applies = rules.unchanged
            && (settled_thread.is_some() || !candidate.thread["archivedAt"].is_null());
        let mut eligible = candidate.deleted() || old || settled;
        let mut removal = if candidate.deleted() {
            "thread was deleted".to_string()
        } else if old {
            format!("inactive for {}", days(idle_for.div_euclid(DAY_MS)))
        } else {
            format!("settled for {}", days(settled_days.unwrap_or(0)))
        };
        let not_due = match (rules.after_days, rules.settled_after_days) {
            (Some(after), _) if !candidate.deleted() => format!(
                "inactive for {} of {}",
                idle_for.div_euclid(DAY_MS),
                days(after)
            ),
            (_, Some(after)) => match settled_days {
                None => "not settled".into(),
                Some(settled) => format!("settled for {settled} of {}", days(after)),
            },
            _ if rules.on_merge => "not merged".into(),
            _ if unchanged_applies => "has commits beyond the default branch".into(),
            _ if rules.unchanged => "not settled".into(),
            _ => "no rules apply".into(),
        };
        if scratch && !eligible {
            // The merge and unchanged rules read Git, which this folder lacks.
            let timed = rules.after_days.is_some() || rules.settled_after_days.is_some();
            self.keep(candidate, if timed { &not_due } else { "no rules apply" });
            return Ok(());
        }
        if !eligible && !unchanged_applies && !rules.on_merge {
            self.keep(candidate, &not_due);
            return Ok(());
        }
        if scratch {
            return self.remove_scratch(candidate, &removal);
        }

        let branch = candidate.branch().unwrap_or_default().to_string();
        let project_id = candidate.thread["projectId"].as_str().unwrap_or_default();
        let checkout = format!("{project_id}\0{branch}\0{}", candidate.key);
        if let Some(reason) = self.dirty.get(&checkout).cloned() {
            self.keep(candidate, &reason);
            return Ok(());
        }
        if let Some(reason) = self.path_reason(&candidate.path)? {
            self.keep(candidate, reason);
            return Ok(());
        }
        let mut roots = vec![project.root.clone()];
        roots.extend(self.projects.iter().map(|project| project.root.clone()));
        if self.contains_project(&paths, &roots, true) {
            self.keep(candidate, "contains a project checkout");
            return Ok(());
        }
        let path = candidate.path.as_str();
        let changed = cleanup::branch_changed(path, Some(&branch), None)?;
        if changed == Branch::Unborn {
            self.keep(candidate, "branch ref is missing");
            return Ok(());
        }
        // Only a merged pull request frees a detached commit on no branch, and
        // that lookup is not in this server, so it stays.
        if changed != Branch::Same {
            self.keep(candidate, "repository or branch changed");
            return Ok(());
        }
        let head = ocean_git::status::checkout::resolve_commit(path, "HEAD")
            .map_err(|error| git_reason(&error))?;
        if !eligible {
            let repository = resolve(&project.root);
            let remote = if cleanup::remotes(&repository)?.is_empty() {
                None
            } else {
                Some(
                    ocean_git::worktrees::primary_remote(&repository)
                        .ok_or("git: could not resolve the primary remote")?,
                )
            };
            let (default_branch, default_ref) = match &remote {
                None => {
                    if !unchanged_applies {
                        let reason = if rules.unchanged {
                            not_due.as_str()
                        } else {
                            "no remote is configured for merged-worktree cleanup"
                        };
                        self.keep(candidate, reason);
                        return Ok(());
                    }
                    let Some(head_ref) = cleanup::head_ref(&repository)? else {
                        self.keep(candidate, "project branch is unavailable");
                        return Ok(());
                    };
                    let name = head_ref.strip_prefix("refs/heads/").unwrap_or(&head_ref);
                    (name.to_string(), head_ref.clone())
                }
                Some(remote) => {
                    let Some(name) = self.default_branch(&repository, remote)? else {
                        self.keep(candidate, "default branch is unavailable");
                        return Ok(());
                    };
                    let default_ref = format!("refs/remotes/{remote}/{name}");
                    self.fetched
                        .entry((repository.clone(), default_ref.clone()))
                        .or_insert_with(|| {
                            ocean_git::status::checkout::fetch_remote_tracking_branch(
                                &repository,
                                remote,
                                &name,
                            )
                            .map_err(|error| git_reason(&error))
                        })
                        .clone()?;
                    (name, default_ref)
                }
            };
            let base = ocean_git::status::checkout::resolve_commit(path, &default_ref)
                .map_err(|error| git_reason(&error))?;
            let integrated = cleanup::integrated(path, &base, &head)?;
            eligible = integrated && unchanged_applies;
            if eligible {
                removal = if remote.is_none() {
                    "no commits beyond the project branch".into()
                } else {
                    "no commits beyond the default branch".into()
                };
            }
            // A subagent's branch ships through its parent, never a pull request
            // of its own.
            let finished = rules.on_merge
                && threads::is_subagent(candidate.thread)
                && settled_thread.is_some();
            if !eligible && integrated && remote.is_some() && finished {
                eligible = true;
                removal = "work is on the default branch".into();
            }
            if !eligible && remote.is_some() && rules.on_merge {
                let pull = crate::git_remote::branch_pull_request(path, &branch)?;
                if let Some(pull) = pull.filter(|pull| pull.state == "merged") {
                    let checked_out = pull.head_ref != branch
                        && checked_out_pull_request(path, &branch).as_deref()
                            == Some(pull.url.as_str());
                    eligible = integrated
                        || ((pull.head_ref == branch || checked_out)
                            && pull.base == default_branch
                            && pull.head_sha == head);
                    if eligible {
                        removal = "pull request was merged".into();
                    }
                }
            }
            if !eligible && finished && remote.is_some() {
                eligible = self.shipped_by_parent(candidate, by_id, &default_branch, &head)?;
                if eligible {
                    removal = "parent's pull request was merged".into();
                }
            }
            if !eligible && remote.is_none() {
                let reason = if integrated {
                    not_due.as_str()
                } else {
                    "has commits beyond the project branch"
                };
                self.keep(candidate, reason);
                return Ok(());
            }
        }
        if !eligible {
            self.keep(candidate, &not_due);
            return Ok(());
        }
        // A full status walks the checkout, so only a removable one pays for it.
        if let Some(changes) = cleanup::local_changes(path, &rules.keep_when, None)? {
            self.dirty.insert(checkout, changes.clone());
            self.keep(candidate, &changes);
            return Ok(());
        }
        if let Some(blocked) = self.blocked(candidate, false)? {
            self.keep(candidate, &blocked);
            return Ok(());
        }
        // Walked before the lease: provider startup must not wait for it.
        let mut look = Look::default();
        let Measured { bytes, reason } =
            measure::measure_looking(path, Inspect::Checkout, None, &mut look);
        if let Some(reason) = reason {
            self.keep(candidate, reason);
            return Ok(());
        }
        let _lease = worktree_lease::hold_blocking(path);
        self.remove_worktree(candidate, &head, &removal, bytes, look)
    }

    /// The last checks under the lease, then the removal.
    fn remove_worktree(
        &mut self,
        candidate: &Candidate<'_>,
        head: &str,
        removal: &str,
        bytes: Option<u64>,
        mut look: Look,
    ) -> Result<(), String> {
        let path = candidate.path.as_str();
        let rules = &candidate.rules;
        if let Some(reason) = self.path_reason(path)? {
            self.keep(candidate, reason);
            return Ok(());
        }
        // Walked again: an ignored repository or a link may have appeared meanwhile.
        look.again = true;
        let Measured { reason, .. } =
            measure::measure_looking(path, Inspect::Checkout, Some(measure::BOUND), &mut look);
        if let Some(reason) = reason {
            self.keep(candidate, reason);
            return Ok(());
        }
        if let Some(blocked) = self.blocked(candidate, true)? {
            self.keep(candidate, &blocked);
            return Ok(());
        }
        if cleanup::branch_changed(path, candidate.branch(), None)? != Branch::Same {
            self.keep(candidate, "repository or branch changed since check");
            return Ok(());
        }
        if ocean_git::status::checkout::resolve_commit(path, "HEAD")
            .map_err(|error| git_reason(&error))?
            != head
        {
            self.keep(candidate, "commit changed since check");
            return Ok(());
        }
        let mut gitlinks: Vec<Gitlink> = Vec::new();
        if let Some(changes) = cleanup::local_changes(path, &rules.keep_when, Some(&mut gitlinks))?
        {
            self.keep(candidate, &changes);
            return Ok(());
        }
        if self.settings_changed(candidate) {
            self.keep(candidate, "settings changed since check");
            return Ok(());
        }
        let submodules = cleanup::submodule_removal(path, &rules.keep_when, &mut gitlinks);
        if let Some(reason) = submodules.keep {
            self.keep(candidate, &reason);
            return Ok(());
        }
        if submodules.force
            && let Some(changes) = cleanup::local_changes(path, &rules.keep_when, None)?
        {
            self.keep(candidate, &changes);
            return Ok(());
        }
        let repository = cleanup::repository(path)?;
        let admin = cleanup::admin_dir(path)?;
        let entry = candidate.entry("removed", &sentence(removal), path, bytes);
        let removed = ocean_git::worktrees::remove_worktree(
            &repository,
            path,
            submodules.force,
            rules.keep_when == "tracked-changes",
        );
        if let Err(error) = removed {
            let kept = candidate.entry("kept", "", path, None);
            leftovers::note(self.state, &admin, &kept);
            return Err(git_reason(&error));
        }
        self.entries.push(entry);
        if let Some(project) = &candidate.project {
            crate::git::refresh_local(&project.root);
        }
        // The chat keeps its branch and path, so a later turn recreates it.
        Ok(())
    }

    fn remove_scratch(&mut self, candidate: &Candidate<'_>, removal: &str) -> Result<(), String> {
        let path = candidate.path.as_str();
        let mut blocked = self.scratch_keep_reason(candidate, false)?;
        if blocked.is_none() {
            blocked = self.blocked(candidate, false)?;
        }
        if let Some(blocked) = blocked {
            self.keep(candidate, &blocked);
            return Ok(());
        }
        let mut look = Look::default();
        let first = measure::measure_looking(
            path,
            Inspect::PlainFolder,
            Some(measure::BOUND),
            &mut look,
        );
        if let Some(reason) = first.reason {
            self.keep(candidate, reason);
            return Ok(());
        }
        let _lease = worktree_lease::hold_blocking(path);
        // Walked again: a repository deleted with the folder is gone for good.
        look.again = true;
        let again = measure::measure_looking(
            path,
            Inspect::PlainFolder,
            Some(measure::BOUND),
            &mut look,
        );
        if let Some(reason) = again.reason {
            self.keep(candidate, reason);
            return Ok(());
        }
        let mut blocked = self.scratch_keep_reason(candidate, true)?;
        if blocked.is_none() {
            blocked = self.blocked(candidate, true)?;
        }
        if blocked.is_none() && self.settings_changed(candidate) {
            blocked = Some("settings changed since check".into());
        }
        if let Some(blocked) = blocked {
            self.keep(candidate, &blocked);
            return Ok(());
        }
        fs::remove_dir_all(path).map_err(|error| error.to_string())?;
        self.entries
            .push(candidate.entry("removed", &sentence(removal), path, first.bytes));
        Ok(())
    }

    fn default_branch(&mut self, repository: &str, remote: &str) -> Result<Option<String>, String> {
        let asked = (repository.to_string(), remote.to_string());
        if let Some(found) = self.default_branches.get(&asked) {
            return Ok(found.clone());
        }
        // Only the remote can say what its default is when nothing records it.
        let found = ocean_git::launch::default_branch(repository, remote)
            .map_err(|error| git_reason(&error))?
            .or_else(|| cleanup::remote_head_branch(repository, remote));
        self.default_branches.insert(asked, found.clone());
        Ok(found)
    }

    /// Whether a parent's merged pull request holds a subagent's commit: squash
    /// and rebase merges leave it off the default branch.
    fn shipped_by_parent(
        &mut self,
        candidate: &Candidate<'_>,
        by_id: &HashMap<&str, &Value>,
        default_branch: &str,
        head: &str,
    ) -> Result<bool, String> {
        let mut seen = HashSet::from([candidate.id()]);
        let mut child = candidate.thread;
        while threads::is_subagent(child) {
            let Some(parent) = threads::parent(child).and_then(|parent| by_id.get(parent)) else {
                break;
            };
            if !seen.insert(threads::id(parent)) {
                break;
            }
            child = parent;
            let Some(branch) = parent["branch"].as_str() else {
                continue;
            };
            if Some(branch) == candidate.branch() {
                continue;
            }
            let pull = crate::git_remote::branch_pull_request(&candidate.path, branch)?;
            let Some(pull) = pull.filter(|pull| {
                pull.state == "merged"
                    && pull.base == default_branch
                    && (40..=64).contains(&pull.head_sha.len())
                    && pull.head_sha.bytes().all(|b| b.is_ascii_hexdigit())
            }) else {
                continue;
            };
            if cleanup::is_ancestor(&candidate.path, head, &pull.head_sha)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn run(&mut self) -> Result<(), String> {
        let deleted = self.database.deleted()?;
        let scratch = self.scratch_root.as_ref().map(|root| key(root));
        // A deleted chat without a branch owns only a scratch folder.
        let mut owned = Vec::new();
        for gone in &deleted {
            let Some(worktree) = gone.thread["worktreePath"].as_str() else {
                continue;
            };
            let mine = !gone.thread["branch"].is_null()
                || Some(key(&parent_of(&self.canonical.of(worktree)))) == scratch;
            if mine {
                owned.push(gone);
            }
        }
        let (projects, all) = self.database.shells()?;
        self.projects = projects;
        let by_id: HashMap<&str, &Value> = all
            .iter()
            .map(|thread| (threads::id(thread), thread))
            .collect();
        // Groups keep the order their first chat was listed in.
        let mut order = Vec::new();
        let mut groups: HashMap<String, Vec<&Value>> = HashMap::new();
        let mut live_keys = Vec::new();
        for thread in &all {
            let Some(worktree) = thread["worktreePath"].as_str() else {
                continue;
            };
            let found = self.canonical.of(worktree);
            live_keys.push(found.clone());
            let group = groups.entry(found.clone()).or_default();
            if group.is_empty() {
                order.push(found);
            }
            group.push(thread);
        }
        let mut gone_by_key: HashMap<String, Vec<&Deleted>> = HashMap::new();
        let mut gone_order = Vec::new();
        for gone in owned {
            let worktree = gone.thread["worktreePath"].as_str().unwrap_or_default();
            let found = self.canonical.of(worktree);
            gone_by_key.entry(found.clone()).or_default().push(gone);
            gone_order.push((found, gone));
        }
        let mut chosen: Vec<(&Value, Option<&str>)> = Vec::new();
        for found in &order {
            let group = groups.get(found).cloned().unwrap_or_default();
            // A deleted chat still owns what its remaining subagents share, but
            // only removal on deletion acts for it.
            let gone = gone_by_key.get(found).and_then(|gone| {
                gone.iter().find(|gone| {
                    let project = gone.thread["projectId"].as_str();
                    let mut all = vec![&gone.thread];
                    all.extend(group.iter().copied());
                    Rules::of(&self.settings, project).on_delete
                        && threads::owner(&all)
                            .is_some_and(|owner| std::ptr::eq(owner, &gone.thread))
                })
            });
            match gone {
                Some(gone) => chosen.push((&gone.thread, Some(&gone.workspace_root))),
                None => {
                    if let Some(thread) = threads::owner(&group).or_else(|| group.first().copied())
                    {
                        chosen.push((thread, None));
                    }
                }
            }
        }
        for (found, gone) in &gone_order {
            if !groups.contains_key(found) {
                chosen.push((&gone.thread, Some(&gone.workspace_root)));
            }
        }
        for (thread, workspace_root) in chosen {
            let project_id = thread["projectId"].as_str();
            let rules = Rules::of(&self.settings, project_id);
            let Some(worktree) = thread["worktreePath"].as_str() else {
                continue;
            };
            if !rules.enabled() || is_wsl_share(worktree) {
                continue;
            }
            let path = resolve(worktree);
            let found = self.canonical.of(&path);
            let group = groups.get(&found).cloned().unwrap_or_default();
            let chain = match workspace_root {
                Some(_) => Vec::new(),
                None => {
                    threads::settlement_chain(thread, &by_id, self.now, recovery(&self.settings))
                }
            };
            let mut members = group.clone();
            if workspace_root.is_some() {
                members.insert(0, thread);
            }
            let project = match workspace_root {
                Some(root) => Some(Project {
                    id: project_id.unwrap_or_default().to_string(),
                    root: root.to_string(),
                }),
                None => self
                    .projects
                    .iter()
                    .find(|project| Some(project.id.as_str()) == project_id)
                    .cloned(),
            };
            let activity = group
                .iter()
                .filter_map(|member| threads::activity(member))
                .max()
                .unwrap_or(i64::MIN);
            let candidate = Candidate {
                thread,
                workspace_root,
                rules,
                path,
                key: found,
                group,
                chain,
                members,
                project,
                activity,
            };
            if let Err(reason) = self.consider(&candidate, &live_keys, &by_id) {
                eprintln!(
                    "storage cleanup failed for worktree of {}: {reason}",
                    candidate.id()
                );
                self.entries
                    .push(candidate.entry("failed", &reason, &candidate.path, None));
                if candidate.deleted() && candidate.rules.on_delete {
                    self.swept.kept.push(candidate.path.clone());
                }
            }
        }
        let _ = self.trigger;
        Ok(())
    }
}

/// The pull request checked out onto `branch` under a name of its own.
fn checked_out_pull_request(cwd: &str, branch: &str) -> Option<String> {
    let name = format!("branch.{branch}.ocean-pull-request");
    let read = ocean_git::run_driver_command(
        Path::new(cwd),
        &["config", "--get", &name],
        Duration::from_secs(5),
    )
    .ok()?;
    let value = read.stdout_lossy().trim().to_string();
    (read.code == 0 && !value.is_empty()).then_some(value)
}

/// A development home seeded from real data may name the person's real
/// worktrees, so it cleans only its own.
fn is_worktree_dev_home(base: &Path) -> bool {
    if base.file_name().is_none_or(|name| name != ".ocean") {
        return false;
    }
    let Some(checkout) = base.parent() else {
        return false;
    };
    fs::read_to_string(checkout.join(".git")).is_ok_and(|contents| {
        contents
            .trim()
            .strip_prefix("gitdir:")
            .is_some_and(|target| target.replace('\\', "/").contains("/worktrees/"))
    })
}

pub(super) fn clean(
    state: &AppState,
    trigger: &str,
    now: i64,
    entries: &mut Vec<Value>,
) -> Result<Swept, String> {
    let settings = state.settings.snapshot().settings;
    if !any_policy(&settings, Rules::enabled) {
        return Ok(Swept::default());
    }
    let (Some(database), Some(state_dir)) = (state.db_path.as_deref(), state.settings.state_dir())
    else {
        return Ok(Swept::default());
    };
    let base = state_dir.parent().unwrap_or(&state_dir).to_path_buf();
    let folders = if is_worktree_dev_home(&base) {
        vec![crate::project_files::default_worktrees_folder(&state_dir)]
    } else {
        crate::project_files::managed_worktree_folders(state)
    };
    let roots: Vec<String> = folders
        .iter()
        .filter_map(|folder| real(folder))
        // A link can point at a drive's root.
        .filter(|folder| Path::new(folder).parent().is_some())
        .collect();
    let scratch_root = real(&base.join("scratch"));
    let mut sweep = Sweep {
        state,
        database: Database(database),
        settings,
        now,
        trigger,
        entries,
        swept: Swept::default(),
        roots,
        scratch_root,
        projects: Vec::new(),
        canonical: Canonical::default(),
        project_reals: HashMap::new(),
        scheduled: None,
        sessions: None,
        default_branches: HashMap::new(),
        fetched: HashMap::new(),
        dirty: HashMap::new(),
    };
    sweep.run()?;
    orphans::report(
        state,
        &Database(database),
        &sweep.roots,
        sweep.scratch_root.as_deref(),
        trigger,
        sweep.entries,
    )?;
    Ok(sweep.swept)
}
