//! What a thread holds in this server, released when it is archived or deleted:
//! the server's side of Node's `ResourceCleanupService.ts`.

use std::sync::Arc;

use crate::{
    browser, device,
    orchestrator::engine::{ResourceFuture, SettleRun, SettleScript, ThreadResources},
    preview,
    settings::SettingsStore,
    setup_script,
    terminal::Terminals,
};

pub struct ServerResources {
    terminals: Arc<Terminals>,
    settings: SettingsStore,
}

impl ServerResources {
    pub fn new(terminals: Arc<Terminals>, settings: SettingsStore) -> Self {
        Self {
            terminals,
            settings,
        }
    }
}

impl ThreadResources for ServerResources {
    fn start_settle_script(&self, script: &SettleScript<'_>) -> Result<SettleRun, String> {
        let settings = self.settings.snapshot().settings;
        let Some(chosen) = setup_script::scripts_of(&settings, script.project_id, script.own)
            .into_iter()
            .find(|chosen| chosen["runOnSettle"] == true)
        else {
            return Ok(SettleRun::NoScript);
        };
        let manager = self.terminals.get(self.settings.state_dir());
        let id = chosen["id"].as_str().unwrap_or_default();
        // An earlier settle shell may still run a program.
        let random = ocean_providers::live::random_uuid();
        let terminal = format!("settle-{id}-{}", &random[..8]);
        let runtime = tokio::runtime::Handle::current();
        let running = setup_script::start(
            &manager,
            &runtime,
            &setup_script::Script {
                thread_id: script.thread_id,
                id,
                command: chosen["command"].as_str().unwrap_or_default(),
                project_root: script.project_root,
                worktree: script.worktree,
                settle_terminal: Some(&terminal),
                observed: true,
                may_type: &|| true,
            },
        )?;
        Ok(match running {
            None => SettleRun::NotWritten,
            Some(running) => SettleRun::Running(Box::new(move || {
                let stop = std::sync::atomic::AtomicBool::new(false);
                running.wait(&runtime, &|_| {}, &stop);
            })),
        })
    }

    fn close_idle_terminals<'a>(&'a self, thread_id: &'a str) -> ResourceFuture<'a> {
        let manager = self.terminals.get(self.settings.state_dir());
        let thread_id = thread_id.to_string();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                for terminal in manager.list() {
                    if terminal.thread_id == thread_id
                        && let Some(pid) = terminal.pid
                    {
                        manager.close_idle(&thread_id, &terminal.terminal_id, pid);
                    }
                }
            })
            .await
            .map_err(|error| error.to_string())
        })
    }

    fn terminals_busy(&self, thread_id: &str) -> bool {
        self.terminals
            .get(self.settings.state_dir())
            .list()
            .iter()
            .any(|terminal| terminal.thread_id == thread_id && terminal.has_running_subprocess)
    }

    fn close_terminals<'a>(&'a self, thread_id: &'a str) -> ResourceFuture<'a> {
        // Made even if no shell ran yet: an earlier run's history is still there.
        let manager = self.terminals.get(self.settings.state_dir());
        let thread_id = thread_id.to_string();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || manager.close(&thread_id, None, true))
                .await
                .map_err(|error| error.to_string())
        })
    }

    fn close_previews<'a>(&'a self, thread_id: &'a str) -> ResourceFuture<'a> {
        if browser::running() {
            return Box::pin(browser::close_thread(thread_id));
        }
        preview::close_thread(thread_id);
        Box::pin(async { Ok(()) })
    }

    fn close_devices<'a>(&'a self, thread_id: &'a str) -> ResourceFuture<'a> {
        Box::pin(device::close_thread(&self.settings, thread_id))
    }
}
