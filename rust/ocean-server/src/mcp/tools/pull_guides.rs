//! `write_pull_request_guides` and `read_pull_request_guide`, over the review
//! guide service.

use std::sync::Arc;

use serde_json::{Value, json};

use super::{
    Call,
    context::{assert_live, caller, shell, text},
    forge,
    pull_requests::{self, tagged},
};
use crate::{
    mcp::reply::{Failure, Outcome},
    pr_projects, pr_service, review_guide,
};

pub(super) const NAMES: &[&str] = &["write_pull_request_guides", "read_pull_request_guide"];

/// The request one entry names, and the projects it can be reached through.
struct Named {
    target: Value,
    /// A checkout of the request's repository.
    own: Option<String>,
    /// The calling thread's project.
    caller: Option<String>,
}

async fn named(call: &Call<'_>, entry: &Value) -> Result<Named, Failure> {
    let thread = shell(call, &call.caller.thread_id)?.unwrap_or_default();
    let target = pull_requests::resolve(call, entry, &thread).await?;
    let caller = thread["projectId"].as_str().map(str::to_string);
    let projects = pr_projects::list(call.state, None, None).map_err(|_| {
        tagged(
            "PullRequestListFailedError",
            "Could not list the pull request.",
        )
    })?;
    let holds = |project: &&pr_projects::Project| {
        project.host.eq_ignore_ascii_case(text(&target, "host"))
            && project
                .repository
                .eq_ignore_ascii_case(text(&target, "repository"))
    };
    let own = projects
        .iter()
        .filter(holds)
        .find(|project| Some(&project.id) == caller.as_ref())
        .or_else(|| projects.iter().find(holds))
        .map(|project| project.id.clone());
    Ok(Named {
        target,
        own,
        caller,
    })
}

fn reference(project: &str, target: &Value) -> Value {
    json!({
        "projectId": project,
        "host": target["host"],
        "repository": target["repository"],
        "number": target["number"],
    })
}

/// What Node's guide failures say: the detail where there is one.
fn detail(error: &Value) -> String {
    error["detail"]
        .as_str()
        .map_or_else(|| forge::message(error), str::to_string)
}

fn identity(target: &Value) -> Value {
    json!({
        "host": target["host"],
        "repository": target["repository"],
        "number": target["number"],
        "url": target["url"],
    })
}

async fn started(call: &Call<'_>, entry: &Value) -> Value {
    let found = match named(call, entry).await {
        Ok(found) => found,
        Err(failure) => {
            return json!({
                "host": entry["host"].as_str().unwrap_or_default(),
                "repository": entry["repository"].as_str().unwrap_or_default(),
                "number": entry["number"].as_u64().unwrap_or_default(),
                "url": entry["url"].as_str().unwrap_or_default(),
                "outcome": "failed",
                "detail": failure.message,
            });
        }
    };
    let mut answer = identity(&found.target);
    let outcome = match &found.own {
        None => Err(forge::no_project_message(text(&found.target, "repository"))),
        Some(project) => {
            let (state, asked) = (Arc::clone(call.state), reference(project, &found.target));
            tokio::task::spawn_blocking(move || review_guide::generate(&state, &asked))
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result.map_err(|error| detail(&error)))
        }
    };
    match outcome {
        Ok(result) => {
            answer["outcome"] = json!(if result["started"] == true {
                "started"
            } else {
                "running"
            });
            answer["detail"] = Value::Null;
        }
        Err(reason) => {
            answer["outcome"] = json!("failed");
            answer["detail"] = json!(reason);
        }
    }
    answer
}

async fn read(call: &Call<'_>, arguments: &Value) -> Outcome {
    let failed = |detail: &str| tagged("PullRequestGuideFailedError", detail);
    let found = named(call, arguments)
        .await
        .map_err(|failure| failed(&failure.message))?;
    let repository = text(&found.target, "repository");
    // A host read without a checkout goes through the caller's project.
    let project = found
        .own
        .as_ref()
        .or(found.caller.as_ref())
        .ok_or_else(|| forge::no_project(repository))?;
    let (state, asked) = (Arc::clone(call.state), reference(project, &found.target));
    let result = tokio::task::spawn_blocking(move || {
        pr_service::answer(&state, "pullRequests.reviewGuide", &asked)
    })
    .await
    .map_err(|error| failed(&error.to_string()))?
    .map_err(|error| {
        let elsewhere = found.own.is_none()
            && error["_tag"] == "PullRequestUnavailableError"
            && matches!(
                error["reason"].as_str(),
                Some("provider-unsupported" | "repository-without-project")
            );
        if elsewhere {
            forge::no_project(repository)
        } else {
            failed(&detail(&error))
        }
    })?;
    let head = result["currentHeadSha"].as_str();
    let stale =
        !result["guide"].is_null() && head.is_some_and(|head| result["guide"]["headSha"] != head);
    let mut answer = identity(&found.target);
    answer["guide"] = result["guide"].clone();
    answer["run"] = result["run"].clone();
    answer["currentHeadSha"] = result["currentHeadSha"].clone();
    answer["stale"] = json!(stale);
    Ok(answer)
}

pub(super) async fn call(call: &Call<'_>, name: &str, arguments: &Value) -> Outcome {
    if name == "read_pull_request_guide" {
        return read(call, arguments).await;
    }
    let own = caller(call)?;
    assert_live(call, &own)?;
    let entries = arguments["pullRequests"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let mut guides = Vec::with_capacity(entries.len());
    for entry in &entries {
        guides.push(started(call, entry).await);
    }
    Ok(json!({ "guides": guides }))
}
