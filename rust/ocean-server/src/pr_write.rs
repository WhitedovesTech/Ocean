//! The changes of `pullRequests.*` (`PullRequestService.ts`): who may make each
//! one, and what readers are told once it may have happened.

use serde_json::{Value, json};

use crate::{
    github_client, linked_threads,
    pr_github::{Change, Failure, Gh},
    pr_projects::{self, Project},
    pr_service::{self, Reply, operation_error, wire},
    state::AppState,
};

/// Why a change did not happen, or may not have.
enum Refused {
    /// Refused before anything was sent to change something.
    Here(Value),
    /// GitHub was asked and did not say yes, so it may have changed something.
    GitHub(Value),
}

type Changed = Result<(), Refused>;

struct Write<'a> {
    state: &'a AppState,
    payload: &'a Value,
    project: Project,
    number: u64,
    operation: &'static str,
}

impl Write<'_> {
    fn gh(&self) -> Gh<'_> {
        Gh {
            state: self.state,
            host: &self.project.host,
            repository: &self.project.repository,
            urgent: true,
        }
    }

    fn refuse<T>(&self, detail: &str) -> Result<T, Refused> {
        Err(Refused::Here(operation_error(self.operation, detail)))
    }

    fn failed(&self) -> impl Fn(Failure) -> Refused {
        let operation = self.operation;
        move |failure| Refused::GitHub(wire(operation, &failure))
    }

    fn text(&self, key: &str) -> &str {
        self.payload[key].as_str().unwrap_or_default()
    }

    fn list(&self, key: &str) -> &[Value] {
        self.payload[key].as_array().map_or(&[], Vec::as_slice)
    }

    fn permissions(&self) -> Result<Value, Refused> {
        self.gh().permissions(self.number).map_err(self.failed())
    }

    /// The head a change is pinned to, refused when it has moved since the
    /// reader saw it.
    fn pinned_head(&self, seen: Option<&str>) -> Result<Option<String>, Refused> {
        let Some(expected) = self.payload["expectedHeadSha"].as_str() else {
            return Ok(None);
        };
        let gh = self.gh();
        // A low quota or a pause refuses the full read and so stops the write.
        let admitted =
            seen.filter(|_| github_client::admits_read(self.state, gh.host, gh.repository));
        let head = match admitted {
            Some(seen) => Some(seen.to_string()),
            None => Gh {
                urgent: false,
                ..gh
            }
            .checked(self.number)
            .map_err(self.failed())?["headSha"]
                .as_str()
                .map(str::to_string),
        };
        let wanted = expected.to_lowercase();
        let abbreviated = wanted.len() >= 7 && wanted.bytes().all(|b| b.is_ascii_hexdigit());
        match head {
            Some(head)
                if (abbreviated && head.to_lowercase().starts_with(&wanted))
                    || head == expected =>
            {
                Ok(Some(head))
            }
            head => self.refuse(&format!(
                "The head is now {}, not {expected}. Review the new commits first.",
                head.as_deref().unwrap_or("unknown")
            )),
        }
    }

    fn comment(&self) -> Changed {
        if self.permissions()?["comment"] != true {
            return self.refuse(
                "You need write access on this repository to comment on a change request.",
            );
        }
        self.gh()
            .comment(self.number, self.text("body"))
            .map_err(self.failed())
    }

    fn update(&self) -> Changed {
        let title = self.payload["title"].as_str();
        let body = self.payload["body"].as_str();
        let maintainers = self.payload["maintainerCanModify"].as_bool();
        if title.is_none() && body.is_none() && maintainers.is_none() {
            return self.refuse("Nothing was changed.");
        }
        self.gh()
            .update(self.number, title, body, maintainers)
            .map_err(self.failed())
    }

    fn update_comment(&self) -> Changed {
        self.gh()
            .update_comment(
                self.number,
                self.text("commentId"),
                self.text("kind"),
                self.text("body"),
            )
            .map_err(self.failed())
    }

    fn submit_review(&self) -> Changed {
        let verdict = self.text("verdict");
        let (body, comments) = (self.text("body"), self.list("comments"));
        if verdict != "approve" && body.trim().is_empty() && comments.is_empty() {
            return self.refuse("A review needs a summary or at least one comment.");
        }
        let viewer = self.permissions()?;
        let allowed = viewer["verdicts"]
            .as_array()
            .is_some_and(|verdicts| verdicts.iter().any(|held| held == verdict));
        if !allowed {
            let label = match verdict {
                "approve" => "approve",
                "request-changes" => "request changes on",
                _ => "review",
            };
            return self.refuse(&format!(
                "You need write access on this repository to {label} a change request."
            ));
        }
        if !comments.is_empty() && viewer["comment"] != true {
            return self.refuse(
                "You need write access on this repository to comment on a line of a change request.",
            );
        }
        let head = self.pinned_head(viewer["headSha"].as_str())?;
        let review = review_request(verdict, body, comments, head.as_deref());
        self.gh()
            .submit_review(self.number, &review)
            .map_err(self.failed())
    }

    fn reply(&self) -> Changed {
        if self.permissions()?["comment"] != true {
            return self.refuse(
                "You need write access on this repository to reply to a review conversation.",
            );
        }
        self.gh()
            .reply(self.number, self.text("threadId"), self.text("body"))
            .map_err(self.failed())
    }

    fn set_thread_resolution(&self) -> Changed {
        if self.permissions()?["resolve"] != true {
            return self.refuse(
                "You need write access on this repository, or to have opened this change request, to resolve a review conversation.",
            );
        }
        self.gh()
            .resolve_thread(
                self.number,
                self.text("threadId"),
                self.payload["resolved"] == true,
            )
            .map_err(self.failed())
    }

    fn set_reaction(&self) -> Changed {
        self.gh()
            .react(
                self.number,
                self.payload["subjectId"].as_str(),
                self.text("content"),
                self.payload["reacted"] == true,
            )
            .map_err(self.failed())
    }

    fn request_reviewers(&self) -> Changed {
        if self.permissions()?["requestReviewers"] != true {
            return self.refuse("You need write access on this repository to ask for a review.");
        }
        self.gh()
            .request_reviewers(
                self.number,
                self.list("reviewers"),
                self.payload["requested"] == true,
            )
            .map_err(self.failed())
    }

    fn set_labels(&self) -> Changed {
        if self.permissions()?["labels"] == false {
            return self.refuse("You need triage access on this repository to change its labels.");
        }
        let labels: Vec<&str> = self
            .list("labels")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        self.gh()
            .set_labels(self.number, &labels, self.payload["applied"] == true)
            .map_err(self.failed())
    }

    /// `runAction`, with the summary GitHub answered it with.
    fn run_action(&self) -> Result<Option<Value>, Refused> {
        let action = self.text("action");
        let stack = self.payload["stackNumber"].as_u64();
        let merge_method = self.payload["mergeMethod"].as_str();
        let update_method = self.payload["updateMethod"].as_str();
        let heads = self.payload["expectedStackHeads"].as_array();
        if stack.is_some() {
            let stacked = matches!(
                action,
                "merge" | "update-branch" | "enable-auto-merge" | "disable-auto-merge"
            );
            if !stacked
                || (heads.is_none() && action != "disable-auto-merge")
                || (action == "update-branch" && update_method != Some("rebase"))
            {
                return self.refuse(
                    "This stack action is not supported or has no expected head revision.",
                );
            }
        }
        if let Some(method) = merge_method
            && !matches!(method, "merge" | "squash" | "rebase")
        {
            return self.refuse(&format!(
                "This host cannot merge with the {method} strategy."
            ));
        }
        let gh = self.gh();
        let viewer = if action == "update-branch" {
            gh.permissions_with_branch(self.number)
        } else {
            gh.permissions(self.number)
        }
        .map_err(self.failed())?;
        let holds = |list: &str, wanted: &str| {
            viewer[list]
                .as_array()
                .is_some_and(|held| held.iter().any(|item| item == wanted))
        };
        let stack_rebase = stack.is_some() && action == "update-branch";
        let may = if stack_rebase {
            viewer["stackRebase"] == true
        } else {
            holds("actions", action)
        };
        if !may {
            return self.refuse(access_refusal(action));
        }
        if !stack_rebase
            && let Some(method) = update_method
            && !holds("updateMethods", method)
        {
            return self.refuse(access_refusal("update-branch"));
        }
        let remove_agent_credits =
            stack.is_none() && matches!(action, "merge" | "enable-auto-merge") && {
                let settings = self.state.settings.snapshot().settings;
                settings["projectSettingsOverrides"][&self.project.id]["removeAgentCreditsOnMerge"]
                    .as_bool()
                    .or_else(|| settings["removeAgentCreditsOnMerge"].as_bool())
                    .unwrap_or(false)
            };
        let expected_head_sha = self.pinned_head(viewer["headSha"].as_str())?;
        let summary = gh.run_action(&Change {
            action,
            number: self.number,
            stack_number: stack,
            expected_heads: heads,
            expected_head_sha,
            merge_method,
            update_method,
            remove_agent_credits,
        });
        // A stack action moves other pull requests too, whatever came of it.
        if stack.is_some() {
            project_changed(&self.project);
        }
        summary.map_err(self.failed())
    }
}

fn access_refusal(action: &str) -> &'static str {
    match action {
        "merge" => "You need write access on this repository to merge.",
        "ready" => {
            "You need write access on this repository, or to have opened this change request, to mark it ready for review."
        }
        "draft" => {
            "You need write access on this repository, or to have opened this change request, to return it to a draft."
        }
        "close" => {
            "You need write access on this repository, or to have opened this change request, to close it."
        }
        "update-branch" => {
            "You need write access on this repository, or to have opened this change request, to update its branch."
        }
        "reopen" => {
            "You need write access on this repository, or to have opened this change request, to reopen it."
        }
        "enable-auto-merge" => {
            "Auto-merge needs write access on this repository, and the repository has to allow it."
        }
        "disable-auto-merge" => {
            "You need write access on this repository to stop it being merged for you once it is ready."
        }
        "revert" => "You need write access on this repository to open a revert pull request.",
        "delete-branch" => "You need write access on the source repository to delete its branch.",
        _ => {
            "You need write access on this repository to approve workflows from a fork pull request."
        }
    }
}

/// A review as GitHub takes it: comments on one line or range become one.
fn review_request(verdict: &str, body: &str, comments: &[Value], head: Option<&str>) -> Value {
    let position = |position: &Value| {
        let (line, side) = match position["kind"].as_str() {
            Some("added") => (&position["newLine"], "RIGHT"),
            Some("deleted") => (&position["oldLine"], "LEFT"),
            _ if position["side"] == "left" => (&position["oldLine"], "LEFT"),
            _ => (&position["newLine"], "RIGHT"),
        };
        (line.clone(), side)
    };
    let mut anchored: Vec<(Value, String)> = Vec::new();
    for comment in comments {
        let (line, side) = position(&comment["position"]);
        let mut anchor = json!({"path": comment["path"], "line": line, "side": side});
        if let Some(start) = comment
            .get("startPosition")
            .filter(|start| !start.is_null())
        {
            let (start_line, start_side) = position(start);
            if start_line != line || start_side != side {
                anchor["start_line"] = start_line;
                anchor["start_side"] = json!(start_side);
            }
        }
        let text = comment["body"].as_str().unwrap_or_default();
        match anchored.iter_mut().find(|(found, _)| *found == anchor) {
            Some((_, body)) => {
                body.push_str("\n\n");
                body.push_str(text);
            }
            None => anchored.push((anchor, text.to_string())),
        }
    }
    let comments: Vec<Value> = anchored
        .into_iter()
        .map(|(mut anchor, body)| {
            anchor["body"] = json!(body);
            anchor
        })
        .collect();
    let event = match verdict {
        "approve" => "APPROVE",
        "request-changes" => "REQUEST_CHANGES",
        _ => "COMMENT",
    };
    let mut review = json!({"event": event, "body": body, "comments": comments});
    if let Some(head) = head {
        review["commit_id"] = json!(head);
    }
    review
}

/// Drops everything held and says the project's pull requests may have moved.
fn project_changed(project: &Project) {
    pr_service::forget(None);
    let scope =
        crate::pr_list::projects_holding(&project.host, &project.repository).map(|holding| {
            let mut affected = vec![project.id.clone()];
            affected.extend(holding.into_iter().filter(|id| *id != project.id));
            json!({"projectId": project.id, "projectIds": affected,
                   "repositories": [{"host": project.host, "repository": project.repository}]})
        });
    linked_threads::emit_refresh(scope, Some("turn"));
}

/// Drops what was held about the pull request and tells readers.
fn changed(write: &Write) {
    let project = &write.project;
    pr_service::forget(Some(&json!({"host": project.host,
        "repository": project.repository, "number": write.number})));
    pr_service::forget_listings();
    let scope = linked_threads::refresh_scope(project, &json!(write.number));
    linked_threads::emit_refresh(Some(scope), Some("mutation"));
}

/// The changing methods of `pullRequests.*`.
pub(crate) fn answer(state: &AppState, method: &str, payload: &Value) -> Reply {
    let (operation, blank): (&str, Option<&str>) = match method {
        "runAction" => ("runAction", None),
        "comment" => ("comment", Some("A comment cannot be empty.")),
        "update" => ("update", None),
        "updateComment" => ("updateComment", Some("A comment cannot be empty.")),
        "submitReview" => ("submitReview", None),
        "replyToThread" => ("replyToThread", Some("A reply cannot be empty.")),
        "setThreadResolution" => ("setThreadResolution", None),
        "setReaction" => ("setReaction", None),
        "requestReviewers" => ("requestReviewers", None),
        "setLabels" => ("setLabels", None),
        _ => ("setFilesViewed", None),
    };
    if let Some(detail) = blank
        && payload["body"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .is_empty()
    {
        return Err(operation_error(operation, detail));
    }
    let write = Write {
        state,
        payload,
        project: pr_projects::require(state, payload)?,
        number: payload["number"].as_u64().unwrap_or_default(),
        operation,
    };
    if method == "setFilesViewed" {
        let result = write
            .gh()
            .set_files_viewed(write.number, write.list("files"));
        pr_service::forget_viewed();
        return result
            .map(|()| Value::Null)
            .map_err(|failure| wire(operation, &failure));
    }
    if method == "runAction" {
        let result = write.run_action();
        // A refusal means readers may hold stale state, so they are told either way.
        changed(&write);
        let summary = match result {
            Ok(summary) => summary,
            Err(Refused::Here(error) | Refused::GitHub(error)) => return Err(error),
        };
        let merged =
            |summary: &Value| summary["state"] == "merged" && !summary["mergedAt"].is_null();
        // A merge can merely queue the pull request, so the outcome is read.
        if write.text("action") == "merge"
            && !(payload["stackNumber"].is_null() && summary.as_ref().is_some_and(merged))
        {
            let _ = write.gh().summary(write.number);
        }
        return Ok(match summary {
            Some(summary)
                if payload["replyWithSummary"] == true && payload["stackNumber"].is_null() =>
            {
                pr_service::action_reply(&write.project, &summary)
            }
            _ => Value::Null,
        });
    }
    let result = match method {
        "comment" => write.comment(),
        "update" => write.update(),
        "updateComment" => write.update_comment(),
        "submitReview" => write.submit_review(),
        "replyToThread" => write.reply(),
        "setThreadResolution" => write.set_thread_resolution(),
        "setReaction" => write.set_reaction(),
        "requestReviewers" => write.request_reviewers(),
        "setLabels" => write.set_labels(),
        _ => write.refuse("This server cannot do that yet."),
    };
    match result {
        Ok(()) => {
            changed(&write);
            Ok(Value::Null)
        }
        Err(Refused::GitHub(error)) => {
            changed(&write);
            Err(error)
        }
        Err(Refused::Here(error)) => Err(error),
    }
}
