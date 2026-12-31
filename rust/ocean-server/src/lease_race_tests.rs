//! A rewind against the real users of the worktree lease: storage cleanup and
//! adding a repository to a task folder.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    thread::JoinHandle,
    time::{Duration, Instant},
};

use ocean_git::{CaptureOptions, capture_checkpoint};
use rusqlite::{Connection, params};
use serde_json::{Value, json};

use crate::{
    chat::Chat,
    orchestrator::engine::{ResourceFuture, SettleRun, SettleScript, ThreadResources},
    orchestrator::restore::{RestoreTarget, restore_under_lease},
    orchestrator::snapshots::checkpoint_ref,
    state::AppState,
    task_folder_store::{self, TaskFolder, TaskFolderRepository},
    worktree_lease,
};

const OLD: &str = "2020-01-01T00:00:00.000Z";

fn git(cwd: &Path, args: &[&str]) {
    let done =
        ocean_git::run_process_git(cwd, args, None, 1_000_000, Duration::from_secs(60)).unwrap();
    assert_eq!(done.code, 0, "git {args:?}: {}", done.stderr_lossy());
}

fn repository(path: &Path) {
    std::fs::create_dir_all(path).unwrap();
    git(path, &["init", "-b", "main"]);
    git(path, &["config", "core.autocrlf", "false"]);
    git(path, &["config", "user.name", "Test"]);
    git(path, &["config", "user.email", "test@example.invalid"]);
    std::fs::write(path.join("app.txt"), "committed\n").unwrap();
    git(path, &["add", "-A"]);
    git(path, &["commit", "-m", "first"]);
}

fn work(folder: &Path) {
    std::fs::write(folder.join("app.txt"), "uncommitted\n").unwrap();
    std::fs::write(folder.join("untracked.txt"), "untracked\n").unwrap();
}

fn work_is_there(folder: &Path) {
    let read = |name: &str| std::fs::read_to_string(folder.join(name)).unwrap_or_default();
    assert_eq!(read("app.txt"), "uncommitted\n");
    assert_eq!(read("untracked.txt"), "untracked\n");
}

/// Waits until `users` counts a second one, unless the thread ends without
/// having waited.
fn queued<T>(thread: &JoinHandle<T>, users: impl Fn() -> usize) -> bool {
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        if thread.is_finished() {
            return false;
        }
        if users() >= 2 {
            return true;
        }
        assert!(Instant::now() < deadline, "neither waited nor ended");
        std::thread::yield_now();
    }
}

struct World {
    base: PathBuf,
    database: PathBuf,
    state_dir: PathBuf,
    runtime: tokio::runtime::Runtime,
}

impl World {
    fn new(settings: &Value) -> Self {
        let base = std::env::temp_dir().join(format!("ocean-lease-{}", uuid::Uuid::new_v4()));
        let state_dir = base.join("userdata");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::write(state_dir.join("settings.json"), settings.to_string()).unwrap();
        let database = state_dir.join("statev2.sqlite");
        Connection::open(&database)
            .unwrap()
            .execute_batch(include_str!("schema.sql"))
            .unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        Self {
            base,
            database,
            state_dir,
            runtime,
        }
    }

    fn state(&self) -> Arc<AppState> {
        self.state_with(&json!({"enabled": false}))
    }

    fn state_with(&self, codex: &Value) -> Arc<AppState> {
        let _in = self.runtime.enter();
        let sign_ins = self.base.join("auth");
        std::fs::create_dir_all(&sign_ins).unwrap();
        let (auth, _, _) =
            crate::auth::AuthStore::open_sqlite(None, sign_ins, 4800, None, None).unwrap();
        // The fixtures' chats are old enough to settle by themselves.
        let settings = json!({"sidebarAutoSettleAfterDays": null, "providers": {
            "codex": codex, "claudeAgent": {"enabled": false},
            "opencode": {"enabled": false}, "antigravity": {"enabled": false},
        }});
        let chat = Chat::start(
            &self.database,
            &self.state_dir,
            &settings,
            Arc::new(crate::orchestrator::engine::NoResources),
        )
        .unwrap();
        Arc::new(AppState {
            auth,
            settings: crate::settings::SettingsStore::load(self.state_dir.clone()),
            label: "test".into(),
            db_path: Some(self.database.clone()),
            database_migration: None,
            provider_hints: Vec::new(),
            poll_ms: 25,
            db_watch: crate::db_watch::DbWatcher::disabled(),
            unimplemented: crate::errors::UnimplementedLog::new(),
            terminals: Arc::default(),
            chat: Some(chat),
            providers: None,
            usage: None,
        })
    }

    fn chat(&self, project_root: &Path, worktree: &Path, branch: &str) {
        let conn = Connection::open(&self.database).unwrap();
        conn.execute(
            "INSERT INTO projection_projects
             (project_id, title, workspace_root, scripts_json, created_at, updated_at)
             VALUES ('p', 'p', ?1, '[]', ?2, ?2)",
            params![project_root.to_string_lossy(), OLD],
        )
        .unwrap();
        let record = json!({
            "id": "t", "projectId": "p", "title": "t", "providerInstanceId": "codex",
            "modelSelection": {"instanceId": "codex", "model": "m"},
            "runtimeMode": "full-access", "interactionMode": "default",
            "branch": branch, "worktreePath": worktree.to_string_lossy(),
            "lineage": {"rootThreadId": "t", "parentThreadId": null, "relationshipToParent": null},
            "createdAt": OLD, "updatedAt": OLD, "archivedAt": null, "deletedAt": null,
            // The chat starts settling by itself, and cleanup waits after a settle.
            "autoSettleDisabledAt": OLD,
        });
        conn.execute(
            "INSERT INTO orchestration_v2_projection_threads
             (thread_id, project_id, title, default_provider, runtime_mode, interaction_mode,
              created_at, updated_at, payload_json)
             VALUES ('t', 'p', 't', 'codex', 'full-access', 'default', ?1, ?1, ?2)",
            params![OLD, record.to_string()],
        )
        .unwrap();
    }

    /// A rewind of `folder` in a chat working in `worktree`, on its own thread.
    fn rewind(&self, worktree: &Path, folder: &Path, checkpoint: &str) -> JoinHandle<()> {
        let handle = self.runtime.handle().clone();
        let worktree = worktree.to_string_lossy().into_owned();
        let target = RestoreTarget {
            cwd: folder.to_path_buf(),
            checkpoint_ref: checkpoint.to_string(),
            exclude_paths: vec![],
        };
        std::thread::spawn(move || {
            let lease = handle
                .block_on(restore_under_lease(
                    Some(worktree),
                    vec![target],
                    "req".into(),
                ))
                .unwrap();
            drop(lease);
        })
    }

    fn end(self) {
        self.runtime.shutdown_background();
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

#[test]
fn storage_cleanup_keeps_what_a_rewind_is_putting_back() {
    let world = World::new(&json!({"worktreeCleanup": {"mode": "custom", "rules": {
        "worktreeKeepWhen": "any-local-files", "worktreeAfterDays": 1,
    }}}));
    let project = world.base.join("project");
    repository(&project);
    let worktree = world.base.join("worktrees").join("project").join("feature");
    git(
        &project,
        &[
            "worktree",
            "add",
            "-b",
            "feature",
            &worktree.to_string_lossy(),
        ],
    );
    // The checkpoint holds the work; the folder is clean again when cleanup looks.
    work(&worktree);
    let checkpoint = checkpoint_ref("cleanup", 0);
    capture_checkpoint(&worktree, &checkpoint, &CaptureOptions::default()).unwrap();
    git(&worktree, &["checkout", "--", "app.txt"]);
    std::fs::remove_file(worktree.join("untracked.txt")).unwrap();
    world.chat(&project, &worktree, "feature");
    let state = world.state();

    // The rewind takes the lease and waits for the folder, so nothing is back yet.
    let held = worktree_lease::lock_cwd(&worktree);
    let rewind = world.rewind(&worktree, &worktree, &checkpoint);
    assert!(queued(&rewind, || worktree_lease::users(&worktree).1));
    let cleaner = state.clone();
    let cleanup = std::thread::spawn(move || crate::storage_cleanup::run_now(&cleaner));
    let waited = queued(&cleanup, || worktree_lease::users(&worktree).0);
    drop(held);
    rewind.join().unwrap();
    let report = cleanup.join().unwrap();
    assert!(waited, "cleanup did not wait for the rewind: {report}");
    work_is_there(&worktree);

    // The same worktree without that work is one cleanup does remove.
    git(&worktree, &["checkout", "--", "app.txt"]);
    std::fs::remove_file(worktree.join("untracked.txt")).unwrap();
    let report = {
        let _in = world.runtime.enter();
        crate::storage_cleanup::run_now(&state)
    };
    assert!(!worktree.exists(), "cleanup never removes it: {report}");
    drop(state);
    world.end();
}

#[test]
fn adding_a_repository_waits_for_a_rewind() {
    let world = World::new(&json!({}));
    let project = world.base.join("project");
    let (first, second) = (project.join("first"), project.join("second"));
    repository(&first);
    repository(&second);
    let folder = world.base.join("worktrees").join("task");
    let checkout = folder.join("first");
    git(
        &first,
        &["worktree", "add", "-b", "task", &checkout.to_string_lossy()],
    );
    work(&checkout);
    let checkpoint = checkpoint_ref("add", 0);
    capture_checkpoint(&checkout, &checkpoint, &CaptureOptions::default()).unwrap();
    world.chat(&project, &folder, "task");
    let state = world.state();
    let text = |path: &Path| path.to_string_lossy().into_owned();
    task_folder_store::put(
        &state.chat.as_ref().unwrap().writer,
        &TaskFolder {
            root: text(&folder),
            project_id: "p".into(),
            project_root: text(&project),
            anchor: text(&project),
            project_path: text(&folder),
            project_is_worktree: false,
            repositories: vec![TaskFolderRepository {
                repository_path: text(&first),
                worktree_path: text(&checkout),
                name: "first".into(),
            }],
            base_branch: Some("main".into()),
        },
        OLD,
    )
    .unwrap();

    let held = worktree_lease::lock_cwd(&checkout);
    let rewind = world.rewind(&folder, &checkout, &checkpoint);
    assert!(queued(&rewind, || worktree_lease::users(&checkout).1));
    let (adding, repository_path) = (state.clone(), text(&second));
    let add = std::thread::spawn(move || {
        crate::task_folders::add_repository(&adding, "t", &repository_path, Some(false))
    });
    let waited = queued(&add, || worktree_lease::users(&folder).0);
    let early = folder.join("second").exists();
    drop(held);
    rewind.join().unwrap();
    let added = add.join().unwrap();
    assert!(waited, "adding did not wait for the rewind: {added:?}");
    assert!(!early);
    added.unwrap();
    assert!(folder.join("second").join("app.txt").is_file());
    work_is_there(&checkout);
    drop(state);
    world.end();
}

/// Notes what a settled chat's cleanup asked for.
#[derive(Default)]
struct Asked(std::sync::Mutex<Vec<&'static str>>);

impl Asked {
    fn note(&self, what: &'static str) -> ResourceFuture<'static> {
        self.0.lock().unwrap().push(what);
        Box::pin(async { Ok(()) })
    }

    fn all(&self) -> Vec<&'static str> {
        self.0.lock().unwrap().clone()
    }
}

impl ThreadResources for Asked {
    fn close_terminals<'a>(&'a self, _: &'a str) -> ResourceFuture<'a> {
        Box::pin(async { Ok(()) })
    }
    fn close_previews<'a>(&'a self, _: &'a str) -> ResourceFuture<'a> {
        self.note("previews")
    }
    fn close_devices<'a>(&'a self, _: &'a str) -> ResourceFuture<'a> {
        Box::pin(async { Ok(()) })
    }
    fn terminals_busy(&self, _: &str) -> bool {
        false
    }
    fn close_idle_terminals<'a>(&'a self, _: &'a str) -> ResourceFuture<'a> {
        self.note("terminals")
    }
    fn start_settle_script(&self, _: &SettleScript<'_>) -> Result<SettleRun, String> {
        self.0.lock().unwrap().push("script");
        Ok(SettleRun::NoScript)
    }
}

#[test]
fn settling_cleans_up_only_once_the_folder_is_free() {
    let world = World::new(&json!({}));
    let project = world.base.join("project");
    let worktree = world.base.join("worktree");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&worktree).unwrap();
    world.chat(&project, &worktree, "feature");

    // As a rewind holds it.
    let held = worktree_lease::hold_blocking(&worktree.to_string_lossy());
    let asked = Arc::new(Asked::default());
    let chat = {
        let _in = world.runtime.enter();
        Chat::start(
            &world.database,
            &world.state_dir,
            &json!({}),
            Arc::clone(&asked) as Arc<dyn ThreadResources>,
        )
        .unwrap()
    };
    chat.engine
        .dispatch(json!({"type": "thread.settle", "commandId": "c", "threadId": "t"}))
        .unwrap();

    let until = |what: &str, done: &dyn Fn() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !done() {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::yield_now();
        }
    };
    // This test, the terminals' close and the script each have the lease in hand.
    until("cleanup did not wait for the folder", &|| {
        worktree_lease::users(&worktree).0 >= 3
    });
    assert_eq!(asked.all(), Vec::<&str>::new());

    drop(held);
    until("cleanup did not finish", &|| asked.all().len() == 3);
    let mut all = asked.all();
    all.sort_unstable();
    assert_eq!(all, ["previews", "script", "terminals"]);
    world.end();
}

/// Waits for `found` to answer, within a generous time.
#[cfg(windows)]
fn until<T>(what: &str, mut found: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        if let Some(found) = found() {
            return found;
        }
        assert!(Instant::now() < deadline, "no {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The provider takes its time to rewind, and the thread may be no longer
/// alone in its folder by then. A stand-in Codex holds its answer.
#[cfg(windows)]
#[test]
fn a_rewind_checks_again_once_the_provider_has_answered() {
    let world = World::new(&json!({}));
    let repo = world.base.join("project");
    repository(&repo);
    let hold = world.base.join("hold-rewind");
    let stand_in =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/rust-compare/fake-codex.mjs");
    let command = world.base.join("codex.cmd");
    std::fs::write(
        &command,
        format!(
            "@echo off\r\nset FAKE_REWIND_HOLD={}\r\nnode \"{}\" %*\r\n",
            hold.display(),
            stand_in.display()
        ),
    )
    .unwrap();
    let state = world.state_with(&json!({"binaryPath": command.to_string_lossy()}));
    let engine = &state.chat.as_ref().unwrap().engine;
    let database = Connection::open(&world.database).unwrap();
    database.busy_timeout(Duration::from_secs(10)).unwrap();
    database
        .execute(
            "INSERT INTO projection_projects
             (project_id, title, workspace_root, scripts_json, created_at, updated_at)
             VALUES ('p', 'p', ?1, '[]', ?2, ?2)",
            params![repo.to_string_lossy(), OLD],
        )
        .unwrap();
    let model = json!({"instanceId": "codex", "model": "gpt-6-luna"});
    let create = |thread: &str| {
        engine
            .dispatch(json!({
                "type": "thread.create", "createdBy": "user", "creationSource": "web",
                "commandId": format!("create:{thread}"), "threadId": thread, "projectId": "p",
                "title": thread, "modelSelection": model, "runtimeMode": "full-access",
                "interactionMode": "default", "branch": "main",
                "worktreePath": repo.to_string_lossy(),
            }))
            .unwrap();
    };
    let turn = |number: i64| {
        engine
            .dispatch(json!({
                "type": "message.dispatch", "createdBy": "user", "creationSource": "web",
                "commandId": format!("send:{number}"), "threadId": "t",
                "messageId": format!("message:{number}"), "text": "Work", "attachments": [],
                "modelSelection": model, "dispatchMode": {"type": "start_immediately"},
            }))
            .unwrap();
        until("checkpoint of the turn", || {
            database
                .query_row(
                    "SELECT checkpoint_id, scope_id FROM orchestration_v2_projection_checkpoints
                     WHERE thread_id = 't' AND app_run_ordinal = ?1 AND status = 'ready'",
                    [number],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                )
                .ok()
        })
    };
    create("t");
    let (checkpoint, scope) = turn(1);
    std::fs::write(repo.join("app.txt"), "second turn\n").unwrap();
    turn(2);
    work(&repo);
    std::fs::write(&hold, "").unwrap();
    engine
        .dispatch(json!({
            "type": "checkpoint.rollback", "commandId": "rewind", "threadId": "t",
            "scopeId": scope, "checkpointId": checkpoint, "restoreFiles": true,
        }))
        .unwrap();
    let reached = world.base.join("hold-rewind.reached");
    until("rewind at the provider", || reached.exists().then_some(()));
    create("other");
    std::fs::remove_file(&hold).unwrap();
    let why = until("end of the attempt", || {
        database
            .query_row(
                "SELECT COALESCE(last_error, '') FROM orchestration_v2_effect_outbox
                 WHERE effect_type = 'provider-thread.rollback'
                   AND (status = 'succeeded' OR last_error IS NOT NULL)",
                [],
                |row| row.get::<_, String>(0),
            )
            .ok()
    });
    work_is_there(&repo);
    assert!(why.contains("the workspace is shared"), "{why}");
    drop(database);
    drop(state);
    world.end();
}
