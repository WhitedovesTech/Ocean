//! Scheduled tasks (`ScheduledTaskService.ts`): stored, run when due, run by
//! hand or by a webhook, and followed until their turn ends.
//!
//! [`ScheduledTasks`] is the service. Its methods block, take and answer Node's
//! JSON, and are what the socket and the MCP tools call.

mod host;
mod input;
pub mod json;
mod outcome;
pub(crate) mod rpc;
mod run;
mod send;
mod store;
pub mod template;
mod webhook;

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use jiff::tz::TimeZone;
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use tokio::sync::watch;

pub(crate) use host::tasks;
pub use host::{ChatHost, start};
pub use run::Job;
pub(crate) use store::{encode_component, iso};
pub use webhook::{Delivered, Incoming};

use crate::{schedule, writer::WriterHandle};

/// What a run asks of the rest of the server.
pub trait Host: std::marker::Send + Sync + 'static {
    /// Starts a thread with its first message (Node's `ThreadLaunchInput`) and
    /// answers the thread's id.
    fn launch(&self, input: &Value) -> Result<String, String>;
    fn dispatch(&self, command: Value) -> Result<(), String>;
    /// The strategy the project's folder allows: one that cannot hold a
    /// worktree runs in the folder itself.
    fn resolve_strategy(&self, project_id: &str, strategy: &Value) -> Value;
    fn instance_enabled(&self, project_id: &str, instance_id: &str) -> bool;
    /// A secret the user entered for an agent, which works once.
    fn take_secret(&self, reference: &str, project_id: &str) -> Result<String, &'static str>;
}

pub type Clock = Arc<dyn Fn() -> i64 + std::marker::Send + Sync>;

/// A `ScheduledTaskError`.
#[derive(Debug, Clone, PartialEq)]
pub struct TaskError {
    pub message: String,
    pub task_id: Option<String>,
}

impl TaskError {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            task_id: None,
        }
    }

    pub(crate) fn of(id: &str, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            task_id: Some(id.to_string()),
        }
    }

    pub fn value(&self) -> Value {
        let mut error = json!({ "_tag": "ScheduledTaskError", "message": self.message });
        if let Some(id) = &self.task_id {
            error["taskId"] = json!(id);
        }
        error
    }
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) struct Inner {
    pub(crate) writer: WriterHandle,
    pub(crate) host: Box<dyn Host>,
    pub(crate) clock: Clock,
    pub(crate) zone: TimeZone,
    /// Counts the changes a list subscriber has to hear of.
    changes: watch::Sender<u64>,
    /// Tasks with a run in progress here.
    pub(crate) active: Mutex<HashSet<String>>,
    /// When a finished run first showed a steer it had not read.
    pub(crate) unread: Mutex<HashMap<String, i64>>,
    /// The zone `next_run_at` values were last adjusted for (unset until the first tick).
    pub(crate) slots_zone: Mutex<Option<String>>,
    pub(crate) hooks: webhook::State,
}

#[derive(Clone)]
pub struct ScheduledTasks {
    pub(crate) inner: Arc<Inner>,
}

fn id_of(input: &Value) -> Result<String, TaskError> {
    input::text(&input["id"]).ok_or_else(|| TaskError::new("Invalid request payload."))
}

impl ScheduledTasks {
    /// `clock` gives epoch milliseconds; `zone` is where fixed times are read.
    pub fn new(writer: WriterHandle, host: Box<dyn Host>, clock: Clock, zone: TimeZone) -> Self {
        Self {
            inner: Arc::new(Inner {
                writer,
                host,
                clock,
                zone,
                changes: watch::channel(0).0,
                active: Mutex::default(),
                unread: Mutex::default(),
                slots_zone: Mutex::default(),
                hooks: webhook::State::default(),
            }),
        }
    }

    pub(crate) fn now(&self) -> i64 {
        (self.inner.clock)()
    }

    pub(crate) fn changed(&self) {
        self.inner.changes.send_modify(|count| *count += 1);
    }

    /// Wakes after every write a list shows.
    pub fn changes(&self) -> watch::Receiver<u64> {
        self.inner.changes.subscribe()
    }

    /// Runs `job` on the writer's connection; a database error answers
    /// `failure`.
    pub(crate) fn database<T: std::marker::Send + 'static>(
        &self,
        failure: TaskError,
        job: impl FnOnce(&Connection) -> rusqlite::Result<T> + std::marker::Send + 'static,
    ) -> Result<T, TaskError> {
        match self.inner.writer.run(job) {
            Ok(Ok(found)) => Ok(found),
            Ok(Err(error)) => {
                eprintln!("scheduled tasks: {error}");
                Err(failure)
            }
            Err(error) => {
                eprintln!("scheduled tasks: {error}");
                Err(failure)
            }
        }
    }

    fn decode(&self, row: &store::Row) -> Result<Value, TaskError> {
        store::task(row)
            .ok_or_else(|| TaskError::of(&row.task_id, "Could not decode schedule task row."))
    }

    /// `{tasks, timeZone}`.
    pub fn list(&self) -> Result<Value, TaskError> {
        let failed = || TaskError::new("Could not list schedule tasks.");
        let rows = self.database(failed(), store::all)?;
        let tasks = rows
            .iter()
            .map(|row| self.decode(row))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| failed())?;
        let mut list = json!({ "tasks": tasks });
        if let Some(zone) = crate::schedule::zone_name(&self.inner.zone) {
            list["timeZone"] = json!(zone);
        }
        Ok(list)
    }

    pub(crate) fn row(&self, id: &str) -> Result<Option<store::Row>, TaskError> {
        let asked = id.to_string();
        self.database(
            TaskError::of(id, "Could not load schedule task."),
            move |conn| store::find(conn, &asked),
        )
    }

    pub fn find(&self, id: &str) -> Result<Option<Value>, TaskError> {
        self.row(id)?.map(|row| self.decode(&row)).transpose()
    }

    /// `find`, once no run is in progress, so `nextRunAt` shows what followed.
    pub async fn find_settled(&self, id: &str) -> Result<Option<Value>, TaskError> {
        let mut changes = self.changes();
        loop {
            changes.borrow_and_update();
            let task = self.find(id)?;
            let running = task
                .as_ref()
                .is_some_and(|task| task["lastRunStatus"] == "running");
            if !running || changes.changed().await.is_err() {
                return Ok(task);
            }
        }
    }

    fn load(&self, id: &str) -> Result<Value, TaskError> {
        self.find(id)?
            .ok_or_else(|| TaskError::of(id, "Schedule task not found."))
    }

    /// The next time a task is due, when it is enabled.
    pub(crate) fn next_run_at(
        &self,
        enabled: bool,
        schedule: &Value,
        from: i64,
        interval_due: Option<&str>,
    ) -> Option<String> {
        if !enabled {
            return None;
        }
        // An interval keeps the cadence of the slot that was due.
        let due = interval_due
            .filter(|_| schedule["type"] == "interval")
            .and_then(|at| schedule::instant(at, &self.inner.zone));
        schedule::next_run(schedule, from, due, &self.inner.zone).map(store::iso)
    }

    /// The next run after one that started at `last_run_at`. A one-time task
    /// counts from that start; the others never count from before it, so a
    /// clock that steps back mid-run does not hand out the same slot again.
    pub(crate) fn next_after_run(
        &self,
        task: &Value,
        last_run_at: Option<&str>,
        now: i64,
        interval_due: Option<&str>,
    ) -> Option<String> {
        let schedule = &task["schedule"];
        let started = last_run_at.and_then(|at| schedule::instant(at, &self.inner.zone));
        let from = match started {
            None => now,
            Some(started) if schedule["type"] == "once" => started,
            Some(started) => started.max(now),
        };
        self.next_run_at(task["enabled"] == true, schedule, from, interval_due)
    }

    /// An enabled one-time task whose time has passed would never run.
    fn require_future_once(
        &self,
        id: &str,
        enabled: bool,
        schedule: &Value,
        now: i64,
    ) -> Result<(), TaskError> {
        if enabled
            && schedule["type"] == "once"
            && self.next_run_at(enabled, schedule, now, None).is_none()
        {
            return Err(TaskError::of(
                id,
                "The run time has passed. Pick a time in the future.",
            ));
        }
        Ok(())
    }

    /// Whether `thread` can take a task of `project`.
    fn check_destination(&self, id: &str, thread: &str, project: &str) -> Result<(), TaskError> {
        let asked = thread.to_string();
        let found = self.database(
            TaskError::of(id, "Could not read the destination thread."),
            move |conn| store::thread(conn, &asked),
        )?;
        let message = match found {
            None => "That thread no longer exists.",
            Some(thread) if !thread["deletedAt"].is_null() => "That thread no longer exists.",
            Some(thread) if !thread["archivedAt"].is_null() => {
                "That thread is archived. Unarchive it or pick another destination."
            }
            Some(thread) if thread["projectId"] != project => {
                "That thread belongs to a different project."
            }
            Some(_) => return Ok(()),
        };
        Err(TaskError::of(id, message))
    }

    /// Creates or changes a task. `input` is a `ScheduledTaskUpsertInput`.
    pub fn upsert(&self, input: &Value) -> Result<Value, TaskError> {
        let mut input =
            input::upsert(input).ok_or_else(|| TaskError::new("Invalid request payload."))?;
        let id = match (input["id"].as_str(), input["commandId"].as_str()) {
            (Some(id), _) => id.to_string(),
            // A create sent again writes the task it wrote before.
            (None, Some(command)) => format!("scheduled-task:{command}"),
            (None, None) => format!("scheduled-task:{}", uuid::Uuid::new_v4()),
        };
        let initial = self.find(&id)?;
        // An unchanged destination is not checked, as it may be archived. The
        // save takes the binding that is stored when it lands.
        let bound = initial.as_ref().and_then(|task| task["threadId"].as_str());
        let thread = input["threadId"]
            .as_str()
            .filter(|thread| Some(*thread) != bound)
            .map(String::from);
        let project = input["projectId"].as_str().unwrap_or_default().to_string();
        if let Some(thread) = &thread
            && input["threadMode"] != "new_thread"
        {
            self.check_destination(&id, thread, &project)?;
        }
        input["threadId"] = json!(thread);
        input["workspaceStrategy"] = self
            .inner
            .host
            .resolve_strategy(&project, &input["workspaceStrategy"]);
        let service = self.clone();
        let task_id = id.clone();
        let saved = self
            .inner
            .writer
            .run(move |conn| {
                locked(conn, &task_id, "Could not save schedule task.", || {
                    service.save_in(conn, &task_id, &input, initial.as_ref())
                })
            })
            .map_err(|_| TaskError::of(&id, "Could not save schedule task."))??;
        self.changed();
        Ok(json!({ "task": saved }))
    }

    /// The read, the checks and the write of a save, on the writer, so nothing
    /// lands between them.
    fn save_in(
        &self,
        conn: &Connection,
        id: &str,
        input: &Value,
        initial: Option<&Value>,
    ) -> Result<Value, TaskError> {
        let failed = |error: rusqlite::Error| {
            eprintln!("scheduled tasks: {error}");
            TaskError::of(id, "Could not save schedule task.")
        };
        let now = self.now();
        let row = store::find(conn, id).map_err(failed)?;
        let existing = row.as_ref().map(|row| self.decode(row)).transpose()?;
        if input["requireExisting"] == true && existing.is_none() {
            return Err(TaskError::of(id, "Schedule task not found."));
        }
        let asked_enabled = input["enabled"] == true;
        // A toggle made while this edit was open survives it.
        let enabled = match &existing {
            Some(existing) if initial.is_some_and(|task| task["enabled"] == input["enabled"]) => {
                existing["enabled"] == true
            }
            _ => asked_enabled,
        };
        let before = existing.as_ref().or(initial);
        let thread_mode = match input["threadMode"].as_str() {
            Some(mode) => mode.to_string(),
            None => {
                let stored = before
                    .and_then(|task| task["threadMode"].as_str())
                    .unwrap_or("new_thread");
                if stored == "new_thread" && input["threadId"].is_string() {
                    "continue".to_string()
                } else {
                    stored.to_string()
                }
            }
        };
        let existing_thread = existing.as_ref().and_then(|task| task["threadId"].as_str());
        let project = input["projectId"].as_str().unwrap_or_default();
        let kept_thread = input["threadId"]
            .as_str()
            .or_else(|| existing_thread.filter(|_| input["unbindThread"] != true));
        // A bound thread belongs to its project, so moving the task leaves it.
        let moved_off = existing
            .as_ref()
            .is_some_and(|task| task["projectId"] != project)
            && kept_thread == existing_thread;
        let thread_id = kept_thread
            .filter(|_| thread_mode != "new_thread" && !moved_off)
            .map(String::from);
        let stored_webhook = existing
            .as_ref()
            .filter(|task| task["schedule"]["type"] == "webhook")
            .map(|task| &task["schedule"]);
        let asked = &input["schedule"];
        let schedule = match asked["type"].as_str() {
            Some("webhook") => {
                let mut schedule = json!({
                    "type": "webhook",
                    "signature": null,
                    "maxDeliveryAgeMinutes": asked["maxDeliveryAgeMinutes"],
                });
                if let Some(signature) = asked["signature"].as_object() {
                    schedule["signature"] = json!({
                        "header": signature["header"].as_str().unwrap_or_default().to_lowercase(),
                        "encoding": signature["encoding"],
                        "prefix": signature["prefix"],
                    });
                }
                // Omitted keeps the stored ones, so a client that predates
                // them can save a task without clearing them.
                for key in ["dedupe", "filters"] {
                    let kept = match asked.get(key) {
                        Some(value) => Some(value),
                        None => stored_webhook.and_then(|stored| stored.get(key)),
                    };
                    match kept {
                        Some(value) if value.as_array().is_none_or(|list| !list.is_empty()) => {
                            schedule[key] = value.clone();
                        }
                        _ => {}
                    }
                }
                schedule
            }
            Some("once") => {
                let at = asked["runAt"]
                    .as_str()
                    .and_then(|at| schedule::instant(at, &self.inner.zone))
                    .ok_or_else(|| TaskError::of(id, "Invalid request payload."))?;
                json!({ "type": "once", "runAt": store::iso(at) })
            }
            _ => asked.clone(),
        };
        let unchanged = existing.as_ref().filter(|task| {
            task["enabled"] == enabled
                && schedule::same(&task["schedule"], &schedule, &self.inner.zone)
        });
        if unchanged.is_none() {
            self.require_future_once(id, enabled, &schedule, now)?;
        }
        let webhook = self.webhook_credentials(id, input, row.as_ref())?;
        let gate = match input.get("gateScript") {
            Some(gate) => gate.clone(),
            None => existing
                .as_ref()
                .map_or(Value::Null, |task| task["gateScript"].clone()),
        };
        let kept = |key: &str, otherwise: Value| {
            existing
                .as_ref()
                .and_then(|task| task.get(key))
                .cloned()
                .unwrap_or(otherwise)
        };
        let created_from = before.unwrap_or(input).get("createdFrom").cloned();
        let now_iso = store::iso(now);
        let mut task = json!({
            "id": id,
            "title": input["title"],
            "prompt": input["prompt"],
            "enabled": enabled,
            "schedule": schedule,
            "projectId": project,
            "threadId": thread_id,
            "threadMode": thread_mode,
            // Omitted keeps the stored mode.
            "sendMode": input.get("sendMode").cloned()
                .unwrap_or_else(|| kept("sendMode", json!("queue"))),
            "workspaceStrategy": input["workspaceStrategy"],
            "modelSelection": input["modelSelection"],
            "runtimeMode": input["runtimeMode"],
            "interactionMode": input["interactionMode"],
            "createdBy": before.map(|task| task["createdBy"].clone())
                .or_else(|| input.get("createdBy").cloned())
                .unwrap_or_else(|| json!("user")),
            "creationSource": input.get("creationSource").cloned()
                .unwrap_or_else(|| json!("web")),
            "createdAt": kept("createdAt", json!(now_iso)),
            "updatedAt": now_iso,
            "nextRunAt": match unchanged {
                Some(task) => task["nextRunAt"].clone(),
                None => json!(self.next_run_at(enabled, &schedule, now, None)),
            },
            "lastRunAt": kept("lastRunAt", Value::Null),
            "lastRunStatus": kept("lastRunStatus", json!("never")),
            "lastRunError": kept("lastRunError", Value::Null),
            "runCount": kept("runCount", json!(0)),
        });
        for key in ["lastRunQueued", "lastRunInProgress"] {
            if let Some(value) = existing.as_ref().and_then(|task| task.get(key)) {
                task[key] = value.clone();
            }
        }
        if let Some(from) = created_from {
            task["createdFrom"] = from;
        }
        if !gate.is_null() {
            task["gateScript"] = gate;
        }
        let save = store::Save {
            require_existing: input["requireExisting"] == true,
            send_mode: input["sendMode"].as_str().map(String::from),
            kept_schedule: unchanged.map(|task| task["schedule"].clone()),
            unbound_thread: (thread_id.is_none() && input["unbindThread"] == true)
                .then(|| existing_thread.map(String::from))
                .flatten(),
            token: webhook.0,
            secret: webhook.1,
            secret_changed: webhook.2,
        };
        if !store::save(conn, &task, &save).map_err(failed)? {
            return Err(TaskError::of(id, "Schedule task not found."));
        }
        match store::find(conn, id).map_err(failed)? {
            Some(row) => self.decode(&row),
            None => Ok(task),
        }
    }

    /// The URL token and signing secret a save writes, and whether the secret
    /// changes.
    fn webhook_credentials(
        &self,
        id: &str,
        input: &Value,
        row: Option<&store::Row>,
    ) -> Result<(Option<String>, Option<String>, bool), TaskError> {
        if input["schedule"]["type"] != "webhook" {
            return Ok((None, None, true));
        }
        let token = match row.and_then(|row| row.webhook_token.clone()) {
            Some(token) => token,
            None => new_token()?,
        };
        let stored = row.and_then(|row| row.webhook_secret.clone());
        let signature = &input["schedule"]["signature"];
        let provided = match signature["secretRef"].as_str() {
            // A reference is the only source when given: a plain secret beside
            // it must not replace what a replayed save stored.
            Some(reference) => {
                let project = input["projectId"].as_str().unwrap_or_default();
                match self.inner.host.take_secret(reference, project) {
                    Ok(secret) => Some(secret),
                    // A replayed save has already used it.
                    Err(_) if input["commandId"].is_string() && stored.is_some() => None,
                    Err(message) => return Err(TaskError::of(id, message)),
                }
            }
            None => signature["secret"].as_str().map(String::from),
        };
        let signed = signature.is_object();
        let changed = !signed || provided.is_some() || row.is_none();
        let secret = if signed { provided.or(stored) } else { None };
        if signed && secret.is_none() {
            return Err(TaskError::of(
                id,
                "A webhook signature check needs a signing secret.",
            ));
        }
        Ok((Some(token), secret, changed))
    }

    pub fn set_enabled(&self, input: &Value) -> Result<Value, TaskError> {
        let id = id_of(input)?;
        let enabled = input["enabled"]
            .as_bool()
            .ok_or_else(|| TaskError::new("Invalid request payload."))?;
        if let Some(existing) = self.find(&id)?
            && existing["enabled"] == enabled
        {
            return Ok(json!({ "task": existing }));
        }
        let service = self.clone();
        let asked = id.clone();
        let (task, changed) = self
            .inner
            .writer
            .run(move |conn| {
                locked(conn, &asked, "Could not update schedule task.", || {
                    service.toggle_in(conn, &asked, enabled)
                })
            })
            .map_err(|_| TaskError::of(&id, "Could not update schedule task."))??;
        if changed {
            self.changed();
        }
        Ok(json!({ "task": task }))
    }

    fn toggle_in(
        &self,
        conn: &Connection,
        id: &str,
        enabled: bool,
    ) -> Result<(Value, bool), TaskError> {
        let failed = |error: rusqlite::Error| {
            eprintln!("scheduled tasks: {error}");
            TaskError::of(id, "Could not update schedule task.")
        };
        let Some(row) = store::find(conn, id).map_err(failed)? else {
            return Err(TaskError::of(id, "Schedule task not found."));
        };
        let mut task = self.decode(&row)?;
        if task["enabled"] == enabled {
            return Ok((task, false));
        }
        let now = self.now();
        self.require_future_once(id, enabled, &task["schedule"], now)?;
        let next = self.next_run_at(enabled, &task["schedule"], now, None);
        conn.execute(
            "UPDATE scheduled_tasks SET enabled = ?1, next_run_at = ?2, updated_at = ?3
             WHERE task_id = ?4",
            params![enabled, next, store::iso(now), id],
        )
        .map_err(failed)?;
        task["enabled"] = json!(enabled);
        task["nextRunAt"] = json!(next);
        task["updatedAt"] = json!(store::iso(now));
        Ok((task, true))
    }

    pub fn delete(&self, input: &Value) -> Result<Value, TaskError> {
        let id = id_of(input)?;
        let asked = id.clone();
        self.database(
            TaskError::of(&id, "Could not delete schedule task."),
            move |conn| store::delete(conn, &asked),
        )?;
        self.inner.hooks.forget(&id);
        self.changed();
        Ok(json!({ "id": id }))
    }

    /// Deletes the tasks still bound to a deleted thread.
    pub fn delete_for_thread(&self, thread_id: &str) -> Result<(), TaskError> {
        let thread = thread_id.to_string();
        let removed = self.database(
            TaskError::new("Could not delete thread's schedule tasks."),
            move |conn| {
                let ids: Vec<String> = conn
                    .prepare("SELECT task_id FROM scheduled_tasks WHERE thread_id = ?1")?
                    .query_map([&thread], |row| row.get(0))?
                    .collect::<rusqlite::Result<_>>()?;
                for id in &ids {
                    store::delete(conn, id)?;
                }
                Ok(ids)
            },
        )?;
        for id in &removed {
            self.inner.hooks.forget(id);
        }
        if !removed.is_empty() {
            self.changed();
        }
        Ok(())
    }

    /// Follows what happened to bound threads: a deleted one takes its tasks
    /// with it, and a moved one takes them to its project.
    pub fn follow_threads(&self) -> Result<(), TaskError> {
        let failed = || TaskError::new("Could not follow the tasks' threads.");
        let (gone, moved) = self.database(failed(), |conn| {
            let gone: Vec<String> = conn
                .prepare(
                    "SELECT DISTINCT s.thread_id FROM scheduled_tasks s
                     JOIN orchestration_v2_projection_threads t ON t.thread_id = s.thread_id
                     WHERE t.deleted_at IS NOT NULL",
                )?
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            let moved = conn.execute(
                "UPDATE scheduled_tasks SET project_id = (
                   SELECT t.project_id FROM orchestration_v2_projection_threads t
                   WHERE t.thread_id = scheduled_tasks.thread_id)
                 WHERE EXISTS (
                   SELECT 1 FROM orchestration_v2_projection_threads t
                   WHERE t.thread_id = scheduled_tasks.thread_id
                     AND t.deleted_at IS NULL AND t.project_id != scheduled_tasks.project_id)",
                [],
            )?;
            Ok((gone, moved))
        })?;
        for thread in gone {
            self.delete_for_thread(&thread)?;
        }
        if moved > 0 {
            self.changed();
        }
        Ok(())
    }

    /// `moveThreadTasks`: the schedules bound to moved threads follow them.
    pub fn move_thread_tasks(&self, threads: &[String], project_id: &str) -> Result<(), TaskError> {
        let failed = TaskError::new("Could not move the thread's schedule tasks.");
        let threads = serde_json::Value::from(threads.to_vec()).to_string();
        let project = project_id.to_string();
        let moved = self.database(failed, move |conn| {
            conn.execute(
                "UPDATE scheduled_tasks SET project_id = ?1
                 WHERE project_id != ?1 AND thread_id IN (SELECT value FROM json_each(?2))",
                rusqlite::params![project, threads],
            )
        })?;
        if moved > 0 {
            self.changed();
        }
        Ok(())
    }

    /// Replaces a webhook task's URL token, so the old URL stops working.
    pub fn rotate_webhook_token(&self, input: &Value) -> Result<Value, TaskError> {
        let id = id_of(input)?;
        let task = self.load(&id)?;
        if task["schedule"]["type"] != "webhook" {
            return Err(TaskError::of(&id, "Only webhook tasks have a URL token."));
        }
        let token = new_token()?;
        let now = store::iso(self.now());
        let created = task["createdAt"].as_str().unwrap_or_default().to_string();
        let asked = id.clone();
        // `created_at` keeps this off a task deleted and made again since.
        let updated = self.database(
            TaskError::of(&id, "Could not rotate webhook token."),
            move |conn| {
                conn.execute(
                    "UPDATE scheduled_tasks SET webhook_token = ?1, updated_at = ?2
                     WHERE task_id = ?3 AND created_at = ?4",
                    params![token, now, asked, created],
                )
            },
        )?;
        if updated == 0 {
            return Err(TaskError::of(&id, "Schedule task was deleted or replaced."));
        }
        self.changed();
        Ok(json!({ "task": self.load(&id)? }))
    }
}

/// Runs `job` in one transaction; a failed job leaves nothing behind.
fn locked<T>(
    conn: &Connection,
    id: &str,
    failure: &str,
    job: impl FnOnce() -> Result<T, TaskError>,
) -> Result<T, TaskError> {
    let failed = |error: rusqlite::Error| {
        eprintln!("scheduled tasks: {error}");
        TaskError::of(id, failure)
    };
    let tx = store::begin(conn).map_err(failed)?;
    let done = job()?;
    tx.commit().map_err(failed)?;
    Ok(done)
}

/// 32 random bytes, as a URL holds them.
fn new_token() -> Result<String, TaskError> {
    use base64::Engine as _;
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes).map_err(|_| TaskError::new("Could not generate webhook token."))?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
}
