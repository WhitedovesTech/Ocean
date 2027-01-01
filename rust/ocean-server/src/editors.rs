//! Node's `externalLauncher` for Windows: which editors are installed, and
//! `shell.openInEditor`.

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

use base64::Engine as _;
use regex::Regex;
use serde_json::{Value, json};

use crate::asset_links::expand_home;

#[derive(Clone, Copy, PartialEq)]
enum Style {
    DirectPath,
    Goto,
    LineColumn,
}

struct Editor {
    id: &'static str,
    label: &'static str,
    commands: &'static [&'static str],
    base_args: &'static [&'static str],
    style: Style,
}

macro_rules! editor {
    ($id:literal, $label:literal, $commands:expr, $style:ident) => {
        editor!($id, $label, $commands, $style, &[])
    };
    ($id:literal, $label:literal, $commands:expr, $style:ident, $base:expr) => {
        Editor {
            id: $id,
            label: $label,
            commands: $commands,
            base_args: $base,
            style: Style::$style,
        }
    };
}

/// `EDITORS` in `packages/contracts/src/editor.ts`, in its order.
const EDITORS: &[Editor] = &[
    editor!("cursor", "Cursor", &["cursor"], Goto, &["--classic"]),
    editor!("trae", "Trae", &["trae"], Goto),
    editor!("kiro", "Kiro", &["kiro"], Goto, &["ide"]),
    editor!("vscode", "VS Code", &["code"], Goto),
    editor!(
        "vscode-insiders",
        "VS Code Insiders",
        &["code-insiders"],
        Goto
    ),
    editor!("vscodium", "VSCodium", &["codium"], Goto),
    editor!("zed", "Zed", &["zed", "zeditor"], DirectPath),
    editor!(
        "antigravity",
        "Antigravity",
        &["antigravity-ide", "agy-ide"],
        Goto
    ),
    editor!("idea", "IntelliJ IDEA", &["idea"], LineColumn),
    editor!("aqua", "Aqua", &["aqua"], LineColumn),
    editor!("clion", "CLion", &["clion"], LineColumn),
    editor!("datagrip", "DataGrip", &["datagrip"], LineColumn),
    editor!("dataspell", "DataSpell", &["dataspell"], LineColumn),
    editor!("goland", "GoLand", &["goland"], LineColumn),
    editor!("phpstorm", "PhpStorm", &["phpstorm"], LineColumn),
    editor!("pycharm", "PyCharm", &["pycharm"], LineColumn),
    editor!("rider", "Rider", &["rider"], LineColumn),
    editor!("rubymine", "RubyMine", &["rubymine"], LineColumn),
    editor!("rustrover", "RustRover", &["rustrover"], LineColumn),
    editor!("webstorm", "WebStorm", &["webstorm"], LineColumn),
    editor!("file-manager", "File Manager", &[], DirectPath),
    editor!("devin", "Devin", &["devin-desktop"], Goto),
];

const FILE_MANAGER: &str = "file-manager";

fn variable(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

fn extensions() -> Vec<String> {
    let parsed: Vec<String> = variable("PATHEXT")
        .unwrap_or_default()
        .split(';')
        .map(str::trim)
        .filter(|extension| !extension.is_empty())
        .map(|extension| format!(".{}", extension.trim_start_matches('.').to_uppercase()))
        .collect();
    if parsed.is_empty() {
        [".COM", ".EXE", ".BAT", ".CMD"].map(str::to_string).into()
    } else {
        parsed
    }
}

/// The file a command names, as Node's `resolveCommandPath` finds it.
fn command_path(command: &str) -> Option<PathBuf> {
    let extensions = extensions();
    let own = Path::new(command)
        .extension()
        .map(|extension| format!(".{}", extension.to_string_lossy().to_uppercase()))
        .filter(|extension| extensions.contains(extension));
    let names: Vec<String> = match own {
        Some(_) => vec![command.to_string()],
        None => extensions
            .iter()
            .map(|extension| format!("{command}{extension}"))
            .collect(),
    };
    if command.contains(['/', '\\']) {
        return names.iter().map(PathBuf::from).find(|path| path.is_file());
    }
    crate::shell_path::inherited()
        .split(';')
        .map(|entry| entry.trim().trim_matches('"'))
        .filter(|entry| !entry.is_empty())
        .find_map(|entry| {
            names
                .iter()
                .map(|name| Path::new(entry).join(name))
                .find(|path| path.is_file())
        })
}

fn available(command: &str) -> bool {
    command_path(command).is_some()
}

fn is_shim(path: &Path) -> bool {
    path.extension().is_some_and(|extension| {
        extension.eq_ignore_ascii_case("cmd") || extension.eq_ignore_ascii_case("bat")
    })
}

struct Found {
    command: String,
    base_args: &'static [&'static str],
}

fn found(command: impl Into<String>, editor: &Editor) -> Found {
    Found {
        command: command.into(),
        base_args: editor.base_args,
    }
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Kiro's IDE launcher takes no `ide` word; only its router does.
fn is_ide_launcher(command: &Path) -> bool {
    let real = crate::node_paths::real_path(command)
        .ok()
        .flatten()
        .unwrap_or_else(|| command.to_path_buf());
    let Some(install) = real.parent().and_then(Path::parent) else {
        return false;
    };
    let lower = text(install).to_lowercase().replace('/', "\\");
    lower.ends_with("\\resources\\app") || install.join("resources").join("app").exists()
}

fn prerelease_zed(path: &Path) -> bool {
    let full = text(path);
    let mut folders: Vec<&str> = full.split(['\\', '/']).collect();
    folders.pop();
    folders
        .iter()
        .rev()
        .map(|folder| folder.to_lowercase())
        .find(|folder| folder.contains("zed"))
        .is_some_and(|folder| folder.contains("nightly") || folder.contains("preview"))
}

fn install_names(editor: &Editor) -> Vec<&'static str> {
    match editor.id {
        "vscode" => vec!["Visual Studio Code"],
        "vscode-insiders" => vec!["Visual Studio Code - Insiders"],
        "antigravity" => vec!["Antigravity IDE"],
        "idea" => vec![
            "IntelliJ IDEA",
            "IntelliJ IDEA CE",
            "IntelliJ IDEA Ultimate",
        ],
        "pycharm" => vec!["PyCharm", "PyCharm CE"],
        "rider" => vec!["Rider", "JetBrains Rider"],
        "zed" => vec!["Zed", "Zed Preview", "Zed Nightly", "Zed Dev"],
        _ => vec![editor.label],
    }
}

/// How to start an editor, as Node's `resolveEditorCommand` picks it.
fn editor_command(editor: &Editor) -> Option<Found> {
    let first = *editor.commands.first()?;
    if editor.id == "zed" {
        let mut fallback = None;
        for command in editor.commands {
            let matches = command_paths(command);
            if let Some(stable) = matches.iter().find(|path| !prerelease_zed(path)) {
                let leads = fallback.is_none() && matches.first() == Some(stable);
                let command = if leads {
                    command.to_string()
                } else {
                    text(stable)
                };
                return Some(found(command, editor));
            }
            if fallback.is_none() && !matches.is_empty() {
                fallback = Some(*command);
            }
        }
        if let Some(command) = fallback {
            return Some(found(command, editor));
        }
    } else {
        for command in editor.commands {
            if editor.id == "kiro" {
                let Some(path) = command_path(command) else {
                    continue;
                };
                return Some(Found {
                    base_args: if is_ide_launcher(&path) {
                        &[]
                    } else {
                        editor.base_args
                    },
                    command: text(&path),
                });
            }
            if editor.style == Style::LineColumn {
                let Some(resolved) = command_path(command) else {
                    continue;
                };
                // IDE installers put a `.bat` on PATH, which would open consoles.
                if !is_shim(&resolved) {
                    return Some(found(*command, editor));
                }
                let beside = [format!("{command}64.exe"), format!("{command}.exe")]
                    .into_iter()
                    .filter_map(|name| Some(resolved.parent()?.join(name)))
                    .find(|path| path.exists());
                return Some(found(
                    beside.map_or_else(|| command.to_string(), |path| text(&path)),
                    editor,
                ));
            }
            if available(command) {
                return Some(found(*command, editor));
            }
        }
    }
    installed(editor, first)
}

/// Every match of a name on PATH, for an editor whose first may be a preview.
fn command_paths(command: &str) -> Vec<PathBuf> {
    let extensions = extensions();
    crate::shell_path::inherited()
        .split(';')
        .map(|entry| entry.trim().trim_matches('"'))
        .filter(|entry| !entry.is_empty())
        .filter_map(|entry| {
            extensions
                .iter()
                .map(|extension| Path::new(entry).join(format!("{command}{extension}")))
                .find(|path| path.is_file())
        })
        .collect()
}

/// The usual install folders, for an editor that is not on PATH.
fn installed(editor: &Editor, command: &str) -> Option<Found> {
    let local = variable("LOCALAPPDATA").filter(|value| !value.is_empty());
    let mut roots: Vec<PathBuf> = local
        .iter()
        .map(|local| Path::new(local).join("Programs"))
        .collect();
    roots.extend(
        ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"]
            .iter()
            .filter_map(|name| variable(name).filter(|value| !value.is_empty()))
            .map(PathBuf::from),
    );
    let mut candidates: Vec<PathBuf> = Vec::new();
    let mut toolbox = None;
    if editor.style == Style::LineColumn {
        if let Some(local) = &local {
            let scripts = Path::new(local).join("JetBrains/Toolbox/scripts");
            candidates.push(scripts.join(format!("{command}.cmd")));
            toolbox = Some(scripts);
        }
        let names = install_names(editor);
        for folder in roots
            .iter()
            .flat_map(|root| [root.clone(), root.join("JetBrains")])
        {
            let Ok(entries) = fs::read_dir(&folder) else {
                continue;
            };
            let mut entries: Vec<String> = entries
                .filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect();
            entries.sort();
            for entry in entries {
                if names
                    .iter()
                    .any(|name| entry == *name || entry.starts_with(&format!("{name} ")))
                {
                    let bin = folder.join(&entry).join("bin");
                    candidates.push(bin.join(format!("{command}64.exe")));
                    candidates.push(bin.join(format!("{command}.exe")));
                }
            }
        }
    } else {
        let name = match editor.id {
            "vscode" => "Microsoft VS Code",
            "vscode-insiders" => "Microsoft VS Code Insiders",
            _ => editor.label,
        };
        for root in &roots {
            let install = root.join(name);
            candidates.extend([
                install
                    .join("resources/app/bin")
                    .join(format!("{command}.cmd")),
                install.join("resources/app/bin/code.cmd"),
                install.join("bin").join(format!("{command}.cmd")),
                install.join("bin/code.cmd"),
            ]);
            if editor.id == "zed" {
                candidates.extend([install.join("bin/zed.exe"), install.join("zed.exe")]);
            }
        }
    }
    // Toolbox names a second script `idea1`, tried after every usual place.
    if let Some(scripts) = toolbox
        && let Ok(entries) = fs::read_dir(&scripts)
    {
        let mut numbered: Vec<String> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|entry| {
                entry
                    .strip_prefix(command)
                    .and_then(|rest| rest.strip_suffix(".cmd"))
                    .is_some_and(|number| {
                        !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
                    })
            })
            .collect();
        numbered.sort_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
        candidates.extend(numbered.into_iter().map(|entry| scripts.join(entry)));
    }
    candidates
        .iter()
        .find_map(|candidate| command_path(&text(candidate)))
        .map(|path| Found {
            base_args: if editor.id == "kiro" {
                &[]
            } else {
                editor.base_args
            },
            command: text(&path),
        })
}

fn powershell() -> String {
    let root = variable("SYSTEMROOT")
        .filter(|value| !value.is_empty())
        .or_else(|| variable("windir").filter(|value| !value.is_empty()))
        .unwrap_or_else(|| r"C:\Windows".to_string());
    format!(r"{root}\System32\WindowsPowerShell\v1.0\powershell.exe")
}

#[derive(Clone)]
struct Discovery {
    editors: Vec<&'static str>,
    reveal: bool,
}

const DISCOVERY_TTL: Duration = Duration::from_secs(60);
static DISCOVERY: LazyLock<Mutex<Option<(Instant, Discovery)>>> = LazyLock::new(Mutex::default);

fn discover() -> Discovery {
    let empty = Discovery {
        editors: Vec::new(),
        reveal: false,
    };
    if !cfg!(windows) {
        return empty;
    }
    let Ok(mut cached) = DISCOVERY.lock() else {
        return empty;
    };
    if let Some((read, discovery)) = &*cached
        && read.elapsed() < DISCOVERY_TTL
    {
        return discovery.clone();
    }
    let editors: Vec<&'static str> = EDITORS
        .iter()
        .filter(|editor| match editor.id {
            FILE_MANAGER => available("explorer"),
            _ => editor_command(editor).is_some(),
        })
        .map(|editor| editor.id)
        .collect();
    let reveal = editors.contains(&FILE_MANAGER) && available(&powershell());
    let discovery = Discovery { editors, reveal };
    *cached = Some((Instant::now(), discovery.clone()));
    discovery
}

/// The editor fields of the server configuration.
pub(crate) fn offer(config: &mut serde_json::Map<String, Value>) {
    let discovery = discover();
    config.insert("availableEditors".to_string(), json!(discovery.editors));
    if discovery.reveal {
        config.insert("shellRevealInFileManager".to_string(), json!(true));
        config.insert(
            "shellRevealInFileManagerKind".to_string(),
            json!("file-explorer"),
        );
    }
}

pub(crate) fn is_method(tag: &str) -> bool {
    tag == "shell.openInEditor"
}

/// A request outside the contract, which Node answers with a defect.
pub(crate) fn accepts(payload: &Value) -> bool {
    let positive = |value: Option<&Value>| {
        value.is_none_or(|value| value.as_u64().is_some_and(|number| number > 0))
    };
    payload["cwd"].as_str().is_some_and(|cwd| !cwd.is_empty())
        && payload["editor"]
            .as_str()
            .is_some_and(|id| EDITORS.iter().any(|editor| editor.id == id))
        && payload.get("position").is_none_or(|position| {
            position.is_object()
                && positive(position.get("line"))
                && positive(position.get("column"))
        })
        && payload
            .get("projectRoot")
            .is_none_or(|root| root.as_str().is_some_and(|root| !root.trim().is_empty()))
        && payload.get("reveal").is_none_or(Value::is_boolean)
}

struct Position {
    path: String,
    line: String,
    column: Option<String>,
}

static POSITIONED: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^([^\n\r\u{2028}\u{2029}]*?):([0-9]+)(?::([0-9]+))?$").ok());

fn parse_position(target: &str) -> Option<Position> {
    let found = POSITIONED.as_ref()?.captures(target)?;
    let path = found.get(1)?.as_str();
    (!path.is_empty()).then(|| Position {
        path: path.to_string(),
        line: found[2].to_string(),
        column: found.get(3).map(|column| column.as_str().to_string()),
    })
}

/// Whether JavaScript's `Number(text)` is a number.
fn js_number(text: &str) -> bool {
    let text = text.trim();
    if text.is_empty() || matches!(text, "Infinity" | "+Infinity" | "-Infinity") {
        return true;
    }
    let radix = [
        ("0x", 16),
        ("0X", 16),
        ("0o", 8),
        ("0O", 8),
        ("0b", 2),
        ("0B", 2),
    ];
    if let Some((digits, base)) = radix
        .iter()
        .find_map(|(prefix, base)| Some((text.strip_prefix(prefix)?, *base)))
    {
        return !digits.is_empty() && digits.chars().all(|c| c.is_digit(base));
    }
    text.bytes().all(|byte| b"0123456789.eE+-".contains(&byte)) && text.parse::<f64>().is_ok()
}

fn editor_args(
    editor: &Editor,
    target: &str,
    project_root: Option<&str>,
    position: Option<&Value>,
) -> Vec<String> {
    let number = |value: &Value| value.as_u64().map(|number| number.to_string());
    let parsed = match position {
        None => parse_position(target),
        Some(position) => number(&position["line"]).map(|line| Position {
            path: target.to_string(),
            line,
            column: number(&position["column"]),
        }),
    };
    let positioned = parsed.as_ref().map_or_else(
        || target.to_string(),
        |at| {
            let mut parts = vec![at.path.clone(), at.line.clone()];
            parts.extend(at.column.clone());
            parts.join(":")
        },
    );
    match editor.style {
        Style::DirectPath => vec![positioned],
        Style::Goto => {
            if Path::new(target).is_dir() {
                vec!["--new-window".to_string(), target.to_string()]
            } else if position.is_some() && target.split(':').any(js_number) {
                vec![target.to_string()]
            } else if parsed.is_some() {
                vec!["--goto".to_string(), positioned]
            } else {
                vec![target.to_string()]
            }
        }
        Style::LineColumn => match parsed {
            None => vec![target.to_string()],
            Some(at) => {
                let mut args: Vec<String> = project_root.map(str::to_string).into_iter().collect();
                args.extend(["--line".to_string(), at.line]);
                if let Some(column) = at.column {
                    // JetBrains counts columns from 0.
                    let column = column.parse::<u64>().unwrap_or(1).saturating_sub(1);
                    args.extend(["--column".to_string(), column.to_string()]);
                }
                args.push(at.path);
                args
            }
        },
    }
}

struct Launch {
    editor: &'static str,
    target: String,
    command: String,
    args: Vec<String>,
    detached: bool,
}

fn literal(text: &str) -> String {
    let mut out = String::from("'");
    for c in text.chars() {
        out.push(c);
        // PowerShell reads typographic apostrophes as quotes too.
        if matches!(c, '\'' | '\u{2018}'..='\u{201b}') {
            out.push(c);
        }
    }
    out.push('\'');
    out
}

fn powershell_launch(target: &str, source: &str) -> Launch {
    let utf16: Vec<u8> = source.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let mut args: Vec<String> = [
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-EncodedCommand",
    ]
    .map(str::to_string)
    .into();
    args.push(base64::engine::general_purpose::STANDARD.encode(utf16));
    Launch {
        editor: FILE_MANAGER,
        target: target.to_string(),
        command: powershell(),
        args,
        detached: false,
    }
}

/// Node's reveal: a replacement file manager opens the folder, Explorer selects.
fn reveal_source(target: &str) -> String {
    let parent = Path::new(target)
        .parent()
        .map_or_else(|| target.to_string(), text);
    let bytes = parent.as_bytes();
    let drive = bytes.len() == 3 && bytes[0].is_ascii_alphabetic() && &bytes[1..] == b":\\";
    let class = if drive { "Drive" } else { "Directory" };
    let head = r#"$ProgressPreference = 'SilentlyContinue'; $folderVerb = '"#;
    let middle = r#"', 'Folder' | ForEach-Object { $key = "Registry::HKEY_CLASSES_ROOT\$_\shell"; $verb = (Get-ItemProperty -LiteralPath $key -ErrorAction SilentlyContinue).'(default)'; if ($verb -and $verb -ne 'none') { $handler = Get-ItemProperty -LiteralPath "$key\$verb\command" -ErrorAction SilentlyContinue; if ($handler.DelegateExecute -ne '{11dbb47c-a525-400b-9e80-a54615a090c0}' -and $handler.'(default)' -notmatch '^\s*"?(?:[^"]*[\\/])?explorer\.exe(?:["\s]|$)') { $verb } } }; if ($folderVerb) { Invoke-Item -LiteralPath "#;
    format!(
        "{head}{class}{middle}{} }} else {{ Start-Process 'explorer.exe' -ArgumentList ('/select,\"' + {} + '\"') }}",
        literal(&parent),
        literal(target)
    )
}

fn resolve(payload: &Value) -> Result<Launch, Value> {
    let id = payload["editor"].as_str().unwrap_or_default();
    let Some(editor) = EDITORS.iter().find(|editor| editor.id == id) else {
        return Err(json!({"_tag": "ExternalLauncherUnknownEditorError", "editor": id}));
    };
    let target = expand_home(payload["cwd"].as_str().unwrap_or_default());
    let project_root = payload["projectRoot"]
        .as_str()
        .map(|root| expand_home(root.trim()));
    let mut position = payload.get("position").cloned();
    if editor.id == "zed"
        && let Some(line) = position.as_ref().and_then(|at| at["line"].as_u64())
    {
        // Zed reads an existing path before a position, so an odd name stays literal.
        let column = position
            .as_ref()
            .and_then(|at| at["column"].as_u64())
            .map_or_else(String::new, |column| format!(":{column}"));
        let numbered = target
            .split(':')
            .skip(1)
            .any(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()));
        if numbered || Path::new(&format!("{target}:{line}{column}")).exists() {
            position = Some(json!({}));
        }
    }
    let unsupported = || json!({"_tag": "ExternalLauncherUnsupportedEditorError", "editor": id});
    if !editor.commands.is_empty() {
        let Some(found) = editor_command(editor) else {
            return Err(json!({
                "_tag": "ExternalLauncherCommandNotFoundError",
                "editor": editor.id,
                "command": editor.commands[0],
            }));
        };
        let mut args: Vec<String> = found.base_args.iter().map(|arg| arg.to_string()).collect();
        args.extend(editor_args(
            editor,
            &target,
            project_root.as_deref(),
            position.as_ref(),
        ));
        return Ok(Launch {
            editor: editor.id,
            target,
            command: found.command,
            args,
            detached: true,
        });
    }
    if !available("explorer") {
        return Err(unsupported());
    }
    // Without a position, `a.js:12` is a diagnostic suffix unless it is a name.
    let file = match (&position, parse_position(&target)) {
        (None, Some(at)) if !Path::new(&target).exists() => at.path,
        _ => target.clone(),
    };
    if payload["reveal"] == true {
        if !Path::new(&file).exists() {
            return Err(json!({
                "_tag": "ExternalLauncherRevealTargetMissingError",
                "editor": editor.id,
                "target": target,
            }));
        }
        return Ok(powershell_launch(
            &file,
            &reveal_source(&file.replace('/', "\\")),
        ));
    }
    let source = format!(
        "Invoke-Item -LiteralPath {}",
        literal(&file.replace('/', "\\"))
    );
    Ok(powershell_launch(&file, &source))
}

fn start(launch: Launch) -> Result<(), Value> {
    let Some(path) = command_path(&launch.command) else {
        return Err(json!({
            "_tag": "ExternalLauncherCommandNotFoundError",
            "editor": launch.editor,
            "command": launch.command,
        }));
    };
    let unsafe_argument = |arg: &String| arg.chars().any(|c| c < ' ' || c == '\u{7f}' || c == '"');
    if is_shim(&path) && launch.args.iter().any(unsafe_argument) {
        return Err(
            json!({"_tag": "ExternalLauncherUnsupportedTargetError", "editor": launch.editor}),
        );
    }
    let mut command = Command::new(&path);
    command
        .args(&launch.args)
        // An editor built on Electron that inherited it would run as Node and exit.
        .env_remove("ELECTRON_RUN_AS_NODE")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Windows PowerShell started under PowerShell 7's module path cannot load
    // its own modules.
    if launch.command == powershell() {
        command.env_remove("PSModulePath");
    }
    #[cfg(windows)]
    if launch.detached {
        use std::os::windows::process::CommandExt as _;
        // `DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP`.
        command.creation_flags(0x0000_0008 | 0x0000_0200);
    }
    command.spawn().map(drop).map_err(|error| {
        json!({
            "_tag": "ExternalLauncherEditorSpawnError",
            "editor": launch.editor,
            "target": launch.target,
            "command": text(&path),
            "args": launch.args,
            "cause": {"name": "Error", "message": error.to_string()},
        })
    })
}

pub(crate) fn answer(payload: &Value) -> Result<Value, Value> {
    start(resolve(payload)?).map(|()| Value::Null)
}
