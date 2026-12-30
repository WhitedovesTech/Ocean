//! The service on a real database, with a clock the test moves and a stand-in
//! for the server behind it.
#![allow(
    clippy::expect_used,
    clippy::panic,
    reason = "a test stops where it fails"
)]

use std::path::PathBuf;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicI64, Ordering},
    mpsc,
};

use jiff::tz::TimeZone;
use rusqlite::{Connection, params};
use serde_json::{Value, json};

use super::{Delivered, Host, Incoming, Job, ScheduledTasks, lock, store, template::Request};
use crate::writer::WriterHandle;

#[derive(Default)]
struct Calls {
    launched: Vec<Value>,
    dispatched: Vec<Value>,
}

#[derive(Default)]
struct Behaviour {
    /// Launches fail with this.
    refuse: Option<String>,
    /// A launch says it started, then waits to be let go.
    gate: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
}

struct StandIn {
    database: PathBuf,
    calls: Arc<Mutex<Calls>>,
    behaviour: Arc<Mutex<Behaviour>>,
}

fn thread_row(conn: &Connection, id: &str, project: &str, deleted: bool, archived: bool) {
    let mark = |set: bool| set.then_some("2026-01-01T00:00:00.000Z");
    let payload = json!({
        "id": id, "projectId": project,
        "deletedAt": mark(deleted), "archivedAt": mark(archived),
    });
    conn.execute(
        "INSERT OR REPLACE INTO orchestration_v2_projection_threads
           (thread_id, project_id, title, default_provider, runtime_mode, interaction_mode,
            created_at, updated_at, archived_at, deleted_at, payload_json)
         VALUES (?1, ?2, 't', 'codex', 'full-access', 'default', 'x', 'x', ?3, ?4, ?5)",
        params![
            id,
            project,
            mark(archived),
            mark(deleted),
            payload.to_string()
        ],
    )
    .expect("thread row");
}

impl Host for StandIn {
    fn launch(&self, input: &Value) -> Result<String, String> {
        lock(&self.calls).launched.push(input.clone());
        let gate = lock(&self.behaviour).gate.take();
        if let Some((started, go)) = gate {
            started.send(()).expect("report start");
            go.recv().expect("wait to go on");
        }
        if let Some(error) = lock(&self.behaviour).refuse.clone() {
            return Err(error);
        }
        let thread = format!("thread:{}", lock(&self.calls).launched.len());
        let conn = Connection::open(&self.database).expect("database");
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .expect("busy timeout");
        thread_row(
            &conn,
            &thread,
            input["projectId"].as_str().expect("project"),
            false,
            false,
        );
        Ok(thread)
    }

    fn dispatch(&self, command: Value) -> Result<(), String> {
        lock(&self.calls).dispatched.push(command);
        Ok(())
    }

    fn resolve_strategy(&self, _project: &str, strategy: &Value) -> Value {
        strategy.clone()
    }

    fn instance_enabled(&self, _project: &str, _instance: &str) -> bool {
        true
    }

    fn take_secret(&self, _reference: &str, _project: &str) -> Result<String, &'static str> {
        Err("That secretRef was already used or does not exist.")
    }
}

struct World {
    folder: PathBuf,
    clock: Arc<AtomicI64>,
    calls: Arc<Mutex<Calls>>,
    behaviour: Arc<Mutex<Behaviour>>,
    zone: &'static str,
    tasks: ScheduledTasks,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.folder);
    }
}

fn at(written: &str) -> i64 {
    written
        .parse::<jiff::Timestamp>()
        .expect("instant")
        .as_millisecond()
}

impl World {
    fn open(zone: &'static str, now: &str) -> Self {
        let folder = std::env::temp_dir().join(format!("ocean-scheduled-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&folder).expect("folder");
        let database = folder.join("state.sqlite");
        Connection::open(&database)
            .expect("database")
            .execute_batch(include_str!("../schema.sql"))
            .expect("schema");
        let clock = Arc::new(AtomicI64::new(at(now)));
        let calls: Arc<Mutex<Calls>> = Arc::default();
        let behaviour: Arc<Mutex<Behaviour>> = Arc::default();
        let tasks = Self::serve(&database, zone, &clock, &calls, &behaviour);
        Self {
            folder,
            clock,
            calls,
            behaviour,
            zone,
            tasks,
        }
    }

    fn serve(
        database: &std::path::Path,
        zone: &str,
        clock: &Arc<AtomicI64>,
        calls: &Arc<Mutex<Calls>>,
        behaviour: &Arc<Mutex<Behaviour>>,
    ) -> ScheduledTasks {
        let writer =
            WriterHandle::open_without_owner_lock_for_test(database.to_path_buf()).expect("writer");
        let host = StandIn {
            database: database.to_path_buf(),
            calls: calls.clone(),
            behaviour: behaviour.clone(),
        };
        let clock = clock.clone();
        ScheduledTasks::new(
            writer,
            Box::new(host),
            Arc::new(move || clock.load(Ordering::SeqCst)),
            TimeZone::get(zone).expect("zone"),
        )
    }

    /// Another server on the same database, as after the app was closed.
    fn reopen(&mut self) {
        self.tasks = Self::serve(
            &self.folder.join("state.sqlite"),
            self.zone,
            &self.clock,
            &self.calls,
            &self.behaviour,
        );
        self.tasks.recover();
    }

    fn set(&self, now: &str) {
        self.clock.store(at(now), Ordering::SeqCst);
    }

    fn sql<T: std::marker::Send + 'static>(
        &self,
        job: impl FnOnce(&Connection) -> T + std::marker::Send + 'static,
    ) -> T {
        self.tasks.inner.writer.run(job).expect("writer")
    }

    fn create(&self, schedule: Value, extra: Value) -> String {
        let mut input = json!({
            "title": "Task", "prompt": "Do it", "enabled": true, "schedule": schedule,
            "projectId": "project:1", "workspaceStrategy": {"type": "root"},
            "modelSelection": {"instanceId": "codex", "model": "m"},
            "runtimeMode": "full-access", "interactionMode": "default",
        });
        for (key, value) in extra.as_object().expect("extra") {
            input[key] = value.clone();
        }
        let saved = self.tasks.upsert(&input).expect("saved");
        saved["task"]["id"].as_str().expect("id").to_string()
    }

    fn task(&self, id: &str) -> Value {
        self.tasks.find(id).expect("read").expect("task")
    }

    /// One scheduler pass with its work done, and how many runs it started.
    fn pass(&self) -> usize {
        let jobs = self.tasks.tick();
        let started = jobs.len();
        for job in jobs {
            self.tasks.run_job(job);
        }
        started
    }

    fn launches(&self) -> usize {
        lock(&self.calls).launched.len()
    }
}

fn daily(time: &str) -> Value {
    json!({"type": "fixed_time", "timeOfDay": time})
}

fn hourly() -> Value {
    json!({"type": "interval", "everyMs": 3_600_000})
}

#[test]
fn a_run_on_time_starts_a_chat_once() {
    let world = World::open("UTC", "2026-06-01T08:00:00Z");
    let id = world.create(daily("09:00"), json!({}));
    assert_eq!(world.task(&id)["nextRunAt"], "2026-06-01T09:00:00.000Z");
    assert_eq!(world.pass(), 0);
    world.set("2026-06-01T09:00:00Z");
    assert_eq!(world.pass(), 1);
    assert_eq!(world.pass(), 0, "the same slot does not run again");
    let task = world.task(&id);
    assert_eq!(task["lastRunStatus"], "succeeded");
    assert_eq!(task["nextRunAt"], "2026-06-02T09:00:00.000Z");
    assert_eq!(task["runCount"], 1);
    let calls = lock(&world.calls);
    assert_eq!(calls.launched.len(), 1);
    assert_eq!(calls.launched[0]["initialMessage"]["text"], "Do it");
    assert_eq!(
        calls.launched[0]["commandId"],
        format!(
            "scheduled-task:{id}:{}:scheduled",
            at("2026-06-01T09:00:00Z")
        )
    );
}

#[test]
fn a_slot_slept_through_is_sent_while_it_is_recent_and_skipped_after() {
    let world = World::open("UTC", "2026-06-01T08:00:00Z");
    let id = world.create(daily("09:00"), json!({}));
    // Asleep over the slot, awake five minutes later.
    world.set("2026-06-01T09:05:00Z");
    assert_eq!(world.pass(), 1);
    assert_eq!(world.task(&id)["lastRunStatus"], "succeeded");
    // The next day the PC comes back two hours late.
    world.set("2026-06-02T11:00:00Z");
    assert_eq!(world.pass(), 0);
    let task = world.task(&id);
    assert_eq!(task["lastRunStatus"], "failed");
    assert_eq!(
        task["lastRunError"],
        "Missed a scheduled run because the server was not running at that time."
    );
    assert_eq!(task["nextRunAt"], "2026-06-03T09:00:00.000Z");
    assert_eq!(world.launches(), 1);
}

#[test]
fn slots_passed_while_closed_run_once() {
    let mut world = World::open("UTC", "2026-06-01T08:00:00Z");
    let interval = world.create(hourly(), json!({}));
    let once = world.create(
        json!({"type": "once", "runAt": "2026-06-01T08:30:00Z"}),
        json!({}),
    );
    // Closed for five and a half hours.
    world.set("2026-06-01T13:30:00Z");
    world.reopen();
    assert_eq!(world.pass(), 2);
    assert_eq!(world.pass(), 0);
    assert_eq!(world.launches(), 2);
    // The interval keeps its cadence from the slot that was due.
    assert_eq!(
        world.task(&interval)["nextRunAt"],
        "2026-06-01T14:00:00.000Z"
    );
    assert_eq!(world.task(&once)["nextRunAt"], Value::Null);
}

#[test]
fn a_clock_change_neither_skips_nor_repeats_a_slot() {
    // 02:30 does not exist on the day the clocks go forward.
    let world = World::open("Europe/Berlin", "2027-03-28T00:00:00Z");
    let id = world.create(daily("02:30"), json!({}));
    assert_eq!(world.task(&id)["nextRunAt"], "2027-03-28T01:30:00.000Z");
    world.set("2027-03-28T01:30:00Z");
    assert_eq!(world.pass(), 1);
    assert_eq!(world.task(&id)["nextRunAt"], "2027-03-29T00:30:00.000Z");
    // It happens twice on the day they go back, and runs the first time only.
    let world = World::open("Europe/Berlin", "2026-10-24T23:00:00Z");
    let id = world.create(daily("02:30"), json!({}));
    assert_eq!(world.task(&id)["nextRunAt"], "2026-10-25T00:30:00.000Z");
    world.set("2026-10-25T00:30:00Z");
    assert_eq!(world.pass(), 1);
    world.set("2026-10-25T01:30:00Z");
    assert_eq!(world.pass(), 0);
    assert_eq!(world.task(&id)["nextRunAt"], "2026-10-26T01:30:00.000Z");
    assert_eq!(world.launches(), 1);
}

#[test]
fn a_clock_stepped_back_does_not_run_a_slot_again() {
    let world = World::open("UTC", "2026-06-01T08:59:00Z");
    let id = world.create(daily("09:00"), json!({}));
    world.set("2026-06-01T09:00:01Z");
    assert_eq!(world.pass(), 1);
    world.set("2026-06-01T08:59:30Z");
    assert_eq!(world.pass(), 0);
    world.set("2026-06-01T09:00:30Z");
    assert_eq!(world.pass(), 0);
    assert_eq!(world.task(&id)["nextRunAt"], "2026-06-02T09:00:00.000Z");
    assert_eq!(world.launches(), 1);
}

#[test]
fn two_starts_at_once_send_one_prompt() {
    let world = World::open("UTC", "2026-06-01T08:00:00Z");
    let id = world.create(hourly(), json!({}));
    world.set("2026-06-01T09:00:00Z");
    let (started, has_started) = mpsc::channel();
    let (go, may_go) = mpsc::channel();
    lock(&world.behaviour).gate = Some((started, may_go));
    let due = world.tasks.tick();
    let again = world.tasks.tick();
    assert_eq!((due.len(), again.len()), (1, 1), "both passes saw it due");
    let tasks = world.tasks.clone();
    let first = std::thread::spawn(move || {
        for job in due {
            tasks.run_job(job);
        }
    });
    has_started.recv().expect("the first run is under way");
    let refused = world.tasks.run_now(&json!({ "id": id })).expect_err("busy");
    assert_eq!(refused.message, "Schedule task is already running.");
    for job in again {
        world.tasks.run_job(job);
    }
    assert!(world.tasks.tick().is_empty(), "a running task is not due");
    go.send(()).expect("let the first finish");
    first.join().expect("first run");
    assert_eq!(world.launches(), 1);
    assert_eq!(world.task(&id)["runCount"], 1);
    // A pass held over from before the run finds it done.
    let task = world.task(&id);
    world.tasks.run_job(Job::Run {
        task,
        slot: at("2026-06-01T09:00:00Z"),
    });
    assert_eq!(world.launches(), 1);
}

#[test]
fn a_run_that_fails_says_why_and_waits_for_the_next_slot() {
    let world = World::open("UTC", "2026-06-01T08:00:00Z");
    let id = world.create(daily("09:00"), json!({}));
    lock(&world.behaviour).refuse = Some("Project not found.".into());
    world.set("2026-06-01T09:00:00Z");
    assert_eq!(world.pass(), 1);
    assert_eq!(world.pass(), 0);
    let task = world.task(&id);
    assert_eq!(task["lastRunStatus"], "failed");
    assert_eq!(task["lastRunError"], "Project not found.");
    assert_eq!(task["nextRunAt"], "2026-06-02T09:00:00.000Z");
    assert!(task.get("lastRunInProgress").is_none_or(|v| v == false));
}

/// Marks a task as a server that died mid-run would leave it.
fn die_mid_run(world: &World, id: &str, started: &str, accepted: Option<&str>) {
    let (id, started_iso) = (id.to_string(), store::iso(at(started)));
    let command = format!("scheduled-task:{id}:{}:scheduled", at(started));
    let thread = accepted.map(String::from);
    world.sql(move |conn| {
        conn.execute(
            "UPDATE scheduled_tasks SET last_run_status = 'running', last_run_at = ?1,
               updated_at = ?1 WHERE task_id = ?2",
            params![started_iso, id],
        )
        .expect("mark running");
        if let Some(thread) = thread {
            thread_row(conn, &thread, "project:1", false, false);
            conn.execute(
                "INSERT INTO orchestration_command_receipts
                   (command_id, aggregate_kind, aggregate_id, accepted_at, result_sequence,
                    status, command_type)
                 VALUES (?1, 'thread', ?2, 'x', 1, 'accepted', 'thread.create')",
                params![command, thread],
            )
            .expect("receipt");
        }
    });
}

#[test]
fn a_run_cut_short_is_sent_again_only_when_nothing_was_sent() {
    let mut world = World::open("UTC", "2026-06-01T08:00:00Z");
    let lost = world.create(daily("09:00"), json!({}));
    let sent = world.create(daily("09:00"), json!({"threadMode": "continue"}));
    die_mid_run(&world, &lost, "2026-06-01T09:00:00Z", None);
    die_mid_run(&world, &sent, "2026-06-01T09:00:00Z", Some("thread:kept"));
    world.set("2026-06-01T09:02:00Z");
    world.reopen();
    let lost_task = world.task(&lost);
    assert_eq!(
        lost_task["lastRunError"],
        "Run was interrupted by a server restart."
    );
    assert_eq!(lost_task["nextRunAt"], "2026-06-01T09:00:00.000Z");
    let sent_task = world.task(&sent);
    assert_eq!(sent_task["threadId"], "thread:kept");
    assert_eq!(sent_task["nextRunAt"], "2026-06-02T09:00:00.000Z");
    assert_eq!(world.pass(), 1, "only the lost one");
    assert_eq!(world.launches(), 1);
}

#[test]
fn a_thread_that_is_gone_or_moved_takes_its_task_with_it() {
    let world = World::open("UTC", "2026-06-01T08:00:00Z");
    world.sql(|conn| {
        thread_row(conn, "thread:moves", "project:1", false, false);
        thread_row(conn, "thread:goes", "project:1", false, false);
        thread_row(conn, "thread:archived", "project:1", false, true);
    });
    let moves = world.create(hourly(), json!({"threadId": "thread:moves"}));
    let goes = world.create(hourly(), json!({"threadId": "thread:goes"}));
    let refused = |thread: &str| {
        world
            .tasks
            .upsert(&json!({
                "title": "T", "prompt": "P", "enabled": true, "schedule": hourly(),
                "projectId": "project:1", "threadId": thread,
                "workspaceStrategy": {"type": "root"},
                "modelSelection": {"instanceId": "codex", "model": "m"},
                "runtimeMode": "full-access", "interactionMode": "default",
            }))
            .expect_err("refused")
            .message
    };
    assert_eq!(refused("thread:nowhere"), "That thread no longer exists.");
    assert_eq!(
        refused("thread:archived"),
        "That thread is archived. Unarchive it or pick another destination."
    );
    world.sql(|conn| {
        thread_row(conn, "thread:moves", "project:2", false, false);
        thread_row(conn, "thread:goes", "project:1", true, false);
    });
    world.tasks.follow_threads().expect("followed");
    assert_eq!(world.task(&moves)["projectId"], "project:2");
    assert_eq!(world.tasks.find(&goes).expect("read"), None);
}

#[test]
fn a_run_into_an_archived_thread_fails() {
    let world = World::open("UTC", "2026-06-01T08:00:00Z");
    world.sql(|conn| thread_row(conn, "thread:1", "project:1", false, false));
    let id = world.create(hourly(), json!({"threadId": "thread:1"}));
    world.sql(|conn| thread_row(conn, "thread:1", "project:1", false, true));
    world.set("2026-06-01T09:00:00Z");
    assert_eq!(world.pass(), 1);
    let task = world.task(&id);
    assert_eq!(task["lastRunStatus"], "failed");
    assert_eq!(
        task["lastRunError"],
        "Thread thread:1 is archived and cannot receive messages."
    );
    assert!(lock(&world.calls).dispatched.is_empty());
}

fn request(world: &World, id: &str, token: &str, body: &str) -> (Delivered, Option<Job>) {
    world
        .tasks
        .trigger_webhook(Incoming {
            hook_id: id.to_string(),
            token: token.to_string(),
            request: Request {
                method: "POST".into(),
                headers: vec![("content-type".into(), "application/json".into())],
                body_text: body.into(),
                ..Request::default()
            },
            body: body.as_bytes().to_vec(),
            relay_delivery_id: None,
            received_at: None,
        })
        .expect("answered")
}

fn token(task: &Value) -> String {
    let path = task["webhook"]["path"].as_str().expect("path");
    path.rsplit('/').next().expect("token").to_string()
}

#[test]
fn a_webhook_needs_its_token_and_a_rotated_one_stops_working() {
    let world = World::open("UTC", "2026-06-01T08:00:00Z");
    let id = world.create(
        json!({"type": "webhook", "signature": null}),
        json!({"prompt": "Got {{body.n}}"}),
    );
    let first = token(&world.task(&id));
    assert_eq!(first.len(), 43);
    assert_eq!(request(&world, &id, "wrong", "{}").0, Delivered::NotFound);
    assert_eq!(
        request(&world, "no-task", &first, "{}").0,
        Delivered::NotFound
    );
    let (answer, job) = request(&world, &id, &first, r#"{"n":7}"#);
    assert!(matches!(
        answer,
        Delivered::Accepted {
            outcome: "accepted",
            ..
        }
    ));
    world.tasks.run_job(job.expect("a run"));
    let calls = lock(&world.calls);
    let prompt = calls.launched[0]["initialMessage"]["text"]
        .as_str()
        .expect("prompt");
    assert!(prompt.starts_with("Got <webhook-data-"), "{prompt}");
    drop(calls);
    world
        .tasks
        .rotate_webhook_token(&json!({ "id": id }))
        .expect("rotated");
    assert_eq!(request(&world, &id, &first, "{}").0, Delivered::NotFound);
    let second = token(&world.task(&id));
    assert_ne!(first, second);
    assert!(matches!(
        request(&world, &id, &second, "{}").0,
        Delivered::Accepted { .. }
    ));
}

#[test]
fn held_requests_run_once_their_window_passes() {
    let world = World::open("UTC", "2026-06-01T08:00:00Z");
    let id = world.create(
        json!({"type": "webhook", "signature": null, "dedupe": {
            "coalesceKey": "{{body.pr}}", "replayKey": "{{body.event}}",
            "coalesceWindowSeconds": 60,
        }}),
        json!({"prompt": "{{body.event}}"}),
    );
    let token = token(&world.task(&id));
    let send = |event: &str| {
        let body = json!({"pr": 1, "event": event}).to_string();
        match request(&world, &id, &token, &body).0 {
            Delivered::Accepted { outcome, .. } => outcome,
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(send("a"), "accepted");
    assert_eq!(send("b"), "coalesced");
    assert_eq!(send("b"), "duplicate");
    assert_eq!(world.pass(), 0, "the window is still open");
    world.set("2026-06-01T08:01:00Z");
    assert_eq!(world.pass(), 1);
    assert_eq!(world.pass(), 0);
    let calls = lock(&world.calls);
    assert_eq!(calls.launched.len(), 1);
    let prompt = calls.launched[0]["initialMessage"]["text"]
        .as_str()
        .expect("prompt");
    assert!(
        prompt.contains(">b<"),
        "the newest request is sent: {prompt}"
    );
}

#[test]
fn a_flood_of_requests_fills_the_queue_and_no_more() {
    let world = World::open("UTC", "2026-06-01T08:00:00Z");
    let id = world.create(json!({"type": "webhook", "signature": null}), json!({}));
    let token = token(&world.task(&id));
    let mut waiting = Vec::new();
    for _ in 0..20 {
        let (answer, job) = request(&world, &id, &token, "{}");
        assert!(matches!(answer, Delivered::Accepted { .. }));
        waiting.push(job.expect("a run"));
    }
    assert_eq!(
        request(&world, &id, &token, "{}").0,
        Delivered::RateLimited("queue_full")
    );
    // A run that is dropped leaves the queue to the next.
    drop(waiting.remove(0));
    assert!(matches!(
        request(&world, &id, &token, "{}").0,
        Delivered::Accepted { .. }
    ));
}
