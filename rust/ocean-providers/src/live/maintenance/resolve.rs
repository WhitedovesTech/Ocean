//! Which installer owns an instance's program, from where it lives. Nothing is
//! offered for an install whose owner is not proven.

use std::{
    path::{Path, PathBuf},
    sync::LazyLock,
};

use regex_lite::Regex;
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use super::{
    super::{
        claude_settings::lenient_json,
        env::{self, Environment},
        status::semver,
    },
    Capabilities, Lookup, UpdateAction, command_line,
    latest::{CLAUDE_RELEASES, CODEX_CHANNEL, find_command, short_probe},
    real_path,
};

const WRAPPER_SCRIPT_MAX_BYTES: u64 = 16 * 1024;

/// The driver-specific part of an instance's update rules.
#[derive(Debug, Clone, Copy)]
pub enum Site<'a> {
    /// The home accounts share, which a standalone install is updated through.
    Codex { shared_home: &'a str },
    /// The updater reads the server's own Claude settings for its channel.
    Claude { server_env: &'a Environment },
    /// 2.x converts the shared database, so updates stay in their generation.
    OpenCode { v2: bool },
}

impl Site<'_> {
    pub fn driver(self) -> &'static str {
        match self {
            Self::Codex { .. } => "codex",
            Self::Claude { .. } => "claudeAgent",
            Self::OpenCode { .. } => "opencode",
        }
    }

    pub fn package(self) -> &'static str {
        match self {
            Self::Codex { .. } => "@openai/codex",
            Self::Claude { .. } => "@anthropic-ai/claude-code",
            Self::OpenCode { v2: true } => "@opencode/cli",
            Self::OpenCode { v2: false } => "opencode-ai",
        }
    }

    fn mise(self) -> (&'static str, bool) {
        match self {
            Self::Codex { .. } => ("codex", true),
            Self::Claude { .. } => ("claude", true),
            // mise's `opencode` follows releases into 2.x.
            Self::OpenCode { v2 } => ("opencode", v2),
        }
    }

    fn native_args(self) -> &'static [&'static str] {
        match self {
            Self::Codex { .. } | Self::Claude { .. } => &["update"],
            Self::OpenCode { .. } => &["upgrade", "--method", "curl"],
        }
    }

    /// Whether the path is the vendor's own install, which updates itself.
    fn is_native(self, path: &str) -> bool {
        let path = normalize(path);
        match self {
            Self::Codex { .. } => path.contains("/packages/standalone/"),
            Self::Claude { .. } => {
                path.ends_with("/.local/bin/claude.exe")
                    || path.contains("/.local/share/claude/")
                    || path.contains("/claude/versions/")
            }
            Self::OpenCode { .. } => {
                path.ends_with("/.opencode/bin/opencode")
                    || path.ends_with("/.opencode/bin/opencode.exe")
            }
        }
    }

    fn native_env(self, context: &Context) -> Vec<(String, Option<String>)> {
        let either = |home: fn(&str) -> Option<String>| {
            home(&context.real).or_else(|| home(&context.resolved))
        };
        match self {
            Self::Codex { shared_home } => vec![(
                "CODEX_HOME".into(),
                Some(either(codex_standalone_home).unwrap_or_else(|| shared_home.to_string())),
            )],
            Self::Claude { .. } => Vec::new(),
            // The curl installer writes to `$HOME/.opencode/bin`.
            Self::OpenCode { .. } => either(opencode_native_home)
                .map(|home| vec![("HOME".into(), Some(home))])
                .unwrap_or_default(),
        }
    }
}

#[derive(Debug, Clone)]
struct Context {
    resolved: String,
    real: String,
    env: Environment,
}

impl Context {
    fn either(&self, test: impl Fn(&str) -> bool) -> bool {
        test(&self.resolved) || test(&self.real)
    }
}

fn normalize(path: &str) -> String {
    path.replace('\\', "/").to_lowercase()
}

fn codex_standalone_home(path: &str) -> Option<String> {
    // Replacing slashes and lowering ASCII keeps the byte positions.
    let slashed = path.replace('\\', "/").to_ascii_lowercase();
    let end = slashed.rfind("/packages/standalone/")?;
    let home = &path[..end];
    // `C:` is drive-relative, and an empty home is not `/`.
    let root = home.is_empty() || (home.len() == 2 && home.ends_with(':'));
    Some(path[..end + usize::from(root)].to_string())
}

fn opencode_native_home(path: &str) -> Option<String> {
    let slashed = path.replace('\\', "/");
    let lower = slashed.to_ascii_lowercase();
    ["/.opencode/bin/opencode.exe", "/.opencode/bin/opencode"]
        .iter()
        .find(|suffix| lower.ends_with(*suffix))
        .map(|suffix| match slashed.len() - suffix.len() {
            0 => "/".to_string(),
            end => slashed[..end].to_string(),
        })
}

/// Hashed so that no secret of the environment is part of a key.
fn environment_key(env: &Environment) -> String {
    let pairs: Vec<(&String, &String)> = env.iter().collect();
    let text = serde_json::to_string(&pairs).unwrap_or_default();
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn whole(env: &Environment) -> Vec<(String, Option<String>)> {
    env.iter()
        .map(|(name, value)| (name.clone(), Some(value.clone())))
        .collect()
}

fn action(
    executable: &str,
    args: &[&str],
    lock_key: impl Into<String>,
    env: Vec<(String, Option<String>)>,
) -> UpdateAction {
    let args: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
    UpdateAction {
        command: command_line(executable, &args),
        executable: executable.to_string(),
        args,
        lock_key: lock_key.into(),
        env,
    }
}

fn read_wrapper_script(path: &str) -> String {
    let small = std::fs::metadata(path).is_ok_and(|info| info.len() <= WRAPPER_SCRIPT_MAX_BYTES);
    if !small {
        return String::new();
    }
    std::fs::read_to_string(path).unwrap_or_default()
}

fn mask_version_folders(path: &str) -> String {
    static VERSIONED: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"\d+\.\d+").ok());
    path.split('/')
        .map(|segment| match VERSIONED.as_ref() {
            Some(versioned) if versioned.is_match(segment) => "*",
            _ => segment,
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// `npmGlobalPrefixFromCommandPath`: npm's layout where `lib` holds modules.
fn npm_lib_prefix(real: &str, package: &str) -> Option<String> {
    let slashed = real.replace('\\', "/");
    let lower = slashed.to_ascii_lowercase();
    let index = lower.rfind(&format!("/lib/node_modules/{}/", package.to_lowercase()))?;
    let before = &lower[..index];
    if before.contains("/node_modules/") {
        return None;
    }
    // Mise tool layouts resemble npm globals; only its Node install is npm's.
    static MISE_TOOL: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"/mise/installs/([^/]+)/[^/]+$").ok());
    let tool = MISE_TOOL
        .as_ref()
        .and_then(|pattern| pattern.captures(before))
        .and_then(|found| found.get(1));
    if tool.is_some_and(|tool| tool.as_str() != "node") {
        return None;
    }
    Some(if index == 0 {
        "/".to_string()
    } else {
        slashed[..index].to_string()
    })
}

fn package_directory(root: &Path, package: &str) -> PathBuf {
    package
        .split('/')
        .fold(root.join("node_modules"), |path, part| path.join(part))
}

fn npm_prefix(context: &Context, package: &str) -> Option<String> {
    if let Some(prefix) = npm_lib_prefix(&context.real, package) {
        return Some(prefix);
    }
    if !cfg!(windows) {
        return None;
    }
    let has_manifest = |prefix: &Path| {
        package_directory(prefix, package)
            .join("package.json")
            .exists()
    };
    // Windows npm shims sit beside node_modules.
    let shim = Path::new(&context.resolved).parent()?;
    if has_manifest(shim) {
        return Some(shim.to_string_lossy().into_owned());
    }
    // A native binary sits below `<prefix>\node_modules\<pkg>\`; only a global
    // install also has npm's root shim.
    let slashed = context.real.replace('\\', "/").to_ascii_lowercase();
    let index = slashed.find(&format!("/node_modules/{}/", package.to_lowercase()))?;
    if index == 0 {
        return None;
    }
    let prefix = &context.real[..index];
    let name = Path::new(&context.real).file_stem()?.to_string_lossy();
    let root = Path::new(prefix);
    (root.join(format!("{name}.cmd")).exists() && has_manifest(root)).then(|| prefix.to_string())
}

/// Re-resolves the command with its own folder removed from PATH.
fn next_on_path(context: Context) -> Context {
    let resolved = Path::new(&context.resolved);
    let (Some(shim), Some(name)) = (resolved.parent(), resolved.file_stem()) else {
        return context;
    };
    let key = |folder: &str| normalize(folder).trim_end_matches('/').to_string();
    let shim = key(&shim.to_string_lossy());
    let delimiter = if cfg!(windows) { ';' } else { ':' };
    let env: Environment = context
        .env
        .iter()
        .map(|(variable, value)| {
            let value = if variable.eq_ignore_ascii_case("path") {
                value
                    .split(delimiter)
                    .filter(|entry| key(entry) != shim)
                    .collect::<Vec<_>>()
                    .join(&delimiter.to_string())
            } else {
                value.clone()
            };
            (variable.clone(), value)
        })
        .collect();
    let Some(next) = find_command(&name.to_string_lossy(), &env) else {
        return context;
    };
    let real = real_path(Path::new(&next)).unwrap_or_else(|| next.clone());
    Context {
        resolved: next,
        real,
        env: context.env,
    }
}

fn is_vite_plus(path: &str) -> bool {
    let path = normalize(path);
    [
        "/.vite-plus/bin/",
        "/.local/share/vite-plus/bin/",
        "/appdata/local/vite-plus/bin/",
    ]
    .iter()
    .any(|folder| path.contains(folder))
}

/// With `vp env off`, a Vite+ shim runs the next command of its name on PATH.
fn follow_vite_plus_shim(context: Context) -> Context {
    if !is_vite_plus(&context.resolved) {
        return context;
    }
    let Some(data) = Path::new(&context.resolved).parent().and_then(Path::parent) else {
        return context;
    };
    let mut folders = Vec::new();
    if env::lookup(&context.env, "VP_HOME").is_none_or(str::is_empty) {
        let slashed = data.to_string_lossy().replace('\\', "/");
        if let Some(home) = slashed.strip_suffix("/.local/share/vite-plus") {
            let config = env::lookup(&context.env, "XDG_CONFIG_HOME")
                .filter(|value| !value.is_empty())
                .map_or_else(|| Path::new(home).join(".config"), PathBuf::from);
            folders.push(config.join("vite-plus"));
        }
    }
    folders.push(data.to_path_buf());
    let config = folders
        .iter()
        .find_map(|folder| std::fs::read_to_string(folder.join("config.json")).ok())
        .unwrap_or_default();
    let system_first = serde_json::from_str::<Value>(&config)
        .is_ok_and(|config| config["shimMode"] == "system_first");
    if system_first {
        next_on_path(context)
    } else {
        context
    }
}

fn is_winget_claude(path: &str) -> bool {
    static PATTERN: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(r"^[a-z]:/(users/[^/]+/appdata/local/microsoft|program files( \(x86\))?)/winget/(links|packages/anthropic\.claudecode_[^/]+)/claude\.exe$").ok()
    });
    PATTERN
        .as_ref()
        .is_some_and(|pattern| pattern.is_match(&normalize(path)))
}

fn is_chocolatey_claude(path: &str, env: &Environment) -> bool {
    let path = normalize(path);
    if path.ends_with("/chocolatey/bin/claude.exe")
        || path.ends_with("/chocolatey/lib/claude-code/tools/claude.exe")
    {
        return true;
    }
    let Some(root) = env::lookup(env, "ChocolateyInstall")
        .map(str::trim)
        .filter(|root| !root.is_empty())
    else {
        return false;
    };
    let root = normalize(root.trim_end_matches(['\\', '/']));
    path == format!("{root}/bin/claude.exe")
        || path == format!("{root}/lib/claude-code/tools/claude.exe")
}

fn is_mise_path(path: &str, env: &Environment) -> bool {
    let path = normalize(path);
    let folder = |name: &str, below: &str| {
        env::lookup(env, name)
            .filter(|root| !root.is_empty())
            .map(|root| {
                let root = normalize(root).trim_end_matches('/').to_string();
                if below.is_empty() {
                    root
                } else {
                    format!("{root}/{below}")
                }
            })
    };
    let under = |root: &Option<String>| {
        root.as_ref()
            .is_some_and(|root| path.starts_with(&format!("{root}/")))
    };
    let installs = [
        folder("MISE_DATA_DIR", "installs"),
        folder("MISE_DATA_DIR", "i"),
        folder("MISE_SYSTEM_DATA_DIR", "installs"),
        folder("MISE_INSTALLS_DIR", ""),
        folder("MISE_INSTALL_STORE_DIR", ""),
        folder("MISE_SYSTEM_INSTALLS_DIR", ""),
    ];
    let others = [
        folder("MISE_DATA_DIR", "shims"),
        folder("MISE_DATA_DIR", "command-wrappers"),
        folder("MISE_SYSTEM_DATA_DIR", "shims"),
    ];
    (path.contains("/mise/installs/") && !path.contains("/mise/installs/node/"))
        || path.contains("/mise/shims/")
        || path.contains("/mise/command-wrappers/")
        || installs
            .iter()
            .any(|root| under(root) && !under(&root.as_ref().map(|root| format!("{root}/node"))))
        || others.iter().any(under)
}

/// A mise shim or command wrapper is a link to mise itself.
fn is_mise_program(path: &str) -> bool {
    let path = normalize(path);
    matches!(path.rsplit('/').next(), Some("mise" | "mise.exe"))
}

fn is_mise_script(path: &str) -> bool {
    static RUNS: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"\bmise\s+(?:x|exec)\b").ok());
    let script = read_wrapper_script(path);
    script.starts_with("#!") && RUNS.as_ref().is_some_and(|runs| runs.is_match(&script))
}

struct MiseInstall {
    path: String,
    requested: Option<String>,
    active: bool,
}

fn mise_installs(listing: &Value) -> Vec<MiseInstall> {
    listing
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|install| {
            Some(MiseInstall {
                path: install["install_path"].as_str()?.to_string(),
                requested: install["requested_version"].as_str().map(String::from),
                active: install["active"] == true,
            })
        })
        .collect()
}

/// `mise ls --json --installed <tool>`, refusing any other tool's installs.
fn mise_tool_installs(listing: &str, tool: &str) -> Vec<MiseInstall> {
    match serde_json::from_str::<Value>(listing) {
        Ok(list @ Value::Array(_)) => mise_installs(&list),
        Ok(Value::Object(by_tool)) if by_tool.keys().all(|key| key == tool) => {
            by_tool.get(tool).map(mise_installs).unwrap_or_default()
        }
        _ => Vec::new(),
    }
}

fn under(path: &str, folder: &str) -> bool {
    path.starts_with(&format!("{}/", normalize(folder).trim_end_matches('/')))
}

/// `resolveMiseProviderMaintenance`; `None` when mise does not own the program.
async fn mise(site: Site<'_>, context: &Context) -> Option<Capabilities> {
    let (tool, upgrade) = site.mise();
    let shim = is_mise_program(&context.real);
    let looks_mise = shim
        || context.either(|path| is_mise_path(path, &context.env))
        || is_mise_script(&context.real);
    let manual = |install: &str| Capabilities {
        install_path: Some(install.to_string()),
        ..Capabilities::manual(site.driver(), Some(site.package()))
    };
    let not_owned = |install: &str| looks_mise.then(|| manual(install));
    let resolved = normalize(&context.resolved);
    let name = resolved.rsplit('/').next().unwrap_or_default();
    let name = [".exe", ".cmd", ".bat", ".ps1"]
        .iter()
        .find_map(|extension| name.strip_suffix(extension))
        .unwrap_or(name);
    // A shim runs whatever mise resolves for its own name.
    if shim && name != tool {
        return Some(manual(&context.real));
    }
    let Some(program) =
        find_command("mise", &context.env).or_else(|| shim.then(|| context.real.clone()))
    else {
        return not_owned(&context.real);
    };
    let real_or = |path: &str| real_path(Path::new(path)).unwrap_or_else(|| path.to_string());
    let which = short_probe(&program, &["which", tool], &context.env)
        .await
        .map(|output| output.trim().to_string())
        .filter(|output| !output.is_empty())
        .map(|path| real_or(&path));
    let Some(binary) = (if shim {
        which.clone()
    } else {
        Some(context.real.clone())
    }) else {
        return Some(manual(&context.real));
    };
    let lowered = normalize(&binary);
    let runs_binary = which
        .as_deref()
        .is_some_and(|path| normalize(path) == lowered);
    let Some(listing) = short_probe(
        &program,
        &["ls", "--json", "--installed", tool],
        &context.env,
    )
    .await
    else {
        return if runs_binary {
            Some(manual(&binary))
        } else {
            not_owned(&binary)
        };
    };
    let owning: Vec<MiseInstall> = mise_tool_installs(&listing, tool)
        .into_iter()
        .filter(|install| under(&lowered, &real_or(&install.path)))
        .collect();
    // `mise which` also resolves other tools' binaries, such as npm globals.
    if owning.is_empty() {
        return not_owned(&binary);
    }
    if !runs_binary {
        return Some(manual(&binary));
    }
    let found = owning
        .iter()
        .find(|install| install.active && install.requested.as_deref() == Some("latest"));
    let Some(install) = found.filter(|_| upgrade) else {
        return Some(manual(&binary));
    };
    if !shim {
        // A fixed version's path would keep running the pruned binary.
        let folder = install.path.replace('\\', "/");
        let folder = folder.trim_end_matches('/');
        let folder = folder.rsplit_once('/').map_or(folder, |(parent, _)| parent);
        let through_latest = [folder.to_string(), real_or(folder)]
            .iter()
            .any(|folder| under(&resolved, &format!("{folder}/latest")));
        if !through_latest {
            return Some(manual(&binary));
        }
    }
    // `mise upgrade <short name>` skips a tool configured by its backend name.
    let configured = short_probe(&program, &["ls", "--json", "--installed"], &context.env)
        .await
        .and_then(|output| serde_json::from_str::<Value>(&output).ok())
        .and_then(|listing| {
            listing.as_object()?.iter().find_map(|(name, installs)| {
                mise_installs(installs)
                    .iter()
                    .any(|candidate| candidate.path == install.path)
                    .then(|| name.clone())
            })
        })
        .unwrap_or_else(|| tool.to_string());
    let mut update = action(
        &program,
        &["upgrade", &configured],
        "mise",
        whole(&context.env),
    );
    update.command = format!("mise upgrade {configured}");
    let key = ["mise", &program, tool, &environment_key(&context.env)].join("\0");
    Some(Capabilities {
        update: Some(update),
        latest_version: Some(None),
        lookup: Some(Lookup::Mise {
            mise: program,
            tool: tool.to_string(),
            env: context.env.clone(),
        }),
        cache_key: Some(key),
        command_path: Some(mask_version_folders(&lowered)),
        ..Capabilities::manual(site.driver(), Some(site.package()))
    })
}

/// Volta's bin entries only identify its shim; the package image proves it.
fn is_volta(context: &Context, package: &str) -> bool {
    let Some(home) = Path::new(&context.resolved).parent().and_then(Path::parent) else {
        return false;
    };
    let image = package.split('/').fold(
        home.join("tools").join("image").join("packages"),
        |path, part| path.join(part),
    );
    if !image.exists() {
        return false;
    }
    let real = normalize(&context.real);
    if matches!(
        real.rsplit('/').next(),
        Some("volta-shim" | "volta-shim.exe")
    ) {
        return true;
    }
    let script = read_wrapper_script(&context.real).replace("\r\n", "\n");
    let script = script.strip_suffix('\n').unwrap_or(&script);
    script == "@echo off\nvolta run %~n0 %*"
        || script == "#!/bin/bash\nvolta run \"$(basename $0)\" \"$@\""
}

/// `resolvePackageManagedProviderMaintenance`.
async fn owner(site: Site<'_>, context: &Context) -> Capabilities {
    let driver = site.driver();
    let package = site.package();
    let manual = Capabilities {
        install_path: Some(context.real.clone()),
        ..Capabilities::manual(driver, Some(package))
    };
    if matches!(site, Site::Claude { .. }) && cfg!(windows) {
        // `claude update` exits 0 without updating a WinGet install.
        if context.either(is_winget_claude) {
            return manual;
        }
        // Only an administrator can upgrade a Chocolatey install.
        if context.either(|path| is_chocolatey_claude(path, &context.env)) {
            return Capabilities {
                manual_command: Some("choco upgrade claude-code".into()),
                latest_version: Some(None),
                lookup: Some(Lookup::Chocolatey {
                    env: context.env.clone(),
                }),
                ..manual
            };
        }
    }
    if let Some(capabilities) = mise(site, context).await {
        return capabilities;
    }
    let updates = |update: UpdateAction| Capabilities {
        update: Some(update),
        ..Capabilities::manual(driver, Some(package))
    };
    let native = updates(action(
        &context.resolved,
        site.native_args(),
        format!("{driver}-native"),
        site.native_env(context),
    ));
    // A native-looking launcher can still delegate to an npm-owned install.
    if context.either(|path| site.is_native(path))
        && npm_lib_prefix(&context.real, package).is_none()
    {
        return native;
    }
    let project = context.either(|path| normalize(path).contains("/node_modules/"));
    // Every vendor updater here is only offered for its own install path.
    let fallback = if project || !context.either(|path| site.is_native(path)) {
        manual
    } else {
        native
    };
    let latest = format!("{package}@latest");
    if context.either(is_vite_plus) {
        return Capabilities {
            lookup: Some(Lookup::VitePlus {
                package: package.into(),
                env: context.env.clone(),
            }),
            cache_key: Some(
                ["vite-plus-global", package, &environment_key(&context.env)].join("\0"),
            ),
            ..updates(action(
                "vp",
                &["i", "-g", package],
                "vite-plus-global",
                whole(&context.env),
            ))
        };
    }
    let bun = [&context.resolved, &context.real].into_iter().find(|path| {
        let path = normalize(path);
        path.rsplit_once('/')
            .is_some_and(|(folder, _)| folder.ends_with("/.bun/bin"))
    });
    if let Some(bun) = bun {
        let mut env = context.env.clone();
        // Without it a service can update a different global install.
        if let Some(root) = Path::new(bun).parent().and_then(Path::parent) {
            env.insert("BUN_INSTALL".into(), root.to_string_lossy().into_owned());
        }
        return Capabilities {
            lookup: Some(Lookup::Bun {
                package: package.into(),
                env: env.clone(),
            }),
            ..updates(action(
                "bun",
                &["i", "-g", &latest],
                "bun-global",
                whole(&env),
            ))
        };
    }
    let pnpm = [
        "/.local/share/pnpm/",
        "/library/pnpm/",
        "/local/share/pnpm/",
        "/appdata/local/pnpm/",
        "/pnpm/global/",
    ];
    if context.either(|path| {
        let path = normalize(path);
        pnpm.iter().any(|folder| path.contains(folder))
    }) {
        // pnpm 10 skips unapproved scripts; the approval flag needs 10.4.
        let approves = short_probe("pnpm", &["--version"], &context.env)
            .await
            .is_some_and(|version| semver::satisfies(version.trim(), ">=10.4.0"));
        let allow = format!("--allow-build={package}");
        let mut args = vec!["add", "-g"];
        if approves {
            args.push(&allow);
        }
        args.push(&latest);
        return Capabilities {
            lookup: Some(Lookup::Pnpm {
                package: package.into(),
                env: context.env.clone(),
            }),
            ..updates(action("pnpm", &args, "pnpm-global", whole(&context.env)))
        };
    }
    static YARN: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"/yarn/(data/)?global/node_modules/").ok());
    if context.either(|path| {
        YARN.as_ref()
            .is_some_and(|yarn| yarn.is_match(&normalize(path)))
    }) {
        return updates(action(
            "yarn",
            &["global", "add", &latest],
            "yarn-global",
            whole(&context.env),
        ));
    }
    if is_volta(context, package) {
        return updates(action(
            "volta",
            &["install", &latest],
            "volta",
            whole(&context.env),
        ));
    }
    if let Some(prefix) = npm_prefix(context, package) {
        // npm 12 needs script approval to install native binaries.
        let allow = format!("--allow-scripts={package}");
        let args = ["install", "-g", "--prefix", &prefix, &allow, &latest];
        let lock = format!("npm-global:{}", normalize(&prefix));
        let key = [
            "npm-global",
            &normalize(&prefix),
            package,
            &environment_key(&context.env),
        ]
        .join("\0");
        return Capabilities {
            // Only npm's own answer is worth advertising.
            latest_version: Some(None),
            lookup: Some(Lookup::NpmGlobal {
                package: package.into(),
                prefix: prefix.clone(),
                env: context.env.clone(),
            }),
            cache_key: Some(key),
            ..updates(action("npm", &args, lock, whole(&context.env)))
        };
    }
    fallback
}

/// `withConfiguredNpmVersionLookup`: npm owns the registry, its login and its
/// proxy, so it is asked rather than the public registry.
fn ask_configured_npm(
    mut capabilities: Capabilities,
    env: &Environment,
    cache: Option<&Path>,
) -> Capabilities {
    let Some(package) = capabilities.package_name else {
        return capabilities;
    };
    if capabilities.latest_version.is_some() {
        return capabilities;
    }
    let env = capabilities.update.as_ref().map_or_else(
        || env.clone(),
        |update| env::merge_instance(env, &update.env),
    );
    let Some(npm) = find_command("npm", &env) else {
        return capabilities;
    };
    let key = [
        "configured-npm",
        &npm,
        package,
        &environment_key(&env),
        &capabilities.installer_key().unwrap_or_default(),
    ]
    .join("\0");
    let folder: String = form_urlencoded::byte_serialize(package.as_bytes()).collect();
    capabilities.lookup = Some(Lookup::NpmView {
        npm,
        package: package.into(),
        env,
        cache: cache.map(|cache| cache.join(folder)),
        installer: capabilities.lookup.take().map(Box::new),
    });
    capabilities.latest_version = Some(None);
    capabilities.cache_key = Some(key);
    capabilities
}

/// The vendor's release channel for a native Claude Code install.
fn claude_channel(server_env: &Environment) -> String {
    let managed = env::lookup(server_env, "PROGRAMFILES")
        .filter(|folder| !folder.is_empty())
        .unwrap_or("C:\\Program Files");
    let managed = Path::new(managed).join("ClaudeCode");
    let home = env::home_directory(server_env);
    let config = match env::lookup(server_env, "CLAUDE_CONFIG_DIR")
        .map(str::trim)
        .filter(|folder| !folder.is_empty())
    {
        Some(folder) => PathBuf::from(env::expand_home(folder, &home)),
        None => Path::new(&home).join(".claude"),
    };
    let mut drop_ins: Vec<PathBuf> = std::fs::read_dir(managed.join("managed-settings.d"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name().is_some_and(|name| {
                let name = name.to_string_lossy();
                name.ends_with(".json") && !name.starts_with('.')
            })
        })
        .collect();
    drop_ins.sort();
    let mut channel = "latest".to_string();
    for path in [
        config.join("settings.json"),
        managed.join("managed-settings.json"),
    ]
    .into_iter()
    .chain(drop_ins)
    {
        let named = std::fs::read_to_string(path)
            .ok()
            .and_then(|text| lenient_json(&text))
            .and_then(|settings| settings["autoUpdatesChannel"].as_str().map(String::from));
        if let Some(named @ ("latest" | "stable")) = named.as_deref() {
            channel = named.to_string();
        }
    }
    channel
}

/// The update rules of the program `binary` names in `env`.
pub async fn resolve(
    site: Site<'_>,
    binary: &str,
    env: &Environment,
    npm_cache: Option<&Path>,
) -> Capabilities {
    let binary = match binary.trim() {
        "" => match site {
            Site::Codex { .. } => "codex",
            Site::Claude { .. } => "claude",
            Site::OpenCode { .. } => "opencode",
        }
        .to_string(),
        path => env::expand_home(path, &env::home_directory(env)),
    };
    let nothing = || Capabilities::manual(site.driver(), Some(site.package()));
    let found = find_command(&binary, env)
        .and_then(|resolved| Some((real_path(Path::new(&resolved))?, resolved)));
    let mut capabilities = match found {
        None => nothing(),
        Some((real, resolved)) => {
            let context = follow_vite_plus_shim(Context {
                resolved,
                real,
                env: env.clone(),
            });
            let mut capabilities = owner(site, &context).await;
            if matches!(site, Site::Codex { .. }) && capabilities.update.is_some() {
                capabilities.install_path = Some(context.resolved.clone());
            }
            if capabilities.command_path.is_none() {
                let path = normalize(&context.real);
                // An npm global updates in place, maybe in a version's folder.
                capabilities.command_path =
                    Some(if npm_lib_prefix(&context.real, site.package()).is_some() {
                        path
                    } else {
                        mask_version_folders(&path)
                    });
            }
            capabilities
        }
    };
    capabilities = ask_configured_npm(capabilities, env, npm_cache);
    // The vendors' own channels can lag npm's latest tag.
    match (site, capabilities.lock_key()) {
        (Site::Codex { .. }, Some("codex-native")) => {
            capabilities.latest_version = Some(None);
            capabilities.cache_key = Some(CODEX_CHANNEL.into());
            capabilities.lookup = Some(Lookup::CodexChannel);
        }
        (Site::Claude { server_env }, Some("claudeAgent-native")) => {
            let channel = claude_channel(server_env);
            capabilities.latest_version = Some(None);
            capabilities.cache_key = Some(format!("{CLAUDE_RELEASES}/{channel}"));
            capabilities.lookup = Some(Lookup::ClaudeChannel { channel });
        }
        _ => {}
    }
    capabilities
}

/// Only a standalone `agy` updates itself; anything else is left to its owner.
pub fn antigravity_path(executable: &str, env: &Environment, user_home: &str) -> Capabilities {
    // The channel is asked even for an install Ocean cannot update.
    let watched = || Capabilities {
        latest_version: Some(None),
        lookup: Some(Lookup::AntigravityManifest),
        cache_key: Some("antigravity-cli-manifest".into()),
        ..Capabilities::manual("antigravity", None)
    };
    let manual = |install: &str| Capabilities {
        install_path: Some(install.to_string()),
        ..watched()
    };
    let Some(real) = real_path(Path::new(executable)) else {
        return manual(executable);
    };
    let path = Path::new(&real);
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let marker = |extension: &str| {
        std::fs::metadata(path.with_extension(extension))
            .is_ok_and(|info| info.is_file() && info.len() > 0)
    };
    let launcher = matches!(
        name.as_str(),
        "volta-shim" | "volta-shim.exe" | "mise" | "mise.exe" | "aqua-proxy" | "aqua-proxy.exe"
    ) || (cfg!(windows)
        && (!name.ends_with(".exe") || marker("bunx") || marker("shim")));
    if launcher {
        return manual(&real);
    }
    let local = env::lookup(env, "LOCALAPPDATA")
        .map(str::trim)
        .filter(|folder| !folder.is_empty());
    let roots: Vec<PathBuf> = match local {
        Some(folder) => vec![
            PathBuf::from(folder),
            PathBuf::from(real_path(Path::new(folder)).unwrap_or_else(|| folder.to_string())),
        ],
        None => vec![
            Path::new(user_home).join("AppData").join("Local"),
            PathBuf::from(real_path(Path::new(user_home)).unwrap_or_else(|| user_home.to_string()))
                .join("AppData")
                .join("Local"),
        ],
    };
    let official = roots.iter().any(|root| {
        normalize(&real)
            == normalize(
                &root
                    .join("agy")
                    .join("bin")
                    .join("agy.exe")
                    .to_string_lossy(),
            )
    });
    let writable = |path: &Path| {
        std::fs::metadata(path).is_ok_and(|info| info.is_dir() || !info.permissions().readonly())
    };
    if !official || !writable(path) || !path.parent().is_some_and(writable) {
        return manual(&real);
    }
    let mut environment: Vec<(String, Option<String>)> = whole(env)
        .into_iter()
        .filter(|(name, _)| !name.eq_ignore_ascii_case("AGY_CLI_DISABLE_AUTO_UPDATE"))
        .collect();
    environment.push(("AGY_CLI_DISABLE_AUTO_UPDATE".into(), None));
    let mut update = action(
        &real,
        &["update"],
        format!("antigravity-path:{}", normalize(&real)),
        environment,
    );
    update.command = "agy update".into();
    Capabilities {
        update: Some(update),
        require_verified: true,
        ..watched()
    }
}
