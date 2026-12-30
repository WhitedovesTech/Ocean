//! How the Claude program is started: the options Node's `ClaudeAdapter.ts`
//! hands the Claude Agent SDK (0.3.326), and the arguments, environment and
//! `initialize` request that SDK makes of them.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use super::claude_settings::Snapshot;
use super::lenient_json;
use super::{LiveError, ProviderConfig, env, instructions, text};
use crate::claude_catalog::CompiledModel;
use crate::claude_skills::{added_directories, plugin_directories};

/// The Ocean tools a read-only sandbox may call without asking.
const READ_ONLY_OCEAN_TOOLS: [&str; 19] = [
    "mcp__ocean__orchestrator_capabilities",
    "mcp__ocean__list_scheduled_tasks",
    "mcp__ocean__ocean_background_wait",
    "mcp__ocean__ocean_thread_list",
    "mcp__ocean__ocean_thread_wait",
    "mcp__ocean__ocean_worktree_status",
    "mcp__ocean__ocean_worktree_list",
    "mcp__ocean__ocean_project_list",
    "mcp__ocean__ocean_project_read",
    "mcp__ocean__ocean_thread_search",
    "mcp__ocean__ocean_preview_list",
    "mcp__ocean__ocean_environment_read",
    "mcp__ocean__ocean_environment_links",
    "mcp__ocean__ocean_mcp_servers_read",
    "mcp__ocean__ocean_theme_read",
    "mcp__ocean__html_preview",
    "mcp__ocean__html_render",
    "mcp__ocean__send_to_user",
    "mcp__ocean__ocean_submit_output",
];

/// `request_secret` can wait an hour.
const TOOL_TIMEOUT_MS: u64 = 65 * 60 * 1000;

/// The SDK version the protocol here was taken from.
const SDK_VERSION: &str = "0.3.326";

/// A session that launched Ocean exports these; a `claude` given them would act
/// as part of that session.
const HOST_SESSION_VARIABLES: [&str; 13] = [
    "CLAUDECODE",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_HOST_SESSION_ID",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_CODE_DESKTOP_APP_VERSION",
    "CLAUDE_EFFORT",
    "CLAUDE_PID",
    "CLAUDE_AGENT_SDK_VERSION",
    "ELECTRON_RUN_AS_NODE",
];

/// `claudeRuntimeQueryPolicyForRuntimePolicy`.
#[derive(Debug, Clone, PartialEq)]
pub struct QueryPolicy {
    pub permission_mode: &'static str,
    /// The read-only tool list; `None` is Claude Code's preset.
    pub tools: Option<Vec<String>>,
    pub allowed_tools: Vec<String>,
    pub allow_dangerously_skip_permissions: bool,
    /// Whether a forwarded permission request needs the person.
    pub ask: bool,
}

pub fn query_policy(policy: &Value) -> QueryPolicy {
    let mode = text(policy, &["runtimeMode"]);
    let plan = text(policy, &["interactionMode"]) == "plan";
    let approval = policy.get("approvalPolicy");
    let sandbox = text(policy, &["sandboxPolicy", "type"]);
    let by_mode = || match mode {
        "approval-required" => "default",
        "auto-accept-edits" => "acceptEdits",
        "auto" => "auto",
        _ => "bypassPermissions",
    };
    let permission_mode = if plan {
        "plan"
    } else if approval.is_some_and(|approval| approval == "never") {
        match sandbox {
            "readOnly" => "dontAsk",
            "dangerFullAccess" | "externalSandbox" => "bypassPermissions",
            _ => match mode {
                "approval-required" => "dontAsk",
                "auto-accept-edits" => "acceptEdits",
                _ => "bypassPermissions",
            },
        }
    } else if approval.is_some() {
        "default"
    } else {
        match sandbox {
            "readOnly" => "dontAsk",
            "dangerFullAccess" if mode == "approval-required" => "default",
            "dangerFullAccess" => "bypassPermissions",
            _ => by_mode(),
        }
    };
    let read_only: Option<Vec<String>> =
        (sandbox == "readOnly").then(|| ["Read", "Glob", "Grep"].map(String::from).to_vec());
    let global_reads = text(policy, &["sandboxPolicy", "access", "type"]) == "fullAccess";
    let installs_callback = permission_mode == "plan"
        || permission_mode == "auto"
        || match approval {
            None => mode == "approval-required" || mode == "auto-accept-edits",
            Some(approval) => approval != "never",
        };
    QueryPolicy {
        permission_mode,
        allowed_tools: read_only
            .clone()
            .filter(|_| global_reads)
            .unwrap_or_default(),
        tools: read_only,
        allow_dangerously_skip_permissions: permission_mode == "bypassPermissions",
        ask: installs_callback || permission_mode == "bypassPermissions",
    }
}

/// The launch-argument flags of the instance's settings.
#[derive(Debug, Default)]
pub struct LaunchArgs {
    add_dirs: Vec<String>,
    plugin_dirs: Vec<String>,
    /// `--settings`: a JSON object, or the file that holds one.
    settings: Option<String>,
    /// `--append-system-prompt-file`; empty when no path followed it.
    prompt_file: Option<String>,
    permission_mode: Option<String>,
    skip_permissions: bool,
    append_system_prompt: Option<String>,
    /// Flags passed through as they are.
    extra: Vec<(String, Option<String>)>,
}

/// Node's `parseCliArgs` over the `launchArgs` setting.
pub fn launch_args(raw: &str) -> Result<LaunchArgs, LiveError> {
    let tokens = super::tokenize(raw);
    let mut out = LaunchArgs {
        add_dirs: added_directories(raw),
        plugin_dirs: plugin_directories(raw),
        ..LaunchArgs::default()
    };
    let mut index = 0;
    while index < tokens.len() {
        let Some(flag) = tokens[index].strip_prefix("--") else {
            index += 1;
            continue;
        };
        let (name, value) = match flag.split_once('=') {
            Some((name, value)) => (name.to_string(), Some(value.to_string())),
            None => match tokens.get(index + 1) {
                // Claude takes the next word as the prompt even with dashes.
                Some(next) if !next.starts_with("--") || flag == "append-system-prompt" => {
                    index += 1;
                    (flag.to_string(), Some(next.clone()))
                }
                _ => (flag.to_string(), None),
            },
        };
        index += 1;
        match name.as_str() {
            // Read above; a flag without its path still reaches Claude.
            "add-dir" => {}
            "plugin-dir" if value.is_some() => {}
            "settings" => out.settings = Some(value.unwrap_or_default()),
            "append-system-prompt-file" => out.prompt_file = Some(value.unwrap_or_default()),
            "append-system-prompt" if value.is_none() => {
                return Err(LiveError::Invalid(missing(
                    "--append-system-prompt",
                    "text",
                )));
            }
            "permission-mode" => out.permission_mode = value,
            "dangerously-skip-permissions" => {
                out.skip_permissions = value.is_none_or(|value| value == "true");
            }
            "append-system-prompt" => out.append_system_prompt = value,
            _ => out.extra.push((name, value)),
        }
    }
    Ok(out)
}

fn missing(flag: &str, wanted: &str) -> String {
    format!(
        "The {flag} launch argument has no {wanted}. Add it after the flag in the Claude launch arguments, then send the message again."
    )
}

/// What the launch arguments bring from disk, read afresh for each process.
#[derive(Debug, Default)]
pub struct LaunchFiles {
    settings: Option<Map<String, Value>>,
    prompt: Option<String>,
}

impl LaunchArgs {
    /// The `--settings` argument's object alone, read from disk if it names a file.
    pub(super) fn settings_file(
        &self,
        cwd: &str,
        home: &str,
    ) -> Result<Option<Map<String, Value>>, LiveError> {
        let settings_only = Self {
            settings: self.settings.clone(),
            ..Self::default()
        };
        Ok(settings_only.files(cwd, home)?.settings)
    }

    /// Node's `readClaudeLaunchArgSettings` and the appended prompt file.
    pub fn files(&self, cwd: &str, home: &str) -> Result<LaunchFiles, LiveError> {
        let at = |path: &str| Path::new(cwd).join(env::expand_home(path, home));
        let settings = match self.settings.as_deref().map(str::trim) {
            None => None,
            Some(value) => {
                let failed = |file: Option<&Path>| {
                    let file =
                        file.map_or_else(String::new, |file| format!(" at {}", file.display()));
                    LiveError::Invalid(format!(
                        "Claude could not read the --settings launch argument{file} as a JSON object. Fix it in the Claude launch arguments, then send the message again."
                    ))
                };
                if value.is_empty() {
                    return Err(failed(None));
                }
                let (contents, file) = if value.starts_with('{') {
                    (value.to_string(), None)
                } else {
                    let file = at(value);
                    let contents =
                        std::fs::read_to_string(&file).map_err(|_| failed(Some(&file)))?;
                    (contents, Some(file))
                };
                match lenient_json(&contents) {
                    Some(Value::Object(settings)) => Some(settings),
                    _ => return Err(failed(file.as_deref())),
                }
            }
        };
        let prompt = match self.prompt_file.as_deref() {
            None => None,
            Some("") => {
                return Err(LiveError::Invalid(missing(
                    "--append-system-prompt-file",
                    "file path",
                )));
            }
            Some(path) => {
                let file = at(path);
                let mut text = std::fs::read_to_string(&file).map_err(|_| {
                    LiveError::Invalid(format!(
                        "Claude could not read the --append-system-prompt-file launch argument at {}. Fix the path in the Claude launch arguments, then send the message again.",
                        file.display()
                    ))
                })?;
                if text.ends_with('\n') {
                    text.pop();
                    if text.ends_with('\r') {
                        text.pop();
                    }
                }
                Some(text)
            }
        };
        Ok(LaunchFiles { settings, prompt })
    }
}

impl LaunchFiles {
    pub fn settings(&self) -> Option<&Map<String, Value>> {
        self.settings.as_ref()
    }
}

/// What one Claude process is started for.
pub struct Query<'a> {
    pub config: &'a ProviderConfig,
    /// The `startTurn` input.
    pub input: &'a Value,
    pub model: &'a CompiledModel,
    pub policy: &'a QueryPolicy,
    pub native_thread_id: &'a str,
    pub resume: bool,
    /// The session this one branches from, on its first process.
    pub fork_from: Option<&'a str>,
    /// Ask for a next-prompt suggestion after each turn.
    pub prompt_suggestions: bool,
    pub resume_session_at: Option<&'a str>,
    pub launch: &'a LaunchArgs,
    pub files: &'a LaunchFiles,
    /// The thread's Ocean MCP session, if it has one.
    pub session: Option<&'a Value>,
}

pub struct Launch {
    pub args: Vec<String>,
    pub initialize: Value,
    /// The options Node logs as its `query.open` frame.
    pub open_frame: Value,
    pub permission_mode: String,
}

impl Query<'_> {
    fn permission_mode(&self) -> &str {
        match &self.launch.permission_mode {
            Some(mode) => mode,
            None if self.launch.skip_permissions => "bypassPermissions",
            None => self.policy.permission_mode,
        }
    }

    fn thinking_summaries(&self) -> bool {
        let display = self
            .launch
            .extra
            .iter()
            .find(|(name, _)| name == "thinking-display")
            .and_then(|(_, value)| value.as_deref());
        self.model.settings.get("alwaysThinkingEnabled") != Some(&Value::Bool(false))
            && display != Some("omitted")
    }

    fn settings(&self) -> Option<Value> {
        // The launch argument's settings, the thread's skill switches and
        // skipped servers over them, then the model's own.
        let mut settings = self.files.settings.clone().unwrap_or_default();
        for (key, value) in self.session.map(tool_switches).unwrap_or_default() {
            match (settings.get_mut(&key), value) {
                (Some(Value::Object(held)), Value::Object(added)) => held.extend(added),
                (Some(Value::Array(held)), Value::Array(added)) => held.extend(added),
                (_, value) => {
                    settings.insert(key, value);
                }
            }
        }
        settings.extend(self.model.settings.clone());
        let mut environment = settings
            .get("env")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        // Claude Code expands a bare alias to its own model, so a custom
        // model with an alias's name pins the alias to itself.
        if let Some(alias) = &self.model.pinned_alias {
            environment.insert(
                format!("ANTHROPIC_DEFAULT_{}_MODEL", alias.to_uppercase()),
                json!(alias),
            );
        }
        if let Some(window) = self.auto_compact_setting() {
            settings.insert(
                "autoCompactWindow".into(),
                json!(window.parse::<i64>().ok()),
            );
            // Claude Code ranks the variable above the setting.
            environment.insert("CLAUDE_CODE_AUTO_COMPACT_WINDOW".into(), json!(window));
        }
        if self.tool_search_override() {
            environment.insert("ENABLE_TOOL_SEARCH".into(), json!("true"));
        }
        if !environment.is_empty() {
            settings.insert("env".into(), Value::Object(environment));
        }
        if self.thinking_summaries() {
            settings.insert("showThinkingSummaries".into(), json!(true));
        }
        (!settings.is_empty()).then_some(Value::Object(settings))
    }

    /// Claude Code would leave tools loaded under `auto`; Ocean always defers.
    fn tool_search_override(&self) -> bool {
        let environment = instance_environment(self.config);
        Snapshot::read(&environment, self.input["runtimePolicy"]["cwd"].as_str())
            .under_launch(self.files.settings())
            .env("ENABLE_TOOL_SEARCH")
            .is_some_and(|value| match value.strip_prefix("auto:") {
                Some(percent) => percent
                    .trim()
                    .parse::<i64>()
                    .map_or(true, |percent| percent > 0 && percent < 100),
                None => value == "auto",
            })
    }

    fn auto_compact_setting(&self) -> Option<&str> {
        self.config.settings["autoCompactWindow"]
            .as_str()
            .filter(|window| !window.is_empty())
    }

    fn capability(&self, name: &str) -> bool {
        self.session.is_some_and(|session| {
            session["capabilities"]
                .as_array()
                .is_some_and(|list| list.iter().any(|capability| capability == name))
        })
    }

    /// What a native subagent is told, which does not see the system prompt.
    pub fn subagent_context(&self) -> Option<String> {
        let parts: Vec<&str> = [
            ("preview", instructions::CLAUDE_BROWSER_TOOLS),
            ("device", instructions::CLAUDE_DEVICE_TOOLS),
        ]
        .into_iter()
        .filter(|(capability, _)| self.capability(capability))
        .map(|(_, text)| text.trim_matches('\n'))
        .collect();
        (!parts.is_empty()).then(|| parts.join("\n\n"))
    }

    fn allowed_tools(&self) -> Vec<String> {
        let mut tools = self.policy.allowed_tools.clone();
        if self.session.is_some() {
            let ours = if self.policy.tools.is_some() {
                READ_ONLY_OCEAN_TOOLS.to_vec()
            } else {
                vec!["mcp__ocean__*"]
            };
            for tool in ours {
                if !tools.iter().any(|known| known == tool) {
                    tools.push(tool.to_string());
                }
            }
        }
        tools
    }

    /// The servers `mcp_set_servers` registers once Claude has started.
    pub fn mcp_servers(&self) -> Option<Value> {
        let session = self.session?;
        let mut servers = Map::new();
        for server in session["tools"]["servers"].as_array().into_iter().flatten() {
            servers.insert(
                text(server, &["name"]).to_string(),
                user_server(&server["transport"]),
            );
        }
        servers.insert(
            "ocean".into(),
            json!({
                "type": "http",
                "url": session["endpoint"],
                "headers": { "Authorization": session["authorizationHeader"] },
                "timeout": TOOL_TIMEOUT_MS,
            }),
        );
        Some(Value::Object(servers))
    }

    fn title(&self) -> Option<&str> {
        self.input["appThread"]["title"].as_str()
    }

    fn append_system_prompt(&self) -> String {
        let policy = &self.input["runtimePolicy"];
        let workspace = super::codex_params::workspace_instructions(policy);
        let mut prompt = format!(
            "{}\n\n{}",
            instructions::CLAUDE_RUNTIME_INFO,
            instructions::PULL_REQUEST_LINKING
        );
        let feedback = match self.session.map(|_| text(self.input, &["agentFeedback"])) {
            Some("on-request") => Some(instructions::FEEDBACK_ON_REQUEST),
            Some("auto") => Some(instructions::FEEDBACK_AUTO),
            _ => None,
        };
        if let Some(line) = feedback {
            prompt.push('\n');
            prompt.push_str(line);
        }
        if !workspace.is_empty() {
            prompt.push_str("\n\n");
            prompt.push_str(&workspace);
        }
        prompt.push_str(instructions::CLAUDE_BACKGROUND_MOVE);
        if self.session.is_some() {
            for section in instructions::ORCHESTRATION_SECTIONS {
                prompt.push_str("\n\n");
                prompt.push_str(section);
            }
            prompt.push_str(instructions::CLAUDE_OCEAN_EXTRAS);
        }
        if self.capability("preview") {
            prompt.push_str(instructions::CLAUDE_BROWSER_TOOLS);
        }
        if self.capability("device") {
            prompt.push_str(instructions::CLAUDE_DEVICE_TOOLS);
        }
        // The file's text goes before the text given inline.
        for text in [
            self.files.prompt.as_deref(),
            self.launch.append_system_prompt.as_deref(),
        ]
        .into_iter()
        .flatten()
        .filter(|text| !text.is_empty())
        {
            prompt.push_str("\n\n");
            prompt.push_str(text);
        }
        prompt
    }

    fn additional_directories(&self) -> Vec<String> {
        let policy = &self.input["runtimePolicy"];
        let mut directories = Vec::new();
        directories.extend(policy["cwd"].as_str().map(String::from));
        for root in policy["workspace"]["extraRoots"]
            .as_array()
            .into_iter()
            .flatten()
        {
            directories.extend(root.as_str().map(String::from));
        }
        directories.push(self.config.attachments_dir.to_string_lossy().into_owned());
        directories.extend(self.launch.add_dirs.iter().cloned());
        directories
    }

    /// `ProcessTransport.initialize`: the arguments in the SDK's order.
    fn arguments(&self) -> Vec<String> {
        let mut args: Vec<String> = [
            "--output-format",
            "stream-json",
            "--verbose",
            "--input-format",
            "stream-json",
        ]
        .map(String::from)
        .to_vec();
        if self.thinking_summaries() {
            args.push("--thinking=adaptive".into());
            args.push("--thinking-display=summarized".into());
        }
        if let Some(effort) = &self.model.effort {
            args.push(format!("--effort={effort}"));
        }
        args.push(format!("--model={}", self.model.api_model_id));
        args.push("--permission-prompt-tool=stdio".into());
        if self.resume {
            let resumed = self.fork_from.unwrap_or(self.native_thread_id);
            args.push(format!("--resume={resumed}"));
        }
        let allowed = self.allowed_tools();
        if !allowed.is_empty() {
            args.push(format!("--allowedTools={}", allowed.join(",")));
        }
        match &self.policy.tools {
            Some(tools) => args.push(format!("--tools={}", tools.join(","))),
            None => args.push("--tools=default".into()),
        }
        args.push(format!("--permission-mode={}", self.permission_mode()));
        if self.policy.allow_dangerously_skip_permissions {
            args.push("--allow-dangerously-skip-permissions".into());
        }
        args.push("--include-partial-messages".into());
        for directory in self.additional_directories() {
            args.push(format!("--add-dir={directory}"));
        }
        for directory in &self.launch.plugin_dirs {
            args.push(format!("--plugin-dir={directory}"));
        }
        if self.fork_from.is_some() {
            args.push("--fork-session".into());
        }
        if let Some(at) = self.resume_session_at {
            args.push(format!("--resume-session-at={at}"));
        }
        if !self.resume || self.fork_from.is_some() {
            args.push(format!("--session-id={}", self.native_thread_id));
        }
        let mut extra = self.launch.extra.clone();
        if self.thinking_summaries() && !extra.iter().any(|(name, _)| name == "thinking-display") {
            extra.push(("thinking-display".into(), Some("summarized".into())));
        }
        if let Some(settings) = self.settings() {
            extra.push(("settings".into(), Some(settings.to_string())));
        }
        for (name, value) in extra {
            match value {
                None => args.push(format!("--{name}")),
                Some(value) if value.len() > 1 && value.starts_with('-') => {
                    args.push(format!("--{name}={value}"));
                }
                Some(value) => args.extend([format!("--{name}"), value]),
            }
        }
        args
    }

    pub fn launch(&self) -> Launch {
        let mut initialize = Map::new();
        initialize.insert("subtype".into(), json!("initialize"));
        // Callback ids are numbered in the order the SDK registers the hooks.
        let hooks = if self.subagent_context().is_some() {
            json!({
                "SubagentStart": [{ "hookCallbackIds": ["hook_0"] }],
                "Stop": [{ "hookCallbackIds": ["hook_1"] }],
            })
        } else {
            json!({ "Stop": [{ "hookCallbackIds": ["hook_0"] }] })
        };
        initialize.insert("hooks".into(), hooks);
        initialize.insert(
            "appendSystemPrompt".into(),
            json!(self.append_system_prompt()),
        );
        if let Some(title) = self.title() {
            initialize.insert("title".into(), json!(title));
        }
        initialize.insert("promptSuggestions".into(), json!(self.prompt_suggestions));
        initialize.insert("supportedDialogKinds".into(), json!(["resume_return"]));

        let mut options = Map::new();
        options.insert("model".into(), json!(self.model.api_model_id));
        options.insert("permissionMode".into(), json!(self.permission_mode()));
        let identity = if self.resume { "resume" } else { "sessionId" };
        options.insert(
            identity.into(),
            json!(self.fork_from.unwrap_or(self.native_thread_id)),
        );
        if self.fork_from.is_some() {
            options.insert("forkSession".into(), json!(true));
            options.insert("sessionId".into(), json!(self.native_thread_id));
        }
        if let Some(at) = self.resume_session_at {
            options.insert("resumeSessionAt".into(), json!(at));
        }
        Launch {
            args: self.arguments(),
            initialize: Value::Object(initialize),
            open_frame: json!({ "type": "query.open", "options": options }),
            permission_mode: self.permission_mode().to_string(),
        }
    }
}

/// `claudeToolSwitchSettings`: an "off" here outranks every settings file.
fn tool_switches(session: &Value) -> Map<String, Value> {
    let tools = &session["tools"];
    let names = |key: &str| {
        tools[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
    };
    let mut settings = Map::new();
    let skills: Map<String, Value> = names("disabledSkills")
        .map(|name| (name.to_string(), json!("off")))
        .collect();
    if !skills.is_empty() {
        settings.insert("skillOverrides".into(), Value::Object(skills));
    }
    let servers: Vec<Value> = names("disabledAgentMcpServers")
        .map(|name| json!({ "serverName": name }))
        .collect();
    if !servers.is_empty() {
        settings.insert("deniedMcpServers".into(), Value::Array(servers));
    }
    settings
}

/// One of the user's servers in the SDK's shape.
fn user_server(transport: &Value) -> Value {
    let record = |list: &Value| -> Map<String, Value> {
        list.as_array()
            .into_iter()
            .flatten()
            .filter(|variable| {
                variable["valueRedacted"] != true || !text(variable, &["value"]).is_empty()
            })
            .map(|variable| {
                (
                    text(variable, &["name"]).to_string(),
                    variable["value"].clone(),
                )
            })
            .collect()
    };
    if transport["type"] == "stdio" {
        return json!({
            "type": "stdio",
            "command": transport["command"],
            "args": transport["args"],
            "env": record(&transport["env"]),
        });
    }
    let mut server = json!({
        "type": "http",
        "url": transport["url"],
        "headers": record(&transport["headers"]),
    });
    let oauth = &transport["oauth"];
    if oauth.is_object() {
        let mut client = json!({ "clientId": oauth["clientId"] });
        let secret = text(oauth, &["clientSecret", "value"]);
        if !secret.is_empty() {
            client["clientSecret"] = json!(secret);
        }
        server["oauth"] = client;
    }
    server
}

/// The `env` block of the user's Claude settings file.
pub(super) fn settings_env(environment: &env::Environment) -> Map<String, Value> {
    let directory = env::lookup(environment, "CLAUDE_CONFIG_DIR")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(&env::home_directory(environment)).join(".claude"));
    std::fs::read_to_string(directory.join("settings.json"))
        .ok()
        .and_then(|contents| serde_json::from_str::<Value>(&contents).ok())
        .and_then(|settings| settings["env"].as_object().cloned())
        .unwrap_or_default()
}

/// Returns an identity covering both the resolved path and the file itself so
/// Windows in-place replacements are detected even when the path stays the same.
pub fn program_identity(path: &Path) -> Option<String> {
    let real = std::fs::canonicalize(path).ok()?;
    let meta = std::fs::metadata(&real).ok()?;
    let modified_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis());
    #[cfg(unix)]
    let file_id = {
        use std::os::unix::fs::MetadataExt;
        meta.ino()
    };
    #[cfg(not(unix))]
    let file_id = 0u64;
    Some(format!(
        "{}\0{file_id}\0{}\0{modified_ms}",
        real.display(),
        meta.len()
    ))
}

/// Reports whether an update replaced the program a live CLI process started from.
pub fn program_was_replaced(started_from: Option<&str>, current: Option<&str>) -> bool {
    match (started_from, current) {
        (Some(before), Some(now)) => before != now,
        _ => false,
    }
}

/// The instance's environment (`mergeClaudeProcessEnvironment` and
/// `makeClaudeEnvironment`), before anything a turn adds.
pub fn instance_environment(config: &ProviderConfig) -> env::Environment {
    let mut base = config.host_environment.clone();
    base.insert("CLAUDE_CODE_ENTRYPOINT".into(), "ocean".into());
    // Undocumented. Without it Claude Code does not declare MCP Apps support to MCP servers.
    base.insert("CLAUDE_CODE_MCP_APPS_HOST".into(), "1".into());
    for name in HOST_SESSION_VARIABLES {
        base.remove(name);
    }
    let merged = env::merge_instance(&base, &config.instance_environment);
    let mut environment = env::with_vendor_cli_path(merged);
    if let Some(entrypoint) = settings_env(&environment)
        .get("CLAUDE_CODE_ENTRYPOINT")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        environment.insert("CLAUDE_CODE_ENTRYPOINT".into(), entrypoint.to_string());
    }
    if !config.home_path.trim().is_empty() {
        let home = env::home_directory(&config.host_environment);
        environment.insert(
            "CLAUDE_CONFIG_DIR".into(),
            env::expand_home(config.home_path.trim(), &home),
        );
    }
    environment
}

/// The environment one process starts with.
pub fn process_environment(
    config: &ProviderConfig,
    input: &Value,
    resuming: bool,
    ends_on_failed_request: bool,
) -> env::Environment {
    let mut environment = instance_environment(config);
    let workspace = input["runtimePolicy"]["environment"].as_object();
    for (name, value) in workspace.into_iter().flatten() {
        if let Some(value) = value.as_str() {
            environment.insert(name.clone(), value.to_string());
        }
    }
    if resuming && !environment.contains_key("MCP_CONNECTION_NONBLOCKING") {
        environment.insert("MCP_CONNECTION_NONBLOCKING".into(), "0".into());
    }
    let thread = text(input, &["threadId"]).to_string();
    let task_list = environment
        .get("CLAUDE_CODE_TASK_LIST_ID")
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| thread.clone());
    if input["resume"] == true && !ends_on_failed_request {
        environment.insert("CLAUDE_CODE_RESUME_INTERRUPTED_TURN".into(), "1".into());
        environment.insert("CLAUDE_CODE_RESUME_REASON".into(), "user_resume".into());
    }
    environment.insert("OCEAN_THREAD_ID".into(), thread);
    environment.insert("CLAUDE_CODE_TASK_LIST_ID".into(), task_list);
    // What the SDK adds before it spawns.
    environment
        .entry("CLAUDE_AGENT_SDK_VERSION".into())
        .or_insert_with(|| SDK_VERSION.into());
    if env::lookup(&environment, "CLAUDE_CODE_SDK_READS_SESSION_STATE").is_none() {
        environment.insert("CLAUDE_CODE_SDK_READS_SESSION_STATE".into(), "1".into());
    }
    environment.remove("NODE_OPTIONS");
    environment.remove("DEBUG");
    environment
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launches_claude_as_mcp_apps_host() {
        let config = ProviderConfig {
            kind: super::super::ProviderKind::Claude,
            instance_id: "claude-test".into(),
            binary_path: String::new(),
            home_path: String::new(),
            launch_args: String::new(),
            host_environment: env::Environment::new(),
            instance_environment: Vec::new(),
            attachments_dir: PathBuf::new(),
            server_cwd: PathBuf::new(),
            client_version: String::new(),
            model_aliases: std::collections::HashMap::new(),
            settings: Value::Null,
        };
        let env = instance_environment(&config);
        assert_eq!(
            env.get("CLAUDE_CODE_MCP_APPS_HOST").map(String::as_str),
            Some("1")
        );
    }

    #[test]
    fn detects_same_path_program_replacement() {
        let dir = std::env::temp_dir().join(format!("ocean-claude-exe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        let exe = dir.join("claude.exe");
        let _ = std::fs::write(&exe, b"1.0.0");
        let before = program_identity(&exe);
        assert!(before.is_some());
        assert!(!program_was_replaced(
            before.as_deref(),
            program_identity(&exe).as_deref()
        ));

        let next = dir.join("claude.exe.new");
        let old = dir.join("claude.exe.old");
        let _ = std::fs::write(&next, b"1.0.1 update");
        let _ = std::fs::rename(&exe, &old);
        let _ = std::fs::rename(&next, &exe);
        assert!(program_was_replaced(
            before.as_deref(),
            program_identity(&exe).as_deref()
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
