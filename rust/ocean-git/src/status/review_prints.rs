//! Per-file fingerprints of a review: a client keeps a file's patch while its
//! fingerprint holds, so each one names exactly what Git diffed.

use std::{
    collections::{BTreeSet, HashMap},
    fs,
    io::Read,
    sync::Arc,
};

use sha1::{Digest as _, Sha1};
use sha2::{Digest as _, Sha256};

use super::review::{Options, review_git};
use super::review_parse::{FileStat, Numstat, RawMeta, section_names, split_patch};
use crate::win_path;

const FILE_MAX_BYTES: u64 = 128 * 1024;
const TOTAL_BYTES: u64 = 1024 * 1024;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn short_hash(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))[..16].to_string()
}

#[derive(Clone)]
enum NewContent {
    /// A blob id from `--raw`.
    Oid(String),
    /// Worktree bytes, with a path only when Git may convert them.
    Bytes {
        bytes: Arc<Vec<u8>>,
        filter_path: Option<String>,
        /// The index holds LF-only text or the empty blob.
        lf_index: bool,
    },
}

/// What one fingerprint hashed, so the patch can confirm it.
#[derive(Clone)]
pub(super) struct Content {
    meta: RawMeta,
    binary: bool,
    new: NewContent,
}

pub(super) struct Printed {
    pub files: Vec<FileStat>,
    contents: Vec<Option<Content>>,
}

#[derive(Clone)]
struct Attrs {
    encoded: String,
    filter: Option<String>,
    auto_eol: Option<bool>,
    may_convert: bool,
}

#[derive(Clone, Default)]
struct Conversion {
    digest: String,
    external_clean_filters: BTreeSet<String>,
    auto_crlf: bool,
}

type Hashed = Option<(String, Arc<Vec<u8>>)>;
/// Keyed by index file (empty for the real one) and path.
type Lookup<T> = HashMap<(String, String), Option<T>>;

#[derive(Clone, Default)]
struct IndexEntry {
    entry: String,
    lf_index: bool,
}

pub(super) struct Comparison<'a> {
    pub compares_worktree: bool,
    pub probe_eol: bool,
    pub index_file: Option<&'a str>,
}

pub(super) struct Prints {
    cwd: String,
    /// The bytes all files of one request may still hash.
    budget: u64,
    worktree: HashMap<String, Hashed>,
    links: HashMap<String, Hashed>,
    conversion: Option<Option<Conversion>>,
    attrs: Lookup<Attrs>,
    index: Lookup<IndexEntry>,
    combined: HashMap<String, String>,
}

/// The effective conversion and diff configuration, or nothing when it cannot
/// be trusted. Git diffs replaced objects under their old ids.
fn conversion_inputs(cwd: &str) -> Option<String> {
    if std::env::var_os("GIT_REPLACE_REF_BASE").is_some_and(|value| !value.is_empty()) {
        return None;
    }
    let config = review_git(
        "GitVcsDriver.getReviewDiffPreview.conversionConfig",
        cwd,
        &[
            "config",
            "--includes",
            "--null",
            "--get-regexp",
            "^(core\\.|diff\\.|filter\\.)",
        ],
        // Only `git config` honors GIT_CONFIG; `git diff` reads the whole stack.
        Options {
            allow_nonzero: true,
            max_bytes: FILE_MAX_BYTES as usize,
            remove_env: &["GIT_CONFIG"],
            ..Options::default()
        },
    )
    .ok()?;
    let replaced = review_git(
        "GitVcsDriver.getReviewDiffPreview.replaceRefs",
        cwd,
        &[
            "for-each-ref",
            "--count=1",
            "--format=%(refname)",
            "refs/replace/",
        ],
        Options::default(),
    )
    .ok()?;
    if !replaced.stdout.is_empty() {
        return None;
    }
    // Git exits 1 when no key matches, even if tracing wrote to stderr.
    (config.code == 0 || (config.code == 1 && config.stdout.is_empty()))
        .then(|| String::from_utf8_lossy(&config.stdout).into_owned())
}

/// Git's reading of a boolean.
fn git_bool(value: Option<&str>) -> bool {
    let Some(value) = value else {
        return true;
    };
    if ["true", "yes", "on"]
        .iter()
        .any(|word| value.eq_ignore_ascii_case(word))
    {
        return true;
    }
    let number = value.trim_start();
    let number = number.strip_prefix(['+', '-']).unwrap_or(number);
    let number = number
        .strip_suffix(['k', 'm', 'g', 'K', 'M', 'G'])
        .unwrap_or(number);
    let (digits, radix) = match number
        .strip_prefix("0x")
        .or_else(|| number.strip_prefix("0X"))
    {
        Some(digits) => (digits, 16),
        None if number.starts_with('0') => (number, 8),
        None => (number, 10),
    };
    !digits.is_empty()
        && digits.chars().all(|c| c.is_digit(radix))
        && digits.chars().any(|c| c != '0')
}

fn parse_conversions(stdout: &str) -> Option<Conversion> {
    if stdout.is_empty() {
        return Some(Conversion::default());
    }
    let records = stdout.strip_suffix('\0')?;
    let mut auto_crlf = false;
    let mut clean: HashMap<&str, bool> = HashMap::new();
    let mut process: HashMap<&str, bool> = HashMap::new();
    for record in records.split('\0') {
        let (key, value) = match record.split_once('\n') {
            Some((key, value)) => (key, Some(value)),
            None => (record, None),
        };
        if key == "core.autocrlf" {
            auto_crlf =
                value.is_some_and(|value| value.eq_ignore_ascii_case("input")) || git_bool(value);
        }
        let Some(rest) = key.strip_prefix("filter.") else {
            continue;
        };
        // A valueless key counts as active; an explicit empty value disables.
        let active = value.is_none_or(|value| !value.is_empty());
        if let Some(name) = rest.strip_suffix(".clean") {
            clean.insert(name, active);
        } else if let Some(name) = rest.strip_suffix(".process") {
            process.insert(name, active);
        }
    }
    Some(Conversion {
        digest: hex(&Sha256::digest(stdout.as_bytes())),
        external_clean_filters: clean
            .into_iter()
            .chain(process)
            .filter(|&(_, active)| active)
            .map(|(name, _)| name.to_string())
            .collect(),
        auto_crlf,
    })
}

fn parse_check_attr(stdout: &str, expected: &[String]) -> Option<HashMap<String, Attrs>> {
    let fields: Vec<&str> = match stdout.strip_suffix('\0') {
        Some(body) => body.split('\0').collect(),
        None if stdout.is_empty() => Vec::new(),
        None => return None,
    };
    if !fields.len().is_multiple_of(3) {
        return None;
    }
    struct Entry {
        entries: Vec<String>,
        filter: Option<String>,
        auto_eol: Option<bool>,
        may_convert: bool,
    }
    let mut by_path: HashMap<&str, Entry> = expected
        .iter()
        .map(|path| {
            let entry = Entry {
                entries: Vec::new(),
                filter: None,
                auto_eol: None,
                may_convert: false,
            };
            (path.as_str(), entry)
        })
        .collect();
    let units = |value: &str| value.encode_utf16().count();
    for record in fields.chunks(3) {
        let (path, attr, value) = (record[0], record[1], record[2]);
        let entry = by_path.get_mut(path)?;
        entry
            .entries
            .push(format!("{}:{attr}={}:{value}", units(attr), units(value)));
        if matches!(attr, "ident" | "working-tree-encoding" | "filter") {
            entry.may_convert = true;
        }
        if attr == "filter" {
            entry.filter = Some(value.to_string());
        } else if attr == "text" {
            entry.auto_eol = Some(value == "auto");
        } else if attr == "eol" || attr == "crlf" {
            entry.auto_eol.get_or_insert(false);
        }
    }
    Some(
        by_path
            .into_iter()
            .map(|(path, mut entry)| {
                entry.entries.sort();
                let attrs = Attrs {
                    encoded: entry.entries.join("\0"),
                    filter: entry.filter,
                    auto_eol: entry.auto_eol,
                    may_convert: entry.may_convert || entry.auto_eol.is_some(),
                };
                (path.to_string(), attrs)
            })
            .collect(),
    )
}

/// Index entries of hashed worktree files: automatic CRLF conversion keeps CRLF
/// when the index entry already has it.
fn read_index_entries(
    cwd: &str,
    paths: &[String],
    index_file: Option<&str>,
    eol: bool,
) -> Option<HashMap<String, IndexEntry>> {
    // ls-files takes no pathspecs on stdin, and Windows limits a command line.
    let mut chunks: Vec<Vec<String>> = Vec::new();
    let mut length = 0;
    for path in paths {
        let pathspec = format!(":(top,literal){path}");
        let units = pathspec.encode_utf16().count();
        match chunks.last_mut() {
            Some(chunk) if length + units <= 8_000 => {
                chunk.push(pathspec);
                length += units + 1;
            }
            _ => {
                chunks.push(vec![pathspec]);
                length = units;
            }
        }
    }
    let mut entries: HashMap<String, IndexEntry> = paths
        .iter()
        .map(|path| (path.clone(), IndexEntry::default()))
        .collect();
    let mut env: Vec<(&str, &str)> = Vec::new();
    if let Some(index_file) = index_file {
        env.push(("GIT_INDEX_FILE", index_file));
    }
    if eol {
        // `--eol` reads the index blob; a missing one must not be fetched.
        env.push(("GIT_NO_LAZY_FETCH", "1"));
    }
    for chunk in chunks {
        let mut args = vec!["ls-files", "--stage"];
        if eol {
            args.push("--eol");
        }
        args.extend(["-z", "--"]);
        args.extend(chunk.iter().map(String::as_str));
        let result = review_git(
            "GitVcsDriver.getReviewDiffPreview.indexEntries",
            cwd,
            &args,
            Options {
                allow_nonzero: true,
                max_bytes: super::review::METADATA_MAX_BYTES,
                env: &env,
                ..Options::default()
            },
        )
        .ok()?;
        if result.code != 0 || result.truncated {
            return None;
        }
        let stdout = String::from_utf8_lossy(&result.stdout);
        for record in stdout.split('\0').filter(|record| !record.is_empty()) {
            let tab = record.find('\t')?;
            let name = if eol {
                tab + 1 + record[tab + 1..].find('\t')? + 1
            } else {
                tab + 1
            };
            // A literal pathspec also matches entries below a folder of that name.
            let Some(current) = entries.get_mut(&record[name..]) else {
                continue;
            };
            let stage = &record[..tab];
            let regular = (stage.starts_with("100644 ") || stage.starts_with("100755 "))
                && stage.ends_with(" 0");
            let lf = record[tab + 1..].starts_with("i/lf ")
                || stage.ends_with(" e69de29bb2d1d6434b8b29ae775ad8c2e48c5391 0")
                || stage.ends_with(
                    " 473a0f4c3be8a93681a267e3b1e9a7dcda1185436fe141f7749120a303721813 0",
                );
            current.lf_index = eol && current.entry.is_empty() && regular && lf;
            current.entry.push_str(stage);
            current.entry.push(';');
        }
    }
    Some(entries)
}

/// A file's bytes, charged to the request's budget, or nothing when it has
/// grown past what it may hash. `reserved` is already taken from the budget.
fn read_bounded(path: &str, reserved: u64, budget: &mut u64) -> Option<Vec<u8>> {
    let read = || -> std::io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        fs::File::open(path)?
            .take(FILE_MAX_BYTES + 1)
            .read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    let Ok(bytes) = read() else {
        *budget += reserved;
        return None;
    };
    let length = bytes.len() as u64;
    if length <= reserved {
        *budget += reserved - length;
        return Some(bytes);
    }
    let extra = length - reserved;
    if length > FILE_MAX_BYTES || extra > *budget {
        return None;
    }
    *budget -= extra;
    Some(bytes)
}

/// The file's path inside the repository, or nothing when it leaves it.
fn repo_file(cwd: &str, path: &str) -> Option<String> {
    let full = win_path::resolve(cwd, path);
    let inside = std::path::Path::new(&full)
        .strip_prefix(win_path::resolve(cwd, "."))
        .is_ok_and(|rest| !rest.as_os_str().is_empty());
    inside.then_some(full)
}

enum Entry {
    Done,
    Resolved {
        content_tag: String,
        new: NewContent,
    },
    /// A worktree file another source already hashed, or will.
    Cached {
        full: String,
    },
    Stat {
        full: String,
        size: u64,
        regular: bool,
    },
    Hash {
        full: String,
        reserved: u64,
    },
}

struct Planned {
    entry: Entry,
    old_tag: String,
    status: String,
}

fn done() -> Planned {
    Planned {
        entry: Entry::Done,
        old_tag: String::new(),
        status: String::new(),
    }
}

impl Prints {
    /// `group` is the number of files read together.
    pub fn new(cwd: &str, group: usize) -> Self {
        Self {
            cwd: cwd.to_string(),
            budget: TOTAL_BYTES.max(group as u64 * 2 * FILE_MAX_BYTES),
            worktree: HashMap::new(),
            links: HashMap::new(),
            conversion: None,
            attrs: HashMap::new(),
            index: HashMap::new(),
            combined: HashMap::new(),
        }
    }

    pub fn unprinted(parsed: Numstat) -> Printed {
        let contents = parsed.files.iter().map(|_| None).collect();
        Printed {
            files: parsed.files,
            contents,
        }
    }

    fn inspect(&mut self, parsed: &Numstat, file: &FileStat, of: &Comparison<'_>) -> Planned {
        let Some(meta) = parsed.raw.get(&file.path) else {
            return done();
        };
        let zero = |oid: &str| !oid.is_empty() && oid.bytes().all(|b| b == b'0');
        let prefix = |oid: &str| oid.chars().take(16).collect::<String>();
        // A dirty worktree gitlink can still report a commit id, so it is read again.
        if meta.new_mode == "160000" && (of.compares_worktree || zero(&meta.new_oid)) {
            return done();
        }
        let Some(full) = repo_file(&self.cwd, &file.path) else {
            return done();
        };
        if file
            .previous_path
            .as_deref()
            .is_some_and(|previous| repo_file(&self.cwd, previous).is_none())
        {
            return done();
        }
        let planned = |entry| Planned {
            entry,
            old_tag: format!(
                "{}:{}:{}",
                meta.old_mode,
                meta.new_mode,
                prefix(&meta.old_oid)
            ),
            status: meta.status.clone(),
        };
        // Rename detection hashes an added worktree file only beside a deletion,
        // so such a file is hashed here.
        let hashes_worktree = zero(&meta.new_oid) || (of.compares_worktree && meta.status == "A");
        if meta.new_mode == "000000" || !hashes_worktree {
            return planned(Entry::Resolved {
                content_tag: prefix(&meta.new_oid),
                new: NewContent::Oid(meta.new_oid.clone()),
            });
        }
        if meta.new_mode == "120000" {
            let target = self
                .links
                .entry(full.clone())
                .or_insert_with(|| {
                    let target = fs::read_link(&full).ok()?;
                    let bytes = target.to_string_lossy().into_owned().into_bytes();
                    Some((short_hash(&bytes), Arc::new(bytes)))
                })
                .clone();
            let Some((hash, bytes)) = target else {
                return done();
            };
            return planned(Entry::Resolved {
                content_tag: format!("link-{hash}"),
                new: NewContent::Bytes {
                    bytes,
                    filter_path: None,
                    lf_index: false,
                },
            });
        }
        if self.worktree.contains_key(&full) {
            return planned(Entry::Cached { full });
        }
        match fs::metadata(&full) {
            Ok(info) => planned(Entry::Stat {
                full,
                size: info.len(),
                regular: info.is_file(),
            }),
            Err(_) => done(),
        }
    }

    fn conversion(&mut self) -> Option<Conversion> {
        self.conversion
            .get_or_insert_with(|| {
                conversion_inputs(&self.cwd).and_then(|stdout| parse_conversions(&stdout))
            })
            .clone()
    }

    /// Effective attributes of `paths`, one Git process for those not yet asked.
    fn attributes(&mut self, paths: &[String], index_file: Option<&str>) {
        let key = |path: &String| (index_file.unwrap_or_default().to_string(), path.clone());
        let missing: Vec<String> = paths
            .iter()
            .filter(|path| !self.attrs.contains_key(&key(path)))
            .cloned()
            .collect();
        if missing.is_empty() {
            return;
        }
        let mut stdin = missing.join("\0");
        stdin.push('\0');
        let mut env: Vec<(&str, &str)> = vec![("LANGUAGE", "C")];
        if let Some(index_file) = index_file {
            env.push(("GIT_INDEX_FILE", index_file));
        }
        let found = review_git(
            "GitVcsDriver.getReviewDiffPreview.attributes",
            &self.cwd,
            &["check-attr", "--all", "-z", "--stdin"],
            Options {
                allow_nonzero: true,
                max_bytes: super::review::METADATA_MAX_BYTES,
                env: &env,
                stdin: Some(stdin.as_bytes()),
                ..Options::default()
            },
        )
        .ok()
        .filter(|result| {
            let stderr = String::from_utf8_lossy(&result.stderr).to_lowercase();
            result.code == 0
                && !result.truncated
                && !stderr
                    .lines()
                    .any(|line| line.starts_with("warning: unable to access "))
        })
        .and_then(|result| parse_check_attr(&String::from_utf8_lossy(&result.stdout), &missing));
        for path in &missing {
            let attrs = found.as_ref().and_then(|found| found.get(path).cloned());
            self.attrs.insert(key(path), attrs);
        }
    }

    fn index_entries(&mut self, paths: &[String], index_file: Option<&str>) {
        let key = |path: &String| (index_file.unwrap_or_default().to_string(), path.clone());
        let missing: Vec<String> = paths
            .iter()
            .filter(|path| !self.index.contains_key(&key(path)))
            .cloned()
            .collect();
        if missing.is_empty() {
            return;
        }
        let found = read_index_entries(&self.cwd, &missing, index_file, false);
        for path in &missing {
            let entry = found.as_ref().and_then(|found| found.get(path).cloned());
            self.index.insert(key(path), entry);
        }
    }

    /// Fingerprints what `parsed` lists. A file read keeps what each one hashed.
    pub fn attach(&mut self, parsed: Numstat, of: &Comparison<'_>, read: FileRead) -> Printed {
        let mut planned: Vec<Planned> = parsed
            .files
            .iter()
            .map(|file| self.inspect(&parsed, file, of))
            .collect();

        let mut attr_paths = BTreeSet::new();
        for (file, plan) in parsed.files.iter().zip(&planned) {
            if !matches!(plan.entry, Entry::Done) {
                attr_paths.insert(file.path.clone());
                attr_paths.extend(file.previous_path.clone());
            }
        }
        // Attributes and conversion config are part of each fingerprint, so a
        // change in either reads the file again.
        let mut conversions: Vec<Option<(String, bool, bool, bool)>> =
            vec![None; parsed.files.len()];
        if !attr_paths.is_empty() {
            let attr_paths: Vec<String> = attr_paths.into_iter().collect();
            let config = self.conversion();
            self.attributes(&attr_paths, of.index_file);
            let index_key = of.index_file.unwrap_or_default().to_string();
            for (position, (file, plan)) in parsed.files.iter().zip(&planned).enumerate() {
                let Some(config) = config.as_ref() else {
                    break;
                };
                if matches!(plan.entry, Entry::Done) {
                    continue;
                }
                let of_path = |path: &str| {
                    self.attrs
                        .get(&(index_key.clone(), path.to_string()))
                        .and_then(Option::as_ref)
                };
                let Some(attrs) = of_path(&file.path) else {
                    continue;
                };
                let previous = file.previous_path.as_deref().map(of_path);
                if matches!(previous, Some(None)) {
                    continue;
                }
                // An external clean filter's script can change what it makes
                // while the bytes, attributes and config stay the same.
                if !matches!(plan.entry, Entry::Resolved { .. })
                    && attrs
                        .filter
                        .as_ref()
                        .is_some_and(|name| config.external_clean_filters.contains(name))
                {
                    continue;
                }
                let mut payload = format!("cfg:{}\0p:{}", config.digest, attrs.encoded);
                if let Some(Some(previous)) = previous {
                    payload.push_str("\0prev:");
                    payload.push_str(&previous.encoded);
                }
                conversions[position] = Some((
                    payload,
                    attrs.encoded.contains(":working-tree-encoding="),
                    attrs.auto_eol.unwrap_or(config.auto_crlf),
                    attrs.may_convert || config.auto_crlf,
                ));
            }
        }

        // The shared byte budget goes out in file order; a file past it has no
        // fingerprint rather than one from its size and time.
        let mut claimed: BTreeSet<String> = BTreeSet::new();
        for (position, plan) in planned.iter_mut().enumerate() {
            if matches!(plan.entry, Entry::Done) {
                continue;
            }
            if conversions[position].is_none() {
                plan.entry = Entry::Done;
                continue;
            }
            let Entry::Stat {
                ref full,
                size,
                regular,
            } = plan.entry
            else {
                continue;
            };
            let full = full.clone();
            plan.entry = if claimed.contains(&full) {
                Entry::Cached { full }
            } else if regular && size <= FILE_MAX_BYTES && self.budget >= size {
                self.budget -= size;
                claimed.insert(full.clone());
                Entry::Hash {
                    full,
                    reserved: size,
                }
            } else {
                Entry::Done
            };
        }
        for plan in &planned {
            if let Entry::Hash { full, reserved } = &plan.entry {
                let hashed = read_bounded(full, *reserved, &mut self.budget)
                    .map(|bytes| (short_hash(&bytes), Arc::new(bytes)));
                self.worktree.insert(full.clone(), hashed);
            }
        }
        let contents: Vec<Hashed> = planned
            .iter()
            .map(|plan| match &plan.entry {
                Entry::Hash { full, .. } | Entry::Cached { full } => {
                    self.worktree.get(full).cloned().flatten()
                }
                _ => None,
            })
            .collect();

        // Git consults the index for automatic CRLF conversion only, and a
        // working-tree encoding can bring in CR while decoding.
        let mut paths: Vec<String> = Vec::new();
        let mut probe = false;
        for (position, content) in contents.iter().enumerate() {
            let Some((_, bytes)) = content else {
                continue;
            };
            let conversion = conversions[position].as_ref();
            if !bytes.contains(&13) && !conversion.is_some_and(|c| c.1) {
                continue;
            }
            let path = &parsed.files[position].path;
            if !paths.contains(path) {
                paths.push(path.clone());
            }
            probe |= read.one_file
                && of.probe_eol
                && (read.group > 1 || planned.len() == 1)
                && !parsed.binary.contains(path)
                && conversion.is_some_and(|c| c.2)
                && bytes.windows(2).any(|pair| pair == b"\r\n");
        }
        let probed = if probe {
            read_index_entries(&self.cwd, &paths, of.index_file, true)
        } else {
            paths.sort();
            self.index_entries(&paths, of.index_file);
            None
        };
        let index_key = of.index_file.unwrap_or_default().to_string();

        let mut files = Vec::with_capacity(planned.len());
        let mut kept = Vec::with_capacity(planned.len());
        for (position, plan) in planned.into_iter().enumerate() {
            let mut file = parsed.files[position].clone();
            let mut content = None;
            let hashed = contents[position].as_ref();
            let resolved = matches!(plan.entry, Entry::Resolved { .. });
            let index = if matches!(plan.entry, Entry::Done) || (!resolved && hashed.is_none()) {
                None
            } else if resolved || !paths.contains(&file.path) {
                Some(IndexEntry::default())
            } else if probe {
                probed
                    .as_ref()
                    .and_then(|found| found.get(&file.path).cloned())
            } else {
                self.index
                    .get(&(index_key.clone(), file.path.clone()))
                    .cloned()
                    .flatten()
            };
            if let (Some(index), Some((payload, _, _, may_convert))) =
                (index, conversions[position].as_ref())
            {
                let payload = if index.entry.is_empty() {
                    payload.clone()
                } else {
                    format!("{payload}\0idx:{}", index.entry)
                };
                let hash = self
                    .combined
                    .entry(payload)
                    .or_insert_with_key(|payload| short_hash(payload.as_bytes()))
                    .clone();
                let (content_tag, new) = match (plan.entry, hashed) {
                    (Entry::Resolved { content_tag, new }, _) => (content_tag, new),
                    (_, Some((hash, bytes))) => (
                        format!("wt-{hash}"),
                        NewContent::Bytes {
                            bytes: Arc::clone(bytes),
                            filter_path: may_convert.then(|| file.path.clone()),
                            lf_index: index.lf_index,
                        },
                    ),
                    _ => unreachable!("an entry without content has no index"),
                };
                file.fingerprint = Some(format!(
                    "{}:{content_tag}-{hash}:{}",
                    plan.old_tag, plan.status
                ));
                if read.one_file
                    && let Some(meta) = parsed.raw.get(&file.path)
                {
                    content = Some(Content {
                        meta: meta.clone(),
                        binary: parsed.binary.contains(&file.path),
                        new,
                    });
                }
            }
            files.push(file);
            kept.push(content);
        }
        Printed {
            files,
            contents: kept,
        }
    }

    /// Whether a patch section diffed exactly the blobs and modes a fingerprint
    /// hashed, as its header says.
    fn shows(
        &self,
        content: Option<&Content>,
        section: Option<&String>,
        index_file: Option<&str>,
    ) -> bool {
        let (Some(content), Some(section)) = (content, section) else {
            return false;
        };
        let meta = &content.meta;
        let is_hex =
            |value: &str| !value.is_empty() && value.bytes().all(|b| b.is_ascii_hexdigit());
        let is_mode =
            |value: &str| !value.is_empty() && value.bytes().all(|b| (b'0'..=b'7').contains(&b));
        let mut oids: Option<(&str, &str)> = None;
        let mut modes: (Option<&str>, Option<&str>) = (None, None);
        let (mut binary, mut hunks) = (false, false);
        for line in section.split('\n') {
            if line.starts_with("@@") {
                hunks = true;
                break;
            }
            if let Some(rest) = line.strip_prefix("index ") {
                let (ids, mode) = match rest.split_once(' ') {
                    Some((ids, mode)) if is_mode(mode) => (ids, Some(mode)),
                    Some(_) => continue,
                    None => (rest, None),
                };
                if let Some((old, new)) = ids.split_once("..")
                    && is_hex(old)
                    && is_hex(new)
                {
                    oids = Some((old, new));
                    if mode.is_some() {
                        modes = (mode, mode);
                    }
                }
                continue;
            }
            let mode_of = |prefix: &str| line.strip_prefix(prefix).filter(|mode| is_mode(mode));
            if let Some(mode) = mode_of("old mode ") {
                modes.0 = Some(mode);
            } else if let Some(mode) = mode_of("new mode ") {
                modes.1 = Some(mode);
            } else if let Some(mode) = mode_of("new file mode ") {
                modes = (Some("000000"), Some(mode));
            } else if let Some(mode) = mode_of("deleted file mode ") {
                modes = (Some(mode), Some("000000"));
            } else if line.starts_with("Binary files ") && line.ends_with(" differ") {
                binary = true;
            }
        }
        if binary != content.binary || (oids.is_none() && hunks) {
            return false;
        }
        // No mode in the header: Git saw the same mode on both sides.
        let (old_mode, new_mode) = if modes == (None, None) {
            (Some(meta.old_mode.as_str()), Some(meta.old_mode.as_str()))
        } else {
            modes
        };
        if old_mode != Some(meta.old_mode.as_str()) || new_mode != Some(meta.new_mode.as_str()) {
            return false;
        }
        let (old_oid, new_oid) = oids.unwrap_or((&meta.old_oid, &meta.old_oid));
        if old_oid != meta.old_oid {
            return false;
        }
        let (bytes, filter_path, lf_index) = match &content.new {
            NewContent::Oid(oid) => return new_oid == oid.as_str(),
            NewContent::Bytes {
                bytes,
                filter_path,
                lf_index,
            } => (bytes, filter_path, *lf_index),
        };
        let blob_id = |bytes: &[u8]| {
            let header = format!("blob {}\0", bytes.len());
            let blob = [header.as_bytes(), bytes].concat();
            if new_oid.len() == 64 {
                hex(&Sha256::digest(&blob))
            } else {
                hex(&Sha1::digest(&blob))
            }
        };
        let matches_raw = blob_id(bytes) == new_oid;
        let Some(filter_path) = filter_path else {
            return matches_raw;
        };
        if !matches_raw && (!lf_index || content.binary) {
            return false;
        }
        let mut env: Vec<(&str, &str)> = Vec::new();
        if let Some(index_file) = index_file {
            env.push(("GIT_INDEX_FILE", index_file));
        }
        let path_arg = format!("--path={filter_path}");
        let filtered = review_git(
            "GitVcsDriver.getReviewDiffPreview.hashObject",
            &self.cwd,
            &["hash-object", &path_arg, "--stdin"],
            Options {
                allow_nonzero: true,
                max_bytes: 1024,
                env: &env,
                stdin: Some(bytes),
                ..Options::default()
            },
        )
        .ok()
        .filter(|result| result.code == 0)
        .map(|result| String::from_utf8_lossy(&result.stdout).trim().to_string());
        if filtered.as_deref() != Some(new_oid) {
            return false;
        }
        if matches_raw {
            return true;
        }
        // Automatic conversion keeps CRLF the index already has, so the only
        // difference allowed is the newlines.
        let mut lf = Vec::with_capacity(bytes.len());
        for (position, &byte) in bytes.iter().enumerate() {
            if !(byte == b'\r' && bytes.get(position + 1) == Some(&b'\n')) {
                lf.push(byte);
            }
        }
        blob_id(&lf) == new_oid
    }

    /// The patch read the repository again after the statistics did. A
    /// fingerprint stays only when the patch shows the hashed content and a
    /// second read, with nothing remembered, agrees.
    pub fn confirm<E>(
        &mut self,
        printed: &Printed,
        patch: &str,
        index_file: Option<&str>,
        restat: impl FnOnce(&mut Self) -> Result<Vec<FileStat>, E>,
    ) -> Result<Vec<FileStat>, E> {
        let sections = split_patch(patch);
        let shown: Vec<Option<&String>> = printed
            .files
            .iter()
            .map(|file| {
                file.fingerprint.as_ref()?;
                sections.iter().find(|section| section_names(section, file))
            })
            .collect();
        let without = |file: &FileStat| FileStat {
            fingerprint: None,
            ..file.clone()
        };
        if shown.iter().all(Option::is_none) {
            return Ok(printed.files.iter().map(without).collect());
        }
        self.worktree.clear();
        self.links.clear();
        self.attrs.clear();
        self.index.clear();
        self.conversion = None;
        let after = restat(self)?;
        Ok(printed
            .files
            .iter()
            .enumerate()
            .map(|(position, file)| {
                let confirmed = self.shows(
                    printed.contents[position].as_ref(),
                    shown[position],
                    index_file,
                ) && after.iter().any(|next| {
                    next.path == file.path
                        && next.previous_path == file.previous_path
                        && next.fingerprint == file.fingerprint
                });
                if confirmed {
                    file.clone()
                } else {
                    without(file)
                }
            })
            .collect())
    }
}

/// Whether the request reads named files, and how many together.
#[derive(Clone, Copy)]
pub(super) struct FileRead {
    pub one_file: bool,
    pub group: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn booleans_read_as_git_reads_them() {
        for yes in [
            None,
            Some("true"),
            Some("ON"),
            Some("1"),
            Some("0x1"),
            Some("2k"),
        ] {
            assert!(git_bool(yes), "{yes:?}");
        }
        for no in [
            Some(""),
            Some("false"),
            Some("0"),
            Some("00"),
            Some("input"),
        ] {
            assert!(!git_bool(no), "{no:?}");
        }
    }
}
