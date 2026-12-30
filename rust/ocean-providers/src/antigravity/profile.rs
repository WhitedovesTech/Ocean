//! The private Gemini home each Antigravity instance runs in, as Node's
//! `antigravityAuthSupport.ts` prepares it. Credentials and hooks stay in the
//! profile; the user's rules, MCP servers and skills are linked or copied in.

use std::{
    fs,
    path::{Path, PathBuf},
};

use serde_json::{Map, Value, json};

use crate::live::{ProviderConfig, env, env::Environment};

/// The line the browser helper writes instead of opening a browser.
pub const BROWSER_MARKER: &str = "__OCEAN_ANTIGRAVITY_AUTH_URL__";
/// The argument that makes the server's own executable that helper.
pub const BROWSER_HELPER_ARGUMENT: &str = "antigravity-browser";

/// Variables of the host's that would sign the runtime in by another route.
const REMOVED: [&str; 19] = [
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GOOGLE_CLOUD_PROJECT",
    "GOOGLE_CLOUD_LOCATION",
    "GOOGLE_CLOUD_QUOTA_PROJECT",
    "GOOGLE_GENAI_USE_VERTEXAI",
    "GCLOUD_PROJECT",
    "CLOUDSDK_CORE_PROJECT",
    "AGY_ACP_CCPA_PROJECT",
    "AGY_ACP_ENABLE_OAUTH",
    "GEMINI_HOME",
    "AGY_ACP_FORCE_FILE_STORAGE",
    "AGY_CLI_FORCE_FILE_TOKEN_STORAGE",
    "AGY_CLI_DISABLE_AUTO_UPDATE",
    "BROWSER",
    "PYTHONUNBUFFERED",
    "ELECTRON_RUN_AS_NODE",
    "CHROME_CRASHPAD_PIPE_NAME",
];

const USER_FILES: [&[&str]; 3] = [
    &["AGENTS.md"],
    &["GEMINI.md"],
    &["config", "mcp_config.json"],
];

/// How the settings say this instance signs in.
#[derive(Debug, Clone)]
pub struct Auth {
    pub method: String,
    pub api_key: String,
    pub project: String,
    pub location: String,
}

impl Auth {
    pub fn of(config: &ProviderConfig) -> Self {
        let text = |name: &str| {
            config.settings[name]
                .as_str()
                .unwrap_or_default()
                .to_string()
        };
        let method = text("authMethod");
        Self {
            method: if method.is_empty() {
                "oauth-personal".into()
            } else {
                method
            },
            api_key: text("apiKey"),
            project: text("gcpProject").trim().to_string(),
            location: text("gcpLocation").trim().to_string(),
        }
    }
}

/// The user's own home, whose `.gemini` the profile borrows from.
fn user_home(environment: &Environment) -> PathBuf {
    let value = |name: &str| env::lookup(environment, name).filter(|value| !value.is_empty());
    if cfg!(windows) {
        if let Some(profile) = value("USERPROFILE") {
            return profile.into();
        }
        if let (Some(drive), Some(path)) = (value("HOMEDRIVE"), value("HOMEPATH")) {
            return format!("{drive}{path}").into();
        }
    } else if let Some(home) = value("HOME") {
        return home.into();
    }
    env::home_directory(environment).into()
}

/// The variables the runtime starts with in `profile`.
pub fn environment(
    profile: &Path,
    base: &Environment,
    auth: &Auth,
    browser_command: &str,
) -> Environment {
    let mut next: Environment = base
        .iter()
        .filter(|(key, _)| !REMOVED.contains(&key.to_uppercase().as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let mut set = |name: &str, value: String| {
        next.insert(name.to_string(), value);
    };
    // The project and location go in settings.json: GOOGLE_API_KEY would win
    // over them in the environment.
    match auth.method.as_str() {
        "gemini-api-key" if !auth.api_key.is_empty() => set("GEMINI_API_KEY", auth.api_key.clone()),
        "agent-platform" if !auth.api_key.is_empty() => set("GOOGLE_API_KEY", auth.api_key.clone()),
        "oauth-personal" => {
            // Keeps the sign-in in the profile, not the one keyring entry every
            // profile would share.
            let connection = env::lookup(base, "SSH_CONNECTION")
                .filter(|value| !value.is_empty())
                .unwrap_or("127.0.0.1 0 127.0.0.1 0");
            set("SSH_CONNECTION", connection.to_string());
            set("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "1".into());
        }
        _ => {}
    }
    set("GEMINI_HOME", profile.to_string_lossy().into_owned());
    set("AGY_ACP_FORCE_FILE_STORAGE", "1".into());
    set("AGY_CLI_DISABLE_AUTO_UPDATE", "true".into());
    set("BROWSER", browser_command.to_string());
    set("PYTHONUNBUFFERED", "1".into());
    set("ELECTRON_RUN_AS_NODE", "1".into());
    next
}

/// The variables `agy usage` reads a copied sign-in with, in `home`.
pub fn usage_environment(base: &Environment, home: &Path) -> Environment {
    let mut next: Environment = base
        .iter()
        .filter(|(key, _)| !REMOVED.contains(&key.to_uppercase().as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let home = home.to_string_lossy().into_owned();
    let connection = env::lookup(base, "SSH_CONNECTION")
        .filter(|value| !value.is_empty())
        .unwrap_or("127.0.0.1 0 127.0.0.1 0")
        .to_string();
    for (name, value) in [
        ("HOME", home.clone()),
        ("USERPROFILE", home),
        ("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "1".into()),
        ("SSH_CONNECTION", connection),
        ("AGY_ACP_FORCE_FILE_STORAGE", "1".into()),
        ("AGY_CLI_DISABLE_AUTO_UPDATE", "true".into()),
    ] {
        next.insert(name.to_string(), value);
    }
    next
}

/// A `BROWSER` value that reports the sign-in link instead of opening it.
pub fn browser_command(helper: &Path) -> Result<String, String> {
    let helper = helper.to_string_lossy().replace('\\', "/");
    let quote = |value: &str| format!("'{}'", value.replace('\'', r#"'"'"'"#));
    let command = [helper.as_str(), BROWSER_HELPER_ARGUMENT, "%s"]
        .map(quote)
        .join(" ");
    let separator = if cfg!(windows) { ';' } else { ':' };
    if command.contains(separator) && !cfg!(windows)
        || cfg!(windows) && command.contains(';')
        || helper.contains(['\r', '\n', '\0'])
        || helper.contains("%s")
    {
        return Err(
            "The Ocean runtime path cannot be used to suppress Antigravity browser launches."
                .into(),
        );
    }
    Ok(command)
}

fn skill_directories(home: &Path) -> [PathBuf; 2] {
    [
        home.join("config").join("skills"),
        home.join("antigravity-cli").join("skills"),
    ]
}

fn link_target(path: &Path) -> Option<PathBuf> {
    fs::read_link(path).ok()
}

fn same_path(left: &Path, right: &Path) -> bool {
    let plain = |path: &Path| {
        let text = path.to_string_lossy();
        let text = text
            .strip_prefix(r"\\?\")
            .or_else(|| text.strip_prefix(r"\??\"))
            .unwrap_or(&text)
            .trim_end_matches(['\\', '/'])
            .to_string();
        if cfg!(windows) {
            text.to_lowercase()
        } else {
            text
        }
    };
    plain(left) == plain(right)
}

/// A link to a folder. Windows gets a junction, which needs no elevation.
#[cfg(windows)]
fn link_directory(target: &Path, link: &Path) -> std::io::Result<()> {
    use std::os::windows::process::CommandExt as _;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    // A Windows path holds no quote, so quoting each one is enough for cmd.
    let status = std::process::Command::new("cmd")
        .raw_arg(format!(
            r#"/d /s /c "mklink /J "{}" "{}"""#,
            link.display(),
            target.display()
        ))
        .creation_flags(CREATE_NO_WINDOW)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()?;
    status
        .success()
        .then_some(())
        .ok_or_else(|| std::io::Error::other("mklink failed"))
}

#[cfg(not(windows))]
fn link_directory(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[derive(PartialEq, Eq)]
enum Skills {
    Synced,
    ProfileOwned,
    Failed,
}

/// agy counts a skill's whole configured path against its list budget and will
/// not read through a link that leaves its home, so the user's skill folders are
/// named in `skills.json` instead.
fn sync_skills(profile: &Path, home: &Path) -> Skills {
    let gemini = home.join(".gemini");
    let directories = skill_directories(&gemini);
    let user_file = gemini.join("config").join("skills.json");
    let profile_file = profile.join("config").join("skills.json");
    if profile_file
        .parent()
        .is_some_and(|dir| link_target(dir).is_some())
    {
        return Skills::ProfileOwned;
    }
    let entry = |path: &Path| json!({ "path": path.to_string_lossy() });
    let entries: Vec<Value> = directories
        .iter()
        .filter(|directory| directory.is_dir())
        .map(|directory| entry(directory))
        .collect();
    let mut wanted = Map::new();
    if user_file.is_file() {
        wanted.insert("inherits".into(), json!([entry(&user_file)]));
    }
    if !entries.is_empty() {
        wanted.insert("entries".into(), Value::Array(entries));
    }
    let wanted = (!wanted.is_empty()).then(|| format!("{}\n", Value::Object(wanted)));
    let linked = link_target(&profile_file);
    // Earlier versions linked the user's file here.
    let legacy_link = linked
        .as_deref()
        .is_some_and(|target| same_path(target, &user_file));
    if linked.is_some() && !legacy_link {
        return Skills::ProfileOwned;
    }
    let current = if legacy_link {
        None
    } else {
        match fs::read_to_string(&profile_file) {
            Ok(text) => Some(text),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(_) => return Skills::Failed,
        }
    };
    if let Some(text) = current.as_deref()
        && !text.is_empty()
        && Some(text) != wanted.as_deref()
    {
        let legacy_copy = rule_copies(profile)
            .get("config/skills.json")
            .and_then(Value::as_str)
            .map(String::from);
        if !generated_skills(text, &user_file, &directories) && legacy_copy.as_deref() != Some(text)
        {
            return Skills::ProfileOwned;
        }
    }
    let written = match &wanted {
        None if legacy_link || current.is_some() => fs::remove_file(&profile_file),
        None => Ok(()),
        Some(wanted) if legacy_link || current.as_ref() != Some(wanted) => {
            write_atomically(&profile_file, wanted)
        }
        Some(_) => Ok(()),
    };
    match written {
        Ok(()) => Skills::Synced,
        Err(_) => Skills::Failed,
    }
}

/// Whether a `skills.json` is one this wrote: only our folders, in our order.
fn generated_skills(text: &str, user_file: &Path, directories: &[PathBuf; 2]) -> bool {
    let Ok(read) = serde_json::from_str::<Value>(text) else {
        return false;
    };
    let paths = |field: &str| {
        read[field].as_array().map(|entries| {
            entries
                .iter()
                .map(|entry| entry["path"].as_str().unwrap_or_default().to_string())
                .collect::<Vec<_>>()
        })
    };
    let (inherits, entries) = (paths("inherits"), paths("entries"));
    let exact = format!("{read}\n") == text
        && read.as_object().is_some_and(|fields| {
            fields
                .keys()
                .all(|key| key == "inherits" || key == "entries")
        });
    let has_inherits = inherits
        .as_ref()
        .is_some_and(|list| *list == [user_file.to_string_lossy()]);
    let has_entries = entries.as_ref().is_some_and(|list| {
        let ours: Vec<String> = directories
            .iter()
            .map(|directory| directory.to_string_lossy().into_owned())
            .filter(|directory| list.contains(directory))
            .collect();
        !list.is_empty() && *list == ours
    });
    exact
        && (inherits.is_none() || has_inherits)
        && (entries.is_none() || has_entries)
        && (has_inherits || has_entries)
}

fn write_atomically(path: &Path, contents: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let staged = path.with_extension(format!("{}.tmp", std::process::id()));
    fs::write(&staged, contents)?;
    fs::rename(&staged, path).inspect_err(|_| {
        let _ = fs::remove_file(&staged);
    })
}

/// Links the user's rules (and skills, when `skills.json` cannot name them).
fn link_user_folders(profile: &Path, home: &Path, link_skills: bool) {
    let gemini = home.join(".gemini");
    let links = skill_directories(profile);
    let targets = skill_directories(&gemini);
    let rules = (
        profile.join("config").join("rules"),
        gemini.join("config").join("rules"),
    );
    let pairs = links
        .iter()
        .cloned()
        .zip(targets.iter().cloned())
        .chain([rules]);
    for (link, target) in pairs {
        let parent = link.parent().unwrap_or(profile);
        if parent != profile && link_target(parent).is_some() {
            continue;
        }
        let retire = !link_skills && links.contains(&link);
        if retire || !target.exists() {
            if link_target(&link).is_some_and(|previous| same_path(&previous, &target)) {
                let _ = fs::remove_dir(&link);
            }
            continue;
        }
        if link_target(&link).is_some() {
            continue;
        }
        // An empty folder or file is the runtime's placeholder; anything else
        // is the profile's own and stays.
        if let Ok(info) = fs::symlink_metadata(&link) {
            let removed = if info.is_file() && info.len() == 0 {
                fs::remove_file(&link)
            } else {
                fs::remove_dir(&link)
            };
            if removed.is_err() {
                continue;
            }
        }
        let linked = fs::create_dir_all(parent).and_then(|()| link_directory(&target, &link));
        if linked.is_err() {
            eprintln!("Antigravity user configuration is not linked into the profile");
        }
    }
}

fn rule_copies(profile: &Path) -> Map<String, Value> {
    fs::read_to_string(profile.join(".ocean-rule-copies.json"))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// Windows needs elevation to link a file, so the user's files are copied. The
/// record of each copy keeps an edited one untouched.
fn copy_user_files(profile: &Path, home: &Path, forget_skills_copy: bool) {
    let mut copies = rule_copies(profile);
    if forget_skills_copy {
        copies.remove("config/skills.json");
    }
    for segments in USER_FILES {
        let key = segments.join("/");
        let link = segments
            .iter()
            .fold(profile.to_path_buf(), |path, part| path.join(part));
        let target = segments
            .iter()
            .fold(home.join(".gemini"), |path, part| path.join(part));
        let parent = link.parent().unwrap_or(profile);
        if parent != profile && link_target(parent).is_some() || link_target(&link).is_some() {
            copies.remove(&key);
            continue;
        }
        let current = fs::read_to_string(&link).ok();
        if current.as_deref().is_some_and(|text| {
            !text.is_empty() && copies.get(&key).and_then(Value::as_str) != Some(text)
        }) {
            copies.remove(&key);
            continue;
        }
        let Ok(source) = fs::read_to_string(&target) else {
            if current.is_some() {
                let _ = fs::remove_file(&link);
            }
            copies.remove(&key);
            continue;
        };
        if fs::create_dir_all(parent)
            .and_then(|()| fs::write(&link, &source))
            .is_ok()
        {
            copies.insert(key, Value::String(source));
        }
    }
    let _ = fs::write(
        profile.join(".ocean-rule-copies.json"),
        Value::Object(copies).to_string(),
    );
}

/// Makes `profile` ready and returns the variables the runtime starts with.
/// `helper` is the executable that answers for the browser.
pub fn prepare(
    profile: &Path,
    base: &Environment,
    auth: &Auth,
    helper: &Path,
) -> Result<Environment, String> {
    let browser = browser_command(helper)?;
    let profile = std::path::absolute(profile).unwrap_or_else(|_| profile.to_path_buf());
    let runtime = profile.join("antigravity-acp");
    for directory in [&profile, &runtime] {
        fs::create_dir_all(directory)
            .map_err(|_| "The Antigravity profile directory could not be created.".to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).map_err(|_| {
                "The Antigravity profile directory permissions could not be set.".to_string()
            })?;
        }
    }
    let mut settings = Map::new();
    settings.insert("auth".into(), json!({ "type": auth.method }));
    let gcp: Map<String, Value> = [("project", &auth.project), ("location", &auth.location)]
        .into_iter()
        .filter(|(_, value)| !value.is_empty())
        .map(|(name, value)| (name.to_string(), json!(value)))
        .collect();
    if !gcp.is_empty() {
        settings.insert("gcp".into(), Value::Object(gcp));
    }
    fs::write(
        runtime.join("settings.json"),
        format!("{}\n", Value::Object(settings)),
    )
    .map_err(|_| "The Antigravity profile settings could not be written.".to_string())?;
    let home = user_home(base);
    let skills = sync_skills(&profile, &home);
    link_user_folders(&profile, &home, skills != Skills::Synced);
    if cfg!(windows) {
        copy_user_files(&profile, &home, skills != Skills::Failed);
    }
    Ok(environment(&profile, base, auth, &browser))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_other_sign_ins_out_and_the_token_in_the_profile() {
        let base = Environment::from([
            ("Google_Api_Key".to_string(), "x".to_string()),
            ("PATH".to_string(), "p".to_string()),
        ]);
        let auth = Auth {
            method: "oauth-personal".into(),
            api_key: String::new(),
            project: String::new(),
            location: String::new(),
        };
        let next = environment(Path::new("profile"), &base, &auth, "browser");
        assert!(!next.contains_key("Google_Api_Key"));
        assert_eq!(next["PATH"], "p");
        assert_eq!(next["GEMINI_HOME"], "profile");
        assert_eq!(next["AGY_CLI_FORCE_FILE_TOKEN_STORAGE"], "1");
    }
}
