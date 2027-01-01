//! The environment a provider program starts with: exactly what Node builds
//! (`mergeProviderInstanceEnvironment`, `withVendorCliInstallPath`), and
//! nothing inherited from this process.

use std::{collections::BTreeMap, path::Path};

pub type Environment = BTreeMap<String, String>;

const HOME_PATH_VARIABLES: [&str; 3] = ["CODEX_HOME", "CLAUDE_CONFIG_DIR", "GROK_HOME"];

/// `expandHomePath`: a program started without a shell would take `~` literally.
pub fn expand_home(value: &str, home: &str) -> String {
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

/// The user's home folder as Node's `os.homedir()` finds it.
pub fn home_directory(environment: &Environment) -> String {
    let name = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    lookup(environment, name).unwrap_or_default().to_string()
}

/// Windows reads variable names without regard to case.
pub fn lookup<'a>(environment: &'a Environment, name: &str) -> Option<&'a str> {
    if cfg!(windows) {
        environment
            .iter()
            .rfind(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    } else {
        environment.get(name).map(String::as_str)
    }
}

/// The host's environment with the instance's variables on top. A variable
/// without a value (an unresolved secret) removes the inherited one.
pub fn merge_instance(host: &Environment, variables: &[(String, Option<String>)]) -> Environment {
    let mut next = host.clone();
    let home = home_directory(host);
    for (name, value) in variables {
        let name = if cfg!(windows) {
            let upper = name.to_uppercase();
            next.retain(|key, _| key.to_uppercase() != upper);
            upper
        } else {
            name.clone()
        };
        match value {
            None => {
                next.remove(&name);
            }
            Some(value) => {
                let value = if HOME_PATH_VARIABLES.contains(&name.as_str()) {
                    expand_home(value, &home)
                } else {
                    value.clone()
                };
                next.insert(name, value);
            }
        }
    }
    next
}

/// Where the vendors' install scripts put their programs.
fn install_directories(environment: &Environment) -> Vec<String> {
    let trimmed = |name: &str| {
        lookup(environment, name)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(String::from)
    };
    let home = home_directory(environment);
    if !cfg!(windows) {
        return vec![format!("{}/.local/bin", trimmed("HOME").unwrap_or(home))];
    }
    let profile = trimmed("USERPROFILE").unwrap_or(home);
    let local = trimmed("LOCALAPPDATA").unwrap_or_else(|| format!("{profile}\\AppData\\Local"));
    vec![
        format!("{profile}\\.local\\bin"),
        format!("{local}\\Programs\\OpenAI\\Codex\\bin"),
        format!("{local}\\agy\\bin"),
    ]
}

/// Appends the vendor install folders after PATH's own entries.
pub fn with_vendor_cli_path(mut environment: Environment) -> Environment {
    let key = if cfg!(windows) {
        environment
            .keys()
            .rfind(|name| name.eq_ignore_ascii_case("PATH"))
            .cloned()
    } else {
        environment.contains_key("PATH").then(|| "PATH".to_string())
    };
    let Some(key) = key else {
        return environment;
    };
    let current = environment.get(&key).cloned().unwrap_or_default();
    let delimiter = if cfg!(windows) { ';' } else { ':' };
    let normalize = |entry: &str| {
        let trimmed = entry.trim_end_matches(['\\', '/']);
        if cfg!(windows) {
            trimmed.to_lowercase()
        } else {
            trimmed.to_string()
        }
    };
    let present: Vec<String> = current.split(delimiter).map(normalize).collect();
    let missing: Vec<String> = install_directories(&environment)
        .into_iter()
        .filter(|directory| !present.contains(&normalize(directory)))
        .collect();
    if missing.is_empty() {
        return environment;
    }
    let mut joined = vec![current];
    joined.extend(missing);
    environment.insert(key, joined.join(&delimiter.to_string()));
    environment
}

#[cfg(test)]
mod tests {
    use super::*;

    fn environment(pairs: &[(&str, &str)]) -> Environment {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
            .collect()
    }

    #[test]
    fn instance_variables_replace_add_and_remove() {
        let host = environment(&[("Token", "host"), ("KEPT", "1"), ("GONE", "x")]);
        let merged = merge_instance(
            &host,
            &[
                ("TOKEN".into(), Some("instance".into())),
                ("GONE".into(), None),
            ],
        );
        assert_eq!(merged.get("TOKEN").map(String::as_str), Some("instance"));
        assert_eq!(merged.get("KEPT").map(String::as_str), Some("1"));
        assert!(!merged.contains_key("GONE"));
        assert_eq!(merged.contains_key("Token"), !cfg!(windows));
    }
}
