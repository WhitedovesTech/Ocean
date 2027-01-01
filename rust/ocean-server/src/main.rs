#![forbid(unsafe_code)]

use std::{
    error::Error,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
};

use ocean_server::{
    app::{build_router, build_router_without_client},
    auth::AuthStore,
    chat::Chat,
    config::Config,
    db_watch::DbWatcher,
    desktop::{self, Database, Desktop},
    errors::UnimplementedLog,
    ownership::OwnershipError,
    private_root::{PrivateRoot, create_keys},
    provider_registry::ProviderRegistry,
    settings::SettingsStore,
    state::AppState,
    storage::Store,
    terminal::Terminals,
    thread_resources::ServerResources,
    web_client,
};

fn ensure_no_managed_policy_file(path: &std::path::Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Err(std::io::Error::other(
            "managed policy is not supported by this server",
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(std::io::Error::other("managed policy cannot be checked")),
    }
}

#[cfg(windows)]
fn check_registry_policy(root: &winreg::RegKey, path: &str) -> std::io::Result<()> {
    use winreg::enums::{KEY_READ, KEY_WOW64_64KEY};
    match root.open_subkey_with_flags(path, KEY_READ | KEY_WOW64_64KEY) {
        Ok(_) => Err(std::io::Error::other(
            "managed policy is not supported by this server",
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(windows)]
fn check_windows_policy_registry() -> std::io::Result<()> {
    let root = winreg::RegKey::predef(winreg::enums::HKEY_LOCAL_MACHINE);
    check_registry_policy(&root, r"SOFTWARE\Policies\WhitedovesTech\Ocean")
}

fn ensure_no_managed_policy() -> std::io::Result<()> {
    #[cfg(windows)]
    {
        ensure_no_managed_policy_file(std::path::Path::new(r"C:\Program Files\Ocean\policy.json"))?;
        check_windows_policy_registry()?;
    }
    #[cfg(target_os = "macos")]
    {
        ensure_no_managed_policy_file(std::path::Path::new(
            "/Library/Application Support/Ocean/policy.json",
        ))?;
        ensure_no_managed_policy_file(std::path::Path::new(
            "/Library/Managed Preferences/com.whitedovestech.ocean.plist",
        ))?;
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    ensure_no_managed_policy_file(std::path::Path::new("/etc/ocean/policy.json"))?;
    if let Some(path) = std::env::var_os("OCEAN_DEV_MANAGED_POLICY_PATH") {
        ensure_no_managed_policy_file(std::path::Path::new(&path))?;
    }
    Ok(())
}

fn machine_name() -> String {
    #[cfg(windows)]
    let name = ocean_windows::host_name().ok();
    #[cfg(not(windows))]
    let name = std::env::var("HOSTNAME").ok();
    name.map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "Ocean".to_string())
}

fn startup_messages(address: SocketAddr, pairing_token: &str) -> (String, String) {
    (
        format!("  pairingUrl: http://{address}/pair#token={pairing_token}"),
        format!("Listening on http://{address}"),
    )
}

type Failure = Box<dyn Error + Send + Sync>;

/// Ends with one of Node's exit codes, which the desktop app acts on.
fn refuse_start(code: i32, message: impl std::fmt::Display) -> ! {
    eprintln!("{message}");
    std::process::exit(code)
}

fn open_data_folder(state_dir: &Path, web_dir: Option<&Path>) -> Result<PrivateRoot, Failure> {
    PrivateRoot::open_ocean_folder(state_dir, web_dir).inspect_err(|error| {
        if error
            .downcast_ref::<OwnershipError>()
            .is_some_and(|error| matches!(error, OwnershipError::AlreadyOwned { .. }))
        {
            refuse_start(desktop::EXIT_STATE_DIR_OWNED, error);
        }
    })
}

/// The normal data folder, with a database this server can write. One from an
/// older Ocean is first upgraded by the Node server.
fn open_desktop_data(
    desktop: &Desktop,
    web_dir: Option<&Path>,
) -> Result<(PrivateRoot, PathBuf), Failure> {
    let (home, state_dir) = desktop.folders()?;
    let mut root = open_data_folder(&state_dir, web_dir)?;
    if desktop::database_age(&state_dir)? == Database::Older {
        // Node's command takes the folder for itself while it migrates.
        drop(root);
        desktop::migrate_with_node(&home, &state_dir)
            .unwrap_or_else(|error| refuse_start(desktop::EXIT_INCOMPATIBLE_DATABASE, error));
        root = open_data_folder(&state_dir, web_dir)?;
    }
    if desktop::database_age(&state_dir)? != Database::Current {
        refuse_start(
            desktop::EXIT_INCOMPATIBLE_DATABASE,
            "this database is from another version of Ocean that this server cannot write",
        );
    }
    for folder in ["worktrees", "caches"] {
        std::fs::create_dir_all(home.join(folder))?;
    }
    Ok((root, state_dir))
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> Result<(), Failure> {
    ocean_server::answer_browser_helper();
    ocean_server::answer_acp_mcp_command().await;
    let mut config = Config::from_args().map_err(|msg| -> Failure { msg.into() })?;
    let mut desktop = config.bootstrap_fd.map(Desktop::read).transpose()?;
    if let Some(desktop) = &desktop {
        config.host = desktop.host;
        config.port = desktop.port;
    }
    if let Err(error) = ensure_no_managed_policy() {
        refuse_start(desktop::EXIT_MANAGED_POLICY, error);
    }
    if !desktop
        .as_ref()
        .is_some_and(|desktop| desktop.shell_environment_prepared)
    {
        ocean_server::shell_path::refresh();
    }

    // What of the web client exists on disk, for the checks on the data folder.
    let web_on_disk = config.web_dir.as_deref().map(web_client::on_disk);

    // Checked before the first write; held until the process ends.
    let (mut root, state_dir, db_path) = match &desktop {
        Some(desktop) => {
            let (root, state_dir) = open_desktop_data(desktop, web_on_disk.as_deref())?;
            let db_path = root.database()?;
            (root, state_dir, db_path)
        }
        None => {
            let state_dir = config.state_dir.clone().ok_or_else(|| {
                std::io::Error::other("an explicit separate --state-dir is required")
            })?;
            let web_dir = web_on_disk.as_deref().ok_or("--web-dir is required")?;
            let root = PrivateRoot::open(&state_dir, web_dir, config.db_path.as_deref())?;
            let db_path = match &config.db_path {
                Some(input) => root.import_input(input)?,
                None => root.database()?,
            };
            (root, state_dir, db_path)
        }
    };
    // The folders Node makes at every start.
    for folder in ["logs/provider", "logs/terminals", "attachments"] {
        std::fs::create_dir_all(state_dir.join(folder))?;
    }
    create_keys(&root)?;

    let (database_migration, provider_hints) = {
        let store = Store::open(&db_path)?;
        (
            store.read_database_migration()?,
            store.read_provider_hints()?,
        )
    };

    // Bound before the startup grant is stored, so a start that cannot listen
    // leaves no unused credential behind.
    let address = SocketAddr::new(config.host, config.port);
    let listener = tokio::net::TcpListener::bind(address).await?;
    let local_addr = listener.local_addr()?;

    // As Node, a normal install keeps sessions in its database, and the app's
    // window signs in with the app's credential instead of a pairing link.
    let (auth, pairing_token) = match &desktop {
        Some(desktop) => {
            let (auth, _environment_id) = AuthStore::open_for_desktop(
                &db_path,
                state_dir.clone(),
                local_addr.port(),
                desktop.token.clone(),
                desktop.secret.clone(),
            )?;
            (auth, None)
        }
        None => {
            let auth_path = root.auth_database()?;
            let (auth, _environment_id, pairing_token) = AuthStore::open_sqlite(
                Some(&auth_path),
                state_dir.clone(),
                local_addr.port(),
                config.environment_id.clone(),
                config.pairing_token.clone(),
            )?;
            (auth, Some(pairing_token))
        }
    };
    // Others on the network sign in as to a server they can reach.
    auth.set_listen_host(config.host);
    ocean_git::set_ocean_home(state_dir.clone());
    let settings = SettingsStore::load(state_dir.clone());
    settings.sync_default_keybindings();
    let secrets_dir = state_dir.join("secrets");
    let swept = state_dir.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(3_600));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            // Secrets nobody took within a day.
            let swept = swept.clone();
            let _ = tokio::task::spawn_blocking(move || {
                ocean_server::secret_requests::sweep(&swept);
            })
            .await;
            if ocean_server::dpop::prune_expired_replay_markers(secrets_dir.clone())
                .await
                .is_err()
            {
                eprintln!("warning: replay marker cleanup failed");
            }
        }
    });

    settings.migrate_on_load(&db_path);
    ocean_server::settings_load::sweep_project_overrides(&settings, &db_path);

    // Before any provider session is prepared, which is given its address.
    ocean_server::mcp::install(
        local_addr,
        db_path.clone(),
        state_dir.clone(),
        settings.clone(),
        auth.environment_id(),
    );
    ocean_server::preview_tunnel::served_on(local_addr.port());
    ocean_server::browser::configure(ocean_server::browser::Setup::new(
        state_dir.clone(),
        auth.environment_id(),
        desktop.is_some(),
    ));

    let terminals: Arc<Terminals> = Arc::default();
    let resources = Arc::new(ServerResources::new(terminals.clone(), settings.clone()));
    // A database from another version of Node can be read but not run.
    let mut chat = Chat::start(
        &db_path,
        &state_dir,
        &settings.snapshot().settings,
        resources,
    )
    .inspect_err(|error| eprintln!("warning: changes are unavailable: {error}"))
    .ok();
    if desktop.is_some() && chat.is_none() {
        return Err("the server cannot make changes to this database".into());
    }
    if let Some(chat) = &mut chat
        && desktop.is_none()
    {
        chat.open_start_folder(&settings);
    }
    let engine = chat.clone();
    let db_watch = match DbWatcher::start(&db_path) {
        Ok(watcher) => watcher,
        Err(err) => {
            eprintln!("warning: filesystem watcher unavailable ({err}); falling back to polling");
            DbWatcher::disabled()
        }
    };
    ocean_server::browser::follow_turns(db_path.clone(), db_watch.subscribe());

    // The machine's name; a name from Settings is read per request and wins.
    let label = if config.label.is_empty() {
        machine_name()
    } else {
        config.label.clone()
    };
    // A settings file edited by hand reaches the engine too.
    if let Some(chat) = chat.clone() {
        let mut changes = settings.subscribe_changes();
        let settings = settings.clone();
        let state_dir = state_dir.clone();
        tokio::spawn(async move {
            use tokio::sync::broadcast::error::RecvError;
            loop {
                match changes.recv().await {
                    Ok(_) | Err(RecvError::Lagged(_)) => {
                        chat.apply_settings(&state_dir, &settings.snapshot().settings)
                            .await;
                    }
                    Err(RecvError::Closed) => return,
                }
            }
        });
    }
    if ocean_server::node_helper::installed().is_none() {
        eprintln!("{}", ocean_server::node_helper::NOT_FOUND);
    }
    let providers = ProviderRegistry::open(&state_dir, &settings.snapshot().settings);
    providers.share();
    providers.watch(settings.clone());
    if let Some(chat) = &engine {
        chat.sign_out_with(&providers);
    }
    let usage = ocean_server::usage_service(&state_dir, &db_path, &settings);
    let state = Arc::new(AppState {
        providers: Some(providers),
        usage: Some(usage),
        auth,
        settings,
        label,
        db_path: Some(db_path),
        database_migration,
        provider_hints,
        poll_ms: config.poll_ms,
        db_watch,
        unimplemented: UnimplementedLog::new(),
        terminals,
        chat,
    });

    ocean_server::scheduled::start(&state);
    ocean_server::worktree_branch::start(&state);
    ocean_server::pull_watch::start(&state);
    ocean_server::storage_cleanup::start(&state);
    ocean_server::idle_compaction::start(&state);
    ocean_server::linked_threads::start(&state);
    ocean_server::limit_recovery::start(&state);
    ocean_server::effect_outbox::start(&state);
    ocean_server::provider_update::start(&state);
    let terminals = state.terminals.clone();
    let app = match &config.web_dir {
        Some(web_dir) => build_router(state, web_dir),
        None => build_router_without_client(state),
    };

    match &pairing_token {
        Some(token) => {
            let (stdout, stderr) = startup_messages(local_addr, token);
            println!("{stdout}");
            eprintln!("{stderr}");
        }
        None => eprintln!("Listening on http://{local_addr}"),
    }
    if let Some(desktop) = &mut desktop {
        if let Err(error) = desktop::record_running(&state_dir, config.host, local_addr.port()) {
            eprintln!("warning: could not record the running server: {error}");
        }
        // The listener is bound, so a request now waits for the server.
        desktop.announce_ready();
    }

    tokio::select! {
        result = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        ) => result?,
        _ = tokio::signal::ctrl_c() => {}
    }
    if desktop.is_some() {
        desktop::forget_running(&state_dir);
    }
    terminals.shutdown();
    if let Some(engine) = engine {
        engine.shutdown().await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_server_told_nothing_listens_on_this_computer_only()
    -> Result<(), Box<dyn Error + Send + Sync>> {
        assert!(
            Config::parse(&["--web-dir".to_string(), "web".to_string()])?
                .host
                .is_loopback()
        );
        Ok(())
    }

    #[test]
    fn startup_pairing_credential_is_announced_only_on_stdout()
    -> Result<(), Box<dyn Error + Send + Sync>> {
        let (stdout, stderr) = startup_messages("127.0.0.1:4800".parse()?, "TEST-PAIR-CREDENTIAL");
        assert!(!stderr.contains("TEST-PAIR-CREDENTIAL"));
        assert!(
            stdout.contains("pairingUrl: http://127.0.0.1:4800/pair#token=TEST-PAIR-CREDENTIAL")
        );
        Ok(())
    }

    #[test]
    fn unsupported_managed_policy_prevents_startup() -> Result<(), Box<dyn Error + Send + Sync>> {
        let dir = std::env::temp_dir().join(format!(
            "ocean-policy-{}",
            ocean_server::auth::random_uuid_v4()?
        ));
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("policy.json");
        assert!(ensure_no_managed_policy_file(&path).is_ok());
        std::fs::write(
            &path,
            "{\"schemaVersion\":1,\"organization\":\"Test\",\"limits\":{\"clients\":[]}}",
        )?;
        assert!(ensure_no_managed_policy_file(&path).is_err());
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    #[cfg(windows)]
    fn registry_policy_check_fails_closed_and_detects_policy_key() -> std::io::Result<()> {
        use winreg::enums::{HKEY_CURRENT_USER, KEY_ALL_ACCESS, KEY_WOW64_64KEY};
        let root = winreg::RegKey::predef(HKEY_CURRENT_USER);
        let path = format!(r"Software\OceanRegistryTest-{}", std::process::id());
        assert!(check_registry_policy(&root, &path).is_ok());
        let (key, _) = root.create_subkey_with_flags(&path, KEY_ALL_ACCESS | KEY_WOW64_64KEY)?;
        assert!(check_registry_policy(&root, &path).is_err());
        drop(key);
        root.delete_subkey_with_flags(&path, KEY_WOW64_64KEY)?;
        assert!(check_registry_policy(&root, &path).is_ok());
        let error = check_registry_policy(&root, &"x".repeat(500));
        assert!(error.is_err());
        Ok(())
    }
}
