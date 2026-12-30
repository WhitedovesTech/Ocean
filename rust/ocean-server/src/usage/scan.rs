//! Reading the transcripts and summing them: the scan cache, which folders a
//! scan has covered, and `scanSummary`.

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{Arc, atomic::Ordering},
};

use indexmap::{IndexMap, IndexSet};
use serde_json::{Map, Value, json};

use super::{
    CONTRACT_VERSION, Failure, PERSISTED_SUMMARY_LIMIT, Persisted, SUMMARY_CACHE_CAPACITY,
    UsageService,
    aggregate::{self, Aggregator, Days, Filter, Pricing, Window},
    antigravity,
    cache::{self, CachedFile, ScanCache},
    invalid, iso, lock, object, opencode, persisted_key, pricing,
    rates::now_ms,
    reader::{self, Format, Listed},
    records::{Record, parse_instant},
    remember, revision,
    sources::{self, Access, READERS},
    write_atomic,
};

/// Includes writes just before midnight on the window's first day.
const MTIME_SLACK_MS: i64 = 36 * 60 * 60 * 1000;
const DAY_MS: i64 = 24 * 60 * 60 * 1000;

/// One `server.getUsageSummary` input.
pub(super) struct Request {
    input: Value,
    since_day: String,
    until_day: String,
    time_zone: String,
    hours: Option<(i64, i64)>,
    since_day_ms: i64,
    filter: Option<Filter>,
    max_stale: Option<i64>,
}

impl Request {
    pub(super) fn read(input: &Value, filter: Option<Filter>) -> Result<Request, Failure> {
        let text = |name: &str| input[name].as_str().unwrap_or_default().to_string();
        let (since_day, until_day) = (text("sinceDay"), text("untilDay"));
        if since_day > until_day {
            return Err(invalid(format!(
                "sinceDay '{since_day}' is after untilDay '{until_day}'"
            )));
        }
        let mut hours = None;
        if input["resolution"] == "hour" {
            let instant = |name: &str| input[name].as_str().and_then(parse_instant);
            let (Some(since), Some(until)) = (instant("sinceTime"), instant("untilTime")) else {
                return Err(invalid(
                    "Hourly usage requires valid sinceTime and untilTime instants",
                ));
            };
            if until <= since || until - since > DAY_MS {
                return Err(invalid(
                    "Hourly usage window must be greater than zero and at most 24 hours",
                ));
            }
            hours = Some((since, until));
        }
        let Some(since_day_ms) = parse_instant(&format!("{since_day}T00:00:00Z")) else {
            return Err(invalid(format!(
                "sinceDay '{since_day}' is not a valid date"
            )));
        };
        Ok(Request {
            max_stale: input["maxStaleMs"].as_i64().filter(|stale| *stale > 0),
            time_zone: text("timeZone"),
            input: input.clone(),
            since_day,
            until_day,
            hours,
            since_day_ms,
            filter,
        })
    }

    fn daily(&self) -> bool {
        self.input["resolution"] != "hour"
    }
}

#[derive(Debug, Clone)]
struct Source {
    provider: &'static str,
    format: Format,
    dir: String,
    volume_id: String,
    roots: Vec<String>,
    physical_id: Option<String>,
}

struct Seen {
    path: String,
    file: Option<Arc<CachedFile>>,
    records: Vec<Record>,
    malformed: Vec<i64>,
}

#[derive(Default)]
struct Scanned {
    provider: &'static str,
    dir: String,
    volume_id: String,
    roots: Vec<String>,
    physical_id: Option<String>,
    partial: Option<String>,
    /// `None` when there is no transcript folder here.
    files: Option<Vec<Seen>>,
    walked: Option<Vec<String>>,
    /// A kept answer that is being read again.
    refreshing: bool,
}

#[derive(Debug, Clone, PartialEq)]
struct CachedSource {
    dir: String,
    volume_id: String,
    roots: Option<Vec<(String, String)>>,
}

#[derive(Default)]
pub(super) struct Scan {
    files: ScanCache,
    version: u64,
    persisted_version: Option<u64>,
    dirty: bool,
    changed: bool,
    loaded: bool,
    key_counts: HashMap<String, u32>,
    sources: IndexMap<String, CachedSource>,
    /// The earliest window start a whole scan read each folder from.
    covered: IndexMap<String, i64>,
    /// Recent whole scans per folder: when, and from how far back.
    full_scans: HashMap<String, Vec<(i64, i64)>>,
    physical_ids: HashMap<String, String>,
    opencode: opencode::Reader,
    antigravity: antigravity::Reader,
    /// When the database readers last read everything.
    databases_fresh_at: i64,
}

fn within(file: &str, directory: &str) -> bool {
    let mut file = Path::new(file).components();
    Path::new(directory).components().all(|part| {
        file.next().is_some_and(|other| {
            if cfg!(windows) {
                other.as_os_str().eq_ignore_ascii_case(part.as_os_str())
            } else {
                other == part
            }
        })
    })
}

fn coverage_key(source: &Source) -> String {
    if source.roots.len() == 1 && source.roots[0] == source.dir {
        format!("{}\0{}", source.provider, source.dir)
    } else {
        format!(
            "{}\0{}\0{}",
            source.provider,
            source.dir,
            source.roots.join("\0")
        )
    }
}

fn identity(record: &Record) -> String {
    let totals = &record.totals;
    format!(
        "{:?}",
        (
            record.timestamp_ms,
            record.provider,
            &record.session_id,
            &record.model,
            &record.rate_model,
            [
                totals.uncached_input,
                totals.cached_input,
                totals.cache_creation,
                totals.output,
                totals.reasoning,
            ],
            record.reported_cost.map(f64::to_bits),
            &record.dedupe_key,
        )
    )
}

/// Takes a tier worked out before onto the same request read again.
fn keep_tier(record: &mut Record, saved: &Record) {
    if record.unresolved_turn.is_some() && saved.unresolved_turn.is_none() {
        record.speed = saved.speed;
        record.unresolved_turn = None;
    }
}

impl Scan {
    pub(super) fn version(&self) -> u64 {
        self.version
    }

    /// Whether what is in memory is what is on disk.
    pub(super) fn saved(&self) -> bool {
        !self.dirty && self.persisted_version == Some(self.version)
    }

    pub(super) fn changed_since_start(&self) -> bool {
        self.changed
    }

    fn touched(&mut self) {
        self.version += 1;
        if self.loaded {
            self.changed = true;
        }
    }

    fn count_keys(&mut self, file: &CachedFile, add: bool) {
        for key in &file.meta().keys {
            if add {
                *self.key_counts.entry(key.clone()).or_default() += 1;
            } else if let Some(count) = self.key_counts.get_mut(key) {
                *count -= 1;
                if *count == 0 {
                    self.key_counts.remove(key);
                }
            }
        }
    }

    fn set(&mut self, path: &str, file: Arc<CachedFile>) {
        if let Some(previous) = self.files.get(path).cloned() {
            self.count_keys(&previous, false);
            if previous.provider != file.provider {
                // Another provider took the path: its old one must read again.
                let prefix = format!("{}\0", previous.provider);
                self.full_scans.retain(|key, _| {
                    !key.strip_prefix(&prefix)
                        .is_some_and(|roots| roots.split('\0').any(|root| within(path, root)))
                });
            }
        }
        self.count_keys(&file, true);
        self.files.insert(path.to_string(), file);
        self.touched();
    }

    fn delete(&mut self, path: &str) -> bool {
        let Some(previous) = self.files.shift_remove(path) else {
            return false;
        };
        self.count_keys(&previous, false);
        self.touched();
        true
    }

    /// A file no other shares a key with can be summed on its own.
    fn isolated(&self, file: &CachedFile) -> bool {
        let meta = file.meta();
        file.tail.is_empty()
            && !meta.unresolved
            && !meta.repeats_a_key
            && meta
                .keys
                .iter()
                .all(|key| self.key_counts.get(key) == Some(&1))
    }

    fn cover(&mut self, source: &Source, window_start: i64) {
        let key = coverage_key(source);
        if self
            .covered
            .get(&key)
            .is_some_and(|since| *since <= window_start)
        {
            return;
        }
        self.covered.insert(key, window_start);
        self.dirty = true;
    }

    fn full_scan(&mut self, source: &Source, window_start: i64, at: i64) {
        let held = self.full_scans.entry(coverage_key(source)).or_default();
        // Drop what this scan covers again, and keep the history short.
        held.retain(|(_, start)| *start < window_start);
        if held.len() > 31 {
            held.drain(..held.len() - 31);
        }
        held.push((at, window_start));
    }

    fn fresh_scan(&self, source: &Source, window_start: i64, now: i64, stale: i64) -> Option<i64> {
        self.full_scans
            .get(&coverage_key(source))?
            .iter()
            .filter(|(at, start)| *start <= window_start && now - at <= stale)
            .map(|(at, _)| *at)
            .max()
    }

    pub(super) fn load(&mut self, state_dir: &Path) {
        if self.loaded {
            return;
        }
        let read =
            |path: PathBuf| -> Option<Value> { serde_json::from_slice(&fs::read(path).ok()?).ok() };
        let path = state_dir.join(cache::FILE_NAME);
        let mut current = false;
        let mut complete = false;
        let mut decoded = ScanCache::new();
        let mut kept: Option<Value> = None;
        if let Some(document) = read(path) {
            current = true;
            decoded = cache::decode(&document);
            let paths = |document: &Value| -> Vec<String> {
                document["files"]
                    .as_object()
                    .map(|files| files.keys().cloned().collect())
                    .unwrap_or_default()
            };
            let base = paths(&document);
            complete = base.len() == decoded.len();
            let id = document["baseId"].as_str().map(str::to_string);
            kept = Some(document);
            if let Some(id) = id
                && let Some(changes) = read(state_dir.join(format!("{}.changes", cache::FILE_NAME)))
                && changes["baseId"] == id.as_str()
            {
                let patch = cache::decode(&changes);
                let patch_paths = paths(&changes);
                complete = complete && patch_paths.len() == patch.len();
                for (path, file) in patch {
                    decoded.insert(path, file);
                }
                match changes.get("order") {
                    None => {}
                    Some(order) => {
                        match cache::restore_order(&decoded, &base, &patch_paths, order) {
                            Some(restored) => decoded = restored,
                            None => complete = false,
                        }
                    }
                }
                kept = Some(changes);
            }
        }
        for (path, file) in decoded {
            self.set(&path, file);
        }
        if current && !self.dirty {
            self.persisted_version = Some(self.version);
        }
        self.loaded = true;
        let Some(document) = kept else {
            return;
        };
        for (key, source) in document["sources"].as_object().into_iter().flatten() {
            let (Some(dir), Some(volume_id)) =
                (source["dir"].as_str(), source["volumeId"].as_str())
            else {
                continue;
            };
            let roots = source["transcriptDirs"].as_object().map(|roots| {
                roots
                    .iter()
                    .filter_map(|(root, real)| Some((root.clone(), real.as_str()?.to_string())))
                    .collect()
            });
            self.sources.insert(
                key.clone(),
                CachedSource {
                    dir: dir.into(),
                    volume_id: volume_id.into(),
                    roots,
                },
            );
        }
        // What was covered describes the saved files, so every one is needed.
        if current && complete && !self.files.is_empty() {
            for (key, since) in document["coveredSince"].as_object().into_iter().flatten() {
                if let Some(since) = since.as_f64() {
                    self.covered.insert(key.clone(), since as i64);
                }
            }
        }
    }

    pub(super) fn persist(&mut self, state_dir: &Path) {
        self.opencode.persist(state_dir);
        self.antigravity.persist(state_dir);
        if !self.dirty {
            return;
        }
        self.dirty = false;
        let version = self.version;
        let sources: Map<String, Value> = self
            .sources
            .iter()
            .map(|(key, source)| {
                let mut entry = json!({"dir": source.dir, "volumeId": source.volume_id});
                if let Some(roots) = &source.roots {
                    entry["transcriptDirs"] = Value::Object(
                        roots
                            .iter()
                            .map(|(root, real)| (root.clone(), json!(real)))
                            .collect(),
                    );
                }
                (key.clone(), entry)
            })
            .collect();
        let covered: Map<String, Value> = self
            .covered
            .iter()
            .map(|(key, since)| (key.clone(), json!(since)))
            .collect();
        let mut extra = Map::new();
        extra.insert("baseId".into(), json!(uuid::Uuid::new_v4().to_string()));
        extra.insert("sources".into(), Value::Object(sources));
        extra.insert("coveredSince".into(), Value::Object(covered));
        let contents = cache::encode(&self.files, extra);
        if write_atomic(&state_dir.join(cache::FILE_NAME), contents.as_bytes()).is_ok() {
            self.persisted_version = Some(version);
            let _ = fs::remove_file(state_dir.join(format!("{}.changes", cache::FILE_NAME)));
        } else {
            self.dirty = true;
        }
    }

    fn physical_id(&mut self, dir: &str, scope: Option<&str>) -> Option<String> {
        let scope = scope?;
        if !cfg!(windows) {
            return None;
        }
        if let Some(id) = self.physical_ids.get(dir) {
            return Some(id.clone());
        }
        let mut real = reader::real_path(Path::new(dir))
            .ok()?
            .to_string_lossy()
            .into_owned();
        if real.len() > 1 && real.as_bytes()[1] == b':' {
            real[..1].make_ascii_uppercase();
        }
        if real.ends_with('\\') {
            real.pop();
        }
        use sha2::{Digest, Sha256};
        let id = super::hex(&Sha256::digest(format!("{scope}\0{real}")))[..32].to_string();
        self.physical_ids.insert(dir.to_string(), id.clone());
        Some(id)
    }

    /// `resolveTranscriptDirs`.
    fn resolve(
        &mut self,
        settings: &Value,
        retention_cutoff: i64,
        state_dir: &Path,
        scope: Option<&str>,
    ) -> Vec<Source> {
        let mut found: Vec<Source> = Vec::new();
        let mut seen = HashSet::new();
        let mut seen_roots = HashSet::new();
        let mut by_key: HashMap<String, usize> = HashMap::new();
        let with_fallback = |target: &str, cached: Option<&str>| -> String {
            let path = Path::new(target);
            if let Ok(real) = reader::real_path(path) {
                return real.to_string_lossy().into_owned();
            }
            if let Some(cached) = cached {
                return cached.to_string();
            }
            match (path.parent(), path.file_name()) {
                (Some(parent), Some(name)) => reader::real_path(parent).map_or_else(
                    |_| target.to_string(),
                    |real| real.join(name).to_string_lossy().into_owned(),
                ),
                _ => target.to_string(),
            }
        };
        for (driver, provider, format) in READERS {
            let Some(format) = format else {
                continue;
            };
            let directories: Vec<_> = sources::instances(settings, driver, Access::Allowed)
                .into_iter()
                .flat_map(|(id, instance)| sources::directories(driver, &id, &instance, state_dir))
                .collect();
            for directory in directories {
                let source_key = format!("{provider}\0{}", directory.dir);
                let previous = self.sources.get(&source_key).cloned();
                let dir = with_fallback(&directory.dir, previous.as_ref().map(|p| p.dir.as_str()));
                let requested = match &directory.roots {
                    Some(roots) if !roots.is_empty() => roots.clone(),
                    _ => vec![directory.dir.clone()],
                };
                let mut resolved: IndexMap<String, String> = IndexMap::new();
                for root in &requested {
                    let real = if *root == directory.dir {
                        dir.clone()
                    } else {
                        let cached = previous
                            .as_ref()
                            .and_then(|p| p.roots.as_ref())
                            .and_then(|roots| roots.iter().find(|(written, _)| written == root))
                            .map(|(_, real)| real.as_str());
                        with_fallback(root, cached)
                    };
                    resolved.insert(root.clone(), real);
                }
                let roots: IndexSet<String> = resolved.values().cloned().collect();
                let current_volume = reader::volume_id(Path::new(&dir));
                let same_dir = previous.as_ref().filter(|p| p.dir == dir);
                let needs_history = same_dir.is_some_and(|p| {
                    !p.volume_id.is_empty()
                        && !current_volume.is_empty()
                        && p.volume_id != current_volume
                });
                let retained = needs_history
                    && self.files.iter().any(|(path, file)| {
                        file.provider == provider
                            && file.mtime_ms >= retention_cutoff as f64
                            && (!file.records.is_empty()
                                || !file.tail.is_empty()
                                || !file.malformed.is_empty())
                            && roots.iter().any(|root| within(path, root))
                    });
                let volume_id = match same_dir {
                    Some(p) if retained || current_volume.is_empty() => {
                        if p.volume_id.is_empty() {
                            current_volume.clone()
                        } else {
                            p.volume_id.clone()
                        }
                    }
                    _ => current_volume.clone(),
                };
                let next = CachedSource {
                    dir: dir.clone(),
                    volume_id: volume_id.clone(),
                    roots: directory.roots.as_ref().map(|_| {
                        resolved
                            .iter()
                            .map(|(root, real)| (root.clone(), real.clone()))
                            .collect()
                    }),
                };
                let sorted = |source: &CachedSource| {
                    let mut source = source.clone();
                    if let Some(roots) = &mut source.roots {
                        roots.sort();
                    }
                    source
                };
                if previous.as_ref().map(sorted) != Some(sorted(&next)) {
                    self.sources.insert(source_key, next);
                    self.dirty = true;
                }
                let key = format!("{provider}\0{dir}");
                let unique: Vec<String> = roots
                    .into_iter()
                    .filter(|root| seen_roots.insert(format!("{provider}\0{root}")))
                    .collect();
                // Homes can share an active folder yet keep separate archives.
                if let Some(at) = by_key.get(&key) {
                    found[*at].roots.extend(unique);
                    continue;
                }
                if unique.is_empty() || !seen.insert(key.clone()) {
                    continue;
                }
                let physical_id = self.physical_id(&dir, scope);
                by_key.insert(key, found.len());
                found.push(Source {
                    provider,
                    format,
                    dir,
                    volume_id,
                    roots: unique,
                    physical_id,
                });
            }
        }
        found
    }

    /// The records of one file, from the cache when nothing changed.
    fn read_file(&mut self, path: &str, listed: Listed, source: &Source) -> (Seen, bool) {
        let cached = self.files.get(path).cloned();
        let size = listed.size as i64;
        if let Some(file) = &cached
            && file.size == size
            && file.mtime_ms == listed.mtime_ms
            && file.provider == source.provider
        {
            return (
                Seen {
                    path: path.into(),
                    records: file.all().cloned().collect(),
                    malformed: file.malformed.clone(),
                    file: cached,
                },
                false,
            );
        }
        let same = cached
            .as_ref()
            .filter(|file| file.provider == source.provider);
        // Only a grown file continues; anything else was rewritten.
        let resume = same
            .filter(|file| size > file.size)
            .map(|file| file.position.clone());
        let Some(mut parsed) = reader::read(path, source.format, resume.as_ref()) else {
            return (
                Seen {
                    path: path.into(),
                    records: same.map_or_else(Vec::new, |f| f.all().cloned().collect()),
                    malformed: same.map_or_else(Vec::new, |f| f.malformed.clone()),
                    file: None,
                },
                true,
            );
        };
        if !parsed.resumed
            && let Some(file) = same
        {
            // A whole re-read gives saved requests unresolved again.
            let mut saved: HashMap<_, std::collections::VecDeque<&Record>> = HashMap::new();
            for record in file.all() {
                saved.entry(identity(record)).or_default().push_back(record);
            }
            for record in parsed.records.iter_mut().chain(&mut parsed.tail) {
                let found = saved
                    .get_mut(&identity(record))
                    .and_then(|held| held.pop_front());
                if let Some(found) = found {
                    keep_tier(record, found);
                }
            }
        }
        if parsed.resumed
            && let Some(file) = same
        {
            for (previous, record) in file
                .tail
                .iter()
                .zip(parsed.records.iter_mut().chain(&mut parsed.tail))
            {
                if identity(record) == identity(previous) {
                    keep_tier(record, previous);
                }
            }
        }
        let mut records = match (parsed.resumed, same) {
            (true, Some(file)) => file.records.clone(),
            _ => Vec::new(),
        };
        records.append(&mut parsed.records);
        let file = Arc::new(CachedFile::new(
            size,
            listed.mtime_ms,
            source.provider,
            cache::dedupe_within_file(records),
            parsed.tail,
            parsed.malformed,
            parsed.position,
        ));
        self.set(path, Arc::clone(&file));
        self.dirty = true;
        (
            Seen {
                path: path.into(),
                records: file.all().cloned().collect(),
                malformed: file.malformed.clone(),
                file: Some(file),
            },
            false,
        )
    }

    /// `scanTranscriptDir`.
    fn scan_dir(&mut self, source: &Source, window_start: i64, from_memory: bool) -> Scanned {
        let mut scanned = Scanned {
            provider: source.provider,
            dir: source.dir.clone(),
            volume_id: source.volume_id.clone(),
            roots: source.roots.clone(),
            physical_id: source.physical_id.clone(),
            ..Scanned::default()
        };
        let present: Vec<bool> = source
            .roots
            .iter()
            .map(|root| {
                !matches!(fs::metadata(root), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
            })
            .collect();
        if !present.contains(&true) {
            if !from_memory {
                self.cover(source, window_start);
                self.full_scan(source, window_start, now_ms());
            }
            return scanned;
        }
        // The saved files are added below, as for a deleted folder.
        if from_memory {
            scanned.files = Some(Vec::new());
            return scanned;
        }
        let roots: Vec<String> = source
            .roots
            .iter()
            .zip(&present)
            .filter(|(_, present)| **present)
            .map(|(root, _)| root.clone())
            .collect();
        let listing = reader::list(&roots, window_start as f64, None);
        let mut files = Vec::with_capacity(listing.files.len());
        let mut failed = Vec::new();
        for (path, listed) in &listing.files {
            let (seen, unread) = self.read_file(path, *listed, source);
            files.push(seen);
            failed.push(unread);
        }
        let live: HashSet<&str> = listing
            .files
            .iter()
            .map(|(path, _)| path.as_str())
            .collect();
        for ((path, _), unread) in listing.files.iter().zip(&failed) {
            // A readable archive replaces the original's saved records.
            if !unread
                && path.ends_with(".jsonl.zst")
                && let Some(original) = path.strip_suffix(".zst")
                && !live.contains(original)
                && self.delete(original)
            {
                self.dirty = true;
            }
        }
        let unread = listing.failed_paths + failed.iter().filter(|failed| **failed).count() as u64;
        // The first root holds what is being written now.
        let primary_missing = present.first() == Some(&false);
        if unread == 0 && !primary_missing {
            self.cover(source, window_start);
            self.full_scan(source, window_start, now_ms());
        }
        scanned.partial = if unread > 0 {
            Some(format!(
                "{unread} transcript path(s) could not be read; usage may be incomplete."
            ))
        } else if primary_missing {
            Some("Active transcript directory is missing; usage may be incomplete.".into())
        } else {
            None
        };
        scanned.files = Some(files);
        scanned.walked = Some(listing.walked);
        scanned
    }

    /// Saved files take the order an exact scan reads them in, since a shared
    /// record counts in the first.
    fn order_as_walked(&mut self, scanned: &Scanned) {
        let Some(walked) = &scanned.walked else {
            return;
        };
        let member = |path: &str, file: &CachedFile| {
            file.provider == scanned.provider && scanned.roots.iter().any(|r| within(path, r))
        };
        let saved: Vec<&String> = self.files.keys().collect();
        let members: HashSet<&str> = self
            .files
            .iter()
            .filter(|(path, file)| member(path, file))
            .map(|(path, _)| path.as_str())
            .collect();
        if members.len() < 2 {
            return;
        }
        let listed: HashSet<&str> = walked.iter().map(String::as_str).collect();
        let mut target = walked
            .iter()
            .map(String::as_str)
            .filter(|path| members.contains(path))
            .chain(
                saved
                    .iter()
                    .map(|path| path.as_str())
                    .filter(|path| members.contains(path) && !listed.contains(path)),
            );
        let ordered: Vec<String> = saved
            .iter()
            .map(|path| {
                if members.contains(path.as_str()) {
                    target.next().unwrap_or(path).to_string()
                } else {
                    (*path).clone()
                }
            })
            .collect();
        if ordered.iter().zip(&saved).all(|(a, b)| a == *b) {
            return;
        }
        let mut entries = std::mem::take(&mut self.files);
        for path in ordered {
            if let Some(file) = entries.swap_remove(&path) {
                self.files.insert(path, file);
            }
        }
        self.touched();
        self.dirty = true;
    }
}

impl UsageService {
    /// The readers that query a provider's own databases.
    fn scan_databases(
        &self,
        scan: &mut Scan,
        settings: &Value,
        (window_start, retention_cutoff): (i64, i64),
        from_memory: bool,
        max_stale: Option<i64>,
    ) -> Vec<Scanned> {
        let mut folders: IndexSet<String> = IndexSet::new();
        for (id, instance) in sources::instances(settings, "opencode", Access::Allowed) {
            folders.extend(sources::opencode_folders(&id, &instance, &self.state_dir));
        }
        let mut scanned = Vec::new();
        let mut found: Vec<(&'static str, opencode::Source)> = folders
            .into_iter()
            .map(|folder| {
                let source = scan.opencode.scan(
                    &self.state_dir,
                    &folder,
                    window_start,
                    retention_cutoff,
                    from_memory,
                    max_stale,
                );
                ("opencode", source)
            })
            .collect();
        let allowed = sources::instances(settings, "antigravity", Access::Allowed);
        // With nothing allowed, not even Ocean's own profiles are read.
        if !allowed.is_empty() {
            let mut roots = Vec::new();
            for (id, instance) in &allowed {
                roots.extend(sources::antigravity_folders(id, instance, &self.state_dir));
            }
            let read: Vec<String> = allowed.into_iter().map(|(id, _)| id).collect();
            let unread: Vec<String> = settings["providerInstances"]
                .as_object()
                .into_iter()
                .flatten()
                .filter(|(id, instance)| instance["driver"] == "antigravity" && !read.contains(id))
                .map(|(id, _)| id.clone())
                .collect();
            let folders = antigravity::conversation_folders(&self.state_dir, roots, &read, &unread);
            found.extend(
                scan.antigravity
                    .scan(
                        &self.state_dir,
                        &folders,
                        window_start,
                        retention_cutoff,
                        from_memory,
                        max_stale,
                    )
                    .into_iter()
                    .map(|source| ("antigravity", source)),
            );
        }
        for (provider, found) in found {
            scanned.push(Scanned {
                provider,
                volume_id: reader::volume_id(Path::new(&found.dir)),
                physical_id: scan.physical_id(&found.dir, self.host_scope.as_deref()),
                partial: found.partial.map(str::to_string),
                files: found.files.map(|files| {
                    files
                        .into_iter()
                        .map(|file| Seen {
                            path: file.path,
                            records: file.records,
                            malformed: Vec::new(),
                            file: None,
                        })
                        .collect()
                }),
                refreshing: found.refreshing,
                dir: found.dir,
                ..Scanned::default()
            });
        }
        scanned
    }

    fn access_requests(&self, settings: &Value) -> Vec<Value> {
        let mut requests = Vec::new();
        for (driver, provider, _) in READERS {
            for (id, instance) in sources::instances(settings, driver, Access::Unasked) {
                let paths: Vec<String> =
                    sources::directories(driver, &id, &instance, &self.state_dir)
                        .into_iter()
                        .flat_map(|directory| {
                            directory.roots.unwrap_or_else(|| vec![directory.dir])
                        })
                        .collect();
                requests.push(json!({
                    "instanceId": id,
                    "driver": driver,
                    "provider": provider,
                    "paths": paths,
                }));
            }
        }
        requests
    }

    /// The last saved summary, marked as being read again, for a server that
    /// has not loaded its cache yet.
    fn saved_answer(
        self: &Arc<Self>,
        request: &Request,
        settings: &Value,
        started: i64,
    ) -> Option<Value> {
        let mut summaries = lock(&self.summaries);
        self.load_saved_summaries(&mut summaries);
        let saved = &summaries
            .saved
            .get(&persisted_key(&request.input, settings))?
            .summary;
        if summaries.saved_fingerprint.is_none()
            || summaries.saved_fingerprint != self.summary_fingerprint()
        {
            return None;
        }
        let counted: HashSet<(String, String)> = saved["buckets"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|bucket| {
                let text = |name: &str| bucket[name].as_str().unwrap_or_default().to_string();
                (text("provider"), text("sourcePath"))
            })
            .collect();
        let mut marked = false;
        let mut sources = saved["sources"].clone();
        for source in sources.as_array_mut().into_iter().flatten() {
            let fingerprint = &source["fingerprint"];
            let text = |name: &str| fingerprint[name].as_str().unwrap_or_default().to_string();
            let provider = text("provider");
            if counted.contains(&(provider.clone(), text("resolvedHomePath")))
                || counted.contains(&(provider, String::new()))
            {
                marked = true;
                source["refreshing"] = json!(true);
            }
        }
        if !marked {
            return None;
        }
        let mut summary = saved.clone();
        summary["sources"] = sources;
        summary["scanDurationMs"] = json!((now_ms() - started).max(0));
        if summary["revision"].is_null() {
            let buckets = summary["buckets"].as_array().cloned().unwrap_or_default();
            summary["revision"] = json!(revision(&request.input, &buckets));
        }
        let service = Arc::clone(self);
        std::thread::spawn(move || {
            service.rates.load_saved();
            service.load_scan(&mut lock(&service.scan));
        });
        Some(summary)
    }

    fn load_scan(&self, scan: &mut Scan) {
        scan.load(&self.state_dir);
        self.scan_loaded.store(true, Ordering::SeqCst);
    }

    /// `scanSummary`. The second value says the saved files answered alone.
    pub(super) fn scan_summary(
        self: &Arc<Self>,
        request: &Request,
        settings: &Value,
        provisional: bool,
    ) -> Result<(Value, bool), Failure> {
        let started = now_ms();
        if provisional
            && request.daily()
            && !self.scan_loaded.load(Ordering::SeqCst)
            && let Some(summary) = self.saved_answer(request, settings, started)
        {
            return Ok((summary, true));
        }
        let mut scan = lock(&self.scan);
        self.load_scan(&mut scan);
        let max_stale = if provisional { None } else { request.max_stale };
        let summary_key = |rates: u64, version: u64| {
            json!([
                request.time_zone,
                request.since_day,
                request.until_day,
                request.input["resolution"].as_str().unwrap_or("day"),
                request.input["sinceTime"],
                request.input["untilTime"],
                request.input["modelFilter"],
                settings,
                rates,
                version,
            ])
            .to_string()
        };
        if let Some(stale) = max_stale {
            self.rates.load_saved();
            let key = summary_key(self.rates.version(), scan.version);
            if let Some((summary, at)) = lock(&self.summaries).recent.get(&key)
                && started - at <= stale
            {
                let mut summary = summary.clone();
                summary["scanDurationMs"] = json!(0);
                return Ok((summary, false));
            }
        }

        let window_start = request
            .hours
            .map_or(request.since_day_ms, |(since, _)| since)
            - MTIME_SLACK_MS;
        let retention_days = settings["usageHistoryRetentionDays"].as_i64();
        let retention_cutoff = retention_days.map_or(0, |days| (started - days * DAY_MS).max(0));
        let days = Days::new(&request.time_zone);
        let window = Window {
            since_day: &request.since_day,
            until_day: &request.until_day,
            hours: request.hours,
        };
        let in_window = |ms: i64| window.holds(&days, ms);
        let until_ms = parse_instant(&format!("{}T00:00:00Z", request.until_day))
            .unwrap_or(request.since_day_ms);
        let window_end = request
            .hours
            .map_or(until_ms + DAY_MS + MTIME_SLACK_MS, |(_, until)| until);

        let resolved = scan.resolve(
            settings,
            retention_cutoff,
            &self.state_dir,
            self.host_scope.as_deref(),
        );
        // A window no whole scan read would show partial totals.
        let all_roots: Vec<&String> = resolved.iter().flat_map(|source| &source.roots).collect();
        let from_memory = provisional
            && !resolved.is_empty()
            && all_roots.iter().collect::<HashSet<_>>().len() == all_roots.len()
            && resolved.iter().all(|source| {
                scan.covered
                    .get(&coverage_key(source))
                    .is_some_and(|since| *since <= window_start)
            });
        let allowed = settings["providerInstances"]
            .as_object()
            .into_iter()
            .flatten()
            .any(|(_, instance)| {
                instance["usageAccess"] == "allowed"
                    && sources::enabled(instance["driver"].as_str().unwrap_or_default(), instance)
            });
        // With nothing allowed, no history can turn up to be priced.
        let mut skips_pricing = provisional && !from_memory && !allowed;
        if !provisional {
            self.rates.ensure(false);
        } else if from_memory {
            self.rates.load_saved();
        } else if skips_pricing {
            self.rates.load_saved();
            if !self.rates.empty() {
                self.rates.ensure(false);
            }
        } else {
            self.rates.ensure(false);
        }

        let mut oldest_reused = started;
        let mut scanned = Vec::with_capacity(resolved.len());
        for source in &resolved {
            let overlaps = resolved.iter().any(|other| {
                other.provider != source.provider
                    && other.roots.iter().any(|there| {
                        source
                            .roots
                            .iter()
                            .any(|here| within(there, here) || within(here, there))
                    })
            });
            let fresh = max_stale
                .filter(|_| !provisional && !overlaps)
                .and_then(|stale| scan.fresh_scan(source, window_start, started, stale));
            if let Some(at) = fresh {
                oldest_reused = oldest_reused.min(at);
            }
            scanned.push(scan.scan_dir(source, window_start, from_memory || fresh.is_some()));
        }

        let reuse = max_stale.filter(|stale| {
            !provisional
                && scan.databases_fresh_at > 0
                && started - scan.databases_fresh_at <= *stale
        });
        if reuse.is_some() {
            oldest_reused = oldest_reused.min(scan.databases_fresh_at);
        }
        let databases = self.scan_databases(
            &mut scan,
            settings,
            (window_start, retention_cutoff),
            provisional,
            reuse,
        );
        if !provisional
            && reuse.is_none()
            && databases
                .iter()
                .all(|source| !source.refreshing && source.partial.is_none())
        {
            scan.databases_fresh_at = scan.databases_fresh_at.max(started);
        }
        scanned.extend(databases);

        let overrides = pricing::overrides(&settings["usagePriceOverrides"]);
        let aliases = aggregate::aliases(&settings["usageModelAliases"]);

        // Deleted transcripts' saved usage still counts.
        let retained_since = window_start.max(retention_cutoff) as f64;
        let mut by_dir: Vec<Vec<(Seen, bool)>> = Vec::with_capacity(scanned.len());
        for source in &mut scanned {
            let mut files = source
                .files
                .as_mut()
                .map(std::mem::take)
                .unwrap_or_default();
            let live: HashSet<&str> = files.iter().map(|file| file.path.as_str()).collect();
            let gone: Vec<Seen> = scan
                .files
                .iter()
                .filter(|(path, file)| {
                    file.provider == source.provider
                        && file.mtime_ms >= retained_since
                        && !live.contains(path.as_str())
                        && source.roots.iter().any(|root| within(path, root))
                })
                .map(|(path, file)| Seen {
                    path: path.clone(),
                    records: file.all().cloned().collect(),
                    malformed: file.malformed.clone(),
                    file: Some(Arc::clone(file)),
                })
                .collect();
            files.extend(gone);
            let mut kept = Vec::with_capacity(files.len());
            for mut file in files {
                if request.daily()
                    && let Some(cached) = &file.file
                {
                    let meta = cached.meta();
                    if meta.keys.is_empty()
                        && (meta.max_ms < window_start || meta.min_ms > window_end)
                    {
                        file.malformed.retain(|at| in_window(*at));
                        if !file.malformed.is_empty() {
                            file.records.clear();
                            file.file = None;
                            kept.push((file, true));
                        }
                        continue;
                    }
                    if scan.isolated(cached) {
                        kept.push((file, false));
                        continue;
                    }
                }
                // A keyed copy outside the window still claims its key.
                file.records
                    .retain(|record| record.dedupe_key.is_some() || in_window(record.timestamp_ms));
                file.malformed.retain(|at| in_window(*at));
                if !file.records.is_empty() || !file.malformed.is_empty() {
                    kept.push((file, true));
                }
            }
            by_dir.push(kept);
        }
        if !from_memory {
            for source in &scanned {
                scan.order_as_walked(source);
            }
        }

        // The models priced below, as the aggregator will name them.
        let mut rate_models: IndexSet<String> = IndexSet::new();
        for files in &by_dir {
            for (file, _) in files {
                for record in &file.records {
                    if record.dedupe_key.is_none() && !in_window(record.timestamp_ms) {
                        continue;
                    }
                    let alias = aliases.get(&record.model);
                    let model = alias.unwrap_or(&record.model);
                    if overrides.contains_key(model.trim()) {
                        continue;
                    }
                    let name = match alias {
                        Some(_) => model,
                        None => record.rate_model.as_ref().unwrap_or(model),
                    };
                    if !rate_models.contains(name) {
                        rate_models.insert(name.clone());
                    }
                }
            }
        }
        if skips_pricing
            && by_dir
                .iter()
                .any(|files| files.iter().any(|(file, _)| !file.records.is_empty()))
        {
            self.rates.ensure(false);
            skips_pricing = false;
        }
        // A saved answer prices with saved rates; the scan after it refetches.
        if !from_memory {
            self.refresh_for_unlisted(&rate_models);
        }
        let mut scan_version = scan.version;

        // Codex rollouts that do not name their tier: ask the chat history.
        let mut pending = Vec::new();
        if !from_memory {
            for (source, files) in scanned.iter().zip(&by_dir) {
                if source.provider != "codex" {
                    continue;
                }
                for (file, _) in files {
                    pending.extend(
                        file.records
                            .iter()
                            .filter(|record| {
                                record.unresolved_turn.is_some()
                                    && record.timestamp_ms >= window_start
                                    && record.timestamp_ms < window_end
                            })
                            .cloned(),
                    );
                }
            }
        }
        if !pending.is_empty() {
            let speeds = self.history.speeds(&pending);
            if !speeds.is_empty() {
                let apply = |record: &mut Record| -> bool {
                    let Some(speed) = record.unresolved_turn.as_ref().and_then(|turn| {
                        speeds.get(&(
                            record.session_id.clone(),
                            turn.clone(),
                            record.model.clone(),
                        ))
                    }) else {
                        return false;
                    };
                    record.speed = *speed;
                    record.unresolved_turn = None;
                    true
                };
                for files in &mut by_dir {
                    for (file, _) in files {
                        for record in &mut file.records {
                            apply(record);
                        }
                    }
                }
                let paths: Vec<String> = scan.files.keys().cloned().collect();
                for path in paths {
                    let Some(held) = scan.files.get(&path).cloned() else {
                        continue;
                    };
                    let mut records = held.records.clone();
                    let mut tail = held.tail.clone();
                    let mut changed = false;
                    for record in records.iter_mut().chain(&mut tail) {
                        changed |= apply(record);
                    }
                    if !changed {
                        continue;
                    }
                    let updated = Arc::new(CachedFile::new(
                        held.size,
                        held.mtime_ms,
                        held.provider,
                        records,
                        tail,
                        held.malformed.clone(),
                        held.position.clone(),
                    ));
                    scan.set(&path, Arc::clone(&updated));
                    scan_version += 1;
                    scan.dirty = true;
                    for files in &mut by_dir {
                        for (file, _) in files {
                            if file.file.as_ref().is_some_and(|f| Arc::ptr_eq(f, &held)) {
                                file.file = Some(Arc::clone(&updated));
                            }
                        }
                    }
                }
            }
        }

        let taken = self.rates.take();
        let pricing = || Pricing {
            rates: &taken.table,
            overrides: &overrides,
            aliases: &aliases,
            filter: request.filter.as_ref(),
        };
        let mut aggregator = Aggregator::new(pricing(), window, &days);

        // Files listed twice, and keys of files not in the cache, keep a file
        // from being summed on its own.
        let mut active: HashMap<*const CachedFile, u32> = HashMap::new();
        let mut collisions: HashSet<String> = HashSet::new();
        for files in &by_dir {
            for (file, _) in files {
                let current = scan.files.get(&file.path);
                match (&file.file, current) {
                    (Some(held), Some(current)) if Arc::ptr_eq(held, current) => {
                        *active.entry(Arc::as_ptr(held)).or_default() += 1;
                    }
                    _ => collisions.extend(
                        file.records
                            .iter()
                            .filter_map(|record| record.dedupe_key.as_ref())
                            .filter(|key| scan.key_counts.contains_key(*key))
                            .cloned(),
                    ),
                }
            }
        }
        // Codex sessions can sit in two files: a moved rollout leaves a copy.
        let mut first: HashMap<String, usize> = HashMap::new();
        let mut shared: HashSet<String> = HashSet::new();
        for (index, (file, _)) in by_dir.iter().flatten().enumerate() {
            let mut note = |session: &str| {
                if *first.entry(session.to_string()).or_insert(index) != index {
                    shared.insert(session.to_string());
                }
            };
            match &file.file {
                Some(cached) if cached.provider == "codex" => {
                    for session in &cached.meta().sessions {
                        note(session);
                    }
                }
                Some(_) => {}
                None => {
                    for record in &file.records {
                        if record.provider == "codex" && !record.session_id.is_empty() {
                            note(&record.session_id);
                        }
                    }
                }
            }
        }

        let context = request.daily().then(|| {
            json!([
                request.time_zone,
                taken.price_version,
                settings["usagePriceOverrides"],
                settings["usageModelAliases"],
                request.input["modelFilter"],
            ])
            .to_string()
        });

        let mut sources_out = Vec::new();
        for (source, files) in scanned.iter().zip(&by_dir) {
            let (mut scanned_files, mut skipped, mut malformed) = (0u64, 0u64, 0usize);
            let mut sessions: HashSet<String> = HashSet::new();
            let mut counted = false;
            for (file, pre_filtered) in files {
                let malformed_in_window = if *pre_filtered {
                    file.malformed.len()
                } else {
                    file.malformed.iter().filter(|at| in_window(**at)).count()
                };
                let rolled = context.as_ref().and_then(|context| {
                    let cached = file.file.as_ref()?;
                    let usable = active.get(&Arc::as_ptr(cached)) == Some(&1)
                        && scan.isolated(cached)
                        && !cached
                            .meta()
                            .keys
                            .iter()
                            .any(|key| collisions.contains(key))
                        && !(source.provider == "codex"
                            && cached.meta().sessions.iter().any(|id| shared.contains(id)));
                    usable.then_some((context, cached))
                });
                if let Some((context, cached)) = rolled {
                    let mut rollups = lock(&cached.rollups);
                    let rollup = match rollups.iter().find(|(key, _)| key == context) {
                        Some((_, rollup)) => Arc::clone(rollup),
                        None => {
                            let built =
                                Arc::new(aggregate::rollup(&cached.records, &pricing(), &days));
                            if rollups.len() >= 2 {
                                rollups.remove(0);
                            }
                            rollups.push((context.clone(), Arc::clone(&built)));
                            built
                        }
                    };
                    drop(rollups);
                    let relevant = !cached.meta().keys.is_empty()
                        || rollup
                            .raw_days
                            .iter()
                            .any(|day| *day >= request.since_day && *day <= request.until_day);
                    if !relevant && malformed_in_window == 0 {
                        continue;
                    }
                    malformed += malformed_in_window;
                    if !relevant {
                        skipped += 1;
                        continue;
                    }
                    scanned_files += 1;
                    counted |= aggregator.add_rollup(&rollup, &source.dir, &mut sessions);
                    continue;
                }
                let records: Vec<&Record> = file
                    .records
                    .iter()
                    .filter(|record| {
                        *pre_filtered
                            || record.dedupe_key.is_some()
                            || in_window(record.timestamp_ms)
                    })
                    .collect();
                if records.is_empty() && malformed_in_window == 0 {
                    continue;
                }
                malformed += malformed_in_window;
                if records.is_empty() {
                    skipped += 1;
                    continue;
                }
                scanned_files += 1;
                let mut occurrences: HashMap<String, u32> = HashMap::new();
                for record in records {
                    let mut moved;
                    let mut record = record;
                    if record.provider == "codex" && shared.contains(&record.session_id) {
                        // Count moved copies once, and repeats within a file.
                        let totals = &record.totals;
                        let key = json!([
                            record.provider,
                            record.session_id,
                            record.timestamp_ms,
                            record.model,
                            [
                                totals.uncached_input,
                                totals.cached_input,
                                totals.cache_creation,
                                totals.output,
                                totals.reasoning
                            ],
                        ])
                        .to_string();
                        let occurrence = occurrences.entry(key.clone()).or_default();
                        *occurrence += 1;
                        moved = record.clone();
                        moved.dedupe_key = Some(format!("{key}:{occurrence}"));
                        record = &moved;
                    }
                    if aggregator.add(record, &source.dir) {
                        counted = true;
                        if !record.session_id.is_empty() {
                            sessions.insert(record.session_id.clone());
                        }
                    }
                }
            }
            let missing = source.files.is_none();
            let mut message = source.partial.clone().or_else(|| {
                missing.then(|| "No transcript directory on this environment.".to_string())
            });
            let status = if missing && scanned_files == 0 {
                "missing"
            } else if malformed > 0 || source.partial.is_some() {
                "partial"
            } else {
                "ok"
            };
            if malformed > 0 {
                let warning = format!(
                    "{malformed} malformed or inconsistent usage record(s) were skipped; usage may be incomplete."
                );
                message = Some(match message {
                    Some(message) => format!("{message} {warning}"),
                    None => warning,
                });
            }
            let mut entry = object([
                (
                    "fingerprint",
                    Some(object([
                        ("hostId", Some(json!(self.host_id))),
                        ("provider", Some(json!(source.provider))),
                        ("resolvedHomePath", Some(json!(source.dir))),
                        ("volumeId", Some(json!(source.volume_id))),
                        (
                            "physicalSourceId",
                            source.physical_id.as_ref().map(|id| json!(id)),
                        ),
                    ])),
                ),
                ("status", Some(json!(status))),
                ("scannedFiles", Some(json!(scanned_files))),
                ("skippedFiles", Some(json!(skipped))),
                ("malformedRecords", Some(json!(malformed))),
                ("distinctSessions", Some(json!(sessions.len()))),
                ("message", Some(json!(message))),
            ]);
            // A saved answer misses what changed since, so the client asks again.
            let transcripts = matches!(source.provider, "claude" | "codex");
            if source.refreshing || (from_memory && counted && transcripts) {
                entry["refreshing"] = json!(true);
            }
            sources_out.push(entry);
        }

        if settings["usageHistoryRetentionDays"]
            == self.current_settings()["usageHistoryRetentionDays"]
        {
            let old: Vec<String> = scan
                .files
                .iter()
                .filter(|(_, file)| file.mtime_ms < retention_cutoff as f64)
                .map(|(path, _)| path.clone())
                .collect();
            let mut pruned = false;
            for path in old {
                if scan.delete(&path) {
                    pruned = true;
                    scan_version += 1;
                }
            }
            if pruned {
                scan.dirty = true;
                // Nothing before the cutoff stays covered.
                for since in scan.covered.values_mut() {
                    *since = (*since).max(retention_cutoff);
                }
                for entries in scan.full_scans.values_mut() {
                    for (_, start) in entries {
                        *start = (*start).max(retention_cutoff);
                    }
                }
            }
        }

        let buckets = aggregator.finish();
        let read_at = if oldest_reused < started {
            oldest_reused
        } else {
            now_ms()
        };
        let requests = self.access_requests(settings);
        let settled = !from_memory
            && !skips_pricing
            && scan_version == scan.version
            && requests.is_empty()
            && !sources_out
                .iter()
                .any(|source| source["status"] == "partial" || source["refreshing"] == true);
        let revision = revision(&request.input, &buckets);
        let mut summary = object([
            ("contractVersion", Some(json!(CONTRACT_VERSION))),
            ("readAt", Some(json!(iso(read_at)))),
            ("timeZone", Some(json!(request.time_zone))),
            ("sinceDay", Some(json!(request.since_day))),
            ("untilDay", Some(json!(request.until_day))),
        ]);
        summary["buckets"] = Value::Array(buckets);
        summary["sources"] = Value::Array(sources_out);
        summary["pricing"] = taken.pricing.clone();
        summary["scanDurationMs"] = json!((now_ms() - started).max(0));
        if let Some(filter) = &request.filter {
            summary["modelFilter"] = filter.to_json();
        }
        summary["accessRequests"] = Value::Array(requests);
        summary["revision"] = json!(revision);

        if settled {
            let mut summaries = lock(&self.summaries);
            remember(
                &mut summaries.recent,
                summary_key(taken.version, scan_version),
                (summary.clone(), oldest_reused),
                SUMMARY_CACHE_CAPACITY,
            );
            if request.daily() {
                remember(
                    &mut summaries.saved,
                    persisted_key(&request.input, settings),
                    Persisted {
                        summary: summary.clone(),
                        rates_version: taken.version,
                        cache_version: scan_version,
                        from_disk: false,
                    },
                    PERSISTED_SUMMARY_LIMIT,
                );
                summaries.saved_dirty = true;
            }
        }
        Ok((summary, from_memory))
    }

    /// A model released after the table was fetched would stay unpriced for a
    /// day, so meeting one fetches early, once per model.
    fn refresh_for_unlisted(&self, models: &IndexSet<String>) {
        let table = self.rates.take().table;
        let mut checked = lock(&self.unlisted);
        let unlisted: Vec<&String> = models
            .iter()
            .filter(|model| !checked.contains(*model) && pricing::unlisted(&table, model))
            .collect();
        if unlisted.is_empty() {
            return;
        }
        self.rates.ensure(true);
        // A failed fetch leaves them to be tried again.
        if self.rates.just_fetched() {
            checked.extend(unlisted.into_iter().cloned());
        }
    }
}
