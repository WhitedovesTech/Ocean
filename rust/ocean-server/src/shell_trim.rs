//! `omitOlderSettledShells`: an opted-in shell keeps the 25 newest settled
//! threads and counts the rest per project.

use std::collections::HashSet;

use serde_json::{Value, json};

const NEWEST_SETTLED_KEPT: usize = 25;

/// What the cut and the counts are read from, for every active thread.
pub(crate) struct Fact {
    pub id: String,
    pub project_id: String,
    pub thread: Value,
    pub has_remote_tasks: bool,
}

fn is_listed(lineage: &Value) -> bool {
    lineage["relationshipToParent"] != "subagent"
        && lineage["sideChat"] != true
        && lineage["workflowStep"] != true
}

/// Stored times are all `YYYY-MM-DDTHH:mm:ss.sssZ`, so they sort as text.
fn is_older(thread: &Value, before: &str) -> bool {
    is_listed(&thread["lineage"])
        && thread["delegatedFrom"].is_null()
        && thread["settledOverride"] == "settled"
        && thread["settledAt"].as_str().is_some_and(|at| at < before)
}

/// `isLiveSubagentShell`.
fn is_live_subagent(shell: &Value) -> bool {
    !shell["activityRunStatus"].is_null()
        || matches!(
            shell["status"].as_str(),
            Some("queued" | "preparing" | "starting" | "running" | "waiting")
        )
        || !shell["pendingRuntimeRequest"].is_null()
        || shell["pendingBackgroundTasks"]
            .as_array()
            .is_some_and(|tasks| !tasks.is_empty())
}

/// Takes the older settled threads out of `snapshot` and adds `olderSettled`.
pub(crate) fn omit_older_settled(snapshot: &mut Value, facts: &[Fact], now: &str) {
    let mut settled: Vec<&str> = facts
        .iter()
        .filter(|fact| {
            is_listed(&fact.thread["lineage"]) && fact.thread["settledOverride"] == "settled"
        })
        .filter_map(|fact| fact.thread["settledAt"].as_str())
        .collect();
    settled.sort_unstable_by(|left, right| right.cmp(left));
    // With fewer than 25 settled, the oldest is the cut, so nothing is older.
    let cut = settled
        .get(NEWEST_SETTLED_KEPT - 1)
        .or(settled.last())
        .copied();

    let subagent_parents: HashSet<&str> = facts
        .iter()
        .filter(|fact| fact.thread["lineage"]["relationshipToParent"] == "subagent")
        .filter_map(|fact| fact.thread["lineage"]["parentThreadId"].as_str())
        .collect();
    let mut kept: HashSet<&str> = facts
        .iter()
        .filter(|fact| fact.has_remote_tasks)
        .map(|fact| fact.id.as_str())
        .collect();
    let mut counts: Vec<(&str, u64)> = Vec::new();
    for fact in facts {
        let lineage = &fact.thread["lineage"];
        if cut.is_some_and(|cut| is_older(&fact.thread, cut)) {
            match counts.iter_mut().find(|(id, _)| *id == fact.project_id) {
                Some((_, count)) => *count += 1,
                None => counts.push((&fact.project_id, 1)),
            }
        }
        if lineage["relationshipToParent"] == "subagent"
            && subagent_parents.contains(fact.id.as_str())
        {
            kept.extend(lineage["parentThreadId"].as_str());
            kept.extend(lineage["rootThreadId"].as_str());
        }
    }

    let before = cut.unwrap_or(now).to_string();
    let as_of = snapshot["snapshotSequence"].clone();
    if let Some(threads) = snapshot["threads"].as_array_mut() {
        // Above a hidden child, so a walk from it finds its row.
        let hidden_ancestors: HashSet<String> = threads
            .iter()
            .filter(|thread| !is_listed(&thread["lineage"]))
            .flat_map(|thread| {
                [
                    &thread["lineage"]["parentThreadId"],
                    &thread["lineage"]["rootThreadId"],
                ]
            })
            .filter_map(|id| id.as_str().map(String::from))
            .collect();
        threads.retain(|thread| {
            let id = thread["id"].as_str().unwrap_or_default();
            !is_older(thread, &before)
                || !thread["pinnedAt"].is_null()
                // A moved thread: clients hide the linked copy while they hold this row.
                || id.starts_with("thread:import:")
                || thread["snoozedUntil"].as_str().is_some_and(|until| until > now)
                || is_live_subagent(thread)
                || hidden_ancestors.contains(id)
                || kept.contains(id)
        });
    }
    let counts: Vec<Value> = counts
        .into_iter()
        .map(|(project, count)| json!({ "projectId": project, "count": count }))
        .collect();
    snapshot["olderSettled"] = json!({
        "before": before,
        "asOfSequence": as_of,
        "counts": counts,
    });
}
