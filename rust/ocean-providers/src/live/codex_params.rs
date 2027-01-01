//! The parameters Node's `CodexAdapter.ts` sends, field for field.

use base64::Engine as _;
use serde_json::{Map, Value, json};

use super::{LiveError, ProviderConfig, attachments, codex_audio, text};

/// Request parameters for `initialize`.
pub fn initialize(version: &str) -> Value {
    json!({
        "capabilities": {
            "experimentalApi": true,
            "optOutNotificationMethods": ["turn/diff/updated"],
            "extensions": {
                "io.modelcontextprotocol/ui": { "mimeTypes": ["text/html;profile=mcp-app"] },
            },
        },
        "clientInfo": { "name": "Ocean", "title": "Ocean", "version": version },
    })
}

fn option<'a>(selection: &'a Value, id: &str) -> Option<&'a Value> {
    selection["options"]
        .as_array()?
        .iter()
        .find(|option| option["id"] == id)
        .map(|option| &option["value"])
}

fn string_option<'a>(selection: &'a Value, id: &str) -> Option<&'a str> {
    option(selection, id)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

pub fn service_tier(selection: &Value) -> Option<String> {
    string_option(selection, "serviceTier")
        .map(String::from)
        .or_else(|| {
            (option(selection, "fastMode") == Some(&Value::Bool(true))).then(|| "fast".to_string())
        })
}

/// The effort the turn names, so Codex never falls back to its config file.
pub fn reasoning_effort(selection: &Value) -> Option<String> {
    if let Some(effort) = string_option(selection, "reasoningEffort") {
        return Some(effort.to_string());
    }
    let model = text(selection, &["model"]);
    let family = model
        .strip_prefix("openai.")
        .filter(|rest| rest.starts_with("gpt-"))
        .unwrap_or(model);
    (family == "gpt-6-astra").then(|| "medium".to_string())
}

struct Permissions {
    approval_policy: Option<Value>,
    reviewer: &'static str,
    sandbox_policy: Option<Value>,
}

/// Node decodes the policy with the wire schema, which drops other fields.
fn keep_known_fields(sandbox: &mut Value) {
    let known: &[&str] = match sandbox["type"].as_str() {
        Some("dangerFullAccess") => &["type"],
        Some("readOnly" | "externalSandbox") => &["type", "networkAccess"],
        Some("workspaceWrite") => &[
            "type",
            "excludeSlashTmp",
            "excludeTmpdirEnvVar",
            "networkAccess",
            "writableRoots",
        ],
        _ => return,
    };
    if let Some(object) = sandbox.as_object_mut() {
        object.retain(|key, _| known.contains(&key.as_str()));
    }
}

/// `codexRuntimeModeTurnDefaults` with the policy's own overrides.
fn permissions(policy: &Value) -> Result<Permissions, LiveError> {
    let mode = text(policy, &["runtimeMode"]);
    let (approval, reviewer, sandbox) = match mode {
        "approval-required" => (json!("untrusted"), "user", json!({ "type": "readOnly" })),
        "auto-accept-edits" => (
            json!("on-request"),
            "user",
            json!({ "type": "workspaceWrite" }),
        ),
        "auto" => (
            json!("on-request"),
            "auto_review",
            json!({ "type": "workspaceWrite" }),
        ),
        "full-access" => (
            json!({ "granular": {
                "mcp_elicitations": true,
                "request_permissions": false,
                "rules": false,
                "sandbox_approval": false,
                "skill_approval": false,
            }}),
            "user",
            json!({ "type": "dangerFullAccess" }),
        ),
        other => {
            return Err(LiveError::Invalid(format!(
                "unknown runtime mode {other:?}"
            )));
        }
    };
    let approval_policy = Some(policy.get("approvalPolicy").cloned().unwrap_or(approval));
    let mut sandbox_policy = policy.get("sandboxPolicy").cloned().unwrap_or(sandbox);
    let extra: Vec<Value> = policy["workspace"]["extraRoots"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if sandbox_policy["type"] == "workspaceWrite" && !extra.is_empty() {
        let mut roots = sandbox_policy["writableRoots"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        for root in extra {
            if !roots.contains(&root) {
                roots.push(root);
            }
        }
        sandbox_policy["writableRoots"] = Value::Array(roots);
    }
    keep_known_fields(&mut sandbox_policy);
    Ok(Permissions {
        approval_policy,
        reviewer,
        sandbox_policy: Some(sandbox_policy).filter(|policy| !policy.is_null()),
    })
}

/// `buildWorkspaceInstructions`: the folder list of a multi-folder thread.
pub fn workspace_instructions(policy: &Value) -> String {
    let folders = policy["workspace"]["folders"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if folders.is_empty() {
        return String::new();
    }
    let line_breaking = |c: char| c.is_control() || c == '\u{2028}' || c == '\u{2029}';
    let folder_path = |value: &str| {
        value
            .replace(line_breaking, "?")
            .replace('<', "‹")
            .replace('>', "›")
    };
    let label = |name: &str| {
        let cleaned = name
            .replace(line_breaking, " ")
            .replace(['<', '>', '`'], " ");
        let words = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
        let characters: Vec<char> = words.chars().collect();
        match characters.len() {
            0 => "folder".to_string(),
            length if length > 64 => {
                format!("{}…", characters[..63].iter().collect::<String>())
            }
            _ => words,
        }
    };
    let mut head = vec![
        "<workspace_folders>".to_string(),
        "This project spans several folders. Each Git repository has its own history and branches: run Git commands inside the repository you change, and commit each one separately.".to_string(),
    ];
    if let Some(cwd) = policy["cwd"].as_str() {
        head.push(format!("- Your working directory: {}", folder_path(cwd)));
    }
    let tail = "</workspace_folders>";
    let entries: Vec<String> = folders
        .iter()
        .map(|folder| {
            let kind = if folder["isGitRepository"] == true {
                "Git repository"
            } else {
                "folder"
            };
            format!(
                "- {} ({kind}): {}",
                label(text(folder, &["name"])),
                folder_path(text(folder, &["path"]))
            )
        })
        .collect();
    // Room is kept for the line that counts folders left out.
    let mut budget = 3_600_i64 - (head.join("\n").len() + 1 + tail.len()) as i64 - 32;
    let total = entries.len();
    let mut shown = 0;
    for entry in entries {
        budget -= entry.len() as i64 + 1;
        if budget < 0 {
            break;
        }
        head.push(entry);
        shown += 1;
    }
    if total > shown {
        head.push(format!("- Not listed: {} more", total - shown));
    }
    head.push(tail.to_string());
    head.join("\n")
}

/// The permissions `thread/resume` takes when a run continues after a restart.
pub fn load_permissions(policy: &Value) -> Result<Map<String, Value>, LiveError> {
    let permissions = permissions(policy)?;
    let mut params = Map::new();
    params.insert("approvalsReviewer".into(), json!(permissions.reviewer));
    if let Some(approval) = permissions.approval_policy.filter(|value| !value.is_null()) {
        params.insert("approvalPolicy".into(), approval);
    }
    if let Some(sandbox) = permissions.sandbox_policy {
        let mode = if sandbox["type"] == "dangerFullAccess" {
            "danger-full-access"
        } else {
            "read-only"
        };
        params.insert("sandbox".into(), json!(mode));
    }
    Ok(params)
}

/// Who a turn came from, for `turn/start`. `None` leaves the field out.
fn turn_trigger(input: &Value) -> Option<&'static str> {
    if input["resume"] == true || input.get("restartContinuationOfRunId").is_some() {
        return None;
    }
    let message = &input["message"];
    let created_by = text(message, &["createdBy"]);
    let source = text(message, &["creationSource"]);
    if message.get("scheduledTaskId").is_some() {
        return Some("automation");
    }
    if created_by == "agent" && (message.get("senderThreadId").is_some() || source == "mcp") {
        return Some("agent");
    }
    if created_by == "agent" && source == "server" {
        return Some("automation");
    }
    (created_by == "user" && (source == "web" || source == "mobile")).then_some("user")
}

/// `buildCodexTurnStartParams` for one `startTurn` input.
pub fn turn_start(
    native_thread_id: &str,
    codex_input: &[Value],
    input: &Value,
    configured_summary: Option<&str>,
    listed_effort: Option<String>,
    listed_program: Option<String>,
) -> Result<Value, LiveError> {
    let policy = &input["runtimePolicy"];
    let selection = &input["modelSelection"];
    let permissions = permissions(policy)?;
    let effort = string_option(selection, "reasoningEffort")
        .map(str::to_string)
        .or(listed_effort)
        .or_else(|| reasoning_effort(selection));
    let model = selection["model"].clone();
    let mut settings = Map::new();
    settings.insert("model".into(), model.clone());
    let mut params = Map::new();
    params.insert("threadId".into(), json!(native_thread_id));
    params.insert("input".into(), Value::Array(codex_input.to_vec()));
    params.insert("cwd".into(), policy["cwd"].clone());
    params.insert("model".into(), model);
    params.insert(
        "summary".into(),
        json!(configured_summary.unwrap_or("auto")),
    );
    params.insert("approvalsReviewer".into(), json!(permissions.reviewer));
    if let Some(approval) = permissions.approval_policy {
        params.insert("approvalPolicy".into(), approval);
    }
    if let Some(sandbox) = permissions.sandbox_policy {
        params.insert("sandboxPolicy".into(), sandbox);
    }
    // Only a model that lists Cyber Access is sent a program, and Codex keeps
    // no choice for the thread, so every turn carries it.
    if let Some(listed) = listed_program
        && let Some(program) = [
            string_option(selection, "cyberAccessProgram"),
            Some(&*listed),
        ]
        .into_iter()
        .flatten()
        .find(|program| ["standard", "daybreakBlue", "daybreakRed"].contains(program))
    {
        params.insert("cyberAccessProgram".into(), json!(program));
    }
    if let Some(effort) = &effort {
        params.insert("effort".into(), json!(effort));
        settings.insert("reasoning_effort".into(), json!(effort));
    }
    if let Some(tier) = service_tier(selection) {
        params.insert("serviceTier".into(), json!(tier));
    }
    params.insert(
        "collaborationMode".into(),
        json!({ "mode": policy["interactionMode"], "settings": settings }),
    );
    if !codex_input.is_empty()
        && let Some(trigger) = turn_trigger(input)
    {
        params.insert("turnTrigger".into(), json!(trigger));
    }
    Ok(Value::Object(params))
}

/// Codex compacts beside the turn. A later start compacts less often and still
/// finishes beside the turn.
pub fn background_compaction(late: bool) -> Map<String, Value> {
    let feature = if late {
        json!({ "enabled": true, "model_async_compact_threshold_percent": 85 })
    } else {
        json!(true)
    };
    Map::from_iter([
        ("features.async_compaction".to_string(), feature),
        (
            "suppress_unstable_features_warning".to_string(),
            json!(true),
        ),
    ])
}

/// The `config` every thread is started and resumed with.
pub fn thread_config(
    app_thread_id: Option<&str>,
    policy: Option<&Value>,
    effort: Option<&str>,
) -> Value {
    let mut config = Map::new();
    config.insert("tools.update_plan.enabled".into(), json!(true));
    config.insert("mcp_optional_startup_grace_ms".into(), json!(10_000));
    config.insert(
        "features.concurrent_reasoning_summaries".into(),
        json!(true),
    );
    if let Some(effort) = effort {
        config.insert("model_reasoning_effort".into(), json!(effort));
    }
    if let Some(thread) = app_thread_id {
        config.insert(
            "shell_environment_policy.set.OCEAN_THREAD_ID".into(),
            json!(thread),
        );
        let environment = policy.and_then(|policy| policy["environment"].as_object());
        for (name, value) in environment.into_iter().flatten() {
            config.insert(
                format!("shell_environment_policy.set.{name}"),
                value.clone(),
            );
        }
    }
    Value::Object(config)
}

const SKILL_TRAILING_PUNCTUATION: &str = "*~.,;:!?…)]}\"'’”»";

fn is_currency(c: char) -> bool {
    matches!(c,
        '$' | '\u{a2}'..='\u{a5}' | '\u{58f}' | '\u{60b}' | '\u{7fe}' | '\u{7ff}'
        | '\u{9f2}' | '\u{9f3}' | '\u{9fb}' | '\u{af1}' | '\u{bf9}' | '\u{e3f}'
        | '\u{17db}' | '\u{20a0}'..='\u{20c0}' | '\u{a838}' | '\u{fdfc}' | '\u{fe69}'
        | '\u{ff04}' | '\u{ffe0}' | '\u{ffe1}' | '\u{ffe5}' | '\u{ffe6}')
}

/// Full-width and right-to-left punctuation that ends a word without a space.
fn is_script_punctuation(c: char) -> bool {
    matches!(c,
        '\u{3001}'..='\u{3003}' | '\u{3008}'..='\u{3011}' | '\u{3014}'..='\u{301f}'
        | '\u{ff01}'..='\u{ff0f}' | '\u{ff1a}'..='\u{ff20}' | '\u{ff3b}'..='\u{ff40}'
        | '\u{ff5b}'..='\u{ff65}' | '\u{60c}' | '\u{61b}' | '\u{61f}' | '\u{6d4}')
}

fn name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

fn ends_mention(rest: &[char]) -> bool {
    let boundary =
        |c: Option<&char>| c.is_none_or(|c| c.is_whitespace() || is_script_punctuation(*c));
    if boundary(rest.first()) {
        return true;
    }
    let punctuation = rest
        .iter()
        .take_while(|c| SKILL_TRAILING_PUNCTUATION.contains(**c))
        .count();
    punctuation > 0 && boundary(rest.get(punctuation))
}

/// Whether the text after the sigil reads as money, such as `$20k` or `$50-100`.
fn is_amount(rest: &[char]) -> bool {
    let amount = |start: usize| -> Option<usize> {
        if !rest.get(start)?.is_ascii_digit() {
            return None;
        }
        let mut end = start + 1;
        while rest
            .get(end)
            .is_some_and(|c| c.is_ascii_digit() || *c == '_')
        {
            end += 1;
        }
        match rest.get(end) {
            Some('k' | 'K') => end += 1,
            Some('m' | 'M' | 'b' | 'B' | 't' | 'T') => {
                end += 1;
                if rest.get(end) == Some(&'n') {
                    end += 1;
                }
            }
            Some('e' | 'E') if rest.get(end + 1).is_some_and(char::is_ascii_digit) => {
                end += 2;
                while rest.get(end).is_some_and(char::is_ascii_digit) {
                    end += 1;
                }
            }
            _ => {}
        }
        Some(end)
    };
    let ends = |at: usize| match rest.get(at) {
        Some(c) if name_char(*c) => false,
        Some(':') => !rest.get(at + 1).is_some_and(|c| name_char(*c)),
        _ => true,
    };
    let Some(first) = amount(0) else {
        return false;
    };
    if ends(first) {
        return true;
    }
    rest.get(first) == Some(&'-') && amount(first + 1).is_some_and(ends)
}

/// The composer lets a skill be typed with any currency sign; Codex only reads `$name`.
pub fn skill_mention_text(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = chars.clone();
    let mut index = 0;
    while index < chars.len() {
        if !is_currency(chars[index]) {
            index += 1;
            continue;
        }
        let mut before = index;
        while before > 0 && matches!(chars[before - 1], '*' | '~') {
            before -= 1;
        }
        let starts = before == 0
            || chars[before - 1].is_whitespace()
            || is_script_punctuation(chars[before - 1]);
        let rest = &chars[index + 1..];
        let has_letter = rest
            .iter()
            .take_while(|c| name_char(**c) || **c == ':')
            .any(char::is_ascii_alphabetic);
        if !starts
            || !rest.first().is_some_and(char::is_ascii_alphanumeric)
            || !has_letter
            || is_amount(rest)
        {
            index += 1;
            continue;
        }
        let mut end = rest.iter().take_while(|c| name_char(**c)).count();
        while rest.get(end) == Some(&':') && rest.get(end + 1).is_some_and(|c| name_char(*c)) {
            end += 1;
            end += rest[end..].iter().take_while(|c| name_char(**c)).count();
        }
        if ends_mention(&rest[end..]) {
            out[index] = '$';
        }
        index += 1;
    }
    out.into_iter().collect()
}

/// Skill names referenced by `$name` (or currency-prefixed mention syntax).
pub fn mentioned_skill_names(input: &str) -> Vec<String> {
    let chars: Vec<char> = input.chars().collect();
    let mut names = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        if !is_currency(chars[index]) {
            index += 1;
            continue;
        }
        let mut before = index;
        while before > 0 && matches!(chars[before - 1], '*' | '~') {
            before -= 1;
        }
        let starts = before == 0
            || chars[before - 1].is_whitespace()
            || is_script_punctuation(chars[before - 1]);
        let rest = &chars[index + 1..];
        let has_letter = rest
            .iter()
            .take_while(|c| name_char(**c) || **c == ':')
            .any(char::is_ascii_alphabetic);
        if !starts
            || !rest.first().is_some_and(char::is_ascii_alphanumeric)
            || !has_letter
            || is_amount(rest)
        {
            index += 1;
            continue;
        }
        let mut end = rest.iter().take_while(|c| name_char(**c)).count();
        while rest.get(end) == Some(&':') && rest.get(end + 1).is_some_and(|c| name_char(*c)) {
            end += 1;
            end += rest[end..].iter().take_while(|c| name_char(**c)).count();
        }
        if ends_mention(&rest[end..]) {
            names.push(rest[..end].iter().collect());
        }
        index += 1;
    }
    names
}

pub fn enabled_skill_names(skills_response: &Value) -> std::collections::HashSet<String> {
    skills_response["data"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|entry| entry["skills"].as_array().into_iter().flatten())
        .filter(|skill| skill["enabled"] == true)
        .filter_map(|skill| skill["name"].as_str().map(String::from))
        .collect()
}

pub fn mentions_codex_skill(input: &str, skill_names: &std::collections::HashSet<String>) -> bool {
    mentioned_skill_names(input)
        .iter()
        .any(|name| skill_names.contains(name))
}

/// The `input` items of a turn: the text with the attachment paths, then images.
pub async fn input_items(
    config: &ProviderConfig,
    message: &Value,
    model: &str,
) -> Result<Vec<Value>, LiveError> {
    let attachments = message["attachments"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let typed = skill_mention_text(text(message, &["text"]));
    let body = attachments::text_with_paths(config, &typed, &attachments);
    let mut items = Vec::new();
    if !body.is_empty() {
        items.push(json!({ "type": "text", "text": body }));
    }
    // Other models get the file's path alone, in the text.
    let hears = config.settings["reportedModels"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|known| known["slug"] == model && known["supportsAudioInput"] == true);
    let (mut encoded, mut decoded, mut oversized) = (0u64, 0u64, false);
    for attachment in &attachments {
        let mime = text(attachment, &["mimeType"]).to_lowercase();
        if text(attachment, &["type"]) == "image"
            && attachments::SENT_IMAGES.contains(&mime.as_str())
        {
            let id = text(attachment, &["id"]);
            let path = attachments::path(config, attachment)
                .ok_or_else(|| LiveError::Invalid(format!("Invalid attachment id '{id}'")))?;
            let bytes = tokio::fs::read(&path)
                .await
                .map_err(|_| LiveError::Invalid(format!("Failed to read attachment '{id}'.")))?;
            let detected = attachments::sniffed_image(&bytes).unwrap_or(&mime);
            let data = base64::engine::general_purpose::STANDARD.encode(&bytes);
            items.push(json!({ "type": "image", "url": format!("data:{detected};base64,{data}") }));
            continue;
        }
        if !hears || text(attachment, &["type"]) != "file" {
            continue;
        }
        let name = text(attachment, &["name"]).to_lowercase();
        let Some(extension) = codex_audio::EXTENSIONS
            .iter()
            .find(|extension| name.ends_with(*extension))
        else {
            continue;
        };
        let over = oversized
            || encoded > codex_audio::ENCODED_BUDGET
            || decoded > codex_audio::DECODED_BUDGET;
        let Some(path) = attachments::path(config, attachment).filter(|_| !over) else {
            continue;
        };
        // A file that cannot be read, or is not what its name says, stays a path.
        let Ok(bytes) = tokio::fs::read(&path).await else {
            continue;
        };
        if !codex_audio::is_audio(&bytes, extension) {
            continue;
        }
        let size = bytes.len() as u64;
        oversized |= size > codex_audio::FILE_BUDGET;
        decoded += if size > codex_audio::ENCODED_BUDGET.saturating_sub(encoded) {
            size
        } else {
            codex_audio::decoded_bytes(&bytes, extension)
        };
        encoded += size;
        items.push(json!({ "type": "localAudio", "path": path }));
    }
    // Sound goes only when every clip, and all of them together, fit.
    if oversized || encoded > codex_audio::ENCODED_BUDGET || decoded > codex_audio::DECODED_BUDGET {
        items.retain(|item| item["type"] != "localAudio");
    }
    Ok(items)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_only_skill_mentions() {
        for (input, expected) in [
            ("€review this", "$review this"),
            ("**£review**, please", "**$review**, please"),
            ("it costs €20k", "it costs €20k"),
            ("range €50-100k", "range €50-100k"),
            ("a€review", "a€review"),
            ("€ns:skill.", "$ns:skill."),
            ("€review/x", "€review/x"),
            ("€123", "€123"),
        ] {
            assert_eq!(skill_mention_text(input), expected, "{input}");
        }
    }

    #[test]
    fn detects_enabled_skill_mentions_in_steers() {
        let enabled = enabled_skill_names(&json!({
            "data": [{
                "cwd": "/repo",
                "skills": [
                    { "name": "zebra-probe", "enabled": true },
                    { "name": "disabled-skill", "enabled": false }
                ]
            }]
        }));
        assert!(mentions_codex_skill("then run $zebra-probe", &enabled));
        assert!(!mentions_codex_skill("then check $HOME/cache", &enabled));
        assert!(!mentions_codex_skill("then run $disabled-skill", &enabled));
    }
}
