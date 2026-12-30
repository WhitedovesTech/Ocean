//! Node's `WorkspaceSearchIndex`: one `fff` index for each project folder, the
//! same library file Node's package ships, with Node's rules around it for
//! ignored paths, links and result shapes.

use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicBool, Ordering as Atomic},
    },
    time::{Duration, Instant},
};

use serde_json::{Value, json};

use crate::{
    ignore_file::{Decider, Decision, IgnoreFile},
    node_paths,
    project_files::{git, inside},
};

const MAX_ENTRIES: usize = 25_000;
const PAGE_SIZE: usize = MAX_ENTRIES + 2;
const SCAN_TIMEOUT: Duration = Duration::from_secs(15);
const IDLE_TTL: Duration = Duration::from_secs(15 * 60);
/// How long git's ignored paths and the link scan are reused.
const IGNORED_TTL: Duration = Duration::from_secs(5);
const LINK_TTL: Duration = Duration::from_secs(2);
/// fff disables its filename fallback above this many matches.
const FILENAME_FALLBACK_MAX: usize = 15_000;
const DIRECTORY_PAGE: usize = 1_000;
const SCAN_THREADS: usize = 8;
const IMAGE_EXTENSIONS: [&str; 9] = [
    ".avif", ".bmp", ".gif", ".ico", ".jpeg", ".jpg", ".png", ".svg", ".webp",
];

/// Why a search could not answer, as Node's `failure` and `detail`.
pub(crate) struct Failed {
    pub failure: &'static str,
    pub detail: Option<String>,
    pub timeout: bool,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    pub path: String,
    pub folder: bool,
}

impl Entry {
    pub fn json(&self) -> Value {
        json!({"path": self.path, "kind": if self.folder { "directory" } else { "file" }})
    }
}

pub(crate) struct Found {
    pub entries: Vec<Entry>,
    pub truncated: bool,
}

#[derive(Clone, Default)]
struct Links {
    entries: Vec<Entry>,
    paths: HashSet<String>,
}

/// What the link scan finds in one folder.
#[derive(Default)]
struct FolderScan {
    repository: bool,
    ignore_file: Option<IgnoreFile>,
    paths: Vec<String>,
    entries: Vec<Entry>,
}

#[derive(Default)]
struct Cached {
    ignored: Option<(Instant, Arc<Ignored>)>,
    links: Option<(Instant, Arc<Links>)>,
}

/// What git ignores, and what of that a `.ignore` file includes again.
#[derive(Default)]
pub(crate) struct Ignored {
    pub paths: HashSet<String>,
    pub reincluded: Vec<String>,
}

pub(crate) struct Index {
    cwd: PathBuf,
    real_root: PathBuf,
    /// The server's own state folder, left out of every result.
    own: Option<PathBuf>,
    engine: ocean_fff::Index,
    initial_scan_timed_out: bool,
    content_ready: AtomicBool,
    cached: Mutex<Cached>,
}

type Key = (PathBuf, bool);
type Indexes = HashMap<Key, (Instant, Arc<Index>)>;
static INDEXES: LazyLock<Mutex<Indexes>> = LazyLock::new(Mutex::default);

/// The index of a folder, made on first use and dropped when not used for a while.
pub(crate) fn index(cwd: &Path, content: bool, own: Option<&Path>) -> Result<Arc<Index>, Failed> {
    let mut all = INDEXES.lock().map_err(|_| create_failed("poisoned"))?;
    all.retain(|_, (used, _)| used.elapsed() < IDLE_TTL);
    let key = (cwd.to_path_buf(), content);
    if let Some((used, found)) = all.get_mut(&key) {
        *used = Instant::now();
        return Ok(found.clone());
    }
    let made = Arc::new(Index::new(cwd, content, own)?);
    all.insert(key, (Instant::now(), made.clone()));
    Ok(made)
}

/// The files of a folder changed, so its indexes are made again when asked.
pub(crate) fn refresh(cwd: &Path) {
    if let Ok(mut all) = INDEXES.lock() {
        all.retain(|(root, _), _| root != cwd);
    }
}

/// Whether `relative` below `root` is really inside the state folder `own`,
/// which a link may lead to from anywhere.
pub(crate) fn kept_out(own: Option<&Path>, root: &Path, relative: &str) -> bool {
    let Some(own) = own else { return false };
    let Ok(Some(real)) = node_paths::real_path(&root.join(relative)) else {
        return false;
    };
    inside(own, &real).is_some()
}

fn create_failed(reason: &str) -> Failed {
    Failed {
        failure: "search_index_create_failed",
        detail: Some(reason.to_string()),
        timeout: false,
    }
}

fn search_failed(reason: impl ToString) -> Failed {
    Failed {
        failure: "search_index_search_failed",
        detail: Some(reason.to_string()),
        timeout: false,
    }
}

impl Index {
    fn new(cwd: &Path, content: bool, own: Option<&Path>) -> Result<Self, Failed> {
        let engine = ocean_fff::Index::new(&cwd.to_string_lossy(), content)
            .map_err(|error| create_failed(&error))?;
        let finished = content
            || engine
                .wait_for_scan(SCAN_TIMEOUT.as_millis() as u64)
                .map_err(|error| create_failed(&error))?;
        let real_root = node_paths::real_path(cwd)
            .ok()
            .flatten()
            .unwrap_or_else(|| cwd.to_path_buf());
        Ok(Self {
            cwd: cwd.to_path_buf(),
            real_root,
            own: own.map(Path::to_path_buf),
            engine,
            initial_scan_timed_out: !finished,
            content_ready: AtomicBool::new(false),
            cached: Mutex::default(),
        })
    }

    fn scanning(&self) -> bool {
        self.engine
            .progress()
            .map_or(true, |progress| progress.is_scanning)
    }

    /// Whether the content index has read every file, which stays true.
    pub(crate) fn content_ready(&self) -> bool {
        if self.content_ready.load(Atomic::Relaxed) {
            return true;
        }
        let ready = self
            .engine
            .progress()
            .is_ok_and(|progress| !progress.is_scanning && progress.is_warmup_complete);
        if ready {
            self.content_ready.store(true, Atomic::Relaxed);
        }
        ready
    }

    pub(crate) fn wait_content_ready(&self) -> Result<(), Failed> {
        let deadline = Instant::now() + SCAN_TIMEOUT;
        while !self.content_ready() {
            if Instant::now() >= deadline {
                return Err(Failed {
                    failure: "search_index_scan_timed_out",
                    detail: Some("15 seconds".to_string()),
                    timeout: true,
                });
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    }

    fn incomplete(&self) -> bool {
        self.initial_scan_timed_out && self.scanning()
    }

    /// Paths git ignores beyond what `fff` reads from `.gitignore`.
    pub(crate) fn ignored(&self) -> Arc<Ignored> {
        if let Ok(cached) = self.cached.lock()
            && let Some((read, found)) = &cached.ignored
            && read.elapsed() < IGNORED_TTL
        {
            return found.clone();
        }
        let listed = git(
            &self.cwd,
            &[
                "-c",
                "core.fsmonitor=false",
                "ls-files",
                "--others",
                "--ignored",
                "--exclude-standard",
                "--directory",
                "-z",
            ],
            None,
            16 * 1024 * 1024,
        );
        let mut ignored = Ignored::default();
        if let Some((0, stdout)) = listed {
            let mut decider = Decider::new(&self.cwd);
            for entry in String::from_utf8_lossy(&stdout)
                .split('\0')
                .filter(|entry| !entry.is_empty())
            {
                let entry = entry.replace('\\', "/");
                let relative = without_separator(&entry);
                if decider.decide(&relative, entry.ends_with('/')) == Some(Decision::Included) {
                    ignored.reincluded.push(relative);
                } else {
                    ignored.paths.insert(relative);
                }
            }
        }
        if let Some(own) = self.own_below() {
            ignored
                .reincluded
                .retain(|path| !within(path, &own) && *path != own);
            ignored.paths.insert(own);
        }
        let ignored = Arc::new(ignored);
        if let Ok(mut cached) = self.cached.lock() {
            cached.ignored = Some((Instant::now(), ignored.clone()));
        }
        ignored
    }

    /// Where the state folder is below this root, when the root holds it.
    fn own_below(&self) -> Option<String> {
        inside(&self.real_root, self.own.as_deref()?).filter(|below| !below.is_empty())
    }

    pub(crate) fn holds_own(&self) -> bool {
        self.own_below().is_some()
    }

    /// Whether a result, followed to where it really is, is the server's own.
    pub(crate) fn kept_out(&self, relative: &str) -> bool {
        kept_out(self.own.as_deref(), &self.cwd, relative)
    }

    /// Links to files and folders inside the workspace, which `fff` skips.
    fn links(&self, ignored: &HashSet<String>) -> Result<Links, Failed> {
        let cached = self.cached.lock().ok().and_then(|cached| {
            cached
                .links
                .as_ref()
                .filter(|(read, _)| read.elapsed() < LINK_TTL)
                .map(|(_, links)| links.clone())
        });
        let found = match cached {
            Some(found) => found,
            None => {
                let found = Arc::new(self.scan_links()?);
                if let Ok(mut cached) = self.cached.lock() {
                    cached.links = Some((Instant::now(), found.clone()));
                }
                found
            }
        };
        Ok(Links {
            entries: found
                .entries
                .iter()
                .filter(|entry| !is_ignored(ignored, &entry.path))
                .cloned()
                .collect(),
            paths: found.paths.clone(),
        })
    }

    fn scan_folder(&self, folder: &str) -> FolderScan {
        let mut scan = FolderScan::default();
        let Ok(children) = fs::read_dir(self.cwd.join(folder)) else {
            return scan;
        };
        for child in children.filter_map(Result::ok) {
            let name = child.file_name().to_string_lossy().into_owned();
            if name == ".git" && !folder.is_empty() {
                scan.repository = true;
            }
            if name == ".ignore" && child.file_type().is_ok_and(|kind| kind.is_file()) {
                scan.ignore_file = IgnoreFile::read(&child.path());
            }
            if !child.file_type().is_ok_and(|kind| kind.is_symlink()) {
                continue;
            }
            let path = join(folder, &name);
            scan.paths.push(path.clone());
            let Ok(Some(target)) = node_paths::real_path(&self.cwd.join(&path)) else {
                continue;
            };
            let relative = node_paths::relative(&self.real_root, &target);
            if !node_paths::stays_inside(&relative)
                || relative.split('/').any(|part| part == ".git")
                || self
                    .own
                    .as_deref()
                    .is_some_and(|own| inside(own, &target).is_some())
            {
                continue;
            }
            let Ok(found) = fs::metadata(&target) else {
                continue;
            };
            if found.is_dir() || found.is_file() {
                scan.entries.push(Entry {
                    path,
                    folder: found.is_dir(),
                });
            }
        }
        scan
    }

    fn scan_links(&self) -> Result<Links, Failed> {
        let mut folders = vec![String::new()];
        let mut offset = 0;
        loop {
            let page = named(self.engine.directories("", offset, DIRECTORY_PAGE))?.items;
            let count = page.len();
            let own = self.own_below();
            folders.extend(
                page.into_iter()
                    .map(|folder| without_separator(&folder.path.replace('\\', "/")))
                    .filter(|folder| !folder.is_empty())
                    .filter(|folder| {
                        own.as_ref()
                            .is_none_or(|own| folder != own && !within(folder, own))
                    }),
            );
            if count < DIRECTORY_PAGE {
                break;
            }
            offset += DIRECTORY_PAGE;
        }
        let mut links = Links::default();
        // Folders that hold a repository own the rules below them.
        let mut repositories = vec![String::new()];
        let mut ignore_files = Vec::new();
        // Read several folders at a time, as Node does: one at a time takes
        // seconds where a scanner opens each.
        let share = folders.len().div_ceil(SCAN_THREADS).max(1);
        let found: Vec<FolderScan> = std::thread::scope(|scope| {
            let running: Vec<_> = folders
                .chunks(share)
                .map(|some| {
                    scope.spawn(move || {
                        some.iter()
                            .map(|folder| self.scan_folder(folder))
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            running
                .into_iter()
                .map(|thread| thread.join())
                .collect::<Result<Vec<_>, _>>()
                .map(|found| found.into_iter().flatten().collect())
                .map_err(|_| search_failed("the link scan stopped"))
        })?;
        for (folder, scan) in folders.iter().zip(found) {
            if scan.repository {
                repositories.push(folder.clone());
            }
            if let Some(file) = scan.ignore_file {
                ignore_files.push((folder.as_str(), file));
            }
            links.paths.extend(scan.paths);
            links.entries.extend(scan.entries);
        }
        repositories.sort_by_key(|repository| std::cmp::Reverse(repository.len()));
        ignore_files.sort_by_key(|(folder, _)| std::cmp::Reverse(folder.len()));
        let decisions: HashMap<String, Decision> = links
            .entries
            .iter()
            .filter_map(|entry| {
                let found = ignore_files.iter().find_map(|(folder, file)| {
                    if !within(&entry.path, folder) || entry.path == *folder {
                        return None;
                    }
                    let below = match *folder {
                        "" => entry.path.as_str(),
                        _ => &entry.path[folder.len() + 1..],
                    };
                    // A link is never a folder to a folder-only rule.
                    file.decide(below, false)
                });
                found.map(|decision| (entry.path.clone(), decision))
            })
            .collect();
        let mut by_repository: HashMap<&str, Vec<&str>> = HashMap::new();
        for entry in links
            .entries
            .iter()
            .filter(|entry| !decisions.contains_key(&entry.path))
        {
            let owner = repositories
                .iter()
                .find(|repository| {
                    within(&entry.path, repository) && entry.path != repository.as_str()
                })
                .map_or("", String::as_str);
            by_repository.entry(owner).or_default().push(&entry.path);
        }
        let ignored: HashSet<String> = by_repository
            .into_iter()
            .flat_map(|(repository, paths)| self.git_ignored(repository, &paths))
            .collect();
        links
            .entries
            .retain(|entry| match decisions.get(&entry.path) {
                Some(decision) => *decision == Decision::Included,
                None => !ignored.contains(&entry.path),
            });
        Ok(links)
    }

    /// Which links a repository's rules ignore.
    fn git_ignored(&self, repository: &str, paths: &[&str]) -> Vec<String> {
        let input = paths
            .iter()
            .map(|path| {
                let below = match repository {
                    "" => path,
                    _ => path.get(repository.len() + 1..).unwrap_or(""),
                };
                format!("./{below}")
            })
            .collect::<Vec<_>>()
            .join("\0")
            + "\0";
        let folder = self.cwd.join(repository);
        let found = git(
            &folder,
            &[
                "-c",
                "core.fsmonitor=false",
                "check-ignore",
                "--no-index",
                "-z",
                "--stdin",
            ],
            Some(input.as_bytes()),
            16 * 1024 * 1024,
        );
        match found {
            Some((1, _)) => Vec::new(),
            Some((0, stdout)) => String::from_utf8_lossy(&stdout)
                .split('\0')
                .filter(|path| !path.is_empty())
                .map(|path| {
                    let path = path.strip_prefix("./").unwrap_or(path);
                    join(repository, path)
                })
                .collect(),
            // Outside git no rules apply; any other failure hides the links.
            _ => match git(&folder, &["rev-parse", "--git-dir"], None, 1_000_000) {
                Some((0, _)) => paths.iter().map(|path| path.to_string()).collect(),
                _ => Vec::new(),
            },
        }
    }

    pub(crate) fn list(&self) -> Result<Found, Failed> {
        let incomplete = self.incomplete();
        let found = self.ignored();
        let ignored = &found.paths;
        let result = self.visible(ignored, PAGE_SIZE, |size| self.mixed("", size))?;
        let mapped = map_mixed(&result, MAX_ENTRIES);
        let links = self.links(ignored)?;
        // The watcher may index a link the scan rejected; only accepted links are listed.
        let mut entries: Vec<Entry> = mapped
            .entries
            .into_iter()
            .filter(|entry| !links.paths.contains(&entry.path))
            .chain(links.entries)
            .collect();
        let mut known: HashSet<String> = entries.iter().map(|entry| entry.path.clone()).collect();
        let mut expanded: HashSet<String> = HashSet::new();
        let mut parents = Vec::new();
        for entry in &entries {
            let mut parent = parent_of(&entry.path);
            while let Some(folder) = parent {
                if !expanded.insert(folder.to_string()) {
                    break;
                }
                if known.insert(folder.to_string()) {
                    parents.push(Entry {
                        path: folder.to_string(),
                        folder: true,
                    });
                }
                parent = parent_of(folder);
            }
        }
        entries.extend(parents);
        entries.sort_by(|a, b| ocean_git::refs::compare_names(&a.path, &b.path));
        let total = entries.len();
        entries.truncate(MAX_ENTRIES);
        let truncated = incomplete || mapped.truncated || entries.len() < total;
        Ok(Found { entries, truncated })
    }

    /// Grows the first page until hidden entries cannot crowd visible ones out.
    fn visible<T: Item>(
        &self,
        ignored: &HashSet<String>,
        page: usize,
        execute: impl Fn(usize) -> Result<Page<T>, Failed>,
    ) -> Result<Page<T>, Failed> {
        // Every match at once where the state folder is below, so none of its
        // files takes a place on the page or is left in the total.
        let mut size = if self.own_below().is_some() {
            PAGE_SIZE
        } else {
            page
        };
        loop {
            let mut result = execute(size)?;
            let before = result.items.len();
            result
                .items
                .retain(|item| !is_ignored(ignored, item.path()));
            if ignored.is_empty() && result.items.len() == before {
                return Ok(result);
            }
            if result.items.len() >= page || before >= result.total || size >= PAGE_SIZE {
                result.total -= before - result.items.len();
                return Ok(result);
            }
            size = PAGE_SIZE.min(size * 4);
        }
    }

    pub(crate) fn search(
        &self,
        query: &str,
        limit: usize,
        kind: Option<&str>,
        image_only: bool,
    ) -> Result<Found, Failed> {
        // `fff` reads any word with `[` or `{` as a glob and has no escape for them.
        let query = lowercase_plain_words(&query.replace('[', ""));
        let incomplete = self.incomplete();
        let mut found = self.search_names(&query, limit, kind, image_only)?;
        if found.entries.is_empty() && query.contains('{') {
            let fuzzy = lowercase_plain_words(&query.replace('{', ""));
            found = self.search_names(&fuzzy, limit, kind, image_only)?;
        }
        found.truncated |= incomplete;
        Ok(found)
    }

    fn search_names(
        &self,
        query: &str,
        limit: usize,
        kind: Option<&str>,
        image_only: bool,
    ) -> Result<Found, Failed> {
        let found = self.ignored();
        let ignored = &found.paths;
        let links = self.links(ignored)?;
        let link_paths = links.paths;
        let symlinks: Vec<Entry> = links
            .entries
            .into_iter()
            .filter(|entry| match (image_only, kind) {
                (true, _) => !entry.folder && is_image(&entry.path),
                (false, Some("file")) => !entry.folder,
                (false, Some("directory")) => entry.folder,
                _ => true,
            })
            .collect();
        // Index results that are rejected links are dropped, so fetch past them.
        let index_limit = (limit + link_paths.len()).saturating_sub(symlinks.len());
        let page = (index_limit + 1).max(1);
        let merge = |found: Found| merge_links(found, &link_paths, &symlinks, query, limit);
        if kind == Some("file") || image_only {
            let files = |text: &str, size: usize| {
                self.visible(ignored, size, |size| self.files(text, size))
            };
            if image_only && lone_fuzzy_path(query) {
                let result = files(query, PAGE_SIZE)?;
                return Ok(merge(map_files(&result, index_limit, true)));
            }
            let constraint = format!(
                "{query} **/*.{{{}}}",
                IMAGE_EXTENSIONS
                    .iter()
                    .map(|extension| &extension[1..])
                    .chain(["icns"])
                    .collect::<Vec<_>>()
                    .join(",")
            );
            let text = if image_only { &constraint } else { query };
            let mut result = files(text, page)?;
            if image_only
                && !query.trim().is_empty()
                && result.files > FILENAME_FALLBACK_MAX
                && result.total > 0
            {
                let unfiltered = self.files(query, 1)?;
                if unfiltered.total > FILENAME_FALLBACK_MAX {
                    result = files(query, PAGE_SIZE)?;
                }
            }
            return Ok(merge(map_files(&result, index_limit, image_only)));
        }
        if kind == Some("directory") {
            let result = self.visible(ignored, page, |size| self.directories(query, size))?;
            return Ok(merge(map_directories(&result, index_limit)));
        }
        let result = self.visible(ignored, page, |size| self.mixed(query, size))?;
        Ok(merge(map_mixed(&result, index_limit)))
    }

    fn files(&self, query: &str, limit: usize) -> Result<Page<Named>, Failed> {
        named(self.engine.files(query, 0, limit))
    }

    fn directories(&self, query: &str, limit: usize) -> Result<Page<Named>, Failed> {
        named(self.engine.directories(query, 0, limit))
    }

    fn mixed(&self, query: &str, limit: usize) -> Result<Page<Named>, Failed> {
        named(self.engine.mixed(query, 0, limit))
    }

    pub(crate) fn engine(&self) -> &ocean_fff::Index {
        &self.engine
    }

    pub(crate) fn cwd(&self) -> &Path {
        &self.cwd
    }
}

trait Item {
    fn path(&self) -> &str;
}

struct Named {
    path: String,
    folder: bool,
}

impl Item for Named {
    fn path(&self) -> &str {
        &self.path
    }
}

struct Page<T> {
    items: Vec<T>,
    total: usize,
    files: usize,
}

fn named(found: Result<ocean_fff::Page, String>) -> Result<Page<Named>, Failed> {
    let found = found.map_err(search_failed)?;
    Ok(Page {
        items: found
            .items
            .into_iter()
            .map(|(path, folder)| Named { path, folder })
            .collect(),
        total: found.total_matched,
        files: found.total_files,
    })
}

fn entry(item: &Named) -> Option<Entry> {
    let path = without_separator(&item.path.replace('\\', "/"));
    (!path.is_empty()).then_some(Entry {
        path,
        folder: item.folder,
    })
}

fn map_files(result: &Page<Named>, limit: usize, image_only: bool) -> Found {
    let mut entries: Vec<Entry> = result
        .items
        .iter()
        .filter_map(entry)
        .filter(|entry| !image_only || is_image(&entry.path))
        .take(limit + 1)
        .collect();
    let truncated = entries.len() > limit || result.total > result.items.len();
    entries.truncate(limit);
    Found { entries, truncated }
}

/// The root folder appears as an empty path and counts in the total.
fn root_folder(result: &Page<Named>) -> usize {
    usize::from(
        result
            .items
            .iter()
            .any(|item| item.folder && item.path.is_empty()),
    )
}

fn map_directories(result: &Page<Named>, limit: usize) -> Found {
    let entries = result.items.iter().filter_map(entry).take(limit).collect();
    Found {
        entries,
        truncated: result.total - root_folder(result).min(result.total) > limit,
    }
}

fn map_mixed(result: &Page<Named>, limit: usize) -> Found {
    let entries = result.items.iter().filter_map(entry).take(limit).collect();
    Found {
        entries,
        truncated: result.total - root_folder(result).min(result.total) > limit,
    }
}

fn is_image(path: &str) -> bool {
    let path = path.to_lowercase();
    path.ends_with(".icns") || IMAGE_EXTENSIONS.iter().any(|end| path.ends_with(end))
}

pub(crate) fn without_separator(path: &str) -> String {
    path.strip_suffix('/').unwrap_or(path).to_string()
}

fn parent_of(path: &str) -> Option<&str> {
    path.rfind('/')
        .map(|at| &path[..at])
        .filter(|parent| !parent.is_empty())
}

fn join(folder: &str, name: &str) -> String {
    if folder.is_empty() {
        name.to_string()
    } else {
        format!("{folder}/{name}")
    }
}

fn within(path: &str, folder: &str) -> bool {
    folder.is_empty() || path.starts_with(&format!("{folder}/"))
}

pub(crate) fn is_ignored(ignored: &HashSet<String>, relative: &str) -> bool {
    let path = without_separator(&relative.replace('\\', "/"));
    // `fff` skips `.git` folders but indexes the `.git` file of a worktree.
    if path.split('/').any(|part| part == ".git") {
        return true;
    }
    if ignored.is_empty() {
        return false;
    }
    let mut candidate = Some(path.as_str());
    while let Some(next) = candidate {
        if ignored.contains(next) {
            return true;
        }
        candidate = parent_of(next);
    }
    false
}

fn glob_word(word: &str) -> bool {
    word.contains(['*', '?'])
        || word.find('{').is_some_and(|open| {
            word[open..]
                .split_once('}')
                .is_some_and(|(inside, _)| inside.contains(','))
        })
}

/// `fff` matches plain words smart-case but globs by case.
fn lowercase_plain_words(query: &str) -> String {
    let mut out = String::new();
    let mut word = String::new();
    let flush = |word: &mut String, out: &mut String| {
        if glob_word(word) {
            out.push_str(word);
        } else {
            out.push_str(&word.to_lowercase());
        }
        word.clear();
    };
    for c in query.chars() {
        if c.is_whitespace() {
            flush(&mut word, &mut out);
            out.push(c);
        } else {
            word.push(c);
        }
    }
    flush(&mut word, &mut out);
    out
}

fn lone_fuzzy_path(query: &str) -> bool {
    let query = query.trim();
    !query.contains(char::is_whitespace)
        && (query.starts_with('/')
            || (query.ends_with('/') && !query.starts_with(['*', '!', '\\'])))
}

/// `scoreSubsequenceMatch`: lower is better. Positions are UTF-16 units.
fn subsequence(value: &str, query: &str) -> Option<i64> {
    if query.is_empty() {
        return Some(0);
    }
    let value: Vec<u16> = value.encode_utf16().collect();
    let query: Vec<u16> = query.encode_utf16().collect();
    let mut at = 0;
    let (mut first, mut previous, mut gaps) = (None, None::<usize>, 0i64);
    for unit in &query {
        let found = at + value.get(at..)?.iter().position(|other| other == unit)?;
        first.get_or_insert(found);
        if let Some(previous) = previous {
            gaps += (found - previous - 1) as i64;
        }
        previous = Some(found);
        at = found + 1;
    }
    let (first, last) = (first? as i64, previous? as i64);
    let span = last - first + 1 - query.len() as i64;
    let length = 64.min(value.len() as i64 - query.len() as i64);
    Some(first * 2 + gaps * 3 + span + length)
}

/// Places links among the indexed matches by Node's own score.
fn merge_links(
    indexed: Found,
    link_paths: &HashSet<String>,
    symlinks: &[Entry],
    query: &str,
    limit: usize,
) -> Found {
    if link_paths.is_empty() {
        return indexed;
    }
    let by_path: HashMap<&str, &Entry> = symlinks
        .iter()
        .map(|entry| (entry.path.as_str(), entry))
        .collect();
    let rules = GlobQuery::parse(query);
    let score = |entry: &Entry| -> Option<i64> {
        if !rules.matches(&entry.path) {
            return None;
        }
        let lower = entry.path.to_lowercase();
        rules
            .fuzzy
            .iter()
            .try_fold(0, |total, word| Some(total + subsequence(&lower, word)?))
    };
    let indexed_paths: HashSet<&str> = indexed
        .entries
        .iter()
        .map(|entry| entry.path.as_str())
        .collect();
    let mut pending: Vec<(i64, &Entry)> = symlinks
        .iter()
        .filter(|entry| !indexed_paths.contains(entry.path.as_str()))
        .filter_map(|entry| Some((score(entry)?, entry)))
        .collect();
    pending.sort_by_key(|(score, _)| *score);
    let mut entries = Vec::new();
    let mut next = 0;
    for found in &indexed.entries {
        let entry = if link_paths.contains(&found.path) {
            by_path.get(found.path.as_str()).copied()
        } else {
            Some(found)
        };
        let Some(entry) = entry else {
            continue;
        };
        if next < pending.len() {
            let own = score(entry).unwrap_or(i64::MAX);
            while next < pending.len() && pending[next].0.cmp(&own) == Ordering::Less {
                entries.push(pending[next].1.clone());
                next += 1;
            }
        }
        entries.push(entry.clone());
        if entries.len() > limit {
            break;
        }
    }
    while next < pending.len() && entries.len() <= limit {
        entries.push(pending[next].1.clone());
        next += 1;
    }
    let truncated = indexed.truncated || entries.len() > limit;
    entries.truncate(limit);
    Found { entries, truncated }
}

/// The filter words of a query, read as `fff` does, for the links it skips.
struct GlobQuery {
    fuzzy: Vec<String>,
    extensions: Vec<String>,
    globs: Vec<(Option<regex::Regex>, bool)>,
    excluded_text: Vec<String>,
}

impl GlobQuery {
    fn parse(query: &str) -> Self {
        let mut out = Self {
            fuzzy: Vec::new(),
            extensions: Vec::new(),
            globs: Vec::new(),
            excluded_text: Vec::new(),
        };
        for word in query.split_whitespace() {
            // `!` with fewer than three characters is ordinary text.
            if let Some(rest) = word.strip_prefix('!')
                && word.chars().count() > 3
            {
                if let Some(extension) = extension_glob(rest) {
                    out.globs
                        .push((glob(&format!("*.{extension}"), true), true));
                } else if glob_word(rest) {
                    out.globs.push((glob(rest, false), true));
                } else {
                    let needle = rest.to_lowercase();
                    out.excluded_text
                        .push(if needle.starts_with('/') || needle.ends_with('/') {
                            format!("/{}/", needle.trim_matches('/'))
                        } else {
                            needle
                        });
                }
                continue;
            }
            if let Some(extension) = extension_glob(word) {
                out.extensions
                    .push(format!(".{}", extension.to_lowercase()));
            } else if glob_word(word) {
                out.globs.push((glob(word, false), false));
            } else {
                out.fuzzy.push(word.to_string());
            }
        }
        out
    }

    fn matches(&self, path: &str) -> bool {
        let lower = path.to_lowercase();
        if !self.extensions.is_empty() && !self.extensions.iter().any(|end| lower.ends_with(end)) {
            return false;
        }
        let rooted = format!("/{lower}");
        if self.excluded_text.iter().any(|needle| {
            if needle.starts_with('/') {
                rooted.contains(needle)
            } else {
                lower.contains(needle)
            }
        }) {
            return false;
        }
        self.globs.iter().all(|(rule, excluded)| {
            rule.as_ref()
                .is_none_or(|rule| rule.is_match(path) != *excluded)
        })
    }
}

fn extension_glob(word: &str) -> Option<&str> {
    word.strip_prefix("*.")
        .filter(|rest| !rest.is_empty() && !rest.contains(['*', '?', '{', '}', '/']))
}

/// `*` and `?` cross folders, braces choose.
fn glob(word: &str, ignore_case: bool) -> Option<regex::Regex> {
    let mut out = String::from(if ignore_case { "(?i)^" } else { "^" });
    let mut depth = 0;
    for c in word.chars() {
        match c {
            '*' => out.push_str("(?s:.*)"),
            '?' => out.push_str("(?s:.)"),
            '{' => {
                depth += 1;
                out.push_str("(?:");
            }
            '}' if depth > 0 => {
                depth -= 1;
                out.push(')');
            }
            ',' if depth > 0 => out.push('|'),
            other => out.push_str(&regex::escape(&other.to_string())),
        }
    }
    out.push('$');
    regex::Regex::new(&out).ok()
}
