//! What loading `settings.json` changes on disk, as Node's
//! `loadSettingsFromDisk` does, and the startup sweep of overrides whose
//! project is gone.

use std::{collections::HashMap, io, path::Path};

use serde_json::{Map, Value, json};

use crate::{
    settings::{SettingsStore, read_lenient_json_file},
    settings_file, settings_fold, settings_providers, settings_secrets,
};

type Object = Map<String, Value>;

/// Rewrites the file where a load has something to move: the old `providers`
/// map, old per-project settings, old source control settings, or a secret
/// written into it. A file that cannot be read is left alone, and so is one
/// with nothing to move.
pub(crate) fn migrate(state_dir: &Path, path: &Path, database: &Path) -> io::Result<()> {
    let Ok(Some(Value::Object(mut settings))) = read_lenient_json_file(path) else {
        return Ok(());
    };
    let providers = settings.get("providers").is_some_and(Value::is_object);
    let legacy = |key: &str| settings.get(key).filter(|value| value.is_object()).cloned();
    let (bitbucket, github) = (legacy("bitbucket"), legacy("github"));
    let history = if providers {
        settings_providers::history(database)
    } else {
        Vec::new()
    };
    let others = settings_file::upgrade_instances(
        crate::other_agents::written(&settings),
        settings.get("providerDisplayNamesMigrated") == Some(&Value::Bool(true)),
    );
    settings_file::decode(&mut settings, &history);
    let loaded = crate::other_agents::written(&settings);
    let mut changed = providers;
    changed |= settings_fold::fold(&mut settings, database);
    let mut moved_from = Vec::new();
    if bitbucket.is_some() || github.is_some() {
        // Old secrets are copied before the file stops naming them.
        moved_from =
            settings_secrets::move_source_control(state_dir, &mut settings, bitbucket, github)?;
        changed = true;
    }
    changed |= settings_secrets::move_inline(state_dir, &mut settings);
    changed |= settings_secrets::forget_missing(state_dir, &mut settings);
    if !changed {
        return Ok(());
    }
    let kept = crate::other_agents::restore(&mut settings, &loaded, others);
    settings_file::save(path, settings, &kept)?;
    for name in moved_from {
        if let Err(error) = crate::secret_store::delete(state_dir, &name) {
            eprintln!("warning: an old source control secret was not removed: {error}");
        }
    }
    Ok(())
}

/// What a deleted project's overrides become: nothing, or only its cleanup
/// rule, for the threads it leaves.
pub(crate) fn deleted_project_override(entry: Option<&Value>) -> Value {
    match entry.and_then(|entry| entry.get("worktreeCleanup")) {
        Some(cleanup) => json!({"worktreeCleanup": cleanup, "providerInstances": {}}),
        None => Value::Null,
    }
}

/// Every project the database knows, and whether it is deleted.
fn projects(database: &Path) -> rusqlite::Result<HashMap<String, bool>> {
    let conn = rusqlite::Connection::open_with_flags(
        database,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    conn.prepare("SELECT project_id, deleted_at IS NOT NULL FROM projection_projects")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect()
}

/// Node's `ProjectSettingsOverrideSweep`: overrides of projects that were
/// deleted, or that the database never had, are dropped at startup.
pub fn sweep_project_overrides(settings: &SettingsStore, database: &Path) {
    // Without the list of projects nothing can be called gone.
    let Ok(projects) = projects(database) else {
        return;
    };
    let held = settings.snapshot().settings;
    let mut gone = Object::new();
    for (id, entry) in held["projectSettingsOverrides"]
        .as_object()
        .into_iter()
        .flatten()
    {
        let patch = match projects.get(id) {
            Some(false) => continue,
            Some(true) => deleted_project_override(Some(entry)),
            None => Value::Null,
        };
        if *entry != patch {
            gone.insert(id.clone(), patch);
        }
    }
    if gone.is_empty() {
        return;
    }
    let patch = Object::from_iter([("projectSettingsOverrides".to_string(), Value::Object(gone))]);
    match settings.apply_patch(&patch, None) {
        Ok(Ok(_)) => {}
        _ => eprintln!("warning: settings of deleted projects were not removed"),
    }
}
