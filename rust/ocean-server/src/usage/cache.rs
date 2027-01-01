//! The scan cache, in Node's file format (`usageScanCache.ts`), so history of
//! deleted transcripts carries over from one server to the other.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
};

use indexmap::{IndexMap, IndexSet};
use serde_json::{Map, Value, json};

use super::{
    aggregate::{Rollup, merge_copies, number},
    reader::{self, Format, Position},
    records::{CLAUDE_SYNTHETIC_MODEL, Record, Speed, Totals, provider_name},
};

const VERSION: u64 = 22;
const SPEED_COMPATIBLE_SINCE: u64 = 4;
pub(super) const FILE_NAME: &str = "usage-scan-cache-v22.json";

/// What one file's records say as a whole.
#[derive(Debug)]
pub(super) struct Meta {
    pub min_ms: i64,
    pub max_ms: i64,
    pub keys: Vec<String>,
    pub all_keyed: bool,
    pub repeats_a_key: bool,
    pub unresolved: bool,
    pub models: IndexSet<(String, Option<String>)>,
    pub sessions: IndexSet<String>,
}

#[derive(Debug)]
pub(super) struct CachedFile {
    /// -1 makes the next scan read the file whole.
    pub size: i64,
    pub mtime_ms: f64,
    pub provider: &'static str,
    pub records: Vec<Record>,
    pub tail: Vec<Record>,
    pub malformed: Vec<i64>,
    pub position: Position,
    meta: OnceLock<Meta>,
    pub rollups: Mutex<Vec<(String, Arc<Rollup>)>>,
}

impl CachedFile {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        size: i64,
        mtime_ms: f64,
        provider: &'static str,
        records: Vec<Record>,
        tail: Vec<Record>,
        malformed: Vec<i64>,
        position: Position,
    ) -> CachedFile {
        CachedFile {
            size,
            mtime_ms,
            provider,
            records,
            tail,
            malformed,
            position,
            meta: OnceLock::new(),
            rollups: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn all(&self) -> impl Iterator<Item = &Record> {
        self.records.iter().chain(&self.tail)
    }

    pub(super) fn meta(&self) -> &Meta {
        self.meta.get_or_init(|| {
            let mut meta = Meta {
                min_ms: i64::MAX,
                max_ms: i64::MIN,
                keys: Vec::new(),
                all_keyed: true,
                repeats_a_key: false,
                unresolved: false,
                models: IndexSet::new(),
                sessions: IndexSet::new(),
            };
            let mut keys = IndexSet::new();
            for record in self.all() {
                meta.min_ms = meta.min_ms.min(record.timestamp_ms);
                meta.max_ms = meta.max_ms.max(record.timestamp_ms);
                match &record.dedupe_key {
                    Some(key) => meta.repeats_a_key |= !keys.insert(key.clone()),
                    None => meta.all_keyed = false,
                }
                meta.unresolved |= record.unresolved_turn.is_some();
                if !record.session_id.is_empty() {
                    meta.sessions.insert(record.session_id.clone());
                }
                meta.models
                    .insert((record.model.clone(), record.rate_model.clone()));
            }
            meta.keys = keys.into_iter().collect();
            meta
        })
    }
}

/// File order carries which copy of a shared record counts.
pub(super) type ScanCache = IndexMap<String, Arc<CachedFile>>;

/// `dedupeWithinFile`.
pub(super) fn dedupe_within_file(records: Vec<Record>) -> Vec<Record> {
    let mut kept: Vec<Record> = Vec::with_capacity(records.len());
    let mut first: HashMap<String, usize> = HashMap::new();
    for record in records {
        if let Some(key) = &record.dedupe_key {
            if let Some(at) = first.get(key) {
                merge_copies(&mut kept[*at], &record);
                continue;
            }
            first.insert(key.clone(), kept.len());
        }
        kept.push(record);
    }
    kept
}

#[derive(Default)]
struct Interned(IndexSet<String>);

impl Interned {
    fn index(&mut self, value: &str) -> usize {
        match self.0.get_index_of(value) {
            Some(at) => at,
            None => self.0.insert_full(value.to_string()).0,
        }
    }
}

fn row(record: &Record, models: &mut Interned, sessions: &mut Interned) -> Value {
    let totals = &record.totals;
    let mut row = vec![
        json!(record.timestamp_ms),
        json!(models.index(&record.model)),
        json!(sessions.index(&record.session_id)),
        json!(totals.uncached_input),
        json!(totals.cached_input),
        json!(totals.cache_creation),
        json!(totals.output),
        json!(totals.reasoning),
        json!(record.dedupe_key),
        record.reported_cost.map_or(Value::Null, number),
        json!(Speed::ALL.iter().position(|speed| *speed == record.speed)),
        record
            .rate_model
            .as_deref()
            .map_or(Value::Null, |model| json!(models.index(model))),
    ];
    let turn = json!(record.unresolved_turn);
    if let Some(calls) = record.model_calls.filter(|calls| *calls > 1) {
        row.extend([
            turn,
            json!(record.cache_creation_1h.unwrap_or(0)),
            json!(calls),
        ]);
    } else if let Some(one_hour) = record.cache_creation_1h {
        row.extend([turn, json!(one_hour)]);
    } else if record.unresolved_turn.is_some() {
        row.push(turn);
    }
    Value::Array(row)
}

/// The snapshot document. `extra` holds the fields kept beside the files.
pub(super) fn encode(cache: &ScanCache, mut extra: Map<String, Value>) -> String {
    let mut models = Interned::default();
    let mut sessions = Interned::default();
    let mut out = String::from("{\"files\":{");
    for (at, (path, file)) in cache.iter().enumerate() {
        let mut entry = Map::new();
        entry.insert("s".into(), json!(file.size));
        entry.insert("m".into(), number(file.mtime_ms));
        entry.insert("p".into(), json!(file.provider));
        let mut rows = |records: &[Record]| -> Value {
            records
                .iter()
                .map(|record| row(record, &mut models, &mut sessions))
                .collect()
        };
        entry.insert("r".into(), rows(&file.records));
        entry.insert("t".into(), rows(&file.tail));
        entry.insert("mr".into(), json!(file.malformed.len()));
        if !file.malformed.is_empty() {
            entry.insert("mt".into(), json!(file.malformed));
        }
        if let Some(id) = &file.position.file_id {
            entry.insert("fi".into(), json!(id));
        }
        entry.insert("o".into(), json!(file.position.resume_offset));
        entry.insert("gl".into(), json!(file.position.guard_length));
        entry.insert("gh".into(), json!(file.position.guard_hash));
        entry.insert("cs".into(), file.position.state.clone());
        if at > 0 {
            out.push(',');
        }
        out.push_str(&json!(path).to_string());
        out.push(':');
        out.push_str(&Value::Object(entry).to_string());
    }
    extra.insert("version".into(), json!(VERSION));
    extra.insert("grokTurnFallback".into(), json!(true));
    extra.insert("piCacheWrite1h".into(), json!(true));
    extra.insert("models".into(), json!(models.0.iter().collect::<Vec<_>>()));
    extra.insert(
        "sessions".into(),
        json!(sessions.0.iter().collect::<Vec<_>>()),
    );
    let tail = Value::Object(extra).to_string();
    out.push_str("},");
    out.push_str(&tail[1..]);
    out
}

fn texts(value: &Value) -> Option<Vec<&str>> {
    value.as_array()?.iter().map(Value::as_str).collect()
}

fn count(value: &Value) -> Option<u64> {
    value
        .as_f64()
        .filter(|number| number.is_finite())
        .map(|number| number.max(0.0) as u64)
}

struct Tables<'a> {
    models: Vec<&'a str>,
    sessions: Vec<&'a str>,
    version: u64,
}

/// One saved row, `None` when the entry it belongs to is damaged.
fn record(row: &Value, provider: &'static str, tables: &Tables<'_>) -> Option<Option<Record>> {
    let row = row.as_array().filter(|row| row.len() >= 11)?;
    let timestamp_ms = row[0].as_f64().filter(|at| at.is_finite())? as i64;
    let model_at = |value: &Value| {
        value
            .as_u64()
            .and_then(|at| tables.models.get(at as usize).copied())
    };
    let model = model_at(&row[1])?;
    let session = row[2]
        .as_u64()
        .and_then(|at| tables.sessions.get(at as usize).copied())
        .unwrap_or_default();
    let totals = Totals {
        uncached_input: count(&row[3])?,
        cached_input: count(&row[4])?,
        cache_creation: count(&row[5])?,
        output: count(&row[6])?,
        reasoning: count(&row[7])?,
    };
    let speed = *Speed::ALL.get(row[10].as_u64()? as usize)?;
    let rate_model = match row.get(11) {
        None | Some(Value::Null) => None,
        Some(value @ Value::Number(_)) => Some(model_at(value)?),
        Some(_) => None,
    };
    let turn = match row.get(12) {
        None | Some(Value::Null) => None,
        Some(value) => Some(value.as_str()?),
    };
    let one_hour = match row.get(13) {
        None => 0,
        Some(value) => count(value)?,
    };
    let calls = match row.get(14) {
        None => 1,
        Some(value) => value.as_f64().filter(|calls| *calls >= 0.0)? as u64,
    };
    // Unchanged files never re-parse, so saved placeholders are dropped here.
    if provider == "claude" && model == CLAUDE_SYNTHETIC_MODEL {
        return Some(None);
    }
    let mut key = row[8].as_str().map(str::to_string);
    if provider == "grok" && tables.version < 17 {
        // Saved copies of moved transcripts must match the re-parsed key.
        key = key.map(|key| {
            if key.ends_with(&format!(":{model}"))
                && !key.ends_with(&format!(":{timestamp_ms}:{model}"))
            {
                format!("{}{timestamp_ms}:{model}", &key[..key.len() - model.len()])
            } else {
                key
            }
        });
    }
    Some(Some(Record {
        provider,
        timestamp_ms,
        model: model.to_string(),
        rate_model: rate_model.map(str::to_string),
        session_id: session.to_string(),
        totals,
        cache_creation_1h: (one_hour > 0).then_some(one_hour),
        reported_cost: row[9].as_f64(),
        speed,
        model_calls: (calls > 1).then_some(calls),
        unresolved_turn: turn.filter(|_| tables.version >= 7).map(str::to_string),
        dedupe_key: key,
    }))
}

fn format_of(provider: &str) -> Option<Format> {
    match provider {
        "claude" => Some(Format::Claude),
        "codex" => Some(Format::Codex),
        _ => None,
    }
}

/// The providers whose entries a file cache holds.
const CACHED: [&str; 5] = ["claude", "codex", "grok", "pi", "muse"];

fn decode_file(raw: &Value, root: &Value, tables: &Tables<'_>) -> Option<CachedFile> {
    let size = raw["s"].as_f64()? as i64;
    let mtime_ms = raw["m"].as_f64()?;
    let provider = provider_name(raw["p"].as_str()?).filter(|name| CACHED.contains(name))?;
    let (saved, saved_tail) = (raw["r"].as_array()?, raw["t"].as_array()?);
    let malformed_count = match &raw["mr"] {
        Value::Null => 0,
        value => value.as_u64()?,
    };
    let dated = match &raw["mt"] {
        Value::Null => (malformed_count == 0).then(Vec::new),
        value => Some(
            value
                .as_array()
                .filter(|list| list.len() as u64 == malformed_count)?
                .iter()
                .map(|at| at.as_f64().map(|at| at as i64))
                .collect::<Option<Vec<i64>>>()?,
        ),
    };
    // These feed byte offsets and a buffer, so anything out of range is refused.
    let offset = raw["o"].as_u64()?;
    let guard_length = raw["gl"].as_u64().filter(|gl| *gl <= 64 && *gl <= offset)?;
    let guard_hash = raw["gh"].as_f64()? as u32;
    let undated = dated.is_none();
    let format = format_of(provider);
    let version = tables.version;
    let legacy = (provider == "claude" && version < 19)
        || (provider == "grok" && (version < 21 || root["grokTurnFallback"] != true))
        || (provider == "pi" && root["piCacheWrite1h"] != true)
        || (format == Some(Format::Codex)
            && (version < 14 || (version < 15 && malformed_count > 0)));
    // A damaged state would attach new usage to the wrong model.
    if !legacy && !format.is_none_or(|format| reader::valid_state(format, &raw["cs"])) {
        return None;
    }
    // Before version 16 a Codex baseline may lack its time, so a grown file is
    // read whole.
    let resumable = !legacy && !undated && !(provider == "codex" && version < 16);
    let rows = |rows: &[Value]| -> Option<Vec<Record>> {
        let mut records = Vec::with_capacity(rows.len());
        for row in rows {
            records.extend(record(row, provider, tables)?);
        }
        Some(records)
    };
    Some(CachedFile::new(
        if legacy || undated { -1 } else { size },
        mtime_ms,
        provider,
        rows(saved)?,
        rows(saved_tail)?,
        dated.unwrap_or_default(),
        if resumable {
            Position {
                file_id: raw["fi"].as_str().map(str::to_string),
                resume_offset: offset,
                guard_length,
                guard_hash,
                state: raw["cs"].clone(),
            }
        } else {
            Position {
                file_id: None,
                resume_offset: 0,
                guard_length: 0,
                guard_hash: 0,
                state: Value::Null,
            }
        },
    ))
}

/// The entries of a saved document that can be trusted.
pub(super) fn decode(document: &Value) -> ScanCache {
    let mut cache = ScanCache::new();
    let Some(version) = document["version"].as_u64() else {
        return cache;
    };
    if !(SPEED_COMPATIBLE_SINCE..=VERSION).contains(&version) {
        return cache;
    }
    let (Some(models), Some(sessions), Some(files)) = (
        texts(&document["models"]),
        texts(&document["sessions"]),
        document["files"].as_object(),
    ) else {
        return cache;
    };
    let tables = Tables {
        models,
        sessions,
        version,
    };
    for (path, raw) in files {
        if let Some(file) = decode_file(raw, document, &tables) {
            cache.insert(path.clone(), Arc::new(file));
        }
    }
    cache
}

/// The paths a saved order names, applied over a base and its changes.
pub(super) fn restore_order(
    overlaid: &ScanCache,
    base: &[String],
    patch_paths: &[String],
    order: &Value,
) -> Option<ScanCache> {
    let ranges = order.as_array()?;
    let known: std::collections::HashSet<&String> = base.iter().collect();
    let ordered: Vec<&String> = base
        .iter()
        .chain(patch_paths.iter().filter(|path| !known.contains(path)))
        .collect();
    let mut restored = ScanCache::new();
    for range in ranges {
        let (start, count) = (range[0].as_u64()? as usize, range[1].as_u64()? as usize);
        if count == 0 || start + count > ordered.len() {
            return None;
        }
        for path in &ordered[start..start + count] {
            if let Some(file) = overlaid.get(*path) {
                restored.insert((*path).clone(), Arc::clone(file));
            }
        }
    }
    Some(restored)
}
