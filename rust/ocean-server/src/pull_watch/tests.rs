//! The sync on a real database, with a clock the test moves and a stand-in
//! host that stores snapshots as the engine does.
#![allow(clippy::expect_used, reason = "a test stops where it fails")]

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicI64, Ordering},
};

use ocean_orchestrator::Settings;
use rusqlite::{Connection, params};
use serde_json::{Value, json};

use super::{Failed, Host, PullRequests, lock, sync::Scope, watch::Trigger};
use crate::{
    orchestrator::engine::{Engine, EngineConfig, NoResources, SystemIds},
    scheduled::iso,
    writer::WriterHandle,
};

#[derive(Default)]
struct Fake {
    /// What the host answers for each number.
    pulls: HashMap<u64, Result<Value, Failed>>,
    read: Vec<u64>,
    dispatched: Vec<Value>,
    /// The real engine, for the commands a stand-in cannot apply.
    engine: Option<Arc<Engine>>,
    /// Run during the next summary read, as a call arriving meanwhile would.
    meanwhile: Option<Box<dyn FnOnce() + Send>>,
    project: Option<(String, String)>,
}

struct StandIn {
    database: PathBuf,
    fake: Arc<Mutex<Fake>>,
}

impl Host for StandIn {
    fn summary(&self, reference: &Value) -> Result<Value, Failed> {
        let meanwhile = lock(&self.fake).meanwhile.take();
        if let Some(meanwhile) = meanwhile {
            meanwhile();
        }
        let number = reference["number"].as_u64().expect("number");
        let mut fake = lock(&self.fake);
        fake.read.push(number);
        fake.pulls
            .get(&number)
            .cloned()
            .unwrap_or(Err(Failed::NotFound))
    }

    fn stack(&self, _reference: &Value) -> Result<Value, Failed> {
        Ok(Value::Null)
    }

    fn invalidate(&self, _reference: &Value) {}

    fn refresh_views(&self, _reference: &Value) {}

    fn detail(&self, reference: &Value) -> Result<Value, Failed> {
        self.summary(reference)
    }

    fn activity(&self, _reference: &Value, _cursor: Option<&Value>) -> Result<Value, Failed> {
        Err(Failed::Other)
    }

    fn thread_comments(
        &self,
        _reference: &Value,
        _thread_id: &str,
        _cursor: &str,
    ) -> Result<Value, Failed> {
        Err(Failed::Other)
    }

    fn fingerprint(&self, _reference: &Value) -> Result<Option<(String, String)>, Failed> {
        Ok(None)
    }

    fn project_repository(&self, _project_id: &str) -> Option<(String, String)> {
        lock(&self.fake).project.clone()
    }

    fn dispatch(&self, command: Value) -> Result<(), String> {
        let engine = lock(&self.fake).engine.clone();
        if let Some(engine) = engine {
            return engine
                .dispatch(command)
                .map(|_| ())
                .map_err(|error| error.to_string());
        }
        if command["type"] == "thread.pull-request-link.sync" {
            let conn = Connection::open(&self.database).expect("database");
            conn.busy_timeout(std::time::Duration::from_secs(5))
                .expect("busy timeout");
            let id = command["threadId"].as_str().expect("thread");
            let payload: String = conn
                .query_row(
                    "SELECT payload_json FROM orchestration_v2_projection_threads
                     WHERE thread_id = ?1",
                    [id],
                    |row| row.get(0),
                )
                .expect("thread");
            let mut thread: Value = serde_json::from_str(&payload).expect("payload");
            for link in thread["pullRequests"].as_array_mut().expect("links") {
                if link["number"] == command["number"] {
                    link["snapshot"] = command["snapshot"].clone();
                    link["stack"] = command["stack"].clone();
                }
            }
            conn.execute(
                "UPDATE orchestration_v2_projection_threads SET payload_json = ?1
                 WHERE thread_id = ?2",
                params![thread.to_string(), id],
            )
            .expect("store");
        }
        lock(&self.fake).dispatched.push(command);
        Ok(())
    }
}

struct World {
    folder: PathBuf,
    clock: Arc<AtomicI64>,
    fake: Arc<Mutex<Fake>>,
    pulls: PullRequests,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.folder);
    }
}

const NOON: i64 = 1_780_315_200_000;
const MINUTE: i64 = 60_000;

impl World {
    fn open() -> Self {
        let folder = std::env::temp_dir().join(format!("ocean-pulls-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&folder).expect("folder");
        let database = folder.join("state.sqlite");
        Connection::open(&database)
            .expect("database")
            .execute_batch(include_str!("../schema.sql"))
            .expect("schema");
        let writer =
            WriterHandle::open_without_owner_lock_for_test(database.clone()).expect("writer");
        let clock = Arc::new(AtomicI64::new(NOON));
        let fake: Arc<Mutex<Fake>> = Arc::default();
        let host = StandIn {
            database,
            fake: fake.clone(),
        };
        let time = clock.clone();
        let pulls = PullRequests::new(
            writer,
            Box::new(host),
            Arc::new(move || time.load(Ordering::SeqCst)),
        );
        Self {
            folder,
            clock,
            fake,
            pulls,
        }
    }

    fn link(&self, thread: &str, numbers: &[u64], settled: bool) {
        let links: Vec<Value> = numbers
            .iter()
            .map(|number| {
                json!({
                    "host": "github.com", "repository": "o/r", "number": number,
                    "url": format!("https://github.com/o/r/pull/{number}"),
                    "source": "manual", "linkedAt": iso(NOON), "snapshot": null, "stack": null,
                })
            })
            .collect();
        let payload = json!({
            "id": thread, "projectId": "project:1", "lineage": {},
            "settledOverride": settled.then_some("settled"), "settledAt": null,
            "pullRequests": links,
        });
        let id = thread.to_string();
        self.pulls
            .inner
            .writer
            .run(move |conn| {
                conn.execute(
                    "INSERT INTO orchestration_v2_projection_threads
                       (thread_id, project_id, title, default_provider, runtime_mode,
                        interaction_mode, created_at, updated_at, payload_json)
                     VALUES (?1, 'project:1', 't', 'codex', 'full-access', 'default', 'x', 'x', ?2)",
                    params![id, payload.to_string()],
                )
            })
            .expect("writer")
            .expect("thread row");
    }

    fn answer(&self, number: u64, answer: Result<Value, Failed>) {
        lock(&self.fake).pulls.insert(number, answer);
    }

    /// The numbers a sweep `at` this time asks the host for.
    fn sweep_at(&self, at: i64) -> Vec<u64> {
        self.clock.store(at, Ordering::SeqCst);
        self.pulls.sweep(Scope::All);
        let mut read = std::mem::take(&mut lock(&self.fake).read);
        read.sort_unstable();
        read
    }

    fn stored(&self) -> usize {
        std::mem::take(&mut lock(&self.fake).dispatched).len()
    }
}

fn pull(state: &str, updated: i64) -> Result<Value, Failed> {
    let done = (state != "open").then(|| iso(updated));
    Ok(json!({
        "provider": "github", "number": 1, "title": "T", "url": "https://github.com/o/r/pull/1",
        "headBranch": "a", "baseBranch": "main", "state": state, "isDraft": false,
        "updatedAt": iso(updated), "closedAt": done, "mergedAt": done,
    }))
}

#[test]
fn an_open_one_is_read_every_sweep_and_stored_only_when_it_changes() {
    let world = World::open();
    world.link("thread:1", &[1], false);
    world.answer(1, pull("open", NOON));
    assert_eq!(world.sweep_at(NOON), [1]);
    assert_eq!(world.stored(), 1);
    assert_eq!(world.sweep_at(NOON + MINUTE), [1]);
    assert_eq!(world.stored(), 0);
}

#[test]
fn quiet_closed_and_merged_ones_are_read_less_or_not_at_all() {
    let world = World::open();
    world.link("thread:1", &[1, 2, 3], false);
    let long_ago = NOON - 48 * 60 * MINUTE;
    world.answer(1, pull("open", long_ago));
    world.answer(2, pull("merged", long_ago));
    world.answer(3, pull("closed", long_ago));
    assert_eq!(world.sweep_at(NOON), [1, 2, 3]);
    assert_eq!(world.sweep_at(NOON + MINUTE), Vec::<u64>::new());
    assert_eq!(world.sweep_at(NOON + 5 * MINUTE), [1]);
}

#[test]
fn a_settled_thread_is_not_swept() {
    let world = World::open();
    world.link("thread:1", &[1], true);
    world.answer(1, pull("open", NOON));
    assert_eq!(world.sweep_at(NOON), Vec::<u64>::new());
}

#[test]
fn a_pull_request_asked_for_is_read_even_when_merged() {
    let world = World::open();
    world.link("thread:1", &[1], false);
    world.answer(1, pull("merged", NOON));
    assert_eq!(world.sweep_at(NOON), [1]);
    assert_eq!(world.sweep_at(NOON + MINUTE), Vec::<u64>::new());
    world
        .pulls
        .request_sync(&json!({"host": "GitHub.com", "repository": "O/R", "number": 1}));
    world.pulls.sweep(Scope::Requested);
    assert_eq!(std::mem::take(&mut lock(&world.fake).read), [1]);
}

#[test]
fn failures_back_off_and_a_rate_limit_pauses_the_host() {
    let world = World::open();
    world.link("thread:1", &[1], false);
    world.answer(1, Err(Failed::Transport));
    assert_eq!(world.sweep_at(NOON), [1]);
    assert_eq!(world.sweep_at(NOON + MINUTE / 2), Vec::<u64>::new());
    assert_eq!(world.sweep_at(NOON + MINUTE), [1]);
    assert_eq!(world.sweep_at(NOON + 2 * MINUTE), Vec::<u64>::new());
    world.answer(
        1,
        Err(Failed::RateLimited {
            retry_at: Some(NOON + 20 * MINUTE),
        }),
    );
    assert_eq!(world.sweep_at(NOON + 3 * MINUTE), [1]);
    assert_eq!(world.sweep_at(NOON + 19 * MINUTE), Vec::<u64>::new());
    world.answer(1, pull("open", NOON));
    assert_eq!(world.sweep_at(NOON + 20 * MINUTE), [1]);
}

#[test]
fn a_missing_one_is_asked_for_on_the_slow_pace() {
    let world = World::open();
    world.link("thread:1", &[1], false);
    assert_eq!(world.sweep_at(NOON), [1]);
    assert_eq!(world.sweep_at(NOON + 14 * MINUTE), Vec::<u64>::new());
    assert_eq!(world.sweep_at(NOON + 15 * MINUTE), [1]);
}

#[test]
fn only_commands_that_push_are_taken_as_pushes() {
    use super::commands::pushes;
    for command in [
        "git push",
        "git -C repo push -u origin x",
        "npm test && git push",
        "timeout 60 git push",
        "/bin/zsh -lc 'git push origin main'",
        "gh stack submit",
    ] {
        assert!(pushes(command), "{command}");
    }
    for command in [
        "echo git push",
        "echo \"git push\"",
        "git log # git push",
        "cat <<'EOF'\ngit push\nEOF",
        "git pushd",
    ] {
        assert!(!pushes(command), "{command}");
    }
}

impl World {
    /// Has the watch commands applied by the real engine.
    fn start_engine(&self) {
        let writer = self.pulls.inner.writer.clone();
        let time = self.clock.clone();
        let engine = Engine::start(
            writer,
            EngineConfig {
                database: self.folder.join("state.sqlite"),
                providers: HashMap::new(),
                settings: Settings::default(),
                streaming_mode: "paragraph".to_string(),
                text_generation: Value::Null,
                policy_override: None,
                clock: Arc::new(move || time.load(Ordering::SeqCst)),
                ids: Box::new(SystemIds),
                attachments_dir: self.folder.join("attachments"),
                resources: Arc::new(NoResources),
            },
        )
        .expect("engine");
        lock(&self.fake).engine = Some(Arc::new(engine));
    }

    fn payload(&self, thread: &str) -> Value {
        let id = thread.to_string();
        let text: String = self
            .pulls
            .inner
            .writer
            .run(move |conn| {
                conn.query_row(
                    "SELECT payload_json FROM orchestration_v2_projection_threads
                     WHERE thread_id = ?1",
                    [id],
                    |row| row.get(0),
                )
            })
            .expect("writer")
            .expect("thread");
        serde_json::from_str(&text).expect("payload")
    }
}

fn target(number: u64) -> Value {
    json!({ "host": "GitHub.com", "repository": "O/R", "number": number })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_watch_starts_stops_and_is_refused_as_node_does() {
    let world = World::open();
    world.start_engine();
    world.link("thread:1", &[1], false);
    let pending = pull("open", NOON).map(|mut read| {
        read["checksState"] = json!("pending");
        read
    });
    world.answer(7, pending.clone());
    let watch = |number: u64, watching: bool| {
        world
            .pulls
            .set_watching("thread:1", &target(number), watching, None)
            .expect("watch call")
    };
    let link = |number: u64| {
        world.payload("thread:1")["pullRequests"]
            .as_array()
            .and_then(|links| links.iter().find(|link| link["number"] == number).cloned())
            .unwrap_or_default()
    };

    let started = watch(7, true);
    assert_eq!(
        started,
        json!({
            "host": "github.com", "repository": "o/r", "number": 7,
            "url": "https://github.com/o/r/pull/7",
            "watching": true, "wasWatching": false, "checksState": "pending",
        })
    );
    assert_eq!(link(7)["source"], "agent");
    assert_eq!(link(7)["watch"]["checksPending"], true);
    lock(&world.fake).read.clear();
    assert_eq!(watch(7, true)["wasWatching"], true);
    assert_eq!(lock(&world.fake).read, Vec::<u64>::new());

    let stopped = watch(7, false);
    assert_eq!(
        (&stopped["watching"], &stopped["wasWatching"]),
        (&json!(false), &json!(true))
    );
    assert!(link(7)["watch"].is_null() && link(7)["endedWatch"].is_object());
    assert_eq!(watch(7, true)["watching"], true);

    world.answer(8, pull("merged", NOON));
    let ended = watch(8, true);
    assert_eq!(
        (&ended["watching"], &ended["state"]),
        (&json!(false), &json!("merged"))
    );
    assert!(link(8).is_null());

    // A stop that arrives while a start reads the host wins.
    world.answer(9, pending);
    let pulls = world.pulls.clone();
    lock(&world.fake).meanwhile = Some(Box::new(move || {
        pulls
            .set_watching("thread:1", &target(9), false, None)
            .expect("stop");
    }));
    let overtaken = watch(9, true);
    assert_eq!(overtaken["watching"], false);
    assert!(overtaken.get("checksState").is_none() && link(9).is_null());

    let refused = |thread: &str, target: &Value| {
        world
            .pulls
            .set_watching(thread, target, true, None)
            .expect_err("refused")
            .tag
    };
    assert_eq!(
        refused("thread:none", &target(7)),
        "PullRequestWatchThreadNotFoundError"
    );
    assert_eq!(
        refused("thread:1", &json!({ "number": 7 })),
        "PullRequestTargetIncompleteError"
    );
    assert_eq!(
        refused("thread:1", &json!({ "repository": "o/r", "number": 7 })),
        "PullRequestHostRequiredError"
    );
    assert_eq!(
        refused(
            "thread:1",
            &json!({ "url": "https://github.com/o/r/issues/7" })
        ),
        "PullRequestUrlInvalidError"
    );
    lock(&world.fake).project = Some(("github.com".to_string(), "o/r".to_string()));
    let bare = world
        .pulls
        .set_watching("thread:1", &json!({ "number": 7 }), false, None)
        .expect("bare number");
    assert_eq!(bare["url"], "https://github.com/o/r/pull/7");
    world
        .pulls
        .inner
        .writer
        .run(|conn| {
            conn.execute(
                "UPDATE orchestration_v2_projection_threads
                 SET payload_json = json_set(payload_json, '$.lineage.relationshipToParent', 'subagent')",
                [],
            )
        })
        .expect("writer")
        .expect("update");
    assert_eq!(
        refused("thread:1", &target(7)),
        "PullRequestWatchFromSubagentError"
    );
}

#[test]
fn a_merge_by_the_agents_own_command_ends_the_watch_without_a_wake() {
    for (input, woken) in [("gh pr merge 1", false), ("gh pr merge 2", true)] {
        let world = World::open();
        world.link("thread:1", &[1], false);
        world
            .pulls
            .inner
            .writer
            .run(|conn| {
                conn.execute(
                    "UPDATE orchestration_v2_projection_threads SET payload_json =
                       json_set(payload_json, '$.pullRequests[0].watch',
                                json('{\"startedAt\":\"x\"}'))",
                    [],
                )
            })
            .expect("writer")
            .expect("watch");
        world.answer(1, pull("merged", NOON));
        world.pulls.watch_event(
            "turn-item.updated",
            "thread:1",
            &json!({ "id": "item:1", "type": "command_execution", "status": "running", "input": input }),
        );
        world.pulls.watch_pass(&Trigger::Sweep);
        let sent = std::mem::take(&mut lock(&world.fake).dispatched);
        assert_eq!(sent.len(), 1, "{input}");
        assert_eq!(sent[0]["watch"], Value::Null, "{input}");
        assert_eq!(sent[0]["wake"].is_object(), woken, "{input}");
    }
}
