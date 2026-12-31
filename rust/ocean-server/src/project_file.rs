//! A repository's `ocean.json`, checked whole as Node's schema does: a file
//! with one bad field says nothing.

use ocean_git::worktrees::ProjectFile;
use serde_json::{Map, Value};

use crate::settings::strip_jsonc_comments_and_trailing_commas;

const PATH_MAX_LENGTH: usize = 512;
const COMMAND_MAX_LENGTH: usize = 4_096;
const MAX_SCRIPTS: usize = 50;

fn text(value: &Value, max: usize) -> Option<&str> {
    let value = value.as_str()?.trim();
    (!value.is_empty() && value.encode_utf16().count() <= max).then_some(value)
}

/// An absent field is fine; a present one must pass.
fn optional(fields: &Map<String, Value>, name: &str, test: impl Fn(&Value) -> bool) -> bool {
    fields.get(name).is_none_or(test)
}

fn is_script(value: &Value) -> bool {
    let Some(script) = value.as_object() else {
        return false;
    };
    let named = |name: &str| {
        script
            .get(name)
            .is_some_and(|value| text(value, usize::MAX).is_some())
    };
    let flag = |name: &str| optional(script, name, Value::is_boolean);
    named("name")
        && named("command")
        && optional(script, "icon", |icon| {
            matches!(
                icon.as_str(),
                Some("play" | "test" | "lint" | "configure" | "build" | "debug")
            )
        })
        && flag("runOnWorktreeCreate")
        && flag("runOnSettle")
        && flag("stopOnSettle")
        && flag("async")
        && flag("autoOpenPreview")
        && optional(script, "previewUrl", |url| text(url, usize::MAX).is_some())
}

/// A project's `worktreeLayout` commands from `ocean.json`, trimmed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeLayout {
    pub create: String,
    pub remove: Option<String>,
}

/// The repositories a project file leaves out of its project.
pub fn ignored_repositories(contents: &str) -> Vec<String> {
    decode(contents)
        .and_then(|file| file["ignoreRepositories"].as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|entry| entry.as_str().map(str::to_string))
        .collect()
}

/// The `worktreeLayout` commands declared in `ocean.json`, when valid.
pub fn worktree_layout(contents: &str) -> Option<WorktreeLayout> {
    let value = decode(contents)?;
    let layout = value.get("worktreeLayout")?.as_object()?;
    let create = text(layout.get("create")?, COMMAND_MAX_LENGTH)?.to_string();
    let remove = layout
        .get("remove")
        .and_then(|value| text(value, COMMAND_MAX_LENGTH))
        .map(str::to_string);
    Some(WorktreeLayout { create, remove })
}

/// `parseOceanProjectFile`, for the fields a new worktree needs.
pub fn parse(contents: &str) -> Option<ProjectFile> {
    let value = decode(contents)?;
    let chosen = |name: &str| {
        value
            .get(name)
            .and_then(Value::as_str)
            .map(|value| value.trim().to_string())
    };
    Some(ProjectFile {
        sparse_patterns_path: chosen("worktreeSparsePatternsPath"),
        submodules: chosen("worktreeSubmodules"),
    })
}

/// The whole file, when every field passes.
fn decode(contents: &str) -> Option<Value> {
    let contents = contents.strip_prefix('\u{feff}').unwrap_or(contents);
    let value: Value =
        serde_json::from_str(&strip_jsonc_comments_and_trailing_commas(contents)).ok()?;
    let file = value.as_object()?;
    let layout = |value: &Value| {
        value.as_object().is_some_and(|layout| {
            layout
                .get("create")
                .is_some_and(|create| text(create, COMMAND_MAX_LENGTH).is_some())
                && optional(layout, "remove", |remove| {
                    text(remove, COMMAND_MAX_LENGTH).is_some()
                })
        })
    };
    let valid = optional(file, "$schema", Value::is_string)
        && optional(file, "iconPath", |path| {
            text(path, PATH_MAX_LENGTH).is_some()
        })
        && optional(file, "defaultThreadEnvMode", |mode| {
            matches!(mode.as_str(), Some("local" | "worktree"))
        })
        && optional(file, "worktreeSubmodules", |mode| {
            matches!(mode.as_str(), Some("recursive" | "top-level" | "none"))
        })
        && optional(file, "ignoreRepositories", |list| {
            list.as_array()
                .is_some_and(|list| list.iter().all(Value::is_string))
        })
        && optional(file, "worktreeLayout", layout)
        && optional(file, "worktreeSparsePatternsPath", |path| {
            text(path, PATH_MAX_LENGTH).is_some()
        })
        && optional(file, "scripts", |scripts| {
            scripts.as_array().is_some_and(|scripts| {
                scripts.len() <= MAX_SCRIPTS && scripts.iter().all(is_script)
            })
        });
    valid.then_some(value)
}
