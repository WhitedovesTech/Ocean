//! What a thread holds in this server, released when it is archived or deleted:
//! the server's side of Node's `ResourceCleanupService.ts`.

use std::sync::Arc;

use crate::{
    browser, device,
    orchestrator::engine::{ResourceFuture, ThreadResources},
    preview,
    settings::SettingsStore,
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
