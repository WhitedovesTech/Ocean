//! `threads.moveWorkspace` and `projects.createFromThread`: Node's
//! `ThreadWorkspaceService`.

use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError},
};

use ocean_orchestrator::{State, state::Table, thread_has_unfinished_work};
use rusqlite::params;
use serde_json::{Value, json};

use crate::{
    asset_links::expand_home,
    chat::Chat,
    managed_folders,
    orchestrator::{DispatchError, SqlState},
    project_commands::{self, ProjectError},
    state::AppState,
    writer::WriterError,
};

/// Moves are rare, so one at a time is enough to keep a thread's in order.
static MOVES: Mutex<()> = Mutex::new(());

pub(crate) fn is_method(tag: &str) -> bool {
    matches!(tag, "threads.moveWorkspace" | "projects.createFromThread")
}

fn text(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| !text.trim().is_empty())
}

/// A request outside the contract, which Node answers with a defect.
pub(crate) fn accepts(tag: &str, payload: &Value) -> bool {
    if text(&payload["threadId"]).is_none() {
        return false;
    }
    if tag == "projects.createFromThread" {
        return true;
    }
    let target = &payload["target"];
    match target["type"].as_str() {
        Some("scratch") => true,
        Some("project") => text(&target["projectId"]).is_some(),
        Some("directory" | "project-directory") => text(&target["path"]).is_some(),
        _ => false,
    }
}

fn failed(message: impl Into<String>) -> Value {
    json!({"_tag": "OrchestrationDispatchCommandError", "message": message.into()})
}

struct Call<'a> {
    state: &'a AppState,
    chat: &'a Chat,
    state_dir: PathBuf,
}

/// A thread as stored, unless it was never made.
struct Thread {
    id: String,
    record: Value,
}

impl Thread {
    fn project(&self) -> &str {
        self.record["projectId"].as_str().unwrap_or_default()
    }

    fn worktree(&self) -> Option<&str> {
        self.record["worktreePath"].as_str()
    }

    fn title(&self) -> &str {
        self.record["title"].as_str().unwrap_or_default()
    }

    fn side_chat(&self) -> bool {
        self.record["lineage"]["sideChat"] == true
    }
}

pub(crate) fn answer(state: &AppState, tag: &str, payload: &Value) -> Result<Value, Value> {
    let (Some(chat), Some(state_dir)) = (&state.chat, state.settings.state_dir()) else {
        return Err(failed("Changes are not available on this server."));
    };
    let call = Call {
        state,
        chat,
        state_dir,
    };
    let id = payload["threadId"].as_str().unwrap_or_default().trim();
    let _one = MOVES.lock().unwrap_or_else(PoisonError::into_inner);
    match tag {
        "threads.moveWorkspace" => call.move_workspace(id, &payload["target"]),
        _ => call.promote(id),
    }
}

fn command_id(prefix: &str) -> String {
    format!("{prefix}:{}", uuid::Uuid::new_v4())
}

/// The refusal a dispatch gives its caller, as `userFacingDispatchErrorMessage`.
fn refusal(error: DispatchError, fallback: &str) -> Value {
    match error {
        DispatchError::Writer(error @ (WriterError::Sqlite(_) | WriterError::ChannelClosed)) => {
            eprintln!("moving a thread failed: {error}");
            failed(fallback)
        }
        error => failed(error.to_string()),
    }
}

fn scratch_root(state_dir: &Path) -> Option<String> {
    managed_folders::offered(state_dir).0
}

/// Both written the way one path is compared with another.
fn same_path(left: &str, right: &str) -> bool {
    let current = std::env::current_dir().unwrap_or_default();
    crate::node_paths::resolve(&current, left) == crate::node_paths::resolve(&current, right)
}

fn real(path: &Path) -> PathBuf {
    crate::node_paths::real_path(path)
        .ok()
        .flatten()
        .unwrap_or_else(|| path.to_path_buf())
}

fn blocked_elsewhere(title: &str, blocker: &str) -> Value {
    failed(if blocker == "unfinished-work" {
        format!("\"{title}\" is still working in this project. Finish or stop it first.")
    } else {
        format!("\"{title}\" is still saving a checkpoint. Try again after it finishes.")
    })
}

impl Call<'_> {
    fn thread(&self, id: &str) -> Result<Option<Thread>, Value> {
        let wanted = id.to_string();
        let record = self
            .chat
            .writer
            .run(move |conn| SqlState(conn).thread(&wanted))
            .ok()
            .and_then(Result::ok)
            .ok_or_else(|| failed("Could not read the thread."))?;
        Ok(record.map(|record| Thread {
            id: id.to_string(),
            record,
        }))
    }

    /// The threads not deleted that match, as a shell snapshot lists them:
    /// active ones first, each group oldest change first.
    fn threads(&self, column: &'static str, value: &str) -> Result<Vec<Thread>, Value> {
        let value = value.to_string();
        let listed = self.chat.writer.run(move |conn| {
            let sql = format!(
                "SELECT thread_id FROM orchestration_v2_projection_threads
                 WHERE {column} = ?1 AND deleted_at IS NULL
                 ORDER BY archived_at IS NOT NULL, updated_at, thread_id"
            );
            conn.prepare(&sql)?
                .query_map(params![value], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()
        });
        let ids = listed
            .ok()
            .and_then(Result::ok)
            .ok_or_else(|| failed("Could not read the project's threads."))?;
        let mut threads = Vec::new();
        for id in ids {
            threads.extend(self.thread(&id)?);
        }
        Ok(threads)
    }

    fn unfinished(&self, thread: &Thread) -> Result<bool, Value> {
        let id = thread.id.clone();
        self.chat
            .writer
            .run(move |conn| {
                let state = SqlState(conn);
                let runs = state.rows(&id, Table::Runs)?;
                let requests = state.rows(&id, Table::RuntimeRequests)?;
                Ok::<_, ocean_orchestrator::StateError>(thread_has_unfinished_work(
                    &runs, &requests,
                ))
            })
            .ok()
            .and_then(Result::ok)
            .ok_or_else(|| failed(format!("Could not read \"{}\".", thread.title())))
    }

    fn capture_pending(&self, thread_id: &str) -> Option<bool> {
        let id = thread_id.to_string();
        self.chat
            .writer
            .run(move |conn| SqlState(conn).unsettled_checkpoint_capture(&id))
            .ok()
            .and_then(Result::ok)
    }

    fn project(&self, id: &str) -> Result<Option<Value>, ProjectError> {
        project_commands::one(&self.chat.writer, id)
    }

    fn root_of(&self, project_id: &str) -> Option<String> {
        self.project(project_id)
            .ok()
            .flatten()
            .and_then(|project| project["workspaceRoot"].as_str().map(str::to_string))
    }

    fn is_scratch(&self, project_id: &str) -> bool {
        match (scratch_root(&self.state_dir), self.root_of(project_id)) {
            (Some(scratch), Some(root)) => same_path(&root, &scratch),
            _ => false,
        }
    }

    fn move_tasks(&self, threads: &[String], project_id: &str) -> Result<(), ()> {
        match crate::scheduled::tasks(self.state) {
            Some(tasks) => tasks.move_thread_tasks(threads, project_id).map_err(drop),
            None => Ok(()),
        }
    }

    fn dispatch(&self, command: Value) -> Result<(), DispatchError> {
        self.chat.engine.dispatch(command).map(drop)
    }

    fn move_workspace(&self, id: &str, target: &Value) -> Result<Value, Value> {
        let kind = target["type"].as_str().unwrap_or_default();
        let thread = self
            .thread(id)?
            .filter(|thread| {
                thread.record["deletedAt"].is_null() && thread.record["archivedAt"].is_null()
            })
            .ok_or_else(|| failed("Thread is unavailable."))?;
        let handoff = thread.record["handoff"]["state"].as_str();
        if thread.record["lineage"]["relationshipToParent"] == "subagent"
            || matches!(handoff, Some("pending" | "departing" | "departed"))
        {
            return Err(failed("This thread cannot change workspace."));
        }
        if thread.side_chat() && matches!(kind, "project" | "scratch") {
            return Err(failed("Side chats cannot change projects."));
        }
        let blocker = self
            .chat
            .engine
            .workspace_move_blocker(id)
            .map_err(|_| failed("Could not read the thread's activity."))?;
        if let Some(blocker) = blocker {
            return Err(failed(if blocker == "unfinished-work" {
                "Finish or stop the thread's current work before moving it."
            } else {
                "This thread is still saving a checkpoint. Try again after it finishes."
            }));
        }
        let project_id = match kind {
            "scratch" => managed_folders::ensure(self.chat, &self.state.settings, &self.state_dir)
                .map_err(|_| failed("Could not open No project."))?,
            "project" => target["projectId"]
                .as_str()
                .unwrap_or_default()
                .trim()
                .to_string(),
            _ => thread.project().to_string(),
        };
        let project = self
            .project(&project_id)
            .map_err(|_| failed("Could not read the project."))?
            .filter(|project| project["archivedAt"].is_null())
            .ok_or_else(|| failed("The destination project is unavailable."))?;
        let project_root = project["workspaceRoot"].as_str().unwrap_or_default();
        let is_scratch = self.is_scratch(&project_id);
        let directory = matches!(kind, "directory" | "project-directory")
            .then(|| expand_home(target["path"].as_str().unwrap_or_default().trim()));
        if directory
            .as_deref()
            .is_some_and(|path| !crate::node_paths::is_absolute(path))
        {
            return Err(failed("Enter an absolute path on the thread's machine."));
        }
        if kind == "project-directory" {
            if is_scratch || thread.worktree().is_some() {
                return Err(failed("This thread does not use the project directory."));
            }
            let directory = directory.unwrap_or_default();
            return self.repair(&thread, &project_id, project_root, &directory);
        }
        let worktree = if let Some(directory) = directory {
            let resolved = crate::node_paths::real_path(Path::new(&directory))
                .ok()
                .flatten()
                .ok_or_else(|| {
                    failed(format!(
                        "The destination directory is unavailable: {directory}"
                    ))
                })?;
            Some(resolved.to_string_lossy().into_owned())
        } else if is_scratch {
            Some(self.scratch_folder(&thread, &project_id, project_root)?)
        } else {
            None
        };
        self.dispatch(json!({
            "type": "thread.workspace.move",
            "commandId": command_id("thread-workspace-move"),
            "threadId": id,
            "projectId": project_id,
            "worktreePath": worktree,
            "expectedProjectId": thread.project(),
            "expectedWorktreePath": thread.worktree(),
        }))
        .map_err(|error| refusal(error, "Could not change the thread's workspace."))?;
        self.move_tasks(&[id.to_string()], &project_id)
            .map_err(|()| {
                failed("The thread moved, but its scheduled tasks could not be updated. Retry the move.")
            })?;
        Ok(json!({
            "projectId": project_id,
            "cwd": worktree.as_deref().unwrap_or(project_root),
        }))
    }

    /// The folder a thread without a project works in: the one it has, else
    /// a new one.
    fn scratch_folder(
        &self,
        thread: &Thread,
        project_id: &str,
        project_root: &str,
    ) -> Result<String, Value> {
        if thread.project() == project_id
            && let Some(existing) = thread.worktree()
        {
            match fs::metadata(existing) {
                Ok(found) if found.is_dir() => return Ok(existing.to_string()),
                Ok(_) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(_) => {
                    return Err(failed(format!(
                        "Could not check the thread's folder: {existing}"
                    )));
                }
            }
        }
        managed_folders::folder_for_thread(
            &self.state_dir,
            project_root,
            &thread.id,
            thread.title(),
        )
        .ok()
        .flatten()
        .ok_or_else(|| failed("Could not create a No project folder."))
    }

    /// Points a project whose folder is gone at another, with its threads.
    fn repair(
        &self,
        thread: &Thread,
        project_id: &str,
        old_root: &str,
        directory: &str,
    ) -> Result<Value, Value> {
        let rooted: Vec<Thread> = self
            .threads("project_id", project_id)?
            .into_iter()
            .filter(|candidate| {
                candidate.worktree().is_none()
                    && candidate.record["lineage"]["relationshipToParent"] != "subagent"
            })
            .collect();
        // A capture can still read the project's folders after its thread is archived.
        for candidate in rooted.iter().filter(|candidate| candidate.id != thread.id) {
            let unread = || failed(format!("Could not read \"{}\".", candidate.title()));
            let blocker = if candidate.record["archivedAt"].is_null() {
                self.chat
                    .engine
                    .workspace_move_blocker(&candidate.id)
                    .map_err(|_| unread())?
            } else {
                self.capture_pending(&candidate.id)
                    .ok_or_else(unread)?
                    .then_some("checkpoint-capture")
            };
            if let Some(blocker) = blocker {
                return Err(blocked_elsewhere(candidate.title(), blocker));
            }
        }
        match fs::metadata(old_root) {
            Ok(found) if found.is_dir() => {
                return Err(failed(
                    "The project directory is available. Reopen the thread and try again.",
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(_) => {
                return Err(failed(format!(
                    "Could not check the project directory: {old_root}"
                )));
            }
        }
        let repaired = self
            .chat
            .change_project(
                &self.state.settings,
                &json!({
                    "type": "project.update",
                    "commandId": command_id("repair-project-directory"),
                    "projectId": project_id,
                    "workspaceRoot": directory,
                }),
            )
            .map_err(|error| match error {
                ProjectError::Refused(detail) => failed(detail),
                _ => failed("Could not change the project folder."),
            })?;
        for candidate in &rooted {
            if !candidate.record["archivedAt"].is_null() {
                continue;
            }
            let moved = self.dispatch(json!({
                "type": "thread.workspace.move",
                "commandId": command_id("repair-project-directory-session"),
                "threadId": candidate.id,
                "projectId": project_id,
                "worktreePath": null,
                "expectedProjectId": project_id,
                "expectedWorktreePath": null,
            }));
            if let Err(error) = moved {
                eprintln!("ending a repaired project's session failed: {error}");
            }
        }
        Ok(json!({"projectId": project_id, "cwd": repaired["workspaceRoot"]}))
    }

    /// Turns a No project thread's folder into a project, in place, and moves
    /// the other threads in that folder with it, except side chats.
    fn promote(&self, id: &str) -> Result<Value, Value> {
        let thread = self
            .thread(id)?
            .filter(|thread| thread.record["deletedAt"].is_null())
            .ok_or_else(|| failed("Thread not found."))?;
        if thread.side_chat() {
            return Err(failed("Side chats cannot change projects."));
        }
        let project_root = self.root_of(thread.project());
        let folder = thread
            .worktree()
            .map(str::to_string)
            .or_else(|| project_root.clone());
        let scratch = scratch_root(&self.state_dir);
        let is_scratch = self.is_scratch(thread.project());
        // A thread already rooted at its folder is a partial earlier promotion; finish it.
        let already = project_root.is_some() && project_root == folder && !is_scratch;
        let folder = match (folder, scratch) {
            (Some(folder), Some(scratch))
                if Path::new(&folder)
                    .parent()
                    .is_some_and(|parent| real(parent) == real(Path::new(&scratch)))
                    && (is_scratch || already) =>
            {
                folder
            }
            _ => {
                return Err(failed(
                    "Only a No project thread with its own folder can become a project.",
                ));
            }
        };
        let in_folder = self
            .threads("json_extract(payload_json, '$.worktreePath')", &folder)
            .map_err(|_| failed("Could not read the threads in this folder."))?;
        let mut moving: Vec<Thread> = Vec::new();
        if is_scratch {
            moving.extend(self.thread(id)?);
        }
        for candidate in in_folder {
            if !candidate.side_chat()
                && self.is_scratch(candidate.project())
                && moving.iter().all(|kept| kept.id != candidate.id)
            {
                moving.push(candidate);
            }
        }
        for candidate in &moving {
            if self.unfinished(candidate)? {
                return Err(failed(format!(
                    "\"{}\" is still working. Finish or stop it first.",
                    candidate.title()
                )));
            }
        }
        let project_id = self.project_for(thread.title(), &folder)?;
        let ids: Vec<String> = moving.iter().map(|thread| thread.id.clone()).collect();
        self.move_tasks(&ids, &project_id)
            .map_err(|()| failed("Could not move the thread's scheduled tasks."))?;
        for candidate in &moving {
            self.dispatch(json!({
                "type": "thread.project.adopt-folder",
                "commandId": command_id("scratch-promotion"),
                "threadId": candidate.id,
                "projectId": project_id,
            }))
            .map_err(|error| {
                eprintln!("adopting a folder failed: {error}");
                failed(format!(
                    "Could not move \"{}\". Try again.",
                    candidate.title()
                ))
            })?;
        }
        Ok(json!({"projectId": project_id}))
    }

    /// The project that owns the folder, made if none does, so a retry reuses it.
    fn project_for(&self, title: &str, folder: &str) -> Result<String, Value> {
        if let Some(owner) = self.chat.project_at(folder) {
            return Ok(owner);
        }
        let id = uuid::Uuid::new_v4().to_string();
        let made = self.chat.mutate_project(
            &self.state.settings,
            &json!({
                "type": "project.create",
                "commandId": command_id("scratch-promotion-project"),
                "projectId": id,
                "title": title,
                "workspaceRoot": folder,
            }),
        );
        match made {
            Ok(project) => Ok(project["id"].as_str().unwrap_or(&id).to_string()),
            Err(_) => self
                .chat
                .project_at(folder)
                .ok_or_else(|| failed("Could not create the project.")),
        }
    }
}
