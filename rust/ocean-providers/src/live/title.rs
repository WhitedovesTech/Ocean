//! Writing a thread's title with the provider's own command line, as Node's
//! `CodexTextGeneration` and `ClaudeTextGeneration` do.

use crate::antigravity::protocol::Defaults;
use std::{path::PathBuf, sync::Arc, time::Duration};

use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::{
    ClaudeCatalog, ProviderConfig, ProviderKind,
    child::{Started, start},
    claude_launch, env,
    process::resolve_program,
    tokenize,
};
use crate::{
    opencode::{attachments as opencode_attachments, server::SharedServer, text},
    title_prompt::{branch_prompt, generated_title, title_prompt},
};

const CODEX_TIMEOUT: Duration = Duration::from_secs(180);
const CLAUDE_TIMEOUT: Duration = Duration::from_secs(180);
/// A job that reads a checkout, such as a review guide.
const INVESTIGATION_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// No Bash: the text under review is untrusted, and no permission rule on `git`
/// holds against options that read outside the checkout, run configured programs
/// or write files. The change is written out for it to read instead.
const INVESTIGATION_TOOLS: &str = "Read,Grep,Glob";
const MCP_LIST_TIMEOUT: Duration = Duration::from_secs(10);
const VERSION_TIMEOUT: Duration = Duration::from_secs(10);
/// How long an installed version is believed before asking again.
const VERSION_KEPT: Duration = Duration::from_secs(300);
/// The reply's shape: `toJsonSchemaObject` of Node's output schema.
const SCHEMA: &str = r#"{"type":"object","properties":{"title":{"type":"string"},"needsRefinement":{"type":"boolean"}},"required":["title","needsRefinement"],"additionalProperties":false}"#;
const BRANCH_SCHEMA: &str = r#"{"type":"object","properties":{"branch":{"type":"string"}},"required":["branch"],"additionalProperties":false}"#;

/// Why a title could not be written; the text is shown to the person.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{0}")]
pub struct TitleError(pub String);

fn failed(detail: impl std::fmt::Display) -> TitleError {
    TitleError(detail.to_string())
}

struct Ran {
    stdout: String,
    stderr: String,
    code: Option<i32>,
}

impl Ran {
    fn ok(&self) -> bool {
        self.code == Some(0)
    }
}

/// Runs a program to its end with `input` on its standard input.
async fn run(
    program: &str,
    args: &[String],
    environment: &env::Environment,
    cwd: &std::path::Path,
    input: &str,
    limit: Duration,
    what: &str,
) -> Result<Ran, TitleError> {
    let spawned =
        |error: std::io::Error| failed(format!("Failed to spawn {what} CLI process: {error}"));
    let Started {
        child,
        input: mut stdin,
        output: mut out,
        errors: mut err,
    } = start(
        &resolve_program(program, environment),
        args,
        environment,
        Some(cwd),
    )
    .map_err(spawned)?;
    let finished = async {
        let write = async {
            // A program that stops reading still reports why it failed.
            let _ = stdin.write_all(input.as_bytes()).await;
            drop(stdin);
        };
        let (mut stdout, mut stderr) = (String::new(), String::new());
        let (_, read, errors) = tokio::join!(
            write,
            out.read_to_string(&mut stdout),
            err.read_to_string(&mut stderr)
        );
        read.map_err(failed)?;
        errors.map_err(failed)?;
        Ok(Ran {
            stdout,
            stderr,
            code: child.wait().await,
        })
    };
    tokio::time::timeout(limit, finished)
        .await
        .map_err(|_| failed(format!("{what} CLI request timed out.")))?
}

fn command_failed(what: &str, ran: &Ran, known: Option<String>) -> TitleError {
    let stderr = ran.stderr.trim();
    let detail = known.unwrap_or_else(|| {
        if stderr.is_empty() {
            ran.stdout.trim().to_string()
        } else {
            stderr.to_string()
        }
    });
    if detail.is_empty() {
        let code = ran
            .code
            .map_or_else(|| "?".to_string(), |code| code.to_string());
        failed(format!("{what} CLI command failed with code {code}."))
    } else {
        failed(format!("{what} CLI command failed: {detail}"))
    }
}

fn selected<'a>(selection: &'a Value, id: &str) -> Option<&'a Value> {
    selection["options"]
        .as_array()?
        .iter()
        .find(|option| option["id"] == id)
        .map(|option| &option["value"])
}

/// The launch arguments Codex takes on a subcommand: `filterLaunchArgs`.
fn codex_args(
    launch: &str,
    switches: &[&str],
    value_flags: &[&str],
    prefixes: &[&str],
    features: &[&str],
) -> Vec<String> {
    let args = tokenize(launch);
    let mut kept: Vec<String> = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let mut arg = args[index].clone();
        // `-cname=value` is read as `-c=name=value`.
        for short in ["-c", "-p"] {
            if let Some(rest) = arg.strip_prefix(short)
                && !rest.is_empty()
                && !rest.starts_with('=')
            {
                arg = format!("{short}={rest}");
            }
        }
        if switches.contains(&arg.as_str()) {
            kept.push(arg);
        } else if value_flags.contains(&arg.as_str()) {
            if let Some(value) = args.get(index + 1).filter(|value| !value.starts_with('-')) {
                kept.push(arg);
                kept.push(value.clone());
                index += 1;
            }
        } else if prefixes.iter().any(|prefix| arg.starts_with(prefix)) {
            kept.push(arg);
        }
        index += 1;
    }
    let off = |name: &str| features.contains(&name);
    (0..kept.len())
        .filter(|&at| {
            let arg = kept[at].as_str();
            if let Some(name) = arg.strip_prefix("--enable=") {
                return !off(name);
            }
            if arg == "--enable" {
                return !off(kept.get(at + 1).map_or("", String::as_str));
            }
            !(at > 0 && kept[at - 1] == "--enable" && off(arg))
        })
        .map(|at| kept[at].clone())
        .collect()
}

const NO_PLUGINS: [&str; 6] = [
    "--config",
    "features.connectors=false",
    "--config",
    "features.plugins=false",
    "--config",
    "features.apps=false",
];

fn codex_environment(config: &ProviderConfig) -> env::Environment {
    let merged = env::merge_instance(&config.host_environment, &config.instance_environment);
    let mut environment = env::with_vendor_cli_path(merged);
    environment
        .entry("CODEX_INTERNAL_ORIGINATOR_OVERRIDE".into())
        .or_insert_with(|| "Ocean".into());
    if !config.home_path.trim().is_empty() {
        let home = env::home_directory(&config.host_environment);
        environment.insert(
            "CODEX_HOME".into(),
            env::expand_home(config.home_path.trim(), &home),
        );
    }
    environment
}

/// Images attached to the message, as files Codex can open.
fn image_paths(config: &ProviderConfig, attachments: &Value) -> Vec<PathBuf> {
    attachments
        .as_array()
        .into_iter()
        .flatten()
        .filter(|attachment| attachment["type"] == "image")
        .filter_map(|attachment| super::attachments::path(config, attachment))
        .map(PathBuf::from)
        .filter(|path| path.is_absolute() && path.is_file())
        .collect()
}

/// `0.150.0` or later, as Node compares semantic versions.
fn tags_threads(version: &str) -> bool {
    let (release, prerelease) = version.split_once('-').unwrap_or((version, ""));
    let parts: Vec<Option<u64>> = release
        .strip_prefix('v')
        .unwrap_or(release)
        .split('.')
        .map(|part| part.parse().ok())
        .collect();
    let [Some(major), Some(minor), Some(patch)] = parts[..] else {
        return false;
    };
    (major, minor, patch) > (0, 150, 0)
        || ((major, minor, patch) == (0, 150, 0) && prerelease.is_empty())
}

/// Without `--thread-source`, `codex exec` lists these runs among the user's
/// own threads. Codex 0.150 added the flag, so the installed one is asked.
async fn takes_thread_source(
    program: &str,
    environment: &env::Environment,
    cwd: &std::path::Path,
) -> bool {
    type Asked = std::collections::HashMap<String, (std::time::Instant, bool)>;
    static ASKED: std::sync::LazyLock<std::sync::Mutex<Asked>> =
        std::sync::LazyLock::new(std::sync::Mutex::default);
    let key = format!(
        "{}\n{:?}",
        resolve_program(program, environment).display(),
        environment
    );
    let known = ASKED
        .lock()
        .ok()
        .and_then(|asked| asked.get(&key).copied())
        .filter(|(at, _)| at.elapsed() < VERSION_KEPT);
    if let Some((_, takes)) = known {
        return takes;
    }
    let args = ["--version".to_string()];
    // An unknown version is run without the flag, and asked again next time.
    let Ok(ran) = run(
        program,
        &args,
        environment,
        cwd,
        "",
        VERSION_TIMEOUT,
        "Codex",
    )
    .await
    else {
        return false;
    };
    let Some(version) = ran.stdout.split_whitespace().last().filter(|_| ran.ok()) else {
        return false;
    };
    let takes = tags_threads(version);
    if let Ok(mut asked) = ASKED.lock() {
        asked.insert(key, (std::time::Instant::now(), takes));
    }
    takes
}

async fn codex(
    config: &ProviderConfig,
    operation: Option<&str>,
    request: &Value,
    prompt: &str,
    reply_schema: &str,
    scratch: &std::path::Path,
) -> Result<Value, TitleError> {
    let cwd = PathBuf::from(request["cwd"].as_str().unwrap_or_default());
    let selection = &request["modelSelection"];
    let environment = codex_environment(config);
    let program = match config.binary_path.as_str() {
        "" => "codex",
        path => path,
    };
    let launch = env::lookup(&config.host_environment, "OCEAN_CODEX_LAUNCH_ARGS")
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(&config.launch_args);

    // The person's MCP servers are turned off for this one request.
    let values = ["--config", "-c", "--enable", "--disable", "--profile", "-p"];
    let mut list = codex_args(
        launch,
        &[],
        &values,
        &[
            "--config=",
            "-c=",
            "--enable=",
            "--disable=",
            "--profile=",
            "-p=",
        ],
        &["apps", "connectors", "plugins"],
    );
    list.extend(NO_PLUGINS.map(String::from));
    list.extend(["mcp", "list", "--json"].map(String::from));
    let listed = run(
        program,
        &list,
        &environment,
        &cwd,
        "",
        MCP_LIST_TIMEOUT,
        "Codex",
    )
    .await?;
    let servers: Vec<Value> = serde_json::from_str(listed.stdout.trim())
        .ok()
        .filter(|_| listed.ok())
        .ok_or_else(|| {
            failed("Codex could not list its MCP servers to turn them off for this request.")
        })?;
    let names: Vec<&str> = servers
        .iter()
        .filter(|server| server["enabled"] == true)
        .filter_map(|server| server["name"].as_str())
        .collect();
    let servers_off = (!names.is_empty()).then(|| {
        let entries: Vec<String> = names
            .iter()
            .map(|name| format!("{}={{enabled=false}}", json!(name)))
            .collect();
        format!("mcp_servers={{{}}}", entries.join(","))
    });

    let mut exec_values = values.to_vec();
    exec_values.push("--local-provider");
    let launch_args = codex_args(
        launch,
        &["--strict-config", "--oss"],
        &exec_values,
        &[
            "--config=",
            "-c=",
            "--enable=",
            "--disable=",
            "--local-provider=",
            "--profile=",
            "-p=",
        ],
        &["apps", "connectors", "plugins", "hooks", "codex_hooks"],
    );
    let schema = scratch.join("codex-schema");
    let output = scratch.join("codex-output");
    tokio::fs::write(&schema, reply_schema)
        .await
        .map_err(failed)?;
    tokio::fs::write(&output, "").await.map_err(failed)?;
    let effort = selected(selection, "reasoningEffort")
        .and_then(Value::as_str)
        .unwrap_or("low");
    let mut args = vec!["exec".to_string()];
    if let Some(off) = &servers_off {
        args.extend(["--config".to_string(), off.clone()]);
    }
    args.extend(launch_args.iter().cloned());
    args.extend(NO_PLUGINS.map(String::from));
    if let Some(off) = &servers_off
        && launch_args.iter().any(|arg| {
            arg.match_indices("mcp_servers")
                .any(|(at, name)| arg[at + name.len()..].trim_start().starts_with('='))
        })
    {
        args.extend(["--config".to_string(), off.clone()]);
    }
    for name in names.iter().filter(|name| !name.contains(['.', '='])) {
        args.extend([
            "--config".to_string(),
            format!("mcp_servers.{name}.enabled=false"),
        ]);
    }
    args.push("--ephemeral".to_string());
    if let Some(operation) = operation
        && takes_thread_source(program, &environment, &cwd).await
    {
        args.extend(["--thread-source".to_string(), operation.to_string()]);
    }
    args.extend(["--skip-git-repo-check", "-s", "read-only", "--model"].map(String::from));
    args.push(selection["model"].as_str().unwrap_or_default().to_string());
    args.extend([
        "--config".to_string(),
        format!("model_reasoning_effort=\"{effort}\""),
    ]);
    args.extend(
        [
            "--config",
            "features.codex_hooks=false",
            "--config",
            "features.hooks=false",
        ]
        .map(String::from),
    );
    // An investigation reads text it must not trust and can read the user's
    // files, so the ways out that their config could switch on are off.
    if request["investigate"].is_object() {
        args.extend(
            [
                "--config",
                "web_search=\"disabled\"",
                "--config",
                "notify=[]",
            ]
            .map(String::from),
        );
    }
    // Unknown versions keep a strict configuration free of newer keys.
    if !launch_args.iter().any(|arg| arg == "--strict-config") {
        args.extend(["--config", "daybreak=false"].map(String::from));
    }
    if let Some(tier) = selected(selection, "serviceTier")
        .and_then(Value::as_str)
        .filter(|tier| !tier.is_empty() && *tier != "default")
    {
        args.extend(["--config".to_string(), format!("service_tier=\"{tier}\"")]);
    }
    args.extend([
        "--output-schema".to_string(),
        schema.to_string_lossy().into_owned(),
    ]);
    args.extend([
        "--output-last-message".to_string(),
        output.to_string_lossy().into_owned(),
    ]);
    for image in image_paths(config, &request["attachments"]) {
        args.extend(["--image".to_string(), image.to_string_lossy().into_owned()]);
    }
    args.push("-".to_string());

    let ran = run(
        program,
        &args,
        &environment,
        &cwd,
        prompt,
        if request["investigate"].is_object() {
            INVESTIGATION_TIMEOUT
        } else {
            CODEX_TIMEOUT
        },
        "Codex",
    )
    .await?;
    if !ran.ok() {
        return Err(command_failed("Codex", &ran, None));
    }
    let written = tokio::fs::read_to_string(&output)
        .await
        .map_err(|_| failed("Failed to read Codex output file."))?;
    serde_json::from_str(written.trim())
        .map_err(|_| failed("Codex returned invalid structured output."))
}

/// What Claude's JSON output says went wrong.
fn claude_error(stdout: &str) -> Option<String> {
    let value: Value = serde_json::from_str(stdout).ok()?;
    let result = match value.as_array() {
        Some(messages) => messages
            .iter()
            .rfind(|message| message["type"] == "result")?,
        None => &value,
    };
    if result["is_error"] != true {
        return None;
    }
    result["result"]
        .as_str()
        .filter(|text| !text.trim().is_empty())
        .map(String::from)
        .or_else(|| {
            let errors: Vec<&str> = result["errors"]
                .as_array()?
                .iter()
                .filter_map(Value::as_str)
                .collect();
            (!errors.is_empty()).then(|| errors.join("\n"))
        })
}

async fn claude(
    config: &ProviderConfig,
    catalog: &Arc<ClaudeCatalog>,
    request: &Value,
    prompt: &str,
    reply_schema: &str,
    scratch: &std::path::Path,
) -> Result<Value, TitleError> {
    let investigate = request["investigate"].as_object();
    let cwd = if investigate.is_some() {
        PathBuf::from(request["cwd"].as_str().unwrap_or_default())
    } else {
        // Claude keeps a title request away from the project.
        let cwd = PathBuf::from(request["titleDirectory"].as_str().unwrap_or_default());
        tokio::fs::create_dir_all(&cwd)
            .await
            .map_err(|_| failed("Failed to create title directory"))?;
        cwd
    };
    let environment = claude_launch::instance_environment(config);
    let catalog = catalog.with_custom_models(&config.settings["customModels"]);
    let mut selection = request["modelSelection"].clone();
    selection["model"] = json!(catalog.slug(selection["model"].as_str().unwrap_or_default()));
    let compiled = catalog.compile(&selection);
    let mut settings = match investigate {
        Some(investigate) => investigation_settings(
            config,
            &environment,
            &cwd,
            investigate["projectCwd"].as_str().unwrap_or_default(),
        )?,
        None => Map::new(),
    };
    settings.insert("disableAllHooks".to_string(), json!(true));
    for (name, value) in &compiled.settings {
        settings.insert(name.clone(), value.clone());
    }
    let mut args: Vec<String> = [
        "-p",
        "--output-format",
        "json",
        "--json-schema",
        reply_schema,
        "--model",
        &compiled.api_model_id,
    ]
    .map(String::from)
    .to_vec();
    if let Some(effort) = &compiled.effort {
        args.extend(["--effort".to_string(), effort.clone()]);
    }
    let settings = Value::Object(settings).to_string();
    let settings = if investigate.is_some() {
        // The person's settings can hold credentials, which a process list shows.
        let file = scratch.join("claude-settings.json");
        let mut options = tokio::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        // Windows takes the temporary folder's own access rules.
        #[cfg(unix)]
        options.mode(0o600);
        let mut written = options
            .open(&file)
            .await
            .map_err(|_| failed("Failed to write Claude CLI settings"))?;
        tokio::io::AsyncWriteExt::write_all(&mut written, settings.as_bytes())
            .await
            .map_err(|_| failed("Failed to write Claude CLI settings"))?;
        tokio::io::AsyncWriteExt::flush(&mut written)
            .await
            .map_err(|_| failed("Failed to write Claude CLI settings"))?;
        file.to_string_lossy().into_owned()
    } else {
        settings
    };
    args.extend(["--settings".to_string(), settings]);
    if let Some(investigate) = investigate {
        // No allow rule: in `dontAsk` mode a read in the working folder or an
        // added one still runs, and one anywhere else would ask, so it is
        // refused.
        let readable = investigate["readableDirectory"]
            .as_str()
            .unwrap_or_default();
        args.extend(
            [
                "--tools",
                INVESTIGATION_TOOLS,
                "--add-dir",
                readable,
                "--setting-sources",
                "",
            ]
            .map(String::from),
        );
    } else {
        args.extend(["--tools", ""].map(String::from));
    }
    args.push("--disable-slash-commands".to_string());
    let persistence = args.len();
    args.push("--no-session-persistence".to_string());
    args.extend(["--strict-mcp-config", "--permission-mode", "dontAsk"].map(String::from));
    let program = match config.binary_path.as_str() {
        "" => "claude",
        path => path,
    };
    let limit = if investigate.is_some() {
        INVESTIGATION_TIMEOUT
    } else {
        CLAUDE_TIMEOUT
    };
    let mut ran = run(program, &args, &environment, &cwd, prompt, limit, "Claude").await?;
    if !ran.ok() && ran.stderr.contains("--no-session-persistence") {
        args.remove(persistence);
        ran = run(program, &args, &environment, &cwd, prompt, limit, "Claude").await?;
    }
    if !ran.ok() {
        let known = claude_error(ran.stdout.trim());
        return Err(command_failed("Claude", &ran, known));
    }
    let output: Value = serde_json::from_str(ran.stdout.trim())
        .map_err(|_| failed("Claude CLI returned unexpected output format."))?;
    let envelope = match output.as_array() {
        Some(messages) => messages.iter().rfind(|message| message["type"] == "result"),
        None => Some(&output),
    };
    envelope
        .map(|envelope| envelope["structured_output"].clone())
        .filter(Value::is_object)
        .ok_or_else(|| failed("Claude returned invalid structured output."))
}

/// Settings for an investigation, which loads none by itself: the person's file
/// and the launch argument's as Claude Code would merge them, keeping of
/// `permissions` only what denies. Anything allowing would widen its tools.
fn investigation_settings(
    config: &ProviderConfig,
    environment: &env::Environment,
    cwd: &std::path::Path,
    project: &str,
) -> Result<Map<String, Value>, TitleError> {
    let home = env::home_directory(environment);
    let directory = env::lookup(environment, "CLAUDE_CONFIG_DIR")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map_or_else(
            || std::path::Path::new(&home).join(".claude"),
            |value| cwd.join(value),
        );
    let user = std::fs::read_to_string(directory.join("settings.json"))
        .ok()
        .and_then(|contents| serde_json::from_str::<Value>(&contents).ok())
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    let launch = claude_launch::launch_args(&config.launch_args)
        .and_then(|args| args.settings_file(project, &home))
        .map_err(failed)?;
    let mut deny: Vec<Value> = Vec::new();
    for source in [Some(&user), launch.as_ref()].into_iter().flatten() {
        let listed = source
            .get("permissions")
            .and_then(|permissions| permissions["deny"].as_array());
        for rule in listed.into_iter().flatten() {
            if !deny.contains(rule) {
                deny.push(rule.clone());
            }
        }
    }
    let mut merged = user;
    if let Some(launch) = launch {
        deep_merge(&mut merged, launch);
    }
    merged.remove("permissions");
    if !deny.is_empty() {
        merged.insert("permissions".to_string(), json!({ "deny": deny }));
    }
    Ok(merged)
}

fn deep_merge(into: &mut Map<String, Value>, from: Map<String, Value>) {
    for (key, value) in from {
        match (into.get_mut(&key), value) {
            (Some(Value::Object(old)), Value::Object(new)) => deep_merge(old, new),
            (_, value) => {
                into.insert(key, value);
            }
        }
    }
}

/// One reply in the shape of `schema`, from the model `request` names.
pub(super) async fn structured(
    writer: Writer<'_>,
    operation: Option<&str>,
    catalog: &Arc<ClaudeCatalog>,
    scratch: &std::path::Path,
    request: &Value,
    prompt: &str,
    schema: &str,
) -> Result<Value, TitleError> {
    let Writer {
        config,
        defaults,
        opencode,
    } = writer;
    match config.kind {
        ProviderKind::Codex => codex(config, operation, request, prompt, schema, scratch).await,
        ProviderKind::Claude => claude(config, catalog, request, prompt, schema, scratch).await,
        ProviderKind::Antigravity => {
            crate::antigravity::text::reply(config, defaults, request, prompt)
                .await
                .map_err(failed)
        }
        ProviderKind::OpenCode => {
            let server = opencode.ok_or_else(|| failed("OpenCode text generation failed."))?;
            let images = opencode_attachments::images(Some(config), &request["attachments"]);
            let reply = text::generate(server, request, task(request, operation), prompt, &images)
                .await
                .map_err(failed)?;
            text::structured(&reply, schema)
                .ok_or_else(|| failed("OpenCode returned invalid structured output."))
        }
    }
}

/// The instance that writes: its settings, Antigravity's defaults and, for
/// OpenCode, its server.
#[derive(Clone, Copy)]
pub(super) struct Writer<'a> {
    pub config: &'a ProviderConfig,
    pub defaults: &'a Defaults,
    pub opencode: Option<&'a Arc<SharedServer>>,
}

/// Node's name for the job, which OpenCode's temporary session carries.
fn task(request: &Value, operation: Option<&str>) -> &'static str {
    match operation.or(request["threadSource"].as_str()) {
        Some("thread_title") => "generateThreadTitle",
        Some("branch_name") => "generateBranchName",
        Some("commit_message") => "generateCommitMessage",
        Some("review_guide") => "generateReviewGuide",
        Some("transcription_post_processing") => "generateTranscriptionPostProcessing",
        _ => "generatePrContent",
    }
}

/// `generateThreadTitle`. `request` holds Node's input: `cwd`, `message`,
/// `projectTitle`, `previousTitle`, `forkSource`, `attachments`,
/// `instructions`, `modelSelection`, and for Claude `titleDirectory`.
pub(super) async fn generate(
    writer: Writer<'_>,
    catalog: &Arc<ClaudeCatalog>,
    scratch: &std::path::Path,
    request: &Value,
) -> Result<String, TitleError> {
    let prompt = title_prompt(request);
    let operation = Some("thread_title");
    let reply = structured(
        writer, operation, catalog, scratch, request, &prompt, SCHEMA,
    )
    .await?;
    let title = reply["title"]
        .as_str()
        .ok_or_else(|| failed("The model returned invalid structured output."))?;
    generated_title(title).map_err(failed)
}

/// `generateBranchName`'s raw answer. `request` holds `cwd`, `message`,
/// `attachments`, `mode`, `instructions`, `modelSelection`, and for Claude
/// `titleDirectory`.
pub(super) async fn generate_branch(
    writer: Writer<'_>,
    catalog: &Arc<ClaudeCatalog>,
    scratch: &std::path::Path,
    request: &Value,
) -> Result<String, TitleError> {
    let prompt = branch_prompt(request);
    let reply = structured(
        writer,
        Some("branch_name"),
        catalog,
        scratch,
        request,
        &prompt,
        BRANCH_SCHEMA,
    )
    .await?;
    reply["branch"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| failed("The model returned invalid structured output."))
}
