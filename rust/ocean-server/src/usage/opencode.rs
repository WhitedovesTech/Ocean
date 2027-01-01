//! OpenCode's history (`provider-opencode/src/server/usage.ts`): its SQLite
//! databases, and the message files older versions wrote.

use std::{
    collections::{HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, UNIX_EPOCH},
};

use indexmap::IndexMap;
use ocean_git::refs::compare_names;
use ocean_providers::live::env;
use rusqlite::{Connection, OpenFlags, params_from_iter, types::Value as Sql};
use serde_json::{Map, Value, json};

use super::{
    aggregate::number,
    records::{Record, Speed, Totals, parse_json, token_count},
    write_atomic,
};

const CACHE_FILE: &str = "usage-opencode-cache-v1.json";
const CACHE_VERSION: u64 = 4;
const PAGE: usize = 64;
const UNREADABLE: &str = "Some OpenCode history could not be read.";

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

/// The free gateway models whose ids lack the usual `-free` suffix.
const FREE: [&str; 2] = ["opencode/big-pickle", "opencode-go/beam-contributor"];

/// The rate table's name where OpenCode's differs.
fn rate_model(provider: &str, model: &str) -> Option<String> {
    if provider == "opencode-go" && !model.contains('/') {
        return Some(format!("opencode_go/{model}"));
    }
    if provider != "nvidia" {
        return None;
    }
    // NVIDIA's vendor names take the model maker's own rate.
    let (maker, rest) = model.split_once('/')?;
    let maker = match maker {
        "minimaxai" => "minimax",
        "moonshotai" => "moonshot",
        "z-ai" => "zai",
        _ => return None,
    };
    Some(format!("{maker}/{rest}"))
}

/// `parseOpenCodeMessage`.
fn message(
    source: &str,
    id: Option<&str>,
    session: Option<&str>,
    timestamp: Option<f64>,
) -> Option<Record> {
    let message = parse_json(source)?;
    if message.get("role").is_some_and(|role| role != "assistant") {
        return None;
    }
    let usage = &message["tokens"];
    let reference = &message["model"];
    let first = |values: [&Value; 3]| {
        values
            .into_iter()
            .map(text)
            .find(|value| !value.is_empty())
            .unwrap_or_default()
            .to_string()
    };
    let model = first([&reference["id"], &reference["modelID"], &message["modelID"]]);
    let provider = first([
        &reference["providerID"],
        &message["providerID"],
        &Value::Null,
    ]);
    let created = match &message["time"]["created"] {
        Value::Null => timestamp?,
        value => value.as_f64()?,
    };
    if model.is_empty() || !created.is_finite() {
        return None;
    }
    let reasoning = token_count(&usage["reasoning"]);
    let totals = Totals {
        uncached_input: token_count(&usage["input"]),
        cached_input: token_count(&usage["cache"]["read"]),
        cache_creation: token_count(&usage["cache"]["write"]),
        output: token_count(&usage["output"]) + reasoning,
        reasoning,
    };
    let id = id
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| text(&message["id"]));
    let cost = message["cost"].as_f64().filter(|cost| cost.is_finite());
    let paid = cost.is_some_and(|cost| cost > 0.0);
    let total = totals.uncached_input + totals.cached_input + totals.cache_creation + totals.output;
    if total == 0 && !paid {
        return None;
    }
    // OpenCode records zero for unknown rates and subscriptions alike, so only
    // its own gateways' free models report it.
    let free = matches!(provider.as_str(), "opencode" | "opencode-go")
        && (model.ends_with("-free") || FREE.contains(&format!("{provider}/{model}").as_str()));
    Some(Record {
        provider: "opencode",
        timestamp_ms: created as i64,
        rate_model: rate_model(&provider, &model),
        model,
        session_id: session
            .filter(|session| !session.is_empty())
            .unwrap_or_else(|| text(&message["sessionID"]))
            .to_string(),
        totals,
        cache_creation_1h: None,
        reported_cost: cost.filter(|cost| paid || (free && *cost == 0.0)),
        speed: Speed::Standard,
        model_calls: None,
        unresolved_turn: None,
        dedupe_key: (!id.is_empty()).then(|| format!("opencode:{id}")),
    })
}

#[derive(Debug, Clone)]
pub(super) struct File {
    pub path: String,
    pub records: Vec<Record>,
}

struct Snapshot {
    stamp: String,
    covered_since: i64,
    missing_tables: bool,
    records: Vec<Record>,
}

struct Row {
    id: Sql,
    updated: Sql,
    size: Sql,
    created: Sql,
    record: Option<Record>,
}

/// One table's rows, and what has to stay the same for them to still hold.
type Listed = (String, HashMap<i64, Row>);

struct Root {
    scanned_at: i64,
    covered_since: i64,
    files: Vec<File>,
    missing: bool,
}

/// One data folder's history as a scan gives it.
pub(super) struct Source {
    pub dir: String,
    /// `None` when there is no history here.
    pub files: Option<Vec<File>>,
    pub partial: Option<&'static str>,
    pub refreshing: bool,
}

#[derive(Default)]
pub(super) struct Reader {
    loaded: bool,
    databases: IndexMap<String, Snapshot>,
    /// Parsed rows by database and table, so unchanged ones are not read again.
    rows: HashMap<(String, &'static str), Listed>,
    roots: HashMap<String, Root>,
    dirty: bool,
}

/// Where each instance keeps OpenCode's data.
pub(super) fn data_folders(environment: &env::Environment, home: &str) -> Vec<String> {
    let listed: Vec<String> = env::lookup(environment, "OPENCODE_DATA_DIR")
        .map(|roots| {
            roots
                .split(',')
                .map(str::trim)
                .filter(|root| !root.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let folders = if listed.is_empty() {
        let data = env::lookup(environment, "XDG_DATA_HOME")
            .map(str::trim)
            .filter(|path| Path::new(path).is_absolute())
            .map_or_else(
                || Path::new(home).join(".local").join("share"),
                PathBuf::from,
            );
        vec![data.join("opencode").to_string_lossy().into_owned()]
    } else {
        listed
    };
    folders
        .into_iter()
        .map(|folder| {
            let written = PathBuf::from(env::expand_home(&folder, home));
            let resolved =
                std::path::absolute(&written).map_or(written, |path| path.components().collect());
            super::reader::real_path(&resolved)
                .unwrap_or(resolved)
                .to_string_lossy()
                .into_owned()
        })
        .collect()
}

/// `opencode.db`, or `opencode-<name>.db`.
fn database_name(name: &str) -> bool {
    let Some(rest) = name
        .strip_prefix("opencode")
        .and_then(|rest| rest.strip_suffix(".db"))
    else {
        return false;
    };
    rest.is_empty()
        || rest.strip_prefix('-').is_some_and(|label| {
            !label.is_empty()
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        })
}

fn database_order(a: &str, b: &str) -> std::cmp::Ordering {
    (a != "opencode.db")
        .cmp(&(b != "opencode.db"))
        .then_with(|| compare_names(a, b))
}

/// Identity, and identity with size and times of the database and its log.
fn stamps(path: &str) -> (String, String) {
    let nanos = |time: io::Result<std::time::SystemTime>| {
        time.ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |since| since.as_nanos())
    };
    let stat = |path: &str| -> Option<(String, String)> {
        let file = fs::File::open(path).ok()?;
        let found = file.metadata().ok()?;
        #[cfg(windows)]
        let (identity, changed) = {
            let information = winapi_util::file::information(&file).ok()?;
            (
                format!(
                    "{}:{}",
                    information.volume_serial_number(),
                    information.file_index()
                ),
                ocean_windows::change_time(&file)
                    .unwrap_or_default()
                    .to_string(),
            )
        };
        #[cfg(unix)]
        let (identity, changed) = {
            use std::os::unix::fs::MetadataExt as _;
            (
                format!("{}:{}", found.dev(), found.ino()),
                format!("{}.{}", found.ctime(), found.ctime_nsec()),
            )
        };
        Some((
            format!("{identity}:{}", nanos(found.created())),
            format!("{}:{}:{changed}", found.len(), nanos(found.modified())),
        ))
    };
    let main = stat(path);
    let log = stat(&format!("{path}-wal"));
    let identity = main.as_ref().map_or("none", |found| found.0.as_str());
    let part = |found: &Option<(String, String)>| {
        found
            .as_ref()
            .map_or_else(|| "none".into(), |f| f.1.clone())
    };
    (
        identity.to_string(),
        format!("{identity}/{}/{}", part(&main), part(&log)),
    )
}

/// Records keyed as one already seen are left out.
fn append(seen: &mut HashSet<String>, records: &mut Vec<Record>, record: &Record, since: i64) {
    if record.timestamp_ms < since {
        return;
    }
    if let Some(key) = &record.dedupe_key
        && !seen.insert(key.clone())
    {
        return;
    }
    records.push(record.clone());
}

struct Scan<'a> {
    since: i64,
    retention_cutoff: i64,
    seen: &'a mut HashSet<String>,
    file: &'a mut File,
    records: Vec<Record>,
    missing_tables: bool,
}

struct Fork {
    parent: String,
    last_copied: i64,
    created: i64,
}

fn integer(value: &Sql) -> Option<i64> {
    match value {
        Sql::Integer(value) => Some(*value),
        Sql::Real(value) => Some(*value as i64),
        _ => None,
    }
}

fn string(value: &Sql) -> &str {
    match value {
        Sql::Text(value) => value,
        _ => "",
    }
}

fn names(connection: &Connection, query: &str) -> rusqlite::Result<HashSet<String>> {
    connection
        .prepare(query)?
        .query_map([], |row| row.get::<_, String>("name"))?
        .collect()
}

/// A fork copies its parent's messages under new ids, keeping their order and
/// times. Each fork's last copied one, so a copy names its original.
fn forks(connection: &Connection) -> rusqlite::Result<HashMap<String, Fork>> {
    let mut statement = connection.prepare(
        "SELECT fork.id, fork.fork_session_id AS parent, fork.time_created AS created,
           (SELECT MAX(copied.seq) FROM session_message AS copied
            WHERE copied.session_id = fork.fork_session_id
              AND CASE json_extract(fork.fork_boundary, '$.type')
                WHEN 'through' THEN copied.seq <= boundary.seq
                WHEN 'before' THEN copied.seq < boundary.seq
              END) AS last_copied_seq
         FROM session_v2 AS fork
         JOIN session_message AS boundary
           ON boundary.session_id = fork.fork_session_id
          AND boundary.id = json_extract(fork.fork_boundary, '$.messageID')
         WHERE fork.fork_session_id IS NOT NULL AND json_valid(fork.fork_boundary)",
    )?;
    let mut found = HashMap::new();
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let (id, parent, created, last): (Sql, Sql, Sql, Sql) =
            (row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?);
        let (Some(last_copied), Some(created)) = (integer(&last), integer(&created)) else {
            continue;
        };
        found.insert(
            string(&id).to_string(),
            Fork {
                parent: string(&parent).to_string(),
                last_copied,
                created,
            },
        );
    }
    Ok(found)
}

impl Reader {
    fn read_database(
        &mut self,
        connection: &Connection,
        identity: &str,
        stamp: &str,
        scan: &mut Scan<'_>,
    ) -> rusqlite::Result<()> {
        let tables = names(
            connection,
            "SELECT name FROM sqlite_master WHERE type = 'table'",
        )?;
        if !tables.contains("message") && !tables.contains("session_message") {
            scan.missing_tables = true;
        }
        let columns = |table: &str| names(connection, &format!("PRAGMA table_info({table})"));
        let forks = if tables.contains("session_v2")
            && tables.contains("session_message")
            && columns("session_message")?.contains("seq")
            && columns("session_v2")?.contains("fork_boundary")
        {
            forks(connection)?
        } else {
            HashMap::new()
        };
        let original = |session: &str, seq: i64, created: i64| {
            let mut visited = HashSet::new();
            let mut session = session.to_string();
            while let Some(fork) = forks.get(&session)
                && seq <= fork.last_copied
                && created < fork.created
                && visited.insert(session.clone())
            {
                session = fork.parent.clone();
            }
            format!("{session}:{seq}")
        };
        let mut originals = HashSet::new();
        for table in ["message", "session_message"] {
            if !tables.contains(table) {
                continue;
            }
            let found = columns(table)?;
            let has = |name: &str| found.contains(name);
            let timestamp = if has("time_created") {
                "time_created"
            } else {
                "NULL"
            };
            let updated = if has("time_updated") {
                "time_updated"
            } else {
                "NULL"
            };
            let lineage = if table == "session_message" && !forks.is_empty() && has("seq") {
                "seq"
            } else {
                "NULL"
            };
            // Without `time_updated` an edit can keep its length, so any write counts.
            let version = if updated == "NULL" { stamp } else { identity };
            let mut predicates = Vec::new();
            // OpenCode 2 keeps a compaction's spend on its compaction message.
            if table == "session_message" {
                predicates.push("type IN ('assistant', 'compaction')");
            }
            if timestamp != "NULL" {
                predicates.push("time_created >= ?");
            }
            let filter = if predicates.is_empty() {
                String::new()
            } else {
                format!("WHERE {}", predicates.join(" AND "))
            };
            let query = format!(
                "SELECT rowid AS row_id, id, {updated} AS updated, octet_length(data) AS size,
                   {timestamp} AS created, {lineage} AS seq
                 FROM {table} {filter}"
            );
            let bounds: Vec<i64> = (timestamp != "NULL")
                .then_some(scan.since)
                .into_iter()
                .collect();
            let mut listed: Vec<(i64, Sql, Sql, Sql, Sql, Sql)> = connection
                .prepare(&query)?
                .query_map(params_from_iter(bounds), |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                })?
                .collect::<Result<_, _>>()?;
            listed.sort_by_key(|row| row.0);
            let key = (scan.file.path.clone(), table);
            let mut reusable = match self.rows.remove(&key) {
                Some((held, rows)) if held == version => rows,
                _ => HashMap::new(),
            };
            let mut cached: HashMap<i64, Row> = HashMap::new();
            let mut misses = Vec::new();
            for (row_id, id, updated, size, created, _) in &listed {
                match reusable.remove(row_id) {
                    Some(hit) if hit.updated == *updated && hit.size == *size && hit.id == *id => {
                        cached.insert(*row_id, hit);
                    }
                    _ => misses.push((*row_id, id, updated, size, created)),
                }
            }
            for page in misses.chunks(PAGE) {
                // Projected in SQLite: assistant bodies can be very large.
                let marks = vec!["?"; page.len()].join(", ");
                let query = format!(
                    "SELECT rowid AS row_id, id, session_id, {timestamp} AS created, json_object(
                       'tokens', data -> '$.tokens', 'cost', data -> '$.cost',
                       'model', data -> '$.model', 'modelID', data -> '$.modelID',
                       'providerID', data -> '$.providerID',
                       'time', data -> '$.time', 'id', data -> '$.id', 'sessionID', data -> '$.sessionID'
                     ) AS data
                     FROM {table}
                     WHERE rowid IN ({marks}) AND CASE WHEN typeof(data) = 'text' AND json_valid(data)
                       THEN json_type(data, '$.role') IS NULL OR data ->> '$.role' = 'assistant' END
                     ORDER BY rowid"
                );
                let mut parsed: HashMap<i64, Option<Record>> = HashMap::new();
                let mut statement = connection.prepare(&query)?;
                let mut rows = statement.query(params_from_iter(page.iter().map(|row| row.0)))?;
                while let Some(row) = rows.next()? {
                    let (row_id, id, session, created, data): (i64, Sql, Sql, Sql, Sql) = (
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    );
                    let created = match created {
                        Sql::Integer(at) => Some(at as f64),
                        Sql::Real(at) => Some(at),
                        _ => None,
                    };
                    parsed.insert(
                        row_id,
                        message(
                            string(&data),
                            Some(string(&id)),
                            Some(string(&session)),
                            created,
                        ),
                    );
                }
                // Rows the filter dropped are kept as empty, so are not read again.
                for (row_id, id, updated, size, created) in page {
                    cached.insert(
                        *row_id,
                        Row {
                            id: (*id).clone(),
                            updated: (*updated).clone(),
                            size: (*size).clone(),
                            created: (*created).clone(),
                            record: parsed.remove(row_id).flatten(),
                        },
                    );
                }
            }
            for (row_id, _, _, _, _, seq) in &listed {
                let Some(record) = cached.get(row_id).and_then(|row| row.record.as_ref()) else {
                    continue;
                };
                if let Some(seq) = integer(seq)
                    && !originals.insert(original(&record.session_id, seq, record.timestamp_ms))
                {
                    continue;
                }
                if record.timestamp_ms >= scan.since {
                    scan.records.push(record.clone());
                }
                append(scan.seen, &mut scan.file.records, record, scan.since);
            }
            // Rows before this window were not listed; a wider one may want them.
            for (row_id, row) in reusable {
                if integer(&row.created)
                    .is_some_and(|at| at < scan.since && at >= scan.retention_cutoff)
                {
                    cached.insert(row_id, row);
                }
            }
            self.rows.insert(key, (version.to_string(), cached));
        }
        Ok(())
    }

    /// `readOpenCodeUsage`: the files of one data folder, and whether
    /// something could not be read.
    fn read_root(
        &mut self,
        root: &str,
        since: i64,
        retention_cutoff: i64,
    ) -> (Vec<File>, bool, bool) {
        let mut files = Vec::new();
        let mut seen = HashSet::new();
        let mut found = false;
        let mut error = false;
        let mut changed = false;
        let mut databases: Vec<String> = Vec::new();
        match fs::read_dir(root) {
            Ok(entries) => {
                for entry in entries {
                    let Ok(entry) = entry else {
                        error = true;
                        continue;
                    };
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if database_name(&name) && entry.file_type().is_ok_and(|kind| kind.is_file()) {
                        databases.push(name);
                    }
                }
            }
            Err(failure) => error = failure.kind() != io::ErrorKind::NotFound,
        }
        databases.sort_by(|a, b| database_order(a, b));
        let paths: Vec<String> = databases
            .iter()
            .map(|name| Path::new(root).join(name).to_string_lossy().into_owned())
            .collect();
        for path in &paths {
            found = true;
            let mut file = File {
                path: path.clone(),
                records: Vec::new(),
            };
            // Taken before the read, so a write racing it reads again.
            let (identity, stamp) = stamps(path);
            if let Some(snapshot) = self
                .databases
                .get(path)
                .filter(|held| held.stamp == stamp && held.covered_since <= since)
            {
                error |= snapshot.missing_tables;
                for record in &snapshot.records {
                    append(&mut seen, &mut file.records, record, since);
                }
                files.push(file);
                continue;
            }
            let mut scan = Scan {
                since,
                retention_cutoff,
                seen: &mut seen,
                file: &mut file,
                records: Vec::new(),
                missing_tables: false,
            };
            let read = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .and_then(|connection| {
                    // A live writer's lock fails at once instead of stalling.
                    connection.busy_timeout(Duration::from_millis(100))?;
                    let transaction = connection.unchecked_transaction()?;
                    self.read_database(&transaction, &identity, &stamp, &mut scan)
                });
            let (records, missing_tables) = (scan.records, scan.missing_tables);
            error |= missing_tables || read.is_err();
            if read.is_ok() {
                self.databases.insert(
                    path.clone(),
                    Snapshot {
                        stamp,
                        covered_since: since,
                        missing_tables,
                        records,
                    },
                );
                changed = true;
            }
            files.push(file);
        }

        // The message files of older versions.
        let mut folders = vec![Path::new(root).join("storage").join("message")];
        while let Some(folder) = folders.pop() {
            let entries =
                fs::read_dir(&folder).and_then(|entries| entries.collect::<io::Result<Vec<_>>>());
            let entries = match entries {
                Ok(entries) => entries,
                Err(failure) => {
                    error |= failure.kind() != io::ErrorKind::NotFound;
                    continue;
                }
            };
            for entry in entries {
                let name = entry.file_name().to_string_lossy().into_owned();
                let path = folder.join(entry.file_name());
                let Ok(kind) = entry.file_type() else {
                    error = true;
                    continue;
                };
                // Links are never followed here.
                if kind.is_dir() {
                    folders.push(path);
                    continue;
                }
                if !kind.is_file() {
                    continue;
                }
                let Some(id) = name.strip_suffix(".json") else {
                    continue;
                };
                let known = seen.contains(&format!("opencode:{id}"));
                if found && known {
                    continue;
                }
                let info = match fs::symlink_metadata(&path) {
                    Ok(info) => info,
                    Err(failure) => {
                        error |= failure.kind() != io::ErrorKind::NotFound;
                        continue;
                    }
                };
                // A message cannot be newer than its file.
                let skip = known
                    || info.modified().is_ok_and(|at| {
                        super::reader::mtime_ms(&info) < since as f64 && at >= UNIX_EPOCH
                    });
                if found && skip {
                    continue;
                }
                found = true;
                if skip {
                    continue;
                }
                let mut file = File {
                    path: path.to_string_lossy().into_owned(),
                    records: Vec::new(),
                };
                match fs::read(&path) {
                    Ok(bytes) => {
                        let source = String::from_utf8_lossy(&bytes);
                        if let Some(record) = message(&source, Some(id), None, None) {
                            append(&mut seen, &mut file.records, &record, since);
                        }
                    }
                    Err(failure) => error |= failure.kind() != io::ErrorKind::NotFound,
                }
                files.push(file);
            }
        }
        if !error {
            let prefix = Path::new(root);
            let before = self.databases.len();
            self.databases.retain(|path, _| {
                let held = Path::new(path);
                held.parent() != Some(prefix)
                    || !held
                        .file_name()
                        .is_some_and(|name| database_name(&name.to_string_lossy()))
                    || paths.contains(path)
            });
            changed |= self.databases.len() != before;
        }
        self.dirty |= changed;
        let missing = !found && !error;
        if error {
            // A kept answer would report this folder as fine.
            self.roots.remove(root);
        } else {
            let keep_wider = !changed
                && files.len() == paths.len()
                && self.roots.get(root).is_some_and(|held| {
                    held.covered_since < since
                        && held.files.len() == files.len()
                        && files.iter().zip(&held.files).all(|(a, b)| a.path == b.path)
                });
            let held = keep_wider.then(|| self.roots.remove(root)).flatten();
            let (covered_since, kept) = held.map_or((since, files.clone()), |held| {
                (held.covered_since, held.files)
            });
            self.roots.insert(
                root.to_string(),
                Root {
                    scanned_at: super::rates::now_ms(),
                    covered_since,
                    files: kept,
                    missing,
                },
            );
        }
        (files, missing, error)
    }

    /// What the saved databases of a folder say, when they cover the window.
    fn snapshot_answer(&self, root: &str, since: i64) -> Option<Source> {
        let mut found = Vec::new();
        for (path, snapshot) in &self.databases {
            let held = Path::new(path);
            if held.parent() != Some(Path::new(root)) {
                continue;
            }
            let Some(name) = held.file_name().map(|name| name.to_string_lossy()) else {
                continue;
            };
            if !database_name(&name) {
                continue;
            }
            if snapshot.covered_since > since {
                return None;
            }
            found.push((name.into_owned(), path, snapshot));
        }
        found.sort_by(|a, b| database_order(&a.0, &b.0));
        let mut seen = HashSet::new();
        let files: Vec<File> = found
            .iter()
            .map(|(_, path, snapshot)| File {
                path: (*path).clone(),
                records: snapshot
                    .records
                    .iter()
                    .filter(|record| {
                        record.timestamp_ms >= since
                            && record
                                .dedupe_key
                                .as_ref()
                                .is_none_or(|key| seen.insert(key.clone()))
                    })
                    .cloned()
                    .collect(),
            })
            .collect();
        files
            .iter()
            .any(|file| !file.records.is_empty())
            .then(|| Source {
                dir: root.into(),
                files: Some(files),
                partial: found
                    .iter()
                    .any(|(_, _, snapshot)| snapshot.missing_tables)
                    .then_some(UNREADABLE),
                refreshing: true,
            })
    }

    /// One data folder, from a recent scan, the saved databases or the disk.
    pub(super) fn scan(
        &mut self,
        state_dir: &Path,
        root: &str,
        since: i64,
        retention_cutoff: i64,
        from_memory: bool,
        max_stale: Option<i64>,
    ) -> Source {
        self.load(state_dir);
        let within = |files: &[File]| {
            files
                .iter()
                .map(|file| File {
                    path: file.path.clone(),
                    records: file
                        .records
                        .iter()
                        .filter(|record| record.timestamp_ms >= since)
                        .cloned()
                        .collect(),
                })
                .collect::<Vec<_>>()
        };
        if let Some(held) = self.roots.get(root)
            && held.covered_since <= since
        {
            let recent =
                max_stale.is_some_and(|stale| super::rates::now_ms() - held.scanned_at <= stale);
            if recent || from_memory {
                return Source {
                    dir: root.into(),
                    files: (!held.missing).then(|| within(&held.files)),
                    partial: None,
                    refreshing: !recent,
                };
            }
        }
        if from_memory
            && self
                .roots
                .get(root)
                .is_none_or(|held| held.covered_since > since)
            && let Some(source) = self.snapshot_answer(root, since)
        {
            return source;
        }
        let (files, missing, error) = self.read_root(root, since, retention_cutoff);
        Source {
            dir: root.into(),
            files: (!missing || error).then_some(files),
            partial: error.then_some(UNREADABLE),
            refreshing: false,
        }
    }

    fn load(&mut self, state_dir: &Path) {
        if self.loaded {
            return;
        }
        self.loaded = true;
        let Some(document) = fs::read(state_dir.join(CACHE_FILE))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        else {
            return;
        };
        for (path, snapshot) in decode(&document) {
            self.databases.entry(path).or_insert(snapshot);
        }
    }

    pub(super) fn persist(&mut self, state_dir: &Path) {
        if !self.dirty {
            return;
        }
        self.dirty = false;
        if write_atomic(
            &state_dir.join(CACHE_FILE),
            encode(&self.databases).as_bytes(),
        )
        .is_err()
        {
            self.dirty = true;
        }
    }
}

fn encode(databases: &IndexMap<String, Snapshot>) -> String {
    let mut strings: indexmap::IndexSet<String> = indexmap::IndexSet::new();
    let mut intern = |value: &str| strings.insert_full(value.to_string()).0;
    let mut out = Map::new();
    for (path, snapshot) in databases {
        let rows: Vec<Value> = snapshot
            .records
            .iter()
            .map(|record| {
                let totals = &record.totals;
                json!([
                    record.timestamp_ms,
                    intern(&record.model),
                    record.rate_model.as_deref().map(&mut intern),
                    intern(&record.session_id),
                    totals.uncached_input,
                    totals.cached_input,
                    totals.cache_creation,
                    totals.output,
                    totals.reasoning,
                    record.reported_cost.map_or(Value::Null, number),
                    record.dedupe_key,
                ])
            })
            .collect();
        let mut entry = Map::new();
        entry.insert("s".into(), json!(snapshot.stamp));
        entry.insert("c".into(), json!(snapshot.covered_since));
        if snapshot.missing_tables {
            entry.insert("mt".into(), json!(true));
        }
        entry.insert("r".into(), Value::Array(rows));
        out.insert(path.clone(), Value::Object(entry));
    }
    json!({
        "version": CACHE_VERSION,
        "strings": strings.iter().collect::<Vec<_>>(),
        "databases": out,
    })
    .to_string()
}

fn decode(document: &Value) -> Vec<(String, Snapshot)> {
    let strings: Option<Vec<&str>> = document["strings"]
        .as_array()
        .and_then(|strings| strings.iter().map(Value::as_str).collect());
    let (Some(strings), true, Some(databases)) = (
        strings,
        document["version"] == CACHE_VERSION,
        document["databases"].as_object(),
    ) else {
        return Vec::new();
    };
    let string_at = |value: &Value| {
        value
            .as_u64()
            .and_then(|at| strings.get(at as usize).copied())
    };
    let row = |row: &Value| -> Option<Record> {
        let row = row.as_array().filter(|row| row.len() == 11)?;
        let count = |value: &Value| value.as_f64().map(|count| count.max(0.0) as u64);
        Some(Record {
            provider: "opencode",
            timestamp_ms: row[0].as_f64()? as i64,
            model: string_at(&row[1])?.into(),
            rate_model: match &row[2] {
                Value::Null => None,
                value => Some(string_at(value)?.into()),
            },
            session_id: string_at(&row[3])?.into(),
            totals: Totals {
                uncached_input: count(&row[4])?,
                cached_input: count(&row[5])?,
                cache_creation: count(&row[6])?,
                output: count(&row[7])?,
                reasoning: count(&row[8])?,
            },
            cache_creation_1h: None,
            reported_cost: match &row[9] {
                Value::Null => None,
                value => Some(value.as_f64()?),
            },
            speed: Speed::Standard,
            model_calls: None,
            unresolved_turn: None,
            dedupe_key: match &row[10] {
                Value::Null => None,
                value => Some(value.as_str()?.into()),
            },
        })
    };
    databases
        .iter()
        .filter_map(|(path, entry)| {
            Some((
                path.clone(),
                Snapshot {
                    stamp: entry["s"].as_str()?.into(),
                    covered_since: entry["c"].as_f64()? as i64,
                    missing_tables: entry["mt"] == true,
                    records: entry["r"]
                        .as_array()?
                        .iter()
                        .map(row)
                        .collect::<Option<_>>()?,
                },
            ))
        })
        .collect()
}
