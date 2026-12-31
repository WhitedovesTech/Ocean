//! The tools Node advertises, as it advertises them. `tools.tsv` and
//! `arguments.json` are generated from Node's definitions by
//! `scripts/rust-contracts/export-mcp-tools.ts`; a model reads this text.

use std::{
    collections::{HashMap, HashSet},
    sync::LazyLock,
};

use serde::Deserialize;

use super::ordered::Ordered;

/// Who Node offers a tool to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Gate {
    All,
    NotSubagent,
    Thread,
    BackgroundWait,
    OutsideClient,
    Linked,
    LinksOn,
    ThreadGroups,
    Feedback,
    WorkflowEvents,
    Forge,
}

pub(super) struct Tool {
    pub(super) name: String,
    pub(super) description: String,
    pub(super) gate: Gate,
    /// The entry of `tools/list` on MCP 2025-06-18.
    pub(super) older: &'static str,
    /// The entry on MCP 2026-07-28, which may describe more of the output.
    pub(super) newer: &'static str,
    pub(super) input: Ordered,
    /// The shape of a result, for its key order.
    pub(super) output: Option<Ordered>,
    /// Whether a failure is answered as JSON rather than as its message.
    pub(super) returns_failures: bool,
}

/// What Node says about one argument whose value will not do.
#[derive(Deserialize, Default)]
pub(super) struct ArgumentRule {
    #[serde(default)]
    pub(super) required: bool,
    pub(super) wrong: Option<String>,
    pub(super) blank: Option<String>,
    pub(super) low: Option<String>,
    pub(super) high: Option<String>,
    pub(super) short: Option<String>,
    pub(super) long: Option<String>,
}

pub(super) struct Catalog {
    tools: Vec<Tool>,
    behaviour: Behaviour,
}

#[derive(Deserialize, Default)]
struct Behaviour {
    returned: HashSet<String>,
    rules: HashMap<String, HashMap<String, ArgumentRule>>,
}

fn gate(name: &str) -> Option<Gate> {
    Some(match name {
        "all" => Gate::All,
        "not-subagent" => Gate::NotSubagent,
        "thread" => Gate::Thread,
        "background-wait" => Gate::BackgroundWait,
        "outside-client" => Gate::OutsideClient,
        "linked" => Gate::Linked,
        "links-on" => Gate::LinksOn,
        "thread-groups" => Gate::ThreadGroups,
        "feedback" => Gate::Feedback,
        "workflow-events" => Gate::WorkflowEvents,
        "forge" => Gate::Forge,
        _ => return None,
    })
}

fn tool(line: &'static str) -> Option<Tool> {
    let mut columns = line.split('\t');
    let gate = gate(columns.next()?)?;
    let older = columns.next()?;
    let newer = columns.next().unwrap_or(older);
    let fields: Ordered = serde_json::from_str(newer).ok()?;
    Some(Tool {
        name: fields.get("name")?.text()?.to_string(),
        description: fields.get("description")?.text()?.to_string(),
        gate,
        older,
        newer,
        input: fields.get("inputSchema")?.clone(),
        output: fields.get("outputSchema").cloned(),
        returns_failures: false,
    })
}

/// A line the generator did not write would leave a tool out; the test below
/// fails on that.
static CATALOG: LazyLock<Catalog> = LazyLock::new(|| {
    let behaviour: Behaviour =
        serde_json::from_str(include_str!("arguments.json")).unwrap_or_default();
    let tools = include_str!("tools.tsv")
        .lines()
        .filter_map(tool)
        .map(|tool| Tool {
            returns_failures: behaviour.returned.contains(&tool.name),
            ..tool
        })
        .collect();
    Catalog { tools, behaviour }
});

pub(super) fn tools() -> &'static [Tool] {
    &CATALOG.tools
}

pub(super) fn find(name: &str) -> Option<&'static Tool> {
    CATALOG.tools.iter().find(|tool| tool.name == name)
}

pub(super) fn argument_rule(tool: &str, argument: &str) -> Option<&'static ArgumentRule> {
    CATALOG.behaviour.rules.get(tool)?.get(argument)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_every_generated_line() {
        assert_eq!(tools().len(), include_str!("tools.tsv").lines().count());
        assert!(tools().len() > 90);
        assert!(!CATALOG.behaviour.rules.is_empty());
    }
}
