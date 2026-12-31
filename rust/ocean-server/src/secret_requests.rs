//! Secrets an agent asks the user for (`secrets/SecretRequests.ts`). Answers
//! stay in the secret store behind one-use refs, and the thread records only how
//! the request ended. A `file` request moves its value to an owner-only file for
//! the agent's own shell, as does a secret the user pasted in chat.

use std::{
    fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use hmac::{Hmac, KeyInit, Mac};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{Map, Value, json};
use sha2::Sha256;

use crate::{secret_refs, secret_store, state::AppState};

const PREFIX: &str = "secret-ref:";
const TTL: Duration = Duration::from_secs(24 * 60 * 60);
const SALT: &str = "secret-request-salt";

/// One answer at a time: fields are stored one by one, so two answers could
/// otherwise each keep some of their values on one card.
static ANSWERING: Mutex<()> = Mutex::new(());
/// One taking at a time, so a ref is never used twice.
static TAKING: Mutex<()> = Mutex::new(());
static SALTING: Mutex<()> = Mutex::new(());

/// Why a request could not be served, by Node's reason names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Failed {
    Load,
    NotFound,
    AlreadyAnswered,
    FieldsMismatch,
    AgentStopped,
    Store,
    ReferenceUnreadable,
    Record,
    InvalidRef,
    Read,
    RefUnavailable,
    RefExpired,
    Consume,
    NotAFileRequest,
}

impl Failed {
    fn reason(self) -> &'static str {
        match self {
            Self::Load => "load_failed",
            Self::NotFound => "not_found",
            Self::AlreadyAnswered => "already_answered",
            Self::FieldsMismatch => "fields_mismatch",
            Self::AgentStopped => "agent_stopped",
            Self::Store => "store_failed",
            Self::ReferenceUnreadable => "reference_unreadable",
            Self::Record => "record_failed",
            Self::InvalidRef => "invalid_ref",
            Self::Read => "read_failed",
            Self::RefUnavailable => "ref_unavailable",
            Self::RefExpired => "ref_expired",
            Self::Consume => "consume_failed",
            Self::NotAFileRequest => "not_a_file_request",
        }
    }

    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::Load => "Could not load the secret request.",
            Self::NotFound => "This secret request no longer exists.",
            Self::AlreadyAnswered => "This secret request was already answered.",
            Self::FieldsMismatch => {
                "This request asks for different values. Update the app and try again."
            }
            Self::AgentStopped => "The agent that asked has stopped, so this secret can't be used.",
            Self::Store => "Could not store the secret.",
            Self::ReferenceUnreadable => "Could not read the secret from the secret provider.",
            Self::Record => "Saved the secret, but could not update the request.",
            Self::InvalidRef => "That secretRef is not valid.",
            Self::Read => "Could not read the secret.",
            Self::RefUnavailable => {
                "That secretRef was already used or does not exist. Ask the user again with request_secret."
            }
            Self::RefExpired => "That secretRef expired. Ask the user again with request_secret.",
            Self::Consume => "Could not use that secretRef. Try again.",
            Self::NotAFileRequest => {
                "The user did not save this secret for shell use. Ask again with request_secret and delivery: \"file\"."
            }
        }
    }

    /// The socket's error.
    fn wire(self) -> Value {
        json!({ "_tag": "SecretRequestError", "reason": self.reason() })
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        })
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn state_dir(state: &AppState) -> Result<PathBuf, Failed> {
    state.settings.state_dir().ok_or(Failed::Store)
}

/// The ref of one answered value. It is keyed by a salt only this computer has,
/// shared with the Node server, so a ref survives a restart of either.
fn ref_for(
    state_dir: &Path,
    thread_id: &str,
    item_id: &str,
    field: Option<&str>,
) -> Result<String, Failed> {
    let salt = {
        let _one = SALTING.lock().unwrap_or_else(PoisonError::into_inner);
        match secret_store::read(state_dir, SALT).map_err(|_| Failed::Store)? {
            Some(salt) if !salt.is_empty() => salt,
            _ => {
                let mut salt = [0u8; 32];
                getrandom::fill(&mut salt).map_err(|_| Failed::Store)?;
                secret_store::write(state_dir, SALT, &salt).map_err(|_| Failed::Store)?;
                salt.to_vec()
            }
        }
    };
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(hex(&salt).as_bytes())
        .map_err(|_| Failed::Store)?;
    mac.update(thread_id.as_bytes());
    mac.update(&[0]);
    mac.update(item_id.as_bytes());
    if let Some(field) = field {
        mac.update(&[0]);
        mac.update(field.as_bytes());
    }
    let tag = hex(&mac.finalize().into_bytes());
    Ok(format!("{PREFIX}{}", &tag[..32]))
}

fn id_of(secret_ref: &str) -> &str {
    secret_ref.strip_prefix(PREFIX).unwrap_or(secret_ref)
}

fn store_name(secret_ref: &str) -> String {
    format!("secret-request-{}", id_of(secret_ref))
}

/// The names of a card's values; a card without fields has one, unnamed.
fn field_names(card: &Value) -> Vec<Option<String>> {
    match card["fields"].as_array() {
        None => vec![None],
        Some(fields) => fields
            .iter()
            .filter_map(|field| field["name"].as_str().map(|name| Some(name.to_string())))
            .collect(),
    }
}

fn record(
    conn: &Connection,
    sql: &str,
    id: &str,
    thread_id: &str,
) -> Result<Option<Value>, Failed> {
    conn.query_row(sql, [id, thread_id], |row| row.get::<_, String>(0))
        .optional()
        .map_err(|_| Failed::Load)?
        .map(|text| serde_json::from_str(&text).map_err(|_| Failed::Load))
        .transpose()
}

/// What a thread says of one of its cards and of the run that asked.
pub(crate) struct Asked {
    pub card: Option<Value>,
    pub run: Option<Value>,
    pub project_id: String,
}

pub(crate) fn asked(state: &AppState, thread_id: &str, item_id: &str) -> Result<Asked, Failed> {
    let chat = state.chat.as_ref().ok_or(Failed::Load)?;
    let (thread_id, item_id) = (thread_id.to_string(), item_id.to_string());
    chat.writer
        .run(move |conn| {
            let card = record(
                conn,
                "SELECT payload_json FROM orchestration_v2_projection_turn_items
                 WHERE turn_item_id = ?1 AND thread_id = ?2",
                &item_id,
                &thread_id,
            )?
            .filter(|card| card["type"] == "secret_request");
            let run = match card.as_ref().and_then(|card| card["runId"].as_str()) {
                Some(run_id) => record(
                    conn,
                    "SELECT payload_json FROM orchestration_v2_projection_runs
                     WHERE run_id = ?1 AND thread_id = ?2",
                    run_id,
                    &thread_id,
                )?,
                None => None,
            };
            let project_id = conn
                .query_row(
                    "SELECT project_id FROM orchestration_v2_projection_threads
                     WHERE thread_id = ?1",
                    [&thread_id],
                    |row| row.get(0),
                )
                .map_err(|_| Failed::Load)?;
            Ok(Asked {
                card,
                run,
                project_id,
            })
        })
        .map_err(|_| Failed::Load)?
}

pub(crate) fn is_over(run: &Value) -> bool {
    matches!(
        run["status"].as_str(),
        Some("completed" | "interrupted" | "failed" | "cancelled" | "rolled_back")
    )
}

/// The answer's value for each answered field: every required one, no unknown
/// one, and at least one.
fn values(card: &Value, answer: &Value) -> Option<Vec<(Option<String>, String)>> {
    let filled = |value: &Value| {
        value
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(String::from)
    };
    let Some(fields) = card["fields"].as_array() else {
        return Some(vec![(None, filled(&answer["secret"])?)]);
    };
    let given = answer["values"].as_object()?;
    let mut entries = Vec::new();
    for field in fields {
        let name = field["name"].as_str()?;
        match given.get(name) {
            Some(value) => entries.push((Some(name.to_string()), filled(value)?)),
            None if field["optional"] == true => {}
            None => return None,
        }
    }
    (!entries.is_empty() && entries.len() == given.len()).then_some(entries)
}

fn forget(state_dir: &Path, thread_id: &str, card: &Value) {
    let item_id = card["id"].as_str().unwrap_or_default();
    for field in field_names(card) {
        if let Ok(secret_ref) = ref_for(state_dir, thread_id, item_id, field.as_deref())
            && secret_store::delete(state_dir, &store_name(&secret_ref)).is_err()
        {
            eprintln!("could not delete a secret request's value");
        }
    }
}

/// Reads the value a provider's reference names, again if the last read failed.
fn referenced(state: &AppState, answer: &Value) -> Result<String, Failed> {
    let reference =
        secret_refs::Reference::of(&answer["reference"]).ok_or(Failed::ReferenceUnreadable)?;
    secret_refs::forget(&reference);
    secret_refs::read(state, std::slice::from_ref(&reference))
        .pop()
        .flatten()
        .filter(|value| !value.trim().is_empty())
        .ok_or(Failed::ReferenceUnreadable)
}

fn answered(state: &AppState, input: &Value) -> Result<(), Failed> {
    let thread_id = input["threadId"].as_str().unwrap_or_default();
    let item_id = input["turnItemId"].as_str().unwrap_or_default();
    let found = asked(state, thread_id, item_id)?;
    let card = found.card.ok_or(Failed::NotFound)?;
    if card["runId"].is_null() || card["nodeId"].is_null() {
        return Err(Failed::NotFound);
    }
    if card["secretStatus"] != "pending" {
        return Err(Failed::AlreadyAnswered);
    }
    if found.run.as_ref().is_none_or(is_over) {
        return Err(Failed::AgentStopped);
    }
    let folder = state_dir(state)?;
    let answer = &input["answer"];
    // Written before the card says so: a retry replaces what a failed one left.
    let kept = match answer["type"].as_str() {
        Some("decline") => None,
        Some("reference") if card["fields"].is_null() => {
            Some(vec![(None, referenced(state, answer)?)])
        }
        _ => Some(values(&card, answer).ok_or(Failed::FieldsMismatch)?),
    };
    let remove = |field: Option<&str>| -> Result<(), Failed> {
        let secret_ref = ref_for(&folder, thread_id, item_id, field)?;
        secret_store::delete(&folder, &store_name(&secret_ref)).map_err(|_| Failed::Store)
    };
    let write = |field: Option<&str>, value: &str| -> Result<(), Failed> {
        let secret_ref = ref_for(&folder, thread_id, item_id, field)?;
        let stored = json!({
            "projectId": found.project_id,
            "value": value,
            "savedAt": now_ms(),
        });
        secret_store::write(
            &folder,
            &store_name(&secret_ref),
            stored.to_string().as_bytes(),
        )
        .map_err(|_| Failed::Store)
    };
    match &kept {
        None => {
            for field in field_names(&card) {
                remove(field.as_deref())?;
            }
        }
        Some(kept) => {
            let stored = kept
                .iter()
                .try_for_each(|(field, value)| write(field.as_deref(), value))
                .and_then(|()| {
                    field_names(&card)
                        .into_iter()
                        .filter(|name| !kept.iter().any(|(field, _)| field == name))
                        .try_for_each(|name| remove(name.as_deref()))
                });
            if let Err(failed) = stored {
                forget(&folder, thread_id, &card);
                return Err(failed);
            }
        }
    }
    let status = if kept.is_some() { "saved" } else { "declined" };
    let mut command = json!({
        "type": "secret_request.record",
        "commandId": format!("secret-request:{item_id}:{status}"),
        "threadId": thread_id,
        "turnItemId": item_id,
        "secretStatus": status,
    });
    for key in [
        "runId",
        "nodeId",
        "label",
        "reason",
        "url",
        "placeholder",
        "delivery",
        "fields",
    ] {
        if !card[key].is_null() {
            command[key] = card[key].clone();
        }
    }
    let chat = state.chat.as_ref().ok_or(Failed::Record)?;
    if chat.engine.dispatch(command).is_err() {
        if kept.is_some() {
            forget(&folder, thread_id, &card);
        }
        return Err(Failed::Record);
    }
    // The wait may have closed the card first: nobody gets the refs then.
    if kept.is_some()
        && asked(state, thread_id, item_id)
            .map_err(|_| Failed::Record)?
            .card
            .is_some_and(|card| card["secretStatus"] != "saved")
    {
        forget(&folder, thread_id, &card);
        return Err(Failed::AgentStopped);
    }
    Ok(())
}

/// The ref of a saved card without fields, while its value is still held.
pub(crate) fn saved_ref(state: &AppState, thread_id: &str, item_id: &str) -> Option<String> {
    let folder = state_dir(state).ok()?;
    let secret_ref = ref_for(&folder, thread_id, item_id, None).ok()?;
    secret_store::read(&folder, &store_name(&secret_ref))
        .ok()
        .flatten()
        .map(|_| secret_ref)
}

/// A live ref's value, left in the store.
fn peek(state_dir: &Path, secret_ref: &str, project_id: &str) -> Result<String, Failed> {
    let valid = secret_ref.strip_prefix(PREFIX).is_some_and(|id| {
        id.len() == 32
            && id
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    });
    if !valid {
        return Err(Failed::InvalidRef);
    }
    let name = store_name(secret_ref);
    let stored: Value = secret_store::read(state_dir, &name)
        .map_err(|_| Failed::Read)?
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or(Failed::RefUnavailable)?;
    let (Some(value), Some(saved_at)) = (stored["value"].as_str(), stored["savedAt"].as_u64())
    else {
        return Err(Failed::RefUnavailable);
    };
    if stored["projectId"] != project_id {
        return Err(Failed::RefUnavailable);
    }
    if u128::from(now_ms().saturating_sub(saved_at)) > TTL.as_millis() {
        let _ = secret_store::delete(state_dir, &name);
        return Err(Failed::RefExpired);
    }
    Ok(value.to_string())
}

/// Takes a ref's value, once. A ref that cannot be deleted is not handed out.
pub(crate) fn consume(
    state: &AppState,
    secret_ref: &str,
    project_id: &str,
) -> Result<String, Failed> {
    let folder = state_dir(state)?;
    let _one = TAKING.lock().unwrap_or_else(PoisonError::into_inner);
    let value = peek(&folder, secret_ref, project_id)?;
    secret_store::delete(&folder, &store_name(secret_ref)).map_err(|_| Failed::Consume)?;
    Ok(value)
}

fn files_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("secrets").join("files")
}

fn write_file(folder: &Path, file: &Path, value: &str) -> Result<(), Failed> {
    fs::create_dir_all(folder).map_err(|_| Failed::Store)?;
    #[cfg(windows)]
    ocean_windows::restrict_to_owner(folder).map_err(|_| Failed::Store)?;
    let partial = file.with_extension("partial");
    let _ = fs::remove_file(&partial);
    // A new file only: a path that is already there is never followed.
    #[cfg(windows)]
    let mut opened = ocean_windows::create_protected_file(&partial).map_err(|_| Failed::Store)?;
    #[cfg(not(windows))]
    let mut opened = {
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&partial)
            .map_err(|_| Failed::Store)?
    };
    let written = opened.write_all(value.as_bytes());
    drop(opened);
    written
        .and_then(|()| fs::rename(&partial, file))
        .map_err(|_| Failed::Store)
}

/// Moves a saved `file` card's values to owner-only files: `{file}`, or
/// `{files}` by field name.
pub(crate) fn save_to_file(
    state: &AppState,
    thread_id: &str,
    item_id: &str,
) -> Result<Value, Failed> {
    let found = asked(state, thread_id, item_id)?;
    // Only a card that told the user the agent's commands can read the value.
    let card = found
        .card
        .filter(|card| card["secretStatus"] == "saved" && card["delivery"] == "file")
        .ok_or(Failed::NotAFileRequest)?;
    let folder = state_dir(state)?;
    let files = files_dir(&folder);
    let _one = TAKING.lock().unwrap_or_else(PoisonError::into_inner);
    let deliver = |field: Option<&str>| -> Result<String, Failed> {
        let secret_ref = ref_for(&folder, thread_id, item_id, field)?;
        let file = files.join(id_of(&secret_ref));
        // A retry finds the file the first call wrote and finishes its removal.
        if !file.is_file() {
            let value = peek(&folder, &secret_ref, &found.project_id)?;
            write_file(&files, &file, &value)?;
        }
        secret_store::delete(&folder, &store_name(&secret_ref)).map_err(|_| Failed::Consume)?;
        Ok(file.to_string_lossy().into_owned())
    };
    let Some(fields) = card["fields"].as_array() else {
        return Ok(json!({ "file": deliver(None)? }));
    };
    let mut delivered = Map::new();
    for field in fields {
        let name = field["name"].as_str().unwrap_or_default();
        match deliver(Some(name)) {
            Ok(file) => {
                delivered.insert(name.to_string(), json!(file));
            }
            // An optional field the user left empty was never stored.
            Err(Failed::RefUnavailable) if field["optional"] == true => {}
            Err(failed) => return Err(failed),
        }
    }
    Ok(json!({ "files": delivered }))
}

/// Writes a secret the user pasted to an owner-only file and returns its path.
/// A retry with the same key gets the first file, unchanged.
pub(crate) fn save_pasted(
    state: &AppState,
    thread_id: &str,
    namespace: &str,
    key: &str,
    value: &str,
) -> Result<String, Failed> {
    let folder = state_dir(state)?;
    let secret_ref = ref_for(
        &folder,
        thread_id,
        &format!("pasted\u{0}{namespace}\u{0}{key}"),
        None,
    )?;
    let files = files_dir(&folder);
    let file = files.join(id_of(&secret_ref));
    let _one = TAKING.lock().unwrap_or_else(PoisonError::into_inner);
    if !file.is_file() {
        write_file(&files, &file, value)?;
    }
    Ok(file.to_string_lossy().into_owned())
}

/// Removes values and files nobody took within a day.
pub fn sweep(state_dir: &Path) {
    let secrets = state_dir.join("secrets");
    let Ok(entries) = fs::read_dir(&secrets) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(name) = name
            .strip_suffix(".bin")
            .filter(|name| name.starts_with("secret-request-") && *name != SALT)
        else {
            continue;
        };
        let live = secret_store::read(state_dir, name)
            .ok()
            .flatten()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .and_then(|stored| stored["savedAt"].as_u64())
            .is_some_and(|at| u128::from(now_ms().saturating_sub(at)) <= TTL.as_millis());
        if !live && secret_store::delete(state_dir, name).is_err() {
            eprintln!("could not delete an expired secret request value");
        }
    }
    let Ok(files) = fs::read_dir(files_dir(state_dir)) else {
        return;
    };
    for entry in files.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let id = name.strip_suffix(".partial").unwrap_or(&name);
        let ours = id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit());
        let old = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .is_ok_and(|at| at.elapsed().is_ok_and(|age| age > TTL));
        if ours
            && old
            && let Err(error) = fs::remove_file(entry.path())
            && error.kind() != ErrorKind::NotFound
        {
            eprintln!("could not delete an expired secret file");
        }
    }
}

pub(crate) fn is_method(tag: &str) -> bool {
    matches!(tag, "secrets.answerRequest" | "secrets.storePasted")
}

/// The app's two secret methods.
pub(crate) fn answer(state: &AppState, tag: &str, payload: &Value) -> Result<Value, Value> {
    if tag == "secrets.answerRequest" {
        let _one = ANSWERING.lock().unwrap_or_else(PoisonError::into_inner);
        return answered(state, payload)
            .map(|()| Value::Null)
            .map_err(Failed::wire);
    }
    let value = match payload.get("reference").filter(|value| !value.is_null()) {
        Some(_) => referenced(state, payload).map_err(Failed::wire)?,
        None => payload["value"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_string(),
    };
    if value.is_empty() {
        return Err(Failed::Store.wire());
    }
    let file = save_pasted(
        state,
        payload["threadId"].as_str().unwrap_or_default(),
        "composer",
        &uuid::Uuid::new_v4().to_string(),
        &value,
    )
    .map_err(Failed::wire)?;
    Ok(json!({ "file": file }))
}
