//! Running tasks: the due ones, the ones asked for, and what a run that a
//! dead server left behind becomes.

use std::{path::Path, sync::atomic::AtomicBool};

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use super::{
    ScheduledTasks, TaskError, lock,
    send::{self, Outbound, SendError},
    store,
};
use crate::schedule;

pub(crate) const HELD_OCCURRENCE_ERROR: &str = "A previous occurrence is held in the thread queue. Resume or remove it to run this task again.";
const MISSED: &str = "Missed a scheduled run because the server was not running at that time.";
const INTERRUPTED: &str = "Run was interrupted by a server restart.";
const GATE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Trigger {
    Scheduled,
    Manual,
    Webhook,
}

/// A webhook delivery being run.
pub(crate) struct Delivery<'a> {
    pub id: &'a str,
    pub prompt: &'a str,
    /// Set once the thread has the prompt, whatever fails after.
    pub dispatched: &'a AtomicBool,
}

#[derive(Debug)]
pub(crate) struct Ran {
    pub task: Value,
    pub thread_id: Option<String>,
    pub dispatch_failed: bool,
}

#[derive(Debug)]
pub(crate) enum Stopped {
    Failed(TaskError),
    /// A delivery that no longer applies to the task.
    Skipped(String),
}

impl From<TaskError> for Stopped {
    fn from(error: TaskError) -> Self {
        Self::Failed(error)
    }
}

/// Work one tick found, run off the scheduler so a slow run holds nothing up.
pub enum Job {
    Run { task: Value, slot: i64 },
    Deliveries { task_id: String },
    Delivery(Box<super::webhook::Immediate>),
}

/// Keeps a task to one run at a time.
struct Reservation<'a> {
    tasks: &'a ScheduledTasks,
    id: String,
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        lock(&self.tasks.inner.active).remove(&self.id);
    }
}

enum Occurrence {
    Held,
    Queued { run_id: String, message: Value },
    Awaiting,
}

enum Gate {
    Passed,
    Skipped,
    Failed(String),
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn thread_mode(task: &Value) -> &str {
    task["threadMode"].as_str().unwrap_or("new_thread")
}

/// Only a continuing conversation has a turn to join; the rest queue.
fn send_mode(task: &Value) -> &str {
    if thread_mode(task) == "continue" {
        task["sendMode"].as_str().unwrap_or("queue")
    } else {
        "queue"
    }
}

fn is_slash_command(message: &Value) -> bool {
    let bare = message["attachments"].as_array().is_none_or(Vec::is_empty);
    let body = super::json::js_trim(text(&message["text"]));
    bare && body.strip_prefix('/').is_some_and(|rest| {
        let name: usize = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || "_:-".contains(c)))
            .unwrap_or(rest.len());
        name > 0
            && rest[name..]
                .chars()
                .next()
                .is_none_or(super::json::js_space)
    })
}

/// The ids a run without a delivery sends under, by its start.
fn direct_command_ids(task_id: &str, started: i64) -> [String; 2] {
    ["scheduled", "manual"].map(|trigger| format!("scheduled-task:{task_id}:{started}:{trigger}"))
}

/// The thread a run that never recorded its end had already started, so the
/// task keeps it. `?1` and `?2` are the direct command ids.
fn recovered_thread() -> &'static str {
    "CASE WHEN last_run_status = 'running' AND thread_id IS NULL AND thread_mode != 'new_thread'
       AND enabled = 1 AND updated_at = last_run_at
     THEN (
       SELECT t.thread_id FROM orchestration_command_receipts r
       JOIN orchestration_v2_projection_threads t ON t.thread_id = r.aggregate_id
       WHERE (r.command_id = 'scheduled-task:' || scheduled_tasks.task_id
           || ':webhook:' || scheduled_tasks.last_run_webhook_delivery_id
         OR (scheduled_tasks.last_run_webhook_delivery_id IS NULL
           AND r.command_id IN (?1, ?2)))
         AND r.status = 'accepted' AND r.command_type = 'thread.create'
         AND t.project_id = scheduled_tasks.project_id AND t.deleted_at IS NULL
     ) ELSE thread_id END"
}

/// A steer the provider has not read.
pub(crate) fn has_unread_steer(
    conn: &Connection,
    thread_id: &str,
    message_id: &str,
) -> rusqlite::Result<bool> {
    // Some providers only report buffering once delivery starts.
    if unsettled_steers(conn, thread_id, message_id)? {
        return Ok(true);
    }
    let items = store::records(conn, "orchestration_v2_projection_turn_items", thread_id)?;
    Ok(items.iter().any(|item| {
        item["type"] == "user_message"
            && item["messageId"] == message_id
            && item["status"] == "pending"
            && matches!(
                item["inputIntent"].as_str(),
                Some("steer" | "promoted_queued_to_steer")
            )
    }))
}

pub(crate) fn unsettled_steers(
    conn: &Connection,
    thread_id: &str,
    message_id: &str,
) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM orchestration_v2_effect_outbox
           WHERE thread_id = ?1 AND status IN ('pending', 'running')
             AND effect_type = 'provider-turn.steer'
             AND json_extract(payload_json, '$.messageId') = ?2)",
        [thread_id, message_id],
        |row| row.get(0),
    )
}

pub(crate) fn unsettled_effect(conn: &Connection, effect_id: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM orchestration_v2_effect_outbox
           WHERE effect_id = ?1 AND status IN ('pending', 'running'))",
        [effect_id],
        |row| row.get(0),
    )
}

/// An earlier run of the task that the thread has not finished with.
fn unfinished_occurrence(
    conn: &Connection,
    task_id: &str,
    thread_id: &str,
    fresh_session: bool,
) -> rusqlite::Result<Option<Occurrence>> {
    let runs = store::records(conn, "orchestration_v2_projection_runs", thread_id)?;
    let queued: Vec<&Value> = runs
        .iter()
        .filter(|run| run["status"] == "queued")
        .collect();
    // A fresh session leaves the previous one alive, so an occurrence still
    // waiting on its background work would resume beside the next one.
    let mut awaiting: Vec<&Value> = Vec::new();
    if fresh_session {
        let providers = store::records(
            conn,
            "orchestration_v2_projection_provider_threads",
            thread_id,
        )?;
        let held: Vec<&Value> = providers
            .iter()
            .flat_map(|provider| {
                provider["pendingBackgroundTasks"]
                    .as_array()
                    .into_iter()
                    .flatten()
            })
            .filter(|work| {
                work["awaited"] == true
                    || matches!(work["kind"].as_str(), Some("subagent" | "background_task"))
            })
            .map(|work| &work["runId"])
            .filter(|run_id| run_id.is_string())
            .collect();
        awaiting = runs
            .iter()
            .filter(|run| held.contains(&&run["id"]))
            .collect();
    }
    if queued.is_empty() && awaiting.is_empty() {
        return Ok(None);
    }
    let messages = store::records(conn, "orchestration_v2_projection_messages", thread_id)?;
    let of_task = |run: &Value| {
        messages.iter().find(|message| {
            message["id"] == run["userMessageId"] && message["scheduledTaskId"] == task_id
        })
    };
    let mut occurrences: Vec<&&Value> =
        queued.iter().filter(|run| of_task(run).is_some()).collect();
    occurrences.sort_by_key(|run| run["ordinal"].as_i64());
    if occurrences.iter().any(|run| run["queueHeld"] == true) {
        return Ok(Some(Occurrence::Held));
    }
    if let Some(run) = occurrences.first()
        && let Some(message) = of_task(run)
    {
        return Ok(Some(Occurrence::Queued {
            run_id: text(&run["id"]).to_string(),
            message: message.clone(),
        }));
    }
    Ok(awaiting
        .iter()
        .any(|run| of_task(run).is_some())
        .then_some(Occurrence::Awaiting))
}

/// Starts `script` as Node's shell spawn does, and answers its exit code;
/// `None` once it has run too long.
fn run_script(folder: &str, script: &str) -> std::io::Result<Option<i32>> {
    use std::process::{Command, Stdio};

    if !Path::new(folder).is_dir() {
        return Err(std::io::ErrorKind::NotFound.into());
    }
    let mut command;
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        let shell = std::env::var_os("ComSpec").unwrap_or_else(|| "cmd.exe".into());
        command = Command::new(shell);
        command
            .raw_arg(format!("/d /s /c \"{script}\""))
            .creation_flags(ocean_windows::CREATE_SUSPENDED | ocean_windows::CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    {
        command = Command::new("/bin/sh");
        command.args(["-c", script]);
    }
    command
        .current_dir(folder)
        // Node leaves the script's input open and writes nothing to it.
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    let job = ocean_windows::Job::new()?;
    let mut child = command.spawn()?;
    // Everything the script starts ends with the job.
    #[cfg(windows)]
    if let Err(error) = job
        .assign(child.id())
        .and_then(|()| ocean_windows::resume_process(child.id()))
    {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    let input = child.stdin.take();
    let deadline = std::time::Instant::now() + GATE_TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break Some(status.code().unwrap_or(-1));
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    };
    drop(input);
    Ok(status)
}

impl ScheduledTasks {
    // Saved slots are instants, so a zone change leaves them at the old zone's time of day.
    fn rezone_slots(&self, now: i64) {
        let failed = || TaskError::new("Could not move schedule tasks to the new time zone.");
        let rows = self.database(failed(), |conn| {
            let mut stmt = conn.prepare(
                "SELECT task_id, schedule_json, next_run_at FROM scheduled_tasks
                 WHERE enabled = 1 AND next_run_at IS NOT NULL AND last_run_status <> 'running'",
            )?;
            let found = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(found)
        });
        let Ok(rows) = rows else {
            return;
        };
        let updated_at = store::iso(now);
        for (task_id, schedule_json, next_run_at) in rows {
            let Ok(schedule) = serde_json::from_str::<Value>(&schedule_json) else {
                continue;
            };
            let Some(saved) = schedule::instant(&next_run_at, &self.inner.zone) else {
                continue;
            };
            let Some(slot) = schedule::rezoned_slot(&schedule, saved, now, &self.inner.zone) else {
                continue;
            };
            let slot_iso = store::iso(slot);
            let moved = self.database(failed(), {
                let updated_at = updated_at.clone();
                move |conn| {
                    conn.execute(
                        "UPDATE scheduled_tasks SET next_run_at = ?1, updated_at = ?2
                         WHERE task_id = ?3 AND next_run_at = ?4
                           AND schedule_json = ?5 AND last_run_status <> 'running'",
                        rusqlite::params![
                            slot_iso,
                            updated_at,
                            task_id,
                            next_run_at,
                            schedule_json
                        ],
                    )
                }
            });
            if matches!(moved, Ok(n) if n > 0) {
                self.changed();
            }
        }
    }

    /// One pass: run what is due, skip what was missed.
    pub fn tick(&self) -> Vec<Job> {
        let now = self.now();
        let zone = schedule::zone_name(&self.inner.zone)
            .unwrap_or("")
            .to_string();
        if lock(&self.inner.slots_zone).as_deref() != Some(zone.as_str()) {
            self.rezone_slots(now);
            *lock(&self.inner.slots_zone) = Some(zone);
        }
        let now_iso = store::iso(now);
        let failed = || TaskError::new("Could not list schedule tasks.");
        let due = self.database(failed(), move |conn| store::due(conn, &now_iso));
        let mut jobs = Vec::new();
        for row in due.unwrap_or_default() {
            let Some(task) = store::task(&row) else {
                eprintln!("skipping an unreadable scheduled task row: {}", row.task_id);
                continue;
            };
            let due_at = task["nextRunAt"]
                .as_str()
                .and_then(|at| schedule::instant(at, &self.inner.zone));
            // Years past 9999 sort before ordinary ones as text.
            let Some(due_at) = due_at.filter(|at| *at <= now) else {
                continue;
            };
            // A missed slot does not skip a later one the server is in time for.
            let slot = if schedule::missed(&task["schedule"], due_at, now) {
                schedule::current_slot(&task["schedule"], now, &self.inner.zone)
            } else {
                Some(due_at)
            };
            match slot {
                Some(slot) => jobs.push(Job::Run { task, slot }),
                None => {
                    if let Err(error) = self.reschedule_missed(&task, now, Some(MISSED)) {
                        eprintln!("{}", error.message);
                    }
                }
            }
        }
        jobs.extend(self.due_deliveries());
        self.check_outcomes();
        jobs
    }

    pub fn run_job(&self, job: Job) {
        match job {
            Job::Run { task, slot } => {
                if let Err(Stopped::Failed(error)) =
                    self.run_task(&task, Trigger::Scheduled, None, Some(slot))
                {
                    eprintln!("scheduled task run failed: {}", error.message);
                }
            }
            Job::Deliveries { task_id } => self.run_deliveries(&task_id),
            Job::Delivery(delivery) => self.run_immediate(*delivery),
        }
    }

    /// Runs a task now, leaving its schedule. Answers `{task}` and the thread
    /// the prompt went to, if it was sent.
    pub fn run_now_with_thread(&self, input: &Value) -> Result<(Value, Option<String>), TaskError> {
        let id = super::id_of(input)?;
        let task = self.load(&id)?;
        if task["schedule"]["type"] == "webhook" {
            return Err(TaskError::of(
                &id,
                "Webhook tasks run when their URL receives a request.",
            ));
        }
        match self.run_task(&task, Trigger::Manual, None, None) {
            Ok(ran) => Ok((json!({ "task": ran.task }), ran.thread_id)),
            Err(Stopped::Failed(error)) => Err(error),
            Err(Stopped::Skipped(reason)) => Err(TaskError::of(&id, reason)),
        }
    }

    pub fn run_now(&self, input: &Value) -> Result<Value, TaskError> {
        self.run_now_with_thread(input).map(|(result, _)| result)
    }

    pub(crate) fn run_task(
        &self,
        task: &Value,
        trigger: Trigger,
        delivery: Option<&Delivery<'_>>,
        slot: Option<i64>,
    ) -> Result<Ran, Stopped> {
        let started = self.now();
        let id = text(&task["id"]).to_string();
        if !lock(&self.inner.active).insert(id.clone()) {
            return if trigger == Trigger::Scheduled {
                Ok(Ran {
                    task: task.clone(),
                    thread_id: None,
                    dispatch_failed: false,
                })
            } else {
                Err(TaskError::of(&id, "Schedule task is already running.").into())
            };
        }
        let _reservation = Reservation {
            tasks: self,
            id: id.clone(),
        };
        let ran = self.run_reserved(task, trigger, delivery, slot, started);
        if let Err(Stopped::Failed(error)) = &ran {
            self.release_stuck(
                task,
                started,
                &error.message,
                trigger == Trigger::Scheduled,
                delivery.map(|delivery| delivery.id),
            );
        } else if let Err(Stopped::Skipped(reason)) = &ran {
            self.release_stuck(
                task,
                started,
                reason,
                false,
                delivery.map(|delivery| delivery.id),
            );
        }
        ran
    }

    fn run_reserved(
        &self,
        task: &Value,
        trigger: Trigger,
        delivery: Option<&Delivery<'_>>,
        slot: Option<i64>,
        started: i64,
    ) -> Result<Ran, Stopped> {
        let started_iso = store::iso(started);
        let id = text(&task["id"]).to_string();
        let left = |task: Value| {
            Ok(Ran {
                task,
                thread_id: None,
                dispatch_failed: false,
            })
        };
        // Read again, so a deleted, paused or postponed task does not fire.
        let Some(row) = self.row(&id)? else {
            return match trigger {
                Trigger::Webhook => Err(Stopped::Skipped(
                    "The task was deleted before this delivery ran.".into(),
                )),
                Trigger::Manual => Err(TaskError::of(&id, "Schedule task not found.").into()),
                Trigger::Scheduled => left(task.clone()),
            };
        };
        let active = self.decode(&row)?;
        if let Some(delivery) = delivery
            && self.delivery_completed(delivery.id)?
        {
            let mut done = active;
            done["lastRunStatus"] = json!("succeeded");
            return left(done);
        }
        let instant = |value: &Value| {
            value
                .as_str()
                .and_then(|at| schedule::instant(at, &self.inner.zone))
        };
        if trigger == Trigger::Scheduled
            && (active["enabled"] != true
                || instant(&active["nextRunAt"]).is_none_or(|at| at > started)
                // The clock can step back after the poll picked a later slot.
                || slot.is_some_and(|slot| slot > started))
        {
            return left(active);
        }
        // A busy thread would otherwise collect a copy of the prompt per
        // interval. A read that fails sends as usual.
        let bound = active["threadId"].as_str().map(String::from);
        let checks_queue = trigger == Trigger::Scheduled
            && active["schedule"]["type"] != "once"
            && bound.is_some();
        let changed_since = |service: &Self| -> Result<bool, Stopped> {
            Ok(service
                .find(&id)?
                .is_none_or(|now| now["updatedAt"] != active["updatedAt"]))
        };
        if let Some(thread) = bound.clone().filter(|_| checks_queue) {
            // A promoted message has left the queue; a declined steer that
            // goes back to it is found by the look below.
            if let Some(message) = row.pending_outcome_message_id.clone()
                && send_mode(&active) == "auto"
            {
                let asked = thread.clone();
                let unread = self.database(
                    TaskError::of(&id, "Could not check scheduled steer delivery."),
                    move |conn| has_unread_steer(conn, &asked, &message),
                )?;
                if unread {
                    self.reschedule_missed(&active, started, None)?;
                    return left(active);
                }
            }
            let (task_id, asked) = (id.clone(), thread.clone());
            let fresh = thread_mode(&active) == "fresh_session";
            let occurrence = self
                .database(TaskError::of(&id, "Could not check the queue."), {
                    move |conn| unfinished_occurrence(conn, &task_id, &asked, fresh)
                })
                .unwrap_or_default();
            if let Some(occurrence) = occurrence {
                let promotes = match &occurrence {
                    Occurrence::Queued { message, .. } => {
                        thread_mode(&active) == "continue"
                            && active["sendMode"] == "auto"
                            && !is_slash_command(message)
                    }
                    _ => false,
                };
                // A pause or edit during the look wins over the promotion.
                if promotes && changed_since(self)? {
                    return left(active);
                }
                if let Occurrence::Queued { run_id, .. } = &occurrence
                    && promotes
                {
                    send::steer_queued(
                        &self.inner.writer,
                        self.inner.host.as_ref(),
                        &thread,
                        &format!("scheduled-task-steer-queued:{run_id}:{started_iso}"),
                        run_id,
                    );
                }
                let held = matches!(occurrence, Occurrence::Held).then_some(HELD_OCCURRENCE_ERROR);
                self.reschedule_missed(&active, started, held)?;
                return left(active);
            }
        }
        // Run now and deliveries are asked for, so only timed runs check first.
        let gate = active["gateScript"]
            .as_str()
            .filter(|_| trigger == Trigger::Scheduled);
        if let Some(script) = gate {
            let outcome = self.check_gate(&active, script)?;
            if !matches!(outcome, Gate::Passed) {
                let error = match &outcome {
                    Gate::Failed(error) => Some(error.as_str()),
                    _ => None,
                };
                // A clock stepped back during the gate must not offer the
                // skipped slot again.
                self.reschedule_missed(&active, started.max(self.now()), error)?;
                return left(active);
            }
        }
        // A pause or edit while the checks ran wins.
        if (checks_queue || gate.is_some()) && changed_since(self)? {
            return left(active);
        }
        if delivery.is_some() {
            let reason = if active["createdAt"] != task["createdAt"] {
                Some("The task was replaced before this delivery ran.")
            } else if active["schedule"]["type"] != "webhook" {
                Some("The task's trigger changed before this delivery ran.")
            } else if active["enabled"] != true {
                Some("The task was paused before this delivery ran.")
            } else {
                None
            };
            if let Some(reason) = reason {
                return Err(Stopped::Skipped(reason.into()));
            }
        }
        self.mark_running(&id, &started_iso, delivery.map(|d| d.id))?;
        self.changed();
        self.dispatch_run(&active, trigger, delivery, started)
    }

    fn mark_running(
        &self,
        id: &str,
        started_iso: &str,
        delivery: Option<&str>,
    ) -> Result<(), TaskError> {
        let (task, at, delivery) = (
            id.to_string(),
            started_iso.to_string(),
            delivery.map(String::from),
        );
        let marked = self.database(
            TaskError::of(id, "Could not mark schedule task as running."),
            move |conn| {
                let tx = store::begin(conn)?;
                let marked = tx.execute(
                    "UPDATE scheduled_tasks
                     SET updated_at = ?1, last_run_at = ?1, last_run_webhook_delivery_id = ?2,
                         last_run_status = 'running', last_run_error = NULL, last_run_queued = 0,
                         pending_outcome_thread_id = NULL, pending_outcome_message_id = NULL
                     WHERE task_id = ?3",
                    params![at, delivery, task],
                )?;
                // Recovery tells this delivery from others waiting on the task.
                if let Some(delivery) = &delivery {
                    tx.execute(
                        "UPDATE scheduled_task_webhook_pending SET state = 'running'
                         WHERE delivery_id = ?1",
                        [delivery],
                    )?;
                }
                tx.commit()?;
                Ok(marked)
            },
        )?;
        if marked == 0 {
            return Err(TaskError::of(id, "Schedule task not found."));
        }
        Ok(())
    }

    /// Binds a task's first thread to it. A thread deleted before this landed
    /// has had its cleanup, so it is applied here.
    fn bind_thread(&self, task: &Value, thread_id: &str) {
        let (id, created, project, thread) = (
            text(&task["id"]).to_string(),
            text(&task["createdAt"]).to_string(),
            text(&task["projectId"]).to_string(),
            thread_id.to_string(),
        );
        let failed = || TaskError::new("Could not bind a scheduled task to its first thread.");
        let gone = self.database(failed(), move |conn| {
            conn.execute(
                "UPDATE scheduled_tasks SET thread_id = ?1
                 WHERE task_id = ?2 AND created_at = ?3 AND project_id = ?4
                   AND thread_id IS NULL AND thread_mode != 'new_thread'",
                [&thread, &id, &created, &project],
            )?;
            Ok(store::thread(conn, &thread)?.is_none_or(|found| !found["deletedAt"].is_null()))
        });
        let result = gone.and_then(|gone| {
            if gone {
                self.delete_for_thread(thread_id)
            } else {
                Ok(())
            }
        });
        if let Err(error) = result {
            eprintln!("{}", error.message);
        }
    }

    /// Sends the prompt: a new thread for an unbound task, else into its own.
    fn send_prompt(
        &self,
        task: &Value,
        command_id: &str,
        message_id: &str,
        prompt: &str,
    ) -> Result<(String, bool), String> {
        let id = text(&task["id"]);
        let project = text(&task["projectId"]);
        let Some(thread) = task["threadId"].as_str() else {
            let strategy = self
                .inner
                .host
                .resolve_strategy(project, &task["workspaceStrategy"]);
            let thread = self.inner.host.launch(&json!({
                "commandId": command_id,
                "projectId": project,
                "title": task["title"],
                "titleRenamed": true,
                "modelSelection": task["modelSelection"],
                "runtimeMode": task["runtimeMode"],
                "interactionMode": task["interactionMode"],
                "workspaceStrategy": strategy,
                "initialMessage": {
                    "messageId": message_id,
                    "scheduledTaskId": id,
                    "text": prompt,
                    "attachments": [],
                },
                "createdBy": task["createdBy"],
                "creationSource": task["creationSource"],
            }))?;
            if thread_mode(task) != "new_thread" {
                self.bind_thread(task, &thread);
            }
            return Ok((thread, false));
        };
        let mut message = Outbound {
            project_id: project.to_string(),
            command_id: command_id.to_string(),
            thread_id: thread.to_string(),
            message_id: message_id.to_string(),
            task_id: id.to_string(),
            text: prompt.to_string(),
            mode: send_mode(task).to_string(),
            // The stored model only seeds new threads; a bound run follows the
            // thread's own.
            fresh_context: thread_mode(task) == "fresh_session",
            created_by: text(&task["createdBy"]).to_string(),
            creation_source: text(&task["creationSource"]).to_string(),
        };
        // A bound thread can move to another project while this fires; the
        // same ids replay safely.
        let mut retries = 2;
        loop {
            match send::send(&self.inner.writer, self.inner.host.as_ref(), &message) {
                Ok(queued) => return Ok((thread.to_string(), queued)),
                Err(SendError::Failed(error)) => return Err(error),
                Err(SendError::NotFound) => {
                    let asked = thread.to_string();
                    let moved = self
                        .database(TaskError::new("Could not read the thread."), move |conn| {
                            store::thread(conn, &asked)
                        })
                        .ok()
                        .flatten()
                        .and_then(|found| found["projectId"].as_str().map(String::from))
                        .filter(|now| *now != message.project_id);
                    match moved {
                        Some(now) if retries > 0 => {
                            message.project_id = now;
                            retries -= 1;
                        }
                        _ => {
                            return Err(format!(
                                "Thread {thread} was not found in project {}.",
                                message.project_id
                            ));
                        }
                    }
                }
            }
        }
    }

    /// Whether the thread has moved to another environment for good.
    fn thread_moved_away(&self, thread_id: &str) -> bool {
        let asked = thread_id.to_string();
        self.database(TaskError::new("Could not read the thread."), move |conn| {
            store::thread(conn, &asked)
        })
        .ok()
        .flatten()
        .is_some_and(|thread| thread["handoff"]["state"] == "departed")
    }

    fn dispatch_run(
        &self,
        active: &Value,
        trigger: Trigger,
        delivery: Option<&Delivery<'_>>,
        started: i64,
    ) -> Result<Ran, Stopped> {
        use std::sync::atomic::Ordering;

        let id = text(&active["id"]).to_string();
        let fire_key = match (delivery, trigger) {
            (Some(delivery), _) => format!("{id}:webhook:{}", delivery.id),
            (None, Trigger::Manual) => format!("{id}:{started}:manual"),
            (None, _) => format!("{id}:{started}:scheduled"),
        };
        let command_id = format!("scheduled-task:{fire_key}");
        let message_id = format!("scheduled-task-message:{fire_key}");
        let prompt = delivery.map_or_else(|| text(&active["prompt"]), |delivery| delivery.prompt);
        let mut sent = self.send_prompt(active, &command_id, &message_id, prompt);
        // A lost reply can hide a command that was stored.
        if delivery.is_some() && sent.is_err() {
            let asked = command_id.clone();
            let accepted = self.database(
                TaskError::of(&id, "Could not read the command's receipt."),
                move |conn| store::accepted_thread(conn, &asked),
            );
            match accepted {
                Ok(Some(thread)) => sent = Ok((thread, false)),
                Ok(None) => {}
                Err(error) => {
                    if let Some(delivery) = delivery {
                        delivery.dispatched.store(true, Ordering::Release);
                    }
                    return Err(error.into());
                }
            }
        }
        if let (Some(delivery), Ok(_)) = (delivery, &sent) {
            delivery.dispatched.store(true, Ordering::Release);
        }
        let completed = self.now();
        let moved = sent.is_err()
            && active["threadId"]
                .as_str()
                .is_some_and(|thread| self.thread_moved_away(thread));
        let (thread_id, queued, error) = match sent {
            Ok((thread, queued)) => (Some(thread), queued, None),
            Err(error) => (None, false, Some(error)),
        };
        let record = Record {
            active: active.clone(),
            trigger,
            delivery: delivery.map(|delivery| delivery.id.to_string()),
            started,
            completed,
            thread_id: thread_id.clone(),
            message_id,
            queued,
            error,
            moved,
        };
        let service = self.clone();
        let failure = TaskError::of(
            &id,
            if delivery.is_some() {
                "Could not record webhook completion."
            } else {
                "Could not record schedule task run."
            },
        );
        let failed = failure.clone();
        let (recorded, written) = self
            .inner
            .writer
            .run(move |conn| {
                service
                    .record_run(conn, &record)
                    .map_err(|error| match error {
                        RecordError::Sql(error) => {
                            eprintln!("scheduled tasks: {error}");
                            failed
                        }
                        RecordError::Task(error) => error,
                    })
            })
            .map_err(|_| failure)??;
        if written {
            self.changed();
            if thread_id.is_some() {
                self.check_outcome(&id);
            }
        }
        Ok(Ran {
            task: recorded,
            dispatch_failed: thread_id.is_none(),
            thread_id,
        })
    }

    /// One transaction, so no edit lands between reading the schedule and
    /// writing the run that follows from it.
    fn record_run(&self, conn: &Connection, record: &Record) -> Result<(Value, bool), RecordError> {
        let tx = store::begin(conn)?;
        let active = &record.active;
        let id = text(&active["id"]);
        let started_iso = store::iso(record.started);
        let succeeded = record.error.is_none();
        if let Some(delivery) = &record.delivery
            && succeeded
            && !active["threadId"].is_string()
            && thread_mode(active) != "new_thread"
        {
            tx.execute(
                &format!(
                    "UPDATE scheduled_tasks SET thread_id = {}
                     WHERE task_id = ?3 AND thread_id IS NULL
                       AND last_run_webhook_delivery_id = ?4",
                    recovered_thread()
                ),
                params![Option::<String>::None, Option::<String>::None, id, delivery],
            )?;
        }
        let row = store::find(&tx, id)?;
        let current = row
            .as_ref()
            .map(|row| self.decode(row))
            .transpose()
            .map_err(RecordError::Task)?;
        let source = current.as_ref().unwrap_or(active);
        // An unscheduled run starts a new interval, unless an edit during the
        // run saved a new slot.
        let keep_slot = record.trigger == Trigger::Scheduled
            || !schedule::same(&active["schedule"], &source["schedule"], &self.inner.zone);
        // A save that pointed the task elsewhere mid-run is not refused by
        // the move.
        let moved_off = record.moved && source["threadId"] == active["threadId"];
        let next = if moved_off {
            None
        } else {
            let due = source["nextRunAt"].as_str().filter(|_| keep_slot);
            self.next_after_run(source, Some(&started_iso), record.completed, due)
        };
        let mut completed = source.clone();
        completed["enabled"] = json!(source["enabled"] == true && !moved_off);
        completed["updatedAt"] = json!(store::iso(record.completed));
        completed["lastRunAt"] = json!(started_iso);
        completed["nextRunAt"] = json!(next);
        completed["lastRunStatus"] = json!(if succeeded { "succeeded" } else { "failed" });
        completed["lastRunError"] = json!(record.error);
        completed["lastRunQueued"] = json!(record.queued);
        completed["lastRunInProgress"] = json!(record.thread_id.is_some());
        completed["runCount"] = json!(source["runCount"].as_i64().unwrap_or(0) + 1);
        if current.is_none() {
            tx.commit()?;
            return Ok((completed, false));
        }
        // The guard on the start writes only to the row this run marked, not
        // to one deleted and made again under the same id.
        let complete = |tx: &Connection| {
            let outcome = record.thread_id.as_ref();
            tx.execute(
                "UPDATE scheduled_tasks
                 SET updated_at = ?1, enabled = CASE WHEN ?2 THEN 0 ELSE enabled END,
                     next_run_at = ?3, last_run_status = ?4, last_run_error = ?5,
                     last_run_queued = ?6, pending_outcome_thread_id = ?7,
                     pending_outcome_message_id = ?8, run_count = run_count + 1
                 WHERE task_id = ?9 AND last_run_status = 'running' AND last_run_at = ?10",
                params![
                    store::iso(record.completed),
                    moved_off,
                    completed["nextRunAt"].as_str(),
                    completed["lastRunStatus"].as_str(),
                    record.error,
                    record.queued,
                    outcome,
                    outcome.map(|_| &record.message_id),
                    id,
                    started_iso,
                ],
            )
            .map(|changed| changed > 0)
        };
        let written = match &record.delivery {
            None => complete(&tx)?,
            Some(delivery) => {
                let pending: bool = tx.query_row(
                    "SELECT EXISTS (SELECT 1 FROM scheduled_task_webhook_pending
                       WHERE delivery_id = ?1)",
                    [delivery],
                    |row| row.get(0),
                )?;
                let counted = !pending
                    || tx.execute(
                        "UPDATE scheduled_task_webhook_pending SET state = ?1
                         WHERE delivery_id = ?2 AND state NOT IN ('completed', 'failed')",
                        params![if succeeded { "completed" } else { "failed" }, delivery],
                    )? > 0;
                counted && complete(&tx)?
            }
        };
        // A row made again mid-run is not this run's, so what is stored is
        // reported.
        let recorded = match current {
            Some(current) if !written => current,
            _ => completed,
        };
        tx.commit()?;
        Ok((recorded, written))
    }

    /// Writes an end for a run that failed between being marked and recorded:
    /// a `running` row is never due again.
    fn release_stuck(
        &self,
        task: &Value,
        started: i64,
        message: &str,
        keep_cadence: bool,
        delivery: Option<&str>,
    ) {
        let id = text(&task["id"]).to_string();
        let now = self.now();
        let reread = self.find(&id);
        if matches!(reread, Ok(None)) {
            return;
        }
        let source = reread.ok().flatten().unwrap_or_else(|| task.clone());
        let due = source["nextRunAt"].as_str().filter(|_| keep_cadence);
        let started_iso = store::iso(started);
        let next = self.next_after_run(&source, Some(&started_iso), now, due);
        let [scheduled, manual] = direct_command_ids(&id, started);
        let (message, delivery) = (message.to_string(), delivery.map(String::from));
        let released = self.database(
            TaskError::of(&id, "Could not release stuck schedule task run."),
            move |conn| {
                conn.execute(
                    &format!(
                        "UPDATE scheduled_tasks
                         SET last_run_status = 'failed', last_run_error = ?3,
                             thread_id = {},
                             next_run_at = ?4, updated_at = ?5,
                             run_count = run_count + CASE WHEN EXISTS (
                               SELECT 1 FROM scheduled_task_webhook_pending
                               WHERE delivery_id = ?6 AND state = 'running'
                             ) THEN 0 ELSE 1 END
                         WHERE task_id = ?7 AND last_run_status = 'running'",
                        recovered_thread()
                    ),
                    params![
                        scheduled,
                        manual,
                        message,
                        next,
                        store::iso(now),
                        delivery,
                        id
                    ],
                )
            },
        );
        if released.is_ok_and(|changed| changed > 0) {
            self.changed();
        }
    }

    /// Moves a due task on without running it.
    fn reschedule_missed(
        &self,
        task: &Value,
        now: i64,
        run_error: Option<&str>,
    ) -> Result<(), TaskError> {
        let id = text(&task["id"]).to_string();
        let next = self.next_run_at(
            task["enabled"] == true,
            &task["schedule"],
            now,
            task["nextRunAt"].as_str(),
        );
        let held = |key: &str| task[key].as_str().map(String::from);
        let (id_of, next_was, ran_was, updated_was, status_was, error_was) = (
            id.clone(),
            held("nextRunAt"),
            held("lastRunAt"),
            held("updatedAt"),
            held("lastRunStatus"),
            held("lastRunError"),
        );
        let error = run_error.map(String::from);
        // `task` can be a stale snapshot; a run or edit since moved the row on.
        let updated = self.database(
            TaskError::of(&id, "Could not reschedule missed schedule task run."),
            move |conn| {
                conn.execute(
                    "UPDATE scheduled_tasks
                     SET next_run_at = ?1, updated_at = ?2,
                       last_run_status = CASE
                         WHEN ?3 IS NOT NULL AND last_run_status IS ?4 AND last_run_error IS ?5
                         THEN 'failed' ELSE last_run_status END,
                       last_run_error = CASE
                         WHEN ?3 IS NOT NULL AND last_run_status IS ?4 AND last_run_error IS ?5
                         THEN ?3 ELSE last_run_error END
                     WHERE task_id = ?6 AND next_run_at IS ?7 AND last_run_at IS ?8
                       AND updated_at = ?9",
                    params![
                        next,
                        store::iso(now),
                        error,
                        status_was,
                        error_was,
                        id_of,
                        next_was,
                        ran_was,
                        updated_was
                    ],
                )
            },
        )?;
        if updated > 0 {
            self.changed();
        }
        Ok(())
    }

    fn check_gate(&self, task: &Value, script: &str) -> Result<Gate, TaskError> {
        // A bound run works in its thread's folder.
        let thread_id = task["threadId"].as_str().map(String::from);
        let project = text(&task["projectId"]).to_string();
        let failed = || TaskError::new("Could not read the gate script's folder.");
        let (thread, root) = self.database(failed(), {
            let thread_id = thread_id.clone();
            move |conn| {
                let thread = match &thread_id {
                    Some(id) => store::thread(conn, id)?,
                    None => None,
                };
                let project = thread
                    .as_ref()
                    .and_then(|thread| thread["projectId"].as_str())
                    .unwrap_or(&project)
                    .to_string();
                let root: Option<String> = conn
                    .query_row(
                        "SELECT workspace_root FROM projection_projects
                         WHERE project_id = ?1 AND deleted_at IS NULL",
                        [project],
                        |row| row.get(0),
                    )
                    .optional()?;
                Ok((thread, root))
            }
        })?;
        if thread_id.is_some() && thread.is_none() {
            return Ok(Gate::Failed(
                "Could not find the thread for the gate script.".into(),
            ));
        }
        let strategy = &task["workspaceStrategy"];
        let worktree = match &thread {
            Some(thread) => thread["worktreePath"].as_str(),
            None => strategy["worktreePath"]
                .as_str()
                .filter(|_| strategy["type"] == "existing_worktree"),
        };
        let Some(folder) = worktree.map(String::from).or_else(|| root.clone()) else {
            return Ok(Gate::Failed(
                "Could not find the project folder for the gate script.".into(),
            ));
        };
        let mut used = folder.clone();
        let mut ran = run_script(&folder, script);
        // Cleanup removes a thread's worktree but keeps its path; only a run
        // makes it again.
        if ran.is_err()
            && thread.is_some()
            && let Some(root) = root.filter(|root| *root != folder)
        {
            ran = run_script(&root, script);
            used = root;
        }
        Ok(match ran {
            Ok(Some(0)) => Gate::Passed,
            Ok(Some(_)) => Gate::Skipped,
            Ok(None) => Gate::Failed("Gate script timed out after 60 seconds.".into()),
            Err(_) => {
                let shell = if cfg!(windows) { "cmd.exe" } else { "/bin/sh" };
                Gate::Failed(format!(
                    "Gate script could not run: Failed to spawn process '{shell}' in '{used}'"
                ))
            }
        })
    }

    /// Ends the runs a dead server left `running`, which are never due again.
    pub fn recover(&self) {
        let failed = || TaskError::new("Could not reset interrupted schedule task runs.");
        let rows = self.database(failed(), store::all).unwrap_or_default();
        let stuck: Vec<_> = rows
            .into_iter()
            .filter(|row| row.last_run_status == "running")
            .collect();
        if stuck.is_empty() {
            return;
        }
        let now = self.now();
        for row in stuck {
            let result = match self.decode(&row) {
                Ok(task) => self.recover_task(&row.task_id, &task, now),
                Err(error) => {
                    eprintln!("{}", error.message);
                    self.recover_unreadable(&row.task_id, now)
                }
            };
            if let Err(error) = result {
                eprintln!("{}", error.message);
            }
        }
        self.changed();
    }

    fn recover_unreadable(&self, id: &str, now: i64) -> Result<(), TaskError> {
        let asked = id.to_string();
        self.database(
            TaskError::of(id, "Could not reset an interrupted run."),
            move |conn| {
                conn.execute(
                    "UPDATE scheduled_tasks
                     SET last_run_status = 'failed', last_run_error = ?1, updated_at = ?2,
                         run_count = run_count + CASE WHEN EXISTS (
                           SELECT 1 FROM scheduled_task_webhook_pending
                           WHERE task_id IS ?3 AND state = 'running'
                             AND delivery_id = scheduled_tasks.last_run_webhook_delivery_id
                         ) THEN 0 ELSE 1 END
                     WHERE task_id IS ?3 AND last_run_status = 'running'",
                    params![INTERRUPTED, store::iso(now), asked],
                )
                .map(drop)
            },
        )
    }

    fn recover_task(&self, id: &str, task: &Value, now: i64) -> Result<(), TaskError> {
        let zone = &self.inner.zone;
        let instant = |value: &Value| value.as_str().and_then(|at| schedule::instant(at, zone));
        let timed = &task["schedule"];
        let enabled = task["enabled"] == true;
        let started = instant(&task["lastRunAt"]);
        // A clock stepped back across the interrupted slot must not hide it.
        let recovery = started.map_or(now, |started| started.max(now));
        let slot = enabled
            .then(|| schedule::current_slot(timed, recovery, zone))
            .flatten();
        let scheduled = instant(&task["nextRunAt"]);
        // A slot still on time that came after the interrupted run started was
        // never sent, unless an edit during the run saved a later one.
        let later = slot.and_then(|slot| schedule::next_run(timed, slot, None, zone));
        let never_sent = slot.filter(|slot| {
            started.is_some_and(|started| started < *slot)
                && !later.is_some_and(|later| scheduled.is_some_and(|at| at >= later))
        });
        let next = match never_sent {
            Some(slot) => Some(store::iso(slot)),
            None => {
                let last = task["lastRunAt"].as_str();
                self.next_after_run(task, last, now, None)
            }
        };
        let interval_slot = enabled && timed["type"] == "interval" && scheduled.is_some();
        // A run that was due when it started commits its dispatch with a
        // receipt; without one it runs again.
        let retry_at = if next.is_none() && enabled && timed["type"] == "once" {
            instant(&timed["runAt"])
        } else if let Some(slot) = slot.filter(|slot| {
            started.is_some_and(|started| started >= *slot)
                && scheduled.is_some_and(|at| at <= *slot)
        }) {
            Some(slot)
        } else if interval_slot {
            scheduled.filter(|at| started.is_some_and(|started| *at <= started))
        } else {
            None
        };
        let commands = started.map(|started| direct_command_ids(id, started));
        let next_cadence = self.next_after_run(
            task,
            task["lastRunAt"].as_str(),
            now,
            task["nextRunAt"].as_str(),
        );
        let [first, second] = commands
            .clone()
            .map_or([None, None], |[a, b]| [Some(a), Some(b)]);
        let task_id = id.to_string();
        let asks = (retry_at.is_some() || interval_slot) && commands.is_some();
        self.database(
            TaskError::of(id, "Could not reset an interrupted run."),
            move |conn| {
                // Unknown, when the receipts cannot be read: nothing is rerun.
                let accepted: Option<Vec<String>> = if asks {
                    conn.prepare(
                        "SELECT command_id FROM orchestration_command_receipts
                         WHERE status = 'accepted' AND command_id IN (?1, ?2)",
                    )
                    .and_then(|mut statement| {
                        statement
                            .query_map(params![first, second], |row| row.get(0))?
                            .collect()
                    })
                    .ok()
                } else {
                    Some(Vec::new())
                };
                let retry =
                    retry_at.filter(|_| asks && accepted.as_ref().is_some_and(Vec::is_empty));
                // A dispatched scheduled run keeps its slot's cadence.
                let keep = accepted
                    .iter()
                    .flatten()
                    .any(|command| command.ends_with(":scheduled"));
                let next = match retry {
                    Some(at) => Some(store::iso(at)),
                    None if keep => next_cadence,
                    None => next,
                };
                conn.execute(
                    &format!(
                        "UPDATE scheduled_tasks
                         SET last_run_status = 'failed', last_run_error = ?3,
                             thread_id = {},
                             next_run_at = ?4, updated_at = ?5,
                             run_count = run_count + CASE WHEN ?6 THEN 0 WHEN EXISTS (
                               SELECT 1 FROM scheduled_task_webhook_pending
                               WHERE task_id IS ?7 AND state = 'running'
                                 AND delivery_id = scheduled_tasks.last_run_webhook_delivery_id
                             ) THEN 0 ELSE 1 END
                         WHERE task_id IS ?7 AND last_run_status = 'running'",
                        recovered_thread()
                    ),
                    params![
                        first,
                        second,
                        INTERRUPTED,
                        next,
                        store::iso(now),
                        retry.is_some(),
                        task_id
                    ],
                )
                .map(drop)
            },
        )
    }
}

/// What a finished dispatch leaves to write.
struct Record {
    active: Value,
    trigger: Trigger,
    delivery: Option<String>,
    started: i64,
    completed: i64,
    /// Where the prompt went; none when it did not.
    thread_id: Option<String>,
    message_id: String,
    queued: bool,
    error: Option<String>,
    moved: bool,
}

enum RecordError {
    Sql(rusqlite::Error),
    Task(TaskError),
}

impl From<rusqlite::Error> for RecordError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sql(error)
    }
}
