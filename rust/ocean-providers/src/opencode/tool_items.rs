//! Tool item projection matching `packages/provider-opencode/src/server/toolItems.ts`.

use serde_json::{Value, json};

const SEARCH_PREVIEW_MAX_CHARS: usize = 8_000;

pub fn open_code_tool_projection_kind(tool_name: &str) -> &'static str {
    if tool_name.starts_with("mcp__")
        || tool_name.starts_with("ocean-")
        || tool_name.starts_with("oceanu-")
    {
        return "dynamic_tool";
    }
    let normalized = tool_name.to_ascii_lowercase();
    if normalized == "todowrite" || normalized == "read" {
        return "dynamic_tool";
    }
    if normalized.contains("bash") || normalized.contains("shell") {
        return "command_execution";
    }
    if normalized.contains("edit") || normalized.contains("write") || normalized.contains("patch") {
        return "file_change";
    }
    if normalized.contains("web") || normalized == "codesearch" || normalized == "code_search" {
        return "web_search";
    }
    if normalized.contains("glob")
        || normalized.contains("grep")
        || normalized.contains("search")
        || normalized.contains("lsp")
    {
        return "file_search";
    }
    "dynamic_tool"
}

pub fn open_code_command_failed(tool_name: &str, completed_metadata: Option<&Value>) -> bool {
    if open_code_tool_projection_kind(tool_name) != "command_execution" {
        return false;
    }
    let exit_code = completed_metadata
        .and_then(|m| m.get("exit").or_else(|| m.get("exitCode")))
        .and_then(Value::as_i64);
    exit_code.is_some_and(|code| code != 0)
}

pub fn open_code_permission_request_kind(action: &str, tool_name: Option<&str>) -> &'static str {
    let normalized = action.to_ascii_lowercase();
    if normalized == "shell" || normalized == "bash" {
        return "command";
    }
    if normalized == "edit" || normalized == "write" || normalized == "patch" {
        return "file_change";
    }
    if normalized == "read" || normalized == "external_directory" {
        return "file_read";
    }
    match tool_name.map(open_code_tool_projection_kind) {
        Some("command_execution") => "command",
        Some("file_change") => "file_change",
        _ => "command",
    }
}

pub fn search_preview(output: &str) -> &str {
    if output.chars().count() <= SEARCH_PREVIEW_MAX_CHARS {
        return output;
    }
    match output.char_indices().nth(SEARCH_PREVIEW_MAX_CHARS) {
        Some((idx, _)) => &output[..idx],
        None => output,
    }
}

pub fn extract_file_changes(metadata: Option<&Value>) -> Vec<Value> {
    let Some(files) = metadata
        .and_then(|m| m.get("files"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    files
        .iter()
        .filter_map(|file| {
            let op = file
                .get("type")
                .or_else(|| file.get("status"))
                .and_then(Value::as_str)?
                .trim();
            let path = file
                .get("filePath")
                .or_else(|| file.get("file"))
                .and_then(Value::as_str)?
                .trim();
            if op.is_empty() || path.is_empty() {
                return None;
            }
            let move_path = file
                .get("movePath")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(mp) = move_path {
                Some(json!({ "operation": op, "path": mp, "oldPath": path }))
            } else {
                Some(json!({ "operation": op, "path": path }))
            }
        })
        .collect()
}

pub fn build_tool_turn_item(
    base: Value,
    tool_name: &str,
    input: &Value,
    output: Option<&str>,
    metadata: Option<&Value>,
) -> Value {
    let mut item = base;
    let kind = open_code_tool_projection_kind(tool_name);
    item["type"] = json!(kind);
    match kind {
        "command_execution" => {
            let cmd = input
                .get("command")
                .and_then(Value::as_str)
                .map(String::from)
                .unwrap_or_else(|| serde_json::to_string(input).unwrap_or_else(|_| "{}".into()));
            item["input"] = json!(cmd);
            if let Some(out) = output {
                item["output"] = json!(out);
            }
            if let Some(exit_code) = metadata
                .and_then(|m| m.get("exit").or_else(|| m.get("exitCode")))
                .and_then(Value::as_i64)
            {
                item["exitCode"] = json!(exit_code);
            }
        }
        "file_change" => {
            let file_name = input
                .get("filePath")
                .or_else(|| input.get("path"))
                .and_then(Value::as_str)
                .or_else(|| {
                    metadata
                        .and_then(|m| m.get("files"))
                        .and_then(Value::as_array)
                        .and_then(|a| a.first())
                        .and_then(|f| f.get("filePath").or_else(|| f.get("file")))
                        .and_then(Value::as_str)
                })
                .unwrap_or(tool_name);
            item["fileName"] = json!(file_name);
            if let Some(old_str) = input
                .get("oldString")
                .or_else(|| input.get("oldStr"))
                .and_then(Value::as_str)
            {
                item["oldStr"] = json!(old_str);
            }
            if let Some(new_str) = input
                .get("content")
                .or_else(|| input.get("newString"))
                .or_else(|| input.get("newStr"))
                .and_then(Value::as_str)
            {
                item["newStr"] = json!(new_str);
            }
            let changes = extract_file_changes(metadata);
            if !changes.is_empty() {
                item["changes"] = Value::Array(changes);
            }
        }
        "file_search" => {
            let query = input
                .get("pattern")
                .or_else(|| input.get("query"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty());
            let path = input
                .get("path")
                .or_else(|| input.get("filePath"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty());
            let pattern = query.or(path);
            let search_root = path.or(pattern).map(str::trim);
            let is_listing = tool_name.to_ascii_lowercase().contains("glob");
            if is_listing {
                if let Some(q) = query {
                    let title = match path {
                        Some(p) => format!("Searched files {q} in {p}"),
                        None => format!("Searched files {q}"),
                    };
                    item["title"] = json!(title);
                }
            } else if let Some(pat) = pattern {
                let title = match path {
                    Some(p) if pat != p => format!("Searched {pat} in {p}"),
                    _ => format!("Searched {pat}"),
                };
                item["title"] = json!(title);
            }
            if let Some(pat) = pattern {
                item["pattern"] = json!(pat);
            }
            if let (Some(out), Some(root)) = (output.filter(|s| !s.trim().is_empty()), search_root)
            {
                item["results"] = json!([{
                    "fileName": root,
                    "preview": search_preview(out),
                }]);
            }
        }
        "web_search" => {
            if let Some(query) = input
                .get("query")
                .or_else(|| input.get("url"))
                .and_then(Value::as_str)
            {
                item["query"] = json!(query);
            }
            if let Some(out) = output {
                item["output"] = json!(search_preview(out));
            }
        }
        _ => {
            item["toolName"] = json!(tool_name);
            item["input"] = input.clone();
            if tool_name.eq_ignore_ascii_case("read")
                && let Some(path) = input
                    .get("path")
                    .or_else(|| input.get("filePath"))
                    .and_then(Value::as_str)
                    .filter(|p| !p.trim().is_empty())
            {
                item["title"] = json!(format!("Read {path}"));
            }
            if let Some(out) = output {
                item["output"] = json!(out);
            }
        }
    }
    item
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_tools_and_detects_command_failure() {
        assert_eq!(open_code_tool_projection_kind("shell"), "command_execution");
        assert_eq!(open_code_tool_projection_kind("edit"), "file_change");
        assert_eq!(open_code_tool_projection_kind("grep"), "file_search");
        assert_eq!(
            open_code_tool_projection_kind("ocean-abc_foo"),
            "dynamic_tool"
        );
        assert!(open_code_command_failed(
            "shell",
            Some(&json!({ "exit": 1 }))
        ));
        assert!(!open_code_command_failed(
            "shell",
            Some(&json!({ "exit": 0 }))
        ));
    }
}
