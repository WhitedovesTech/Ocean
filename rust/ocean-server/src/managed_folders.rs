//! `projects.ensureScratch` and `projects.createNew`: Node's
//! `ManagedProjectFolders`, the folders Ocean makes itself beside its state.

use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
    time::Duration,
};

use serde_json::{Value, json};
use unicode_normalization::UnicodeNormalization;

use crate::{chat::Chat, node_paths, settings::SettingsStore, state::AppState};

const COLORS: [&str; 15] = [
    "#dc2626", "#ea580c", "#d97706", "#16a34a", "#059669", "#0d9488", "#0891b2", "#0284c7",
    "#2563eb", "#4f46e5", "#7c3aed", "#9333ea", "#c026d3", "#db2777", "#e11d48",
];
const MAX_ATTEMPTS: usize = 100;
/// Two threads without a project may start together; one project is made.
static SCRATCH: LazyLock<Mutex<()>> = LazyLock::new(Mutex::default);
/// The scratch folder of each home Git has answered for.
static SCRATCH_ROOTS: LazyLock<Mutex<Vec<(PathBuf, String)>>> = LazyLock::new(Mutex::default);

/// What the server's config tells clients: where a thread without a project
/// goes, when the home is in no repository, and where new projects go.
pub(crate) fn offered(state_dir: &Path) -> (Option<String>, String) {
    let base = state_dir.parent().unwrap_or(state_dir);
    let written = |name: &str| base.join(name).to_string_lossy().into_owned();
    let mut known = SCRATCH_ROOTS
        .lock()
        .unwrap_or_else(|held| held.into_inner());
    let scratch = match known.iter().find(|(home, _)| home == base) {
        Some((_, root)) => Some(root.clone()),
        // A failed check is asked again; a repository around the home turns it off.
        None => match git(base, &["rev-parse", "--show-toplevel"], 10) {
            Ok((code, _, _)) if code != 0 => {
                let root = written("scratch");
                known.push((base.to_path_buf(), root.clone()));
                Some(root)
            }
            _ => None,
        },
    };
    (scratch, written("projects"))
}

pub(crate) fn is_method(tag: &str) -> bool {
    matches!(tag, "projects.ensureScratch" | "projects.createNew")
}

pub(crate) fn accepts(tag: &str, payload: &Value) -> bool {
    tag != "projects.createNew"
        || payload["name"].as_str().is_some_and(|name| {
            !name.trim().is_empty() && name.trim().encode_utf16().count() <= 200
        })
}

fn failed(message: impl Into<String>) -> Value {
    json!({"_tag": "OrchestrationDispatchCommandError", "message": message.into()})
}

pub(crate) fn answer(state: &AppState, tag: &str, payload: &Value) -> Result<Value, Value> {
    let (Some(chat), Some(state_dir)) = (&state.chat, state.settings.state_dir()) else {
        return Err(failed("Changes are not available on this server."));
    };
    let base = state_dir.parent().unwrap_or(&state_dir).to_path_buf();
    match tag {
        "projects.ensureScratch" => ensure_scratch(chat, &state.settings, &base),
        _ => create_new(
            chat,
            &state.settings,
            &base,
            payload["name"].as_str().unwrap_or_default().trim(),
        ),
    }
}

/// Up to five words of the text, for a folder's name.
fn folder_words(text: &str) -> String {
    let folded = fold_latin(text).to_lowercase();
    let joined = folded
        .split(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit()))
        .filter(|word| !word.is_empty())
        .take(5)
        .collect::<Vec<_>>()
        .join("-");
    let cut: String = joined.chars().take(48).collect();
    cut.trim_end_matches('-').to_string()
}

/// Node's `folderForThread`: a thread of the project for threads without one
/// works in a new folder of its own there. `None` for any other project.
pub(crate) fn folder_for_thread(
    state_dir: &Path,
    project_root: &str,
    thread_id: &str,
    text: &str,
) -> Result<Option<String>, &'static str> {
    let Some(scratch) = offered(state_dir).0 else {
        return Ok(None);
    };
    let root = Path::new(&scratch);
    let cwd = std::env::current_dir().unwrap_or_default();
    if node_paths::resolve(&cwd, project_root) != node_paths::resolve(&cwd, &scratch) {
        return Ok(None);
    }
    let failed = "Failed to create the folder for this thread.";
    fs::create_dir_all(root).map_err(|_| failed)?;
    let date: String = crate::time::now_iso_utc().chars().take(10).collect();
    let words = folder_words(text);
    let id: String = thread_id
        .to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        .collect();
    let folder = |part: &str| {
        let name = [date.as_str(), words.as_str(), part]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("-");
        root.join(name)
    };
    let full = folder(&id);
    for attempt in 1..=MAX_ATTEMPTS {
        let claimed = match attempt {
            1 => folder(&id[id.len().saturating_sub(8)..]),
            2 => full.clone(),
            _ => {
                let more = uuid::Uuid::new_v4().to_string();
                PathBuf::from(format!("{}-{}", full.display(), &more[..8]))
            }
        };
        match fs::create_dir(&claimed) {
            Ok(()) => return Ok(Some(claimed.to_string_lossy().into_owned())),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(_) => break,
        }
    }
    Err(failed)
}

/// A new folder under the home, a repository with a first commit, and its
/// project.
pub(crate) fn create_named(
    chat: &Chat,
    settings: &SettingsStore,
    state_dir: &Path,
    name: &str,
) -> Result<Value, Value> {
    let base = state_dir.parent().unwrap_or(state_dir);
    create_new(chat, settings, base, name)
}

fn git(cwd: &Path, args: &[&str], seconds: u64) -> Result<(i32, String, String), String> {
    ocean_git::run_driver_command(cwd, args, Duration::from_secs(seconds))
        .map(|output| (output.code, output.stdout_lossy(), output.stderr_lossy()))
        .map_err(|error| error.to_string())
}

/// The project for threads without one, made when first needed.
pub(crate) fn ensure(
    chat: &Chat,
    settings: &SettingsStore,
    state_dir: &Path,
) -> Result<String, ()> {
    let base = state_dir.parent().unwrap_or(state_dir);
    let made = ensure_scratch(chat, settings, base).map_err(drop)?;
    made["projectId"].as_str().map(str::to_string).ok_or(())
}

fn mutate(chat: &Chat, settings: &SettingsStore, mutation: Value) -> Result<Value, Value> {
    chat.mutate_project(settings, &mutation)
}

fn ensure_scratch(chat: &Chat, settings: &SettingsStore, base: &Path) -> Result<Value, Value> {
    let _one = SCRATCH.lock();
    // Inside a checkout the folders would take its Git status and checkpoints.
    if let Ok((0, stdout, _)) = git(base, &["rev-parse", "--show-toplevel"], 10) {
        let base = base.display();
        let repository = stdout.trim().replace('/', "\\");
        return Err(failed(format!(
            "Threads without a project are off because the Ocean home {base} is inside the Git repository {repository}. If that repository was created by mistake, move {repository}/.git out of the way; otherwise point OCEAN_HOME (or --base-dir) at a folder outside it. Then restart Ocean."
        )));
    }
    let probed = base.join("scratch");
    fs::create_dir_all(&probed)
        .map_err(|_| failed("Failed to create the folder for threads without a project."))?;
    let refused = |_| failed("Failed to create the project for threads without a project.");
    let real = node_paths::real_path(&probed)
        .ok()
        .flatten()
        .filter(|real| *real != probed);
    // A linked scratch folder may hold the project at either end of the link.
    let root = match real {
        Some(real) if chat.project_at(&real.to_string_lossy()).is_some() => real,
        _ => probed,
    };
    let written = root.to_string_lossy().into_owned();
    if let Some(id) = chat.project_at(&written) {
        return Ok(json!({"projectId": id}));
    }
    let id = uuid::Uuid::new_v4().to_string();
    mutate(
        chat,
        settings,
        json!({
            "type": "project.create", "commandId": format!("scratch-project:{id}"),
            "projectId": id, "title": "No project", "workspaceRoot": written,
        }),
    )
    .map_err(refused)?;
    // Set once, so a person's own icon choice is never overwritten.
    mutate(
        chat,
        settings,
        json!({
            "type": "project.update", "commandId": format!("scratch-project-icon:{id}"),
            "projectId": id,
            "projectIcon": {"kind": "lucide", "name": "message-square-dashed", "color": "gray"},
        }),
    )
    .map_err(refused)?;
    Ok(json!({"projectId": id}))
}

/// `foldLatinDiacritics` of `packages/shared/src/path.ts`.
pub(crate) fn fold_latin(text: &str) -> String {
    if text.is_ascii() {
        return text.to_string();
    }
    let mut whole = String::new();
    // Letters NFKD leaves whole or splits with a spacing mark.
    for c in text.chars() {
        match c {
            '\u{13f}' => whole.push('L'),
            '\u{140}' | 'ł' => whole.push('l'),
            '\u{149}' | 'ŋ' => whole.push('n'),
            'Đ' | 'Ð' => whole.push('D'),
            'đ' | 'ð' => whole.push('d'),
            'ß' => whole.push_str("ss"),
            'ẞ' => whole.push_str("SS"),
            'Ł' => whole.push('L'),
            'Ø' => whole.push('O'),
            'ø' => whole.push('o'),
            'Æ' => whole.push_str("AE"),
            'æ' => whole.push_str("ae"),
            'Œ' => whole.push_str("OE"),
            'œ' => whole.push_str("oe"),
            'Þ' => whole.push_str("TH"),
            'þ' => whole.push_str("th"),
            'Ħ' => whole.push('H'),
            'ħ' => whole.push('h'),
            'ı' => whole.push('i'),
            'ĸ' => whole.push('q'),
            'Ŋ' => whole.push('N'),
            'Ŧ' => whole.push('T'),
            'ŧ' => whole.push('t'),
            other => whole.push(other),
        }
    }
    whole
        .nfkd()
        .filter(|c| !('\u{300}'..='\u{36f}').contains(c))
        .collect()
}

/// `newProjectFolderName`: lower case words joined by `-`.
fn folder_name(name: &str) -> String {
    let mut slug = String::new();
    for c in fold_latin(name).chars().flat_map(char::to_lowercase) {
        if c.is_ascii_alphanumeric() {
            slug.push(c);
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug: String = slug.trim_start_matches('-').chars().take(64).collect();
    let slug = slug.trim_end_matches('-');
    if slug.is_empty() {
        return "project".to_string();
    }
    let reserved = matches!(slug, "con" | "prn" | "aux" | "nul")
        || (slug.len() == 4
            && (slug.starts_with("com") || slug.starts_with("lpt"))
            && slug.ends_with(|c: char| c.is_ascii_digit() && c != '0'));
    if reserved {
        format!("{slug}-project")
    } else {
        slug.to_string()
    }
}

fn icon(name: &str) -> String {
    let words: Vec<&str> = name
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    let mut initials: String = words
        .iter()
        .take(2)
        .filter_map(|word| word.chars().next())
        .collect::<String>()
        .to_uppercase();
    if initials.is_empty() {
        initials = name.trim().chars().next().unwrap_or('?').to_string();
    }
    let hash = name.chars().fold(0u32, |hash, c| {
        hash.wrapping_mul(31).wrapping_add(u32::from(c))
    });
    let background = COLORS[hash as usize % COLORS.len()];
    let size = if initials.encode_utf16().count() > 1 {
        26
    } else {
        32
    };
    let text = initials
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;");
    format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 64 64\">\n  <rect width=\"64\" height=\"64\" rx=\"14\" fill=\"{background}\"/>\n  <text x=\"32\" y=\"32\" dy=\"0.35em\" text-anchor=\"middle\" font-family=\"ui-sans-serif, system-ui, -apple-system, sans-serif\" font-size=\"{size}\" font-weight=\"600\" fill=\"#ffffff\">{text}</text>\n</svg>\n"
    )
}

fn claim(root: &Path, name: &str) -> Option<PathBuf> {
    let base = folder_name(name);
    for attempt in 1..=MAX_ATTEMPTS {
        let folder = root.join(match attempt {
            1 => base.clone(),
            _ => format!("{base}-{attempt}"),
        });
        match fs::create_dir(&folder) {
            Ok(()) => return Some(folder),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(_) => return None,
        }
    }
    None
}

fn commit_failure(stderr: &str) -> String {
    let lower = stderr.to_lowercase();
    if [
        "identity unknown",
        "tell me who you are",
        "no name was given",
        "no email was given",
    ]
    .iter()
    .any(|sign| lower.contains(sign))
    {
        return "Git has no name or email on this machine. Set user.name and user.email, then commit."
            .to_string();
    }
    stderr
        .lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty())
        .unwrap_or("Git could not make the first commit.")
        .to_string()
}

/// The new repository's first commit; the text says why it could not be made.
fn scaffold(folder: &Path, name: &str) -> Result<Option<String>, ()> {
    let branch = git(folder, &["config", "--get", "init.defaultBranch"], 10)
        .ok()
        .filter(|(code, _, _)| *code == 0)
        .map(|(_, stdout, _)| stdout.trim().to_string())
        .filter(|branch| !branch.is_empty())
        .unwrap_or_else(|| "main".to_string());
    let done = |args: &[&str]| match git(folder, args, 10) {
        Ok((0, _, _)) => Ok(()),
        _ => Err(()),
    };
    done(&["init", &format!("--initial-branch={branch}")])?;
    let readme = format!(
        "<img src=\"assets/icon.svg\" width=\"64\" height=\"64\" alt=\"\">\n\n# {name}\n\nCreated in Ocean.\n"
    );
    fs::write(folder.join("README.md"), readme).map_err(drop)?;
    fs::create_dir(folder.join("assets")).map_err(drop)?;
    fs::write(folder.join("assets").join("icon.svg"), icon(name)).map_err(drop)?;
    // Named, so ignore rules cannot drop them; LF files pass `core.safecrlf`.
    done(&[
        "-c",
        "core.safecrlf=false",
        "add",
        "--force",
        "--",
        "README.md",
        "assets/icon.svg",
    ])?;
    Ok(
        match git(folder, &["commit", "--message", "Initial commit"], 30) {
            Ok((0, _, _)) => None,
            Ok((_, _, stderr)) => Some(commit_failure(&stderr)),
            Err(error) => Some(error),
        },
    )
}

fn create_new(
    chat: &Chat,
    settings: &SettingsStore,
    base: &Path,
    name: &str,
) -> Result<Value, Value> {
    let no_folder = || failed("Failed to create the project folder.");
    let projects = base.join("projects");
    fs::create_dir_all(&projects).map_err(|_| no_folder())?;
    let folder = claim(&projects, name).ok_or_else(no_folder)?;
    let remove = || {
        let _ = fs::remove_dir_all(&folder);
    };
    let commit_error = scaffold(&folder, name).map_err(|()| {
        remove();
        no_folder()
    })?;
    let id = uuid::Uuid::new_v4().to_string();
    let root = folder.to_string_lossy().into_owned();
    if mutate(
        chat,
        settings,
        json!({
            "type": "project.create", "commandId": format!("named-project:{id}"),
            "projectId": id, "title": name, "workspaceRoot": root,
        }),
    )
    .is_err()
    {
        // Kept when a project owns it after all.
        if chat.project_at(&root).is_none() {
            remove();
        }
        return Err(failed("Failed to create the project."));
    }
    let mut result = json!({"projectId": id, "workspaceRoot": root});
    if let Some(error) = commit_error {
        result["commitError"] = error.into();
    }
    Ok(result)
}
