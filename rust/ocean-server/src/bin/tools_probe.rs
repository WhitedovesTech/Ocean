//! Runs the pull request services behind the agent tools for
//! `scripts/rust-compare/compare-agent-tools.ts`: takes a database and a state
//! folder, then one `{tool, input}` request a line.

use std::{
    io::{self, BufRead, Write},
    path::PathBuf,
    sync::Arc,
};

use ocean_server::{
    auth::AuthStore, db_watch::DbWatcher, errors::UnimplementedLog, pr_checks, pr_create,
    pr_review, settings::SettingsStore, state::AppState,
};
use serde_json::{Value, json};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let database = PathBuf::from(args.next().ok_or("missing database path")?);
    let folder = PathBuf::from(args.next().ok_or("missing state folder")?);
    std::fs::create_dir_all(&folder)?;
    let (auth, _, _) = AuthStore::open_sqlite(None, folder.clone(), 4801, None, None)
        .map_err(|error| format!("{error:?}"))?;
    let state = Arc::new(AppState {
        auth,
        settings: SettingsStore::load(folder),
        label: "probe".into(),
        db_path: Some(database),
        database_migration: None,
        provider_hints: Vec::new(),
        poll_ms: 25,
        db_watch: DbWatcher::disabled(),
        unimplemented: UnimplementedLog::new(),
        terminals: Arc::default(),
        chat: None,
        providers: None,
        usage: None,
    });
    for line in io::stdin().lock().lines() {
        let request: Value = serde_json::from_str(&line?)?;
        let input = &request["input"];
        let answer = match request["tool"].as_str() {
            Some("ci_logs") => pr_checks::check_logs(&state, input),
            Some("ci_rerun") => pr_checks::rerun_checks(&state, None, input),
            Some("review") => pr_review::submit_review(&state, input).map(|()| Value::Null),
            Some("create") => pr_create::create_pull_request(&state, input),
            Some("linkStack") => ocean_server::pr_link_stack(&state, input),
            _ => Err(json!("unknown tool")),
        };
        let line = match answer {
            Ok(value) => json!({ "ok": value }),
            Err(error) => json!({ "error": error }),
        };
        let mut out = io::stdout().lock();
        writeln!(out, "{line}")?;
        out.flush()?;
    }
    Ok(())
}
