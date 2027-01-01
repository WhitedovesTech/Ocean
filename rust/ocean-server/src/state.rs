use std::{path::PathBuf, sync::Arc};

use crate::{
    auth::AuthStore, db_watch::DbWatcher, errors::UnimplementedLog, server_config::ProviderHint,
    settings::SettingsStore, terminal::Terminals,
};

#[derive(Clone)]
pub struct AppState {
    pub auth: AuthStore,
    pub settings: SettingsStore,
    pub label: String,
    pub db_path: Option<PathBuf>,
    pub database_migration: Option<i64>,
    pub provider_hints: Vec<ProviderHint>,
    pub poll_ms: u64,
    pub db_watch: DbWatcher,
    pub unimplemented: UnimplementedLog,
    pub terminals: Arc<Terminals>,
    /// Absent without a database: nothing can then be changed.
    pub chat: Option<crate::chat::Chat>,
    /// The status of each provider. Absent where no program may be run.
    pub providers: Option<Arc<crate::provider_registry::ProviderRegistry>>,
    /// The Usage page's reader. Absent in tests of other things.
    pub usage: Option<Arc<crate::usage::UsageService>>,
}
