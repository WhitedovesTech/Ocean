use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::Path,
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde_json::{Map, Value, json};

use crate::{server_config::ProviderHint, shell_trim, time};

pub const THREAD_HISTORY_MAX_USER_TURNS: usize = 10;
pub const THREAD_HISTORY_MAX_ITEMS: usize = 75;
pub const THREAD_HISTORY_MAX_TURN_ITEMS: usize = 500;
pub const THREAD_HISTORY_MAX_RAW_TURNS: usize = 150;
pub const THREAD_HISTORY_MAX_ENCODED_BYTES: usize = 1_048_576;
pub const THREAD_HISTORY_TURN_SNAPSHOT_ROW_LIMIT: usize = THREAD_HISTORY_MAX_TURN_ITEMS + 2;

pub struct EventRow {
    pub sequence: i64,
    pub id: String,
    pub aggregate_kind: String,
    pub stream_id: String,
    pub event_type: String,
    pub occurred_at: String,
    pub command_id: Option<String>,
    pub causation_event_id: Option<String>,
    pub correlation_id: Option<String>,
    pub payload_json: String,
    pub metadata_json: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadLocation {
    Active,
    Archived,
    Any,
}

pub struct BoundedThreadSnapshot {
    pub snapshot_sequence: i64,
    pub projection: Value,
    pub has_more_history: bool,
    pub history_cursor: Option<String>,
    pub latest_local_turn_ordinal: Option<i64>,
}

pub fn encode_thread_history_cursor(
    snapshot_sequence: i64,
    source_thread_id: &str,
    source_item_id: &str,
    position: usize,
    ordinal: Option<i64>,
) -> String {
    let mut payload = Map::new();
    payload.insert("v".to_string(), json!(1));
    payload.insert("seq".to_string(), json!(snapshot_sequence));
    payload.insert("st".to_string(), json!(source_thread_id));
    payload.insert("si".to_string(), json!(source_item_id));
    payload.insert("p".to_string(), json!(position));
    if let Some(ord) = ordinal {
        payload.insert("o".to_string(), json!(ord));
    }
    let encoded = serde_json::to_vec(&Value::Object(payload)).unwrap_or_default();
    URL_SAFE_NO_PAD.encode(encoded)
}

pub fn decode_thread_history_cursor(raw: &str) -> Option<Value> {
    if let Ok(decoded) = URL_SAFE_NO_PAD.decode(raw.as_bytes())
        && let Ok(val) = serde_json::from_slice::<Value>(&decoded)
    {
        return Some(val);
    }
    serde_json::from_str::<Value>(raw).ok()
}

struct ReadTx<'a>(&'a Connection);

impl Drop for ReadTx<'_> {
    fn drop(&mut self) {
        let _ = self.0.execute_batch("ROLLBACK");
    }
}

/// The last migration `schema.sql` holds: Node's head when this was built.
pub const SCHEMA_HEAD: i64 = 178;

pub struct Store {
    connection: Connection,
}

impl Store {
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let _ = connection.busy_timeout(std::time::Duration::from_millis(250));
        Ok(Self { connection })
    }

    fn begin_read_tx(&self) -> rusqlite::Result<ReadTx<'_>> {
        self.connection.execute_batch("BEGIN DEFERRED")?;
        Ok(ReadTx(&self.connection))
    }

    pub fn read_database_migration(&self) -> rusqlite::Result<Option<i64>> {
        self.connection.query_row(
            "SELECT MAX(migration_id) FROM effect_sql_migrations",
            [],
            |row| row.get(0),
        )
    }

    pub fn read_latest_sequence(&self) -> rusqlite::Result<i64> {
        self.connection.query_row(
            "SELECT COALESCE(MAX(sequence), 0) FROM orchestration_events",
            [],
            |row| row.get(0),
        )
    }

    pub fn read_thread_latest_sequence(&self, thread_id: &str) -> rusqlite::Result<i64> {
        self.connection.query_row(
            "SELECT COALESCE(MAX(sequence), 0)
             FROM orchestration_events
             WHERE application_event_version = 2
               AND aggregate_kind = 'thread'
               AND stream_id = ?1",
            params![thread_id],
            |row| row.get(0),
        )
    }

    pub fn read_projection_schema_version(&self) -> rusqlite::Result<i64> {
        let result: rusqlite::Result<i64> = self.connection.query_row(
            "SELECT schema_version FROM orchestration_v2_projection_metadata
             WHERE projection_name = 'thread-projections'",
            [],
            |row| row.get(0),
        );
        match result {
            Ok(version) => Ok(version),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(2),
            Err(err) => Err(err),
        }
    }

    pub fn read_provider_hints(&self) -> rusqlite::Result<Vec<ProviderHint>> {
        let mut stmt = self.connection.prepare(
            "SELECT t.provider_instance_id,
                    COALESCE(
                      (SELECT ps.driver FROM orchestration_v2_projection_provider_sessions ps
                       WHERE ps.provider_instance_id = t.provider_instance_id AND ps.driver IS NOT NULL
                       LIMIT 1),
                      t.default_provider
                    ),
                    json_extract(t.payload_json, '$.modelSelection.model')
             FROM orchestration_v2_projection_threads t
             WHERE t.deleted_at IS NULL",
        )?;
        let mut grouped: BTreeMap<String, (String, Vec<String>)> = BTreeMap::new();
        let rows = stmt.query_map([], |row| {
            let instance_id: Option<String> = row.get(0)?;
            let driver: String = row.get(1)?;
            let model: Option<String> = row.get(2)?;
            Ok((instance_id, driver, model))
        })?;
        for row in rows {
            let (instance_id, driver, model) = row?;
            let id = instance_id.unwrap_or_else(|| driver.clone());
            let entry = grouped.entry(id).or_insert((driver, Vec::new()));
            if let Some(m) = model
                && !entry.1.contains(&m)
            {
                entry.1.push(m);
            }
        }
        Ok(grouped
            .into_iter()
            .map(|(instance_id, (driver, models))| ProviderHint {
                instance_id,
                driver,
                models,
            })
            .collect())
    }

    pub fn read_projects(&self) -> rusqlite::Result<Vec<Value>> {
        let mut stmt = self.connection.prepare(
            "SELECT project_id, title, workspace_root, scripts_json, created_at, updated_at,
                    default_model_selection_json, default_thread_env_mode, favicon_path,
                    auto_pull, project_icon_json, pinned_at, archived_at, has_custom_title,
                    tracked_folders_json
             FROM projection_projects
             WHERE deleted_at IS NULL
             ORDER BY created_at ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            let id: String = row.get(0)?;
            let title: String = row.get(1)?;
            let workspace_root: String = row.get(2)?;
            let scripts_json: String = row.get(3)?;
            let created_at: String = row.get(4)?;
            let updated_at: String = row.get(5)?;
            let default_model_json: Option<String> = row.get(6)?;
            let default_env_mode: Option<String> = row.get(7)?;
            let favicon_path: Option<String> = row.get(8)?;
            let auto_pull: i64 = row.get(9)?;
            let project_icon_json: Option<String> = row.get(10)?;
            let pinned_at: Option<String> = row.get(11)?;
            let archived_at: Option<String> = row.get(12)?;
            let has_custom_title: i64 = row.get(13)?;
            let tracked_folders_json: String = row.get(14)?;

            let scripts: Value = serde_json::from_str(&scripts_json).unwrap_or_else(|_| json!([]));
            let tracked_folders: Value =
                serde_json::from_str(&tracked_folders_json).unwrap_or_else(|_| json!([]));
            let default_model = default_model_json
                .as_deref()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .unwrap_or(Value::Null);
            let project_icon = project_icon_json
                .as_deref()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .unwrap_or(Value::Null);

            Ok(json!({
                "id": id,
                "title": title,
                "hasCustomTitle": has_custom_title != 0,
                "workspaceRoot": workspace_root,
                "repositoryIdentity": crate::repo_identity::wire(&workspace_root),
                "defaultModelSelection": default_model,
                "defaultThreadEnvMode": default_env_mode,
                "autoPull": auto_pull != 0,
                "faviconPath": favicon_path,
                "projectIcon": project_icon,
                "scripts": scripts,
                "trackedFolders": tracked_folders,
                "pinnedAt": pinned_at,
                "archivedAt": archived_at,
                "createdAt": created_at,
                "updatedAt": updated_at
            }))
        })?;
        rows.collect()
    }

    fn has_table(&self, name: &str) -> bool {
        self.connection
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
                params![name],
                |_| Ok(true),
            )
            .unwrap_or(false)
    }

    fn has_column(&self, table: &str, column: &str) -> bool {
        let sql = format!("PRAGMA table_info(\"{table}\")");
        let Ok(mut stmt) = self.connection.prepare(&sql) else {
            return false;
        };
        let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(1)) else {
            return false;
        };
        for col in rows.flatten() {
            if col == column {
                return true;
            }
        }
        false
    }

    fn read_shell_item_counts_fast(
        &self,
        thread_id: &str,
        thread: &Value,
    ) -> rusqlite::Result<(i64, i64)> {
        let has_run_counts = self.has_table("orchestration_v2_projection_turn_item_counts");
        if !has_run_counts {
            return self.read_shell_item_counts(thread_id);
        }
        let local = self.count_visible_local_items_fast(thread_id)?;
        let Some((source_id, source_run_id)) = inherited_run_fork(thread) else {
            return Ok((local, local));
        };
        let mut visited = HashSet::new();
        visited.insert(thread_id.to_string());
        let inherited = self.count_inherited_items_fast(source_id, source_run_id, &mut visited)?;
        // +1 for the synthetic fork marker item.
        Ok((local, local + inherited + 1))
    }

    fn count_visible_local_items_fast(&self, thread_id: &str) -> rusqlite::Result<i64> {
        let total: i64 = self
            .connection
            .query_row(
                "SELECT COALESCE(item_count, 0) FROM orchestration_v2_projection_thread_item_counts WHERE thread_id = ?1",
                params![thread_id],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let hidden: i64 = self
            .connection
            .query_row(
                "SELECT COALESCE(SUM(
                    CASE
                      WHEN r.status = 'rolled_back' THEN counts.item_count
                      ELSE (
                        SELECT COUNT(*) FROM orchestration_v2_projection_turn_items held
                        WHERE held.thread_id = r.thread_id
                          AND held.run_id = r.run_id
                          AND json_valid(held.payload_json)
                          AND json_extract(held.payload_json, '$.type') = 'user_message'
                          AND json_extract(held.payload_json, '$.inputIntent') = 'queued_turn'
                          AND NOT EXISTS (
                            SELECT 1 FROM orchestration_v2_projection_runs started
                            WHERE started.run_id = held.run_id
                              AND started.status <> 'queued'
                              AND json_extract(started.payload_json, '$.startedAt') IS NOT NULL
                          )
                      )
                    END
                 ), 0)
                 FROM orchestration_v2_projection_runs r
                 JOIN orchestration_v2_projection_turn_item_counts counts
                   ON counts.thread_id = r.thread_id AND counts.run_key = r.run_id
                 WHERE r.thread_id = ?1 AND r.status IN ('rolled_back', 'queued', 'cancelled')",
                params![thread_id],
                |r| r.get(0),
            )
            .unwrap_or(0);
        Ok((total - hidden).max(0))
    }

    fn count_inherited_items_fast(
        &self,
        source_id: &str,
        source_run_id: &str,
        visited: &mut HashSet<String>,
    ) -> rusqlite::Result<i64> {
        if !visited.insert(source_id.to_string()) {
            return Ok(0);
        }
        let source_row: Option<String> = match self.connection.query_row(
            "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id = ?1 AND deleted_at IS NULL",
            params![source_id],
            |r| r.get(0),
        ) {
            Ok(v) => Some(v),
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(e) => return Err(e),
        };
        let Some(raw) = source_row else {
            return Ok(0);
        };
        let Ok(source_thread) = serde_json::from_str::<Value>(&raw) else {
            return Ok(0);
        };
        let cut_ordinal: Option<i64> = self
            .connection
            .query_row(
                "SELECT ordinal FROM orchestration_v2_projection_runs WHERE thread_id = ?1 AND run_id = ?2",
                params![source_id, source_run_id],
                |r| r.get(0),
            )
            .ok();
        let own_inherited: i64 = match cut_ordinal {
            Some(ord) => self
                .connection
                .query_row(
                    "SELECT COALESCE(SUM(counts.item_count), 0)
                     FROM orchestration_v2_projection_runs r
                     JOIN orchestration_v2_projection_turn_item_counts counts
                       ON counts.thread_id = r.thread_id AND counts.run_key = r.run_id
                     WHERE r.thread_id = ?1 AND r.ordinal <= ?2
                       AND (r.status <> 'rolled_back' OR EXISTS (
                         SELECT 1 FROM orchestration_v2_projection_run_attempts a
                         WHERE a.thread_id = r.thread_id
                           AND json_extract(a.payload_json, '$.runId') = r.run_id
                           AND json_extract(a.payload_json, '$.status') = 'cancelled'
                       ))",
                    params![source_id, ord],
                    |r| r.get(0),
                )
                .unwrap_or(0),
            None => 0,
        };
        let ancestor = match inherited_run_fork(&source_thread) {
            Some((anc_id, anc_run)) => {
                self.count_inherited_items_fast(anc_id, anc_run, visited)? + 1
            }
            None => 0,
        };
        Ok(own_inherited + ancestor)
    }

    fn read_shell_extra(
        &self,
        thread_id: &str,
        thread: &Value,
        latest_run: Option<&Value>,
        has_indexed_turn_items: bool,
        has_indexed_plans: bool,
    ) -> ShellExtra {
        let mut extra = ShellExtra::default();
        let latest_run_id = latest_run.and_then(|r| r.get("id")).and_then(Value::as_str);
        if let Some(run_id) = latest_run_id {
            let stop_sql = if has_indexed_turn_items {
                "SELECT 1 FROM orchestration_v2_projection_turn_items
                 WHERE thread_id = ?1 AND run_id = ?2
                   AND type = 'run_interrupt_request' AND status <> 'cancelled'
                 LIMIT 1"
            } else {
                "SELECT 1 FROM orchestration_v2_projection_turn_items
                 WHERE thread_id = ?1
                   AND json_extract(payload_json, '$.runId') = ?2
                   AND json_extract(payload_json, '$.type') = 'run_interrupt_request'
                   AND json_extract(payload_json, '$.status') <> 'cancelled'
                 LIMIT 1"
            };
            extra.latest_run_stop_requested = self
                .connection
                .query_row(stop_sql, params![thread_id, run_id], |_| Ok(true))
                .unwrap_or(false);
        }
        // Node's `activeRunId`: the newest run that can be interrupted, even
        // with queued ones behind it.
        extra.active_run_id = self
            .connection
            .query_row(
                "SELECT run_id FROM orchestration_v2_projection_runs
                 WHERE thread_id = ?1 AND status IN ('preparing', 'starting', 'running')
                 ORDER BY ordinal DESC LIMIT 1",
                params![thread_id],
                |row| row.get(0),
            )
            .ok();
        extra.handoff_blocked = self
            .connection
            .query_row(
                "SELECT 1 FROM orchestration_v2_projection_runs
                 WHERE thread_id = ?1 AND status IN ('preparing', 'queued', 'starting', 'running', 'waiting')
                 LIMIT 1",
                params![thread_id],
                |_| Ok(true),
            )
            .unwrap_or(false);
        extra.latest_run_background_wake = latest_run.is_some_and(|run| {
            run.get("backgroundWake")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || run.get("trigger").and_then(Value::as_str) == Some("background_wake")
        });
        extra.latest_run_quiet = latest_run
            .and_then(|run| run.get("quiet"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if let Some(run) = latest_run
            && run.get("status").and_then(Value::as_str) == Some("failed")
            && let Some(run_id) = run.get("id").and_then(Value::as_str)
            && let Ok(raw_err) = self.connection.query_row(
                "SELECT payload_json FROM orchestration_v2_projection_turn_items
                     WHERE thread_id = ?1
                       AND json_extract(payload_json, '$.runId') = ?2
                       AND json_extract(payload_json, '$.type') = 'error'
                       AND json_extract(payload_json, '$.status') = 'failed'
                     ORDER BY ordinal DESC LIMIT 1",
                params![thread_id, run_id],
                |r| r.get::<_, String>(0),
            )
            && let Ok(item) = serde_json::from_str::<Value>(&raw_err)
        {
            let failure = item.get("failure").unwrap_or(&Value::Null);
            extra.last_error = failure
                .get("message")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            extra.last_error_class = failure
                .get("errorClass")
                .or_else(|| failure.get("class"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            extra.last_error_code = failure
                .get("code")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            extra.usage_limit_reset_at = failure
                .get("resetAt")
                .or_else(|| failure.get("usageLimitResetAt"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
        }
        if extra.last_error.is_none()
            && let Ok(raw_err) = self.connection.query_row(
                "SELECT json_extract(ps.payload_json, '$.lastError')
                 FROM orchestration_v2_projection_provider_session_bindings b
                 JOIN orchestration_v2_projection_provider_sessions ps
                   ON ps.provider_session_id = b.provider_session_id
                 WHERE b.thread_id = ?1
                   AND json_extract(ps.payload_json, '$.lastError') IS NOT NULL
                 LIMIT 1",
                params![thread_id],
                |r| r.get::<_, Option<String>>(0),
            )
            && let Some(msg) = raw_err
        {
            extra.last_error = Some(msg);
        }

        // Active / activity run.
        if let Ok(raw_act) = self.connection.query_row(
            "SELECT status, COALESCE(json_extract(payload_json, '$.workStartedAt'), json_extract(payload_json, '$.startedAt'), requested_at)
             FROM orchestration_v2_projection_runs
             WHERE thread_id = ?1 AND status IN ('preparing', 'starting', 'running', 'waiting')
             ORDER BY ordinal DESC LIMIT 1",
            params![thread_id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
        ) {
            extra.activity_run_status = Some(raw_act.0);
            extra.activity_run_started_at = raw_act.1;
        }

        // Pending runtime request.
        if let Ok(raw_req) = self.connection.query_row(
            "SELECT payload_json FROM orchestration_v2_projection_runtime_requests
             WHERE thread_id = ?1 AND json_extract(payload_json, '$.status') = 'pending'
             ORDER BY (json_extract(payload_json, '$.kind') = 'user_input') ASC, runtime_request_id DESC
             LIMIT 1",
            params![thread_id],
            |r| r.get::<_, String>(0),
        ) && let Ok(req) = serde_json::from_str::<Value>(&raw_req)
        {
            extra.pending_runtime_request = Some(json!({
                "id": req.get("id").cloned().unwrap_or(Value::Null),
                "kind": req.get("kind").cloned().unwrap_or(Value::Null),
                "createdAt": req.get("createdAt").cloned().unwrap_or(Value::Null),
            }));
        }

        // Actionable proposed plan.
        extra.has_actionable_proposed_plan = if has_indexed_plans {
            self.connection
                .query_row(
                    "SELECT 1 FROM orchestration_v2_projection_plans
                     WHERE thread_id = ?1 AND kind = 'proposed_plan' AND status = 'active' LIMIT 1",
                    params![thread_id],
                    |_| Ok(true),
                )
                .unwrap_or(false)
        } else {
            self.connection
                .query_row(
                    "SELECT 1 FROM orchestration_v2_projection_plans
                     WHERE thread_id = ?1
                       AND json_extract(payload_json, '$.kind') = 'proposed_plan'
                       AND json_extract(payload_json, '$.status') = 'active' LIMIT 1",
                    params![thread_id],
                    |_| Ok(true),
                )
                .unwrap_or(false)
        };

        // Pending background tasks, goal, and running subagents from provider_threads.
        let active_pt = thread.get("activeProviderThreadId").and_then(Value::as_str);
        if let Ok(mut stmt) = self.connection.prepare(
            "SELECT provider_thread_id, payload_json FROM orchestration_v2_projection_provider_threads WHERE thread_id = ?1",
        ) && let Ok(rows) = stmt.query_map(params![thread_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        }) {
            for row in rows.flatten() {
                let Ok(pt) = serde_json::from_str::<Value>(&row.1) else {
                    continue;
                };
                if let Some(Value::Array(tasks)) = pt.get("pendingBackgroundTasks") {
                    for task in tasks {
                        extra.pending_background_tasks.push(task.clone());
                    }
                }
                if active_pt == Some(row.0.as_str())
                    && let Some(goal) = pt.get("goal")
                    && !goal.is_null()
                {
                    extra.goal = Some(goal.clone());
                }
            }
        }
        extra
    }

    pub fn read_thread_workspace_root(&self, thread_id: &str) -> rusqlite::Result<Option<String>> {
        let result = self.connection.query_row(
            "SELECT COALESCE(NULLIF(json_extract(t.payload_json, '$.worktreePath'), ''), p.workspace_root)
             FROM orchestration_v2_projection_threads t
             JOIN projection_projects p ON p.project_id = t.project_id
             WHERE t.thread_id = ?1 AND t.deleted_at IS NULL",
            params![thread_id],
            |r| r.get(0),
        );
        match result {
            Ok(root) => Ok(root),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(err) => Err(err),
        }
    }

    pub fn read_project_workspace_root(
        &self,
        project_id: &str,
    ) -> rusqlite::Result<Option<String>> {
        let result = self.connection.query_row(
            "SELECT workspace_root FROM projection_projects WHERE project_id = ?1 AND deleted_at IS NULL",
            params![project_id],
            |r| r.get(0),
        );
        match result {
            Ok(root) => Ok(Some(root)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(err) => Err(err),
        }
    }

    pub fn read_turn_item(
        &self,
        thread_id: &str,
        item_id: &str,
    ) -> rusqlite::Result<Option<Value>> {
        let result = self.connection.query_row(
            "SELECT payload_json FROM orchestration_v2_projection_turn_items
             WHERE thread_id = ?1 AND turn_item_id = ?2",
            params![thread_id, item_id],
            |r| r.get::<_, String>(0),
        );
        match result {
            Ok(raw) => Ok(serde_json::from_str(&raw).ok()),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(err) => Err(err),
        }
    }

    pub fn read_older_settled_threads(
        &self,
        before_settled_at: &str,
        before_thread_id: Option<&str>,
        project_ids: Option<&[String]>,
        limit: u32,
    ) -> rusqlite::Result<Value> {
        let _tx = self.begin_read_tx()?;
        let snapshot_sequence = self.read_latest_sequence()?;
        let mut stmt = self.connection.prepare(
            "SELECT thread_id, project_id, json_extract(payload_json, '$.settledAt') AS settled_at
             FROM orchestration_v2_projection_threads
             WHERE deleted_at IS NULL
               AND archived_at IS NULL
               AND json_extract(payload_json, '$.lineage.relationshipToParent') IS NOT 'subagent'
               AND json_extract(payload_json, '$.lineage.sideChat') IS NOT 1
               AND json_extract(payload_json, '$.lineage.workflowStep') IS NOT 1
               AND json_extract(payload_json, '$.settledOverride') = 'settled'
               AND (json_extract(payload_json, '$.delegatedFrom.environmentId') IS NULL
                    OR json_extract(payload_json, '$.delegatedFrom.threadId') IS NULL)
             ORDER BY settled_at DESC, thread_id ASC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);

        let mut matched_ids = Vec::new();
        let mut counts_map: BTreeMap<String, i64> = BTreeMap::new();
        for (tid, pid, settled_opt) in rows {
            let Some(settled) = settled_opt else {
                continue;
            };
            if let Some(allowed) = project_ids
                && !allowed.iter().any(|p| p == &pid)
            {
                continue;
            }
            let below = match before_thread_id {
                Some(bid) => {
                    settled.as_str() < before_settled_at
                        || (settled.as_str() == before_settled_at && tid.as_str() > bid)
                }
                None => settled.as_str() < before_settled_at,
            };
            if !below {
                continue;
            }
            if limit == 0 {
                *counts_map.entry(pid).or_insert(0) += 1;
            } else if matched_ids.len() < limit as usize {
                matched_ids.push(tid);
            }
        }
        let threads = if limit == 0 || matched_ids.is_empty() {
            Vec::new()
        } else {
            self.read_thread_shells(Some(&matched_ids), false)?
        };
        let counts: Vec<Value> = counts_map
            .into_iter()
            .map(|(project_id, count)| json!({ "projectId": project_id, "count": count }))
            .collect();
        Ok(json!({
            "snapshotSequence": snapshot_sequence,
            "threads": threads,
            "counts": counts
        }))
    }

    pub fn search_threads(&self, query: &str, limit: u32) -> rusqlite::Result<Value> {
        self.search_threads_with_options(&crate::thread_search::SearchParams {
            query,
            limit,
            project_ids: None,
            titles_only: false,
            older_settled_before: None,
        })
    }

    pub fn search_threads_with_options(
        &self,
        params: &crate::thread_search::SearchParams<'_>,
    ) -> rusqlite::Result<Value> {
        let _tx = self.begin_read_tx()?;
        let snapshot_sequence = self.read_latest_sequence()?;
        let (matches, older_ids) = crate::thread_search::search_messages(&self.connection, params)?;
        let threads = if older_ids.is_empty() {
            Vec::new()
        } else {
            self.read_thread_shells(Some(&older_ids), false)?
        };
        Ok(json!({
            "matches": matches,
            "snapshotSequence": snapshot_sequence,
            "threads": threads
        }))
    }

    pub fn search_thread(
        &self,
        thread_id: &str,
        query: &str,
        index: Option<usize>,
    ) -> rusqlite::Result<Value> {
        let _tx = self.begin_read_tx()?;
        let snapshot_sequence = self.read_latest_sequence()?;
        let trimmed = query.trim();
        let needle: String = if trimmed.chars().count() <= crate::thread_search::MAX_QUERY_CHARS {
            trimmed.to_lowercase()
        } else {
            trimmed
                .chars()
                .take(crate::thread_search::MAX_QUERY_CHARS)
                .collect::<String>()
                .to_lowercase()
        };
        let target = index.unwrap_or(0);
        let mut total = 0usize;
        let mut at_target: Option<(String, Option<String>, usize)> = None;
        let mut last: Option<(String, Option<String>, usize)> = None;
        if !needle.is_empty() {
            let mut stmt = self.connection.prepare(
                "SELECT turn_item_id, json_extract(payload_json, '$.runId'),
                        COALESCE(json_extract(payload_json, '$.text'), '')
                 FROM orchestration_v2_projection_turn_items
                 WHERE thread_id = ?1
                 ORDER BY ordinal ASC",
            )?;
            let rows = stmt
                .query_map(params![thread_id], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for (item_id, run_id, text) in rows {
                let hay = text.to_lowercase();
                let mut offset = 0usize;
                let mut occ = 0usize;
                while let Some(pos) = hay[offset..].find(&needle) {
                    if total == target {
                        at_target = Some((item_id.clone(), run_id.clone(), occ));
                    }
                    last = Some((item_id.clone(), run_id.clone(), occ));
                    total += 1;
                    occ += 1;
                    offset += pos + needle.len().max(1);
                }
            }
        }
        let active_index = if total == 0 { 0 } else { target.min(total - 1) };
        let active_match = at_target.or(last).map(|(entry_id, run_id, occ)| {
            json!({
                "entryId": entry_id,
                "runId": run_id,
                "occurrence": occ
            })
        });
        Ok(json!({
            "complete": true,
            "snapshotSequence": snapshot_sequence,
            "totalMatches": total,
            "activeIndex": active_index,
            "match": active_match
        }))
    }

    /// Bounded initial snapshot for large threads (e.g. 20k items) when `acceptBoundedSnapshot` is set.
    /// Reads only the newest `max_items` rows from SQLite when the thread has no fork ancestry.
    pub fn read_thread_snapshot_bounded(
        &self,
        thread_id: &str,
        max_items: usize,
        max_bytes: usize,
    ) -> rusqlite::Result<Option<BoundedThreadSnapshot>> {
        self.read_thread_snapshot_bounded_opts(thread_id, max_items, max_bytes, false)
    }

    pub fn read_thread_snapshot_bounded_opts(
        &self,
        thread_id: &str,
        max_items: usize,
        max_bytes: usize,
        prune_off_window_messages: bool,
    ) -> rusqlite::Result<Option<BoundedThreadSnapshot>> {
        let _tx = self.begin_read_tx()?;
        let snapshot_sequence = self.read_latest_sequence()?;
        let cursor_sequence = self.read_thread_latest_sequence(thread_id)?;
        let max_turn_items = max_items.max(1);
        let max_plain_items = THREAD_HISTORY_MAX_ITEMS.min(max_turn_items);
        let tail_limit = max_turn_items + 2;
        let mut visited = HashSet::new();
        let Some((mut projection, has_earlier_outside_tail, latest_local_turn_ordinal)) = self
            .read_thread_snapshot_tail(
                thread_id,
                tail_limit,
                THREAD_HISTORY_MAX_USER_TURNS,
                &mut visited,
            )?
        else {
            return Ok(None);
        };

        let all_visible = projection
            .get("visibleTurnItems")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let all_turn_items = projection
            .get("turnItems")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let all_messages = projection
            .get("messages")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let runs = projection
            .get("runs")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let runtime_requests = projection
            .get("runtimeRequests")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let plans = projection
            .get("plans")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let context_handoffs = projection
            .get("contextHandoffs")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        // Mirror buildBoundedThreadProjection in apps/server/src/orchestration-v2/threadHistoryPaging.ts.
        let run_ordinals: HashMap<String, i64> = runs
            .iter()
            .filter_map(|r| {
                Some((
                    r.get("id").and_then(Value::as_str)?.to_owned(),
                    r.get("ordinal").and_then(Value::as_i64)?,
                ))
            })
            .collect();
        let mut latest_todo_id: Option<String> = None;
        let mut latest_todo_ord: i64 = -1;
        for plan in &plans {
            let status = plan.get("status").and_then(Value::as_str).unwrap_or("");
            let kind = plan.get("kind").and_then(Value::as_str).unwrap_or("");
            if kind == "todo_list"
                && status != "superseded"
                && let Some(run_id) = plan.get("runId").and_then(Value::as_str)
                && let Some(&ord) = run_ordinals.get(run_id)
                && ord >= latest_todo_ord
            {
                latest_todo_ord = ord;
                latest_todo_id = plan
                    .get("id")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
            }
        }
        let pending_request_ids: HashSet<String> = runtime_requests
            .iter()
            .filter(|req| req.get("status").and_then(Value::as_str) == Some("pending"))
            .filter_map(|req| req.get("id").and_then(Value::as_str).map(ToOwned::to_owned))
            .collect();
        let mut dependency_items: Vec<Value> = Vec::new();
        let mut dependency_reserve: usize = 0;
        for item in &all_turn_items {
            if is_retained_dependency(item, &pending_request_ids) {
                dependency_reserve += json_encoded_len(item);
                dependency_items.push(item.clone());
            }
        }
        // Also retain interrupt requests / pending requests from outside the tail window.
        let retained_from_db = self
            .read_retained_dependencies(thread_id, &pending_request_ids)
            .unwrap_or_default();
        let mut seen_dep_ids: HashSet<String> = dependency_items
            .iter()
            .filter_map(|i| i.get("id").and_then(Value::as_str).map(ToOwned::to_owned))
            .collect();
        for item in retained_from_db {
            if let Some(id) = item.get("id").and_then(Value::as_str)
                && seen_dep_ids.insert(id.to_owned())
            {
                dependency_reserve += json_encoded_len(&item);
                dependency_items.push(item);
            }
        }

        let control_plans: Vec<Value> = plans
            .iter()
            .filter(|p| {
                p.get("status").and_then(Value::as_str) == Some("active")
                    || (latest_todo_id.is_some()
                        && p.get("id").and_then(Value::as_str) == latest_todo_id.as_deref())
            })
            .cloned()
            .collect();
        let control_handoffs: Vec<Value> = context_handoffs
            .iter()
            .filter(|h| {
                matches!(
                    h.get("status").and_then(Value::as_str),
                    Some("pending" | "ready")
                )
            })
            .cloned()
            .collect();

        if let Some(obj) = projection.as_object_mut() {
            obj.insert("plans".to_string(), Value::Array(control_plans));
            obj.insert(
                "contextHandoffs".to_string(),
                Value::Array(control_handoffs),
            );
            obj.insert("messages".to_string(), json!([]));
            obj.insert("turnItems".to_string(), json!([]));
            obj.insert("visibleTurnItems".to_string(), json!([]));
        }
        let control_bytes = json_encoded_len(&projection);
        let window_budget = (max_bytes / 2).saturating_sub(dependency_reserve).max(
            max_bytes
                .saturating_sub(dependency_reserve)
                .saturating_sub(control_bytes)
                .saturating_sub(1_024),
        );

        let (selected_visible, has_more_in_tail) = select_recent_timeline_window(
            &all_visible,
            thread_id,
            max_plain_items,
            max_turn_items,
            THREAD_HISTORY_MAX_USER_TURNS,
            THREAD_HISTORY_MAX_RAW_TURNS,
            window_budget,
        );
        let has_more_history = has_more_in_tail || has_earlier_outside_tail;
        let history_cursor = if has_more_history {
            selected_visible.first().map(|first| {
                let st = first
                    .get("sourceThreadId")
                    .and_then(Value::as_str)
                    .unwrap_or(thread_id);
                let si = first
                    .get("sourceItemId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let vis = first
                    .get("visibility")
                    .and_then(Value::as_str)
                    .unwrap_or("local");
                let pos = first.get("position").and_then(Value::as_u64).unwrap_or(0) as usize;
                let ord = if vis == "local" {
                    first.pointer("/item/ordinal").and_then(Value::as_i64)
                } else {
                    None
                };
                encode_thread_history_cursor(cursor_sequence, st, si, pos, ord)
            })
        } else {
            None
        };
        let visible_turn_items = renumber_visible_turn_items(selected_visible);

        let mut turn_items_by_id: HashMap<String, Value> = HashMap::new();
        let mut turn_item_order: Vec<String> = Vec::new();
        for row in &visible_turn_items {
            if is_local_projected_row(thread_id, row)
                && let Some(item) = row.get("item")
                && let Some(id) = item.get("id").and_then(Value::as_str)
                && !turn_items_by_id.contains_key(id)
            {
                turn_item_order.push(id.to_owned());
                turn_items_by_id.insert(id.to_owned(), item.clone());
            }
        }
        for item in dependency_items {
            if let Some(id) = item.get("id").and_then(Value::as_str)
                && !turn_items_by_id.contains_key(id)
            {
                turn_item_order.push(id.to_owned());
                turn_items_by_id.insert(id.to_owned(), item);
            }
        }
        let turn_items: Vec<Value> = turn_item_order
            .into_iter()
            .filter_map(|id| turn_items_by_id.remove(&id))
            .collect();

        // Filter plans and handoffs: keep active / latest todo_list / visible refs (with emptied body).
        let visible_plan_ids: HashSet<String> = turn_items
            .iter()
            .filter(|i| {
                matches!(
                    i.get("type").and_then(Value::as_str),
                    Some("proposed_plan" | "todo_list")
                )
            })
            .filter_map(|i| {
                i.get("planId")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
            })
            .collect();
        let filtered_plans: Vec<Value> = plans
            .into_iter()
            .filter(|p| {
                let id = p.get("id").and_then(Value::as_str).unwrap_or("");
                let status = p.get("status").and_then(Value::as_str).unwrap_or("");
                status == "active"
                    || latest_todo_id.as_deref() == Some(id)
                    || visible_plan_ids.contains(id)
            })
            .map(|mut p| {
                let id = p.get("id").and_then(Value::as_str).unwrap_or("");
                let status = p.get("status").and_then(Value::as_str).unwrap_or("");
                if status != "active"
                    && latest_todo_id.as_deref() != Some(id)
                    && let Some(obj) = p.as_object_mut()
                {
                    if obj.get("kind").and_then(Value::as_str) == Some("proposed_plan") {
                        obj.insert("markdown".to_string(), json!(""));
                    } else {
                        obj.remove("explanation");
                    }
                    obj.insert("detailInTurnItem".to_string(), json!(true));
                }
                p
            })
            .collect();

        let visible_handoff_ids: HashSet<String> = turn_items
            .iter()
            .filter(|i| i.get("type").and_then(Value::as_str) == Some("handoff"))
            .filter_map(|i| {
                i.get("contextHandoffId")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
            })
            .collect();
        let filtered_handoffs: Vec<Value> = context_handoffs
            .into_iter()
            .filter(|h| {
                let id = h.get("id").and_then(Value::as_str).unwrap_or("");
                let status = h.get("status").and_then(Value::as_str).unwrap_or("");
                matches!(status, "pending" | "ready") || visible_handoff_ids.contains(id)
            })
            .map(|mut h| {
                let status = h.get("status").and_then(Value::as_str).unwrap_or("");
                if !matches!(status, "pending" | "ready")
                    && let Some(obj) = h.as_object_mut()
                {
                    obj.insert("summaryText".to_string(), json!(""));
                    obj.insert("detailInTurnItem".to_string(), json!(true));
                }
                h
            })
            .collect();

        // Filter messages: cohort turnItem messageIds (maxUserTurns + 2 window)
        // + active/queued run messages + delegatedCompletion + workflowScript,
        // matching Node's cohortMessageIds query in ProjectionStore.ts.
        let mut retained_msg_ids: HashSet<String> = all_turn_items
            .iter()
            .filter_map(|i| message_id_for_turn_item(i).map(ToOwned::to_owned))
            .collect();
        for item in &turn_items {
            if let Some(mid) = message_id_for_turn_item(item) {
                retained_msg_ids.insert(mid.to_owned());
            }
        }
        let mut active_run_ids: HashSet<String> = HashSet::new();
        for run in &runs {
            let status = run.get("status").and_then(Value::as_str).unwrap_or("");
            let id = run.get("id").and_then(Value::as_str).unwrap_or("");
            let active_or_queued = matches!(
                status,
                "preparing" | "starting" | "running" | "waiting" | "queued"
            );
            if active_or_queued {
                active_run_ids.insert(id.to_owned());
            }
            if (active_or_queued || prune_off_window_messages)
                && let Some(uid) = run.get("userMessageId").and_then(Value::as_str)
            {
                retained_msg_ids.insert(uid.to_owned());
            }
        }
        let mut messages: Vec<Value> = all_messages
            .into_iter()
            .filter(|m| {
                let id = m.get("id").and_then(Value::as_str).unwrap_or("");
                let run_id = m.get("runId").and_then(Value::as_str);
                retained_msg_ids.contains(id)
                    || run_id.is_some_and(|rid| active_run_ids.contains(rid))
                    || m.get("delegatedCompletion").is_some_and(|v| !v.is_null())
                    || m.get("workflowScript").and_then(Value::as_bool) == Some(true)
            })
            .collect();
        // If retained message ids live outside the initial tail message query (e.g. run.userMessageId), load them.
        let present_msg_ids: HashSet<String> = messages
            .iter()
            .filter_map(|m| m.get("id").and_then(Value::as_str).map(ToOwned::to_owned))
            .collect();
        let missing_msg_ids: Vec<String> = retained_msg_ids
            .iter()
            .filter(|id| !present_msg_ids.contains(*id))
            .cloned()
            .collect();
        if !missing_msg_ids.is_empty()
            && let Ok(extra_msgs) = self.read_messages_by_ids(thread_id, &missing_msg_ids)
        {
            messages.extend(extra_msgs);
        }
        let messages = sort_messages_by_turn_item_order(messages, &all_turn_items);

        if let Some(obj) = projection.as_object_mut() {
            obj.insert("plans".to_string(), Value::Array(filtered_plans));
            obj.insert(
                "contextHandoffs".to_string(),
                Value::Array(filtered_handoffs),
            );
            obj.insert("messages".to_string(), Value::Array(messages));
            obj.insert("turnItems".to_string(), Value::Array(turn_items));
            obj.insert(
                "visibleTurnItems".to_string(),
                Value::Array(visible_turn_items),
            );
        }

        Ok(Some(BoundedThreadSnapshot {
            snapshot_sequence,
            projection,
            has_more_history,
            history_cursor,
            latest_local_turn_ordinal,
        }))
    }

    fn read_retained_dependencies(
        &self,
        thread_id: &str,
        pending_request_ids: &HashSet<String>,
    ) -> rusqlite::Result<Vec<Value>> {
        let mut out = Vec::new();
        let has_type_col = self.has_column("orchestration_v2_projection_turn_items", "type");
        let sql = if has_type_col {
            "SELECT payload_json FROM orchestration_v2_projection_turn_items
             WHERE thread_id = ?1 AND type IN ('run_interrupt_request', 'user_input_request', 'approval_request')
             ORDER BY ordinal ASC"
        } else {
            "SELECT payload_json FROM orchestration_v2_projection_turn_items
             WHERE thread_id = ?1
               AND json_extract(payload_json, '$.type') IN ('run_interrupt_request', 'user_input_request', 'approval_request')
             ORDER BY ordinal ASC"
        };
        let mut stmt = self.connection.prepare(sql)?;
        let rows = stmt.query_map(params![thread_id], |r| r.get::<_, String>(0))?;
        for row in rows {
            if let Ok(item) = serde_json::from_str::<Value>(&row?)
                && is_retained_dependency(&item, pending_request_ids)
            {
                out.push(item);
            }
        }
        Ok(out)
    }

    fn read_messages_by_ids(
        &self,
        thread_id: &str,
        ids: &[String],
    ) -> rusqlite::Result<Vec<Value>> {
        let mut out = Vec::new();
        let mut stmt = self.connection.prepare(
            "SELECT payload_json FROM orchestration_v2_projection_messages
             WHERE thread_id = ?1 AND message_id = ?2 LIMIT 1",
        )?;
        for id in ids {
            if let Ok(raw) = stmt.query_row(params![thread_id, id], |r| r.get::<_, String>(0))
                && let Ok(parsed) = serde_json::from_str::<Value>(&raw)
            {
                out.push(parsed);
            }
        }
        Ok(out)
    }

    fn read_thread_snapshot_tail(
        &self,
        thread_id: &str,
        row_limit: usize,
        user_turn_budget: usize,
        visited: &mut HashSet<String>,
    ) -> rusqlite::Result<Option<(Value, bool, Option<i64>)>> {
        if !visited.insert(thread_id.to_string()) {
            return Ok(None);
        }
        let thread_row: Option<(String, Option<String>)> = match self.connection.query_row(
            "SELECT payload_json, fork_run_ids_json FROM orchestration_v2_projection_threads
             WHERE thread_id = ?1 AND deleted_at IS NULL",
            params![thread_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ) {
            Ok(row) => Some(row),
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(err) => return Err(err),
        };
        let Some((thread_raw, fork_run_ids_json)) = thread_row else {
            return Ok(None);
        };
        let Ok(thread) = serde_json::from_str::<Value>(&thread_raw) else {
            return Ok(None);
        };
        let latest_local_turn_ordinal: Option<i64> = self
            .connection
            .query_row(
                "SELECT MAX(ordinal) FROM orchestration_v2_projection_turn_items WHERE thread_id = ?1",
                params![thread_id],
                |r| r.get(0),
            )
            .ok()
            .flatten();

        let runs = self.read_payload_list(
            "SELECT payload_json FROM orchestration_v2_projection_runs
             WHERE thread_id = ?1 ORDER BY ordinal ASC",
            thread_id,
        )?;
        let attempts = self.read_payload_list(
            "SELECT payload_json FROM orchestration_v2_projection_run_attempts
             WHERE thread_id = ?1 ORDER BY attempt_ordinal ASC",
            thread_id,
        )?;
        let nodes = self.read_payload_list(
            "SELECT payload_json FROM orchestration_v2_projection_nodes
             WHERE thread_id = ?1 ORDER BY started_at ASC, node_id ASC",
            thread_id,
        )?;
        let subagents = self.read_payload_list(
            "SELECT payload_json FROM orchestration_v2_projection_subagents
             WHERE thread_id = ?1 ORDER BY started_at ASC, subagent_id ASC",
            thread_id,
        )?;
        let provider_sessions = self.read_provider_sessions(
            "SELECT ps.payload_json FROM orchestration_v2_projection_provider_sessions ps
             INNER JOIN orchestration_v2_projection_provider_session_bindings b
               ON b.provider_session_id = ps.provider_session_id
             WHERE b.thread_id = ?1",
            thread_id,
        )?;
        let provider_threads = self.read_payload_list(
            "SELECT payload_json FROM orchestration_v2_projection_provider_threads
             WHERE thread_id = ?1 ORDER BY first_run_ordinal ASC, updated_at ASC",
            thread_id,
        )?;
        let provider_turns = self.read_payload_list(
            "SELECT payload_json FROM orchestration_v2_projection_provider_turns
             WHERE thread_id = ?1 ORDER BY ordinal ASC",
            thread_id,
        )?;
        let runtime_requests = self.read_payload_list(
            "SELECT payload_json FROM orchestration_v2_projection_runtime_requests
             WHERE thread_id = ?1",
            thread_id,
        )?;
        let plans = self.read_payload_list(
            "SELECT payload_json FROM orchestration_v2_projection_plans
             WHERE thread_id = ?1",
            thread_id,
        )?;
        let checkpoint_scopes = self.read_payload_list(
            "SELECT payload_json FROM orchestration_v2_projection_checkpoint_scopes
             WHERE thread_id = ?1 ORDER BY ordinal_within_parent ASC, scope_id ASC",
            thread_id,
        )?;
        let checkpoints = self.read_payload_list(
            "SELECT payload_json FROM orchestration_v2_projection_checkpoints
             WHERE thread_id = ?1 ORDER BY ordinal_within_scope ASC",
            thread_id,
        )?;
        let context_handoffs = self.read_payload_list(
            "SELECT payload_json FROM orchestration_v2_projection_context_handoffs
             WHERE thread_id = ?1",
            thread_id,
        )?;
        let context_transfers = self.read_payload_list(
            "SELECT payload_json FROM orchestration_v2_projection_context_transfers
             WHERE target_thread_id = ?1 OR source_thread_id = ?1",
            thread_id,
        )?;

        let boundary_ordinal = if user_turn_budget > 0 {
            self.read_cohort_boundary_ordinal(thread_id, user_turn_budget)?
        } else {
            None
        };
        let fetch_limit = (row_limit.saturating_add(1)) as i64;
        let mut turn_items_desc = Vec::new();
        let mut has_earlier_local = false;
        if let Some(min_ord) = boundary_ordinal {
            let mut stmt = self.connection.prepare(
                "SELECT payload_json FROM orchestration_v2_projection_turn_items
                 WHERE thread_id = ?1 AND ordinal >= ?2
                 ORDER BY ordinal DESC, turn_item_id DESC LIMIT ?3",
            )?;
            let rows = stmt.query_map(params![thread_id, min_ord, fetch_limit], |r| {
                r.get::<_, String>(0)
            })?;
            for row in rows {
                if turn_items_desc.len() >= row_limit {
                    has_earlier_local = true;
                    break;
                }
                if let Ok(parsed) = serde_json::from_str::<Value>(&row?) {
                    turn_items_desc.push(parsed);
                }
            }
            drop(stmt);
            if !has_earlier_local {
                has_earlier_local = self
                    .connection
                    .query_row(
                        "SELECT 1 FROM orchestration_v2_projection_turn_items
                         WHERE thread_id = ?1 AND ordinal < ?2 LIMIT 1",
                        params![thread_id, min_ord],
                        |_| Ok(true),
                    )
                    .unwrap_or(false);
            }
        } else {
            let mut stmt = self.connection.prepare(
                "SELECT payload_json FROM orchestration_v2_projection_turn_items
                 WHERE thread_id = ?1 ORDER BY ordinal DESC, turn_item_id DESC LIMIT ?2",
            )?;
            let rows =
                stmt.query_map(params![thread_id, fetch_limit], |r| r.get::<_, String>(0))?;
            for row in rows {
                if turn_items_desc.len() >= row_limit {
                    has_earlier_local = true;
                    break;
                }
                if let Ok(parsed) = serde_json::from_str::<Value>(&row?) {
                    turn_items_desc.push(parsed);
                }
            }
            drop(stmt);
        }
        turn_items_desc.reverse();
        let turn_items = turn_items_desc;

        let local_visible: Vec<Value> = turn_items
            .iter()
            .filter(|item| is_turn_item_visible(item, &runs, &attempts, &turn_items))
            .map(|item| {
                let item_id = item.get("id").cloned().unwrap_or(Value::Null);
                let source_thread = item
                    .get("threadId")
                    .cloned()
                    .unwrap_or_else(|| json!(thread_id));
                json!({
                    "visibility": "local",
                    "sourceThreadId": source_thread,
                    "sourceItemId": item_id,
                    "item": item
                })
            })
            .collect();
        let local_user_turns = local_visible
            .iter()
            .filter(|row| row.get("item").is_some_and(is_thread_history_user_turn))
            .count();

        let mut msg_ids: HashSet<String> = turn_items
            .iter()
            .filter_map(|item| message_id_for_turn_item(item).map(ToOwned::to_owned))
            .collect();
        for run in &runs {
            if let Some(uid) = run.get("userMessageId").and_then(Value::as_str) {
                msg_ids.insert(uid.to_owned());
            }
        }
        let msg_id_list: Vec<String> = msg_ids.into_iter().collect();
        let mut messages = if msg_id_list.is_empty() {
            Vec::new()
        } else {
            self.read_messages_by_ids(thread_id, &msg_id_list)
                .unwrap_or_default()
        };
        // Include any delegatedCompletion / workflowScript / streaming messages even if unitemized.
        let special_sql = if self.has_column("orchestration_v2_projection_messages", "streaming") {
            "SELECT payload_json FROM orchestration_v2_projection_messages
             WHERE thread_id = ?1
               AND (streaming = 1
                    OR json_extract(payload_json, '$.delegatedCompletion') IS NOT NULL
                    OR json_extract(payload_json, '$.workflowScript') = 1)"
        } else {
            "SELECT payload_json FROM orchestration_v2_projection_messages
             WHERE thread_id = ?1
               AND (json_extract(payload_json, '$.streaming') = 1
                    OR json_extract(payload_json, '$.delegatedCompletion') IS NOT NULL
                    OR json_extract(payload_json, '$.workflowScript') = 1)"
        };
        let mut special_stmt = self.connection.prepare(special_sql)?;
        let seen_msg_ids: HashSet<String> = messages
            .iter()
            .filter_map(|m| m.get("id").and_then(Value::as_str).map(ToOwned::to_owned))
            .collect();
        if let Ok(rows) = special_stmt.query_map(params![thread_id], |r| r.get::<_, String>(0)) {
            for raw in rows.flatten() {
                if let Ok(parsed) = serde_json::from_str::<Value>(&raw)
                    && let Some(id) = parsed.get("id").and_then(Value::as_str)
                    && !seen_msg_ids.contains(id)
                {
                    messages.push(parsed);
                }
            }
        }
        drop(special_stmt);
        let messages = sort_messages_by_turn_item_order(messages, &turn_items);

        let fork_run_ids = parse_fork_run_ids(fork_run_ids_json.as_deref());
        let (visible_turn_items, has_earlier_inherited) =
            if let Some((source_id, source_run_id)) = inherited_run_fork(&thread) {
                if local_user_turns >= user_turn_budget && !has_earlier_local {
                    // Local tail alone fills the user-turn budget; check without loading ancestor rows.
                    let mut rows = local_visible;
                    let has_source_items = self.has_inherited_items(source_id, source_run_id);
                    // Preserve synthetic marker only if local doesn't already hide it behind cursor.
                    if !has_source_items {
                        let created_at = thread
                            .get("createdAt")
                            .cloned()
                            .unwrap_or_else(|| json!("1970-01-01T00:00:00.000Z"));
                        let marker =
                            make_fork_marker_item(thread_id, &created_at, source_id, source_run_id);
                        let marker_id = marker.get("id").cloned().unwrap_or(Value::Null);
                        rows.insert(
                            0,
                            json!({
                                "visibility": "synthetic",
                                "sourceThreadId": source_id,
                                "sourceItemId": marker_id,
                                "item": marker
                            }),
                        );
                    }
                    (renumber_visible_turn_items(rows), has_source_items)
                } else {
                    let remaining_limit = row_limit.saturating_sub(local_visible.len()).max(1);
                    let remaining_turns = user_turn_budget.saturating_sub(local_user_turns);
                    let (source_proj, source_earlier) = self
                        .read_thread_snapshot_tail(
                            source_id,
                            remaining_limit,
                            remaining_turns,
                            visited,
                        )?
                        .map(|(p, e, _)| (Some(p), e))
                        .unwrap_or((None, false));
                    let built = build_visible_turn_items(
                        thread_id,
                        &thread,
                        &runs,
                        &attempts,
                        &turn_items,
                        source_proj.as_ref(),
                        &fork_run_ids,
                    );
                    (built, source_earlier)
                }
            } else {
                (renumber_visible_turn_items(local_visible), false)
            };

        let updated_at = thread
            .get("updatedAt")
            .cloned()
            .unwrap_or_else(|| json!("1970-01-01T00:00:00.000Z"));
        let projection = json!({
            "thread": thread,
            "runs": runs,
            "attempts": attempts,
            "nodes": nodes,
            "subagents": subagents,
            "providerSessions": provider_sessions,
            "providerThreads": provider_threads,
            "providerTurns": provider_turns,
            "runtimeRequests": runtime_requests,
            "messages": messages,
            "plans": plans,
            "turnItems": turn_items,
            "checkpointScopes": checkpoint_scopes,
            "checkpoints": checkpoints,
            "contextHandoffs": context_handoffs,
            "contextTransfers": context_transfers,
            "visibleTurnItems": visible_turn_items,
            "updatedAt": updated_at
        });
        Ok(Some((
            projection,
            has_earlier_local || has_earlier_inherited,
            latest_local_turn_ordinal,
        )))
    }

    fn read_cohort_boundary_ordinal(
        &self,
        thread_id: &str,
        user_turn_limit: usize,
    ) -> rusqlite::Result<Option<i64>> {
        if !self.has_column("orchestration_v2_projection_turn_items", "run_id")
            || !self.has_column("orchestration_v2_projection_turn_items", "type")
            || !self.has_column("orchestration_v2_projection_runs", "status")
            || !self.has_column("orchestration_v2_projection_run_attempts", "status")
        {
            return Ok(None);
        }
        let raw_turn_limit = (THREAD_HISTORY_MAX_RAW_TURNS + 2) as i64;
        let needed_user_turns = (user_turn_limit + 2) as i64;
        let sql = "WITH turn_anchors AS (
                SELECT item.ordinal, item.payload_json
                FROM orchestration_v2_projection_turn_items AS item
                LEFT JOIN orchestration_v2_projection_runs AS run
                  ON run.run_id = item.run_id
                LEFT JOIN orchestration_v2_projection_run_attempts AS attempt
                  ON attempt.attempt_id = json_extract(item.payload_json, '$.attemptId')
                WHERE item.thread_id = ?1
                  AND item.type = 'user_message'
                  AND json_extract(item.payload_json, '$.inputIntent') IN ('turn_start', 'queued_turn')
                  AND COALESCE(run.status, '') <> 'rolled_back'
                  AND COALESCE(attempt.status, '') <> 'superseded'
                ORDER BY item.ordinal DESC
                LIMIT ?2
            ), user_anchors AS (
                SELECT ordinal FROM turn_anchors
                WHERE json_extract(payload_json, '$.createdBy') = 'user'
                ORDER BY ordinal DESC
                LIMIT ?3
            )
            SELECT CASE
                WHEN (SELECT COUNT(*) FROM user_anchors) >= ?3
                    THEN (SELECT MIN(ordinal) FROM user_anchors)
                WHEN (SELECT COUNT(*) FROM turn_anchors) >= ?2
                    THEN (SELECT MIN(ordinal) FROM turn_anchors)
                ELSE NULL
            END";
        self.connection.query_row(
            sql,
            params![thread_id, raw_turn_limit, needed_user_turns],
            |r| r.get(0),
        )
    }

    fn has_inherited_items(&self, source_id: &str, source_run_id: &str) -> bool {
        let cut_ord: Option<i64> = self
            .connection
            .query_row(
                "SELECT ordinal FROM orchestration_v2_projection_runs WHERE thread_id = ?1 AND run_id = ?2",
                params![source_id, source_run_id],
                |r| r.get(0),
            )
            .ok();
        let Some(ord) = cut_ord else {
            return true;
        };
        self.connection
            .query_row(
                "SELECT 1 FROM orchestration_v2_projection_turn_items i
                 JOIN orchestration_v2_projection_runs r ON r.run_id = i.run_id
                 WHERE i.thread_id = ?1 AND r.ordinal <= ?2 LIMIT 1",
                params![source_id, ord],
                |_| Ok(true),
            )
            .unwrap_or(false)
    }

    pub fn read_thread_history_page(
        &self,
        thread_id: &str,
        before_ordinal: i64,
        limit: usize,
    ) -> rusqlite::Result<Option<Value>> {
        let _tx = self.begin_read_tx()?;
        let snapshot_sequence = self.read_latest_sequence()?;
        let cap = limit.clamp(1, 500);
        let mut stmt = self.connection.prepare(
            "SELECT payload_json FROM orchestration_v2_projection_turn_items
             WHERE thread_id = ?1 AND ordinal < ?2
             ORDER BY ordinal DESC LIMIT ?3",
        )?;
        let mut rows_desc: Vec<Value> = Vec::new();
        let mut has_more = false;
        let query_rows = stmt
            .query_map(params![thread_id, before_ordinal, (cap + 1) as i64], |r| {
                r.get::<_, String>(0)
            })?;
        for r in query_rows {
            let raw = r?;
            if rows_desc.len() >= cap {
                has_more = true;
                break;
            }
            if let Ok(parsed) = serde_json::from_str::<Value>(&raw) {
                rows_desc.push(parsed);
            }
        }
        rows_desc.reverse();
        let next_cursor = if has_more {
            rows_desc.first().map(|first| {
                let id = first.get("id").and_then(Value::as_str).unwrap_or("");
                let ord = first.get("ordinal").and_then(Value::as_i64).unwrap_or(0);
                encode_thread_history_cursor(snapshot_sequence, thread_id, id, 0, Some(ord))
            })
        } else {
            None
        };
        let visible: Vec<Value> = rows_desc
            .into_iter()
            .enumerate()
            .map(|(idx, item)| {
                let id = item.get("id").cloned().unwrap_or(Value::Null);
                json!({
                    "position": idx,
                    "visibility": "local",
                    "sourceThreadId": thread_id,
                    "sourceItemId": id,
                    "item": item
                })
            })
            .collect();
        Ok(Some(json!({
            "snapshotSequence": snapshot_sequence,
            "items": visible,
            "historyCursor": next_cursor,
            "hasMoreHistory": has_more
        })))
    }

    pub fn read_shell_snapshot(&self, omit_idle_subagents: bool) -> rusqlite::Result<Value> {
        let _tx = self.begin_read_tx()?;
        // Lock the WAL snapshot before reading any projection rows so sequence and rows agree.
        let snapshot_sequence = self.read_latest_sequence()?;
        let schema_version = self.read_projection_schema_version()?;
        let projects = self.read_projects()?;
        let threads =
            self.read_thread_shells_in_location(None, omit_idle_subagents, ThreadLocation::Active)?;
        Ok(json!({
            "schemaVersion": schema_version,
            "snapshotSequence": snapshot_sequence,
            "projects": projects,
            "threads": threads,
            "archivedThreads": []
        }))
    }

    /// The shell for a subscriber that asked for older settled threads to be
    /// left out.
    pub(crate) fn read_trimmed_shell_snapshot(
        &self,
        omit_idle_subagents: bool,
        omit_older_settled: bool,
    ) -> rusqlite::Result<Value> {
        let mut snapshot = self.read_shell_snapshot(omit_idle_subagents)?;
        if omit_older_settled {
            let _tx = self.begin_read_tx()?;
            let remote = if self.has_column("orchestration_v2_projection_subagents", "origin") {
                "thread_id IN (
                     SELECT thread_id FROM orchestration_v2_projection_subagents
                     WHERE origin = 'app_owned' AND child_thread_id IS NULL
                       AND json_valid(payload_json)
                       AND json_type(payload_json, '$.remoteChild') = 'object')"
            } else {
                "0"
            };
            let mut statement = self.connection.prepare(&format!(
                "SELECT thread_id, project_id, payload_json, {remote}
                 FROM orchestration_v2_projection_threads
                 WHERE deleted_at IS NULL AND archived_at IS NULL
                 ORDER BY updated_at ASC, thread_id ASC"
            ))?;
            let facts = statement
                .query_map([], |row| {
                    Ok(shell_trim::Fact {
                        id: row.get(0)?,
                        project_id: row.get(1)?,
                        thread: serde_json::from_str(&row.get::<_, String>(2)?)
                            .unwrap_or(Value::Null),
                        has_remote_tasks: row.get(3)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            shell_trim::omit_older_settled(&mut snapshot, &facts, &time::now_iso_utc());
        }
        Ok(snapshot)
    }

    pub(crate) fn has_scheduled_tasks(&self) -> rusqlite::Result<bool> {
        if !self.has_table("scheduled_tasks") {
            return Ok(false);
        }
        self.connection
            .query_row("SELECT EXISTS (SELECT 1 FROM scheduled_tasks)", [], |row| {
                row.get(0)
            })
    }

    pub fn read_archived_shell_snapshot(&self) -> rusqlite::Result<Value> {
        let _tx = self.begin_read_tx()?;
        let snapshot_sequence = self.read_latest_sequence()?;
        let schema_version = self.read_projection_schema_version()?;
        let projects = self.read_projects()?;
        let threads = self.read_thread_shells_in_location(None, false, ThreadLocation::Archived)?;
        Ok(json!({
            "schemaVersion": schema_version,
            "snapshotSequence": snapshot_sequence,
            "projects": projects,
            "threads": threads
        }))
    }

    pub fn read_thread_shells(
        &self,
        thread_ids: Option<&[String]>,
        omit_idle_subagents: bool,
    ) -> rusqlite::Result<Vec<Value>> {
        self.read_thread_shells_in_location(thread_ids, omit_idle_subagents, ThreadLocation::Active)
    }

    pub fn read_thread_shells_in_location(
        &self,
        thread_ids: Option<&[String]>,
        omit_idle_subagents: bool,
        location: ThreadLocation,
    ) -> rusqlite::Result<Vec<Value>> {
        let location_clause = match location {
            ThreadLocation::Active => "AND t.archived_at IS NULL",
            ThreadLocation::Archived => "AND t.archived_at IS NOT NULL",
            ThreadLocation::Any => "",
        };
        let presented = presented_run("t.thread_id");
        let query = format!(
            "SELECT t.thread_id, t.payload_json, {presented}
             FROM orchestration_v2_projection_threads t
             WHERE t.deleted_at IS NULL {location_clause}
             ORDER BY t.updated_at ASC, t.thread_id ASC"
        );
        let mut stmt = self.connection.prepare(&query)?;
        let has_indexed_turn_items =
            self.has_column("orchestration_v2_projection_turn_items", "run_id");
        let has_indexed_plans = self.has_column("orchestration_v2_projection_plans", "kind");

        let mut shells = Vec::new();
        let rows = stmt.query_map([], |row| {
            let thread_id: String = row.get(0)?;
            let payload_json: String = row.get(1)?;
            let latest_run_json: Option<String> = row.get(2)?;
            Ok((thread_id, payload_json, latest_run_json))
        })?;

        for row in rows {
            let (thread_id, payload_json, latest_run_json) = row?;
            if let Some(filter) = thread_ids
                && !filter.iter().any(|id| id == &thread_id)
            {
                continue;
            }
            let Ok(thread) = serde_json::from_str::<Value>(&payload_json) else {
                continue;
            };
            let latest_run = latest_run_json
                .as_deref()
                .and_then(|s| serde_json::from_str::<Value>(s).ok());
            let provider_history = self.read_provider_instance_history(&thread_id)?;
            let (latest_user_at, latest_user_authored_at) =
                self.read_latest_user_message_times(&thread_id)?;
            let (local_item_count, visible_item_count) =
                self.read_shell_item_counts_fast(&thread_id, &thread)?;
            let extra = self.read_shell_extra(
                &thread_id,
                &thread,
                latest_run.as_ref(),
                has_indexed_turn_items,
                has_indexed_plans,
            );
            let shell = build_thread_shell(
                &thread,
                latest_run.as_ref(),
                local_item_count,
                visible_item_count,
                provider_history,
                latest_user_at,
                latest_user_authored_at,
                extra,
            );
            if omit_idle_subagents && is_idle_subagent_shell(&shell) {
                continue;
            }
            shells.push(shell);
        }

        Ok(shells)
    }

    fn read_provider_instance_history(&self, thread_id: &str) -> rusqlite::Result<Vec<String>> {
        let mut stmt = self.connection.prepare(
            "SELECT payload_json
             FROM orchestration_v2_projection_provider_threads
             WHERE thread_id = ?1
               AND json_extract(payload_json, '$.ownerNodeId') IS NULL
             ORDER BY json_extract(payload_json, '$.createdAt') ASC, provider_thread_id ASC",
        )?;
        let rows = stmt.query_map(params![thread_id], |row| row.get::<_, String>(0))?;
        let mut history = Vec::new();
        for row in rows {
            let raw = row?;
            let Ok(parsed) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            if parsed.get("appThreadId").and_then(Value::as_str) != Some(thread_id) {
                continue;
            }
            if let Some(instance) = parsed.get("providerInstanceId").and_then(Value::as_str)
                && !history.iter().any(|existing| existing == instance)
            {
                history.push(instance.to_string());
            }
        }
        Ok(history)
    }

    fn read_latest_user_message_times(
        &self,
        thread_id: &str,
    ) -> rusqlite::Result<(Option<String>, Option<String>)> {
        let latest_all: Option<String> = match self.connection.query_row(
            "SELECT updated_at
             FROM orchestration_v2_projection_messages
             WHERE thread_id = ?1 AND role = 'user'
               AND json_extract(payload_json, '$.idleCompaction') IS NULL
             ORDER BY updated_at DESC, message_id DESC
             LIMIT 1",
            params![thread_id],
            |row| row.get(0),
        ) {
            Ok(ts) => Some(ts),
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(err) => return Err(err),
        };
        let latest_authored: Option<String> = match self.connection.query_row(
            "SELECT updated_at
             FROM orchestration_v2_projection_messages
             WHERE thread_id = ?1 AND role = 'user'
               AND json_extract(payload_json, '$.createdBy') = 'user'
               AND json_extract(payload_json, '$.scheduledTaskId') IS NULL
               AND json_extract(payload_json, '$.idleCompaction') IS NULL
             ORDER BY updated_at DESC, message_id DESC
             LIMIT 1",
            params![thread_id],
            |row| row.get(0),
        ) {
            Ok(ts) => Some(ts),
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(err) => return Err(err),
        };
        Ok((latest_all, latest_authored))
    }

    fn read_shell_item_counts(&self, thread_id: &str) -> rusqlite::Result<(i64, i64)> {
        let mut visited = HashSet::new();
        let Some((_seq, projection)) = self.read_thread_snapshot_inner(thread_id, &mut visited)?
        else {
            return Ok((0, 0));
        };
        let visible_items = projection.get("visibleTurnItems").and_then(Value::as_array);
        let total = visible_items.map_or(0, Vec::len) as i64;
        let local = visible_items.map_or(0, |items| {
            items
                .iter()
                .filter(|row| row.get("visibility").and_then(Value::as_str) == Some("local"))
                .count()
        }) as i64;
        Ok((local, total))
    }

    pub fn read_pruned_through_sequence(&self) -> rusqlite::Result<i64> {
        let result: rusqlite::Result<i64> = self.connection.query_row(
            "SELECT last_sequence FROM orchestration_v2_projection_metadata
             WHERE projection_name = 'event-log-pruned-through'",
            [],
            |row| row.get(0),
        );
        match result {
            Ok(seq) => Ok(seq),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(0),
            Err(err) => Err(err),
        }
    }

    /// An output-byte floor lets an oversized export fail before loading the history.
    pub fn transcript_byte_floor(&self, thread_id: &str, limit: i64) -> rusqlite::Result<i64> {
        self.connection.query_row(
            "WITH tool_rows AS (
                SELECT payload_json FROM orchestration_v2_projection_turn_items
                WHERE thread_id = ?1
                  AND (type = 'dynamic_tool' OR (type = 'command_execution' AND status NOT IN ('pending', 'running', 'waiting')))
                  AND (run_id IS NULL OR run_id NOT IN (
                      SELECT run_id FROM orchestration_v2_projection_runs WHERE thread_id = ?1 AND status = 'rolled_back'))
             )
             SELECT CASE WHEN (SELECT COALESCE(SUM(length(CAST(payload_json AS BLOB))), 0) FROM tool_rows) <= ?2 THEN 0
               ELSE COALESCE((SELECT total FROM (
                   SELECT SUM(bytes) OVER (ROWS UNBOUNDED PRECEDING) AS total FROM (
                       SELECT CASE WHEN json_valid(payload_json) THEN (
                           SELECT COALESCE(SUM(length(CAST(leaf.value AS BLOB))), 0)
                           FROM json_tree(tool_rows.payload_json, '$.output') AS leaf WHERE leaf.type = 'text'
                       ) ELSE 0 END AS bytes FROM tool_rows
                   )) WHERE total > ?2 LIMIT 1), 0) END",
            params![thread_id, limit],
            |row| row.get(0),
        )
    }

    /// Finds the user prompt that opens the turn containing `first_ordinal` when
    /// it falls before the current bounded window (`historyGap=1`).
    pub fn read_detached_prompt(
        &self,
        thread_id: &str,
        first_ordinal: i64,
        max_bytes: usize,
    ) -> rusqlite::Result<Option<(Value, bool)>> {
        let mut stmt = self.connection.prepare(
            "SELECT CASE WHEN length(CAST(item.payload_json AS BLOB)) <= ?3 THEN item.payload_json END,
                    length(CAST(item.payload_json AS BLOB)),
                    EXISTS (
                        SELECT 1 FROM orchestration_v2_projection_turn_items AS earlier
                        LEFT JOIN orchestration_v2_projection_runs AS earlier_run
                          ON earlier_run.run_id = earlier.run_id
                        WHERE earlier.thread_id = ?1 AND earlier.ordinal < item.ordinal
                          AND (earlier_run.status IS NULL OR earlier_run.status <> 'rolled_back')
                          AND NOT (
                            earlier.type = 'user_message'
                            AND COALESCE(earlier_run.status IN ('queued', 'cancelled'), 0)
                            AND json_extract(earlier.payload_json, '$.inputIntent') = 'queued_turn'
                            AND (earlier_run.status = 'queued' OR json_extract(earlier.payload_json, '$.startedAt') IS NULL)
                          )
                    ),
                    CASE
                      WHEN json_extract(item.payload_json, '$.createdBy') IS NOT 'user' THEN 1
                      ELSE EXISTS (
                        SELECT 1 FROM orchestration_v2_projection_turn_items AS boundary
                        JOIN orchestration_v2_projection_runs AS boundary_run
                          ON boundary_run.run_id = boundary.run_id
                        WHERE boundary.thread_id = ?1 AND boundary.type = 'notification'
                          AND boundary.ordinal > item.ordinal AND boundary.ordinal <= ?2
                          AND boundary_run.status NOT IN ('rolled_back', 'queued')
                          AND NOT EXISTS (
                            SELECT 1 FROM orchestration_v2_projection_turn_items AS prior_input
                            WHERE prior_input.run_id = boundary.run_id
                              AND prior_input.type IN ('user_message', 'notification')
                              AND prior_input.ordinal < boundary.ordinal
                          )
                      ) OR EXISTS (
                        SELECT 1 FROM orchestration_v2_projection_turn_items AS boundary
                        LEFT JOIN orchestration_v2_projection_runs AS boundary_run
                          ON boundary_run.run_id = boundary.run_id
                        WHERE boundary.thread_id = ?1 AND boundary.type = 'user_message'
                          AND boundary.ordinal > item.ordinal AND boundary.ordinal <= ?2
                          AND json_extract(boundary.payload_json, '$.inputIntent') IN ('turn_start', 'queued_turn')
                          AND (boundary_run.status IS NULL OR boundary_run.status <> 'rolled_back')
                          AND NOT (
                            boundary.type = 'user_message'
                            AND COALESCE(boundary_run.status IN ('queued', 'cancelled'), 0)
                            AND json_extract(boundary.payload_json, '$.inputIntent') = 'queued_turn'
                            AND (boundary_run.status = 'queued' OR json_extract(boundary.payload_json, '$.startedAt') IS NULL)
                          )
                      )
                    END
             FROM orchestration_v2_projection_turn_items AS item
             LEFT JOIN orchestration_v2_projection_runs AS run ON run.run_id = item.run_id
             WHERE item.thread_id = ?1 AND item.type = 'user_message'
               AND item.ordinal < ?2
               AND json_extract(item.payload_json, '$.inputIntent') IN ('turn_start', 'queued_turn')
               AND (run.status IS NULL OR run.status <> 'rolled_back')
               AND NOT (
                 item.type = 'user_message'
                 AND COALESCE(run.status IN ('queued', 'cancelled'), 0)
                 AND json_extract(item.payload_json, '$.inputIntent') = 'queued_turn'
                 AND (run.status = 'queued' OR json_extract(item.payload_json, '$.startedAt') IS NULL)
               )
             ORDER BY item.ordinal DESC
             LIMIT 1",
        )?;
        let row = stmt
            .query_row(params![thread_id, first_ordinal, max_bytes as i64], |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })
            .optional()?;
        let Some((Some(raw), len, has_earlier, crosses_turn)) = row else {
            return Ok(None);
        };
        if crosses_turn == 1 || len > max_bytes as i64 {
            return Ok(None);
        }
        Ok(serde_json::from_str::<Value>(&raw)
            .ok()
            .map(|item| (item, has_earlier == 1)))
    }

    pub fn read_thread_snapshot(&self, thread_id: &str) -> rusqlite::Result<Option<(i64, Value)>> {
        let _tx = self.begin_read_tx()?;
        let snapshot_sequence = self.read_latest_sequence()?;
        let mut visited = HashSet::new();
        let Some((_inner_seq, projection)) =
            self.read_thread_snapshot_inner(thread_id, &mut visited)?
        else {
            return Ok(None);
        };
        Ok(Some((snapshot_sequence, projection)))
    }

    fn read_thread_snapshot_inner(
        &self,
        thread_id: &str,
        visited: &mut HashSet<String>,
    ) -> rusqlite::Result<Option<(i64, Value)>> {
        if !visited.insert(thread_id.to_string()) {
            return Ok(None);
        }
        let thread_row: Option<(String, Option<String>)> = match self.connection.query_row(
            "SELECT payload_json, fork_run_ids_json FROM orchestration_v2_projection_threads
             WHERE thread_id = ?1 AND deleted_at IS NULL",
            params![thread_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ) {
            Ok(row) => Some(row),
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(err) => return Err(err),
        };
        let Some((thread_raw, fork_run_ids_json)) = thread_row else {
            return Ok(None);
        };
        let Ok(thread) = serde_json::from_str::<Value>(&thread_raw) else {
            return Ok(None);
        };
        let snapshot_sequence = self.read_latest_sequence()?;

        let runs = self.read_payload_list(
            "SELECT payload_json FROM orchestration_v2_projection_runs
             WHERE thread_id = ?1 ORDER BY ordinal ASC",
            thread_id,
        )?;
        let attempts = self.read_payload_list(
            "SELECT payload_json FROM orchestration_v2_projection_run_attempts
             WHERE thread_id = ?1 ORDER BY attempt_ordinal ASC",
            thread_id,
        )?;
        let nodes = self.read_payload_list(
            "SELECT payload_json FROM orchestration_v2_projection_nodes
             WHERE thread_id = ?1 ORDER BY started_at ASC, node_id ASC",
            thread_id,
        )?;
        let subagents = self.read_payload_list(
            "SELECT payload_json FROM orchestration_v2_projection_subagents
             WHERE thread_id = ?1 ORDER BY started_at ASC, subagent_id ASC",
            thread_id,
        )?;
        let provider_sessions = self.read_provider_sessions(
            "SELECT ps.payload_json FROM orchestration_v2_projection_provider_sessions ps
             INNER JOIN orchestration_v2_projection_provider_session_bindings b
               ON b.provider_session_id = ps.provider_session_id
             WHERE b.thread_id = ?1",
            thread_id,
        )?;
        let provider_threads = self.read_payload_list(
            "SELECT payload_json FROM orchestration_v2_projection_provider_threads
             WHERE thread_id = ?1 ORDER BY first_run_ordinal ASC, updated_at ASC",
            thread_id,
        )?;
        let provider_turns = self.read_payload_list(
            "SELECT payload_json FROM orchestration_v2_projection_provider_turns
             WHERE thread_id = ?1 ORDER BY ordinal ASC",
            thread_id,
        )?;
        let runtime_requests = self.read_payload_list(
            "SELECT payload_json FROM orchestration_v2_projection_runtime_requests
             WHERE thread_id = ?1",
            thread_id,
        )?;
        let messages = self.read_payload_list(
            "SELECT payload_json FROM orchestration_v2_projection_messages
             WHERE thread_id = ?1 ORDER BY created_at ASC, message_id ASC",
            thread_id,
        )?;
        let plans = self.read_payload_list(
            "SELECT payload_json FROM orchestration_v2_projection_plans
             WHERE thread_id = ?1",
            thread_id,
        )?;
        let turn_items = self.read_payload_list(
            "SELECT payload_json FROM orchestration_v2_projection_turn_items
             WHERE thread_id = ?1 ORDER BY ordinal ASC",
            thread_id,
        )?;
        let checkpoint_scopes = self.read_payload_list(
            "SELECT payload_json FROM orchestration_v2_projection_checkpoint_scopes
             WHERE thread_id = ?1 ORDER BY ordinal_within_parent ASC, scope_id ASC",
            thread_id,
        )?;
        let checkpoints = self.read_payload_list(
            "SELECT payload_json FROM orchestration_v2_projection_checkpoints
             WHERE thread_id = ?1 ORDER BY ordinal_within_scope ASC",
            thread_id,
        )?;
        let context_handoffs = self.read_payload_list(
            "SELECT payload_json FROM orchestration_v2_projection_context_handoffs
             WHERE thread_id = ?1",
            thread_id,
        )?;
        let context_transfers = self.read_payload_list(
            "SELECT payload_json FROM orchestration_v2_projection_context_transfers
             WHERE target_thread_id = ?1 OR source_thread_id = ?1",
            thread_id,
        )?;

        let messages = sort_messages_by_turn_item_order(messages, &turn_items);
        let source_projection = inherited_run_fork(&thread).and_then(|(source_id, _run_id)| {
            self.read_thread_snapshot_inner(source_id, visited)
                .ok()
                .flatten()
                .map(|(_seq, proj)| proj)
        });
        let fork_run_ids = parse_fork_run_ids(fork_run_ids_json.as_deref());
        let visible_turn_items = build_visible_turn_items(
            thread_id,
            &thread,
            &runs,
            &attempts,
            &turn_items,
            source_projection.as_ref(),
            &fork_run_ids,
        );

        let updated_at = thread
            .get("updatedAt")
            .cloned()
            .unwrap_or_else(|| json!("1970-01-01T00:00:00.000Z"));

        let projection = json!({
            "thread": thread,
            "runs": runs,
            "attempts": attempts,
            "nodes": nodes,
            "subagents": subagents,
            "providerSessions": provider_sessions,
            "providerThreads": provider_threads,
            "providerTurns": provider_turns,
            "runtimeRequests": runtime_requests,
            "messages": messages,
            "plans": plans,
            "turnItems": turn_items,
            "checkpointScopes": checkpoint_scopes,
            "checkpoints": checkpoints,
            "contextHandoffs": context_handoffs,
            "contextTransfers": context_transfers,
            "visibleTurnItems": visible_turn_items,
            "updatedAt": updated_at
        });

        Ok(Some((snapshot_sequence, projection)))
    }

    pub fn read_thread_family(&self, thread_id: &str) -> rusqlite::Result<Vec<Value>> {
        let _tx = self.begin_read_tx()?;
        let mut child_stmt = self.connection.prepare(
            "SELECT thread_id FROM orchestration_v2_projection_threads
             WHERE deleted_at IS NULL
               AND (thread_id = ?1 OR json_extract(payload_json, '$.lineage.rootThreadId') = ?1
                    OR json_extract(payload_json, '$.lineage.parentThreadId') = ?1)",
        )?;
        let ids: Vec<String> = child_stmt
            .query_map(params![thread_id], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        self.read_thread_shells_in_location(Some(&ids), false, ThreadLocation::Any)
    }

    /// A client rejects the whole thread over a session without these fields,
    /// which ACP sessions stored before they were written lack.
    fn read_provider_sessions(&self, sql: &str, thread_id: &str) -> rusqlite::Result<Vec<Value>> {
        let mut sessions = self.read_payload_list(sql, thread_id)?;
        for session in sessions.iter_mut().filter_map(Value::as_object_mut) {
            for field in ["model", "lastError"] {
                session.entry(field).or_insert(Value::Null);
            }
        }
        Ok(sessions)
    }

    fn read_payload_list(&self, sql: &str, thread_id: &str) -> rusqlite::Result<Vec<Value>> {
        let mut stmt = self.connection.prepare(sql)?;
        let rows = stmt.query_map(params![thread_id], |row| row.get::<_, String>(0))?;
        let mut values = Vec::new();
        for row in rows {
            let raw = row?;
            if let Ok(parsed) = serde_json::from_str::<Value>(&raw) {
                values.push(parsed);
            }
        }
        Ok(values)
    }

    pub fn read_changed_thread_ids_after(
        &self,
        after_sequence: i64,
    ) -> rusqlite::Result<Vec<(i64, String)>> {
        let mut stmt = self.connection.prepare(
            "SELECT MAX(sequence) AS max_seq, stream_id
             FROM orchestration_events
             WHERE sequence > ?1 AND application_event_version = 2
               AND aggregate_kind = 'thread'
             GROUP BY stream_id
             ORDER BY max_seq ASC",
        )?;
        let rows = stmt.query_map(params![after_sequence], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.collect()
    }

    /// Projects and threads with events after `after_sequence`: the sequence of
    /// the latest one, whether it is a project, and its id.
    pub fn read_changed_shell_aggregates_after(
        &self,
        after_sequence: i64,
    ) -> rusqlite::Result<Vec<(i64, bool, String)>> {
        let mut stmt = self.connection.prepare(
            "SELECT MAX(sequence) AS max_seq, aggregate_kind = 'project', stream_id
             FROM orchestration_events
             WHERE sequence > ?1 AND (aggregate_kind = 'project'
               OR (application_event_version = 2 AND aggregate_kind = 'thread'))
             GROUP BY aggregate_kind, stream_id
             ORDER BY max_seq ASC",
        )?;
        let rows = stmt.query_map(params![after_sequence], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
        rows.collect()
    }

    pub fn read_thread_events(
        &self,
        thread_id: &str,
        after_sequence: i64,
        limit: u32,
    ) -> rusqlite::Result<Vec<EventRow>> {
        let mut statement = self.connection.prepare(
            "SELECT sequence, event_id, aggregate_kind, stream_id, event_type, occurred_at,
                command_id, causation_event_id, correlation_id,
                CASE WHEN event_type IN ('subagent.updated', 'turn-item.updated')
                     AND json_type(payload_json, '$.promptSequence') = 'integer'
                THEN json_set(json_remove(payload_json, '$.promptSequence'), '$.prompt',
                     (SELECT json_extract(anchor.payload_json, '$.prompt')
                      FROM orchestration_events AS anchor
                      WHERE anchor.sequence = json_extract(orchestration_events.payload_json, '$.promptSequence')))
                ELSE payload_json END,
                metadata_json
             FROM orchestration_events
             WHERE sequence > ?1 AND application_event_version = 2
               AND aggregate_kind = 'thread' AND stream_id = ?2
             ORDER BY sequence ASC LIMIT ?3",
        )?;
        let rows = statement.query_map(params![after_sequence, thread_id, limit], map_event_row)?;
        rows.collect()
    }
}

fn map_event_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<EventRow> {
    Ok(EventRow {
        sequence: row.get(0)?,
        id: row.get(1)?,
        aggregate_kind: row.get(2)?,
        stream_id: row.get(3)?,
        event_type: row.get(4)?,
        occurred_at: row.get(5)?,
        command_id: row.get(6)?,
        causation_event_id: row.get(7)?,
        correlation_id: row.get(8)?,
        payload_json: row.get(9)?,
        metadata_json: row.get(10)?,
    })
}

fn is_idle_subagent_shell(shell: &Value) -> bool {
    let rel = shell
        .pointer("/lineage/relationshipToParent")
        .and_then(Value::as_str);
    if rel != Some("subagent") {
        return false;
    }
    let status = shell
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("idle");
    !matches!(status, "preparing" | "starting" | "running" | "waiting")
}

fn message_id_for_turn_item(item: &Value) -> Option<&str> {
    let item_type = item.get("type").and_then(Value::as_str)?;
    if matches!(item_type, "user_message" | "assistant_message") {
        item.get("messageId").and_then(Value::as_str)
    } else {
        None
    }
}

fn sort_messages_by_turn_item_order(mut messages: Vec<Value>, turn_items: &[Value]) -> Vec<Value> {
    let mut ordinals: HashMap<&str, i64> = HashMap::new();
    for item in turn_items {
        let Some(msg_id) = message_id_for_turn_item(item) else {
            continue;
        };
        let ord = item
            .get("ordinal")
            .and_then(Value::as_i64)
            .unwrap_or(i64::MAX);
        ordinals
            .entry(msg_id)
            .and_modify(|existing| {
                if ord < *existing {
                    *existing = ord;
                }
            })
            .or_insert(ord);
    }
    messages.sort_by(|left, right| {
        let l_id = left.get("id").and_then(Value::as_str).unwrap_or("");
        let r_id = right.get("id").and_then(Value::as_str).unwrap_or("");
        let l_ord = ordinals.get(l_id).copied().unwrap_or(i64::MAX);
        let r_ord = ordinals.get(r_id).copied().unwrap_or(i64::MAX);
        if l_ord != r_ord {
            return l_ord.cmp(&r_ord);
        }
        let l_at = left.get("createdAt").and_then(Value::as_str).unwrap_or("");
        let r_at = right.get("createdAt").and_then(Value::as_str).unwrap_or("");
        if l_at != r_at {
            return l_at.cmp(r_at);
        }
        l_id.cmp(r_id)
    });
    messages
}

fn inherited_run_fork(thread: &Value) -> Option<(&str, &str)> {
    if thread.pointer("/lineage/sideChat").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let forked = thread.get("forkedFrom")?;
    if forked.get("type").and_then(Value::as_str) != Some("run") {
        return None;
    }
    Some((
        forked.get("threadId")?.as_str()?,
        forked.get("runId")?.as_str()?,
    ))
}

/// Whether the run is one of Ocean's own idle compactions that did not fail,
/// which thread lists leave out.
fn silent_run(run: &str) -> String {
    format!(
        "({run}.status <> 'failed'
          AND EXISTS (
            SELECT 1 FROM orchestration_v2_projection_messages prompt
            WHERE prompt.message_id = json_extract({run}.payload_json, '$.userMessageId')
              AND prompt.role = 'user'
              AND lower(trim(json_extract(prompt.payload_json, '$.text'),
                    char(9, 10, 11, 12, 13, 32, 160, 5760, 8192, 8193, 8194, 8195, 8196,
                         8197, 8198, 8199, 8200, 8201, 8202, 8232, 8233, 8239, 8287,
                         12288, 65279))) = '/compact'
              AND coalesce(json_array_length(prompt.payload_json, '$.attachments'), 0) = 0
              AND (json_extract(prompt.payload_json, '$.idleCompaction') IS NOT NULL
                OR (json_extract(prompt.payload_json, '$.createdBy') = 'agent'
                  AND json_extract(prompt.payload_json, '$.creationSource') = 'server'))
          ) AND NOT EXISTS (
            SELECT 1 FROM orchestration_v2_projection_turn_items compaction
            WHERE compaction.thread_id = {run}.thread_id AND compaction.run_id = {run}.run_id
              AND compaction.type = 'compaction' AND compaction.status = 'failed'
          ))"
    )
}

/// The run a thread list presents as latest: Node's `latestUnheldRun`, without
/// its silent ones. Neither a queue Stop holds nor a run cancelled before it
/// started, while an earlier run went on, counts.
fn presented_run(thread_id: &str) -> String {
    let silent_earlier = silent_run("earlier");
    let silent_candidate = silent_run("candidate");
    format!(
        "(SELECT candidate.payload_json FROM orchestration_v2_projection_runs candidate
          WHERE candidate.thread_id = {thread_id}
            AND NOT (candidate.status = 'queued'
              AND json_extract(candidate.payload_json, '$.queueHeld') IS 1)
            AND NOT (candidate.status = 'cancelled'
              AND json_extract(candidate.payload_json, '$.startedAt') IS NULL
              AND candidate.completed_at IS NOT NULL
              AND (
                SELECT 1 FROM orchestration_v2_projection_runs earlier
                WHERE earlier.thread_id = candidate.thread_id
                  AND earlier.ordinal < candidate.ordinal
                  AND earlier.status <> 'queued'
                  AND NOT {silent_earlier}
                  AND (earlier.completed_at IS NULL
                    OR julianday(earlier.completed_at) >= julianday(candidate.completed_at))
                ORDER BY earlier.ordinal DESC
                LIMIT 1
              ) IS NOT NULL)
            AND NOT {silent_candidate}
          ORDER BY candidate.ordinal DESC, candidate.run_id DESC
          LIMIT 1)"
    )
}

fn parse_fork_run_ids(raw: Option<&str>) -> HashSet<String> {
    let Some(text) = raw else {
        return HashSet::new();
    };
    serde_json::from_str::<Vec<String>>(text)
        .map(|ids| ids.into_iter().collect())
        .unwrap_or_default()
}

fn is_held_run(run: &Value) -> bool {
    let status = run.get("status").and_then(Value::as_str);
    status == Some("queued")
        || (status == Some("cancelled") && run.get("startedAt").is_none_or(Value::is_null))
}

fn is_turn_item_visible(item: &Value, runs: &[Value], attempts: &[Value], items: &[Value]) -> bool {
    let item_run_id = item.get("runId").and_then(Value::as_str);
    let run = item_run_id.and_then(|rid| {
        runs.iter()
            .rev()
            .find(|r| r.get("id").and_then(Value::as_str) == Some(rid))
    });
    if run.and_then(|r| r.get("status")).and_then(Value::as_str) == Some("rolled_back") {
        return false;
    }
    let item_type = item.get("type").and_then(Value::as_str);
    if item_type == Some("user_message")
        && item.get("inputIntent").and_then(Value::as_str) == Some("queued_turn")
        && run.is_some_and(is_held_run)
    {
        return false;
    }
    if item_type == Some("run_interrupt_result")
        && let (Some(run_id), Some(node_id)) =
            (item_run_id, item.get("nodeId").and_then(Value::as_str))
    {
        let superseded = attempts.iter().any(|a| {
            a.get("runId").and_then(Value::as_str) == Some(run_id)
                && a.get("rootNodeId").and_then(Value::as_str) == Some(node_id)
                && a.get("status").and_then(Value::as_str) == Some("superseded")
        });
        if superseded {
            let has_request = items.iter().any(|c| {
                c.get("type").and_then(Value::as_str) == Some("run_interrupt_request")
                    && c.get("status").and_then(Value::as_str) != Some("cancelled")
                    && c.get("runId").and_then(Value::as_str) == Some(run_id)
            });
            return has_request;
        }
    }
    true
}

fn inherited_adjusted_runs(runs: &[Value], attempts: &[Value]) -> Vec<Value> {
    let cancelled_ids: HashSet<&str> = attempts
        .iter()
        .filter(|a| a.get("status").and_then(Value::as_str) == Some("cancelled"))
        .filter_map(|a| a.get("runId").and_then(Value::as_str))
        .collect();
    runs.iter()
        .filter_map(|run| {
            if run.get("status").and_then(Value::as_str) != Some("rolled_back") {
                return Some(run.clone());
            }
            let id = run.get("id").and_then(Value::as_str)?;
            if cancelled_ids.contains(id) {
                let mut cloned = run.clone();
                if let Some(obj) = cloned.as_object_mut() {
                    obj.insert("status".to_string(), json!("cancelled"));
                }
                Some(cloned)
            } else {
                None
            }
        })
        .collect()
}

fn make_fork_marker_item(
    target_thread_id: &str,
    target_created_at: &Value,
    source_thread_id: &str,
    source_run_id: &str,
) -> Value {
    json!({
        "id": format!("turn-item:fork:{target_thread_id}"),
        "threadId": target_thread_id,
        "runId": null,
        "nodeId": null,
        "providerTurnId": null,
        "nativeItemRef": null,
        "parentItemId": null,
        "ordinal": 0,
        "status": "completed",
        "title": "Forked from conversation",
        "startedAt": null,
        "completedAt": target_created_at,
        "updatedAt": target_created_at,
        "type": "fork",
        "source": {
            "type": "run",
            "threadId": source_thread_id,
            "runId": source_run_id
        },
        "targetThreadId": target_thread_id
    })
}

fn build_visible_turn_items(
    thread_id: &str,
    thread: &Value,
    runs: &[Value],
    attempts: &[Value],
    turn_items: &[Value],
    source_projection: Option<&Value>,
    fork_run_ids: &HashSet<String>,
) -> Vec<Value> {
    let local_rows: Vec<Value> = turn_items
        .iter()
        .filter(|item| is_turn_item_visible(item, runs, attempts, turn_items))
        .map(|item| {
            let item_id = item.get("id").cloned().unwrap_or(Value::Null);
            let source_thread = item
                .get("threadId")
                .cloned()
                .unwrap_or_else(|| json!(thread_id));
            json!({
                "visibility": "local",
                "sourceThreadId": source_thread,
                "sourceItemId": item_id,
                "item": item
            })
        })
        .collect();

    let Some((source_thread_id, source_run_id)) = inherited_run_fork(thread) else {
        return renumber_visible_turn_items(local_rows);
    };
    let Some(source) = source_projection else {
        return renumber_visible_turn_items(local_rows);
    };

    let source_runs = source
        .get("runs")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let source_attempts = source
        .get("attempts")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let source_items = source
        .get("turnItems")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let source_visible = source
        .get("visibleTurnItems")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let source_history_origin = source
        .pointer("/thread/historyOrigin")
        .and_then(Value::as_str);
    let source_own_id = source.pointer("/thread/id").and_then(Value::as_str);

    let mut rows = Vec::new();
    if let Some(source_run_ordinal) = source_runs
        .iter()
        .find(|r| r.get("id").and_then(Value::as_str) == Some(source_run_id))
        .and_then(|r| r.get("ordinal"))
        .and_then(Value::as_i64)
    {
        for row in source_visible {
            let item_thread = row.pointer("/item/threadId").and_then(Value::as_str);
            let item_type = row.pointer("/item/type").and_then(Value::as_str);
            if item_thread != source_own_id || item_type == Some("fork") {
                rows.push(json!({
                    "visibility": "inherited",
                    "sourceThreadId": row.get("sourceThreadId").cloned().unwrap_or(Value::Null),
                    "sourceItemId": row.get("sourceItemId").cloned().unwrap_or(Value::Null),
                    "item": row.get("item").cloned().unwrap_or(Value::Null)
                }));
            }
        }

        let adjusted_runs = inherited_adjusted_runs(source_runs, source_attempts);
        for item in source_items {
            if !is_turn_item_visible(item, &adjusted_runs, source_attempts, source_items) {
                continue;
            }
            let at_or_before = match item.get("runId").and_then(Value::as_str) {
                None => source_history_origin == Some("v1_import"),
                Some(run_id) => {
                    let allowed = fork_run_ids.is_empty() || fork_run_ids.contains(run_id);
                    let ord = source_runs
                        .iter()
                        .find(|r| r.get("id").and_then(Value::as_str) == Some(run_id))
                        .and_then(|r| r.get("ordinal"))
                        .and_then(Value::as_i64);
                    allowed && ord.is_some_and(|o| o <= source_run_ordinal)
                }
            };
            if at_or_before {
                rows.push(json!({
                    "visibility": "inherited",
                    "sourceThreadId": item.get("threadId").cloned().unwrap_or(Value::Null),
                    "sourceItemId": item.get("id").cloned().unwrap_or(Value::Null),
                    "item": item
                }));
            }
        }
    }

    let created_at = thread
        .get("createdAt")
        .cloned()
        .unwrap_or_else(|| json!("1970-01-01T00:00:00.000Z"));
    let marker = make_fork_marker_item(thread_id, &created_at, source_thread_id, source_run_id);
    let marker_id = marker.get("id").cloned().unwrap_or(Value::Null);
    rows.push(json!({
        "visibility": "synthetic",
        "sourceThreadId": source_thread_id,
        "sourceItemId": marker_id,
        "item": marker
    }));
    rows.extend(local_rows);
    renumber_visible_turn_items(rows)
}

fn is_thread_history_turn_start(item: &Value) -> bool {
    item.get("type").and_then(Value::as_str) == Some("user_message")
        && matches!(
            item.get("inputIntent").and_then(Value::as_str),
            Some("turn_start" | "queued_turn")
        )
}

fn is_thread_history_user_turn(item: &Value) -> bool {
    is_thread_history_turn_start(item)
        && item.get("createdBy").and_then(Value::as_str) == Some("user")
}

fn is_local_projected_row(thread_id: &str, row: &Value) -> bool {
    row.get("visibility").and_then(Value::as_str) == Some("local")
        || row.get("sourceThreadId").and_then(Value::as_str) == Some(thread_id)
}

fn is_retained_dependency(item: &Value, pending_request_ids: &HashSet<String>) -> bool {
    match item.get("type").and_then(Value::as_str) {
        Some("run_interrupt_request") => true,
        Some("user_input_request" | "approval_request") => item
            .get("requestId")
            .and_then(Value::as_str)
            .is_some_and(|id| pending_request_ids.contains(id)),
        _ => false,
    }
}

fn json_encoded_len(value: &Value) -> usize {
    serde_json::to_string(value).map_or(0, |s| s.len())
}

fn row_bounded_snapshot_bytes(row: &Value, thread_id: &str) -> usize {
    let row_bytes = json_encoded_len(row);
    if is_local_projected_row(thread_id, row) {
        row_bytes + row.get("item").map_or(0, json_encoded_len)
    } else {
        row_bytes
    }
}

fn select_recent_timeline_window(
    items: &[Value],
    thread_id: &str,
    max_plain_items: usize,
    max_turn_items: usize,
    max_user_turns: usize,
    max_raw_turns: usize,
    max_encoded_bytes: usize,
) -> (Vec<Value>, bool) {
    if items.is_empty() {
        return (Vec::new(), false);
    }
    let mut started_runs: HashSet<&str> = HashSet::new();
    let mut turn_starts = vec![false; items.len()];
    let mut has_user_turn = false;
    for (idx, row) in items.iter().enumerate() {
        let Some(item) = row.get("item") else {
            continue;
        };
        if is_thread_history_user_turn(item) {
            has_user_turn = true;
        }
        let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
        if item_type != "user_message" && item_type != "notification" {
            continue;
        }
        let run_id = item.get("runId").and_then(Value::as_str);
        let first_input = run_id.is_some_and(|rid| started_runs.insert(rid));
        turn_starts[idx] = if item_type == "notification" {
            first_input
        } else {
            is_thread_history_turn_start(item)
        };
    }

    let effective_max_items = if has_user_turn {
        max_turn_items
    } else {
        max_plain_items
    };
    let mut selected: Vec<usize> = Vec::new();
    let mut encoded_bytes = 0usize;
    let mut user_turns = 0usize;
    let mut raw_turns = 0usize;
    for idx in (0..items.len()).rev() {
        if !selected.is_empty()
            && (selected.len() >= effective_max_items
                || (has_user_turn && (user_turns >= max_user_turns || raw_turns >= max_raw_turns)))
        {
            break;
        }
        let row = &items[idx];
        let row_bytes = row_bounded_snapshot_bytes(row, thread_id);
        if !selected.is_empty() && encoded_bytes.saturating_add(row_bytes) > max_encoded_bytes {
            break;
        }
        selected.push(idx);
        encoded_bytes = encoded_bytes.saturating_add(row_bytes);
        if row.get("item").is_some_and(is_thread_history_user_turn) {
            user_turns += 1;
        }
        if turn_starts[idx] {
            raw_turns += 1;
        }
    }
    if user_turns == 0 && selected.len() > max_plain_items {
        selected.truncate(max_plain_items);
    }
    selected.reverse();
    let has_more = selected.first().is_some_and(|&oldest_idx| oldest_idx > 0);
    let rows = selected.into_iter().map(|idx| items[idx].clone()).collect();
    (rows, has_more)
}

fn renumber_visible_turn_items(mut rows: Vec<Value>) -> Vec<Value> {
    for (position, row) in rows.iter_mut().enumerate() {
        if let Some(obj) = row.as_object_mut() {
            obj.insert("position".to_string(), json!(position));
        }
    }
    rows
}

#[derive(Default)]
struct ShellExtra {
    handoff_blocked: bool,
    latest_run_stop_requested: bool,
    latest_run_background_wake: bool,
    latest_run_quiet: bool,
    activity_run_status: Option<String>,
    active_run_id: Option<String>,
    activity_run_started_at: Option<String>,
    last_error: Option<String>,
    last_error_class: Option<String>,
    last_error_code: Option<String>,
    usage_limit_reset_at: Option<String>,
    pending_runtime_request: Option<Value>,
    has_actionable_proposed_plan: bool,
    pending_background_tasks: Vec<Value>,
    goal: Option<Value>,
}

#[allow(clippy::too_many_arguments)]
fn build_thread_shell(
    thread: &Value,
    latest_run: Option<&Value>,
    local_item_count: i64,
    visible_item_count: i64,
    provider_history: Vec<String>,
    latest_user_message_at: Option<String>,
    latest_user_authored_message_at: Option<String>,
    extra: ShellExtra,
) -> Value {
    let mut out = Map::new();
    let copy_or = |out: &mut Map<String, Value>, key: &str, fallback: Value| {
        let val = thread.get(key).cloned().unwrap_or(fallback);
        out.insert(key.to_string(), val);
    };

    copy_or(&mut out, "createdBy", json!("user"));
    copy_or(&mut out, "creationSource", json!("web"));
    copy_or(&mut out, "id", json!(""));
    copy_or(&mut out, "projectId", json!(""));
    copy_or(&mut out, "title", json!(""));
    copy_or(&mut out, "providerInstanceId", json!(""));
    copy_or(
        &mut out,
        "modelSelection",
        json!({ "instanceId": "", "model": "" }),
    );
    copy_or(&mut out, "runtimeMode", json!("full-access"));
    copy_or(&mut out, "interactionMode", json!("default"));
    copy_or(&mut out, "branch", Value::Null);
    copy_or(&mut out, "worktreePath", Value::Null);
    copy_or(&mut out, "pullRequests", json!([]));
    // Fields a shell has only when its thread does.
    for key in [
        "linkedPullRequest",
        "branchPullRequest",
        "issues",
        "historyOrigin",
        "linkOrigin",
        "delegatedFrom",
        "workflowRun",
        "handoff",
        "group",
    ] {
        if let Some(value) = thread.get(key) {
            out.insert(key.to_string(), value.clone());
        }
    }
    if let Some(key) = thread.get("activeOrderKey") {
        out.insert("activeOrderKey".to_string(), key.clone());
        if !key.is_null() {
            copy_or(&mut out, "activeOrderAt", Value::Null);
        }
    }
    copy_or(
        &mut out,
        "lineage",
        json!({
            "parentThreadId": null,
            "relationshipToParent": null,
            "rootThreadId": thread.get("id").cloned().unwrap_or_else(|| json!(""))
        }),
    );
    copy_or(&mut out, "forkedFrom", Value::Null);
    copy_or(&mut out, "activeProviderThreadId", Value::Null);
    copy_or(&mut out, "createdAt", json!("1970-01-01T00:00:00.000Z"));
    copy_or(&mut out, "updatedAt", json!("1970-01-01T00:00:00.000Z"));
    copy_or(&mut out, "archivedAt", Value::Null);
    copy_or(&mut out, "settledOverride", Value::Null);
    copy_or(&mut out, "settledAt", Value::Null);
    copy_or(&mut out, "unsettledAt", Value::Null);
    copy_or(&mut out, "snoozedUntil", Value::Null);
    copy_or(&mut out, "snoozedAt", Value::Null);
    copy_or(&mut out, "pinnedAt", Value::Null);
    copy_or(&mut out, "autoSettleDisabledAt", Value::Null);
    copy_or(&mut out, "pinOrderKey", Value::Null);
    copy_or(&mut out, "lastVisitedAt", Value::Null);
    copy_or(&mut out, "opens", Value::Null);
    copy_or(&mut out, "titleRegeneration", Value::Null);
    copy_or(&mut out, "lastTitleRegeneration", Value::Null);
    copy_or(&mut out, "limitRecovery", Value::Null);
    copy_or(&mut out, "deletedAt", Value::Null);

    let run_status = latest_run
        .and_then(|run| run.get("status"))
        .and_then(Value::as_str);
    let shell_status = match run_status {
        None => "idle",
        Some(
            "preparing" | "queued" | "starting" | "running" | "waiting" | "completed"
            | "interrupted" | "failed" | "cancelled" | "rolled_back",
        ) => run_status.unwrap_or("idle"),
        Some(_) => "failed",
    };
    let active_run_id = extra
        .active_run_id
        .clone()
        .map_or(Value::Null, Value::String);
    let latest_requested = latest_run
        .and_then(|r| r.get("requestedAt"))
        .cloned()
        .unwrap_or(Value::Null);
    let latest_started = latest_run
        .and_then(|r| r.get("startedAt"))
        .cloned()
        .unwrap_or(Value::Null);
    let latest_completed = latest_run
        .and_then(|r| r.get("completedAt"))
        .cloned()
        .unwrap_or(Value::Null);
    let pending_guest = thread
        .pointer("/guestShare/messages")
        .and_then(Value::as_array)
        .map_or(0usize, |msgs| {
            msgs.iter()
                .filter(|m| m.get("status").and_then(Value::as_str) == Some("pending"))
                .count()
        });

    out.insert(
        "latestRunId".to_string(),
        latest_run
            .and_then(|r| r.get("id"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    out.insert("latestRunRequestedAt".to_string(), latest_requested);
    out.insert("latestRunStartedAt".to_string(), latest_started);
    out.insert("latestRunCompletedAt".to_string(), latest_completed);
    out.insert(
        "latestRunStopRequested".to_string(),
        json!(extra.latest_run_stop_requested),
    );
    out.insert(
        "latestRunBackgroundWake".to_string(),
        json!(extra.latest_run_background_wake),
    );
    out.insert("latestRunQuiet".to_string(), json!(extra.latest_run_quiet));
    out.insert("activeRunId".to_string(), active_run_id);
    if extra.handoff_blocked {
        out.insert("handoffBlocked".to_string(), json!(true));
    }
    out.insert(
        "activityRunStartedAt".to_string(),
        extra
            .activity_run_started_at
            .map_or(Value::Null, Value::String),
    );
    out.insert(
        "activityRunStatus".to_string(),
        extra.activity_run_status.map_or(Value::Null, Value::String),
    );
    out.insert("blockedOnThreadWait".to_string(), json!(false));
    out.insert("status".to_string(), json!(shell_status));
    out.insert(
        "lastError".to_string(),
        extra.last_error.map_or(Value::Null, Value::String),
    );
    out.insert(
        "lastErrorClass".to_string(),
        extra.last_error_class.map_or(Value::Null, Value::String),
    );
    out.insert(
        "lastErrorCode".to_string(),
        extra.last_error_code.map_or(Value::Null, Value::String),
    );
    out.insert(
        "usageLimitResetAt".to_string(),
        extra
            .usage_limit_reset_at
            .map_or(Value::Null, Value::String),
    );
    out.insert(
        "pendingRuntimeRequest".to_string(),
        extra.pending_runtime_request.unwrap_or(Value::Null),
    );
    out.insert("pendingGuestMessageCount".to_string(), json!(pending_guest));
    out.insert("latestVisibleMessage".to_string(), Value::Null);
    out.insert(
        "latestUserMessageAt".to_string(),
        latest_user_message_at.map_or(Value::Null, Value::String),
    );
    out.insert(
        "latestUserAuthoredMessageAt".to_string(),
        latest_user_authored_message_at.map_or(Value::Null, Value::String),
    );
    out.insert(
        "hasActionableProposedPlan".to_string(),
        json!(extra.has_actionable_proposed_plan),
    );
    out.insert(
        "pendingBackgroundTasks".to_string(),
        Value::Array(extra.pending_background_tasks),
    );
    out.insert(
        "providerInstanceHistory".to_string(),
        json!(provider_history),
    );
    out.insert("goal".to_string(), extra.goal.unwrap_or(Value::Null));
    out.insert("itemCount".to_string(), json!(local_item_count.max(0)));
    out.insert(
        "visibleItemCount".to_string(),
        json!(visible_item_count.max(0)),
    );

    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::Store;
    use rusqlite::Connection;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn deferred_read_tx_prevents_torn_snapshot_across_concurrent_commit()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let dir = std::env::temp_dir().join(format!("ocean-read-tx-{stamp}"));
        std::fs::create_dir_all(&dir)?;
        let db = dir.join("state.sqlite");

        let writer = Connection::open(&db)?;
        writer.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE orchestration_events (sequence INTEGER PRIMARY KEY);
             CREATE TABLE orchestration_v2_projection_turn_items (id TEXT PRIMARY KEY);
             INSERT INTO orchestration_events (sequence) VALUES (1);
             INSERT INTO orchestration_v2_projection_turn_items (id) VALUES ('item-1');",
        )?;

        let store = Store::open(&db)?;
        let _tx = store.begin_read_tx()?;
        let seq_before = store.read_latest_sequence()?;
        assert_eq!(seq_before, 1);

        // Concurrent writer commits sequence 2 and item-2 while read transaction is active.
        writer.execute_batch(
            "INSERT INTO orchestration_events (sequence) VALUES (2);
             INSERT INTO orchestration_v2_projection_turn_items (id) VALUES ('item-2');",
        )?;

        let count_inside: i64 = store.connection.query_row(
            "SELECT COUNT(*) FROM orchestration_v2_projection_turn_items",
            [],
            |r| r.get(0),
        )?;
        let seq_inside = store.read_latest_sequence()?;
        assert_eq!(seq_inside, 1);
        assert_eq!(count_inside, 1);
        drop(_tx);

        // After the read transaction ends, a fresh read sees both new rows.
        let count_after: i64 = store.connection.query_row(
            "SELECT COUNT(*) FROM orchestration_v2_projection_turn_items",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(store.read_latest_sequence()?, 2);
        assert_eq!(count_after, 2);

        drop(store);
        drop(writer);
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn inherited_fork_snapshot_stays_bounded_across_large_parent()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let dir = std::env::temp_dir().join(format!("ocean-bounded-fork-{stamp}"));
        std::fs::create_dir_all(&dir)?;
        let db = dir.join("state.sqlite");

        let writer = Connection::open(&db)?;
        writer.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE orchestration_events (sequence INTEGER PRIMARY KEY, aggregate_kind TEXT, stream_id TEXT, application_event_version INTEGER);
             CREATE TABLE orchestration_v2_projection_threads (thread_id TEXT PRIMARY KEY, deleted_at TEXT, payload_json TEXT NOT NULL, fork_run_ids_json TEXT);
             CREATE TABLE orchestration_v2_projection_runs (run_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, ordinal INTEGER NOT NULL, status TEXT, payload_json TEXT NOT NULL);
             CREATE TABLE orchestration_v2_projection_run_attempts (attempt_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, attempt_ordinal INTEGER NOT NULL, status TEXT, payload_json TEXT NOT NULL);
             CREATE TABLE orchestration_v2_projection_nodes (node_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, started_at TEXT, payload_json TEXT NOT NULL);
             CREATE TABLE orchestration_v2_projection_subagents (subagent_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, started_at TEXT, payload_json TEXT NOT NULL);
             CREATE TABLE orchestration_v2_projection_provider_sessions (provider_session_id TEXT PRIMARY KEY, thread_id TEXT, payload_json TEXT NOT NULL);
             CREATE TABLE orchestration_v2_projection_provider_session_bindings (provider_session_id TEXT NOT NULL, thread_id TEXT NOT NULL);
             CREATE TABLE orchestration_v2_projection_provider_threads (provider_thread_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, first_run_ordinal INTEGER, updated_at TEXT, payload_json TEXT NOT NULL);
             CREATE TABLE orchestration_v2_projection_provider_turns (provider_turn_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, ordinal INTEGER NOT NULL, payload_json TEXT NOT NULL);
             CREATE TABLE orchestration_v2_projection_runtime_requests (request_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, payload_json TEXT NOT NULL);
             CREATE TABLE orchestration_v2_projection_plans (plan_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, payload_json TEXT NOT NULL);
             CREATE TABLE orchestration_v2_projection_checkpoint_scopes (scope_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, ordinal_within_parent INTEGER NOT NULL, payload_json TEXT NOT NULL);
             CREATE TABLE orchestration_v2_projection_checkpoints (checkpoint_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, ordinal_within_scope INTEGER NOT NULL, payload_json TEXT NOT NULL);
             CREATE TABLE orchestration_v2_projection_context_handoffs (id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, payload_json TEXT NOT NULL);
             CREATE TABLE orchestration_v2_projection_context_transfers (id TEXT PRIMARY KEY, source_thread_id TEXT, target_thread_id TEXT, payload_json TEXT NOT NULL);
             CREATE TABLE orchestration_v2_projection_messages (message_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, payload_json TEXT NOT NULL);
             CREATE TABLE orchestration_v2_projection_turn_items (turn_item_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, run_id TEXT, ordinal INTEGER NOT NULL, type TEXT, payload_json TEXT NOT NULL);
             INSERT INTO orchestration_events (sequence, aggregate_kind, stream_id, application_event_version) VALUES (60, 'thread', 'f1', 2);",
        )?;
        let ts = "2026-06-01T12:00:00.000Z";
        let parent_thread = serde_json::json!({
            "id": "p1",
            "updatedAt": ts,
            "createdAt": ts,
            "forkedFrom": null
        });
        let fork_thread = serde_json::json!({
            "id": "f1",
            "updatedAt": ts,
            "createdAt": ts,
            "forkedFrom": { "type": "run", "threadId": "p1", "runId": "r-parent" }
        });
        writer.execute(
            "INSERT INTO orchestration_v2_projection_threads VALUES ('p1', NULL, ?1, NULL)",
            [parent_thread.to_string()],
        )?;
        writer.execute(
            "INSERT INTO orchestration_v2_projection_threads VALUES ('f1', NULL, ?1, ?2)",
            [fork_thread.to_string(), r#"["r-parent"]"#.to_string()],
        )?;
        writer.execute(
            "INSERT INTO orchestration_v2_projection_runs (run_id, thread_id, ordinal, status, payload_json) VALUES ('r-parent', 'p1', 1, 'completed', ?1)",
            [serde_json::json!({"id":"r-parent","threadId":"p1","ordinal":1,"status":"completed","userMessageId":"pm-1"}).to_string()],
        )?;
        writer.execute(
            "INSERT INTO orchestration_v2_projection_runs (run_id, thread_id, ordinal, status, payload_json) VALUES ('r-fork', 'f1', 1, 'completed', ?1)",
            [serde_json::json!({"id":"r-fork","threadId":"f1","ordinal":1,"status":"completed","userMessageId":"fm-1"}).to_string()],
        )?;
        for turn in 1..=25 {
            let u_ord = (turn * 2 - 1) as i64;
            let a_ord = (turn * 2) as i64;
            let u = serde_json::json!({"id":format!("pi-u-{turn}"),"threadId":"p1","runId":"r-parent","ordinal":u_ord,"type":"user_message","createdBy":"user","inputIntent":"turn_start","messageId":format!("pm-{turn}"),"text":"u"});
            let a = serde_json::json!({"id":format!("pi-a-{turn}"),"threadId":"p1","runId":"r-parent","ordinal":a_ord,"type":"assistant_message","messageId":format!("pm-a-{turn}"),"text":"a"});
            writer.execute(
                "INSERT INTO orchestration_v2_projection_turn_items (turn_item_id, thread_id, run_id, ordinal, type, payload_json) VALUES (?1, 'p1', 'r-parent', ?2, 'user_message', ?3)",
                rusqlite::params![format!("pi-u-{turn}"), u_ord, u.to_string()],
            )?;
            writer.execute(
                "INSERT INTO orchestration_v2_projection_turn_items (turn_item_id, thread_id, run_id, ordinal, type, payload_json) VALUES (?1, 'p1', 'r-parent', ?2, 'assistant_message', ?3)",
                rusqlite::params![format!("pi-a-{turn}"), a_ord, a.to_string()],
            )?;
        }
        for turn in 1..=2 {
            let u_ord = 100 + (turn * 2 - 1) as i64;
            let a_ord = 100 + (turn * 2) as i64;
            let u = serde_json::json!({"id":format!("fi-u-{turn}"),"threadId":"f1","runId":"r-fork","ordinal":u_ord,"type":"user_message","createdBy":"user","inputIntent":"turn_start","messageId":format!("fm-{turn}"),"text":"fu"});
            let a = serde_json::json!({"id":format!("fi-a-{turn}"),"threadId":"f1","runId":"r-fork","ordinal":a_ord,"type":"assistant_message","messageId":format!("fm-a-{turn}"),"text":"fa"});
            writer.execute(
                "INSERT INTO orchestration_v2_projection_turn_items (turn_item_id, thread_id, run_id, ordinal, type, payload_json) VALUES (?1, 'f1', 'r-fork', ?2, 'user_message', ?3)",
                rusqlite::params![format!("fi-u-{turn}"), u_ord, u.to_string()],
            )?;
            writer.execute(
                "INSERT INTO orchestration_v2_projection_turn_items (turn_item_id, thread_id, run_id, ordinal, type, payload_json) VALUES (?1, 'f1', 'r-fork', ?2, 'assistant_message', ?3)",
                rusqlite::params![format!("fi-a-{turn}"), a_ord, a.to_string()],
            )?;
        }

        let store = Store::open(&db)?;
        let snap = store
            .read_thread_snapshot_bounded("f1", 500, 1_048_576)?
            .ok_or("fork snapshot missing")?;
        let visible = snap
            .projection
            .get("visibleTurnItems")
            .and_then(serde_json::Value::as_array)
            .ok_or("visibleTurnItems missing")?;
        let user_turns = visible
            .iter()
            .filter(|r| {
                r.pointer("/item/type").and_then(serde_json::Value::as_str) == Some("user_message")
            })
            .count();
        assert_eq!(
            user_turns,
            10,
            "inherited fork must cap at 10 user turns, got {user_turns} (total visible={})",
            visible.len()
        );
        assert!(
            snap.has_more_history,
            "fork with 27 total user turns must report hasMoreHistory"
        );
        assert!(snap.history_cursor.is_some());

        drop(store);
        drop(writer);
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn search_thread_selects_and_clamps_in_one_pass()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let dir = std::env::temp_dir().join(format!("ocean-search-thread-{stamp}"));
        std::fs::create_dir_all(&dir)?;
        let db = dir.join("state.sqlite");
        let writer = Connection::open(&db)?;
        writer.execute_batch(
            "CREATE TABLE orchestration_events (sequence INTEGER PRIMARY KEY, aggregate_kind TEXT, stream_id TEXT, application_event_version INTEGER);
             CREATE TABLE orchestration_v2_projection_turn_items (turn_item_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, run_id TEXT, ordinal INTEGER NOT NULL, type TEXT, payload_json TEXT NOT NULL);
             INSERT INTO orchestration_events VALUES (1, 'thread', 't1', 2);",
        )?;
        writer.execute(
            "INSERT INTO orchestration_v2_projection_turn_items VALUES ('i1', 't1', 'r1', 1, 'user_message', ?1)",
            [serde_json::json!({"runId":"r1","text":"aa aa aa"}).to_string()],
        )?;
        let store = Store::open(&db)?;
        let mid = store.search_thread("t1", "aa", Some(1))?;
        assert_eq!(mid["totalMatches"], 3);
        assert_eq!(mid["activeIndex"], 1);
        assert_eq!(mid["match"]["occurrence"], 1);
        let clamped = store.search_thread("t1", "aa", Some(99))?;
        assert_eq!(clamped["activeIndex"], 2);
        assert_eq!(clamped["match"]["occurrence"], 2);
        drop(store);
        drop(writer);
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
