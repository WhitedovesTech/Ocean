//! PATH as Node's `fixPath` leaves it on Windows. A server started from a
//! shortcut or the desktop app has the PATH of when that started; installers
//! have since written new folders to the registry, and `codex`, `claude`,
//! `ffmpeg` and `op` are found through them.

#[cfg(windows)]
mod windows {
    use std::{collections::HashMap, collections::HashSet, time::Duration};

    use ocean_providers::live::process::resolve_program;
    use winreg::{RegKey, enums::*};

    const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
    const MARKER: &str = "__OCEAN_ENV__";
    const PROFILE_NAMES: [&str; 3] = ["PATH", "FNM_DIR", "FNM_MULTISHELL_PATH"];

    /// Environment variables by upper-cased name, as Windows reads them.
    type Variables = HashMap<String, String>;

    fn variables() -> Variables {
        std::env::vars_os()
            .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
            .map(|(name, value)| (name.to_uppercase(), value))
            .collect()
    }

    /// `%NAME%` replaced by the variable, leaving unknown names as written.
    fn expand(value: &str, variables: &Variables) -> String {
        let parts: Vec<&str> = value.split('%').collect();
        let mut result = parts[0].to_string();
        let mut index = 1;
        while index < parts.len() {
            let name = parts[index];
            match variables
                .get(&name.to_uppercase())
                .filter(|_| index + 1 < parts.len())
            {
                Some(replacement) => {
                    index += 1;
                    result.push_str(replacement);
                    result.push_str(parts[index]);
                }
                None => {
                    result.push('%');
                    result.push_str(name);
                }
            }
            index += 1;
        }
        result
    }

    /// The machine's and then the user's `Path` value.
    fn registry_paths(variables: &Variables) -> Vec<String> {
        [
            (
                HKEY_LOCAL_MACHINE,
                r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
            ),
            (HKEY_CURRENT_USER, "Environment"),
        ]
        .into_iter()
        .filter_map(|(hive, key)| {
            let raw = RegKey::predef(hive)
                .open_subkey_with_flags(key, KEY_READ)
                .ok()?
                .get_raw_value("Path")
                .ok()?;
            if !matches!(raw.vtype, REG_SZ | REG_EXPAND_SZ) {
                return None;
            }
            let wide: Vec<u16> = raw
                .bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| u16::from_le_bytes(*pair))
                .take_while(|unit| *unit != 0)
                .collect();
            let value = String::from_utf16_lossy(&wide);
            Some(if raw.vtype == REG_EXPAND_SZ {
                expand(&value, variables)
            } else {
                value
            })
        })
        .collect()
    }

    /// The first spelling of each folder, in order.
    fn merge(paths: &[&str]) -> String {
        let mut seen = HashSet::new();
        paths
            .iter()
            .flat_map(|path| path.split(';'))
            .map(|entry| entry.trim().replace('"', ""))
            .filter(|entry| !entry.is_empty() && seen.insert(entry.to_lowercase()))
            .collect::<Vec<_>>()
            .join(";")
    }

    /// Where CLI installers commonly put programs.
    fn known_cli_folders(variables: &Variables) -> String {
        let folder = |name: &str| {
            variables
                .get(name)
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        };
        let mut found = Vec::new();
        if let Some(app_data) = folder("APPDATA") {
            found.push(format!(r"{app_data}\npm"));
        }
        if let Some(local) = folder("LOCALAPPDATA") {
            found.push(format!(r"{local}\Programs\nodejs"));
            found.push(format!(r"{local}\Volta\bin"));
            found.push(format!(r"{local}\pnpm"));
        }
        if let Some(profile) = folder("USERPROFILE") {
            found.push(format!(r"{profile}\.local\bin"));
            found.push(format!(r"{profile}\.bun\bin"));
            found.push(format!(r"{profile}\scoop\shims"));
        }
        found.join(";")
    }

    fn set(name: &str, value: &str) {
        ocean_windows::set_environment_variable(name, value);
    }

    fn has_node() -> bool {
        resolve_program("node", &std::env::vars().collect()).is_file()
    }

    /// What the user's PowerShell profile leaves in these variables: version
    /// managers such as fnm put Node on PATH only there.
    fn profile_variables() -> Variables {
        use std::{io::Read, os::windows::process::CommandExt, process::Stdio};

        let script: Vec<String> = [
            "$ErrorActionPreference = 'Stop'".to_string(),
            "try { [Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false) } catch {}"
                .to_string(),
        ]
        .into_iter()
        .chain(PROFILE_NAMES.iter().map(|name| {
            format!("Write-Output ('{MARKER}{name}=' + [Environment]::GetEnvironmentVariable('{name}','Process'))")
        }))
        .collect();
        for shell in ["pwsh.exe", "powershell.exe"] {
            let spawned = std::process::Command::new(shell)
                .args(["-NoLogo", "-NonInteractive", "-Command", &script.join("; ")])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .creation_flags(ocean_windows::CREATE_NO_WINDOW)
                .spawn();
            let Ok(mut child) = spawned else { continue };
            let Some(mut stdout) = child.stdout.take() else {
                continue;
            };
            let (sent, received) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let mut output = String::new();
                let _ = sent.send(stdout.read_to_string(&mut output).map(|_| output));
            });
            let answered = received.recv_timeout(PROBE_TIMEOUT);
            if answered.is_err() {
                let _ = child.kill();
            }
            let _ = child.wait();
            let Ok(Ok(output)) = answered else { continue };
            return output
                .lines()
                .filter_map(|line| line.trim().strip_prefix(MARKER)?.split_once('='))
                .filter(|(_, value)| !value.is_empty())
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect();
        }
        Variables::new()
    }

    pub fn refresh() {
        let variables = variables();
        let inherited = variables.get("PATH").cloned().unwrap_or_default();
        let registry = registry_paths(&variables).join(";");
        let baseline = merge(&[&inherited, &registry, &known_cli_folders(&variables)]);
        if baseline.is_empty() {
            return;
        }
        set("PATH", &baseline);
        if has_node() {
            return;
        }
        let profiled = profile_variables();
        for name in &PROFILE_NAMES[1..] {
            if let Some(value) = profiled.get(*name) {
                set(name, value);
            }
        }
        if let Some(path) = profiled.get("PATH") {
            set("PATH", &merge(&[path, &baseline]));
        }
    }

    #[cfg(test)]
    mod tests {
        use super::{Variables, expand, merge};

        #[test]
        fn registry_values_expand_and_merge_as_node_does() {
            let variables = Variables::from([("ROOT".into(), r"C:\Windows".into())]);
            assert_eq!(
                expand("100%;%root%;%none%", &variables),
                r"100%;C:\Windows;%none%"
            );
            assert_eq!(merge(&[r#"a; "B" ;;"#, "b;A;c"]), "a;B;c");
        }
    }
}

static INHERITED: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// The PATH the server was started with. Node looks editors up on this one: its
/// configuration reads the environment before `fixPath` changes it.
pub(crate) fn inherited() -> &'static str {
    INHERITED.get_or_init(|| std::env::var("PATH").unwrap_or_default())
}

/// Called once at start, before anything is looked up on PATH.
pub fn refresh() {
    inherited();
    #[cfg(windows)]
    windows::refresh();
}
