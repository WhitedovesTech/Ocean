//! Antigravity's workspace skill roots, configuration, and plugins.

use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{self, Read},
    path::{Component, Path, PathBuf},
};
use yaml_rust2::{Yaml, YamlLoader};

use super::{FolderScan, antigravity_profile_directory};
use crate::live::{ProviderConfig, env};

const MAX_FILE: usize = 1_000_000;
const MAX_BYTES: usize = 8_000_000;
const MAX_ENTRIES: usize = 10_000;

#[derive(Clone, Default)]
struct Filter {
    includes: Vec<Vec<String>>,
    excludes: Vec<String>,
}
impl Filter {
    fn matches(&self, name: &str) -> bool {
        self.includes
            .iter()
            .all(|group| group.iter().any(|s| s == name))
            && !self.excludes.iter().any(|s| s == name)
    }
    fn narrow(&self, entry: &Value) -> Self {
        let mut next = self.clone();
        let strings = |key: &str| {
            entry[key]
                .as_array()
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        };
        let include = strings("include_only");
        if !include.is_empty() {
            next.includes.push(include);
        }
        next.excludes.extend(strings("exclude"));
        next
    }
    fn empty(&self) -> bool {
        self.includes.is_empty() && self.excludes.is_empty()
    }
}

fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => (),
            Component::ParentDir => {
                out.pop();
            }
            _ => out.push(part.as_os_str()),
        }
    }
    out
}
fn resolve(base: &Path, value: &str, home: Option<&Path>) -> PathBuf {
    if let Some(home) = home {
        if value == "~" {
            return home.to_path_buf();
        }
        if let Some(tail) = value.strip_prefix("~/").or_else(|| {
            if cfg!(windows) {
                value.strip_prefix("~\\")
            } else {
                None
            }
        }) {
            return normalize(&home.join(tail));
        }
    }
    normalize(&base.join(value))
}
fn missing(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound
        || error.raw_os_error() == Some(if cfg!(windows) { 1921 } else { 40 })
}
fn meta(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match fs::metadata(path) {
        Ok(m) => Ok(Some(m)),
        Err(e) if missing(&e) => Ok(None),
        Err(e) => Err(e),
    }
}
fn entries(path: &Path) -> io::Result<Vec<fs::DirEntry>> {
    let read = match fs::read_dir(path) {
        Ok(r) => r,
        Err(e) if missing(&e) => return Ok(vec![]),
        Err(e) => return Err(e),
    };
    let mut result = read.collect::<Result<Vec<_>, _>>()?;
    result.sort_by_key(|entry| entry.file_name());
    Ok(result)
}
fn failsafe_frontmatter(block: &str) -> String {
    let lines: Vec<_> = block.lines().collect();
    lines
        .iter()
        .enumerate()
        .map(|(index, line)| {
            if lines
                .get(index + 1)
                .is_some_and(|next| next.starts_with([' ', '\t']))
            {
                return line.to_string();
            }
            let Some((key, rest)) = line.split_once(':') else {
                return line.to_string();
            };
            if key != "name" && key != "description" {
                return line.to_string();
            }
            if !rest.starts_with([' ', '\t']) {
                return line.to_string();
            }
            let value = rest.trim_start_matches([' ', '\t']);
            if value.is_empty()
                || matches!(
                    value.chars().next(),
                    Some(
                        '\"' | '\''
                            | '['
                            | ']'
                            | '{'
                            | '}'
                            | '|'
                            | '>'
                            | '&'
                            | '*'
                            | '!'
                            | '#'
                            | '%'
                            | '@'
                            | '`'
                    )
                )
                || ["- ", "? ", ": "]
                    .iter()
                    .any(|prefix| value.starts_with(*prefix))
            {
                return line.to_string();
            }
            let comment = value
                .as_bytes()
                .windows(2)
                .position(|c| matches!(c[0], b' ' | b'\t') && c[1] == b'#')
                .unwrap_or(value.len());
            let scalar = value[..comment].trim_end_matches([' ', '\t']);
            if scalar.is_empty() || matches!(scalar, "null" | "Null" | "NULL" | "~") {
                return line.to_string();
            }
            format!(
                "{key}: {}{}",
                serde_json::to_string(scalar).unwrap_or_default(),
                &value[scalar.len()..]
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}
fn escaped(name: &str) -> String {
    let mut out = String::new();
    for b in name.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~/,:;=@+$&".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Directory,
    AgentRoot,
    Child,
    Manifest,
}

struct Scan {
    bytes: usize,
    entries: usize,
    scanned: HashSet<PathBuf>,
    skills: HashMap<String, Value>,
}
impl Scan {
    fn new() -> Self {
        Self {
            bytes: MAX_BYTES,
            entries: MAX_ENTRIES,
            scanned: HashSet::new(),
            skills: HashMap::new(),
        }
    }
    fn file(&mut self, path: &Path) -> io::Result<Option<String>> {
        let Some(m) = meta(path)? else {
            return Ok(None);
        };
        if !m.is_file() {
            return Ok(None);
        }
        let limit = MAX_FILE.min(self.bytes);
        if m.len() > limit as u64 {
            return Err(io::Error::other("scan budget"));
        }
        let data = fs::read(path)?;
        self.bytes -= data.len();
        Ok(Some(String::from_utf8_lossy(&data).into_owned()))
    }
    fn skill(&mut self, path: &Path, scope: &str, plugin: Option<&str>) -> io::Result<()> {
        let Some(filename) = path.file_name().and_then(|s| s.to_str()) else {
            return Ok(());
        };
        if !filename.eq_ignore_ascii_case("skill.md") || !filename.ends_with(".md") {
            return Ok(());
        }
        let Some(m) = meta(path)? else { return Ok(()) };
        if !m.is_file() {
            return Ok(());
        }
        let limit = MAX_FILE.min(self.bytes);
        let mut file = fs::File::open(path)?;
        let mut bytes = Vec::new();
        let mut chunk = [0; 1024];
        loop {
            let size = file.read(&mut chunk[..(limit + 1 - bytes.len()).min(1024)])?;
            if size == 0 {
                break;
            }
            bytes.extend_from_slice(&chunk[..size]);
            let text = String::from_utf8_lossy(&bytes);
            let end = text
                .find("---")
                .and_then(|start| text[start + 3..].find("---").map(|n| start + 3 + n + 3));
            if let Some(end) = end {
                if end > limit {
                    return Err(io::Error::other("scan budget"));
                }
                break;
            }
            if bytes.len() > limit {
                return Err(io::Error::other("scan budget"));
            }
        }
        self.bytes = self.bytes.saturating_sub(bytes.len());
        let text = String::from_utf8_lossy(&bytes);
        let Some(start) = text.find("---") else {
            return Ok(());
        };
        let Some(end) = text[start + 3..].find("---") else {
            return Ok(());
        };
        let block = &text[start + 3..start + 3 + end];
        let fixed = failsafe_frontmatter(block);
        let parsed = if fixed.trim().is_empty() {
            Some(Yaml::Hash(Default::default()))
        } else {
            YamlLoader::load_from_str(&fixed)
                .ok()
                .filter(|documents| documents.len() <= 1)
                .and_then(|v| v.into_iter().next())
        };
        let map = match parsed {
            Some(Yaml::Hash(map)) => map,
            Some(Yaml::Null) => Default::default(),
            _ => return Ok(()),
        };
        let valid = |key: &str| {
            map.get(&Yaml::String(key.into()))
                .is_none_or(|v| matches!(v, Yaml::String(_) | Yaml::Null))
        };
        if !valid("name") || !valid("description") {
            return Ok(());
        }
        let field = |key: &str| map.get(&Yaml::String(key.into())).and_then(Yaml::as_str);
        let name = field("name")
            .filter(|s| !s.is_empty())
            .unwrap_or(&filename[..filename.len() - 3]);
        if name.is_empty() || name.trim() != name || self.skills.contains_key(name) {
            return Ok(());
        }
        let mut value =
            json!({"name":name,"path":path.to_string_lossy(),"scope":scope,"enabled":true});
        if let Some(description) = field("description")
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            value["description"] = json!(description);
        }
        if let Some(plugin) = plugin {
            value["displayName"] = json!(format!("{plugin}:{name}"));
        }
        self.skills.insert(name.into(), value);
        Ok(())
    }
    fn directory(
        &mut self,
        path: &Path,
        scope: &str,
        mode: Mode,
        filter: &Filter,
        plugin: Option<&str>,
    ) -> io::Result<()> {
        let Some(m) = meta(path)? else { return Ok(()) };
        if m.is_file() && mode == Mode::Manifest {
            if self.entries == 0 {
                return Err(io::Error::other("scan budget"));
            }
            self.entries -= 1;
            if path
                .parent()
                .and_then(Path::file_name)
                .and_then(|n| n.to_str())
                .is_some_and(|n| filter.matches(n))
            {
                self.skill(path, scope, plugin)?;
            }
            return Ok(());
        }
        if !m.is_dir() {
            return Ok(());
        }
        if plugin.is_none() && (mode == Mode::Directory || mode == Mode::Manifest) {
            let p = normalize(path);
            if self.scanned.contains(&p) {
                return Ok(());
            }
            if filter.empty() {
                self.scanned.insert(p);
            }
        }
        let mut all = entries(path)?;
        if all.len() > self.entries {
            return Err(io::Error::other("scan budget"));
        }
        self.entries -= all.len();
        if mode != Mode::AgentRoot
            && let Some(entry) = all.iter().find(|e| {
                e.file_name()
                    .to_string_lossy()
                    .eq_ignore_ascii_case("skill.md")
            })
        {
            if path
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| filter.matches(n))
            {
                self.skill(&entry.path(), scope, plugin)?;
            }
            return Ok(());
        }
        if mode != Mode::Child {
            all.sort_by_key(|entry| escaped(&entry.file_name().to_string_lossy()));
            for entry in all {
                let name = entry.file_name().to_string_lossy().into_owned();
                if filter.matches(&name) && !entry.file_type()?.is_file() {
                    self.directory(
                        &entry.path(),
                        scope,
                        Mode::Child,
                        &Filter::default(),
                        plugin,
                    )?;
                }
            }
        }
        Ok(())
    }
    fn config(
        &mut self,
        path: &Path,
        base: &Path,
        home: Option<&Path>,
        scope: &str,
        filter: &Filter,
        walk: (&HashSet<PathBuf>, usize),
    ) -> io::Result<()> {
        let (visited, depth) = walk;
        let path = normalize(path);
        if depth > 10 || visited.contains(&path) {
            return Ok(());
        }
        let Some(raw) = self.file(&path)? else {
            return Ok(());
        };
        let Ok(config) = serde_json::from_str::<Value>(&raw) else {
            return Ok(());
        };
        let valid = |key: &str| {
            config[key].is_null()
                || config[key].as_array().is_some_and(|items| {
                    items.iter().all(|entry| {
                        entry["path"].is_string()
                            && ["include_only", "exclude"].iter().all(|k| {
                                entry[*k].is_null()
                                    || entry[*k]
                                        .as_array()
                                        .is_some_and(|xs| xs.iter().all(Value::is_string))
                            })
                    })
                })
        };
        if !config.is_object() || !valid("inherits") || !valid("entries") {
            return Ok(());
        }
        let mut visited = visited.clone();
        visited.insert(path);
        if let Some(items) = config["inherits"].as_array() {
            for entry in items {
                let next = resolve(base, entry["path"].as_str().unwrap_or_default(), home);
                self.config(
                    &next,
                    next.parent().unwrap_or(base),
                    home,
                    scope,
                    &filter.narrow(entry),
                    (&visited, depth + 1),
                )?;
            }
        }
        if let Some(items) = config["entries"].as_array() {
            for entry in items {
                let next = resolve(base, entry["path"].as_str().unwrap_or_default(), home);
                self.directory(&next, scope, Mode::Manifest, &filter.narrow(entry), None)?;
            }
        }
        Ok(())
    }
}
fn user_roots(profile: &Path, global: &Path) -> io::Result<Vec<PathBuf>> {
    let info = match fs::symlink_metadata(profile) {
        Ok(m) => m,
        Err(e) if missing(&e) => return Ok(vec![global.to_path_buf()]),
        Err(e) => return Err(e),
    };
    if info.file_type().is_symlink() {
        let target = fs::read_link(profile)?;
        let root = normalize(&profile.parent().unwrap_or(profile).join(target));
        if root != global {
            return Ok(vec![root, global.to_path_buf()]);
        }
    }
    if !info.is_dir() || entries(profile)?.is_empty() {
        Ok(vec![global.to_path_buf()])
    } else {
        Ok(vec![profile.to_path_buf()])
    }
}
fn discover(
    config: &ProviderConfig,
    cwd: &str,
    commands: &[Value],
    version: Option<&str>,
) -> io::Result<FolderScan> {
    let env = env::merge_instance(&config.host_environment, &config.instance_environment);
    let home = env::home_directory(&env);
    let home = if home.is_empty() && cfg!(windows) {
        match (
            env::lookup(&env, "HOMEDRIVE"),
            env::lookup(&env, "HOMEPATH"),
        ) {
            (Some(drive), Some(path)) if !drive.is_empty() && !path.is_empty() => {
                format!("{drive}{path}")
            }
            _ => env::home_directory(&config.host_environment),
        }
    } else if home.is_empty() {
        env::home_directory(&config.host_environment)
    } else {
        home
    };
    let home = Path::new(&home);
    let cwd = Path::new(cwd);
    let state = config
        .attachments_dir
        .parent()
        .ok_or_else(|| io::Error::other("missing state directory"))?;
    let profile = antigravity_profile_directory(state, &config.instance_id);
    let global = home.join(".gemini");
    let mut scan = Scan::new();
    let filter = Filter::default();
    for root in user_roots(
        &normalize(&profile.join("config/skills")),
        &normalize(&global.join("config/skills")),
    )? {
        scan.directory(&root, "user", Mode::Directory, &filter, None)?;
    }
    scan.directory(
        &normalize(&cwd.join(".gemini/skills")),
        "project",
        Mode::Directory,
        &filter,
        None,
    )?;
    for root in user_roots(
        &normalize(&profile.join("antigravity-cli/skills")),
        &normalize(&global.join("antigravity-cli/skills")),
    )? {
        scan.directory(&root, "user", Mode::Directory, &filter, None)?;
    }
    for root in [".agents/skills", ".agent/skills"] {
        scan.directory(
            &normalize(&cwd.join(root)),
            "project",
            Mode::AgentRoot,
            &filter,
            None,
        )?;
    }
    let expand_home =
        version.is_some_and(|v| super::semver::compare(v, "1.5.30") != std::cmp::Ordering::Less);
    for (path, base, root, scope) in [
        (
            normalize(&cwd.join(".agents/skills.json")),
            cwd.to_path_buf(),
            None,
            "project",
        ),
        (
            normalize(&cwd.join(".agent/skills.json")),
            cwd.to_path_buf(),
            None,
            "project",
        ),
        (
            normalize(&profile.join("config/skills.json")),
            profile.join("config"),
            expand_home.then_some(home),
            "user",
        ),
        (
            normalize(&global.join("config/skills.json")),
            global.join("config"),
            expand_home.then_some(home),
            "user",
        ),
    ] {
        scan.config(&path, &base, root, scope, &filter, (&HashSet::new(), 0))?;
    }
    let plugins = normalize(&profile.join("config/plugins"));
    let all = entries(&plugins)?;
    if !all.is_empty() {
        let preference_file = normalize(&profile.join("config/config.json"));
        let preferences = if let Some(info) = meta(&preference_file)? {
            if info.is_file() && info.len() > MAX_FILE as u64 {
                return Err(io::Error::other("scan budget"));
            }
            if info.is_file() {
                serde_json::from_slice::<Value>(&fs::read(preference_file)?).unwrap_or(Value::Null)
            } else {
                Value::Null
            }
        } else {
            Value::Null
        };
        let valid_preferences = preferences["plugins"].is_null()
            || preferences["plugins"].as_object().is_some_and(|plugins| {
                plugins
                    .values()
                    .all(|v| v.is_object() && (v.get("enabled").is_none_or(Value::is_boolean)))
            });
        let preferences = if valid_preferences {
            preferences
        } else {
            Value::Null
        };
        for entry in all {
            let name = entry.file_name().to_string_lossy().into_owned();
            let enabled = preferences["plugins"][&name]["enabled"].as_bool();
            if enabled == Some(false) {
                continue;
            }
            let plugin = entry.path();
            if !meta(&plugin)?.is_some_and(|m| m.is_dir()) {
                continue;
            }
            let mut manifest = None;
            for relative in [
                ".antigravity-plugin/plugin.json",
                ".gemini-plugin/plugin.json",
                "plugin.json",
            ] {
                let p = normalize(&plugin.join(relative));
                if meta(&p)?.is_some_and(|m| m.is_file()) {
                    manifest = Some(scan.file(&p)?);
                    break;
                }
            }
            let Some(Some(raw)) = manifest else { continue };
            let Ok(value) = serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}'))
            else {
                continue;
            };
            if !value.is_object()
                || value.get("disabled").is_some_and(|v| !v.is_boolean())
                || !(value["skills"].is_null()
                    || value["skills"].is_string()
                    || value["skills"]
                        .as_array()
                        .is_some_and(|a| a.iter().all(Value::is_string)))
            {
                continue;
            }
            if value["disabled"] == true && enabled != Some(true) {
                continue;
            }
            scan.directory(
                &plugin.join("skills"),
                "user",
                Mode::Directory,
                &filter,
                Some(&name),
            )?;
            if value["$schema"]
                .as_str()
                .is_some_and(|s| s.starts_with("https://agent-plugins.org/schemas/"))
            {
                continue;
            }
            let paths = match &value["skills"] {
                Value::String(s) => vec![s.as_str()],
                Value::Array(a) => a.iter().filter_map(Value::as_str).collect(),
                _ => vec![],
            };
            for p in paths {
                scan.directory(
                    &resolve(&plugin, p, None),
                    "user",
                    Mode::Manifest,
                    &filter,
                    Some(&name),
                )?;
            }
        }
    }
    let _ = scan.directory(
        &normalize(&profile.join("antigravity-acp/builtin/skills")),
        "system",
        Mode::Directory,
        &filter,
        None,
    );
    let mut skills: Vec<_> = scan
        .skills
        .into_values()
        .filter(|skill| {
            skill["scope"] != "system"
                || commands
                    .iter()
                    .any(|command| command["name"] == skill["name"])
        })
        .collect();
    skills.sort_by_cached_key(|skill| {
        let name = skill["name"].as_str().unwrap_or_default();
        (name.to_lowercase(), std::cmp::Reverse(name.to_string()))
    });
    Ok(FolderScan {
        skills,
        slash_commands: commands.to_vec(),
        commands_pending: Some(false),
    })
}
pub(super) async fn folder(
    config: &ProviderConfig,
    cwd: &str,
    commands: &[Value],
    version: Option<&str>,
) -> Option<FolderScan> {
    let config = config.clone();
    let cwd = cwd.to_string();
    let commands = commands.to_vec();
    let version = version.map(str::to_string);
    tokio::task::spawn_blocking(move || discover(&config, &cwd, &commands, version.as_deref()).ok())
        .await
        .ok()
        .flatten()
}
