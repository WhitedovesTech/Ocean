//! What a Claude workflow reports of its phases and members, as Node's
//! `claudeWorkflowProgress.ts` reads and merges it.

use std::collections::{BTreeMap, HashSet};

use serde_json::{Map, Value, json};

pub(crate) const TASK_TYPE: &str = "local_workflow";

/// The latest instant a JavaScript date holds.
const MAX_MILLISECONDS: u64 = 8_640_000_000_000_000;
/// The largest whole number Node counts with.
const MAX_SAFE: u64 = 9_007_199_254_740_991;

fn count(value: &Value) -> Option<u64> {
    value.as_u64().filter(|number| *number <= MAX_SAFE)
}

fn timestamp(value: &Value) -> Option<u64> {
    count(value).filter(|milliseconds| *milliseconds <= MAX_MILLISECONDS)
}

fn text(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn put(object: &mut Map<String, Value>, key: &str, value: Option<impl Into<Value>>) {
    if let Some(value) = value {
        object.insert(key.to_string(), value.into());
    }
}

pub(crate) fn has_snapshot(message: &Value) -> bool {
    message["workflow_progress"]
        .as_array()
        .is_some_and(|entries| !entries.is_empty())
}

fn phase(entry: &Value) -> Option<(u64, Value)> {
    let index = count(&entry["index"])?;
    let title = text(&entry["title"])?;
    Some((index, json!({ "index": index, "title": title })))
}

fn agent(entry: &Value) -> Option<(u64, Map<String, Value>)> {
    let index = count(&entry["index"])?;
    let label = text(&entry["label"])?;
    let reported = text(&entry["state"]).unwrap_or_default();
    let started_at = timestamp(&entry["startedAt"]);
    // Claude marks members `start` when scheduled; they run once a slot sets
    // `startedAt`.
    let state = match reported {
        "start" if started_at.is_none() => "queued",
        "queued" => "queued",
        "done" => "completed",
        "error" => "failed",
        _ => "running",
    };
    let ended = state == "completed" || state == "failed";
    let mut agent = Map::new();
    agent.insert("index".into(), json!(index));
    agent.insert("label".into(), json!(label));
    agent.insert("state".into(), json!(state));
    // A member the run's Stop ended reports `error` too; this tells them apart.
    let stopped = state == "failed" && entry["endedWithRun"] == "stopped";
    put(&mut agent, "stopped", stopped.then_some(true));
    put(
        &mut agent,
        "cached",
        (entry["cached"] == true).then_some(true),
    );
    put(&mut agent, "agentId", text(&entry["agentId"]));
    put(&mut agent, "phaseIndex", count(&entry["phaseIndex"]));
    put(&mut agent, "phaseTitle", text(&entry["phaseTitle"]));
    put(&mut agent, "model", text(&entry["model"]));
    put(&mut agent, "attempt", count(&entry["attempt"]));
    put(&mut agent, "totalTokens", count(&entry["tokens"]));
    put(&mut agent, "toolCalls", count(&entry["toolCalls"]));
    put(&mut agent, "durationMs", count(&entry["durationMs"]));
    put(&mut agent, "queuedAt", timestamp(&entry["queuedAt"]));
    put(&mut agent, "startedAt", started_at);
    // `lastProgressAt` is the nearest end Claude reports.
    let completed_at = ended.then(|| timestamp(&entry["lastProgressAt"])).flatten();
    put(&mut agent, "completedAt", completed_at);
    let preview = |key: &str| entry[key].as_str().filter(|value| !value.is_empty());
    put(&mut agent, "prompt", preview("promptPreview"));
    put(&mut agent, "result", preview("resultPreview"));
    Some((index, agent))
}

/// The background launch answer is the only frame with the run's files.
pub(crate) fn run_handles(tool_use_result: &Value) -> Option<Value> {
    if text(&tool_use_result["taskType"]) != Some(TASK_TYPE) {
        return None;
    }
    let mut handles = Map::new();
    for key in ["runId", "transcriptDir", "scriptPath"] {
        put(&mut handles, key, text(&tool_use_result[key]));
    }
    (!handles.is_empty()).then_some(Value::Object(handles))
}

fn attempt_key(agent: &Value) -> String {
    format!(
        "{}:{}",
        agent["index"],
        agent["attempt"].as_u64().unwrap_or(1)
    )
}

/// The attempts that have failed so far, for a Stop requested now.
pub(crate) fn failed_attempts(workflow: &Value) -> HashSet<String> {
    workflow["agents"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|agent| agent["state"] == "failed")
        .map(attempt_key)
        .collect()
}

/// A member's newer report over its older one.
fn merged_agent(prior: Option<&Value>, mut agent: Map<String, Value>) -> Value {
    let prior = prior.and_then(Value::as_object);
    let number = |agent: &Map<String, Value>| agent.get("attempt").and_then(Value::as_u64);
    let attempt = number(&agent)
        .or_else(|| prior.and_then(number))
        .unwrap_or(1);
    let before = prior.and_then(number).unwrap_or(1);
    if let Some(prior) = prior
        && attempt < before
    {
        return Value::Object(prior.clone());
    }
    let restarted = prior.is_some() && attempt > before;
    let was = |state: &str| prior.is_some_and(|prior| prior["state"] == state);
    let regressed = !restarted
        && ((was("completed") || was("failed"))
            && prior.is_some_and(|prior| prior["state"] != agent["state"])
            || was("running") && agent["state"] == "queued");
    let reported_stop = agent.remove("stopped") == Some(json!(true));
    let mut merged = match prior {
        // A late report that would take the member back changes nothing.
        Some(prior) if regressed => {
            let mut merged = agent;
            merged.extend(prior.clone());
            merged
        }
        Some(prior) => {
            let mut merged = if restarted {
                prior
                    .iter()
                    .filter(|(key, _)| *key == "phaseIndex" || *key == "phaseTitle")
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect()
            } else {
                prior.clone()
            };
            merged.extend(agent);
            merged
        }
        None => agent,
    };
    merged.remove("stopped");
    // Claude's own reason counts from the frame that carries it.
    let stopped = merged["state"] == "failed"
        && (reported_stop || !restarted && prior.is_some_and(|prior| prior["stopped"] == true));
    if stopped {
        merged.insert("stopped".into(), json!(true));
    }
    Value::Object(merged)
}

/// What a frame tells of the run.
#[derive(Default)]
pub(crate) struct Report<'a> {
    pub name: Option<&'a str>,
    pub run_handles: Option<Value>,
    /// Set once a Stop took effect: the attempts seen failed before it was
    /// asked for. Claude versions giving no reason report its members as
    /// plain failures.
    pub failed_before_stop: Option<&'a HashSet<String>>,
    pub message: Option<&'a Value>,
}

/// `mergeClaudeWorkflowProgress`; `None` without evidence of a workflow.
pub(crate) fn merge(previous: Option<&Value>, report: Report<'_>) -> Option<Value> {
    let message = report.message.unwrap_or(&Value::Null);
    let entries = message["workflow_progress"]
        .as_array()
        .into_iter()
        .flatten();
    let mut phases_seen = Vec::new();
    let mut agents_seen = Vec::new();
    for entry in entries {
        match text(&entry["type"]) {
            Some("workflow_phase") => phases_seen.extend(phase(entry)),
            Some("workflow_agent") => agents_seen.extend(agent(entry)),
            _ => {}
        }
    }
    let snapshot = !phases_seen.is_empty() || !agents_seen.is_empty();
    if previous.is_none() && report.name.is_none() && report.run_handles.is_none() && !snapshot {
        return None;
    }
    let previous = previous.unwrap_or(&Value::Null);
    let indexed = |key: &str| -> BTreeMap<u64, Value> {
        previous[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|entry| Some((entry["index"].as_u64()?, entry.clone())))
            .collect()
    };
    let mut phases = indexed("phases");
    phases.extend(phases_seen);
    let mut agents = indexed("agents");
    for (index, agent) in agents_seen {
        let merged = merged_agent(agents.get(&index), agent);
        agents.insert(index, merged);
    }
    // A Stop that took effect ended every attempt first seen failed after it
    // was asked for.
    if let Some(before) = report.failed_before_stop {
        for member in agents.values_mut() {
            if member["state"] == "failed"
                && member["stopped"] != true
                && !before.contains(&attempt_key(member))
            {
                member["stopped"] = json!(true);
            }
        }
    }
    let mut run_handles = previous["runHandles"].as_object().cloned();
    if let Some(Value::Object(reported)) = report.run_handles {
        run_handles.get_or_insert_with(Map::new).extend(reported);
    }
    let usage = &message["usage"];
    let total =
        |ours: &str, theirs: &str| count(&usage[theirs]).or_else(|| previous[ours].as_u64());
    let mut workflow = Map::new();
    put(
        &mut workflow,
        "name",
        report.name.or_else(|| previous["name"].as_str()),
    );
    put(&mut workflow, "runHandles", run_handles.map(Value::Object));
    workflow.insert(
        "phases".into(),
        Value::Array(phases.into_values().collect()),
    );
    workflow.insert(
        "agents".into(),
        Value::Array(agents.into_values().collect()),
    );
    put(
        &mut workflow,
        "totalTokens",
        total("totalTokens", "total_tokens"),
    );
    put(&mut workflow, "toolCalls", total("toolCalls", "tool_uses"));
    put(
        &mut workflow,
        "durationMs",
        total("durationMs", "duration_ms"),
    );
    Some(Value::Object(workflow))
}
