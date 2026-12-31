//! `measureWorktree`: walks a folder before it may be removed. It counts what
//! removal would free and looks for repositories Git status cannot see. A link,
//! an unreadable entry or a walk that takes too long leaves the folder unproven.

use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use serde_json::Value;

use super::{inside, key, real, reclaimable};
use crate::path_safety::is_network_path;

const ENTRY_LIMIT: usize = 2_000_000;
pub(super) const UNPROVEN: &str = "worktree could not be fully inspected";
const NESTED: &str = "contains a nested Git repository";
const NEW_LINK: &str = "a link appeared since check";
const SLOW: &str = "worktree could not be checked again within 30 seconds";
/// The walk under a removal is bounded; providers wait for it.
pub(super) const BOUND: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Inspect {
    /// Only the size, as for a folder no chat owns.
    Size,
    /// A worktree about to be removed.
    Checkout,
    /// A folder that is not a checkout: a repository at its root counts too.
    PlainFolder,
}

/// `reason` of `None` means nothing found keeps the folder.
/// The links a first walk passed, and whether this is the look under the lease:
/// names and entry types only, so it sizes nothing, and a link the first walk
/// did not see keeps the folder.
#[derive(Default)]
pub(super) struct Look {
    links: HashSet<String>,
    pub again: bool,
}

impl Look {
    /// Notes a link on the first walk; on the second, whether it is a new one.
    fn appeared(&mut self, path: &str) -> bool {
        if self.again {
            return !self.links.contains(path);
        }
        self.links.insert(path.to_string());
        false
    }
}

pub(super) struct Measured {
    pub bytes: Option<u64>,
    pub reason: Option<&'static str>,
}

fn kept(reason: &'static str) -> Measured {
    Measured {
        bytes: None,
        reason: Some(reason),
    }
}

/// pnpm clones packages from a store on the same drive, so removing them frees
/// little. A network store is never looked at.
fn shared_store(root: &Path) -> Option<PathBuf> {
    let modules = root.join("node_modules");
    let text = fs::read_to_string(modules.join(".modules.yaml")).ok()?;
    let manifest: Option<Value> = serde_json::from_str(&text).ok();
    let field = |name: &str| -> Option<String> {
        if let Some(manifest) = &manifest {
            return manifest[name].as_str().map(String::from);
        }
        text.lines().find_map(|line| {
            let value = line.strip_prefix(name)?.strip_prefix(':')?.trim();
            Some(value.trim_matches(['"', '\'']).to_string())
        })
    };
    let store = field("storeDir")?;
    let virtual_store = field("virtualStoreDir");
    if is_network_path(&store) || virtual_store.as_deref().is_some_and(is_network_path) {
        return None;
    }
    let virtual_store = modules.join(virtual_store.as_deref().unwrap_or(".pnpm"));
    let drive = |path: &Path| {
        let real = real(path)?;
        let drive = Path::new(&real).components().next()?;
        Some(drive.as_os_str().to_string_lossy().to_lowercase())
    };
    (drive(Path::new(&store))? == drive(&virtual_store)?).then_some(virtual_store)
}

/// A junction, a symbolic link or any other reparse point: never looked into.
fn is_link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const REPARSE_POINT: u32 = 0x400;
        if meta.file_attributes() & REPARSE_POINT != 0 {
            return true;
        }
    }
    meta.file_type().is_symlink()
}

/// A gitfile whose target is missing holds no repository data.
fn dangling_gitfile(directory: &Path, name: &str) -> bool {
    let path = directory.join(name);
    if !fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file() && !is_link(&meta)) {
        return false;
    }
    let Ok(contents) = fs::read_to_string(&path) else {
        return false;
    };
    let contents = contents.trim_end_matches(['\r', '\n']);
    let Some(target) = contents.strip_prefix("gitdir: ").filter(|t| !t.is_empty()) else {
        return false;
    };
    // Looking at a network path signs in to its host.
    if is_network_path(target) {
        return false;
    }
    matches!(directory.join(target).try_exists(), Ok(false))
}

/// A bare layout the checkout tracks, such as a test fixture, is its content.
fn tracked_fixture(directory: &Path, names: &[String]) -> bool {
    if names.iter().any(|name| name.eq_ignore_ascii_case(".git")) {
        return false;
    }
    let markers: Vec<String> = names
        .iter()
        .filter(|name| matches!(name.to_lowercase().as_str(), "head" | "objects" | "refs"))
        .cloned()
        .collect();
    let (Some(parent), Some(folder)) = (directory.parent(), directory.file_name()) else {
        return false;
    };
    ocean_git::cleanup::tracked_bare_fixture(
        &parent.to_string_lossy(),
        &folder.to_string_lossy(),
        &markers,
    )
}

struct Walk {
    inspect: Inspect,
    repositories: HashSet<String>,
    module_stores: Vec<String>,
}

impl Walk {
    /// Status omits ignored repositories, and removal deletes them.
    fn nested(&self, target: &Path, names: &[String]) -> bool {
        let this = key(&target.to_string_lossy());
        if self.repositories.contains(&this)
            || self
                .module_stores
                .iter()
                .any(|store| *store == this || inside(store, &this))
        {
            return false;
        }
        let has = |marker: &str| names.iter().any(|name| name.eq_ignore_ascii_case(marker));
        has(".git") || (has("head") && has("objects") && has("refs"))
    }
}

pub(super) fn measure(folder: &str, inspect: Inspect, bound: Option<Duration>) -> Measured {
    walk(folder, inspect, bound, &mut Look::default()).unwrap_or_else(|()| kept(UNPROVEN))
}

/// The same, collecting the links passed, or checking against them.
pub(super) fn measure_looking(
    folder: &str,
    inspect: Inspect,
    bound: Option<Duration>,
    look: &mut Look,
) -> Measured {
    walk(folder, inspect, bound, look).unwrap_or_else(|()| kept(UNPROVEN))
}

fn walk(
    folder: &str,
    inspect: Inspect,
    bound: Option<Duration>,
    look: &mut Look,
) -> Result<Measured, ()> {
    let started = Instant::now();
    let root = PathBuf::from(real(Path::new(folder)).ok_or(())?);
    let skipped = shared_store(&root).map(|path| key(&path.to_string_lossy()));
    let inspecting = inspect != Inspect::Size;
    let mut seen = Walk {
        inspect,
        repositories: HashSet::new(),
        module_stores: Vec::new(),
    };
    if inspect != Inspect::PlainFolder {
        seen.repositories.insert(key(&root.to_string_lossy()));
    }
    if seen.inspect == Inspect::Checkout && root.join(".gitmodules").try_exists().map_err(drop)? {
        let submodules = ocean_git::cleanup::submodule_folders(&root.to_string_lossy())
            .map_err(drop)?
            .ok_or(())?;
        for submodule in submodules {
            let submodule = key(&submodule);
            let git = Path::new(&submodule).join(".git");
            seen.repositories.insert(key(&git.to_string_lossy()));
            seen.module_stores
                .push(key(&git.join("modules").to_string_lossy()));
            seen.repositories.insert(submodule);
        }
    }
    let mut pending = vec![root.clone()];
    let mut entries = 1_usize;
    let mut directories = 1_usize;
    let mut bytes = 0_u64;
    // The second look counts no bytes, which leaves it only directories to read.
    let mut exceeded = look.again;
    while let Some(target) = pending.pop() {
        if bound.is_some_and(|bound| started.elapsed() >= bound) {
            return Ok(kept(if look.again { SLOW } else { UNPROVEN }));
        }
        let this = key(&target.to_string_lossy());
        let in_store = skipped
            .as_ref()
            .is_some_and(|store| *store == this || inside(store, &this));
        if in_store && !inspecting {
            continue;
        }
        let meta = fs::symlink_metadata(&target).map_err(drop)?;
        if is_link(&meta) {
            if look.appeared(&this) {
                return Ok(kept(NEW_LINK));
            }
            continue;
        }
        if !meta.is_dir() {
            if !exceeded && meta.is_file() {
                bytes += reclaimable(&target).map_err(drop)?;
            }
            continue;
        }
        // Only directories are walked further, so only they need this check.
        if real(&target).map(|real| key(&real)) != Some(this) {
            return Ok(kept(UNPROVEN));
        }
        let mut names = Vec::new();
        let mut children = Vec::new();
        // Past the size limit only directories are followed, for repositories.
        let directories_only = exceeded || in_store;
        for entry in fs::read_dir(&target).map_err(drop)? {
            let entry = entry.map_err(drop)?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            if !directories_only {
                children.push(path);
            } else {
                // Only directories are read further, so a link is noted here.
                let kind = entry.file_type().map_err(drop)?;
                if kind.is_dir() {
                    children.push(path);
                } else if kind.is_symlink() && look.appeared(&key(&path.to_string_lossy())) {
                    return Ok(kept(NEW_LINK));
                }
            }
            names.push(name);
        }
        if inspecting && seen.nested(&target, &names) {
            let real_names: Vec<String> = names
                .iter()
                .filter(|name| {
                    !name.eq_ignore_ascii_case(".git") || !dangling_gitfile(&target, name)
                })
                .cloned()
                .collect();
            let fixture =
                seen.inspect == Inspect::Checkout && tracked_fixture(&target, &real_names);
            if seen.nested(&target, &real_names) && !fixture {
                return Ok(kept(NESTED));
            }
        }
        if !exceeded {
            entries += names.len();
            if entries > ENTRY_LIMIT {
                exceeded = true;
                if !inspecting {
                    return Ok(Measured {
                        bytes: None,
                        reason: None,
                    });
                }
            }
        }
        if exceeded {
            directories += children.len();
            if directories > ENTRY_LIMIT {
                return Ok(kept(UNPROVEN));
            }
        }
        pending.extend(children);
    }
    Ok(Measured {
        bytes: (!exceeded).then_some(bytes),
        reason: None,
    })
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use std::{fs, path::Path, time::Duration};

    use super::{Inspect, Look, measure_looking};

    fn link(target: &Path, source: &Path) {
        #[cfg(windows)]
        ocean_windows::create_junction(target, source).expect("junction");
        #[cfg(unix)]
        std::os::unix::fs::symlink(source, target).expect("symlink");
    }

    #[test]
    fn the_look_under_the_lease_keeps_what_appeared() {
        let root = std::env::temp_dir().join(format!("ocean-look-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let package = root.join("node_modules").join("package");
        fs::create_dir_all(&package).expect("folders");
        fs::write(package.join("index.js"), "x").expect("file");
        link(&root.join("installed"), &package);
        let folder = root.to_string_lossy().into_owned();
        let mut look = Look::default();
        let ask = |look: &mut Look, bound: Duration| {
            measure_looking(&folder, Inspect::Checkout, Some(bound), look).reason
        };
        let long = Duration::from_secs(60);

        assert_eq!(ask(&mut look, long), None);
        look.again = true;
        // What was there before is nothing new, links included.
        assert_eq!(ask(&mut look, long), None);

        fs::create_dir_all(root.join("late").join(".git")).expect("repository");
        assert_eq!(
            ask(&mut look, long),
            Some("contains a nested Git repository")
        );
        fs::remove_dir_all(root.join("late")).expect("remove");

        link(&root.join("late"), &package);
        assert_eq!(ask(&mut look, long), Some("a link appeared since check"));
        fs::remove_dir(root.join("late")).expect("unlink");

        assert_eq!(
            ask(&mut look, Duration::ZERO),
            Some("worktree could not be checked again within 30 seconds")
        );
        fs::remove_dir(root.join("installed")).expect("unlink");
        let _ = fs::remove_dir_all(&root);
    }
}
