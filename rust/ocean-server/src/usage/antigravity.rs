//! Antigravity's history (`antigravityUsageReader.ts` and
//! `AntigravityUsage.ts`): conversation databases holding protobuf, where one
//! request can be written several times over.

use std::{
    collections::{HashMap, HashSet},
    fs, io,
    path::{Component, Path, PathBuf},
    sync::LazyLock,
    time::Duration,
};

use indexmap::{IndexMap, IndexSet};
use ocean_git::refs::compare_names;
use ocean_providers::live::env;
use regex_lite::Regex;
use rusqlite::{Connection, OpenFlags, types::ValueRef};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::{
    opencode::{File, Source},
    reader::{self, mtime_ms},
    records::{Record, Speed, Totals},
    write_atomic,
};

const CACHE_FILE: &str = "usage-antigravity-cache-v1.json";
const CACHE_VERSION: u64 = 3;
const UNREADABLE: &str = "Some Antigravity history could not be read.";
/// The largest integer a JavaScript number holds exactly.
const SAFE: u64 = (1 << 53) - 1;

#[derive(Debug)]
struct Damaged;

enum Field<'a> {
    Number(u64),
    Bytes(&'a [u8]),
}

type Fields<'a> = HashMap<u64, Vec<Field<'a>>>;

fn varint(bytes: &[u8], at: &mut usize) -> Result<u64, Damaged> {
    let mut value = 0u64;
    for shift in (0..70).step_by(7) {
        let byte = *bytes.get(*at).ok_or(Damaged)?;
        *at += 1;
        if shift == 63 && byte > 1 {
            return Err(Damaged);
        }
        value |= u64::from(byte & 127) << shift;
        if byte < 128 {
            return Ok(value);
        }
    }
    Err(Damaged)
}

/// The numbers and byte fields of a message, those in `wanted` alone.
fn fields<'a>(bytes: &'a [u8], wanted: &[u64]) -> Result<Fields<'a>, Damaged> {
    let mut at = 0;
    let mut found = Fields::new();
    while at < bytes.len() {
        let tag = Some(varint(bytes, &mut at)?)
            .filter(|tag| *tag <= SAFE)
            .ok_or(Damaged)?;
        let (number, wire) = (tag / 8, tag % 8);
        if number == 0 {
            return Err(Damaged);
        }
        let value = match wire {
            0 => Field::Number(varint(bytes, &mut at)?),
            1 | 2 | 5 => {
                let length = match wire {
                    2 => varint(bytes, &mut at)?,
                    1 => 8,
                    _ => 4,
                };
                if length > SAFE || length > (bytes.len() - at) as u64 {
                    return Err(Damaged);
                }
                let start = at;
                at += length as usize;
                if wire != 2 {
                    continue;
                }
                Field::Bytes(&bytes[start..at])
            }
            _ => return Err(Damaged),
        };
        if wanted.contains(&number) {
            found.entry(number).or_default().push(value);
        }
    }
    Ok(found)
}

fn number_at(fields: &Fields<'_>, key: u64) -> u64 {
    match fields.get(&key).and_then(|values| values.first()) {
        Some(Field::Number(number)) if *number <= SAFE => *number,
        _ => 0,
    }
}

fn bytes_at<'a>(fields: &Fields<'a>, key: u64) -> Option<&'a [u8]> {
    match fields.get(&key).and_then(|values| values.first()) {
        Some(Field::Bytes(bytes)) => Some(bytes),
        _ => None,
    }
}

fn nested<'a>(of: &Fields<'a>, key: u64, wanted: &[u64]) -> Result<Fields<'a>, Damaged> {
    match bytes_at(of, key) {
        Some(bytes) => fields(bytes, wanted),
        None => Ok(Fields::new()),
    }
}

fn text_at(fields: &Fields<'_>, key: u64) -> Result<String, Damaged> {
    match bytes_at(fields, key) {
        Some(bytes) => Ok(std::str::from_utf8(bytes)
            .map_err(|_| Damaged)?
            .trim_start_matches('\u{feff}')
            .trim()
            .to_string()),
        None => Ok(String::new()),
    }
}

fn timestamp(fields: &Fields<'_>) -> Option<i64> {
    let seconds = number_at(fields, 1);
    (seconds > 0).then(|| seconds as i64 * 1000 + (number_at(fields, 2) / 1_000_000) as i64)
}

/// The names of models a record only numbers.
const MODEL_IDS: [(u64, &str); 56] = [
    (246, "gemini-2.5-pro"),
    (312, "gemini-2.5-flash"),
    (313, "gemini-2.5-flash-thinking"),
    (329, "gemini-2.5-flash-thinking"),
    (330, "gemini-2.5-flash-lite"),
    (281, "claude-sonnet-4"),
    (282, "claude-sonnet-4"),
    (290, "claude-opus-4"),
    (291, "claude-opus-4"),
    (333, "claude-sonnet-4-5"),
    (334, "claude-sonnet-4-5"),
    (340, "claude-haiku-4-5"),
    (341, "claude-haiku-4-5"),
    (342, "gpt-oss-120b-medium"),
    (1026, "claude-opus-4-6"),
    (1035, "claude-sonnet-4-6"),
    (1016, "gemini-3.1-pro"),
    (1036, "gemini-3.1-pro"),
    (1037, "gemini-3.1-pro"),
    (1018, "gemini-3-flash-preview"),
    (1084, "gemini-3-flash-preview"),
    (1047, "gemini-3-flash-preview"),
    (1020, "gemini-3.5-flash-medium"),
    (1021, "gemini-3.1-flash-image"),
    (1050, "gemini-3.1-flash-lite"),
    (1071, "gemini-3.6-flash-high"),
    (1072, "gemini-3.6-flash-medium"),
    (1073, "gemini-3.6-flash-low"),
    (1132, "gemini-3.5-flash-high"),
    (1133, "gemini-3.5-flash-high"),
    (1187, "gemini-3.5-flash-extra-low"),
    (1196, "gemini-3.6-flash"),
    (1266, "gemini-3.6-flash"),
    (1298, "gemini-3.7-flash-high"),
    (1299, "gemini-3.7-flash-medium"),
    (1300, "gemini-3.7-flash-low"),
    (1301, "gemini-3.7-flash-tiered"),
    (1318, "gemini-3.8-flash-high"),
    (1319, "gemini-3.8-flash-medium"),
    (1320, "gemini-3.8-flash-low"),
    (1322, "gemini-3.8-flash-tiered"),
    (1402, "claude-opus-5-5"),
    (1417, "gemini-4-argon"),
    (1418, "gemini-4-argon"),
    (1419, "gemini-4-argon"),
    (1427, "gemini-4-carbon"),
    (1437, "gemini-4-carbon"),
    (1525, "gemini-4-hydrogen"),
    (1526, "gemini-4-hydrogen"),
    (1527, "gemini-4-hydrogen"),
    (1532, "gemini-4-neon"),
    (1533, "gemini-4-neon"),
    (1537, "gemini-pro-orchestrator-neon"),
    (1667, "gemini-pro-orchestrator"),
    (1669, "gemini-4-hydrogen-orchestrator"),
    (1681, "gemini-pro-orchestrator-argon"),
];

fn known_model(id: u64) -> Option<&'static str> {
    MODEL_IDS
        .iter()
        .find(|(known, _)| *known == id)
        .map(|(_, name)| *name)
}

fn pattern(source: &str) -> Regex {
    Regex::new(source).unwrap_or_else(|error| unreachable!("{error}"))
}

static EFFORT: LazyLock<Regex> = LazyLock::new(|| {
    pattern(r"-(?:extra-low|low|medium|high|tiered|control|thinking|agent|orchestrator|trial|n|r)$")
});
static FLASH_AGENT: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"^gemini-3-flash-(?:agent(?:-[ab])?|[ab])$"));
static CONCRETE: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"^(?:gemini-[0-9]|claude-(?:sonnet|opus|haiku)-[0-9]|gpt-)"));
static BRACKETED: LazyLock<Regex> = LazyLock::new(|| pattern(r"\s*\(([^)]*)\)\s*$"));
static OLD_CLAUDE: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"^claude-([0-9]+(?:\.[0-9]+)?)-(sonnet|opus|haiku)"));

/// Effort and routing variants share the base model's price.
pub(super) fn rate_model(model: &str) -> String {
    let base = if model.starts_with("gemini-") && (model.ends_with("-b") || model.ends_with("-h")) {
        model[..model.len() - 2].to_string()
    } else {
        EFFORT.replace(model, "").into_owned()
    };
    if FLASH_AGENT.is_match(model) {
        return "gemini-3.5-flash".into();
    }
    match model {
        "gemini-3.7-flash-safety-le" => "gemini-3.7-flash".into(),
        "gemini-pro-orchestrator-neon" => "gemini-4-neon".into(),
        "gemini-pro-orchestrator-argon" | "gemini-pro-orchestrator-g1-pro" => {
            "gemini-4-argon".into()
        }
        "gemini-pro-orchestrator" => "gemini-4-carbon".into(),
        _ if base == "gemini-3-flash" => "gemini-3-flash-preview".into(),
        _ => base,
    }
}

fn model_name(name: &str) -> String {
    if name.is_empty() {
        return String::new();
    }
    let lower = name.to_lowercase();
    let bracketed = BRACKETED.replace(&lower, "-$1");
    let mut normalized = String::with_capacity(bracketed.len());
    let mut spaced = false;
    for c in bracketed.chars() {
        if c.is_whitespace() {
            if !spaced {
                normalized.push('-');
            }
            spaced = true;
        } else {
            normalized.push(c);
            spaced = false;
        }
    }
    if normalized.starts_with("claude-") {
        return OLD_CLAUDE
            .replace(&normalized, "claude-$2-$1")
            .replace('.', "-");
    }
    normalized
}

fn concrete(model: &str) -> bool {
    CONCRETE.is_match(model) && !FLASH_AGENT.is_match(model)
}

/// What the records call each model number; `None` once they disagree.
type Models = IndexMap<u64, Option<String>>;

fn remember_model(models: &mut Models, id: u64, model: Option<&str>) {
    match models.get_mut(&id) {
        None => {
            models.insert(id, model.map(str::to_string));
        }
        Some(previous) => {
            let disagrees = previous.as_deref() != model
                && match (previous.as_deref(), model) {
                    (Some(a), Some(b)) => rate_model(a) != rate_model(b),
                    _ => true,
                };
            if disagrees {
                *previous = None;
            }
        }
    }
}

/// One billed reply, as a row's usage message counts it.
struct Usage {
    model_id: u64,
    input: u64,
    output: u64,
    cache_write: u64,
    cache_read: u64,
    reasoning: u64,
    response: u64,
    ids: [String; 3],
}

struct Metadata {
    model: String,
    model_id: u64,
    timestamp: Option<i64>,
    usages: Vec<Usage>,
}

fn usage(bytes: &[u8]) -> Result<Usage, Damaged> {
    let found = fields(bytes, &[1, 2, 3, 4, 5, 7, 9, 10, 11, 12])?;
    let ids = [11, 12, 7].map(|key| text_at(&found, key));
    let [first, second, third] = ids;
    Ok(Usage {
        model_id: number_at(&found, 1),
        input: number_at(&found, 2),
        output: number_at(&found, 3),
        cache_write: number_at(&found, 4),
        cache_read: number_at(&found, 5),
        reasoning: number_at(&found, 9),
        response: number_at(&found, 10),
        ids: [first?, second?, third?],
    })
}

fn metadata(bytes: &[u8], step: bool) -> Result<Metadata, Damaged> {
    let root = fields(bytes, if step { &[1, 8, 9, 24, 28] } else { &[1] })?;
    if !step && bytes_at(&root, 1).is_none() {
        return Err(Damaged);
    }
    let data = if step {
        root
    } else {
        nested(&root, 1, &[3, 4, 9, 17, 19, 21])?
    };
    let model = if step {
        nested(&data, 24, &[1, 8, 12])?
    } else {
        Fields::new()
    };
    let model = if step { &model } else { &data };
    let primary = bytes_at(&data, if step { 9 } else { 4 })
        .map(usage)
        .transpose()?;
    let primary_id = primary.as_ref().map_or(0, |usage| usage.model_id);
    let mut usages: Vec<Usage> = primary.into_iter().collect();
    for retry in data.get(&if step { 28 } else { 17 }).into_iter().flatten() {
        let Field::Bytes(retry) = retry else {
            return Err(Damaged);
        };
        if let Some(bytes) = bytes_at(&fields(retry, &[2])?, 2) {
            usages.push(usage(bytes)?);
        }
    }
    let names = [
        model_name(&text_at(model, if step { 12 } else { 19 })?),
        model_name(&text_at(model, if step { 8 } else { 21 })?),
    ];
    let name = names
        .iter()
        .find(|name| concrete(name))
        .or_else(|| {
            names.iter().find(|name| {
                !name.is_empty() && !name.starts_with("model_") && !name.starts_with("model-")
            })
        })
        .cloned()
        .unwrap_or_default();
    let numbered = number_at(model, if step { 1 } else { 3 });
    let at = if step {
        match timestamp(&nested(&data, 8, &[1, 2])?) {
            Some(at) => Some(at),
            None => timestamp(&nested(&data, 1, &[1, 2])?),
        }
    } else {
        timestamp(&nested(&nested(&data, 9, &[4])?, 4, &[1, 2])?)
    };
    Ok(Metadata {
        model: name,
        model_id: if numbered != 0 { numbered } else { primary_id },
        timestamp: at,
        usages,
    })
}

/// A record before the copies of its request are put together.
#[derive(Debug, Clone)]
struct Candidate {
    record: Record,
    model_id: u64,
    model_quality: u64,
    keys: Vec<String>,
    timestamp_quality: u64,
}

struct Data {
    candidates: Vec<Candidate>,
    models: Models,
}

fn candidates(
    session: &str,
    generations: &[(i64, Metadata)],
    steps: &[(i64, Metadata)],
    trajectory: Option<i64>,
    fallback: i64,
) -> Vec<Candidate> {
    let by_index: HashMap<i64, &Metadata> = generations
        .iter()
        .map(|(index, entry)| (*index, entry))
        .collect();
    let mut found = Vec::new();
    for (source, entries) in [("step", steps), ("generation", generations)] {
        for (position, (index, entry)) in entries.iter().enumerate() {
            for (usage_position, usage) in entry.usages.iter().enumerate() {
                let model_id = if usage.model_id != 0 {
                    usage.model_id
                } else {
                    entry.model_id
                };
                let generation = (source == "step").then(|| by_index.get(index)).flatten();
                // A retry can use a different model than what encloses it.
                let matches = |metadata: &Metadata| model_id == 0 || metadata.model_id == model_id;
                let model = if matches(entry) && !entry.model.is_empty() {
                    entry.model.as_str()
                } else {
                    generation
                        .filter(|generation| matches(generation))
                        .map_or("", |generation| generation.model.as_str())
                };
                let output = usage.output.max(usage.reasoning + usage.response);
                let totals = Totals {
                    uncached_input: usage.input,
                    cached_input: usage.cache_read,
                    cache_creation: usage.cache_write,
                    output,
                    reasoning: output.min(usage.reasoning),
                };
                if usage.input + usage.cache_read + usage.cache_write + output == 0 {
                    continue;
                }
                let keys: Vec<String> = [11, 12, 7]
                    .iter()
                    .zip(&usage.ids)
                    .filter(|(_, id)| !id.is_empty())
                    .map(|(key, id)| format!("antigravity:{key}:{id}"))
                    .collect();
                let dedupe_key = keys.first().cloned().unwrap_or_else(|| {
                    format!("antigravity:{session}:{source}:{position}:{usage_position}")
                });
                found.push(Candidate {
                    record: Record {
                        provider: "antigravity",
                        timestamp_ms: entry.timestamp.or(trajectory).unwrap_or(fallback),
                        model: model.into(),
                        rate_model: None,
                        session_id: session.into(),
                        totals,
                        cache_creation_1h: None,
                        reported_cost: None,
                        speed: Speed::Standard,
                        model_calls: None,
                        unresolved_turn: None,
                        dedupe_key: Some(dedupe_key),
                    },
                    model_id,
                    model_quality: if concrete(model) {
                        4
                    } else {
                        u64::from(!model.is_empty())
                    },
                    keys,
                    timestamp_quality: if entry.timestamp.is_some() {
                        2
                    } else {
                        u64::from(trajectory.is_some())
                    },
                });
            }
        }
    }
    found
}

#[derive(Debug)]
struct Unreadable;

impl From<rusqlite::Error> for Unreadable {
    fn from(_: rusqlite::Error) -> Unreadable {
        Unreadable
    }
}

impl From<Damaged> for Unreadable {
    fn from(_: Damaged) -> Unreadable {
        Unreadable
    }
}

fn rows(
    connection: &Connection,
    table: &str,
    column: &str,
    step: bool,
) -> Result<Vec<(i64, Metadata)>, Unreadable> {
    let mut statement =
        connection.prepare(&format!("SELECT idx, {column} FROM {table} ORDER BY rowid"))?;
    let mut rows = statement.query([])?;
    let mut entries = Vec::new();
    while let Some(row) = rows.next()? {
        let data = match row.get_ref(1)? {
            ValueRef::Null if step => continue,
            ValueRef::Blob(data) => data,
            _ => return Err(Unreadable),
        };
        let index = match row.get_ref(0)? {
            ValueRef::Integer(index) => index,
            ValueRef::Real(index) => index as i64,
            _ => return Err(Unreadable),
        };
        entries.push((index, metadata(data, step)?));
    }
    entries.sort_by_key(|entry| entry.0);
    Ok(entries)
}

/// `None` when the database is not a conversation store.
fn read_database(path: &str, session: &str, fallback: i64) -> Result<Option<Data>, Unreadable> {
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    connection.busy_timeout(Duration::from_millis(100))?;
    let connection = connection.unchecked_transaction()?;
    let tables: HashSet<String> = connection
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")?
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    if !tables.contains("gen_metadata") && !tables.contains("steps") {
        return Ok(None);
    }
    let generations = if tables.contains("gen_metadata") {
        rows(&connection, "gen_metadata", "data", false)?
    } else {
        Vec::new()
    };
    let mut trajectory = None;
    if tables.contains("trajectory_metadata_blob") {
        let mut statement = connection.prepare("SELECT data FROM trajectory_metadata_blob")?;
        let mut found = statement.query([])?;
        while let Some(row) = found.next()? {
            if trajectory.is_some() {
                continue;
            }
            let ValueRef::Blob(data) = row.get_ref(0)? else {
                return Err(Unreadable);
            };
            trajectory = timestamp(&nested(&fields(data, &[2])?, 2, &[1, 2])?);
        }
    }
    let steps = if tables.contains("steps") {
        rows(&connection, "steps", "metadata", true)?
    } else {
        Vec::new()
    };
    let mut models = Models::new();
    for (_, entry) in generations.iter().chain(&steps) {
        if entry.model_id > 0 && concrete(&entry.model) {
            remember_model(&mut models, entry.model_id, Some(&entry.model));
        }
    }
    Ok(Some(Data {
        candidates: candidates(session, &generations, &steps, trajectory, fallback),
        models,
    }))
}

#[derive(Debug, Clone)]
struct Found {
    root: usize,
    records: Vec<Record>,
}

/// Puts together the copies of one request: any shared id joins them.
fn resolve(pending: &[(usize, &Data)]) -> Vec<Found> {
    let mut models = Models::new();
    for (_, data) in pending {
        for (id, model) in &data.models {
            remember_model(&mut models, *id, model.as_deref());
        }
    }
    struct Group {
        candidate: Candidate,
        parent: usize,
        size: usize,
        owner: usize,
        file: usize,
    }
    fn find(groups: &mut [Group], mut index: usize) -> usize {
        let mut root = index;
        while groups[root].parent != root {
            root = groups[root].parent;
        }
        while index != root {
            let parent = groups[index].parent;
            groups[index].parent = root;
            index = parent;
        }
        root
    }
    fn merge(groups: &mut [Group], left: usize, right: usize) {
        let mut a = find(groups, left);
        let mut b = find(groups, right);
        if a == b {
            return;
        }
        if groups[a].size < groups[b].size {
            std::mem::swap(&mut a, &mut b);
        }
        let (target, source) = (&groups[a], &groups[b]);
        // The earlier of the two, unless the other names the model or time better.
        let first = if target.owner < source.owner { a } else { b };
        let best_model = if source.candidate.model_quality == target.candidate.model_quality {
            first
        } else if source.candidate.model_quality > target.candidate.model_quality {
            b
        } else {
            a
        };
        let best_time = if source.candidate.timestamp_quality > target.candidate.timestamp_quality
            || (source.candidate.timestamp_quality == target.candidate.timestamp_quality
                && source.candidate.record.timestamp_ms < target.candidate.record.timestamp_ms)
        {
            b
        } else {
            a
        };
        let (x, y) = (
            target.candidate.record.totals,
            source.candidate.record.totals,
        );
        let mut record = groups[first].candidate.record.clone();
        record.model = groups[best_model].candidate.record.model.clone();
        record.timestamp_ms = groups[best_time].candidate.record.timestamp_ms;
        record.totals = Totals {
            uncached_input: x.uncached_input.max(y.uncached_input),
            cached_input: x.cached_input.max(y.cached_input),
            cache_creation: x.cache_creation.max(y.cache_creation),
            output: x.output.max(y.output),
            reasoning: x.reasoning.max(y.reasoning),
        };
        let timestamp_quality = groups[best_time].candidate.timestamp_quality;
        let model_quality = groups[best_model].candidate.model_quality;
        let owner = groups[first].owner;
        let file = groups[first].file;
        let size = groups[b].size;
        let target = &mut groups[a];
        target.candidate.record = record;
        target.candidate.timestamp_quality = timestamp_quality;
        target.candidate.model_quality = model_quality;
        target.owner = owner;
        target.file = file;
        target.size += size;
        groups[b].parent = a;
    }

    let mut files: Vec<Found> = pending
        .iter()
        .map(|(root, _)| Found {
            root: *root,
            records: Vec::new(),
        })
        .collect();
    let mut identities: HashMap<String, usize> = HashMap::new();
    let mut groups: Vec<Group> = Vec::new();
    for (file, (_, data)) in pending.iter().enumerate() {
        for candidate in &data.candidates {
            let learned = models.get(&candidate.model_id);
            let fallback = match learned {
                Some(None) => None,
                _ => known_model(candidate.model_id),
            };
            let learned = learned.and_then(|model| model.as_deref());
            let own = candidate.record.model.as_str();
            let model = [
                (candidate.model_quality == 4).then_some(own),
                learned,
                fallback,
                Some(own),
            ]
            .into_iter()
            .flatten()
            .find(|model| !model.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                if candidate.model_id > 0 {
                    format!("antigravity-model-{}", candidate.model_id)
                } else {
                    "antigravity-unknown".into()
                }
            });
            let mut entry = candidate.clone();
            entry.model_quality = if candidate.model_quality == 4 {
                4
            } else if learned.is_some() {
                3
            } else if fallback.is_some() {
                2
            } else {
                candidate.model_quality
            };
            entry.record.model = model;
            let index = groups.len();
            groups.push(Group {
                candidate: entry,
                parent: index,
                size: 1,
                owner: index,
                file,
            });
            for key in &candidate.keys {
                if let Some(existing) = identities.get(key) {
                    merge(&mut groups, index, *existing);
                }
                identities.insert(key.clone(), index);
            }
        }
    }
    for (index, group) in groups.into_iter().enumerate() {
        if group.parent != index {
            continue;
        }
        let mut record = group.candidate.record;
        let rate = rate_model(&record.model);
        if rate != record.model {
            record.rate_model = Some(rate);
        }
        files[group.file].records.push(record);
    }
    files
}

struct Entry {
    stamp: String,
    data: Option<Data>,
}

struct Resolved {
    roots: Vec<String>,
    files: Vec<Found>,
    errors: Vec<String>,
    existing: HashSet<usize>,
}

/// What one look at the folders found.
struct Seen {
    files: Vec<Found>,
    errors: Vec<String>,
    existing: HashSet<usize>,
}

#[derive(Default)]
pub(super) struct Reader {
    loaded: bool,
    databases: IndexMap<String, Entry>,
    resolved: Option<Resolved>,
    last_scanned_at: i64,
    dirty: bool,
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn real_or_same(path: &str) -> String {
    reader::real_path(Path::new(path)).map_or_else(|_| path.to_string(), |real| text(&real))
}

/// The parts of `path` below `root`, `None` when it is elsewhere.
fn below<'a>(path: &'a str, root: &str) -> Option<Vec<&'a str>> {
    let mut parts = Path::new(path).components();
    for part in Path::new(root).components() {
        let other = parts.next()?;
        let same = if cfg!(windows) {
            other.as_os_str().eq_ignore_ascii_case(part.as_os_str())
        } else {
            other == part
        };
        if !same {
            return None;
        }
    }
    Some(
        parts
            .filter_map(|part| match part {
                Component::Normal(name) => name.to_str(),
                _ => None,
            })
            .collect(),
    )
}

fn compare_parts(a: &[&str], b: &[&str]) -> std::cmp::Ordering {
    a.iter()
        .zip(b)
        .map(|(a, b)| compare_names(a, b))
        .find(|order| order.is_ne())
        .unwrap_or_else(|| a.len().cmp(&b.len()))
}

/// The folders an instance's own history can be in.
pub(super) fn data_folders(environment: &env::Environment, home: &str) -> Vec<String> {
    let listed: Vec<String> = env::lookup(environment, "ANTIGRAVITY_DATA_DIR")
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
        let gemini = Path::new(home).join(".gemini");
        let mut folders: Vec<String> = [
            "antigravity",
            "antigravity-cli",
            "antigravity-ide",
            "antigravity-backup",
        ]
        .iter()
        .map(|name| text(&gemini.join(name)))
        .collect();
        folders.push(text(&Path::new(home).join(".config").join("antigravity")));
        folders
    } else {
        listed
    };
    let mut found = IndexSet::new();
    for folder in folders {
        let written = PathBuf::from(env::expand_home(&folder, home));
        let resolved =
            std::path::absolute(&written).map_or(written, |path| path.components().collect());
        found.insert(real_or_same(&text(&resolved)));
    }
    found.into_iter().collect()
}

/// An instance's own Ocean profile.
pub(super) fn profile_folder(state_dir: &Path, instance: &str) -> PathBuf {
    state_dir
        .join("providers")
        .join("antigravity")
        .join(super::hex(&Sha256::digest(instance)))
}

/// The roots of one scan: the data folders, the instances' profiles, and the
/// profiles removed instances left, but not those of instances not allowed.
pub(super) fn conversation_folders(
    state_dir: &Path,
    mut roots: Vec<String>,
    read: &[String],
    unread: &[String],
) -> Vec<String> {
    for instance in read {
        roots.push(text(
            &profile_folder(state_dir, instance).join("antigravity-acp"),
        ));
    }
    let skipped: HashSet<PathBuf> = unread
        .iter()
        .map(|instance| profile_folder(state_dir, instance))
        .collect();
    let profiles = state_dir.join("providers").join("antigravity");
    for entry in fs::read_dir(&profiles).into_iter().flatten().flatten() {
        let folder = profiles.join(entry.file_name());
        let candidate = entry
            .file_type()
            .is_ok_and(|kind| kind.is_dir() || kind.is_symlink());
        if candidate && !skipped.contains(&folder) {
            roots.push(text(&folder.join("antigravity-acp")));
        }
    }
    let mut folders = IndexSet::new();
    for root in roots {
        let resolved = real_or_same(&root);
        let nested = Path::new(&resolved).join("conversations");
        let folder = if nested.exists() {
            text(&nested)
        } else {
            resolved
        };
        folders.insert(real_or_same(&folder));
    }
    folders.into_iter().collect()
}

struct Listed {
    root: usize,
    path: String,
    canonical: String,
}

/// Every database below a root, by name order, links left alone.
fn walk(
    folder: &Path,
    canonical: &Path,
    root: usize,
    visited: &mut HashSet<String>,
    out: &mut Vec<Listed>,
    errors: &mut Vec<String>,
) -> bool {
    let entries = fs::read_dir(folder).and_then(|entries| entries.collect::<io::Result<Vec<_>>>());
    let mut entries = match entries {
        Ok(entries) => entries,
        Err(error) => {
            if error.kind() != io::ErrorKind::NotFound {
                errors.push(text(folder));
            }
            return false;
        }
    };
    entries.sort_by(|a, b| {
        compare_names(
            &a.file_name().to_string_lossy(),
            &b.file_name().to_string_lossy(),
        )
    });
    for entry in entries {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_symlink() {
            continue;
        }
        let path = folder.join(entry.file_name());
        let next = canonical.join(entry.file_name());
        if kind.is_dir() {
            walk(&path, &next, root, visited, out, errors);
        } else if kind.is_file() && entry.file_name().to_string_lossy().ends_with(".db") {
            let next = text(&next);
            if visited.insert(next.clone()) {
                out.push(Listed {
                    root,
                    path: text(&path),
                    canonical: next,
                });
            }
        }
    }
    true
}

/// Size and times of a database and its log, with the database's own time.
fn stamp(path: &str) -> Option<(String, i64)> {
    let part = |path: &str| -> Option<(u64, String, i64)> {
        let found = fs::metadata(path).ok()?;
        #[cfg(windows)]
        let changed = fs::File::open(path)
            .ok()
            .and_then(|file| ocean_windows::change_time(&file).ok())
            .unwrap_or_default()
            .to_string();
        #[cfg(unix)]
        let changed = {
            use std::os::unix::fs::MetadataExt as _;
            format!("{}.{}", found.ctime(), found.ctime_nsec())
        };
        let modified = mtime_ms(&found);
        Some((
            found.len(),
            format!("{}:{modified}:{changed}", found.len()),
            modified as i64,
        ))
    };
    let (_, main, modified) = part(path)?;
    // Our own read leaves an empty log, which holds no commits.
    let log = part(&format!("{path}-wal"))
        .filter(|log| log.0 > 0)
        .map_or_else(|| "-".into(), |log| log.1);
    Some((format!("{main}/{log}"), modified))
}

impl Reader {
    /// The saved databases, without touching the folders.
    fn saved(&self, roots: &[String]) -> Seen {
        if let Some(resolved) = self.resolved.as_ref().filter(|r| r.roots == roots) {
            return Seen {
                files: resolved.files.clone(),
                errors: resolved.errors.clone(),
                existing: resolved.existing.clone(),
            };
        }
        let mut pending = Vec::new();
        let mut existing = HashSet::new();
        let mut visited = HashSet::new();
        for (index, root) in roots.iter().enumerate() {
            let mut held: Vec<(&String, Vec<&str>)> = self
                .databases
                .keys()
                .filter(|path| !visited.contains(*path))
                .filter_map(|path| Some((path, below(path, root)?)))
                .collect();
            // The walk's order, so ties go to the same copy.
            held.sort_by(|a, b| compare_parts(&a.1, &b.1));
            for (path, _) in held {
                visited.insert(path);
                existing.insert(index);
                if let Some(data) = self.databases.get(path).and_then(|e| e.data.as_ref()) {
                    pending.push((index, data));
                }
            }
        }
        Seen {
            files: resolve(&pending),
            errors: Vec::new(),
            existing,
        }
    }

    fn read(&mut self, roots: &[String], retention_cutoff: i64) -> Seen {
        let mut errors = Vec::new();
        let mut existing = HashSet::new();
        let mut visited = HashSet::new();
        let mut listed = Vec::new();
        for (index, root) in roots.iter().enumerate() {
            let canonical = real_or_same(root);
            if walk(
                Path::new(root),
                Path::new(&canonical),
                index,
                &mut visited,
                &mut listed,
                &mut errors,
            ) {
                existing.insert(index);
            }
        }
        // A deleted database keeps counting until none of it is retained.
        let mut retained: Vec<(usize, String)> = Vec::new();
        let gone: Vec<String> = self
            .databases
            .keys()
            .filter(|path| !visited.contains(*path))
            .cloned()
            .collect();
        for path in gone {
            let root = roots.iter().position(|root| below(&path, root).is_some());
            let counts = self.databases.get(&path).is_some_and(|entry| {
                entry.data.as_ref().is_some_and(|data| {
                    data.candidates
                        .iter()
                        .any(|c| c.record.timestamp_ms >= retention_cutoff)
                })
            });
            match root {
                Some(root) if counts => retained.push((root, path)),
                _ => {
                    self.databases.shift_remove(&path);
                    self.dirty = true;
                }
            }
        }
        let mut pending: Vec<(usize, String)> = Vec::new();
        for item in listed {
            let Some((stamp, modified)) = stamp(&item.path) else {
                errors.push(item.path);
                self.dirty |= self.databases.shift_remove(&item.canonical).is_some();
                continue;
            };
            if self
                .databases
                .get(&item.canonical)
                .is_none_or(|entry| entry.stamp != stamp)
            {
                let session = Path::new(&item.path)
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let session = session.strip_suffix(".db").unwrap_or(&session);
                match read_database(&item.path, session, modified) {
                    Ok(data) => {
                        self.databases
                            .insert(item.canonical.clone(), Entry { stamp, data });
                        self.dirty = true;
                    }
                    Err(Unreadable) => {
                        errors.push(item.path);
                        self.dirty |= self.databases.shift_remove(&item.canonical).is_some();
                        continue;
                    }
                }
            }
            pending.push((item.root, item.canonical));
        }
        if !retained.is_empty() {
            existing.extend(retained.iter().map(|(root, _)| *root));
            pending.extend(retained);
            // The order of the walk, so ties go to the same copy.
            pending.sort_by(|a, b| {
                a.0.cmp(&b.0).then_with(|| {
                    compare_parts(
                        &below(&a.1, &roots[a.0]).unwrap_or_default(),
                        &below(&b.1, &roots[b.0]).unwrap_or_default(),
                    )
                })
            });
        }
        let data: Vec<(usize, &Data)> = pending
            .iter()
            .filter_map(|(root, path)| Some((*root, self.databases.get(path)?.data.as_ref()?)))
            .collect();
        let files = resolve(&data);
        self.resolved = Some(Resolved {
            roots: roots.to_vec(),
            files: files.clone(),
            errors: errors.clone(),
            existing: existing.clone(),
        });
        Seen {
            files,
            errors,
            existing,
        }
    }

    /// One source per folder, from the saved databases, a recent scan or the
    /// disk.
    pub(super) fn scan(
        &mut self,
        state_dir: &Path,
        roots: &[String],
        since: i64,
        retention_cutoff: i64,
        from_memory: bool,
        max_stale: Option<i64>,
    ) -> Vec<Source> {
        self.load(state_dir);
        let holds = |record: &Record| since <= 0 || record.timestamp_ms >= since;
        let sources = |seen: Seen, mark: bool| -> Vec<Source> {
            roots
                .iter()
                .enumerate()
                .map(|(index, dir)| {
                    let failed = seen.errors.iter().any(|error| {
                        error.strip_prefix(dir.as_str()).is_some_and(|rest| {
                            rest.is_empty() || rest.starts_with(std::path::MAIN_SEPARATOR)
                        })
                    });
                    let files: Option<Vec<File>> =
                        (seen.existing.contains(&index) || failed).then(|| {
                            seen.files
                                .iter()
                                .filter(|file| file.root == index)
                                .enumerate()
                                .map(|(at, file)| File {
                                    path: format!("{dir}\0{at}"),
                                    records: file
                                        .records
                                        .iter()
                                        .filter(|record| holds(record))
                                        .cloned()
                                        .collect(),
                                })
                                .collect()
                        });
                    let has_records = files
                        .as_ref()
                        .is_some_and(|files| files.iter().any(|f| !f.records.is_empty()));
                    Source {
                        dir: dir.clone(),
                        files,
                        partial: failed.then_some(UNREADABLE),
                        refreshing: mark && has_records,
                    }
                })
                .collect()
        };
        let held = self.resolved.as_ref().is_some_and(|r| r.roots == roots);
        if from_memory && (held || !self.databases.is_empty()) {
            let seen = self.saved(roots);
            if seen
                .files
                .iter()
                .any(|file| file.records.iter().any(&holds))
            {
                return sources(seen, true);
            }
        }
        if max_stale.is_some_and(|stale| {
            held && self.last_scanned_at > 0
                && super::rates::now_ms() - self.last_scanned_at <= stale
        }) {
            return sources(self.saved(roots), false);
        }
        let seen = self.read(roots, retention_cutoff);
        // A partial scan is never fresh, so a locked database is tried again.
        self.last_scanned_at = if seen.errors.is_empty() {
            super::rates::now_ms()
        } else {
            0
        };
        sources(seen, false)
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
        for (path, entry) in decode(&document) {
            self.databases.insert(path, entry);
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

fn encode(databases: &IndexMap<String, Entry>) -> String {
    let mut strings: IndexSet<String> = IndexSet::new();
    let mut intern = |value: &str| strings.insert_full(value.to_string()).0;
    let mut out = Map::new();
    for (path, entry) in databases {
        let Some(data) = &entry.data else {
            out.insert(path.clone(), json!({"f": entry.stamp, "n": true}));
            continue;
        };
        let models: Vec<Value> = data
            .models
            .iter()
            .map(|(id, model)| json!([id, model.as_deref().map(&mut intern)]))
            .collect();
        let rows: Vec<Value> = data
            .candidates
            .iter()
            .map(|candidate| {
                let record = &candidate.record;
                let totals = &record.totals;
                json!([
                    record.timestamp_ms,
                    intern(&record.model),
                    intern(&record.session_id),
                    totals.uncached_input,
                    totals.cached_input,
                    totals.cache_creation,
                    totals.output,
                    totals.reasoning,
                    record.dedupe_key,
                    candidate.model_id,
                    candidate.model_quality,
                    candidate.timestamp_quality,
                    candidate.keys,
                ])
            })
            .collect();
        out.insert(
            path.clone(),
            json!({"f": entry.stamp, "m": models, "c": rows}),
        );
    }
    json!({
        "version": CACHE_VERSION,
        "strings": strings.iter().collect::<Vec<_>>(),
        "databases": out,
    })
    .to_string()
}

fn decode(document: &Value) -> Vec<(String, Entry)> {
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
    let candidate = |row: &Value| -> Option<Candidate> {
        let row = row.as_array().filter(|row| row.len() == 13)?;
        let count = |value: &Value| value.as_u64().filter(|count| *count <= SAFE);
        Some(Candidate {
            record: Record {
                provider: "antigravity",
                timestamp_ms: row[0].as_f64()? as i64,
                model: string_at(&row[1])?.into(),
                rate_model: None,
                session_id: string_at(&row[2])?.into(),
                totals: Totals {
                    uncached_input: count(&row[3])?,
                    cached_input: count(&row[4])?,
                    cache_creation: count(&row[5])?,
                    output: count(&row[6])?,
                    reasoning: count(&row[7])?,
                },
                cache_creation_1h: None,
                reported_cost: None,
                speed: Speed::Standard,
                model_calls: None,
                unresolved_turn: None,
                dedupe_key: match &row[8] {
                    Value::Null => None,
                    value => Some(value.as_str()?.into()),
                },
            },
            model_id: count(&row[9])?,
            model_quality: count(&row[10])?,
            timestamp_quality: count(&row[11])?,
            keys: row[12]
                .as_array()?
                .iter()
                .map(|key| key.as_str().map(str::to_string))
                .collect::<Option<_>>()?,
        })
    };
    let data = |entry: &Value| -> Option<Data> {
        let mut models = Models::new();
        for row in entry["m"].as_array()? {
            let row = row.as_array().filter(|row| row.len() == 2)?;
            let model = match &row[1] {
                Value::Null => None,
                value => Some(string_at(value)?.to_string()),
            };
            models.insert(row[0].as_u64()?, model);
        }
        Some(Data {
            candidates: entry["c"]
                .as_array()?
                .iter()
                .map(candidate)
                .collect::<Option<_>>()?,
            models,
        })
    };
    databases
        .iter()
        .filter_map(|(path, entry)| {
            let stamp = entry["f"].as_str()?.to_string();
            let data = if entry["n"] == true {
                None
            } else {
                Some(data(entry)?)
            };
            Some((path.clone(), Entry { stamp, data }))
        })
        .collect()
}
