//! `reportOrphanWorktrees`: folders under the managed folders that no chat owns.
//! They are only reported; nothing here removes anything.

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex, PoisonError},
    time::{Duration, Instant, SystemTime},
};

use serde_json::{Value, json};

use super::{
    inside, key,
    measure::{self, Inspect},
    real,
    worktrees::{Database, is_wsl_share},
};
use crate::state::AppState;

/// A worktree is made before its chat is, review guide checkouts too.
const GRACE: Duration = Duration::from_secs(60 * 60);

type SizeCache = Vec<(String, Option<u64>)>;

/// Sizes measured so far, oldest first.
static SIZES: LazyLock<Mutex<SizeCache>> = LazyLock::new(Mutex::default);

fn resolve(path: &str) -> String {
    ocean_git::worktrees::resolve_path(path, "")
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn has_git(folder: &str) -> Option<bool> {
    Path::new(folder).join(".git").try_exists().ok()
}

fn linked(folder: &str) -> bool {
    fs::metadata(Path::new(folder).join(".git")).is_ok_and(|meta| meta.is_file())
}

struct Scan {
    /// Every chat's worktree, deleted chats too, and the folders above them.
    referenced: HashSet<String>,
    ancestors: HashSet<String>,
    project_roots: Vec<String>,
    reported: Vec<(String, String, &'static str)>,
    seen: HashSet<String>,
}

impl Scan {
    fn in_project(&self, target: &str, managed: &str) -> bool {
        self.project_roots.iter().any(|root| {
            !inside(root, managed) && (key(root) == key(target) || inside(root, target))
        })
    }

    /// Real folders directly in `parent`. The scratch folder is itself a
    /// project, so its folders skip the project check.
    fn folders(&self, parent: &str, managed: Option<&str>) -> Vec<String> {
        let skipped =
            |target: &str| managed.is_some_and(|managed| self.in_project(target, managed));
        if skipped(parent) {
            return Vec::new();
        }
        let mut names: Vec<PathBuf> = fs::read_dir(parent)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .collect();
        names.sort();
        names
            .into_iter()
            .map(|path| text(&path))
            .filter(|target| {
                inside(parent, target)
                    && !skipped(target)
                    && real(Path::new(target)).is_some_and(|real| key(&real) == key(target))
                    && Path::new(target).is_dir()
            })
            .collect()
    }

    fn report(&mut self, folder: &str, scratch: bool) {
        let this = key(folder);
        if self.seen.contains(&this)
            || self.referenced.contains(&this)
            || self.ancestors.contains(&this)
            || self
                .project_roots
                .iter()
                .any(|root| key(root) == this || inside(folder, root))
        {
            return;
        }
        let Ok(meta) = fs::metadata(folder) else {
            return;
        };
        let fresh = meta.modified().is_ok_and(|modified| {
            SystemTime::now()
                .duration_since(modified)
                .map_or(true, |age| age < GRACE)
        });
        if fresh {
            return;
        }
        let reason = if linked(folder) {
            "No thread uses this worktree"
        } else if scratch {
            "No thread uses this folder"
        } else {
            "No thread uses this folder, and it isn't a git worktree"
        };
        self.seen.insert(this.clone());
        self.reported.push((this, folder.to_string(), reason));
    }
}

enum Step {
    Target(String),
    Plain { folder: String, root: String },
}

pub(super) fn report(
    state: &AppState,
    database: &Database<'_>,
    roots: &[String],
    scratch_root: Option<&str>,
    trigger: &str,
    entries: &mut Vec<Value>,
) -> Result<(), String> {
    let _ = state;
    let worktrees: Vec<String> = database.rows(
        "SELECT DISTINCT json_extract(payload_json, '$.worktreePath')
         FROM orchestration_v2_projection_threads
         WHERE json_valid(payload_json)
           AND json_extract(payload_json, '$.worktreePath') IS NOT NULL",
        &[],
        |row| row.get(0),
    )?;
    let mut referenced = HashSet::new();
    for worktree in &worktrees {
        let resolved = resolve(worktree);
        referenced.insert(key(&resolved));
        if !is_wsl_share(worktree) {
            referenced.insert(key(&real(Path::new(&resolved)).unwrap_or(resolved)));
        }
    }
    let mut ancestors = HashSet::new();
    for folder in &referenced {
        let mut above = folder.clone();
        while roots.iter().any(|root| inside(root, &above)) {
            let Some(parent) = Path::new(&above).parent() else {
                break;
            };
            above = key(&text(parent));
            ancestors.insert(above.clone());
        }
    }
    let projects: Vec<String> = database.rows(
        "SELECT workspace_root FROM projection_projects",
        &[],
        |row| row.get(0),
    )?;
    let mut real_projects = Vec::new();
    let mut project_roots = Vec::new();
    for project in projects.iter().filter(|project| !is_wsl_share(project)) {
        let resolved = resolve(project);
        if !Path::new(&resolved).try_exists().unwrap_or(true) {
            continue;
        }
        let real_path = real(Path::new(&resolved)).unwrap_or_else(|| resolved.clone());
        project_roots.push(resolved);
        project_roots.push(real_path.clone());
        real_projects.push(real_path);
    }
    let mut scan = Scan {
        referenced,
        ancestors,
        project_roots,
        reported: Vec::new(),
        seen: HashSet::new(),
    };

    // A worktree is `<root>/<repository>/<branch>` or `<root>/<name>`.
    let mut steps = Vec::new();
    let mut plain = Vec::new();
    for root in roots {
        for project in scan.folders(root, Some(root)) {
            if scan.referenced.contains(&key(&project)) {
                continue;
            }
            match has_git(&project) {
                Some(true) => {
                    if linked(&project) {
                        steps.push(Step::Target(project));
                    }
                    continue;
                }
                Some(false) => {}
                None => continue,
            }
            for folder in scan.folders(&project, Some(root)) {
                match has_git(&folder) {
                    Some(true) => steps.push(Step::Target(folder)),
                    Some(false) => {
                        plain.push(folder.clone());
                        steps.push(Step::Plain {
                            folder,
                            root: root.clone(),
                        });
                    }
                    None => break,
                }
            }
        }
    }
    // Worktrees can sit deeper in a plain folder; the projects' Git names them.
    let mut registered = Vec::new();
    if !plain.is_empty() {
        let mut repositories: HashMap<String, &String> = HashMap::new();
        for project in &real_projects {
            let mut current = PathBuf::from(resolve(project));
            loop {
                if current.join(".git").try_exists().unwrap_or(false) {
                    repositories.entry(key(&text(&current))).or_insert(project);
                    break;
                }
                if !current.pop() {
                    break;
                }
            }
        }
        for project in repositories.values() {
            let listed = ocean_git::ops::list_worktrees(Path::new(project.as_str()));
            for worktree in listed.into_iter().flatten() {
                let worktree = resolve(&worktree.path);
                if plain.iter().any(|folder| inside(folder, &worktree)) {
                    registered.push(worktree);
                }
            }
        }
    }
    for step in steps {
        match step {
            Step::Target(folder) => scan.report(&folder, false),
            Step::Plain { folder, root } => {
                // A locked registration outlives its folder, whose path may
                // since hold something else.
                let nested: Vec<&String> = registered
                    .iter()
                    .filter(|worktree| {
                        inside(&folder, worktree) && !scan.in_project(worktree, &root)
                    })
                    .filter(|worktree| {
                        real(Path::new(worktree.as_str()))
                            .is_some_and(|real| key(&real) == key(worktree))
                            && linked(worktree)
                    })
                    .collect();
                if nested.is_empty() {
                    scan.report(&folder, false);
                } else {
                    for worktree in nested {
                        scan.report(worktree, false);
                    }
                }
            }
        }
    }
    if let Some(scratch) = scratch_root {
        for folder in scan.folders(scratch, None) {
            scan.report(&folder, true);
        }
    }

    let mut sizes = SIZES.lock().unwrap_or_else(PoisonError::into_inner);
    // Every sweep measures at least one new folder, then what fits in the time.
    let started = Instant::now();
    let left = || measure::BOUND.checked_sub(started.elapsed());
    let known: Vec<(String, Option<u64>)> = if trigger == "manual" {
        sizes.clone()
    } else {
        Vec::new()
    };
    let mut first = true;
    for (this, folder, _) in &scan.reported {
        if sizes.iter().any(|(known, _)| known == this) {
            continue;
        }
        let bound = if first { Some(measure::BOUND) } else { left() };
        let Some(bound) = bound else {
            break;
        };
        let measured = measure::measure(folder, Inspect::Size, Some(bound));
        // Running out of time leaves a later folder for the next sweep.
        if first || measured.reason.is_none() {
            sizes.push((this.clone(), measured.bytes));
        }
        first = false;
    }
    for (this, bytes) in known {
        let found = scan.reported.iter().find(|(known, _, _)| *known == this);
        let (Some((_, folder, _)), Some(bytes), Some(bound)) = (found, bytes, left()) else {
            continue;
        };
        let measured = measure::measure(folder, Inspect::Size, Some(bound));
        // Moved to the end either way, so it cannot starve the next one.
        sizes.retain(|(known, _)| *known != this);
        sizes.push((this, measured.bytes.or(Some(bytes))));
    }
    for (this, folder, reason) in &scan.reported {
        let bytes = sizes
            .iter()
            .find(|(known, _)| known == this)
            .and_then(|(_, bytes)| *bytes);
        entries.push(json!({
            "kind": "worktree",
            "outcome": "kept",
            "reason": reason,
            "path": folder,
            "projectPath": null,
            "threadId": null,
            "threadTitle": null,
            "bytes": bytes,
            "files": null,
        }));
    }
    sizes.retain(|(known, _)| scan.seen.contains(known));
    Ok(())
}
