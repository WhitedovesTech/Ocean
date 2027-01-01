//! Whether to offer Claude its Chrome connection (`resolveClaudeInChrome`):
//! only when the browser Claude would use has the extension and the person has
//! not turned it off.

use std::path::{Path, PathBuf};

use serde_json::Value;

use super::{ProviderConfig, env, tokenize};

/// Claude in Chrome's id in the Chrome Web Store.
const EXTENSION: &str = "fcoeoabgfenejglbffodgkkbkcdhcgfn";

/// The Chromium-family browsers' user data folders.
fn browser_roots(host: &env::Environment) -> Vec<PathBuf> {
    let home = PathBuf::from(env::home_directory(host));
    let at = |name: &str, fallback: &str| {
        env::lookup(host, name).map_or_else(|| home.join("AppData").join(fallback), PathBuf::from)
    };
    if cfg!(target_os = "macos") {
        let support = home.join("Library").join("Application Support");
        return [
            "Google/Chrome",
            "Google/Chrome Beta",
            "Google/Chrome Canary",
            "Chromium",
            "Microsoft Edge",
            "BraveSoftware/Brave-Browser",
            "Arc/User Data",
            "Vivaldi",
            "com.operasoftware.Opera",
        ]
        .iter()
        .map(|folder| support.join(folder))
        .collect();
    }
    if cfg!(windows) {
        let local = at("LOCALAPPDATA", "Local");
        return [
            "Google/Chrome/User Data",
            "Google/Chrome Beta/User Data",
            "Google/Chrome SxS/User Data",
            "Chromium/User Data",
            "Microsoft/Edge/User Data",
            "BraveSoftware/Brave-Browser/User Data",
            "Vivaldi/User Data",
        ]
        .iter()
        .map(|folder| local.join(folder))
        .chain([at("APPDATA", "Roaming")
            .join("Opera Software")
            .join("Opera Stable")])
        .collect();
    }
    let config = env::lookup(host, "XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| home.join(".config"));
    [
        "google-chrome",
        "google-chrome-beta",
        "google-chrome-unstable",
        "chromium",
        "microsoft-edge",
        "BraveSoftware/Brave-Browser",
        "vivaldi",
        "opera",
    ]
    .iter()
    .map(|folder| config.join(folder))
    .collect()
}

fn has_extension(root: &Path) -> bool {
    let profile = |name: &str| {
        name == "Default"
            || name.strip_prefix("Profile ").is_some_and(|number| {
                !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit())
            })
    };
    let Ok(entries) = std::fs::read_dir(root) else {
        return false;
    };
    // Opera keeps its one profile in the data folder itself.
    std::iter::once(root.to_path_buf())
        .chain(
            entries
                .flatten()
                .filter(|entry| profile(&entry.file_name().to_string_lossy()))
                .map(|entry| entry.path()),
        )
        .any(|folder| folder.join("Extensions").join(EXTENSION).exists())
}

/// Claude Code's "Enabled by default" setting; a file that cannot be read
/// counts as off.
fn enabled_by_default(account: &Path) -> bool {
    match std::fs::read_to_string(account) {
        Ok(contents) => serde_json::from_str::<Value>(&contents)
            .ok()
            .filter(Value::is_object)
            .is_some_and(|config| config["claudeInChromeDefaultEnabled"] != false),
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

/// Whether a process in `cwd` should be offered Chrome. The person's own
/// choice, in the environment or the launch arguments, always stands.
pub fn offered(config: &ProviderConfig, instance: &env::Environment, cwd: Option<&str>) -> bool {
    if env::lookup(instance, "CLAUDE_CODE_ENABLE_CFC").is_some()
        || tokenize(&config.launch_args).iter().any(|token| {
            let name = token.split('=').next().unwrap_or_default();
            name == "--chrome" || name == "--no-chrome"
        })
        || !browser_roots(&config.host_environment)
            .iter()
            .any(|root| has_extension(root))
    {
        return false;
    }
    let account = env::lookup(instance, "CLAUDE_CONFIG_DIR")
        .map(str::trim)
        .filter(|directory| !directory.is_empty())
        .map_or_else(
            || PathBuf::from(env::home_directory(&config.host_environment)).join(".claude.json"),
            |directory| {
                Path::new(cwd.unwrap_or("."))
                    .join(directory)
                    .join(".claude.json")
            },
        );
    enabled_by_default(&account)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offers_chrome_only_with_the_extension_and_no_refusal() -> std::io::Result<()> {
        let home = std::env::temp_dir().join(format!("chrome-{}", std::process::id()));
        let local = home.join("local");
        let extension = local
            .join("Google/Chrome/User Data/Profile 2/Extensions")
            .join(EXTENSION);
        std::fs::create_dir_all(&extension)?;
        let mut host = env::Environment::new();
        let home_name = home.to_string_lossy().into_owned();
        host.insert("USERPROFILE".into(), home_name.clone());
        host.insert("HOME".into(), home_name);
        host.insert("LOCALAPPDATA".into(), local.to_string_lossy().into_owned());
        let found = browser_roots(&host).iter().any(|root| has_extension(root));
        assert_eq!(found, cfg!(windows));
        let account = home.join(".claude.json");
        assert!(enabled_by_default(&account));
        std::fs::write(&account, r#"{"claudeInChromeDefaultEnabled":false}"#)?;
        assert!(!enabled_by_default(&account));
        std::fs::remove_dir_all(home)
    }
}
