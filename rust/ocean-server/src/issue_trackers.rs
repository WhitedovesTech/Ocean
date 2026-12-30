//! `issueTrackers.*` (`IssueTrackerConnections.ts`): the Linear and Jira
//! accounts Settings holds, and which project reads which team or project.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{LazyLock, Mutex, PoisonError},
    thread,
};

use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};

use crate::{
    jira, linear, secret_store,
    state::AppState,
    time,
    tracker::{self, Credential, Failure, Probe, secret_name},
};

/// Account checks, credential writes and removals run one at a time. It counts
/// the disconnects of each tracker's first account, which has no row.
static ACCOUNTS: LazyLock<Mutex<HashMap<String, u64>>> = LazyLock::new(Default::default);

fn detail_of(failure: &Failure) -> String {
    match failure.detail.trim() {
        "" => "The issue tracker request failed.".into(),
        detail => detail.to_string(),
    }
}

fn probe(tracker: &str, credential: &Credential) -> Result<Probe, Failure> {
    match tracker {
        "linear" => linear::probe(&credential.token),
        _ => jira::probe(credential),
    }
}

/// An account whose credential the tracker was just asked about.
fn connected(
    mut row: Value,
    account_id: Option<&str>,
    probe: Result<Probe, Failure>,
    credential: &Credential,
) -> Value {
    if let Some(id) = account_id {
        row["accountId"] = json!(id);
    }
    row["connected"] = json!(true);
    match probe {
        Ok(probe) => {
            row["account"] = json!(probe.account);
            row["detail"] = Value::Null;
            if let Some(workspace) = probe.workspace {
                row["workspace"] = json!(workspace);
            }
            row["scopes"] = json!(probe.scopes);
        }
        Err(failure) => {
            row["account"] = Value::Null;
            row["detail"] = json!(detail_of(&failure));
            row["scopes"] = json!([]);
        }
    }
    row["fields"] = credential.fields_value();
    row
}

pub fn answer(state: &AppState, tag: &str, payload: &Value) -> Result<Value, Value> {
    match tag {
        "issueTrackers.list" => list(state),
        "issueTrackers.connect" => connect(state, payload),
        "issueTrackers.bindProject" => bind_project(state, payload),
        _ => Err(conn_error(
            "none",
            "failed",
            "Unknown issue tracker operation.",
        )),
    }
}

fn conn_error(tracker: &str, reason: &str, detail: &str) -> Value {
    json!({
        "_tag": "IssueTrackerConnectionError",
        "tracker": tracker,
        "reason": reason,
        "detail": detail,
    })
}

fn linear_descriptor() -> Value {
    json!({
        "tracker": "linear",
        "displayName": "Linear",
        "host": "linear.app",
        "scopeNoun": "team",
        "credential": {
            "label": "Personal API key",
            "helpUrl": "https://linear.app/settings/account/security",
        },
    })
}

fn jira_descriptor() -> Value {
    json!({
        "tracker": "jira",
        "displayName": "Jira",
        "host": "atlassian.net",
        "scopeNoun": "project",
        "credential": {
            "label": "API token",
            "helpUrl": "https://id.atlassian.com/manage-profile/security/api-tokens",
            "fields": [
                { "key": "site", "label": "Site", "placeholder": "yourteam.atlassian.net" },
                { "key": "email", "label": "Account email", "placeholder": "you@example.com" },
            ],
        },
    })
}

fn descriptor_for(tracker: &str) -> Option<Value> {
    match tracker {
        "linear" => Some(linear_descriptor()),
        "jira" => Some(jira_descriptor()),
        _ => None,
    }
}

fn disconnected(mut desc: Value, account_id: Option<&str>) -> Value {
    if let Some(obj) = desc.as_object_mut() {
        if let Some(id) = account_id {
            obj.insert("accountId".into(), json!(id));
        }
        obj.insert("connected".into(), json!(false));
        obj.insert("account".into(), Value::Null);
        obj.insert("detail".into(), Value::Null);
        obj.insert("scopes".into(), json!([]));
    }
    desc
}

const REMOVE_FAILED: &str = "The credential could not be removed.";

/// A tracker's row, asking it about the saved credential.
fn current(state: &AppState, tracker: &str, account_id: Option<&str>) -> Result<Value, Value> {
    let Some(row) = descriptor_for(tracker) else {
        return Err(conn_error(
            tracker,
            "unknown-tracker",
            "This server has no such issue tracker.",
        ));
    };
    let stored = tracker::stored(state, tracker, account_id)
        .map_err(|failure| conn_error(tracker, "failed", &failure.detail))?;
    let Some(credential) = stored else {
        return Ok(disconnected(row, account_id));
    };
    let probed = probe(tracker, &credential);
    Ok(connected(row, account_id, probed, &credential))
}

fn open(state: &AppState, flags: OpenFlags) -> Option<Connection> {
    let connection = Connection::open_with_flags(state.db_path.as_deref()?, flags).ok()?;
    connection
        .busy_timeout(std::time::Duration::from_secs(5))
        .ok()?;
    Some(connection)
}

fn reading(state: &AppState) -> Option<Connection> {
    open(state, OpenFlags::SQLITE_OPEN_READ_ONLY)
}

fn writing(state: &AppState) -> Option<Connection> {
    open(state, OpenFlags::SQLITE_OPEN_READ_WRITE)
}

fn accounts(state: &AppState) -> Option<Vec<(String, String)>> {
    let connection = reading(state)?;
    let mut statement = connection
        .prepare("SELECT tracker, account_id FROM issue_tracker_accounts ORDER BY created_at, account_id")
        .ok()?;
    let rows = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .ok()?;
    rows.collect::<rusqlite::Result<_>>().ok()
}

/// Every binding, keyed by project.
fn bindings(state: &AppState) -> Option<BTreeMap<String, Value>> {
    let connection = reading(state)?;
    let mut statement = connection
        .prepare(
            "SELECT project_id, tracker, account_id, scope, additional_scopes FROM issue_tracker_bindings",
        )
        .ok()?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })
        .ok()?;
    let mut found = BTreeMap::new();
    for row in rows {
        let (project, tracker, account_id, scope, additional) = row.ok()?;
        let additional: Vec<String> = serde_json::from_str(&additional).ok()?;
        let mut binding = json!({"tracker": tracker, "scope": scope});
        if let Some(account_id) = account_id {
            binding["accountId"] = json!(account_id);
        }
        if !additional.is_empty() {
            binding["additionalScopes"] = json!(additional);
        }
        found.insert(project, binding);
    }
    Some(found)
}

/// Errors about no tracker in particular are filed under the first one.
const ANY_TRACKER: &str = "linear";

fn list(state: &AppState) -> Result<Value, Value> {
    let failed = |detail| conn_error(ANY_TRACKER, "failed", detail);
    let saved = accounts(state)
        .ok_or_else(|| failed("The saved accounts could not be read."))?
        .into_iter()
        .filter(|(tracker, _)| descriptor_for(tracker).is_some());
    let wanted: Vec<(String, Option<String>)> = [("linear".into(), None), ("jira".into(), None)]
        .into_iter()
        .chain(saved.map(|(tracker, id)| (tracker, Some(id))))
        .collect();
    // Each row asks its tracker, four at a time.
    let mut rows = Vec::with_capacity(wanted.len());
    for group in wanted.chunks(4) {
        thread::scope(|threads| {
            let asked: Vec<_> = group
                .iter()
                .map(|(tracker, id)| threads.spawn(move || current(state, tracker, id.as_deref())))
                .collect();
            rows.extend(asked.into_iter().map(|row| {
                row.join()
                    .unwrap_or_else(|_| Err(failed("The issue tracker request failed.")))
            }));
        });
    }
    let mut trackers = rows.into_iter().collect::<Result<Vec<_>, _>>()?;
    let accounts = trackers.split_off(2);
    let (added, first): (BTreeMap<_, _>, BTreeMap<_, _>) = bindings(state)
        .ok_or_else(|| failed("The project bindings could not be read."))?
        .into_iter()
        .partition(|(_, binding)| binding.get("accountId").is_some());
    Ok(json!({
        "trackers": trackers,
        "accounts": accounts,
        "bindings": first,
        "accountBindings": added,
    }))
}

fn require_account(state: &AppState, tracker: &str, account_id: &str) -> Result<(), Value> {
    let saved = accounts(state)
        .ok_or_else(|| conn_error(tracker, "failed", "The saved accounts could not be read."))?;
    if saved
        .iter()
        .any(|(kind, id)| kind == tracker && id == account_id)
    {
        return Ok(());
    }
    Err(conn_error(
        tracker,
        "failed",
        "This account is not saved on the server.",
    ))
}

fn disconnect(state: &AppState, tracker: &str, account_id: Option<&str>) -> Result<(), Value> {
    secret_store::remove(state, &secret_name(tracker, account_id))
        .map_err(|_| conn_error(tracker, "failed", REMOVE_FAILED))?;
    let cleared = || -> Option<()> {
        let mut connection = writing(state)?;
        let transaction = connection.transaction().ok()?;
        match account_id {
            Some(id) => {
                for table in ["issue_tracker_bindings", "issue_tracker_accounts"] {
                    let sql = format!("DELETE FROM {table} WHERE tracker = ?1 AND account_id = ?2");
                    transaction.execute(&sql, [tracker, id]).ok()?;
                }
            }
            None => {
                transaction
                    .execute(
                        "DELETE FROM issue_tracker_bindings WHERE tracker = ?1 AND account_id IS NULL",
                        [tracker],
                    )
                    .ok()?;
            }
        }
        transaction.commit().ok()
    };
    cleared().ok_or_else(|| {
        conn_error(
            tracker,
            "failed",
            "The project bindings could not be cleared.",
        )
    })
}

fn connect(state: &AppState, payload: &Value) -> Result<Value, Value> {
    let tracker = payload["tracker"].as_str().unwrap_or_default();
    let Some(row) = descriptor_for(tracker) else {
        return Err(conn_error(
            tracker,
            "unknown-tracker",
            "This server has no such issue tracker.",
        ));
    };
    let account_id = payload["accountId"].as_str();
    let add = payload["addAccount"] == true;
    let Some(token) = payload["token"].as_str() else {
        if add {
            return Err(conn_error(
                tracker,
                "failed",
                "A new account needs a credential.",
            ));
        }
        let mut disconnects = ACCOUNTS.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(id) = account_id {
            require_account(state, tracker, id)?;
        }
        disconnect(state, tracker, account_id)?;
        if account_id.is_none() {
            *disconnects.entry(tracker.to_string()).or_default() += 1;
        }
        return Ok(disconnected(row, account_id));
    };
    let wanted: &[(&str, &str)] = if tracker == "jira" {
        &[("site", "site"), ("email", "account email")]
    } else {
        &[]
    };
    let mut fields = Vec::new();
    for (key, label) in wanted {
        let Some(value) = payload["fields"][*key].as_str() else {
            let name = row["displayName"].as_str().unwrap_or_default();
            let detail = format!("{name} needs its {label} too.");
            return Err(conn_error(tracker, "rejected", &detail));
        };
        fields.push((key.to_string(), value.to_string()));
    }
    let credential = Credential {
        token: token.to_string(),
        fields,
    };
    let count = |disconnects: &HashMap<String, u64>| disconnects.get(tracker).copied();
    let before = (account_id.is_none() && !add)
        .then(|| count(&ACCOUNTS.lock().unwrap_or_else(PoisonError::into_inner)));
    // The tracker is asked before the lock, so a slow probe holds nothing up.
    let probed = probe(tracker, &credential).map_err(|failure| {
        let reason = if failure.reason == "unauthenticated" {
            "rejected"
        } else {
            "failed"
        };
        conn_error(tracker, reason, &detail_of(&failure))
    })?;
    let disconnects = ACCOUNTS.lock().unwrap_or_else(PoisonError::into_inner);
    let account_id = if add {
        Some(uuid::Uuid::new_v4().to_string())
    } else {
        if let Some(id) = account_id {
            require_account(state, tracker, id)?;
        }
        account_id.map(str::to_string)
    };
    if before.is_some_and(|before| before != count(&disconnects)) {
        return Err(conn_error(
            tracker,
            "failed",
            "This account was disconnected while checking the credential.",
        ));
    }
    save(state, tracker, account_id.as_deref(), add, &credential)?;
    Ok(connected(
        row,
        account_id.as_deref(),
        Ok(probed),
        &credential,
    ))
}

/// Stores a credential its tracker accepted, unless another account holds it.
fn save(
    state: &AppState,
    tracker: &str,
    account_id: Option<&str>,
    add: bool,
    credential: &Credential,
) -> Result<(), Value> {
    let failed = |detail: &str| conn_error(tracker, "failed", detail);
    let written = credential.encode();
    let saved = accounts(state).ok_or_else(|| failed("The saved accounts could not be read."))?;
    let others = saved
        .iter()
        .filter(|(kind, _)| kind == tracker)
        .map(|(_, id)| Some(id.as_str()));
    for other in [None].into_iter().chain(others) {
        if other == account_id {
            continue;
        }
        let stored = secret_store::get(state, &secret_name(tracker, other))
            .map_err(|_| failed("The stored credential could not be read."))?;
        if stored.as_deref() == Some(written.as_slice()) {
            return Err(failed(
                "This credential is already connected as another account.",
            ));
        }
    }
    secret_store::set(state, &secret_name(tracker, account_id), &written)
        .map_err(|_| failed("The credential could not be stored."))?;
    let Some(id) = account_id.filter(|_| add) else {
        return Ok(());
    };
    let added = writing(state).and_then(|connection| {
        connection
            .execute(
                "INSERT INTO issue_tracker_accounts (tracker, account_id, created_at) VALUES (?1, ?2, ?3)",
                rusqlite::params![tracker, id, time::now_iso_utc()],
            )
            .ok()
    });
    if added.is_none() {
        let _ = secret_store::remove(state, &secret_name(tracker, account_id));
        return Err(failed("The account could not be saved."));
    }
    Ok(())
}

fn bind_project(state: &AppState, payload: &Value) -> Result<Value, Value> {
    let project_id = payload["projectId"].as_str().unwrap_or_default();
    let binding = payload["binding"].as_object();
    let tracker = binding
        .and_then(|binding| binding.get("tracker"))
        .and_then(Value::as_str)
        .unwrap_or(ANY_TRACKER);
    let save_failed = || conn_error(tracker, "failed", "The project binding could not be saved.");
    let Some(binding) = binding else {
        let current = bindings(state).ok_or_else(|| {
            conn_error(tracker, "failed", "The project bindings could not be read.")
        })?;
        // An unbind that does not name the binding's account leaves it alone.
        if current
            .get(project_id)
            .is_some_and(|current| current["accountId"].as_str() != payload["accountId"].as_str())
        {
            return Ok(Value::Null);
        }
        writing(state)
            .ok_or_else(save_failed)?
            .execute(
                "DELETE FROM issue_tracker_bindings WHERE project_id = ?1",
                [project_id],
            )
            .map_err(|_| save_failed())?;
        return Ok(Value::Null);
    };
    if descriptor_for(tracker).is_none() {
        return Err(conn_error(
            tracker,
            "unknown-tracker",
            "This server has no such issue tracker.",
        ));
    }
    let account_id = binding.get("accountId").and_then(Value::as_str);
    if let Some(id) = account_id {
        require_account(state, tracker, id)?;
    }
    let additional = binding
        .get("additionalScopes")
        .filter(|scopes| scopes.is_array())
        .map_or_else(|| "[]".to_string(), Value::to_string);
    writing(state)
        .ok_or_else(save_failed)?
        .execute(
            "INSERT INTO issue_tracker_bindings (project_id, tracker, account_id, scope, additional_scopes, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT (project_id) DO UPDATE SET tracker = excluded.tracker,
               account_id = excluded.account_id, scope = excluded.scope,
               additional_scopes = excluded.additional_scopes, updated_at = excluded.updated_at",
            rusqlite::params![
                project_id,
                tracker,
                account_id,
                binding.get("scope").and_then(Value::as_str).unwrap_or_default(),
                additional,
                time::now_iso_utc()
            ],
        )
        .map_err(|_| save_failed())?;
    Ok(Value::Null)
}
