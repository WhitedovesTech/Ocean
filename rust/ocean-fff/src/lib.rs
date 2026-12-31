//! The `fff_c` search library that Node's `@ff-labs/fff-node` loads, called
//! through its C functions. It is loaded from the running program's folder and
//! never unloaded: it owns threads of its own.

use std::{
    ffi::{CStr, CString, c_char, c_void},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
};

use libloading::Library;
use sha2::{Digest, Sha256};

/// The build Node ships: `@ff-labs/fff-bin-win32-x64` 0.11.0. The structs below
/// are that version's, so no other file is loaded.
const VERSION: &str = "0.11.0";
const SHA256: [u8; 32] = [
    0x54, 0x9b, 0xc2, 0x36, 0xd5, 0xb1, 0x04, 0xc4, 0x36, 0x4b, 0xd8, 0xbd, 0xd4, 0x6a, 0x4a, 0xbc,
    0x8c, 0x0a, 0xa7, 0xe6, 0x40, 0x9e, 0xd2, 0x87, 0x26, 0x3b, 0xbc, 0x42, 0xf9, 0x4c, 0x56, 0xc8,
];

#[repr(C)]
struct Reply {
    success: bool,
    error: *mut c_char,
    handle: *mut c_void,
    int_value: i64,
}

#[repr(C)]
struct CreateOptions {
    version: u32,
    base_path: *const c_char,
    frecency_db_path: *const c_char,
    history_db_path: *const c_char,
    enable_mmap_cache: bool,
    enable_content_indexing: bool,
    watch: bool,
    ai_mode: bool,
    log_file_path: *const c_char,
    log_level: *const c_char,
    cache_budget_max_files: u64,
    cache_budget_max_bytes: u64,
    cache_budget_max_file_size: u64,
    enable_fs_root_scanning: bool,
    enable_home_dir_scanning: bool,
    follow_symlinks: bool,
}

#[repr(C)]
struct Location {
    tag: u8,
    line: i32,
    col: i32,
    end_line: i32,
    end_col: i32,
}

#[repr(C)]
struct FileItem {
    relative_path: *mut c_char,
    file_name: *mut c_char,
    git_status: *mut c_char,
    size: u64,
    modified: u64,
    access_frecency_score: i64,
    modification_frecency_score: i64,
    total_frecency_score: i64,
    is_binary: bool,
}

#[repr(C)]
struct DirItem {
    relative_path: *mut c_char,
    dir_name: *mut c_char,
    max_access_frecency: i32,
}

#[repr(C)]
struct MixedItem {
    item_type: u8,
    relative_path: *mut c_char,
    display_name: *mut c_char,
    git_status: *mut c_char,
    size: u64,
    modified: u64,
    access_frecency_score: i64,
    modification_frecency_score: i64,
    total_frecency_score: i64,
    is_binary: bool,
}

#[repr(C)]
struct SearchResult {
    items: *mut FileItem,
    scores: *mut c_void,
    count: u32,
    total_matched: u32,
    total_files: u32,
    location: Location,
}

#[repr(C)]
struct DirResult {
    items: *mut DirItem,
    scores: *mut c_void,
    count: u32,
    total_matched: u32,
    total_dirs: u32,
}

#[repr(C)]
struct MixedResult {
    items: *mut MixedItem,
    scores: *mut c_void,
    count: u32,
    total_matched: u32,
    total_files: u32,
    total_dirs: u32,
    location: Location,
}

#[repr(C)]
struct MatchRange {
    start: u32,
    end: u32,
}

#[repr(C)]
struct GrepMatch {
    relative_path: *mut c_char,
    file_name: *mut c_char,
    git_status: *mut c_char,
    line_content: *mut c_char,
    match_ranges: *mut MatchRange,
    context_before: *mut *mut c_char,
    context_after: *mut *mut c_char,
    size: u64,
    modified: u64,
    total_frecency_score: i64,
    access_frecency_score: i64,
    modification_frecency_score: i64,
    line_number: u64,
    byte_offset: u64,
    col: u32,
    match_ranges_count: u32,
    context_before_count: u32,
    context_after_count: u32,
    fuzzy_score: u16,
    has_fuzzy_score: bool,
    is_binary: bool,
    is_definition: bool,
}

#[repr(C)]
struct GrepResult {
    items: *mut GrepMatch,
    count: u32,
    total_matched: u32,
    total_files_searched: u32,
    total_files: u32,
    filtered_file_count: u32,
    next_file_offset: u32,
    regex_fallback_error: *mut c_char,
}

#[repr(C)]
struct ScanProgress {
    scanned_files_count: u64,
    is_scanning: bool,
    is_watcher_ready: bool,
    is_warmup_complete: bool,
}

type Handle = *mut c_void;
type Text = *const c_char;
type CreateFn = unsafe extern "C" fn(*const CreateOptions) -> *mut Reply;
type DestroyFn = unsafe extern "C" fn(Handle);
type WaitFn = unsafe extern "C" fn(Handle, u64) -> *mut Reply;
type ProgressFn = unsafe extern "C" fn(Handle) -> *mut Reply;
type RankedFn = unsafe extern "C" fn(Handle, Text, Text, u32, u32, u32, i32, u32) -> *mut Reply;
type DirectoriesFn = unsafe extern "C" fn(Handle, Text, Text, u32, u32, u32) -> *mut Reply;
type GrepFn = unsafe extern "C" fn(
    Handle,
    Text,
    u8,
    u64,
    u32,
    bool,
    u32,
    u32,
    u64,
    bool,
    u32,
    u32,
    bool,
) -> *mut Reply;
type FreeFn<T> = unsafe extern "C" fn(*mut T);

struct Engine {
    create: CreateFn,
    destroy: DestroyFn,
    wait_for_scan: WaitFn,
    progress: ProgressFn,
    search: RankedFn,
    mixed: RankedFn,
    directories: DirectoriesFn,
    grep: GrepFn,
    free_reply: FreeFn<Reply>,
    free_search: FreeFn<SearchResult>,
    free_mixed: FreeFn<MixedResult>,
    free_directories: FreeFn<DirResult>,
    free_grep: FreeFn<GrepResult>,
    free_progress: FreeFn<ScanProgress>,
    /// Keeps the functions above mapped.
    _library: Library,
}

static ENGINE: OnceLock<Arc<Engine>> = OnceLock::new();
static LOADING: Mutex<()> = Mutex::new(());

/// Where the library belongs: beside the running program.
pub fn library_path() -> Result<PathBuf, String> {
    let program = std::env::current_exe()
        .map_err(|error| format!("The server's own folder is unknown: {error}"))?;
    let folder = program
        .parent()
        .ok_or_else(|| "The server's own folder is unknown.".to_string())?;
    Ok(folder.join(libloading::library_filename("fff_c")))
}

fn engine() -> Result<Arc<Engine>, String> {
    if let Some(engine) = ENGINE.get() {
        return Ok(engine.clone());
    }
    let _loading = LOADING.lock().map_err(|_| "poisoned".to_string())?;
    if let Some(engine) = ENGINE.get() {
        return Ok(engine.clone());
    }
    let engine = Arc::new(load(&library_path()?)?);
    Ok(ENGINE.get_or_init(|| engine).clone())
}

fn load(path: &Path) -> Result<Engine, String> {
    let bytes = std::fs::read(path).map_err(|error| {
        format!(
            "Search is unavailable: the search library is missing at {}: {error}",
            path.display()
        )
    })?;
    if Sha256::digest(&bytes).as_slice() != SHA256 {
        return Err(format!(
            "Search is unavailable: {} is not the search library version {VERSION}.",
            path.display()
        ));
    }
    let failed = |error: libloading::Error| {
        format!(
            "Search is unavailable: {} did not load: {error}",
            path.display()
        )
    };
    // SAFETY: the file is the library this crate was written for, by its hash,
    // and it runs no initialisation that needs anything from the caller.
    let library = unsafe { Library::new(path) }.map_err(failed)?;
    macro_rules! symbol {
        ($name:literal) => {
            // SAFETY: the type is the one the pinned version declares for this name.
            *unsafe { library.get($name) }.map_err(failed)?
        };
    }
    Ok(Engine {
        create: symbol!(b"fff_create_instance_with\0"),
        destroy: symbol!(b"fff_destroy\0"),
        wait_for_scan: symbol!(b"fff_wait_for_scan\0"),
        progress: symbol!(b"fff_get_scan_progress\0"),
        search: symbol!(b"fff_search\0"),
        mixed: symbol!(b"fff_search_mixed\0"),
        directories: symbol!(b"fff_search_directories\0"),
        grep: symbol!(b"fff_live_grep_ex\0"),
        free_reply: symbol!(b"fff_free_result\0"),
        free_search: symbol!(b"fff_free_search_result\0"),
        free_mixed: symbol!(b"fff_free_mixed_search_result\0"),
        free_directories: symbol!(b"fff_free_dir_search_result\0"),
        free_grep: symbol!(b"fff_free_grep_result\0"),
        free_progress: symbol!(b"fff_free_scan_progress\0"),
        _library: library,
    })
}

/// A C string up to the first NUL, as the library would read it.
fn text(value: &str) -> CString {
    CString::new(value.split('\0').next().unwrap_or_default()).unwrap_or_default()
}

/// # Safety
/// `pointer` is null or a NUL-terminated string that outlives the call.
unsafe fn owned(pointer: *const c_char) -> String {
    if pointer.is_null() {
        return String::new();
    }
    // SAFETY: not null, and the caller promises the rest.
    unsafe { CStr::from_ptr(pointer) }
        .to_string_lossy()
        .into_owned()
}

/// # Safety
/// `items` is null or points at `count` values that outlive the slice.
unsafe fn slice<'a, T>(items: *const T, count: u32) -> &'a [T] {
    if items.is_null() {
        return &[];
    }
    // SAFETY: not null, and the caller promises the rest.
    unsafe { std::slice::from_raw_parts(items, count as usize) }
}

impl Engine {
    /// Reads and frees a reply, giving its handle and number.
    ///
    /// # Safety
    /// `reply` is what a function of this library just returned.
    unsafe fn take(&self, reply: *mut Reply) -> Result<(Handle, i64), String> {
        // SAFETY: the library returns a valid reply or null.
        let Some(read) = (unsafe { reply.as_ref() }) else {
            return Err("The search library gave no answer.".to_string());
        };
        let found = if read.success {
            Ok((read.handle, read.int_value))
        } else {
            // SAFETY: the error is a string owned by the reply, still alive.
            Err(unsafe { owned(read.error) })
        };
        // SAFETY: freed once; the handle inside is freed on its own.
        unsafe { (self.free_reply)(reply) };
        found
    }

    /// Reads the structure behind a reply's handle, then frees it.
    ///
    /// # Safety
    /// `reply` is what a function of this library just returned for a `T`, and
    /// `free` is that function's matching free.
    unsafe fn read<T, R>(
        &self,
        reply: *mut Reply,
        free: FreeFn<T>,
        read: impl FnOnce(&T) -> R,
    ) -> Result<R, String> {
        // SAFETY: as the caller promises.
        let (handle, _) = unsafe { self.take(reply) }?;
        let found = handle.cast::<T>();
        // SAFETY: a successful reply's handle is a `T` or null.
        let Some(value) = (unsafe { found.as_ref() }) else {
            return Err("The search library gave no result.".to_string());
        };
        let value = read(value);
        // SAFETY: freed once, and nothing borrowed from it is left.
        unsafe { free(found) };
        Ok(value)
    }
}

pub struct Progress {
    pub is_scanning: bool,
    pub is_warmup_complete: bool,
}

/// One page of a ranked search.
pub struct Page {
    /// Each path and whether it is a folder.
    pub items: Vec<(String, bool)>,
    pub total_matched: usize,
    pub total_files: usize,
}

pub struct Grep<'a> {
    pub query: &'a str,
    pub regex: bool,
    pub smart_case: bool,
    pub max_matches_per_file: usize,
    pub page_limit: usize,
    pub file_offset: usize,
    pub time_budget_ms: u64,
}

pub struct Hit {
    pub path: String,
    pub line: u64,
    pub offset: u64,
    pub content: String,
    pub ranges: Vec<(u32, u32)>,
}

pub struct Hits {
    pub hits: Vec<Hit>,
    pub next_file_offset: usize,
    pub regex_fallback_error: Option<String>,
}

/// One folder's index.
pub struct Index {
    engine: Arc<Engine>,
    handle: Handle,
}

// SAFETY: the library guards an instance with its own locks and Node calls one
// from several threads at once.
unsafe impl Send for Index {}
// SAFETY: as above; no method needs more than a shared reference.
unsafe impl Sync for Index {}

fn count(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

impl Index {
    /// Starts indexing a folder and watching it, with the options Node passes.
    pub fn new(folder: &str, content_indexing: bool) -> Result<Self, String> {
        let engine = engine()?;
        let folder = text(folder);
        let empty = CString::default();
        let options = CreateOptions {
            version: 2,
            base_path: folder.as_ptr(),
            frecency_db_path: empty.as_ptr(),
            history_db_path: empty.as_ptr(),
            enable_mmap_cache: false,
            enable_content_indexing: content_indexing,
            watch: true,
            ai_mode: false,
            log_file_path: empty.as_ptr(),
            log_level: empty.as_ptr(),
            cache_budget_max_files: 0,
            cache_budget_max_bytes: 0,
            cache_budget_max_file_size: 0,
            enable_fs_root_scanning: false,
            enable_home_dir_scanning: false,
            follow_symlinks: false,
        };
        // SAFETY: the options and their strings live through the call.
        let (handle, _) = unsafe { engine.take((engine.create)(&options)) }?;
        if handle.is_null() {
            return Err("The search library made no index.".to_string());
        }
        Ok(Self { engine, handle })
    }

    /// Whether the first scan finished within the time.
    pub fn wait_for_scan(&self, timeout_ms: u64) -> Result<bool, String> {
        // SAFETY: the handle lives as long as `self`.
        let reply = unsafe { (self.engine.wait_for_scan)(self.handle, timeout_ms) };
        // SAFETY: the reply was just returned.
        unsafe { self.engine.take(reply) }.map(|(_, finished)| finished != 0)
    }

    pub fn progress(&self) -> Result<Progress, String> {
        // SAFETY: the handle lives as long as `self`.
        let reply = unsafe { (self.engine.progress)(self.handle) };
        // SAFETY: a progress reply, freed by its own function.
        unsafe {
            self.engine
                .read(reply, self.engine.free_progress, |progress| Progress {
                    is_scanning: progress.is_scanning,
                    is_warmup_complete: progress.is_warmup_complete,
                })
        }
    }

    pub fn files(&self, query: &str, offset: usize, limit: usize) -> Result<Page, String> {
        let query = text(query);
        // SAFETY: the handle and query live through the call; zeros pick the
        // library's defaults, as Node's wrapper passes them.
        let reply = unsafe {
            (self.engine.search)(
                self.handle,
                query.as_ptr(),
                c"".as_ptr(),
                0,
                count(offset),
                count(limit),
                0,
                0,
            )
        };
        // SAFETY: a search reply; its items are read before it is freed.
        unsafe {
            self.engine
                .read(reply, self.engine.free_search, |found| Page {
                    items: slice(found.items, found.count)
                        .iter()
                        .map(|item| (owned(item.relative_path), false))
                        .collect(),
                    total_matched: found.total_matched as usize,
                    total_files: found.total_files as usize,
                })
        }
    }

    pub fn directories(&self, query: &str, offset: usize, limit: usize) -> Result<Page, String> {
        let query = text(query);
        // SAFETY: the handle and query live through the call.
        let reply = unsafe {
            (self.engine.directories)(
                self.handle,
                query.as_ptr(),
                c"".as_ptr(),
                0,
                count(offset),
                count(limit),
            )
        };
        // SAFETY: a folder search reply; its items are read before it is freed.
        unsafe {
            self.engine
                .read(reply, self.engine.free_directories, |found| Page {
                    items: slice(found.items, found.count)
                        .iter()
                        .map(|item| (owned(item.relative_path), true))
                        .collect(),
                    total_matched: found.total_matched as usize,
                    total_files: 0,
                })
        }
    }

    pub fn mixed(&self, query: &str, offset: usize, limit: usize) -> Result<Page, String> {
        let query = text(query);
        // SAFETY: as in `files`.
        let reply = unsafe {
            (self.engine.mixed)(
                self.handle,
                query.as_ptr(),
                c"".as_ptr(),
                0,
                count(offset),
                count(limit),
                0,
                0,
            )
        };
        // SAFETY: a mixed search reply; its items are read before it is freed.
        unsafe {
            self.engine
                .read(reply, self.engine.free_mixed, |found| Page {
                    items: slice(found.items, found.count)
                        .iter()
                        .map(|item| (owned(item.relative_path), item.item_type != 0))
                        .collect(),
                    total_matched: found.total_matched as usize,
                    total_files: found.total_files as usize,
                })
        }
    }

    pub fn grep(&self, request: &Grep<'_>) -> Result<Hits, String> {
        let query = text(request.query);
        // SAFETY: the handle and query live through the call.
        let reply = unsafe {
            (self.engine.grep)(
                self.handle,
                query.as_ptr(),
                u8::from(request.regex),
                0,
                count(request.max_matches_per_file),
                request.smart_case,
                count(request.file_offset),
                count(request.page_limit),
                request.time_budget_ms,
                false,
                0,
                0,
                false,
            )
        };
        // SAFETY: a grep reply; matches, ranges and strings are read before it
        // is freed.
        unsafe {
            self.engine
                .read(reply, self.engine.free_grep, |found| Hits {
                    hits: slice(found.items, found.count)
                        .iter()
                        .map(|hit| Hit {
                            path: owned(hit.relative_path),
                            line: hit.line_number,
                            offset: hit.byte_offset,
                            content: owned(hit.line_content),
                            ranges: slice(hit.match_ranges, hit.match_ranges_count)
                                .iter()
                                .map(|range| (range.start, range.end))
                                .collect(),
                        })
                        .collect(),
                    next_file_offset: found.next_file_offset as usize,
                    regex_fallback_error: (!found.regex_fallback_error.is_null())
                        .then(|| owned(found.regex_fallback_error)),
                })
        }
    }
}

impl Drop for Index {
    /// Freeing waits on the index's locks, which its watcher can hold for long,
    /// so it happens on a thread of its own.
    fn drop(&mut self) {
        let engine = self.engine.clone();
        let handle = self.handle as usize;
        let _ = std::thread::Builder::new()
            .name("fff-destroy".to_string())
            .spawn(move || {
                // SAFETY: the only owner is gone, so no call uses the handle.
                unsafe { (engine.destroy)(handle as Handle) };
            });
    }
}
