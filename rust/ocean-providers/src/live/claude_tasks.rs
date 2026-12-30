//! The task list Claude saves beside its sessions, which the task tools' plan
//! starts from (`readClaudeTaskList`).

use std::path::{Path, PathBuf};

use serde_json::Value;

use super::env;
use crate::claude_exact::plans::{Task, TaskList};

/// Where the list of one id lives, under the config folder the program uses.
pub fn directory(environment: &env::Environment, cwd: &Path, list_id: &str) -> PathBuf {
    let config = env::lookup(environment, "CLAUDE_CONFIG_DIR")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map_or_else(
            || Path::new(&env::home_directory(environment)).join(".claude"),
            |folder| cwd.join(folder),
        );
    let name: String = list_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    config.join("tasks").join(name)
}

/// The list id the instance's environment names, or the thread's own.
pub fn list_id(environment: &env::Environment, thread_id: &str) -> String {
    env::lookup(environment, "CLAUDE_CODE_TASK_LIST_ID")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(thread_id)
        .to_string()
}

pub fn read(directory: &Path) -> Option<TaskList> {
    let mut numbered: Vec<(u64, PathBuf)> = std::fs::read_dir(directory)
        .ok()?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let number = name.strip_suffix(".json")?;
            number
                .bytes()
                .all(|byte| byte.is_ascii_digit())
                .then(|| number.parse().ok())
                .flatten()
                .map(|number| (number, entry.path()))
        })
        .collect();
    numbered.sort();
    let tasks = numbered.into_iter().filter_map(|(_, path)| {
        let task: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
        let text = |key: &str| {
            task[key]
                .as_str()
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(String::from)
        };
        let status = match task["status"].as_str()? {
            "pending" => "pending",
            "in_progress" => "running",
            "completed" => "completed",
            _ => return None,
        };
        let internal = &task["metadata"]["_internal"];
        if !matches!(internal, Value::Null | Value::Bool(false)) {
            return None;
        }
        Some((
            text("id")?,
            Task {
                text: text("subject")?,
                status,
            },
        ))
    });
    Some(tasks.collect())
}

/// A session started before Ocean named its list keeps it under the session
/// id; a resumed thread takes it over once.
pub fn adopt(environment: &env::Environment, cwd: &Path, thread_id: &str, session_id: &str) {
    if env::lookup(environment, "CLAUDE_CODE_TASK_LIST_ID").is_some_and(|id| !id.trim().is_empty())
    {
        return;
    }
    let target = directory(environment, cwd, thread_id);
    let source = directory(environment, cwd, session_id);
    if target.exists() || !source.exists() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(source) else {
        return;
    };
    if std::fs::create_dir_all(&target).is_err() {
        return;
    }
    for entry in entries.filter_map(Result::ok) {
        if entry.path().is_file() {
            let _ = std::fs::copy(entry.path(), target.join(entry.file_name()));
        }
    }
}
