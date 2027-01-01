//! `scheduled_tasks` as Node reads and writes it. Every function takes the
//! writer's connection, so a caller's transaction covers it.

use rusqlite::{
    Connection, OptionalExtension, Row as SqlRow, Transaction, TransactionBehavior, params,
};
use serde_json::{Map, Value, json};

use super::input;

/// The task's stored columns.
#[derive(Debug, Clone)]
pub(crate) struct Row {
    pub task_id: String,
    pub title: String,
    pub prompt: String,
    pub enabled: bool,
    pub schedule_json: String,
    pub project_id: String,
    pub thread_id: Option<String>,
    pub thread_mode: String,
    pub send_mode: String,
    pub workspace_strategy_json: String,
    pub model_selection_json: String,
    pub runtime_mode: String,
    pub interaction_mode: String,
    pub created_by: String,
    pub creation_source: String,
    pub created_from_json: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub next_run_at: Option<String>,
    pub last_run_at: Option<String>,
    pub last_run_status: String,
    pub last_run_error: Option<String>,
    pub last_run_queued: bool,
    pub pending_outcome_thread_id: Option<String>,
    pub pending_outcome_message_id: Option<String>,
    pub run_count: i64,
    pub gate_script: Option<String>,
    pub webhook_token: Option<String>,
    pub webhook_secret: Option<String>,
}

/// A transaction that takes the write lock first: the effect worker writes on a
/// connection of its own, and a read lock cannot be raised past its commit.
pub(crate) fn begin(conn: &Connection) -> rusqlite::Result<Transaction<'_>> {
    Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
}

const COLUMNS: &str = "task_id, title, prompt, enabled, schedule_json, project_id, thread_id,
    thread_mode, send_mode, workspace_strategy_json, model_selection_json, runtime_mode,
    interaction_mode, created_by, creation_source, created_from_json, created_at, updated_at,
    next_run_at, last_run_at, last_run_status, last_run_error, last_run_queued,
    pending_outcome_thread_id, pending_outcome_message_id, run_count, gate_script,
    webhook_token, webhook_secret";

fn read(row: &SqlRow<'_>) -> rusqlite::Result<Row> {
    Ok(Row {
        task_id: row.get(0)?,
        title: row.get(1)?,
        prompt: row.get(2)?,
        enabled: row.get::<_, i64>(3)? == 1,
        schedule_json: row.get(4)?,
        project_id: row.get(5)?,
        thread_id: row.get(6)?,
        thread_mode: row.get(7)?,
        send_mode: row.get(8)?,
        workspace_strategy_json: row.get(9)?,
        model_selection_json: row.get(10)?,
        runtime_mode: row.get(11)?,
        interaction_mode: row.get(12)?,
        created_by: row.get(13)?,
        creation_source: row.get(14)?,
        created_from_json: row.get(15)?,
        created_at: row.get(16)?,
        updated_at: row.get(17)?,
        next_run_at: row.get(18)?,
        last_run_at: row.get(19)?,
        last_run_status: row.get(20)?,
        last_run_error: row.get(21)?,
        last_run_queued: row.get::<_, i64>(22)? == 1,
        pending_outcome_thread_id: row.get(23)?,
        pending_outcome_message_id: row.get(24)?,
        run_count: row.get(25)?,
        gate_script: row.get(26)?,
        webhook_token: row.get(27)?,
        webhook_secret: row.get(28)?,
    })
}

pub(crate) fn find(conn: &Connection, id: &str) -> rusqlite::Result<Option<Row>> {
    let sql = format!("SELECT {COLUMNS} FROM scheduled_tasks WHERE task_id = ?1");
    conn.query_row(&sql, [id], read).optional()
}

/// Newest first; not by `updated_at`, which runs and edits rewrite.
pub(crate) fn all(conn: &Connection) -> rusqlite::Result<Vec<Row>> {
    let sql =
        format!("SELECT {COLUMNS} FROM scheduled_tasks ORDER BY created_at DESC, task_id ASC");
    conn.prepare(&sql)?.query_map([], read)?.collect()
}

pub(crate) fn due(conn: &Connection, now: &str) -> rusqlite::Result<Vec<Row>> {
    let sql = format!(
        "SELECT {COLUMNS} FROM scheduled_tasks
         WHERE enabled = 1 AND next_run_at IS NOT NULL
           AND next_run_at <= ?1 AND last_run_status <> 'running'
         ORDER BY next_run_at ASC, task_id ASC"
    );
    conn.prepare(&sql)?.query_map([now], read)?.collect()
}

fn actor(value: &str, allowed: &[&str]) -> Option<String> {
    allowed.contains(&value).then(|| value.to_string())
}

fn json_of(text: &str) -> Option<Value> {
    serde_json::from_str(text).ok()
}

/// The `ScheduledTask` a row holds, or nothing when the contract refuses it.
pub(crate) fn task(row: &Row) -> Option<Value> {
    let schedule = input::schedule(&json_of(&row.schedule_json)?, false)?;
    let text = |value: &str| input::text(&json!(value));
    let mut task = Map::new();
    let mut put = |key: &str, value: Value| {
        task.insert(key.to_string(), value);
    };
    put("id", json!(text(&row.task_id)?));
    put("title", json!(text(&row.title)?));
    put("prompt", json!(text(&row.prompt)?));
    put("enabled", json!(row.enabled));
    let webhook = schedule["type"] == "webhook";
    put("schedule", schedule);
    put("projectId", json!(text(&row.project_id)?));
    put(
        "threadId",
        match &row.thread_id {
            Some(thread) => json!(text(thread)?),
            None => Value::Null,
        },
    );
    put(
        "threadMode",
        json!(actor(&row.thread_mode, input::THREAD_MODES)?),
    );
    put("sendMode", json!(actor(&row.send_mode, input::SEND_MODES)?));
    put(
        "workspaceStrategy",
        input::strategy(&json_of(&row.workspace_strategy_json)?)?,
    );
    put(
        "modelSelection",
        input::model_selection(&json_of(&row.model_selection_json)?)?,
    );
    put(
        "runtimeMode",
        json!(actor(&row.runtime_mode, input::RUNTIME_MODES)?),
    );
    put(
        "interactionMode",
        json!(actor(&row.interaction_mode, input::INTERACTION_MODES)?),
    );
    put("createdBy", json!(actor(&row.created_by, input::ACTORS)?));
    put(
        "creationSource",
        json!(actor(&row.creation_source, input::SOURCES)?),
    );
    if let Some(from) = &row.created_from_json {
        put("createdFrom", input::thread_reference(&json_of(from)?)?);
    }
    put("createdAt", json!(row.created_at));
    put("updatedAt", json!(row.updated_at));
    put("nextRunAt", json!(row.next_run_at));
    put("lastRunAt", json!(row.last_run_at));
    put(
        "lastRunStatus",
        json!(actor(
            &row.last_run_status,
            &["never", "running", "succeeded", "failed"]
        )?),
    );
    put("lastRunError", json!(row.last_run_error));
    if row.last_run_queued {
        put("lastRunQueued", json!(true));
    }
    if row.pending_outcome_message_id.is_some() && row.last_run_status == "succeeded" {
        put("lastRunInProgress", json!(true));
    }
    (row.run_count >= 0).then_some(())?;
    put("runCount", json!(row.run_count));
    if let Some(gate) = &row.gate_script {
        put("gateScript", json!(text(gate)?));
    }
    if webhook && let Some(token) = &row.webhook_token {
        put(
            "webhook",
            json!({
                "path": webhook_path(&row.task_id, token),
                // The public address needs Ocean Connect, which this server has not.
                "url": Value::Null,
                "hasSecret": row.webhook_secret.is_some(),
            }),
        );
    }
    Some(Value::Object(task))
}

pub(crate) const WEBHOOK_PREFIX: &str = "/api/hooks";

/// `encodeURIComponent`.
pub(crate) fn encode_component(text: &str) -> String {
    let kept = |b: u8| b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b);
    text.bytes()
        .map(|b| {
            if kept(b) {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn webhook_path(task_id: &str, token: &str) -> String {
    format!("{WEBHOOK_PREFIX}/{}/{token}", encode_component(task_id))
}

/// `DateTime.formatIso`: UTC to the millisecond, with a signed six-digit year
/// outside 0000 to 9999.
pub(crate) fn iso(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    let of_day = ms.rem_euclid(86_400_000);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let year = if (0..=9999).contains(&year) {
        format!("{year:04}")
    } else {
        format!("{}{:06}", if year < 0 { '-' } else { '+' }, year.abs())
    };
    format!(
        "{year}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        of_day / 3_600_000,
        of_day / 60_000 % 60,
        of_day / 1_000 % 60,
        of_day % 1_000
    )
}

/// What a save writes besides the task itself.
pub(crate) struct Save {
    pub require_existing: bool,
    /// The send mode the save named; the stored one is kept otherwise.
    pub send_mode: Option<String>,
    /// The schedule this save read, when it left the schedule unchanged.
    pub kept_schedule: Option<Value>,
    /// The thread this save unbinds; any other stored thread is kept.
    pub unbound_thread: Option<String>,
    pub token: Option<String>,
    pub secret: Option<String>,
    pub secret_changed: bool,
}

/// Run transitions own the run columns; a save never writes over them. Answers
/// whether a row was written, which a deleted task's edit does not do.
pub(crate) fn save(conn: &Connection, task: &Value, save: &Save) -> rusqlite::Result<bool> {
    let field = |key: &str| task[key].as_str();
    let encoded = |value: &Value| (!value.is_null()).then(|| value.to_string());
    let kept = save.kept_schedule.as_ref().map(input::schedule_text);
    let written: Option<String> = conn
        .query_row(
            "INSERT INTO scheduled_tasks (
               task_id, title, prompt, enabled, schedule_json, project_id, thread_id, thread_mode,
               send_mode, workspace_strategy_json, model_selection_json, runtime_mode,
               interaction_mode, created_by, creation_source, created_from_json, created_at,
               updated_at, next_run_at, last_run_at, last_run_status, last_run_error, run_count,
               gate_script, webhook_token, webhook_secret
             )
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17,
               ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26
             WHERE ?27 = 1 OR EXISTS (SELECT 1 FROM scheduled_tasks WHERE task_id = ?1)
             ON CONFLICT (task_id) DO UPDATE SET
               title = excluded.title,
               prompt = excluded.prompt,
               enabled = excluded.enabled,
               schedule_json = excluded.schedule_json,
               project_id = excluded.project_id,
               thread_id = CASE
                 WHEN excluded.thread_mode = 'new_thread' THEN NULL
                 WHEN excluded.project_id != scheduled_tasks.project_id THEN excluded.thread_id
                 ELSE COALESCE(excluded.thread_id, NULLIF(scheduled_tasks.thread_id, ?28))
               END,
               thread_mode = excluded.thread_mode,
               send_mode = COALESCE(?29, scheduled_tasks.send_mode),
               workspace_strategy_json = excluded.workspace_strategy_json,
               model_selection_json = excluded.model_selection_json,
               runtime_mode = excluded.runtime_mode,
               interaction_mode = excluded.interaction_mode,
               gate_script = excluded.gate_script,
               updated_at = excluded.updated_at,
               next_run_at = CASE
                 WHEN ?30 = 1
                   AND scheduled_tasks.schedule_json IN (excluded.schedule_json, ?31)
                   AND scheduled_tasks.enabled = excluded.enabled
                 THEN scheduled_tasks.next_run_at
                 ELSE excluded.next_run_at
               END,
               webhook_token = CASE
                 WHEN excluded.webhook_token IS NULL THEN NULL
                 ELSE COALESCE(scheduled_tasks.webhook_token, excluded.webhook_token)
               END,
               webhook_secret = CASE
                 WHEN ?32 = 1 THEN excluded.webhook_secret
                 ELSE scheduled_tasks.webhook_secret
               END
             RETURNING task_id",
            params![
                field("id"),
                field("title"),
                field("prompt"),
                task["enabled"] == true,
                input::schedule_text(&task["schedule"]),
                field("projectId"),
                field("threadId"),
                field("threadMode"),
                field("sendMode"),
                task["workspaceStrategy"].to_string(),
                task["modelSelection"].to_string(),
                field("runtimeMode"),
                field("interactionMode"),
                field("createdBy"),
                field("creationSource"),
                encoded(&task["createdFrom"]),
                field("createdAt"),
                field("updatedAt"),
                field("nextRunAt"),
                field("lastRunAt"),
                field("lastRunStatus"),
                field("lastRunError"),
                task["runCount"].as_i64(),
                field("gateScript"),
                save.token,
                save.secret,
                !save.require_existing,
                save.unbound_thread,
                save.send_mode,
                kept.is_some(),
                kept,
                save.secret_changed,
            ],
            |row| row.get(0),
        )
        .optional()?;
    Ok(written.is_some())
}

/// Removes a task and everything stored for it. The writer leaves foreign keys
/// off, so what Node's cascade removes is removed here.
pub(crate) fn delete(conn: &Connection, id: &str) -> rusqlite::Result<()> {
    let tx = begin(conn)?;
    for table in [
        "scheduled_task_webhook_deliveries",
        "scheduled_task_webhook_pending",
        "scheduled_task_webhook_replay_keys",
        "scheduled_tasks",
    ] {
        tx.execute(&format!("DELETE FROM {table} WHERE task_id = ?1"), [id])?;
    }
    tx.commit()
}

/// Whether a command was stored and accepted, and the thread it went to.
pub(crate) fn accepted_thread(
    conn: &Connection,
    command_id: &str,
) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT aggregate_id FROM orchestration_command_receipts
         WHERE command_id = ?1 AND status = 'accepted'",
        [command_id],
        |row| row.get(0),
    )
    .optional()
}

/// A thread record's `payload_json`.
pub(crate) fn record(
    conn: &Connection,
    table: &str,
    id_column: &str,
    id: &str,
) -> rusqlite::Result<Option<Value>> {
    let sql = format!("SELECT payload_json FROM {table} WHERE {id_column} = ?1");
    let found: Option<String> = conn.query_row(&sql, [id], |row| row.get(0)).optional()?;
    Ok(found.and_then(|text| json_of(&text)))
}

/// A thread's records of one kind.
pub(crate) fn records(
    conn: &Connection,
    table: &str,
    thread_id: &str,
) -> rusqlite::Result<Vec<Value>> {
    let sql = format!("SELECT payload_json FROM {table} WHERE thread_id = ?1");
    let mut statement = conn.prepare(&sql)?;
    let rows = statement.query_map([thread_id], |row| row.get::<_, String>(0))?;
    Ok(rows
        .collect::<rusqlite::Result<Vec<_>>>()?
        .iter()
        .filter_map(|text| json_of(text))
        .collect())
}

pub(crate) fn thread(conn: &Connection, id: &str) -> rusqlite::Result<Option<Value>> {
    record(conn, "orchestration_v2_projection_threads", "thread_id", id)
}
