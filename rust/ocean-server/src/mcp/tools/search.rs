//! `tool_search` for clients that list only some tools, ranking as Node's
//! `McpToolExposure` does.

use serde_json::Value;

use super::{Call, implemented};
use crate::mcp::{catalog, listing};

pub(super) const TOOL_SEARCH: &str = listing::TOOL_SEARCH;
pub(super) const TOOL_CALL: &str = listing::TOOL_CALL;

const MAX_RESULTS: usize = 10;
/// Antigravity cuts inline results around 10 KB, so schemas stay well under it.
const MAX_PROXY_SCHEMA_BYTES: usize = 8_000;

fn score(name: &str, description: &str, terms: &[String]) -> usize {
    let name = name.to_lowercase();
    let description = description.to_lowercase();
    terms
        .iter()
        .map(|term| {
            if *term == name {
                100
            } else if name.contains(term.as_str()) {
                3
            } else {
                usize::from(description.contains(term.as_str()))
            }
        })
        .sum()
}

/// The result as JSON text, each tool's schema in the order it is listed with,
/// and whether the tools listed to the caller grew.
pub(crate) fn search(call: &Call<'_>, arguments: &Value) -> (String, bool) {
    let proxy = call
        .headers
        .get("ocean-tool-exposure")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|mode| mode.trim() == "deferred-proxy");
    let mut terms: Vec<String> = arguments["query"]
        .as_str()
        .unwrap_or_default()
        .to_lowercase()
        .split(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'))
        .filter(|term| !term.is_empty())
        .map(String::from)
        .collect();
    if proxy
        && terms
            .iter()
            .any(|term| matches!(term.as_str(), "remind" | "reminder" | "reminders"))
    {
        terms.push("schedule_task".to_string());
    }
    let mut found: Vec<_> = catalog::tools()
        .iter()
        .filter(|tool| {
            tool.name != TOOL_SEARCH
                && tool.name != TOOL_CALL
                && implemented(&tool.name)
                && listing::offered(call.mcp, call.caller, tool)
        })
        .map(|tool| (score(&tool.name, &tool.description, &terms), tool))
        .filter(|(score, _)| *score > 0)
        .collect();
    // Stable, so equal scores keep the order tools are registered in.
    found.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    found.truncate(MAX_RESULTS);

    let entry = |name: &str, description: &str, schema: Option<&str>| {
        let schema =
            schema.map_or_else(String::new, |schema| format!(r#","inputSchema":{schema}"#));
        format!(
            r#"{{"name":{},"description":{}{schema}}}"#,
            Value::from(name),
            Value::from(description)
        )
    };
    let result = |tools: &[String]| format!(r#"{{"tools":[{}]}}"#, tools.join(","));
    if !proxy {
        call.mcp.load(
            &call.caller.credential_id,
            found.iter().map(|(_, tool)| tool.name.clone()),
        );
        let tools: Vec<String> = found
            .iter()
            .map(|(_, tool)| entry(&tool.name, &tool.description, None))
            .collect();
        return (result(&tools), !tools.is_empty());
    }

    // Each result with its schema while they fit, then without.
    let fits = |results: &[String], next: &str| {
        let mut all = results.to_vec();
        all.push(next.to_string());
        result(&all).len() <= MAX_PROXY_SCHEMA_BYTES
    };
    let mut results: Vec<String> = Vec::new();
    for (_, tool) in found {
        let schema = tool.input.to_text();
        let whole = entry(&tool.name, &tool.description, Some(&schema));
        if fits(&results, &whole) {
            results.push(whole);
            continue;
        }
        let compact = entry(&tool.name, &tool.description, None);
        if fits(&results, &compact) {
            results.push(compact);
            continue;
        }
        if results.is_empty() {
            let cut: String = tool.description.chars().take(200).collect();
            results.push(entry(
                &tool.name,
                &format!("{cut} (Truncated: exceeds response budget.)"),
                None,
            ));
        }
        break;
    }
    (result(&results), false)
}
