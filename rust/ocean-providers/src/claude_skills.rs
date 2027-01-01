//! Claude Code's skills as Node finds them (`ClaudeSkills.ts`) and how a
//! prompt that names one is sent (`ClaudeSkillDispatch.ts`).

use std::{
    collections::{HashMap, HashSet},
    path::{Component, Path, PathBuf},
};

use serde_json::{Map, Value};
use yaml_rust2::{Yaml, YamlLoader};

use crate::live::{env::Environment, env::lookup, lenient_json, tokenize};

/// What claude.ai's synced skills are filed under.
const SYNCED_PREFIX: &str = "anthropic-skills";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    /// The `SKILL.md` file.
    pub path: String,
    pub enabled: bool,
    /// `user` or `project`.
    pub scope: &'static str,
    pub description: Option<String>,
    /// Only the person may run it; Claude's own Skill tool refuses.
    pub user_invocation_only: bool,
    pub user_invocable: bool,
}

impl Skill {
    /// The contract's `ServerProviderSkill`.
    pub fn to_value(&self) -> serde_json::Value {
        let mut out = serde_json::json!({
            "name": self.name,
            "path": self.path,
            "enabled": self.enabled,
            "scope": self.scope,
        });
        if let Some(description) = &self.description {
            out["description"] = serde_json::json!(description);
        }
        if self.user_invocation_only {
            out["userInvocationOnly"] = serde_json::json!(true);
        }
        if !self.user_invocable {
            out["userInvocable"] = serde_json::json!(false);
        }
        out
    }
}

/// Where to look.
#[derive(Debug, Clone, Copy)]
pub struct Search<'a> {
    /// The instance's `homePath` setting.
    pub home_path: &'a str,
    /// The instance's `launchArgs` setting.
    pub launch_args: &'a str,
    pub cwd: Option<&'a str>,
    /// What Claude is started with.
    pub environment: &'a Environment,
    /// The person's home folder.
    pub home: &'a str,
}

/// Node's `path.resolve`: `.` and `..` folded without touching the disk.
fn normalize(path: &Path) -> PathBuf {
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn resolve(base: &Path, path: &str) -> PathBuf {
    normalize(&base.join(path))
}

fn folded(path: &Path) -> Vec<String> {
    path.components()
        .map(|part| {
            let part = part.as_os_str().to_string_lossy().into_owned();
            if cfg!(windows) {
                part.to_lowercase()
            } else {
                part
            }
        })
        .collect()
}

fn inside(directory: &Path, candidate: &Path) -> bool {
    folded(candidate).starts_with(&folded(directory))
}

/// The path with links followed; `None` when there is nothing there.
fn real(path: &Path) -> Option<PathBuf> {
    let real = std::fs::canonicalize(path).ok()?;
    let text = real.to_string_lossy();
    Some(match text.strip_prefix(r"\\?\UNC\") {
        Some(share) => PathBuf::from(format!(r"\\{share}")),
        None => PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(&text)),
    })
}

/// A file as Node reads it: UTF-8 with no byte order mark.
fn read(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    Some(text.strip_prefix('\u{feff}').unwrap_or(&text).to_string())
}

fn read_object(path: &Path) -> Option<Map<String, Value>> {
    match lenient_json(&read(path)?)? {
        Value::Object(object) => Some(object),
        _ => None,
    }
}

fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_str(&read(path)?).ok()
}

fn expand_home(value: &str, home: &str) -> String {
    if value == "~" {
        return home.to_string();
    }
    match value
        .strip_prefix("~/")
        .or_else(|| value.strip_prefix("~\\"))
    {
        Some(rest) => Path::new(home).join(rest).to_string_lossy().into_owned(),
        None => value.to_string(),
    }
}

fn config_directory(search: &Search<'_>) -> PathBuf {
    let home_path = search.home_path.trim();
    if !home_path.is_empty() {
        return normalize(Path::new(&expand_home(home_path, search.home)));
    }
    let inherited = lookup(search.environment, "CLAUDE_CONFIG_DIR")
        .map(str::trim)
        .unwrap_or_default();
    if !inherited.is_empty() {
        return match search.cwd {
            Some(cwd) => resolve(Path::new(cwd), inherited),
            None => normalize(Path::new(inherited)),
        };
    }
    Path::new(search.home).join(".claude")
}

fn environment_path(environment: &Environment, name: &str) -> Option<PathBuf> {
    lookup(environment, name)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn managed_directory(environment: &Environment) -> Option<PathBuf> {
    if cfg!(target_os = "macos") {
        return Some(PathBuf::from("/Library/Application Support/ClaudeCode"));
    }
    if cfg!(windows) {
        return environment_path(environment, "ProgramFiles").map(|path| path.join("ClaudeCode"));
    }
    Some(PathBuf::from("/etc/claude-code"))
}

fn managed_settings(environment: &Environment) -> Vec<PathBuf> {
    let program_data = cfg!(windows)
        .then(|| environment_path(environment, "ProgramData"))
        .flatten()
        .map(|path| path.join("ClaudeCode"));
    program_data
        .into_iter()
        .chain(managed_directory(environment))
        .map(|directory| directory.join("managed-settings.json"))
        .collect()
}

fn repository_root(cwd: &Path) -> Option<PathBuf> {
    normalize(cwd)
        .ancestors()
        .find(|directory| directory.join(".git").exists())
        .map(Path::to_path_buf)
}

/// As [`repository_root`], but a linked worktree answers with its main
/// checkout, where Claude keeps the plugin install records.
fn plugin_repository_root(cwd: &Path) -> Option<PathBuf> {
    let root = repository_root(cwd)?;
    let target = read(&root.join(".git")).and_then(|contents| {
        let target = contents.strip_prefix("gitdir: ")?;
        Some(target.trim_end_matches(['\r', '\n']).to_string()).filter(|path| !path.is_empty())
    });
    let Some(target) = target else {
        return Some(root);
    };
    let git_directory = resolve(&root, &target);
    let common = read(&git_directory.join("commondir")).unwrap_or_default();
    let worktree = read(&git_directory.join("gitdir")).unwrap_or_default();
    if common.trim().is_empty() || worktree.trim().is_empty() {
        return Some(root);
    }
    let common = resolve(&git_directory, common.trim());
    let backlink = real(&resolve(&git_directory, worktree.trim()));
    let own = real(&root.join(".git"));
    if git_directory.parent() != Some(common.join("worktrees").as_path())
        || backlink.is_none()
        || backlink != own
    {
        return Some(root);
    }
    if common.file_name().is_some_and(|name| name == ".git") {
        common.parent().map(Path::to_path_buf)
    } else {
        Some(common)
    }
}

#[derive(Default)]
struct Switches {
    /// Skill name to (enabled, only the person may run it).
    overrides: HashMap<String, (bool, bool)>,
    plugins: HashMap<String, bool>,
    managed_plugins: HashSet<String>,
    synced_plugins_hidden: bool,
    synced_skills_hidden: bool,
    skills_dir_plugins_blocked: bool,
}

const LOCKABLE_CUSTOMIZATIONS: &[&str] = &["agents", "hooks", "mcp", "skills"];

fn is_skills_dir_source(value: &Value) -> bool {
    value.get("source").and_then(Value::as_str) == Some("skills-dir")
}

/// Claude treats an invalid lock or allowlist in managed settings as restrictive.
fn blocks_skills_dir_plugins(settings: &Map<String, Value>) -> bool {
    let locked_blocks = match settings.get("strictPluginOnlyCustomization") {
        None => false,
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .any(|kind| LOCKABLE_CUSTOMIZATIONS.contains(&kind)),
        Some(Value::Bool(false)) => false,
        Some(_) => true,
    };
    let allowed_blocks = match settings.get("strictKnownMarketplaces") {
        None => false,
        Some(Value::Array(items)) => !items.iter().any(is_skills_dir_source),
        Some(_) => true,
    };
    let blocked_blocks = settings
        .get("blockedMarketplaces")
        .and_then(Value::as_array)
        .is_some_and(|items| items.iter().any(is_skills_dir_source));
    locked_blocks || allowed_blocks || blocked_blocks
}

/// Reads the `--settings` launch argument as inline JSON or a file relative to `cwd`.
fn read_launch_arg_settings(search: &Search<'_>) -> Option<Map<String, Value>> {
    let tokens = tokenize(search.launch_args);
    let mut raw: Option<String> = None;
    let mut index = 0;
    while index < tokens.len() && tokens[index] != "--" {
        let token = &tokens[index];
        index += 1;
        if let Some(value) = token.strip_prefix("--settings=") {
            raw = Some(value.to_string());
        } else if token == "--settings" {
            if let Some(next) = tokens.get(index)
                && !next.starts_with("--")
            {
                raw = Some(next.clone());
                index += 1;
            }
        } else if token == "--append-system-prompt" && tokens.get(index).is_some() {
            index += 1;
        }
    }
    let trimmed = raw?.trim().to_string();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('{') {
        return serde_json::from_str::<Value>(&trimmed)
            .ok()
            .and_then(|v| v.as_object().cloned());
    }
    let base = search.cwd.map_or_else(|| Path::new("."), Path::new);
    let file = resolve(base, &expand_home(&trimmed, search.home));
    read_object(&file)
}

/// Plugin names compare without case.
fn plugin_key(name: &str) -> String {
    name.to_lowercase()
}

/// The CLI checks a file's whole override map, so one bad entry drops them all
/// along with the rest of that file's switches.
fn overrides(settings: &Map<String, Value>) -> Option<Vec<(String, (bool, bool))>> {
    let Some(value) = settings.get("skillOverrides") else {
        return Some(Vec::new());
    };
    value
        .as_object()?
        .iter()
        .map(|(name, value)| {
            let parsed = match value.as_str()? {
                "off" => (false, false),
                "user-invocable-only" => (true, true),
                "on" | "name-only" => (true, false),
                _ => return None,
            };
            Some((name.clone(), parsed))
        })
        .collect()
}

fn switches(search: &Search<'_>, config: &Path) -> Switches {
    let cwd = search.cwd.map(Path::new);
    let root = cwd.and_then(repository_root);
    let managed = managed_settings(search.environment);
    let project = cwd.map(|cwd| cwd.join(".claude").join("settings.json"));
    let mut paths = vec![config.join("settings.json")];
    if let Some(cwd) = cwd {
        paths.push(cwd.join(".claude").join("settings.json"));
        paths.push(cwd.join(".claude").join("settings.local.json"));
        if let Some(root) = root.filter(|root| folded(root) != folded(&normalize(cwd))) {
            paths.push(root.join(".claude").join("settings.local.json"));
        }
    }
    paths.extend(managed.iter().cloned());
    let launch_arg = read_launch_arg_settings(search);
    let mut sources: Vec<(Option<PathBuf>, Map<String, Value>)> = paths
        .into_iter()
        .filter_map(|path| read_object(&path).map(|settings| (Some(path), settings)))
        .collect();
    if let Some(settings) = launch_arg {
        // `--settings` outranks project/local settings and yields to managed policy.
        let managed_at = sources
            .iter()
            .position(|(p, _)| p.as_ref().is_some_and(|path| managed.contains(path)))
            .unwrap_or(sources.len());
        sources.insert(managed_at, (None, settings));
    }
    let mut out = Switches::default();
    for (path_opt, settings) in sources {
        if path_opt.as_ref().is_some_and(|path| managed.contains(path))
            && blocks_skills_dir_plugins(&settings)
        {
            out.skills_dir_plugins_blocked = true;
        }
        let Some(skill_overrides) = overrides(&settings) else {
            continue;
        };
        let plugins = match settings.get("enabledPlugins") {
            None => None,
            Some(Value::Object(plugins)) => Some(plugins),
            Some(_) => continue,
        };
        out.overrides.extend(skill_overrides);
        for (key, enabled) in plugins.into_iter().flatten() {
            match enabled.as_bool() {
                Some(enabled) => {
                    out.plugins.insert(key.clone(), enabled);
                    if path_opt.as_ref().is_some_and(|path| managed.contains(path))
                        && let Some((name, _)) = key.split_once('@')
                    {
                        out.managed_plugins.insert(plugin_key(name));
                    }
                }
                // Other forms replace lower values without enabling here.
                None => {
                    out.plugins.remove(key);
                }
            }
        }
        // Claude ignores these switches in shared project settings.
        if project.as_ref() != path_opt.as_ref() {
            let off = |name: &str| settings.get(name) == Some(&Value::Bool(false));
            out.synced_plugins_hidden |= off("syncClaudeAiPlugins");
            out.synced_skills_hidden |= off("syncClaudeAiSkills");
        }
    }
    out
}

/// `CLAUDE_CODE_PLUGIN_DIRS` as the user's and managed settings give it.
fn settings_plugin_directories(search: &Search<'_>, config: &Path) -> Option<String> {
    let mut out = None;
    for path in
        std::iter::once(config.join("settings.json")).chain(managed_settings(search.environment))
    {
        if let Some(Value::String(directories)) = read_object(&path)
            .and_then(|settings| settings.get("env")?.get("CLAUDE_CODE_PLUGIN_DIRS").cloned())
        {
            out = Some(directories);
        }
    }
    out
}

struct Root {
    directory: PathBuf,
    scope: &'static str,
    prefix: Option<String>,
    synced: bool,
}

struct Manifest {
    name: Option<String>,
    skills: Option<Vec<String>>,
    default_enabled: Option<Value>,
}

fn strings(value: &Value) -> Option<Vec<String>> {
    match value {
        Value::String(one) => Some(vec![one.clone()]),
        Value::Array(many) => many
            .iter()
            .map(|one| one.as_str().map(String::from))
            .collect(),
        _ => None,
    }
}

fn manifest(plugin: &Path) -> Option<Manifest> {
    let value = read_json(&plugin.join(".claude-plugin").join("plugin.json"))?;
    let object = value.as_object()?;
    let name = match object.get("name") {
        None => None,
        Some(Value::String(name)) if !name.is_empty() => Some(name.clone()),
        Some(_) => return None,
    };
    let skills = match object.get("skills") {
        None => None,
        Some(value) => Some(strings(value)?),
    };
    Some(Manifest {
        name,
        skills,
        default_enabled: object.get("defaultEnabled").cloned(),
    })
}

/// Declared skill folders that are inside the install, through links too.
fn contained(install: &Path, declared: &[String]) -> Vec<PathBuf> {
    let Some(canonical) = real(install) else {
        return Vec::new();
    };
    declared
        .iter()
        .map(|relative| resolve(install, relative))
        .filter(|directory| {
            inside(&normalize(install), directory)
                && real(directory).is_some_and(|real| inside(&canonical, &real))
        })
        .collect()
}

fn plugin_roots(
    install: &Path,
    scope: &'static str,
    prefix: &str,
    manifest: Option<&Manifest>,
    entry_skills: Option<&[String]>,
) -> Vec<Root> {
    let root = |directory: PathBuf| Root {
        directory,
        scope,
        prefix: Some(prefix.to_string()),
        synced: false,
    };
    let install = normalize(install);
    let default = install.join("skills");
    // A marketplace entry's own list replaces the plugin's skills.
    let listed = entry_skills.map_or_else(Vec::new, |skills| contained(&install, skills));
    if !listed.is_empty() {
        return listed
            .into_iter()
            .map(|directory| {
                root(if directory == install {
                    default.clone()
                } else {
                    directory
                })
            })
            .collect();
    }
    let mut roots = Vec::new();
    let has_default = default.exists();
    if has_default {
        roots.push(root(default));
    }
    let declared = manifest.and_then(|manifest| manifest.skills.as_deref());
    if declared.is_none() && !has_default && install.join("SKILL.md").exists() {
        roots.push(root(install.clone()));
    }
    roots.extend(
        contained(&install, declared.unwrap_or_default())
            .into_iter()
            .map(root),
    );
    roots
}

fn uuid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

/// The `<org>_<account>` folder Claude syncs the signed-in account into.
fn synced_bucket(search: &Search<'_>, config: &Path) -> Option<String> {
    let own_config = !search.home_path.trim().is_empty()
        || lookup(search.environment, "CLAUDE_CONFIG_DIR")
            .is_some_and(|value| !value.trim().is_empty());
    let account_file = if own_config {
        config.join(".claude.json")
    } else {
        Path::new(search.home).join(".claude.json")
    };
    let account = read_json(&account_file)
        .and_then(|config| config.get("oauthAccount").cloned())
        .filter(|account| !account.is_null());
    let organization = lookup(search.environment, "CLAUDE_CODE_ORGANIZATION_UUID")
        .map(String::from)
        .or_else(|| {
            account.as_ref()?["organizationUuid"]
                .as_str()
                .map(String::from)
        })?;
    let injected = lookup(search.environment, "CLAUDE_CODE_OAUTH_TOKEN")
        .is_some_and(|token| !token.is_empty());
    let account = match account {
        Some(account) if !injected => account["accountUuid"].as_str()?.to_string(),
        _ => lookup(search.environment, "CLAUDE_CODE_ACCOUNT_UUID")
            .filter(|id| uuid(id))
            .unwrap_or("unbound")
            .to_string(),
    };
    if !uuid(&organization) || (account != "unbound" && !uuid(&account)) {
        return None;
    }
    Some(format!(
        "{}_{}",
        organization.to_lowercase(),
        account.to_lowercase()
    ))
}

/// The names of a folder's entries that could hold a skill or a plugin.
fn folders(directory: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(directory)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| !kind.is_file()))
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// Every `--plugin-dir` of the launch arguments; the flag may repeat.
pub(crate) fn plugin_directories(launch_args: &str) -> Vec<String> {
    let tokens = tokenize(launch_args);
    let mut given = Vec::new();
    let mut index = 0;
    while index < tokens.len() && tokens[index] != "--" {
        let token = &tokens[index];
        index += 1;
        if !token.starts_with("--") || token.contains('=') {
            given.extend(token.strip_prefix("--plugin-dir=").map(String::from));
            continue;
        }
        let next = tokens.get(index);
        let takes =
            next.is_some_and(|next| !next.starts_with("--") || token == "--append-system-prompt");
        if takes {
            if token == "--plugin-dir" {
                given.extend(next.cloned());
            }
            index += 1;
        }
    }
    given
}

/// Every folder of `--add-dir`, which takes several.
pub(crate) fn added_directories(launch_args: &str) -> Vec<String> {
    let mut collecting = false;
    let mut added = Vec::new();
    for token in tokenize(launch_args) {
        if token == "--" {
            break;
        }
        if token == "--add-dir" {
            collecting = true;
        } else if let Some(directory) = token.strip_prefix("--add-dir=") {
            added.push(directory.to_string());
            collecting = false;
        } else if token.starts_with('-') {
            collecting = false;
        } else if collecting {
            added.push(token);
        }
    }
    added
}

/// Plugin folders Claude loads inline, from `--plugin-dir` and then
/// `CLAUDE_CODE_PLUGIN_DIRS`.
fn inline_plugins(
    search: &Search<'_>,
    switches: &Switches,
    environment_directories: Option<&str>,
) -> (Vec<Root>, HashSet<String>) {
    let cwd = search.cwd.map(Path::new);
    let given = plugin_directories(search.launch_args);
    let separator = if cfg!(windows) { ';' } else { ':' };
    let directories = given
        .iter()
        .filter(|directory| {
            !directory.is_empty() && (cwd.is_some() || Path::new(directory).is_absolute())
        })
        .map(|directory| resolve(cwd.unwrap_or(Path::new(".")), directory))
        .chain(
            environment_directories
                .unwrap_or_default()
                .split(separator)
                .map(|entry| expand_home(entry.trim(), search.home))
                .filter(|directory| Path::new(directory).is_absolute())
                .map(|directory| normalize(Path::new(&directory))),
        );
    let mut roots = Vec::new();
    let mut names = HashSet::new();
    let mut seen = HashSet::new();
    for directory in directories {
        let is_plugin = directory
            .join(".claude-plugin")
            .join("plugin.json")
            .exists()
            || directory.join("skills").exists()
            || directory.join("SKILL.md").exists();
        let installs = if is_plugin {
            vec![directory]
        } else {
            folders(&directory)
                .into_iter()
                .map(|child| directory.join(child))
                .filter(|child| child.join(".claude-plugin").join("plugin.json").exists())
                .collect()
        };
        for install in installs {
            if !seen.insert(install.clone()) {
                continue;
            }
            let manifest = manifest(&install);
            let prefix = manifest
                .as_ref()
                .and_then(|manifest| manifest.name.clone())
                .unwrap_or_else(|| {
                    install
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_default()
                });
            let setting = switches.plugins.get(&format!("{prefix}@inline"));
            let off_by_default = manifest
                .as_ref()
                .is_some_and(|manifest| manifest.default_enabled == Some(Value::Bool(false)));
            // Managed entries lock the name against inline copies.
            if setting == Some(&false)
                || (setting.is_none() && off_by_default)
                || switches.managed_plugins.contains(&plugin_key(&prefix))
            {
                continue;
            }
            names.insert(plugin_key(&prefix));
            roots.extend(plugin_roots(
                &install,
                "user",
                &prefix,
                manifest.as_ref(),
                None,
            ));
        }
    }
    (roots, names)
}

/// What a marketplace says about one of its plugins: the live folder of a local
/// one, and the skills it lists.
fn marketplace_entry(
    known: &Value,
    marketplace: &str,
    plugin: &str,
) -> (Option<PathBuf>, Option<Vec<String>>) {
    let known = &known[marketplace];
    let Some(location) = known["installLocation"]
        .as_str()
        .filter(|location| !location.is_empty())
    else {
        return (None, None);
    };
    let manifest = read_json(
        &Path::new(location)
            .join(".claude-plugin")
            .join("marketplace.json"),
    )
    .unwrap_or_default();
    let entry = manifest["plugins"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|entry| entry["name"] == plugin && entry.get("source").is_some());
    let Some((entry, source)) = entry.and_then(|entry| Some((entry, entry["source"].as_str()?)))
    else {
        return (None, None);
    };
    let local = known["source"]["source"] == "directory";
    let location = normalize(Path::new(location));
    let live = local
        .then(|| resolve(&location, source))
        .filter(|path| inside(&location, path));
    // The entry's skills count only when its source is the marketplace itself.
    let at_root = source
        .split(['\\', '/'])
        .all(|segment| segment.is_empty() || segment == ".");
    let skills = entry.get("skills").and_then(strings).filter(|_| at_root);
    (live, skills)
}

/// Folders in the personal skills directory that Claude adopts as `<name>@skills-dir` plugins.
fn skills_dir_plugins(
    config: &Path,
    switches: &Switches,
    claimed: &mut HashSet<String>,
) -> Vec<Root> {
    if switches.skills_dir_plugins_blocked {
        return Vec::new();
    }
    let directory = config.join("skills");
    let mut roots = Vec::new();
    for entry in folders(&directory) {
        if entry.starts_with('.') || entry == "synced" {
            continue;
        }
        let plugin_path = directory.join(&entry);
        let Some(manifest) = manifest(&plugin_path) else {
            continue;
        };
        let Some(name) = manifest.name.clone() else {
            continue;
        };
        let default_enabled = match &manifest.default_enabled {
            None => true,
            Some(Value::Bool(b)) => *b,
            Some(_) => continue,
        };
        let enabled = switches
            .plugins
            .get(&format!("{name}@skills-dir"))
            .copied()
            .unwrap_or(default_enabled);
        if !enabled {
            continue;
        }
        let key = plugin_key(&name);
        if claimed.contains(&key) || switches.managed_plugins.contains(&key) {
            continue;
        }
        claimed.insert(key);
        // The folder's own SKILL.md is already an ordinary personal skill.
        for root in plugin_roots(&plugin_path, "user", &name, Some(&manifest), None) {
            if root.directory != plugin_path {
                roots.push(root);
            }
        }
    }
    roots
}

fn installed_plugins(
    search: &Search<'_>,
    config: &Path,
    switches: &Switches,
    inline: &HashSet<String>,
    bucket: Option<&str>,
) -> Vec<Root> {
    let cwd = search.cwd.map(Path::new);
    let base = cwd.map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    let plugins = lookup(search.environment, "CLAUDE_CODE_PLUGIN_CACHE_DIR")
        .filter(|path| !path.is_empty())
        .map_or_else(
            || config.join("plugins"),
            |path| resolve(&base, &expand_home(path, search.home)),
        );
    let installed = read_json(&plugins.join("installed_plugins.json")).unwrap_or_default();
    let known = read_json(&plugins.join("known_marketplaces.json")).unwrap_or_default();
    // An enabled inline plugin replaces installed and synced ones of its name.
    let mut claimed = inline.clone();
    let workspace = cwd.map(|cwd| real(cwd).unwrap_or_else(|| normalize(cwd)));
    let repository = workspace.as_deref().and_then(plugin_repository_root);
    let mut roots = Vec::new();
    let mut records: Vec<(&String, &Vec<Value>)> = installed["plugins"]
        .as_object()
        .filter(|plugins| plugins.values().all(Value::is_array))
        .into_iter()
        .flatten()
        .filter_map(|(key, entries)| Some((key, entries.as_array()?)))
        .collect();
    records.sort_by(|a, b| a.0.cmp(b.0));
    for (key, entries) in records {
        if switches.plugins.get(key) != Some(&true) {
            continue;
        }
        let applicable: Vec<(&str, &str)> = entries
            .iter()
            .filter_map(|record| {
                let scope = record["scope"].as_str()?;
                let install = record["installPath"]
                    .as_str()
                    .filter(|path| !path.is_empty())?;
                match record.get("projectPath") {
                    None => {}
                    Some(Value::String(path)) if !path.is_empty() => {}
                    Some(_) => return None,
                }
                match scope {
                    "user" | "managed" => Some((scope, install)),
                    "project" | "local" => {
                        let project = normalize(Path::new(record["projectPath"].as_str()?));
                        let workspace = workspace.as_ref()?;
                        let same = project == *workspace
                            || repository.as_ref().is_some_and(|repository| {
                                plugin_repository_root(&project).as_ref() == Some(repository)
                            });
                        same.then_some((scope, install))
                    }
                    _ => None,
                }
            })
            .collect();
        // Registry order, preferring the first install that is there.
        let existing = applicable
            .iter()
            .find(|(_, install)| resolve(&base, install).exists());
        let Some((scope, install)) = existing.or_else(|| applicable.first()).copied() else {
            continue;
        };
        let (live, entry_skills) = match key.rfind('@') {
            Some(at) if at > 0 => marketplace_entry(&known, &key[at + 1..], &key[..at]),
            _ => (None, None),
        };
        let install = live
            .filter(|path| path.exists())
            .unwrap_or_else(|| resolve(&base, install));
        let manifest = manifest(&install);
        let prefix = manifest
            .as_ref()
            .and_then(|manifest| manifest.name.clone())
            .unwrap_or_else(|| key.split('@').next().unwrap_or_default().to_string());
        if prefix.is_empty() || inline.contains(&plugin_key(&prefix)) {
            continue;
        }
        // A record whose install is gone claims no name.
        if existing.is_some() {
            claimed.insert(plugin_key(&prefix));
        }
        let scope = if scope == "user" || scope == "managed" {
            "user"
        } else {
            "project"
        };
        roots.extend(plugin_roots(
            &install,
            scope,
            &prefix,
            manifest.as_ref(),
            entry_skills.as_deref(),
        ));
    }
    roots.extend(skills_dir_plugins(config, switches, &mut claimed));
    let Some(bucket) = bucket else {
        return roots;
    };
    let synced = config.join("plugins").join("synced");
    if !synced.join(format!(".bucket-{bucket}")).exists() {
        return roots;
    }
    let disabled: HashSet<String> = switches
        .plugins
        .iter()
        .filter(|(_, enabled)| !**enabled)
        .filter_map(|(key, _)| key.strip_suffix("@synced").map(plugin_key))
        .collect();
    let folder = synced.join(bucket);
    let listed = read_json(&folder.join("manifest.json")).unwrap_or_default();
    for row in listed["plugins"].as_array().into_iter().flatten() {
        let (Some(_), Some(name)) = (row["pluginId"].as_str(), row["name"].as_str()) else {
            continue;
        };
        // Reserved characters become `_`; trailing dots and spaces go.
        let directory = name
            .replace(['<', '>', ':', '"', '|', '?', '*', '\\', '/'], "_")
            .trim_end_matches(['.', ' '])
            .to_string();
        if directory.is_empty() || directory.starts_with('.') {
            continue;
        }
        let path = match row["generation"].as_f64() {
            Some(generation) if generation.fract() == 0.0 && generation >= 2.0 => {
                folder.join(format!("{directory}~g{}", generation as i64))
            }
            _ => folder.join(&directory),
        };
        let manifest = manifest(&path);
        let prefix = manifest
            .as_ref()
            .and_then(|manifest| manifest.name.clone())
            .unwrap_or(directory);
        let key = plugin_key(&prefix);
        if claimed.contains(&key) || disabled.contains(&key) {
            continue;
        }
        claimed.insert(key);
        roots.extend(plugin_roots(
            &path,
            "user",
            &prefix,
            manifest.as_ref(),
            None,
        ));
    }
    roots
}

#[derive(Default)]
struct Frontmatter {
    name: Option<String>,
    description: Option<String>,
    user_invocation_only: bool,
    user_invocable: bool,
}

fn yaml(text: &str) -> Option<Vec<Yaml>> {
    YamlLoader::load_from_str(text)
        .ok()
        .filter(|documents| documents.len() < 2)
}

/// YAML 1.1's booleans, which Claude accepts.
fn yaml_bool(value: &Yaml) -> Option<bool> {
    match value {
        Yaml::Boolean(value) => Some(*value),
        Yaml::Integer(1) => Some(true),
        Yaml::Integer(0) => Some(false),
        Yaml::String(value) => match value.trim().to_lowercase().as_str() {
            "true" | "yes" | "on" | "y" => Some(true),
            "false" | "no" | "off" | "n" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// Splits a `key: value` line at the value, for keys of `key_byte`.
fn key_value(line: &str, key_byte: fn(u8) -> bool) -> Option<(&str, &str)> {
    let colon = line.find(':')?;
    if colon == 0 || !line.as_bytes()[..colon].iter().all(|b| key_byte(*b)) {
        return None;
    }
    let after = &line[colon + 1..];
    let value = after.trim_start_matches([' ', '\t']);
    (value.len() < after.len()).then(|| (&line[..line.len() - value.len()], value))
}

/// Where a ` #` comment starts in a value.
fn comment_at(value: &str) -> Option<usize> {
    value
        .as_bytes()
        .windows(2)
        .position(|pair| matches!(pair[0], b' ' | b'\t') && pair[1] == b'#')
}

fn colon_space(value: &str) -> bool {
    value.contains(": ") || value.contains(":\t")
}

fn quoted(value: &str) -> String {
    Value::from(value).to_string()
}

/// `quoteColonPlainScalars`.
fn quote_colons(line: &str) -> Option<String> {
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
    let (prefix, value) = key_value(line, word)?;
    let raw = &value[..comment_at(value).unwrap_or(value.len())];
    let scalar = raw.trim_end_matches([' ', '\t']);
    let mut first = scalar.chars();
    let structural = match first.next() {
        Some(
            '"' | '\'' | '[' | ']' | '{' | '}' | '|' | '>' | '&' | '*' | '!' | '#' | '%' | '@'
            | '`',
        ) => true,
        Some('-' | '?' | ':') => matches!(first.next(), None | Some(' ' | '\t')),
        _ => false,
    };
    if !colon_space(raw) || structural {
        return None;
    }
    Some(format!(
        "{prefix}{}{}",
        quoted(scalar),
        &value[scalar.len()..]
    ))
}

/// A block header or a whole quoted value, with perhaps a comment.
fn left_alone(value: &str) -> bool {
    let tail_is_comment = |tail: &str| {
        tail.is_empty() || (tail.starts_with([' ', '\t']) && tail.trim_start().starts_with('#'))
    };
    let mut chars = value.char_indices();
    match chars.next() {
        Some((_, '|' | '>')) => {
            let rest = &value[1..];
            let indicators = rest
                .find(|c: char| !matches!(c, '1'..='9' | '+' | '-'))
                .unwrap_or(rest.len());
            let header = &rest[..indicators];
            let digits = header.chars().filter(char::is_ascii_digit).count();
            digits <= 1 && header.len() - digits <= 1 && tail_is_comment(&rest[indicators..])
        }
        Some((_, quote @ ('"' | '\''))) => {
            let mut escaped = false;
            while let Some((at, c)) = chars.next() {
                if escaped {
                    escaped = false;
                } else if c == '\\' && quote == '"' {
                    escaped = true;
                } else if c == quote {
                    if quote == '\'' && value[at + 1..].starts_with('\'') {
                        chars.next();
                        continue;
                    }
                    return tail_is_comment(&value[at + 1..]);
                }
            }
            false
        }
        Some((_, '#')) => true,
        Some((_, '!' | '&' | '*')) => {
            let token = value.split(char::is_whitespace).next().unwrap_or_default();
            token.starts_with('!') || token.len() > 1
        }
        _ => false,
    }
}

/// `quoteSpecialValues`.
fn quote_special(line: &str) -> Option<String> {
    let word = |b: u8| b.is_ascii_alphabetic() || b == b'_' || b == b'-';
    let (prefix, value) = key_value(line, word)?;
    let trimmed = value.trim_end();
    if trimmed.is_empty() || left_alone(trimmed) {
        return None;
    }
    let scalar = match comment_at(trimmed) {
        Some(at) => trimmed[..at].trim_end_matches([' ', '\t']),
        None => trimmed,
    };
    let special = scalar.contains([
        '{', '}', '[', ']', '*', '&', '#', '!', '|', '>', '%', '@', '`',
    ]);
    if !special && !colon_space(scalar) {
        return None;
    }
    Some(format!(
        "{prefix}{}{}",
        quoted(scalar),
        &trimmed[scalar.len()..]
    ))
}

fn each_line(text: &str, change: fn(&str) -> Option<String>) -> String {
    text.split('\n')
        .map(|line| {
            let (line, end) = match line.strip_suffix('\r') {
                Some(line) => (line, "\r"),
                None => (line, ""),
            };
            change(line).unwrap_or_else(|| line.to_string()) + end
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The block between the leading `---` lines.
fn frontmatter_block(contents: &str) -> Option<&str> {
    let body = contents
        .strip_prefix("---\r\n")
        .or_else(|| contents.strip_prefix("---\n"))?;
    let mut start = 0;
    while let Some(found) = body[start..].find("\n---") {
        let at = start + found;
        let after = &body[at + 4..];
        if after.is_empty() || after.starts_with('\n') || after.starts_with("\r\n") {
            let block = &body[..at];
            return Some(block.strip_suffix('\r').unwrap_or(block));
        }
        start = at + 1;
    }
    None
}

/// `None` when the frontmatter cannot be read at all.
fn frontmatter(contents: &str) -> Option<Frontmatter> {
    let Some(block) = frontmatter_block(contents) else {
        return Some(Frontmatter {
            user_invocable: true,
            ..Frontmatter::default()
        });
    };
    let documents = yaml(block).or_else(|| {
        let repaired = each_line(block, quote_colons);
        yaml(&repaired).or_else(|| yaml(&each_line(&repaired, quote_special)))
    })?;
    let document = documents.into_iter().next()?;
    if !matches!(document, Yaml::Hash(_) | Yaml::Array(_)) {
        return None;
    }
    let field = |name: &str| &document[name];
    let text = |name: &str| {
        field(name)
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(String::from)
    };
    Some(Frontmatter {
        name: text("name"),
        description: text("description"),
        user_invocation_only: yaml_bool(field("disable-model-invocation")) == Some(true),
        user_invocable: yaml_bool(field("user-invocable")) != Some(false),
    })
}

fn reserved(name: &str) -> bool {
    let name = name.to_lowercase();
    name == SYNCED_PREFIX || name.starts_with(&format!("{SYNCED_PREFIX}:"))
}

/// Every skill Claude would list here. The first of a name wins: managed, then
/// the user's, then the project's, then plugins'.
pub fn discover(search: Search<'_>) -> Vec<Skill> {
    let config = config_directory(&search);
    let switches = switches(&search, &config);
    let synced_plugins =
        !switches.synced_plugins_hidden && config.join("plugins").join("synced").exists();
    let plugin_bucket = synced_plugins
        .then(|| synced_bucket(&search, &config))
        .flatten();
    // Claude applies its settings `env` over the inherited environment.
    let environment_directories = settings_plugin_directories(&search, &config)
        .or_else(|| lookup(search.environment, "CLAUDE_CODE_PLUGIN_DIRS").map(String::from));
    let (inline_roots, inline_names) =
        inline_plugins(&search, &switches, environment_directories.as_deref());
    let local = |directory: PathBuf, scope: &'static str| Root {
        directory,
        scope,
        prefix: None,
        synced: false,
    };
    let mut roots = Vec::new();
    if let Some(managed) = managed_directory(search.environment) {
        roots.push(local(managed.join(".claude").join("skills"), "user"));
    }
    roots.push(local(config.join("skills"), "user"));
    let cwd = search.cwd.map(Path::new);
    if let Some(cwd) = cwd {
        roots.push(local(cwd.join(".claude").join("skills"), "project"));
    }
    let added = added_directories(search.launch_args);
    for directory in added {
        if directory.is_empty() || (cwd.is_none() && !Path::new(&directory).is_absolute()) {
            continue;
        }
        let directory = resolve(cwd.unwrap_or(Path::new(".")), &directory);
        roots.push(local(directory.join(".claude").join("skills"), "project"));
    }
    // Ahead of plugins: `anthropic-skills:` names belong to synced skills.
    if !switches.synced_skills_hidden
        && let Some(bucket) = synced_bucket(&search, &config)
    {
        let synced = config.join("skills").join("synced");
        if synced.join(format!(".bucket-{bucket}")).exists() {
            roots.push(Root {
                directory: synced.join(bucket),
                scope: "user",
                prefix: Some(SYNCED_PREFIX.to_string()),
                synced: true,
            });
        }
    }
    roots.extend(inline_roots);
    roots.extend(installed_plugins(
        &search,
        &config,
        &switches,
        &inline_names,
        plugin_bucket.as_deref(),
    ));

    let mut skills: Vec<Skill> = Vec::new();
    let mut seen = HashSet::new();
    for root in roots {
        let single = root.prefix.is_some() && root.directory.join("SKILL.md").exists();
        let entries = if single {
            root.directory
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .into_iter()
                .collect()
        } else {
            folders(&root.directory)
        };
        for entry in entries {
            let path = if single {
                root.directory.join("SKILL.md")
            } else {
                root.directory.join(&entry).join("SKILL.md")
            };
            let Some(contents) = read(&path) else {
                continue;
            };
            let Some(matter) = frontmatter(&contents) else {
                continue;
            };
            let folder = entry.trim();
            if folder.is_empty() {
                continue;
            }
            let name = match &root.prefix {
                None => {
                    if reserved(folder) || matter.name.as_deref().is_some_and(reserved) {
                        continue;
                    }
                    folder.to_string()
                }
                Some(prefix) => {
                    // A folder skill is called by its folder; only a lone
                    // SKILL.md by its name field.
                    let declared = matter
                        .name
                        .as_deref()
                        .filter(|_| single)
                        .map(|name| name.strip_prefix(&format!("{prefix}:")).unwrap_or(name));
                    let own = if root.synced {
                        entry.clone()
                    } else {
                        declared
                            .filter(|name| !name.is_empty())
                            .unwrap_or(&entry)
                            .chars()
                            .map(|c| {
                                if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                                    c
                                } else {
                                    '-'
                                }
                            })
                            .collect()
                    };
                    let name = format!("{prefix}:{own}");
                    // Only names a `$` mention can carry are listed.
                    let written = format!("${name}");
                    if mentions(&written).first().map(|found| found.name) != Some(name.as_str()) {
                        continue;
                    }
                    name
                }
            };
            if !seen.insert(name.clone()) {
                continue;
            }
            // Plugin skills ignore the overrides.
            let switched = match &root.prefix {
                None => switches.overrides.get(&name),
                Some(_) if root.synced => switches
                    .overrides
                    .get(&name)
                    .or_else(|| switches.overrides.get(folder)),
                Some(_) => None,
            };
            skills.push(Skill {
                name,
                path: path.to_string_lossy().into_owned(),
                enabled: switched.is_none_or(|(enabled, _)| *enabled),
                scope: root.scope,
                description: matter.description,
                user_invocation_only: matter.user_invocation_only
                    || switched.is_some_and(|(_, only)| *only),
                user_invocable: matter.user_invocable,
            });
        }
    }
    skills.sort_by_key(|skill| (skill.name.to_lowercase(), skill.name.clone()));
    skills
}

/// The skills a message may name: on, and open to the person.
pub fn invocable(search: Search<'_>) -> HashMap<String, Skill> {
    discover(search)
        .into_iter()
        .filter(|skill| skill.enabled && skill.user_invocable)
        .map(|skill| (skill.name.clone(), skill))
        .collect()
}

/// A `$name` in a prompt, by byte offsets.
struct Mention<'a> {
    name: &'a str,
    start: usize,
    end: usize,
}

fn currency(c: char) -> bool {
    matches!(
        c,
        '$' | '\u{a2}'..='\u{a5}'
            | '\u{58f}'
            | '\u{60b}'
            | '\u{7fe}'..='\u{7ff}'
            | '\u{9f2}'..='\u{9f3}'
            | '\u{9fb}'
            | '\u{af1}'
            | '\u{bf9}'
            | '\u{e3f}'
            | '\u{17db}'
            | '\u{20a0}'..='\u{20c0}'
            | '\u{a838}'
            | '\u{fdfc}'
            | '\u{fe69}'
            | '\u{ff04}'
            | '\u{ffe0}'..='\u{ffe1}'
            | '\u{ffe5}'..='\u{ffe6}'
    )
}

/// Punctuation of scripts written without spaces (`SCRIPT_PUNCTUATION`).
fn script_punctuation(c: char) -> bool {
    match c {
        '\u{60c}' | '\u{61b}' | '\u{61f}' | '\u{6d4}' => true,
        // The block without its space, marks, letters and numbers.
        '\u{3001}'..='\u{303f}' => !matches!(
            c,
            '\u{3005}'..='\u{3007}'
                | '\u{3021}'..='\u{302f}'
                | '\u{3031}'..='\u{3035}'
                | '\u{3038}'..='\u{303c}'
        ),
        '\u{ff01}'..='\u{ffee}' => {
            !c.is_alphanumeric() && !matches!(c, '\u{ff9e}'..='\u{ff9f}' | '\u{ffa0}')
        }
        _ => false,
    }
}

/// Whether a mention may stop before `rest`.
fn boundary(rest: &str) -> bool {
    let ends = |rest: &str| {
        rest.chars()
            .next()
            .is_none_or(|c| c.is_whitespace() || script_punctuation(c))
    };
    if ends(rest) {
        return true;
    }
    for (at, c) in rest.char_indices() {
        if !"*~.,;:!?…)]}\"'’”»`".contains(c) {
            return false;
        }
        if ends(&rest[at + c.len_utf8()..]) {
            return true;
        }
    }
    false
}

fn name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
}

/// Whether `rest` reads as money, such as `20k` or `50-100k`.
fn amount(rest: &str) -> bool {
    let bytes = rest.as_bytes();
    let digit = |at: usize| bytes.get(at).is_some_and(u8::is_ascii_digit);
    // Every end one amount could have, starting at `from`.
    let ends = |from: usize| {
        let mut out = Vec::new();
        if !digit(from) {
            return out;
        }
        let mut at = from + 1;
        out.push(at);
        while bytes
            .get(at)
            .is_some_and(|b| b.is_ascii_digit() || *b == b'_')
        {
            at += 1;
            out.push(at);
        }
        match bytes.get(at) {
            Some(b'k' | b'K') => out.push(at + 1),
            Some(b'm' | b'M' | b'b' | b'B' | b't' | b'T') => {
                out.push(at + 1);
                if bytes.get(at + 1) == Some(&b'n') {
                    out.push(at + 2);
                }
            }
            Some(b'e' | b'E') => {
                let mut exponent = at + 1;
                while digit(exponent) {
                    exponent += 1;
                    out.push(exponent);
                }
            }
            _ => {}
        }
        out
    };
    let stops = |at: usize| {
        !bytes.get(at).is_some_and(|b| name_byte(*b))
            && !(bytes.get(at) == Some(&b':') && bytes.get(at + 1).is_some_and(|b| name_byte(*b)))
    };
    ends(0).into_iter().any(|end| {
        stops(end) || (bytes.get(end) == Some(&b'-') && ends(end + 1).into_iter().any(stops))
    })
}

/// The length of the longest skill name at the start of `rest` that may end
/// there.
fn name_length(rest: &str) -> Option<usize> {
    let bytes = rest.as_bytes();
    if !bytes.first().is_some_and(u8::is_ascii_alphanumeric) {
        return None;
    }
    let lettered = bytes
        .iter()
        .take_while(|b| name_byte(**b) || **b == b':')
        .any(u8::is_ascii_alphabetic);
    if !lettered || amount(rest) {
        return None;
    }
    let mut ends = Vec::new();
    let mut at = 1;
    ends.push(at);
    loop {
        match bytes.get(at) {
            Some(byte) if name_byte(*byte) => at += 1,
            Some(b':') if bytes.get(at + 1).is_some_and(|b| name_byte(*b)) => at += 2,
            _ => break,
        }
        ends.push(at);
    }
    ends.into_iter().rev().find(|end| boundary(&rest[*end..]))
}

fn mentions(text: &str) -> Vec<Mention<'_>> {
    let mut out: Vec<Mention<'_>> = Vec::new();
    for (at, sign) in text.char_indices() {
        if !currency(sign) || out.last().is_some_and(|last| at < last.end) {
            continue;
        }
        // Emphasis marks may wrap a mention.
        let before = text[..at].trim_end_matches(['*', '~']);
        let opens = before
            .chars()
            .next_back()
            .is_none_or(|c| c.is_whitespace() || script_punctuation(c));
        let after = at + sign.len_utf8();
        if opens && let Some(length) = name_length(&text[after..]) {
            out.push(Mention {
                name: &text[after..after + length],
                start: at,
                end: after + length,
            });
        }
    }
    out
}

/// Whether a prompt has anything that could name a skill.
pub fn has_mention(text: &str) -> bool {
    !mentions(text).is_empty()
}

/// A prompt split so Claude expands the skill it names: the command has to
/// start the last block, and everything after it is its arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dispatch {
    /// The whole prompt with mentions as `/name`; `None` when it opens with one.
    pub leading: Option<String>,
    pub command: String,
}

/// `planClaudeSkillDispatch`. Mentions before `from` stay plain text.
pub fn plan_dispatch(
    prompt: &str,
    skills: &HashMap<String, Skill>,
    from: usize,
) -> Option<Dispatch> {
    let found: Vec<(Mention<'_>, &Skill)> = mentions(prompt)
        .into_iter()
        .filter(|mention| mention.start >= from)
        .filter_map(|mention| skills.get(mention.name).map(|skill| (mention, skill)))
        .collect();
    let (last, _) = found.last()?;
    // Only the last one is expanded; an earlier one Claude may not run itself
    // is pointed at its file.
    let mut annotated = HashSet::from([last.name]);
    let mut inline = String::new();
    let mut cursor = 0;
    for (mention, skill) in &found {
        inline.push_str(&prompt[cursor..mention.start]);
        inline.push('/');
        inline.push_str(mention.name);
        if skill.user_invocation_only && annotated.insert(mention.name) {
            inline.push_str(&format!(
                " [The user invoked this skill. Follow the instructions at: {}]",
                skill.path
            ));
        }
        cursor = mention.end;
    }
    inline.push_str(&prompt[cursor..]);
    let trailing = &prompt[last.end..];
    // Claude splits command names on spaces.
    let gap = if trailing.starts_with(char::is_whitespace) || trailing.is_empty() {
        ""
    } else {
        " "
    };
    Some(Dispatch {
        leading: (!prompt[..last.start].trim().is_empty()).then(|| inline.trim_end().to_string()),
        command: format!("/{}{gap}{trailing}", last.name)
            .trim_end()
            .to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_skills_dir_plugins_and_respects_managed_locks() {
        let base =
            std::env::temp_dir().join(format!("ocean-claude-skills-dir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let config = base.join("claude-home");
        let plugin = config.join("skills").join("demo-wrapper");
        let skill_dir = plugin.join("skills").join("review");
        let _ = std::fs::create_dir_all(plugin.join(".claude-plugin"));
        let _ = std::fs::create_dir_all(&skill_dir);
        let _ = std::fs::write(
            plugin.join(".claude-plugin").join("plugin.json"),
            r#"{"name":"demo-tools"}"#,
        );
        let _ = std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\ndescription: Review changes.\n---\n",
        );

        let skills = discover(Search {
            home: &base.to_string_lossy(),
            home_path: &config.to_string_lossy(),
            cwd: None,
            launch_args: "",
            environment: &std::collections::BTreeMap::new(),
        });
        assert!(skills.iter().any(|s| s.name == "demo-tools:review"));

        let mut locked = Map::new();
        locked.insert("strictPluginOnlyCustomization".into(), Value::Bool(true));
        assert!(blocks_skills_dir_plugins(&locked));
        let mut allowed = Map::new();
        allowed.insert(
            "strictKnownMarketplaces".into(),
            Value::Array(vec![serde_json::json!({ "source": "skills-dir" })]),
        );
        assert!(!blocks_skills_dir_plugins(&allowed));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn discovers_plugin_skills_enabled_by_launch_settings_arg() {
        let base =
            std::env::temp_dir().join(format!("ocean-claude-settings-arg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let config = base.join("config");
        let plugin = config
            .join("plugins")
            .join("cache")
            .join("shop")
            .join("work")
            .join("1.0.0");
        let _ = std::fs::create_dir_all(plugin.join("skills").join("deploy"));
        let _ = std::fs::write(
            plugin.join("skills").join("deploy").join("SKILL.md"),
            "# Deploy",
        );
        let _ = std::fs::write(
            config.join("plugins").join("installed_plugins.json"),
            serde_json::json!({
                "plugins": {
                    "work@shop": [{ "scope": "user", "installPath": plugin.to_string_lossy() }]
                }
            })
            .to_string(),
        );
        let settings_path = base.join("work-settings.json");
        let _ = std::fs::write(&settings_path, r#"{"enabledPlugins":{"work@shop":true}}"#);
        let launch_args = format!("--settings {}", settings_path.display());
        let skills = discover(Search {
            home: &base.to_string_lossy(),
            home_path: &config.to_string_lossy(),
            cwd: None,
            launch_args: &launch_args,
            environment: &std::collections::BTreeMap::new(),
        });
        assert!(skills.iter().any(|s| s.name == "work:deploy"));
        let _ = std::fs::remove_dir_all(&base);
    }
}
