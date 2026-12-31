//! Finding transcripts and reading them (`usageTranscriptReader.ts`): a grown
//! file continues where it was left, when the bytes before still match.

use std::{
    collections::HashSet,
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use memchr::memmem::Finder;
use serde_json::Value;

use super::{
    codex,
    records::{Record, claude_line},
};

const GUARD_LENGTH: u64 = 64;
const READ_CHUNK: usize = 256 * 1024;
const ZSTD_FRAME_MAGIC: u32 = 0xfd2f_b528;
const ZSTD_SKIPPABLE_MAGIC: u32 = 0x184d_2a50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Format {
    Claude,
    Codex,
}

impl Format {
    /// Every line that matters, state changes included, has one of these.
    fn markers(self) -> &'static [&'static str] {
        match self {
            Format::Claude => &["\"usage\""],
            Format::Codex => &[
                "\"token_count\"",
                "\"token_usage_record\"",
                "\"turn_context\"",
                "\"thread_settings_applied\"",
                "\"session_meta\"",
            ],
        }
    }
}

/// What a format carries from line to line.
#[derive(Debug, Clone)]
enum Lines {
    Claude,
    Codex(Box<codex::State>),
}

impl Lines {
    fn initial(format: Format) -> Lines {
        match format {
            Format::Claude => Lines::Claude,
            Format::Codex => Lines::Codex(Box::default()),
        }
    }

    fn saved(format: Format, state: &Value) -> Option<Lines> {
        match format {
            Format::Claude => None,
            Format::Codex => serde_json::from_value(state.clone())
                .ok()
                .map(|state| Lines::Codex(Box::new(state))),
        }
    }

    fn line(&mut self, bytes: &[u8], finders: &[Finder<'_>], out: &mut Vec<Record>) {
        if !finders.iter().any(|finder| finder.find(bytes).is_some()) {
            return;
        }
        let bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
        let text = String::from_utf8_lossy(bytes);
        match self {
            Lines::Claude => claude_line(&text, out),
            Lines::Codex(state) => codex::line(&text, state, out),
        }
    }
}

/// Whether the saved state of a format can be resumed from.
pub(super) fn valid_state(format: Format, state: &Value) -> bool {
    state.is_null() || Lines::saved(format, state).is_some()
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Listed {
    pub size: u64,
    pub mtime_ms: f64,
}

#[derive(Debug, Default)]
pub(super) struct Listing {
    pub files: Vec<(String, Listed)>,
    /// Every transcript path the walk saw, whatever its date.
    pub walked: Vec<String>,
    pub failed_paths: u64,
}

pub(super) fn mtime_ms(metadata: &fs::Metadata) -> f64 {
    let Ok(modified) = metadata.modified() else {
        return 0.0;
    };
    match modified.duration_since(UNIX_EPOCH) {
        Ok(after) => after.as_secs() as f64 * 1e3 + f64::from(after.subsec_nanos()) / 1e6,
        Err(before) => {
            let before = before.duration();
            -(before.as_secs() as f64 * 1e3 + f64::from(before.subsec_nanos()) / 1e6)
        }
    }
}

/// `realpath`, without the extended-length prefix Windows answers with.
pub(super) fn real_path(path: &Path) -> io::Result<PathBuf> {
    let real = fs::canonicalize(path)?;
    let text = real.to_string_lossy();
    Ok(match text.strip_prefix(r"\\?\UNC\") {
        Some(share) => PathBuf::from(format!(r"\\{share}")),
        None => PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(&text)),
    })
}

fn transcript(name: &str, file_name: Option<&str>) -> bool {
    match file_name {
        Some(wanted) => name == wanted,
        None => name.ends_with(".jsonl") || name.ends_with(".jsonl.zst"),
    }
}

struct Walk<'a> {
    file_name: Option<&'a str>,
    seen: HashSet<PathBuf>,
    candidates: Vec<PathBuf>,
    links: Vec<PathBuf>,
    failed: u64,
}

impl Walk<'_> {
    fn directory(&mut self, directory: &Path, real: PathBuf) {
        if !self.seen.insert(real.clone()) {
            return;
        }
        let entries =
            fs::read_dir(directory).and_then(|entries| entries.collect::<io::Result<Vec<_>>>());
        let Ok(entries) = entries else {
            self.failed += 1;
            return;
        };
        for entry in entries {
            let name = entry.file_name();
            let child = directory.join(&name);
            let Ok(kind) = entry.file_type() else {
                self.failed += 1;
                continue;
            };
            if kind.is_dir() {
                self.directory(&child, real.join(&name));
            } else if transcript(&name.to_string_lossy(), self.file_name) {
                self.candidates.push(child);
            } else if kind.is_symlink() {
                match fs::metadata(&child) {
                    Ok(found) if found.is_dir() => self.links.push(child),
                    Ok(_) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(_) => self.failed += 1,
                }
            }
        }
    }
}

/// The transcripts under some roots changed since `since_ms`. Linked folders
/// are walked after the roots, so which alias is read stays the same.
pub(super) fn list(roots: &[String], since_ms: f64, file_name: Option<&str>) -> Listing {
    let mut walk = Walk {
        file_name,
        seen: HashSet::new(),
        candidates: Vec::new(),
        links: Vec::new(),
        failed: 0,
    };
    let mut pending: Vec<PathBuf> = roots.iter().map(PathBuf::from).collect();
    let mut at = 0;
    while at < pending.len() {
        let directory = pending[at].clone();
        at += 1;
        match real_path(&directory) {
            Ok(real) => walk.directory(&directory, real),
            Err(_) => walk.failed += 1,
        }
        pending.append(&mut walk.links);
    }
    let mut listing = Listing {
        failed_paths: walk.failed,
        ..Listing::default()
    };
    for path in walk.candidates {
        let name = path.to_string_lossy().into_owned();
        match fs::metadata(&path) {
            Ok(found) => {
                let modified = mtime_ms(&found);
                if found.is_file() && modified >= since_ms {
                    listing.files.push((
                        name.clone(),
                        Listed {
                            size: found.len(),
                            mtime_ms: modified,
                        },
                    ));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => listing.failed_paths += 1,
        }
        listing.walked.push(name);
    }
    listing
}

/// Where a parse can continue from.
#[derive(Debug, Clone)]
pub(super) struct Position {
    /// Device and file number, so a file renamed over this one never resumes.
    pub file_id: Option<String>,
    pub resume_offset: u64,
    pub guard_length: u64,
    pub guard_hash: u32,
    pub state: Value,
}

#[derive(Debug)]
pub(super) struct Parsed {
    pub records: Vec<Record>,
    /// From a last line without a newline, which is read again next time.
    pub tail: Vec<Record>,
    pub malformed: Vec<i64>,
    pub position: Position,
    pub resumed: bool,
}

fn fnv1a(bytes: &[u8]) -> u32 {
    bytes.iter().fold(0x811c_9dc5u32, |hash, byte| {
        (hash ^ u32::from(*byte)).wrapping_mul(0x0100_0193)
    })
}

#[cfg(windows)]
fn file_id(file: &File) -> Option<String> {
    let information = winapi_util::file::information(file).ok()?;
    Some(format!(
        "{}:{}",
        information.volume_serial_number(),
        information.file_index()
    ))
}

#[cfg(unix)]
fn file_id(file: &File) -> Option<String> {
    use std::os::unix::fs::MetadataExt as _;
    let found = file.metadata().ok()?;
    Some(format!("{}:{}", found.dev(), found.ino()))
}

/// The `dev:ino` Node names a folder by, as its numbers print. Empty when the
/// folder cannot be read.
pub(super) fn volume_id(path: &Path) -> String {
    #[cfg(windows)]
    let numbers = winapi_util::Handle::from_path_any(path)
        .and_then(winapi_util::file::information)
        .map(|found| (found.volume_serial_number(), found.file_index()));
    #[cfg(unix)]
    let numbers = {
        use std::os::unix::fs::MetadataExt as _;
        fs::metadata(path).map(|found| (found.dev(), found.ino()))
    };
    match numbers {
        Ok((volume, file)) => format!("{}:{}", volume as f64, file as f64),
        Err(_) => String::new(),
    }
}

fn read_window(file: &mut File, end: u64, length: u64) -> io::Result<Vec<u8>> {
    let mut window = vec![0; length as usize];
    file.seek(SeekFrom::Start(end - length))?;
    file.read_exact(&mut window)?;
    Ok(window)
}

fn guard_matches(file: &mut File, position: &Position) -> bool {
    let length = position.guard_length;
    if length == 0 || length > GUARD_LENGTH || length > position.resume_offset {
        return false;
    }
    read_window(file, position.resume_offset, length)
        .is_ok_and(|window| fnv1a(&window) == position.guard_hash)
}

fn bad(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why.to_string())
}

/// Where each data frame is, refusing an archive cut short.
fn zstd_frames(file: &mut File, size: u64) -> io::Result<Vec<(u64, u64)>> {
    if size == 0 {
        return Err(bad("Empty Zstandard archive."));
    }
    let mut read = |at: u64, length: usize| -> io::Result<u32> {
        let mut bytes = [0u8; 4];
        file.seek(SeekFrom::Start(at))?;
        file.read_exact(&mut bytes[..length])?;
        Ok(u32::from_le_bytes(bytes))
    };
    let mut frames = Vec::new();
    let mut at = 0u64;
    while at < size {
        let start = at;
        let magic = read(at, 4)?;
        if magic & 0xffff_fff0 == ZSTD_SKIPPABLE_MAGIC {
            at += 8 + u64::from(read(at + 4, 4)?);
        } else if magic == ZSTD_FRAME_MAGIC {
            let descriptor = read(at + 4, 1)?;
            let single = descriptor & 0x20 != 0;
            let content_flag = descriptor >> 6;
            at += 5
                + u64::from(!single)
                + [0, 1, 2, 4][(descriptor & 3) as usize]
                + if content_flag == 0 {
                    u64::from(single)
                } else {
                    1 << content_flag
                };
            loop {
                let block = read(at, 3)?;
                let kind = (block >> 1) & 3;
                if kind == 3 {
                    return Err(bad("Reserved Zstandard block type."));
                }
                // A run-length block stores one byte, whatever it expands to.
                at += 3 + if kind == 1 { 1 } else { u64::from(block >> 3) };
                if block & 1 == 1 {
                    break;
                }
            }
            if descriptor & 4 != 0 {
                at += 4;
            }
            frames.push((start, at));
        } else {
            return Err(bad("Unknown Zstandard frame."));
        }
        if at > size {
            return Err(bad("Truncated Zstandard archive."));
        }
    }
    Ok(frames)
}

/// Splits what is read into lines and remembers where the last whole one ended.
struct Splitter<'a> {
    state: Lines,
    finders: Vec<Finder<'a>>,
    records: Vec<Record>,
    pending: Vec<u8>,
    offset: u64,
    resume_offset: u64,
}

impl Splitter<'_> {
    fn consume(&mut self, chunk: &[u8]) {
        let mut start = 0;
        for newline in memchr::memchr_iter(b'\n', chunk) {
            if self.pending.is_empty() {
                self.state
                    .line(&chunk[start..newline], &self.finders, &mut self.records);
            } else {
                self.pending.extend_from_slice(&chunk[start..newline]);
                let line = std::mem::take(&mut self.pending);
                self.state.line(&line, &self.finders, &mut self.records);
            }
            start = newline + 1;
            self.resume_offset = self.offset + start as u64;
        }
        self.pending.extend_from_slice(&chunk[start..]);
        self.offset += chunk.len() as u64;
    }

    fn drain(&mut self, mut reader: impl Read) -> io::Result<()> {
        let mut buffer = vec![0; READ_CHUNK];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => return Ok(()),
                Ok(read) => self.consume(&buffer[..read]),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }
}

fn parse(path: &str, format: Format, resume: Option<&Position>) -> io::Result<Parsed> {
    let compressed = path.ends_with(".jsonl.zst");
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    let id = file_id(&file);
    let mut state = Lines::initial(format);
    let mut start = 0;
    let mut resumed = false;
    if let Some(position) = resume
        && !compressed
        && position.file_id == id
        && position.file_id.is_some()
        && position.resume_offset > 0
    {
        let saved = Lines::saved(format, &position.state);
        if (format == Format::Claude || saved.is_some()) && guard_matches(&mut file, position) {
            if let Some(saved) = saved {
                state = saved;
            }
            start = position.resume_offset;
            resumed = true;
        }
    }
    let mut splitter = Splitter {
        state,
        finders: format
            .markers()
            .iter()
            .map(|marker| Finder::new(marker.as_bytes()))
            .collect(),
        records: Vec::new(),
        pending: Vec::new(),
        offset: start,
        resume_offset: start,
    };
    if compressed {
        for (from, to) in zstd_frames(&mut file, size)? {
            file.seek(SeekFrom::Start(from))?;
            let frame = (&mut file).take(to - from);
            let decoder = ruzstd::decoding::StreamingDecoder::new(frame)
                .map_err(|error| bad(&error.to_string()))?;
            splitter.drain(decoder)?;
        }
    } else {
        file.seek(SeekFrom::Start(start))?;
        splitter.drain(&mut file)?;
    }

    let encoded = match &splitter.state {
        Lines::Claude => Value::Null,
        Lines::Codex(state) => serde_json::to_value(state).unwrap_or(Value::Null),
    };
    // The unfinished line reads against a copy, so the next scan can redo it.
    let mut tail_state = splitter.state.clone();
    let mut tail = Vec::new();
    if !splitter.pending.is_empty() {
        tail_state.line(&splitter.pending, &splitter.finders, &mut tail);
    }
    let resume_offset = splitter.resume_offset;
    let guard_length = if compressed {
        0
    } else {
        GUARD_LENGTH.min(resume_offset)
    };
    let guard_hash = match guard_length {
        0 => 0,
        length => fnv1a(&read_window(&mut file, resume_offset, length)?),
    };
    Ok(Parsed {
        records: splitter.records,
        tail,
        malformed: match &tail_state {
            Lines::Claude => Vec::new(),
            Lines::Codex(state) => state.malformed(),
        },
        position: Position {
            file_id: id,
            resume_offset: if compressed { 0 } else { resume_offset },
            guard_length,
            guard_hash,
            state: encoded,
        },
        resumed,
    })
}

/// `None` when the file cannot be read: caching that as empty would hide usage
/// until the file changes.
pub(super) fn read(path: &str, format: Format, resume: Option<&Position>) -> Option<Parsed> {
    parse(path, format, resume).ok()
}
